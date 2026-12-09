//! App state and behaviour (port of `AppController` in `sarphat/ui/controllers.py`).
//!
//! One entity, `SarphatApp`, owns the core services. Background threads
//! (worker, reader, exporter, downloads) push `UiEvent`s onto a `Bus`; a
//! foreground task drains it every 50 ms and updates the entity.

use crate::i18n::{t, tf};
use crate::input::{InputEvent, TextInput};
use crate::theme::{self, Palette};
use gpui::{
    actions, px, App, AppContext, Context, Entity, FocusHandle, Image, ImageFormat, ListAlignment, ListState,
    PathPromptOptions, Pixels, SharedString, Subscription, Window,
};
use sarphat_core::models::{self, download, ModelSpec};
use sarphat_core::text::paragraphs_of;
use sarphat_core::{BookRecord, Bookmark, EpubBook, Library, Settings};
use sarphat_tts::audio::{voice_clip, Output, SegmentPlayer};
use sarphat_tts::engine::{backend_available, best_backend, usable_installed_backends};
use sarphat_tts::exporter::{self, Exporter, JobStatus, WhilePlaying};
use sarphat_tts::nara::frontend::EnglishWords;
use sarphat_tts::reader::{Change, ReaderModel, SegmentState};
use sarphat_tts::worker::Status;
use sarphat_tts::{EngineOptions, ModelKey, Priority, Voice, Worker};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

actions!(
    sarphat,
    [
        PlayPause,
        NextSentence,
        PrevSentence,
        NextParagraph,
        PrevParagraph,
        NextChapter,
        PrevChapter,
        SpeedUp,
        SpeedDown,
        SkipBack,
        SkipForward,
        ImportBooks,
        OpenSettings,
        ShowShortcuts,
        CloseSheet,
        ToggleContents,
        AddBookmark,
        Quit,
    ]
);

pub const PREVIEW_TEXT: &str = "ဒီနေ့ ရာသီဥတု သာယာပါတယ်။";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Library,
    Reader,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sheet {
    Contents,
    Voice,
    Appearance,
    Export,
    Settings,
    Shortcuts,
    Onboarding,
    AddVoice,
    RecordVoice,
}

/// Small menus that drop down from a button or open at the pointer.
#[derive(Clone, PartialEq, Debug)]
pub enum Menu {
    Sleep,
    Speed,
    Export,
    /// Right-click on a book: id and window position.
    Book(String, gpui::Point<Pixels>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecState {
    Idle,
    Recording,
    Stopped,
}

/// The record-your-voice dialog.
pub struct RecordUi {
    pub state: RecState,
    /// The prepared take (24 kHz mono), after Stop.
    pub take: Vec<f32>,
    pub seconds: f64,
    pub passage: usize,
    /// Read the English passages instead of the Burmese ones (default: Burmese).
    pub english: bool,
    /// Microphone names; index 0 is the system default.
    pub mics: Vec<String>,
    pub error: String,
}

pub enum DlEvent {
    Progress(f64, String),
    Done,
    Cancelled,
    Failed(String),
}

pub enum UiEvent {
    Worker(Status),
    Reader(Change),
    ReachedEnd,
    Export,
    Download(String, DlEvent),
    Error(String),
    Imported(Vec<String>),
    Cover(String, Option<Arc<Image>>),
    Preview((String, String), Vec<f32>),
    VoiceSaved(Result<String, String>),
    Media(crate::media::MediaKey),
}

#[derive(Clone, Default)]
pub struct Bus(Arc<Mutex<Vec<UiEvent>>>);

impl Bus {
    pub fn push(&self, e: UiEvent) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(e);
    }
    fn drain(&self) -> Vec<UiEvent> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// One paragraph of the open chapter, laid out by `reader_view`.
pub struct Para {
    pub text: SharedString,
    /// (segment index, byte range in `text`)
    pub segs: Vec<(usize, Range<usize>)>,
    /// Line-break opportunities (ICU4X), byte offsets.
    pub breaks: Vec<usize>,
    /// Cached layout: (width, font size, font, line byte ranges).
    pub lines: Option<(Pixels, Pixels, SharedString, Vec<Range<usize>>)>,
    pub heading: bool,
}

#[derive(Clone, PartialEq)]
pub enum ModelState {
    Idle,
    Loading(String),
    Ready,
    Error(String),
}

pub struct Download {
    pub cancel: Arc<AtomicBool>,
    pub fraction: f64,
    pub text: String,
}

/// The export form (Export sheet).
pub struct ExportForm {
    /// "chapter", "book" or "range".
    pub scope: &'static str,
    pub from: usize,
    pub to: usize,
    pub folder: PathBuf,
}

pub struct SarphatApp {
    pub focus: FocusHandle,
    pub bus: Bus,
    pub settings: Settings,
    pub library: Arc<Mutex<Library>>,
    pub worker: Arc<Worker>,
    pub player: Arc<SegmentPlayer>,
    pub preview_player: Arc<SegmentPlayer>,
    pub reader: ReaderModel,
    pub exporter: Exporter,
    pub os_dark: bool,

    pub page: Page,
    pub sheet: Option<Sheet>,
    pub toast: Option<(String, Instant)>,
    pub error: String,

    // Library page
    pub search: Entity<TextInput>,
    pub query: String,
    pub covers: HashMap<String, Option<Arc<Image>>>,
    pub importing: bool,

    // Open book
    pub book_id: Option<String>,
    pub book: Option<Arc<EpubBook>>,
    pub chapter: usize,
    pub paras: Vec<Para>,
    pub seg_para: Vec<usize>,
    pub list: ListState,
    pub current: Option<usize>,
    pub follow: bool,
    pub pending_segment: usize,
    pub autoplay: bool,
    pub bookmarks_tab: bool,

    // Model and voices
    pub voices: Vec<Voice>,
    pub model_state: ModelState,
    pub downloads: HashMap<String, Download>,
    pub preview_cache: HashMap<(String, String), Vec<f32>>,
    pub voice_name: Entity<TextInput>,
    pub recorder: Option<voice_clip::Recorder>,
    pub rec: RecordUi,
    /// Voice / quality chips chosen on each model card, not yet downloaded.
    pub chosen: HashMap<&'static str, Vec<&'static str>>,
    pub confirm_delete: Option<&'static str>,

    // UI state
    pub settings_tab: usize,
    pub menu: Option<Menu>,
    /// Library: "all" | "reading" | "finished" | "exported".
    pub lib_filter: &'static str,
    /// Library: "recent" | "title" | "author" | "added".
    pub lib_sort: &'static str,
    pub lib_grid: bool,
    pub confirm_remove: Option<String>,
    /// The voice popover opens under the top bar (true) or above the player.
    pub voice_from_top: bool,
    /// The full-window Now playing view is open.
    pub now_playing: bool,
    /// 0 = sentences, 1 = chapter list.
    pub np_tab: usize,
    pub np_lines: Vec<crate::now_playing::NpLine>,
    pub np_list: ListState,
    pub np_key: (String, usize, usize),
    /// Width of the lyric text column, set each render.
    pub np_width: f32,
    /// The window is full screen (no traffic lights to make room for).
    pub fullscreen: bool,
    pub open_select: Option<&'static str>,
    pub dragging: Option<&'static str>,
    pub while_playing: Arc<Mutex<String>>,

    // Timers
    pub sleep_deadline: Option<Instant>,
    pub sleep_end_of_chapter: bool,
    pub export_form: ExportForm,
    pub media: crate::media::Media,
    _subs: Vec<Subscription>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Line-break opportunities (UAX #14 + ICU4X Burmese dictionary), byte offsets.
/// Breaks right before a grammatical particle (`လုပ်ပြ | သည်။`) are dropped
/// so the particle stays with the word it belongs to.
pub fn line_breaks(text: &str) -> Vec<usize> {
    static SEG: std::sync::OnceLock<icu_segmenter::LineSegmenterBorrowed<'static>> = std::sync::OnceLock::new();
    let raw: Vec<usize> =
        SEG.get_or_init(|| icu_segmenter::LineSegmenter::new_auto(Default::default())).segment_str(text).collect();
    let mut out = Vec::with_capacity(raw.len());
    for (i, &b) in raw.iter().enumerate() {
        let next = raw.get(i + 1).copied().unwrap_or(text.len());
        let after_space = text[..b].ends_with(char::is_whitespace);
        if b > 0 && b < text.len() && !after_space && is_particle(&text[b..next]) {
            continue;
        }
        out.push(b);
    }
    out
}

/// A Burmese particle/suffix that should never start a line.
fn is_particle(token: &str) -> bool {
    const PARTICLES: &[&str] = &[
        "သည်", "သည့်", "မည်", "မည့်", "၏", "၍", "၌", "၎င်း", "ကို", "က", "မှ", "မှာ", "သို့", "နှင့်", "နဲ့", "ဖြင့်",
        "နှင့်အတူ", "၌လည်း", "လည်း", "ပါ", "ပါတယ်", "ပါသည်", "ပြီ", "ပြီး", "တယ်", "တဲ့", "ဘူး", "လား", "လဲ", "သလဲ", "သနည်း",
        "နည်း", "ခဲ့", "ခဲ့သည်", "နေ", "နေသည်", "သော", "ရန်", "အောင်", "တော့", "ပဲ", "ပေ", "ပေါ့", "များ", "တို့", "ကြ",
        "ကြသည်", "ချင်", "နိုင်", "ရ", "ရသည်", "လိုက်", "ထား", "စေ", "မယ်", "မလား", "ဦး", "ရဲ့", "ကော", "ရော", "ဗျာ", "ခင်ဗျာ",
        "ရှင့်", "ရှင်", "နော်", "ဟု", "ဟူ၍", "လျှင်", "ရင်", "သဖြင့်", "သောကြောင့်", "ကြောင့်", "သလို", "ကဲ့သို့",
    ];
    let core = token.trim_end_matches(|c: char| c.is_whitespace() || "။၊,.!?;:\"'”’»)]…".contains(c));
    !core.is_empty() && PARTICLES.contains(&core)
}

/// Code-point range → byte range.
fn byte_range(text: &str, start: usize, end: usize) -> Range<usize> {
    let mut idx = text.char_indices().map(|(b, _)| b).chain(std::iter::once(text.len()));
    let s = idx.nth(start).unwrap_or(text.len());
    let e = if end > start { idx.nth(end - start - 1).unwrap_or(text.len()) } else { s };
    s..e
}

pub fn english_words(mode: &str) -> EnglishWords {
    if mode == "skip" {
        EnglishWords::Skip
    } else {
        EnglishWords::Spell
    }
}

impl SarphatApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = Settings::load();
        crate::i18n::set_language(&settings.ui_language);
        let bus = Bus::default();
        let bus_for_media = bus.clone();
        let library = Arc::new(Mutex::new(Library::open_default()));
        let worker = Arc::new(Worker::default());
        let player = Arc::new(SegmentPlayer::new(24000, Output::Device));
        player.set_rate(settings.speed);
        let preview_player = Arc::new(SegmentPlayer::new(24000, Output::Device));
        let reader = ReaderModel::new(worker.clone(), player.clone());

        let b = bus.clone();
        worker.on_status(move |s| b.push(UiEvent::Worker(s.clone())));
        let b = bus.clone();
        reader.on_change(move |c| b.push(UiEvent::Reader(c)));
        let b = bus.clone();
        reader.on_reached_end(move || b.push(UiEvent::ReachedEnd));

        // Export pauses (or slows) while the reader plays, and reuses a chapter the reader already made.
        let r1 = reader.clone();
        let while_playing = Arc::new(Mutex::new(settings.export_while_playing.clone()));
        let wp = while_playing.clone();
        let r2 = reader.clone();
        let exporter = Exporter::with_reader(
            library.clone(),
            worker.clone(),
            Box::new(move || r1.is_playing() || r1.is_generating()),
            Box::new(move || if *lock(&wp) == "slow" { WhilePlaying::Slow } else { WhilePlaying::Pause }),
            Some(Box::new(move |book: &str, chapter: usize, model: &str, voice: &str| {
                let same = r2.document_id().as_deref() == Some(&format!("{book}#{chapter}"))
                    && r2.model_id() == model
                    && r2.voice().is_some_and(|v| v.id == voice);
                if !same {
                    return None;
                }
                r2.audio_for_export().map(|v| v.into_iter().map(|(a, p)| (a.as_ref().clone(), p)).collect())
            })),
        );
        let b = bus.clone();
        exporter.on_change(move |_| b.push(UiEvent::Export));

        let search = cx.new(|cx| TextInput::new(t("Search title or author"), cx));
        let voice_name = cx.new(|cx| TextInput::new(t("Voice name"), cx));
        let mut subs = vec![cx.subscribe(&search, |this: &mut Self, _, ev: &InputEvent, cx| {
            if let InputEvent::Changed(q) = ev {
                this.query = q.clone();
                cx.notify();
            }
        })];
        subs.push(cx.observe_window_appearance(window, |this, window, cx| {
            this.os_dark =
                matches!(window.appearance(), gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark);
            cx.notify();
        }));

        let os_dark = matches!(window.appearance(), gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark);
        let export_folder = if settings.export_folder.is_empty() {
            dirs_music().join("Sarphat")
        } else {
            PathBuf::from(&settings.export_folder)
        };
        let onboarded = settings.onboarded;
        let follow = settings.follow_along;
        let mut app = SarphatApp {
            focus: cx.focus_handle(),
            bus,
            settings,
            library,
            worker,
            player,
            preview_player,
            reader,
            exporter,
            os_dark,
            page: Page::Library,
            sheet: if onboarded { None } else { Some(Sheet::Onboarding) },
            toast: None,
            error: String::new(),
            search,
            query: String::new(),
            covers: HashMap::new(),
            importing: false,
            book_id: None,
            book: None,
            chapter: 0,
            paras: Vec::new(),
            seg_para: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(1200.)),
            current: None,
            follow,
            pending_segment: 0,
            autoplay: false,
            bookmarks_tab: false,
            voices: Vec::new(),
            model_state: ModelState::Idle,
            downloads: HashMap::new(),
            preview_cache: HashMap::new(),
            voice_name,
            recorder: None,
            rec: RecordUi {
                state: RecState::Idle,
                take: Vec::new(),
                seconds: 0.0,
                passage: 0,
                english: false,
                mics: Vec::new(),
                error: String::new(),
            },
            chosen: HashMap::new(),
            confirm_delete: None,
            settings_tab: 0,
            menu: None,
            lib_filter: "all",
            lib_sort: "recent",
            lib_grid: true,
            confirm_remove: None,
            voice_from_top: false,
            now_playing: false,
            np_tab: 0,
            np_lines: Vec::new(),
            np_list: ListState::new(0, ListAlignment::Top, px(1600.)),
            np_key: (String::new(), usize::MAX, 0),
            np_width: 600.,
            fullscreen: false,
            open_select: None,
            dragging: None,
            while_playing: while_playing.clone(),
            sleep_deadline: None,
            sleep_end_of_chapter: false,
            export_form: ExportForm { scope: "chapter", from: 0, to: 0, folder: export_folder },
            media: crate::media::Media::new(bus_for_media),
            _subs: subs,
        };
        app.apply_input_colors(cx);
        app.keep_playing_on_close(window, cx);
        let model = app.settings.model_id.clone();
        app.select_model(&model, true);
        app.load_covers();
        app.start_pump(cx);
        // Dev aid: open a dialog at launch (settings:N, record, addvoice, shortcuts).
        if let Ok(v) = std::env::var("SARPHAT_SHEET") {
            app.sheet = None;
            match v.split_once(':').unwrap_or((v.as_str(), "0")) {
                ("settings", n) => app.open_settings(n.parse().unwrap_or(0)),
                ("record", _) => app.open_record(),
                ("addvoice", _) => app.sheet = Some(Sheet::AddVoice),
                ("shortcuts", _) => app.sheet = Some(Sheet::Shortcuts),
                ("reader", what) => {
                    if let Some(id) = app.books().first().map(|b| b.id.clone()) {
                        app.open_book(&id, false, cx);
                        app.sheet = match what {
                            "voice" => Some(Sheet::Voice),
                            "appearance" => Some(Sheet::Appearance),
                            "export" => {
                                app.open_export();
                                Some(Sheet::Export)
                            }
                            _ => None,
                        };
                    }
                }
                ("nowplaying", what) => {
                    if let Some(id) = app.books().first().map(|b| b.id.clone()) {
                        app.open_book(&id, false, cx);
                        app.now_playing = true;
                        app.np_tab = usize::from(what == "chapters");
                    }
                }
                _ => {}
            }
        }
        if std::env::var_os("SARPHAT_SMOKE").is_some() {
            app.smoke(cx);
        }
        app
    }

    /// `SARPHAT_SMOKE=1`: open the first book, read it silently, log, quit.
    /// A scripted check of the whole app path without looking at the window.
    fn smoke(&mut self, cx: &mut Context<Self>) {
        self.sheet = None;
        self.player.set_volume(0.0);
        cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let mut opened = false;
            let mut last = None;
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let done = this
                    .update(cx, |app, cx| {
                        if !opened && app.model_state == ModelState::Ready {
                            opened = true;
                            let first = app.books().first().map(|b| b.id.clone());
                            match first {
                                Some(id) => {
                                    println!("SMOKE open {id}");
                                    app.open_book(&id, true, cx);
                                    println!(
                                        "SMOKE chapter {} paragraphs {} segments {}",
                                        app.chapter,
                                        app.paras.len(),
                                        app.seg_para.len()
                                    );
                                }
                                None => {
                                    println!("SMOKE no books");
                                    return true;
                                }
                            }
                        }
                        if app.current != last {
                            last = app.current;
                            let (e, t) = app.elapsed_total();
                            println!(
                                "SMOKE playing {:?} chapter {} elapsed {e:.1}/{t:.1}s rtf {:.3}",
                                app.current,
                                app.chapter,
                                app.reader.real_time_factor()
                            );
                        }
                        if !app.error.is_empty() {
                            println!("SMOKE error {}", app.error);
                            app.error.clear();
                        }
                        let s = started.elapsed().as_secs();
                        (opened && app.current.unwrap_or(0) >= 2) || s > 60
                    })
                    .unwrap_or(true);
                if done {
                    println!(
                        "SMOKE done after {:.1}s, model {:?}",
                        started.elapsed().as_secs_f64(),
                        this.update(cx, |a, _| format!("{:?}", a.model_state == ModelState::Ready)).ok()
                    );
                    let _ = cx.update(|cx| cx.quit());
                    break;
                }
            }
        })
        .detach();
    }

    pub fn palette(&self) -> Palette {
        theme::palette(&self.settings.theme, self.os_dark)
    }

    fn apply_input_colors(&self, cx: &mut Context<Self>) {
        let p = self.palette();
        for input in [&self.search, &self.voice_name] {
            input.update(cx, |i, _| i.set_colors(p.text, p.muted, p.accent));
        }
    }

    fn start_pump(&self, cx: &mut Context<Self>) {
        let bus = self.bus.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(50)).await;
            let events = bus.drain();
            let ok = this.update(cx, |app, cx| {
                for e in events {
                    app.handle(e, cx);
                }
                app.tick(cx);
            });
            if ok.is_err() {
                break;
            }
        })
        .detach();
    }

    fn handle(&mut self, e: UiEvent, cx: &mut Context<Self>) {
        match e {
            UiEvent::Worker(s) => {
                let ready = matches!(s, Status::Ready(_));
                self.model_state = match s {
                    Status::Loading(m) => ModelState::Loading(m),
                    Status::Ready(_) => {
                        self.voices = self.worker.info().voices;
                        ModelState::Ready
                    }
                    Status::Error(e) => ModelState::Error(e),
                    Status::Idle => ModelState::Idle,
                };
                if ready && std::mem::take(&mut self.autoplay) {
                    let n = self.pending_segment;
                    self.read_from(n, cx);
                }
            }
            UiEvent::Reader(c) => self.on_reader_change(c),
            UiEvent::ReachedEnd => self.on_reached_end(cx),
            UiEvent::Export => {}
            UiEvent::Download(id, ev) => match ev {
                DlEvent::Progress(f, text) => {
                    if let Some(d) = self.downloads.get_mut(&id) {
                        d.fraction = f;
                        d.text = text;
                    }
                }
                DlEvent::Done => {
                    self.downloads.remove(&id);
                    self.show_toast(tf("%1 is ready.", &[models::get(&id).map(|s| s.display_name).unwrap_or(&id)]));
                    if id == self.settings.model_id {
                        self.select_model(&id, true);
                    }
                }
                DlEvent::Cancelled => {
                    self.downloads.remove(&id);
                }
                DlEvent::Failed(e) => {
                    self.downloads.remove(&id);
                    self.set_error(tf("Download failed: %1", &[&e]));
                }
            },
            UiEvent::Error(s) => self.set_error(s),
            UiEvent::Imported(ids) => {
                self.importing = false;
                if !ids.is_empty() {
                    self.show_toast(tf("Imported %1 book(s).", &[&ids.len().to_string()]));
                }
                self.load_covers();
            }
            UiEvent::Cover(id, img) => {
                self.covers.insert(id, img);
            }
            UiEvent::Preview(key, samples) => {
                self.preview_cache.insert(key, samples.clone());
                self.play_preview(samples);
            }
            UiEvent::VoiceSaved(r) => match r {
                Ok(name) => {
                    if matches!(self.sheet, Some(Sheet::AddVoice | Sheet::RecordVoice)) {
                        self.sheet = None;
                    }
                    self.show_toast(tf("Added voice %1.", &[&name]));
                    // Start the next "Add my voice" with an empty name.
                    self.voice_name.update(cx, |input, cx| input.set_text("", cx));
                    // The loaded engine listed its voices once, at load time:
                    // ask it again so the new clip shows up.
                    if self.worker.info().model.as_ref().is_some_and(|k| k.model_id == "howard-0.6b") {
                        let _ = self.worker.refresh_voices();
                    } else {
                        let id = self.settings.model_id.clone();
                        self.select_model(&id, true);
                    }
                }
                Err(e) => self.set_error(e),
            },
            UiEvent::Media(k) => {
                use crate::media::MediaKey;
                match k {
                    MediaKey::Toggle => self.play_pause(cx),
                    MediaKey::Play if !self.reader.is_playing() => self.play_pause(cx),
                    MediaKey::Pause | MediaKey::Stop if self.reader.is_playing() => self.reader.toggle_pause(),
                    MediaKey::Next => self.reader.next(),
                    MediaKey::Previous => self.reader.previous(),
                    _ => {}
                }
            }
        }
        cx.notify();
    }

    /// Every 50 ms: sleep timer, toasts, Now Playing, redraw while audio plays.
    fn tick(&mut self, cx: &mut Context<Self>) {
        let playing = if self.player.is_active() { Some(!self.player.is_paused()) } else { None };
        match (self.record(), self.book.as_ref().and_then(|b| b.chapters.get(self.chapter))) {
            (Some(r), Some(ch)) => {
                let chapter = ch.title.clone();
                self.media.update(&r.title, &chapter, &r.author, playing)
            }
            _ => self.media.update("", "", "", None),
        }
        if let Some(d) = self.sleep_deadline {
            if Instant::now() >= d {
                self.sleep_deadline = None;
                if self.player.is_active() && !self.player.is_paused() {
                    self.reader.toggle_pause();
                }
                self.show_toast(t("Sleep timer: paused."));
            }
        }
        if self.recorder.as_ref().is_some_and(|r| r.seconds() >= voice_clip::MAX_SECONDS) {
            self.stop_recording(cx);
        }
        if self.toast.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(4)) {
            self.toast = None;
            cx.notify();
        }
        if self.reader.is_playing()
            || self.recorder.is_some()
            || self.preview_player.is_active()
            || !self.downloads.is_empty()
            || !self.exporter.active_jobs().is_empty()
        {
            cx.notify();
        }
    }

    pub fn show_toast(&mut self, s: impl Into<String>) {
        self.toast = Some((s.into(), Instant::now()));
    }

    pub fn set_error(&mut self, s: impl Into<String>) {
        let s = s.into();
        self.error = s.clone();
        self.toast = Some((s, Instant::now()));
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            self.set_error(tf("Couldn't save settings: %1", &[&e.to_string()]));
        }
    }

    pub fn set_setting(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Settings)) {
        f(&mut self.settings);
        *lock(&self.while_playing) = self.settings.export_while_playing.clone();
        crate::i18n::set_language(&self.settings.ui_language);
        self.save_settings();
        self.apply_input_colors(cx);
        self.invalidate_layout();
        cx.notify();
    }

    pub fn invalidate_layout(&mut self) {
        for p in &mut self.paras {
            p.lines = None;
        }
        let n = self.paras.len();
        self.list.splice(0..n, n);
    }

    // ================================================================
    // Library
    // ================================================================

    pub fn books(&self) -> Vec<BookRecord> {
        let lib = lock(&self.library);
        let q = self.query.to_lowercase();
        let mut books: Vec<BookRecord> = lib
            .books
            .iter()
            .filter(|b| q.is_empty() || b.title.to_lowercase().contains(&q) || b.author.to_lowercase().contains(&q))
            .filter(|b| match self.lib_filter {
                "reading" => !b.finished && (b.last_opened > 0.0 || b.progress() > 0.0),
                "finished" => b.finished,
                "exported" => !b.exported.is_empty(),
                _ => true,
            })
            .cloned()
            .collect();
        match self.lib_sort {
            "title" => books.sort_by_key(|b| b.title.to_lowercase()),
            "author" => books.sort_by_key(|b| b.author.to_lowercase()),
            "added" => books.sort_by(|a, b| b.added.total_cmp(&a.added)),
            _ => books.sort_by(|a, b| b.last_opened.max(b.added).total_cmp(&a.last_opened.max(a.added))),
        }
        books
    }

    /// Up to three recently opened, unfinished books (the Continue row).
    pub fn continue_books(&self) -> Vec<BookRecord> {
        lock(&self.library).recent(3).into_iter().filter(|b| !b.finished).cloned().collect()
    }

    pub fn set_finished(&mut self, id: &str, finished: bool, cx: &mut Context<Self>) {
        let _ = lock(&self.library).update(id, |r| r.finished = finished);
        cx.notify();
    }

    /// Space to leave at the left of a top bar for the macOS window buttons.
    pub fn lights_inset(&self) -> f32 {
        if cfg!(target_os = "macos") && !self.fullscreen {
            80.
        } else {
            0.
        }
    }

    /// Text of the sentence being read, if any.
    pub fn current_sentence(&self) -> Option<String> {
        let i = self.current?;
        self.reader.segments().get(i).map(|s| s.text().to_string())
    }

    fn load_covers(&self) {
        let lib = self.library.clone();
        let bus = self.bus.clone();
        let known: Vec<String> = self.covers.keys().cloned().collect();
        std::thread::spawn(move || {
            let ids: Vec<String> =
                lock(&lib).books.iter().map(|b| b.id.clone()).filter(|id| !known.contains(id)).collect();
            for id in ids {
                let book = lock(&lib).book(&id);
                let img = book.ok().and_then(|b| b.cover_bytes()).map(|(bytes, mime)| {
                    let fmt = match mime {
                        "image/png" => ImageFormat::Png,
                        "image/gif" => ImageFormat::Gif,
                        "image/webp" => ImageFormat::Webp,
                        _ => ImageFormat::Jpeg,
                    };
                    Arc::new(Image::from_bytes(fmt, bytes))
                });
                bus.push(UiEvent::Cover(id, img));
            }
        });
    }

    pub fn import_dialog(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t("Import").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |app, cx| app.import(paths, cx));
            }
        })
        .detach();
    }

    pub fn import(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> =
            paths.into_iter().filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("epub"))).collect();
        if paths.is_empty() {
            self.set_error(t("Only EPUB files can be imported."));
            cx.notify();
            return;
        }
        self.importing = true;
        let lib = self.library.clone();
        let bus = self.bus.clone();
        std::thread::spawn(move || {
            let mut ids = Vec::new();
            for p in paths {
                match lock(&lib).import_book(&p, false) {
                    Ok(r) => ids.push(r.id),
                    Err(e) => bus.push(UiEvent::Error(tf(
                        "Couldn't import %1: %2",
                        &[&p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), &e.to_string()],
                    ))),
                }
            }
            bus.push(UiEvent::Imported(ids));
        });
        cx.notify();
    }

    pub fn remove_book(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.book_id.as_deref() == Some(id) {
            self.close_book(cx);
        }
        let r = lock(&self.library).remove(id);
        if let Err(e) = r {
            self.set_error(e.to_string());
        }
        self.covers.remove(id);
        cx.notify();
    }

    pub fn record(&self) -> Option<BookRecord> {
        let id = self.book_id.as_ref()?;
        lock(&self.library).record(id).cloned()
    }

    // ================================================================
    // Book and chapters
    // ================================================================

    pub fn open_book(&mut self, id: &str, autoplay: bool, cx: &mut Context<Self>) {
        let (rec, book) = {
            let lib = lock(&self.library);
            (lib.record(id).cloned(), lib.book(id))
        };
        let Some(rec) = rec else { return };
        let book = match book {
            Ok(b) => b,
            Err(e) => {
                self.set_error(tf("Couldn't open the book: %1", &[&e.to_string()]));
                cx.notify();
                return;
            }
        };
        self.save_position();
        self.reader.stop_all();
        self.book_id = Some(id.to_string());
        let _ = lock(&self.library).mark_opened(id);
        self.book = Some(book.clone());
        self.page = Page::Reader;
        self.sheet = None;
        // The Nara engine reads English words per book.
        if self.settings.model_id == "nara-mini-v1" {
            let m = self.settings.model_id.clone();
            self.select_model(&m, true);
        }
        let ch = rec.last_chapter.min(book.chapters.len().saturating_sub(1));
        self.open_chapter(ch, rec.last_segment, autoplay, cx);
    }

    pub fn close_book(&mut self, cx: &mut Context<Self>) {
        self.save_position();
        self.reader.close();
        self.book_id = None;
        self.book = None;
        self.paras.clear();
        self.seg_para.clear();
        self.current = None;
        self.page = Page::Library;
        self.sheet = None;
        cx.notify();
    }

    pub fn open_chapter(&mut self, n: usize, segment: usize, autoplay: bool, cx: &mut Context<Self>) {
        let Some(book) = self.book.clone() else { return };
        let Some(id) = self.book_id.clone() else { return };
        let n = n.min(book.chapters.len().saturating_sub(1));
        let Some(chapter) = book.chapters.get(n) else { return };
        self.chapter = n;
        if let Err(e) = self.reader.open(&chapter.text, &format!("{id}#{n}"), Some(&self.settings.model_id)) {
            self.set_error(e);
        }
        if let Some(v) = self.current_voice() {
            self.reader.set_voice_only(v);
        }
        self.reader.set_paragraph_pause(self.settings.paragraph_pause_seconds());
        // Paragraphs and their segments, as byte ranges.
        let texts = paragraphs_of(&chapter.text);
        let title = chapter.title.trim();
        self.paras = texts
            .iter()
            .enumerate()
            .map(|(i, t)| Para {
                text: SharedString::from(t.to_string()),
                segs: Vec::new(),
                breaks: line_breaks(t),
                lines: None,
                heading: i == 0 && !title.is_empty() && t.trim() == title,
            })
            .collect();
        self.seg_para.clear();
        for s in self.reader.segments() {
            let p = s.seg.paragraph;
            if let Some(para) = self.paras.get_mut(p) {
                let r = byte_range(&para.text, s.seg.char_start, s.seg.char_end);
                para.segs.push((s.index(), r));
            }
            self.seg_para.push(p);
        }
        let count = self.seg_para.len();
        self.pending_segment = segment.min(count.saturating_sub(1));
        self.current = None;
        self.list = ListState::new(self.paras.len(), ListAlignment::Top, px(1200.));
        if self.pending_segment > 0 {
            if let Some(&p) = self.seg_para.get(self.pending_segment) {
                self.list.scroll_to(gpui::ListOffset { item_ix: p, offset_in_item: px(0.) });
            }
        }
        let _ = lock(&self.library).set_position(&id, n, self.pending_segment, Some(0.0));
        if autoplay {
            let s = self.pending_segment;
            self.read_from(s, cx);
        }
        cx.notify();
    }

    pub fn next_chapter(&mut self, delta: i64, cx: &mut Context<Self>) {
        let Some(book) = &self.book else { return };
        let n = self.chapter as i64 + delta;
        if n >= 0 && (n as usize) < book.chapters.len() {
            let was_playing = self.reader.is_playing() || self.reader.is_generating();
            self.save_position();
            self.open_chapter(n as usize, 0, was_playing, cx);
        }
    }

    pub fn save_position(&self) {
        let Some(id) = &self.book_id else { return };
        let seg = self.reader.playing_index().unwrap_or(self.pending_segment);
        let _ = lock(&self.library).set_position(id, self.chapter, seg, None);
    }

    // ================================================================
    // Playback
    // ================================================================

    pub fn current_voice(&self) -> Option<Voice> {
        let vid = self.settings.voice_for(&self.settings.model_id).to_string();
        self.voices.iter().find(|v| v.id == vid).or(self.voices.first()).cloned()
    }

    fn ensure_model_ready(&mut self) -> bool {
        let Some(spec) = models::get(&self.settings.model_id) else { return false };
        if usable_installed_backends(spec).is_empty() {
            self.set_error(tf("%1 isn't downloaded yet — open Voices & Models.", &[spec.display_name]));
            self.open_settings(1);
            return false;
        }
        true
    }

    pub fn read_from(&mut self, n: usize, cx: &mut Context<Self>) {
        if !self.ensure_model_ready() {
            cx.notify();
            return;
        }
        match self.current_voice() {
            Some(v) => self.reader.set_voice_only(v),
            None => {
                match &self.model_state {
                    ModelState::Error(e) => self.set_error(e.clone()),
                    ModelState::Loading(_) => {
                        // Still loading: start once the voices arrive.
                        self.autoplay = true;
                        self.pending_segment = n;
                    }
                    _ => self.set_error(t("No voice is installed for this model.")),
                }
                cx.notify();
                return;
            }
        }
        self.follow = true;
        self.preview_player.stop();
        self.reader.start_reading(n);
        cx.notify();
    }

    pub fn play_pause(&mut self, cx: &mut Context<Self>) {
        if self.reader.segment_count() == 0 {
            return;
        }
        if !self.player.is_active() && !self.reader.is_generating() {
            let first = self.reader.playing_index().unwrap_or(self.pending_segment);
            self.read_from(first, cx);
            return;
        }
        self.reader.toggle_pause();
        cx.notify();
    }

    pub fn set_speed(&mut self, value: f64, cx: &mut Context<Self>) {
        let v = (value.clamp(0.5, 3.0) / 0.05).round() * 0.05;
        self.reader.set_rate(v);
        self.preview_player.set_rate(v);
        self.settings.speed = v;
        self.save_settings();
        cx.notify();
    }

    pub fn set_sleep(&mut self, minutes: i64) {
        self.sleep_end_of_chapter = minutes == -1;
        self.sleep_deadline = (minutes > 0).then(|| Instant::now() + Duration::from_secs(minutes as u64 * 60));
    }

    fn on_reader_change(&mut self, c: Change) {
        if c == Change::Playing {
            let i = self.reader.playing_index();
            self.set_current(i);
            if let (Some(i), Some(id)) = (i, &self.book_id) {
                let _ = lock(&self.library).set_position(id, self.chapter, i, None);
            }
        }
        if c == Change::Segment {
            self.record_rtf();
        }
    }

    /// Move the highlight; follow it when follow-along is on.
    pub fn set_current(&mut self, seg: Option<usize>) {
        let old = self.current.and_then(|s| self.seg_para.get(s).copied());
        self.current = seg;
        let new = seg.and_then(|s| self.seg_para.get(s).copied());
        // Decide on following before the splice below: a spliced paragraph
        // forgets its height, so GPUI would think it is 0px tall and never
        // scroll to reveal it (the last paragraphs of a chapter stayed hidden).
        if let (Some(p), true) = (new, self.follow) {
            let view = self.list.viewport_bounds();
            let shown = self
                .list
                .bounds_for_item(p)
                .is_some_and(|b| b.top() >= view.top() - px(1.) && b.bottom() <= view.bottom() + px(1.));
            if !shown {
                // Bring the playing paragraph to the top; at the end of the
                // chapter GPUI stops at the last screenful.
                self.list.scroll_to(gpui::ListOffset { item_ix: p, offset_in_item: px(0.) });
            }
        }
        for ix in old.into_iter().chain(new) {
            if ix < self.paras.len() {
                self.list.splice(ix..ix + 1, 1);
            }
        }
        if self.now_playing && seg.is_some() {
            self.scroll_np_to_current();
        }
    }

    fn on_reached_end(&mut self, cx: &mut Context<Self>) {
        if self.sleep_end_of_chapter {
            self.sleep_end_of_chapter = false;
            return;
        }
        let Some(book) = self.book.clone() else { return };
        if self.chapter + 1 < book.chapters.len() {
            self.save_position();
            let n = self.chapter + 1;
            self.open_chapter(n, 0, true, cx);
        } else if let Some(id) = &self.book_id {
            let _ = lock(&self.library).update(id, |r| r.finished = true);
            self.show_toast(t("Finished the book."));
        }
    }

    fn record_rtf(&mut self) {
        if self.reader.ready_count() < 3 {
            return;
        }
        let rtf = self.reader.real_time_factor();
        let backend = self.worker.info().model.and_then(|m| m.backend).unwrap_or_default();
        let key = format!("{}/{backend}", self.settings.model_id);
        if (self.settings.measured_rtf.get(&key).copied().unwrap_or(0.0) - rtf).abs() > 0.05 {
            self.settings.measured_rtf.insert(key, (rtf * 1000.0).round() / 1000.0);
            let _ = self.settings.save();
        }
    }

    /// (elapsed, total) seconds of the chapter at the current speed's source time.
    pub fn elapsed_total(&self) -> (f64, f64) {
        let segs = self.reader.segments();
        if segs.is_empty() {
            return (0.0, 0.0);
        }
        let spc = self.reader.seconds_per_char();
        let lens: Vec<f64> = segs
            .iter()
            .map(|s| {
                let a = if s.state == SegmentState::Ready { s.seconds } else { s.text().chars().count() as f64 * spc };
                a + s.seg.pause_after
            })
            .collect();
        let total: f64 = lens.iter().sum();
        let (idx, offset) = self.player.position();
        match idx.or(self.reader.playing_index()) {
            None => (0.0, total),
            Some(i) => (lens[..i.min(lens.len())].iter().sum::<f64>() + offset, total),
        }
    }

    pub fn add_bookmark(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.book_id.clone() else { return };
        let seg = self.reader.playing_index().unwrap_or(self.pending_segment);
        let text = self.reader.segments().get(seg).map(|s| s.text().to_string()).unwrap_or_default();
        let mark = Bookmark::new(self.chapter, seg, text);
        let _ = lock(&self.library).add_bookmark(&id, mark);
        if let Some(&p) = self.seg_para.get(seg) {
            self.list.splice(p..p + 1, 1);
        }
        self.show_toast(t("Bookmark added."));
        cx.notify();
    }

    pub fn remove_bookmark(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(id) = self.book_id.clone() {
            let _ = lock(&self.library).remove_bookmark(&id, index);
            self.invalidate_layout();
        }
        cx.notify();
    }

    pub fn jump_to(&mut self, chapter: usize, segment: usize, cx: &mut Context<Self>) {
        self.sheet = None;
        if chapter != self.chapter {
            self.save_position();
            self.open_chapter(chapter, segment, false, cx);
        } else {
            self.pending_segment = segment;
            if let Some(&p) = self.seg_para.get(segment) {
                self.list.scroll_to(gpui::ListOffset { item_ix: p, offset_in_item: px(0.) });
            }
        }
        cx.notify();
    }

    // ================================================================
    // Models and voices
    // ================================================================

    pub fn backend_for(&self, spec: &ModelSpec) -> &'static str {
        spec.backend_names()
            .find(|b| *b == self.settings.backend && backend_available(b).0)
            .or_else(|| best_backend(spec))
            .or_else(|| spec.backend_names().next())
            .unwrap_or("onnx")
    }

    pub fn select_model(&mut self, model_id: &str, initial: bool) {
        let Some(spec) = models::get(model_id) else { return };
        self.settings.model_id = spec.id.into();
        let backend = self.backend_for(spec);
        self.voices.clear();
        let (avail, why) = backend_available(backend);
        if download::is_installed(spec, backend, None) {
            if avail {
                let english = self.record().map(|r| r.english_words).unwrap_or_else(|| "spell".into());
                let key = ModelKey {
                    model_id: spec.id.into(),
                    backend: Some(backend.into()),
                    options: EngineOptions {
                        english_words: english_words(&english),
                        quant: (backend == "gguf").then(|| self.settings.howard_quant.clone()),
                        ..Default::default()
                    },
                };
                // Already loaded with these options: keep it.
                if self.worker.info().model.as_ref() == Some(&key) {
                    self.voices = self.worker.info().voices;
                    self.model_state = ModelState::Ready;
                } else {
                    self.model_state = ModelState::Loading(tf("Loading %1…", &[spec.display_name]));
                    let _ = self.worker.set_model(key);
                }
            } else {
                self.model_state = ModelState::Error(why);
            }
        } else {
            self.model_state = ModelState::Idle;
        }
        if !initial {
            self.save_settings();
        }
    }

    pub fn set_model(&mut self, model_id: &str, cx: &mut Context<Self>) {
        if model_id == self.settings.model_id {
            return;
        }
        let had_voice = self.current_voice().is_some();
        let playing = self.reader.playing_index();
        self.reader.cancel_generation();
        self.select_model(model_id, false);
        if had_voice && self.reader.segment_count() > 0 {
            self.reader.stop_all();
            // Re-split for the new model's segment limits and continue where we were.
            let ch = self.chapter;
            let seg = playing.unwrap_or(self.pending_segment);
            self.open_chapter(ch, seg, playing.is_some(), cx);
        }
        cx.notify();
    }

    pub fn set_voice(&mut self, voice_id: &str, cx: &mut Context<Self>) {
        let model = self.settings.model_id.clone();
        let cur = self.settings.voice_for(&model).to_string();
        if !cur.is_empty() && cur != voice_id {
            self.settings.previous_voices.insert(model.clone(), cur);
        }
        self.settings.voices.insert(model.clone(), voice_id.into());
        self.save_settings();
        if let Some(v) = self.current_voice() {
            if self.reader.segment_count() > 0 {
                if let Err(e) = self.reader.set_voice(&model, v) {
                    self.set_error(e);
                }
            }
        }
        cx.notify();
    }

    pub fn set_english_words(&mut self, mode: &str, cx: &mut Context<Self>) {
        if let Some(id) = &self.book_id {
            let _ = lock(&self.library).update(id, |r| r.english_words = mode.into());
        }
        if self.settings.model_id == "nara-mini-v1" {
            let id = self.settings.model_id.clone();
            let playing = self.reader.playing_index();
            self.select_model(&id, true);
            if let (Some(v), true) = (self.current_voice(), self.reader.segment_count() > 0) {
                let _ = self.reader.set_voice(&id, v);
            }
            if let Some(i) = playing {
                self.reader.start_reading(i);
            }
        }
        cx.notify();
    }

    fn play_preview(&mut self, samples: Vec<f32>) {
        if self.reader.is_playing() {
            self.reader.toggle_pause();
        }
        self.preview_player.stop();
        self.preview_player.set_rate(self.player.rate());
        self.preview_player.enqueue(samples, 0, 0.0);
        if let Some(e) = self.preview_player.output_error() {
            self.set_error(e);
        }
    }

    pub fn preview_voice(&mut self, voice_id: &str, cx: &mut Context<Self>) {
        if !self.ensure_model_ready() {
            return;
        }
        let Some(voice) = self.voices.iter().find(|v| v.id == voice_id).cloned() else { return };
        let key = (self.settings.model_id.clone(), voice_id.to_string());
        if let Some(a) = self.preview_cache.get(&key).cloned() {
            self.play_preview(a);
            return;
        }
        self.show_toast(tf("Preparing a sample of %1…", &[&voice.name]));
        let ticket = self.worker.synthesize(PREVIEW_TEXT, &voice, Priority::PREVIEW, None);
        let bus = self.bus.clone();
        std::thread::spawn(move || match ticket.wait() {
            Ok(s) => bus.push(UiEvent::Preview(key, s.samples)),
            Err(e) => bus.push(UiEvent::Error(tf("Couldn't preview %1: %2", &[&voice.name, &e.to_string()]))),
        });
        cx.notify();
    }

    pub fn play_sample(&mut self, model_id: &str) {
        let Some(bytes) = crate::assets::bytes(&format!("samples/{model_id}.mp3")) else { return };
        let dir = std::env::temp_dir().join("sarphat-samples");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join(format!("{model_id}.mp3"));
        if std::fs::write(&f, &bytes).is_ok() {
            if let Ok((data, sr)) = voice_clip::decode(&f) {
                let data = voice_clip::resample(&data, sr, 24000);
                self.preview_player.stop();
                self.preview_player.enqueue(data, 0, 0.0);
                if let Some(e) = self.preview_player.output_error() {
                    self.set_error(e);
                }
            }
        }
    }

    pub fn download_model(&mut self, model_id: &str, group: Option<Vec<&'static str>>, cx: &mut Context<Self>) {
        let Some(spec) = models::get(model_id) else { return };
        let backend = self.backend_for(spec);
        let Some(bf) = spec.backend(backend) else { return };
        let groups: Option<Vec<&'static str>> = match (group.filter(|g| !g.is_empty()), bf.group_mode) {
            (Some(g), _) => Some(g),
            (None, models::GroupMode::One) => bf
                .group_names()
                .find(|g| *g == self.settings.howard_quant)
                .map(|g| vec![g])
                .or(Some(download::default_groups(bf))),
            _ => None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.downloads
            .insert(model_id.into(), Download { cancel: cancel.clone(), fraction: 0.0, text: t("Connecting…") });
        let bus = self.bus.clone();
        let id = model_id.to_string();
        std::thread::spawn(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            let r = download::download(
                spec,
                backend,
                groups.as_deref(),
                |p| {
                    if last.elapsed() < Duration::from_millis(200) {
                        return;
                    }
                    last = Instant::now();
                    let speed = if p.bytes_per_second > 0.0 {
                        format!(" · {}/s", crate::widgets::fmt_bytes(p.bytes_per_second as u64))
                    } else {
                        String::new()
                    };
                    let eta =
                        p.eta_seconds().map(|s| format!(" · {} left", crate::widgets::fmt_long(s))).unwrap_or_default();
                    let text = format!(
                        "{} of {}{speed}{eta}",
                        crate::widgets::fmt_bytes(p.done),
                        crate::widgets::fmt_bytes(p.total)
                    );
                    bus.push(UiEvent::Download(id.clone(), DlEvent::Progress(p.fraction(), text)));
                },
                &cancel,
            );
            bus.push(UiEvent::Download(
                id,
                match r {
                    Ok(_) => DlEvent::Done,
                    Err(download::DownloadError::Cancelled) => DlEvent::Cancelled,
                    Err(e) => DlEvent::Failed(e.to_string()),
                },
            ));
        });
        cx.notify();
    }

    pub fn cancel_download(&mut self, model_id: &str) {
        if let Some(d) = self.downloads.get(model_id) {
            d.cancel.store(true, Ordering::SeqCst);
        }
    }

    pub fn delete_model(&mut self, model_id: &str, cx: &mut Context<Self>) {
        let Some(spec) = models::get(model_id) else { return };
        if model_id == self.settings.model_id {
            self.reader.stop_all();
            let _ = self.worker.unload().wait_timeout(Duration::from_secs(10));
        }
        // Every engine's files, including ones this computer no longer uses
        // (e.g. Howard GGUF from before Howard moved to MLX on Apple silicon).
        for backend in spec.backend_names() {
            if download::is_installed(spec, backend, None) || download::backend_dir(spec.id, backend).exists() {
                if let Err(e) = download::remove(spec, Some(backend), None) {
                    self.set_error(e.to_string());
                }
            }
        }
        if model_id == self.settings.model_id {
            self.select_model(model_id, true);
        }
        cx.notify();
    }

    pub fn add_voice_file(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a voice clip").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |app, cx| {
                    if let Some(p) = paths.into_iter().next() {
                        app.save_clip_from(p, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn voice_clip_name(&self, cx: &App) -> String {
        let n = self.voice_name.read(cx).text();
        if n.trim().is_empty() {
            t("My voice")
        } else {
            n.trim().to_string()
        }
    }

    fn save_clip_from(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let name = self.voice_clip_name(cx);
        let bus = self.bus.clone();
        self.show_toast(t("Preparing the voice clip…"));
        std::thread::spawn(move || {
            let r = voice_clip::load_file(&path)
                .and_then(|clip| voice_clip::save_user_voice("howard-0.6b", &name, &clip, ""))
                .map(|_| name);
            bus.push(UiEvent::VoiceSaved(r));
        });
        cx.notify();
    }

    pub fn open_settings(&mut self, tab: usize) {
        self.settings_tab = tab;
        self.open_select = None;
        self.sheet = Some(Sheet::Settings);
    }

    /// With "Keep playing in the background" on, closing the window while a
    /// book plays hides it instead (the Dock icon brings it back on macOS).
    fn keep_playing_on_close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let keep = this
                .upgrade()
                .map(|e| {
                    let app = e.read(cx);
                    app.settings.background_listening && (app.reader.is_playing() || app.reader.is_generating())
                })
                .unwrap_or(false);
            if keep {
                if cfg!(target_os = "macos") {
                    cx.hide();
                } else {
                    window.minimize_window();
                }
                return false;
            }
            true
        });
    }

    // ---- recording ------------------------------------------------------

    pub fn open_record(&mut self) {
        let (names, default) = voice_clip::input_devices();
        let mut mics =
            vec![if default.is_empty() { t("System default") } else { format!("{} ({default})", t("System default")) }];
        mics.extend(names);
        self.rec = RecordUi {
            state: RecState::Idle,
            take: Vec::new(),
            seconds: 0.0,
            passage: self.rec.passage,
            english: self.rec.english,
            mics,
            error: String::new(),
        };
        self.sheet = Some(Sheet::RecordVoice);
    }

    pub fn start_recording(&mut self, cx: &mut Context<Self>) {
        if self.reader.is_playing() {
            self.reader.toggle_pause();
        }
        self.preview_player.stop();
        self.rec.error.clear();
        self.rec.take.clear();
        self.rec.seconds = 0.0;
        let mut rec = voice_clip::Recorder::new(&self.settings.microphone);
        match rec.start() {
            Ok(()) => {
                self.recorder = Some(rec);
                self.rec.state = RecState::Recording;
            }
            Err(e) => {
                self.rec.error = tf("Couldn't start recording: %1", &[&e]);
                self.rec.state = RecState::Idle;
            }
        }
        cx.notify();
    }

    pub fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if let Some(mut rec) = self.recorder.take() {
            self.rec.seconds = rec.seconds().min(voice_clip::MAX_SECONDS);
            self.rec.take = rec.finish();
            if self.rec.take.is_empty() {
                self.rec.error = t("Nothing was recorded. Check the microphone and try again.");
            }
        }
        self.rec.state = RecState::Stopped;
        cx.notify();
    }

    pub fn cancel_recording(&mut self) {
        if let Some(mut rec) = self.recorder.take() {
            rec.stop();
        }
        self.preview_player.stop();
        self.rec.state = RecState::Idle;
        self.rec.take.clear();
    }

    /// True while the take is playing back (not paused, not finished).
    pub fn listening(&self) -> bool {
        self.preview_player.is_active() && !self.preview_player.is_paused()
    }

    /// Play / pause / resume the recorded take.
    pub fn play_recording(&mut self) {
        if self.rec.take.is_empty() {
            return;
        }
        let p = &self.preview_player;
        if p.is_active() {
            if p.is_paused() {
                p.resume();
            } else {
                p.pause();
            }
        } else {
            p.stop();
            p.set_rate(1.0);
            p.enqueue(self.rec.take.clone(), 0, 0.0);
        }
        if let Some(e) = p.output_error() {
            self.rec.error = e;
        }
    }

    pub fn save_recording(&mut self, cx: &mut Context<Self>) {
        let name = self.voice_clip_name(cx);
        let passage = voice_clip::reading_passage(self.rec.english, self.rec.passage);
        match voice_clip::save_user_voice("howard-0.6b", &name, &self.rec.take, passage) {
            Ok(_) => {
                self.cancel_recording();
                self.bus.push(UiEvent::VoiceSaved(Ok(name)));
            }
            Err(e) => self.rec.error = e,
        }
        cx.notify();
    }

    pub fn remove_voice(&mut self, voice_id: &str, cx: &mut Context<Self>) {
        voice_clip::remove_user_voice("howard-0.6b", voice_id);
        // Drop it from the list now; the engine re-reads its voices from disk.
        self.voices.retain(|v| v.id != voice_id);
        // Deleting the chosen voice falls back to Howard's Male voice.
        if self.settings.voice_for("howard-0.6b") == voice_id {
            if self.settings.model_id == "howard-0.6b" {
                self.set_voice("male", cx);
            } else {
                self.settings.voices.insert("howard-0.6b".into(), "male".into());
            }
        }
        if self.settings.previous_voices.get("howard-0.6b").is_some_and(|v| v == voice_id) {
            self.settings.previous_voices.shift_remove("howard-0.6b");
        }
        self.save_settings();
        if self.worker.info().model.as_ref().is_some_and(|k| k.model_id == "howard-0.6b") {
            let _ = self.worker.refresh_voices();
        }
        cx.notify();
    }

    // ================================================================
    // Export
    // ================================================================

    pub fn open_export(&mut self) {
        let n = self.book.as_ref().map(|b| b.chapters.len()).unwrap_or(0);
        self.export_form.from = self.chapter.min(n.saturating_sub(1));
        self.export_form.to = self.export_form.from;
        self.sheet = Some(Sheet::Export);
    }

    pub fn choose_export_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t("Choose").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |app, cx| {
                    if let Some(p) = paths.into_iter().next() {
                        app.export_form.folder = p.clone();
                        app.settings.export_folder = p.to_string_lossy().into_owned();
                        app.save_settings();
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn start_export(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.book_id.clone() else { return };
        if !self.ensure_model_ready() {
            cx.notify();
            return;
        }
        let Some(voice) = self.current_voice() else {
            self.set_error(t("No voice is installed for this model."));
            cx.notify();
            return;
        };
        let (a, b) = (self.export_form.from.min(self.export_form.to), self.export_form.from.max(self.export_form.to));
        let chapters: Vec<usize> = (a..=b).collect();
        let output = match self.settings.export_output.as_str() {
            "single" => exporter::Output::Single,
            "both" => exporter::Output::Both,
            _ => exporter::Output::PerChapter,
        };
        match self.exporter.enqueue(
            &id,
            &chapters,
            &self.export_form.folder,
            &self.settings.model_id,
            &voice,
            output,
            self.settings.bitrate as u32,
            self.settings.paragraph_pause_seconds(),
        ) {
            Ok(_) => self.show_toast(t("Export started.")),
            Err(e) => self.set_error(e),
        }
        cx.notify();
    }

    pub fn export_summary(&self) -> Option<(f64, String, bool)> {
        let jobs = self.exporter.jobs();
        let job = jobs.iter().rev().find(|j| {
            let j = lock(j);
            matches!(j.status, JobStatus::Queued | JobStatus::Running | JobStatus::Paused)
        })?;
        let j = lock(job).clone();
        let eta = j
            .eta_seconds()
            .map(|s| format!(" · {}", tf("%1 left", &[&crate::widgets::fmt_long(s)])))
            .unwrap_or_default();
        let text = format!(
            "{} · {}{eta}",
            j.book_title,
            tf("%1/%2 chapters", &[&j.done_count().to_string(), &j.chapters.len().to_string()])
        );
        Some((j.progress(), text, self.exporter.is_paused()))
    }

    pub fn reveal(&self, path: &Path, cx: &mut Context<Self>) {
        let _ = std::fs::create_dir_all(path);
        cx.reveal_path(path);
    }
}

fn dirs_music() -> PathBuf {
    let home =
        std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let music = home.join("Music");
    if music.exists() {
        music
    } else {
        home
    }
}

#[cfg(test)]
mod line_break_tests {
    use super::line_breaks;

    fn pieces(t: &str) -> Vec<&str> {
        let mut b = line_breaks(t);
        b.retain(|&x| x > 0);
        let mut out = Vec::new();
        let mut s = 0;
        for e in b {
            out.push(&t[s..e]);
            s = e;
        }
        out
    }

    #[test]
    fn particles_stay_with_their_word() {
        let t = "ထိုသူက ဟန်ဆောင်ပန်ဆောင် လဲကျတော့မည့်အမူအရာ လုပ်ပြသည်။";
        let p = pieces(t);
        eprintln!("{p:?}");
        assert!(!p.iter().any(|x| x.starts_with("မည့်")), "{p:?}");
        assert!(!p.iter().any(|x| x.starts_with("သည်")), "{p:?}");
    }
}
