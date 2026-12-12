// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The supervisor: finds the game, keeps a recording session alive, saves clips, and
//! answers the control channel.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, bounded, never, select};
use feather_core::autostart::StartWithWindows;
use feather_core::bookmarks::{self, Bookmarks, SAME_MOMENT};
use feather_core::buffer::{self, BufferPlan};
use feather_core::client::Client;
use feather_core::config::ConfigError;
use feather_core::control::{
    Answer, BufferInfo, Event, Failure, FailureCode, GameInfo, KeyCapture, RecorderState,
    RecordingInfo, Request, Status, WindowEntry,
};
use feather_core::detect::{Libraries, classify};
use feather_core::encoding::{EncoderPicker, Engine, STRIKES};
use feather_core::feedback::Cue;
use feather_core::hotkey::{Hotkey, Pick};
use feather_core::notice::RepeatFilter;
use feather_core::notice_art::{Card, Kind, PREVIEW};
use feather_core::picture::Frame;
use feather_core::time::spoken_length;
use feather_core::{Codec, Config, MediaTime, disk};
use feather_win::autostart;
use feather_win::clock::Clock;
use feather_win::d3d::Gpu;
use feather_win::disk::free_bytes;
use feather_win::encoder::hardware_encoders;
use feather_win::input::KeyListener;
use feather_win::mux::{clip_file_name, local_time};
use feather_win::process::SingleInstance;
use feather_win::recorder::{BufferState, PendingClip, Recorder, RecorderSettings};
use feather_win::sound::Player;
use feather_win::toast::Toast;
use feather_win::tray::{Tray, TrayAction, TrayState};
use feather_win::window::{
    GameWindow, WindowHandle, better_window, find_game_window, foreground_exe, running_windows,
};
use feather_win::{ComApartment, MediaFoundation, console};
use feather_win::{library, process::elevated_beyond_us};

use crate::control::{Command, ControlServer, EventHub};
use crate::recording::{Finished, FinishingRecording, Recording, recover_all};
use crate::{clips, settings};

const SEARCH_EVERY: Duration = Duration::from_secs(2);
/// How long a window that failed to start is left alone before trying again.
const RETRY_AFTER: Duration = Duration::from_secs(15);
const STATS_EVERY: Duration = Duration::from_mins(1);
/// How long the same "no clip saved" reason stays quiet after it was shown.
const REFUSAL_QUIET: Duration = Duration::from_secs(30);
/// How often game library folders are looked up again (new installs, new drives).
const LIBRARIES_EVERY: Duration = Duration::from_mins(5);
const DISK_CHECK_EVERY: Duration = Duration::from_mins(1);
/// Clips waiting to be written. Saving faster than the disk is unusual; beyond this,
/// presses are refused instead of piling up memory.
const SAVE_QUEUE: usize = 4;
/// Folder for the disk buffer's segment files, inside the clips folder (so on the drive
/// the space check watches).
const BUFFER_DIR: &str = ".feather-buffer";
const PUMP_EVERY: Duration = Duration::from_millis(250);
const PICK_FOR: Duration = Duration::from_secs(15);
/// How often automatic recording retries while the game has not produced a picture yet.
const AUTO_RETRY_EVERY: Duration = Duration::from_secs(2);
/// How often a running session is checked for a better window or a new picture size.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// How long either has to hold before the session moves: a window dragged by its edge, or
/// another one glanced at, changes nothing.
const SETTLED: Duration = Duration::from_secs(3);
const SCREENSHOTS_DIR: &str = "Screenshots";
/// How long the saver waits for the recorder to hand over a screenshot.
const SHOT_WAIT: Duration = Duration::from_secs(2);
const COMMAND_QUEUE: usize = 16;

/// Runs the recorder until it is quit. `show_window` opens the window as well (Feather
/// opened by someone, rather than started at sign-in).
pub(crate) fn run(show_window: bool) -> Result<()> {
    // A second launch (double-clicking the shortcut again) opens the UI instead of
    // starting a recorder that would fight the first one for the hotkey.
    let Some(_instance) = SingleInstance::claim("feather-recorder")? else {
        if show_window {
            tracing::info!("Feather is already running; opening its window instead");
            ask_running_recorder_for_window();
        }
        return Ok(());
    };
    let config_path = settings::config_path()?;
    let first_run = !config_path.exists();
    let config = settings::load_or_create(&config_path)?;
    if let Some(dir) = settings::local_dir() {
        feather_win::audio_capture::guard_process_loopback(&dir);
    }
    crate::probe::decide_process_loopback();
    let output_dir = settings::output_dir(&config)?;
    std::fs::create_dir_all(&output_dir)
        .with_context(|| format!("creating {}", output_dir.display()))?;

    let _com = ComApartment::init_mta()?;
    let _media_foundation = MediaFoundation::start()?;
    let gpu = Gpu::new().context("creating the D3D11 device")?;
    tracing::info!(
        gpu = %gpu.adapter().name,
        config = %config_path.display(),
        clips = %output_dir.display(),
        "Feather ready"
    );

    let (keys, [hotkey_rx, record_rx, bookmark_rx, screenshot_rx]) = KeySenders::channels();
    let clip_key = config.clip_key()?;
    let hotkeys = KeyListener::spawn().context("listening for hotkeys")?;
    hotkeys.bind(keys.bindings(&config)?);
    let (shutdown_tx, shutdown_rx) = bounded(1);
    console::on_shutdown(shutdown_tx)?;

    let events = EventHub::default();
    let (command_tx, command_rx) = bounded::<Command>(COMMAND_QUEUE);
    let control =
        match ControlServer::start(settings::local_dir().as_deref(), command_tx, events.clone()) {
            Ok(server) => {
                tracing::info!(address = %server.address(), "control channel listening");
                Some(server)
            }
            Err(error) => {
                tracing::warn!(%error, "control channel unavailable; no UI can attach");
                None
            }
        };
    let (outcome_tx, outcome_rx) = bounded::<SaveOutcome>(SAVE_QUEUE);
    let saver = Saver::spawn(events.clone(), outcome_tx)?;
    let (tray_tx, tray_rx) = bounded::<TrayAction>(8);
    let tray = Tray::spawn(tray_tx).context("adding the tray icon")?;
    announce_at_start(&tray, &events, &output_dir);
    crate::recording::update_old_files(&output_dir);
    if first_run {
        tray.notify(
            "Feather is running",
            &format!(
                "Closing the window leaves it in the tray, out of the way. Press {clip_key} in a game \
                 to save the last {} s. To have it start with Windows, tick that in Settings.",
                config.clip_seconds
            ),
            false,
        );
    }
    if show_window {
        open_settings();
    }

    tracing::info!(
        "press {clip_key} to save the last {} s; quit from the tray icon or the Feather window",
        config.clip_seconds
    );
    repoint_autostart();
    let mut supervisor = Supervisor::new(Parts {
        gpu,
        config,
        config_path,
        output_dir,
        hotkeys,
        keys,
        clock: Clock::new()?,
        events,
        tray,
    });
    supervisor.check_hardware();
    supervisor.run(
        &Inputs {
            hotkey: hotkey_rx,
            record_hotkey: record_rx,
            bookmark_hotkey: bookmark_rx,
            screenshot_hotkey: screenshot_rx,
            shutdown: shutdown_rx,
            commands: command_rx,
            tray: tray_rx,
            outcomes: outcome_rx,
        },
        &saver,
    );
    supervisor.shutdown();
    saver.finish();
    drop(control);
    Ok(())
}

fn announce_at_start(tray: &Tray, events: &EventHub, output_dir: &Path) {
    for path in recover_all(output_dir) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        tray.notify(
            "Recovered a recording",
            &format!(
                "{name} was cut off when Feather stopped unexpectedly. What was written is saved."
            ),
            false,
        );
        publish_saved(events, &path);
    }
}

struct Supervisor {
    gpu: Gpu,
    config: Config,
    settings: RecorderSettings,
    config_path: PathBuf,
    output_dir: PathBuf,
    hotkeys: KeyListener,
    keys: KeySenders,
    picking: Option<Picking>,
    clock: Clock,
    /// Bookmark presses still inside the buffer, oldest first; a clip saved later takes
    /// the ones it covers.
    marks: VecDeque<MediaTime>,
    bookmarks_dir: Option<PathBuf>,
    long: LongRecording,
    events: EventHub,
    tray: Tray,
    /// The notice shown over the game; `None` if its window couldn't be made.
    toast: Option<Toast>,
    session: Option<Recorder>,
    /// Whether `session` has been stopped (it is kept so its buffer can still be clipped).
    stopped: bool,
    last_search: Option<Instant>,
    last_stats: Instant,
    last_stats_bytes: u64,
    failed: Option<(WindowHandle, Instant)>,
    last_status: Option<Status>,
    quit_requested: bool,
    disk: DiskWatch,
    autostart: StartWithWindows,
    player: Player,
    refusals: RepeatFilter,
    libraries: Libraries,
    libraries_at: Instant,
    locked: bool,
    failures_explained: std::collections::HashSet<String>,
    encoders: EncoderPicker,
    watch: SessionWatch,
}

/// Reasons to move a running session, each with when it was first seen.
#[derive(Debug, Default)]
struct SessionWatch {
    checked: Option<Instant>,
    better: Option<(WindowHandle, Instant)>,
    resized: Option<((u32, u32), Instant)>,
}

#[derive(Debug, Default)]
struct DiskWatch {
    free: Option<u64>,
    checked_at: Option<Instant>,
    /// Whether the user has been told the drive is low (cleared once it recovers).
    low_reported: bool,
}

#[derive(Default)]
struct LongRecording {
    current: Option<Recording>,
    finishing: Vec<FinishingRecording>,
    last_pump: Option<Instant>,
    /// The user stopped this session's automatic recording; don't start another until the
    /// next session.
    auto_declined: bool,
    last_auto_try: Option<Instant>,
}

/// A key being picked in settings: its steps, and when to give up waiting.
struct Picking {
    steps: Receiver<Pick>,
    until: Instant,
}

#[derive(Clone)]
struct KeySenders {
    clip: Sender<()>,
    record: Sender<()>,
    bookmark: Sender<()>,
    screenshot: Sender<()>,
}

impl KeySenders {
    fn bindings(&self, config: &Config) -> Result<Vec<(Hotkey, Sender<()>)>, ConfigError> {
        let mut bindings = vec![
            (config.clip_key()?, self.clip.clone()),
            (config.record_key()?, self.record.clone()),
        ];
        if let Some(key) = config.bookmark_key()? {
            bindings.push((key, self.bookmark.clone()));
        }
        if let Some(key) = config.screenshot_key()? {
            bindings.push((key, self.screenshot.clone()));
        }
        Ok(bindings)
    }

    /// A channel per key: these ends for the listeners, the receivers (clip, record,
    /// bookmark, screenshot) for the supervisor. One slot each, so presses coalesce.
    fn channels() -> (Self, [Receiver<()>; 4]) {
        let (clip, clip_rx) = bounded(1);
        let (record, record_rx) = bounded(1);
        let (bookmark, bookmark_rx) = bounded(1);
        let (screenshot, screenshot_rx) = bounded(1);
        (
            Self {
                clip,
                record,
                bookmark,
                screenshot,
            },
            [clip_rx, record_rx, bookmark_rx, screenshot_rx],
        )
    }
}

struct Inputs {
    hotkey: Receiver<()>,
    record_hotkey: Receiver<()>,
    bookmark_hotkey: Receiver<()>,
    screenshot_hotkey: Receiver<()>,
    shutdown: Receiver<()>,
    commands: Receiver<Command>,
    tray: Receiver<TrayAction>,
    outcomes: Receiver<SaveOutcome>,
}

struct Parts {
    gpu: Gpu,
    config: Config,
    config_path: PathBuf,
    output_dir: PathBuf,
    hotkeys: KeyListener,
    keys: KeySenders,
    clock: Clock,
    events: EventHub,
    tray: Tray,
}

impl Supervisor {
    fn new(parts: Parts) -> Self {
        let Parts {
            gpu,
            config,
            config_path,
            output_dir,
            hotkeys,
            keys,
            clock,
            events,
            tray,
        } = parts;
        let encoder = config.encoder;
        Self {
            gpu,
            settings: RecorderSettings::from_config(&config),
            player: build_player(&config),
            config,
            config_path,
            output_dir,
            hotkeys,
            keys,
            picking: None,
            clock,
            marks: VecDeque::new(),
            bookmarks_dir: bookmarks::folder(),
            long: LongRecording::default(),
            events,
            tray,
            toast: Toast::spawn()
                .map_err(|error| tracing::warn!("no notices over the game: {error:#}"))
                .ok(),
            session: None,
            stopped: true,
            last_search: None,
            last_stats: Instant::now(),
            last_stats_bytes: 0,
            failed: None,
            last_status: None,
            quit_requested: false,
            disk: DiskWatch::default(),
            autostart: read_autostart(),
            refusals: RepeatFilter::new(REFUSAL_QUIET),
            libraries: find_libraries(),
            libraries_at: Instant::now(),
            locked: false,
            failures_explained: std::collections::HashSet::new(),
            encoders: EncoderPicker::new(encoder),
            watch: SessionWatch::default(),
        }
    }

    /// Moves a running session when the game has outgrown it: its real window opened
    /// after a console or splash window was picked, or its picture changed size (it left
    /// its small starting window, or the resolution was changed). The session encodes at
    /// the size it started with, so either needs a new one; a long recording carries on
    /// in a new file.
    fn watch_session(&mut self) {
        if self
            .watch
            .checked
            .is_some_and(|at| at.elapsed() < WATCH_EVERY)
        {
            return;
        }
        let now = Instant::now();
        self.watch.checked = Some(now);
        let Some(session) = self.session.as_ref().filter(|_| !self.stopped) else {
            return;
        };
        let better = better_window(&self.config, &self.libraries, session.window());
        self.watch.better = match (&better, self.watch.better) {
            (Some(window), Some((handle, since))) if handle == window.handle => {
                Some((handle, since))
            }
            (Some(window), _) => Some((window.handle, now)),
            (None, _) => None,
        };
        self.watch.resized = match (session.resized_to(), self.watch.resized) {
            (Some(size), Some((seen, since))) if seen == size => Some((seen, since)),
            (Some(size), _) => Some((size, now)),
            (None, _) => None,
        };
        let settled = |since: Instant| now.saturating_duration_since(since) >= SETTLED;
        if let Some(window) = better
            && self.watch.better.is_some_and(|(_, since)| settled(since))
        {
            tracing::info!(
                game = %window.exe,
                from = %session.window().title,
                to = %window.title,
                size = format_args!("{}x{}", window.size.0, window.size.1),
                "moving to the game's main window"
            );
            self.restart_session();
        } else if let Some((size, since)) = self.watch.resized
            && settled(since)
        {
            tracing::info!(
                game = %session.window().exe,
                size = format_args!("{}x{}", size.0, size.1),
                "the game changed size; recording at the new size"
            );
            self.restart_session();
        }
    }

    /// Says what happened where the player is looking: `card` over the game while one is
    /// being recorded (if notices are on), otherwise a Windows notification with the
    /// card's title and `text`. Bad news is always a Windows notification as well, so it
    /// can be read again later.
    fn announce(&self, card: Card, text: &str) {
        let bad = card.kind == Kind::Failure;
        let title = card.title.clone();
        if !self.show_over_game(card) || bad {
            self.tray.notify(&title, text, bad);
        }
    }

    /// Shows `card` over the game being recorded. `false` if there is no game, notices
    /// are off, or the notice window could not be made.
    fn show_over_game(&self, card: Card) -> bool {
        let game = self
            .session
            .as_ref()
            .filter(|_| !self.stopped)
            .map(|session| session.window().handle);
        match (&self.toast, game) {
            (Some(toast), Some(window)) if self.config.game_notices => {
                toast.show(card, Some(window));
                true
            }
            _ => false,
        }
    }

    /// Looks for graphics card encoders, as at startup and before every session, so a
    /// driver installed meanwhile is noticed. Every hardware encoder does H.264; a card
    /// without the chosen codec is handled when its session starts.
    fn check_hardware(&mut self) {
        match hardware_encoders(Codec::H264) {
            Ok(found) => {
                let first = self.encoders.hardware().is_none();
                let changed = self.encoders.set_hardware(!found.is_empty());
                if first || changed {
                    tracing::info!(
                        encoders = ?found,
                        engine = ?self.encoders.engine(),
                        "graphics card encoders"
                    );
                }
            }
            Err(error) => tracing::warn!("could not look for graphics card encoders: {error:#}"),
        }
    }

    /// Counts a failure of the graphics card's encoder. The one that moves recording to
    /// the processor is announced, and the next search starts on it straight away.
    fn hardware_failed(&mut self) {
        if !self.encoders.hardware_failed(Instant::now()) {
            return;
        }
        tracing::warn!(
            strikes = STRIKES,
            "graphics card encoder keeps failing; recording on the processor"
        );
        self.tray.notify(
            "Recording on the processor",
            "The graphics card's video encoder kept failing, so Feather switched to the processor, at up to 720p. Restarting Feather, or changing the encoder in Settings, tries the graphics card again.",
            true,
        );
        self.failed = None;
        self.last_search = None;
    }

    fn run(&mut self, inputs: &Inputs, saver: &Saver) {
        // Without a control server the sender is gone; a disconnected channel is always
        // ready, so it is swapped for one that never is.
        let mut commands = inputs.commands.clone();
        loop {
            let picks = self
                .picking
                .as_ref()
                .map_or_else(never, |picking| picking.steps.clone());
            select! {
                recv(picks) -> step => {
                    if let Ok(step) = step {
                        self.picked(step);
                    }
                }
                recv(inputs.hotkey) -> _ => self.save_from_shortcut(saver),
                recv(inputs.record_hotkey) -> _ => self.toggle_recording_from_shortcut(),
                recv(inputs.bookmark_hotkey) -> _ => self.bookmark(),
                recv(inputs.screenshot_hotkey) -> _ => self.screenshot(saver),
                recv(commands) -> command => match command {
                    Ok(command) => self.handle(command, saver),
                    Err(_) => commands = never(),
                },
                recv(inputs.tray) -> action => match action {
                    Ok(TrayAction::SaveClip) => self.save_from_shortcut(saver),
                    Ok(TrayAction::ToggleRecording) => self.toggle_recording_from_shortcut(),
                    Ok(TrayAction::OpenClips) => open_folder(&self.output_dir),
                    Ok(TrayAction::OpenSettings) => open_settings(),
                    Ok(TrayAction::SessionLocked) => self.lock(),
                    Ok(TrayAction::SessionUnlocked) => {
                        tracing::info!("PC unlocked; looking for games again");
                        self.locked = false;
                        self.last_search = None;
                    }
                    Ok(TrayAction::Quit) | Err(_) => {
                        tracing::info!("quit from the tray");
                        return;
                    }
                },
                recv(inputs.outcomes) -> outcome => {
                    if let Ok(outcome) = outcome {
                        self.report(&outcome);
                    }
                }
                recv(inputs.shutdown) -> _ => {
                    tracing::info!("shutting down");
                    return;
                }
                default(PUMP_EVERY) => self.tick(),
            }
            if self
                .picking
                .as_ref()
                .is_some_and(|picking| Instant::now() >= picking.until)
            {
                self.stop_picking(KeyCapture::TimedOut);
            }
            self.pump_recording();
            self.collect_finished_recordings();
            if self.quit_requested {
                tracing::info!("quit requested over the control channel");
                return;
            }
            self.publish_status_if_changed();
        }
    }

    /// A save from the hotkey or the tray: there is no caller to answer, so a refusal is
    /// shown as a notification.
    fn save_from_shortcut(&mut self, saver: &Saver) {
        match self.save(saver) {
            Ok(()) => self.refusals.reset(),
            Err(failure) => {
                tracing::warn!("{}", failure.message);
                if self.refusals.allow(&failure.message, Instant::now()) {
                    self.announce(
                        Card::new(Kind::Failure, "Clip not saved", failure.message.as_str()),
                        &failure.message,
                    );
                }
            }
        }
    }

    /// Saves a clip and plays the matching sound at once: "saved" means accepted and being
    /// written, so the sound never waits on the disk.
    fn save(&mut self, saver: &Saver) -> Result<(), Failure> {
        let result = self.queue_clip(saver);
        self.player.play(if result.is_ok() {
            Cue::Saved
        } else {
            Cue::Refused
        });
        result
    }

    fn report(&self, outcome: &SaveOutcome) {
        match outcome {
            SaveOutcome::Saved { path, seconds } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                self.announce(
                    Card::new(Kind::Clip, "Clip saved", format!("Last {seconds} seconds")),
                    &name,
                );
            }
            SaveOutcome::Shot {
                path,
                preview,
                copied,
            } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy())
                    .unwrap_or_default();
                let detail = if *copied {
                    "Copied to clipboard"
                } else {
                    name.as_ref()
                };
                let mut card = Card::new(Kind::Screenshot, "Screenshot saved", detail);
                card.preview.clone_from(preview);
                self.announce(card, &name);
            }
            SaveOutcome::Failed(message) => {
                self.player.play(Cue::Refused);
                self.announce(
                    Card::new(Kind::Failure, "Clip not saved", message.as_str()),
                    message,
                );
            }
            SaveOutcome::ShotFailed(message) => {
                self.player.play(Cue::Refused);
                self.announce(
                    Card::new(Kind::Failure, "Screenshot not saved", message.as_str()),
                    message,
                );
            }
        }
    }

    fn handle(&mut self, command: Command, saver: &Saver) {
        let answer = match command.request {
            Request::GetStatus => Ok(Answer::Status(self.status())),
            Request::GetConfig => Ok(Answer::Config(self.config.clone())),
            Request::SetConfig(config) => self.set_config(*config).map(Answer::Config),
            Request::SaveClip => self.save(saver).map(|()| Answer::Accepted),
            Request::StartRecording => self.start_recording(false).map(|()| Answer::Accepted),
            Request::StopRecording => {
                self.stop_recording(true);
                Ok(Answer::Accepted)
            }
            Request::ListClips => clips::list(&self.output_dir)
                .map(Answer::Clips)
                .map_err(|e| Failure::new(FailureCode::Internal, e.to_string())),
            Request::SetStartWithWindows { enabled } => self
                .set_start_with_windows(enabled)
                .map(|()| Answer::Status(self.status())),
            Request::ListWindows => Ok(Answer::Windows(
                running_windows(&self.config, &self.libraries)
                    .into_iter()
                    .map(|w| WindowEntry {
                        exe: w.exe,
                        path: w.path,
                        title: w.title,
                        width: w.size.0,
                        height: w.size.1,
                        reason: w.reason,
                    })
                    .collect(),
            )),
            Request::AddGame { exe } => {
                let mut config = self.config.clone();
                config.add_game(exe.trim());
                self.set_config(config).map(Answer::Config)
            }
            Request::NeverRecord { exe } => {
                let mut config = self.config.clone();
                config.never(exe.trim());
                self.set_config(config).map(Answer::Config)
            }
            Request::Quit => {
                self.quit_requested = true;
                Ok(Answer::Done)
            }
            Request::OpenWindow => {
                open_settings();
                Ok(Answer::Done)
            }
            Request::CaptureKey => {
                self.start_picking();
                Ok(Answer::Accepted)
            }
            Request::CancelKeyCapture => {
                self.stop_picking(KeyCapture::Cancelled);
                Ok(Answer::Done)
            }
            Request::Hello { .. } | Request::Subscribe => Ok(Answer::Done),
        };
        let _ = command.reply.send(answer);
    }

    fn tick(&mut self) {
        if self
            .disk
            .checked_at
            .is_none_or(|at| at.elapsed() >= DISK_CHECK_EVERY)
        {
            self.check_disk();
            // Task Manager may have switched it off meanwhile; a registry read is cheap.
            self.autostart = read_autostart();
            // A drive filling up moves a disk buffer to memory (and back when there's room).
            self.update_buffer();
        }
        self.check_buffer();
        if let Some(session) = &mut self.session
            && !self.stopped
            && !session.is_running()
        {
            self.stopped = true;
            let mut encoder_failed = false;
            match session.stop() {
                Ok(()) => tracing::info!(game = %session.window().exe, "recording ended"),
                Err(error) => {
                    tracing::error!(game = %session.window().exe, "recording failed: {error:#}");
                    encoder_failed = error.is_encoder()
                        && session.engine() == Engine::Hardware
                        && !self.gpu.is_lost();
                }
            }
            self.stop_recording(false);
            if encoder_failed {
                self.hardware_failed();
            }
        }
        if self.stopped {
            self.search();
        } else {
            self.watch_session();
            if self.last_stats.elapsed() >= STATS_EVERY {
                self.log_stats();
            }
        }
    }

    fn buffer_dir(&self) -> PathBuf {
        self.output_dir.join(BUFFER_DIR)
    }

    /// The buffer arrangement for the current config and drive. The buffer's own files
    /// count as room it has, or a disk buffer would crowd itself out.
    fn buffer_plan(&self) -> BufferPlan {
        let own = self
            .session
            .as_ref()
            .map_or(0, |s| s.buffer_state().files.1);
        buffer::plan(&self.config, self.disk.free.map(|free| free + own))
    }

    fn update_buffer(&mut self) {
        let plan = self.buffer_plan();
        if let Some(session) = &mut self.session
            && !self.stopped
            && session.buffer_state().plan != plan
        {
            tracing::info!(
                storage = ?plan.storage,
                reason = ?plan.reason,
                seconds = plan.length.as_secs(),
                "buffer changed"
            );
            session.set_buffer(plan);
        }
    }

    /// Tells the user, once, when a disk buffer had to move to memory.
    fn check_buffer(&mut self) {
        let failure = self.session.as_mut().and_then(Recorder::check_buffer);
        if let Some(failure) = failure {
            self.tray.notify(
                "Buffer moved to memory",
                &format!(
                    "Writing the buffer to the clips drive failed ({failure}). Recording carries on in memory."
                ),
                true,
            );
        }
    }

    /// Re-reads free space on the clips drive and warns once when it gets too low to save a
    /// typical clip. Recording carries on either way: the buffer lives in memory.
    fn check_disk(&mut self) -> Option<u64> {
        self.disk.checked_at = Some(Instant::now());
        self.disk.free = match free_bytes(&self.output_dir) {
            Ok(free) => Some(free),
            Err(error) => {
                tracing::warn!(dir = %self.output_dir.display(), "free space unknown: {error:#}");
                None
            }
        };
        let free = self.disk.free?;
        let low = disk::is_low(free, &self.config);
        if low && !self.disk.low_reported {
            self.disk.low_reported = true;
            tracing::warn!(free = %disk::format_bytes(free), "clips drive nearly full");
            self.tray.notify(
                "Clips drive nearly full",
                &format!(
                    "Only {} free. Recording carries on, but clips won't save until there's more room.",
                    disk::format_bytes(free)
                ),
                true,
            );
        } else if !low && self.disk.low_reported {
            self.disk.low_reported = false;
            tracing::info!(free = %disk::format_bytes(free), "clips drive has room again");
        }
        Some(free)
    }

    /// Locking the PC stops capture (the lock screen is never recorded). The buffer is
    /// kept, so a clip can still be saved from before the lock.
    fn lock(&mut self) {
        self.locked = true;
        if let Some(session) = &mut self.session
            && !self.stopped
        {
            self.stopped = true;
            if let Err(error) = session.stop() {
                tracing::warn!("recording stopped with an error: {error:#}");
            }
            tracing::info!("PC locked; recording paused");
        }
        self.stop_recording(false);
    }

    fn search(&mut self) {
        if self.locked
            || self
                .last_search
                .is_some_and(|at| at.elapsed() < SEARCH_EVERY)
        {
            return;
        }
        self.last_search = Some(Instant::now());
        if self.libraries_at.elapsed() >= LIBRARIES_EVERY {
            self.libraries = find_libraries();
            self.libraries_at = Instant::now();
        }
        let Some(window) = find_game_window(&self.config, &self.libraries, None) else {
            return;
        };
        if let Some((handle, at)) = self.failed
            && handle == window.handle
            && at.elapsed() < RETRY_AFTER
        {
            return;
        }
        self.start(&window);
    }

    fn start(&mut self, window: &GameWindow) {
        let started = Instant::now();
        // A driver update or crash takes the graphics device away for good; everything
        // made with it fails from then on, so a new one is made here.
        if self.gpu.is_lost() {
            match Gpu::new() {
                Ok(gpu) => {
                    tracing::warn!(gpu = %gpu.adapter().name, "graphics device was lost; made a new one");
                    self.gpu = gpu;
                }
                Err(error) => {
                    tracing::error!(
                        "graphics device was lost and can't be made again yet: {error:#}"
                    );
                    self.failed = Some((window.handle, Instant::now()));
                    return;
                }
            }
        }
        self.watch = SessionWatch::default();
        self.check_hardware();
        let settings = RecorderSettings {
            buffer: self.buffer_plan(),
            engine: self.encoders.engine(),
            ..self.settings
        };
        match Recorder::start(&self.gpu, window.clone(), settings, &self.buffer_dir()) {
            Ok(recorder) => {
                let (width, height) = recorder.output_size();
                tracing::info!(
                    game = %window.exe,
                    title = %window.title,
                    why = %window.reason,
                    encoder = recorder.encoder_name(),
                    reason = ?self.encoders.processor_reason(),
                    size = format_args!("{width}x{height}"),
                    fps = recorder.fps(),
                    startup_ms = started.elapsed().as_millis(),
                    "recording"
                );
                self.session = Some(recorder);
                self.stopped = false;
                self.long.auto_declined = false;
                self.long.last_auto_try = None;
                self.failed = None;
                self.last_stats = Instant::now();
                self.last_stats_bytes = 0;
            }
            Err(error) => {
                tracing::error!(game = %window.exe, "could not start recording: {error:#}");
                if self.gpu.is_lost() {
                    self.last_search = None;
                    return;
                }
                self.failed = Some((window.handle, Instant::now()));
                if error.is_encoder() && settings.engine == Engine::Hardware {
                    self.hardware_failed();
                    if self.encoders.engine() == Engine::Processor {
                        return;
                    }
                }
                if self.failures_explained.insert(window.exe.to_lowercase()) {
                    let admin = elevated_beyond_us(window.process_id) == Some(true);
                    let text = if admin {
                        format!(
                            "{} runs as administrator. To record it, start Feather as administrator too.",
                            window.exe
                        )
                    } else {
                        format!("{}: {error:#}", window.exe)
                    };
                    self.tray.notify("Can't record this game", &text, true);
                }
            }
        }
    }

    /// Stops the current session so the next tick starts one with the current settings.
    /// The stopped session is kept, so its buffer can still be clipped meanwhile.
    fn restart_session(&mut self) {
        if let Some(session) = &mut self.session
            && !self.stopped
        {
            self.stopped = true;
            if let Err(error) = session.stop() {
                tracing::warn!("recorder stopped with an error: {error:#}");
            }
        }
        self.stop_recording(false);
        self.last_search = None;
        self.failed = None;
    }

    /// The record hotkey or tray item: stops the recording, or starts one. A refusal is
    /// shown once per reason, like a refused clip.
    fn toggle_recording_from_shortcut(&mut self) {
        if self.long.current.is_some() {
            self.stop_recording(true);
            return;
        }
        match self.start_recording(false) {
            Ok(()) => self.refusals.reset(),
            Err(failure) => {
                tracing::warn!("{}", failure.message);
                self.player.play(Cue::Refused);
                if self.refusals.allow(&failure.message, Instant::now()) {
                    self.tray.notify("Not recording", &failure.message, true);
                }
            }
        }
    }

    /// Listens for the next key pressed anywhere, for settings. Hotkeys rest meanwhile;
    /// one capture at a time, so a new one ends any still running.
    fn start_picking(&mut self) {
        self.stop_picking(KeyCapture::Cancelled);
        let (steps_tx, steps) = bounded(16);
        self.hotkeys.start_picking(steps_tx);
        self.picking = Some(Picking {
            steps,
            until: Instant::now() + PICK_FOR,
        });
        self.events
            .publish(&Event::KeyCapture(KeyCapture::Waiting { held: Vec::new() }));
        tracing::info!("listening for a new hotkey");
    }

    /// A step of picking a key: passed on, and the end of it ends the capture.
    fn picked(&mut self, step: Pick) {
        let outcome = match step {
            Pick::Waiting(held) => {
                let held = held.names().into_iter().map(str::to_owned).collect();
                self.events
                    .publish(&Event::KeyCapture(KeyCapture::Waiting { held }));
                return;
            }
            Pick::Picked(key) => KeyCapture::Picked {
                key: key.to_string(),
            },
            Pick::Cleared => KeyCapture::Cleared,
            Pick::Cancelled => KeyCapture::Cancelled,
        };
        self.stop_picking(outcome);
    }

    fn stop_picking(&mut self, outcome: KeyCapture) {
        if self.picking.take().is_some() {
            self.hotkeys.stop_picking();
            tracing::info!(?outcome, "stopped listening for a hotkey");
            self.events.publish(&Event::KeyCapture(outcome));
        }
    }

    /// The bookmark hotkey: marks this moment for whatever clip is saved around it, and
    /// in the long recording if one is running.
    fn bookmark(&mut self) {
        if self.session.is_none() || self.stopped {
            let message = "nothing to bookmark: no game is being recorded";
            tracing::info!("{message}");
            self.player.play(Cue::Refused);
            if self.refusals.allow(message, Instant::now()) {
                self.tray
                    .notify("No bookmark", "No game is being recorded.", true);
            }
            return;
        }
        let now = self.clock.now();
        self.player.play(Cue::Bookmarked);
        let reach = self.config.buffer_duration() + SAME_MOMENT;
        while self
            .marks
            .front()
            .is_some_and(|&at| now.saturating_since(at) > reach)
        {
            self.marks.pop_front();
        }
        if self
            .marks
            .back()
            .is_some_and(|&last| now.saturating_since(last) < SAME_MOMENT)
        {
            return;
        }
        if self.marks.len() >= bookmarks::MOST {
            self.marks.pop_front();
        }
        self.marks.push_back(now);
        if let (Some(recording), Some(dir)) = (&mut self.long.current, &self.bookmarks_dir) {
            recording.bookmark(now, dir);
        }
        tracing::info!(held = self.marks.len(), "bookmarked");
        let detail = match self.marks.len() {
            1 => String::from("1 bookmark"),
            count => format!("{count} bookmarks"),
        };
        self.show_over_game(Card::new(Kind::Bookmark, "Bookmarked", detail));
    }

    /// The screenshot hotkey: a picture of the game as it is now, at its own size, saved
    /// as PNG in a `Screenshots` folder beside the clips.
    fn screenshot(&mut self, saver: &Saver) {
        let refuse = |this: &mut Self, message: &str| {
            tracing::info!("no screenshot: {message}");
            this.player.play(Cue::Refused);
            if this.refusals.allow(message, Instant::now()) {
                this.tray.notify("No screenshot", message, true);
            }
        };
        let Some(session) = self.session.as_ref().filter(|_| !self.stopped) else {
            refuse(self, "No game is being recorded.");
            return;
        };
        let name = clip_file_name(&session.window().exe, local_time());
        let name = name.strip_suffix(".mp4").unwrap_or(&name);
        let path = self
            .output_dir
            .join(SCREENSHOTS_DIR)
            .join(format!("{name}.png"));
        let job = Job::Shot {
            frame: session.screenshot(),
            path,
            to_clipboard: self.config.screenshot_clipboard,
        };
        if saver.submit(job) {
            self.player.play(Cue::Screenshot);
        } else {
            refuse(
                self,
                "Clips are still being written; try again in a moment.",
            );
        }
    }

    fn start_recording(&mut self, automatic: bool) -> Result<(), Failure> {
        if self.long.current.is_some() {
            return Ok(());
        }
        if self.session.is_none() || self.stopped {
            let message = match foreground_exe() {
                Some(exe) if !self.config.is_game(&exe) => {
                    format!("{exe} isn't being recorded. Add it in the Feather window's Games tab.")
                }
                _ => String::from("no game is running"),
            };
            return Err(Failure::new(FailureCode::NothingRecorded, message));
        }
        if let Some(free) = self.check_disk()
            && let Err(shortage) = disk::check_recording_start(free, &self.config)
        {
            return Err(Failure::new(FailureCode::DiskFull, shortage.to_string()));
        }
        let Some(session) = &self.session else {
            return Err(Failure::new(
                FailureCode::NothingRecorded,
                "no game is running",
            ));
        };
        let exe = session.window().exe.clone();
        let name = clip_file_name(&exe, local_time());
        let stem = name.strip_suffix(".mp4").unwrap_or(&name);
        let recording = Recording::start(session, &self.output_dir, stem, automatic)
            .map_err(|e| Failure::new(FailureCode::NothingRecorded, format!("{e:#}")))?;
        tracing::info!(game = %exe, automatic, "long recording started");
        self.player.play(Cue::RecordingStarted);
        let stop_key = key_name(self.config.record_key());
        let card = Card::new(Kind::Recording, "Recording", format!("{stop_key} stops it"));
        if automatic {
            self.announce(
                card,
                &format!("The whole {exe} session is being saved. {stop_key} stops it."),
            );
        } else {
            self.show_over_game(card);
        }
        self.long.current = Some(recording);
        self.long.last_pump = Some(Instant::now());
        Ok(())
    }

    /// Ends the long recording, if any. The file is closed in the background and the
    /// result shown when it is done. `by_user` marks a stop from the key, tray or UI.
    fn stop_recording(&mut self, by_user: bool) {
        let Some(recording) = self.long.current.take() else {
            return;
        };
        if recording.automatic && by_user {
            self.long.auto_declined = true;
        }
        tracing::info!(
            game = %recording.game,
            seconds = recording.seconds(),
            wall_seconds = recording.elapsed().as_secs(),
            by_user,
            "long recording stopping"
        );
        self.player.play(Cue::RecordingStopped);
        self.long
            .finishing
            .push(recording.finish(self.session.as_ref()));
    }

    /// Feeds the long recording, stops it when the drive runs low or cannot keep up, and
    /// starts one when automatic recording is on.
    fn pump_recording(&mut self) {
        if self
            .long
            .last_pump
            .is_some_and(|at| at.elapsed() < PUMP_EVERY)
        {
            return;
        }
        self.long.last_pump = Some(Instant::now());
        if let (Some(recording), Some(session)) = (&mut self.long.current, &self.session) {
            if !recording.pump(session) {
                self.stop_recording(false);
            } else if self.disk.free.is_some_and(disk::recording_must_stop) {
                tracing::warn!("clips drive down to the reserve; stopping the recording");
                self.tray.notify(
                    "Recording stopped",
                    &format!(
                        "The clips drive is down to {} free. What was recorded is saved.",
                        disk::format_bytes(self.disk.free.unwrap_or(0))
                    ),
                    true,
                );
                self.stop_recording(false);
            }
            return;
        }
        let auto_due = self.config.auto_record
            && !self.long.auto_declined
            && !self.stopped
            && self.session.is_some()
            && self
                .long
                .last_auto_try
                .is_none_or(|at| at.elapsed() >= AUTO_RETRY_EVERY);
        if auto_due {
            self.long.last_auto_try = Some(Instant::now());
            if let Err(failure) = self.start_recording(true) {
                // The first seconds of a session have no keyframe yet; that clears itself.
                if failure.code == FailureCode::DiskFull
                    && self.refusals.allow(&failure.message, Instant::now())
                {
                    self.tray
                        .notify("Not recording this session", &failure.message, true);
                }
                tracing::debug!("automatic recording not started: {}", failure.message);
            }
        }
    }

    fn collect_finished_recordings(&mut self) {
        if self.long.finishing.iter().all(|f| !f.is_done()) {
            return;
        }
        let (done, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.long.finishing)
            .into_iter()
            .partition(FinishingRecording::is_done);
        self.long.finishing = waiting;
        for finishing in done {
            self.report_recording(finishing.join());
        }
    }

    fn report_recording(&self, finished: Finished) {
        match finished {
            Finished::Saved { path, seconds } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                tracing::info!(file = %path.display(), seconds, "recording saved");
                publish_saved(&self.events, &path);
                self.announce(
                    Card::new(
                        Kind::Recording,
                        "Recording saved",
                        spoken_length(Duration::from_secs(seconds)),
                    ),
                    &name,
                );
            }
            Finished::Failed { message, kept } => {
                self.player.play(Cue::Refused);
                self.events.publish(&Event::ClipFailed {
                    message: message.clone(),
                });
                let text = match &kept {
                    Some(path) => {
                        publish_saved(&self.events, path);
                        format!(
                            "{message}. What was recorded until then is saved as {}.",
                            path.file_name()
                                .map(|n| n.to_string_lossy())
                                .unwrap_or_default()
                        )
                    }
                    None => message,
                };
                self.tray.notify("Recording failed", &text, true);
            }
        }
    }

    fn queue_clip(&mut self, saver: &Saver) -> Result<(), Failure> {
        let Some(session) = &self.session else {
            // The game in front is usually the one the user expected to be recorded.
            let message = match foreground_exe() {
                Some(exe) if !self.config.is_game(&exe) => {
                    format!("{exe} isn't being recorded. Add it in the Feather window's Games tab.")
                }
                _ => String::from("nothing recorded yet: no game has been running"),
            };
            return Err(Failure::new(FailureCode::NothingRecorded, message));
        };
        let clip = session
            .clip(self.config.clip_duration())
            .map_err(|e| Failure::new(FailureCode::NothingRecorded, format!("{e:#}")))?;
        let exe = session.window().exe.clone();
        // Read fresh: a minute is long enough for a download to eat the room. If the
        // drive cannot be read, the save is attempted and any failure is reported then.
        if let Some(free) = self.check_disk()
            && let Err(shortage) = disk::check_save(free, clip.payload_bytes())
        {
            return Err(Failure::new(FailureCode::DiskFull, shortage.to_string()));
        }
        let path = self.output_dir.join(clip_file_name(&exe, local_time()));
        let marks = clip
            .span()
            .map(|(origin, length)| {
                Bookmarks::from_times(self.marks.iter().copied(), origin, length)
            })
            .unwrap_or_default();
        if saver.submit(Job::Clip { clip, path, marks }) {
            Ok(())
        } else {
            Err(Failure::new(
                FailureCode::Busy,
                "clips are still being written; try again in a moment",
            ))
        }
    }

    /// Validates, saves and applies a new config. On any failure the old config stays in
    /// effect, on disk and in memory.
    fn set_config(&mut self, config: Config) -> Result<Config, Failure> {
        let invalid = |message: String| Failure::new(FailureCode::InvalidConfig, message);
        config.validate().map_err(|e| invalid(e.to_string()))?;
        if let Some(path) = &config.custom_sound {
            read_custom_sound(path, &config).map_err(invalid)?;
        }
        let output_dir = settings::output_dir(&config).map_err(|e| invalid(format!("{e:#}")))?;
        std::fs::create_dir_all(&output_dir)
            .map_err(|e| invalid(format!("cannot use {}: {e}", output_dir.display())))?;

        let bindings = self
            .keys
            .bindings(&config)
            .map_err(|e| invalid(e.to_string()))?;
        settings::save(&self.config_path, &config)
            .map_err(|error| Failure::new(FailureCode::Internal, format!("{error:#}")))?;
        self.hotkeys.bind(bindings);

        let sound_changed = (config.save_sound, config.sound_volume, &config.custom_sound)
            != (
                self.config.save_sound,
                self.config.sound_volume,
                &self.config.custom_sound,
            );
        if sound_changed {
            self.player = build_player(&config);
        }
        let settings = RecorderSettings::from_config(&config);
        // The buffer's length and storage change in place; a new clips folder moves its
        // files, so that restarts.
        let encoder_changed = self.encoders.set_choice(config.encoder);
        let games_changed = (&config.games, &config.never_record, config.auto_detect)
            != (
                &self.config.games,
                &self.config.never_record,
                self.config.auto_detect,
            );
        // A change to the games only ends the session when the game being recorded is no
        // longer one: adding some other game must not cost this one its buffer.
        let game_dropped = games_changed
            && self
                .session
                .as_ref()
                .filter(|_| !self.stopped)
                .is_some_and(|s| classify(&config, &self.libraries, &s.window().path).is_none());
        let restart = settings.needs_restart(&self.settings)
            || encoder_changed
            || output_dir != self.output_dir
            || game_dropped;
        if games_changed {
            self.last_search = None;
            self.failed = None;
        }
        self.settings = settings;
        self.output_dir = output_dir;
        self.config = config;
        if restart {
            self.restart_session();
        }
        // A new folder may be on another drive, and new settings change a clip's size.
        self.check_disk();
        if !restart {
            self.update_buffer();
        }
        tracing::info!(restart, "config updated");
        self.events
            .publish(&Event::ConfigChanged(self.config.clone()));
        Ok(self.config.clone())
    }

    fn set_start_with_windows(&mut self, enabled: bool) -> Result<(), Failure> {
        let result = if enabled {
            std::env::current_exe()
                .map_err(feather_win::Error::Io)
                .and_then(|exe| autostart::enable(&exe))
        } else {
            autostart::disable()
        };
        self.autostart = read_autostart();
        result.map_err(|e| {
            Failure::new(
                FailureCode::Internal,
                format!("could not change starting with Windows: {e:#}"),
            )
        })?;
        tracing::info!(state = ?self.autostart, "start with Windows changed");
        Ok(())
    }

    fn status(&self) -> Status {
        let live = self.session.as_ref().filter(|_| !self.stopped);
        Status {
            state: if live.is_some() {
                RecorderState::Recording
            } else {
                RecorderState::WaitingForGame
            },
            game: live.map(|s| GameInfo {
                exe: s.window().exe.clone(),
                title: s.window().title.clone(),
                reason: Some(s.window().reason),
            }),
            encoder: live.map(|s| s.encoder_name().to_owned()),
            processor: match live {
                Some(session) if session.engine() == Engine::Hardware => None,
                _ => self.encoders.processor_reason(),
            },
            hardware_encoder: self.encoders.hardware(),
            resolution: live.map(|s| {
                let (width, height) = s.output_size();
                [width, height]
            }),
            fps: live.map_or(self.config.fps, Recorder::fps),
            buffered_seconds: self.session.as_ref().map_or(0, |s| s.buffered().as_secs()),
            audio_tracks: live.map_or_else(Vec::new, |s| {
                s.audio_tracks().iter().map(ToString::to_string).collect()
            }),
            hotkey: key_name(self.config.clip_key()),
            clip_seconds: self.config.clip_seconds,
            clips_dir: self.output_dir.clone(),
            disk_free_bytes: self.disk.free,
            disk_low: self
                .disk
                .free
                .is_some_and(|free| disk::is_low(free, &self.config)),
            start_with_windows: self.autostart,
            recording: self.long.current.as_ref().map(|r| RecordingInfo {
                seconds: r.seconds(),
                bytes: r.bytes(),
                automatic: r.automatic,
            }),
            record_hotkey: key_name(self.config.record_key()),
            bookmark_hotkey: self
                .config
                .bookmark_key()
                .ok()
                .flatten()
                .map(|key| key.to_string())
                .unwrap_or_default(),
            screenshot_hotkey: self
                .config
                .screenshot_key()
                .ok()
                .flatten()
                .map(|key| key.to_string())
                .unwrap_or_default(),
            buffer: live.map(|s| buffer_info(&s.buffer_state())),
        }
    }

    fn publish_status_if_changed(&mut self) {
        let status = self.status();
        if self.last_status.as_ref() != Some(&status) {
            // The tray only changes when what it shows does, not on every progress tick.
            let shown = |s: &Status| (tray_state(s), s.recording.is_some(), tooltip(s));
            let now = shown(&status);
            if self.last_status.as_ref().map(shown) != Some(now.clone()) {
                self.tray.set(now.0, now.1, &now.2);
            }
            self.events.publish(&Event::Status(status.clone()));
            self.last_status = Some(status);
        }
    }

    fn log_stats(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        let stats = session.stats();
        let buffer = session.buffer_state();
        let interval = self.last_stats.elapsed();
        let bytes = stats.encoded_bytes.saturating_sub(self.last_stats_bytes);
        self.last_stats = Instant::now();
        self.last_stats_bytes = stats.encoded_bytes;
        tracing::info!(
            captured = stats.captured,
            duplicated = stats.duplicated,
            dropped_busy = stats.dropped_encoder_busy,
            dropped_no_texture = stats.dropped_no_texture,
            dropped_late = stats.dropped_late,
            worst_wake_ms = format_args!("{:.1}", stats.worst_wake_late.as_secs_f64() * 1000.0),
            worst_encode_ms = format_args!("{:.1}", stats.worst_encode.as_secs_f64() * 1000.0),
            encoded = stats.encoded,
            mbps = format_args!("{:.2}", megabits_per_second(bytes, interval)),
            buffered_s = stats.buffered.as_secs(),
            buffered_mb = stats.buffered_bytes / (1024 * 1024),
            buffer = ?buffer.plan.storage,
            buffer_disk_mb = buffer.disk_bytes / (1024 * 1024),
            buffer_files = buffer.files.0,
            audio = %format_audio(&stats.audio_buffered),
            "session"
        );
    }

    fn shutdown(&mut self) {
        self.events.publish(&Event::Stopping);
        if let Some(session) = &mut self.session
            && !self.stopped
            && let Err(error) = session.stop()
        {
            tracing::warn!("recorder stopped with an error: {error:#}");
        }
        self.stopped = true;
        self.stop_recording(false);
        // Quitting waits for recordings to be closed properly; it takes a moment at most.
        for finishing in std::mem::take(&mut self.long.finishing) {
            self.report_recording(finishing.join());
        }
        self.session = None;
        // Its files deleted themselves when the session let go of them; the empty folder
        // goes too. (Not empty means another Feather is using it; leave it.)
        let _ = std::fs::remove_dir(self.buffer_dir());
        self.events.drain(Duration::from_millis(500));
    }
}

/// A hotkey as shown; a config in effect has been validated, so this never says why not.
fn key_name(key: Result<Hotkey, ConfigError>) -> String {
    key.map(|key| key.to_string()).unwrap_or_default()
}

/// The sounds for `config`. A custom file that cannot be used is logged and the built-in
/// tone plays instead, so a moved or deleted file never silences the feedback.
fn build_player(config: &Config) -> Player {
    let volume = u8::try_from(config.sound_volume.min(100)).unwrap_or(100);
    let custom = config.custom_sound.as_deref().and_then(|path| {
        std::fs::read(path)
            .map_err(|e| tracing::warn!(path = %path.display(), "custom sound unreadable: {e}"))
            .ok()
    });
    let (player, problem) = Player::new(config.save_sound, volume, custom.as_deref());
    if let (Some(problem), Some(path)) = (problem, &config.custom_sound) {
        tracing::warn!(path = %path.display(), "custom sound not used: {problem}");
    }
    player
}

fn read_custom_sound(path: &Path, config: &Config) -> Result<(), String> {
    let file = std::fs::read(path).map_err(|e| format!("custom sound {}: {e}", path.display()))?;
    let volume = u8::try_from(config.sound_volume.min(100)).unwrap_or(100);
    feather_core::feedback::scale_wav(&file, volume)
        .map(drop)
        .map_err(|e| format!("custom sound {}: {e}", path.display()))
}

/// Game library folders, logged so a missed game can be explained from the log.
fn find_libraries() -> Libraries {
    let libraries = library::find();
    tracing::info!(folders = libraries.len(), "game library folders found");
    libraries
}

/// Start-with-Windows as the registry has it; unreadable counts as off, and is logged.
fn read_autostart() -> StartWithWindows {
    autostart::state().unwrap_or_else(|error| {
        tracing::warn!("start with Windows unknown: {error:#}");
        StartWithWindows::Off
    })
}

/// If Feather starts with Windows from a folder it has since moved out of, points the
/// entry here, keeping any Task Manager choice.
fn repoint_autostart() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    match autostart::repoint(&exe) {
        Ok(true) => tracing::info!(exe = %exe.display(), "start with Windows now points here"),
        Ok(false) => {}
        Err(error) => tracing::warn!("could not update start with Windows: {error:#}"),
    }
}

fn tray_state(status: &Status) -> TrayState {
    match status.state {
        RecorderState::Recording => TrayState::Recording,
        RecorderState::WaitingForGame => TrayState::Waiting,
    }
}

fn tooltip(status: &Status) -> String {
    if let (Some(game), Some(recording)) = (&status.game, &status.recording) {
        return format!(
            "Feather: recording all of {} ({})\n{} stops it",
            game.exe,
            spoken_length(Duration::from_secs(recording.seconds)),
            status.record_hotkey
        );
    }
    match &status.game {
        Some(game) => format!(
            "Feather: recording {}\n{} saves the last {} s",
            game.exe, status.hotkey, status.clip_seconds
        ),
        None => String::from("Feather: waiting for a game"),
    }
}

fn open_folder(dir: &Path) {
    if let Err(error) = Process::new("explorer.exe").arg(dir).spawn() {
        tracing::warn!(%error, dir = %dir.display(), "could not open the clips folder");
    }
}

/// Has the recorder already running open the window, so it's that recorder's own: a window
/// opened from here would belong to this short-lived process instead, and its sounds (a
/// clip previewed while a game records) would land in the recording. Opens it from here
/// if the recorder can't be reached, say while it is still starting.
fn ask_running_recorder_for_window() {
    let asked = feather_core::client::default_connection_file()
        .ok_or_else(|| String::from("no connection file"))
        .and_then(|file| Client::connect(&file).map_err(|e| e.to_string()))
        .and_then(|mut client| client.call(Request::OpenWindow).map_err(|e| e.to_string()));
    if let Err(error) = asked {
        tracing::info!("the running recorder couldn't open the window ({error}); opening it here");
        open_settings();
    }
}

fn open_settings() {
    let opened = std::env::current_exe()
        .and_then(|exe| Process::new(exe).arg(feather_ui::WINDOW_ARG).spawn());
    if let Err(error) = opened {
        tracing::warn!(%error, "could not open the window");
    }
}

#[derive(Debug)]
enum SaveOutcome {
    Saved {
        path: PathBuf,
        seconds: u64,
    },
    Failed(String),
    Shot {
        path: PathBuf,
        /// A small copy of the picture for the notice over the game.
        preview: Option<Frame>,
        /// Whether it also went to the clipboard.
        copied: bool,
    },
    ShotFailed(String),
}

enum Job {
    Clip {
        clip: PendingClip,
        path: PathBuf,
        marks: Bookmarks,
    },
    Shot {
        frame: Receiver<feather_win::Result<Frame>>,
        path: PathBuf,
        to_clipboard: bool,
    },
}

/// Writes clips on its own thread so a slow disk never delays the hotkey or recording.
struct Saver {
    queue: Sender<Job>,
    thread: JoinHandle<()>,
}

impl Saver {
    fn spawn(events: EventHub, outcomes: Sender<SaveOutcome>) -> Result<Self> {
        let (queue, jobs) = bounded::<Job>(SAVE_QUEUE);
        let bookmarks_dir = bookmarks::folder();
        let thread = std::thread::Builder::new()
            .name("saver".into())
            .spawn(move || save_loop(&jobs, &events, &outcomes, bookmarks_dir.as_deref()))
            .context("starting the saver thread")?;
        Ok(Self { queue, thread })
    }

    fn submit(&self, job: Job) -> bool {
        self.queue.try_send(job).is_ok()
    }

    fn finish(self) {
        drop(self.queue);
        if self.thread.join().is_err() {
            tracing::error!("saver thread panicked");
        }
    }
}

fn save_loop(
    jobs: &Receiver<Job>,
    events: &EventHub,
    outcomes: &Sender<SaveOutcome>,
    bookmarks_dir: Option<&Path>,
) {
    let _com = match ComApartment::init_mta() {
        Ok(com) => com,
        Err(error) => {
            tracing::error!("saver cannot start: {error:#}");
            return;
        }
    };
    for job in jobs {
        let (clip, path, marks) = match job {
            Job::Clip { clip, path, marks } => (clip, path, marks),
            Job::Shot {
                frame,
                path,
                to_clipboard,
            } => {
                let outcome = match save_shot(&frame, free_name(path), to_clipboard) {
                    Ok(saved) => {
                        if let SaveOutcome::Shot { path, .. } = &saved {
                            tracing::info!(file = %path.display(), "screenshot saved");
                        }
                        saved
                    }
                    Err(message) => {
                        tracing::error!("screenshot failed: {message}");
                        SaveOutcome::ShotFailed(message)
                    }
                };
                let _ = outcomes.try_send(outcome);
                continue;
            }
        };
        let started = Instant::now();
        // Two saves in the same second get the same name; the second must not replace
        // the first.
        let path = free_name(path);
        match clip.write(&path) {
            Ok(info) => {
                // Before the clip is announced, so the window sees its bookmarks at once.
                if let Some(dir) = bookmarks_dir {
                    keep_bookmarks(dir, &info.path, &marks);
                }
                tracing::info!(
                    file = %info.path.display(),
                    seconds = format_args!("{:.1}", info.duration.as_secs_f64()),
                    frames = info.frames,
                    audio_tracks = info.audio_tracks,
                    mb = format_args!("{:.1}", bytes_to_mb(info.bytes)),
                    write_ms = started.elapsed().as_millis(),
                    "clip saved"
                );
                publish_saved(events, &info.path);
                let _ = outcomes.try_send(SaveOutcome::Saved {
                    seconds: info.duration.as_secs(),
                    path: info.path,
                });
            }
            Err(error) => {
                tracing::error!(file = %path.display(), "clip failed: {error:#}");
                let message = format!("{error:#}");
                events.publish(&Event::ClipFailed {
                    message: message.clone(),
                });
                let _ = outcomes.try_send(SaveOutcome::Failed(message));
            }
        }
    }
}

/// Waits for the recorder's frame and writes it as PNG, under its final name only once
/// it is whole.
fn save_shot(
    frame: &Receiver<feather_win::Result<Frame>>,
    path: PathBuf,
    to_clipboard: bool,
) -> Result<SaveOutcome, String> {
    let frame = frame
        .recv_timeout(SHOT_WAIT)
        .map_err(|_| String::from("the game stopped being recorded"))?
        .map_err(|e| format!("{e:#}"))?;
    // The file is what matters; a busy clipboard only costs the paste.
    let copied = to_clipboard
        && feather_win::clipboard::set_image(&frame)
            .map_err(|error| {
                tracing::warn!("screenshot not copied to the clipboard: {error:#}");
            })
            .is_ok();
    let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| failed(&e))?;
    }
    let partial = path.with_extension("png.part");
    let written = std::fs::File::create(&partial)
        .map_err(|e| failed(&e))
        .and_then(|file| {
            frame
                .write_png(std::io::BufWriter::new(file))
                .map_err(|e| failed(&e))
        })
        .and_then(|()| std::fs::rename(&partial, &path).map_err(|e| failed(&e)));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written.map(|()| SaveOutcome::Shot {
        path,
        // Twice the size it is shown at, so it stays sharp on scaled displays.
        preview: frame.thumbnail(PREVIEW.0 * 2, PREVIEW.1 * 2),
        copied,
    })
}

/// `path`, or the same name with ` (2)`, ` (3)`... before the extension if it is taken.
fn free_name(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    (2..1000)
        .map(|n| path.with_file_name(format!("{stem} ({n}).{extension}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or(path)
}

/// Writes `marks` as the bookmarks of the clip at `clip`. A failure costs the bookmarks,
/// never the clip, so it is only logged.
fn keep_bookmarks(dir: &Path, clip: &Path, marks: &Bookmarks) {
    if marks.is_empty() {
        return;
    }
    let Some(name) = clip.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    match marks.save(&bookmarks::file_for(dir, name)) {
        Ok(()) => tracing::info!(file = name, count = marks.len(), "bookmarks kept"),
        Err(error) => tracing::warn!(file = name, "bookmarks not kept: {error}"),
    }
}

fn publish_saved(events: &EventHub, path: &Path) {
    match clips::entry(path) {
        Ok(entry) => events.publish(&Event::ClipSaved(entry)),
        Err(error) => tracing::warn!(%error, "saved clip could not be described"),
    }
}

fn format_audio(tracks: &[(&'static str, Duration)]) -> String {
    if tracks.is_empty() {
        return String::from("off");
    }
    tracks
        .iter()
        .map(|(name, held)| format!("{name}={}s", held.as_secs()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[expect(clippy::cast_precision_loss, reason = "display only")]
fn megabits_per_second(bytes: u64, over: Duration) -> f64 {
    let seconds = over.as_secs_f64();
    if seconds <= 0.0 {
        return 0.0;
    }
    bytes as f64 * 8.0 / 1_000_000.0 / seconds
}

#[expect(clippy::cast_precision_loss, reason = "display only")]
fn bytes_to_mb(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn buffer_info(state: &BufferState) -> BufferInfo {
    BufferInfo {
        storage: state.plan.storage,
        reason: state.plan.reason,
        target_seconds: state.plan.length.as_secs(),
        held_seconds: state.held.as_secs(),
        memory_bytes: state.memory_bytes,
        disk_bytes: state.disk_bytes,
        memory_holds_seconds: state.plan.memory_holds.map(|d| d.as_secs()),
        failure: state.failure.clone(),
    }
}
