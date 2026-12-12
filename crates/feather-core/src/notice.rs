// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Keeping notifications from repeating.
//!
//! Pressing the save key five times while nothing can be saved should explain why once,
//! not stack five identical notifications. The sound still plays every time, so each press
//! is still acknowledged.

use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct RepeatFilter {
    quiet_for: Duration,
    last: Option<(String, Instant)>,
}

impl RepeatFilter {
    /// A filter that holds back a repeat for `quiet_for` after the message last went out.
    #[must_use]
    pub fn new(quiet_for: Duration) -> Self {
        Self {
            quiet_for,
            last: None,
        }
    }

    /// Whether `message` should be shown at `now`. A different message always is, and
    /// resets the window.
    pub fn allow(&mut self, message: &str, now: Instant) -> bool {
        if let Some((last, at)) = &self.last
            && last == message
            && now.saturating_duration_since(*at) < self.quiet_for
        {
            return false;
        }
        self.last = Some((message.to_owned(), now));
        true
    }

    /// Forgets the last message, so the next one shows whatever it is (for example after a
    /// clip saved successfully).
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_back_repeats_within_the_window() {
        let start = Instant::now();
        let mut filter = RepeatFilter::new(Duration::from_secs(30));
        assert!(filter.allow("nothing recorded", start));
        assert!(!filter.allow("nothing recorded", start + Duration::from_secs(2)));
        assert!(!filter.allow("nothing recorded", start + Duration::from_secs(29)));
        // The window counts from when it was last shown, not from the last press.
        assert!(filter.allow("nothing recorded", start + Duration::from_secs(30)));
    }

    #[test]
    fn a_different_message_always_shows() {
        let start = Instant::now();
        let mut filter = RepeatFilter::new(Duration::from_secs(30));
        assert!(filter.allow("nothing recorded", start));
        assert!(filter.allow("drive full", start + Duration::from_secs(1)));
        assert!(filter.allow("nothing recorded", start + Duration::from_secs(2)));
    }

    #[test]
    fn reset_lets_the_same_message_through() {
        let start = Instant::now();
        let mut filter = RepeatFilter::new(Duration::from_secs(30));
        assert!(filter.allow("busy", start));
        filter.reset();
        assert!(filter.allow("busy", start + Duration::from_secs(1)));
    }
}
