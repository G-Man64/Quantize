//! The recorder thread: capture, encode, keep the last N seconds, save on request.
//! Runs PipeWire multi-track audio and crash-safe continuous recording (`film.rs`) on the exact same live stream.

#![allow(dead_code)]

use crate::encoder::{EncoderSpeed, RateControl, VideoCodec};
use crate::settings::LocalTime;
use crate::{audio, capture, encoder, film, h264, mp4, ring};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const STATE_STARTING: u32 = 0;
pub const STATE_RECORDING: u32 = 1;
pub const STATE_ERROR: u32 = 2;

#[derive(Clone)]
pub struct Config {
    pub fps: u32,
    pub clip_seconds: u32,
    pub rc: RateControl,
    pub quality: Option<u32>,
    pub codec: VideoCodec,
    pub speed: EncoderSpeed,
    pub height: u32,
    pub folder: PathBuf,
    pub desktop_audio: bool,
    pub mic: bool,
    pub sound_device: String,
    pub mic_device: String,
    pub audio_tracks: u32,
    pub track_devices: [String; 6],
    pub disk: bool,
    pub test: bool,
    pub probe: u32,
    pub trim: bool,
    pub no_fill: bool,
    pub no_direct: bool,
    pub no_shader: bool,
}

#[derive(Clone)]
pub struct Naming {
    pub pattern: String,
    pub date: u32,
    pub folders: bool,
}

#[derive(Clone, Default)]
pub struct Stats {
    pub screen: String,
    pub source: (u32, u32, f64),
    pub video: (u32, u32, u32),
    pub encoder: String,
    pub conversion: String,
    pub limit: u32,
    pub ms: u64,
    pub frames: u64,
    pub late: u64,
    pub images: u64,
    pub encoded: u64,
    pub bytes: u64,
    pub ring: usize,
    pub ram: usize,
    pub disk: bool,
    pub lost: u32,
    pub sound: usize,
    pub tracks: usize,
    pub devices: [String; 2],
    pub opens: u32,
    pub jumps: u32,
    pub saved: (u32, u64),
}

pub struct Shared {
    pub save: AtomicU32,
    pub quit: AtomicBool,
    pub saves_done: AtomicU32,
    pub beat: AtomicU32,
    pub fails: AtomicU32,
    pub state: AtomicU32,
    pub filled: AtomicU32,
    pub size: AtomicU32,
    pub game: Mutex<Option<String>>,
    pub name: Mutex<Naming>,
    pub screen: Mutex<String>,
    pub screen_nr: AtomicU32,
    pub stats: Mutex<Stats>,
    pub mic_volume: Arc<AtomicU32>,
    pub film: AtomicBool,
    pub film_ms: AtomicU32,
    pub film_game: Mutex<Option<String>>,
    pub on_saved: Mutex<Option<Box<dyn Fn(Option<PathBuf>) + Send + Sync>>>,
    pub on_film: Mutex<Option<Box<dyn Fn(usize) + Send + Sync>>>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Shared {
            save: AtomicU32::new(0),
            beat: AtomicU32::new(0),
            fails: AtomicU32::new(0),
            quit: AtomicBool::new(false),
            saves_done: AtomicU32::new(0),
            state: AtomicU32::new(STATE_STARTING),
            filled: AtomicU32::new(0),
            size: AtomicU32::new(0),
            game: Default::default(),
            name: Mutex::new(Naming { pattern: crate::settings::NAME.into(), date: 0, folders: false }),
            screen: Default::default(),
            screen_nr: AtomicU32::new(0),
            stats: Default::default(),
            mic_volume: Arc::new(AtomicU32::new(100)),
            film: AtomicBool::new(false),
            film_ms: AtomicU32::new(0),
            film_game: Default::default(),
            on_saved: Mutex::new(None),
            on_film: Mutex::new(None),
        })
    }
}

pub fn mono_ns() -> i64 {
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
    }
}

fn sleep_until_ns(due_ns: i64) {
    if due_ns <= mono_ns() {
        return;
    }
    let ts = libc::timespec {
        tv_sec: (due_ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (due_ns % 1_000_000_000) as libc::c_long,
    };
    unsafe {
        libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &ts, std::ptr::null_mut());
    }
}

pub fn clip_path(folder: &Path, name: &Naming, game: Option<&str>, time: LocalTime) -> PathBuf {
    let n = crate::settings::clip_name(&name.pattern, game, time, name.date);
    let of = crate::settings::file_name(game.unwrap_or(crate::games::DESKTOP));
    let folder = if name.folders && !of.is_empty() { folder.join(of) } else { folder.to_path_buf() };
    let mut p = folder.join(format!("{n}.mp4"));
    let mut i = 2;
    while p.exists() {
        p = folder.join(format!("{n} {i}.mp4"));
        i += 1;
    }
    p
}

/// The mean H.264 bitrate. The quality is a share of the best rate for this picture, and a picture with more
/// pixels per second needs fewer bits for each of them. The best rate for 3440x1440 at 60 fps is 105 Mbps.
pub fn bitrate_for(w: u32, h: u32, fps: u32, quality: u32) -> u32 {
    const BEST: f64 = 105e6;
    const ULTRAWIDE: f64 = 3440.0 * 1440.0 * 60.0;
    let q = quality.clamp(1, 100) as f64 / 100.0;
    let size = (w as f64 * h as f64 * fps as f64 / ULTRAWIDE).powf(0.75);
    (BEST * q * size).clamp(300_000.0, 240e6) as u32
}

pub fn bitrate_for_codec(w: u32, h: u32, fps: u32, quality: u32, codec: VideoCodec) -> u32 {
    let base = bitrate_for(w, h, fps, quality) as f64;
    let mult = match codec {
        VideoCodec::H264 => 1.0,
        VideoCodec::Hevc => 0.78,
        VideoCodec::Av1 => 0.68,
    };
    ((base * mult) as u32).max(300_000)
}

fn clip_audio(sh: &audio::AudioShared, first: u64, last: u64, fps: u32) -> Vec<mp4::AudioInfo> {
    use audio::{AAC_DELAY, FRAME, RATE};
    let d0 = first as i64 * RATE / fps as i64 + AAC_DELAY;
    let d1 = (last as i64 + 1) * RATE / fps as i64 + AAC_DELAY;
    let k_start = (d0 + FRAME - 1).div_euclid(FRAME).max(0) as u64;
    let k_end = ((d1 + FRAME - 1) / FRAME) as u64;
    let t = Instant::now();
    while sh.rings.lock().unwrap()[0].end() < k_end && t.elapsed().as_millis() < 600 && !sh.quit.load(Ordering::Relaxed) {
        sh.wake();
        std::thread::sleep(Duration::from_millis(10));
    }
    let names = sh.track_names.lock().unwrap().clone();
    let custom = sh.custom_mode.load(Ordering::Relaxed);
    let mut v: Vec<mp4::AudioInfo> = sh.rings.lock().unwrap().iter().enumerate().map(|(i, ring)| {
        let name = names.get(i).cloned().unwrap_or_else(|| if i == 0 { "Full Mix".into() } else { format!("Track {i}") });
        let (got, frames) = ring.range(k_start, k_end);
        let lead_ms = (((got as i64 * FRAME - d0).max(0) * 1000 + RATE / 2) / RATE) as u32;
        mp4::AudioInfo { frames, lead_ms, bitrate: audio::AAC_BITRATE, name }
    }).collect();
    let mix = v.remove(0);
    if mix.frames.is_empty() {
        return vec![];
    }
    if custom {
        // In custom multi-track mode (>=2 assigned tracks), keep every configured track consistently in the MP4
        if v.len() < 2 {
            v.clear();
        }
    } else {
        v.retain(|t| t.frames.iter().any(|f| f[..] != audio::SILENT_FRAME));
        if v.len() < 2 {
            v.clear();
        }
    }
    v.insert(0, mix);
    v
}

#[derive(PartialEq, Debug)]
pub enum Alarm {
    Stopped,
    Hangs,
    Again,
}

#[derive(Default)]
pub struct Guard {
    told: bool,
    fails: u32,
    beat: u32,
    still: u32,
}

impl Guard {
    const HANGS: u32 = 4;

    pub fn look(&mut self, state: u32, fails: u32, beat: u32) -> Option<Alarm> {
        self.still = if beat == self.beat { self.still + 1 } else { 0 };
        self.beat = beat;
        if self.still >= Self::HANGS {
            *self = Guard { told: true, ..Default::default() };
            return Some(Alarm::Hangs);
        }
        let failed = fails != self.fails;
        self.fails = fails;
        if state == STATE_RECORDING && (self.told || failed) {
            self.told = false;
            return Some(Alarm::Again);
        }
        if state != STATE_RECORDING && failed && !self.told {
            self.told = true;
            return Some(Alarm::Stopped);
        }
        None
    }
}

struct Quiet(Option<Arc<audio::AudioShared>>);
impl Drop for Quiet {
    fn drop(&mut self) {
        if let Some(sh) = &self.0 {
            sh.quit.store(true, Ordering::Relaxed);
            sh.wake();
        }
    }
}

static OPEN: (Mutex<u32>, Condvar) = (Mutex::new(0), Condvar::new());
struct Open;
impl Open {
    fn new() -> Open { *OPEN.0.lock().unwrap() += 1; Open }
}
impl Drop for Open {
    fn drop(&mut self) { *OPEN.0.lock().unwrap() -= 1; OPEN.1.notify_all(); }
}

pub fn wait_for_saves(most: Duration) {
    drop(OPEN.1.wait_timeout_while(OPEN.0.lock().unwrap(), most, |n| *n > 0));
}

pub static RESULTS: Mutex<VecDeque<Option<PathBuf>>> = Mutex::new(VecDeque::new());

pub fn saved(shared: &Shared, clip: Option<PathBuf>) {
    RESULTS.lock().unwrap().push_back(clip.clone());
    shared.saves_done.fetch_add(1, Ordering::Relaxed);
    if let Some(cb) = shared.on_saved.lock().unwrap().as_ref() {
        cb(clip);
    }
}

fn save_clip(
    cfg: &Config,
    shared: &Arc<Shared>,
    ring: &ring::Ring,
    n: u64,
    size: (u32, u32),
    fill: Option<&h264::StreamInfo>,
    sound: Option<&Arc<audio::AudioShared>>,
) {
    let want = shared.save.swap(0, Ordering::Relaxed).min(cfg.clip_seconds);
    if want == 0 {
        return;
    }
    let ((w, h), fps) = (size, cfg.fps);
    let clip_start = n.saturating_sub(want as u64 * fps as u64);
    let frames = ring.snapshot(clip_start);
    let fill2 = fill.cloned();
    let clip_end = n;
    let codec = ring.codec;
    let (vps, sps, pps) = (ring.vps.clone(), ring.sps.clone(), ring.pps.clone());
    let game = shared.game.lock().unwrap().clone();
    let (folder, name, time) = (cfg.folder.clone(), shared.name.lock().unwrap().clone(), LocalTime::now());
    let open = Open::new();
    let shared2 = shared.clone();
    let ash = sound.cloned();
    std::thread::spawn(move || {
        let whole = Instant::now();
        let path = clip_path(&folder, &name, game.as_deref(), time);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let frames = if codec == VideoCodec::H264 {
            h264::fill(frames, clip_start, clip_end, fill2.as_ref())
        } else {
            frames
        };
        let pps2 = match codec {
            VideoCodec::H264 => fill2.as_ref().map(|f| &f.pps[..]),
            VideoCodec::Hevc => (!vps.is_empty()).then_some(&vps[..]),
            VideoCodec::Av1 => None,
        };
        let info = mp4::VideoInfo { codec, width: w, height: h, fps, sps: &sps, pps: &pps, pps2 };
        let sound = match (ash, frames.first(), frames.last()) {
            (Some(sh), Some(f0), Some(f1)) => clip_audio(&sh, f0.index, f1.index, fps),
            _ => vec![],
        };
        let waited = whole.elapsed().as_millis();
        let mut done = None;
        let t = Instant::now();
        match mp4::write(&path, &info, &frames, &sound) {
            Ok((bytes, path)) => {
                shared2.stats.lock().unwrap().saved = (whole.elapsed().as_millis() as u32, bytes);
                let dur_s = (frames[frames.len() - 1].index - frames[0].index + 1) as f64 / fps as f64;
                println!(
                    "saved {} ({} frames, {:.1} s, {:.1} MB, {} audio frames in {} tracks, waited {waited} ms for audio, write {} ms)",
                    path.display(),
                    frames.len(),
                    dur_s,
                    bytes as f64 / 1e6,
                    sound.first().map_or(0, |a| a.frames.len()),
                    sound.len(),
                    t.elapsed().as_millis()
                );
                crate::log::note(format!(
                    "Clip saved: {:.1} s, {:.1} MB, {} sound tracks, {} ms",
                    dur_s, bytes as f64 / 1e6, sound.len(), whole.elapsed().as_millis()
                ));
                done = Some(path);
            }
            Err(e) => {
                println!("save failed: {e}");
                crate::log::fault(format!("Clip not saved, {} frames: {e}", frames.len()));
            }
        }
        if let Some(ref p) = done {
            let _ = crate::games::set(p, game.as_deref().unwrap_or(crate::games::DESKTOP));
        }
        saved(&shared2, done);
        drop(open);
    });
}

pub fn run(cfg: Config, shared: Arc<Shared>) {
    let mut consecutive_fails = 0u32;
    while !shared.quit.load(Ordering::Relaxed) {
        let attempt_start = Instant::now();
        let r = record(&cfg, &shared);
        shared.film_ms.store(0, Ordering::Relaxed);
        shared.state.store(STATE_ERROR, Ordering::Relaxed);
        match r {
            Ok(true) => break,
            Ok(false) => {
                consecutive_fails = 0;
                shared.state.store(STATE_STARTING, Ordering::Relaxed);
                continue;
            }
            Err(e) => {
                eprintln!("recorder stopped: {e}");
                crate::log::fault(format!("The recorder stopped, last step \"{}\": {e}", crate::log::last_step().trim()));
            }
        }
        shared.fails.fetch_add(1, Ordering::Relaxed);
        if shared.save.swap(0, Ordering::Relaxed) > 0 {
            saved(&shared, None);
        }
        if cfg.test {
            std::process::exit(1);
        }
        if attempt_start.elapsed() >= Duration::from_secs(15) {
            consecutive_fails = 1;
        } else {
            consecutive_fails = consecutive_fails.saturating_add(1);
        }
        let backoff_ms = (2000u64 << (consecutive_fails.saturating_sub(1).min(3))).min(15_000);
        for _ in 0..(backoff_ms / 100) {
            if shared.quit.load(Ordering::Relaxed) {
                return;
            }
            shared.beat.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn record(cfg: &Config, shared: &Arc<Shared>) -> Result<bool, String> {
    if cfg.probe == 2 {
        while !shared.quit.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(16));
        }
        return Ok(true);
    }

    let mut screen_nr = shared.screen_nr.load(Ordering::Relaxed);
    let screen = shared.screen.lock().unwrap().clone();
    let mut cap = match capture::Capture::new(cfg.fps, cfg.height, !cfg.no_shader, &screen, &shared.beat, &shared.quit) {
        Err(_) if shared.quit.load(Ordering::Relaxed) => return Ok(true),
        r => r?,
    };
    crate::stamp("capture ready");

    if cfg.probe == 1 {
        while !shared.quit.load(Ordering::Relaxed) {
            cap.grab(16);
        }
        return Ok(true);
    }

    let (w, h, fps) = (cap.out_w, cap.out_h, cfg.fps);
    let gop = fps * 2;
    let rc = match cfg.quality {
        Some(q) => {
            let mean = bitrate_for_codec(w, h, fps, q, cfg.codec);
            RateControl::PeakVbr(mean, mean + mean / 2)
        }
        None => cfg.rc,
    };

    let mut enc = encoder::Encoder::new(&cap, cfg.codec, cfg.speed, w, h, fps, rc, gop)?;
    crate::stamp("encoder ready");
    let active_codec = enc.codec;
    if active_codec != cfg.codec {
        crate::log::note(format!(
            "Requested {} encoder was unavailable; fell back to {} ({})",
            cfg.codec.label(), active_codec.label(), enc.name
        ));
    }

    if let RateControl::PeakVbr(mean, _) = rc {
        println!("bitrate limit {:.1} Mbit/s, buffer limit about {:.0} MB", mean as f64 / 1e6, mean as f64 / 8e6 * cfg.clip_seconds as f64);
    }
    println!("capture {w}x{h} at {fps} fps, encoder: {}, conversion: {}", enc.name, cap.method());
    crate::log::note(format!(
        "Records {} with {} x {}, {:.0} Hz. Clips: {w} x {h}, {fps} fps. Encoder: {}. Conversion: {}.",
        cap.target, cap.src_w, cap.src_h, cap.hz, enc.name, cap.method()
    ));

    let frames = cfg.clip_seconds as u64 * fps as u64;
    let store = if cfg.disk {
        ring::Store::new()
            .map_err(|e| crate::log::fault(format!("The replay cannot be on the disk, so it is in RAM: {e}")))
            .ok()
    } else {
        None
    };
    let disk = store.is_some();
    let mut ring = store.map_or_else(|| ring::Ring::new(frames), |s| ring::Ring::on_disk(frames, s));
    ring.codec = active_codec;
    if let Some(extra) = enc.extradata() {
        match active_codec {
            VideoCodec::Av1 => mp4::av1_extract_config(extra, &mut ring.sps),
            VideoCodec::Hevc => {
                let mut tmp = Vec::new();
                let _ = mp4::annexb_to_hvcc(extra, &mut tmp, &mut ring.vps, &mut ring.sps, &mut ring.pps);
            }
            VideoCodec::H264 => {
                let mut tmp = Vec::new();
                let _ = mp4::annexb_to_avcc(extra, &mut tmp, &mut ring.sps, &mut ring.pps);
            }
        }
    }
    {
        let mut s = shared.stats.lock().unwrap();
        *s = Stats {
            screen: cap.target.clone(),
            source: (cap.src_w, cap.src_h, cap.hz),
            video: (w, h, fps),
            encoder: enc.name.clone(),
            conversion: cap.method(),
            limit: if let RateControl::PeakVbr(mean, _) = rc { mean } else { 0 },
            disk,
            saved: s.saved,
            ..Default::default()
        };
    }

    let mut scratch: Vec<u8> = Vec::new();
    let start = mono_ns();
    let mut n: u64 = 0;
    shared.state.store(STATE_RECORDING, Ordering::Relaxed);
    if let Some(t) = crate::START.get() {
        println!("recording {} ms after program start", t.elapsed().as_millis());
    }

    // Multi-track PipeWire audio anchored to the exact same `start` timestamp
    let want_audio = cfg.audio_tracks > 0 || cfg.desktop_audio || cfg.mic;
    let audio = if want_audio {
        let sh = audio::AudioShared::new(cfg.clip_seconds + 4, shared.mic_volume.clone());
        let sh2 = sh.clone();
        let custom_n = cfg.audio_tracks.min(audio::MAX_PARTS as u32) as usize;
        let custom_specs: Vec<String> = cfg.track_devices[..custom_n].to_vec();
        let desktop = cfg.desktop_audio.then(|| cfg.sound_device.clone());
        let mic = cfg.mic.then(|| cfg.mic_device.clone());
        let thread = std::thread::spawn(move || {
            loop {
                let res = if custom_n > 0 {
                    audio::run_custom(sh2.clone(), start, &custom_specs)
                } else {
                    audio::run(sh2.clone(), start, desktop.as_deref(), mic.as_deref())
                };
                match res {
                    Ok(()) => break,
                    Err(e) => {
                        eprintln!("audio stopped: {e}");
                        crate::log::fault(format!("The sound stopped: {e}"));
                        for _ in 0..20 {
                            if !sh2.quit.load(Ordering::Relaxed) {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                        if sh2.quit.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                }
            }
            sh2.quit.store(true, Ordering::Relaxed);
        });
        Some((sh, thread))
    } else {
        None
    };
    let _quiet = Quiet(audio.as_ref().map(|a| a.0.clone()));

    let mut film: Option<film::Film> = None;
    let mut ending: Vec<std::thread::JoinHandle<()>> = vec![];

    let (mut work_sum_ns, mut work_max_ns, mut late_frames, mut new_images) = (0i64, 0i64, 0u64, 0u64);
    let mut fill: Option<h264::StreamInfo> = None;
    let mut fill_checked = false;
    let (mut encoded, mut key_at, mut changed_since_key) = (0u64, 0u64, false);
    let mut bytes_total: u64 = 0;

    const IDLE_PASSES: u32 = 2;
    const IDLE_WAIT_MS: u32 = 250;
    let mut idle_passes = 0u32;
    let tick = |t: i64| ((t - start) as i128 * fps as i128 / 1_000_000_000i128).max(0) as u64;

    let (mut gone, mut pass) = (0u128, Instant::now());
    let mut stats_at = Instant::now();
    let mut again = false;
    crate::log::step("recording");

    while !shared.quit.load(Ordering::Relaxed) {
        shared.beat.fetch_add(1, Ordering::Relaxed);
        let took = std::mem::replace(&mut pass, Instant::now()).elapsed().as_millis().min(300);
        let was = n;
        let before = gone;
        gone = if cap.is_lost() { gone + took } else { 0 };
        if before > 0 && gone == 0 {
            crate::log::note(format!("The picture of the screen is back. The last wait was {before} ms"));
        }
        if gone >= 5000 {
            return Err("Screen capture stream lost for >5 s".into());
        }

        let nr = shared.screen_nr.load(Ordering::Relaxed);
        if nr != screen_nr {
            screen_nr = nr;
            cap.aim(&shared.screen.lock().unwrap());
            idle_passes = 0;
        }
        if cap.elsewhere {
            again = true;
            break;
        }

        let changed;
        let t0;
        let slept = fill.is_some() && idle_passes >= IDLE_PASSES && enc.idle();
        if slept {
            let mut wait_ms = IDLE_WAIT_MS;
            if changed_since_key {
                let due = start + ((key_at + gop as u64) as i128 * 1_000_000_000i128 / fps as i128) as i64;
                wait_ms = ((due - mono_ns()) / 1_000_000).clamp(1, IDLE_WAIT_MS as i64) as u32;
            }
            changed = cap.grab(wait_ms);
            t0 = mono_ns();
            n = n.max(tick(t0) + 1);
        } else {
            let on_time = tick(mono_ns());
            if on_time > n {
                late_frames += on_time - n;
                n = on_time;
            }
            let due = start + (n as i128 * 1_000_000_000i128 / fps as i128) as i64;
            sleep_until_ns(due);
            t0 = mono_ns();
            changed = cap.grab(0);
        }

        if n - was > 30 * fps as u64 && film.is_some() {
            crate::log::note("The PC was asleep, so the recording ended");
            shared.film.store(false, Ordering::Relaxed);
            ending.extend(film.take().map(|x| x.stop()));
        }

        if changed {
            new_images += 1;
            idle_passes = 0;
        } else {
            idle_passes = idle_passes.saturating_add(1);
        }

        if !fill_checked && ring.headers_ready() {
            fill_checked = true;
            if active_codec == VideoCodec::H264 && enc.can_force && !cfg.no_fill {
                fill = h264::StreamInfo::parse(&ring.sps, &ring.pps);
            }
            cap.direct = fill.is_some() && !cfg.no_direct;
            println!("repeat frames: {}", if fill.is_some() { "on" } else { "off" });
            if active_codec == VideoCodec::H264 && fill.is_none() && !cfg.no_fill {
                crate::log::note("This encoder cannot repeat frames, so a still screen needs more work");
            }
        }

        let key_due = encoded == 0 || n.saturating_sub(key_at) >= gop as u64;
        let mut produced = true;
        {
            let ring = &mut ring;
            let film = &mut film;
            let scratch = &mut scratch;
            let bytes_total = &mut bytes_total;
            let mut sink = |data: &[u8], pts: i64, pkt_key: bool| {
                scratch.clear();
                let key = match active_codec {
                    VideoCodec::H264 => mp4::annexb_to_avcc(data, scratch, &mut ring.sps, &mut ring.pps) || pkt_key,
                    VideoCodec::Hevc => mp4::annexb_to_hvcc(data, scratch, &mut ring.vps, &mut ring.sps, &mut ring.pps) || pkt_key,
                    VideoCodec::Av1 => mp4::av1_parse_packet(data, scratch, &mut ring.sps) || pkt_key,
                };
                if scratch.is_empty() {
                    return;
                }
                *bytes_total += scratch.len() as u64;
                let f = mp4::Frame { data: scratch[..].into(), key, index: pts.max(0) as u64 };
                if let Some(x) = film {
                    x.frame(&f);
                }
                ring.push(f);
            };

            if (changed || fill.is_none()) && cap.has_frame {
                let keyframe = enc.can_force && key_due;
                if keyframe || encoded == 0 {
                    key_at = n;
                    changed_since_key = false;
                } else {
                    changed_since_key = true;
                }
                encoded += 1;
                let frame = cap.last_frame;
                enc.encode_frame(&cap, &frame, n, keyframe, &mut sink)?;
            } else if key_due && changed_since_key && enc.keyframe_again(n, &mut sink)? {
                key_at = n;
                changed_since_key = false;
                encoded += 1;
            } else {
                enc.poll(&mut sink)?;
                produced = !slept;
            }
        }
        if let (true, false, Some(x)) = (slept, produced, &mut film) {
            x.still(n);
        }

        let dt = mono_ns() - t0;
        work_sum_ns += dt;
        work_max_ns = work_max_ns.max(dt);
        if produced {
            n += 1;
        }

        let want = shared.film.load(Ordering::Relaxed);
        if want && film.is_none() && fill_checked && ring.len() > 0 {
            let s = film::Setup {
                folder: cfg.folder.clone(),
                codec: active_codec,
                size: (w, h),
                fps,
                vps: ring.vps.clone(),
                sps: ring.sps.clone(),
                pps: ring.pps.clone(),
                info: fill.clone(),
                audio: audio.as_ref().map(|a| a.0.clone()),
            };
            film = Some(film::Film::start(s, ring.snapshot(n), n, enc.idle(), shared));
        }
        if film.as_ref().map_or(false, |x| !want || x.ended()) {
            ending.retain(|t| !t.is_finished());
            ending.extend(film.take().map(|x| x.stop()));
        }
        shared.film_ms.store(
            film.as_ref().map_or(0, |x| (n.saturating_sub(x.from) * 1000 / fps as u64) as u32 + 1),
            Ordering::Relaxed,
        );

        let whole = cfg.clip_seconds as u64 * fps as u64;
        shared.filled.store((n.min(whole) * 1000 / fps as u64) as u32, Ordering::Relaxed);
        shared.size.store((ring.bytes as u64 / 1000) as u32 + cfg.clip_seconds * 24, Ordering::Relaxed);

        if stats_at.elapsed().as_millis() >= 500 {
            stats_at = Instant::now();
            let mut s = shared.stats.lock().unwrap();
            s.source = (cap.src_w, cap.src_h, cap.hz);
            s.ms = ((mono_ns() - start) / 1_000_000).max(0) as u64;
            (s.frames, s.late, s.images, s.encoded, s.bytes) = (n, late_frames, new_images, encoded, bytes_total);
            (s.ring, s.ram, s.lost) = (ring.bytes, ring.ram, cap.lost_count);
            if let Some((a, _)) = &audio {
                let r = a.rings.lock().unwrap();
                (s.sound, s.tracks) = (r.iter().map(|r| r.bytes()).sum(), r.len());
                (s.opens, s.jumps) = (a.opens.load(Ordering::Relaxed), a.resyncs.load(Ordering::Relaxed));
                s.devices.clone_from(&a.devices.lock().unwrap());
            }
        }

        save_clip(cfg, shared, &ring, n, (w, h), fill.as_ref(), audio.as_ref().map(|a| &a.0));
    }
    save_clip(cfg, shared, &ring, n, (w, h), fill.as_ref(), audio.as_ref().map(|a| &a.0));

    let secs = ((mono_ns() - start) as f64 / 1e9).max(0.001);
    let made = n.saturating_sub(late_frames);
    println!("frames {made} in {secs:.1} s ({:.2} fps), left out {late_frames}, new screen images {new_images}, encoded {encoded}", made as f64 / secs);
    println!("work per frame: mean {:.2} ms, max {:.2} ms", (work_sum_ns as f64 / 1e6) / made.max(1) as f64, work_max_ns as f64 / 1e6);
    println!(
        "mean bitrate {:.2} Mbit/s, buffer {} frames, {:.1} MB, capture lost {} times",
        bytes_total as f64 * 8.0 / secs / 1e6,
        ring.len(),
        ring.bytes as f64 / 1e6,
        cap.lost_count
    );

    ending.extend(film.take().map(|x| x.stop()));
    for t in ending {
        while !t.is_finished() {
            shared.beat.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let t = Instant::now();
    while audio.is_some() && *OPEN.0.lock().unwrap() > 0 && t.elapsed().as_millis() < 700 {
        shared.beat.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Some((sh, thread)) = audio {
        sh.quit.store(true, Ordering::Relaxed);
        sh.wake();
        let _ = thread.join();
        let rings = sh.rings.lock().unwrap();
        println!(
            "audio: buffer {:.2} MB, device opens {}, position jumps {}, late packets {}",
            rings.iter().map(|r| r.bytes()).sum::<usize>() as f64 / 1e6,
            sh.opens.load(Ordering::Relaxed),
            sh.resyncs.load(Ordering::Relaxed),
            sh.late.load(Ordering::Relaxed)
        );
    }
    wait_for_saves(Duration::from_secs(10));

    drop(enc);
    drop(cap);
    Ok(!again)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard() {
        let mut g = Guard::default();
        assert_eq!(g.look(STATE_STARTING, 0, 0), None);
        assert_eq!(g.look(STATE_RECORDING, 0, 5), None);
        assert_eq!(g.look(STATE_ERROR, 1, 9), Some(Alarm::Stopped));
        assert_eq!(g.look(STATE_ERROR, 2, 12), None);
        assert_eq!(g.look(STATE_RECORDING, 2, 20), Some(Alarm::Again));
        assert_eq!(g.look(STATE_RECORDING, 2, 30), None);
        assert_eq!(g.look(STATE_RECORDING, 3, 40), Some(Alarm::Again));
        for _ in 0..3 {
            assert_eq!(g.look(STATE_RECORDING, 3, 40), None);
        }
        assert_eq!(g.look(STATE_RECORDING, 3, 40), Some(Alarm::Hangs));
        assert_eq!(g.look(STATE_STARTING, 0, 2), None);
        assert_eq!(g.look(STATE_RECORDING, 0, 9), Some(Alarm::Again));
        assert_eq!(g.look(STATE_RECORDING, 0, 11), None);
    }

    #[test]
    fn short_clip_of_a_long_buffer() {
        let mut ring = ring::Ring::new(600);
        for i in 0..1000u64 {
            ring.push(mp4::Frame { data: [0u8][..].into(), key: i % 120 == 0, index: i });
        }
        let part = |from: u64| ring.snapshot(from).first().map(|f| f.index);
        assert_eq!((part(900), part(840), part(839), part(400), part(0)), (Some(840), Some(840), Some(720), Some(360), Some(360)));
    }

    #[test]
    fn bitrate_formula() {
        let mbps = |w, h, fps, q, codec| (bitrate_for_codec(w, h, fps, q, codec) as f64 / 1e6).round() as u32;
        use VideoCodec::*;
        // The default quality (70) and "Max" (90) on ultrawide and 1440p
        assert_eq!((mbps(3440, 1440, 60, 70, Av1), mbps(3440, 1440, 60, 90, Av1)), (50, 64));
        assert_eq!((mbps(2560, 1440, 60, 70, Av1), mbps(2560, 1440, 60, 90, Av1)), (40, 51));
        // Older codecs need more, smaller pictures less
        assert_eq!((mbps(3440, 1440, 60, 70, Hevc), mbps(3440, 1440, 60, 70, H264)), (57, 74));
        assert_eq!((mbps(1920, 1080, 60, 70, Av1), mbps(1920, 1080, 60, 70, H264)), (26, 38));
        assert_eq!((mbps(1920, 1080, 60, 60, H264), mbps(1280, 720, 30, 60, H264)), (33, 11));
        assert_eq!((bitrate_for(16, 16, 10, 1), bitrate_for(7680, 4320, 240, 100)), (300_000, 240_000_000));
    }
}
