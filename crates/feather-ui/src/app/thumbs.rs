// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Makes clip thumbnails on one background thread and hands the pictures to the Clips
//! tab as they're ready. Making one means decoding a frame, so the list shows up at once
//! and the pictures fill in after; ones made before are just loaded from disk.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use feather_core::thumbs::{self, LIST_WIDTH, WIDTH};
use feather_win::thumbs::{Picture, Thumbnailer};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer, Weak};

use super::generated::AppWindow;

pub(super) struct Job {
    pub clip: PathBuf,
    pub thumb: String,
}

enum Request {
    Make(Vec<Job>),
    Tidy(HashSet<String>),
}

pub(super) struct Worker {
    requests: Sender<Request>,
}

impl Worker {
    /// Starts the thread. `ready` runs on the UI thread with each finished picture.
    /// Returns `None` (no thumbnails, everything else works) without `%LOCALAPPDATA%` or a
    /// thread.
    pub(super) fn start(
        ui: Weak<AppWindow>,
        ready: fn(&AppWindow, String, &Picture),
    ) -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("Feather")
            .join("thumbs");
        let (requests, incoming) = channel();
        std::thread::Builder::new()
            .name("thumbnails".into())
            .spawn(move || run(&dir, &incoming, &ui, ready))
            .inspect_err(|error| eprintln!("no thumbnail thread: {error}"))
            .ok()?;
        Some(Self { requests })
    }

    pub(super) fn make(&self, jobs: Vec<Job>) {
        if !jobs.is_empty() {
            let _ = self.requests.send(Request::Make(jobs));
        }
    }

    pub(super) fn tidy(&self, live: HashSet<String>) {
        let _ = self.requests.send(Request::Tidy(live));
    }
}

fn run(
    dir: &std::path::Path,
    incoming: &Receiver<Request>,
    ui: &Weak<AppWindow>,
    ready: fn(&AppWindow, String, &Picture),
) {
    let maker = match Thumbnailer::new() {
        Ok(maker) => maker,
        Err(error) => {
            eprintln!("thumbnails are off: {error}");
            return;
        }
    };
    if let Err(error) = std::fs::create_dir_all(dir) {
        eprintln!("thumbnails are off: {}: {error}", dir.display());
        return;
    }
    // Clips that couldn't be read this session (still being copied in, damaged, a codec
    // Windows lacks). Not retried until the UI restarts, so one bad file doesn't cost a
    // decode on every refresh.
    let mut failed = HashSet::new();
    while let Ok(request) = incoming.recv() {
        match request {
            Request::Make(jobs) => {
                for job in jobs {
                    if failed.contains(&job.thumb) {
                        continue;
                    }
                    let path = dir.join(&job.thumb);
                    let picture = if path.is_file() {
                        maker.load(&path, LIST_WIDTH)
                    } else {
                        maker
                            .make(&job.clip, &path, WIDTH)
                            .and_then(|()| maker.load(&path, LIST_WIDTH))
                    };
                    match picture {
                        Ok(picture) => {
                            let thumb = job.thumb;
                            let sent =
                                ui.upgrade_in_event_loop(move |ui| ready(&ui, thumb, &picture));
                            if sent.is_err() {
                                return; // The window is gone.
                            }
                        }
                        Err(error) => {
                            eprintln!("no thumbnail for {}: {error}", job.clip.display());
                            failed.insert(job.thumb);
                        }
                    }
                }
            }
            Request::Tidy(live) => tidy(dir, &live),
        }
    }
}

fn tidy(dir: &std::path::Path, live: &HashSet<String>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let names: Vec<String> = read
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    for name in thumbs::stale(names.iter().map(String::as_str), live) {
        if let Err(error) = std::fs::remove_file(dir.join(name)) {
            eprintln!("could not remove old thumbnail {name}: {error}");
        }
    }
}

/// A decoded picture as something the window can show. Only on the UI thread.
pub(super) fn image(picture: &Picture) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &picture.rgba,
        picture.width,
        picture.height,
    ))
}
