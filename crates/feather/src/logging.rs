// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Logging to the console and to one file per run.
//!
//! Files go to `%LOCALAPPDATA%\Feather\logs\Feather <local time>.log`. The newest
//! [`KEEP`] are kept. Panics are logged before the process dies, so a crash leaves a reason
//! behind in the file.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

const KEEP: usize = 10;
const PREFIX: &str = "Feather ";
const SUFFIX: &str = ".log";

/// Sets up console and file logging. Returns the file path, if a file could be opened.
/// Logging to the console works even when the file cannot be created.
pub(crate) fn init(run_stamp: &str) -> Option<PathBuf> {
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let console = fmt::layer()
        .with_target(false)
        .with_writer(io::stderr)
        .with_filter(filter());

    let opened = log_dir().map(|dir| open_run_log(&dir, run_stamp));
    let (file_layer, path, failure) = match opened {
        Some(Ok((file, path))) => {
            let layer = fmt::layer()
                .with_target(false)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .with_filter(filter());
            (Some(layer), Some(path), None)
        }
        Some(Err(error)) => (None, None, Some(error.to_string())),
        None => (None, None, Some(String::from("LOCALAPPDATA is not set"))),
    };
    tracing_subscriber::registry()
        .with(console)
        .with(file_layer)
        .init();
    install_panic_hook();

    match (&path, failure) {
        (Some(path), _) => tracing::info!(file = %path.display(), "logging to file"),
        (None, Some(reason)) => tracing::warn!(%reason, "logging to the console only"),
        (None, None) => {}
    }
    path
}

fn log_dir() -> Option<PathBuf> {
    crate::settings::local_dir().map(|dir| dir.join("logs"))
}

/// Creates `dir`, removes old logs so that `KEEP` remain after this one, and opens a new
/// file for this run.
fn open_run_log(dir: &Path, run_stamp: &str) -> io::Result<(File, PathBuf)> {
    fs::create_dir_all(dir)?;
    prune(dir, KEEP.saturating_sub(1))?;
    let path = dir.join(format!("{PREFIX}{run_stamp}{SUFFIX}"));
    let file = File::options().create(true).append(true).open(&path)?;
    Ok((file, path))
}

/// Deletes the oldest log files in `dir` until at most `keep` remain. Names embed a
/// sortable timestamp, so name order is age order. Other files are never touched.
fn prune(dir: &Path, keep: usize) -> io::Result<()> {
    let mut logs: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(PREFIX) && n.ends_with(SUFFIX))
        })
        .collect();
    logs.sort();
    let excess = logs.len().saturating_sub(keep);
    for old in &logs[..excess] {
        fs::remove_file(old)?;
    }
    Ok(())
}

fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| String::from("(no message)"));
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        tracing::error!(
            thread = thread.name().unwrap_or("unnamed"),
            %location,
            "panic: {payload}"
        );
        default(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_keeps_the_newest_logs_and_ignores_other_files() {
        let dir = std::env::temp_dir().join(format!("feather-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        for day in 1..=5 {
            fs::write(
                dir.join(format!("Feather 2026-12-0{day} 10-00-00.log")),
                "x",
            )
            .expect("log");
        }
        fs::write(dir.join("notes.txt"), "keep me").expect("other");

        let (_file, path) = open_run_log(&dir, "2026-12-06 10-00-00").expect("open");
        prune(&dir, 2).expect("prune");

        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "Feather 2026-12-05 10-00-00.log",
                "Feather 2026-12-06 10-00-00.log",
                "notes.txt"
            ]
        );
        assert!(path.ends_with("Feather 2026-12-06 10-00-00.log"));
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
