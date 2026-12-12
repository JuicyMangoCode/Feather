// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Audio tracks: one capture thread per source, each with its own rolling buffer.
//!
//! A track never stops for device trouble. If the device is missing or disappears
//! (headphones unplugged, a USB mic reconnecting), the thread keeps the track's timeline
//! running with silence and reopens the current default device every couple of seconds.
//! Only a missing AAC encoder ends a track, since nothing can be recorded without one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use feather_core::audio::{Resampler, TRACK_RATE, Timeline, to_i16};
use feather_core::{
    ChunkPolicy, EncodedPacket, GopRing, MediaTime, PushOutcome, RingLimits, Snapshot,
};
use parking_lot::Mutex;

use crate::aac::{AacEncoder, AudioFormat};
use crate::audio_capture::{AudioCapture, AudioSource};
use crate::clock::Clock;
use crate::com::ComApartment;

/// How often a capture thread wakes to drain the device. The device buffer holds 200 ms,
/// so this leaves a wide margin.
const POLL: Duration = Duration::from_millis(10);
const DEVICE_CHECK_EVERY: Duration = Duration::from_secs(2);
const REOPEN_AFTER: Duration = Duration::from_secs(2);
const CHUNK: Duration = Duration::from_secs(1);
/// Memory ceiling per track. Two minutes of 192 kbps AAC is under 3 MB.
const TRACK_MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
struct Track {
    source: AudioSource,
    ring: Mutex<GopRing>,
    format: Mutex<Option<AudioFormat>>,
}

#[derive(Debug)]
pub struct AudioRecorder {
    tracks: Vec<Arc<Track>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

#[derive(Clone, Debug)]
pub struct AudioSnapshot {
    pub format: AudioFormat,
    pub snapshot: Snapshot,
}

impl AudioRecorder {
    /// Starts one capture thread per source. Never fails: a track that cannot start logs
    /// why and stays empty, and the video keeps recording.
    #[must_use]
    pub fn start(sources: &[AudioSource], bitrate_kbps: u32, keep: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let limits = RingLimits::memory(keep, TRACK_MAX_BYTES);
        let mut tracks = Vec::new();
        let mut threads = Vec::new();
        for &source in sources {
            let track = Arc::new(Track {
                source,
                ring: Mutex::new(GopRing::new(ChunkPolicy::Span(CHUNK), limits)),
                format: Mutex::new(None),
            });
            let spawned = std::thread::Builder::new()
                .name(format!("audio-{}", source.name()))
                .spawn({
                    let track = Arc::clone(&track);
                    let stop = Arc::clone(&stop);
                    move || run_track(&track, &stop, bitrate_kbps)
                });
            match spawned {
                Ok(thread) => {
                    threads.push(thread);
                    tracks.push(track);
                }
                Err(error) => {
                    tracing::error!(source = source.name(), %error, "could not start audio thread");
                }
            }
        }
        Self {
            tracks,
            stop,
            threads,
        }
    }

    #[must_use]
    pub fn snapshot(&self, start: MediaTime, end: MediaTime) -> Vec<AudioSnapshot> {
        self.tracks
            .iter()
            .filter_map(|track| {
                let format = track.format.lock().clone()?;
                let snapshot = track.ring.lock().snapshot(start, end);
                (!snapshot.is_empty()).then_some(AudioSnapshot { format, snapshot })
            })
            .collect()
    }

    /// Each track's encoded format, once its encoder has produced one, in track order.
    #[must_use]
    pub fn formats(&self) -> Vec<Option<AudioFormat>> {
        self.tracks
            .iter()
            .map(|t| t.format.lock().clone())
            .collect()
    }

    #[must_use]
    pub fn packets_after(&self, index: usize, after: Option<MediaTime>) -> Vec<EncodedPacket> {
        self.tracks
            .get(index)
            .map(|t| t.ring.lock().packets_after(after))
            .unwrap_or_default()
    }

    /// Keeps `keep` of audio from now on; a shorter length drops the oldest at once.
    pub fn set_keep(&self, keep: Duration) {
        for track in &self.tracks {
            track
                .ring
                .lock()
                .set_limits(RingLimits::memory(keep, TRACK_MAX_BYTES));
        }
    }

    #[must_use]
    pub fn buffered(&self) -> Vec<(&'static str, Duration)> {
        self.tracks
            .iter()
            .map(|t| (t.source.name(), t.ring.lock().span()))
            .collect()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                tracing::error!("audio thread panicked");
            }
        }
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_track(track: &Track, stop: &AtomicBool, bitrate_kbps: u32) {
    let source = track.source;
    let setup = ComApartment::init_mta().and_then(|com| {
        let clock = Clock::new()?;
        let encoder = AacEncoder::new(TRACK_RATE, channels_u32(source.channels()), bitrate_kbps)?;
        Ok((com, clock, encoder))
    });
    let (_com, clock, encoder) = match setup {
        Ok(ready) => ready,
        Err(error) => {
            tracing::error!(source = source.name(), "no audio for this track: {error:#}");
            return;
        }
    };
    *track.format.lock() = Some(encoder.format().clone());
    let mut worker = Worker::new(source, clock, encoder);
    while !stop.load(Ordering::Acquire) {
        worker.follow_default_device();
        worker.open_device_if_due();
        worker.drain_device();
        if let Err(error) = worker.encode_into(&track.ring) {
            tracing::error!(source = source.name(), "audio encoding failed: {error:#}");
            return;
        }
        std::thread::sleep(POLL);
    }
}

struct Worker {
    source: AudioSource,
    channels: usize,
    clock: Clock,
    encoder: AacEncoder,
    timeline: Timeline,
    origin: MediaTime,
    device: Option<(AudioCapture, Option<Resampler>)>,
    retry_at: Instant,
    warned: bool,
    pcm: Vec<i16>,
    /// Gaps too long to fill with silence, as (samples of `pcm` before the gap, frames in
    /// it): the track's time jumps over them instead.
    jumps: Vec<(usize, u64)>,
    device_checked: Instant,
    encoded_frames: u64,
    packets: Vec<feather_core::EncodedPacket>,
}

impl Worker {
    fn new(source: AudioSource, clock: Clock, encoder: AacEncoder) -> Self {
        let timeline = Timeline::new(TRACK_RATE, clock.now());
        Self {
            source,
            channels: source.channels(),
            clock,
            encoder,
            origin: timeline.next_time(),
            timeline,
            device: None,
            retry_at: Instant::now(),
            warned: false,
            pcm: Vec::new(),
            jumps: Vec::new(),
            device_checked: Instant::now(),
            encoded_frames: 0,
            packets: Vec::new(),
        }
    }

    /// Opens the current default device if none is open and the retry delay has passed.
    fn open_device_if_due(&mut self) {
        if self.device.is_some() || Instant::now() < self.retry_at {
            return;
        }
        match AudioCapture::open(self.source) {
            Ok(opened) => {
                let input = opened.input();
                tracing::info!(
                    source = self.source.name(),
                    rate = input.rate,
                    channels = input.channels,
                    sample = ?input.sample,
                    converted_by_windows = input.converted_by_windows,
                    "audio capture started"
                );
                let resampler = (input.rate != TRACK_RATE)
                    .then(|| Resampler::new(input.rate, TRACK_RATE, self.channels));
                self.device = Some((opened, resampler));
                self.warned = false;
            }
            Err(error) => {
                if !self.warned {
                    tracing::warn!(
                        source = self.source.name(),
                        "no audio device yet, recording silence and retrying: {error:#}"
                    );
                    self.warned = true;
                }
                self.retry_at = Instant::now() + REOPEN_AFTER;
            }
        }
    }

    /// Moves everything the device has captured onto the timeline. A device error closes
    /// the device; it is reopened on a later pass.
    fn drain_device(&mut self) {
        let Some((device, resampler)) = &mut self.device else {
            return;
        };
        let input = device.input();
        let (channels, timeline, pcm) = (self.channels, &mut self.timeline, &mut self.pcm);
        let jumps = &mut self.jumps;
        let drained = device.drain(&mut |packet| {
            let samples = match packet.data {
                Some(data) => to_i16(data, input.sample, input.channels, channels),
                None => vec![0; frames_to_len(packet.frames, channels)],
            };
            let samples = match resampler {
                Some(resampler) => resampler.process(&samples),
                None => samples,
            };
            let frames = (samples.len() / channels) as u64;
            let placement = timeline.place(packet.at, frames);
            if timeline.too_long_to_pad(placement.silence) {
                jumps.push((pcm.len(), placement.silence));
            } else {
                pcm.resize(pcm.len() + frames_to_len(placement.silence, channels), 0);
            }
            pcm.extend_from_slice(&samples[frames_to_len(placement.skip, channels)..]);
        });
        if let Err(error) = drained {
            tracing::warn!(
                source = self.source.name(),
                "audio device lost, reopening: {error:#}"
            );
            self.device = None;
            self.retry_at = Instant::now() + Duration::from_secs(1);
        }
    }

    /// Pads with silence up to real time (nothing playing, or no device), encodes what is
    /// pending and stores the packets.
    fn encode_into(&mut self, ring: &Mutex<GopRing>) -> crate::Result<()> {
        let silence = self.timeline.catch_up(self.clock.now());
        if self.timeline.too_long_to_pad(silence) {
            // The PC slept, or the process was frozen: hours of silence are not worth
            // encoding (or the memory to hold them).
            tracing::info!(
                source = self.source.name(),
                seconds = frames_to_duration(silence).as_secs(),
                "long gap in audio skipped"
            );
            self.jumps.push((self.pcm.len(), silence));
        } else {
            self.pcm
                .resize(self.pcm.len() + frames_to_len(silence, self.channels), 0);
        }
        if self.pcm.is_empty() && self.jumps.is_empty() {
            return Ok(());
        }
        let mut done = 0;
        for (before, frames) in std::mem::take(&mut self.jumps) {
            let before = before.clamp(done, self.pcm.len());
            self.encode_piece(done, before)?;
            self.encoded_frames += frames;
            done = before;
        }
        self.encode_piece(done, self.pcm.len())?;
        self.pcm.clear();
        let mut ring = ring.lock();
        for packet in self.packets.drain(..) {
            if ring.push(packet) == PushOutcome::OutOfOrder {
                tracing::debug!(source = self.source.name(), "audio packet out of order");
            }
        }
        Ok(())
    }
}

impl Worker {
    fn encode_piece(&mut self, from: usize, to: usize) -> crate::Result<()> {
        if from >= to {
            return Ok(());
        }
        let pts = self.origin + frames_to_duration(self.encoded_frames);
        self.encoded_frames += ((to - from) / self.channels) as u64;
        self.encoder
            .encode(&self.pcm[from..to], pts, &mut self.packets)
    }

    /// Closes a device that is no longer the default one (the user switched to a headset),
    /// so the next pass opens the new default. Checked every couple of seconds.
    fn follow_default_device(&mut self) {
        if self.device_checked.elapsed() < DEVICE_CHECK_EVERY {
            return;
        }
        self.device_checked = Instant::now();
        if self
            .device
            .as_ref()
            .is_some_and(|(device, _)| device.is_no_longer_default())
        {
            tracing::info!(
                source = self.source.name(),
                "default audio device changed; switching to it"
            );
            self.device = None;
            self.retry_at = Instant::now();
        }
    }
}

fn frames_to_len(frames: u64, channels: usize) -> usize {
    usize::try_from(frames)
        .unwrap_or(usize::MAX)
        .saturating_mul(channels)
}

fn frames_to_duration(frames: u64) -> Duration {
    let nanos = u128::from(frames) * 1_000_000_000 / u128::from(TRACK_RATE);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

fn channels_u32(channels: usize) -> u32 {
    u32::try_from(channels).unwrap_or(2)
}
