//! Query visible rows through TSVNCache, falling back to the SVN CLI. Outside
//! SVN working copies, one Git snapshot covers the entire listing.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arke_core::Entry;
use arke_platform::svn::{Status, cached, changes, immediate};
use gpui::{Context, Div, Pixels, Task, div, prelude::*};

use super::{Explorer, spawn_thread};
use crate::theme;

type Listing = (arke_core::Gen, u64);
type Visible = Vec<(Arc<str>, bool)>;

/// A uniform list measures a sample row, then draws one or more ranges. These
/// calls contribute to the same batch, including rows with no overlay.
#[derive(Default)]
struct Rows {
    seen: HashSet<Arc<str>>,
    queued: Visible,
    folders: bool,
}

impl Rows {
    fn collect<'a>(&mut self, rows: impl Iterator<Item = &'a Entry>) {
        for row in rows {
            if self.seen.contains(&row.name) {
                continue;
            }
            self.seen.insert(Arc::clone(&row.name));
            self.queued.push((Arc::clone(&row.name), row.is_dir_like()));
            self.folders |= row.is_dir_like();
        }
    }
}

fn merge(
    cache: &mut HashMap<String, Status>,
    rows: &Visible,
    mut result: HashMap<String, Status>,
) -> bool {
    let mut changed = false;
    for (name, _) in rows {
        let key = name.as_ref();
        match result.remove_entry(key) {
            Some((name, status)) => changed |= cache.insert(name, status) != Some(status),
            None => changed |= cache.remove(key).is_some(),
        }
    }
    changed
}

#[derive(Default)]
pub(super) struct WorkingCopy {
    #[cfg(test)]
    batches: usize,
    folder: Option<PathBuf>,
    rows: Rows,
    queried: Option<Listing>,
    skip_cache: bool,
    git: bool,
    cache: Option<HashMap<String, Status>>,
    lookup: Option<Task<()>>,
    revisit: Option<Task<()>>,
    attempt: usize,
    listing: Option<Listing>,
    states: HashMap<String, Status>,
    pending: Option<Task<()>>,
    summaries: Option<HashMap<String, Status>>,
    recursive: Option<Task<()>>,
    requested: Option<Listing>,
}

impl WorkingCopy {
    pub(super) fn get(&self, entry: &Entry) -> Option<Status> {
        let name = entry.name.as_ref();
        if let Some(cache) = &self.cache {
            return cache.get(name).copied();
        }
        let direct = *self.states.get(name)?;
        if !entry.is_dir_like() || direct == Status::Unversioned {
            return Some(direct);
        }
        // Never show a green check based solely on a folder's own properties.
        let summary = self.summaries.as_ref();
        match summary.and_then(|map| map.get(name)) {
            Some(Status::Conflict) => Some(Status::Conflict),
            _ if direct != Status::Normal => Some(direct),
            Some(changed) => Some(*changed),
            None => summary.map(|_| Status::Normal),
        }
    }
}

impl Explorer {
    #[cfg(test)]
    pub(crate) fn vcs_batches(&self) -> usize {
        self.vcs.batches
    }

    pub(super) fn sync_vcs(&mut self) {
        let Some(model) = &self.model else {
            self.vcs = WorkingCopy::default();
            return;
        };
        if self.vcs.folder.as_ref() != Some(&model.path) {
            self.vcs = WorkingCopy {
                folder: Some(model.path.clone()),
                ..WorkingCopy::default()
            };
        }
    }

    pub(super) fn vcs_shown(
        &mut self,
        entries: &[Entry],
        items: impl Iterator<Item = usize>,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = &self.model else { return };
        if !model.complete {
            return;
        }
        let listing = (model.generation, model.version);
        if self.vcs.queried != Some(listing) {
            if self.vcs.queried.is_some() {
                self.vcs.attempt = 0;
            }
            self.vcs.queried = Some(listing);
            self.vcs.lookup = None;
            self.vcs.revisit = None;
            self.vcs.skip_cache = false;
            if !self.vcs.git
                && let Some(cache) = &mut self.vcs.cache
            {
                cache.retain(|name, _| self.vcs.rows.seen.contains(name.as_str()));
            }
            self.vcs.rows = Rows::default();
        }
        if self.vcs.skip_cache {
            return;
        }
        self.vcs.rows.collect(items.filter_map(|i| entries.get(i)));
        if self.vcs.lookup.is_some() || self.vcs.rows.queued.is_empty() {
            return;
        }
        let path = model.path.clone();
        #[cfg(test)]
        {
            self.vcs.batches += 1;
        }
        self.vcs.lookup = Some(cx.spawn(async move |this, cx| {
            // Drain after layout so the sample, visible rows and groups travel together.
            let Ok(visible) = this.update(cx, |this, _| std::mem::take(&mut this.vcs.rows.queued))
            else {
                return;
            };
            let (visible, result, path) = cx
                .background_executor()
                .spawn(async move {
                    let result = cached(&path, &visible);
                    (visible, result, path)
                })
                .await;
            let git = if matches!(result, Some(None)) {
                // Let navigation and bursts of file watcher events settle first.
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                cx.background_executor()
                    .spawn(async move { arke_platform::git::status(&path) })
                    .await
            } else {
                None
            };
            let _ = this.update(cx, |this, cx| {
                this.vcs.lookup = None;
                let mut redraw = !this.vcs.rows.queued.is_empty();
                if this.vcs.git && git.is_none() {
                    this.vcs.cache = None;
                    redraw = true;
                }
                this.vcs.git = git.is_some();
                if let Some(states) = result {
                    if let Some(states) = states {
                        let cache = this.vcs.cache.get_or_insert_with(HashMap::new);
                        redraw |= merge(cache, &visible, states);
                        this.recheck_cache(cx);
                    } else {
                        this.vcs.skip_cache = true;
                        redraw |= this.vcs.cache != git;
                        this.vcs.cache = git;
                        if this.vcs.git {
                            this.recheck_cache(cx);
                        }
                    }
                    redraw |= !this.vcs.states.is_empty();
                    this.vcs.pending = None;
                    this.vcs.recursive = None;
                    this.vcs.listing = None;
                    this.vcs.states.clear();
                    this.vcs.summaries = None;
                } else {
                    // The CLI fallback covers this entire listing, including later scrolls.
                    this.vcs.skip_cache = true;
                    this.recheck_cache(cx);
                    this.fallback_svn(cx);
                }
                if redraw {
                    cx.notify();
                }
            });
        }));
    }

    fn recheck_cache(&mut self, cx: &mut Context<Self>) {
        if self.vcs.revisit.is_some() {
            return;
        }
        let delay = match self.vcs.attempt {
            // Staging, commits and changes below a child may bypass the directory watcher.
            _ if self.vcs.git => 15,
            0 => 3,
            1 => 6,
            _ if self.vcs.rows.folders && !self.vcs.skip_cache => 15,
            _ => return,
        };
        self.vcs.attempt += 1;
        self.vcs.revisit = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(delay))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.vcs.queried = None;
                cx.notify();
            });
        }));
    }

    fn fallback_svn(&mut self, cx: &mut Context<Self>) {
        let Some(model) = &self.model else { return };
        let listing = (model.generation, model.version);
        if !model.complete || self.vcs.pending.is_some() || self.vcs.listing == Some(listing) {
            return;
        }
        let path = model.path.clone();
        let delay = if self.vcs.listing.is_some_and(|(g, _)| g == listing.0) {
            120
        } else {
            35
        };
        self.vcs.pending = Some(cx.spawn(async move |this, cx| {
            // Skip folders passed through quickly and coalesce bursts of watcher events.
            cx.background_executor()
                .timer(Duration::from_millis(delay))
                .await;
            let Ok(Some((listing, entries))) = this.read_with(cx, |this, _| {
                let model = this.model.as_ref()?;
                model
                    .complete
                    .then(|| ((model.generation, model.version), model.entries.clone()))
            }) else {
                let _ = this.update(cx, |this, _| this.vcs.pending = None);
                return;
            };
            let (states, needs_summary) = cx
                .background_executor()
                .spawn(async move {
                    let states = immediate(&path);
                    let needs_summary = !states.is_empty()
                        && entries.iter().any(|entry| {
                            entry.is_dir_like()
                                && states
                                    .get(entry.name.as_ref())
                                    .is_some_and(|s| *s != Status::Unversioned)
                        });
                    (states, needs_summary)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.vcs.pending = None;
                this.vcs.listing = Some(listing);
                this.vcs.cache = None;
                let redraw = !states.is_empty() || !this.vcs.states.is_empty();
                this.vcs.states = states;
                if needs_summary {
                    this.vcs.requested = Some(listing);
                    this.refresh_svn_folders(cx);
                } else {
                    this.vcs.requested = None;
                    this.vcs.summaries = None;
                    this.vcs.recursive = None;
                }
                if redraw
                    || this
                        .model
                        .as_ref()
                        .is_some_and(|m| (m.generation, m.version) != listing)
                {
                    cx.notify();
                }
            });
        }));
    }

    fn refresh_svn_folders(&mut self, cx: &mut Context<Self>) {
        if self.vcs.recursive.is_some() {
            return;
        }
        let (Some(listing), Some(path)) = (self.vcs.requested, self.vcs.folder.clone()) else {
            return;
        };
        self.vcs.recursive = Some(cx.spawn(async move |this, cx| {
            // Leave GPUI workers free for direct scans. Collapse changes during a
            // long walk into one follow-up, even if the folder changes continuously.
            let (tx, rx) = flume::bounded(1);
            spawn_thread("svn-folders", move || {
                let _ = tx.send(changes(&path));
            });
            let result = rx.recv_async().await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                this.vcs.recursive = None;
                this.vcs.summaries = result;
                if this.vcs.requested != Some(listing) {
                    this.refresh_svn_folders(cx);
                }
                cx.notify();
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arke_core::entry::EntryKind;

    #[test]
    fn measurement_and_groups_share_a_single_batch() {
        let files: Vec<_> = (0..32)
            .map(|i| Entry::new(format!("f{i}"), EntryKind::File, 0, None, 0))
            .collect();
        let mut rows = Rows::default();
        let mut cache = HashMap::new();
        for frame in 0..180 {
            rows.collect(files[..1].iter());
            rows.collect(files[..1].iter());
            rows.collect(files[..12].iter());
            rows.collect(files[12..].iter());
            let batch = std::mem::take(&mut rows.queued);
            assert_eq!(batch.len(), if frame == 0 { 32 } else { 0 });
            if frame == 0 {
                let result = HashMap::from([("f10".to_owned(), Status::Modified)]);
                assert!(merge(&mut cache, &batch, result));
            }
            assert_eq!(cache["f10"], Status::Modified);
        }
    }

    #[test]
    fn partial_results_never_clear_unrelated_rows() {
        let mut cache = HashMap::from([("dir".to_owned(), Status::Modified)]);
        let batch = vec![(Arc::from("file"), false)];
        let result = HashMap::from([("file".to_owned(), Status::Normal)]);
        assert!(merge(&mut cache, &batch, result.clone()));
        assert!(!merge(&mut cache, &batch, result));
        assert!(merge(&mut cache, &batch, HashMap::new()));
        assert!(!cache.contains_key("file"));
        assert_eq!(cache["dir"], Status::Modified);
    }
}

/// Leave the lower corners free for the shortcut arrow and default application.
pub(super) fn badge(status: Status, icon: Pixels) -> Div {
    let (glyph, color) = match status {
        Status::Normal => ("✓", theme::VCS_NORMAL),
        Status::Modified => ("!", theme::VCS_MODIFIED),
        Status::Added => ("+", theme::VCS_ADDED),
        Status::Deleted => ("−", theme::VCS_DELETED),
        Status::Conflict => ("×", theme::VCS_CONFLICT),
        Status::Unversioned => ("?", theme::VCS_UNVERSIONED),
    };
    let side = (icon * 0.4).clamp(theme::s_12(), theme::s_20());
    div()
        .absolute()
        .top_0()
        .left_0()
        .size(side)
        .rounded(theme::R_FULL)
        .bg(color)
        .text_color(theme::VCS_INK)
        .font_weight(theme::FW_STRONG)
        .text_size(side * 0.85)
        .line_height(side)
        .text_center()
        .child(glyph)
}
