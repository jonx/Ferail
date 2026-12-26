//! The Stash in a window: adding and removing items, the listing, and the
//! dialog that explains it. The list itself is `crate::stash::Stash`,
//! shared by every window through `ProcessState`.
//!
//! See [STASH.md](../../../../docs/features/STASH.md).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::prelude::*;
use gpui::{AnyWindowHandle, App, Context, SharedString, Window, div, px};
use gpui_component::dialog::{Dialog, DialogButtonProps};
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

use ferail_fs_native::NativeFs;

use super::search::{SearchLaunch, SearchSink};
use super::{AddToStash, EmptyStash, RemoveFromStash, Shell, ShowStash};
use crate::feature_settings::SearchConfig;
use crate::overlay::{Notification, OverlayWindowExt as _};
use crate::text::TextScale as _;

/// Rows handed to the listing at a time.
const STASH_BATCH: usize = 256;

impl Shell {
    /// Whether a tab of this window shows the Stash listing.
    fn tab_lists_stash(tab: &super::tab::Tab) -> bool {
        tab.tool_result
            .as_ref()
            .and_then(|surface| surface.search_mode())
            .is_some_and(|mode| mode.stash)
    }

    /// The active tab shows the Stash listing. In-memory, for render.
    pub(crate) fn showing_stash(&self) -> bool {
        Self::tab_lists_stash(self.active_tab())
    }

    /// Save the Stash and tell every window it changed.
    fn stash_changed(&mut self, cx: &mut Context<Self>) {
        if !self.process.stash_ephemeral.get() {
            let mut state = crate::app_state::load();
            state.stash = self.process.stash.borrow().paths().to_vec();
            crate::app_state::save(&state);
        }
        self.process
            .stash_rev
            .set(self.process.stash_rev.get().wrapping_add(1));
        cx.refresh_windows();
        cx.notify();
    }

    /// Set `paths` aside. Records them and nothing else.
    pub(crate) fn stash_add(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let added = self.process.stash.borrow_mut().add(paths);
        if added == 0 {
            window.push_notice(Notification::info(tr!("Already in the Stash")), cx);
            return;
        }
        self.stash_changed(cx);
        window.push_notice(
            Notification::success(trn!(
                "{n} item added to the Stash",
                "{n} items added to the Stash",
                added
            )),
            cx,
        );
    }

    pub(super) fn on_add_to_stash(
        &mut self,
        _: &AddToStash,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Add to Stash");
        let paths = self.action_paths(cx);
        self.stash_add(paths, window, cx);
    }

    pub(super) fn on_remove_from_stash(
        &mut self,
        _: &RemoveFromStash,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Remove from Stash");
        let paths = self.action_paths(cx);
        if self.process.stash.borrow_mut().remove(&paths) > 0 {
            self.stash_changed(cx);
        }
    }

    pub(super) fn on_empty_stash(
        &mut self,
        _: &EmptyStash,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Empty Stash");
        if self.process.stash.borrow().is_empty() {
            return;
        }
        self.process.stash.borrow_mut().clear();
        self.stash_changed(cx);
    }

    pub(super) fn on_show_stash(
        &mut self,
        _: &ShowStash,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Show Stash");
        self.open_stash(window, cx);
    }

    /// The paths the selection-level commands act on, in visible order.
    fn action_paths(&mut self, cx: &mut Context<Self>) -> Vec<PathBuf> {
        self.action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect()
    }

    /// List the Stash in the active tab. An empty Stash has nothing to
    /// list, so it explains itself instead.
    pub(crate) fn open_stash(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.process.stash.borrow().is_empty() {
            open_stash_help_dialog(window, cx);
            return;
        }
        let tab_id = self.active_tab().id;
        self.start_stash_listing(tab_id, Some(window.window_handle()), cx);
    }

    fn start_stash_listing(
        &mut self,
        tab_id: super::tab::TabId,
        notify_window: Option<AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) else {
            return;
        };
        let launch = SearchLaunch {
            root: tab.current_dir.clone(),
            needle: tr!("Stash").to_string(),
            tag: None,
            config: SearchConfig::load(),
            saved: None,
            stash: true,
        };
        self.start_search_inner(tab_id, launch, notify_window, cx);
    }

    /// Bring this window's Stash listings up to date after the Stash
    /// changed, here or in another window. Called from render, so the
    /// reload itself is deferred to after the frame.
    pub(super) fn sync_stash_listings(&mut self, window: &Window, cx: &mut Context<Self>) {
        let rev = self.process.stash_rev.get();
        if self.stash_rev_seen == rev {
            return;
        }
        self.stash_rev_seen = rev;
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .filter(|tab| Self::tab_lists_stash(tab))
            .map(|tab| tab.id)
            .collect();
        if tabs.is_empty() {
            return;
        }
        let handle = window.window_handle();
        let shell = cx.entity();
        cx.defer(move |cx| {
            shell.update(cx, |shell, cx| {
                for tab_id in tabs {
                    shell.start_stash_listing(tab_id, Some(handle), cx);
                }
            });
        });
    }

    /// The listing pass found stashed items that are no longer on disk:
    /// forget them, and say so.
    pub(super) fn stash_forget_missing(
        &mut self,
        gone: Vec<PathBuf>,
        notify_window: Option<AnyWindowHandle>,
        cx: &mut Context<Self>,
    ) {
        if gone.is_empty() || self.process.stash.borrow_mut().remove(&gone) == 0 {
            return;
        }
        self.stash_changed(cx);
        // The rows just listed already leave them out.
        self.stash_rev_seen = self.process.stash_rev.get();
        let message = trn!(
            "{n} stashed item no longer exists and was removed from the Stash",
            "{n} stashed items no longer exist and were removed from the Stash",
            gone.len()
        );
        if let Some(window) = notify_window {
            let _ = window.update(cx, |_, window, cx| {
                window.push_notice(Notification::info(message), cx);
            });
        }
    }
}

/// Build the Stash rows on a worker: one `lstat` per stashed path. Returns
/// the paths that are gone for good, for the caller to forget.
pub(super) fn run_stash_listing(
    fs: &NativeFs,
    paths: &[PathBuf],
    cancel: &AtomicBool,
    sink: &SearchSink,
) -> Vec<PathBuf> {
    ferail_core::path_guard::assert_off_ui_thread("stash listing");
    let mut gone = Vec::new();
    for chunk in paths.chunks(STASH_BATCH) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut entries = Vec::with_capacity(chunk.len());
        let mut row_paths = std::collections::HashMap::with_capacity(chunk.len());
        for path in chunk {
            let Some(entry) = fs.file_entry_for_path(path) else {
                if is_gone(path) {
                    gone.push(path.clone());
                }
                continue;
            };
            row_paths.insert(entry.id, path.clone());
            entries.push(entry);
        }
        sink.batch(entries, row_paths, cancel);
    }
    gone
}

/// The Activity entry of a Stash listing pass.
pub(super) fn listing_label() -> String {
    tr!("Listing the Stash").to_string()
}

/// Whether a stashed path that could not be read is gone for good: it
/// does not exist, and it is not merely on a drive that is unplugged.
fn is_gone(path: &Path) -> bool {
    let missing = matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    );
    missing
        && !crate::stash::volume_root(path)
            .is_some_and(|root| std::fs::symlink_metadata(root).is_err())
}

/// Explain the Stash. Static text, no I/O: safe from any click handler.
pub(crate) fn open_stash_help_dialog(window: &mut Window, cx: &mut App) {
    window.open_modal(cx, move |dialog, _window, cx| build_help_dialog(dialog, cx));
}

fn build_help_dialog(dialog: Dialog, cx: &App) -> Dialog {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let steps: [SharedString; 3] = [
        tr!("Drop files and folders on Stash in the sidebar, or right-click them and choose Add to Stash."),
        tr!("Click Stash to see them together in one list, each with the folder it lives in."),
        tr!("Select them there and run any command: compress, copy, move, rename, trash."),
    ];
    let mut list = v_flex().gap_2p5();
    for (index, text) in steps.into_iter().enumerate() {
        list = list.child(
            h_flex()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(16.0))
                        .text_scale_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.primary)
                        .child(SharedString::from((index + 1).to_string())),
                )
                .child(div().flex_1().min_w(px(0.0)).text_scale_sm().child(text)),
        );
    }
    dialog
        .title(tr!("The Stash"))
        .w(px(460.0))
        .overlay_closable(true)
        .keyboard(true)
        .close_button(true)
        .button_props(DialogButtonProps::default().show_cancel(false))
        .child(
            v_flex()
                .gap_3()
                .py_1()
                .child(div().text_scale_sm().child(tr!(
                    "A place to gather items from different folders, for one action later."
                )))
                .child(list)
                .child(div().h(px(1.0)).bg(theme.border))
                .child(div().text_scale_xs().text_color(muted).child(tr!(
                    "Stashing moves and copies nothing: the Stash only remembers where the items are. It is kept until you empty it."
                ))),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_item_on_this_disk_is_gone() {
        let dir = std::env::temp_dir();
        assert!(is_gone(&dir.join("ferail-stash-test-nothing-here")));
        assert!(!is_gone(&dir));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_missing_item_on_an_unplugged_volume_is_kept() {
        assert!(!is_gone(Path::new(
            "/Volumes/ferail-test-volume-that-is-not-mounted/a.txt"
        )));
    }
}
