//! Games: Linux-native game detection (Steam `appmanifest_*.acf` / `SteamAppId`, Proton/Wine `.exe`,
//! Gamescope, Lutris, Heroic, Flatpak, Discord detectable games list, user custom games)
//! and clip game tagging via `user.quantize.game` xattr (with subfolder/filename fallback).

#![allow(dead_code)]

use crate::settings::Settings;
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub const DESKTOP: &str = "Desktop";
const XATTR_GAME: &str = "user.quantize.game";

pub fn key(n: &str) -> String {
    n.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

pub fn plain_word(n: &str) -> bool {
    const W: [&str; 22] = [
        "", "quantize", "clip2", "clip", "clips", "replay", "replays", "video", "videos", "capture", "captures", "recording", "recordings", "highlights", "exports", "edited", "medal", "medaltv", "obs",
        "screenrecording", "favorites", "bandicam",
    ];
    W.contains(&key(n).as_str())
}

/// The name without the date and time at its end. None when it has no date.
pub fn bare(stem: &str) -> Option<String> {
    let end = stem.trim_end_matches(".DVR");
    let head = end.trim_end_matches(|c: char| c.is_ascii_digit() || "-_.: TZ".contains(c));
    let digits = end[head.len()..].bytes().filter(|b| b.is_ascii_digit()).count();
    if digits < 8 {
        return None;
    }
    let mut head = head.trim_end_matches(['-', '_', ' ']).to_string();
    let tail = end[head.len()..].trim_start_matches(['-', '_', ' ']);
    if let Some((first, rest)) = tail.split_once([' ', '_']) {
        if first.len() <= 2 && first.bytes().all(|b| b.is_ascii_digit()) && rest.bytes().filter(|b| b.is_ascii_digit()).count() >= 8 && !head.is_empty() {
            head = format!("{head} {first}");
        }
    }
    Some(if plain_word(&head) { String::new() } else { head })
}

pub fn known_path() -> PathBuf {
    Settings::config_dir().join("quantize-games.txt")
}

/// Write game tag to `user.quantize.game` extended attribute (stays with clip across renames/moves).
pub fn set(path: &Path, game: &str) -> std::io::Result<()> {
    let p = CString::new(path.as_os_str().as_bytes()).map_err(|_| std::io::ErrorKind::InvalidInput)?;
    let attr = CString::new(XATTR_GAME).unwrap();
    let val = game.as_bytes();
    let rc = unsafe { libc::setxattr(p.as_ptr(), attr.as_ptr(), val.as_ptr() as *const _, val.len(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Read game tag from `user.quantize.game` xattr.
pub fn label(path: &Path) -> Option<String> {
    let p = CString::new(path.as_os_str().as_bytes()).ok()?;
    let attr = CString::new(XATTR_GAME).unwrap();
    let mut buf = [0u8; 256];
    let n = unsafe { libc::getxattr(p.as_ptr(), attr.as_ptr(), buf.as_mut_ptr() as *mut _, buf.len()) };
    if n > 0 {
        let s = String::from_utf8_lossy(&buf[..n as usize]).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

/// Determine the game of a clip: xattr first, then subfolder name, then filename prefix before date.
pub fn of_clip(path: &Path, root: &Path) -> String {
    if let Some(g) = label(path) {
        return g;
    }
    if let Some(parent) = path.parent() {
        if parent != root {
            if let Some(dir) = parent.file_name().and_then(|n| n.to_str()) {
                if !plain_word(dir) {
                    return dir.to_string();
                }
            }
        }
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if let Some(b) = bare(stem) {
            if !b.is_empty() {
                return b;
            }
        }
    }
    DESKTOP.into()
}

/// Programs that are never games.
const NEVER: &[&str] = &[
    "chrome", "chromium", "firefox", "brave", "opera", "vivaldi", "zen", "librewolf", "waterfox",
    "vlc", "mpv", "kodi", "spotify", "obs", "discord", "discordptb", "discordcanary", "vesktop",
    "equibop", "teamspeak", "ts3client_linux_amd64", "mumble", "slack", "telegram", "steam",
    "steamwebhelper", "wineserver", "wine64-preloader", "wine-preloader", "pressure-vessel-wrap",
    "reaper", "bwrap", "pv-bwrap", "gamescope", "heroic", "lutris", "bottles", "prismlauncher",
    "code", "konsole", "dolphin", "plasmashell", "kwin_wayland", "kwin_x11", "quantize",
    "blender", "krita", "gimp", "godot", "unity", "bash", "zsh", "fish", "sh", "python", "python3",
    // Helpers that launchers and Wine run next to a game, or before it
    "fossilize_replay", "legendary", "gogdl", "nile", "comet", "umu-run", "srt-bwrap", "pv-adverb",
    "pressure-vessel-adverb", "steam-runtime-launcher-service", "srt-logger", "wine", "wine64",
    "wineboot", "winecfg", "winetricks", "winemenubuilder", "winedevice", "services", "plugplay",
    "svchost", "rpcss", "explorer", "tabtip", "conhost", "start", "iexplore", "iscriptevaluator",
    "unitycrashhandler64", "unitycrashhandler32", "crashreportclient", "crashpad_handler",
];

/// Is this program never a game? `stem` is lowercase, without `.exe`.
fn never(stem: &str) -> bool {
    stem.is_empty() || NEVER.contains(&stem) || stem.starts_with("python3.") || stem.contains("quantize")
}

/// Look up a Steam AppID in local `appmanifest_<appid>.acf` files across Steam library folders.
fn steam_app_name(appid: &str) -> Option<String> {
    if appid.is_empty() || !appid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let home = std::env::var("HOME").ok()?;
    let mut roots = vec![
        PathBuf::from(&home).join(".local/share/Steam/steamapps"),
        PathBuf::from(&home).join(".steam/steam/steamapps"),
    ];
    // Parse libraryfolders.vdf for additional Steam drives
    for r in roots.clone() {
        if let Ok(vdf) = std::fs::read_to_string(r.join("libraryfolders.vdf")) {
            for line in vdf.lines() {
                if let Some(pos) = line.find("\"path\"") {
                    let rest = line[pos + 6..].trim();
                    if let Some(p) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        roots.push(PathBuf::from(p).join("steamapps"));
                    }
                }
            }
        }
    }
    let manifest = format!("appmanifest_{appid}.acf");
    for r in roots {
        if let Ok(text) = std::fs::read_to_string(r.join(&manifest)) {
            for line in text.lines() {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("\"name\"") {
                    if let Some(name) = rest.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        if !name.is_empty() && !name.starts_with("Proton ") && !name.starts_with("Steam Linux Runtime") {
                            return Some(name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

/// One process, as far as the search for games needs it.
struct Proc {
    args: Vec<String>,
    /// The path of the program. For Wine this is the Wine loader.
    exe: String,
    /// The file name of the program. For Wine this is the name of the `.exe`.
    name: String,
}

impl Proc {
    fn new(args: Vec<String>, exe: String) -> Self {
        let name = args.iter().find(|a| is_exe(a)).map_or_else(|| file_of(&exe), |a| file_of(a));
        Proc { args, exe, name }
    }

    /// None for a kernel thread, or for a process that is gone.
    fn read(dir: &Path) -> Option<Self> {
        let raw = std::fs::read(dir.join("cmdline")).ok()?;
        let args: Vec<String> =
            raw.split(|&b| b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
        let first = args.first()?.clone();
        let exe = std::fs::read_link(dir.join("exe")).map_or(first, |p| p.to_string_lossy().into_owned());
        Some(Proc::new(args, exe))
    }

    /// `java` runs many programs. These arguments are there only for the Minecraft client.
    fn is_minecraft(&self) -> bool {
        const MARKS: [&str; 4] = ["net.minecraft.client.", "KnotClient", "org.prismlauncher.EntryPoint", "org.multimc.EntryPoint"];
        matches!(file_of(&self.exe).as_str(), "java" | "javaw") && self.args.iter().any(|a| a == "--gameDir" || MARKS.iter().any(|m| a.contains(m)))
    }
}

fn is_exe(arg: &str) -> bool {
    arg.to_ascii_lowercase().ends_with(".exe")
}

/// The file name in a Linux or Windows path, lowercase.
fn file_of(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_lowercase()
}

fn stem_of(name: &str) -> &str {
    name.strip_suffix(".exe").unwrap_or(name)
}

fn env_value(env: &[u8], key: &str) -> Option<String> {
    env.split(|&b| b == 0)
        .find_map(|item| item.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
        .map(|v| String::from_utf8_lossy(v).trim().to_string())
        .filter(|v| !v.is_empty())
}

/// How sure a match is. The surest process gives the game.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
enum Sure {
    /// A launcher started it, but only the program file gives a name.
    Launched,
    /// On the list of games from Discord.
    Listed,
    /// The launcher gives the name.
    Named,
    /// Steam has a manifest for it.
    Steam,
    /// The user added it.
    Own,
}

/// What `/proc` does not say. It stays in memory, because the search runs every 2 seconds.
#[derive(Default)]
struct Known {
    /// Program file to game, from Discord's list of detectable games.
    listed: HashMap<String, String>,
    listed_at: Option<SystemTime>,
    /// Steam app id to game.
    steam: HashMap<String, String>,
}

impl Known {
    fn refresh(&mut self) {
        let path = known_path();
        let at = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if at != self.listed_at {
            self.listed = Self::parse(&std::fs::read_to_string(&path).unwrap_or_default());
            self.listed_at = at;
        }
    }

    fn parse(text: &str) -> HashMap<String, String> {
        let mut m = HashMap::new();
        for (exe, game) in text.lines().filter_map(|l| l.split_once('|')) {
            m.entry(file_of(exe)).or_insert_with(|| game.to_string());
        }
        m
    }

    fn steam_name(&mut self, id: &str) -> Option<String> {
        if let Some(n) = self.steam.get(id) {
            return Some(n.clone());
        }
        let n = steam_app_name(id)?;
        self.steam.insert(id.into(), n.clone());
        Some(n)
    }

    /// Is this process a game? `env` reads its environment, and only runs when the answer needs it.
    fn game_of(&mut self, p: &Proc, env: impl FnOnce() -> Vec<u8>, own: &[(String, String)]) -> Option<(Sure, String)> {
        let stem = stem_of(&p.name);
        if never(stem) {
            return None;
        }
        let base = file_of(&p.exe);
        if let Some((_, game)) = own.iter().find(|(o, _)| o == &p.exe || [&p.name, &base].contains(&&file_of(o))) {
            return Some((Sure::Own, game.clone()));
        }

        let env = env();
        let ids: Vec<String> = ["SteamAppId", "SteamGameId"].iter().filter_map(|k| env_value(&env, k)).collect();
        if let Some(game) = ids.iter().find_map(|id| self.steam_name(id)) {
            return Some((Sure::Steam, game));
        }
        if p.is_minecraft() {
            return Some((Sure::Named, "Minecraft".into()));
        }
        let lutris = env_value(&env, "LUTRIS_GAME_UUID").is_some();
        if let Some(game) = env_value(&env, "GAME_NAME").filter(|_| lutris) {
            return Some((Sure::Named, game));
        }
        if let Some(game) = self.listed.get(&p.name) {
            return Some((Sure::Listed, game.clone()));
        }
        // A game that the user added to Steam has an id with more than 32 bits, and no manifest.
        let shortcut = ids.iter().any(|id| id.parse::<u64>().map_or(false, |n| n > u32::MAX as u64));
        (shortcut || lutris || env_value(&env, "HEROIC_APP_NAME").is_some()).then(|| (Sure::Launched, nice_name(p)))
    }
}

/// The name of the program as its file has it, without the ending.
fn nice_name(p: &Proc) -> String {
    let path = p.args.iter().find(|a| is_exe(a)).unwrap_or(&p.exe);
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    if is_exe(file) { file[..file.len() - 4].into() } else { file.into() }
}

fn processes() -> impl Iterator<Item = (u32, PathBuf)> {
    std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
}

/// Look in `/proc` for a running game: its name, its program and its process id.
fn detect_running_game(known: &mut Known, own: &[(String, String)]) -> Option<(String, String, u32)> {
    known.refresh();
    let mut best: Option<(Sure, String, String, u32)> = None;
    for (pid, dir) in processes().filter(|p| p.0 >= 100) {
        let Some(p) = Proc::read(&dir) else { continue };
        let Some((sure, game)) = known.game_of(&p, || std::fs::read(dir.join("environ")).unwrap_or_default(), own) else { continue };
        if best.as_ref().map_or(true, |b| sure > b.0) {
            best = Some((sure, game, p.name, pid));
            if sure == Sure::Own {
                break;
            }
        }
    }
    best.map(|(_, game, exe, pid)| (game, exe, pid))
}

/// List running user applications for "Add a missing game" picker in Settings. Windows programs come first.
pub fn running_apps() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let my_uid = unsafe { libc::getuid() };
    for (_, dir) in processes().filter(|p| p.0 >= 200) {
        if let Ok(st) = std::fs::read_to_string(dir.join("status")) {
            let uid_ok = st.lines().find(|l| l.starts_with("Uid:")).and_then(|l| l.split_whitespace().nth(1)).and_then(|u| u.parse::<u32>().ok()) == Some(my_uid);
            if !uid_ok { continue; }
        }
        let Some(p) = Proc::read(&dir) else { continue };
        let stem = stem_of(&p.name);
        if never(stem) || stem.starts_with('k') && stem.ends_with('d') {
            continue;
        }
        // Wine runs every program with the same loader, so the `.exe` is what tells them apart.
        let path = p.args.iter().find(|a| is_exe(a)).unwrap_or(&p.exe).clone();
        if !path.contains(['|', '\n', '\r']) && !out.iter().any(|(o, _)| file_of(o) == p.name) {
            out.push((path, nice_name(&p)));
        }
    }
    out.sort_by_key(|(path, name)| (!is_exe(path), name.to_lowercase()));
    out.truncate(60);
    out
}

#[derive(Clone)]
pub struct Game {
    pub name: String,
    pub exe: String,
    pub pid: u32,
    pub since: u64,
}

#[derive(Default)]
pub struct Watch {
    seen: VecDeque<Option<String>>,
    own: Vec<(String, String)>,
    pub playing: Option<Game>,
    last_scan: Option<Instant>,
    /// When a look last found a game.
    last_game: Option<Instant>,
    known: Known,
}

impl Watch {
    pub fn set_own(&mut self, own: &[(String, String)]) {
        if self.own != own {
            self.own = own.to_vec();
            self.playing = None;
            self.last_scan = None;
        }
    }

    pub fn look(&mut self, keep: usize) {
        if self.last_scan.map_or(true, |t| t.elapsed() >= Duration::from_secs(2)) {
            self.last_scan = Some(Instant::now());
            match detect_running_game(&mut self.known, &self.own) {
                Some((name, exe, pid)) => {
                    self.last_game = Some(Instant::now());
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |t| t.as_secs());
                    let since = self.playing.as_ref().filter(|p| p.name == name).map_or(now, |p| p.since);
                    self.playing = Some(Game { name, exe, pid, since });
                }
                None => self.playing = None,
            }
        }
        let g = self.playing.as_ref().map(|p| p.name.clone());
        self.seen.push_back(g);
        while self.seen.len() > keep.max(1) {
            self.seen.pop_front();
        }
    }

    /// Is a game open, or was one open less than `grace` ago?
    pub fn open(&self, grace: Duration) -> bool {
        self.playing.is_some() || self.last_game.map_or(false, |t| t.elapsed() < grace)
    }

    /// The replay starts now. What was open before is not in it, and must not name its clips.
    pub fn forget_past(&mut self) {
        let now = self.seen.pop_back();
        self.seen.clear();
        self.seen.extend(now);
    }

    pub fn game(&self, looks: usize) -> Option<String> {
        let seen: Vec<_> = self.seen.iter().rev().take(looks.max(1)).collect();
        let count = |g: &str| seen.iter().filter(|x| x.as_deref() == Some(g)).count();
        let best = seen.iter().filter_map(|x| x.as_ref()).max_by_key(|g| count(g))?;
        (count(best) * 4 >= seen.len()).then(|| best.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for (stem, want) in [
            ("Quantize 2026-12-21 21-48-10", Some("")),
            ("Clip_26-09-19_23.45_2", Some("")),
            ("Clip_13.04.26_22.13", Some("")),
            ("2026-04-28 17-52-47", Some("")),
            ("Roblox-2026-02-20T23_54_32.322Z", Some("Roblox")),
            ("Counter-Strike 2 2026-12-21 21-48-10", Some("Counter-Strike 2")),
            ("Rocket League 2024.01.02 - 03.04.05.06.DVR", Some("Rocket League")),
            ("Ace on Mirage", None),
            ("Round 12", None),
        ] {
            assert_eq!(bare(stem).as_deref(), want, "{stem}");
        }
    }

    fn found(args: &[&str], exe: &str, env: &str, own: &[(String, String)]) -> Option<(Sure, String)> {
        let mut known = Known { listed: Known::parse("win64/valorant.exe|VALORANT\nbin/cs2|Counter-Strike 2\n"), ..Default::default() };
        known.steam.insert("730".into(), "Counter-Strike 2".into());
        let p = Proc::new(args.iter().map(|a| a.to_string()).collect(), exe.into());
        known.game_of(&p, || env.replace(' ', "\0").replace('_', " ").replace("~", "_").into_bytes(), own)
    }

    /// In `env`, a space is between two variables, `_` is a space and `~` is `_`.
    #[test]
    fn finds_games_of_each_launcher() {
        let wine = "/usr/bin/wine64-preloader";
        let is = |sure, game: &str| Some((sure, game.to_string()));
        assert_eq!(found(&["/games/cs2"], "/games/cs2", "SteamAppId=730", &[]), is(Sure::Steam, "Counter-Strike 2"));
        assert_eq!(found(&["/games/bin/cs2"], "/games/bin/cs2", "", &[]), is(Sure::Listed, "Counter-Strike 2"));
        assert_eq!(found(&["Z:\\g\\VALORANT.exe", "-x"], wine, "", &[]), is(Sure::Listed, "VALORANT"));
        assert_eq!(found(&["Z:\\g\\Odd.exe"], wine, "LUTRIS~GAME~UUID=1 GAME~NAME=Odd_World", &[]), is(Sure::Named, "Odd World"));
        assert_eq!(found(&["Z:\\g\\OddWorld.exe"], wine, "HEROIC~APP~NAME=ab12", &[]), is(Sure::Launched, "OddWorld"));
        assert_eq!(found(&["/g/My Game.x86_64"], "/g/My Game.x86_64", "SteamAppId=0 SteamGameId=13835058055282163712", &[]), is(Sure::Launched, "My Game.x86_64"));
        assert_eq!(found(&["java", "-cp", "x", "org.prismlauncher.EntryPoint"], "/usr/lib/jvm/bin/java", "", &[]), is(Sure::Named, "Minecraft"));
        let own = [("Z:\\g\\Odd.exe".to_string(), "Mine".to_string()), ("/opt/tool".into(), "Tool".into())];
        assert_eq!(found(&["D:\\other\\odd.exe"], wine, "SteamAppId=730", &own), is(Sure::Own, "Mine"));
        assert_eq!(found(&["tool"], "/opt/tool", "", &own), is(Sure::Own, "Tool"));
    }

    #[test]
    fn leaves_other_programs_alone() {
        let wine = "/usr/bin/wine64-preloader";
        for (args, exe, env) in [
            (&["/usr/bin/kate"][..], "/usr/bin/kate", ""),
            // The Steam client and its helpers have no game, also while Steam prepares shaders
            (&["steam"], "/home/x/.steam/ubuntu12_32/steam", "SteamAppId=730"),
            (&["fossilize_replay"], "/home/x/.steam/fossilize_replay", "SteamAppId=730"),
            // A tool, for example a Proton version: an id, but no game
            (&["/g/tool"], "/g/tool", "SteamAppId=999999999"),
            // Wine services stay for a while after the game
            (&["C:\\windows\\system32\\services.exe"], wine, "SteamAppId=730"),
            (&["C:\\windows\\explorer.exe", "/desktop"], wine, "HEROIC~APP~NAME=ab12"),
            (&["/usr/bin/python3.14", "legendary"], "/usr/bin/python3.14", "HEROIC~APP~NAME=ab12"),
            (&["java", "-jar", "server.jar", "nogui"], "/usr/lib/jvm/bin/java", ""),
            // Any program can have this variable
            (&["/usr/bin/foo"], "/usr/bin/foo", "GAME~NAME=Foo"),
        ] {
            assert_eq!(found(args, exe, env, &[]), None, "{args:?}");
        }
    }

    #[test]
    fn a_short_break_is_not_the_end() {
        let grace = Duration::from_secs(30);
        let mut w = Watch::default();
        assert!(!w.open(grace));
        w.playing = Some(Game { name: "X".into(), exe: "x".into(), pid: 1, since: 0 });
        w.last_game = Some(Instant::now());
        assert!(w.open(grace));
        w.playing = None;
        assert!(w.open(grace) && !w.open(Duration::ZERO));
    }

    #[test]
    fn time_before_the_replay_does_not_name_a_clip() {
        let mut w = Watch::default();
        w.seen.extend([None, None, None, None, None, None, None, Some("X".to_string())]);
        assert_eq!(w.game(8), None);
        w.forget_past();
        assert_eq!(w.game(8).as_deref(), Some("X"));
    }

    #[test]
    fn xattr_roundtrip() {
        let p = std::env::temp_dir().join(format!("quantize-xattr-{}.mp4", std::process::id()));
        std::fs::write(&p, b"test").unwrap();
        if set(&p, "Counter-Strike 2").is_ok() {
            assert_eq!(label(&p).as_deref(), Some("Counter-Strike 2"));
        }
        let _ = std::fs::remove_file(&p);
    }
}
