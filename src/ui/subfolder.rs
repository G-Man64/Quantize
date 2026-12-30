//! Change clip subfolder modal: move one or more clips into a new or existing game subfolder,
//! with live similarity-ranked suggestions as you type.

use super::widgets::CTL;
use super::*;

const SUGGESTION_ROW_H: f32 = 30.0;
const MAX_VISIBLE_ROWS: usize = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FolderChoice {
    pub name: String,
    pub clip_count: usize,
    pub in_target_root: bool,
}

pub(super) struct SubfolderPrompt {
    pub paths: Vec<PathBuf>,
    pub current_label: Option<String>,
    pub existing: Vec<FolderChoice>,
    pub input: RenameState,
    pub selected_idx: Option<usize>,
    pub scroll: f32,
    pub max_scroll: f32,
    pub list_rect: R,
    pub was_playing: bool,
}

fn norm_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn words_of(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Optimal string alignment (Damerau-Levenshtein) distance with early-exit threshold.
fn damerau_levenshtein(a: &[char], b: &[char]) -> usize {
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut d = vec![vec![0usize; n + 1]; m + 1];
    for i in 0..=m {
        d[i][0] = i;
    }
    for j in 0..=n {
        d[0][j] = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = val;
        }
    }
    d[m][n]
}

/// Score how closely `folder` matches user-typed `query` (higher is closer; `None` = not similar).
pub(super) fn folder_similarity_score(folder: &str, query: &str) -> Option<i32> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return Some(0);
    }
    let f_low = folder.to_lowercase();
    let q_low = q_trim.to_lowercase();
    let f_norm = norm_key(folder);
    let q_norm = norm_key(q_trim);

    // 1. Exact case-insensitive match
    if f_low == q_low {
        return Some(1000);
    }
    // 2. Exact normalized match (e.g. "repo" -> "R.E.P.O.")
    if !q_norm.is_empty() && f_norm == q_norm {
        return Some(950);
    }
    // 3. Direct prefix match
    if f_low.starts_with(&q_low) {
        let extra = (f_low.len().saturating_sub(q_low.len())).min(80) as i32;
        return Some(860 - extra);
    }
    if !q_norm.is_empty() && f_norm.starts_with(&q_norm) {
        let extra = (f_norm.len().saturating_sub(q_norm.len())).min(80) as i32;
        return Some(830 - extra);
    }

    let f_words = words_of(folder);
    // 4. Word-prefix match (e.g. "strike" -> "Counter-Strike 2", "silksong" -> "Hollow Knight Silksong")
    if !q_norm.is_empty() {
        if let Some(w_idx) = f_words.iter().position(|w| w.starts_with(&q_norm)) {
            return Some(760 - (w_idx.min(10) as i32) * 10);
        }
        // Multi-word query where every typed word prefixes a folder word
        let q_words = words_of(q_trim);
        if q_words.len() >= 2 && q_words.iter().all(|qw| f_words.iter().any(|fw| fw.starts_with(qw))) {
            return Some(745);
        }
        // Acronym / initials match (e.g. "cs2" -> "Counter-Strike 2", "hk" -> "Hollow Knight", "rl" -> "Rocket League")
        if f_words.len() >= 2 && q_norm.len() >= 2 {
            let initials: String = f_words
                .iter()
                .filter_map(|w| w.chars().next())
                .collect();
            if initials.starts_with(&q_norm) {
                let extra = (initials.len().saturating_sub(q_norm.len())).min(10) as i32;
                return Some(720 - extra * 5);
            }
        }
    }

    // 5. Substring match
    if let Some(pos) = f_low.find(&q_low) {
        return Some(620 - (pos.min(80) as i32));
    }
    if !q_norm.is_empty() {
        if let Some(pos) = f_norm.find(&q_norm) {
            return Some(600 - (pos.min(80) as i32));
        }
    }

    // 6. Fuzzy subsequence match (e.g. "valrnt" -> "Valorant", "eldring" -> "Elden Ring")
    if q_norm.len() >= 2 {
        let q_chars: Vec<char> = q_norm.chars().collect();
        let f_chars: Vec<char> = f_norm.chars().collect();
        let mut qi = 0usize;
        let mut prev_match: Option<usize> = None;
        let mut consecutive = 0i32;
        let mut gaps = 0i32;
        for (fi, &fc) in f_chars.iter().enumerate() {
            if qi < q_chars.len() && fc == q_chars[qi] {
                if let Some(pm) = prev_match {
                    if fi == pm + 1 {
                        consecutive += 1;
                    } else {
                        gaps += (fi - pm - 1) as i32;
                    }
                }
                prev_match = Some(fi);
                qi += 1;
            }
        }
        if qi == q_chars.len() {
            return Some((420 + consecutive * 18 - gaps * 3).max(310));
        }
    }

    // 7. Typo-tolerant edit distance (e.g. "Valroant" -> "Valorant", "Minecarft" -> "Minecraft")
    if q_norm.len() >= 3 {
        let q_chars: Vec<char> = q_norm.chars().collect();
        let max_dist = if q_chars.len() <= 4 {
            1
        } else if q_chars.len() <= 8 {
            2
        } else {
            3
        };
        let mut best_dist: Option<usize> = None;
        let mut consider = |cand: &str| {
            let c_chars: Vec<char> = cand.chars().collect();
            if c_chars.len() < 3 {
                return;
            }
            if c_chars.len().abs_diff(q_chars.len()) > max_dist {
                return;
            }
            let d = damerau_levenshtein(&q_chars, &c_chars);
            if d <= max_dist && d * 2 < c_chars.len().max(q_chars.len()) {
                best_dist = Some(best_dist.map_or(d, |b| b.min(d)));
            }
        };

        consider(&f_norm);
        // Also compare against same-length prefix of folder so mid-typing typos match (e.g. "valro" -> "Valorant")
        let f_chars: Vec<char> = f_norm.chars().collect();
        if f_chars.len() > q_chars.len() {
            let pref: String = f_chars[..q_chars.len()].iter().collect();
            consider(&pref);
        }
        for w in &f_words {
            consider(w);
            let w_chars: Vec<char> = w.chars().collect();
            if w_chars.len() > q_chars.len() {
                let pref: String = w_chars[..q_chars.len()].iter().collect();
                consider(&pref);
            }
        }
        if let Some(d) = best_dist {
            return Some(280 - (d as i32) * 45);
        }
    }

    None
}

/// Rank existing folders by similarity to `query`.
pub(super) fn rank_folders<'a>(existing: &'a [FolderChoice], query: &str) -> Vec<&'a FolderChoice> {
    let q = query.trim();
    if q.is_empty() {
        let mut all: Vec<&'a FolderChoice> = existing.iter().collect();
        all.sort_by(|a, b| {
            b.in_target_root
                .cmp(&a.in_target_root)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        return all;
    }
    let mut scored: Vec<(i32, &'a FolderChoice)> = existing
        .iter()
        .filter_map(|f| {
            let base = folder_similarity_score(&f.name, q)?;
            let bonus = if f.in_target_root { 15 } else { 0 };
            Some((base + bonus, f))
        })
        .collect();
    scored.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then_with(|| b.clip_count.cmp(&a.clip_count))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    scored.into_iter().map(|(_, f)| f).collect()
}

fn canon_or_self(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

impl SubfolderPrompt {
    pub(super) fn suggestions(&self) -> Vec<&FolderChoice> {
        rank_folders(&self.existing, &self.input.text)
    }

    pub(super) fn exact_existing_match(&self, raw: &str) -> Option<&FolderChoice> {
        let trimmed = raw.trim();
        let clean = settings::file_name(trimmed);
        if clean.is_empty() {
            return None;
        }
        let raw_low = trimmed.to_lowercase();
        let clean_low = clean.to_lowercase();
        let matches_name = |name: &str| {
            let nl = name.to_lowercase();
            nl == raw_low || nl == clean_low || nl.trim_end_matches('.') == clean_low
        };
        self.existing
            .iter()
            .find(|f| f.in_target_root && matches_name(&f.name))
            .or_else(|| self.existing.iter().find(|f| matches_name(&f.name)))
    }

    fn ensure_selected_visible(&mut self, count: usize) {
        let Some(sel) = self.selected_idx else { return };
        if count == 0 {
            return;
        }
        let visible_h = (count.min(MAX_VISIBLE_ROWS) as f32) * SUGGESTION_ROW_H;
        let row_top = sel as f32 * SUGGESTION_ROW_H;
        let row_bot = row_top + SUGGESTION_ROW_H;
        if row_top < self.scroll {
            self.scroll = row_top;
        } else if row_bot > self.scroll + visible_h {
            self.scroll = (row_bot - visible_h).max(0.0);
        }
        self.scroll = self.scroll.clamp(0.0, self.max_scroll);
    }
}

impl UiState {
    /// Determine which root folder (`Archive`, `Cut`, or `Raw`) owns `path`, and whether it belongs to Archive.
    pub(super) fn clip_root_for(&self, path: &Path) -> (PathBuf, bool) {
        let pc = canon_or_self(path);
        if self.settings.has_archive_folder() {
            let ac = canon_or_self(&self.settings.archive_folder);
            if pc.starts_with(&ac) || path.starts_with(&self.settings.archive_folder) {
                return (self.settings.archive_folder.clone(), true);
            }
        }
        let cut_root = self.settings.effective_cut_folder();
        let raw_root = self.settings.folder.clone();
        let cut_c = canon_or_self(&cut_root);
        let raw_c = canon_or_self(&raw_root);
        if cut_c != raw_c && (pc.starts_with(&cut_c) || path.starts_with(&cut_root)) {
            return (cut_root, false);
        }
        if pc.starts_with(&raw_c) || path.starts_with(&raw_root) {
            return (raw_root, false);
        }
        (raw_root, false)
    }

    /// Physical subfolder name of `path` relative to its root, or `None` if sitting directly in root.
    fn physical_subfolder_of(&self, path: &Path) -> Option<String> {
        let (root, _) = self.clip_root_for(path);
        let parent = path.parent()?;
        let root_c = canon_or_self(&root);
        let parent_c = canon_or_self(parent);
        if parent_c == root_c {
            return None;
        }
        parent.file_name().and_then(|n| n.to_str()).map(|s| s.to_string())
    }

    /// Gather all existing subfolders across the clip's root (first) and other configured roots.
    pub(super) fn collect_existing_subfolders(&self, target_root: &Path, is_archive: bool) -> Vec<FolderChoice> {
        let comp_c = canon_or_self(&self.settings.effective_compressed_folder());
        let target_c = canon_or_self(target_root);

        // Count clips per subfolder (case-insensitive key) in the active scope
        let mut counts: HashMap<String, usize> = HashMap::new();
        let source_clips = if is_archive { &self.archive_clips } else { &self.clips };
        for cl in source_clips {
            if let Some(sub) = self.physical_subfolder_of(&cl.path) {
                *counts.entry(sub.to_lowercase()).or_insert(0) += 1;
            }
        }

        let mut seen: HashMap<String, FolderChoice> = HashMap::new();
        let mut add_dir_children = |root: &Path, in_target: bool| {
            let Ok(rd) = std::fs::read_dir(root) else { return };
            for entry in rd.flatten() {
                let p = entry.path();
                if !p.is_dir() {
                    continue;
                }
                if canon_or_self(&p) == comp_c {
                    continue;
                }
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
                if name.starts_with('.') || name.trim().is_empty() {
                    continue;
                }
                let key = name.to_lowercase();
                let clip_count = *counts.get(&key).unwrap_or(&0);
                seen.entry(key)
                    .and_modify(|existing| {
                        if in_target && !existing.in_target_root {
                            existing.name = name.to_string();
                            existing.in_target_root = true;
                        }
                    })
                    .or_insert_with(|| FolderChoice {
                        name: name.to_string(),
                        clip_count,
                        in_target_root: in_target,
                    });
            }
        };

        // 1. Target root first so its exact casing wins
        add_dir_children(target_root, true);

        // 2. Also include subfolders from the other configured clip roots so cross-root game folders show up
        let mut other_roots = vec![self.settings.folder.clone(), self.settings.effective_cut_folder()];
        if self.settings.has_archive_folder() {
            other_roots.push(self.settings.archive_folder.clone());
        }
        for root in other_roots {
            if canon_or_self(&root) != target_c {
                add_dir_children(&root, false);
            }
        }

        // 3. Ensure any already-scanned archive/library games appear even if directory scan missed them
        for g in self.games_seen.iter().chain(self.archive_games_seen.iter()) {
            let clean = settings::file_name(g.trim());
            if clean.is_empty() {
                continue;
            }
            let key = clean.to_lowercase();
            let clip_count = *counts.get(&key).unwrap_or(&0);
            seen.entry(key).or_insert_with(|| FolderChoice {
                name: clean,
                clip_count,
                in_target_root: false,
            });
        }

        let mut list: Vec<FolderChoice> = seen.into_values().collect();
        list.sort_by(|a, b| {
            b.in_target_root
                .cmp(&a.in_target_root)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        list
    }

    pub(super) fn open_subfolder_prompt(&mut self, paths: Vec<PathBuf>) {
        let paths: Vec<PathBuf> = paths.into_iter().filter(|p| !p.as_os_str().is_empty()).collect();
        if paths.is_empty() {
            return;
        }
        let was_playing = self.player.as_ref().is_some_and(|p| p.playing);
        if was_playing {
            if let Some(ref mut pl) = self.player {
                pl.set_playing(false);
            }
        }

        let first = paths[0].clone();
        let (target_root, is_archive) = self.clip_root_for(&first);
        let existing = self.collect_existing_subfolders(&target_root, is_archive);

        // Determine current subfolder badge if all selected clips share one
        let mut common_sub: Option<Option<String>> = None;
        for p in &paths {
            let cur = self.physical_subfolder_of(p);
            match &common_sub {
                None => common_sub = Some(cur),
                Some(prev) if prev != &cur => {
                    common_sub = Some(None);
                    break;
                }
                _ => {}
            }
        }
        let current_label = match common_sub {
            Some(Some(s)) => Some(s),
            Some(None) if paths.len() == 1 => Some("Root folder".into()),
            _ => None,
        };

        self.renaming = None;
        self.editing = None;
        self.menu = None;
        self.mixer_open = false;
        self.editor_shortcuts_open = false;
        self.save_cut_prompt = None;

        self.subfolder_prompt = Some(SubfolderPrompt {
            paths,
            current_label,
            existing,
            input: RenameState::select_all_new(first, String::new()),
            selected_idx: None,
            scroll: 0.0,
            max_scroll: 0.0,
            list_rect: R::default(),
            was_playing,
        });
    }

    pub(super) fn cancel_subfolder_prompt(&mut self) {
        if let Some(prompt) = self.subfolder_prompt.take() {
            if prompt.was_playing {
                if let Some(ref mut pl) = self.player {
                    pl.set_playing(true);
                }
            }
        }
    }

    pub(super) fn confirm_subfolder_prompt(&mut self, chosen: Option<String>) {
        let Some(prompt) = self.subfolder_prompt.take() else { return };
        let target_raw = if let Some(c) = chosen {
            c
        } else if let Some(idx) = prompt.selected_idx {
            let sugg = prompt.suggestions();
            if let Some(f) = sugg.get(idx) {
                f.name.clone()
            } else {
                prompt.input.text.clone()
            }
        } else if let Some(exact) = prompt.exact_existing_match(&prompt.input.text) {
            exact.name.clone()
        } else {
            prompt.input.text.clone()
        };

        let trimmed = target_raw.trim();
        let clean = settings::file_name(trimmed);
        if clean.is_empty() {
            self.subfolder_prompt = Some(prompt);
            self.notify("Enter a subfolder name", true);
            return;
        }

        let was_playing = prompt.was_playing;
        self.move_clips_to_subfolder(prompt.paths, trimmed);
        if was_playing {
            if let Some(ref mut pl) = self.player {
                pl.set_playing(true);
            }
        }
    }

    pub(super) fn move_clips_to_subfolder(&mut self, paths: Vec<PathBuf>, subfolder: &str) {
        let clean = settings::file_name(subfolder.trim());
        if clean.is_empty() {
            self.notify("Enter a subfolder name", true);
            return;
        }

        let mut moved_count = 0usize;
        let mut updated_in_place = 0usize;
        let mut failed_err: Option<String> = None;
        let mut touched_library = false;
        let mut touched_archive = false;
        let mut favs_changed = false;
        let mut final_folder_name = clean.clone();

        for src in paths {
            if !src.is_file() {
                failed_err = Some("Clip no longer exists".into());
                continue;
            }
            let (root, is_archive) = self.clip_root_for(&src);
            if is_archive {
                touched_archive = true;
            } else {
                touched_library = true;
            }

            // Reuse exact existing folder casing/punctuation in `root` if a match exists (e.g. `R.E.P.O.` vs `R.E.P.O`)
            let mut resolved_name = clean.clone();
            if let Ok(rd) = std::fs::read_dir(&root) {
                let raw_low = subfolder.trim().to_lowercase();
                let clean_low = clean.to_lowercase();
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                            let nl = name.to_lowercase();
                            if nl == raw_low || nl == clean_low || nl.trim_end_matches('.') == clean_low {
                                resolved_name = name.to_string();
                                break;
                            }
                        }
                    }
                }
            }
            final_folder_name = resolved_name.clone();
            let dest_dir = root.join(&resolved_name);

            let same_dir = src
                .parent()
                .is_some_and(|p| canon_or_self(p) == canon_or_self(&dest_dir));
            if same_dir {
                let _ = games::set(&src, &resolved_name);
                if is_archive {
                    for cl in &mut self.archive_clips {
                        if cl.path == src {
                            cl.game = Some(resolved_name.clone());
                        }
                    }
                }
                updated_in_place += 1;
                continue;
            }

            if let Err(e) = std::fs::create_dir_all(&dest_dir) {
                failed_err = Some(format!("Could not create folder: {e}"));
                continue;
            }

            let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
            let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
            let mut dst = dest_dir.join(format!("{stem}.{ext}"));
            let mut idx = 2u32;
            while dst.exists() {
                dst = dest_dir.join(format!("{stem} {idx}.{ext}"));
                idx += 1;
            }

            if let Err(e) = media::move_file_safe(&src, &dst) {
                failed_err = Some(format!("Could not move clip: {e}"));
                continue;
            }

            // Update xattr game tag so Library game filter, display, and future cuts follow the new subfolder
            let _ = games::set(&dst, &resolved_name);

            // Clean up old subfolder if it is a direct child of `root` and is now completely empty
            if let Some(old_parent) = src.parent() {
                let root_c = canon_or_self(&root);
                let old_c = canon_or_self(old_parent);
                if old_c != root_c && old_parent.parent().is_some_and(|gp| canon_or_self(gp) == root_c) {
                    let _ = std::fs::remove_dir(old_parent);
                }
            }

            // Remap all in-memory UI state from old path to new path
            if let Some(ref mut pl) = self.player {
                if pl.path == src {
                    pl.path = dst.clone();
                }
            }
            if self.strip_for.as_deref() == Some(src.as_path()) {
                self.strip_for = Some(dst.clone());
            }
            for job in &mut self.cut_pending {
                if job.src == src {
                    job.src = dst.clone();
                    job.game = Some(resolved_name.clone());
                }
            }
            if self.favorites.remove(&src) {
                self.favorites.insert(dst.clone());
                favs_changed = true;
            }
            if self.selected.remove(&src) {
                self.selected.insert(dst.clone());
            }
            if self.archive_selected.remove(&src) {
                self.archive_selected.insert(dst.clone());
            }
            if self.compress_selected.remove(&src) {
                self.compress_selected.insert(dst.clone());
            }
            if self.lib_select_anchor.as_ref() == Some(&src) {
                self.lib_select_anchor = Some(dst.clone());
            }
            if self.archive_select_anchor.as_ref() == Some(&src) {
                self.archive_select_anchor = Some(dst.clone());
            }
            if self.compress_select_anchor.as_ref() == Some(&src) {
                self.compress_select_anchor = Some(dst.clone());
            }
            if let Some(th) = self.thumbs.remove(&src) {
                self.thumbs.insert(dst.clone(), th);
            }
            if self.thumb_req.remove(&src) {
                self.thumb_req.insert(dst.clone());
            }
            if let Some(ts) = self.new_clips.remove(&src) {
                self.new_clips.insert(dst.clone(), ts);
            }
            for cl in &mut self.archive_clips {
                if cl.path == src {
                    cl.path = dst.clone();
                    cl.game = Some(resolved_name.clone());
                }
            }
            moved_count += 1;
        }

        if favs_changed {
            self.save_favorites();
        }
        if touched_library {
            self.rescan();
            self.poke_watcher();
        }
        if touched_archive {
            self.refresh_archive_async();
        }

        if moved_count > 0 {
            let msg = if moved_count == 1 {
                format!("Moved to {final_folder_name}")
            } else {
                format!("Moved {moved_count} clips to {final_folder_name}")
            };
            if matches!(self.page, Page::Viewer | Page::Editor) {
                self.show_osd(msg.clone());
            }
            self.notify(msg, false);
        } else if updated_in_place > 0 {
            let msg = format!("Subfolder set to {final_folder_name}");
            if matches!(self.page, Page::Viewer | Page::Editor) {
                self.show_osd(msg.clone());
            }
            self.notify(msg, false);
        } else if let Some(err) = failed_err {
            self.notify(err, true);
        }
    }

    pub(super) fn subfolder_prompt_key(&mut self, key: &WKey, canvas: &Canvas) -> bool {
        if self.subfolder_prompt.is_none() {
            return false;
        }
        match key {
            WKey::Named(NamedKey::Escape) => self.cancel_subfolder_prompt(),
            WKey::Named(NamedKey::Enter) => self.confirm_subfolder_prompt(None),
            WKey::Named(NamedKey::ArrowDown) => {
                if let Some(ref mut prompt) = self.subfolder_prompt {
                    let count = prompt.suggestions().len();
                    if count > 0 {
                        let next = match prompt.selected_idx {
                            None => 0,
                            Some(i) => (i + 1).min(count - 1),
                        };
                        prompt.selected_idx = Some(next);
                        prompt.ensure_selected_visible(count);
                    }
                }
            }
            WKey::Named(NamedKey::ArrowUp) => {
                if let Some(ref mut prompt) = self.subfolder_prompt {
                    let count = prompt.suggestions().len();
                    match prompt.selected_idx {
                        Some(0) => prompt.selected_idx = None,
                        Some(i) => {
                            prompt.selected_idx = Some(i - 1);
                            prompt.ensure_selected_visible(count);
                        }
                        None => {}
                    }
                }
            }
            WKey::Named(NamedKey::Tab) => {
                if let Some(ref mut prompt) = self.subfolder_prompt {
                    let pick = {
                        let sugg = prompt.suggestions();
                        let idx = prompt.selected_idx.unwrap_or(0);
                        sugg.get(idx).map(|f| f.name.clone())
                    };
                    if let Some(name) = pick {
                        prompt.input.text = name;
                        prompt.input.cursor = prompt.input.text.len();
                        prompt.input.anchor = prompt.input.cursor;
                        prompt.input.ensure_cursor_visible(canvas);
                        prompt.selected_idx = None;
                        prompt.scroll = 0.0;
                    }
                }
            }
            _ => {
                let mods = self.mods;
                if let Some(ref mut prompt) = self.subfolder_prompt {
                    let before = prompt.input.text.clone();
                    Self::apply_text_input_key(&mut prompt.input, key, mods, canvas);
                    if prompt.input.text != before {
                        prompt.selected_idx = None;
                        prompt.scroll = 0.0;
                    }
                }
            }
        }
        true
    }

    pub(super) fn draw_subfolder_prompt(&mut self, c: &mut Canvas) {
        let Some((clip_count, current_label, typed_text, selected_idx, scroll, suggestions)) =
            self.subfolder_prompt.as_ref().map(|p| {
                let sugg: Vec<FolderChoice> = p.suggestions().into_iter().cloned().collect();
                (
                    p.paths.len(),
                    p.current_label.clone(),
                    p.input.text.clone(),
                    p.selected_idx,
                    p.scroll,
                    sugg,
                )
            })
        else {
            return;
        };

        let pop = self.mo.to("subfolder_dlg", 0.0, 1.0, 15.0);
        let all = r(0.0, 0.0, self.w, self.h);
        c.fill(all, 0.0, C(0x000000, 0.58 * pop));
        let _ = self.hit_ex(all, Action::CancelSubfolderPrompt, CursorIcon::Default, None);

        let visible_rows = suggestions.len().clamp(1, MAX_VISIBLE_ROWS);
        let list_h = visible_rows as f32 * SUGGESTION_ROW_H + 8.0;
        let dw = 468.0f32.min(self.w - 32.0);
        let dh = (182.0 + list_h + 10.0).min(self.h - 32.0);
        let dlg = r((self.w - dw) * 0.5, (self.h - dh) * 0.5 + (1.0 - pop) * 10.0, dw, dh);

        c.set_alpha(0.25 + 0.75 * pop);
        c.shadow(dlg, 14.0, 20.0, 0.72);
        c.fill(dlg, 14.0, C(0x161616, 1.0));
        c.ring(dlg.grow(-0.5), 13.5, wa(0.22), 1.0);
        let _ = self.hit_ex(dlg, Action::Nop, CursorIcon::Default, None);

        // Header title + current subfolder pill
        let mut right_used = 20.0;
        if let Some(ref cur) = current_label {
            let cur_w = (c.measure(cur, 11.5, true) + 18.0).clamp(52.0, 180.0);
            let cur_pill = r(dlg.right() - 20.0 - cur_w, dlg.y + 20.0, cur_w, 22.0);
            c.fill(cur_pill, 6.0, C(0x242424, 1.0));
            c.ring(cur_pill.grow(-0.5), 5.5, wa(0.12), 1.0);
            c.text(cur, r(cur_pill.x + 6.0, cur_pill.y, cur_pill.w - 12.0, cur_pill.h), 11.5, true, Al::C, SUB);
            right_used += cur_w + 10.0;
        }
        let title = if clip_count == 1 {
            "Change subfolder".to_string()
        } else {
            format!("Change subfolder ({clip_count} clips)")
        };
        c.text(&title, r(dlg.x + 20.0, dlg.y + 19.0, (dlg.w - 20.0 - right_used).max(80.0), 24.0), 15.0, true, Al::L, TEXT);
        c.text(
            "Type a new subfolder name or pick a similar existing folder",
            r(dlg.x + 20.0, dlg.y + 45.0, dlg.w - 40.0, 18.0),
            12.0,
            false,
            Al::L,
            SUB,
        );

        // Text input box
        let input_r = r(dlg.x + 20.0, dlg.y + 74.0, dlg.w - 40.0, 34.0);
        let _ = self.hit_ex(input_r, Action::SubfolderInput, CursorIcon::Text, None);
        if let Some(ref mut prompt) = self.subfolder_prompt {
            Self::draw_rename_state_box(c, &mut prompt.input, input_r, None);
        }
        if typed_text.is_empty() {
            c.text(
                "Type subfolder name...",
                r(input_r.x + 12.0, input_r.y, input_r.w - 20.0, input_r.h),
                12.5,
                false,
                Al::L,
                DIM,
            );
        }

        // Scrollable existing-folder suggestions list
        let list_top = input_r.bottom() + 10.0;
        let list_box = r(dlg.x + 20.0, list_top, dlg.w - 40.0, list_h);
        c.fill(list_box, 8.0, WELL);
        c.ring(list_box.grow(-0.5), 7.5, wa(0.10), 1.0);

        let inner = r(list_box.x + 4.0, list_box.y + 4.0, list_box.w - 8.0, list_box.h - 8.0);
        let full_h = suggestions.len() as f32 * SUGGESTION_ROW_H;
        let max_scroll = (full_h - inner.h).max(0.0);
        let clamped_scroll = scroll.clamp(0.0, max_scroll);
        if let Some(ref mut prompt) = self.subfolder_prompt {
            prompt.list_rect = list_box;
            prompt.max_scroll = max_scroll;
            prompt.scroll = clamped_scroll;
        }

        if suggestions.is_empty() {
            let clean = settings::file_name(typed_text.trim());
            let empty_msg = if clean.is_empty() {
                "No existing subfolders yet — type a name to create one".to_string()
            } else {
                format!("No similar folders — press Enter to create \"{clean}\"")
            };
            c.text(&empty_msg, r(inner.x + 10.0, inner.y, inner.w - 20.0, inner.h), 12.0, false, Al::L, SUB);
        } else {
            c.set_clip(Some(inner));
            self.hit_clip = Some(inner);
            for (i, choice) in suggestions.iter().enumerate() {
                let row = r(inner.x, inner.y + i as f32 * SUGGESTION_ROW_H - clamped_scroll, inner.w, SUGGESTION_ROW_H);
                if row.bottom() <= inner.y || row.y >= inner.bottom() {
                    continue;
                }
                let hov = self.hit_ex(row, Action::PickSubfolder(choice.name.clone()), CursorIcon::Pointer, None);
                let is_kbd = selected_idx == Some(i);
                let is_cur = current_label.as_deref().is_some_and(|cl| cl.eq_ignore_ascii_case(&choice.name));
                if is_kbd || hov {
                    c.fill(row, 6.0, wa(if is_kbd { 0.14 } else { 0.09 }));
                    if is_kbd {
                        c.ring(row.grow(-0.5), 5.5, wa(0.24), 1.0);
                    }
                }
                let ic_col = if is_kbd || hov { WHITE } else if is_cur { GREEN } else { SUB };
                c.icon(icons::FOLDER, r(row.x + 8.0, row.y, 16.0, row.h), 15.0, ic_col);

                let tag = if is_cur {
                    "Current".to_string()
                } else if choice.clip_count > 0 {
                    format!("{} {}", choice.clip_count, if choice.clip_count == 1 { "clip" } else { "clips" })
                } else {
                    String::new()
                };
                let tag_w = if tag.is_empty() { 0.0 } else { c.measure(&tag, 11.0, is_cur) + 14.0 };
                let name_x = row.x + 30.0;
                let name_w = (row.right() - name_x - tag_w - 8.0).max(40.0);
                c.text(
                    &choice.name,
                    r(name_x, row.y, name_w, row.h),
                    12.5,
                    is_kbd || is_cur,
                    Al::L,
                    if is_kbd || hov { WHITE } else { TEXT },
                );
                if !tag.is_empty() {
                    c.text(
                        &tag,
                        r(row.right() - tag_w - 6.0, row.y, tag_w, row.h),
                        11.0,
                        is_cur,
                        Al::R,
                        if is_cur { GREEN } else { DIM },
                    );
                }
            }
            self.hit_clip = None;
            c.set_clip(None);
            if max_scroll > 1.0 {
                let th = (inner.h * inner.h / full_h).max(22.0);
                let ty = inner.y + clamped_scroll / max_scroll * (inner.h - th);
                c.fill(r(list_box.right() - 5.0, ty, 3.0, th), 1.5, wa(0.30));
            }
        }

        // Footer row: keyboard hint + Cancel + Move / Create & move
        let by = dlg.bottom() - 18.0 - CTL;
        let creating_new = {
            let clean = settings::file_name(typed_text.trim());
            selected_idx.is_none()
                && !clean.is_empty()
                && self.subfolder_prompt.as_ref().is_none_or(|p| p.exact_existing_match(&clean).is_none())
        };
        let go_lbl = if creating_new { "Create & move" } else { "Move" };
        let go_icon = if creating_new { icons::PLUS } else { icons::FOLDER_SHARE };
        let gw = self.btn_w(c, go_lbl, true);
        let cancel_x = dlg.right() - 20.0 - gw - 102.0;
        let hint_w = (cancel_x - (dlg.x + 20.0) - 8.0).max(0.0);
        if hint_w >= 110.0 {
            c.text("↑↓ pick · Tab fill · Enter", r(dlg.x + 20.0, by, hint_w, CTL), 11.0, false, Al::L, DIM);
        }
        self.btn(c, r(cancel_x, by, 94.0, CTL), "Cancel", None, false, false, Action::CancelSubfolderPrompt);
        self.btn(c, r(dlg.right() - 20.0 - gw, by, gw, CTL), go_lbl, Some(go_icon), false, true, Action::ConfirmSubfolderPrompt);
        c.set_alpha(1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(name: &str, count: usize, in_root: bool) -> FolderChoice {
        FolderChoice { name: name.into(), clip_count: count, in_target_root: in_root }
    }

    #[test]
    fn similarity_ranks_exact_prefix_acronym_fuzzy_and_typos() {
        let folders = vec![
            choice("Counter-Strike 2", 12, true),
            choice("Valorant", 8, true),
            choice("R.E.P.O.", 4, true),
            choice("Hollow Knight Silksong", 3, true),
            choice("Elden Ring", 5, true),
            choice("Minecraft", 7, true),
            choice("Desktop", 2, true),
        ];

        // Exact normalized punctuation match
        let r = rank_folders(&folders, "repo");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("R.E.P.O."));

        // Acronym match ("cs2" -> "Counter-Strike 2")
        let r = rank_folders(&folders, "cs2");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("Counter-Strike 2"));

        // Word-prefix match ("silksong" -> "Hollow Knight Silksong")
        let r = rank_folders(&folders, "silksong");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("Hollow Knight Silksong"));

        // Fuzzy subsequence ("eldring" -> "Elden Ring")
        let r = rank_folders(&folders, "eldring");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("Elden Ring"));

        // Typo-tolerant match ("valroant" and mid-word "valro" -> "Valorant", "minecarft" -> "Minecraft")
        let r = rank_folders(&folders, "valroant");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("Valorant"));
        let r = rank_folders(&folders, "valro");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("Valorant"));
        let r = rank_folders(&folders, "minecarft");
        assert_eq!(r.first().map(|f| f.name.as_str()), Some("Minecraft"));

        // Unrelated new folder returns no matches
        let r = rank_folders(&folders, "zzz_brand_new_title");
        assert!(r.is_empty());
    }

    #[test]
    fn subfolder_modal_moves_clip_to_similar_existing_or_new_folder_and_updates_state() {
        let dir = std::env::temp_dir().join(format!("quantize-subfolder-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let raw_dir = dir.join("Raw");
        let arch_dir = dir.join("Archive");
        std::fs::create_dir_all(raw_dir.join("Desktop")).unwrap();
        std::fs::create_dir_all(raw_dir.join("Counter-Strike 2")).unwrap();
        std::fs::create_dir_all(raw_dir.join("Valorant")).unwrap();
        std::fs::create_dir_all(arch_dir.join("R.E.P.O.")).unwrap();
        std::fs::create_dir_all(arch_dir.join("Misc")).unwrap();

        let clip_a = raw_dir.join("Desktop/clip_a.mp4");
        let clip_b = raw_dir.join("Valorant/clip_b.mp4");
        let arch_clip = arch_dir.join("Misc/funny.mp4");
        std::fs::write(&clip_a, b"dummy clip a").unwrap();
        std::fs::write(&clip_b, b"dummy clip b").unwrap();
        std::fs::write(&arch_clip, b"dummy archive clip").unwrap();
        let _ = games::set(&clip_a, "Desktop");

        let mut canvas = Canvas::new(1280, 773, 1.0);
        let mut st = UiState::new(false, true);
        st.resize(1280, 773, 1.0);
        st.settings = Settings {
            unread: true,
            folder: raw_dir.clone(),
            archive_folder: arch_dir.clone(),
            folders: true,
            ..Default::default()
        };
        st.favorites.insert(clip_a.clone());
        st.rescan();
        st.refresh_archive_async();

        // 1. Open modal for misassigned clip_a, type "cs2", arrow-down to "Counter-Strike 2", Enter -> moves clip!
        st.execute(Action::PromptSubfolder(vec![clip_a.clone()]), &canvas);
        assert!(st.subfolder_prompt.is_some());
        st.draw(&mut canvas);

        for ch in ["c", "s", "2"] {
            assert!(st.subfolder_prompt_key(&WKey::Character(ch.into()), &canvas));
        }
        {
            let p = st.subfolder_prompt.as_ref().unwrap();
            let sugg = p.suggestions();
            assert_eq!(sugg.first().map(|f| f.name.as_str()), Some("Counter-Strike 2"));
        }
        assert!(st.subfolder_prompt_key(&WKey::Named(NamedKey::ArrowDown), &canvas));
        assert_eq!(st.subfolder_prompt.as_ref().unwrap().selected_idx, Some(0));
        st.draw(&mut canvas);
        assert!(st.subfolder_prompt_key(&WKey::Named(NamedKey::Enter), &canvas));
        assert!(st.subfolder_prompt.is_none());

        let moved_a = raw_dir.join("Counter-Strike 2/clip_a.mp4");
        assert!(!clip_a.exists());
        assert!(moved_a.exists());
        // Empty old "Desktop" subfolder was tidied up automatically
        assert!(!raw_dir.join("Desktop").exists());
        // xattr & favorites & library scan reflect the new subfolder
        assert_eq!(games::of_clip(&moved_a, &raw_dir), "Counter-Strike 2");
        assert!(st.favorites.contains(&moved_a));
        assert!(st.clips.iter().any(|c| c.path == moved_a && c.game.as_deref() == Some("Counter-Strike 2")));

        // 2. Typing a brand-new subfolder creates it and moves the clip there (also test Tab completion first)
        st.execute(Action::PromptSubfolder(vec![moved_a.clone()]), &canvas);
        for ch in ["v", "a", "l"] {
            assert!(st.subfolder_prompt_key(&WKey::Character(ch.into()), &canvas));
        }
        assert!(st.subfolder_prompt_key(&WKey::Named(NamedKey::Tab), &canvas));
        assert_eq!(st.subfolder_prompt.as_ref().unwrap().input.text, "Valorant");
        // Replace with a brand-new folder name and confirm
        st.subfolder_prompt.as_mut().unwrap().input.select_all();
        for ch in ["A", "r", "c"] {
            assert!(st.subfolder_prompt_key(&WKey::Character(ch.into()), &canvas));
        }
        assert!(st.subfolder_prompt_key(&WKey::Named(NamedKey::Space), &canvas));
        for ch in ["R", "a", "i", "d", "e", "r", "s"] {
            assert!(st.subfolder_prompt_key(&WKey::Character(ch.into()), &canvas));
        }
        st.draw(&mut canvas);
        assert!(st.subfolder_prompt_key(&WKey::Named(NamedKey::Enter), &canvas));
        let moved_a2 = raw_dir.join("Arc Raiders/clip_a.mp4");
        assert!(moved_a2.exists());
        assert_eq!(games::of_clip(&moved_a2, &raw_dir), "Arc Raiders");

        // 3. Picking an existing folder directly moves multiple clips & handles archive clips in archive_root
        st.execute(Action::PromptSubfolder(vec![moved_a2.clone(), clip_b.clone()]), &canvas);
        st.execute(Action::PickSubfolder("Valorant".into()), &canvas);
        assert!(raw_dir.join("Valorant/clip_a.mp4").exists());
        assert!(raw_dir.join("Valorant/clip_b.mp4").exists());

        // 4. Archive clip stays inside Archive root when changing subfolder
        st.execute(Action::PromptSubfolder(vec![arch_clip.clone()]), &canvas);
        st.execute(Action::PickSubfolder("R.E.P.O.".into()), &canvas);
        let moved_arch = arch_dir.join("R.E.P.O./funny.mp4");
        assert!(!arch_clip.exists());
        assert!(moved_arch.exists());
        assert!(st.archive_clips.iter().any(|c| c.path == moved_arch && c.game.as_deref() == Some("R.E.P.O.")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
