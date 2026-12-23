use crate::file_list::FileDragTarget as _;
use std::{
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

use crate::multi_table::context_menu::FittedContextMenuExt as _;
use gpui::{
    App, AppContext, Axis, Bounds, ClickEvent, Context, Div, DragMoveEvent, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, ListSizingBehavior, Modifiers,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, ScrollStrategy,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled, Task, TextRun,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_component::{
    ActiveTheme, ElementExt, Icon, IconName, StyleSized as _, StyledExt, h_flex,
    menu::PopupMenu,
    scroll::{ScrollableMask, Scrollbar},
    v_flex,
};

use super::actions::{
    Cancel, SelectDown, SelectFirst, SelectLast, SelectNextColumn, SelectPageDown, SelectPageUp,
    SelectPrevColumn, SelectUp,
};
use super::context_menu::PlatformContextMenuExt as _;
use super::virtual_list::VirtualListScrollHandle;
use super::*;

/// How far the column separator's resize grip reaches on each side of the
/// 1px rule: before it (inside the column being resized) and after it
/// (over the leading edge of the next header cell).
const RESIZE_GRIP_BEFORE: Pixels = px(5.);
const RESIZE_GRIP_AFTER: Pixels = px(4.);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SelectionMode {
    Column,
    Row,
    Cell,
}

impl SelectionMode {
    #[inline(always)]
    fn is_row(&self) -> bool {
        matches!(self, SelectionMode::Row)
    }

    #[inline(always)]
    fn is_column(&self) -> bool {
        matches!(self, SelectionMode::Column)
    }

    #[inline(always)]
    fn is_cell(&self) -> bool {
        matches!(self, SelectionMode::Cell)
    }
}

/// How far below the top of its viewport item `ix` of a uniform list is, or
/// `None` when it is out of view, the list has no layout yet, or a scroll is
/// still waiting to be applied.
pub(crate) fn item_y(handle: &UniformListScrollHandle, ix: usize, item_height: Pixels) -> Option<Pixels> {
    let state = handle.0.borrow();
    if state.deferred_scroll_to_item.is_some() {
        return None;
    }
    let viewport = state.base_handle.bounds().size.height;
    visible_item_y(state.base_handle.offset().y, ix, item_height, viewport)
}

fn visible_item_y(offset: Pixels, ix: usize, item_height: Pixels, viewport: Pixels) -> Option<Pixels> {
    let y = offset + item_height * ix as f32;
    (y + item_height > Pixels::ZERO && y < viewport).then_some(y)
}

/// Scroll a uniform list so that item `ix` is `y` below the top of the
/// viewport, or as near as the top of the list allows (the list clamps the
/// other end when it lays out). False, and no scroll, when the item would
/// not fit in the viewport there.
pub(crate) fn place_item(
    handle: &UniformListScrollHandle,
    ix: usize,
    y: Pixels,
    item_height: Pixels,
) -> bool {
    let mut state = handle.0.borrow_mut();
    let viewport = state.base_handle.bounds().size.height;
    if y + item_height <= Pixels::ZERO || y + item_height > viewport {
        return false;
    }
    state.deferred_scroll_to_item = None;
    let mut offset = state.base_handle.offset();
    offset.y = (y - item_height * ix as f32).min(Pixels::ZERO);
    state.base_handle.set_offset(offset);
    true
}

/// After an item moved from `old` to `new`, scroll so that it stays where it
/// was on screen. An item out of view moves nothing. A scroll to it that has
/// not been applied yet is pointed at its new index.
pub(crate) fn keep_item_in_place(
    handle: &UniformListScrollHandle,
    old: usize,
    new: usize,
    item_height: Pixels,
) {
    if old == new {
        return;
    }
    let mut state = handle.0.borrow_mut();
    if let Some(waiting) = state.deferred_scroll_to_item.as_mut() {
        if waiting.item_index == old {
            waiting.item_index = new;
        }
        return;
    }
    let viewport = state.base_handle.bounds().size.height;
    let mut offset = state.base_handle.offset();
    let Some(y) = visible_item_y(offset.y, old, item_height, viewport) else {
        return;
    };
    offset.y = (y - item_height * new as f32).min(Pixels::ZERO);
    state.base_handle.set_offset(offset);
}

/// The Table event.
#[derive(Clone)]
pub enum TableEvent {
    /// A row was clicked with the original click modifiers intact.
    RowClicked {
        row_ix: usize,
        modifiers: Modifiers,
        click_count: usize,
    },
    /// A selected row's Name label received a later plain single click.
    /// The delegate emits this separately so ordinary row selection and
    /// double-click Open remain owned by the table primitive.
    RenameRequested(usize),
    /// The delegate put its rows in another order. Fork addition: row
    /// indices held outside the delegate, the focus row included, point at
    /// other rows until the host rebinds them. `keep_in_place` asks for the
    /// lead row to stay where it is on screen.
    RowsReordered { keep_in_place: bool },
    /// Keyboard or programmatic row movement changed the lead row.
    LeadMoved { row_ix: usize, modifiers: Modifiers },
    /// OS file paths were dropped onto a row. Fork addition
    /// (docs/features/FILE_OPS.md): the delegate's folder rows
    /// register `on_drop::<ExternalPaths>` and surface the drop here
    /// so the host shell can run the transfer into that folder.
    ExternalDrop {
        row_ix: usize,
        paths: Vec<std::path::PathBuf>,
    },
    /// OS file paths were dropped onto an **archive file** row, which means
    /// "add these to that archive" rather than the folder-row transfer
    /// [`TableEvent::ExternalDrop`] carries. Kept a separate event so the
    /// delegate, which knows each row's kind, decides, instead of the host
    /// re-deriving it from a path.
    ArchiveAddDrop {
        row_ix: usize,
        paths: Vec<std::path::PathBuf>,
    },
    /// Archive members were dropped on an **archive file** row: add them to
    /// that archive. Twin of [`TableEvent::ArchiveAddDrop`] for the payload
    /// that carries archive coordinates instead of paths.
    ArchiveAddFromArchive {
        row_ix: usize,
        archive: std::path::PathBuf,
        entries: Vec<String>,
        password: Option<String>,
    },
    /// Entries dragged out of an archive workbench were dropped on a folder
    /// row. Fork addition, twin of [`TableEvent::ExternalDrop`]: the payload
    /// carries archive coordinates rather than paths, because the entries have
    /// no path on disk until the host extracts them.
    ArchiveDrop {
        row_ix: usize,
        archive: std::path::PathBuf,
        entries: Vec<String>,
        password: Option<String>,
    },
    /// A drag is currently hovering over this folder row (fork
    /// addition). Emitted continuously while an `ExternalPaths` drag is
    /// over the row so the host can spring-load (drill into the folder
    /// after a short dwell). docs/features/FILE_OPS.md.
    DragHover { row_ix: usize },
    /// Single click or move to selected row.
    SelectRow(usize),
    /// Double click on the row.
    DoubleClickedRow(usize),
    /// Selected column.
    SelectColumn(usize),
    /// A cell has been selected (clicked or navigated to via keyboard).
    ///
    /// Emitted when a cell is selected in cell selection mode.
    /// The first `usize` is the row index, and the second `usize` is the column index.
    ///
    /// This event is also emitted when navigating between cells using keyboard shortcuts.
    SelectCell(usize, usize),
    /// A cell has been double-clicked.
    ///
    /// Emitted when a cell is double-clicked in cell selection mode.
    /// The first `usize` is the row index, and the second `usize` is the column index.
    ///
    /// Use this event to trigger actions like opening a detail view or editing the cell content.
    DoubleClickedCell(usize, usize),
    /// The column widths have changed.
    ///
    /// The `Vec<Pixels>` contains the new widths of all columns.
    ColumnWidthsChanged(Vec<Pixels>),
    /// A column has been moved.
    ///
    /// The first `usize` is the original index of the column,
    /// and the second `usize` is the new index of the column.
    MoveColumn(usize, usize),
    /// A row has been right-clicked.
    ///
    /// Contains the row index, or `None` if right-clicked on an empty area.
    /// Use this event to show context menus for rows.
    RightClickedRow(Option<usize>),
    /// Shift+right-click requested the platform's native context menu instead
    /// of the normal GPUI menu. The ordinary RightClickedRow event is emitted
    /// first so selection/context targeting is already correct.
    NativeContextMenuRequested(Option<usize>),
    /// Fork addition: the table's empty space (below the rows, or the empty
    /// folder view, not a row, not the header) has been right-clicked and
    /// the delegate's background context menu is about to open. Emitted at
    /// menu-build time so a subscriber can stage what the menu's actions
    /// need (the file list's Shell stages the current directory as
    /// `context_target`).
    RightClickedBackground,
    /// A cell has been right-clicked.
    ///
    /// Emitted when a cell is right-clicked in cell selection mode.
    /// The first `usize` is the row index, and the second `usize` is the column index.
    ///
    /// Use this event to show context menus specific to the cell content.
    /// The right-clicked cell is highlighted with a subtle border until another cell is clicked.
    RightClickedCell(usize, usize),
    /// The selection has been cleared.
    ///
    /// This event is emitted when the selection is cleared.
    ClearSelection,
}

/// The visible range of the rows and columns.
#[derive(Debug, Default)]
pub struct TableVisibleRange {
    /// The visible range of the rows.
    rows: Range<usize>,
    /// The visible range of the columns.
    cols: Range<usize>,
}

impl TableVisibleRange {
    /// Returns the visible range of the rows.
    pub fn rows(&self) -> &Range<usize> {
        &self.rows
    }

    /// Returns the visible range of the columns.
    pub fn cols(&self) -> &Range<usize> {
        &self.cols
    }
}

/// The state for [`DataTable`].
///
/// # Selection Modes
///
/// The table supports three selection modes:
/// - **Row Selection**: Select entire rows (default mode)
/// - **Column Selection**: Select entire columns
/// - **Cell Selection**: Select individual cells
///
/// ## Cell Selection
///
/// When `cell_selectable` is enabled, users can:
/// - Click on cells to select them
/// - Right-click on cells to mark them for context menus
/// - Double-click on cells to trigger actions
/// - Navigate between cells using keyboard (arrow keys, Home, End, PageUp, PageDown, Tab)
///
/// When in cell selection mode, a row selector column appears on the left side,
/// allowing users to select entire rows by clicking on it.
///
/// # Events
///
/// The table emits the following events related to cell selection:
/// - [`TableEvent::SelectCell`]: Emitted when a cell is selected
/// - [`TableEvent::DoubleClickedCell`]: Emitted when a cell is double-clicked
/// - [`TableEvent::RightClickedCell`]: Emitted when a cell is right-clicked
///
/// # Example
///
/// ```rust,ignore
/// let table_state = cx.new(|cx| {
///     TableState::new(delegate, cx)
///         .cell_selectable(true)
///         .row_selectable(true)
/// });
///
/// // Subscribe to cell events
/// cx.subscribe(&table_state, |this, table, event, cx| {
///     match event {
///         TableEvent::SelectCell(row_ix, col_ix) => {
///             println!("Selected cell: ({}, {})", row_ix, col_ix);
///         }
///         TableEvent::DoubleClickedCell(row_ix, col_ix) => {
///             println!("Double-clicked cell: ({}, {})", row_ix, col_ix);
///         }
///         _ => {}
///     }
/// });
/// ```
#[derive(Clone)]
pub(crate) struct HeaderCell {
    pub label: SharedString,
    pub width: Pixels,
    col_span: usize,
    is_leaf: bool,
    leaf_col_ix: Option<usize>,
    start_leaf_col_ix: usize,
}

pub struct TableState<D: TableDelegate> {
    focus_handle: FocusHandle,
    delegate: D,
    pub(super) options: TableOptions,
    /// The bounds of the table container.
    bounds: Bounds<Pixels>,
    /// The bounds of the fixed head cols.
    fixed_head_cols_bounds: Bounds<Pixels>,

    col_groups: Vec<ColGroup>,
    header_layout: Vec<Vec<HeaderCell>>,

    /// Whether the table can loop selection, default is true.
    ///
    /// When the prev/next selection is out of the table bounds, the selection will loop to the other side.
    pub loop_selection: bool,
    /// Whether the table can select column.
    pub col_selectable: bool,
    /// Whether the table can select row.
    pub row_selectable: bool,
    /// Whether the table can select cell, default is false.
    ///
    /// When enabled:
    /// - Users can click on individual cells to select them
    /// - A row selector column appears on the left for selecting entire rows
    ///   (can be hidden via [`Self::row_selector`])
    /// - Keyboard navigation works at the cell level (arrow keys move between cells)
    /// - Right-click and double-click events are supported for cells
    pub cell_selectable: bool,
    /// Whether the row selector column is visible when `cell_selectable` is enabled,
    /// default is `true`.
    ///
    /// Set to `false` to hide the narrow leftmost selector column while keeping cell
    /// selection: useful when you want to put your own content (e.g. a row index
    /// column) on the left. When hidden, clicking the already-selected cell again
    /// escalates the selection to the whole row so users can still pick rows; row
    /// escalation requires `row_selectable` to be enabled.
    pub row_selector: bool,
    /// Whether the table can sort.
    pub sortable: bool,
    /// Whether the table can resize columns.
    pub col_resizable: bool,
    /// Whether the table can move columns.
    pub col_movable: bool,
    /// Enable/disable fixed columns feature.
    pub col_fixed: bool,

    pub vertical_scroll_handle: UniformListScrollHandle,
    pub horizontal_scroll_handle: VirtualListScrollHandle,

    selected_row: Option<usize>,
    selection_mode: SelectionMode,
    right_clicked_row: Option<usize>,
    /// Fork addition: `true` while the last right-click inside the table
    /// landed on none of the interactive regions, no data row (set in the
    /// capture phase, before a row's bubble handler can claim the click)
    /// and not the header (whose bubble handler clears it again). The
    /// context-menu builder reads it to offer the delegate's *background*
    /// menu (New Folder / Paste / … for the file list) instead of nothing.
    right_clicked_background: bool,
    right_clicked_cell: Option<(usize, usize)>,
    selected_col: Option<usize>,
    selected_cell: Option<(usize, usize)>,

    /// The column index that is being resized.
    resizing_col: Option<usize>,

    /// The visible range of the rows and columns.
    visible_range: TableVisibleRange,

    /// Last edge-scroll tick during a file drag. Mouse messages can arrive at
    /// 1000 Hz; scrolling once per packet makes speed hardware-dependent and
    /// rebuilds the virtual list far more often than the display can present.
    drag_scroll_tick: Option<Instant>,

    _measure: Vec<Duration>,
    _load_more_task: Task<()>,
}

impl<D> TableState<D>
where
    D: TableDelegate,
{
    /// Create a new TableState with the given delegate.
    pub fn new(delegate: D, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            focus_handle: cx.focus_handle().tab_stop(true),
            options: TableOptions::default(),
            delegate,
            col_groups: Vec::new(),
            header_layout: Vec::new(),
            horizontal_scroll_handle: VirtualListScrollHandle::new(),
            vertical_scroll_handle: UniformListScrollHandle::new(),
            selection_mode: SelectionMode::Row,
            selected_row: None,
            right_clicked_row: None,
            right_clicked_background: false,
            right_clicked_cell: None,
            selected_col: None,
            selected_cell: None,
            resizing_col: None,
            bounds: Bounds::default(),
            fixed_head_cols_bounds: Bounds::default(),
            visible_range: TableVisibleRange::default(),
            drag_scroll_tick: None,
            loop_selection: true,
            col_selectable: true,
            row_selectable: true,
            cell_selectable: false,
            row_selector: true,
            sortable: true,
            col_movable: true,
            col_resizable: true,
            col_fixed: true,
            _load_more_task: Task::ready(()),
            _measure: Vec::new(),
        };

        this.prepare_col_groups(cx);
        this
    }

    /// Returns a reference to the delegate.
    pub fn delegate(&self) -> &D {
        &self.delegate
    }

    /// Returns a mutable reference to the delegate.
    pub fn delegate_mut(&mut self) -> &mut D {
        &mut self.delegate
    }

    /// Set to loop selection, default to true.
    pub fn loop_selection(mut self, loop_selection: bool) -> Self {
        self.loop_selection = loop_selection;
        self
    }

    /// Set to enable/disable column movable, default to true.
    pub fn col_movable(mut self, col_movable: bool) -> Self {
        self.col_movable = col_movable;
        self
    }

    /// Set to enable/disable column resizable, default to true.
    pub fn col_resizable(mut self, col_resizable: bool) -> Self {
        self.col_resizable = col_resizable;
        self
    }

    /// Set to enable/disable column sortable, default true
    pub fn sortable(mut self, sortable: bool) -> Self {
        self.sortable = sortable;
        self
    }

    /// Set to enable/disable row selectable, default true
    pub fn row_selectable(mut self, row_selectable: bool) -> Self {
        self.row_selectable = row_selectable;
        self
    }

    /// Set to enable/disable column selectable, default true
    pub fn col_selectable(mut self, col_selectable: bool) -> Self {
        self.col_selectable = col_selectable;
        self
    }

    /// Set to enable/disable cell selection, default is false.
    ///
    /// When enabled:
    /// - Individual cells become selectable by clicking
    /// - A row selector column appears on the left side (can be hidden via [`Self::row_selector`])
    /// - Keyboard navigation operates at the cell level
    /// - Cell-specific events (SelectCell, DoubleClickedCell, RightClickedCell) are emitted
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let table_state = cx.new(|cx| {
    ///     TableState::new(delegate, cx)
    ///         .cell_selectable(true)  // Enable cell selection
    ///         .row_selectable(true)   // Also allow row selection via row selector
    /// });
    /// ```
    pub fn cell_selectable(mut self, cell_selectable: bool) -> Self {
        self.cell_selectable = cell_selectable;
        self
    }

    /// Set whether the row selector column is shown, default is `true`.
    ///
    /// Only effective when `cell_selectable` is `true`: otherwise the row selector
    /// column is never rendered. Hide it when you want to use the leftmost column
    /// for your own content (e.g. a row index column).
    ///
    /// When hidden, the first click on a cell selects the cell; clicking the
    /// already-selected cell again escalates to selecting the whole row, so users
    /// can still pick rows without the dedicated selector column. The row escalation
    /// requires `row_selectable` to be enabled.
    pub fn row_selector(mut self, row_selector: bool) -> Self {
        self.row_selector = row_selector;
        self
    }

    /// When we update columns or rows, we need to refresh the table.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.prepare_col_groups(cx);
    }

    /// Scroll to the row at the given index.
    pub fn scroll_to_row(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        self.vertical_scroll_handle
            .scroll_to_item(row_ix, ScrollStrategy::Top);
        cx.notify();
    }

    /// Window-space centre of row `row_ix`, derived from the body list's
    /// last-laid-out bounds + scroll offset. `None` before the first
    /// layout, or when the row is scrolled out of the viewport.
    ///
    /// Exists for the screenshot harness (`--context-menu-row`), which
    /// synthesises a real right-click at this point: the row context menu
    /// is built by a mouse-event listener, so nothing short of an actual
    /// `MouseDown` can capture it headlessly.
    pub fn row_center(&self, row_ix: usize) -> Option<Point<Pixels>> {
        let state = self.vertical_scroll_handle.0.borrow();
        let list = state.base_handle.bounds();
        if list.size.width <= Pixels::ZERO || list.size.height <= Pixels::ZERO {
            return None;
        }
        let row_height = self.options.size.table_row_height();
        let y = list.origin.y
            + state.base_handle.offset().y
            + row_height * row_ix as f32
            + row_height / 2.;
        if y < list.origin.y || y > list.origin.y + list.size.height {
            return None;
        }
        // Left-ish of the Name column: past the disclosure/icon gutter,
        // well clear of the vertical scrollbar on the right edge.
        Some(gpui::point(list.origin.x + px(80.), y))
    }

    /// Window-space point in the middle of the table body, below the
    /// header. `None` before the first layout.
    ///
    /// The screenshot-harness sibling of [`Self::row_center`]
    /// (`--context-menu-background`): a synthesised right-click here opens
    /// the delegate's background context menu: provided the caller pointed
    /// the harness at a folder whose rows don't reach the body's midpoint
    /// (an empty folder being the canonical case). Derived from the table's
    /// prepaint bounds rather than the row list's, because an empty folder
    /// never lays the row list out.
    pub fn body_center(&self) -> Option<Point<Pixels>> {
        if self.bounds.size.width <= Pixels::ZERO || self.bounds.size.height <= Pixels::ZERO {
            return None;
        }
        let header_rows = self.header_layout.len().max(1);
        let header_height = self.options.size.table_row_height() * header_rows as f32;
        let body_top = self.bounds.origin.y + header_height;
        let y = body_top + (self.bounds.bottom() - body_top) / 2.;
        Some(gpui::point(self.bounds.center().x, y))
    }

    /// True when `position` lies inside the laid-out scrolling row body
    /// (below the header and outside no part of the table).  Hosts use this
    /// to start background gestures without mistaking a header press for a
    /// click below the final row.
    pub fn body_contains(&self, position: Point<Pixels>) -> bool {
        let body = self.vertical_scroll_handle.0.borrow().base_handle.bounds();
        body.size.width > Pixels::ZERO
            && body.size.height > Pixels::ZERO
            && body.contains(&position)
    }

    /// Real row under a window-space pointer, if any. Fake stripe-filler
    /// rows deliberately return `None`, making the area below the listing a
    /// proper background target for rubber-band selection.
    pub fn row_at_position(&self, position: Point<Pixels>, cx: &App) -> Option<usize> {
        if !self.body_contains(position) {
            return None;
        }
        let scroll = self.vertical_scroll_handle.0.borrow();
        let body = scroll.base_handle.bounds();
        let content_y = position.y - body.origin.y - scroll.base_handle.offset().y;
        if content_y < Pixels::ZERO {
            return None;
        }
        let row = (content_y / self.options.size.table_row_height()).floor() as usize;
        (row < self.delegate.rows_count(cx)).then_some(row)
    }

    /// Half-open range of real rows intersected by a window-space vertical
    /// marquee. Geometry is analytic, so selecting across a few visible rows
    /// never scans a million-entry model.
    pub fn rows_intersecting_y(&self, first: Pixels, second: Pixels, cx: &App) -> Range<usize> {
        let scroll = self.vertical_scroll_handle.0.borrow();
        let body = scroll.base_handle.bounds();
        let top = first.min(second).max(body.origin.y);
        let bottom = first.max(second).min(body.origin.y + body.size.height);
        if bottom <= top || body.size.height <= Pixels::ZERO {
            return 0..0;
        }
        let offset = scroll.base_handle.offset().y;
        let row_height = self.options.size.table_row_height();
        let content_top = (top - body.origin.y - offset).max(Pixels::ZERO);
        let content_bottom = (bottom - body.origin.y - offset).max(Pixels::ZERO);
        let rows = self.delegate.rows_count(cx);
        let start = ((content_top / row_height).floor() as usize).min(rows);
        let end = ((content_bottom / row_height).ceil() as usize).min(rows);
        start..end.max(start)
    }

    /// Last measured table bounds, used only to position non-layout overlays
    /// such as the host's rubber-band rectangle.
    pub fn table_bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    // Scroll to the column at the given index.
    pub fn scroll_to_col(&mut self, col_ix: usize, cx: &mut Context<Self>) {
        let col_ix = col_ix.saturating_sub(self.fixed_left_cols_count());

        // Resolve the offset here instead of deferring it to the virtual list.
        //
        // The header and the rows share `horizontal_scroll_handle`, but only
        // the rows are a `VirtualList`, and a deferred `scroll_to_item` is
        // applied during that list's prepaint, after the header has already
        // used the old offset. That left the header one frame behind the rows.
        match self.horizontal_offset_for_col(col_ix) {
            Some(offset_x) => {
                let mut offset = self.horizontal_scroll_handle.offset();
                offset.x = offset_x;
                self.horizontal_scroll_handle.set_offset(offset);
            }
            // Before the first layout the viewport is unknown; let the
            // virtual list resolve the request once it has been laid out.
            None => self
                .horizontal_scroll_handle
                .scroll_to_item(col_ix, ScrollStrategy::Top),
        }
        cx.notify();
    }

    /// Horizontal offset that brings scrollable column `col_ix` fully into
    /// view while preserving the current position when it is already visible.
    fn horizontal_offset_for_col(&self, col_ix: usize) -> Option<Pixels> {
        let viewport_width = self.horizontal_scroll_handle.bounds().size.width;
        if viewport_width <= px(0.) {
            return None;
        }

        let cols = self.col_groups.get(self.fixed_left_cols_count()..)?;
        let col_left: Pixels = cols.get(..col_ix)?.iter().map(|col| col.width).sum();
        let col_right = col_left + cols.get(col_ix)?.width;
        let offset_x = self.horizontal_scroll_handle.offset().x;

        Some(if col_left + offset_x < px(0.) {
            -col_left
        } else if col_right + offset_x > viewport_width {
            viewport_width - col_right
        } else {
            offset_x
        })
    }

    /// Returns the selected row index.
    pub fn selected_row(&self) -> Option<usize> {
        self.selected_row
    }

    /// Sets the selected row to the given index.
    pub fn set_selected_row(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        let is_down = match self.selected_row {
            Some(selected_row) => row_ix > selected_row,
            None => true,
        };

        cx.stop_propagation();
        self.selection_mode = SelectionMode::Row;
        self.right_clicked_row = None;
        self.selected_row = Some(row_ix);
        if let Some(row_ix) = self.selected_row {
            self.vertical_scroll_handle.scroll_to_item(
                row_ix,
                if is_down {
                    ScrollStrategy::Bottom
                } else {
                    ScrollStrategy::Top
                },
            );
        }
        cx.emit(TableEvent::SelectRow(row_ix));
        cx.emit(TableEvent::RightClickedRow(None));
        cx.notify();
    }

    /// Mirror the semantic lead onto the primitive's focus overlay without
    /// pretending the user clicked: `right_clicked_row` survives.
    ///
    /// Fork addition. The Shell mirrors its lead row here after *every*
    /// selection mutation, including the one a right-click itself causes.
    /// Plain `set_selected_row` clears `right_clicked_row`, which would
    /// leave the open context menu not knowing which row it belongs to;
    /// harmless while a menu was built exactly once, fatal now that it can
    /// rebuild (see [`super::context_menu`]): the rebuild would produce an
    /// empty menu and the popup would vanish mid-use.
    pub fn mirror_lead_row(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        let right_clicked = self.right_clicked_row;
        self.set_selected_row(row_ix, cx);
        self.right_clicked_row = right_clicked;
    }

    /// Rebind the primitive's numeric focus row after a model reorder and
    /// reveal it without emitting a synthetic selection event. The Shell's
    /// semantic selection is keyed by `NodeId`; this method is only the final
    /// row-index projection once streaming + sorting have settled.
    pub fn reveal_lead_row(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        self.selection_mode = SelectionMode::Row;
        self.selected_row = Some(row_ix);
        self.right_clicked_row = None;
        self.vertical_scroll_handle
            .scroll_to_item(row_ix, ScrollStrategy::Center);
        cx.notify();
    }

    /// Rebind the focus row after a model reorder moved it from `selected_row`
    /// to `row_ix`. Emits nothing. With `keep_in_place`, a focus row that
    /// is visible stays at the same height on screen; otherwise the scroll
    /// position is left alone.
    pub fn rebind_lead_row(&mut self, row_ix: usize, keep_in_place: bool, cx: &mut Context<Self>) {
        let Some(old) = self.selected_row.replace(row_ix).filter(|old| *old != row_ix) else {
            return;
        };
        if self.right_clicked_row == Some(old) {
            self.right_clicked_row = Some(row_ix);
        }
        if keep_in_place {
            keep_item_in_place(
                &self.vertical_scroll_handle,
                old,
                row_ix,
                self.options.size.table_row_height(),
            );
        }
        cx.notify();
    }

    /// How far below the top of the row list the focus row is, if visible.
    pub fn lead_row_y(&self) -> Option<Pixels> {
        item_y(
            &self.vertical_scroll_handle,
            self.selected_row?,
            self.options.size.table_row_height(),
        )
    }

    /// Scroll so that row `row_ix` is `y` below the top of the row list.
    /// False when it would not fit there.
    pub fn place_row(&mut self, row_ix: usize, y: Pixels, cx: &mut Context<Self>) -> bool {
        cx.notify();
        place_item(
            &self.vertical_scroll_handle,
            row_ix,
            y,
            self.options.size.table_row_height(),
        )
    }

    /// Clear the selected-row focus overlay. Used when the semantic
    /// selection model goes empty (e.g. after navigating to a new folder)
    /// so the primitive's stale row index doesn't paint a phantom focus
    /// ring on whatever entry now sits at that index. Deliberately does
    /// NOT emit `SelectRow` (nothing was selected) or scroll.
    pub fn clear_selected_row(&mut self, cx: &mut Context<Self>) {
        if self.selected_row.is_none() {
            return;
        }
        self.selected_row = None;
        self.right_clicked_row = None;
        cx.notify();
    }

    /// Returns the row that has been right clicked.
    pub fn right_clicked_row(&self) -> Option<usize> {
        self.right_clicked_row
    }

    /// Set or clear the right-clicked row state.
    ///
    /// Pass `None` to clear: useful when opening a header context menu
    /// to prevent the row context menu from appearing simultaneously.
    pub fn set_right_clicked_row(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        self.right_clicked_row = row;
        cx.notify();
    }

    /// Returns the selected column index.
    pub fn selected_col(&self) -> Option<usize> {
        self.selected_col
    }

    /// Sets the selected col to the given index.
    pub fn set_selected_col(&mut self, col_ix: usize, cx: &mut Context<Self>) {
        self.selection_mode = SelectionMode::Column;
        self.selected_col = Some(col_ix);
        if let Some(col_ix) = self.selected_col {
            self.scroll_to_col(col_ix, cx);
        }
        cx.emit(TableEvent::SelectColumn(col_ix));
        cx.notify();
    }

    /// Returns the selected cell as `(row_ix, col_ix)`.
    ///
    /// Returns `None` if no cell is currently selected or if the table is in row/column selection mode.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// if let Some((row_ix, col_ix)) = table_state.read(cx).selected_cell() {
    ///     println!("Selected cell: ({}, {})", row_ix, col_ix);
    /// }
    /// ```
    pub fn selected_cell(&self) -> Option<(usize, usize)> {
        self.selected_cell
    }

    /// Sets the selected cell to the given row and column indices.
    ///
    /// This method:
    /// - Switches the table to cell selection mode
    /// - Scrolls to make the cell visible (centered vertically)
    /// - Emits a [`TableEvent::SelectCell`] event
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Select the cell at row 5, column 3
    /// table_state.update(cx, |state, cx| {
    ///     state.set_selected_cell(5, 3, cx);
    /// });
    /// ```
    pub fn set_selected_cell(&mut self, row_ix: usize, col_ix: usize, cx: &mut Context<Self>) {
        self.selection_mode = SelectionMode::Cell;
        self.selected_cell = Some((row_ix, col_ix));

        // Scroll to the cell
        self.vertical_scroll_handle
            .scroll_to_item(row_ix, ScrollStrategy::Center);
        self.scroll_to_col(col_ix, cx);

        cx.emit(TableEvent::SelectCell(row_ix, col_ix));
        cx.notify();
    }

    /// Clear the selection of the table.
    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selection_mode = SelectionMode::Row;
        self.selected_row = None;
        self.selected_col = None;
        self.selected_cell = None;
        cx.emit(TableEvent::ClearSelection);
        cx.notify();
    }

    /// Returns the visible range of the rows and columns.
    ///
    /// See [`TableVisibleRange`].
    pub fn visible_range(&self) -> &TableVisibleRange {
        &self.visible_range
    }

    /// Dump table data.
    ///
    /// Returns a tuple of (headers, rows) where each row is a vector of cell values.
    pub fn dump(&self, cx: &App) -> (Vec<String>, Vec<Vec<String>>) {
        // Get header row
        let columns_count = self.delegate.columns_count(cx);
        let mut headers = Vec::with_capacity(columns_count);
        for col_ix in 0..columns_count {
            headers.push(self.delegate.column_name(col_ix, cx).to_string());
        }

        // Get data rows
        let rows_count = self.delegate.rows_count(cx);
        let mut rows = Vec::with_capacity(rows_count);
        for row_ix in 0..rows_count {
            let mut row = Vec::with_capacity(columns_count);
            for col_ix in 0..columns_count {
                row.push(self.delegate.cell_text(row_ix, col_ix, cx));
            }
            rows.push(row);
        }

        (headers, rows)
    }

    /// Re-compute the header layout from the current delegate.
    ///
    /// Call this after changing delegate state that affects `group_headers`.
    pub fn refresh_header_layout(&mut self, cx: &mut Context<Self>) {
        self.update_header_layout(cx);
        cx.notify();
    }

    fn prepare_col_groups(&mut self, cx: &mut Context<Self>) {
        self.col_groups = (0..self.delegate.columns_count(cx))
            .map(|col_ix| {
                let column = self.delegate().column(col_ix, cx);
                ColGroup {
                    width: column.width,
                    bounds: Bounds::default(),
                    column,
                }
            })
            .collect();

        self.update_header_layout(cx);
    }

    fn update_header_layout(&mut self, cx: &mut Context<Self>) {
        let group_rows = self.delegate.group_headers(cx);

        let mut layout = match group_rows.as_ref() {
            Some(rows) => Vec::with_capacity(rows.len() + 1),
            None => Vec::with_capacity(1),
        };

        if let Some(group_rows) = group_rows {
            for row in group_rows {
                let mut cell_row = Vec::with_capacity(row.len());
                let mut current_leaf_ix = 0;
                for group in row {
                    let mut width = px(0.);
                    let start_leaf_col_ix = current_leaf_ix;
                    for i in 0..group.span {
                        if current_leaf_ix + i < self.col_groups.len() {
                            width += self.col_groups[current_leaf_ix + i].width;
                        }
                    }
                    current_leaf_ix += group.span;
                    cell_row.push(HeaderCell {
                        label: group.label.clone(),
                        width,
                        col_span: group.span,
                        is_leaf: false,
                        leaf_col_ix: None,
                        start_leaf_col_ix,
                    });
                }
                layout.push(cell_row);
            }
        }

        let mut leaf_row = Vec::with_capacity(self.col_groups.len());
        for (ix, group) in self.col_groups.iter().enumerate() {
            leaf_row.push(HeaderCell {
                label: self.delegate.column_name(ix, cx),
                width: group.width,
                col_span: 1,
                is_leaf: true,
                leaf_col_ix: Some(ix),
                start_leaf_col_ix: ix,
            });
        }
        layout.push(leaf_row);

        self.header_layout = layout;
    }

    fn fixed_left_cols_count(&self) -> usize {
        if !self.col_fixed {
            return 0;
        }

        self.col_groups
            .iter()
            .filter(|col| col.column.fixed == Some(ColumnFixed::Left))
            .count()
    }

    fn page_item_count(&self) -> usize {
        let row_height = self.options.size.table_row_height();
        let height = self.bounds.size.height;
        let count = (height / row_height).floor() as usize;
        count.saturating_sub(1).max(1)
    }

    fn on_row_right_click(
        &mut self,
        _event: &MouseDownEvent,
        row_ix: Option<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.right_clicked_row = row_ix;
        self.right_clicked_background = false;
        self.right_clicked_cell = None;
        cx.emit(TableEvent::RightClickedRow(row_ix));
        #[cfg(windows)]
        if _event.modifiers.shift {
            cx.stop_propagation();
            cx.emit(TableEvent::NativeContextMenuRequested(row_ix));
        }
    }

    fn on_cell_right_click(
        &mut self,
        _: &MouseDownEvent,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.cell_selectable {
            return;
        }

        cx.stop_propagation();
        self.right_clicked_cell = Some((row_ix, col_ix));
        self.right_clicked_row = None;
        cx.emit(TableEvent::RightClickedCell(row_ix, col_ix));
    }

    fn on_row_left_click(
        &mut self,
        e: &ClickEvent,
        row_ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.row_selectable {
            return;
        }

        self.set_selected_row(row_ix, cx);
        cx.emit(TableEvent::RowClicked {
            row_ix,
            modifiers: e.modifiers(),
            click_count: e.click_count(),
        });

        if e.click_count() == 2 {
            cx.emit(TableEvent::DoubleClickedRow(row_ix));
        }
    }

    fn on_col_head_click(&mut self, col_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Finder-style: a plain click anywhere on a sortable column
        // header cycles its sort: you don't have to hit the small sort
        // icon. `perform_sort` no-ops on non-sortable columns, and the
        // icon's own click stops propagation so it doesn't double-toggle
        // back through here.
        self.perform_sort(col_ix, window, cx);

        if !self.col_selectable {
            return;
        }

        let Some(col_group) = self.col_groups.get(col_ix) else {
            return;
        };

        if !col_group.column.selectable {
            return;
        }

        self.set_selected_col(col_ix, cx)
    }

    fn on_cell_click(
        &mut self,
        e: &ClickEvent,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.cell_selectable {
            return;
        }

        cx.stop_propagation();

        let is_double_click = e.click_count() == 2;

        // When the row selector column is hidden, a single click on the
        // already-selected cell escalates the selection to the entire row,
        // giving users a way to pick rows without the dedicated selector column.
        // Double-clicks are passed through to `DoubleClickedCell` and never
        // trigger the escalation.
        let is_reselect =
            self.selection_mode.is_cell() && self.selected_cell == Some((row_ix, col_ix));
        let should_escalate_to_row =
            !self.row_selector && self.row_selectable && is_reselect && !is_double_click;
        if should_escalate_to_row {
            self.set_selected_row(row_ix, cx);
            return;
        }

        self.set_selected_cell(row_ix, col_ix, cx);

        if is_double_click {
            cx.emit(TableEvent::DoubleClickedCell(row_ix, col_ix));
        }
    }

    fn has_selection(&self) -> bool {
        self.selected_row.is_some() || self.selected_col.is_some() || self.selected_cell.is_some()
    }

    pub(super) fn action_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.clear_selection(cx);
            return;
        }
        cx.propagate();
    }

    pub(super) fn action_select_prev(
        &mut self,
        _: &SelectUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows_count = self.delegate.rows_count(cx);
        if rows_count < 1 {
            return;
        }

        // Cell selection mode: move up within the same column
        if self.selection_mode.is_cell() {
            if let Some((row_ix, col_ix)) = self.selected_cell {
                let new_row = if row_ix > 0 {
                    row_ix.saturating_sub(1)
                } else if self.loop_selection {
                    rows_count.saturating_sub(1)
                } else {
                    row_ix
                };
                self.set_selected_cell(new_row, col_ix, cx);
            } else {
                // No cell selected, select first cell
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Row selection mode
        let mut selected_row = self.selected_row.unwrap_or(0);
        if selected_row > 0 {
            selected_row = selected_row.saturating_sub(1);
        } else {
            if self.loop_selection {
                selected_row = rows_count.saturating_sub(1);
            }
        }

        self.set_selected_row(selected_row, cx);
        cx.emit(TableEvent::LeadMoved {
            row_ix: selected_row,
            modifiers: window.modifiers(),
        });
    }

    pub(super) fn action_select_next(
        &mut self,
        _: &SelectDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows_count = self.delegate.rows_count(cx);
        if rows_count < 1 {
            return;
        }

        // Cell selection mode: move down within the same column
        if self.selection_mode.is_cell() {
            if let Some((row_ix, col_ix)) = self.selected_cell {
                let new_row = if row_ix < rows_count.saturating_sub(1) {
                    row_ix + 1
                } else if self.loop_selection {
                    0
                } else {
                    row_ix
                };
                self.set_selected_cell(new_row, col_ix, cx);
            } else {
                // No cell selected, select first cell
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Row selection mode
        let selected_row = match self.selected_row {
            Some(selected_row) if selected_row < rows_count.saturating_sub(1) => selected_row + 1,
            Some(selected_row) => {
                if self.loop_selection {
                    0
                } else {
                    selected_row
                }
            }
            _ => 0,
        };

        self.set_selected_row(selected_row, cx);
        cx.emit(TableEvent::LeadMoved {
            row_ix: selected_row,
            modifiers: window.modifiers(),
        });
    }

    pub(super) fn action_select_first_column(
        &mut self,
        _: &SelectFirst,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Cell selection mode: move to first cell in current row
        if self.selection_mode.is_cell() {
            if let Some((row_ix, _)) = self.selected_cell {
                self.set_selected_cell(row_ix, 0, cx);
            } else {
                // No cell selected, select first cell of first row
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Column selection mode
        self.set_selected_col(0, cx);
    }

    pub(super) fn action_select_last_column(
        &mut self,
        _: &SelectLast,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns_count = self.delegate.columns_count(cx);

        // Cell selection mode: move to last cell in current row
        if self.selection_mode.is_cell() {
            if let Some((row_ix, _)) = self.selected_cell {
                self.set_selected_cell(row_ix, columns_count.saturating_sub(1), cx);
            } else {
                // No cell selected, select last cell of first row
                self.set_selected_cell(0, columns_count.saturating_sub(1), cx);
            }
            return;
        }

        // Column selection mode
        self.set_selected_col(columns_count.saturating_sub(1), cx);
    }

    pub(super) fn action_select_page_up(
        &mut self,
        _: &SelectPageUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let step = self.page_item_count();

        // Cell selection mode: move up by page within the same column
        if self.selection_mode.is_cell() {
            if let Some((row_ix, col_ix)) = self.selected_cell {
                let target = row_ix.saturating_sub(step);
                self.set_selected_cell(target, col_ix, cx);
            } else {
                // No cell selected, select first cell
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Row selection mode
        let current = self.selected_row.unwrap_or(0);
        let target = current.saturating_sub(step);
        self.set_selected_row(target, cx);
        cx.emit(TableEvent::LeadMoved {
            row_ix: target,
            modifiers: window.modifiers(),
        });
    }

    pub(super) fn action_select_page_down(
        &mut self,
        _: &SelectPageDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows_count = self.delegate.rows_count(cx);
        if rows_count == 0 {
            return;
        }

        let step = self.page_item_count();

        // Cell selection mode: move down by page within the same column
        if self.selection_mode.is_cell() {
            if let Some((row_ix, col_ix)) = self.selected_cell {
                let max_row = rows_count.saturating_sub(1);
                let target = (row_ix + step).min(max_row);
                self.set_selected_cell(target, col_ix, cx);
            } else {
                // No cell selected, select first cell
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Row selection mode
        let current = self.selected_row.unwrap_or(0);
        let max_row = rows_count.saturating_sub(1);
        let target = (current + step).min(max_row);
        self.set_selected_row(target, cx);
        cx.emit(TableEvent::LeadMoved {
            row_ix: target,
            modifiers: window.modifiers(),
        });
    }

    pub(super) fn action_select_prev_col(
        &mut self,
        _: &SelectPrevColumn,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns_count = self.delegate.columns_count(cx);

        // Cell selection mode: move left within the same row
        if self.selection_mode.is_cell() {
            if let Some((row_ix, col_ix)) = self.selected_cell {
                let new_col = if col_ix > 0 {
                    col_ix.saturating_sub(1)
                } else if self.loop_selection {
                    columns_count.saturating_sub(1)
                } else {
                    col_ix
                };
                self.set_selected_cell(row_ix, new_col, cx);
            } else {
                // No cell selected, select first cell
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Column selection mode
        let mut selected_col = self.selected_col.unwrap_or(0);
        if selected_col > 0 {
            selected_col = selected_col.saturating_sub(1);
        } else {
            if self.loop_selection {
                selected_col = columns_count.saturating_sub(1);
            }
        }
        self.set_selected_col(selected_col, cx);
    }

    pub(super) fn action_select_next_col(
        &mut self,
        _: &SelectNextColumn,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns_count = self.delegate.columns_count(cx);

        // Cell selection mode: move right within the same row
        if self.selection_mode.is_cell() {
            if let Some((row_ix, col_ix)) = self.selected_cell {
                let new_col = if col_ix < columns_count.saturating_sub(1) {
                    col_ix + 1
                } else if self.loop_selection {
                    0
                } else {
                    col_ix
                };
                self.set_selected_cell(row_ix, new_col, cx);
            } else {
                // No cell selected, select first cell
                self.set_selected_cell(0, 0, cx);
            }
            return;
        }

        // Column selection mode
        let mut selected_col = self.selected_col.unwrap_or(0);
        if selected_col < columns_count.saturating_sub(1) {
            selected_col += 1;
        } else {
            if self.loop_selection {
                selected_col = 0;
            }
        }

        self.set_selected_col(selected_col, cx);
    }

    /// Scroll table when mouse position is near the edge of the table bounds.
    fn scroll_table_by_col_resizing(
        &mut self,
        mouse_position: Point<Pixels>,
        col_group: &ColGroup,
    ) {
        // Do nothing if pos out of the table bounds right for avoid scroll to the right.
        if mouse_position.x > self.bounds.right() {
            return;
        }

        let mut offset = self.horizontal_scroll_handle.offset();
        let col_bounds = col_group.bounds;

        if mouse_position.x < self.bounds.left()
            && col_bounds.right() < self.bounds.left() + px(20.)
        {
            offset.x += px(1.);
        } else if mouse_position.x > self.bounds.right()
            && col_bounds.right() > self.bounds.right() - px(20.)
        {
            offset.x -= px(1.);
        }

        self.horizontal_scroll_handle.set_offset(offset);
    }

    /// Auto-scroll the row list vertically when a drag hovers near the
    /// top or bottom edge of the table, so a file dragged onto the list
    /// can reach rows that are currently scrolled off-screen (the file
    /// list's `ExternalPaths` drags drive this). Mirrors the horizontal
    /// `scroll_table_by_col_resizing` edge-scroll, against the vertical
    /// `UniformListScrollHandle`'s base offset.
    fn scroll_list_by_drag(&mut self, mouse_position: Point<Pixels>) {
        const EDGE: f32 = 32.0;
        const TICK: Duration = Duration::from_millis(16);
        const MAX_ELAPSED: Duration = Duration::from_millis(50);
        const MAX_SPEED_PX_PER_SECOND: f32 = 840.0;

        let bounds = self.bounds;
        // Only act while the pointer is within the table's vertical span.
        if mouse_position.y < bounds.top() || mouse_position.y > bounds.bottom() {
            self.drag_scroll_tick = None;
            return;
        }

        // Direction and velocity both come from the edge zone. At its inner
        // boundary scrolling is gentle; at the physical edge it reaches the
        // old 14 px / 60 Hz rate. No edge means reset the clock so re-entry
        // cannot accumulate a large stale delta.
        let top_dist = f32::from(mouse_position.y - bounds.top());
        let bottom_dist = f32::from(bounds.bottom() - mouse_position.y);
        let direction_and_strength = if top_dist < EDGE {
            Some((1.0, 1.0 - top_dist.max(0.0) / EDGE))
        } else if bottom_dist < EDGE {
            Some((-1.0, 1.0 - bottom_dist.max(0.0) / EDGE))
        } else {
            None
        };
        let Some((direction, strength)) = direction_and_strength else {
            self.drag_scroll_tick = None;
            return;
        };

        let now = Instant::now();
        let elapsed = match self.drag_scroll_tick {
            Some(previous) => now.saturating_duration_since(previous),
            // Preserve immediate feedback on first entering the hot zone.
            None => TICK,
        };
        if elapsed < TICK {
            return;
        }
        self.drag_scroll_tick = Some(now);
        let elapsed = elapsed.min(MAX_ELAPSED).as_secs_f32();
        let step = px(MAX_SPEED_PX_PER_SECOND * elapsed * strength.max(0.15));

        let scroll = self.vertical_scroll_handle.0.borrow();
        let mut offset = scroll.base_handle.offset();
        if direction > 0.0 {
            // Near the top: reveal earlier rows (offset.y toward 0).
            offset.y = (offset.y + step).min(px(0.));
        } else {
            // Near the bottom: reveal later rows (offset.y more negative).
            offset.y -= step;
        }
        scroll.base_handle.set_offset(offset);
    }

    /// Live column widths in display order (col_groups carry the
    /// drag-resized values; `delegate.columns[..].width` only holds
    /// the construction seed). Fork addition: backs column
    /// order/width persistence in the host shell.
    pub fn col_widths(&self) -> Vec<Pixels> {
        self.col_groups.iter().map(|g| g.width).collect()
    }

    /// The `ix`` is the index of the col to resize,
    /// and the `size` is the new size for the col.
    fn resize_cols(&mut self, ix: usize, size: Pixels, _: &mut Window, cx: &mut Context<Self>) {
        if !self.col_resizable {
            return;
        }

        let mut changed = false;
        if let Some(col_group) = self.col_groups.get_mut(ix) {
            if col_group.is_resizable() {
                let new_width = size.clamp(col_group.column.min_width, col_group.column.max_width);
                if col_group.width != new_width {
                    col_group.width = new_width;
                    changed = true;
                }
            }
        }

        if changed {
            self.update_header_layout(cx);
            cx.notify();
        }
    }

    /// How many rows to measure when auto-fitting a column to its
    /// content (double-click the resize handle). Shaping text is
    /// CPU-only but not free, so a giant folder measures a bounded
    /// window of rows rather than every one: the visible content is
    /// what the fit is really for, and the user can still drag to tune.
    const AUTOFIT_SAMPLE_ROWS: usize = 500;

    /// Finder-style "fit column to content": measure the widest cell
    /// text in column `ix` (header + a bounded sample of rows via the
    /// delegate's `cell_text`) and set the column width to it plus cell
    /// padding, clamped to the column's min/max. A one-off triggered by
    /// double-clicking the resize handle, so the measurement cost is
    /// off the hot render path.
    fn autofit_col(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.col_resizable {
            return;
        }
        let Some(col_group) = self.col_groups.get(ix) else {
            return;
        };
        if !col_group.is_resizable() {
            return;
        }
        let header = self.delegate.column_name(ix, cx);

        // Measure at the sizes the table paints at: the header in the
        // table's own tier, the cells in the tier the delegate reports
        // for this column. The ambient window text style is the 16px
        // root size, which overshoots a dense column by a third.
        let font = window.text_style().font();
        let rem_size = window.rem_size();
        let header_size = crate::text::tier_rems(crate::text::TextSize::Sm).to_pixels(rem_size);
        let cell_size =
            crate::text::tier_rems(self.delegate.autofit_text_size(ix, cx)).to_pixels(rem_size);
        let color = cx.theme().foreground;
        let text_system = window.text_system().clone();
        let measure = |s: &str, font_size: Pixels| -> Pixels {
            // cell_text is single-line, but guard against stray newlines.
            let line = s.lines().next().unwrap_or("");
            if line.is_empty() {
                return px(0.0);
            }
            let run = TextRun {
                len: line.len(),
                font: font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            text_system
                .shape_line(
                    SharedString::from(line.to_string()),
                    font_size,
                    &[run],
                    None,
                )
                .width
        };

        // The header also carries its sort glyph (12px icon + 2px
        // padding each side) when the column sorts.
        let sort_icon = if self.sortable && col_group.column.sort.is_some() {
            px(16.0)
        } else {
            px(0.0)
        };
        let mut widest = measure(&header, header_size) + sort_icon;
        let rows = self.delegate.rows_count(cx).min(Self::AUTOFIT_SAMPLE_ROWS);
        for row_ix in 0..rows {
            let text = self.delegate.cell_text(row_ix, ix, cx);
            let w = measure(&text, cell_size);
            if w > widest {
                widest = w;
            }
        }

        // Add the cell's horizontal padding (both sides), any non-text
        // decoration the delegate reserves for this column (leading
        // icons, trailing badges), plus a small breathing fudge so the
        // widest glyph isn't flush to the edge.
        let padding = self.options.size.table_cell_padding();
        let extra = self.delegate.autofit_extra(ix, cx);
        let target = widest + padding.left + padding.right + extra + px(6.0);
        self.resize_cols(ix, target, window, cx);

        let new_widths = self.col_groups.iter().map(|g| g.width).collect();
        cx.emit(TableEvent::ColumnWidthsChanged(new_widths));
    }

    fn perform_sort(&mut self, col_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sortable {
            return;
        }

        let sort = self.col_groups.get(col_ix).and_then(|g| g.column.sort);
        if sort.is_none() {
            return;
        }

        let sort = sort.unwrap();
        let sort = match sort {
            ColumnSort::Ascending => ColumnSort::Default,
            ColumnSort::Descending => ColumnSort::Ascending,
            ColumnSort::Default => ColumnSort::Descending,
        };

        for (ix, col_group) in self.col_groups.iter_mut().enumerate() {
            if ix == col_ix {
                col_group.column.sort = Some(sort);
            } else {
                if col_group.column.sort.is_some() {
                    col_group.column.sort = Some(ColumnSort::Default);
                }
            }
        }

        self.delegate_mut().perform_sort(col_ix, sort, window, cx);

        cx.notify();
    }

    fn move_column(
        &mut self,
        col_ix: usize,
        to_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if col_ix == to_ix {
            return;
        }

        self.delegate.move_column(col_ix, to_ix, window, cx);
        let col_group = self.col_groups.remove(col_ix);
        self.col_groups.insert(to_ix, col_group);

        cx.emit(TableEvent::MoveColumn(col_ix, to_ix));
        cx.notify();
    }

    /// Dispatch delegate's `load_more` method when the visible range is near the end.
    fn load_more_if_need(
        &mut self,
        rows_count: usize,
        visible_end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let threshold = self.delegate.load_more_threshold();
        // Securely handle subtract logic to prevent attempt to subtract with overflow
        if visible_end >= rows_count.saturating_sub(threshold) {
            if !self.delegate.has_more(cx) {
                return;
            }

            self._load_more_task = cx.spawn_in(window, async move |view, window| {
                _ = view.update_in(window, |view, window, cx| {
                    view.delegate.load_more(window, cx);
                });
            });
        }
    }

    fn update_visible_range_if_need(
        &mut self,
        visible_range: Range<usize>,
        axis: Axis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Skip when visible range is only 1 item.
        // The visual_list will use first item to measure.
        if visible_range.len() <= 1 {
            return;
        }

        if axis == Axis::Vertical {
            if self.visible_range.rows == visible_range {
                return;
            }
            self.delegate_mut()
                .visible_rows_changed(visible_range.clone(), window, cx);
            self.visible_range.rows = visible_range;
        } else {
            if self.visible_range.cols == visible_range {
                return;
            }
            self.delegate_mut()
                .visible_columns_changed(visible_range.clone(), window, cx);
            self.visible_range.cols = visible_range;
        }
    }

    fn render_cell(
        &self,
        _row_ix: Option<usize>,
        col_ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Div {
        let Some(col_group) = self.col_groups.get(col_ix) else {
            return div();
        };

        let col_width = col_group.width;
        let col_padding = col_group.column.paddings;

        div()
            .w(col_width)
            .h_full()
            .flex_shrink_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .table_cell_size(self.options.size)
            .map(|this| match col_padding {
                Some(padding) => this
                    .pl(padding.left)
                    .pr(padding.right)
                    .pt(padding.top)
                    .pb(padding.bottom),
                None => this,
            })
    }

    /// Show Column selection style, when the column is selected and the selection state is Column.
    /// Note: When a cell is selected, column selection style is not shown.
    fn render_col_wrap(
        &self,
        _row_ix: Option<usize>,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let el = h_flex().h_full();
        let selectable = self.col_selectable
            && self
                .col_groups
                .get(col_ix)
                .map(|col_group| col_group.column.selectable)
                .unwrap_or(false);

        // Don't show column selection if a cell is selected
        if self.selection_mode.is_cell() {
            return el;
        }

        if selectable && self.selected_col == Some(col_ix) && self.selection_mode.is_column() {
            el.bg(cx.theme().table_active)
        } else {
            el
        }
    }

    fn render_resize_handle(
        &self,
        ix: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let resizable = self.col_resizable
            && self
                .col_groups
                .get(ix)
                .map(|col| col.is_resizable())
                .unwrap_or(false);
        if !resizable {
            return div().into_any_element();
        }

        let group_id = SharedString::from(format!("resizable-handle:{}", ix));

        h_flex()
            .id(("resizable-handle", ix))
            .group(group_id.clone())
            .occlude()
            .cursor_col_resize()
            .h_full()
            .w(RESIZE_GRIP_BEFORE)
            .ml(-RESIZE_GRIP_BEFORE)
            .justify_end()
            .items_center()
            .child(
                div()
                    .h_full()
                    .justify_center()
                    .bg(cx.theme().table_row_border)
                    .group_hover(&group_id, |this| this.bg(cx.theme().border).h_full())
                    .w(px(1.)),
            )
            .on_drag_move(
                cx.listener(move |view, e: &DragMoveEvent<ResizeColumn>, window, cx| {
                    match e.drag(cx) {
                        ResizeColumn((entity_id, ix)) => {
                            if cx.entity_id() != *entity_id {
                                return;
                            }

                            // sync col widths into real widths
                            // TODO: Consider to remove this, this may not need now.
                            // for (_, col_group) in view.col_groups.iter_mut().enumerate() {
                            //     col_group.width = col_group.bounds.size.width;
                            // }

                            let ix = *ix;
                            view.resizing_col = Some(ix);

                            let col_group = view
                                .col_groups
                                .get(ix)
                                .expect("BUG: invalid col index")
                                .clone();

                            view.resize_cols(
                                ix,
                                e.event.position.x - col_group.bounds.left(),
                                window,
                                cx,
                            );

                            // scroll the table if the drag is near the edge
                            view.scroll_table_by_col_resizing(e.event.position, &col_group);
                        }
                    };
                }),
            )
            .on_drag(ResizeColumn((cx.entity_id(), ix)), |drag, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| drag.clone())
            })
            // Double-click the separator to fit the column to its
            // content, like Finder. A plain double-click never crosses
            // the drag threshold, so it doesn't fight the resize drag.
            .on_click(cx.listener(move |view, e: &ClickEvent, window, cx| {
                if e.click_count() >= 2 {
                    cx.stop_propagation();
                    view.autofit_col(ix, window, cx);
                }
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    if view.resizing_col.is_none() {
                        return;
                    }

                    view.resizing_col = None;

                    let new_widths = view.col_groups.iter().map(|g| g.width).collect();
                    cx.emit(TableEvent::ColumnWidthsChanged(new_widths));
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    /// The part of the previous column's resize grip that reaches into
    /// this header cell, so the separator can be grabbed from either side
    /// of the rule. Drag moves and the release are handled by the trailing
    /// handles (`render_resize_handle`), which listen window-wide.
    fn render_leading_resize_grip(&self, col_ix: usize, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let ix = col_ix.checked_sub(1)?;
        if !self.col_resizable || !self.col_groups.get(ix)?.is_resizable() {
            return None;
        }
        Some(
            div()
                .id(("resizable-handle-lead", ix))
                .occlude()
                .cursor_col_resize()
                .absolute()
                .top_0()
                .left_0()
                .h_full()
                .w(RESIZE_GRIP_AFTER)
                .on_drag(ResizeColumn((cx.entity_id(), ix)), |drag, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| drag.clone())
                })
                .on_click(cx.listener(move |view, e: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    if e.click_count() >= 2 {
                        view.autofit_col(ix, window, cx);
                    }
                })),
        )
    }

    /// Render the row selector cell (when cell_selectable is enabled)
    fn render_row_selector_cell(
        &self,
        row_ix: usize,
        is_head: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("row-selector", row_ix))
            .w_3()
            .h_full()
            .border_r_1()
            .border_color(cx.theme().table_row_border)
            .bg(cx.theme().table_head)
            .flex_shrink_0()
            .table_cell_size(self.options.size)
            .when(!is_head, |this| {
                this.when(self.row_selectable, |this| {
                    this.on_click(cx.listener(move |table, _, _window, cx| {
                        table.set_selected_row(row_ix, cx);
                    }))
                })
            })
    }

    fn render_sort_icon(
        &self,
        col_ix: usize,
        col_group: &ColGroup,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.sortable {
            return None;
        }

        let Some(sort) = col_group.column.sort else {
            return None;
        };

        let (icon, is_on) = match sort {
            ColumnSort::Ascending => (IconName::SortAscending, true),
            ColumnSort::Descending => (IconName::SortDescending, true),
            ColumnSort::Default => (IconName::ChevronsUpDown, false),
        };

        Some(
            div()
                .id(("icon-sort", col_ix))
                .p(px(2.))
                .rounded(cx.theme().radius / 2.)
                .map(|this| match is_on {
                    true => this,
                    false => this.opacity(0.5),
                })
                .hover(|this| this.bg(cx.theme().secondary).opacity(0.7))
                .active(|this| this.bg(cx.theme().secondary_active).opacity(1.))
                .on_click(cx.listener(move |table, _, window, cx| {
                    // The whole header cell is now clickable for sort
                    // (see `on_col_head_click`); stop the click here so
                    // it doesn't bubble up and toggle the sort twice.
                    cx.stop_propagation();
                    table.perform_sort(col_ix, window, cx)
                }))
                .child(
                    Icon::new(icon)
                        .size_3()
                        .text_color(cx.theme().secondary_foreground),
                ),
        )
    }

    /// Render the column header.
    /// The children must be one by one items.
    /// Because the horizontal scroll handle will use the child_item_bounds to
    /// calculate the item position for itself's `scroll_to_item` method.
    fn render_th(&mut self, col_ix: usize, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let entity_id = cx.entity_id();
        let col_group = self.col_groups.get(col_ix).expect("BUG: invalid col index");

        let movable = self.col_movable && col_group.column.movable;
        let paddings = col_group.column.paddings;
        let name = self.delegate.column_name(col_ix, cx);

        h_flex()
            .relative()
            .h_full()
            .child(
                self.render_cell(None, col_ix, window, cx)
                    .id(("col-header", col_ix))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.on_col_head_click(col_ix, window, cx);
                    }))
                    .child(
                        h_flex()
                            .size_full()
                            .justify_between()
                            .items_center()
                            .child(self.delegate.render_th(col_ix, window, cx))
                            .when_some(paddings, |this, paddings| {
                                // Leave right space for the sort icon, if this column have custom padding
                                let offset_pr =
                                    self.options.size.table_cell_padding().right - paddings.right;
                                this.pr(offset_pr.max(px(0.)))
                            })
                            .children(self.render_sort_icon(col_ix, &col_group, window, cx)),
                    )
                    .when(movable, |this| {
                        this.on_drag(
                            DragColumn {
                                entity_id,
                                col_ix,
                                name,
                                width: col_group.width,
                            },
                            |drag, _, _, cx| {
                                cx.stop_propagation();
                                cx.new(|_| drag.clone())
                            },
                        )
                        .drag_over::<DragColumn>(|this, _, _, cx| {
                            this.rounded_l_none()
                                .border_l_2()
                                .border_r_0()
                                .border_color(cx.theme().drag_border)
                        })
                        .on_drop(cx.listener(
                            move |table, drag: &DragColumn, window, cx| {
                                // If the drag col is not the same as the drop col, then swap the cols.
                                if drag.entity_id != cx.entity_id() {
                                    return;
                                }

                                table.move_column(drag.col_ix, col_ix, window, cx);
                            },
                        ))
                    }),
            )
            // resize handle
            .child(self.render_resize_handle(col_ix, window, cx))
            .children(self.render_leading_resize_grip(col_ix, cx))
            // to save the bounds of this col.
            .on_prepaint({
                let view = cx.entity().clone();
                move |bounds, _, cx| view.update(cx, |r, _| r.col_groups[col_ix].bounds = bounds)
            })
    }

    /// Compute the visible non-fixed leaf-column range for header rendering.
    ///
    /// Returns `(visible_range, left_spacer_width)` where:
    /// - `visible_range` is the column-index range that should be rendered.
    /// - `left_spacer_width` is the total width of the off-screen left columns,
    ///   used as a spacer div to keep visible columns at the correct position.
    ///
    /// On the first frame `self.bounds` is zero, so a fallback that covers all
    /// columns is returned to avoid a blank header on initial paint.
    fn calculate_visible_leaf_col_range(
        &self,
        left_columns_count: usize,
    ) -> (Range<usize>, Pixels) {
        let total_cols = self.col_groups.len();

        if self.bounds.size.width == px(0.) {
            return (left_columns_count..total_cols, px(0.));
        }

        let fixed_width = self.fixed_head_cols_bounds.size.width;
        let available_width = (self.bounds.size.width - fixed_width).max(px(0.));
        // The scroll handle offset is negative when scrolled right; negate it
        // to obtain a positive distance from the left edge of the scroll area.
        let scroll_x = (-self.horizontal_scroll_handle.offset().x).max(px(0.));

        // Walk left-to-right through non-fixed columns to find the first one
        // whose right edge enters the viewport. The accumulated width of the
        // skipped columns becomes the left spacer width.
        let mut range_start = left_columns_count;
        let mut left_spacer = px(0.);
        let mut cumulative = px(0.);
        for i in left_columns_count..total_cols {
            let right_edge = cumulative + self.col_groups[i].width;
            if right_edge > scroll_x {
                range_start = i;
                left_spacer = cumulative;
                break;
            }
            cumulative = right_edge;
        }

        // Continue from `range_start` (skipping already-scanned columns) to
        // find the last column still within the viewport. The 200 px overdraw
        // buffer prevents a visible flash when the user scrolls quickly.
        let right_bound = scroll_x + available_width + px(200.);
        let mut range_end = total_cols;
        let mut cumulative = left_spacer; // already summed widths before `range_start`
        for i in range_start..total_cols {
            cumulative += self.col_groups[i].width;
            if cumulative > right_bound {
                range_end = (i + 1).min(total_cols);
                break;
            }
        }

        (range_start..range_end, left_spacer)
    }

    fn render_table_header(
        &mut self,
        left_columns_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let view = cx.entity().clone();
        let horizontal_scroll_handle = self.horizontal_scroll_handle.clone();
        // Whether the delegate wants a right-click menu on the header
        // (column show/hide + reset for the file list). Computed up front
        // so the chain can branch its element type once.
        let has_header_menu = self.delegate.header_has_menu(cx);

        // Header leaf-column virtualization.
        //
        // `render_th` creates interactive elements with resize-handle listeners.
        // Calling it for every column every frame is O(n) in column count; with
        // 1000+ columns this alone drops FPS below 60 even in release mode.
        //
        // We restrict rendering to the columns currently visible inside the
        // overflow-scroll viewport, surrounding them with inert spacer divs:
        //
        //   [left_spacer] [visible columns…] [right_spacer] [last_empty_col]
        //
        // The spacers preserve the flex container's total content width so that
        // the scrollbar range stays correct.
        let total_cols = self.col_groups.len();
        let (visible_col_range, left_spacer) =
            self.calculate_visible_leaf_col_range(left_columns_count);

        let layout_len = self.header_layout.len();

        // Reset fixed head columns bounds, if no fixed columns are present
        if left_columns_count == 0 {
            self.fixed_head_cols_bounds = Bounds::default();
        }

        let mut header = self.delegate_mut().render_header(window, cx);
        let style = header.style().clone();
        let layout = self.header_layout.clone();

        header
            .h_flex()
            .w_full()
            .flex_shrink_0()
            .bg(cx.theme().table_head)
            .text_color(cx.theme().table_head_foreground)
            .refine_style(&style)
            // Un-flag the capture-phase "background right-click" (see
            // `render`): the header owns its clicks: its own `.context_menu`
            // below decides whether a menu opens, so the table's background
            // menu must not also fire here.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, _| {
                    this.right_clicked_background = false;
                }),
            )
            .when(self.cell_selectable && self.row_selector, |this| {
                this.child(self.render_row_selector_cell(0, true, cx))
            })
            .when(left_columns_count > 0, |this| {
                let view = view.clone();
                // Render left fixed columns
                this.child(
                    h_flex()
                        .relative()
                        .h_full()
                        .bg(cx.theme().table_head)
                        .child(v_flex().min_w_full().flex_shrink_0().children(
                            layout.iter().enumerate().map(|(_row_ix, row_cells)| {
                                h_flex()
                                    .min_w_full()
                                    .h(self.options.size.table_row_height())
                                    .border_b_1()
                                    .border_color(cx.theme().border)
                                    .children(row_cells.iter().filter_map(|cell| {
                                        if cell.start_leaf_col_ix < left_columns_count {
                                            if cell.is_leaf {
                                                if let Some(ix) = cell.leaf_col_ix {
                                                    return Some(
                                                        self.render_th(ix, window, cx)
                                                            .into_any_element(),
                                                    );
                                                }
                                            } else {
                                                return Some(
                                                    self.delegate_mut()
                                                        .render_group_th(
                                                            &cell.label,
                                                            cell.col_span,
                                                            cell.width,
                                                            window,
                                                            cx,
                                                        )
                                                        .into_any_element(),
                                                );
                                            }
                                        }
                                        None
                                    }))
                            }),
                        ))
                        .child(
                            // Fixed columns border
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .bottom_0()
                                .w_0()
                                .flex_shrink_0()
                                .border_r_1()
                                .border_color(cx.theme().border),
                        )
                        .on_prepaint(move |bounds, _, cx| {
                            view.update(cx, |r, _| r.fixed_head_cols_bounds = bounds)
                        }),
                )
            })
            .child(
                // Columns
                h_flex()
                    .id("table-head")
                    .size_full()
                    .overflow_scroll()
                    .relative()
                    .track_scroll(&horizontal_scroll_handle)
                    .bg(cx.theme().table_head)
                    .child(v_flex().min_w_full().flex_shrink_0().children(
                        layout.iter().enumerate().map(|(row_ix, row_cells)| {
                            let is_leaf_row = row_ix + 1 == layout_len;
                            h_flex()
                                .min_w_full()
                                .h(self.options.size.table_row_height())
                                .border_b_1()
                                .border_color(cx.theme().border)
                                .map(|this| {
                                    if is_leaf_row {
                                        // Leaf row: apply the spacer virtualization pattern.
                                        // Only columns in `visible_range` are rendered; the two
                                        // spacer divs preserve the container's total content width
                                        // so the scrollbar range stays correct.
                                        this.when(left_spacer > px(0.), |r| {
                                            r.child(div().w(left_spacer).h_full().flex_shrink_0())
                                        })
                                        .children(row_cells.iter().filter_map(|cell| {
                                            if cell.is_leaf {
                                                let ix = cell.leaf_col_ix?;
                                                if !visible_col_range.contains(&ix) {
                                                    return None;
                                                }
                                                Some(
                                                    self.render_th(ix, window, cx)
                                                        .into_any_element(),
                                                )
                                            } else {
                                                None
                                            }
                                        }))
                                        .when(visible_col_range.end < total_cols, |r| {
                                            let right_spacer: Pixels = self.col_groups
                                                [visible_col_range.end..total_cols]
                                                .iter()
                                                .map(|g| g.width)
                                                .sum();
                                            r.child(div().w(right_spacer).h_full().flex_shrink_0())
                                        })
                                        .child(self.delegate.render_last_empty_col(window, cx))
                                    } else {
                                        // Group header rows have far fewer cells (one per group),
                                        // so the cost of rendering all of them is negligible.
                                        this.children(row_cells.iter().filter_map(|cell| {
                                            if cell.start_leaf_col_ix >= left_columns_count {
                                                if cell.is_leaf {
                                                    if let Some(ix) = cell.leaf_col_ix {
                                                        return Some(
                                                            self.render_th(ix, window, cx)
                                                                .into_any_element(),
                                                        );
                                                    }
                                                } else {
                                                    return Some(
                                                        self.delegate_mut()
                                                            .render_group_th(
                                                                &cell.label,
                                                                cell.col_span,
                                                                cell.width,
                                                                window,
                                                                cx,
                                                            )
                                                            .into_any_element(),
                                                    );
                                                }
                                            }
                                            None
                                        }))
                                        .child(self.delegate.render_last_empty_col(window, cx))
                                    }
                                })
                        }),
                    )),
            )
            .map(|this| {
                if has_header_menu {
                    let view = view.clone();
                    this.fitted_context_menu(
                        move |menu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                            view.update(cx, |state, cx| {
                                state.delegate_mut().header_context_menu(menu, window, cx)
                            })
                        },
                    )
                    .into_any_element()
                } else {
                    this.into_any_element()
                }
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_table_row(
        &mut self,
        row_ix: usize,
        rows_count: usize,
        left_columns_count: usize,
        col_sizes: Rc<Vec<gpui::Size<Pixels>>>,
        columns_count: usize,
        is_filled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let horizontal_scroll_handle = self.horizontal_scroll_handle.clone();
        let is_stripe_row = self.options.stripe && !row_ix.is_multiple_of(2);
        let is_selected = self.selected_row == Some(row_ix);
        let view = cx.entity().clone();
        let row_height = self.options.size.table_row_height();

        if row_ix < rows_count {
            let is_last_row = row_ix + 1 == rows_count;
            let need_render_border = is_selected || !is_last_row || !is_filled;

            let mut tr = self.delegate.render_tr(row_ix, window, cx);
            let extra_hover = self.delegate.render_tr_hover(row_ix, window, cx);
            let style = tr.style().clone();

            tr.h_flex()
                .w_full()
                .h(row_height)
                // Clicking a row must not start gpui-component's
                // window-level text selection, without this opt-out the
                // press anchors a selection that then "follows" the mouse
                // onto a TextView (e.g. the preview pane), selecting text
                // as if you'd clicked there. Same mechanism `Button` and
                // `Input` use. Doesn't stop propagation, so the row's own
                // click/selection handling is unaffected.
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    gpui_component::global_state::GlobalState::suppress_text_selection(cx);
                })
                .when(need_render_border, |this| {
                    this.border_b_1().border_color(cx.theme().table_row_border)
                })
                .when(is_stripe_row, |this| this.bg(cx.theme().table_even))
                .refine_style(&style)
                .hover(|this| {
                    let this = if is_selected || self.right_clicked_row == Some(row_ix) {
                        this
                    } else {
                        this.bg(cx.theme().table_hover)
                    };
                    match extra_hover {
                        Some(extra) => gpui::Refineable::refined(this, extra),
                        None => this,
                    }
                })
                .when(self.cell_selectable && self.row_selector, |this| {
                    this.child(self.render_row_selector_cell(row_ix, false, cx))
                })
                .when(left_columns_count > 0, |this| {
                    // Left fixed columns
                    this.child(
                        h_flex()
                            .relative()
                            .h_full()
                            .children({
                                let mut items = Vec::with_capacity(left_columns_count);

                                (0..left_columns_count).for_each(|col_ix| {
                                    let is_cell_selected = self.selected_cell
                                        == Some((row_ix, col_ix))
                                        && self.selection_mode.is_cell();
                                    let is_cell_right_clicked =
                                        self.right_clicked_cell == Some((row_ix, col_ix));

                                    items.push(
                                        self.render_col_wrap(Some(row_ix), col_ix, window, cx)
                                            .child(
                                                self.render_cell(Some(row_ix), col_ix, window, cx)
                                                    .id(format!("table-cell:{}:{}", row_ix, col_ix))
                                                    .relative()
                                                    .child(self.measure_render_td(
                                                        row_ix, col_ix, window, cx,
                                                    ))
                                                    .when(is_cell_selected, |this| {
                                                        this.child(
                                                            div()
                                                                .absolute()
                                                                .inset_0()
                                                                .bg(cx.theme().table_active)
                                                                .border_1()
                                                                .border_color(
                                                                    cx.theme().table_active_border,
                                                                ),
                                                        )
                                                    })
                                                    .when(
                                                        is_cell_right_clicked && !is_cell_selected,
                                                        |this| {
                                                            this.child(
                                                                div()
                                                                    .absolute()
                                                                    .inset_0()
                                                                    .border_1()
                                                                    .border_color(
                                                                        cx.theme()
                                                                            .table_active_border
                                                                            .opacity(0.5),
                                                                    ),
                                                            )
                                                        },
                                                    )
                                                    .when(self.cell_selectable, |this| {
                                                        this.on_click(cx.listener(
                                                            move |table, e, window, cx| {
                                                                table.on_cell_click(
                                                                    e, row_ix, col_ix, window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .on_mouse_down(
                                                            MouseButton::Right,
                                                            cx.listener(
                                                                move |table, e, window, cx| {
                                                                    table.on_cell_right_click(
                                                                        e, row_ix, col_ix, window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ),
                                                        )
                                                    }),
                                            ),
                                    );
                                });

                                items
                            })
                            .child(
                                // Fixed columns border
                                div()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .bottom_0()
                                    .w_0()
                                    .flex_shrink_0()
                                    .border_r_1()
                                    .border_color(cx.theme().border),
                            ),
                    )
                })
                .child(
                    h_flex()
                        .flex_1()
                        .h_full()
                        .overflow_hidden()
                        .relative()
                        .child(
                            super::virtual_list::virtual_list(
                                view,
                                row_ix,
                                Axis::Horizontal,
                                col_sizes,
                                {
                                    move |table, visible_range: Range<usize>, window, cx| {
                                        table.update_visible_range_if_need(
                                            visible_range.clone(),
                                            Axis::Horizontal,
                                            window,
                                            cx,
                                        );

                                        let mut items = Vec::with_capacity(
                                            visible_range.end - visible_range.start,
                                        );

                                        visible_range.for_each(|col_ix| {
                                            let col_ix = col_ix + left_columns_count;
                                            let is_cell_selected = table.selected_cell
                                                == Some((row_ix, col_ix))
                                                && table.selection_mode.is_cell();
                                            let is_cell_right_clicked =
                                                table.right_clicked_cell == Some((row_ix, col_ix));

                                            let el = table
                                                .render_col_wrap(Some(row_ix), col_ix, window, cx)
                                                .child(
                                                    table
                                                        .render_cell(
                                                            Some(row_ix),
                                                            col_ix,
                                                            window,
                                                            cx,
                                                        )
                                                        .id(format!(
                                                            "table-cell-{}:{}",
                                                            row_ix, col_ix
                                                        ))
                                                        .relative()
                                                        .child(table.measure_render_td(
                                                            row_ix, col_ix, window, cx,
                                                        ))
                                                        .when(is_cell_selected, |this| {
                                                            this.child(
                                                                div()
                                                                    .absolute()
                                                                    .inset_0()
                                                                    .bg(cx.theme().table_active)
                                                                    .border_1()
                                                                    .border_color(
                                                                        cx.theme()
                                                                            .table_active_border,
                                                                    ),
                                                            )
                                                        })
                                                        .when(
                                                            is_cell_right_clicked
                                                                && !is_cell_selected,
                                                            |this| {
                                                                this.child(
                                                                    div()
                                                                        .absolute()
                                                                        .inset_0()
                                                                        .border_1()
                                                                        .border_color(
                                                                            cx.theme()
                                                                                .table_active_border
                                                                                .opacity(0.5),
                                                                        ),
                                                                )
                                                            },
                                                        )
                                                        .when(table.cell_selectable, |this| {
                                                            this.on_click(cx.listener(
                                                                move |table, e, window, cx| {
                                                                    cx.stop_propagation();
                                                                    table.on_cell_click(
                                                                        e, row_ix, col_ix, window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .on_mouse_down(
                                                                MouseButton::Right,
                                                                cx.listener(
                                                                    move |table, e, window, cx| {
                                                                        table.on_cell_right_click(
                                                                            e, row_ix, col_ix,
                                                                            window, cx,
                                                                        );
                                                                    },
                                                                ),
                                                            )
                                                        }),
                                                );

                                            items.push(el);
                                        });

                                        items
                                    }
                                },
                            )
                            .with_scroll_handle(&self.horizontal_scroll_handle),
                        )
                        .child(self.delegate.render_last_empty_col(window, cx)),
                )
                // Row selected style
                // Note: Don't show row selection if a cell is selected
                .when_some(self.selected_row, |this, _| {
                    this.when(is_selected && self.selection_mode.is_row(), |this| {
                        this.map(|this| {
                            // Lead-row focus ring. Drawn from the shared
                            // `selection_colors` palette (the saturated blue
                            // the grid lead uses) instead of the theme's
                            // `table_active` / `table_active_border`, which
                            // are a desaturated gray the theme hard-caps at
                            // alpha ≤ 0.2 and read as "too faint": a light
                            // fill wash plus a full-strength accent border,
                            // so the lead reads as the distinct focus ring.
                            if cx.theme().list.active_highlight {
                                this.border_color(gpui::transparent_white()).child(
                                    div()
                                        .top(if row_ix == 0 { px(0.) } else { px(-1.) })
                                        .left(px(0.))
                                        .right(px(0.))
                                        .bottom(px(-1.))
                                        .absolute()
                                        .bg(crate::selection_colors::fill(cx))
                                        .border_1()
                                        .border_color(crate::selection_colors::strong(cx)),
                                )
                            } else {
                                this.bg(crate::selection_colors::strong(cx))
                            }
                        })
                    })
                })
                // Row right click row style
                .when(self.right_clicked_row == Some(row_ix), |this| {
                    this.border_color(gpui::transparent_white()).child(
                        div()
                            .top(if row_ix == 0 { px(0.) } else { px(-1.) })
                            .left(px(0.))
                            .right(px(0.))
                            .bottom(px(-1.))
                            .absolute()
                            .border_1()
                            .border_color(cx.theme().selection),
                    )
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e, window, cx| {
                        this.on_row_right_click(e, Some(row_ix), window, cx);
                    }),
                )
                .on_click(cx.listener(move |this, e, window, cx| {
                    this.on_row_left_click(e, row_ix, window, cx);
                }))
        } else {
            // Render fake rows to fill the rest table space
            self.delegate
                .render_tr(row_ix, window, cx)
                .h_flex()
                .w_full()
                .h(row_height)
                .border_b_1()
                .border_color(cx.theme().table_row_border)
                .when(is_stripe_row, |this| this.bg(cx.theme().table_even))
                .when(self.cell_selectable && self.row_selector, |this| {
                    // Render empty row selector cell for fake rows
                    this.child(
                        div()
                            .w(px(40.))
                            .h_full()
                            .flex_shrink_0()
                            .table_cell_size(self.options.size),
                    )
                })
                .children((0..columns_count).map(|col_ix| {
                    h_flex()
                        .left(horizontal_scroll_handle.offset().x)
                        .child(self.render_cell(None, col_ix, window, cx))
                }))
                .child(self.delegate.render_last_empty_col(window, cx))
        }
    }

    /// Calculate the extra rows needed to fill the table empty space when `stripe` is true.
    fn calculate_extra_rows_needed(
        &self,
        total_height: Pixels,
        actual_height: Pixels,
        row_height: Pixels,
    ) -> usize {
        let mut extra_rows_needed = 0;

        let remaining_height = total_height - actual_height;
        if remaining_height > px(0.) {
            extra_rows_needed = (remaining_height / row_height).floor() as usize;
        }

        extra_rows_needed
    }

    #[inline]
    fn measure_render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if !super::measure_enable() {
            return self
                .delegate
                .render_td(row_ix, col_ix, window, cx)
                .into_any_element();
        }

        let start = std::time::Instant::now();
        let el = self.delegate.render_td(row_ix, col_ix, window, cx);
        self._measure.push(start.elapsed());
        el.into_any_element()
    }

    fn measure(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        if !super::measure_enable() {
            return;
        }

        // Print avg measure time of each td
        if self._measure.len() > 0 {
            let total = self
                ._measure
                .iter()
                .fold(Duration::default(), |acc, d| acc + *d);
            let avg = total / self._measure.len() as u32;
            eprintln!(
                "last render {} cells total: {:?}, avg: {:?}",
                self._measure.len(),
                total,
                avg,
            );
        }
        self._measure.clear();
    }

    fn render_vertical_scrollbar(
        &mut self,

        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let header_rows = self.header_layout.len().max(1);
        Some(
            div()
                .absolute()
                .top(self.options.size.table_row_height() * header_rows as f32)
                .right_0()
                .bottom_0()
                .w(px(16.))
                .child(Scrollbar::vertical(&self.vertical_scroll_handle)),
        )
    }

    fn render_horizontal_scrollbar(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .absolute()
            .left(self.fixed_head_cols_bounds.size.width)
            .right_0()
            .bottom_0()
            .h(px(16.))
            // The horizontal handle is deliberately measured from the table
            // header so column scrolling stays synchronized.  The scrollbar
            // must nevertheless use this bottom overlay's bounds as its
            // viewport; otherwise the component paints the track over the
            // header bounds supplied by the handle.
            .child(Scrollbar::horizontal(&self.horizontal_scroll_handle).viewport_from_layout())
    }
}

impl<D> Focusable for TableState<D>
where
    D: TableDelegate,
{
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
impl<D> EventEmitter<TableEvent> for TableState<D> where D: TableDelegate {}

impl<D> Render for TableState<D>
where
    D: TableDelegate,
{
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.measure(window, cx);

        let columns_count = self.delegate.columns_count(cx);
        let left_columns_count = self
            .col_groups
            .iter()
            .filter(|col| self.col_fixed && col.column.fixed == Some(ColumnFixed::Left))
            .count();
        let rows_count = self.delegate.rows_count(cx);
        let loading = self.delegate.loading(cx);

        let row_height = self.options.size.table_row_height();
        let total_height = self
            .vertical_scroll_handle
            .0
            .borrow()
            .base_handle
            .bounds()
            .size
            .height;
        let actual_height = row_height * rows_count as f32;
        let extra_rows_count =
            self.calculate_extra_rows_needed(total_height, actual_height, row_height);
        let render_rows_count = if self.options.stripe {
            rows_count + extra_rows_count
        } else {
            rows_count
        };
        let right_clicked_row = self.right_clicked_row;
        let is_filled = total_height > Pixels::ZERO && total_height <= actual_height;

        let loading_view = if loading {
            Some(
                self.delegate
                    .render_loading(self.options.size, window, cx)
                    .into_any_element(),
            )
        } else {
            None
        };

        let empty_view = if rows_count == 0 {
            Some(
                div()
                    .size_full()
                    .child(self.delegate.render_empty(window, cx))
                    .into_any_element(),
            )
        } else {
            None
        };

        let inner_table = v_flex()
            .id("table-inner")
            .size_full()
            .overflow_hidden()
            // Fork addition: every right-click starts life as a *background*
            // click, decided in the capture phase so it runs before any
            // row's bubble handler. A row that claims the click flips it to
            // `right_clicked_row` (`on_row_right_click`), the header's own
            // handler just clears the flag, and whatever region wins is what
            // the deferred menu build below reads. This also retires stale
            // `right_clicked_row` state from a previous open, so a right-
            // click on empty space can no longer resurrect the last row's
            // menu.
            .capture_any_mouse_down(cx.listener(|this, ev: &MouseDownEvent, _window, _cx| {
                if ev.button == MouseButton::Right {
                    this.right_clicked_background = true;
                    this.right_clicked_row = None;
                    this.right_clicked_cell = None;
                }
            }))
            .child(self.render_table_header(left_columns_count, window, cx))
            // Ferail's wrapper only reserves Shift+right-click for Windows'
            // native extended Shell menu. Dynamic children (notably
            // "Open With") rebuild their own submenu entity in place.
            .platform_context_menu({
                let view = cx.entity().clone();
                move |this, window: &mut Window, cx: &mut Context<PopupMenu>| {
                    if let Some(row_ix) = view.read(cx).right_clicked_row {
                        view.update(cx, |menu, cx| {
                            menu.delegate_mut().context_menu(row_ix, this, window, cx)
                        })
                    } else if view.read(cx).right_clicked_background {
                        // Empty-space click: the delegate's background menu
                        // (folder-scoped commands for the file list; empty
                        // (and therefore suppressed) by default).
                        view.update(cx, |table, cx| {
                            cx.emit(TableEvent::RightClickedBackground);
                            table
                                .delegate_mut()
                                .background_context_menu(this, window, cx)
                        })
                    } else {
                        this
                    }
                }
            })
            .map(|this| {
                if rows_count == 0 {
                    this.children(empty_view)
                } else {
                    this.child(
                        h_flex().id("table-body").flex_grow(1.0).size_full().child(
                            uniform_list(
                                "table-uniform-list",
                                render_rows_count,
                                cx.processor(
                                    move |table, visible_range: Range<usize>, window, cx| {
                                        // Use `col.width` (always up-to-date) rather than
                                        // `col.bounds.size.width`, which is only set after
                                        // prepaint and is therefore zero on the first frame.
                                        let col_sizes: Rc<Vec<gpui::Size<Pixels>>> = Rc::new(
                                            table
                                                .col_groups
                                                .iter()
                                                .skip(left_columns_count)
                                                .map(|col| gpui::Size {
                                                    width: col.width,
                                                    height: px(0.),
                                                })
                                                .collect(),
                                        );

                                        table.load_more_if_need(
                                            rows_count,
                                            visible_range.end,
                                            window,
                                            cx,
                                        );
                                        table.update_visible_range_if_need(
                                            visible_range.clone(),
                                            Axis::Vertical,
                                            window,
                                            cx,
                                        );

                                        // Recover the scroll offset after the row list
                                        // shrank under it. With stripe filler the
                                        // visible range's END legitimately extends past
                                        // `rows_count` whenever the rows don't fill the
                                        // viewport, testing `end` here made this branch
                                        // scroll_to_row + notify on every frame, keeping
                                        // the table repainting forever on short folders.
                                        // Only a range that *starts* past the last real
                                        // row means the viewport is actually stranded.
                                        if rows_count > 0 && visible_range.start >= rows_count {
                                            table.scroll_to_row(rows_count - 1, cx);
                                        }

                                        let mut items = Vec::with_capacity(
                                            visible_range.end.saturating_sub(visible_range.start),
                                        );

                                        // Render fake rows to fill the table
                                        visible_range.for_each(|row_ix| {
                                            // Render real rows for available data
                                            items.push(table.render_table_row(
                                                row_ix,
                                                rows_count,
                                                left_columns_count,
                                                col_sizes.clone(),
                                                columns_count,
                                                is_filled,
                                                window,
                                                cx,
                                            ));
                                        });

                                        items
                                    },
                                ),
                            )
                            .flex_grow(1.0)
                            .size_full()
                            .with_sizing_behavior(ListSizingBehavior::Auto)
                            .track_scroll(&self.vertical_scroll_handle)
                            .into_any_element(),
                        ),
                    )
                }
            });

        div()
            .size_full()
            .children(loading_view)
            .when(!loading, |this| {
                this.child(inner_table)
                    .child(ScrollableMask::new(
                        Axis::Horizontal,
                        &self.horizontal_scroll_handle,
                    ))
                    .when(right_clicked_row.is_some(), |this| {
                        this.on_mouse_down_out(cx.listener(|this, e, window, cx| {
                            this.on_row_right_click(e, None, window, cx);
                            cx.notify();
                        }))
                    })
            })
            // Record the table's window-space bounds. Not `on_prepaint`:
            // that helper's probe canvas is absolute with *auto* offsets,
            // so it sits at its static position, after the full-height
            // body, i.e. at the table's BOTTOM edge, and the recorded
            // `origin.y` was the bottom, not the top. Everything reading
            // only `bounds.size` never noticed; `scroll_list_by_drag`'s
            // edge zones and `body_center` need the real origin, so the
            // probe is pinned to the parent's top-left explicitly.
            .child(
                gpui::canvas(
                    {
                        let state = cx.entity();
                        move |bounds, _, cx| state.update(cx, |state, _| state.bounds = bounds)
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            // Auto-scroll the row list when a file drag hovers near the
            // top/bottom edge, so off-screen rows (folders) become
            // reachable as drop targets. Keyed on `ExternalPaths` so
            // column-reorder/resize drags don't trigger it.
            .on_files_move(
                cx.listener(|this, e: &crate::file_list::FilesMove, _window, _cx| {
                    this.scroll_list_by_drag(e.event.position);
                },
            ))
            .when(!window.is_inspector_picking(cx), |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .size_full()
                        .when(self.options.scrollbar_visible.bottom, |this| {
                            this.child(self.render_horizontal_scrollbar(window, cx))
                        })
                        .when(
                            self.options.scrollbar_visible.right && rows_count > 0,
                            |this| this.children(self.render_vertical_scrollbar(window, cx)),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod item_position_tests {
    use super::*;

    #[test]
    fn an_item_has_a_position_only_while_it_shows() {
        let y = |offset: f32, ix| visible_item_y(px(offset), ix, px(20.), px(100.));
        assert_eq!(y(0., 0), Some(px(0.)));
        assert_eq!(y(0., 4), Some(px(80.)));
        assert_eq!(y(0., 5), None);
        assert_eq!(y(-110., 5), Some(px(-10.)), "cut by the top edge still shows");
        assert_eq!(y(-120., 5), None);
    }

    #[test]
    fn a_waiting_scroll_follows_the_row_it_was_for() {
        let handle = UniformListScrollHandle::new();
        handle.scroll_to_item(3, ScrollStrategy::Center);
        keep_item_in_place(&handle, 3, 40, px(20.));
        assert_eq!(handle.0.borrow().deferred_scroll_to_item.as_ref().unwrap().item_index, 40);
        // A scroll to another row is none of its business.
        keep_item_in_place(&handle, 7, 9, px(20.));
        assert_eq!(handle.0.borrow().deferred_scroll_to_item.as_ref().unwrap().item_index, 40);
    }
}
