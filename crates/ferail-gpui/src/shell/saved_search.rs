//! Saved searches (docs/features/SEARCH.md, "Saved searches").
//!
//! A saved search is a favorite that stores a question: a query, the
//! folder it runs below and the options it ran with. It stores nothing of
//! the answer. Opening it runs the search in the tab like any other, and
//! while it stays in front it checks for changes by itself.
//!
//! The check is a whole second pass of the same search, staged off the
//! UI thread on its own low-priority thread and compared with the listing
//! by [`ResultFingerprint`]. A pass that finds the same thing only resets
//! the age shown in the header; one that finds something new swaps the
//! listing in whole, the way an in-place directory reload does.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ferail_core::EnumerationError;
use ferail_core::favorites::{FavoriteId, FavoriteState, SavedSearch};
use gpui::{Context, Window};

use super::Shell;
use super::actions::SaveSearch;
use super::search::{SearchLaunch, SearchSink, StagedSearch, run_search_load};
use super::tab::{SavedSearchLink, TabId};
use crate::favorites::AddOutcome;
use crate::feature_settings::{SearchConfig, SearchEnginePref};
use crate::overlay::{Notification, OverlayWindowExt as _};

/// How long the user must have left the window alone before a refresh
/// pass may start, or its result may replace the listing.
pub(super) const REFRESH_QUIET: Duration = Duration::from_millis(1500);
/// The shortest gap between two refresh passes of one saved search.
pub(super) const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// `FERAIL_SEARCH_REFRESH_MS` shortens the refresh floor, the watcher's
/// poll and the quiet time, so a capture run can watch a refresh happen
/// without waiting half a minute. Read once; unset in normal use.
fn refresh_override() -> Option<Duration> {
    static OVERRIDE: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("FERAIL_SEARCH_REFRESH_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_millis)
    })
}

fn refresh_floor() -> Duration {
    refresh_override().unwrap_or(REFRESH_MIN_INTERVAL)
}

fn refresh_poll() -> Duration {
    refresh_override().map_or(REFRESH_POLL, |floor| floor.min(REFRESH_POLL))
}

fn refresh_quiet() -> Duration {
    refresh_override().map_or(REFRESH_QUIET, |floor| floor.min(REFRESH_QUIET))
}
/// A pass is followed by this many times its own duration of rest, so
/// refreshing costs at most about one part in twenty of the time,
/// whatever the size of the tree: a search that takes a minute to run
/// refreshes every twenty.
pub(super) const REFRESH_REST_FACTOR: u32 = 20;
/// Each refresh pass that finds nothing new doubles the rest before the
/// next, this many times at most: a window left open on a tree where
/// nothing moves ends up checked sixteen times less often. A pass that
/// finds a change, or any gesture in the window, brings the rest back.
pub(super) const REFRESH_MAX_DOUBLINGS: u32 = 4;
/// How often the watcher looks at whether a pass is due. In-memory only.
const REFRESH_POLL: Duration = Duration::from_secs(5);
/// How often a running pass is checked for completion or for the tab
/// having moved on.
const REFRESH_WATCH: Duration = Duration::from_millis(500);
/// Listings past this many rows do not refresh by themselves: a pass has
/// to hold a second copy of the rows to compare, and nobody watches a
/// list that long row by row. Refresh runs it again on demand.
pub(super) const REFRESH_MAX_ROWS: usize = 200_000;

/// What a search listing holds, reduced to a count and an
/// order-independent sum over every row's path, size and modification
/// time. Two passes that found the same files in the same state have the
/// same fingerprint whatever order the engine delivered them in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResultFingerprint {
    rows: u64,
    sum: u64,
}

impl ResultFingerprint {
    pub fn add(&mut self, path: &Path, size: u64, mtime_unix: i64) {
        // `DefaultHasher::new` is keyed with constants, so two passes in
        // one process hash a row identically.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        size.hash(&mut hasher);
        mtime_unix.hash(&mut hasher);
        self.rows += 1;
        self.sum = self.sum.wrapping_add(hasher.finish());
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }
}

/// Sets its flag when the last holder lets go. A result surface holds
/// one for the refresh pass it has in flight, so replacing or closing the
/// surface cancels the pass without anyone having to remember to.
#[derive(Debug)]
pub struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// How long to rest after a pass that took `last_cost`, the
/// `quiet_passes`-th in a row to find nothing new.
pub(super) fn refresh_interval(last_cost: Option<Duration>, quiet_passes: u32) -> Duration {
    rest_after(last_cost, refresh_floor(), quiet_passes)
}

fn rest_after(last_cost: Option<Duration>, floor: Duration, quiet_passes: u32) -> Duration {
    last_cost
        .map(|cost| cost.saturating_mul(REFRESH_REST_FACTOR))
        .unwrap_or(floor)
        .max(floor)
        .saturating_mul(1 << quiet_passes.min(REFRESH_MAX_DOUBLINGS))
}

/// The age shown in a saved search's header, in whole minutes below an
/// hour and whole hours above. Coarse on purpose: the label changes once
/// a minute at most, so keeping it current costs one repaint a minute.
pub(super) fn freshness_label(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    if minutes == 0 {
        tr!("Updated just now").to_string()
    } else if minutes < 60 {
        tr!("Updated {m} min ago", m = minutes).to_string()
    } else {
        tr!("Updated {h} hr ago", h = minutes / 60).to_string()
    }
}

/// What changes [`freshness_label`]'s text: repaint when this does.
fn freshness_step(age: Duration) -> u64 {
    let minutes = age.as_secs() / 60;
    if minutes < 60 { minutes } else { 60 + minutes / 60 }
}

/// One refresh pass to run.
struct RefreshJob {
    root: PathBuf,
    needle: String,
    config: SearchConfig,
    cancel: Arc<AtomicBool>,
}

enum RefreshDue {
    /// The surface is gone, replaced, or no longer a saved search.
    Stale,
    /// Not now: the tab is in the back, the user is busy, or the last
    /// pass is too recent.
    Wait,
    Go(RefreshJob),
}

/// What a refresh pass brought back.
struct RefreshOutcome {
    staged: StagedSearch,
    error: Option<EnumerationError>,
    cost: Duration,
    /// The pass was told to stop: what it staged is not the whole answer.
    cancelled: bool,
}

impl Shell {
    /// The options a stored search runs with.
    fn saved_search_config(search: &SavedSearch) -> SearchConfig {
        SearchConfig {
            engine: SearchEnginePref::from_str(&search.engine),
            match_path: search.match_path,
            include_hidden: search.include_hidden,
        }
    }

    /// Whether the active tab shows a search that could be saved: a text
    /// search that is not one already. Drives the header's Save button.
    pub(super) fn active_search_can_be_saved(&self, cx: &gpui::App) -> bool {
        self.active_tab()
            .tool_result
            .as_ref()
            .and_then(|surface| surface.search_mode())
            .is_some_and(|mode| {
                mode.tag.is_none() && !mode.stash && self.live_saved_link(mode, cx).is_none()
            })
    }

    /// The saved search a surface shows, with its name as it is now. A
    /// favorite removed since the surface opened is no link at all: the
    /// listing is then an ordinary search again.
    pub(super) fn live_saved_link(
        &self,
        mode: &super::tab::SearchMode,
        cx: &gpui::App,
    ) -> Option<SavedSearchLink> {
        let link = mode.saved.as_ref()?;
        let favorites = self.process.favorites();
        let favorite = favorites.read(cx).entry_by_id(link.id)?;
        Some(SavedSearchLink {
            id: link.id,
            name: favorite.effective_label(),
        })
    }

    /// Save Search: ask for a name, then pin the active tab's search.
    pub(super) fn on_save_search(
        &mut self,
        _: &SaveSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Save Search");
        let tab_id = self.active_tab().id;
        let Some(mode) = self
            .active_tab()
            .tool_result
            .as_ref()
            .and_then(|surface| surface.search_mode())
        else {
            window.push_notice(
                Notification::info(tr!(
                    "Nothing to save yet. Type in the filter field and press Enter to search, then save the results."
                )),
                cx,
            );
            return;
        };
        if mode.tag.is_some() {
            window.push_notice(
                Notification::info(tr!("Only a text search can be saved.")),
                cx,
            );
            return;
        }
        if let Some(link) = self.live_saved_link(mode, cx) {
            window.push_notice(
                Notification::info(tr!(
                    "This search is already saved as \u{201C}{name}\u{201D}.",
                    name = link.name
                )),
                cx,
            );
            return;
        }
        let proposal = mode.needle.clone();
        self.open_named_prompt_with(
            tr!("Save Search"),
            tr!("Name"),
            proposal,
            false,
            true,
            move |this, name, window, cx| {
                this.save_search_in_tab(tab_id, name, Some(window), cx);
            },
            window,
            cx,
        );
    }

    /// Pin the search `tab_id` shows as a favorite called `name`, and tie
    /// the listing to it so it starts refreshing. Saving a search that is
    /// already a favorite ties the listing to the existing one.
    pub(crate) fn save_search_in_tab(
        &mut self,
        tab_id: TabId,
        name: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Option<FavoriteId> {
        let idx = self.tabs.iter().position(|tab| tab.id == tab_id)?;
        let generation = self.tabs[idx].load_generation;
        let mode = self.tabs[idx]
            .tool_result
            .as_ref()
            .and_then(|surface| surface.search_mode())
            .filter(|mode| mode.tag.is_none())?;
        let search = SavedSearch::new(
            &mode.root,
            &mode.needle,
            mode.config.match_path,
            mode.config.include_hidden,
            mode.config.engine.as_str(),
        );
        let pass_finished = mode.freshness.confirmed.is_some();
        let favorites = self.process.favorites();
        let outcome = favorites.update(cx, |favorites, cx| {
            favorites.add_saved_search(&search, name, cx)
        });
        let (id, added) = match outcome {
            AddOutcome::Added(id) => (id, true),
            AddOutcome::Existing(id) => (id, false),
        };
        let name = favorites
            .read(cx)
            .entry_by_id(id)
            .map(|favorite| favorite.effective_label())
            .unwrap_or_default();
        if let Some(mode) = self.tabs[idx]
            .tool_result
            .as_mut()
            .and_then(|surface| surface.search_mode_mut())
        {
            mode.saved = Some(SavedSearchLink {
                id,
                name: name.clone(),
            });
        }
        // A pass still streaming starts the watcher itself when it ends.
        if pass_finished {
            self.start_saved_search_refresh(tab_id, generation, cx);
        }
        if let Some(window) = window {
            let message = if added {
                tr!("Saved \u{201C}{name}\u{201D} to Favorites", name = name)
            } else {
                tr!(
                    "This search is already saved as \u{201C}{name}\u{201D}.",
                    name = name
                )
            };
            window.push_notice(Notification::success(message), cx);
        }
        cx.notify();
        Some(id)
    }

    /// Open a saved search: go to the folder it searches, then run it
    /// there with the options it was saved with. `new_tab` runs it beside
    /// the current tab instead of in it.
    pub(crate) fn open_saved_search(
        &mut self,
        id: FavoriteId,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let favorites = self.process.favorites();
        let (favorite, state) = {
            let favorites = favorites.read(cx);
            let Some(favorite) = favorites.entry_by_id(id).cloned() else {
                return;
            };
            (favorite, favorites.state_for(id))
        };
        let Some(search) = favorite.target.saved_search() else {
            window.push_notice(
                Notification::error(tr!(
                    "This saved search cannot run in this version of Ferail."
                )),
                cx,
            );
            return;
        };
        let root = search.root_path();
        if state != FavoriteState::Available {
            self.show_missing_favorite_dialog(id, root, state, window, cx);
            return;
        }
        // The root becomes the tab's folder first: Back, the breadcrumb,
        // closing the results and every row's path all read it.
        if new_tab {
            self.open_path_in_new_tab(root.clone(), window, cx);
        } else {
            self.navigate_from_favorite(root.clone(), cx);
        }
        let tab_id = self.active_tab().id;
        // The filter field shows the question being answered, as it does
        // after typing it: editing it there starts an ordinary search.
        // `set_value` emits no change event, so this launches nothing.
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            tab.filter_text = search.query.clone();
            tab.filter_edit_epoch = tab.filter_edit_epoch.wrapping_add(1);
            tab.filter_suggestions.clear();
            let input = tab.filter_input.clone();
            let query = search.query.clone();
            input.update(cx, |state, cx| state.set_value(query, window, cx));
        }
        let launch = SearchLaunch {
            stash: false,
            root,
            needle: search.query.clone(),
            tag: None,
            config: Self::saved_search_config(&search),
            saved: Some(SavedSearchLink {
                id,
                name: favorite.effective_label(),
            }),
        };
        self.start_search_inner(tab_id, launch, Some(window.window_handle()), cx);
    }

    /// What the pass filling the listing delivered, from its worker.
    pub(super) fn note_search_fingerprint(&mut self, idx: usize, fingerprint: ResultFingerprint) {
        if let Some(mode) = self
            .tabs
            .get_mut(idx)
            .and_then(|tab| tab.tool_result.as_mut())
            .and_then(|surface| surface.search_mode_mut())
        {
            mode.freshness.fingerprint = Some(fingerprint);
        }
    }

    /// A search pass that fills the listing has ended: note when and how
    /// long it took. With its fingerprint, everything a later refresh
    /// pass is measured against.
    pub(super) fn search_pass_finished(&mut self, idx: usize) {
        let Some(mode) = self
            .tabs
            .get_mut(idx)
            .and_then(|tab| tab.tool_result.as_mut())
            .and_then(|surface| surface.search_mode_mut())
        else {
            return;
        };
        let now = Instant::now();
        mode.freshness.confirmed = Some(now);
        mode.freshness.last_pass = Some(now);
        mode.freshness.last_cost = Some(mode.started.elapsed());
        mode.freshness.too_large = mode
            .freshness
            .fingerprint
            .is_some_and(|fingerprint| fingerprint.rows() > REFRESH_MAX_ROWS as u64);
    }

    /// Watch a saved search's listing for as long as it stays on screen,
    /// and run a refresh pass whenever one is due. A no-op for any other
    /// surface. One watcher per pass that filled the listing: it ends
    /// when the tab's generation moves on.
    pub(super) fn start_saved_search_refresh(
        &mut self,
        tab_id: TabId,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let watched = self
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id && tab.load_generation == generation)
            .and_then(|tab| tab.tool_result.as_ref())
            .and_then(|surface| surface.search_mode())
            .is_some_and(|mode| mode.saved.is_some() && mode.tag.is_none());
        // Safe mode keeps every unrequested disk access off.
        if !watched || crate::safe_mode::enabled() {
            return;
        }
        let fs = self.process.fs.clone();
        cx.spawn(async move |this, cx| {
            let mut shown_step = 0;
            loop {
                cx.background_executor().timer(refresh_poll()).await;
                let due = this.update(cx, |shell, cx| {
                    shell.repaint_freshness_if_stepped(tab_id, generation, &mut shown_step, cx);
                    shell.saved_search_refresh_due(tab_id, generation, cx)
                });
                let job = match due {
                    Ok(RefreshDue::Go(job)) => job,
                    Ok(RefreshDue::Wait) => continue,
                    Ok(RefreshDue::Stale) | Err(_) => return,
                };
                let cancel = job.cancel.clone();
                let (tx, rx) = async_channel::bounded::<RefreshOutcome>(1);
                let worker_fs = fs.clone();
                // Its own thread, not the pool: the lowered priority
                // lasts as long as the thread, and a pooled thread would
                // carry it into whatever runs there next.
                let spawned = std::thread::Builder::new()
                    .name("ferail-search-refresh".into())
                    .spawn(move || {
                        ferail_fs_native::lower_current_thread_priority();
                        let started = Instant::now();
                        let sink = SearchSink::stage(REFRESH_MAX_ROWS);
                        let error = run_search_load(
                            &worker_fs,
                            &job.config,
                            &job.root,
                            &job.needle,
                            None,
                            &job.cancel,
                            &sink,
                        );
                        let staged = sink.into_staged();
                        let cancelled = job.cancel.load(Ordering::Relaxed) && !staged.overflowed;
                        let _ = tx.send_blocking(RefreshOutcome {
                            staged,
                            error,
                            cost: started.elapsed(),
                            cancelled,
                        });
                    });
                if spawned.is_err() {
                    let _ = this.update(cx, |shell, _| {
                        shell.search_refresh_released(tab_id, generation);
                    });
                    continue;
                }
                // Wait for the pass, and let go of it the moment the tab
                // stops being the one in front.
                let outcome = loop {
                    match rx.try_recv() {
                        Ok(outcome) => break Some(outcome),
                        Err(async_channel::TryRecvError::Closed) => break None,
                        Err(async_channel::TryRecvError::Empty) => {}
                    }
                    cx.background_executor().timer(REFRESH_WATCH).await;
                    let wanted = this
                        .update(cx, |shell, _| shell.search_refresh_wanted(tab_id, generation))
                        .unwrap_or(false);
                    if !wanted {
                        cancel.store(true, Ordering::Relaxed);
                        break None;
                    }
                };
                let Some(outcome) = outcome.filter(|outcome| !outcome.cancelled) else {
                    let _ = this.update(cx, |shell, _| {
                        shell.search_refresh_released(tab_id, generation);
                    });
                    continue;
                };
                // The result waits for a quiet moment: a listing must not
                // change under a hand that is on it.
                let mut outcome = Some(outcome);
                loop {
                    let applied = this.update(cx, |shell, cx| {
                        if !shell.search_refresh_wanted(tab_id, generation) {
                            shell.search_refresh_released(tab_id, generation);
                            outcome = None;
                            return true;
                        }
                        if !shell.listing_may_change_now(cx) {
                            return false;
                        }
                        if let Some(outcome) = outcome.take() {
                            shell.apply_search_refresh(tab_id, generation, outcome, cx);
                        }
                        true
                    });
                    match applied {
                        Ok(true) => break,
                        Ok(false) => cx.background_executor().timer(REFRESH_WATCH).await,
                        Err(_) => return,
                    }
                }
            }
        })
        .detach();
    }

    /// The header's age label reads the clock at paint time. Nothing
    /// repaints an idle window, so the watcher asks for one frame each
    /// time the label's text would change.
    fn repaint_freshness_if_stepped(
        &mut self,
        tab_id: TabId,
        generation: u64,
        shown_step: &mut u64,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if idx != self.active || self.tabs[idx].load_generation != generation {
            return;
        }
        let step = self.tabs[idx]
            .tool_result
            .as_ref()
            .and_then(|surface| surface.search_mode())
            .and_then(|mode| mode.freshness.confirmed)
            .map(|at| freshness_step(at.elapsed()));
        if let Some(step) = step
            && step != *shown_step
        {
            *shown_step = step;
            cx.notify();
        }
    }

    /// Whether a refresh pass should start now. Reads memory only. A
    /// pass runs for the active tab of the active window, once the user
    /// has left the window alone for [`REFRESH_QUIET`] and nothing is
    /// loading, and no sooner than [`refresh_interval`] after the last.
    /// The stretch earned by passes that found nothing is forgotten the
    /// moment the user touches the window: someone is looking again.
    fn saved_search_refresh_due(
        &mut self,
        tab_id: TabId,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> RefreshDue {
        let Some(idx) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return RefreshDue::Stale;
        };
        if self.tabs[idx].load_generation != generation {
            return RefreshDue::Stale;
        }
        let in_front = idx == self.active && self.was_window_active;
        let quiet = self.is_idle(refresh_quiet());
        let last_input = self.last_user_input;
        let favorites = self.process.favorites();
        let Some(mode) = self.tabs[idx]
            .tool_result
            .as_mut()
            .and_then(|surface| surface.search_mode_mut())
        else {
            return RefreshDue::Stale;
        };
        let Some(link) = mode.saved.as_ref() else {
            return RefreshDue::Stale;
        };
        if favorites.read(cx).entry_by_id(link.id).is_none() {
            // The favorite was removed: the listing is an ordinary search
            // from here on, and nothing refreshes it.
            mode.saved = None;
            cx.notify();
            return RefreshDue::Stale;
        }
        if mode.freshness.too_large {
            return RefreshDue::Stale;
        }
        if !in_front || !quiet || mode.freshness.refreshing.is_some() {
            return RefreshDue::Wait;
        }
        let rested = mode.freshness.last_pass.is_some_and(|at| {
            let quiet_passes = if last_input > at {
                0
            } else {
                mode.freshness.quiet_passes
            };
            at.elapsed() >= refresh_interval(mode.freshness.last_cost, quiet_passes)
        });
        if !rested {
            return RefreshDue::Wait;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        mode.freshness.refreshing = Some(Arc::new(CancelOnDrop(cancel.clone())));
        RefreshDue::Go(RefreshJob {
            root: mode.root.clone(),
            needle: mode.needle.clone(),
            config: mode.config.clone(),
            cancel,
        })
    }

    /// Whether the pass in flight is still worth finishing: its surface
    /// is the one it started for, and its tab is still the active one.
    fn search_refresh_wanted(&self, tab_id: TabId, generation: u64) -> bool {
        self.tabs
            .iter()
            .position(|tab| tab.id == tab_id)
            .filter(|idx| *idx == self.active)
            .map(|idx| &self.tabs[idx])
            .filter(|tab| tab.load_generation == generation)
            .and_then(|tab| tab.tool_result.as_ref())
            .and_then(|surface| surface.search_mode())
            .is_some_and(|mode| mode.saved.is_some() && mode.freshness.refreshing.is_some())
    }

    /// Let go of a pass that will not be applied. Dropping the handle
    /// tells its worker to stop.
    fn search_refresh_released(&mut self, tab_id: TabId, generation: u64) {
        if let Some(mode) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id && tab.load_generation == generation)
            .and_then(|tab| tab.tool_result.as_mut())
            .and_then(|surface| surface.search_mode_mut())
        {
            mode.freshness.refreshing = None;
        }
    }

    /// Whether the rows may be replaced this instant without pulling
    /// anything out from under the user: no gesture for [`REFRESH_QUIET`],
    /// no name being edited, nothing being dragged.
    fn listing_may_change_now(&self, cx: &gpui::App) -> bool {
        self.is_idle(refresh_quiet())
            && self.inline_name_edit.snapshot().is_none()
            && !cx.has_active_drag()
    }

    /// Take a finished refresh pass. One that agrees with the listing
    /// only confirms it; one that differs replaces the rows in one step,
    /// keeping sort, scroll and the selection of everything still there.
    fn apply_search_refresh(
        &mut self,
        tab_id: TabId,
        generation: u64,
        outcome: RefreshOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        if self.tabs[idx].load_generation != generation {
            return;
        }
        let visible = idx == self.active;
        let rows_shown = self.tabs[idx].table.read(cx).delegate().entries.len() as u64;
        let Some(mode) = self.tabs[idx]
            .tool_result
            .as_mut()
            .and_then(|surface| surface.search_mode_mut())
        else {
            return;
        };
        let now = Instant::now();
        mode.freshness.refreshing = None;
        mode.freshness.last_pass = Some(now);
        mode.freshness.last_cost = Some(outcome.cost);
        if outcome.staged.overflowed {
            mode.freshness.too_large = true;
            cx.notify();
            return;
        }
        if outcome.error.is_some() {
            // The root could not be read: it has probably gone. Keep
            // what is on screen, and let the favorite's own probe dim
            // its row. The age keeps growing, which is the truth.
            self.process
                .favorites()
                .update(cx, |favorites, cx| favorites.refresh_availability(cx));
            return;
        }
        let fingerprint = outcome.staged.fingerprint;
        // The row count guards the one case the fingerprint cannot see:
        // a row the app itself took out of the listing while the file
        // came back on disk (a delete, then its undo).
        let unchanged =
            mode.freshness.fingerprint == Some(fingerprint) && rows_shown == fingerprint.rows();
        mode.freshness.confirmed = Some(now);
        mode.freshness.fingerprint = Some(fingerprint);
        if let Some(engine) = outcome.staged.engine {
            mode.engine_label = engine;
        }
        if unchanged {
            mode.freshness.quiet_passes = mode.freshness.quiet_passes.saturating_add(1);
            return;
        }
        mode.freshness.quiet_passes = 0;

        let staged = outcome.staged.rows;
        for (id, path) in &staged.paths {
            self.process
                .node_store
                .borrow_mut()
                .get_or_create_path_with_id(path.clone(), *id);
        }
        let heats: Vec<f32> = staged
            .entries
            .iter()
            .map(|entry| self.ant_heat(entry.id))
            .collect();
        // Row indices are about to mean other rows. A pending
        // click-rename and a right-click's row target are both indices;
        // a right-click on an unselected row also selected it, so
        // dropping the index leaves the command on the same file.
        self.cancel_click_rename();
        if visible {
            self.context_row = None;
        }
        let table = self.tabs[idx].table.clone();
        table.update(cx, |state, cx| {
            state
                .delegate_mut()
                .replace_entries(staged.entries, staged.paths, heats);
            if visible {
                state.refresh(cx);
            }
        });
        self.refresh_file_list_favorited_in_tab(idx, cx);
        self.refresh_file_list_selection_in_tab(idx, cx);
        self.restore_filtered_out_against_model_in_tab(idx, cx);
        self.recompute_live_range_in_tab(idx, cx);
        if visible {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::search::SearchMsg;
    use ferail_fs_native::NativeFs;

    /// A temp tree with three files whose names hold "invoice" and two
    /// that do not. Removed on drop.
    struct Tree(PathBuf);

    impl Tree {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "ferail-saved-search-{tag}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("2026/q1")).unwrap();
            for name in [
                "invoice-a.pdf",
                "2026/invoice-b.pdf",
                "2026/q1/invoice-c.pdf",
                "notes.txt",
                "2026/plan.md",
            ] {
                std::fs::write(root.join(name), name).unwrap();
            }
            // The walker canonicalizes its root: compare like with like.
            Self(crate::shell::canonicalize_for_identity(root))
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn walker() -> SearchConfig {
        SearchConfig {
            engine: SearchEnginePref::Walker,
            match_path: false,
            include_hidden: false,
        }
    }

    fn staged(root: &Path, needle: &str, limit: usize) -> StagedSearch {
        let fs = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let sink = SearchSink::stage(limit);
        let error = run_search_load(&fs, &walker(), root, needle, None, &cancel, &sink);
        assert!(error.is_none());
        sink.into_staged()
    }

    fn names(staged: &StagedSearch) -> Vec<String> {
        let mut names: Vec<String> = staged
            .rows
            .entries
            .iter()
            .map(|entry| entry.name.to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_staged_pass_collects_what_a_streamed_one_sends() {
        let tree = Tree::new("stream");
        let fs = NativeFs::new();
        let cancel = AtomicBool::new(false);
        let (tx, rx) = async_channel::unbounded();
        let sink = SearchSink::stream(tx);
        let error = run_search_load(&fs, &walker(), &tree.0, "invoice", None, &cancel, &sink);
        sink.finish_stream(error);
        let mut streamed_rows = 0;
        let mut streamed_fingerprint = None;
        let mut finished = false;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                SearchMsg::Batch(batch) => streamed_rows += batch.entries.len(),
                SearchMsg::Fingerprint(fingerprint) => streamed_fingerprint = Some(fingerprint),
                SearchMsg::Done(error) => finished = error.is_none(),
                SearchMsg::Engine(_) | SearchMsg::Reset => {}
            }
        }
        assert!(finished);
        assert_eq!(streamed_rows, 3);

        let staged = staged(&tree.0, "invoice", REFRESH_MAX_ROWS);
        assert_eq!(
            names(&staged),
            vec!["invoice-a.pdf", "invoice-b.pdf", "invoice-c.pdf"]
        );
        assert!(!staged.overflowed);
        assert_eq!(staged.rows.paths.len(), 3);
        assert_eq!(Some(staged.fingerprint), streamed_fingerprint);
        assert_eq!(staged.fingerprint.rows(), 3);
    }

    #[test]
    fn a_pass_over_an_untouched_tree_agrees_and_a_touched_one_does_not() {
        let tree = Tree::new("touch");
        let first = staged(&tree.0, "invoice", REFRESH_MAX_ROWS);
        let again = staged(&tree.0, "invoice", REFRESH_MAX_ROWS);
        assert_eq!(first.fingerprint, again.fingerprint);

        // A file that does not match changes nothing the search can see.
        std::fs::write(tree.0.join("notes.txt"), "longer than before").unwrap();
        assert_eq!(
            staged(&tree.0, "invoice", REFRESH_MAX_ROWS).fingerprint,
            first.fingerprint
        );

        // A match that grew, one that appeared and one that left all do.
        std::fs::write(tree.0.join("invoice-a.pdf"), "a longer invoice").unwrap();
        let grown = staged(&tree.0, "invoice", REFRESH_MAX_ROWS);
        assert_ne!(grown.fingerprint, first.fingerprint);
        std::fs::write(tree.0.join("2026/invoice-d.pdf"), "new").unwrap();
        let added = staged(&tree.0, "invoice", REFRESH_MAX_ROWS);
        assert_ne!(added.fingerprint, grown.fingerprint);
        assert_eq!(added.fingerprint.rows(), 4);
        std::fs::remove_file(tree.0.join("2026/q1/invoice-c.pdf")).unwrap();
        let removed = staged(&tree.0, "invoice", REFRESH_MAX_ROWS);
        assert_ne!(removed.fingerprint, added.fingerprint);
        assert_eq!(
            names(&removed),
            vec!["invoice-a.pdf", "invoice-b.pdf", "invoice-d.pdf"]
        );
    }

    #[test]
    fn a_staged_pass_gives_up_past_its_row_limit() {
        let tree = Tree::new("limit");
        let staged = staged(&tree.0, "invoice", 2);
        assert!(staged.overflowed);
    }

    #[test]
    fn the_same_rows_in_another_order_have_the_same_fingerprint() {
        let rows = [
            (Path::new("/a/one.txt"), 10_u64, 100_i64),
            (Path::new("/a/two.txt"), 20, 200),
            (Path::new("/b/three.txt"), 30, 300),
        ];
        let mut forward = ResultFingerprint::default();
        for (path, size, mtime) in rows {
            forward.add(path, size, mtime);
        }
        let mut backward = ResultFingerprint::default();
        for (path, size, mtime) in rows.iter().rev() {
            backward.add(path, *size, *mtime);
        }
        assert_eq!(forward, backward);
        assert_eq!(forward.rows(), 3);
    }

    #[test]
    fn a_row_that_changed_appeared_or_left_changes_the_fingerprint() {
        let base = |extra: Option<(&str, u64, i64)>, size: u64, mtime: i64| {
            let mut fingerprint = ResultFingerprint::default();
            fingerprint.add(Path::new("/a/one.txt"), size, mtime);
            fingerprint.add(Path::new("/a/two.txt"), 20, 200);
            if let Some((path, size, mtime)) = extra {
                fingerprint.add(Path::new(path), size, mtime);
            }
            fingerprint
        };
        let original = base(None, 10, 100);
        assert_eq!(original, base(None, 10, 100));
        assert_ne!(original, base(None, 11, 100), "size changed");
        assert_ne!(original, base(None, 10, 101), "modified");
        assert_ne!(original, base(Some(("/a/new.txt", 1, 1)), 10, 100), "appeared");
        let mut renamed = ResultFingerprint::default();
        renamed.add(Path::new("/a/uno.txt"), 10, 100);
        renamed.add(Path::new("/a/two.txt"), 20, 200);
        assert_ne!(original, renamed, "renamed");
    }

    #[test]
    fn a_pass_rests_twenty_times_its_own_cost_and_never_under_the_floor() {
        // Nothing measured yet, or a pass that was nearly free: the floor.
        let rest = |cost| rest_after(cost, REFRESH_MIN_INTERVAL, 0);
        assert_eq!(rest(None), REFRESH_MIN_INTERVAL);
        assert_eq!(rest(Some(Duration::from_millis(40))), REFRESH_MIN_INTERVAL);
        // A three-second pass rests a minute; a one-minute pass, twenty.
        assert_eq!(rest(Some(Duration::from_secs(3))), Duration::from_secs(60));
        assert_eq!(
            rest(Some(Duration::from_secs(60))),
            Duration::from_secs(20 * 60)
        );
    }

    #[test]
    fn passes_that_find_nothing_double_the_rest_up_to_sixteen_times() {
        let rest = |quiet| rest_after(Some(Duration::from_millis(40)), REFRESH_MIN_INTERVAL, quiet);
        assert_eq!(rest(0), Duration::from_secs(30));
        assert_eq!(rest(1), Duration::from_secs(60));
        assert_eq!(rest(2), Duration::from_secs(120));
        assert_eq!(rest(4), Duration::from_secs(480));
        assert_eq!(rest(40), Duration::from_secs(480), "capped");
        // The doubling applies on top of a costly pass's own rest.
        assert_eq!(
            rest_after(Some(Duration::from_secs(60)), REFRESH_MIN_INTERVAL, 1),
            Duration::from_secs(40 * 60)
        );
    }

    #[test]
    fn the_age_label_changes_once_a_minute_then_once_an_hour() {
        let step = |secs| freshness_step(Duration::from_secs(secs));
        assert_eq!(step(0), step(59));
        assert_ne!(step(59), step(60));
        assert_eq!(step(60), step(119));
        assert_ne!(step(59 * 60), step(60 * 60));
        assert_eq!(step(60 * 60), step(2 * 60 * 60 - 1));
        assert_ne!(step(60 * 60), step(2 * 60 * 60));
    }

    #[test]
    fn letting_go_of_a_pass_tells_it_to_stop() {
        let flag = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(CancelOnDrop(flag.clone()));
        let second = handle.clone();
        drop(handle);
        assert!(!flag.load(Ordering::Relaxed), "a clone still holds it");
        drop(second);
        assert!(flag.load(Ordering::Relaxed));
    }
}
