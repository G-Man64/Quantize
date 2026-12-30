//! "Copy for Discord": makes a clip fit in 10 / 20 / 50 / 500 MB with the best picture and sound
//! that the size allows, as a faststart H.264 MP4 with BT.709 colour and the mixed audio track.
//!
//! What gives way first when a clip does not fit: resolution, then frame rate, never the bits that
//! each pixel needs to look clean. How many bits that is depends on the clip, so parts of it are
//! encoded at constant quality to measure it. The largest picture that stays clean is then encoded
//! with two-pass libx264, which is slower than a GPU but looks better at the same size.

#![allow(dead_code)]

use crate::cut::{self, Sound};
use crate::media::{self, seconds, EncodeError, Rate, Shape};
use std::ffi::CStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Discord file-size limits in MB: free, legacy free, Nitro Basic, Nitro.
pub const LIMITS: [(u32, &str); 4] = [(10, "10 MB"), (20, "20 MB"), (50, "50 MB"), (500, "500 MB")];

/// The error text of a job that was stopped by its progress callback.
pub const STOPPED: &str = "cancelled";

/// Heights (widths of portrait video) that a clip can shrink to.
const SIDES: [u32; 15] = [2160, 1800, 1440, 1260, 1080, 900, 810, 720, 630, 540, 480, 432, 360, 270, 180];
/// A clip keeps its high frame rate down to this size. Below it, 30 fps is the better trade.
const SMOOTH_SIDE: u32 = 360;

/// The x264 constant quality that counts as a clean picture. Lower is cleaner.
/// In game footage at one bitrate, full-screen VMAF is best near 32, with a larger picture that has
/// visible blocks. 28 is a step to the clean side of that. 24 costs far too much resolution.
const CLEAN: f32 = 28.0;
/// The parts of a clip that are measured: how many, and the seconds of each.
const PARTS: (u32, f64) = (5, 2.0);

/// The part of the limit to aim for. Two passes land within about 1% of their target.
const AIM: f64 = 0.985;

fn total_bits(len: f64, bytes: f64) -> f64 {
    bytes * 8.0 * AIM / len.max(0.5)
}

pub fn fits(len: f64, mb: u32) -> bool {
    total_bits(len, mb as f64 * 1e6) > 196_000.0
}

/// The most that the sound may use of all bits per second.
fn sound_bits(all: f64) -> u32 {
    if all >= 5e6 {
        return cut::MAX_SOUND;
    }
    let least = (all / 4.0).clamp(48_000.0, 96_000.0);
    (all / 9.0).clamp(least, 256_000.0) as u32
}

/// Divide a frame rate evenly, so that motion stays regular, to get as close to `want` as possible.
fn slower(fps: f64, want: f64) -> f64 {
    fps / (fps / want).round().max(1.0)
}

/// The sizes that a `w` x `h` picture can have, largest first.
fn sizes(w: u32, h: u32) -> Vec<(u32, u32)> {
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    // H.264 decoders stop at 4096 pixels.
    let k = (4096.0 / w.max(h) as f64).min(1.0);
    let (w, h) = (w as f64 * k, h as f64 * k);
    let side = w.min(h);
    let mut all = vec![(even(w), even(h))];
    all.extend(SIDES.iter().map(|&s| s as f64).filter(|&s| s < side * 0.97).map(|s| (even(w * s / side), even(h * s / side))));
    all
}

/// The largest shape that `need` says is clean at `video` bits per second. Resolution goes first,
/// then the frame rate.
fn choose(w: u32, h: u32, fps: f64, video: f64, need: &mut dyn FnMut(Shape) -> f64) -> Shape {
    let sizes = sizes(w, h);
    let smooth = slower(fps.max(1.0), 60.0);
    let calm = slower(smooth, 30.0);
    let at = |(w, h): (u32, u32), fps: f64| Shape { w, h, fps: fps.round().max(1.0) as u32 };
    let mut largest = |sizes: &[(u32, u32)], fps: f64| {
        let i = sizes.partition_point(|&s| need(at(s, fps)) > video);
        sizes.get(i).map(|&s| at(s, fps))
    };
    let high = sizes.iter().filter(|&&(w, h)| w.min(h) >= SMOOTH_SIDE).count().max(1);
    if calm < smooth {
        if let Some(s) = largest(&sizes[..high], smooth) {
            return s;
        }
    }
    largest(&sizes, calm).unwrap_or_else(|| at(sizes[sizes.len() - 1], calm))
}

/// A guess at the bits per second of a clean picture, for when they cannot be measured.
fn guess(s: Shape) -> f64 {
    0.06 * s.w as f64 * s.h as f64 * s.fps as f64
}

/// The bits per second that `[a, b)` needs to look clean in this shape, from a few parts of it.
fn measure(src: &Path, (a, b): (f64, f64), shape: Shape, step: &dyn Fn(f32) -> bool) -> Result<f64, EncodeError> {
    let (n, each) = PARTS;
    let len = b - a;
    let parts: Vec<(f64, f64)> = if len <= n as f64 * each {
        vec![(a, b)]
    } else {
        (0..n).map(|i| a + (i as f64 + 0.5) * len / n as f64 - each / 2.0).map(|t| (t, t + each)).collect()
    };
    let secs: f64 = parts.iter().map(|(a, b)| b - a).sum();
    let mut bytes = 0;
    for part in parts {
        bytes += media::encode_video(src, Path::new(""), part, shape, Rate::Probe { crf: CLEAN, preset: c"fast" }, false, step)?;
    }
    Ok(bytes as f64 * 8.0 / secs.max(0.01))
}

/// The x264 preset. `slower` is about 1 VMAF point better than `slow`, but `veryslow` takes twice
/// as long as `slower` for 0.1. Long or large videos step down, so that they do not take hours.
fn preset(s: Shape, len: f64) -> &'static CStr {
    let pixels = s.w as f64 * s.h as f64 * s.fps as f64 * len;
    match pixels {
        p if p < 30e9 => c"slower",
        p if p < 120e9 => c"slow",
        _ => c"medium",
    }
}

/// Re-encode ONLY the partial leading GOP `[a .. b]` at high quality for Lossless Smart-Cut (`cut.rs`).
pub fn again(src: &Path, out: &Path, a: f64, b: f64) -> Result<(), String> {
    let (w, h, fps, dur, _) = media::probe(src).ok_or("cannot probe source clip")?;
    let bytes = std::fs::metadata(src).map_err(|e| e.to_string())?.len() as f64;
    let target_bps = (bytes * 16.0 / dur.max(1.0)).max(w as f64 * h as f64 * fps * 0.2).clamp(4e6, 120e6) as u32;
    let shape = Shape { w, h, fps: fps.round().max(1.0) as u32 };
    media::encode_video(src, out, (a, b), shape, Rate::Fast(target_bps), true, &|_| true).map_err(text)?;
    Ok(())
}

fn text(e: EncodeError) -> String {
    match e {
        EncodeError::NoEncoder => "no H.264 encoder works on this system".into(),
        EncodeError::Stopped => STOPPED.into(),
        EncodeError::Failed => "video encoding failed".into(),
    }
}

/// A new folder for one job.
fn job_dir(kind: &str) -> Result<PathBuf, String> {
    static NR: AtomicU32 = AtomicU32::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join("Quantize").join(format!("{kind}-quantize-{}-{nr}.dir", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// The working files of a job, deleted when it ends in any way.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Transcode/cut a clip to fit under `mb` MB for Discord in a temporary directory, returning `(output_path, audio_lost)`.
pub fn small(src: &Path, a: f64, b: f64, how: &Sound, mb: u32, step: &dyn Fn(f32) -> bool) -> Result<(PathBuf, bool), String> {
    small_to(src, None, a, b, how, mb, step)
}

/// Transcode/cut a clip to fit under `mb` MB for Discord, saving to `dest_dir` (or temp dir if `None`).
/// `step` gets the progress and returns `false` to stop, which gives the error [`STOPPED`].
/// Lowers the CPU priority of the calling thread, so call it from a worker thread.
pub fn small_to(
    src: &Path,
    dest_dir: Option<&Path>,
    a: f64,
    b: f64,
    how: &Sound,
    mb: u32,
    step: &dyn Fn(f32) -> bool,
) -> Result<(PathBuf, bool), String> {
    let stem = src.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let out = if let Some(dir) = dest_dir {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let same_as_src = src
            .parent()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) == std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
            .unwrap_or(false);
        let mut cand = if same_as_src {
            dir.join(format!("{stem} (discord).mp4"))
        } else {
            dir.join(format!("{stem}.mp4"))
        };
        let mut i = 2u32;
        while cand.exists() {
            cand = if same_as_src {
                dir.join(format!("{stem} (discord {i}).mp4"))
            } else {
                dir.join(format!("{stem} {i}.mp4"))
            };
            i += 1;
        }
        cand
    } else {
        job_dir("copy")?.join(format!("{stem}.mp4"))
    };
    let res = shrink(src, &out, (a, b), how, mb as u64 * 1_000_000, step);
    if res.is_err() {
        let _ = std::fs::remove_file(&out);
        if dest_dir.is_none() {
            let _ = out.parent().map(std::fs::remove_dir);
        }
    }
    res.map(|()| (out, false))
}

fn shrink(src: &Path, out: &Path, (a, b): (f64, f64), how: &Sound, limit: u64, step: &dyn Fn(f32) -> bool) -> Result<(), String> {
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).map_err(|e| e.to_string());
    let go = |f: f32| if step(f) { Ok(()) } else { Err(STOPPED.to_string()) };

    let full = seconds(src).ok_or("cannot read duration")?;
    let (a, b) = (a.max(0.0), b.min(full));
    let len = b - a;
    let how = Sound { only_mix: true, ..*how };

    // Fast path: if already H.264 and fits under limit, smart-cut without re-encoding video!
    if size(src)? as f64 * len / full.max(0.01) < limit as f64 * 1.1 {
        go(0.05)?;
        if cut::cut(src, out, a, b, &how).is_ok() && size(out).is_ok_and(|n| n <= limit) && cut::is_h264(out) {
            step(1.0);
            return Ok(());
        }
    }

    // The encoder uses every core. Games and the recorder go first.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };

    let (w, h, fps, _, _) = media::probe(src).ok_or("probe failed")?;
    let scratch = Scratch(job_dir("work")?);
    let file = |name: &str| scratch.0.join(name);
    let (pic, snd, stats) = (file("picture.mp4"), file("sound.mp4"), file("stats"));

    // The sound stays as it was recorded if there is room for it.
    go(0.01)?;
    let all = total_bits(len, limit as f64);
    let most = sound_bits(all);
    let sound = |bitrate| cut::cut(src, &snd, a, b, &Sound { no_video: true, bitrate, ..how }).is_ok();
    let mut has_audio = sound(0);
    if has_audio && most < cut::MAX_SOUND && size(&snd)? as f64 * 8.0 / len.max(0.01) > most as f64 * 1.05 {
        has_audio = sound(most);
    }
    let sound_size = if has_audio { size(&snd)? } else { 0 };

    // More bits than the source has, with some extra for newer codecs, cannot make it look better.
    let enough = (size(src)? as f64 * 8.0 / full.max(0.01) * 2.5).clamp(2e6, 100e6);
    let room = |fps: u32| {
        let index = len * fps as f64 * 16.0 + 4096.0;
        ((limit as f64 * AIM - sound_size as f64 - index) * 8.0 / len.max(0.5)).clamp(60_000.0, enough)
    };

    let mut trouble = None;
    let mut known: Vec<(Shape, f64)> = Vec::new();
    let probed = std::cell::Cell::new(0.02f32);
    let budget = room(slower(fps, 60.0).round() as u32);
    let shape = choose(w, h, fps, budget, &mut |s| {
        if budget >= enough || trouble == Some(EncodeError::Stopped) {
            return 0.0;
        }
        if let Some(&(_, bits)) = known.iter().find(|(k, _)| *k == s) {
            return bits;
        }
        if trouble.is_none() {
            probed.set((probed.get() + 0.01).min(0.08));
            match measure(src, (a, b), s, &|_| step(probed.get())) {
                Ok(bits) => {
                    known.push((s, bits));
                    return bits;
                }
                Err(e) => trouble = Some(e),
            }
        }
        guess(s)
    });
    if trouble == Some(EncodeError::Stopped) {
        return Err(STOPPED.into());
    }

    let mut video = room(shape.fps);
    let preset = preset(shape, len);
    let encode = |rate: Rate, from: f32, to: f32| {
        media::encode_video(src, &pic, (a, b), shape, rate, false, &|f| step(from + (to - from) * f))
    };
    const START: f32 = 0.08;
    const HALF: f32 = 0.25;
    let two_pass = match encode(Rate::Pass1 { bitrate: video as u32, preset, stats: &stats }, START, HALF) {
        Ok(_) => true,
        Err(EncodeError::NoEncoder) => false,
        Err(e) => return Err(text(e)),
    };
    for attempt in 0..4 {
        let (from, to) = match (attempt, two_pass) {
            (0, true) => (HALF, 0.98),
            (0, false) => (START, 0.98),
            _ => (0.90, 0.98),
        };
        let bitrate = video as u32;
        if two_pass {
            encode(Rate::Pass2 { bitrate, preset, stats: &stats }, from, to).map_err(text)?;
        } else {
            match encode(Rate::Gpu(bitrate), from, to) {
                Err(EncodeError::NoEncoder) => encode(Rate::Fast(bitrate), from, to).map_err(text)?,
                r => r.map_err(text)?,
            };
        }
        cut::join(&pic, has_audio.then_some(snd.as_path()), out).map_err(|e| e.to_string())?;
        let n = size(out)?;
        if n <= limit {
            step(1.0);
            return Ok(());
        }
        // Only the picture can shrink further.
        let fixed = n.saturating_sub(size(&pic)?) as f64;
        let over = (limit as f64 * AIM - fixed) / (n as f64 - fixed).max(1.0);
        video = (video * over.clamp(0.1, 0.98)).max(30_000.0);
    }
    Err("could not fit within Discord upload limit".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_goes_before_frame_rate() {
        let p = |bits: f64| choose(1920, 1080, 60.0, bits, &mut guess);
        assert_eq!(p(12e6), Shape { w: 1920, h: 1080, fps: 60 });
        assert_eq!(p(4e6), Shape { w: 1280, h: 720, fps: 60 });
        let mut last = p(12e6);
        for kbit in (100..12_000).rev().step_by(50) {
            let s = p(kbit as f64 * 1e3);
            if s.fps == last.fps {
                assert!(s.h <= last.h, "{s:?} after {last:?}");
            } else {
                assert_eq!((last.h, last.fps, s.fps), (SMOOTH_SIDE, 60, 30));
            }
            assert!(guess(s) <= kbit as f64 * 1e3 || (s.h, s.fps) == (180, 30), "{s:?} is not clean at {kbit} kbit/s");
            last = s;
        }
    }

    #[test]
    fn shapes() {
        let p = |w, h, fps, bits| choose(w, h, fps, bits, &mut guess);
        // Wider than H.264 decoders take.
        assert_eq!(p(7680, 2160, 60.0, 1e9), Shape { w: 4096, h: 1152, fps: 60 });
        assert_eq!(p(853, 480, 30.0, 1e9), Shape { w: 854, h: 480, fps: 30 });
        // Portrait video shrinks by its width.
        assert_eq!(p(1080, 1920, 60.0, 4e6), Shape { w: 720, h: 1280, fps: 60 });
        // Never larger than the source, never more frames.
        assert_eq!(p(320, 180, 24.0, 1e9), Shape { w: 320, h: 180, fps: 24 });
        // Fast screens divide evenly.
        assert_eq!(p(1920, 1080, 144.0, 1e9).fps, 72);
        assert_eq!(p(1920, 1080, 240.0, 1e9).fps, 60);
        assert_eq!(p(1920, 1080, 59.94, 1e9).fps, 60);
    }

    #[test]
    fn sound_gets_its_share() {
        assert_eq!(sound_bits(20e6), cut::MAX_SOUND);
        assert_eq!(sound_bits(1.8e6), 200_000);
        assert_eq!(sound_bits(6e5), 96_000);
        assert_eq!(sound_bits(2e5), 50_000);
        assert!(fits(600.0, 20) && fits(300.0, 10) && !fits(900.0, 10));
    }

    #[test]
    fn shrinks_and_stops() {
        let dir = std::env::temp_dir().join(format!("quantize-share-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _clean = Scratch(dir.clone());
        let src = dir.join("noisy.mp4");
        let made = std::process::Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=854x480:rate=60:duration=2,noise=alls=20:allf=t"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "12", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(made.success());
        let limit = 600_000;
        assert!(std::fs::metadata(&src).unwrap().len() > 3 * limit);

        let out = dir.join("small.mp4");
        shrink(&src, &out, (0.0, 1e9), &Sound::SAME, limit, &|_| true).unwrap();
        let n = std::fs::metadata(&out).unwrap().len();
        // Two passes land within a few percent, but not in a clip this short.
        assert!(n <= limit && n > limit * 6 / 10, "{n} bytes");
        let (w, h, fps, _, sounds) = media::probe(&out).unwrap();
        assert!(h < 480 && w > h && (fps - 60.0).abs() < 0.1 && sounds == 1, "{w}x{h} at {fps}, {sounds} sounds");
        let shown = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-show_entries", "stream=start_time,nb_frames", "-of", "csv=p=0"])
            .arg(&out)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&shown.stdout).trim(), "0.000000,120", "every frame, and no delay against the sound");

        // Stop during the first and the second pass.
        for at in [0.15, 0.6] {
            let dest = dir.join("stopped");
            let err = small_to(&src, Some(&dest), 0.0, 1e9, &Sound::SAME, 1, &|f| f < at).unwrap_err();
            assert_eq!(err, STOPPED);
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "a stopped job leaves no file");
        }
    }
}
