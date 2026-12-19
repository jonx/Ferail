//! Remove Location Data: the Shell side of
//! `ferail_fs_native::location_data` (docs/features/LOCATION_DATA.md).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ferail_core::EntryKind;
use ferail_fs_native::location_data::{
    LocationProgress, is_location_candidate, remove_location_data_under,
};
use gpui::{Context, ParentElement as _, SharedString, Styled as _, Window, div};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Sizable as _, WindowExt as _, h_flex, v_flex};

use crate::overlay::{Notification, OverlayWindowExt as _};
use crate::text::TextScale as _;

use super::{RemoveLocationData, Shell};

/// How many failed files a run remembers by name. The count goes on.
const FAILURES_KEPT: usize = 200;

impl Shell {
    /// Remove where the selected photos were taken: JPEG and TIFF files in
    /// the selection, and every one of them below a selected folder. Asks
    /// first, because nothing brings the data back.
    pub(crate) fn on_remove_location_data(
        &mut self,
        _: &RemoveLocationData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::trail::command("Remove Location Data");
        if self.reject_platform_filesystem_command(window, cx) {
            return;
        }
        // Chosen from cached rows: a folder, or a file whose name says JPEG
        // or TIFF. Nothing here touches the disk.
        let mut photos = 0usize;
        let mut folders = 0usize;
        let mut first_name = String::new();
        let targets: Vec<PathBuf> = self
            .action_entries_visible_order(cx)
            .into_iter()
            .filter_map(|(_, entry, path)| {
                let is_folder = matches!(entry.kind, EntryKind::Directory);
                if !is_folder && !is_location_candidate(&entry.name) {
                    return None;
                }
                if is_folder {
                    folders += 1;
                } else {
                    photos += 1;
                }
                if first_name.is_empty() {
                    first_name = entry.display_name.to_string();
                }
                Some(path)
            })
            .collect();
        if targets.is_empty() {
            window.push_notice(
                Notification::info(tr!(
                    "Select JPEG or TIFF photos, or folders that contain them."
                )),
                cx,
            );
            return;
        }
        let question: SharedString = match (photos, folders) {
            (1, 0) => tr!(
                "Remove the location data from {name}?",
                name = crate::emphasis::name(&first_name)
            ),
            (_, 0) => trn!(
                "Remove the location data from {n} photo?",
                "Remove the location data from {n} photos?",
                photos
            ),
            (0, 1) => tr!(
                "Remove the location data from every photo in {name} and its subfolders?",
                name = crate::emphasis::name(&first_name)
            ),
            _ => trn!(
                "Remove the location data from {n} selected item, folders included with everything inside?",
                "Remove the location data from {n} selected items, folders included with everything inside?",
                photos + folders
            ),
        };
        let shell = cx.weak_entity();
        window.open_modal(cx, move |dialog, _window, cx| {
            use gpui_component::ActiveTheme as _;
            let muted = cx.theme().muted_foreground;
            let run = {
                let shell = shell.clone();
                let targets = targets.clone();
                move |window: &mut Window, cx: &mut gpui::App| {
                    let targets = targets.clone();
                    let _ = shell.update(cx, |shell, cx| {
                        shell.run_remove_location_data(targets, window, cx);
                    });
                }
            };
            let run_on_click = run.clone();
            dialog
                .title(tr!("Remove Location Data?"))
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_scale_sm()
                                .child(crate::emphasis::styled(&question)),
                        )
                        .child(div().text_scale_sm().text_color(muted).child(tr!(
                            "GPS coordinates and place names are erased from JPEG and TIFF \
                             files. The pictures themselves are not changed. This can\u{2019}t be undone."
                        ))),
                )
                .child(
                    // `pb_1` keeps the focus ring inside the body's clip.
                    h_flex().pt_2().pb_1().child(
                        Button::new("remove-location-go")
                            .label(tr!("Remove"))
                            .danger()
                            .small()
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                run_on_click(window, cx);
                            }),
                    ),
                )
                // Enter reaches the dialog's confirm binding, not the button.
                .on_ok(move |_, window, cx| {
                    run(window, cx);
                    true
                })
        });
        // Land focus on the Remove button once the dialog has mounted.
        window.on_next_frame(|window, _| {
            window.on_next_frame(|window, cx| window.focus_next(cx));
        });
    }

    /// The confirmed run: a cancellable task on the background executor,
    /// its progress sampled into the task label, then one summary.
    fn run_remove_location_data(
        &mut self,
        targets: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(LocationProgress::default());
        let process = self.process.clone();
        let task_id = process.tasks.borrow_mut().begin_with_cancel(
            crate::tasks::TaskKind::FileOp,
            tr!("Removing location data\u{2026}"),
            cancel.clone(),
        );
        // The folders whose listings show a changed modification date:
        // each selected folder, and the folder the selected photos are in.
        let mut reload: Vec<PathBuf> = Vec::new();
        for target in &targets {
            for dir in [Some(target.as_path()), target.parent()].into_iter().flatten() {
                if !reload.iter().any(|known| known == dir) {
                    reload.push(dir.to_path_buf());
                }
            }
        }
        let win = window.window_handle();
        let work = {
            let (cancel, progress) = (cancel.clone(), progress.clone());
            cx.background_executor().spawn(async move {
                let mut failures = Vec::new();
                remove_location_data_under(&targets, &cancel, &progress, |path, error| {
                    if failures.len() < FAILURES_KEPT {
                        failures.push(ferail_fs_native::file_ops::FileOpError {
                            kind: match &error {
                                ferail_fs_native::location_data::LocationError::Io(io) => {
                                    ferail_fs_native::file_ops::FileOpError::from_io(io, &path).kind
                                }
                                _ => ferail_fs_native::file_ops::FileOpErrorKind::Other,
                            },
                            raw: error.to_string(),
                            os_code: None,
                            path,
                        });
                    }
                });
                failures
            })
        };
        cx.spawn(async move |_this, cx| {
            // Sample the counters while the run is alive.
            let sampler = {
                let (progress, process) = (progress.clone(), process.clone());
                let done = Arc::new(AtomicBool::new(false));
                let stop = done.clone();
                let task = cx.spawn(async move |cx| {
                    while !stop.load(Ordering::Relaxed) {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(250))
                            .await;
                        let examined = progress.examined.load(Ordering::Relaxed);
                        if examined == 0 {
                            continue;
                        }
                        let label = trn!(
                            "Removing location data: {n} photo checked\u{2026}",
                            "Removing location data: {n} photos checked\u{2026}",
                            examined
                        );
                        cx.update(|_| {
                            process.tasks.borrow_mut().set_label(task_id, label.to_string());
                        });
                    }
                });
                (done, task)
            };
            let failures = work.await;
            sampler.0.store(true, Ordering::Relaxed);
            drop(sampler.1);

            let get = |counter: &std::sync::atomic::AtomicU64| counter.load(Ordering::Relaxed);
            let cleaned = get(&progress.cleaned);
            let clean_already = get(&progress.clean_already);
            let not_downloaded = get(&progress.not_downloaded);
            let failed = get(&progress.failed);
            let cancelled = cancel.load(Ordering::Relaxed);
            cx.update(|_| match failures.first() {
                Some(first) => process.tasks.borrow_mut().end_failed(task_id, first.to_string()),
                None => process.tasks.borrow_mut().end(task_id),
            });
            if cleaned > 0 {
                Shell::broadcast_reload_for_process(&process, reload, cx);
            }
            let _ = win.update(cx, move |_, window, cx| {
                // What happened to the photos that were not cleaned.
                let mut also: Vec<String> = Vec::new();
                if clean_already > 0 {
                    also.push(trn!("{n} had none", "{n} had none", clean_already).to_string());
                }
                if not_downloaded > 0 {
                    also.push(
                        trn!(
                            "{n} not downloaded, skipped",
                            "{n} not downloaded, skipped",
                            not_downloaded
                        )
                        .to_string(),
                    );
                }
                if cancelled {
                    also.push(tr!("stopped before the end").to_string());
                }
                if failed > 0 {
                    let summary = crate::shell::file_op_failure_report(
                        &tr!("Remove Location Data"),
                        cleaned as usize,
                        clean_already + not_downloaded,
                        &failures,
                    );
                    let detail = failures
                        .iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    window.push_notice(
                        crate::shell::error_notification(format!("{summary}\n\n{detail}")),
                        cx,
                    );
                    return;
                }
                let headline = if cleaned > 0 {
                    trn!(
                        "Location data removed from {n} photo",
                        "Location data removed from {n} photos",
                        cleaned
                    )
                    .to_string()
                } else if clean_already + not_downloaded > 0 {
                    tr!("No location data to remove").to_string()
                } else {
                    tr!("No JPEG or TIFF photos found").to_string()
                };
                let message = if also.is_empty() {
                    headline
                } else {
                    format!("{headline} \u{00b7} {}", also.join(" \u{00b7} "))
                };
                let note = if cleaned > 0 {
                    Notification::success(message)
                } else {
                    Notification::info(message)
                };
                window.push_notice(note, cx);
            });
        })
        .detach();
    }
}
