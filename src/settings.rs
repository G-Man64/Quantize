//! Settings. Stored in `quantize.ini` in `$XDG_CONFIG_HOME/quantize` (or next to the
//! executable in portable mode).

use std::path::{Path, PathBuf};

/// Local wall-clock time (replaces Win32 SYSTEMTIME without extra dependencies).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub millisecond: u16,
}

impl LocalTime {
    pub fn now() -> Self {
        unsafe {
            let mut ts: libc::timespec = std::mem::zeroed();
            libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts);
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&ts.tv_sec, &mut tm);
            LocalTime {
                year: (tm.tm_year + 1900) as u16,
                month: (tm.tm_mon + 1) as u16,
                day: tm.tm_mday as u16,
                hour: tm.tm_hour as u16,
                minute: tm.tm_min as u16,
                second: tm.tm_sec.min(59) as u16,
                millisecond: (ts.tv_nsec / 1_000_000) as u16,
            }
        }
    }
}

/// The parts of a clip name that the program fills in, in their order.
pub const TOKENS: [&str; 3] = ["{game}", "{date}", "{time}"];
pub const NAME: &str = "{game} {date} {time}";

/// The parts of a pattern: the user's own text, then which of `TOKENS` are on.
pub fn name_parts(pattern: &str) -> (String, [bool; 3]) {
    let text = TOKENS.iter().fold(pattern.to_string(), |t, k| t.replace(k, " "));
    (text.split_whitespace().collect::<Vec<_>>().join(" "), TOKENS.map(|t| pattern.contains(t)))
}

/// The pattern for these parts. The own text is first.
pub fn name_pattern(text: &str, on: [bool; 3]) -> String {
    let mut v = vec![file_name(text)];
    v.extend(TOKENS.iter().zip(on).filter(|t| t.1).map(|t| t.0.to_string()));
    v.retain(|t| !t.is_empty());
    v.join(" ")
}

/// The forms of the date in clip names: the text in the settings file and the example in the window.
pub const DATES: [&str; 4] = ["2026-12-22", "22-12-2026", "12-22-2026", "20261222"];
/// Legacy corner labels (kept for config backwards compatibility).
#[allow(dead_code)]
pub const CORNERS: [&str; 4] = ["Top right", "Top left", "Bottom right", "Bottom left"];

/// A length that the user typed, in seconds: "45", "45 s", "1:30", "2 min" or "1.5 min".
pub fn parse_length(t: &str) -> Option<u32> {
    let t = t.trim().to_lowercase().replace(',', ".");
    let s = if let Some((m, s)) = t.split_once(':') {
        let s = s.trim().parse::<u32>().ok().filter(|s| *s < 60)?;
        (m.trim().parse::<u32>().ok()? as f64) * 60.0 + s as f64
    } else {
        let n = t.trim_end_matches(|c: char| c.is_alphabetic()).trim_end();
        let unit = t[n.len()..].trim();
        let k = if unit.is_empty() || unit.starts_with('s') { 1.0 } else if unit.starts_with('m') { 60.0 } else { return None };
        n.parse::<f64>().ok()? * k
    };
    (s >= 0.0).then(|| s.clamp(5.0, 600.0).round() as u32)
}

/// The stops of the slider for the clip length: small steps for short clips, large ones for long clips.
pub fn stops() -> Vec<u32> {
    (5..60).step_by(5).chain((60..120).step_by(15)).chain((120..300).step_by(30)).chain((300..=600).step_by(60)).collect()
}

/// The place of a length on that slider, from 0 to 1.
pub fn stop_place(seconds: u32) -> f32 {
    let s = stops();
    let i = s.iter().rposition(|v| *v <= seconds).unwrap_or(0);
    let more = s.get(i + 1).map_or(0.0, |n| seconds.saturating_sub(s[i]) as f32 / (n - s[i]) as f32);
    (i as f32 + more) / (s.len() - 1) as f32
}

/// Recorder presets: name, height, frame rate, quality. A height of 0 is the height of the screen.
pub const PRESETS: [(u32, &str, u32, u32, u32); 4] = [(0, "Light", 720, 30, 60), (1, "Balanced", 1080, 60, 60), (2, "High", 0, 60, 70), (3, "Max", 0, 120, 90)];

/// A portable filename safe across Linux and Windows filesystems.
pub fn file_name(t: &str) -> String {
    let t: String = t.chars().filter(|c| !"\\/:*?\"<>|".contains(*c) && !c.is_control()).collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches('.').chars().take(150).collect()
}

/// The name of a new clip, without the ending.
/// `date` is a number in `DATES`.
pub fn clip_name(pattern: &str, game: Option<&str>, t: LocalTime, date: u32) -> String {
    let (y, m, d) = (t.year, t.month, t.day);
    let date = match date {
        1 => format!("{d:02}-{m:02}-{y:04}"),
        2 => format!("{m:02}-{d:02}-{y:04}"),
        3 => format!("{y:04}{m:02}{d:02}"),
        _ => format!("{y:04}-{m:02}-{d:02}"),
    };
    let time = format!("{:02}-{:02}-{:02}", t.hour, t.minute, t.second);
    let n = file_name(&pattern.replace("{game}", game.unwrap_or(crate::games::DESKTOP)).replace("{date}", &date).replace("{time}", &time));
    if n.is_empty() { format!("Quantize {date} {time}") } else { n }
}

/// The Videos folder of this user (`xdg-user-dir VIDEOS`, falling back to `$HOME/Videos`).
pub fn videos() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    if let Ok(v) = std::env::var("XDG_VIDEOS_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    let cfg = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(&home).join(".config"));
    if let Ok(text) = std::fs::read_to_string(cfg.join("user-dirs.dirs")) {
        for line in text.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("XDG_VIDEOS_DIR=") {
                let val = rest.trim().trim_matches('"');
                let expanded = if let Some(sub) = val.strip_prefix("$HOME/") {
                    PathBuf::from(&home).join(sub)
                } else if val == "$HOME" {
                    PathBuf::from(&home)
                } else {
                    PathBuf::from(val)
                };
                if !expanded.as_os_str().is_empty() {
                    return expanded;
                }
            }
        }
    }
    PathBuf::from(home).join("Videos")
}

/// A key that saves a clip, and the length of that clip.
/// Canonical VK numbers used in `quantize.ini` for config portability:
/// - `0x70..=0x87` = F1..F24
/// - `0x30..=0x39` = 0..9, `0x41..=0x5a` = A..Z
/// - `4..=6` = Mouse 3 (middle), Mouse 4 (back/side1), Mouse 5 (forward/side2)
/// - `mods`: 1 = Alt, 2 = Ctrl, 4 = Shift, 8 = Meta/Super
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Key {
    pub vk: u32,
    pub mods: u32,
    pub seconds: u32,
}

/// More keys than this do not fit the settings and nobody can remember them.
pub const KEYS: usize = 4;

impl Key {
    /// The middle button or a side button of the mouse.
    pub fn is_mouse(&self) -> bool {
        (4..=6).contains(&self.vk)
    }

    /// The key as text, for example "Ctrl+Shift+F8".
    pub fn name(&self) -> String {
        let mut t = String::new();
        for (bit, name) in [(2, "Ctrl+"), (1, "Alt+"), (4, "Shift+"), (8, "Meta+")] {
            if self.mods & bit != 0 {
                t.push_str(name);
            }
        }
        match self.vk {
            0x70..=0x87 => t.push_str(&format!("F{}", self.vk - 0x6f)),
            0x30..=0x39 | 0x41..=0x5a => t.push(self.vk as u8 as char),
            4..=6 => t.push_str(&format!("Mouse {}", self.vk - 1)),
            v => t.push_str(&format!("key {v}")),
        }
        t
    }

    /// Convert to XDG GlobalShortcuts preferred trigger syntax (e.g. `CTRL+F8`, `F8`).
    pub fn xdg_trigger(&self) -> Option<String> {
        if self.is_mouse() {
            return None;
        }
        let mut parts = Vec::new();
        if self.mods & 2 != 0 { parts.push("CTRL".to_string()); }
        if self.mods & 1 != 0 { parts.push("ALT".to_string()); }
        if self.mods & 4 != 0 { parts.push("SHIFT".to_string()); }
        if self.mods & 8 != 0 { parts.push("LOGO".to_string()); }
        let key = match self.vk {
            0x70..=0x87 => format!("F{}", self.vk - 0x6f),
            0x30..=0x39 => format!("{}", self.vk as u8 as char),
            0x41..=0x5a => format!("{}", (self.vk as u8 as char).to_ascii_lowercase()),
            _ => return None,
        };
        parts.push(key);
        Some(parts.join("+"))
    }
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    /// The first key and its length. The buttons "Save clip" use this length.
    pub clip_seconds: u32,
    pub fps: u32,
    /// Output height in pixels. 0 = the height of the screen.
    pub height: u32,
    /// 1 to 100. Higher is a better picture and a larger buffer.
    pub quality: u32,
    /// Video codec: 0 = H.264, 1 = HEVC (H.265), 2 = AV1.
    pub codec: u32,
    /// GPU encoder speed preset: 0 = Performance, 1 = Balanced, 2 = Quality.
    pub enc_preset: u32,
    /// Canonical virtual key code. 0x77 is F8.
    pub hotkey_vk: u32,
    /// 1 = Alt, 2 = Ctrl, 4 = Shift, 8 = Meta. Add the numbers.
    pub hotkey_mods: u32,
    /// The other keys, each with its own length.
    pub more: Vec<Key>,
    /// The key that starts and stops a recording. 0 = no key.
    pub record_vk: u32,
    pub record_mods: u32,
    /// Move the oldest clips to the trash when all clips need more than this, in GB. 0 = never.
    pub limit_gb: u32,
    /// Where raw instant-replay and continuous-recording clips are saved.
    pub folder: PathBuf,
    /// Where trimmed/edited cut clips are saved. Empty = same as `folder`.
    pub cut_folder: PathBuf,
    /// Where Discord-compressed clips are saved. Empty = `<folder>/Compressed`.
    pub compressed_folder: PathBuf,
    /// Optional custom archive folder (e.g. `/mnt/usb/Archive`) where finished cut clips are moved and browsed.
    pub archive_folder: PathBuf,
    /// Last custom `(height, fps, quality)` settings made by the user, for toggling in Presets.
    pub custom_preset: Option<(u32, u32, u32)>,
    pub desktop_audio: bool,
    pub mic: bool,
    /// The ids of the devices. Empty = the default one of PipeWire.
    pub sound_device: String,
    pub mic_device: String,
    /// The id of the screen to record. Empty = automatic.
    pub screen: String,
    /// Keep the replay in a temporary file, not in RAM.
    pub disk: bool,
    /// The replay runs only while a game is open. Off: it always runs.
    pub on_game: bool,
    /// Loudness of the microphone in new clips, 0 to 200 percent.
    pub mic_volume: u32,
    /// Show a popup in the screen corner after a save.
    pub popup: bool,
    /// Where the popup is: a number in `CORNERS`.
    pub corner: u32,
    /// Play a short sound when a clip is saved or not saved.
    pub sound: bool,
    /// Sound of the clip viewer, 0 to 100. Not for the recorder.
    pub volume: u32,
    /// Order of the library. See `SORTS` in `ui.rs`.
    pub sort: u32,
    /// Pattern for the names of new clips. See `clip_name`.
    pub name: String,
    /// The form of the date in these names: a number in `DATES`.
    pub date: u32,
    /// Put new clips into one folder for each game.
    pub folders: bool,
    /// Show the game in the Discord status.
    pub discord: bool,
    /// The editor shows the column with all clips.
    pub column: bool,
    /// The largest file that Discord takes, in MB. See `share::LIMITS`.
    pub discord_mb: u32,
    /// Ask GitHub for a new version, once per day.
    pub updates: bool,
    /// Write what happens to `quantize-log.txt`. See log.rs.
    pub log: bool,
    /// The new version that a popup told about.
    pub told: String,
    /// Games that the user added: the program and the name.
    pub games: Vec<(String, String)>,
    /// Persistent XDG ScreenCast portal restore token (so KDE only prompts once).
    pub restore_token: String,
    /// UI scale percentage: 0 = Auto (scales cleanly on 1440p/3440x1440/4K), or 100..200.
    pub ui_scale: u32,
    /// Number of custom audio tracks to record: 0 = Auto (Game/Voice/Mic), 1..=6 = custom assigned tracks.
    pub audio_tracks: u32,
    /// Assigned device spec per custom track (`""` = Same as system, `"auto:voice"`, `"sink:<id>"`, `"mic:<id>"`).
    pub track_devices: [String; 6],
    /// The tabs are icons in a sidebar. Off: they are in the top bar.
    pub sidebar: bool,
    /// The sidebar shows the names next to the icons. Off: only on hover.
    pub sidebar_wide: bool,
    /// Ask for confirmation before actions such as deleting clips.
    pub confirm_dialogs: bool,
    /// Automatically add newly saved trimmed cuts to the Batch Compress queue.
    pub auto_queue_cuts: bool,
    /// Automatically move the corresponding Cut clip into its game folder in Archive after compressing & copying.
    pub auto_archive_cuts: bool,
    /// The file is there, but nobody could read it. These are the defaults, and they must not replace it.
    pub unread: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            clip_seconds: 30,
            fps: 60,
            height: 0,
            quality: 70,
            codec: 0,
            enc_preset: 1,
            hotkey_vk: 0x77,
            hotkey_mods: 0,
            more: vec![],
            record_vk: 0x77,
            record_mods: 2,
            limit_gb: 0,
            folder: videos().join("Quantize"),
            cut_folder: PathBuf::new(),
            compressed_folder: PathBuf::new(),
            archive_folder: PathBuf::new(),
            custom_preset: None,
            desktop_audio: true,
            mic: false,
            sound_device: String::new(),
            mic_device: String::new(),
            screen: String::new(),
            disk: false,
            on_game: false,
            mic_volume: 100,
            popup: true,
            corner: 0,
            sound: true,
            volume: 80,
            sort: 0,
            name: NAME.into(),
            date: 0,
            folders: false,
            discord: false,
            column: true,
            discord_mb: 20,
            updates: true,
            log: true,
            told: String::new(),
            games: vec![],
            restore_token: String::new(),
            ui_scale: 0,
            audio_tracks: 0,
            track_devices: [
                String::new(),
                "auto:voice".into(),
                "mic:".into(),
                String::new(),
                String::new(),
                String::new(),
            ],
            sidebar: true,
            sidebar_wide: true,
            confirm_dialogs: true,
            auto_queue_cuts: true,
            auto_archive_cuts: true,
            unread: false,
        }
    }
}

/// Another process can read the file at any time. It must see the old text or the new one, never a part.
pub fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let new = path.with_extension(format!("{}.new", std::process::id()));
    let mut r = std::fs::File::create(&new).and_then(|mut f| f.write_all(text.as_bytes()).and_then(|_| f.sync_all()));
    if r.is_ok() {
        for i in 0..10 {
            r = std::fs::rename(&new, path);
            if r.is_ok() {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(5 * i));
        }
    }
    let _ = std::fs::remove_file(&new);
    r
}

/// The text of a file that the user can change with any editor: UTF-8, UTF-16 or Latin-1 fallback.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    let mut r = std::fs::read(path);
    for _ in 0..10 {
        if r.as_ref().map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |_| true) || path.is_dir() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        r = std::fs::read(path);
    }
    let d = r?;
    let words = |of: fn([u8; 2]) -> u16| String::from_utf16_lossy(&d[2..].chunks_exact(2).map(|c| of([c[0], c[1]])).collect::<Vec<_>>());
    Ok(match &d[..] {
        [0xff, 0xfe, ..] => words(u16::from_le_bytes),
        [0xfe, 0xff, ..] => words(u16::from_be_bytes),
        _ => {
            let d = d.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&d);
            std::str::from_utf8(d).map_or_else(|_| d.iter().map(|&b| b as char).collect(), |t| t.to_string())
        }
    })
}

impl Settings {
    /// Config directory: portable next to executable if `quantize.ini` exists there or `QUANTIZE_PORTABLE=1`,
    /// otherwise `$XDG_CONFIG_HOME/quantize` (or `$HOME/.config/quantize`).
    pub fn config_dir() -> PathBuf {
        if let Ok(exe) = crate::app::launch_exe() {
            if let Some(dir) = exe.parent() {
                if std::env::var_os("QUANTIZE_PORTABLE").is_some() || dir.join("quantize.ini").exists() {
                    return dir.to_path_buf();
                }
            }
        }
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("quantize")
    }

    pub fn path() -> PathBuf {
        Self::config_dir().join("quantize.ini")
    }

    /// Read the file. A missing file or a bad value gives the default.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Self {
        let mut s = Settings::default();
        let text = match read_text(path) {
            Ok(text) => text,
            Err(e) => {
                s.unread = e.kind() != std::io::ErrorKind::NotFound;
                s.log = !s.unread;
                return s;
            }
        };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let num = v.parse::<u32>().ok();
            let flag = matches!(v, "1" | "true" | "yes" | "on");
            match (k, num) {
                ("clip_seconds", Some(n)) => s.clip_seconds = n,
                ("fps", Some(n)) => s.fps = n,
                ("height", Some(n)) => s.height = n,
                ("quality", Some(n)) => s.quality = n,
                ("codec", _) => {
                    if let Some(c) = crate::encoder::VideoCodec::from_str_name(v) {
                        s.codec = c.as_id();
                    }
                }
                ("enc_preset", _) => {
                    if let Some(p) = crate::encoder::EncoderSpeed::from_str_name(v) {
                        s.enc_preset = p.as_id();
                    }
                }
                ("hotkey_vk", Some(n)) => s.hotkey_vk = n,
                ("hotkey_mods", Some(n)) => s.hotkey_mods = n,
                ("key", _) => {
                    let n: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if let ([seconds, vk @ 1..=0xfe, mods], true) = (&n[..], s.more.len() + 1 < KEYS) {
                        s.more.push(Key { vk: *vk, mods: mods & 15, seconds: (*seconds).clamp(5, 600) });
                    }
                }
                ("record_vk", Some(n)) => s.record_vk = if n > 0xfe { 0 } else { n },
                ("record_mods", Some(n)) => s.record_mods = n & 15,
                ("limit_gb", Some(n)) => s.limit_gb = n,
                ("mic_volume", Some(n)) => s.mic_volume = n.min(200),
                ("volume", Some(n)) => s.volume = n.min(100),
                ("sort", Some(n)) => s.sort = n,
                ("folder", _) if !v.is_empty() => s.folder = PathBuf::from(v),
                ("cut_folder", _) => s.cut_folder = PathBuf::from(v),
                ("compressed_folder", _) => s.compressed_folder = PathBuf::from(v),
                ("archive_folder", _) => s.archive_folder = PathBuf::from(v),
                ("custom_preset", _) => {
                    let n: Vec<u32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if let [h, fps, q] = n[..] {
                        s.custom_preset = Some((h, fps.clamp(10, 240), q.clamp(1, 100)));
                    }
                }
                ("name", _) if !file_name(v).is_empty() => s.name = file_name(v),
                ("column", _) => s.column = flag,
                ("discord_mb", Some(n)) => s.discord_mb = n.clamp(5, 500),
                ("desktop_audio", _) => s.desktop_audio = flag,
                ("mic", _) => s.mic = flag,
                ("sound_device", _) => s.sound_device = v.into(),
                ("mic_device", _) => s.mic_device = v.into(),
                ("screen", _) => s.screen = v.into(),
                ("disk", _) => s.disk = flag,
                ("on_game", _) => s.on_game = flag,
                ("corner", Some(n)) => s.corner = n.min(3),
                ("date", Some(n)) => s.date = n.min(3),
                ("folders", _) => s.folders = flag,
                ("discord", _) => s.discord = flag,
                ("popup", _) => s.popup = flag,
                ("sound", _) => s.sound = flag,
                ("updates", _) => s.updates = flag,
                ("log", _) => s.log = flag,
                ("told", _) => s.told = v.into(),
                ("restore_token", _) => s.restore_token = v.into(),
                ("ui_scale", Some(n)) => s.ui_scale = if n == 0 { 0 } else { n.clamp(75, 250) },
                ("audio_tracks", Some(n)) => s.audio_tracks = n.min(6),
                ("track_0", _) => s.track_devices[0] = v.into(),
                ("track_1", _) => s.track_devices[1] = v.into(),
                ("track_2", _) => s.track_devices[2] = v.into(),
                ("track_3", _) => s.track_devices[3] = v.into(),
                ("track_4", _) => s.track_devices[4] = v.into(),
                ("track_5", _) => s.track_devices[5] = v.into(),
                ("sidebar", _) => s.sidebar = flag,
                ("sidebar_wide", _) => s.sidebar_wide = flag,
                ("confirm_dialogs", _) => s.confirm_dialogs = flag,
                ("auto_queue_cuts", _) => s.auto_queue_cuts = flag,
                ("auto_archive_cuts", _) => s.auto_archive_cuts = flag,
                ("game", _) => s.games.extend(v.split_once('|').filter(|g| !g.0.is_empty() && !g.1.is_empty()).map(|g| (g.0.into(), g.1.into()))),
                _ => {}
            }
        }
        s.clip_seconds = s.clip_seconds.clamp(5, 600);
        s.fps = s.fps.clamp(10, 240);
        s.quality = s.quality.clamp(1, 100);
        s.hotkey_mods &= 15;
        if s.hotkey_vk == 0 || s.hotkey_vk > 0xfe {
            s.hotkey_vk = 0x77;
        }
        if s.record().map_or(false, |r| s.keys().iter().any(|k| (k.vk, k.mods) == (r.vk, r.mods))) {
            s.record_vk = 0;
        }
        s
    }

    /// Favorite clips: a text file with one path in each line.
    pub fn favorites_path() -> PathBuf {
        Self::config_dir().join("quantize-favorites.txt")
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if self.unread {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let custom_line = match self.custom_preset {
            Some((h, fps, q)) => format!("custom_preset={h},{fps},{q}\n"),
            None => String::new(),
        };
        let text = format!(
            "clip_seconds={}\nfps={}\nheight={}\nquality={}\ncodec={}\nenc_preset={}\nhotkey_vk={}\nhotkey_mods={}\n{}record_vk={}\nrecord_mods={}\nlimit_gb={}\nfolder={}\ncut_folder={}\ncompressed_folder={}\narchive_folder={}\n{}desktop_audio={}\nmic={}\nmic_volume={}\npopup={}\nsound={}\nvolume={}\nsort={}\nname={}\ncolumn={}\ndiscord_mb={}\nupdates={}\nlog={}\ntold={}\nscreen={}\nsound_device={}\nmic_device={}\ndisk={}\non_game={}\ncorner={}\ndate={}\nfolders={}\ndiscord={}\nrestore_token={}\nui_scale={}\nsidebar={}\nsidebar_wide={}\nconfirm_dialogs={}\nauto_queue_cuts={}\nauto_archive_cuts={}\naudio_tracks={}\n{}{}",
            self.clip_seconds,
            self.fps,
            self.height,
            self.quality,
            crate::encoder::VideoCodec::from_u32(self.codec).config_name(),
            crate::encoder::EncoderSpeed::from_u32(self.enc_preset).config_name(),
            self.hotkey_vk,
            self.hotkey_mods,
            self.more.iter().map(|k| format!("key={},{},{}\n", k.seconds, k.vk, k.mods)).collect::<String>(),
            self.record_vk,
            self.record_mods,
            self.limit_gb,
            self.folder.display(),
            self.cut_folder.display(),
            self.compressed_folder.display(),
            self.archive_folder.display(),
            custom_line,
            self.desktop_audio as u32,
            self.mic as u32,
            self.mic_volume,
            self.popup as u32,
            self.sound as u32,
            self.volume,
            self.sort,
            self.name,
            self.column as u32,
            self.discord_mb,
            self.updates as u32,
            self.log as u32,
            self.told,
            self.screen,
            self.sound_device,
            self.mic_device,
            self.disk as u32,
            self.on_game as u32,
            self.corner,
            self.date,
            self.folders as u32,
            self.discord as u32,
            self.restore_token,
            self.ui_scale,
            self.sidebar as u32,
            self.sidebar_wide as u32,
            self.confirm_dialogs as u32,
            self.auto_queue_cuts as u32,
            self.auto_archive_cuts as u32,
            self.audio_tracks,
            self.track_devices.iter().enumerate().map(|(i, t)| format!("track_{i}={t}\n")).collect::<String>(),
            self.games.iter().map(|g| format!("game={}|{}\n", g.0, g.1)).collect::<String>()
        );
        write_whole(path, &text)
    }

    /// All keys. The first is the main key.
    pub fn keys(&self) -> Vec<Key> {
        let first = Key { vk: self.hotkey_vk, mods: self.hotkey_mods, seconds: self.clip_seconds };
        std::iter::once(first).chain(self.more.iter().copied()).collect()
    }

    /// Effective folder for cut clips (`folder` when unset).
    pub fn effective_cut_folder(&self) -> PathBuf {
        if self.cut_folder.as_os_str().is_empty() {
            self.folder.clone()
        } else {
            self.cut_folder.clone()
        }
    }

    /// Effective folder for compressed Discord clips (`<folder>/Compressed` when unset).
    pub fn effective_compressed_folder(&self) -> PathBuf {
        if self.compressed_folder.as_os_str().is_empty() {
            self.folder.join("Compressed")
        } else {
            self.compressed_folder.clone()
        }
    }

    /// Whether a custom archive folder is configured.
    pub fn has_archive_folder(&self) -> bool {
        !self.archive_folder.as_os_str().is_empty()
    }

    /// Whether current `(height, fps, quality)` matches one of the built-in `PRESETS`.
    pub fn is_builtin_preset(&self) -> bool {
        PRESETS.iter().any(|&(_, _, h, fps, q)| (self.height, self.fps, self.quality) == (h, fps, q))
    }

    /// Remember the current `(height, fps, quality)` as the user's Custom preset when it isn't a built-in preset.
    pub fn remember_custom_preset(&mut self) {
        if !self.is_builtin_preset() {
            self.custom_preset = Some((self.height, self.fps, self.quality));
        }
    }

    /// Does the recorder need a new start for these settings?
    pub fn restarts(&self, new: &Settings) -> bool {
        let mut a = self.clone();
        (a.record_vk, a.record_mods, a.limit_gb) = (new.record_vk, new.record_mods, new.limit_gb);
        (a.popup, a.sound, a.volume, a.mic_volume) = (new.popup, new.sound, new.volume, new.mic_volume);
        (a.updates, a.told, a.sort, a.column, a.log) = (new.updates, new.told.clone(), new.sort, new.column, new.log);
        (a.name, a.date, a.folders, a.corner) = (new.name.clone(), new.date, new.folders, new.corner);
        (a.discord, a.discord_mb, a.screen, a.games) = (new.discord, new.discord_mb, new.screen.clone(), new.games.clone());
        (a.cut_folder, a.compressed_folder, a.archive_folder, a.custom_preset) = (new.cut_folder.clone(), new.compressed_folder.clone(), new.archive_folder.clone(), new.custom_preset);
        a.restore_token = new.restore_token.clone();
        // This decides when the recorder runs, not how. See `Daemon::sync_recorder`.
        a.on_game = new.on_game;
        (a.ui_scale, a.sidebar, a.sidebar_wide, a.confirm_dialogs, a.auto_queue_cuts, a.auto_archive_cuts) = (new.ui_scale, new.sidebar, new.sidebar_wide, new.confirm_dialogs, new.auto_queue_cuts, new.auto_archive_cuts);
        // The buffer depends only on the longest clip.
        let same = a.longest() == new.longest();
        a.set_keys(new.keys());
        a != *new || !same
    }

    /// The key that starts and stops a recording. It has no length.
    pub fn record(&self) -> Option<Key> {
        (self.record_vk != 0).then_some(Key { vk: self.record_vk, mods: self.record_mods, seconds: 0 })
    }

    pub fn set_keys(&mut self, mut v: Vec<Key>) {
        if v.is_empty() {
            return;
        }
        let first = v.remove(0);
        (self.hotkey_vk, self.hotkey_mods, self.clip_seconds, self.more) = (first.vk, first.mods, first.seconds, v);
    }

    /// The buffer must hold the longest clip.
    pub fn longest(&self) -> u32 {
        self.keys().iter().map(|k| k.seconds).max().unwrap_or(30)
    }

    /// The main key as text.
    pub fn hotkey_name(&self) -> String {
        self.keys()[0].name()
    }

    /// What the keys do, in a few words.
    pub fn keys_text(&self) -> String {
        let k = self.keys();
        if k.len() == 1 {
            return format!("{} saves the last {}", k[0].name(), crate::ui::length_name(k[0].seconds));
        }
        k.iter().take(3).map(|k| format!("{} {}", k.name(), crate::ui::length_short(k.seconds))).collect::<Vec<_>>().join(", ")
    }

    /// One more key: a free one, with the next longer length that no key has.
    pub fn next_key(&self) -> Option<Key> {
        let k = self.keys();
        if k.len() >= KEYS {
            return None;
        }
        let vk = [0x77, 0x78, 0x79, 0x76, 0x75].into_iter().find(|v| !k.iter().any(|x| x.vk == *v))?;
        let all = crate::ui::LENGTHS.iter().map(|l| l.0);
        let free: Vec<u32> = all.filter(|l| !k.iter().any(|x| x.seconds == *l)).collect();
        let seconds = free.iter().find(|l| **l > self.longest()).or(free.first()).copied()?;
        Some(Key { vk, mods: 0, seconds })
    }

    /// Give key `i` a new button. When another key has it, the two change places.
    pub fn set_key(&mut self, i: usize, vk: u32, mods: u32) {
        let mut k = self.keys();
        let Some(old) = k.get(i).copied() else { return };
        if let Some(other) = k.iter_mut().find(|x| (x.vk, x.mods) == (vk, mods)) {
            (other.vk, other.mods) = (old.vk, old.mods);
        }
        (k[i].vk, k[i].mods) = (vk, mods);
        self.set_keys(k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new start of the recorder loses the replay.
    #[test]
    fn only_these_settings_restart() {
        let old = Settings::default();
        let test = |change: &dyn Fn(&mut Settings)| {
            let mut new = old.clone();
            change(&mut new);
            assert!(new != old, "the test changes nothing");
            old.restarts(&new)
        };
        let yes: [&dyn Fn(&mut Settings); 10] = [
            &|s| s.fps = 30,
            &|s| s.height = 720,
            &|s| s.quality = 50,
            &|s| s.folder = "/tmp/x".into(),
            &|s| s.desktop_audio = !s.desktop_audio,
            &|s| s.mic = !s.mic,
            &|s| s.sound_device = "x".into(),
            &|s| s.mic_device = "x".into(),
            &|s| s.disk = !s.disk,
            &|s| s.clip_seconds = 600,
        ];
        let no: [&dyn Fn(&mut Settings); 26] = [
            &|s| s.discord_mb = 10,
            &|s| s.discord = !s.discord,
            &|s| s.hotkey_vk = 0x70,
            &|s| s.hotkey_mods = 1,
            &|s| s.more.push(Key { vk: 0x71, mods: 0, seconds: 15 }),
            &|s| s.record_vk = 0x72,
            &|s| s.record_mods = 1,
            &|s| s.limit_gb = 50,
            &|s| s.screen = "x".into(),
            &|s| s.mic_volume = 50,
            &|s| s.popup = !s.popup,
            &|s| s.corner = 2,
            &|s| s.sound = !s.sound,
            &|s| s.volume = 7,
            &|s| s.name = "{date}".into(),
            &|s| s.date = 2,
            &|s| s.folders = !s.folders,
            &|s| s.updates = !s.updates,
            &|s| s.sidebar = !s.sidebar,
            &|s| s.sidebar_wide = !s.sidebar_wide,
            &|s| s.confirm_dialogs = !s.confirm_dialogs,
            &|s| s.auto_queue_cuts = !s.auto_queue_cuts,
            &|s| s.log = !s.log,
            &|s| s.told = "9.9.9".into(),
            &|s| s.on_game = !s.on_game,
            &|s| s.games.push(("x.exe".into(), "X".into())),
        ];
        for (i, c) in yes.iter().enumerate() {
            assert!(test(c), "yes {i}");
        }
        for (i, c) in no.iter().enumerate() {
            assert!(!test(c), "no {i}");
        }
    }

    #[test]
    fn all_forms_of_text() {
        let dir = std::env::temp_dir().join(format!("quantize-text-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("quantize.ini");
        let t = "fps=30\r\nname=Caf\u{e9}\r\n";
        let wide = |b: fn(u16) -> [u8; 2]| "\u{feff}".encode_utf16().chain(t.encode_utf16()).flat_map(b).collect::<Vec<u8>>();
        for d in [t.as_bytes().to_vec(), [b"\xef\xbb\xbf", t.as_bytes()].concat(), wide(u16::to_le_bytes), wide(u16::to_be_bytes)] {
            std::fs::write(&p, d).unwrap();
            let s = Settings::load_from(&p);
            assert_eq!((s.fps, &s.name[..]), (30, "Caf\u{e9}"));
        }
        std::fs::write(&p, b"fps=30\r\nname=Caf\xe9\r\nquality=33").unwrap();
        let s = Settings::load_from(&p);
        assert!((s.fps, s.quality) == (30, 33) && s.name.starts_with("Caf") && !s.unread);
        write_whole(&p, "a").unwrap();
        assert_eq!(read_text(&p).unwrap(), "a");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unreadable_settings_keep_the_log_off() {
        let dir = std::env::temp_dir().join(format!("quantize-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let p = dir.join("quantize.ini");
        assert!(Settings::load_from(&p).log);
        assert!(!Settings::load_from(&dir).log);
        for (text, on) in [(&b"fps=60"[..], true), (b"log=0", false), (b"log=1", true), (b"log=0\n\xff", false)] {
            std::fs::write(&p, text).unwrap();
            assert_eq!(Settings::load_from(&p).log, on);
        }
        std::fs::remove_file(p).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn clip_names() {
        let t = LocalTime { year: 2026, month: 12, day: 21, hour: 9, minute: 5, second: 7, millisecond: 0 };
        assert_eq!(clip_name(NAME, Some("Counter-Strike: Global Offensive"), t, 0), "Counter-Strike Global Offensive 2026-12-21 09-05-07");
        assert_eq!(clip_name("{game}", None, t, 0), "Desktop");
        assert_eq!(clip_name("?? ", None, t, 0), "Quantize 2026-12-21 09-05-07");
        assert_eq!(clip_name("a/b  {time}.", None, t, 0), "ab 09-05-07");
        for (i, want) in ["2026-12-21", "21-12-2026", "12-21-2026", "20261221"].into_iter().enumerate() {
            let n = clip_name(NAME, Some("Counter-Strike 2"), t, i as u32);
            assert_eq!(n, format!("Counter-Strike 2 {want} 09-05-07"));
            assert_eq!(crate::games::bare(&n).as_deref(), Some("Counter-Strike 2"), "{n}");
        }
        assert_eq!(name_parts("{game}"), (String::new(), [true, false, false]));
        assert_eq!(name_parts("My  clip {time} x{date}"), ("My clip x".into(), [false, true, true]));
        assert_eq!(name_pattern("My: clip", [true, false, true]), "My clip {game} {time}");
        assert_eq!(name_pattern("", [false; 3]), "");
    }

    #[test]
    fn slider_lengths() {
        let s = stops();
        assert!(s.windows(2).all(|w| w[0] < w[1]) && (s[0], s[s.len() - 1]) == (5, 600), "{s:?}");
        assert!([15, 30, 60, 120, 300, 600].iter().all(|v| s.contains(v)));
        for (i, v) in s.iter().enumerate() {
            assert!((stop_place(*v) - i as f32 / (s.len() - 1) as f32).abs() < 0.001);
        }
        assert!(stop_place(95) > stop_place(90) && stop_place(95) < stop_place(105));
    }

    #[test]
    fn typed_lengths() {
        for (t, want) in [("45", 45), (" 45 s", 45), ("45sec", 45), ("1:30", 90), ("2 min", 120), ("1.5 min", 90), ("1,5m", 90), ("10:00", 600), ("5", 5), ("3", 5), ("601", 600), ("11 min", 600)] {
            assert_eq!(parse_length(t), Some(want), "{t}");
        }
        for t in ["", "1:75", "2 h", "abc", "-5", ":", "nan", "inf"] {
            assert_eq!(parse_length(t), None, "{t}");
        }
    }

    #[test]
    fn several_keys() {
        let mut s = Settings { clip_seconds: 30, ..Default::default() };
        let k = s.next_key().unwrap();
        assert_eq!(k, Key { vk: 0x78, mods: 0, seconds: 60 });
        s.set_keys([s.keys(), vec![k]].concat());
        assert_eq!((s.clip_seconds, s.longest(), s.keys().len()), (30, 60, 2));
        s.set_key(1, 0x77, 0);
        assert_eq!(s.keys().iter().map(|k| k.vk).collect::<Vec<_>>(), [0x78, 0x77]);
        s.set_key(0, 0x41, 2);
        assert_eq!(s.hotkey_name(), "Ctrl+A");
        while let Some(k) = s.next_key() {
            s.more.push(k);
        }
        assert_eq!(s.keys().len(), KEYS);
        let rest = s.keys()[1..].to_vec();
        s.set_keys(rest.clone());
        assert_eq!(s.keys(), rest);
        s.set_keys(vec![]);
        assert_eq!(s.keys(), rest);
    }

    #[test]
    fn custom_audio_tracks_roundtrip() {
        let dir = std::env::temp_dir().join(format!("quantize-tracks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("quantize.ini");

        let mut s = Settings::default();
        assert_eq!(s.audio_tracks, 0);
        s.audio_tracks = 4;
        s.track_devices[0] = "sink:streamdeck_games".into();
        s.track_devices[1] = "sink:streamdeck_voip".into();
        s.track_devices[2] = "sink:streamdeck_media".into();
        s.track_devices[3] = "mic:easyeffects_source".into();
        (s.sidebar, s.sidebar_wide) = (false, false);
        assert!(!s.on_game);
        s.on_game = true;

        // Changing audio_tracks or track_devices triggers recorder restart
        let base = Settings::default();
        assert!(s.restarts(&base));
        let mut s2 = s.clone();
        assert!(!s2.restarts(&s));
        s2.track_devices[2] = "auto:voice".into();
        assert!(s2.restarts(&s));

        s.save_to(&p).unwrap();
        let loaded = Settings::load_from(&p);
        assert_eq!(loaded.audio_tracks, 4);
        assert!(!loaded.sidebar && !loaded.sidebar_wide);
        assert!(loaded.on_game);
        assert_eq!(loaded.track_devices[0], "sink:streamdeck_games");
        assert_eq!(loaded.track_devices[1], "sink:streamdeck_voip");
        assert_eq!(loaded.track_devices[2], "sink:streamdeck_media");
        assert_eq!(loaded.track_devices[3], "mic:easyeffects_source");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn granular_folders_and_custom_preset_roundtrip() {
        let dir = std::env::temp_dir().join(format!("quantize-folders-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("quantize.ini");

        let mut s = Settings::default();
        assert_eq!(s.effective_cut_folder(), s.folder);
        assert_eq!(s.effective_compressed_folder(), s.folder.join("Compressed"));
        assert!(s.is_builtin_preset());

        let base = s.clone();
        s.cut_folder = PathBuf::from("/tmp/quantize-cuts");
        s.compressed_folder = PathBuf::from("/tmp/quantize-compressed");
        s.custom_preset = Some((1440, 144, 85));
        assert!(!base.restarts(&s), "cut/compressed folders and custom_preset must not restart recorder");

        s.height = 1440;
        s.fps = 144;
        s.quality = 85;
        assert!(!s.is_builtin_preset());
        s.remember_custom_preset();
        assert_eq!(s.custom_preset, Some((1440, 144, 85)));

        s.save_to(&p).unwrap();
        let loaded = Settings::load_from(&p);
        assert_eq!(loaded.effective_cut_folder(), PathBuf::from("/tmp/quantize-cuts"));
        assert_eq!(loaded.effective_compressed_folder(), PathBuf::from("/tmp/quantize-compressed"));
        assert_eq!(loaded.custom_preset, Some((1440, 144, 85)));

        // Codec and encoder speed roundtrip + restart check
        let mut s_av1 = Settings::default();
        s_av1.codec = 2; // AV1
        s_av1.enc_preset = 0; // Performance
        assert!(Settings::default().restarts(&s_av1), "codec change must restart recorder");
        let mut s_spd = Settings::default();
        s_spd.enc_preset = 2; // Quality
        assert!(Settings::default().restarts(&s_spd), "encoder speed change must restart recorder");
        s_av1.save_to(&p).unwrap();
        let loaded_av1 = Settings::load_from(&p);
        assert_eq!(loaded_av1.codec, 2);
        assert_eq!(loaded_av1.enc_preset, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirm_dialogs_roundtrip() {
        let dir = std::env::temp_dir().join(format!("quantize-confirm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("quantize.ini");

        let mut s = Settings::default();
        assert!(s.confirm_dialogs);
        assert!(s.auto_queue_cuts);
        s.confirm_dialogs = false;
        s.auto_queue_cuts = false;
        s.save_to(&p).unwrap();
        let l1 = Settings::load_from(&p);
        assert!(!l1.confirm_dialogs && !l1.auto_queue_cuts);

        s.confirm_dialogs = true;
        s.auto_queue_cuts = true;
        s.save_to(&p).unwrap();
        let l2 = Settings::load_from(&p);
        assert!(l2.confirm_dialogs && l2.auto_queue_cuts);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
