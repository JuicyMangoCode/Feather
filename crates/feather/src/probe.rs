// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Tries risky Windows features in a child process first.
//!
//! Process loopback (desktop audio minus Feather's own sounds) has taken the recorder down
//! on some machines in a way no handler can catch. A short child run of the same code
//! answers whether it is safe here: if the child dies, the recorder records the output
//! device instead, and the log says which step failed and how.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) const PROCESS_LOOPBACK_ARG: &str = "--probe-process-loopback";
/// A probe that crashes spends a few seconds in Windows Error Reporting; one that hangs
/// is killed after this.
const DEADLINE: Duration = Duration::from_secs(20);

#[cfg(windows)]
pub(crate) fn run_child() -> std::process::ExitCode {
    feather_win::process::no_crash_dialogs();
    match feather_win::audio_capture::probe_process_loopback() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            use std::io::Write as _;
            let _ = writeln!(std::io::stdout(), "error: {error:#}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
pub(crate) fn decide_process_loopback() {
    use feather_win::audio_capture as capture;
    if let Some(step) = capture::process_loopback_known_bad() {
        tracing::warn!(
            step,
            "process loopback crashed here before; desktop audio records the output device \
             (Feather's own sounds will be in clips)"
        );
        capture::set_process_loopback_allowed(false);
        return;
    }
    let started = Instant::now();
    match probe() {
        Ok(steps) => {
            capture::clear_process_loopback_crash();
            tracing::info!(
                ms = started.elapsed().as_millis(),
                last = steps.last().map_or("", String::as_str),
                "process loopback probe passed"
            );
        }
        Err(Failed { status, steps }) => {
            let last = steps
                .last()
                .cloned()
                .unwrap_or_else(|| String::from("not started"));
            tracing::warn!(
                status,
                last_step = %last,
                steps = %steps.join(" > "),
                "process loopback probe failed; desktop audio records the output device \
                 (Feather's own sounds will be in clips)"
            );
            capture::set_process_loopback_allowed(false);
            // A clean error is not remembered (the device may simply be missing now); a
            // crash is, so later starts don't repeat it.
            if !status.starts_with("exit 2") {
                capture::record_process_loopback_crash(&format!("{last} (probe {status})"));
            }
        }
    }
}

struct Failed {
    status: String,
    steps: Vec<String>,
}

fn probe() -> Result<Vec<String>, Failed> {
    let failed = |status: String, steps: Vec<String>| Failed { status, steps };
    let exe = std::env::current_exe().map_err(|e| failed(format!("no exe path: {e}"), vec![]))?;
    let mut child = Command::new(exe)
        .arg(PROCESS_LOOPBACK_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failed(format!("could not start: {e}"), vec![]))?;
    let reader = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = out.read_to_string(&mut text);
            text
        })
    });
    let deadline = Instant::now() + DEADLINE;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let text = reader.and_then(|r| r.join().ok()).unwrap_or_default();
    let steps: Vec<String> = text.lines().map(str::to_owned).collect();
    match status {
        Some(s) if s.success() => Ok(steps),
        Some(s) => Err(failed(describe(s.code()), steps)),
        None => Err(failed(String::from("hung, killed"), steps)),
    }
}

/// `exit 2`, or the NTSTATUS a crash ended the child with, in hex.
fn describe(code: Option<i32>) -> String {
    match code {
        Some(code @ 0..=255) => format!("exit {code}"),
        Some(code) => format!("crashed 0x{:08X}", code.cast_unsigned()),
        None => String::from("ended without a code"),
    }
}
