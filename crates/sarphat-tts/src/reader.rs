//! Reader state machine (port of `sarphat/reader.py`): generate ahead of
//! playback, buffer by the measured real-time factor, follow/skip, WAV export.
//!
//! UI-agnostic: observers register `on_change(Change)` and are called from
//! worker threads, never while the reader's lock is held; the UI marshals to
//! its main thread.

use crate::audio::{write_wav, SegmentPlayer};
use crate::engine::{CancelToken, EngineError, Voice};
use crate::worker::{Priority, Worker};
use sarphat_core::models;
use sarphat_core::text::{make_segments, Segment, SplitOptions, WordBreaks, PARAGRAPH_PAUSE};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentState {
    Idle,
    Pending,
    Generating,
    Ready,
    Failed,
}

#[derive(Debug, Clone)]
pub struct SegState {
    pub seg: Segment,
    pub state: SegmentState,
    pub samples: Arc<Vec<f32>>,
    pub seconds: f64,
    pub generation_time: f64,
}

impl SegState {
    fn new(seg: Segment) -> Self {
        SegState { seg, state: SegmentState::Idle, samples: Arc::default(), seconds: 0.0, generation_time: 0.0 }
    }
    pub fn index(&self) -> usize {
        self.seg.index
    }
    pub fn text(&self) -> &str {
        &self.seg.text
    }
    fn chars(&self) -> usize {
        self.seg.text.chars().count()
    }
}

/// What changed, for `on_change`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Segments,
    Voice,
    Rate,
    Playback,
    Segment,
    Buffering,
    Playing,
}

pub const MINIMUM_LEAD: f64 = 3.0;
pub const MAXIMUM_LEAD: f64 = 45.0;

type ChangeFn = Arc<dyn Fn(Change) + Send + Sync>;
type EndFn = Arc<dyn Fn() + Send + Sync>;

struct State {
    segments: Vec<SegState>,
    document_id: Option<String>,
    model_id: String,
    voice: Option<Voice>,
    paragraph_pause: f64,
    playing_index: Option<usize>,
    is_generating: bool,
    is_buffering: bool,
    buffered_seconds: f64,
    error: String,
    gen_cancel: Option<CancelToken>,
    follow_from: Option<usize>,
    next_to_queue: usize,
}

/// Changes to announce once the lock is released.
#[derive(Default)]
struct Pending {
    changes: Vec<Change>,
    reached_end: bool,
}

impl Pending {
    fn push(&mut self, c: Change) {
        self.changes.push(c);
    }
}

struct Inner {
    worker: Arc<Worker>,
    player: Arc<SegmentPlayer>,
    state: Mutex<State>,
    on_change: Mutex<ChangeFn>,
    on_reached_end: Mutex<EndFn>,
}

#[derive(Clone)]
pub struct ReaderModel {
    inner: Arc<Inner>,
}

impl ReaderModel {
    pub fn new(worker: Arc<Worker>, player: Arc<SegmentPlayer>) -> Self {
        let inner = Arc::new(Inner {
            worker,
            player,
            state: Mutex::new(State {
                segments: Vec::new(),
                document_id: None,
                model_id: "nara-mini-v1".into(),
                voice: None,
                paragraph_pause: PARAGRAPH_PAUSE,
                playing_index: None,
                is_generating: false,
                is_buffering: false,
                buffered_seconds: 0.0,
                error: String::new(),
                gen_cancel: None,
                follow_from: None,
                next_to_queue: 0,
            }),
            on_change: Mutex::new(Arc::new(|_| {})),
            on_reached_end: Mutex::new(Arc::new(|| {})),
        });
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        inner.player.on_segment_change(move |i| {
            if let Some(inner) = weak.upgrade() {
                ReaderModel { inner }.on_segment_change(i);
            }
        });
        ReaderModel { inner }
    }

    pub fn on_change(&self, f: impl Fn(Change) + Send + Sync + 'static) {
        *self.inner.on_change.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(f);
    }

    pub fn on_reached_end(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.inner.on_reached_end.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(f);
    }

    pub fn player(&self) -> &Arc<SegmentPlayer> {
        &self.inner.player
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, p: Pending) {
        if !p.changes.is_empty() {
            let f = self.inner.on_change.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for c in p.changes {
                f(c);
            }
        }
        if p.reached_end {
            let f = self.inner.on_reached_end.lock().unwrap_or_else(|e| e.into_inner()).clone();
            f();
        }
    }

    fn sample_rate(&self) -> u32 {
        self.inner.worker.info().sample_rate.unwrap_or_else(|| self.inner.player.sample_rate())
    }

    // ---- document -------------------------------------------------------

    /// Open text as a page without generating anything yet.
    pub fn open(&self, text: &str, document_id: &str, model_id: Option<&str>) -> Result<(), String> {
        let mut p = Pending::default();
        {
            let mut st = self.lock();
            self.stop_all_locked(&mut st, &mut p);
            if let Some(m) = model_id {
                st.model_id = m.into();
            }
            let spec = models::get(&st.model_id).ok_or_else(|| format!("Unknown model {:?}", st.model_id))?;
            let sp = spec.segment_params();
            let opts = SplitOptions {
                max_characters: sp.max_characters,
                target_characters: sp.target_characters,
                words: WordBreaks::from_env(),
            };
            st.error.clear();
            st.document_id = Some(document_id.into());
            st.segments = make_segments(text, opts, sp.merge_below).into_iter().map(SegState::new).collect();
            p.push(Change::Segments);
        }
        self.emit(p);
        Ok(())
    }

    pub fn close(&self) {
        let mut p = Pending::default();
        {
            let mut st = self.lock();
            self.stop_all_locked(&mut st, &mut p);
            st.document_id = None;
            st.segments.clear();
            p.push(Change::Segments);
        }
        self.emit(p);
    }

    /// Changing model/voice mid-chapter regenerates from the current segment.
    pub fn set_voice(&self, model_id: &str, voice: Voice) -> Result<(), String> {
        let (changed_model, playing, doc, text) = {
            let mut st = self.lock();
            let changed = model_id != st.model_id;
            let playing = st.playing_index;
            st.model_id = model_id.into();
            st.voice = Some(voice);
            (changed, playing, st.document_id.clone(), paragraph_texts(&st.segments).join("\n"))
        };
        let has_doc = doc.is_some() && !self.lock().segments.is_empty();
        if has_doc {
            if changed_model {
                // Segment limits differ per model: re-split.
                self.open(&text, doc.as_deref().unwrap_or_default(), Some(model_id))?;
            } else {
                let mut p = Pending::default();
                {
                    let mut st = self.lock();
                    self.stop_all_locked(&mut st, &mut p);
                    for s in &mut st.segments {
                        s.state = SegmentState::Idle;
                        s.samples = Arc::default();
                        s.seconds = 0.0;
                    }
                }
                self.emit(p);
            }
            if let Some(i) = playing {
                let n = self.lock().segments.len();
                if n > 0 {
                    self.start_reading(i.min(n - 1));
                }
            }
        }
        self.emit(Pending { changes: vec![Change::Voice], reached_end: false });
        Ok(())
    }

    // ---- derived ----------------------------------------------------------

    pub fn segments(&self) -> Vec<SegState> {
        self.lock().segments.clone()
    }
    pub fn segment_count(&self) -> usize {
        self.lock().segments.len()
    }
    pub fn segment_states(&self) -> Vec<SegmentState> {
        self.lock().segments.iter().map(|s| s.state).collect()
    }
    pub fn document_id(&self) -> Option<String> {
        self.lock().document_id.clone()
    }
    pub fn model_id(&self) -> String {
        self.lock().model_id.clone()
    }
    pub fn voice(&self) -> Option<Voice> {
        self.lock().voice.clone()
    }
    /// Set the voice without regenerating (before the first `open`).
    pub fn set_voice_only(&self, voice: Voice) {
        self.lock().voice = Some(voice);
    }
    pub fn set_paragraph_pause(&self, seconds: f64) {
        self.lock().paragraph_pause = seconds;
    }
    pub fn playing_index(&self) -> Option<usize> {
        self.lock().playing_index
    }
    pub fn is_generating(&self) -> bool {
        self.lock().is_generating
    }
    pub fn is_buffering(&self) -> bool {
        self.lock().is_buffering
    }
    pub fn buffered_seconds(&self) -> f64 {
        self.lock().buffered_seconds
    }
    pub fn error(&self) -> String {
        let e = self.lock().error.clone();
        if !e.is_empty() {
            return e;
        }
        self.inner.player.output_error().unwrap_or_default()
    }
    pub fn is_paused(&self) -> bool {
        self.inner.player.is_paused()
    }
    pub fn is_playing(&self) -> bool {
        self.inner.player.is_active() && !self.inner.player.is_paused()
    }
    pub fn rate(&self) -> f64 {
        self.inner.player.rate()
    }
    pub fn set_rate(&self, value: f64) {
        self.inner.player.set_rate(value);
        self.emit(Pending { changes: vec![Change::Rate], reached_end: false });
    }
    pub fn ready_count(&self) -> usize {
        self.lock().segments.iter().filter(|s| s.state == SegmentState::Ready).count()
    }

    /// Generation time per second of audio (warm-up excluded when possible).
    pub fn real_time_factor(&self) -> f64 {
        real_time_factor(&self.lock().segments)
    }

    pub fn seconds_per_char(&self) -> f64 {
        seconds_per_char(&self.lock().segments)
    }

    /// Estimated seconds of audio from a segment to the end of the document.
    pub fn time_left(&self, from_index: Option<usize>) -> f64 {
        let st = self.lock();
        let start = from_index.or(st.playing_index).unwrap_or(0);
        let spc = seconds_per_char(&st.segments);
        let total: f64 = st
            .segments
            .iter()
            .skip(start)
            .map(|s| if s.state == SegmentState::Ready { s.seconds } else { s.chars() as f64 * spc })
            .sum();
        total / self.rate().max(0.1)
    }

    /// All segment audio when the whole document is ready (exporter reuse).
    pub fn audio_for_export(&self) -> Option<Vec<(Arc<Vec<f32>>, f64)>> {
        let st = self.lock();
        if st.segments.is_empty() || st.segments.iter().any(|s| s.state != SegmentState::Ready) {
            return None;
        }
        Some(st.segments.iter().map(|s| (s.samples.clone(), s.seg.pause_after)).collect())
    }

    // ---- reading ----------------------------------------------------------

    /// Play from a sentence, generating it and everything after it that isn't ready.
    pub fn start_reading(&self, index: usize) {
        let mut p = Pending::default();
        {
            let mut st = self.lock();
            if index >= st.segments.len() || st.voice.is_none() {
                return;
            }
            let needs = st.segments[index..].iter().any(|s| s.state != SegmentState::Ready);
            if st.segments[index].state != SegmentState::Ready || (needs && !st.is_generating) {
                self.start_generation(&mut st, index);
            }
            self.play_locked(&mut st, index, &mut p);
        }
        self.emit(p);
    }

    pub fn resume_index(&self) -> usize {
        self.lock().playing_index.unwrap_or(0)
    }

    pub fn play(&self, index: usize) {
        let mut p = Pending::default();
        self.play_locked(&mut self.lock(), index, &mut p);
        self.emit(p);
    }

    fn play_locked(&self, st: &mut State, index: usize, p: &mut Pending) {
        st.follow_from = None; // stopping the old queue isn't reaching the end
        self.inner.player.stop();
        st.follow_from = Some(index);
        st.next_to_queue = index;
        self.queue_ready(st, p);
        p.push(Change::Playback);
    }

    pub fn toggle_pause(&self) {
        let player = &self.inner.player;
        if player.is_paused() {
            player.resume();
        } else if player.is_active() {
            player.pause();
        } else if self.segment_count() > 0 {
            self.start_reading(self.resume_index());
        }
        self.emit(Pending { changes: vec![Change::Playback], reached_end: false });
    }

    pub fn next(&self) {
        self.step(1);
    }

    pub fn previous(&self) {
        self.step(-1);
    }

    fn step(&self, delta: i64) {
        let (cur, n) = {
            let st = self.lock();
            (st.playing_index, st.segments.len())
        };
        if let Some(cur) = cur {
            let target = cur as i64 + delta;
            if (0..n as i64).contains(&target) {
                self.start_reading(target as usize);
            }
        }
    }

    pub fn next_paragraph(&self, delta: i64) {
        let target = {
            let st = self.lock();
            let Some(cur) = st.playing_index else { return };
            let para = st.segments[cur].seg.paragraph as i64 + delta;
            st.segments.iter().find(|s| s.seg.paragraph as i64 == para).map(|s| s.index())
        };
        if let Some(t) = target {
            self.start_reading(t);
        }
    }

    /// ±15 s: move inside queued audio, else jump by whole segments.
    pub fn skip_seconds(&self, seconds: f64) {
        let player = &self.inner.player;
        let (idx, offset) = player.position();
        let Some(idx) = idx else { return };
        if seconds > 0.0 && player.queued_seconds() * self.rate() > seconds {
            player.skip_seconds(seconds);
            return;
        }
        if seconds < 0.0 && offset >= -seconds {
            player.skip_seconds(seconds);
            return;
        }
        // Walk segments backwards/forwards by their estimated length.
        let k = {
            let st = self.lock();
            let mut remaining = seconds.abs() - if seconds < 0.0 { offset } else { 0.0 };
            let spc = seconds_per_char(&st.segments);
            let step: i64 = if seconds < 0.0 { -1 } else { 1 };
            let mut k = idx as i64;
            while (0..st.segments.len() as i64).contains(&(k + step)) && remaining > 0.0 {
                k += step;
                let s = &st.segments[k as usize];
                remaining -= if s.state == SegmentState::Ready { s.seconds } else { s.chars() as f64 * spc };
            }
            k as usize
        };
        self.start_reading(k);
    }

    pub fn stop_playback(&self) {
        let mut p = Pending::default();
        self.stop_playback_locked(&mut self.lock(), &mut p);
        self.emit(p);
    }

    fn stop_playback_locked(&self, st: &mut State, p: &mut Pending) {
        st.follow_from = None;
        self.inner.player.stop();
        st.is_buffering = false;
        p.push(Change::Playback);
    }

    pub fn stop_all(&self) {
        let mut p = Pending::default();
        self.stop_all_locked(&mut self.lock(), &mut p);
        self.emit(p);
    }

    fn stop_all_locked(&self, st: &mut State, p: &mut Pending) {
        cancel_generation(st);
        self.stop_playback_locked(st, p);
    }

    pub fn export_wav(&self, path: &Path) -> std::io::Result<()> {
        let sr = self.sample_rate();
        let pause = sr as usize / 6;
        let st = self.lock();
        let mut out: Vec<f32> = Vec::new();
        let mut first = true;
        for s in st.segments.iter().filter(|s| s.state == SegmentState::Ready) {
            if !first {
                out.resize(out.len() + pause, 0.0);
            }
            first = false;
            out.extend_from_slice(&s.samples);
        }
        write_wav(path, &out, sr)
    }

    // ---- generation -------------------------------------------------------

    pub fn cancel_generation(&self) {
        cancel_generation(&mut self.lock());
    }

    fn start_generation(&self, st: &mut State, start: usize) {
        cancel_generation(st);
        st.error.clear();
        for s in &mut st.segments[start..] {
            if s.state != SegmentState::Ready {
                s.state = SegmentState::Pending;
            }
        }
        if !st.segments[start..].iter().any(|s| s.state == SegmentState::Pending) {
            return;
        }
        let Some(voice) = st.voice.clone() else { return };
        let cancel = CancelToken::default();
        st.gen_cancel = Some(cancel.clone());
        st.is_generating = true;
        let end = st.segments.len();
        let me = self.clone();
        std::thread::Builder::new()
            .name("reader-gen".into())
            .spawn(move || me.generate(start, end, voice, cancel))
            .expect("spawn reader-gen");
    }

    fn generate(&self, start: usize, end: usize, voice: Voice, cancel: CancelToken) {
        let sr = self.sample_rate() as f64;
        for k in start..end {
            let text = {
                let mut st = self.lock();
                if cancel.is_cancelled() || k >= st.segments.len() {
                    return;
                }
                let seg = &mut st.segments[k];
                if seg.state != SegmentState::Pending {
                    continue;
                }
                seg.state = SegmentState::Generating;
                seg.seg.text.clone()
            };
            self.emit(Pending { changes: vec![Change::Segment], reached_end: false });
            let result = self.inner.worker.synthesize(&text, &voice, Priority::READER, Some(cancel.clone())).wait();
            let mut p = Pending::default();
            {
                let mut st = self.lock();
                if cancel.is_cancelled() {
                    return;
                }
                match result {
                    Ok(out) => {
                        let seg = &mut st.segments[k];
                        seg.seconds = out.samples.len() as f64 / sr;
                        seg.generation_time = out.elapsed.as_secs_f64();
                        seg.samples = Arc::new(out.samples);
                        seg.state = SegmentState::Ready;
                    }
                    Err(EngineError::Cancelled) => return,
                    Err(EngineError::Failed(e)) => {
                        st.segments[k].state = SegmentState::Failed;
                        st.error = e;
                    }
                }
                self.queue_ready(&mut st, &mut p);
                p.push(Change::Segment);
            }
            self.emit(p);
        }
        let mut p = Pending::default();
        {
            let mut st = self.lock();
            if cancel.is_cancelled() {
                return;
            }
            st.is_generating = false;
            self.queue_ready(&mut st, &mut p);
            self.finish_if_done(&mut st, &mut p);
            p.push(Change::Segment);
        }
        self.emit(p);
    }

    // ---- queueing ---------------------------------------------------------

    fn queue_ready(&self, st: &mut State, p: &mut Pending) {
        if st.follow_from.is_none() {
            return;
        }
        let player = &self.inner.player;
        let mut ready_ahead = 0.0;
        let mut k = st.next_to_queue;
        while k < st.segments.len() && matches!(st.segments[k].state, SegmentState::Ready | SegmentState::Failed) {
            if st.segments[k].state == SegmentState::Ready {
                ready_ahead += st.segments[k].seconds;
            }
            k += 1;
        }
        st.buffered_seconds = ready_ahead;
        if !player.is_active() && st.is_generating && k < st.segments.len() {
            let rtf = real_time_factor(&st.segments) * player.rate();
            // While we play B s, generation adds B / rtf; need B ≥ (rtf − 1) × remaining.
            let needed = ((rtf - 1.0) * remaining_audio_estimate(&st.segments)).clamp(MINIMUM_LEAD, MAXIMUM_LEAD);
            if ready_ahead < needed {
                if !st.is_buffering {
                    st.is_buffering = true;
                    p.push(Change::Buffering);
                }
                return;
            }
        }
        if st.is_buffering {
            st.is_buffering = false;
            p.push(Change::Buffering);
        }
        while st.next_to_queue < st.segments.len() {
            let s = &st.segments[st.next_to_queue];
            if s.state == SegmentState::Failed {
                st.next_to_queue += 1;
                continue;
            }
            if s.state != SegmentState::Ready {
                break;
            }
            let pause = if s.seg.pause_after >= PARAGRAPH_PAUSE { st.paragraph_pause } else { s.seg.pause_after };
            player.enqueue(s.samples.as_ref().clone(), s.index(), pause);
            if let Some(err) = player.output_error() {
                st.error = err;
                self.stop_all_locked(st, p);
                return;
            }
            st.next_to_queue += 1;
        }
    }

    fn on_segment_change(&self, index: Option<usize>) {
        let mut p = Pending::default();
        {
            let mut st = self.lock();
            st.playing_index = index;
            if index.is_none() {
                self.queue_ready(&mut st, &mut p); // ran dry: rebuffer
                self.finish_if_done(&mut st, &mut p);
            }
            p.push(Change::Playing);
        }
        self.emit(p);
    }

    fn finish_if_done(&self, st: &mut State, p: &mut Pending) {
        if st.follow_from.is_some()
            && !st.is_generating
            && !self.inner.player.is_active()
            && !st.segments.is_empty()
            && st.next_to_queue >= st.segments.len()
        {
            st.follow_from = None;
            p.reached_end = true;
        }
    }
}

fn cancel_generation(st: &mut State) {
    if let Some(c) = st.gen_cancel.take() {
        c.cancel();
    }
    st.is_generating = false;
    for s in &mut st.segments {
        if matches!(s.state, SegmentState::Generating | SegmentState::Pending) {
            s.state = SegmentState::Idle;
        }
    }
}

fn paragraph_texts(segments: &[SegState]) -> Vec<String> {
    let mut paras: std::collections::BTreeMap<usize, Vec<&str>> = Default::default();
    for s in segments {
        paras.entry(s.seg.paragraph).or_default().push(s.text());
    }
    paras.into_values().map(|v| v.join(" ")).collect()
}

fn ready_with_audio(segments: &[SegState]) -> impl Iterator<Item = &SegState> {
    segments.iter().filter(|s| s.state == SegmentState::Ready && s.seconds > 0.0)
}

fn real_time_factor(segments: &[SegState]) -> f64 {
    let done: Vec<&SegState> = ready_with_audio(segments).collect();
    let sample = if done.len() > 1 { &done[1..] } else { &done[..] };
    let audio: f64 = sample.iter().map(|s| s.seconds).sum();
    if audio > 0.0 {
        sample.iter().map(|s| s.generation_time).sum::<f64>() / audio
    } else {
        2.0
    }
}

fn seconds_per_char(segments: &[SegState]) -> f64 {
    let (secs, chars) = ready_with_audio(segments).fold((0.0, 0), |(a, c), s| (a + s.seconds, c + s.chars()));
    if chars > 0 {
        secs / chars as f64
    } else {
        0.075
    }
}

fn remaining_audio_estimate(segments: &[SegState]) -> f64 {
    let chars: usize = segments
        .iter()
        .filter(|s| matches!(s.state, SegmentState::Pending | SegmentState::Generating))
        .map(SegState::chars)
        .sum();
    chars as f64 * seconds_per_char(segments)
}
