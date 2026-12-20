//! The sidebar's **Favorites** section. Renders a disclosure-triangle
//! header, a click-to-collapse interaction, and either an empty-state
//! prompt or a list of user-curated favorite rows (iter 3+).
//!
//! Distinct from the **Locations** section (the fixed OS folders,
//! built via `Shell::build_locations_menu` in `shell.rs`). Section-
//! header collapse persists through `MetadataDb::favorites_section_collapsed`.

use crate::file_list::FileDragTarget as _;
use crate::multi_table::context_menu::FittedContextMenuExt as _;
use crate::tree::SidebarRowMetrics as _;
use crate::text::{IconScale as _, TextScale as _};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use ferail_core::favorites::{Favorite, FavoriteId, FavoriteKind, FavoriteState, FavoriteTarget};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, Context, Entity, FocusHandle, WeakEntity, div,
};
use gpui::{
    App, AppContext, ElementId, ExternalPaths, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    ease_out_quint, img, px, svg,
};
use gpui_component::{
    ActiveTheme, Collapsible, h_flex, sidebar::SidebarItem, v_flex,
};

use crate::favorites::Favorites;
use crate::icons::IconCache;
use crate::shell::Shell;

/// Key context applied to the focused Favorites section so Up / Down /
/// Enter / Delete route to the favorites focus actions instead of the
/// file list (§11.4). More specific than `SHELL_CONTEXT`.
pub const FAVORITES_CONTEXT: &str = "FerailFavorites";

/// Per-add fade-in duration (§2.2), dedup-pulse flash, and the §3.2
/// collapse-on-remove fade. `COLLAPSE_MS` must match the Shell's
/// `FAV_COLLAPSE_MS` so the row is dropped from the entity exactly when
/// its fade finishes.
const APPEAR_MS: u64 = 150;
const PULSE_MS: u64 = 450;
const COLLAPSE_MS: u64 = 150;

/// Which one-shot animation, if any, a row should play this frame.
#[derive(Clone, Copy)]
enum RowAnim {
    None,
    /// Fade/scale-in on a freshly added favorite (§2.2).
    Appear,
    /// Dedup-pulse flash, keyed by generation so a repeat re-triggers.
    Pulse(u32),
    /// Fade + collapse on a favorite being removed (§3.2). The entity
    /// keeps the row present for the animation window, then drops it.
    Collapse,
}

/// Payload carried by a favorite-row drag (§4.2). Implements `Render`
/// so it doubles as its own drag preview: a faint chip showing the
/// row's label following the cursor.
#[derive(Clone)]
pub struct FavoriteDragPayload {
    pub id: FavoriteId,
    pub label: SharedString,
}

impl Render for FavoriteDragPayload {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px(crate::tree::sidebar_row_pad())
            .py_1()
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .text_scale_sm()
            .text_color(theme.sidebar_foreground)
            .child(self.label.clone())
    }
}

/// Section payload for the user-curated Favorites group. It retains the live
/// entity instead of cloning every `Favorite` on every window repaint.
#[derive(Clone)]
pub struct FavoritesSection {
    favorites: Entity<Favorites>,
    /// `true` ⇒ Sidebar (whole sidebar) is in icon-only collapse mode.
    /// Distinct from `section_collapsed`. Both can be true.
    icon_only: bool,
    /// Disclosure-triangle state: `true` ⇒ header visible but rows
    /// hidden. Persisted through `Shell::favorites_section_collapsed`.
    section_collapsed: bool,
    shell: WeakEntity<Shell>,
    #[allow(dead_code)]
    icons: Rc<RefCell<IconCache>>,
    icon_px: f32,
    /// Snapshot supplied by `Shell` while it is already rendering. Reading
    /// the Shell entity from `SidebarItem::render` double-leases the entity
    /// when the compact strip renders items directly.
    active_path: PathBuf,
    /// The saved search the active tab is showing, if any: its row is the
    /// highlighted one, in place of the folder it searches.
    active_saved_search: Option<FavoriteId>,
    /// Keyboard-focused favorite (§11.4): drives the focus ring.
    focused: Option<FavoriteId>,
    /// Focus handle the section tracks so `FAVORITES_CONTEXT` bindings
    /// fire only while the section is focused.
    focus_handle: FocusHandle,
    /// Ids that should play the §2.2 fade-in this frame.
    appear: HashSet<FavoriteId>,
    /// Dedup-pulse generation per id (§2.2).
    pulse: HashMap<FavoriteId, u32>,
    /// Ids being removed that should play the §3.2 collapse fade this
    /// frame (still present in `favorites` until the fade finishes).
    removing: HashSet<FavoriteId>,
}

impl FavoritesSection {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        favorites: Entity<Favorites>,
        section_collapsed: bool,
        shell: WeakEntity<Shell>,
        icons: Rc<RefCell<IconCache>>,
        icon_px: f32,
        active_path: PathBuf,
        focused: Option<FavoriteId>,
        focus_handle: FocusHandle,
        appear: HashSet<FavoriteId>,
        pulse: HashMap<FavoriteId, u32>,
        removing: HashSet<FavoriteId>,
    ) -> Self {
        Self {
            favorites,
            icon_only: false,
            section_collapsed,
            shell,
            icons,
            icon_px,
            active_path,
            active_saved_search: None,
            focused,
            focus_handle,
            appear,
            pulse,
            removing,
        }
    }

    /// Mark the saved search the active tab is showing.
    pub fn with_active_saved_search(mut self, id: Option<FavoriteId>) -> Self {
        self.active_saved_search = id;
        self
    }
}

impl Collapsible for FavoritesSection {
    fn is_collapsed(&self) -> bool {
        self.icon_only
    }
    fn collapsed(mut self, c: bool) -> Self {
        self.icon_only = c;
        self
    }
}

impl SidebarItem for FavoritesSection {
    fn render(
        self,
        _id: impl Into<ElementId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let header_key: SharedString = "favorites-section-header".into();
        let plus_key: SharedString = "favorites-section-plus".into();
        let shell_for_click = self.shell.clone();
        let shell_for_plus = self.shell.clone();
        let shell_for_header_menu = self.shell.clone();
        let section_collapsed = self.section_collapsed;

        // Trailing `+` button: adds the active tab's current folder.
        // Stop-propagation on click so the same gesture doesn't also
        // flip the section's disclosure-triangle collapse.
        let plus_button = div()
            .id(ElementId::Name(plus_key))
            .flex()
            .flex_shrink_0()
            .w(px(16.0))
            .h(px(16.0))
            .items_center()
            .justify_center()
            .cursor_pointer()
            // House-style `nav/plus.svg` (Lucide outline, stroke 1.75) so it
            // matches the sidebar icon family rather than a thin font "+".
            .child(
                gpui::svg()
                    .path("icons/nav/plus.svg")
                    .icon_px(13.0)
                    // Match the black Locations/Favorites row icons, not the
                    // muted grey of secondary text.
                    .text_color(theme.sidebar_foreground),
            )
            .on_click(move |_, _window, cx| {
                cx.stop_propagation();
                let Some(shell) = shell_for_plus.upgrade() else {
                    return;
                };
                // Prime directive: `canonicalize` stats the filesystem
                // (unbounded on network volumes): run it on a worker
                // and apply the favorite on completion. The click
                // itself stays I/O-free.
                let path = shell.read(cx).active_tab().current_dir.clone();
                let shell_weak = shell.downgrade();
                cx.spawn(async move |cx| {
                    let canonical = {
                        let p = path.clone();
                        cx.background_executor()
                            .spawn(async move { crate::shell::canonicalize_for_identity(p) })
                            .await
                    };
                    if let Some(shell) = shell_weak.upgrade() {
                        shell.update(cx, |s, cx| {
                            s.process.favorites().update(cx, |f, cx| {
                                f.add_path(
                                    canonical,
                                    ferail_core::favorites::FavoriteKind::Folder,
                                    cx,
                                );
                            });
                        });
                    }
                })
                .detach();
            });

        // Disclosure triangle + label + trailing + button.
        let header = h_flex()
            .id(ElementId::Name(header_key))
            .flex_shrink_0()
            .w_full()
            .px(crate::tree::sidebar_row_pad())
            .gap_1()
            .items_center()
            .rounded(theme.radius)
            .h_8()
            .cursor_pointer()
            .text_scale_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.sidebar_foreground.opacity(0.7))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .w(px(12.0))
                    .h(px(12.0))
                    .items_center()
                    .justify_center()
                    .text_color(theme.muted_foreground)
                    .child(
                        gpui::svg()
                            .path(if section_collapsed {
                                "icons/nav/disclosure-right.svg"
                            } else {
                                "icons/nav/disclosure-down.svg"
                            })
                            .icon_px(9.0)
                            .text_color(theme.muted_foreground),
                    ),
            )
            .child(div().flex_1().child(tr!("Favorites")))
            .child(plus_button)
            .on_drag(
                crate::tree::SidebarSectionDrag {
                    section: crate::sidebar_layout::SidebarSection::Favorites,
                    label: tr!("Favorites"),
                },
                |payload, _, _, cx| cx.new(|_| payload.clone()),
            )
            .on_click(move |_, _window, cx| {
                if let Some(shell) = shell_for_click.upgrade() {
                    shell.update(cx, |s, cx| {
                        s.toggle_favorites_section_collapsed(cx);
                    });
                }
            })
            .fitted_context_menu(move |menu, _window, cx| {
                use crate::shell::{
                    AddCurrentFolderToFavorites, SortFavoritesByDateAddedNewest,
                    SortFavoritesByDateAddedOldest, SortFavoritesByKind, SortFavoritesByName,
                };
                let _ = shell_for_header_menu.clone();
                let _ = cx;
                menu.menu(
                    tr!("Add Current Folder to Favorites"),
                    Box::new(AddCurrentFolderToFavorites),
                )
                .separator()
                .menu(
                    tr!("Sort by Name (A\u{2013}Z)"),
                    Box::new(SortFavoritesByName),
                )
                .menu(
                    tr!("Sort by Date Added (newest)"),
                    Box::new(SortFavoritesByDateAddedNewest),
                )
                .menu(
                    tr!("Sort by Date Added (oldest)"),
                    Box::new(SortFavoritesByDateAddedOldest),
                )
                .menu(tr!("Sort by Kind"), Box::new(SortFavoritesByKind))
            });

        if section_collapsed && !self.icon_only {
            return v_flex().w_full().child(header).into_any_element();
        }

        let favorites_model = self.favorites.read(cx);
        let favorites = favorites_model.entries();
        let body: AnyElement = if favorites.is_empty() && self.icon_only {
            div().into_any_element()
        } else if favorites.is_empty() {
            // §11.7 empty state. Muted, slightly indented so it reads
            // as guidance rather than a clickable row. It is ALSO the
            // drop target the text advertises: with no rows there are no
            // inter-row gaps, so without this a folder dragged onto an
            // empty section would have nowhere to land. `-INF`/`+INF`
            // bounds place the first favorite at a valid mid-slot.
            let shell = self.shell.clone();
            let accent = theme.sidebar_accent.opacity(0.6);
            div()
                .id("favorites-empty-drop")
                .flex()
                .items_center()
                // A comfortable drop zone, not just the text's line box:
                // the empty section is the only place to drop the first
                // favorite, so the target should be easy to hit. The
                // resting dashed outline + faint fill mark it as a drop
                // well at all times (not only mid-drag), so it reads as
                // "put something here"; `drag_over` then deepens the fill.
                .min_h(px(40.0))
                .mx_2()
                .px(crate::tree::sidebar_row_pad())
                .py_1()
                .rounded_md()
                .border_1()
                .border_dashed()
                .border_color(theme.sidebar_border)
                .bg(theme.sidebar_accent.opacity(0.35))
                .text_scale_xs()
                .text_color(theme.muted_foreground.opacity(0.85))
                .child(tr!("Drag folders here for quick access."))
                .files_drag_over(move |style, _payload, _window, _cx| style.bg(accent))
                .on_files_drop(move |paths: &ExternalPaths, _window, cx| {
                    add_dropped_folders(paths, f64::NEG_INFINITY, f64::INFINITY, &shell, cx);
                })
                .into_any_element()
        } else {
            let icons = self.icons.clone();
            let shell = self.shell.clone();
            let active_path = self.active_path.clone();
            // Snapshot per-row availability state. Reads from the
            // cached map on the entity: render never touches the
            // filesystem (Prime Directive).
            let states: Vec<FavoriteState> = favorites
                .iter()
                .map(|f| favorites_model.state_for(f.id))
                .collect();
            // Interleave drop-gap rows between each favorite so the
            // user can drop in a precise insertion point (§4.2). The
            // gap before the first row gets a `-INF` left bound; the
            // gap after the last row gets `+INF` right bound, both
            // routed through `Favorites::reorder_between`.
            let mut elements: Vec<AnyElement> = Vec::with_capacity(favorites.len() * 2 + 1);
            let n = favorites.len();
            for (i, f) in favorites.iter().enumerate() {
                let before = if i == 0 {
                    f64::NEG_INFINITY
                } else {
                    favorites[i - 1].sort_index
                };
                let after = f.sort_index;
                let anim = if self.removing.contains(&f.id) {
                    // Removal wins over add/pulse: a row toggled off mid-
                    // fade should collapse, not keep fading in.
                    RowAnim::Collapse
                } else if self.appear.contains(&f.id) {
                    RowAnim::Appear
                } else if let Some(seq) = self.pulse.get(&f.id).copied() {
                    RowAnim::Pulse(seq)
                } else {
                    RowAnim::None
                };
                if !self.icon_only {
                    elements.push(render_drop_gap(i, before, after, shell.clone(), cx));
                }
                elements.push(render_favorite_row(
                    i,
                    f,
                    states[i],
                    self.focused == Some(f.id),
                    anim,
                    &icons,
                    shell.clone(),
                    Some(active_path.as_path()),
                    self.active_saved_search,
                    self.icon_px,
                    self.icon_only,
                    cx,
                ));
            }
            // Trailing gap after the last row.
            let last_idx = if n == 0 {
                0.0
            } else {
                favorites[n - 1].sort_index
            };
            if !self.icon_only {
                elements.push(render_drop_gap(
                    n,
                    last_idx,
                    f64::INFINITY,
                    shell.clone(),
                    cx,
                ));
            }
            v_flex().w_full().children(elements).into_any_element()
        };

        // The section tracks a focus handle and declares
        // `FAVORITES_CONTEXT` so arrow/Enter/Delete bindings fire only
        // while it's focused (§11.4). The action handlers themselves
        // live on the Shell root and are reached by bubbling.
        v_flex()
            .id("favorites-section")
            .key_context(FAVORITES_CONTEXT)
            .track_focus(&self.focus_handle)
            .w_full()
            .when(!self.icon_only, |this| this.child(header))
            .child(body)
            .into_any_element()
    }
}

/// Render one favorite row in the sidebar list. Folder + Volume +
/// Application targets get the kind-appropriate icon; saved searches
/// and tags (reserved) fall back to a lucide glyph. Click navigates
/// the active tab; iter 5 layers modifier-click and drag.
#[allow(clippy::too_many_arguments)]
fn render_favorite_row(
    index: usize,
    fav: &Favorite,
    state: FavoriteState,
    is_focused: bool,
    anim: RowAnim,
    icons: &Rc<RefCell<IconCache>>,
    shell: WeakEntity<Shell>,
    active_path: Option<&std::path::Path>,
    active_saved_search: Option<FavoriteId>,
    icon_px: f32,
    icon_only: bool,
    cx: &App,
) -> AnyElement {
    // Row builders can run during layout/prepaint, outside the scope of
    // `Shell::render`'s own guard: re-enter it so a favorites icon
    // cache miss returns the blank placeholder instead of a synchronous
    // NSWorkspace fetch (same parity as tree.rs / file_list.rs row
    // builders; the sidebar's background icon warm fills the cache).
    let _render_guard = ferail_core::path_guard::enter_render();
    let slot = crate::file_list::list_icon_slot(cx);
    let theme = cx.theme();
    let label = crate::private_mode::present_label(&fav.effective_label());
    let collapsed_tooltip: SharedString = label.clone().into();
    let row_key: SharedString = format!("fav-row-{index}").into();
    let path_for_click = match &fav.target {
        FavoriteTarget::Path(p) => Some(p.clone()),
        _ => None,
    };
    // A tab showing a saved search sits in the folder that search runs
    // below, and it is the search that is open, not the folder.
    let is_active = match (&fav.target, active_path) {
        (FavoriteTarget::SavedSearch(_), _) => active_saved_search == Some(fav.id),
        (FavoriteTarget::Path(p), Some(a)) => active_saved_search.is_none() && p.as_path() == a,
        _ => false,
    };

    // §7 icon resolution: a custom Lucide pick or folder tint
    // overrides; otherwise fall back to the kind-appropriate default
    // (NSWorkspace bitmap for paths, glyph for saved-search / tag).
    let icon_el: AnyElement = match (&fav.custom_icon, &fav.target) {
        (Some(ferail_core::favorites::FavoriteIcon::Lucide(name)), _) => svg()
            .path(format!("icons/{name}.svg"))
            .sidebar_icon(icon_only, icon_px, slot)
            .text_color(theme.sidebar_foreground)
            .into_any_element(),
        (None, FavoriteTarget::Path(p)) => {
            let icon = icons.borrow_mut().folder_icon_for(p);
            img(icon).sidebar_icon(icon_only, icon_px, slot).into_any_element()
        }
        (None, FavoriteTarget::SavedSearch(_)) => svg()
            .path("icons/nav/search.svg")
            .sidebar_icon(icon_only, icon_px, slot)
            .text_color(theme.sidebar_foreground)
            .into_any_element(),
        (None, FavoriteTarget::Tag(_)) => svg()
            .path("icons/nav/tag.svg")
            .sidebar_icon(icon_only, icon_px, slot)
            .text_color(theme.sidebar_foreground)
            .into_any_element(),
    };

    let label_for_drag: SharedString = label.clone().into();
    let drag_id = fav.id;
    // §8 dimming: Unmounted / Missing rows render at ~50 % opacity so
    // they're still legible but visibly inactive. Click handlers
    // guard against navigation when state != Available.
    let row_opacity = match state {
        FavoriteState::Available => 1.0_f32,
        FavoriteState::Unmounted | FavoriteState::Missing => 0.5,
    };
    let mut row = h_flex()
        .id(ElementId::Name(row_key))
        .w_full()
        .sidebar_row(icon_only)
        .when(icon_only, |this| this.justify_center())
        .when(!icon_only, |this| this.px(crate::tree::sidebar_row_pad()).gap_2())
        .items_center()
        .text_scale_sm()
        .rounded(theme.radius)
        .cursor_pointer()
        .opacity(row_opacity)
        .text_color(if is_active {
            theme.sidebar_accent_foreground
        } else {
            theme.sidebar_foreground
        })
        .on_drag(
            FavoriteDragPayload {
                id: drag_id,
                label: label_for_drag,
            },
            |payload, _offset, _window, cx| cx.new(|_| payload.clone()),
        )
        .when(icon_only, |this| {
            this.tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(collapsed_tooltip.clone()).build(window, cx)
            })
        });
    if is_active {
        row = row.bg(theme.sidebar_accent);
    }
    // Single `.hover()` slot (gpui asserts on a second), shared by the
    // ordinary hover wash and the drop-target ring. The ring is the only
    // feedback an *available* favorite gets during a native promise session,
    // where gpui holds no typed drag and `drag_over` never fires.
    {
        let hover_bg = theme.sidebar_accent.opacity(0.5);
        let drop_border = theme.accent;
        let native_drop_target = matches!(state, FavoriteState::Available)
            && crate::file_list::native_archive_drag_active();
        row = row.hover(move |this| {
            let this = if is_active { this } else { this.bg(hover_bg) };
            if native_drop_target {
                this.border_1()
                    .border_color(drop_border)
                    .bg(drop_border.opacity(0.12))
            } else {
                this
            }
        });
    }
    // §11.4 keyboard focus ring: distinct from the §5 favorited
    // indicator, hover, and the active/selected background. A 1-DIP
    // inset ring keeps the row from shifting (the border replaces a
    // transparent default rather than adding width).
    row = row.border_1().border_color(if is_focused {
        theme.ring
    } else {
        gpui::transparent_black()
    });
    row = row.child(div().flex_shrink_0().sidebar_icon(icon_only, icon_px, slot).child(icon_el));
    if !icon_only {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(SharedString::from(label)),
        );
        // §8 state affordance: warning glyph for Missing, offline for
        // Unmounted, plain star for Available.
        let trailing_icon = match state {
            FavoriteState::Available => "icons/nav/star.svg",
            // Missing (file-not-found) keeps the warning triangle: it's a
            // genuine error. Unmounted (volume offline) uses circle-x so it
            // reads as "disconnected/unavailable" rather than "broken"; a
            // dedicated eject glyph can replace circle-x in a later pass.
            FavoriteState::Unmounted => "icons/circle-x.svg",
            FavoriteState::Missing => "icons/triangle-alert.svg",
        };
        let trailing_color = match state {
            FavoriteState::Available => theme.primary,
            FavoriteState::Unmounted | FavoriteState::Missing => theme.muted_foreground,
        };
        row = row.child(
            svg()
                .path(trailing_icon)
                .icon_px(11.0)
                .text_color(trailing_color)
                .flex_shrink_0(),
        );
    }

    // §11.5 drop a file/folder *onto* a favorite row = move/copy into
    // that folder (distinct from dropping *between* rows, which the
    // drop gaps handle as a reorder / add). The whole row highlights as
    // the drop target. Only `Available` path favorites accept the drop;
    // dropping into a Missing / Unmounted target would fail in the
    // worker, so those rows decline gracefully (no highlight, no drop).
    if let (FavoriteState::Available, Some(dest)) = (state, path_for_click.clone()) {
        let drop_accent = theme.sidebar_accent.opacity(0.6);
        let shell_for_drop = shell.clone();
        let shell_for_archive_drop = shell.clone();
        let archive_dest = dest.clone();
        let shell_for_native_drop = shell.clone();
        let native_archive_dest = dest.clone();
        row = row
            .files_drag_over(move |style, _payload, _window, _cx| style.bg(drop_accent))
            .on_files_drop(move |paths: &ExternalPaths, window, cx| {
                let Some(s) = shell_for_drop.upgrade() else {
                    return;
                };
                let collected: Vec<_> = paths.paths().to_vec();
                let dest = dest.clone();
                // `handle_external_drop` reads the live modifiers
                // (Option → copy) and resolves same- vs cross-volume on
                // a worker, so this stays the same engine the file list
                // uses (Prime Directive: no stat on the drop thread).
                s.update(cx, |shell, cx| {
                    shell.handle_external_drop(collected, dest, window, cx);
                });
            })
            .drag_over::<crate::file_list::ArchiveEntryDrag>(move |style, _payload, _window, cx| {
                style
                    .border_1()
                    .border_color(cx.theme().accent)
                    .bg(cx.theme().accent.opacity(0.12))
            })
            .on_drop(
                move |drag: &crate::file_list::ArchiveEntryDrag, window, cx| {
                    cx.stop_propagation();
                    let Some(s) = shell_for_archive_drop.upgrade() else {
                        return;
                    };
                    let dest = archive_dest.clone();
                    let archive = drag.archive.clone();
                    let entries = drag.entries.to_vec();
                    let password = drag.password.clone();
                    s.update(cx, |shell, cx| {
                        shell.extract_archive_entries_into(
                            archive, entries, dest, password, window, cx,
                        );
                    });
                },
            )
            .on_mouse_move(|_event, window, _cx| {
                if crate::file_list::native_archive_drag().is_some() {
                    window.refresh();
                }
            })
            .on_mouse_up(gpui::MouseButton::Left, move |_event, window, cx| {
                if cx.has_active_drag() {
                    return;
                }
                let Some(drag) = crate::file_list::take_native_archive_drag() else {
                    return;
                };
                cx.stop_propagation();
                let Some(shell) = shell_for_native_drop.upgrade() else {
                    return;
                };
                let dest = native_archive_dest.clone();
                shell.update(cx, |this, cx| {
                    this.extract_archive_entries_into(
                        drag.archive,
                        drag.entries.to_vec(),
                        dest,
                        drag.password,
                        window,
                        cx,
                    );
                });
            });
    }

    // Tag favorites (§9): clicking runs a Finder-tag search in the active
    // tab; a small context menu offers removal.
    if let FavoriteTarget::Tag(tag_name) = &fav.target {
        let tag = tag_name.clone();
        let fav_id = fav.id;
        let shell_for_tag = shell.clone();
        let shell_for_tagmenu = shell.clone();
        row = row.on_click(move |_event, window, cx| {
            if let Some(s) = shell_for_tag.upgrade() {
                let tag = tag.clone();
                s.update(cx, |shell, cx| {
                    shell.focused_favorite = Some(fav_id);
                    window.focus(&shell.favorites_focus, cx);
                    shell.navigate_from_tag_favorite(tag, window, cx);
                });
            }
        });
        return apply_row_anim(
            row.fitted_context_menu(move |menu, _window, cx| {
                use crate::shell::DeleteFavorite;
                // Stash the target so the bubbled DeleteFavorite action
                // removes this row (with the §3.2 collapse + undo).
                if let Some(s) = shell_for_tagmenu.upgrade() {
                    s.update(cx, |shell, _| {
                        shell.focused_favorite = Some(fav_id);
                    });
                }
                menu.menu(tr!("Remove from Favorites"), Box::new(DeleteFavorite))
            })
            .into_any_element(),
            anim,
            fav.id,
            theme.primary,
        );
    }

    // Saved searches: clicking runs the search in the active tab, Cmd-click
    // beside it in a new one. The row is managed by id, since it has no
    // path of its own for the path-keyed favorite actions to find.
    if let FavoriteTarget::SavedSearch(_) = &fav.target {
        let fav_id = fav.id;
        let shell_for_search = shell.clone();
        let shell_for_searchmenu = shell.clone();
        row = row.on_click(move |event, window, cx| {
            if let Some(s) = shell_for_search.upgrade() {
                let new_tab = event.modifiers().platform;
                s.update(cx, |shell, cx| {
                    shell.focused_favorite = Some(fav_id);
                    window.focus(&shell.favorites_focus, cx);
                    shell.open_saved_search(fav_id, new_tab, window, cx);
                });
            }
        });
        return apply_row_anim(
            row.fitted_context_menu(move |menu, _window, cx| {
                use crate::shell::{
                    DeleteFavorite, LocateFavorite, OpenFavoriteIconPicker, RenameFavorite,
                    ResetFavoriteIcon,
                };
                if let Some(s) = shell_for_searchmenu.upgrade() {
                    s.update(cx, |shell, _| {
                        shell.focused_favorite = Some(fav_id);
                        shell.favorites_context_id = Some(fav_id);
                        shell.favorites_context_path = None;
                    });
                }
                menu.menu(tr!("Rename\u{2026}"), Box::new(RenameFavorite))
                    .menu(tr!("Change Icon\u{2026}"), Box::new(OpenFavoriteIconPicker))
                    .menu(tr!("Reset Icon"), Box::new(ResetFavoriteIcon))
                    .menu(tr!("Change Folder\u{2026}"), Box::new(LocateFavorite))
                    .separator()
                    .menu(tr!("Remove from Favorites"), Box::new(DeleteFavorite))
            })
            .into_any_element(),
            anim,
            fav.id,
            theme.primary,
        );
    }

    let Some(p) = path_for_click else {
        return apply_row_anim(row.into_any_element(), anim, fav.id, theme.primary);
    };
    let shell_for_click = shell.clone();
    let shell_for_menu = shell.clone();
    let path_for_menu = p.clone();
    let path_for_click = p;
    let fav_id = fav.id;
    // Single-click navigates (§11.2). Cmd-click opens a new tab, and
    // Cmd+Option-click a new window (§11.3), mirroring the file list's
    // modifier vocabulary. The click also focuses the section (so the
    // arrow/Delete keys take over, §11.4) and marks this favorite as the
    // keyboard target for reorder / delete / activate. §8 click guard:
    // a Missing / Unmounted row surfaces the Locate/Remove/Keep dialog
    // instead of navigating into the void.
    let click_state = state;
    row = row.on_click(move |event, window, cx| {
        if let Some(s) = shell_for_click.upgrade() {
            let modifiers = event.modifiers();
            let path = path_for_click.clone();
            s.update(cx, |shell, cx| {
                shell.focused_favorite = Some(fav_id);
                window.focus(&shell.favorites_focus, cx);
                match click_state {
                    FavoriteState::Available => {
                        if modifiers.platform && modifiers.alt {
                            crate::shell::open_window_at(cx, path);
                        } else if modifiers.platform {
                            shell.open_path_in_new_tab(path, window, cx);
                        } else {
                            shell.navigate_from_favorite(path, cx);
                        }
                    }
                    other => {
                        shell.show_missing_favorite_dialog(fav_id, path, other, window, cx);
                    }
                }
            });
        }
    });
    // `.context_menu(...)` changes the element type to `ContextMenu<...>`,
    // so it has to be the terminal call before returning.
    let menu_anim = anim;
    let menu_fav_id = fav.id;
    let menu_accent = theme.primary;
    apply_row_anim(
        row.fitted_context_menu(move |menu, _window, cx| {
            use crate::shell::{
                CopyContextPath, LocateFavorite, OpenFavoriteIconPicker, RenameFavorite,
                ResetFavoriteIcon, ResetFavoriteName, RevealContextPath, ToggleFavoriteForTarget,
            };
            if let Some(s) = shell_for_menu.upgrade() {
                s.update(cx, |shell, _| {
                    shell.context_target = Some(path_for_menu.clone());
                    shell.favorites_context_path = Some(path_for_menu.clone());
                    shell.favorites_context_id = None;
                });
            }
            // §7 "Change Icon…" opens the Lucide icon-picker window
            // (favorite_icon_picker); "Reset Icon" clears back to the
            // kind+target default. The old curated emoji submenu is gone.
            menu.menu(tr!("Rename\u{2026}"), Box::new(RenameFavorite))
                .menu(tr!("Reset to Original Name"), Box::new(ResetFavoriteName))
                .menu(tr!("Change Icon\u{2026}"), Box::new(OpenFavoriteIconPicker))
                .menu(tr!("Reset Icon"), Box::new(ResetFavoriteIcon))
                .menu(tr!("Locate\u{2026}"), Box::new(LocateFavorite))
                .separator()
                .menu(
                    crate::i18n::tr_static(ferail_core::commands::REVEAL_LABEL),
                    Box::new(RevealContextPath),
                )
                .menu(tr!("Copy Path"), Box::new(CopyContextPath))
                .separator()
                .menu(
                    tr!("Remove from Favorites"),
                    Box::new(ToggleFavoriteForTarget),
                )
        })
        .into_any_element(),
        menu_anim,
        menu_fav_id,
        menu_accent,
    )
}

/// Wrap a favorite row in its one-shot §2.2 animation, if any. `Appear`
/// fades the row in over ~150ms (a freshly added favorite); `Pulse`
/// flashes the row background to draw the eye to an existing entry on a
/// duplicate-add. `with_animation` plays once per element-id lifetime,
/// so a stable id replays nothing; the pulse id carries the generation
/// so a *repeat* dedup re-triggers. `None` returns the row untouched.
fn apply_row_anim(
    row: AnyElement,
    anim: RowAnim,
    id: FavoriteId,
    accent: gpui::Hsla,
) -> AnyElement {
    match anim {
        RowAnim::None => row,
        RowAnim::Appear => {
            let key: SharedString = format!("fav-appear-{id}").into();
            div()
                .w_full()
                .child(row)
                .with_animation(
                    ElementId::Name(key),
                    Animation::new(Duration::from_millis(APPEAR_MS)).with_easing(ease_out_quint()),
                    |this, delta| this.opacity(delta),
                )
                .into_any_element()
        }
        RowAnim::Pulse(seq) => {
            let key: SharedString = format!("fav-pulse-{id}-{seq}").into();
            div()
                .w_full()
                .child(row)
                .with_animation(
                    ElementId::Name(key),
                    Animation::new(Duration::from_millis(PULSE_MS)),
                    move |this, delta| {
                        // Flash to the accent, then fade back to clear.
                        this.bg(accent.opacity((1.0 - delta) * 0.5))
                    },
                )
                .into_any_element()
        }
        RowAnim::Collapse => {
            let key: SharedString = format!("fav-collapse-{id}").into();
            // Fade out and pull the rows below up (negative bottom margin
            // easing to a full row height) so the removal reads as a
            // collapse rather than a pop. The entity drops the row exactly
            // when this finishes, so the tiny end-state snap is invisible.
            div()
                .w_full()
                .overflow_hidden()
                .child(row)
                .with_animation(
                    ElementId::Name(key),
                    Animation::new(Duration::from_millis(COLLAPSE_MS))
                        .with_easing(ease_out_quint()),
                    |this, delta| {
                        this.opacity(1.0 - delta)
                            .mb(px(-FAV_ROW_COLLAPSE_H * delta))
                    },
                )
                .into_any_element()
        }
    }
}

/// Approximate rendered height (DIP at `ui_scale == 1`) of a favorite
/// row, used only to drive the §3.2 collapse's negative-margin slide.
/// An estimate is fine: the row is removed the instant the fade ends, so
/// any small mismatch resolves while the row is already at zero opacity.
const FAV_ROW_COLLAPSE_H: f32 = 28.0;

/// Insertion-point drop gap between two favorite rows. Idle, it's a
/// 4-DIP transparent strip; when a `FavoriteDragPayload` is dragged
/// over, `drag_over` paints a 2-DIP accent line so the user can see
/// exactly where the drop will land (§4.2). `before` / `after` are
/// the `sort_index` bounds passed to `Favorites::reorder_between`.
fn render_drop_gap(
    index: usize,
    before: f64,
    after: f64,
    shell: WeakEntity<Shell>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let accent = theme.primary;
    let key: SharedString = format!("fav-gap-{index}").into();
    let shell_for_external = shell.clone();
    div()
        .id(ElementId::Name(key))
        .w_full()
        .h(px(6.0))
        .drag_over::<FavoriteDragPayload>(move |style, _payload, _window, _cx| {
            // 2-DIP accent line centered in the 6-DIP strip.
            style.border_t_2().border_color(accent)
        })
        .files_drag_over(move |style, _payload, _window, _cx| {
            style.border_t_2().border_color(accent)
        })
        .on_drop({
            let shell = shell.clone();
            move |payload: &FavoriteDragPayload, _window, cx| {
                if let Some(s) = shell.upgrade() {
                    let id = payload.id;
                    s.update(cx, |shell, cx| {
                        shell.process.favorites().update(cx, |f, cx| {
                            f.reorder_between(id, before, after, cx);
                        });
                    });
                }
            }
        })
        .on_files_drop({
            let shell = shell_for_external.clone();
            move |paths: &ExternalPaths, _window, cx| {
                add_dropped_folders(paths, before, after, &shell, cx);
            }
        })
        .into_any_element()
}

/// Drag-to-add (§4.3, §2.3): favorite folders dropped from the file
/// list, tree, breadcrumb, or Finder. Only folders can be favorited;
/// the surviving folders are inserted in drop order at fractional slots
/// between `before` and `after` (`-INF` / `+INF` for the ends, so an
/// empty section drops at a valid mid-slot).
///
/// Prime directive: `canonicalize` + `is_dir` are stat calls: a
/// 50-item drop from a network volume could block the UI for seconds.
/// The whole batch is validated on a worker, then the survivors are
/// applied on completion. Shared by the inter-row gaps and the
/// empty-state placeholder so both honour the "Drag folders here"
/// affordance identically.
fn add_dropped_folders(
    paths: &ExternalPaths,
    before: f64,
    after: f64,
    shell: &WeakEntity<Shell>,
    cx: &mut App,
) {
    let collected: Vec<_> = paths.paths().to_vec();
    if collected.is_empty() {
        return;
    }
    let shell_weak = shell.clone();
    cx.spawn(async move |cx| {
        let (valid, rejected): (Vec<std::path::PathBuf>, usize) = cx
            .background_executor()
            .spawn(async move {
                let mut valid = Vec::with_capacity(collected.len());
                let mut rejected = 0usize;
                for raw in collected {
                    let canonical = crate::shell::canonicalize_for_identity(raw);
                    if canonical.is_dir() {
                        valid.push(canonical);
                    } else {
                        rejected += 1;
                    }
                }
                (valid, rejected)
            })
            .await;
        if rejected > 0 {
            // Toast needs a Window we don't have in a drop closure;
            // log-only until iter 11 routes this through an action
            // (pre-existing limitation).
            crate::log_warn!(90, "favorites drop: rejected {rejected} non-folder item(s)");
        }
        let Some(shell) = shell_weak.upgrade() else {
            return;
        };
        shell.update(cx, |shell, cx| {
            let mut cursor = before;
            let upper = after;
            for canonical in valid {
                let slot = ferail_core::favorites::fractional_between(cursor, upper);
                shell.process.favorites().update(cx, |f, cx| {
                    f.add_path_at(canonical.clone(), FavoriteKind::Folder, slot, cx);
                });
                cursor = slot;
            }
        });
    })
    .detach();
}
