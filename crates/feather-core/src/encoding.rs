// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Which encoder records a session: the graphics card's or the processor's.
//!
//! The graphics card's encoder is a separate block on the chip, so a game barely notices
//! it. Encoding on the processor takes time the game would otherwise have, so it is the
//! fallback: for PCs whose graphics have no encoder, for a graphics encoder that keeps
//! failing, or for someone who picks it on purpose. On the processor, sessions are held to
//! 720p, 60 fps and 10 Mbps, which keeps the cost bearable on the weak machines that end up
//! there.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::geometry::fit_within;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderChoice {
    /// The graphics card when it has an encoder that works, otherwise the processor.
    #[default]
    Automatic,
    Gpu,
    Cpu,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Hardware,
    Processor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessorReason {
    Chosen,
    NoHardware,
    HardwareFailed,
}

pub const STRIKES: usize = 3;
/// How close together those failures have to be. Failures further apart are bad luck (a
/// driver update, a game that crashed the driver once), not an encoder that can't cope.
pub const STRIKE_WINDOW: Duration = Duration::from_mins(10);

pub const PROCESSOR_MAX_SIDES: (u32, u32) = (1280, 720);
pub const PROCESSOR_MAX_FPS: u32 = 60;
pub const PROCESSOR_MAX_BITRATE_BPS: u32 = 10_000_000;

#[derive(Clone, Debug)]
pub struct EncoderPicker {
    choice: EncoderChoice,
    hardware: Option<bool>,
    failures: VecDeque<Instant>,
    /// The graphics encoder failed too often; the processor takes over until the setting
    /// changes or Feather restarts.
    gave_up: bool,
}

impl EncoderPicker {
    #[must_use]
    pub fn new(choice: EncoderChoice) -> Self {
        Self {
            choice,
            hardware: None,
            failures: VecDeque::new(),
            gave_up: false,
        }
    }

    #[must_use]
    pub fn choice(&self) -> EncoderChoice {
        self.choice
    }

    /// Applies a new setting. Changing it gives the graphics card a fresh start. Returns
    /// whether the engine for the next session changed.
    pub fn set_choice(&mut self, choice: EncoderChoice) -> bool {
        if choice == self.choice {
            return false;
        }
        let before = self.engine();
        self.choice = choice;
        self.failures.clear();
        self.gave_up = false;
        before != self.engine()
    }

    /// Records whether this PC has a hardware encoder. Returns whether the engine for the
    /// next session changed (a driver was installed or removed).
    pub fn set_hardware(&mut self, available: bool) -> bool {
        let before = self.engine();
        self.hardware = Some(available);
        before != self.engine()
    }

    #[must_use]
    pub fn hardware(&self) -> Option<bool> {
        self.hardware
    }

    #[must_use]
    pub fn engine(&self) -> Engine {
        if self.processor_reason().is_some() {
            Engine::Processor
        } else {
            Engine::Hardware
        }
    }

    /// Why the next session goes to the processor, or `None` when it uses the graphics card.
    #[must_use]
    pub fn processor_reason(&self) -> Option<ProcessorReason> {
        match self.choice {
            EncoderChoice::Cpu => Some(ProcessorReason::Chosen),
            EncoderChoice::Automatic if self.hardware == Some(false) => {
                Some(ProcessorReason::NoHardware)
            }
            EncoderChoice::Automatic if self.gave_up => Some(ProcessorReason::HardwareFailed),
            EncoderChoice::Automatic | EncoderChoice::Gpu => None,
        }
    }

    /// Counts a failure of the graphics encoder at `now`. Returns `true` when this one moves
    /// recording to the processor; that happens once, and only on the automatic setting.
    pub fn hardware_failed(&mut self, now: Instant) -> bool {
        if self.choice != EncoderChoice::Automatic || self.gave_up {
            return false;
        }
        while self
            .failures
            .front()
            .is_some_and(|&at| now.saturating_duration_since(at) > STRIKE_WINDOW)
        {
            self.failures.pop_front();
        }
        self.failures.push_back(now);
        if self.failures.len() >= STRIKES {
            self.failures.clear();
            self.gave_up = true;
            return true;
        }
        false
    }
}

/// The frame size encoded on the processor for a `width` by `height` capture: the same
/// shape, shrunk to fit 1280x720 (or 720x1280 for a tall window), never enlarged.
#[must_use]
pub fn processor_size(width: u32, height: u32) -> (u32, u32) {
    fit_within(width, height, PROCESSOR_MAX_SIDES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_uses_the_graphics_card_until_told_otherwise() {
        let mut picker = EncoderPicker::new(EncoderChoice::Automatic);
        assert_eq!(picker.engine(), Engine::Hardware);
        assert!(!picker.set_hardware(true));
        assert_eq!(picker.engine(), Engine::Hardware);
        assert!(picker.set_hardware(false));
        assert_eq!(picker.processor_reason(), Some(ProcessorReason::NoHardware));
        assert!(picker.set_hardware(true));
        assert_eq!(picker.engine(), Engine::Hardware);
    }

    #[test]
    fn three_failures_close_together_move_to_the_processor_once() {
        let start = Instant::now();
        let mut picker = EncoderPicker::new(EncoderChoice::Automatic);
        picker.set_hardware(true);
        assert!(!picker.hardware_failed(start));
        assert!(!picker.hardware_failed(start + Duration::from_mins(1)));
        assert!(picker.hardware_failed(start + Duration::from_mins(2)));
        assert_eq!(
            picker.processor_reason(),
            Some(ProcessorReason::HardwareFailed)
        );
        assert!(!picker.hardware_failed(start + Duration::from_secs(130)));
    }

    #[test]
    fn failures_far_apart_are_forgiven() {
        let start = Instant::now();
        let mut picker = EncoderPicker::new(EncoderChoice::Automatic);
        let later = |minutes: u64| start + Duration::from_secs(minutes * 60);
        assert!(!picker.hardware_failed(start));
        assert!(!picker.hardware_failed(later(8)));
        // The first is older than the window by now, so this is only the second.
        assert!(!picker.hardware_failed(later(12)));
        assert_eq!(picker.engine(), Engine::Hardware);
        assert!(picker.hardware_failed(later(15)));
    }

    #[test]
    fn explicit_choices_are_respected() {
        let now = Instant::now();
        let mut gpu = EncoderPicker::new(EncoderChoice::Gpu);
        gpu.set_hardware(false);
        assert_eq!(gpu.engine(), Engine::Hardware);
        for _ in 0..5 {
            assert!(!gpu.hardware_failed(now));
        }
        assert_eq!(gpu.engine(), Engine::Hardware);

        let cpu = EncoderPicker::new(EncoderChoice::Cpu);
        assert_eq!(cpu.processor_reason(), Some(ProcessorReason::Chosen));
    }

    #[test]
    fn changing_the_setting_gives_the_graphics_card_another_chance() {
        let now = Instant::now();
        let mut picker = EncoderPicker::new(EncoderChoice::Automatic);
        for _ in 0..STRIKES {
            picker.hardware_failed(now);
        }
        assert_eq!(picker.engine(), Engine::Processor);
        assert!(picker.set_choice(EncoderChoice::Gpu));
        // Back on automatic the graphics card starts with a clean record, so the engine
        // is the same as with Graphics card and nothing needs restarting.
        assert!(!picker.set_choice(EncoderChoice::Automatic));
        assert_eq!(picker.engine(), Engine::Hardware);
    }

    #[test]
    fn processor_frames_shrink_to_720p_keeping_their_shape() {
        assert_eq!(processor_size(1920, 1080), (1280, 720));
        assert_eq!(processor_size(2560, 1440), (1280, 720));
        assert_eq!(processor_size(3440, 1440), (1280, 534));
        assert_eq!(processor_size(1600, 1200), (960, 720));
        assert_eq!(processor_size(1080, 1920), (720, 1280));
        assert_eq!(processor_size(1024, 575), (1024, 574));
        assert_eq!(processor_size(1024, 767), (960, 720));
        assert_eq!(processor_size(0, 0), (2, 2));
    }
}
