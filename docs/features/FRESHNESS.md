# Cache Freshness & Subtree Invalidation

← [Feature index](README.md) · [Architecture](../ARCHITECTURE.md) ·
[TODO](../../TODO.md)

How Ferail keeps **derived values that summarize a whole subtree**: today
the file list's folder sizes and Get Info's "Calculate": honest when the
underlying tree changes, whether the change came from inside the app or from a
3rd-party tool.

This is the general model the codebase reaches for whenever a cached value is a
function of an entire directory subtree (folder size and recursive item counts
now; duplicate sets and clone-aware sizing later). Read it before adding another
such cache.

<!-- toc depth=2 -->

- [The problem](#the-problem)
- [The model - three mechanisms](#the-model---three-mechanisms)
- [Subtotals: one walk serves the folders below it](#subtotals-one-walk-serves-the-folders-below-it)
- [Known sizes come with the listing](#known-sizes-come-with-the-listing)
- [A stable list while sizes arrive](#a-stable-list-while-sizes-arrive)
- [Pacing](#pacing)
- [One source of truth](#one-source-of-truth)
- [Where each piece lives](#where-each-piece-lives)
- [Known gaps / future work](#known-gaps--future-work)

<!-- /toc -->

## The problem

A recursive folder size is cached in the `folder_sizes` table
([ferail-meta/src/db.rs](../../crates/ferail-meta/src/db.rs)) keyed by path.
The obvious validity signal, *has the folder's own `mtime` changed?*, has a
hard blind spot on POSIX and Windows alike:

> A directory's `mtime` only moves when its **direct** children change. A write
> deep inside a subtree (`/Photos/2024/raw/new.cr2`) leaves `/Photos/2024`'s
> `mtime` untouched, so a cached size for `/Photos/2024` still validates as
> fresh even though it is now wrong.

So "I did work down in a subfolder and came back" and "a 3rd-party tool changed
things" both leave stale sizes if `mtime` is the only check.

We deliberately do **not** solve this with a recursive FSEvents/`ReadDirectory­
ChangesW` watch. The existing watcher
([fs_watcher.rs](../../crates/ferail-gpui/src/fs_watcher.rs)) stays
non-recursive and only drives **listing** reloads (the set of rows in the
current directory): that is the cheap, correct signal for direct-child changes.
Recursive watching of large trees trades a real event-volume / lifecycle cost
for liveness we can get more cheaply. Instead, freshness rests on three
augmentations layered onto machinery that already exists.

## The model - three mechanisms

### 1. mtime fast-path (unchanged)

The cache sweep still trusts a row while its `mtime_unix` matches the folder's
live mtime. This alone correctly catches every **shallow** change (a direct
child added/removed/resized) and is what makes revisiting an unchanged folder
fill every size in a single frame. The two mechanisms below close only the
*deep* blind spot.

### 2. Exact ancestor invalidation for in-app work

When **Ferail itself** mutates the filesystem, it knows precisely what
changed, so it invalidates precisely. Every mutation already funnels its reload
through one choke point:
`Shell::broadcast_reload_for_process`
([shell.rs](../../crates/ferail-gpui/src/shell.rs)), and that now also calls
`Shell::invalidate_folder_size_ancestors`, which expires the cached size for the
changed path **and every ancestor up to the root** (`expire_folder_size`). An
expired row is never a hit again; its figure stays as the last known size, shown
until the folder is measured (see [Known sizes come with the
listing](#known-sizes-come-with-the-listing)).

Every folder a mutation touched is passed, so a change spanning two places
invalidates both chains: a move or transfer passes the destination and each
source's parent, an undo passes both sides of every pair
(`UndoOp::affected_parents`), and a single-call file op passes the folder it
was aimed at plus the parent of every path it produced
(`file_op_reload_targets`). A failure reloads the same set, because a
multi-item operation may have done part of its work before it stopped.

Why the whole ancestor chain: a change at `P` alters the recursive size of `P`
and of every directory that contains it, yet only `P`'s own `mtime` moves. The
ancestors are exactly the rows the mtime fast-path can't catch, so they are
exactly the rows we expire. The updates run off the UI thread and are single-row
primary-key hits.

This makes the headline case: *enter a subfolder, do work, navigate back*:
correct **immediately**, with no walking until the parent is actually viewed
again. The same path also covers external **shallow** changes the non-recursive
watcher reports (the watched dir's content changed → its ancestors' sizes are
now stale → invalidate).

### 3. Lazy catch-up for 3rd-party deep changes

When an **external** tool writes deep into a subtree, we get no event (the watch
is non-recursive) and no mtime movement on the ancestors. Two lazy nets bound
how long that can hide a stale size:

- **TTL.** A cached row counts as a hit only while it is younger than the
  trust window: Settings ▸ Performance ▸ *Trust folder sizes for*, from one
  minute to one day, ten minutes by default (`folder_size_ttl_minutes` in the
  settings file). The workers read it from an atomic in
  [folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs)
  (`set_ttl_minutes`), so a change applies at once, to a running pass too.
  Past the window, the next *visit* recomputes. A
  recompute only happens when the folder is actually loaded, off the UI thread,
  so a longer TTL trades a little staleness for fewer re-walks of big trees.
- **Explicit Refresh.** The one gesture that means "measure this again" is the
  Refresh command, and it is the only thing that bypasses the cache. It arms
  `Tab::force_folder_sizes` (alongside the existing `force_resniff`) for exactly
  its own load; `finish_directory_load_in_tab` consumes the flag and passes it
  to `folder_sizes::start(.., force)`. A Refresh superseded before it finishes
  is dropped by the generation guard, and the superseding load resets the flag.
  The same gesture also invalidates completed content previews, decoded text,
  immediate-folder sidecar scans and thumbnail tiers beneath the refreshed
  directory. These process-memory caches are strictly capped (16 paths for
  each preview/sidecar cache and 512 thumbnail tiers), so invalidation is
  independent of whether the directory contains ten rows or ten million.
  Entries belonging to other directories remain warm; in-flight work keeps its
  scheduler reservation rather than being duplicated.

- **Idle start.** A plain navigation does not start the walk the moment the
  listing lands. `finish_directory_load_in_tab` hands it to
  `folder_sizes::start_when_idle`, which waits `IDLE_START_DELAY` (1.5 s, one
  tunable const) and then starts the pass only once `Shell::is_idle` holds: no
  tab has an enumeration in flight and the user has not pressed a key, clicked
  or scrolled for that long (the shell root tracks those gestures in
  `Shell::last_user_input`). While the app stays busy it re-checks every
  400 ms; if the tab navigates on first, the pass is never started at all,
  which is cheaper than starting and cancelling it. Refresh is the user asking
  for the measurement and goes straight to `start`.

- **Activation re-seed.** When the window returns from the background we re-run
  the pass, but **cache-first** (`reseed_folder_size_passes`)
  and through the same idle gate as a navigation,
  so rows whose TTL lapsed while we were away get recomputed and everything else
  answers instantly. A tab whose pass for the current listing is still waiting
  or walking is left alone: that pass is already doing the work. It reuses GPUI's framework-level
  `observe_window_activation` (no new platform-shell surface) and only fires on
  a genuine background→foreground transition: the `Shell::was_window_active`
  guard skips the initial launch activation and any same-state re-fire.

> **This used to force.** Until 2026-08-04 the activation path passed
> `force = true`, re-walking every visible tree on every return to the app.
> Switching apps is something a user does dozens of times an hour, so in
> practice the Size column could never settle: a folder measured a moment ago
> was measured again the next time the window came forward, and a big tree that
> lost the race to the next navigation was never cached at all. The liveness it
> bought is already covered from both sides: watcher-driven ancestor
> invalidation catches what the app and 3rd-party tools do to a *watched*
> directory, and the TTL bounds how long a *deep* external change can hide.
> What was left was cost without a matching guarantee. Don't reintroduce it:
> if deep external liveness ever needs to be better than the TTL, the seam is a
> recursive watcher feeding `invalidate_folder_size_ancestors`, not a periodic
> re-walk.

## Subtotals: one walk serves the folders below it

A walk of a folder reads every directory underneath, so it also knows what
each of them holds. `measure_folder`
([folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs)) keeps that
instead of discarding it, through
`ferail_fs_native::recursive_totals_incremental`:

- **Subtotals are written.** Beside the folder's own row, the walk stores a
  `folder_sizes` row for each subdirectory within four levels that holds at
  least 256 items (`SubtotalPolicy`), all in one transaction. Opening such a
  subdirectory afterwards is a cache hit. A smaller one is walked again in
  milliseconds, and a deeper one gets its rows from the walk that starts
  there, so the bookkeeping of one walk stays bounded whatever the tree's
  size: 1.041 rows for a tree of 395.000 directories.
- **Subtotals are reused.** Before walking, the worker reads the valid rows
  below the folder in one range query. A subdirectory whose row still holds
  (same mtime, younger than the TTL) is taken from the cache and not read. A
  walk therefore resumes from what earlier walks left: returning to a parent
  after measuring its children costs the listing of the parent, not its tree.
- **An interrupted walk keeps what it finished.** A navigation cancels the
  pass. The folder's own row is not written then, but the subtotals of
  subdirectories read to the end are, because each is exact on its own. The
  background walk goes depth first so that subtrees finish one after another.
- **Reuse never extends a value's life.** A row built on reused subtotals is
  dated as its oldest part, so the TTL bounds every byte in it.

The totals are the same with a warm cache as with a cold one. Hard links are
the one way a subtotal could differ from walking the directory alone (a file
linked into two directories counts once in their common parent), so a
subtree holding a file with several links is never stored as a subtotal and
its row is marked not `composable`: valid for that folder, never reused
inside a larger walk. Rows written before the `composable` column existed
read as not composable.

Telling that a file has several links takes its link count
(`ferail_fs_native::LINK_COUNTS_KNOWN`). Unix listings carry it. The
Windows listing carries the file identity but not the count, so every file
there is treated as possibly linked: sizes are exact, each measured folder
keeps its own row, and no subtotal is stored or reused.

## Known sizes come with the listing

The listing worker reads the `folder_sizes` row of each directory it lists
(`CachedSizes::fill`) before it sends the batch, so a folder seen before is
painted, and sorted by Size, with its sizes from the first frame. It shows the
last known figure whether or not the row is still valid: validity decides what
the pass measures again, not what is on screen. The lookups are primary-key
reads within a budget of 150 ms per listing, waits for the database lock
included; rows past it get their size from the pass.

At launch the first listing can land before the database is open.
`show_cached` fills those rows when it is.

## A stable list while sizes arrive

A size that changes moves its row when the list is sorted by Size.

- `schedule_resort` re-sorts at most once a second, and only once the user has
  left the window alone for 600 ms, so rows do not move under a click. A pass
  that only confirms the sizes on screen re-sorts nothing.
- The selection is keyed by `NodeId`; the table's focus row is an index.
  Every sort emits `TableEvent::RowsReordered`, and `rebind_lead_in_tab`
  points the focus row at the lead again. When the user did not ask for the
  sort, a visible lead row also keeps its height on screen, in the list and
  in the grid. The first row selected by Ferail itself is not followed: the
  list stays at the top.
- A history entry remembers how far down the screen its lead row was
  (`HistoryEntry::lead_y`). Back, Forward and Enclosing Folder put it there
  again, or center it when the position is unknown.
- The first paint of a listing waits up to 80 ms for the listing to be
  complete, so most folders never show raw directory order.

## Pacing

The file list's passes are ambient: nobody asked for them. They read with two
threads at utility priority (`WalkPriority::Background`), where a scan the
user starts (Disk Usage, Get Info's Calculate) uses up to eight at normal
priority. Measured over 2,8 million files on APFS: eight readers finish in
14 s at 459 % of a core, two background readers in 33 s at 76 %, and adding a
third or fourth costs twice the CPU for no shorter wait.

A tab runs one pass at a time. Starting a pass flips the previous pass's
cancel flag first, whichever path started it.

## One source of truth

Get Info's "Calculate" button shares the same cache, subtotals included, via
`folder_sizes::folder_size_cached`
([folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs)): a folder
already sized in the Size column answers instantly, and a value computed in the
inspector feeds the column. Both honor the identical contract (mtime + TTL) and
both participate in the same invalidation, so the two surfaces can never
disagree.

## Where each piece lives

| Concern | Location |
| --- | --- |
| Cache table + `expire_folder_size` | [ferail-meta/src/db.rs](../../crates/ferail-meta/src/db.rs) |
| TTL, `force`, batch worker, single-path helper | [folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs) |
| Ancestor invalidation choke point | `Shell::invalidate_folder_size_ancestors` in [shell.rs](../../crates/ferail-gpui/src/shell.rs) |
| Forced re-walk on Refresh | `Tab::force_folder_sizes` ([tab.rs](../../crates/ferail-gpui/src/shell/tab.rs)), armed in `Shell::on_refresh`, consumed in `finish_directory_load_in_tab` |
| Cache-first re-seed on return | `observe_window_activation` wiring in `Shell::new`; `reseed_folder_size_passes` |
| Subtotals, reuse, exactness under hard links | `recursive_totals_incremental` in [disk_usage_scanner.rs](../../crates/ferail-fs-native/src/disk_usage_scanner.rs); `measure_folder` in [folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs); `composable_folder_sizes_under` in [db.rs](../../crates/ferail-meta/src/db.rs) |
| Background pacing | `WalkPriority`, `background_recursive_workers` in [directory_reader.rs](../../crates/ferail-fs-native/src/directory_reader.rs) |
| Known sizes with the listing | `CachedSizes` in [folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs), called by `run_directory_load_streaming` in [loading.rs](../../crates/ferail-gpui/src/shell/loading.rs) |
| Re-sort under arriving sizes, lead row kept in place | `schedule_resort` in [folder_sizes.rs](../../crates/ferail-gpui/src/folder_sizes.rs); `Shell::rebind_lead_in_tab` in [selection.rs](../../crates/ferail-gpui/src/shell/selection.rs) |
| Hit/miss visibility | `folder-sizes: N cache hit(s), M to walk`, then `walked N, reused R cached subtotal(s), cached C more`, at log level 90 |
| Get Info reuse | `calculate_size` in [entry_info.rs](../../crates/ferail-gpui/src/entry_info.rs) |

## Known gaps / future work

- **Upgrade path to live deep updates.** If liveness ever outweighs the cost,
  the ancestor-invalidation service is the seam a recursive watcher would plug
  into: it would feed the same `invalidate_folder_size_ancestors`, and nothing
  downstream would change.
- **Generalization.** Recursive **item counts** now ride this exact model: the
  same walk that sums a folder's size also counts its files and sub-folders, both
  cached in the `folder_sizes` row (`file_count` / `dir_count`) and rendered in
  the Description column as "N files · M folders" (see
  [MAGIC_DESCRIPTION.md](MAGIC_DESCRIPTION.md)). APFS clone-aware sizing
  ([TODO.md](../../TODO.md)) is the next recursive aggregate and should reuse this
  model (cache keyed by path, mtime + TTL validity, ancestor invalidation on
  mutation) rather than inventing a parallel one.
</content>
</invoke>
