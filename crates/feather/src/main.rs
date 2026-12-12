// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Feather: records the game you are playing into a rolling buffer and saves the last
//! moments to MP4 when you press the clip hotkey.
//!
//! One program, two processes: started plainly it is the recorder, in the tray; started
//! with `--window` it is the settings and clips window, which only exists while open.

#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows app lists clips")
)]
mod clips;
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows app serves it")
)]
mod control;
mod logging;
#[cfg_attr(not(windows), allow(dead_code, reason = "probes run on Windows only"))]
mod probe;
#[cfg(windows)]
mod recording;
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows app reads it")
)]
mod settings;

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    match std::env::args().nth(1).as_deref() {
        Some(probe::PROCESS_LOOPBACK_ARG) => return probe::run_child(),
        // The window keeps no log of its own: the recorder's says what happened.
        Some(feather_ui::WINDOW_ARG) => return feather_ui::run(),
        _ => {}
    }
    // Opened by someone, the window comes up too; started at sign-in, only the tray.
    let background = std::env::args()
        .skip(1)
        .any(|arg| arg == feather_core::autostart::BACKGROUND_ARG);
    let log = logging::init(&run_stamp());
    install_crash_report(log.as_deref());
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Feather starting");
    match run(!background) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error:#}");
            report_fatal(&error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn report_fatal(error: &anyhow::Error) {
    let log = settings::local_dir().map_or_else(String::new, |dir| {
        format!("\n\nDetails are in {}", dir.join("logs").display())
    });
    feather_win::process::show_error("Feather could not start", &format!("{error:#}{log}"));
}

#[cfg(not(windows))]
fn report_fatal(_error: &anyhow::Error) {}

/// Native crashes (outside Rust's panic machinery) are written to the run's log too.
#[cfg(windows)]
fn install_crash_report(log: Option<&std::path::Path>) {
    if let Some(log) = log
        && let Err(error) = feather_win::crash::install(log)
    {
        tracing::warn!("crash reports will not reach the log: {error}");
    }
}

#[cfg(not(windows))]
fn install_crash_report(_log: Option<&std::path::Path>) {}

#[cfg(windows)]
fn run(show_window: bool) -> anyhow::Result<()> {
    app::run(show_window)
}

#[cfg(not(windows))]
fn run(_show_window: bool) -> anyhow::Result<()> {
    anyhow::bail!("Feather records with Windows Graphics Capture and only runs on Windows")
}

#[cfg(windows)]
fn run_stamp() -> String {
    let (year, month, day, hour, minute, second) = feather_win::mux::local_time();
    format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}")
}

#[cfg(not(windows))]
fn run_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{secs}")
}
