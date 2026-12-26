//! Headless screenshot CLI for the GPUI shell.
//!
//! Lets the developer (and Claude) iterate on the UI without manual
//! screen-capture. Renders one frame off-screen via
//! `Window::render_to_image` (gated behind gpui's `test-support`
//! feature; enabled in the workspace `Cargo.toml`), writes a PNG,
//! then quits.
//!
//! ```sh
//! cargo run --bin ferail-gpui -- --screenshot screenshots/foo.png \
//!     --theme dark --width 1180 --height 760 --navigate ~/Documents
//! ```
//!
//! Roughly 20 flags drive navigation, selection, and overlays so a
//! single off-screen frame can be captured for visual verification.

use crate::overlay::OverlayWindowExt as _;
use std::path::PathBuf;

use crate::assets::FeraAssets;
use anyhow::{Context as _, Result};
use ferail_fs_native::home_dir;
use gpui::*;
use gpui_component::{Theme, ThemeMode};

use crate::settings::{SettingsView, category_from_arg};
use crate::shell::Shell;

#[derive(Debug, Default)]
pub struct Args {
    /// Path to write the PNG. None ⇒ run the GUI normally.
    pub screenshot: Option<PathBuf>,
    /// Explicit screenshot-only opt-out from the secure Private Mode default.
    /// The caller accepts that the PNG may contain real personal data.
    pub unsafe_real_data: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub scale: Option<f32>,
    pub theme: Option<ThemeMode>,
    /// Folders to navigate to, in order. Each is applied to the
    /// active tab; chaining seeds the ant trail with realistic
    /// visit counts.
    pub navigate: Vec<PathBuf>,
    /// After the `--navigate` chain, go up to the parent folder via
    /// the real `navigate_parent` path: exercises came-from selection.
    pub navigate_parent: bool,
    /// Extra tabs to open after the initial one.
    pub new_tabs: Vec<PathBuf>,
    /// Tab index to make active after `--new-tab` flags apply.
    pub tab: Option<usize>,
    /// Tree paths to reveal/expand. Each path's ancestors are added
    /// to `Shell::expanded` and pre-enumerated, so the sidebar tree
    /// shows the path unfurled by the time the screenshot renders.
    pub expand: Vec<PathBuf>,
    /// Set cursor to this row index in the active tab's file list.
    pub select_row: Option<usize>,
    /// Set cursor to the first row whose name matches.
    pub select_name: Option<String>,
    /// Enter breadcrumb edit mode (Cmd+L) and simulate typing this
    /// text, so the path-autocomplete menu renders for capture.
    pub breadcrumb: Option<String>,
    /// Whitespace-separated keystrokes (gpui DSL, e.g. "down down
    /// enter") dispatched through the real window key path after the
    /// other flags apply. Verifies focus/keybinding routing headlessly.
    /// With `--settings`: show the "Saved" confirmation.
    pub settings_saved: bool,
    pub keys: Option<String>,
    /// Paths copied into the current dir via the real transfer worker
    /// (`spawn_transfer_op`, `TransferMode::Copy`) after navigation:
    /// exercises the post-paste reload + select-what-landed path
    /// headlessly, since the harness can't seed the OS pasteboard.
    pub paste_sources: Vec<PathBuf>,
    /// Seed a multi-row selection by row index (comma-separated on
    /// the CLI: `--select-rows 0,2,5`). The first index becomes
    /// the anchor; the last becomes the lead. Drives screenshot
    /// verification of the selection-set rendering without
    /// simulating click+modifier sequences.
    pub select_rows: Vec<usize>,
    /// Force the active tab's view mode (`--view grid` / `--view list`)
    /// before capture, so the icon grid can be screenshotted without
    /// mutating the user's persisted default.
    pub view: Option<crate::grid::ViewMode>,
    /// Sidebar splitter position (DIPs). N/A in the GPUI shell:
    /// the sidebar width is currently a Settings choice, not a
    /// drag-resizable splitter.
    pub splitter: Option<f32>,
    /// List scroll offset (DIPs). Stage-2 stub.
    pub scroll: Option<f32>,
    /// In-row breadcrumb edit mode (Cmd+L). Lands in Stage 9.
    pub edit_mode: bool,
    /// Show dotfiles.
    pub show_hidden: bool,
    /// Active filter text (Cmd+F input field's content).
    pub filter: Option<String>,
    /// Open / focus the filter widget.
    pub search: bool,
    /// Launch a recursive / global search of the active tab's directory
    /// for this needle (docs/features/SEARCH.md), streaming results into
    /// the list. Verifies the search-results tab headlessly.
    pub search_subtree: Option<String>,
    /// Save the `--search-subtree` search as a favorite under this name.
    pub save_search: Option<String>,
    /// Open the saved-search favorite with this name, as a click on its
    /// sidebar row does.
    pub open_saved_search: Option<String>,
    /// Launch a duplicate-finder scan of the active tab's directory
    /// (docs/features/DUPLICATES.md). Verifies the duplicates tab.
    pub find_duplicates: bool,
    /// Force the duplicate scan into the dedicated panel presentation
    /// (`DupePresentation::Panel`) regardless of the saved setting, so the
    /// card view can be captured headlessly. Implies `--find-duplicates`.
    pub dupe_panel: bool,
    /// Seed the Similar Images panel with synthetic, path-free fixture data.
    /// Performs no filesystem scan and never touches a personal photo.
    pub similar_images: bool,
    /// Open the filter-syntax cheat sheet dialog ((?) beside the filter).
    pub filter_help: bool,
    /// Show the preview pane (`preview_visible` defaults to off; the
    /// pane also auto-hides under the viewport-width threshold, so
    /// pair with `--width` ≥ 900 when capturing it).
    pub preview: bool,
    /// Column sort: `(column_name, ascending)` where column is one
    /// of name / size / kind / magic / modified | mtime.
    pub sort: Option<(String, bool)>,
    /// Open Get Info / properties panel. Lands in Stage 8.
    pub properties: bool,
    /// Keystrokes dispatched to the Get Info window once its record has
    /// landed (`pause` waits), to drive the header's rename editor.
    pub properties_keys: Option<String>,
    /// Simulate macOS traffic-light inset on the tabstrip. N/A:
    /// the GPUI shell already has native window chrome.
    pub mac_chrome: bool,
    /// Start inline rename for the selected row.
    pub rename: bool,
    /// Explicit alias for the inline-rename screenshot state.
    pub inline_rename: bool,
    /// Open the new-folder dialog.
    pub new_folder: bool,
    /// Open the bulk-rename dialog (docs/features/BULK_RENAME.md) over
    /// the current selection, seeding the first four rows when no
    /// `--select-rows` provided one.
    pub bulk_rename: bool,
    /// Open the New Archive dialog over the current selection.
    pub new_archive: bool,
    /// Open the Go to Folder prompt (Cmd+G).
    pub go_to_folder: bool,
    /// Open the Software Update dialog seeded with a named state
    /// (checking / uptodate / elsewhere / available / noasset / downloading /
    /// done / failed): pure UI, no network (docs/features/UPDATES.md).
    pub update_dialog: Option<String>,
    /// `--update-notes FILE`: Markdown shown as the newest release's notes
    /// in `--update-dialog`, in place of the sample text.
    pub update_notes: Option<String>,
    /// Push a fake toast with the given message. Lands in Stage 5.
    pub simulate_toast: Option<String>,
    /// Show the footer progress strip: <0 → indeterminate, ≥0 →
    /// determinate at that fraction. Lands in Stage 5.
    pub simulate_progress: Option<f32>,
    /// Open the task panel pre-populated with two representative
    /// tasks. Lands in Stage 5.
    pub simulate_task_panel: bool,
    /// Render the status-bar stats segment with fixed reference
    /// values ("up 3d 4h · CPU 6.8% · MEM 184.0 MB · 58 redraws/s"): the
    /// real sampler never runs on the screenshot path, so captures
    /// stay deterministic.
    pub simulate_stats: bool,
    /// Show the opt-in GPUI frame/resource diagnostics overlay.
    pub performance_hud: bool,
    /// Force the file pane into the slow-load skeleton state (the view
    /// a spun-down external drive shows after
    /// `SLOW_LOAD_INDICATOR_DELAY`), labeled with the given name.
    pub simulate_slow_load: Option<String>,
    /// `Some(_)` opens the keyboard-shortcuts help overlay with
    /// the given filter text pre-populated (empty string = open
    /// with no filter). Lands in Stage 9.
    pub shortcuts_help: Option<String>,
    /// User UI zoom scale. Lands in Stage 9 alongside the
    /// `ferail_design::Tokens::scaled` integration.
    pub ui_scale: Option<f32>,
    /// Force the sidebar into its icon-only presentation. This is a
    /// screenshot-only override and does not persist the choice.
    pub sidebar_collapsed: Option<bool>,
    /// `--stash PATH` (repeatable): items to put in the Stash for this
    /// run. In memory only: the saved Stash is not touched.
    pub stash: Vec<PathBuf>,
    /// `--show-stash`: open the Stash as a click on its row does.
    pub show_stash: bool,
    /// Open the Disk Usage window at this path and render its
    /// treemap headless. Lands in Stage 7.
    pub disk_usage: Option<PathBuf>,
    /// With `--disk-usage` and `--filter`, render only matching DU tiles
    /// instead of keeping the complete map and dimming non-matches.
    pub du_results_only: bool,
    /// With `--disk-usage`, turn the duplicates overlay on and select the
    /// largest group once it is found.
    pub du_dupes: bool,
    /// Folder names to zoom through once the scan is done, `/`-separated,
    /// `..` for one level up.
    pub du_zoom: Option<String>,
    /// With `--disk-usage`, open this metadata DB file for the scan history
    /// instead of running without one.
    pub du_db: Option<PathBuf>,
    /// Open the archive workbench on this archive file and render its
    /// contents view headless.
    pub archive: Option<PathBuf>,
    /// With `--archive`, select this row and turn the entry preview on.
    pub archive_preview_row: Option<usize>,
    /// With `--archive`, open the real Convert Archive dialog after loading.
    pub archive_convert: bool,
    /// Treemap recursion depth for `--disk-usage`. Default 4.
    pub disk_usage_depth: u32,
    /// Coloring mode for `--disk-usage`. `category` (default) or
    /// `depth`. Stored as a string until Stage 7 wires the actual
    /// enum.
    pub disk_usage_coloring: String,
    /// `Some(page)` opens the Settings view at that page (kept from
    /// Phase 3 / 5).
    pub settings: Option<String>,
    /// Open the viewer window (docs/features/VIEWER.md) instead of the
    /// shell. A directory renders its first file with the full
    /// playlist; a single file renders a one-entry playlist.
    pub viewer: Option<PathBuf>,
    /// Open the viewer's colour/enhance adjustments panel for the capture.
    pub viewer_adjust: bool,
    /// Screenshot-only: render the viewer adjustments panel in full mpv-video
    /// mode (all colour/enhance/transparent-colour controls) without opening a
    /// live stream, for capturing the panel layout.
    pub viewer_adjust_video: bool,
    /// Screenshot-only: clockwise quarter-turns to rotate the viewer before
    /// capture. Combined with `--viewer-step` it verifies rotation is sticky.
    pub viewer_rotate: u8,
    /// Screenshot-only: items to advance in the viewer (after any rotate).
    pub viewer_step: isize,
    /// Open the built-in text editor window
    /// (docs/features/TEXT_EDITOR.md) for this file instead of the shell.
    pub text_editor: Option<PathBuf>,
    /// Open the built-in image editor window
    /// (docs/features/IMAGE_EDITOR.md) for this image instead of the
    /// shell, with demo redaction/annotation strokes applied.
    pub image_editor: Option<PathBuf>,
    /// Render the drag ghost ([`crate::file_list::DragBadge`]) for a
    /// drag of N items, in isolation, against a neutral backdrop:
    /// the only way to capture the cursor ghost headlessly (it never
    /// exists outside a live drag). Uses placeholder coloured tiles
    /// for the item images.
    pub drag_ghost: Option<usize>,
    /// Left-click rows for real: a comma-separated gesture list, each
    /// `row[:count]`, with the literal `pause` inserting a wait longer than
    /// the click-to-rename delay. Gestures otherwise follow each other
    /// closely, the way a hand produces a double-click. So `0,0:2` is
    /// "select then double-click" (expects Open) while `0,pause,0` is
    /// "select, wait, click again" (expects rename). Dispatched as real
    /// MouseDown/MouseUp through the window's event path.
    pub click_rows: Vec<ClickGesture>,
    /// Right-click row N in the active tab's file list: a real
    /// `MouseDown` through the window's event path, so the row context
    /// menu builds exactly as it does for a user and can be captured.
    /// Nothing else opens it: the menu lives in a mouse-event listener,
    /// not behind an action.
    pub context_menu_row: Option<usize>,
    /// Keystrokes dispatched after `--context-menu-row` /
    /// `--context-menu-background` opened the menu, to walk into a submenu.
    pub menu_keys: Option<String>,
    /// Seed the clipboard history with fixtures and open Paste from History.
    pub paste_history: bool,
    /// Adopt a context-menu customization spec for this run, in the
    /// `surface:id,id;surface:id` form `AppState::menu_hidden` stores. The
    /// preference otherwise comes from the user's own settings file, which a
    /// capture must not read or write, so this is how the hidden-entry path
    /// gets exercised for real rather than only in unit tests.
    pub menu_hidden: Option<String>,
    /// Same, for the arrangement (`AppState::menu_layout`).
    pub menu_layout: Option<String>,
    /// Synthesise N downward scroll-wheel notches at the window centre, after
    /// every other step. Real `PlatformInput::ScrollWheel` events through the
    /// window's own path, so whatever is under the pointer scrolls exactly as
    /// it would for a user: the only way to test a scroll extent headlessly.
    pub scroll_wheel: Option<Vec<i32>>,
    /// Point the active tab at the demo platform-namespace surface. The real
    /// providers are Windows-only, so this is the only way to capture that
    /// surface (its rows, its detail column) on any other machine.
    pub platform_namespace: bool,
    /// Right-click the middle of the file-list body: the background, not
    /// a row, so the empty-space context menu (New Folder / Paste / …)
    /// builds and can be captured. Point the harness at an empty folder
    /// (or one whose rows stop above the midpoint), or the click lands on
    /// a row and captures the row menu instead.
    pub context_menu_background: bool,
    /// `--context-menu-at x,y`: right-click that window point, for a menu on
    /// a surface with no flag of its own, such as a breadcrumb segment.
    pub context_menu_at: Option<(f32, f32)>,
    /// Render the favorite icon-picker window
    /// ([`crate::favorite_icon_picker`]) instead of the shell, so the
    /// Lucide glyph grid can be captured headlessly.
    pub icon_picker: bool,
    /// Mini Mode (docs/features/MINI_MODE.md). Launching the GUI with
    /// `--mini` starts it reduced to the mini window; with `--screenshot`
    /// the capture is that window instead of the shell, and
    /// `--mini-actions N` unfolds the Nth line's action list, counting
    /// the volumes and then the shortcuts.
    pub mini: bool,
    pub mini_actions: Option<usize>,
    /// `--mini-text-scale F`: the window's text size, whatever the
    /// setting says.
    pub mini_text_scale: Option<f32>,
    /// `--mini-shortcut PATH`, repeatable: the window's shortcut list.
    pub mini_shortcuts: Vec<PathBuf>,
    /// Launch the GUI with every optional background subsystem off,
    /// no watcher, folder sizes, thumbnails, file-detail scan, metadata
    /// DB, volume-info refresh, or volume/power/stats watchers. The
    /// freeze-bisection switch (docs/features/FREEZE_DIAGNOSTICS.md);
    /// `FERAIL_SAFE_MODE=1` is the flagless spelling.
    pub safe_mode: bool,
}

/// One scripted mouse gesture for `--click-rows`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClickGesture {
    Click {
        row: usize,
        count: usize,
        /// Aim at the pane of a split window that does not have the focus
        /// (`o3` in the list), the way a user points at the other side.
        other_pane: bool,
    },
    /// Wait past the click-to-rename delay, so the next click is judged as
    /// a fresh gesture rather than half of a double-click.
    Pause,
}

pub fn parse_args() -> Args {
    let mut args = Args {
        archive: None,
        disk_usage_depth: 4,
        disk_usage_coloring: "category".to_string(),
        ..Args::default()
    };
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--screenshot" => args.screenshot = iter.next().map(PathBuf::from),
            "--unsafe-real-data" => args.unsafe_real_data = true,
            "--width" => args.width = iter.next().and_then(|s| s.parse().ok()),
            "--height" => args.height = iter.next().and_then(|s| s.parse().ok()),
            "--scale" => args.scale = iter.next().and_then(|s| s.parse().ok()),
            "--theme" => {
                args.theme = iter.next().and_then(|s| match s.as_str() {
                    "light" => Some(ThemeMode::Light),
                    "dark" => Some(ThemeMode::Dark),
                    _ => None,
                });
            }
            "--navigate" => {
                if let Some(p) = iter.next() {
                    args.navigate.push(PathBuf::from(p));
                }
            }
            "--navigate-parent" => args.navigate_parent = true,
            "--new-tab" => {
                if let Some(p) = iter.next() {
                    args.new_tabs.push(PathBuf::from(p));
                }
            }
            "--tab" => args.tab = iter.next().and_then(|s| s.parse().ok()),
            "--expand" => {
                if let Some(p) = iter.next() {
                    args.expand.push(PathBuf::from(p));
                }
            }
            "--view" => args.view = iter.next().map(|s| crate::grid::ViewMode::from_str(&s)),
            "--select-row" => args.select_row = iter.next().and_then(|s| s.parse().ok()),
            "--select-name" => args.select_name = iter.next(),
            "--click-rows" => {
                args.click_rows = iter
                    .next()
                    .map(|raw| {
                        raw.split(',')
                            .filter_map(|part| {
                                let part = part.trim();
                                if part == "pause" {
                                    return Some(ClickGesture::Pause);
                                }
                                let (part, other_pane) = match part.strip_prefix('o') {
                                    Some(rest) => (rest, true),
                                    None => (part, false),
                                };
                                let (row, count) = match part.split_once(':') {
                                    Some((r, c)) => (r, c.parse().unwrap_or(1)),
                                    None => (part, 1),
                                };
                                row.trim().parse().ok().map(|row| ClickGesture::Click {
                                    row,
                                    count,
                                    other_pane,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            }
            "--context-menu-row" => {
                args.context_menu_row = iter.next().and_then(|s| s.parse().ok())
            }
            "--context-menu-background" => args.context_menu_background = true,
            "--context-menu-at" => {
                args.context_menu_at = iter.next().and_then(|v| parse_point(&v))
            }
            "--menu-keys" => args.menu_keys = iter.next(),
            "--paste-history" => args.paste_history = true,
            "--menu-hidden" => args.menu_hidden = iter.next(),
            "--menu-layout" => args.menu_layout = iter.next(),
            "--scroll-wheel" => {
                args.scroll_wheel = iter.next().map(|list| {
                    list.split(',')
                        .filter_map(|n| n.trim().parse().ok())
                        .collect()
                })
            }
            "--platform-namespace" => args.platform_namespace = true,
            "--breadcrumb" => args.breadcrumb = iter.next(),
            "--keys" => args.keys = iter.next(),
            "--paste-source" => {
                if let Some(p) = iter.next() {
                    args.paste_sources.push(PathBuf::from(p));
                }
            }
            "--select-rows" => {
                if let Some(raw) = iter.next() {
                    args.select_rows = raw
                        .split(',')
                        .filter_map(|s| s.trim().parse::<usize>().ok())
                        .collect();
                }
            }
            "--splitter" => args.splitter = iter.next().and_then(|s| s.parse().ok()),
            "--scroll" => args.scroll = iter.next().and_then(|s| s.parse().ok()),
            "--edit-mode" => args.edit_mode = true,
            "--show-hidden" => args.show_hidden = true,
            "--activity-calendar" => crate::feature_settings::FORCE_ACTIVITY_CALENDAR
                .store(true, std::sync::atomic::Ordering::Relaxed),
            "--filter" => args.filter = iter.next(),
            "--search" => args.search = true,
            "--search-subtree" => args.search_subtree = iter.next(),
            "--save-search" => args.save_search = iter.next(),
            "--open-saved-search" => args.open_saved_search = iter.next(),
            "--find-duplicates" => args.find_duplicates = true,
            "--dupe-panel" => {
                args.find_duplicates = true;
                args.dupe_panel = true;
            }
            "--similar-images" => args.similar_images = true,
            "--filter-help" => args.filter_help = true,
            "--preview" => args.preview = true,
            "--sort" => {
                let raw = iter.next().unwrap_or_default();
                let (col, asc) = if let Some(c) = raw.strip_suffix("-desc") {
                    (c.to_string(), false)
                } else {
                    (raw, true)
                };
                args.sort = Some((col, asc));
            }
            "--properties" => args.properties = true,
            "--properties-keys" => args.properties_keys = iter.next(),
            "--mac-chrome" => args.mac_chrome = true,
            "--rename" => args.rename = true,
            "--inline-rename" => args.inline_rename = true,
            "--new-folder" => args.new_folder = true,
            "--bulk-rename" => args.bulk_rename = true,
            "--new-archive" => args.new_archive = true,
            "--go-to-folder" => args.go_to_folder = true,
            "--update-dialog" => args.update_dialog = iter.next(),
            "--update-notes" => {
                args.update_notes = iter.next().and_then(|p| std::fs::read_to_string(p).ok())
            }
            "--simulate-toast" => args.simulate_toast = iter.next(),
            "--simulate-progress" => {
                args.simulate_progress = Some(
                    iter.next()
                        .and_then(|v| v.parse::<f32>().ok())
                        .unwrap_or(-1.0),
                );
            }
            "--simulate-task-panel" => args.simulate_task_panel = true,
            "--simulate-stats" => args.simulate_stats = true,
            "--performance-hud" => args.performance_hud = true,
            "--simulate-slow-load" => args.simulate_slow_load = iter.next(),
            "--shortcuts-help" => args.shortcuts_help = Some(String::new()),
            "--shortcuts-help-filter" => args.shortcuts_help = iter.next(),
            "--ui-scale" => args.ui_scale = iter.next().and_then(|s| s.parse().ok()),
            "--sidebar-collapsed" => args.sidebar_collapsed = Some(true),
            "--sidebar-expanded" => args.sidebar_collapsed = Some(false),
            "--stash" => args.stash.extend(iter.next().map(PathBuf::from)),
            "--show-stash" => args.show_stash = true,
            "--disk-usage" => args.disk_usage = iter.next().map(PathBuf::from),
            "--du-results-only" => args.du_results_only = true,
            "--du-dupes" => args.du_dupes = true,
            "--du-zoom" => args.du_zoom = iter.next(),
            "--du-db" => args.du_db = iter.next().map(PathBuf::from),
            "--archive" => args.archive = iter.next().map(PathBuf::from),
            "--archive-preview-row" => {
                args.archive_preview_row = iter.next().and_then(|s| s.parse().ok())
            }
            "--archive-convert" => args.archive_convert = true,
            "--du-depth" => {
                if let Some(n) = iter.next().and_then(|s| s.parse().ok()) {
                    args.disk_usage_depth = n;
                }
            }
            "--du-coloring" => {
                if let Some(s) = iter.next() {
                    args.disk_usage_coloring = s;
                }
            }
            "--settings" => {
                args.settings = Some(iter.next().unwrap_or_default());
            }
            "--settings-saved" => args.settings_saved = true,
            "--viewer" => args.viewer = iter.next().map(PathBuf::from),
            "--text-editor" => args.text_editor = iter.next().map(PathBuf::from),
            "--image-editor" => args.image_editor = iter.next().map(PathBuf::from),
            "--viewer-adjust" => args.viewer_adjust = true,
            "--viewer-adjust-video" => args.viewer_adjust_video = true,
            "--viewer-rotate" => {
                args.viewer_rotate = iter.next().and_then(|s| s.parse().ok()).unwrap_or(1);
            }
            "--viewer-step" => {
                args.viewer_step = iter.next().and_then(|s| s.parse().ok()).unwrap_or(1);
            }
            "--icon-picker" => args.icon_picker = true,
            "--mini" => args.mini = true,
            "--mini-actions" => {
                args.mini = true;
                args.mini_actions = iter.next().and_then(|s| s.parse().ok());
            }
            "--mini-text-scale" => {
                args.mini = true;
                args.mini_text_scale = iter.next().and_then(|s| s.parse().ok());
            }
            "--mini-shortcut" => {
                args.mini = true;
                args.mini_shortcuts.extend(iter.next().map(PathBuf::from));
            }
            "--safe-mode" => args.safe_mode = true,
            "--drag-ghost" => args.drag_ghost = iter.next().and_then(|s| s.parse().ok()),
            // `ferail ~/Downloads`: a bare path opens the window there, the
            // same as `--navigate`. A file opens its folder.
            other if !other.starts_with('-') => {
                let path = launch_path(other);
                let folder = if path.is_file() {
                    path.parent().map(PathBuf::from).unwrap_or(path)
                } else {
                    path
                };
                args.navigate.push(folder);
            }
            "--help" | "-h" => {
                print_help();
                #[cfg(target_os = "aros")]
                if let Err(error) = crate::platform_shell::shutdown_file_clipboard() {
                    eprintln!("{error}");
                }
                std::process::exit(0);
            }
            _ => {}
        }
    }
    args
}

/// A command-line location as a path: a plain path, or a `file://` URL as
/// desktop launchers pass it (`file:///home/a/My%20Files`).
pub fn launch_path(arg: &str) -> PathBuf {
    let Some(rest) = arg.strip_prefix("file://") else {
        return PathBuf::from(arg);
    };
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    PathBuf::from(percent_decode(rest))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = s.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn print_help() {
    println!(
        "ferail-gpui: GPUI-stack file explorer

Without --screenshot, opens the GUI. With --screenshot <path>, renders
one frame off-screen, writes the PNG, and exits.

OPTIONS
  --screenshot <path>      Write a PNG to <path> and exit (no visible window).
                           Private Mode is enabled by default.
  --unsafe-real-data       Disable screenshot privacy. The PNG may contain real
                           names, paths, content, and identifying metadata.
  --width <N>              Logical width in DIPs (default 1180).
  --height <N>             Logical height in DIPs (default 760).
  --scale <factor>         Display scale factor (default 2.0).
  --theme light|dark       Theme (default: follow system appearance).
  --navigate <path>        Navigate the active tab to <path>. Repeatable.
  --navigate-parent        After --navigate, go up to the parent folder.
  --new-tab <path>         Open an additional tab at <path>. Repeatable.
  --tab <idx>              Set active tab index after --new-tab(s) apply.
  --expand <path>          Reveal & expand <path> in the sidebar tree. Repeatable.
  --select-row <N>         Set cursor to row N in the file pane.
  --select-name <name>     Set cursor to first row whose name equals <name>.
  --select-rows <a,b,c>    Multi-select rows by index. First = anchor, last = lead.
  --splitter <x>           Sidebar splitter position. Stage-2 stub.
  --scroll <y>             List scroll offset. Stage-2 stub.
  --show-hidden            Include dotfiles.
  --filter <text>          Set the filter input value.
  --search                 Focus the filter input (Cmd+F).
  --filter-help            Open the filter-syntax cheat sheet dialog.
  --similar-images         Seed the Similar Images panel with synthetic fixtures.
  --preview                Show preview pane (always on today).
  --sort <column[-desc]>   Sort by name | size | kind | magic | mtime | ant ± desc.
  --properties             Open Get Info pane. Lands in Stage 8.
  --properties-keys <list> Keystrokes sent to the Get Info window (`pause` waits).
  --rename                 Start inline rename for the selected row.
  --inline-rename          Explicit alias for --rename.
  --new-folder             Open the new-folder dialog.
  --bulk-rename            Open the bulk-rename dialog over the selection
                           (seeds rows 0-3 when --select-rows is absent).
  --edit-mode              Open breadcrumb edit mode. Lands in Stage 9.
  --go-to-folder           Open the Go to Folder prompt (Cmd+G).
  --mac-chrome             N/A in the GPUI shell (native chrome already).
  --simulate-toast <text>  Push an error toast. Lands in Stage 5.
  --simulate-progress <p>  Force-show the progress strip. Lands in Stage 5.
  --simulate-task-panel    Open task panel with fixtures. Lands in Stage 5.
  --simulate-stats         Show the status-bar stats segment with fixed values.
  --performance-hud        Show the opt-in GPUI frame/resource diagnostics HUD.
                           Env spelling: FERAIL_PERFORMANCE_HUD=1.
  --simulate-slow-load <name>  Force the slow-device skeleton loading view.
  --shortcuts-help[-filter] Open keyboard help overlay. Lands in Stage 9.
  --ui-scale <factor>      Apply UI zoom. Lands in Stage 9.
  --sidebar-collapsed      Render the icon-only sidebar without persisting it.
  --sidebar-expanded       Render the full sidebar without persisting it.
  --disk-usage <path>      Render disk-usage treemap. Lands in Stage 7.
  --du-results-only        With --disk-usage/--filter, show matching tiles only.
  --archive <path>         Render the archive workbench for <path>.
  --archive-preview-row N  With --archive: select row N and show its preview.
  --archive-convert        With --archive: open the Convert Archive dialog.
  --du-depth <N>           Treemap recursion depth (default 4).
  --du-coloring <mode>     'category' (default) or 'changes' (diff against
                           the previous scan of the same root; needs --du-db).
  --du-dupes               Show the duplicates overlay, largest group selected.
  --du-zoom <a/b/..>       Zoom through these folders once the scan is done.
  --save-search <name>     Save the --search-subtree search as a favorite.
  --open-saved-search <name>  Open the saved search with this name.
  --du-db <file>           Metadata DB for the Disk Usage scan history.
  --settings <page>        Open Settings instead of Shell.
                           appearance / files / layout / about.
  --paste-source <path>    Copy <path> into the current dir via the real
                           transfer worker (repeatable): captures the
                           post-paste select-what-landed behavior.
  --viewer <path>          Render the viewer window for <path> (file or
                           folder) instead of the shell.
  --viewer-adjust          Open the viewer's colour/enhance panel for capture.
  --viewer-rotate <n>      Rotate the viewer n clockwise quarter-turns.
  --viewer-step <n>        Advance n items in the viewer (after --viewer-rotate).
  --menu-hidden <spec>     Context-menu entries to hide for this run, as
                           `surface:id,id;surface:id` (the AppState form).
                           The user's own preference is never read here.
  --menu-layout <spec>     Context-menu arrangement for this run, as
                           `surface:token,token` with `-` for a separator.
  --keys <list>            Dispatch keystrokes through the real keymap, e.g.
                           'cmd-shift-n pause escape'. `pause` waits 300 ms;
                           `focus-shell` hands focus back to the Shell.
  --scroll-wheel <n[,n]>   Synthesise wheel notches at the window centre,
                           after every other step: positive n scrolls down,
                           negative up, a comma list runs in order (200,-80).
  --platform-namespace     Show the demo Shell-namespace surface (a fake
                           Recycle Bin). The real ones are Windows-only.
  --click-rows <list>      Real left clicks on rows: `row[:count]` items
                           separated by commas, `pause` waits past the
                           click-to-rename delay. `0,0:2` double-clicks row 0
                           (expects Open); `0,pause,0` expects rename. An
                           `o` prefix (`o3`) aims at the other pane of a
                           split window.
  --text-editor <path>     Render the built-in text-editor window for <path>.
  --image-editor <path>    Render the built-in image-editor window for <path>
                           with demo redaction/annotation strokes.
  --drag-ghost <N>         Render the drag cursor ghost for an N-item drag
                           (placeholder tiles) against a neutral backdrop.
  --safe-mode              Launch the GUI with all optional background work
                           disabled (fs watcher, folder sizes, thumbnails,
                           file-detail scan, metadata DB, volume/power/stats
                           watchers), for bisecting freezes. Env spelling:
                           FERAIL_SAFE_MODE=1. If the app still freezes,
                           press Ctrl+\\ in the launching terminal to write
                           a hang report and exit.
  -h, --help               Print this help.

EXAMPLES
  ferail-gpui --screenshot home.png --navigate ~/Documents
  ferail-gpui --screenshot multi.png --new-tab ~/Documents --new-tab ~/Downloads --tab 1
  ferail-gpui --screenshot filter.png --navigate . --filter toml --search
  ferail-gpui --screenshot dark.png --theme dark --navigate ~/Documents
"
    );
}

/// Run the headless screenshot path. Opens an invisible window, lets
/// one frame render, captures the framebuffer, writes a PNG, quits.
pub fn run(args: Args) -> Result<()> {
    crate::performance_hud::set_start_enabled(
        args.performance_hud || crate::performance_hud::from_env(),
    );
    // A capture opens fixture folders: it must not replace the tabs the
    // user's next real launch reopens.
    crate::privacy::freeze_session();
    // Before any menu is built, and only when asked: a capture never reads or
    // writes the user's own menu customization.
    if args.menu_hidden.is_some() || args.menu_layout.is_some() {
        crate::menu_plan::prefs::init(args.menu_hidden.as_deref(), args.menu_layout.as_deref());
    }
    let path = args
        .screenshot
        .clone()
        .context("--screenshot path required for headless mode")?;
    let width = args.width.unwrap_or(1180) as f32;
    let height = args.height.unwrap_or(760) as f32;
    let theme_mode = args.theme;
    let settings_page = args.settings.clone();
    let settings_saved = args.settings_saved;
    let disk_usage_root = args.disk_usage.clone();
    let disk_usage_filter = args.filter.clone();
    let du_results_only = args.du_results_only;
    let du_coloring = args.disk_usage_coloring.clone();
    let du_dupes = args.du_dupes;
    let du_zoom = args.du_zoom.clone();
    // `--du-db <file>`: give the Disk Usage capture a real metadata store so
    // the scan history (Changes since…) persists between runs.
    let du_db = args.du_db.clone();
    let viewer_target = args.viewer.clone();
    let viewer_adjust = args.viewer_adjust;
    let viewer_adjust_video = args.viewer_adjust_video;
    let viewer_rotate = args.viewer_rotate;
    let viewer_step = args.viewer_step;
    let text_editor_target = args.text_editor.clone();
    let image_editor_target = args.image_editor.clone();
    let drag_ghost = args.drag_ghost;
    let icon_picker = args.icon_picker;
    let mini = args.mini;
    let mini_actions = args.mini_actions;
    let mini_shortcuts = args.mini_shortcuts.clone();
    let mini_text_scale = args.mini_text_scale;

    let shell_args = ShellArgs::from(&args);

    let app = gpui_platform::application().with_assets(FeraAssets);
    app.run(move |cx| {
        gpui_component::init(cx);
        // Match the live app: focused controls use the compact tinted border,
        // not an outer ring that clipped settings rows can turn into a shadow.
        crate::boot::install_palette_app_actions(cx);
        gpui_component::Theme::global_mut(cx).focus_ring = false;
        // Wide enough for a path and an OS error on one line each.
        gpui_component::Theme::global_mut(cx).notification.width = gpui::px(460.);
        // Same language bootstrap as the live app, so screenshots can be
        // taken in any installed language.
        crate::i18n::init(cx);
        crate::text::install_platform_font_families(cx);
        // Real HTTP client, as in boot.rs, only exercised by
        // `--update-dialog live`; every other capture stays offline.
        #[cfg(not(target_os = "aros"))]
        if let Ok(client) = reqwest_client::ReqwestClient::user_agent(concat!(
            "Ferail/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/jonx/Ferail)"
        )) {
            cx.set_http_client(std::sync::Arc::new(client));
        }
        crate::shell::init(cx);
        // Register the dock icon: see comment in main.rs::run_gui;
        // must happen post-NSApplication-init.
        let _ = crate::platform_shell::set_app_icon_from_png_bytes(crate::app_icon::PNG);
        if let Some(mode) = theme_mode {
            Theme::change(mode, None, cx);
        }
        // Build the singleton ProcessState and register it as a
        // GPUI Global so the open_window factory (and any
        // subsequent Shell::new) can read it back.
        let process = Shell::build_process_state(cx);
        crate::process_state::install(cx, process);
        // Volumes are seeded empty and filled asynchronously; the fill
        // lands well within the pre-capture settle delay, so the
        // sidebar's Volumes section renders in screenshots.
        crate::process_state::fill_volumes_once(cx);

        let path = path.clone();
        let settings_page = settings_page.clone();
        let shell_args = shell_args.clone();
        let disk_usage_root = disk_usage_root.clone();
        let disk_usage_filter = disk_usage_filter.clone();
        let du_coloring = du_coloring.clone();
        if let Some(path) = du_db.as_ref() {
            match ferail_meta::MetadataDb::open(path) {
                Ok(db) => {
                    crate::process_state::process_state(cx)
                        .metadata_db
                        .replace(Some(std::sync::Arc::new(std::sync::Mutex::new(db))));
                }
                Err(e) => eprintln!("--du-db {}: {e}", path.display()),
            }
        }
        let viewer_target = viewer_target.clone();
        let text_editor_target = text_editor_target.clone();
        let image_editor_target = image_editor_target.clone();
        cx.spawn(async move |cx| {
            // Headless capture: `Window::render_to_image` samples an offscreen
            // render target with the window hidden: macOS via gpui_macos's
            // MetalRenderer, Windows via gpui_windows's D3D11 staging readback
            // (our render_to_image patch; docs/GPUI-UPSTREAM.md item 7). So the
            // window stays hidden on every platform: truly headless, no flash.
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: gpui::Point::default(),
                    size: gpui::size(px(width), px(height)),
                })),
                // Match the live GUI's title-bar mode (see
                // main.rs::open_shell_window_sized) so the screenshot
                // captures the same chrome the user actually sees:
                // gpui-component's TitleBar widget replaces the OS
                // default and hosts our brand + filter + nav row.
                show: false,
                focus: false,
                ..crate::shell_window_options()
            };
            // Open the window. Whether we hand back an
            // `Option<Entity<Shell>>` so the CLI flags can drive it
            // depends on whether this is the Shell or Settings path.
            #[allow(clippy::type_complexity)]
            let mut shell_entity: Option<Entity<Shell>> = None;
            let mut du_entity: Option<Entity<crate::disk_usage::DiskUsageView>> = None;
            let handle = cx
                .open_window(opts, |window, cx| {
                    if let Some(du_root) = disk_usage_root.clone() {
                        // Stage 7 headless DU window: skip the shell
                        // entirely, render the treemap straight into
                        // the screenshot frame.
                        let fs = std::sync::Arc::new(ferail_fs_native::NativeFs::new());
                        let canonical = std::fs::canonicalize(&du_root).unwrap_or(du_root.clone());
                        // Screenshot path has no owning Shell, so use
                        // a fresh standalone task registry + no notify.
                        let tasks = std::rc::Rc::new(std::cell::RefCell::new(
                            crate::tasks::TaskRegistry::new(),
                        ));
                        let view = cx.new(|cx| {
                            crate::disk_usage::DiskUsageView::new_for_screenshot(
                                canonical, fs, tasks, None, None, cx,
                            )
                        });
                        if let Some(filter) = disk_usage_filter.as_deref() {
                            view.update(cx, |view, cx| {
                                view.apply_filter(filter, cx);
                                view.set_filter_results_only_for_screenshot(du_results_only, cx);
                            });
                        }
                        view.update(cx, |view, cx| {
                            view.configure_for_screenshot(
                                du_coloring.as_str() == "changes",
                                du_dupes,
                                du_zoom.clone(),
                                cx,
                            );
                        });
                        du_entity = Some(view.clone());
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if let Some(target) = viewer_target.clone() {
                        // Headless viewer window: build the playlist
                        // straight from the filesystem (setup phase,
                        // not a render path).
                        let process = crate::process_state::process_state(cx);
                        let canonical = std::fs::canonicalize(&target).unwrap_or(target.clone());
                        let mut playlist = Vec::new();
                        if canonical.is_dir() {
                            let mut files: Vec<PathBuf> = std::fs::read_dir(&canonical)
                                .map(|rd| {
                                    rd.filter_map(|e| e.ok())
                                        .map(|e| e.path())
                                        .filter(|p| p.is_file())
                                        .collect()
                                })
                                .unwrap_or_default();
                            files.sort();
                            playlist.extend(files.into_iter().map(|p| {
                                let name = p
                                    .file_name()
                                    .map(|n| n.to_string_lossy().to_string())
                                    .unwrap_or_default();
                                crate::viewer::PlaylistEntry { path: p, name }
                            }));
                        } else {
                            let name = canonical
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default();
                            playlist.push(crate::viewer::PlaylistEntry {
                                path: canonical.clone(),
                                name,
                            });
                        }
                        let view = cx.new(|cx| {
                            crate::viewer::ViewerWindow::new(
                                playlist, 0, false, process, None, window, cx,
                            )
                        });
                        if viewer_adjust {
                            view.update(cx, |w, _| w.open_adjust_panel());
                        }
                        if viewer_adjust_video {
                            view.update(cx, |w, _| w.sim_full_adjust_panel());
                        }
                        if viewer_rotate != 0 || viewer_step != 0 {
                            view.update(cx, |w, cx| {
                                w.sim_rotate_then_step(viewer_rotate, viewer_step, cx)
                            });
                        }
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if let Some(target) = text_editor_target.clone() {
                        // Headless built-in text editor window
                        // (docs/features/TEXT_EDITOR.md): the off-thread read
                        // lands within the pre-capture settle delay.
                        let canonical = std::fs::canonicalize(&target).unwrap_or(target.clone());
                        let name = canonical
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let view = cx.new(|cx| {
                            crate::text_editor::TextEditorView::new(
                                canonical, name, None, None, None, window, cx,
                            )
                        });
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if let Some(target) = image_editor_target.clone() {
                        // Headless built-in image editor
                        // (docs/features/IMAGE_EDITOR.md), demo strokes on.
                        let canonical = std::fs::canonicalize(&target).unwrap_or(target.clone());
                        let name = canonical
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let view = cx.new(|cx| {
                            crate::image_edit::ImageEditView::new(
                                canonical, name, None, None, None, true, window, cx,
                            )
                        });
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if mini {
                        // Headless Mini Mode window. It sizes itself to its
                        // rows, so `--width` / `--height` only seed it.
                        let process = crate::process_state::process_state(cx);
                        let view = cx.new(|cx| {
                            crate::mini::MiniView::new_for_screenshot(
                                process,
                                mini_actions,
                                mini_shortcuts.clone(),
                                mini_text_scale,
                                window,
                                cx,
                            )
                        });
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if icon_picker {
                        // Headless icon-picker window: a standalone
                        // Favorites entity + dummy id is enough to paint the
                        // glyph grid (the grid is built from the asset
                        // bundle, independent of any favorite data).
                        let favorites = cx.new(|_| crate::favorites::Favorites::new(None));
                        let id = ferail_core::favorites::FavoriteId::new();
                        let view = cx.new(|cx| {
                            crate::favorite_icon_picker::IconPickerView::new(
                                favorites, id, window, cx,
                            )
                        });
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if let Some(n) = drag_ghost {
                        // Isolated drag-ghost preview: build a DragBadge
                        // for an N-item drag with placeholder tiles and
                        // render it against a neutral backdrop.
                        let count = n.max(1);
                        let palette = [
                            0x4f8cff_u32,
                            0xff8c42,
                            0x36c275,
                            0xc061ff,
                            0xffd23f,
                            0xff5d5d,
                        ];
                        let icons = (0..count.min(crate::file_list::GHOST_STACK_CAP))
                            .map(|i| placeholder_icon(palette[i % palette.len()]))
                            .collect();
                        let sample = [
                            "Annual Report.pdf",
                            "Q3 Budget.xlsx",
                            "Team Photo.jpg",
                            "Roadmap.key",
                        ];
                        let names = (0..count.min(crate::file_list::GHOST_STACK_CAP))
                            .map(|i| sample[i % sample.len()].into())
                            .collect();
                        let badge = cx.new(|_| crate::file_list::DragBadge {
                            names,
                            icons,
                            count,
                            offset: gpui::Point::default(),
                            native_owned: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                                false,
                            )),
                        });
                        let view = cx.new(|_| DragGhostPreview { badge });
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else if let Some(page) = settings_page.as_deref() {
                        let cat =
                            category_from_arg(if page.is_empty() { None } else { Some(page) });
                        let view = cx.new(|cx| SettingsView::new(cat, window, cx));
                        if settings_saved {
                            view.update(cx, |view, _| view.pin_saved_confirmation());
                        }
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    } else {
                        let process = crate::process_state::process_state(cx);
                        let view = cx.new(|cx| Shell::new(process, window, cx));
                        shell_entity = Some(view.clone());
                        cx.new(|cx| gpui_component::Root::new(view, window, cx))
                    }
                })
                .expect("failed to open window for screenshot");

            // Disk Usage: drive a real frame loop (one draw per vsync while
            // the view is dirty, like a visible window) until the scan and
            // any requested overlay have settled, so the capture shows the
            // finished state and FERAIL_DU_PROFILE sees honest frame costs.
            if let Some(du) = du_entity.clone() {
                let dirty = std::rc::Rc::new(std::cell::Cell::new(true));
                let flag = dirty.clone();
                let _observe = cx.update(|cx| cx.observe(&du, move |_, _| flag.set(true)));
                let started = std::time::Instant::now();
                while started.elapsed() < std::time::Duration::from_secs(180) {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(16))
                        .await;
                    if dirty.replace(false) {
                        let _ = cx.update_window(handle.into(), |_, window, cx| {
                            window.draw(cx).clear(cx);
                        });
                    }
                    if cx.update(|cx| du.read(cx).settled_for_screenshot()) {
                        break;
                    }
                }
                if crate::disk_usage::profile_enabled() {
                    eprintln!(
                        "du-prof screenshot settled after {} ms",
                        started.elapsed().as_millis()
                    );
                }
            }
            let simulate_slow_load = shell_args.simulate_slow_load.clone();
            // Read before `apply` consumes shell_args below.
            let capture_newest_window = shell_args.properties;
            let shell_for_late_flags = shell_entity.clone();
            // Windows other than the Shell (viewer, editors) take `--keys`
            // too: dispatched once the window has had time to load, with a
            // frame drawn after each keystroke as for the Shell.
            let window_keys = shell_entity
                .is_none()
                .then(|| shell_args.keys.clone())
                .flatten();
            if let Some(shell) = shell_entity {
                shell_args.apply(&shell, &handle, cx).await;
            }
            if let Some(keys) = window_keys {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(400))
                    .await;
                for k in keys.split_whitespace() {
                    if k == "pause" {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(300))
                            .await;
                        continue;
                    }
                    // `right-click`: move to the window centre, let a frame
                    // register the hover, then a real right mouse-down.
                    if k == "right-click" {
                        for down in [false, true] {
                            let _ = cx.update_window(handle.into(), |_, window, cx| {
                                let size = window.viewport_size();
                                let position = gpui::point(size.width / 2.0, size.height / 2.0);
                                let event = if down {
                                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                        button: gpui::MouseButton::Right,
                                        position,
                                        modifiers: gpui::Modifiers::default(),
                                        click_count: 1,
                                        first_mouse: false,
                                    })
                                } else {
                                    gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                        position,
                                        modifiers: gpui::Modifiers::default(),
                                        pressed_button: None,
                                    })
                                };
                                let _ = window.dispatch_event(event, cx);
                                window.draw(cx).clear(cx);
                            });
                        }
                        continue;
                    }
                    let _ = cx.update_window(handle.into(), |_, window, cx| {
                        if let Ok(ks) = gpui::Keystroke::parse(k) {
                            window.dispatch_keystroke(ks, cx);
                            window.draw(cx).clear(cx);
                        }
                    });
                }
                // A key that closed the window (Escape in the viewer) is a
                // result, not a crash: say so and stop, without a capture.
                if cx.update_window(handle.into(), |_, _, _| ()).is_err() {
                    eprintln!("window closed by --keys; no capture");
                    cx.update(|cx| cx.quit());
                    return;
                }
            }

            // Give async prefetch (magic / quarantine) time to land
            // before render_to_image samples. 2500ms covers a few
            // hundred entries' prefetch + a qlmanage round-trip for
            // the Quick Look thumbnail (which can take ~1s for
            // images, longer for PDFs).
            cx.background_executor()
                .timer(std::time::Duration::from_millis(2500))
                .await;
            // Slow-device skeleton: force the state the slow-load
            // timer sets when a first batch is overdue (real path:
            // Shell::load_path_for_tab). Exercises the genuine
            // loading()/render_loading render branch, only the
            // trigger is simulated, since a screenshot run can't spin
            // down a disk. Applied HERE, after the settle window: the
            // tab's real load lands during it, and its first batch
            // would (correctly) clear a flag set any earlier.
            if let (Some(label), Some(shell)) = (simulate_slow_load, shell_for_late_flags) {
                shell.update(cx, |s, cx| {
                    let table = s.active_tab().table.clone();
                    table.update(cx, |state, cx| {
                        state.delegate_mut().slow_load = Some(label.into());
                        state.refresh(cx);
                    });
                    cx.notify();
                });
            }

            // Get Info opens as its own OS window (entry_info::open), so a
            // --properties run captures that window: the newest one,
            // instead of the main shell behind it. On Windows that capture
            // must take the PrintWindow path directly: `render_to_image` on
            // a second live window re-renders its element tree outside the
            // normal frame loop, and every such pass leaks entity handles
            // into the quit assertion (observed as dozens of leaked
            // InputState handles after a --properties run).
            let capture_handle: AnyWindowHandle = if capture_newest_window {
                cx.update(|cx| cx.windows().last().copied())
                    .unwrap_or_else(|| handle.into())
            } else {
                handle.into()
            };
            if let (true, Some(keys)) = (capture_newest_window, args.properties_keys.clone()) {
                for k in keys.split_whitespace() {
                    if k == "pause" {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(300))
                            .await;
                        continue;
                    }
                    let _ = cx.update_window(capture_handle, |_, window, cx| {
                        if let Ok(ks) = gpui::Keystroke::parse(k) {
                            window.dispatch_keystroke(ks, cx);
                            window.draw(cx).clear(cx);
                        }
                    });
                }
            }
            // Secure default: prepare the requested real UI first, then arm
            // the process-wide fail-closed presentation before capture.  The
            // unsafe opt-out is intentionally verbose and screenshot-only.
            if !args.unsafe_real_data {
                cx.update(crate::private_mode::enter);
                for _ in 0..20 {
                    let state = cx.update(|_| crate::private_mode::state());
                    if matches!(state, crate::private_mode::State::Active { .. }) {
                        break;
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(5))
                        .await;
                }
                let state = cx.update(|_| crate::private_mode::state());
                assert!(
                    matches!(state, crate::private_mode::State::Active { .. }),
                    "Private Mode did not reach its protected active frame; screenshot aborted"
                );
            }
            #[cfg(windows)]
            let img = if capture_newest_window {
                capture_window_printwindow(&capture_handle, cx)
                    .await
                    .expect("screenshot capture failed")
            } else {
                capture_window(&capture_handle, cx)
                    .await
                    .expect("screenshot capture failed")
            };
            #[cfg(not(windows))]
            let img = capture_window(&capture_handle, cx)
                .await
                .expect("screenshot capture failed");

            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            img.save(&path).expect("write PNG");
            eprintln!("wrote {}", path.display());

            cx.update(crate::boot::drain_dev_callbacks_before_quit);
            // `remove_window` is applied by the event-loop turn after the
            // update above. Give teardown that turn before dropping App and
            // running gpui's leak assertion.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(20))
                .await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Headless capture: unified across platforms.
// ---------------------------------------------------------------------------
//
// The preferred path on every platform is gpui's `Window::render_to_image`,
// which samples an offscreen render target with the window hidden: macOS via
// gpui_macos's MetalRenderer, Windows via gpui_windows's D3D11 staging-texture
// readback. Nothing is ever shown, so there is no flash.
//
// But `render_to_image` on Windows only exists with our local patch applied
// (docs/GPUI-UPSTREAM.md item 7); a stock `gpui_windows` returns
// `Err("render_to_image not implemented for this platform")` at runtime, which
// used to abort `--screenshot` outright. Since CLAUDE.md requires a rendered
// screenshot for UI changes, that made UI work unverifiable on Windows.
//
// So Windows falls back to `PrintWindow` (ferail_shell_win32::capture.rs). That
// path needs the window genuinely shown: a never-shown DirectComposition swap
// chain presents no frame, so the fallback parks it at (-32000, -32000) with
// no taskbar button and no focus steal before reading it back.

async fn capture_window(handle: &AnyWindowHandle, cx: &mut AsyncApp) -> Result<image::RgbaImage> {
    #[cfg(feature = "screenshot-harness")]
    {
        // A hidden window gets no frame callbacks from the platform, so
        // the last rendered frame can predate everything the settle wait
        // delivered. Draw once here so the capture is the current state.
        let rendered = cx
            .update_window(*handle, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .map_err(|e| anyhow::anyhow!("update_window failed: {e}"))?;

        match rendered {
            Ok(img) => Ok(img),
            #[cfg(windows)]
            Err(primary) => capture_window_printwindow(handle, cx).await.map_err(|fallback| {
                anyhow::anyhow!(
                    "render_to_image failed: {primary}; PrintWindow fallback also failed: {fallback}"
                )
            }),
            #[cfg(not(windows))]
            Err(e) => Err(anyhow::anyhow!("render_to_image failed: {e}")),
        }
    }
    // Without the harness feature `Window::render_to_image` does not even
    // compile (it is test-support-gated in gpui); Windows still captures
    // through PrintWindow, other platforms lose --screenshot in packaged
    // builds: the dev workflow keeps the default feature.
    #[cfg(not(feature = "screenshot-harness"))]
    {
        #[cfg(windows)]
        {
            capture_window_printwindow(handle, cx).await
        }
        #[cfg(not(windows))]
        {
            let _ = (handle, cx);
            Err(anyhow::anyhow!(
                "--screenshot needs the screenshot-harness feature on this platform"
            ))
        }
    }
}

/// Windows fallback for [`capture_window`]: see the comment above.
#[cfg(windows)]
async fn capture_window_printwindow(
    handle: &AnyWindowHandle,
    cx: &mut AsyncApp,
) -> Result<image::RgbaImage> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let hwnd = cx
        .update_window(*handle, |_, window, _| {
            // UFCS: gpui::Window has an inherent `window_handle()` (the gpui
            // entity handle) that shadows the raw-window-handle trait method.
            match HasWindowHandle::window_handle(window).ok()?.as_raw() {
                RawWindowHandle::Win32(h) => Some(isize::from(h.hwnd)),
                _ => None,
            }
        })
        .map_err(|e| anyhow::anyhow!("update_window failed: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("no Win32 window handle"))?;

    crate::platform_shell::present_offscreen_for_capture(hwnd);

    // Let the compositor present at least one frame at the new position before
    // reading the front buffer back. This has to yield rather than block: the
    // window was only just shown, and a `thread::sleep` here would stall the
    // very message pump that has to service the paint we are waiting for.
    cx.background_executor()
        .timer(std::time::Duration::from_millis(400))
        .await;

    let (w, h, rgba) = crate::platform_shell::capture_window_rgba(hwnd)
        .map_err(|e| anyhow::anyhow!("capture_window_rgba: {e}"))?;
    image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| anyhow::anyhow!("capture buffer {w}x{h} does not match its length"))
}

// ---------------------------------------------------------------------------
// Shell-state mutation driven by CLI flags.
// ---------------------------------------------------------------------------

/// Subset of `Args` that mutates Shell state. Clone-safe so the
/// closure capture doesn't need to take `Args` ownership twice.
#[derive(Clone, Debug, Default)]
struct ShellArgs {
    navigate: Vec<PathBuf>,
    navigate_parent: bool,
    new_tabs: Vec<PathBuf>,
    tab: Option<usize>,
    show_hidden: bool,
    filter: Option<String>,
    search: bool,
    search_subtree: Option<String>,
    save_search: Option<String>,
    open_saved_search: Option<String>,
    find_duplicates: bool,
    dupe_panel: bool,
    similar_images: bool,
    filter_help: bool,
    select_row: Option<usize>,
    select_name: Option<String>,
    select_rows: Vec<usize>,
    /// Only read with the harness feature; the packaged build compiles this
    /// module with it off and would warn on a field nothing looks at.
    #[cfg_attr(not(feature = "screenshot-harness"), allow(dead_code))]
    platform_namespace: bool,
    scroll_wheel: Option<Vec<i32>>,
    context_menu_row: Option<usize>,
    menu_keys: Option<String>,
    paste_history: bool,
    click_rows: Vec<ClickGesture>,
    context_menu_background: bool,
    context_menu_at: Option<(f32, f32)>,
    view: Option<crate::grid::ViewMode>,
    breadcrumb: Option<String>,
    keys: Option<String>,
    paste_sources: Vec<PathBuf>,
    preview: bool,
    sort: Option<(String, bool)>,
    rename: bool,
    new_folder: bool,
    bulk_rename: bool,
    new_archive: bool,
    go_to_folder: bool,
    update_dialog: Option<String>,
    update_notes: Option<String>,
    archive: Option<PathBuf>,
    archive_preview_row: Option<usize>,
    archive_convert: bool,
    expand: Vec<PathBuf>,
    // Stage-deferred flags. Recorded so the apply step can emit a
    // single "stage X not yet wired" log warning per use, rather
    // than silently dropping the flag.
    properties: bool,
    edit_mode: bool,
    ui_scale: Option<f32>,
    sidebar_collapsed: Option<bool>,
    stash: Option<Vec<PathBuf>>,
    show_stash: bool,
    simulate_toast: Option<String>,
    simulate_progress: Option<f32>,
    simulate_task_panel: bool,
    simulate_stats: bool,
    simulate_slow_load: Option<String>,
    shortcuts_help: Option<String>,
    splitter: Option<f32>,
    scroll: Option<f32>,
}

/// `x,y` in window pixels.
/// The mouse events of a click (`x,y`) or of a press dragged to a second
/// point and released there (`x,y~x,y`), for the `@` token of `--keys`.
fn pointer_events(raw: &str) -> Option<Vec<gpui::PlatformInput>> {
    let (from, to) = match raw.split_once('~') {
        Some((from, to)) => (parse_point(from)?, Some(parse_point(to)?)),
        None => (parse_point(raw)?, None),
    };
    let at = |(x, y): (f32, f32)| gpui::point(px(x), px(y));
    let modifiers = gpui::Modifiers::default();
    let button = gpui::MouseButton::Left;
    let moved = |position, pressed_button| {
        gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position,
            modifiers,
            pressed_button,
        })
    };
    let mut events = vec![
        moved(at(from), None),
        gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
            button,
            position: at(from),
            modifiers,
            click_count: 1,
            first_mouse: false,
        }),
    ];
    if let Some(to) = to {
        events.push(moved(at(to), Some(button)));
    }
    events.push(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
        button,
        position: at(to.unwrap_or(from)),
        modifiers,
        click_count: 1,
    }));
    Some(events)
}

fn parse_point(raw: &str) -> Option<(f32, f32)> {
    let (x, y) = raw.split_once(',')?;
    Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
}

impl From<&Args> for ShellArgs {
    fn from(a: &Args) -> Self {
        Self {
            navigate: a.navigate.clone(),
            navigate_parent: a.navigate_parent,
            new_tabs: a.new_tabs.clone(),
            tab: a.tab,
            show_hidden: a.show_hidden,
            filter: a.filter.clone(),
            search: a.search,
            search_subtree: a.search_subtree.clone(),
            save_search: a.save_search.clone(),
            open_saved_search: a.open_saved_search.clone(),
            find_duplicates: a.find_duplicates,
            dupe_panel: a.dupe_panel,
            similar_images: a.similar_images,
            filter_help: a.filter_help,
            select_row: a.select_row,
            select_name: a.select_name.clone(),
            select_rows: a.select_rows.clone(),
            platform_namespace: a.platform_namespace,
            scroll_wheel: a.scroll_wheel.clone(),
            context_menu_row: a.context_menu_row,
            menu_keys: a.menu_keys.clone(),
            paste_history: a.paste_history,
            click_rows: a.click_rows.clone(),
            context_menu_background: a.context_menu_background,
            context_menu_at: a.context_menu_at,
            view: a.view,
            breadcrumb: a.breadcrumb.clone(),
            keys: a.keys.clone(),
            paste_sources: a.paste_sources.clone(),
            preview: a.preview,
            sort: a.sort.clone(),
            rename: a.rename || a.inline_rename,
            new_folder: a.new_folder,
            bulk_rename: a.bulk_rename,
            new_archive: a.new_archive,
            go_to_folder: a.go_to_folder,
            update_dialog: a.update_dialog.clone(),
            update_notes: a.update_notes.clone(),
            archive: a.archive.clone(),
            archive_preview_row: a.archive_preview_row,
            archive_convert: a.archive_convert,
            expand: a.expand.clone(),
            properties: a.properties,
            edit_mode: a.edit_mode,
            ui_scale: a.ui_scale,
            sidebar_collapsed: a.sidebar_collapsed,
            // Always replace the saved Stash, so a capture never shows
            // (or depends on) what the user has set aside.
            stash: Some(a.stash.clone()),
            show_stash: a.show_stash,
            simulate_toast: a.simulate_toast.clone(),
            simulate_progress: a.simulate_progress,
            simulate_task_panel: a.simulate_task_panel,
            simulate_stats: a.simulate_stats,
            simulate_slow_load: a.simulate_slow_load.clone(),
            shortcuts_help: a.shortcuts_help.clone(),
            splitter: a.splitter,
            scroll: a.scroll,
        }
    }
}

impl ShellArgs {
    /// Apply each flag onto the live Shell entity in the headless
    /// window. Each mutation runs on the foreground executor via
    /// `update`. Flags blocked on a later harvest stage emit a log
    /// warning via the `crate::log_warn!` macro and don't fail.
    async fn apply(
        self,
        shell: &Entity<Shell>,
        handle: &WindowHandle<gpui_component::Root>,
        cx: &mut AsyncApp,
    ) {
        for path in self.navigate.iter() {
            let path = path.clone();
            let p = cx
                .background_executor()
                .spawn(async move { canonicalize_or_passthrough(&path) })
                .await;
            shell.update(cx, |s, cx| s.navigate(p, cx));
        }
        if self.navigate_parent {
            // Let the child dir's enumeration settle so `current_dir`
            // and the streamed model are real, then go up. The
            // came-from folder is seeded as the selection; give the
            // parent's batches a beat to reconcile + scroll it in.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            shell.update(cx, |s, cx| s.navigate_parent(cx));
            cx.background_executor()
                .timer(std::time::Duration::from_millis(700))
                .await;
        }
        for path in self.new_tabs.iter() {
            let path = path.clone();
            let p = cx
                .background_executor()
                .spawn(async move { canonicalize_or_passthrough(&path) })
                .await;
            // `make_tab` needs `&mut Window` to build the TableState
            // entity and subscribe to it, so route through the
            // window handle rather than the shell entity directly.
            let shell_for_tab = shell.clone();
            let _ = handle.update(cx, move |_root, window, cx| {
                shell_for_tab.update(cx, |s, cx| {
                    let id = s.process.fs.id_for_path(&p);
                    s.process
                        .node_store
                        .borrow_mut()
                        .get_or_create_path_with_id(p.clone(), id);
                    let tab = s.make_tab(p.clone(), id, window, cx);
                    s.tabs.push(tab);
                    s.active = s.tabs.len() - 1;
                    let cur = s.active_tab().current_dir.clone();
                    s.load_path(cur, cx);
                });
            });
        }
        if let Some(idx) = self.tab {
            shell.update(cx, |s, cx| s.select_tab(idx, cx));
        }
        if let Some(mode) = self.view {
            // `set_view_mode` focuses the grid, which needs `&mut Window`.
            let shell_for_view = shell.clone();
            let _ = handle.update(cx, move |_root, window, cx| {
                shell_for_view.update(cx, |s, cx| s.set_view_mode(mode, window, cx));
            });
        }
        for path in self.expand.iter() {
            let path = path.clone();
            let p = cx
                .background_executor()
                .spawn(async move { canonicalize_or_passthrough(&path) })
                .await;
            shell.update(cx, |s, cx| {
                s.reveal_path_in_tree(&p, cx);
                cx.notify();
            });
        }
        if self.show_hidden {
            shell.update(cx, |s, cx| {
                if !s.show_hidden {
                    s.toggle_hidden(cx);
                }
            });
        }
        if let Some(text) = self.filter.clone() {
            // Sync the InputState (visual) AND drive load_path
            // (data). InputState::set_value deliberately suppresses
            // InputEvent::Change so the subscription doesn't fire:
            // we have to plumb both ends manually from the CLI.
            let text_for_input = text.clone();
            let text_for_data = text.clone();
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    let input = s.active_tab().filter_input.clone();
                    input.update(cx, |state, cx| {
                        state.set_value(text_for_input.clone(), window, cx);
                    });
                    s.active_tab_mut().filter_text = text_for_data.clone();
                    let path = s.active_tab().current_dir.clone();
                    s.load_path(path, cx);
                });
            });
        }
        if self.search {
            // Focus the filter input. cx.update_window threads the
            // Window through; we have to use update_window_in here
            // so the input gets a real window reference.
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    s.focus_filter_input(window, cx);
                });
            });
        }
        if let Some(needle) = self.search_subtree.clone() {
            // Sync the filter input (visual) then launch the recursive
            // search, exactly as Enter-in-the-filter-box does.
            let text_for_input = needle.clone();
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    let tab_id = s.active_tab().id;
                    let input = s.active_tab().filter_input.clone();
                    input.update(cx, |state, cx| {
                        state.set_value(text_for_input.clone(), window, cx);
                    });
                    s.start_subtree_search(tab_id, needle.clone(), None, cx);
                });
            });
        }
        if let Some(name) = self.save_search.clone() {
            // Favorites hydrate from the metadata DB a moment after the
            // window opens and replace what is in memory: save after.
            let shell = shell.clone();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(600))
                    .await;
                shell.update(cx, |s, cx| {
                    let tab_id = s.active_tab().id;
                    if s.save_search_in_tab(tab_id, name, None, cx).is_none() {
                        crate::log_warn!(90, "--save-search: the tab shows no search to save");
                    }
                });
            })
            .detach();
        }
        if let Some(name) = self.open_saved_search.clone() {
            // Favorites hydrate from the metadata DB a moment after the
            // window opens: look for the row until it is there.
            let shell = shell.clone();
            let handle = *handle;
            cx.spawn(async move |cx| {
                for _ in 0..50 {
                    let opened = cx.update_window(handle.into(), |_, window, cx| {
                        shell.update(cx, |s, cx| {
                            let id = s
                                .process
                                .favorites()
                                .read(cx)
                                .entries()
                                .iter()
                                .find(|f| {
                                    f.target.saved_search().is_some()
                                        && f.effective_label() == name
                                })
                                .map(|f| f.id);
                            match id {
                                Some(id) => {
                                    s.open_saved_search(id, false, window, cx);
                                    true
                                }
                                None => false,
                            }
                        })
                    });
                    if !matches!(opened, Ok(false)) {
                        return;
                    }
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(100))
                        .await;
                }
                crate::log_warn!(90, "--open-saved-search: no saved search named {name}");
            })
            .detach();
        }
        if self.filter_help {
            // Same entry point as the (?) button beside the filter field.
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                crate::filter_help::open_filter_help_dialog(window, cx);
            });
        }
        if self.find_duplicates {
            let force_panel = self.dupe_panel;
            shell.update(cx, |s, cx| {
                let tab_id = s.active_tab().id;
                s.start_duplicate_scan(tab_id, ferail_fs_native::DupeMode::Exact, None, cx);
                if force_panel {
                    if let Some(dm) = s
                        .active_tab_mut()
                        .tool_result
                        .as_mut()
                        .and_then(|surface| surface.dupe_mode_mut())
                    {
                        dm.presentation = crate::feature_settings::DupePresentation::Panel;
                    }
                }
            });
        }
        if self.similar_images {
            shell.update(cx, |shell, cx| shell.seed_similar_images_for_screenshot(cx));
        }
        // Explicit either way: the user's persisted preview choice must not
        // leak into captures that did not ask for the pane.
        let preview = self.preview;
        shell.update(cx, |s, cx| {
            s.preview_visible = preview;
            cx.notify();
        });
        if let Some(text) = self.breadcrumb.clone() {
            // Enter breadcrumb edit mode and SIMULATE TYPING `text`
            // (via the EntityInputHandler trait method, so the ordinary
            // InputEvent::Change path runs exactly as it does for real
            // keystrokes). Used to capture the Cmd+L autocomplete menu.
            let shell_for_edit = shell.clone();
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell_for_edit.update(cx, |s, cx| {
                    s.breadcrumb_edit.begin(s.active_tab().id, text.clone());
                    let input = s.breadcrumb_input.clone();
                    input.update(cx, |state, cx| {
                        state.focus(window, cx);
                        use gpui::EntityInputHandler;
                        let end = state.value().encode_utf16().count();
                        state.replace_text_in_range(Some(0..end), &text, window, cx);
                    });
                    cx.notify();
                });
            });
        }
        // Open the shortcuts/command-palette overlay BEFORE `--keys`
        // so a test can drive it with the keyboard (type is seeded via
        // the filter flag; Enter runs the top match).
        if let Some(initial_filter) = self.shortcuts_help.clone() {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    s.open_shortcuts_help(initial_filter, window, cx);
                });
            });
        }
        // Before `--keys` so a capture can drive the prompt with real
        // keystrokes (`--go-to-folder --keys enter`).
        if self.go_to_folder {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    s.open_go_to_folder_prompt(true, window, cx);
                });
            });
        }
        // Gated: the demo provider only exists with the harness feature, and
        // a packaged build compiles this module with the feature off. Without
        // this the release build fails on a symbol CI never looks for, since
        // CI builds with default features and the packaging script does not.
        #[cfg(feature = "screenshot-harness")]
        if self.platform_namespace {
            // After the boot listing has settled, not before: opening the
            // surface first only to have the startup load replace it is
            // exactly the race that made this flag look broken. It still runs
            // before any selection or menu step, which resolve against
            // whatever surface the tab ends up showing.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            shell.update(cx, |shell, cx| {
                let (provider, initial) = crate::platform_namespace::DemoNamespaceProvider::new();
                if let Err(kind) = shell.open_platform_namespace(provider, initial, cx) {
                    crate::log_warn!(90, "--platform-namespace: {kind:?}");
                }
            });
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;
        }
        if let Some(state) = self.update_dialog.clone() {
            let _ = cx.update_window((*handle).into(), |_, _window, cx| {
                crate::update_check::seed_dialog_for_screenshot(
                    &state,
                    self.update_notes.clone(),
                    cx,
                );
            });
        }
        if !self.paste_sources.is_empty() {
            // Let the initial enumeration land so the paste's in-place
            // reload has live rows to swap over, then run the REAL
            // transfer worker: completion queues the pasted names for
            // selection and the reload applies them (FILE_OPS.md
            // "Post-op selection"). The wait after gives plan → engine →
            // completion → reload time to finish before capture.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(700))
                .await;
            let sources = self.paste_sources.clone();
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    let dest = s.active_tab().current_dir.clone();
                    s.spawn_transfer_op(
                        sources,
                        dest,
                        crate::shell::TransferMode::Copy,
                        window,
                        cx,
                    );
                });
            });
            cx.background_executor()
                .timer(std::time::Duration::from_millis(800))
                .await;
        }
        if self.select_row.is_some()
            || self.select_name.is_some()
            || !self.select_rows.is_empty()
            || self.bulk_rename
            || self.new_archive
        {
            // Selection flags resolve against the loaded entry list,
            // but `navigate` streams its enumeration: give the
            // batches (and the magic/quarantine prefetch they kick
            // off) a beat to apply before resolving rows by index or
            // name. The main settle timer only runs AFTER apply().
            cx.background_executor()
                .timer(std::time::Duration::from_millis(700))
                .await;
        }
        if let Some(row) = self.select_row {
            shell.update(cx, |s, cx| {
                s.select_row_index(row, cx);
                if let Some(p) = s.path_for_row(row, cx) {
                    crate::preview::request(s, p, cx);
                }
            });
        }
        if !self.select_rows.is_empty() {
            let rows = self.select_rows.clone();
            shell.update(cx, |s, cx| {
                s.select_row_indices(&rows, cx);
            });
        }
        if let Some(name) = self.select_name.clone() {
            shell.update(cx, |s, cx| {
                let idx = s
                    .active_tab()
                    .table
                    .read(cx)
                    .delegate()
                    .entries
                    .iter()
                    .position(|e| e.name.as_ref() == name);
                if let Some(i) = idx {
                    s.select_row_index(i, cx);
                    if let Some(p) = s.path_for_row(i, cx) {
                        crate::preview::request(s, p, cx);
                    }
                }
            });
        }
        // Selection is streamed, so resolve it before rename reads the lead
        // row. Keyboard dispatch follows this block so
        // `--rename --keys escape|enter` reaches the mounted editor rather
        // than the file list.
        if self.rename {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    if s.active_tab().lead.is_none() {
                        s.select_row_index(0, cx);
                    }
                    s.trigger_rename(window, cx);
                });
            });
        }
        if let Some(steps) = self.scroll_wheel.clone() {
            // After the keys below would have run, so a capture can open a
            // surface with --keys and then scroll it. Real ScrollWheel input
            // through the window: nothing else exercises a scroll extent, and
            // an extent that stops short is invisible to any other probe.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            for step in steps {
                let (count, dy) = if step < 0 {
                    (-step, 120.0)
                } else {
                    (step, -120.0)
                };
                for _ in 0..count {
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        let bounds = window.bounds();
                        let position =
                            gpui::point(bounds.size.width / 2.0, bounds.size.height / 2.0);
                        let _ = window.dispatch_event(
                            gpui::PlatformInput::ScrollWheel(gpui::ScrollWheelEvent {
                                position,
                                delta: gpui::ScrollDelta::Pixels(gpui::point(
                                    gpui::px(0.0),
                                    gpui::px(dy),
                                )),
                                modifiers: gpui::Modifiers::default(),
                                touch_phase: gpui::TouchPhase::Moved,
                            }),
                            cx,
                        );
                        // A hidden window gets no frames, and scroll extents
                        // are clamped while drawing: draw once per notch as a
                        // live window would between wheel events.
                        window.draw(cx).clear(cx);
                    });
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(16))
                        .await;
                }
            }
        }
        // Before `--keys` and the context-menu stages, so both can act on
        // the Stash and its listing.
        if let Some(paths) = self.stash.clone() {
            shell.update(cx, |s, cx| {
                s.process.stash_ephemeral.set(true);
                *s.process.stash.borrow_mut() = crate::stash::Stash::new(paths);
                cx.notify();
            });
        }
        if self.show_stash {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| s.open_stash(window, cx));
            });
        }
        if let Some(keys) = self.keys.clone() {
            // Let async UI (for example a completion worker) land before
            // dispatching through the real focus/keymap path.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            for k in keys.split_whitespace() {
                if k == "pause" {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(300))
                        .await;
                    // A hidden window gets no frames: draw so the next
                    // keystroke dispatches against what is now on screen.
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        window.draw(cx).clear(cx);
                    });
                    continue;
                }
                // `@x,y` clicks a window point; `@x,y~x,y` presses on the
                // first and releases on the second.
                if let Some(events) = k.strip_prefix('@').and_then(pointer_events) {
                    for event in events {
                        let _ = cx.update_window((*handle).into(), |_, window, cx| {
                            let _ = window.dispatch_event(event, cx);
                            window.draw(cx).clear(cx);
                        });
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(40))
                            .await;
                    }
                    continue;
                }
                // `focus-shell` moves focus back to the Shell, as closing the
                // macOS menu bar does after a menu command opens a dialog.
                if k == "focus-shell" {
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        let focus = shell.read(cx).focus_handle.clone();
                        focus.focus(window, cx);
                        window.draw(cx).clear(cx);
                    });
                    continue;
                }
                let _ =
                    cx.update_window(
                        (*handle).into(),
                        |_, window, cx| match gpui::Keystroke::parse(k) {
                            Ok(ks) => {
                                window.dispatch_keystroke(ks, cx);
                                window.draw(cx).clear(cx);
                            }
                            Err(e) => crate::log_warn!(90, "--keys: bad keystroke {k:?}: {e}"),
                        },
                    );
            }
        }
        if let Some((col, asc)) = self.sort.clone() {
            shell.update(cx, |s, cx| {
                crate::file_list::apply_sort(&s.active_tab().table, &col, asc, cx);
            });
        }
        let mut first_click = true;
        for gesture in self.click_rows.iter().copied() {
            let (row, count, other_pane) = match gesture {
                ClickGesture::Pause => {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(800))
                        .await;
                    continue;
                }
                ClickGesture::Click {
                    row,
                    count,
                    other_pane,
                } => (row, count, other_pane),
            };
            // Real left clicks through the window's event path. Only the
            // first one waits for the streamed enumeration; the rest follow
            // closely, so `0,0:2` is a genuine double-click rather than two
            // separate clicks. Insert `pause` for the latter.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(if first_click {
                    700
                } else {
                    60
                }))
                .await;
            first_click = false;
            let point = shell.read_with(cx, |s, cx| {
                let idx = if other_pane {
                    s.other_pane_index()?
                } else {
                    s.active
                };
                s.tabs[idx].table.read(cx).row_center(row)
            });
            let Some(position) = point else {
                crate::log_warn!(90, "--click-rows {row}: row not laid out / out of view");
                continue;
            };
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                let _ = window.dispatch_event(
                    gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                        position,
                        modifiers: gpui::Modifiers::default(),
                        pressed_button: None,
                    }),
                    cx,
                );
            });
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                let _ = window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        position,
                        modifiers: gpui::Modifiers::default(),
                        click_count: count,
                        first_mouse: false,
                    }),
                    cx,
                );
                let _ = window.dispatch_event(
                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                        button: gpui::MouseButton::Left,
                        position,
                        modifiers: gpui::Modifiers::default(),
                        click_count: count,
                    }),
                    cx,
                );
            });
        }
        if let Some(row) = self.context_menu_row {
            // Right-click a row for real: the context menu is built by a
            // MouseDown listener (gpui-component's `ContextMenu` element),
            // so there is no action to dispatch, only an actual click
            // opens it. Wait for the streamed enumeration first, since the
            // click point is derived from the laid-out row geometry.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(700))
                .await;
            // Row geometry is recorded during paint, and the off-screen
            // window paints only when asked: draw once so it exists.
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                window.draw(cx).clear(cx);
            });
            let point = shell.read_with(cx, |s, cx| s.active_tab().table.read(cx).row_center(row));
            match point {
                Some(position) => {
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        // Move first: the menu's listener gates on its
                        // hitbox being hovered, and hover follows the last
                        // mouse position (a preceding `--keys` would
                        // otherwise leave the window in keyboard mode).
                        let _ = window.dispatch_event(
                            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                position,
                                modifiers: gpui::Modifiers::default(),
                                pressed_button: None,
                            }),
                            cx,
                        );
                    });
                    // Let that frame paint so the hitbox hit-test sees the
                    // new mouse position, then click.
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        let _ = window.dispatch_event(
                            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                button: gpui::MouseButton::Right,
                                position,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            cx,
                        );
                    });
                }
                None => crate::log_warn!(
                    90,
                    "--context-menu-row {row}: row not laid out / out of view"
                ),
            }
        }
        if self.context_menu_background || self.context_menu_at.is_some() {
            // Same dance as `--context-menu-row`, aimed at the body's
            // midpoint instead of a row: move (so the menu's hitbox reads
            // as hovered), let a frame paint, then a real right-click.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(700))
                .await;
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                window.draw(cx).clear(cx);
            });
            let point = match self.context_menu_at {
                Some((x, y)) => Some(gpui::point(px(x), px(y))),
                None => {
                    shell.read_with(cx, |s, cx| s.active_tab().table.read(cx).body_center())
                }
            };
            match point {
                Some(position) => {
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        let _ = window.dispatch_event(
                            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                                position,
                                modifiers: gpui::Modifiers::default(),
                                pressed_button: None,
                            }),
                            cx,
                        );
                    });
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(200))
                        .await;
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        let _ = window.dispatch_event(
                            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                                button: gpui::MouseButton::Right,
                                position,
                                modifiers: gpui::Modifiers::default(),
                                click_count: 1,
                                first_mouse: false,
                            }),
                            cx,
                        );
                    });
                }
                None => crate::log_warn!(90, "--context-menu-background: table not laid out"),
            }
        }
        if self.paste_history {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    let now = ferail_core::now_unix();
                    let mut history = s.process.clipboard_history.borrow_mut();
                    let docs = std::path::Path::new("/Users/demo/Documents");
                    history.record(
                        vec![docs.join("Budget 2027.xlsx")],
                        false,
                        now - 12 * 60,
                    );
                    history.record(
                        (1..=4).map(|i| docs.join(format!("photo-{i}.jpg"))).collect(),
                        true,
                        now - 25 * 60,
                    );
                    history.record(vec![docs.join("Rapport annuel.pdf")], false, now - 40);
                    drop(history);
                    window.dispatch_action(Box::new(crate::shell::PasteFromHistory), cx);
                });
            });
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
        }
        if let Some(keys) = self.menu_keys.clone() {
            // The menu mounts on the frame after the click; give it (and a
            // warmed Open With submenu) time before walking it.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(400))
                .await;
            for k in keys.split_whitespace() {
                // `pause` lets a dialog mount or a background run finish.
                if k == "pause" {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(300))
                        .await;
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        window.draw(cx).clear(cx);
                    });
                    continue;
                }
                // `@x,y` clicks that window point, as a mouse user would.
                if let Some((x, y)) = k.strip_prefix('@').and_then(parse_point) {
                    let position = gpui::point(px(x), px(y));
                    let modifiers = gpui::Modifiers::default();
                    let button = gpui::MouseButton::Left;
                    for event in [
                        gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                            position,
                            modifiers,
                            pressed_button: None,
                        }),
                        gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                            button,
                            position,
                            modifiers,
                            click_count: 1,
                            first_mouse: false,
                        }),
                        gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                            button,
                            position,
                            modifiers,
                            click_count: 1,
                        }),
                    ] {
                        let _ = cx.update_window((*handle).into(), |_, window, cx| {
                            let _ = window.dispatch_event(event, cx);
                            window.draw(cx).clear(cx);
                        });
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(80))
                            .await;
                    }
                    continue;
                }
                let _ = cx.update_window((*handle).into(), |_, window, cx| {
                    match gpui::Keystroke::parse(k) {
                        Ok(ks) => {
                            window.dispatch_keystroke(ks, cx);
                            window.draw(cx).clear(cx);
                        }
                        Err(e) => crate::log_warn!(90, "--menu-keys: bad keystroke {k:?}: {e}"),
                    }
                });
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
            }
        }
        if self.new_folder {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    s.trigger_new_folder(window, cx);
                });
            });
        }
        if self.bulk_rename {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    // The handler needs a 2+ selection; seed the first
                    // four rows unless --select-rows provided one. (The
                    // enumeration settle wait above already ran: the
                    // flag is included in its condition.)
                    if self.select_rows.is_empty() {
                        s.select_row_indices(&[0, 1, 2, 3], cx);
                    }
                    s.trigger_bulk_rename(window, cx);
                });
            });
        }
        if let Some(arc) = self.archive.clone() {
            // Drive the real path: select the archive row in its folder and
            // dispatch the same action the context menu does, so the capture
            // exercises the shipping code rather than a bespoke harness view.
            let canonical = std::fs::canonicalize(&arc).unwrap_or(arc.clone());
            let conversion_source = canonical.clone();
            let view = cx
                .update_window((*handle).into(), |_, window, cx| {
                    shell.update(cx, |s, cx| {
                        s.open_archive_path(canonical, window, cx);
                        s.active_archive_view()
                    })
                })
                .ok()
                .flatten();
            if view.is_some() && (self.archive_preview_row.is_some() || self.archive_convert) {
                // The table of contents is read off-thread, so the rows don't
                // exist yet, selecting now would find nothing. Let the read
                // land, then drive the selection and preview.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(700))
                    .await;
                if let (Some(view), Some(row)) = (view.clone(), self.archive_preview_row) {
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        // Outside the Shell update: enabling preview reveals the
                        // shell's pane, and gpui forbids a reentrant update.
                        view.update(cx, |v, cx| v.preview_row_for_capture(row, window, cx));
                    });
                    // And let the staged extraction + preview decode land.
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(900))
                        .await;
                }
                if self.archive_convert {
                    let _ = cx.update_window((*handle).into(), |_, window, cx| {
                        crate::archive_convert::open_dialog(
                            conversion_source.clone(),
                            ferail_archive::Format::from_path(&conversion_source.to_string_lossy()),
                            None,
                            shell.clone(),
                            window,
                            cx,
                        );
                    });
                    // Dialog attachment is finalized on the next frame. Give
                    // it one short settle window so the capture contains the
                    // actual conversion surface, not the frame immediately
                    // before it appeared.
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(250))
                        .await;
                    // Hidden windows do not continuously animate. Repaint
                    // once after gpui-component's 250 ms dialog fade so the
                    // screenshot samples the settled modal instead of its
                    // initial zero-opacity animation frame.
                    shell.update(cx, |_, cx| cx.notify());
                }
            }
        }
        if self.new_archive {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    // Seed a small selection so the dialog has sources.
                    if self.select_rows.is_empty() {
                        s.select_row_indices(&[0, 1], cx);
                    }
                    s.trigger_new_archive(window, cx);
                });
            });
        }

        // Stage 5.b: status-bar progress / task panel simulation.
        if let Some(p) = self.simulate_progress {
            shell.update(cx, |s, cx| {
                s.simulated_progress = Some(p);
                cx.notify();
            });
        }
        if self.simulate_stats {
            shell.update(cx, |s, cx| {
                s.simulated_stats = true;
                cx.notify();
            });
        }
        if self.simulate_task_panel {
            shell.update(cx, |s, cx| {
                s.task_panel_open = true;
                let mut reg = s.process.tasks.borrow_mut();
                // A long-running transfer with full stats: the richest
                // row shape (rate, ETA, current file, cancel button) so
                // the layout is exercised end to end. Backdated past
                // SURFACE_DELAY or the one-frame capture renders an
                // empty panel.
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let transfer = reg.begin_with_cancel(
                    crate::tasks::TaskKind::FileOp,
                    format!(
                        "Moving {} to {}\u{2026}",
                        crate::emphasis::name("D4Mac"),
                        crate::emphasis::name("Backup")
                    ),
                    flag,
                );
                reg.update(transfer, 0.05);
                reg.update_transfer(
                    transfer,
                    crate::tasks::TransferStats {
                        bytes_done: 8_589_934_592,
                        bytes_total: 176_318_182_195,
                        items_done: 5_423,
                        items_total: 6_964,
                        bytes_per_sec: 54_421_094.4,
                        eta_secs: Some(3_081),
                        current: "data.060".to_string(),
                    },
                );
                reg.backdate(transfer, std::time::Duration::from_secs(224));
                // An indeterminate ambient pass: the minimal row shape.
                let sizing = reg.begin(
                    crate::tasks::TaskKind::FolderSize,
                    "Sizing 4 folders\u{2026}",
                    false,
                );
                reg.backdate(sizing, std::time::Duration::from_secs(56));
                // Seed the "Recent" history with a few representative
                // finished tasks (one of each outcome) so the panel's
                // history section renders in the screenshot.
                let done = reg.begin(crate::tasks::TaskKind::FileOp, "Copied 1,204 items", false);
                reg.end(done);
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
                let cancelled = reg.begin_with_cancel(
                    crate::tasks::TaskKind::Search,
                    format!("Searched {}", crate::emphasis::name("invoice")),
                    flag,
                );
                reg.end(cancelled);
                let failed = reg.begin(
                    crate::tasks::TaskKind::FileOp,
                    "Compress to archive.zip",
                    false,
                );
                reg.end_failed(failed, "No space left on device");
                drop(reg);
                cx.notify();
            });
        }

        // Stage 9.b: open breadcrumb edit mode (Cmd+L).
        if self.edit_mode {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    s.on_edit_breadcrumb(&crate::shell::EditBreadcrumb, window, cx);
                });
            });
        }

        // Open the Get Info popup for the current target (a selected row
        // via --select-row, else the folder). The 2500ms pre-capture wait
        // below lets the background gather land before render_to_image.
        if self.properties {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                shell.update(cx, |s, cx| {
                    s.on_get_info(&crate::shell::GetInfo, window, cx);
                });
            });
        }
        // UI zoom: the render path multiplies the window rem size by
        // `ui_scale`, and all text is rem-relative through the design
        // tokens, so this scales the whole UI. Clamp to the same range
        // as the interactive Cmd+= / Cmd+- bindings.
        if let Some(scale) = self.ui_scale {
            shell.update(cx, |s, cx| {
                s.ui_scale = scale.clamp(0.6, 2.0);
                s.apply_ui_zoom(cx);
            });
        }
        if let Some(collapsed) = self.sidebar_collapsed {
            shell.update(cx, |s, cx| {
                s.sidebar_collapsed = collapsed;
                cx.notify();
            });
        }
        // Stage 5.c: push a toast notification via gpui-component's
        // built-in Notification primitive. The Root view renders the
        // notification list overlay automatically.
        // `autohide(false)` because the screenshot harness waits up
        // to ~1.2 s for prefetch to settle; the default 5 s autohide
        // is fine for interactive use but the test path wants the
        // toast pinned visible while we capture.
        //
        // Caveat: gpui's `render_to_image` doesn't fully composite
        // absolute-positioned overlay layers (dialogs + notification
        // list both bleed through partial state in headless capture).
        // The toast still surfaces correctly in the live window.
        if let Some(text) = self.simulate_toast.clone() {
            let _ = cx.update_window((*handle).into(), |_, window, cx| {
                window.push_notice(crate::shell::error_notification(text), cx);
            });
        }
        if self.splitter.is_some() {
            crate::log_warn!(
                90,
                "--splitter flag: sidebar is fixed-width in the GPUI shell today"
            );
        }
        if self.scroll.is_some() {
            crate::log_warn!(90, "--scroll flag: Table scroll API not yet wired");
        }
    }
}

/// Expands `~` to `$HOME` and canonicalises; on failure returns the
/// input as-is so the caller still gets a path it can navigate to.
fn canonicalize_or_passthrough(p: &std::path::Path) -> PathBuf {
    let expanded = if let Some(rest) = p.to_string_lossy().strip_prefix("~") {
        let mut h = home_dir();
        let suffix = rest.trim_start_matches('/');
        if !suffix.is_empty() {
            h.push(suffix);
        }
        h
    } else {
        p.to_path_buf()
    };
    std::fs::canonicalize(&expanded).unwrap_or(expanded)
}

/// Root view for `--drag-ghost`: centres a [`crate::file_list::DragBadge`]
/// over a neutral backdrop so the cursor ghost can be captured headlessly.
struct DragGhostPreview {
    badge: Entity<crate::file_list::DragBadge>,
}

impl Render for DragGhostPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(0x2b2b30))
            .child(self.badge.clone())
            .into_any_element();
        crate::private_mode::protect(content, cx)
    }
}

/// A solid RGB tile as a stand-in file image for the drag-ghost preview.
fn placeholder_icon(color: u32) -> std::sync::Arc<RenderImage> {
    const W: u32 = 64;
    const H: u32 = 64;
    let r = ((color >> 16) & 0xff) as u8;
    let g = ((color >> 8) & 0xff) as u8;
    let b = (color & 0xff) as u8;
    let mut rgba = Vec::with_capacity((W * H * 4) as usize);
    for _ in 0..(W * H) {
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    std::sync::Arc::new(crate::icons::build_render_image(rgba, W, H))
}

#[cfg(test)]
mod launch_path_tests {
    use super::launch_path;
    use std::path::PathBuf;

    #[test]
    fn plain_paths_and_file_urls() {
        assert_eq!(launch_path("/tmp/a b"), PathBuf::from("/tmp/a b"));
        assert_eq!(launch_path("."), PathBuf::from("."));
        assert_eq!(
            launch_path("file:///home/a/My%20Files"),
            PathBuf::from("/home/a/My Files")
        );
        assert_eq!(
            launch_path("file://localhost/home/%C3%A9t%C3%A9"),
            PathBuf::from("/home/été")
        );
        // A stray percent sign survives untouched.
        assert_eq!(launch_path("file:///a%2"), PathBuf::from("/a%2"));
    }
}
