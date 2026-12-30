//! Self-update check and helper (`quantize --update`, `quantize --is <ver>`).
//! Uses system `curl` so the resident binary carries zero TLS/HTTP crate overhead.

#![allow(dead_code)]

use crate::settings::Settings;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const PLACE: &str = match option_env!("QUANTIZE_UPDATE_URL") {
    Some(u) => u,
    None => "https://github.com/G-Man64/Quantize/releases",
};
const MOST: usize = 128 << 20;

pub static FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Progress {
    pub frac: f32,
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: f64,
    pub stage: &'static str,
}

impl Progress {
    pub fn format_speed(bps: f64) -> String {
        if bps >= 1_000_000.0 {
            format!("{:.1} MB/s", bps / 1_000_000.0)
        } else if bps >= 1_000.0 {
            format!("{:.0} KB/s", bps / 1_000.0)
        } else if bps > 0.0 {
            format!("{:.0} B/s", bps)
        } else {
            String::new()
        }
    }

    pub fn format_bytes(b: u64) -> String {
        if b >= 1_000_000 {
            format!("{:.1} MB", b as f64 / 1_000_000.0)
        } else if b >= 1_000 {
            format!("{:.0} KB", b as f64 / 1_000.0)
        } else {
            format!("{b} B")
        }
    }

    /// Compact human-readable progress line: e.g. `64% · 8.4 MB/s · 14.2 / 22.1 MB`.
    pub fn summary(&self) -> String {
        let pct = (self.frac.clamp(0.0, 1.0) * 100.0).round() as u32;
        let spd = Self::format_speed(self.speed_bps);
        match self.stage {
            "Connecting" => "Connecting...".into(),
            "Verifying" => format!("Verifying... {pct}%"),
            "Installing" => format!("Installing... {pct}%"),
            "Restarting" => "Restarting... 100%".into(),
            _ => {
                let mut parts = Vec::new();
                if self.total > 0 {
                    parts.push(format!("{pct}%"));
                }
                if !spd.is_empty() {
                    parts.push(spd);
                }
                if self.total > 0 {
                    parts.push(format!("{} / {}", Self::format_bytes(self.downloaded), Self::format_bytes(self.total)));
                } else if self.downloaded > 0 {
                    parts.push(Self::format_bytes(self.downloaded));
                }
                if parts.is_empty() {
                    format!("{pct}%")
                } else {
                    parts.join(" · ")
                }
            }
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum State {
    Unknown,
    Asking,
    Newest,
    Failed,
    New(String),
    Loading(String, Progress),
}

impl State {
    pub fn version(&self) -> Option<&str> {
        match self {
            State::New(v) | State::Loading(v, _) => Some(v),
            _ => None,
        }
    }
}

fn numbers(v: &str) -> Option<[u32; 3]> {
    let mut n = v.split('.').map(|p| p.parse().ok());
    let v = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(v)
}

pub fn newer(url: &str, now: &str) -> Option<String> {
    let v = url.rsplit_once("/tag/v")?.1.trim();
    (numbers(v)? > numbers(now)?).then(|| v.to_string())
}

pub fn load(url: &str) -> Result<Vec<u8>, String> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "120", "--compressed", url])
        .output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("HTTP error ({})", out.status));
    }
    if out.stdout.len() > MOST {
        return Err("response too large".into());
    }
    Ok(out.stdout)
}

fn probe_content_length(url: &str) -> u64 {
    let Ok(out) = Command::new("curl")
        .args(["-fsSLI", "--max-time", "10", url])
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut len = 0u64;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(n) = v.trim().parse::<u64>() {
                    if n > 0 {
                        len = n;
                    }
                }
            }
        }
    }
    len
}

/// Stream a download with live percentage, byte counts, and smoothed download speed.
pub fn load_with_progress(url: &str, step: &dyn Fn(Progress)) -> Result<Vec<u8>, String> {
    step(Progress { frac: 0.0, downloaded: 0, total: 0, speed_bps: 0.0, stage: "Connecting" });
    let total = probe_content_length(url);
    step(Progress { frac: 0.01, downloaded: 0, total, speed_bps: 0.0, stage: "Downloading" });

    let mut child = Command::new("curl")
        .args(["-fsSL", "--max-time", "300", url])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("curl failed: {e}"))?;

    let mut stdout = child.stdout.take().ok_or("no curl stdout")?;
    let mut data = if total > 0 && (total as usize) <= MOST {
        Vec::with_capacity(total as usize)
    } else {
        Vec::with_capacity(1 << 20)
    };
    let mut buf = [0u8; 32 * 1024];
    let started = Instant::now();
    let mut last_tick = started;
    let mut last_bytes = 0u64;
    let mut ewma_bps = 0.0f64;

    loop {
        let n = stdout.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.len() > MOST {
            let _ = child.kill();
            let _ = child.wait();
            return Err("response too large".into());
        }
        let now = Instant::now();
        let dt = now.duration_since(last_tick).as_secs_f64();
        if dt >= 0.06 {
            let got = data.len() as u64;
            let inst_bps = (got.saturating_sub(last_bytes)) as f64 / dt.max(0.001);
            ewma_bps = if ewma_bps <= 0.0 { inst_bps } else { ewma_bps * 0.65 + inst_bps * 0.35 };
            last_tick = now;
            last_bytes = got;
            let frac = if total > 0 {
                (got as f32 / total as f32).clamp(0.0, 1.0) * 0.92
            } else {
                // Smooth asymptotic indicator if server omitted Content-Length
                (1.0 - (-(got as f64) / 25_000_000.0).exp()) as f32 * 0.85
            };
            step(Progress { frac, downloaded: got, total, speed_bps: ewma_bps, stage: "Downloading" });
        }
    }

    let status = child.wait().map_err(|e| format!("curl wait: {e}"))?;
    if !status.success() {
        return Err(format!("HTTP error ({status})"));
    }
    let elapsed = started.elapsed().as_secs_f64().max(0.01);
    let final_bps = if ewma_bps > 0.0 { ewma_bps } else { data.len() as f64 / elapsed };
    step(Progress {
        frac: 0.92,
        downloaded: data.len() as u64,
        total: total.max(data.len() as u64),
        speed_bps: final_bps,
        stage: "Downloading",
    });
    Ok(data)
}

fn head_redirect_url(url: &str) -> Result<String, String> {
    let out = Command::new("curl")
        .args(["-fsSLI", "--max-time", "10", "-o", "/dev/null", "-w", "%{url_effective}", url])
        .output()
        .map_err(|e| format!("curl failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("HTTP error ({})", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn look() -> State {
    match head_redirect_url(&format!("{PLACE}/latest")) {
        Ok(url) => newer(&url, VERSION).map_or(State::Newest, State::New),
        Err(e) => {
            crate::log::note(format!("No answer from GitHub about updates: {e}"));
            State::Failed
        }
    }
}

fn is_appimage() -> bool {
    std::env::var_os("APPIMAGE").is_some_and(|s| !s.is_empty())
}

/// Start another AppImage as if from a clean shell. AppImageLauncher catches every AppImage start:
/// without the opt-out it asks to "Integrate and run", moves the new file away and the update fails.
/// `TARGET_APPIMAGE` comes from it too and would make the runtime open the old file.
fn clean_appimage_env(cmd: &mut Command) {
    if is_appimage() {
        for k in ["APPIMAGE", "APPDIR", "LD_LIBRARY_PATH", "TARGET_APPIMAGE", "REDIRECT_APPIMAGE"] {
            cmd.env_remove(k);
        }
        cmd.env("APPIMAGELAUNCHER_DISABLE", "1");
    }
}

fn files() -> Option<[PathBuf; 3]> {
    let exe = crate::app::launch_exe().ok()?;
    let name = exe.file_name()?.to_string_lossy().into_owned();
    Some([exe.clone(), exe.with_file_name(format!("{name}-update")), exe.with_file_name(format!("{name}-before-update"))])
}

fn runs(file: &Path, version: &str) -> bool {
    let mut cmd = Command::new(file);
    cmd.args(["--is", version]);
    clean_appimage_env(&mut cmd);
    let Ok(mut p) = cmd.spawn() else { return false };
    let t = Instant::now();
    while t.elapsed().as_secs() < 15 {
        match p.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => break,
        }
    }
    let _ = p.kill();
    let _ = p.wait();
    false
}

fn swap(exe: &Path, new: &Path, old: &Path) -> std::io::Result<()> {
    let _files = FILES.lock();
    let _ = std::fs::remove_file(old);
    std::fs::rename(exe, old)?;
    std::fs::rename(new, exe).map_err(|e| {
        let _ = std::fs::rename(old, exe);
        e
    })
}

pub fn install(version: &str, step: &dyn Fn(Progress)) -> bool {
    let Some([exe, new, old]) = files() else { return false };
    let all = || -> Result<(), String> {
        let asset = if is_appimage() {
            format!("Quantize-{version}-x86_64.AppImage")
        } else {
            "quantize-linux-x86_64".to_string()
        };
        let data = load_with_progress(&format!("{PLACE}/download/v{version}/{asset}"), step)?;
        let total = data.len() as u64;
        step(Progress { frac: 0.94, downloaded: total, total, speed_bps: 0.0, stage: "Verifying" });
        if !data.starts_with(b"\x7fELF") {
            return Err("the download is not a Linux ELF binary".into());
        }
        std::fs::write(&new, data).map_err(|e| format!("write: {e}"))?;
        let _ = std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755));
        if !runs(&new, version) {
            return Err("the new program does not start here".into());
        }
        step(Progress { frac: 0.98, downloaded: total, total, speed_bps: 0.0, stage: "Installing" });
        swap(&exe, &new, &old).map_err(|e| format!("swap: {e}"))?;
        step(Progress { frac: 1.0, downloaded: total, total, speed_bps: 0.0, stage: "Restarting" });
        Ok(())
    };
    let done = all();
    match &done {
        Ok(_) => crate::log::note(format!("Updated from {VERSION} to {version}")),
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            crate::log::fault(format!("Update to {version} not possible, {e}"));
        }
    }
    done.is_ok()
}

pub fn clean(all: bool) {
    if let Some([_, new, old]) = files() {
        let _ = std::fs::remove_file(old);
        if all {
            let _ = std::fs::remove_file(new);
        }
    }
}

pub fn restart(state: isize) {
    let Ok(exe) = crate::app::launch_exe() else { return };
    let _ = crate::app::ipc_send("QUIT");
    // The recorder finishes open clips first. A new one started before that would just exit.
    crate::app::wait_until_stopped(Duration::from_secs(15));
    if state != 0 {
        let mut c = Command::new(&exe);
        c.arg("--again");
        if state == crate::app::PAUSED {
            c.arg("--paused");
        }
        clean_appimage_env(&mut c);
        let _ = c.spawn();
    }
    let mut ui = Command::new(&exe);
    ui.args(["--ui", "--updated"]);
    clean_appimage_env(&mut ui);
    let _ = ui.spawn();
}

pub fn helper() {
    clean(false);
    let State::New(v) = look() else { return };
    let mut s = Settings::load();
    let first = s.told != v;
    if first {
        s.told = v.clone();
        let _ = s.save();
    }
    if first {
        crate::toast::run("update", Some(v.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        let at = |v: &str| format!("https://github.com/G-Man64/Quantize/releases/tag/v{v}");
        assert_eq!(newer(&at("0.2.0"), "0.1.0").as_deref(), Some("0.2.0"));
        assert_eq!(newer(&at("0.10.0"), "0.9.1").as_deref(), Some("0.10.0"));
        for v in ["0.1.0", "0.0.9", "1.0", "1.0.0-beta", "1.2.3.4", "1.0.0/../x"] {
            assert_eq!(newer(&at(v), "0.1.0"), None, "{v}");
        }
        assert_eq!(newer("https://github.com/G-Man64/Quantize/releases", "0.1.0"), None);
    }

    #[test]
    fn swap_and_back() {
        let d = std::env::temp_dir().join(format!("quantize-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let [exe, new, old] = ["quantize", "quantize-update", "quantize-before-update"].map(|n| d.join(n));
        std::fs::write(&exe, "1").unwrap();
        assert!(swap(&exe, &new, &old).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"1");
        std::fs::write(&new, "2").unwrap();
        swap(&exe, &new, &old).unwrap();
        assert_eq!((std::fs::read(&exe).unwrap(), std::fs::read(&old).unwrap()), (b"2".to_vec(), b"1".to_vec()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn progress_formatting() {
        assert_eq!(Progress::format_speed(8_400_000.0), "8.4 MB/s");
        assert_eq!(Progress::format_speed(640_000.0), "640 KB/s");
        assert_eq!(Progress::format_bytes(22_100_000), "22.1 MB");
        let p = Progress { frac: 0.64, downloaded: 14_200_000, total: 22_100_000, speed_bps: 8_400_000.0, stage: "Downloading" };
        assert_eq!(p.summary(), "64% · 8.4 MB/s · 14.2 MB / 22.1 MB");
        let c = Progress { stage: "Connecting", ..Default::default() };
        assert_eq!(c.summary(), "Connecting...");
        let v = Progress { frac: 0.95, stage: "Verifying", ..Default::default() };
        assert_eq!(v.summary(), "Verifying... 95%");
    }
}
