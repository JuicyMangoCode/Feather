// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! One recording session: a game window captured into a rolling buffer.
//!
//! Two threads per session:
//!
//! * the **pacer** wakes at a fixed frame rate, grabs the newest captured frame (or reuses
//!   the previous one), converts it to NV12 into a free pool texture and queues it for the
//!   encoder. The queue absorbs encoder stalls; if one outlasts it, the frame is dropped
//!   there and then, so a stuck encoder costs frames, never unbounded memory;
//! * the **encoder** thread drives the encoder (the graphics card's, or Windows' software
//!   encoder on the processor) and pushes packets into the ring.
//!
//! Pool textures cycle pacer → encoder → pacer through two channels, so a texture is never
//! written while the encoder may still read it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};
use feather_core::buffer::{self, BufferPlan, Storage};
use feather_core::config::Resolution;
use feather_core::encoding::{
    Engine, PROCESSOR_MAX_BITRATE_BPS, PROCESSOR_MAX_FPS, processor_size,
};
use feather_core::fmp4::{self, audio_specific_config};
use feather_core::geometry::{even_size, fit_within};
use feather_core::picture::Frame;
use feather_core::{
    ChunkPolicy, Codec, Config, EncodedPacket, GopRing, MediaTime, PushOutcome, RingLimits,
    Snapshot, plan_clip,
};
use parking_lot::Mutex;
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::audio::{AudioRecorder, AudioSnapshot};
use crate::audio_capture::AudioSource;
use crate::capture::{Poll, WindowCapture};
use crate::clock::Clock;
use crate::com::ComApartment;
use crate::convert::Converter;
use crate::d3d::{Gpu, texture_size};
use crate::encoder::{
    EncoderSettings, HardwareEncoder, InputFrame, PacketSink, StreamFormat, VideoEncoder,
};
use crate::error::{Error, Result};
use crate::mux::{AudioTrack, ClipInfo, write_mp4};
use crate::processor_encoder::ProcessorEncoder;
use crate::segments::{Mover, files};
use crate::window::GameWindow;

/// Frames waiting between pacer and encoder: 133 ms at 60 fps.
///
/// A replay buffer does not care about latency, because every frame's timestamp is fixed
/// when the pacer produces it. Queue depth only has to ride out encoder stalls; on an
/// RTX 4060 laptop running a game, the worst stall measured was 71 ms, which overflowed a
/// 2-frame queue and dropped frames. The cost of depth is a few NV12 textures of VRAM.
const FRAME_QUEUE: usize = 8;
/// NV12 textures cycling between pacer and encoder: the queue, a few held inside the
/// encoder, and the one being converted.
const POOL_SIZE: usize = FRAME_QUEUE + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecorderSettings {
    pub fps: u32,
    pub bitrate_bps: u32,
    pub codec: Codec,
    pub gop_frames: u32,
    /// Where the rolling buffer lives and what it keeps. Changes apply to a running
    /// session through [`Recorder::set_buffer`].
    pub buffer: BufferPlan,
    pub capture_cursor: bool,
    pub desktop_audio: bool,
    pub microphone: bool,
    pub audio_bitrate_kbps: u32,
    /// What encodes the video. The app decides; [`Self::from_config`] starts with the
    /// graphics card.
    pub engine: Engine,
    pub resolution: Resolution,
}

impl RecorderSettings {
    fn audio_sources(&self) -> Vec<AudioSource> {
        [
            (self.desktop_audio, AudioSource::Desktop),
            (self.microphone, AudioSource::Microphone),
        ]
        .into_iter()
        .filter_map(|(on, source)| on.then_some(source))
        .collect()
    }
}

impl RecorderSettings {
    /// Whether going from `self` to `other` needs a new session. Buffer changes do not:
    /// they apply in place.
    #[must_use]
    pub fn needs_restart(&self, other: &Self) -> bool {
        Self {
            buffer: other.buffer,
            ..*self
        } != *other
    }

    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            fps: config.fps,
            bitrate_bps: config.bitrate_mbps.saturating_mul(1_000_000),
            codec: config.codec,
            gop_frames: config.fps.saturating_mul(config.keyframe_interval_seconds),
            buffer: buffer::plan(config, None),
            capture_cursor: config.capture_cursor,
            desktop_audio: config.desktop_audio,
            microphone: config.microphone,
            audio_bitrate_kbps: config.audio_bitrate_kbps,
            engine: Engine::Hardware,
            resolution: config.resolution,
        }
    }

    /// What the encoder is asked for with a `captured` frame size. On the processor the
    /// frame, rate and bitrate are held down and the codec is H.264.
    fn encoder_settings(&self, captured: (u32, u32)) -> EncoderSettings {
        let keyframe_seconds = (self.gop_frames / self.fps.max(1)).max(1);
        let captured = match self.resolution.limit() {
            Some(limit) => fit_within(captured.0, captured.1, limit),
            None => captured,
        };
        let (width, height, fps, bitrate_bps, codec) = match self.engine {
            Engine::Hardware => (
                captured.0,
                captured.1,
                self.fps,
                self.bitrate_bps,
                self.codec,
            ),
            Engine::Processor => {
                let (width, height) = processor_size(captured.0, captured.1);
                (
                    width,
                    height,
                    self.fps.min(PROCESSOR_MAX_FPS),
                    self.bitrate_bps.min(PROCESSOR_MAX_BITRATE_BPS),
                    Codec::H264,
                )
            }
        };
        let fps = fps.max(1);
        EncoderSettings {
            codec,
            width,
            height,
            fps,
            bitrate_bps,
            gop_frames: fps.saturating_mul(keyframe_seconds).max(1),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub captured: u64,
    pub duplicated: u64,
    /// Ticks lost because the encoder had not asked for the previous frame yet.
    pub dropped_encoder_busy: u64,
    pub dropped_no_texture: u64,
    /// Ticks skipped because the pacer thread woke up more than a frame late.
    pub dropped_late: u64,
    pub worst_wake_late: Duration,
    /// Worst time the encoder held a frame (queue wait plus encode) since the previous
    /// `stats` call.
    pub worst_encode: Duration,
    pub encoded: u64,
    pub encoded_bytes: u64,
    pub buffered_bytes: u64,
    pub buffered: Duration,
    pub audio_buffered: Vec<(&'static str, Duration)>,
}

#[derive(Debug, Default)]
struct Counters {
    captured: AtomicU64,
    duplicated: AtomicU64,
    dropped_encoder_busy: AtomicU64,
    dropped_no_texture: AtomicU64,
    dropped_late: AtomicU64,
    worst_wake_late_us: AtomicU64,
    worst_encode_us: AtomicU64,
    encoded: AtomicU64,
    encoded_bytes: AtomicU64,
}

impl Counters {
    fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }

    fn worst(counter: &AtomicU64, value: Duration) {
        let micros = u64::try_from(value.as_micros()).unwrap_or(u64::MAX);
        counter.fetch_max(micros, Ordering::Relaxed);
    }

    fn take_worst(counter: &AtomicU64) -> Duration {
        Duration::from_micros(counter.swap(0, Ordering::Relaxed))
    }
}

#[derive(Debug)]
struct Shared {
    ring: Arc<Mutex<GopRing>>,
    format: Mutex<Option<StreamFormat>>,
    counters: Counters,
    shot: Mutex<Option<Sender<Result<Frame>>>>,
    /// Size of the game's picture in the first frame captured, packed by [`pack_size`];
    /// 0 until one arrives.
    first_size: AtomicU64,
    latest_size: AtomicU64,
}

fn pack_size(size: (u32, u32)) -> u64 {
    (u64::from(size.0) << 32) | u64::from(size.1)
}

#[expect(clippy::cast_possible_truncation, reason = "unpacking two u32 halves")]
fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// Where a long recording has got to in each stream of a session.
#[derive(Clone, Debug)]
pub struct Cursor {
    video: Option<MediaTime>,
    audio: Vec<Option<MediaTime>>,
    sources: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct RecordingStart {
    pub video: fmp4::VideoTrack,
    pub audio: Vec<fmp4::AudioTrack>,
    pub cursor: Cursor,
    /// Where the recording starts on the recorder's clock: the file counts from here.
    pub at: MediaTime,
}

/// A clip cut from the buffer, ready to be written on any thread.
#[derive(Clone, Debug)]
pub struct PendingClip {
    format: StreamFormat,
    snapshot: Snapshot,
    audio: Vec<AudioSnapshot>,
}

impl PendingClip {
    /// Encoded bytes the clip holds, video and audio; the file is this plus a small index.
    #[must_use]
    pub fn payload_bytes(&self) -> u64 {
        self.snapshot.payload_bytes()
            + self
                .audio
                .iter()
                .map(|track| track.snapshot.payload_bytes())
                .sum::<u64>()
    }

    /// Where the clip starts on the recorder's clock (its first picture, which the file
    /// counts from) and how long it runs, for placing bookmarks in it.
    #[must_use]
    pub fn span(&self) -> Option<(MediaTime, Duration)> {
        let mut packets = self.snapshot.packets();
        let first = packets.next()?.pts;
        let last = packets.map(|p| p.pts).max().unwrap_or(first).max(first);
        Some((first, last.saturating_since(first)))
    }

    pub fn write(&self, path: &std::path::Path) -> Result<ClipInfo> {
        let video: Vec<&EncodedPacket> = self.snapshot.packets().collect();
        let audio: Vec<AudioTrack<'_>> = self
            .audio
            .iter()
            .map(|track| AudioTrack {
                format: &track.format,
                packets: track.snapshot.packets().collect(),
            })
            .collect();
        match write_mp4(path, &self.format, &video, &audio) {
            Err(error) if !audio.is_empty() => {
                tracing::error!("clip with audio failed, saving video only: {error:#}");
                write_mp4(path, &self.format, &video, &[])
            }
            result => result,
        }
    }
}

#[derive(Debug)]
pub struct Recorder {
    window: GameWindow,
    encoder_name: String,
    engine: Engine,
    output_size: (u32, u32),
    fps: u32,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    pacer: Option<JoinHandle<Result<()>>>,
    encoder: Option<JoinHandle<Result<()>>>,
    audio: AudioRecorder,
    buffer: BufferPlan,
    buffer_dir: PathBuf,
    mover: Option<Mover>,
    mover_failure: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferState {
    pub plan: BufferPlan,
    pub held: Duration,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub files: (usize, u64),
    pub failure: Option<String>,
}

impl Recorder {
    /// Starts capturing and encoding `window`. Returns once both threads are running, or
    /// with the error that prevented it.
    pub fn start(
        gpu: &Gpu,
        window: GameWindow,
        settings: RecorderSettings,
        buffer_dir: &Path,
    ) -> Result<Self> {
        let capture = WindowCapture::start(gpu, window.handle, settings.capture_cursor)?;
        let encoder_settings =
            settings.encoder_settings(even_size(capture.size().0, capture.size().1));
        let (width, height, fps) = (
            encoder_settings.width,
            encoder_settings.height,
            encoder_settings.fps,
        );

        let pool = (0..POOL_SIZE)
            .map(|_| gpu.create_texture(width, height, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
            .collect::<Result<Vec<_>>>()?;
        let (free_tx, free_rx) = unbounded::<usize>();
        for slot in 0..POOL_SIZE {
            let _ = free_tx.send(slot);
        }
        let (frames_tx, frames_rx) = bounded::<InputFrame>(FRAME_QUEUE);

        let shared = Arc::new(Shared {
            ring: Arc::new(Mutex::new(GopRing::new(
                ChunkPolicy::Keyframe,
                settings.buffer.limits,
            ))),
            format: Mutex::new(None),
            counters: Counters::default(),
            shot: Mutex::new(None),
            first_size: AtomicU64::new(0),
            latest_size: AtomicU64::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));

        let (encoder, encoder_name) = spawn_encoder(
            gpu,
            encoder_settings,
            settings.engine,
            frames_rx,
            Arc::clone(&shared),
            free_tx.clone(),
        )?;

        let pacer = {
            let gpu = gpu.clone();
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            let pacer = Pacer {
                gpu,
                capture,
                converter: None,
                pool,
                free_rx,
                free_tx,
                frames_tx,
                fps,
                output: (width, height),
                stop,
                shared,
                window: window.clone(),
                last_drop_log: None,
            };
            std::thread::Builder::new()
                .name("pacer".into())
                .spawn(move || pacer.run())?
        };

        let audio = AudioRecorder::start(
            &settings.audio_sources(),
            settings.audio_bitrate_kbps,
            settings.buffer.length,
        );

        let mut recorder = Self {
            window,
            encoder_name,
            engine: settings.engine,
            output_size: (width, height),
            fps,
            shared,
            stop,
            pacer: Some(pacer),
            encoder: Some(encoder),
            audio,
            buffer: settings.buffer,
            buffer_dir: buffer_dir.to_owned(),
            mover: None,
            mover_failure: None,
        };
        recorder.apply_storage();
        Ok(recorder)
    }

    #[must_use]
    pub fn window(&self) -> &GameWindow {
        &self.window
    }

    #[must_use]
    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    #[must_use]
    pub fn engine(&self) -> Engine {
        self.engine
    }

    #[must_use]
    pub fn output_size(&self) -> (u32, u32) {
        self.output_size
    }

    #[must_use]
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// The size the game's picture has changed to since this session started, if it has
    /// (the game left its small starting window, or its resolution was changed). The
    /// session keeps encoding at its starting size, so a new one is needed to record at
    /// this size.
    #[must_use]
    pub fn resized_to(&self) -> Option<(u32, u32)> {
        let first = self.shared.first_size.load(Ordering::Relaxed);
        let latest = self.shared.latest_size.load(Ordering::Relaxed);
        (first != 0 && latest != first).then(|| unpack_size(latest))
    }

    /// Asks for a picture of the game as it is now, at its own size (not the recording's).
    /// The answer arrives within a frame or two while the session runs; a stopped session
    /// never answers, so wait with a timeout.
    #[must_use]
    pub fn screenshot(&self) -> Receiver<Result<Frame>> {
        let (reply, answer) = bounded(1);
        *self.shared.shot.lock() = Some(reply);
        answer
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        let alive =
            |t: &Option<JoinHandle<Result<()>>>| t.as_ref().is_some_and(|t| !t.is_finished());
        alive(&self.pacer) && alive(&self.encoder)
    }

    /// Current counters. The two `worst_*` fields cover the time since the previous call.
    #[must_use]
    pub fn stats(&self) -> Stats {
        let c = &self.shared.counters;
        let ring = self.shared.ring.lock();
        Stats {
            captured: c.captured.load(Ordering::Relaxed),
            duplicated: c.duplicated.load(Ordering::Relaxed),
            dropped_encoder_busy: c.dropped_encoder_busy.load(Ordering::Relaxed),
            dropped_no_texture: c.dropped_no_texture.load(Ordering::Relaxed),
            dropped_late: c.dropped_late.load(Ordering::Relaxed),
            worst_wake_late: Counters::take_worst(&c.worst_wake_late_us),
            worst_encode: Counters::take_worst(&c.worst_encode_us),
            encoded: c.encoded.load(Ordering::Relaxed),
            encoded_bytes: c.encoded_bytes.load(Ordering::Relaxed),
            buffered_bytes: ring.byte_len() as u64,
            buffered: ring.span(),
            audio_buffered: self.audio.buffered(),
        }
    }

    /// Video currently held in the buffer, which is the longest clip that can be cut.
    /// Unlike [`Self::stats`], reading it resets nothing.
    #[must_use]
    pub fn buffered(&self) -> Duration {
        self.shared.ring.lock().span()
    }

    #[must_use]
    pub fn audio_tracks(&self) -> Vec<&'static str> {
        self.audio
            .buffered()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// What a long recording of this session needs to start: the track descriptions and
    /// a cursor at the newest keyframe, so the file begins at most a GOP before now.
    ///
    /// Audio tracks whose encoder has not produced a format yet are left out.
    pub fn recording_start(&self) -> Result<RecordingStart> {
        let format = self
            .shared
            .format
            .lock()
            .clone()
            .ok_or(Error::NoStreamFormat)?;
        let start = self
            .shared
            .ring
            .lock()
            .newest_chunk_start()
            .ok_or(Error::NoStreamFormat)?;
        let after = Some(start - Duration::from_nanos(1));
        let mut audio = Vec::new();
        let mut sources = Vec::new();
        for (index, format) in self.audio.formats().into_iter().enumerate() {
            if let Some(format) = format
                && let Some(config) = audio_specific_config(&format.user_data)
            {
                audio.push(fmp4::AudioTrack {
                    rate: format.rate,
                    channels: u16::try_from(format.channels).unwrap_or(2),
                    config: config.to_vec(),
                });
                sources.push(index);
            }
        }
        Ok(RecordingStart {
            video: fmp4::VideoTrack {
                codec: format.codec,
                width: format.width,
                height: format.height,
                parameter_sets: format.sequence_header,
            },
            audio,
            cursor: Cursor {
                video: after,
                audio: vec![after; sources.len()],
                sources,
            },
            at: start,
        })
    }

    /// Every packet newer than `cursor`, as `(track, packet)` with track 0 the video and
    /// audio tracks numbered as in [`RecordingStart`], ordered by time. Advances the cursor.
    pub fn packets_after(&self, cursor: &mut Cursor) -> Vec<(usize, EncodedPacket)> {
        let mut out: Vec<(usize, EncodedPacket)> = Vec::new();
        let video = self.shared.ring.lock().packets_after(cursor.video);
        if let Some(last) = video.last() {
            cursor.video = Some(last.pts);
        }
        out.extend(video.into_iter().map(|p| (0, p)));
        for (track, (&source, after)) in cursor.sources.iter().zip(&mut cursor.audio).enumerate() {
            let packets = self.audio.packets_after(source, *after);
            if let Some(last) = packets.last() {
                *after = Some(last.pts);
            }
            out.extend(packets.into_iter().map(|p| (track + 1, p)));
        }
        out.sort_by_key(|(_, p)| p.pts);
        out
    }

    /// Cuts the last `length` of the buffer. Cheap: it clones reference counts, not video.
    /// Works after the session stopped, until a new session replaces this one.
    pub fn clip(&self, length: Duration) -> Result<PendingClip> {
        let format = self
            .shared
            .format
            .lock()
            .clone()
            .ok_or(Error::NoStreamFormat)?;
        let ring = self.shared.ring.lock();
        let buffered = ring.start().zip(ring.end());
        let end = ring.end().unwrap_or(MediaTime::ZERO);
        let plan = plan_clip(buffered, end, length, length)?;
        let snapshot = ring.snapshot(plan.start, plan.end);
        drop(ring);
        let audio = self.audio.snapshot(plan.start, plan.end);
        Ok(PendingClip {
            format,
            snapshot,
            audio,
        })
    }

    /// Stops both threads, flushing frames already handed to the encoder into the buffer.
    /// Returns the first error either thread ended with. Safe to call more than once.
    /// Changes the buffer of the running session: a new length, ceiling or storage takes
    /// effect at once, keeping what the buffer holds (a shorter buffer drops its oldest
    /// part). Moving between memory and disk keeps everything too: chunks already on disk
    /// stay readable until they age out.
    pub fn set_buffer(&mut self, plan: BufferPlan) {
        self.buffer = plan;
        self.shared.ring.lock().set_limits(plan.limits);
        self.audio.set_keep(plan.length);
        self.apply_storage();
    }

    /// Starts or stops the disk mover to match the plan. A disk buffer that cannot start,
    /// or that failed, is kept in memory instead.
    fn apply_storage(&mut self) {
        if let Some(failure) = self
            .mover
            .as_ref()
            .and_then(|m| m.state().failure.lock().clone())
        {
            self.mover = None;
            self.mover_failure = Some(failure);
        }
        let want_disk = self.buffer.storage == Storage::Disk && self.mover_failure.is_none();
        match (want_disk, self.mover.is_some()) {
            (true, false) => match files::store_in(&self.buffer_dir)
                .and_then(|store| Mover::start(Arc::clone(&self.shared.ring), store))
            {
                Ok(mover) => self.mover = Some(mover),
                Err(error) => {
                    tracing::error!("buffer on disk unavailable; keeping it in memory: {error}");
                    self.mover_failure = Some(error.to_string());
                }
            },
            (false, true) => self.mover = None,
            _ => {}
        }
        if self.mover_failure.is_some() && self.buffer.storage == Storage::Disk {
            self.buffer = BufferPlan {
                storage: Storage::Memory,
                limits: RingLimits {
                    max_spilled_bytes: usize::MAX,
                    ..self.buffer.limits
                },
                ..self.buffer
            };
            self.shared.ring.lock().set_limits(self.buffer.limits);
        }
    }

    /// Notices a disk buffer that failed since the last call: the buffer is kept in
    /// memory from then on, and the reason is returned once.
    pub fn check_buffer(&mut self) -> Option<String> {
        let known = self.mover_failure.is_some();
        self.apply_storage();
        if known {
            None
        } else {
            self.mover_failure.clone()
        }
    }

    #[must_use]
    pub fn buffer_state(&self) -> BufferState {
        let files = self
            .mover
            .as_ref()
            .map_or((0, 0), |m| *m.state().footprint.lock());
        let ring = self.shared.ring.lock();
        BufferState {
            plan: self.buffer,
            held: ring.span(),
            memory_bytes: ring.memory_bytes() as u64,
            disk_bytes: ring.spilled_bytes() as u64,
            files,
            failure: self.mover_failure.clone(),
        }
    }

    pub fn stop(&mut self) -> Result<()> {
        self.mover = None;
        self.stop.store(true, Ordering::Release);
        // The pacer goes first: dropping its frame sender is what tells the encoder to drain.
        let pacer = join(self.pacer.take(), "pacer");
        let encoder = join(self.encoder.take(), "encoder");
        self.audio.stop();
        pacer.and(encoder)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::warn!(%error, "recorder stopped with an error");
        }
    }
}

fn join(handle: Option<JoinHandle<Result<()>>>, name: &'static str) -> Result<()> {
    match handle.map(JoinHandle::join) {
        None | Some(Ok(Ok(()))) => Ok(()),
        Some(Ok(Err(error))) => Err(error),
        Some(Err(_)) => Err(Error::ThreadPanicked(name)),
    }
}

/// Starts the encoder thread. Returns once the encoder is open, with its name, or with
/// the error that kept it from opening.
fn spawn_encoder(
    gpu: &Gpu,
    settings: EncoderSettings,
    engine: Engine,
    frames: Receiver<InputFrame>,
    shared: Arc<Shared>,
    free: Sender<usize>,
) -> Result<(JoinHandle<Result<()>>, String)> {
    let (ready_tx, ready_rx) = bounded::<Result<String>>(1);
    let gpu = gpu.clone();
    let encoder = std::thread::Builder::new()
        .name("encoder".into())
        .spawn(move || encoder_thread(&gpu, settings, engine, &frames, shared, free, &ready_tx))?;
    match ready_rx.recv() {
        Ok(Ok(name)) => Ok((encoder, name)),
        Ok(Err(error)) => {
            let _ = encoder.join();
            Err(error)
        }
        Err(_) => {
            let _ = encoder.join();
            Err(Error::ThreadPanicked("encoder"))
        }
    }
}

fn encoder_thread(
    gpu: &Gpu,
    settings: EncoderSettings,
    engine: Engine,
    frames: &Receiver<InputFrame>,
    shared: Arc<Shared>,
    free: Sender<usize>,
    ready: &Sender<Result<String>>,
) -> Result<()> {
    let setup = ComApartment::init_mta().and_then(|com| {
        open_encoder(gpu, settings, engine)
            .map(|encoder| (com, encoder))
            .map_err(|error| Error::Encoder(Box::new(error)))
    });
    let (_com, encoder) = match setup {
        Ok(ok) => ok,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    let _ = ready.send(Ok(encoder.name().to_owned()));
    let mut sink = RingSink { shared, free };
    encoder
        .run(frames, &mut sink)
        .map_err(|error| Error::Encoder(Box::new(error)))
}

/// Opens the encoder for `engine`. A graphics card that can't encode the chosen codec
/// (HEVC on an older card) records H.264 instead of nothing.
fn open_encoder(gpu: &Gpu, settings: EncoderSettings, engine: Engine) -> Result<VideoEncoder> {
    match engine {
        Engine::Processor => ProcessorEncoder::new(gpu, settings).map(VideoEncoder::Processor),
        Engine::Hardware => match HardwareEncoder::new(gpu, settings) {
            Err(error) if error.is_no_hardware_encoder() && settings.codec != Codec::H264 => {
                tracing::warn!(%error, "recording H.264 instead");
                let h264 = EncoderSettings {
                    codec: Codec::H264,
                    ..settings
                };
                HardwareEncoder::new(gpu, h264).map(VideoEncoder::Hardware)
            }
            other => other.map(VideoEncoder::Hardware),
        },
    }
}

struct RingSink {
    shared: Arc<Shared>,
    free: Sender<usize>,
}

impl PacketSink for RingSink {
    fn format(&mut self, format: StreamFormat) {
        tracing::info!(
            codec = ?format.codec,
            width = format.width,
            height = format.height,
            header_bytes = format.sequence_header.len(),
            "encoder stream format ready"
        );
        *self.shared.format.lock() = Some(format);
    }

    fn packet(&mut self, packet: EncodedPacket) {
        let counters = &self.shared.counters;
        Counters::add(&counters.encoded, 1);
        Counters::add(&counters.encoded_bytes, packet.data.len() as u64);
        let outcome = self.shared.ring.lock().push(packet);
        match outcome {
            PushOutcome::Stored | PushOutcome::AwaitingKeyframe => {}
            PushOutcome::OutOfOrder => tracing::warn!("encoder emitted a packet out of order"),
            PushOutcome::ChunkOverflow => {
                tracing::warn!("one keyframe interval exceeded the memory limit; buffer restarted");
            }
        }
    }

    fn release(&mut self, slot: usize, held: Duration) {
        Counters::worst(&self.shared.counters.worst_encode_us, held);
        // The pacer may already be gone during shutdown; then nobody needs the slot.
        let _ = self.free.send(slot);
    }
}

struct Pacer {
    gpu: Gpu,
    capture: WindowCapture,
    converter: Option<Converter>,
    pool: Vec<ID3D11Texture2D>,
    free_rx: Receiver<usize>,
    free_tx: Sender<usize>,
    frames_tx: Sender<InputFrame>,
    fps: u32,
    output: (u32, u32),
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    window: GameWindow,
    last_drop_log: Option<Instant>,
}

impl Pacer {
    fn run(mut self) -> Result<()> {
        let _com = ComApartment::init_mta()?;
        let clock = Clock::new()?;
        let origin = clock.now();
        let mut tick: u64 = 0;
        let mut checked_window_at = 0_u64;
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Ok(());
            }
            // Checking once a second is plenty; closing a game is not a per-frame event.
            if tick >= checked_window_at {
                if !self.window.handle.exists() {
                    tracing::info!(game = %self.window.exe, "game window closed");
                    return Ok(());
                }
                checked_window_at = tick + u64::from(self.fps);
            }

            let pts = origin + tick_offset(tick, self.fps);
            // How late this wake-up is against its schedule. Sleep overshoot shows up here.
            Counters::worst(
                &self.shared.counters.worst_wake_late_us,
                clock.now().saturating_since(pts),
            );
            if !self.produce(pts)? {
                return Ok(());
            }

            // Sleep to the next tick. If we are more than a tick late (the system stalled),
            // skip the missed ticks instead of bursting to catch up.
            tick += 1;
            let now = clock.now();
            let due = origin + tick_offset(tick, self.fps);
            let late = now.saturating_since(due);
            if late >= tick_offset(1, self.fps) {
                let missed = ticks_in(late, self.fps);
                Counters::add(&self.shared.counters.dropped_late, missed);
                self.log_drop("pacer fell behind", missed, late);
                tick += missed;
            }
            let due = origin + tick_offset(tick, self.fps);
            let wait = due.saturating_since(now);
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
        }
    }

    /// Produces the frame for one tick. Returns `false` once the encoder has gone away.
    fn produce(&mut self, pts: MediaTime) -> Result<bool> {
        let counters = &self.shared.counters;
        let fresh = match self.capture.poll()? {
            Poll::Nothing => return Ok(true),
            Poll::Unchanged => false,
            Poll::New { resized, .. } => {
                if resized {
                    self.converter = None;
                }
                true
            }
        };
        let Some(latest) = self.capture.latest().cloned() else {
            return Ok(true);
        };
        if let Some(reply) = self.shared.shot.lock().take() {
            let _ = reply.send(self.gpu.read_bgra(&latest));
        }
        if fresh {
            let (width, height) = texture_size(&latest);
            let size = pack_size(even_size(width, height));
            self.shared.latest_size.store(size, Ordering::Relaxed);
            let _ = self.shared.first_size.compare_exchange(
                0,
                size,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        let Ok(slot) = self.free_rx.try_recv() else {
            Counters::add(&counters.dropped_no_texture, 1);
            self.log_drop("every texture is still with the encoder", 1, Duration::ZERO);
            return Ok(true);
        };
        let converter = match &mut self.converter {
            Some(converter) => converter,
            slot_ref @ None => slot_ref.insert(Converter::new(
                &self.gpu,
                texture_size(&latest),
                self.output,
                self.fps,
            )?),
        };
        if let Err(error) = converter.convert(&latest, &self.pool[slot]) {
            let _ = self.free_tx.send(slot);
            return Err(error);
        }
        let frame = InputFrame {
            slot,
            texture: self.pool[slot].clone(),
            pts,
            duration: tick_offset(1, self.fps),
            created: Instant::now(),
        };
        match self.frames_tx.try_send(frame) {
            Ok(()) => {
                let counter = if fresh {
                    &counters.captured
                } else {
                    &counters.duplicated
                };
                Counters::add(counter, 1);
                Ok(true)
            }
            Err(TrySendError::Full(frame)) => {
                Counters::add(&counters.dropped_encoder_busy, 1);
                let _ = self.free_tx.send(frame.slot);
                self.log_drop("encoder queue full", 1, Duration::ZERO);
                Ok(true)
            }
            Err(TrySendError::Disconnected(frame)) => {
                let _ = self.free_tx.send(frame.slot);
                Ok(false)
            }
        }
    }

    /// Logs a dropped tick with its cause, at most once every few seconds so a struggling
    /// machine does not also flood the log.
    fn log_drop(&mut self, cause: &'static str, frames: u64, late: Duration) {
        const QUIET: Duration = Duration::from_secs(5);
        if self.last_drop_log.is_some_and(|at| at.elapsed() < QUIET) {
            return;
        }
        self.last_drop_log = Some(Instant::now());
        tracing::info!(
            cause,
            frames,
            late_ms = format_args!("{:.1}", late.as_secs_f64() * 1000.0),
            "frame dropped"
        );
    }
}

/// Time from the session origin to `tick`, exact to the nanosecond with no drift: tick
/// times are computed from the tick number, never accumulated.
fn tick_offset(tick: u64, fps: u32) -> Duration {
    let nanos = u128::from(tick) * 1_000_000_000 / u128::from(fps.max(1));
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

fn ticks_in(span: Duration, fps: u32) -> u64 {
    let ticks = span.as_nanos() * u128::from(fps.max(1)) / 1_000_000_000;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_times_do_not_drift() {
        // 60 fps does not divide a second into whole nanoseconds; after an hour the
        // schedule must still land exactly on the hour.
        assert_eq!(tick_offset(60 * 3600, 60), Duration::from_hours(1));
        assert_eq!(tick_offset(1, 60), Duration::from_nanos(16_666_666));
        assert_eq!(ticks_in(Duration::from_millis(50), 60), 3);
    }
}
