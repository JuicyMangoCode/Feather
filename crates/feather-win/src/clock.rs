// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The recorder's clock.
//!
//! Everything is stamped from `QueryPerformanceCounter`, which is also the timebase Windows
//! Graphics Capture uses for `SystemRelativeTime`, so capture timestamps and our own
//! timestamps are directly comparable.

use feather_core::MediaTime;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::error::{Context, Result};

#[derive(Clone, Copy, Debug)]
pub struct Clock {
    frequency: i64,
}

impl Clock {
    pub fn new() -> Result<Self> {
        let mut frequency = 0;
        // SAFETY: `frequency` is a valid, writable i64 for the duration of the call.
        unsafe { QueryPerformanceFrequency(&raw mut frequency) }
            .context("QueryPerformanceFrequency")?;
        Ok(Self { frequency })
    }

    #[must_use]
    pub fn now(&self) -> MediaTime {
        let mut ticks = 0;
        // SAFETY: `ticks` is a valid, writable i64 for the duration of the call.
        let read = unsafe { QueryPerformanceCounter(&raw mut ticks) };
        debug_assert!(read.is_ok(), "QueryPerformanceCounter failed");
        MediaTime::from_nanos(ticks_to_nanos(ticks, self.frequency))
    }
}

fn ticks_to_nanos(ticks: i64, frequency: i64) -> i64 {
    if frequency <= 0 {
        return 0;
    }
    let nanos = i128::from(ticks) * 1_000_000_000 / i128::from(frequency);
    i64::try_from(nanos).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::ticks_to_nanos;

    #[test]
    fn converts_without_overflow() {
        assert_eq!(ticks_to_nanos(10_000_000, 10_000_000), 1_000_000_000);
        assert_eq!(ticks_to_nanos(3, 3_000_000_000), 1);
        let year = 365 * 24 * 3600 * 10_000_000_i64;
        assert_eq!(ticks_to_nanos(year, 10_000_000), year * 100);
        assert_eq!(ticks_to_nanos(5, 0), 0);
    }
}
