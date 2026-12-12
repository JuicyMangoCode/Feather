// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! End-to-end check of the trimmer against `ffmpeg`: a clip made by `ffmpeg` (H.264 with a
//! keyframe every second, two AAC tracks with the usual priming edit) is trimmed, and the
//! result must decode without errors to exactly the frames in the chosen range.
//!
//! Skipped (with a note) when `ffmpeg` and `ffprobe` are not on the PATH.

#![allow(
    clippy::expect_used,
    reason = "a test harness: a failed step should stop the test with its message"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use feather_core::mp4_trim::{length, trim_file};

fn tools_present() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|tool| {
        Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("feather-trim-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn run(tool: &str, args: &[&str]) -> String {
    let output = Command::new(tool)
        .args(["-hide_banner", "-v", "error"])
        .args(args)
        .output()
        .expect("tool runs");
    assert!(
        output.status.success(),
        "{tool} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

fn path(p: &Path) -> &str {
    p.to_str().expect("utf-8 path")
}

/// Eight seconds of H.264 (keyframe every second) and two AAC tracks, made by `ffmpeg`.
fn make_source(dir: &Path) -> PathBuf {
    let source = dir.join("source.mp4");
    run(
        "ffmpeg",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=8",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:d=8",
            "-f",
            "lavfi",
            "-i",
            "sine=f=660:d=8",
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-c:v",
            "libx264",
            "-x264-params",
            "keyint=30:bframes=0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-y",
            path(&source),
        ],
    );
    source
}

#[test]
fn a_trim_decodes_to_exactly_the_chosen_frames() {
    if !tools_present() {
        eprintln!("skipped: ffmpeg/ffprobe not found");
        return;
    }
    let dir = scratch("exact");
    let source = make_source(&dir);
    assert_eq!(length(&source).expect("length"), Duration::from_secs(8));

    let out = dir.join("trim.mp4");
    let mut reports = 0;
    let trimmed = trim_file(
        &source,
        &out,
        Duration::from_millis(2500),
        Duration::from_millis(6200),
        &mut |done, total| {
            assert!(done <= total);
            reports += 1;
        },
    )
    .expect("trim");
    assert!(reports > 0);
    assert_eq!(trimmed.duration, Duration::from_millis(3700));
    assert_eq!(length(&out).expect("length"), Duration::from_millis(3700));

    let errors = run(
        "ffmpeg",
        &["-i", path(&out), "-map", "0", "-f", "null", "-"],
    );
    assert!(errors.trim().is_empty(), "decode errors: {errors}");
    let frames = run(
        "ffprobe",
        &[
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "csv=p=0",
            path(&out),
        ],
    );
    assert_eq!(frames.trim(), "111", "3.7 s at 30 fps");
    let streams = run(
        "ffprobe",
        &[
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
            path(&out),
        ],
    );
    assert_eq!(
        streams.split_whitespace().collect::<Vec<_>>(),
        ["video", "audio", "audio"]
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn existing_files_are_left_alone_and_failures_leave_nothing() {
    if !tools_present() {
        eprintln!("skipped: ffmpeg/ffprobe not found");
        return;
    }
    let dir = scratch("refuse");
    let source = make_source(&dir);
    let out = dir.join("trim.mp4");
    fs::write(&out, b"someone's file").expect("existing file");
    // An existing file is never overwritten, and a failed trim leaves nothing behind.
    assert!(
        trim_file(
            &source,
            &out,
            Duration::ZERO,
            Duration::from_secs(2),
            &mut |_, _| {}
        )
        .is_err()
    );
    assert_eq!(fs::read(&out).expect("still there"), b"someone's file");
    let short = dir.join("short.mp4");
    assert!(
        trim_file(
            &source,
            &short,
            Duration::from_secs(1),
            Duration::from_millis(1200),
            &mut |_, _| {}
        )
        .is_err()
    );
    assert!(!short.exists());
    let _ = fs::remove_dir_all(&dir);
}
