// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The sounds Feather plays when you press its keys.
//!
//! Both tones are synthesized here: a short rising pair for "saved" and a low double tap
//! for "not saved". They are built as complete WAV files in memory, already at the chosen
//! volume, so the platform layer only has to hand the bytes to Windows.

use std::f32::consts::TAU;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    Saved,
    Refused,
    RecordingStarted,
    RecordingStopped,
    Bookmarked,
    Screenshot,
}

const RATE: u32 = 48_000;

/// One note: frequency, length and the silence before it.
struct Note {
    hz: f32,
    ms: u32,
    gap_ms: u32,
}

fn notes(cue: Cue) -> &'static [Note] {
    match cue {
        Cue::Saved => &[
            Note {
                hz: 660.0,
                ms: 70,
                gap_ms: 0,
            },
            Note {
                hz: 990.0,
                ms: 120,
                gap_ms: 15,
            },
        ],
        Cue::RecordingStarted => &[
            Note {
                hz: 523.0,
                ms: 60,
                gap_ms: 0,
            },
            Note {
                hz: 659.0,
                ms: 60,
                gap_ms: 10,
            },
            Note {
                hz: 784.0,
                ms: 110,
                gap_ms: 10,
            },
        ],
        Cue::RecordingStopped => &[
            Note {
                hz: 784.0,
                ms: 60,
                gap_ms: 0,
            },
            Note {
                hz: 659.0,
                ms: 60,
                gap_ms: 10,
            },
            Note {
                hz: 523.0,
                ms: 110,
                gap_ms: 10,
            },
        ],
        // High and quick, falling: unlike the rising "saved", and short enough to press
        // mid-fight without it getting in the way.
        Cue::Bookmarked => &[
            Note {
                hz: 1568.0,
                ms: 60,
                gap_ms: 0,
            },
            Note {
                hz: 1175.0,
                ms: 100,
                gap_ms: 15,
            },
        ],
        Cue::Screenshot => &[
            Note {
                hz: 1319.0,
                ms: 60,
                gap_ms: 0,
            },
            Note {
                hz: 1319.0,
                ms: 60,
                gap_ms: 40,
            },
        ],
        Cue::Refused => &[
            Note {
                hz: 300.0,
                ms: 90,
                gap_ms: 0,
            },
            Note {
                hz: 300.0,
                ms: 90,
                gap_ms: 45,
            },
        ],
    }
}

/// Loudness for a volume of 0 to 100. Squared, because hearing is roughly logarithmic and a
/// linear slider would bunch all the audible change into its bottom fifth.
fn gain(volume: u8) -> f32 {
    let v = f32::from(volume.min(100)) / 100.0;
    v * v
}

/// The built-in sound for `cue` as a 48 kHz mono 16-bit WAV file at `volume` (0 to 100).
#[must_use]
pub fn tone(cue: Cue, volume: u8) -> Vec<u8> {
    // Peak below full scale: these play over a game and should never clip.
    let peak = 0.45 * gain(volume);
    let mut samples: Vec<i16> = Vec::new();
    for note in notes(cue) {
        samples.extend(std::iter::repeat_n(0, frames(note.gap_ms)));
        let count = frames(note.ms);
        #[expect(clippy::cast_precision_loss, reason = "sample counts are tiny")]
        for i in 0..count {
            let t = i as f32 / RATE as f32;
            let left = (count - i) as f32 / RATE as f32;
            // 5 ms attack and a 40 ms fade at the end keep the edges from clicking.
            let envelope = (t / 0.005).min(1.0) * (left / 0.040).min(1.0);
            let wave = (TAU * note.hz * t).sin() + 0.25 * (TAU * 2.0 * note.hz * t).sin();
            samples.push(to_i16(wave / 1.25 * envelope * peak));
        }
    }
    wav(1, RATE, &samples)
}

fn frames(ms: u32) -> usize {
    (RATE * ms / 1000) as usize
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to the i16 range first"
)]
fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WavError {
    NotWav,
    Unsupported { format: u16, bits: u16 },
    TooLong,
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotWav => f.write_str("not a WAV file"),
            Self::Unsupported { format, bits } => write!(
                f,
                "only 16-bit PCM WAV files are supported (this one is format {format}, {bits}-bit)"
            ),
            Self::TooLong => write!(f, "longer than {MAX_CUSTOM_SECONDS} seconds"),
        }
    }
}

impl std::error::Error for WavError {}

pub const MAX_CUSTOM_SECONDS: u32 = 5;

pub fn scale_wav(file: &[u8], volume: u8) -> Result<Vec<u8>, WavError> {
    if file.len() < 12 || &file[0..4] != b"RIFF" || &file[8..12] != b"WAVE" {
        return Err(WavError::NotWav);
    }
    let mut format: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<&[u8]> = None;
    let mut at = 12;
    while at + 8 <= file.len() {
        let id = &file[at..at + 4];
        let size = u32::from_le_bytes([file[at + 4], file[at + 5], file[at + 6], file[at + 7]]);
        let body_start = at + 8;
        let body_end = body_start.saturating_add(size as usize).min(file.len());
        let body = &file[body_start..body_end];
        match id {
            b"fmt " if body.len() >= 16 => {
                let tag = u16::from_le_bytes([body[0], body[1]]);
                let channels = u16::from_le_bytes([body[2], body[3]]);
                let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                let bits = u16::from_le_bytes([body[14], body[15]]);
                format = Some((tag, channels, rate, bits));
            }
            b"data" => data = Some(body),
            _ => {}
        }
        at = body_end + (size as usize & 1);
    }
    let (tag, channels, rate, bits) = format.ok_or(WavError::NotWav)?;
    let data = data.ok_or(WavError::NotWav)?;
    // 1 = PCM; 0xFFFE = extensible, accepted when the samples are 16-bit integers.
    if !(tag == 1 || tag == 0xFFFE) || bits != 16 || channels == 0 || rate == 0 {
        return Err(WavError::Unsupported { format: tag, bits });
    }
    let frame_bytes = usize::from(channels) * 2;
    if data.len() / frame_bytes > (rate * MAX_CUSTOM_SECONDS) as usize {
        return Err(WavError::TooLong);
    }
    let g = gain(volume);
    let samples: Vec<i16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| scale_sample(i16::from_le_bytes(pair), g))
        .collect();
    Ok(wav(channels, rate, &samples))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a gain of at most 1 keeps the result in range; clamped anyway"
)]
fn scale_sample(sample: i16, gain: f32) -> i16 {
    (f32::from(sample) * gain)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

fn wav(channels: u16, rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = u32::try_from(samples.len() * 2).unwrap_or(u32::MAX);
    let block = channels * 2;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
    out.extend_from_slice(&block.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
            .collect()
    }

    #[test]
    fn tones_are_short_valid_wavs() {
        for cue in [
            Cue::Saved,
            Cue::Refused,
            Cue::RecordingStarted,
            Cue::RecordingStopped,
            Cue::Bookmarked,
            Cue::Screenshot,
        ] {
            let wav = tone(cue, 100);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..16], b"WAVEfmt ");
            let frames = u32::try_from(samples(&wav).len()).expect("short");
            let seconds = f64::from(frames) / f64::from(RATE);
            assert!((0.15..0.3).contains(&seconds), "{cue:?} lasts {seconds} s");
        }
    }

    #[test]
    fn full_volume_never_clips_and_edges_are_quiet() {
        let s = samples(&tone(Cue::Saved, 100));
        let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 10_000 && peak < 16_000, "peak {peak}");
        assert!(s[0].unsigned_abs() < 200 && s[s.len() - 1].unsigned_abs() < 200);
    }

    #[test]
    fn volume_scales_and_zero_is_silent() {
        let loud = samples(&tone(Cue::Refused, 100));
        let soft = samples(&tone(Cue::Refused, 50));
        let peak = |s: &[i16]| s.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
        let ratio = f64::from(peak(&soft)) / f64::from(peak(&loud));
        assert!((0.23..0.27).contains(&ratio), "ratio {ratio}");
        assert!(samples(&tone(Cue::Refused, 0)).iter().all(|&v| v == 0));
    }

    #[test]
    fn custom_wav_round_trips_and_scales() {
        let original = wav(2, 44_100, &[1000, -1000, 32_000, -32_000]);
        let same = scale_wav(&original, 100).expect("valid");
        assert_eq!(samples(&same), [1000, -1000, 32_000, -32_000]);
        let half = scale_wav(&original, 50).expect("valid");
        assert_eq!(samples(&half)[0], 250);
        assert_eq!(&half[22..24], &2u16.to_le_bytes(), "channels kept");
    }

    #[test]
    fn custom_wav_skips_extra_chunks() {
        let plain = wav(1, 48_000, &[500, 600]);
        let mut with_list = plain[..36].to_vec();
        with_list.extend_from_slice(b"LIST");
        with_list.extend_from_slice(&3u32.to_le_bytes());
        with_list.extend_from_slice(b"abc\0");
        with_list.extend_from_slice(&plain[36..]);
        assert_eq!(
            samples(&scale_wav(&with_list, 100).expect("valid")),
            [500, 600]
        );
    }

    #[test]
    fn custom_wav_rejections() {
        assert_eq!(scale_wav(b"ID3 not a wav", 100), Err(WavError::NotWav));
        let mut float = wav(1, 48_000, &[0, 0]);
        float[20] = 3;
        float[34] = 32;
        assert_eq!(
            scale_wav(&float, 100),
            Err(WavError::Unsupported {
                format: 3,
                bits: 32
            })
        );
        let long = wav(1, 8_000, &vec![0; 8_000 * 6]);
        assert_eq!(scale_wav(&long, 100), Err(WavError::TooLong));
    }
}
