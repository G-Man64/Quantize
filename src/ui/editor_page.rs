//! Reworked Video Editor: precision timeline with zoom & pan, ergonomic start/end handles,
//! mark-in/mark-out buttons, frame-accurate live scrubbing HUD, playback speed & loop controls,
//! trim undo/redo, estimated file size readout, and keyboard shortcuts cheatsheet.

use super::*;

/// Minimum allowed trimmed clip length in seconds.
pub(super) const MIN_TRIM_SEC: f64 = 0.1;
pub(super) const MAX_EDITOR_ZOOM: f64 = 16.0;
pub(super) const SPEED_STEPS: [f64; 5] = [0.25, 0.5, 1.0, 2.0, 4.0];

/// Format ruler ticks cleanly (e.g. `0:05`, `0:04.5`, `0:04.25`).
fn ruler_label(s: f64, step: f64) -> String {
    let s = s.max(0.0);
    if step < 0.25 {
        clock_precise(s)
    } else if step < 1.0 {
        let tenths = (s * 10.0).round() as u64;
        let d = tenths % 10;
        let secs = tenths / 10;
        if secs >= 3600 {
            format!("{}:{:02}:{:02}.{}", secs / 3600, secs / 60 % 60, secs % 60, d)
        } else {
            format!("{}:{:02}.{}", secs / 60, secs % 60, d)
        }
    } else {
        clock(s)
    }
}

/// Format speed multiplier cleanly (`0.25×`, `0.5×`, `1×`, `2×`, `4×`, `-2×`).
pub(super) fn speed_label(speed: f64) -> String {
    if (speed - speed.round()).abs() < 0.01 {
        format!("{}×", speed.round() as i32)
    } else if ((speed * 2.0) - (speed * 2.0).round()).abs() < 0.01 {
        format!("{:.1}×", speed)
    } else {
        format!("{:.2}×", speed)
    }
}

/// Choose a clean ruler tick interval so major ticks sit ~80–130 px apart.
fn choose_tick_step(view_dur: f64, width: f32) -> (f64, usize) {
    let target_ticks = (width / 96.0).max(2.0) as f64;
    let raw = view_dur / target_ticks;
    const STEPS: &[(f64, usize)] = &[
        (0.1, 2),
        (0.2, 2),
        (0.5, 5),
        (1.0, 5),
        (2.0, 4),
        (5.0, 5),
        (10.0, 5),
        (15.0, 3),
        (30.0, 3),
        (60.0, 4),
        (120.0, 4),
        (300.0, 5),
    ];
    for &(st, sub) in STEPS {
        if st >= raw {
            return (st, sub);
        }
    }
    (600.0, 5)
}

impl UiState {
    /// Visible `[view_start, view_end]` seconds on the editor timeline for the current zoom/pan.
    pub(super) fn editor_view_window(&self, dur: f64) -> (f64, f64) {
        let dur = dur.max(0.1);
        let zoom = self.editor_zoom.clamp(1.0, MAX_EDITOR_ZOOM);
        let view_dur = (dur / zoom).clamp(0.25_f64.min(dur), dur);
        let start = self.editor_view_start.clamp(0.0, (dur - view_dur).max(0.0));
        (start, (start + view_dur).min(dur))
    }

    /// Map a video timestamp `t` to a screen X coordinate inside timeline `tl`.
    pub(super) fn editor_time_to_x(&self, tl: R, t: f64, dur: f64) -> f32 {
        let (vs, ve) = self.editor_view_window(dur);
        let span = (ve - vs).max(0.001);
        tl.x + ((t - vs) / span) as f32 * tl.w
    }

    /// Map a screen X coordinate inside timeline `tl` to a video timestamp.
    pub(super) fn editor_x_to_time(&self, tl: R, x: f32, dur: f64) -> f64 {
        let (vs, ve) = self.editor_view_window(dur);
        let frac = ((x - tl.x) / tl.w.max(1.0)).clamp(0.0, 1.0) as f64;
        (vs + frac * (ve - vs)).clamp(0.0, dur)
    }

    /// Keep a timestamp visible inside the zoomed timeline viewport (with soft edge margin).
    pub(super) fn editor_ensure_visible(&mut self, t: f64, dur: f64) {
        if self.editor_zoom <= 1.01 {
            self.editor_view_start = 0.0;
            return;
        }
        let (vs, ve) = self.editor_view_window(dur);
        let span = (ve - vs).max(0.1);
        let margin = span * 0.08;
        if t < vs + margin {
            self.editor_view_start = (t - margin).clamp(0.0, (dur - span).max(0.0));
        } else if t > ve - margin {
            self.editor_view_start = (t + margin - span).clamp(0.0, (dur - span).max(0.0));
        }
    }

    /// Zoom timeline smoothly around an anchor timestamp (`anchor_t` stays at the same screen fraction).
    pub(super) fn editor_zoom_around(&mut self, factor: f64, anchor_t: f64) {
        let Some(dur) = self.player.as_ref().map(|p| p.duration) else { return };
        let (old_s, old_e) = self.editor_view_window(dur);
        let old_span = (old_e - old_s).max(0.001);
        let frac = ((anchor_t - old_s) / old_span).clamp(0.0, 1.0);
        let next_zoom = (self.editor_zoom * factor).clamp(1.0, MAX_EDITOR_ZOOM);
        self.editor_zoom = if next_zoom < 1.04 { 1.0 } else { next_zoom };
        let new_span = (dur / self.editor_zoom).clamp(0.25_f64.min(dur), dur);
        self.editor_view_start = (anchor_t - frac * new_span).clamp(0.0, (dur - new_span).max(0.0));
    }

    /// Record the current `(trim_a, trim_b)` onto the undo stack before a trim mutation.
    pub(super) fn editor_push_undo(&mut self, a: f64, b: f64) {
        if self.editor_undo.last().is_some_and(|&(pa, pb)| (pa - a).abs() < 0.001 && (pb - b).abs() < 0.001) {
            return;
        }
        self.editor_undo.push((a, b));
        if self.editor_undo.len() > 64 {
            self.editor_undo.remove(0);
        }
        self.editor_redo.clear();
    }

    /// Apply a new `(trim_a, trim_b)` pair cleanly and sync the player's loop bounds.
    pub(super) fn editor_set_trim(&mut self, a: f64, b: f64) {
        let Some(ref mut pl) = self.player else { return };
        let dur = pl.duration.max(0.1);
        let min_span = MIN_TRIM_SEC.min(dur);
        let a = a.clamp(0.0, (dur - min_span).max(0.0));
        let b = b.clamp((a + min_span).min(dur), dur);
        self.trim_a = a;
        self.trim_b = b;
        pl.loop_a = a;
        pl.loop_b = b;
        pl.sync_audio(None);
    }

    /// Set clip start (`trim_a`) at the current playhead position.
    pub(super) fn editor_mark_in_here(&mut self) {
        let Some((pos, dur)) = self.player.as_ref().map(|p| (p.pos, p.duration)) else { return };
        let min_span = MIN_TRIM_SEC.min(dur);
        let (old_a, old_b) = (self.trim_a, self.trim_b);
        let new_a = pos.clamp(0.0, (dur - min_span).max(0.0));
        let new_b = if new_a >= old_b - min_span {
            (new_a + min_span).min(dur)
        } else {
            old_b
        };
        if (new_a - old_a).abs() > 0.001 || (new_b - old_b).abs() > 0.001 {
            self.editor_push_undo(old_a, old_b);
            self.editor_set_trim(new_a, new_b);
        }
    }

    /// Set clip end (`trim_b`) at the current playhead position.
    pub(super) fn editor_mark_out_here(&mut self) {
        let Some((pos, dur)) = self.player.as_ref().map(|p| (p.pos, p.duration)) else { return };
        let min_span = MIN_TRIM_SEC.min(dur);
        let (old_a, old_b) = (self.trim_a, self.trim_b);
        let new_b = pos.clamp(min_span.min(dur), dur);
        let new_a = if new_b <= old_a + min_span {
            (new_b - min_span).max(0.0)
        } else {
            old_a
        };
        if (new_a - old_a).abs() > 0.001 || (new_b - old_b).abs() > 0.001 {
            self.editor_push_undo(old_a, old_b);
            self.editor_set_trim(new_a, new_b);
        }
    }

    /// Undo the previous trim adjustment.
    pub(super) fn editor_undo_trim(&mut self) -> bool {
        let Some((a, b)) = self.editor_undo.pop() else { return false };
        self.editor_redo.push((self.trim_a, self.trim_b));
        self.editor_set_trim(a, b);
        if let Some(ref mut pl) = self.player {
            if pl.pos < a || pl.pos > b {
                pl.seek(a);
            }
        }
        true
    }

    /// Redo a previously undone trim adjustment.
    pub(super) fn editor_redo_trim(&mut self) -> bool {
        let Some((a, b)) = self.editor_redo.pop() else { return false };
        self.editor_undo.push((self.trim_a, self.trim_b));
        self.editor_set_trim(a, b);
        if let Some(ref mut pl) = self.player {
            if pl.pos < a || pl.pos > b {
                pl.seek(a);
            }
        }
        true
    }

    /// Draw the reworked Editor view.
    pub(super) fn draw_editor(&mut self, c: &mut Canvas, area: R) {
        let Some(pl) = self.player.as_ref() else {
            self.page = Page::Library;
            return;
        };
        let (path, vw, vh, vfps, hw, dur, pos, playing, speed, muted, vol, gain, loop_mode, parts_present, part_gains, part_names, part_codecs, track_count) = (
            pl.path.clone(),
            pl.w,
            pl.h,
            pl.fps,
            pl.hw_decoder.clone(),
            pl.duration.max(0.1),
            pl.pos,
            pl.playing,
            pl.speed,
            pl.muted,
            pl.volume,
            pl.gain,
            pl.loop_mode,
            pl.parts_present,
            pl.part_gains,
            pl.part_names.clone(),
            pl.part_codecs.clone(),
            pl.track_count,
        );

        // Auto-collapse the inner clip sidebar on narrow windows so editor controls always fit cleanly
        let show_side = self.settings.column && area.w >= 860.0;
        let side_w = if show_side { 224.0 } else { 0.0 };
        self.editor_sidebar_rect = R::default();
        if show_side {
            let side = r(area.x + 14.0, area.y + 14.0, side_w - 14.0, area.h - 28.0);
            self.editor_sidebar_rect = side;
            c.fill(side, 10.0, WELL);
            c.ring(side.grow(-0.5), 9.5, wa(0.08), 1.0);
            let clips = self.editor_clips();
            let active_idx = clips.iter().position(|cl| cl.path == path);
            let count_txt = match active_idx {
                Some(i) => format!("{}/{}", i + 1, clips.len()),
                None => format!("{}", clips.len()),
            };
            c.text("Raw clips", r(side.x + 12.0, side.y + 8.0, side.w - 64.0, 22.0), 13.0, true, Al::L, SUB);
            c.text(&count_txt, r(side.right() - 62.0, side.y + 8.0, 50.0, 22.0), 11.5, false, Al::R, DIM);

            let list = r(side.x + 4.0, side.y + 34.0, side.w - 8.0, (side.h - 40.0).max(1.0));
            let row_h = 34.0;
            let content_h = clips.len() as f32 * row_h;
            self.editor_sidebar_max = (content_h - list.h).max(0.0);
            self.editor_sidebar_target = self.editor_sidebar_target.clamp(0.0, self.editor_sidebar_max);
            self.editor_sidebar_scroll = self.editor_sidebar_scroll.clamp(0.0, self.editor_sidebar_max);

            c.set_clip(Some(list));
            self.hit_clip = Some(list);
            let sb_w = if self.editor_sidebar_max > 1.0 { 14.0 } else { 0.0 };
            for (idx, cl) in clips.iter().enumerate() {
                let y = list.y + idx as f32 * row_h - self.editor_sidebar_scroll;
                if y + row_h < list.y || y > list.bottom() {
                    continue;
                }
                let row = r(list.x + 2.0, y + 1.0, (list.w - 4.0 - sb_w).max(1.0), row_h - 4.0);
                let active = cl.path == path;
                let queued = self.compress_selected.contains(&cl.path);
                let is_cut = cl.kind == media::ClipKind::Cut;
                let hov = self.hit(row, Action::EditClip(cl.path.clone()));
                let down = self.is_pressed(row) && hov;
                let rh = self.mo.on(("ed_row", idx), hov, 12.0);
                if active || rh > 0.02 {
                    let bg = if active {
                        mix(C(0x262626, 1.0), C(0x303030, 1.0), rh)
                    } else if down {
                        C(0x2c2c2c, 1.0)
                    } else {
                        C(0x1f1f1f, rh)
                    };
                    c.fill(row, 6.0, bg);
                }
                let mut text_x = row.x + 8.0;
                if queued || is_cut {
                    c.circle(text_x + 3.0, row.y + row.h * 0.5, 3.0, if queued { GREEN } else { AMBER });
                    text_x += 10.0;
                }
                let dur_str = cl.len.map(clock).unwrap_or_default();
                let dur_w = if dur_str.is_empty() { 0.0 } else { 38.0 };
                c.text(
                    &cl.name(),
                    r(text_x, row.y, (row.right() - text_x - 6.0 - dur_w).max(10.0), row.h),
                    12.0,
                    active,
                    Al::L,
                    if active { WHITE } else { mix(SUB, WHITE, rh) },
                );
                if !dur_str.is_empty() {
                    c.text(&dur_str, r(row.right() - dur_w - 4.0, row.y, dur_w, row.h), 11.0, false, Al::R, DIM);
                }
            }
            c.set_clip(None);
            self.hit_clip = None;
            if self.editor_sidebar_max > 1.0 {
                self.scrollbar(
                    c,
                    r(list.right() - 6.0, list.y, 6.0, list.h),
                    list.h,
                    self.editor_sidebar_scroll,
                    self.editor_sidebar_max,
                    Action::ScrollBarEditorSide,
                );
            }
        }

        // Main editor column geometry
        let ex = area.x + side_w + 14.0;
        let ew = area.w - side_w - 28.0;

        // Vertical layout budget below video preview:
        // top pad 14 + gap 10 + row1 32 + gap 8 + timeline 118 + gap 10 + row2 32 + bot pad 14 = 238px
        let vid_h = (area.h - 238.0).max(140.0);
        let vid = r(ex, area.y + 14.0, ew, vid_h);

        // Video Preview Well
        c.fill(vid, 10.0, C(0x050505, 1.0));
        let ar = vw.max(1) as f32 / vh.max(1) as f32;
        let (mut dw, mut dh) = (vid.w, vid.w / ar);
        if dh > vid.h {
            dh = vid.h;
            dw = dh * ar;
        }
        let dst = r(vid.x + (vid.w - dw) * 0.5, vid.y + (vid.h - dh) * 0.5, dw, dh);
        if self.gpu_video {
            c.punch_hole(dst, 8.0);
            self.video_rect = Some((dst, 8.0));
        } else if let Some(img) = self.player.as_mut().and_then(|p| p.refresh_rgba_fallback(1920)) {
            c.image(&img, dst, 8.0);
        }
        let _ = self.hit(vid, Action::PlayPause);
        self.draw_player_overlays(c, vid);

        // Live preview HUD badge (shown during active scrubbing/trim dragging or non-1x speed)
        let drag_hud: Option<(String, C)> = match self.dragging {
            Some(Action::DragTrimA) => Some((format!("Start  {}  ·  {:.2}s clip", clock_precise(self.trim_a), (self.trim_b - self.trim_a).max(0.0)), GREEN)),
            Some(Action::DragTrimB) => Some((format!("End  {}  ·  {:.2}s clip", clock_precise(self.trim_b), (self.trim_b - self.trim_a).max(0.0)), AMBER)),
            Some(Action::DragTrimRegion) => Some((format!("Move  {} – {}  ({:.2}s)", clock_precise(self.trim_a), clock_precise(self.trim_b), (self.trim_b - self.trim_a).max(0.0)), WHITE)),
            Some(Action::SeekBar) => {
                let frame_no = (pos * vfps.max(1.0)).round() as u64;
                Some((format!("{}  ·  f{frame_no}", clock_precise(pos)), WHITE))
            }
            _ if playing && (speed - 1.0).abs() > 0.01 => {
                let lbl = if speed < 0.0 {
                    format!("REW {}", speed_label(-speed))
                } else {
                    format!("{} speed", speed_label(speed))
                };
                Some((lbl, AMBER))
            }
            _ => None,
        };
        if let Some((ref hud_txt, accent)) = drag_hud {
            let hw_box = (c.measure(hud_txt, 12.0, true) + 28.0).min(vid.w - 24.0);
            let hb = r(vid.x + (vid.w - hw_box) * 0.5, vid.y + 12.0, hw_box, 28.0);
            c.fill(hb, 8.0, C(0x0c0c0c, 0.86));
            c.ring(hb.grow(-0.5), 7.5, C(accent.0, 0.55), 1.0);
            c.circle(hb.x + 11.0, hb.y + hb.h * 0.5, 3.5, accent);
            c.text(hud_txt, r(hb.x + 18.0, hb.y, hb.w - 24.0, hb.h), 12.0, true, Al::C, TEXT);
        }

        // ---------------------------------------------------------------- Row 1: Transport + Start/End Marking + Speed/Loop/Zoom
        let r1y = vid.bottom() + 10.0;
        let compact = ew < 940.0;
        let trimmed = self.trim_a > 0.01 || self.trim_b < dur - 0.01;

        // Right cluster of Row 1 (laid out right-to-left so we know exact boundary)
        let mut r1x = ex + ew;
        r1x -= 32.0;
        self.btn_tip(
            c,
            r(r1x, r1y, 32.0, CTL),
            "",
            Some(icons::KEYBOARD),
            self.editor_shortcuts_open,
            false,
            Action::ToggleShortcuts,
            Some("Keyboard shortcuts\t?"),
        );
        r1x -= 36.0;
        self.btn_tip(c, r(r1x, r1y, 30.0, CTL), "", Some(icons::ZOOM_IN), false, false, Action::ZoomTimeline(1.5), Some("Zoom in timeline\t+"));
        let zlbl = format!("{}%", (self.editor_zoom * 100.0).round() as u32);
        let zw = if self.editor_zoom >= 9.95 { 50.0 } else { 46.0 };
        r1x -= zw + 4.0;
        self.btn_tip(
            c,
            r(r1x, r1y, zw, CTL),
            &zlbl,
            None,
            self.editor_zoom > 1.01,
            false,
            Action::ResetZoom,
            Some("Reset timeline zoom\t\\"),
        );
        r1x -= 34.0;
        self.btn_tip(c, r(r1x, r1y, 30.0, CTL), "", Some(icons::ZOOM_OUT), false, false, Action::ZoomTimeline(1.0 / 1.5), Some("Zoom out timeline\t-"));
        r1x -= 40.0;
        let (loop_icon, loop_active, loop_tip) = match loop_mode {
            media::LoopMode::LoopSelection => (icons::REPEAT, true, "Looping clip selection · click for play once\tB"),
            media::LoopMode::PlayOnce => (icons::REPEAT_ONCE, true, "Play selection once & pause · click for full video\tB"),
            media::LoopMode::FullVideo => (icons::REPEAT, false, "Playing full video · click to loop selection\tB"),
        };
        self.btn_tip(
            c,
            r(r1x, r1y, 32.0, CTL),
            "",
            Some(loop_icon),
            loop_active,
            false,
            Action::ToggleLoopSelection,
            Some(loop_tip),
        );
        let sp_lbl = if speed < 0.0 { format!("-{}", speed_label(-speed)) } else { speed_label(speed) };
        r1x -= 48.0;
        self.btn_tip(
            c,
            r(r1x, r1y, 44.0, CTL),
            &sp_lbl,
            None,
            (speed - 1.0).abs() > 0.01,
            false,
            Action::CycleSpeed,
            Some("Playback speed (J/K/L shuttle)"),
        );
        let r1_right_limit = r1x - 8.0;

        // Left cluster of Row 1
        let mut x = ex;
        if area.w >= 860.0 {
            self.btn_tip(
                c,
                r(x, r1y, 32.0, CTL),
                "",
                Some(if self.settings.column { icons::LAYOUT_SIDEBAR_LEFT_COLLAPSE } else { icons::LAYOUT_SIDEBAR_LEFT_EXPAND }),
                false,
                false,
                Action::ToggleSidebar,
                Some("Toggle clip list"),
            );
            x += 38.0;
        }
        self.btn_tip(
            c,
            r(x, r1y, 30.0, CTL),
            "",
            Some(icons::PLAYER_SKIP_BACK_FILLED),
            false,
            false,
            Action::PrevClip,
            Some("Previous clip\tShift+N / Ctrl+Up"),
        );
        x += 34.0;
        self.btn_tip(
            c,
            r(x, r1y, 30.0, CTL),
            "",
            Some(icons::PLAYER_SKIP_FORWARD_FILLED),
            false,
            false,
            Action::NextClip,
            Some("Next clip\tN / Ctrl+Down"),
        );
        x += 36.0;
        self.btn_tip(
            c,
            r(x, r1y, 36.0, CTL),
            "",
            Some(if playing { icons::PLAYER_PAUSE_FILLED } else { icons::PLAYER_PLAY_FILLED }),
            false,
            true,
            Action::PlayPause,
            Some("Play / Pause\tSpace / K"),
        );
        x += 42.0;
        if !compact {
            self.btn_tip(c, r(x, r1y, 32.0, CTL), "", Some(icons::CHEVRONS_LEFT), false, false, Action::StepSec(-5.0), Some("Back 5s\tShift+Left"));
            x += 36.0;
        }
        self.btn_tip(c, r(x, r1y, 34.0, CTL), "-1f", None, false, false, Action::StepFrame(-1), Some("Previous frame\t, / Left"));
        x += 38.0;
        self.btn_tip(c, r(x, r1y, 34.0, CTL), "+1f", None, false, false, Action::StepFrame(1), Some("Next frame\t. / Right"));
        x += 38.0;
        if !compact {
            self.btn_tip(c, r(x, r1y, 32.0, CTL), "", Some(icons::CHEVRONS_RIGHT), false, false, Action::StepSec(5.0), Some("Forward 5s\tShift+Right"));
            x += 40.0;
        } else {
            x += 4.0;
        }

        // Start clip here (Set In) & End clip here (Set Out) buttons
        let start_lbl = if compact { "Start" } else { "Start here" };
        let end_lbl = if compact { "End" } else { "End here" };
        let sw = self.btn_w(c, start_lbl, true);
        let end_w = self.btn_w(c, end_lbl, true);
        self.btn_tip(
            c,
            r(x, r1y, sw, CTL),
            start_lbl,
            Some(icons::TRIM_START),
            self.trim_a > 0.01,
            false,
            Action::SetTrimStartHere,
            Some("Start clip at current position\tI"),
        );
        x += sw + 6.0;
        self.btn_tip(
            c,
            r(x, r1y, end_w, CTL),
            end_lbl,
            Some(icons::TRIM_END),
            self.trim_b < dur - 0.01,
            false,
            Action::SetTrimEndHere,
            Some("End clip at current position\tO"),
        );
        x += end_w + 6.0;

        // Preview selection button (when space permits)
        if x + 36.0 <= r1_right_limit {
            self.btn_tip(
                c,
                r(x, r1y, 32.0, CTL),
                "",
                Some(icons::PLAYER_PLAY),
                false,
                false,
                Action::PreviewTrim,
                Some("Play from clip start\tP"),
            );
            x += 38.0;
        }
        // Reset trim button (when trimmed and space permits)
        if trimmed && x + 36.0 <= r1_right_limit {
            self.btn_tip(c, r(x, r1y, 32.0, CTL), "", Some(icons::REFRESH), false, false, Action::ResetTrim, Some("Reset trim to full clip\tR"));
            x += 38.0;
        }
        // Trim Undo / Redo buttons (when available and space permits)
        if !self.editor_undo.is_empty() && x + 36.0 <= r1_right_limit {
            self.btn_tip(c, r(x, r1y, 32.0, CTL), "", Some(icons::ARROW_BACK_UP), false, false, Action::EditorUndo, Some("Undo trim\tCtrl+Z"));
            x += 36.0;
        }
        if !self.editor_redo.is_empty() && x + 36.0 <= r1_right_limit {
            self.btn_tip(c, r(x, r1y, 32.0, CTL), "", Some(icons::ARROW_FORWARD_UP), false, false, Action::EditorRedo, Some("Redo trim\tCtrl+Shift+Z"));
        }

        // ---------------------------------------------------------------- Timeline Deck (Ruler + Filmstrip + Waveform + Pan Bar)
        let tl_top = r1y + CTL + 8.0;
        let ruler = r(ex, tl_top, ew, 22.0);
        let body = r(ex, ruler.bottom(), ew, 84.0);
        let full_track = r(ex, tl_top, ew, ruler.h + body.h);
        let pan_bar = r(ex, body.bottom() + 4.0, ew, 8.0);
        self.track = full_track;
        self.editor_pan_bar = pan_bar;

        let (vs, ve) = self.editor_view_window(dur);
        let view_dur = (ve - vs).max(0.01);

        // Background container
        c.fill(full_track, 8.0, C(0x090909, 1.0));
        c.fill(ruler, 6.0, C(0x131313, 1.0));
        c.line(ruler.x, ruler.bottom(), ruler.right(), ruler.bottom(), wa(0.09), 1.0);

        // Adaptive Time Ruler ticks & labels
        let (major_step, sub_div) = choose_tick_step(view_dur, ruler.w);
        let minor_step = major_step / sub_div as f64;
        let first_minor = (vs / minor_step).floor() as i64;
        let last_minor = (ve / minor_step).ceil() as i64;
        c.set_clip(Some(ruler));
        for k in first_minor..=last_minor {
            let t = k as f64 * minor_step;
            if t < vs - 0.001 || t > ve + 0.001 {
                continue;
            }
            let tx = self.editor_time_to_x(full_track, t, dur);
            let is_major = k % sub_div as i64 == 0;
            if is_major {
                c.line(tx, ruler.bottom() - 8.0, tx, ruler.bottom(), wa(0.38), 1.0);
                let lbl = ruler_label(t, major_step);
                let lx = (tx + 4.0).min(ruler.right() - 44.0).max(ruler.x + 3.0);
                c.text(&lbl, r(lx, ruler.y + 1.0, 56.0, 14.0), 10.0, false, Al::L, SUB);
            } else {
                c.line(tx, ruler.bottom() - 4.0, tx, ruler.bottom(), wa(0.16), 1.0);
            }
        }
        c.set_clip(None);

        // Clipped Filmstrip + Waveform + Trim curtains inside `body`
        c.set_clip(Some(body));
        let n_strip = self.strip.len().max(1);
        let seg_dur = dur / n_strip as f64;
        for (i, thumb) in self.strip.iter().enumerate() {
            let t0 = i as f64 * seg_dur;
            let t1 = (i + 1) as f64 * seg_dur;
            if t1 < vs || t0 > ve {
                continue;
            }
            let x0 = self.editor_time_to_x(full_track, t0, dur);
            let x1 = self.editor_time_to_x(full_track, t1, dur);
            let cell = r(x0, body.y + 2.0, (x1 - x0).max(1.0), 52.0);
            if let Some(img) = thumb {
                c.image(img, cell, 0.0);
            } else {
                c.fill(cell, 0.0, C(0x141414, 1.0));
            }
        }

        // Subtle divider between filmstrip and waveform
        let wf_y = body.y + 56.0;
        let wf_h = 26.0;
        c.fill(r(body.x, wf_y - 1.0, body.w, wf_h + 3.0), 0.0, C(0x0b0b0b, 1.0));
        c.line(body.x, wf_y - 1.0, body.right(), wf_y - 1.0, wa(0.08), 1.0);

        c.line(body.x, wf_y + wf_h * 0.5, body.right(), wf_y + wf_h * 0.5, wa(0.07), 1.0);
        if !self.waveform.is_empty() {
            let n_bins = self.waveform.len();
            let bin_dur = dur / n_bins as f64;
            let i0 = ((vs / bin_dur).floor() as isize).clamp(0, n_bins as isize) as usize;
            let i1 = ((ve / bin_dur).ceil() as isize).clamp(0, n_bins as isize) as usize;
            for i in i0..i1 {
                let t0 = i as f64 * bin_dur;
                let t1 = (i + 1) as f64 * bin_dur;
                let x0 = self.editor_time_to_x(full_track, t0, dur);
                let x1 = self.editor_time_to_x(full_track, t1, dur);
                let v = (self.waveform[i] * gain).clamp(0.0, 1.0).powf(0.72);
                let bh = v.clamp(0.08, 1.0) * (wf_h - 2.0);
                let mid_t = 0.5 * (t0 + t1);
                let in_sel = mid_t >= self.trim_a && mid_t <= self.trim_b;
                let bar_col = if in_sel { wa(0.62) } else { wa(0.20) };
                c.fill(
                    r(x0, wf_y + (wf_h - bh) * 0.5, (x1 - x0 - 0.8).max(1.2), bh),
                    1.0,
                    bar_col,
                );
            }
        }

        // Trim region visual coordinates (mapped through zoom viewport)
        let ax_raw = self.editor_time_to_x(full_track, self.trim_a, dur);
        let bx_raw = self.editor_time_to_x(full_track, self.trim_b, dur);
        let ax_vis = ax_raw.clamp(body.x, body.right());
        let bx_vis = bx_raw.clamp(body.x, body.right());

        // Dimmed outside-selection curtains
        if ax_vis > body.x {
            c.fill(r(body.x, body.y, ax_vis - body.x, body.h), 0.0, C(0x000000, 0.68));
        }
        if bx_vis < body.right() {
            c.fill(r(bx_vis, body.y, body.right() - bx_vis, body.h), 0.0, C(0x000000, 0.68));
        }

        // Highlighted trim window borders (top & bottom rail + soft selection tint)
        if bx_vis > ax_vis + 1.0 {
            let sel_w = bx_vis - ax_vis;
            c.fill(r(ax_vis, body.y, sel_w, 3.0), 0.0, WHITE);
            c.fill(r(ax_vis, body.bottom() - 3.0, sel_w, 3.0), 0.0, WHITE);
        }
        c.set_clip(None);

        // Outer track border
        c.ring(full_track.grow(-0.5), 7.5, wa(0.14), 1.0);

        // -------- Z-ORDER HITBOX REGISTRATION (LOWEST -> HIGHEST PRIORITY) --------
        // 1. Base scrub layer: entire timeline (ruler + filmstrip + waveform) scrubs playhead!
        let track_hov = self.hit_ex(full_track, Action::SeekBar, CursorIcon::EwResize, None);

        // 2. Slide-selection top grip bar (between handles, when selection is wide enough)
        let sel_span_px = bx_vis - ax_vis;
        if sel_span_px > 56.0 {
            let grip_r = r(ax_vis + 14.0, body.y, (sel_span_px - 28.0).max(0.0), 12.0);
            let drag_reg = self.dragging == Some(Action::DragTrimRegion);
            let reg_hov = self.hit_ex(
                grip_r,
                Action::DragTrimRegion,
                if drag_reg { CursorIcon::Grabbing } else { CursorIcon::Grab },
                Some("Drag to move clip window"),
            ) || drag_reg;
            let rh = self.mo.on("trim_reg_h", reg_hov, 14.0);
            if rh > 0.02 {
                c.fill(r(grip_r.x, body.y, grip_r.w, 6.0 + 3.0 * rh), 2.0, wa(0.28 + 0.35 * rh));
                // Subtle center grip dots
                let cx = grip_r.x + grip_r.w * 0.5;
                for dx in [-6.0, 0.0, 6.0] {
                    c.circle(cx + dx, body.y + 4.5, 1.3, C(0x0a0a0a, 0.7 * rh));
                }
            }
        }

        // 3. Playhead scrubber hairline & ruler cap (drawn under handles or cleanly visible)
        let px_raw = self.editor_time_to_x(full_track, pos, dur);
        if px_raw >= full_track.x - 1.0 && px_raw <= full_track.right() + 1.0 {
            let px = px_raw.clamp(full_track.x, full_track.right());
            c.line(px, ruler.y + 6.0, px, body.bottom() + 2.0, RED, 2.0);
            // Crisp scrubber cap inside ruler
            let cap = r((px - 6.0).clamp(full_track.x, full_track.right() - 12.0), ruler.y + 2.0, 12.0, 11.0);
            c.fill(cap, 3.0, RED);
            c.fill(r(cap.x + 4.5, cap.y + 3.0, 3.0, 5.0), 1.0, C(0x111111, 0.65));
        }

        // 4. HIGHEST PRIORITY: Ergonomic Bracket Trim Handles (registered LAST so they ALWAYS win clicks!)
        let mid_ab = (ax_raw + bx_raw) * 0.5;
        let a_visible = ax_raw >= full_track.x - 14.0 && ax_raw <= full_track.right() + 14.0;
        let b_visible = bx_raw >= full_track.x - 14.0 && bx_raw <= full_track.right() + 14.0;

        if a_visible {
            // Left handle extends outward to the left so even narrow trims never steal the right handle
            let hx0 = (ax_raw - 16.0).max(full_track.x - 6.0);
            let hx1 = (ax_raw + 8.0).min(mid_ab).max(hx0 + 10.0);
            let hit_a = r(hx0, full_track.y, (hx1 - hx0).max(10.0), full_track.h);
            let dragging_a = self.dragging == Some(Action::DragTrimA);
            let ha_hov = self.hit_ex(hit_a, Action::DragTrimA, CursorIcon::EwResize, Some("Drag clip start (Shift = fine)")) || dragging_a;
            let ah = self.mo.on("trim_a_h", ha_hov, 14.0);

            let tab_w = 11.0 + 3.0 * ah;
            let tab_x = (ax_raw - tab_w + 2.0).clamp(full_track.x - 4.0, full_track.right() - tab_w);
            let tab = r(tab_x, body.y, tab_w, body.h);
            let tab_col = if dragging_a {
                GREEN
            } else {
                mix(WHITE, C(0xd9ffe8, 1.0), ah)
            };
            if ah > 0.04 {
                c.ring(tab.grow(1.5), 6.0, C(tab_col.0, 0.35 * ah), 1.5);
            }
            c.fill(tab, 4.5, tab_col);
            // 3 vertical grip pips
            let gx = tab.x + tab.w * 0.5;
            let gy = tab.y + tab.h * 0.5;
            c.line(gx - 1.5, gy - 11.0, gx - 1.5, gy + 11.0, C(0x111111, 0.72), 1.4);
            c.line(gx + 1.5, gy - 11.0, gx + 1.5, gy + 11.0, C(0x111111, 0.72), 1.4);
            // Subtle vertical indicator into the ruler
            c.line(ax_raw.clamp(full_track.x, full_track.right()), ruler.y + 12.0, ax_raw.clamp(full_track.x, full_track.right()), body.y, C(tab_col.0, 0.8), 2.0);
        }

        if b_visible {
            // Right handle extends outward to the right
            let hx0 = (bx_raw - 8.0).max(mid_ab);
            let hx1 = (bx_raw + 16.0).min(full_track.right() + 6.0).max(hx0 + 10.0);
            let hit_b = r(hx0, full_track.y, (hx1 - hx0).max(10.0), full_track.h);
            let dragging_b = self.dragging == Some(Action::DragTrimB);
            let hb_hov = self.hit_ex(hit_b, Action::DragTrimB, CursorIcon::EwResize, Some("Drag clip end (Shift = fine)")) || dragging_b;
            let bh = self.mo.on("trim_b_h", hb_hov, 14.0);

            let tab_w = 11.0 + 3.0 * bh;
            let tab_x = (bx_raw - 2.0).clamp(full_track.x, full_track.right() - tab_w + 4.0);
            let tab = r(tab_x, body.y, tab_w, body.h);
            let tab_col = if dragging_b {
                AMBER
            } else {
                mix(WHITE, C(0xfff1cf, 1.0), bh)
            };
            if bh > 0.04 {
                c.ring(tab.grow(1.5), 6.0, C(tab_col.0, 0.35 * bh), 1.5);
            }
            c.fill(tab, 4.5, tab_col);
            let gx = tab.x + tab.w * 0.5;
            let gy = tab.y + tab.h * 0.5;
            c.line(gx - 1.5, gy - 11.0, gx - 1.5, gy + 11.0, C(0x111111, 0.72), 1.4);
            c.line(gx + 1.5, gy - 11.0, gx + 1.5, gy + 11.0, C(0x111111, 0.72), 1.4);
            c.line(bx_raw.clamp(full_track.x, full_track.right()), ruler.y + 12.0, bx_raw.clamp(full_track.x, full_track.right()), body.y, C(tab_col.0, 0.8), 2.0);
        }

        // Hover ghost cursor + Haruna-style floating live thumbnail preview on timeline
        if track_hov && self.dragging.is_none() && self.mouse.0 >= full_track.x && self.mouse.0 <= full_track.right() {
            let hx = self.mouse.0;
            let ht = self.editor_x_to_time(full_track, hx, dur);
            c.line(hx, ruler.bottom(), hx, body.bottom(), wa(0.32), 1.0);
            self.draw_hover_preview(c, full_track, hx, ruler.y, ht);
        }

        // Zoom minimap / pan bar below timeline (active when zoomed > 1x)
        if self.editor_zoom > 1.01 {
            c.fill(pan_bar, 4.0, C(0x141414, 1.0));
            // Miniature trim range indicator inside minimap
            let ma = pan_bar.x + (self.trim_a / dur) as f32 * pan_bar.w;
            let mb = pan_bar.x + (self.trim_b / dur) as f32 * pan_bar.w;
            c.fill(r(ma, pan_bar.y + 2.0, (mb - ma).max(2.0), pan_bar.h - 4.0), 2.0, wa(0.24));
            // Draggable viewport thumb
            let tx0 = pan_bar.x + (vs / dur) as f32 * pan_bar.w;
            let tw = ((ve - vs) / dur) as f32 * pan_bar.w;
            let thumb = r(tx0, pan_bar.y, tw.max(24.0).min(pan_bar.w), pan_bar.h);
            let pan_hov = self.hit_ex(pan_bar.grow(3.0), Action::DragTimelinePan, CursorIcon::Grab, Some("Drag to pan zoomed timeline"))
                || self.dragging == Some(Action::DragTimelinePan);
            c.fill(thumb, 4.0, wa(if pan_hov { 0.65 } else { 0.40 }));
        }

        // ---------------------------------------------------------------- Row 2: Timecode & Clip Stats + Audio & Export Footer
        let r2y = pan_bar.bottom() + 6.0;

        // Right-side export & audio buttons
        let mut rx = ex + ew;
        let next_lbl = "Save & next";
        let next_w = self.btn_w(c, next_lbl, true);
        rx -= next_w;
        self.btn_tip(c, r(rx, r2y, next_w, CTL), next_lbl, Some(icons::SCISSORS), false, true, Action::PromptSaveCut(true), Some("Name & save cut, trash original & open next clip\tCtrl+S"));
        let save_lbl = if compact { "Save" } else { "Save cut" };
        let save_w = self.btn_w(c, save_lbl, false);
        rx -= save_w + 6.0;
        self.btn_tip(c, r(rx, r2y, save_w, CTL), save_lbl, None, false, false, Action::CutSaveNew, Some("Save cut immediately & focus new clip\tCtrl+Shift+S"));
        let ow_w = if compact { 78.0 } else { 88.0 };
        rx -= ow_w + 6.0;
        self.btn_tip(c, r(rx, r2y, ow_w, CTL), "Overwrite", None, false, false, Action::CutOverwrite, Some("Replace original clip"));
        let disc_w = if compact { 34.0 } else { 96.0 };
        rx -= disc_w + 6.0;
        self.btn_tip(
            c,
            r(rx, r2y, disc_w, CTL),
            if compact { "" } else { "Discord" },
            Some(icons::BRAND_DISCORD),
            false,
            false,
            Action::ShareDiscord(path.clone()),
            Some("Compress & copy for Discord"),
        );
        let is_queued = self.compress_selected.contains(&path);
        rx -= 34.0 + 6.0;
        self.btn_tip(
            c,
            r(rx, r2y, 34.0, CTL),
            "",
            Some(icons::STACK_2),
            is_queued,
            false,
            Action::QueueCompressToggle(path.clone()),
            Some(if is_queued { "Remove from Compress queue\tQ" } else { "Queue for Batch Compress\tQ" }),
        );
        rx -= 34.0 + 6.0;
        self.btn_tip(
            c,
            r(rx, r2y, 34.0, CTL),
            "",
            Some(icons::FOLDER_SHARE),
            false,
            false,
            Action::PromptSubfolder(vec![path.clone()]),
            Some("Change subfolder\tCtrl+M"),
        );
        rx -= 34.0 + 6.0;
        self.btn_tip(
            c,
            r(rx, r2y, 34.0, CTL),
            "",
            Some(icons::TRASH),
            false,
            false,
            Action::DeleteClips(vec![path.clone()]),
            Some("Move to Trash & open next\tDel"),
        );
        let tlbl = if track_count >= 2 { format!("Tracks ({track_count})") } else { "Tracks".into() };
        let tw = if compact { 34.0 } else { self.btn_w(c, &tlbl, true) };
        let any_adj = (gain - 1.0).abs() > 0.02 || parts_present.iter().enumerate().any(|(i, &p)| p && (part_gains[i] - 1.0).abs() > 0.02);
        rx -= tw + 6.0;
        self.btn_tip(
            c,
            r(rx, r2y, tw, CTL),
            if compact { "" } else { &tlbl },
            Some(icons::ADJUSTMENTS_HORIZONTAL),
            self.mixer_open || any_adj,
            false,
            Action::ToggleMixer,
            Some("Audio tracks & master gain"),
        );
        let r2_right_limit = rx - 10.0;

        // Left-side playback mute, live timecode, clickable In/Out jump pills, estimated size
        let mut lx = ex;
        self.btn_tip(
            c,
            r(lx, r2y, 32.0, CTL),
            "",
            Some(if muted || vol < 0.01 { icons::VOLUME_OFF } else { icons::VOLUME }),
            muted,
            false,
            Action::ToggleMute,
            Some("Mute preview\tM"),
        );
        lx += 38.0;

        let clip_len = (self.trim_b - self.trim_a).max(0.0);
        let est_bytes = if self.editor_clip_bytes > 0 {
            ((self.editor_clip_bytes as f64) * (clip_len / dur).clamp(0.0, 1.0)) as u64
        } else {
            0
        };
        let discord_limit_bytes = self.settings.discord_mb as u64 * 1_000_000;
        let fits_discord = est_bytes > 0 && est_bytes <= discord_limit_bytes;

        // Current playhead timecode + frame readout
        let cur_tc = format!("{} / {}", clock_precise(pos), clock_precise(dur));
        let cur_w = (c.measure(&cur_tc, 12.0, true) + 6.0).min((r2_right_limit - lx).max(60.0));
        c.text(&cur_tc, r(lx, r2y, cur_w, CTL), 12.0, true, Al::L, TEXT);
        lx += cur_w + 8.0;

        // Clickable Start (In) and End (Out) jump pills when width permits
        let in_lbl = format!("In {}", clock_precise(self.trim_a));
        let out_lbl = format!("Out {}", clock_precise(self.trim_b));
        let in_w = (c.measure(&in_lbl, 12.5, true).ceil() + 20.0).max(74.0);
        let out_w = (c.measure(&out_lbl, 12.5, true).ceil() + 20.0).max(78.0);
        if lx + in_w + out_w + 16.0 <= r2_right_limit {
            self.btn_tip(c, r(lx, r2y + 2.0, in_w, CTL - 4.0), &in_lbl, None, self.trim_a > 0.01, false, Action::JumpToTrimStart, Some("Jump to clip start\tHome"));
            lx += in_w + 5.0;
            self.btn_tip(c, r(lx, r2y + 2.0, out_w, CTL - 4.0), &out_lbl, None, self.trim_b < dur - 0.01, false, Action::JumpToTrimEnd, Some("Jump to clip end\tEnd"));
            lx += out_w + 10.0;
        }

        // Remaining space: clip length + estimated MB (colored green when under Discord limit!) + resolution/fps
        let rem_w = r2_right_limit - lx;
        if rem_w >= 58.0 {
            let len_txt = if est_bytes > 0 {
                format!("{:.2}s · ~{}", clip_len, size_name(est_bytes))
            } else {
                format!("{:.2}s", clip_len)
            };
            let len_col = if fits_discord { GREEN } else { SUB };
            let lw = c.measure(&len_txt, 11.5, fits_discord) + 6.0;
            if lw <= rem_w {
                c.text(&len_txt, r(lx, r2y, lw, CTL), 11.5, fits_discord, Al::L, len_col);
                let after_w = rem_w - lw - 10.0;
                let meta_txt = format!("{vw}×{vh} · {:.0}fps · {hw}", vfps.round());
                if after_w >= c.measure(&meta_txt, 11.0, false) + 4.0 {
                    c.text(&meta_txt, r(lx + lw + 10.0, r2y, after_w, CTL), 11.0, false, Al::L, DIM);
                }
            } else {
                let short_len = format!("{:.1}s", clip_len);
                c.text(&short_len, r(lx, r2y, rem_w, CTL), 11.5, false, Al::L, len_col);
            }
        }

        // Multi-Track Audio Mixer Popup (now includes Master Gain!)
        if self.mixer_open {
            self.draw_mixer_popup(c, ex + ew, r2y - 8.0, parts_present, part_gains, &part_names, &part_codecs);
        }

        // Keyboard Shortcuts Overlay Card
        if self.editor_shortcuts_open {
            self.draw_editor_shortcuts_popup(c, ex + ew, r1y - 8.0);
        }
    }

    fn draw_editor_shortcuts_popup(&mut self, c: &mut Canvas, anchor_right: f32, anchor_bottom: f32) {
        const ROWS: &[(&str, &str)] = &[
            ("Space / K", "Play or pause"),
            (",  /  .", "Previous / next frame"),
            ("Left / Right", "Frame step (paused) or ±1s (playing)"),
            ("Shift + Left / Right", "Fast scrub ±5 seconds"),
            ("Ctrl + Left / Right", "Scrub ±1 second (always)"),
            ("J  /  L", "Reverse / fast-forward shuttle (1×–4×)"),
            ("0 – 9", "Jump to 0% – 90% of clip"),
            ("I  or  [", "Start clip at current position"),
            ("O  or  ]", "End clip at current position"),
            ("P", "Preview from clip start"),
            ("Home / End", "Jump to clip start / end"),
            ("R", "Reset trim handles"),
            ("Ctrl + R", "Rename active clip"),
            ("Ctrl + M", "Change clip subfolder"),
            ("B", "Cycle loop / play once & pause / full"),
            ("+ / - / Wheel", "Zoom timeline in / out (\\ to reset)"),
            ("Shift + Drag", "Precision fine-drag trim handle"),
            ("Ctrl + Z / Shift+Z", "Undo / redo trim edit"),
            ("S", "Save native-res PNG screenshot"),
            ("Tab", "Toggle playback & sync stats"),
            ("N / Shift+N", "Next / previous clip (also Ctrl+Down/Up)"),
            ("Q", "Queue clip for Batch Compress"),
            ("Del", "Delete clip & autoplay next"),
            ("E", "Switch to Viewer at current frame"),
            ("Ctrl + S", "Name & save cut, then open next clip"),
            ("Ctrl + Shift + S", "Quick-save cut & focus new clip"),
        ];
        let pw = 372.0;
        let row_h = 22.0;
        let ph = 52.0 + ROWS.len() as f32 * row_h;
        let pop = r(
            (anchor_right - pw).max(16.0),
            (anchor_bottom - ph).max(16.0),
            pw,
            ph.min(self.h - 32.0),
        );
        c.shadow(pop, 12.0, 10.0, 0.72);
        c.fill(pop, 12.0, C(0x161616, 0.98));
        c.ring(pop.grow(-0.5), 11.5, wa(0.22), 1.0);
        let _ = self.hit_ex(pop, Action::Nop, CursorIcon::Default, None);

        c.text("Editor Shortcuts", r(pop.x + 14.0, pop.y + 10.0, 220.0, 22.0), 13.5, true, Al::L, TEXT);
        self.btn_tip(c, r(pop.right() - 34.0, pop.y + 8.0, 24.0, 24.0), "", Some(icons::X), false, false, Action::ToggleShortcuts, Some("Close\tEsc"));

        let mut y = pop.y + 40.0;
        for &(keys, desc) in ROWS {
            if y + row_h > pop.bottom() - 6.0 {
                break;
            }
            let kw = 136.0;
            c.fill(r(pop.x + 14.0, y + 1.0, kw, row_h - 4.0), 4.0, C(0x232323, 1.0));
            c.text(keys, r(pop.x + 20.0, y, kw - 12.0, row_h - 2.0), 11.0, true, Al::L, WHITE);
            c.text(desc, r(pop.x + 14.0 + kw + 10.0, y, pop.w - kw - 36.0, row_h - 2.0), 11.5, false, Al::L, SUB);
            y += row_h;
        }
    }
}
