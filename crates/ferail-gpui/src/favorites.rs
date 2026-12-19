//! Runtime state for the user-curated Favorites feature
//! ([`docs/features/FAVORITES.md`]).
//!
//! This is the GPUI entity behind the sidebar Favorites section
//! ([`crate::favorites_section::FavoritesSection`]) and the
//! source-of-truth every view observes for the §5 favorited-indicator
//! badge. Persistence is delegated to [`ferail_meta::MetadataDb`];
//! this module holds only the in-memory list, the path → id index used
//! by indicators, and a thin wrapper that schedules writes off the UI
//! thread (the Prime Directive forbids SQLite queries on the paint path,
//! and we extend that to action handlers for consistency).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ferail_core::favorites::{
    Favorite, FavoriteIcon, FavoriteId, FavoriteKind, FavoriteSort, FavoriteState, FavoriteTarget,
    fractional_between,
};
use ferail_meta::MetadataDb;
use gpui::{AppContext, Context, EventEmitter};

/// Events the entity emits when its state changes.
#[derive(Debug, Clone)]
pub enum FavoritesEvent {
    /// A new entry was appended or inserted. `index` is its position in
    /// the sorted entry list: useful for the §2.2 fade-in animation.
    Added {
        id: FavoriteId,
        index: usize,
    },
    /// An entry was removed. The full entry payload rides along so the
    /// `UndoOp::RemoveFavorite` variant (iter 6) can capture it without
    /// a separate clone.
    Removed(Favorite),
    /// One or more entries had their `sort_index` rewritten: drag
    /// reorder, keyboard reorder, or a one-shot sort.
    Reordered,
    Renamed(FavoriteId),
    IconChanged(FavoriteId),
    Repointed(FavoriteId),
    /// Brief one-shot pulse on the existing entry when a duplicate add
    /// is attempted (§2.2 dedup rule).
    DedupPulse(FavoriteId),
}

/// Outcome of an `add_path` call. Distinguishes "actually added" from
/// "already there, dedup-pulse fired" so callers know whether to commit
/// an undo entry, scroll-to, etc.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddOutcome {
    Added(FavoriteId),
    Existing(FavoriteId),
}

pub struct Favorites {
    entries: Vec<Favorite>,
    /// Canonical-path → id index. Drives §5 indicators across file
    /// list, tree, breadcrumb, current-folder header. Maintained
    /// incrementally on every mutation so view code can query in O(1).
    /// Only populated for `FavoriteTarget::Path` entries; saved-search
    /// and tag favorites (reserved) would need a parallel index.
    index: HashMap<PathBuf, FavoriteId>,
    /// Cached runtime availability state per favorite (§8). Updated
    /// off the UI thread on hydrate / add / repoint. Render reads from
    /// here, never touches the filesystem itself (Prime Directive).
    /// The watcher extension that flips state live on rename / delete /
    /// mount events is iter 11 polish; for v1 this snapshot is taken
    /// at startup and after explicit mutations.
    state: HashMap<FavoriteId, FavoriteState>,
    /// Shared metadata DB handle for write-back. `None` when running
    /// without a writable DB (in-memory tests, screenshot harness).
    db: Option<Arc<Mutex<MetadataDb>>>,
}

impl Favorites {
    /// Construct an empty entity. Real entries arrive via [`Self::hydrate`]
    /// once `Shell::start_metadata_load` has the DB open: the constructor
    /// is cheap so it runs on the synchronous `Shell::new` path.
    pub fn new(db: Option<Arc<Mutex<MetadataDb>>>) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            state: HashMap::new(),
            db,
        }
    }

    /// Attach the persistent DB handle after a deferred startup load.
    pub fn attach_db(&mut self, db: Arc<Mutex<MetadataDb>>) {
        self.db = Some(db);
    }

    /// Replace in-memory state from a DB-loaded list. Emits `Reordered`
    /// so observers refresh: hydrate is a bulk update.
    pub fn hydrate(&mut self, mut entries: Vec<Favorite>, cx: &mut Context<Self>) {
        entries.sort_by(|a, b| {
            a.sort_index
                .partial_cmp(&b.sort_index)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.entries = entries;
        self.rebuild_index();
        self.refresh_state(cx);
        cx.emit(FavoritesEvent::Reordered);
        cx.notify();
    }

    /// Read the runtime availability of a favorite. `Available` when
    /// nothing has been computed yet: the watcher extension keeps
    /// this map live in iter 11 polish.
    pub fn state_for(&self, id: FavoriteId) -> FavoriteState {
        self.state
            .get(&id)
            .copied()
            .unwrap_or(FavoriteState::Available)
    }

    /// Process-wide volume watch hook: a disk mounted/unmounted, so
    /// volume favorites may have flipped Available ↔ Unmounted.
    /// Same background probe as the post-hydrate pass.
    pub fn refresh_mount_states(&self, cx: &mut Context<Self>) {
        self.refresh_state(cx);
    }

    /// Filesystem-watcher hook: a directory containing a favorited path
    /// changed, so a favorite may have been deleted or moved (flipping
    /// Available → Missing) or restored. Same background probe as the
    /// mount/hydrate passes: see [`Self::watch_dirs`] for what the
    /// watcher registers.
    pub fn refresh_availability(&self, cx: &mut Context<Self>) {
        self.refresh_state(cx);
    }

    /// Parent directories of every path favorite, deduplicated. The
    /// filesystem watcher registers these (non-recursively) so a delete,
    /// move, or rename of a favorited entry surfaces as an event on its
    /// parent, driving [`Self::refresh_availability`] so the row flips
    /// to Missing live, not only on the next mount/unmount or re-hydrate.
    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for f in &self.entries {
            if let Some(parent) = f.target.as_path().and_then(|p| p.parent()) {
                let parent = parent.to_path_buf();
                if !dirs.contains(&parent) {
                    dirs.push(parent);
                }
            }
        }
        dirs
    }

    /// Recompute state for every favorite off the UI thread. Called
    /// after hydrate, add, repoint, volume mount/unmount (via
    /// [`Self::refresh_mount_states`]), and (eventually) on watcher
    /// events. Touches the filesystem (`.exists()`) so it must not
    /// run synchronously on the render path.
    fn refresh_state(&self, cx: &mut Context<Self>) {
        // A saved search is available while the folder it searches is.
        let probes: Vec<(FavoriteId, PathBuf, FavoriteKind)> = self
            .entries
            .iter()
            .filter_map(|f| {
                let path = match &f.target {
                    FavoriteTarget::Path(p) => p.clone(),
                    FavoriteTarget::SavedSearch(_) => f.target.saved_search()?.root_path(),
                    FavoriteTarget::Tag(_) => return None,
                };
                Some((f.id, path, f.kind))
            })
            .collect();
        if probes.is_empty() {
            return;
        }
        let task = cx.background_spawn(async move {
            let mut out = Vec::with_capacity(probes.len());
            for (id, path, kind) in probes {
                let state = classify_state(&path, kind);
                out.push((id, state));
            }
            out
        });
        cx.spawn(async move |this, cx| {
            let states = task.await;
            let _ = this.update(cx, |this, cx| {
                for (id, state) in states {
                    this.state.insert(id, state);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        for f in &self.entries {
            if let FavoriteTarget::Path(p) = &f.target {
                self.index.insert(p.clone(), f.id);
            }
        }
    }

    pub fn entries(&self) -> &[Favorite] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// O(1) §5 lookup: is the given path currently favorited?
    pub fn contains_path(&self, p: &Path) -> bool {
        self.index.contains_key(p)
    }

    /// Inverse: returns the favorite's id for a path, if any.
    pub fn id_for_path(&self, p: &Path) -> Option<FavoriteId> {
        self.index.get(p).copied()
    }

    pub fn entry_by_id(&self, id: FavoriteId) -> Option<&Favorite> {
        self.entries.iter().find(|f| f.id == id)
    }

    pub fn entry_for_path(&self, p: &Path) -> Option<&Favorite> {
        let id = self.index.get(p)?;
        self.entries.iter().find(|f| f.id == *id)
    }

    // ---- mutations (iter 4+ wires the UI entry points) ----

    /// Append a folder favorite at the end of the list. Dedup-aware:
    /// repeat-adding the same target fires `DedupPulse` and returns
    /// `Existing(id)` instead of creating a duplicate (§2.2).
    pub fn add_path(
        &mut self,
        path: PathBuf,
        kind: FavoriteKind,
        cx: &mut Context<Self>,
    ) -> AddOutcome {
        if let Some(existing) = self.index.get(&path).copied() {
            cx.emit(FavoritesEvent::DedupPulse(existing));
            return AddOutcome::Existing(existing);
        }
        let sort_index = self
            .entries
            .last()
            .map(|f| f.sort_index + 1024.0)
            .unwrap_or(0.0);
        let fav = Favorite {
            id: FavoriteId::new(),
            kind,
            target: FavoriteTarget::Path(path.clone()),
            display_name: None,
            custom_icon: None,
            sort_index,
            date_added: now_unix(),
        };
        let id = fav.id;
        let index = self.entries.len();
        self.index.insert(path, id);
        self.entries.push(fav.clone());
        self.persist_save(fav, cx);
        self.refresh_state(cx);
        cx.emit(FavoritesEvent::Added { id, index });
        cx.notify();
        AddOutcome::Added(id)
    }

    /// Pin a Finder tag as a favorite (§9). Clicking the row runs a
    /// tag search (`Shell::navigate_from_tag_favorite`). Dedup-aware:
    /// re-pinning the same tag fires `DedupPulse` and returns
    /// `Existing(id)` rather than duplicating the row.
    pub fn add_tag(&mut self, name: String, cx: &mut Context<Self>) -> AddOutcome {
        if let Some(existing) = self.tag_id(&name) {
            cx.emit(FavoritesEvent::DedupPulse(existing));
            return AddOutcome::Existing(existing);
        }
        let sort_index = self
            .entries
            .last()
            .map(|f| f.sort_index + 1024.0)
            .unwrap_or(0.0);
        let fav = Favorite {
            id: FavoriteId::new(),
            kind: FavoriteKind::Tag,
            target: FavoriteTarget::Tag(name),
            display_name: None,
            custom_icon: None,
            sort_index,
            date_added: now_unix(),
        };
        let id = fav.id;
        let index = self.entries.len();
        self.entries.push(fav.clone());
        self.persist_save(fav, cx);
        cx.emit(FavoritesEvent::Added { id, index });
        cx.notify();
        AddOutcome::Added(id)
    }

    /// Pin a saved search under `name`. Dedup-aware like
    /// [`Self::add_path`]: the same question below the same folder with
    /// the same options is one favorite, whatever it is called, so saving
    /// it twice pulses the existing row instead of adding a twin.
    pub fn add_saved_search(
        &mut self,
        search: &ferail_core::favorites::SavedSearch,
        name: String,
        cx: &mut Context<Self>,
    ) -> AddOutcome {
        if let Some(existing) = self.saved_search_id(search) {
            cx.emit(FavoritesEvent::DedupPulse(existing));
            return AddOutcome::Existing(existing);
        }
        let sort_index = self
            .entries
            .last()
            .map(|f| f.sort_index + 1024.0)
            .unwrap_or(0.0);
        let name = name.trim().to_string();
        let fav = Favorite {
            id: FavoriteId::new(),
            kind: FavoriteKind::SavedSearch,
            target: FavoriteTarget::SavedSearch(search.to_value()),
            display_name: (!name.is_empty() && name != search.query).then_some(name),
            custom_icon: None,
            sort_index,
            date_added: now_unix(),
        };
        let id = fav.id;
        let index = self.entries.len();
        self.entries.push(fav.clone());
        self.persist_save(fav, cx);
        // Probe the root now, so a search saved below a folder that has
        // since gone dims at once instead of at the next mount event.
        self.refresh_state(cx);
        cx.emit(FavoritesEvent::Added { id, index });
        cx.notify();
        AddOutcome::Added(id)
    }

    /// Id of the favorite holding `search`, if it is already saved.
    pub fn saved_search_id(
        &self,
        search: &ferail_core::favorites::SavedSearch,
    ) -> Option<FavoriteId> {
        self.entries
            .iter()
            .find(|f| {
                f.target
                    .saved_search()
                    .is_some_and(|saved| saved.same_search(search))
            })
            .map(|f| f.id)
    }

    /// Id of the favorite pinning tag `name`, if any. Tag favorites are
    /// not in the path `index`, so this scans the (small) entry list.
    pub fn tag_id(&self, name: &str) -> Option<FavoriteId> {
        self.entries
            .iter()
            .find(|f| matches!(&f.target, FavoriteTarget::Tag(t) if t == name))
            .map(|f| f.id)
    }

    /// Whether tag `name` is already pinned as a favorite.
    pub fn contains_tag(&self, name: &str) -> bool {
        self.tag_id(name).is_some()
    }

    /// Insert a favorite at a specific fractional `sort_index`: used by
    /// drag-to-add (iter 8). Dedup applies as in [`Self::add_path`].
    pub fn add_path_at(
        &mut self,
        path: PathBuf,
        kind: FavoriteKind,
        sort_index: f64,
        cx: &mut Context<Self>,
    ) -> AddOutcome {
        if let Some(existing) = self.index.get(&path).copied() {
            cx.emit(FavoritesEvent::DedupPulse(existing));
            return AddOutcome::Existing(existing);
        }
        let fav = Favorite {
            id: FavoriteId::new(),
            kind,
            target: FavoriteTarget::Path(path.clone()),
            display_name: None,
            custom_icon: None,
            sort_index,
            date_added: now_unix(),
        };
        let id = fav.id;
        self.index.insert(path, id);
        self.entries.push(fav.clone());
        self.sort_entries();
        let index = self.entries.iter().position(|f| f.id == id).unwrap_or(0);
        self.persist_save(fav, cx);
        cx.emit(FavoritesEvent::Added { id, index });
        cx.notify();
        AddOutcome::Added(id)
    }

    pub fn remove(&mut self, id: FavoriteId, cx: &mut Context<Self>) -> Option<Favorite> {
        let pos = self.entries.iter().position(|f| f.id == id)?;
        let removed = self.entries.remove(pos);
        if let FavoriteTarget::Path(p) = &removed.target {
            self.index.remove(p);
        }
        self.persist_delete(id, cx);
        cx.emit(FavoritesEvent::Removed(removed.clone()));
        cx.notify();
        Some(removed)
    }

    /// Re-insert a previously-removed favorite at its prior identity +
    /// sort_index. Used by the undo path (§3.2). Preserves the original
    /// id so toggles elsewhere stay consistent.
    ///
    /// If the same target was re-added by another path between remove
    /// and undo (e.g. drag-to-add re-adds the folder, then Cmd+Z fires
    /// for the older remove), the path is already in the index, restoring
    /// would create a duplicate row. Dedup against the existing entry and
    /// emit a pulse instead.
    pub fn restore(&mut self, fav: Favorite, cx: &mut Context<Self>) {
        if let FavoriteTarget::Path(p) = &fav.target {
            if let Some(existing) = self.index.get(p).copied() {
                cx.emit(FavoritesEvent::DedupPulse(existing));
                cx.notify();
                return;
            }
            self.index.insert(p.clone(), fav.id);
        }
        let id = fav.id;
        self.persist_save(fav.clone(), cx);
        self.entries.push(fav);
        self.sort_entries();
        let index = self.entries.iter().position(|f| f.id == id).unwrap_or(0);
        cx.emit(FavoritesEvent::Added { id, index });
        cx.notify();
    }

    /// Move `id` to land between favorites at sort_indices `before` and
    /// `after`. Either bound can be `f64::NEG_INFINITY` (top) /
    /// `f64::INFINITY` (bottom).
    pub fn reorder_between(
        &mut self,
        id: FavoriteId,
        before: f64,
        after: f64,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self.entries.iter().position(|f| f.id == id) else {
            return;
        };
        self.entries[pos].sort_index = fractional_between(before, after);
        let fav = self.entries[pos].clone();
        self.sort_entries();
        self.persist_save(fav, cx);
        cx.emit(FavoritesEvent::Reordered);
        cx.notify();
    }

    /// Shift `id` one position toward index 0 / end. Used by the
    /// `Cmd+Option+Up/Down` keyboard reorder shortcuts (§4.4).
    pub fn shift(&mut self, id: FavoriteId, by: isize, cx: &mut Context<Self>) {
        let Some(pos) = self.entries.iter().position(|f| f.id == id) else {
            return;
        };
        // Bound math is pure and unit-tested in
        // `ferail_core::favorites::reorder_bounds`.
        let indices: Vec<f64> = self.entries.iter().map(|f| f.sort_index).collect();
        let Some((before, after)) = ferail_core::favorites::reorder_bounds(&indices, pos, by)
        else {
            return;
        };
        self.reorder_between(id, before, after, cx);
    }

    pub fn rename(&mut self, id: FavoriteId, new_name: Option<String>, cx: &mut Context<Self>) {
        let Some(pos) = self.entries.iter().position(|f| f.id == id) else {
            return;
        };
        self.entries[pos].display_name = new_name.filter(|s| !s.is_empty());
        let fav = self.entries[pos].clone();
        self.persist_save(fav, cx);
        cx.emit(FavoritesEvent::Renamed(id));
        cx.notify();
    }

    pub fn set_icon(&mut self, id: FavoriteId, icon: Option<FavoriteIcon>, cx: &mut Context<Self>) {
        let Some(pos) = self.entries.iter().position(|f| f.id == id) else {
            return;
        };
        self.entries[pos].custom_icon = icon;
        let fav = self.entries[pos].clone();
        self.persist_save(fav, cx);
        cx.emit(FavoritesEvent::IconChanged(id));
        cx.notify();
    }

    /// Repoint `id` at a new target while keeping its identity. Used
    /// by the §8 Locate… flow.
    pub fn repoint(&mut self, id: FavoriteId, new_target: FavoriteTarget, cx: &mut Context<Self>) {
        let Some(pos) = self.entries.iter().position(|f| f.id == id) else {
            return;
        };
        if let FavoriteTarget::Path(p) = &self.entries[pos].target {
            self.index.remove(p);
        }
        if let FavoriteTarget::Path(p) = &new_target {
            self.index.insert(p.clone(), id);
        }
        self.entries[pos].target = new_target;
        let fav = self.entries[pos].clone();
        self.persist_save(fav, cx);
        self.refresh_state(cx);
        cx.emit(FavoritesEvent::Repointed(id));
        cx.notify();
    }

    /// One-shot sort that rewrites every `sort_index`. The manual
    /// order isn't "locked": subsequent drags continue to work
    /// (§4.5). Persists atomically through `replace_favorites`.
    pub fn one_shot_sort(&mut self, by: FavoriteSort, cx: &mut Context<Self>) {
        match by {
            FavoriteSort::NameAsc => {
                self.entries.sort_by_key(|a| a.effective_label());
            }
            FavoriteSort::DateAddedNewest => {
                self.entries
                    .sort_by_key(|f| std::cmp::Reverse(f.date_added));
            }
            FavoriteSort::DateAddedOldest => {
                self.entries.sort_by_key(|a| a.date_added);
            }
            FavoriteSort::Kind => {
                self.entries.sort_by(|a, b| {
                    a.kind
                        .as_db_code()
                        .cmp(&b.kind.as_db_code())
                        .then_with(|| a.effective_label().cmp(&b.effective_label()))
                });
            }
        }
        // Assign indices directly over the freshly-sorted entries,
        // routing through `renormalize_sort_indices` (which sorts by
        // existing sort_index) would undo the new order.
        for (i, f) in self.entries.iter_mut().enumerate() {
            f.sort_index = (i as f64) * 1024.0;
        }
        self.persist_replace_all(cx);
        cx.emit(FavoritesEvent::Reordered);
        cx.notify();
    }

    fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| {
            a.sort_index
                .partial_cmp(&b.sort_index)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    // ---- persistence helpers ----

    fn persist_save(&self, fav: Favorite, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        cx.background_spawn(async move {
            if let Ok(g) = db.lock() {
                if let Err(e) = g.save_favorite(&fav) {
                    eprintln!("favorites: persist save failed: {e}");
                }
            }
        })
        .detach();
    }

    fn persist_delete(&self, id: FavoriteId, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        cx.background_spawn(async move {
            if let Ok(g) = db.lock() {
                if let Err(e) = g.delete_favorite(id) {
                    eprintln!("favorites: persist delete failed: {e}");
                }
            }
        })
        .detach();
    }

    fn persist_replace_all(&self, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone() else { return };
        let snapshot: Vec<Favorite> = self.entries.clone();
        cx.background_spawn(async move {
            if let Ok(g) = db.lock() {
                if let Err(e) = g.replace_favorites(&snapshot) {
                    eprintln!("favorites: persist replace_all failed: {e}");
                }
            }
        })
        .detach();
    }
}

impl EventEmitter<FavoritesEvent> for Favorites {}

/// Classify the runtime state of a favorite target. Volume kind
/// distinguishes Unmounted (not in `/Volumes`) from Missing (path
/// gone for a non-volume location).
fn classify_state(path: &std::path::Path, kind: FavoriteKind) -> FavoriteState {
    if path.exists() {
        return FavoriteState::Available;
    }
    if matches!(kind, FavoriteKind::Volume) {
        FavoriteState::Unmounted
    } else {
        FavoriteState::Missing
    }
}

fn now_unix() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Dev-only seed: insert favorites pointing at Home + Documents + Source
/// so iter-3 screenshots have something to render before iter 4 lands
/// the real add UI. Active only when `FERAIL_DEV_SEED_FAVORITES=1`
/// and the list is currently empty.
pub fn maybe_seed_dev_favorites(favorites: &mut Favorites, cx: &mut Context<Favorites>) {
    if std::env::var("FERAIL_DEV_SEED_FAVORITES").as_deref() != Ok("1") {
        return;
    }
    if !favorites.is_empty() {
        return;
    }
    let home = ferail_fs_native::home_dir();
    let candidates = [home.clone(), home.join("Documents"), home.join("Source")];
    for p in candidates.into_iter() {
        if !p.exists() {
            continue;
        }
        let _ = favorites.add_path(p, FavoriteKind::Folder, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferail_core::favorites::SavedSearch;
    use gpui::TestAppContext;

    #[gpui::test]
    fn a_search_saved_twice_is_one_favorite(cx: &mut TestAppContext) {
        let favorites = cx.new(|_| Favorites::new(None));
        let search = SavedSearch::new(Path::new("/tmp"), "invoice", false, false, "auto");
        let first = favorites.update(cx, |f, cx| {
            f.add_saved_search(&search, "Invoices".into(), cx)
        });
        let AddOutcome::Added(id) = first else {
            panic!("the first save adds a favorite");
        };
        // The same question under another name, fetched by another engine.
        let again = SavedSearch::new(Path::new("/tmp"), "invoice", false, false, "walker");
        let second = favorites.update(cx, |f, cx| f.add_saved_search(&again, "Bills".into(), cx));
        assert!(matches!(second, AddOutcome::Existing(existing) if existing == id));
        // Another folder is another search.
        let elsewhere = search.with_root(Path::new("/var"));
        let third = favorites.update(cx, |f, cx| {
            f.add_saved_search(&elsewhere, "Invoices".into(), cx)
        });
        assert!(matches!(third, AddOutcome::Added(other) if other != id));

        favorites.read_with(cx, |f, _| {
            assert_eq!(f.entries().len(), 2);
            let saved = f.entry_by_id(id).unwrap();
            assert_eq!(saved.kind, FavoriteKind::SavedSearch);
            assert_eq!(saved.effective_label(), "Invoices");
            assert_eq!(saved.target.saved_search(), Some(search.clone()));
            assert_eq!(f.saved_search_id(&again), Some(id));
            // A saved search is found by id, never through the path index.
            assert!(!f.contains_path(Path::new("/tmp")));
        });
    }

    #[gpui::test]
    fn a_search_saved_under_its_own_query_keeps_no_separate_name(cx: &mut TestAppContext) {
        let favorites = cx.new(|_| Favorites::new(None));
        let search = SavedSearch::new(Path::new("/tmp"), "size:>1gb", false, false, "auto");
        favorites.update(cx, |f, cx| {
            f.add_saved_search(&search, "size:>1gb".into(), cx)
        });
        favorites.read_with(cx, |f, _| {
            let saved = &f.entries()[0];
            assert_eq!(saved.display_name, None);
            assert_eq!(saved.effective_label(), "size:>1gb");
        });
    }
}
