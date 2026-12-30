//! Screen capture: KDE Plasma Wayland via `org.freedesktop.portal.ScreenCast` + PipeWire DMA-BUF
//! (zero-copy with persistent `restore_token`), X11 XShm fallback, plus optional synthetic test source
//! (`QUANTIZE_TEST_SYNTHETIC=1`) for headless CI verification.

#![allow(dead_code)]

use crate::vk_convert::VkConverter;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, AtomicU32};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OcFrame {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub is_dmabuf: u32,
    pub n_planes: u32,
    pub fds: [i32; 4],
    pub strides: [u32; 4],
    pub offsets: [u32; 4],
    pub cpu_data: *const u8,
    pub cpu_stride: u32,
    pub swap_rb: u32,
}

impl Default for OcFrame {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            fourcc: 0,
            modifier: 0,
            is_dmabuf: 0,
            n_planes: 0,
            fds: [-1; 4],
            strides: [0; 4],
            offsets: [0; 4],
            cpu_data: std::ptr::null(),
            cpu_stride: 0,
            swap_rb: 0,
        }
    }
}

#[repr(C)]
pub struct OcCaptureOpaque {
    _private: [u8; 0],
}

extern "C" {
    fn oc_cap_open_wayland(
        fps: u32,
        restore_token: *const c_char,
        mods: *const u64,
        n_mods: usize,
        out_token: *mut c_char,
        out_token_cap: usize,
        beat: *mut u32,
        quit: *const bool,
        given_up: *mut c_int,
        err_buf: *mut c_char,
        err_cap: usize,
    ) -> *mut OcCaptureOpaque;
    fn oc_cap_open_x11(x: c_int, y: c_int, w: c_int, h: c_int, err_buf: *mut c_char, err_cap: usize) -> *mut OcCaptureOpaque;
    fn oc_cap_size(cap: *mut OcCaptureOpaque, w: *mut u32, h: *mut u32, is_dmabuf: *mut u32);
    fn oc_cap_is_lost(cap: *mut OcCaptureOpaque) -> c_int;
    fn oc_cap_grab(cap: *mut OcCaptureOpaque, wait_ms: u32, out: *mut OcFrame) -> c_int;
    fn oc_cap_release_frame(cap: *mut OcCaptureOpaque);
    fn oc_cap_close(cap: *mut OcCaptureOpaque);
}

pub fn output_size(src_w: u32, src_h: u32, max_h: u32) -> (u32, u32) {
    let (mut w, mut h) = if max_h > 0 && src_h > max_h {
        let w = ((src_w as u64 * max_h as u64) / src_h as u64) as u32;
        (w, max_h)
    } else {
        (src_w, src_h)
    };
    // H.264 NV12 requires even width & height
    w = (w & !1).max(2);
    h = (h & !1).max(2);
    (w, h)
}

pub struct Capture {
    raw: *mut OcCaptureOpaque,
    pub vk: Option<VkConverter>,
    pub target: String,
    pub src_w: u32,
    pub src_h: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub hz: f64,
    pub is_dmabuf: bool,
    pub lost_count: u32,
    pub shots: u32,
    pub direct: bool,
    pub elsewhere: bool,
    pub last_frame: OcFrame,
    pub has_frame: bool,
    /// Optional synthetic test source when QUANTIZE_TEST_SYNTHETIC=1 (headless verification)
    synthetic: Option<SyntheticSource>,
}

struct SyntheticSource {
    buf: Vec<u8>,
    w: u32,
    h: u32,
    tick: u32,
    still_after: u32,
}

impl SyntheticSource {
    fn new(w: u32, h: u32) -> Self {
        let still_after = std::env::var("QUANTIZE_TEST_STILL_AFTER")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(180);
        Self { buf: vec![0u8; (w * h * 4) as usize], w, h, tick: 0, still_after }
    }

    fn next(&mut self, wait_ms: u32) -> bool {
        self.tick += 1;
        if self.tick > self.still_after && self.tick < self.still_after + 180 {
            if wait_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(wait_ms.min(50) as u64));
            }
            return false; // Simulate still screen for P-skip verification!
        }
        let bar_x = ((self.tick * 11) % self.w) as usize;
        let stride = (self.w * 4) as usize;
        let r = ((self.tick * 3) & 0xff) as u8;
        let g = ((self.tick * 5) & 0xff) as u8;
        let b = ((self.tick * 7) & 0xff) as u8;
        for y in 0..self.h as usize {
            let row = &mut self.buf[y * stride..(y + 1) * stride];
            // Fast gradient + moving vertical bar
            let bg = ((y * 255) / self.h as usize) as u8;
            for chunk in row.chunks_exact_mut(4) {
                chunk[0] = bg;
                chunk[1] = g >> 2;
                chunk[2] = r >> 2;
                chunk[3] = 255;
            }
            for dx in 0..64 {
                let x = (bar_x + dx) % self.w as usize;
                let off = x * 4;
                row[off] = b;
                row[off + 1] = g;
                row[off + 2] = 255;
                row[off + 3] = 255;
            }
        }
        true
    }
}

unsafe impl Send for Capture {}

impl Capture {
    #[cfg(test)]
    pub fn dummy(w: u32, h: u32) -> Self {
        Capture {
            raw: std::ptr::null_mut(),
            vk: None,
            target: "test".into(),
            src_w: w,
            src_h: h,
            out_w: w,
            out_h: h,
            hz: 30.0,
            is_dmabuf: false,
            lost_count: 0,
            shots: 0,
            direct: false,
            elsewhere: false,
            last_frame: OcFrame::default(),
            has_frame: false,
            synthetic: None,
        }
    }

    /// This can wait for the user to pick a screen. It counts `beat` up while it does, and ends when `quit` is set.
    pub fn new(fps: u32, max_height: u32, use_shader: bool, screen: &str, beat: &AtomicU32, quit: &AtomicBool) -> Result<Self, String> {
        let screens = crate::screens::list();
        let chosen = screens
            .iter()
            .find(|s| !screen.is_empty() && (s.id == screen || s.name == screen))
            .or_else(|| screens.iter().find(|s| s.primary))
            .or_else(|| screens.first());

        let (def_w, def_h, hz, target) = match chosen {
            Some(s) => (s.w, s.h, s.hz as f64, s.name.clone()),
            None => (1920, 1080, 60.0, "Default".into()),
        };

        // Explicit synthetic test mode for headless verification without Portal dialog
        if std::env::var("QUANTIZE_TEST_SYNTHETIC").ok().as_deref() == Some("1") {
            let (out_w, out_h) = output_size(def_w, def_h, max_height);
            let vk = if use_shader { VkConverter::new(out_w, out_h).ok() } else { None };
            return Ok(Capture {
                raw: std::ptr::null_mut(),
                vk,
                target: format!("{target} (synthetic)"),
                src_w: def_w,
                src_h: def_h,
                out_w,
                out_h,
                hz,
                is_dmabuf: false,
                lost_count: 0,
                shots: 0,
                direct: false,
                elsewhere: false,
                last_frame: OcFrame::default(),
                has_frame: false,
                synthetic: Some(SyntheticSource::new(def_w, def_h)),
            });
        }

        let is_wayland = std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty());
        let mut err_buf = [0i8; 512];
        let mut out_token = [0i8; 256];

        let raw = if is_wayland {
            let mods = if use_shader { VkConverter::query_modifiers() } else { vec![] };
            let mut settings = crate::settings::Settings::load();
            let given_up = std::cell::Cell::new(0);
            let try_open = |tok: &str, m: &[u64], out_tok: &mut [i8; 256], err: &mut [i8; 512]| -> *mut OcCaptureOpaque {
                let c_tok = CString::new(tok).unwrap_or_else(|_| CString::new("").unwrap());
                unsafe {
                    oc_cap_open_wayland(
                        fps,
                        c_tok.as_ptr(),
                        if m.is_empty() { std::ptr::null() } else { m.as_ptr() },
                        m.len(),
                        out_tok.as_mut_ptr(),
                        out_tok.len(),
                        beat.as_ptr(),
                        quit.as_ptr(),
                        given_up.as_ptr(),
                        err.as_mut_ptr(),
                        err.len(),
                    )
                }
            };
            let mut ptr = try_open(&settings.restore_token, &mods, &mut out_token, &mut err_buf);
            if ptr.is_null() && given_up.get() == 0 && !mods.is_empty() {
                // If DMA-BUF negotiation/allocation failed, retry MemFd-only with the same restore_token first
                out_token.fill(0);
                err_buf.fill(0);
                ptr = try_open(&settings.restore_token, &[], &mut out_token, &mut err_buf);
            }
            if ptr.is_null() && given_up.get() == 0 && !settings.restore_token.is_empty() {
                // Stale or revoked restore_token (e.g. monitor changed): clear and retry once cleanly
                settings.restore_token.clear();
                let _ = settings.save();
                out_token.fill(0);
                err_buf.fill(0);
                ptr = try_open("", &mods, &mut out_token, &mut err_buf);
                if ptr.is_null() && given_up.get() == 0 && !mods.is_empty() {
                    out_token.fill(0);
                    err_buf.fill(0);
                    ptr = try_open("", &[], &mut out_token, &mut err_buf);
                }
            }
            if !ptr.is_null() {
                let new_tok = unsafe { CStr::from_ptr(out_token.as_ptr()).to_string_lossy().into_owned() };
                if !new_tok.is_empty() && new_tok != settings.restore_token {
                    // The user may have changed a setting while the picker was open
                    settings = crate::settings::Settings::load();
                    settings.restore_token = new_tok;
                    let _ = settings.save();
                }
            }
            ptr
        } else {
            let (x, y, w, h) = chosen.map(|s| s.at).unwrap_or((0, 0, 0, 0));
            unsafe { oc_cap_open_x11(x, y, w, h, err_buf.as_mut_ptr(), err_buf.len()) }
        };

        if raw.is_null() {
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()).to_string_lossy().into_owned() };
            return Err(format!("Screen capture failed: {msg}"));
        }

        let (mut sw, mut sh, mut dmabuf_flag) = (0u32, 0u32, 0u32);
        unsafe { oc_cap_size(raw, &mut sw, &mut sh, &mut dmabuf_flag) };
        let src_w = if sw > 0 { sw } else { def_w };
        let src_h = if sh > 0 { sh } else { def_h };
        let (out_w, out_h) = output_size(src_w, src_h, max_height);
        let vk = if use_shader { VkConverter::new(out_w, out_h).ok() } else { None };

        Ok(Capture {
            raw,
            vk,
            target,
            src_w,
            src_h,
            out_w,
            out_h,
            hz,
            is_dmabuf: dmabuf_flag != 0,
            lost_count: 0,
            shots: 0,
            direct: false,
            elsewhere: false,
            last_frame: OcFrame::default(),
            has_frame: false,
            synthetic: None,
        })
    }

    pub fn method(&self) -> String {
        if self.synthetic.is_some() {
            "Synthetic test source".into()
        } else if self.is_dmabuf && self.vk.is_some() {
            format!("PipeWire DMA-BUF -> Vulkan Compute ({})", self.vk.as_ref().unwrap().gpu_name)
        } else if self.is_dmabuf {
            "PipeWire DMA-BUF -> VA-API".into()
        } else if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
            "PipeWire MemFd".into()
        } else {
            "X11 XShm".into()
        }
    }

    pub fn is_lost(&self) -> bool {
        if self.raw.is_null() {
            return false;
        }
        unsafe { oc_cap_is_lost(self.raw) != 0 }
    }

    pub fn aim(&mut self, _screen: &str) {
        // On Wayland, switching monitor triggers a clean restart if requested
        if !_screen.is_empty() && _screen != self.target {
            self.elsewhere = true;
        }
    }

    pub fn grab(&mut self, wait_ms: u32) -> bool {
        if let Some(ref mut syn) = self.synthetic {
            let changed = syn.next(wait_ms);
            if changed {
                self.last_frame = OcFrame {
                    width: syn.w,
                    height: syn.h,
                    fourcc: 0x34325258,
                    modifier: 0,
                    is_dmabuf: 0,
                    n_planes: 0,
                    fds: [-1; 4],
                    strides: [0; 4],
                    offsets: [0; 4],
                    cpu_data: syn.buf.as_ptr(),
                    cpu_stride: syn.w * 4,
                    swap_rb: 0,
                };
                self.has_frame = true;
            }
            return changed;
        }
        if self.raw.is_null() {
            return false;
        }
        let mut f = OcFrame::default();
        let rc = unsafe { oc_cap_grab(self.raw, wait_ms, &mut f) };
        if rc == 1 {
            if f.width > 0 && f.height > 0 {
                self.src_w = f.width;
                self.src_h = f.height;
            }
            self.is_dmabuf = f.is_dmabuf != 0;
            self.last_frame = f;
            self.has_frame = true;
            true
        } else if rc < 0 {
            self.lost_count += 1;
            false
        } else {
            false
        }
    }

    pub fn release(&mut self) {
        if !self.raw.is_null() {
            unsafe { oc_cap_release_frame(self.raw) };
        }
    }

    pub fn close(&mut self) {
        if !self.raw.is_null() {
            unsafe { oc_cap_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.close();
    }
}
