// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Media timestamps.
//!
//! All timestamps share one monotonic clock domain (on Windows, `QueryPerformanceCounter`
//! converted to nanoseconds). Spans between timestamps use [`std::time::Duration`].

use std::fmt;
use std::ops::{Add, Sub};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MediaTime(i64);

const NANOS_PER_HNS: i64 = 100;

impl MediaTime {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    #[must_use]
    pub const fn from_hns(hns: i64) -> Self {
        Self(hns.saturating_mul(NANOS_PER_HNS))
    }

    #[must_use]
    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    #[must_use]
    pub const fn as_hns(self) -> i64 {
        self.0 / NANOS_PER_HNS
    }

    /// Returns the span from `earlier` to `self`, or zero if `earlier` is later.
    #[must_use]
    pub fn saturating_since(self, earlier: Self) -> Duration {
        u64::try_from(self.0.saturating_sub(earlier.0)).map_or(Duration::ZERO, Duration::from_nanos)
    }
}

fn span_nanos(span: Duration) -> i64 {
    i64::try_from(span.as_nanos()).unwrap_or(i64::MAX)
}

impl Add<Duration> for MediaTime {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self {
        Self(self.0.saturating_add(span_nanos(rhs)))
    }
}

impl Sub<Duration> for MediaTime {
    type Output = Self;

    fn sub(self, rhs: Duration) -> Self {
        Self(self.0.saturating_sub(span_nanos(rhs)))
    }
}

impl fmt::Display for MediaTime {
    #[expect(clippy::cast_precision_loss, reason = "shown to three decimals only")]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.3}s", self.0 as f64 / 1e9)
    }
}

/// A length the way a person says it: `45 s`, `12 min`, `1 h 05 min`.
#[must_use]
pub fn spoken_length(length: Duration) -> String {
    let total = length.as_secs();
    match total {
        0..60 => format!("{total} s"),
        60..3600 => format!("{} min", total / 60),
        _ => format!("{} h {:02} min", total / 3600, total % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_lengths() {
        assert_eq!(spoken_length(Duration::from_secs(45)), "45 s");
        assert_eq!(spoken_length(Duration::from_mins(1)), "1 min");
        assert_eq!(spoken_length(Duration::from_secs(3599)), "59 min");
        assert_eq!(
            spoken_length(Duration::from_secs(3600 + 5 * 60 + 59)),
            "1 h 05 min"
        );
    }

    #[test]
    fn hns_round_trip() {
        let t = MediaTime::from_hns(166_667);
        assert_eq!(t.as_nanos(), 16_666_700);
        assert_eq!(t.as_hns(), 166_667);
    }

    #[test]
    fn arithmetic_saturates() {
        assert_eq!(
            MediaTime::from_nanos(i64::MAX) + Duration::from_secs(1),
            MediaTime::from_nanos(i64::MAX)
        );
        assert_eq!(
            MediaTime::from_nanos(i64::MIN) - Duration::from_secs(1),
            MediaTime::from_nanos(i64::MIN)
        );
    }

    #[test]
    fn since_never_negative() {
        let a = MediaTime::from_nanos(5);
        let b = MediaTime::from_nanos(10);
        assert_eq!(b.saturating_since(a), Duration::from_nanos(5));
        assert_eq!(a.saturating_since(b), Duration::ZERO);
    }
}
