# Mini Mode

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Open work](../../TODO.md)

Mini Mode reduces Ferail to one small window that lists the mounted volumes
and how much room each has left, with the user's own folder shortcuts under
them. The file windows go off screen without closing, and one click brings
them back as they were.

![Mini Mode](../images/tour-mini-mode.png)

## Using it

| To | Do |
| --- | --- |
| Enter or leave | The toolbar button right of Show Desktop, **Window ▸ Mini Mode**, `Cmd+Shift+M` (`Ctrl+Shift+M` on Windows and Linux), the toolbar **…** menu, or the command palette. The command is `window.mini_mode`. In a narrow window the button folds away and the **…** menu keeps the command. |
| Start in it | Launch with `--mini`. |
| Leave | The enlarge button at the end of the header. |
| Show the desktop | The Show Desktop button in the header, on the platforms where the toolbar has one. |
| Change the text size | **Settings ▸ Layout ▸ Mini Mode ▸ Text size**. |
| Move the window | Drag it from anywhere that is not a button. |
| Keep it above other applications | The layers button in the header. The choice is remembered. |
| Open a volume | Double-click its row, name or bar: the file window returns with the volume in a new tab. |
| See a volume's actions | Click its row, with either button. |
| Eject | The eject button at the end of the name. |
| Add a shortcut | Drop a folder on the window. |
| Open a shortcut | Double-click it. |
| Remove a shortcut | Click it, **Remove Shortcut**. |

The window opens where it was left, on the display it was left on. A position
that no longer falls on a display is moved back on screen. The first time, it
opens in the top-right corner of the main display.

## What a volume shows

A volume takes two lines: what it is, then a bar across the whole row with
the figures written inside it.

| Part | Content |
| --- | --- |
| Icon | A drive, or a network glyph for a network mount. |
| Name | The volume name. One too long for the line loses its middle, so both ends stay readable. |
| Eject | At the end of the first line, on volumes that can be ejected. |
| Bar | Filled to the used share of the volume. Warning colour from 90 % used, danger colour from 95 %, neutral on a read-only volume. The fill is a tint, so the figures read the same over the filled and the empty part. |
| In the bar, left | Free space. **Read-only** on a volume mounted read-only, where "0 B free" would be true and beside the point. **Not responding** on a volume that is mounted and does not answer. **Ejecting…** while an eject runs. **Network volume** on a network mount: its capacity is never asked for, because the answer can be a round trip to the server. |
| In the bar, right | The used share as a whole percentage, and the total size: **95% of 465.7 GB**. The percentage never reads 100 with space left, nor 0 with space used. |

Volumes are listed in the sidebar's order.

## Shortcuts

A folder dropped anywhere on the window is added under the volumes, one line
each. Several folders can be dropped at once. Files are left out, and so is
a folder already in the list. The list holds 32 shortcuts, in the order they
were dropped, and is saved with the app's settings (`mini_shortcut`).

| Part | Content |
| --- | --- |
| Icon | A folder. |
| Name | The folder's name. It gives way to the figures down to a floor and loses its middle before either end; past the floor the figures are the ones cut. |
| Figures | At the end of the line: the files the folder holds at any depth, and their size, **444 files · 159.1 MB**. The size is the one the file list's Size column shows. Empty until the folder has been measured, and for good when the folder-size walker is off in Settings ▸ Performance. |
| Missing folder | The name is dimmed and the figures read **Folder not found**: moved, deleted, or on a volume that is not mounted. |
| Tooltip | The folder's path. |

The shortcuts belong to this window. They are not the sidebar's
[Favorites](FAVORITES.md).

## Actions

A click on a volume or a shortcut, with either button, unfolds its actions
under its line, and the window grows by their height. A click on the same
line folds them, as does a right-click outside the lines. Both buttons show
the same list: it is too short to be worth splitting in two.

| Action | Effect |
| --- | --- |
| Open in New Tab | Leaves Mini Mode and opens the volume in a new tab. |
| Get Info | Opens the Get Info window for the volume. Mini Mode stays on. |
| Reveal in Finder | Shows the volume in the system file manager. |
| Copy Path | Puts the mount path on the clipboard. |
| Disk Usage… | Leaves Mini Mode, opens the volume in a new tab and scans it. Absent on a volume that does not respond. |
| Eject All | Only when other ejectable volumes share the same physical disk: ejects them all. Ejecting the one volume is the row's button. |
| Remove Shortcut | On a shortcut: takes it off the list. The folder is untouched. |

A shortcut has Open in New Tab, Get Info, Reveal, Copy Path and Remove
Shortcut.

An eject that fails leaves one line under the row for 15 seconds: the
applications that have files open on the volume, or the system's error when
none can be named.

## Design

**A window of its own.** The mode is a separate window
([mini.rs](../../crates/ferail-gpui/src/mini.rs)), not a file window made
small. Entering hides every file window
(`platform_shell::set_window_hidden`) and leaving shows the same ones and
raises the one that was in front, so tabs, sizes, positions and running work
are untouched. A file window in native full screen is left alone, and the
command is refused from one: it owns its Space. Where the platform cannot
hide a window, it is minimized instead.

**The mini window always gives the file windows back.** They are restored
when its view is released, so every way of closing it (the header button, the
shortcut, a close from the window manager) ends the mode. With no file window
to return to, leaving opens one.

**Entering and leaving are deferred.** Both reach into other windows, and a
window cannot be reached while it handles the event that asked for the
change. `enter`, `exit` and `toggle` queue the work, which runs after that
event.

**No I/O.** The rows are built on each paint from `ProcessState::volumes`,
the cached list the sidebar draws. The volume watch refreshes it on mount,
unmount and rename; free space moves without any of those, so the mini window
also re-lists every 30 seconds while it is open. Both refreshes run off the
UI thread.

**The window has a text size of its own.** Settings ▸ Layout ▸ Mini Mode ▸
Text size (`mini_text_scale`) is a share of the interface's size, from 70 %
to 130 %. Everything in the window is sized in rems, so the view sets the
window's rem to the interface's times that share on each paint, and the
window's width and height follow from it.

**A click that moved the window is not a click.** The whole window is its
drag handle and its rows answer a single click, so the release that ends a
move is ignored.

**Actions unfold in place.** gpui-component draws popup menus inside the
window that owns them, and this window is smaller than a menu.

**The window is as tall as its content.** Every element takes its height from
a constant, so the height is their sum and is never measured. A change asks
the platform for the new size once. The window hangs from its top edge: where
a platform resizes from the bottom edge, the top edge is put back.

**Eject is the sidebar's.** It runs through a file window
(`Shell::eject_volumes_then`), which first releases what Ferail's own tabs
and viewers hold on the volume. The outcome returns to the rows instead of a
notification.

**A drop adds, and never transfers.** In a file window, files dropped on a
sidebar location are copied or moved into it. Here a drop only adds
shortcuts: no file operation starts from this window. Whether a dropped
path is a folder is asked of the disk off the UI thread.

**Shortcut figures come from the folder-size cache.** Each shortcut is
measured through `folder_sizes::folder_totals_cached`, the cache the file
list's Size column and Get Info share: a folder already sized answers at
once, and a walk done here serves them too. The walks run one after the
other off the UI thread at ambient pace, when the window opens, when a
shortcut is added, and every five minutes; a figure is read again from disk
only once its cached row has aged out
([Freshness](FRESHNESS.md)). They stop when the window closes.

**Private Mode.** Names are replaced as everywhere else. A shortcut's
figures are disguised. Capacities are
disguised and keep their proportion, so the bar stays truthful.

## Platforms

Hiding a window is implemented on macOS (`orderOut:`) and Windows
(`ShowWindow`). Linux and AROS minimize the file windows instead. Keeping the
window above other applications is implemented on macOS and Windows.
