//! The log: what Quantize does, what goes wrong, and the facts about the PC that explain a fault.
//! Stored in `quantize-log.txt` inside the config folder. Nothing sends it.
//! Only events go in, never a line for each frame. Clip names, folders and the name of the user stay out.

use crate::settings::{LocalTime, Settings};
use std::fs::File;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A larger file loses its older half.
const MOST: usize = if cfg!(test) { 1 << 16 } else { 1 << 20 };
const GB: f64 = (1u64 << 30) as f64;

/// Off in tests, and until `open` read the settings.
static ON: AtomicBool = AtomicBool::new(false);
static WHO: OnceLock<&str> = OnceLock::new();
static QUEUE: OnceLock<SyncSender<Job>> = OnceLock::new();
/// The last step of the start.
static STEP: Mutex<&str> = Mutex::new("");

enum Job {
    /// The start of the line, the text, and whether it is a fault.
    Line(String, String, bool),
    /// The reason, and the facts about the PC.
    Facts(String, String),
    /// Flush repetitions and an optional final crash report before replying.
    Done(SyncSender<()>, Option<String>),
}

pub fn path() -> PathBuf {
    Settings::config_dir().join("quantize-log.txt")
}

pub fn is_on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// At the start of each process. `who` is its name in the log.
pub fn open(who: &'static str) {
    let _ = WHO.set(who);
    let (q, jobs) = sync_channel(1000);
    if std::thread::Builder::new().spawn(move || writer(jobs, &path())).is_ok() {
        let _ = QUEUE.set(q);
    }
    set(Settings::load().log);
    std::panic::set_hook(Box::new(|e| crash(&e.to_string())));
}

/// Something happened.
pub fn note(text: impl AsRef<str>) {
    put(text.as_ref(), false)
}

/// Something went wrong. The writer puts this line on the disk itself.
pub fn fault(text: impl AsRef<str>) {
    put(text.as_ref(), true)
}

pub fn step(name: &'static str) {
    *STEP.lock().unwrap() = name;
}

pub fn last_step() -> &'static str {
    *STEP.lock().unwrap()
}

/// Does this line go into the file? A fault that comes again every two seconds must not fill it.
fn again(last: &mut (String, u32), text: &str) -> Option<String> {
    if last.0 == text {
        last.1 += 1;
        let tens = 10u32.pow(last.1.ilog10());
        return (last.1 >= 10 && last.1 == tens).then(|| format!("The same, {} times now", last.1));
    }
    let was = std::mem::replace(last, (text.to_string(), 1));
    Some(if was.1 > 1 { format!("(The line before came {} times)\n{text}", was.1) } else { text.to_string() })
}

/// Never waits: neither the recording nor its new start after a fault may depend on the disk.
fn put(text: &str, bad: bool) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    send(Job::Line(stamp(bad), text, bad));
}

fn send(job: Job) {
    if let Some(q) = QUEUE.get() {
        let _ = q.try_send(job);
    }
}

/// The one thread of this process that writes.
fn writer(jobs: Receiver<Job>, path: &Path) {
    let mut last = Default::default();
    for job in jobs {
        match job {
            Job::Line(start, text, bad) => {
                if let Some(t) = again(&mut last, &text) {
                    let lines: String = t.lines().map(|l| line(&start, l)).collect();
                    append(path, &lines, bad);
                }
            }
            Job::Facts(why, facts) if ON.load(Ordering::Relaxed) => {
                let end = repetitions(&mut last);
                append(path, &format!("{end}\n{why}{facts}\n"), false);
            }
            Job::Facts(..) => {}
            Job::Done(tell, crash) => {
                let mut end = repetitions(&mut last);
                if let Some(text) = &crash {
                    end.push_str(&line(&stamp(true), text));
                }
                if !end.is_empty() {
                    append(path, &end, crash.is_some());
                }
                let _ = tell.try_send(());
            }
        }
    }
}

fn repetitions(last: &mut (String, u32)) -> String {
    let (_, count) = std::mem::take(last);
    if count > 1 {
        line(&stamp(false), &format!("(The line before came {count} times)"))
    } else {
        String::new()
    }
}

/// Before a process ends: waits until the lines are in the file, but not for a disk that hangs.
pub fn finish(most: Duration) {
    if let Some(q) = QUEUE.get() {
        written(q, most, None);
    }
}

/// True: all lines are in the file.
fn written(q: &SyncSender<Job>, most: Duration, crash: Option<String>) -> bool {
    let end = Instant::now() + most;
    let (tell, done) = sync_channel(1);
    let mut job = Job::Done(tell, crash);
    while let Err(TrySendError::Full(j)) = q.try_send(job) {
        if Instant::now() >= end {
            return false;
        }
        job = j;
        std::thread::sleep(Duration::from_millis(5));
    }
    done.recv_timeout(end.saturating_duration_since(Instant::now())).is_ok()
}

/// The start of a line: the time of the event, and not of the write.
fn stamp(bad: bool) -> String {
    let t = LocalTime::now();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}  {:<8}  {}",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.millisecond,
        WHO.get().unwrap_or(&""),
        if bad { "FAULT: " } else { "" }
    )
}

fn line(start: &str, text: &str) -> String {
    format!("{start}{}\n", private(text))
}

/// Cross-process + cross-thread lock using `flock` on a dedicated lockfile.
struct Alone(Option<File>);

impl Alone {
    fn lock_path() -> PathBuf {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let name = if cfg!(test) {
            format!("quantize-log-test-{}.lock", std::process::id())
        } else {
            "quantize-log.lock".into()
        };
        base.join(name)
    }

    fn wait() -> Alone {
        let p = Self::lock_path();
        let Ok(f) = File::options().read(true).write(true).create(true).open(&p) else {
            return Alone(None);
        };
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 { Alone(Some(f)) } else { Alone(None) }
    }

    fn locked(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for Alone {
    fn drop(&mut self) {
        if let Some(ref f) = self.0 {
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

/// An error has no place to go: the folder cannot be written.
fn append(path: &Path, text: &str, sure: bool) {
    let alone = Alone::wait();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(mut f) = File::options().append(true).create(true).open(path) else { return };
    let _ = f.write_all(text.as_bytes());
    if sure {
        let _ = f.sync_data();
    }
    let long = f.metadata().map_or(false, |m| m.len() > MOST as u64);
    drop(f);
    if long && alone.locked() {
        if let Ok(all) = std::fs::read(path) {
            let _ = crate::settings::write_whole(path, &newer(&all));
        }
    }
}

/// Any process can rotate the file, even before the recorder knows the facts.
/// Keep the latest version line and its indented rows if they would be discarded.
fn newer(all: &[u8]) -> String {
    let from = all.len().saturating_sub(MOST / 2);
    let from = all[from..].iter().position(|b| *b == b'\n').map_or(from, |i| from + i + 1);
    let text = String::from_utf8_lossy(all);
    let mut head = String::new();
    if let Some(i) = text.rfind("\nQuantize ").map(|i| i + 1).or_else(|| text.starts_with("Quantize ").then_some(0)) {
        let mut rows = text[i..].split_inclusive('\n');
        head.push_str(rows.next().unwrap());
        head.extend(rows.take_while(|l| l.starts_with("  ")));
        if i >= from || head.len() > MOST / 2 {
            head.clear();
        }
    }
    format!("{head}(Older lines are gone, so the file stays small)\n\n{}", String::from_utf8_lossy(&all[from..]))
}

/// Users put this file on a public page. Their Linux account name and home path do not belong there.
fn private(text: &str) -> String {
    static ME: OnceLock<(String, String)> = OnceLock::new();
    let (home, name) = ME.get_or_init(|| {
        let of = |k: &str| std::env::var(k).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
        let u = of("USER");
        let u = if u.is_empty() { of("LOGNAME") } else { u };
        (of("HOME"), u)
    });
    hide(&hide(text, home, "$HOME"), name, "<user>")
}

/// Replaces `what` where it is a whole word. Upper and lower case are the same.
fn hide(text: &str, what: &str, with: &str) -> String {
    let (t, w): (Vec<char>, Vec<char>) = (text.chars().collect(), what.chars().collect());
    if w.is_empty() {
        return text.to_string();
    }
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let (mut out, mut i) = (String::new(), 0);
    while i < t.len() {
        let end = i + w.len();
        let here = end <= t.len() && t[i..end].iter().zip(&w).all(|(a, b)| same(*a, *b));
        let whole = (i == 0 || !t[i - 1].is_alphanumeric()) && t.get(end).map_or(true, |c| !c.is_alphanumeric());
        if here && whole {
            out.push_str(with);
            i = end;
        } else {
            out.push(t[i]);
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------- a crash

/// The writer or the disk may be stuck. Never do file I/O on the crashing thread.
pub fn crash(text: &str) {
    if let Some(q) = QUEUE.get().filter(|_| is_on()) {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        written(q, Duration::from_millis(300), Some(format!("Crash: {text}")));
    }
}

// ---------------------------------------------------------------- the facts

/// The recorder starts, or the user turned the log on: the facts about the PC and the settings.
pub fn begin(why: &str, s: &Settings) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let mut first = format!("Quantize {}\n", crate::update::VERSION);
    let (why, s) = (line(&stamp(false), why), s.clone());
    std::thread::spawn(move || {
        for l in pc() {
            first.push_str(&format!("  {}\n", private(&l)));
        }
        for (k, v) in facts(&s) {
            first.push_str(&format!("  {k}: {v}\n"));
        }
        if let Some(b) = crate::media::free_space(&s.folder) {
            first.push_str(&format!("  Free space for clips: {:.0} GB\n", b as f64 / 1e9));
        }
        send(Job::Facts(why, first));
    });
}

/// The settings that can explain a fault. No folder, and no own text for the clip names.
fn facts(s: &Settings) -> Vec<(&'static str, String)> {
    let on = |b: bool| if b { "on" } else { "off" }.to_string();
    let own = |t: &str| if t.is_empty() { "automatic" } else { "chosen by the user" };
    vec![
        ("Keys", s.keys().iter().map(|k| format!("{} {} s", k.name(), k.seconds)).collect::<Vec<_>>().join(", ")),
        ("Recording key", s.record().map_or("none".into(), |k| k.name())),
        ("Video", format!(
            "{}, {} fps, quality {}, {} ({})",
            if s.height == 0 { "size of the screen".into() } else { format!("{} lines", s.height) },
            s.fps,
            s.quality,
            crate::encoder::VideoCodec::from_u32(s.codec).label(),
            crate::encoder::EncoderSpeed::from_u32(s.enc_preset).label(),
        )),
        ("Recorded screen", own(&s.screen).into()),
        ("Replay", format!("{}, {}", if s.disk { "on the disk" } else { "in RAM" }, if s.on_game { "only while a game is open" } else { "always on" })),
        ("Audio tracks", if s.audio_tracks == 0 { "automatic".into() } else { format!("{} custom", s.audio_tracks) }),
        ("Desktop sound", if s.desktop_audio { format!("on, device {}", own(&s.sound_device)) } else { on(false) }),
        ("Microphone", if s.mic { format!("on, device {}, {} %", own(&s.mic_device), s.mic_volume) } else { on(false) }),
        ("Storage limit", if s.limit_gb == 0 { on(false) } else { format!("{} GB", s.limit_gb) }),
        ("Popup, sound, folders for games", [s.popup, s.sound, s.folders].map(on).join(", ")),
        ("Discord status, updates", [s.discord, s.updates].map(on).join(", ")),
    ]
}

/// What the user changed in the settings.
pub fn changes(old: &Settings, new: &Settings) {
    for ((k, a), (_, b)) in facts(old).into_iter().zip(facts(new)) {
        if a != b {
            note(format!("Setting changed. {k}: {b} (before: {a})"));
        }
    }
}

pub fn pc() -> Vec<String> {
    let mut out = vec![];
    // Distro & kernel
    let distro = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim_matches('"').to_string()))
        .unwrap_or_else(|| "Linux".into());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "?".into());
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "?".into());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "?".into());
    out.push(format!("{distro}, kernel {kernel}, {desktop} ({session})"));

    // CPU
    let cpu = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("model name")).and_then(|v| v.split_once(':')).map(|(_, v)| v.trim().to_string()))
        .unwrap_or_else(|| "?".into());
    out.push(format!("Processor: {cpu}, {} threads", std::thread::available_parallelism().map_or(0, |n| n.get())));

    // RAM
    if let Ok(mem) = std::fs::read_to_string("/proc/meminfo") {
        let kb = |key: &str| -> Option<u64> {
            mem.lines().find_map(|l| l.strip_prefix(key))?.split_whitespace().next()?.parse().ok()
        };
        if let (Some(tot), Some(avail)) = (kb("MemTotal:"), kb("MemAvailable:")) {
            out.push(format!("RAM: {:.1} GB, {:.1} GB free", tot as f64 * 1024.0 / GB, avail as f64 * 1024.0 / GB));
        }
    }

    // GPUs from /sys/class/drm
    if let Ok(rd) = std::fs::read_dir("/sys/class/drm") {
        let mut cards: Vec<PathBuf> = rd.flatten().map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("card") && !n.contains('-')))
            .collect();
        cards.sort();
        for card in cards {
            let dev = card.join("device");
            let vendor = std::fs::read_to_string(dev.join("vendor")).map(|s| s.trim().to_string()).unwrap_or_default();
            let device = std::fs::read_to_string(dev.join("device")).map(|s| s.trim().to_string()).unwrap_or_default();
            let driver = std::fs::read_link(dev.join("driver")).ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "?".into());
            let vname = match vendor.as_str() {
                "0x10de" => "NVIDIA",
                "0x1002" => "AMD",
                "0x8086" => "Intel",
                _ => &vendor,
            };
            if !vendor.is_empty() {
                let extra = if vendor == "0x10de" {
                    std::fs::read_to_string("/proc/driver/nvidia/version")
                        .ok()
                        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
                        .map(|v| format!(", {v}"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                out.push(format!("Graphics card: {vname} {device}, driver {driver}{extra}"));
            }
        }
    }

    for (i, s) in crate::screens::list().iter().enumerate() {
        out.push(format!("  Screen {}: {} x {}, {} Hz", i + 1, s.w, s.h, s.hz));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_line_again() {
        let mut last = Default::default();
        let mut got = vec![];
        for _ in 0..250 {
            got.extend(again(&mut last, "a"));
        }
        assert_eq!(got, ["a", "The same, 10 times now", "The same, 100 times now"]);
        assert_eq!(again(&mut last, "b").unwrap(), "(The line before came 250 times)\nb");
        assert_eq!(again(&mut last, "c").unwrap(), "c");
    }

    #[test]
    fn no_user_name() {
        let h = |t: &str| hide(&hide(t, "/home/zoë", "$HOME"), "zoë", "<user>");
        assert_eq!(h("not found: /home/zoË/Videos/x"), "not found: $HOME/Videos/x");
        assert_eq!(h("Headset (ZOË's AirPods)"), "Headset (<user>'s AirPods)");
        assert_eq!(h("Zoëy /home/Zoëy"), "Zoëy /home/Zoëy");
        assert_eq!(hide("abc", "", "x"), "abc");
        assert_eq!(hide("J's headset, Joy", "j", "<user>"), "<user>'s headset, Joy");
        assert_eq!(hide("", "ab", "x"), "");
    }

    #[test]
    fn stays_small() {
        let p = std::env::temp_dir().join(format!("quantize-log-{}.txt", std::process::id()));
        std::fs::write(&p, "Quantize 1\n  the pc\n\n").unwrap();
        let mut most = 0;
        for i in 0..30_000 {
            append(&p, &format!("line {i} {}\n", "x".repeat(50)), false);
            most = most.max(std::fs::metadata(&p).unwrap().len());
        }
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(most < MOST as u64 + 1000 && t.len() > MOST / 4, "{most} {}", t.len());
        assert!(t.starts_with("Quantize 1\n  the pc\n(Older lines") && t.ends_with("x\n") && t.contains("line 29999 "));
        let nr: Vec<u32> = t.lines().filter_map(|l| l.strip_prefix("line ")?.split(' ').next()?.parse().ok()).collect();
        assert!(nr.windows(2).all(|w| w[0] + 1 == w[1]));
        assert_eq!(t.lines().filter(|l| l.starts_with("line ")).count() + 4, t.lines().count());
    }

    #[test]
    fn no_line_is_lost() {
        let p = std::env::temp_dir().join(format!("quantize-log-many-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&p);
        const N: usize = 4000;
        std::thread::scope(|s| {
            for n in 0..4 {
                let p = &p;
                s.spawn(move || (0..N).for_each(|i| append(p, &format!("{n} {i} end\n"), false)));
            }
        });
        let t = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(t.contains("(Older lines"));
        let mut seen = 0;
        for n in 0..4 {
            let nr: Vec<usize> = t.lines().filter_map(|l| l.strip_prefix(&format!("{n} "))?.strip_suffix(" end")?.parse().ok()).collect();
            assert!(nr.windows(2).all(|w| w[0] + 1 == w[1]), "writer {n} lost a line");
            assert!(nr.last().map_or(true, |l| *l == N - 1), "writer {n} lost its end");
            seen += nr.len();
        }
        assert!(seen > 1000 && seen + 2 == t.lines().count(), "{seen}");
    }

    #[test]
    fn the_caller_never_waits() {
        let p = std::env::temp_dir().join(format!("quantize-wait-{}.txt", std::process::id()));
        let (q, _jobs) = sync_channel(2);
        QUEUE.set(q).ok().unwrap();
        set(true);
        let t = Instant::now();
        (0..5000).for_each(|i| fault(format!("fault {i}")));
        set(false);
        assert!(t.elapsed().as_millis() < 1000);
        let t = Instant::now();
        finish(Duration::from_millis(50));
        assert!(t.elapsed().as_millis() < 1000);
        set(true);
        let t = Instant::now();
        crash("stuck writer");
        set(false);
        assert!(t.elapsed() < Duration::from_secs(1));
        for on in [false, true] {
            set(on);
            let (q, jobs) = sync_channel(2);
            q.send(Job::Facts("why\n".into(), "facts\n".into())).unwrap();
            drop(q);
            writer(jobs, &p);
            set(false);
            assert_eq!(std::fs::remove_file(&p).is_ok(), on);
        }
        let (q, jobs) = sync_channel(2);
        for i in 0..2 {
            q.send(Job::Line(String::new(), format!("last {i}"), false)).unwrap();
        }
        std::thread::scope(|s| {
            let (tell, held) = sync_channel(1);
            let p = &p;
            s.spawn(move || {
                let _alone = Alone::wait();
                tell.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(400));
                assert!(!p.exists(), "written while another process has the file");
            });
            held.recv().unwrap();
            assert!(!written(&q, Duration::from_millis(50), None));
            s.spawn(move || writer(jobs, p));
            assert!(written(&q, Duration::from_secs(10), None));
            assert_eq!(std::fs::read_to_string(p).unwrap(), "last 0\nlast 1\n");
            drop(q);
        });
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn finish_reports_repetitions_once() {
        let p = std::env::temp_dir().join(format!("quantize-finish-{}.txt", std::process::id()));
        let (q, jobs) = sync_channel(4);
        std::thread::scope(|s| {
            s.spawn(|| writer(jobs, &p));
            for _ in 0..3 {
                q.send(Job::Line(String::new(), "repeat".into(), false)).unwrap();
            }
            assert!(written(&q, Duration::from_secs(10), None));
            assert!(std::fs::read_to_string(&p).unwrap().ends_with("(The line before came 3 times)\n"));
            assert!(written(&q, Duration::from_secs(10), Some("Crash: test".into())));
            drop(q);
        });
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!(text.matches("came 3 times").count(), 1);
        assert!(text.ends_with("FAULT: Crash: test\n"));
    }

    #[test]
    fn settings_have_no_folder() {
        let s = Settings { folder: "/secret/dir".into(), name: "secret {game}".into(), screen: "secret".into(), mic: true, mic_device: "secret".into(), ..Default::default() };
        let t: String = facts(&s).into_iter().map(|f| format!("{}: {}\n", f.0, f.1)).collect();
        assert!(!t.contains("secret") && t.contains("F8 30 s"), "{t}");
    }
}
