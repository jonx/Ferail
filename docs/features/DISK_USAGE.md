# Disk Usage

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Open work](../../TODO.md)

Walks a directory tree off the UI thread and shows the result as an
interactive squarified treemap. It now docks into the active tab as a
[Tool Result Surface](TOOL_RESULTS.md), while the standalone GPUI window
renderer remains available for pop-out work. Ported in iter-6.0…6.4 from the
Ferail-Win32 predecessor's spec
(`docs/done/DISK_USAGE.md` in the Ferail-Win32 repo); the data model
and layout algorithm are shared verbatim, the worker and visual
control are macOS-native rewrites.

<!-- toc depth=2 -->

- [What is built](#what-is-built)
- [Surface](#surface)
- [Architecture](#architecture)
- [Verification](#verification)
- [Iter-7 polish (shipped)](#iter-7-polish-shipped)
- [Changes since the previous scan](#changes-since-the-previous-scan)
- [Duplicates overlay](#duplicates-overlay)
- [Staying responsive during a scan](#staying-responsive-during-a-scan)
- [Still open](#still-open)

<!-- /toc -->

## What is built

Shipped with follow-ups. The docked Disk Usage result surface, scanner, treemap,
Top-N panel, package handling, category filtering, allocated/apparent size
modes, screenshot path, CLI, native batched APFS enumeration, bounded directory
parallelism and scan-local identity storage all ship. APFS-clone-aware sizing,
the privileged Fast NTFS preview on Windows, richer iCloud download-state
handling, and explicit dock/pop-out state migration are tracked separately:
see [WINDOWS_FAST_NTFS.md](WINDOWS_FAST_NTFS.md) and "Still open" below.

## Surface

- **Open**: `Cmd+Shift+D` (`view.disk_usage`). Opens Disk Usage docked in the
  active tab, rooted at the tab's current directory. The breadcrumb row shows
  the shared result-surface pill and close button, so the docked DU header uses
  a compact "Disk Usage" title instead of repeating the full path.
- **Open in window**: the result-surface header's pop-out button, or the
  `disk_usage.open_in_window` command, opens the same root in the standalone
  Disk Usage window and returns the tab to normal browsing. The same
  `DiskUsageView` entity moves across, so scan progress, zoom, selection, and
  Top-N state are preserved. In a standalone window the header shows the full
  root path because there is no shell breadcrumb around it.
- **Dock in tab**: standalone Disk Usage windows opened from the shell show a
  Dock in Tab button. It docks the same root into the owning shell's active tab
  and closes the window, preserving the same live view state.
- **Refresh**: `[Refresh]` button in the header strip
  (`disk_usage.refresh`). Cancels any in-flight scan and re-walks the
  same root, preserving the descend-packages setting.
- **Zoom in**: takes a folder as the base of the map. A double click on
  the folder, `Enter` or the toolbar button on the selected one, or Zoom In
  in the context menu. Every folder zooms, the ones at the deepest drawn
  level and the ones too small to show their content included. The map's
  full depth is spent below the new base, which is how detail beyond the
  fourth level is reached.
- **Zoom out**: `Backspace` (`disk_usage.zoom_out`) or the Up button makes
  the parent of the base the base, and selects the folder just left.
- **Base path**: the header names the scan root, then every folder down to
  the base, with the base's size. Each folder above the base is a button
  that makes it the base again.
- **Zooming never rescans.** The map is laid out again from the tree in
  memory (`zoom_path`, the chain of folders from the root to the base). A
  scan still running keeps filling every folder, in view or not, so going
  in and coming back out loses nothing. Only Refresh, or a scan of another
  root, reads the disk again.
- **Top-N panel**: toggleable via `disk_usage.toggle_topn`. Shows the
  50 largest individual files under the base, the whole scanned tree when
  not zoomed, sorted by size descending. Selection-synced with the treemap; when a listed file lies
  below the treemap's current drawing depth, its nearest visible ancestor is
  highlighted so the click never produces an invisible selection.
- **Filter in place**: the normal toolbar filter keeps Disk Usage open and
  applies the same free-text, extension, kind, size and modified-date
  expression language as a file-list filter. Predicates the compact DU scan
  does not collect (`created:` and `locked:`) honestly match nothing rather
  than guessing. Pressing Enter does not replace the treemap with a Search
  result. By default the complete map remains visible and non-matches are
  dimmed; the list icon switches to a results-only projection that redraws the
  map and Top-N panel from matching files. Projection is debounced, cancellable
  and built on a background executor from a stable scan snapshot. It also works
  before scanning finishes: the bounded fact queue pauses mutation briefly
  while the snapshot is read, then resumes the same scan. During debounce the
  full map stays visible with current non-matches dimmed; the surface never
  blanks and filtering never launches a replacement scan.
- **Descend into packages**: `disk_usage.toggle_packages`. By default
  `.app`, `.bundle`, `.framework`, `.plugin`, `.kext`, `.xcodeproj`
  are treated as opaque leaves, matching Finder. Toggling re-scans.
- **Right-click a rect** (shipped): the file-list verbs on the resolved
  selection: Open, Open in New Tab for a single item (a file opens its
  containing folder and is selected), Show in Enclosing Folder (a new tab on
  the lead item's folder, with every selected item of that folder selected),
  Reveal in Finder,
  Get Info (when opened from a
  shell), Copy (real file URLs), Copy Path(s), an **Export as HTML**
  submenu (Copy/Save This Folder for a single folder target,
  Copy/Save Whole View), Zoom In/Out, Move to Trash. Finder targeting
  rule: right-clicking a rect outside the selection retargets to just
  it; right-clicking a member acts on the whole set. A successful
  trash re-scans the root (honest totals) and reloads any shell tabs
  showing the affected directories.
- **Right-click a Top-N row**: Open, Open in New Tab, Show in Enclosing
  Folder, Reveal, Get Info, Copy, Copy Path(s) and Move to Trash, with the
  same targeting rule. Each row carries its own menu: unlike the treemap's
  tiles, the rows have no overlay above them. A double-click opens the file.
- **Right-click the background**: Zoom Out, plus Copy/Save View as
  HTML for the whole current focus.
- **One menu layer by design**: rects record themselves as the target
  on right-mouse-down and the treemap's single context menu routes on
  it, per-rect ContextMenu layers stacked (their overlay hitboxes
  paint above the rects and don't stop propagation), opening two
  colliding menus and wiping the selection.
- **HTML export** (shipped): `ferail_disk_usage::treemap_html_*`
  renders the same tree through the same layout pipeline into
  self-contained HTML (inline styles, no JS): "Copy as HTML" puts a
  paste-anywhere `<figure>` fragment on the clipboard; "Save as
  HTML…" writes a standalone page to `~/Downloads` and reveals it.
  The category palette is canonical in that crate
  (`category_color_rgba`), shared by the GPUI view, so window and
  export can't drift.
- **Nested labels share layout geometry**: containers that actually place
  descendants reserve a one-line label strip first. `TreemapRect` carries
  both that exact height and whether children were placed, so GPUI and HTML
  clip the parent name to the same strip; translucent child fills never reveal
  text painted underneath them.

Selection (shipped): plain click replaces, `Cmd+Click` toggles; the
footer shows the single item's name+size or "N selected · total". A
selected tile carries a 2px border. Two selections that border cannot show
are outlined again above every tile (`selection_outline`): a folder that
draws its children, whose own border the children cover, and a tile
thinner than 10px, which gets a ring widened to that size. The outlines
have no hitbox.
Clicking a Top-N row selects the matching file in the treemap, and
vice versa. Keyboard (shipped, `DiskUsage` context, claimed by clicking
the treemap): `Enter` zooms into the selected folder, `Backspace` zooms
out, `Escape` clears the selection (and a second Escape with no selection
closes the DU surface), and `Cmd+C` / `Cmd+I` /
`Cmd+Backspace` mirror Copy / Get Info / Move to Trash on the treemap
selection. (User-remappable command ids for these are a follow-up:
the `disk_usage.*` ids in keymap.rs are still placeholders.)

## Architecture

```
+---------------- worker pool (scan_disk_usage) ---------------------+
| native batched reads; bounded parallel folders on local APFS       |
| coordinator owns policy/facts; cancellable; bounded result batches |
+--------------------------------------------------------------------+
                       |
                       | Arc<Mutex<VecDeque<ScanMsg>>>
                       v
+---------------- DiskUsageView entity (main thread) ---------------+
|  bounded queue drain from worker messages                         |
|  generation gate drops stale events                               |
|  apply_facts -> debounced rebuild of layout cache + Top-N         |
|  render(host bounds):                                             |
|    header (path/total/status/refresh) | volume row (free/used/bar) |
|    treemap pane (squarified, hover/selection)                     |
|    Top-N pane                                                     |
+-------------------------------------------------------------------+
```

### Crates

| Crate | Responsibility |
|---|---|
| `ferail-disk-usage` | Pure data model + squarified treemap. No I/O, no platform deps. Houses `DiskUsageTree`, `DiskUsageNode`, `DiskUsageLayoutNode`, `DiskUsageFact`, `compute_treemap`, `hit_test`, `build_layout_node`, `FileCategory`. |
| `ferail-fs-native` | `NativeFs::scan_disk_usage` worker plus the shared native directory reader. macOS uses `getattrlistbulk`; other filesystems/platforms safely fall back to `read_dir` and cached `DirEntry` metadata. A bounded coordinator parallelizes local, non-removable APFS directory reads and keeps all descent policy and fact creation on one thread. |
| `ferail-gpui` | `disk_usage.rs`: the Disk Usage view: squarified treemap + top-list views, hover/selection state, and worker orchestration, all as GPUI elements. |

### Data flow

1. `Cmd+Shift+D` → `Shell::on_open_disk_usage` creates a `DiskUsageView`
   entity and stores it in `Tab::tool_result`.
2. Worker emits `DiskUsageFact`s into the view's bounded queue. The foreground
   drain task applies a limited number of messages per tick so the UI keeps
   breathing.
3. Each batch is applied to `DiskUsageTree`. Layout is rebuilt at most
   every 80 ms (`DU_LAYOUT_DEBOUNCE_MS`) until the scan completes; the
   `mark_complete` path forces one final rebuild so the last batch's
   facts reach the screen.
4. Layout is re-laid (and the Top-N heap re-sorted) on bounds change,
   zoom-in/out, or tree epoch advance. The bounds are those of the
   treemap's cell, measured on prepaint (`treemap_slot`): the header wraps
   and gains a line with the window width and the active mode, so the map
   takes the space the layout really leaves it and ends where the legend
   begins. Only the first frame works from an estimate. A results-only filter builds a
   cancellable projection off-thread and swaps only the latest generation into
   the view. Hover/selection do not recompute layout, only repaint with
   different overlays.

### What a map can show

A map has only so many pixels, and a tree of millions of nodes has far more
detail than that. Three rules keep the work in step with what is visible:

- **Detail floor.** A tile thinner than 3px (`SCREEN_MIN_TILE_SIDE`) is not
  drawn: with a 1px border on each side nothing of it shows. Its room stays
  the parent's fill. `LayoutDetail::for_screen` applies the same floor when
  the layout tree is collected, so the nodes that could not be drawn are
  never gathered or sorted; sizes stay exact at every level. The pruned
  tree lays out to the same tiles as the whole one. HTML export uses the
  exact map (`compute_treemap`).
- **No repaint without a change.** While a scan streams, each layout
  refresh is compared with the one on screen (`map_signature`: which tile,
  where to the pixel, and the size text of the tiles large enough to print
  one). When nothing moved by a pixel, the frame on screen is kept. The
  largest-files list is compared the same way.
- **Counters paced by frame cost.** The repaints that only move the scan's
  counters are spaced at ten times what the last frame cost
  (`progress_repaint_interval`), between 200 ms and 2 s, so drawing takes at
  most a tenth of the UI thread however many tiles the map holds.

On a 2.9 million file tree at 1400x900 this takes the map from 7.196 tiles
to 2.478, and a layout refresh from 116.021 collected nodes to the few
thousand that reach the screen.

### Worker contract

The GPUI surface calls `NativeFs::scan_disk_usage_local(root, batch_size,
cancel, descend_packages, id_base, on_batch, on_progress)`. The public
`scan_disk_usage` compatibility entry point has the same scan semantics but
uses process-global identities.

- The shared coordinator owns a bounded directory queue. On local internal
  APFS it uses up to eight I/O workers; removable, network, unknown and
  non-APFS volumes stay serial. Workers return batches of at most 256 entries
  and never mutate the tree or invoke UI callbacks. Each worker reuses one
  native 256 KiB query buffer across directories instead of allocating and
  zeroing one buffer for every folder.
- macOS requests name, kind, sizes, times, flags, file id, link count and mount
  status together via `getattrlistbulk`. A missing attribute or unsupported
  filesystem falls back safely; the normal path does not issue one `stat` per
  file. Symlinks are never followed and count as zero-byte leaves.
- Per-subdirectory read failures are absorbed and emit
  `ContainerScanCompleted` for the bad dir so the UI doesn't hang in
  "Scanning" forever. The final summary states how many folders were skipped.
  The top-level open failure is the only thing that returns an error.
- macOS package directories (`.app`, `.bundle`, `.framework`,
  `.plugin`, `.kext`, `.xcodeproj`) are emitted as `NodeKind::File`
  leaves when `descend_packages` is `false`; the scanner walks inside
  them to compute a Finder-style rolled-up total without exposing inner
  children in the treemap. That hidden rollup now uses the same native bulk
  records rather than returning to `read_dir` plus one metadata query per item.
- The shared recursive folder-size/Description worker uses the same bulk reader
  and bounded APFS parallelism. Hot per-row policy also caches the iCloud root
  once per scan and avoids case-folding allocations for ordinary lowercase
  extensions.
- Apparent size (`metadata.len()`) and allocated size
  (`MetadataExt::blocks() * 512`) are both stored. APFS-clone-aware
  deduplication remains deferred (see Still open).
- IDs generated for the interactive surface live in a reserved scan-local
  namespace. The view stores only one parent id per node and reconstructs a
  path on an explicit action. Closing or refreshing Disk Usage drops that
  arena and its tree; millions of scan paths are not retained by NativeFs's
  process-lifetime navigation map.

### macOS access

Full Disk Access is about **coverage**, not speed. Native batched reading works
without it. If a scan actually encounters TCC-protected folders, the result is
kept as an explicit partial scan: the skipped count is shown in warning colour
and an action opens the Full Disk Access pane. The same optional action lives
under Settings › Performance › Disk Usage access. Ferail copies its app path
for the system picker and asks the user to relaunch after granting access; it
does not claim to detect the setting reliably.

Starting Disk Usage on a subdirectory scans only that subtree. Starting at a
volume root scans that volume while retaining the existing `du -x` boundary
rule and macOS firmlink exceptions.

## Verification

The same `paint_du` runs in the live window and the headless
screenshot path (see `screenshot::run_disk_usage`), so visuals stay in
lockstep by construction.

```sh
# Live GUI:
cargo run --bin Ferail
#   then press Cmd+Shift+D

# Headless PNG via main bin:
cargo run --bin Ferail -- \
  --screenshot /tmp/du.png \
  --disk-usage ~/Source/Ferail \
  --width 1400 --height 900 --theme dark

# Standalone CLI (also produces PNG via --png):
cargo run --bin disk_usage_cli -- ~/Source/Ferail --png /tmp/cli.png
```

Tests: `cargo test -p ferail-disk-usage` (model, aggregate, layout,
hit-test) and `cargo test -p ferail-fs-native` (scanner integration
against a temp-dir fixture, with permission and cancellation cases).

## Iter-7 polish (shipped)

- **Bundle rolled-up size**: when `descend_packages=false` the
  scanner walks inside `.app`/`.framework`/etc. to compute a
  Finder-style total instead of reporting the inode-stat size.
- **Allocated vs apparent size** (`SizeMode::{Apparent, Allocated}`,
  allocated by default; see [SIZES.md](SIZES.md))
 : `MetadataExt::blocks() * 512` is read at scan time and stored on
  every `DiskUsageNode`. Toggle via View → Size: Apparent / Allocated;
  re-aggregation is cheap.
- **Age-heatmap coloring** (`TreemapColoring::AgeHeat`): leaves are
  tinted on a cool→warm gradient by `mtime`. Two-year-old files land
  deep in the warm zone.
- **Category legend chips**: click "Image"/"Video"/etc. above the
  treemap to dim everything else. Click again or "All" to clear. The toolbar
  projection toggle can instead remove non-matching tiles from the layout.
- **Top-N panel polish**: scrollable, click-to-sort by Size / Name /
  Age, with the parent folder as a subtitle row.
- **iCloud cloud glyph**: files under
  `~/Library/Mobile Documents/` get a ☁ overlay in the top-right of
  their cells. Coarse path-prefix detection; doesn't yet
  distinguish downloaded vs placeholder.
- **Right-click on multi-selection**: when the click target is part
  of the existing selection, the menu acts on the whole set
  ("Move 3 Items to Trash", "Reveal 3 in Finder", "Copy 3 Paths").
- **Docked host sizing**: the GPUI view measures its host element so the
  treemap fits either the active tab or a standalone window.
- **Cmd+R refresh**: refreshes the active DU view when focus is inside it.
- **Menu checkmarks**: toggle states for Top-N / packages /
  follow-navigation / coloring / size-mode reflect live values.
- **Refresh button** has hover + pressed visual states matching the
  main window's button styling.
- **DU toast surface**: Move-to-Trash failures surface through the GPUI
  notification layer instead of only stderr.

## Changes since the previous scan

The calendar toggle recolours the treemap by how each folder's size differs
from the previous completed scan of the same root: grew is orange, shrank is
blue, new is purple, unchanged and "no earlier size" are grey, with intensity
scaled to the size of the change. A file takes its folder's colour; in a
folder that grew, files modified since the previous scan carry the full tone.
The header line gives the net change and the total held by folders that were
deleted, which have no rectangle in a map of the present. The side panel lists
the folders that carry the largest changes.

- **Summary.** When a scan completes, `ferail_disk_usage::history` builds a
  summary: every folder holding at least 0,1 % of the root, plus the direct
  subfolders of those, capped at 10.000 rows. A folder too small to be
  recorded compares as "no earlier size", never as new.
- **Store.** The `du_history` table of the metadata DB keeps the latest two
  summaries per root. It follows the folder-size rules of
  [PRIVACY_SETTINGS.md](PRIVACY_SETTINGS.md): memory-only under Remember
  nothing, never written for an excluded folder, purged when an exclusion is
  added, aged out by retention, and cleared with the file and folder caches.
- **Threads.** Loading, comparing and saving run on the background executor
  when the scan finishes. The toggle is disabled, with the reason in its
  tooltip, when there is no earlier summary or the scan did not finish.

## Duplicates overlay

The Show duplicates toggle hatches every file that has an exact copy elsewhere
in the scanned tree and shows the reclaimable total in the header. Clicking a
hatched file selects all of its copies; the side panel lists the duplicate
groups, most reclaimable first, with the folder of each copy.

The search starts when the toggle is turned on and runs as a cancellable
background task. `ferail_fs_native::find_duplicates_among` takes the files the
scan already knows, groups them by size without touching the disk, and runs
the duplicate finder's own hashing stages, hash cache, and hard-link, APFS
clone, package and cloud-placeholder rules on the files that share a size, so
"reclaimable" means the same thing here as in
[Find Duplicates](DUPLICATES.md).

## Staying responsive during a scan

- The drain loop ticks every 8 ms and applies scan messages for at most 4 ms
  per tick.
- The window repaints when the layout or the largest-files list changed, and
  otherwise at most every 200 ms for the counters.
- The unfiltered largest-files list is maintained as files arrive; only a
  filtered list walks the tree, throttled.
- A rescan reserves table space for the previous scan's node count.
- `FERAIL_DU_PROFILE=1` prints per-tick and per-frame timings to stderr.

Measured on an M-series Mac, scanning 1,8 million nodes: 11 s in the app
against 130 s before these rules, and 1,5 s of UI-thread drawing against 35 s.
Each frame still draws about 3.000 interactive tiles; see "Still open".

## Still open

- **One canvas for the treemap.** A frame costs tens of milliseconds because
  every tile is its own interactive element. Painting the map as a single
  canvas with its own hit-testing is the remaining responsiveness lever.

- **APFS clone-aware sizing**: apparent and allocated sizes both
  double-count blocks shared by clones. Genuine deduped on-disk
  total needs `fcntl(F_LOG2PHYS_EXT)` per extent, plus a global
  set of `(device, physical_block, length)` tuples to find
  overlaps. Cost: ~one syscall per file plus a substantial heap.
  Sketch:

  ```rust
  // Per file, on macOS:
  // 1. open(path) read-only
  // 2. fcntl(fd, F_LOG2PHYS_EXT, &log2phys) in a loop incrementing
  //    log2phys.l2p_devoffset until it returns -1 / no more extents
  // 3. for each extent: insert (st_dev, l2p_devoffset, length) into
  //    a per-volume IntervalSet; union overlaps
  // 4. on scan completion: per volume, sum the union's unique bytes
  ```

  Until this lands, the **Allocated** size mode is the closest
  available proxy: it doesn't dedupe but does reflect real block
  occupancy.

- **iCloud download status**: the cloud glyph is currently
  path-prefix only. A future iter can read NSURL's
  `ubiquitousItemDownloadingStatusKey` per file to distinguish
  `Downloaded` / `NotDownloaded` / `Current` and use a different
  glyph or color tint.
