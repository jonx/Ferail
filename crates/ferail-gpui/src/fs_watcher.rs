//! Thin wrapper around `notify` that bridges OS file-system events
//! to GPUI's foreground executor, and keeps every blocking watcher
//! call off the UI thread.
//!
//! Two thread boundaries live here:
//!
//! 1. **Events in.** `notify` runs the watcher on its own platform
//!    thread and calls our handler closure from there: we cannot
//!    mutate GPUI state directly from that thread. The handler pushes
//!    events onto an `std::sync::mpsc` channel, and a
//!    foreground-executor task polls the receiver on a short timer.
//!    When the poll sees a pending event it asks the Shell to reload,
//!    which runs on the UI thread (the only place that can mutate
//!    `Entity<TableState>`).
//!
//! 2. **Commands out.** Registering a watch is NOT cheap:
//!    `notify`'s FSEvents backend calls `path.canonicalize()` and
//!    `path.exists()` inside `Watcher::watch()`: real filesystem
//!    syscalls that block until a spun-down external drive or cold
//!    network mount answers (seconds). Calling that from a navigation
//!    handler froze the whole UI before enumeration even started:
//!    a Prime Directive violation. So the `notify::Watcher` object
//!    lives on a dedicated `fs-watcher` worker thread; the UI-side
//!    [`FsWatcher`] handle just sends [`WatchCmd`]s over a channel
//!    and returns immediately.
//!
//! Poll interval: 250 ms. Short enough that external changes feel
//! immediate, long enough that idle CPU stays near zero.

use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
const MAX_EVENTS: usize = 256;
const MAX_PATHS: usize = 64;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use anyhow::Result;
use notify::{Event, EventKind, RecursiveMode, Watcher};

/// Watch-set mutations shipped to the worker thread. Everything that
/// touches the underlying `notify::Watcher` goes through one of these.
enum WatchCmd {
    /// Register a non-recursive watch on a directory (idempotent).
    Watch(PathBuf),
    /// Drop every watch not in the given keep-set.
    Retain(HashSet<PathBuf>),
}

/// UI-side handle: the event receiver plus the command channel into
/// the worker thread that owns the real `notify::Watcher`. Dropping it
/// closes the command channel, which ends the worker and stops the
/// watch.
pub struct FsWatcher {
    commands: Sender<WatchCmd>,
    receiver: Receiver<Event>,
    overflow: Arc<AtomicBool>,
    /// UI-side mirror of the *requested* watch roots. Used only to
    /// match incoming event paths to roots in
    /// [`Self::drain_reload_relevant_paths`]; the worker keeps the
    /// authoritative set (a requested watch may have failed, then no
    /// events arrive for it and the mirror entry is inert).
    watched: HashSet<PathBuf>,
}

impl FsWatcher {
    pub fn new() -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(MAX_EVENTS);
        let overflow = Arc::new(AtomicBool::new(false));
        let handler = {
            let lost = overflow.clone();
            move |res: notify::Result<Event>| {
                let Ok(ev) = res else {
                    lost.store(true, Ordering::Release);
                    return;
                };
                if ev.need_rescan()
                    || ev.paths.is_empty()
                    || ev.paths.len() > MAX_PATHS
                    || (!matches!(ev.kind, EventKind::Access(_)) && tx.try_send(ev).is_err())
                {
                    lost.store(true, Ordering::Release);
                }
            }
        };
        // AROS: a volume whose handler has no DOS notification (FAT, CD)
        // is polled by a second watcher, created on first need.
        #[cfg(target_os = "aros")]
        let fallback_handler = handler.clone();
        // Constructing the watcher itself does no path I/O: it just
        // spins up the FSEvents/inotify/DOS notification machinery, so
        // it's safe here; only `watch`/`unwatch` calls must stay on the
        // worker.
        let mut watcher = notify::recommended_watcher(handler)?;

        let (cmd_tx, cmd_rx) = channel::<WatchCmd>();
        std::thread::Builder::new()
            .name("fs-watcher".into())
            .spawn(move || {
                // Authoritative watch set: only successful registrations
                // enter it, so a failed watch (unmounted volume, vanished
                // dir) is retried the next time a navigation requests it.
                let mut watched: HashSet<PathBuf> = HashSet::new();
                #[cfg(target_os = "aros")]
                let mut fallback = PollFallback::new(fallback_handler);
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        WatchCmd::Watch(path) => {
                            if watched.contains(&path) {
                                continue;
                            }
                            // One worker serves every watch, and
                            // `watch()` stats the path: a directory on a
                            // volume that has stopped answering would
                            // block it for good and end live updates
                            // everywhere. Probe it under a deadline first;
                            // one that does not answer is skipped, and
                            // retried on the next request.
                            let probe_path = path.clone();
                            let answered = ferail_fs_native::deadline::run(
                                ("watch-probe", path.clone()),
                                WATCH_PROBE_TIMEOUT,
                                move || probe_path.is_dir(),
                            );
                            if answered != Some(true) {
                                continue;
                            }
                            // This worker thread is the one sanctioned
                            // home of the raw notify calls the lint bans.
                            #[allow(clippy::disallowed_methods)]
                            let result = watcher.watch(&path, RecursiveMode::NonRecursive);
                            #[cfg(target_os = "aros")]
                            let result = result.or_else(|error| fallback.watch(&path, error));
                            if result.is_ok() {
                                watched.insert(path);
                            }
                        }
                        WatchCmd::Retain(keep) => {
                            let stale: Vec<PathBuf> = watched
                                .iter()
                                .filter(|p| !keep.contains(*p))
                                .cloned()
                                .collect();
                            for path in stale {
                                // Sanctioned: worker thread (see above).
                                #[allow(clippy::disallowed_methods)]
                                let _ = watcher.unwatch(&path);
                                #[cfg(target_os = "aros")]
                                fallback.unwatch(&path);
                                watched.remove(&path);
                            }
                        }
                    }
                }
                // Command sender dropped (FsWatcher gone): fall out of
                // the loop, dropping the watcher and every OS watch.
            })?;

        Ok(Self {
            commands: cmd_tx,
            receiver: rx,
            overflow,
            watched: HashSet::new(),
        })
    }

    /// Request a watch on `path`. Non-recursive: each visible
    /// tab/window directory registers itself explicitly, and reload
    /// fan-out decides which views need refreshing. Returns
    /// immediately: the actual (possibly blocking) OS registration
    /// happens on the worker thread; failures there are non-fatal (the
    /// user just loses live updates for that directory) and retried on
    /// the next request.
    pub fn watch(&mut self, path: &Path) {
        self.watched.insert(path.to_path_buf());
        let _ = self.commands.send(WatchCmd::Watch(path.to_path_buf()));
    }

    /// Retain only the directories some live tab still shows, releasing
    /// every other OS watch. Without this the watch set was add-only:
    /// every directory ever visited stayed FSEvents/inotify-watched for
    /// the whole session (Linux walks into `max_user_watches`, after
    /// which *new* watches silently fail and live-update stops).
    /// Callers pass the union of every window's tab directories after
    /// navigation/close events. The unwatch syscalls run on the worker.
    pub fn retain_watched(&mut self, keep: &HashSet<PathBuf>) {
        self.watched.retain(|p| keep.contains(p));
        let _ = self.commands.send(WatchCmd::Retain(keep.clone()));
    }

    /// Drain any pending events and return the watched directory roots
    /// affected by relevant mutations. Filters out access-only events
    /// (Open / ReadAccess) since they don't change the listing.
    pub fn drain_reload_relevant_paths(&self) -> Vec<PathBuf> {
        let mut relevant = HashSet::new();
        let all = self.overflow.swap(false, Ordering::AcqRel);
        for ev in self.receiver.try_iter().take(MAX_EVENTS) {
            if all {
                continue;
            }
            for changed in &ev.paths {
                for candidate in [Some(changed.as_path()), changed.parent()]
                    .into_iter()
                    .flatten()
                {
                    if self.watched.contains(candidate) && !relevant.contains(candidate) {
                        relevant.insert(candidate.to_owned());
                    }
                }
            }
        }
        if all {
            return self.watched.iter().cloned().collect();
        }
        relevant.into_iter().collect()
    }
}

/// AROS: the poll watcher for the directories DOS notification refuses.
///
/// notify's AROS backend watches through `StartNotify()`; a handler
/// without notification support (FAT, CD-ROM) or a spent request budget
/// fails the watch. Such a directory is polled every [`FALLBACK_POLL`]
/// instead, as every directory was before the backend existed.
#[cfg(target_os = "aros")]
struct PollFallback<H> {
    handler: Option<H>,
    watcher: Option<notify::PollWatcher>,
    polled: HashSet<PathBuf>,
}

#[cfg(target_os = "aros")]
const FALLBACK_POLL: Duration = Duration::from_secs(5);

#[cfg(target_os = "aros")]
impl<H: notify::EventHandler> PollFallback<H> {
    fn new(handler: H) -> Self {
        Self { handler: Some(handler), watcher: None, polled: HashSet::new() }
    }

    /// Polls `path`; `refused` is the native watcher's error. A path
    /// that does not exist (any more) is not polled either.
    fn watch(&mut self, path: &Path, refused: notify::Error) -> notify::Result<()> {
        if matches!(refused.kind, notify::ErrorKind::PathNotFound) {
            return Err(refused);
        }
        if self.watcher.is_none() {
            let Some(handler) = self.handler.take() else {
                return Err(refused);
            };
            let config = notify::Config::default().with_poll_interval(FALLBACK_POLL);
            self.watcher = Some(notify::PollWatcher::new(handler, config)?);
        }
        let watcher = self.watcher.as_mut().expect("created above");
        // Sanctioned: runs on the fs-watcher worker thread.
        #[allow(clippy::disallowed_methods)]
        watcher.watch(path, RecursiveMode::NonRecursive)?;
        self.polled.insert(path.to_path_buf());
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) {
        if self.polled.remove(path) {
            if let Some(watcher) = self.watcher.as_mut() {
                // Sanctioned: runs on the fs-watcher worker thread.
                #[allow(clippy::disallowed_methods)]
                let _ = watcher.unwatch(path);
            }
        }
    }
}

/// How long the watcher worker waits for a directory to answer before
/// skipping its registration.
const WATCH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Recommended poll interval for the foreground-executor polling
/// task. 250 ms gives near-immediate response without spinning.
pub const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Minimum interval between reloads of the *same* directory. The poll
/// already coalesces all events within one 250 ms window into a single
/// reload; this throttles *across* windows, so a burst: a multi-file
/// paste, a download landing, an editor's create+rename+modify save:
/// collapses into far fewer re-enumerate + prefetch passes instead of one
/// per window. Leading-edge: the first event reloads immediately; only
/// repeats inside the window are deferred, and a still-changing directory
/// keeps reloading once per window, so a real change is never dropped,
/// only rate-limited. This is throttling, not suppression: it does not
/// compare contents or skip work that would surface a change.
pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(750);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn coalesces_children_and_recovers_overflow() {
        let (tx, receiver) = channel();
        let (commands, _) = channel();
        let watcher = FsWatcher {
            commands,
            receiver,
            watched: HashSet::from(["one".into(), "two".into()]),
            overflow: Arc::new(AtomicBool::new(false)),
        };
        for _ in 0..3 {
            tx.send(Event::new(EventKind::Other).add_path("one/a".into()))
                .unwrap();
        }
        assert_eq!(
            watcher.drain_reload_relevant_paths(),
            vec![PathBuf::from("one")]
        );
        watcher.overflow.store(true, Ordering::Release);
        assert_eq!(watcher.drain_reload_relevant_paths().len(), 2);
        assert!(watcher.drain_reload_relevant_paths().is_empty());
    }
}
