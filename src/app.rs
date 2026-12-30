//! The background daemon: headless recorder, KDE StatusNotifierItem tray + DBusMenu,
//! Wayland GlobalShortcuts portal + optional evdev Mouse 3/4/5 listener, Unix socket IPC,
//! watchdog, game watcher, Discord Rich Presence, crash rescue, and XDG autostart.

#![allow(dead_code)]

use crate::film;
use crate::recorder::{self, Config, Shared, STATE_RECORDING};
use crate::settings::{Key, Settings};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Reap any exited child processes spawned by the daemon so they never linger as `<defunct>` zombies.
fn reap_children() {
    if let Ok(mut list) = CHILDREN.lock() {
        list.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }
}

fn spawn_reaped(cmd: &mut Command) {
    reap_children();
    if let Ok(child) = cmd.spawn() {
        if let Ok(mut list) = CHILDREN.lock() {
            list.push(child);
        }
    }
}

pub const PAUSED: isize = 4;
/// The replay is off until a game opens.
pub const WAITING: isize = 5;

/// The replay runs this long after the last game closed. A clip of the end is still possible, and a game that
/// starts again, or that its launcher starts, does not lose the replay.
pub const GAME_GRACE: Duration = Duration::from_secs(30);

pub const CMD_SAVE: usize = 1;
pub const CMD_FOLDER: usize = 2;
pub const CMD_SETTINGS: usize = 3;
pub const CMD_AUTOSTART: usize = 5;
pub const CMD_QUIT: usize = 6;
pub const CMD_PAUSE: usize = 7;
pub const CMD_COVER: usize = 8;
pub const CMD_RECORD: usize = 9;

#[repr(C)]
struct OcKdeDbusOpaque {
    _private: [u8; 0],
}

type OcTrayCmdCb = extern "C" fn(cmd: c_int, userdata: *mut c_void);
type OcShortcutCb = extern "C" fn(shortcut_id: *const c_char, userdata: *mut c_void);

extern "C" {
    fn oc_kde_start(on_cmd: OcTrayCmdCb, on_shortcut: OcShortcutCb, userdata: *mut c_void) -> *mut OcKdeDbusOpaque;
    fn oc_kde_update_tray(
        k: *mut OcKdeDbusOpaque,
        state: c_int,
        filming: c_int,
        autostart: c_int,
        tooltip: *const c_char,
        status_label: *const c_char,
        save_label: *const c_char,
        rec_label: *const c_char,
    );
    fn oc_kde_set_shortcuts(
        k: *mut OcKdeDbusOpaque,
        count: c_int,
        ids: *const *const c_char,
        descs: *const *const c_char,
        trigs: *const *const c_char,
    );
    fn oc_kde_stop(k: *mut OcKdeDbusOpaque);
    pub fn oc_kde_notify(summary: *const c_char, body: *const c_char, urgent: c_int) -> c_int;
    pub fn oc_kde_notify_ex(
        summary: *const c_char,
        body: *const c_char,
        urgent: c_int,
        rgba: *const u8,
        img_w: c_int,
        img_h: c_int,
    ) -> c_int;
    pub fn oc_kde_notify_icon_changed();
}

pub fn exe() -> std::io::Result<PathBuf> {
    let p = std::env::current_exe()?;
    Ok(std::fs::canonicalize(&p).unwrap_or(p))
}

/// Persistent executable path: returns `$APPIMAGE` when running from an AppImage so autostart
/// and portable config point to the real `.AppImage` file instead of a temporary FUSE mount.
pub fn launch_exe() -> std::io::Result<PathBuf> {
    if let Some(ai) = std::env::var_os("APPIMAGE").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(ai));
    }
    exe()
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("quantize.sock")
}

fn lock_path() -> PathBuf {
    runtime_dir().join("quantize.lock")
}

/// Send a one-way IPC command to the running daemon.
pub fn ipc_send(cmd: &str) -> std::io::Result<String> {
    let mut s = UnixStream::connect(socket_path())?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(800)));
    writeln!(s, "{cmd}")?;
    s.flush()?;
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    Ok(resp.trim().to_string())
}

/// Query daemon status: `(state, filled_ms, size_kb, film_ms, keys_bad, record_bad, save_seq)`
/// `state`: 0 = not running, 1 = starting, 2 = recording, 3 = error, 4 = paused, 5 = waiting for a game.
pub fn ipc_status() -> (isize, u32, u32, u32, u32, bool, u32) {
    let Ok(r) = ipc_send("STATUS") else { return (0, 0, 0, 0, 0, false, 0) };
    let parts: Vec<&str> = r.split('|').collect();
    let g = |i: usize| parts.get(i).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (g(0) as isize, g(1), g(2), g(3), g(4), g(5) != 0, g(6))
}

/// Query live technical stats formatted as key=value lines for the Values page.
pub fn ipc_stats() -> String {
    ipc_send("STATS").unwrap_or_default()
}

// ---------------------------------------------------------------- XDG Autostart & Desktop Integration

static ICON_SVG: &[u8] = include_bytes!("../assets/icon.svg");
static ICON_32: &[u8] = include_bytes!("../assets/logo-32.png");
static ICON_64: &[u8] = include_bytes!("../assets/logo-64.png");
static ICON_256: &[u8] = include_bytes!("../assets/logo-256.png");
static ICON_512: &[u8] = include_bytes!("../assets/logo.png");

fn xdg_dir(env_key: &str, fallback_rel: &str) -> PathBuf {
    std::env::var_os(env_key)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback_rel)))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn autostart_path() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("autostart").join("quantize.desktop")
}

fn desktop_exec_quote(exe: &std::path::Path) -> String {
    let raw = exe.to_string_lossy();
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn autostart_desktop_content(exe: &std::path::Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Quantize\nComment=Instant replay clipper\nExec={}\nIcon=quantize\nTerminal=false\nCategories=AudioVideo;Recorder;\nX-GNOME-Autostart-enabled=true\nX-KDE-autostart-phase=2\n",
        desktop_exec_quote(exe)
    )
}

fn app_desktop_content(exe: &std::path::Path) -> String {
    let q = desktop_exec_quote(exe);
    format!(
        "[Desktop Entry]\nType=Application\nName=Quantize\nGenericName=Game Clipping & Clip Editor\nComment=Lightweight native replay buffer, continuous recorder, and lossless clip editor\nExec={q} --ui\nIcon=quantize\nTerminal=false\nCategories=AudioVideo;Video;Recorder;AudioVideoEditing;\nKeywords=clip;clips;replay;shadowplay;record;screen;edit;editor;trim;post;discord;nvenc;vaapi;pipewire;quantize;\nStartupWMClass=quantize\nActions=SaveClip;StartDaemon;\n\n[Desktop Action SaveClip]\nName=Save Replay Clip\nExec={q} --save\n\n[Desktop Action StartDaemon]\nName=Start Background Recorder\nExec={q}\n"
    )
}

fn write_bytes_if_changed(path: &std::path::Path, bytes: &[u8]) -> bool {
    if let Ok(existing) = std::fs::read(path) {
        if existing == bytes {
            return false;
        }
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, bytes).is_ok()
    }
}

fn install_desktop_files(
    data_home: &std::path::Path,
    config_home: &std::path::Path,
    exe: &std::path::Path,
) -> bool {
    let mut changed = false;
    let icons = data_home.join("icons").join("hicolor");
    for (rel, bytes) in [
        ("32x32/apps/quantize.png", ICON_32),
        ("64x64/apps/quantize.png", ICON_64),
        ("256x256/apps/quantize.png", ICON_256),
        ("512x512/apps/quantize.png", ICON_512),
        ("scalable/apps/quantize.svg", ICON_SVG),
    ] {
        if write_bytes_if_changed(&icons.join(rel), bytes) {
            changed = true;
        }
    }

    let desktop_path = data_home.join("applications").join("quantize.desktop");
    let desktop_body = app_desktop_content(exe);
    if write_bytes_if_changed(&desktop_path, desktop_body.as_bytes()) {
        changed = true;
    }

    // Keep an existing autostart entry pointing to the current AppImage/binary path
    let autostart = config_home.join("autostart").join("quantize.desktop");
    if autostart.exists() {
        let body = autostart_desktop_content(exe);
        if write_bytes_if_changed(&autostart, body.as_bytes()) {
            changed = true;
        }
    }
    changed
}

/// Is this an update that AppImageLauncher took from the updater of versions up to 0.4.4? It renamed
/// `Quantize.AppImage-update` to `Quantize_<md5>.AppImage-update`, so the updater never found it again.
fn is_lost_update(exe: &std::path::Path, file: &std::path::Path) -> bool {
    let (Some(stem), Some(ext)) = (exe.file_stem(), exe.extension()) else { return false };
    let (stem, ext) = (stem.to_string_lossy(), ext.to_string_lossy());
    file.parent() == exe.parent()
        && file
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(&*stem)?.strip_prefix('_')?.strip_suffix("-update")?.strip_suffix(&*ext)?.strip_suffix('.'))
            .is_some_and(|md5| md5.len() == 32 && md5.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Remove the extra menu entries AppImageLauncher made for this AppImage and for lost updates, with
/// their icons and the lost files. It skips versions from 0.4.5 on but keeps what it made before.
/// Entries of other Quantize copies stay.
fn remove_duplicate_entries(data_home: &std::path::Path, exe: &std::path::Path) -> bool {
    let list = |dir: &std::path::Path| {
        std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>()
    };
    let mut changed = false;
    for entry in list(&data_home.join("applications")) {
        let Some(id) = entry
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("appimagekit_")?.strip_suffix(".desktop")?.split('-').next())
            .filter(|id| id.len() == 32)
        else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&entry) else { continue };
        let Some(target) = text.lines().find_map(|l| l.strip_prefix("TryExec=")).map(std::path::Path::new) else {
            continue;
        };
        if (target != exe && !is_lost_update(exe, target)) || std::fs::remove_file(&entry).is_err() {
            continue;
        }
        changed = true;
        for size in list(&data_home.join("icons").join("hicolor")) {
            for ext in ["png", "svg"] {
                let _ = std::fs::remove_file(size.join("apps").join(format!("appimagekit_{id}_quantize.{ext}")));
            }
        }
    }
    if let Some(dir) = exe.parent() {
        for file in list(dir).iter().filter(|f| is_lost_update(exe, f)) {
            let _ = std::fs::remove_file(file);
        }
    }
    changed
}

/// Automatically install/update XDG icons & `.desktop` launcher for AppImage / standalone installs
/// so KDE Plasma (Wayland/X11) and other Linux desktops immediately show the Quantize icon.
pub fn ensure_desktop_integration() {
    let Ok(exe) = launch_exe() else { return };
    if std::env::var_os("QUANTIZE_PORTABLE").is_some() {
        return;
    }
    if let Some(dir) = exe.parent() {
        if dir.join("quantize.ini").exists() {
            return;
        }
    }
    // Skip temporary/test binaries and system-packaged /usr/bin installs
    if exe.starts_with("/tmp") || exe.starts_with("/var/tmp") {
        return;
    }
    if exe == std::path::Path::new("/usr/bin/quantize")
        && std::path::Path::new("/usr/share/applications/quantize.desktop").exists()
    {
        return;
    }

    let data_home = xdg_dir("XDG_DATA_HOME", ".local/share");
    let config_home = xdg_dir("XDG_CONFIG_HOME", ".config");
    let cache_home = xdg_dir("XDG_CACHE_HOME", ".cache");
    let removed = remove_duplicate_entries(&data_home, &exe);
    if install_desktop_files(&data_home, &config_home, &exe) || removed {
        std::thread::spawn(move || {
            let _ = std::fs::remove_file(cache_home.join("icon-cache.kcache"));
            let hicolor = data_home.join("icons").join("hicolor");
            let apps = data_home.join("applications");
            let _ = Command::new("gtk-update-icon-cache")
                .args(["-f", "-t"])
                .arg(&hicolor)
                .output();
            let _ = Command::new("update-desktop-database").arg(&apps).output();
            let ran6 = Command::new("kbuildsycoca6").arg("--noincremental").output().is_ok();
            if !ran6 {
                let _ = Command::new("kbuildsycoca5").arg("--noincremental").output();
            }
            unsafe {
                oc_kde_notify_icon_changed();
            }
        });
    }
}

pub fn autostart_is_on() -> bool {
    autostart_path().exists()
}

pub fn set_autostart(on: bool) {
    let p = autostart_path();
    if on {
        let exe = launch_exe().unwrap_or_else(|_| PathBuf::from("quantize"));
        let content = autostart_desktop_content(&exe);
        let _ = crate::settings::write_whole(&p, &content);
    } else {
        let _ = std::fs::remove_file(&p);
    }
}

/// True if user cannot read any `/dev/input/event*` node (needed only for Mouse 3/4/5 global bindings on Wayland).
pub fn mouse_needs_input_group() -> bool {
    let Ok(rd) = std::fs::read_dir("/dev/input") else { return true };
    let mut saw_event = false;
    for e in rd.flatten() {
        let name = e.file_name();
        if name.to_string_lossy().starts_with("event") {
            saw_event = true;
            if File::open(e.path()).is_ok() {
                return false;
            }
        }
    }
    saw_event
}

fn popup(kind: &str, arg: Option<&str>, screen: &str) {
    if let Ok(exe) = exe() {
        let mut c = Command::new(exe);
        c.arg("--toast").arg(kind);
        if !screen.is_empty() {
            c.env(crate::toast::SCREEN, screen);
        }
        if let Some(a) = arg {
            c.arg(a);
        }
        spawn_reaped(&mut c);
    }
}

fn open_folder(folder: &std::path::Path) {
    let _ = std::fs::create_dir_all(folder);
    spawn_reaped(Command::new("xdg-open").arg(folder));
}

pub fn open_ui(extra: &[&str]) {
    if let Ok(exe) = exe() {
        spawn_reaped(Command::new(exe).arg("--ui").args(extra));
    }
}

// ---------------------------------------------------------------- evdev Mouse 3/4/5 listener

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

const EV_KEY: u16 = 1;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const KEY_LEFTCTRL: u16 = 29;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTALT: u16 = 100;
const KEY_LEFTMETA: u16 = 125;
const KEY_RIGHTMETA: u16 = 126;

fn spawn_evdev_mouse(keys: Vec<(usize, Key)>, tx: Sender<DaemonEvent>, quit: Arc<AtomicBool>) {
    if keys.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let Ok(rd) = std::fs::read_dir("/dev/input") else { return };
        let mut files: Vec<File> = Vec::new();
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("event") {
                if let Ok(f) = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(e.path()) {
                    files.push(f);
                }
            }
        }
        if files.is_empty() {
            return;
        }
        let mut mods = 0u32;
        let mut buf = [InputEvent::default(); 16];
        let ev_sz = std::mem::size_of::<InputEvent>();
        while !quit.load(Ordering::Relaxed) {
            let mut pfds: Vec<libc::pollfd> = files
                .iter()
                .map(|f| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 })
                .collect();
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 100) };
            if rc <= 0 {
                continue;
            }
            for (pfd, f) in pfds.iter().zip(files.iter_mut()) {
                if pfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                let raw = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * ev_sz) };
                if let Ok(n) = f.read(raw) {
                    for ev in &buf[..n / ev_sz] {
                        if ev.type_ != EV_KEY {
                            continue;
                        }
                        let down = ev.value != 0;
                        let bit = match ev.code {
                            KEY_LEFTALT | KEY_RIGHTALT => Some(1),
                            KEY_LEFTCTRL | KEY_RIGHTCTRL => Some(2),
                            KEY_LEFTSHIFT | KEY_RIGHTSHIFT => Some(4),
                            KEY_LEFTMETA | KEY_RIGHTMETA => Some(8),
                            _ => None,
                        };
                        if let Some(b) = bit {
                            if down { mods |= b; } else { mods &= !b; }
                            continue;
                        }
                        if ev.value == 1 {
                            let vk = match ev.code {
                                BTN_MIDDLE => Some(4),
                                BTN_SIDE => Some(5),
                                BTN_EXTRA => Some(6),
                                _ => None,
                            };
                            if let Some(vk) = vk {
                                for &(idx, k) in &keys {
                                    if k.vk == vk && k.mods == mods {
                                        let _ = tx.send(DaemonEvent::Hotkey(idx));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });
}

// ---------------------------------------------------------------- Daemon Loop

enum DaemonEvent {
    Command(usize),
    Hotkey(usize), // 0..KEYS = clip key, 9 = record key
    SaveArg(u32),
    Reload,
    Saved(Option<PathBuf>),
    Film(usize),
    Query(String, mpsc::Sender<String>),
}

extern "C" fn on_tray_cmd(cmd: c_int, userdata: *mut c_void) {
    if userdata.is_null() { return; }
    let tx = unsafe { &*(userdata as *const Sender<DaemonEvent>) };
    let _ = tx.send(DaemonEvent::Command(cmd as usize));
}

extern "C" fn on_shortcut(id: *const c_char, userdata: *mut c_void) {
    if id.is_null() || userdata.is_null() { return; }
    let tx = unsafe { &*(userdata as *const Sender<DaemonEvent>) };
    let s = unsafe { CStr::from_ptr(id).to_string_lossy() };
    if s == "record" {
        let _ = tx.send(DaemonEvent::Hotkey(CMD_RECORD));
    } else if let Some(idx) = s.strip_prefix("save_").and_then(|n| n.parse::<usize>().ok()) {
        let _ = tx.send(DaemonEvent::Hotkey(idx));
    }
}

struct Daemon {
    settings: Settings,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    paused: bool,
    /// The recorder runs without a game until the user has picked a screen, so the picker does not open over a game.
    picking: bool,
    film_asked: bool,
    later: bool,
    guard: recorder::Guard,
    watch: crate::games::Watch,
    discord: Option<crate::discord::Status>,
    playing: Option<crate::discord::Playing>,
    no_cover: Vec<String>,
    mouse_quit: Option<Arc<AtomicBool>>,
    kde: *mut OcKdeDbusOpaque,
    tx: Sender<DaemonEvent>,
    save_seq: u32,
}

impl Daemon {
    fn config(&self) -> Config {
        let s = &self.settings;
        Config {
            fps: s.fps,
            clip_seconds: s.longest(),
            rc: crate::encoder::RateControl::Quality(s.quality),
            quality: Some(s.quality),
            codec: crate::encoder::VideoCodec::from_u32(s.codec),
            speed: crate::encoder::EncoderSpeed::from_u32(s.enc_preset),
            height: s.height,
            folder: s.folder.clone(),
            desktop_audio: s.desktop_audio,
            mic: s.mic,
            sound_device: s.sound_device.clone(),
            mic_device: s.mic_device.clone(),
            audio_tracks: s.audio_tracks,
            track_devices: s.track_devices.clone(),
            disk: s.disk,
            test: false,
            probe: 0,
            trim: true,
            no_fill: false,
            no_direct: false,
            no_shader: false,
        }
    }

    fn naming(&self) -> recorder::Naming {
        recorder::Naming {
            pattern: self.settings.name.clone(),
            date: self.settings.date,
            folders: self.settings.folders,
        }
    }

    fn filming(&self) -> bool {
        self.shared.film.load(Ordering::Relaxed) || self.shared.film_ms.load(Ordering::Relaxed) > 0
    }

    fn state_code(&self) -> isize {
        if self.paused {
            PAUSED
        } else if self.thread.is_none() {
            WAITING
        } else {
            self.shared.state.load(Ordering::Relaxed) as isize + 1
        }
    }

    fn new_shared(&self) -> Arc<Shared> {
        let shared = Shared::new();
        *shared.name.lock().unwrap() = self.naming();
        *shared.screen.lock().unwrap() = self.settings.screen.clone();
        shared.mic_volume.store(self.settings.mic_volume, Ordering::Relaxed);
        let tx1 = self.tx.clone();
        *shared.on_saved.lock().unwrap() = Some(Box::new(move |p| {
            let _ = tx1.send(DaemonEvent::Saved(p));
        }));
        let tx2 = self.tx.clone();
        *shared.on_film.lock().unwrap() = Some(Box::new(move |w| {
            let _ = tx2.send(DaemonEvent::Film(w));
        }));
        shared
    }

    fn start_recorder(&mut self) {
        self.shared = self.new_shared();
        let cfg = self.config();
        let sh = self.shared.clone();
        self.thread = Some(std::thread::spawn(move || recorder::run(cfg, sh)));
        self.guard = recorder::Guard::default();
    }

    fn stop_recorder(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    fn restart_recorder(&mut self) {
        self.stop_recorder();
        self.start_recorder();
    }

    /// Must the recorder run now?
    fn wanted(&self) -> bool {
        !self.paused && (!self.settings.on_game || self.picking || self.filming() || self.watch.open(GAME_GRACE))
    }

    /// Start or stop the recorder when the games, the settings or the pause need it. True after a start.
    fn sync_recorder(&mut self) -> bool {
        let tried = self.shared.state.load(Ordering::Relaxed) == STATE_RECORDING || self.shared.fails.load(Ordering::Relaxed) > 0;
        self.picking &= !(self.thread.is_some() && tried);
        let want = self.wanted();
        if want == self.thread.is_some() {
            return false;
        }
        if want {
            self.start_recorder();
            self.watch.forget_past();
        } else {
            self.stop_recorder();
            self.shared = self.new_shared();
            self.later = false;
        }
        if self.settings.on_game && !self.paused {
            crate::log::note(if want { "The replay starts" } else { "The replay stops, no game is open" });
        }
        self.update_tray();
        want
    }

    fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        self.sync_recorder();
        self.update_tray();
    }

    fn bind_shortcuts(&mut self) {
        // 1. Wayland GlobalShortcuts portal for keyboard shortcuts
        let mut ids = Vec::new();
        let mut descs = Vec::new();
        let mut trigs = Vec::new();
        for (i, k) in self.settings.keys().into_iter().enumerate() {
            if let Some(tr) = k.xdg_trigger() {
                ids.push(CString::new(format!("save_{i}")).unwrap());
                descs.push(CString::new(format!("Save last {} clip", crate::ui::length_short(k.seconds))).unwrap());
                trigs.push(CString::new(tr).unwrap());
            }
        }
        if let Some(r) = self.settings.record() {
            if let Some(tr) = r.xdg_trigger() {
                ids.push(CString::new("record").unwrap());
                descs.push(CString::new("Start / stop recording").unwrap());
                trigs.push(CString::new(tr).unwrap());
            }
        }
        let id_p: Vec<*const c_char> = ids.iter().map(|c| c.as_ptr()).collect();
        let desc_p: Vec<*const c_char> = descs.iter().map(|c| c.as_ptr()).collect();
        let trig_p: Vec<*const c_char> = trigs.iter().map(|c| c.as_ptr()).collect();
        unsafe {
            oc_kde_set_shortcuts(self.kde, ids.len() as c_int, id_p.as_ptr(), desc_p.as_ptr(), trig_p.as_ptr());
        }

        // 2. evdev listener for Mouse 3/4/5 bindings
        if let Some(q) = self.mouse_quit.take() {
            q.store(true, Ordering::Relaxed);
        }
        let mut mkeys: Vec<(usize, Key)> = self
            .settings
            .keys()
            .into_iter()
            .enumerate()
            .filter(|(_, k)| k.is_mouse())
            .collect();
        if let Some(r) = self.settings.record().filter(|k| k.is_mouse()) {
            mkeys.push((CMD_RECORD, r));
        }
        if !mkeys.is_empty() {
            let q = Arc::new(AtomicBool::new(false));
            self.mouse_quit = Some(q.clone());
            spawn_evdev_mouse(mkeys, self.tx.clone(), q);
        }
    }

    fn update_tray(&self) {
        let state = self.state_code() as c_int;
        let filming = self.filming();
        let status_label = match state {
            2 if filming => format!("Recording · {}", crate::ui::clock((self.shared.film_ms.load(Ordering::Relaxed) / 1000) as f64)),
            2 => format!("Replay on · {}", self.settings.keys_text()),
            4 => "Replay paused".into(),
            5 => "Waiting for a game".into(),
            3 => "No signal · Retrying".into(),
            _ => "Starting...".into(),
        };
        let save_label = format!("Save clip ({})", self.settings.hotkey_name());
        let rec_label = if filming {
            "Stop recording".into()
        } else if let Some(r) = self.settings.record() {
            format!("Start recording ({})", r.name())
        } else {
            "Start recording".into()
        };
        let c_tip = CString::new(status_label.as_str()).unwrap_or_default();
        let c_st = CString::new(status_label.as_str()).unwrap_or_default();
        let c_sv = CString::new(save_label.as_str()).unwrap_or_default();
        let c_rc = CString::new(rec_label.as_str()).unwrap_or_default();
        unsafe {
            oc_kde_update_tray(
                self.kde,
                state,
                filming as c_int,
                autostart_is_on() as c_int,
                c_tip.as_ptr(),
                c_st.as_ptr(),
                c_sv.as_ptr(),
                c_rc.as_ptr(),
            );
        }
    }

    fn trigger_save(&mut self, seconds: u32) {
        if self.state_code() == WAITING {
            popup("nogame", None, &self.settings.screen);
            return;
        }
        if self.paused || self.shared.state.load(Ordering::Relaxed) != STATE_RECORDING {
            return;
        }
        let sec = if seconds == 0 { self.settings.clip_seconds } else { seconds };
        let g = self.watch.game((sec as usize / 2).max(1));
        *self.shared.game.lock().unwrap() = g;
        self.shared.save.store(sec, Ordering::Relaxed);
    }

    fn toggle_record(&mut self) {
        if self.paused {
            return;
        }
        let now = self.shared.film.load(Ordering::Relaxed);
        if !now {
            if self.thread.is_none() {
                self.start_recorder();
            }
            self.film_asked = true;
            *self.shared.film_game.lock().unwrap() = self.watch.playing.as_ref().map(|p| p.name.clone());
        }
        self.shared.film.store(!now, Ordering::Relaxed);
        self.update_tray();
    }

    fn reload_settings(&mut self) {
        let new = Settings::load();
        crate::log::set(new.log);
        crate::log::changes(&self.settings, &new);
        let restarts = self.settings.restarts(&new);
        self.settings = new;
        *self.shared.name.lock().unwrap() = self.naming();
        self.shared.mic_volume.store(self.settings.mic_volume, Ordering::Relaxed);
        self.watch.set_own(&self.settings.games);
        self.bind_shortcuts();
        if restarts && self.thread.is_some() {
            if self.filming() {
                self.later = true;
            } else {
                self.restart_recorder();
            }
        }
        self.sync_recorder();
        if !self.settings.discord {
            self.discord = None;
            self.playing = None;
        }
        self.update_tray();
    }

    fn sync_discord(&mut self) {
        if !self.settings.discord {
            return;
        }
        if let Some(g) = &self.watch.playing {
            let cover = crate::discord::cover(&g.name).unwrap_or_default();
            if cover.is_empty() && !self.no_cover.contains(&g.name) {
                self.no_cover.push(g.name.clone());
                if let Ok(exe) = exe() {
                    spawn_reaped(Command::new(exe).args(["--cover", &g.name, &g.exe]));
                }
            }
            let p = crate::discord::Playing { game: g.name.clone(), since: g.since, cover };
            if self.playing.as_ref() != Some(&p) {
                self.playing = Some(p.clone());
                self.discord.get_or_insert_with(crate::discord::Status::new).show(Some(p));
            }
        } else if self.playing.take().is_some() {
            if let Some(d) = &self.discord {
                d.show(None);
            }
        }
    }

    fn format_stats(&self) -> String {
        let s = self.shared.stats.lock().unwrap().clone();
        format!(
            "game={}\nscreen={}\nsource={}x{}@{:.0}\nvideo={}x{}@{}\nencoder={}\nconversion={}\nlimit={}\nms={}\nframes={}\nlate={}\nimages={}\nencoded={}\nbytes={}\nring={}\nram={}\ndisk={}\nlost={}\nsound={}\ntracks={}\ndev0={}\ndev1={}\nopens={}\njumps={}\nsaved_ms={}\nsaved_bytes={}\n",
            self.watch.playing.as_ref().map_or("", |g| &g.name),
            s.screen, s.source.0, s.source.1, s.source.2,
            s.video.0, s.video.1, s.video.2,
            s.encoder, s.conversion, s.limit, s.ms,
            s.frames, s.late, s.images, s.encoded, s.bytes,
            s.ring, s.ram, s.disk as u8, s.lost,
            s.sound, s.tracks, s.devices[0], s.devices[1],
            s.opens, s.jumps, s.saved.0, s.saved.1
        )
    }
}

/// Start the Unix domain socket IPC server thread.
fn start_ipc_server(tx: Sender<DaemonEvent>, quit: Arc<AtomicBool>) {
    let sock = socket_path();
    let _ = std::fs::remove_file(&sock);
    let Ok(listener) = UnixListener::bind(&sock) else { return };
    let _ = listener.set_nonblocking(true);
    std::thread::spawn(move || {
        while !quit.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut line = String::new();
                    let mut reader = BufReader::new(&stream);
                    if reader.read_line(&mut line).is_ok() {
                        let cmd = line.trim();
                        let (rtx, rrx) = mpsc::channel();
                        if tx.send(DaemonEvent::Query(cmd.to_string(), rtx)).is_ok() {
                            if let Ok(ans) = rrx.recv_timeout(Duration::from_millis(800)) {
                                let _ = stream.write_all(ans.as_bytes());
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        let _ = std::fs::remove_file(&sock);
    });
}

/// Wait until no recorder holds the single-instance lock. False if one still does after `most`.
pub fn wait_until_stopped(most: Duration) -> bool {
    let Ok(f) = File::options().read(true).write(true).create(true).open(lock_path()) else { return true };
    let t = Instant::now();
    // Closing the file gives the lock back
    while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        if t.elapsed() >= most {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Main daemon entry point (`quantize [--again] [--paused]`).
pub fn run(again: bool, paused: bool) {
    // Single-instance check via flock
    let lock_f = match File::options().read(true).write(true).create(true).open(lock_path()) {
        Ok(f) => f,
        Err(_) => return,
    };
    if unsafe { libc::flock(lock_f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        // Already running! Open the UI window instead.
        if !again {
            open_ui(&[]);
        }
        return;
    }

    ensure_desktop_integration();

    let settings = Settings::load();
    crate::log::begin(if again { "Daemon restarted" } else { "Daemon started" }, &settings);

    let (tx, rx): (Sender<DaemonEvent>, Receiver<DaemonEvent>) = mpsc::channel();
    let tx_box = Box::new(tx.clone());
    let tx_ptr = Box::into_raw(tx_box) as *mut c_void;
    let kde = unsafe { oc_kde_start(on_tray_cmd, on_shortcut, tx_ptr) };

    let ipc_quit = Arc::new(AtomicBool::new(false));
    start_ipc_server(tx.clone(), ipc_quit.clone());

    let mut d = Daemon {
        settings,
        shared: Shared::new(),
        thread: None,
        paused,
        picking: false,
        film_asked: false,
        later: false,
        guard: recorder::Guard::default(),
        watch: crate::games::Watch::default(),
        discord: None,
        playing: None,
        no_cover: vec![],
        mouse_quit: None,
        kde,
        tx: tx.clone(),
        save_seq: 0,
    };
    d.watch.set_own(&d.settings.games);
    d.bind_shortcuts();

    d.shared = d.new_shared();
    d.watch.look(1);
    let no_screen = std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) && d.settings.restore_token.is_empty();
    d.picking = d.settings.on_game && no_screen;
    d.sync_recorder();
    // Rescue any interrupted continuous recordings left by a crash/power cut
    film::rescue_later(d.settings.folder.clone(), d.naming(), d.shared.clone());

    d.update_tray();
    if !again && !paused {
        popup(if d.wanted() && !d.picking { "ready" } else { "waiting" }, None, &d.settings.screen);
    }

    let mut last_tick = Instant::now();
    let mut last_update = Instant::now();
    let mut first_update_done = false;

    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ev) => match ev {
                DaemonEvent::Command(cmd) => match cmd {
                    CMD_SAVE => d.trigger_save(0),
                    CMD_RECORD => d.toggle_record(),
                    CMD_PAUSE => d.toggle_pause(),
                    CMD_SETTINGS => open_ui(&[]),
                    CMD_FOLDER => open_folder(&d.settings.folder),
                    CMD_AUTOSTART => {
                        set_autostart(!autostart_is_on());
                        d.update_tray();
                    }
                    CMD_COVER => d.sync_discord(),
                    CMD_QUIT => break,
                    _ => {}
                },
                DaemonEvent::Hotkey(idx) => {
                    if idx == CMD_RECORD {
                        d.toggle_record();
                    } else if let Some(k) = d.settings.keys().get(idx).copied() {
                        d.trigger_save(k.seconds);
                    }
                }
                DaemonEvent::SaveArg(sec) => d.trigger_save(sec),
                DaemonEvent::Reload => d.reload_settings(),
                DaemonEvent::Saved(path) => {
                    if let Some(p) = path {
                        d.save_seq = d.save_seq.wrapping_add(1);
                        popup("saved", Some(&p.to_string_lossy()), &d.settings.screen);
                        if d.settings.limit_gb > 0 {
                            if let Ok(exe) = exe() {
                                spawn_reaped(Command::new(exe).arg("--tidy"));
                            }
                        }
                    } else {
                        popup("failed", None, &d.settings.screen);
                    }
                    d.update_tray();
                }
                DaemonEvent::Film(what) => {
                    let screen = d.settings.screen.clone();
                    match what {
                        film::STARTED => {
                            if d.film_asked {
                                d.film_asked = false;
                                popup("filming", None, &screen);
                            }
                        }
                        film::SAVED => {
                            d.save_seq = d.save_seq.wrapping_add(1);
                            let p = film::done(film::SAVED);
                            popup("filmed", p.as_ref().map(|x| x.to_str().unwrap_or("")), &screen);
                        }
                        film::FULL => {
                            d.save_seq = d.save_seq.wrapping_add(1);
                            let p = film::done(film::FULL);
                            popup("filmfull", p.as_ref().map(|x| x.to_str().unwrap_or("")), &screen);
                        }
                        film::KEPT => popup("filmkept", None, &screen),
                        film::FAILED => popup("filmfailed", None, &screen),
                        _ => {}
                    }
                    if d.later && !d.filming() {
                        d.later = false;
                        if d.thread.is_some() {
                            d.restart_recorder();
                        }
                    }
                    d.update_tray();
                }
                DaemonEvent::Query(cmd, reply) => {
                    let ans = if cmd == "STATUS" {
                        format!(
                            "{}|{}|{}|{}|0|0|{}",
                            d.state_code(),
                            d.shared.filled.load(Ordering::Relaxed),
                            d.shared.size.load(Ordering::Relaxed),
                            d.shared.film_ms.load(Ordering::Relaxed),
                            d.save_seq,
                        )
                    } else if cmd == "STATS" {
                        d.format_stats()
                    } else if cmd == "PING" {
                        "OK".into()
                    } else if cmd == "RELOAD" {
                        d.reload_settings();
                        "OK".into()
                    } else if cmd == "RESET_SCREEN" {
                        d.settings.restore_token.clear();
                        let _ = d.settings.save();
                        if d.thread.is_some() {
                            d.restart_recorder();
                        }
                        // Ask now, also when no game is open
                        d.picking = d.settings.on_game;
                        d.sync_recorder();
                        "OK".into()
                    } else if cmd == "PAUSE" {
                        d.toggle_pause();
                        "OK".into()
                    } else if cmd == "RECORD" {
                        d.toggle_record();
                        "OK".into()
                    } else if cmd == "COVER" {
                        d.sync_discord();
                        "OK".into()
                    } else if cmd == "QUIT" {
                        let _ = reply.send("OK".into());
                        break;
                    } else if let Some(rest) = cmd.strip_prefix("SAVE") {
                        let sec = rest.trim().parse::<u32>().unwrap_or(0);
                        d.trigger_save(sec);
                        "OK".into()
                    } else {
                        "ERR".into()
                    };
                    let _ = reply.send(ans);
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // 2-second watchdog, child reaping, game watcher, Discord RPC, and daily update check
        if last_tick.elapsed() >= Duration::from_secs(2) {
            last_tick = Instant::now();
            reap_children();
            d.watch.look((d.settings.longest() as usize / 2).max(1));
            *d.shared.film_game.lock().unwrap() = d.watch.playing.as_ref().map(|g| g.name.clone());
            d.sync_discord();
            if d.sync_recorder() && d.watch.playing.is_some() {
                popup("ready", None, &d.settings.screen);
            }

            if d.thread.is_some() {
                let st = d.shared.state.load(Ordering::Relaxed);
                let fails = d.shared.fails.load(Ordering::Relaxed);
                let beat = d.shared.beat.load(Ordering::Relaxed);
                match d.guard.look(st, fails, beat) {
                    Some(recorder::Alarm::Stopped) => {
                        popup("stopped", None, &d.settings.screen);
                        d.update_tray();
                    }
                    Some(recorder::Alarm::Again) => {
                        popup("again", None, &d.settings.screen);
                        d.update_tray();
                    }
                    Some(recorder::Alarm::Hangs) => {
                        crate::log::fault("Recorder watchdog: thread hung, restarting recorder");
                        d.shared.quit.store(true, Ordering::Relaxed);
                        d.thread.take();
                        d.start_recorder();
                        d.update_tray();
                    }
                    None => {}
                }
            }

            if d.settings.updates {
                let due = (!first_update_done && last_update.elapsed() >= Duration::from_secs(60))
                    || last_update.elapsed() >= Duration::from_secs(24 * 3600);
                if due {
                    first_update_done = true;
                    last_update = Instant::now();
                    if let Ok(exe) = exe() {
                        spawn_reaped(Command::new(exe).arg("--update"));
                    }
                }
            }
        }
    }

    ipc_quit.store(true, Ordering::Relaxed);
    if let Some(q) = d.mouse_quit.take() {
        q.store(true, Ordering::Relaxed);
    }
    d.stop_recorder();
    recorder::wait_for_saves(Duration::from_secs(10));
    reap_children();
    unsafe {
        oc_kde_stop(d.kde);
        drop(Box::from_raw(tx_ptr as *mut Sender<DaemonEvent>));
    }
    drop(lock_f);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_integration_installs_and_updates_icons() {
        let root = std::env::temp_dir().join(format!("quantize-desktop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("share");
        let cfg = root.join("config");
        let exe = PathBuf::from("/home/tester/Applications/Quantize-x86_64.AppImage");

        // Fresh install writes all icons and .desktop entry
        assert!(install_desktop_files(&data, &cfg, &exe));
        for rel in [
            "icons/hicolor/32x32/apps/quantize.png",
            "icons/hicolor/64x64/apps/quantize.png",
            "icons/hicolor/256x256/apps/quantize.png",
            "icons/hicolor/512x512/apps/quantize.png",
            "icons/hicolor/scalable/apps/quantize.svg",
            "applications/quantize.desktop",
        ] {
            assert!(data.join(rel).exists(), "missing {rel}");
        }
        let desktop = std::fs::read_to_string(data.join("applications/quantize.desktop")).unwrap();
        assert!(desktop.contains("Icon=quantize"));
        assert!(desktop.contains("StartupWMClass=quantize"));
        assert!(desktop.contains("Exec=\"/home/tester/Applications/Quantize-x86_64.AppImage\" --ui"));
        assert!(!cfg.join("autostart/quantize.desktop").exists());

        // Second run is a no-op
        assert!(!install_desktop_files(&data, &cfg, &exe));

        // Stale icon or stale autostart path gets refreshed automatically
        std::fs::write(data.join("icons/hicolor/256x256/apps/quantize.png"), b"old-icon").unwrap();
        let autostart = cfg.join("autostart/quantize.desktop");
        std::fs::create_dir_all(autostart.parent().unwrap()).unwrap();
        std::fs::write(&autostart, "[Desktop Entry]\nExec=/old/Quantize-0.3.0.AppImage\n").unwrap();
        assert!(install_desktop_files(&data, &cfg, &exe));
        assert_eq!(std::fs::read(data.join("icons/hicolor/256x256/apps/quantize.png")).unwrap(), ICON_256);
        let auto_txt = std::fs::read_to_string(&autostart).unwrap();
        assert!(auto_txt.contains("Exec=\"/home/tester/Applications/Quantize-x86_64.AppImage\""));
        assert!(auto_txt.contains("X-KDE-autostart-phase=2"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_menu_entries_are_removed() {
        let root = std::env::temp_dir().join(format!("quantize-duplicates-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (data, dir) = (root.join("share"), root.join("Applications"));
        let (apps, icons) = (data.join("applications"), data.join("icons/hicolor/256x256/apps"));
        for d in [&apps, &icons, &dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|x| x.repeat(32));
        let exe = dir.join("Quantize-0.3.1-x86_64.AppImage");
        let lost = dir.join(format!("Quantize-0.3.1-x86_64_{b}.AppImage-update"));
        // Another copy the user integrated, another app, and an update being downloaded
        let copy = dir.join(format!("Quantize-0.4.0-x86_64_{c}.AppImage"));
        let other = dir.join("Other.AppImage");
        let update = dir.join("Quantize-0.3.1-x86_64.AppImage-update");
        for f in [&exe, &lost, &copy, &other, &update] {
            std::fs::write(f, "x").unwrap();
        }
        let entry = |id: &str| apps.join(format!("appimagekit_{id}-Quantize.desktop"));
        let icon = |id: &str| icons.join(format!("appimagekit_{id}_quantize.png"));
        for (id, target) in [(&a, &exe), (&b, &lost), (&c, &copy), (&d, &other)] {
            let t = target.display();
            std::fs::write(entry(id), format!("[Desktop Entry]\nName=Quantize (1)\nExec={t} --ui\nTryExec={t}\n")).unwrap();
            std::fs::write(icon(id), "x").unwrap();
        }
        std::fs::write(apps.join("quantize.desktop"), app_desktop_content(&exe)).unwrap();

        assert!(remove_duplicate_entries(&data, &exe));
        for id in [&a, &b] {
            assert!(!entry(id).exists() && !icon(id).exists());
        }
        for id in [&c, &d] {
            assert!(entry(id).exists() && icon(id).exists());
        }
        assert!(!lost.exists());
        assert!(exe.exists() && copy.exists() && other.exists() && update.exists());
        assert!(apps.join("quantize.desktop").exists());
        assert!(!remove_duplicate_entries(&data, &exe));

        let _ = std::fs::remove_dir_all(&root);
    }
}
