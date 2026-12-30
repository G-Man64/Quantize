//! Batch Discord compression page (`Page::Compress`):
//! Select any mix of raw clips and cut clips, compress them to the configured Discord size limit
//! into the compressed clips folder with live total + per-video progress bars, then open the folder,
//! copy all at once, or copy 1-by-1 so each clip posts as its own clean Discord message.

use super::widgets::{Menu, CTL};
use super::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum CompressFilter {
    All,
    Raw,
    Cut,
}

#[derive(Clone, PartialEq, Debug)]
pub(super) enum JobStatus {
    Pending,
    Running { frac: f32, speed_x: f32, eta_s: Option<u32> },
    Done { out: PathBuf, bytes: u64, copied: bool, archived: bool },
    Failed(String),
    Cancelled,
}

#[derive(Clone)]
pub(super) struct CompressJob {
    pub src: PathBuf,
    pub name: String,
    pub kind: media::ClipKind,
    pub game: Option<String>,
    pub src_bytes: u64,
    pub dur: Option<f64>,
    pub status: JobStatus,
}

const PAD: f32 = 18.0;

fn fmt_eta(sec: u32) -> String {
    if sec >= 60 {
        format!("~{}m {:02}s", sec / 60, sec % 60)
    } else {
        format!("~{sec}s")
    }
}

impl UiState {
    pub(super) fn refresh_compressed_stems(&mut self) {
        self.compressed_stems.clear();
        let dir = self.settings.effective_compressed_folder();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_file() && media::is_video_ext(&p) {
                    if let Some(stem) = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()) {
                        self.compressed_stems.insert(stem);
                    }
                }
            }
        }
    }

    pub(super) fn is_already_compressed(&self, clip: &Clip) -> bool {
        if self.compressed_stems.is_empty() {
            return false;
        }
        let stem = clip.name().to_lowercase();
        self.compressed_stems.contains(&stem)
            || self.compressed_stems.contains(&format!("{stem} (discord)"))
    }

    pub(super) fn compress_visible_indices(&self) -> Vec<usize> {
        let q = self.compress_search.trim().to_lowercase();
        let mut out = Vec::with_capacity(self.clips.len());
        for (i, c) in self.clips.iter().enumerate() {
            match self.compress_filter {
                CompressFilter::All => {}
                CompressFilter::Raw if c.kind == media::ClipKind::Raw => {}
                CompressFilter::Cut if c.kind == media::ClipKind::Cut => {}
                _ => continue,
            }
            if self.compress_fav_only && !self.favorites.contains(&c.path) {
                continue;
            }
            if self.compress_queued_only && !self.compress_selected.contains(&c.path) {
                continue;
            }
            if let Some(ref gf) = self.compress_game_filter {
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

    /// Weighted overall batch progress `(overall_frac, done_n, fail_n, total_out_bytes, active_speed)`.
    pub(super) fn compress_overall_stats(&self) -> (f32, usize, usize, u64, f32) {
        let mut done_n = 0usize;
        let mut fail_n = 0usize;
        let mut total_out_bytes = 0u64;
        let mut active_speed = 0.0f32;
        let mut total_w = 0.0f64;
        let mut done_w = 0.0f64;
        for j in &self.compress_jobs {
            let w = j.dur.filter(|&d| d > 0.2).unwrap_or_else(|| (j.src_bytes as f64 / 1_000_000.0).max(1.0));
            total_w += w;
            match &j.status {
                JobStatus::Done { bytes, .. } => {
                    done_n += 1;
                    done_w += w;
                    total_out_bytes += *bytes;
                }
                JobStatus::Failed(_) | JobStatus::Cancelled => {
                    fail_n += 1;
                    done_w += w;
                }
                JobStatus::Running { frac, speed_x, .. } => {
                    done_w += w * (frac.clamp(0.0, 1.0) as f64);
                    active_speed = *speed_x;
                }
                JobStatus::Pending => {}
            }
        }
        let overall = if total_w > 0.0 { (done_w / total_w) as f32 } else { 0.0 }.clamp(0.0, 1.0);
        (overall, done_n, fail_n, total_out_bytes, active_speed)
    }

    fn spawn_compress_worker(&mut self, indices: Vec<usize>) {
        if indices.is_empty() {
            return;
        }
        let dest_dir = self.settings.effective_compressed_folder();
        let mb = self.settings.discord_mb;
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.compress_cancel = cancel.clone();
        self.compress_running = true;
        self.compress_started = Some(Instant::now());
        self.compress_dest = Some(dest_dir.clone());
        let jobs_to_run: Vec<(usize, CompressJob)> = indices
            .into_iter()
            .filter_map(|idx| self.compress_jobs.get(idx).cloned().map(|j| (idx, j)))
            .collect();

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = std::fs::create_dir_all(&dest_dir);
            for (idx, job) in jobs_to_run {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = tx.send(WorkerMsg::BatchJobUpdate(idx, JobStatus::Cancelled));
                    continue;
                }
                let item_start = Instant::now();
                let dur_s = job.dur.or_else(|| media::seconds(&job.src)).unwrap_or(10.0).max(0.5);
                let _ = tx.send(WorkerMsg::BatchJobUpdate(
                    idx,
                    JobStatus::Running { frac: 0.0, speed_x: 0.0, eta_s: None },
                ));
                let last_emit = Mutex::new(Instant::now() - Duration::from_secs(1));
                let tx_p = tx.clone();
                let res = share::small_to(
                    &job.src,
                    Some(&dest_dir),
                    0.0,
                    1e9,
                    &Sound::SAME,
                    mb,
                    &|frac| {
                        let mut le = last_emit.lock().unwrap();
                        if frac >= 0.99 || le.elapsed() >= Duration::from_millis(60) {
                            *le = Instant::now();
                            let elapsed = item_start.elapsed().as_secs_f64().max(0.05);
                            let speed_x = if frac > 0.02 { (dur_s * frac as f64 / elapsed) as f32 } else { 0.0 };
                            let eta_s = if frac > 0.03 && frac < 0.995 {
                                Some(((elapsed / frac as f64) * (1.0 - frac as f64)).ceil() as u32)
                            } else {
                                None
                            };
                            let _ = tx_p.send(WorkerMsg::BatchJobUpdate(
                                idx,
                                JobStatus::Running { frac: frac.clamp(0.0, 1.0), speed_x, eta_s },
                            ));
                        }
                        !cancel.load(std::sync::atomic::Ordering::Relaxed)
                    },
                );
                match res {
                    Ok((out, _lost)) => {
                        let bytes = std::fs::metadata(&out).map_or(0, |m| m.len());
                        let _ = tx.send(WorkerMsg::BatchJobUpdate(
                            idx,
                            JobStatus::Done { out, bytes, copied: false, archived: false },
                        ));
                    }
                    Err(e) => {
                        let status = if e == share::STOPPED { JobStatus::Cancelled } else { JobStatus::Failed(e) };
                        let _ = tx.send(WorkerMsg::BatchJobUpdate(idx, status));
                    }
                }
            }
            let _ = tx.send(WorkerMsg::BatchFinished);
        });
    }

    pub(super) fn start_batch_compress(&mut self) {
        if self.compress_running || self.compress_selected.is_empty() {
            return;
        }
        self.stop_paste_queue();

        let mut jobs = Vec::new();
        for c in &self.clips {
            if self.compress_selected.contains(&c.path) {
                jobs.push(CompressJob {
                    src: c.path.clone(),
                    name: c.name(),
                    kind: c.kind,
                    game: c.game.clone(),
                    src_bytes: c.bytes,
                    dur: c.len,
                    status: JobStatus::Pending,
                });
            }
        }
        if jobs.is_empty() {
            return;
        }

        let indices: Vec<usize> = (0..jobs.len()).collect();
        self.compress_jobs = jobs;
        self.compress_scroll = 0.0;
        self.compress_scroll_target = 0.0;
        self.spawn_compress_worker(indices);
    }

    pub(super) fn retry_failed_compress(&mut self) {
        if self.compress_running {
            return;
        }
        self.stop_paste_queue();
        let mut indices = Vec::new();
        for (i, j) in self.compress_jobs.iter_mut().enumerate() {
            if matches!(j.status, JobStatus::Failed(_) | JobStatus::Cancelled) {
                j.status = JobStatus::Pending;
                indices.push(i);
            }
        }
        self.spawn_compress_worker(indices);
    }

    pub(super) fn stop_paste_queue(&mut self) {
        self.paste_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        self.paste_active = false;
        self.paste_auto = false;
        self.paste_queue.clear();
        self.paste_idx = 0;
    }

    pub(super) fn start_paste_one_by_one(&mut self, from_idx: usize) {
        let done_paths: Vec<PathBuf> = self
            .compress_jobs
            .iter()
            .filter_map(|j| match &j.status {
                JobStatus::Done { out, .. } => Some(out.clone()),
                _ => None,
            })
            .collect();
        if done_paths.is_empty() {
            return;
        }
        self.paste_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let start = from_idx.min(done_paths.len().saturating_sub(1));
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.paste_cancel = cancel.clone();
        self.paste_queue = done_paths.clone();
        self.paste_idx = start;
        self.paste_active = true;
        self.paste_auto = true;

        let tx = self.tx.clone();
        std::thread::spawn(move || {
            for idx in start..done_paths.len() {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let path = &done_paths[idx];
                let _ = tx.send(WorkerMsg::PasteReady { idx, auto: true });
                match media::copy_file_wait_paste(path, &cancel) {
                    media::PasteWait::Pasted => {
                        // Brief pause so Discord finishes reading/attaching before next clip enters clipboard
                        for _ in 0..10 {
                            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                    media::PasteWait::ImmediateManager => {
                        // Clipboard manager grabbed it immediately; stay on this clip in manual step mode
                        let _ = tx.send(WorkerMsg::PasteReady { idx, auto: false });
                        return;
                    }
                    media::PasteWait::Cancelled => {
                        return;
                    }
                }
            }
            let _ = tx.send(WorkerMsg::PasteFinished);
        });
    }

    pub(super) fn paste_next_manual(&mut self) {
        if self.paste_queue.is_empty() {
            self.start_paste_one_by_one(0);
            return;
        }
        let next = self.paste_idx + 1;
        if next >= self.paste_queue.len() {
            self.stop_paste_queue();
            self.notify("All compressed clips copied", false);
            return;
        }
        self.paste_cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        self.paste_idx = next;
        self.paste_active = true;
        self.paste_auto = false;
        let path = self.paste_queue[next].clone();
        let ok = media::copy_files_to_clipboard(&[path.clone()]);
        if ok {
            self.mark_job_copied(&path);
            self.notify(
                format!("Clip {}/{} copied — paste in Discord", next + 1, self.paste_queue.len()),
                false,
            );
        } else {
            self.notify("Install wl-clipboard or xclip to copy", true);
        }
    }

    pub(super) fn mark_job_copied(&mut self, out_path: &Path) {
        let mut to_archive: Vec<(PathBuf, Option<String>)> = Vec::new();
        for j in &mut self.compress_jobs {
            if let JobStatus::Done { ref out, ref mut copied, archived, .. } = j.status {
                if out == out_path {
                    *copied = true;
                    if j.kind == media::ClipKind::Cut && !archived {
                        to_archive.push((j.src.clone(), j.game.clone()));
                    }
                }
            }
        }
        for (src, game) in to_archive {
            self.maybe_archive_cut_clip(src, game);
        }
    }

    pub(super) fn draw_compress(&mut self, c: &mut Canvas, area: R) {
        let mut y = area.y + PAD;
        let left = area.x + PAD;
        let right = area.right() - PAD;
        let full_w = area.w - 2.0 * PAD;

        let raw_count = self.clips.iter().filter(|cl| cl.kind == media::ClipKind::Raw).count();
        let cut_count = self.clips.iter().filter(|cl| cl.kind == media::ClipKind::Cut).count();
        let total_clips = self.clips.len();

        // Top toolbar row
        if self.compress_jobs.is_empty() {
            let filter_items = vec![
                (format!("All ({total_clips})"), self.compress_filter == CompressFilter::All, Action::SetCompressFilter(CompressFilter::All)),
                (format!("Raw ({raw_count})"), self.compress_filter == CompressFilter::Raw, Action::SetCompressFilter(CompressFilter::Raw)),
                (format!("Cut ({cut_count})"), self.compress_filter == CompressFilter::Cut, Action::SetCompressFilter(CompressFilter::Cut)),
            ];
            let fw = self.segments_w(c, &filter_items);
            self.segments(c, r(left, y, fw, CTL), filter_items);

            // Right side: Discord limit dropdown + Select all/Clear + Compress button
            let sel_n = self.compress_selected.len();
            let go_label = if sel_n == 0 {
                "Compress".to_string()
            } else if sel_n == 1 {
                "Compress 1 clip".to_string()
            } else {
                format!("Compress {sel_n} clips")
            };
            let go_w = self.btn_w(c, &go_label, true);
            let mut rx = right - go_w;
            self.btn_tip(
                c,
                r(rx, y, go_w, CTL),
                &go_label,
                Some(icons::BRAND_DISCORD),
                false,
                sel_n > 0,
                Action::CompressStart,
                Some("Compress selected clips for Discord"),
            );

            let clr_w = self.btn_w(c, "Clear", false);
            rx -= clr_w + 8.0;
            if sel_n > 0 && rx > left + fw + 160.0 {
                self.btn(c, r(rx, y, clr_w, CTL), "Clear", None, false, false, Action::CompressSelectNone);
            } else {
                rx += clr_w + 8.0;
            }

            let all_w = self.btn_w(c, "Select all", false);
            rx -= all_w + 8.0;
            if rx > left + fw + 112.0 {
                self.btn(c, r(rx, y, all_w, CTL), "Select all", None, false, false, Action::CompressSelectAll);
            } else {
                rx += all_w + 8.0;
            }

            let mb_label = format!("{} MB", self.settings.discord_mb);
            let mb_w = 104.0;
            rx -= mb_w + 8.0;
            if rx > left + fw + 8.0 {
                self.select(c, r(rx, y, mb_w, CTL), Menu::DiscordLimit, None, &mb_label, Some("Target Discord upload limit"));
            }
            y += CTL + 10.0;

            // Row 2: Search, Favorites, Queued-only, Game filter, Uncompressed select & live batch summary
            let vis = self.compress_visible_indices();
            let sb_w = (full_w * 0.23).clamp(150.0, 220.0);
            let sb = r(left, y, sb_w, CTL);
            let shov = self.hit(sb, Action::CompressSearchBox);
            let sh = self.mo.on("csearch_hov", shov, 12.0);
            c.sunk(sb, 8.0);
            if self.compress_search_focus {
                c.ring(sb.grow(-0.5), 7.5, wa(0.45), 1.0);
            } else if sh > 0.04 {
                c.ring(sb.grow(-0.5), 7.5, wa(0.18 * sh), 1.0);
            }
            c.icon(icons::SEARCH, r(sb.x + 8.0, sb.y, 18.0, sb.h), 15.0, mix(SUB, WHITE, if self.compress_search_focus { 1.0 } else { sh * 0.6 }));
            let stxt = if self.compress_search.is_empty() { "Search..." } else { &self.compress_search };
            c.text(stxt, r(sb.x + 30.0, sb.y, sb.w - 38.0, sb.h), 12.5, false, Al::L, if self.compress_search.is_empty() { DIM } else { TEXT });

            let mut fx = sb.right() + 8.0;
            self.btn_tip(c, r(fx, y, 32.0, CTL), "", Some(icons::STAR), self.compress_fav_only, false, Action::ToggleCompressFavFilter, Some("Favorites only"));
            fx += 40.0;
            let q_lbl = if sel_n > 0 { format!("Queued ({sel_n})") } else { "Queued".into() };
            let qw = self.btn_w(c, &q_lbl, false);
            self.btn_tip(c, r(fx, y, qw, CTL), &q_lbl, None, self.compress_queued_only, false, Action::ToggleCompressQueuedOnly, Some("Show queued clips only"));
            fx += qw + 8.0;
            let g_lbl = self.compress_game_filter.clone().unwrap_or_else(|| "All games".into());
            let gw = 132.0;
            if fx + gw <= right {
                self.select(c, r(fx, y, gw, CTL), Menu::CompressGame, None, &g_lbl, Some("Filter by game"));
                fx += gw + 10.0;
            }

            let uncomp_vis = vis.iter().filter(|&&ci| !self.is_already_compressed(&self.clips[ci])).count();
            let mut r2x = right;
            if uncomp_vis > 0 && uncomp_vis < vis.len() {
                let u_lbl = format!("Select new ({uncomp_vis})");
                let uw = self.btn_w(c, &u_lbl, false);
                if r2x - uw >= fx + 8.0 {
                    r2x -= uw;
                    self.btn_tip(c, r(r2x, y, uw, CTL), &u_lbl, None, false, false, Action::CompressSelectUncompressed, Some("Select visible clips not yet in output folder"));
                    r2x -= 10.0;
                }
            }
            if r2x > fx + 60.0 {
                let limit_bytes = self.settings.discord_mb as u64 * 1_000_000;
                let (sel_bytes, fast_n) = self.clips.iter().filter(|cl| self.compress_selected.contains(&cl.path)).fold((0u64, 0usize), |(b, f), cl| {
                    (b + cl.bytes, f + usize::from(cl.bytes <= limit_bytes))
                });
                let sum_txt = if sel_n > 0 {
                    if fast_n > 0 {
                        format!("{sel_n} selected · {} · {fast_n} fast copy", size_name(sel_bytes))
                    } else {
                        format!("{sel_n} selected · {} raw", size_name(sel_bytes))
                    }
                } else {
                    format!("{} shown · Shift+click for range", vis.len())
                };
                c.text(&sum_txt, r(fx, y, r2x - fx, CTL), 11.5, false, Al::R, SUB);
            }
            y += CTL + 10.0;

            // Destination folder info bar
            let dest = self.settings.effective_compressed_folder();
            let info_h = 34.0;
            let info_bar = r(left, y, full_w, info_h);
            c.fill(info_bar, 8.0, C(0x161616, 1.0));
            c.ring(info_bar.grow(-0.5), 7.5, wa(0.07), 1.0);
            let open_w = self.btn_w(c, "Open", true);
            let chg_w = self.btn_w(c, "Change", false);
            let dest_txt = format!("Output: {}", dest.display());
            c.icon(icons::FOLDER, r(info_bar.x + 10.0, info_bar.y, 16.0, info_h), 15.0, SUB);
            c.text(&dest_txt, r(info_bar.x + 32.0, info_bar.y, (info_bar.w - open_w - chg_w - 58.0).max(80.0), info_h), 12.0, false, Al::L, SUB);
            self.btn_tip(c, r(info_bar.right() - open_w - chg_w - 14.0, info_bar.y + 3.0, chg_w, 28.0), "Change", None, false, false, Action::BrowseCompressedFolder, Some("Choose output folder"));
            self.btn_tip(c, r(info_bar.right() - open_w - 6.0, info_bar.y + 3.0, open_w, 28.0), "Open", Some(icons::FOLDER), false, false, Action::OpenCompressedFolder, Some("Open output folder"));
            y += info_h + 12.0;

            // Scrollable selection list of raw + cut clips
            let list_rect = r(left, y, full_w, (area.bottom() - y - PAD).max(80.0));
            if vis.is_empty() {
                let empty_msg = if self.compress_queued_only {
                    "No clips queued — press Q in Viewer/Editor or click clips to queue"
                } else if !self.compress_search.is_empty() || self.compress_fav_only || self.compress_game_filter.is_some() {
                    "No matching clips"
                } else {
                    match self.compress_filter {
                        CompressFilter::All => "No clips yet — save a clip first",
                        CompressFilter::Raw => "No raw clips yet",
                        CompressFilter::Cut => "No cut clips yet — trim one in Editor",
                    }
                };
                c.text(empty_msg, list_rect, 14.0, false, Al::C, SUB);
                return;
            }

            c.set_clip(Some(list_rect));
            self.hit_clip = Some(list_rect);
            let row_h = 66.0;
            let row_gap = 8.0;
            let step = row_h + row_gap;
            let max_scroll = (vis.len() as f32 * step - row_gap - list_rect.h).max(0.0);
            self.compress_max_scroll = max_scroll;
            self.compress_scroll_target = self.compress_scroll_target.clamp(0.0, max_scroll);
            self.compress_scroll = self.compress_scroll.clamp(0.0, max_scroll);

            let first_i = ((self.compress_scroll - step).max(0.0) / step).floor() as usize;
            let last_i = (((self.compress_scroll + list_rect.h + step) / step).ceil() as usize).min(vis.len());
            let limit_bytes = self.settings.discord_mb as u64 * 1_000_000;
            let mut want_thumbs = Vec::new();

            for i in first_i..last_i {
                let ci = vis[i];
                let path = self.clips[ci].path.clone();
                let name = self.clips[ci].name();
                let kind = self.clips[ci].kind;
                let bytes = self.clips[ci].bytes;
                let len = self.clips[ci].len;
                let game = self.clips[ci].game.clone();
                if !self.thumbs.contains_key(&path) && !self.thumb_req.contains(&path) {
                    want_thumbs.push(path.clone());
                }

                let ry = list_rect.y + i as f32 * step - self.compress_scroll;
                let row = r(list_rect.x, ry, list_rect.w - 14.0, row_h);
                let sel = self.compress_selected.contains(&path);
                let hov = self.hit(row, Action::CompressToggle(path.clone()));
                let down = self.is_pressed(row) && hov;
                let rh = self.mo.on(("crow", ci), hov, 12.0);
                let rp = self.mo.on(("crowp", ci), down, 9.0);
                let sk = self.mo.on(("csel", ci), sel, 16.0);
                let drow = r(row.x, row.y + 0.8 * rp, row.w, row.h);
                let bg = mix(mix(C(0x151515, 1.0), C(0x1d1d1d, 1.0), rh), C(0x232323, 1.0), sk.max(rp * 0.8));
                c.fill(drow, 9.0, bg);
                c.ring(drow.grow(-0.5), 8.5, wa(0.07 + 0.14 * rh + 0.28 * sk + 0.12 * rp), if sel { 1.25 } else { 1.0 });

                // Checkbox
                let cb = r(drow.x + 14.0, drow.y + (drow.h - 20.0) * 0.5, 20.0, 20.0);
                c.fill(cb, 5.0, mix(WELL, WHITE, sk));
                c.ring(cb.grow(-0.5), 4.5, mix(wa(0.24 + 0.20 * rh), WHITE, sk), 1.0);
                if sk > 0.15 {
                    c.icon(icons::CHECK, cb, 14.0, C(INK.0, sk));
                }

                // Mini thumbnail
                let tr = r(cb.right() + 12.0, drow.y + 7.0, 92.0, drow.h - 14.0);
                if let Some(img) = self.thumbs.get(&path) {
                    c.image(img, tr, 6.0);
                } else {
                    c.fill(tr, 6.0, WELL);
                    c.icon(icons::MOVIE, tr, 18.0, DIM);
                }

                // Right metadata column: size & fit badge
                let meta_w = 160.0;
                let fits = bytes <= limit_bytes;
                let sz_txt = size_name(bytes);
                let fit_txt = if fits { format!("Under {} MB", self.settings.discord_mb) } else { format!("Target {} MB", self.settings.discord_mb) };
                c.text(&sz_txt, r(drow.right() - meta_w - 14.0, drow.y + 12.0, meta_w, 20.0), 13.0, true, Al::R, TEXT);
                c.text(&fit_txt, r(drow.right() - meta_w - 14.0, drow.y + 34.0, meta_w, 18.0), 11.5, false, Al::R, if fits { GREEN } else { SUB });

                // Name + Kind badge + Duration/Game
                let tx = tr.right() + 14.0;
                let tw = (drow.right() - meta_w - 28.0 - tx).max(80.0);
                c.text(&name, r(tx, drow.y + 11.0, tw, 22.0), 13.5, true, Al::L, mix(TEXT, WHITE, rh));

                let kind_lbl = if kind == media::ClipKind::Cut { "Cut" } else { "Raw" };
                let kw = 38.0;
                let badge = r(tx, drow.y + 36.0, kw, 18.0);
                c.fill(badge, 4.0, if kind == media::ClipKind::Cut { C(0x232d26, 1.0) } else { C(0x232323, 1.0) });
                c.text(kind_lbl, badge, 10.5, true, Al::C, if kind == media::ClipKind::Cut { GREEN } else { SUB });

                let mut sub_x = badge.right() + 8.0;
                if self.is_already_compressed(&self.clips[ci]) {
                    let cw = 72.0;
                    let cbadge = r(sub_x, drow.y + 36.0, cw, 18.0);
                    c.fill(cbadge, 4.0, C(0x1f2f24, 1.0));
                    c.text("Compressed", cbadge, 10.0, true, Al::C, GREEN);
                    sub_x = cbadge.right() + 8.0;
                }

                let dur_str = len.map_or_else(|| "—".into(), clock);
                let sub = format!("{} · {}", dur_str, game.as_deref().unwrap_or(games::DESKTOP));
                c.text(&sub, r(sub_x, drow.y + 35.0, (drow.right() - meta_w - 28.0 - sub_x).max(40.0), 20.0), 12.0, false, Al::L, SUB);
            }
            for p in want_thumbs {
                self.request_thumb(&p);
            }
            self.hit_clip = None;
            c.set_clip(None);
            self.scrollbar(c, r(list_rect.right() - 6.0, list_rect.y, 6.0, list_rect.h), list_rect.h, self.compress_scroll, max_scroll, Action::ScrollBarCompress);
            return;
        }

        // ---- Active / Completed Compression Batch View ----
        let total = self.compress_jobs.len().max(1);
        let (overall, done_n, fail_n, total_out_bytes, active_speed) = self.compress_overall_stats();
        let overall_pct = (overall * 100.0).round() as u32;

        // Total Progress Summary Card
        let card_h = if self.paste_active { 142.0 } else { 114.0 };
        let card = r(left, y, full_w, card_h);
        c.fill(card, 11.0, C(0x171717, 1.0));
        c.ring(card.grow(-0.5), 10.5, wa(0.10), 1.0);

        let title = if self.compress_running {
            let cur = (done_n + fail_n + 1).min(total);
            format!("Compressing {cur}/{total} ({} MB target)", self.settings.discord_mb)
        } else if fail_n == 0 {
            format!("Done · {done_n} {} ({})", if done_n == 1 { "clip" } else { "clips" }, size_name(total_out_bytes))
        } else {
            format!("Finished · {done_n} done, {fail_n} failed")
        };
        let eta_total = if self.compress_running && overall > 0.03 {
            self.compress_started.map(|st| {
                let el = st.elapsed().as_secs_f64();
                ((el / overall as f64) * (1.0 - overall as f64)).ceil() as u32
            })
        } else {
            None
        };
        let right_stat = if self.compress_running {
            let mut parts = vec![format!("{overall_pct}%")];
            if active_speed > 0.05 {
                parts.push(format!("{active_speed:.1}x"));
            }
            if let Some(eta) = eta_total {
                parts.push(fmt_eta(eta));
            }
            parts.join(" · ")
        } else {
            format!("{overall_pct}%")
        };
        c.text(&title, r(card.x + 16.0, card.y + 12.0, card.w - 220.0, 22.0), 14.0, true, Al::L, TEXT);
        c.text(&right_stat, r(card.right() - 210.0, card.y + 12.0, 194.0, 22.0), 13.0, true, Al::R, if !self.compress_running && fail_n == 0 { GREEN } else { WHITE });

        // Overall progress bar
        let pbar = r(card.x + 16.0, card.y + 42.0, card.w - 32.0, 10.0);
        c.fill(pbar, 5.0, WELL);
        let smooth_overall = self.mo.to("comp_all_bar", overall, overall, 18.0).clamp(0.0, 1.0);
        let fill_w = (pbar.w * smooth_overall).max(if smooth_overall > 0.005 { 10.0 } else { 0.0 });
        if fill_w > 0.0 {
            let col = if !self.compress_running && fail_n == 0 { GREEN } else { WHITE };
            c.fill(r(pbar.x, pbar.y, fill_w, pbar.h), 5.0, col);
        }

        // Action row inside summary card
        let ay = card.y + 66.0;
        let mut ax = card.x + 16.0;
        if self.compress_running {
            let cw = self.btn_w(c, "Cancel", true);
            self.btn_tip(c, r(ax, ay, cw, CTL), "Cancel", Some(icons::X), false, false, Action::CompressCancel, Some("Stop batch"));
        } else {
            if done_n > 0 {
                let ow = self.btn_w(c, "Open folder", true);
                self.btn_tip(c, r(ax, ay, ow, CTL), "Open folder", Some(icons::FOLDER), false, false, Action::OpenCompressedFolder, Some("Open output folder"));
                ax += ow + 8.0;

                if done_n >= 2 {
                    if self.paste_active {
                        let at_last = self.paste_idx + 1 >= self.paste_queue.len();
                        let next_lbl = if at_last {
                            format!("Finish ({}/{})", self.paste_queue.len(), self.paste_queue.len())
                        } else {
                            format!("Copy next ({}/{})", self.paste_idx + 2, self.paste_queue.len())
                        };
                        let nw = self.btn_w(c, &next_lbl, true);
                        self.btn_tip(
                            c,
                            r(ax, ay, nw, CTL),
                            &next_lbl,
                            Some(if at_last { icons::CHECK } else { icons::BRAND_DISCORD }),
                            false,
                            true,
                            Action::PasteNextManual,
                            Some(if at_last { "Finish paste queue" } else { "Copy next clip" }),
                        );
                        ax += nw + 8.0;
                        let sw = self.btn_w(c, "Stop", true);
                        self.btn_tip(c, r(ax, ay, sw, CTL), "Stop", Some(icons::X), false, false, Action::PasteStop, Some("Stop paste queue"));
                        ax += sw + 8.0;
                    } else {
                        let seq_lbl = "Paste 1-by-1";
                        let sw = self.btn_w(c, seq_lbl, true);
                        self.btn_tip(c, r(ax, ay, sw, CTL), seq_lbl, Some(icons::BRAND_DISCORD), false, true, Action::PasteOneByOne, Some("Copy one clip at a time for separate Discord messages"));
                        ax += sw + 8.0;
                    }
                    let all_lbl = "Copy all";
                    let aw = self.btn_w(c, all_lbl, true);
                    self.btn_tip(c, r(ax, ay, aw, CTL), all_lbl, Some(icons::COPY), false, false, Action::CompressCopyAll, Some("Copy all clips together"));
                    ax += aw + 8.0;
                } else {
                    let clbl = "Copy for Discord";
                    let cw = self.btn_w(c, clbl, true);
                    self.btn_tip(c, r(ax, ay, cw, CTL), clbl, Some(icons::BRAND_DISCORD), false, true, Action::CompressCopyAll, Some("Copy clip to clipboard"));
                    ax += cw + 8.0;
                }
            }
            if fail_n > 0 {
                let rlbl = format!("Retry failed ({fail_n})");
                let rw = self.btn_w(c, &rlbl, true);
                self.btn_tip(c, r(ax, ay, rw, CTL), &rlbl, Some(icons::REFRESH), false, done_n == 0, Action::CompressRetryFailed, Some("Retry only failed or cancelled clips"));
                ax += rw + 8.0;
            }
            let back_lbl = "New batch";
            let bw = self.btn_w(c, back_lbl, false);
            if card.right() - 16.0 - bw >= ax {
                self.btn_tip(c, r(card.right() - 16.0 - bw, ay, bw, CTL), back_lbl, None, false, false, Action::CompressClearBatch, Some("Back to clip list"));
            }
        }

        // Live 1-by-1 Discord paste helper status line
        if self.paste_active && !self.paste_queue.is_empty() {
            let cur_n = (self.paste_idx + 1).min(self.paste_queue.len());
            let tot_n = self.paste_queue.len();
            let cur_name = self.paste_queue.get(self.paste_idx)
                .and_then(|p| p.file_stem())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let hint = if self.paste_auto {
                format!("Clip {cur_n}/{tot_n} ({cur_name}) — Paste in Discord; next loads automatically")
            } else {
                format!("Clip {cur_n}/{tot_n} ({cur_name}) — Paste in Discord, then click Copy next")
            };
            c.text(&hint, r(card.x + 16.0, card.bottom() - 30.0, card.w - 32.0, 22.0), 12.0, false, Al::L, GREEN);
        }

        y += card_h + 14.0;

        // Individual Video Progress List
        let list_rect = r(left, y, full_w, (area.bottom() - y - PAD).max(80.0));
        c.set_clip(Some(list_rect));
        self.hit_clip = Some(list_rect);
        let row_h = 74.0;
        let row_gap = 8.0;
        let step = row_h + row_gap;
        let jobs_len = self.compress_jobs.len();
        let max_scroll = (jobs_len as f32 * step - row_gap - list_rect.h).max(0.0);
        self.compress_max_scroll = max_scroll;
        self.compress_scroll_target = self.compress_scroll_target.clamp(0.0, max_scroll);
        self.compress_scroll = self.compress_scroll.clamp(0.0, max_scroll);

        let first_i = ((self.compress_scroll - step).max(0.0) / step).floor() as usize;
        let last_i = (((self.compress_scroll + list_rect.h + step) / step).ceil() as usize).min(jobs_len);

        for i in first_i..last_i {
            let job = self.compress_jobs[i].clone();
            let ry = list_rect.y + i as f32 * step - self.compress_scroll;
            let row = r(list_rect.x, ry, list_rect.w - 14.0, row_h);
            let is_running = matches!(job.status, JobStatus::Running { .. });
            let is_paste_cur = self.paste_active && match &job.status {
                JobStatus::Done { out, .. } => self.paste_queue.get(self.paste_idx) == Some(out),
                _ => false,
            };
            c.fill(row, 9.0, if is_running || is_paste_cur { C(0x1c1c1c, 1.0) } else { C(0x151515, 1.0) });
            c.ring(
                row.grow(-0.5),
                8.5,
                if is_paste_cur { C(GREEN.0, 0.55) } else if is_running { wa(0.26) } else { wa(0.07) },
                1.0,
            );

            // Mini thumbnail
            let tr = r(row.x + 10.0, row.y + 9.0, 96.0, row.h - 18.0);
            if let Some(img) = self.thumbs.get(&job.src) {
                c.image(img, tr, 6.0);
            } else {
                c.fill(tr, 6.0, WELL);
                c.icon(icons::MOVIE, tr, 18.0, DIM);
            }

            let tx = tr.right() + 14.0;
            // Right-side per-clip buttons when done
            let mut right_limit = row.right() - 14.0;
            if let JobStatus::Done { ref out, copied, .. } = job.status {
                let rev_w = 32.0;
                right_limit -= rev_w;
                self.btn_tip(c, r(right_limit, row.y + (row.h - CTL) * 0.5, rev_w, CTL), "", Some(icons::FOLDER), false, false, Action::RevealClip(out.clone()), Some("Show compressed clip in file manager"));
                let clbl = if copied { "Copied" } else { "Copy" };
                let cw = self.btn_w(c, clbl, true);
                right_limit -= cw + 6.0;
                self.btn_tip(
                    c,
                    r(right_limit, row.y + (row.h - CTL) * 0.5, cw, CTL),
                    clbl,
                    Some(if copied { icons::CHECK } else { icons::COPY }),
                    copied,
                    false,
                    Action::CompressCopyOne(out.clone()),
                    Some("Copy this single clip for Discord"),
                );
                right_limit -= 12.0;
            }

            let content_w = (right_limit - tx).max(120.0);
            let (frac, bar_col, status_txt, status_col) = match &job.status {
                JobStatus::Pending => (0.0, SUB, "Queued".to_string(), DIM),
                JobStatus::Running { frac, speed_x, eta_s } => {
                    let pct = (frac * 100.0).round() as u32;
                    let mut p = vec![format!("{pct}%")];
                    if *speed_x > 0.05 {
                        p.push(format!("{speed_x:.1}x"));
                    }
                    if let Some(e) = eta_s {
                        p.push(fmt_eta(*e));
                    }
                    (*frac, WHITE, p.join(" · "), WHITE)
                }
                JobStatus::Done { bytes, archived, .. } => (
                    1.0,
                    GREEN,
                    if *archived {
                        format!("Archived · {} -> {}", size_name(job.src_bytes), size_name(*bytes))
                    } else {
                        format!("100% · {} -> {}", size_name(job.src_bytes), size_name(*bytes))
                    },
                    GREEN,
                ),
                JobStatus::Failed(e) => (1.0, RED, format!("Failed: {e}"), RED),
                JobStatus::Cancelled => (0.0, DIM, "Cancelled".to_string(), DIM),
            };

            let st_w = (c.measure(&status_txt, 12.0, true) + 12.0).min(content_w * 0.55);
            c.text(&job.name, r(tx, row.y + 11.0, (content_w - st_w - 8.0).max(60.0), 20.0), 13.0, true, Al::L, TEXT);
            c.text(&status_txt, r(right_limit - st_w, row.y + 11.0, st_w, 20.0), 12.0, true, Al::R, status_col);

            // Individual video progress bar
            let ibar = r(tx, row.y + 40.0, content_w, 7.0);
            c.fill(ibar, 3.5, WELL);
            let smooth_frac = self.mo.to(("comp_job_bar", i), frac, frac, 18.0).clamp(0.0, 1.0);
            if smooth_frac > 0.005 {
                c.fill(r(ibar.x, ibar.y, (ibar.w * smooth_frac).max(7.0), ibar.h), 3.5, bar_col);
            }

            let kind_lbl = if job.kind == media::ClipKind::Cut { "Cut" } else { "Raw" };
            let sub = format!("{kind_lbl} · {} · {}", job.dur.map_or_else(|| "—".into(), clock), size_name(job.src_bytes));
            c.text(&sub, r(tx, row.y + 51.0, content_w, 16.0), 11.0, false, Al::L, SUB);
        }

        self.hit_clip = None;
        c.set_clip(None);
        self.scrollbar(c, r(list_rect.right() - 6.0, list_rect.y, 6.0, list_rect.h), list_rect.h, self.compress_scroll, max_scroll, Action::ScrollBarCompress);
    }
}
