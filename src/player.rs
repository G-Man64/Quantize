//! Native `libmpv` Video & Multi-Track Audio Player Backend for Quantize.
//!
//! Features:
//! - Zero-copy GPU-accelerated hardware video decoding (`hwdec=auto-safe`: NVDEC `cuda[nv12]`,
//!   VA-API/DMABUF, Vulkan, with safe CPU fallback) via `mpv_render_context` OpenGL FBO.
//! - Native PipeWire 48 kHz float32 audio output (`ao=pipewire,pulse,alsa`) with audio-clocked
//!   A/V sync (`video-sync=audio`) and pitch-preserving speed (`0.25x..4.0x`).
//! - Glitch-free multi-track volume (`0..200%`), mute, and solo mixing across up to 6 embedded
//!   tracks (+ Quantize `Full Mix` passthrough) using a static `lavfi-complex` `amerge` graph and
//!   live async `--af` `pan=stereo` linear float32 mixer (zero demuxer reset, zero comb filtering).
//! - Fast (~25 ms) background overlap detection over the first 6 seconds so master monitor tracks
//!   (like `System Audio` containing `Games + Media + VOIP` at +5.33 ms PipeWire quantum lag) are
//!   never double-played alongside isolated app tracks.

#![allow(dead_code)]

use crate::audio::MAX_PARTS;
use crate::gfx::Img;
use crate::media::{self, AudioTrackInfo, OcGlOpaque, OcThumbScrubOpaque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[repr(C)]
pub struct OcMpvOpaque {
    _private: [u8; 0],
}

#[repr(C)]
struct OcMpvStatsRaw {
    w: u32,
    h: u32,
    fps: f64,
    duration: f64,
    bitrate: i64,
    audio_tracks: u32,
    hw_name: [c_char; 32],
    codec_name: [c_char; 32],
    pix_fmt_name: [c_char; 32],
    color_space: [c_char; 32],
    transfer: [c_char; 32],
    full_range: c_int,
    is_hw: c_int,
    dropped_frames: u64,
    av_sync_ms: f64,
    audio_samplerate: c_int,
    audio_channels: c_int,
    audio_format: [c_char; 32],
    ao_name: [c_char; 32],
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
    pub audio_samplerate: u32,
    pub audio_format: String,
    pub ao_name: String,
}

type OcMpvWakeCb = extern "C" fn(userdata: *mut c_void);

extern "C" {
    fn oc_mpv_open(
        path: *const c_char,
        gl: *mut OcGlOpaque,
        headless_null_ao: c_int,
        lavfi_complex: *const c_char,
        initial_af: *const c_char,
        initial_aid: c_int,
        initial_vol_0_100: f64,
        wake_cb: Option<OcMpvWakeCb>,
        wake_ud: *mut c_void,
    ) -> *mut OcMpvOpaque;
    fn oc_mpv_attach_gl(m: *mut OcMpvOpaque, gl: *mut OcGlOpaque) -> c_int;
    fn oc_mpv_detach_gl(m: *mut OcMpvOpaque, gl: *mut OcGlOpaque);
    fn oc_mpv_poll(m: *mut OcMpvOpaque) -> c_int;
    fn oc_mpv_needs_render(m: *mut OcMpvOpaque) -> c_int;
    fn oc_mpv_render_to_gl(m: *mut OcMpvOpaque, gl: *mut OcGlOpaque, w: c_int, h: c_int, force_redraw: c_int) -> c_int;
    fn oc_mpv_report_swap(m: *mut OcMpvOpaque);
    fn oc_mpv_set_playing(m: *mut OcMpvOpaque, playing: c_int);
    fn oc_mpv_seek(m: *mut OcMpvOpaque, target_s: f64, exact: c_int);
    fn oc_mpv_step_frame(m: *mut OcMpvOpaque, delta: c_int);
    fn oc_mpv_set_speed(m: *mut OcMpvOpaque, speed: f64);
    fn oc_mpv_set_volume(m: *mut OcMpvOpaque, vol_0_100: f64, muted: c_int);
    fn oc_mpv_set_loop(m: *mut OcMpvOpaque, enabled: c_int, loop_a: f64, loop_b: f64, dur: f64);
    fn oc_mpv_set_af(m: *mut OcMpvOpaque, af_str: *const c_char);
    fn oc_mpv_screenshot(m: *mut OcMpvOpaque, dst_path: *const c_char) -> c_int;
    fn oc_mpv_time_pos(m: *mut OcMpvOpaque) -> f64;
    fn oc_mpv_is_seeking(m: *mut OcMpvOpaque) -> c_int;
    fn oc_mpv_eof(m: *mut OcMpvOpaque) -> c_int;
    fn oc_mpv_is_file_loaded(m: *mut OcMpvOpaque) -> c_int;
    fn oc_mpv_get_stats(m: *mut OcMpvOpaque, out: *mut OcMpvStatsRaw);
    fn oc_mpv_close(m: *mut OcMpvOpaque, gl: *mut OcGlOpaque);

    fn oc_tscrub_open(path: *const c_char, target_w: u32) -> *mut OcThumbScrubOpaque;
    fn oc_tscrub_request(ts: *mut OcThumbScrubOpaque, target_s: f64);
    fn oc_tscrub_take(ts: *mut OcThumbScrubOpaque, out_pts: *mut f64, out_rgba: *mut *mut u8, out_w: *mut u32, out_h: *mut u32) -> c_int;
    fn oc_tscrub_close(ts: *mut OcThumbScrubOpaque);
    fn oc_media_free(p: *mut c_void);
}

struct WakeBox {
    cb: Arc<dyn Fn() + Send + Sync>,
}

extern "C" fn wake_trampoline(ud: *mut c_void) {
    if ud.is_null() {
        return;
    }
    let wb = unsafe { &*(ud as *const WakeBox) };
    (wb.cb)();
}

/// Fast non-destructive overlap analysis result (identifies master/monitor tracks whose audio is
/// already contained in other isolated tracks, so we never comb-filter by summing them together).
#[derive(Clone, Copy, Debug)]
struct OverlapInfo {
    same: [usize; MAX_PARTS],
    only_mix: [bool; MAX_PARTS],
    redundant_mix: [bool; MAX_PARTS],
    /// Optional superset track that contains >=2 sub-tracks PLUS additional audio not in any sub-track.
    superset_mix: Option<usize>,
    /// Tracks NOT contained in `superset_mix` (played alongside it in default 100% mode).
    superset_uncontained: [bool; MAX_PARTS],
}

impl Default for OverlapInfo {
    fn default() -> Self {
        Self {
            same: std::array::from_fn(|i| i),
            only_mix: [false; MAX_PARTS],
            redundant_mix: [false; MAX_PARTS],
            superset_mix: None,
            superset_uncontained: [false; MAX_PARTS],
        }
    }
}

struct OverlapJob {
    stop: AtomicBool,
    result: Mutex<Option<OverlapInfo>>,
}

/// How playback behaves when reaching the end of the clip / trim selection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LoopMode {
    /// Loop continuously inside `[loop_a, loop_b]` (or the whole clip when untrimmed).
    LoopSelection,
    /// Play through `[loop_a, loop_b]` (or the whole clip) once, then pause cleanly at the end.
    PlayOnce,
    /// Play through the full video continuously without stopping at `loop_b` (Editor context check).
    FullVideo,
}

/// Live Clip Player powered by native `libmpv` (GPU zero-copy video + PipeWire float32 audio).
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
    pub tracks: Vec<AudioTrackInfo>,
    pub parts_present: [bool; MAX_PARTS],
    pub part_gains: [f32; MAX_PARTS],
    pub saved_part_gains: [f32; MAX_PARTS],
    pub part_solo: [bool; MAX_PARTS],
    pub part_redundant_mix: [bool; MAX_PARTS],
    pub part_names: [String; MAX_PARTS],
    pub part_codecs: [String; MAX_PARTS],
    pub track_count: usize,
    pub stems: crate::stems::Stems,
    pub loop_selection: bool,
    pub loop_mode: LoopMode,
    pub loop_a: f64,
    pub loop_b: f64,
    pub frame: Option<Img>,
    pub hover_thumb: Option<(f64, Img)>,

    // Internal libmpv + multi-track routing state
    mpv: *mut OcMpvOpaque,
    wake_box: Option<Box<WakeBox>>,
    multi_track_graph: bool,
    /// Maps UI part index `0..MAX_PARTS` -> merged stereo pair slot `0..M` in `lavfi-complex`.
    part_slot: [Option<usize>; MAX_PARTS],
    /// Merged stereo pair slot of Quantize's `Full Mix` track (if present alongside isolated tracks).
    full_mix_slot: Option<usize>,
    /// Number of stereo tracks packed into `lavfi-complex` (`0` if single-track or audio-less).
    merged_inputs: usize,
    /// True if `mpv` was opened with a live GL render context.
    gl_attached: bool,
    /// Current physical viewport size for `libmpv` FBO rendering.
    viewport: (u32, u32),
    /// Last applied `--af` string (avoid redundant async property updates).
    last_af: String,
    af_dirty: bool,
    last_af_push: Instant,
    /// Fast background overlap detector for master/sub-track layouts.
    overlap_job: Option<Arc<OverlapJob>>,
    overlap_applied: bool,
    superset_mix: Option<usize>,
    superset_uncontained: [bool; MAX_PARTS],
    /// Clock / reverse shuttle / coalesced scrub scheduler / headless fallback tracking.
    last_tick: Instant,
    last_rev_seek: Instant,
    last_rgba_pos: f64,
    scrub_pending: Option<(f64, bool)>,
    scrub_settle_exact: Option<(f64, Instant)>,
    last_scrub_dispatch_t: f64,
    last_scrub_at: Instant,
    /// Dedicated background hover-scrub preview thumbnail decoder (isolated from main playback).
    thumb_scrub: *mut OcThumbScrubOpaque,
    last_hover_req: Option<f64>,
    /// Stream-level fallback colorimetry for headless stats before VO initializes.
    fallback_cs: &'static str,
    fallback_trc: &'static str,
    fallback_pix_fmt: String,
    fallback_bitrate: i64,
}

impl Player {
    /// Open a clip without an EGL context (used by headless `--shots` and unit tests).
    pub fn open(path: &Path, volume: f32) -> Option<Self> {
        Self::open_with_gl(path, volume, None, None)
    }

    /// Open a clip with an optional `OcGl` context and reactive frame-wakeup callback.
    pub fn open_with_gl(
        path: &Path,
        volume: f32,
        gl: Option<*mut OcGlOpaque>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<Self> {
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let (w, h, fps_raw, dur_raw, _at) = media::probe(path)?;
        let dur = dur_raw.max(0.1);
        let fps = if fps_raw.is_finite() && fps_raw > 1.0 { fps_raw } else { 60.0 };

        let ff_tracks = media::probe_audio_tracks(path);
        let mut parts_present = [false; MAX_PARTS];
        let mut part_names: [String; MAX_PARTS] = [
            "Track 1".into(),
            "Track 2".into(),
            "Track 3".into(),
            "Track 4".into(),
            "Track 5".into(),
            "Track 6".into(),
        ];
        let mut part_codecs: [String; MAX_PARTS] = Default::default();
        let mut part_aidx: [Option<i32>; MAX_PARTS] = [None; MAX_PARTS];
        let mut full_mix_aidx: Option<i32> = None;
        let mut quantize_parts = 0usize;

        // 1. Inspect Quantize multi-track MP4 layout (disabled isolated tracks + enabled Full Mix).
        // Only apply this split to genuine Quantize recordings (`cut::is_ours`) so OBS / FFmpeg
        // multi-track MP4s always expose every embedded audio stream cleanly.
        if crate::cut::is_ours(path) {
            if let Ok(mut f) = std::fs::File::open(path) {
                if let Ok((_, tracks)) = crate::cut::index(&mut f) {
                    for t in &tracks {
                        if !t.video {
                            let aidx = t.audio_idx;
                            match t.part {
                                Some(p) if p < MAX_PARTS => {
                                    part_aidx[p] = Some(aidx);
                                    parts_present[p] = true;
                                    quantize_parts += 1;
                                    if !t.name.is_empty() {
                                        part_names[p] = t.name.clone();
                                    }
                                    if let Some(ft) = ff_tracks.iter().find(|x| x.audio_idx == aidx) {
                                        part_codecs[p] = ft.codec.clone();
                                    }
                                }
                                None => full_mix_aidx = Some(aidx),
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        // 2. For non-Quantize clips (single-track, OBS, ShadowPlay, MKV, WebM, etc.), expose every
        // FFmpeg-detected audio stream independently.
        if quantize_parts < 2 {
            parts_present = [false; MAX_PARTS];
            part_aidx = [None; MAX_PARTS];
            full_mix_aidx = None;
            for (k, tr) in ff_tracks.iter().take(MAX_PARTS).enumerate() {
                part_aidx[k] = Some(tr.audio_idx);
                parts_present[k] = true;
                part_names[k] = tr.name.clone();
                part_codecs[k] = tr.codec.clone();
            }
        }

        let track_count = parts_present.iter().filter(|&&b| b).count();

        // Build static `lavfi-complex` graph ONCE for multi-track clips so per-track volume, mute,
        // solo, and Full Mix passthrough update live via `--af` with ZERO demuxer seek/stall!
        let mut merged_aids: Vec<i32> = Vec::new();
        let mut part_slot: [Option<usize>; MAX_PARTS] = [None; MAX_PARTS];
        for k in 0..MAX_PARTS {
            if let Some(aidx) = part_aidx[k] {
                let slot = merged_aids.len();
                part_slot[k] = Some(slot);
                merged_aids.push(aidx + 1); // libmpv `aid` is 1-based
            }
        }
        let mut full_mix_slot: Option<usize> = None;
        if let Some(fm) = full_mix_aidx {
            let aid = fm + 1;
            if let Some(existing) = merged_aids.iter().position(|&x| x == aid) {
                full_mix_slot = Some(existing);
            } else {
                let slot = merged_aids.len();
                full_mix_slot = Some(slot);
                merged_aids.push(aid);
            }
        }

        let multi_track_graph = merged_aids.len() >= 2;
        let lavfi_complex = if multi_track_graph {
            // Check if all streams share one sample rate (all Quantize clips are 48 kHz -> zero resampling!)
            let rates: Vec<u32> = merged_aids
                .iter()
                .filter_map(|&aid| ff_tracks.iter().find(|t| t.audio_idx == aid - 1).map(|t| t.sample_rate))
                .filter(|&sr| sr > 0)
                .collect();
            let mixed_rates = rates.len() >= 2 && rates.windows(2).any(|w| w[0] != w[1]);
            let mut g = String::new();
            for (slot, &aid) in merged_aids.iter().enumerate() {
                if mixed_rates {
                    g.push_str(&format!("[aid{aid}]aresample=48000:resampler=swr:filter_size=32:cutoff=0.97,aformat=sample_fmts=fltp:channel_layouts=stereo[s{slot}];"));
                } else {
                    g.push_str(&format!("[aid{aid}]aformat=sample_fmts=fltp:channel_layouts=stereo[s{slot}];"));
                }
            }
            for slot in 0..merged_aids.len() {
                g.push_str(&format!("[s{slot}]"));
            }
            g.push_str(&format!("amerge=inputs={}[ao]", merged_aids.len()));
            g
        } else {
            String::new()
        };

        let initial_aid: c_int = if multi_track_graph {
            -1
        } else if let Some(&aid) = merged_aids.first() {
            aid as c_int
        } else {
            0
        };

        // Immediately exclude an obviously named master mix track (e.g. OBS/GSR "All Mixed" alongside
        // Games/Discord/Media/Mic) BEFORE the background acoustic detector completes so startup playback
        // never emits a comb-filtered / muffled burst.
        let mut initial_redundant = [false; MAX_PARTS];
        if multi_track_graph && full_mix_slot.is_none() && track_count >= 3 {
            let mix_named: Vec<usize> = (0..MAX_PARTS)
                .filter(|&i| parts_present[i] && is_mix_track_name(&part_names[i]))
                .collect();
            if mix_named.len() == 1 {
                initial_redundant[mix_named[0]] = true;
            }
        }

        // Initial `--af` string: default plays `Full Mix` directly if available (100% identical to standalone mpv!),
        // otherwise sums all non-redundant tracks cleanly at unity gain (1.0).
        let initial_af = if multi_track_graph {
            if let Some(fm) = full_mix_slot {
                build_pan_af(&[(fm, 1.0f32)])
            } else {
                let active: Vec<(usize, f32)> = (0..MAX_PARTS)
                    .filter(|&i| parts_present[i] && !initial_redundant[i])
                    .filter_map(|i| part_slot[i].map(|s| (s, 1.0f32)))
                    .collect();
                build_pan_af(&active)
            }
        } else {
            String::new()
        };

        let c_lavfi = CString::new(lavfi_complex.as_str()).ok()?;
        let c_af = CString::new(initial_af.as_str()).ok()?;

        let mut wake_box = wake.map(|cb| Box::new(WakeBox { cb }));
        let (wake_fn, wake_ud) = match wake_box.as_mut() {
            Some(wb) => (Some(wake_trampoline as OcMpvWakeCb), (wb.as_mut() as *mut WakeBox) as *mut c_void),
            None => (None, std::ptr::null_mut()),
        };

        let gl_ptr = gl.unwrap_or(std::ptr::null_mut());
        // Headless callers (unit tests / `--shots`) pass gl=None; silence audio output to null AO when headless.
        let headless_null_ao = if gl_ptr.is_null() { 1 } else { 0 };
        let mpv = unsafe {
            oc_mpv_open(
                c_path.as_ptr(),
                gl_ptr,
                headless_null_ao,
                c_lavfi.as_ptr(),
                c_af.as_ptr(),
                initial_aid,
                (volume.clamp(0.0, 1.0) * 100.0) as f64,
                wake_fn,
                wake_ud,
            )
        };
        if mpv.is_null() {
            return None;
        }

        // Wait briefly (up to 120 ms) for initial FILE_LOADED metadata when opening synchronously
        let wait_start = Instant::now();
        while wait_start.elapsed() < Duration::from_millis(120) {
            unsafe { oc_mpv_poll(mpv) };
            if unsafe { oc_mpv_is_file_loaded(mpv) } != 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        let mut raw_st: OcMpvStatsRaw = unsafe { std::mem::zeroed() };
        unsafe { oc_mpv_get_stats(mpv, &mut raw_st) };
        let hw_decoder = cstr_to_string(&raw_st.hw_name);
        let codec_name = {
            let cn = cstr_to_string(&raw_st.codec_name);
            if cn.is_empty() { "video".into() } else { cn }
        };
        let (fallback_cs, fallback_trc, fallback_pix_fmt, fallback_bitrate) = probe_video_meta_fallback(path);

        // Kick off fast (~30 ms) non-destructive FFT overlap analysis in the background if >= 2 tracks exist.
        // Detects master/monitor tracks (like OBS/GSR `All Mixed` or PipeWire `System Audio` containing
        // `Games + Discord + Media + Mic` at up to ±170 ms loopback lag) so playback never comb-filters!
        let overlap_job = if track_count >= 2 {
            let job = Arc::new(OverlapJob {
                stop: AtomicBool::new(false),
                result: Mutex::new(None),
            });
            let job_bg = job.clone();
            let path_bg = path.to_path_buf();
            let names_bg = part_names.clone();
            let dur_bg = if raw_st.duration > 0.05 { raw_st.duration } else { dur };
            std::thread::spawn(move || {
                let info = detect_track_overlaps(&path_bg, &part_aidx, &names_bg, dur_bg, &job_bg.stop);
                if !job_bg.stop.load(Ordering::Relaxed) {
                    *job_bg.result.lock().unwrap() = Some(info);
                }
            });
            Some(job)
        } else {
            None
        };

        let pl = Player {
            path: path.to_path_buf(),
            duration: if raw_st.duration > 0.05 { raw_st.duration } else { dur },
            w: if raw_st.w > 0 { raw_st.w } else { w },
            h: if raw_st.h > 0 { raw_st.h } else { h },
            fps: if raw_st.fps > 1.0 { raw_st.fps } else { fps },
            hw_decoder: if hw_decoder.is_empty() { "Auto".into() } else { hw_decoder },
            codec_name,
            playing: true,
            speed: 1.0,
            pos: 0.0,
            volume: volume.clamp(0.0, 1.0),
            muted: false,
            gain: 1.0,
            tracks: ff_tracks,
            parts_present,
            part_gains: [1.0; MAX_PARTS],
            saved_part_gains: [1.0; MAX_PARTS],
            part_solo: [false; MAX_PARTS],
            part_redundant_mix: initial_redundant,
            part_names,
            part_codecs,
            track_count,
            stems: crate::stems::Stems::default(),
            loop_selection: true,
            loop_mode: LoopMode::LoopSelection,
            loop_a: 0.0,
            loop_b: dur,
            frame: None,
            hover_thumb: None,
            mpv,
            wake_box,
            multi_track_graph,
            part_slot,
            full_mix_slot,
            merged_inputs: merged_aids.len(),
            gl_attached: !gl_ptr.is_null(),
            viewport: (w, h),
            last_af: initial_af,
            af_dirty: false,
            last_af_push: Instant::now() - Duration::from_secs(1),
            overlap_job,
            overlap_applied: false,
            superset_mix: None,
            superset_uncontained: [false; MAX_PARTS],
            last_tick: Instant::now(),
            last_rev_seek: Instant::now(),
            last_rgba_pos: -1.0,
            scrub_pending: None,
            scrub_settle_exact: None,
            last_scrub_dispatch_t: -999.0,
            last_scrub_at: Instant::now() - Duration::from_secs(10),
            thumb_scrub: std::ptr::null_mut(),
            last_hover_req: None,
            fallback_cs,
            fallback_trc,
            fallback_pix_fmt,
            fallback_bitrate,
        };
        pl.sync_loop();
        Some(pl)
    }

    // ---------------------------------------------------------------- Clean Typed Control API

    pub fn play(&mut self) {
        self.set_playing(true);
    }

    pub fn pause(&mut self) {
        self.set_playing(false);
    }

    pub fn set_playing(&mut self, p: bool) {
        let (eff_a, eff_b) = self.effective_loop();
        let mut need_seek = false;
        if p && self.speed > 0.0 && eff_b > eff_a + 0.05 && self.pos >= eff_b - 0.04 {
            self.pos = eff_a;
            need_seek = true;
        }
        self.playing = p;
        if p {
            self.scrub_pending = None;
            self.scrub_settle_exact = None;
        }
        if !p && self.speed < 0.0 {
            self.speed = 1.0;
            unsafe { oc_mpv_set_speed(self.mpv, 1.0) };
        }
        self.last_tick = Instant::now();
        if need_seek {
            unsafe { oc_mpv_seek(self.mpv, self.pos, 1) };
        }
        unsafe { oc_mpv_set_playing(self.mpv, (self.playing && self.speed > 0.0) as c_int) };
    }

    pub fn set_playback_rate(&mut self, speed: f64) {
        self.set_speed(speed);
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed.clamp(-8.0, 8.0);
        self.last_tick = Instant::now();
        if self.speed > 0.0 {
            unsafe {
                oc_mpv_set_speed(self.mpv, self.speed.clamp(0.25, 4.0));
                oc_mpv_set_playing(self.mpv, self.playing as c_int);
            }
        } else {
            // Reverse shuttle (J key): pause native forward playback and step backwards cleanly
            unsafe { oc_mpv_set_playing(self.mpv, 0) };
        }
    }

    pub fn set_volume(&mut self, vol: f32) {
        self.volume = vol.clamp(0.0, 1.0);
        self.sync_volume();
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.sync_volume();
    }

    pub fn set_master_gain(&mut self, gain: f32) {
        self.gain = gain.clamp(0.0, 2.0);
        self.schedule_af_update(false);
    }

    pub fn set_track_volume(&mut self, idx: usize, gain: f32) {
        self.set_part_gain(idx, gain);
    }

    pub fn set_part_gain(&mut self, i: usize, gain: f32) {
        if i >= MAX_PARTS {
            return;
        }
        self.part_gains[i] = gain.clamp(0.0, 2.0);
        if gain > 0.01 {
            self.saved_part_gains[i] = self.part_gains[i];
        }
        self.schedule_af_update(false);
    }

    pub fn set_track_mute(&mut self, i: usize, muted: bool) {
        if i >= MAX_PARTS {
            return;
        }
        if muted {
            if self.part_gains[i] > 0.01 {
                self.saved_part_gains[i] = self.part_gains[i];
            }
            self.part_gains[i] = 0.0;
        } else {
            self.part_gains[i] = if self.saved_part_gains[i] > 0.01 { self.saved_part_gains[i] } else { 1.0 };
        }
        self.schedule_af_update(true);
    }

    pub fn toggle_part_mute(&mut self, i: usize) {
        if i >= MAX_PARTS {
            return;
        }
        let currently_on = self.part_gains[i] > 0.01;
        self.set_track_mute(i, currently_on);
    }

    pub fn set_track_solo(&mut self, i: usize, solo: bool) {
        if i >= MAX_PARTS || !self.parts_present[i] {
            return;
        }
        self.part_solo[i] = solo;
        if solo && self.part_gains[i] <= 0.01 {
            self.part_gains[i] = if self.saved_part_gains[i] > 0.01 { self.saved_part_gains[i] } else { 1.0 };
        }
        self.schedule_af_update(true);
    }

    pub fn toggle_part_solo(&mut self, i: usize) {
        if i >= MAX_PARTS || !self.parts_present[i] {
            return;
        }
        let next = !self.part_solo[i];
        // Exclusive solo by default (clicking another track's Solo switches cleanly to it, or toggles off)
        self.part_solo = [false; MAX_PARTS];
        self.set_track_solo(i, next);
    }

    pub fn reset_all_tracks(&mut self) {
        self.gain = 1.0;
        self.part_gains = [1.0; MAX_PARTS];
        self.saved_part_gains = [1.0; MAX_PARTS];
        self.part_solo = [false; MAX_PARTS];
        self.schedule_af_update(true);
    }

    pub fn get_tracks(&self) -> &[AudioTrackInfo] {
        &self.tracks
    }

    pub fn resize_viewport(&mut self, w: u32, h: u32) {
        self.viewport = (w.max(2), h.max(2));
    }

    pub fn set_loop_selection(&mut self, on: bool) {
        self.set_loop_mode(if on { LoopMode::LoopSelection } else { LoopMode::FullVideo });
    }

    pub fn set_loop_mode(&mut self, mode: LoopMode) {
        self.loop_mode = mode;
        self.loop_selection = mode == LoopMode::LoopSelection;
        self.sync_loop();
    }

    pub fn effective_loop(&self) -> (f64, f64) {
        match self.loop_mode {
            LoopMode::LoopSelection | LoopMode::PlayOnce => {
                (self.loop_a.clamp(0.0, self.duration), self.loop_b.clamp(0.0, self.duration))
            }
            LoopMode::FullVideo => (0.0, self.duration),
        }
    }

    /// Synchronize volume, mute, loop bounds, speed, and audio mix filtergraph with `libmpv`.
    pub fn sync_audio(&mut self, seek: Option<f64>) {
        self.sync_volume();
        self.sync_loop();
        if self.speed > 0.0 {
            unsafe {
                oc_mpv_set_speed(self.mpv, self.speed.clamp(0.25, 4.0));
                oc_mpv_set_playing(self.mpv, self.playing as c_int);
            }
        } else {
            unsafe { oc_mpv_set_playing(self.mpv, 0) };
        }
        if let Some(t) = seek {
            let clamped = t.clamp(0.0, self.duration);
            self.pos = clamped;
            unsafe { oc_mpv_seek(self.mpv, clamped, 1) };
        }
        self.schedule_af_update(true);
    }

    fn sync_volume(&self) {
        if self.mpv.is_null() {
            return;
        }
        unsafe { oc_mpv_set_volume(self.mpv, (self.volume.clamp(0.0, 1.0) * 100.0) as f64, self.muted as c_int) };
    }

    fn sync_loop(&self) {
        if self.mpv.is_null() {
            return;
        }
        let (eff_a, eff_b) = self.effective_loop();
        let enable_loop = self.loop_mode == LoopMode::LoopSelection;
        unsafe { oc_mpv_set_loop(self.mpv, enable_loop as c_int, eff_a, eff_b, self.duration) };
    }

    /// Exact frame seek (click on seek bar, release trim handle, jump, or mark in/out).
    pub fn seek(&mut self, t: f64) {
        let clamped = t.clamp(0.0, (self.duration - 0.002).max(0.0));
        self.pos = clamped;
        self.scrub_pending = None;
        self.scrub_settle_exact = None;
        self.last_scrub_dispatch_t = clamped;
        self.last_tick = Instant::now();
        unsafe { oc_mpv_seek(self.mpv, clamped, 1) };
    }

    /// Interactive scrub while dragging seek bar or trim handles.
    /// Uses single-slot latest-wins coalescing + adaptive keyframe jump with automatic exact-frame settle
    /// so scrubbing stays 60–120 fps responsive with 100% native video quality and zero command backlog.
    pub fn scrub(&mut self, t: f64) {
        self.scrub_ex(t, false);
    }

    pub fn scrub_ex(&mut self, t: f64, fine: bool) {
        if self.playing {
            self.playing = false;
            unsafe { oc_mpv_set_playing(self.mpv, 0) };
        }
        if self.speed < 0.0 {
            self.speed = 1.0;
            unsafe { oc_mpv_set_speed(self.mpv, 1.0) };
        }
        let clamped = t.clamp(0.0, (self.duration - 0.002).max(0.0));
        self.pos = clamped;
        self.last_tick = Instant::now();

        let now = Instant::now();
        let rapid = now.duration_since(self.last_scrub_at) < Duration::from_millis(90);
        self.last_scrub_at = now;

        if self.is_seeking() {
            // Single-slot coalescing: keep only the freshest mouse target while GPU finishes current seek.
            self.scrub_pending = Some((clamped, fine));
            if self.scrub_settle_exact.is_some() {
                self.scrub_settle_exact = Some((clamped, now));
            }
            return;
        }

        let jump = (clamped - self.last_scrub_dispatch_t).abs();
        let use_keyframe = !fine && rapid && jump >= 0.40;
        self.dispatch_scrub_seek(clamped, !use_keyframe);
    }

    fn dispatch_scrub_seek(&mut self, target: f64, exact: bool) {
        self.last_scrub_dispatch_t = target;
        if exact {
            self.scrub_settle_exact = None;
        } else {
            self.scrub_settle_exact = Some((target, Instant::now()));
        }
        unsafe { oc_mpv_seek(self.mpv, target, exact as c_int) };
    }

    pub fn has_pending_scrub(&self) -> bool {
        self.scrub_pending.is_some() || self.scrub_settle_exact.is_some()
    }

    /// Step forward or backward by `delta` native video frames (pauses playback automatically).
    pub fn step_frame(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        self.playing = false;
        if self.speed < 0.0 {
            self.speed = 1.0;
            unsafe { oc_mpv_set_speed(self.mpv, 1.0) };
        }
        self.last_tick = Instant::now();
        unsafe {
            oc_mpv_set_playing(self.mpv, 0);
            if self.gl_attached && (delta == 1 || delta == -1) {
                oc_mpv_step_frame(self.mpv, delta as c_int);
            } else {
                let step = 1.0 / self.fps.max(1.0);
                let cur = self.cur_frame_pts();
                let next = (cur + delta as f64 * step).clamp(0.0, (self.duration - step * 0.25).max(0.0));
                self.pos = next;
                oc_mpv_seek(self.mpv, next, 1);
            }
        }
    }

    pub fn cur_frame_pts(&self) -> f64 {
        if !self.mpv.is_null() {
            let p = unsafe { oc_mpv_time_pos(self.mpv) };
            if p >= 0.0 && p.is_finite() {
                return p.clamp(0.0, self.duration);
            }
        }
        self.pos
    }

    pub fn is_seeking(&self) -> bool {
        !self.mpv.is_null() && unsafe { oc_mpv_is_seeking(self.mpv) != 0 }
    }

    // ---------------------------------------------------------------- Multi-Track Linear Float32 Mixer

    /// Compute the exact `--af` filter string for the current per-track volumes, mutes, solo, and master gain.
    fn compute_af_string(&self) -> String {
        let master = self.gain.clamp(0.0, 2.0);
        if !self.multi_track_graph {
            // Single-track file
            let g0 = (0..MAX_PARTS)
                .find(|&i| self.parts_present[i])
                .map_or(1.0, |i| self.part_gains[i]);
            let eff = (g0 * master).clamp(0.0, 4.0);
            if (eff - 1.0).abs() < 0.005 {
                return String::new();
            }
            if eff > 1.005 {
                return format!("@mix:lavfi=[volume={eff:.4},{SOFT_LIMITER}]");
            }
            return format!("@mix:lavfi=[volume={eff:.4}]");
        }

        let any_solo = (0..MAX_PARTS).any(|i| self.parts_present[i] && self.part_solo[i]);
        let all_default = !any_solo
            && (0..MAX_PARTS).all(|i| !self.parts_present[i] || (self.part_gains[i] - 1.0).abs() < 0.005);

        // 1. Solo mode: route ONLY the soloed track(s) directly — 100% bit-identical to `mpv --aid=X`!
        if any_solo {
            let mut active = Vec::new();
            for i in 0..MAX_PARTS {
                if self.parts_present[i] && self.part_solo[i] && self.part_gains[i] > 0.005 {
                    if let Some(slot) = self.part_slot[i] {
                        active.push((slot, (self.part_gains[i] * master).clamp(0.0, 4.0)));
                    }
                }
            }
            return build_pan_af(&active);
        }

        // 2. Default playback on Quantize clips with Full Mix: play Full Mix directly (bit-identical to standalone mpv!)
        if all_default {
            if let Some(fm_slot) = self.full_mix_slot {
                return build_pan_af(&[(fm_slot, master.clamp(0.0, 4.0))]);
            }
            // Default playback when a superset monitor track contains >=2 sub-tracks PLUS extra un-isolated audio:
            // play the superset track + any independent tracks not inside it (zero comb-filtering AND zero lost audio).
            if let Some(sup) = self.superset_mix {
                if self.parts_present[sup] {
                    let mut active = Vec::new();
                    if let Some(slot) = self.part_slot[sup] {
                        active.push((slot, master.clamp(0.0, 4.0)));
                    }
                    for i in 0..MAX_PARTS {
                        if i != sup && self.parts_present[i] && self.superset_uncontained[i] && !self.part_redundant_mix[i] {
                            if let Some(slot) = self.part_slot[i] {
                                active.push((slot, master.clamp(0.0, 4.0)));
                            }
                        }
                    }
                    if !active.is_empty() {
                        return build_pan_af(&active);
                    }
                }
            }
        }

        // 3. Custom per-track mix: sum all active non-redundant tracks linearly in float32 (zero comb-filtering, normalize=0!)
        let has_non_redundant = (0..MAX_PARTS).any(|i| self.parts_present[i] && !self.part_redundant_mix[i]);
        let mut active = Vec::new();
        for i in 0..MAX_PARTS {
            if !self.parts_present[i] || self.part_gains[i] <= 0.005 {
                continue;
            }
            // Exclude redundant master monitor tracks (e.g. System Audio = Games + Media + VOIP)
            // so muting or adjusting isolated app tracks takes clean effect with zero comb-filtering.
            if self.part_redundant_mix[i] && has_non_redundant {
                continue;
            }
            if let Some(slot) = self.part_slot[i] {
                active.push((slot, (self.part_gains[i] * master).clamp(0.0, 4.0)));
            }
        }
        build_pan_af(&active)
    }

    fn schedule_af_update(&mut self, immediate: bool) {
        self.af_dirty = true;
        if immediate || self.last_af_push.elapsed() >= Duration::from_millis(45) {
            self.flush_af();
        }
    }

    pub fn flush_af(&mut self) {
        if !self.af_dirty || self.mpv.is_null() {
            return;
        }
        self.af_dirty = false;
        self.last_af_push = Instant::now();
        let af = self.compute_af_string();
        if af == self.last_af {
            return;
        }
        self.last_af = af.clone();
        if let Ok(cs) = CString::new(af) {
            unsafe { oc_mpv_set_af(self.mpv, cs.as_ptr()) };
        }
    }

    /// Poll background overlap detection, drain libmpv events, advance reverse shuttle if active,
    /// and report `(pos_changed, frame_ready)`.
    pub fn tick_detail(&mut self) -> (bool, bool) {
        let dt = self.last_tick.elapsed().as_secs_f64();
        self.last_tick = Instant::now();
        let mut pos_changed = false;
        let mut frame_changed = false;

        // Apply fast background overlap analysis once ready (takes ~25ms after open)
        if !self.overlap_applied {
            let taken = self.overlap_job.as_ref().and_then(|job| job.result.lock().unwrap().take());
            if let Some(info) = taken {
                self.part_redundant_mix = info.redundant_mix;
                self.superset_mix = info.superset_mix;
                self.superset_uncontained = info.superset_uncontained;
                self.stems = crate::stems::Stems {
                    same: info.same,
                    only_mix: info.only_mix,
                };
                self.overlap_applied = true;
                // Re-apply audio mix immediately once acoustic overlap analysis completes
                self.schedule_af_update(true);
            }
        }

        // Flush any throttled slider `--af` update once debounce window elapses
        if self.af_dirty && self.last_af_push.elapsed() >= Duration::from_millis(45) {
            self.flush_af();
        }

        if !self.mpv.is_null() {
            let ev_flags = unsafe { oc_mpv_poll(self.mpv) };
            if (ev_flags & 2) != 0 {
                // Refresh cached hwdec / codec / duration when file loads or reconfigures
                let mut raw: OcMpvStatsRaw = unsafe { std::mem::zeroed() };
                unsafe { oc_mpv_get_stats(self.mpv, &mut raw) };
                if raw.w > 0 && raw.h > 0 {
                    self.w = raw.w;
                    self.h = raw.h;
                }
                if raw.fps > 1.0 {
                    self.fps = raw.fps;
                }
                if raw.duration > 0.05 {
                    self.duration = raw.duration;
                }
                let hw = cstr_to_string(&raw.hw_name);
                if !hw.is_empty() {
                    self.hw_decoder = hw;
                }
                let cn = cstr_to_string(&raw.codec_name);
                if !cn.is_empty() {
                    self.codec_name = cn;
                }
            }

            // Pump single-slot coalesced scrub queue or exact-frame settle once current seek completes
            if !self.is_seeking() {
                if let Some((target, fine)) = self.scrub_pending.take() {
                    let jump = (target - self.last_scrub_dispatch_t).abs();
                    let still_rapid = self.last_scrub_at.elapsed() < Duration::from_millis(90);
                    let use_keyframe = !fine && still_rapid && jump >= 0.40;
                    self.dispatch_scrub_seek(target, !use_keyframe);
                } else if let Some((target, at)) = self.scrub_settle_exact {
                    if at.elapsed() >= Duration::from_millis(55) {
                        self.dispatch_scrub_seek(target, true);
                    }
                }
            }

            if self.playing && self.speed < 0.0 {
                // Reverse shuttle (J key): step smoothly backwards at ~30 Hz
                self.pos = (self.pos + dt * self.speed).max(0.0);
                pos_changed = true;
                if self.pos <= 0.001 {
                    self.pos = 0.0;
                    self.playing = false;
                    self.speed = 1.0;
                    unsafe {
                        oc_mpv_set_speed(self.mpv, 1.0);
                        oc_mpv_seek(self.mpv, 0.0, 1);
                    }
                } else if self.last_rev_seek.elapsed() >= Duration::from_millis(32) && !self.is_seeking() {
                    self.last_rev_seek = Instant::now();
                    unsafe { oc_mpv_seek(self.mpv, self.pos, 1) };
                }
            } else if !self.has_pending_scrub() && !self.is_seeking() {
                let p = unsafe { oc_mpv_time_pos(self.mpv) };
                if p.is_finite() && p >= 0.0 {
                    let clamped = p.clamp(0.0, self.duration);
                    if (clamped - self.pos).abs() > 0.0005 {
                        self.pos = clamped;
                        pos_changed = true;
                    }
                }
            }

            // Play-once mode: pause cleanly upon reaching the selection end (`loop_b`) or EOF
            if self.loop_mode == LoopMode::PlayOnce && self.playing && self.speed > 0.0 {
                let stop_at = self.loop_b.clamp(0.0, self.duration);
                let at_eof = unsafe { oc_mpv_eof(self.mpv) != 0 };
                let hit_end = (stop_at > 0.05 && self.pos >= stop_at - 0.015)
                    || (at_eof && stop_at >= self.duration - 0.05);
                if hit_end {
                    self.playing = false;
                    unsafe { oc_mpv_set_playing(self.mpv, 0) };
                    if stop_at < self.duration - 0.03 {
                        let frame_dt = 1.0 / self.fps.max(1.0);
                        if self.pos > stop_at + frame_dt {
                            self.seek(stop_at);
                        } else {
                            self.pos = stop_at;
                        }
                    } else {
                        self.pos = stop_at;
                    }
                    pos_changed = true;
                    frame_changed = true;
                }
            }

            if unsafe { oc_mpv_needs_render(self.mpv) } != 0 {
                frame_changed = true;
            }
        }

        (pos_changed, frame_changed)
    }

    pub fn tick(&mut self) -> bool {
        let (p, f) = self.tick_detail();
        p || f
    }

    // ---------------------------------------------------------------- Zero-Copy OpenGL Render Lifecycle

    pub fn attach_gl(&mut self, gl: *mut OcGlOpaque) -> bool {
        if self.mpv.is_null() || gl.is_null() {
            return false;
        }
        let ok = unsafe { oc_mpv_attach_gl(self.mpv, gl) } == 0;
        self.gl_attached = ok;
        ok
    }

    pub fn detach_gl(&mut self, gl: *mut OcGlOpaque) {
        if !self.mpv.is_null() && self.gl_attached {
            unsafe { oc_mpv_detach_gl(self.mpv, gl) };
            self.gl_attached = false;
        }
    }

    /// Render the current hardware-decoded video frame directly into `OcGl`'s FBO at physical size `(w, h)`.
    /// Returns `true` if a new frame was rendered (caller should invoke `report_swap` after `eglSwapBuffers`).
    pub fn render_to_gl(&mut self, gl: *mut OcGlOpaque, w: u32, h: u32, force: bool) -> bool {
        if self.mpv.is_null() || gl.is_null() || w < 2 || h < 2 {
            return false;
        }
        self.viewport = (w, h);
        unsafe { oc_mpv_render_to_gl(self.mpv, gl, w as c_int, h as c_int, force as c_int) != 0 }
    }

    pub fn report_swap(&self) {
        if !self.mpv.is_null() && self.gl_attached {
            unsafe { oc_mpv_report_swap(self.mpv) };
        }
    }

    pub fn destroy(&mut self, gl: Option<*mut OcGlOpaque>) {
        if let Some(ref job) = self.overlap_job {
            job.stop.store(true, Ordering::Relaxed);
        }
        if !self.thumb_scrub.is_null() {
            unsafe { oc_tscrub_close(self.thumb_scrub) };
            self.thumb_scrub = std::ptr::null_mut();
        }
        if !self.mpv.is_null() {
            let gl_ptr = gl.unwrap_or(std::ptr::null_mut());
            unsafe { oc_mpv_close(self.mpv, gl_ptr) };
            self.mpv = std::ptr::null_mut();
            self.gl_attached = false;
        }
        self.wake_box = None;
    }

    // ---------------------------------------------------------------- Hover Thumbnails, Stats & Screenshots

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

    pub fn stats(&self) -> PlayerStats {
        let mut s = PlayerStats {
            w: self.w,
            h: self.h,
            fps: self.fps,
            duration: self.duration,
            bitrate: self.fallback_bitrate,
            audio_tracks: self.tracks.len() as u32,
            color_space: self.fallback_cs,
            transfer: self.fallback_trc,
            hw_name: self.hw_decoder.clone(),
            codec_name: self.codec_name.clone(),
            pix_fmt_name: self.fallback_pix_fmt.clone(),
            audio_samplerate: 48000,
            audio_format: "floatp".into(),
            ao_name: "pipewire".into(),
            ..Default::default()
        };
        if !self.mpv.is_null() {
            let mut raw: OcMpvStatsRaw = unsafe { std::mem::zeroed() };
            unsafe { oc_mpv_get_stats(self.mpv, &mut raw) };
            if raw.w > 0 { s.w = raw.w; }
            if raw.h > 0 { s.h = raw.h; }
            if raw.fps > 1.0 { s.fps = raw.fps; }
            if raw.duration > 0.05 { s.duration = raw.duration; }
            if raw.bitrate > 0 { s.bitrate = raw.bitrate; }
            s.is_hw = raw.is_hw != 0;
            let hw = cstr_to_string(&raw.hw_name);
            if !hw.is_empty() { s.hw_name = hw; }
            let cn = cstr_to_string(&raw.codec_name);
            if !cn.is_empty() { s.codec_name = cn; }
            let pfn = cstr_to_string(&raw.pix_fmt_name);
            if !pfn.is_empty() { s.pix_fmt_name = pfn; }
            let cs = cstr_to_string(&raw.color_space);
            if !cs.is_empty() {
                s.color_space = if cs.contains("2020") {
                    "BT.2020"
                } else if cs.contains("601") {
                    "BT.601"
                } else {
                    "BT.709"
                };
            }
            let trc = cstr_to_string(&raw.transfer);
            if !trc.is_empty() {
                s.transfer = if trc == "pq" || trc.contains("2084") {
                    "HDR10 (PQ)"
                } else if trc == "hlg" {
                    "HLG"
                } else {
                    "SDR"
                };
            }
            s.full_range = raw.full_range != 0;
            s.dropped_frames = raw.dropped_frames;
            s.av_sync_ms = raw.av_sync_ms;
            if raw.audio_samplerate > 0 { s.audio_samplerate = raw.audio_samplerate as u32; }
            let afmt = cstr_to_string(&raw.audio_format);
            if !afmt.is_empty() { s.audio_format = afmt; }
            let ao = cstr_to_string(&raw.ao_name);
            if !ao.is_empty() { s.ao_name = ao; }
        }
        s
    }

    /// Save the current full native-resolution frame as a lossless PNG screenshot.
    pub fn save_screenshot(&self, folder: &Path) -> Result<PathBuf, String> {
        let _ = std::fs::create_dir_all(folder);
        let stem = self.path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        let pts = self.cur_frame_pts().max(0.0);
        let ms = (pts * 1000.0).round() as u64;
        let secs = ms / 1000;
        let frac = (ms % 1000) / 10;
        let mut dst = folder.join(format!("{stem} ({:02}m{:02}s.{:02}).png", secs / 60, secs % 60, frac));
        let mut idx = 2u32;
        while dst.exists() {
            dst = folder.join(format!("{stem} ({:02}m{:02}s.{:02}) {idx}.png", secs / 60, secs % 60, frac));
            idx += 1;
        }

        // Fast path: native libmpv full-resolution screenshot when VO is attached
        if !self.mpv.is_null() && self.gl_attached {
            if let Ok(c_dst) = CString::new(dst.as_os_str().as_bytes()) {
                if unsafe { oc_mpv_screenshot(self.mpv, c_dst.as_ptr()) } == 0 && dst.exists() {
                    return Ok(dst);
                }
            }
        }

        // Fallback (headless / unit test): decode native-resolution frame via FFmpeg
        let (img_opt, _) = media::thumb_at(&self.path, 0, pts);
        let img = img_opt.ok_or_else(|| "Failed to capture current video frame".to_string())?;
        let file = std::fs::File::create(&dst).map_err(|e| format!("Cannot write screenshot: {e}"))?;
        let bw = std::io::BufWriter::new(file);
        let mut enc = png::Encoder::new(bw, img.w, img.h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| format!("PNG header failed: {e}"))?;
        writer.write_image_data(&img.px).map_err(|e| format!("PNG encode failed: {e}"))?;
        Ok(dst)
    }

    /// Software RGBA fallback (used only for headless `--shots` or when EGL is unavailable).
    pub fn refresh_rgba_fallback(&mut self, max_w: u32) -> Option<Img> {
        let p = self.cur_frame_pts();
        if self.frame.is_some() && (p - self.last_rgba_pos).abs() < 0.015 {
            return self.frame.clone();
        }
        let (img, _) = media::thumb_at(&self.path, max_w, p);
        if img.is_some() {
            self.frame = img;
            self.last_rgba_pos = p;
        }
        self.frame.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.destroy(None);
    }
}

// ---------------------------------------------------------------- Helpers

fn cstr_to_string(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned() }
}

/// Transparent lookahead soft-limiter appended ONLY when summing >=2 tracks or boosting >100% gain.
/// Bit-transparent below -0.18 dBFS (zero EQ coloration, zero pumping), prevents harsh DAC clipping.
const SOFT_LIMITER: &str = "alimiter=limit=0.98:attack=2:release=40:level=disabled:asc=false,aformat=sample_fmts=fltp";

/// Recognize standard OBS / GPU Screen Recorder / Quantize master-mix track names.
pub(crate) fn is_mix_track_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    matches!(
        n.as_str(),
        "all mixed"
            | "full mix"
            | "master"
            | "master mix"
            | "main mix"
            | "all audio"
            | "all tracks"
            | "mixed"
            | "mix"
            | "combined"
            | "system mix"
            | "quantize"
            | "all"
    )
}

/// Build an exact un-normalized linear float32 `pan=stereo` filter string for merged stereo channel pairs.
/// Uses `=` (never `<`) so muting/unmuting tracks never triggers volume pumping or attenuation!
/// Appends a transparent peak limiter when summing multiple tracks or boosting gain >100% to prevent clipping.
pub fn build_pan_af(active: &[(usize, f32)]) -> String {
    if active.is_empty() {
        return "@mix:lavfi=[pan=stereo|c0=0.0*c0|c1=0.0*c1]".to_string();
    }
    let mut left = String::new();
    let mut right = String::new();
    for (idx, &(slot, gain)) in active.iter().enumerate() {
        if idx > 0 {
            left.push('+');
            right.push('+');
        }
        let c0 = slot * 2;
        let c1 = c0 + 1;
        left.push_str(&format!("{gain:.4}*c{c0}"));
        right.push_str(&format!("{gain:.4}*c{c1}"));
    }
    let need_limit = active.len() >= 2 || active.iter().any(|&(_, g)| g > 1.005);
    if need_limit {
        format!("@mix:lavfi=[pan=stereo|c0={left}|c1={right},{SOFT_LIMITER}]")
    } else {
        format!("@mix:lavfi=[pan=stereo|c0={left}|c1={right}]")
    }
}

/// Probe stream-level colorimetry & bitrate directly via FFmpeg (fallback before VO initializes).
fn probe_video_meta_fallback(path: &Path) -> (&'static str, &'static str, String, i64) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return ("BT.709", "SDR", String::new(), 0);
    };
    let (mut cs, mut trc, mut br) = (1 as c_int, 0 as c_int, 0i64);
    let mut pf = [0 as c_char; 32];
    unsafe {
        extern "C" {
            fn oc_media_probe_video_meta(
                path: *const c_char,
                out_cs: *mut c_int,
                out_trc: *mut c_int,
                out_bitrate: *mut i64,
                out_pix_fmt: *mut c_char,
                pix_fmt_cap: c_int,
            ) -> c_int;
        }
        oc_media_probe_video_meta(c.as_ptr(), &mut cs, &mut trc, &mut br, pf.as_mut_ptr(), pf.len() as c_int);
    }
    let cs_s = match cs {
        0 => "BT.601",
        2 => "BT.2020",
        _ => "BT.709",
    };
    let trc_s = match trc {
        1 => "HDR10 (PQ)",
        2 => "HLG",
        _ => "SDR",
    };
    (cs_s, trc_s, cstr_to_string(&pf), br)
}

/// Fast (~25 ms) non-destructive overlap detector over the first 6 seconds of audio.
/// Detects exact duplicate tracks AND master/monitor tracks (like `System Audio`) that are a pure
struct FastFft {
    n: usize,
    w: Vec<(f32, f32)>,
}

impl FastFft {
    fn new(n: usize) -> Self {
        let w = (0..n / 2)
            .map(|k| {
                let (s, c) = (-std::f64::consts::TAU * k as f64 / n as f64).sin_cos();
                (c as f32, s as f32)
            })
            .collect();
        Self { n, w }
    }

    fn run(&self, x: &mut [(f32, f32)]) {
        let n = self.n;
        let shift = usize::BITS - n.trailing_zeros();
        for i in 0..n {
            let j = i.reverse_bits() >> shift;
            if i < j {
                x.swap(i, j);
            }
        }
        let mut half = 1;
        while half < n {
            let step = n / 2 / half;
            for part in x.chunks_exact_mut(half * 2) {
                let (a, b) = part.split_at_mut(half);
                for (k, (a, b)) in a.iter_mut().zip(b).enumerate() {
                    let w = self.w[k * step];
                    let t = (b.0 * w.0 - b.1 * w.1, b.0 * w.1 + b.1 * w.0);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
            half *= 2;
        }
    }

    fn back(&self, x: &mut [(f32, f32)]) {
        self.run(x);
        x[1..].reverse();
    }
}

/// Fast (~30 ms) non-destructive FFT overlap detector over up to 24s (+ mid-clip probe on long clips).
/// Detects exact duplicate tracks AND master/monitor tracks (like OBS/GSR `All Mixed` or PipeWire
/// `System Audio`) that contain other isolated tracks (`Games`, `Discord`, `Media`, `Mic`) at ANY
/// loopback/buffer delay up to ±8192 samples (±170.7 ms) so playback never comb-filters or muffles voices!
fn detect_track_overlaps(
    path: &Path,
    part_aidx: &[Option<i32>; MAX_PARTS],
    part_names: &[String; MAX_PARTS],
    duration: f64,
    stop: &AtomicBool,
) -> OverlapInfo {
    const FFT_N: usize = 32768;
    const BLOCK: usize = 16384;
    const MAX_LAG: usize = 8192; // ±170.7 ms @ 48 kHz (covers OBS/GSR/PipeWire virtual sink delays)
    const GUARD: usize = 16384;

    let mut info = OverlapInfo::default();
    let probe_end = duration.clamp(1.0, 24.0);

    let decode_mono = |aidx: i32, a: f64, b: f64| -> Option<Vec<f32>> {
        let pcm = media::decode_audio_range(path, aidx, a, b)?;
        let frames = pcm.len() / 2;
        if frames < 2048 {
            return None;
        }
        let mut m = Vec::with_capacity(frames);
        for ch in pcm.as_chunks::<2>().0 {
            m.push(0.5 * (ch[0] + ch[1]));
        }
        Some(m)
    };

    // Decode first window (0..24s) across all tracks in parallel
    let first_pass: Vec<Option<Vec<f32>>> = crate::stems::in_parallel(MAX_PARTS, |k| {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let aidx = part_aidx[k]?;
        decode_mono(aidx, 0.0, probe_end)
    });

    let rms_of = |v: &[f32]| -> f32 {
        if v.is_empty() {
            return 0.0;
        }
        let e: f64 = v.iter().map(|&x| (x as f64) * (x as f64)).sum();
        (e / v.len() as f64).sqrt() as f32
    };

    let mut raw_monos: [Option<Vec<f32>>; MAX_PARTS] = first_pass.try_into().unwrap_or_default();
    let silent_present = (0..MAX_PARTS)
        .filter(|&k| part_aidx[k].is_some() && raw_monos[k].as_ref().map_or(true, |m| rms_of(m) <= 5e-4))
        .count();

    // On long clips (>30s) where some tracks were silent in the opening 24s (e.g. Discord/Mic quiet at intro),
    // also sample a 12s mid-clip window in parallel so voices speaking later are still detected!
    if duration > 30.0 && silent_present > 0 && !stop.load(Ordering::Relaxed) {
        let mid_a = (duration * 0.45).min((duration - 12.0).max(24.0));
        let mid_b = (mid_a + 12.0).min(duration);
        let second_pass: Vec<Option<Vec<f32>>> = crate::stems::in_parallel(MAX_PARTS, |k| {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let aidx = part_aidx[k]?;
            decode_mono(aidx, mid_a, mid_b)
        });
        for k in 0..MAX_PARTS {
            if let (Some(ref mut base), Some(extra)) = (&mut raw_monos[k], second_pass[k].as_ref()) {
                base.resize(base.len() + GUARD, 0.0);
                base.extend_from_slice(extra);
            }
        }
    }

    let mut monos: [Option<Vec<f32>>; MAX_PARTS] = Default::default();
    for k in 0..MAX_PARTS {
        if let Some(m) = raw_monos[k].take() {
            if rms_of(&m) > 5e-4 {
                monos[k] = Some(m);
            }
        }
    }

    let present_count = part_aidx.iter().filter(|x| x.is_some()).count();
    let mix_named: Vec<usize> = (0..MAX_PARTS)
        .filter(|&k| part_aidx[k].is_some() && is_mix_track_name(&part_names[k]))
        .collect();

    let active: Vec<usize> = (0..MAX_PARTS).filter(|&i| monos[i].is_some()).collect();
    if active.len() < 2 {
        // Silent/near-silent intro clip: still exclude an unambiguous master-mix track alongside >=2 isolated tracks.
        if present_count >= 3 && mix_named.len() == 1 {
            info.redundant_mix[mix_named[0]] = true;
            info.only_mix[mix_named[0]] = true;
        }
        return info;
    }

    let fft = FastFft::new(FFT_N);

    // Precompute loudest active blocks (up to 4) for each active track so sparse voice tracks
    // (e.g. Discord speaking for 2s out of 24s) correlate at full strength (~0.8-0.99) instead of being diluted by silence.
    let active_blocks: [Vec<usize>; MAX_PARTS] = std::array::from_fn(|k| {
        let Some(ref m) = monos[k] else { return vec![] };
        let mut blks: Vec<(f64, usize)> = Vec::new();
        let mut pos = 0usize;
        while pos + BLOCK <= m.len() {
            let e: f64 = m[pos..pos + BLOCK].iter().map(|&x| (x as f64) * (x as f64)).sum();
            let rms = (e / BLOCK as f64).sqrt();
            if rms > 5e-4 {
                blks.push((e, pos));
            }
            pos += BLOCK;
        }
        if blks.is_empty() && m.len() >= 2048 {
            blks.push((1.0, 0));
        }
        blks.sort_by(|a, b| b.0.total_cmp(&a.0));
        blks.truncate(4);
        blks.into_iter().map(|(_, p)| p).collect()
    });

    // FFT cross-correlation over active blocks of `inner`, searching lags in `[-MAX_LAG, +MAX_LAG]`.
    // Returns `(lag, corr, gain, peak_to_rms)` where `outer[i] ≈ gain * inner[i - lag]`.
    let find_lag_and_corr = |outer: &[f32], inner: &[f32], inner_blocks: &[usize]| -> (i32, f32, f32, f32) {
        let n = outer.len().min(inner.len());
        if n < 2048 || inner_blocks.is_empty() {
            return (0, 0.0, 0.0, 0.0);
        }
        let max_lag = MAX_LAG.min(n.saturating_sub(512) / 2);
        let mut acc_corr = vec![0.0f64; 2 * max_lag + 1];
        let mut x = vec![(0.0f32, 0.0f32); FFT_N];
        let mut y = vec![(0.0f32, 0.0f32); FFT_N];

        for &from in inner_blocks {
            if stop.load(Ordering::Relaxed) {
                return (0, 0.0, 0.0, 0.0);
            }
            let blk_len = BLOCK.min(n.saturating_sub(from));
            if blk_len < 1024 {
                continue;
            }
            for j in 0..FFT_N {
                let oi = from as isize + j as isize - max_lag as isize;
                let ov = if oi >= 0 && (oi as usize) < n { outer[oi as usize] } else { 0.0 };
                let iv = if j < blk_len { inner[from + j] } else { 0.0 };
                x[j] = (ov, iv);
            }
            fft.run(&mut x);
            for k in 0..FFT_N {
                let p = x[k];
                let q = x[(FFT_N - k) % FFT_N];
                let fo = ((p.0 + q.0) * 0.5, (p.1 - q.1) * 0.5);
                let fi = ((p.1 + q.1) * 0.5, (q.0 - p.0) * 0.5);
                // Fo * conj(Fi)
                y[k] = (fo.0 * fi.0 + fo.1 * fi.1, fo.1 * fi.0 - fo.0 * fi.1);
            }
            fft.back(&mut y);
            for d in 0..=(2 * max_lag) {
                acc_corr[d] += y[d].0 as f64;
            }
        }

        let mut best_d = max_lag;
        let mut best_v = f64::NEG_INFINITY;
        let mut sum_sq = 0.0f64;
        for (d, &v) in acc_corr.iter().enumerate() {
            sum_sq += v * v;
            if v > best_v {
                best_v = v;
                best_d = d;
            }
        }
        let rms_c = (sum_sq / acc_corr.len().max(1) as f64).sqrt();
        let psr = if rms_c > 1e-18 { (best_v.max(0.0) / rms_c) as f32 } else { 0.0 };
        let lag = best_d as i32 - max_lag as i32;

        // Measure exact time-domain normalized correlation & least-squares gain at `lag` on active blocks of `inner`
        let (mut dot, mut eo, mut ei) = (0.0f64, 0.0f64, 0.0f64);
        for &from in inner_blocks {
            let blk_len = BLOCK.min(n.saturating_sub(from));
            for j in 0..blk_len {
                let ii = from + j;
                let oi = ii as isize + lag as isize;
                if oi >= 0 && (oi as usize) < n {
                    let o = outer[oi as usize] as f64;
                    let iv = inner[ii] as f64;
                    dot += o * iv;
                    eo += o * o;
                    ei += iv * iv;
                }
            }
        }
        let corr = (dot / ((eo * ei).sqrt() + 1e-18)) as f32;
        let gain = (dot / (ei + 1e-18)) as f32;
        (lag, corr, gain, psr)
    };

    // 1. Check exact duplicates first (e.g. `All Mixed` == `Games` or `Mic` when other tracks are silent)
    for idx_a in 0..active.len() {
        for idx_b in (idx_a + 1)..active.len() {
            let a = active[idx_a];
            let b = active[idx_b];
            if info.same[a] != a || info.same[b] != b {
                continue;
            }
            let (ma, mb) = (monos[a].as_ref().unwrap(), monos[b].as_ref().unwrap());
            let (lag, corr, gain, psr) = find_lag_and_corr(ma, mb, &active_blocks[b]);
            if corr > 0.94 && psr > 5.0 && (0.85..=1.18).contains(&gain) {
                let n = ma.len().min(mb.len());
                let (mut diff_e, mut ref_e) = (0.0f64, 0.0f64);
                for &from in &active_blocks[b] {
                    let blk_len = BLOCK.min(n.saturating_sub(from));
                    for j in 0..blk_len {
                        let bi = from + j;
                        let ai = bi as isize + lag as isize;
                        if ai >= 0 && (ai as usize) < n {
                            let o = ma[ai as usize] as f64;
                            let x = mb[bi] as f64 * (gain as f64);
                            diff_e += (o - x) * (o - x);
                            ref_e += o * o;
                        }
                    }
                }
                if (diff_e / (ref_e + 1e-18)).sqrt() < 0.18 {
                    let a_mix = is_mix_track_name(&part_names[a]);
                    let b_mix = is_mix_track_name(&part_names[b]);
                    // Always mark the master-mix-named track redundant (never an isolated Mic/Games/Discord track!),
                    // otherwise prefer marking the delayed monitor track (`lag > 0`) redundant.
                    let drop_a = if a_mix != b_mix { a_mix } else { lag > 0 };
                    if drop_a {
                        info.same[a] = b;
                        info.redundant_mix[a] = true;
                        info.only_mix[a] = true;
                    } else {
                        info.same[b] = a;
                        info.redundant_mix[b] = true;
                        info.only_mix[b] = true;
                    }
                }
            }
        }
    }

    // 2. Check if any remaining track `o` is a master/monitor mix containing other isolated tracks
    //    (e.g. OBS/GSR `All Mixed` = `Games` [+1209] + `Discord` [+1213] + `Mic` [-4], or PipeWire `System Audio`).
    for &o in &active {
        if info.redundant_mix[o] {
            continue;
        }
        let mo = monos[o].as_ref().unwrap();
        let mut children: Vec<(usize, i32, f32)> = Vec::new();
        for &c in &active {
            if c == o || info.redundant_mix[c] {
                continue;
            }
            let mc = monos[c].as_ref().unwrap();
            let (lag, corr, gain, psr) = find_lag_and_corr(mo, mc, &active_blocks[c]);
            // Sharp FFT peak (psr > 5.0) + positive correlation + near-unity gain rules out false positives
            // while reliably detecting voice tracks even when overlapped with loud game audio.
            if corr > 0.22 && psr > 5.0 && (0.55..=1.45).contains(&gain) {
                children.push((c, lag, gain));
            }
        }
        if children.len() >= 2 {
            let n = children
                .iter()
                .map(|&(c, _, _)| monos[c].as_ref().unwrap().len())
                .fold(mo.len(), usize::min);
            if n > 2048 {
                let (mut diff_e, mut ref_e) = (0.0f64, 0.0f64);
                for &from in &active_blocks[o] {
                    let blk_len = BLOCK.min(n.saturating_sub(from));
                    for j in 0..blk_len {
                        let oi = from + j;
                        let mut sum = 0.0f64;
                        let mut valid = true;
                        for &(c, lag, _) in &children {
                            let ci = oi as isize - lag as isize;
                            if ci < 0 || (ci as usize) >= n {
                                valid = false;
                                break;
                            }
                            sum += monos[c].as_ref().unwrap()[ci as usize] as f64;
                        }
                        if !valid {
                            continue;
                        }
                        let o_val = mo[oi] as f64;
                        let d = o_val - sum;
                        diff_e += d * d;
                        ref_e += o_val * o_val;
                    }
                }
                let residual = (diff_e / (ref_e + 1e-18)).sqrt();
                if residual < 0.25 {
                    info.only_mix[o] = true;
                    info.redundant_mix[o] = true;
                } else {
                    // Superset monitor: contains >=2 sub-tracks PLUS extra un-isolated audio.
                    // Mark redundant so custom slider sums NEVER comb-filter, and record superset for default playback.
                    info.redundant_mix[o] = true;
                    if info.superset_mix.is_none() {
                        info.superset_mix = Some(o);
                        for &a in &active {
                            if a != o && !info.redundant_mix[a] && !children.iter().any(|&(c, _, _)| c == a) {
                                info.superset_uncontained[a] = true;
                            }
                        }
                    }
                }
            }
        }
    }

    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pan_af_linear_unnormalized_sum_and_silence() {
        assert_eq!(build_pan_af(&[]), "@mix:lavfi=[pan=stereo|c0=0.0*c0|c1=0.0*c1]");
        assert_eq!(
            build_pan_af(&[(5, 1.0)]),
            "@mix:lavfi=[pan=stereo|c0=1.0000*c10|c1=1.0000*c11]"
        );
        assert_eq!(
            build_pan_af(&[(1, 0.5), (3, 1.5)]),
            format!("@mix:lavfi=[pan=stereo|c0=0.5000*c2+1.5000*c6|c1=0.5000*c3+1.5000*c7,{SOFT_LIMITER}]")
        );
    }

    #[test]
    fn obs_all_mixed_large_lag_and_sparse_voice_detected_without_comb_filter() {
        // Reproduces real OBS / GPU Screen Recorder 5-track MKV layout:
        //   Track 0 ("All Mixed") = Games (+25.2ms lag = 1210 samples) + Discord (+25.2ms, speaks only after 2s) + Mic (0ms)
        //   Track 1 ("Games"), Track 2 ("Discord"), Track 3 ("Media" silent), Track 4 ("Mic")
        // Previously ±1024 lag search missed +1210 samples -> comb-filtered & muffled voices!
        let dir = std::env::temp_dir().join(format!("quantize-obs-lag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("obs_large_lag.mkv");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=4",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=48000:duration=4:seed=101:amplitude=0.25",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=48000:duration=4:seed=202:amplitude=0.35",
                "-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=4",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=48000:duration=4:seed=404:amplitude=0.25",
                "-filter_complex",
                "[1:a]aformat=channel_layouts=stereo,asplit=2[g0][g1];\
                 [2:a]aformat=channel_layouts=stereo,volume='if(gt(t,2.0),1,0)':eval=frame,asplit=2[d0][d1];\
                 [3:a]aformat=channel_layouts=stereo[med];\
                 [4:a]aformat=channel_layouts=stereo,asplit=2[m0][m1];\
                 [g0]adelay=25.208|25.208[gd];\
                 [d0]adelay=25.208|25.208[dd];\
                 [gd][dd][m0]amix=inputs=3:normalize=0[all]",
                "-map", "0:v",
                "-map", "[all]",
                "-map", "[g1]",
                "-map", "[d1]",
                "-map", "[med]",
                "-map", "[m1]",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "libopus", "-b:a", "192k",
                "-metadata:s:a:0", "title=All Mixed",
                "-metadata:s:a:1", "title=Games",
                "-metadata:s:a:2", "title=Discord",
                "-metadata:s:a:3", "title=Media",
                "-metadata:s:a:4", "title=Mic",
            ])
            .arg(&clip)
            .status()
            .expect("ffmpeg required");
        assert!(st.success(), "ffmpeg failed creating OBS large-lag MKV");

        let mut pl = Player::open(&clip, 0.0).expect("Player::open failed");
        assert_eq!(pl.track_count, 5);
        // Immediately on open (before background thread even finishes), "All Mixed" must be excluded
        assert!(pl.part_redundant_mix[0], "All Mixed must be excluded immediately on open");
        assert!(!pl.last_af.contains("*c0"), "initial_af comb-filtered All Mixed: {}", pl.last_af);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !pl.overlap_applied && Instant::now() < deadline {
            pl.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pl.overlap_applied, "background FFT overlap detector did not complete");
        assert!(pl.part_redundant_mix[0], "FFT detector must mark All Mixed (lag 1210) redundant");
        assert!(!pl.part_redundant_mix[1] && !pl.part_redundant_mix[2] && !pl.part_redundant_mix[4]);
        let af = pl.compute_af_string();
        assert!(!af.contains("*c0"), "All Mixed leaked into active mix: {af}");
        assert!(af.contains("1.0000*c2") && af.contains("1.0000*c4") && af.contains("1.0000*c8"), "isolated tracks missing from mix: {af}");

        drop(pl);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multitrack_solo_mute_and_redundant_mix_routing() {
        // Synthesize a 4-track MP4 where Track 0 = Track 1 (440 Hz) + Track 2 (660 Hz) delayed by 256 samples (5.33 ms),
        // and Track 3 = independent 880 Hz tone. Verify our overlap detector marks Track 0 redundant and solo/mute work!
        let dir = std::env::temp_dir().join(format!("quantize-mpv-mix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("six_track_overlap.mp4");
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=2",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=48000:duration=2:seed=11:amplitude=0.3",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=48000:duration=2:seed=22:amplitude=0.3",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:sample_rate=48000:duration=2:seed=33:amplitude=0.3",
                "-filter_complex",
                "[1:a]aformat=channel_layouts=stereo,asplit=2[g0][g1];\
                 [2:a]aformat=channel_layouts=stereo,asplit=2[v0][v1];\
                 [3:a]aformat=channel_layouts=stereo[m0];\
                 [g0][v0]amix=inputs=2:normalize=0,adelay=5.333|5.333[sys]",
                "-map", "0:v",
                "-map", "[sys]",
                "-map", "[g1]",
                "-map", "[v1]",
                "-map", "[m0]",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "256k",
            ])
            .arg(&clip)
            .status()
            .expect("ffmpeg required");
        assert!(st.success(), "ffmpeg failed creating multi-track clip");

        let mut pl = Player::open(&clip, 0.0).expect("Player::open failed");
        assert_eq!(pl.track_count, 4);

        // Wait up to 2s for fast background overlap detector (~25ms)
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pl.overlap_applied && Instant::now() < deadline {
            pl.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pl.overlap_applied, "background overlap detector did not complete");
        assert!(pl.part_redundant_mix[0], "expected Track 0 (delayed sum of Track 1+2) to be detected as redundant mix");
        assert!(!pl.part_redundant_mix[1] && !pl.part_redundant_mix[2] && !pl.part_redundant_mix[3]);

        // Muting Track 2 must exclude Track 0 (redundant mix) and mix ONLY Track 1 (*c2/*c3) + Track 3 (*c6/*c7)!
        pl.set_track_mute(2, true);
        let af_muted = pl.compute_af_string();
        assert!(af_muted.contains("1.0000*c2") && af_muted.contains("1.0000*c6"), "unexpected af: {af_muted}");
        assert!(!af_muted.contains("*c0") && !af_muted.contains("*c4"), "redundant or muted track leaked into mix: {af_muted}");

        // Soloing Track 0 explicitly MUST play ONLY Track 0 (c0/c1)!
        pl.toggle_part_solo(0);
        let af_solo0 = pl.compute_af_string();
        assert_eq!(af_solo0, "@mix:lavfi=[pan=stereo|c0=1.0000*c0|c1=1.0000*c1]");

        // Soloing Track 2 explicitly MUST unmute/play ONLY Track 2 (c4/c5)!
        pl.toggle_part_solo(2);
        let af_solo2 = pl.compute_af_string();
        assert_eq!(af_solo2, "@mix:lavfi=[pan=stereo|c0=1.0000*c4|c1=1.0000*c5]");

        drop(pl);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
