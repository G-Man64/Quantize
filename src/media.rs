//! Media library scanning, thumbnails, waveforms, PipeWire/FFmpeg clip playback,
//! clipboard URI copy, native file dialogs, and FreeDesktop Trash + Undo.

#![allow(dead_code)]

use crate::gfx::Img;
use std::ffi::CString;
use std::io::Write;
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

#[repr(C)]
struct OcAudioOutOpaque {
    _private: [u8; 0],
}

#[repr(C)]
pub struct OcVPlayOpaque {
    _private: [u8; 0],
}

#[repr(C)]
pub struct OcVFrameView {
    pub pts: f64,
    pub w: u32,
    pub h: u32,
    pub fmt: c_int,
    pub full_range: c_int,
    pub color_space: c_int,
    pub transfer: c_int,
    pub p0: *const u8,
    pub p1: *const u8,
    pub p2: *const u8,
    pub stride0: c_int,
    pub stride1: c_int,
    pub stride2: c_int,
    pub serial: u64,
}

#[repr(C)]
struct OcVPlayStatsRaw {
    w: u32,
    h: u32,
    fps: f64,
    duration: f64,
    bitrate: i64,
    audio_tracks: u32,
    color_space: c_int,
    transfer: c_int,
    full_range: c_int,
    is_hw: c_int,
    hw_name: [c_char; 24],
    codec_name: [c_char; 32],
    pix_fmt_name: [c_char; 32],
    decoded_frames: u64,
    dropped_frames: u64,
    cache_hits: u64,
    queue_depth: c_int,
    cache_depth: c_int,
}

#[repr(C)]
pub struct OcThumbScrubOpaque {
    _private: [u8; 0],
}

#[derive(Clone, Debug, Default)]
pub struct PlayerStats {
    pub w: u32,
    pub h: u32,
    pub fps: f64,
    pub duration: f64,
    pub bitrate: i64,
    pub audio_tracks: u32,
    pub color_space: &'static str,
    pub transfer: &'static str,
    pub full_range: bool,
    pub is_hw: bool,
    pub hw_name: String,
    pub codec_name: String,
    pub pix_fmt_name: String,
    pub decoded_frames: u64,
    pub dropped_frames: u64,
    pub cache_hits: u64,
    pub queue_depth: i32,
    pub cache_depth: i32,
    pub audio_latency_ms: f64,
    pub av_sync_ms: f64,
    pub streaming_audio: bool,
}

#[repr(C)]
pub struct OcGlOpaque {
    _private: [u8; 0],
}

#[repr(C)]
struct OcAudioTrackInfo {
    audio_idx: c_int,
    channels: c_int,
    is_default: c_int,
    name: [c_char; 128],
    codec: [c_char; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioTrackInfo {
    pub audio_idx: i32,
    pub name: String,
    pub channels: u32,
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

type OcProgressCb = extern "C" fn(frac: f32, userdata: *mut c_void);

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
        cb: OcProgressCb,
        userdata: *mut c_void,
    ) -> c_int;

    fn oc_audio_out_open() -> *mut OcAudioOutOpaque;
    fn oc_audio_out_set_track(o: *mut OcAudioOutOpaque, idx: c_int, pcm: *const f32, frames: usize);
    fn oc_audio_out_start(o: *mut OcAudioOutOpaque, has_parts: c_int, pos_s: f64);
    fn oc_audio_out_start_stream(o: *mut OcAudioOutOpaque, path: *const c_char, audio_idxs: *const c_int, n_tracks: c_int, dur_s: f64, pos_s: f64) -> c_int;
    fn oc_audio_out_set_part_gain(o: *mut OcAudioOutOpaque, idx: c_int, gain: f32);
    fn oc_audio_out_set_speed(o: *mut OcAudioOutOpaque, speed: f64);
    fn oc_audio_out_control(o: *mut OcAudioOutOpaque, playing: c_int, seek_s: f64, vol: f32, gain: f32, g0: f32, g1: f32, g2: f32, loop_a: f64, loop_b: f64);
    fn oc_audio_out_pos(o: *mut OcAudioOutOpaque) -> f64;
    fn oc_audio_out_latency_ms(o: *mut OcAudioOutOpaque) -> f64;
    fn oc_audio_out_close(o: *mut OcAudioOutOpaque);

    fn oc_vplay_open(path: *const c_char) -> *mut OcVPlayOpaque;
    fn oc_vplay_hw_name(vp: *mut OcVPlayOpaque) -> *const c_char;
    fn oc_vplay_get_stats(vp: *mut OcVPlayOpaque, out: *mut OcVPlayStatsRaw);
    fn oc_vplay_set_loop(vp: *mut OcVPlayOpaque, loop_a: f64, loop_b: f64);
    fn oc_vplay_set_speed(vp: *mut OcVPlayOpaque, speed: f64);
    fn oc_vplay_set_playing(vp: *mut OcVPlayOpaque, playing: c_int);
    fn oc_vplay_seek(vp: *mut OcVPlayOpaque, target_s: f64, exact: c_int);
    fn oc_vplay_step_forward(vp: *mut OcVPlayOpaque, out_pts: *mut f64) -> c_int;
    fn oc_vplay_step_backward(vp: *mut OcVPlayOpaque, out_pts: *mut f64) -> c_int;
    fn oc_vplay_cur_pts(vp: *mut OcVPlayOpaque) -> f64;
    fn oc_vplay_is_seeking(vp: *mut OcVPlayOpaque) -> c_int;
    fn oc_vplay_advance(vp: *mut OcVPlayOpaque, clock_s: f64) -> c_int;
    fn oc_vplay_lock_frame(vp: *mut OcVPlayOpaque, out: *mut OcVFrameView) -> c_int;
    fn oc_vplay_unlock_frame(vp: *mut OcVPlayOpaque);
    fn oc_vplay_copy_rgba(vp: *mut OcVPlayOpaque, max_w: u32, out_rgba: *mut *mut u8, out_w: *mut u32, out_h: *mut u32) -> c_int;
    fn oc_vplay_close(vp: *mut OcVPlayOpaque);

    fn oc_tscrub_open(path: *const c_char, target_w: u32) -> *mut OcThumbScrubOpaque;
    fn oc_tscrub_request(ts: *mut OcThumbScrubOpaque, target_s: f64);
    fn oc_tscrub_take(ts: *mut OcThumbScrubOpaque, out_pts: *mut f64, out_rgba: *mut *mut u8, out_w: *mut u32, out_h: *mut u32) -> c_int;
    fn oc_tscrub_close(ts: *mut OcThumbScrubOpaque);

    pub fn oc_gl_create_wayland(wl_display: *mut c_void, wl_surface: *mut c_void, w: c_int, h: c_int) -> *mut OcGlOpaque;
    pub fn oc_gl_create_x11(x_display: *mut c_void, x_window: libc::c_ulong, w: c_int, h: c_int) -> *mut OcGlOpaque;
    pub fn oc_gl_resize(g: *mut OcGlOpaque, w: c_int, h: c_int);
    pub fn oc_gl_upload_ui(g: *mut OcGlOpaque, rgba: *const u8, w: u32, h: u32);
    pub fn oc_gl_upload_ui_region(g: *mut OcGlOpaque, rgba: *const u8, full_w: u32, full_h: u32, y_start: u32, y_h: u32);
    pub fn oc_gl_upload_video(
        g: *mut OcGlOpaque,
        serial: u64,
        w: u32,
        h: u32,
        fmt: c_int,
        full_range: c_int,
        color_space: c_int,
        transfer: c_int,
        p0: *const u8,
        s0: c_int,
        p1: *const u8,
        s1: c_int,
        p2: *const u8,
        s2: c_int,
    );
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
/// Returns the inotify fd (or -1 on error) and the watched directories.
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

/// The parts of a clip as independent tracks (see `stems`). `idx` are the numbers of their audio streams.
pub fn decode_stems(path: &Path, idx: &[Option<i32>; crate::audio::MAX_PARTS], start_s: f64, end_s: f64, stop: &AtomicBool) -> ([crate::stems::Pcm; crate::audio::MAX_PARTS], crate::stems::Stems) {
    let list = crate::stems::in_parallel(idx.len(), |k| {
        idx[k].filter(|_| !stop.load(Ordering::Relaxed)).and_then(|i| decode_audio_range(path, i, start_s, end_s))
    });
    let mut parts: [crate::stems::Pcm; crate::audio::MAX_PARTS] = list.try_into().unwrap_or_default();
    let stems = crate::stems::split(&mut parts, stop);
    (parts, stems)
}

extern "C" fn prog_trampoline(frac: f32, userdata: *mut c_void) {
    if userdata.is_null() { return; }
    unsafe {
        let cb = &*(userdata as *const &dyn Fn(f32));
        cb(frac.clamp(0.0, 1.0));
    }
}

pub fn transcode_video(
    src: &Path,
    out: &Path,
    a: f64,
    b: f64,
    dst_w: u32,
    dst_h: u32,
    dst_fps: u32,
    bitrate: u32,
    each_frame: bool,
    step: &dyn Fn(f32),
) -> Result<(), String> {
    let cs = CString::new(src.as_os_str().as_bytes()).map_err(|_| "bad src path")?;
    let co = CString::new(out.as_os_str().as_bytes()).map_err(|_| "bad out path")?;
    let ud = &step as *const &dyn Fn(f32) as *mut c_void;
    let rc = unsafe {
        oc_media_transcode_video(
            cs.as_ptr(), co.as_ptr(), a, b, dst_w, dst_h, dst_fps, bitrate,
            each_frame as c_int, prog_trampoline, ud,
        )
    };
    if rc == 0 { Ok(()) } else { Err(format!("transcode failed ({rc})")) }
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
        // Note: wl-copy forks into background to serve clipboard; wait() returns quickly.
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
    /// A target app (like Discord) read the clipboard after the user switched to it.
    Pasted,
    /// Clipboard was read immediately (<250 ms, e.g. by a clipboard manager like Klipper),
    /// or paste-once isn't supported; fall back to manual "Copy next" button.
    ImmediateManager,
    /// Wait was cancelled or clipboard tool unavailable.
    Cancelled,
}

/// Put a single file URI on the clipboard and wait until it is pasted once (or cancelled).
/// Uses `wl-copy --foreground --paste-once` on Wayland or `xclip -quiet -l 1` on X11/XWayland.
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
                    // Clipboard manager (like Klipper) immediately read the entry; re-copy persistently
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

// ---------------------------------------------------------------- Live Clip Player (Viewer & Editor)

pub struct Player {
    pub path: PathBuf,
    pub duration: f64,
    pub w: u32,
    pub h: u32,
    pub fps: f64,
    pub hw_decoder: String,
    pub codec_name: String,
    pub playing: bool,
    pub speed: f64,
    pub pos: f64,
    pub volume: f32,
    pub muted: bool,
    pub gain: f32,
    pub parts_present: [bool; crate::audio::MAX_PARTS],
    pub part_gains: [f32; crate::audio::MAX_PARTS],
    pub saved_part_gains: [f32; crate::audio::MAX_PARTS],
    pub part_names: [String; crate::audio::MAX_PARTS],
    pub part_codecs: [String; crate::audio::MAX_PARTS],
    pub track_count: usize,
    /// A clip with the track layout of Quantize, whose full mix is known.
    own_parts: bool,
    pub loop_selection: bool,
    pub loop_a: f64,
    pub loop_b: f64,
    pub frame: Option<Img>,
    last_tick: Instant,
    last_rev_seek: Instant,
    sync_pos_on_land: bool,
    audio: *mut OcAudioOutOpaque,
    /// The thread that decodes the audio puts its result here, and only touches `audio` while `Some`.
    loading: Arc<Loading>,
    /// `audio` plays, so it is the clock. First the full mix of the file, soon after that the parts.
    audio_on: bool,
    parts_on: bool,
    streaming_audio: bool,
    pub stems: crate::stems::Stems,
    video: *mut OcVPlayOpaque,
    cached_rgba_serial: u64,
    /// Dedicated background hover-scrub preview thumbnail decoder (isolated from main playback).
    thumb_scrub: *mut OcThumbScrubOpaque,
    pub hover_thumb: Option<(f64, Img)>,
    last_hover_req: Option<f64>,
}

#[derive(Default)]
struct Loading {
    /// The clip was closed: stop the work, `audio` is gone.
    closed: Mutex<bool>,
    stop: AtomicBool,
    /// The full mix is loaded. It is quick, the parts of a long clip take some seconds.
    mix: AtomicBool,
    done: Mutex<Option<crate::stems::Stems>>,
}

impl Loading {
    /// Give the decoded tracks to the player, if the clip is still open.
    fn give(&self, audio: usize, tracks: Vec<(c_int, Vec<f32>)>, then: impl FnOnce()) {
        let closed = self.closed.lock().unwrap(); // `Drop` closes `audio` only under this lock
        if *closed || tracks.is_empty() { return; }
        for (k, pcm) in tracks {
            unsafe { oc_audio_out_set_track(audio as *mut OcAudioOutOpaque, k, pcm.as_ptr(), pcm.len() / 2) };
        }
        then();
    }
}

impl Player {
    pub fn open(path: &Path, volume: f32) -> Option<Self> {
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let video = unsafe { oc_vplay_open(c_path.as_ptr()) };
        let (w, h, fps, dur, hw_decoder, codec_name) = if !video.is_null() {
            let mut st: OcVPlayStatsRaw = unsafe { std::mem::zeroed() };
            unsafe { oc_vplay_get_stats(video, &mut st) };
            let hw = unsafe { std::ffi::CStr::from_ptr(st.hw_name.as_ptr()).to_string_lossy().into_owned() };
            let cn = unsafe { std::ffi::CStr::from_ptr(st.codec_name.as_ptr()).to_string_lossy().into_owned() };
            (st.w, st.h, st.fps, st.duration.max(0.1), hw, cn)
        } else {
            let (w, h, fps, dur, _at) = probe(path)?;
            (w, h, fps, dur.max(0.1), "CPU".into(), "video".into())
        };

        let audio = unsafe { oc_audio_out_open() };
        let loading = Arc::new(Loading::default());
        let mut parts_present = [false; crate::audio::MAX_PARTS];
        let mut part_names: [String; crate::audio::MAX_PARTS] = [
            "Track 1".into(),
            "Track 2".into(),
            "Track 3".into(),
            "Track 4".into(),
            "Track 5".into(),
            "Track 6".into(),
        ];
        let mut part_codecs: [String; crate::audio::MAX_PARTS] = Default::default();

        // 1. Check if this is a Quantize multi-track MP4 (which has disabled alternate tracks + 1 enabled Full Mix).
        let mut track_indices: [Option<i32>; crate::audio::MAX_PARTS + 1] = [None; crate::audio::MAX_PARTS + 1];
        let ff_tracks = probe_audio_tracks(path);
        let mut quantize_parts = 0usize;
        if let Ok(mut f) = std::fs::File::open(path) {
            if let Ok((_, tracks)) = crate::cut::index(&mut f) {
                for t in &tracks {
                    if !t.video {
                        let aidx = t.audio_idx;
                        match t.part {
                            Some(p) if p < crate::audio::MAX_PARTS => {
                                track_indices[p + 1] = Some(aidx);
                                parts_present[p] = true;
                                quantize_parts += 1;
                                if !t.name.is_empty() {
                                    part_names[p] = t.name.clone();
                                }
                                if let Some(ft) = ff_tracks.iter().find(|x| x.audio_idx == aidx) {
                                    part_codecs[p] = ft.codec.clone();
                                }
                            }
                            None => track_indices[0] = Some(aidx),
                            _ => {}
                        }
                    }
                }
            }
        }

        // 2. For all other clips (single-track MP4, OBS/ShadowPlay multi-track MP4/MKV, WebM, MOV, AVI, FLV, TS, etc.),
        // expose EVERY FFmpeg-detected audio stream independently so the user can toggle and adjust every track.
        if quantize_parts < 2 {
            parts_present = [false; crate::audio::MAX_PARTS];
            track_indices = [None; crate::audio::MAX_PARTS + 1];
            for (k, tr) in ff_tracks.iter().take(crate::audio::MAX_PARTS).enumerate() {
                track_indices[k + 1] = Some(tr.audio_idx);
                parts_present[k] = true;
                part_names[k] = tr.name.clone();
                part_codecs[k] = tr.codec.clone();
            }
        }
        let track_count = parts_present.iter().filter(|&&b| b).count();
        let has_parts = track_count >= 1;

        let mut audio_on = false;
        let mut parts_on = false;
        let mut streaming_audio = false;

        // Load audio tracks:
        //  - For long recordings (> 300s): use live multi-track ring streamer (<10 MB RAM, instant startup & seek!).
        //  - For standard clips (<= 300s): decode asynchronously + run FFT stem separation (`stems.rs`)!
        if !audio.is_null() {
            if dur > 300.0 && has_parts {
                let mut aidxs: [c_int; crate::audio::MAX_PARTS] = [-1; crate::audio::MAX_PARTS];
                let mut n_tr = 0usize;
                for k in 0..crate::audio::MAX_PARTS {
                    if let Some(ai) = track_indices[k + 1] {
                        aidxs[k] = ai as c_int;
                        n_tr = k + 1;
                    }
                }
                if n_tr > 0 && unsafe { oc_audio_out_start_stream(audio, c_path.as_ptr(), aidxs.as_ptr(), n_tr as c_int, dur, 0.0) } == 0 {
                    audio_on = true;
                    parts_on = true;
                    streaming_audio = true;
                }
            }
            if !streaming_audio {
                let p_clone = path.to_path_buf();
                let audio_addr = audio as usize;
                if let Some(i) = track_indices[0].filter(|_| has_parts) {
                    let (load, path) = (loading.clone(), p_clone.clone());
                    std::thread::spawn(move || {
                        let pcm = decode_audio_range(&path, i, 0.0, 0.0).filter(|p| !p.is_empty() && load.done.lock().unwrap().is_none());
                        load.give(audio_addr, pcm.map(|p| (0, p)).into_iter().collect(), || load.mix.store(true, Ordering::Release));
                    });
                }
                let load = loading.clone();
                std::thread::spawn(move || {
                    let mut got: Vec<(c_int, Vec<f32>)> = vec![];
                    let mut stems = crate::stems::Stems::default();
                    if has_parts {
                        let idx = std::array::from_fn(|k| track_indices[k + 1]);
                        let (parts, found) = decode_stems(&p_clone, &idx, 0.0, 0.0, &load.stop);
                        stems = found;
                        got.extend(parts.into_iter().enumerate().filter_map(|(k, p)| Some((k as c_int + 1, p?))));
                    } else if let Some(pcm) = track_indices[0].and_then(|i| decode_audio_range(&p_clone, i, 0.0, 0.0)) {
                        got.push((0, pcm));
                    }
                    got.retain(|t| !t.1.is_empty());
                    load.give(audio_addr, got, || *load.done.lock().unwrap() = Some(stems));
                });
            }
        }

        let pl = Player {
            path: path.to_path_buf(),
            duration: dur,
            w,
            h,
            fps: if fps.is_finite() && fps > 1.0 { fps } else { 60.0 },
            hw_decoder,
            codec_name,
            playing: true,
            speed: 1.0,
            pos: 0.0,
            volume,
            muted: false,
            gain: 1.0,
            parts_present,
            part_gains: [1.0; crate::audio::MAX_PARTS],
            saved_part_gains: [1.0; crate::audio::MAX_PARTS],
            part_names,
            part_codecs,
            track_count,
            own_parts: quantize_parts >= 2,
            loop_selection: true,
            loop_a: 0.0,
            loop_b: dur,
            frame: None,
            last_tick: Instant::now(),
            last_rev_seek: Instant::now(),
            sync_pos_on_land: false,
            audio,
            loading,
            audio_on,
            parts_on,
            streaming_audio,
            stems: Default::default(),
            video,
            cached_rgba_serial: 0,
            thumb_scrub: std::ptr::null_mut(),
            hover_thumb: None,
            last_hover_req: None,
        };
        pl.sync_audio(Some(0.0));
        Some(pl)
    }

    /// Lazily open the dedicated background hover-thumbnail preview decoder and request a frame at `t`.
    pub fn request_hover_preview(&mut self, t: f64) {
        let t = t.clamp(0.0, self.duration);
        if self.last_hover_req.is_some_and(|prev| (prev - t).abs() < 0.06) {
            return;
        }
        if self.thumb_scrub.is_null() {
            if let Ok(c_path) = CString::new(self.path.as_os_str().as_bytes()) {
                self.thumb_scrub = unsafe { oc_tscrub_open(c_path.as_ptr(), 240) };
            }
        }
        if !self.thumb_scrub.is_null() {
            self.last_hover_req = Some(t);
            unsafe { oc_tscrub_request(self.thumb_scrub, t) };
        }
    }

    /// Poll for a completed hover-preview thumbnail. Returns `true` if `self.hover_thumb` updated.
    pub fn poll_hover_preview(&mut self) -> bool {
        if self.thumb_scrub.is_null() {
            return false;
        }
        let (mut pts, mut ptr, mut w, mut h) = (0.0f64, std::ptr::null_mut(), 0u32, 0u32);
        if unsafe { oc_tscrub_take(self.thumb_scrub, &mut pts, &mut ptr, &mut w, &mut h) } != 0
            && !ptr.is_null()
            && w > 0
            && h > 0
        {
            let len = (w * h * 4) as usize;
            let px = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
            unsafe { oc_media_free(ptr as *mut c_void) };
            self.hover_thumb = Some((pts, Img::new(w, h, px)));
            return true;
        }
        false
    }

    /// Query live technical stats (codec, colorimetry, HDR, HW decoder, cache hits, drops, PipeWire latency).
    pub fn stats(&self) -> PlayerStats {
        let mut s = PlayerStats {
            w: self.w,
            h: self.h,
            fps: self.fps,
            duration: self.duration,
            hw_name: self.hw_decoder.clone(),
            codec_name: self.codec_name.clone(),
            streaming_audio: self.streaming_audio,
            ..Default::default()
        };
        if !self.video.is_null() {
            let mut raw: OcVPlayStatsRaw = unsafe { std::mem::zeroed() };
            unsafe { oc_vplay_get_stats(self.video, &mut raw) };
            s.bitrate = raw.bitrate;
            s.audio_tracks = raw.audio_tracks;
            s.color_space = match raw.color_space {
                0 => "BT.601",
                2 => "BT.2020",
                _ => "BT.709",
            };
            s.transfer = match raw.transfer {
                1 => "HDR10 (PQ)",
                2 => "HLG",
                _ => "SDR",
            };
            s.full_range = raw.full_range != 0;
            s.is_hw = raw.is_hw != 0;
            s.hw_name = unsafe { std::ffi::CStr::from_ptr(raw.hw_name.as_ptr()).to_string_lossy().into_owned() };
            s.codec_name = unsafe { std::ffi::CStr::from_ptr(raw.codec_name.as_ptr()).to_string_lossy().into_owned() };
            s.pix_fmt_name = unsafe { std::ffi::CStr::from_ptr(raw.pix_fmt_name.as_ptr()).to_string_lossy().into_owned() };
            s.decoded_frames = raw.decoded_frames;
            s.dropped_frames = raw.dropped_frames;
            s.cache_hits = raw.cache_hits;
            s.queue_depth = raw.queue_depth;
            s.cache_depth = raw.cache_depth;
            let vpts = self.cur_frame_pts();
            if vpts >= 0.0 {
                s.av_sync_ms = (vpts - self.pos) * 1000.0;
            }
        }
        if !self.audio.is_null() && self.audio_on {
            s.audio_latency_ms = unsafe { oc_audio_out_latency_ms(self.audio) };
        }
        s
    }

    /// Save the current full native-resolution decoded frame as a lossless PNG screenshot.
    pub fn save_screenshot(&self, folder: &Path) -> Result<PathBuf, String> {
        if self.video.is_null() {
            return Err("No active video frame".into());
        }
        let (mut ptr, mut w, mut h) = (std::ptr::null_mut(), 0u32, 0u32);
        let rc = unsafe { oc_vplay_copy_rgba(self.video, 0, &mut ptr, &mut w, &mut h) };
        if rc != 0 || ptr.is_null() || w == 0 || h == 0 {
            return Err("Failed to capture current video frame".into());
        }
        let len = (w * h * 4) as usize;
        let rgba = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
        unsafe { oc_media_free(ptr as *mut c_void) };

        let _ = std::fs::create_dir_all(folder);
        let stem = self.path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let ms = (self.cur_frame_pts().max(0.0) * 1000.0).round() as u64;
        let secs = ms / 1000;
        let frac = (ms % 1000) / 10;
        let mut dst = folder.join(format!("{stem} ({:02}m{:02}s.{:02}).png", secs / 60, secs % 60, frac));
        let mut idx = 2u32;
        while dst.exists() {
            dst = folder.join(format!("{stem} ({:02}m{:02}s.{:02}) {idx}.png", secs / 60, secs % 60, frac));
            idx += 1;
        }
        let file = std::fs::File::create(&dst).map_err(|e| format!("Cannot write screenshot: {e}"))?;
        let bw = std::io::BufWriter::new(file);
        let mut enc = png::Encoder::new(bw, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("PNG header failed: {e}"))?;
        writer.write_image_data(&rgba).map_err(|e| format!("PNG encode failed: {e}"))?;
        Ok(dst)
    }

    /// Toggle mute on track `i`, remembering its previous non-zero volume when unmuting.
    pub fn toggle_part_mute(&mut self, i: usize) {
        if i >= crate::audio::MAX_PARTS {
            return;
        }
        if self.part_gains[i] > 0.01 {
            self.saved_part_gains[i] = self.part_gains[i];
            self.part_gains[i] = 0.0;
        } else {
            self.part_gains[i] = if self.saved_part_gains[i] > 0.01 { self.saved_part_gains[i] } else { 1.0 };
        }
        self.link_parts(i);
        self.sync_audio(None);
    }

    pub fn set_part_gain(&mut self, i: usize, gain: f32) {
        self.part_gains[i] = gain.clamp(0.0, 2.0);
        if gain > 0.01 {
            self.saved_part_gains[i] = self.part_gains[i];
        }
        self.link_parts(i);
        self.sync_audio(None);
    }

    /// Tracks with the same sound have one volume: that of track `i`.
    fn link_parts(&mut self, i: usize) {
        for k in 0..crate::audio::MAX_PARTS {
            if self.stems.same[k] == self.stems.same[i] {
                (self.part_gains[k], self.saved_part_gains[k]) = (self.part_gains[i], self.saved_part_gains[i]);
            }
        }
    }

    /// Start the sound that is decoded by now, where the picture is.
    fn take_loaded(&mut self) {
        let pos = if self.audio_on { -1.0 } else { self.pos };
        let Some(stems) = self.loading.done.lock().unwrap().take() else {
            if !self.audio_on && self.loading.mix.load(Ordering::Acquire) {
                unsafe { oc_audio_out_start(self.audio, 0, pos) };
                self.audio_on = true;
            }
            return;
        };
        self.stems = stems;
        // A slider may already have moved
        for i in 0..crate::audio::MAX_PARTS {
            if (self.part_gains[i] - 1.0).abs() > 0.005 { self.link_parts(i); }
        }
        if !self.own_parts {
            for i in 0..crate::audio::MAX_PARTS { self.parts_present[i] &= !stems.only_mix[i]; }
            self.track_count = self.parts_present.iter().filter(|&&b| b).count();
        }
        self.sync_audio(None);
        unsafe {
            oc_audio_out_start(self.audio, (self.track_count > 0) as c_int, pos);
            if self.track_count > 0 { oc_audio_out_set_track(self.audio, 0, std::ptr::null(), 0) };
        }
        (self.audio_on, self.parts_on) = (true, true);
    }

    pub fn effective_loop(&self) -> (f64, f64) {
        if self.loop_selection {
            (self.loop_a.clamp(0.0, self.duration), self.loop_b.clamp(0.0, self.duration))
        } else {
            (0.0, self.duration)
        }
    }

    pub fn sync_audio(&self, seek: Option<f64>) {
        let (eff_a, eff_b) = self.effective_loop();
        let forward_audio_speed = self.speed >= 0.2 && self.speed <= 4.5;
        if !self.video.is_null() {
            unsafe {
                oc_vplay_set_loop(self.video, eff_a, eff_b);
                oc_vplay_set_speed(self.video, self.speed.abs().max(0.25));
                oc_vplay_set_playing(self.video, (self.playing && self.speed > 0.0) as c_int);
            }
        }
        if self.audio.is_null() { return; }
        let vol = if self.muted { 0.0 } else { self.volume };
        let audio_playing = self.playing && forward_audio_speed;
        unsafe {
            oc_audio_out_set_speed(self.audio, self.speed.clamp(0.25, 4.0));
            for k in 0..crate::audio::MAX_PARTS {
                oc_audio_out_set_part_gain(self.audio, k as c_int, self.part_gains[k]);
            }
            oc_audio_out_control(
                self.audio,
                audio_playing as c_int,
                seek.unwrap_or(-1.0),
                vol,
                self.gain,
                self.part_gains[0],
                self.part_gains[1],
                self.part_gains[2],
                eff_a,
                eff_b,
            );
        }
    }

    pub fn set_playing(&mut self, p: bool) {
        let (eff_a, eff_b) = self.effective_loop();
        let mut need_seek = false;
        if p && self.speed > 0.0 && eff_b > eff_a + 0.05 && self.pos >= eff_b - 0.04 {
            self.pos = eff_a;
            need_seek = true;
        }
        self.playing = p;
        if !p && self.speed < 0.0 {
            self.speed = 1.0;
        }
        self.last_tick = Instant::now();
        self.sync_pos_on_land = false;
        self.sync_audio(Some(self.pos));
        if need_seek && !self.video.is_null() {
            unsafe { oc_vplay_seek(self.video, self.pos, 1) };
        }
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed.clamp(-8.0, 8.0);
        self.last_tick = Instant::now();
        self.sync_audio(Some(self.pos));
        if self.playing && self.speed > 0.0 && !self.video.is_null() {
            unsafe { oc_vplay_seek(self.video, self.pos, 1) };
        }
    }

    pub fn set_loop_selection(&mut self, on: bool) {
        self.loop_selection = on;
        self.sync_audio(None);
    }

    /// Exact frame seek (click on seek bar, drag trim handles, release handle, or jump).
    pub fn seek(&mut self, t: f64) {
        self.pos = t.clamp(0.0, self.duration);
        self.last_tick = Instant::now();
        self.sync_pos_on_land = false;
        self.sync_audio(Some(self.pos));
        if !self.video.is_null() {
            unsafe { oc_vplay_seek(self.video, self.pos, 1) };
        }
    }

    /// Exact-frame interactive scrub while dragging seek bar or trim handles.
    /// Pauses playback so the preview follows the cursor accurately without fighting the clock.
    pub fn scrub(&mut self, t: f64) {
        self.playing = false;
        if self.speed < 0.0 {
            self.speed = 1.0;
        }
        self.pos = t.clamp(0.0, self.duration);
        self.last_tick = Instant::now();
        self.sync_pos_on_land = false;
        self.sync_audio(Some(self.pos));
        if !self.video.is_null() {
            unsafe { oc_vplay_seek(self.video, self.pos, 1) };
        }
    }

    /// Current displayed frame PTS, or `self.pos` if no frame decoded yet.
    pub fn cur_frame_pts(&self) -> f64 {
        if !self.video.is_null() {
            let p = unsafe { oc_vplay_cur_pts(self.video) };
            if p >= 0.0 && p.is_finite() {
                return p;
            }
        }
        self.pos
    }

    /// True while a background seek/scrub/step frame is still decoding.
    pub fn is_seeking(&self) -> bool {
        !self.video.is_null() && unsafe { oc_vplay_is_seeking(self.video) != 0 }
    }

    /// Step forward or backward by `delta` native video frames (pauses playback automatically).
    /// Uses 0ms lookahead queue & LRU frame cache for both `+1f` and `-1f`!
    pub fn step_frame(&mut self, delta: i32) {
        self.playing = false;
        if self.speed < 0.0 {
            self.speed = 1.0;
        }
        let step = 1.0 / self.fps.max(1.0);
        if delta == 1 && !self.video.is_null() {
            self.sync_audio(None);
            let mut next_pts = 0.0;
            if unsafe { oc_vplay_step_forward(self.video, &mut next_pts) } != 0 {
                self.pos = next_pts.clamp(0.0, self.duration);
                self.last_tick = Instant::now();
                self.sync_pos_on_land = false;
                self.sync_audio(Some(self.pos));
                return;
            }
            let cur = self.cur_frame_pts();
            let target = (cur + step).clamp(0.0, self.duration);
            self.pos = target;
            self.last_tick = Instant::now();
            self.sync_pos_on_land = true;
            self.sync_audio(Some(self.pos));
            unsafe { oc_vplay_seek(self.video, target, 1) };
            return;
        }
        if delta == -1 && !self.video.is_null() {
            self.sync_audio(None);
            let mut prev_pts = 0.0;
            if unsafe { oc_vplay_step_backward(self.video, &mut prev_pts) } != 0 {
                self.pos = prev_pts.clamp(0.0, self.duration);
                self.last_tick = Instant::now();
                self.sync_pos_on_land = false;
                self.sync_audio(Some(self.pos));
                return;
            }
            let cur = self.cur_frame_pts();
            let target = (cur - 0.0005).max(0.0);
            self.pos = (cur - step).max(0.0);
            self.last_tick = Instant::now();
            self.sync_pos_on_land = true;
            self.sync_audio(Some(self.pos));
            if cur <= 0.001 {
                self.pos = 0.0;
                unsafe { oc_vplay_seek(self.video, 0.0, 1) };
            } else {
                unsafe { oc_vplay_seek(self.video, target, 2) };
            }
            return;
        }
        let cur = self.cur_frame_pts();
        let next = (cur + delta as f64 * step).clamp(0.0, (self.duration - step * 0.25).max(0.0));
        self.seek(next);
    }

    /// Advance playback clock (synced to latency-compensated PipeWire F32 audio clock at all speeds 0.25x-4x)
    /// and pop ready video frame. Returns `(pos_changed, frame_changed)` so the UI can present new video frames
    /// at full native refresh rate without wasting CPU re-rendering the entire UI canvas!
    pub fn tick_detail(&mut self) -> (bool, bool) {
        let dt = self.last_tick.elapsed().as_secs_f64();
        self.last_tick = Instant::now();
        let mut pos_changed = false;
        let mut frame_changed = false;
        if !self.parts_on {
            self.take_loaded();
        }

        let (eff_a, eff_b) = self.effective_loop();
        let forward_audio_speed = self.speed >= 0.2 && self.speed <= 4.5;

        if self.playing {
            if self.speed < 0.0 {
                // Reverse shuttle (J key): step smoothly backwards and refresh preview at ~30Hz
                self.pos = (self.pos + dt * self.speed).max(0.0);
                pos_changed = true;
                if self.pos <= 0.001 {
                    self.pos = 0.0;
                    self.playing = false;
                    self.speed = 1.0;
                    self.sync_audio(Some(0.0));
                    if !self.video.is_null() {
                        unsafe { oc_vplay_seek(self.video, 0.0, 1) };
                    }
                } else if self.last_rev_seek.elapsed() >= std::time::Duration::from_millis(32) {
                    self.last_rev_seek = Instant::now();
                    if !self.video.is_null() {
                        unsafe { oc_vplay_seek(self.video, self.pos, 1) };
                    }
                }
            } else if forward_audio_speed && self.audio_on {
                let apos = unsafe { oc_audio_out_pos(self.audio) };
                if apos.is_finite() && apos >= 0.0 && apos <= self.duration + 0.1 {
                    if (apos - self.pos).abs() > 0.0005 {
                        self.pos = apos.clamp(0.0, self.duration);
                        pos_changed = true;
                    }
                } else {
                    self.pos += dt * self.speed;
                    pos_changed = true;
                }
            } else {
                self.pos += dt * self.speed;
                pos_changed = true;
            }
            if self.speed > 0.0 && self.pos >= eff_b {
                self.pos = eff_a;
                self.sync_audio(Some(self.pos));
                if !self.video.is_null() {
                    unsafe { oc_vplay_seek(self.video, eff_a, 1) };
                }
                pos_changed = true;
            }
        }

        if !self.video.is_null() {
            let popped = unsafe { oc_vplay_advance(self.video, self.pos) } != 0;
            if popped {
                if self.sync_pos_on_land && !self.playing {
                    let p = unsafe { oc_vplay_cur_pts(self.video) };
                    if p >= 0.0 && p.is_finite() {
                        self.pos = p.clamp(0.0, self.duration);
                    }
                    self.sync_pos_on_land = false;
                }
                frame_changed = true;
            }
        }
        (pos_changed, frame_changed)
    }

    pub fn tick(&mut self) -> bool {
        let (p, f) = self.tick_detail();
        p || f
    }

    /// Upload current native-resolution video frame (NV12 / YUV420P / P010 / YUV420P10 / YUV422P / YUV444P)
    /// directly to GPU textures via ping-pong PBOs (zero RGBA copy).
    pub fn upload_to_gl(&self, gl: *mut OcGlOpaque) -> bool {
        if gl.is_null() || self.video.is_null() {
            return false;
        }
        let mut view: OcVFrameView = unsafe { std::mem::zeroed() };
        if unsafe { oc_vplay_lock_frame(self.video, &mut view) } == 0 {
            return false;
        }
        unsafe {
            oc_gl_upload_video(
                gl,
                view.serial,
                view.w,
                view.h,
                view.fmt,
                view.full_range,
                view.color_space,
                view.transfer,
                view.p0,
                view.stride0,
                view.p1,
                view.stride1,
                view.p2,
                view.stride2,
            );
            oc_vplay_unlock_frame(self.video);
        }
        true
    }

    /// Software RGBA fallback (used only for headless `--shots` or when EGL is unavailable).
    pub fn refresh_rgba_fallback(&mut self, max_w: u32) -> Option<Img> {
        if self.video.is_null() {
            return self.frame.clone();
        }
        let mut view: OcVFrameView = unsafe { std::mem::zeroed() };
        let cur_serial = if unsafe { oc_vplay_lock_frame(self.video, &mut view) } != 0 {
            let s = view.serial;
            unsafe { oc_vplay_unlock_frame(self.video) };
            s
        } else {
            return self.frame.clone();
        };
        if cur_serial != 0 && cur_serial == self.cached_rgba_serial && self.frame.is_some() {
            return self.frame.clone();
        }
        let (mut ptr, mut w, mut h) = (std::ptr::null_mut(), 0u32, 0u32);
        if unsafe { oc_vplay_copy_rgba(self.video, max_w, &mut ptr, &mut w, &mut h) } == 0 && !ptr.is_null() && w > 0 && h > 0 {
            let len = (w * h * 4) as usize;
            let px = unsafe { std::slice::from_raw_parts(ptr, len).to_vec() };
            unsafe { oc_media_free(ptr as *mut c_void) };
            self.cached_rgba_serial = cur_serial;
            self.frame = Some(Img::new(w, h, px));
        }
        self.frame.clone()
    }

    #[cfg(test)]
    pub fn frame_view_for_test(&self, out: &mut OcVFrameView) -> bool {
        if self.video.is_null() { return false; }
        let ok = unsafe { oc_vplay_lock_frame(self.video, out) } != 0;
        if ok {
            unsafe { oc_vplay_unlock_frame(self.video) };
        }
        ok
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        if !self.thumb_scrub.is_null() {
            unsafe { oc_tscrub_close(self.thumb_scrub) };
            self.thumb_scrub = std::ptr::null_mut();
        }
        if !self.video.is_null() {
            unsafe { oc_vplay_close(self.video) };
            self.video = std::ptr::null_mut();
        }
        if !self.audio.is_null() {
            self.loading.stop.store(true, Ordering::Relaxed);
            *self.loading.closed.lock().unwrap() = true;
            unsafe { oc_audio_out_close(self.audio) };
            self.audio = std::ptr::null_mut();
        }
    }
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
        let pl = Player::open(&clip, 0.0).expect("Player::open failed");
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        assert_eq!((pl.w, pl.h), (3440, 1440));
        println!("Opened 3440x1440@60fps in {open_ms:.1} ms via {}", pl.hw_decoder);

        // Measure pure native-res streaming decode throughput across 90 frames
        let t0 = Instant::now();
        let mut decoded = 0usize;
        let mut last_serial = 0u64;
        for f in 0..90 {
            let target = f as f64 / 60.0;
            let deadline = Instant::now() + std::time::Duration::from_millis(200);
            while Instant::now() < deadline {
                unsafe { oc_vplay_advance(pl.video, target) };
                let mut v: OcVFrameView = unsafe { std::mem::zeroed() };
                if pl.frame_view_for_test(&mut v) && v.serial != last_serial {
                    assert_eq!((v.w, v.h), (3440, 1440));
                    last_serial = v.serial;
                    decoded += 1;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_micros(250));
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        let fps = decoded as f64 / secs;
        println!("Native 3440x1440 streaming decode ({}): {decoded} frames in {:.2}s = {fps:.1} fps", pl.hw_decoder, secs);
        assert!(fps >= 60.0, "expected >= 60 fps native 3440x1440 decode, got {fps:.1} fps");

        // Measure single-pass 12-frame Editor strip extraction
        let ts = Instant::now();
        let st_imgs = strip(&clip, 180, 12);
        let strip_ms = ts.elapsed().as_secs_f64() * 1000.0;
        println!("Single-pass 12-frame 3440x1440 Editor strip: {strip_ms:.1} ms ({} frames)", st_imgs.iter().filter(|x| x.is_some()).count());
        assert!(st_imgs.iter().all(|x| x.is_some()));

        drop(pl);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
