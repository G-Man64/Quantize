//! Custom tray popup menu (`quantize --tray`).
//! Note: On KDE Plasma 6, right-clicking the StatusNotifierItem tray icon natively renders
//! the full 7-item DBusMenu exported by `kde_dbus.c`. Running `quantize --tray` also provides
//! direct status/command access.

#![allow(dead_code)]

use crate::app;
use crate::settings::Settings;

pub const PAD: f32 = 24.0;
pub const W: f32 = 256.0;
pub const H: f32 = 328.0;

pub fn run() {
    let (state, _, _, film, _, _, _) = app::ipc_status();
    let s = Settings::load();
    let status = match state {
        2 if film > 0 => format!("Recording ({})", crate::ui::clock((film / 1000) as f64)),
        2 => format!("Replay on ({})", s.keys_text()),
        app::PAUSED => "Paused".into(),
        app::WAITING => "Waiting for a game".into(),
        3 => "No signal".into(),
        0 => "Recorder stopped".into(),
        _ => "Starting".into(),
    };
    println!("{status}");
}
