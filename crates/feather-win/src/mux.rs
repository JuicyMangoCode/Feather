// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Writes encoded packets to an MP4 file without re-encoding.
//!
//! The Media Foundation sink writer is used in pass-through mode: the input type equals the
//! output type, so it only packages the bitstream. A clip of any length takes milliseconds
//! of CPU and is bounded by disk speed.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use feather_core::{EncodedPacket, MediaTime, interleave};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFByteStream, IMFMediaType, IMFSinkWriter, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_USER_DATA, MF_SINK_WRITER_DISABLE_THROTTLING, MF_TRANSCODE_CONTAINERTYPE,
    MFCreateAttributes, MFCreateSinkWriterFromURL, MFSampleExtension_CleanPoint,
    MFTranscodeContainerType_MPEG4,
};
use windows::core::HSTRING;

use crate::aac::{AudioFormat, aac_type};
use crate::encoder::StreamFormat;
use crate::error::{Context, Result, filled, step};
use crate::media::{duration_to_hns, sample_with_bytes, subtype, video_type};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipInfo {
    pub path: PathBuf,
    pub frames: usize,
    pub audio_tracks: usize,
    pub bytes: usize,
    pub duration: Duration,
}

#[derive(Debug)]
pub struct AudioTrack<'a> {
    pub format: &'a AudioFormat,
    pub packets: Vec<&'a EncodedPacket>,
}

/// Writes a clip to `path` as MP4: the video (which must start with a keyframe) plus
/// `audio` tracks in the given order, trimmed to the video's span.
///
/// The file appears under its final name only once it is complete. Timestamps are rebased
/// so the clip starts at zero.
pub fn write_mp4(
    path: &Path,
    video_format: &StreamFormat,
    video: &[&EncodedPacket],
    audio: &[AudioTrack<'_>],
) -> Result<ClipInfo> {
    let partial = partial_path(path);
    match write_partial(&partial, video_format, video, audio) {
        Ok(stats) => {
            if let Err(error) = feather_core::mp4_tracks::prefer_first_audio(&partial) {
                tracing::warn!("could not set the default audio track: {error}");
            }
            fs::rename(&partial, path)?;
            Ok(ClipInfo {
                path: path.to_path_buf(),
                frames: stats.frames,
                audio_tracks: audio.len(),
                bytes: stats.bytes,
                duration: stats.duration,
            })
        }
        Err(error) => {
            if let Err(remove) = fs::remove_file(&partial)
                && remove.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %partial.display(), %remove, "could not remove partial clip");
            }
            Err(error)
        }
    }
}

struct Stats {
    frames: usize,
    bytes: usize,
    duration: Duration,
}

fn write_partial(
    partial: &Path,
    video_format: &StreamFormat,
    video: &[&EncodedPacket],
    audio: &[AudioTrack<'_>],
) -> Result<Stats> {
    let writer = open_writer(partial)?;
    let mut streams = vec![add_stream(&writer, &video_stream_type(video_format)?)?];
    for track in audio {
        streams.push(add_stream(&writer, &audio_stream_type(track.format)?)?);
    }
    // SAFETY: valid writer with its streams configured.
    unsafe { writer.BeginWriting() }.context("IMFSinkWriter::BeginWriting")?;

    let tracks: Vec<Vec<&EncodedPacket>> = audio.iter().map(|t| t.packets.clone()).collect();
    let ordered = interleave(video, &tracks);
    let origin = video.first().map_or(MediaTime::ZERO, |p| p.pts);
    let mut stats = Stats {
        frames: 0,
        bytes: 0,
        duration: Duration::ZERO,
    };
    for (stream, packet) in ordered {
        write_packet(&writer, streams[stream], packet, origin)?;
        stats.bytes += packet.data.len();
        if stream == 0 {
            stats.frames += 1;
            stats.duration = packet.end().saturating_since(origin);
        }
    }
    // SAFETY: valid writer; finalising writes the moov box and closes the file.
    unsafe { writer.Finalize() }.context("IMFSinkWriter::Finalize")?;
    Ok(stats)
}

fn video_stream_type(format: &StreamFormat) -> Result<IMFMediaType> {
    let media_type = video_type(
        subtype(format.codec),
        format.width,
        format.height,
        format.fps,
        Some(format.bitrate_bps),
    )?;
    // SAFETY: valid media type; the blob slice is valid for the call.
    unsafe { media_type.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &format.sequence_header) }
        .context("MF_MT_MPEG_SEQUENCE_HEADER")?;
    Ok(media_type)
}

fn audio_stream_type(format: &AudioFormat) -> Result<IMFMediaType> {
    let media_type = aac_type(format.rate, format.channels, format.bytes_per_second)?;
    if !format.user_data.is_empty() {
        // SAFETY: valid media type; the blob slice is valid for the call.
        unsafe { media_type.SetBlob(&MF_MT_USER_DATA, &format.user_data) }
            .context("MF_MT_USER_DATA")?;
    }
    Ok(media_type)
}

/// Adds a pass-through stream: the same type in and out, so nothing is re-encoded.
fn add_stream(writer: &IMFSinkWriter, media_type: &IMFMediaType) -> Result<u32> {
    // SAFETY: valid writer and media type.
    let stream = unsafe { writer.AddStream(media_type) }.context("IMFSinkWriter::AddStream")?;
    // SAFETY: as above.
    unsafe { writer.SetInputMediaType(stream, media_type, None::<&IMFAttributes>) }
        .context("IMFSinkWriter::SetInputMediaType")?;
    Ok(stream)
}

fn open_writer(path: &Path) -> Result<IMFSinkWriter> {
    let mut attributes = None;
    // SAFETY: valid out pointer.
    unsafe { MFCreateAttributes(&raw mut attributes, 2) }.context("MFCreateAttributes")?;
    let attributes: IMFAttributes = filled(attributes, "MFCreateAttributes")?;
    // SAFETY: setters on our own attribute store with constant GUIDs.
    // We hand it data as fast as the disk takes it; there is no live source to pace.
    step("sink writer attributes", || unsafe {
        attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        attributes.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
    })?;
    let url = HSTRING::from(path);
    // SAFETY: `url` and `attributes` outlive the call; no byte stream (the writer opens
    // the file itself).
    unsafe { MFCreateSinkWriterFromURL(&url, None::<&IMFByteStream>, &attributes) }
        .context("MFCreateSinkWriterFromURL")
}

fn write_packet(
    writer: &IMFSinkWriter,
    stream: u32,
    packet: &EncodedPacket,
    origin: MediaTime,
) -> Result<()> {
    let sample = sample_with_bytes(
        &packet.data,
        duration_to_hns(packet.pts.saturating_since(origin)),
        duration_to_hns(packet.duration),
    )?;
    if packet.keyframe {
        // SAFETY: valid sample attribute store.
        unsafe { sample.SetUINT32(&MFSampleExtension_CleanPoint, 1) }.context("CleanPoint")?;
    }
    // SAFETY: valid writer, a stream it owns, and a filled sample.
    unsafe { writer.WriteSample(stream, &sample) }.context("IMFSinkWriter::WriteSample")
}

fn partial_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// Local wall-clock time as (year, month, day, hour, minute, second), for file names.
#[must_use]
pub fn local_time() -> (u16, u16, u16, u16, u16, u16) {
    // SAFETY: no arguments; returns a plain struct.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// A file name for a clip of `game` saved now, unique to the second.
#[must_use]
pub fn clip_file_name(game: &str, local_time: (u16, u16, u16, u16, u16, u16)) -> String {
    let (year, month, day, hour, minute, second) = local_time;
    let stem: String = game
        .trim_end_matches(".exe")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{stem} {year:04}-{month:02}-{day:02} {hour:02}-{minute:02}-{second:02}.mp4")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_filesystem_safe() {
        assert_eq!(
            clip_file_name("FiveM_b3751_GTAProcess.exe", (2026, 12, 5, 21, 7, 3)),
            "FiveM_b3751_GTAProcess 2026-12-05 21-07-03.mp4"
        );
        assert_eq!(
            clip_file_name("a b?.exe", (1, 2, 3, 4, 5, 6)),
            "a_b_ 0001-02-03 04-05-06.mp4"
        );
    }

    #[test]
    fn partial_path_appends() {
        assert_eq!(
            partial_path(Path::new(r"C:\clips\x.mp4")),
            PathBuf::from(r"C:\clips\x.mp4.part")
        );
    }
}
