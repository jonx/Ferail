//! Own the entire non-Send libmpv stream on one thread. Only the
//! control snapshot and at most one decoded frame cross each way.
use async_channel::{Receiver, Sender, bounded};
use ferail_core::video::{ChromaKey, VideoAdjust, VideoEnhance, VideoStream};
use std::path::PathBuf;

#[derive(Default, Clone, Copy)]
struct Controls {
    muted: bool,
    paused: bool,
    seek: Option<f64>,
    step: i64,
    adjust: VideoAdjust,
    enhance: VideoEnhance,
    key: Option<ChromaKey>,
}

#[derive(Default)]
struct Sample {
    time: (f64, f64),
    size: (f64, f64),
    frame: Option<(u32, u32, Vec<u8>)>,
}

pub(super) struct Player {
    controls: Controls,
    tx: Sender<Controls>,
    rx: Receiver<Sample>,
    last: Sample,
}

pub(super) fn open(
    hint: PathBuf,
    path: PathBuf,
    ended: Box<dyn Fn() + Send>,
    enhance: VideoEnhance,
) -> Receiver<Player> {
    let (ready, rx) = bounded(1);
    let _ = std::thread::Builder::new()
        .name("mpv-player".into())
        .spawn(move || {
            let Some(backend) = ferail_video_mpv::backend(&hint) else {
                return;
            };
            let Some(mut stream) = backend.open(&path, ended, enhance) else {
                return;
            };
            stream.set_muted(true);
            let mut active = Controls {
                enhance,
                muted: true,
                ..Default::default()
            };
            let (command, commands) = bounded::<Controls>(1);
            let (output, samples) = bounded(1);
            if ready
                .try_send(Player {
                    controls: active,
                    tx: command,
                    rx: samples,
                    last: Default::default(),
                })
                .is_err()
            {
                return;
            }
            drop(ready);
            while let Ok(next) = commands.recv_blocking() {
                if commands.is_closed() {
                    break;
                }
                if active.muted != next.muted {
                    stream.set_muted(next.muted)
                }
                if active.paused != next.paused {
                    stream.set_paused(next.paused)
                }
                if let Some(t) = next.seek {
                    stream.seek(t)
                }
                if next.step != 0 {
                    stream.step(next.step)
                }
                if active.adjust != next.adjust {
                    stream.set_adjust(next.adjust);
                }
                if active.key != next.key {
                    stream.set_chroma_key(next.key);
                }
                if active.enhance != next.enhance {
                    stream.set_enhance(next.enhance);
                }
                active = next;
                if !output.is_full() {
                    let frame = stream.copy_frame();
                    let _ = output.try_send(Sample {
                        frame,
                        time: stream.time(),
                        size: stream.natural_size(),
                    });
                }
            }
        });
    rx
}

impl Player {
    fn send(&mut self) {
        if self.tx.try_send(self.controls).is_ok() {
            self.controls.seek = None;
            self.controls.step = 0;
        }
    }
}

impl VideoStream for Player {
    fn copy_frame(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        if let Ok(last) = self.rx.try_recv() {
            self.last = last;
        }
        self.send();
        self.last.frame.take()
    }
    fn set_paused(&mut self, paused: bool) {
        self.controls.paused = paused;
        self.send();
    }
    fn seek(&mut self, t: f64) {
        self.controls.seek = Some(t);
        self.controls.step = 0;
        self.send();
    }
    fn step(&mut self, frames: i64) {
        self.controls.step = self.controls.step.saturating_add(frames);
        self.controls.paused = true;
        self.send();
    }
    fn time(&self) -> (f64, f64) {
        self.last.time
    }
    fn natural_size(&self) -> (f64, f64) {
        self.last.size
    }
    fn set_adjust(&mut self, v: VideoAdjust) -> bool {
        self.controls.adjust = v;
        self.send();
        true
    }
    fn set_enhance(&mut self, v: VideoEnhance) -> bool {
        self.controls.enhance = v;
        self.send();
        true
    }
    fn set_chroma_key(&mut self, v: Option<ChromaKey>) -> bool {
        self.controls.key = v;
        self.send();
        true
    }
    fn set_muted(&mut self, v: bool) {
        self.controls.muted = v;
        self.send();
    }
}
