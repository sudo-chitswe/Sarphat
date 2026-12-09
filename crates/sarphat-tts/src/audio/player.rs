//! Gapless queue of per-segment buffers (port of `sarphat/audio/player.py`).
//!
//! A cpal output stream pulls from the queue in its callback. Speed without
//! pitch change is applied per segment with WSOLA before the segment is queued;
//! changing the rate re-times queued segments that have not started.
//! `on_segment_change(Some(index) | None)` fires from a notifier thread when a
//! segment starts or the queue runs dry.

use super::time_stretch;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

/// Where `pull` is driven from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// The default output device (cpal).
    Device,
    /// Nothing: the caller (tests, export preview) calls `pull` itself.
    None,
}

type SegmentFn = Box<dyn Fn(Option<usize>) + Send + Sync>;

enum Event {
    Segment(Option<usize>),
    Quit,
}

struct Item {
    id: u64,
    index: usize,
    original: Arc<Vec<f32>>,
    /// Frames of silence after the segment, at 1×.
    pause: usize,
    rate: f64,
    /// Stretched audio + silence.
    data: Vec<f32>,
    pos: usize,
}

struct State {
    queue: VecDeque<Item>,
    rate: f64,
    current: Option<usize>,
}

struct Shared {
    sample_rate: u32,
    state: Mutex<State>,
    paused: AtomicBool,
    volume: AtomicU32,
    next_id: AtomicU64,
    events: Mutex<mpsc::Sender<Event>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_current(&self, st: &mut State, index: Option<usize>, force: bool) {
        if index != st.current || force {
            st.current = index;
            let _ = self.events.lock().unwrap_or_else(|e| e.into_inner()).send(Event::Segment(index));
        }
    }

    fn pull_into(&self, out: &mut [f32]) {
        out.fill(0.0);
        if self.paused.load(Ordering::Relaxed) {
            return;
        }
        let mut filled = 0;
        {
            let mut st = self.lock();
            while filled < out.len() {
                let Some(it) = st.queue.front_mut() else { break };
                let take = (out.len() - filled).min(it.data.len() - it.pos);
                out[filled..filled + take].copy_from_slice(&it.data[it.pos..it.pos + take]);
                it.pos += take;
                filled += take;
                if it.pos >= it.data.len() {
                    st.queue.pop_front();
                    let next = st.queue.front().map(|i| i.index);
                    self.set_current(&mut st, next, false);
                }
            }
        }
        let vol = f32::from_bits(self.volume.load(Ordering::Relaxed));
        if vol != 1.0 {
            out.iter_mut().for_each(|s| *s *= vol);
        }
    }
}

fn render(samples: &[f32], pause: usize, rate: f64) -> Vec<f32> {
    let mut audio = time_stretch(samples, rate);
    let pad = (pause as f64 / rate) as usize;
    audio.resize(audio.len() + pad, 0.0);
    audio
}

pub struct SegmentPlayer {
    shared: Arc<Shared>,
    output: Output,
    stream: Mutex<Option<device::Stream>>,
    output_error: Mutex<Option<String>>,
    on_segment: Arc<Mutex<SegmentFn>>,
    notifier: Option<JoinHandle<()>>,
}

impl SegmentPlayer {
    pub fn new(sample_rate: u32, output: Output) -> Self {
        let (tx, rx) = mpsc::channel();
        let on_segment: Arc<Mutex<SegmentFn>> = Arc::new(Mutex::new(Box::new(|_| {})));
        let cb = on_segment.clone();
        let notifier = std::thread::Builder::new()
            .name("player-events".into())
            .spawn(move || {
                while let Ok(Event::Segment(i)) = rx.recv() {
                    let f = cb.lock().unwrap_or_else(|e| e.into_inner());
                    // A panicking UI callback must not kill the thread.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(i)));
                }
            })
            .expect("spawn player-events");
        SegmentPlayer {
            shared: Arc::new(Shared {
                sample_rate,
                state: Mutex::new(State { queue: VecDeque::new(), rate: 1.0, current: None }),
                paused: AtomicBool::new(false),
                volume: AtomicU32::new(1.0f32.to_bits()),
                next_id: AtomicU64::new(0),
                events: Mutex::new(tx),
            }),
            output,
            stream: Mutex::new(None),
            output_error: Mutex::new(None),
            on_segment,
            notifier: Some(notifier),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate
    }

    /// Called (on the notifier thread) when a segment starts, or with `None` when the queue runs dry.
    pub fn on_segment_change(&self, f: impl Fn(Option<usize>) + Send + Sync + 'static) {
        *self.on_segment.lock().unwrap_or_else(|e| e.into_inner()) = Box::new(f);
    }

    // ---- state ---------------------------------------------------------

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    pub fn is_active(&self) -> bool {
        !self.shared.lock().queue.is_empty()
    }

    pub fn queued_indices(&self) -> Vec<usize> {
        self.shared.lock().queue.iter().map(|i| i.index).collect()
    }

    pub fn rate(&self) -> f64 {
        self.shared.lock().rate
    }

    /// Clamp to 0.5–3.0 and re-time the segments that have not started.
    pub fn set_rate(&self, value: f64) {
        let value = value.clamp(0.5, 3.0);
        let pending: Vec<(u64, Arc<Vec<f32>>, usize)> = {
            let mut st = self.shared.lock();
            st.rate = value;
            st.queue
                .iter()
                .enumerate()
                .filter(|(k, it)| *k > 0 || it.pos == 0)
                .map(|(_, it)| (it.id, it.original.clone(), it.pause))
                .collect()
        };
        for (id, original, pause) in pending {
            let data = render(&original, pause, value);
            let mut st = self.shared.lock();
            if let Some(it) = st.queue.iter_mut().find(|it| it.id == id && it.pos == 0) {
                it.data = data;
                it.rate = value;
            }
        }
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// (current segment, seconds into it in source time).
    pub fn position(&self) -> (Option<usize>, f64) {
        let st = self.shared.lock();
        match st.queue.front() {
            None => (None, 0.0),
            Some(it) => {
                let played = (it.pos as f64).min(it.original.len() as f64 / it.rate);
                (Some(it.index), played * it.rate / self.shared.sample_rate as f64)
            }
        }
    }

    pub fn queued_seconds(&self) -> f64 {
        let st = self.shared.lock();
        st.queue.iter().map(|it| it.data.len() - it.pos).sum::<usize>() as f64 / self.shared.sample_rate as f64
    }

    /// Why the output device could not be opened, if it could not.
    pub fn output_error(&self) -> Option<String> {
        self.output_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    // ---- control -------------------------------------------------------

    pub fn enqueue(&self, samples: Vec<f32>, index: usize, pause_after: f64) {
        if !self.ensure_stream() {
            return;
        }
        let pause = (self.shared.sample_rate as f64 * pause_after) as usize;
        let rate = self.rate();
        let data = render(&samples, pause, rate);
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let mut st = self.shared.lock();
        let was_idle = st.queue.is_empty();
        st.queue.push_back(Item { id, index, original: Arc::new(samples), pause, rate, data, pos: 0 });
        if was_idle {
            self.shared.set_current(&mut st, Some(index), false);
        }
    }

    pub fn pause(&self) {
        self.shared.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.shared.paused.store(false, Ordering::Relaxed);
        self.ensure_stream();
    }

    pub fn stop(&self) {
        let mut st = self.shared.lock();
        st.queue.clear();
        self.shared.paused.store(false, Ordering::Relaxed);
        self.shared.set_current(&mut st, None, true);
    }

    /// Move within the queued audio (clamped at the start of the current
    /// segment); used by ±15 s when the target stays inside what is queued.
    pub fn skip_seconds(&self, seconds: f64) {
        let mut st = self.shared.lock();
        let mut frames = (seconds * self.shared.sample_rate as f64 / st.rate) as i64;
        while frames != 0 {
            let Some(it) = st.queue.front_mut() else { break };
            if frames > 0 {
                let left = (it.data.len() - it.pos) as i64;
                if frames < left {
                    it.pos += frames as usize;
                    frames = 0;
                } else {
                    frames -= left;
                    st.queue.pop_front();
                    let next = st.queue.front().map(|i| i.index);
                    self.shared.set_current(&mut st, next, false);
                }
            } else {
                it.pos = (it.pos as i64 + frames).max(0) as usize;
                frames = 0;
            }
        }
    }

    /// Fill one output block (the audio callback calls this; so do tests).
    pub fn pull(&self, frames: usize) -> Vec<f32> {
        let mut out = vec![0.0; frames];
        self.shared.pull_into(&mut out);
        out
    }

    pub fn close(&mut self) {
        self.stop();
        self.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
        let _ = self.shared.events.lock().unwrap_or_else(|e| e.into_inner()).send(Event::Quit);
        if let Some(h) = self.notifier.take() {
            // The last owner may be dropped from inside a segment callback.
            if h.thread().id() != std::thread::current().id() {
                let _ = h.join();
            }
        }
    }

    fn ensure_stream(&self) -> bool {
        if self.output != Output::Device {
            return true;
        }
        let mut stream = self.stream.lock().unwrap_or_else(|e| e.into_inner());
        if stream.is_some() {
            return true;
        }
        let shared = self.shared.clone();
        match device::Stream::open(self.shared.sample_rate, move |buf| shared.pull_into(buf)) {
            Ok(s) => {
                *stream = Some(s);
                *self.output_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                true
            }
            Err(e) => {
                *self.output_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                false
            }
        }
    }
}

impl Drop for SegmentPlayer {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(feature = "device")]
mod device {
    //! The cpal stream lives on its own thread (cpal streams are not `Send`);
    //! dropping `Stream` ends that thread and closes the device.
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample};
    use std::sync::{mpsc, Arc};

    pub struct Stream {
        stop: mpsc::Sender<()>,
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = self.stop.send(());
        }
    }

    /// Streaming linear resampler from the model rate to the device rate.
    struct Resampler<F> {
        pull: F,
        step: f64,
        phase: f64,
        prev: f32,
        cur: f32,
        buf: Vec<f32>,
        at: usize,
    }

    impl<F: FnMut(&mut [f32])> Resampler<F> {
        fn next_source(&mut self) -> f32 {
            if self.at >= self.buf.len() {
                (self.pull)(&mut self.buf);
                self.at = 0;
            }
            self.at += 1;
            self.buf[self.at - 1]
        }

        fn fill(&mut self, out: &mut [f32]) {
            if self.step == 1.0 {
                (self.pull)(out);
                return;
            }
            for o in out {
                *o = self.prev + (self.cur - self.prev) * self.phase as f32;
                self.phase += self.step;
                while self.phase >= 1.0 {
                    self.prev = self.cur;
                    self.cur = self.next_source();
                    self.phase -= 1.0;
                }
            }
        }
    }

    impl Stream {
        pub fn open(rate: u32, pull: impl Fn(&mut [f32]) + Send + Sync + 'static) -> Result<Stream, String> {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (stop, stop_rx) = mpsc::channel::<()>();
            std::thread::Builder::new()
                .name("player-output".into())
                .spawn(move || match build(rate, pull) {
                    Ok(s) => {
                        let _ = ready_tx.send(Ok(()));
                        let _ = stop_rx.recv();
                        drop(s);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                })
                .map_err(|e| e.to_string())?;
            ready_rx.recv().map_err(|e| e.to_string())??;
            Ok(Stream { stop })
        }
    }

    fn build(rate: u32, pull: impl Fn(&mut [f32]) + Send + Sync + 'static) -> Result<cpal::Stream, String> {
        let host = cpal::default_host();
        let pull = Arc::new(pull);
        super::super::open_with_fallback(
            host.default_output_device(),
            || host.output_devices().into_iter().flatten(),
            "No audio output device.",
            |device| open_device(device, rate, pull.clone()),
        )
    }

    fn open_device<F>(device: &cpal::Device, rate: u32, pull: Arc<F>) -> Result<cpal::Stream, String>
    where
        F: Fn(&mut [f32]) + Send + Sync + 'static,
    {
        let def = device.default_output_config().map_err(|e| e.to_string())?;
        // Ask for the model rate first; otherwise take the device default and resample.
        let want: cpal::SampleRate = rate;
        let native = device
            .supported_output_configs()
            .map(|mut it| {
                it.any(|c| {
                    c.sample_format() == def.sample_format()
                        && c.min_sample_rate() <= want
                        && want <= c.max_sample_rate()
                })
            })
            .unwrap_or(false);
        let dev_rate = if native { rate } else { def.sample_rate() };
        let config = cpal::StreamConfig {
            channels: def.channels(),
            sample_rate: dev_rate,
            buffer_size: cpal::BufferSize::Default,
        };
        let rs = Resampler {
            pull: move |buf: &mut [f32]| pull(buf),
            step: rate as f64 / dev_rate as f64,
            phase: 0.0,
            prev: 0.0,
            cur: 0.0,
            buf: vec![0.0; 256],
            at: 256,
        };
        let stream = match def.sample_format() {
            SampleFormat::F32 => run::<f32, _>(device, config, rs),
            SampleFormat::I16 => run::<i16, _>(device, config, rs),
            SampleFormat::U16 => run::<u16, _>(device, config, rs),
            SampleFormat::I32 => run::<i32, _>(device, config, rs),
            other => return Err(format!("Unsupported output sample format {other:?}.")),
        }?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(stream)
    }

    fn run<T, F>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        mut rs: Resampler<F>,
    ) -> Result<cpal::Stream, String>
    where
        T: SizedSample + FromSample<f32>,
        F: FnMut(&mut [f32]) + Send + 'static,
    {
        let channels = config.channels as usize;
        let mut mono = Vec::new();
        device
            .build_output_stream(
                config,
                move |out: &mut [T], _| {
                    mono.resize(out.len() / channels, 0.0);
                    rs.fill(&mut mono);
                    for (frame, v) in out.chunks_mut(channels).zip(&mono) {
                        frame.fill(T::from_sample(*v));
                    }
                },
                |e| eprintln!("audio output error: {e}"),
                None,
            )
            .map_err(|e| e.to_string())
    }
}

#[cfg(not(feature = "device"))]
mod device {
    pub struct Stream;
    impl Stream {
        pub fn open(_rate: u32, _pull: impl Fn(&mut [f32]) + Send + Sync + 'static) -> Result<Stream, String> {
            Err("Built without audio output (the `device` feature).".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn gapless_and_events() {
        let mut p = SegmentPlayer::new(24000, Output::None);
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev = events.clone();
        p.on_segment_change(move |i| ev.lock().unwrap().push(i));
        p.enqueue(vec![1.0; 100], 0, 0.0);
        p.enqueue(vec![0.5; 50], 1, 0.001); // 24 frames of silence
        let out = p.pull(200);
        assert!(out[..100].iter().all(|&v| v == 1.0));
        assert!(out[100..150].iter().all(|&v| v == 0.5));
        assert!(out[150..].iter().all(|&v| v == 0.0));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while events.lock().unwrap().len() < 3 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*events.lock().unwrap(), vec![Some(0), Some(1), None]);
        p.pause();
        p.enqueue(vec![1.0; 10], 2, 0.0);
        assert!(p.pull(10).iter().all(|&v| v == 0.0));
        p.resume();
        assert!(p.pull(10).iter().all(|&v| v == 1.0));
        p.close();
    }

    #[test]
    fn rate_retimes_unstarted_and_skip_and_position() {
        let p = SegmentPlayer::new(1000, Output::None);
        p.enqueue(vec![0.1; 4000], 0, 0.0);
        p.enqueue(vec![0.2; 4000], 1, 0.0);
        p.pull(1000);
        p.set_rate(2.0);
        // The started segment keeps its timing; the next one is halved.
        assert!((p.queued_seconds() - (3.0 + 2.0)).abs() < 1e-9);
        assert_eq!(p.position(), (Some(0), 1.0));
        p.skip_seconds(2.0); // 1 s of output at 2×
        assert_eq!(p.position(), (Some(0), 2.0));
        p.skip_seconds(-10.0);
        assert_eq!(p.position(), (Some(0), 0.0));
        p.skip_seconds(4.0 * 2.0 + 0.5);
        assert_eq!(p.queued_indices(), vec![1]);
        p.set_volume(0.5);
        let mid = &p.pull(1000)[400..600]; // 0.2 at half volume, away from WSOLA's edges
        assert!(mid.iter().all(|v| (v - 0.1).abs() < 0.01), "{:?}", &mid[..4]);
        assert_eq!(p.rate(), 2.0);
        p.set_rate(9.0);
        assert_eq!(p.rate(), 3.0);
    }
}
