//! Background folder-size worker: recursive sizes for the Size
//! column's directory rows.
//!
//! Mirrors the `prefetch` worker shape (seed snapshot on the
//! foreground, I/O on the background executor, apply through the
//! Shell's weak handle) with one difference: results stream back
//! folder-by-folder over an `async_channel` instead of one
//! end-of-pass batch, because a single deep folder can take seconds
//! to walk and the cheap ones shouldn't wait for it.
//!
//! Cache contract (`folder_sizes` table in the metadata DB): a row
//! is valid while the folder's live mtime equals the row's
//! `mtime_unix` **and** the row is younger than the trust window
//! ([`set_ttl_minutes`], ten minutes unless the user chose otherwise).
//! Known sizes do not wait for the pass: the listing worker reads them
//! with the rows ([`CachedSizes`]), so a revisited folder is painted and
//! sorted with its sizes from the first frame. A row that is no longer
//! valid is shown too, as the last known figure, and the pass measures it
//! again.
//!
//! The mtime fast-path has a macOS/POSIX blind spot: a directory's
//! mtime only changes when its *direct* children change, so edits
//! deep inside a subtree leave a parent's cached size looking valid.
//! Two mechanisms close that gap (see docs/features/FRESHNESS.md):
//!   - **In-app work** invalidates exactly: every mutation expires
//!     the cached size for the mutated path and all its ancestors
//!     (`Shell::invalidate_folder_size_ancestors`), so the next visit
//!     recomputes.
//!   - **External (3rd-party) work** is caught lazily: the TTL
//!     bounds how long a deep external change can hide, and an
//!     explicit Refresh (`start(.., force = true)`) recomputes visible
//!     rows on demand.
//!
//! Arriving sizes move rows under a Size sort. [`schedule_resort`] applies
//! them at most once a second, while the user's hands are off the window,
//! and the shell keeps the lead row where it is on screen.
//!
//! Nothing else bypasses the cache. Navigation, revisiting a folder you
//! just left, and the window coming forward all answer from it: the
//! Size column is meant to settle, not to re-measure under the user.
//!
//! A walk also serves the folders below it ([`measure_folder`]): it
//! stores a subtotal row for each sizeable subdirectory it passes
//! through, reuses the valid ones instead of reading them again, and
//! keeps the finished ones when a navigation interrupts it. Opening a
//! subfolder of a measured folder, and coming back, are cache hits.
//!
//! The passes are ambient, so they read gently: two threads below
//! interactive priority, one pass per tab at a time.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferail_core::{EntryKind, NodeId};
use ferail_fs_native::{
    KnownSubtotal, NativeFs, SubtreeTotals, SubtreeWalkOptions, folder_contents_summary,
    recursive_totals_incremental, size_label,
};
use ferail_meta::{FolderSizeRecord, MetadataDb};
use gpui::Entity;

use crate::file_list::{FileListDelegate, SortColumn};
use crate::multi_table::TableState;
use crate::shell::{Shell, TabId};
use crate::tasks::{TaskKind, TaskRegistry};

/// AROS soak switch for the gate in [`start`]: `SetEnv FERAIL_FOLDER_SIZES 1`
/// (any non-empty value except `0`) before launch enables the walker.
/// Read once: the env can't change mid-run, and `start` runs on the UI
/// thread where we keep even cheap syscalls out of the per-navigation path.
fn aros_walker_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("FERAIL_FOLDER_SIZES").is_ok_and(|v| !v.is_empty() && v != "0")
    })
}

/// How long a cached folder size is trusted before a revisit
/// recomputes it. This is the lazy safety net for deep *external*
/// changes the folder's own mtime can't reveal (an in-app mutation
/// invalidates the exact ancestor chain immediately and doesn't wait
/// for this). A recompute only happens when the folder is actually
/// loaded again, off the UI thread, so a longer TTL trades a little
/// staleness for fewer re-walks of big trees. Tune here, one place.
///
/// The user sets it in Settings, Performance ("Trust folder sizes for").
/// It lives in an atomic because the workers read it off the UI thread:
/// seeded from the persisted setting at startup ([`set_ttl_minutes`]) and
/// updated the moment the setting changes, so a pass already running
/// judges its next row by the new value.
static FOLDER_SIZE_TTL_SECS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(DEFAULT_TTL_MINUTES as i64 * 60);

/// How long a measured folder size is trusted when the user has not chosen.
pub const DEFAULT_TTL_MINUTES: u32 = 10;

/// Set how long a cached folder size is trusted. Zero is read as one
/// minute: "never trust" is what turning folder sizes off is for.
pub fn set_ttl_minutes(minutes: u32) {
    FOLDER_SIZE_TTL_SECS.store(i64::from(minutes.max(1)) * 60, Ordering::Relaxed);
}

/// The current trust window in minutes (the Settings dropdown's value).
pub fn ttl_minutes() -> u32 {
    (ttl_secs() / 60) as u32
}

fn ttl_secs() -> i64 {
    FOLDER_SIZE_TTL_SECS.load(Ordering::Relaxed)
}

/// Which of a measured folder's subdirectories keep a subtotal of their own
/// in the cache, so that opening one right after its parent was measured is
/// a cache hit instead of a second walk of the same files.
#[derive(Clone, Copy)]
struct SubtotalPolicy {
    /// Levels below the measured folder. Each later walk caches its own top
    /// levels, so drilling deeper stays incremental; the bound keeps one
    /// walk's bookkeeping and writes small whatever the tree's size.
    depth: u8,
    /// Smallest subtree (files and folders, recursively) worth a row: a
    /// smaller one is walked again in less time than it is worth storing.
    min_items: u64,
}

const SUBTOTALS: SubtotalPolicy = SubtotalPolicy {
    depth: 4,
    min_items: 256,
};
const SIZE_CHANNEL_BATCHES: usize = 8;
const SIZE_ROWS_PER_BATCH: usize = 64;
const SIZE_BATCH_MAX_LATENCY: Duration = Duration::from_millis(100);
/// Bound one foreground update even when a warm cache can feed the worker much
/// faster than GPUI can repaint. Eight full channel batches are coalesced into
/// one sort/refresh, then the receiver yields for a frame.
const SIZE_UI_ROWS_PER_TICK: usize = SIZE_CHANNEL_BATCHES * SIZE_ROWS_PER_BATCH;
const SIZE_UI_TICK: Duration = Duration::from_millis(16);

/// Least time between two re-sorts driven by arriving sizes.
const RESORT_INTERVAL: Duration = Duration::from_millis(1000);
/// How long the user must have left the window alone before arriving sizes
/// may move rows: a list that reorders under a click opens the wrong folder.
const RESORT_QUIET: Duration = Duration::from_millis(600);
/// Re-check cadence while the user is busy.
const RESORT_POLL: Duration = Duration::from_millis(250);

/// Most time one listing spends reading known sizes, waits for the database
/// lock included. The rows past it get theirs from the pass.
const CACHED_SIZES_BUDGET: Duration = Duration::from_millis(150);

/// Process-wide master switch for the background folder-size walker
/// (Settings → Performance). Recursively summing a directory tree is
/// the heaviest routine the app runs on a slow disk, so this lets the
/// user trade the Size column's folder totals for less background I/O.
/// Seeded from persisted settings at startup; the callers that spawn a
/// pass check it, and a Shell observer restarts/stops passes when it
/// flips. Default on.
#[derive(Clone, Copy)]
pub struct FolderSizingEnabled(pub bool);

impl gpui::Global for FolderSizingEnabled {}

/// Whether the background folder-size walker is allowed to run.
pub fn folder_sizing_enabled(cx: &gpui::App) -> bool {
    cx.try_global::<FolderSizingEnabled>()
        .map(|g| g.0)
        .unwrap_or(true)
}

/// Snapshot used to seed the worker: `Send` copies of the bits it
/// needs, like `PrefetchSeed`.
struct SizeSeed {
    row_ix: usize,
    node: NodeId,
    path: PathBuf,
    /// The folder's own mtime at enumerate time; stored alongside
    /// the computed size so the next visit can validate the row.
    mtime_unix: i64,
}

/// One resolved folder size. Keyed by `NodeId`, not row index:
/// rows can re-sort while the walk is in flight. Carries the recursive
/// item counts from the same walk so the apply can fill the folder's
/// Description column ("N files · M folders") alongside the Size.
struct SizeRow {
    row_ix: usize,
    node: NodeId,
    size: u64,
    /// What the same files take on disk.
    allocated: u64,
    file_count: u64,
    dir_count: u64,
}

/// The known folder sizes, for the listing worker: fills the directory rows
/// of each batch before it is sent, so they are painted and sorted with a
/// size from the start. Reads the cache only, never the folders.
pub(crate) struct CachedSizes {
    db: Arc<Mutex<MetadataDb>>,
    budget: Duration,
}

impl CachedSizes {
    /// The reader for a listing of `dir`, or `None` where no pass runs
    /// either: folder sizes off, a WSL location, the database not open yet.
    pub(crate) fn for_listing(
        dir: &std::path::Path,
        db: Option<Arc<Mutex<MetadataDb>>>,
        cx: &gpui::App,
    ) -> Option<Self> {
        if !folder_sizing_enabled(cx)
            || crate::platform_shell::is_wsl_path(dir)
            || (cfg!(target_os = "aros") && !aros_walker_enabled())
        {
            return None;
        }
        db.map(|db| Self {
            db,
            budget: CACHED_SIZES_BUDGET,
        })
    }

    /// Fill the directory rows of `entries` with their last known size,
    /// valid or not: the pass that follows the listing measures the ones
    /// that are not. Runs on the listing worker.
    pub(crate) fn fill(
        &mut self,
        entries: &mut [ferail_core::FileEntry],
        paths: &std::collections::HashMap<NodeId, PathBuf>,
    ) {
        if self.budget.is_zero() || !entries.iter().any(|e| e.kind == EntryKind::Directory) {
            return;
        }
        let started = Instant::now();
        let guard = loop {
            match self.db.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    self.budget = Duration::ZERO;
                    return;
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if started.elapsed() >= self.budget {
                        self.budget = Duration::ZERO;
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        };
        for entry in entries.iter_mut().filter(|e| e.kind == EntryKind::Directory) {
            if started.elapsed() >= self.budget {
                break;
            }
            let known = paths
                .get(&entry.id)
                .and_then(|path| guard.get_folder_size(&path.to_string_lossy()).ok().flatten());
            // A row from before the allocation was kept has no figure to show.
            if let Some(rec) = known
                && let Some(allocated) = rec.allocated
            {
                fill_entry(entry, rec.size, allocated, rec.file_count, rec.dir_count);
            }
        }
        self.budget = self.budget.saturating_sub(started.elapsed());
    }
}

/// Show the known sizes of the rows already listed in `table`, without
/// measuring anything. For a listing that landed before the database
/// opened, at launch: every other one gets them from [`CachedSizes`].
pub(crate) fn show_cached(
    table: Entity<TableState<FileListDelegate>>,
    db: Option<Arc<Mutex<MetadataDb>>>,
    tab_id: TabId,
    generation: u64,
    cx: &mut gpui::Context<Shell>,
) {
    let delegate = table.read(cx).delegate();
    let mut rows: Vec<ferail_core::FileEntry> = delegate
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Directory)
        .cloned()
        .collect();
    let paths: std::collections::HashMap<NodeId, PathBuf> = rows
        .iter()
        .filter_map(|e| Some((e.id, delegate.path_for_entry(e.id)?)))
        .collect();
    let dir = paths.values().next().and_then(|p| p.parent()).map(PathBuf::from);
    let Some(mut sizes) = dir.and_then(|dir| CachedSizes::for_listing(&dir, db, cx)) else {
        return;
    };
    cx.spawn(async move |this, cx| {
        let rows = cx
            .background_executor()
            .spawn(async move {
                sizes.fill(&mut rows, &paths);
                rows
            })
            .await;
        let _ = this.update(cx, |shell, cx| {
            let Some(idx) = shell.tabs.iter().position(|t| t.id == tab_id) else {
                return;
            };
            if shell.tabs[idx].load_generation != generation {
                return;
            }
            let known: std::collections::HashMap<NodeId, ferail_core::FileEntry> =
                rows.into_iter().map(|e| (e.id, e)).collect();
            let visible = shell.active_tab().id == tab_id;
            table.update(cx, |state, cx| {
                let delegate = state.delegate_mut();
                delegate.invalidate_drag_snapshot();
                for entry in delegate.entries.iter_mut() {
                    if let Some(row) = known.get(&entry.id) {
                        entry.size = row.size;
                        entry.allocated = row.allocated;
                        entry.display_size = row.display_size.clone();
                        entry.display_description = row.display_description.clone();
                    }
                }
                resort_by_size(delegate, cx);
                if visible {
                    state.refresh(cx);
                }
            });
            if visible {
                cx.notify();
            }
        });
    })
    .detach();
}

/// Put the rows back in order after folder sizes changed, if the list is
/// sorted by Size.
fn resort_by_size(delegate: &mut FileListDelegate, cx: &mut gpui::Context<TableState<FileListDelegate>>) {
    delegate.sync_sort_from_process();
    if matches!(delegate.current_sort, Some((SortColumn::Size, _))) {
        delegate.resort_in_place(cx);
    }
}

/// Re-sort a tab whose folder sizes changed: [`RESORT_INTERVAL`] from now,
/// or as soon after as the user leaves the window alone. Sizes landing in
/// between ride along. Dropped when the tab lists something else by then.
fn schedule_resort(
    shell: &mut Shell,
    idx: usize,
    cx: &mut gpui::Context<Shell>,
) {
    let tab = &mut shell.tabs[idx];
    let generation = tab.load_generation;
    if tab.size_resort_for == Some(generation) {
        return;
    }
    tab.size_resort_for = Some(generation);
    let tab_id = tab.id;
    cx.spawn(async move |this, cx| {
        let mut wait = RESORT_INTERVAL;
        loop {
            cx.background_executor().timer(wait).await;
            wait = RESORT_POLL;
            let settled = this.update(cx, |shell, cx| {
                let Some(idx) = shell.tabs.iter().position(|t| t.id == tab_id) else {
                    return true;
                };
                if shell.tabs[idx].size_resort_for != Some(generation)
                    || shell.tabs[idx].load_generation != generation
                {
                    return true;
                }
                if !shell.is_idle(RESORT_QUIET) {
                    return false;
                }
                shell.tabs[idx].size_resort_for = None;
                let visible = shell.active_tab().id == tab_id;
                shell.tabs[idx].table.clone().update(cx, |state, cx| {
                    resort_by_size(state.delegate_mut(), cx);
                    if visible {
                        state.refresh(cx);
                    }
                });
                if visible {
                    cx.notify();
                }
                true
            });
            if settled.unwrap_or(true) {
                return;
            }
        }
    })
    .detach();
}

/// How long the app must have been quiet (no key, click or wheel, no
/// enumeration in flight) before a deferred folder-size pass starts.
/// Long enough that a run of quick navigations never starts a walk the
/// next click throws away; short enough that a folder the user settles
/// on gets its sizes without a noticeable wait. One tunable.
pub const IDLE_START_DELAY: Duration = Duration::from_millis(1500);
/// Re-check cadence while the app is still busy past the first delay.
const IDLE_POLL: Duration = Duration::from_millis(400);

/// Spawn a folder-size pass once the app is idle (see
/// [`Shell::is_idle`]): wait [`IDLE_START_DELAY`], then poll until the
/// user has been quiet that long and no tab is enumerating. The plain
/// navigation path uses this; Refresh goes straight to [`start`] because
/// it is the user asking for the measurement now.
///
/// Gives up silently when the tab moves on first: the `cancel` flag is
/// flipped by the next navigation and the generation stops matching, so
/// the walk is never started, which is cheaper than starting and
/// cancelling it.
#[allow(clippy::too_many_arguments)]
pub fn start_when_idle(
    table: Entity<TableState<FileListDelegate>>,
    fs: Arc<NativeFs>,
    db: Option<Arc<Mutex<MetadataDb>>>,
    tasks: Rc<RefCell<TaskRegistry>>,
    tab_id: TabId,
    generation: u64,
    cancel: Arc<AtomicBool>,
    cx: &mut gpui::Context<Shell>,
) {
    cx.spawn(async move |this, cx| {
        let mut wait = IDLE_START_DELAY;
        loop {
            cx.background_executor().timer(wait).await;
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let decision = this.update(cx, |shell, _cx| {
                let current = shell
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .is_some_and(|t| t.load_generation == generation);
                if !current {
                    return Decision::Stale;
                }
                if shell.is_idle(IDLE_START_DELAY) {
                    Decision::Go
                } else {
                    Decision::Busy
                }
            });
            match decision {
                Ok(Decision::Go) => break,
                Ok(Decision::Busy) => wait = IDLE_POLL,
                Ok(Decision::Stale) | Err(_) => return,
            }
        }
        let _ = this.update(cx, |_shell, cx| {
            start(table, fs, db, tasks, tab_id, generation, cancel, false, cx);
        });
    })
    .detach();
}

enum Decision {
    Go,
    Busy,
    Stale,
}

/// Spawn a folder-size pass over the current entries of `table`.
/// Called from `Shell::finish_directory_load_in_tab` after the
/// final enumeration snapshot lands (through [`start_when_idle`] for
/// plain navigation). Cheap: returns immediately.
///
/// `cancel` is owned by the tab (`Tab::folder_size_cancel`) and
/// flipped on the next navigation/reload, which both stops the
/// in-flight `recursive_size` walk at its next dirent and marks
/// any partial sum as not-cacheable.
/// `force` bypasses the cache fast-path entirely: every folder is
/// re-walked and written through. Armed only by Refresh
/// (`Tab::force_folder_sizes`), which is the user asking for exactly
/// that; every other load path passes `false`.
#[allow(clippy::too_many_arguments)]
pub fn start(
    table: Entity<TableState<FileListDelegate>>,
    fs: Arc<NativeFs>,
    db: Option<Arc<Mutex<MetadataDb>>>,
    tasks: Rc<RefCell<TaskRegistry>>,
    tab_id: TabId,
    generation: u64,
    cancel: Arc<AtomicBool>,
    force: bool,
    cx: &mut gpui::Context<Shell>,
) {
    // AROS: RE-GATED 2026-07-17, runtime-unlockable since 2026-07-21. The
    // recursive du walk bus-faulted the Ferail task under hosted AROS
    // (`Error 0x80000002`, contained Guru), and because it starts on *every*
    // directory listing it made ordinary navigation unusable. posixc's
    // unlocked fd table (T-FDLOCK, aros-upstream d702d708) was a real bug
    // but NOT the whole story: that un-gate was premature. The 2026-07-18
    // preemption + diag-scanner fixes are the likelier real story, so the
    // gate is now a runtime switch: `SetEnv FERAIL_FOLDER_SIZES 1` before
    // launch enables the walker on AROS for soak testing without a rebuild.
    // Default stays OFF until it survives a human soak; a missing nicety
    // beats an unusable file list. See docs/features/aros-port.md.
    if cfg!(target_os = "aros") && !aros_walker_enabled() {
        return;
    }
    // Snapshot the directory rows on the foreground executor. The
    // worker gets `Send` data only. Symlinks-to-directories are
    // `EntryKind::Symlink` and stay excluded: we never follow them.
    let seeds: Vec<SizeSeed> = table
        .read(cx)
        .delegate()
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.kind, EntryKind::Directory))
        .filter_map(|(row_ix, e)| {
            let path = fs.path_for(e.id)?;
            Some(SizeSeed {
                row_ix,
                node: e.id,
                path,
                mtime_unix: e.mtime_unix,
            })
        })
        .collect();

    if seeds.is_empty() {
        return;
    }
    let seed_count = seeds.len();
    crate::log_info!(90, "folder-sizes: starting for {seed_count} folders");

    let task_id = tasks.borrow_mut().begin(
        TaskKind::FolderSize,
        trn!(
            "Sizing {n} folder\u{2026}",
            "Sizing {n} folders\u{2026}",
            seed_count
        ),
        false,
    );

    let (tx, rx) = async_channel::bounded::<Vec<SizeRow>>(SIZE_CHANNEL_BATCHES);
    let worker_cancel = cancel.clone();
    cx.background_executor()
        .spawn(async move {
            run_worker(seeds, db, force, worker_cancel, tx);
        })
        .detach();

    let table_for_apply = table.clone();
    let tasks_for_end = tasks.clone();
    cx.spawn(async move |this, cx| {
        while let Ok(mut batch) = rx.recv().await {
            while batch.len() < SIZE_UI_ROWS_PER_TICK {
                match rx.try_recv() {
                    Ok(next) => batch.extend(next),
                    Err(async_channel::TryRecvError::Empty) => break,
                    Err(async_channel::TryRecvError::Closed) => break,
                }
            }
            let stale = this
                .update(cx, |shell, cx| {
                    // Same staleness rule as the directory-load
                    // pipeline: the tab may have closed or moved on.
                    let Some(idx) = shell.tabs.iter().position(|t| t.id == tab_id) else {
                        return true;
                    };
                    if shell.tabs[idx].load_generation != generation {
                        return true;
                    }
                    let visible = shell.active_tab().id == tab_id;
                    let changed = table_for_apply.update(cx, |state, cx| {
                        let changed = apply_batch(state.delegate_mut(), batch);
                        if changed && visible {
                            state.refresh(cx);
                        }
                        changed
                    });
                    // The sizes the listing already showed come back
                    // unchanged from the cache sweep: nothing to repaint,
                    // nothing to move.
                    if changed {
                        schedule_resort(shell, idx, cx);
                        if visible {
                            cx.notify();
                        }
                    }
                    false
                })
                .unwrap_or(true);
            if stale {
                break;
            }
            cx.background_executor().timer(SIZE_UI_TICK).await;
        }
        // Channel closed (worker done) or stale-exit: either way the
        // registry row comes down. The worker itself stops at the
        // cancel flag the navigation flipped.
        tasks_for_end.borrow_mut().end(task_id);
        crate::log_info!(90, "folder-sizes: pass ended");
    })
    .detach();
}

/// Body of the background pass. Two phases: a cache sweep that
/// answers mtime-valid folders in bounded batches, then a
/// compute sweep that walks the misses one folder at a time,
/// streaming each result as it lands and writing through to the DB.
fn run_worker(
    seeds: Vec<SizeSeed>,
    db: Option<Arc<Mutex<MetadataDb>>>,
    force: bool,
    cancel: Arc<AtomicBool>,
    tx: async_channel::Sender<Vec<SizeRow>>,
) {
    let now = now_unix();
    let mut hit_count = 0usize;
    let mut hit_batch = Vec::with_capacity(SIZE_ROWS_PER_BATCH);
    let mut misses: Vec<SizeSeed> = Vec::new();
    for seed in seeds {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // `force` skips the cache so a recent deep external change is
        // re-walked; otherwise a row counts as a hit only while its
        // mtime still matches and it's younger than the TTL.
        let cached = if force {
            None
        } else {
            let path_str = seed.path.to_string_lossy().into_owned();
            db.as_ref().and_then(|db| {
                let guard = db.lock().ok()?;
                guard.get_folder_size(&path_str).ok().flatten()
            })
        };
        // A row from before the allocation was kept is measured again.
        let hit = cached.and_then(|rec| {
            let allocated = rec.allocated?;
            (rec.mtime_unix == seed.mtime_unix
                && now.saturating_sub(rec.computed_at_unix) < ttl_secs())
            .then_some((rec, allocated))
        });
        match hit {
            Some((rec, allocated)) => {
                hit_count += 1;
                hit_batch.push(SizeRow {
                    row_ix: seed.row_ix,
                    node: seed.node,
                    size: rec.size,
                    allocated,
                    file_count: rec.file_count,
                    dir_count: rec.dir_count,
                });
                if hit_batch.len() >= SIZE_ROWS_PER_BATCH {
                    if tx.send_blocking(std::mem::take(&mut hit_batch)).is_err() {
                        return;
                    }
                    hit_batch.reserve(SIZE_ROWS_PER_BATCH);
                }
            }
            None => misses.push(seed),
        }
    }
    // The one line that tells you whether the cache is doing its job:
    // a revisit to an unchanged folder should report all hits and walk
    // nothing. Persistent misses on a folder you keep returning to mean
    // either its mtime is moving under you or the pass never survives
    // long enough to write its rows.
    crate::log_info!(
        90,
        "folder-sizes: {} cache hit(s), {} to walk{}",
        hit_count,
        misses.len(),
        if force { " (forced)" } else { "" }
    );
    if !hit_batch.is_empty() && tx.send_blocking(hit_batch).is_err() {
        return;
    }

    let mut ready = Vec::with_capacity(SIZE_ROWS_PER_BATCH);
    let mut last_flush = Instant::now();
    let mut reused = 0u64;
    let mut subtotals_cached = 0usize;
    let walked = misses.len();
    for seed in misses {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        // Ambient work: a couple of readers below interactive priority.
        // A cancelled walk has no total to show for this folder.
        let Some(measured) = measure_folder(
            &seed.path,
            seed.mtime_unix,
            db.as_ref(),
            &cancel,
            force,
            true,
            SUBTOTALS,
        ) else {
            return;
        };
        reused += measured.reused;
        subtotals_cached += measured.subtotals_cached;
        let SubtreeTotals {
            apparent: size,
            allocated,
            files,
            dirs,
        } = measured.totals;
        ready.push(SizeRow {
            row_ix: seed.row_ix,
            node: seed.node,
            size,
            allocated,
            file_count: files,
            dir_count: dirs,
        });
        if ready.len() >= SIZE_ROWS_PER_BATCH || last_flush.elapsed() >= SIZE_BATCH_MAX_LATENCY {
            if tx.send_blocking(std::mem::take(&mut ready)).is_err() {
                return;
            }
            ready.reserve(SIZE_ROWS_PER_BATCH);
            last_flush = Instant::now();
        }
    }
    if !ready.is_empty() {
        let _ = tx.send_blocking(ready);
    }
    // How much of the pass the cache absorbed below the listed folders:
    // subtotals reused instead of read, and subtotals left for next time.
    if walked > 0 {
        crate::log_info!(
            90,
            "folder-sizes: walked {walked}, reused {reused} cached subtotal(s), cached {subtotals_cached} more"
        );
    }
}

/// One folder measured through the cache.
struct Measured {
    totals: SubtreeTotals,
    /// Subdirectories answered by a cached subtotal instead of a read.
    reused: u64,
    /// Subtotal rows written for subdirectories, beside the folder's own.
    subtotals_cached: usize,
}

/// Walk `path` and write the result through the `folder_sizes` cache: the
/// folder's own row, plus a subtotal row for each subdirectory `policy`
/// keeps, in one transaction. Unless `force`, subdirectories whose cached
/// subtotal is still valid (composable, same mtime, younger than the TTL)
/// are taken from the cache and not read, so a walk interrupted by a
/// navigation is resumed by the next one instead of started over.
///
/// The result is exactly what an uncached walk returns: a subtotal is
/// reused or stored only where hard links cannot make it differ (see
/// `recursive_totals_incremental`), and a row built on reused parts is
/// dated as its oldest part, so reuse never extends a stale value's life.
///
/// `background` selects ambient pacing (the file list's own passes) over
/// full speed (a measurement the user asked for). Returns `None` when
/// `cancel` fired before the walk finished: the folder's own row is not
/// stored then, only the subtotals of subdirectories read to the end.
/// Runs on a background thread.
fn measure_folder(
    path: &std::path::Path,
    mtime_unix: i64,
    db: Option<&Arc<Mutex<MetadataDb>>>,
    cancel: &AtomicBool,
    force: bool,
    background: bool,
    policy: SubtotalPolicy,
) -> Option<Measured> {
    let key = |p: &std::path::Path| {
        ferail_core::node_store::normalize_path_key(p)
            .to_string_lossy()
            .into_owned()
    };
    let now = now_unix();
    // One range read up front, then the lock is released for the walk.
    let cached: std::collections::HashMap<String, FolderSizeRecord> = if force {
        Default::default()
    } else {
        db.and_then(|db| {
            let guard = db.lock().ok()?;
            guard.composable_folder_sizes_under(&key(path)).ok()
        })
        .unwrap_or_default()
        .into_iter()
        .map(|rec| (rec.path.clone(), rec))
        .collect()
    };
    let known = |dir: &std::path::Path, dir_mtime: i64| {
        let rec = cached.get(&key(dir))?;
        // A row from before the allocation was kept cannot stand in for
        // a read: the walk would sum a wrong figure on disk.
        let allocated = rec.allocated?;
        (rec.mtime_unix == dir_mtime
            && now.saturating_sub(rec.computed_at_unix) < ttl_secs())
            .then_some(KnownSubtotal {
                totals: SubtreeTotals {
                    apparent: rec.size,
                    allocated,
                    files: rec.file_count,
                    dirs: rec.dir_count,
                },
                computed_at_unix: rec.computed_at_unix,
            })
    };
    let walk = recursive_totals_incremental(
        path,
        cancel,
        &SubtreeWalkOptions {
            background,
            subtotal_depth: policy.depth,
            subtotal_min_items: policy.min_items,
            known: (!cached.is_empty()).then_some(&known),
        },
    );
    let computed_at_unix = walk.oldest_reused_unix.map_or(now, |oldest| oldest.min(now));
    let mut rows = Vec::with_capacity(walk.subtotals.len() + 1);
    // The folder's own row only from a walk that read everything. A
    // cancelled walk still hands over the subdirectories it read to the
    // end: each is exact, and the next walk picks up from them.
    if walk.complete {
        rows.push(FolderSizeRecord {
            path: path.to_string_lossy().into_owned(),
            mtime_unix,
            size: walk.totals.apparent,
            computed_at_unix,
            file_count: walk.totals.files,
            dir_count: walk.totals.dirs,
            composable: walk.composable,
            allocated: Some(walk.totals.allocated),
        });
    }
    rows.extend(walk.subtotals.iter().map(|sub| FolderSizeRecord {
        path: key(&sub.path),
        mtime_unix: sub.mtime_unix,
        size: sub.totals.apparent,
        computed_at_unix,
        file_count: sub.totals.files,
        dir_count: sub.totals.dirs,
        composable: true,
        allocated: Some(sub.totals.allocated),
    }));
    if let Some(db) = db {
        if let Ok(guard) = db.lock() {
            let _ = guard.upsert_folder_sizes(&rows);
        }
    }
    walk.complete.then_some(Measured {
        totals: walk.totals,
        reused: walk.reused,
        subtotals_cached: walk.subtotals.len(),
    })
}

/// Apply resolved sizes to the live `FileEntry` rows, matched by
/// `NodeId`. Rows that vanished (re-enumeration, filter) skip
/// silently. Sets `size` (so Size-sorting orders folders correctly),
/// the pre-formatted `display_size`, and the folder's `display_description`
/// with the recursive item counts (per the no-alloc-on-paint contract,
/// both strings are formatted here, not during render). Only folders
/// carry a count description; the prefetch worker leaves directory
/// descriptions empty (dirs have no magic facts), so the two never
/// fight over the same field. Returns whether any row changed.
fn apply_batch(delegate: &mut FileListDelegate, batch: Vec<SizeRow>) -> bool {
    let mut changed = false;
    // Sizes change → the status bar's cached totals are stale.
    delegate.invalidate_drag_snapshot();
    let needs_index = batch.iter().any(|row| {
        delegate
            .entries
            .get(row.row_ix)
            .is_none_or(|entry| entry.id != row.node)
    });
    let node_rows = needs_index.then(|| {
        delegate
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id, index))
            .collect::<std::collections::HashMap<_, _>>()
    });
    for row in batch {
        let row_ix = if needs_index {
            node_rows
                .as_ref()
                .and_then(|rows| rows.get(&row.node).copied())
        } else {
            Some(row.row_ix)
        };
        if let Some(e) = row_ix.and_then(|index| delegate.entries.get_mut(index)) {
            changed |= fill_entry(e, row.size, row.allocated, row.file_count, row.dir_count);
        }
    }
    changed
}

/// Write one folder's recursive totals into its row. Returns whether the
/// row shows anything different.
fn fill_entry(
    e: &mut ferail_core::FileEntry,
    size: u64,
    allocated: u64,
    files: u64,
    dirs: u64,
) -> bool {
    // "0 B" on an empty folder reads like a measurement
    // error; Finder-style "--" reads as "nothing in here".
    let label: Arc<str> = if size == 0 {
        "--".into()
    } else {
        size_label(size, allocated).into()
    };
    let contents: Arc<str> = folder_contents_summary(files, dirs).into();
    let changed = e.size != size
        || e.allocated != allocated
        || e.display_size != label
        || e.display_description != contents;
    e.size = size;
    e.allocated = allocated;
    e.display_size = label;
    e.display_description = contents;
    changed
}

/// Resolve one folder's recursive size through the shared
/// `folder_sizes` cache: the single-path analogue of the worker's
/// batch sweep, for Get Info's "Calculate" button. Honors the same
/// contract: a cached row counts only while its mtime matches the
/// folder's live mtime and it's younger than the trust window;
/// otherwise the folder is walked and the result written through, so
/// the file list and Get Info share one source of truth (and one
/// invalidation path). Runs on the caller's background thread. A
/// cancelled walk returns zeros, which the caller must not show.
pub(crate) fn folder_size_cached(
    path: &std::path::Path,
    db: Option<&Arc<Mutex<MetadataDb>>>,
    cancel: &AtomicBool,
) -> crate::entry_info::KnownSize {
    // The user asked for this number: full speed. A cancelled walk has no
    // usable sum.
    let totals = folder_totals_cached(path, db, cancel, false).unwrap_or_default();
    crate::entry_info::KnownSize {
        apparent: totals.apparent,
        allocated: totals.allocated,
    }
}

/// A folder's recursive size and item counts, by the same cache contract
/// as [`folder_size_cached`]: the cached row while it is valid, a walk
/// written through otherwise, subtotals included. `background` selects
/// ambient pacing for a figure nobody is waiting on. `None` when `cancel`
/// fired before the walk finished. Runs on the caller's background thread.
pub(crate) fn folder_totals_cached(
    path: &std::path::Path,
    db: Option<&Arc<Mutex<MetadataDb>>>,
    cancel: &AtomicBool,
    background: bool,
) -> Option<SubtreeTotals> {
    let mtime_unix = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let path_str = path.to_string_lossy();
    if let Some(db) = db {
        if let Ok(guard) = db.lock() {
            if let Ok(Some(rec)) = guard.get_folder_size(&path_str) {
                if let Some(allocated) = rec.allocated.filter(|_| {
                    rec.mtime_unix == mtime_unix
                        && now_unix().saturating_sub(rec.computed_at_unix) < ttl_secs()
                }) {
                    return Some(SubtreeTotals {
                        apparent: rec.size,
                        allocated,
                        files: rec.file_count,
                        dirs: rec.dir_count,
                    });
                }
            }
        }
    }
    // Same write-through as the file-list worker (one cache, one
    // invalidation path).
    measure_folder(path, mtime_unix, db, cancel, false, background, SUBTOTALS)
        .map(|measured| measured.totals)
}

fn now_unix() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_folder_results_are_emitted_in_bounded_batches() {
        let db = Arc::new(Mutex::new(MetadataDb::in_memory().unwrap()));
        let mut seeds = Vec::new();
        let computed_at = now_unix();
        for index in 0..(SIZE_ROWS_PER_BATCH * 2 + 3) {
            let path = PathBuf::from(format!("cached-folder-{index}"));
            let mtime_unix = 123;
            db.lock()
                .unwrap()
                .upsert_folder_size(&FolderSizeRecord {
                    path: path.to_string_lossy().into_owned(),
                    mtime_unix,
                    size: index as u64,
                    computed_at_unix: computed_at,
                    file_count: 1,
                    dir_count: 0,
                    composable: false,
                    allocated: Some(0),
                })
                .unwrap();
            seeds.push(SizeSeed {
                row_ix: index,
                node: ferail_core::NodeId::from_raw(index as u64 + 1).unwrap(),
                path,
                mtime_unix,
            });
        }

        let (tx, rx) = async_channel::bounded(16);
        run_worker(seeds, Some(db), false, Arc::new(AtomicBool::new(false)), tx);
        let mut batches = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            batches.push(batch);
        }

        assert_eq!(batches.len(), 3);
        assert!(
            batches
                .iter()
                .all(|batch| batch.len() <= SIZE_ROWS_PER_BATCH)
        );
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 131);
    }

    /// A scratch tree: `big/{a/{1,2}, b/{3}}` with 10-byte files.
    fn scratch_tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ferail-folder-sizes-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("big/a")).unwrap();
        std::fs::create_dir_all(root.join("big/b")).unwrap();
        for file in ["big/a/1", "big/a/2", "big/b/3"] {
            std::fs::write(root.join(file), [0u8; 10]).unwrap();
        }
        root
    }

    fn mtime_of(path: &std::path::Path) -> i64 {
        std::fs::metadata(path)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// Every subtree is worth a row, so a three-file fixture exercises it.
    const EVERY_SUBTREE: SubtotalPolicy = SubtotalPolicy {
        depth: 4,
        min_items: 1,
    };

    fn measure(
        path: &std::path::Path,
        db: &Arc<Mutex<MetadataDb>>,
        force: bool,
    ) -> Measured {
        measure_folder(
            path,
            mtime_of(path),
            Some(db),
            &AtomicBool::new(false),
            force,
            true,
            EVERY_SUBTREE,
        )
        .expect("not cancelled")
    }

    /// Measuring a folder leaves a subtotal for each subdirectory, so
    /// opening the folder afterwards walks nothing.
    #[test]
    fn opening_a_measured_folder_is_answered_from_its_subtotals() {
        if !ferail_fs_native::LINK_COUNTS_KNOWN {
            // No subtotals without link counts: see `LINK_COUNTS_KNOWN`.
            return;
        }
        let root = scratch_tree("drill");
        let big = root.join("big");
        let db = Arc::new(Mutex::new(MetadataDb::in_memory().unwrap()));
        let measured = measure(&big, &db, false);
        assert_eq!(measured.totals.apparent, 30);
        assert_eq!((measured.totals.files, measured.totals.dirs), (3, 2));
        assert_eq!(measured.subtotals_cached, 2);

        // The listing of `big`: its two directories as seeds.
        let seeds: Vec<SizeSeed> = ["a", "b"]
            .iter()
            .enumerate()
            .map(|(row_ix, name)| SizeSeed {
                row_ix,
                node: ferail_core::NodeId::from_raw(row_ix as u64 + 1).unwrap(),
                path: big.join(name),
                mtime_unix: mtime_of(&big.join(name)),
            })
            .collect();
        // Remove the files: a walk would now find nothing, a hit still
        // reports what was measured. (Deleting touches only `a`'s and
        // `b`'s own listings in real use; here the seeds carry the mtimes
        // read before the removal, as an unchanged folder would.)
        for file in ["a/1", "a/2", "b/3"] {
            std::fs::remove_file(big.join(file)).unwrap();
        }
        let (tx, rx) = async_channel::bounded(16);
        run_worker(seeds, Some(db), false, Arc::new(AtomicBool::new(false)), tx);
        let mut sizes: Vec<(usize, u64, u64)> = Vec::new();
        while let Ok(batch) = rx.try_recv() {
            sizes.extend(batch.iter().map(|r| (r.row_ix, r.size, r.file_count)));
        }
        sizes.sort();
        assert_eq!(sizes, vec![(0, 20, 2), (1, 10, 1)]);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Coming back to a parent whose own row is gone (its walk was cancelled,
    /// or a change invalidated it) reuses the children's valid subtotals
    /// instead of reading them again, and the result is dated as its oldest
    /// part. Refresh reads everything.
    #[test]
    fn a_walk_reuses_valid_subtotals_and_refresh_does_not() {
        if !ferail_fs_native::LINK_COUNTS_KNOWN {
            // No subtotals without link counts: see `LINK_COUNTS_KNOWN`.
            return;
        }
        let root = scratch_tree("reuse");
        let big = root.join("big");
        let db = Arc::new(Mutex::new(MetadataDb::in_memory().unwrap()));
        measure(&big, &db, false);
        let key = |p: &std::path::Path| p.to_string_lossy().into_owned();
        // Mark `a`'s subtotal: a value no read could produce, measured
        // five minutes ago. Then drop the parent's row.
        let then = now_unix() - 300;
        {
            let guard = db.lock().unwrap();
            let mut a = guard.get_folder_size(&key(&big.join("a"))).unwrap().unwrap();
            assert!(a.composable);
            a.size = 999;
            a.computed_at_unix = then;
            guard.upsert_folder_size(&a).unwrap();
            guard.delete_folder_size(&key(&big)).unwrap();
        }
        let again = measure(&big, &db, false);
        assert_eq!(again.reused, 2, "both children came from the cache");
        assert_eq!(again.totals.apparent, 999 + 10);
        let row = db.lock().unwrap().get_folder_size(&key(&big)).unwrap().unwrap();
        assert_eq!(row.computed_at_unix, then, "only as fresh as its oldest part");

        // A subtotal whose folder changed since (another mtime) is read.
        {
            let guard = db.lock().unwrap();
            let mut a = guard.get_folder_size(&key(&big.join("a"))).unwrap().unwrap();
            a.mtime_unix -= 1;
            guard.upsert_folder_size(&a).unwrap();
        }
        let after_change = measure(&big, &db, false);
        assert_eq!(after_change.reused, 1);
        assert_eq!(after_change.totals.apparent, 30);

        // Refresh trusts nothing.
        let forced = measure(&big, &db, true);
        assert_eq!(forced.reused, 0);
        assert_eq!(forced.totals.apparent, 30);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The listing worker hands over directory rows with their last known
    /// size, an expired one included, and files untouched.
    #[test]
    fn a_listing_carries_the_last_known_sizes() {
        let root = scratch_tree("listing");
        std::fs::write(root.join("file"), [0u8; 7]).unwrap();
        std::fs::create_dir(root.join("unknown")).unwrap();
        let big = root.join("big");
        let db = Arc::new(Mutex::new(MetadataDb::in_memory().unwrap()));
        measure(&big, &db, false);
        // What a change made in the app does to the row.
        db.lock().unwrap().expire_folder_size(&big.to_string_lossy()).unwrap();

        let fs = NativeFs::new();
        let mut entries = Vec::new();
        fs.enumerate_streaming(&root, 256, &AtomicBool::new(false), |batch| entries.extend(batch));
        let paths = entries.iter().map(|e| (e.id, fs.path_for(e.id).unwrap())).collect();
        let mut sizes = CachedSizes { db: db.clone(), budget: Duration::from_secs(5) };
        sizes.fill(&mut entries, &paths);
        let size = |name: &str| entries.iter().find(|e| e.name.as_ref() == name).unwrap().size;
        assert_eq!((size("big"), size("file"), size("unknown")), (30, 7, 0));

        // Shown, not trusted: the pass still measures it. A change in `b`
        // expires `b` and everything above it.
        std::fs::write(big.join("b/4"), [0u8; 10]).unwrap();
        db.lock().unwrap().expire_folder_size(&big.join("b").to_string_lossy()).unwrap();
        assert_eq!(
            folder_totals_cached(&big, Some(&db), &AtomicBool::new(false), true).unwrap().apparent,
            40
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A database someone else holds costs the listing its budget at most.
    #[test]
    fn a_busy_database_does_not_hold_the_listing() {
        let root = scratch_tree("busy");
        let db = Arc::new(Mutex::new(MetadataDb::in_memory().unwrap()));
        let fs = NativeFs::new();
        let mut entries = Vec::new();
        fs.enumerate_streaming(&root, 256, &AtomicBool::new(false), |batch| entries.extend(batch));
        let paths = entries.iter().map(|e| (e.id, fs.path_for(e.id).unwrap())).collect();
        let mut sizes = CachedSizes { db: db.clone(), budget: Duration::from_millis(20) };
        let _held = db.lock().unwrap();
        sizes.fill(&mut entries, &paths);
        assert!(sizes.budget.is_zero());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The trust window is the user's setting, never zero. Only values of
    /// ten minutes and more are set here: the other tests in this module
    /// run in the same process and rely on the default being at least that.
    #[test]
    fn the_trust_window_follows_the_setting() {
        set_ttl_minutes(60);
        assert_eq!(ttl_minutes(), 60);
        assert_eq!(ttl_secs(), 3_600);
        set_ttl_minutes(DEFAULT_TTL_MINUTES);
        assert_eq!(ttl_secs(), 600);
    }

    #[test]
    fn a_measurement_cancelled_before_it_reads_stores_nothing() {
        let root = scratch_tree("cancel");
        let big = root.join("big");
        let db = Arc::new(Mutex::new(MetadataDb::in_memory().unwrap()));
        let cancelled = measure_folder(
            &big,
            mtime_of(&big),
            Some(&db),
            &AtomicBool::new(true),
            false,
            true,
            EVERY_SUBTREE,
        );
        assert!(cancelled.is_none());
        let guard = db.lock().unwrap();
        assert!(guard.get_folder_size(&big.to_string_lossy()).unwrap().is_none());
        assert!(guard.composable_folder_sizes_under(&root.to_string_lossy()).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
