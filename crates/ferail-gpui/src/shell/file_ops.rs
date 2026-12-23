use super::*;

/// Scrub cached quarantine fields in bounded batches. The recursive walker
/// may visit millions of entries; neither the UI task nor this bridge retains
/// the full path set.
fn scrub_quarantine_cache(
    db: &Option<Arc<Mutex<ferail_meta::MetadataDb>>>,
    paths: &mut Vec<PathBuf>,
) {
    if paths.is_empty() {
        return;
    }
    if let Some(db) = db.as_ref()
        && let Ok(guard) = db.lock()
    {
        for path in paths.iter() {
            let key = path.to_string_lossy().into_owned();
            if let Ok(Some(mut rec)) = guard.get_file(&key) {
                rec.quarantined = Some(false);
                rec.quarantine_agent = None;
                rec.quarantine_iso = None;
                rec.quarantine_where_from = None;
                let _ = guard.upsert_file(&rec);
            }
        }
    }
    paths.clear();
}

/// Copy vs move for [`Shell::spawn_transfer_op`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransferMode {
    Copy,
    Move,
    /// Resolve in the worker per dnd-spec §3.6: same volume → Move,
    /// cross-volume → Copy. The drop handler can't stat on the UI
    /// thread, so drag-and-drop lands here unless a modifier forced
    /// the mode.
    Auto,
}

/// Callback run on the UI thread after a successful archive operation, for
/// surfaces whose state the directory reload doesn't refresh.
/// Completion hook for an archive operation, invoked for success, failure, or
/// cancellation so a workbench can always leave its busy state.
pub type ArchiveOpSettled = Box<dyn FnOnce(bool, &mut Shell, &mut Context<Shell>) + 'static>;

/// Selection Zed/Finder/Explorer use when rename starts: a directory selects
/// its whole name; a file leaves the final extension in place.  Byte offsets
/// are intentional: gpui-component's selection API is UTF-8-byte based.
pub(crate) fn inline_name_selection_end(name: &str, is_dir: bool) -> usize {
    if is_dir {
        return name.len();
    }
    name.rfind('.').filter(|dot| *dot > 0).unwrap_or(name.len())
}

pub(crate) struct ArchiveSaveRequest {
    pub archive: PathBuf,
    pub stamp: ferail_fs_native::ArchiveStamp,
    pub plan: ferail_fs_native::ArchiveEditPlan,
    pub password: Option<String>,
}

/// Build the newline-joined clipboard text for [`Shell::on_copy_file_list`],
/// returning it with the number of lines. With `recursive`, each directory
/// row is followed by its full subtree: a blocking disk walk, so recursive
/// calls belong on the background executor only.
fn build_file_list_text(
    items: &[(PathBuf, bool)],
    recursive: bool,
    include_hidden: bool,
) -> (String, usize) {
    let mut paths: Vec<PathBuf> = Vec::with_capacity(items.len());
    for (path, is_dir) in items {
        paths.push(path.clone());
        if recursive && *is_dir {
            ferail_fs_native::list_subtree_paths(path, include_hidden, &mut paths);
        }
    }
    let count = paths.len();
    // Pasteable spellings, not the canonicalized `\\?\` verbatim form the
    // file list navigates with: `cd \\?\C:\x` is not a valid command.
    let text = paths
        .iter()
        .map(|p| ferail_fs_native::paths::display_path(p))
        .collect::<Vec<_>>()
        .join("\n");
    (text, count)
}

/// Success toast for "Copy File List": the recursive flavor says so, since
/// nothing else on screen reveals that Shift changed what was copied.
fn copy_file_list_toast(count: usize, recursive: bool) -> gpui::SharedString {
    if recursive {
        trn!(
            "Copied list of {n} item to clipboard, subfolders included",
            "Copied list of {n} items to clipboard, subfolders included",
            count
        )
    } else {
        trn!(
            "Copied list of {n} item to clipboard",
            "Copied list of {n} items to clipboard",
            count
        )
    }
}

/// One failed eject, carried structured from the worker so the UI side
/// can name the blocking apps.
pub(crate) struct EjectFailure {
    /// "“Untitled”" or "the disk".
    pub what: String,
    /// Platform error, shown when we can't name a blocker.
    pub err: String,
    pub busy: Vec<ferail_core::BusyApp>,
}

/// Eject the given `(mount path, display name)` volumes and report what
/// was ejected and what failed. Blocking (the system flushes and closes
/// the device): worker threads only. A single volume goes through
/// `eject_volume`; several go through `eject_device`, which unmounts
/// every partition before powering the device down.
pub(crate) fn eject_attempt(volumes: &[(PathBuf, String)]) -> (Vec<String>, Vec<EjectFailure>) {
    use ferail_core::BusyApp;

    let mut ejected: Vec<String> = Vec::new();
    let mut failures: Vec<EjectFailure> = Vec::new();
    match volumes {
        [] => {}
        [(path, name)] => match crate::platform_shell::eject_volume(path) {
            Ok(()) => ejected.push(name.clone()),
            Err(e) => failures.push(EjectFailure {
                what: tr!("\u{201C}{name}\u{201D}", name = name).to_string(),
                err: e,
                busy: crate::platform_shell::volume_busy_processes(path),
            }),
        },
        many => {
            let paths: Vec<&Path> = many.iter().map(|(p, _)| p.as_path()).collect();
            match crate::platform_shell::eject_device(&paths) {
                Ok(()) => ejected.extend(many.iter().map(|(_, n)| n.clone())),
                Err(e) => {
                    // Whoever holds a file open on *any* of the
                    // device's volumes blocks the whole eject.
                    let mut busy: Vec<BusyApp> = many
                        .iter()
                        .flat_map(|(p, _)| crate::platform_shell::volume_busy_processes(p))
                        .collect();
                    busy.sort_by(|a, b| a.name.cmp(&b.name));
                    busy.dedup_by(|a, b| a.name == b.name);
                    busy.truncate(5);
                    failures.push(EjectFailure {
                        what: tr!("the disk").to_string(),
                        err: e,
                        busy,
                    });
                }
            }
        }
    }
    (ejected, failures)
}

impl Shell {
    pub(crate) fn write_native_file_clipboard(
        &mut self,
        items: Vec<(PathBuf, bool)>,
        operation: crate::platform_shell::ClipboardFileOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        let job = match crate::file_clipboard::reserve_file_clipboard() {
            Ok(job) => job,
            Err(error) => {
                window.push_notice(file_op_error_notification(&tr!("Copy"), &error), cx);
                return;
            }
        };
        let sequence = job.sequence();
        let paths = items.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
        let moving = operation == crate::platform_shell::ClipboardFileOperation::Move;
        let message = if paths.len() == 1 {
            let name = ferail_fs_native::paths::os_file_name(&paths[0])
                .map(|name| ferail_fs_native::paths::os_to_display(name).into_owned())
                .unwrap_or_default();
            if moving {
                tr!("Cut \u{201c}{name}\u{201d}", name = name)
            } else {
                tr!("Copied \u{201c}{name}\u{201d}", name = name)
            }
        } else if moving {
            trn!("Cut {n} item", "Cut {n} items", paths.len())
        } else {
            trn!("Copied {n} item", "Copied {n} items", paths.len())
        };
        let pending = match job.begin_write(items, operation) {
            Ok(pending) => pending,
            Err(error) => {
                window.push_notice(file_op_error_notification(&tr!("Copy"), &error), cx);
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = pending.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                let update_marker = crate::file_clipboard::accept_file_clipboard_result(sequence);
                match result {
                    Ok(()) => {
                        if !update_marker {
                            return;
                        }
                        if moving {
                            *this.process.cut_marker.borrow_mut() = paths.into_iter().collect();
                        } else {
                            this.process.cut_marker.borrow_mut().clear();
                        }
                        window.push_notice(Notification::success(message), cx);
                    }
                    Err(error) => {
                        if update_marker {
                            this.process.cut_marker.borrow_mut().clear();
                        }
                        window.push_notice(file_op_error_notification(&tr!("Copy"), &error), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn read_native_file_clipboard(
        &mut self,
        forced: Option<TransferMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        let job = match crate::file_clipboard::reserve_file_clipboard() {
            Ok(job) => job,
            Err(error) => {
                window.push_notice(file_op_error_notification(&tr!("Paste"), &error), cx);
                return;
            }
        };
        let sequence = job.sequence();
        // Snapshot now: an asynchronous read must never paste into a later tab.
        let destination = self.active_tab().current_dir.clone();
        let pending = match job.begin_read() {
            Ok(pending) => pending,
            Err(error) => {
                window.push_notice(file_op_error_notification(&tr!("Paste"), &error), cx);
                return;
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = pending.await;
            let _ = this.update_in(cx, move |this, window, cx| {
                if this.active_tab().current_dir != destination {
                    return;
                }
                let update_marker = crate::file_clipboard::accept_file_clipboard_result(sequence);
                match result {
                    Ok((sources, operation)) => {
                        #[cfg(target_os = "macos")]
                        let operation = {
                            let cut = this.process.cut_marker.borrow();
                            if !cut.is_empty()
                                && cut.len() == sources.len()
                                && sources
                                    .iter()
                                    .collect::<std::collections::HashSet<_>>()
                                    .len()
                                    == cut.len()
                                && sources.iter().all(|p| cut.contains(p))
                            {
                                crate::platform_shell::ClipboardFileOperation::Move
                            } else {
                                operation
                            }
                        };
                        if update_marker {
                            if operation == crate::platform_shell::ClipboardFileOperation::Move {
                                *this.process.cut_marker.borrow_mut() = sources.iter().cloned().collect();
                            } else {
                                this.process.cut_marker.borrow_mut().clear();
                            }
                        }
                        if sources.is_empty() {
                            #[cfg(not(target_os = "aros"))]
                            if forced.is_none() {
                                if let Some(image) = clipboard_image(cx) {
                                    this.paste_clipboard_image(image, window, cx);
                                    return;
                                }
                            }
                            window.push_notice(
                                Notification::info(tr!("No files on the clipboard")),
                                cx,
                            );
                        } else {
                            let mode = forced.unwrap_or(
                                if operation == crate::platform_shell::ClipboardFileOperation::Move
                                {
                                    TransferMode::Move
                                } else {
                                    TransferMode::Copy
                                },
                            );
                            this.spawn_transfer_op(sources, destination, mode, window, cx);
                        }
                    }
                    Err(error) => {
                        if update_marker {
                            this.process.cut_marker.borrow_mut().clear();
                        }
                        window.push_notice(file_op_error_notification(&tr!("Paste"), &error), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// Cmd+C: write the selection's file URLs to the pasteboard.
    pub(super) fn on_copy_files(
        &mut self,
        _: &CopyFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        const MAX_SYSTEM_CLIPBOARD_FILES: usize = 20_000;
        if self.action_target_count(cx) > MAX_SYSTEM_CLIPBOARD_FILES {
            window.push_notice(
                Notification::info(tr!(
                    "The system file clipboard can't safely hold this many items. Use Copy File List for their paths."
                )),
                cx,
            );
            return;
        }
        // `is_dir` comes from the cached FileEntry so the pasteboard
        // write never stats: a per-path stat on the main thread hangs
        // Cmd+C on a dead network mount (Prime Directive).
        let items: Vec<(PathBuf, bool)> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, entry, path)| {
                (
                    path,
                    matches!(entry.kind, ferail_core::EntryKind::Directory),
                )
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.record_clipboard_history(&items, false);
        {
            self.write_native_file_clipboard(
                items,
                crate::platform_shell::ClipboardFileOperation::Copy,
                window,
                cx,
            );
        }
    }

    /// Cmd+X: copy the selection's URLs to the pasteboard and mark them
    /// so the next plain Paste *moves* them. The rows render dimmed
    /// while marked.
    pub(super) fn on_cut_files(
        &mut self,
        _: &CutFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        const MAX_SYSTEM_CLIPBOARD_FILES: usize = 20_000;
        if self.action_target_count(cx) > MAX_SYSTEM_CLIPBOARD_FILES {
            window.push_notice(
                Notification::info(tr!(
                    "The system file clipboard can't safely hold this many items. Use Copy File List for their paths."
                )),
                cx,
            );
            return;
        }
        // Same no-stat contract as Copy (see on_copy_files).
        let items: Vec<(PathBuf, bool)> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, entry, path)| {
                (
                    path,
                    matches!(entry.kind, ferail_core::EntryKind::Directory),
                )
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.record_clipboard_history(&items, true);
        {
            self.write_native_file_clipboard(
                items,
                crate::platform_shell::ClipboardFileOperation::Move,
                window,
                cx,
            );
        }
    }

    /// Cmd+V: paste the pasteboard's files into this folder. A *move*
    /// when those exact items were Cut (clearing the mark), else a copy.
    pub(super) fn on_paste_files(
        &mut self,
        _: &PasteFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Paste");
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        {
            self.read_native_file_clipboard(None, window, cx);
        }
    }

    /// Write a clipboard image into the folder on screen as a new file named
    /// after the moment it was pasted, then select it. PNG, JPEG, GIF and
    /// WebP keep their bytes as they are; TIFF and BMP, which is what many
    /// apps put on the clipboard, are converted to PNG, losslessly.
    fn paste_clipboard_image(
        &mut self,
        image: gpui::Image,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dir = self.active_tab().current_dir.clone();
        let reload = dir.clone();
        // The template is translated here; the date is filled in on the
        // worker, where reading the local timezone costs nothing visible.
        let template = crate::i18n::tr_static(ferail_core::msgid!("Pasted Image {date} at {time}"))
            .to_string();
        let now = ferail_core::now_unix();
        self.spawn_file_op(
            reload,
            move || {
                let (bytes, ext) = clipboard_image_file(image)?;
                let stamp = ferail_fs_native::stat_info::format_editable_local_datetime(now);
                let (date, time) = stamp.split_once(' ').unwrap_or((stamp.as_str(), ""));
                // `:` is not a character Finder shows in a name.
                let stem = template
                    .replace("{date}", date)
                    .replace("{time}", &time.replace(':', "."));
                let path =
                    ferail_fs_native::file_ops::write_new_file(&dir, stem.trim(), ext, &bytes)
                        .map_err(|e| e.to_string())?;
                Ok(vec![path])
            },
            ferail_core::msgid!("Paste image"),
            None,
            FileOpSuccessToast::None,
            FileOpUndo::RemoveCreatedResult,
            window,
            cx,
        );
    }

    /// Add a copy or cut to the history behind Paste from History. In
    /// Private Mode nothing is recorded and what was there is dropped.
    fn record_clipboard_history(&self, items: &[(PathBuf, bool)], cut: bool) {
        use crate::clipboard_history::Retention;
        let mut history = self.process.clipboard_history.borrow_mut();
        let retention = Retention::current();
        if crate::private_mode::enabled() || retention == Retention::Off {
            history.clear();
            return;
        }
        let now = ferail_core::now_unix();
        history.prune(retention, now);
        history.record(items.iter().map(|(p, _)| p.clone()).collect(), cut, now);
    }

    /// Cmd+Shift+V: list the recent copies and cuts, newest first, and
    /// paste the one picked into the folder on screen. The rows are built
    /// from paths already in memory; whether the items still exist is the
    /// transfer worker's question, answered off the UI thread.
    pub(super) fn on_paste_from_history(
        &mut self,
        _: &PasteFromHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        use gpui_component::button::ButtonVariants as _;
        crate::trail::command("Paste from History");
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        let retention = crate::clipboard_history::Retention::current();
        if crate::private_mode::enabled() {
            self.process.clipboard_history.borrow_mut().clear();
        }
        self.process
            .clipboard_history
            .borrow_mut()
            .prune(retention, ferail_core::now_unix());
        if retention == crate::clipboard_history::Retention::Off {
            window.push_notice(
                Notification::info(tr!(
                    "Paste from History is off. Choose how long to keep it in Settings, Privacy."
                )),
                cx,
            );
            return;
        }
        let entries: Vec<crate::clipboard_history::ClipEntry> = self
            .process
            .clipboard_history
            .borrow()
            .entries()
            .cloned()
            .collect();
        if entries.is_empty() {
            window.push_notice(
                Notification::info(tr!(
                    "Nothing copied yet. Files you copy or cut appear here."
                )),
                cx,
            );
            return;
        }
        let now = ferail_core::now_unix();
        let shell = cx.weak_entity();
        let newest = (entries[0].paths.clone(), entries[0].cut);
        window.open_modal(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let rows = entries.iter().enumerate().map(|(ix, entry)| {
                let first = entry.paths[0]
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| entry.paths[0].display().to_string());
                // The name is set in italics, the count around it is not.
                let first = crate::emphasis::name(first);
                let title: SharedString = match entry.paths.len() {
                    1 => first.into(),
                    n => trn!(
                        "{name} and {n} other item",
                        "{name} and {n} other items",
                        n - 1,
                        name = first
                    ),
                };
                let folder = entry
                    .source_folder()
                    .and_then(|f| f.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".to_string());
                let age = ferail_core::humanize_mtime(entry.at, now);
                let detail = if entry.cut {
                    tr!("Cut from {folder} \u{00b7} {age}", folder = folder, age = age)
                } else {
                    tr!("Copied from {folder} \u{00b7} {age}", folder = folder, age = age)
                };
                let paths = entry.paths.clone();
                let cut = entry.cut;
                let shell = shell.clone();
                Button::new(("paste-history", ix))
                    .ghost()
                    .small()
                    .w_full()
                    // Two lines: the fixed control height would clip the
                    // second.
                    .h_auto()
                    .py_1p5()
                    .child(
                        v_flex()
                            .w_full()
                            .items_start()
                            .min_w_0()
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_scale_sm()
                                    .child(crate::emphasis::styled(&title)),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .truncate()
                                    .text_scale_xs()
                                    .text_color(muted)
                                    .child(detail),
                            ),
                    )
                    .on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        let paths = paths.clone();
                        let _ = shell.update(cx, |shell, cx| {
                            shell.paste_history_entry(paths, cut, window, cx);
                        });
                    })
            });
            // Enter reaches the dialog's confirm binding unless a row has
            // focus (a focused row takes Enter itself): paste the newest,
            // the one Cmd+V would have pasted from Ferail's last copy.
            let on_ok_shell = shell.clone();
            let newest = newest.clone();
            dialog
                .title(tr!("Paste from History"))
                .child(v_flex().w_full().gap_1().pb_1().children(rows))
                .on_ok(move |_, window, cx| {
                    let (paths, cut) = newest.clone();
                    let _ = on_ok_shell.update(cx, |shell, cx| {
                        shell.paste_history_entry(paths, cut, window, cx);
                    });
                    true
                })
        });
        // Land focus on the newest entry, so Enter pastes it and Tab walks
        // down the list. The dialog mounts on the next frame.
        window.on_next_frame(|window, _| {
            window.on_next_frame(|window, cx| window.focus_next(cx));
        });
    }

    /// Paste one history entry into the folder on screen: a copy, or a
    /// move for a cut, which then leaves the history like a pasted Cut.
    fn paste_history_entry(
        &mut self,
        paths: Vec<PathBuf>,
        cut: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dest = self.active_tab().current_dir.clone();
        let mode = if cut {
            self.process.clipboard_history.borrow_mut().consume_cut(&paths);
            let mut marker = self.process.cut_marker.borrow_mut();
            if paths.iter().all(|p| marker.contains(p)) {
                marker.clear();
            }
            TransferMode::Move
        } else {
            TransferMode::Copy
        };
        self.spawn_transfer_op(paths, dest, mode, window, cx);
    }

    /// Cmd+Option+V: Finder's "Move Items Here".
    pub(super) fn on_move_paste_files(
        &mut self,
        _: &MovePasteFiles,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Move Here (Paste)");
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        self.paste_from_clipboard(TransferMode::Move, window, cx);
    }

    fn paste_from_clipboard(
        &mut self,
        mode: TransferMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        {
            self.read_native_file_clipboard(Some(mode), window, cx);
        }
    }

    /// Files dropped into the window (Finder/Explorer drags, or our own rows
    /// dropped on a folder/the pane). Operation per dnd-spec §3.6: the native
    /// platform modifiers force Copy/Move/Link; otherwise Auto resolves
    /// same-volume → Move and cross-volume → Copy in the worker. Dropping
    /// items where they already live is a no-op unless Copy was requested.
    pub(crate) fn handle_external_drop(
        &mut self,
        paths: Vec<PathBuf>,
        dest: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let mods = window.modifiers();
        #[cfg(target_os = "windows")]
        let (link_requested, copy_requested, move_requested) = (
            (mods.control && mods.shift) || mods.alt,
            mods.control && !mods.shift,
            mods.shift && !mods.control,
        );
        #[cfg(not(target_os = "windows"))]
        let (link_requested, copy_requested, move_requested) = (
            mods.alt && mods.platform,
            mods.alt && !mods.platform,
            mods.platform && !mods.alt,
        );

        // Finder uses Cmd+Option; Windows uses Ctrl+Shift or Alt. The platform
        // implementation creates the native alias form (`.lnk` on Windows).
        if link_requested {
            let dest_for_op = dest.clone();
            let sources = paths.clone();
            self.spawn_file_op(
                dest,
                move || {
                    let mut created = Vec::new();
                    for src in &sources {
                        created.push(crate::platform_shell::make_alias_in(src, &dest_for_op)?);
                    }
                    Ok(created)
                },
                ferail_core::msgid!("Create alias"),
                None,
                FileOpSuccessToast::None,
                FileOpUndo::None,
                window,
                cx,
            );
            return;
        }
        let mode = if copy_requested {
            TransferMode::Copy
        } else if move_requested {
            TransferMode::Move
        } else {
            TransferMode::Auto
        };
        let same_dir = paths.iter().all(|s| s.parent() == Some(dest.as_path()));
        if same_dir && !copy_requested {
            return;
        }
        self.spawn_transfer_op(paths, dest, mode, window, cx);
    }

    /// Transfer OS paths *into* the folder at `row_ix` (dnd-spec §3.5).
    /// Shared by the list row and the icon-grid cell so both view modes
    /// resolve the destination and clear any pending spring-load the
    /// same way. Non-folder rows never call this: their drops fall
    /// through to the pane-background target's current-dir semantics.
    pub(crate) fn drop_onto_folder_row(
        &mut self,
        row_ix: usize,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spring_load = None;
        if let Some(dest) = self.path_for_row(row_ix, cx) {
            self.handle_external_drop(paths, dest, window, cx);
        }
    }

    /// Files dropped onto an archive **file** row: add them to that archive.
    /// The row emitted this only after classifying itself as an editable
    /// archive, so no probing happened on the UI thread.
    pub(crate) fn drop_onto_archive_row(
        &mut self,
        row_ix: usize,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spring_load = None;
        if let Some(archive) = self.path_for_row(row_ix, cx) {
            self.add_paths_to_archive(archive, paths, window, cx);
        }
    }

    /// Spring-load bookkeeping shared by the list and grid: while a drag
    /// hovers a folder row, after a short dwell over the *same* row,
    /// drill into it so the user can drop deeper without releasing the
    /// drag. Only folder rows feed this, so the row's path is a
    /// directory by construction, no stat here.
    pub(crate) fn spring_load_hover(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        const SPRING_DWELL: std::time::Duration = std::time::Duration::from_millis(600);
        let now = std::time::Instant::now();
        match self.spring_load {
            Some((r, since)) if r == row_ix => {
                if now.duration_since(since) >= SPRING_DWELL {
                    self.spring_load = None;
                    if let Some(dest) = self.path_for_row(row_ix, cx) {
                        self.navigate(dest, cx);
                    }
                }
            }
            _ => self.spring_load = Some((row_ix, now)),
        }
    }

    /// The transfer worker (docs/features/FILE_OPS.md): plan on the
    /// background executor, raise the collision dialog if needed, run
    /// the engine with throttled progress into the task registry
    /// (cancellable from the task panel), then notify + reload +
    /// register undo.
    pub(crate) fn spawn_transfer_op(
        &mut self,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        mode: TransferMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.spawn_transfer_op_with_presets(
            sources,
            dest,
            mode,
            std::collections::HashMap::new(),
            window,
            cx,
        );
    }

    /// [`Self::spawn_transfer_op`] with collisions already decided for some
    /// sources: a source in `presets` takes that policy without a prompt,
    /// every other collision prompts as usual. Compare Folders uses it to
    /// replace the older side of a file that differs.
    pub(crate) fn spawn_transfer_op_with_presets(
        &mut self,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        mode: TransferMode,
        presets: std::collections::HashMap<PathBuf, ferail_fs_native::file_ops::CollisionPolicy>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use ferail_fs_native::file_ops::{self as engine, CollisionPolicy};
        use gpui_component::button::ButtonVariants as _;
        use crate::overlay::Notification;

        let cancel = Arc::new(AtomicBool::new(false));
        // "Verify copies" (docs/features/INTEGRITY.md): a cached settings
        // read, no I/O. The metadata database receives the verified hashes.
        let verify = crate::app_state::load().verify_copies.unwrap_or(false);
        let hash_db = if verify {
            self.process.db_snapshot()
        } else {
            None
        };
        // English verb for the power assertion's reason string (a system
        // diagnostic, not UI); every user-facing label is built by the
        // `transfer_*_label` helpers below, which translate.
        let verb = match mode {
            TransferMode::Copy => "Copying",
            TransferMode::Move => "Moving",
            TransferMode::Auto => "Transferring",
        };
        let noun: SharedString = match sources.as_slice() {
            [single] => crate::emphasis::name(
                single.file_name().unwrap_or_default().to_string_lossy(),
            )
            .into(),
            many => trn!("{n} item", "{n} items", many.len()),
        };
        // "Moving *D4Mac* to *Backup*…": the destination is part of the
        // label so the task panel answers *where to* without a hover.
        let dest_name = crate::emphasis::name(
            dest.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| dest.display().to_string()),
        );
        let base_label = transfer_running_label(mode, &noun, &dest_name).to_string();
        let task_id = self.process.tasks.borrow_mut().begin_with_cancel(
            crate::tasks::TaskKind::FileOp,
            base_label.clone(),
            cancel.clone(),
        );

        // Shared progress sink: the worker bumps lock-free atomic
        // counters on its hot path (no channel, no per-file allocation);
        // this sampler reads them on its own ~10 Hz clock and derives the
        // rate/ETA UI-side. The copy can never be slowed or stalled by
        // drawing its own progress, no matter how many files: the Prime
        // Directive, structurally.
        let prog = Arc::new(engine::TransferProgress::new());
        let done = Arc::new(AtomicBool::new(false));
        // The running-phase label, shared so the precheck can swap an
        // Auto drag-drop's generic "Transferring" for the resolved
        // "Moving"/"Copying" once it learns the volume relationship.
        let live_label = Arc::new(std::sync::Mutex::new(base_label.clone()));
        {
            let weak = cx.weak_entity();
            let prog = prog.clone();
            let done = done.clone();
            let base_label = base_label.clone();
            let live_label = live_label.clone();
            let noun = noun.clone();
            cx.spawn(async move |_this, cx| {
                // Consecutive samples that caught the worker reading a copy
                // back. Two in a row (≥100 ms of verifying) switch the label,
                // so a run of small files does not flicker between verbs.
                let mut verify_streak: u8 = 0;
                // Rolling window of (t, bytes_done) samples (~6 s at the
                // 10 Hz tick). The displayed rate is the trimmed mean of
                // the window's per-sample rates, refreshed only once per
                // second: the progress bar stays 10 Hz-smooth, but the
                // rate/ETA text doesn't twitch on every repaint, and
                // one-tick extremes (instant-clone jumps, seek stalls)
                // fall out in the trim instead of whipsawing the number.
                let mut window: std::collections::VecDeque<(std::time::Instant, u64)> =
                    std::collections::VecDeque::new();
                let mut shown_rate: f64 = 0.0;
                let mut shown_eta: Option<u64> = None;
                let mut ticks: u32 = 0;
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(100))
                        .await;
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let planning = prog.is_planning();
                    let bytes_done = prog.bytes_done();
                    let bytes_total = prog.bytes_total();
                    let now = std::time::Instant::now();
                    window.push_back((now, bytes_done));
                    while window
                        .front()
                        .is_some_and(|(t, _)| now.duration_since(*t).as_secs_f64() > 6.0)
                    {
                        window.pop_front();
                    }
                    ticks = ticks.wrapping_add(1);
                    if ticks.is_multiple_of(10) {
                        shown_rate = trimmed_window_rate(&window);
                        shown_eta = if shown_rate > 1.0 && bytes_total > bytes_done {
                            Some(round_eta(
                                ((bytes_total - bytes_done) as f64 / shown_rate) as u64,
                            ))
                        } else {
                            None
                        };
                    }
                    let stats = crate::tasks::TransferStats {
                        bytes_done,
                        bytes_total,
                        items_done: prog.items_done(),
                        items_total: prog.items_total(),
                        bytes_per_sec: shown_rate,
                        eta_secs: shown_eta,
                        current: prog.current().to_string(),
                    };
                    let planned = prog.planned();
                    verify_streak = if prog.is_verifying() {
                        verify_streak.saturating_add(1)
                    } else {
                        0
                    };
                    let label = if planning {
                        transfer_preparing_label(mode, planned).to_string()
                    } else if verify_streak >= 2 {
                        transfer_verifying_label(&noun).to_string()
                    } else {
                        live_label
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_else(|_| base_label.clone())
                    };
                    let Some(shell) = weak.upgrade() else { break };
                    shell.update(cx, |this, cx| {
                        let mut reg = this.process.tasks.borrow_mut();
                        reg.set_label(task_id, label);
                        if !planning {
                            if bytes_total > 0 {
                                reg.update(task_id, bytes_done as f32 / bytes_total as f32);
                            }
                            reg.update_transfer(task_id, stats);
                        }
                        drop(reg);
                        cx.notify();
                    });
                }
            })
            .detach();
        }

        let win = window.window_handle();
        let process = self.process.clone();
        let weak = cx.weak_entity();
        let prog_run = prog.clone();
        let done_run = done.clone();
        let live_label_run = live_label.clone();
        let noun_run = noun.clone();
        let dest_name_run = dest_name.clone();
        cx.spawn(async move |_this, cx| {
            let end_task = |cx: &mut AsyncApp| {
                // Stop the sampler too, so a bailed-out op (plan error,
                // dialog cancel) doesn't leave it spinning.
                done_run.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(shell) = weak.upgrade() {
                    shell.update(cx, |this, cx| {
                        this.process.tasks.borrow_mut().end(task_id);
                        cx.notify();
                    });
                }
            };

            // 1. Plan (walk + conflict scan) off the UI thread. The walk
            // ticks `prog`'s planning counter so the status bar can show
            // "Preparing: N items" instead of looking hung on a big tree.
            let plan = {
                let (s, d, c) = (sources.clone(), dest.clone(), cancel.clone());
                let p = prog_run.clone();
                cx.background_executor()
                    .spawn(async move { engine::plan_transfer(&s, &d, &p, &c) })
                    .await
            };
            let plan = match plan {
                Ok(p) => p,
                Err(e) => {
                    end_task(cx);
                    let _ = win.update(cx, |_, window, cx| {
                        window.push_notice(
                            crate::shell::error_notification(transfer_failed_message(mode, &e)),
                            cx,
                        );
                    });
                    return;
                }
            };

            // 1b. Free-space precheck + Auto-mode resolution (background:
            // same_volume stats + statvfs aren't UI-thread work). A
            // cross-volume transfer writes total_bytes onto the
            // destination volume: refuse up front rather than fail
            // mid-copy and strand a partial. Same-volume clone/rename
            // consume ~nothing, so they skip the check. Resolving the
            // volume relationship here also lets an Auto drag-drop
            // relabel from generic "Transferring" to "Moving"/"Copying".
            let (plan, all_same_pre, space, conflicting, presets) = {
                let sources = plan.sources.clone();
                let dest_dir = plan.dest_dir.clone();
                let total = plan.total_bytes;
                cx.background_executor()
                    .spawn(async move {
                        let all_same = sources.iter().all(|s| engine::same_volume(s, &dest_dir));
                        let space = if all_same {
                            None
                        } else {
                            engine::available_space(&dest_dir).map(|avail| (avail, total))
                        };
                        let names: std::collections::HashSet<_> = plan.conflicts.iter()
                            .filter_map(|p| p.file_name()).collect();
                        let conflicting: Vec<_> = if sources.iter().all(|s| s.parent() == Some(&dest_dir)) {
                            Vec::new()
                        } else {
                            sources.into_iter().filter(|s| !presets.contains_key(s)
                                && s.file_name().is_some_and(|n| names.contains(n))).collect()
                        };
                        (plan, all_same, space, conflicting, presets)
                    })
                    .await
            };
            if mode == TransferMode::Auto {
                let resolved = if all_same_pre {
                    TransferMode::Move
                } else {
                    TransferMode::Copy
                };
                if let Ok(mut g) = live_label_run.lock() {
                    *g = transfer_running_label(resolved, &noun_run, &dest_name_run).to_string();
                }
            }
            if let Some((avail, total)) = space {
                if total > avail {
                    end_task(cx);
                    let dest_name = dest
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| dest.display().to_string());
                    let _ = win.update(cx, |_, window, cx| {
                        window.push_notice(
                            crate::shell::error_notification(
                                tr!(
                                    "Not enough space on \u{201c}{dest}\u{201d}: needs {needed}, only {free} free",
                                    dest = dest_name,
                                    needed = ferail_fs_native::humanize_bytes(total),
                                    free = ferail_fs_native::humanize_bytes(avail),
                                )
                                .to_string(),
                            ),
                            cx,
                        );
                    });
                    return;
                }
            }

            // 2. Per-item collision resolution. Pasting next to the
            // originals obviously means "make me a copy", no dialog.
            // Otherwise prompt once per conflicting top-level item, with
            // an "apply to the rest" shortcut that fills the remainder
            // with that choice. The map is keyed by source path; the
            // engine consults it per item (only on an actual collision).
            let dest_label = dest
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| dest.display().to_string());
            let mut policies: std::collections::HashMap<PathBuf, CollisionPolicy> = presets;
            let mut apply_rest: Option<CollisionPolicy> = None;
            let total = conflicting.len();
            for (i, src) in conflicting.iter().enumerate() {
                if let Some(p) = apply_rest {
                    policies.insert(src.clone(), p);
                    continue;
                }
                let remaining = total - i;
                let name = src
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| src.display().to_string());
                let dest_label = dest_label.clone();
                let (choice_tx, choice_rx) =
                    async_channel::bounded::<Option<(CollisionPolicy, bool)>>(1);
                // Shared "apply to rest" toggle, read when a policy
                // button is clicked. `window.refresh()` re-runs the
                // dialog's (re-rendered) build closure to show the check.
                let apply_all = std::rc::Rc::new(std::cell::Cell::new(false));
                let opened = win.update(cx, |_, window, cx| {
                    let tx = choice_tx.clone();
                    let flag = apply_all.clone();
                    let name = name.clone();
                    window.open_modal(cx, move |dialog, _window, _cx| {
                        let tx_keep = tx.clone();
                        let tx_replace = tx.clone();
                        let tx_skip = tx.clone();
                        let tx_cancel = tx.clone();
                        let (f_keep, f_replace, f_skip, f_box) =
                            (flag.clone(), flag.clone(), flag.clone(), flag.clone());
                        let buttons = h_flex()
                            .gap_2()
                            .pt_2()
                            .child(
                                Button::new("collision-keep-both")
                                    .label(tr!("Keep Both"))
                                    .primary()
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        let _ = tx_keep.try_send(Some((
                                            CollisionPolicy::KeepBoth,
                                            f_keep.get(),
                                        )));
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                Button::new("collision-replace")
                                    .label(tr!("Replace"))
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        let _ = tx_replace.try_send(Some((
                                            CollisionPolicy::Replace,
                                            f_replace.get(),
                                        )));
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                Button::new("collision-skip")
                                    .label(tr!("Skip"))
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        let _ = tx_skip.try_send(Some((
                                            CollisionPolicy::Skip,
                                            f_skip.get(),
                                        )));
                                        window.close_dialog(cx);
                                    }),
                            );
                        let mut d = dialog
                            .title(tr!("An item already exists"))
                            .child(div().text_scale_sm().child(tr!(
                                "\u{201c}{name}\u{201d} already exists in \u{201c}{dest}\u{201d}.",
                                name = name,
                                dest = dest_label
                            )));
                        if remaining > 1 {
                            d = d.child(
                                gpui_component::checkbox::Checkbox::new("collision-apply-rest")
                                    .small()
                                    .label(trn!(
                                        "Apply to the remaining {n} item",
                                        "Apply to the remaining {n} items",
                                        remaining - 1
                                    ))
                                    .checked(f_box.get())
                                    .on_click(move |checked, window, _cx| {
                                        f_box.set(*checked);
                                        window.refresh();
                                    }),
                            );
                        }
                        d.child(buttons).on_cancel(move |_, _, _| {
                            let _ = tx_cancel.try_send(None);
                            true
                        })
                    });
                });
                if opened.is_err() {
                    end_task(cx);
                    return;
                }
                // A dismissed dialog drops the senders → recv errors →
                // treated as cancel. Nothing can wedge the task open.
                match choice_rx.recv().await {
                    Ok(Some((p, all))) => {
                        policies.insert(src.clone(), p);
                        if all {
                            apply_rest = Some(p);
                        }
                    }
                    _ => {
                        end_task(cx);
                        return;
                    }
                }
            }

            // Hold off idle system sleep for the duration of the
            // byte-moving engine run, so the machine doesn't doze
            // mid-transfer and strand a half-written file
            // (docs/features/POWER.md). Reacting to WillSleep would be
            // too late, the engine can't checkpoint-and-resume, so we
            // prevent the sleep instead. None (assertion declined) just
            // means no guard; released right after the engine returns.
            let sleep_blocker =
                crate::platform_shell::prevent_idle_sleep(&format!("Ferail {verb}"));

            // 3. Run the engine on the background executor. The
            // same-volume answer rides along for move-undo
            // eligibility (stat, not allowed on the UI thread).
            let result = {
                let c = cancel.clone();
                let p = prog_run.clone();
                cx.background_executor()
                    .spawn(async move {
                        let all_same_volume = plan
                            .sources
                            .iter()
                            .all(|s| engine::same_volume(s, &plan.dest_dir));
                        // Per-source collision policy resolved by the
                        // dialog loop above; non-conflicting items never
                        // consult it (their dest doesn't exist).
                        let policy_for = |s: &std::path::Path| {
                            policies.get(s).copied().unwrap_or(CollisionPolicy::KeepBoth)
                        };
                        // dnd-spec §3.6: Auto resolves here, in the
                        // worker, where stat is allowed.
                        let effective = match mode {
                            TransferMode::Auto if all_same_volume => TransferMode::Move,
                            TransferMode::Auto => TransferMode::Copy,
                            m => m,
                        };
                        // Verified hashes go to the duplicate finder's
                        // cache, whose store applies the privacy rules
                        // (exclusions, Remember nothing).
                        let cache = hash_db.map(|db| {
                            crate::dupe_cache::DbHashCache::new(db, ferail_core::now_unix())
                        });
                        let opts = engine::TransferOpts {
                            verify,
                            hash_cache: cache
                                .as_ref()
                                .map(|c| c as &dyn ferail_fs_native::DupeHashCache),
                            before_verify: None,
                        };
                        let outcome = match effective {
                            TransferMode::Move => {
                                engine::run_move_with(&plan, &policy_for, &opts, &p, &c)
                            }
                            _ => engine::run_copy_with(&plan, &policy_for, &opts, &p, &c),
                        };
                        outcome.map(|o| (o, all_same_volume, effective))
                    })
                    .await
            };
            // Engine finished: stop the sampler; the final state is set
            // by the completion block below. Drop the sleep guard now
            // that the byte-moving is done (the tail below is cheap UI).
            done_run.store(true, std::sync::atomic::Ordering::Relaxed);
            drop(sleep_blocker);

            // 4. Finish: end task, register undo, reload, notify.
            let mut surfaced = false;
            if let Some(shell) = weak.upgrade() {
                shell.update(cx, |this, cx| {
                    surfaced = this
                        .process
                        .tasks
                        .borrow_mut()
                        .end_and_was_surfaced(task_id);
                    if let Ok((outcome, all_same_volume, effective)) = &result {
                        if matches!(effective, TransferMode::Move)
                            && !outcome.cancelled
                            && !outcome.has_failures()
                        {
                            let marker_matches = {
                                let marker = this.process.cut_marker.borrow();
                                !marker.is_empty()
                                    && marker.len() == sources.len()
                                    && marker.iter().all(|path| sources.contains(path))
                            };
                            if marker_matches {
                                this.process.cut_marker.borrow_mut().clear();
                            }
                        }
                        if !outcome.created.is_empty() {
                            match effective {
                                TransferMode::Move if *all_same_volume => {
                                    this.push_undo(UndoOp::MoveBack(outcome.created.clone()));
                                }
                                // Cross-volume (or mixed-volume) move:
                                // undo copies each item back and then
                                // deletes the moved copy. Only when the
                                // move replaced nothing: copy-back-
                                // undoing a replace would erase the sole
                                // remaining version's provenance.
                                TransferMode::Move if outcome.replaced == 0 => {
                                    this.push_undo(UndoOp::MoveBackCross(
                                        outcome.created.clone(),
                                    ));
                                }
                                TransferMode::Copy if outcome.replaced == 0 && outcome.snapshots.len() == outcome.created.len() => {
                                    this.push_undo(UndoOp::RemoveCreated(
                                        outcome.snapshots.clone(),
                                    ));
                                }
                                _ => {}
                            }
                            // If the user is still looking at the destination
                            // folder, select what landed and bring the first
                            // item into view once the reload below delivers
                            // the fresh rows. `created` carries the final
                            // (post collision-rename) destinations.
                            let names = outcome
                                .created
                                .iter()
                                .filter_map(|(_, d)| d.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                                .collect();
                            this.queue_select_names_if_current(&dest, names);
                        }
                    }
                    cx.notify();
                });
            }
            let mut reload = vec![dest.clone()];
            // Anything that may have moved needs its source parents
            // refreshed too (Auto may have resolved to Move; on error
            // a partial move may have happened, over-reloading is
            // harmless).
            if mode != TransferMode::Copy {
                for s in &sources {
                    if let Some(p) = s.parent() {
                        let p = p.to_path_buf();
                        if !reload.contains(&p) {
                            reload.push(p);
                        }
                    }
                }
            }
            Shell::broadcast_reload_for_process(&process, reload, cx);
            let _ = win.update(cx, |_, window, cx| {
                match &result {
                    Ok((outcome, _, effective)) => {
                        // Failures always surface, even for sub-150ms ops,
                        // as a per-item, classified report. The toast offers
                        // Copy (raw detail → clipboard), an in-process Retry of
                        // just the failed items, and Retry as administrator…
                        // when a permission denial could be fixed by elevating.
                        if outcome.has_failures() {
                            let op_noun = match effective {
                                TransferMode::Move => tr!("Move"),
                                _ => tr!("Copy"),
                            };
                            let summary = file_op_outcome_summary(&op_noun, outcome);
                            // The failed top-level sources: those with a failure
                            // recorded against them (path equals or sits under
                            // the source). Excludes succeeded and skipped items.
                            let retry_sources: Vec<PathBuf> = sources
                                .iter()
                                .filter(|s| {
                                    let s: &PathBuf = s;
                                    outcome
                                        .failed
                                        .iter()
                                        .any(|f| f.path == *s || f.path.starts_with(s))
                                })
                                .cloned()
                                .collect();
                            if retry_sources.is_empty() {
                                window.push_notice(error_notification(summary), cx);
                            } else {
                                let elevation_recoverable = outcome
                                    .failed
                                    .iter()
                                    .any(|f| f.kind.is_elevation_recoverable());
                                // The exact locked paths (not top-level
                                // sources): the lock lookup needs the file the
                                // OS actually refused. Capped: a thousand
                                // locked items would all name the same app.
                                let locked: Vec<PathBuf> = outcome
                                    .failed
                                    .iter()
                                    .filter(|f| f.kind.is_lock())
                                    .take(16)
                                    .map(|f| f.path.clone())
                                    .collect();
                                let retry = crate::shell::TransferRetry {
                                    shell: weak.clone(),
                                    sources: retry_sources,
                                    dest: dest.clone(),
                                    mode: *effective,
                                    elevation_recoverable,
                                    locked,
                                };
                                window.push_notice(
                                    crate::shell::transfer_failure_notification(summary, retry),
                                    cx,
                                );
                            }
                            return;
                        }
                        if !surfaced && !outcome.cancelled && outcome.skipped == 0 {
                            return;
                        }
                        let n = outcome.created.len();
                        let is_move = matches!(effective, TransferMode::Move);
                        let mut msg = match (outcome.cancelled, is_move) {
                            (true, true) => trn!(
                                "Cancelled: {n} item moved",
                                "Cancelled: {n} items moved",
                                n
                            ),
                            (true, false) => trn!(
                                "Cancelled: {n} item copied",
                                "Cancelled: {n} items copied",
                                n
                            ),
                            (false, true) => trn!("Moved {n} item", "Moved {n} items", n),
                            (false, false) => trn!("Copied {n} item", "Copied {n} items", n),
                        };
                        if verify && outcome.all_verified() {
                            msg = tr!("{summary}, verified", summary = msg);
                        }
                        if outcome.skipped > 0 {
                            msg = trn!(
                                "{summary}, {n} skipped",
                                "{summary}, {n} skipped",
                                outcome.skipped,
                                summary = msg
                            );
                        }
                        let note = if outcome.cancelled {
                            Notification::info(msg)
                        } else {
                            Notification::success(msg)
                        };
                        window.push_notice(note, cx);
                    }
                    Err(e) => {
                        window.push_notice(
                            crate::shell::error_notification(transfer_failed_message(mode, e)),
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// Re-run the failed items of a transfer **with administrator privileges**.
    /// Serialises them into an `ElevatedOp` and runs the privileged worker
    /// (which re-execs this binary elevated, one OS auth prompt); reads back
    /// which items still failed and reports it. The whole thing runs off the UI
    /// thread because the auth dialog blocks.
    pub(crate) fn retry_transfer_elevated(
        &mut self,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        mode: TransferMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;

        let is_move = matches!(mode, TransferMode::Move);
        let op = crate::elevation::ElevatedOp {
            is_move,
            dest_dir: dest.clone(),
            sources: sources.clone(),
        };
        let process = self.process.clone();
        let win = window.window_handle();
        cx.spawn(async move |_this, cx| {
            // Blocks on the OS auth dialog: keep it on the executor, never the
            // UI thread (Prime Directive).
            let result = cx
                .background_executor()
                .spawn(async move { crate::elevation::run_elevated_op(&op) })
                .await;

            // Refresh the destination, plus the moved-from parents on a move:
            // a partial elevated run may have changed either side.
            let mut reload = vec![dest.clone()];
            if is_move {
                for s in &sources {
                    if let Some(p) = s.parent() {
                        let p = p.to_path_buf();
                        if !reload.contains(&p) {
                            reload.push(p);
                        }
                    }
                }
            }
            Shell::broadcast_reload_for_process(&process, reload, cx);

            let _ = win.update(cx, |_, window, cx| match result {
                Ok(r) if r.failures.is_empty() => {
                    window.push_notice(
                        Notification::success(trn!(
                            "Completed {n} item as administrator",
                            "Completed {n} items as administrator",
                            r.ok
                        )),
                        cx,
                    );
                }
                Ok(r) => {
                    let mut msg = tr!(
                        "As administrator: {done} done \u{00b7} {failed} still failed",
                        done = ferail_core::counts::format_count(r.ok as u64),
                        failed = ferail_core::counts::format_count(r.failures.len() as u64)
                    )
                    .to_string();
                    for (kind, path) in r.failures.iter().take(4) {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        msg.push_str(&format!("\n\u{2022} {name}: {}", kind.summary()));
                    }
                    window.push_notice(error_notification(msg), cx);
                }
                Err(e) if e == "cancelled" => {
                    window
                        .push_notice(Notification::info(tr!("Administrator retry cancelled")), cx);
                }
                Err(e) => {
                    window.push_notice(
                        error_notification(
                            tr!("Retry as administrator failed: {detail}", detail = e).to_string(),
                        ),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// "What's using it?": name the processes holding the locked items, then
    /// offer close-and-retry from a follow-up toast. The Restart Manager scan
    /// enumerates every process (seconds, not millis), so it runs on the
    /// background executor (Prime Directive).
    pub(crate) fn inspect_locked_retry(
        &mut self,
        retry: crate::shell::TransferRetry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_component::Sizable as _;
        use gpui_component::button::Button;
        use crate::overlay::Notification;

        let locked = retry.locked.clone();
        let win = window.window_handle();
        cx.spawn(async move |_this, cx| {
            let holders = cx
                .background_executor()
                .spawn(async move {
                    // Dedupe by pid, one app usually holds several items.
                    let mut seen: Vec<crate::platform_shell::LockingProcess> = Vec::new();
                    for path in &locked {
                        for lp in crate::platform_shell::processes_using(path) {
                            if !seen.iter().any(|s| s.pid == lp.pid) {
                                seen.push(lp);
                            }
                        }
                    }
                    seen.sort_by(|a, b| a.name.cmp(&b.name));
                    seen
                })
                .await;

            let _ = win.update(cx, |_, window, cx| {
                if holders.is_empty() {
                    // Whatever held it let go since the failure.
                    let r = retry.clone();
                    let note = Notification::info(tr!("No process is holding these files anymore"))
                        .action(move |_, _, cx| {
                            let r = r.clone();
                            Button::new("retry-after-lock")
                                .label(tr!("Retry"))
                                .small()
                                .on_click(cx.listener(move |note, _, window, cx| {
                                    let _ = r.shell.update(cx, |shell, cx| {
                                        shell.spawn_transfer_op(
                                            r.sources.clone(),
                                            r.dest.clone(),
                                            r.mode,
                                            window,
                                            cx,
                                        );
                                    });
                                    note.dismiss(window, cx);
                                }))
                        });
                    window.push_notice(note, cx);
                    return;
                }
                let names = holders
                    .iter()
                    .map(|h| h.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let pids: Vec<u32> = holders.iter().map(|h| h.pid).collect();
                let r = retry.clone();
                let note = Notification::warning(tr!("In use by {names}", names = names)).action(
                    move |_, _, cx| {
                        let r = r.clone();
                        let pids = pids.clone();
                        Button::new("close-and-retry")
                            .label(tr!("Close & retry"))
                            .small()
                            .on_click(cx.listener(move |note, _, window, cx| {
                                let _ = r.shell.update(cx, |shell, cx| {
                                    shell.force_close_then_retry(
                                        r.clone(),
                                        pids.clone(),
                                        window,
                                        cx,
                                    );
                                });
                                note.dismiss(window, cx);
                            }))
                    },
                );
                window.push_notice(note, cx);
            });
        })
        .detach();
    }

    /// Close the named processes (graceful, then forced), then re-run the
    /// failed items. Blocking close runs on the background executor.
    pub(crate) fn force_close_then_retry(
        &mut self,
        retry: crate::shell::TransferRetry,
        pids: Vec<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let win = window.window_handle();
        cx.spawn(async move |_this, cx| {
            let closed = cx
                .background_executor()
                .spawn(async move { crate::platform_shell::force_close_processes(&pids) })
                .await;
            let _ = win.update(cx, |_, window, cx| match closed {
                Ok(()) => {
                    let _ = retry.shell.update(cx, |shell, cx| {
                        shell.spawn_transfer_op(
                            retry.sources.clone(),
                            retry.dest.clone(),
                            retry.mode,
                            window,
                            cx,
                        );
                    });
                }
                Err(e) => {
                    window.push_notice(
                        error_notification(
                            tr!("Couldn't close the apps: {detail}", detail = e).to_string(),
                        ),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    pub(super) fn on_copy_path(
        &mut self,
        _: &CopyPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(
            paths
                .iter()
                .map(|p| ferail_fs_native::paths::display_path(p))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
        let msg = if paths.len() == 1 {
            tr!("Path copied to clipboard")
        } else {
            trn!(
                "{n} path copied to clipboard",
                "{n} paths copied to clipboard",
                paths.len()
            )
        };
        window.push_notice(Notification::success(msg), cx);
    }

    pub(super) fn on_show_windows_context_menu(
        &mut self,
        _: &ShowWindowsContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(windows)]
        {
            const MAX_SYSTEM_CONTEXT_MENU_FILES: usize = 20_000;
            if self.action_target_count(cx) > MAX_SYSTEM_CONTEXT_MENU_FILES {
                self.context_row = None;
                window.push_notice(
                    crate::overlay::Notification::error(tr!(
                        "Too many items selected for the Windows context menu"
                    )),
                    cx,
                );
                return;
            }
            let paths = self
                .action_entries_visible_order(cx)
                .into_iter()
                .map(|(_, _, path)| path)
                .collect::<Vec<_>>();
            if paths.is_empty() {
                return;
            }
            if paths
                .iter()
                .any(|path| crate::platform_shell::is_wsl_path(path))
            {
                window.push_notice(
                    crate::overlay::Notification::error(tr!(
                        "The Windows context menu is not available for Linux files"
                    )),
                    cx,
                );
                return;
            }
            let extended = window.modifiers().shift;
            let win = window.window_handle();
            let refresh_dirs = paths
                .iter()
                .filter_map(|path| path.parent().map(Path::to_path_buf))
                .collect::<Vec<_>>();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        crate::platform_shell::show_windows_context_menu(&paths, extended)
                    })
                    .await;
                match result {
                    Ok(()) => {
                        // The broker cannot reliably classify arbitrary
                        // third-party verbs as mutating. Refresh only tabs
                        // showing the selected items' parent folders after the
                        // menu closes; cache/watcher coalescing keeps this
                        // bounded and avoids a process-wide reload.
                        let _ = this.update(cx, |this, cx| {
                            this.reload_tabs_matching_paths(&refresh_dirs, cx);
                        });
                    }
                    Err(error) => {
                        let _ = win.update(cx, |_, window, cx| {
                            window.push_notice(
                                crate::shell::error_notification(
                                    tr!(
                                        "Windows context menu unavailable: {detail}",
                                        detail = error
                                    )
                                    .to_string(),
                                ),
                                cx,
                            );
                        });
                    }
                }
            })
            .detach();
        }
        #[cfg(not(windows))]
        {
            let _ = (window, cx);
        }
    }

    /// Copy the *whole* visible list: every row in the active tab,
    /// not just the selection, as newline-joined full paths. Serves
    /// folder views, duplicate-finder results, and search results
    /// uniformly: all three feed the same table delegate, so iterating
    /// its rows and resolving each path from the cache (never the
    /// filesystem) covers them all.
    ///
    /// Shift at dispatch time (a shift-click on the menu item) widens
    /// the copy: every directory row is followed by its entire subtree,
    /// walked recursively. The walk reads the disk, so it always runs
    /// on the background executor (Prime Directive) and honors the same
    /// hidden-files toggle as the visible list it extends.
    pub(super) fn on_copy_file_list(
        &mut self,
        _: &CopyFileList,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        let recursive = window.modifiers().shift;
        let include_hidden = self.show_hidden;
        let row_count = self.active_tab().table.read(cx).delegate().entries.len();
        if row_count > 20_000 {
            const ROWS_PER_TICK: usize = 8_192;
            let tab_id = self.active_tab().id;
            let win = window.window_handle();
            window.push_notice(Notification::info(tr!("Preparing file list…")), cx);
            cx.spawn(async move |this, cx| {
                let mut items: Vec<(PathBuf, bool)> = Vec::new();
                let mut start = 0usize;
                while start < row_count {
                    let end = (start + ROWS_PER_TICK).min(row_count);
                    let chunk = this
                        .update(cx, |shell, _cx| {
                            let tab = shell.tabs.iter().find(|tab| tab.id == tab_id)?;
                            let table = tab.table.read(_cx);
                            let delegate = table.delegate();
                            let chunk_end = end.min(delegate.entries.len());
                            if start >= chunk_end {
                                return Some(Vec::new());
                            }
                            Some(
                                delegate.entries[start..chunk_end]
                                    .iter()
                                    .filter_map(|entry| {
                                        let path = delegate.path_for_entry(entry.id)?;
                                        let is_dir =
                                            matches!(entry.kind, ferail_core::EntryKind::Directory);
                                        Some((path, is_dir))
                                    })
                                    .collect::<Vec<_>>(),
                            )
                        })
                        .ok()
                        .flatten();
                    let Some(chunk) = chunk else {
                        return;
                    };
                    items.extend(chunk);
                    start = end;
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1))
                        .await;
                }
                let (text, count) = cx
                    .background_executor()
                    .spawn(async move { build_file_list_text(&items, recursive, include_hidden) })
                    .await;
                let _ = win.update(cx, |_, window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    window.push_notice(
                        Notification::success(copy_file_list_toast(count, recursive)),
                        cx,
                    );
                });
            })
            .detach();
            return;
        }
        let items: Vec<(PathBuf, bool)> = (0..row_count)
            .filter_map(|row| {
                let is_dir = matches!(
                    self.active_tab()
                        .table
                        .read(cx)
                        .delegate()
                        .entries
                        .get(row)?
                        .kind,
                    ferail_core::EntryKind::Directory
                );
                Some((self.path_for_row(row, cx)?, is_dir))
            })
            .collect();
        if items.is_empty() {
            return;
        }
        if recursive {
            let win = window.window_handle();
            window.push_notice(Notification::info(tr!("Preparing file list…")), cx);
            cx.spawn(async move |_this, cx| {
                let (text, count) = cx
                    .background_executor()
                    .spawn(async move { build_file_list_text(&items, true, include_hidden) })
                    .await;
                let _ = win.update(cx, |_, window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    window
                        .push_notice(Notification::success(copy_file_list_toast(count, true)), cx);
                });
            })
            .detach();
            return;
        }
        let (text, count) = build_file_list_text(&items, false, include_hidden);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        window.push_notice(
            Notification::success(copy_file_list_toast(count, false)),
            cx,
        );
    }

    pub(super) fn on_reveal_in_finder(
        &mut self,
        _: &RevealInFinder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        // FanOut: each path is revealed in its own platform file manager, so a
        // large selection is guarded behind a confirm.
        let count = paths.len();
        // The platform file manager's name is a product name, so it rides
        // along as a placeholder rather than being translated.
        let reveal_target = if cfg!(windows) { "Explorer" } else { "Finder" };
        self.confirm_fanout(
            count,
            tr!("Reveal in {app}?", app = reveal_target),
            trn!(
                "Reveal {n} item in {app}?",
                "Reveal {n} items in {app}?",
                count,
                app = reveal_target
            )
            .to_string(),
            tr!("Reveal"),
            window,
            cx,
            move |_this, window, cx| {
                use crate::overlay::Notification;
                let msg = if paths.len() == 1 {
                    let name = paths[0]
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("item")
                        .to_string();
                    tr!(
                        "Showing \u{201C}{name}\u{201D} in {app}",
                        name = name,
                        app = reveal_target
                    )
                } else {
                    trn!(
                        "Showing {n} item in {app}",
                        "Showing {n} items in {app}",
                        paths.len(),
                        app = reveal_target
                    )
                };
                // Reveal is a process spawn on mac/win but a blocking
                // D-Bus round-trip per path on Linux: run the loop on
                // the background executor (Prime Directive).
                let win = window.window_handle();
                cx.spawn(async move |_this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let mut failures = 0usize;
                            for path in &paths {
                                if crate::platform_shell::try_reveal_in_finder(path).is_err() {
                                    failures += 1;
                                }
                            }
                            failures
                        })
                        .await;
                    let _ = win.update(cx, |_, window, cx| {
                        if result == 0 {
                            window.push_notice(Notification::info(msg), cx);
                        } else {
                            window.push_notice(
                                Notification::error(trn!(
                                    "Could not reveal {n} item",
                                    "Could not reveal {n} items",
                                    result
                                )),
                                cx,
                            );
                        }
                    });
                })
                .detach();
            },
        );
    }

    pub(super) fn on_reveal_context_path(
        &mut self,
        _: &RevealContextPath,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.context_target.take() else {
            return;
        };
        // Blocking D-Bus round-trip on Linux: worker, not UI thread.
        cx.background_spawn(async move {
            crate::platform_shell::reveal_in_finder(&path);
        })
        .detach();
    }

    pub(super) fn on_copy_context_path(
        &mut self,
        _: &CopyContextPath,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.context_target.take() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(
            ferail_fs_native::paths::display_path(&path),
        ));
    }

    /// File-list "Open Terminal Here". Folder-only menu item; resolves
    /// the right-clicked (or selected) directory via the same path as
    /// `CopyPath`, then hands it to the platform shell along with the
    /// user's terminal preferences (Settings → Files → Terminal).
    pub(super) fn on_open_terminal_here(
        &mut self,
        _: &OpenTerminalHere,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        let Some((_, _, path)) = self.action_entries_visible_order(cx).into_iter().next() else {
            return;
        };
        // Settings read + process spawn: worker, not UI thread
        // (Prime Directive).
        cx.background_spawn(async move {
            let spec = crate::feature_settings::TerminalConfig::load().spec();
            crate::platform_shell::open_terminal_with(&path, &spec);
        })
        .detach();
    }

    /// Sidebar/tree/breadcrumb "Open Terminal Here". Resolves the
    /// right-clicked folder from `context_target` (mirrors
    /// `on_copy_context_path`).
    pub(super) fn on_open_terminal_at_context(
        &mut self,
        _: &OpenTerminalAtContext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.context_target.take() else {
            return;
        };
        // Settings read + process spawn: worker, not UI thread
        // (Prime Directive).
        cx.background_spawn(async move {
            let spec = crate::feature_settings::TerminalConfig::load().spec();
            crate::platform_shell::open_terminal_with(&path, &spec);
        })
        .detach();
    }

    /// Sidebar volume menu "Eject". Unmounts and ejects the right-
    /// clicked volume (`context_target`) on a worker: `unmountAndEject`
    /// can block while the system flushes/closes the device, then
    /// reports success or failure as a toast. The volume observer drops
    /// the row from the sidebar once the unmount lands.
    pub(super) fn on_eject_volume(
        &mut self,
        _: &EjectVolume,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.context_target.take() else {
            return;
        };
        self.eject_path(path, window, cx);
    }

    /// Sidebar/tree "Get Info". Opens the Get Info window for the
    /// right-clicked row (`context_target`). Volume rows are recognised
    /// against the cached volume list so the loading header shows the
    /// volume's display name and `InfoTarget::Volume` immediately; the
    /// background gather then fills in capacity, format, and device.
    pub(super) fn on_get_info_at_context(
        &mut self,
        _: &GetInfoAtContext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use ferail_core::entry_info::InfoTarget;
        let Some(path) = self.context_target.take() else {
            return;
        };
        let (name, target) = match self.mounted_volume_name(&path) {
            Some(name) => (name, InfoTarget::Volume),
            None => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| path.display().to_string());
                (name, InfoTarget::Folder)
            }
        };
        let weak = cx.weak_entity();
        crate::entry_info::open(path, name, target, None, weak, cx);
    }

    /// Eject the volume mounted at `path`. Shared by the context-menu
    /// "Eject" action and the trailing eject button drawn on ejectable
    /// volume rows.
    ///
    /// Finder parity: when the volume shares its physical device with
    /// other mounted volumes (a partitioned external disk, a
    /// multi-volume APFS container), ask first: eject just this
    /// volume, or every volume on the disk so it can be unplugged. The
    /// sibling lookup reads the cached sidebar volume list only; no
    /// I/O on the click path.
    pub(crate) fn eject_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_component::button::ButtonVariants as _;

        let name = self.volume_display_name(&path);
        let siblings = self.sibling_volumes_on_device(&path);
        if siblings.is_empty() {
            self.eject_volumes(vec![(path, name)], window, cx);
            return;
        }

        #[derive(Clone, Copy)]
        enum EjectChoice {
            One,
            All,
            Cancel,
        }
        let (choice_tx, choice_rx) = async_channel::bounded::<EjectChoice>(1);
        let total = siblings.len() + 1;
        let body = trn!(
            "\u{201C}{name}\u{201D} is one of {n} volume on its disk. \
             Do you want to eject \u{201C}{name}\u{201D} only, or all volumes on the disk?",
            "\u{201C}{name}\u{201D} is one of {n} volumes on its disk. \
             Do you want to eject \u{201C}{name}\u{201D} only, or all volumes on the disk?",
            total,
            name = name
        );
        let only_label = tr!("Eject \u{201C}{name}\u{201D} Only", name = name);
        window.open_modal(cx, move |dialog, _window, _cx| {
            let tx_all = choice_tx.clone();
            let tx_one = choice_tx.clone();
            let tx_cancel = choice_tx.clone();
            dialog
                .title(tr!("Eject"))
                .child(div().text_scale_sm().child(body.clone()))
                .child(
                    h_flex()
                        .pt_2()
                        .gap_2()
                        .child(
                            Button::new("eject-all")
                                .label(tr!("Eject All"))
                                .primary()
                                .small()
                                .on_click(move |_, window, cx| {
                                    let _ = tx_all.try_send(EjectChoice::All);
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("eject-one")
                                .label(only_label.clone())
                                .small()
                                .on_click(move |_, window, cx| {
                                    let _ = tx_one.try_send(EjectChoice::One);
                                    window.close_dialog(cx);
                                }),
                        ),
                )
                .on_cancel(move |_, _, _| {
                    let _ = tx_cancel.try_send(EjectChoice::Cancel);
                    true
                })
        });
        let weak = cx.weak_entity();
        let win = window.window_handle();
        cx.spawn(async move |_, cx| {
            let choice = match choice_rx.recv().await {
                Ok(EjectChoice::Cancel) | Err(_) => return,
                Ok(choice) => choice,
            };
            let _ = win.update(cx, |_, window, cx| {
                let Some(shell) = weak.upgrade() else { return };
                shell.update(cx, |shell, cx| {
                    let volumes = match choice {
                        EjectChoice::All => {
                            // Clicked volume last: the device powers
                            // down when its final volume unmounts.
                            let mut all = siblings.clone();
                            all.push((path.clone(), name.clone()));
                            all
                        }
                        _ => vec![(path.clone(), name.clone())],
                    };
                    shell.eject_volumes(volumes, window, cx);
                });
            });
        })
        .detach();
    }

    /// Display name of the volume mounted exactly at `path`, from the
    /// cached sidebar volume list: pure in-memory lookup, no I/O, so
    /// it's safe on the render path. `None` when `path` isn't a mount
    /// root.
    pub(super) fn mounted_volume_name(&self, path: &Path) -> Option<String> {
        self.process
            .volumes
            .borrow()
            .iter()
            .find(|v| v.path == path)
            .map(|v| v.name.clone())
    }

    /// Display name for the volume mounted at `path`, from the cached
    /// sidebar volume list (fallback: the path's leaf).
    fn volume_display_name(&self, path: &Path) -> String {
        self.mounted_volume_name(path).unwrap_or_else(|| {
            path.file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| path.display().to_string())
        })
    }

    /// Other mounted volumes sharing `path`'s physical device, as
    /// `(mount path, display name)` pairs from the cached sidebar
    /// volume list, no I/O. Removable volumes only: an internal-disk
    /// grouping must never be swept into an eject-all.
    fn sibling_volumes_on_device(&self, path: &Path) -> Vec<(PathBuf, String)> {
        let volumes = self.process.volumes.borrow();
        let Some(device) = volumes
            .iter()
            .find(|v| v.path == path)
            .and_then(|v| v.device_id.clone())
        else {
            return Vec::new();
        };
        volumes
            .iter()
            .filter(|v| {
                v.path != path && v.is_removable && v.device_id.as_deref() == Some(device.as_str())
            })
            .map(|v| (v.path.clone(), v.name.clone()))
            .collect()
    }

    /// Let go of everything *we* hold on the given volumes so an eject
    /// isn't blocked by Ferail itself: tabs browsing the volume (their
    /// enumeration / folder-size / prefetch walks keep directories
    /// open) navigate home, tool-result surfaces rooted on it are
    /// dropped (the archive workbench holds the archive file open;
    /// disk-usage and duplicate scans walk it), and a pinned preview
    /// override pointing into it is cleared: the ordinary preview
    /// follows the (now empty) selection by itself. Pure state
    /// mutation, no I/O. Returns whether anything was released.
    fn release_volumes_locally(&mut self, roots: &[PathBuf], cx: &mut Context<Self>) -> bool {
        use super::tab::ToolResultMode;
        let under = |p: &Path| roots.iter().any(|r| p.starts_with(r));

        let mut released = false;
        let mut dropped_archive = false;
        let mut go_home: Vec<super::tab::TabId> = Vec::new();
        for tab in &mut self.tabs {
            let surface_hit = tab.tool_result.as_ref().is_some_and(|s| match &s.mode {
                ToolResultMode::Search(m) => under(&m.root),
                ToolResultMode::Flat(m) => under(&m.root),
                ToolResultMode::Duplicates(m) => under(&m.root),
                ToolResultMode::DiskUsage(m) => under(&m.root),
                ToolResultMode::Archive(m) => under(&m.archive),
                ToolResultMode::Verify(m) => under(&m.manifest),
            });
            if surface_hit {
                dropped_archive |= tab
                    .tool_result
                    .as_ref()
                    .is_some_and(|s| s.archive_mode().is_some());
                tab.clear_duplicate_results();
                tab.tool_result = None;
                released = true;
            }
            if under(&tab.current_dir) {
                tab.clear_selection();
                tab.anchor = None;
                tab.lead = None;
                tab.filtered_out.clear();
                go_home.push(tab.id);
                released = true;
            }
        }
        let home = ferail_fs_native::home_dir();
        for id in go_home {
            self.load_path_for_tab(id, home.clone(), cx);
        }
        if let Some(target) = &self.preview_override {
            use crate::preview_panel::PreviewTarget;
            let hit = match target {
                PreviewTarget::File { path, .. } => under(path),
                PreviewTarget::Volume { path, .. } => under(path),
                // No path to test: an in-memory archive-entry preview;
                // tie it to the archive surface we just dropped.
                PreviewTarget::InMemory { .. } => dropped_archive,
                PreviewTarget::None => false,
            };
            if hit {
                self.preview_override = None;
                released = true;
            }
        }
        if released {
            cx.notify();
        }
        released
    }

    /// The process-wide half of the release: run
    /// [`Self::release_volumes_locally`] on every live Shell window
    /// (a tab in another window holds the volume just as firmly), and
    /// close any viewer window whose playlist touches the volumes:
    /// mpv keeps the playing file open, and that alone fails an eject.
    fn release_volumes_for_eject(&mut self, roots: &[PathBuf], cx: &mut Context<Self>) -> bool {
        let mut released = self.release_volumes_locally(roots, cx);

        let me = cx.entity_id();
        let shells: Vec<_> = self.process.shells.borrow().clone();
        for weak in shells {
            let Some(shell) = weak.upgrade() else {
                continue;
            };
            if shell.entity_id() == me {
                continue;
            }
            shell.update(cx, |shell, cx| {
                released |= shell.release_volumes_locally(roots, cx);
            });
        }

        let viewers: Vec<_> = self.process.viewers.borrow().clone();
        for (handle, weak) in viewers {
            let Some(viewer) = weak.upgrade() else {
                continue;
            };
            if viewer.read(cx).touches_any(roots) {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
                released = true;
            }
        }
        released
    }

    /// Eject the given `(mount path, display name)` volumes on a
    /// worker (unmount/eject can block while the system flushes and
    /// closes the device). A single volume goes through
    /// `eject_volume`; several, the "Eject All" answer, go through
    /// `eject_device`, which unmounts every partition before powering
    /// the device down (a per-volume loop spuriously fails on macOS
    /// while sibling partitions are mounted). Failure toasts are
    /// enriched with the processes still holding files open on the
    /// volume: the usual reason an eject fails, and the part Finder's
    /// "disk is in use" alert never tells you. The volume observer
    /// drops ejected rows from the sidebar once the unmounts land.
    ///
    /// Before any of that, Ferail releases its own holds
    /// ([`Self::release_volumes_for_eject`]), otherwise browsing the
    /// volume in a tab was enough to make its own eject button report
    /// "Ferail has files open on it". When something was released, the
    /// worker waits briefly for the dropped resources (mpv teardown,
    /// cancelled walks) to actually close their descriptors, and
    /// retries once on failure before blaming other apps.
    fn eject_volumes(
        &mut self,
        volumes: Vec<(PathBuf, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;

        let win = window.window_handle();
        self.eject_volumes_then(volumes, cx, move |ejected, failures, cx| {
            let _ = win.update(cx, |_, window, cx| {
                if failures.is_empty() && !ejected.is_empty() {
                    let msg = match ejected.as_slice() {
                        [name] => tr!("Ejected \u{201C}{name}\u{201D}", name = name),
                        names => trn!("Ejected {n} volume", "Ejected {n} volumes", names.len()),
                    };
                    window.push_notice(Notification::info(msg), cx);
                }
                for failure in failures {
                    // No blocker we can name → the platform error is all
                    // we have. Otherwise: the blocking apps as clickable
                    // chips, clicking one brings that app forward so
                    // the user can close the offending files (inert for
                    // daemons/shells with no GUI to activate). Pinned
                    // open (no autohide) so it survives the app switch;
                    // the hover ✕ dismisses it.
                    if failure.busy.is_empty() {
                        let msg = tr!(
                            "Couldn’t eject {what}: {detail}",
                            what = failure.what,
                            detail = failure.err
                        );
                        window.push_notice(Notification::error(msg), cx);
                        continue;
                    }
                    let msg = tr!(
                        "Couldn’t eject {what}: these apps have files open on it. \
                         Click one to bring it forward, close the files, and try again.",
                        what = failure.what
                    );
                    let busy = failure.busy;
                    let note = Notification::error(msg)
                        .autohide(false)
                        .content(move |_, _, _| {
                            use crate::text::TextScale as _;
                            use gpui_component::Sizable as _;

                            h_flex()
                                .pt_1()
                                .gap_1()
                                .flex_wrap()
                                .children(busy.iter().enumerate().map(|(ix, app)| {
                                    let pid = app.pid;
                                    gpui_component::button::Button::new(("eject-busy-app", ix))
                                        .label(app.name.clone())
                                        .text_scale_xs()
                                        .xsmall()
                                        .outline()
                                        .on_click(move |_, _, _| {
                                            crate::platform_shell::activate_app(pid);
                                        })
                                }))
                                .into_any_element()
                        });
                    window.push_notice(note, cx);
                }
            });
        });
    }

    /// The eject itself, without its report: release Ferail's own holds
    /// on the volumes, run [`eject_attempt`] on a worker, and hand what
    /// was ejected and what failed to `done` on the UI thread.
    /// [`Self::eject_volumes`] reports with notifications; the Mini Mode
    /// window reports in its own rows.
    pub(crate) fn eject_volumes_then(
        &mut self,
        volumes: Vec<(PathBuf, String)>,
        cx: &mut Context<Self>,
        done: impl FnOnce(Vec<String>, Vec<EjectFailure>, &mut App) + 'static,
    ) {
        let roots: Vec<PathBuf> = volumes.iter().map(|(p, _)| p.clone()).collect();
        let released = self.release_volumes_for_eject(&roots, cx);

        cx.spawn(async move |_this, cx| {
            let (ejected, failures) = cx
                .background_executor()
                .spawn(async move {
                    // We just dropped our own holds on the UI side; give
                    // the released resources a beat to close their file
                    // descriptors (mpv teardown, cancelled directory
                    // walks) before the unmount samples the volume.
                    // Blocking sleeps are fine here: this whole closure
                    // is the blocking-eject worker.
                    if released {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                    let (ejected, failures) = eject_attempt(&volumes);
                    if failures.is_empty() || !released {
                        return (ejected, failures);
                    }
                    // Descriptors can outlive our 500 ms grace; one
                    // slower retry before blaming other apps in a toast.
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                    eject_attempt(&volumes)
                })
                .await;
            cx.update(|cx| done(ejected, failures, cx));
        })
        .detach();
    }

    pub(super) fn on_open_context_in_new_tab(
        &mut self,
        _: &OpenContextInNewTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.context_target.take() else {
            return;
        };
        let id = self.process.fs.id_for_path(&path);
        self.process
            .node_store
            .borrow_mut()
            .get_or_create_path_with_id(path.clone(), id);
        let tab = self.make_tab(path, id, window, cx);
        let insert_at = self.active + 1;
        self.tabs.insert(insert_at, tab);
        self.active = insert_at;
        let active_id = self.process.fs.id_for_path(&self.active_tab().current_dir);
        self.navigate_node(active_id, cx);
    }

    pub(super) fn on_new_folder_here(
        &mut self,
        _: &NewFolderHere,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        if let Some(target) = self.context_target.take() {
            let saved = self.active_tab().current_dir.clone();
            self.active_tab_mut().current_dir = target;
            self.on_new_folder(&NewFolder, window, cx);
            self.active_tab_mut().current_dir = saved;
        } else {
            self.on_new_folder(&NewFolder, window, cx);
        }
    }

    fn toggle_tag_on_target(
        &mut self,
        color: ferail_core::commands::TagColor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::platform_shell::SUPPORTS_TAGS {
            return;
        }
        // Tag xattrs are filesystem I/O: a large selection means one
        // read-modify-write per file, and any file on a dead network
        // mount blocks for the mount timeout. Prime Directive: collect
        // the paths here, run the toggles on the background executor,
        // then re-read the listing's tags on completion so the dot
        // chips repaint (the writes only touch disk, not the delegate's
        // parallel `tags` vec).
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let active = self.active;
        let win = window.window_handle();
        cx.spawn(async move |this, cx| {
            let (done, failures) = cx
                .background_executor()
                .spawn(async move {
                    apply_tag_to_group(&paths, color)
                })
                .await;
            if !failures.is_empty() {
                crate::log_warn!(90, "tag toggle: {} item(s) failed", failures.len());
                // Quiet on success; failures surface through the same
                // structured "N of M · why" report as the other mutations.
                let summary = crate::shell::file_op_failure_report(&tr!("Tag"), done, 0, &failures);
                let _ = win.update(cx, |_, window, cx| {
                    window.push_notice(super::error_notification(summary), cx);
                });
            }
            let _ = this.update(cx, |this, cx| {
                let tab = if this.tabs.get(active).is_some() {
                    active
                } else {
                    this.active
                };
                this.refresh_file_list_tags_in_tab(tab, cx);
            });
        })
        .detach();
    }

    pub(super) fn on_toggle_tag_red(
        &mut self,
        _: &ToggleTagRed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Red, window, cx);
    }

    pub(super) fn on_toggle_tag_orange(
        &mut self,
        _: &ToggleTagOrange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Orange, window, cx);
    }

    pub(super) fn on_toggle_tag_yellow(
        &mut self,
        _: &ToggleTagYellow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Yellow, window, cx);
    }

    pub(super) fn on_toggle_tag_green(
        &mut self,
        _: &ToggleTagGreen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Green, window, cx);
    }

    pub(super) fn on_toggle_tag_blue(
        &mut self,
        _: &ToggleTagBlue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Blue, window, cx);
    }

    pub(super) fn on_toggle_tag_purple(
        &mut self,
        _: &ToggleTagPurple,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Purple, window, cx);
    }

    pub(super) fn on_toggle_tag_gray(
        &mut self,
        _: &ToggleTagGray,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_tag_on_target(ferail_core::commands::TagColor::Gray, window, cx);
    }

    fn open_with_slot(&mut self, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        // Resolve the slot against the SAME warm cache the menu was
        // built from. Re-fetching here used to be both a sync
        // LaunchServices stall on action dispatch and a correctness
        // hazard: a fresh fetch can order candidates differently than
        // the list the user just looked at, silently opening the
        // wrong app for slot N. The menu warms the clicked row, which on
        // a multi-selection need not be the first one, so any selected
        // path matches. A mismatch (the selection changed between menu
        // open and click) is a no-op.
        let app_path: Option<PathBuf> = {
            let delegate = self.active_tab().table.read(cx).delegate();
            match &delegate.open_with_warm {
                Some((warm_path, cands)) if paths.contains(warm_path) => {
                    cands.get(slot).map(|c| c.path.clone())
                }
                _ => {
                    crate::log_warn!(
                        90,
                        "open_with_slot {slot}: warm cache miss for {}; ignoring",
                        paths[0].display()
                    );
                    None
                }
            }
        };
        if let Some(app) = app_path {
            self.open_paths_with_app(paths, app, window, cx);
        }
    }

    /// Open With ▸ Other…: let the user pick any application with the
    /// system chooser, then open the selection with it. The chooser is
    /// asynchronous, so nothing here waits on the UI thread.
    pub(super) fn on_open_with_other(
        &mut self,
        _: &OpenWithOther,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        // Snapshot the targets now: the selection may change while the
        // chooser is up.
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            // A macOS application is a bundle, which the chooser offers as
            // a file; elsewhere it is an executable or a .desktop entry.
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("Open")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(app) = picked
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .and_then(|mut picked| picked.pop())
            else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if cfg!(target_os = "macos")
                    && !app
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
                {
                    window.push_notice(
                        Notification::info(tr!(
                            "Choose an application to open the selection with."
                        )),
                        cx,
                    );
                    return;
                }
                this.open_paths_with_app(paths, app, window, cx);
            });
        })
        .detach();
    }

    /// Open `paths` with the application at `app` off the UI thread, and
    /// say so when it fails instead of only logging it.
    fn open_paths_with_app(
        &mut self,
        paths: Vec<PathBuf>,
        app: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Open With");
        let win = window.window_handle();
        // `open -a` waits for the app to check in (seconds on a cold
        // launch): one batched invocation on the background executor
        // instead of N sequential waits on the UI thread.
        cx.spawn(async move |_this, cx| {
            let app_for_open = app.clone();
            let result = cx
                .background_executor()
                .spawn(async move { crate::platform_shell::open_with_app_many(&paths, &app_for_open) })
                .await;
            if let Err(error) = result {
                crate::log_warn!(90, "open with {}: {error}", app.display());
                let name = app
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| app.display().to_string());
                let _ = win.update(cx, |_, window, cx| {
                    window.push_notice(
                        crate::shell::error_notification(
                            tr!(
                                "Couldn\u{2019}t open with {app}: {error}",
                                app = name,
                                error = error
                            )
                            .to_string(),
                        ),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// Open the single targeted file in the built-in text editor
    /// (docs/features/TEXT_EDITOR.md). Availability mirrors the
    /// system-editor entry below: one file, never a directory. Content
    /// checks (is it text? is it small enough?) happen off-thread inside
    /// the editor window, never at dispatch time.
    pub(super) fn on_edit_file(&mut self, _: &EditFile, _: &mut Window, cx: &mut Context<Self>) {
        let targets = self.action_entries_visible_order(cx);
        let [(_, entry, path)] = targets.as_slice() else {
            return;
        };
        if matches!(entry.kind, EntryKind::Directory) {
            return;
        }
        let name = entry.name.to_string();
        let origin_tab = self.active_tab().id;
        let weak = cx.weak_entity();
        crate::text_editor::open(path.clone(), name, weak, origin_tab, cx);
    }

    /// Open the single targeted image in the built-in redaction/annotation
    /// editor (docs/features/IMAGE_EDITOR.md). Same dispatch shape as
    /// `on_edit_file`; the extension gate keeps it a silent no-op on
    /// non-image targets (the menu already hides it there).
    pub(super) fn on_edit_image(&mut self, _: &EditImage, _: &mut Window, cx: &mut Context<Self>) {
        let targets = self.action_entries_visible_order(cx);
        let [(_, entry, path)] = targets.as_slice() else {
            return;
        };
        if matches!(entry.kind, EntryKind::Directory)
            || !crate::image_edit::editable_image_name(&entry.name)
        {
            return;
        }
        let name = entry.name.to_string();
        let origin_tab = self.active_tab().id;
        let weak = cx.weak_entity();
        crate::image_edit::open(path.clone(), name, weak, origin_tab, cx);
    }

    pub(super) fn on_edit_text_file(
        &mut self,
        _: &EditTextFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = self.action_entries_visible_order(cx);
        let [(_, entry, path)] = targets.as_slice() else {
            return;
        };
        if matches!(entry.kind, EntryKind::Directory) {
            return;
        }
        let path = path.clone();
        let window = window.window_handle();
        cx.spawn(async move |_this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::platform_shell::edit_text_file(&path) })
                .await;
            if let Err(error) = result {
                let _ = window.update(cx, |_, window, cx| {
                    window.push_notice(
                        crate::overlay::Notification::error(tr!(
                            "Could not open text editor: {error}",
                            error = error
                        )),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// Warm the Open With cache for the row the user just selected /
    /// right-clicked, so the context menu can build its submenu
    /// without any synchronous shell query (prime directive). Cheap
    /// no-op when the cache already holds this row's path.
    pub(super) fn warm_open_with_for_row(&mut self, row_ix: usize, cx: &mut Context<Self>) {
        let Some(path) = self.path_for_row(row_ix, cx) else {
            return;
        };
        let table = self.active_tab().table.clone();
        if let Some((warm_path, _)) = &table.read(cx).delegate().open_with_warm {
            if *warm_path == path {
                return;
            }
        }
        crate::file_list::spawn_open_with_warm(table, path, cx);
    }

    pub(super) fn on_open_with_slot_0(
        &mut self,
        _: &OpenWithSlot0,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(0, window, cx);
    }

    pub(super) fn on_open_with_slot_1(
        &mut self,
        _: &OpenWithSlot1,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(1, window, cx);
    }

    pub(super) fn on_open_with_slot_2(
        &mut self,
        _: &OpenWithSlot2,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(2, window, cx);
    }

    pub(super) fn on_open_with_slot_3(
        &mut self,
        _: &OpenWithSlot3,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(3, window, cx);
    }

    pub(super) fn on_open_with_slot_4(
        &mut self,
        _: &OpenWithSlot4,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(4, window, cx);
    }

    pub(super) fn on_open_with_slot_5(
        &mut self,
        _: &OpenWithSlot5,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(5, window, cx);
    }

    pub(super) fn on_open_with_slot_6(
        &mut self,
        _: &OpenWithSlot6,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(6, window, cx);
    }

    pub(super) fn on_open_with_slot_7(
        &mut self,
        _: &OpenWithSlot7,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(7, window, cx);
    }

    pub(super) fn on_open_with_slot_8(
        &mut self,
        _: &OpenWithSlot8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(8, window, cx);
    }

    pub(super) fn on_open_with_slot_9(
        &mut self,
        _: &OpenWithSlot9,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(9, window, cx);
    }

    pub(super) fn on_open_with_slot_10(
        &mut self,
        _: &OpenWithSlot10,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(10, window, cx);
    }

    pub(super) fn on_open_with_slot_11(
        &mut self,
        _: &OpenWithSlot11,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_slot(11, window, cx);
    }

    pub(super) fn on_move_to_trash(
        &mut self,
        _: &MoveToTrash,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        // Finder's rule: Cmd+Backspace on items already in the Trash puts
        // them back. Moving them to the Trash again would mean nothing.
        // `is_in_trash` is lexical, so this costs no I/O.
        if paths.iter().all(|p| ferail_fs_native::is_in_trash(p)) {
            self.on_restore_from_trash(&RestoreFromTrash, window, cx);
            return;
        }
        crate::trail::command("Move to Trash");
        use crate::overlay::Notification;
        // Windows Recycle Bin semantics are not defined for WSL UNC items.
        // Never let `FOFX_RECYCLEONDELETE` degrade into an operation the UI
        // still calls recoverable. Permanent deletion remains a separate,
        // explicitly confirmed command.
        if paths
            .iter()
            .any(|path| crate::platform_shell::is_wsl_path(path))
        {
            window.push_notice(
                Notification::info(tr!(
                    "Moving WSL files to the Recycle Bin is not supported. Use Delete Immediately only if you intend permanent deletion."
                )),
                cx,
            );
            return;
        }
        let count = paths.len();
        let name = paths[0]
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("item")
            .to_string();
        let cur = self.active_tab().current_dir.clone();
        // Bespoke worker (not spawn_file_op): trashItemAtURL reports
        // each item's resulting location inside the Trash [mac], and
        // those (original, trashed) pairs are exactly what Cmd+Z
        // needs to rename things back. Notification moved to
        // completion: the old one fired before the op ran.
        let process = self.process.clone();
        // Register the trash as a foreground task so slow / large deletes
        // (and Empty Trash on a network volume) get a visible, counted
        // row in the status bar + panel. Single-item trashes finish
        // inside SURFACE_DELAY and never flicker. (docs/features/FILE_OPS.md)
        let task_id = self.process.tasks.borrow_mut().begin(
            crate::tasks::TaskKind::FileOp,
            if count == 1 {
                tr!("Moving {name} to Trash", name = name)
            } else {
                trn!(
                    "Moving {n} item to Trash",
                    "Moving {n} items to Trash",
                    count
                )
            },
            false,
        );
        let weak = cx.weak_entity();
        let win = window.window_handle();
        // Where each item came from, so Put Back can work later from the
        // trash view. Snapshotted here rather than read on the worker: the
        // handle is a `RefCell` on process state, which is UI-thread-only.
        let put_back_db = self.process.db_snapshot();
        cx.spawn(async move |_this, cx| {
            // Don't bail on the first failure: trash every item we can, and
            // collect the rest as classified `FileOpError`s so a permission
            // denial on one protected app doesn't strand the others and so we
            // can offer an elevated retry for just the recoverable ones.
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
                    let mut done = 0usize;
                    let mut failures: Vec<ferail_fs_native::file_ops::FileOpError> = Vec::new();
                    for path in &paths {
                        match ferail_fs_native::move_to_trash(path) {
                            Ok(Some(trashed)) => {
                                done += 1;
                                // Best effort, and deliberately not fatal: a
                                // database that will not write must never fail
                                // the deletion the user actually asked for.
                                // The cost of losing it is one item that
                                // cannot be put back, not a lost file.
                                if let Some(db) = &put_back_db {
                                    if let Ok(db) = db.lock() {
                                        if let Err(error) = db.record_put_back(&trashed, path) {
                                            crate::log_warn!(90, "put-back record failed: {error}");
                                        }
                                    }
                                }
                                pairs.push((path.clone(), trashed));
                            }
                            // Trashed, but the resulting URL wasn't
                            // reported: done, just not undoable.
                            Ok(None) => done += 1,
                            Err(e) => failures.push(
                                ferail_fs_native::file_ops::FileOpError::from_trash_io(&e, path),
                            ),
                        }
                    }
                    (pairs, done, failures)
                })
                .await;
            let (pairs, done, failures) = result;
            match failures.first() {
                Some(f) => process
                    .tasks
                    .borrow_mut()
                    .end_failed(task_id, f.to_string()),
                None => process.tasks.borrow_mut().end(task_id),
            }
            if let Some(shell) = weak.upgrade() {
                shell.update(cx, |this, cx| {
                    if !pairs.is_empty() {
                        this.push_undo(UndoOp::TrashRestore(pairs.clone()));
                    }
                    cx.notify();
                });
            }
            Shell::broadcast_reload_for_process(&process, vec![cur], cx);
            let weak = weak.clone();
            let _ = win.update(cx, move |_, window, cx| {
                if failures.is_empty() {
                    let msg = if count == 1 {
                        tr!("Moved \u{201C}{name}\u{201D} to Trash", name = name)
                    } else {
                        trn!("Moved {n} item to Trash", "Moved {n} items to Trash", count)
                    };
                    window.push_notice(Notification::info(msg), cx);
                    return;
                }
                // The structured "N of M · why" report shared with the
                // copy/move path; the raw OS detail rides along for the
                // Copy action.
                let summary =
                    crate::shell::file_op_failure_report(&tr!("Move to Trash"), done, 0, &failures);
                let detail = failures
                    .iter()
                    .map(|f| f.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                // The items elevation could still trash: bare permission
                // denials (a root-owned app), not locked/missing ones.
                let recoverable: Vec<PathBuf> = failures
                    .iter()
                    .filter(|f| f.kind.is_elevation_recoverable())
                    .map(|f| f.path.clone())
                    .collect();
                let retry = crate::shell::TrashRetry {
                    shell: weak,
                    sources: recoverable,
                    delete: false,
                };
                window.push_notice(
                    crate::shell::trash_failure_notification(
                        summary.clone(),
                        format!("{summary}\n\n{detail}"),
                        retry,
                    ),
                    cx,
                );
            });
        })
        .detach();
    }

    /// Re-run the given items' trash (or permanent delete, when `delete`) with
    /// administrator rights: serialise them, run the elevated worker (one OS
    /// auth prompt, same osascript path copy/move uses), and report what
    /// landed. Elevated trashes move into the user's `~/.Trash` as root, so the
    /// item lands owned by root; we don't register Undo for them (restoring a
    /// root-owned item to a root-owned location would itself need elevation).
    pub(crate) fn retry_trash_elevated(
        &mut self,
        sources: Vec<PathBuf>,
        delete: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        let trash_dir = ferail_fs_native::home_trash_dir();
        let op = crate::elevation::ElevatedTrashOp {
            delete,
            trash_dir: trash_dir.clone(),
            sources: sources.clone(),
        };
        let process = self.process.clone();
        let win = window.window_handle();
        cx.spawn(async move |_this, cx| {
            // Blocks on the OS auth dialog: keep it off the UI thread.
            let result = cx
                .background_executor()
                .spawn(async move { crate::elevation::run_elevated_trash_op(&op) })
                .await;

            // Refresh the moved-from parents and, for a trash, the Trash itself.
            let mut reload = Vec::new();
            for s in &sources {
                if let Some(p) = s.parent() {
                    let p = p.to_path_buf();
                    if !reload.contains(&p) {
                        reload.push(p);
                    }
                }
            }
            if !delete && !reload.contains(&trash_dir) {
                reload.push(trash_dir);
            }
            Shell::broadcast_reload_for_process(&process, reload, cx);

            let total = sources.len();
            let _ = win.update(cx, move |_, window, cx| match result {
                Ok(r) if r.failed.is_empty() => {
                    let n = if delete { total } else { r.trashed.len() };
                    let note = if delete {
                        trn!(
                            "Deleted {n} item as administrator",
                            "Deleted {n} items as administrator",
                            n
                        )
                    } else {
                        trn!(
                            "Moved {n} item to Trash as administrator",
                            "Moved {n} items to Trash as administrator",
                            n
                        )
                    };
                    window.push_notice(Notification::success(note), cx);
                }
                Ok(r) => {
                    let done = total.saturating_sub(r.failed.len());
                    window.push_notice(
                        super::error_notification(
                            tr!(
                                "As administrator: {done} done \u{00b7} {failed} still failed",
                                done = ferail_core::counts::format_count(done as u64),
                                failed = ferail_core::counts::format_count(r.failed.len() as u64)
                            )
                            .to_string(),
                        ),
                        cx,
                    );
                }
                Err(e) if e == "cancelled" => {
                    window.push_notice(
                        Notification::info(tr!("Administrator action cancelled")),
                        cx,
                    );
                }
                Err(e) => {
                    window.push_notice(
                        super::error_notification(
                            tr!("Elevated action failed: {detail}", detail = e).to_string(),
                        ),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Permanently delete the selected items (no Trash) after a counted
    /// confirmation: a targeted Empty Trash. No undo. A permission denial on
    /// a protected item offers an elevated retry, exactly like Move to Trash.
    /// Bound to Option+Cmd+Delete [mac] / Shift+Delete [win/linux].
    pub(super) fn on_delete_immediately(
        &mut self,
        _: &DeleteImmediately,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Delete Immediately");
        use gpui_component::button::ButtonVariants as _;
        use crate::overlay::Notification;

        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        let name = paths[0]
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("item")
            .to_string();
        let cur = self.active_tab().current_dir.clone();
        let process = self.process.clone();
        let win = window.window_handle();

        cx.spawn(async move |this, cx| {
            // Confirm first: this is the one delete with no undo.
            let (go_tx, go_rx) = async_channel::bounded::<bool>(1);
            let opened = win.update(cx, |_, window, cx| {
                let tx = go_tx.clone();
                let name = name.clone();
                window.open_modal(cx, move |dialog, _window, _cx| {
                    let tx_go = tx.clone();
                    let tx_ok = tx.clone();
                    let tx_cancel = tx.clone();
                    let body = if count == 1 {
                        tr!(
                            "Permanently delete \u{201C}{name}\u{201D}? This can\u{2019}t be undone.",
                            name = name
                        )
                    } else {
                        trn!(
                            "Permanently delete {n} item? This can\u{2019}t be undone.",
                            "Permanently delete {n} items? This can\u{2019}t be undone.",
                            count
                        )
                    };
                    dialog
                        .title(tr!("Delete Immediately?"))
                        .child(div().text_scale_sm().child(body))
                        .child(
                            // `pb_1` keeps the focus ring (drawn ~2.5px past
                            // the button) inside the body's overflow clip.
                            h_flex().pt_2().pb_1().child(
                                Button::new("delete-now-go")
                                    .label(tr!("Delete"))
                                    .danger()
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        let _ = tx_go.try_send(true);
                                        window.close_dialog(cx);
                                    }),
                            ),
                        )
                        // Enter lands on the dialog's ConfirmDialog binding, not
                        // the button's click handler, without this, the default
                        // `on_ok` closed the dialog with nothing sent and the
                        // task above waited on `go_rx` forever.
                        .on_ok(move |_, _, _| {
                            let _ = tx_ok.try_send(true);
                            true
                        })
                        .on_cancel(move |_, _, _| {
                            let _ = tx_cancel.try_send(false);
                            true
                        })
                });
                // Land initial focus on the Delete button, matching the native
                // Shift+Delete confirms. `focus_next` walks the *rendered*
                // frame's tab order and the dialog mounts on the next frame,
                // so defer two frames before descending from the dialog's
                // container (focused by `open_dialog`) to its first tab stop.
                window.on_next_frame(|window, _| {
                    window.on_next_frame(|window, cx| window.focus_next(cx));
                });
            });
            if opened.is_err() || !matches!(go_rx.recv().await, Ok(true)) {
                return;
            }

            let task_id = process.tasks.borrow_mut().begin(
                crate::tasks::TaskKind::FileOp,
                if count == 1 {
                    tr!("Deleting {name}", name = name)
                } else {
                    trn!("Deleting {n} item", "Deleting {n} items", count)
                },
                false,
            );
            let to_delete = paths;
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut deleted = 0usize;
                    let mut failures: Vec<ferail_fs_native::file_ops::FileOpError> = Vec::new();
                    for p in &to_delete {
                        let removed = match std::fs::symlink_metadata(p) {
                            Ok(m) if m.is_dir() && !m.is_symlink() => std::fs::remove_dir_all(p),
                            Ok(_) => std::fs::remove_file(p),
                            Err(e) => Err(e),
                        };
                        #[cfg(target_os = "linux")]
                        let removed = removed.and_then(|()| ferail_fs_native::linux_trash::forget(p));
                        match removed {
                            Ok(()) => deleted += 1,
                            Err(e) => failures
                                .push(ferail_fs_native::file_ops::FileOpError::from_io(&e, p)),
                        }
                    }
                    (deleted, failures)
                })
                .await;
            let (deleted, failures) = result;
            match failures.first() {
                Some(f) => process.tasks.borrow_mut().end_failed(task_id, f.to_string()),
                None => process.tasks.borrow_mut().end(task_id),
            }
            Shell::broadcast_reload_for_process(&process, vec![cur], cx);
            let _ = win.update(cx, move |_, window, cx| {
                if failures.is_empty() {
                    window.push_notice(
                        Notification::success(trn!(
                            "Deleted {n} item",
                            "Deleted {n} items",
                            deleted
                        )),
                        cx,
                    );
                    return;
                }
                // The structured per-item report every partly-failed
                // mutation shares, with the raw OS detail behind Copy and
                // an administrator retry for what elevation can finish.
                let summary = crate::shell::file_op_failure_report(
                    &tr!("Delete Immediately"),
                    deleted,
                    0,
                    &failures,
                );
                let detail = failures
                    .iter()
                    .map(|f| f.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                let failed_perm: Vec<PathBuf> = failures
                    .iter()
                    .filter(|f| f.kind.is_elevation_recoverable())
                    .map(|f| f.path.clone())
                    .collect();
                let retry = crate::shell::TrashRetry {
                    shell: this,
                    sources: failed_perm,
                    delete: true,
                };
                window.push_notice(
                    crate::shell::trash_failure_notification(
                        summary.clone(),
                        format!("{summary}\n\n{detail}"),
                        retry,
                    ),
                    cx,
                );
            });
        })
        .detach();
    }

    /// Put the selected trashed items back where they came from.
    ///
    /// Linux uses freedesktop trash metadata. Other platforms use Ferail's
    /// own put-back record; Finder's private records are unavailable.
    /// Restoring never overwrites an existing destination.
    pub(super) fn on_restore_from_trash(
        &mut self,
        _: &RestoreFromTrash,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        crate::trail::command("Restore from Trash");
        // Reachable from the menu bar and the palette anywhere; only items
        // inside a Trash have somewhere to go back to.
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .filter(|path| ferail_fs_native::is_in_trash(path))
            .collect();
        if paths.is_empty() {
            window.push_notice(
                Notification::info(tr!("Put Back works on items in the Trash.")),
                cx,
            );
            return;
        }
        #[cfg(not(target_os = "linux"))]
        let Some(db) = self.process.db_snapshot() else {
            window.push_notice(
                Notification::error(tr!("Ferail cannot reach its database to restore items.")),
                cx,
            );
            return;
        };
        let process = self.process.clone();
        let win = window.window_handle();
        let count = paths.len();
        let task_id = process.tasks.borrow_mut().begin(
            crate::tasks::TaskKind::FileOp,
            trn!("Restoring {n} item", "Restoring {n} items", count),
            false,
        );
        cx.spawn(async move |_this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut restored: Vec<PathBuf> = Vec::new();
                    #[cfg(target_os = "linux")]
                    let unknown = 0usize;
                    #[cfg(not(target_os = "linux"))]
                    let mut unknown = 0usize;
                    let mut failures: Vec<ferail_fs_native::file_ops::FileOpError> = Vec::new();
                    let mut touched: Vec<PathBuf> = Vec::new();
                    for path in &paths {
                        #[cfg(target_os = "linux")]
                        {
                            match ferail_fs_native::linux_trash::restore(path) {
                                Ok(target) => {
                                    touched.extend(path.parent().map(Path::to_path_buf));
                                    touched.extend(target.parent().map(Path::to_path_buf));
                                    restored.push(target);
                                }
                                Err(error) => failures.push(
                                    ferail_fs_native::file_ops::FileOpError::from_io(&error, path),
                                ),
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            let target = db
                                .lock()
                                .ok()
                                .and_then(|db| db.put_back_target(path).ok().flatten());
                            let Some(target) = target else {
                                unknown += 1;
                                continue;
                            };
                            // The folder it came from may itself be gone, or its
                            // name may have been taken since. Recreate the folder;
                            // refuse the name.
                            if let Some(parent) = target.parent() {
                                if let Err(error) = std::fs::create_dir_all(parent) {
                                    failures.push(ferail_fs_native::file_ops::FileOpError::from_io(
                                        &error, path,
                                    ));
                                    continue;
                                }
                            }
                            if target.symlink_metadata().is_ok() {
                                failures.push(ferail_fs_native::file_ops::FileOpError::from_io(
                                    &std::io::Error::new(
                                        std::io::ErrorKind::AlreadyExists,
                                        tr!("something else is there now").to_string(),
                                    ),
                                    &target,
                                ));
                                continue;
                            }
                            let renamed = ferail_fs_native::rename::rename_no_replace(path, &target);
                            match renamed {
                                Ok(()) => {
                                    if let Ok(db) = db.lock() {
                                        let _ = db.forget_put_back(path);
                                    }
                                    if let Some(parent) = path.parent() {
                                        touched.push(parent.to_path_buf());
                                    }
                                    if let Some(parent) = target.parent() {
                                        touched.push(parent.to_path_buf());
                                    }
                                    restored.push(target);
                                }
                                Err(error) => failures.push(
                                    ferail_fs_native::file_ops::FileOpError::from_io(&error, path),
                                ),
                            }
                        }
                    }
                    (restored, unknown, failures, touched)
                })
                .await;
            let (restored, unknown, failures, touched) = result;
            match failures.first() {
                Some(failure) => process
                    .tasks
                    .borrow_mut()
                    .end_failed(task_id, failure.to_string()),
                None => process.tasks.borrow_mut().end(task_id),
            }
            Shell::broadcast_reload_for_process(&process, touched, cx);
            let _ = win.update(cx, move |_, window, cx| {
                if !restored.is_empty() {
                    window.push_notice(
                        Notification::success(trn!(
                            "Put {n} item back",
                            "Put {n} items back",
                            restored.len()
                        )),
                        cx,
                    );
                }
                // Said separately from a failure: not knowing where something
                // came from is not the same as failing to move it, and the
                // user can do nothing about the first.
                if unknown > 0 {
                    window.push_notice(
                        Notification::info(trn!(
                            "{n} item was not put in the Trash by Ferail, so its original location is unknown.",
                            "{n} items were not put in the Trash by Ferail, so their original locations are unknown.",
                            unknown
                        )),
                        cx,
                    );
                }
                if let Some(failure) = failures.first() {
                    window.push_notice(
                        Notification::error(tr!(
                            "Could not put everything back: {detail}",
                            detail = failure.to_string()
                        )),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Empty every trash this user can reach (`~/.Trash` + mounted
    /// volumes' `.Trashes/<uid>` [mac]) after an explicit, counted
    /// confirmation. Permanently destructive: the one file operation
    /// with no undo, which is why it confirms first.
    pub(super) fn on_empty_trash(
        &mut self,
        _: &EmptyTrash,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Empty Trash");
        use gpui_component::button::ButtonVariants as _;
        use crate::overlay::Notification;
        let process = self.process.clone();
        // Nothing emptied can be put back, so the records go with it. A
        // stale one would eventually make a reused trash path resolve to
        // some long-gone original.
        let put_back_db = self.process.db_snapshot();
        let win = window.window_handle();
        cx.spawn(async move |this, cx| {
            // Count first (background) so the confirmation says what
            // it's about to destroy.
            let preview = cx
                .background_executor()
                .spawn(async move {
                    let dirs = ferail_fs_native::trash_dirs()?;
                    let mut items = 0usize;
                    let mut unreadable = false;
                    for d in &dirs {
                        match std::fs::read_dir(d) {
                            Ok(rd) => items += rd.flatten().count(),
                            // TCC can deny Trash reads (e.g. dev runs
                            // from a terminal without Files & Folders
                            // access): that's "unknown", not "empty".
                            Err(_) => unreadable = true,
                        }
                    }
                    Ok::<_, std::io::Error>((dirs, items, unreadable))
                })
                .await;
            let (dirs, items, unreadable) = match preview {
                Ok(preview) => preview,
                Err(error) => {
                    let _ = win.update(cx, |_, window, cx| {
                        window.push_notice(Notification::error(error.to_string()), cx);
                    });
                    return;
                }
            };
            if items == 0 && !unreadable {
                let _ = win.update(cx, |_, window, cx| {
                    window.push_notice(Notification::info(tr!("Trash is already empty")), cx);
                });
                return;
            }
            let (go_tx, go_rx) = async_channel::bounded::<bool>(1);
            let opened = win.update(cx, |_, window, cx| {
                let tx = go_tx.clone();
                window.open_modal(cx, move |dialog, _window, _cx| {
                    let tx_go = tx.clone();
                    let tx_cancel = tx.clone();
                    let body = if items > 0 {
                        trn!(
                            "Permanently delete {n} item? This can't be undone.",
                            "Permanently delete {n} items? This can't be undone.",
                            items
                        )
                    } else {
                        // Count unknown (Trash unreadable right now).
                        tr!("Permanently delete everything in the Trash? This can't be undone.")
                    };
                    dialog
                        .title(tr!("Empty Trash?"))
                        .child(div().text_scale_sm().child(body))
                        .child(
                            h_flex().pt_2().child(
                                Button::new("empty-trash-go")
                                    .label(tr!("Empty Trash"))
                                    .danger()
                                    .small()
                                    .on_click(move |_, window, cx| {
                                        let _ = tx_go.try_send(true);
                                        window.close_dialog(cx);
                                    }),
                            ),
                        )
                        .on_cancel(move |_, _, _| {
                            let _ = tx_cancel.try_send(false);
                            true
                        })
                });
            });
            if opened.is_err() || !matches!(go_rx.recv().await, Ok(true)) {
                return;
            }
            // Now that the user has confirmed, surface the destruction as
            // a foreground task, emptying a full Trash (or one on a slow
            // volume) can take real time. (docs/features/FILE_OPS.md)
            let task_id = process.tasks.borrow_mut().begin(
                crate::tasks::TaskKind::FileOp,
                tr!("Emptying Trash"),
                false,
            );
            // Progress flows back while the worker deletes: the status bar
            // names how much is gone, and any tab showing the Trash reloads
            // as items disappear, so a large Trash visibly empties instead
            // of sitting unchanged until the very end.
            let (progress_tx, progress_rx) =
                async_channel::unbounded::<ferail_fs_native::trash_empty::EmptyProgress>();
            let reload_dirs = dirs.clone();
            let work = cx.background_executor().spawn(async move {
                let outcome = ferail_fs_native::trash_empty::empty_dirs(&dirs, &mut |progress| {
                    let _ = progress_tx.try_send(*progress);
                });
                drop(progress_tx);
                if let Some(db) = &put_back_db {
                    if let Ok(db) = db.lock() {
                        for dir in &dirs {
                            if let Err(error) = db.forget_put_back_under(dir) {
                                crate::log_warn!(90, "put-back cleanup failed: {error}");
                            }
                        }
                    }
                }
                (outcome, dirs)
            });
            let mut last_reload = std::time::Instant::now();
            let mut reloaded_at_done = 0usize;
            while let Ok(mut progress) = progress_rx.recv().await {
                while let Ok(newer) = progress_rx.try_recv() {
                    progress = newer;
                }
                {
                    let mut tasks = process.tasks.borrow_mut();
                    tasks.set_label(task_id, empty_trash_progress_label(&progress));
                    if progress.items_total > 0 {
                        tasks.update(
                            task_id,
                            progress.items_done as f32 / progress.items_total as f32,
                        );
                    }
                }
                if progress.items_done != reloaded_at_done
                    && last_reload.elapsed() >= std::time::Duration::from_secs(1)
                {
                    reloaded_at_done = progress.items_done;
                    last_reload = std::time::Instant::now();
                    Shell::broadcast_reload_for_process(&process, reload_dirs.clone(), cx);
                }
                let _ = win.update(cx, |_, window, _| window.refresh());
            }
            let (outcome, dirs) = work.await;
            let deleted = outcome.items_deleted;
            let freed = outcome.progress.bytes_freed;
            let unreadable = unreadable || !outcome.unreadable.is_empty();
            let failures = outcome.failures;
            match failures.first() {
                Some(f) => process
                    .tasks
                    .borrow_mut()
                    .end_failed(task_id, f.to_string()),
                None => process.tasks.borrow_mut().end(task_id),
            }
            // Trash contents changed under any tab browsing it.
            Shell::broadcast_reload_for_process(&process, dirs, cx);
            let _ = win.update(cx, move |_, window, cx| {
                if failures.is_empty() {
                    if deleted == 0 && unreadable {
                        window.push_notice(
                            Notification::error(tr!(
                                "Couldn't read the Trash (permission denied). Grant Ferail \
                                 Files & Folders access and try again."
                            )),
                            cx,
                        );
                    } else {
                        window.push_notice(
                            Notification::success(trn!(
                                "Emptied Trash: {n} item deleted, {size} freed",
                                "Emptied Trash: {n} items deleted, {size} freed",
                                deleted,
                                size = crate::status_bar::humanize_bytes(freed)
                            )),
                            cx,
                        );
                    }
                    return;
                }
                // Partial result through the same structured report the
                // copy/move path uses. Root-owned trash items can be
                // finished as admin; when nothing is recoverable this
                // falls back to the plain expandable/copyable toast.
                let summary = crate::shell::file_op_failure_report(
                    &tr!("Empty Trash"),
                    deleted,
                    0,
                    &failures,
                );
                let detail = failures
                    .iter()
                    .map(|f| f.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                let failed_perm: Vec<PathBuf> = failures
                    .iter()
                    .filter(|f| f.kind.is_elevation_recoverable())
                    .map(|f| f.path.clone())
                    .collect();
                let retry = crate::shell::TrashRetry {
                    shell: this,
                    sources: failed_perm,
                    delete: true,
                };
                window.push_notice(
                    crate::shell::trash_failure_notification(
                        summary.clone(),
                        format!("{summary}\n\n{detail}"),
                        retry,
                    ),
                    cx,
                );
            });
        })
        .detach();
    }

    /// Run `work` immediately when fanning out to `count` artifacts is
    /// small; otherwise pop a confirmation and run it only if the user
    /// proceeds. `work` re-enters the live Shell / Window / Context on
    /// confirm. Used to guard commands that each spawn a separate
    /// foreground artifact (a tab, a Get Info window, an app launch, a
    /// Finder reveal) so a stray 200-row selection asks first instead of
    /// opening 200 things. Batch commands that collapse to one operation
    /// (Compress, Move to Trash, Tags) never route through here.
    /// (docs/features/CONTEXT_MENU.md)
    // The fan-out confirmation dialog genuinely needs each of these inputs.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn confirm_fanout(
        &mut self,
        count: usize,
        title: impl Into<SharedString>,
        body: String,
        ok_label: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        /// At or above this many fan-out artifacts, confirm first.
        const FANOUT_CONFIRM_THRESHOLD: usize = 10;
        if count < FANOUT_CONFIRM_THRESHOLD {
            work(self, window, cx);
            return;
        }
        let title = title.into();
        let ok_label = ok_label.into();
        let (go_tx, go_rx) = async_channel::bounded::<bool>(1);
        let win = window.window_handle();
        window.open_modal(cx, move |dialog, _window, _cx| {
            let tx_go = go_tx.clone();
            let tx_cancel = go_tx.clone();
            let body = body.clone();
            dialog
                .title(title.clone())
                .child({
                    use crate::text::TextScale as _;
                    div().text_scale_sm().child(body)
                })
                .child(
                    h_flex().pt_2().child(
                        Button::new("confirm-fanout-go")
                            .label(ok_label.clone())
                            .small()
                            .on_click(move |_, window, cx| {
                                let _ = tx_go.try_send(true);
                                window.close_dialog(cx);
                            }),
                    ),
                )
                .on_cancel(move |_, _, _| {
                    let _ = tx_cancel.try_send(false);
                    true
                })
        });
        let weak = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            if !matches!(go_rx.recv().await, Ok(true)) {
                return;
            }
            let _ = win.update(cx, |_, window, cx| {
                if let Some(shell) = weak.upgrade() {
                    shell.update(cx, |shell, cx| work(shell, window, cx));
                }
            });
        })
        .detach();
    }

    pub fn trigger_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_rename_selected(&RenameSelected, window, cx);
    }

    pub fn trigger_bulk_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_bulk_rename_selected(&BulkRenameSelected, window, cx);
    }

    pub fn trigger_open_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_open_archive(&OpenAsArchive, window, cx);
    }

    pub fn trigger_new_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_new_archive(&NewArchive, window, cx);
    }

    pub fn trigger_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.on_new_folder(&NewFolder, window, cx);
    }

    pub(super) fn on_new_folder(
        &mut self,
        _: &NewFolder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("New Folder");
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        let parent = self.active_tab().current_dir.clone();
        // Same focus/select-on-open modal the rename surfaces use. We
        // start with an empty field (the "Untitled folder" placeholder
        // is just a hint) so an empty submit is a no-op, matching the
        // old behavior, and a typed name creates the folder.
        self.open_text_prompt(
            tr!("New Folder"),
            tr!("Untitled folder"),
            String::new(),
            move |this, name, window, cx| {
                // A typed `/` is the Finder-displayed slash → store a `:` on
                // disk (macOS). Also keeps the name a single leaf, so New
                // Folder never silently descends into an existing subdir.
                let disk = match ferail_fs_native::paths::display_to_os(&name) {
                    Ok(name) => name,
                    Err(error) => {
                        window.push_notice(
                            crate::overlay::Notification::error(error),
                            cx,
                        );
                        return;
                    }
                };
                #[cfg(target_os = "aros")]
                let path = match ferail_fs_native::rename::child_native_path(&parent, &disk) {
                    Ok(path) => path,
                    Err(error) => {
                        window.push_notice(
                            crate::overlay::Notification::error(error.to_string()),
                            cx,
                        );
                        return;
                    }
                };
                #[cfg(not(target_os = "aros"))]
                let path = parent.join(&disk);
                let cur = parent.clone();
                let op_path = path.clone();
                let undo_path = path.clone();
                this.spawn_file_op(
                    cur,
                    move || {
                        std::fs::create_dir(&op_path).map_err(|e| e.to_string())?;
                        Ok(vec![op_path])
                    },
                    ferail_core::msgid!("New folder"),
                    None,
                    FileOpSuccessToast::None,
                    FileOpUndo::DeleteFolder(undo_path),
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    /// Shared single-line text-naming modal used by every naming
    /// surface (file/folder rename and favorite-shortcut rename in
    /// `shell.rs`, plus new-folder above). Pre-fills `initial`, then
    /// (once the dialog has mounted) focuses the field and selects its
    /// text so the name is ready to overtype. `on_commit` runs with the
    /// trimmed new name when the user confirms, and is skipped when the
    /// name is empty or unchanged from `initial`.
    ///
    /// One gpui modal for every naming prompt keeps the surface
    /// consistent and is cross-platform: there is no native text-prompt
    /// on Windows, so routing every prompt through here (instead of a
    /// per-platform native path) is what makes these flows work there.
    pub(crate) fn open_text_prompt(
        &mut self,
        title: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        initial: String,
        on_commit: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_named_prompt(title, placeholder, initial, true, on_commit, window, cx);
    }

    /// Backing implementation of [`Self::open_text_prompt`] with an explicit
    /// `validate_as_filename` flag. File/folder naming surfaces pass `true` so
    /// a typed name that the OS would reject or silently mangle (Windows
    /// reserved names/chars, trailing dot/space) is caught up front and the
    /// dialog stays open with an explanation. Surfaces that name something
    /// *other* than a file, the favorite-shortcut label, pass `false`.
    #[allow(clippy::too_many_arguments)] // one prompt builder, many knobs by design
    pub(crate) fn open_named_prompt(
        &mut self,
        title: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        initial: String,
        validate_as_filename: bool,
        on_commit: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_named_prompt_with(
            title,
            placeholder,
            initial,
            validate_as_filename,
            false,
            on_commit,
            window,
            cx,
        );
    }

    /// [`Self::open_named_prompt`] with a say over the untouched value.
    /// A rename that changes nothing is a no-op, so the plain prompt
    /// drops it; a prompt that proposes a name for something new sets
    /// `accept_unchanged` so OK on the proposal commits it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_named_prompt_with(
        &mut self,
        title: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        initial: String,
        validate_as_filename: bool,
        accept_unchanged: bool,
        on_commit: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = title.into();
        let placeholder = placeholder.into();
        let original = initial.clone();
        let input_state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        input_state.update(cx, |state, cx| {
            state.set_value(initial, window, cx);
        });
        let on_commit = std::rc::Rc::new(on_commit);
        let shell = cx.entity();
        let input = input_state.clone();
        window.open_modal(cx, move |dialog, _window, _cx| {
            let input = input.clone();
            let shell = shell.clone();
            let original = original.clone();
            let on_commit = on_commit.clone();
            let title = title.clone();
            dialog.title(title).child(Input::new(&input).small()).on_ok(
                move |_, window, cx: &mut App| {
                    let new_name = input.read(cx).value().trim().to_string();
                    if new_name.is_empty() || (new_name == original && !accept_unchanged) {
                        return true;
                    }
                    // Reject names the OS would refuse or silently rewrite,
                    // keeping the dialog open (return false) so the user can
                    // correct it. Validate the on-disk form (identity on
                    // Windows; the macOS `/`↔`:` swap happens in on_commit).
                    if validate_as_filename {
                        if let Err(msg) = ferail_fs_native::paths::display_to_os(&new_name) {
                            window.push_notice(
                                crate::overlay::Notification::error(msg),
                                cx,
                            );
                            return false;
                        }
                    }
                    let on_commit = on_commit.clone();
                    shell.update(cx, move |this, cx| {
                        on_commit(this, new_name, window, cx);
                    });
                    true
                },
            )
        });
        // Focus the field and select its contents on the next frame,
        // once the dialog (and its input) are mounted in the tree,
        // doing it synchronously here wouldn't stick. SelectAll is the
        // input's own action, dispatched to the now-focused field.
        window.on_next_frame(move |window, cx| {
            input_state.read(cx).focus_handle(cx).focus(window, cx);
            window.dispatch_action(Box::new(gpui_component::input::SelectAll), cx);
        });
    }

    pub(super) fn on_rename_selected(
        &mut self,
        _: &RenameSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Rename");
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        let Some(row) = self.target_row(cx) else {
            return;
        };
        let Some(entry) = self
            .active_tab()
            .table
            .read(cx)
            .delegate()
            .entries
            .get(row)
            .cloned()
        else {
            return;
        };
        self.begin_inline_name_edit(entry, window, cx);
    }

    /// Enter Explorer/Finder-style inline rename for one row.  A repeated F2
    /// on the same target merely refocuses the persistent editor, which is the
    /// structural fix for the old stack of rename dialogs.
    fn begin_inline_name_edit(
        &mut self,
        entry: ferail_core::FileEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = crate::inline_edit::FileNameEditTarget {
            tab_id: self.active_tab().id.0,
            node_id: entry.id,
        };
        if self.inline_name_edit.is_target(&target) {
            self.inline_name_input
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
            return;
        }

        let name = entry.display_name.to_string();
        let selection_end = inline_name_selection_end(
            &name,
            matches!(entry.kind, ferail_core::EntryKind::Directory),
        );
        self.inline_name_edit.begin(target, name.clone());
        self.inline_name_input.update(cx, |state, cx| {
            state.set_value(name, window, cx);
            state.set_selected_range(0..selection_end, cx);
        });
        self.refresh_inline_name_surface(target, cx);

        // Mount first, focus on the next frame.  This is the same ordering
        // Zed uses for its project-panel filename editor; focusing an entity
        // before the virtualized row contains it does not stick on Windows.
        let input = self.inline_name_input.clone();
        window.on_next_frame(move |window, cx| {
            input.read(cx).focus_handle(cx).focus(window, cx);
        });
    }

    /// Start inline rename for an explicit visible row. Used by the delayed
    /// second-click gesture; unlike `target_row`, this does not consume a
    /// context-menu target left by an unrelated operation.
    /// Delay a click-to-rename on an already-selected row by the
    /// double-click interval.
    ///
    /// The first click of a double-click is byte-identical to a lone
    /// rename click: `click_count` is 1 for both, and only the passage of
    /// the interval tells them apart. Starting the edit immediately meant
    /// double-clicking a selected folder mounted the name editor, which
    /// then swallowed the second click, so the folder never opened
    /// (docs/features/FILE_OPS.md).
    ///
    /// Opening is the safer default, so a double-click cancels the armed
    /// rename rather than the reverse, and the fire path re-checks that the
    /// row is still the same entry in the same tab.
    pub(super) fn arm_click_rename(
        &mut self,
        row: usize,
        window: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        // macOS's default double-click interval. Erring long keeps a slow
        // double-click opening the folder instead of renaming it.
        const CLICK_RENAME_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

        self.click_rename_generation = self.click_rename_generation.wrapping_add(1);
        let generation = self.click_rename_generation;
        self.pending_click_rename = Some((row, generation));
        let tab_id = self.active_tab().id;
        let node = self.node_id_at_row(row, cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLICK_RENAME_DELAY).await;
            let ok = this.update(cx, |this: &mut Self, cx| {
                if this.pending_click_rename != Some((row, generation))
                    || this.click_rename_generation != generation
                {
                    return false;
                }
                this.pending_click_rename = None;
                // The listing can reload under a pending rename, so refuse
                // unless the row still resolves to the entry that was clicked.
                if this.active_tab().id != tab_id || this.node_id_at_row(row, cx) != node {
                    return false;
                }
                true
            });
            // Mounting the editor needs a Window: re-enter through the
            // window handle, the same shape the built-in editors use.
            if matches!(ok, Ok(true)) {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this: &mut Self, cx| {
                        this.begin_inline_name_edit_at_row(row, window, cx);
                    });
                });
            }
        })
        .detach();
    }

    /// Drop an armed click-rename: a double-click, another row gesture, or
    /// a navigation happened first.
    pub(super) fn cancel_click_rename(&mut self) {
        self.click_rename_generation = self.click_rename_generation.wrapping_add(1);
        self.pending_click_rename = None;
    }

    pub(super) fn begin_inline_name_edit_at_row(
        &mut self,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = self
            .active_tab()
            .table
            .read(cx)
            .delegate()
            .entries
            .get(row)
            .cloned();
        if let Some(entry) = entry {
            self.begin_inline_name_edit(entry, window, cx);
        }
    }

    pub(super) fn cancel_inline_name_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let target = self
            .inline_name_edit
            .snapshot()
            .map(|session| session.target);
        if !self.inline_name_edit.clear() {
            return false;
        }
        if let Some(target) = target {
            self.refresh_inline_name_surface(target, cx);
        }
        self.focus_handle.focus(window, cx);
        true
    }

    pub(super) fn validate_inline_name(&mut self, value: &str, cx: &mut Context<Self>) {
        let Some(target) = self
            .inline_name_edit
            .snapshot()
            .map(|session| session.target)
        else {
            return;
        };
        let validation = if value.trim().is_empty() {
            crate::inline_edit::InlineEditValidation::Error(tr!("A name can’t be empty."))
        } else {
            match ferail_fs_native::paths::display_to_os(value) {
                Ok(_) => crate::inline_edit::InlineEditValidation::Valid,
                Err(message) => crate::inline_edit::InlineEditValidation::Error(message.into()),
            }
        };
        self.inline_name_edit.update(&target, |session| {
            session.validation = validation;
        });
        self.refresh_inline_name_surface(target, cx);
    }

    pub(super) fn commit_inline_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.inline_name_edit.snapshot() else {
            return;
        };
        if session.phase == crate::inline_edit::InlineEditPhase::Committing {
            return;
        }
        let new_name = self.inline_name_input.read(cx).value().to_string();
        self.validate_inline_name(&new_name, cx);
        if self.inline_name_edit.snapshot().is_some_and(|session| {
            matches!(
                session.validation,
                crate::inline_edit::InlineEditValidation::Error(_)
            )
        }) {
            return;
        }
        if new_name == session.original.as_ref() {
            self.cancel_inline_name_edit(window, cx);
            return;
        }

        let Some(tab_ix) = self
            .tabs
            .iter()
            .position(|tab| tab.id.0 == session.target.tab_id)
        else {
            self.inline_name_edit.clear();
            return;
        };
        let (old_path, parent) = {
            let tab = &self.tabs[tab_ix];
            let table = tab.table.read(cx);
            let delegate = table.delegate();
            let Some(path) = delegate.path_for_entry(session.target.node_id) else {
                self.inline_name_edit.clear();
                return;
            };
            (path, tab.current_dir.clone())
        };

        let disk = match ferail_fs_native::paths::display_to_os(&new_name) {
            Ok(name) => name,
            Err(error) => {
                self.inline_name_edit.update(&session.target, |session| {
                    session.validation =
                        crate::inline_edit::InlineEditValidation::Error(error.into());
                });
                self.refresh_inline_name_surface(session.target, cx);
                return;
            }
        };
        #[cfg(target_os = "aros")]
        let new_path = match ferail_fs_native::rename::sibling_native_path(&old_path, &disk) {
            Ok(path) => path,
            Err(error) => {
                self.inline_name_edit.update(&session.target, |session| {
                    session.validation = crate::inline_edit::InlineEditValidation::Error(tr!(
                        "Rename failed: {detail}",
                        detail = error.to_string()
                    ));
                });
                self.refresh_inline_name_surface(session.target, cx);
                return;
            }
        };
        #[cfg(not(target_os = "aros"))]
        let new_path = {
            let mut path = old_path.clone();
            path.set_file_name(&disk);
            path
        };
        if new_path == old_path {
            self.cancel_inline_name_edit(window, cx);
            return;
        }

        self.inline_name_edit.update(&session.target, |session| {
            session.phase = crate::inline_edit::InlineEditPhase::Committing;
        });
        self.refresh_inline_name_surface(session.target, cx);

        let op_old_path = old_path.clone();
        let op_new_path = new_path.clone();
        let target = session.target;
        self.spawn_file_op_with_settled(
            parent,
            move || {
                let renamed =
                    ferail_fs_native::rename::rename_no_replace(&op_old_path, &op_new_path);
                renamed.map_err(|e| e.to_string())?;
                Ok(vec![op_new_path])
            },
            ferail_core::msgid!("Rename"),
            None,
            FileOpSuccessToast::None,
            FileOpUndo::Rename {
                current: new_path,
                original: old_path,
            },
            Some(Box::new(move |this, error, cx| {
                if error.is_none() {
                    if this.inline_name_edit.is_target(&target) {
                        this.inline_name_edit.clear();
                    }
                } else if let Some(error) = error {
                    this.inline_name_edit.update(&target, |session| {
                        session.phase = crate::inline_edit::InlineEditPhase::Editing;
                        session.validation = crate::inline_edit::InlineEditValidation::Error(tr!(
                            "Rename failed: {detail}",
                            detail = error
                        ));
                    });
                }
                this.refresh_inline_name_surface(target, cx);
            })),
            window,
            cx,
        );
    }

    /// Rename one entry for a Get Info window through the worker, reload,
    /// re-selection and undo path of inline rename. `settled` receives the
    /// failure, if any; a failure also raises a notice in `window`.
    pub(crate) fn rename_from_info(
        &mut self,
        old_path: PathBuf,
        new_path: PathBuf,
        settled: impl FnOnce(Option<String>, &mut App) + 'static,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Rename");
        let parent = old_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| old_path.clone());
        let (from, to) = (old_path.clone(), new_path.clone());
        self.spawn_file_op_with_settled(
            parent,
            move || {
                ferail_fs_native::rename::rename_no_replace(&from, &to)
                    .map_err(|e| e.to_string())?;
                Ok(vec![to])
            },
            ferail_core::msgid!("Rename"),
            None,
            FileOpSuccessToast::None,
            FileOpUndo::Rename {
                current: new_path,
                original: old_path,
            },
            Some(Box::new(move |_this, error, cx| settled(error, cx))),
            window,
            cx,
        );
    }

    fn refresh_inline_name_surface(
        &mut self,
        target: crate::inline_edit::FileNameEditTarget,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.iter().find(|tab| tab.id.0 == target.tab_id) {
            tab.table.update(cx, |state, cx| state.refresh(cx));
        }
        cx.notify();
    }

    /// Bulk rename over the resolved multi-selection
    /// (docs/features/BULK_RENAME.md). Snapshots the selection once
    /// (`(path, display name, mtime)` triples, model/cache-only) and
    /// opens the pattern-rule dialog over it. With fewer than two
    /// targets this degrades to inline rename (one) or a
    /// no-op (none), so palette/menu dispatch is always sensible.
    pub(super) fn on_bulk_rename_selected(
        &mut self,
        _: &BulkRenameSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Bulk Rename");
        // Peek the target count without consuming `context_row`: the
        // inline-rename fallback below resolves its own target from it.
        let count = self.resolve_targets(self.context_row, cx).len();
        if count < 2 {
            if count == 1 {
                self.on_rename_selected(&RenameSelected, window, cx);
            }
            return;
        }
        let items: Vec<(PathBuf, String, i64)> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, entry, path)| (path, entry.display_name.to_string(), entry.mtime_unix))
            .collect();
        crate::bulk_rename::open(self, items, window, cx);
    }

    pub(super) fn on_quick_look(
        &mut self,
        _: &QuickLook,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // In the Similar Images panel, Space means inspect the focused
        // candidate at full size. The viewer receives only that group's
        // snapshot, so its previous/next controls cannot wander into the
        // surrounding personal photo library.
        if self.dupe_open_focused_similar_group_viewer(window, cx) {
            return;
        }
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        // macOS pops a Quick Look HUD with the selected file's
        // content; the closest equivalent on Windows/Linux (no Quick
        // Look API) is to make sure the in-process preview pane is
        // visible, since it already shows the same content via the
        // IPreviewHandler pipeline. Toggling rather than just
        // showing matches Spacebar's "open/dismiss" Mac feel.
        #[cfg(target_os = "macos")]
        {
            // qlmanage spawn: worker, not UI thread (Prime Directive).
            cx.background_spawn(async move {
                let refs: Vec<&std::path::Path> = paths.iter().map(|p| p.as_path()).collect();
                let _ = crate::platform_shell::show_quick_look(&refs);
            })
            .detach();
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.on_toggle_preview(&TogglePreview, window, cx);
        }
        let _ = window;
    }

    pub(super) fn on_duplicate(
        &mut self,
        _: &Duplicate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let cur = self.active_tab().current_dir.clone();
        let count = paths.len();
        let task_label = if count == 1 {
            let name = paths[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("item");
            tr!("Duplicating {name}", name = crate::emphasis::name(name))
        } else {
            trn!("Duplicating {n} item", "Duplicating {n} items", count)
        };
        let success = if count == 1 {
            tr!("Duplicated item")
        } else {
            trn!("Duplicated {n} item", "Duplicated {n} items", count)
        };
        self.spawn_file_op(
            cur,
            move || {
                let mut created = Vec::new();
                for path in paths {
                    created.push(crate::platform_shell::duplicate_path(&path)?);
                }
                Ok(created)
            },
            ferail_core::msgid!("Duplicate"),
            Some(task_label.to_string()),
            FileOpSuccessToast::IfSurfaced(success.to_string()),
            FileOpUndo::RemoveCreatedResult,
            window,
            cx,
        );
    }

    pub(super) fn on_make_alias(
        &mut self,
        _: &MakeAlias,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let cur = self.active_tab().current_dir.clone();
        self.spawn_file_op(
            cur,
            move || {
                let mut created = Vec::new();
                for path in paths {
                    created.push(crate::platform_shell::make_alias(&path)?);
                }
                Ok(created)
            },
            ferail_core::msgid!("Make alias"),
            None,
            FileOpSuccessToast::None,
            FileOpUndo::None,
            window,
            cx,
        );
    }

    /// One-click Compress → a ZIP next to the selection (Finder shape).
    pub(super) fn on_compress(
        &mut self,
        _: &Compress,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compress_selection_as(ferail_archive::Format::Zip, window, cx);
    }

    pub(super) fn on_compress_targz(
        &mut self,
        _: &CompressTarGz,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compress_selection_as(ferail_archive::Format::TarGz, window, cx);
    }

    pub(super) fn on_compress_tarbz2(
        &mut self,
        _: &CompressTarBz2,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compress_selection_as(ferail_archive::Format::TarBz2, window, cx);
    }

    pub(super) fn on_compress_tarxz(
        &mut self,
        _: &CompressTarXz,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compress_selection_as(ferail_archive::Format::TarXz, window, cx);
    }

    pub(super) fn on_compress_sevenz(
        &mut self,
        _: &CompressSevenZ,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compress_selection_as(ferail_archive::Format::SevenZ, window, cx);
    }

    pub(super) fn on_compress_tar(
        &mut self,
        _: &CompressTar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compress_selection_as(ferail_archive::Format::Tar, window, cx);
    }

    /// Commit one archive workbench's staged journal. The codec writes and
    /// validates a sibling temporary zip before atomically replacing the
    /// original, so cancellation and failures leave the source untouched.
    pub(crate) fn save_archive_edits(
        &mut self,
        request: ArchiveSaveRequest,
        on_settled: Option<ArchiveOpSettled>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ArchiveSaveRequest {
            archive,
            stamp,
            plan,
            password,
        } = request;
        if plan.is_empty() {
            return;
        }
        let count = plan.change_count();
        let name = archive
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("archive").to_string());
        let reload = archive
            .parent()
            .map(|parent| parent.to_path_buf())
            .unwrap_or_else(|| self.active_tab().current_dir.clone());
        self.spawn_archive_op(
            reload,
            move |progress, cancel| {
                ferail_fs_native::commit_archive_edits(
                    &archive,
                    stamp,
                    &plan,
                    ferail_fs_native::CreateOptions {
                        level: Default::default(),
                        password: password.as_deref(),
                    },
                    progress,
                    cancel,
                )
                .map_err(|error| error.to_string())?;
                Ok(Vec::new())
            },
            tr!("Save archive"),
            tr!("Saving {archive}", archive = name).to_string(),
            FileOpSuccessToast::IfSurfaced(
                trn!(
                    "Saved {n} change to {archive}",
                    "Saved {n} changes to {archive}",
                    count,
                    archive = name
                )
                .to_string(),
            ),
            FileOpUndo::None,
            on_settled,
            window,
            cx,
        );
    }

    /// Open the New Archive dialog over the current selection.
    pub(super) fn on_new_archive(
        &mut self,
        _: &NewArchive,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sources: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        crate::archive_create::open_dialog(sources, window, cx);
    }

    /// Open the Convert Archive dialog for the first selected file.
    pub(super) fn on_convert_archive(
        &mut self,
        _: &ConvertArchive,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = self
            .action_entries_visible_order(cx)
            .into_iter()
            .find(|(_, entry, _)| !matches!(entry.kind, ferail_core::EntryKind::Directory))
            .map(|(_, _, path)| path);
        let Some(source) = source else {
            return;
        };
        crate::trail::command("Convert Archive");
        let source_format = ferail_archive::Format::from_path(&source.to_string_lossy());
        let shell = cx.entity();
        let app: &mut App = std::borrow::BorrowMut::borrow_mut(cx);
        crate::archive_convert::open_dialog(source, source_format, None, shell, window, app);
    }

    /// Run a dialog-confirmed archive conversion on the background executor.
    pub(crate) fn convert_archive_from(
        &mut self,
        request: crate::archive_convert::ArchiveConversionRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let crate::archive_convert::ArchiveConversionRequest {
            source,
            output_stem,
            target,
            level,
            input_password,
            output_password,
        } = request;
        let source_name = source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("archive").to_string());
        let target_label = target.label();
        let reload = source
            .parent()
            .map(|parent| parent.to_path_buf())
            .unwrap_or_else(|| self.active_tab().current_dir.clone());
        let task_source = source_name.clone();
        self.spawn_archive_op(
            reload,
            move |progress, cancel| {
                let outcome = ferail_fs_native::convert_archive(
                    &source,
                    &output_stem,
                    ferail_fs_native::ConvertOptions {
                        target,
                        level,
                        input_password: input_password.as_deref(),
                        output_password: output_password.as_deref(),
                    },
                    progress,
                    cancel,
                )
                .map_err(|error| match error {
                    ferail_fs_native::ArchiveError::ConversionTargetUnsupported(format) => tr!(
                        "{format} is not a supported conversion target.",
                        format = format.label()
                    )
                    .to_string(),
                    ferail_fs_native::ArchiveError::ConversionEncryptionUnsupported(format) => tr!(
                        "{format} archives cannot be password-encrypted when they are created.",
                        format = format.label()
                    )
                    .to_string(),
                    ferail_fs_native::ArchiveError::ConversionUnsafeEntries(count) => trn!(
                        "Conversion stopped because {n} archive entry could not be represented safely.",
                        "Conversion stopped because {n} archive entries could not be represented safely.",
                        count
                    )
                    .to_string(),
                    ferail_fs_native::ArchiveError::ConversionSourceChanged => tr!(
                        "The source archive changed while it was being converted. Try again."
                    )
                    .to_string(),
                    ferail_fs_native::ArchiveError::ConversionInvalidName => tr!(
                        "The converted archive name must be a single non-empty filename."
                    )
                    .to_string(),
                    ferail_fs_native::ArchiveError::PasswordRequired => {
                        tr!("The source archive requires a password.").to_string()
                    }
                    ferail_fs_native::ArchiveError::WrongPassword => {
                        tr!("The source archive password is incorrect.").to_string()
                    }
                    error => error.to_string(),
                })?;
                Ok(vec![outcome.output])
            },
            tr!("Convert archive"),
            tr!(
                "Converting {archive} to {format}",
                archive = task_source,
                format = target_label
            )
            .to_string(),
            FileOpSuccessToast::Always(
                tr!(
                    "Converted {archive} to {format}",
                    archive = source_name,
                    format = target_label
                )
                .to_string(),
            ),
            FileOpUndo::RemoveCreatedResult,
            None,
            window,
            cx,
        );
    }

    /// Create `output` from `sources` with the dialog's chosen options.
    // Every input is a distinct choice the dialog collected; bundling them
    // into a struct would only move the same fields one level down.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_archive_from(
        &mut self,
        sources: Vec<PathBuf>,
        output: PathBuf,
        format: ferail_archive::Format,
        level: ferail_archive::CompressionLevel,
        password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = sources.len();
        let name = output
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("archive").to_string());
        let reload = output
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.active_tab().current_dir.clone());
        self.spawn_archive_op(
            reload,
            move |progress, cancel| {
                let targets: Vec<&std::path::Path> =
                    sources.iter().map(|path| path.as_path()).collect();
                let opts = ferail_fs_native::CreateOptions {
                    level,
                    password: password.as_deref(),
                };
                ferail_fs_native::create_archive(format, &targets, &output, opts, progress, cancel)
                    .map_err(|e| e.to_string())?;
                Ok(vec![output])
            },
            tr!("Create archive"),
            tr!("Creating {archive}", archive = name).to_string(),
            FileOpSuccessToast::IfSurfaced(
                trn!(
                    "Created {archive} from {n} item",
                    "Created {archive} from {n} items",
                    count,
                    archive = name
                )
                .to_string(),
            ),
            FileOpUndo::RemoveCreatedResult,
            None,
            window,
            cx,
        );
    }

    /// Compress the action target set into a single `format` archive next to
    /// the first target, `<name>.<ext>` for one item, `Archive.<ext>` for
    /// many, `" 2"`-deduped on collision (Finder naming). Runs on the
    /// `create_archive` engine off-thread; this replaces the macOS `ditto`
    /// shell-out so every platform shares one code path (and gains levels /
    /// password support for free later).
    pub(super) fn compress_selection_as(
        &mut self,
        format: ferail_archive::Format,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .collect();
        if paths.is_empty() {
            return;
        }
        let cur = self.active_tab().current_dir.clone();
        let count = paths.len();
        let task_label = if count == 1 {
            let name = paths[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("item");
            tr!("Compressing {name}", name = crate::emphasis::name(name))
        } else {
            trn!("Compressing {n} item", "Compressing {n} items", count)
        };
        let success = if count == 1 {
            tr!("Created archive")
        } else {
            trn!(
                "Created archive from {n} item",
                "Created archive from {n} items",
                count
            )
        };

        /// `parent/<stem>.<ext>`, deduped with a `" 2"`, `" 3"`… suffix.
        fn pick_archive_name(
            parent: &std::path::Path,
            paths: &[PathBuf],
            format: ferail_archive::Format,
        ) -> Option<PathBuf> {
            let ext = format.canonical_extension();
            let stem = if paths.len() == 1 {
                ferail_fs_native::paths::os_file_stem(&paths[0])
                    .map(|s| ferail_fs_native::paths::os_to_display(s).into_owned())
                    .unwrap_or_else(|| "Archive".to_string())
            } else {
                "Archive".to_string()
            };
            for n in 1..=9999 {
                let name = if n == 1 {
                    format!("{stem}.{ext}")
                } else {
                    format!("{stem} {n}.{ext}")
                };
                let candidate = ferail_fs_native::paths::join_display_leaf(parent, &name).ok()?;
                if !candidate.exists() {
                    return Some(candidate);
                }
            }
            None
        }

        self.spawn_archive_op(
            cur,
            move |progress, cancel| {
                let parent = ferail_fs_native::paths::os_parent(&paths[0])
                    .ok_or_else(|| {
                        tr!("no parent directory for {path}", path = paths[0].display()).to_string()
                    })?
                    .to_path_buf();
                let output = pick_archive_name(&parent, &paths, format)
                    .ok_or_else(|| tr!("exhausted archive index range").to_string())?;
                let targets: Vec<&std::path::Path> =
                    paths.iter().map(|path| path.as_path()).collect();
                ferail_fs_native::create_archive(
                    format,
                    &targets,
                    &output,
                    ferail_fs_native::CreateOptions::default(),
                    progress,
                    cancel,
                )
                .map_err(|e| e.to_string())?;
                Ok(vec![output])
            },
            tr!("Compress"),
            task_label.to_string(),
            FileOpSuccessToast::IfSurfaced(success.to_string()),
            FileOpUndo::RemoveCreatedResult,
            None,
            window,
            cx,
        );
    }

    /// Extract Here: unpack the selected archive(s) straight into the
    /// current folder.
    pub(super) fn on_extract(&mut self, _: &Extract, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.gather_archive_targets(cx);
        let cur = self.active_tab().current_dir.clone();
        self.spawn_extract_into(paths, cur, None, ExtractMode::Here, window, cx);
    }

    /// Extract each selected archive into its own folder named after it.
    pub(super) fn on_extract_to_folders(
        &mut self,
        _: &ExtractToFolders,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.gather_archive_targets(cx);
        let cur = self.active_tab().current_dir.clone();
        self.spawn_extract_into(paths, cur, None, ExtractMode::OwnFolder, window, cx);
    }

    /// Extract To…: pick a destination folder from a native modal, then
    /// extract there. The picker is a blocking nested run-loop that must run
    /// with no `App` borrow held, so it goes inside a spawned task (mirrors
    /// `Shell::locate_favorite`); the extraction is dispatched back on the
    /// window once a folder is chosen.
    pub(super) fn on_extract_to(
        &mut self,
        _: &ExtractTo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.gather_archive_targets(cx);
        if paths.is_empty() {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let Some(dest) = pick_destination_folder(cx).await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.spawn_extract_into(paths, dest, None, ExtractMode::Smart, window, cx);
            });
        })
        .detach();
    }

    /// The archive subset of the action targets: lexical extension check, no
    /// I/O on the UI thread (Prime Directive).
    fn gather_archive_targets(&mut self, cx: &mut Context<Self>) -> Vec<PathBuf> {
        self.action_entries_visible_order(cx)
            .into_iter()
            .map(|(_, _, path)| path)
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(ferail_archive::Format::is_archive_path)
            })
            .collect()
    }

    /// Extract each archive in `paths` into `dest_parent`, off-thread. Each
    /// archive's table of contents picks a smart destination: extract in place
    /// when it has a single root folder that isn't already taken, otherwise a
    /// `" 2"`-deduped wrapper named after the archive. Encrypted archives fail
    /// with a clear message (the password flow lives in the workbench).
    /// Run an archive operation (compress / extract) on a worker with a **live
    /// progress bar and a working cancel button**.
    ///
    /// `spawn_file_op` is the right tool for ops that finish in a blink
    /// (duplicate, alias): it registers a non-cancellable task and reports only
    /// start/end. Archive work is different: a multi-gigabyte tarball can run
    /// for minutes, so this variant mirrors `spawn_transfer_op`: the worker
    /// bumps lock-free counters on `TransferProgress` while a ~10 Hz foreground
    /// sampler reads them and drives the task row (fraction, bytes, rate, ETA,
    /// current entry). The work is never slowed by drawing its own progress,
    /// and the task panel's cancel button flips the `AtomicBool` the codec
    /// checks between entries and buffers.
    ///
    /// Cancelling leaves whatever was already written in place (extraction is
    /// not transactional); the task ends quietly rather than raising an error
    /// toast, since the user asked for it.
    #[allow(clippy::too_many_arguments)]
    fn spawn_archive_op(
        &mut self,
        reload_path: PathBuf,
        op: impl FnOnce(
            &ferail_fs_native::file_ops::TransferProgress,
            &AtomicBool,
        ) -> Result<Vec<PathBuf>, String>
        + Send
        + 'static,
        failure_label: SharedString,
        task_label: String,
        success_toast: FileOpSuccessToast,
        undo: FileOpUndo,
        // Runs exactly once after success, failure, or cancellation. `true`
        // means the operation committed successfully.
        on_settled: Option<ArchiveOpSettled>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        use std::sync::atomic::Ordering as AtomicOrdering;
        use std::time::{Duration, Instant};

        let process = self.process.clone();
        let win = window.window_handle();
        let weak = cx.weak_entity();

        let cancel = Arc::new(AtomicBool::new(false));
        let prog = Arc::new(ferail_fs_native::file_ops::TransferProgress::new());
        // Set once the op returns, so the sampler stops touching a finished task.
        let done = Arc::new(AtomicBool::new(false));

        let task_id = self.process.tasks.borrow_mut().begin_with_cancel(
            crate::tasks::TaskKind::FileOp,
            task_label,
            cancel.clone(),
        );

        // Foreground sampler on its own clock (see `spawn_transfer_op` for the
        // reasoning behind the trimmed rolling-window rate).
        {
            let weak = cx.weak_entity();
            let prog = prog.clone();
            let done = done.clone();
            cx.spawn(async move |_this, cx| {
                let mut window: std::collections::VecDeque<(Instant, u64)> =
                    std::collections::VecDeque::new();
                let mut shown_rate: f64 = 0.0;
                let mut shown_eta: Option<u64> = None;
                let mut ticks: u32 = 0;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    if done.load(AtomicOrdering::Relaxed) {
                        break;
                    }
                    let bytes_done = prog.bytes_done();
                    let bytes_total = prog.bytes_total();
                    let now = Instant::now();
                    window.push_back((now, bytes_done));
                    while window
                        .front()
                        .is_some_and(|(t, _)| now.duration_since(*t).as_secs_f64() > 6.0)
                    {
                        window.pop_front();
                    }
                    ticks = ticks.wrapping_add(1);
                    if ticks.is_multiple_of(10) {
                        shown_rate = trimmed_window_rate(&window);
                        shown_eta = if shown_rate > 1.0 && bytes_total > bytes_done {
                            Some(round_eta(
                                ((bytes_total - bytes_done) as f64 / shown_rate) as u64,
                            ))
                        } else {
                            None
                        };
                    }
                    let stats = crate::tasks::TransferStats {
                        bytes_done,
                        bytes_total,
                        items_done: prog.items_done(),
                        items_total: prog.items_total(),
                        bytes_per_sec: shown_rate,
                        eta_secs: shown_eta,
                        current: prog.current().to_string(),
                    };
                    let Some(shell) = weak.upgrade() else { break };
                    shell.update(cx, |this, cx| {
                        let mut reg = this.process.tasks.borrow_mut();
                        // Formats without an up-front total (tar streams, 7z)
                        // leave `bytes_total` at 0 and stay indeterminate.
                        if bytes_total > 0 {
                            reg.update(task_id, bytes_done as f32 / bytes_total as f32);
                        }
                        reg.update_transfer(task_id, stats);
                        drop(reg);
                        cx.notify();
                    });
                }
            })
            .detach();
        }

        cx.spawn(async move |_this, cx| {
            let prog_for_op = prog.clone();
            let cancel_for_op = cancel.clone();
            let (result, snapshots, undo) = cx
                .background_executor()
                .spawn(async move {
                    let result = op(&prog_for_op, &cancel_for_op);
                    let snapshots = undo.snapshots(&result);
                    (result, snapshots, undo)
                })
                .await;
            done.store(true, AtomicOrdering::Relaxed);

            let cancelled = cancel.load(AtomicOrdering::Relaxed);
            let created = result.as_ref().ok().cloned().unwrap_or_default();
            let error = result.as_ref().err().cloned();

            let surfaced = if let Some(shell) = weak.upgrade() {
                shell.update(cx, move |this, cx| {
                    let surfaced = {
                        let mut reg = this.process.tasks.borrow_mut();
                        match (&error, cancelled) {
                            // User-requested stop: end quietly, no error toast.
                            (_, true) => {
                                reg.end(task_id);
                                false
                            }
                            (Some(message), false) => {
                                reg.end_failed(task_id, message.clone());
                                false
                            }
                            (None, false) => reg.end_and_was_surfaced(task_id),
                        }
                    };
                    if error.is_none() && !cancelled {
                        undo.push(this, snapshots);
                    }
                    if let Some(settled) = on_settled {
                        settled(error.is_none() && !cancelled, this, cx);
                    }
                    cx.notify();
                    surfaced
                })
            } else {
                false
            };

            match result {
                Ok(_) => {
                    Shell::broadcast_reload_for_process(&process, vec![reload_path], cx);
                    let confirm = match success_toast {
                        FileOpSuccessToast::None => None,
                        FileOpSuccessToast::IfSurfaced(message) => surfaced.then_some(message),
                        FileOpSuccessToast::Always(message) => Some(message),
                    };
                    if let Some(message) = confirm {
                        if !cancelled {
                            // Clicking the confirmation lands on the result:
                            // the op wrote into `created`, which may be a
                            // folder the user is not looking at. Reveal its
                            // parent with the new entries selected: the same
                            // thing "Show in Finder" does for a download.
                            let reveal = created
                                .first()
                                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                                .map(|dir| {
                                    let names: Vec<String> = created
                                        .iter()
                                        .filter_map(|p| p.file_name())
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .collect();
                                    (dir, names)
                                })
                                .filter(|(_, names)| !names.is_empty());
                            let shell_for_click = weak.clone();
                            let _ = win.update(cx, |_, window, cx| {
                                use crate::overlay::Notification;
                                let mut note = Notification::success(message);
                                if let Some((dir, names)) = reveal {
                                    note = note.on_click(move |_, window, cx| {
                                        if let Some(shell) = shell_for_click.upgrade() {
                                            let dir = dir.clone();
                                            let names = names.clone();
                                            shell.update(cx, |this, cx| {
                                                this.reveal_in_new_tab(dir, names, window, cx);
                                            });
                                        }
                                    });
                                }
                                window.push_notice(note, cx);
                            });
                        }
                    }
                }
                Err(e) => {
                    // A cancel still reloads: partial output is on disk.
                    if cancelled {
                        Shell::broadcast_reload_for_process(&process, vec![reload_path], cx);
                        return;
                    }
                    crate::log_warn!(90, "{failure_label} failed: {e}");
                    let _ = win.update(cx, |_, window, cx| {
                        window.push_notice(file_op_error_notification(&failure_label, &e), cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn spawn_extract_into(
        &mut self,
        paths: Vec<PathBuf>,
        dest_parent: PathBuf,
        password: Option<String>,
        mode: ExtractMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        let task_label = if count == 1 {
            let name = paths[0]
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archive");
            tr!("Extracting {name}", name = crate::emphasis::name(name))
        } else {
            trn!("Extracting {n} archive", "Extracting {n} archives", count)
        };
        // Named after the destination, because that is the question the
        // confirmation answers: extraction writes into the archive's folder,
        // which is often not the folder the user is looking at.
        let dest_name = dest_parent
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| dest_parent.to_string_lossy().into_owned());
        let success = if count == 1 {
            tr!("Extracted to {dest}, click to show", dest = dest_name)
        } else {
            trn!(
                "Extracted {n} archive to {dest}, click to show",
                "Extracted {n} archives to {dest}, click to show",
                count,
                dest = dest_name
            )
        };

        fn extract_one_archive(
            archive: &std::path::Path,
            parent: &std::path::Path,
            password: Option<&str>,
            mode: ExtractMode,
            progress: &ferail_fs_native::file_ops::TransferProgress,
            cancel: &AtomicBool,
        ) -> Result<Vec<PathBuf>, String> {
            let opts = ferail_fs_native::ExtractOptions {
                password,
                overwrite: false,
            };
            match mode {
                ExtractMode::Here => {
                    // Refuse before writing anything rather than half-merge
                    // into a same-named item the user already has.
                    let toc = ferail_fs_native::read_archive_toc(archive, password)
                        .map_err(|e| e.to_string())?;
                    let mut tops: Vec<&str> = toc
                        .entries
                        .iter()
                        .map(|entry| entry.top_component())
                        .filter(|top| !top.is_empty())
                        .collect();
                    tops.sort_unstable();
                    tops.dedup();
                    if let Some(taken) = tops.iter().find(|top| parent.join(top).exists()) {
                        return Err(tr!(
                            "\u{201c}{name}\u{201d} already exists here. Nothing was extracted. Extract to a folder instead.",
                            name = taken.to_string()
                        )
                        .to_string());
                    }
                    let outcome =
                        ferail_fs_native::extract_archive(archive, parent, opts, progress, cancel)
                            .map_err(|e| e.to_string())?;
                    return Ok(outcome.created);
                }
                ExtractMode::OwnFolder => {
                    let dest = unique_dir(parent, &archive_stem(archive));
                    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
                    ferail_fs_native::extract_archive(archive, &dest, opts, progress, cancel)
                        .map_err(|e| e.to_string())?;
                    return Ok(vec![dest]);
                }
                ExtractMode::Smart => {}
            }
            let toc =
                ferail_fs_native::read_archive_toc(archive, password).map_err(|e| e.to_string())?;
            let in_place_root = toc.single_root().and_then(|root| {
                let candidate = parent.join(root);
                (!candidate.exists()).then_some(candidate)
            });
            let (dest, created): (PathBuf, Vec<PathBuf>) = match in_place_root {
                Some(root_path) => (parent.to_path_buf(), vec![root_path]),
                None => {
                    let dest = unique_dir(parent, &archive_stem(archive));
                    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
                    (dest.clone(), vec![dest])
                }
            };
            ferail_fs_native::extract_archive(archive, &dest, opts, progress, cancel)
                .map_err(|e| e.to_string())?;
            Ok(created)
        }

        /// The archive filename with its format suffix removed
        /// (`photos.tar.gz` → `photos`), for naming a wrapper folder.
        fn archive_stem(archive: &std::path::Path) -> String {
            let leaf = archive
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(fmt) = ferail_archive::Format::from_path(&leaf) {
                let dot_ext = format!(".{}", fmt.canonical_extension());
                if let Some(stripped) = leaf.to_ascii_lowercase().strip_suffix(&dot_ext) {
                    return leaf[..stripped.len()].to_string();
                }
            }
            leaf
        }

        /// `parent/stem`, or `parent/stem 2`, `parent/stem 3`, … if taken.
        fn unique_dir(parent: &std::path::Path, stem: &str) -> PathBuf {
            let base = if stem.is_empty() { "Extracted" } else { stem };
            let mut candidate = parent.join(base);
            let mut n = 2;
            while candidate.exists() {
                candidate = parent.join(format!("{base} {n}"));
                n += 1;
            }
            candidate
        }

        self.spawn_archive_op(
            dest_parent.clone(),
            move |progress, cancel| {
                let mut created = Vec::new();
                for archive in &paths {
                    created.extend(extract_one_archive(
                        archive,
                        &dest_parent,
                        password.as_deref(),
                        mode,
                        progress,
                        cancel,
                    )?);
                }
                Ok(created)
            },
            tr!("Extract"),
            task_label.to_string(),
            FileOpSuccessToast::Always(success.to_string()),
            FileOpUndo::RemoveCreatedResult,
            None,
            window,
            cx,
        );
    }

    /// Add dropped files/folders to an existing archive **file**: the
    /// drag-and-drop twin of opening the archive and dropping into its
    /// workbench. Only formats whose capability row allows in-place editing
    /// (ZIP today) reach here; callers gate on
    /// [`crate::file_list::archive_accepts_drops`] and refuse the rest with
    /// visible feedback rather than silently doing nothing.
    ///
    /// Nothing is inspected on the UI thread: the worker walks the dropped
    /// sources, appends them, and reports duplicates it left alone (a repeated
    /// name would shadow the original rather than replace it).
    pub(crate) fn add_paths_to_archive(
        &mut self,
        archive: PathBuf,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        let archive_name = archive
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("archive").to_string());
        let task_label = trn!("Adding {n} item", "Adding {n} items", count);
        let success = trn!(
            "Added {n} item to {archive}",
            "Added {n} items to {archive}",
            count,
            archive = archive_name.clone()
        );
        // Reload the folder holding the archive: its size/date change.
        let reload = archive
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.active_tab().current_dir.clone());
        let archive_for_op = archive.clone();
        // Names the worker left alone because the archive already had them.
        // Read back on the UI thread once the op settles, so a partly-skipped
        // drop says so instead of a success toast implying everything landed.
        let skipped_for_op = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let skipped_for_settled = skipped_for_op.clone();
        let settle_window = window.window_handle();
        self.spawn_archive_op(
            reload,
            move |progress, cancel| {
                let refs: Vec<&std::path::Path> = paths.iter().map(|p| p.as_path()).collect();
                let opts = ferail_fs_native::CreateOptions {
                    level: ferail_archive::CompressionLevel::Normal,
                    password: None,
                };
                let outcome = ferail_fs_native::add_to_archive(
                    &archive_for_op,
                    &refs,
                    opts,
                    progress,
                    cancel,
                )
                .map_err(|e| e.to_string())?;
                if outcome.added == 0 && !outcome.skipped_existing.is_empty() {
                    return Err(tr!("Every dropped item is already in the archive").to_string());
                }
                if let Ok(mut slot) = skipped_for_op.lock() {
                    *slot = outcome.skipped_existing;
                }
                // The archive file itself is the "created result": undoing a
                // botched drop would need the pre-add bytes, which we do not
                // keep, so this op is deliberately not undoable.
                Ok(Vec::new())
            },
            tr!("Add to Archive"),
            task_label.to_string(),
            FileOpSuccessToast::Always(success.to_string()),
            FileOpUndo::None,
            Some(Box::new(move |committed, _shell, cx| {
                if !committed {
                    return;
                }
                let names = skipped_for_settled
                    .lock()
                    .map(|slot| slot.clone())
                    .unwrap_or_default();
                if names.is_empty() {
                    return;
                }
                // Some items landed and some did not: name the ones that were
                // already in the archive rather than letting the success toast
                // speak for the whole drop.
                let detail = names.join(", ");
                let message = trn!(
                    "{n} item was already in the archive and was left alone: {names}",
                    "{n} items were already in the archive and were left alone: {names}",
                    names.len(),
                    names = detail
                );
                // Deferred so it lands after the op's own success toast
                // rather than racing it.
                cx.defer(move |cx| {
                    let _ = settle_window.update(cx, |_, window, cx| {
                        window.push_notice(
                            crate::overlay::Notification::warning(
                                message.to_string(),
                            ),
                            cx,
                        );
                    });
                });
            })),
            window,
            cx,
        );
    }

    /// Members dragged out of one archive and dropped on **another archive**:
    /// add them to it. The two halves already exist: cherry-pick extraction
    /// and append, so this stages the members into a private directory beside
    /// the target, appends them by leaf name (the shape a Finder drop of the
    /// same members produces), and removes the staging directory on every
    /// path. Nothing is decoded or written on the UI thread.
    pub(crate) fn add_archive_entries_to_archive(
        &mut self,
        source_archive: PathBuf,
        entries: Vec<String>,
        password: Option<String>,
        target_archive: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        // Dropping an archive's members back onto that same archive would mean
        // reading and appending the same file at once; treat it as a cancelled
        // drag, exactly as the workbench does for its own rows.
        if source_archive == target_archive {
            return;
        }
        let count = entries.len();
        let archive_name = target_archive
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| tr!("archive").to_string());
        let task_label = trn!("Adding {n} item", "Adding {n} items", count);
        let success = trn!(
            "Added {n} item to {archive}",
            "Added {n} items to {archive}",
            count,
            archive = archive_name
        );
        let reload = target_archive
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.active_tab().current_dir.clone());
        let target_for_op = target_archive.clone();
        self.spawn_archive_op(
            reload,
            move |progress, cancel| {
                let parent = target_for_op
                    .parent()
                    .ok_or_else(|| tr!("The archive has no parent folder").to_string())?;
                let staging = {
                    let mut n = 0u32;
                    loop {
                        let candidate =
                            parent.join(format!(".ferail-add-{}-{n}", std::process::id()));
                        if !candidate.exists() {
                            break candidate;
                        }
                        n += 1;
                    }
                };
                std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
                let cleanup = |result: Result<Vec<PathBuf>, String>| {
                    let _ = std::fs::remove_dir_all(&staging);
                    result
                };

                let entry_refs: Vec<&str> = entries.iter().map(|s| s.as_str()).collect();
                let extract_opts = ferail_fs_native::ExtractOptions {
                    password: password.as_deref(),
                    overwrite: false,
                };
                if let Err(e) = ferail_fs_native::extract_archive_entries(
                    &source_archive,
                    &staging,
                    &entry_refs,
                    extract_opts,
                    progress,
                    cancel,
                ) {
                    return cleanup(Err(e.to_string()));
                }

                // Extraction keeps each member's path *inside* its source
                // archive, so collect the dragged entries themselves: a
                // member picked out of an inner folder is added by its leaf.
                let mut staged: Vec<PathBuf> = Vec::with_capacity(entries.len());
                for entry in &entries {
                    let relative = entry.trim_end_matches('/');
                    let path = match ferail_fs_native::archive::entry_os_path(&staging, relative) {
                        Ok(path) => path,
                        Err(error) => return cleanup(Err(error.to_string())),
                    };
                    if path.exists() {
                        staged.push(path);
                    }
                }
                if staged.is_empty() {
                    return cleanup(Err(
                        tr!("Nothing could be read from the archive").to_string()
                    ));
                }

                let refs: Vec<&std::path::Path> = staged.iter().map(|p| p.as_path()).collect();
                let add_opts = ferail_fs_native::CreateOptions {
                    level: ferail_archive::CompressionLevel::Normal,
                    password: None,
                };
                let outcome = match ferail_fs_native::add_to_archive(
                    &target_for_op,
                    &refs,
                    add_opts,
                    progress,
                    cancel,
                ) {
                    Ok(outcome) => outcome,
                    Err(e) => return cleanup(Err(e.to_string())),
                };
                if outcome.added == 0 && !outcome.skipped_existing.is_empty() {
                    return cleanup(Err(
                        tr!("Every dropped item is already in the archive").to_string()
                    ));
                }
                cleanup(Ok(Vec::new()))
            },
            tr!("Add to Archive"),
            task_label.to_string(),
            FileOpSuccessToast::Always(success.to_string()),
            FileOpUndo::None,
            None,
            window,
            cx,
        );
    }

    /// Cherry-pick extraction (used by the archive workbench and by dropping
    /// archive members onto a folder): write each dragged entry into
    /// `dest_parent` **by its leaf name**, exactly as a Finder drop of the
    /// same members does: `alpha.txt` lands as `dest/alpha.txt`, a dragged
    /// folder brings its subtree, and nothing is wrapped in an extra folder
    /// named after the archive. Extraction stages inside `dest_parent` first
    /// (same volume, so publishing is a rename) and an existing name is
    /// deduped `name (2)` rather than overwritten.
    ///
    /// Off-thread through `spawn_file_op`, so it gets a task row / toast /
    /// undo like every other file op.
    pub(crate) fn extract_archive_entries_into(
        &mut self,
        archive: PathBuf,
        entries: Vec<String>,
        dest_parent: PathBuf,
        password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        let count = entries.len();
        let task_label = trn!("Extracting {n} item", "Extracting {n} items", count);
        let success = match dest_parent.file_name() {
            Some(name) => trn!(
                "Extracted {n} item to {dest}, click to show",
                "Extracted {n} items to {dest}, click to show",
                count,
                dest = name.to_string_lossy()
            ),
            None => trn!(
                "Extracted {n} item, click to show",
                "Extracted {n} items, click to show",
                count
            ),
        };
        self.spawn_archive_op(
            dest_parent.clone(),
            move |progress, cancel| {
                /// First free `name`, `name (2)`, … in `dir`.
                fn unique_in(dir: &std::path::Path, name: &str) -> std::io::Result<PathBuf> {
                    let candidate = ferail_fs_native::paths::join_display_leaf(dir, name)?;
                    if !candidate.exists() {
                        return Ok(candidate);
                    }
                    let (stem, ext) = match name.rsplit_once('.') {
                        Some((s, e)) if !s.is_empty() => (s, Some(e)),
                        _ => (name, None),
                    };
                    for n in 2u32.. {
                        let alt = match ext {
                            Some(e) => ferail_fs_native::paths::join_display_leaf(
                                dir,
                                &format!("{stem} ({n}).{e}"),
                            )?,
                            None => ferail_fs_native::paths::join_display_leaf(
                                dir,
                                &format!("{stem} ({n})"),
                            )?,
                        };
                        if !alt.exists() {
                            return Ok(alt);
                        }
                    }
                    unreachable!()
                }

                // Extraction preserves each member's path *inside the
                // archive*, so it runs into a private staging directory and
                // only the dragged entries themselves are published: a
                // member picked out of `sub/` must land beside its siblings
                // in the destination, not recreate `sub/`.
                let staging = {
                    let mut n = 0u32;
                    loop {
                        let candidate =
                            dest_parent.join(format!(".ferail-extract-{}-{n}", std::process::id()));
                        if !candidate.exists() {
                            break candidate;
                        }
                        n += 1;
                    }
                };
                std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
                // Any early return past this point must not leave the
                // staging directory behind.
                let cleanup = |result: Result<Vec<PathBuf>, String>| {
                    let _ = std::fs::remove_dir_all(&staging);
                    result
                };

                let entry_refs: Vec<&str> = entries.iter().map(|s| s.as_str()).collect();
                let opts = ferail_fs_native::ExtractOptions {
                    password: password.as_deref(),
                    overwrite: false,
                };
                if let Err(e) = ferail_fs_native::extract_archive_entries(
                    &archive,
                    &staging,
                    &entry_refs,
                    opts,
                    progress,
                    cancel,
                ) {
                    return cleanup(Err(e.to_string()));
                }

                let mut created = Vec::with_capacity(entries.len());
                for entry in &entries {
                    // Archive paths are '/'-separated regardless of host.
                    let relative = entry.trim_end_matches('/');
                    let Some(leaf) = relative.rsplit('/').next().filter(|l| !l.is_empty()) else {
                        continue;
                    };
                    let staged = match ferail_fs_native::archive::entry_os_path(&staging, relative)
                    {
                        Ok(path) => path,
                        Err(error) => return cleanup(Err(error.to_string())),
                    };
                    // A member the extractor skipped (zip-slip guard, link
                    // entry, cancelled midway) simply has nothing to publish.
                    if !staged.exists() {
                        continue;
                    }
                    let target = match unique_in(&dest_parent, leaf) {
                        Ok(path) => path,
                        Err(error) => return cleanup(Err(error.to_string())),
                    };
                    let published = ferail_fs_native::rename::rename_no_replace(&staged, &target);
                    if let Err(e) = published {
                        return cleanup(Err(e.to_string()));
                    }
                    created.push(target);
                }
                cleanup(Ok(created))
            },
            tr!("Extract"),
            task_label.to_string(),
            FileOpSuccessToast::Always(success.to_string()),
            FileOpUndo::RemoveCreatedResult,
            None,
            window,
            cx,
        );
    }

    /// Strip the Mark-of-the-Web (and where-from provenance) from selected
    /// files and recursively from selected directories. The walk, xattr/ADS
    /// removal and bounded metadata-cache scrub all run on a worker.
    pub(super) fn on_clear_quarantine(
        &mut self,
        _: &ClearQuarantine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<(ferail_core::NodeId, PathBuf, bool)> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .filter(|(_, entry, _)| {
                entry.is_quarantined || matches!(entry.kind, EntryKind::Directory)
            })
            .map(|(_, entry, path)| (entry.id, path, matches!(entry.kind, EntryKind::Directory)))
            .collect();
        if targets.is_empty() {
            return;
        }
        let roots = targets.clone();
        let db = self.process.db_snapshot();
        let cancel = Arc::new(AtomicBool::new(false));
        let task_id = self.process.tasks.borrow_mut().begin_with_cancel(
            crate::tasks::TaskKind::FileOp,
            tr!("Clearing quarantine…"),
            cancel.clone(),
        );
        cx.spawn_in(window, async move |this, cx| {
            let (cleared, failures, cancelled) = cx
                .background_executor()
                .spawn(async move {
                    let mut cleared = 0_u64;
                    let mut failures: Vec<ferail_fs_native::file_ops::FileOpError> = Vec::new();
                    let mut cache_batch = Vec::with_capacity(256);
                    let mut cancelled = false;
                    for (_, path, _) in targets {
                        let summary = ferail_fs_native::clear_quarantine_tree(
                            &path,
                            &cancel,
                            |cleared_path| {
                                cache_batch.push(cleared_path.to_path_buf());
                                if cache_batch.len() >= 256 {
                                    scrub_quarantine_cache(&db, &mut cache_batch);
                                }
                            },
                        );
                        cleared = cleared.saturating_add(summary.cleared);
                        cancelled |= summary.cancelled;
                        if summary.failure_count > summary.failures.len() as u64 {
                            crate::log_warn!(
                                90,
                                "clear_quarantine retained {} of {} failures",
                                summary.failures.len(),
                                summary.failure_count
                            );
                        }
                        for (failed_path, error) in summary.failures {
                            crate::log_warn!(
                                90,
                                "clear_quarantine failed for {}: {error}",
                                failed_path.display()
                            );
                            failures.push(ferail_fs_native::file_ops::FileOpError::from_io(
                                &error,
                                &failed_path,
                            ));
                        }
                        if cancelled {
                            break;
                        }
                    }
                    scrub_quarantine_cache(&db, &mut cache_batch);
                    (cleared, failures, cancelled)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.process.tasks.borrow_mut().end(task_id);
                this.apply_quarantine_cleared(&roots, cleared, &failures, cancelled, window, cx);
            });
        })
        .detach();
    }

    /// Foreground half: update every visible row beneath one of the selected
    /// roots without retaining one NodeId per descendant.
    fn apply_quarantine_cleared(
        &mut self,
        roots: &[(ferail_core::NodeId, PathBuf, bool)],
        cleared: u64,
        failures: &[ferail_fs_native::file_ops::FileOpError],
        cancelled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::overlay::Notification;
        if cleared > 0 && failures.is_empty() && !cancelled {
            for tab in &self.tabs {
                tab.table.update(cx, |state, cx| {
                    let mut touched = false;
                    let delegate = state.delegate_mut();
                    let affected: HashSet<ferail_core::NodeId> = delegate
                        .entries
                        .iter()
                        .filter_map(|entry| {
                            let path = delegate.path_for_entry(entry.id)?;
                            roots
                                .iter()
                                .any(|(_, root, recursive)| {
                                    if *recursive {
                                        path.starts_with(root)
                                    } else {
                                        path == *root
                                    }
                                })
                                .then_some(entry.id)
                        })
                        .collect();
                    let mut quarantine_cleared = 0usize;
                    for e in delegate.entries.iter_mut() {
                        if affected.contains(&e.id) {
                            if e.is_quarantined {
                                quarantine_cleared += 1;
                            }
                            e.is_quarantined = false;
                            e.quarantine = None;
                            touched = true;
                        }
                    }
                    delegate.note_quarantine_cleared(quarantine_cleared);
                    if touched {
                        state.refresh(cx);
                    }
                });
            }
            cx.notify();
            let msg = if cleared == 1 {
                tr!("Mark of the Web cleared")
            } else {
                trn!(
                    "Mark of the Web cleared from {n} file",
                    "Mark of the Web cleared from {n} files",
                    cleared
                )
            };
            window.push_notice(Notification::success(msg), cx);
        }
        // With partial failures, leave visible badges conservative until
        // Refresh re-reads them instead of claiming the entire subtree won.
        if cleared == 0 && failures.is_empty() && !cancelled {
            window.push_notice(Notification::info(tr!("No quarantine marks found")), cx);
        }
        if !failures.is_empty() {
            // Per-item failures through the same structured report the
            // copy/move path uses (Copy button + expandable detail via
            // the shared error toast).
            window.push_notice(
                super::error_notification(crate::shell::file_op_failure_report(
                    &tr!("Clear quarantine"),
                    usize::try_from(cleared).unwrap_or(usize::MAX),
                    0,
                    failures,
                )),
                cx,
            );
        }
    }
}

/// Toggle `color` over a selection with one outcome for all of it, as in
/// Finder: remove the tag when every item has it, otherwise give it to the
/// ones that lack it. Flipping each item on its own would swap the tag
/// around a mixed selection instead of applying it. Returns how many items
/// are in the wanted state and the ones that could not be changed.
/// Blocking (one xattr read per item, one write per changed item).
fn apply_tag_to_group(
    paths: &[PathBuf],
    color: ferail_core::commands::TagColor,
) -> (usize, Vec<ferail_fs_native::file_ops::FileOpError>) {
    let carrying: Vec<bool> = paths
        .iter()
        .map(|path| crate::platform_shell::read_canonical_tags(path).contains(&color))
        .collect();
    let mut done = 0usize;
    let mut failures = Vec::new();
    for (path, flip) in paths.iter().zip(tag_flips(&carrying)) {
        if !flip {
            done += 1;
            continue;
        }
        match crate::platform_shell::toggle_tag(path, color) {
            Ok(()) => done += 1,
            // Stringly-typed platform error: classify it so the report
            // shares the one advice table.
            Err(e) => failures.push(ferail_fs_native::file_ops::FileOpError::other(
                path,
                super::classify_error_text(&e),
                e,
            )),
        }
    }
    (done, failures)
}

/// Which items of a selection must have a tag flipped so that the whole
/// selection ends in one state: `carrying[i]` says whether item `i` has the
/// tag now. All carrying it means remove from all; otherwise add it to
/// those without.
fn tag_flips(carrying: &[bool]) -> Vec<bool> {
    let remove = !carrying.is_empty() && carrying.iter().all(|has| *has);
    carrying.iter().map(|has| *has == remove).collect()
}

/// The running-phase task label for a transfer, "Moving *D4Mac* to
/// *Backup*…", as a whole translated sentence per mode, so word order is
/// the translator's call. `what` is the already-built noun (a name marked
/// with [`crate::emphasis::name`] or "{n} items"); `dest` is marked too.
fn transfer_running_label(mode: TransferMode, what: &str, dest: &str) -> SharedString {
    match mode {
        TransferMode::Copy => tr!(
            "Copying {what} to {dest}\u{2026}",
            what = what,
            dest = dest
        ),
        TransferMode::Move => tr!(
            "Moving {what} to {dest}\u{2026}",
            what = what,
            dest = dest
        ),
        TransferMode::Auto => tr!(
            "Transferring {what} to {dest}\u{2026}",
            what = what,
            dest = dest
        ),
    }
}

/// The task label while "Verify copies" reads finished copies back.
fn transfer_verifying_label(what: &str) -> SharedString {
    tr!("Verifying {what}\u{2026}", what = what)
}

/// The planning-phase task label ("Copying, preparing (N items)…").
fn transfer_preparing_label(mode: TransferMode, planned: u64) -> SharedString {
    match mode {
        TransferMode::Copy => trn!(
            "Copying: preparing ({n} item)\u{2026}",
            "Copying: preparing ({n} items)\u{2026}",
            planned
        ),
        TransferMode::Move => trn!(
            "Moving: preparing ({n} item)\u{2026}",
            "Moving: preparing ({n} items)\u{2026}",
            planned
        ),
        TransferMode::Auto => trn!(
            "Transferring: preparing ({n} item)\u{2026}",
            "Transferring: preparing ({n} items)\u{2026}",
            planned
        ),
    }
}

/// "Copying failed: <engine detail>": the sentence is ours, the detail is
/// the backend's (kept English by design, see LOCALIZATION.md).
fn transfer_failed_message(mode: TransferMode, detail: &str) -> String {
    match mode {
        TransferMode::Copy => tr!("Copying failed: {detail}", detail = detail),
        TransferMode::Move => tr!("Moving failed: {detail}", detail = detail),
        TransferMode::Auto => tr!("Transferring failed: {detail}", detail = detail),
    }
    .to_string()
}

/// Windowed throughput for the transfer sampler: the mean of the
/// window's per-sample instantaneous rates with the top and bottom 20%
/// trimmed away. The trim is what keeps the displayed number level:
/// an instant-clone jump (gigabytes landing in one tick) or a stalled
/// tick (0 B/s while a drive seeks) lands in the discarded extremes
/// instead of dragging the mean around. 0.0 while there aren't enough
/// samples to say anything (the UI shows no rate while ramping).
fn trimmed_window_rate(samples: &std::collections::VecDeque<(std::time::Instant, u64)>) -> f64 {
    let mut rates: Vec<f64> = Vec::with_capacity(samples.len());
    let mut prev: Option<&(std::time::Instant, u64)> = None;
    for s in samples {
        if let Some(p) = prev {
            let dt = s.0.duration_since(p.0).as_secs_f64();
            if dt > 0.0 {
                rates.push(s.1.saturating_sub(p.1) as f64 / dt);
            }
        }
        prev = Some(s);
    }
    if rates.is_empty() {
        return 0.0;
    }
    rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let trim = rates.len() / 5;
    let kept = &rates[trim..rates.len() - trim];
    kept.iter().sum::<f64>() / kept.len() as f64
}

/// Round an ETA up to a coarser step the larger it is, so the countdown
/// ticks calmly ("~51m" → "~50m") instead of flickering through every
/// second ("~51m 21s" → "~51m 4s" → "~52m 40s"). Rounds *up*: an ETA
/// that overshoots slightly reads better than one that hits zero while
/// the transfer is still running.
fn round_eta(secs: u64) -> u64 {
    let step = if secs >= 600 {
        60
    } else if secs >= 120 {
        10
    } else if secs >= 30 {
        5
    } else {
        1
    };
    secs.div_ceil(step) * step
}

/// Ask the user for a destination folder, off the UI thread.
///
/// Uses **gpui's** path prompt rather than `platform_shell::pick_folder`,
/// which is a `None` stub outside macOS/Windows, on AROS that made
/// "Extract To…" silently do nothing, which is precisely the platform where
/// it matters most: the archive's own folder is frequently on a read-only
/// volume (`MacRO:`) or a full one, so extracting in place cannot work and
/// choosing a destination is the only way through.
///
/// gpui implements this per backend (NSOpenPanel on macOS, an asl.library
/// requester on AROS), so one call covers every target.
pub(crate) async fn pick_destination_folder(
    cx: &mut gpui::AsyncWindowContext,
) -> Option<std::path::PathBuf> {
    let rx = cx
        .update(|_, cx| {
            cx.prompt_for_paths(gpui::PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some(tr!("Extract to")),
            })
        })
        .ok()?;
    // Outer: the channel (dismissed without answering). Middle: the platform
    // reporting failure. Inner: the user cancelling.
    rx.await
        .ok()?
        .ok()?
        .and_then(|paths| paths.into_iter().next())
}

/// Status-bar label while the Trash empties: how much is gone so far. The
/// top-level item count drives the progress fraction separately, since one
/// huge folder can be most of the work.
fn empty_trash_progress_label(progress: &ferail_fs_native::trash_empty::EmptyProgress) -> String {
    tr!(
        "Emptying Trash: {entries} deleted, {size} freed",
        entries = ferail_core::counts::format_count(progress.entries_deleted),
        size = crate::status_bar::humanize_bytes(progress.bytes_freed)
    )
    .to_string()
}

#[cfg(test)]
mod transfer_rate_tests {
    /// A tag click leaves the whole selection in one state.
    #[test]
    fn a_tag_is_applied_to_a_mixed_selection_and_removed_from_a_uniform_one() {
        use super::tag_flips;
        // Mixed: only the items without the tag change, so all end with it.
        assert_eq!(tag_flips(&[true, false, false]), vec![false, true, true]);
        // None carry it: all gain it.
        assert_eq!(tag_flips(&[false, false]), vec![true, true]);
        // All carry it: all lose it.
        assert_eq!(tag_flips(&[true, true]), vec![true, true]);
        assert!(tag_flips(&[]).is_empty());
    }

    /// The same rule against the real Finder tags of real files.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_tag_click_gives_real_files_one_state() {
        use ferail_core::commands::TagColor::{Green, Red};
        let dir = std::env::temp_dir().join(format!("ferail-tags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths: Vec<std::path::PathBuf> = ["a", "b", "c"].iter().map(|n| dir.join(n)).collect();
        for path in &paths {
            std::fs::write(path, b"x").unwrap();
        }
        let tags = |path: &std::path::Path| crate::platform_shell::read_canonical_tags(path);
        // `a` starts red and green; the others have nothing.
        crate::platform_shell::toggle_tag(&paths[0], Red).unwrap();
        crate::platform_shell::toggle_tag(&paths[0], Green).unwrap();

        // Mixed selection: red goes to all, and `a` keeps it and its green.
        let (done, failures) = super::apply_tag_to_group(&paths, Red);
        assert_eq!((done, failures.len()), (3, 0));
        assert!(paths.iter().all(|p| tags(p).contains(&Red)));
        assert!(tags(&paths[0]).contains(&Green));
        assert!(!tags(&paths[1]).contains(&Green));

        // Uniform selection: red leaves all, green stays where it was.
        let (done, failures) = super::apply_tag_to_group(&paths, Red);
        assert_eq!((done, failures.len()), (3, 0));
        assert!(paths.iter().all(|p| !tags(p).contains(&Red)));
        assert!(tags(&paths[0]).contains(&Green));
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::{round_eta, trimmed_window_rate};
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    /// Build a sample window from per-tick byte deltas, 100ms apart.
    fn window_of(deltas: &[u64]) -> VecDeque<(Instant, u64)> {
        let start = Instant::now() - Duration::from_secs(60);
        let mut out = VecDeque::new();
        let mut total = 0u64;
        out.push_back((start, 0));
        for (i, d) in deltas.iter().enumerate() {
            total += d;
            out.push_back((start + Duration::from_millis(100 * (i as u64 + 1)), total));
        }
        out
    }

    #[test]
    fn steady_stream_reports_its_rate() {
        // 5 MB per 100ms tick = 50 MB/s.
        let w = window_of(&[5_000_000; 20]);
        let r = trimmed_window_rate(&w);
        assert!((r - 50_000_000.0).abs() < 1_000.0, "rate was {r}");
    }

    #[test]
    fn one_tick_spike_is_trimmed_out() {
        // A steady 50 MB/s stream with one 5 GB instant-clone tick:
        // the spike must not drag the mean up.
        let mut deltas = [5_000_000u64; 20];
        deltas[10] = 5_000_000_000;
        let r = trimmed_window_rate(&window_of(&deltas));
        assert!((r - 50_000_000.0).abs() < 1_000.0, "rate was {r}");
    }

    #[test]
    fn one_tick_stall_is_trimmed_out() {
        let mut deltas = [5_000_000u64; 20];
        deltas[7] = 0;
        let r = trimmed_window_rate(&window_of(&deltas));
        assert!((r - 50_000_000.0).abs() < 1_000.0, "rate was {r}");
    }

    #[test]
    fn empty_and_single_sample_are_zero() {
        assert_eq!(trimmed_window_rate(&VecDeque::new()), 0.0);
        let one: VecDeque<_> = [(Instant::now(), 42u64)].into_iter().collect();
        assert_eq!(trimmed_window_rate(&one), 0.0);
    }

    #[test]
    fn eta_rounds_up_on_a_size_matched_step() {
        assert_eq!(round_eta(7), 7); // <30s: exact
        assert_eq!(round_eta(31), 35); // 5s steps
        assert_eq!(round_eta(121), 130); // 10s steps
        assert_eq!(round_eta(3_081), 3_120); // whole minutes
        assert_eq!(round_eta(3_120), 3_120); // already on a step
    }
}

#[cfg(test)]
mod inline_name_tests {
    use super::inline_name_selection_end;

    #[test]
    fn files_select_the_stem_and_directories_select_everything() {
        assert_eq!(inline_name_selection_end("report.final.pdf", false), 12);
        assert_eq!(inline_name_selection_end("report.final.pdf", true), 16);
        assert_eq!(inline_name_selection_end("README", false), 6);
    }

    #[test]
    fn dotfiles_and_unicode_produce_utf8_byte_ranges() {
        assert_eq!(inline_name_selection_end(".gitignore", false), 10);
        assert_eq!(inline_name_selection_end("café.txt", false), "café".len());
    }
}

/// The first image on the clipboard, if any. A pasteboard read: action
/// handlers only, never render.
fn clipboard_image(cx: &App) -> Option<gpui::Image> {
    cx.read_from_clipboard()?
        .into_entries()
        .find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image),
            _ => None,
        })
}

/// The bytes and extension to write for a clipboard image. Formats people
/// open everywhere are kept byte for byte; TIFF and BMP become PNG.
fn clipboard_image_file(image: gpui::Image) -> Result<(Vec<u8>, &'static str), String> {
    use gpui::ImageFormat as F;
    let keep = |ext| Ok((image.bytes.clone(), ext));
    match image.format {
        F::Png => keep("png"),
        F::Jpeg => keep("jpg"),
        F::Gif => keep("gif"),
        F::Webp => keep("webp"),
        F::Svg => keep("svg"),
        F::Ico => keep("ico"),
        F::Tiff | F::Bmp | F::Pnm => {
            let decoded = crate::video_poster::decode_stream(std::io::Cursor::new(&image.bytes))
                .ok_or_else(|| "Unsupported or oversized image".to_owned())?;
            let mut png = Vec::new();
            decoded
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .map_err(|e| e.to_string())?;
            Ok((png, "png"))
        }
    }
}

/// Where an extraction puts each archive's members.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtractMode {
    /// Straight into the destination folder, no folder named after the
    /// archive. Refuses when a top-level member name is already taken.
    Here,
    /// Always into a new folder named after the archive (deduped with
    /// `" 2"`, `" 3"`, ...), one per archive.
    OwnFolder,
    /// In place when the archive has a single, untaken root folder;
    /// otherwise like [`ExtractMode::OwnFolder`].
    Smart,
}
