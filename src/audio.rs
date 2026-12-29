//! Multi-track PipeWire audio capture (48 kHz stereo) + 320 kbps AAC-LC encoding.
//!
//! Track 1 ("Quantize"): Full mix (game + voice + mic at `mic_volume` 0-200%) for universal playback.
//! Alternate tracks ("Game", "Voice", "Microphone"): Emitted whenever >=2 individual tracks
//! contain non-silent audio. Voice chat gets its own track automatically while "Sound device" is "Same as system".
//!
//! Sync rule: Timestamp-anchored to `CLOCK_MONOTONIC` relative to video frame 0.
//! Silent gaps stay silent (zero A/V drift across silence or hotplug).

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const RATE: i64 = 48000;
/// Samples in one AAC frame.
pub const FRAME: i64 = 1024;
pub const AAC_DELAY: i64 = 0;
/// Below ~256 kbps FFmpeg's AAC encoder cuts the treble (17 kHz at 160 kbps). Silence costs nothing (`SILENT_FRAME`).
pub const AAC_BITRATE: u32 = 320_000;
/// One AAC-LC stereo frame that decodes to silence.
pub const SILENT_FRAME: [u8; 9] = [0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80];
const SILENT_BEFORE_SKIP: u32 = 4;

pub const MAX_PARTS: usize = 6;
pub const PARTS: [&str; 3] = ["Game", "Voice", "Microphone"];

#[repr(C)]
struct OcAacOpaque {
    _private: [u8; 0],
}
#[repr(C)]
struct OcAudioCapOpaque {
    _private: [u8; 0],
}

type OcAacCb = extern "C" fn(data: *const u8, size: c_int, userdata: *mut c_void);
type OcDevCb = extern "C" fn(id: *const c_char, desc: *const c_char, userdata: *mut c_void);
type OcAudioPktCb = extern "C" fn(lane: c_int, stream_id: u32, ts_ns: i64, pcm: *const i16, frames: c_int, userdata: *mut c_void);

extern "C" {
    fn oc_aac_open(bitrate: u32) -> *mut OcAacOpaque;
    fn oc_aac_encode(a: *mut OcAacOpaque, pcm: *const i16, samples: c_int, cb: OcAacCb, userdata: *mut c_void) -> c_int;
    fn oc_aac_close(a: *mut OcAacOpaque);

    fn oc_audio_list_devices(want_mic: c_int, cb: OcDevCb, userdata: *mut c_void);
    fn oc_audio_open(
        want_desktop: c_int,
        desktop_dev: *const c_char,
        want_mic: c_int,
        mic_dev: *const c_char,
        cb: OcAudioPktCb,
        userdata: *mut c_void,
    ) -> *mut OcAudioCapOpaque;
    fn oc_audio_open_custom(
        n_tracks: c_int,
        specs: *const *const c_char,
        cb: OcAudioPktCb,
        userdata: *mut c_void,
    ) -> *mut OcAudioCapOpaque;
    fn oc_audio_has_voice(cap: *mut OcAudioCapOpaque) -> c_int;
    fn oc_audio_has_game_sep(cap: *mut OcAudioCapOpaque) -> c_int;
    fn oc_audio_in_mix(cap: *mut OcAudioCapOpaque, track: c_int, stream_id: u32) -> c_int;
    fn oc_audio_close(cap: *mut OcAudioCapOpaque);
}

/// The last seconds of AAC frames. Frame k has the number `first + position`.
pub struct AudioRing {
    frames: VecDeque<Arc<[u8]>>,
    pub first: u64,
    max: usize,
}

impl AudioRing {
    pub fn twin(&self, same: bool) -> AudioRing {
        let silent: Arc<[u8]> = Arc::from(&SILENT_FRAME[..]);
        let frames = if same { self.frames.clone() } else { self.frames.iter().map(|_| silent.clone()).collect() };
        AudioRing { frames, first: self.first, max: self.max }
    }

    pub fn fill(&mut self, end: u64) {
        while self.end() < end {
            self.push(Arc::from(&SILENT_FRAME[..]));
        }
    }

    pub fn push(&mut self, f: Arc<[u8]>) {
        self.frames.push_back(f);
        if self.frames.len() > self.max {
            self.frames.pop_front();
            self.first += 1;
        }
    }

    pub fn end(&self) -> u64 {
        self.first + self.frames.len() as u64
    }

    pub fn range(&self, from: u64, to: u64) -> (u64, Vec<Arc<[u8]>>) {
        let a = from.max(self.first);
        let b = to.min(self.end());
        if b <= a {
            return (a, Vec::new());
        }
        (a, self.frames.range((a - self.first) as usize..(b - self.first) as usize).cloned().collect())
    }

    pub fn bytes(&self) -> usize {
        self.frames.iter().map(|f| f.len()).sum()
    }
}

pub struct AudioShared {
    pub rings: Mutex<Vec<AudioRing>>,
    pub track_names: Mutex<Vec<String>>,
    pub custom_mode: AtomicBool,
    pub quit: AtomicBool,
    pub resyncs: AtomicU32,
    pub late: AtomicU32,
    pub opens: AtomicU32,
    waker: Mutex<Option<std::thread::Thread>>,
    pub devices: Mutex<[String; 2]>,
    mic_volume: Arc<AtomicU32>,
}

impl AudioShared {
    pub fn new(seconds: u32, mic_volume: Arc<AtomicU32>) -> Arc<Self> {
        Arc::new(AudioShared {
            rings: Mutex::new(vec![AudioRing {
                frames: VecDeque::new(),
                first: 0,
                max: (seconds as i64 * RATE / FRAME + 2) as usize,
            }]),
            track_names: Mutex::new(vec!["Full Mix".into(), "Game".into(), "Voice".into(), "Microphone".into()]),
            custom_mode: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            resyncs: AtomicU32::new(0),
            late: AtomicU32::new(0),
            opens: AtomicU32::new(0),
            waker: Mutex::new(None),
            devices: Default::default(),
            mic_volume,
        })
    }

    pub fn wake(&self) {
        if let Some(t) = self.waker.lock().unwrap().as_ref() {
            t.unpark();
        }
    }
}

/// One second of the sound of one source, addressed by absolute sample position.
struct Lane {
    buf: Vec<i16>,
    sound_end: i64,
    flushed: i64,
    next: i64,
    floor: i64,
    /// Part of the Full Mix? Not if another track already has this sound.
    mixed: bool,
}

impl Lane {
    fn new(flushed: i64) -> Self {
        Lane { buf: vec![0; RATE as usize * 2], sound_end: 0, flushed, next: i64::MIN / 2, floor: 0, mixed: true }
    }

    fn packet(&mut self, at: i64, frames: i64, data: Option<&[i16]>, sh: &AudioShared) {
        if (at - self.next).abs() > RATE / 50 {
            self.next = at;
            sh.resyncs.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(d) = data {
            if !self.add(self.next, d) {
                sh.late.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.next += frames;
    }

    fn add(&mut self, pos: i64, data: &[i16]) -> bool {
        let mut all = true;
        for (i, s) in data.chunks_exact(2).enumerate() {
            let p = pos + i as i64;
            if p < self.floor {
                continue;
            }
            if p < self.flushed || p >= self.flushed + RATE {
                all = false;
                continue;
            }
            if s[0] != 0 || s[1] != 0 {
                let idx = (p % RATE) as usize * 2;
                self.buf[idx] = s[0];
                self.buf[idx + 1] = s[1];
                self.sound_end = self.sound_end.max(p + 1);
            }
        }
        all
    }

    fn take(&mut self, out: &mut [i16]) -> bool {
        if self.sound_end <= self.flushed {
            self.flushed += FRAME;
            return false;
        }
        for i in 0..FRAME {
            let idx = ((self.flushed + i) % RATE) as usize * 2;
            for k in 0..2 {
                out[i as usize * 2 + k] = std::mem::take(&mut self.buf[idx + k]);
            }
        }
        self.flushed += FRAME;
        true
    }
}

pub struct Aac {
    raw: *mut OcAacOpaque,
}

unsafe impl Send for Aac {}

extern "C" fn aac_trampoline(data: *const u8, size: c_int, userdata: *mut c_void) {
    if data.is_null() || size <= 0 || userdata.is_null() {
        return;
    }
    unsafe {
        let cb = &mut *(userdata as *mut &mut dyn FnMut(&[u8]));
        cb(std::slice::from_raw_parts(data, size as usize));
    }
}

impl Aac {
    pub fn new() -> Result<Self, String> {
        Self::with(AAC_BITRATE)
    }

    pub fn with(bitrate: u32) -> Result<Self, String> {
        let raw = unsafe { oc_aac_open(bitrate) };
        if raw.is_null() {
            return Err("Failed to open FFmpeg AAC encoder".into());
        }
        Ok(Aac { raw })
    }

    pub fn encode(&mut self, pcm: &[i16], sink: &mut dyn FnMut(&[u8])) -> Result<(), String> {
        if pcm.len() != FRAME as usize * 2 {
            return Err("AAC encode expects 1024 stereo samples".into());
        }
        let mut obj: &mut dyn FnMut(&[u8]) = sink;
        let ud = &mut obj as *mut &mut dyn FnMut(&[u8]) as *mut c_void;
        let r = unsafe { oc_aac_encode(self.raw, pcm.as_ptr(), FRAME as c_int, aac_trampoline, ud) };
        if r == 0 { Ok(()) } else { Err(format!("AAC encode error {r}")) }
    }
}

impl Drop for Aac {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { oc_aac_close(self.raw) };
        }
    }
}

/// The encoder with the silence rule: silence costs no encoder work.
pub struct Coder {
    aac: Aac,
    silent: Arc<[u8]>,
    silent_run: u32,
}

impl Coder {
    pub fn new() -> Result<Self, String> {
        Ok(Coder { aac: Aac::new()?, silent: Arc::from(&SILENT_FRAME[..]), silent_run: 0 })
    }

    pub fn new_quiet() -> Result<Self, String> {
        Ok(Coder { silent_run: SILENT_BEFORE_SKIP, ..Self::new()? })
    }

    pub fn quiet(&self) -> bool {
        self.silent_run >= SILENT_BEFORE_SKIP
    }

    pub fn frame(&mut self, pcm: &mut [i16], sound: bool, out: &mut dyn FnMut(Arc<[u8]>)) -> Result<(), String> {
        if sound {
            self.silent_run = 0;
        } else if self.quiet() {
            out(self.silent.clone());
            return Ok(());
        } else {
            self.silent_run += 1;
            pcm.fill(0);
        }
        self.aac.encode(pcm, &mut |f| out(Arc::from(f)))
    }
}

fn mic_level(pcm: &mut [i16], percent: u32) -> bool {
    if percent != 100 {
        for x in pcm.iter_mut() {
            *x = (crate::cut::louder(*x as f32 / 32768.0, percent as f32 / 100.0) * 32767.0) as i16;
        }
    }
    percent > 0
}

extern "C" fn dev_trampoline(id: *const c_char, desc: *const c_char, userdata: *mut c_void) {
    if id.is_null() || desc.is_null() || userdata.is_null() {
        return;
    }
    unsafe {
        let list = &mut *(userdata as *mut Vec<(String, String)>);
        let id_s = CStr::from_ptr(id).to_string_lossy().into_owned();
        let desc_s = CStr::from_ptr(desc).to_string_lossy().into_owned();
        if !list.iter().any(|x| x.0 == id_s) {
            list.push((id_s, desc_s));
        }
    }
}

/// Live PipeWire audio devices: `(node.name, description)`. `mic = true` lists Sources; `false` lists Sinks.
pub fn devices(mic: bool) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    unsafe {
        oc_audio_list_devices(mic as c_int, dev_trampoline, &mut out as *mut Vec<(String, String)> as *mut c_void);
    }
    out
}

#[derive(Default)]
struct Inbox {
    packets: Vec<(usize, u32, i64, i64, Vec<i16>)>,
}

extern "C" fn audio_pkt_cb(lane: c_int, stream_id: u32, ts_ns: i64, pcm: *const i16, frames: c_int, userdata: *mut c_void) {
    if pcm.is_null() || frames <= 0 || userdata.is_null() || !(0..MAX_PARTS as c_int).contains(&lane) {
        return;
    }
    unsafe {
        let inbox = &*(userdata as *const Mutex<Inbox>);
        let slice = std::slice::from_raw_parts(pcm, frames as usize * 2);
        // Filter pure digital silence cheaply
        let silent = !slice.iter().any(|&x| x.unsigned_abs() > 1);
        // The other side only swaps the list, so this never waits long. A dropped packet would shift the track.
        if let Ok(mut guard) = inbox.lock() {
            if guard.packets.len() < 1024 {
                guard.packets.push((lane as usize, stream_id, ts_ns, frames as i64, if silent { vec![] } else { slice.to_vec() }));
            }
        }
    }
}

/// The next frame of all lanes of a track in `out`, and what of it belongs to the Full Mix added to `mix`.
fn take_for_mix(lanes: &mut HashMap<u32, Lane>, out: &mut [i16], mix: &mut [i32], tmp: &mut [i16], mic: Option<u32>) -> (bool, bool) {
    let mut acc = [0i32; FRAME as usize * 2];
    let (mut any, mut mixed) = (false, false);
    for lane in lanes.values_mut() {
        if !lane.take(tmp) || mic.is_some_and(|v| !mic_level(tmp, v)) {
            continue;
        }
        any = true;
        for (d, &s) in acc.iter_mut().zip(tmp.iter()) {
            *d += s as i32;
        }
        if lane.mixed {
            mixed = true;
            for (d, &s) in mix.iter_mut().zip(tmp.iter()) {
                *d += s as i32;
            }
        }
    }
    for (d, &s) in out.iter_mut().zip(acc.iter()) {
        *d = s.clamp(-32768, 32767) as i16;
    }
    (any, mixed)
}

fn take_and_mix(lanes: &mut HashMap<u32, Lane>, out: &mut [i16], tmp: &mut [i16]) -> bool {
    out.fill(0);
    let mut acc = [0i32; FRAME as usize * 2];
    let mut any = false;
    for lane in lanes.values_mut() {
        if lane.take(tmp) {
            any = true;
            for (d, &s) in acc.iter_mut().zip(tmp.iter()) {
                *d += s as i32;
            }
        }
    }
    if any {
        for (d, &s) in out.iter_mut().zip(acc.iter()) {
            *d = s.clamp(-32768, 32767) as i16;
        }
    }
    any
}

/// The PipeWire audio thread. `start_ns` is the `CLOCK_MONOTONIC` timestamp of video frame 0.
pub fn run(sh: Arc<AudioShared>, start_ns: i64, desktop: Option<&str>, mic: Option<&str>) -> Result<(), String> {
    *sh.waker.lock().unwrap() = Some(std::thread::current());
    let mut coder = Coder::new()?;

    let inbox = Box::new(Mutex::new(Inbox::default()));
    let inbox_ptr = &*inbox as *const Mutex<Inbox> as *mut c_void;

    let d_cstr = desktop.and_then(|s| CString::new(s).ok());
    let m_cstr = mic.and_then(|s| CString::new(s).ok());
    let cap = unsafe {
        oc_audio_open(
            desktop.is_some() as c_int,
            d_cstr.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            mic.is_some() as c_int,
            m_cstr.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            audio_pkt_cb,
            inbox_ptr,
        )
    };
    if cap.is_null() {
        return Err("Failed to open PipeWire audio capture".into());
    }
    sh.opens.fetch_add(1, Ordering::Relaxed);
    {
        let mut devs = sh.devices.lock().unwrap();
        devs[0] = desktop.map(|d| if d.is_empty() { "Same as system".into() } else { d.into() }).unwrap_or_default();
        devs[1] = mic.map(|m| if m.is_empty() { "Same as system".into() } else { m.into() }).unwrap_or_default();
    }

    let flushed = {
        let mut r = sh.rings.lock().unwrap();
        let end = r.iter().map(|r| r.end()).max().unwrap_or(0);
        r.iter_mut().for_each(|r| r.fill(end));
        end as i64 * FRAME
    };
    let mut desktop_lane = Lane::new(flushed);
    let mut mic_lane = Lane::new(flushed);
    let mut voice_lanes: HashMap<u32, Lane> = HashMap::new();
    let mut game_lanes: HashMap<u32, Lane> = HashMap::new();
    let mut coders: Vec<Coder> = vec![];
    let mut split = sh.rings.lock().unwrap().len() > 1;
    let mut pcm = [0i16; FRAME as usize * 2];
    let mut desktop_pcm = [0i16; FRAME as usize * 2];
    let mut sep_game_pcm = [0i16; FRAME as usize * 2];
    let mut voice_pcm = [0i16; FRAME as usize * 2];
    let mut mic_pcm = [0i16; FRAME as usize * 2];
    let mut tmp_pcm = [0i16; FRAME as usize * 2];

    let to_pos = move |ts_ns: i64| ((ts_ns - start_ns) as i128 * RATE as i128 / 1_000_000_000i128) as i64;
    let margin = RATE * 120 / 1000;

    while !sh.quit.load(Ordering::Relaxed) {
        std::thread::park_timeout(Duration::from_millis(100));

        let cur_flushed = desktop_lane.flushed;
        let pkts = std::mem::take(&mut inbox.lock().unwrap().packets);
        for (lane, sid, ts, frames, data) in pkts {
            let opt = (!data.is_empty()).then_some(data.as_slice());
            let pos = to_pos(ts);
            match lane {
                0 => desktop_lane.packet(pos, frames, opt, &sh),
                1 => voice_lanes.entry(sid).or_insert_with(|| Lane::new(cur_flushed)).packet(pos, frames, opt, &sh),
                2 => mic_lane.packet(pos, frames, opt, &sh),
                3 => game_lanes.entry(sid).or_insert_with(|| Lane::new(cur_flushed)).packet(pos, frames, opt, &sh),
                _ => {}
            }
        }

        let has_voice_cap = unsafe { oc_audio_has_voice(cap) != 0 };
        let has_game_cap = unsafe { oc_audio_has_game_sep(cap) != 0 };
        let need_split = (desktop.is_some() && mic.is_some()) || has_voice_cap;
        if need_split && !split {
            split = true;
            let mut r = sh.rings.lock().unwrap();
            if r.len() == 1 {
                let parts = [r[0].twin(true), r[0].twin(false), r[0].twin(false)];
                r.extend(parts);
            }
        }
        if split && coders.is_empty() {
            coders = (0..3).map(|_| Coder::new_quiet()).collect::<Result<Vec<_>, _>>()?;
        }

        let ready = to_pos(crate::recorder::mono_ns()) - margin;
        while desktop_lane.flushed + FRAME <= ready {
            let has_desktop = desktop_lane.take(&mut desktop_pcm);
            let has_voice_audio = take_and_mix(&mut voice_lanes, &mut voice_pcm, &mut tmp_pcm);
            let has_sep_game = take_and_mix(&mut game_lanes, &mut sep_game_pcm, &mut tmp_pcm);
            let mut has_mic = mic_lane.take(&mut mic_pcm);
            if has_mic {
                has_mic = mic_level(&mut mic_pcm, sh.mic_volume.load(Ordering::Relaxed));
            }

            // Clean zero-bleed Game track:
            // When voice chat separation is active on "Same as system", non-voice streams are captured
            // directly into `game_lanes` so Voice never bleeds into Game (zero subtraction echo).
            let (game_from_sep, has_game) = if has_voice_cap && has_game_cap {
                (true, has_sep_game)
            } else if has_voice_cap {
                // Only voice streams are active on desktop; fall back to desktop monitor if voice is silent
                if has_desktop && !has_voice_audio {
                    (false, true)
                } else {
                    sep_game_pcm.fill(0);
                    (true, false)
                }
            } else {
                (false, has_desktop)
            };

            // Track 1 ("Quantize"): full mix matching the sum of all active tracks
            let use_parts_mix = has_voice_cap && (has_game || has_voice_audio);
            let mix_has = if use_parts_mix {
                has_game || has_voice_audio || has_mic
            } else {
                has_desktop || has_mic
            };
            if mix_has {
                let game_slice = if game_from_sep { &sep_game_pcm } else { &desktop_pcm };
                for i in 0..pcm.len() {
                    let s = if use_parts_mix {
                        (if has_game { game_slice[i] as i32 } else { 0 })
                            + (if has_voice_audio { voice_pcm[i] as i32 } else { 0 })
                            + (if has_mic { mic_pcm[i] as i32 } else { 0 })
                    } else {
                        (if has_desktop { desktop_pcm[i] as i32 } else { 0 })
                            + (if has_mic { mic_pcm[i] as i32 } else { 0 })
                    };
                    pcm[i] = s.clamp(-32768, 32767) as i16;
                }
            }

            let mut rings = sh.rings.lock().unwrap();
            coder.frame(&mut pcm, mix_has, &mut |f| rings[0].push(f))?;
            if split && rings.len() >= 4 {
                let game_mut = if game_from_sep { &mut sep_game_pcm } else { &mut desktop_pcm };
                coders[0].frame(game_mut, has_game, &mut |f| rings[1].push(f))?;
                coders[1].frame(&mut voice_pcm, has_voice_audio, &mut |f| rings[2].push(f))?;
                coders[2].frame(&mut mic_pcm, has_mic, &mut |f| rings[3].push(f))?;
            }
        }

        // Prune long-silent per-app lanes (>5 s idle) so closed apps never linger
        let stale = desktop_lane.flushed - RATE * 5;
        voice_lanes.retain(|_, l| l.sound_end > stale || l.next > stale);
        game_lanes.retain(|_, l| l.sound_end > stale || l.next > stale);
    }

    unsafe { oc_audio_close(cap) };
    Ok(())
}

/// Resolve a friendly MP4 track name for a custom track device spec.
pub fn spec_label(spec: &str, sinks: &[(String, String)], mics: &[(String, String)], idx: usize) -> String {
    if spec.is_empty() {
        "System Audio".into()
    } else if spec == "auto:voice" {
        "Voice".into()
    } else if let Some(dev) = spec.strip_prefix("mic:") {
        if dev.is_empty() {
            "Microphone".into()
        } else {
            mics.iter().find(|d| d.0 == dev).map_or_else(|| dev.to_string(), |d| d.1.clone())
        }
    } else {
        let dev = spec.strip_prefix("sink:").unwrap_or(spec);
        sinks.iter().find(|d| d.0 == dev).map_or_else(
            || if dev.is_empty() { format!("Track {}", idx + 1) } else { dev.to_string() },
            |d| d.1.clone(),
        )
    }
}

/// Custom multi-track PipeWire audio thread (1..=6 user-assigned tracks).
pub fn run_custom(sh: Arc<AudioShared>, start_ns: i64, specs: &[String]) -> Result<(), String> {
    let n = specs.len().clamp(1, MAX_PARTS);
    *sh.waker.lock().unwrap() = Some(std::thread::current());
    sh.custom_mode.store(true, Ordering::Relaxed);

    let sinks = devices(false);
    let mics = devices(true);
    let mut names = vec![if n == 1 { spec_label(&specs[0], &sinks, &mics, 0) } else { "Full Mix".to_string() }];
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (i, sp) in specs.iter().take(n).enumerate() {
        let base = spec_label(sp, &sinks, &mics, i);
        let cnt = seen.entry(base.clone()).or_insert(0);
        *cnt += 1;
        let uniq = if *cnt == 1 { base } else { format!("{base} {}", *cnt) };
        names.push(uniq);
    }
    *sh.track_names.lock().unwrap() = names.clone();

    let mut coder = Coder::new()?;
    let mut coders: Vec<Coder> = if n >= 2 {
        (0..n).map(|_| Coder::new_quiet()).collect::<Result<Vec<_>, _>>()?
    } else {
        vec![]
    };

    let inbox = Box::new(Mutex::new(Inbox::default()));
    let inbox_ptr = &*inbox as *const Mutex<Inbox> as *mut c_void;
    let c_specs: Vec<CString> = specs.iter().take(n).map(|s| CString::new(s.as_str()).unwrap_or_default()).collect();
    let ptrs: Vec<*const c_char> = c_specs.iter().map(|c| c.as_ptr()).collect();

    let cap = unsafe { oc_audio_open_custom(n as c_int, ptrs.as_ptr(), audio_pkt_cb, inbox_ptr) };
    if cap.is_null() {
        return Err("Failed to open custom PipeWire audio tracks".into());
    }
    sh.opens.fetch_add(1, Ordering::Relaxed);
    {
        let mut devs = sh.devices.lock().unwrap();
        devs[0] = format!("{n} custom tracks");
        devs[1] = names[1..].join(", ");
    }

    let flushed = {
        let mut r = sh.rings.lock().unwrap();
        let end = r.iter().map(|r| r.end()).max().unwrap_or(0);
        r.iter_mut().for_each(|r| r.fill(end));
        if n >= 2 {
            let need = n + 1;
            while r.len() < need {
                let twin = r[0].twin(false);
                r.push(twin);
            }
            r.truncate(need);
        }
        end as i64 * FRAME
    };

    let mut clock_flushed = flushed;
    let mut track_lanes: Vec<HashMap<u32, Lane>> = (0..n).map(|_| HashMap::new()).collect();
    let is_mic: Vec<bool> = specs.iter().take(n).map(|s| s.starts_with("mic:")).collect();
    let mut track_pcms = vec![[0i16; FRAME as usize * 2]; n];
    let mut tmp_pcm = [0i16; FRAME as usize * 2];
    let mut mix_pcm = [0i16; FRAME as usize * 2];

    let to_pos = move |ts_ns: i64| ((ts_ns - start_ns) as i128 * RATE as i128 / 1_000_000_000i128) as i64;
    let margin = RATE * 120 / 1000;

    while !sh.quit.load(Ordering::Relaxed) {
        std::thread::park_timeout(Duration::from_millis(100));

        let pkts = std::mem::take(&mut inbox.lock().unwrap().packets);
        for (lane, sid, ts, frames, data) in pkts {
            if lane < n {
                let opt = (!data.is_empty()).then_some(data.as_slice());
                track_lanes[lane]
                    .entry(sid)
                    .or_insert_with(|| Lane::new(clock_flushed))
                    .packet(to_pos(ts), frames, opt, &sh);
            }
        }

        if n >= 2 {
            for (t, lanes) in track_lanes.iter_mut().enumerate() {
                for (sid, lane) in lanes {
                    lane.mixed = unsafe { oc_audio_in_mix(cap, t as c_int, *sid) != 0 };
                }
            }
        }

        let ready = to_pos(crate::recorder::mono_ns()) - margin;
        while clock_flushed + FRAME <= ready {
            clock_flushed += FRAME;
            let mut has = [false; MAX_PARTS];
            let mic_vol = sh.mic_volume.load(Ordering::Relaxed);
            let mut mix_sum = [0i32; FRAME as usize * 2];
            let mut mix_has = false;
            for t in 0..n {
                let (any, mixed) = take_for_mix(&mut track_lanes[t], &mut track_pcms[t], &mut mix_sum, &mut tmp_pcm, is_mic[t].then_some(mic_vol));
                has[t] = any;
                mix_has |= mixed;
            }
            for (d, &s) in mix_pcm.iter_mut().zip(mix_sum.iter()) {
                *d = s.clamp(-32768, 32767) as i16;
            }

            let mut rings = sh.rings.lock().unwrap();
            coder.frame(&mut mix_pcm, mix_has, &mut |f| rings[0].push(f))?;
            if n >= 2 && rings.len() > n {
                for t in 0..n {
                    coders[t].frame(&mut track_pcms[t], has[t], &mut |f| rings[t + 1].push(f))?;
                }
            }
        }

        let stale = clock_flushed - RATE * 5;
        for map in &mut track_lanes {
            map.retain(|_, l| l.sound_end > stale || l.next > stale);
        }
    }

    unsafe { oc_audio_close(cap) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_encodes_and_skips_silence() {
        let mut c = Coder::new().unwrap();
        let mut frames = vec![];
        let mut pcm = [0i16; FRAME as usize * 2];
        for i in 0..FRAME as usize {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 12000.0) as i16;
            pcm[i * 2] = s;
            pcm[i * 2 + 1] = s;
        }
        // Encode 10 tone frames (note: FFmpeg AAC has 1 frame initial priming delay)
        for _ in 0..10 {
            c.frame(&mut pcm, true, &mut |f| frames.push(f)).unwrap();
        }
        assert!(frames.len() >= 8 && frames.iter().all(|f| f.len() > 20));
        // Now feed silence: after SILENT_BEFORE_SKIP frames it emits SILENT_FRAME directly
        let before = frames.len();
        for _ in 0..8 {
            c.frame(&mut pcm, false, &mut |f| frames.push(f)).unwrap();
        }
        assert!(c.quiet());
        assert_eq!(&frames[frames.len() - 1][..], &SILENT_FRAME[..]);
        assert!(frames.len() > before);
    }

    #[test]
    fn lane_timestamp_sync() {
        let sh = AudioShared::new(10, Arc::new(AtomicU32::new(100)));
        let mut lane = Lane::new(0);
        let tone = vec![1000i16; FRAME as usize * 2];
        // Put packet at sample position FRAME * 2 (2 frames of silence at start)
        lane.packet(FRAME * 2, FRAME, Some(&tone), &sh);
        let mut out = [0i16; FRAME as usize * 2];
        assert!(lane.take(&mut out) && out.iter().all(|&x| x == 0)); // frame 0: silent zeros
        assert!(lane.take(&mut out) && out.iter().all(|&x| x == 0)); // frame 1: silent zeros
        assert!(lane.take(&mut out) && out[0] == 1000);              // frame 2: tone!
        assert!(!lane.take(&mut out));                               // frame 3: silent elided!
    }

    #[test]
    fn a_copied_source_is_in_its_track_but_not_in_the_mix() {
        let sh = AudioShared::new(10, Arc::new(AtomicU32::new(100)));
        let mut lanes: HashMap<u32, Lane> = HashMap::new();
        for (id, level) in [(1u32, 1000i16), (2, 30)] {
            let mut l = Lane::new(0);
            l.mixed = id == 2;
            l.packet(0, FRAME, Some(&vec![level; FRAME as usize * 2]), &sh);
            lanes.insert(id, l);
        }
        let (mut out, mut tmp) = ([0i16; FRAME as usize * 2], [0i16; FRAME as usize * 2]);
        let mut mix = [5i32; FRAME as usize * 2];
        assert_eq!(take_for_mix(&mut lanes, &mut out, &mut mix, &mut tmp, None), (true, true));
        assert!(out.iter().all(|&x| x == 1030) && mix.iter().all(|&x| x == 35));
    }

    #[test]
    #[ignore]
    fn live_pipewire_custom_4_tracks() {
        let sinks = devices(false);
        let mics = devices(true);
        println!("PipeWire sinks ({}): {:?}", sinks.len(), sinks);
        println!("PipeWire mics  ({}): {:?}", mics.len(), mics);
        assert!(!sinks.is_empty(), "expected at least 1 PipeWire sink");
        let mut specs: Vec<String> = sinks.iter().take(3).map(|(id, _)| format!("sink:{id}")).collect();
        if let Some((mic_id, _)) = mics.first() {
            specs.push(format!("mic:{mic_id}"));
        } else {
            specs.push("mic:".into());
        }
        let n = specs.len();
        let sh = AudioShared::new(5, Arc::new(AtomicU32::new(100)));
        let sh2 = sh.clone();
        let specs2 = specs.clone();
        let start = crate::recorder::mono_ns();
        let h = std::thread::spawn(move || run_custom(sh2, start, &specs2));
        std::thread::sleep(Duration::from_millis(1200));
        sh.quit.store(true, Ordering::Relaxed);
        sh.wake();
        h.join().unwrap().expect("run_custom failed");

        let names = sh.track_names.lock().unwrap().clone();
        let rings = sh.rings.lock().unwrap();
        let late = sh.late.load(Ordering::Relaxed);
        let resyncs = sh.resyncs.load(Ordering::Relaxed);
        let opens = sh.opens.load(Ordering::Relaxed);
        println!("custom names={names:?} rings={} frames={} opens={opens} resyncs={resyncs} late={late}", rings.len(), rings[0].end());
        assert_eq!(opens, 1);
        assert_eq!(names.len(), n + 1);
        assert_eq!(rings.len(), n + 1);
        assert!(rings[0].end() >= 35, "expected ~50 AAC frames in 1.2s, got {}", rings[0].end());
        for (i, r) in rings.iter().enumerate() {
            assert!((r.end() as i64 - rings[0].end() as i64).abs() <= 2, "ring {i} frame count mismatch: {} vs {}", r.end(), rings[0].end());
        }
        assert_eq!(late, 0, "expected 0 late packets");
    }
}
