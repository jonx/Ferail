# Stash

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Search](SEARCH.md) ·
[Context menu](CONTEXT_MENU.md)

The Stash is a list of files and folders set aside for a later action. It
gathers items from different folders into one listing, where any command
runs on them together. Stashing records a path: nothing is moved or copied.

## Using it

| To | Do |
| --- | --- |
| Stash items | Drop them on **Stash**, the last row of the sidebar's Locations section, or right-click them and choose **Add to Stash** (also **File ▸ Add to Stash**). |
| See the Stash | Click **Stash**, or **View ▸ Show Stash**. The listing opens in the active tab. |
| Act on stashed items | Select rows in the listing and use the row menu, the keyboard or drag and drop, as in a folder. |
| Take items out | Right-click them in the listing and choose **Remove from Stash**. The items stay on disk. |
| Forget everything | Right-click **Stash** and choose **Empty Stash**. |
| Read what it is | Click **Stash** while it is empty, or right-click it and choose **What Is the Stash?** |

The row shows the number of stashed items, and its icon takes the accent
colour while the Stash holds something. The commands are `view.stash`,
`file.add_to_stash`, `file.remove_from_stash` and `file.empty_stash`.

## The listing

The Stash listing is a result surface like a search: the tab keeps its
folder, and closing the listing returns to it. A **Path** column beside the
name gives the folder each item lives in. Rows keep the order in which the
items were stashed until a column is sorted.

Every window shares one Stash. A listing that is open reloads when the Stash
changes, from this window or another.

## What is kept

The Stash is saved with the application state and survives a restart. An
item is stashed once, however often it is added.

A stashed item that no longer exists is removed from the Stash when the
listing is built, with a notice giving the count. An item on a volume that
is not mounted is kept and left out of the listing until the volume is back.

## Implementation

- `crates/ferail-gpui/src/stash.rs`: the list (`Stash`) and `volume_root`.
- `crates/ferail-gpui/src/shell/stash.rs`: the commands, the listing worker
  (`run_stash_listing`, one `lstat` per path on the background executor) and
  the explanation dialog.
- The listing runs through `Shell::start_search_inner` with
  `SearchLaunch::stash`, so it streams, cancels and refreshes as a search
  does.
- `ProcessState::stash` holds the list for every window; `stash_rev` tells a
  window that its open listing is out of date.
- `locations_section::render_stash_row` draws the sidebar row.
