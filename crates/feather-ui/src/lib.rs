// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The Feather window: settings and clips. It lives in `feather.exe` and opens when that is
//! started with [`WINDOW_ARG`]; it drives the recorder only through the control channel,
//! and the process exits completely when the window closes.

// `deny`, not `forbid`: Slint's generated UI code opts back in for its own internals.
// Nothing written by hand in this crate uses `unsafe`.
#![deny(unsafe_code)]

#[cfg(windows)]
mod app;
#[cfg_attr(not(windows), allow(dead_code, reason = "used by the Windows window"))]
mod browse;
#[cfg_attr(not(windows), allow(dead_code, reason = "used by the Windows window"))]
mod form;

pub const WINDOW_ARG: &str = "--window";

/// Opens the window and runs until it closes. One window per session: a second call
/// raises the open one and returns.
#[cfg(windows)]
#[must_use = "the exit code says whether the window could be opened"]
pub fn run() -> std::process::ExitCode {
    app::run()
}
