// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The trim panel: pick a range of a clip and save it without re-encoding.
//!
//! A player sits above the frame strip. It plays only between the handles, looping back to the start; dragging a handle pauses it and
//! shows the frame under the handle; letting go of the end handle plays the last five
//! seconds up to the cut, and playback resumes if it was playing before.
//!
//! The slow parts (decoding the frame strip, and the trim itself) run on a worker
//! thread. Results carry the panel's generation, and anything for a panel since closed
//! or reopened is dropped. The player lives on the UI thread, driven by a timer.

#![allow(
    clippy::missing_const_for_thread_local,
    reason = "the initializer is const; clippy misreports it when std is rebuilt (-Zbuild-std)"
)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, UNIX_EPOCH};

use feather_core::bookmarks::{self, Bookmarks, SAME_MOMENT};
use feather_core::control::ClipEntry;
use feather_core::mp4_trim::{self, MIN_LENGTH, trim_name};
use feather_win::preview::Preview;
use feather_win::shell::{self, Deleted};
use feather_win::thumbs::Thumbnailer;
use feather_win::video_layer::Placement;
use slint::{ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel, Weak};

use super::generated::{AppWindow, TickRow};
use super::{clips, notice};

const STRIP: u32 = 10;
/// Strip frames are drawn about 80 px wide; twice that for sharp high-DPI pictures.
const STRIP_WIDTH: u32 = 160;
/// The player is drawn 480 px wide; frames a little bigger stay sharp at 150% scaling.
const PLAYER_WIDTH: u32 = 768;
const CLIPS_TAB: i32 = 1;
const PLAYER_RADIUS: f32 = 6.0;
/// How often the player asks for a new frame: about once per 60 Hz refresh.
const TICK: Duration = Duration::from_millis(15);
const RUN_UP: Duration = Duration::from_secs(5);

enum Job {
    Strip {
        generation: u64,
        clip: PathBuf,
        length: Duration,
    },
    Trim {
        generation: u64,
        clip: PathBuf,
        start: Duration,
        end: Duration,
        replace: bool,
    },
}

#[derive(Default)]
struct State {
    generation: u64,
    clip: Option<PathBuf>,
    length: Duration,
    jobs: Option<Sender<Job>>,
    marks: Bookmarks,
    /// Where they're kept, if they could be read; `None` leaves the file alone.
    marks_file: Option<PathBuf>,
}

struct Player {
    preview: Preview,
    _timer: Timer,
    primed: bool,
    dragging: Option<bool>,
    /// What has been said about the player in the status line, so it's said once.
    told: Told,
    handed_over: bool,
}

#[derive(Default)]
struct Told {
    failure: bool,
    fallback: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static PLAYER: RefCell<Option<Player>> = const { RefCell::new(None) };
}

fn seconds(value: f32) -> Duration {
    Duration::try_from_secs_f32(value.max(0.0)).unwrap_or(Duration::ZERO)
}

fn clock(time: Duration) -> String {
    let tenths = time.as_millis() / 100;
    let (hours, rest) = (tenths / 36_000, tenths % 36_000);
    let (minutes, rest) = (rest / 600, rest % 600);
    let (secs, tenth) = (rest / 10, rest % 10);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}.{tenth}")
    } else {
        format!("{minutes}:{secs:02}.{tenth}")
    }
}

fn summary(start: Duration, end: Duration, length: Duration, bookmarks: usize) -> String {
    let keeping = format!(
        "Keeping {} ({} to {}) of {}",
        clock(end.saturating_sub(start)),
        clock(start),
        clock(end),
        clock(length)
    );
    match bookmarks {
        0 => keeping,
        1 => format!("{keeping}, with 1 bookmark"),
        n => format!("{keeping}, with {n} bookmarks"),
    }
}

fn show_summary(ui: &AppWindow, start: Duration, end: Duration) {
    let (length, kept) =
        STATE.with_borrow(|state| (state.length, state.marks.cut(start, end).len()));
    ui.set_trim_summary(summary(start, end, length, kept).into());
}

/// Moves the playhead to `at` seconds, and says whether it's on a bookmark.
fn show_position(ui: &AppWindow, at: f32) {
    ui.set_trim_position(at);
    let on = STATE.with_borrow(|state| state.marks.near(seconds(at), SAME_MOMENT).is_some());
    if ui.get_trim_on_mark() != on {
        ui.set_trim_on_mark(on);
    }
}

fn show_marks(ui: &AppWindow) {
    let marks: Vec<f32> = STATE.with_borrow(|state| {
        state
            .marks
            .marks()
            .iter()
            .map(|mark| Duration::from_millis(mark.at_ms).as_secs_f32())
            .collect()
    });
    ui.set_trim_marks(ModelRc::new(VecModel::from(marks)));
}

fn load_marks(ui: &AppWindow, clip: &Path) {
    let file = clips::marks_dir()
        .zip(clip.file_name())
        .map(|(dir, name)| bookmarks::file_for(&dir, &name.to_string_lossy()));
    let (marks, file) = match file.as_deref().map(Bookmarks::load) {
        Some(Ok(marks)) => (marks, file),
        Some(Err(error)) => {
            ui.set_trim_status_error(true);
            ui.set_trim_status(
                format!(
                    "This clip's bookmarks couldn't be read, so they're left as they are: {error}"
                )
                .into(),
            );
            (Bookmarks::default(), None)
        }
        None => (Bookmarks::default(), None),
    };
    STATE.with_borrow_mut(|state| {
        state.marks = marks;
        state.marks_file = file;
    });
    show_marks(ui);
}

/// Bookmarks the playhead's moment, or removes the bookmark it's on. Saved at once.
pub(super) fn toggle_mark(ui: &AppWindow) {
    let position = ui.get_trim_position();
    let at = seconds(position);
    let result = STATE.with_borrow_mut(|state| {
        let Some(file) = state.marks_file.clone() else {
            return Err(String::from("Bookmarks can't be saved for this clip."));
        };
        let mut marks = state.marks.clone();
        let added = if marks.remove_near(at, SAME_MOMENT).is_some() {
            false
        } else if marks.add(at) {
            true
        } else {
            return Err(format!(
                "A clip holds at most {} bookmarks.",
                bookmarks::MOST
            ));
        };
        marks
            .save(&file)
            .map_err(|e| format!("Couldn't save the bookmark: {e}"))?;
        state.marks = marks;
        Ok((added, state.marks.len(), state.clip.clone()))
    });
    match result {
        Ok((added, count, clip)) => {
            show_marks(ui);
            show_position(ui, position);
            let (start, end) = range(ui);
            show_summary(ui, start, end);
            ui.set_trim_status_error(false);
            ui.set_trim_status(
                if added {
                    format!("Bookmarked {}.", clock(at))
                } else {
                    String::from("Removed the bookmark.")
                }
                .into(),
            );
            if let Some(name) = clip.as_deref().and_then(Path::file_name) {
                clips::marks_changed(ui, &name.to_string_lossy(), count);
            }
        }
        Err(message) => {
            ui.set_trim_status_error(true);
            ui.set_trim_status(message.into());
        }
    }
}

fn send(job: Job) {
    STATE.with_borrow(|state| {
        if let Some(jobs) = &state.jobs {
            let _ = jobs.send(job);
        }
    });
}

/// Starts the worker. Without it the Trim button explains that trimming is unavailable.
pub(super) fn start(ui: &AppWindow) {
    let (jobs, incoming) = channel();
    let weak = ui.as_weak();
    let spawned = std::thread::Builder::new()
        .name("trim".into())
        .spawn(move || work(&incoming, &weak));
    match spawned {
        Ok(_) => STATE.with_borrow_mut(|state| state.jobs = Some(jobs)),
        Err(error) => eprintln!("no trim thread: {error}"),
    }
}

pub(super) fn open(ui: &AppWindow, path: &str) {
    if ui.get_trim_busy() {
        return;
    }
    let clip = PathBuf::from(path);
    let length = match mp4_trim::length(&clip) {
        Ok(length) if length >= MIN_LENGTH => length,
        Ok(_) => {
            notice(ui, "That clip is too short to trim.", true);
            return;
        }
        Err(error) => {
            notice(ui, &format!("Can't trim that clip: {error}"), true);
            return;
        }
    };
    if STATE.with_borrow(|state| state.jobs.is_none()) {
        notice(ui, "Trimming isn't available right now.", true);
        return;
    }
    clips::cancel_rename(ui);
    let generation = STATE.with_borrow_mut(|state| {
        state.generation += 1;
        state.clip = Some(clip.clone());
        state.length = length;
        state.generation
    });
    let name = clip
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    ui.set_trim_title(format!("Trim {name}").into());
    ui.set_trim_length(length.as_secs_f32());
    ui.set_trim_start(0.0);
    ui.set_trim_end(length.as_secs_f32());
    ui.set_trim_status(SharedString::new());
    load_marks(ui, &clip);
    show_summary(ui, Duration::ZERO, length);
    ui.set_trim_ticks(ModelRc::new(VecModel::from(ticks(length))));
    ui.set_trim_strip(ModelRc::new(VecModel::<Image>::default()));
    ui.set_trim_frame(Image::default());
    ui.set_trim_playing(false);
    show_position(ui, 0.0);
    ui.set_trim_clock(format!("{} / {}", clock(Duration::ZERO), clock(length)).into());
    ui.set_trim_path(path.into());
    send(Job::Strip {
        generation,
        clip: clip.clone(),
        length,
    });
    start_player(ui, &clip);
}

/// Opens the clip in the player. Without one (no GPU, a codec Windows lacks) the panel
/// still trims; it says why there's no picture.
fn start_player(ui: &AppWindow, clip: &Path) {
    stop_player();
    let preview = match Preview::open(clip, PLAYER_WIDTH, window_handle(ui)) {
        Ok(preview) => preview,
        Err(error) => {
            ui.set_trim_status_error(false);
            ui.set_trim_status(format!("No preview for this clip: {error}").into());
            return;
        }
    };
    let timer = Timer::default();
    let weak = ui.as_weak();
    timer.start(TimerMode::Repeated, TICK, move || {
        if let Some(ui) = weak.upgrade() {
            tick(&ui);
        }
    });
    PLAYER.with_borrow_mut(|player| {
        *player = Some(Player {
            preview,
            _timer: timer,
            primed: false,
            dragging: None,
            told: Told::default(),
            handed_over: false,
        });
    });
}

fn window_handle(ui: &AppWindow) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = ui.window().window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(window) => Some(window.hwnd.get()),
        _ => None,
    }
}

fn shown(ui: &AppWindow) -> bool {
    ui.get_tab() == CLIPS_TAB && !ui.get_trim_path().is_empty()
}

/// Where the player box is on the window in physical pixels, while it's showing.
#[expect(
    clippy::cast_possible_truncation,
    reason = "window coordinates, rounded to whole pixels, fit an i32 with room to spare"
)]
fn placement(ui: &AppWindow) -> Option<Placement> {
    if !shown(ui) {
        return None;
    }
    let scale = ui.window().scale_factor();
    let (x, y) = (ui.get_trim_video_x() * scale, ui.get_trim_video_y() * scale);
    let (width, height) = (
        ui.get_trim_video_width() * scale,
        ui.get_trim_video_height() * scale,
    );
    if width < 2.0 || height < 2.0 {
        return None;
    }
    Some(Placement {
        x: x.round() as i32,
        y: y.round() as i32,
        width: (width.round() as i32).unsigned_abs(),
        height: (height.round() as i32).unsigned_abs(),
        radius: PLAYER_RADIUS * scale,
    })
}

/// The player box moved, or the tab changed: move the video with it at once.
pub(super) fn video_moved(ui: &AppWindow) {
    let place = placement(ui);
    PLAYER.with_borrow_mut(|player| {
        if let Some(player) = player.as_mut() {
            player.preview.place(place);
        }
    });
}

fn stop_player() {
    // Dropping the timer stops it; dropping the preview shuts the engine down.
    // Taken out first, so no borrow is held while the engine shuts down.
    let player = PLAYER.with_borrow_mut(Option::take);
    drop(player);
}

/// The window is closing: stop the player while the window still exists, so its video
/// layer comes off cleanly.
pub(super) fn shut_down() {
    stop_player();
}

fn range(ui: &AppWindow) -> (Duration, Duration) {
    (seconds(ui.get_trim_start()), seconds(ui.get_trim_end()))
}

/// One step of the player: show a new frame, move the playhead, keep playback inside
/// the kept range.
fn tick(ui: &AppWindow) {
    let length = STATE.with_borrow(|state| state.length);
    let (start, end) = range(ui);
    let place = placement(ui);
    let shown = shown(ui);
    PLAYER.with_borrow_mut(|player| {
        let Some(player) = player.as_mut() else {
            return;
        };
        let preview = &mut player.preview;
        preview.place(place);
        preview.pump();
        // Out of sight (another tab, or the editor closing) means out of earshot too.
        // Only the tab counts here: a box not yet measured is still on screen.
        if !shown && !preview.paused() {
            let _ = preview.pause();
        }
        if preview.on_screen() && !player.handed_over {
            player.handed_over = true;
            ui.set_trim_frame(Image::default());
        }
        if !player.told.fallback
            && let Some(reason) = preview.fallback()
        {
            player.told.fallback = true;
            ui.set_trim_status_error(false);
            ui.set_trim_status(
                format!("Preview is in compatibility mode (lower quality): {reason}").into(),
            );
        }
        if !preview.ready() {
            if !player.told.failure
                && let Some(reason) = preview.failure()
            {
                player.told.failure = true;
                ui.set_trim_status_error(false);
                ui.set_trim_status(format!("No preview for this clip: {reason}").into());
            }
            return;
        }
        if !player.primed {
            player.primed = true;
            let _ = preview.seek(start);
        }
        match preview.frame() {
            Ok(Some(picture)) => ui.set_trim_frame(super::thumbs::image(&picture)),
            Ok(None) => {}
            Err(error) => eprintln!("preview frame: {error}"),
        }
        let at = preview.position();
        let playing = !preview.paused();
        if player.dragging.is_none()
            && (preview.ended() || (playing && (at >= end || at + TICK * 4 < start)))
        {
            let _ = preview.seek(start);
            if playing || preview.ended() {
                let _ = preview.play();
            }
        }
        ui.set_trim_playing(playing || player.dragging == Some(true));
        if player.dragging.is_none() {
            show_position(ui, at.as_secs_f32());
        }
        ui.set_trim_clock(format!("{} / {}", clock(at), clock(length)).into());
    });
}

/// Play or pause. Starting from outside the kept range starts at its beginning.
pub(super) fn toggle_play(ui: &AppWindow) {
    let (start, end) = range(ui);
    PLAYER.with_borrow(|player| {
        let Some(player) = player.as_ref() else {
            return;
        };
        let preview = &player.preview;
        if preview.paused() || preview.ended() {
            let at = preview.position();
            if at < start || at >= end || preview.ended() {
                let _ = preview.seek(start);
            }
            let _ = preview.play();
        } else {
            let _ = preview.pause();
        }
    });
}

/// Marks for the time ruler: a labelled mark every so often (at most about ten across
/// the clip), with four small marks between.
fn ticks(length: Duration) -> Vec<TickRow> {
    const STEPS: [u64; 14] = [
        1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200,
    ];
    if length.is_zero() {
        return Vec::new();
    }
    let step = STEPS
        .iter()
        .copied()
        .find(|&s| length <= Duration::from_secs(s * 10))
        .unwrap_or(7200);
    // Whole steps are at least a second, so a fifth of one is a whole number of ms.
    let minor = Duration::from_millis(step * 200);
    let mut out = Vec::new();
    let mut at = Duration::ZERO;
    let mut index = 0u32;
    while at <= length {
        let major = index.is_multiple_of(5);
        out.push(TickRow {
            at: at.div_duration_f32(length),
            major,
            label: if major {
                ruler_label(at.as_secs()).into()
            } else {
                SharedString::new()
            },
        });
        index += 1;
        at += minor;
    }
    out
}

fn ruler_label(seconds: u64) -> String {
    let (hours, minutes, secs) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// The time of the last frame kept when cutting at `end`: just before it.
fn last_frame(end: Duration) -> Duration {
    end.saturating_sub(Duration::from_millis(1))
}

fn clamp(ui: &AppWindow, end_handle: bool) -> (Duration, Duration) {
    let length = STATE.with_borrow(|state| state.length);
    let gap = MIN_LENGTH.as_secs_f32();
    let total = length.as_secs_f32();
    let (mut start, mut end) = (ui.get_trim_start().max(0.0), ui.get_trim_end().min(total));
    if end_handle {
        end = end.max((start + gap).min(total));
        start = start.min(end - gap).max(0.0);
    } else {
        start = start.min((end - gap).max(0.0));
        end = end.max(start + gap).min(total);
    }
    ui.set_trim_start(start);
    ui.set_trim_end(end);
    let (start, end) = (seconds(start), seconds(end));
    show_summary(ui, start, end);
    (start, end)
}

/// A handle is being dragged: pause (remembering whether it was playing) and show the
/// frame under the handle.
pub(super) fn handle_moved(ui: &AppWindow, end_handle: bool, seconds: f32) {
    if end_handle {
        ui.set_trim_end(seconds);
    } else {
        ui.set_trim_start(seconds);
    }
    let (start, end) = clamp(ui, end_handle);
    let at = if end_handle { last_frame(end) } else { start };
    hold();
    PLAYER.with_borrow(|player| {
        if let Some(player) = player.as_ref() {
            let _ = player.preview.seek(at);
        }
    });
    show_position(ui, at.as_secs_f32());
}

/// A drag (of a handle or the playhead) began: pause, remembering whether it was
/// playing. Repeated calls during one drag do nothing more.
fn hold() {
    PLAYER.with_borrow_mut(|player| {
        if let Some(player) = player.as_mut()
            && player.dragging.is_none()
        {
            player.dragging = Some(!player.preview.paused());
            let _ = player.preview.pause();
        }
    });
}

fn resume() {
    PLAYER.with_borrow_mut(|player| {
        if let Some(player) = player.as_mut()
            && player.dragging.take() == Some(true)
        {
            let _ = player.preview.play();
        }
    });
}

pub(super) fn scrub_start() {
    hold();
}

pub(super) fn scrub_end() {
    resume();
}

/// Jump to `seconds` (a click or drag on the ruler, the frames or the playhead), kept
/// inside the range.
pub(super) fn seek_to(ui: &AppWindow, seconds: f32) {
    let (start, end) = range(ui);
    let at = self::seconds(seconds).clamp(start, last_frame(end).max(start));
    PLAYER.with_borrow(|player| {
        if let Some(player) = player.as_ref() {
            let _ = player.preview.seek(at);
        }
    });
    show_position(ui, at.as_secs_f32());
}

/// A handle was let go. After the end handle, play the run-up to the cut; after the
/// start handle, play from the start. Playback resumes if it was playing before.
pub(super) fn handle_released(ui: &AppWindow, end_handle: bool) {
    let (start, end) = clamp(ui, end_handle);
    let at = if end_handle {
        end.saturating_sub(RUN_UP).max(start)
    } else {
        start
    };
    PLAYER.with_borrow(|player| {
        if let Some(player) = player.as_ref() {
            let _ = player.preview.seek(at);
        }
    });
    show_position(ui, at.as_secs_f32());
    resume();
}

pub(super) fn confirm(ui: &AppWindow, replace: bool) {
    let (start, end) = clamp(ui, false);
    let Some((generation, clip)) =
        STATE.with_borrow(|state| state.clip.clone().map(|c| (state.generation, c)))
    else {
        return;
    };
    if replace {
        // The player has the clip open, which would stop Windows moving it to the
        // Recycle Bin; let go of it. Saving a new clip only reads it, so the player can
        // stay then.
        stop_player();
        ui.set_trim_frame(Image::default());
    } else {
        PLAYER.with_borrow(|player| {
            if let Some(player) = player.as_ref() {
                let _ = player.preview.pause();
            }
        });
    }
    ui.set_trim_busy(true);
    ui.set_trim_status_error(false);
    ui.set_trim_status("Trimming…".into());
    send(Job::Trim {
        generation,
        clip,
        start,
        end,
        replace,
    });
}

pub(super) fn cancel(ui: &AppWindow) {
    if ui.get_trim_busy() {
        return;
    }
    STATE.with_borrow_mut(|state| {
        state.generation += 1;
        state.clip = None;
    });
    stop_player();
    ui.set_trim_path(SharedString::new());
}

struct Saved {
    path: PathBuf,
    duration: Duration,
    /// The original went to the Recycle Bin and the trim took its name.
    replaced: bool,
    /// Asked to replace, but the original was kept (Windows asked and you said no).
    kept_original: bool,
}

fn work(incoming: &Receiver<Job>, ui: &Weak<AppWindow>) {
    let mut maker: Option<Thumbnailer> = None;
    let mut tried = false;
    while let Ok(first) = incoming.recv() {
        let mut batch = vec![first];
        batch.extend(incoming.try_iter());
        let newest_strip = batch.iter().rposition(|j| matches!(j, Job::Strip { .. }));
        for (index, job) in batch.into_iter().enumerate() {
            match job {
                Job::Trim {
                    generation,
                    clip,
                    start,
                    end,
                    replace,
                } => run_trim(ui, generation, &clip, start, end, replace),
                Job::Strip {
                    generation,
                    clip,
                    length,
                } if Some(index) == newest_strip => {
                    if !tried {
                        tried = true;
                        maker = Thumbnailer::new()
                            .inspect_err(|error| eprintln!("no frame strip: {error}"))
                            .ok();
                    }
                    if let Some(maker) = &maker {
                        strip(maker, ui, generation, &clip, length);
                    }
                }
                Job::Strip { .. } => {}
            }
        }
    }
}

fn strip(
    maker: &Thumbnailer,
    ui: &Weak<AppWindow>,
    generation: u64,
    clip: &Path,
    length: Duration,
) {
    let frames = match maker.strip(clip, length, STRIP, STRIP_WIDTH) {
        Ok(frames) => frames,
        Err(error) => {
            eprintln!("no frame strip: {error}");
            return;
        }
    };
    let _ = ui.upgrade_in_event_loop(move |ui| {
        if current(generation) {
            let images: Vec<Image> = frames.iter().map(super::thumbs::image).collect();
            ui.set_trim_strip(ModelRc::new(VecModel::from(images)));
        }
    });
}

fn current(generation: u64) -> bool {
    STATE.with_borrow(|state| state.generation == generation)
}

fn run_trim(
    ui: &Weak<AppWindow>,
    generation: u64,
    clip: &Path,
    start: Duration,
    end: Duration,
    replace: bool,
) {
    let mut shown = 0;
    let mut progress = |done: u64, total: u64| {
        let percent = (done * 100).checked_div(total).unwrap_or(100);
        if percent != shown {
            shown = percent;
            let _ = ui.upgrade_in_event_loop(move |ui| {
                if current(generation) {
                    ui.set_trim_status(format!("Trimming… {percent}%").into());
                }
            });
        }
    };
    let result = save(clip, start, end, replace, &mut progress);
    let _ = ui.upgrade_in_event_loop(move |ui| finished(&ui, result));
}

/// Writes the trim beside the clip and, if asked, puts it in the original's place.
fn save(
    clip: &Path,
    start: Duration,
    end: Duration,
    replace: bool,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Saved, String> {
    let dir = clip.parent().ok_or("the clip has no folder")?;
    let name = clip
        .file_name()
        .ok_or("the clip has no name")?
        .to_string_lossy();
    let new_name = trim_name(&name, |candidate| dir.join(candidate).exists());
    let path = dir.join(&new_name);
    // A leftover from a trim cut off by a crash; ours by its name.
    let partial = dir.join(format!("{new_name}.trimming"));
    let _ = std::fs::remove_file(&partial);
    let trimmed = mp4_trim::trim_file(clip, &partial, start, end, progress)
        .map_err(|e| format!("Couldn't trim {name}: {e}"))?;
    if let Err(error) = shell::rename(&partial, &path) {
        let _ = std::fs::remove_file(&partial);
        return Err(format!("Couldn't save the trim: {error}"));
    }
    let mut saved = Saved {
        path,
        duration: trimmed.duration,
        replaced: false,
        kept_original: false,
    };
    carry_marks(&name, &new_name, start, end);
    if replace {
        match shell::recycle(clip) {
            Ok(Deleted::Done) => match shell::rename(&saved.path, clip) {
                Ok(()) => {
                    clip.clone_into(&mut saved.path);
                    saved.replaced = true;
                    follow_rename(&new_name, &name);
                }
                Err(error) => {
                    return Err(format!(
                        "The original is in the Recycle Bin, but the trim kept the name {new_name}: {error}"
                    ));
                }
            },
            Ok(Deleted::Kept) => saved.kept_original = true,
            Err(error) => {
                return Err(format!(
                    "Saved {new_name}, but couldn't move the original to the Recycle Bin: {error}"
                ));
            }
        }
    }
    Ok(saved)
}

/// Gives the trim of `source` (kept from `start` to `end`) the bookmarks inside that range.
/// Bookmarks are a nicety: a failure is logged, never fails the trim.
fn carry_marks(source: &str, trim: &str, start: Duration, end: Duration) {
    let Some(dir) = bookmarks::folder() else {
        return;
    };
    let kept = Bookmarks::load(&bookmarks::file_for(&dir, source))
        .map(|marks| marks.cut(start, end))
        .and_then(|kept| kept.save(&bookmarks::file_for(&dir, trim)));
    if let Err(error) = kept {
        eprintln!("bookmarks not carried to {trim}: {error}");
    }
}

fn follow_rename(old: &str, new: &str) {
    if let Some(dir) = bookmarks::folder()
        && let Err(error) = bookmarks::renamed(&dir, old, new)
    {
        eprintln!("bookmarks of {old} not moved: {error}");
    }
}

fn entry(path: &Path) -> Option<ClipEntry> {
    let meta = std::fs::metadata(path).ok()?;
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    Some(ClipEntry {
        name: path.file_name()?.to_string_lossy().into_owned(),
        path: path.to_owned(),
        bytes: meta.len(),
        modified_ms,
    })
}

fn finished(ui: &AppWindow, result: Result<Saved, String>) {
    ui.set_trim_busy(false);
    match result {
        Ok(saved) => {
            if let Some(entry) = entry(&saved.path) {
                clips::added(ui, entry);
            }
            let name = saved
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let length = clock(saved.duration);
            let text = if saved.replaced {
                format!("Trimmed {name} to {length}. The original is in the Recycle Bin.")
            } else if saved.kept_original {
                format!("Saved {name} ({length}) and kept the original.")
            } else {
                format!("Saved {name} ({length}).")
            };
            cancel(ui);
            notice(ui, &text, false);
        }
        Err(message) => {
            // A replace that failed halfway may have left the trim beside the original
            // (or the original in the bin), so ask the recorder for the list again.
            ui.invoke_refresh_clips();
            ui.set_trim_status_error(true);
            ui.set_trim_status(message.into());
            // A replace let go of the player; bring it back if the clip is still there,
            // so another try can be watched too.
            let clip = STATE.with_borrow(|state| state.clip.clone());
            let stopped = PLAYER.with_borrow(Option::is_none);
            if let Some(clip) = clip.filter(|clip| stopped && clip.is_file()) {
                start_player(ui, &clip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_shows_tenths_and_hours_when_needed() {
        assert_eq!(clock(Duration::from_millis(65_340)), "1:05.3");
        assert_eq!(clock(Duration::from_millis(500)), "0:00.5");
        assert_eq!(clock(Duration::from_secs(3725)), "1:02:05.0");
    }

    #[test]
    fn ruler_marks_fit_about_ten_labels() {
        let marks = ticks(Duration::from_millis(87_967));
        let labels: Vec<&str> = marks
            .iter()
            .filter(|t| t.major)
            .map(|t| t.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "0:00", "0:10", "0:20", "0:30", "0:40", "0:50", "1:00", "1:10", "1:20"
            ]
        );
        assert_eq!(
            marks.len(),
            44,
            "four small marks between labels, up to the end"
        );
        assert_eq!(ruler_label(3725), "1:02:05");
        assert!(
            ticks(Duration::from_secs(9400))
                .iter()
                .filter(|t| t.major)
                .count()
                <= 11
        );
    }

    #[test]
    fn summary_reads_naturally() {
        let (start, end) = (Duration::from_millis(10_500), Duration::from_millis(15_500));
        let length = Duration::from_mins(2);
        assert_eq!(
            summary(start, end, length, 0),
            "Keeping 0:05.0 (0:10.5 to 0:15.5) of 2:00.0"
        );
        assert_eq!(
            summary(start, end, length, 1),
            "Keeping 0:05.0 (0:10.5 to 0:15.5) of 2:00.0, with 1 bookmark"
        );
        assert!(summary(start, end, length, 3).ends_with("with 3 bookmarks"));
    }
}
