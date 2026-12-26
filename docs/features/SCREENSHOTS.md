# Headless Screenshots - The Visual Dev Loop

Ferail can render any UI state to a PNG without opening a visible window.
This is how we (human and AI) iterate on the UI: change code, render the exact
state you care about off-screen, open the PNG, repeat. No manual click-paths,
no screen-capture, no "works on my machine" mouse choreography.

The harness lives in [`screenshot.rs`](../../crates/ferail-gpui/src/screenshot.rs).

← Back to [feature notes](README.md) · related: [TESTING_OVERLAYS.md](TESTING_OVERLAYS.md)

<!-- toc depth=2 -->

- [How it works](#how-it-works)
- [Invocation](#invocation)
- [The flag families](#the-flag-families)
- [Complex examples](#complex-examples)
- [Gotchas](#gotchas)

<!-- /toc -->

## How it works

`main.rs` dispatches to the headless path the moment it sees `--screenshot`:

1. A GPUI window is opened with `show: false, focus: false`: it never appears
   on screen, on any platform.
2. The requested view is built (Shell by default, or Settings / Disk Usage /
   Viewer / drag-ghost depending on flags).
3. CLI flags are *applied* to the live entity through the real update paths:
   `navigate`, `select_tab`, `start_duplicate_scan`, `dispatch_keystroke`, etc.
   We drive the actual code, not a mock, so focus/keymap/subscription routing is
   exercised exactly as it is for a real user.
4. A **2500 ms settle timer** runs so async prefetch (magic sniffing, quarantine
   checks, Quick Look thumbnails) can land before the frame is sampled.
5. Private Mode is armed and reaches its protected frame. Every Ferail root is
   replaced by an opaque, non-interactive presentation with session aliases.
6. `Window::render_to_image` captures the framebuffer; the PNG is written and
   the process quits.

Because step 3 runs real code, a screenshot run doubles as a smoke test of the
keybinding and async-scheduling paths: if a keystroke routes to the wrong
focus handle or a scan deadlocks, the render reflects it.

## Invocation

```sh
cargo run --bin ferail-gpui -- --screenshot screenshots/<feature>.png [flags…]
```

Per [CLAUDE.md](../../CLAUDE.md), screenshots go in `screenshots/` (gitignored
scratch). If a committed doc needs to reference an image, copy it into
`docs/images/` instead, or the link breaks on GitHub.

`--help` prints the full, authoritative flag list: the source of truth is
`print_help()` in `screenshot.rs`, not this doc.

`--screenshot` is private by default. Use `--unsafe-real-data` only when a
feature-development capture intentionally needs the underlying prepared view,
and only with repository-owned fixtures or data you have checked for sharing.
That explicit opt-out may expose real names, paths, previews, metadata and
window titles; it must never be added merely to make a personal-folder capture
look more interesting.

## The flag families

- **Frame**: `--width`, `--height`, `--scale`, `--theme light|dark`,
  `--ui-scale`.
- **Navigation**: `--navigate <path>` (repeatable; chaining seeds realistic
  ant-trail visit counts), `--new-tab <path>` (repeatable), `--tab <idx>`,
  `--expand <path>` (unfurl the sidebar tree), `--show-hidden`,
  `--activity-calendar` (shows the [activity calendar](ACTIVITY_CALENDAR.md)
  for this run, whatever the setting says), `--stash <path>` (repeatable;
  the [Stash](STASH.md) of this run, which replaces the saved one and is
  never saved), `--show-stash` (opens the Stash as a click on its row does).
- **Split view**: open one with `--keys 'cmd-alt-s pause'`; an `o` prefix in
  `--click-rows` (`o3`, `o0:2`) aims the click at the pane that does not have
  the focus.
- **Selection & sort**: `--select-row N`, `--select-name <name>`,
  `--select-rows a,b,c` (first = anchor, last = lead), `--sort <col[-desc]>`,
  `--view grid|list`.
- **Search & dupes**: `--filter <text>`, `--search`, `--search-subtree <needle>`,
  `--save-search <name>` (saves that search as a favorite),
  `--open-saved-search <name>` (opens a saved search as a click on its sidebar
  row does), `--find-duplicates`, `--dupe-panel`, `--similar-images`.
  `FERAIL_SEARCH_REFRESH_MS=<n>` shortens a saved search's refresh floor, poll
  and quiet time to `n` ms, so a run that waits with `--keys "pause …"` can
  capture a background refresh.
- **Live input simulation**: `--breadcrumb <text>` (enters Cmd+L edit mode and
  *types* through the completion provider), `--keys "<gpui keystrokes>"`
  (dispatched through the real window key path; `pause` token waits out async UI
  between keys, an `@x,y` token left-clicks a window point of the Shell and
  `@x,y~x,y` presses on the first point and releases on the second, and `focus-shell` hands focus back to the Shell the way closing
  the macOS menu bar does after a menu command opens a dialog; a frame is drawn
  after every token, since the hidden capture window gets none of its own;
  windows other than the Shell, such as `--viewer`, take `--keys` too, plus a
  `right-click` token at the window centre, and a key that closes the window
  ends the run with "window closed by --keys" instead of a capture), `--context-menu-row N` (synthesises a real mouse-move +
  right-click over row N, so the row context menu builds exactly as it does for
  a user: it lives in a mouse-event listener, so no action can open it),
  `--menu-keys <list>` (keystrokes dispatched once that menu is open, such
  as `"down down right"` to walk into a submenu), `--settings-saved` (with
  `--settings`, pins the "Saved" confirmation for the capture),
  `--context-menu-background` (same synthesis aimed at the file-list body's
  midpoint, capturing the empty-space folder menu; point it at an empty
  folder, or one whose rows stop above the midpoint), `--context-menu-at <x,y>`
  (the same right-click at any window point, for a surface with no flag of its
  own, such as a breadcrumb segment; an `@x,y` token in `--menu-keys` then
  left-clicks a point, which is how a menu item is tested with the mouse),
  `--menu-hidden <spec>`
  and `--menu-layout <spec>` (adopt a context-menu customization for this run
  only, in the `surface:id,id` / `surface:token,token` forms the settings file
  uses, `-` being a separator: a capture must neither read nor write the user's
  own preference, and this is how the hidden-entry and arrangement paths get
  exercised against a real menu rather than only in unit tests).
- **Panels & overlays**: `--preview`, `--properties` (Get Info),
  `--properties-keys <list>` (keystrokes sent to the Get Info window once
  its record has landed, such as `f2 pause x enter pause`),
  `--rename`, `--new-folder`, `--shortcuts-help[-filter]`, `--simulate-toast`,
  `--simulate-progress`, `--simulate-task-panel`, `--update-dialog <state>` (with `--update-notes <file>`, a Markdown file shown as the newest release's notes)
  (Software Update dialog seeded with `checking` / `uptodate` / `available` /
  `elsewhere` / `noasset` / `downloading` / `done` / `failed`: no network;
  `live` runs the real GitHub check, the one networked capture).
- **Scrolling**: `--scroll-wheel <n[,n]>` synthesises wheel notches at the
  window centre, before `--keys`: positive n scrolls down, negative up, and a
  comma list runs in order (`200,-10` reaches the end, then comes back ten
  notches). A frame is drawn after every notch, because scroll extents are
  clamped while drawing and the hidden capture window receives no frames;
  without it an overshoot past the end would look like a list that cannot
  scroll back. Real `PlatformInput::ScrollWheel`
  through the window's own path, so whatever is under the pointer scrolls as it
  would for a user. It is the only way to test a **scroll extent** headlessly:
  a list that stops short of its end looks identical to a correct one in a
  static capture, and comparing two runs at different notch counts is what
  distinguishes "slow" from "walled".
- **Shell namespace**: `--platform-namespace` points the active tab at a demo
  provider (a fixed, obviously-fake Recycle Bin, with and without an original
  location per row). The real providers are Windows-only, so this is the only
  way to capture that surface anywhere else; it runs after the boot listing
  settles, since opening it first only to have the startup load replace it is
  a race, not a capture.
- **Alternate windows**: `--settings <page>`, `--disk-usage <path>`
  (`--du-depth`, `--du-coloring`, `--du-dupes`, `--du-zoom <a/b/..>` to zoom
  through folders by name once the scan is done, `..` going one level up),
  `--viewer <path>` (`--viewer-adjust`),
  `--drag-ghost N`.

## Complex examples

These chain flags to reach states that would be tedious or impossible to set up
by hand.

### Multi-tab session, second tab active, icon view, dark

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/multitab-grid-dark.png \
  --theme dark --width 1400 --height 900 \
  --navigate ~/Documents \
  --new-tab ~/Downloads --new-tab ~/Pictures \
  --tab 2 --view grid
```

Opens three tabs, makes the Pictures tab active, forces the icon grid (without
touching the user's persisted default), all in dark theme.

### Recursive search → select a hit → show it in the preview pane

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/subtree-search-preview.png \
  --width 1200 --navigate ~/Source/Ferail \
  --search-subtree "Cargo.toml" \
  --select-name Cargo.toml --preview
```

Launches the streaming subtree walk exactly as Enter-in-the-filter-box does,
parks the cursor on the first match, and opens the preview pane (needs
`--width ≥ 900` or the pane auto-hides).

### Duplicate-finder card panel

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/dupes-panel.png \
  --width 1300 --height 850 \
  --navigate ~/Downloads --dupe-panel
```

`--dupe-panel` implies `--find-duplicates` and forces the dedicated card
presentation regardless of the saved `DupePresentation` setting.

`--similar-images` opens the same panel with a deterministic synthetic group,
including previews, dimensions, distances, and the best-copy keeper. It does
not enumerate the selected folder or read any personal image.

### Breadcrumb autocomplete, then drive it with the keyboard

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/breadcrumb-pick.png \
  --navigate ~ \
  --breadcrumb "~/Doc" \
  --keys "down down pause enter"
```

`--breadcrumb` enters Cmd+L edit mode and *types* `~/Doc` through the
completion provider (so the autocomplete menu populates), then `--keys` sends
real keystrokes through the window: arrow down twice, `pause` to let the menu's
async accept-task settle, then `enter` to commit the highlighted completion.

### Command palette driven entirely by keyboard

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/palette-run.png \
  --navigate ~/Documents \
  --shortcuts-help-filter "new folder" \
  --keys "enter"
```

Opens the shortcuts/command-palette overlay pre-filtered to "new folder", then
presses Enter to run the top match, verifying the palette's filter + dispatch
wiring headlessly. (`--shortcuts-help-filter` is applied *before* `--keys`
precisely so the keyboard can drive the open overlay.)

### Task panel with live + historical tasks

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/task-panel.png \
  --navigate ~/Source --simulate-task-panel --simulate-progress 0.62
```

Opens the task panel pre-populated with two running tasks (enumeration, disk
usage) and a seeded "Recent" history covering each outcome: succeeded,
cancelled, failed, plus a determinate footer progress strip at 62%.

### Get Info on a specific row

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/get-info.png \
  --navigate ~/Documents --select-name "Annual Report.pdf" --properties
```

The 2500 ms pre-capture wait lets the background metadata gather land before the
popup is sampled. Without a `--select-*` flag, `--properties` targets the folder
itself.

### Row context menu, on the *first* right-click after a load

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/context-menu-first-right-click.png \
  --navigate ~/Downloads --context-menu-row 2
```

With no `--select-*` flag this captures the case that used to differ from every
later right-click: a freshly loaded folder, nothing selected, menu built from
scratch. Add `--select-rows 1,2` to capture the multi-selection form instead
(bulk "Rename N Items…", no single-only commands). List view only, and the row
must be on screen: the click point comes from the laid-out row geometry.

Because the click is real, the capture also exercises the menu's async fill-in:
"Open With" starts as a disabled submenu placeholder, then that submenu alone
rebuilds once the off-thread association lookup lands.

### Disk-usage treemap, depth-limited, coloured by depth

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/du-source.png \
  --width 1400 --height 950 \
  --disk-usage ~/Source --du-depth 3 --du-coloring depth
```

Skips the shell entirely and renders the Disk Usage window's treemap straight
into the frame.

### Viewer window with the colour/enhance panel open

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/viewer-adjust.png \
  --viewer ~/Pictures --viewer-adjust
```

A directory builds the full playlist and renders its first file; a single file
renders a one-entry playlist. `--viewer-adjust` opens the adjustments panel.

### Drag ghost in isolation

```sh
cargo run --bin ferail-gpui -- \
  --screenshot screenshots/drag-ghost.png --drag-ghost 4
```

Renders the cursor drag-ghost for a 4-item drag against a neutral backdrop:
the only way to capture the ghost headlessly, since it never exists outside a
live drag.

## Gotchas

- **Settle timing.** Selection-by-index/name waits an extra 700 ms for streamed
  enumeration batches before resolving rows; the main 2500 ms settle runs after
  all flags apply. If a capture looks empty or un-prefetched, the data was still
  in flight: it's not a render bug.
- **Overlay compositing.** `render_to_image` does *not* fully composite
  absolute-positioned overlay layers. Toasts (`--simulate-toast`) and some
  dialogs bleed partial state in headless capture but render correctly in the
  live window. Verify those interactively.
- **Path expansion.** Paths get `~` expansion + `canonicalize`, falling back to
  the literal path so navigation to a not-yet-existing path still works.
- **Stage-deferred flags.** A few flags (`--splitter`, `--scroll`, `--ui-scale`,
  `--mac-chrome`) are recognised but emit a single log warning instead of
  acting: they map to features not yet wired in the GPUI shell.
