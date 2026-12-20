// SPDX-License-Identifier: MIT
// Copyright (c) 2026 John Knipper

//! Mini Mode: Ferail reduced to one small window that lists the mounted
//! volumes and how much room each has left
//! (docs/features/MINI_MODE.md).
//!
//! Entering the mode opens that window and takes the file windows off
//! screen without closing them; leaving it puts them back exactly as they
//! were. The window is a view over [`ProcessState::volumes`], the same
//! cached list the sidebar draws, so nothing here touches a disk: the list
//! is refreshed off the UI thread by the volume watch, and by a slow poll
//! that runs only while the window is open so the free space stays
//! current.
//!
//! Under the volumes the window keeps the user's shortcuts: folders dropped
//! on it, one line each. They are the window's own list, not the sidebar's
//! Favorites, which can hold dozens of entries, tags and saved searches,
//! and would make of a small window a tall one. Each carries what the
//! folder holds, files and size, measured off the UI thread through the
//! file list's folder-size cache ([`crate::folder_sizes`]).
//!
//! Popup menus are drawn inside the window that owns them, and this window
//! is smaller than a menu. A right-click therefore unfolds the volume's
//! actions under its row and the window grows by their height.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Icon, Root, Selectable as _, Sizable as _, h_flex, v_flex};

use ferail_fs_native::{VolumeInfo, humanize_bytes};

use crate::file_list::FileDragTarget as _;
use crate::overlay::OverlayWindowExt as _;
use crate::process_state::ProcessState;
use crate::shell::Shell;
use crate::text::{BASE_REM_PX, IconScale as _, TextScale as _, TruncateMiddle as _, base_rems};
use crate::viewer::window::content_ns_view;

actions!(
    mini,
    [
        /// Enter Mini Mode, or leave it when it is on.
        ToggleMiniMode
    ]
);

// Layout, in logical px at `ui_scale == 1`. Every element below takes its
// height from these, so the window height is their sum and never has to be
// measured.
const WIDTH: f32 = 272.0;
const HEADER_H: f32 = 26.0;
const ROW_H: f32 = 45.0;
/// The capacity bar, tall enough to carry a line of small text.
const BAR_H: f32 = 16.0;
const NOTE_H: f32 = 16.0;
const ACTION_H: f32 = 22.0;
const ACTIONS_PAD: f32 = 4.0;
const SEPARATOR_H: f32 = 7.0;
const EMPTY_H: f32 = 34.0;
/// A shortcut, and the rule that parts the shortcuts from the volumes.
const SHORTCUT_H: f32 = 24.0;
const SECTION_GAP: f32 = 9.0;
/// Shortcuts kept; a drop past it is ignored.
const MAX_SHORTCUTS: usize = 32;
/// Under the last line. With the 4px a volume's row keeps under its bar,
/// the bar ends as far from the bottom edge as from the sides.
const BOTTOM_PAD: f32 = 2.0;
/// The eject button, and with it the height of a row's first line.
const EJECT_SLOT: f32 = 18.0;
const SIDE_PAD: f32 = 6.0;

/// Used fraction from which the bar and the free figure turn to the
/// warning colour, and to the danger colour.
const NEARLY_FULL: f32 = 0.90;
const FULL: f32 = 0.95;

/// How often the volume list is listed again while the window is open.
/// The volume watch only fires on mount, unmount and rename, and free
/// space moves without any of those.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// How often the shortcuts' figures are asked for again. Most answers come
/// from the folder-size cache; a folder is walked again only once its
/// cached figure has aged out.
const SHORTCUT_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
/// The least of a shortcut's name that stays on screen beside its figures.
const SHORTCUT_NAME_MIN: f32 = 72.0;
/// How long an eject failure stays under its row.
const NOTE_LIFETIME: Duration = Duration::from_secs(15);
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// Pointer travel that turns a press into a window move.
const DRAG_SLOP: f32 = 3.0;
/// The bounds of the text-size setting, as a share of the interface's.
const TEXT_SCALE_RANGE: (f32, f32) = (0.6, 1.5);

/// The Mini Mode window's text size relative to the interface's
/// (Settings, Layout). A read of the in-memory settings, no I/O.
fn text_scale_setting() -> f32 {
    crate::app_state::load()
        .mini_text_scale
        .unwrap_or(1.0)
        .clamp(TEXT_SCALE_RANGE.0, TEXT_SCALE_RANGE.1)
}

/// A file window Mini Mode took off screen.
struct HiddenWindow {
    handle: AnyWindowHandle,
    /// Minimized because the platform cannot hide a window.
    minimized: bool,
}

/// The one Mini Mode window and what it displaced.
#[derive(Default)]
struct MiniState {
    window: Option<WindowHandle<Root>>,
    view: Option<WeakEntity<MiniView>>,
    hidden: Vec<HiddenWindow>,
    /// The file window that was in front, raised again on the way out.
    front: Option<AnyWindowHandle>,
}

impl Global for MiniState {}

/// Whether Mini Mode is on. An in-memory read.
pub fn active(cx: &App) -> bool {
    cx.try_global::<MiniState>()
        .is_some_and(|state| state.window.is_some())
}

// Entering and leaving reach into other windows (hide them, show them,
// close the mini window), and a window cannot be reached while it is
// handling the event that asked for the change. So the public entry
// points only queue the work, and it runs once that event is done.

pub fn toggle(cx: &mut App) {
    cx.defer(|cx| {
        if active(cx) {
            leave(cx);
        } else {
            enter_now(cx);
        }
    });
}

/// Open the mini window and take the file windows off screen.
pub fn enter(cx: &mut App) {
    cx.defer(enter_now);
}

/// Put the file windows back and close the mini window. Opens a file
/// window when there is none to return to.
pub fn exit(cx: &mut App) {
    cx.defer(leave);
}

fn enter_now(cx: &mut App) {
    if crate::private_mode::blocks_normal_actions() {
        return;
    }
    if let Some(window) = cx.default_global::<MiniState>().window {
        let _ = window.update(cx, |_, window, _| window.activate_window());
        return;
    }
    let front = cx.active_window();
    // A window in native full screen owns its Space; taking it out from
    // under the Space leaves an empty one behind.
    if let Some(front) = front {
        let refused = front
            .update(cx, |_, window, cx| {
                let full_screen = content_ns_view(window)
                    .is_some_and(crate::platform_shell::window_is_fullscreen);
                if full_screen {
                    window.push_notice(
                        crate::overlay::Notification::info(tr!(
                            "Exit full screen before switching to Mini Mode."
                        )),
                        cx,
                    );
                }
                full_screen
            })
            .unwrap_or(false);
        if refused {
            return;
        }
    }
    // The mini window first, so the application never has zero windows on
    // screen between the two steps.
    let Some((window, view)) = open_window(cx) else {
        return;
    };
    let hidden = hide_shell_windows(cx);
    let state = cx.default_global::<MiniState>();
    state.window = Some(window);
    state.view = Some(view);
    state.hidden = hidden;
    state.front = front;
    crate::process_state::process_state(cx)
        .register_aux_window(window.into(), tr!("Mini Mode").to_string());
    crate::boot::refresh_window_menu(cx);
}

/// [`exit`], carried out. Only ever called from a deferred step.
fn leave(cx: &mut App) {
    let Some(window) = cx.default_global::<MiniState>().window.take() else {
        return;
    };
    restore_windows(cx);
    if crate::process_state::process_state(cx)
        .live_shells()
        .is_empty()
    {
        crate::boot::open_shell_window(cx);
    }
    let _ = window.update(cx, |_, window, _| window.remove_window());
    crate::boot::refresh_window_menu(cx);
}

/// The volume list changed: repaint, and forget rows that are gone.
pub fn volumes_changed(cx: &mut App) {
    let Some(view) = cx
        .try_global::<MiniState>()
        .and_then(|state| state.view.clone())
        .and_then(|view| view.upgrade())
    else {
        return;
    };
    view.update(cx, |view, cx| {
        view.forget_missing_volumes();
        cx.notify();
    });
}

/// Show again every window [`hide_shell_windows`] took away, and raise the
/// one that was in front. Safe to call twice: the list is drained.
fn restore_windows(cx: &mut App) {
    let (hidden, front) = {
        let state = cx.default_global::<MiniState>();
        (std::mem::take(&mut state.hidden), state.front.take())
    };
    let mut last = None;
    for entry in hidden {
        let shown = entry.handle.update(cx, |_, window, _| {
            if !entry.minimized
                && let Some(raw) = content_ns_view(window)
            {
                crate::platform_shell::set_window_hidden(raw, false);
            }
        });
        if shown.is_ok() {
            last = Some(entry.handle);
        }
    }
    let raise = front
        .filter(|handle| handle.update(cx, |_, _, _| ()).is_ok())
        .or(last);
    if let Some(handle) = raise {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
    }
}

/// Take every file window off screen and report which ones, so leaving the
/// mode restores exactly those. A window in native full screen stays: it
/// lives on its own Space and is not in view.
fn hide_shell_windows(cx: &mut App) -> Vec<HiddenWindow> {
    let mut hidden = Vec::new();
    for handle in cx.windows() {
        let Some(root) = handle.downcast::<Root>() else {
            continue;
        };
        let outcome = root.update(cx, |root, window, _| {
            if root.view().clone().downcast::<Shell>().is_err() {
                return None;
            }
            match content_ns_view(window) {
                Some(raw) if crate::platform_shell::window_is_fullscreen(raw) => None,
                Some(raw) if crate::platform_shell::set_window_hidden(raw, true) => Some(false),
                _ => {
                    window.minimize_window();
                    Some(true)
                }
            }
        });
        if let Ok(Some(minimized)) = outcome {
            hidden.push(HiddenWindow { handle, minimized });
        }
    }
    hidden
}

/// The content height for a given list, in logical px at `ui_scale == 1`.
fn content_height(
    rows: usize,
    notes: usize,
    shortcuts: usize,
    actions: Option<&[RowAction]>,
) -> f32 {
    let list = if rows == 0 {
        EMPTY_H
    } else {
        rows as f32 * ROW_H + notes as f32 * NOTE_H
    };
    let shortcuts = if shortcuts == 0 {
        0.0
    } else {
        SECTION_GAP + shortcuts as f32 * SHORTCUT_H
    };
    HEADER_H + list + shortcuts + actions.map_or(0.0, actions_height) + BOTTOM_PAD
}

fn actions_height(actions: &[RowAction]) -> f32 {
    let separators = actions
        .iter()
        .filter(|action| matches!(action, RowAction::Separator))
        .count();
    (actions.len() - separators) as f32 * ACTION_H + separators as f32 * SEPARATOR_H + ACTIONS_PAD
}

/// Where the window opens: where it was left, on the display it was left
/// on, clamped back on screen; otherwise the top-right corner of the main
/// display.
fn placement(
    size: Size<Pixels>,
    state: &crate::app_state::AppState,
    cx: &App,
) -> (Bounds<Pixels>, Option<DisplayId>) {
    let displays = cx.displays();
    let saved_display = state.mini_display.and_then(|id| {
        displays
            .iter()
            .find(|display| u64::from(display.id()) == id)
            .cloned()
    });
    let Some(display) = saved_display.clone().or_else(|| cx.primary_display()) else {
        return (Bounds::new(point(px(40.0), px(40.0)), size), None);
    };
    let area = display.bounds();
    // gpui's macOS backend takes `window_bounds` relative to the display
    // named by `display_id`; the other backends take global coordinates.
    // `Window::bounds` reports in the same space on each, so a saved origin
    // goes back in unchanged.
    let base = if cfg!(target_os = "macos") {
        point(px(0.0), px(0.0))
    } else {
        area.origin
    };
    let max_x = (base.x + area.size.width - size.width).max(base.x);
    let max_y = (base.y + area.size.height - size.height).max(base.y);
    // A saved origin belongs to its display: on another one it is just a
    // pair of numbers.
    let origin = match state.mini_origin {
        Some((x, y)) if saved_display.is_some() || state.mini_display.is_none() => {
            point(px(x), px(y))
        }
        _ => point(max_x - px(24.0), base.y + px(48.0)),
    };
    let origin = point(origin.x.clamp(base.x, max_x), origin.y.clamp(base.y, max_y));
    (Bounds::new(origin, size), Some(display.id()))
}

fn open_window(cx: &mut App) -> Option<(WindowHandle<Root>, WeakEntity<MiniView>)> {
    let process = crate::process_state::process_state(cx);
    let state = crate::app_state::load();
    let scale = f32::from(cx.theme().font_size) / BASE_REM_PX * text_scale_setting();
    let rows = process.volumes.borrow().len();
    let window_size = size(
        px(WIDTH * scale),
        px(content_height(rows, 0, state.mini_shortcuts.len(), None) * scale),
    );
    let (bounds, display_id) = placement(window_size, &state, cx);
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id,
        // No system title bar and no caption buttons: the window is its
        // own handle, and its header carries the way back.
        titlebar: None,
        app_owns_titlebar_drag: true,
        is_resizable: false,
        is_minimizable: false,
        ..crate::base_window_options()
    };
    let on_top = state.mini_on_top.unwrap_or(false);
    let shortcuts = state.mini_shortcuts.clone();
    let mut weak = None;
    let handle = cx
        .open_window(opts, |window, cx| {
            crate::boot::install_dev_window_callback_cleanup(window, cx);
            let view = cx.new(|cx| MiniView::new(process, on_top, shortcuts, window, cx));
            weak = Some(view.downgrade());
            cx.new(|cx| Root::new(view, window, cx))
        })
        .map_err(|error| crate::log_warn!(90, "mini mode: open_window failed: {error:?}"))
        .ok()?;
    Some((handle, weak?))
}

/// One volume as the window draws it. Built from the cached volume list on
/// every paint; plain data, no I/O.
struct Row {
    path: PathBuf,
    /// The name as drawn: the volume's own, or its Private Mode stand-in.
    name: SharedString,
    /// The volume's own name, for the eject worker and the Get Info
    /// title, which disguise it themselves.
    real_name: String,
    network: bool,
    ejectable: bool,
    /// Other ejectable volumes on the same physical device.
    siblings: Vec<(PathBuf, String)>,
    state: RowState,
}

enum RowState {
    /// Mounted but not answering: only the mount-table facts are known.
    NotResponding,
    /// No capacity figures: a network mount (never asked, the answer can
    /// be a round trip to the server) or a volume that reported none.
    Unknown,
    Sized {
        total: u64,
        available: u64,
        read_only: bool,
    },
}

/// An entry of a volume's unfolded action list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowAction {
    OpenInTab,
    GetInfo,
    Reveal,
    CopyPath,
    DiskUsage,
    Separator,
    EjectAll,
    RemoveShortcut,
}

/// What a shortcut's folder holds, as the last measurement found it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShortcutFigures {
    /// Files underneath, at any depth, and the size to show for them.
    Measured { files: u64, size: u64 },
    /// The folder is not there: moved, deleted, or on a volume that is
    /// not mounted.
    Missing,
}

/// The line whose actions are unfolded. A folder can be a volume and a
/// shortcut at once, so the path alone does not say which line it is.
#[derive(Clone, PartialEq, Eq)]
enum Unfolded {
    Volume(PathBuf),
    Shortcut(PathBuf),
}

pub struct MiniView {
    process: Rc<ProcessState>,
    on_top: bool,
    /// The folders dropped on the window, in the order they were dropped.
    shortcuts: Vec<PathBuf>,
    /// What each shortcut's folder holds, once measured.
    figures: HashMap<PathBuf, ShortcutFigures>,
    /// Measuring passes under way. A periodic pass waits for none.
    measuring: usize,
    /// Stops the walks when the window goes away.
    cancel: Arc<AtomicBool>,
    expanded: Option<Unfolded>,
    /// Volumes with an eject under way.
    ejecting: HashSet<PathBuf>,
    /// Why the last eject of a volume failed, shown under its row.
    notes: HashMap<PathBuf, SharedString>,
    note_epoch: u64,
    /// Where a press landed, until it becomes a click or a window move.
    press: Option<Point<Pixels>>,
    /// The press under way moved the window: its release is not a click.
    dragged: bool,
    /// Headless captures: the text size to draw at, whatever the setting.
    screenshot_text_scale: Option<f32>,
    /// The size last asked of the window, so one change asks once.
    requested: Option<Size<Pixels>>,
    /// The window's left edge and top edge in the platform's own screen
    /// space, as the user left them. A resize that moved the top edge is
    /// undone against this.
    anchor: Option<(f64, f64)>,
    /// The bounds last seen, to tell a move from a resize from nothing.
    last_bounds: Bounds<Pixels>,
    save_scheduled: bool,
    /// Headless captures: the line whose actions to unfold when it exists.
    screenshot_actions: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

impl MiniView {
    fn new(
        process: Rc<ProcessState>,
        on_top: bool,
        shortcuts: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let bounds = cx.observe_window_bounds(window, Self::on_bounds_changed);
        // However the window goes away (the header button, the shortcut, a
        // close from the window manager), the file windows come back.
        let released = cx.on_release(|this, cx| {
            this.cancel.store(true, Ordering::Relaxed);
            let state = cx.default_global::<MiniState>();
            state.window = None;
            state.view = None;
            restore_windows(cx);
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH_INTERVAL).await;
                if this
                    .update(cx, |_, cx| crate::process_state::fill_volumes_once(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                let asked = this.update(cx, |this, cx| {
                    if this.measuring == 0 {
                        this.measure_shortcuts(this.shortcuts.clone(), cx);
                    }
                });
                if asked.is_err() {
                    break;
                }
                cx.background_executor().timer(SHORTCUT_REFRESH_INTERVAL).await;
            }
        })
        .detach();
        if on_top {
            Self::apply_on_top(true, window);
        }
        let last_bounds = window.bounds();
        Self {
            process,
            on_top,
            shortcuts,
            figures: HashMap::new(),
            measuring: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            expanded: None,
            ejecting: HashSet::new(),
            notes: HashMap::new(),
            note_epoch: 0,
            press: None,
            dragged: false,
            screenshot_text_scale: None,
            requested: None,
            anchor: None,
            last_bounds,
            save_scheduled: false,
            screenshot_actions: None,
            _subscriptions: vec![bounds, released],
        }
    }

    /// The window for a headless capture, with the action list of the
    /// `actions`-th line unfolded once the volume list has landed.
    pub(crate) fn new_for_screenshot(
        process: Rc<ProcessState>,
        actions: Option<usize>,
        shortcuts: Vec<PathBuf>,
        text_scale: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::new(process, false, shortcuts, window, cx);
        view.screenshot_actions = actions;
        view.screenshot_text_scale = text_scale;
        view
    }

    /// Float above other applications' windows and follow the user across
    /// Spaces, or stop doing so.
    fn apply_on_top(on: bool, window: &Window) {
        if let Some(raw) = content_ns_view(window) {
            crate::platform_shell::set_window_floating(raw, on);
            crate::platform_shell::set_window_all_spaces(raw, on);
        }
    }

    fn toggle_on_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_top = !self.on_top;
        Self::apply_on_top(self.on_top, window);
        let mut state = crate::app_state::load();
        state.mini_on_top = Some(self.on_top);
        crate::app_state::save(&state);
        cx.notify();
    }

    fn rows(&self) -> Vec<Row> {
        let volumes = self.process.volumes.borrow();
        volumes
            .iter()
            .enumerate()
            .map(|(index, volume)| Row {
                path: volume.path.clone(),
                name: crate::private_mode::present_label(&volume.name).into(),
                real_name: volume.name.clone(),
                network: !volume.is_local,
                ejectable: volume.is_removable,
                siblings: siblings_on_device(&volumes, volume),
                state: row_state(index, volume),
            })
            .collect()
    }

    fn actions_for(row: &Row) -> Vec<RowAction> {
        let mut actions = vec![
            RowAction::OpenInTab,
            RowAction::GetInfo,
            RowAction::Reveal,
            RowAction::CopyPath,
        ];
        if !matches!(row.state, RowState::NotResponding) {
            actions.push(RowAction::DiskUsage);
        }
        // Ejecting the volume is the row's button. What the button cannot
        // say is "and the other volumes of this disk".
        if row.ejectable && !row.siblings.is_empty() {
            actions.push(RowAction::Separator);
            actions.push(RowAction::EjectAll);
        }
        actions
    }

    fn forget_missing_volumes(&mut self) {
        let volumes = self.process.volumes.borrow();
        let mounted = |path: &PathBuf| volumes.iter().any(|volume| &volume.path == path);
        self.ejecting.retain(mounted);
        self.notes.retain(|path, _| mounted(path));
        if matches!(&self.expanded, Some(Unfolded::Volume(path)) if !mounted(path)) {
            self.expanded = None;
        }
    }

    fn toggle_actions(&mut self, line: Unfolded, cx: &mut Context<Self>) {
        if self.expanded.as_ref() == Some(&line) {
            self.expanded = None;
        } else {
            self.expanded = Some(line);
        }
        cx.notify();
    }

    /// Folders dropped on the window become shortcuts. Telling a folder
    /// from a file asks the disk, so the answer is fetched off the UI
    /// thread; files are left out.
    fn add_shortcuts(&mut self, dropped: Vec<PathBuf>, cx: &mut Context<Self>) {
        let known: HashSet<PathBuf> = self.shortcuts.iter().cloned().collect();
        cx.spawn(async move |this, cx| {
            let folders = cx
                .background_spawn(async move {
                    dropped
                        .into_iter()
                        .filter(|path| !known.contains(path) && path.is_dir())
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                let mut added = Vec::new();
                for folder in folders {
                    if this.shortcuts.len() < MAX_SHORTCUTS && !this.shortcuts.contains(&folder) {
                        this.shortcuts.push(folder.clone());
                        added.push(folder);
                    }
                }
                if !added.is_empty() {
                    this.save_shortcuts();
                    this.measure_shortcuts(added, cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Ask what each of `folders` holds, one after the other, off the UI
    /// thread and at ambient pace. An answer for a shortcut removed in the
    /// meantime is dropped. Nothing is asked while the user has turned the
    /// folder-size walker off.
    fn measure_shortcuts(&mut self, folders: Vec<PathBuf>, cx: &mut Context<Self>) {
        if folders.is_empty() || !crate::folder_sizes::folder_sizing_enabled(cx) {
            return;
        }
        let db = self.process.db_snapshot();
        let cancel = self.cancel.clone();
        self.measuring += 1;
        cx.spawn(async move |this, cx| {
            for folder in folders {
                let path = folder.clone();
                let db = db.clone();
                let cancel = cancel.clone();
                let answer = cx
                    .background_spawn(async move {
                        if !path.is_dir() {
                            return Some(ShortcutFigures::Missing);
                        }
                        crate::folder_sizes::folder_totals_cached(&path, db.as_ref(), &cancel, true)
                            .map(|totals| ShortcutFigures::Measured {
                                files: totals.files,
                                size: ferail_core::sizes::shown_size(
                                    totals.apparent,
                                    totals.allocated,
                                ),
                            })
                    })
                    .await;
                let alive = this.update(cx, |this, cx| {
                    if let Some(answer) = answer
                        && this.shortcuts.contains(&folder)
                        && this.figures.get(&folder) != Some(&answer)
                    {
                        this.figures.insert(folder, answer);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
            this.update(cx, |this, _| this.measuring = this.measuring.saturating_sub(1))
                .ok();
        })
        .detach();
    }

    fn save_shortcuts(&self) {
        let mut state = crate::app_state::load();
        state.mini_shortcuts = self.shortcuts.clone();
        crate::app_state::save(&state);
    }

    /// Ask the window for the size its content needs. A constant-time
    /// request the platform carries out after this frame; asked once per
    /// change.
    fn fit_window(&mut self, height: f32, window: &mut Window, cx: &App) {
        let scale = window.rem_size().as_f32() / BASE_REM_PX;
        let ceiling = window
            .display(cx)
            .map(|display| display.bounds().size.height.as_f32() - 96.0)
            .unwrap_or(f32::MAX)
            .max(HEADER_H + ROW_H);
        let wanted = size(px(WIDTH * scale), px((height * scale).min(ceiling)));
        if self.requested == Some(wanted) {
            return;
        }
        self.requested = Some(wanted);
        let current = window.viewport_size();
        if (current.width - wanted.width).abs() > px(0.5)
            || (current.height - wanted.height).abs() > px(0.5)
        {
            window.resize(wanted);
        }
    }

    /// The window moved or changed size. A move is the user placing it:
    /// remember where. A change of size is the content growing or
    /// shrinking, and it must hang from the top edge the user chose; where
    /// the platform resized from the bottom edge instead, the top edge is
    /// put back.
    fn on_bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = window.bounds();
        let previous = std::mem::replace(&mut self.last_bounds, bounds);
        let frame = content_ns_view(window)
            .and_then(|raw| crate::platform_shell::window_frame(raw).map(|frame| (raw, frame)));
        if bounds.size != previous.size {
            if let (Some((left, top)), Some((raw, (_, y, w, h)))) = (self.anchor, frame)
                && (y + h - top).abs() > 0.5
            {
                // Same size, new origin: a pure move. The origin it leads
                // to is the one the window had before the resize.
                self.last_bounds.origin = previous.origin;
                crate::platform_shell::set_window_frame(raw, left, top - h, w, h);
            }
            return;
        }
        if let Some((_, (x, y, _, h))) = frame {
            self.anchor = Some((x, y + h));
        }
        if bounds.origin == previous.origin {
            return;
        }
        if self.save_scheduled {
            return;
        }
        self.save_scheduled = true;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.save_scheduled = false;
                let origin = window.bounds().origin;
                let mut state = crate::app_state::load();
                state.mini_origin = Some((origin.x.as_f32(), origin.y.as_f32()));
                state.mini_display = window.display(cx).map(|display| u64::from(display.id()));
                crate::app_state::save(&state);
            });
        })
        .detach();
    }

    fn run(&mut self, action: RowAction, row: &RowTarget, cx: &mut Context<Self>) {
        self.expanded = None;
        let path = row.path.clone();
        match action {
            RowAction::OpenInTab => open_in_tab(path, cx),
            RowAction::DiskUsage => cx.defer(move |cx| {
                leave(cx);
                crate::shell::open_dir_in_app_then(cx, path, |shell, window, cx| {
                    shell.on_open_disk_usage(&crate::shell::OpenDiskUsage, window, cx);
                });
            }),
            RowAction::GetInfo => {
                let shell = self
                    .process
                    .live_shells()
                    .into_iter()
                    .next()
                    .unwrap_or_else(WeakEntity::new_invalid);
                crate::entry_info::open(
                    path,
                    row.name.clone(),
                    if row.shortcut {
                        ferail_core::entry_info::InfoTarget::Folder
                    } else {
                        ferail_core::entry_info::InfoTarget::Volume
                    },
                    None,
                    shell,
                    cx,
                );
            }
            RowAction::Reveal => {
                // Can be a blocking round trip to the file manager.
                cx.background_spawn(async move {
                    crate::platform_shell::reveal_in_finder(&path);
                })
                .detach();
            }
            RowAction::CopyPath => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    ferail_fs_native::paths::display_path(&path),
                ));
            }
            RowAction::EjectAll => {
                // The chosen volume last: the device powers down when its
                // final volume unmounts.
                let mut all = row.siblings.clone();
                all.push((path, row.name.clone()));
                self.eject(all, cx);
            }
            RowAction::RemoveShortcut => {
                self.shortcuts.retain(|shortcut| shortcut != &path);
                self.figures.remove(&path);
                self.save_shortcuts();
            }
            RowAction::Separator => {}
        }
        cx.notify();
    }

    /// Eject through a file window when there is one, so Ferail first lets
    /// go of what its own tabs and viewers hold on the volume. The outcome
    /// comes back to the rows: an ejected volume leaves the list by itself.
    fn eject(&mut self, volumes: Vec<(PathBuf, String)>, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = volumes.iter().map(|(path, _)| path.clone()).collect();
        for path in &paths {
            self.notes.remove(path);
            self.ejecting.insert(path.clone());
        }
        let this = cx.weak_entity();
        let done = move |_ejected: Vec<String>,
                         failures: Vec<crate::shell::EjectFailure>,
                         cx: &mut App| {
            let _ = this.update(cx, |this, cx| this.eject_finished(paths, failures, cx));
        };
        let shell = self
            .process
            .live_shells()
            .into_iter()
            .find_map(|shell| shell.upgrade());
        match shell {
            Some(shell) => shell.update(cx, |shell, cx| {
                shell.eject_volumes_then(volumes, cx, done);
            }),
            None => {
                cx.spawn(async move |_, cx| {
                    let (ejected, failures) = cx
                        .background_executor()
                        .spawn(async move { crate::shell::eject_attempt(&volumes) })
                        .await;
                    cx.update(|cx| done(ejected, failures, cx));
                })
                .detach();
            }
        }
        cx.notify();
    }

    fn eject_finished(
        &mut self,
        paths: Vec<PathBuf>,
        failures: Vec<crate::shell::EjectFailure>,
        cx: &mut Context<Self>,
    ) {
        for path in &paths {
            self.ejecting.remove(path);
        }
        if let Some(failure) = failures.into_iter().next() {
            let note: SharedString = if failure.busy.is_empty() {
                failure.err.into()
            } else {
                let apps: Vec<&str> = failure.busy.iter().map(|app| app.name.as_str()).collect();
                tr!("In use by {apps}", apps = apps.join(", "))
            };
            // Under the volume that was asked for: the last of the set.
            if let Some(path) = paths.last() {
                self.notes.insert(path.clone(), note);
            }
            self.note_epoch = self.note_epoch.wrapping_add(1);
            let epoch = self.note_epoch;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(NOTE_LIFETIME).await;
                let _ = this.update(cx, |this, cx| {
                    if this.note_epoch == epoch {
                        this.notes.clear();
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .flex_shrink_0()
            .w_full()
            .h(base_rems(HEADER_H))
            .pl(base_rems(SIDE_PAD))
            // The glyphs sit inside their buttons: their edge meets the
            // bars'.
            .pr(base_rems(SIDE_PAD - 4.0))
            .gap_1()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_scale_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("Ferail"),
            )
            // Present only where the platform can do it, as in the file
            // window's toolbar.
            .children(crate::platform_shell::show_desktop_available().then(|| {
                div()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new("mini-show-desktop")
                            .xsmall()
                            .ghost()
                            .icon(Icon::empty().path("icons/nav/show-desktop.svg"))
                            .tooltip(tr!("Show Desktop"))
                            .on_click(|_, _, _| {
                                let _ = crate::platform_shell::show_desktop();
                            }),
                    )
            }))
            .child(
                div()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new("mini-on-top")
                            .xsmall()
                            .ghost()
                            .selected(self.on_top)
                            .icon(Icon::empty().path("icons/layers.svg"))
                            .tooltip(tr!("Stay on Top"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_on_top(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new("mini-exit")
                            .xsmall()
                            .ghost()
                            .icon(Icon::empty().path("icons/maximize-2.svg"))
                            .tooltip(tr!("Exit Mini Mode"))
                            .on_click(|_, _, cx| exit(cx)),
                    ),
            )
    }

    fn render_row(&self, index: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let ejecting = self.ejecting.contains(&row.path);
        let dimmed = matches!(row.state, RowState::NotResponding) || ejecting;
        let foreground = if dimmed {
            theme.muted_foreground
        } else {
            theme.foreground
        };

        // What the bar says: a line of text at each end, and how much of
        // it is filled. The fills are tints, so the one text colour reads
        // over the filled part and the empty part alike.
        let muted = theme.muted_foreground;
        let (left, left_color, right, fill): (SharedString, Hsla, SharedString, Option<(f32, Hsla)>) =
            match &row.state {
                _ if ejecting => (
                    tr!("Ejecting\u{2026}"),
                    muted,
                    SharedString::default(),
                    None,
                ),
                RowState::NotResponding => (
                    tr!("Not responding"),
                    muted,
                    SharedString::default(),
                    None,
                ),
                RowState::Unknown => (
                    if row.network {
                        tr!("Network volume")
                    } else {
                        tr!("Size unknown")
                    },
                    muted,
                    SharedString::default(),
                    None,
                ),
                RowState::Sized {
                    total,
                    available,
                    read_only,
                } => {
                    let used = (total.saturating_sub(*available) as f32 / *total as f32)
                        .clamp(0.0, 1.0);
                    let right = tr!(
                        "{percent}% of {size}",
                        percent = used_percent(*total, *available),
                        size = humanize_bytes(*total)
                    );
                    // "0 B free" on a CD is true and beside the point.
                    if *read_only {
                        (
                            tr!("Read-only"),
                            muted,
                            right,
                            Some((used, muted.opacity(0.28))),
                        )
                    } else {
                        let tint = if used >= FULL {
                            theme.danger.opacity(0.60)
                        } else if used >= NEARLY_FULL {
                            theme.warning.opacity(0.60)
                        } else {
                            theme.progress_bar.opacity(0.30)
                        };
                        (
                            tr!("{size} free", size = humanize_bytes(*available)),
                            theme.foreground,
                            right,
                            Some((used, tint)),
                        )
                    }
                }
            };

        let eject_button = (row.ejectable && !ejecting).then(|| {
            let target = RowTarget::of(row);
            let glyph = theme.muted_foreground;
            let hover = theme.secondary;
            h_flex()
                .id(("mini-eject", index))
                .flex_shrink_0()
                .icon_px(EJECT_SLOT)
                .items_center()
                .justify_center()
                .rounded(theme.radius)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .tooltip(|window, cx| {
                    gpui_component::tooltip::Tooltip::new(tr!("Eject")).build(window, cx)
                })
                .child(
                    svg()
                        .path("icons/nav/eject.svg")
                        .icon_px(14.0)
                        .text_color(glyph)
                        .flex_shrink_0(),
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.expanded = None;
                    this.eject(vec![(target.path.clone(), target.name.clone())], cx);
                    cx.notify();
                }))
        });

        // First line: what the volume is, and the way to eject it.
        let name_line = h_flex()
            .w_full()
            .h(base_rems(EJECT_SLOT))
            .pl(base_rems(SIDE_PAD))
            // The glyph sits 2px inside its button: its edge meets the bar's.
            .pr(base_rems(SIDE_PAD - 2.0))
            .gap(base_rems(6.0))
            .items_center()
            .child(
                svg()
                    .path(if row.network {
                        "icons/network.svg"
                    } else {
                        "icons/nav/drive.svg"
                    })
                    .icon_px(15.0)
                    .flex_shrink_0()
                    .text_color(foreground),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate_middle()
                    .text_scale_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(foreground)
                    .child(row.name.clone()),
            )
            .children(eject_button);

        // Second line: the bar across the whole row, figures inside it.
        let bar_line = div().w_full().px(base_rems(SIDE_PAD)).child(
            div()
                .relative()
                .w_full()
                .h(base_rems(BAR_H))
                .rounded(px(3.0))
                .bg(muted.opacity(0.16))
                .when_some(fill, |el, (used, tint)| {
                    el.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .h_full()
                            .w(relative(used))
                            .min_w(px(2.0))
                            .rounded(px(3.0))
                            .bg(tint),
                    )
                })
                .child(
                    h_flex()
                        .relative()
                        .size_full()
                        .px(base_rems(6.0))
                        .gap(base_rems(6.0))
                        .items_center()
                        .justify_between()
                        .text_scale_xs()
                        .line_height(relative(1.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(left_color)
                                .child(left),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(if dimmed { muted } else { theme.foreground })
                                .child(right),
                        ),
                ),
        );

        let open_path = row.path.clone();
        let click_path = row.path.clone();
        let menu_path = row.path.clone();
        let hover = theme.list_hover;
        v_flex()
            .id(("mini-row", index))
            .flex_shrink_0()
            .w_full()
            .h(base_rems(ROW_H))
            .gap(base_rems(3.0))
            .justify_center()
            .hover(move |style| style.bg(hover))
            .when(
                self.expanded == Some(Unfolded::Volume(row.path.clone())),
                |el| el.bg(hover),
            )
            // Either button unfolds the actions; a second click in a row
            // is a double-click and opens the volume.
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if std::mem::take(&mut this.dragged) {
                    return;
                }
                if event.click_count() >= 2 {
                    open_in_tab(open_path.clone(), cx);
                } else {
                    this.toggle_actions(Unfolded::Volume(click_path.clone()), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_actions(Unfolded::Volume(menu_path.clone()), cx);
                }),
            )
            .child(name_line)
            .child(bar_line)
            .into_any_element()
    }

    fn render_note(&self, note: SharedString, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_shrink_0()
            .w_full()
            .h(base_rems(NOTE_H))
            .px(base_rems(SIDE_PAD))
            .truncate()
            .text_scale_xs()
            .text_color(cx.theme().danger)
            .child(note)
            .into_any_element()
    }

    /// One of the user's shortcuts: a folder and its name on one line.
    fn render_shortcut(&self, index: usize, path: &Path, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let hover = theme.list_hover;
        let detail: SharedString = crate::private_mode::present_path(path).into();
        let open_path = path.to_path_buf();
        let click_path = path.to_path_buf();
        let menu_path = path.to_path_buf();
        // Files and size, at the end of the line. Private Mode disguises
        // both.
        let figures = self.figures.get(path).copied();
        let missing = figures == Some(ShortcutFigures::Missing);
        let figures_text: Option<SharedString> = match figures {
            Some(ShortcutFigures::Measured { files, size }) => {
                let seed = 0x5348_4f52 ^ index as u64;
                let files = crate::private_mode::present_bytes(seed, files);
                let size = crate::private_mode::present_bytes(seed.rotate_left(17), size);
                Some(
                    format!(
                        "{} \u{00B7} {}",
                        trn!(
                            "{count} file",
                            "{count} files",
                            files,
                            count = ferail_core::counts::format_count(files)
                        ),
                        humanize_bytes(size)
                    )
                    .into(),
                )
            }
            Some(ShortcutFigures::Missing) => Some(tr!("Folder not found")),
            None => None,
        };
        let name_color = if missing {
            theme.muted_foreground
        } else {
            theme.foreground
        };
        let muted = theme.muted_foreground;
        h_flex()
            .id(("mini-shortcut", index))
            .flex_shrink_0()
            .w_full()
            .h(base_rems(SHORTCUT_H))
            .px(base_rems(SIDE_PAD))
            .gap(base_rems(6.0))
            .items_center()
            .hover(move |style| style.bg(hover))
            .when(
                self.expanded == Some(Unfolded::Shortcut(path.to_path_buf())),
                |el| el.bg(hover),
            )
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(detail.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if std::mem::take(&mut this.dragged) {
                    return;
                }
                if event.click_count() >= 2 {
                    open_in_tab(open_path.clone(), cx);
                } else {
                    this.toggle_actions(Unfolded::Shortcut(click_path.clone()), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_actions(Unfolded::Shortcut(menu_path.clone()), cx);
                }),
            )
            .child(
                svg()
                    .path("icons/nav/folder.svg")
                    .icon_px(15.0)
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground),
            )
            // The name gives way to the figures down to a floor, and loses
            // its middle before either end; past the floor the figures are
            // the ones cut.
            .child(
                div()
                    .flex_1()
                    .min_w(base_rems(SHORTCUT_NAME_MIN))
                    .truncate_middle()
                    .text_scale_sm()
                    .text_color(name_color)
                    .child(SharedString::from(
                        crate::private_mode::present_label(&shortcut_name(path)),
                    )),
            )
            .when_some(figures_text, |el, text| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_scale_xs()
                        .text_color(muted)
                        .child(text),
                )
            })
            .into_any_element()
    }

    fn render_actions(
        &self,
        index: usize,
        target: &RowTarget,
        actions: &[RowAction],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover = theme.list_hover;
        let border = theme.border;
        let foreground = theme.foreground;
        let items = actions.iter().enumerate().map(|(slot, action)| {
            let action = *action;
            if action == RowAction::Separator {
                return h_flex()
                    .flex_shrink_0()
                    .w_full()
                    .h(base_rems(SEPARATOR_H))
                    .px(base_rems(SIDE_PAD))
                    .items_center()
                    .child(div().w_full().h(px(1.0)).bg(border))
                    .into_any_element();
            }
            let label: SharedString = match action {
                RowAction::OpenInTab => tr!("Open in New Tab"),
                RowAction::GetInfo => tr!("Get Info"),
                RowAction::Reveal => crate::i18n::tr_static(ferail_core::commands::REVEAL_LABEL),
                RowAction::CopyPath => tr!("Copy Path"),
                RowAction::DiskUsage => tr!("Disk Usage\u{2026}"),
                RowAction::EjectAll => tr!("Eject All"),
                RowAction::RemoveShortcut => tr!("Remove Shortcut"),
                RowAction::Separator => SharedString::default(),
            };
            let target = target.clone();
            h_flex()
                .id(("mini-action", index * 16 + slot))
                .flex_shrink_0()
                .w_full()
                .h(base_rems(ACTION_H))
                .pl(base_rems(SIDE_PAD + 21.0))
                .pr(base_rems(SIDE_PAD))
                .items_center()
                .text_scale_sm()
                .text_color(foreground)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| this.run(action, &target, cx)))
                .child(div().min_w_0().truncate().child(label))
                .into_any_element()
        });
        v_flex()
            .flex_shrink_0()
            .w_full()
            .pb(base_rems(ACTIONS_PAD))
            .children(items)
            .into_any_element()
    }
}

/// What an action needs of the row it was chosen on.
#[derive(Clone)]
struct RowTarget {
    path: PathBuf,
    name: String,
    siblings: Vec<(PathBuf, String)>,
    /// A shortcut's line and not a volume's.
    shortcut: bool,
}

impl RowTarget {
    fn of(row: &Row) -> Self {
        Self {
            path: row.path.clone(),
            name: row.real_name.clone(),
            siblings: row.siblings.clone(),
            shortcut: false,
        }
    }

    fn of_shortcut(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            name: shortcut_name(path),
            siblings: Vec::new(),
            shortcut: true,
        }
    }
}

/// A shortcut's own name: the folder's, as the file list would show it. A
/// path with no last component (a root) is shown whole.
fn shortcut_name(path: &Path) -> String {
    match path.file_name() {
        Some(leaf) => ferail_fs_native::paths::display_leaf(&leaf.to_string_lossy()).into_owned(),
        None => ferail_fs_native::paths::display_path(path),
    }
}

const SHORTCUT_ACTIONS: [RowAction; 6] = [
    RowAction::OpenInTab,
    RowAction::GetInfo,
    RowAction::Reveal,
    RowAction::CopyPath,
    RowAction::Separator,
    RowAction::RemoveShortcut,
];

/// Leave Mini Mode and show the volume in a new tab of a file window.
fn open_in_tab(path: PathBuf, cx: &mut App) {
    cx.defer(move |cx| {
        leave(cx);
        crate::shell::open_dir_in_app(cx, path);
    });
}

/// How full a volume is, as a whole percentage. Never 100 with space left
/// nor 0 with space used: at the ends the rounding would state a falsehood.
fn used_percent(total: u64, available: u64) -> u32 {
    let used = total.saturating_sub(available);
    if total == 0 || used == 0 {
        return 0;
    }
    if used == total {
        return 100;
    }
    ((used as f64 / total as f64 * 100.0).round() as u32).clamp(1, 99)
}

fn row_state(index: usize, volume: &VolumeInfo) -> RowState {
    if !volume.responding {
        return RowState::NotResponding;
    }
    match (volume.total_bytes, volume.available_bytes) {
        (Some(total), Some(available)) if total > 0 => {
            // Private Mode disguises the capacity and keeps the proportion,
            // so the bar still tells the truth about how full the volume is.
            let shown_total =
                crate::private_mode::present_bytes(0x4d49_4e49 ^ index as u64, total);
            let shown_available = if shown_total == total {
                available
            } else {
                (shown_total as f64 * (available.min(total) as f64 / total as f64)) as u64
            };
            RowState::Sized {
                total: shown_total,
                available: shown_available,
                read_only: volume.read_only,
            }
        }
        _ => RowState::Unknown,
    }
}

/// Other mounted volumes sharing `volume`'s physical device. Removable
/// volumes only: an internal-disk grouping must never be swept into an
/// eject-all.
fn siblings_on_device(volumes: &[VolumeInfo], volume: &VolumeInfo) -> Vec<(PathBuf, String)> {
    let Some(device) = volume.device_id.as_deref() else {
        return Vec::new();
    };
    if !volume.is_removable {
        return Vec::new();
    }
    volumes
        .iter()
        .filter(|other| {
            other.path != volume.path
                && other.is_removable
                && other.device_id.as_deref() == Some(device)
        })
        .map(|other| (other.path.clone(), other.name.clone()))
        .collect()
}

impl Render for MiniView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _path_guard = ferail_core::path_guard::enter_render();
        // The window has a text size of its own. Everything in it is
        // sized in rems, so the rem is all that has to change; the frame
        // around this view set it to the interface's a moment ago.
        let text_scale = self
            .screenshot_text_scale
            .unwrap_or_else(text_scale_setting);
        window.set_rem_size(cx.theme().font_size * text_scale);
        let rows = self.rows();
        // A capture counts the lines from the top: volumes, then shortcuts.
        if let Some(index) = self.screenshot_actions.filter(|_| !rows.is_empty()) {
            self.expanded = match rows.get(index) {
                Some(row) => Some(Unfolded::Volume(row.path.clone())),
                None => self
                    .shortcuts
                    .get(index - rows.len())
                    .map(|path| Unfolded::Shortcut(path.clone())),
            };
            self.screenshot_actions = None;
        }
        // The unfolded line, if it is still there, and its actions.
        let unfolded_volume = match &self.expanded {
            Some(Unfolded::Volume(path)) => rows
                .iter()
                .position(|row| &row.path == path)
                .map(|index| (index, Self::actions_for(&rows[index]))),
            _ => None,
        };
        let unfolded_shortcut = match &self.expanded {
            Some(Unfolded::Shortcut(path)) => self.shortcuts.iter().position(|at| at == path),
            _ => None,
        };
        let actions: Option<&[RowAction]> = match (&unfolded_volume, unfolded_shortcut) {
            (Some((_, actions)), _) => Some(actions.as_slice()),
            (None, Some(_)) => Some(&SHORTCUT_ACTIONS),
            (None, None) => None,
        };
        let notes = rows
            .iter()
            .filter(|row| self.notes.contains_key(&row.path))
            .count();
        let height = content_height(rows.len(), notes, self.shortcuts.len(), actions);
        self.fit_window(height, window, cx);

        let mut list: Vec<AnyElement> =
            Vec::with_capacity(rows.len() + notes + self.shortcuts.len() + 3);
        for (index, row) in rows.iter().enumerate() {
            list.push(self.render_row(index, row, cx));
            if let Some(note) = self.notes.get(&row.path) {
                list.push(self.render_note(note.clone(), cx));
            }
            if let Some((_, actions)) = unfolded_volume.as_ref().filter(|(at, _)| *at == index) {
                list.push(self.render_actions(index, &RowTarget::of(row), actions, cx));
            }
        }
        let theme = cx.theme();
        if rows.is_empty() {
            list.push(
                h_flex()
                    .w_full()
                    .h(base_rems(EMPTY_H))
                    .px(base_rems(SIDE_PAD))
                    .items_center()
                    .text_scale_sm()
                    .text_color(theme.muted_foreground)
                    .child(tr!("No volumes"))
                    .into_any_element(),
            );
        }
        if !self.shortcuts.is_empty() {
            list.push(
                h_flex()
                    .flex_shrink_0()
                    .w_full()
                    .h(base_rems(SECTION_GAP))
                    .px(base_rems(SIDE_PAD))
                    .items_center()
                    .child(div().w_full().h(px(1.0)).bg(theme.border))
                    .into_any_element(),
            );
            for (index, path) in self.shortcuts.iter().enumerate() {
                list.push(self.render_shortcut(index, path, cx));
                if unfolded_shortcut == Some(index) {
                    // Past the volumes' ids: the two lists never share one.
                    list.push(self.render_actions(
                        rows.len() + index,
                        &RowTarget::of_shortcut(path),
                        &SHORTCUT_ACTIONS,
                        cx,
                    ));
                }
            }
        }
        let theme = cx.theme();
        // A drag of files over the window: the whole of it is the target.
        let drop_tint = theme.background.blend(theme.accent.opacity(0.16));

        let content = v_flex()
            .id("mini-mode")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            // The whole window is its own handle: a press that travels
            // moves it, one that does not is a click for whatever is
            // under it. Controls stop the press before it gets here.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    this.press = Some(event.position);
                    this.dragged = false;
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.press = None),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, _| {
                let Some(from) = this.press else { return };
                if event.pressed_button != Some(MouseButton::Left) {
                    this.press = None;
                    return;
                }
                let travel = event.position - from;
                if travel.x.abs() > px(DRAG_SLOP) || travel.y.abs() > px(DRAG_SLOP) {
                    this.press = None;
                    this.dragged = true;
                    window.start_window_move();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    // A right-click off every row folds the open list.
                    if this.expanded.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .files_drag_over(move |style, _, _, _| style.bg(drop_tint))
            .on_files_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_shortcuts(paths.paths().to_vec(), cx);
            }))
            .child(self.render_header(cx))
            .child(
                v_flex()
                    .id("mini-mode-list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .children(list),
            );
        crate::private_mode::protect(content, cx)
    }
}

#[cfg(test)]
mod tests {
    // Named imports: the glob would bring in gpui's own `test` attribute.
    use super::{
        ACTION_H, ACTIONS_PAD, BOTTOM_PAD, EMPTY_H, HEADER_H, NOTE_H, ROW_H, RowAction, RowState,
        SECTION_GAP, SEPARATOR_H, SHORTCUT_H, content_height, row_state, siblings_on_device,
        used_percent,
    };
    use ferail_fs_native::VolumeInfo;
    use std::path::PathBuf;

    fn volume(path: &str, device: Option<&str>, removable: bool) -> VolumeInfo {
        VolumeInfo {
            path: PathBuf::from(path),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            total_bytes: Some(1000),
            available_bytes: Some(250),
            is_local: true,
            is_removable: removable,
            format: Some("apfs".into()),
            read_only: false,
            bsd_device: None,
            device_id: device.map(str::to_string),
            responding: true,
        }
    }

    #[test]
    fn height_is_the_sum_of_what_is_drawn() {
        assert_eq!(content_height(0, 0, 0, None), HEADER_H + EMPTY_H + BOTTOM_PAD);
        assert_eq!(
            content_height(3, 1, 0, None),
            HEADER_H + 3.0 * ROW_H + NOTE_H + BOTTOM_PAD
        );
        assert_eq!(
            content_height(1, 0, 2, None),
            HEADER_H + ROW_H + SECTION_GAP + 2.0 * SHORTCUT_H + BOTTOM_PAD
        );
        let actions = [
            RowAction::OpenInTab,
            RowAction::GetInfo,
            RowAction::Separator,
            RowAction::EjectAll,
        ];
        assert_eq!(
            content_height(2, 0, 0, Some(&actions)),
            HEADER_H + 2.0 * ROW_H + 3.0 * ACTION_H + SEPARATOR_H + ACTIONS_PAD + BOTTOM_PAD
        );
    }

    #[test]
    fn a_percentage_never_rounds_to_a_falsehood() {
        assert_eq!(used_percent(1000, 1000), 0);
        assert_eq!(used_percent(1000, 0), 100);
        assert_eq!(used_percent(100_000, 99_999), 1);
        assert_eq!(used_percent(100_000, 1), 99);
        assert_eq!(used_percent(1000, 250), 75);
        assert_eq!(used_percent(0, 0), 0);
    }

    #[test]
    fn siblings_are_removable_volumes_of_the_same_device() {
        let volumes = vec![
            volume("/", Some("disk1"), false),
            volume("/System/Volumes/Data", Some("disk1"), false),
            volume("/Volumes/A", Some("disk4"), true),
            volume("/Volumes/B", Some("disk4"), true),
            volume("/Volumes/C", Some("disk5"), true),
            volume("/Volumes/Share", None, true),
        ];
        // The internal disk is never grouped, whatever shares its device.
        assert!(siblings_on_device(&volumes, &volumes[0]).is_empty());
        let siblings = siblings_on_device(&volumes, &volumes[2]);
        assert_eq!(siblings, vec![(PathBuf::from("/Volumes/B"), "B".to_string())]);
        assert!(siblings_on_device(&volumes, &volumes[4]).is_empty());
        // A network mount has no device to share.
        assert!(siblings_on_device(&volumes, &volumes[5]).is_empty());
    }

    #[test]
    fn a_volume_that_does_not_answer_shows_no_figures() {
        let mut silent = volume("/Volumes/Gone", None, true);
        silent.responding = false;
        assert!(matches!(row_state(0, &silent), RowState::NotResponding));
        let mut network = volume("/Volumes/Share", None, true);
        network.total_bytes = None;
        network.available_bytes = None;
        assert!(matches!(row_state(0, &network), RowState::Unknown));
        assert!(matches!(
            row_state(0, &volume("/Volumes/A", None, true)),
            RowState::Sized {
                total: 1000,
                available: 250,
                read_only: false
            }
        ));
    }
}
