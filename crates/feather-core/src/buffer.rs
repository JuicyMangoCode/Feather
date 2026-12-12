// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Where the rolling buffer lives: memory or disk, chosen by size.
//!
//! The choice is made by what the buffer will weigh, not by a fixed length: the video
//! bitrate times the length, with headroom. A buffer that fits
//! the memory ceiling stays in memory; a bigger one goes to disk, where the ceiling only
//! bounds what is waiting to be written. The user can force either. Disk falls back to
//! memory when the clips drive is too full to hold the buffer and the reserve.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::disk;
use crate::ring::RingLimits;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BufferStorage {
    /// Memory when the buffer fits the memory ceiling, disk when it does not.
    #[default]
    Automatic,
    Memory,
    Disk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    Memory,
    Disk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BufferReason {
    Fits,
    TooBig,
    Chosen,
    /// Disk was wanted but the clips drive cannot hold the buffer and the reserve.
    DriveTooFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferPlan {
    pub storage: Storage,
    pub reason: BufferReason,
    pub length: Duration,
    pub expected_bytes: u64,
    pub limits: RingLimits,
    /// In memory, the length the ceiling holds when that is shorter than configured.
    pub memory_holds: Option<Duration>,
}

const HEADROOM_PERCENT: u64 = 10;
/// Disk ceiling relative to the estimate: generous, since the length is what normally
/// evicts; the ceiling only stops a runaway bitrate from filling the drive.
const DISK_CEILING_FACTOR: u64 = 2;

#[must_use]
pub fn expected_video_bytes(config: &Config, length: Duration) -> u64 {
    let per_second = u64::from(config.bitrate_mbps) * 1_000_000 / 8;
    let raw = u128::from(per_second) * length.as_millis() / 1000;
    let with_headroom = raw * u128::from(100 + HEADROOM_PERCENT) / 100;
    u64::try_from(with_headroom).unwrap_or(u64::MAX)
}

/// How much video `bytes` of buffer hold at the configured bitrate (with headroom).
fn length_held(config: &Config, bytes: u64) -> Duration {
    let per_second = expected_video_bytes(config, Duration::from_secs(1)).max(1);
    Duration::from_millis(
        u64::try_from(u128::from(bytes) * 1000 / u128::from(per_second)).unwrap_or(u64::MAX),
    )
}

/// Decides where the buffer for `config` lives. `disk_free` is the clips drive's free
/// space, when known.
#[must_use]
pub fn plan(config: &Config, disk_free: Option<u64>) -> BufferPlan {
    let length = config.buffer_duration();
    let expected = expected_video_bytes(config, length);
    let memory = config.buffer_memory_bytes() as u64;
    let (wanted, reason) = match config.buffer_storage {
        BufferStorage::Automatic if expected <= memory => (Storage::Memory, BufferReason::Fits),
        BufferStorage::Automatic => (Storage::Disk, BufferReason::TooBig),
        BufferStorage::Memory => (Storage::Memory, BufferReason::Chosen),
        BufferStorage::Disk => (Storage::Disk, BufferReason::Chosen),
    };
    // Only video goes to disk (audio is small and stays in memory); it must fit next to
    // the reserve.
    let drive_full = wanted == Storage::Disk
        && disk_free.is_some_and(|free| disk::check_save(free, expected).is_err());
    let (storage, reason) = if drive_full {
        (Storage::Memory, BufferReason::DriveTooFull)
    } else {
        (wanted, reason)
    };
    let memory_ceiling = usize::try_from(memory).unwrap_or(usize::MAX);
    match storage {
        Storage::Memory => BufferPlan {
            storage,
            reason,
            length,
            expected_bytes: expected,
            limits: RingLimits::memory(length, memory_ceiling),
            memory_holds: (expected > memory).then(|| length_held(config, memory).min(length)),
        },
        Storage::Disk => BufferPlan {
            storage,
            reason,
            length,
            expected_bytes: expected,
            limits: RingLimits {
                max_duration: length,
                max_bytes: memory_ceiling,
                max_spilled_bytes: usize::try_from(expected.saturating_mul(DISK_CEILING_FACTOR))
                    .unwrap_or(usize::MAX),
            },
            memory_holds: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(seconds: u32, storage: BufferStorage) -> Config {
        Config {
            buffer_seconds: seconds,
            clip_seconds: seconds.min(30),
            buffer_storage: storage,
            ..Config::default()
        }
    }

    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn automatic_chooses_by_size_not_by_time() {
        // 15 Mbps with 10% headroom is about 2.06 MB/s: 1 GiB holds a bit over 8 minutes.
        let short = plan(&config(120, BufferStorage::Automatic), Some(100 * GB));
        assert_eq!(
            (short.storage, short.reason),
            (Storage::Memory, BufferReason::Fits)
        );
        assert_eq!(short.memory_holds, None);
        let long = plan(&config(1800, BufferStorage::Automatic), Some(100 * GB));
        assert_eq!(
            (long.storage, long.reason),
            (Storage::Disk, BufferReason::TooBig)
        );
        assert_eq!(long.limits.max_duration, Duration::from_mins(30));
        assert_eq!(
            long.limits.max_spilled_bytes as u64,
            long.expected_bytes * DISK_CEILING_FACTOR
        );

        let mut low = config(600, BufferStorage::Automatic);
        low.bitrate_mbps = 6;
        assert_eq!(plan(&low, None).storage, Storage::Memory);
    }

    #[test]
    fn forced_memory_says_how_much_fits() {
        let forced = plan(&config(1800, BufferStorage::Memory), Some(100 * GB));
        assert_eq!(
            (forced.storage, forced.reason),
            (Storage::Memory, BufferReason::Chosen)
        );
        let holds = forced.memory_holds.expect("shortened");
        assert!((500..540).contains(&holds.as_secs()), "holds {holds:?}");
    }

    #[test]
    fn disk_falls_back_when_the_drive_is_too_full() {
        let full = plan(&config(1800, BufferStorage::Disk), Some(3 * GB));
        assert_eq!(
            (full.storage, full.reason),
            (Storage::Memory, BufferReason::DriveTooFull)
        );
        assert!(full.memory_holds.is_some());
        let roomy = plan(&config(1800, BufferStorage::Disk), Some(20 * GB));
        assert_eq!(
            (roomy.storage, roomy.reason),
            (Storage::Disk, BufferReason::Chosen)
        );
        assert_eq!(
            plan(&config(1800, BufferStorage::Disk), None).storage,
            Storage::Disk
        );
    }

    #[test]
    fn expected_size_includes_headroom() {
        let c = config(100, BufferStorage::Automatic);
        assert_eq!(
            expected_video_bytes(&c, Duration::from_secs(100)),
            206_250_000
        );
    }
}
