//! Loudness outline of an audio file, for the preview pane's waveform: the
//! one place the `symphonia` decoder lives.
//!
//! The whole track is decoded, so this is worker-only and cancellable. Memory
//! stays constant whatever the length: samples fold into at most
//! [`MAX_CHUNKS`] running chunks, and when those fill up, neighbours merge and
//! each chunk covers twice as long. No sample buffer outlives its packet.

use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

/// Bars handed to the UI, which merges them further to fit its width.
pub const WAVEFORM_BARS: usize = 512;

/// Longer recordings (audiobooks, long mixes) get no waveform: decoding them
/// would hold a core for most of a minute.
const MAX_DURATION_SECS: u64 = 3 * 60 * 60;

const MAX_CHUNKS: usize = 4096;
const FIRST_CHUNK_FRAMES: u64 = 256;

/// One vertical bar, both values in `0.0..=1.0` relative to the loudest
/// sample of the track.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WaveBar {
    /// Highest absolute sample.
    pub peak: f32,
    /// Root mean square: how loud the span sounds.
    pub rms: f32,
}

/// Decode `path` into at most [`WAVEFORM_BARS`] bars. `None` when the file is
/// not audio this decoder reads, is too long, would have to be downloaded
/// first, or when `cancel` was raised.
pub fn read_waveform(path: &Path, cancel: &AtomicBool) -> Option<Vec<WaveBar>> {
    ferail_core::path_guard::assert_off_ui_thread("read_waveform");
    if crate::is_cloud_placeholder(path) {
        return None;
    }
    // Refuses anything that is not audio before the decoder's permissive
    // probe sees it, and reads the length from the headers alone.
    let tags = crate::media::read_media_tags(path)?;
    if tags.duration_secs > MAX_DURATION_SECS {
        return None;
    }

    let source = MediaSourceStream::new(Box::new(File::open(path).ok()?), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            source,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .ok()?;
    let track = format.default_track(TrackType::Audio)?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(
            track.codec_params.as_ref()?.audio()?,
            &AudioDecoderOptions::default(),
        )
        .ok()?;

    let mut outline = Outline::default();
    let mut samples: Vec<f32> = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            // A truncated file still shows the part that decoded.
            Ok(None) | Err(_) => break,
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio) => {
                let channels = audio.num_planes().max(1);
                audio.copy_to_vec_interleaved(&mut samples);
                for frame in samples.chunks_exact(channels) {
                    outline.push(frame);
                }
            }
            // One damaged packet, not the end of the track.
            Err(Error::DecodeError(_) | Error::IoError(_)) => continue,
            Err(_) => break,
        }
    }
    outline.finish(WAVEFORM_BARS)
}

#[derive(Clone, Copy, Default)]
struct Chunk {
    peak: f32,
    sum_squares: f64,
    count: u64,
}

impl Chunk {
    fn merge(&mut self, other: &Chunk) {
        self.peak = self.peak.max(other.peak);
        self.sum_squares += other.sum_squares;
        self.count += other.count;
    }
}

struct Outline {
    chunks: Vec<Chunk>,
    current: Chunk,
    frames_in_current: u64,
    chunk_frames: u64,
}

impl Default for Outline {
    fn default() -> Self {
        Self {
            chunks: Vec::with_capacity(MAX_CHUNKS),
            current: Chunk::default(),
            frames_in_current: 0,
            chunk_frames: FIRST_CHUNK_FRAMES,
        }
    }
}

impl Outline {
    fn push(&mut self, frame: &[f32]) {
        for &sample in frame {
            // A damaged float file can carry NaN or infinity.
            let level = if sample.is_finite() { sample.abs() } else { 0.0 };
            self.current.peak = self.current.peak.max(level);
            self.current.sum_squares += f64::from(level) * f64::from(level);
            self.current.count += 1;
        }
        self.frames_in_current += 1;
        if self.frames_in_current < self.chunk_frames {
            return;
        }
        self.chunks.push(std::mem::take(&mut self.current));
        self.frames_in_current = 0;
        if self.chunks.len() == MAX_CHUNKS {
            for i in 0..MAX_CHUNKS / 2 {
                let mut pair = self.chunks[2 * i];
                pair.merge(&self.chunks[2 * i + 1]);
                self.chunks[i] = pair;
            }
            self.chunks.truncate(MAX_CHUNKS / 2);
            self.chunk_frames *= 2;
        }
    }

    fn finish(mut self, bars: usize) -> Option<Vec<WaveBar>> {
        if self.current.count > 0 {
            self.chunks.push(self.current);
        }
        if self.chunks.is_empty() {
            return None;
        }
        let loudest = self.chunks.iter().fold(0.0f32, |max, c| max.max(c.peak));
        // Silence stays flat instead of being divided by zero.
        let scale = if loudest > 0.0 { 1.0 / loudest } else { 0.0 };
        let bars = bars.min(self.chunks.len());
        Some(
            (0..bars)
                .map(|bar| {
                    let start = bar * self.chunks.len() / bars;
                    let end = (bar + 1) * self.chunks.len() / bars;
                    let mut span = Chunk::default();
                    for chunk in &self.chunks[start..end] {
                        span.merge(chunk);
                    }
                    let rms = (span.sum_squares / span.count.max(1) as f64).sqrt() as f32;
                    WaveBar {
                        peak: (span.peak * scale).min(1.0),
                        rms: (rms * scale).min(1.0),
                    }
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 16-bit mono WAV: silence, then a square wave at half scale, then one
    /// at full scale, a third of the file each.
    fn stepped_wav(frames: u32) -> Vec<u8> {
        let data_len = frames * 2;
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&44_100u32.to_le_bytes());
        w.extend_from_slice(&88_200u32.to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..frames {
            let level = [0i16, 16_000, 32_000][(i * 3 / frames) as usize];
            let sample = if i % 2 == 0 { level } else { -level };
            w.extend_from_slice(&sample.to_le_bytes());
        }
        w
    }

    fn temp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("ferail-waveform-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn bars_follow_the_loudness_of_the_track() {
        // Long enough to force several merges of the running chunks.
        let path = temp("steps.wav", &stepped_wav(3_000_000));
        let bars = read_waveform(&path, &AtomicBool::new(false)).expect("wav decodes");
        let _ = std::fs::remove_file(&path);
        assert_eq!(bars.len(), WAVEFORM_BARS);
        let at = |part: usize| bars[WAVEFORM_BARS * part / 6];
        assert_eq!(at(1), WaveBar::default());
        assert!((at(3).peak - 0.5).abs() < 0.01, "{:?}", at(3));
        assert!((at(3).rms - 0.5).abs() < 0.01, "{:?}", at(3));
        assert!((at(5).peak - 1.0).abs() < 0.01, "{:?}", at(5));
    }

    #[test]
    fn a_very_short_sound_gets_fewer_bars() {
        let path = temp("short.wav", &stepped_wav(3 * 256));
        let bars = read_waveform(&path, &AtomicBool::new(false)).expect("wav decodes");
        let _ = std::fs::remove_file(&path);
        assert_eq!(bars.len(), 3);
    }

    #[test]
    fn cancelled_or_not_audio_gives_nothing() {
        let wav = temp("cancel.wav", &stepped_wav(100_000));
        let text = temp("text.mp3", b"not audio at all");
        assert!(read_waveform(&wav, &AtomicBool::new(true)).is_none());
        assert!(read_waveform(&text, &AtomicBool::new(false)).is_none());
        let _ = std::fs::remove_file(&wav);
        let _ = std::fs::remove_file(&text);
    }

    #[test]
    fn silence_is_flat() {
        let mut outline = Outline::default();
        for _ in 0..1000 {
            outline.push(&[0.0, f32::NAN]);
        }
        let bars = outline.finish(10).unwrap();
        assert!(bars.iter().all(|bar| *bar == WaveBar::default()));
    }
}
