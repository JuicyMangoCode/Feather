// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Turning Ctrl+C and a closing console window into an orderly shutdown.

use std::sync::OnceLock;
use std::time::Duration;

use crossbeam_channel::Sender;
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
};
use windows::core::BOOL;

use crate::error::{Context, Result};

static SHUTDOWN: OnceLock<Sender<()>> = OnceLock::new();

/// How long a console close waits for the recorder to finish before Windows kills us.
/// Windows allows about five seconds.
const CLOSE_GRACE: Duration = Duration::from_millis(4500);

/// Sends `()` on `shutdown` when the user presses Ctrl+C or closes the console.
///
/// Can be installed once per process; later calls keep the first sender.
pub fn on_shutdown(shutdown: Sender<()>) -> Result<()> {
    if SHUTDOWN.set(shutdown).is_err() {
        tracing::warn!("console shutdown handler already installed");
        return Ok(());
    }
    // SAFETY: `handler` is a plain function that lives for the whole program.
    unsafe { SetConsoleCtrlHandler(Some(handler), true) }.context("SetConsoleCtrlHandler")
}

unsafe extern "system" fn handler(event: u32) -> BOOL {
    let Some(shutdown) = SHUTDOWN.get() else {
        return false.into();
    };
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            let _ = shutdown.try_send(());
            true.into()
        }
        CTRL_CLOSE_EVENT => {
            let _ = shutdown.try_send(());
            // Returning ends the process immediately, so give main time to finish a save
            // and stop the encoder cleanly.
            std::thread::sleep(CLOSE_GRACE);
            true.into()
        }
        _ => false.into(),
    }
}
