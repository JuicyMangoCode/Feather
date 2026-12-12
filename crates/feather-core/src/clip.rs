// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Deciding which stretch of the buffer a clip covers, and what can stop one being saved.

use std::time::Duration;

use thiserror::Error;

use crate::packet::EncodedPacket;
use crate::time::MediaTime;

/// The time range a clip should cover, before keyframe alignment.
///
/// The ring snapshot later widens `start` back to the nearest keyframe, so the written file
/// may begin slightly earlier than `start`, never later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipPlan {
    pub start: MediaTime,
    pub end: MediaTime,
}

impl ClipPlan {
    #[must_use]
    pub fn length(&self) -> Duration {
        self.end.saturating_since(self.start)
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ClipError {
    #[error("the buffer is empty")]
    EmptyBuffer,
    #[error("requested clip length is zero")]
    ZeroLength,
}

/// Plans a clip ending at `end` that lasts `requested`, limited to what is buffered.
///
/// * The length is the smallest of the request, `max_length`, and what the buffer holds.
/// * `end` is clamped to the newest buffered instant.
/// * If the buffer is shorter than asked, the clip starts at the oldest buffered instant
///   rather than failing, so a save always produces something when anything exists.
pub fn plan_clip(
    buffered: Option<(MediaTime, MediaTime)>,
    end: MediaTime,
    requested: Duration,
    max_length: Duration,
) -> Result<ClipPlan, ClipError> {
    let (oldest, newest) = buffered.ok_or(ClipError::EmptyBuffer)?;
    if newest <= oldest {
        return Err(ClipError::EmptyBuffer);
    }
    let length = requested.min(max_length);
    if length.is_zero() {
        return Err(ClipError::ZeroLength);
    }
    let end = end.clamp(oldest, newest);
    let start = (end - length).max(oldest);
    if end <= start {
        return Err(ClipError::EmptyBuffer);
    }
    Ok(ClipPlan { start, end })
}

/// Orders the packets of one clip for writing: stream 0 is video, streams 1.. are audio
/// tracks in the order given.
///
/// The clip runs from the first video packet (a keyframe) to the end of the last one. Audio
/// outside that span is dropped, so every track starts and stops with the picture. Packets
/// are sorted by presentation time, video first on ties, which is the order a muxer wants
/// to interleave them in. With no video there is no clip, and the result is empty.
#[must_use]
pub fn interleave<'a>(
    video: &[&'a EncodedPacket],
    audio: &[Vec<&'a EncodedPacket>],
) -> Vec<(usize, &'a EncodedPacket)> {
    let (Some(first), Some(last)) = (video.first(), video.last()) else {
        return Vec::new();
    };
    let (start, end) = (first.pts, last.end());
    let mut ordered: Vec<(usize, &EncodedPacket)> = video.iter().map(|&p| (0, p)).collect();
    for (index, track) in audio.iter().enumerate() {
        ordered.extend(
            track
                .iter()
                .filter(|p| p.pts >= start && p.pts < end)
                .map(|&p| (index + 1, p)),
        );
    }
    ordered.sort_by_key(|&(stream, p)| (p.pts, stream));
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: u64) -> MediaTime {
        MediaTime::ZERO + Duration::from_secs(secs)
    }

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn normal_case() {
        let p = plan_clip(Some((t(0), t(100))), t(100), S(30), S(120)).expect("plan");
        assert_eq!((p.start, p.end), (t(70), t(100)));
    }

    #[test]
    fn capped_by_user_max() {
        let p = plan_clip(Some((t(0), t(100))), t(100), S(90), S(60)).expect("plan");
        assert_eq!(p.length(), S(60));
    }

    #[test]
    fn short_buffer_gives_what_exists() {
        let p = plan_clip(Some((t(90), t(100))), t(100), S(30), S(120)).expect("plan");
        assert_eq!((p.start, p.end), (t(90), t(100)));
    }

    #[test]
    fn end_clamped_to_newest() {
        let p = plan_clip(Some((t(0), t(100))), t(150), S(30), S(120)).expect("plan");
        assert_eq!((p.start, p.end), (t(70), t(100)));
    }

    #[test]
    fn errors() {
        assert_eq!(
            plan_clip(None, t(0), S(30), S(60)),
            Err(ClipError::EmptyBuffer)
        );
        assert_eq!(
            plan_clip(Some((t(5), t(5))), t(5), S(30), S(60)),
            Err(ClipError::EmptyBuffer)
        );
        assert_eq!(
            plan_clip(Some((t(0), t(10))), t(10), Duration::ZERO, S(60)),
            Err(ClipError::ZeroLength)
        );
    }

    fn packet(pts_ms: i64, duration_ms: u64) -> EncodedPacket {
        EncodedPacket {
            pts: MediaTime::from_nanos(pts_ms * 1_000_000),
            dts: MediaTime::from_nanos(pts_ms * 1_000_000),
            duration: Duration::from_millis(duration_ms),
            keyframe: true,
            data: bytes::Bytes::new(),
        }
    }

    #[test]
    fn interleave_clips_audio_to_the_video_span_and_sorts() {
        let video = [packet(100, 50), packet(150, 50)];
        let desktop = [
            packet(80, 20),
            packet(100, 20),
            packet(190, 20),
            packet(200, 20),
        ];
        let mic = [packet(120, 20)];
        let order = interleave(
            &video.iter().collect::<Vec<_>>(),
            &[desktop.iter().collect(), mic.iter().collect()],
        );
        let summary: Vec<(usize, i64)> = order
            .iter()
            .map(|(s, p)| (*s, p.pts.as_nanos() / 1_000_000))
            .collect();
        assert_eq!(summary, [(0, 100), (1, 100), (2, 120), (0, 150), (1, 190)]);
    }

    #[test]
    fn interleave_without_video_is_empty() {
        let audio = [packet(0, 20)];
        assert_eq!(interleave(&[], &[audio.iter().collect()]), Vec::new());
    }
}
