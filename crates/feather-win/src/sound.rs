// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Playing the save and refuse sounds.
//!
//! `PlaySound` with `SND_MEMORY | SND_ASYNC` plays straight from our buffer on a thread
//! Windows owns and returns at once, so the hotkey path never waits on audio. The catch is
//! that Windows keeps reading the buffer while it plays, so the buffers live in [`Player`]
//! and every way of replacing or dropping them first stops whatever is playing.

use feather_core::feedback::{Cue, scale_wav, tone};
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FLAGS, SND_MEMORY, SND_NODEFAULT};
use windows::core::PCWSTR;

#[derive(Debug)]
pub struct Player {
    saved: Vec<u8>,
    refused: Vec<u8>,
    started: Vec<u8>,
    stopped: Vec<u8>,
    bookmarked: Vec<u8>,
    screenshot: Vec<u8>,
    enabled: bool,
}

impl Player {
    /// Builds the sounds. A custom file that cannot be used falls back to the built-in tone
    /// and the reason is returned alongside, for the caller to report.
    #[must_use]
    pub fn new(enabled: bool, volume: u8, custom: Option<&[u8]>) -> (Self, Option<String>) {
        let (saved, problem) = match custom.map(|file| scale_wav(file, volume)) {
            None => (tone(Cue::Saved, volume), None),
            Some(Ok(wav)) => (wav, None),
            Some(Err(error)) => (tone(Cue::Saved, volume), Some(error.to_string())),
        };
        let player = Self {
            saved,
            refused: tone(Cue::Refused, volume),
            started: tone(Cue::RecordingStarted, volume),
            stopped: tone(Cue::RecordingStopped, volume),
            bookmarked: tone(Cue::Bookmarked, volume),
            screenshot: tone(Cue::Screenshot, volume),
            enabled,
        };
        (player, problem)
    }

    /// Plays `cue`, cutting off any sound still playing. Does nothing when sounds are off.
    pub fn play(&self, cue: Cue) {
        if !self.enabled {
            return;
        }
        let wav = match cue {
            Cue::Saved => &self.saved,
            Cue::Refused => &self.refused,
            Cue::RecordingStarted => &self.started,
            Cue::RecordingStopped => &self.stopped,
            Cue::Bookmarked => &self.bookmarked,
            Cue::Screenshot => &self.screenshot,
        };
        let flags: SND_FLAGS = SND_MEMORY | SND_ASYNC | SND_NODEFAULT;
        // SAFETY: with SND_MEMORY the "name" is a pointer to a complete WAV image. The
        // buffer belongs to `self`, which stops playback before it is replaced or freed
        // (`stop` in `Drop`), so Windows never reads it after it is gone.
        let played = unsafe { PlaySoundW(PCWSTR(wav.as_ptr().cast()), None, flags) };
        if !played.as_bool() {
            tracing::debug!(?cue, "PlaySound declined (no output device?)");
        }
    }
}

/// Stops any sound this process is playing, waiting until Windows lets go of its buffer.
fn stop() {
    // SAFETY: a null sound stops playback; no buffer is involved.
    let _ = unsafe { PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0)) };
}

impl Drop for Player {
    fn drop(&mut self) {
        stop();
    }
}
