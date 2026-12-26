//! The preview pane's audio waveform: a small process-memory cache filled by
//! a worker, and the element that paints it (docs/features/MEDIA-TAGS.md).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ferail_fs_native::waveform::WaveBar;
use gpui::{Hsla, IntoElement, Styled as _, bounds, fill, point, px, size};

use crate::preview_queue::{Enqueue, LatestRequestQueue};
use crate::shell::Shell;

const CACHE_CAP: usize = 32;

#[derive(Clone)]
pub enum WaveformState {
    Pending,
    Ready(Arc<[WaveBar]>),
    /// Not audio, or audio this decoder does not read.
    Failed,
}

#[derive(Default)]
pub struct WaveformCache {
    entries: HashMap<PathBuf, WaveformState>,
    order: Vec<PathBuf>,
    requests: LatestRequestQueue<PathBuf>,
    /// Raised when a newer selection is queued behind the running decode.
    active_cancel: Option<Arc<AtomicBool>>,
}

impl WaveformCache {
    pub fn get(&self, path: &Path) -> Option<WaveformState> {
        self.entries.get(path).cloned()
    }

    fn insert(&mut self, path: PathBuf, state: WaveformState) {
        if !self.entries.contains_key(&path) {
            self.order.push(path.clone());
        }
        self.entries.insert(path, state);
        while self.order.len() > CACHE_CAP {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
        self.order.retain(|entry| entry != path);
    }

    fn enqueue(&mut self, path: PathBuf) -> Enqueue {
        let outcome = self.requests.enqueue(path);
        if matches!(outcome, Enqueue::Queued)
            && let Some(cancel) = &self.active_cancel
        {
            cancel.store(true, Ordering::Relaxed);
        }
        outcome
    }

    /// Record the outcome of the running decode and return the next request.
    /// A cancelled decode leaves no entry, so the file can be asked for again.
    fn complete(
        &mut self,
        path: &PathBuf,
        bars: Option<Vec<WaveBar>>,
        cancelled: bool,
    ) -> Option<PathBuf> {
        match bars {
            Some(bars) => self.insert(path.clone(), WaveformState::Ready(bars.into())),
            None if cancelled => self.remove(path),
            None => self.insert(path.clone(), WaveformState::Failed),
        }
        self.active_cancel = None;
        self.requests.complete(path)
    }

    /// Forget finished waveforms under an explicitly refreshed directory.
    pub fn invalidate_finished_under(&mut self, root: &Path) {
        self.entries.retain(|path, state| {
            !path.starts_with(root) || matches!(state, WaveformState::Pending)
        });
        let entries = &self.entries;
        self.order.retain(|path| entries.contains_key(path));
    }
}

/// Decode the waveform of `path` in the background unless it is known. Every
/// selected file comes through here: a new selection also stops the decode of
/// the previous one, and the worker drops files that are not audio.
pub fn request(shell: &mut Shell, path: PathBuf, cx: &mut gpui::Context<Shell>) {
    let start = {
        let mut cache = shell.process.waveform_cache.borrow_mut();
        match cache.get(&path) {
            Some(WaveformState::Ready(_) | WaveformState::Failed) => return,
            _ => matches!(cache.enqueue(path.clone()), Enqueue::Start),
        }
    };
    if start {
        start_request(shell, path, cx);
    }
}

fn start_request(shell: &mut Shell, path: PathBuf, cx: &mut gpui::Context<Shell>) {
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut cache = shell.process.waveform_cache.borrow_mut();
        cache.insert(path.clone(), WaveformState::Pending);
        cache.active_cancel = Some(cancel.clone());
    }
    let process = shell.process.clone();
    cx.spawn(async move |this, cx| {
        let bars = cx
            .background_executor()
            .spawn({
                let (path, cancel) = (path.clone(), cancel.clone());
                async move { ferail_fs_native::waveform::read_waveform(&path, &cancel) }
            })
            .await;
        let next = process.waveform_cache.borrow_mut().complete(
            &path,
            bars,
            cancel.load(Ordering::Relaxed),
        );
        let _ = this.update(cx, |shell, cx| {
            cx.notify();
            if let Some(next) = next {
                start_request(shell, next, cx);
            }
        });
    })
    .detach();
}

/// Merge `bars` down to `count` columns, keeping each span's loudest values.
fn fit(bars: &[WaveBar], count: usize) -> impl Iterator<Item = WaveBar> + '_ {
    let count = count.min(bars.len());
    (0..count).map(move |i| {
        bars[i * bars.len() / count..(i + 1) * bars.len() / count]
            .iter()
            .fold(WaveBar::default(), |all, bar| WaveBar {
                peak: all.peak.max(bar.peak),
                rms: all.rms.max(bar.rms),
            })
    })
}

/// Mirrored bars across the width: a pale one up to the peak, a solid one for
/// how loud the span sounds. An empty slice paints the flat line shown while
/// the worker decodes.
pub fn element(bars: Arc<[WaveBar]>, color: Hsla) -> impl IntoElement {
    gpui::canvas(
        |_, _, _| {},
        move |area, _, window, _| {
            let width = f32::from(area.size.width);
            let height = f32::from(area.size.height);
            // Three pixels per bar, following the interface size.
            let step = 3.0 * f32::from(window.rem_size()) / 16.0;
            let columns = (width / step) as usize;
            let middle = area.origin.y + px(height / 2.0);
            let mut paint = |x: f32, w: f32, level: f32, color: Hsla| {
                let h = (level * height).max(1.0);
                window.paint_quad(fill(
                    bounds(
                        point(area.origin.x + px(x), middle - px(h / 2.0)),
                        size(px(w), px(h)),
                    ),
                    color,
                ));
            };
            if bars.is_empty() {
                paint(0.0, width, 0.0, color.opacity(0.35));
                return;
            }
            // A sound too short to fill the width gets wider steps instead of
            // stopping halfway.
            let step = width / columns.min(bars.len()).max(1) as f32;
            for (i, bar) in fit(&bars, columns).enumerate() {
                let x = i as f32 * step;
                let w = (step * 2.0 / 3.0).max(1.0);
                paint(x, w, bar.peak, color.opacity(0.35));
                paint(x, w, bar.rms, color);
            }
        },
    )
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(level: f32) -> WaveBar {
        WaveBar {
            peak: level,
            rms: level / 2.0,
        }
    }

    #[test]
    fn a_newer_selection_cancels_and_the_file_can_be_asked_again() {
        let mut cache = WaveformCache::default();
        let (a, b) = (PathBuf::from("a.mp3"), PathBuf::from("b.mp3"));
        assert_eq!(cache.enqueue(a.clone()), Enqueue::Start);
        let cancel = Arc::new(AtomicBool::new(false));
        cache.active_cancel = Some(cancel.clone());
        cache.insert(a.clone(), WaveformState::Pending);
        assert_eq!(cache.enqueue(b.clone()), Enqueue::Queued);
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(cache.complete(&a, None, true), Some(b));
        assert!(cache.get(&a).is_none());
    }

    #[test]
    fn a_file_without_sound_is_not_decoded_twice() {
        let mut cache = WaveformCache::default();
        let path = PathBuf::from("notes.txt");
        cache.enqueue(path.clone());
        cache.complete(&path, None, false);
        assert!(matches!(cache.get(&path), Some(WaveformState::Failed)));
    }

    #[test]
    fn fitting_keeps_the_peaks_and_every_bar() {
        let bars: Vec<_> = [0.1, 0.9, 0.2, 0.3, 0.4].map(bar).into();
        let fitted: Vec<_> = fit(&bars, 2).collect();
        assert_eq!(fitted, vec![bar(0.9), bar(0.4)]);
        assert_eq!(fit(&bars, 50).count(), 5);
        assert_eq!(fit(&[], 50).count(), 0);
    }
}
