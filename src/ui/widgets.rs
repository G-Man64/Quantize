//! Shared controls. Each one takes its box and centres its own content, so pages only decide where boxes go.

use super::*;

/// Height of every button, field and segmented control in a toolbar or a settings row.
pub(super) const CTL: f32 = 32.0;
const ICON: f32 = 16.0;
const ICON_GAP: f32 = 7.0;
const MENU_ROW: f32 = 32.0;
const MENU_MAX: usize = 9;

/// A value that the user can type.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Field {
    KeyLength(usize),
    Fps,
    Height,
    Quality,
    Scale,
    MicVolume,
    LimitGb,
    DiscordMb,
    NameText,
}

/// The text of the field that has the focus.
pub(super) struct Edit {
    pub field: Field,
    pub text: String,
    /// Nothing typed yet: the old value counts as selected, and the first key replaces it.
    pub fresh: bool,
}

#[derive(Clone, Copy, PartialEq, Debug, Hash)]
pub(super) enum Menu {
    Sort,
    Date,
    Screen,
    Sound,
    Mic,
    DiscordLimit,
    CompressGame,
    ArchiveGame,
    /// The source of an own audio track.
    Track(usize),
}

/// A line of a list. Without an action it is the title of the lines below it.
pub(super) struct Item {
    label: String,
    icon: Option<&'static str>,
    active: bool,
    act: Option<Action>,
}

fn item(label: impl Into<String>, icon: Option<&'static str>, active: bool, act: Action) -> Item {
    Item { label: label.into(), icon, active, act: Some(act) }
}

/// An open list, and the control below which it hangs. The control tells its place in each frame.
pub(super) struct OpenMenu {
    pub menu: Menu,
    pub anchor: Option<R>,
    pub bounds: R,
    pub scroll: f32,
    pub max_scroll: f32,
}

/// The first number in a typed text: "144 fps" gives 144.
pub(super) fn typed_number(t: &str) -> Option<f64> {
    let t = t.trim().replace(',', ".");
    let end = t.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(t.len());
    t[..end].parse::<f64>().ok()
}

impl UiState {
    /// The width of a button for this label, with the same space on both sides.
    pub(super) fn btn_w(&self, c: &Canvas, label: &str, icon: bool) -> f32 {
        let text = if label.is_empty() { 0.0 } else { c.measure(label, 12.5, true).ceil() };
        let ic = if icon { ICON + if label.is_empty() { 0.0 } else { ICON_GAP } } else { 0.0 };
        (text + ic + 26.0).max(CTL)
    }

    /// Icon and label as one group in the middle of `b`. A label that is too long is cut.
    pub(super) fn label_in(&self, c: &mut Canvas, b: R, label: &str, icon: Option<&str>, size: f32, bold: bool, col: C) {
        let Some(ic) = icon else {
            c.text(label, r(b.x + 6.0, b.y, b.w - 12.0, b.h), size, bold, Al::C, col);
            return;
        };
        if label.is_empty() {
            c.icon(ic, b, ICON, col);
            return;
        }
        let tw = (c.measure(label, size, bold).ceil() + 1.0).min(b.w - 16.0 - ICON - ICON_GAP);
        let x = b.x + (b.w - tw - ICON - ICON_GAP) * 0.5;
        c.icon(ic, r(x, b.y, ICON, b.h), ICON, col);
        c.text(label, r(x + ICON + ICON_GAP, b.y, tw, b.h), size, bold, Al::L, col);
    }

    /// Choices in one box, the active one glides smoothly.
    pub(super) fn segments_w(&self, c: &Canvas, items: &[(String, bool, Action)]) -> f32 {
        4.0 + items.iter().map(|i| Self::segment_w(c, &i.0) + 2.0).sum::<f32>()
    }

    fn segment_w(c: &Canvas, label: &str) -> f32 {
        (c.measure(label, 12.5, true).ceil() + 22.0).max(40.0)
    }

    pub(super) fn segments(&mut self, c: &mut Canvas, b: R, items: Vec<(String, bool, Action)>) {
        c.fill(b, 8.0, WELL);
        c.ring(b.grow(-0.5), 7.5, wa(0.11), 1.0);

        let mut rects = Vec::with_capacity(items.len());
        let mut x = b.x + 3.0;
        let mut active_count = 0usize;
        let mut single_active: Option<R> = None;
        for (label, active, _) in &items {
            let s = r(x, b.y + 3.0, Self::segment_w(c, label), b.h - 6.0);
            if *active {
                active_count += 1;
                single_active = Some(s);
            }
            rects.push(s);
            x += s.w + 2.0;
        }

        // Single-select segmented controls get a smoothly gliding active pill!
        let sliding = active_count == 1;
        if let Some(act_r) = single_active.filter(|_| sliding) {
            let seg_key = (self.page, self.section, b.x as i32, b.y as i32);
            let px = self.mo.px(("seg_pill_x", seg_key), act_r.x, 20.0);
            let pw = self.mo.px(("seg_pill_w", seg_key), act_r.w, 20.0);
            let pill = r(px, act_r.y, pw, act_r.h);
            c.fill(pill, 6.0, C(0x303030, 1.0));
            c.ring(pill.grow(-0.5), 5.5, wa(0.24), 1.0);
        }

        for (i, ((label, active, act), s)) in items.into_iter().zip(rects).enumerate() {
            let hov = self.hit(s, act);
            let down = self.is_pressed(s) && hov;
            let h = self.mo.on(("seg", b.x as i32, b.y as i32, i), hov, 12.0);
            let p = self.mo.on(("segp", b.x as i32, b.y as i32, i), down, 9.0);
            let ds = r(s.x, s.y + 0.8 * p, s.w, s.h);
            if active && !sliding {
                c.fill(ds, 6.0, mix(mix(C(0x2e2e2e, 1.0), C(0x383838, 1.0), h), C(0x3f3f3f, 1.0), p));
                c.ring(ds.grow(-0.5), 5.5, wa(0.22 + 0.12 * h), 1.0);
            } else if !active && (h > 0.01 || p > 0.01) {
                c.fill(ds, 6.0, wa(0.08 * h + 0.06 * p));
            } else if active && (h > 0.01 || p > 0.01) {
                c.fill(ds, 6.0, wa(0.05 * h + 0.07 * p));
            }
            c.text(&label, ds, 12.5, active, Al::C, if active { WHITE } else { mix(SUB, WHITE, h) });
        }
    }

    /// A box with a value that the user can click and type over. `text` is what it shows at rest.
    pub(super) fn field(&mut self, c: &mut Canvas, b: R, field: Field, text: &str, dim: bool, tip: &'static str) {
        let editing = self.editing.as_ref().is_some_and(|e| e.field == field);
        let hov = self.hit_ex(b, Action::EditField(field), CursorIcon::Text, Some(tip).filter(|_| !editing));
        let h = self.mo.on(("field", b.x as i32, b.y as i32), hov, 12.0);
        c.fill(b, 8.0, mix(WELL, C(0x111111, 1.0), h));
        let edit = self.editing.as_ref().filter(|e| e.field == field).map(|e| (e.text.clone(), e.fresh));
        let Some((t, fresh)) = edit else {
            c.ring(b.grow(-0.5), 7.5, wa(0.11 + 0.22 * h), 1.0);
            c.text(text, r(b.x + 8.0, b.y, b.w - 16.0, b.h), 12.5, false, Al::C, if dim { mix(DIM, TEXT, h) } else { mix(TEXT, WHITE, h) });
            return;
        };
        c.ring(b.grow(-0.5), 7.5, wa(0.60), 1.0);
        // Long text stays at its end, where the cursor is.
        let mut from = 0;
        while from < t.len() && c.measure(&t[from..], 12.5, false) > b.w - 20.0 {
            from += t[from..].chars().next().map_or(1, char::len_utf8);
        }
        let shown = &t[from..];
        let tw = c.measure(shown, 12.5, false);
        let x = b.x + (b.w - tw) * 0.5;
        if fresh && !shown.is_empty() {
            c.fill(r(x - 3.0, b.y + 7.0, tw + 6.0, b.h - 14.0), 3.0, C(0x3d6fb5, 0.75));
        } else {
            c.fill(r(x + tw + 1.0, b.y + 8.0, 1.5, b.h - 16.0), 0.0, WHITE);
        }
        c.text(shown, r(x, b.y, tw + 4.0, b.h), 12.5, false, Al::L, WHITE);
    }

    /// A box that shows the chosen entry and opens the list.
    pub(super) fn select(&mut self, c: &mut Canvas, b: R, menu: Menu, icon: Option<&str>, label: &str, tip: Option<&'static str>) {
        let open = self.menu.as_ref().is_some_and(|m| m.menu == menu);
        if open {
            if let Some(m) = self.menu.as_mut() {
                m.anchor = Some(b);
            }
        }
        let hov = self.hit_ex(b, Action::OpenMenu(menu), CursorIcon::Pointer, tip.filter(|_| !open)) || open;
        let down = self.is_pressed(b) && hov;
        let h = self.mo.on(("sel", b.x as i32, b.y as i32), hov, 12.0);
        let p = self.mo.on(("selp", b.x as i32, b.y as i32), down, 9.0);
        let db = r(b.x, b.y + 1.0 * p, b.w, b.h);
        c.fill(db, 8.0, mix(mix(C(0x171717, 1.0), C(0x262626, 1.0), h), C(0x2f2f2f, 1.0), p));
        c.ring(db.grow(-0.5), 7.5, wa(0.13 + 0.22 * h + 0.14 * p), 1.0);
        let mut x = db.x + 11.0;
        if let Some(ic) = icon {
            c.icon(ic, r(x, db.y, ICON, db.h), ICON, mix(TEXT, WHITE, h));
            x += ICON + ICON_GAP;
        }
        c.text(label, r(x, db.y, db.right() - 32.0 - x, db.h), 12.5, false, Al::L, mix(TEXT, WHITE, h));
        c.icon(icons::CHEVRON_DOWN, r(db.right() - 26.0, db.y + 1.0 * h, 16.0, db.h), 14.0, mix(SUB, WHITE, h));
    }

    pub(super) fn menu_items(&self, menu: Menu) -> Vec<Item> {
        let devices = |list: &[(String, String)], now: &str, icon: fn(&str) -> &'static str, act: fn(String) -> Action| {
            let mut v = vec![item("System default", Some(icon("")), now.is_empty(), act(String::new()))];
            v.extend(list.iter().map(|d| item(&d.1, Some(icon(&d.1)), d.0 == now, act(d.0.clone()))));
            v
        };
        let s = &self.settings;
        match menu {
            Menu::Sort => SORTS.iter().map(|x| item(x.1, None, s.sort == x.0, Action::SetSort(x.0))).collect(),
            Menu::Date => DATES.iter().enumerate().map(|(i, d)| item(*d, None, s.date == i as u32, Action::SetDate(i as u32))).collect(),
            Menu::Screen => {
                let mut v = vec![item("Auto", None, s.screen.is_empty(), Action::SetScreen(String::new()))];
                v.extend(self.screens.iter().map(|x| item(screen_name(x), None, s.screen == x.id, Action::SetScreen(x.id.clone()))));
                v
            }
            Menu::Sound => devices(&self.out_devs, &s.sound_device, Self::track_icon_for, Action::SetSoundDev),
            Menu::Mic => devices(&self.mic_devs, &s.mic_device, |_| icons::MICROPHONE, Action::SetMicDev),
            Menu::DiscordLimit => share::LIMITS.iter().map(|&(v, l)| item(l, None, s.discord_mb == v, Action::SetDiscordMb(v))).collect(),
            Menu::CompressGame => {
                let mut v = vec![item("All games", None, self.compress_game_filter.is_none(), Action::CompressGameFilter(None))];
                v.extend(self.games_seen.iter().map(|g| {
                    item(g, None, self.compress_game_filter.as_deref() == Some(g.as_str()), Action::CompressGameFilter(Some(g.clone())))
                }));
                v
            }
            Menu::ArchiveGame => {
                let mut v = vec![item("All games", None, self.archive_game_filter.is_none(), Action::ArchiveGameFilter(None))];
                v.extend(self.archive_games_seen.iter().map(|g| {
                    item(g, None, self.archive_game_filter.as_deref() == Some(g.as_str()), Action::ArchiveGameFilter(Some(g.clone())))
                }));
                v
            }
            Menu::Track(i) => {
                let now = s.track_devices.get(i).map_or("", |t| t.as_str());
                let line = |spec: String| {
                    let (label, icon) = self.track_spec_display(&spec);
                    item(label, Some(icon), spec == now, Action::SetTrackDev(i, spec))
                };
                let title = |t: &str| Item { label: t.into(), icon: None, active: false, act: None };
                let mut v = vec![title("Outputs"), line(String::new()), line("auto:voice".into())];
                v.extend(self.out_devs.iter().map(|d| line(format!("sink:{}", d.0))));
                v.extend([title("Microphones"), line("mic:".into())]);
                v.extend(self.mic_devs.iter().map(|d| line(format!("mic:{}", d.0))));
                v
            }
        }
    }

    /// The open list, above everything else on the page.
    pub(super) fn draw_menu(&mut self, c: &mut Canvas) {
        let Some(open) = self.menu.as_ref() else { return };
        // Its control is not on this page any more.
        let Some(a) = open.anchor else {
            self.menu = None;
            return;
        };
        let menu_kind = open.menu;
        let items = self.menu_items(menu_kind);
        let _ = self.hit_ex(r(0.0, 0.0, self.w, self.h), Action::CloseMenu, CursorIcon::Default, None);

        let widest = items.iter().map(|i| c.measure(&i.label, 12.5, true) + if i.icon.is_some() { 24.0 } else { 0.0 }).fold(0.0, f32::max);
        let w = (widest + 58.0).max(a.w).min(420.0).min(self.w - 16.0);
        let full = items.len() as f32 * MENU_ROW;
        let below = self.h - a.bottom() - 18.0;
        let above = a.y - 18.0;
        let up = below < full.min(160.0) && above > below;
        let view = full.min(MENU_MAX as f32 * MENU_ROW).min(if up { above } else { below }.max(MENU_ROW));
        let x = (a.right() - w).clamp(8.0, (self.w - w - 8.0).max(8.0));
        let base_y = if up { a.y - 6.0 - view - 10.0 } else { a.bottom() + 6.0 };

        // Smooth pop-in entrance animation
        let pop = self.mo.to(("menu_pop", menu_kind), 0.0, 1.0, 14.0);
        let slide = (1.0 - pop) * if up { 6.0 } else { -6.0 };
        let b = r(x, base_y + slide, w, view + 10.0);

        let max_scroll = (full - view).max(0.0);
        let m = self.menu.as_mut().unwrap();
        m.bounds = r(x, base_y, w, view + 10.0);
        m.max_scroll = max_scroll;
        m.scroll = m.scroll.clamp(0.0, max_scroll);
        let scroll = m.scroll;

        c.set_alpha(0.30 + 0.70 * pop);
        c.shadow(b, 10.0, 18.0, 0.72);
        c.fill(b, 10.0, C(0x1a1a1a, 1.0));
        c.ring(b.grow(-0.5), 9.5, wa(0.22), 1.0);
        let list = r(b.x + 5.0, b.y + 5.0, b.w - 10.0, view);
        let _ = self.hit_ex(b, Action::Nop, CursorIcon::Default, None);
        c.set_clip(Some(list));
        self.hit_clip = Some(list);
        for (i, Item { label, icon, active, act }) in items.into_iter().enumerate() {
            let row = r(list.x, list.y + i as f32 * MENU_ROW - scroll, list.w, MENU_ROW);
            if row.bottom() <= list.y || row.y >= list.bottom() {
                continue;
            }
            let Some(act) = act else {
                c.text(&label, r(row.x + 10.0, row.y + 3.0, row.w - 20.0, row.h - 3.0), 11.5, true, Al::L, DIM);
                continue;
            };
            let hov = self.hit(row, act);
            let down = self.is_pressed(row) && hov;
            let rh = self.mo.on(("mrow", menu_kind, i), hov, 10.0);
            if rh > 0.01 || down {
                c.fill(row, 6.0, wa(if down { 0.16 } else { 0.10 * rh }));
            }
            let mut x = row.x + 10.0;
            if let Some(ic) = icon {
                c.icon(ic, r(x, row.y, ICON, row.h), 15.0, if active || rh > 0.5 { WHITE } else { SUB });
                x += ICON + 8.0;
            }
            c.text(&label, r(x, row.y, row.right() - 34.0 - x, row.h), 12.5, active, Al::L, if active || rh > 0.5 { WHITE } else { TEXT });
            if active {
                c.icon(icons::CHECK, r(row.right() - 26.0, row.y, 16.0, row.h), 15.0, WHITE);
            }
        }
        self.hit_clip = None;
        c.set_clip(None);
        if max_scroll > 1.0 {
            let th = (view * view / full).max(24.0);
            c.fill(r(b.right() - 5.0, list.y + scroll / max_scroll * (view - th), 3.0, th), 1.5, wa(0.30));
        }
        c.set_alpha(1.0);
    }

    // ---------------------------------------------------------------- Typed values

    /// What the field starts with when the user clicks it: the bare value.
    fn field_start(&self, f: Field) -> String {
        let s = &self.settings;
        match f {
            Field::KeyLength(i) => s.keys().get(i).map_or(String::new(), |k| fmt_len(k.seconds)),
            Field::Fps => s.fps.to_string(),
            Field::Height => if s.height == 0 { String::new() } else { s.height.to_string() },
            Field::Quality => s.quality.to_string(),
            Field::Scale => format!("{}", (self.effective_scale() / self.os_scale * 100.0).round() as u32),
            Field::MicVolume => s.mic_volume.to_string(),
            Field::LimitGb => if s.limit_gb == 0 { String::new() } else { s.limit_gb.to_string() },
            Field::DiscordMb => s.discord_mb.to_string(),
            Field::NameText => settings::name_parts(&s.name).0,
        }
    }

    pub(super) fn edit_field(&mut self, field: Field) {
        self.editing = Some(Edit { field, text: self.field_start(field), fresh: true });
    }

    /// Take over what the user typed. Unchanged or empty text changes nothing.
    pub(super) fn commit_edit(&mut self) {
        let Some(e) = self.editing.take() else { return };
        if e.fresh || (e.text.trim().is_empty() && e.field != Field::NameText) {
            return;
        }
        let before = self.settings.clone();
        if let Err(hint) = self.set_field(e.field, &e.text) {
            self.notify(hint, true);
        } else if self.settings != before {
            self.scale_dirty |= self.settings.ui_scale != before.ui_scale;
            self.save_settings();
        }
    }

    /// Out of range goes to the nearest value that works.
    pub(super) fn set_field(&mut self, f: Field, text: &str) -> Result<(), &'static str> {
        let whole = |lo: u32, hi: u32| typed_number(text).map(|n| (n.round() as u32).clamp(lo, hi)).ok_or("Enter a number");
        let s = &mut self.settings;
        match f {
            Field::KeyLength(i) => {
                let sec = settings::parse_length(text).ok_or("Use seconds or mm:ss (e.g. 45, 1:30)")?;
                let mut ks = s.keys();
                if let Some(k) = ks.get_mut(i) {
                    k.seconds = sec;
                    s.set_keys(ks);
                }
            }
            Field::Fps => {
                s.fps = whole(10, 240)?;
                s.remember_custom_preset();
            }
            // The encoder needs an even number of lines.
            Field::Height => {
                s.height = whole(144, 4320)? & !1;
                s.remember_custom_preset();
            }
            Field::Quality => {
                s.quality = whole(1, 100)?;
                s.remember_custom_preset();
            }
            Field::Scale => s.ui_scale = whole(75, 250)?,
            Field::MicVolume => s.mic_volume = whole(0, 200)?,
            Field::LimitGb => s.limit_gb = whole(0, 100_000)?,
            Field::DiscordMb => s.discord_mb = whole(5, 500)?,
            Field::NameText => {
                let p = settings::name_pattern(text, settings::name_parts(&s.name).1);
                if p.is_empty() {
                    return Err("Clip name needs at least one part");
                }
                s.name = p;
            }
        }
        Ok(())
    }

    /// Returns true when the key was for the field.
    pub(super) fn edit_key(&mut self, key: &WKey) -> bool {
        let ctrl = self.mods.control_key();
        let Some(e) = self.editing.as_mut() else { return false };
        match key {
            WKey::Named(NamedKey::Escape) => self.editing = None,
            WKey::Named(NamedKey::Enter) | WKey::Named(NamedKey::Tab) => self.commit_edit(),
            WKey::Named(NamedKey::Backspace) => {
                if std::mem::take(&mut e.fresh) {
                    e.text.clear();
                } else {
                    e.text.pop();
                }
            }
            WKey::Named(NamedKey::Space) => {
                if std::mem::take(&mut e.fresh) {
                    e.text.clear();
                }
                e.text.push(' ');
            }
            WKey::Character(s) if !ctrl => {
                if std::mem::take(&mut e.fresh) {
                    e.text.clear();
                }
                e.text.push_str(s.as_str());
            }
            _ => {}
        }
        true
    }
}

pub(super) fn screen_name(s: &screens::Screen) -> String {
    format!("{} · {}x{} @ {} Hz", s.name, s.w, s.h, s.hz)
}
