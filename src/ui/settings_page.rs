//! Settings: a list of sections on the left, one section at a time on the right.
//! A section only says which rows it has. `draw_rows` puts them on a card, with the name on the left
//! and the control on the right, so all sections line up.

use super::widgets::{screen_name, Field, Menu, CTL};
use super::*;

#[derive(Clone, Copy, PartialEq, Debug, Hash)]
pub(super) enum Section {
    General,
    Hotkeys,
    Video,
    Audio,
    Storage,
    Discord,
    Notifications,
    Games,
}

pub(super) const SECTIONS: [(Section, &str, &str); 8] = [
    (Section::General, icons::ADJUSTMENTS_HORIZONTAL, "General"),
    (Section::Hotkeys, icons::KEYBOARD, "Hotkeys"),
    (Section::Video, icons::DEVICE_DESKTOP, "Video"),
    (Section::Audio, icons::VOLUME, "Audio"),
    (Section::Storage, icons::DATABASE, "Storage"),
    (Section::Discord, icons::BRAND_DISCORD, "Discord"),
    (Section::Notifications, icons::BELL, "Notifications"),
    (Section::Games, icons::DEVICE_GAMEPAD_2, "Games"),
];

type Choice = (String, bool, Action);

/// The control of a row.
enum Ctl {
    Toggle(bool, Action),
    /// Choices, and a field for any other value. The field shows the text, or "Custom" while a choice is on.
    Choices(Vec<Choice>, Option<(Field, Option<String>, &'static str)>),
    Slider(f32, Action, Field, String, &'static str),
    Select(Menu, &'static str, String, &'static str),
    /// Label, icon, action, highlighted.
    Buttons(Vec<(String, Option<&'static str>, Action, bool)>),
    /// Progress bar with live percentage/speed readout (e.g. update download).
    Progress { frac: f32, text: String },
    Input(Field, String, &'static str),
    Value(String, C),
    /// A key: what it is now, whether it listens, its length, and whether it can go.
    Key { name: String, listen: bool, act: Action, length: Option<(usize, u32)>, remove: Option<Action> },
}

struct Row {
    name: String,
    /// One line below the name. Can be empty.
    info: String,
    ctl: Ctl,
}

fn row(name: impl Into<String>, info: impl Into<String>, ctl: Ctl) -> Row {
    Row { name: name.into(), info: info.into(), ctl }
}

/// The presets of a list, and which one is on.
fn choices(list: &[(u32, &str)], now: u32, act: fn(u32) -> Action) -> Vec<Choice> {
    list.iter().map(|&(v, l)| (l.to_string(), v == now, act(v))).collect()
}

/// The text for the field next to the presets: the value, when it is none of them.
fn other(list: &[(u32, &str)], now: u32, unit: &str) -> Option<String> {
    (!list.iter().any(|l| l.0 == now)).then(|| format!("{now}{unit}"))
}

const PAD: f32 = 24.0;
const ROW: f32 = 58.0;
const ROW_THIN: f32 = 46.0;
const INSET: f32 = 16.0;
const FIELD_W: f32 = 78.0;
const SLIDER_W: f32 = 200.0;
const SELECT_W: f32 = 290.0;
const KEY_W: f32 = 146.0;

impl UiState {
    pub(super) fn draw_settings(&mut self, c: &mut Canvas, area: R) {
        // On a narrow window the list of sections shows only its icons.
        let slim = area.w < 700.0;
        let (nav_w, gap) = if slim { (40.0, 16.0) } else { (176.0, 28.0) };
        let col = (area.w - 2.0 * PAD - nav_w - gap).min(740.0);
        let x0 = area.x + ((area.w - nav_w - gap - col) * 0.5).floor();

        let mut y = area.y + PAD;
        let mut active_y = y;
        for (sec, icon, name) in SECTIONS {
            let b = r(x0, y, nav_w, 36.0);
            let active = self.section == sec;
            if active {
                active_y = b.y;
            }
            let hov = if slim { self.hit_side(b, Action::Section(sec), name) } else { self.hit(b, Action::Section(sec)) };
            let down = self.is_pressed(b) && hov;
            let h = self.mo.on(("sec", name), hov, 12.0);
            let p = self.mo.on(("secp", name), down, 9.0);
            let on = self.mo.on(("sec on", name), active, 20.0);
            let db = r(b.x, b.y + 0.8 * p, b.w, b.h);
            c.fill(db, 8.0, wa(0.06 * h.max(on) + 0.07 * on + 0.05 * p));
            if h > 0.05 || on > 0.05 {
                c.ring(db.grow(-0.5), 7.5, wa(0.10 * h + 0.08 * on), 1.0);
            }
            let col = mix(SUB, WHITE, h.max(on));
            c.icon(icon, r(if slim { db.x + 11.0 } else { db.x + 12.0 }, db.y, 18.0, db.h), 17.0, col);
            if !slim {
                c.text(name, r(db.x + 40.0, db.y, db.w - 46.0, db.h), 14.0, active, Al::L, col);
            }
            y += 40.0;
        }
        // Smoothly sliding active section indicator bar
        let ind_y = self.mo.px("sec_ind_y", active_y, 18.0);
        c.fill(r(x0 + 2.0, ind_y + 8.0, 3.0, 20.0), 1.5, WHITE);

        let x = x0 + nav_w + gap;
        let sec_in = self.mo.to(("sec_fade", self.section), 0.0, 1.0, 16.0);
        let mut y = self.scroll_begin(c, area);
        c.set_alpha(0.35 + 0.65 * sec_in);
        let title = SECTIONS.iter().find(|s| s.0 == self.section).map_or("", |s| s.2);
        c.text(title, r(x, y, col, 36.0), 20.0, true, Al::L, TEXT);
        y += 48.0;
        match self.section {
            Section::General => self.sec_general(c, x, &mut y, col),
            Section::Hotkeys => self.sec_hotkeys(c, x, &mut y, col),
            Section::Video => self.sec_video(c, x, &mut y, col),
            Section::Audio => self.sec_audio(c, x, &mut y, col),
            Section::Storage => self.sec_storage(c, x, &mut y, col),
            Section::Discord => self.sec_discord(c, x, &mut y, col),
            Section::Notifications => self.sec_notifications(c, x, &mut y, col),
            Section::Games => self.sec_games(c, x, &mut y, col),
        }
        c.set_alpha(1.0);
        self.scroll_end(c, area, y);
    }

    // ---------------------------------------------------------------- Sections

    fn sec_general(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let s = &self.settings;
        let rows = vec![
            row("Navigation", "Sidebar or top bar", Ctl::Choices(
                vec![
                    ("Sidebar".into(), s.sidebar && s.sidebar_wide, Action::SetSidebar(true, true)),
                    ("Compact".into(), s.sidebar && !s.sidebar_wide, Action::SetSidebar(true, false)),
                    ("Top bar".into(), !s.sidebar, Action::SetSidebar(false, s.sidebar_wide)),
                ], None)),
            row("Scale", format!("{}% · Ctrl+/− to zoom", (self.effective_scale() * 100.0).round() as u32), Ctl::Choices(
                choices(&UI_SCALES, s.ui_scale, Action::SetUiScale),
                Some((Field::Scale, other(&UI_SCALES, s.ui_scale, "%"), "75–250%")))),
        ];
        self.group(c, x, y, w, "Appearance", rows);

        let rows = vec![
            row("Confirmation dialogs", "Ask before actions like deleting clips", Ctl::Toggle(self.settings.confirm_dialogs, Action::ToggleConfirmDialogs)),
            row("Auto-queue cuts for Compress", "Add saved cuts to your Batch Compress queue", Ctl::Toggle(self.settings.auto_queue_cuts, Action::ToggleAutoQueueCuts)),
            row("Auto-archive cuts after Copy", "Move cut clips to their game folder in Archive after copying", Ctl::Toggle(self.settings.auto_archive_cuts, Action::ToggleAutoArchiveCuts)),
        ];
        self.group(c, x, y, w, "Behavior", rows);

        let version_row = match &self.update_state {
            update::State::Loading(v, p) => row(
                format!("Updating to v{v}"),
                p.summary(),
                Ctl::Progress { frac: p.frac, text: format!("{}%", (p.frac.clamp(0.0, 1.0) * 100.0).round() as u32) },
            ),
            _ => {
                let label = match &self.update_state {
                    update::State::Asking => "Checking...".into(),
                    update::State::Newest => "Up to date".into(),
                    update::State::Failed => "Retry".into(),
                    update::State::New(v) => format!("Update v{v}"),
                    update::State::Unknown | update::State::Loading(..) => "Check".into(),
                };
                let new = matches!(self.update_state, update::State::New(_));
                let act = if new { Action::InstallUpdate } else { Action::CheckUpdate };
                row("Version", format!("v{}", update::VERSION), Ctl::Buttons(vec![(label, Some(icons::DOWNLOAD), act, new)]))
            }
        };
        let rows = vec![
            row("Start on login", "Run replay in the background", Ctl::Toggle(self.autostart, Action::ToggleAutostart)),
            row("Auto-check updates", "Check daily for updates and games", Ctl::Toggle(self.settings.updates, Action::ToggleUpdates)),
            version_row,
        ];
        self.group(c, x, y, w, "Startup & updates", rows);

        let rows = vec![
            row("Diagnostic log", "Save errors for bug reports", Ctl::Toggle(self.settings.log, Action::ToggleLog)),
            row("Log folder", "", Ctl::Buttons(vec![("Open".into(), Some(icons::FOLDER), Action::OpenLogFolder, false)])),
        ];
        self.group(c, x, y, w, "Troubleshooting", rows);
    }

    fn sec_hotkeys(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let keys = self.settings.keys();
        let many = keys.len() > 1;
        let mut rows: Vec<Row> = keys.iter().enumerate().map(|(i, k)| {
            row("Save clip", format!("Last {}", length_name(k.seconds)), Ctl::Key {
                name: k.name(),
                listen: self.listening_key == Some(Some(i)),
                act: Action::KeyListen(i),
                length: Some((i, k.seconds)),
                remove: many.then_some(Action::KeyRemove(i)),
            })
        }).collect();
        if keys.len() < KEYS {
            rows.push(row("Extra hotkey", format!("Up to {KEYS} clip lengths"), Ctl::Buttons(vec![("Add hotkey".into(), Some(icons::PLUS), Action::KeyAdd, false)])));
        }
        self.group(c, x, y, w, "Instant replay", rows);
        if keys.iter().any(|k| k.is_mouse()) && app::mouse_needs_input_group() {
            c.text("Mouse buttons need input access: sudo usermod -aG input $USER (then re-login).", r(x, *y - 14.0, w, 20.0), 12.5, false, Al::L, RED);
            *y += 20.0;
        }

        let rec = self.settings.record();
        let rows = vec![row("Record toggle", "Start or stop recording", Ctl::Key {
            name: rec.map_or("Not set".into(), |k| k.name()),
            listen: self.listening_key == Some(None),
            act: Action::RecordKeyListen,
            length: None,
            remove: rec.map(|_| Action::RecordKeyClear),
        })];
        self.group(c, x, y, w, "Continuous recording", rows);
    }

    fn sec_video(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let s = &self.settings;
        let mut presets: Vec<Choice> = PRESETS
            .iter()
            .map(|&(id, name, h, fps, q)| (name.to_string(), (s.height, s.fps, s.quality) == (h, fps, q), Action::Preset(id)))
            .collect();
        let any = presets.iter().any(|p| p.1);
        presets.push(("Custom".into(), !any, Action::CustomPreset));
        let fmt_spec = |(h, fps, q): (u32, u32, u32)| {
            let res = if h == 0 { "Native".to_string() } else { format!("{h}p") };
            format!("{res} · {fps} fps · Q{q}")
        };
        let preset_info = if !any {
            fmt_spec((s.height, s.fps, s.quality))
        } else if let Some(cp) = s.custom_preset {
            format!("Custom saved: {}", fmt_spec(cp))
        } else {
            "Sets resolution, FPS & quality".into()
        };
        let rows = vec![
            row("Preset", preset_info, Ctl::Choices(presets, None)),
            row("Resolution", "Capped to screen height", Ctl::Choices(
                choices(&HEIGHTS, s.height, Action::SetHeight),
                Some((Field::Height, other(&HEIGHTS, s.height, "p"), "Height in pixels (e.g. 900)")))),
            row("Frame rate", "10–240 fps", Ctl::Choices(
                choices(&RATES, s.fps, Action::SetFps),
                Some((Field::Fps, other(&RATES, s.fps, " fps"), "10–240 fps")))),
            row("Quality", "Higher = sharper, larger files", Ctl::Slider(
                (s.quality as f32 - 1.0) / 99.0, Action::QualitySlider, Field::Quality, s.quality.to_string(), "1–100")),
        ];
        self.group(c, x, y, w, "Quality", rows);

        let cur_codec = crate::encoder::VideoCodec::from_u32(self.settings.codec);
        let cur_speed = crate::encoder::EncoderSpeed::from_u32(self.settings.enc_preset);
        let codec_info = match &self.hw_caps {
            Some(caps) => {
                if !caps.backend.is_empty() && !caps.supports(cur_codec) {
                    format!("{} · No GPU {} — falls back to CPU/H.264", caps.summary(), cur_codec.label())
                } else {
                    let hint = match cur_codec {
                        crate::encoder::VideoCodec::H264 => "universal compatibility",
                        crate::encoder::VideoCodec::Hevc => "~25–30% smaller files",
                        crate::encoder::VideoCodec::Av1 => "best compression & lowest bandwidth",
                    };
                    format!("{} · {hint}", caps.summary())
                }
            }
            None => match cur_codec {
                crate::encoder::VideoCodec::H264 => "H.264 — universal compatibility & P-skip idle frames".into(),
                crate::encoder::VideoCodec::Hevc => "HEVC (H.265) — smaller files at matching quality".into(),
                crate::encoder::VideoCodec::Av1 => "AV1 — best compression & hardware efficiency (RTX 40/50, RX 7000+, Arc)".into(),
            },
        };
        let speed_info = match cur_speed {
            crate::encoder::EncoderSpeed::Performance => "Lowest GPU load & max game FPS (NVENC p1 / ultra-low latency)",
            crate::encoder::EncoderSpeed::Balanced => "Balanced GPU usage & sharpness (NVENC p4 / low latency)",
            crate::encoder::EncoderSpeed::Quality => "Higher compression quality with spatial AQ (NVENC p6)",
        };
        let codec_choices = vec![
            ("H.264".into(), self.settings.codec == 0, Action::SetCodec(0)),
            ("HEVC".into(), self.settings.codec == 1, Action::SetCodec(1)),
            ("AV1".into(), self.settings.codec == 2, Action::SetCodec(2)),
        ];
        let speed_choices = vec![
            ("Performance".into(), self.settings.enc_preset == 0, Action::SetEncPreset(0)),
            ("Balanced".into(), self.settings.enc_preset == 1, Action::SetEncPreset(1)),
            ("Quality".into(), self.settings.enc_preset == 2, Action::SetEncPreset(2)),
        ];
        let enc_rows = vec![
            row("Video codec", codec_info, Ctl::Choices(codec_choices, None)),
            row("Encoder speed", speed_info, Ctl::Choices(speed_choices, None)),
        ];
        self.group(c, x, y, w, "GPU Encoder", enc_rows);

        let now = if self.settings.screen.is_empty() {
            "Auto".into()
        } else {
            self.screens.iter().find(|m| m.id == self.settings.screen).map_or(self.settings.screen.clone(), screen_name)
        };
        let mut rows = vec![row("Screen", "Auto follows active game", Ctl::Select(Menu::Screen, icons::DEVICE_DESKTOP, now, "Choose screen"))];
        if std::env::var("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty()) {
            rows.push(row("Wayland capture", "Re-open system screen picker", Ctl::Buttons(vec![("Repick".into(), Some(icons::REFRESH), Action::ResetWaylandScreen, false)])));
        }
        rows.push(row("Buffer on disk", "Uses less RAM via a temp file", Ctl::Toggle(self.settings.disk, Action::ToggleDisk)));
        self.group(c, x, y, w, "Capture", rows);
        self.note(c, x, y, w, "Codec, quality, or buffer changes restart replay.");
    }

    fn sec_audio(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let named = |list: &[(String, String)], id: &str| {
            if id.is_empty() { "System default".to_string() } else { list.iter().find(|d| d.0 == id).map_or(id.to_string(), |d| d.1.clone()) }
        };
        let s = &self.settings;
        let n = (s.audio_tracks as usize).min(crate::audio::MAX_PARTS);
        let volume = |name: &str| row(name, "", Ctl::Slider(s.mic_volume as f32 / 200.0, Action::MicVolSlider, Field::MicVolume, format!("{}%", s.mic_volume), "0–200%"));

        let counts = (0..=crate::audio::MAX_PARTS as u32).map(|i| (if i == 0 { "Auto".to_string() } else { i.to_string() }, s.audio_tracks == i, Action::SetAudioTracks(i))).collect();
        let info = match n {
            0 => "Splits game, voice & mic automatically",
            1 => "Single custom audio track",
            _ => "Separate tracks plus full mix",
        };
        let mut groups = vec![("Tracks", vec![row("Audio tracks", info, Ctl::Choices(counts, None))])];
        if n == 0 {
            let split = s.desktop_audio && s.sound_device.is_empty();
            let (state, col) = if split { ("On", GREEN) } else { ("Off", AMBER) };
            let why = if split { "Adjust voice separately in Editor" } else { "Requires Desktop audio on System default" };
            groups[0].1.push(row("Split voice chat", why, Ctl::Value(state.into(), col)));
            groups.push(("Desktop", vec![
                row("Desktop & game audio", "", Ctl::Toggle(s.desktop_audio, Action::ToggleDesktopAudio)),
                row("Output device", "", Ctl::Select(Menu::Sound, icons::VOLUME, named(&self.out_devs, &s.sound_device), "Choose output")),
            ]));
            groups.push(("Microphone", vec![
                row("Record microphone", "", Ctl::Toggle(s.mic, Action::ToggleMic)),
                row("Input device", "", Ctl::Select(Menu::Mic, icons::MICROPHONE, named(&self.mic_devs, &s.mic_device), "Choose microphone")),
                volume("Volume"),
            ]));
        } else {
            let specs = &s.track_devices[..n];
            let mut rows: Vec<Row> = specs.iter().enumerate().map(|(i, spec)| {
                let (label, icon) = self.track_spec_display(spec);
                row(format!("Track {}", i + 1), "", Ctl::Select(Menu::Track(i), icon, label, "Choose audio source"))
            }).collect();
            if specs.iter().any(|t| t.starts_with("mic:")) {
                rows.push(volume("Mic volume"));
            }
            groups.push(("Sources", rows));
        }
        for (title, rows) in groups {
            self.group(c, x, y, w, title, rows);
        }
        self.note(c, x, y, w, "Audio changes restart replay.");
    }

    fn sec_storage(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let s = &self.settings;
        let cut_custom = !s.cut_folder.as_os_str().is_empty();
        let cut_info = if cut_custom {
            s.cut_folder.display().to_string()
        } else {
            format!("{} (same as raw)", s.folder.display())
        };
        let mut cut_btns = vec![("Browse".into(), Some(icons::FOLDER), Action::BrowseCutFolder, false)];
        if cut_custom {
            cut_btns.push(("Reset".into(), None, Action::ResetCutFolder, false));
        }

        let comp_custom = !s.compressed_folder.as_os_str().is_empty();
        let comp_eff = s.effective_compressed_folder();
        let comp_info = if comp_custom {
            comp_eff.display().to_string()
        } else {
            format!("{} (default)", comp_eff.display())
        };
        let mut comp_btns = vec![("Browse".into(), Some(icons::FOLDER), Action::BrowseCompressedFolder, false)];
        if comp_custom {
            comp_btns.push(("Reset".into(), None, Action::ResetCompressedFolder, false));
        }

        let arch_custom = s.has_archive_folder();
        let arch_info = if arch_custom {
            s.archive_folder.display().to_string()
        } else {
            "Not set — choose a folder for archived clips".into()
        };
        let mut arch_btns = vec![("Browse".into(), Some(icons::FOLDER), Action::BrowseArchiveFolder, false)];
        if arch_custom {
            arch_btns.push(("Reset".into(), None, Action::ResetArchiveFolder, false));
        }

        let rows = vec![
            row("Raw folder", s.folder.display().to_string(), Ctl::Buttons(vec![("Browse".into(), Some(icons::FOLDER), Action::BrowseFolder, false)])),
            row("Cut folder", cut_info, Ctl::Buttons(cut_btns)),
            row("Compressed folder", comp_info, Ctl::Buttons(comp_btns)),
            row("Archive folder", arch_info, Ctl::Buttons(arch_btns)),
            row("Subfolder per game", "", Ctl::Toggle(s.folders, Action::ToggleFolders)),
            row("Storage limit", "Trashes oldest clips (keeps favorites)", Ctl::Choices(
                choices(&tidy::LIMITS, s.limit_gb, Action::SetLimitGb),
                Some((Field::LimitGb, other(&tidy::LIMITS, s.limit_gb, " GB"), "Limit in GB (0 = off)")))),
        ];
        let (text, on) = settings::name_parts(&s.name);
        let parts = ["Game", "Date", "Time"].iter().enumerate().map(|(i, n)| (n.to_string(), on[i], Action::ToggleNameToken(i))).collect();
        // The file name only: with a game subfolder in front, the game would show twice
        let example = settings::clip_name(&s.name, Some("Counter-Strike 2"), settings::LocalTime::now(), s.date);
        let example = format!("{example}.mp4");
        let date = DATES.get(s.date as usize).copied().unwrap_or(DATES[0]).to_string();
        let rows2 = vec![
            row("Name parts", "Toggle tokens", Ctl::Choices(parts, None)),
            row("Prefix", "Added at the start", Ctl::Input(Field::NameText, text, "Optional prefix")),
            row("Date format", "", Ctl::Select(Menu::Date, icons::CALENDAR, date, "Date style")),
            row("Preview", "", Ctl::Value(example, SUB)),
        ];
        self.group(c, x, y, w, "Folders & limits", rows);
        self.group(c, x, y, w, "Clip naming", rows2);
    }

    fn sec_discord(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let s = &self.settings;
        let rows = vec![
            row("Size limit", "Target size. Lowers resolution before frame rate", Ctl::Choices(
                choices(&share::LIMITS, s.discord_mb, Action::SetDiscordMb),
                Some((Field::DiscordMb, other(&share::LIMITS, s.discord_mb, " MB"), "5–500 MB")))),
            row("Rich Presence", "Show active game on Discord", Ctl::Toggle(s.discord, Action::ToggleDiscord)),
        ];
        self.group(c, x, y, w, "", rows);
    }

    fn sec_notifications(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let s = &self.settings;
        let rows = vec![
            row("Desktop notifications", "OS-native alerts when outside the app", Ctl::Toggle(s.popup, Action::TogglePopup)),
            row("Save sound", "Play chime when a clip saves or fails", Ctl::Toggle(s.sound, Action::ToggleSound)),
        ];
        self.group(c, x, y, w, "", rows);
        self.note(c, x, y, w, "Alerts use your OS notification system so you can toggle or silence them in desktop settings.");
    }

    fn sec_games(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32) {
        let game = self.stats_text.lines().find_map(|l| l.strip_prefix("game="));
        let (game, col) = match game.filter(|_| self.daemon_state != 0) {
            None => ("—".to_string(), SUB),
            Some("") => ("No game".into(), SUB),
            Some(g) => (g.into(), GREEN),
        };
        let rows = vec![
            row("Only while a game is open", format!("Stops {} s after you close the game", app::GAME_GRACE.as_secs()), Ctl::Toggle(self.settings.on_game, Action::ToggleOnGame)),
            row("Detected now", "", Ctl::Value(game, col)),
        ];
        self.group(c, x, y, w, "Instant replay", rows);

        let mut rows = vec![row("Custom games", "Not detected? Launch it, then pick it here", Ctl::Buttons(vec![
            (if self.add_game_open { "Close" } else { "Add game" }.into(), Some(if self.add_game_open { icons::X } else { icons::PLUS }), Action::ToggleAddGameMenu, false)]))];
        rows.extend(self.settings.games.iter().enumerate().map(|(i, (exe, name))| {
            row(name.clone(), exe.clone(), Ctl::Buttons(vec![("Remove".into(), Some(icons::TRASH), Action::RemoveGame(i), false)]))
        }));
        self.group(c, x, y, w, "Tracked games", rows);
        if self.add_game_open {
            let mut rows: Vec<Row> = self.running_apps.iter().map(|(exe, name)| {
                row(name.clone(), exe.clone(), Ctl::Buttons(vec![("Add".into(), Some(icons::PLUS), Action::AddRunningGame(exe.clone(), name.clone()), false)]))
            }).collect();
            if rows.is_empty() {
                rows.push(row("No running apps found", "", Ctl::Value(String::new(), SUB)));
            }
            self.group(c, x, y, w, "Running now", rows);
        }
    }

    // ---------------------------------------------------------------- Recorder stats

    pub(super) fn draw_values(&mut self, c: &mut Canvas, area: R) {
        let w = (area.w - 2.0 * PAD).min(760.0);
        let x = area.x + ((area.w - w) * 0.5).floor();
        let mut y = self.scroll_begin(c, area);

        let text = self.stats_text.clone();
        let map: HashMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
        let get = |k: &str| map.get(k).copied().unwrap_or("—");
        let size = |k: &str| map.get(k).and_then(|v| v.parse().ok()).map_or("—".to_string(), size_name);
        let rate = map.get("limit").and_then(|v| v.parse::<f64>().ok()).map_or("—".to_string(), |v| format!("{:.1} Mbit/s", v / 1e6));
        let replay = if get("disk") == "1" { format!("{} disk · {} RAM", size("ring"), size("ram")) } else { format!("{} RAM", size("ram")) };
        let val = |name: &str, v: String| row(name, "", Ctl::Value(v, TEXT));
        let groups = [
            ("Video", vec![
                val("Encoder", get("encoder").into()),
                val("Pipeline", get("conversion").into()),
                val("Screen", get("screen").into()),
                val("Source", get("source").into()),
                val("Output", get("video").into()),
                val("Bitrate", rate),
            ]),
            ("Health", vec![
                val("Frames / late", format!("{} / {}", get("frames"), get("late"))),
                val("Captured / encoded", format!("{} / {}", get("images"), get("encoded"))),
                val("Dropped", get("lost").into()),
                val("Replay buffer", replay),
                val("Last save", format!("{} ms · {}", get("saved_ms"), size("saved_bytes"))),
            ]),
            ("Audio", vec![
                val("Tracks", format!("{} · {}", get("tracks"), size("sound"))),
                val("Devices", format!("{} | {}", get("dev0"), get("dev1"))),
                val("Opens / resyncs", format!("{} / {}", get("opens"), get("jumps"))),
            ]),
        ];
        for (title, rows) in groups {
            self.group(c, x, &mut y, w, title, rows);
        }
        self.scroll_end(c, area, y);
    }

    // ---------------------------------------------------------------- Layout

    /// Start a page that scrolls. Returns the place of its first line.
    fn scroll_begin(&mut self, c: &mut Canvas, area: R) -> f32 {
        let view = area.grow(-1.0);
        c.set_clip(Some(view));
        self.hit_clip = Some(view);
        area.y + PAD - self.set_scroll.round()
    }

    /// `y` is where the content ends, with the space below its last card.
    fn scroll_end(&mut self, c: &mut Canvas, area: R, y: f32) {
        c.set_clip(None);
        self.hit_clip = None;
        let max = (y + self.set_scroll.round() - area.bottom()).max(0.0);
        self.set_max_scroll = max;
        self.set_scroll_target = self.set_scroll_target.clamp(0.0, max);
        self.set_scroll = self.set_scroll.clamp(0.0, max);
        self.scrollbar(c, r(area.right() - 10.0, area.y + 10.0, 6.0, area.h - 20.0), area.h, self.set_scroll, max, Action::ScrollBarSet);
    }

    fn note(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32, text: &str) {
        c.text(text, r(x, *y - 12.0, w, 18.0), 12.5, false, Al::L, DIM);
        *y += 18.0;
    }

    /// A card with rows, below its title.
    fn group(&mut self, c: &mut Canvas, x: f32, y: &mut f32, w: f32, title: &str, rows: Vec<Row>) {
        if !title.is_empty() {
            c.text(title, r(x, *y, w, 18.0), 13.0, true, Al::L, SUB);
            *y += 26.0;
        }
        // A control that leaves no room for the name goes below it.
        let sized: Vec<(Row, f32, bool, f32)> = rows.into_iter().map(|row| {
            let cw = self.ctl_w(c, &row.ctl);
            let nw = c.measure(&row.name, 14.0, false).max(c.measure(&row.info, 12.5, false).min(170.0));
            let below = !matches!(row.ctl, Ctl::Value(..)) && cw + nw + 2.0 * INSET + 16.0 > w;
            let base = if matches!(row.ctl, Ctl::Value(..)) && row.info.is_empty() { ROW_THIN } else { ROW };
            (row, cw, below, if below { base + CTL + 6.0 } else { base })
        }).collect();
        let card = r(x, *y, w, sized.iter().map(|s| s.3).sum());
        c.fill(card, 10.0, C(0x171717, 1.0));
        c.ring(card.grow(-0.5), 9.5, wa(0.08), 1.0);
        let last = sized.len().saturating_sub(1);
        for (i, (row, cw, below, h)) in sized.into_iter().enumerate() {
            let inner = r(x + INSET, *y, w - 2.0 * INSET, h);
            let base = if below { h - CTL - 6.0 } else { h };
            let cw = cw.min(inner.w);
            let tw = if below { inner.w } else if matches!(row.ctl, Ctl::Value(..)) { (inner.w * 0.6).min(inner.w - 60.0) } else { inner.w - cw - 16.0 };
            if row.info.is_empty() {
                c.text(&row.name, r(inner.x, inner.y, tw, base), 14.0, false, Al::L, TEXT);
            } else {
                let top = inner.y + (base - 37.0) * 0.5;
                c.text(&row.name, r(inner.x, top, tw, 20.0), 14.0, false, Al::L, TEXT);
                c.text(&row.info, r(inner.x, top + 20.0, tw, 17.0), 12.5, false, Al::L, SUB);
            }
            let b = if below {
                r(inner.x, inner.y + base - 6.0, cw, CTL)
            } else {
                r(inner.right() - cw, inner.y + (h - CTL) * 0.5, cw, CTL)
            };
            self.draw_ctl(c, b, inner, row.ctl);
            *y += h;
            if i < last {
                c.fill(r(x + INSET, *y - 0.5, w - 2.0 * INSET, 1.0), 0.0, wa(0.06));
            }
        }
        *y += PAD;
    }

    fn ctl_w(&self, c: &Canvas, ctl: &Ctl) -> f32 {
        match ctl {
            Ctl::Toggle(..) => 44.0,
            Ctl::Choices(v, f) => self.segments_w(c, v) + if f.is_some() { 8.0 + FIELD_W } else { 0.0 },
            Ctl::Slider(..) => SLIDER_W + 16.0 + FIELD_W,
            Ctl::Select(..) | Ctl::Input(..) => SELECT_W,
            Ctl::Buttons(v) => v.iter().map(|b| self.btn_w(c, &b.0, b.1.is_some()) + 8.0).sum::<f32>() - 8.0,
            Ctl::Progress { .. } => 210.0,
            Ctl::Value(t, _) => c.measure(t, 12.5, true),
            Ctl::Key { length, remove, .. } => KEY_W + if length.is_some() { 140.0 + 16.0 + FIELD_W + 8.0 } else { 0.0 } + if remove.is_some() { 8.0 + CTL } else { 0.0 },
        }
    }

    fn draw_ctl(&mut self, c: &mut Canvas, b: R, inner: R, ctl: Ctl) {
        match ctl {
            Ctl::Toggle(on, act) => self.toggle(c, r(b.x, b.y + (b.h - 24.0) * 0.5, b.w, 24.0), on, act),
            Ctl::Choices(v, field) => {
                let w = self.segments_w(c, &v);
                self.segments(c, r(b.x, b.y, w, b.h), v);
                if let Some((f, now, tip)) = field {
                    let dim = now.is_none();
                    self.field(c, r(b.x + w + 8.0, b.y, FIELD_W, b.h), f, now.as_deref().unwrap_or("Custom"), dim, tip);
                }
            }
            Ctl::Slider(at, act, f, now, tip) => {
                self.slider(c, r(b.x, b.y + (b.h - 14.0) * 0.5, b.w - 16.0 - FIELD_W, 14.0), at, act, None);
                self.field(c, r(b.right() - FIELD_W, b.y, FIELD_W, b.h), f, &now, false, tip);
            }
            Ctl::Select(menu, icon, now, tip) => self.select(c, b, menu, Some(icon), &now, Some(tip)),
            Ctl::Buttons(v) => {
                let mut x = b.x;
                for (label, icon, act, main) in v {
                    let w = self.btn_w(c, &label, icon.is_some());
                    self.btn(c, r(x, b.y, w, b.h), &label, icon, false, main, act);
                    x += w + 8.0;
                }
            }
            Ctl::Progress { frac, text } => {
                let bar_w = (b.w - 48.0).max(60.0);
                let bar = r(b.x, b.y + (b.h - 8.0) * 0.5, bar_w, 8.0);
                c.fill(bar, 4.0, WELL);
                let smooth_f = self.mo.to("upd_bar", frac, frac, 18.0).clamp(0.0, 1.0);
                let fw = (bar.w * smooth_f).max(if smooth_f > 0.005 { 8.0 } else { 0.0 });
                if fw > 0.0 {
                    c.fill(r(bar.x, bar.y, fw, bar.h), 4.0, WHITE);
                }
                c.text(&text, r(bar.right() + 6.0, b.y, 42.0, b.h), 12.5, true, Al::R, WHITE);
            }
            Ctl::Input(f, now, tip) => {
                let dim = now.is_empty();
                self.field(c, b, f, if dim { "None" } else { &now }, dim, tip);
            }
            Ctl::Value(t, col) => c.text(&t, r(inner.x + inner.w * 0.35, inner.y, inner.w * 0.65, inner.h), 12.5, true, Al::R, col),
            Ctl::Key { name, listen, act, length, remove } => {
                let mut x = b.x;
                if let Some((i, sec)) = length {
                    self.slider(c, r(x, b.y + (b.h - 14.0) * 0.5, 140.0, 14.0), settings::stop_place(sec), Action::KeyLengthSlider(i), None);
                    x += 156.0;
                    self.field(c, r(x, b.y, FIELD_W, b.h), Field::KeyLength(i), &fmt_len(sec), false, "Seconds or mm:ss (e.g. 45, 1:30)");
                    x += FIELD_W + 8.0;
                }
                let label = if listen { "Press a key..." } else { &name };
                self.btn_tip(c, r(x, b.y, KEY_W, b.h), label, Some(icons::KEYBOARD), listen, false, act, Some("Press a key or mouse 3–5"));
                if let Some(act) = remove {
                    self.btn_tip(c, r(x + KEY_W + 8.0, b.y, CTL, b.h), "", Some(icons::X), false, false, act, Some("Remove"));
                }
            }
        }
    }
}
