//! The frame around each page: the icon sidebar (or top-bar tabs) and the recorder controls.

use super::widgets::CTL;
use super::*;

/// Height of the top bar. The controls sit in its middle, so the space above and below them is the same.
pub(super) const BAR: f32 = 52.0;
/// Width of the sidebar with icons only, and with names.
const RAIL: f32 = 68.0;
const RAIL_WIDE: f32 = 204.0;
/// A window that is narrower than this has only the icons.
const ROOM_FOR_WIDE: f32 = 1000.0;
const ITEM: f32 = 44.0;

struct Tab {
    page: Page,
    icon: &'static str,
    name: &'static str,
    /// The name and the shortcut, for the label next to the icon.
    tip: &'static str,
    /// At the lower end of the sidebar.
    low: bool,
}

/// All tabs, in their order. A new page needs one line here, both layouts use it.
const TABS: [Tab; 5] = [
    Tab { page: Page::Library, icon: icons::MOVIE, name: "Library", tip: "Library\tCtrl+1", low: false },
    Tab { page: Page::Editor, icon: icons::SCISSORS, name: "Editor", tip: "Editor\tCtrl+2", low: false },
    Tab { page: Page::Compress, icon: icons::STACK_2, name: "Compress", tip: "Compress\tCtrl+5", low: false },
    Tab { page: Page::Values, icon: icons::GAUGE, name: "Stats", tip: "Stats\tCtrl+4", low: true },
    Tab { page: Page::Settings, icon: icons::SETTINGS, name: "Settings", tip: "Settings\tCtrl+3", low: true },
];

impl UiState {
    /// Does the sidebar show names now?
    fn rail_wide(&self) -> bool {
        self.settings.sidebar_wide && self.w >= ROOM_FOR_WIDE
    }

    fn rail_w(&self) -> f32 {
        if self.rail_wide() { RAIL_WIDE } else { RAIL }
    }

    /// The panel that the page is in.
    pub(super) fn main_area(&self) -> R {
        if self.fullscreen {
            return r(0.0, 0.0, self.w, self.h);
        }
        let x = if self.settings.sidebar { self.rail_w() } else { GAP };
        r(x, BAR, self.w - x - GAP, self.h - BAR - GAP)
    }

    fn on_tab(&self, page: Page) -> bool {
        self.page == page || (page == Page::Library && self.page == Page::Viewer)
    }

    pub(super) fn draw_rail(&mut self, c: &mut Canvas) {
        if let Some(ref logo) = self.logo {
            c.image(logo, r((RAIL - 30.0) * 0.5, (BAR - 30.0) * 0.5, 30.0, 30.0), 0.0);
        }
        let x = (RAIL - ITEM) * 0.5;
        let wide = self.rail_wide();
        let full = self.rail_w();
        if wide {
            c.text("Quantize", r(RAIL, 0.0, full - RAIL - 8.0, BAR), 16.0, true, Al::L, TEXT);
        }
        let step = ITEM + 8.0;
        let low = TABS.iter().filter(|t| t.low).count() as f32;
        let mut top = BAR;
        let mut bottom = self.h - GAP - low * step + 8.0;
        let mut active_cy = None;

        for t in &TABS {
            let y = if t.low { &mut bottom } else { &mut top };
            let b = r(x, *y, full - 2.0 * x, ITEM);
            *y += step;
            let active = self.on_tab(t.page);
            if active {
                active_cy = Some(b.y + ITEM * 0.5);
            }
            // The whole width of the sidebar takes the click, so the edge of the screen works too.
            let area = r(0.0, b.y - 4.0, full, step);
            let hov = if wide { self.hit(area, Action::Page(t.page)) } else { self.hit_side(area, Action::Page(t.page), t.tip) };
            let down = self.is_pressed(area) && hov;
            let h = self.mo.on(("rail", t.name), hov, 16.0);
            let p = self.mo.on(("railp", t.name), down, 9.0);
            let on = self.mo.on(("rail on", t.name), active, 24.0);
            let k = h.max(on);
            let db = r(b.x, b.y + 1.0 * p, b.w, b.h);
            let bg = mix(mix(C(0x141414, 1.0), C(0x232323, 1.0), h), C(0x2e2e2e, 1.0), on);
            let bg = mix(bg, C(0x363636, 1.0), p * 0.65);
            let col = mix(SUB, WHITE, k);
            if wide {
                c.fill(db, 11.0, C(bg.0, k));
                if k > 0.05 {
                    c.ring(db.grow(-0.5), 10.5, wa((0.08 * h + 0.12 * on + 0.14 * p).min(0.32)), 1.0);
                }
                c.text(t.name, r(db.x + ITEM + 4.0, db.y, 76.0, ITEM), 14.0, active, Al::L, col);
                if let Some((_, keys)) = t.tip.split_once('\t') {
                    c.text(keys, r(db.right() - 60.0, db.y, 48.0, ITEM), 11.5, false, Al::R, C(SUB.0, h * 0.85));
                }
            } else {
                let rad = 22.0 - 9.0 * k;
                c.fill(db, rad, bg);
                if k > 0.05 {
                    c.ring(db.grow(-0.5), (rad - 0.5).max(0.0), wa((0.12 * h + 0.14 * on + 0.16 * p).min(0.36)), 1.0);
                }
            }
            c.icon(t.icon, r(db.x, db.y, ITEM, ITEM), 21.0 + 0.8 * h - 0.6 * p, col);
            // Subtle hover pip at the left edge for non-active hovered tabs
            if !active && h > 0.05 {
                let len = 14.0 * h;
                c.fill(r(-4.0, b.y + (ITEM - len) * 0.5, 8.0, len), 4.0, wa(0.65 * h));
            }
        }

        // Smoothly gliding active edge indicator pill
        if let Some(target_cy) = active_cy {
            let cy = self.mo.px("rail_active_cy", target_cy, 22.0);
            c.fill(r(-4.0, cy - 14.0, 8.0, 28.0), 4.0, WHITE);
        }
    }

    pub(super) fn draw_topbar(&mut self, c: &mut Canvas) {
        let main = self.main_area();
        let y = (BAR - CTL) * 0.5;
        let left = if self.settings.sidebar {
            let name = match self.page {
                Page::Viewer => "Library",
                p => TABS.iter().find(|t| t.page == p).map_or("", |t| t.name),
            };
            let mut x = main.x;
            if self.w >= ROOM_FOR_WIDE {
                let wide = self.settings.sidebar_wide;
                let (icon, tip) = if wide {
                    (icons::LAYOUT_SIDEBAR_LEFT_COLLAPSE, "Collapse sidebar\tCtrl+B")
                } else {
                    (icons::LAYOUT_SIDEBAR_LEFT_EXPAND, "Expand sidebar\tCtrl+B")
                };
                self.btn_tip(c, r(x, y, CTL, CTL), "", Some(icon), false, false, Action::SetSidebar(true, !wide), Some(tip));
                x += CTL + 12.0;
            } else {
                x += 4.0;
            }
            let tw = c.measure(name, 16.0, true) + 4.0;
            c.text(name, r(x, y, tw, CTL), 16.0, true, Al::L, TEXT);
            x + tw
        } else {
            self.draw_tabs(c, main.x + 4.0, y)
        };
        self.draw_recorder(c, left + 16.0, main.right(), y);
    }

    /// The other layout: logo, name and tabs in the top bar. Returns where it ends.
    fn draw_tabs(&mut self, c: &mut Canvas, x: f32, y: f32) -> f32 {
        if let Some(ref logo) = self.logo {
            c.image(logo, r(x, (BAR - 28.0) * 0.5, 28.0, 28.0), 0.0);
        }
        let short = self.w < 1040.0;
        let mut x = x + 38.0;
        if !short {
            let tw = c.measure("Quantize", 16.0, true) + 4.0;
            c.text("Quantize", r(x, y, tw, CTL), 16.0, true, Al::L, TEXT);
            x += tw + 20.0;
        }
        for t in &TABS {
            let label = if short { "" } else { t.name };
            let w = self.btn_w(c, label, true).max(40.0);
            self.btn_tip(c, r(x, y, w, CTL), label, Some(t.icon), self.on_tab(t.page), false, Action::Page(t.page), Some(t.tip));
            x += w + 8.0;
        }
        x
    }

    /// Status and buttons of the recorder, from the right edge to the left. `left` is where the free space starts.
    fn draw_recorder(&mut self, c: &mut Canvas, left: f32, right: f32, y: f32) {
        let filming = self.film_ms > 0;
        let on = self.daemon_state == 2;
        let paused = self.daemon_state == PAUSED;
        let off = self.daemon_state == 0;

        let mut x = right - 40.0;
        self.btn_tip(
            c,
            r(x, y, 40.0, CTL),
            "",
            Some(if paused { icons::PLAYER_PLAY } else { icons::PLAYER_PAUSE }),
            paused,
            false,
            Action::TogglePause,
            Some(if paused { "Resume replay" } else { "Pause replay" }),
        );
        x -= 48.0;
        self.btn_tip(
            c,
            r(x, y, 40.0, CTL),
            "",
            Some(if filming { icons::PLAYER_STOP } else { icons::PLAYER_RECORD }),
            filming,
            false,
            Action::ToggleRecord,
            Some(if filming { "Stop recording" } else { "Start recording" }),
        );
        let label = if x - left < 300.0 { "" } else { "Save clip" };
        let w = self.btn_w(c, label, true).max(40.0);
        x -= w + 8.0;
        self.btn_tip(c, r(x, y, w, CTL), label, Some(icons::DOWNLOAD), false, on, Action::SaveClip, Some("Save replay clip"));

        let txt = if filming {
            format!("REC {}", clock((self.film_ms / 1000) as f64))
        } else if on {
            format!("Replay · {}s", self.filled_ms / 1000)
        } else if paused {
            "Paused".into()
        } else if self.daemon_state == WAITING {
            "Waiting for game".into()
        } else if self.daemon_state == 3 {
            "No signal".into()
        } else {
            "Start replay".into()
        };
        let tw = c.measure(&txt, 12.5, true).ceil() + 1.0;
        let pw = self.mo.px("pill_w", (tw + 16.0 + 28.0).max(96.0), 20.0);
        x -= pw + 8.0;
        if x < left {
            return;
        }
        let pill = r(x, y, pw, CTL);
        let (act, tip) = if off {
            (Action::StartDaemon, "Start background recorder")
        } else {
            (Action::Page(Page::Values), "Recorder stats")
        };
        let hov = self.hit_ex(pill, act, CursorIcon::Pointer, Some(tip));
        let down = self.is_pressed(pill) && hov;
        let h = self.mo.on("pill_hov", hov, 12.0);
        let p = self.mo.on("pill_prs", down, 9.0);
        let dp = r(pill.x, pill.y + 1.0 * p, pill.w, pill.h);

        let bg = if filming {
            mix(C(0x3a1413, 1.0), C(0x4a1918, 1.0), h)
        } else {
            mix(mix(C(0x161616, 1.0), C(0x242424, 1.0), h), C(0x2d2d2d, 1.0), p)
        };
        c.fill(dp, CTL * 0.5, bg);
        let border = if filming {
            C(RED.0, 0.55 + 0.25 * h)
        } else {
            wa(0.13 + 0.18 * h + 0.12 * p)
        };
        c.ring(dp.grow(-0.5), CTL * 0.5 - 0.5, border, 1.0);

        let dot = if filming { RED } else if on { GREEN } else if paused { AMBER } else { DIM };
        let gx = dp.x + (dp.w - tw - 16.0) * 0.5;
        let dot_cy = dp.y + CTL * 0.5;
        if filming && !self.mo.still {
            let pulse = 0.5 + 0.5 * (self.pulse_clock.elapsed().as_secs_f32() * 4.5).sin();
            c.circle(gx + 4.0, dot_cy, 6.0 + 2.0 * pulse, C(RED.0, 0.22 * (1.0 - 0.5 * pulse)));
            self.mo.busy = true;
        } else if on {
            c.circle(gx + 4.0, dot_cy, 6.5, C(GREEN.0, 0.14 + 0.08 * h));
        }
        c.circle(gx + 4.0, dot_cy, 4.0, dot);
        c.text(&txt, r(gx + 16.0, dp.y, tw, CTL), 12.5, true, Al::L, if filming { RED } else { mix(TEXT, WHITE, h) });
    }
}
