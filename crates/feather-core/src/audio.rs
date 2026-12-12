// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Platform-free audio plumbing: sample conversion, resampling and keeping a continuous
//! timeline when the capture device goes quiet.
//!
//! Windows loopback capture delivers nothing at all while nothing is playing, and devices
//! can disappear and come back (headphones unplugged). A clip still needs one continuous
//! audio track that lines up with the video, so [`Timeline`] decides, from capture
//! timestamps, where each packet belongs and how much silence fills each gap.

use std::time::Duration;

use crate::time::MediaTime;

pub const TRACK_RATE: u32 = 48_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    I32,
}

impl SampleFormat {
    #[must_use]
    pub fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::F32 | Self::I32 => 4,
        }
    }
}

/// Converts interleaved little-endian samples to interleaved `i16` with `out_channels`
/// channels.
///
/// Down-mixing to stereo keeps the front left and right channels; down-mixing to mono
/// averages every input channel; up-mixing mono to stereo duplicates it. A trailing partial
/// frame is ignored.
#[must_use]
pub fn to_i16(
    data: &[u8],
    format: SampleFormat,
    in_channels: usize,
    out_channels: usize,
) -> Vec<i16> {
    let in_channels = in_channels.max(1);
    let frame_bytes = format.bytes() * in_channels;
    let frames = data.len() / frame_bytes;
    let mut out = Vec::with_capacity(frames * out_channels);
    let mut frame = vec![0_i16; in_channels];
    for raw in data.chunks_exact(frame_bytes) {
        for (slot, sample) in frame.iter_mut().zip(raw.chunks_exact(format.bytes())) {
            *slot = decode(format, sample);
        }
        match (in_channels, out_channels) {
            (_, 1) => {
                let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                out.push(clamp_i16(sum / i32::try_from(in_channels).unwrap_or(1)));
            }
            (1, 2) => out.extend_from_slice(&[frame[0], frame[0]]),
            (_, 2) => out.extend_from_slice(&frame[..2]),
            (n, m) => out.extend((0..m).map(|c| frame[c.min(n - 1)])),
        }
    }
    out
}

fn decode(format: SampleFormat, bytes: &[u8]) -> i16 {
    match format {
        SampleFormat::I16 => i16::from_le_bytes([bytes[0], bytes[1]]),
        SampleFormat::I32 => {
            let value = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            clamp_i16(value >> 16)
        }
        SampleFormat::F32 => {
            let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            float_to_i16(value)
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to the i16 range first"
)]
fn float_to_i16(value: f32) -> i16 {
    let scaled = (value * 32_767.0).round();
    if scaled.is_nan() {
        0
    } else {
        scaled.clamp(-32_768.0, 32_767.0) as i16
    }
}

fn clamp_i16(value: i32) -> i16 {
    i16::try_from(value.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).unwrap_or_default()
}

/// Streaming linear-interpolation resampler for interleaved `i16`.
///
/// Only used when a device refuses to deliver [`TRACK_RATE`] directly, which Windows can
/// usually do itself at higher quality. Linear interpolation is fine for 44.1 kHz to
/// 48 kHz; it is not a high-end converter.
#[derive(Clone, Debug)]
pub struct Resampler {
    from: u32,
    to: u32,
    channels: usize,
    position: f64,
    previous: Option<Vec<i16>>,
}

impl Resampler {
    #[must_use]
    pub fn new(from: u32, to: u32, channels: usize) -> Self {
        Self {
            from: from.max(1),
            to: to.max(1),
            channels: channels.max(1),
            position: 0.0,
            previous: None,
        }
    }

    /// Resamples one block. Output length follows the rate ratio, carrying the fraction
    /// over to the next call, so long runs do not drift.
    #[must_use]
    pub fn process(&mut self, input: &[i16]) -> Vec<i16> {
        if self.from == self.to {
            return input.to_vec();
        }
        let ch = self.channels;
        let mut frames: Vec<&[i16]> = Vec::with_capacity(input.len() / ch + 1);
        let carried = self.previous.take();
        if let Some(previous) = &carried {
            frames.push(previous);
        }
        frames.extend(input.chunks_exact(ch));
        if frames.len() < 2 {
            self.previous = frames.last().map(|f| f.to_vec());
            return Vec::new();
        }
        let step = f64::from(self.from) / f64::from(self.to);
        let mut out = Vec::new();
        #[expect(
            clippy::cast_precision_loss,
            reason = "a block is far below 2^52 frames"
        )]
        let last = (frames.len() - 1) as f64;
        while self.position < last {
            let index = self.position.floor();
            let fraction = self.position - index;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "index is a small non-negative frame number"
            )]
            let index = index as usize;
            for (&a, &b) in frames[index].iter().zip(frames[index + 1]) {
                let (a, b) = (f64::from(a), f64::from(b));
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "interpolates between two i16 values"
                )]
                out.push((a + (b - a) * fraction).round() as i16);
            }
            self.position += step;
        }
        self.position -= last;
        self.previous = frames.last().map(|f| f.to_vec());
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    /// Silent frames to emit before the packet (the device was quiet or absent).
    pub silence: u64,
    /// Frames to discard from the front of the packet (they overlap what was written).
    pub skip: u64,
}

/// Keeps one audio track continuous on the shared media clock.
///
/// The track is a count of frames written since `origin`. A packet that starts later than
/// that count implies a gap, filled with silence; one that starts earlier overlaps and is
/// trimmed. Differences under [`Timeline::TOLERANCE`] are treated as clock jitter and the
/// packet is appended as is, which avoids clicks from constant tiny corrections.
#[derive(Clone, Debug)]
pub struct Timeline {
    rate: u32,
    origin: MediaTime,
    written: u64,
}

impl Timeline {
    pub const TOLERANCE: Duration = Duration::from_millis(15);
    /// How far behind real time silence is generated while no packets arrive, so a late
    /// packet still finds its place instead of being trimmed as overlap.
    pub const LATENCY: Duration = Duration::from_millis(150);
    /// The longest gap filled with real silence. A longer one (the PC slept with a game
    /// open) is jumped over instead: the timeline moves on, and nothing is encoded for it.
    pub const LONGEST_PAD: Duration = Duration::from_secs(10);

    #[must_use]
    pub fn too_long_to_pad(&self, frames: u64) -> bool {
        self.frames_to_duration(frames) > Self::LONGEST_PAD
    }

    #[must_use]
    pub fn new(rate: u32, origin: MediaTime) -> Self {
        Self {
            rate: rate.max(1),
            origin,
            written: 0,
        }
    }

    #[must_use]
    pub fn next_time(&self) -> MediaTime {
        self.origin + self.frames_to_duration(self.written)
    }

    #[must_use]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Decides where a packet of `frames` frames captured at `at` goes, and advances the
    /// track as if the caller then wrote `silence` frames and `frames - skip` frames.
    pub fn place(&mut self, at: MediaTime, frames: u64) -> Placement {
        let expected = self.next_time();
        let placement = if at > expected + Self::TOLERANCE {
            Placement {
                silence: self.duration_to_frames(at.saturating_since(expected)),
                skip: 0,
            }
        } else if at + Self::TOLERANCE < expected {
            Placement {
                silence: 0,
                skip: self
                    .duration_to_frames(expected.saturating_since(at))
                    .min(frames),
            }
        } else {
            Placement {
                silence: 0,
                skip: 0,
            }
        };
        self.written += placement.silence + (frames - placement.skip);
        placement
    }

    /// Silent frames needed to bring the track up to `now - LATENCY` while nothing is being
    /// captured. The track is advanced by that amount.
    pub fn catch_up(&mut self, now: MediaTime) -> u64 {
        let target = now - Self::LATENCY;
        let expected = self.next_time();
        if target <= expected {
            return 0;
        }
        let frames = self.duration_to_frames(target.saturating_since(expected));
        self.written += frames;
        frames
    }

    fn frames_to_duration(&self, frames: u64) -> Duration {
        let nanos = u128::from(frames) * 1_000_000_000 / u128::from(self.rate);
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    fn duration_to_frames(&self, duration: Duration) -> u64 {
        let frames = duration.as_nanos() * u128::from(self.rate) / 1_000_000_000;
        u64::try_from(frames).unwrap_or(u64::MAX)
    }
}

/// Timestamps for packets from a source that reports no capture time (process loopback).
///
/// Packets from one source are contiguous, so each one continues where the previous one
/// ended. That chain is re-anchored to arrival time (the packet ends when it was read) when
/// it falls behind by more than [`ArrivalStamps::GAP`], meaning the source paused, or runs
/// more than [`ArrivalStamps::LEAD`] ahead of the clock, meaning the device clock is fast.
/// The lead lets a burst of packets read in one go keep their order and spacing.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArrivalStamps {
    next: Option<MediaTime>,
}

impl ArrivalStamps {
    /// A shortfall this large means the source was paused, not that packets were late.
    pub const GAP: Duration = Duration::from_millis(15);
    pub const LEAD: Duration = Duration::from_millis(50);

    pub fn stamp(&mut self, now: MediaTime, length: Duration) -> MediaTime {
        let by_arrival = now - length;
        let at = match self.next {
            Some(next) if next + Self::GAP >= by_arrival && next <= now + Self::LEAD => next,
            _ => by_arrival,
        };
        self.next = Some(at + length);
        at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrival_stamps_chain_packets_read_together() {
        let ms = Duration::from_millis;
        let mut stamps = ArrivalStamps::default();
        let now = MediaTime::from_nanos(1_000_000_000);
        // Three 10 ms packets read in the same drain stay in order, 10 ms apart.
        let first = stamps.stamp(now, ms(10));
        assert_eq!(first, now - ms(10));
        assert_eq!(stamps.stamp(now, ms(10)), now);
        assert_eq!(stamps.stamp(now, ms(10)), now + ms(10));
    }

    #[test]
    fn arrival_stamps_resync_when_far_ahead() {
        let ms = Duration::from_millis;
        let mut stamps = ArrivalStamps::default();
        let now = MediaTime::from_nanos(1_000_000_000);
        for _ in 0..7 {
            stamps.stamp(now, ms(10));
        }
        assert_eq!(stamps.stamp(now, ms(10)), now - ms(10));
    }

    #[test]
    fn arrival_stamps_follow_a_gap() {
        let ms = Duration::from_millis;
        let mut stamps = ArrivalStamps::default();
        let start = MediaTime::from_nanos(1_000_000_000);
        stamps.stamp(start, ms(10));
        // 500 ms of silence, then a packet: it goes where it arrived, not right after.
        let later = start + ms(500);
        assert_eq!(stamps.stamp(later, ms(10)), later - ms(10));
        assert_eq!(stamps.stamp(later + ms(10), ms(10)), later);
    }

    fn ms(value: i64) -> MediaTime {
        MediaTime::from_nanos(value * 1_000_000)
    }

    #[test]
    fn converts_float_stereo_to_i16() {
        let data: Vec<u8> = [1.0_f32, -1.0, 0.5, 2.0]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(
            to_i16(&data, SampleFormat::F32, 2, 2),
            [32_767, -32_767, 16_384, 32_767]
        );
    }

    #[test]
    fn downmixes_surround_to_stereo_and_mono() {
        let frame: Vec<u8> = [100_i16, 200, 300, 400, 500, 600]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        assert_eq!(to_i16(&frame, SampleFormat::I16, 6, 2), [100, 200]);
        assert_eq!(to_i16(&frame, SampleFormat::I16, 6, 1), [350]);
        let mono: Vec<u8> = 7_i16.to_le_bytes().to_vec();
        assert_eq!(to_i16(&mono, SampleFormat::I16, 1, 2), [7, 7]);
    }

    #[test]
    fn i32_keeps_the_top_bits_and_partial_frames_are_dropped() {
        let mut data: Vec<u8> = (i32::MAX).to_le_bytes().to_vec();
        data.extend_from_slice(&[1, 2]);
        assert_eq!(to_i16(&data, SampleFormat::I32, 1, 1), [32_767]);
    }

    #[test]
    fn resampler_keeps_the_rate_ratio_over_many_blocks() {
        let mut resampler = Resampler::new(44_100, 48_000, 2);
        let block = vec![1000_i16; 441 * 2];
        let produced: usize = (0..1000).map(|_| resampler.process(&block).len() / 2).sum();
        // 441,000 input frames at 44.1 kHz is 10 s, which is 480,000 frames at 48 kHz.
        assert!((479_998..=480_000).contains(&produced), "{produced}");
    }

    #[test]
    fn resampler_passes_through_equal_rates() {
        let mut resampler = Resampler::new(48_000, 48_000, 1);
        assert_eq!(resampler.process(&[1, 2, 3]), [1, 2, 3]);
    }

    #[test]
    fn contiguous_packets_are_appended() {
        let mut t = Timeline::new(48_000, ms(0));
        assert_eq!(
            t.place(ms(0), 480),
            Placement {
                silence: 0,
                skip: 0
            }
        );
        assert_eq!(
            t.place(ms(13), 480),
            Placement {
                silence: 0,
                skip: 0
            }
        );
        assert_eq!(t.written(), 960);
    }

    #[test]
    fn gaps_become_silence_and_overlaps_are_trimmed() {
        let mut t = Timeline::new(48_000, ms(0));
        let _ = t.place(ms(0), 480);
        assert_eq!(
            t.place(ms(1010), 480),
            Placement {
                silence: 48_000,
                skip: 0
            }
        );
        assert_eq!(t.next_time(), ms(1020));
        // A packet that starts 100 ms in the past overlaps by 100 ms.
        assert_eq!(
            t.place(ms(920), 9600),
            Placement {
                silence: 0,
                skip: 4800
            }
        );
        assert_eq!(t.next_time(), ms(1120));
    }

    #[test]
    fn catch_up_fills_silence_behind_real_time() {
        let mut t = Timeline::new(48_000, ms(0));
        assert_eq!(t.catch_up(ms(100)), 0);
        assert_eq!(t.catch_up(ms(1150)), 48_000);
        assert_eq!(t.next_time(), ms(1000));
        assert_eq!(
            t.place(ms(1000), 480),
            Placement {
                silence: 0,
                skip: 0
            }
        );
    }

    proptest::proptest! {
        #[test]
        fn track_time_never_runs_backwards(packets in proptest::collection::vec((0_i64..5_000, 1_u64..4_800), 1..60)) {
            let mut t = Timeline::new(48_000, ms(0));
            let mut last = t.next_time();
            for (at, frames) in packets {
                let p = t.place(ms(at), frames);
                proptest::prop_assert!(p.skip <= frames);
                proptest::prop_assert!(t.next_time() >= last);
                last = t.next_time();
            }
        }
    }

    #[test]
    fn a_night_asleep_is_not_padded_with_silence() {
        let start = MediaTime::from_hns(0);
        let mut timeline = Timeline::new(48_000, start);
        let short = timeline.catch_up(start + Duration::from_secs(3));
        assert!(!timeline.too_long_to_pad(short));
        let night = timeline.catch_up(start + Duration::from_hours(8));
        assert!(timeline.too_long_to_pad(night));
        // The timeline has moved on either way, so audio stays lined up with video.
        assert!(timeline.next_time() > start + Duration::from_secs(8 * 3600 - 1));
    }
}
