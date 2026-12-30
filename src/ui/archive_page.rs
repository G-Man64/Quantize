//! Archive tab (`Page::Archive`): browse and watch clips stored in a custom Archive folder
//! (e.g. an external drive such as `/mnt/usb/Archive/` organized into per-game subfolders),
//! keeping the main Library clean for incoming raw clips.

use super::widgets::{Menu, CTL};
use super::*;

impl UiState {
    /// Scan the configured Archive folder asynchronously on a background thread so large
    /// external/USB archives never stall the UI.
    pub(super) fn refresh_archive_async(&mut self) {
        if !self.settings.has_archive_folder() {
            self.archive_clips.clear();
            self.archive_games_seen.clear();
            self.archive_game_filter = None;
            self.archive_selected.clear();
            self.archive_loaded = true;
            self.archive_scanning = false;
            return;
        }
        let dir = self.settings.archive_folder.clone();
        self.archive_scanning = true;
        if cfg!(test) {
            let clips = media::scan_archive(&dir);
            self.apply_archive_clips(clips);
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let clips = media::scan_archive(&dir);
            let _ = tx.send(WorkerMsg::ArchiveUpdated(clips));
        });
    }

    pub(super) fn apply_archive_clips(&mut self, mut clips: Vec<Clip>) {
        // Preserve already-known durations from previous scans / thumbnails
        let old_durs: HashMap<PathBuf, (u64, std::time::SystemTime, Option<f64>)> = self
            .archive_clips
            .iter()
            .map(|c| (c.path.clone(), (c.bytes, c.time, c.len)))
            .collect();
        for c in &mut clips {
            if let Some(&(b, t, len)) = old_durs.get(&c.path) {
                if b == c.bytes && t == c.time && len.is_some() {
                    c.len = len;
                }
            }
        }
        let valid: HashSet<PathBuf> = clips.iter().map(|c| c.path.clone()).collect();
        self.archive_selected.retain(|p| valid.contains(p));
        self.archive_clips = clips;
        self.sort_archive_clips();

        // Collect unique game folders sorted alphabetically (case-insensitive)
        let mut seen: Vec<String> = Vec::new();
        for cl in &self.archive_clips {
            if let Some(ref g) = cl.game {
                if !seen.contains(g) {
                    seen.push(g.clone());
                }
            }
        }
        seen.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
        self.archive_games_seen = seen;
        if let Some(ref gf) = self.archive_game_filter {
            if !self.archive_games_seen.contains(gf) {
                self.archive_game_filter = None;
            }
        }
        self.archive_loaded = true;
        self.archive_scanning = false;
    }

    pub(super) fn sort_archive_clips(&mut self) {
        match self.settings.sort {
            1 => self.archive_clips.sort_by(|a, b| a.time.cmp(&b.time)),
            2 => self.archive_clips.sort_by(|a, b| b.len.unwrap_or(0.0).total_cmp(&a.len.unwrap_or(0.0))),
            3 => self.archive_clips.sort_by(|a, b| b.bytes.cmp(&a.bytes)),
            4 => self.archive_clips.sort_by(|a, b| a.name().to_lowercase().cmp(&b.name().to_lowercase())),
            _ => self.archive_clips.sort_by(|a, b| b.time.cmp(&a.time)),
        }
    }

    pub(super) fn archive_visible_indices(&self) -> Vec<usize> {
        let q = self.archive_search.trim().to_lowercase();
        let mut out = Vec::with_capacity(self.archive_clips.len());
        for (i, c) in self.archive_clips.iter().enumerate() {
            if self.archive_fav_only && !self.favorites.contains(&c.path) {
                continue;
            }
            if let Some(ref gf) = self.archive_game_filter {
                if c.game.as_deref() != Some(gf.as_str()) {
                    continue;
                }
            }
            if !q.is_empty() {
                let hit = c.name().to_lowercase().contains(&q)
                    || c.game.as_deref().unwrap_or("").to_lowercase().contains(&q);
                if !hit {
                    continue;
                }
            }
            out.push(i);
        }
        out
    }

    pub(super) fn archive_visible_clips(&self) -> Vec<Clip> {
        self.archive_visible_indices()
            .into_iter()
            .map(|i| self.archive_clips[i].clone())
            .collect()
    }

    pub(super) fn draw_archive(&mut self, c: &mut Canvas, area: R) {
        let pad = 18.0;
        let top_y = area.y + pad;

        // Unconfigured archive folder state: friendly setup card
        if !self.settings.has_archive_folder() {
            let box_w = 460.0f32.min(area.w - 40.0);
            let box_h = 186.0;
            let card = r(
                area.x + (area.w - box_w) * 0.5,
                area.y + (area.h - box_h) * 0.45,
                box_w,
                box_h,
            );
            c.fill(card, 12.0, C(0x161616, 1.0));
            c.ring(card.grow(-0.5), 11.5, wa(0.10), 1.0);
            c.icon(icons::ARCHIVE, r(card.x + (card.w - 34.0) * 0.5, card.y + 22.0, 34.0, 34.0), 30.0, SUB);
            c.text("Archive folder not set", r(card.x + 20.0, card.y + 64.0, card.w - 40.0, 24.0), 16.0, true, Al::C, TEXT);
            c.text(
                "Choose a custom folder to browse old clips and auto-archive cuts after copying.",
                r(card.x + 24.0, card.y + 92.0, card.w - 48.0, 34.0),
                12.5,
                false,
                Al::C,
                SUB,
            );
            let lbl = "Choose Archive folder";
            let bw = self.btn_w(c, lbl, true);
            self.btn(
                c,
                r(card.x + (card.w - bw) * 0.5, card.y + 134.0, bw, CTL),
                lbl,
                Some(icons::FOLDER),
                false,
                true,
                Action::BrowseArchiveFolder,
            );
            return;
        }

        // Top toolbar row (mirrors Library's clean layout)
        let sb_w = (area.w - 640.0).clamp(150.0, 240.0);
        let sb = r(area.x + pad, top_y, sb_w, 32.0);
        let shov = self.hit(sb, Action::ArchiveSearchBox);
        let sh = self.mo.on("asearch_hov", shov, 12.0);
        c.sunk(sb, 8.0);
        if self.archive_search_focus {
            c.ring(sb.grow(-0.5), 7.5, wa(0.45), 1.0);
        } else if sh > 0.04 {
            c.ring(sb.grow(-0.5), 7.5, wa(0.18 * sh), 1.0);
        }
        c.icon(
            icons::SEARCH,
            r(sb.x + 8.0, sb.y, 18.0, sb.h),
            15.0,
            mix(SUB, WHITE, if self.archive_search_focus { 1.0 } else { sh * 0.6 }),
        );
        let stxt = if self.archive_search.is_empty() { "Search archive..." } else { &self.archive_search };
        c.text(stxt, r(sb.x + 30.0, sb.y, sb.w - 38.0, sb.h), 12.5, false, Al::L, if self.archive_search.is_empty() { DIM } else { TEXT });

        let mut lx = sb.right() + 8.0;
        let fav_compact = area.w < 1040.0;
        let fw = if fav_compact { CTL } else { self.btn_w(c, "Favorites", true) };
        self.btn_tip(
            c,
            r(lx, top_y, fw, CTL),
            if fav_compact { "" } else { "Favorites" },
            Some(icons::STAR),
            self.archive_fav_only,
            false,
            Action::ToggleArchiveFavFilter,
            Some("Favorites only"),
        );
        lx += fw + 8.0;

        let sort_name = SORTS.get(self.settings.sort as usize).map_or("Newest", |s| s.1);
        let sort_w = 108.0;
        self.select(c, r(lx, top_y, sort_w, CTL), Menu::Sort, None, sort_name, Some("Sort archived clips"));
        lx += sort_w + 8.0;

        // Game dropdown (handles 30+ game folders cleanly via scrollable menu)
        let g_lbl = self.archive_game_filter.clone().unwrap_or_else(|| "All games".into());
        let g_sel_w = 152.0;
        self.select(c, r(lx, top_y, g_sel_w, CTL), Menu::ArchiveGame, Some(icons::DEVICE_GAMEPAD_2), &g_lbl, Some("Filter by game folder"));
        let left_end = lx + g_sel_w;

        // Right toolbar cluster: multi-select actions, Undo, or Archive folder controls
        if !self.archive_selected.is_empty() {
            let sel_paths: Vec<PathBuf> = self.archive_selected.iter().cloned().collect();
            let sel_n = sel_paths.len();
            let del = format!("Delete ({sel_n})");
            let dw = self.btn_w(c, &del, true);
            let mut sx = area.right() - pad - dw;
            self.btn(c, r(sx, top_y, dw, CTL), &del, Some(icons::TRASH), false, true, Action::DeleteClips(sel_paths.clone()));
            let mv_lbl = "Subfolder";
            let mw = self.btn_w(c, mv_lbl, true);
            if sx - 8.0 - mw >= left_end + 8.0 {
                sx -= mw + 8.0;
                self.btn_tip(c, r(sx, top_y, mw, CTL), mv_lbl, Some(icons::FOLDER_SHARE), false, false, Action::PromptSubfolder(sel_paths), Some("Change subfolder for selected clips\tCtrl+M"));
            }
            if sx - 8.0 - 58.0 >= left_end + 8.0 {
                sx -= 66.0;
                self.btn(c, r(sx, top_y, 58.0, CTL), "None", None, false, false, Action::ArchiveSelectNone);
            }
            if sx - 8.0 - 50.0 >= left_end + 8.0 {
                sx -= 58.0;
                self.btn(c, r(sx, top_y, 50.0, CTL), "All", None, false, false, Action::ArchiveSelectAll);
            }
        } else {
            let mut rx = area.right() - pad;
            let open_w = self.btn_w(c, "Open", true);
            if rx - open_w >= left_end + 8.0 {
                rx -= open_w;
                self.btn_tip(c, r(rx, top_y, open_w, CTL), "Open", Some(icons::FOLDER), false, false, Action::OpenArchiveFolder, Some("Open archive folder in file manager"));
                rx -= 8.0;
            }
            let chg_w = self.btn_w(c, "Folder", false);
            if rx - chg_w >= left_end + 8.0 {
                rx -= chg_w;
                self.btn_tip(c, r(rx, top_y, chg_w, CTL), "Folder", None, false, false, Action::BrowseArchiveFolder, Some("Change archive folder"));
                rx -= 8.0;
            }
            if rx - CTL >= left_end + 8.0 {
                rx -= CTL;
                self.btn_tip(c, r(rx, top_y, CTL, CTL), "", Some(icons::REFRESH), false, false, Action::RefreshArchive, Some("Rescan archive folder"));
                rx -= 8.0;
            }
            if self.undo.is_some() {
                let uw = self.btn_w(c, "Undo", true);
                if rx - uw >= left_end + 8.0 {
                    rx -= uw;
                    self.btn_tip(c, r(rx, top_y, uw, CTL), "Undo", Some(icons::ARROW_BACK_UP), false, false, Action::UndoDelete, Some("Restore deleted clips\tCtrl+Z"));
                }
            }
        }

        // Row 2: Quick game pills + clip counter & current archive path
        let vis = self.archive_visible_indices();
        let path_short = self.settings.archive_folder.display().to_string();
        let count_lbl = if vis.len() == self.archive_clips.len() {
            format!("{} {} · {}", self.archive_clips.len(), if self.archive_clips.len() == 1 { "clip" } else { "clips" }, path_short)
        } else {
            format!("{} / {} clips", vis.len(), self.archive_clips.len())
        };
        let count_w = (c.measure(&count_lbl, 11.5, false) + 12.0).clamp(72.0, (area.w * 0.42).max(160.0));
        let gy = top_y + 42.0;
        let pills_right = area.right() - pad - count_w - 8.0;
        c.text(&count_lbl, r(area.right() - pad - count_w, gy, count_w, 26.0), 11.5, false, Al::R, SUB);

        let mut gx = area.x + pad;
        self.btn(c, r(gx, gy, 54.0, 26.0), "All", None, self.archive_game_filter.is_none(), false, Action::ArchiveGameFilter(None));
        gx += 62.0;
        let games_list: Vec<String> = self.archive_games_seen.iter().take(12).cloned().collect();
        for g in &games_list {
            let gw = (c.measure(g, 12.0, false) + 22.0).clamp(58.0, 170.0);
            if gx + gw > pills_right {
                break;
            }
            let act = self.archive_game_filter.as_deref() == Some(g.as_str());
            self.btn(c, r(gx, gy, gw, 26.0), g, None, act, false, Action::ArchiveGameFilter(Some(g.clone())));
            gx += gw + 8.0;
        }

        // Clip grid area
        let grid_top = gy + 38.0;
        let grid = r(area.x + pad, grid_top, area.w - 2.0 * pad, (area.bottom() - grid_top - pad).max(40.0));

        if !self.settings.archive_folder.is_dir() {
            let msg = format!("Archive folder not found ({})", self.settings.archive_folder.display());
            c.text(&msg, r(grid.x, grid.y + grid.h * 0.36, grid.w, 24.0), 14.0, true, Al::C, AMBER);
            c.text("Connect your drive and click Retry, or pick another folder.", r(grid.x, grid.y + grid.h * 0.36 + 26.0, grid.w, 20.0), 12.5, false, Al::C, SUB);
            let rw = self.btn_w(c, "Retry", true);
            let cw = self.btn_w(c, "Change folder", true);
            let bx = grid.x + (grid.w - (rw + 8.0 + cw)) * 0.5;
            let by = grid.y + grid.h * 0.36 + 58.0;
            self.btn(c, r(bx, by, rw, CTL), "Retry", Some(icons::REFRESH), false, true, Action::RefreshArchive);
            self.btn(c, r(bx + rw + 8.0, by, cw, CTL), "Change folder", Some(icons::FOLDER), false, false, Action::BrowseArchiveFolder);
            return;
        }

        if vis.is_empty() {
            let empty_msg = if self.archive_scanning && !self.archive_loaded {
                "Scanning archive..."
            } else if !self.archive_search.is_empty() || self.archive_fav_only || self.archive_game_filter.is_some() {
                "No matching archived clips"
            } else {
                "No clips in archive yet — compressed & copied cuts will move here automatically"
            };
            c.text(empty_msg, grid, 14.0, false, Al::C, SUB);
            return;
        }

        c.set_clip(Some(grid));
        self.hit_clip = Some(grid);
        let cols = ((grid.w / 280.0).floor() as usize).max(2);
        let gap = 14.0;
        let cw = (grid.w - gap * (cols as f32 - 1.0)) / cols as f32;
        let th = cw * 9.0 / 16.0;
        let ch = th + 54.0;
        let row_h = ch + gap;
        let rows = (vis.len() + cols - 1) / cols;
        let max_scroll = (rows as f32 * row_h - grid.h).max(0.0);
        self.archive_max_scroll = max_scroll;
        self.archive_scroll_target = self.archive_scroll_target.clamp(0.0, max_scroll);
        self.archive_scroll = self.archive_scroll.clamp(0.0, max_scroll);

        let first_row = ((self.archive_scroll - 40.0).max(0.0) / row_h).floor() as usize;
        let last_row = (((self.archive_scroll + grid.h + 40.0) / row_h).ceil() as usize).min(rows);
        let first_idx = (first_row * cols).min(vis.len());
        let last_idx = (last_row * cols).min(vis.len());

        let mut want_thumbs: Vec<PathBuf> = Vec::new();
        for idx in first_idx..last_idx {
            let clip_i = vis[idx];
            let clip_path = self.archive_clips[clip_i].path.clone();
            let clip_len = self.archive_clips[clip_i].len;
            let clip_bytes = self.archive_clips[clip_i].bytes;
            let clip_game = self.archive_clips[clip_i].game.clone();
            let clip_name = self.archive_clips[clip_i].name();

            let col = idx % cols;
            let row = idx / cols;
            let cx = grid.x + col as f32 * (cw + gap);
            let cy = grid.y + row as f32 * row_h - self.archive_scroll;
            if !self.thumbs.contains_key(&clip_path) && !self.thumb_req.contains(&clip_path) {
                want_thumbs.push(clip_path.clone());
            }

            let card = r(cx, cy, cw, ch);
            let is_sel = self.archive_selected.contains(&clip_path);
            let is_renaming = self.renaming.as_ref().is_some_and(|ren| ren.path == clip_path);
            let game_lbl = clip_game.as_deref().unwrap_or(games::DESKTOP);
            let game_w = (c.measure(game_lbl, 11.5, false) + 6.0).min((cw - 76.0).max(40.0));
            let card_top = r(card.x, card.y, card.w, th + 5.0);
            let title_hit = r(card.x + 6.0, card.y + th + 5.0, cw - 12.0, 22.0);
            let bot_y = card.y + th + 27.0;
            let bot_h = (ch - (th + 27.0)).max(0.0);
            let game_hit = r(card.x + 8.0, bot_y, game_w + 4.0, bot_h);
            let card_bot_right = r(game_hit.right(), bot_y, (card.right() - game_hit.right()).max(0.0), bot_h);
            let _ = self.hit(card_top, Action::ViewClip(clip_path.clone()));
            let _ = self.hit(card_bot_right, Action::ViewClip(clip_path.clone()));
            let ghov = self.hit_ex(game_hit, Action::PromptSubfolder(vec![clip_path.clone()]), CursorIcon::Pointer, Some("Change subfolder"));
            let thov = self.hit_ex(title_hit, Action::RenameTitle(clip_path.clone()), CursorIcon::Text, None);
            let hov = self.hit_clip.map_or(true, |cl| cl.has(self.mouse.0, self.mouse.1)) && card.has(self.mouse.0, self.mouse.1);
            let down = hov && self.pressed.as_ref().is_some_and(|(_, act)| matches!(act, Action::ViewClip(p) if p == &clip_path));
            let h = self.mo.on(("acard", &clip_path), hov || is_renaming, 16.0);
            let p = self.mo.on(("acardp", &clip_path), down, 9.0);

            let lift = -2.0 * h + 1.5 * p;
            let dcard = r(card.x, card.y + lift, card.w, card.h);
            let card_bg = mix(mix(C(0x161616, 1.0), C(0x202020, 1.0), h), C(0x272727, 1.0), p);
            c.fill(dcard, 10.0, card_bg);
            let border = if is_sel { WHITE } else { wa(0.08 + 0.20 * h + 0.14 * p) };
            c.ring(dcard.grow(-0.5), 9.5, border, if is_sel { 1.5 } else { 1.0 });

            let tr = r(dcard.x + 4.0, dcard.y + 4.0, cw - 8.0, th - 4.0);
            if let Some(img) = self.thumbs.get(&clip_path) {
                let th_a = self.mo.to(("athin", img.id), 0.0, 1.0, 18.0);
                if th_a < 0.99 {
                    c.fill(tr, 7.0, WELL);
                    c.set_alpha(th_a);
                    c.image(img, tr, 7.0);
                    c.set_alpha(1.0);
                } else {
                    c.image(img, tr, 7.0);
                }
            } else {
                c.fill(tr, 7.0, WELL);
                c.icon(icons::MOVIE, tr, 26.0, DIM);
            }

            // Duration pill in bottom-right of thumbnail
            if let Some(len) = clip_len {
                let dtxt = clock(len);
                let dw = c.measure(&dtxt, 11.0, true) + 12.0;
                let dr = r(tr.right() - dw - 6.0, tr.bottom() - 22.0, dw, 18.0);
                c.fill(dr, 5.0, C(0x000000, 0.72));
                c.text(&dtxt, dr, 11.0, true, Al::C, WHITE);
            }

            // Favorite star
            let is_fav = self.favorites.contains(&clip_path);
            if h > 0.04 || is_fav {
                let fb = r(tr.right() - 28.0, tr.y + 6.0, 22.0, 22.0);
                let fhov = self.hit_ex(fb, Action::ToggleFav(clip_path.clone()), CursorIcon::Pointer, Some("Favorite"));
                let fdown = self.is_pressed(fb) && fhov;
                let fa = if is_fav { 1.0 } else { h };
                c.fill(fb, 6.0, C(if fdown { 0x303030 } else if fhov { 0x222222 } else { 0x000000 }, (if fhov { 0.88 } else { 0.66 }) * fa));
                if fhov {
                    c.ring(fb.grow(-0.5), 5.5, wa(0.35 * fa), 1.0);
                }
                if is_fav {
                    c.icon_filled(icons::STAR, fb, 13.0, C(WHITE.0, fa));
                } else {
                    c.icon(icons::STAR, fb, 13.0, C(if fhov { WHITE.0 } else { SUB.0 }, fa));
                }
            }

            // Quick hover actions on card
            if h > 0.04 {
                let actions: [(f32, &str, C, Action, &'static str); 6] = [
                    (tr.x + 6.0, icons::SCISSORS, WHITE, Action::EditClip(clip_path.clone()), "Edit"),
                    (tr.x + 34.0, icons::BRAND_DISCORD, WHITE, Action::ShareDiscord(clip_path.clone()), "Copy for Discord"),
                    (tr.x + 62.0, icons::FOLDER, WHITE, Action::RevealClip(clip_path.clone()), "Show in file manager"),
                    (tr.x + 90.0, icons::TRASH, RED, Action::DeleteClips(vec![clip_path.clone()]), "Delete"),
                    (tr.x + 118.0, icons::PENCIL, SUB, Action::RenameClip(clip_path.clone()), "Rename"),
                    (tr.x + 146.0, icons::FOLDER_SHARE, SUB, Action::PromptSubfolder(vec![clip_path.clone()]), "Change subfolder"),
                ];
                for (ax, ic, col, act, tip) in actions {
                    let ab = r(ax, tr.y + 6.0, 24.0, 22.0);
                    let ahov = self.hit_ex(ab, act, CursorIcon::Pointer, Some(tip));
                    let adown = self.is_pressed(ab) && ahov;
                    let dab = if adown { r(ab.x, ab.y + 1.0, ab.w, ab.h) } else { ab };
                    c.fill(dab, 6.0, C(if adown { 0x333333 } else if ahov { 0x242424 } else { 0x000000 }, (if ahov { 0.90 } else { 0.68 }) * h));
                    if ahov {
                        c.ring(dab.grow(-0.5), 5.5, wa(0.34 * h), 1.0);
                    }
                    let ic_col = if ahov && col == SUB { WHITE } else { col };
                    c.icon(ic, dab, 13.0, C(ic_col.0, h));
                }
            }

            let title_r = r(dcard.x + 6.0, dcard.y + th + 5.0, cw - 12.0, 22.0);
            let title_text_r = r(title_r.x + 4.0, title_r.y + 1.0, title_r.w - 8.0, 20.0);
            if is_renaming {
                let ren_draw = self.renaming.as_mut().map(|ren| {
                    ren.text_rect = title_text_r;
                    (ren.text.clone(), ren.selection(), ren.cursor, ren.scroll_x)
                });
                if let Some((rtxt, (s0, s1), cur, scroll_x)) = ren_draw {
                    c.fill(title_r, 5.0, WELL);
                    c.ring(title_r.grow(-0.5), 4.5, wa(0.55), 1.0);
                    let inner_clip = r(title_r.x + 2.0, title_r.y + 1.0, title_r.w - 4.0, title_r.h - 2.0).intersect(grid);
                    if inner_clip.w > 1.0 && inner_clip.h > 1.0 {
                        c.set_clip(Some(inner_clip));
                        if s0 != s1 {
                            let x0 = title_text_r.x - scroll_x + c.text_x(&rtxt, s0, RENAME_FONT_SIZE, true);
                            let x1 = title_text_r.x - scroll_x + c.text_x(&rtxt, s1, RENAME_FONT_SIZE, true);
                            c.fill(r(x0 - 1.0, title_r.y + 3.0, (x1 - x0 + 2.0).max(2.0), title_r.h - 6.0), 3.0, C(0x3d6fb5, 0.80));
                        }
                        let total_w = c.text_x(&rtxt, rtxt.len(), RENAME_FONT_SIZE, true);
                        c.text(&rtxt, r(title_text_r.x - scroll_x, title_text_r.y, total_w + 16.0, title_text_r.h), RENAME_FONT_SIZE, true, Al::L, WHITE);
                        if s0 == s1 {
                            let cx_caret = title_text_r.x - scroll_x + c.text_x(&rtxt, cur, RENAME_FONT_SIZE, true);
                            c.fill(r(cx_caret, title_r.y + 3.5, 1.5, title_r.h - 7.0), 0.5, WHITE);
                        }
                        c.set_clip(Some(grid));
                    }
                }
            } else {
                let th_anim = self.mo.on(("atitleh", &clip_path), thov, 14.0);
                if th_anim > 0.02 {
                    c.fill(title_r, 5.0, wa(0.06 * th_anim));
                }
                c.text(&clip_name, title_text_r, RENAME_FONT_SIZE, true, Al::L, mix(TEXT, WHITE, h.max(th_anim)));
            }
            let sub_y = dcard.y + th + 27.0;
            let g_anim = self.mo.on(("agameh", &clip_path), ghov, 14.0);
            if g_anim > 0.02 {
                c.fill(r(dcard.x + 7.0, sub_y, game_w + 2.0, 18.0), 4.0, wa(0.08 * g_anim));
            }
            c.text(game_lbl, r(dcard.x + 10.0, sub_y, game_w, 18.0), 11.5, false, Al::L, mix(SUB, WHITE, g_anim));
            let rest = format!(" · {}", size_name(clip_bytes));
            let rest_x = dcard.x + 10.0 + game_w - 2.0;
            let rest_w = (dcard.right() - 10.0 - rest_x).max(0.0);
            if rest_w > 12.0 {
                c.text(&rest, r(rest_x, sub_y, rest_w, 18.0), 11.5, false, Al::L, SUB);
            }
        }
        for p in want_thumbs {
            self.request_thumb(&p);
        }
        self.hit_clip = None;
        c.set_clip(None);
        self.scrollbar(
            c,
            r(area.right() - 10.0, grid.y, 6.0, grid.h),
            grid.h,
            self.archive_scroll,
            max_scroll,
            Action::ScrollBarArchive,
        );
    }
}
