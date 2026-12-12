// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! End-to-end check of the fragmented MP4 writer against `ffmpeg`.
//!
//! `ffmpeg` encodes a short test pattern to raw H.264 / HEVC (with access unit delimiters, so
//! frames can be split) and to AAC in ADTS. The streams are fed through [`Fmp4Writer`] as
//! the recorder would feed them, and `ffmpeg` must then decode the result without a single
//! error, with the right streams and duration. A copy cut off mid-fragment must decode
//! cleanly once trimmed to [`complete_length`].
//!
//! Skipped (with a note) when `ffmpeg` and `ffprobe` are not on the PATH.

#![allow(
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "a test harness: a failed step should stop the test with its message"
)]

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use bytes::Bytes;
use feather_core::bitstream::{is_keyframe, nal_type, nal_units};
use feather_core::fmp4::{
    AudioTrack, Fmp4Writer, Repair, VideoTrack, complete_length, repair_file,
};
use feather_core::mp4_finish::{Finished, finish_file, needs_finishing};
use feather_core::mp4_tracks::prefer_first_audio;
use feather_core::{Codec, EncodedPacket, MediaTime};

const FPS: u64 = 30;
const SECONDS: u64 = 6;

fn tools_present() -> bool {
    ["ffmpeg", "ffprobe"].iter().all(|tool| {
        Command::new(tool)
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("feather-fmp4-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn ffmpeg(args: &[&str]) {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-y"])
        .args(args)
        .output()
        .expect("ffmpeg runs");
    assert!(
        output.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Raw Annex-B video, one access unit per frame (split at access unit delimiters).
fn encode_video(dir: &Path, codec: Codec) -> Vec<Vec<u8>> {
    let path = dir.join("video.bitstream");
    let duration = SECONDS.to_string();
    let rate = FPS.to_string();
    let (encoder, params_key, params, format) = match codec {
        Codec::H264 => (
            "libx264",
            "-x264-params",
            "aud=1:keyint=30:bframes=0",
            "h264",
        ),
        Codec::Hevc => (
            "libx265",
            "-x265-params",
            "aud=1:keyint=30:bframes=0:log-level=error",
            "hevc",
        ),
    };
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=size=320x240:rate={rate}:duration={duration}"),
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        encoder,
        params_key,
        params,
        "-f",
        format,
        path.to_str().expect("utf-8 path"),
    ]);
    let data = fs::read(&path).expect("bitstream");
    let delimiter = match codec {
        Codec::H264 => 9,
        Codec::Hevc => 35,
    };
    let mut units: Vec<Vec<u8>> = Vec::new();
    for nal in nal_units(&data) {
        if nal_type(codec, nal) == Some(delimiter) || units.is_empty() {
            units.push(Vec::new());
        }
        let unit = units.last_mut().expect("unit");
        unit.extend_from_slice(&[0, 0, 0, 1]);
        unit.extend_from_slice(nal);
    }
    units
}

fn encode_audio(dir: &Path) -> (Vec<Vec<u8>>, Vec<u8>) {
    let path = dir.join("audio.aac");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("sine=frequency=440:sample_rate=48000:duration={SECONDS}"),
        "-ac",
        "2",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-f",
        "adts",
        path.to_str().expect("utf-8 path"),
    ]);
    let data = fs::read(&path).expect("adts");
    let mut frames = Vec::new();
    let mut config = Vec::new();
    let mut at = 0;
    while at + 7 <= data.len() {
        let header = &data[at..at + 7];
        assert_eq!(header[0], 0xFF, "ADTS sync");
        let length = (usize::from(header[3] & 0x03) << 11)
            | (usize::from(header[4]) << 3)
            | (usize::from(header[5]) >> 5);
        let protection_absent = header[1] & 1 == 1;
        let header_len = if protection_absent { 7 } else { 9 };
        if config.is_empty() {
            let object = (header[2] >> 6) + 1;
            let rate_index = (header[2] >> 2) & 0x0F;
            let channels = ((header[2] & 1) << 2) | (header[3] >> 6);
            config = vec![
                (object << 3) | (rate_index >> 1),
                ((rate_index & 1) << 7) | (channels << 3),
            ];
        }
        frames.push(data[at + header_len..at + length].to_vec());
        at += length;
    }
    (frames, config)
}

fn packet(pts_nanos: u64, duration: Duration, data: Vec<u8>, keyframe: bool) -> EncodedPacket {
    let pts = MediaTime::from_nanos(i64::try_from(pts_nanos).expect("small"));
    EncodedPacket {
        pts,
        dts: pts,
        duration,
        keyframe,
        data: Bytes::from(data),
    }
}

/// Feeds video and audio interleaved by time, the way the recorder hands packets over.
fn write(codec: Codec, units: &[Vec<u8>], aac: &[Vec<u8>], config: &[u8]) -> Vec<u8> {
    let start = 5_000_000_000u64; // a session never starts at zero on the media clock
    let frame = Duration::from_nanos(1_000_000_000 / FPS);
    let aac_frame = Duration::from_nanos(1024 * 1_000_000_000 / 48_000);
    let parameter_sets = units.first().expect("first unit").clone();
    let mut writer = Fmp4Writer::new(
        Vec::new(),
        &VideoTrack {
            codec,
            width: 320,
            height: 240,
            parameter_sets,
        },
        &[AudioTrack {
            rate: 48_000,
            channels: 2,
            config: config.to_vec(),
        }],
    )
    .expect("header");
    let mut audio = aac.iter().enumerate().peekable();
    for (i, unit) in units.iter().enumerate() {
        let pts = start + i as u64 * frame.as_nanos() as u64;
        while let Some((j, frame_data)) = audio.peek() {
            let audio_pts = start + *j as u64 * aac_frame.as_nanos() as u64;
            if audio_pts > pts {
                break;
            }
            writer
                .push(
                    1,
                    &packet(audio_pts, aac_frame, (*frame_data).clone(), true),
                )
                .expect("audio");
            audio.next();
        }
        let key = is_keyframe(codec, unit);
        writer
            .push(0, &packet(pts, frame, unit.clone(), key))
            .expect("video");
    }
    writer.finish().expect("finish")
}

fn decode_errors(path: &Path) -> String {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("ffmpeg runs");
    assert!(output.status.success(), "decode failed");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn probe(path: &Path, entries: &str) -> String {
    let output = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn check_codec(codec: Codec, name: &str, ffprobe_name: &str) {
    if !tools_present() {
        eprintln!("ffmpeg/ffprobe not found; skipping the {name} round trip");
        return;
    }
    let dir = scratch(name);
    let units = encode_video(&dir, codec);
    assert_eq!(units.len() as u64, FPS * SECONDS, "one unit per frame");
    let (aac, config) = encode_audio(&dir);
    let file = write(codec, &units, &aac, &config);

    let path = dir.join("recording.mp4");
    fs::write(&path, &file).expect("write");
    assert_eq!(decode_errors(&path), "", "clean decode");
    let streams = probe(&path, "stream=codec_name");
    assert_eq!(streams, format!("{ffprobe_name}\naac"));
    let frames = probe(&path, "stream=nb_read_frames").lines().count();
    assert_eq!(frames, 2);
    let duration: f64 = probe(&path, "format=duration").parse().expect("duration");
    assert!(
        (duration - SECONDS as f64).abs() < 0.2,
        "duration {duration}"
    );

    assert_eq!(
        complete_length(&mut Cursor::new(&file)).expect("scan"),
        Some(file.len() as u64)
    );

    // Cut off two thirds of the way in, as a crash would: trimmed, it decodes cleanly
    // and keeps most of what was recorded.
    let cut = &file[..file.len() * 2 / 3];
    let keep = complete_length(&mut Cursor::new(cut))
        .expect("scan")
        .expect("fragmented");
    assert!(keep < cut.len() as u64 && keep > 0);
    // The file-level repair does the same in place, and a whole file is left alone.
    let repaired = dir.join("repaired.mp4");
    fs::write(&repaired, cut).expect("write");
    assert_eq!(
        repair_file(&repaired).expect("repair"),
        Repair::Trimmed { kept: keep }
    );
    assert_eq!(repair_file(&repaired).expect("again"), Repair::Complete);
    assert_eq!(fs::metadata(&repaired).expect("size").len(), keep);
    let header = dir.join("header.mp4");
    let header_bytes = &file[..usize::try_from(
        complete_length(&mut Cursor::new(&file[..2000]))
            .expect("scan")
            .expect("moov"),
    )
    .expect("small")];
    fs::write(&header, header_bytes).expect("write");
    assert_eq!(repair_file(&header).expect("repair"), Repair::Unusable);
    assert_eq!(fs::read(&header).expect("read"), header_bytes);
    assert_eq!(decode_errors(&repaired), "", "clean decode after repair");
    let kept: f64 = probe(&repaired, "format=duration")
        .parse()
        .expect("duration");
    assert!(kept > 2.5 && kept < 4.5, "kept {kept} s of {SECONDS}");

    // `write` feeds audio only up to the last video frame, and its first audio packet
    // arrives just before the first keyframe, which the writer drops by design.
    let frame_ns = 1_000_000_000 / FPS;
    let aac_ns = 1024 * 1_000_000_000 / 48_000;
    let last_video = (units.len() as u64 - 1) * frame_ns;
    let audio_written = (0..aac.len() as u64)
        .filter(|j| j * aac_ns <= last_video)
        .count()
        - 1;
    check_finish(&dir, &file, units.len(), audio_written);
    assert!(matches!(
        finish_file(&repaired).expect("finish repaired"),
        Finished::Done { .. }
    ));
    assert_eq!(
        decode_errors(&repaired),
        "",
        "clean decode of finished repair"
    );

    let _ = fs::remove_dir_all(&dir);
}

fn top_level(bytes: &[u8]) -> Vec<(usize, [u8; 4])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4")) as usize;
        out.push((at, bytes[at + 4..at + 8].try_into().expect("4")));
        assert!(size >= 8, "box size");
        at += size;
    }
    out
}

fn count_packets(path: &Path) -> String {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_packets",
            "-show_entries",
            "stream=nb_read_packets",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("ffprobe runs");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn check_finish(dir: &Path, fragmented: &[u8], video_frames: usize, audio_frames: usize) {
    let path = dir.join("finished.mp4");
    fs::write(&path, fragmented).expect("write");
    assert!(needs_finishing(&path).expect("check"));
    assert_eq!(
        count_packets(&path),
        format!("{video_frames}\n{audio_frames}"),
        "everything written is in the fragments"
    );
    let Finished::Done { duration } = finish_file(&path).expect("finish") else {
        panic!("not finished");
    };
    assert!(
        (duration.as_secs_f64() - SECONDS as f64).abs() < 0.1,
        "duration {duration:?}"
    );
    let finished = fs::read(&path).expect("read");
    let kinds: Vec<[u8; 4]> = top_level(&finished).iter().map(|(_, k)| *k).collect();
    assert!(!kinds.contains(b"moof"), "no fragments left");
    assert_eq!(kinds.iter().filter(|k| *k == b"moov").count(), 1);
    assert_eq!(kinds.last(), Some(b"moov"));
    assert_eq!(
        probe(&path, "stream=nb_frames"),
        format!("{video_frames}\n{audio_frames}")
    );
    let length: f64 = probe(&path, "format=duration").parse().expect("duration");
    assert!((length - SECONDS as f64).abs() < 0.1, "length {length}");
    assert_eq!(decode_errors(&path), "", "clean decode when finished");
    let seek = Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-ss", "3.5", "-i"])
        .arg(&path)
        .args(["-frames:v", "1", "-f", "null", "-"])
        .output()
        .expect("ffmpeg runs");
    assert!(seek.status.success() && seek.stderr.is_empty(), "seek");

    assert!(!needs_finishing(&path).expect("check"));
    check_default_audio(dir, &path);
    assert_eq!(finish_file(&path).expect("again"), Finished::AlreadyDone);
    assert_eq!(fs::read(&path).expect("read"), finished);

    let (index_at, _) = *top_level(&finished).last().expect("moov");
    let interrupted = dir.join("interrupted.mp4");
    fs::write(&interrupted, [fragmented, &finished[index_at..]].concat()).expect("write");
    assert!(matches!(
        finish_file(&interrupted).expect("redo"),
        Finished::Done { .. }
    ));
    assert_eq!(fs::read(&interrupted).expect("read"), finished);

    // Cut off while the index was being written: the partial index goes, then it's redone.
    fs::write(
        &interrupted,
        [fragmented, &finished[index_at..index_at + 100]].concat(),
    )
    .expect("write");
    assert!(matches!(
        finish_file(&interrupted).expect("redo"),
        Finished::Done { .. }
    ));
    assert_eq!(fs::read(&interrupted).expect("read"), finished);

    fs::write(&interrupted, &fragmented[..fragmented.len() * 2 / 3]).expect("write");
    let Finished::Done { duration } = finish_file(&interrupted).expect("recover") else {
        panic!("recovered file not finished");
    };
    assert!(duration.as_secs_f64() > 2.5, "kept {duration:?}");
    assert_eq!(
        decode_errors(&interrupted),
        "",
        "clean decode of recovered file"
    );

    let mut partial = finished.clone();
    let boxes = top_level(&finished);
    for pair in boxes.windows(2).step_by(2) {
        if &pair[0].1 == b"free" && &pair[1].1 == b"mdat" {
            partial[pair[0].0 + 4..pair[0].0 + 8].copy_from_slice(b"moof");
        }
    }
    assert_ne!(partial, finished);
    fs::write(&interrupted, &partial).expect("write");
    assert_eq!(
        finish_file(&interrupted).expect("resume"),
        Finished::AlreadyDone
    );
    assert_eq!(fs::read(&interrupted).expect("read"), finished);
}

#[test]
fn h264_round_trip_through_ffmpeg() {
    check_codec(Codec::H264, "h264", "h264");
}

#[test]
fn hevc_round_trip_through_ffmpeg() {
    check_codec(Codec::Hevc, "hevc", "hevc");
}

#[test]
fn not_an_mp4_is_left_alone() {
    let mut garbage = Cursor::new(b"RIFF....WAVEfmt ".to_vec());
    assert_eq!(complete_length(&mut garbage).expect("scan"), None);
}

/// With a second (microphone) track, only the first audio track is the player's default,
/// and ffmpeg (which maps the enabled flag to "default") agrees. Changes nothing twice.
fn check_default_audio(dir: &Path, finished: &Path) {
    let two = dir.join("two-audio.mp4");
    ffmpeg(&[
        "-i",
        finished.to_str().expect("utf-8"),
        "-map",
        "0:v",
        "-map",
        "0:a",
        "-map",
        "0:a",
        "-c",
        "copy",
        "-disposition:a:0",
        "default",
        "-disposition:a:1",
        "default",
        two.to_str().expect("utf-8"),
    ]);
    let defaults = |path: &Path| probe(path, "stream=index:stream_disposition=default");
    assert_eq!(
        defaults(&two),
        "0,1\n1,1\n2,1",
        "both audio tracks default before"
    );
    let before = fs::read(&two).expect("read");
    assert!(prefer_first_audio(&two).expect("patch"));
    assert_eq!(
        defaults(&two),
        "0,1\n1,1\n2,0",
        "only the first audio track after"
    );
    assert_eq!(
        fs::read(&two).expect("read").len(),
        before.len(),
        "same size"
    );
    assert_eq!(decode_errors(&two), "", "still decodes");
    assert!(
        !prefer_first_audio(&two).expect("again"),
        "nothing left to change"
    );
    assert!(!prefer_first_audio(finished).expect("single"));
}
