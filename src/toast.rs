//! OS-native desktop notifications (`org.freedesktop.Notifications` via `oc_kde_notify_ex`)
//! and synthesized audio cues (`sound.rs`) for all out-of-app alerts (`quantize --toast <kind> [clip]`).
//! Sending via `org.freedesktop.Notifications` with `desktop-entry=quantize` allows users to
//! toggle, mute, or DND-filter Quantize notifications both in Quantize Settings and in OS settings.

#![allow(dead_code)]

use crate::gfx::*;
use crate::settings::Settings;
use crate::{icons, media};
use std::ffi::CString;
use std::path::PathBuf;

pub const SCREEN: &str = "QUANTIZE_SCREEN";
pub const PAD: f32 = 24.0;
pub const W: f32 = 264.0;
pub const H: f32 = 76.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Saved,
    Failed,
    Hotkey,
    Ready,
    /// The replay starts later, with a game.
    Waiting,
    /// A clip key, but no game is open.
    NoGame,
    Stopped,
    Again,
    Update,
    Filming,
    Filmed,
    FilmFull,
    FilmFailed,
    FilmKept,
}

impl Kind {
    pub fn from_arg(kind: &str) -> Self {
        match kind {
            "saved" => Kind::Saved,
            "failed" => Kind::Failed,
            "hotkey" => Kind::Hotkey,
            "waiting" => Kind::Waiting,
            "nogame" => Kind::NoGame,
            "stopped" => Kind::Stopped,
            "again" => Kind::Again,
            "update" => Kind::Update,
            "filming" => Kind::Filming,
            "filmed" => Kind::Filmed,
            "filmfull" => Kind::FilmFull,
            "filmfailed" => Kind::FilmFailed,
            "filmkept" => Kind::FilmKept,
            _ => Kind::Ready,
        }
    }

    pub fn is_bad(self) -> bool {
        matches!(self, Kind::Failed | Kind::Hotkey | Kind::NoGame | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept)
    }

    pub fn text(self, hotkey: &str, keys: &str, record: Option<&str>, len: Option<f64>) -> (String, String, &'static str) {
        match self {
            Kind::Saved => ("Clip saved".into(), len.map_or("Saved to library".into(), crate::ui::clock), icons::CHECK),
            Kind::Failed => ("Clip not saved".into(), "Check save folder".into(), icons::ALERT_TRIANGLE),
            Kind::Hotkey => (format!("{hotkey} is in use"), "Pick another hotkey".into(), icons::KEYBOARD),
            Kind::Ready => ("Replay ready".into(), keys.to_string(), icons::PLAYER_RECORD),
            Kind::Waiting => ("Waiting for a game".into(), "Replay starts when you open one".into(), icons::DEVICE_GAMEPAD_2),
            Kind::NoGame => ("No replay to save".into(), "No game found. Add yours in Settings → Games".into(), icons::DEVICE_GAMEPAD_2),
            Kind::Stopped => ("Replay paused on error".into(), "Restarting automatically".into(), icons::ALERT_TRIANGLE),
            Kind::Again => ("Replay resumed".into(), "Buffer restarted".into(), icons::PLAYER_RECORD),
            Kind::Update => (format!("Quantize {hotkey} available"), "Open Quantize to update".into(), icons::DOWNLOAD),
            Kind::Filming => ("Recording started".into(), record.map_or("Stop in Quantize".into(), |k| format!("Press {k} to stop")), icons::PLAYER_RECORD),
            Kind::Filmed => ("Recording saved".into(), len.map_or("Saved to library".into(), crate::ui::clock), icons::CHECK),
            Kind::FilmFull => ("Recording stopped".into(), "Saved — disk is full".into(), icons::ALERT_TRIANGLE),
            Kind::FilmKept => ("Recording finalizing".into(), "Clip is safe, retrying".into(), icons::ALERT_TRIANGLE),
            Kind::FilmFailed => ("Recording failed".into(), "Check save folder".into(), icons::ALERT_TRIANGLE),
        }
    }
}

pub struct Toast {
    pub kind: Kind,
    pub img: Option<Img>,
    pub len: Option<f64>,
    pub hotkey: String,
    pub keys: String,
    pub record: Option<String>,
}

impl Toast {
    /// Preview render helper (used by `--shots`).
    pub fn draw(&self, c: &mut Canvas) {
        let b = r(PAD, PAD, W, H);
        c.shadow(b, 12.0, 18.0, 0.55);
        c.fill_v(b, 12.0, C(0x1d1d1d, 1.0), C(0x121212, 1.0));
        let bad = self.kind.is_bad();
        if bad {
            c.edge(b, 12.0, C(RED.0, 0.75), C(RED.0, 0.30));
        } else {
            c.edge(b, 12.0, wa(0.24), wa(0.09));
        }
        let (title, sub, icon) = self.kind.text(&self.hotkey, &self.keys, self.record.as_deref(), self.len);
        let mut x = PAD + 10.0;
        if let (Kind::Saved | Kind::Filmed, Some(img)) = (self.kind, &self.img) {
            let t = r(x, PAD + 10.0, 100.0, 56.0);
            c.image(img, t, 6.0);
            c.edge(t, 6.0, wa(0.22), wa(0.10));
            x += 112.0;
        } else {
            let t = r(x, PAD + 14.0, 48.0, 48.0);
            if bad {
                c.fill(t, 10.0, C(0x351413, 1.0));
                c.ring(t.grow(-0.5), 9.5, C(RED.0, 0.4), 1.0);
            } else {
                c.sunk(t, 10.0);
            }
            c.icon(icon, t, 22.0, if bad { RED } else { WHITE });
            x += 62.0;
        }
        let right = PAD + W - 12.0;
        c.text(&title, r(x, PAD + 17.0, right - x, 22.0), 14.0, true, Al::L, TEXT);
        c.text(&sub, r(x, PAD + 38.0, right - x, 20.0), 12.0, false, Al::L, SUB);
    }
}

/// Send an OS-native notification via `org.freedesktop.Notifications`.
/// Passes optional RGBA thumbnail (`img`) or falls back to the embedded Lucide clapperboard icon.
pub fn notify_native(title: &str, body: &str, urgent: bool, img: Option<&Img>) -> bool {
    let c_title = CString::new(title).unwrap_or_default();
    let c_body = CString::new(body).unwrap_or_default();
    let rc = unsafe {
        match img {
            Some(im) if im.w > 0 && im.h > 0 && im.px.len() == (im.w as usize * im.h as usize * 4) => {
                crate::app::oc_kde_notify_ex(
                    c_title.as_ptr(),
                    c_body.as_ptr(),
                    urgent as i32,
                    im.px.as_ptr(),
                    im.w as i32,
                    im.h as i32,
                )
            }
            _ => crate::app::oc_kde_notify_ex(
                c_title.as_ptr(),
                c_body.as_ptr(),
                urgent as i32,
                std::ptr::null(),
                0,
                0,
            ),
        }
    };
    rc == 0
}

pub fn run(kind_str: &str, path: Option<PathBuf>) {
    let kind = Kind::from_arg(kind_str);
    let s = Settings::load();
    let good = matches!(kind, Kind::Saved | Kind::Filmed);
    let play_sound = s.sound && (good || matches!(kind, Kind::Failed | Kind::NoGame | Kind::Stopped | Kind::FilmFull | Kind::FilmFailed | Kind::FilmKept));

    // Start sound concurrently so the OS notification fires immediately without waiting for audio playback.
    let sound_thread = play_sound.then(|| {
        std::thread::spawn(move || {
            crate::sound::play(good, true);
        })
    });

    if s.popup {
        let hotkey = path
            .as_ref()
            .filter(|_| matches!(kind, Kind::Hotkey | Kind::Update))
            .map_or_else(|| s.hotkey_name(), |p| p.display().to_string());
        let (img, len) = path.as_ref().filter(|_| good).map_or((None, None), |p| media::thumb(p, 200));
        let keys = s.keys_text();
        let record = s.record().map(|k| k.name());
        let (title, sub, _) = kind.text(&hotkey, &keys, record.as_deref(), len);
        let _ = notify_native(&title, &sub, kind.is_bad(), img.as_ref());
    }

    if let Some(t) = sound_thread {
        let _ = t.join();
    }
}
