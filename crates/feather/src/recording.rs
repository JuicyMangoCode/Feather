// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Long recordings: everything the session captures, from a start to a stop, written as
//! it happens.
//!
//! The supervisor reads new packets out of the session's buffer a few times a second and
//! hands them to a writer thread, which appends fragmented MP4 to a `.part` file. Every
//! fragment that reaches the disk is playable, so a crash loses at most the last second;
//! the next start trims the cut-off end and gives the file its proper name.

use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use feather_core::bookmarks::{self, Bookmarks};
use feather_core::fmp4::Fmp4Writer;
use feather_core::mp4_finish::{Finished as Indexed, finish_file, needs_finishing};
use feather_core::mp4_tracks::prefer_first_audio;
use feather_core::{EncodedPacket, MediaTime};
use feather_win::recorder::{Cursor, Recorder};

const PART_SUFFIX: &str = " recording.mp4.part";
/// Batches of packets waiting for the writer. A batch is a fraction of a second, so this
/// is many seconds of slack; a drive slower than that for this long cannot keep up.
const BACKLOG: usize = 120;
/// How often the file is synced to the disk, so a power cut loses little more than a crash.
const SYNC_EVERY: Duration = Duration::from_secs(10);
const BUFFER_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct Recording {
    cursor: Cursor,
    batches: Option<Sender<Vec<(usize, EncodedPacket)>>>,
    thread: Option<JoinHandle<Finished>>,
    bytes: Arc<AtomicU64>,
    media: Arc<AtomicU64>,
    started: Instant,
    pub(crate) automatic: bool,
    pub(crate) game: String,
    origin: MediaTime,
    /// The name the file will have once finished, which its bookmarks are kept under.
    final_name: String,
    bookmarks: Bookmarks,
}

#[derive(Debug)]
pub(crate) enum Finished {
    Saved {
        path: PathBuf,
        seconds: u64,
    },
    Failed {
        message: String,
        kept: Option<PathBuf>,
    },
}

impl Recording {
    pub(crate) fn start(
        session: &Recorder,
        dir: &Path,
        stem: &str,
        automatic: bool,
    ) -> Result<Self> {
        let start = session
            .recording_start()
            .context("the game has not produced a picture yet")?;
        let path = dir.join(format!("{stem}{PART_SUFFIX}"));
        let final_name = format!("{stem}{}", PART_SUFFIX.trim_end_matches(".part"));
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        let writer = Fmp4Writer::new(
            BufWriter::with_capacity(BUFFER_BYTES, file),
            &start.video,
            &start.audio,
        )
        .with_context(|| format!("writing {}", path.display()))?;
        let bytes = Arc::new(AtomicU64::new(writer.bytes_written()));
        let media = Arc::new(AtomicU64::new(0));
        let (batches, incoming) = bounded(BACKLOG);
        let thread = std::thread::Builder::new()
            .name("recording".into())
            .spawn({
                let bytes = Arc::clone(&bytes);
                let media = Arc::clone(&media);
                move || write_loop(writer, &path, &incoming, &bytes, &media)
            })
            .context("starting the recording thread")?;
        Ok(Self {
            origin: start.at,
            final_name,
            bookmarks: Bookmarks::default(),
            cursor: start.cursor,
            batches: Some(batches),
            thread: Some(thread),
            bytes,
            media,
            started: Instant::now(),
            automatic,
            game: session.window().exe.clone(),
        })
    }

    /// Moves everything new in `session` to the writer. `false` once the writer has
    /// stopped (a write failed) or cannot keep up; the recording must then be finished.
    pub(crate) fn pump(&mut self, session: &Recorder) -> bool {
        let Some(batches) = &self.batches else {
            return false;
        };
        let packets = session.packets_after(&mut self.cursor);
        if packets.is_empty() {
            return !self.thread.as_ref().is_some_and(JoinHandle::is_finished);
        }
        match batches.try_send(packets) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::error!("the drive is not keeping up with the recording");
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Bookmarks the moment `at`. Written straight away, under the name the file will
    /// end up with, so a crash that cuts the recording off keeps its bookmarks too.
    pub(crate) fn bookmark(&mut self, at: MediaTime, dir: &Path) {
        if at < self.origin || !self.bookmarks.add(at.saturating_since(self.origin)) {
            return;
        }
        if let Err(error) = self
            .bookmarks
            .save(&bookmarks::file_for(dir, &self.final_name))
        {
            tracing::warn!(file = %self.final_name, "bookmark not kept: {error}");
        }
    }

    pub(crate) fn seconds(&self) -> u64 {
        self.media.load(Ordering::Relaxed) / 1000
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Ends the recording: the writer gets what is left, closes the file and renames it.
    /// Returns at once; the outcome arrives from [`FinishingRecording::join`] or on drop.
    pub(crate) fn finish(mut self, session: Option<&Recorder>) -> FinishingRecording {
        if let Some(session) = session {
            // Anything captured since the last pump. A full backlog loses this tail, which
            // is at most a fraction of a second.
            let _ = self.pump(session);
        }
        self.batches = None;
        FinishingRecording {
            thread: self.thread.take(),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // Closing the channel lets the writer finish the file; it is not waited for.
        self.batches = None;
    }
}

pub(crate) struct FinishingRecording {
    thread: Option<JoinHandle<Finished>>,
}

impl FinishingRecording {
    pub(crate) fn is_done(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(crate) fn join(mut self) -> Finished {
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(finished)) => finished,
            Some(Err(_)) => Finished::Failed {
                message: String::from("the recording thread crashed"),
                kept: None,
            },
            None => Finished::Failed {
                message: String::from("the recording was already closed"),
                kept: None,
            },
        }
    }
}

fn write_loop(
    mut writer: Fmp4Writer<BufWriter<File>>,
    part: &Path,
    incoming: &Receiver<Vec<(usize, EncodedPacket)>>,
    bytes: &AtomicU64,
    media: &AtomicU64,
) -> Finished {
    let mut synced = Instant::now();
    let mut failure = None;
    'batches: for batch in incoming {
        for (track, packet) in &batch {
            if let Err(error) = writer.push(*track, packet) {
                failure = Some(format!("writing {}: {error}", part.display()));
                break 'batches;
            }
        }
        // Progress moves once a second, so the status (and anyone watching it) does too.
        let millis = u64::try_from(writer.duration().as_millis()).unwrap_or(u64::MAX);
        if millis / 1000 != media.load(Ordering::Relaxed) / 1000 {
            bytes.store(writer.bytes_written(), Ordering::Relaxed);
            media.store(millis, Ordering::Relaxed);
        }
        if synced.elapsed() >= SYNC_EVERY {
            synced = Instant::now();
            if let Err(error) = writer.get_ref().get_ref().sync_data() {
                tracing::warn!("syncing the recording: {error}");
            }
        }
    }
    let seconds = writer.duration().as_secs();
    if let Some(message) = failure {
        drop(writer);
        tracing::error!("{message}");
        return Finished::Failed {
            message,
            kept: recover(part).ok().flatten(),
        };
    }
    let closed = writer
        .finish()
        .and_then(|out| {
            out.into_inner()
                .map_err(std::io::IntoInnerError::into_error)
        })
        .and_then(|file| file.sync_all())
        .map(|()| index(part));
    match closed
        .map_err(|e| e.to_string())
        .and_then(|()| rename_part(part).map_err(|e| format!("naming {}: {e}", part.display())))
    {
        Ok(path) => Finished::Saved { path, seconds },
        Err(message) => {
            tracing::error!("finishing the recording: {message}");
            Finished::Failed {
                message,
                kept: recover(part).ok().flatten(),
            }
        }
    }
}

/// Gives the recording an ordinary MP4 index, so players show its length and can seek.
/// If that fails the file stays fragmented: still playable, just without seeking in some
/// players.
fn index(part: &Path) {
    let started = Instant::now();
    match finish_file(part) {
        Ok(Indexed::Done { duration }) => tracing::info!(
            seconds = duration.as_secs(),
            ms = started.elapsed().as_millis(),
            "recording indexed"
        ),
        Ok(other) => tracing::debug!(?other, "recording index"),
        Err(error) => tracing::warn!(
            file = %part.display(),
            "could not index the recording; it stays fragmented: {error}"
        ),
    }
    if let Err(error) = prefer_first_audio(part) {
        tracing::warn!("could not set the default audio track: {error}");
    }
}

/// Gives a finished `.part` its final name, adding a number if that name is taken.
fn rename_part(part: &Path) -> std::io::Result<PathBuf> {
    let name = part
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = name.strip_suffix(".mp4.part").unwrap_or(&name);
    let dir = part.parent().unwrap_or_else(|| Path::new("."));
    let mut target = dir.join(format!("{stem}.mp4"));
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{stem} ({n}).mp4"));
        n += 1;
    }
    fs::rename(part, &target)?;
    Ok(target)
}

/// Cuts a crashed or failed recording back to its last whole fragment, indexes it and
/// renames it. `None` when nothing in it is usable; the file is then left as it is.
fn recover(part: &Path) -> std::io::Result<Option<PathBuf>> {
    match finish_file(part)? {
        Indexed::NoMedia => Ok(None),
        Indexed::Done { .. } | Indexed::AlreadyDone => {
            let _ = prefer_first_audio(part);
            rename_part(part).map(Some)
        }
    }
}

/// Recordings a crash left behind in `dir`, repaired and renamed. Files with nothing
/// usable are left alone (and listed in the log), never deleted.
pub(crate) fn recover_all(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut recovered = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_ours = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(PART_SUFFIX));
        if !is_ours {
            continue;
        }
        match recover(&path) {
            Ok(Some(saved)) => {
                tracing::info!(file = %saved.display(), "recovered a recording cut off by a crash");
                recovered.push(saved);
            }
            Ok(None) => {
                tracing::warn!(file = %path.display(), "unfinished recording has nothing playable; left as it is");
            }
            Err(error) => {
                tracing::warn!(file = %path.display(), "could not recover recording: {error}");
            }
        }
    }
    recovered
}

/// Brings files an older Feather saved in `dir` up to date, on a background thread:
/// fragmented recordings get an index (length shown, seeking works) and every clip and
/// recording gets desktop audio as the default track. A file in use is skipped and tried
/// again next start.
pub(crate) fn update_old_files(dir: &Path) {
    let dir = dir.to_owned();
    let spawned = std::thread::Builder::new()
        .name("update old files".into())
        .spawn(move || {
            let Ok(entries) = fs::read_dir(&dir) else {
                return;
            };
            for path in entries.flatten().map(|e| e.path()) {
                if !path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                {
                    continue;
                }
                if needs_finishing(&path).unwrap_or(false) {
                    match finish_file(&path) {
                        Ok(done) => {
                            tracing::info!(file = %path.display(), ?done, "indexed an older recording");
                        }
                        Err(error) => {
                            tracing::info!(file = %path.display(), "older recording not indexed yet: {error}");
                            continue;
                        }
                    }
                }
                match prefer_first_audio(&path) {
                    Ok(true) => tracing::info!(file = %path.display(), "desktop audio made the default track"),
                    Ok(false) => {}
                    Err(error) => tracing::info!(file = %path.display(), "default audio track not set yet: {error}"),
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("could not start updating older files: {error}");
    }
}
