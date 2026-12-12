// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Keeping the clips drive from filling up.
//!
//! Recording lives in memory, so a full disk never has to stop it. Only saving is
//! refused, and only when writing the clip would leave the drive with too little room:
//! Windows and other programs misbehave badly on a full system drive, and a clip written
//! into the last few megabytes risks failing halfway anyway.

use std::fmt;
use std::time::Duration;

use crate::Config;

pub const RESERVE_BYTES: u64 = 2 * GIB;

const GIB: u64 = 1024 * 1024 * 1024;

/// Room a save needs: the clip itself, plus whichever is larger of the fixed reserve and
/// the clip again (so big clips keep proportionally more headroom).
#[must_use]
pub fn needed_for(clip_bytes: u64) -> u64 {
    clip_bytes.saturating_add(RESERVE_BYTES.max(clip_bytes))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shortage {
    pub free: u64,
    pub needed: u64,
}

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the clips drive is nearly full: {} free, and saving this clip safely needs {}",
            format_bytes(self.free),
            format_bytes(self.needed)
        )
    }
}

/// Whether a clip of `clip_bytes` may be written to a drive with `free` bytes available.
pub fn check_save(free: u64, clip_bytes: u64) -> Result<(), Shortage> {
    let needed = needed_for(clip_bytes);
    if free >= needed {
        Ok(())
    } else {
        Err(Shortage { free, needed })
    }
}

/// Roughly how many bytes a second of recording with `config` takes: the video and audio
/// bitrates. Hardware encoders stay close to the target on average.
#[must_use]
pub fn bytes_per_second(config: &Config) -> u64 {
    let audio_tracks = u64::from(config.desktop_audio) + u64::from(config.microphone);
    let bits_per_second = u64::from(config.bitrate_mbps) * 1_000_000
        + audio_tracks * u64::from(config.audio_bitrate_kbps) * 1_000;
    bits_per_second / 8
}

/// Roughly how big a clip with `config` is: video and audio bitrates over the clip length.
#[must_use]
pub fn typical_clip_bytes(config: &Config) -> u64 {
    bytes_per_second(config) * u64::from(config.clip_seconds)
}

/// A long recording only starts with room for this much of it on top of the reserve, so
/// one never starts just to stop again a minute later.
pub const RECORDING_HEADROOM: Duration = Duration::from_mins(10);

pub fn check_recording_start(free: u64, config: &Config) -> Result<(), Shortage> {
    check_save(
        free,
        bytes_per_second(config) * RECORDING_HEADROOM.as_secs(),
    )
}

/// Whether a long recording in progress has to stop: the drive is down to the reserve.
#[must_use]
pub fn recording_must_stop(free: u64) -> bool {
    free <= RESERVE_BYTES
}

/// Whether the drive is low enough that a typical clip would be refused.
#[must_use]
pub fn is_low(free: u64, config: &Config) -> bool {
    check_save(free, typical_clip_bytes(config)).is_err()
}

/// `812 MB`, `3.4 GB`, `1.2 TB`, counted the way Windows Explorer counts them: a GB is
/// 1024³ bytes, so the numbers match what Explorer shows for the same drive or file.
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const UNITS: [(&str, u64); 4] = [
        ("TB", KB * KB * KB * KB),
        ("GB", KB * KB * KB),
        ("MB", KB * KB),
        ("KB", KB),
    ];
    for (unit, size) in UNITS {
        if bytes >= size {
            #[expect(
                clippy::cast_precision_loss,
                reason = "one decimal place of a display value"
            )]
            let value = bytes as f64 / size as f64;
            return if value >= 100.0 || size <= KB * KB {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
    }
    if bytes == 1 {
        "1 byte".into()
    } else {
        format!("{bytes} bytes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_needs_ten_minutes_on_top_of_the_reserve() {
        let config = Config::default();
        let ten_minutes = bytes_per_second(&config) * 600;
        assert!(check_recording_start(RESERVE_BYTES + ten_minutes, &config).is_ok());
        assert!(check_recording_start(RESERVE_BYTES + ten_minutes - 1, &config).is_err());
        assert!(recording_must_stop(RESERVE_BYTES));
        assert!(!recording_must_stop(RESERVE_BYTES + 1));
    }

    const MB: u64 = 1_000_000;

    #[test]
    fn small_clips_keep_the_fixed_reserve() {
        let clip = 60 * MB;
        assert_eq!(needed_for(clip), clip + RESERVE_BYTES);
        assert!(check_save(clip + RESERVE_BYTES, clip).is_ok());
        assert_eq!(
            check_save(clip + RESERVE_BYTES - 1, clip),
            Err(Shortage {
                free: clip + RESERVE_BYTES - 1,
                needed: clip + RESERVE_BYTES
            })
        );
    }

    #[test]
    fn big_clips_keep_their_own_size_free() {
        let clip = 5 * GIB;
        assert_eq!(needed_for(clip), 2 * clip);
        assert!(check_save(10 * GIB, clip).is_ok());
        assert!(check_save(10 * GIB - 1, clip).is_err());
    }

    #[test]
    fn never_overflows() {
        assert_eq!(needed_for(u64::MAX), u64::MAX);
        assert!(check_save(u64::MAX, u64::MAX).is_ok());
    }

    #[test]
    fn typical_clip_counts_video_and_each_audio_track() {
        let mut config = Config {
            bitrate_mbps: 15,
            clip_seconds: 30,
            audio_bitrate_kbps: 160,
            desktop_audio: true,
            microphone: true,
            ..Config::default()
        };
        assert_eq!(typical_clip_bytes(&config), (15_000_000 + 320_000) / 8 * 30);
        config.microphone = false;
        config.desktop_audio = false;
        assert_eq!(typical_clip_bytes(&config), 15_000_000 / 8 * 30);
    }

    #[test]
    fn low_means_a_typical_clip_would_be_refused() {
        let config = Config::default();
        let needed = needed_for(typical_clip_bytes(&config));
        assert!(is_low(needed - 1, &config));
        assert!(!is_low(needed, &config));
    }

    #[test]
    fn sizes_read_like_explorer() {
        assert_eq!(format_bytes(1), "1 byte");
        assert_eq!(format_bytes(512), "512 bytes");
        assert_eq!(format_bytes(1_500), "1 KB");
        assert_eq!(format_bytes(540 * 1024 * 1024), "540 MB");
        assert_eq!(format_bytes(1_288_490_189), "1.2 GB");
        // Explorer shows a drive with 859 billion bytes free as "800 GB free".
        assert_eq!(format_bytes(800 * GIB), "800 GB");
        assert_eq!(format_bytes(1_319_413_953_331), "1.2 TB");
    }

    #[test]
    fn shortage_message_names_both_sizes() {
        let text = Shortage {
            free: 3 * GIB / 2,
            needed: 2 * GIB + GIB / 5,
        }
        .to_string();
        assert!(text.contains("1.5 GB free"), "{text}");
        assert!(text.contains("needs 2.2 GB"), "{text}");
    }
}
