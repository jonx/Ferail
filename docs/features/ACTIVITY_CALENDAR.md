# Activity Calendar

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Search](SEARCH.md) ·
[Flat View](FLAT_VIEW.md)

The activity calendar is a band above the listing with one cell per day,
tinted by how many entries were last modified that day. It runs the full
width of the pane and ends today: a year at least, more in a wide pane. It answers
"when did things happen here?" and turns a remembered date into a filter.

## Using it

| To | Do |
| --- | --- |
| Show or hide the band | The calendar button in the toolbar, **View ▸ Activity Calendar**, or the command palette. The command is `view.activity_calendar`. The choice is remembered. |
| List one day | Click its cell. |
| List a period | Press on one cell and release on another. |
| Go back to everything | Click the chosen day again, or clear the filter. |
| Read a day | Point at its cell: a tag beside it gives the date and its count. |
| See earlier years | The arrows at either end of the month names move the band by one year. The older one is available while older entries exist. The year is written beside the first month and beside January. |
| Cover a whole tree | Turn on [Include Subfolders](FLAT_VIEW.md): the band then counts every file below the folder. |

The band shows for a folder listing and for Flat View. Search results,
duplicates, Disk Usage, archives and platform locations do not have one.

## What a cell counts

A cell counts the entries of the listing whose modification date falls on
that local day. Hidden entries count only while hidden files are shown.

A choice in the band is a `mod:` term in the filter field
(`mod:2026-03-12` or `mod:2026-03-01..2026-03-12`), so it is visible,
editable and combines with the other terms. The band counts what the filter
accepts with its `mod:` terms set aside: with `ext:rs mod:2026-03-12` it
shows the activity of the `.rs` files over the whole year, and the chosen
day stays surrounded by the others.

The tints are relative. Each active day of the period on screen is ranked among
the others, and each quarter of them gets one of the four tints. A folder of
two hundred entries and a tree of two million both use the whole range, and
one very large day does not flatten the rest.

A file system keeps one modification date per entry, so the band shows the
last change of each entry and not a history of all changes. A copy that does
not preserve dates, or a fresh checkout, puts everything on one day.

## How it is built

| Piece | Where |
| --- | --- |
| Per-day counts, the year window, the tint scale, the `mod:` token | `ferail_core::activity_calendar` |
| Filter split into "everything but `mod:`" and "`mod:` alone" | `FilterExpr::split_modified` |
| Counting a folder listing | `shell/loading.rs`, in the worker that filters each batch; the counts travel on `LoadMsg::Done` |
| Counting Flat View | `FileListDelegate::append_flat_entries` and `apply_flat_filter` |
| The band, its hit-testing and its handlers | `shell/calendar.rs` |

The counts are a map from day to number: its size follows the span of dates,
never the number of entries. A folder listing is counted on the loading
worker. Flat View adds each arriving batch to the counts, so the band fills
while the walk runs and the cost of a batch does not depend on the rows
already listed.

The grid is one canvas, edge to edge, with the year arrows laid over the two
ends of the line of month names. Render builds no element per cell: it reads
the counts, computes one tint per day and paints them, with the month names
and the tag of the pointed day, and a mouse position is mapped back to a day
from the layout of the last painted frame.

The pane's width decides the band. Cells keep their size and the number of
weeks follows the width, from 53 up to 160. A pane too narrow for 53 weeks
shrinks the cells and keeps the year. Painting measures the width, so the
number of weeks and the band's height follow on the next frame.

Days are cut with the zone offset the `mod:` token uses, captured once per
load, so a clicked cell and the filter it writes agree on where a day starts.

## Capturing it

`--activity-calendar` shows the band for one screenshot run without reading
or writing the setting. See [Screenshots](SCREENSHOTS.md) for the `@x,y`
click and `@x,y~x,y` drag tokens of `--keys`.
