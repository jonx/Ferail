# Context Menu

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Open work](../../TODO.md)

Ferail-Win32 used Win32 shell context menus and prewarming to avoid the first
right-click feeling stuck. Ferail rebuilds the same outcome with Mac-native
building blocks. macOS does not expose Finder's actual menu through any public
API, so we compose a faithful equivalent from `NSWorkspace`,
`NSSharingServicePicker`, `URLTagNamesKey`, and `qlmanage` / `ditto`.

<!-- toc depth=2 -->

- [Surfaces Covered](#surfaces-covered)
- [Architecture](#architecture)
- [Multi-Selection](#multi-selection)
- [Tags](#tags)
- [Open Terminal Here](#open-terminal-here)
- [Prewarm Rule](#prewarm-rule)
- [Customizing Which Entries Appear](#customizing-which-entries-appear)
- [Windows Native Menu](#windows-native-menu)
- [Open Work](#open-work)

<!-- /toc -->

## Surfaces Covered

- File tree (sidebar): Open in New Tab, Get Info (volume rows open with
  `InfoTarget::Volume` so the header names the volume), Reveal in Finder,
  Copy Path, Open Terminal Here, Add / Remove from Favorites, New Folder
  Here, Eject and What's Blocking Eject? (removable volume rows only; the
  latter additionally gated on `lock_diagnostics_available()`: Windows-only
  today, see `shell/lock_info.rs`).
- List pane (per-row): full Finder-equivalent: Open, Open in New Tab
  (folders/files), Show Contents (packages), Edit in TextEdit/Notepad/Text Editor (one file), Open With submenu,
  Reveal in Finder, Get Info, Quick Look, Rename, Duplicate, Make Alias,
  Compress (submenu: ZIP / 7-Zip / TAR ▸ Gzip·Bzip2·XZ·Uncompressed),
  Extract (archive rows only; submenu: Extract Here / Extract to "name" / Extract To…; see [Archives](ARCHIVES.md#extraction)),
  Copy Path, Open Terminal Here (folders), What's Locking This? (platforms
  with `lock_diagnostics_available()`: Windows-only today; a Restart-Manager
  dialog naming the processes holding the selection open, with force-close
  buttons: `shell/lock_info.rs`), Add to Stash (Remove from Stash in the [Stash](STASH.md) listing), Tags row
  (7 colours), Move to Trash.
- List pane (background): right-click on empty space: below the last row,
  or anywhere in an empty folder: targets the *folder being browsed*,
  never the selection: New Folder, Paste, Select All, Get Info, Reveal in
  Finder, Copy Path, Open Terminal Here, Add Folder to Favorites, Refresh.
  Region is decided in the mouse capture phase (`TableState`'s
  `right_clicked_background`): every right-click starts as background, a
  row's bubble handler claims it, the header un-flags it. The folder verbs
  ride the `context_target` actions; `TableEvent::RightClickedBackground`
  (emitted at menu-build time) is what stages the current directory there.
  An earlier attempt hung a `.context_menu` on the file-pane wrapper and
  ate the row menus' clicks: this one lives inside the same
  `PlatformContextMenu` wrapper the rows use, so the two can't fight.
- Disk-usage treemap: Open, Reveal, Copy Path, Quick Look, Zoom into,
  Move to Trash. Multi-selection-aware.

## Architecture

The **file row** (which also serves the icon grid) and the **file background**
menus are built as data first: `file_list.rs` assembles a
[`MenuPlan`](../../crates/ferail-gpui/src/menu_plan.rs) of `PlanItem::Action` /
`Submenu` / `Separator` entries, each carrying a stable `CommandId`, and
`plan.render(menu)` turns it into a `gpui_component::menu::PopupMenu` at the
end. Which entries go into the plan is still decided inline by `Availability`
rules over the resolved target set (see
[Command availability over a group](#command-availability-over-a-group-gpui),
computed once per open by `resolve_menu_targets_with_mode`). Choosing an entry
dispatches a `gpui::Action` through the window's normal dispatch path, anchored
to the Shell's focus handle so keyboard-shortcut hints resolve on the first
frame.

Two things live in the render step rather than at the call sites:

- **Separator hygiene.** Groups empty out as `Availability` hides their
  entries, leaving the separators that framed them behind. `tidy` drops
  leading and trailing separators and collapses runs to one, in a single pass
  over the finished list. As bookkeeping at each `if` this would be unreadable
  and untestable; as a list rule it is four lines and has its own tests.
- **Duplicate-id detection**, as a debug assertion. A repeated id is not
  cosmetic: it would make one preference govern two different entries.
- **The command-to-type filter.** A row menu is planned `for_targets` the
  types of what was right-clicked, and entries the
  [type table](#commands-and-the-types-they-handle) says do not handle them
  are dropped before the user's preferences apply.

Submenus (Compress, Extract, Open With, Tags) stay where they are built,
because gpui-component builds a nested `PopupMenu` through its own `build`,
which needs a `Window`. The plan decides only whether the submenu appears and
under which id.

### Entry ids

[`menu_plan::ids`](../../crates/ferail-gpui/src/menu_plan/ids.rs) is the table.
An entry that is a catalogue command reuses the catalogue's id, so
`file.rename` means the same thing in the menu, the palette and the shortcuts
page. An entry that exists only as a menu item mints one in the same namespace
and says why, because giving it a `CommandSpec` would put it in the Cmd+K
palette where it would sit disabled: most of them need a right-clicked target
to mean anything. A test pins that split, so an id that is neither a catalogue
command nor a declared menu-only entry (a typo, most likely) fails the build's
tests instead of silently becoming a third kind of id.

A trash folder gets **its own two surfaces** rather than a variant of these:
`TrashRow` and `TrashBackground`. A deleted item answers to a different set of
verbs, most of the file menu is meaningless on it, and the two that matter
(**Put Back**, **Empty Trash**) exist nowhere else. Separate surfaces also mean
a user's preferences for the two cannot collide. Membership is a lexical test
(`ferail_fs_native::is_in_trash`), flagged on the listing when a load starts,
so nothing touches the disk while a menu is being built. See
[FILE_OPS.md](FILE_OPS.md#inside-the-trash) for Put Back and what it can and
cannot restore.

The remaining eight surfaces (breadcrumb, the three sidebar sections, browse
tree, disk-usage treemap, table header, duplicates panel) are still imperative
chains. They convert the same way, one at a time, whenever their customization
is wanted.

> **Historical note.** This section once described a `MenuPlan` of
> `MenuPlanItem::Action` / `Separator` / `Submenu` entries carrying a
> `CommandId`, rendered by `ferail_shell_mac::show_context_menu` into an
> `NSMenu`. That was the pre-GPUI Cocoa app, and the port to gpui-component's
> builder chains dropped the shape entirely; the description outlived the code
> by a long way. The plan type above deliberately **restores** it, minus the
> `NSMenu` renderer and the `CommandPayload` (payload-carrying entries, tag
> colours and Open With slots, live inside submenus built at their own sites).

## Multi-Selection

The list pane respects the per-tab selection set. Right-clicking an
already-selected row keeps the multi-set; right-clicking elsewhere
collapses the selection to that row. Action titles update to "Reveal N in
Finder", "Compress N Items", etc. Rename is single-target only (matching
Finder).

### Command availability over a group (GPUI)

A context command's *visibility* and its *execution* must agree on which
files they target, otherwise a command can be shown for a file it won't
touch, or hidden for one it would (the Clear-Quarantine-on-a-mixed-pair
bug). The GPUI shell guarantees this by resolving the target set **once**,
from a single place, and reusing it for both:

- `Shell::resolve_targets(context_row, …)` resolves the **dispatch** set:
  `context_row` (right-click on an unselected row) → the whole visible
  selection → the lead row. `action_entries_visible_order` consumes
  `context_row` for one-shot dispatch.
- `file_list::resolve_menu_targets(entries, selected, row_ix)` resolves the
  **menu** set, and must agree with it row for row: clicked row inside the
  selection → the whole set; outside → that row alone (because the click
  collapses the selection onto it). It returns the `MenuTargets` snapshot
  the menu gates on: `Vec<TargetCap>` capability caps + a single `anchor`
 : projected from the already-loaded `FileEntry`s, so it stays cache-only.
- It runs **when the menu builds**, from the delegate's own mirrored
  selection, not from a snapshot staged ahead of time. That is not a style
  choice: gpui-component builds the menu inside a `window.defer` callback
  queued from its mouse-down listener, and that listener is registered
  *after* the row's (so it runs first in the bubble phase). The deferred
  build therefore lands **before** the table's `RightClickedRow` event ever
  reaches the Shell. Anything the Shell stages from that event is one
  right-click late, which is exactly what made the first menu after a
  folder load silently drop every gated command (Rename, Copy Path,
  Extract, Open as Archive, Open With) until you right-clicked a second
  time. Both right-click sites (list rows and the icons grid) go through
  the same delegate builder, so both get the fix.
  `--context-menu-row N` (docs/features/SCREENSHOTS.md) captures the
  first-right-click case headlessly.

#### Content that can't be fetched on the UI thread

Some menu content, "Open With" candidates, most obviously, comes from a
blocking shell query that the [Prime Directive](../ARCHITECTURE.md#prime-directive)
forbids on the UI thread, and the menu builder is synchronous. The rule is:

- The builder reads **only caches** (`open_with_warm`, the per-row caps). On a
  miss it creates an Open-With submenu with a disabled loading row and kicks
  the off-thread fetch.
- When that fetch reports back, it updates the delegate cache and calls
  `PopupMenu::rebuild` on that retained submenu entity. The root menu, its
  focus and its highlighted item are untouched (see
  [GPUI-UPSTREAM.md §4b](../GPUI-UPSTREAM.md)).

So warming is a latency optimisation and nothing more: a cold right-click
shows the same menu a warm one does, a beat later. Never gate a command's
*existence* on a cache being populated: gate it on the caps, which are
projected from rows already in memory.

#### Three command archetypes

Every command is classified by how it behaves across a multi-selection:

1. **Batch**: one operation over the whole set (Compress → one archive,
   Extract → one op per selected archive, Move to Trash → one batch op,
   Tags → applied to all). Always shown; a large count is the point, so it
   is never guarded.
2. **FanOut**: invoked once per file (Open, Quick Look, Reveal in Finder,
   Get Info, Duplicate, Make Alias). Always shown, but the handler iterates
   over the resolved set. Open in New Tab fans out too, but is *also*
   anchor-gated (below): a tab is a folder view, so it only exists for a
   folder anchor and its handler drops file targets from the set.
3. **SingleOnly**: meaningful only for one file (Copy Path, Rename, Open
   With). Hidden once more than one row is targeted.

Plus **capability / anchor** rules that don't fit a count (Clear
Quarantine = any target quarantined; Open in New Tab = anchor is a
folder). Which *kinds* of file a command applies to is not an
`Availability` rule: it is the type table below.

Visibility is expressed with the `Availability` type and evaluated against
the resolved `MenuTargets`:

```rust
enum Availability {
    SingleOnly,                     // hide once >1 target
    When(fn(&MenuTargets) -> bool), // capability / anchor callback
}
```

Batch and FanOut need no rule: they're added unconditionally and differ
only in how the *handler* treats the group. `SingleOnly` gates on
`MenuTargets::is_single()`; `When` is the per-command callback the menu
asked for. Clear Quarantine is `When(avail_any_quarantined)`, matching
`Shell::on_clear_quarantine`, which strips the Mark-of-the-Web from the
quarantined subset and recursively beneath a directory anchor, so
right-clicking the clean file in a mixed selection
still offers it.

To gate a new command, pick `SingleOnly` or write a `When` closure; to
gate on a new per-file capability, add a field to `TargetCap` (projected
from the cached `FileEntry`: no I/O) and read it through `any`/`all`.
Caps are cache-only, honouring the prime directive.

#### Commands and the types they handle

A surface says what a menu can ever contain; the type table,
[`menu_plan::types`](../../crates/ferail-gpui/src/menu_plan/types.rs), narrows
it to what applies to the rows that were right-clicked. Each command names
the target types it handles; a command the table does not name handles every
type.

Every row has one `TargetType`, decided from the kind, name and cached
content description it already carries (the signals the list uses for its
icon), so classifying needs no I/O:

| Type | What it is |
| --- | --- |
| Folder | a directory |
| Package | a directory macOS shows as one item: `.app`, `.pkg`, `.rtfd`, `.photoslibrary`, … (`ferail_core::packages`) |
| Archive | a file Ferail can browse and extract, by its name |
| ChecksumManifest | a checksum list |
| Image, Video, Audio, Document, Code, DiskImage, Executable | from the same classification as the file icon |
| Other | everything else |

A rule looks either at the **anchor** (the right-clicked row, for commands
that act on one item) or at **any** target (for commands that act on the
matching subset of a selection):

| Command | Scope | Handles |
| --- | --- | --- |
| Show Contents | anchor | Package |
| Edit, Edit in TextEdit | anchor | any file except Image, Video, Audio, Archive, DiskImage, Executable |
| Edit Image | anchor | Image |
| Slideshow from Here, Generate SHA-256 | anchor | any file |
| Verify Checksums | anchor | ChecksumManifest |
| Open Terminal Here, Add to Favorites | anchor | Folder, Package |
| Extract | any | Archive |
| Convert Archive | anchor | Archive |
| Open as Archive | anchor | any file except Archive |

Open as Archive steps aside for a recognised archive, which Open already
browses in the workbench; it stays for every other file because a `.docx`, a `.jar` or an
extensionless download may still be a ZIP underneath. A selection too large
to classify while the menu opens counts as holding every type, which can only
offer a subset command, never hide one.

To make a command type-aware, add a row to `RULES`; to add a type, extend
`TargetType` and `target_type`. Counts (`SingleOnly`) stay at the call site:
they are about how many rows are targeted, not what they are.

#### Packages

On macOS a package opens as a whole: double-click or Enter launches the app,
runs the installer, opens the document, as Finder does. **Show Contents**
(Option+Enter) navigates into it as the folder it is on disk. On other
platforms the same directories are ordinary folders.

Archives go the other way: Open (double-click, Enter) browses a recognised
archive in the workbench instead of handing it to the system, whose default
app would extract it silently next to itself. **Open With** is the way to
give an archive to another app. Opening several archives at once gives each
its own tab.

#### Fan-out confirmation

A FanOut command that spawns a *separate foreground artifact per file*: a
tab, a Get Info window, an app launch, a Finder reveal: routes through
`Shell::confirm_fanout`. Below the threshold (10) it runs immediately;
at or above it, a confirmation dialog asks first so a stray 200-row
selection can't silently open 200 windows. Power users can still proceed.
Batch commands that collapse to one operation (Compress, Trash, Tags) and
single-window FanOut (Quick Look opens one HUD for all paths) never
confirm. Guarded today: Open, Open in New Tab, Get Info, Reveal in Finder.

A FanOut that opens its own OS windows (Get Info) cascades them along a
spiral instead of stacking on the centred spot: see `crate::window_cascade`.
The slot is an Archimedean spiral (`r ∝ √slot`, `θ ∝ √slot`, equal
arc-length steps) around the display centre, clamped to stay on-screen so a
large batch is still grabbable. Each window holds a slot guard that frees
its slot on close, so closing them all re-centres the next one. The module
is window-kind-agnostic, any future multi-window surface can reuse it with
its own slot counter.

## Tags

The submenu lists the seven canonical colour tags and describes the whole
target of the click: the selection when the clicked row belongs to it, the
clicked row otherwise. The states come from the listing's row-parallel
`tags` cache (`file_list::tag_group_states`), never from the disk:

Each row is the tag's colour as a swatch followed by its name
(`file_list::tag_menu_row`), led by a state mark:

| State over the target | Menu row | A click |
| --- | --- | --- |
| Every item carries the tag | checkmark | removes it from all |
| Some items carry it | dash, label *Red (some items)* | adds it to the rest |
| No item carries it | no mark | adds it to all |

A click therefore always leaves the target in one state
(`shell::file_ops::apply_tag_to_group`, on a worker, which reads each
file's tags and rewrites only the files that change). Past 100.000 listed
rows the states describe the clicked row alone, so the menu opens without
a pass over the listing. Tags round-trip with Finder.

## Open Terminal Here

Folder-anchor command on both surfaces, configurable in **Settings →
Files → Terminal** and resolved at click time by
`feature_settings::TerminalConfig` → `ferail_core::terminal::TerminalSpec`
→ `platform_shell::open_terminal_with` (settings read + process spawn on
a worker):

- **Terminal application**: blank uses the platform default
  (Terminal.app / `wt.exe`, falling back to `cmd.exe` / the Linux
  `$TERMINAL`-then-probe chain). Accepts an app name or `.app` bundle
  (macOS, launched via `open -a`), a program path, or a `PATH` command.
- **Arguments**: one params string, split shell-style (double quotes
  group); `{dir}` expands per-token to the target folder. Without
  `{dir}` the child instead inherits the folder as its working
  directory.
- **Launch mode**: Standard, or Administrator: `ShellExecuteExW`
  verb `runas` (UAC) on Windows; on macOS and Linux the terminal opens
  into a `sudo -s` root shell (macOS routes app bundles through
  Terminal.app AppleScript `do script`, which needs the one-time
  Automation consent; CLI terminals get their exec flag, `-e`, `--`,
  `wezterm start --`, `-x`: from `ferail_core::terminal::exec_prefix_for`).

## Prewarm Rule

The plan is built from cached app state at right-click time; no I/O on
hover. Open With's Launch Services query, once the last synchronous
Cocoa call on this path, now pre-warms off the UI thread on
selection-lead change (`spawn_open_with_warm`), and a cache miss shows a
disabled "Open With (loading…)" item that the arriving fetch replaces in
place by rebuilding only the retained submenu. Measured, the query costs a one-time ~5–10 ms
Launch Services bootstrap per process and then ~0.03 ms per call, so the
warm cache is insurance against cold bundles on slow volumes rather than
a hot-path saving (see [OPEN_WITH.md](OPEN_WITH.md) §3).

## Customizing Which Entries Appear

**Shipped for the two file-pane menus.** Settings ▸ Menus lists every entry the
row menu and the empty-space menu can show, in the order they will show them,
with a switch each; rows are dragged to reorder, and separators are rows too.
The switch half follows the precedent the table header already set for
columns. The eight other surfaces are not
customizable yet: they need the [plan refactor](#architecture) first.

### Storage

One `AppState` key, `menu_hidden`, holding `surface:id,id;surface:id`. The
rules come from `split_persisted_columns`, and each one is a promise to a user
who upgrades, downgrades, or syncs a settings file between machines:

- unknown surfaces and unknown ids are ignored, so a spec written by a newer
  build does not wedge an older one, and an id it does not recognize is kept as
  written rather than dropped, so the preference survives a round trip;
- an entry the spec never names is **visible**, so a command added in a later
  version is never invisible to someone who upgraded;
- junk costs the user their customization, never their menus: an unparseable
  group is skipped and the rest of the spec still applies.

`menu_plan::prefs` owns it. The spec is parsed **once**, at startup and on
change, into a small `Arc`; menu building takes one `Arc` clone and a linear
scan over what is nearly always an empty list. The overwhelmingly common case,
nothing hidden, short-circuits before any of that, so a menu with no
customization is exactly as expensive to open as it was before the feature
existed.

### The floor

`prefs::ALWAYS_VISIBLE` (Open, Get Info) cannot be hidden. Their switches are
shown but disabled rather than omitted, so the settings list still reads as the
whole menu. The rule is enforced when the spec is **parsed**, not only in the
UI, so a hand-edited file cannot do what the UI refuses to; the same principle
keeps the file table's `name` column.

### Safety rules

- **Preference AND availability, never OR.** Turning an entry on does not make
  it appear: `Availability` still decides that. Otherwise the
  shown-for-a-file-it-will-not-touch class of bug the availability machinery
  exists to prevent comes straight back.
- **Never hide everything.** Guaranteed by the floor rather than by a count:
  both menus contain a protected entry, and a test asserts that every protected
  id is actually in a menu, since a floor naming an entry no menu has would
  protect nothing while reading as though it did.
- Hiding an entry never removes a capability. The command keeps its keyboard
  shortcut and stays in the command palette; only this menu stops offering it.

### The settings page

`settings::menus_page` builds one group per surface from
[`menu_plan::inventory`](../../crates/ferail-gpui/src/menu_plan/inventory.rs),
which lists what a surface *can* show, in menu order. That list has to exist
because a plan is built against a live right-click and the settings window has
none. It could drift from the real menus, so it is checked rather than trusted:
`MenuPlan::render` asserts in debug builds that every entry it is about to draw
is in the inventory, which turns "added an entry, forgot the settings list"
into a failure on the first right-click in a dev build.

Labels come from the command catalogue wherever the id is a catalogue command,
so an entry is named the same thing in the menu, the palette and the shortcuts
page. Menu-only ids carry their own label in the inventory, deliberately in a
neutral form: the row menu says "Edit in TextEdit" or "Edit in Notepad", the
settings list says "Edit in the system text editor", because one preference
governs the entry on every platform.

Each group ends with **Add Separator** and **Reset This Menu**, the latter
disabled while that surface matches the built-in menu. One Reset covers both
hiding and order: two buttons would make the user guess which is which.

### Reordering and separators

Rows are dragged into whatever order the user wants, and separators are theirs
to place: each is a row, draggable like any other, with a **Remove**, and
**Add Separator** puts a fresh one at the end of the list.

The hard part was never the dragging. A hidden set is order-free, so nothing
has to be decided about an entry it does not name; an ordered list has to
answer **where a command added in a later version lands for someone who
rearranged the menu a year ago**. Storing the arrangement as a replacement list
makes "at the end" the only possible answer, which buries every new command
under whatever the user happened to leave last.

So the saved arrangement is an override *anchored to the built-in one*.
`layout::merge` reinserts every entry the saved list does not name **after the
built-in entry that precedes it and is present**, wherever that neighbour ended
up. A command added between two others reappears between those two others.
Nothing can vanish either: a test drives the merge over hand-built
arrangements, including reversed and near-empty ones, and asserts every
built-in entry survives.

Two smaller rules fall out of it:

- **Separators become the user's the moment they arrange anything.** Until then
  the arrangement is the built-in one, separators included, which is why
  `inventory` carries them rather than only the menu builder: an editor that
  showed the entries without them would silently drop every group boundary the
  first time anyone moved a row.
- **An id this build does not have is dropped from the rendered menu and kept
  in storage.** A downgrade shows the menu it can, and the arrangement comes
  back intact on the way up.

An arrangement is tidied when it is saved, not only when the menu is drawn, so
the editor cannot show a leading or doubled separator that the real menu would
drop. What the list shows is what the menu will be.

### Still open

- **The eight other surfaces**, each needing its plan conversion first.
- **Per-target enable/disable** (greyed rather than hidden), which needs an
  `enabled` flag on `PlanItem`.
- **Keyboard reordering.** The rows are drag-only today, so the editor is not
  usable without a pointer.

## Windows Native Menu

Windows keeps Ferail's menu as the ordinary, instant right-click path. The
final **More options from Windows…** entry, Shift+right-click, and Shift+F10
explicitly request the native Shell menu. Nothing is prefetched on selection,
hover, navigation, or while constructing Ferail's own menu.

The native implementation is deliberately out of process. A disposable
`ferail-gpui.exe --windows-context-menu-broker` role binds same-parent child
PIDLs, obtains `IContextMenu`, forwards owner-draw and dynamic-submenu messages
through `IContextMenu2/3`, displays `TrackPopupMenuEx`, invokes the selected
offset, and exits. Third-party DLLs therefore never enter the GPUI process. A
private readiness handshake bounds a stuck pre-display provider; once the
native popup is ready it is user-modal and has no timeout. Invocation uses a
Unicode `CMINVOKECOMMANDINFOEX` with `CMIC_MASK_NOASYNC`. The canonical
`properties` verb is the exception: its handler can return before its property
sheet is established, so the broker routes one item through
`SHObjectProperties` and a multi-selection through `SHMultiFileProperties`.
Its tool-window owner sits at the click point rather than off-screen so owned
dialogs cannot inherit an off-screen placement. Shift+right-click is filtered
inside Ferail's live-menu listener as well as routed to the Shell; GPUI window
listeners do not honor element `stop_propagation()` by themselves.

### Shell Namespace Rows (This PC, Recycle Bin)

Rows that have no filesystem identity of their own get the same treatment
through the tab's namespace provider, with two rules worth stating because both
were once wrong.

**Every namespace row offers the native menu.** The capability used to be
granted only to items *without* a filesystem path, which quietly emptied the
Recycle Bin's menu: a recycled item does report a path, so it lost the
capability and right-click produced a popup with nothing in it. The Shell's own
menu is the right menu for any namespace row.

**Restore is Ferail's own entry, above the Shell's.** It is the one thing
people open the Recycle Bin to do, so it does not live two clicks deep under
*More…*. It carries its own capability (`RESTORE`), granted by a provider whose
root is the Recycle Bin; it is never implied by `TRASH_RECOVERABLE`, which is
the opposite direction. The work itself is the Shell's `undelete` verb, invoked
by the same disposable broker with no menu on screen: only the Shell knows
where a recycled item came from, and only it can put it back with the original
name, timestamps and permissions. The verb is resolved against the selection's
real menu offsets rather than passed to `InvokeCommand` as a string, so a
selection that cannot be restored reports a failure instead of doing nothing.
The broker accepts verbs from a fixed list, so the flag cannot turn it into a
general Shell command runner.

**Rows show where the item was deleted from.** Windows keeps this itself: the
bin writes a `$I…` record beside each deleted item holding its original full
path, and the Shell surfaces it as `System.Recycle.DeletedFrom`. The broker
reads that property per item and ships it as `PlatformItem::detail`, which the
row draws as a second, muted column. It is display text and nothing else:
never a `LocationTarget`, never navigated to, never handed to a file
operation, and redacted from `Debug` like the label, because a path names
folders, projects and people.

macOS is the opposite case, and the asymmetry is the platform's, not Ferail's.
There, put-back is a Finder record rather than a filesystem fact: an item
Finder trashed carries no such property, no sidecar and no extended attribute
(verified on a scratch volume), so the Trash is an ordinary folder and Ferail
can only put back what it trashed itself, from its own record
([FILE_OPS.md](FILE_OPS.md#put-back)).

The namespace surface has no provider outside Windows, so it could not be
looked at anywhere else. `--platform-namespace` in the screenshot harness
opens a fixed, obviously-fake Recycle Bin so the rows, the detail column and
their truncation can be captured on any machine. It earned its keep
immediately: the first capture showed every row iconless, from a dead asset
path (`icons/folder.svg`, which does not exist) and an `svg()` that never
received a colour, since it does not inherit the row's.

Ferail-Win32's old selection-change `menu_preload.rs` and interleaved
`shell_pump.rs` were behavioral references only. They are intentionally not
ported: the normal menu never pays the Shell-extension cost.

## Open Work

- Tags row as a single horizontal `setView:` NSMenuItem matching
  Finder's compact swatch strip, instead of seven stacked emoji
  rows. Custom `NSView` with tracking areas and click hit-testing.
- Open With follow-ups: an "Other…" app chooser, user-defined custom
  tools, "Always Open With", and allowing the submenu on a
  multi-selection (the dispatch already handles many files).
  [OPEN_WITH.md](OPEN_WITH.md).
- User-customizable menu entries: shipped for the two file-pane menus, see
  [Customizing Which Entries Appear](#customizing-which-entries-appear) above
  for what is still open (reordering, user-placed separators, the eight other
  surfaces).
- Per-target enable/disable rules (read-only volumes, missing files,
  permission-denied): today an unavailable entry is hidden, never shown
  greyed out. Needs an `enabled` flag on each entry, which the table-driven
  refactor above is the natural place to introduce.
