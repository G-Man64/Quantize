//! The Quantize window (`quantize --ui`): Library, Viewer, Editor, Settings, and Values.
//! Runs as its own process so closing the UI frees 100% of UI RAM.
//! Uses `winit` + `softbuffer` + `gfx::Canvas` (`tiny-skia` + embedded Funnel Display 400/600 & Tabler icons).
//! Also implements `quantize --shots <out> <clips>` headless PNG verification of all views.

#![allow(dead_code)]

use crate::app::{self, autostart_is_on, set_autostart, PAUSED, WAITING};
use crate::cut::{self, Sound};
use crate::gfx::*;
use crate::media::{self, Clip, Player};
use crate::motion::Motion;
use crate::settings::{self, Settings, DATES, KEYS, PRESETS};
use crate::{games, icons, screens, share, tidy, toast, update};

mod archive_page;
mod compress_page;
mod editor_page;
mod nav;
mod settings_page;
mod subfolder;
mod widgets;

use compress_page::{CompressFilter, CompressJob, JobStatus};
use settings_page::{Section, SECTIONS};
use subfolder::SubfolderPrompt;
use widgets::{Edit, Field, Menu, OpenMenu, CTL};

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WKey, ModifiersState, NamedKey};

#[derive(Clone, Copy, Debug)]
enum UiWake {
    VideoFrame,
}
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::platform::x11::WindowAttributesExtX11;
use winit::window::{CursorIcon, Fullscreen, Icon, Window, WindowId};

static LOGO_PNG: &[u8] = include_bytes!("../assets/logo-64.png");

pub const LENGTHS: [(u32, &str); 6] = [(15, "15 s"), (30, "30 s"), (60, "1 min"), (120, "2 min"), (300, "5 min"), (600, "10 min")];
const RATES: [(u32, &str); 4] = [(30, "30"), (60, "60"), (120, "120"), (144, "144")];
const SORTS: [(u32, &str); 5] = [(0, "Newest"), (1, "Oldest"), (2, "Longest"), (3, "Largest"), (4, "Name")];
const HEIGHTS: [(u32, &str); 4] = [(0, "Native"), (1440, "1440p"), (1080, "1080p"), (720, "720p")];
const UI_SCALES: [(u32, &str); 6] = [(0, "Auto"), (100, "100%"), (125, "125%"), (150, "150%"), (175, "175%"), (200, "200%")];
const STRIP: usize = 20;
const WAVEFORM_BINS: usize = 240;

fn decode_logo() -> Option<Img> {
    let dec = png::Decoder::new(std::io::Cursor::new(LOGO_PNG));
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some(Img::new(info.width, info.height, buf))
}

fn auto_scale_for(os_scale: f32, mon_w: u32, mon_h: u32) -> f32 {
    if os_scale > 1.05 {
        1.0
    } else if mon_w >= 3800 || mon_h >= 2100 {
        1.5
    } else if mon_w >= 3200 || mon_h >= 1400 {
        1.25
    } else {
        1.0
    }
}

const WIN: (f32, f32) = (1280.0, 773.0);
const MIN: (f32, f32) = (1120.0, 683.0);
const GAP: f32 = 10.0;
const HOVER: u32 = 0x1f1f1f;
const GREEN: C = C(0x40d87a, 1.0);
const AMBER: C = C(0xf5b942, 1.0);

pub fn clock(s: f64) -> String {
    let t = s.max(0.0).round() as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        format!("{}:{:02}", t / 60, t % 60)
    }
}

pub fn clock_precise(s: f64) -> String {
    let total_cs = (s.max(0.0) * 100.0).round() as u64;
    let cs = total_cs % 100;
    let secs = total_cs / 100;
    if secs >= 3600 {
        format!("{}:{:02}:{:02}.{:02}", secs / 3600, secs / 60 % 60, secs % 60, cs)
    } else {
        format!("{}:{:02}.{:02}", secs / 60, secs % 60, cs)
    }
}

pub fn length_name(seconds: u32) -> String {
    match seconds {
        60 => "minute".into(),
        s if s >= 60 && s % 60 == 0 => format!("{} minutes", s / 60),
        s if s > 60 => format!("{}:{:02} minutes", s / 60, s % 60),
        s => format!("{s} seconds"),
    }
}

pub fn length_short(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m}:{s:02}"),
    }
}

fn size_name(b: u64) -> String {
    let mb = b as f64 / 1e6;
    if mb >= 1000.0 {
        format!("{:.2} GB", mb / 1000.0)
    } else if mb >= 10.0 {
        format!("{:.0} MB", mb)
    } else {
        format!("{:.1} MB", mb)
    }
}

/// Respect KDE Plasma reduced-motion / animations-off setting (`AnimationDurationFactor=0` in kdeglobals).
pub fn animations_enabled() -> bool {
    let cfg = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    if let Ok(text) = std::fs::read_to_string(cfg.join("kdeglobals")) {
        for line in text.lines() {
            if let Some(v) = line.trim().strip_prefix("AnimationDurationFactor=") {
                if v.trim().parse::<f32>().map_or(false, |f| f <= 0.01) {
                    return false;
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Debug, Hash)]
enum Page {
    Library,
    Viewer,
    Editor,
    Compress,
    Archive,
    Settings,
    Values,
}

#[derive(Clone, PartialEq, Debug)]
enum Action {
    Page(Page),
    SaveClip,
    ToggleRecord,
    TogglePause,
    ToggleFavFilter,
    SetLibKindFilter(CompressFilter),
    SetSort(u32),
    GameFilter(Option<String>),
    ViewClip(PathBuf),
    EditClip(PathBuf),
    ToggleFav(PathBuf),
    CopyClip(PathBuf),
    ShareDiscord(PathBuf),
    QueueCompressToggle(PathBuf),
    CompressSelectedFromLibrary,
    RevealClip(PathBuf),
    DeleteClips(Vec<PathBuf>),
    ConfirmDelete,
    CancelDelete,
    UndoDelete,
    SelectAll,
    SelectNone,
    // Viewer / Editor playback
    PlayPause,
    VideoSurfaceClick,
    SeekBar,
    VolumeSlider,
    Screenshot,
    ToggleStats,
    StepSec(f64),
    StepFrame(i32),
    PrevClip,
    NextClip,
    ToggleMute,
    ToggleFullscreen,
    ToggleSidebar,
    ToggleMixer,
    DragTrimA,
    DragTrimB,
    DragTrimRegion,
    DragTimelinePan,
    SetTrimStartHere,
    SetTrimEndHere,
    ResetTrim,
    JumpToTrimStart,
    JumpToTrimEnd,
    PreviewTrim,
    ToggleLoopSelection,
    CycleSpeed,
    ZoomTimeline(f64),
    ResetZoom,
    EditorUndo,
    EditorRedo,
    ToggleShortcuts,
    DragGain,
    MasterGainSlider,
    ResetGain,
    PartGain(usize, f32),
    PartGainSlider(usize),
    PartMute(usize),
    PartSolo(usize),
    ResetPartGains,
    CutSaveNew,
    CutSaveAndNext,
    CutOverwrite,
    PromptSaveCut(bool),
    ConfirmSaveCut,
    CancelSaveCut,
    SaveCutInput,
    PromptSubfolder(Vec<PathBuf>),
    ConfirmSubfolderPrompt,
    CancelSubfolderPrompt,
    PickSubfolder(String),
    SubfolderInput,
    /// Takes the click and does nothing: the empty parts of a dialog.
    Nop,
    OpenMenu(Menu),
    CloseMenu,
    EditField(Field),
    // Settings
    Section(Section),
    /// Tabs in the sidebar or in the top bar, and the names in the sidebar.
    SetSidebar(bool, bool),
    SetUiScale(u32),
    StartDaemon,
    Preset(u32),
    CustomPreset,
    SetFps(u32),
    SetHeight(u32),
    SetCodec(u32),
    SetEncPreset(u32),
    QualitySlider,
    KeyListen(usize),
    KeyRemove(usize),
    KeyAdd,
    KeyLengthSlider(usize),
    RecordKeyListen,
    RecordKeyClear,
    SetScreen(String),
    ResetWaylandScreen,
    ScrollBarLib,
    ScrollBarArchive,
    ScrollBarSet,
    ScrollBarCompress,
    ScrollBarEditorSide,
    ToggleDesktopAudio,
    SetSoundDev(String),
    ToggleMic,
    SetMicDev(String),
    SetAudioTracks(u32),
    /// What goes on a track: see `Settings::track_devices`.
    SetTrackDev(usize, String),
    MicVolSlider,
    ToggleDisk,
    ToggleOnGame,
    ToggleNameToken(usize),
    SetDate(u32),
    ToggleFolders,
    SetLimitGb(u32),
    SetDiscordMb(u32),
    ToggleDiscord,
    TogglePopup,
    SetCorner(u32),
    ToggleSound,
    ToggleAutostart,
    ToggleUpdates,
    ToggleConfirmDialogs,
    ToggleAutoQueueCuts,
    ToggleAutoArchiveCuts,
    ToggleLog,
    OpenLogFolder,
    BrowseFolder,
    BrowseCutFolder,
    ResetCutFolder,
    BrowseCompressedFolder,
    ResetCompressedFolder,
    OpenCompressedFolder,
    BrowseArchiveFolder,
    ResetArchiveFolder,
    OpenArchiveFolder,
    RefreshArchive,
    ToggleArchiveFavFilter,
    ArchiveGameFilter(Option<String>),
    ArchiveSearchBox,
    ArchiveSelectAll,
    ArchiveSelectNone,
    // Batch Compress tab
    SetCompressFilter(CompressFilter),
    ToggleCompressFavFilter,
    ToggleCompressQueuedOnly,
    CompressGameFilter(Option<String>),
    CompressSearchBox,
    CompressSelectUncompressed,
    CompressToggle(PathBuf),
    CompressSelectAll,
    CompressSelectNone,
    CompressStart,
    CompressRetryFailed,
    CompressCancel,
    CompressClearBatch,
    CompressCopyAll,
    CompressCopyOne(PathBuf),
    PasteOneByOne,
    PasteNextManual,
    PasteStop,
    AddRunningGame(String, String),
    RemoveGame(usize),
    ToggleAddGameMenu,
    CheckUpdate,
    InstallUpdate,
    SearchBox,
    RenameClip(PathBuf),
    RenameTitle(PathBuf),
}

struct Hit {
    rect: R,
    action: Action,
    cursor: CursorIcon,
    /// Text on hover. A part after a tab is the shortcut.
    tip: Option<&'static str>,
    /// The text is to the right of the control, not below it.
    side: bool,
}

enum WorkerMsg {
    Thumb(PathBuf, Option<Img>, Option<f64>),
    Strip(PathBuf, Vec<Option<Img>>, Vec<f32>),
    LibraryUpdated(Vec<Clip>),
    ArchiveUpdated(Vec<Clip>),
    ArchiveMoveDone {
        src: PathBuf,
        dst: Result<PathBuf, String>,
    },
    ExportProgress(Option<f32>, String),
    ExportDone(Result<String, String>, Option<PathBuf>),
    CutJobDone {
        src: PathBuf,
        res: Result<PathBuf, String>,
        overwrite: bool,
        focus_new: bool,
        auto_queue: bool,
    },
    BatchJobUpdate(usize, JobStatus),
    BatchFinished,
    PasteReady { idx: usize, auto: bool },
    PasteFinished,
    UpdateState(update::State),
    DaemonStatus(isize, u32, u32, u32, u32, Option<String>),
    Devices(Vec<screens::Screen>, Vec<(String, String)>, Vec<(String, String)>),
    HwCaps(crate::encoder::HwCapabilities),
}

#[derive(Clone)]
struct ExportProgress {
    label: String,
    frac: Option<f32>,
    detail: String,
    started: Instant,
}

#[derive(Clone)]
struct CutJob {
    src: PathBuf,
    a: f64,
    b: f64,
    how: Sound,
    overwrite: bool,
    focus_new: bool,
    auto_queue: bool,
    custom_name: Option<String>,
    game: Option<String>,
    cut_root: PathBuf,
    per_game: bool,
}

struct SaveCutPrompt {
    src: PathBuf,
    a: f64,
    b: f64,
    how: Sound,
    advance_next: bool,
    was_playing: bool,
    input: RenameState,
}

struct UndoEntry {
    pairs: Vec<(PathBuf, PathBuf)>,
    favs: Vec<PathBuf>,
    page: Page,
    clip: Option<PathBuf>,
}

const RENAME_FONT_SIZE: f32 = 13.0;

struct RenameState {
    path: PathBuf,
    text: String,
    /// Selection anchor (UTF-8 byte offset in `text`).
    anchor: usize,
    /// Caret / active selection end (UTF-8 byte offset in `text`).
    cursor: usize,
    /// Horizontal scroll offset inside the title box (logical px).
    scroll_x: f32,
    /// Last drawn inner text rect of the title box (logical px).
    text_rect: R,
    /// Last click time, position, and repeat count for double/triple-click selection.
    last_click: Option<(Instant, (f32, f32), u8)>,
}

impl RenameState {
    fn select_all_new(path: PathBuf, text: String) -> Self {
        let len = text.len();
        Self {
            path,
            text,
            anchor: 0,
            cursor: len,
            scroll_x: 0.0,
            text_rect: r(0.0, 0.0, 240.0, 20.0),
            last_click: None,
        }
    }

    fn selection(&self) -> (usize, usize) {
        (self.anchor.min(self.cursor), self.anchor.max(self.cursor))
    }

    fn has_selection(&self) -> bool {
        self.anchor != self.cursor
    }

    fn selected_text(&self) -> &str {
        let (a, b) = self.selection();
        &self.text[a..b]
    }

    fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.text.len();
        self.scroll_x = 0.0;
    }

    fn delete_selection(&mut self) -> bool {
        if self.anchor == self.cursor {
            return false;
        }
        let (a, b) = self.selection();
        self.text.replace_range(a..b, "");
        self.anchor = a;
        self.cursor = a;
        true
    }

    fn insert(&mut self, s: &str) {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.anchor = self.cursor;
    }

    fn prev_char(&self, idx: usize) -> usize {
        self.text[..idx.min(self.text.len())]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_char(&self, idx: usize) -> usize {
        let idx = idx.min(self.text.len());
        self.text[idx..]
            .chars()
            .next()
            .map_or(self.text.len(), |c| idx + c.len_utf8())
    }

    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    fn prev_word(&self, idx: usize) -> usize {
        let mut i = idx.min(self.text.len());
        while i > 0 {
            let p = self.prev_char(i);
            let ch = self.text[p..i].chars().next().unwrap();
            if Self::is_word_char(ch) {
                break;
            }
            i = p;
        }
        while i > 0 {
            let p = self.prev_char(i);
            let ch = self.text[p..i].chars().next().unwrap();
            if !Self::is_word_char(ch) {
                break;
            }
            i = p;
        }
        i
    }

    fn next_word(&self, idx: usize) -> usize {
        let mut i = idx.min(self.text.len());
        let len = self.text.len();
        while i < len {
            let ch = self.text[i..].chars().next().unwrap();
            if Self::is_word_char(ch) {
                break;
            }
            i += ch.len_utf8();
        }
        while i < len {
            let ch = self.text[i..].chars().next().unwrap();
            if !Self::is_word_char(ch) {
                break;
            }
            i += ch.len_utf8();
        }
        i
    }

    fn word_bounds_at(&self, idx: usize) -> (usize, usize) {
        if self.text.is_empty() {
            return (0, 0);
        }
        let mut probe = idx.min(self.text.len());
        if probe == self.text.len() {
            probe = self.prev_char(probe);
        }
        let target_ch = self.text[probe..].chars().next().unwrap();
        let kind = |c: char| -> u8 {
            if Self::is_word_char(c) {
                1
            } else if c.is_whitespace() {
                2
            } else {
                3
            }
        };
        let want = kind(target_ch);
        let mut start = probe;
        while start > 0 {
            let p = self.prev_char(start);
            let ch = self.text[p..start].chars().next().unwrap();
            if kind(ch) != want {
                break;
            }
            start = p;
        }
        let mut end = self.next_char(probe);
        while end < self.text.len() {
            let ch = self.text[end..].chars().next().unwrap();
            if kind(ch) != want {
                break;
            }
            end += ch.len_utf8();
        }
        (start, end)
    }

    fn ensure_cursor_visible(&mut self, c: &Canvas) {
        let box_w = self.text_rect.w.max(1.0);
        let total_w = c.text_x(&self.text, self.text.len(), RENAME_FONT_SIZE, true);
        let pad = 4.0;
        if total_w <= box_w - pad {
            self.scroll_x = 0.0;
            return;
        }
        let cx = c.text_x(&self.text, self.cursor, RENAME_FONT_SIZE, true);
        if cx < self.scroll_x + pad {
            self.scroll_x = (cx - pad).max(0.0);
        } else if cx > self.scroll_x + box_w - pad {
            self.scroll_x = cx - (box_w - pad);
        }
        let max_scroll = (total_w - box_w + pad).max(0.0);
        self.scroll_x = self.scroll_x.clamp(0.0, max_scroll);
    }
}

fn remap_action_path(act: &mut Action, old: &Path, new: &Path) {
    let swap = |p: &mut PathBuf| {
        if p == old {
            *p = new.to_path_buf();
        }
    };
    match act {
        Action::ViewClip(p)
        | Action::EditClip(p)
        | Action::ToggleFav(p)
        | Action::CopyClip(p)
        | Action::ShareDiscord(p)
        | Action::QueueCompressToggle(p)
        | Action::RevealClip(p)
        | Action::RenameClip(p)
        | Action::RenameTitle(p)
        | Action::CompressToggle(p)
        | Action::CompressCopyOne(p) => swap(p),
        Action::DeleteClips(paths) | Action::PromptSubfolder(paths) => {
            for p in paths {
                swap(p);
            }
        }
        _ => {}
    }
}

struct UiState {
    w: f32,
    h: f32,
    phys_w: u32,
    phys_h: u32,
    os_scale: f32,
    mon_size: (u32, u32),
    scale: f32,
    scale_dirty: bool,
    logo: Option<Img>,
    page: Page,
    viewer_origin: Page,
    settings: Settings,
    autostart: bool,
    clips: Vec<Clip>,
    games_seen: Vec<String>,
    archive_clips: Vec<Clip>,
    archive_games_seen: Vec<String>,
    archive_loaded: bool,
    archive_scanning: bool,
    archive_fav_only: bool,
    archive_game_filter: Option<String>,
    archive_search: String,
    archive_search_focus: bool,
    archive_selected: HashSet<PathBuf>,
    archive_select_anchor: Option<PathBuf>,
    archiving_paths: HashSet<PathBuf>,
    thumbs: HashMap<PathBuf, Img>,
    thumb_req: HashSet<PathBuf>,
    thumb_queue: Arc<(Mutex<VecDeque<PathBuf>>, Condvar)>,
    favorites: HashSet<PathBuf>,
    selected: HashSet<PathBuf>,
    lib_select_anchor: Option<PathBuf>,
    fav_only: bool,
    lib_kind_filter: CompressFilter,
    game_filter: Option<String>,
    search: String,
    search_focus: bool,
    renaming: Option<RenameState>,
    topbar_drew_rename: bool,
    editing: Option<Edit>,
    menu: Option<OpenMenu>,
    section: Section,

    // Scroll offsets (smooth inertial target + current)
    lib_scroll: f32,
    lib_scroll_target: f32,
    lib_max_scroll: f32,
    archive_scroll: f32,
    archive_scroll_target: f32,
    archive_max_scroll: f32,
    set_scroll: f32,
    set_scroll_target: f32,
    set_max_scroll: f32,
    compress_scroll: f32,
    compress_scroll_target: f32,
    compress_max_scroll: f32,
    scroll_tick: Instant,

    // Batch Compress tab state
    compress_filter: CompressFilter,
    compress_fav_only: bool,
    compress_queued_only: bool,
    compress_game_filter: Option<String>,
    compress_search: String,
    compress_search_focus: bool,
    compress_select_anchor: Option<PathBuf>,
    compressed_stems: HashSet<String>,
    compress_selected: HashSet<PathBuf>,
    compress_jobs: Vec<CompressJob>,
    compress_running: bool,
    compress_cancel: Arc<std::sync::atomic::AtomicBool>,
    compress_started: Option<Instant>,
    compress_dest: Option<PathBuf>,
    paste_queue: Vec<PathBuf>,
    paste_idx: usize,
    paste_active: bool,
    paste_auto: bool,
    paste_cancel: Arc<std::sync::atomic::AtomicBool>,

    // Daemon status & autonomous library watcher
    daemon_state: isize,
    filled_ms: u32,
    size_kb: u32,
    film_ms: u32,
    last_save_seq: Option<u32>,
    stats_text: String,
    last_ipc: Instant,
    ipc_busy: bool,
    window_focused: bool,
    watch_dirs: Arc<Mutex<(PathBuf, PathBuf, PathBuf)>>,
    watch_poke: Arc<std::sync::atomic::AtomicU64>,
    watch_quit: Arc<std::sync::atomic::AtomicBool>,
    new_clips: HashMap<PathBuf, Instant>,
    pulse_clock: Instant,

    // Player & Editor
    player: Option<Player>,
    gl_raw: Option<*mut media::OcGlOpaque>,
    wake_proxy: Option<EventLoopProxy<UiWake>>,
    gpu_video: bool,
    video_rect: Option<(R, f32)>,
    trim_a: f64,
    trim_b: f64,
    strip: Vec<Option<Img>>,
    waveform: Vec<f32>,
    strip_for: Option<PathBuf>,
    mixer_open: bool,
    fullscreen: bool,
    player_osd: Option<(String, Instant)>,
    player_stats_open: bool,
    present_fps: f32,
    last_mouse_move: Instant,
    last_video_click: Option<(Instant, (f32, f32))>,
    dragging: Option<Action>,
    drag_bar: R,
    drag_was_playing: bool,
    drag_anchor_t: f64,
    drag_anchor_a: f64,
    drag_anchor_b: f64,
    drag_anchor_mx: f32,
    drag_anchor_view: f64,
    /// The seek bar or the timeline on this page.
    track: R,
    editor_pan_bar: R,
    editor_zoom: f64,
    editor_view_start: f64,
    editor_sidebar_scroll: f32,
    editor_sidebar_target: f32,
    editor_sidebar_max: f32,
    editor_sidebar_rect: R,
    editor_shortcuts_open: bool,
    editor_undo: Vec<(f64, f64)>,
    editor_redo: Vec<(f64, f64)>,
    editor_clip_bytes: u64,

    // Settings dynamic lists & capture
    screens: Vec<screens::Screen>,
    out_devs: Vec<(String, String)>,
    mic_devs: Vec<(String, String)>,
    hw_caps: Option<crate::encoder::HwCapabilities>,
    listening_key: Option<Option<usize>>, // Some(Some(i)) = clip key i, Some(None) = record key
    add_game_open: bool,
    running_apps: Vec<(String, String)>,

    // Delete confirmation, Save & Name prompt, Subfolder prompt, Undo, Banner, Export & FIFO background Cut Queue
    confirm_delete: Option<Vec<PathBuf>>,
    save_cut_prompt: Option<SaveCutPrompt>,
    subfolder_prompt: Option<SubfolderPrompt>,
    undo: Option<UndoEntry>,
    banner: Option<(String, Instant, bool)>,
    exporting: Option<ExportProgress>,
    cut_pending: VecDeque<CutJob>,
    cut_in_flight: Option<CutJob>,
    update_state: update::State,

    // Input & motion
    mouse: (f32, f32),
    mods: ModifiersState,
    hits: Vec<Hit>,
    /// What scrolled out of this box takes no clicks.
    hit_clip: Option<R>,
    last_hover_idx: Option<usize>,
    pressed: Option<(R, Action)>,
    cursor: CursorIcon,
    mo: Motion,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    need_fullscreen: Option<bool>,
}

impl UiState {
    fn new(updated: bool, still: bool) -> Self {
        let s = Settings::load();
        let (tx, rx) = channel();
        let favs: HashSet<PathBuf> = settings::read_text(&Settings::favorites_path())
            .unwrap_or_default()
            .lines()
            .map(PathBuf::from)
            .collect();
        let thumb_queue: Arc<(Mutex<VecDeque<PathBuf>>, Condvar)> = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        // Bounded 2-worker LIFO thumbnail pool so fast library scrolling never spawns a thread storm
        for _ in 0..2 {
            let q = thumb_queue.clone();
            let tx_w = tx.clone();
            std::thread::spawn(move || loop {
                let path = {
                    let (lock, cv) = &*q;
                    let mut guard = lock.lock().unwrap();
                    while guard.is_empty() {
                        guard = cv.wait(guard).unwrap();
                    }
                    // LIFO: decode the most recently requested (currently visible) clip first
                    guard.pop_back().unwrap()
                };
                let (img, dur) = media::thumb(&path, 360);
                if tx_w.send(WorkerMsg::Thumb(path, img, dur)).is_err() {
                    break;
                }
            });
        }
        let watch_dirs = Arc::new(Mutex::new((
            s.folder.clone(),
            s.effective_cut_folder(),
            s.effective_compressed_folder(),
        )));
        let watch_poke = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let watch_quit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut st = UiState {
            w: WIN.0,
            h: WIN.1,
            phys_w: WIN.0 as u32,
            phys_h: WIN.1 as u32,
            os_scale: 1.0,
            mon_size: (1920, 1080),
            scale: 1.0,
            scale_dirty: false,
            logo: decode_logo(),
            page: Page::Library,
            viewer_origin: Page::Library,
            settings: s,
            autostart: autostart_is_on(),
            clips: vec![],
            games_seen: vec![],
            archive_clips: vec![],
            archive_games_seen: vec![],
            archive_loaded: false,
            archive_scanning: false,
            archive_fav_only: false,
            archive_game_filter: None,
            archive_search: String::new(),
            archive_search_focus: false,
            archive_selected: HashSet::new(),
            archive_select_anchor: None,
            archiving_paths: HashSet::new(),
            thumbs: HashMap::new(),
            thumb_req: HashSet::new(),
            thumb_queue,
            favorites: favs,
            selected: HashSet::new(),
            lib_select_anchor: None,
            fav_only: false,
            lib_kind_filter: CompressFilter::All,
            game_filter: None,
            search: String::new(),
            search_focus: false,
            renaming: None,
            topbar_drew_rename: false,
            editing: None,
            menu: None,
            section: Section::General,
            lib_scroll: 0.0,
            lib_scroll_target: 0.0,
            lib_max_scroll: 0.0,
            archive_scroll: 0.0,
            archive_scroll_target: 0.0,
            archive_max_scroll: 0.0,
            set_scroll: 0.0,
            set_scroll_target: 0.0,
            set_max_scroll: 0.0,
            compress_scroll: 0.0,
            compress_scroll_target: 0.0,
            compress_max_scroll: 0.0,
            scroll_tick: Instant::now(),
            compress_filter: CompressFilter::All,
            compress_fav_only: false,
            compress_queued_only: false,
            compress_game_filter: None,
            compress_search: String::new(),
            compress_search_focus: false,
            compress_select_anchor: None,
            compressed_stems: HashSet::new(),
            compress_selected: HashSet::new(),
            compress_jobs: vec![],
            compress_running: false,
            compress_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            compress_started: None,
            compress_dest: None,
            paste_queue: vec![],
            paste_idx: 0,
            paste_active: false,
            paste_auto: false,
            paste_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            daemon_state: 0,
            filled_ms: 0,
            size_kb: 0,
            film_ms: 0,
            last_save_seq: None,
            stats_text: String::new(),
            last_ipc: Instant::now() - Duration::from_secs(10),
            ipc_busy: false,
            window_focused: true,
            watch_dirs,
            watch_poke,
            watch_quit,
            new_clips: HashMap::new(),
            pulse_clock: Instant::now(),
            player: None,
            gl_raw: None,
            wake_proxy: None,
            gpu_video: false,
            video_rect: None,
            trim_a: 0.0,
            trim_b: 1.0,
            strip: vec![],
            waveform: vec![],
            strip_for: None,
            mixer_open: false,
            fullscreen: false,
            player_osd: None,
            player_stats_open: false,
            present_fps: 0.0,
            last_mouse_move: Instant::now(),
            last_video_click: None,
            dragging: None,
            drag_bar: R::default(),
            drag_was_playing: false,
            drag_anchor_t: 0.0,
            drag_anchor_a: 0.0,
            drag_anchor_b: 0.0,
            drag_anchor_mx: 0.0,
            drag_anchor_view: 0.0,
            track: R::default(),
            editor_pan_bar: R::default(),
            editor_zoom: 1.0,
            editor_view_start: 0.0,
            editor_sidebar_scroll: 0.0,
            editor_sidebar_target: 0.0,
            editor_sidebar_max: 0.0,
            editor_sidebar_rect: R::default(),
            editor_shortcuts_open: false,
            editor_undo: vec![],
            editor_redo: vec![],
            editor_clip_bytes: 0,
            screens: vec![],
            out_devs: vec![],
            mic_devs: vec![],
            hw_caps: None,
            listening_key: None,
            add_game_open: false,
            running_apps: vec![],
            confirm_delete: None,
            save_cut_prompt: None,
            subfolder_prompt: None,
            undo: None,
            banner: updated.then(|| (format!("Updated to v{}", update::VERSION), Instant::now(), false)),
            exporting: None,
            cut_pending: VecDeque::new(),
            cut_in_flight: None,
            update_state: update::State::Unknown,
            mouse: (-1.0, -1.0),
            mods: ModifiersState::empty(),
            hits: vec![],
            hit_clip: None,
            last_hover_idx: None,
            pressed: None,
            cursor: CursorIcon::Default,
            mo: Motion::new(still),
            tx,
            rx,
            need_fullscreen: None,
        };
        st.rescan();
        if !still {
            st.spawn_library_watcher();
        }
        st.poll_daemon();
        st.refresh_devices_async();
        st
    }

    fn spawn_library_watcher(&self) {
        let dirs = self.watch_dirs.clone();
        let poke = self.watch_poke.clone();
        let quit = self.watch_quit.clone();
        let tx = self.tx.clone();
        // Seed duration cache from initial scan so background checks never re-probe unchanged clips
        let mut dur_cache: HashMap<PathBuf, (u64, std::time::SystemTime, Option<f64>)> = self
            .clips
            .iter()
            .map(|c| (c.path.clone(), (c.bytes, c.time, c.len)))
            .collect();
        let initial_dirs = dirs.lock().unwrap().clone();
        let initial_fp = media::library_fingerprint(&initial_dirs.0, &initial_dirs.1, &initial_dirs.2);

        std::thread::spawn(move || {
            let mut cur_dirs = initial_dirs;
            let mut last_fp = initial_fp;
            let mut last_poke = poke.load(std::sync::atomic::Ordering::Relaxed);
            let mut inotify_fd = media::open_library_inotify(&cur_dirs.0, &cur_dirs.1, &cur_dirs.2);

            while !quit.load(std::sync::atomic::Ordering::Relaxed) {
                if inotify_fd >= 0 {
                    let mut pfd = libc::pollfd { fd: inotify_fd, events: libc::POLLIN, revents: 0 };
                    let _ = unsafe { libc::poll(&mut pfd, 1, 1500) };
                    if pfd.revents & libc::POLLIN != 0 {
                        let _ = media::drain_inotify(inotify_fd);
                        // Brief settle so in-flight atomic rename / write finishes cleanly
                        std::thread::sleep(Duration::from_millis(80));
                        let _ = media::drain_inotify(inotify_fd);
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(1500));
                }

                if quit.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }

                let next_dirs = dirs.lock().unwrap().clone();
                let dirs_changed = next_dirs != cur_dirs;
                if dirs_changed {
                    cur_dirs = next_dirs;
                    if inotify_fd >= 0 {
                        unsafe { libc::close(inotify_fd); }
                    }
                    inotify_fd = media::open_library_inotify(&cur_dirs.0, &cur_dirs.1, &cur_dirs.2);
                }

                let now_poke = poke.load(std::sync::atomic::Ordering::Relaxed);
                let poked = now_poke != last_poke;
                last_poke = now_poke;

                let fp = media::library_fingerprint(&cur_dirs.0, &cur_dirs.1, &cur_dirs.2);
                if fp != last_fp || dirs_changed || poked {
                    // Re-scan if fingerprint changed (or directories changed); if poked before file flushed, wait briefly and recheck
                    let mut final_fp = fp;
                    if poked && final_fp == last_fp {
                        std::thread::sleep(Duration::from_millis(180));
                        final_fp = media::library_fingerprint(&cur_dirs.0, &cur_dirs.1, &cur_dirs.2);
                    }
                    if final_fp != last_fp || dirs_changed {
                        last_fp = final_fp;
                        let mut clips = media::scan_library(&cur_dirs.0, &cur_dirs.1, &cur_dirs.2);
                        for c in &mut clips {
                            let base = if c.kind == media::ClipKind::Cut && c.path.starts_with(&cur_dirs.1) {
                                &cur_dirs.1
                            } else {
                                &cur_dirs.0
                            };
                            c.game = Some(games::of_clip(&c.path, base));
                            if let Some(&(b, t, len)) = dur_cache.get(&c.path) {
                                if b == c.bytes && t == c.time && len.is_some() {
                                    c.len = len;
                                }
                            }
                            if c.len.is_none() {
                                c.len = media::seconds(&c.path);
                            }
                        }
                        dur_cache.clear();
                        for c in &clips {
                            dur_cache.insert(c.path.clone(), (c.bytes, c.time, c.len));
                        }
                        // Refresh inotify watches so newly created per-game subdirectories are watched too
                        if inotify_fd >= 0 {
                            unsafe { libc::close(inotify_fd); }
                        }
                        inotify_fd = media::open_library_inotify(&cur_dirs.0, &cur_dirs.1, &cur_dirs.2);
                        if tx.send(WorkerMsg::LibraryUpdated(clips)).is_err() {
                            break;
                        }
                    }
                }
            }

            if inotify_fd >= 0 {
                unsafe { libc::close(inotify_fd); }
            }
        });
    }

    fn sync_watch_dirs(&self) {
        if let Ok(mut d) = self.watch_dirs.lock() {
            *d = (
                self.settings.folder.clone(),
                self.settings.effective_cut_folder(),
                self.settings.effective_compressed_folder(),
            );
        }
        self.poke_watcher();
    }

    fn poke_watcher(&self) {
        self.watch_poke.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn apply_scanned_clips(&mut self, clips: Vec<Clip>, mark_new: bool) {
        let old_meta: HashMap<PathBuf, (u64, std::time::SystemTime)> = self
            .clips
            .iter()
            .map(|c| (c.path.clone(), (c.bytes, c.time)))
            .collect();
        let new_paths: HashSet<PathBuf> = clips.iter().map(|c| c.path.clone()).collect();

        // Invalidate thumbnails for removed or overwritten clips (preserve cached Archive thumbnails)
        let archive_paths: HashSet<PathBuf> = self.archive_clips.iter().map(|c| c.path.clone()).collect();
        self.thumbs.retain(|p, _| new_paths.contains(p) || archive_paths.contains(p));
        self.thumb_req.retain(|p| new_paths.contains(p) || archive_paths.contains(p));
        self.selected.retain(|p| new_paths.contains(p));
        self.compress_selected.retain(|p| new_paths.contains(p));

        let now = Instant::now();
        let mut newly_added = Vec::new();
        for c in &clips {
            match old_meta.get(&c.path) {
                None => {
                    if mark_new {
                        self.new_clips.insert(c.path.clone(), now);
                    }
                    newly_added.push(c.path.clone());
                }
                Some(&(b, t)) if b != c.bytes || t != c.time => {
                    self.thumbs.remove(&c.path);
                    self.thumb_req.remove(&c.path);
                    newly_added.push(c.path.clone());
                }
                _ => {}
            }
        }
        // Keep highlight map tidy
        self.new_clips.retain(|p, t| new_paths.contains(p) && t.elapsed() < Duration::from_secs(6));

        self.clips = clips;
        self.sort_clips();
        self.games_seen.clear();
        for cl in &self.clips {
            if let Some(ref g) = cl.game {
                if !self.games_seen.contains(g) {
                    self.games_seen.push(g.clone());
                }
            }
        }
        if let Some(ref gf) = self.game_filter {
            if !self.games_seen.contains(gf) {
                self.game_filter = None;
            }
        }
        if let Some(ref gf) = self.compress_game_filter {
            if !self.games_seen.contains(gf) {
                self.compress_game_filter = None;
            }
        }
        self.refresh_compressed_stems();
        for p in newly_added.into_iter().take(6) {
            self.request_thumb(&p);
        }
    }

    fn effective_scale(&self) -> f32 {
        let user_mult = if self.settings.ui_scale == 0 {
            auto_scale_for(self.os_scale, self.mon_size.0, self.mon_size.1)
        } else {
            self.settings.ui_scale as f32 / 100.0
        };
        (self.os_scale * user_mult).clamp(0.75, 3.0)
    }

    /// The size of the window in pixels, and how many of them are one unit of the layout.
    fn resize(&mut self, w: u32, h: u32, scale: f32) {
        (self.phys_w, self.phys_h, self.scale) = (w, h, scale);
        (self.w, self.h) = (w as f32 / scale, h as f32 / scale);
    }

    fn refresh_devices_async(&self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let sc = screens::list();
            let od = crate::audio::devices(false);
            let md = crate::audio::devices(true);
            let _ = tx.send(WorkerMsg::Devices(sc, od, md));
        });
        if self.hw_caps.is_none() && !cfg!(test) {
            let tx2 = self.tx.clone();
            std::thread::spawn(move || {
                let caps = crate::encoder::probe_hw_capabilities();
                let _ = tx2.send(WorkerMsg::HwCaps(caps));
            });
        }
    }

    fn rescan(&mut self) {
        let raw_root = self.settings.folder.clone();
        let cut_root = self.settings.effective_cut_folder();
        let comp_root = self.settings.effective_compressed_folder();
        let mut clips = media::scan_library(&raw_root, &cut_root, &comp_root);
        if self.settings.has_archive_folder() {
            let arch_c = std::fs::canonicalize(&self.settings.archive_folder).unwrap_or_else(|_| self.settings.archive_folder.clone());
            let raw_c = std::fs::canonicalize(&raw_root).unwrap_or_else(|_| raw_root.clone());
            let cut_c = std::fs::canonicalize(&cut_root).unwrap_or_else(|_| cut_root.clone());
            if arch_c != raw_c && arch_c != cut_c {
                clips.retain(|c| !c.path.starts_with(&self.settings.archive_folder) && !c.path.starts_with(&arch_c));
            }
        }
        let old_durs: HashMap<PathBuf, (u64, std::time::SystemTime, Option<f64>)> = self
            .clips
            .iter()
            .map(|c| (c.path.clone(), (c.bytes, c.time, c.len)))
            .collect();
        for c in &mut clips {
            let base = if c.kind == media::ClipKind::Cut && c.path.starts_with(&cut_root) {
                &cut_root
            } else {
                &raw_root
            };
            c.game = Some(games::of_clip(&c.path, base));
            if let Some(&(b, t, len)) = old_durs.get(&c.path) {
                if b == c.bytes && t == c.time && len.is_some() {
                    c.len = len;
                }
            }
            if c.len.is_none() {
                c.len = media::seconds(&c.path);
            }
        }
        self.apply_scanned_clips(clips, false);
    }

    fn sort_clips(&mut self) {
        match self.settings.sort {
            1 => self.clips.sort_by(|a, b| a.time.cmp(&b.time)),
            2 => self.clips.sort_by(|a, b| b.len.unwrap_or(0.0).total_cmp(&a.len.unwrap_or(0.0))),
            3 => self.clips.sort_by(|a, b| b.bytes.cmp(&a.bytes)),
            4 => self.clips.sort_by(|a, b| a.name().to_lowercase().cmp(&b.name().to_lowercase())),
            _ => self.clips.sort_by(|a, b| b.time.cmp(&a.time)),
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        let q = self.search.trim().to_lowercase();
        let mut out = Vec::with_capacity(self.clips.len());
        for (i, c) in self.clips.iter().enumerate() {
            match self.lib_kind_filter {
                CompressFilter::All => {}
                CompressFilter::Raw if c.kind == media::ClipKind::Raw => {}
                CompressFilter::Cut if c.kind == media::ClipKind::Cut => {}
                _ => continue,
            }
            if self.fav_only && !self.favorites.contains(&c.path) {
                continue;
            }
            if let Some(ref gf) = self.game_filter {
                if c.game.as_deref() != Some(gf.as_str()) {
                    continue;
                }
            }
            if !q.is_empty() {
                let hit = c.name().to_lowercase().contains(&q)
                    || c.game.as_deref().unwrap_or("").to_lowercase().contains(&q);
                if !hit {
                    continue;
                }
            }
            out.push(i);
        }
        out
    }

    fn visible_clips(&self) -> Vec<Clip> {
        self.visible_indices().into_iter().map(|i| self.clips[i].clone()).collect()
    }

    /// Raw clips shown in the Editor sidebar (always raw-only, respecting active favorites/game/search filters).
    pub(super) fn editor_clip_indices(&self) -> Vec<usize> {
        let q = self.search.trim().to_lowercase();
        let mut out = Vec::with_capacity(self.clips.len());
        for (i, c) in self.clips.iter().enumerate() {
            if c.kind != media::ClipKind::Raw {
                continue;
            }
            if self.fav_only && !self.favorites.contains(&c.path) {
                continue;
            }
            if let Some(ref gf) = self.game_filter {
                if c.game.as_deref() != Some(gf.as_str()) {
                    continue;
                }
            }
            if !q.is_empty() {
                let hit = c.name().to_lowercase().contains(&q)
                    || c.game.as_deref().unwrap_or("").to_lowercase().contains(&q);
                if !hit {
                    continue;
                }
            }
            out.push(i);
        }
        out
    }

    pub(super) fn editor_clips(&self) -> Vec<Clip> {
        self.editor_clip_indices().into_iter().map(|i| self.clips[i].clone()).collect()
    }

    /// Returns `(position_badge, clip_name, is_cut)` for the active clip in Viewer or Editor.
    pub(super) fn active_clip_header_info(&self) -> Option<(String, String, bool)> {
        let cur = self.player.as_ref().map(|p| &p.path)?;
        let name = cur.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if self.page == Page::Viewer && self.viewer_origin == Page::Archive {
            let vis = self.archive_visible_indices();
            if let Some(pos) = vis.iter().position(|&i| &self.archive_clips[i].path == cur) {
                return Some((format!("{} / {}", pos + 1, vis.len()), name, false));
            } else if !vis.is_empty() {
                return Some((format!("— / {}", vis.len()), name, false));
            } else {
                return Some(("1 / 1".into(), name, false));
            }
        }
        let vis = if self.page == Page::Editor {
            self.editor_clip_indices()
        } else {
            self.visible_indices()
        };
        let is_cut = self.clips.iter().find(|c| &c.path == cur).is_some_and(|c| c.kind == media::ClipKind::Cut);
        if let Some(pos) = vis.iter().position(|&i| &self.clips[i].path == cur) {
            Some((format!("{} / {}", pos + 1, vis.len()), name, is_cut))
        } else if !vis.is_empty() {
            Some((format!("— / {}", vis.len()), name, is_cut))
        } else {
            Some(("1 / 1".into(), name, is_cut))
        }
    }

    /// Move a corresponding Cut clip into its game folder inside the configured Archive folder
    /// after its compressed copy has been copied to clipboard. Runs off the UI thread so USB
    /// transfers never stall playback or UI responsiveness.
    pub(super) fn maybe_archive_cut_clip(&mut self, src: PathBuf, game: Option<String>) {
        if !self.settings.auto_archive_cuts || !self.settings.has_archive_folder() {
            return;
        }
        if self.archiving_paths.contains(&src) || !src.is_file() {
            return;
        }
        let archive_root = self.settings.archive_folder.clone();
        if src.starts_with(&archive_root) {
            return;
        }
        if !archive_root.is_dir() {
            self.notify(format!("Archive folder unavailable ({}) — kept cut clip", archive_root.display()), true);
            return;
        }
        // Release player handle if somehow currently playing the clip being archived
        if self.player.as_ref().is_some_and(|p| p.path == src) {
            self.close_player();
        }
        let cut_root = self.settings.effective_cut_folder();
        let game_name = game.unwrap_or_else(|| games::of_clip(&src, &cut_root));
        self.archiving_paths.insert(src.clone());

        if cfg!(test) {
            let dst = media::archive_cut_clip(&src, &archive_root, &game_name);
            let _ = self.tx.send(WorkerMsg::ArchiveMoveDone { src, dst });
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let dst = media::archive_cut_clip(&src, &archive_root, &game_name);
            let _ = tx.send(WorkerMsg::ArchiveMoveDone { src, dst });
        });
    }

    /// Keep the active clip visible in the Editor's clip sidebar when stepping through clips.
    fn ensure_editor_sidebar_visible(&mut self, path: &Path) {
        let vis = self.editor_clip_indices();
        let Some(idx) = vis.iter().position(|&i| self.clips[i].path == path) else { return };
        let row_h = 34.0f32;
        let list_h = (self.editor_sidebar_rect.h - 40.0).max(200.0);
        let y_top = idx as f32 * row_h;
        let y_bot = y_top + row_h;
        if y_top < self.editor_sidebar_target {
            self.editor_sidebar_target = y_top.clamp(0.0, self.editor_sidebar_max);
        } else if y_bot > self.editor_sidebar_target + list_h {
            self.editor_sidebar_target = (y_bot - list_h).clamp(0.0, self.editor_sidebar_max);
        }
    }

    fn toggle_queue_compress(&mut self, path: PathBuf) {
        let added = if self.compress_selected.remove(&path) {
            false
        } else {
            self.compress_selected.insert(path);
            true
        };
        let n = self.compress_selected.len();
        let msg = if added {
            format!("Queued for Compress ({n})")
        } else {
            format!("Removed from Compress queue ({n})")
        };
        if matches!(self.page, Page::Viewer | Page::Editor) {
            self.show_osd(msg);
        } else {
            self.notify(msg, false);
        }
    }

    fn save_settings(&mut self) {
        let _ = self.settings.save();
        std::thread::spawn(|| {
            let _ = app::ipc_send("RELOAD");
        });
    }

    fn save_favorites(&self) {
        let text: String = self.favorites.iter().map(|p| format!("{}\n", p.display())).collect();
        let _ = settings::write_whole(&Settings::favorites_path(), &text);
    }

    fn notify(&mut self, msg: impl Into<String>, bad: bool) {
        self.banner = Some((msg.into(), Instant::now(), bad));
    }

    /// Notify in-app when focused, and also send an OS-native notification when outside the app.
    fn notify_bg(&mut self, title: &str, body: impl Into<String>, bad: bool) {
        let body = body.into();
        self.notify(body.clone(), bad);
        if !self.window_focused && self.settings.popup {
            let t = title.to_string();
            std::thread::spawn(move || {
                let _ = toast::notify_native(&t, &body, bad, None);
            });
        }
    }

    fn poll_daemon(&mut self) {
        if self.ipc_busy {
            return;
        }
        self.ipc_busy = true;
        self.last_ipc = Instant::now();
        let want_stats = self.page == Page::Values || (self.page == Page::Settings && self.section == Section::Games);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (st, filled, sz, film, _, _, save_seq) = app::ipc_status();
            let stats = want_stats.then(app::ipc_stats);
            let _ = tx.send(WorkerMsg::DaemonStatus(st, filled, sz, film, save_seq, stats));
        });
    }

    fn send_daemon_cmd(&mut self, cmd: &'static str) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = app::ipc_send(cmd);
            let (st, filled, sz, film, _, _, save_seq) = app::ipc_status();
            let _ = tx.send(WorkerMsg::DaemonStatus(st, filled, sz, film, save_seq, None));
        });
    }

    fn start_daemon_bg(&mut self) {
        if let Ok(exe) = app::exe() {
            let _ = std::process::Command::new(exe).spawn();
            self.notify("Starting recorder...", false);
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                let (st, filled, sz, film, _, _, save_seq) = app::ipc_status();
                let _ = tx.send(WorkerMsg::DaemonStatus(st, filled, sz, film, save_seq, None));
            });
        }
    }

    fn request_thumb(&mut self, path: &Path) {
        if self.thumbs.contains_key(path) || self.thumb_req.contains(path) {
            return;
        }
        self.thumb_req.insert(path.to_path_buf());
        let (lock, cv) = &*self.thumb_queue;
        let mut q = lock.lock().unwrap();
        if q.len() >= 64 {
            if let Some(dropped) = q.pop_front() {
                self.thumb_req.remove(&dropped);
            }
        }
        q.push_back(path.to_path_buf());
        cv.notify_one();
    }

    /// Strictly detach libmpv's OpenGL render context while EGL is current before destroying the player.
    fn close_player(&mut self) {
        if let Some(mut pl) = self.player.take() {
            pl.destroy(self.gl_raw);
        }
    }

    fn open_clip(&mut self, path: PathBuf, edit: bool) {
        self.close_player();
        let wake = self.wake_proxy.as_ref().map(|proxy| {
            let p = proxy.clone();
            Arc::new(move || {
                let _ = p.send_event(UiWake::VideoFrame);
            }) as Arc<dyn Fn() + Send + Sync>
        });
        if let Some(mut pl) = Player::open_with_gl(&path, self.settings.volume as f32 / 100.0, self.gl_raw, wake) {
            self.trim_a = 0.0;
            self.trim_b = pl.duration;
            pl.loop_a = 0.0;
            pl.loop_b = pl.duration;
            pl.set_loop_mode(media::LoopMode::LoopSelection);
            pl.sync_audio(None);
            self.editor_zoom = 1.0;
            self.editor_view_start = 0.0;
            self.editor_undo.clear();
            self.editor_redo.clear();
            self.editor_shortcuts_open = false;
            self.editor_clip_bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
            self.player = Some(pl);
            self.page = if edit { Page::Editor } else { Page::Viewer };
            self.mixer_open = false;
            if edit {
                self.load_strip(&path);
                self.ensure_editor_sidebar_visible(&path);
            }
        } else {
            self.notify("Could not open clip", true);
        }
    }

    fn load_strip(&mut self, path: &Path) {
        if self.strip_for.as_deref() == Some(path) {
            return;
        }
        self.strip_for = Some(path.to_path_buf());
        self.strip = vec![None; STRIP];
        self.waveform = vec![0.0; WAVEFORM_BINS];
        let p = path.to_path_buf();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let wf = media::waveform(&p, WAVEFORM_BINS);
            let imgs = media::strip(&p, 160, STRIP);
            let _ = tx.send(WorkerMsg::Strip(p, imgs, wf));
        });
    }

    fn poll_worker(&mut self) -> bool {
        let mut dirty = false;
        while let Ok(msg) = self.rx.try_recv() {
            dirty = true;
            match msg {
                WorkerMsg::Thumb(p, img, dur) => {
                    if let Some(i) = img {
                        self.thumbs.insert(p.clone(), i);
                    }
                    if let Some(d) = dur {
                        if let Some(c) = self.clips.iter_mut().find(|c| c.path == p) {
                            c.len = Some(d);
                        }
                        if let Some(c) = self.archive_clips.iter_mut().find(|c| c.path == p) {
                            c.len = Some(d);
                        }
                    }
                }
                WorkerMsg::Strip(p, imgs, wf) => {
                    if self.strip_for.as_deref() == Some(p.as_path()) {
                        self.strip = imgs;
                        self.waveform = wf;
                    }
                }
                WorkerMsg::LibraryUpdated(clips) => {
                    self.apply_scanned_clips(clips, true);
                }
                WorkerMsg::ArchiveUpdated(clips) => {
                    self.apply_archive_clips(clips);
                }
                WorkerMsg::ArchiveMoveDone { src, dst } => {
                    self.archiving_paths.remove(&src);
                    match dst {
                        Ok(new_path) => {
                            for j in &mut self.compress_jobs {
                                if j.src == src {
                                    if let JobStatus::Done { ref mut archived, .. } = j.status {
                                        *archived = true;
                                    }
                                }
                            }
                            if self.favorites.remove(&src) {
                                self.favorites.insert(new_path.clone());
                                self.save_favorites();
                            }
                            if let Some(th) = self.thumbs.remove(&src) {
                                self.thumbs.insert(new_path.clone(), th);
                            }
                            self.selected.remove(&src);
                            self.compress_selected.remove(&src);
                            self.clips.retain(|c| c.path != src);
                            self.poke_watcher();
                            if self.archive_loaded || self.page == Page::Archive {
                                self.refresh_archive_async();
                            }
                            let name = new_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                            let folder = new_path
                                .parent()
                                .and_then(|p| p.file_name())
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_else(|| "Archive".into());
                            self.notify(format!("Archived \"{name}\" → {folder}"), false);
                        }
                        Err(e) => {
                            self.notify(format!("Archive skipped: {e}"), true);
                        }
                    }
                }
                WorkerMsg::ExportProgress(frac, detail) => {
                    if let Some(ref mut exp) = self.exporting {
                        exp.frac = frac;
                        exp.detail = detail;
                    }
                }
                WorkerMsg::ExportDone(res, new_path) => {
                    self.exporting = None;
                    match res {
                        Ok(msg) => {
                            self.notify_bg("Quantize", msg, false);
                            self.rescan();
                            self.poke_watcher();
                            if let Some(p) = new_path {
                                self.open_clip(p, self.page == Page::Editor);
                            }
                        }
                        Err(e) => self.notify_bg("Quantize", e, true),
                    }
                    self.pump_cut_queue();
                }
                WorkerMsg::CutJobDone { src, res, overwrite, focus_new, auto_queue } => {
                    self.cut_in_flight = None;
                    self.exporting = None;
                    match res {
                        Ok(final_path) => {
                            let viewing_src = self.player.as_ref().is_some_and(|p| p.path == src);
                            let was_page = self.page;
                            let want_focus = (focus_new || overwrite || viewing_src)
                                && viewing_src
                                && matches!(was_page, Page::Editor | Page::Viewer);
                            let more_for_src = self.cut_pending.iter().any(|j| j.src == src);
                            let should_trash_orig = !overwrite && final_path != src && src.exists() && !more_for_src;

                            if want_focus && should_trash_orig {
                                // Release open file handle before recycling the original
                                self.close_player();
                            }

                            let mut trashed_orig = false;
                            if should_trash_orig {
                                let favs_had = if self.favorites.remove(&src) {
                                    self.favorites.insert(final_path.clone());
                                    self.save_favorites();
                                    vec![src.clone()]
                                } else {
                                    vec![]
                                };
                                self.selected.remove(&src);
                                if self.renaming.as_ref().is_some_and(|r| r.path == src) {
                                    self.renaming = None;
                                }
                                let (moved, trashed) = media::recycle(&[src.clone()], false);
                                let pairs: Vec<(PathBuf, PathBuf)> = moved.into_iter().zip(trashed).collect();
                                if !pairs.is_empty() {
                                    trashed_orig = true;
                                    self.undo = Some(UndoEntry {
                                        pairs,
                                        favs: favs_had,
                                        page: was_page,
                                        clip: Some(src.clone()),
                                    });
                                }
                            }

                            let was_queued = self.compress_selected.remove(&src);
                            let queued_now = if overwrite {
                                if was_queued || auto_queue {
                                    self.compress_selected.insert(final_path.clone());
                                    true
                                } else {
                                    false
                                }
                            } else if auto_queue || was_queued {
                                self.compress_selected.insert(final_path.clone());
                                true
                            } else {
                                false
                            };

                            self.rescan();
                            self.poke_watcher();

                            if want_focus && final_path.exists() {
                                self.open_clip(final_path.clone(), was_page == Page::Editor);
                            }

                            if self.cut_pending.is_empty() {
                                let msg = if overwrite {
                                    if queued_now {
                                        format!("Clip overwritten · queued for Compress ({})", self.compress_selected.len())
                                    } else {
                                        "Clip overwritten".into()
                                    }
                                } else if trashed_orig {
                                    if queued_now {
                                        format!("Trimmed & original trashed · queued ({})", self.compress_selected.len())
                                    } else {
                                        "Trimmed · original moved to Trash (Ctrl+Z to undo)".into()
                                    }
                                } else if queued_now {
                                    format!("Cut saved & queued for Compress ({})", self.compress_selected.len())
                                } else {
                                    "Cut saved as new clip".into()
                                };
                                self.notify_bg("Quantize", msg, false);
                            }
                        }
                        Err(e) => {
                            self.rescan();
                            self.poke_watcher();
                            self.notify_bg("Quantize", e, true);
                        }
                    }
                    self.pump_cut_queue();
                }
                WorkerMsg::BatchJobUpdate(idx, status) => {
                    if matches!(status, JobStatus::Done { .. }) {
                        if let Some(src) = self.compress_jobs.get(idx).map(|j| j.src.clone()) {
                            self.compress_selected.remove(&src);
                        }
                        self.refresh_compressed_stems();
                    }
                    if let Some(j) = self.compress_jobs.get_mut(idx) {
                        j.status = status;
                    }
                }
                WorkerMsg::BatchFinished => {
                    self.compress_running = false;
                    self.refresh_compressed_stems();
                    let done = self.compress_jobs.iter().filter(|j| matches!(j.status, JobStatus::Done { .. })).count();
                    let failed = self.compress_jobs.iter().filter(|j| matches!(j.status, JobStatus::Failed(_))).count();
                    if done > 0 && failed == 0 {
                        self.notify_bg("Compression complete", format!("Compressed {done} {} for Discord", if done == 1 { "clip" } else { "clips" }), false);
                    } else if done > 0 {
                        self.notify_bg("Compression finished", format!("Compressed {done}, {failed} failed"), true);
                    } else if failed > 0 {
                        self.notify_bg("Compression failed", "No clips were compressed", true);
                    }
                }
                WorkerMsg::PasteReady { idx, auto } => {
                    self.paste_idx = idx;
                    self.paste_active = true;
                    self.paste_auto = auto;
                    if let Some(p) = self.paste_queue.get(idx).cloned() {
                        self.mark_job_copied(&p);
                    }
                }
                WorkerMsg::PasteFinished => {
                    self.paste_active = false;
                    self.paste_auto = false;
                    self.notify_bg("Quantize", "All clips pasted to Discord", false);
                }
                WorkerMsg::UpdateState(st) => {
                    self.update_state = st;
                }
                WorkerMsg::DaemonStatus(st, filled, sz, film, save_seq, stats) => {
                    self.ipc_busy = false;
                    self.daemon_state = st;
                    self.filled_ms = filled;
                    self.size_kb = sz;
                    self.film_ms = film;
                    if let Some(prev) = self.last_save_seq {
                        if save_seq != prev {
                            self.poke_watcher();
                        }
                    }
                    self.last_save_seq = Some(save_seq);
                    if let Some(s) = stats {
                        self.stats_text = s;
                    }
                }
                WorkerMsg::Devices(sc, od, md) => {
                    self.screens = sc;
                    self.out_devs = od;
                    self.mic_devs = md;
                }
                WorkerMsg::HwCaps(caps) => {
                    self.hw_caps = Some(caps);
                }
            }
        }
        dirty
    }

    fn open_save_cut_prompt(&mut self, advance_next: bool) {
        let Some(ref mut pl) = self.player else { return };
        let src = pl.path.clone();
        let was_playing = pl.playing;
        if was_playing {
            pl.set_playing(false);
        }
        let how = Sound {
            gain: pl.gain,
            parts: pl.part_gains,
            only_mix: false,
            no_video: false,
            bitrate: 0,
        };
        let stem = src.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        self.renaming = None;
        self.editing = None;
        self.menu = None;
        self.mixer_open = false;
        self.editor_shortcuts_open = false;
        self.save_cut_prompt = Some(SaveCutPrompt {
            src: src.clone(),
            a: self.trim_a,
            b: self.trim_b,
            how,
            advance_next,
            was_playing,
            input: RenameState::select_all_new(src, stem),
        });
    }

    fn cancel_save_cut_prompt(&mut self) {
        if let Some(prompt) = self.save_cut_prompt.take() {
            if prompt.was_playing {
                if let Some(ref mut pl) = self.player {
                    if pl.path == prompt.src {
                        pl.set_playing(true);
                    }
                }
            }
        }
    }

    fn confirm_save_cut_prompt(&mut self) {
        let Some(prompt) = self.save_cut_prompt.take() else { return };
        let clean = settings::file_name(&prompt.input.text);
        if clean.is_empty() {
            self.save_cut_prompt = Some(prompt);
            self.notify("Enter a clip name", true);
            return;
        }
        self.enqueue_cut_job(prompt.src, prompt.a, prompt.b, prompt.how, false, prompt.advance_next, Some(clean));
    }

    fn start_export_cut(&mut self, overwrite: bool, advance_next: bool) {
        let Some(ref pl) = self.player else { return };
        let src = pl.path.clone();
        let (a, b) = (self.trim_a, self.trim_b);
        let how = Sound {
            gain: pl.gain,
            parts: pl.part_gains,
            only_mix: false,
            no_video: false,
            bitrate: 0,
        };
        self.enqueue_cut_job(src, a, b, how, overwrite, advance_next, None);
    }

    fn enqueue_cut_job(
        &mut self,
        src: PathBuf,
        a: f64,
        b: f64,
        how: Sound,
        overwrite: bool,
        advance_next: bool,
        custom_name: Option<String>,
    ) {
        let next_clip = if advance_next {
            let vis = self.editor_clips();
            vis.iter().position(|c| c.path == src).and_then(|idx| {
                vis.get(idx + 1).map(|c| c.path.clone())
            })
        } else {
            None
        };

        let job = CutJob {
            src: src.clone(),
            a,
            b,
            how,
            overwrite,
            focus_new: !advance_next || next_clip.is_none(),
            auto_queue: self.settings.auto_queue_cuts,
            custom_name,
            game: games::label(&src).or_else(|| self.clips.iter().find(|c| c.path == src).and_then(|c| c.game.clone())),
            cut_root: self.settings.effective_cut_folder(),
            per_game: self.settings.folders,
        };
        self.cut_pending.push_back(job);
        self.pump_cut_queue();

        if advance_next {
            if let Some(next) = next_clip {
                self.open_clip(next, true);
                let rem = self.cut_pending.len() + usize::from(self.cut_in_flight.is_some());
                self.show_osd(if rem > 1 {
                    format!("Cut queued ({rem} saving) · Next clip")
                } else {
                    "Cut saving in background · Next clip".into()
                });
            } else {
                self.show_osd("Saving cut · Last clip in list");
            }
        } else {
            let rem = self.cut_pending.len() + usize::from(self.cut_in_flight.is_some());
            if rem > 1 {
                self.show_osd(format!("Cut queued ({rem} saving)"));
            } else {
                self.show_osd(if overwrite { "Overwriting clip..." } else { "Saving cut..." });
            }
        }
    }

    fn pump_cut_queue(&mut self) {
        if self.cut_in_flight.is_some() {
            // Keep badge count updated if user queued more cuts while one is running
            if let Some(ref mut exp) = self.exporting {
                let total_rem = self.cut_pending.len() + 1;
                if total_rem > 1 {
                    exp.label = format!("Saving cuts ({total_rem} left)...");
                }
            }
            return;
        }
        // Wait for any active Discord single-clip export before taking over the progress pill
        if self.exporting.is_some() {
            return;
        }
        let Some(job) = self.cut_pending.pop_front() else { return };
        let total_rem = self.cut_pending.len() + 1;
        let label = if total_rem > 1 {
            format!("Saving cuts ({total_rem} left)...")
        } else if job.overwrite {
            "Overwriting clip...".into()
        } else {
            "Saving cut...".into()
        };
        self.exporting = Some(ExportProgress {
            label,
            frac: None,
            detail: "Trimming & muxing...".into(),
            started: Instant::now(),
        });
        self.cut_in_flight = Some(job.clone());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let CutJob { src, a, b, how, overwrite, focus_new, auto_queue, custom_name, game, cut_root, per_game } = job;
            let out = if overwrite {
                src.with_extension("oc-ow.mp4")
            } else {
                let target_dir = if per_game {
                    let sub = settings::file_name(game.as_deref().unwrap_or(games::DESKTOP));
                    if sub.is_empty() { cut_root.clone() } else { cut_root.join(sub) }
                } else {
                    cut_root.clone()
                };
                let _ = std::fs::create_dir_all(&target_dir);
                if let Some(name) = custom_name.filter(|s| !s.is_empty()) {
                    let mut cand = target_dir.join(format!("{name}.mp4"));
                    if cand == src {
                        cand = target_dir.join(format!("{name} (cut).mp4"));
                        let mut i = 2u32;
                        while cand.exists() {
                            cand = target_dir.join(format!("{name} (cut {i}).mp4"));
                            i += 1;
                        }
                    } else {
                        let mut i = 2u32;
                        while cand.exists() {
                            cand = target_dir.join(format!("{name} ({i}).mp4"));
                            i += 1;
                        }
                    }
                    cand
                } else {
                    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
                    let mut cand = target_dir.join(format!("{stem} (cut).mp4"));
                    let mut i = 2u32;
                    while cand.exists() {
                        cand = target_dir.join(format!("{stem} (cut {i}).mp4"));
                        i += 1;
                    }
                    cand
                }
            };
            let _ = tx.send(WorkerMsg::ExportProgress(Some(0.25), "Processing video & audio...".into()));
            let res = cut::cut(&src, &out, a, b, &how);
            match res {
                Ok(()) => {
                    let _ = tx.send(WorkerMsg::ExportProgress(Some(1.0), "100%".into()));
                    let final_path = if overwrite {
                        let same_ext = src.extension().map(|e| e.eq_ignore_ascii_case("mp4")).unwrap_or(false);
                        if same_ext {
                            if std::fs::rename(&out, &src).is_ok() { src.clone() } else { out }
                        } else {
                            let dst_mp4 = src.with_extension("mp4");
                            let _ = std::fs::remove_file(&src);
                            if std::fs::rename(&out, &dst_mp4).is_ok() { dst_mp4 } else { out }
                        }
                    } else {
                        out
                    };
                    if let Some(g) = game {
                        let _ = games::set(&final_path, &g);
                    }
                    let _ = tx.send(WorkerMsg::CutJobDone {
                        src,
                        res: Ok(final_path),
                        overwrite,
                        focus_new,
                        auto_queue,
                    });
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    let _ = tx.send(WorkerMsg::CutJobDone {
                        src,
                        res: Err(format!("Cut failed: {e}")),
                        overwrite,
                        focus_new,
                        auto_queue,
                    });
                }
            }
        });
    }

    fn start_share_discord(&mut self, path: PathBuf) {
        if self.exporting.is_some() { return; }
        let (a, b, how, clip_dur) = if let Some(ref pl) = self.player.as_ref().filter(|p| p.path == path) {
            let (ta, tb) = if self.page == Page::Editor { (self.trim_a, self.trim_b) } else { (0.0, pl.duration) };
            (
                ta,
                tb,
                Sound { gain: pl.gain, parts: pl.part_gains, only_mix: true, no_video: false, bitrate: 0 },
                (tb - ta).max(0.5),
            )
        } else {
            (0.0, 1e9, Sound::SAME, media::seconds(&path).unwrap_or(15.0).max(0.5))
        };
        let mb = self.settings.discord_mb;
        let dest_dir = self.settings.effective_compressed_folder();
        let is_cut = self.clips.iter().find(|c| c.path == path).is_some_and(|c| c.kind == media::ClipKind::Cut);
        let clip_game = self
            .clips
            .iter()
            .find(|c| c.path == path)
            .and_then(|c| c.game.clone())
            .unwrap_or_else(|| games::of_clip(&path, &self.settings.effective_cut_folder()));
        let archive_target = if is_cut
            && self.settings.auto_archive_cuts
            && self.settings.has_archive_folder()
            && !path.starts_with(&self.settings.archive_folder)
        {
            Some(self.settings.archive_folder.clone())
        } else {
            None
        };
        self.exporting = Some(ExportProgress {
            label: format!("Compressing for Discord ({mb} MB)"),
            frac: Some(0.0),
            detail: "Starting...".into(),
            started: Instant::now(),
        });
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let last_emit = Mutex::new(Instant::now() - Duration::from_secs(1));
            let tx_p = tx.clone();
            match share::small_to(&path, Some(&dest_dir), a, b, &how, mb, &|frac| {
                let mut le = last_emit.lock().unwrap();
                if frac >= 0.99 || le.elapsed() >= Duration::from_millis(60) {
                    *le = Instant::now();
                    let pct = (frac.clamp(0.0, 1.0) * 100.0).round() as u32;
                    let el = t0.elapsed().as_secs_f64().max(0.05);
                    let mut parts = vec![format!("{pct}%")];
                    if frac > 0.03 {
                        let spd = clip_dur * frac as f64 / el;
                        if spd > 0.05 {
                            parts.push(format!("{spd:.1}x"));
                        }
                        if frac < 0.98 {
                            let eta = ((el / frac as f64) * (1.0 - frac as f64)).ceil() as u32;
                            parts.push(format!("~{eta}s left"));
                        }
                    }
                    let _ = tx_p.send(WorkerMsg::ExportProgress(Some(frac.clamp(0.0, 1.0)), parts.join(" · ")));
                }
                true
            }) {
                Ok((out, _lost)) => {
                    let copied = media::copy_files_to_clipboard(&[out.clone()]);
                    let sz_mb = std::fs::metadata(&out).map_or(0.0, |m| m.len() as f64 / 1e6);
                    let mut archived_note = String::new();
                    if copied {
                        if let Some(arch_root) = archive_target {
                            let dst = media::archive_cut_clip(&path, &arch_root, &clip_game);
                            if let Ok(ref moved_to) = dst {
                                let folder = moved_to
                                    .parent()
                                    .and_then(|p| p.file_name())
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "Archive".into());
                                archived_note = format!(" · archived → {folder}");
                            }
                            let _ = tx.send(WorkerMsg::ArchiveMoveDone { src: path.clone(), dst });
                        }
                    }
                    let msg = if copied {
                        format!("Copied for Discord ({sz_mb:.1} MB){archived_note}")
                    } else {
                        format!("Saved Discord copy ({sz_mb:.1} MB) to {}", out.display())
                    };
                    let _ = tx.send(WorkerMsg::ExportDone(Ok(msg), None));
                }
                Err(e) => {
                    let _ = tx.send(WorkerMsg::ExportDone(Err(format!("Discord copy failed: {e}")), None));
                }
            }
        });
    }

    fn delete_clips_now(&mut self, paths: Vec<PathBuf>) {
        let was_page = self.page;
        let was_clip = self.player.as_ref().map(|p| p.path.clone());
        let favs_had: Vec<PathBuf> = paths.iter().filter(|p| self.favorites.contains(*p)).cloned().collect();

        // Snapshot the next (or fallback previous) visible clip before recycling so deleting
        // the active clip in Viewer/Editor advances cleanly and autoplays it instead of bouncing to Library.
        let deleted_set: HashSet<&Path> = paths.iter().map(|p| p.as_path()).collect();
        let deleting_active = was_clip.as_ref().is_some_and(|c| deleted_set.contains(c.as_path()));
        let from_archive = was_page == Page::Archive || (was_page == Page::Viewer && self.viewer_origin == Page::Archive);
        let next_clip = if deleting_active && matches!(was_page, Page::Viewer | Page::Editor) {
            let cur = was_clip.as_ref().unwrap();
            let vis = if was_page == Page::Editor {
                self.editor_clips()
            } else if self.viewer_origin == Page::Archive {
                self.archive_visible_clips()
            } else {
                self.visible_clips()
            };
            vis.iter().position(|c| &c.path == cur).and_then(|cur_idx| {
                vis[cur_idx + 1..]
                    .iter()
                    .find(|c| !deleted_set.contains(c.path.as_path()))
                    .or_else(|| {
                        vis[..cur_idx]
                            .iter()
                            .rev()
                            .find(|c| !deleted_set.contains(c.path.as_path()))
                    })
                    .map(|c| c.path.clone())
            }).or_else(|| {
                vis.iter()
                    .find(|c| !deleted_set.contains(c.path.as_path()))
                    .map(|c| c.path.clone())
            })
        } else {
            None
        };

        let (moved, trashed) = media::recycle(&paths, false);
        let pairs: Vec<(PathBuf, PathBuf)> = moved.into_iter().zip(trashed).collect();
        if !pairs.is_empty() {
            for (orig, _) in &pairs {
                self.favorites.remove(orig);
                self.selected.remove(orig);
                self.archive_selected.remove(orig);
                self.archive_clips.retain(|c| &c.path != orig);
                if self.renaming.as_ref().is_some_and(|r| &r.path == orig) {
                    self.renaming = None;
                }
            }
            self.save_favorites();
            let active_moved = was_clip.as_ref().is_some_and(|c| pairs.iter().any(|(o, _)| o == c));
            self.undo = Some(UndoEntry { pairs, favs: favs_had, page: was_page, clip: was_clip });
            self.rescan();
            if from_archive {
                self.refresh_archive_async();
            }
            if active_moved {
                if let Some(next) = next_clip.filter(|p| p.exists()) {
                    self.open_clip(next, was_page == Page::Editor);
                } else {
                    self.close_player();
                    self.page = if was_page == Page::Viewer && self.viewer_origin == Page::Archive {
                        Page::Archive
                    } else {
                        Page::Library
                    };
                }
            }
            self.notify("Moved to Trash · Ctrl+Z to undo", false);
        }
    }

    fn execute(&mut self, act: Action, canvas: &Canvas) {
        if !matches!(act, Action::OpenMenu(_) | Action::Nop) {
            self.menu = None;
        }
        match act {
            Action::Page(p) => {
                self.listening_key = None;
                // The editor needs a clip: the newest raw clip (falling back to any clip), when none is open.
                if p == Page::Editor && self.player.is_none() {
                    let first = self.editor_clips().into_iter().next().or_else(|| self.visible_clips().into_iter().next());
                    match first {
                        Some(c) => self.open_clip(c.path, true),
                        None => self.notify("Save a clip first, then you can edit it here", false),
                    }
                    return;
                }
                if p == Page::Editor {
                    if let Some(path) = self.player.as_ref().map(|pl| pl.path.clone()) {
                        self.load_strip(&path);
                    }
                }
                if matches!(p, Page::Library | Page::Archive) {
                    self.close_player();
                }
                if p != self.page {
                    self.set_scroll = 0.0;
                    self.set_scroll_target = 0.0;
                }
                self.page = p;
                if p == Page::Values {
                    self.poll_daemon();
                } else if p == Page::Settings {
                    self.refresh_devices_async();
                } else if p == Page::Compress {
                    self.refresh_compressed_stems();
                } else if p == Page::Archive {
                    self.refresh_archive_async();
                }
            }
            Action::Nop => {}
            Action::Section(s) => {
                self.section = s;
                self.set_scroll = 0.0;
                self.set_scroll_target = 0.0;
                self.listening_key = None;
            }
            Action::OpenMenu(menu) => {
                if matches!(menu, Menu::Sound | Menu::Mic | Menu::Track(_)) {
                    self.refresh_devices_async();
                }
                self.menu = Some(OpenMenu { menu, anchor: None, bounds: R::default(), scroll: 0.0, max_scroll: 0.0 });
            }
            Action::CloseMenu => self.menu = None,
            Action::EditField(f) => self.edit_field(f),
            Action::SetSidebar(on, wide) => {
                (self.settings.sidebar, self.settings.sidebar_wide) = (on, wide);
                self.mo.snap = true;
                self.save_settings();
            }
            Action::StartDaemon => self.start_daemon_bg(),
            Action::SetUiScale(pct) => {
                self.settings.ui_scale = pct;
                self.scale_dirty = true;
                self.save_settings();
            }
            Action::SaveClip => {
                if self.daemon_state == 0 {
                    self.start_daemon_bg();
                } else {
                    // The recorder tells it when there is nothing to save, see `Daemon::trigger_save`.
                    if self.daemon_state != WAITING {
                        self.notify("Saving clip...", false);
                    }
                    self.send_daemon_cmd("SAVE");
                }
            }
            Action::ToggleRecord => {
                if self.daemon_state == 0 {
                    self.start_daemon_bg();
                } else {
                    self.send_daemon_cmd("RECORD");
                }
            }
            Action::TogglePause => {
                if self.daemon_state == 0 {
                    self.start_daemon_bg();
                } else {
                    self.send_daemon_cmd("PAUSE");
                }
            }
            Action::ToggleFavFilter => self.fav_only = !self.fav_only,
            Action::SetLibKindFilter(f) => {
                self.lib_kind_filter = f;
                self.lib_scroll = 0.0;
                self.lib_scroll_target = 0.0;
            }
            Action::SetSort(n) => {
                self.settings.sort = n;
                self.sort_clips();
                self.sort_archive_clips();
                self.save_settings();
            }
            Action::GameFilter(g) => {
                self.game_filter = g;
                self.lib_scroll = 0.0;
                self.lib_scroll_target = 0.0;
            }
            Action::ViewClip(p) => {
                if self.page == Page::Library && self.mods.shift_key() {
                    let vis = self.visible_indices();
                    let target_i = vis.iter().position(|&ci| self.clips[ci].path == p);
                    let anchor_i = self
                        .lib_select_anchor
                        .as_ref()
                        .and_then(|a| vis.iter().position(|&ci| &self.clips[ci].path == a));
                    if let (Some(a), Some(b)) = (anchor_i, target_i) {
                        let (lo, hi) = (a.min(b), a.max(b));
                        for &ci in &vis[lo..=hi] {
                            self.selected.insert(self.clips[ci].path.clone());
                        }
                    } else {
                        self.selected.insert(p.clone());
                        self.lib_select_anchor = Some(p);
                    }
                } else if self.mods.control_key() && self.page == Page::Library {
                    if !self.selected.remove(&p) {
                        self.selected.insert(p.clone());
                    }
                    self.lib_select_anchor = Some(p);
                } else if self.page == Page::Archive && self.mods.shift_key() {
                    let vis = self.archive_visible_indices();
                    let target_i = vis.iter().position(|&ci| self.archive_clips[ci].path == p);
                    let anchor_i = self
                        .archive_select_anchor
                        .as_ref()
                        .and_then(|a| vis.iter().position(|&ci| &self.archive_clips[ci].path == a));
                    if let (Some(a), Some(b)) = (anchor_i, target_i) {
                        let (lo, hi) = (a.min(b), a.max(b));
                        for &ci in &vis[lo..=hi] {
                            self.archive_selected.insert(self.archive_clips[ci].path.clone());
                        }
                    } else {
                        self.archive_selected.insert(p.clone());
                        self.archive_select_anchor = Some(p);
                    }
                } else if self.mods.control_key() && self.page == Page::Archive {
                    if !self.archive_selected.remove(&p) {
                        self.archive_selected.insert(p.clone());
                    }
                    self.archive_select_anchor = Some(p);
                } else if self.player.as_ref().is_some_and(|pl| pl.path == p) {
                    if let Some(ref mut pl) = self.player {
                        pl.loop_a = 0.0;
                        pl.loop_b = pl.duration;
                        pl.sync_audio(None);
                    }
                    self.page = Page::Viewer;
                    self.mixer_open = false;
                    self.editor_shortcuts_open = false;
                } else {
                    if self.page == Page::Archive {
                        self.viewer_origin = Page::Archive;
                        self.archive_selected.clear();
                        self.archive_select_anchor = Some(p.clone());
                    } else if self.page == Page::Library {
                        self.viewer_origin = Page::Library;
                        self.selected.clear();
                        self.lib_select_anchor = Some(p.clone());
                    }
                    self.open_clip(p, false);
                }
            }
            Action::EditClip(p) => {
                if self.player.as_ref().is_some_and(|pl| pl.path == p) {
                    if self.page != Page::Editor {
                        let dur = self.player.as_ref().unwrap().duration;
                        self.trim_a = 0.0;
                        self.trim_b = dur;
                        if let Some(ref mut pl) = self.player {
                            pl.loop_a = 0.0;
                            pl.loop_b = dur;
                            if pl.loop_mode == media::LoopMode::FullVideo {
                                pl.set_loop_mode(media::LoopMode::LoopSelection);
                            }
                            pl.sync_audio(None);
                        }
                        self.editor_zoom = 1.0;
                        self.editor_view_start = 0.0;
                        self.editor_undo.clear();
                        self.editor_redo.clear();
                        self.editor_clip_bytes = std::fs::metadata(&p).map_or(0, |m| m.len());
                    }
                    self.page = Page::Editor;
                    self.mixer_open = false;
                    self.editor_shortcuts_open = false;
                    self.load_strip(&p);
                    self.ensure_editor_sidebar_visible(&p);
                } else {
                    self.open_clip(p, true);
                }
            }
            Action::QueueCompressToggle(p) => self.toggle_queue_compress(p),
            Action::CompressSelectedFromLibrary => {
                if !self.selected.is_empty() {
                    let count = self.selected.len();
                    for p in self.selected.drain() {
                        self.compress_selected.insert(p);
                    }
                    self.close_player();
                    self.refresh_compressed_stems();
                    self.page = Page::Compress;
                    self.notify(
                        format!("Queued {count} {} for Batch Compress", if count == 1 { "clip" } else { "clips" }),
                        false,
                    );
                }
            }
            Action::ToggleFav(p) => {
                if !self.favorites.remove(&p) {
                    self.favorites.insert(p);
                }
                self.save_favorites();
            }
            Action::CopyClip(p) => {
                if media::copy_files_to_clipboard(&[p]) {
                    self.notify("Copied to clipboard", false);
                } else {
                    self.notify("Install wl-clipboard or xclip to copy", true);
                }
            }
            Action::ShareDiscord(p) => self.start_share_discord(p),
            Action::RevealClip(p) => media::reveal_in_file_manager(&p),
            Action::DeleteClips(paths) => {
                if !paths.is_empty() {
                    if self.settings.confirm_dialogs {
                        self.confirm_delete = Some(paths);
                    } else {
                        self.delete_clips_now(paths);
                    }
                }
            }
            Action::CancelDelete => self.confirm_delete = None,
            Action::ConfirmDelete => {
                if let Some(paths) = self.confirm_delete.take() {
                    self.delete_clips_now(paths);
                }
            }
            Action::UndoDelete => {
                if let Some(u) = self.undo.take() {
                    let restored = media::restore(&u.pairs);
                    if !restored.is_empty() {
                        for f in u.favs { self.favorites.insert(f); }
                        self.save_favorites();
                        self.rescan();
                        if self.archive_loaded || self.page == Page::Archive || u.page == Page::Archive {
                            self.refresh_archive_async();
                        }
                        if let Some(c) = u.clip {
                            if !matches!(u.page, Page::Library | Page::Archive) && c.exists() {
                                self.open_clip(c, u.page == Page::Editor);
                            }
                        }
                        self.notify("Restored from Trash", false);
                    }
                }
            }
            Action::SelectAll => {
                for c in self.visible_clips() {
                    self.selected.insert(c.path);
                }
            }
            Action::SelectNone => self.selected.clear(),
            Action::PlayPause => {
                if let Some(ref mut pl) = self.player {
                    if pl.playing {
                        pl.set_playing(false);
                        self.show_osd("Paused");
                    } else {
                        if pl.speed < 0.0 {
                            pl.speed = 1.0;
                        }
                        pl.set_playing(true);
                        self.show_osd("Playing");
                    }
                }
            }
            Action::VideoSurfaceClick => {
                let now = Instant::now();
                let pos = self.mouse;
                let is_double = self.last_video_click.is_some_and(|(t, (lx, ly))| {
                    now.duration_since(t) <= Duration::from_millis(320) && (pos.0 - lx).hypot(pos.1 - ly) <= 8.0
                });
                if is_double && self.page == Page::Viewer {
                    self.last_video_click = None;
                    // Undo the play/pause toggle from click 1 and toggle fullscreen (Haruna/mpv feel)
                    if let Some(ref mut pl) = self.player {
                        let next = !pl.playing;
                        pl.set_playing(next);
                    }
                    self.execute(Action::ToggleFullscreen, canvas);
                } else {
                    self.last_video_click = Some((now, pos));
                    self.execute(Action::PlayPause, canvas);
                }
            }
            Action::Screenshot => {
                let folder = self.settings.folder.clone();
                if let Some(ref pl) = self.player {
                    match pl.save_screenshot(&folder) {
                        Ok(p) => {
                            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("screenshot.png");
                            self.show_osd(format!("Saved frame · {name}"));
                            self.notify(format!("Saved screenshot: {name}"), false);
                        }
                        Err(e) => self.notify(e, true),
                    }
                }
            }
            Action::ToggleStats => {
                self.player_stats_open = !self.player_stats_open;
            }
            Action::StepSec(dt) => {
                if let Some(ref mut pl) = self.player {
                    let t = (pl.pos + dt).clamp(0.0, pl.duration);
                    let dur = pl.duration;
                    pl.seek(t);
                    let sign = if dt >= 0.0 { "+" } else { "" };
                    self.show_osd(format!("{sign}{:.0}s  ·  {}", dt, clock(t)));
                    if self.page == Page::Editor {
                        self.editor_ensure_visible(t, dur);
                    }
                }
            }
            Action::StepFrame(df) => {
                if let Some(ref mut pl) = self.player {
                    pl.step_frame(df);
                    let (t, dur) = (pl.pos, pl.duration);
                    if self.page == Page::Editor {
                        self.editor_ensure_visible(t, dur);
                    }
                }
            }
            Action::SetTrimStartHere => {
                self.editor_mark_in_here();
                self.notify(format!("Clip start set to {}", clock_precise(self.trim_a)), false);
            }
            Action::SetTrimEndHere => {
                self.editor_mark_out_here();
                self.notify(format!("Clip end set to {}", clock_precise(self.trim_b)), false);
            }
            Action::ResetTrim => {
                if let Some(dur) = self.player.as_ref().map(|p| p.duration) {
                    if self.trim_a > 0.01 || self.trim_b < dur - 0.01 {
                        self.editor_push_undo(self.trim_a, self.trim_b);
                        self.editor_set_trim(0.0, dur);
                        self.notify("Trim handles reset", false);
                    }
                }
            }
            Action::JumpToTrimStart => {
                let target = self.trim_a;
                if let Some(ref mut pl) = self.player {
                    let dur = pl.duration;
                    pl.seek(target);
                    self.editor_ensure_visible(target, dur);
                }
            }
            Action::JumpToTrimEnd => {
                let target = self.trim_b;
                if let Some(ref mut pl) = self.player {
                    let dur = pl.duration;
                    pl.seek(target);
                    self.editor_ensure_visible(target, dur);
                }
            }
            Action::PreviewTrim => {
                let target = self.trim_a;
                if let Some(ref mut pl) = self.player {
                    let dur = pl.duration;
                    if pl.speed <= 0.0 {
                        pl.speed = 1.0;
                    }
                    if pl.loop_mode == media::LoopMode::FullVideo {
                        pl.set_loop_mode(media::LoopMode::LoopSelection);
                    }
                    pl.seek(target);
                    pl.set_playing(true);
                    self.editor_ensure_visible(target, dur);
                }
            }
            Action::ToggleLoopSelection => {
                if let Some(ref mut pl) = self.player {
                    let (next, msg) = if self.page == Page::Editor {
                        match pl.loop_mode {
                            media::LoopMode::LoopSelection => (media::LoopMode::PlayOnce, "Play selection once & pause"),
                            media::LoopMode::PlayOnce => (media::LoopMode::FullVideo, "Full video"),
                            media::LoopMode::FullVideo => (media::LoopMode::LoopSelection, "Loop selection"),
                        }
                    } else {
                        match pl.loop_mode {
                            media::LoopMode::LoopSelection => (media::LoopMode::PlayOnce, "Play once & pause"),
                            media::LoopMode::PlayOnce | media::LoopMode::FullVideo => (media::LoopMode::LoopSelection, "Loop: On"),
                        }
                    };
                    pl.set_loop_mode(next);
                    self.show_osd(msg);
                }
            }
            Action::CycleSpeed => {
                if let Some(ref mut pl) = self.player {
                    let next = editor_page::SPEED_STEPS
                        .iter()
                        .copied()
                        .find(|&s| s > pl.speed + 0.05)
                        .unwrap_or(editor_page::SPEED_STEPS[0]);
                    pl.set_speed(next);
                    self.show_osd(format!("Speed {}", editor_page::speed_label(next)));
                }
            }
            Action::ZoomTimeline(factor) => {
                if let Some(pos) = self.player.as_ref().map(|p| p.pos) {
                    self.editor_zoom_around(factor, pos);
                }
            }
            Action::ResetZoom => {
                self.editor_zoom = 1.0;
                self.editor_view_start = 0.0;
            }
            Action::EditorUndo => {
                if self.editor_undo_trim() {
                    self.notify("Undid trim change", false);
                }
            }
            Action::EditorRedo => {
                if self.editor_redo_trim() {
                    self.notify("Redid trim change", false);
                }
            }
            Action::ToggleShortcuts => {
                self.editor_shortcuts_open = !self.editor_shortcuts_open;
                if self.editor_shortcuts_open {
                    self.mixer_open = false;
                }
            }
            Action::PrevClip | Action::NextClip => {
                let vis = if self.page == Page::Editor {
                    self.editor_clips()
                } else if self.page == Page::Viewer && self.viewer_origin == Page::Archive {
                    self.archive_visible_clips()
                } else {
                    self.visible_clips()
                };
                if let Some(cur) = self.player.as_ref().map(|p| p.path.clone()) {
                    if let Some(idx) = vis.iter().position(|c| c.path == cur) {
                        let next_i = if matches!(act, Action::PrevClip) {
                            idx.saturating_sub(1)
                        } else {
                            (idx + 1).min(vis.len().saturating_sub(1))
                        };
                        if next_i != idx {
                            self.open_clip(vis[next_i].path.clone(), self.page == Page::Editor);
                        }
                    } else if let Some(first) = vis.first() {
                        self.open_clip(first.path.clone(), self.page == Page::Editor);
                    }
                }
            }
            Action::ToggleMute => {
                let osd = if let Some(ref mut pl) = self.player {
                    pl.muted = !pl.muted;
                    pl.sync_audio(None);
                    Some(if pl.muted { "Muted".into() } else { format!("Volume {}%", (pl.volume * 100.0).round() as u32) })
                } else {
                    None
                };
                if let Some(msg) = osd {
                    self.show_osd(msg);
                }
            }
            Action::ToggleFullscreen => {
                self.fullscreen = !self.fullscreen;
                self.need_fullscreen = Some(self.fullscreen);
            }
            Action::ToggleSidebar => {
                self.settings.column = !self.settings.column;
                self.save_settings();
            }
            Action::ToggleMixer => {
                self.mixer_open = !self.mixer_open;
                if self.mixer_open {
                    self.editor_shortcuts_open = false;
                }
            }
            Action::ResetGain => {
                if let Some(ref mut pl) = self.player {
                    pl.gain = 1.0;
                    pl.sync_audio(None);
                }
            }
            Action::PartGain(i, g) => {
                if let Some(ref mut pl) = self.player {
                    pl.set_part_gain(i, g);
                }
            }
            Action::PartMute(i) => {
                if let Some(ref mut pl) = self.player {
                    pl.toggle_part_mute(i);
                }
            }
            Action::PartSolo(i) => {
                if let Some(ref mut pl) = self.player {
                    pl.toggle_part_solo(i);
                }
            }
            Action::ResetPartGains => {
                if let Some(ref mut pl) = self.player {
                    pl.reset_all_tracks();
                }
            }
            Action::CutSaveNew => self.start_export_cut(false, false),
            Action::CutSaveAndNext => self.start_export_cut(false, true),
            Action::CutOverwrite => self.start_export_cut(true, false),
            Action::PromptSaveCut(advance_next) => self.open_save_cut_prompt(advance_next),
            Action::ConfirmSaveCut => self.confirm_save_cut_prompt(),
            Action::CancelSaveCut => self.cancel_save_cut_prompt(),
            Action::SaveCutInput => {}
            Action::PromptSubfolder(paths) => self.open_subfolder_prompt(paths),
            Action::ConfirmSubfolderPrompt => self.confirm_subfolder_prompt(None),
            Action::CancelSubfolderPrompt => self.cancel_subfolder_prompt(),
            Action::PickSubfolder(name) => self.confirm_subfolder_prompt(Some(name)),
            Action::SubfolderInput => {}
            // Settings actions
            Action::Preset(id) => {
                if let Some(&(_, _, h, fps, q)) = PRESETS.iter().find(|p| p.0 == id) {
                    self.settings.remember_custom_preset();
                    self.settings.height = h;
                    self.settings.fps = fps;
                    self.settings.quality = q;
                    self.save_settings();
                }
            }
            Action::CustomPreset => {
                if let Some((h, fps, q)) = self.settings.custom_preset {
                    self.settings.height = h;
                    self.settings.fps = fps;
                    self.settings.quality = q;
                    self.save_settings();
                } else if self.settings.is_builtin_preset() {
                    self.notify("Adjust Resolution, Frame rate or Quality to save your Custom preset", false);
                }
            }
            Action::SetFps(f) => {
                self.settings.fps = f.clamp(10, 240);
                self.settings.remember_custom_preset();
                self.save_settings();
            }
            Action::SetHeight(h) => {
                self.settings.height = h;
                self.settings.remember_custom_preset();
                self.save_settings();
            }
            Action::SetCodec(c) => {
                self.settings.codec = c.min(2);
                self.save_settings();
            }
            Action::SetEncPreset(p) => {
                self.settings.enc_preset = p.min(2);
                self.save_settings();
            }
            Action::KeyListen(i) => self.listening_key = Some(Some(i)),
            Action::RecordKeyListen => self.listening_key = Some(None),
            Action::RecordKeyClear => { self.settings.record_vk = 0; self.settings.record_mods = 0; self.save_settings(); }
            Action::KeyRemove(i) => {
                let mut k = self.settings.keys();
                if k.len() > 1 && i < k.len() {
                    k.remove(i);
                    self.settings.set_keys(k);
                    self.save_settings();
                }
            }
            Action::KeyAdd => {
                if let Some(nk) = self.settings.next_key() {
                    self.settings.more.push(nk);
                    self.save_settings();
                }
            }
            Action::ToggleDesktopAudio => { self.settings.desktop_audio = !self.settings.desktop_audio; self.save_settings(); }
            Action::SetSoundDev(id) => { (self.settings.sound_device, self.settings.desktop_audio) = (id, true); self.save_settings(); }
            Action::ToggleMic => { self.settings.mic = !self.settings.mic; self.save_settings(); }
            Action::SetMicDev(id) => { (self.settings.mic_device, self.settings.mic) = (id, true); self.save_settings(); }
            Action::SetAudioTracks(n) => { self.settings.audio_tracks = n.min(crate::audio::MAX_PARTS as u32); self.save_settings(); }
            Action::SetTrackDev(i, spec) => {
                if let Some(t) = self.settings.track_devices.get_mut(i) {
                    *t = spec;
                    self.save_settings();
                }
            }
            Action::ToggleDisk => { self.settings.disk = !self.settings.disk; self.save_settings(); }
            Action::ToggleNameToken(i) => {
                let (text, mut on) = settings::name_parts(&self.settings.name);
                on[i] = !on[i];
                let p = settings::name_pattern(&text, on);
                if !p.is_empty() {
                    self.settings.name = p;
                    self.save_settings();
                }
            }
            Action::SetDate(d) => { self.settings.date = d; self.save_settings(); }
            Action::ToggleOnGame => { self.settings.on_game = !self.settings.on_game; self.save_settings(); }
            Action::ToggleFolders => { self.settings.folders = !self.settings.folders; self.save_settings(); }
            Action::SetLimitGb(gb) => { self.settings.limit_gb = gb; self.save_settings(); }
            Action::SetDiscordMb(mb) => { self.settings.discord_mb = mb; self.save_settings(); }
            Action::ToggleDiscord => { self.settings.discord = !self.settings.discord; self.save_settings(); }
            Action::TogglePopup => { self.settings.popup = !self.settings.popup; self.save_settings(); }
            Action::SetCorner(c) => { self.settings.corner = c.min(3); self.save_settings(); }
            Action::ToggleSound => { self.settings.sound = !self.settings.sound; self.save_settings(); }
            Action::ToggleAutostart => {
                set_autostart(!self.autostart);
                self.autostart = autostart_is_on();
            }
            Action::ToggleUpdates => { self.settings.updates = !self.settings.updates; self.save_settings(); }
            Action::ToggleConfirmDialogs => {
                self.settings.confirm_dialogs = !self.settings.confirm_dialogs;
                if !self.settings.confirm_dialogs {
                    self.confirm_delete = None;
                }
                self.save_settings();
            }
            Action::ToggleAutoQueueCuts => {
                self.settings.auto_queue_cuts = !self.settings.auto_queue_cuts;
                self.save_settings();
            }
            Action::ToggleAutoArchiveCuts => {
                self.settings.auto_archive_cuts = !self.settings.auto_archive_cuts;
                self.save_settings();
            }
            Action::ToggleLog => {
                self.settings.log = !self.settings.log;
                crate::log::set(self.settings.log);
                self.save_settings();
            }
            Action::OpenLogFolder => {
                if let Some(p) = crate::log::path().parent() {
                    let _ = std::process::Command::new("xdg-open").arg(p).spawn();
                }
            }
            Action::BrowseFolder => {
                if let Some(f) = media::pick_folder_titled(&self.settings.folder, "Quantize — Raw clips folder") {
                    self.settings.folder = f;
                    self.save_settings();
                    self.rescan();
                    self.sync_watch_dirs();
                }
            }
            Action::BrowseCutFolder => {
                let start = self.settings.effective_cut_folder();
                if let Some(f) = media::pick_folder_titled(&start, "Quantize — Cut clips folder") {
                    self.settings.cut_folder = if f == self.settings.folder { PathBuf::new() } else { f };
                    self.save_settings();
                    self.rescan();
                    self.sync_watch_dirs();
                }
            }
            Action::ResetCutFolder => {
                self.settings.cut_folder.clear();
                self.save_settings();
                self.rescan();
                self.sync_watch_dirs();
            }
            Action::BrowseCompressedFolder => {
                let start = self.settings.effective_compressed_folder();
                if let Some(f) = media::pick_folder_titled(&start, "Quantize — Compressed clips folder") {
                    self.settings.compressed_folder = f;
                    self.save_settings();
                    self.rescan();
                    self.sync_watch_dirs();
                }
            }
            Action::ResetCompressedFolder => {
                self.settings.compressed_folder.clear();
                self.save_settings();
                self.rescan();
                self.sync_watch_dirs();
            }
            Action::OpenCompressedFolder => {
                let dir = self.compress_dest.clone().unwrap_or_else(|| self.settings.effective_compressed_folder());
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
            }
            Action::BrowseArchiveFolder => {
                let start = if self.settings.has_archive_folder() && self.settings.archive_folder.exists() {
                    self.settings.archive_folder.clone()
                } else {
                    self.settings.folder.clone()
                };
                if let Some(f) = media::pick_folder_titled(&start, "Quantize — Archive clips folder") {
                    self.settings.archive_folder = f;
                    self.save_settings();
                    self.archive_game_filter = None;
                    self.archive_scroll = 0.0;
                    self.archive_scroll_target = 0.0;
                    self.rescan();
                    self.refresh_archive_async();
                }
            }
            Action::ResetArchiveFolder => {
                self.settings.archive_folder.clear();
                self.save_settings();
                self.archive_clips.clear();
                self.archive_games_seen.clear();
                self.archive_game_filter = None;
                self.archive_selected.clear();
                self.archive_loaded = false;
                self.rescan();
            }
            Action::OpenArchiveFolder => {
                if self.settings.has_archive_folder() && self.settings.archive_folder.is_dir() {
                    let _ = std::process::Command::new("xdg-open").arg(&self.settings.archive_folder).spawn();
                } else {
                    self.notify("Archive folder is not available", true);
                }
            }
            Action::RefreshArchive => {
                self.refresh_archive_async();
            }
            Action::ToggleArchiveFavFilter => {
                self.archive_fav_only = !self.archive_fav_only;
                self.archive_scroll = 0.0;
                self.archive_scroll_target = 0.0;
            }
            Action::ArchiveGameFilter(g) => {
                self.archive_game_filter = g;
                self.archive_scroll = 0.0;
                self.archive_scroll_target = 0.0;
            }
            Action::ArchiveSearchBox => {
                self.archive_search_focus = true;
            }
            Action::ArchiveSelectAll => {
                for c in self.archive_visible_clips() {
                    self.archive_selected.insert(c.path);
                }
            }
            Action::ArchiveSelectNone => {
                self.archive_selected.clear();
            }
            Action::SetCompressFilter(f) => {
                self.compress_filter = f;
                self.compress_scroll = 0.0;
                self.compress_scroll_target = 0.0;
            }
            Action::ToggleCompressFavFilter => {
                self.compress_fav_only = !self.compress_fav_only;
                self.compress_scroll = 0.0;
                self.compress_scroll_target = 0.0;
            }
            Action::ToggleCompressQueuedOnly => {
                self.compress_queued_only = !self.compress_queued_only;
                self.compress_scroll = 0.0;
                self.compress_scroll_target = 0.0;
            }
            Action::CompressGameFilter(g) => {
                self.compress_game_filter = g;
                self.compress_scroll = 0.0;
                self.compress_scroll_target = 0.0;
            }
            Action::CompressSearchBox => {
                self.compress_search_focus = true;
            }
            Action::CompressSelectUncompressed => {
                let idxs = self.compress_visible_indices();
                for i in idxs {
                    if !self.is_already_compressed(&self.clips[i]) {
                        self.compress_selected.insert(self.clips[i].path.clone());
                    }
                }
            }
            Action::CompressToggle(p) => {
                if self.mods.shift_key() {
                    let vis = self.compress_visible_indices();
                    let target_i = vis.iter().position(|&ci| self.clips[ci].path == p);
                    let anchor_i = self
                        .compress_select_anchor
                        .as_ref()
                        .and_then(|a| vis.iter().position(|&ci| &self.clips[ci].path == a));
                    if let (Some(a), Some(b)) = (anchor_i, target_i) {
                        let (lo, hi) = (a.min(b), a.max(b));
                        for &ci in &vis[lo..=hi] {
                            self.compress_selected.insert(self.clips[ci].path.clone());
                        }
                    } else {
                        self.compress_selected.insert(p.clone());
                        self.compress_select_anchor = Some(p);
                    }
                } else {
                    if !self.compress_selected.remove(&p) {
                        self.compress_selected.insert(p.clone());
                    }
                    self.compress_select_anchor = Some(p);
                }
            }
            Action::CompressSelectAll => {
                let idxs = self.compress_visible_indices();
                for i in idxs {
                    self.compress_selected.insert(self.clips[i].path.clone());
                }
            }
            Action::CompressSelectNone => {
                self.compress_selected.clear();
                self.compress_queued_only = false;
            }
            Action::CompressStart => self.start_batch_compress(),
            Action::CompressRetryFailed => self.retry_failed_compress(),
            Action::CompressCancel => {
                self.compress_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                self.notify("Cancelling...", false);
            }
            Action::CompressClearBatch => {
                if !self.compress_running {
                    self.stop_paste_queue();
                    self.compress_jobs.clear();
                    self.compress_selected.clear();
                    self.compress_scroll = 0.0;
                    self.compress_scroll_target = 0.0;
                }
            }
            Action::CompressCopyAll => {
                let done: Vec<PathBuf> = self
                    .compress_jobs
                    .iter()
                    .filter_map(|j| match &j.status {
                        JobStatus::Done { out, .. } => Some(out.clone()),
                        _ => None,
                    })
                    .collect();
                if !done.is_empty() {
                    if media::copy_files_to_clipboard(&done) {
                        for p in &done {
                            self.mark_job_copied(p);
                        }
                        self.notify(
                            format!("Copied {} {} to clipboard", done.len(), if done.len() == 1 { "clip" } else { "clips" }),
                            false,
                        );
                    } else {
                        self.notify("Install wl-clipboard or xclip to copy files", true);
                    }
                }
            }
            Action::CompressCopyOne(p) => {
                if media::copy_files_to_clipboard(&[p.clone()]) {
                    self.mark_job_copied(&p);
                    let name = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    self.notify(format!("Copied \"{name}\" for Discord"), false);
                } else {
                    self.notify("Install wl-clipboard or xclip to copy files", true);
                }
            }
            Action::PasteOneByOne => self.start_paste_one_by_one(0),
            Action::PasteNextManual => self.paste_next_manual(),
            Action::PasteStop => self.stop_paste_queue(),
            Action::ToggleAddGameMenu => {
                self.add_game_open = !self.add_game_open;
                if self.add_game_open {
                    self.running_apps = games::running_apps();
                }
            }
            Action::AddRunningGame(exe, name) => {
                self.settings.games.push((exe, name));
                self.add_game_open = false;
                self.save_settings();
            }
            Action::RemoveGame(i) => {
                if i < self.settings.games.len() {
                    self.settings.games.remove(i);
                    self.save_settings();
                }
            }
            Action::CheckUpdate => {
                self.update_state = update::State::Asking;
                let tx = self.tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(WorkerMsg::UpdateState(update::look()));
                });
            }
            Action::InstallUpdate => {
                if let Some(v) = self.update_state.version().map(|s| s.to_string()) {
                    let st = self.daemon_state;
                    let tx = self.tx.clone();
                    self.update_state = update::State::Loading(
                        v.clone(),
                        update::Progress { frac: 0.0, downloaded: 0, total: 0, speed_bps: 0.0, stage: "Connecting" },
                    );
                    std::thread::spawn(move || {
                        let v_cb = v.clone();
                        let tx_cb = tx.clone();
                        if update::install(&v, &|p| {
                            let _ = tx_cb.send(WorkerMsg::UpdateState(update::State::Loading(v_cb.clone(), p)));
                        }) {
                            update::restart(st);
                            std::process::exit(0);
                        } else {
                            let _ = tx.send(WorkerMsg::UpdateState(update::State::Failed));
                        }
                    });
                }
            }
            Action::SearchBox => self.search_focus = true,
            Action::RenameClip(p) => {
                if let Some(ref mut ren) = self.renaming {
                    if ren.path == p {
                        ren.select_all();
                        return;
                    }
                }
                self.commit_rename();
                let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                self.renaming = Some(RenameState::select_all_new(p, stem));
            }
            Action::RenameTitle(_) => {}
            Action::SetScreen(id) => {
                self.settings.screen = id;
                self.save_settings();
            }
            Action::ResetWaylandScreen => {
                self.settings.restore_token.clear();
                let _ = self.settings.save();
                self.send_daemon_cmd("RESET_SCREEN");
                self.notify("Choose capture monitor in the KDE portal prompt", false);
            }
            Action::SeekBar
            | Action::VolumeSlider
            | Action::DragTrimA
            | Action::DragTrimB
            | Action::DragTrimRegion
            | Action::DragTimelinePan
            | Action::DragGain
            | Action::MasterGainSlider
            | Action::PartGainSlider(_)
            | Action::QualitySlider
            | Action::MicVolSlider
            | Action::KeyLengthSlider(_)
            | Action::ScrollBarLib
            | Action::ScrollBarArchive
            | Action::ScrollBarSet
            | Action::ScrollBarCompress
            | Action::ScrollBarEditorSide => {}
        }
    }

    // ---------------------------------------------------------------- Drawing

    fn hit(&mut self, rect: R, action: Action) -> bool {
        let cursor = match action {
            Action::SeekBar
            | Action::VolumeSlider
            | Action::DragTrimA
            | Action::DragTrimB
            | Action::MasterGainSlider
            | Action::QualitySlider
            | Action::MicVolSlider
            | Action::KeyLengthSlider(_) => CursorIcon::EwResize,
            Action::DragTrimRegion | Action::DragTimelinePan => CursorIcon::Grab,
            Action::DragGain
            | Action::ScrollBarLib
            | Action::ScrollBarArchive
            | Action::ScrollBarSet
            | Action::ScrollBarCompress
            | Action::ScrollBarEditorSide => CursorIcon::NsResize,
            Action::SearchBox
            | Action::ArchiveSearchBox
            | Action::CompressSearchBox
            | Action::RenameTitle(_)
            | Action::SaveCutInput
            | Action::SubfolderInput => CursorIcon::Text,
            _ => CursorIcon::Pointer,
        };
        self.hit_ex(rect, action, cursor, None)
    }

    fn hit_ex(&mut self, rect: R, action: Action, cursor: CursorIcon, tip: Option<&'static str>) -> bool {
        let rect = match self.hit_clip {
            Some(cl) => {
                let y = rect.y.max(cl.y);
                r(rect.x, y, rect.w, (rect.bottom().min(cl.bottom()) - y).max(0.0))
            }
            None => rect,
        };
        let hov = rect.has(self.mouse.0, self.mouse.1);
        self.hits.push(Hit { rect, action, cursor, tip, side: false });
        hov
    }

    /// With the text to the right, for controls in a column.
    fn hit_side(&mut self, rect: R, action: Action, tip: &'static str) -> bool {
        let hov = self.hit_ex(rect, action, CursorIcon::Pointer, Some(tip));
        if let Some(h) = self.hits.last_mut() {
            h.side = true;
        }
        hov
    }

    fn is_pressed(&self, b: R) -> bool {
        self.pressed.as_ref().is_some_and(|(pr, _)| (pr.x - b.x).abs() < 1.0 && (pr.y - b.y).abs() < 1.0 && (pr.w - b.w).abs() < 1.0)
    }

    fn btn(&mut self, c: &mut Canvas, b: R, label: &str, icon: Option<&str>, active: bool, primary: bool, act: Action) {
        self.btn_tip(c, b, label, icon, active, primary, act, None);
    }

    fn btn_tip(&mut self, c: &mut Canvas, b: R, label: &str, icon: Option<&str>, active: bool, primary: bool, act: Action, tip: Option<&'static str>) {
        let hov = self.hit_ex(b, act, CursorIcon::Pointer, tip);
        let down = self.is_pressed(b) && hov;
        let key = (b.x as i32, b.y as i32, label);
        let h = self.mo.on(("btn", key), hov, 11.0);
        let p = self.mo.on(("btnp", key), down, 8.0);
        // Subtle tactile press depth (keeps hit rect stationary to avoid edge jitter)
        let db = r(b.x, b.y + 1.4 * p, b.w, b.h);
        if primary {
            let bg = mix(mix(WHITE, C(0xf3f3f3, 1.0), h), C(0xc8c8c8, 1.0), p);
            if h > 0.04 && p < 0.5 {
                c.ring(db.grow(1.0), 9.0, wa(0.24 * h * (1.0 - p)), 1.5);
            }
            c.fill(db, 8.0, bg);
            self.label_in(c, db, label, icon, 12.5, true, INK);
        } else {
            let base = if active {
                mix(C(0x282828, 1.0), C(0x353535, 1.0), h)
            } else {
                mix(C(0x161616, 1.0), C(0x262626, 1.0), h)
            };
            let bg = mix(base, C(0x303030, 1.0), p);
            c.fill(db, 8.0, bg);
            // Crisp top highlight sheen on hover
            if h > 0.05 && p < 0.5 {
                c.fill(r(db.x + 6.0, db.y + 0.5, (db.w - 12.0).max(0.0), 1.0), 0.0, wa(0.18 * h * (1.0 - p)));
            }
            let border = if active {
                wa(0.32 + 0.14 * h + 0.12 * p)
            } else {
                wa(0.11 + 0.24 * h + 0.16 * p)
            };
            c.ring(db.grow(-0.5), 7.5, border, 1.0);
            let tc = if active { WHITE } else { mix(TEXT, WHITE, h.max(p)) };
            self.label_in(c, db, label, icon, 12.5, active, tc);
        }
    }

    fn slider(&mut self, c: &mut Canvas, bar: R, frac: f32, act: Action, tip: Option<&'static str>) {
        let hit_r = r(bar.x - 6.0, bar.y - 6.0, bar.w + 12.0, bar.h + 12.0);
        let dragging_this = self.dragging.as_ref() == Some(&act);
        let hov = self.hit_ex(hit_r, act, CursorIcon::EwResize, tip) || dragging_this;
        let h = self.mo.on(("sld", bar.x as i32, bar.y as i32), hov, 12.0);
        let d = self.mo.on(("sldd", bar.x as i32, bar.y as i32), dragging_this, 10.0);
        let cy = bar.y + bar.h * 0.5;
        let f = frac.clamp(0.0, 1.0);
        let th = 4.5 + 1.0 * h;
        c.fill(r(bar.x, cy - th * 0.5, bar.w, th), th * 0.5, mix(C(0x2a2a2a, 1.0), C(0x3a3a3a, 1.0), h));
        c.fill(r(bar.x, cy - th * 0.5, bar.w * f, th), th * 0.5, WHITE);
        let tx = bar.x + bar.w * f;
        if h > 0.04 {
            c.circle(tx, cy, 10.5 + 2.5 * h + 1.5 * d, wa((0.16 + 0.08 * d) * h));
        }
        c.circle(tx, cy, 6.0 + 1.5 * h + 0.6 * d, WHITE);
    }

    fn toggle(&mut self, c: &mut Canvas, b: R, on: bool, act: Action) {
        self.toggle_tip(c, b, on, act, None);
    }

    fn toggle_tip(&mut self, c: &mut Canvas, b: R, on: bool, act: Action, tip: Option<&'static str>) {
        // Key by Action discriminant (not screen coordinates) and initialize `first = target` so
        // toggles NEVER flicker to Off while scrolling or when navigating between pages.
        let key = std::mem::discriminant(&act);
        let hit_b = b.grow(3.0);
        let hov = self.hit_ex(hit_b, act, CursorIcon::Pointer, tip);
        let down = self.is_pressed(hit_b) && hov;
        let h = self.mo.to(("togh", key), if hov { 1.0 } else { 0.0 }, if hov { 1.0 } else { 0.0 }, 12.0);
        let p = self.mo.to(("togp", key), 0.0, if down { 1.0 } else { 0.0 }, 9.0);
        let target = if on { 1.0 } else { 0.0 };
        let k = self.mo.to(("tog", key), target, target, 20.0);
        c.fill(b, b.h * 0.5, mix(mix(C(0x222222, 1.0), C(0x303030, 1.0), h), WHITE, k));
        c.ring(b.grow(-0.5), b.h * 0.5, wa(0.16 + 0.22 * h + 0.12 * p), 1.0);
        let rad = b.h * 0.5 - 3.0 + 0.5 * h - 0.5 * p;
        let cx = b.x + 3.0 + (b.h * 0.5 - 3.0) + k * (b.w - b.h);
        if h > 0.05 {
            c.circle(cx, b.y + b.h * 0.5, rad + 3.0 * h, wa(0.14 * h));
        }
        c.circle(cx, b.y + b.h * 0.5, rad, mix(SUB, INK, k));
    }

    fn draw(&mut self, c: &mut Canvas) {
        // Smooth frame-rate-independent inertial scroll easing
        let sdt = self.scroll_tick.elapsed().as_secs_f32().min(0.05);
        self.scroll_tick = Instant::now();
        let sk = 1.0 - (-20.0 * sdt).exp();
        let mut scrolling = false;
        if (self.lib_scroll_target - self.lib_scroll).abs() > 0.25 {
            self.lib_scroll += (self.lib_scroll_target - self.lib_scroll) * sk;
            scrolling = true;
        } else {
            self.lib_scroll = self.lib_scroll_target;
        }
        if (self.archive_scroll_target - self.archive_scroll).abs() > 0.25 {
            self.archive_scroll += (self.archive_scroll_target - self.archive_scroll) * sk;
            scrolling = true;
        } else {
            self.archive_scroll = self.archive_scroll_target;
        }
        if (self.set_scroll_target - self.set_scroll).abs() > 0.25 {
            self.set_scroll += (self.set_scroll_target - self.set_scroll) * sk;
            scrolling = true;
        } else {
            self.set_scroll = self.set_scroll_target;
        }
        if (self.compress_scroll_target - self.compress_scroll).abs() > 0.25 {
            self.compress_scroll += (self.compress_scroll_target - self.compress_scroll) * sk;
            scrolling = true;
        } else {
            self.compress_scroll = self.compress_scroll_target;
        }
        if (self.editor_sidebar_target - self.editor_sidebar_scroll).abs() > 0.25 {
            self.editor_sidebar_scroll += (self.editor_sidebar_target - self.editor_sidebar_scroll) * sk;
            scrolling = true;
        } else {
            self.editor_sidebar_scroll = self.editor_sidebar_target;
        }

        self.mo.frame();
        if scrolling {
            self.mo.busy = true;
        }
        self.hits.clear();
        self.video_rect = None;
        self.topbar_drew_rename = false;
        c.clear(FRAME);

        // An open list or dialog covers what is below it: nothing there reacts to the mouse.
        let mouse = self.mouse;
        if self.confirm_delete.is_some()
            || self.save_cut_prompt.is_some()
            || self.subfolder_prompt.is_some()
            || self.menu.as_ref().is_some_and(|m| m.bounds.has(mouse.0, mouse.1))
        {
            self.mouse = (-1.0, -1.0);
        }
        if let Some(m) = self.menu.as_mut() {
            m.anchor = None;
        }

        if !self.fullscreen {
            if self.settings.sidebar {
                self.draw_rail(c);
            }
            self.draw_topbar(c);
        }

        let main = self.main_area();
        c.fill(main, if self.fullscreen { 0.0 } else { 12.0 }, PANEL);
        if !self.fullscreen {
            c.edge(main, 12.0, wa(0.10), wa(0.04));
        }

        // Smooth lightweight page fade on non-video pages (keeps GPU video punch_hole pixel-exact)
        let page_fade = if matches!(self.page, Page::Viewer | Page::Editor) {
            1.0
        } else {
            self.mo.to(("page_in", self.page), 0.0, 1.0, 16.0)
        };
        c.set_alpha(0.35 + 0.65 * page_fade);
        match self.page {
            Page::Library => self.draw_library(c, main),
            Page::Viewer => self.draw_viewer(c, main),
            Page::Editor => self.draw_editor(c, main),
            Page::Compress => self.draw_compress(c, main),
            Page::Archive => self.draw_archive(c, main),
            Page::Settings => self.draw_settings(c, main),
            Page::Values => self.draw_values(c, main),
        }
        c.set_alpha(1.0);

        self.mouse = mouse;
        // If renaming the active clip in Viewer/Editor while top-bar tabs or fullscreen hid the inline title box,
        // show a sleek floating rename pill at the top center so Ctrl+R works in every layout.
        if matches!(self.page, Page::Viewer | Page::Editor) && !self.topbar_drew_rename {
            if let Some(active_path) = self.player.as_ref().map(|p| p.path.clone()) {
                if self.renaming.as_ref().is_some_and(|ren| ren.path == active_path) {
                    let pw = 420.0f32.min(main.w - 32.0);
                    let ph = 42.0;
                    let pop = r(main.x + (main.w - pw) * 0.5, main.y + 14.0, pw, ph);
                    c.shadow(pop, 10.0, 14.0, 0.72);
                    c.fill(pop, 10.0, C(0x161616, 0.98));
                    c.ring(pop.grow(-0.5), 9.5, wa(0.24), 1.0);
                    let _ = self.hit_ex(pop, Action::Nop, CursorIcon::Default, None);
                    c.text("Rename", r(pop.x + 12.0, pop.y, 58.0, ph), 12.0, true, Al::L, SUB);
                    let box_r = r(pop.x + 70.0, pop.y + 8.0, (pop.w - 82.0).max(80.0), 26.0);
                    let _ = self.hit_ex(box_r, Action::RenameTitle(active_path), CursorIcon::Text, None);
                    self.draw_inline_rename_box(c, box_r, None);
                }
            }
        }
        self.draw_menu(c);

        // Export progress bar overlay (with percentage, speed/ETA, and animated bar)
        if let Some(ref exp) = self.exporting {
            let bw = 310.0;
            let bh = 56.0;
            let bx = r(self.w - bw - 22.0, self.h - bh - 18.0, bw, bh);
            c.shadow(bx, 10.0, 12.0, 0.55);
            c.fill(bx, 10.0, C(0x1a1a1a, 0.98));
            c.ring(bx.grow(-0.5), 9.5, wa(0.20), 1.0);
            c.text(&exp.label, r(bx.x + 12.0, bx.y + 8.0, bx.w - 130.0, 18.0), 12.0, true, Al::L, WHITE);
            c.text(&exp.detail, r(bx.right() - 122.0, bx.y + 8.0, 110.0, 18.0), 11.5, true, Al::R, SUB);
            let bar = r(bx.x + 12.0, bx.y + 34.0, bx.w - 24.0, 8.0);
            c.fill(bar, 4.0, WELL);
            if let Some(frac) = exp.frac {
                let fw = (bar.w * frac.clamp(0.0, 1.0)).max(if frac > 0.005 { 8.0 } else { 0.0 });
                if fw > 0.0 {
                    c.fill(r(bar.x, bar.y, fw, bar.h), 4.0, WHITE);
                }
            } else {
                let phase = (exp.started.elapsed().as_secs_f32() * 0.9) % 1.0;
                let seg_w = bar.w * 0.35;
                let sx = bar.x + (bar.w - seg_w) * phase;
                c.fill(r(sx, bar.y, seg_w, bar.h), 4.0, WHITE);
                self.mo.busy = true;
            }
        }

        // Banner toast inside window (smooth slide-in + fade-out)
        if let Some((ref msg, t, bad)) = self.banner.clone() {
            let el = t.elapsed().as_secs_f32();
            if el < 3.8 {
                let enter = self.mo.to(("banner_in", msg.as_str()), 0.0, 1.0, 16.0);
                let leave = if el > 3.45 { ((3.8 - el) / 0.35).clamp(0.0, 1.0) } else { 1.0 };
                let alpha = (enter * leave).clamp(0.0, 1.0);
                if el > 3.4 {
                    self.mo.busy = true;
                }
                let slide = (1.0 - enter) * 12.0 + (1.0 - leave) * 8.0;
                let tw = (c.measure(msg, 12.5, false) + 32.0).clamp(160.0, 460.0);
                let bx = r(main.x + (main.w - tw) * 0.5, self.h - 60.0 + slide, tw, 34.0);
                c.set_alpha(alpha);
                c.shadow(bx, 10.0, 12.0, 0.55);
                c.fill(bx, 10.0, if bad { C(0x321413, 0.98) } else { C(0x1b1b1b, 0.98) });
                c.ring(bx.grow(-0.5), 9.5, if bad { C(RED.0, 0.6) } else { wa(0.22) }, 1.0);
                c.text(msg, bx, 12.5, false, Al::C, if bad { RED } else { TEXT });
                c.set_alpha(1.0);
            } else {
                self.banner = None;
            }
        }

        // Delete confirmation dialog (smooth backdrop fade + gentle lift)
        if let Some(ref paths) = self.confirm_delete.clone() {
            let pop = self.mo.to("del_dlg", 0.0, 1.0, 15.0);
            let all = r(0.0, 0.0, self.w, self.h);
            c.fill(all, 0.0, C(0x000000, 0.55 * pop));
            let _ = self.hit_ex(all, Action::CancelDelete, CursorIcon::Default, None);
            let dlg = r((self.w - 360.0) * 0.5, (self.h - 156.0) * 0.5 + (1.0 - pop) * 10.0, 360.0, 156.0);
            c.set_alpha(0.25 + 0.75 * pop);
            c.shadow(dlg, 14.0, 20.0, 0.7);
            c.fill(dlg, 14.0, C(0x161616, 1.0));
            c.ring(dlg.grow(-0.5), 13.5, wa(0.20), 1.0);
            let title = if paths.len() == 1 {
                "Move clip to Trash?".into()
            } else {
                format!("Move {} clips to Trash?", paths.len())
            };
            let _ = self.hit_ex(dlg, Action::Nop, CursorIcon::Default, None);
            c.text(&title, r(dlg.x + 20.0, dlg.y + 20.0, dlg.w - 40.0, 24.0), 15.0, true, Al::L, TEXT);
            c.text("Undo anytime with Ctrl+Z.", r(dlg.x + 20.0, dlg.y + 48.0, dlg.w - 40.0, 20.0), 12.5, false, Al::L, SUB);
            let by = dlg.bottom() - 20.0 - CTL;
            self.btn(c, r(dlg.right() - 216.0, by, 94.0, CTL), "Cancel", None, false, false, Action::CancelDelete);
            self.btn(c, r(dlg.right() - 114.0, by, 94.0, CTL), "Delete", Some(icons::TRASH), false, true, Action::ConfirmDelete);
            c.set_alpha(1.0);
        }

        // Save & Name trimmed clip modal popup (triggered by Save & next or Ctrl+S in Editor)
        if let Some((clip_len, advance_next)) = self.save_cut_prompt.as_ref().map(|p| ((p.b - p.a).max(0.0), p.advance_next)) {
            let pop = self.mo.to("save_dlg", 0.0, 1.0, 15.0);
            let all = r(0.0, 0.0, self.w, self.h);
            c.fill(all, 0.0, C(0x000000, 0.58 * pop));
            let _ = self.hit_ex(all, Action::CancelSaveCut, CursorIcon::Default, None);
            let dw = 440.0f32.min(self.w - 32.0);
            let dh = 182.0;
            let dlg = r((self.w - dw) * 0.5, (self.h - dh) * 0.5 + (1.0 - pop) * 10.0, dw, dh);
            c.set_alpha(0.25 + 0.75 * pop);
            c.shadow(dlg, 14.0, 20.0, 0.72);
            c.fill(dlg, 14.0, C(0x161616, 1.0));
            c.ring(dlg.grow(-0.5), 13.5, wa(0.22), 1.0);
            let _ = self.hit_ex(dlg, Action::Nop, CursorIcon::Default, None);

            let dur_txt = format!("{:.1}s", clip_len);
            let dur_w = (c.measure(&dur_txt, 11.5, true) + 16.0).max(46.0);
            let dur_pill = r(dlg.right() - 20.0 - dur_w, dlg.y + 20.0, dur_w, 22.0);
            c.fill(dur_pill, 6.0, C(0x232d26, 1.0));
            c.text(&dur_txt, dur_pill, 11.5, true, Al::C, GREEN);

            c.text("Name trimmed clip", r(dlg.x + 20.0, dlg.y + 19.0, dlg.w - dur_w - 48.0, 24.0), 15.0, true, Al::L, TEXT);
            let sub = if advance_next {
                "Original moves to Trash · opens next clip"
            } else {
                "Original moves to Trash · focuses new clip"
            };
            c.text(sub, r(dlg.x + 20.0, dlg.y + 45.0, dlg.w - 40.0, 18.0), 12.0, false, Al::L, SUB);

            let input_r = r(dlg.x + 20.0, dlg.y + 76.0, dlg.w - 40.0, 34.0);
            let _ = self.hit_ex(input_r, Action::SaveCutInput, CursorIcon::Text, None);
            if let Some(ref mut prompt) = self.save_cut_prompt {
                Self::draw_rename_state_box(c, &mut prompt.input, input_r, None);
            }

            let by = dlg.bottom() - 20.0 - CTL;
            let go_lbl = if advance_next { "Save & next" } else { "Save cut" };
            let gw = self.btn_w(c, go_lbl, true);
            self.btn(c, r(dlg.right() - 20.0 - gw - 102.0, by, 94.0, CTL), "Cancel", None, false, false, Action::CancelSaveCut);
            self.btn(c, r(dlg.right() - 20.0 - gw, by, gw, CTL), go_lbl, Some(icons::SCISSORS), false, true, Action::ConfirmSaveCut);
            c.set_alpha(1.0);
        }

        // Change clip subfolder modal popup (type a new subfolder or pick a similar existing one)
        self.draw_subfolder_prompt(c);

        // Update active hover cursor + render floating tooltip for hovered controls
        let (mx, my) = self.mouse;
        if let Some(hit) = self.hits.iter().rev().find(|h| h.rect.has(mx, my)) {
            self.cursor = hit.cursor;
            if self.dragging.is_none()
                && self.confirm_delete.is_none()
                && self.save_cut_prompt.is_none()
                && self.subfolder_prompt.is_none()
            {
                if let Some(tip) = hit.tip {
                    let tf = self.mo.to(("tip_in", tip), 0.0, 1.0, 11.0);
                    let (text, keys) = tip.split_once('\t').unwrap_or((tip, ""));
                    let (size, th) = if hit.side { (13.0, 34.0) } else { (11.5, 26.0) };
                    let nw = c.measure(text, size, hit.side).ceil() + 1.0;
                    let kw = if keys.is_empty() { 0.0 } else { c.measure(keys, size - 1.0, false).ceil() + 11.0 };
                    let tw = (nw + kw + if hit.side { 24.0 } else { 18.0 }).min(self.w - 20.0);
                    let tr = if hit.side {
                        r(hit.rect.right() + 6.0 - 4.0 * (1.0 - tf), hit.rect.y + (hit.rect.h - th) * 0.5, tw, th)
                    } else {
                        let tx = (hit.rect.x + (hit.rect.w - tw) * 0.5).clamp(10.0, (self.w - tw - 10.0).max(10.0));
                        let below = hit.rect.bottom() + th + 10.0 < self.h;
                        let ty = if below { hit.rect.bottom() + 6.0 - 3.0 * (1.0 - tf) } else { (hit.rect.y - th - 6.0 + 3.0 * (1.0 - tf)).max(6.0) };
                        r(tx, ty, tw, th)
                    };
                    c.set_alpha(tf);
                    c.shadow(tr, 8.0, 10.0, 0.6);
                    c.fill(tr, 7.0, C(0x222222, 1.0));
                    c.ring(tr.grow(-0.5), 6.5, wa(0.22), 1.0);
                    let x = tr.x + (tr.w - nw - kw) * 0.5;
                    c.text(text, r(x, tr.y, nw, th), size, hit.side, Al::L, TEXT);
                    c.text(keys, r(x + nw + 10.0, tr.y, kw, th), size - 1.0, false, Al::L, SUB);
                    c.set_alpha(1.0);
                }
            }
        } else {
            self.cursor = CursorIcon::Default;
        }
    }

    /// The slim bar at the right edge. `view` is the height that shows, `max` how far it goes.
    fn scrollbar(&mut self, c: &mut Canvas, track: R, view: f32, at: f32, max: f32, act: Action) {
        if max <= 1.0 {
            return;
        }
        let th = (track.h * (view / (view + max)).clamp(0.12, 1.0)).max(32.0).min(track.h);
        let ty = track.y + at / max * (track.h - th);
        let hov = self.hit_ex(r(track.x - 6.0, track.y, 16.0, track.h), act.clone(), CursorIcon::NsResize, None) || self.dragging == Some(act);
        let w = if hov { 6.0 } else { 4.0 };
        c.fill(r(track.right() - w, ty, w, th), w * 0.5, wa(if hov { 0.45 } else { 0.20 }));
    }

    fn draw_library(&mut self, c: &mut Canvas, area: R) {
        let pad = 18.0;
        let top_y = area.y + pad;

        // Search box (responsive width so filter controls never crowd narrow windows)
        let sb_w = (area.w - 640.0).clamp(148.0, 240.0);
        let sb = r(area.x + pad, top_y, sb_w, 32.0);
        let shov = self.hit(sb, Action::SearchBox);
        let sh = self.mo.on("search_hov", shov, 12.0);
        c.sunk(sb, 8.0);
        if self.search_focus {
            c.ring(sb.grow(-0.5), 7.5, wa(0.45), 1.0);
        } else if sh > 0.04 {
            c.ring(sb.grow(-0.5), 7.5, wa(0.18 * sh), 1.0);
        }
        c.icon(icons::SEARCH, r(sb.x + 8.0, sb.y, 18.0, sb.h), 15.0, mix(SUB, WHITE, if self.search_focus { 1.0 } else { sh * 0.6 }));
        let stxt = if self.search.is_empty() { "Search clips..." } else { &self.search };
        c.text(stxt, r(sb.x + 30.0, sb.y, sb.w - 38.0, sb.h), 12.5, false, Al::L, if self.search.is_empty() { DIM } else { TEXT });

        // All / Raw / Cut segmented filter + Favorites toggle + Sort dropdown
        let mut lx = sb.right() + 8.0;
        let kind_items = vec![
            ("All".into(), self.lib_kind_filter == CompressFilter::All, Action::SetLibKindFilter(CompressFilter::All)),
            ("Raw".into(), self.lib_kind_filter == CompressFilter::Raw, Action::SetLibKindFilter(CompressFilter::Raw)),
            ("Cut".into(), self.lib_kind_filter == CompressFilter::Cut, Action::SetLibKindFilter(CompressFilter::Cut)),
        ];
        let kw = self.segments_w(c, &kind_items);
        self.segments(c, r(lx, top_y, kw, CTL), kind_items);
        lx += kw + 8.0;

        let fav_compact = area.w < 1060.0;
        let fw = if fav_compact { CTL } else { self.btn_w(c, "Favorites", true) };
        self.btn_tip(
            c,
            r(lx, top_y, fw, CTL),
            if fav_compact { "" } else { "Favorites" },
            Some(icons::STAR),
            self.fav_only,
            false,
            Action::ToggleFavFilter,
            Some("Favorites only"),
        );
        lx += fw + 8.0;

        let sort_name = SORTS.get(self.settings.sort as usize).map_or("Newest", |s| s.1);
        let sort_w = 108.0;
        self.select(c, r(lx, top_y, sort_w, CTL), Menu::Sort, None, sort_name, Some("Sort clips"));
        let left_end = lx + sort_w;

        if !self.selected.is_empty() {
            let sel_paths: Vec<PathBuf> = self.selected.iter().cloned().collect();
            let sel_n = sel_paths.len();
            let del = format!("Delete ({sel_n})");
            let dw = self.btn_w(c, &del, true);
            let mut sx = area.right() - pad - dw;
            self.btn(c, r(sx, top_y, dw, CTL), &del, Some(icons::TRASH), false, true, Action::DeleteClips(sel_paths.clone()));
            let mv_lbl = "Subfolder";
            let mw = self.btn_w(c, mv_lbl, true);
            if sx - 8.0 - mw >= left_end + 8.0 {
                sx -= mw + 8.0;
                self.btn_tip(c, r(sx, top_y, mw, CTL), mv_lbl, Some(icons::FOLDER_SHARE), false, false, Action::PromptSubfolder(sel_paths), Some("Change subfolder for selected clips\tCtrl+M"));
            }
            let comp = format!("Compress ({sel_n})");
            let cw = self.btn_w(c, &comp, true);
            if sx - 8.0 - cw >= left_end + 8.0 {
                sx -= cw + 8.0;
                self.btn_tip(c, r(sx, top_y, cw, CTL), &comp, Some(icons::STACK_2), false, false, Action::CompressSelectedFromLibrary, Some("Send selected clips to Batch Compress"));
            }
            if sx - 8.0 - 58.0 >= left_end + 8.0 {
                sx -= 66.0;
                self.btn(c, r(sx, top_y, 58.0, CTL), "None", None, false, false, Action::SelectNone);
            }
            if sx - 8.0 - 50.0 >= left_end + 8.0 {
                sx -= 58.0;
                self.btn(c, r(sx, top_y, 50.0, CTL), "All", None, false, false, Action::SelectAll);
            }
        } else if self.undo.is_some() {
            let uw = self.btn_w(c, "Undo", true);
            self.btn_tip(c, r(area.right() - pad - uw, top_y, uw, CTL), "Undo", Some(icons::ARROW_BACK_UP), false, false, Action::UndoDelete, Some("Restore deleted clips\tCtrl+Z"));
        }

        // Game filter pills (cached on rescan) + right-aligned clip counter
        let vis = self.visible_indices();
        let count_lbl = if vis.len() == self.clips.len() {
            format!("{} {}", self.clips.len(), if self.clips.len() == 1 { "clip" } else { "clips" })
        } else {
            format!("{} / {} clips", vis.len(), self.clips.len())
        };
        let count_w = (c.measure(&count_lbl, 11.5, false) + 12.0).max(60.0);
        let gy = top_y + 42.0;
        let pills_right = area.right() - pad - count_w - 8.0;
        c.text(&count_lbl, r(area.right() - pad - count_w, gy, count_w, 26.0), 11.5, false, Al::R, SUB);

        let mut gx = area.x + pad;
        self.btn(c, r(gx, gy, 54.0, 26.0), "All", None, self.game_filter.is_none(), false, Action::GameFilter(None));
        gx += 62.0;
        let games_list: Vec<String> = self.games_seen.iter().take(8).cloned().collect();
        for g in &games_list {
            let gw = (c.measure(g, 12.0, false) + 22.0).clamp(58.0, 170.0);
            if gx + gw > pills_right { break; }
            let act = self.game_filter.as_deref() == Some(g.as_str());
            self.btn(c, r(gx, gy, gw, 26.0), g, None, act, false, Action::GameFilter(Some(g.clone())));
            gx += gw + 8.0;
        }

        // Clip grid (O(visible) virtualized row range, zero per-frame Clip cloning)
        let grid_top = gy + 38.0;
        let grid = r(area.x + pad, grid_top, area.w - 2.0 * pad, area.bottom() - grid_top - pad);
        if vis.is_empty() {
            let empty_msg = if !self.search.is_empty() || self.fav_only || self.game_filter.is_some() || self.lib_kind_filter != CompressFilter::All {
                "No matching clips".to_string()
            } else {
                format!("No clips yet — press {} to save one", self.settings.hotkey_name())
            };
            c.text(&empty_msg, grid, 14.0, false, Al::C, SUB);
            return;
        }

        c.set_clip(Some(grid));
        self.hit_clip = Some(grid);
        let cols = ((grid.w / 280.0).floor() as usize).max(2);
        let gap = 14.0;
        let cw = (grid.w - gap * (cols as f32 - 1.0)) / cols as f32;
        let th = cw * 9.0 / 16.0;
        let ch = th + 54.0;
        let row_h = ch + gap;
        let rows = (vis.len() + cols - 1) / cols;
        let max_scroll = (rows as f32 * row_h - grid.h).max(0.0);
        self.lib_max_scroll = max_scroll;
        self.lib_scroll_target = self.lib_scroll_target.clamp(0.0, max_scroll);
        self.lib_scroll = self.lib_scroll.clamp(0.0, max_scroll);

        let first_row = ((self.lib_scroll - 40.0).max(0.0) / row_h).floor() as usize;
        let last_row = (((self.lib_scroll + grid.h + 40.0) / row_h).ceil() as usize).min(rows);
        let first_idx = (first_row * cols).min(vis.len());
        let last_idx = (last_row * cols).min(vis.len());

        let mut want_thumbs: Vec<PathBuf> = Vec::new();
        for idx in first_idx..last_idx {
            let clip_i = vis[idx];
            let clip_path = self.clips[clip_i].path.clone();
            let clip_len = self.clips[clip_i].len;
            let clip_bytes = self.clips[clip_i].bytes;
            let clip_game = self.clips[clip_i].game.clone();
            let clip_name = self.clips[clip_i].name();
            let clip_kind = self.clips[clip_i].kind;
            let is_queued = self.compress_selected.contains(&clip_path);

            let col = idx % cols;
            let row = idx / cols;
            let cx = grid.x + col as f32 * (cw + gap);
            let cy = grid.y + row as f32 * row_h - self.lib_scroll;
            if !self.thumbs.contains_key(&clip_path) && !self.thumb_req.contains(&clip_path) {
                want_thumbs.push(clip_path.clone());
            }

            let card = r(cx, cy, cw, ch);
            let is_sel = self.selected.contains(&clip_path);
            let is_renaming = self.renaming.as_ref().is_some_and(|ren| ren.path == clip_path);
            let game_lbl = clip_game.as_deref().unwrap_or(games::DESKTOP);
            let game_w = (c.measure(game_lbl, 11.5, false) + 6.0).min((cw - 76.0).max(40.0));
            let card_top = r(card.x, card.y, card.w, th + 5.0);
            let title_hit = r(card.x + 6.0, card.y + th + 5.0, cw - 12.0, 22.0);
            let bot_y = card.y + th + 27.0;
            let bot_h = (ch - (th + 27.0)).max(0.0);
            let game_hit = r(card.x + 8.0, bot_y, game_w + 4.0, bot_h);
            let card_bot_right = r(game_hit.right(), bot_y, (card.right() - game_hit.right()).max(0.0), bot_h);
            let _ = self.hit(card_top, Action::ViewClip(clip_path.clone()));
            let _ = self.hit(card_bot_right, Action::ViewClip(clip_path.clone()));
            let ghov = self.hit_ex(game_hit, Action::PromptSubfolder(vec![clip_path.clone()]), CursorIcon::Pointer, Some("Change subfolder"));
            let thov = self.hit_ex(title_hit, Action::RenameTitle(clip_path.clone()), CursorIcon::Text, None);
            let hov = self.hit_clip.map_or(true, |cl| cl.has(self.mouse.0, self.mouse.1)) && card.has(self.mouse.0, self.mouse.1);
            let down = hov && self.pressed.as_ref().is_some_and(|(_, act)| matches!(act, Action::ViewClip(p) if p == &clip_path));
            let h = self.mo.on(("card", &clip_path), hov || is_renaming, 16.0);
            let p = self.mo.on(("cardp", &clip_path), down, 9.0);

            // Subtle arrival glow for newly auto-detected clips (fades gently over 3 seconds)
            let new_glow = self.new_clips.get(&clip_path).map_or(0.0, |t| {
                let age = t.elapsed().as_secs_f32();
                if age < 3.0 {
                    if !self.mo.still { self.mo.busy = true; }
                    (1.0 - age / 3.0).powi(2)
                } else {
                    0.0
                }
            });

            // Subtle visual lift on hover, slight press settle on click (hit rect stays stationary)
            let lift = -2.0 * h + 1.5 * p;
            let dcard = r(card.x, card.y + lift, card.w, card.h);
            let card_bg = mix(mix(C(0x161616, 1.0), C(0x202020, 1.0), h), C(0x272727, 1.0), p);
            c.fill(dcard, 10.0, card_bg);
            let border = if is_sel {
                WHITE
            } else if new_glow > 0.02 {
                mix(wa(0.08 + 0.18 * h), C(GREEN.0, 0.72), new_glow)
            } else {
                wa(0.08 + 0.20 * h + 0.14 * p)
            };
            c.ring(dcard.grow(-0.5), 9.5, border, if is_sel || new_glow > 0.2 { 1.5 } else { 1.0 });

            let tr = r(dcard.x + 4.0, dcard.y + 4.0, cw - 8.0, th - 4.0);
            if let Some(img) = self.thumbs.get(&clip_path) {
                let th_a = self.mo.to(("thin", img.id), 0.0, 1.0, 18.0);
                if th_a < 0.99 {
                    c.fill(tr, 7.0, WELL);
                    c.set_alpha(th_a);
                    c.image(img, tr, 7.0);
                    c.set_alpha(1.0);
                } else {
                    c.image(img, tr, 7.0);
                }
            } else {
                c.fill(tr, 7.0, WELL);
                c.icon(icons::MOVIE, tr, 26.0, DIM);
            }

            // Bottom-left badges on thumbnail: NEW / Cut / Queued for Compress
            let mut bl_x = tr.x + 6.0;
            if new_glow > 0.08 {
                let nb = r(bl_x, tr.bottom() - 22.0, 38.0, 18.0);
                c.fill(nb, 5.0, C(GREEN.0, 0.90 * new_glow));
                c.text("NEW", nb, 10.0, true, Al::C, C(INK.0, new_glow));
                bl_x += 42.0;
            } else if clip_kind == media::ClipKind::Cut {
                let cb = r(bl_x, tr.bottom() - 22.0, 34.0, 18.0);
                c.fill(cb, 5.0, C(0x16241b, 0.88));
                c.ring(cb.grow(-0.5), 4.5, C(GREEN.0, 0.40), 1.0);
                c.text("Cut", cb, 10.0, true, Al::C, GREEN);
                bl_x += 38.0;
            }
            if is_queued {
                let qb = r(bl_x, tr.bottom() - 22.0, 52.0, 18.0);
                c.fill(qb, 5.0, C(0x192c20, 0.90));
                c.ring(qb.grow(-0.5), 4.5, C(GREEN.0, 0.50), 1.0);
                c.text("Queued", qb, 10.0, true, Al::C, GREEN);
            }

            // Duration pill in bottom-right of thumbnail
            if let Some(len) = clip_len {
                let dtxt = clock(len);
                let dw = c.measure(&dtxt, 11.0, true) + 12.0;
                let dr = r(tr.right() - dw - 6.0, tr.bottom() - 22.0, dw, 18.0);
                c.fill(dr, 5.0, C(0x000000, 0.72));
                c.text(&dtxt, dr, 11.0, true, Al::C, WHITE);
            }

            // Quick hover buttons on card with individual hover/press feedback & tooltips
            let is_fav = self.favorites.contains(&clip_path);
            if h > 0.04 || is_fav {
                let fb = r(tr.right() - 28.0, tr.y + 6.0, 22.0, 22.0);
                let fhov = self.hit_ex(fb, Action::ToggleFav(clip_path.clone()), CursorIcon::Pointer, Some("Favorite"));
                let fdown = self.is_pressed(fb) && fhov;
                let fa = if is_fav { 1.0 } else { h };
                c.fill(fb, 6.0, C(if fdown { 0x303030 } else if fhov { 0x222222 } else { 0x000000 }, (if fhov { 0.88 } else { 0.66 }) * fa));
                if fhov {
                    c.ring(fb.grow(-0.5), 5.5, wa(0.35 * fa), 1.0);
                }
                if is_fav {
                    c.icon_filled(icons::STAR, fb, 13.0, C(WHITE.0, fa));
                } else {
                    c.icon(icons::STAR, fb, 13.0, C(if fhov { WHITE.0 } else { SUB.0 }, fa));
                }
            }
            if h > 0.04 {
                let actions: [(f32, &str, C, Action, &'static str); 6] = [
                    (tr.x + 6.0, icons::SCISSORS, WHITE, Action::EditClip(clip_path.clone()), "Edit"),
                    (
                        tr.x + 34.0,
                        icons::STACK_2,
                        if is_queued { GREEN } else { WHITE },
                        Action::QueueCompressToggle(clip_path.clone()),
                        if is_queued { "Remove from Compress queue" } else { "Queue for Batch Compress" },
                    ),
                    (tr.x + 62.0, icons::BRAND_DISCORD, WHITE, Action::ShareDiscord(clip_path.clone()), "Copy for Discord"),
                    (tr.x + 90.0, icons::TRASH, RED, Action::DeleteClips(vec![clip_path.clone()]), "Delete"),
                    (tr.x + 118.0, icons::PENCIL, SUB, Action::RenameClip(clip_path.clone()), "Rename"),
                    (tr.x + 146.0, icons::FOLDER_SHARE, SUB, Action::PromptSubfolder(vec![clip_path.clone()]), "Change subfolder"),
                ];
                for (ax, ic, col, act, tip) in actions {
                    let ab = r(ax, tr.y + 6.0, 24.0, 22.0);
                    let ahov = self.hit_ex(ab, act, CursorIcon::Pointer, Some(tip));
                    let adown = self.is_pressed(ab) && ahov;
                    let dab = if adown { r(ab.x, ab.y + 1.0, ab.w, ab.h) } else { ab };
                    c.fill(dab, 6.0, C(if adown { 0x333333 } else if ahov { 0x242424 } else { 0x000000 }, (if ahov { 0.90 } else { 0.68 }) * h));
                    if ahov {
                        c.ring(dab.grow(-0.5), 5.5, wa(0.34 * h), 1.0);
                    }
                    let ic_col = if ahov && col == SUB { WHITE } else { col };
                    c.icon(ic, dab, 13.0, C(ic_col.0, h));
                }
            }

            let title_r = r(dcard.x + 6.0, dcard.y + th + 5.0, cw - 12.0, 22.0);
            let title_text_r = r(title_r.x + 4.0, title_r.y + 1.0, title_r.w - 8.0, 20.0);
            if is_renaming {
                let ren_draw = self.renaming.as_mut().map(|ren| {
                    ren.text_rect = title_text_r;
                    (ren.text.clone(), ren.selection(), ren.cursor, ren.scroll_x)
                });
                if let Some((rtxt, (s0, s1), cur, scroll_x)) = ren_draw {
                    c.fill(title_r, 5.0, WELL);
                    c.ring(title_r.grow(-0.5), 4.5, wa(0.55), 1.0);
                    let inner_clip = r(title_r.x + 2.0, title_r.y + 1.0, title_r.w - 4.0, title_r.h - 2.0).intersect(grid);
                    if inner_clip.w > 1.0 && inner_clip.h > 1.0 {
                        c.set_clip(Some(inner_clip));
                        if s0 != s1 {
                            let x0 = title_text_r.x - scroll_x + c.text_x(&rtxt, s0, RENAME_FONT_SIZE, true);
                            let x1 = title_text_r.x - scroll_x + c.text_x(&rtxt, s1, RENAME_FONT_SIZE, true);
                            c.fill(r(x0 - 1.0, title_r.y + 3.0, (x1 - x0 + 2.0).max(2.0), title_r.h - 6.0), 3.0, C(0x3d6fb5, 0.80));
                        }
                        let total_w = c.text_x(&rtxt, rtxt.len(), RENAME_FONT_SIZE, true);
                        c.text(&rtxt, r(title_text_r.x - scroll_x, title_text_r.y, total_w + 16.0, title_text_r.h), RENAME_FONT_SIZE, true, Al::L, WHITE);
                        if s0 == s1 {
                            let cx_caret = title_text_r.x - scroll_x + c.text_x(&rtxt, cur, RENAME_FONT_SIZE, true);
                            c.fill(r(cx_caret, title_r.y + 3.5, 1.5, title_r.h - 7.0), 0.5, WHITE);
                        }
                        c.set_clip(Some(grid));
                    }
                }
            } else {
                let th_anim = self.mo.on(("titleh", &clip_path), thov, 14.0);
                if th_anim > 0.02 {
                    c.fill(title_r, 5.0, wa(0.06 * th_anim));
                }
                c.text(&clip_name, title_text_r, RENAME_FONT_SIZE, true, Al::L, mix(TEXT, WHITE, h.max(th_anim)));
            }
            let sub_y = dcard.y + th + 27.0;
            let g_anim = self.mo.on(("gameh", &clip_path), ghov, 14.0);
            if g_anim > 0.02 {
                c.fill(r(dcard.x + 7.0, sub_y, game_w + 2.0, 18.0), 4.0, wa(0.08 * g_anim));
            }
            c.text(game_lbl, r(dcard.x + 10.0, sub_y, game_w, 18.0), 11.5, false, Al::L, mix(SUB, WHITE, g_anim));
            let rest = format!(" · {}", size_name(clip_bytes));
            let rest_x = dcard.x + 10.0 + game_w - 2.0;
            let rest_w = (dcard.right() - 10.0 - rest_x).max(0.0);
            if rest_w > 12.0 {
                c.text(&rest, r(rest_x, sub_y, rest_w, 18.0), 11.5, false, Al::L, SUB);
            }
        }
        for p in want_thumbs {
            self.request_thumb(&p);
        }
        self.hit_clip = None;
        c.set_clip(None);
        self.scrollbar(c, r(area.right() - 10.0, grid.y, 6.0, grid.h), grid.h, self.lib_scroll, max_scroll, Action::ScrollBarLib);
    }

    fn show_osd(&mut self, msg: impl Into<String>) {
        self.player_osd = Some((msg.into(), Instant::now()));
    }

    fn set_player_volume(&mut self, vol: f32, persist: bool) {
        let vol = vol.clamp(0.0, 1.0);
        let pct = (vol * 100.0).round() as u32;
        if let Some(ref mut pl) = self.player {
            pl.volume = vol;
            pl.muted = vol < 0.005;
            pl.sync_audio(None);
        }
        self.settings.volume = pct;
        if persist {
            self.save_settings();
        }
        self.show_osd(if pct == 0 { "Muted".into() } else { format!("Volume {pct}%") });
    }

    fn step_player_speed(&mut self, dir: i32) {
        const FINE_SPEEDS: [f64; 9] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];
        if let Some(ref mut pl) = self.player {
            let cur = pl.speed.max(0.25);
            let next = if dir > 0 {
                FINE_SPEEDS.iter().copied().find(|&s| s > cur + 0.02).unwrap_or(*FINE_SPEEDS.last().unwrap())
            } else {
                FINE_SPEEDS.iter().rev().copied().find(|&s| s < cur - 0.02).unwrap_or(FINE_SPEEDS[0])
            };
            pl.set_speed(next);
            self.show_osd(format!("Speed {}", editor_page::speed_label(next)));
        }
    }

    fn fullscreen_hud_visible(&self, playing: bool) -> bool {
        if !self.fullscreen {
            return true;
        }
        !playing
            || self.dragging.is_some()
            || self.mixer_open
            || self.editor_shortcuts_open
            || self.player_stats_open
            || self.last_mouse_move.elapsed() < Duration::from_millis(2200)
            || self.mouse.1 >= self.h - 110.0
    }

    /// Haruna-style floating hover thumbnail preview + exact timestamp above the seekbar/timeline.
    fn draw_hover_preview(&mut self, c: &mut Canvas, track: R, hx: f32, anchor_y: f32, ht: f64) {
        if let Some(ref mut pl) = self.player {
            pl.request_hover_preview(ht);
        }
        let thumb_opt = self.player.as_ref().and_then(|p| p.hover_thumb.as_ref().map(|(_, img)| img.clone()));
        let (ar, thumb_w) = if let Some(ref pl) = self.player {
            (pl.w.max(1) as f32 / pl.h.max(1) as f32, 196.0f32)
        } else {
            (16.0 / 9.0, 196.0f32)
        };
        let thumb_h = (thumb_w / ar.clamp(0.75, 2.6)).clamp(76.0, 136.0);
        let card_w = thumb_w + 8.0;
        let card_h = thumb_h + 26.0;
        let cx = (hx - card_w * 0.5).clamp(track.x, (track.right() - card_w).max(track.x));
        let cy = (anchor_y - card_h - 8.0).max(12.0);
        let card = r(cx, cy, card_w, card_h);

        c.shadow(card, 9.0, 10.0, 0.72);
        c.fill(card, 9.0, C(0x141414, 0.96));
        c.ring(card.grow(-0.5), 8.5, wa(0.22), 1.0);

        let img_r = r(card.x + 4.0, card.y + 4.0, thumb_w, thumb_h);
        if let Some(img) = thumb_opt {
            c.image(&img, img_r, 6.0);
        } else {
            c.fill(img_r, 6.0, C(0x090909, 1.0));
        }

        let lbl = clock_precise(ht);
        c.text(&lbl, r(card.x + 4.0, img_r.bottom() + 2.0, thumb_w, 18.0), 11.0, true, Al::C, TEXT);
    }

    /// Draws transient Haruna-style OSD pill + optional mpv-style technical Stats Overlay on the video well.
    fn draw_player_overlays(&mut self, c: &mut Canvas, vid: R) {
        // 1. Transient OSD Pill (top-right or top-center fade-out feedback)
        if let Some((ref msg, at)) = self.player_osd {
            let age = at.elapsed().as_secs_f32();
            if age < 1.25 {
                let alpha = if age > 0.9 { ((1.25 - age) / 0.35).clamp(0.0, 1.0) } else { 1.0 };
                let bw = (c.measure(msg, 12.5, true) + 28.0).min(vid.w - 32.0);
                let bx = vid.right() - bw - 14.0;
                let by = vid.y + 14.0;
                let pill = r(bx, by, bw, 30.0);
                c.set_alpha(alpha);
                c.shadow(pill, 8.0, 6.0, 0.55);
                c.fill(pill, 8.0, C(0x0d0d0d, 0.88));
                c.ring(pill.grow(-0.5), 7.5, wa(0.20), 1.0);
                c.text(msg, pill, 12.5, true, Al::C, WHITE);
                c.set_alpha(1.0);
                if age >= 0.85 {
                    self.mo.busy = true;
                }
            } else {
                self.player_osd = None;
            }
        }

        // 2. Live Technical Stats Overlay (`Tab` / `Shift+I` / clicking codec badge)
        if self.player_stats_open {
            if let Some(ref pl) = self.player {
                let st = pl.stats();
                let br_str = if st.bitrate > 0 {
                    format!("{:.1} Mbps", st.bitrate as f64 / 1_000_000.0)
                } else {
                    "—".into()
                };
                let rows: Vec<(&str, String)> = vec![
                    ("Video", format!("{} · {}×{} @ {:.2} fps", st.codec_name.to_uppercase(), st.w, st.h, st.fps)),
                    ("Decoder", format!("libmpv {} ({})", st.hw_name, if st.is_hw { "Zero-Copy GPU" } else { "Software" })),
                    ("Format", format!("{} · {} · {} · {}",
                        if st.pix_fmt_name.is_empty() { "nv12" } else { &st.pix_fmt_name },
                        st.color_space,
                        st.transfer,
                        if st.full_range { "Full" } else { "Limited" })),
                    ("Scaling", "libmpv GPU Spline36 / Mitchell + Dither".into()),
                    ("Output", format!("{:.1} fps present · {} dropped", self.present_fps, st.dropped_frames)),
                    ("Bitrate", br_str),
                    ("Audio", format!("{} {} {:.1} kHz · {} trk",
                        if st.ao_name.is_empty() { "pipewire" } else { &st.ao_name },
                        if st.audio_format.is_empty() { "floatp" } else { &st.audio_format },
                        st.audio_samplerate as f64 / 1000.0,
                        pl.track_count.max(st.audio_tracks as usize))),
                    ("A/V Sync", format!("{:+.1} ms · Speed {}", st.av_sync_ms, editor_page::speed_label(pl.speed))),
                ];
                let sw = 388.0f32.min(vid.w - 28.0);
                let row_h = 19.0;
                let sh = 40.0 + rows.len() as f32 * row_h;
                let box_r = r(vid.x + 14.0, vid.y + 14.0, sw, sh);
                c.shadow(box_r, 10.0, 8.0, 0.65);
                c.fill(box_r, 10.0, C(0x0c0c0c, 0.88));
                c.ring(box_r.grow(-0.5), 9.5, wa(0.18), 1.0);
                c.text("Playback Stats (Tab)", r(box_r.x + 12.0, box_r.y + 8.0, sw - 24.0, 18.0), 12.0, true, Al::L, WHITE);
                let mut y = box_r.y + 32.0;
                for (k, v) in rows {
                    c.text(k, r(box_r.x + 12.0, y, 74.0, row_h), 11.0, true, Al::L, SUB);
                    c.text(&v, r(box_r.x + 88.0, y, sw - 98.0, row_h), 11.0, false, Al::L, TEXT);
                    y += row_h;
                }
            }
        }
    }

    fn draw_viewer(&mut self, c: &mut Canvas, area: R) {
        let Some(pl) = self.player.as_ref() else {
            self.page = Page::Library;
            return;
        };
        let (path, vw, vh, vfps, hw, codec_name, dur, pos, playing, speed, loop_mode, muted, vol, parts_present, part_gains, part_names, part_codecs, track_count) = (
            pl.path.clone(), pl.w, pl.h, pl.fps, pl.hw_decoder.clone(), pl.codec_name.clone(),
            pl.duration.max(0.1), pl.pos, pl.playing, pl.speed, pl.loop_mode, pl.muted, pl.volume,
            pl.parts_present, pl.part_gains, pl.part_names.clone(), pl.part_codecs.clone(), pl.track_count,
        );
        let fs = self.fullscreen;
        let show_hud = self.fullscreen_hud_visible(playing);
        let pad = if fs { 0.0 } else { 16.0 };
        let vid_h = if fs { area.h } else { (area.h - 84.0 - pad).max(120.0) };
        let vid = r(area.x + pad, area.y + pad, area.w - 2.0 * pad, vid_h);
        let vrad = if fs { 0.0 } else { 8.0 };

        c.fill(vid, if fs { 0.0 } else { 10.0 }, C(0x050505, 1.0));
        let ar = vw.max(1) as f32 / vh.max(1) as f32;
        let (mut dw, mut dh) = (vid.w, vid.w / ar);
        if dh > vid.h { dh = vid.h; dw = dh * ar; }
        let dst = r(vid.x + (vid.w - dw) * 0.5, vid.y + (vid.h - dh) * 0.5, dw, dh);
        if self.gpu_video {
            c.punch_hole(dst, vrad);
            self.video_rect = Some((dst, vrad));
        } else if let Some(img) = self.player.as_mut().and_then(|p| p.refresh_rgba_fallback(1920)) {
            c.image(&img, dst, vrad);
        }
        let _ = self.hit(vid, Action::VideoSurfaceClick);

        self.draw_player_overlays(c, vid);

        if fs && !show_hud {
            return;
        }

        // In fullscreen when HUD is shown, display a compact top-left clip position & title pill
        if fs && !self.player_stats_open {
            if let Some((pos_txt, clip_name, is_cut)) = self.active_clip_header_info() {
                let label = if is_cut {
                    format!("{pos_txt}  ·  Cut  ·  {clip_name}")
                } else {
                    format!("{pos_txt}  ·  {clip_name}")
                };
                let pw = (c.measure(&label, 12.0, true) + 26.0).min(vid.w - 180.0);
                if pw > 80.0 {
                    let pill = r(vid.x + 16.0, vid.y + 14.0, pw, 28.0);
                    c.shadow(pill, 8.0, 6.0, 0.55);
                    c.fill(pill, 8.0, C(0x0d0d0d, 0.84));
                    c.ring(pill.grow(-0.5), 7.5, wa(0.16), 1.0);
                    c.text(&label, r(pill.x + 12.0, pill.y, pill.w - 24.0, pill.h), 12.0, true, Al::L, TEXT);
                }
            }
        }

        // In fullscreen, draw a sleek translucent floating glass dock over the bottom of the video!
        let (bar_y, cy, dock_x, dock_w) = if fs {
            let dock_h = 84.0;
            let dock = r(area.x + 20.0, area.bottom() - dock_h - 14.0, area.w - 40.0, dock_h);
            c.shadow(dock, 12.0, 10.0, 0.72);
            c.fill(dock, 12.0, C(0x101010, 0.90));
            c.ring(dock.grow(-0.5), 11.5, wa(0.18), 1.0);
            let _ = self.hit_ex(dock, Action::Nop, CursorIcon::Default, None);
            (dock.y + 12.0, dock.y + 36.0, dock.x + 14.0, dock.w - 28.0)
        } else {
            let by = vid.bottom() + 12.0;
            (by, by + 22.0, area.x + 16.0, area.w - 32.0)
        };

        // Seek bar (reactive on hover/scrub + Haruna floating thumbnail preview)
        let bar = r(dock_x, bar_y, dock_w, 14.0);
        self.track = bar;
        let s_hov = self.hit_ex(bar, Action::SeekBar, CursorIcon::EwResize, None) || self.dragging == Some(Action::SeekBar);
        let sh = self.mo.on("seek_hov", s_hov, 12.0);
        let bh = 4.0 + 2.5 * sh;
        let cy_bar = bar.y + 7.0;
        c.fill(r(bar.x, cy_bar - bh * 0.5, bar.w, bh), bh * 0.5, mix(C(0x2a2a2a, 1.0), C(0x3e3e3e, 1.0), sh));
        let frac = (pos / dur.max(0.01)) as f32;
        let sx = bar.x + bar.w * frac.clamp(0.0, 1.0);
        c.fill(r(bar.x, cy_bar - bh * 0.5, bar.w * frac.clamp(0.0, 1.0), bh), bh * 0.5, WHITE);
        if sh > 0.04 {
            c.circle(sx, cy_bar, 10.0 + 2.0 * sh, wa(0.18 * sh));
        }
        c.circle(sx, cy_bar, 5.5 + 2.0 * sh, WHITE);

        // Hover indicator & Haruna-style floating live thumbnail preview above seekbar
        if s_hov && self.dragging.is_none() && self.mouse.0 >= bar.x && self.mouse.0 <= bar.right() {
            let hx = self.mouse.0;
            let ht = (((hx - bar.x) / bar.w.max(1.0)).clamp(0.0, 1.0) as f64) * dur;
            c.line(hx, cy_bar - bh * 0.5 - 2.0, hx, cy_bar + bh * 0.5 + 2.0, wa(0.75), 1.5);
            self.draw_hover_preview(c, bar, hx, bar.y, ht);
        }

        // Right-side actions first so left-side metadata never collides at narrow window sizes!
        let compact = dock_w < 960.0;
        let mut rx = dock_x + dock_w;
        rx -= 36.0;
        self.btn_tip(c, r(rx, cy, 36.0, 34.0), "", Some(if fs { icons::MINIMIZE } else { icons::MAXIMIZE }), fs, false, Action::ToggleFullscreen, Some("Fullscreen\tF"));
        rx -= 88.0;
        self.btn_tip(c, r(rx, cy, 82.0, 34.0), "Edit", Some(icons::SCISSORS), false, true, Action::EditClip(path.clone()), Some("Trim & mix\tE"));
        // Speed pill (0.25x..4x with pitch-preserved audio!)
        let sp_lbl = if speed < 0.0 { format!("-{}", editor_page::speed_label(-speed)) } else { editor_page::speed_label(speed) };
        rx -= 48.0;
        self.btn_tip(c, r(rx, cy, 42.0, 34.0), &sp_lbl, None, (speed - 1.0).abs() > 0.01, false, Action::CycleSpeed, Some("Playback speed\t[ / ]"));
        // Loop / Play-once toggle
        rx -= 38.0;
        let (v_loop_icon, v_loop_active, v_loop_tip) = match loop_mode {
            media::LoopMode::LoopSelection => (icons::REPEAT, true, "Looping clip · click for play once\tB"),
            media::LoopMode::PlayOnce | media::LoopMode::FullVideo => (icons::REPEAT_ONCE, false, "Play once & pause · click to loop\tB"),
        };
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(v_loop_icon), v_loop_active, false, Action::ToggleLoopSelection, Some(v_loop_tip));
        // Audio tracks mixer
        if track_count >= 1 {
            let tlbl = if track_count >= 2 { format!("Tracks ({track_count})") } else { "Tracks".into() };
            let tw = if compact { 34.0 } else { self.btn_w(c, &tlbl, true) };
            let any_adj = parts_present.iter().enumerate().any(|(i, &p)| p && (part_gains[i] - 1.0).abs() > 0.02);
            rx -= tw + 6.0;
            self.btn_tip(c, r(rx, cy, tw, 34.0), if compact { "" } else { &tlbl }, Some(icons::ADJUSTMENTS_HORIZONTAL), self.mixer_open || any_adj, false, Action::ToggleMixer, Some("Audio tracks"));
        }
        // Native-resolution Screenshot (Haruna S key)
        rx -= 38.0;
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(icons::CAMERA), false, false, Action::Screenshot, Some("Save frame PNG\tS"));
        // Discord quick share + Batch Compress queue toggle
        let disc_w = if compact { 34.0 } else { 104.0 };
        rx -= disc_w + 6.0;
        self.btn_tip(c, r(rx, cy, disc_w, 34.0), if compact { "" } else { "Discord" }, Some(icons::BRAND_DISCORD), false, false, Action::ShareDiscord(path.clone()), Some("Compress & copy for Discord"));
        let is_queued = self.compress_selected.contains(&path);
        rx -= 38.0;
        self.btn_tip(
            c,
            r(rx, cy, 32.0, 34.0),
            "",
            Some(icons::STACK_2),
            is_queued,
            false,
            Action::QueueCompressToggle(path.clone()),
            Some(if is_queued { "Remove from Compress queue\tQ" } else { "Queue for Batch Compress\tQ" }),
        );
        // Copy / Subfolder / Reveal / Fav / Delete
        rx -= 38.0;
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(icons::COPY), false, false, Action::CopyClip(path.clone()), Some("Copy file"));
        rx -= 38.0;
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(icons::FOLDER_SHARE), false, false, Action::PromptSubfolder(vec![path.clone()]), Some("Change subfolder\tCtrl+M"));
        rx -= 38.0;
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(icons::FOLDER), false, false, Action::RevealClip(path.clone()), Some("Show in folder"));
        rx -= 38.0;
        let is_fav = self.favorites.contains(&path);
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(icons::STAR), is_fav, false, Action::ToggleFav(path.clone()), Some("Favorite"));
        rx -= 38.0;
        self.btn_tip(c, r(rx, cy, 32.0, 34.0), "", Some(icons::TRASH), false, false, Action::DeleteClips(vec![path]), Some("Delete\tDel"));
        let right_limit = rx - 10.0;

        // Left-side transport, Volume Slider, Timecode, and Clickable Codec/Stats Badge
        let mut x = dock_x;
        let back_page = if self.viewer_origin == Page::Archive { Page::Archive } else { Page::Library };
        self.btn_tip(c, r(x, cy, 34.0, 34.0), "", Some(icons::ARROW_LEFT), false, false, Action::Page(back_page), Some("Back\tEsc"));
        x += 40.0;
        self.btn_tip(c, r(x, cy, 38.0, 34.0), "", Some(if playing { icons::PLAYER_PAUSE_FILLED } else { icons::PLAYER_PLAY_FILLED }), false, true, Action::PlayPause, Some("Play / Pause\tSpace"));
        x += 44.0;
        self.btn_tip(c, r(x, cy, 32.0, 34.0), "", Some(icons::PLAYER_SKIP_BACK_FILLED), false, false, Action::PrevClip, Some("Previous\tUp"));
        x += 36.0;
        self.btn_tip(c, r(x, cy, 32.0, 34.0), "", Some(icons::PLAYER_SKIP_FORWARD_FILLED), false, false, Action::NextClip, Some("Next\tDown"));
        x += 38.0;
        self.btn_tip(c, r(x, cy, 32.0, 34.0), "", Some(if muted || vol < 0.01 { icons::VOLUME_OFF } else { icons::VOLUME }), muted, false, Action::ToggleMute, Some("Mute\tM"));
        x += 42.0;
        // Interactive Volume Slider (Haruna-style inline control; padded 6px hitbox needs clear spacing)
        if x + 76.0 <= right_limit {
            let vbar = r(x, cy + 10.0, 64.0, 14.0);
            self.slider(c, vbar, if muted { 0.0 } else { vol }, Action::VolumeSlider, Some("Volume (scroll wheel on video)"));
            x += 78.0;
        }
        let tc = format!("{} / {}", clock(pos), clock(dur));
        let tc_w = (c.measure(&tc, 12.5, false) + 8.0).min((right_limit - x).max(56.0));
        if x + 48.0 <= right_limit {
            c.text(&tc, r(x, cy, tc_w, 34.0), 12.5, false, Al::L, SUB);
            x += tc_w + 8.0;
        }
        let badge_txt = format!("{vw}×{vh} · {:.0}fps · {} · {hw}", vfps.round(), codec_name.to_uppercase());
        let badge_w = (c.measure(&badge_txt, 11.0, true) + 16.0).clamp(110.0, 260.0);
        if x + badge_w <= right_limit {
            let badge = r(x, cy + 5.0, badge_w, 24.0);
            let bhov = self.hit_ex(badge, Action::ToggleStats, CursorIcon::Pointer, Some("Toggle playback stats\tTab"));
            c.fill(badge, 6.0, if self.player_stats_open { C(0x282828, 1.0) } else if bhov { C(0x222222, 1.0) } else { C(0x1a1a1a, 1.0) });
            c.ring(badge.grow(-0.5), 5.5, wa(if self.player_stats_open { 0.28 } else { 0.10 }), 1.0);
            c.text(&badge_txt, badge, 11.0, true, Al::C, if self.player_stats_open { WHITE } else { SUB });
        }

        if self.mixer_open {
            self.draw_mixer_popup(c, dock_x + dock_w, bar_y - 4.0, parts_present, part_gains, &part_names, &part_codecs);
        }
    }

    fn track_icon_for(name: &str) -> &'static str {
        let low = name.to_lowercase();
        if low.contains("mic") || low.contains("source") || low.contains("input") {
            icons::MICROPHONE
        } else if low.contains("voice") || low.contains("voip") || low.contains("discord") || low.contains("chat") {
            icons::HEADSET
        } else if low.contains("game") {
            icons::DEVICE_GAMEPAD_2
        } else {
            icons::VOLUME
        }
    }

    fn draw_mixer_popup(
        &mut self,
        c: &mut Canvas,
        anchor_right: f32,
        anchor_bottom: f32,
        parts_present: [bool; crate::audio::MAX_PARTS],
        part_gains: [f32; crate::audio::MAX_PARTS],
        part_names: &[String; crate::audio::MAX_PARTS],
        part_codecs: &[String; crate::audio::MAX_PARTS],
    ) {
        let row_indices: Vec<usize> = (0..crate::audio::MAX_PARTS).filter(|&i| parts_present[i]).collect();
        let n_rows = row_indices.len();
        let (part_solo, part_redundant, master_gain) = self.player.as_ref().map_or(
            ([false; crate::audio::MAX_PARTS], [false; crate::audio::MAX_PARTS], 1.0),
            |p| (p.part_solo, p.part_redundant_mix, p.gain),
        );
        let any_solo = row_indices.iter().any(|&i| part_solo[i]);
        let show_master = self.page == Page::Editor && n_rows >= 1;
        let master_h = if show_master { 46.0 } else { 0.0 };

        let pw = 448.0;
        let ph = 82.0 + master_h + n_rows.max(1) as f32 * 42.0;
        let pop_k = self.mo.to("mix_pop", 0.0, 1.0, 14.0);
        let pop = r((anchor_right - pw).max(16.0), (anchor_bottom - ph).max(16.0) + (1.0 - pop_k) * 8.0, pw, ph);
        c.set_alpha(0.25 + 0.75 * pop_k);
        c.shadow(pop, 12.0, 8.0, 0.70);
        c.fill(pop, 12.0, C(0x181818, 0.98));
        c.ring(pop.grow(-0.5), 11.5, wa(0.22), 1.0);
        let _ = self.hit_ex(pop, Action::Nop, CursorIcon::Default, None);
        let header = if n_rows == 1 {
            "Audio Tracks (1)".to_string()
        } else {
            format!("Audio Tracks ({n_rows})")
        };
        c.text(&header, r(pop.x + 14.0, pop.y + 10.0, 240.0, 24.0), 13.5, true, Al::L, TEXT);
        let modified = any_solo || (master_gain - 1.0).abs() > 0.02 || row_indices.iter().any(|&i| (part_gains[i] - 1.0).abs() > 0.02);
        if modified {
            self.btn_tip(c, r(pop.right() - 74.0, pop.y + 8.0, 60.0, 24.0), "Reset", None, false, false, Action::ResetPartGains, Some("Reset all to 100% & clear solo"));
        }

        let mut list_y = pop.y + 42.0;
        if show_master {
            let ry = list_y;
            let mb = r(pop.x + 14.0, ry + 2.0, 28.0, 28.0);
            let master_on = master_gain > 0.01;
            self.btn_tip(
                c,
                mb,
                "",
                Some(if master_on { icons::VOLUME } else { icons::VOLUME_OFF }),
                (master_gain - 1.0).abs() > 0.02,
                false,
                Action::ResetGain,
                Some("Reset master loudness to 100%"),
            );
            c.text("Master Gain", r(pop.x + 48.0, ry + 2.0, 152.0, 28.0), 12.0, true, Al::L, TEXT);
            let sbar = r(pop.x + 206.0, ry + 9.0, 172.0, 14.0);
            self.slider(c, sbar, (master_gain / 2.0).clamp(0.0, 1.0), Action::MasterGainSlider, Some("Clip loudness (0–200%, Up/Down keys)"));
            let pct = format!("{}%", (master_gain * 100.0).round() as u32);
            c.text(
                &pct,
                r(pop.x + 384.0, ry + 2.0, 50.0, 28.0),
                12.0,
                (master_gain - 1.0).abs() > 0.02,
                Al::R,
                if (master_gain - 1.0).abs() > 0.02 { WHITE } else { SUB },
            );
            c.line(pop.x + 14.0, ry + 38.0, pop.right() - 14.0, ry + 38.0, wa(0.10), 1.0);
            list_y += master_h;
        }

        if row_indices.is_empty() {
            c.text("No audio tracks in this clip", r(pop.x + 14.0, list_y + 2.0, pop.w - 28.0, 28.0), 12.5, false, Al::L, DIM);
        } else {
            for (row_i, &i) in row_indices.iter().enumerate() {
                let ry = list_y + row_i as f32 * 42.0;
                let g = part_gains[i];
                let soloed = part_solo[i];
                let redundant = part_redundant[i];
                let enabled = g > 0.01 && (!any_solo || soloed);
                let name = part_names[i].as_str();
                let codec = part_codecs[i].as_str();
                let label = if redundant {
                    format!("{name} (Mix)")
                } else if !codec.is_empty() && name.starts_with("Track ") {
                    format!("{name} ({codec})")
                } else {
                    name.to_string()
                };
                let ic = Self::track_icon_for(name);
                let mb = r(pop.x + 14.0, ry + 2.0, 28.0, 28.0);
                let muted_ic = if g <= 0.01 { icons::VOLUME_OFF } else { ic };
                self.btn_tip(
                    c,
                    mb,
                    "",
                    Some(muted_ic),
                    enabled,
                    false,
                    Action::PartMute(i),
                    Some(if g > 0.01 { "Mute track" } else { "Unmute track" }),
                );
                let sb = r(pop.x + 46.0, ry + 2.0, 26.0, 28.0);
                self.btn_tip(
                    c,
                    sb,
                    "S",
                    None,
                    soloed,
                    soloed,
                    Action::PartSolo(i),
                    Some(if soloed { "Unsolo track" } else { "Solo track (bit-accurate isolation)" }),
                );
                c.text(
                    &label,
                    r(pop.x + 78.0, ry + 2.0, 122.0, 28.0),
                    12.0,
                    enabled,
                    Al::L,
                    if soloed { AMBER } else if enabled { TEXT } else { DIM },
                );
                let sbar = r(pop.x + 206.0, ry + 9.0, 172.0, 14.0);
                self.slider(
                    c,
                    sbar,
                    (g / 2.0).clamp(0.0, 1.0),
                    Action::PartGainSlider(i),
                    Some(if redundant {
                        "Master monitor mix (auto-excluded from stem sum to prevent comb filtering; click S to solo)"
                    } else {
                        "Track volume (0–200%)"
                    }),
                );
                let pct = if g <= 0.01 { "Off".to_string() } else { format!("{}%", (g * 100.0).round() as u32) };
                c.text(
                    &pct,
                    r(pop.x + 384.0, ry + 2.0, 50.0, 28.0),
                    12.0,
                    g <= 0.01 || soloed || (g - 1.0).abs() > 0.02,
                    Al::R,
                    if g <= 0.01 { RED } else if soloed { AMBER } else if (g - 1.0).abs() > 0.02 { WHITE } else { SUB },
                );
            }
        }

        let foot = if any_solo {
            "Solo active: playing isolated native track directly through PipeWire."
        } else if n_rows >= 1 {
            "Instant live PipeWire mix · click S to solo any track cleanly."
        } else {
            "No audio streams found."
        };
        c.text(foot, r(pop.x + 14.0, pop.bottom() - 28.0, pop.w - 28.0, 20.0), 11.0, false, Al::L, SUB);
        c.set_alpha(1.0);
    }

    fn track_spec_display(&self, spec: &str) -> (String, &'static str) {
        if spec.is_empty() {
            ("System default (All Desktop)".into(), icons::VOLUME)
        } else if spec == "auto:voice" {
            ("Voice Chat (Auto)".into(), icons::HEADSET)
        } else if let Some(dev) = spec.strip_prefix("mic:") {
            if dev.is_empty() {
                ("Default Microphone".into(), icons::MICROPHONE)
            } else {
                let lbl = self.mic_devs.iter().find(|d| d.0 == dev).map_or_else(|| dev.to_string(), |d| d.1.clone());
                (lbl, icons::MICROPHONE)
            }
        } else {
            let dev = spec.strip_prefix("sink:").unwrap_or(spec);
            let lbl = self.out_devs.iter().find(|d| d.0 == dev).map_or_else(|| dev.to_string(), |d| d.1.clone());
            let ic = Self::track_icon_for(&lbl);
            (lbl, ic)
        }
    }

    fn draw_rename_state_box(c: &mut Canvas, ren: &mut RenameState, box_r: R, outer_clip: Option<R>) {
        let text_r = r(box_r.x + 8.0, box_r.y + (box_r.h - 20.0) * 0.5, (box_r.w - 16.0).max(1.0), 20.0);
        ren.text_rect = text_r;
        let (s0, s1) = ren.selection();
        let cur = ren.cursor;
        let scroll_x = ren.scroll_x;
        let rtxt = &ren.text;

        c.fill(box_r, 6.0, WELL);
        c.ring(box_r.grow(-0.5), 5.5, wa(0.55), 1.0);
        let inner = r(box_r.x + 2.0, box_r.y + 1.0, (box_r.w - 4.0).max(1.0), (box_r.h - 2.0).max(1.0));
        let clip_r = match outer_clip {
            Some(oc) => inner.intersect(oc),
            None => inner,
        };
        if clip_r.w > 1.0 && clip_r.h > 1.0 {
            c.set_clip(Some(clip_r));
            if s0 != s1 {
                let x0 = text_r.x - scroll_x + c.text_x(rtxt, s0, RENAME_FONT_SIZE, true);
                let x1 = text_r.x - scroll_x + c.text_x(rtxt, s1, RENAME_FONT_SIZE, true);
                c.fill(r(x0 - 1.0, box_r.y + 4.0, (x1 - x0 + 2.0).max(2.0), (box_r.h - 8.0).max(4.0)), 3.0, C(0x3d6fb5, 0.80));
            }
            let total_w = c.text_x(rtxt, rtxt.len(), RENAME_FONT_SIZE, true);
            c.text(rtxt, r(text_r.x - scroll_x, text_r.y, total_w + 16.0, text_r.h), RENAME_FONT_SIZE, true, Al::L, WHITE);
            if s0 == s1 {
                let cx_caret = text_r.x - scroll_x + c.text_x(rtxt, cur, RENAME_FONT_SIZE, true);
                c.fill(r(cx_caret, box_r.y + 5.0, 1.5, (box_r.h - 10.0).max(6.0)), 0.5, WHITE);
            }
            c.set_clip(outer_clip);
        }
    }

    pub(super) fn draw_inline_rename_box(&mut self, c: &mut Canvas, box_r: R, outer_clip: Option<R>) {
        if let Some(ref mut ren) = self.renaming {
            Self::draw_rename_state_box(c, ren, box_r, outer_clip);
        }
    }

    fn commit_rename(&mut self) -> Option<(PathBuf, PathBuf)> {
        let ren = self.renaming.take()?;
        let clean = settings::file_name(&ren.text);
        if clean.is_empty() {
            return None;
        }
        let ext = ren.path.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
        let dst = ren.path.with_file_name(format!("{clean}.{ext}"));
        if dst == ren.path {
            return None;
        }
        if dst.exists() {
            self.notify("A clip with that name already exists", true);
            return None;
        }
        if std::fs::rename(&ren.path, &dst).is_ok() {
            if let Some(ref mut pl) = self.player {
                if pl.path == ren.path {
                    pl.path = dst.clone();
                }
            }
            if self.strip_for.as_deref() == Some(ren.path.as_path()) {
                self.strip_for = Some(dst.clone());
            }
            for job in &mut self.cut_pending {
                if job.src == ren.path {
                    job.src = dst.clone();
                }
            }
            if self.favorites.remove(&ren.path) {
                self.favorites.insert(dst.clone());
                self.save_favorites();
            }
            if self.selected.remove(&ren.path) {
                self.selected.insert(dst.clone());
            }
            if self.archive_selected.remove(&ren.path) {
                self.archive_selected.insert(dst.clone());
            }
            if self.compress_selected.remove(&ren.path) {
                self.compress_selected.insert(dst.clone());
            }
            if self.lib_select_anchor.as_ref() == Some(&ren.path) {
                self.lib_select_anchor = Some(dst.clone());
            }
            if self.archive_select_anchor.as_ref() == Some(&ren.path) {
                self.archive_select_anchor = Some(dst.clone());
            }
            if self.compress_select_anchor.as_ref() == Some(&ren.path) {
                self.compress_select_anchor = Some(dst.clone());
            }
            if let Some(th) = self.thumbs.remove(&ren.path) {
                self.thumbs.insert(dst.clone(), th);
            }
            for cl in &mut self.archive_clips {
                if cl.path == ren.path {
                    cl.path = dst.clone();
                }
            }
            self.rescan();
            if matches!(self.page, Page::Viewer | Page::Editor) {
                self.show_osd(format!("Renamed · {clean}"));
            } else {
                self.notify("Clip renamed", false);
            }
            Some((ren.path, dst))
        } else {
            None
        }
    }

    fn begin_title_click(&mut self, path: PathBuf, text_rect: R, mx: f32, my: f32, canvas: &Canvas) -> bool {
        let already_same = self.renaming.as_ref().is_some_and(|r| r.path == path);
        if self.mods.control_key() && !already_same {
            self.commit_rename();
            if !self.selected.remove(&path) {
                self.selected.insert(path);
            }
            return false;
        }
        if !already_same {
            self.commit_rename();
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let idx = canvas.text_index_at(&stem, mx - text_rect.x, RENAME_FONT_SIZE, true);
            let mut ren = RenameState {
                path,
                text: stem,
                anchor: idx,
                cursor: idx,
                scroll_x: 0.0,
                text_rect,
                last_click: Some((Instant::now(), (mx, my), 1)),
            };
            ren.ensure_cursor_visible(canvas);
            self.renaming = Some(ren);
            return true;
        }
        let shift = self.mods.shift_key();
        let Some(ren) = self.renaming.as_mut() else { return false };
        ren.text_rect = text_rect;
        let idx = canvas.text_index_at(&ren.text, mx - ren.text_rect.x + ren.scroll_x, RENAME_FONT_SIZE, true);
        let now = Instant::now();
        let clicks = match ren.last_click {
            Some((t, (lx, ly), count))
                if now.duration_since(t) <= Duration::from_millis(400)
                    && (mx - lx).hypot(my - ly) <= 6.0 =>
            {
                if count >= 3 { 1 } else { count + 1 }
            }
            _ => 1,
        };
        ren.last_click = Some((now, (mx, my), clicks));
        match clicks {
            2 => {
                let (a, b) = ren.word_bounds_at(idx);
                ren.anchor = a;
                ren.cursor = b;
                ren.ensure_cursor_visible(canvas);
                false
            }
            3 => {
                ren.select_all();
                false
            }
            _ => {
                if shift {
                    ren.cursor = idx;
                } else {
                    ren.anchor = idx;
                    ren.cursor = idx;
                }
                ren.ensure_cursor_visible(canvas);
                true
            }
        }
    }

    fn begin_rename_state_click(ren: &mut RenameState, text_rect: R, mx: f32, my: f32, shift: bool, canvas: &Canvas) -> bool {
        ren.text_rect = text_rect;
        let idx = canvas.text_index_at(&ren.text, mx - ren.text_rect.x + ren.scroll_x, RENAME_FONT_SIZE, true);
        let now = Instant::now();
        let clicks = match ren.last_click {
            Some((t, (lx, ly), count))
                if now.duration_since(t) <= Duration::from_millis(400)
                    && (mx - lx).hypot(my - ly) <= 6.0 =>
            {
                if count >= 3 { 1 } else { count + 1 }
            }
            _ => 1,
        };
        ren.last_click = Some((now, (mx, my), clicks));
        match clicks {
            2 => {
                let (a, b) = ren.word_bounds_at(idx);
                ren.anchor = a;
                ren.cursor = b;
                ren.ensure_cursor_visible(canvas);
                false
            }
            3 => {
                ren.select_all();
                false
            }
            _ => {
                if shift {
                    ren.cursor = idx;
                } else {
                    ren.anchor = idx;
                    ren.cursor = idx;
                }
                ren.ensure_cursor_visible(canvas);
                true
            }
        }
    }

    fn apply_drag(&mut self, mx: f32, my: f32, canvas: &Canvas) {
        let Some(ref d) = self.dragging.clone() else { return };
        if let Action::RenameTitle(_) = d {
            if let Some(ref mut ren) = self.renaming {
                let rel_x = mx - ren.text_rect.x + ren.scroll_x;
                ren.cursor = canvas.text_index_at(&ren.text, rel_x, RENAME_FONT_SIZE, true);
                ren.ensure_cursor_visible(canvas);
            }
            return;
        }
        if let Action::SaveCutInput = d {
            if let Some(ref mut prompt) = self.save_cut_prompt {
                let rel_x = mx - prompt.input.text_rect.x + prompt.input.scroll_x;
                prompt.input.cursor = canvas.text_index_at(&prompt.input.text, rel_x, RENAME_FONT_SIZE, true);
                prompt.input.ensure_cursor_visible(canvas);
            }
            return;
        }
        if let Action::SubfolderInput = d {
            if let Some(ref mut prompt) = self.subfolder_prompt {
                let rel_x = mx - prompt.input.text_rect.x + prompt.input.scroll_x;
                prompt.input.cursor = canvas.text_index_at(&prompt.input.text, rel_x, RENAME_FONT_SIZE, true);
                prompt.input.ensure_cursor_visible(canvas);
            }
            return;
        }
        let b = self.drag_bar;
        let frac = ((mx - b.x) / b.w.max(1.0)).clamp(0.0, 1.0) as f64;
        let fine = self.mods.shift_key();
        match d {
            Action::SeekBar => {
                if let Some(dur) = self.player.as_ref().map(|p| p.duration) {
                    let t = if self.page == Page::Editor {
                        if fine {
                            let (vs, ve) = self.editor_view_window(dur);
                            let dt = ((mx - self.drag_anchor_mx) / b.w.max(1.0)) as f64 * (ve - vs) * 0.2;
                            (self.drag_anchor_t + dt).clamp(0.0, dur)
                        } else {
                            self.editor_x_to_time(b, mx, dur)
                        }
                    } else {
                        frac * dur
                    };
                    if let Some(ref mut pl) = self.player {
                        pl.scrub_ex(t, fine);
                    }
                    if self.page == Page::Editor {
                        self.editor_ensure_visible(t, dur);
                    }
                }
            }
            Action::DragTrimA => {
                if let Some(dur) = self.player.as_ref().map(|p| p.duration) {
                    let min_span = editor_page::MIN_TRIM_SEC.min(dur);
                    let raw_t = if fine {
                        let (vs, ve) = self.editor_view_window(dur);
                        let dt = ((mx - self.drag_anchor_mx) / b.w.max(1.0)) as f64 * (ve - vs) * 0.2;
                        self.drag_anchor_a + dt
                    } else {
                        self.editor_x_to_time(b, mx, dur) - self.drag_anchor_t
                    };
                    let new_a = raw_t.clamp(0.0, (self.trim_b - min_span).max(0.0));
                    self.trim_a = new_a;
                    if let Some(ref mut pl) = self.player {
                        pl.loop_a = new_a;
                        pl.scrub_ex(new_a, fine);
                    }
                    self.editor_ensure_visible(new_a, dur);
                }
            }
            Action::DragTrimB => {
                if let Some(dur) = self.player.as_ref().map(|p| p.duration) {
                    let min_span = editor_page::MIN_TRIM_SEC.min(dur);
                    let raw_t = if fine {
                        let (vs, ve) = self.editor_view_window(dur);
                        let dt = ((mx - self.drag_anchor_mx) / b.w.max(1.0)) as f64 * (ve - vs) * 0.2;
                        self.drag_anchor_b + dt
                    } else {
                        self.editor_x_to_time(b, mx, dur) - self.drag_anchor_t
                    };
                    let new_b = raw_t.clamp((self.trim_a + min_span).min(dur), dur);
                    self.trim_b = new_b;
                    if let Some(ref mut pl) = self.player {
                        pl.loop_b = new_b;
                        pl.scrub_ex(new_b, fine);
                    }
                    self.editor_ensure_visible(new_b, dur);
                }
            }
            Action::DragTrimRegion => {
                if let Some(dur) = self.player.as_ref().map(|p| p.duration) {
                    let span = (self.drag_anchor_b - self.drag_anchor_a).max(editor_page::MIN_TRIM_SEC.min(dur));
                    let cur_t = self.editor_x_to_time(b, mx, dur);
                    let dt = (cur_t - self.drag_anchor_t) * if fine { 0.2 } else { 1.0 };
                    let new_a = (self.drag_anchor_a + dt).clamp(0.0, (dur - span).max(0.0));
                    let new_b = (new_a + span).min(dur);
                    self.trim_a = new_a;
                    self.trim_b = new_b;
                    if let Some(ref mut pl) = self.player {
                        pl.loop_a = new_a;
                        pl.loop_b = new_b;
                        pl.scrub_ex(new_a, fine);
                    }
                    self.editor_ensure_visible(new_a, dur);
                }
            }
            Action::DragTimelinePan => {
                if let Some(dur) = self.player.as_ref().map(|p| p.duration) {
                    let (vs, ve) = self.editor_view_window(dur);
                    let view_dur = (ve - vs).max(0.1);
                    let max_start = (dur - view_dur).max(0.0);
                    let center = frac * dur;
                    self.editor_view_start = (center - view_dur * 0.5).clamp(0.0, max_start);
                }
            }
            Action::DragGain => {
                if let Some(ref mut pl) = self.player {
                    let g = (1.0 - ((my - (b.y + 56.0)) / 28.0)).clamp(0.0, 1.0) * 2.0;
                    pl.set_master_gain(g);
                }
            }
            Action::VolumeSlider => {
                let v = ((frac as f32) * 100.0).round() / 100.0;
                self.set_player_volume(v, false);
            }
            Action::MasterGainSlider => {
                if let Some(ref mut pl) = self.player {
                    let g = ((frac as f32 * 2.0) * 20.0).round() / 20.0;
                    pl.set_master_gain(g);
                }
            }
            Action::PartGainSlider(i) => {
                if let Some(ref mut pl) = self.player {
                    let g = ((frac as f32 * 2.0) * 20.0).round() / 20.0;
                    pl.set_part_gain(*i, g);
                }
            }
            Action::QualitySlider => {
                self.settings.quality = ((frac * 99.0).round() as u32 + 1).clamp(1, 100);
                self.settings.remember_custom_preset();
            }
            Action::MicVolSlider => {
                self.settings.mic_volume = ((frac * 200.0).round() as u32).clamp(0, 200);
            }
            Action::KeyLengthSlider(i) => {
                let s = settings::stops();
                let idx = ((frac as f32) * (s.len() - 1) as f32).round() as usize;
                let sec = s[idx.min(s.len() - 1)];
                let mut ks = self.settings.keys();
                if let Some(k) = ks.get_mut(*i) {
                    k.seconds = sec;
                    self.settings.set_keys(ks);
                }
            }
            Action::ScrollBarLib => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.lib_scroll = vfrac * self.lib_max_scroll;
                self.lib_scroll_target = self.lib_scroll;
            }
            Action::ScrollBarArchive => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.archive_scroll = vfrac * self.archive_max_scroll;
                self.archive_scroll_target = self.archive_scroll;
            }
            Action::ScrollBarSet => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.set_scroll = vfrac * self.set_max_scroll;
                self.set_scroll_target = self.set_scroll;
            }
            Action::ScrollBarCompress => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.compress_scroll = vfrac * self.compress_max_scroll;
                self.compress_scroll_target = self.compress_scroll;
            }
            Action::ScrollBarEditorSide => {
                let vfrac = ((my - b.y) / b.h.max(1.0)).clamp(0.0, 1.0);
                self.editor_sidebar_scroll = vfrac * self.editor_sidebar_max;
                self.editor_sidebar_target = self.editor_sidebar_scroll;
            }
            _ => {}
        }
    }

    fn apply_text_input_key(ren: &mut RenameState, key: &WKey, mods: ModifiersState, canvas: &Canvas) {
        let ctrl = mods.control_key();
        let shift = mods.shift_key();
        let alt = mods.alt_key();
        let sup = mods.super_key();
        match key {
            WKey::Named(NamedKey::Backspace) => {
                if !ren.delete_selection() && ren.cursor > 0 {
                    let prev = if ctrl { ren.prev_word(ren.cursor) } else { ren.prev_char(ren.cursor) };
                    ren.text.replace_range(prev..ren.cursor, "");
                    ren.cursor = prev;
                    ren.anchor = prev;
                }
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Named(NamedKey::Delete) => {
                if !ren.delete_selection() && ren.cursor < ren.text.len() {
                    let next = if ctrl { ren.next_word(ren.cursor) } else { ren.next_char(ren.cursor) };
                    ren.text.replace_range(ren.cursor..next, "");
                    ren.anchor = ren.cursor;
                }
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Named(NamedKey::ArrowLeft) => {
                if shift {
                    ren.cursor = if ctrl { ren.prev_word(ren.cursor) } else { ren.prev_char(ren.cursor) };
                } else if ren.has_selection() {
                    let (a, _) = ren.selection();
                    ren.anchor = a;
                    ren.cursor = a;
                } else {
                    ren.cursor = if ctrl { ren.prev_word(ren.cursor) } else { ren.prev_char(ren.cursor) };
                    ren.anchor = ren.cursor;
                }
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Named(NamedKey::ArrowRight) => {
                if shift {
                    ren.cursor = if ctrl { ren.next_word(ren.cursor) } else { ren.next_char(ren.cursor) };
                } else if ren.has_selection() {
                    let (_, b) = ren.selection();
                    ren.anchor = b;
                    ren.cursor = b;
                } else {
                    ren.cursor = if ctrl { ren.next_word(ren.cursor) } else { ren.next_char(ren.cursor) };
                    ren.anchor = ren.cursor;
                }
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Named(NamedKey::Home) => {
                ren.cursor = 0;
                if !shift {
                    ren.anchor = 0;
                }
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Named(NamedKey::End) => {
                ren.cursor = ren.text.len();
                if !shift {
                    ren.anchor = ren.cursor;
                }
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Named(NamedKey::Space) if !ctrl && !alt && !sup => {
                ren.insert(" ");
                ren.ensure_cursor_visible(canvas);
            }
            WKey::Character(s) if ctrl && !alt && !sup => match s.as_str().to_lowercase().as_str() {
                "a" => ren.select_all(),
                "c" => {
                    if ren.has_selection() {
                        media::copy_text_to_clipboard(ren.selected_text());
                    }
                }
                "x" => {
                    if ren.has_selection() {
                        media::copy_text_to_clipboard(ren.selected_text());
                        ren.delete_selection();
                        ren.ensure_cursor_visible(canvas);
                    }
                }
                "v" => {
                    if let Some(clip) = media::paste_text_from_clipboard() {
                        ren.insert(&clip);
                        ren.ensure_cursor_visible(canvas);
                    }
                }
                _ => {}
            },
            WKey::Character(s) if !ctrl && !alt && !sup => {
                ren.insert(s.as_str());
                ren.ensure_cursor_visible(canvas);
            }
            _ => {}
        }
    }

    fn save_cut_prompt_key(&mut self, key: &WKey, canvas: &Canvas) -> bool {
        if self.save_cut_prompt.is_none() {
            return false;
        }
        match key {
            WKey::Named(NamedKey::Escape) => self.cancel_save_cut_prompt(),
            WKey::Named(NamedKey::Enter) => self.confirm_save_cut_prompt(),
            _ => {
                let mods = self.mods;
                if let Some(ref mut prompt) = self.save_cut_prompt {
                    Self::apply_text_input_key(&mut prompt.input, key, mods, canvas);
                }
            }
        }
        true
    }

    fn rename_key(&mut self, key: &WKey, canvas: &Canvas) -> bool {
        if self.renaming.is_none() {
            return false;
        }
        match key {
            WKey::Named(NamedKey::Escape) => {
                self.renaming = None;
            }
            WKey::Named(NamedKey::Enter) => {
                self.commit_rename();
            }
            _ => {
                let mods = self.mods;
                if let Some(ren) = self.renaming.as_mut() {
                    Self::apply_text_input_key(ren, key, mods, canvas);
                }
            }
        }
        true
    }

    fn handle_key(&mut self, ev: &KeyEvent, canvas: &Canvas) {
        if ev.state != ElementState::Pressed {
            return;
        }

        // Capturing a hotkey binding in Settings
        if let Some(target) = self.listening_key {
            if let Some(vk) = winit_key_to_vk(&ev.logical_key) {
                let mut m = 0u32;
                if self.mods.alt_key() { m |= 1; }
                if self.mods.control_key() { m |= 2; }
                if self.mods.shift_key() { m |= 4; }
                if self.mods.super_key() { m |= 8; }
                match target {
                    Some(i) => self.settings.set_key(i, vk, m),
                    None => { self.settings.record_vk = vk; self.settings.record_mods = m; }
                }
                self.listening_key = None;
                self.save_settings();
            } else if matches!(ev.logical_key, WKey::Named(NamedKey::Escape)) {
                self.listening_key = None;
            }
            return;
        }

        // Change clip subfolder modal popup
        if self.subfolder_prompt_key(&ev.logical_key, canvas) {
            return;
        }

        // Save & Name clip modal popup
        if self.save_cut_prompt_key(&ev.logical_key, canvas) {
            return;
        }

        // Inline clip rename
        if self.rename_key(&ev.logical_key, canvas) {
            return;
        }

        // A value in a field ("45", "1:30", "900")
        if self.edit_key(&ev.logical_key) {
            return;
        }

        // Inline search typing (Library & Batch Compress)
        if self.search_focus {
            match &ev.logical_key {
                WKey::Named(NamedKey::Escape) | WKey::Named(NamedKey::Enter) => self.search_focus = false,
                WKey::Named(NamedKey::Backspace) => { self.search.pop(); }
                WKey::Named(NamedKey::Space) if !self.mods.control_key() => self.search.push(' '),
                WKey::Character(s) if !self.mods.control_key() => self.search.push_str(s.as_str()),
                _ => {}
            }
            return;
        }
        if self.archive_search_focus {
            match &ev.logical_key {
                WKey::Named(NamedKey::Escape) | WKey::Named(NamedKey::Enter) => self.archive_search_focus = false,
                WKey::Named(NamedKey::Backspace) => { self.archive_search.pop(); }
                WKey::Named(NamedKey::Space) if !self.mods.control_key() => self.archive_search.push(' '),
                WKey::Character(s) if !self.mods.control_key() => self.archive_search.push_str(s.as_str()),
                _ => {}
            }
            return;
        }
        if self.compress_search_focus {
            match &ev.logical_key {
                WKey::Named(NamedKey::Escape) | WKey::Named(NamedKey::Enter) => self.compress_search_focus = false,
                WKey::Named(NamedKey::Backspace) => { self.compress_search.pop(); }
                WKey::Named(NamedKey::Space) if !self.mods.control_key() => self.compress_search.push(' '),
                WKey::Character(s) if !self.mods.control_key() => self.compress_search.push_str(s.as_str()),
                _ => {}
            }
            return;
        }

        // Global UI & Editor shortcuts
        let ctrl = self.mods.control_key();
        let shift = self.mods.shift_key();
        match &ev.logical_key {
            WKey::Named(NamedKey::Enter) => {
                if self.confirm_delete.is_some() {
                    self.execute(Action::ConfirmDelete, canvas);
                } else if ctrl && self.page == Page::Editor {
                    self.execute(Action::PromptSaveCut(true), canvas);
                } else if self.page == Page::Compress {
                    if self.paste_active {
                        self.execute(Action::PasteNextManual, canvas);
                    } else if self.compress_jobs.is_empty() && !self.compress_running && !self.compress_selected.is_empty() {
                        self.execute(Action::CompressStart, canvas);
                    }
                }
            }
            WKey::Named(NamedKey::Escape) => {
                if self.confirm_delete.is_some() { self.confirm_delete = None; }
                else if self.menu.is_some() { self.menu = None; }
                else if self.editor_shortcuts_open { self.editor_shortcuts_open = false; }
                else if self.mixer_open { self.mixer_open = false; }
                else if self.fullscreen { self.execute(Action::ToggleFullscreen, canvas); }
                else if self.page == Page::Viewer && self.viewer_origin == Page::Archive { self.execute(Action::Page(Page::Archive), canvas); }
                else if self.page != Page::Library { self.execute(Action::Page(Page::Library), canvas); }
            }
            WKey::Named(NamedKey::Tab) if matches!(self.page, Page::Viewer | Page::Editor) => {
                self.execute(Action::ToggleStats, canvas);
            }
            WKey::Named(NamedKey::Backspace) if matches!(self.page, Page::Viewer | Page::Editor) => {
                if let Some(ref mut pl) = self.player {
                    pl.set_speed(1.0);
                    self.show_osd("Speed 1×");
                }
            }
            WKey::Named(NamedKey::Space) if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::PlayPause, canvas),
            WKey::Named(NamedKey::ArrowLeft) if matches!(self.page, Page::Viewer | Page::Editor) => {
                if shift {
                    self.execute(Action::StepSec(-5.0), canvas);
                } else if ctrl {
                    self.execute(Action::StepSec(-1.0), canvas);
                } else if self.player.as_ref().is_some_and(|p| !p.playing) {
                    self.execute(Action::StepFrame(-1), canvas);
                } else {
                    self.execute(Action::StepSec(if self.page == Page::Editor { -1.0 } else { -5.0 }), canvas);
                }
            }
            WKey::Named(NamedKey::ArrowRight) if matches!(self.page, Page::Viewer | Page::Editor) => {
                if shift {
                    self.execute(Action::StepSec(5.0), canvas);
                } else if ctrl {
                    self.execute(Action::StepSec(1.0), canvas);
                } else if self.player.as_ref().is_some_and(|p| !p.playing) {
                    self.execute(Action::StepFrame(1), canvas);
                } else {
                    self.execute(Action::StepSec(if self.page == Page::Editor { 1.0 } else { 5.0 }), canvas);
                }
            }
            WKey::Named(NamedKey::PageUp) if matches!(self.page, Page::Viewer | Page::Editor) => {
                self.execute(Action::StepSec(-10.0), canvas);
            }
            WKey::Named(NamedKey::PageDown) if matches!(self.page, Page::Viewer | Page::Editor) => {
                self.execute(Action::StepSec(10.0), canvas);
            }
            WKey::Named(NamedKey::Home) if self.page == Page::Editor => {
                if let Some(ref mut pl) = self.player {
                    let target = if (pl.pos - self.trim_a).abs() < 0.05 { 0.0 } else { self.trim_a };
                    let dur = pl.duration;
                    pl.seek(target);
                    self.editor_ensure_visible(target, dur);
                }
            }
            WKey::Named(NamedKey::End) if self.page == Page::Editor => {
                if let Some(ref mut pl) = self.player {
                    let target = if (pl.pos - self.trim_b).abs() < 0.05 { pl.duration } else { self.trim_b };
                    let dur = pl.duration;
                    pl.seek(target);
                    self.editor_ensure_visible(target, dur);
                }
            }
            WKey::Named(NamedKey::ArrowUp) => {
                if self.page == Page::Viewer || (self.page == Page::Editor && ctrl) {
                    self.execute(Action::PrevClip, canvas);
                } else if self.page == Page::Editor {
                    if let Some(ref mut pl) = self.player {
                        pl.gain = (pl.gain + 0.1).min(2.0);
                        pl.sync_audio(None);
                    }
                }
            }
            WKey::Named(NamedKey::ArrowDown) => {
                if self.page == Page::Viewer || (self.page == Page::Editor && ctrl) {
                    self.execute(Action::NextClip, canvas);
                } else if self.page == Page::Editor {
                    if let Some(ref mut pl) = self.player {
                        pl.gain = (pl.gain - 0.1).max(0.0);
                        pl.sync_audio(None);
                    }
                }
            }
            WKey::Named(NamedKey::F2) if self.page == Page::Library => {
                if let Some(p) = self.selected.iter().next().cloned() {
                    self.execute(Action::RenameClip(p), canvas);
                }
            }
            WKey::Named(NamedKey::F2) if self.page == Page::Archive => {
                if let Some(p) = self.archive_selected.iter().next().cloned() {
                    self.execute(Action::RenameClip(p), canvas);
                }
            }
            WKey::Named(NamedKey::Delete) => {
                if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                    self.execute(Action::DeleteClips(vec![p]), canvas);
                } else if self.page == Page::Archive && !self.archive_selected.is_empty() {
                    let v: Vec<PathBuf> = self.archive_selected.iter().cloned().collect();
                    self.execute(Action::DeleteClips(v), canvas);
                } else if !self.selected.is_empty() {
                    let v: Vec<PathBuf> = self.selected.iter().cloned().collect();
                    self.execute(Action::DeleteClips(v), canvas);
                }
            }
            WKey::Character(ch) => match (ctrl, ch.as_str().to_lowercase().as_str()) {
                (true, "1") => self.execute(Action::Page(Page::Library), canvas),
                (true, "2") => self.execute(Action::Page(Page::Editor), canvas),
                (true, "3") => self.execute(Action::Page(Page::Compress), canvas),
                (true, "4") => self.execute(Action::Page(Page::Archive), canvas),
                (true, "5") => self.execute(Action::Page(Page::Values), canvas),
                (true, "6") => self.execute(Action::Page(Page::Settings), canvas),
                (true, "+") | (true, "=") => {
                    let cur = if self.settings.ui_scale == 0 { (self.effective_scale() / self.os_scale * 100.0).round() as u32 } else { self.settings.ui_scale };
                    let next = (cur / 25 * 25 + 25).min(250);
                    self.execute(Action::SetUiScale(next), canvas);
                    self.notify(format!("UI scale: {next}%"), false);
                }
                (true, "-") => {
                    let cur = if self.settings.ui_scale == 0 { (self.effective_scale() / self.os_scale * 100.0).round() as u32 } else { self.settings.ui_scale };
                    let next = (cur.div_ceil(25) * 25).saturating_sub(25).max(75);
                    self.execute(Action::SetUiScale(next), canvas);
                    self.notify(format!("UI scale: {next}%"), false);
                }
                (true, "0") => {
                    self.execute(Action::SetUiScale(0), canvas);
                    self.notify("UI scale: Auto", false);
                }
                (true, "b") if self.settings.sidebar => self.execute(Action::SetSidebar(true, !self.settings.sidebar_wide), canvas),
                (true, "a") if self.page == Page::Library => self.execute(Action::SelectAll, canvas),
                (true, "a") if self.page == Page::Archive => self.execute(Action::ArchiveSelectAll, canvas),
                (true, "a") if self.page == Page::Compress && self.compress_jobs.is_empty() => self.execute(Action::CompressSelectAll, canvas),
                (true, "f") => {
                    if self.page == Page::Compress && self.compress_jobs.is_empty() {
                        self.compress_search_focus = true;
                    } else if self.page == Page::Archive {
                        self.archive_search_focus = true;
                    } else {
                        self.page = Page::Library;
                        self.search_focus = true;
                    }
                }
                (true, "z") if shift && self.page == Page::Editor => self.execute(Action::EditorRedo, canvas),
                (true, "y") if self.page == Page::Editor => self.execute(Action::EditorRedo, canvas),
                (true, "z") => {
                    if self.page == Page::Editor && !self.editor_undo.is_empty() {
                        self.execute(Action::EditorUndo, canvas);
                    } else {
                        self.execute(Action::UndoDelete, canvas);
                    }
                }
                (true, "s") if shift && self.page == Page::Editor => self.execute(Action::CutSaveNew, canvas),
                (true, "s") if self.page == Page::Editor => self.execute(Action::PromptSaveCut(true), canvas),
                (true, "r") if matches!(self.page, Page::Editor | Page::Viewer) => {
                    if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                        self.execute(Action::RenameClip(p), canvas);
                    }
                }
                (true, "m") => {
                    if matches!(self.page, Page::Editor | Page::Viewer) {
                        if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                            self.execute(Action::PromptSubfolder(vec![p]), canvas);
                        }
                    } else if self.page == Page::Library && !self.selected.is_empty() {
                        let paths: Vec<PathBuf> = self.selected.iter().cloned().collect();
                        self.execute(Action::PromptSubfolder(paths), canvas);
                    } else if self.page == Page::Archive && !self.archive_selected.is_empty() {
                        let paths: Vec<PathBuf> = self.archive_selected.iter().cloned().collect();
                        self.execute(Action::PromptSubfolder(paths), canvas);
                    }
                }
                (false, "e") if self.page == Page::Viewer => {
                    if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                        self.execute(Action::EditClip(p), canvas);
                    }
                }
                (false, "e") if self.page == Page::Editor => {
                    if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                        self.execute(Action::ViewClip(p), canvas);
                    }
                }
                (false, "q") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    if let Some(p) = self.player.as_ref().map(|p| p.path.clone()) {
                        self.execute(Action::QueueCompressToggle(p), canvas);
                    }
                }
                (false, "n") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    self.execute(if shift { Action::PrevClip } else { Action::NextClip }, canvas);
                }
                // Frame-by-frame stepping (,/. = ±1 frame, Shift+,/. or </> = ±10 frames)
                (false, ",") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    self.execute(Action::StepFrame(if shift { -10 } else { -1 }), canvas);
                }
                (false, ".") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    self.execute(Action::StepFrame(if shift { 10 } else { 1 }), canvas);
                }
                (false, "<") if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::StepFrame(-10), canvas),
                (false, ">") if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::StepFrame(10), canvas),
                // Pro NLE J / K / L shuttle scrubbing
                (false, "k") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    if let Some(ref mut pl) = self.player {
                        if pl.playing {
                            pl.set_playing(false);
                            pl.set_speed(1.0);
                        } else {
                            pl.set_speed(1.0);
                            pl.set_playing(true);
                        }
                    }
                }
                (false, "l") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    if let Some(ref mut pl) = self.player {
                        if !pl.playing || pl.speed < 0.0 {
                            pl.set_speed(1.0);
                            pl.set_playing(true);
                        } else if pl.speed < 1.9 {
                            pl.set_speed(2.0);
                        } else if pl.speed < 3.9 {
                            pl.set_speed(4.0);
                        } else {
                            pl.set_speed(4.0);
                        }
                    }
                }
                (false, "j") if matches!(self.page, Page::Viewer | Page::Editor) => {
                    if let Some(ref mut pl) = self.player {
                        if !pl.playing || pl.speed > 0.0 {
                            pl.set_speed(-1.0);
                            pl.set_playing(true);
                        } else if pl.speed > -1.9 {
                            pl.set_speed(-2.0);
                        } else {
                            pl.set_speed(-4.0);
                        }
                    }
                }
                // Mark clip start / end at current position
                (false, "i") | (false, "[") if self.page == Page::Editor => {
                    if shift {
                        self.execute(Action::JumpToTrimStart, canvas);
                    } else {
                        self.execute(Action::SetTrimStartHere, canvas);
                    }
                }
                (false, "o") | (false, "]") if self.page == Page::Editor => {
                    if shift {
                        self.execute(Action::JumpToTrimEnd, canvas);
                    } else {
                        self.execute(Action::SetTrimEndHere, canvas);
                    }
                }
                // Haruna/mpv-style Viewer speed & volume & screenshot & stats shortcuts
                (false, "[") if self.page == Page::Viewer => self.step_player_speed(-1),
                (false, "]") if self.page == Page::Viewer => self.step_player_speed(1),
                (false, "+") | (false, "=") if self.page == Page::Viewer => {
                    let cur = self.player.as_ref().map_or(self.settings.volume as f32 / 100.0, |p| p.volume);
                    self.set_player_volume(cur + 0.05, true);
                }
                (false, "-") if self.page == Page::Viewer => {
                    let cur = self.player.as_ref().map_or(self.settings.volume as f32 / 100.0, |p| p.volume);
                    self.set_player_volume(cur - 0.05, true);
                }
                (false, "s") if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::Screenshot, canvas),
                (false, "i") if shift && self.page == Page::Viewer => self.execute(Action::ToggleStats, canvas),
                (false, "b") if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::ToggleLoopSelection, canvas),
                (false, "p") if self.page == Page::Editor => self.execute(Action::PreviewTrim, canvas),
                (false, "r") if self.page == Page::Editor => self.execute(Action::ResetTrim, canvas),
                (false, "m") if matches!(self.page, Page::Viewer | Page::Editor) => self.execute(Action::ToggleMute, canvas),
                // Timeline zoom (+ / - / \)
                (false, "+") | (false, "=") if self.page == Page::Editor => self.execute(Action::ZoomTimeline(1.5), canvas),
                (false, "-") if self.page == Page::Editor => self.execute(Action::ZoomTimeline(1.0 / 1.5), canvas),
                (false, "\\") if self.page == Page::Editor => self.execute(Action::ResetZoom, canvas),
                (false, "?") | (false, "/") if self.page == Page::Editor => self.execute(Action::ToggleShortcuts, canvas),
                // Number keys 0-9 jump to 0%..90% of video duration
                (false, d) if matches!(self.page, Page::Viewer | Page::Editor) && d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
                    let pct = (d.as_bytes()[0] - b'0') as f64 / 10.0;
                    if let Some(ref mut pl) = self.player {
                        let target = pl.duration * pct;
                        let dur = pl.duration;
                        pl.seek(target);
                        if self.page == Page::Editor {
                            self.editor_ensure_visible(target, dur);
                        }
                    }
                }
                (false, "f") if self.page == Page::Viewer => self.execute(Action::ToggleFullscreen, canvas),
                _ => {}
            },
            _ => {}
        }
    }
}

impl Drop for UiState {
    fn drop(&mut self) {
        self.watch_quit.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn fmt_len(s: u32) -> String {
    if s < 60 { format!("{s} s") }
    else if s % 60 == 0 { format!("{} min", s / 60) }
    else { format!("{}:{:02}", s / 60, s % 60) }
}

fn winit_key_to_vk(k: &WKey) -> Option<u32> {
    match k {
        WKey::Named(NamedKey::F1) => Some(0x70),
        WKey::Named(NamedKey::F2) => Some(0x71),
        WKey::Named(NamedKey::F3) => Some(0x72),
        WKey::Named(NamedKey::F4) => Some(0x73),
        WKey::Named(NamedKey::F5) => Some(0x74),
        WKey::Named(NamedKey::F6) => Some(0x75),
        WKey::Named(NamedKey::F7) => Some(0x76),
        WKey::Named(NamedKey::F8) => Some(0x77),
        WKey::Named(NamedKey::F9) => Some(0x78),
        WKey::Named(NamedKey::F10) => Some(0x79),
        WKey::Named(NamedKey::F11) => Some(0x7a),
        WKey::Named(NamedKey::F12) => Some(0x7b),
        WKey::Character(s) => {
            let b = s.as_bytes().first().copied()?.to_ascii_uppercase();
            if b.is_ascii_alphanumeric() { Some(b as u32) } else { None }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- Winit Application Runner + GPU Presenter

struct GlPresenter {
    ptr: *mut media::OcGlOpaque,
}

impl GlPresenter {
    fn create(win: &Window, w: u32, h: u32) -> Option<Self> {
        use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
        let dh = win.display_handle().ok()?.as_raw();
        let wh = win.window_handle().ok()?.as_raw();
        let ptr = match (dh, wh) {
            (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w_h)) => unsafe {
                media::oc_gl_create_wayland(d.display.as_ptr(), w_h.surface.as_ptr(), w.max(1) as libc::c_int, h.max(1) as libc::c_int)
            },
            (RawDisplayHandle::Xlib(d), RawWindowHandle::Xlib(w_h)) => unsafe {
                let Some(dpy) = d.display else { return None };
                media::oc_gl_create_x11(dpy.as_ptr(), w_h.window, w.max(1) as libc::c_int, h.max(1) as libc::c_int)
            },
            _ => std::ptr::null_mut(),
        };
        if ptr.is_null() { None } else { Some(GlPresenter { ptr }) }
    }

    fn raw(&self) -> *mut media::OcGlOpaque {
        self.ptr
    }

    fn resize(&self, w: u32, h: u32) {
        unsafe { media::oc_gl_resize(self.ptr, w.max(1) as libc::c_int, h.max(1) as libc::c_int) };
    }

    fn upload_ui(&self, canvas: &Canvas) {
        let data = canvas.pm.data();
        unsafe { media::oc_gl_upload_ui(self.ptr, data.as_ptr(), canvas.pm.width(), canvas.pm.height()) };
    }

    fn upload_ui_region(&self, canvas: &Canvas, y_start: u32, y_h: u32) {
        let data = canvas.pm.data();
        unsafe {
            media::oc_gl_upload_ui_region(
                self.ptr,
                data.as_ptr(),
                canvas.pm.width(),
                canvas.pm.height(),
                y_start,
                y_h,
            );
        }
    }

    fn clear_video(&self) {
        unsafe { media::oc_gl_clear_video(self.ptr) };
    }

    fn present(&self, has_video: bool, dst: R, rad: f32, scale: f32) {
        unsafe {
            media::oc_gl_present(
                self.ptr,
                has_video as libc::c_int,
                dst.x * scale,
                dst.y * scale,
                dst.w * scale,
                dst.h * scale,
                rad * scale,
            );
        }
    }
}

impl Drop for GlPresenter {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { media::oc_gl_destroy(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

struct UiApp {
    state: UiState,
    // Declare GPU/softbuffer surfaces BEFORE `window` so they always drop before the native window handle!
    gl: Option<GlPresenter>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    window: Option<Arc<Window>>,
    surf_size: (u32, u32),
    canvas: Canvas,
    dirty: bool,
    bar_only_dirty: bool,
    video_dirty: bool,
    last_redraw: Instant,
    last_ui_draw: Instant,
    fps_frames: u32,
    fps_tick: Instant,
    cursor_hidden: bool,
}

impl Drop for UiApp {
    fn drop(&mut self) {
        // Strictly free libmpv's OpenGL render context while EGL is still alive and current!
        self.state.close_player();
        self.state.gl_raw = None;
    }
}

impl ApplicationHandler<UiWake> for UiApp {
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UiWake) {
        match event {
            UiWake::VideoFrame => {
                self.video_dirty = true;
                if let Some(ref w) = self.window {
                    w.request_redraw();
                }
            }
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Detect primary monitor dimensions so Auto UI scale & initial window size feel right on 3440x1440 / 4K
        if let Some(mon) = event_loop.primary_monitor().or_else(|| event_loop.available_monitors().next()) {
            let ms = mon.size();
            self.state.mon_size = (ms.width, ms.height);
            self.state.os_scale = mon.scale_factor() as f32;
        }
        let eff = self.state.effective_scale();
        let init_w = (WIN.0 * (eff / self.state.os_scale)).min(self.state.mon_size.0 as f32 / self.state.os_scale * 0.86);
        let init_h = (WIN.1 * (eff / self.state.os_scale)).min(self.state.mon_size.1 as f32 / self.state.os_scale * 0.86);

        let mut attrs = Window::default_attributes()
            .with_title("Quantize")
            .with_inner_size(LogicalSize::new(init_w.max(MIN.0), init_h.max(MIN.1)))
            .with_min_inner_size(LogicalSize::new(880.0, 560.0));
        attrs = WindowAttributesExtWayland::with_name(attrs, "quantize", "quantize");
        attrs = WindowAttributesExtX11::with_name(attrs, "quantize", "quantize");
        if let Some(ref logo) = self.state.logo {
            if let Ok(ic) = Icon::from_rgba(logo.px.to_vec(), logo.w, logo.h) {
                attrs = attrs.with_window_icon(Some(ic));
            }
        }
        let win = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let sz = win.inner_size();
        self.state.os_scale = win.scale_factor() as f32;
        if let Some(mon) = win.current_monitor() {
            let ms = mon.size();
            self.state.mon_size = (ms.width, ms.height);
        }
        self.state.phys_w = sz.width.max(1);
        self.state.phys_h = sz.height.max(1);
        let sc = self.state.effective_scale();
        self.state.scale = sc;
        self.state.w = self.state.phys_w as f32 / sc;
        self.state.h = self.state.phys_h as f32 / sc;
        self.canvas.resize(self.state.phys_w, self.state.phys_h, sc);

        // Prefer native EGL + Desktop OpenGL 3.3 Core (with GLES3 fallback) for zero-copy libmpv rendering
        if let Some(gl) = GlPresenter::create(&win, self.state.phys_w, self.state.phys_h) {
            let api = if unsafe { media::oc_gl_is_gles(gl.raw()) } != 0 { "OpenGL ES 3.0" } else { "Desktop OpenGL 3.3 Core" };
            crate::log::note(&format!("UI presenter: EGL/{api} zero-copy libmpv GPU compositor"));
            self.state.gl_raw = Some(gl.raw());
            self.gl = Some(gl);
            self.state.gpu_video = true;
            self.surface = None;
        } else {
            crate::log::note("UI presenter: softbuffer CPU fallback");
            let ctx = softbuffer::Context::new(win.clone()).expect("softbuffer context");
            let surf = softbuffer::Surface::new(&ctx, win.clone()).expect("softbuffer surface");
            self.surface = Some(surf);
            self.state.gl_raw = None;
            self.state.gpu_video = false;
        }
        self.window = Some(win);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                // If an export, background cut queue, or batch compression is in progress, hide instead of killing mid-write
                if self.state.exporting.is_some()
                    || self.state.compress_running
                    || self.state.cut_in_flight.is_some()
                    || !self.state.cut_pending.is_empty()
                {
                    if let Some(ref w) = self.window { w.set_visible(false); }
                } else {
                    self.state.stop_paste_queue();
                    self.state.close_player();
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(sz) => {
                if let Some(ref w) = self.window {
                    self.state.os_scale = w.scale_factor() as f32;
                    if let Some(mon) = w.current_monitor() {
                        let ms = mon.size();
                        self.state.mon_size = (ms.width, ms.height);
                    }
                    self.state.phys_w = sz.width.max(1);
                    self.state.phys_h = sz.height.max(1);
                    let sc = self.state.effective_scale();
                    self.state.scale = sc;
                    self.state.w = self.state.phys_w as f32 / sc;
                    self.state.h = self.state.phys_h as f32 / sc;
                    self.state.mo.snap = true;
                    self.canvas.resize(self.state.phys_w, self.state.phys_h, sc);
                    if let Some(ref gl) = self.gl {
                        gl.resize(self.state.phys_w, self.state.phys_h);
                    }
                    self.dirty = true;
                    w.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.state.os_scale = scale_factor as f32;
                self.state.scale_dirty = true;
                self.dirty = true;
                if let Some(ref w) = self.window { w.request_redraw(); }
            }
            WindowEvent::Focused(focused) => {
                self.state.window_focused = focused;
                if focused {
                    self.state.poke_watcher();
                    self.dirty = true;
                }
            }
            WindowEvent::ModifiersChanged(m) => self.state.mods = m.state(),
            WindowEvent::CursorLeft { .. } => {
                self.state.mouse = (-1.0, -1.0);
                if self.state.dragging.is_none() {
                    self.state.pressed = None;
                }
                self.dirty = true;
                if let Some(ref w) = self.window {
                    w.set_cursor(CursorIcon::Default);
                    w.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (mx, my) = (position.x as f32 / self.state.scale, position.y as f32 / self.state.scale);
                let moved = (mx - self.state.mouse.0).abs() > 0.5 || (my - self.state.mouse.1).abs() > 0.5;
                self.state.mouse = (mx, my);
                if moved {
                    let was_hidden = self.cursor_hidden;
                    self.state.last_mouse_move = Instant::now();
                    if was_hidden {
                        self.cursor_hidden = false;
                        if let Some(ref w) = self.window { w.set_cursor_visible(true); }
                        self.dirty = true;
                    }
                }
                if self.state.dragging.is_some() {
                    self.state.apply_drag(mx, my, &self.canvas);
                    self.dirty = true;
                } else {
                    // Only redraw on hover when the hovered hit target changed or moving across a video seekbar/timeline
                    let cur_hit = self.state.hits.iter().rposition(|h| h.rect.has(mx, my));
                    let on_timeline = matches!(self.state.page, Page::Editor | Page::Viewer) && self.state.track.grow(4.0).has(mx, my);
                    if cur_hit != self.state.last_hover_idx || on_timeline {
                        self.state.last_hover_idx = cur_hit;
                        self.dirty = true;
                    }
                }
                if self.dirty && self.last_redraw.elapsed() >= Duration::from_millis(4) {
                    if let Some(ref w) = self.window { w.request_redraw(); }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (-x * 88.0, -y * 88.0),
                    MouseScrollDelta::PixelDelta(p) => (-(p.x as f32) / self.state.scale * 1.4, -(p.y as f32) / self.state.scale * 1.4),
                };
                if let Some(prompt) = self.state.subfolder_prompt.as_mut() {
                    prompt.scroll = (prompt.scroll + dy).clamp(0.0, prompt.max_scroll);
                } else if let Some(m) = self.state.menu.as_mut() {
                    // The wheel moves the list, not the page below it.
                    m.scroll = (m.scroll + dy).clamp(0.0, m.max_scroll);
                } else { match self.state.page {
                    Page::Library => {
                        self.state.lib_scroll_target = (self.state.lib_scroll_target + dy).clamp(0.0, self.state.lib_max_scroll);
                    }
                    Page::Archive => {
                        self.state.archive_scroll_target = (self.state.archive_scroll_target + dy).clamp(0.0, self.state.archive_max_scroll);
                    }
                    Page::Settings | Page::Values => {
                        self.state.set_scroll_target = (self.state.set_scroll_target + dy).clamp(0.0, self.state.set_max_scroll);
                    }
                    Page::Compress => {
                        self.state.compress_scroll_target = (self.state.compress_scroll_target + dy).clamp(0.0, self.state.compress_max_scroll);
                    }
                    Page::Editor => {
                        let (mx, my) = self.state.mouse;
                        if self.state.editor_sidebar_rect.has(mx, my) {
                            self.state.editor_sidebar_target = (self.state.editor_sidebar_target + dy).clamp(0.0, self.state.editor_sidebar_max);
                        } else if self.state.track.grow(10.0).has(mx, my) || self.state.editor_pan_bar.grow(8.0).has(mx, my) {
                            if let Some(dur) = self.state.player.as_ref().map(|p| p.duration) {
                                if self.state.mods.shift_key() || dx.abs() > dy.abs() {
                                    // Horizontal pan along zoomed timeline
                                    let (vs, ve) = self.state.editor_view_window(dur);
                                    let span = (ve - vs).max(0.1);
                                    let shift_px = if dx.abs() > dy.abs() { dx } else { dy };
                                    let dt = (shift_px as f64 / self.state.track.w.max(1.0) as f64) * span * 1.4;
                                    self.state.editor_view_start = (self.state.editor_view_start + dt).clamp(0.0, (dur - span).max(0.0));
                                } else if dy.abs() > 0.1 {
                                    // Smooth wheel zoom anchored to mouse cursor position on timeline
                                    let anchor = self.state.editor_x_to_time(self.state.track, mx, dur);
                                    let factor = if dy < 0.0 { 1.28 } else { 1.0 / 1.28 };
                                    self.state.editor_zoom_around(factor, anchor);
                                }
                            }
                        } else if dy.abs() > 0.1 {
                            // Mouse wheel over preview steps frame-by-frame (or ±1s with Shift)
                            if self.state.mods.shift_key() {
                                self.state.execute(Action::StepSec(if dy < 0.0 { 1.0 } else { -1.0 }), &self.canvas);
                            } else {
                                self.state.execute(Action::StepFrame(if dy < 0.0 { 1 } else { -1 }), &self.canvas);
                            }
                        }
                    }
                    Page::Viewer => {
                        if dy.abs() > 0.1 {
                            if self.state.mods.control_key() {
                                self.state.execute(Action::StepFrame(if dy < 0.0 { 1 } else { -1 }), &self.canvas);
                            } else if self.state.mods.shift_key() {
                                self.state.execute(Action::StepSec(if dy < 0.0 { 5.0 } else { -5.0 }), &self.canvas);
                            } else {
                                // Haruna-style mouse wheel over video adjusts volume smoothly!
                                let cur = self.state.player.as_ref().map_or(self.state.settings.volume as f32 / 100.0, |p| p.volume);
                                let step = if dy < 0.0 { 0.05 } else { -0.05 };
                                self.state.set_player_volume(cur + step, true);
                            }
                        }
                    }
                } }
                self.dirty = true;
                if let Some(ref w) = self.window { w.request_redraw(); }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // Capture Mouse 3/4/5 if listening for a hotkey binding!
                if state == ElementState::Pressed && self.state.listening_key.is_some() {
                    let vk = match button {
                        MouseButton::Middle => Some(4),
                        MouseButton::Back => Some(5),
                        MouseButton::Forward => Some(6),
                        _ => None,
                    };
                    if let Some(vk) = vk {
                        let mut m = 0u32;
                        if self.state.mods.alt_key() { m |= 1; }
                        if self.state.mods.control_key() { m |= 2; }
                        if self.state.mods.shift_key() { m |= 4; }
                        if self.state.mods.super_key() { m |= 8; }
                        match self.state.listening_key.take().unwrap() {
                            Some(i) => self.state.settings.set_key(i, vk, m),
                            None => { self.state.settings.record_vk = vk; self.state.settings.record_mods = m; }
                        }
                        self.state.save_settings();
                        if let Some(ref w) = self.window { w.request_redraw(); }
                        return;
                    }
                }
                if button == MouseButton::Left {
                    let (mx, my) = self.state.mouse;
                    if state == ElementState::Pressed {
                        self.state.search_focus = false;
                        self.state.archive_search_focus = false;
                        self.state.compress_search_focus = false;
                        self.state.commit_edit();
                        // Check topmost matching hit rect
                        let mut hit = self.state.hits.iter().rev().find(|h| h.rect.has(mx, my)).map(|h| (h.rect, h.action.clone()));
                        let same_rename_hit = match (&self.state.renaming, &hit) {
                            (Some(ren), Some((_, Action::RenameTitle(p))))
                            | (Some(ren), Some((_, Action::RenameClip(p)))) => &ren.path == p,
                            _ => false,
                        };
                        if !same_rename_hit {
                            if let Some((old, new)) = self.state.commit_rename() {
                                if let Some((_, ref mut act)) = hit {
                                    remap_action_path(act, &old, &new);
                                }
                            }
                        }
                        if let Some((rect, act)) = hit {
                            if let Action::RenameTitle(p) = act {
                                let text_r = r(rect.x + 4.0, rect.y + 1.0, (rect.w - 8.0).max(1.0), 20.0);
                                if self.state.begin_title_click(p.clone(), text_r, mx, my, &self.canvas) {
                                    self.state.dragging = Some(Action::RenameTitle(p));
                                }
                            } else if let Action::SaveCutInput = act {
                                let text_r = r(rect.x + 8.0, rect.y + (rect.h - 20.0) * 0.5, (rect.w - 16.0).max(1.0), 20.0);
                                let shift = self.state.mods.shift_key();
                                if let Some(ref mut prompt) = self.state.save_cut_prompt {
                                    if UiState::begin_rename_state_click(&mut prompt.input, text_r, mx, my, shift, &self.canvas) {
                                        self.state.dragging = Some(Action::SaveCutInput);
                                    }
                                }
                            } else if let Action::SubfolderInput = act {
                                let text_r = r(rect.x + 8.0, rect.y + (rect.h - 20.0) * 0.5, (rect.w - 16.0).max(1.0), 20.0);
                                let shift = self.state.mods.shift_key();
                                if let Some(ref mut prompt) = self.state.subfolder_prompt {
                                    if UiState::begin_rename_state_click(&mut prompt.input, text_r, mx, my, shift, &self.canvas) {
                                        self.state.dragging = Some(Action::SubfolderInput);
                                    }
                                }
                            } else if matches!(
                                act,
                                Action::SeekBar
                                    | Action::VolumeSlider
                                    | Action::DragTrimA
                                    | Action::DragTrimB
                                    | Action::DragTrimRegion
                                    | Action::DragTimelinePan
                                    | Action::DragGain
                                    | Action::MasterGainSlider
                                    | Action::PartGainSlider(_)
                                    | Action::QualitySlider
                                    | Action::MicVolSlider
                                    | Action::KeyLengthSlider(_)
                                    | Action::ScrollBarLib
                                    | Action::ScrollBarArchive
                                    | Action::ScrollBarSet
                                    | Action::ScrollBarCompress
                                    | Action::ScrollBarEditorSide
                            ) {
                                if matches!(act, Action::VolumeSlider | Action::MasterGainSlider | Action::PartGainSlider(_) | Action::QualitySlider | Action::MicVolSlider | Action::KeyLengthSlider(_)) {
                                    // Convert padded hit rect back to visual bar bounds
                                    self.state.drag_bar = r(rect.x + 6.0, rect.y + 6.0, (rect.w - 12.0).max(1.0), (rect.h - 12.0).max(1.0));
                                } else if matches!(act, Action::ScrollBarLib | Action::ScrollBarArchive | Action::ScrollBarSet | Action::ScrollBarCompress | Action::ScrollBarEditorSide) {
                                    self.state.drag_bar = rect;
                                } else if matches!(act, Action::DragTimelinePan) {
                                    self.state.drag_bar = self.state.editor_pan_bar;
                                } else {
                                    self.state.drag_bar = self.state.track;
                                }
                                // Capture drag anchors & playback state so handles never jump on grab and playback never fights drags
                                self.state.drag_anchor_mx = mx;
                                self.state.drag_anchor_a = self.state.trim_a;
                                self.state.drag_anchor_b = self.state.trim_b;
                                self.state.drag_anchor_view = self.state.editor_view_start;
                                if matches!(act, Action::SeekBar | Action::DragTrimA | Action::DragTrimB | Action::DragTrimRegion) {
                                    if let Some((dur, was_playing)) = self.state.player.as_ref().map(|p| (p.duration, p.playing)) {
                                        self.state.drag_was_playing = was_playing;
                                        let click_t = if self.state.page == Page::Editor {
                                            self.state.editor_x_to_time(self.state.track, mx, dur)
                                        } else {
                                            ((mx - self.state.track.x) / self.state.track.w.max(1.0)).clamp(0.0, 1.0) as f64 * dur
                                        };
                                        self.state.drag_anchor_t = match act {
                                            Action::DragTrimA => click_t - self.state.trim_a,
                                            Action::DragTrimB => click_t - self.state.trim_b,
                                            _ => click_t,
                                        };
                                    }
                                }
                                self.state.dragging = Some(act);
                                self.state.apply_drag(mx, my, &self.canvas);
                            } else {
                                // Record pressed button for tactile feedback; trigger on release inside bounds
                                self.state.pressed = Some((rect, act));
                            }
                        }
                    } else {
                        if let Some(d) = self.state.dragging.take() {
                            if matches!(d, Action::VolumeSlider | Action::QualitySlider | Action::MicVolSlider | Action::KeyLengthSlider(_)) {
                                self.state.save_settings();
                            } else if matches!(d, Action::PartGainSlider(_) | Action::MasterGainSlider | Action::DragGain) {
                                if let Some(ref mut pl) = self.state.player {
                                    pl.flush_af();
                                }
                            } else if matches!(d, Action::DragTrimA | Action::DragTrimB | Action::DragTrimRegion) {
                                if (self.state.trim_a - self.state.drag_anchor_a).abs() > 0.002
                                    || (self.state.trim_b - self.state.drag_anchor_b).abs() > 0.002
                                {
                                    let (oa, ob) = (self.state.drag_anchor_a, self.state.drag_anchor_b);
                                    self.state.editor_push_undo(oa, ob);
                                }
                                if let Some(ref mut pl) = self.state.player {
                                    let t = pl.pos;
                                    pl.seek(t);
                                }
                            } else if matches!(d, Action::SeekBar) {
                                if let Some(ref mut pl) = self.state.player {
                                    let t = pl.pos;
                                    pl.seek(t);
                                    if self.state.drag_was_playing {
                                        pl.set_playing(true);
                                    }
                                }
                            }
                        } else if let Some((rect, act)) = self.state.pressed.take() {
                            // Forgiving 6px release margin so fast clicks never miss
                            if rect.grow(6.0).has(mx, my) {
                                self.state.execute(act, &self.canvas);
                            }
                        }
                    }
                    self.dirty = true;
                    if let Some(ref w) = self.window { w.request_redraw(); }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.state.handle_key(&event, &self.canvas);
                self.dirty = true;
                if let Some(ref w) = self.window { w.request_redraw(); }
            }
            WindowEvent::RedrawRequested => {
                let full_ui = self.dirty
                    || self.state.scale_dirty
                    || self.state.mo.busy
                    || self.gl.is_none()
                    || self.state.video_rect.is_none()
                    || !matches!(self.state.page, Page::Viewer | Page::Editor)
                    || self.state.player_osd.is_some()
                    || self.state.player_stats_open
                    || self.state.mixer_open
                    || self.state.editor_shortcuts_open
                    || self.state.renaming.is_some()
                    || self.state.save_cut_prompt.is_some()
                    || self.state.subfolder_prompt.is_some()
                    || (self.state.daemon_state == 2 && self.state.film_ms > 0);
                let ui_needed = full_ui || self.bar_only_dirty;
                self.dirty = false;
                self.bar_only_dirty = false;
                self.video_dirty = false;
                self.last_redraw = Instant::now();

                if self.state.scale_dirty {
                    self.state.scale_dirty = false;
                    let sc = self.state.effective_scale();
                    self.state.scale = sc;
                    self.state.w = self.state.phys_w as f32 / sc;
                    self.state.h = self.state.phys_h as f32 / sc;
                    self.state.mo.snap = true;
                    self.canvas.resize(self.state.phys_w, self.state.phys_h, sc);
                }

                if ui_needed {
                    self.state.draw(&mut self.canvas);
                    self.state.mo.snap = false;
                    self.last_ui_draw = Instant::now();
                    if let Some(ref w) = self.window {
                        w.set_cursor(self.state.cursor);
                    }
                    if let Some(fs) = self.state.need_fullscreen.take() {
                        if let Some(ref w) = self.window {
                            w.set_fullscreen(fs.then_some(Fullscreen::Borderless(None)));
                            if !fs && self.cursor_hidden {
                                self.cursor_hidden = false;
                                w.set_cursor_visible(true);
                            }
                        }
                    }
                }

                if let Some(ref gl) = self.gl {
                    if let Some(ref win) = self.window {
                        let sz = win.inner_size();
                        if sz.width > 0 && sz.height > 0 {
                            gl.resize(sz.width, sz.height);
                        }
                    }
                    if ui_needed {
                        if !full_ui && self.state.track.y > 40.0 {
                            // Only upload the bottom seekbar/timeline/controls band (6-12x less PCIe traffic!)
                            let y0 = ((self.state.track.y - 16.0).max(0.0) * self.state.scale).floor() as u32;
                            let h_rem = self.canvas.pm.height().saturating_sub(y0);
                            gl.upload_ui_region(&self.canvas, y0, h_rem);
                        } else {
                            gl.upload_ui(&self.canvas);
                        }
                    }
                    if let (Some((dst, rad)), Some(ref mut pl)) = (self.state.video_rect, &mut self.state.player) {
                        let vid_w = (dst.w * self.state.scale).round().max(2.0) as u32;
                        let vid_h = (dst.h * self.state.scale).round().max(2.0) as u32;
                        let rendered_new = pl.render_to_gl(gl.raw(), vid_w, vid_h, false);
                        gl.present(true, dst, rad, self.state.scale);
                        if rendered_new {
                            pl.report_swap();
                            self.fps_frames += 1;
                            let el = self.fps_tick.elapsed().as_secs_f32();
                            if el >= 0.5 {
                                self.state.present_fps = self.fps_frames as f32 / el;
                                self.fps_frames = 0;
                                self.fps_tick = Instant::now();
                            }
                        }
                    } else {
                        gl.clear_video();
                        gl.present(false, R::default(), 0.0, 1.0);
                    }
                } else if let (Some(ref mut surf), Some(ref win)) = (&mut self.surface, &self.window) {
                    let sz = win.inner_size();
                    if let (Some(nw), Some(nh)) = (NonZeroU32::new(sz.width), NonZeroU32::new(sz.height)) {
                        if self.surf_size != (sz.width, sz.height) {
                            let _ = surf.resize(nw, nh);
                            self.surf_size = (sz.width, sz.height);
                        }
                        if let Ok(mut buf) = surf.buffer_mut() {
                            self.canvas.blit_to_xrgb(&mut buf);
                            let _ = buf.present();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.state.poll_worker() {
            self.dirty = true;
        }
        if self.state.last_ipc.elapsed() >= Duration::from_millis(750) {
            self.state.poll_daemon();
        }
        let mut video_playing = false;
        let mut video_seeking = false;
        if let Some(ref mut pl) = self.state.player {
            video_playing = pl.playing;
            video_seeking = pl.is_seeking() || pl.has_pending_scrub();
            let (pos_changed, frame_changed) = pl.tick_detail();
            if frame_changed {
                self.video_dirty = true;
                // When paused/scrubbing/stepping or using softbuffer fallback, keep UI timecode/canvas in sync immediately
                if !video_playing || !self.state.gpu_video {
                    self.dirty = true;
                }
            }
            // Throttle passive playhead/timecode UI redraws to ~30Hz while video presents at full native 60-240Hz!
            if pos_changed && self.last_ui_draw.elapsed() >= Duration::from_millis(33) {
                self.bar_only_dirty = true;
            }
            if pl.poll_hover_preview() {
                self.dirty = true;
            }
        }
        // Fullscreen auto-hide controls & mouse cursor after 2.2s idle while playing (Haruna cinema mode)
        if self.state.fullscreen && self.state.page == Page::Viewer {
            let want_hide = !self.state.fullscreen_hud_visible(video_playing);
            if want_hide != self.cursor_hidden {
                self.cursor_hidden = want_hide;
                if let Some(ref w) = self.window {
                    w.set_cursor_visible(!want_hide);
                }
                self.dirty = true;
            }
        } else if self.cursor_hidden {
            self.cursor_hidden = false;
            if let Some(ref w) = self.window {
                w.set_cursor_visible(true);
            }
        }
        if self.state.mo.busy || self.state.scale_dirty {
            self.dirty = true;
        }
        // Keep transient OSD pill alive until it finishes fading out
        if let Some((_, at)) = self.state.player_osd {
            if at.elapsed() >= Duration::from_millis(900) {
                self.dirty = true;
            }
        }

        let want_redraw = self.dirty || self.bar_only_dirty || self.video_dirty;
        let min_gap_us = if self.video_dirty || video_seeking { 1_000 } else { 4_000 };
        if want_redraw && self.last_redraw.elapsed() >= Duration::from_micros(min_gap_us) {
            if let Some(ref w) = self.window { w.request_redraw(); }
        }
        let wait_ms = if video_seeking {
            2
        } else if video_playing {
            // libmpv wakes the event loop reactively on every new video frame via EventLoopProxy;
            // keep a lightweight timer solely for smooth playhead timecode & stats updates.
            16
        } else if want_redraw || self.state.mo.busy || self.state.dragging.is_some() {
            8
        } else {
            100
        };
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(wait_ms)));
    }
}

pub fn run(updated: bool) {
    app::ensure_desktop_integration();
    let event_loop = EventLoop::<UiWake>::with_user_event().build().expect("winit event loop");
    let proxy = event_loop.create_proxy();
    let still = !animations_enabled();
    let mut state = UiState::new(updated, still);
    state.wake_proxy = Some(proxy);
    let mut app = UiApp {
        state,
        gl: None,
        surface: None,
        window: None,
        surf_size: (0, 0),
        canvas: Canvas::new(WIN.0 as u32, WIN.1 as u32, 1.0),
        dirty: true,
        bar_only_dirty: false,
        video_dirty: false,
        last_redraw: Instant::now() - Duration::from_secs(1),
        last_ui_draw: Instant::now() - Duration::from_secs(1),
        fps_frames: 0,
        fps_tick: Instant::now(),
        cursor_hidden: false,
    };
    let _ = event_loop.run_app(&mut app);
}

/// Headless PNG renderer of all UI views (`quantize --shots <output> <clips>`).
pub fn shots(out_dir: &Path, clips_dir: &Path) {
    let _ = std::fs::create_dir_all(out_dir);
    let mut st = UiState::new(false, true);
    st.settings.folder = clips_dir.to_path_buf();
    st.daemon_state = 2;
    st.filled_ms = 30_000;
    st.stats_text = "game=Counter-Strike 2\nscreen=DP-1\nsource=3440x1440@240\nvideo=2580x1080@60\nencoder=NVIDIA NVENC H.264\nconversion=PipeWire DMA-BUF -> Vulkan Compute\nlimit=16400000\nms=45000\nframes=2700\nlate=0\nimages=1200\nencoded=1201\nbytes=42000000\nring=28000000\nram=28000000\ndisk=0\nlost=0\nsound=620000\ntracks=3\ndev0=Same as system\ndev1=None\nopens=1\njumps=0\nsaved_ms=48\nsaved_bytes=14000000\n".into();
    st.rescan();

    // Synchronously generate thumbnails for up to 6 clips
    for c in st.clips.clone().into_iter().take(6) {
        if let (Some(img), dur) = media::thumb(&c.path, 360) {
            st.thumbs.insert(c.path.clone(), img);
            if let Some(d) = dur {
                if let Some(x) = st.clips.iter_mut().find(|x| x.path == c.path) {
                    x.len = Some(d);
                }
            }
        }
    }

    // Another window: QUANTIZE_SHOTS=3440x1440@1.5
    let size = std::env::var("QUANTIZE_SHOTS").ok().and_then(|v| {
        let (wh, k) = v.split_once('@').unwrap_or((&v, "1"));
        let (w, h) = wh.split_once('x')?;
        Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?, k.parse::<f32>().ok()?))
    });
    let (pw, ph, k) = size.unwrap_or((WIN.0 as u32, WIN.1 as u32, 1.0));
    st.resize(pw, ph, k);
    let mut canvas = Canvas::new(pw, ph, k);
    // 1. Library
    st.page = Page::Library;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("library.png"));

    // 2. Viewer & 3. Editor (if at least 1 clip exists)
    if let Some(first) = st.clips.first().map(|c| c.path.clone()) {
        st.open_clip(first.clone(), false);
        if let Some(ref mut pl) = st.player { pl.set_playing(false); }
        st.page = Page::Viewer;
        st.draw(&mut canvas);
        let _ = canvas.save_png(&out_dir.join("viewer.png"));

        st.page = Page::Editor;
        let dur = st.player.as_ref().map_or(5.0, |p| p.duration);
        st.trim_a = dur * 0.15;
        st.trim_b = dur * 0.85;
        st.waveform = media::waveform(&first, WAVEFORM_BINS);
        st.strip = media::strip(&first, 160, STRIP);
        st.mixer_open = false;
        st.draw(&mut canvas);
        let _ = canvas.save_png(&out_dir.join("editor.png"));
        st.mixer_open = true;
        st.draw(&mut canvas);
        let _ = canvas.save_png(&out_dir.join("editor-mixer.png"));
        st.mixer_open = false;
        st.player = None;
    }

    // 4. Settings, each section, and the other place of the tabs
    st.page = Page::Settings;
    for (sec, _, _) in SECTIONS {
        st.section = sec;
        st.draw(&mut canvas);
        let _ = canvas.save_png(&out_dir.join(format!("settings-{}.png", format!("{sec:?}").to_lowercase())));
    }
    // 4a. The replay waits for a game
    st.section = Section::Games;
    st.settings.on_game = true;
    st.daemon_state = WAITING;
    let playing = std::mem::replace(&mut st.stats_text, "game=\n".into());
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("settings-games-waiting.png"));
    st.stats_text = playing;
    st.daemon_state = 2;
    st.settings.on_game = false;

    st.section = Section::Video;
    st.settings.sidebar = !st.settings.sidebar;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("settings-other-tabs.png"));
    st.settings.sidebar = !st.settings.sidebar;

    // 4b. Own tracks, and the list for one of them
    st.section = Section::Audio;
    st.settings.audio_tracks = 4;
    st.menu = Some(OpenMenu { menu: Menu::Track(1), anchor: None, bounds: R::default(), scroll: 0.0, max_scroll: 0.0 });
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("settings-custom-tracks.png"));
    st.menu = None;
    st.settings.audio_tracks = 0;

    // 5. Compress page (selection view & active batch progress view)
    st.page = Page::Compress;
    if let Some(first) = st.clips.first() {
        st.compress_selected.insert(first.path.clone());
    }
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("compress.png"));
    st.compress_selected.clear();

    // 5a. Compress batch progress + 1-by-1 Discord sharing view
    st.compress_jobs = vec![
        CompressJob {
            src: PathBuf::from("/tmp/raw1.mp4"),
            name: "Counter-Strike 2 2026-12-29 21-10-04".into(),
            kind: media::ClipKind::Raw,
            game: Some("Counter-Strike 2".into()),
            src_bytes: 34_500_000,
            dur: Some(30.0),
            status: JobStatus::Done { out: PathBuf::from("/tmp/Compressed/raw1.mp4"), bytes: 8_900_000, copied: true, archived: false },
        },
        CompressJob {
            src: PathBuf::from("/tmp/cut1.mp4"),
            name: "Valorant Ace (cut)".into(),
            kind: media::ClipKind::Cut,
            game: Some("Valorant".into()),
            src_bytes: 19_200_000,
            dur: Some(14.0),
            status: JobStatus::Running { frac: 0.64, speed_x: 3.2, eta_s: Some(4) },
        },
        CompressJob {
            src: PathBuf::from("/tmp/raw2.mp4"),
            name: "Apex Legends Clutch".into(),
            kind: media::ClipKind::Raw,
            game: Some("Apex Legends".into()),
            src_bytes: 42_100_000,
            dur: Some(45.0),
            status: JobStatus::Pending,
        },
    ];
    st.compress_running = true;
    st.compress_started = Some(Instant::now() - Duration::from_secs(9));
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("compress-running.png"));
    st.compress_running = false;
    st.compress_jobs[1].status = JobStatus::Done { out: PathBuf::from("/tmp/Compressed/cut1.mp4"), bytes: 7_400_000, copied: false, archived: false };
    st.compress_jobs[2].status = JobStatus::Done { out: PathBuf::from("/tmp/Compressed/raw2.mp4"), bytes: 9_600_000, copied: false, archived: false };
    st.paste_queue = vec![
        PathBuf::from("/tmp/Compressed/raw1.mp4"),
        PathBuf::from("/tmp/Compressed/cut1.mp4"),
        PathBuf::from("/tmp/Compressed/raw2.mp4"),
    ];
    st.paste_idx = 0;
    st.paste_active = true;
    st.paste_auto = true;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("compress-done.png"));
    st.paste_active = false;
    st.compress_jobs.clear();

    // 4c. General settings with live update download progress bar
    st.page = Page::Settings;
    st.section = Section::General;
    st.update_state = update::State::Loading(
        "0.4.0".into(),
        update::Progress { frac: 0.64, downloaded: 14_200_000, total: 22_100_000, speed_bps: 8_400_000.0, stage: "Downloading" },
    );
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("settings-updating.png"));
    st.update_state = update::State::Unknown;

    // 5b. Values
    st.page = Page::Values;
    st.draw(&mut canvas);
    let _ = canvas.save_png(&out_dir.join("values.png"));

    // 6. Toast overlay
    let tw = (toast::W + 2.0 * toast::PAD) as u32;
    let th = (toast::H + 2.0 * toast::PAD) as u32;
    let mut tcanvas = Canvas::new(tw, th, 1.0);
    tcanvas.clear(C(0, 0.0));
    let sample_img = st.thumbs.values().next().cloned();
    let t = toast::Toast {
        kind: toast::Kind::Saved,
        img: sample_img,
        len: Some(30.0),
        hotkey: st.settings.hotkey_name(),
        keys: st.settings.keys_text(),
        record: st.settings.record().map(|k| k.name()),
    };
    t.draw(&mut tcanvas);
    let _ = tcanvas.save_png(&out_dir.join("toast.png"));
    println!("rendered UI shots to {}", out_dir.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing sticks out of the page or lies on its neighbour, for all sections, sizes and both places of the tabs.
    #[test]
    fn controls_have_their_own_place() {
        let mut st = UiState::new(false, true);
        st.settings = Settings { fps: 97, height: 900, quality: 33, ui_scale: 110, limit_gb: 77, discord_mb: 33, audio_tracks: 6, ..Default::default() };
        while let Some(k) = st.settings.next_key() {
            st.settings.more.push(k);
        }
        st.settings.games.push(("game.exe".into(), "A game with quite a long name".into()));
        for (w, h, k) in [(880, 560, 1.0), (1120, 683, 1.0), (1280, 773, 1.0), (3440, 1440, 1.5), (3840, 2160, 2.0)] {
            let mut c = Canvas::new(w, h, k);
            st.resize(w, h, k);
            for (sidebar, wide) in [(true, true), (true, false), (false, false)] {
                (st.settings.sidebar, st.settings.sidebar_wide) = (sidebar, wide);
                st.settings.audio_tracks = if wide { 6 } else { 0 };
                for (page, sec) in SECTIONS
                    .iter()
                    .map(|s| (Page::Settings, s.0))
                    .chain([
                        (Page::Library, Section::General),
                        (Page::Compress, Section::General),
                        (Page::Archive, Section::General),
                        (Page::Values, Section::General),
                    ])
                {
                    (st.page, st.section) = (page, sec);
                    st.draw(&mut c);
                    let main = st.main_area();
                    let what = format!("{w}x{h} sidebar {sidebar} wide {wide} {page:?} {sec:?}");
                    // The sidebar takes clicks over its whole width, without spaces.
                    let hits: Vec<R> = st.hits.iter().filter(|x| x.rect.x > 0.0 && x.rect.h > 0.0).map(|x| x.rect).collect();
                    assert!(hits.len() > 3, "{what}");
                    for (i, a) in hits.iter().enumerate() {
                        assert!(a.x >= main.x - 0.5 && a.right() <= main.right() + 0.5, "{what}: {a:?} is not in {main:?}");
                        if a.y < main.y {
                            assert!((a.y - (main.y - a.bottom())).abs() < 0.01, "{what}: {a:?} is not in the middle of the top bar");
                        }
                        for b in &hits[..i] {
                            let apart = a.right() <= b.x + 0.5 || b.right() <= a.x + 0.5 || a.bottom() <= b.y + 0.5 || b.bottom() <= a.y + 0.5;
                            assert!(apart, "{what}: {a:?} lies on {b:?}");
                        }
                    }
                }
            }
        }
    }

    /// A long list of devices scrolls and stays in the window. A title in it takes no clicks.
    #[test]
    fn long_lists_fit() {
        let mut st = UiState::new(false, true);
        st.settings = Settings { audio_tracks: 6, ..Default::default() };
        st.out_devs = (0..30).map(|i| (format!("sink{i}"), format!("Output with a long name, number {i}"))).collect();
        (st.page, st.section) = (Page::Settings, Section::Audio);
        for (w, h) in [(880, 560), (1280, 773)] {
            let mut c = Canvas::new(w, h, 1.0);
            st.resize(w, h, 1.0);
            for i in 0..3 {
                st.menu = Some(OpenMenu { menu: Menu::Track(i), anchor: None, bounds: R::default(), scroll: 0.0, max_scroll: 0.0 });
                st.draw(&mut c);
                let m = st.menu.as_mut().expect("the control is on the page");
                let b = m.bounds;
                assert!(b.x >= 0.0 && b.y >= 0.0 && b.right() <= w as f32 && b.bottom() <= h as f32, "{b:?} in {w}x{h}");
                assert!(m.max_scroll > 0.0);
                assert!(!st.hits.iter().any(|x| x.action == Action::SetTrackDev(i, "sink:sink29".into())));
                st.menu.as_mut().unwrap().scroll = 9999.0;
                st.draw(&mut c);
                let last = st.hits.iter().rfind(|x| matches!(x.action, Action::SetTrackDev(..))).unwrap();
                assert_eq!(last.action, Action::SetTrackDev(i, "mic:".into()));
                assert!(last.rect.bottom() <= b.bottom());
            }
        }
    }

    #[test]
    fn menu_closes_on_select() {
        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, ..Default::default() };
        let c = Canvas::new(1280, 773, 1.0);
        let open = |st: &mut UiState, menu: Menu| {
            st.execute(Action::OpenMenu(menu), &c);
            assert!(st.menu.is_some());
        };

        open(&mut st, Menu::Sort);
        st.execute(Action::Nop, &c);
        assert!(st.menu.is_some(), "clicking non-item menu chrome must keep menu open");
        st.execute(Action::SetSort(2), &c);
        assert!(st.menu.is_none());
        assert_eq!(st.settings.sort, 2);

        open(&mut st, Menu::Date);
        st.execute(Action::SetDate(3), &c);
        assert!(st.menu.is_none());
        assert_eq!(st.settings.date, 3);

        open(&mut st, Menu::Screen);
        st.execute(Action::SetScreen("DP-1".into()), &c);
        assert!(st.menu.is_none());
        assert_eq!(st.settings.screen, "DP-1");

        open(&mut st, Menu::Sound);
        st.execute(Action::SetSoundDev("sink0".into()), &c);
        assert!(st.menu.is_none());
        assert_eq!(st.settings.sound_device, "sink0");

        open(&mut st, Menu::Mic);
        st.execute(Action::SetMicDev("mic0".into()), &c);
        assert!(st.menu.is_none());
        assert_eq!(st.settings.mic_device, "mic0");

        open(&mut st, Menu::Track(1));
        st.execute(Action::SetTrackDev(1, "auto:voice".into()), &c);
        assert!(st.menu.is_none());
        assert_eq!(st.settings.track_devices[1], "auto:voice");
    }

    #[test]
    fn typed_values() {
        let mut st = UiState::new(false, true);
        st.settings = Settings::default();
        for (f, text) in [(Field::Fps, "144 fps"), (Field::Height, "901"), (Field::Quality, "500"), (Field::Scale, "110%"), (Field::LimitGb, "0"), (Field::DiscordMb, "1"), (Field::NameText, "my: clip"), (Field::KeyLength(0), "1:30")] {
            assert!(st.set_field(f, text).is_ok(), "{f:?}");
        }
        let s = &st.settings;
        assert_eq!((s.fps, s.height, s.quality, s.ui_scale, s.limit_gb, s.discord_mb, s.clip_seconds), (144, 900, 100, 110, 0, 5, 90));
        assert_eq!(s.name, "my clip {game} {date} {time}");
        assert!(st.set_field(Field::Fps, "fast").is_err() && st.settings.fps == 144);
        // The first key replaces the old value, the next ones add to it.
        st.edit_field(Field::Fps);
        for k in ["9", "0"] {
            assert!(st.edit_key(&WKey::Character(k.into())));
        }
        assert_eq!(st.editing.as_ref().unwrap().text, "90");
        assert!(st.edit_key(&WKey::Named(NamedKey::Escape)) && st.editing.is_none() && st.settings.fps == 144);
    }

    #[test]
    fn library_scroll_runs_over_60hz() {
        let (pw, ph, sc) = (2960u32, 1240u32, 1.75f32);
        let mut canvas = Canvas::new(pw, ph, sc);
        let mut st = UiState::new(false, true);
        st.phys_w = pw;
        st.phys_h = ph;
        st.scale = sc;
        st.w = pw as f32 / sc;
        st.h = ph as f32 / sc;
        st.page = Page::Library;
        st.clips.clear();
        st.thumbs.clear();

        // Populate 40 realistic clips with 360x150 thumbnails (3440x1440 ultrawide aspect)
        let mut px = vec![0u8; 360 * 150 * 4];
        for (i, ch) in px.chunks_exact_mut(4).enumerate() {
            ch[0] = (i & 0xff) as u8;
            ch[1] = ((i >> 4) & 0xff) as u8;
            ch[2] = 160;
            ch[3] = 255;
        }
        for i in 0..40 {
            let p = PathBuf::from(format!("/tmp/fake-clip-{i}.mp4"));
            st.clips.push(Clip {
                path: p.clone(),
                time: std::time::SystemTime::UNIX_EPOCH,
                bytes: 28_000_000 + i as u64 * 123_456,
                len: Some(30.0),
                game: Some(format!("Game {}", i % 4)),
                kind: media::ClipKind::Raw,
            });
            st.thumbs.insert(p, Img::new(360, 150, px.clone()));
        }
        st.games_seen = (0..4).map(|i| format!("Game {i}")).collect();

        // Warm up caches (1 frame)
        let mut xrgb = vec![0u32; (pw * ph) as usize];
        st.draw(&mut canvas);
        canvas.blit_to_xrgb(&mut xrgb);

        // Measure 60 continuous scroll frames (draw + full 3.67M-px XRGB blit)
        let t0 = Instant::now();
        for f in 0..60 {
            st.lib_scroll_target = (f as f32 * 24.0).min(st.lib_max_scroll);
            st.lib_scroll = st.lib_scroll_target;
            st.draw(&mut canvas);
            canvas.blit_to_xrgb(&mut xrgb);
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let ms_per_frame = elapsed * 1000.0 / 60.0;
        let fps = 60.0 / elapsed;
        println!("Library scroll @ {pw}x{ph} (40 clips): {ms_per_frame:.2} ms/frame ({fps:.1} Hz)");
        // In debug builds just verify it runs; in release builds enforce >60 Hz (<16.6 ms/frame)
        if !cfg!(debug_assertions) {
            assert!(ms_per_frame < 16.0, "Library scroll too slow: {ms_per_frame:.2} ms/frame ({fps:.1} Hz)");
        }
    }

    #[test]
    fn custom_preset_remembers_and_toggles() {
        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, ..Default::default() };
        let c = Canvas::new(1280, 773, 1.0);

        // Start on High built-in preset (0, 60, 70)
        assert!(st.settings.is_builtin_preset());
        assert_eq!(st.settings.custom_preset, None);

        // Customize height, fps, quality -> automatically saved into custom_preset
        st.execute(Action::SetHeight(1440), &c);
        st.execute(Action::SetFps(144), &c);
        st.set_field(Field::Quality, "85").unwrap();
        assert!(!st.settings.is_builtin_preset());
        assert_eq!(st.settings.custom_preset, Some((1440, 144, 85)));

        // Switch to Light built-in preset -> custom_preset is preserved!
        st.execute(Action::Preset(0), &c);
        assert_eq!((st.settings.height, st.settings.fps, st.settings.quality), (720, 30, 60));
        assert!(st.settings.is_builtin_preset());
        assert_eq!(st.settings.custom_preset, Some((1440, 144, 85)));

        // Click Custom -> restores (1440, 144, 85)!
        st.execute(Action::CustomPreset, &c);
        assert_eq!((st.settings.height, st.settings.fps, st.settings.quality), (1440, 144, 85));
        assert!(!st.settings.is_builtin_preset());
    }

    #[test]
    fn compress_batch_layout_fits() {
        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, ..Default::default() };
        st.page = Page::Compress;
        st.clips = vec![
            Clip { path: PathBuf::from("/tmp/a.mp4"), time: std::time::SystemTime::UNIX_EPOCH, bytes: 30_000_000, len: Some(30.0), game: Some("CS2".into()), kind: media::ClipKind::Raw },
            Clip { path: PathBuf::from("/tmp/b (cut).mp4"), time: std::time::SystemTime::UNIX_EPOCH, bytes: 8_000_000, len: Some(12.0), game: Some("CS2".into()), kind: media::ClipKind::Cut },
        ];
        st.compress_selected.insert(PathBuf::from("/tmp/a.mp4"));

        let check = |st: &mut UiState, tag: &str| {
            for (w, h, k) in [(880, 560, 1.0), (1280, 773, 1.0), (3440, 1440, 1.5)] {
                let mut c = Canvas::new(w, h, k);
                st.resize(w, h, k);
                st.draw(&mut c);
                let main = st.main_area();
                let hits: Vec<R> = st.hits.iter().filter(|x| x.rect.x > 0.0 && x.rect.h > 0.0).map(|x| x.rect).collect();
                for (i, a) in hits.iter().enumerate() {
                    assert!(a.x >= main.x - 0.5 && a.right() <= main.right() + 0.5, "{tag} {w}x{h}: {a:?} outside {main:?}");
                    for b in &hits[..i] {
                        let apart = a.right() <= b.x + 0.5 || b.right() <= a.x + 0.5 || a.bottom() <= b.y + 0.5 || b.bottom() <= a.y + 0.5;
                        assert!(apart, "{tag} {w}x{h}: {a:?} overlaps {b:?}");
                    }
                }
            }
        };

        check(&mut st, "selection");

        st.compress_jobs = vec![
            CompressJob { src: PathBuf::from("/tmp/a.mp4"), name: "a".into(), kind: media::ClipKind::Raw, game: None, src_bytes: 30_000_000, dur: Some(30.0), status: JobStatus::Done { out: PathBuf::from("/tmp/c/a.mp4"), bytes: 8_500_000, copied: true, archived: false } },
            CompressJob { src: PathBuf::from("/tmp/b.mp4"), name: "b".into(), kind: media::ClipKind::Cut, game: None, src_bytes: 18_000_000, dur: Some(15.0), status: JobStatus::Done { out: PathBuf::from("/tmp/c/b.mp4"), bytes: 7_100_000, copied: false, archived: false } },
        ];
        st.paste_queue = vec![PathBuf::from("/tmp/c/a.mp4"), PathBuf::from("/tmp/c/b.mp4")];
        st.paste_active = true;
        st.paste_auto = true;
        check(&mut st, "batch-done-paste");
    }

    #[test]
    fn library_auto_refresh_detects_new_and_removed_clips() {
        let dir = std::env::temp_dir().join(format!("quantize-autorefresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let comp = dir.join("Compressed");

        let fp0 = media::library_fingerprint(&dir, &dir, &comp);
        let clip_a = dir.join("TestGame 2026-12-29 22-00-00.mp4");
        std::fs::write(&clip_a, b"dummy mp4 bytes").unwrap();
        let fp1 = media::library_fingerprint(&dir, &dir, &comp);
        assert_ne!(fp0, fp1, "fingerprint must change when a clip is saved");

        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, folder: dir.clone(), ..Default::default() };
        st.clips.clear();
        let scanned = media::scan_library(&dir, &dir, &comp);
        st.apply_scanned_clips(scanned, true);
        assert_eq!(st.clips.len(), 1);
        assert!(st.new_clips.contains_key(&clip_a), "new clip should be highlighted");

        // Removing the clip updates fingerprint and prunes state cleanly
        std::fs::remove_file(&clip_a).unwrap();
        let fp2 = media::library_fingerprint(&dir, &dir, &comp);
        assert_ne!(fp1, fp2);
        let scanned2 = media::scan_library(&dir, &dir, &comp);
        st.apply_scanned_clips(scanned2, true);
        assert!(st.clips.is_empty());
        assert!(!st.new_clips.contains_key(&clip_a));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animations_run_over_60hz() {
        let (pw, ph, sc) = (2960u32, 1240u32, 1.75f32);
        let mut canvas = Canvas::new(pw, ph, sc);
        let mut st = UiState::new(false, true);
        st.mo.still = false;
        st.mo.fixed = Some(1.0 / 120.0);
        st.resize(pw, ph, sc);
        st.clips.clear();
        st.thumbs.clear();

        let mut px = vec![0u8; 360 * 150 * 4];
        for (i, ch) in px.chunks_exact_mut(4).enumerate() {
            ch[0] = (i & 0xff) as u8;
            ch[1] = ((i >> 3) & 0xff) as u8;
            ch[2] = 150;
            ch[3] = 255;
        }
        for i in 0..16 {
            let p = PathBuf::from(format!("/tmp/anim-clip-{i}.mp4"));
            st.clips.push(Clip {
                path: p.clone(),
                time: std::time::SystemTime::UNIX_EPOCH,
                bytes: 25_000_000,
                len: Some(30.0),
                game: Some("CS2".into()),
                kind: media::ClipKind::Raw,
            });
            st.thumbs.insert(p, Img::new(360, 150, px.clone()));
        }
        st.games_seen = vec!["CS2".into()];

        // Warm caches
        let mut xrgb = vec![0u32; (pw * ph) as usize];
        st.page = Page::Library;
        st.draw(&mut canvas);

        // Animate page transitions, card hover/fade, banners, sliding segments, and dropdown pop-in
        st.banner = Some(("Moved to Trash · Ctrl+Z to undo".into(), Instant::now(), false));
        st.mouse = (320.0, 260.0);
        let t0 = Instant::now();
        let frames = 60;
        for f in 0..frames {
            match f {
                0 => st.page = Page::Library,
                20 => {
                    st.page = Page::Settings;
                    st.section = Section::Video;
                }
                30 => {
                    st.section = Section::Notifications;
                }
                40 => {
                    st.page = Page::Compress;
                }
                _ => {}
            }
            st.draw(&mut canvas);
            canvas.blit_to_xrgb(&mut xrgb);
        }
        let elapsed = t0.elapsed().as_secs_f64();
        let ms_per_frame = elapsed * 1000.0 / frames as f64;
        let fps = frames as f64 / elapsed;
        println!("Animated UI transitions @ {pw}x{ph}: {ms_per_frame:.2} ms/frame ({fps:.1} Hz)");
        if !cfg!(debug_assertions) {
            assert!(ms_per_frame < 16.0, "Animations too slow for 60fps: {ms_per_frame:.2} ms/frame ({fps:.1} Hz)");
        }
    }

    #[test]
    fn rename_selects_all_and_drag_selects_title() {
        let mut canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.resize(1280, 773, 1.0);
        st.page = Page::Library;
        let path = PathBuf::from("/tmp/Quantize Ace Clip.mp4");
        st.clips = vec![Clip {
            path: path.clone(),
            time: std::time::SystemTime::UNIX_EPOCH,
            bytes: 10_000_000,
            len: Some(15.0),
            game: Some("CS2".into()),
            kind: media::ClipKind::Raw,
        }];
        st.draw(&mut canvas);

        // 1. Clicking Rename automatically highlights the entire filename stem.
        st.execute(Action::RenameClip(path.clone()), &canvas);
        {
            let ren = st.renaming.as_ref().expect("rename mode active");
            assert_eq!(ren.text, "Quantize Ace Clip");
            assert_eq!(ren.selection(), (0, "Quantize Ace Clip".len()));
            assert_eq!(ren.selected_text(), "Quantize Ace Clip");
        }
        // Typing replaces the entire highlighted name; Space inserts a space.
        assert!(st.rename_key(&WKey::Character("My".into()), &canvas));
        assert!(st.rename_key(&WKey::Named(NamedKey::Space), &canvas));
        assert!(st.rename_key(&WKey::Character("Clutch".into()), &canvas));
        assert_eq!(st.renaming.as_ref().unwrap().text, "My Clutch");
        // Escape cancels rename.
        assert!(st.rename_key(&WKey::Named(NamedKey::Escape), &canvas));
        assert!(st.renaming.is_none());

        // 2. Drag-clicking directly on the clip title selects that substring to edit.
        st.draw(&mut canvas);
        let title_hit = st.hits.iter().rev().find(|h| h.action == Action::RenameTitle(path.clone())).expect("title hit rect");
        assert_eq!(title_hit.cursor, CursorIcon::Text);
        let text_r = r(title_hit.rect.x + 4.0, title_hit.rect.y + 1.0, (title_hit.rect.w - 8.0).max(1.0), 20.0);
        let stem = "Quantize Ace Clip";
        let start_x = text_r.x + canvas.text_x(stem, "Quantize ".len(), RENAME_FONT_SIZE, true);
        let end_x = text_r.x + canvas.text_x(stem, "Quantize Ace".len(), RENAME_FONT_SIZE, true);
        let mid_y = text_r.y + text_r.h * 0.5;
        assert!(st.begin_title_click(path.clone(), text_r, start_x, mid_y, &canvas));
        st.dragging = Some(Action::RenameTitle(path.clone()));
        st.apply_drag(end_x, mid_y, &canvas);
        st.dragging = None;
        {
            let ren = st.renaming.as_ref().expect("drag-click entered rename mode");
            assert_eq!(ren.selected_text(), "Ace");
        }
        // Typing replaces only the dragged selection ("Ace" -> "4K").
        assert!(st.rename_key(&WKey::Character("4K".into()), &canvas));
        assert_eq!(st.renaming.as_ref().unwrap().text, "Quantize 4K Clip");

        // 3. Double-clicking inside the title selects a word; triple-clicking selects all.
        let click_x = text_r.x + canvas.text_x("Quantize 4K Clip", 2, RENAME_FONT_SIZE, true);
        assert!(st.begin_title_click(path.clone(), text_r, click_x, mid_y, &canvas));
        assert!(!st.begin_title_click(path.clone(), text_r, click_x, mid_y, &canvas));
        assert_eq!(st.renaming.as_ref().unwrap().selected_text(), "Quantize");
        assert!(!st.begin_title_click(path.clone(), text_r, click_x, mid_y, &canvas));
        assert_eq!(st.renaming.as_ref().unwrap().selection(), (0, "Quantize 4K Clip".len()));

        // Drawing while renaming with a selection must succeed cleanly without panicking.
        st.draw(&mut canvas);
    }

    #[test]
    fn confirm_dialogs_toggle_controls_delete_prompt() {
        let dir = std::env::temp_dir().join(format!("quantize-confirm-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("TestGame 2026-12-30 12-00-00.mp4");
        std::fs::write(&clip, b"dummy mp4").unwrap();

        let canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, folder: dir.clone(), ..Default::default() };
        assert!(st.settings.confirm_dialogs);

        // With confirmations enabled, deleting opens the confirmation dialog and leaves the file intact.
        st.execute(Action::DeleteClips(vec![clip.clone()]), &canvas);
        assert_eq!(st.confirm_delete.as_deref(), Some(&[clip.clone()][..]));
        assert!(clip.exists());

        // Toggling confirmations off clears any pending dialog and disables future prompts.
        st.execute(Action::ToggleConfirmDialogs, &canvas);
        assert!(!st.settings.confirm_dialogs);
        assert!(st.confirm_delete.is_none());

        // With confirmations disabled, deleting moves the clip to Trash immediately without prompting.
        st.execute(Action::DeleteClips(vec![clip.clone()]), &canvas);
        assert!(st.confirm_delete.is_none());
        assert!(!clip.exists());
        assert!(st.undo.is_some());

        // Undo still restores the trashed clip cleanly.
        st.execute(Action::UndoDelete, &canvas);
        assert!(clip.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_in_viewer_autoplays_next_clip_and_falls_back_to_library_when_empty() {
        let dir = std::env::temp_dir().join(format!("quantize-del-next-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip_a = dir.join("clip_a.mp4");
        let clip_b = dir.join("clip_b.mp4");
        let clip_c = dir.join("clip_c.mp4");
        make_test_mp4(&clip_a, 1, 30);
        std::fs::copy(&clip_a, &clip_b).unwrap();
        std::fs::copy(&clip_a, &clip_c).unwrap();

        let canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, folder: dir.clone(), sort: 4, confirm_dialogs: false, ..Default::default() };
        st.rescan();
        // Sort=4 (Name) -> visible order is [clip_a, clip_b, clip_c]
        st.open_clip(clip_a.clone(), false);
        assert_eq!(st.page, Page::Viewer);
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(clip_a.as_path()));

        // 1. Delete clip_a -> stays in Viewer and autoplays clip_b!
        st.execute(Action::DeleteClips(vec![clip_a.clone()]), &canvas);
        assert!(!clip_a.exists());
        assert_eq!(st.page, Page::Viewer);
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(clip_b.as_path()));
        assert!(st.player.as_ref().unwrap().playing);

        // 2. Move to last clip (clip_c) and delete it -> falls back to previous remaining clip (clip_b) and autoplays!
        st.open_clip(clip_c.clone(), false);
        st.execute(Action::DeleteClips(vec![clip_c.clone()]), &canvas);
        assert!(!clip_c.exists());
        assert_eq!(st.page, Page::Viewer);
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(clip_b.as_path()));
        assert!(st.player.as_ref().unwrap().playing);

        // 3. Delete the final remaining clip (clip_b) -> returns cleanly to Library with no player!
        st.execute(Action::DeleteClips(vec![clip_b.clone()]), &canvas);
        assert!(!clip_b.exists());
        assert_eq!(st.page, Page::Library);
        assert!(st.player.is_none());

        // 4. Undo restores clip_b and re-opens it in Viewer!
        st.execute(Action::UndoDelete, &canvas);
        assert!(clip_b.exists());
        assert_eq!(st.page, Page::Viewer);
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(clip_b.as_path()));

        st.close_player();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_test_mp4(path: &Path, secs: u32, fps: u32) {
        let dur_s = secs.to_string();
        let rate_s = format!("testsrc2=size=320x180:rate={fps}:duration={secs}");
        let gop_s = (fps * 3).to_string(); // 3-second GOP so mid-GOP scrubbing is genuinely tested!
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", &rate_s,
                "-f", "lavfi", "-i", &format!("sine=frequency=440:sample_rate=48000:duration={dur_s}"),
                "-c:v", "libx264", "-preset", "ultrafast", "-g", &gop_s, "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "96k",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg must be installed for editor video tests");
        assert!(st.success(), "ffmpeg failed creating synthetic clip");
    }

    fn wait_seek_land(pl: &mut Player, timeout_ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            pl.tick();
            if !pl.is_seeking() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn editor_exact_scrub_and_frame_step() {
        let dir = std::env::temp_dir().join(format!("quantize-ed-scrub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("scrub_test.mp4");
        make_test_mp4(&clip, 5, 30);

        let mut pl = Player::open(&clip, 0.0).expect("Player::open failed");
        pl.set_playing(false);

        // 1. Mid-GOP scrub (GOP is 3s = 90 frames; 1.73s is right in the middle of GOP 0!)
        // Must land within ±1.5 frames of 1.73s (NEVER snapping back to keyframe 0.0s!)
        pl.scrub(1.73);
        wait_seek_land(&mut pl, 1500);
        let pts_mid = pl.cur_frame_pts();
        assert!((pts_mid - 1.73).abs() <= 0.06, "mid-GOP scrub landed at {pts_mid:.4}s instead of ~1.73s");

        // 2. Forward sequential scrub inside the same GOP (fast-path)
        pl.scrub(2.30);
        wait_seek_land(&mut pl, 1500);
        let pts_fwd = pl.cur_frame_pts();
        assert!((pts_fwd - 2.30).abs() <= 0.06, "forward scrub landed at {pts_fwd:.4}s instead of ~2.30s");

        // 3. Scrub right to EOF (4.98s on 5s clip): must show true final frame, NEVER wrap to 0.0s!
        pl.loop_a = 0.0;
        pl.loop_b = 4.98;
        pl.scrub(4.98);
        wait_seek_land(&mut pl, 1500);
        let pts_end = pl.cur_frame_pts();
        assert!(pts_end >= 4.75, "EOF scrub wrapped or missed final frame: landed at {pts_end:.4}s");

        // 4. Frame-by-frame stepping: +1f x 5 strictly increases, -1f x 5 strictly decreases!
        pl.seek(1.50);
        wait_seek_land(&mut pl, 1500);
        let mut prev = pl.cur_frame_pts();
        for step in 1..=5 {
            pl.step_frame(1);
            wait_seek_land(&mut pl, 1500);
            let cur = pl.cur_frame_pts();
            assert!(cur > prev + 0.01 && cur - prev < 0.07, "step +{step}f jumped from {prev:.4} to {cur:.4}");
            prev = cur;
        }
        for step in 1..=5 {
            pl.step_frame(-1);
            wait_seek_land(&mut pl, 1500);
            let cur = pl.cur_frame_pts();
            assert!(cur < prev - 0.01 && prev - cur < 0.07, "step -{step}f jumped from {prev:.4} to {cur:.4}");
            prev = cur;
        }

        drop(pl);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_layout_handles_marking_keyboard_and_zoom() {
        let dir = std::env::temp_dir().join(format!("quantize-ed-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("Editor Test Clip.mp4");
        make_test_mp4(&clip, 10, 30);

        let mut st = UiState::new(false, true);
        st.settings = Settings { unread: true, folder: dir.clone(), ..Default::default() };
        st.open_clip(clip.clone(), true);
        st.player.as_mut().unwrap().set_playing(false);
        st.trim_a = 2.0;
        st.trim_b = 8.0;
        st.waveform = vec![0.4; WAVEFORM_BINS];

        // 1. Layout check across all window sizes and sidebar configurations (zero button overlap, all inside main_area)
        for (w, h, k) in [(880, 560, 1.0), (1120, 683, 1.0), (1280, 773, 1.0), (3440, 1440, 1.5)] {
            let mut c = Canvas::new(w, h, k);
            st.resize(w, h, k);
            for (sidebar, wide, col) in [(true, true, true), (true, false, true), (false, false, false)] {
                st.settings.sidebar = sidebar;
                st.settings.sidebar_wide = wide;
                st.settings.column = col;
                st.draw(&mut c);
                let main = st.main_area();
                let what = format!("Editor {w}x{h} sb={sidebar} wide={wide} col={col}");
                // Check non-layered button controls (exclude layered timeline regions & video play overlay)
                let btns: Vec<(&Action, R)> = st
                    .hits
                    .iter()
                    .filter(|h| {
                        h.rect.x > 0.0
                            && h.rect.h > 0.0
                            && !matches!(
                                h.action,
                                Action::SeekBar | Action::DragTrimA | Action::DragTrimB | Action::DragTrimRegion | Action::DragTimelinePan
                            )
                            && !(h.action == Action::PlayPause && h.rect.h > 60.0)
                    })
                    .map(|h| (&h.action, h.rect))
                    .collect();
                for (i, (act_a, a)) in btns.iter().enumerate() {
                    assert!(a.x >= main.x - 0.5 && a.right() <= main.right() + 0.5, "{what}: {act_a:?} {a:?} outside {main:?}");
                    assert!(a.y >= main.y - 48.0 && a.bottom() <= main.bottom() + 0.5, "{what}: {act_a:?} {a:?} vertically outside {main:?}");
                    for (act_b, b) in &btns[..i] {
                        let apart = a.right() <= b.x + 0.5 || b.right() <= a.x + 0.5 || a.bottom() <= b.y + 0.5 || b.bottom() <= a.y + 0.5;
                        assert!(apart, "{what}: {act_a:?} {a:?} overlaps {act_b:?} {b:?}");
                    }
                }

                // 2. Verify TrimA and TrimB handles win hit-testing over SeekBar at top, middle, AND bottom of the timeline!
                let dur = st.player.as_ref().unwrap().duration;
                let ax = st.editor_time_to_x(st.track, st.trim_a, dur);
                let bx = st.editor_time_to_x(st.track, st.trim_b, dur);
                for frac_y in [0.15f32, 0.5, 0.85] {
                    let y = st.track.y + st.track.h * frac_y;
                    let hit_a = st.hits.iter().rev().find(|h| h.rect.has(ax - 2.0, y)).map(|h| h.action.clone());
                    let hit_b = st.hits.iter().rev().find(|h| h.rect.has(bx + 2.0, y)).map(|h| h.action.clone());
                    assert_eq!(hit_a, Some(Action::DragTrimA), "{what}: DragTrimA covered at y-frac {frac_y}");
                    assert_eq!(hit_b, Some(Action::DragTrimB), "{what}: DragTrimB covered at y-frac {frac_y}");
                }
            }
        }

        // 3. Test "Start here" and "End here" actions, Undo/Redo, and Reset
        let c = Canvas::new(1280, 773, 1.0);
        st.resize(1280, 773, 1.0);
        st.player.as_mut().unwrap().seek(3.25);
        st.execute(Action::SetTrimStartHere, &c);
        assert!((st.trim_a - 3.25).abs() < 0.02);
        st.player.as_mut().unwrap().seek(7.50);
        st.execute(Action::SetTrimEndHere, &c);
        assert!((st.trim_b - 7.50).abs() < 0.02);
        assert_eq!(st.editor_undo.len(), 2);

        // Undo reverts trim_b back to 8.0, Redo restores 7.50
        st.execute(Action::EditorUndo, &c);
        assert!((st.trim_b - 8.0).abs() < 0.02);
        st.execute(Action::EditorRedo, &c);
        assert!((st.trim_b - 7.50).abs() < 0.02);

        // Reset restores 0..duration
        st.execute(Action::ResetTrim, &c);
        assert!(st.trim_a < 0.01 && (st.trim_b - st.player.as_ref().unwrap().duration).abs() < 0.05);

        // 4. Test Zoom & Pan math
        st.player.as_mut().unwrap().seek(5.0);
        st.execute(Action::ZoomTimeline(2.0), &c);
        assert!((st.editor_zoom - 2.0).abs() < 0.01);
        let (vs, ve) = st.editor_view_window(st.player.as_ref().unwrap().duration);
        assert!(vs > 0.5 && ve < 9.5 && ((ve - vs) - 5.0).abs() < 0.2);
        st.execute(Action::ResetZoom, &c);
        assert!((st.editor_zoom - 1.0).abs() < 0.01);

        // 5. Test DragTrimA, DragTrimB, and DragTrimRegion (with Shift fine-drag!)
        st.trim_a = 2.0;
        st.trim_b = 6.0;
        let mut draw_c = Canvas::new(1280, 773, 1.0);
        st.draw(&mut draw_c);
        let tl = st.track;
        st.drag_bar = tl;
        st.dragging = Some(Action::DragTrimRegion);
        st.drag_anchor_a = 2.0;
        st.drag_anchor_b = 6.0;
        st.drag_anchor_t = 4.0;
        st.drag_anchor_mx = st.editor_time_to_x(tl, 4.0, 10.0);
        let target_x = st.editor_time_to_x(tl, 5.5, 10.0);
        st.apply_drag(target_x, tl.y + 30.0, &draw_c);
        assert!((st.trim_a - 3.5).abs() < 0.1 && (st.trim_b - 7.5).abs() < 0.1, "DragTrimRegion failed: ({}, {})", st.trim_a, st.trim_b);

        // Fine drag with Shift held moves 0.2x
        st.mods = ModifiersState::SHIFT;
        st.dragging = Some(Action::DragTrimA);
        st.drag_anchor_a = st.trim_a;
        st.drag_anchor_mx = st.editor_time_to_x(tl, st.trim_a, 10.0);
        let dx_1s = st.editor_time_to_x(tl, st.trim_a + 1.0, 10.0);
        st.apply_drag(dx_1s, tl.y + 30.0, &draw_c);
        assert!((st.trim_a - (st.drag_anchor_a + 0.2)).abs() < 0.05, "Shift fine-drag failed: {}", st.trim_a);
        st.mods = ModifiersState::empty();
        st.dragging = None;

        // 6. Test Speed cycle & Loop toggle & Shortcuts overlay
        st.execute(Action::CycleSpeed, &c);
        assert!((st.player.as_ref().unwrap().speed - 2.0).abs() < 0.01);
        st.execute(Action::ToggleLoopSelection, &c);
        assert!(!st.player.as_ref().unwrap().loop_selection);
        st.execute(Action::ToggleShortcuts, &c);
        assert!(st.editor_shortcuts_open);
        st.draw(&mut draw_c);

        st.player = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn haruna_player_cache_hover_preview_screenshot_hdr_and_viewer_layout() {
        let dir = std::env::temp_dir().join(format!("quantize-haruna-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("haruna_test.mp4");
        make_test_mp4(&clip, 6, 30);

        let mut pl = Player::open(&clip, 0.75).expect("Player::open failed");
        pl.set_playing(false);

        // 1. Seek to 2.0s, step forward 5 frames, then step backward 5 frames cleanly
        pl.seek(2.0);
        wait_seek_land(&mut pl, 1500);
        let mut prev = pl.cur_frame_pts();
        for _ in 0..5 {
            pl.step_frame(1);
            wait_seek_land(&mut pl, 1500);
            let cur = pl.cur_frame_pts();
            assert!(cur > prev, "forward step did not advance: {prev:.4} -> {cur:.4}");
            prev = cur;
        }
        for _ in 0..5 {
            pl.step_frame(-1);
            wait_seek_land(&mut pl, 1500);
            let cur = pl.cur_frame_pts();
            assert!(cur < prev, "backward step did not move back: {prev:.4} -> {cur:.4}");
            prev = cur;
        }

        // 2. Pitch-preserving speed control (0.25x..4.0x)
        for sp in [0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 4.0] {
            pl.set_speed(sp);
            assert!((pl.speed - sp).abs() < 0.01);
        }

        // 3. Dedicated background hover-scrub preview thumbnail decoder
        pl.request_hover_preview(3.5);
        let deadline = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < deadline {
            if pl.poll_hover_preview() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_, thumb) = pl.hover_thumb.as_ref().expect("hover preview thumbnail did not decode");
        assert!(thumb.w > 0 && thumb.h > 0 && thumb.px.len() == (thumb.w * thumb.h * 4) as usize);

        // 4. Native-resolution PNG screenshot capture
        let shot_path = pl.save_screenshot(&dir).expect("save_screenshot failed");
        assert!(shot_path.exists());
        let shot_meta = std::fs::metadata(&shot_path).unwrap();
        assert!(shot_meta.len() > 200, "screenshot PNG unexpectedly tiny: {} bytes", shot_meta.len());
        drop(pl);

        // 5. Native 10-bit HEVC HDR10 (PQ BT.2020) detection & decoding
        let hdr_clip = dir.join("hdr10_test.mp4");
        let hdr_st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=1",
                "-c:v", "libx265", "-preset", "ultrafast", "-pix_fmt", "yuv420p10le",
                "-x265-params", "colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:log-level=error",
                "-color_primaries", "bt2020", "-color_trc", "smpte2084", "-colorspace", "bt2020nc",
            ])
            .arg(&hdr_clip)
            .status();
        if hdr_st.is_ok_and(|s| s.success()) {
            let mut hpl = Player::open(&hdr_clip, 0.0).expect("HDR10 Player::open failed");
            hpl.set_playing(false);
            hpl.seek(0.2);
            wait_seek_land(&mut hpl, 1500);
            let hs = hpl.stats();
            assert_eq!(hs.color_space, "BT.2020", "expected BT.2020 color space");
            assert_eq!(hs.transfer, "HDR10 (PQ)", "expected HDR10 PQ transfer");
            assert!(hs.pix_fmt_name.contains("10"), "expected 10-bit pixel format, got {}", hs.pix_fmt_name);
            drop(hpl);
        }

        // 6. Viewer layout non-overlap check across all window sizes (windowed + fullscreen + stats + OSD + hover preview)
        let mut ui = UiState::new(false, true);
        ui.settings = Settings { unread: true, folder: dir.clone(), ..Default::default() };
        ui.open_clip(clip.clone(), false);
        ui.player.as_mut().unwrap().set_playing(false);
        ui.player_stats_open = true;
        ui.show_osd("Volume 80%");

        for (w, h, k) in [(880, 560, 1.0), (1120, 683, 1.0), (1280, 773, 1.0), (3440, 1440, 1.5)] {
            let mut c = Canvas::new(w, h, k);
            ui.resize(w, h, k);
            for fs in [false, true] {
                ui.fullscreen = fs;
                ui.draw(&mut c);
                let main = ui.main_area();
                let what = format!("Viewer {w}x{h} fs={fs}");
                let btns: Vec<(&Action, R)> = ui
                    .hits
                    .iter()
                    .filter(|h| {
                        h.rect.x > 0.0
                            && h.rect.h > 0.0
                            && !matches!(h.action, Action::VideoSurfaceClick | Action::SeekBar | Action::Nop)
                    })
                    .map(|h| (&h.action, h.rect))
                    .collect();
                for (i, (act_a, a)) in btns.iter().enumerate() {
                    assert!(a.x >= main.x - 1.0 && a.right() <= main.right() + 1.0, "{what}: {act_a:?} {a:?} outside {main:?}");
                    assert!(a.y >= main.y - 48.0 && a.bottom() <= main.bottom() + 1.0, "{what}: {act_a:?} {a:?} vertically outside {main:?}");
                    for (act_b, b) in &btns[..i] {
                        let apart = a.right() <= b.x + 0.5 || b.right() <= a.x + 0.5 || a.bottom() <= b.y + 0.5 || b.bottom() <= a.y + 0.5;
                        assert!(apart, "{what}: {act_a:?} {a:?} overlaps {act_b:?} {b:?}");
                    }
                }
            }
        }

        ui.player = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mass_workflow_watch_cut_queue_and_batch_compress() {
        let dir = std::env::temp_dir().join(format!("quantize-mass-flow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let comp_dir = dir.join("Compressed");
        std::fs::create_dir_all(&comp_dir).unwrap();
        let clip_a = dir.join("clip_a.mp4");
        let clip_b = dir.join("clip_b.mp4");
        let clip_c = dir.join("clip_c.mp4");
        make_test_mp4(&clip_a, 3, 30);
        std::fs::copy(&clip_a, &clip_b).unwrap();
        std::fs::copy(&clip_a, &clip_c).unwrap();

        let canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.settings = Settings {
            unread: true,
            folder: dir.clone(),
            compressed_folder: comp_dir.clone(),
            sort: 4, // Name order: [clip_a, clip_b, clip_c]
            confirm_dialogs: true,
            auto_queue_cuts: true,
            ..Default::default()
        };
        st.rescan();
        assert_eq!(st.visible_clips().len(), 3);

        // 1. Shift+click range selection in Library & send to Batch Compress
        st.page = Page::Library;
        st.mods = ModifiersState::CONTROL;
        st.execute(Action::ViewClip(clip_a.clone()), &canvas);
        st.mods = ModifiersState::SHIFT;
        st.execute(Action::ViewClip(clip_c.clone()), &canvas);
        st.mods = ModifiersState::empty();
        assert_eq!(st.selected.len(), 3, "Shift+click should select range clip_a..=clip_c");
        st.execute(Action::CompressSelectedFromLibrary, &canvas);
        assert_eq!(st.page, Page::Compress);
        assert_eq!(st.compress_selected.len(), 3);
        assert!(st.selected.is_empty());

        // 2. Seamless Viewer -> Editor switch preserves exact playhead timestamp!
        st.compress_selected.clear();
        st.open_clip(clip_a.clone(), false);
        assert_eq!(st.page, Page::Viewer);
        {
            let pl = st.player.as_mut().unwrap();
            pl.set_playing(false);
            pl.seek(1.45);
            wait_seek_land(pl, 1500);
        }
        let viewer_pos = st.player.as_ref().unwrap().pos;
        st.execute(Action::EditClip(clip_a.clone()), &canvas);
        assert_eq!(st.page, Page::Editor);
        assert!(
            (st.player.as_ref().unwrap().pos - viewer_pos).abs() < 0.12,
            "Switching Viewer->Editor must keep playhead (~{viewer_pos:.2}s), got {:.2}s",
            st.player.as_ref().unwrap().pos
        );

        // 3. Queue toggle (`Q`) works in Editor & Viewer
        st.execute(Action::QueueCompressToggle(clip_a.clone()), &canvas);
        assert!(st.compress_selected.contains(&clip_a));
        st.execute(Action::QueueCompressToggle(clip_a.clone()), &canvas);
        assert!(!st.compress_selected.contains(&clip_a));

        // 4. CutSaveAndNext trims clip_a in background, trashes original clip_a, advances to clip_b;
        // CutSaveNew on clip_b trims clip_b, trashes original clip_b, transfers favorite, and focuses clip_b (cut)!
        st.favorites.insert(clip_b.clone());
        st.trim_a = 0.5;
        st.trim_b = 2.0;
        st.execute(Action::CutSaveAndNext, &canvas);
        assert_eq!(st.page, Page::Editor);
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(clip_b.as_path()));
        // Also queue a second cut immediately on clip_b (FIFO queue test!)
        st.trim_a = 0.2;
        st.trim_b = 1.8;
        st.execute(Action::CutSaveNew, &canvas);
        let deadline = Instant::now() + Duration::from_secs(10);
        while (st.cut_in_flight.is_some() || !st.cut_pending.is_empty()) && Instant::now() < deadline {
            st.poll_worker();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(st.cut_in_flight.is_none() && st.cut_pending.is_empty(), "FIFO cut queue should finish cleanly");
        let cut_a = dir.join("clip_a (cut).mp4");
        let cut_b = dir.join("clip_b (cut).mp4");
        assert!(cut_a.exists() && cut_b.exists(), "both queued cuts must exist on disk");
        assert!(!clip_a.exists() && !clip_b.exists(), "originals must be deleted (moved to Trash) after trimming");
        assert_eq!(
            st.player.as_ref().map(|p| p.path.as_path()),
            Some(cut_b.as_path()),
            "Trimming active clip must focus the new trimmed clip"
        );
        assert!(st.favorites.contains(&cut_b) && !st.favorites.contains(&clip_b), "favorite status transfers to trimmed clip");
        assert!(st.compress_selected.contains(&cut_a) && st.compress_selected.contains(&cut_b), "saved cuts must auto-queue for Compress");

        // 5. Library Raw / Cut filter separates remaining raw clip from newly saved cuts,
        // and Editor sidebar lists ONLY raw clips!
        assert_eq!(st.editor_clips().len(), 1);
        assert_eq!(st.editor_clips()[0].path, clip_c);
        assert!(st.editor_clips().iter().all(|c| c.kind == media::ClipKind::Raw));
        st.execute(Action::SetLibKindFilter(CompressFilter::Raw), &canvas);
        assert_eq!(st.visible_clips().len(), 1);
        st.execute(Action::SetLibKindFilter(CompressFilter::Cut), &canvas);
        assert_eq!(st.visible_clips().len(), 2);
        st.execute(Action::SetLibKindFilter(CompressFilter::All), &canvas);
        assert_eq!(st.visible_clips().len(), 3);

        // 6. Enter confirms delete dialog when confirm_dialogs=true (keyboard-only triage!)
        st.open_clip(clip_c.clone(), false);
        st.execute(Action::DeleteClips(vec![clip_c.clone()]), &canvas);
        assert!(st.confirm_delete.is_some() && clip_c.exists());
        // Simulate pressing Enter via ConfirmDelete path in handle_key
        st.execute(Action::ConfirmDelete, &canvas);
        assert!(st.confirm_delete.is_none() && !clip_c.exists());

        // 7. Batch Compress: already-compressed detection, Queued filter, Shift-range, Retry failed & done auto-dequeue
        std::fs::write(comp_dir.join("clip_a (cut).mp4"), b"already compressed").unwrap();
        st.refresh_compressed_stems();
        let cut_a_clip = st.clips.iter().find(|c| c.path == cut_a).unwrap();
        assert!(st.is_already_compressed(cut_a_clip));
        st.compress_selected.clear();
        st.compress_filter = CompressFilter::Cut;
        st.execute(Action::CompressSelectUncompressed, &canvas);
        assert!(st.compress_selected.contains(&cut_b) && !st.compress_selected.contains(&cut_a));

        // Done job automatically removes source from compress_selected
        st.compress_jobs = vec![
            CompressJob {
                src: cut_b.clone(),
                name: "clip_b (cut)".into(),
                kind: media::ClipKind::Cut,
                game: None,
                src_bytes: 500_000,
                dur: Some(1.6),
                status: JobStatus::Running { frac: 0.5, speed_x: 2.0, eta_s: Some(1) },
            },
            CompressJob {
                src: clip_a.clone(),
                name: "clip_a".into(),
                kind: media::ClipKind::Raw,
                game: None,
                src_bytes: 1_000_000,
                dur: Some(3.0),
                status: JobStatus::Failed("test error".into()),
            },
        ];
        let (ov, dn, fl, _, _) = st.compress_overall_stats();
        assert!(ov > 0.7 && ov < 0.9 && dn == 0 && fl == 1);
        st.tx
            .send(WorkerMsg::BatchJobUpdate(
                0,
                JobStatus::Done { out: comp_dir.join("clip_b (cut).mp4"), bytes: 300_000, copied: false, archived: false },
            ))
            .unwrap();
        st.poll_worker();
        assert!(!st.compress_selected.contains(&cut_b), "completed batch job must clear from compress queue");

        // Verify Compress layout fits with all new filters + Retry failed button across resolutions!
        st.page = Page::Compress;
        let mut c = Canvas::new(880, 560, 1.0);
        st.resize(880, 560, 1.0);
        st.draw(&mut c);
        st.compress_jobs.clear();
        st.draw(&mut c);

        st.close_player();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_ctrl_r_rename_play_once_and_coalesced_scrub() {
        let dir = std::env::temp_dir().join(format!("quantize-ed-r-loop-scrub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("Original Clip.mp4");
        make_test_mp4(&clip, 4, 30);

        let mut canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.resize(1280, 773, 1.0);
        st.settings = Settings { unread: true, folder: dir.clone(), ..Default::default() };
        st.rescan();
        st.open_clip(clip.clone(), true);
        st.trim_a = 0.6;
        st.trim_b = 2.2;
        st.compress_selected.insert(clip.clone());

        // 1. Ctrl+R inline rename in Editor (sidebar mode + top-bar fallback mode) keeps trim handles & player live!
        st.execute(Action::RenameClip(clip.clone()), &canvas);
        assert_eq!(st.renaming.as_ref().map(|r| r.selected_text()), Some("Original Clip"));
        st.settings.sidebar = true;
        st.draw(&mut canvas);
        assert!(st.topbar_drew_rename, "sidebar mode should render inline rename in top bar");
        st.settings.sidebar = false;
        st.draw(&mut canvas);
        assert!(!st.topbar_drew_rename, "top-bar tabs mode should use floating rename overlay");
        st.settings.sidebar = true;

        assert!(st.rename_key(&WKey::Character("Sick".into()), &canvas));
        assert!(st.rename_key(&WKey::Named(NamedKey::Space), &canvas));
        assert!(st.rename_key(&WKey::Character("Clutch".into()), &canvas));
        assert!(st.rename_key(&WKey::Named(NamedKey::Enter), &canvas));

        let renamed = dir.join("Sick Clutch.mp4");
        assert!(renamed.exists() && !clip.exists(), "file should be renamed on disk");
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(renamed.as_path()));
        assert_eq!(st.strip_for.as_deref(), Some(renamed.as_path()));
        assert!(st.compress_selected.contains(&renamed) && !st.compress_selected.contains(&clip));
        assert!((st.trim_a - 0.6).abs() < 0.001 && (st.trim_b - 2.2).abs() < 0.001, "trim handles must survive rename");

        // 2. 3-mode loop button cycle in Editor: LoopSelection -> PlayOnce -> FullVideo -> LoopSelection
        assert_eq!(st.player.as_ref().unwrap().loop_mode, media::LoopMode::LoopSelection);
        st.execute(Action::ToggleLoopSelection, &canvas);
        assert_eq!(st.player.as_ref().unwrap().loop_mode, media::LoopMode::PlayOnce);
        assert!(!st.player.as_ref().unwrap().loop_selection);
        st.execute(Action::ToggleLoopSelection, &canvas);
        assert_eq!(st.player.as_ref().unwrap().loop_mode, media::LoopMode::FullVideo);
        st.execute(Action::ToggleLoopSelection, &canvas);
        assert_eq!(st.player.as_ref().unwrap().loop_mode, media::LoopMode::LoopSelection);

        // Live PlayOnce test: plays through [0.2, 0.75] once, then automatically pauses at 0.75!
        {
            let pl = st.player.as_mut().unwrap();
            pl.loop_a = 0.2;
            pl.loop_b = 0.75;
            pl.set_loop_mode(media::LoopMode::PlayOnce);
            pl.seek(0.45);
            wait_seek_land(pl, 1500);
            pl.set_playing(true);
            let deadline = Instant::now() + Duration::from_millis(2500);
            while pl.playing && Instant::now() < deadline {
                pl.tick_detail();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!pl.playing, "PlayOnce mode must automatically pause after reaching trim_b");
            assert!((pl.pos - 0.75).abs() < 0.15, "PlayOnce paused at unexpected pos {:.3}s", pl.pos);

            // Pressing Play while paused at trim_b restarts cleanly from loop_a!
            pl.set_playing(true);
            assert!(pl.playing && (pl.pos - 0.2).abs() < 0.05, "resuming from end of PlayOnce must restart at loop_a");
            pl.set_playing(false);
        }

        // Viewer toggles LoopSelection <-> PlayOnce cleanly
        st.page = Page::Viewer;
        st.player.as_mut().unwrap().set_loop_mode(media::LoopMode::LoopSelection);
        st.execute(Action::ToggleLoopSelection, &canvas);
        assert_eq!(st.player.as_ref().unwrap().loop_mode, media::LoopMode::PlayOnce);
        st.execute(Action::ToggleLoopSelection, &canvas);
        assert_eq!(st.player.as_ref().unwrap().loop_mode, media::LoopMode::LoopSelection);

        // 3. Rapid coalesced scrubbing: 25 back-to-back scrub calls settle cleanly & accurately to final target!
        {
            let pl = st.player.as_mut().unwrap();
            pl.set_playing(false);
            for i in 0..25 {
                let t = 0.2 + (i as f64 / 24.0) * 3.1; // sweeps 0.2s -> 3.3s rapidly
                pl.scrub(t);
            }
            let deadline = Instant::now() + Duration::from_millis(2500);
            while (pl.is_seeking() || pl.has_pending_scrub()) && Instant::now() < deadline {
                pl.tick_detail();
                std::thread::sleep(Duration::from_millis(4));
            }
            let landed = pl.cur_frame_pts();
            assert!((landed - 3.3).abs() <= 0.10, "coalesced rapid scrub landed at {landed:.3}s instead of ~3.30s");
        }

        st.close_player();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_and_next_prompts_for_name_saves_and_advances() {
        let dir = std::env::temp_dir().join(format!("quantize-save-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip_a = dir.join("clip_a.mp4");
        let clip_b = dir.join("clip_b.mp4");
        make_test_mp4(&clip_a, 3, 30);
        std::fs::copy(&clip_a, &clip_b).unwrap();

        let mut canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.resize(1280, 773, 1.0);
        st.settings = Settings {
            unread: true,
            folder: dir.clone(),
            sort: 4, // Name order: [clip_a, clip_b]
            auto_queue_cuts: true,
            ..Default::default()
        };
        st.rescan();
        st.open_clip(clip_a.clone(), true);
        st.trim_a = 0.4;
        st.trim_b = 1.9;
        assert!(st.player.as_ref().unwrap().playing);

        // 1. Triggering PromptSaveCut(true) (Save & next / Ctrl+S) opens name popup with full stem selected and pauses playback
        st.execute(Action::PromptSaveCut(true), &canvas);
        assert!(st.save_cut_prompt.is_some());
        assert!(!st.player.as_ref().unwrap().playing, "popup should pause playback while naming");
        assert_eq!(st.save_cut_prompt.as_ref().unwrap().input.selected_text(), "clip_a");
        st.draw(&mut canvas);

        // Escape cancels popup and resumes playback cleanly without modifying files
        assert!(st.save_cut_prompt_key(&WKey::Named(NamedKey::Escape), &canvas));
        assert!(st.save_cut_prompt.is_none());
        assert!(st.player.as_ref().unwrap().playing);
        assert!(clip_a.exists());

        // 2. Open again, type custom name "Ace 4K", press Enter -> saves as "Ace 4K.mp4" & immediately moves to clip_b!
        st.execute(Action::PromptSaveCut(true), &canvas);
        for ch in ["Ace", "4K"] {
            if ch == "4K" {
                assert!(st.save_cut_prompt_key(&WKey::Named(NamedKey::Space), &canvas));
            }
            assert!(st.save_cut_prompt_key(&WKey::Character(ch.into()), &canvas));
        }
        assert!(st.save_cut_prompt_key(&WKey::Named(NamedKey::Enter), &canvas));
        assert!(st.save_cut_prompt.is_none());
        assert_eq!(
            st.player.as_ref().map(|p| p.path.as_path()),
            Some(clip_b.as_path()),
            "Confirming Save & next popup must immediately advance to next clip"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        while (st.cut_in_flight.is_some() || !st.cut_pending.is_empty()) && Instant::now() < deadline {
            st.poll_worker();
            std::thread::sleep(Duration::from_millis(10));
        }
        let custom_out = dir.join("Ace 4K.mp4");
        assert!(custom_out.exists(), "custom-named cut should be written to disk");
        assert!(!clip_a.exists(), "original clip_a should be trashed after trim");
        assert!(st.compress_selected.contains(&custom_out), "custom-named cut should auto-queue for Compress");
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(clip_b.as_path()));

        // 3. On the last clip (clip_b), keeping the pre-filled name and pressing Enter saves safely as "clip_b (cut).mp4",
        // trashes original clip_b, and focuses the new cut!
        st.trim_a = 0.2;
        st.trim_b = 1.6;
        st.execute(Action::PromptSaveCut(true), &canvas);
        assert!(st.save_cut_prompt_key(&WKey::Named(NamedKey::Enter), &canvas));
        let deadline2 = Instant::now() + Duration::from_secs(10);
        while (st.cut_in_flight.is_some() || !st.cut_pending.is_empty()) && Instant::now() < deadline2 {
            st.poll_worker();
            std::thread::sleep(Duration::from_millis(10));
        }
        let last_out = dir.join("clip_b (cut).mp4");
        assert!(last_out.exists() && !clip_b.exists());
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(last_out.as_path()));

        st.close_player();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_tab_and_auto_archive_after_copy() {
        let dir = std::env::temp_dir().join(format!("quantize-archive-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let raw_dir = dir.join("Raw Clips");
        let cut_dir = dir.join("Cut Clips");
        let comp_dir = dir.join("Compressed Clips");
        let arch_dir = dir.join("Archive");
        std::fs::create_dir_all(&raw_dir).unwrap();
        std::fs::create_dir_all(cut_dir.join("cs2")).unwrap();
        std::fs::create_dir_all(cut_dir.join("Desktop")).unwrap();
        std::fs::create_dir_all(&comp_dir).unwrap();
        std::fs::create_dir_all(arch_dir.join("CS2")).unwrap();
        std::fs::create_dir_all(arch_dir.join("-Misc")).unwrap();
        std::fs::create_dir_all(arch_dir.join("R.E.P.O")).unwrap();

        let raw_clip = raw_dir.join("raw_1.mp4");
        let cut_cs2 = cut_dir.join("cs2").join("Clutch 4K.mp4");
        let cut_desk = cut_dir.join("Desktop").join("Funny Moment.mp4");
        let old_arch = arch_dir.join("CS2").join("Old Ace.mp4");
        let old_repo = arch_dir.join("R.E.P.O").join("Monster Scare.mp4");
        make_test_mp4(&raw_clip, 2, 30);
        std::fs::copy(&raw_clip, &cut_cs2).unwrap();
        std::fs::copy(&raw_clip, &cut_desk).unwrap();
        std::fs::copy(&raw_clip, &old_arch).unwrap();
        std::fs::copy(&raw_clip, &old_repo).unwrap();

        let mut canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.resize(1280, 773, 1.0);
        st.settings = Settings {
            unread: true,
            folder: raw_dir.clone(),
            cut_folder: cut_dir.clone(),
            compressed_folder: comp_dir.clone(),
            archive_folder: arch_dir.clone(),
            auto_archive_cuts: true,
            sort: 4, // Name order
            ..Default::default()
        };
        st.favorites.insert(cut_cs2.clone());
        st.rescan();

        // 1. Archive tab scans custom archive folder, exposes game folders, and opens clips in Viewer with Archive origin
        st.execute(Action::Page(Page::Archive), &canvas);
        assert_eq!(st.page, Page::Archive);
        assert_eq!(st.archive_clips.len(), 2);
        assert_eq!(st.archive_games_seen, vec!["CS2".to_string(), "R.E.P.O".to_string()]);
        st.draw(&mut canvas);

        // Open an archived clip in Viewer -> NextClip steps inside Archive, Back returns to Archive!
        st.execute(Action::ViewClip(old_repo.clone()), &canvas);
        assert_eq!(st.page, Page::Viewer);
        assert_eq!(st.viewer_origin, Page::Archive);
        st.execute(Action::NextClip, &canvas);
        assert_eq!(st.player.as_ref().map(|p| p.path.as_path()), Some(old_arch.as_path()));
        st.execute(Action::Page(st.viewer_origin), &canvas);
        assert_eq!(st.page, Page::Archive);

        // 2. Simulating Compress + Copy on Cut clips moves them into matching Archive game folders:
        //    - `cs2/Clutch 4K.mp4` -> `Archive/CS2/Clutch 4K.mp4` (case-insensitive match + transfers favorite!)
        //    - `Desktop/Funny Moment.mp4` -> `Archive/-Misc/Funny Moment.mp4` (Desktop falls back to existing `-Misc`!)
        //    - Raw clip stays untouched in Library!
        let comp_cs2 = comp_dir.join("Clutch 4K.mp4");
        let comp_desk = comp_dir.join("Funny Moment.mp4");
        let comp_raw = comp_dir.join("raw_1.mp4");
        std::fs::copy(&raw_clip, &comp_cs2).unwrap();
        std::fs::copy(&raw_clip, &comp_desk).unwrap();
        std::fs::copy(&raw_clip, &comp_raw).unwrap();

        st.compress_jobs = vec![
            CompressJob {
                src: cut_cs2.clone(),
                name: "Clutch 4K".into(),
                kind: media::ClipKind::Cut,
                game: Some("cs2".into()),
                src_bytes: 200_000,
                dur: Some(2.0),
                status: JobStatus::Done { out: comp_cs2.clone(), bytes: 100_000, copied: false, archived: false },
            },
            CompressJob {
                src: cut_desk.clone(),
                name: "Funny Moment".into(),
                kind: media::ClipKind::Cut,
                game: Some("Desktop".into()),
                src_bytes: 200_000,
                dur: Some(2.0),
                status: JobStatus::Done { out: comp_desk.clone(), bytes: 100_000, copied: false, archived: false },
            },
            CompressJob {
                src: raw_clip.clone(),
                name: "raw_1".into(),
                kind: media::ClipKind::Raw,
                game: Some("Desktop".into()),
                src_bytes: 200_000,
                dur: Some(2.0),
                status: JobStatus::Done { out: comp_raw.clone(), bytes: 100_000, copied: false, archived: false },
            },
        ];

        st.mark_job_copied(&comp_cs2);
        st.mark_job_copied(&comp_desk);
        st.mark_job_copied(&comp_raw);
        st.poll_worker();

        let archived_cs2 = arch_dir.join("CS2").join("Clutch 4K.mp4");
        let archived_desk = arch_dir.join("-Misc").join("Funny Moment.mp4");
        assert!(archived_cs2.exists() && !cut_cs2.exists(), "CS2 cut should move into existing Archive/CS2");
        assert!(archived_desk.exists() && !cut_desk.exists(), "Desktop cut should move into existing Archive/-Misc");
        assert!(raw_clip.exists(), "Raw clip must NOT be moved to Archive");
        assert!(st.favorites.contains(&archived_cs2) && !st.favorites.contains(&cut_cs2), "Favorite should follow archived clip");
        assert_eq!(st.clips.len(), 1, "Library should now only contain the remaining raw clip");
        assert_eq!(st.archive_clips.len(), 4, "Archive should now show all 4 archived clips");
        assert!(matches!(st.compress_jobs[0].status, JobStatus::Done { archived: true, .. }));
        assert!(matches!(st.compress_jobs[1].status, JobStatus::Done { archived: true, .. }));
        assert!(matches!(st.compress_jobs[2].status, JobStatus::Done { archived: false, .. }));

        // Verify Archive tab renders cleanly with populated clips & 30+ game folders across narrow/wide sizes
        st.page = Page::Archive;
        for (w, h, k) in [(1120, 683, 1.0), (1280, 773, 1.0)] {
            let mut c = Canvas::new(w, h, k);
            st.resize(w, h, k);
            st.draw(&mut c);
        }

        st.close_player();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
