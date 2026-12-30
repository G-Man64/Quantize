//! Media library scanning, thumbnails, waveforms, clipboard URI copy,
//! native file dialogs, and FreeDesktop Trash + Undo.
//! Live video/audio playback is powered by `crate::player` (`libmpv`).

#![allow(dead_code)]

use crate::gfx::Img;
#[allow(unused_imports)]
pub use crate::player::{LoopMode, Player, PlayerStats};
use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

#[repr(C)]
pub struct OcThumbScrubOpaque {
    _private: [u8; 0],
}

#[repr(C)]
pub struct OcGlOpaque {
    _private: [u8; 0],
}

#[repr(C)]
struct OcAudioTrackInfo {
    audio_idx: c_int,
    channels: c_int,
    sample_rate: c_int,
    is_default: c_int,
    name: [c_char; 128],
    codec: [c_char; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioTrackInfo {
    pub audio_idx: i32,
    pub name: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub is_default: bool,
    pub codec: String,
}

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "avi", "flv", "ts", "m2ts", "m4v", "wmv", "mpg", "mpeg", "ogv",
];

pub fn is_video_ext(path: &Path) -> bool {
    let ext = path.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
    VIDEO_EXTS.contains(&ext.as_str())
}

type OcProgressCb = extern "C" fn(frac: f32, userdata: *mut c_void) -> c_int;

#[repr(C)]
struct OcRate {
    mode: c_int,
    crf: f32,
    preset: *const c_char,
    stats: *const c_char,
    bytes: u64,
}

/// How [`encode_video`] spends its bits.
#[derive(Clone, Copy)]
pub enum Rate<'a> {
    /// One quick pass at a bitrate: NVENC, else libx264.
    Fast(u32),
    /// libx264: measure the clip into a stats file for the second pass. Writes no video.
    Pass1 { bitrate: u32, preset: &'a CStr, stats: &'a Path },
    /// libx264: spend the bitrate where the first pass found that it is needed.
    Pass2 { bitrate: u32, preset: &'a CStr, stats: &'a Path },
    /// libx264: find out how many bytes a constant quality needs. Writes no video.
    Probe { crf: f32, preset: &'a CStr },
    /// One pass of NVENC at its best quality.
    Gpu(u32),
}

/// The picture that [`encode_video`] makes.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Shape {
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum EncodeError {
    /// This FFmpeg does not have the encoder, or the GPU does not take the video.
    NoEncoder,
    /// The progress callback asked to stop.
    Stopped,
    Failed,
}

extern "C" {
    fn oc_media_probe(path: *const c_char, w: *mut u32, h: *mut u32, fps: *mut f64, dur: *mut f64, atracks: *mut u32) -> c_int;
    fn oc_media_probe_tracks(path: *const c_char, out: *mut OcAudioTrackInfo, max_tracks: c_int) -> c_int;
    fn oc_media_thumb(path: *const c_char, target_w: u32, seek_sec: f64, out_rgba: *mut *mut u8, out_w: *mut u32, out_h: *mut u32, out_dur: *mut f64) -> c_int;
    fn oc_media_strip(path: *const c_char, target_w: u32, n: u32, out_rgbas: *mut *mut u8, out_w: *mut u32, out_h: *mut u32) -> c_int;
    fn oc_media_free(p: *mut c_void);
    fn oc_media_decode_audio(path: *const c_char, audio_idx: c_int, start_s: f64, end_s: f64, out_pcm: *mut *mut f32, out_frames: *mut usize) -> c_int;
    fn oc_media_waveform(path: *const c_char, audio_idx: c_int, out_bins: *mut f32, n_bins: u32) -> c_int;
    fn oc_media_transcode_video(
        src_path: *const c_char,
        out_path: *const c_char,
        a: f64,
        b: f64,
        dst_w: u32,
        dst_h: u32,
        dst_fps: u32,
        bitrate: u32,
        each_frame: c_int,
        rate: *mut OcRate,
        cb: OcProgressCb,
        userdata: *mut c_void,
    ) -> c_int;

    pub fn oc_gl_create_wayland(wl_display: *mut c_void, wl_surface: *mut c_void, w: c_int, h: c_int) -> *mut OcGlOpaque;
    pub fn oc_gl_create_x11(x_display: *mut c_void, x_window: libc::c_ulong, w: c_int, h: c_int) -> *mut OcGlOpaque;
    pub fn oc_gl_is_gles(g: *mut OcGlOpaque) -> c_int;
    pub fn oc_gl_resize(g: *mut OcGlOpaque, w: c_int, h: c_int);
    pub fn oc_gl_upload_ui(g: *mut OcGlOpaque, rgba: *const u8, w: u32, h: u32);
    pub fn oc_gl_upload_ui_region(g: *mut OcGlOpaque, rgba: *const u8, full_w: u32, full_h: u32, y_start: u32, y_h: u32);
    pub fn oc_gl_clear_video(g: *mut OcGlOpaque);
    pub fn oc_gl_present(g: *mut OcGlOpaque, has_video: c_int, vx: f32, vy: f32, vw: f32, vh: f32, vrad: f32);
    pub fn oc_gl_destroy(g: *mut OcGlOpaque);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipKind {
    Raw,
    Cut,
}

#[derive(Clone)]
pub struct Clip {
    pub path: PathBuf,
    pub time: SystemTime,
    pub bytes: u64,
    pub len: Option<f64>,
    pub game: Option<String>,
    pub kind: ClipKind,
}

impl Clip {
    pub fn name(&self) -> String {
        self.path.file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned())
    }
}

fn is_cut_filename(path: &Path) -> bool {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    stem.contains(" (cut)") || stem.contains(" (cut ")
}

fn canon_or_self(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// All clips in the folder and its direct subfolders. The newest is first.
pub fn scan(folder: &Path) -> Vec<Clip> {
    scan_excluding(folder, None, None)
}

/// Scan clips in `folder` (and direct subfolders), skipping `skip_dir` if provided.
pub fn scan_excluding(folder: &Path, skip_dir: Option<&Path>, forced_kind: Option<ClipKind>) -> Vec<Clip> {
    let skip_canon = skip_dir.map(canon_or_self);
    fn add(dir: &Path, deep: bool, skip: Option<&Path>, forced_kind: Option<ClipKind>, out: &mut Vec<Clip>) {
        if let Some(sk) = skip {
            if canon_or_self(dir) == sk {
                return;
            }
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else { continue };
            let path = e.path();
            if m.is_dir() {
                if deep {
                    add(&path, false, skip, forced_kind, out);
                }
                continue;
            }
            if is_video_ext(&path) {
                let time = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                let kind = forced_kind.unwrap_or_else(|| if is_cut_filename(&path) { ClipKind::Cut } else { ClipKind::Raw });
                out.push(Clip { path, time, bytes: m.len(), len: None, game: None, kind });
            }
        }
    }
    let mut out = vec![];
    add(folder, true, skip_canon.as_deref(), forced_kind, &mut out);
    out.sort_by(|a, b| b.time.cmp(&a.time));
    out
}

/// Scan both raw and cut folders (skipping the compressed output folder when nested inside raw/cut),
/// deduplicating by canonical path and tagging each clip as Raw or Cut.
pub fn scan_library(raw_folder: &Path, cut_folder: &Path, compressed_folder: &Path) -> Vec<Clip> {
    let raw_c = canon_or_self(raw_folder);
    let cut_c = canon_or_self(cut_folder);
    let comp_c = canon_or_self(compressed_folder);
    let skip_for_raw = (comp_c != raw_c).then_some(compressed_folder);
    let skip_for_cut = (comp_c != cut_c).then_some(compressed_folder);

    if raw_c == cut_c {
        return scan_excluding(raw_folder, skip_for_raw, None);
    }

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for c in scan_excluding(raw_folder, skip_for_raw, Some(ClipKind::Raw)) {
        if seen.insert(canon_or_self(&c.path)) {
            out.push(c);
        }
    }
    for c in scan_excluding(cut_folder, skip_for_cut, Some(ClipKind::Cut)) {
        if seen.insert(canon_or_self(&c.path)) {
            out.push(c);
        }
    }
    out.sort_by(|a, b| b.time.cmp(&a.time));
    out
}

/// Fast metadata-only scan of an external/custom Archive folder (root + direct game subfolders).
/// Never opens media files so large archives on USB drives load in milliseconds; thumbnails and
/// durations stream in lazily as cards scroll into view.
pub fn scan_archive(archive_folder: &Path) -> Vec<Clip> {
    if archive_folder.as_os_str().is_empty() || !archive_folder.is_dir() {
        return Vec::new();
    }
    let mut clips = scan_excluding(archive_folder, None, Some(ClipKind::Cut));
    for c in &mut clips {
        let game = c
            .path
            .parent()
            .filter(|&p| p != archive_folder)
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| crate::games::of_clip(&c.path, archive_folder));
        c.game = Some(game);
    }
    clips
}

fn norm_folder_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Resolve the destination game subfolder inside `archive_root` for a clip's game label:
/// - Reuses an existing subfolder on exact case-insensitive match (e.g. `cs2` -> `CS2`)
/// - Or normalized alphanumeric match (e.g. `R.E.P.O.` -> `R.E.P.O`, `Hollow Knight: Silksong` -> `Hollow Knight Silksong`)
/// - For `Desktop`/unclassified clips, reuses existing `Desktop`, `-Misc`, or `Misc` if present before creating `Desktop`.
pub fn resolve_archive_game_dir(archive_root: &Path, game: &str) -> PathBuf {
    let clean = crate::settings::file_name(game.trim());
    let target = if clean.is_empty() { crate::games::DESKTOP.to_string() } else { clean };
    let target_low = target.to_lowercase();
    let target_norm = norm_folder_key(&target);

    let mut existing: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(archive_root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    existing.push((name.to_string(), p));
                }
            }
        }
    }
    // 1. Exact case-insensitive match
    if let Some((_, p)) = existing.iter().find(|(n, _)| n.to_lowercase() == target_low) {
        return p.clone();
    }
    // 2. Normalized alphanumeric match (handles punctuation like `R.E.P.O.` vs `R.E.P.O`)
    if !target_norm.is_empty() {
        if let Some((_, p)) = existing.iter().find(|(n, _)| norm_folder_key(n) == target_norm) {
            return p.clone();
        }
    }
    // 3. Fallback for unclassified Desktop clips: prefer existing `-Misc` / `Misc` if present
    if target.eq_ignore_ascii_case(crate::games::DESKTOP) {
        if let Some((_, p)) = existing
            .iter()
            .find(|(n, _)| matches!(n.trim().to_lowercase().as_str(), "-misc" | "misc" | "other"))
        {
            return p.clone();
        }
    }
    archive_root.join(target)
}

/// Safely move a file, supporting cross-filesystem moves (e.g. local disk -> USB mount) via
/// temp copy + sync + size verification + atomic rename before removing the source.
pub fn move_file_safe(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let src_len = std::fs::metadata(src)?.len();
    let stem = dst.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let tmp = dst.with_file_name(format!(".{stem}.quantize-move-{}.part", std::process::id()));
    let copy_res = (|| -> std::io::Result<()> {
        let mut r = std::fs::File::open(src)?;
        let mut w = std::fs::File::create(&tmp)?;
        let copied = std::io::copy(&mut r, &mut w)?;
        w.sync_all()?;
        if copied != src_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                format!("incomplete copy ({copied} != {src_len} bytes)"),
            ));
        }
        Ok(())
    })();
    if let Err(e) = copy_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::remove_file(src)?;
    Ok(())
}

/// Move a finished Cut clip into the matching game folder under `archive_root`.
pub fn archive_cut_clip(src: &Path, archive_root: &Path, game: &str) -> Result<PathBuf, String> {
    if !src.is_file() {
        return Err("source clip no longer exists".into());
    }
    if archive_root.as_os_str().is_empty() || !archive_root.is_dir() {
        return Err(format!("archive folder unavailable ({})", archive_root.display()));
    }
    let dest_dir = resolve_archive_game_dir(archive_root, game);
    std::fs::create_dir_all(&dest_dir).map_err(|e| format!("cannot create {}: {e}", dest_dir.display()))?;

    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = src.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let mut dst = dest_dir.join(format!("{stem}.{ext}"));
    let mut i = 2u32;
    while dst.exists() {
        dst = dest_dir.join(format!("{stem} {i}.{ext}"));
        i += 1;
    }
    move_file_safe(src, &dst).map_err(|e| format!("failed moving to archive: {e}"))?;
    Ok(dst)
}

/// Fast metadata-only fingerprint of all video files in the raw & cut library folders.
/// Never opens video files; used by the background watcher to detect new/changed/removed clips cheaply.
pub fn library_fingerprint(raw_folder: &Path, cut_folder: &Path, compressed_folder: &Path) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let clips = scan_library(raw_folder, cut_folder, compressed_folder);
    let mut items: Vec<(&Path, u64, u64, u32)> = clips
        .iter()
        .map(|c| {
            let d = c.time.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
            (c.path.as_path(), c.bytes, d.as_secs(), d.subsec_nanos())
        })
        .collect();
    items.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let mut h = DefaultHasher::new();
    items.len().hash(&mut h);
    for (p, b, s, ns) in items {
        p.hash(&mut h);
        b.hash(&mut h);
        s.hash(&mut h);
        ns.hash(&mut h);
    }
    h.finish()
}

/// Add Linux `inotify` watches on `raw`, `cut`, and their direct subdirectories (skipping `compressed`).
pub fn open_library_inotify(raw_folder: &Path, cut_folder: &Path, compressed_folder: &Path) -> i32 {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return -1;
    }
    let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE | libc::IN_CREATE;
    let comp_c = canon_or_self(compressed_folder);
    let mut watched = std::collections::HashSet::new();
    let mut add_dir = |dir: &Path| {
        let c = canon_or_self(dir);
        if !watched.insert(c) {
            return;
        }
        if let Ok(cs) = CString::new(dir.as_os_str().as_bytes()) {
            unsafe {
                libc::inotify_add_watch(fd, cs.as_ptr(), mask);
            }
        }
    };
    for root in [raw_folder, cut_folder] {
        if root.is_dir() {
            add_dir(root);
            if let Ok(rd) = std::fs::read_dir(root) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && canon_or_self(&p) != comp_c {
                        add_dir(&p);
                    }
                }
            }
        }
    }
    fd
}

/// Drain pending inotify events. Returns true if at least one filesystem event arrived.
pub fn drain_inotify(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let mut got = false;
    let mut buf = [0u8; 4096];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
        if n > 0 {
            got = true;
        } else {
            break;
        }
    }
    got
}

pub fn free_space(folder: &Path) -> Option<u64> {
    let mut probe = folder;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let c = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0 {
        Some(st.f_bavail as u64 * st.f_frsize as u64)
    } else {
        None
    }
}

pub fn probe(path: &Path) -> Option<(u32, u32, f64, f64, u32)> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let (mut w, mut h, mut fps, mut dur, mut at) = (0u32, 0u32, 60.0f64, 0.0f64, 0u32);
    if unsafe { oc_media_probe(c.as_ptr(), &mut w, &mut h, &mut fps, &mut dur, &mut at) } == 0 {
        Some((w, h, fps, dur, at))
    } else {
        None
    }
}

/// Probe all audio tracks in any FFmpeg-supported video container.
pub fn probe_audio_tracks(path: &Path) -> Vec<AudioTrackInfo> {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return vec![] };
    let mut raw: [OcAudioTrackInfo; 8] = unsafe { std::mem::zeroed() };
    let n = unsafe { oc_media_probe_tracks(c.as_ptr(), raw.as_mut_ptr(), raw.len() as c_int) };
    let mut out = Vec::with_capacity(n.max(0) as usize);
    for info in raw.iter().take(n.max(0) as usize) {
        let name = unsafe { std::ffi::CStr::from_ptr(info.name.as_ptr()).to_string_lossy().into_owned() };
        let codec = unsafe { std::ffi::CStr::from_ptr(info.codec.as_ptr()).to_string_lossy().into_owned() };
        out.push(AudioTrackInfo {
            audio_idx: info.audio_idx,
            name,
            channels: info.channels.max(1) as u32,
            sample_rate: info.sample_rate.max(8000) as u32,
            is_default: info.is_default != 0,
            codec,
        });
    }
    out
}

pub fn seconds(path: &Path) -> Option<f64> {
    if let Ok(mut f) = std::fs::File::open(path) {
        if let Ok((_, tracks)) = crate::cut::index(&mut f) {
            if let Some(v) = tracks.iter().find(|t| t.video) {
                if let Some(last) = v.samples.last() {
                    return Some((last.dts as f64 + last.len as f64) / v.scale as f64);
                }
            }
        }
    }
    probe(path).map(|p| p.3).filter(|&d| d > 0.0)
}

pub fn thumb_at(path: &Path, target_w: u32, seek_sec: f64) -> (Option<Img>, Option<f64>) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return (None, None) };
    let (mut ptr, mut w, mut h, mut dur) = (std::ptr::null_mut(), 0u32, 0u32, 0.0f64);
    let rc = unsafe { oc_media_thumb(c.as_ptr(), target_w, seek_sec, &mut ptr, &mut w, &mut h, &mut dur) };
    let d_opt = (dur > 0.0).then_some(dur);
    if rc == 0 && !ptr.is_null() && w > 0 && h > 0 {
        let len = (w * h * 4) as usize;
        let px = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
        unsafe { oc_media_free(ptr as *mut c_void) };
        (Some(Img::new(w, h, px)), d_opt)
    } else {
        (None, d_opt)
    }
}

pub fn thumb(path: &Path, target_w: u32) -> (Option<Img>, Option<f64>) {
    thumb_at(path, target_w, 0.5)
}

/// Extract `count` thumbnails across the clip in a single file open (fast Editor timeline strip).
pub fn strip(path: &Path, target_w: u32, count: usize) -> Vec<Option<Img>> {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return vec![None; count] };
    let mut ptrs = vec![std::ptr::null_mut::<u8>(); count];
    let (mut w, mut h) = (0u32, 0u32);
    let rc = unsafe { oc_media_strip(c.as_ptr(), target_w, count as u32, ptrs.as_mut_ptr(), &mut w, &mut h) };
    if rc != 0 || w == 0 || h == 0 {
        return vec![None; count];
    }
    let len = (w * h * 4) as usize;
    ptrs.into_iter()
        .map(|ptr| {
            if ptr.is_null() {
                None
            } else {
                let px = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
                unsafe { oc_media_free(ptr as *mut c_void) };
                Some(Img::new(w, h, px))
            }
        })
        .collect()
}

pub fn waveform(path: &Path, bins: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; bins];
    let is_quantize = crate::cut::is_ours(path);
    let idx = if is_quantize { -1 } else { 0 };
    if let Ok(c) = CString::new(path.as_os_str().as_bytes()) {
        unsafe { oc_media_waveform(c.as_ptr(), idx, out.as_mut_ptr(), bins as u32) };
    }
    out
}

/// Decode 48kHz stereo float PCM for audio stream `audio_idx` (`-1` = default/last mix) over `[start_s, end_s]`.
pub fn decode_audio_range(path: &Path, audio_idx: i32, start_s: f64, end_s: f64) -> Option<Vec<f32>> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let (mut ptr, mut frames) = (std::ptr::null_mut(), 0usize);
    let rc = unsafe { oc_media_decode_audio(c.as_ptr(), audio_idx as c_int, start_s, end_s, &mut ptr, &mut frames) };
    if rc == 0 && !ptr.is_null() {
        let v = unsafe { std::slice::from_raw_parts(ptr, frames * 2).to_vec() };
        unsafe { oc_media_free(ptr as *mut c_void) };
        Some(v)
    } else {
        None
    }
}

/// The parts of a clip as independent tracks (used offline by `cut.rs` Smart-Cut export).
pub fn decode_stems(path: &Path, idx: &[Option<i32>; crate::audio::MAX_PARTS], start_s: f64, end_s: f64, stop: &AtomicBool) -> ([crate::stems::Pcm; crate::audio::MAX_PARTS], crate::stems::Stems) {
    let list = crate::stems::in_parallel(idx.len(), |k| {
        idx[k].filter(|_| !stop.load(Ordering::Relaxed)).and_then(|i| decode_audio_range(path, i, start_s, end_s))
    });
    let mut parts: [crate::stems::Pcm; crate::audio::MAX_PARTS] = list.try_into().unwrap_or_default();
    let stems = crate::stems::split(&mut parts, stop);
    (parts, stems)
}

extern "C" fn prog_trampoline(frac: f32, userdata: *mut c_void) -> c_int {
    if userdata.is_null() { return 1; }
    unsafe {
        let cb = &*(userdata as *const &dyn Fn(f32) -> bool);
        cb(frac.clamp(0.0, 1.0)) as c_int
    }
}

/// Encode the picture of `[a, b)` to an H.264 MP4 and return the size of its frames in bytes.
/// `each_frame` keeps every source frame as it is, whatever its time. `step` gets the progress
/// and returns `false` to stop.
pub fn encode_video(
    src: &Path,
    out: &Path,
    (a, b): (f64, f64),
    shape: Shape,
    rate: Rate,
    each_frame: bool,
    step: &dyn Fn(f32) -> bool,
) -> Result<u64, EncodeError> {
    let path = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|_| EncodeError::Failed);
    let (cs, co) = (path(src)?, path(out)?);
    let (mode, bitrate, crf, preset, stats) = match rate {
        Rate::Fast(br) => (0, br, 0.0, None, None),
        Rate::Pass1 { bitrate, preset, stats } => (1, bitrate, 0.0, Some(preset), Some(stats)),
        Rate::Pass2 { bitrate, preset, stats } => (2, bitrate, 0.0, Some(preset), Some(stats)),
        Rate::Probe { crf, preset } => (3, 0, crf, Some(preset), None),
        Rate::Gpu(br) => (4, br, 0.0, None, None),
    };
    let stats = stats.map(path).transpose()?;
    let mut how = OcRate {
        mode,
        crf,
        preset: preset.map_or(std::ptr::null(), |p| p.as_ptr()),
        stats: stats.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
        bytes: 0,
    };
    let ud = &step as *const &dyn Fn(f32) -> bool as *mut c_void;
    let rc = unsafe {
        oc_media_transcode_video(
            cs.as_ptr(), co.as_ptr(), a, b, shape.w, shape.h, shape.fps, bitrate,
            each_frame as c_int, &mut how, prog_trampoline, ud,
        )
    };
    match rc {
        0 => Ok(how.bytes),
        -2 => Err(EncodeError::NoEncoder),
        -3 => Err(EncodeError::Stopped),
        _ => Err(EncodeError::Failed),
    }
}

/// Copy file URI(s) to Wayland (`wl-copy`) or X11 (`xclip`) clipboard as `text/uri-list`
/// so pasting into Discord, Dolphin, or browsers attaches the video directly!
pub fn copy_files_to_clipboard(paths: &[PathBuf]) -> bool {
    let mut uri_list = String::new();
    for p in paths {
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        uri_list.push_str("file://");
        uri_list.push_str(&pct_encode(&abs.to_string_lossy()));
        uri_list.push_str("\r\n");
    }
    let try_tool = |cmd: &str, args: &[&str]| -> bool {
        let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(uri_list.as_bytes());
        }
        child.wait().map_or(false, |s| s.success())
    };
    if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
        if try_tool("wl-copy", &["--type", "text/uri-list"]) {
            return true;
        }
    }
    try_tool("xclip", &["-selection", "clipboard", "-t", "text/uri-list"])
}

/// Copy plain UTF-8 text to Wayland (`wl-copy`) or X11 (`xclip`) clipboard.
pub fn copy_text_to_clipboard(text: &str) -> bool {
    let try_tool = |cmd: &str, args: &[&str]| -> bool {
        let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
            return false;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        child.wait().map_or(false, |s| s.success())
    };
    if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
        if try_tool("wl-copy", &[]) {
            return true;
        }
    }
    try_tool("xclip", &["-selection", "clipboard"])
}

/// Read plain UTF-8 text from Wayland (`wl-paste`) or X11 (`xclip`) clipboard.
pub fn paste_text_from_clipboard() -> Option<String> {
    let try_tool = |cmd: &str, args: &[&str]| -> Option<String> {
        let out = Command::new(cmd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout).ok()
    };
    if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
        if let Some(s) = try_tool("wl-paste", &["--no-newline"]) {
            return Some(s);
        }
    }
    try_tool("xclip", &["-selection", "clipboard", "-o"])
}

/// Outcome of waiting for one clipboard paste (for 1-by-1 Discord sequential sending).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteWait {
    Pasted,
    ImmediateManager,
    Cancelled,
}

/// Put a single file URI on the clipboard and wait until it is pasted once (or cancelled).
pub fn copy_file_wait_paste(path: &Path, cancel: &AtomicBool) -> PasteWait {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uri = format!("file://{}\r\n", pct_encode(&abs.to_string_lossy()));

    let use_wl = std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty());
    let spawn_tool = |cmd: &str, args: &[&str]| -> Option<std::process::Child> {
        let mut child = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(uri.as_bytes());
        }
        Some(child)
    };

    let mut child = if use_wl {
        spawn_tool("wl-copy", &["--foreground", "--paste-once", "--type", "text/uri-list"])
            .or_else(|| spawn_tool("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-quiet", "-l", "1"]))
    } else {
        spawn_tool("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-quiet", "-l", "1"])
    };

    let Some(mut child) = child.take() else {
        return PasteWait::Cancelled;
    };
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return PasteWait::Cancelled;
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    return PasteWait::Cancelled;
                }
                if started.elapsed() < std::time::Duration::from_millis(250) {
                    let _ = copy_files_to_clipboard(&[path.to_path_buf()]);
                    return PasteWait::ImmediateManager;
                }
                return PasteWait::Pasted;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => return PasteWait::Cancelled,
        }
    }
}

/// Native KDE/Linux folder picker (`kdialog` -> `zenity`).
pub fn pick_folder(initial: &Path) -> Option<PathBuf> {
    pick_folder_titled(initial, "Quantize — Choose save folder")
}

pub fn pick_folder_titled(initial: &Path, title: &str) -> Option<PathBuf> {
    let init = initial.to_string_lossy().into_owned();
    let ztitle = format!("--title={title}");
    let out = Command::new("kdialog")
        .args(["--getexistingdirectory", &init, "--title", title])
        .output()
        .or_else(|_| {
            Command::new("zenity")
                .args(["--file-selection", "--directory", &ztitle])
                .output()
        })
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// Reveal clip in Dolphin (KDE) or default file manager.
pub fn reveal_in_file_manager(path: &Path) {
    if Command::new("dolphin").args(["--select"]).arg(path).spawn().is_ok() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = Command::new("xdg-open").arg(parent).spawn();
    }
}

/// Move files to FreeDesktop Trash (`$XDG_DATA_HOME/Trash/{files,info}`).
pub fn recycle(paths: &[PathBuf], _quiet: bool) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let trash_files = data_home.join("Trash/files");
    let trash_info = data_home.join("Trash/info");
    let _ = std::fs::create_dir_all(&trash_files);
    let _ = std::fs::create_dir_all(&trash_info);

    let now = crate::settings::LocalTime::now();
    let del_date = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", now.year, now.month, now.day, now.hour, now.minute, now.second);

    let mut moved = Vec::new();
    let mut entries = Vec::new();
    for p in paths {
        let Some(fname) = p.file_name().and_then(|n| n.to_str()) else { continue };
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let ext = p.extension().and_then(|e| e.to_str());
        let mut name = fname.to_string();
        let mut i = 2u32;
        while trash_files.join(&name).exists() || trash_info.join(format!("{name}.trashinfo")).exists() {
            name = match ext {
                Some(e) => format!("{stem}_{i}.{e}"),
                None => format!("{stem}_{i}"),
            };
            i += 1;
        }
        let dst = trash_files.join(&name);
        let info = trash_info.join(format!("{name}.trashinfo"));
        let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        let encoded = pct_encode(&abs.to_string_lossy());
        let meta = format!("[Trash Info]\nPath={encoded}\nDeletionDate={del_date}\n");
        if std::fs::write(&info, meta).is_ok() {
            let mv = std::fs::rename(p, &dst).or_else(|_| std::fs::copy(p, &dst).and_then(|_| std::fs::remove_file(p)));
            if mv.is_ok() {
                moved.push(p.clone());
                entries.push(dst);
            } else {
                let _ = std::fs::remove_file(&info);
            }
        }
    }
    (moved, entries)
}

pub fn restore(pairs: &[(PathBuf, PathBuf)]) -> Vec<PathBuf> {
    let mut ok = Vec::new();
    for (orig, trashed) in pairs {
        if let Some(parent) = orig.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(trashed, orig).or_else(|_| std::fs::copy(trashed, orig).and_then(|_| std::fs::remove_file(trashed))).is_ok() {
            if let Some(name) = trashed.file_name().and_then(|n| n.to_str()) {
                if let Some(info_dir) = trashed.parent().and_then(|p| p.parent()).map(|p| p.join("info")) {
                    let _ = std::fs::remove_file(info_dir.join(format!("{name}.trashinfo")));
                }
            }
            ok.push(orig.clone());
        }
    }
    ok
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freedesktop_trash_and_undo_roundtrip() {
        let dir = std::env::temp_dir().join(format!("quantize-trash-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip test #1.mp4");
        std::fs::write(&clip, b"hello quantize trash").unwrap();

        let (moved, trashed) = recycle(&[clip.clone()], false);
        assert_eq!(moved.len(), 1);
        assert_eq!(trashed.len(), 1);
        assert!(!clip.exists());
        assert!(trashed[0].exists());

        let restored = restore(&[(moved[0].clone(), trashed[0].clone())]);
        assert_eq!(restored, vec![clip.clone()]);
        assert!(clip.exists());
        assert_eq!(std::fs::read(&clip).unwrap(), b"hello quantize trash");
        assert!(!trashed[0].exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn native_3440x1440_nvdec_playback_speed() {
        let dir = std::env::temp_dir().join(format!("quantize-3440-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("ultrawide_3440x1440_60fps.mp4");
        let st = Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=3440x1440:rate=60:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
                "-c:v", "h264_nvenc", "-preset", "p4", "-pix_fmt", "nv12",
                "-c:a", "aac", "-b:a", "160k",
            ])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg failed to create 3440x1440 test clip");

        let t_open = Instant::now();
        let mut pl = Player::open(&clip, 0.0).expect("Player::open failed");
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        assert_eq!((pl.w, pl.h), (3440, 1440));
        let stats = pl.stats();
        println!("Opened 3440x1440@60fps in {open_ms:.1} ms via {} (is_hw={})", stats.hw_name, stats.is_hw);
        assert!(stats.is_hw, "expected hardware decoder active, got {}", stats.hw_name);

        // Let libmpv play for 1.0s and confirm real-time progress with zero dropped frames
        let t0 = Instant::now();
        while t0.elapsed() < std::time::Duration::from_millis(1000) {
            pl.tick();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let end_stats = pl.stats();
        println!("After 1.0s: pos={:.3}s, dropped={}", pl.pos, end_stats.dropped_frames);
        assert!(pl.pos >= 0.75, "expected full-speed playback, pos={:.3}s", pl.pos);
        assert_eq!(end_stats.dropped_frames, 0, "expected 0 dropped frames");

        drop(pl);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
