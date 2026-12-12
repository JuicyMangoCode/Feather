// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The settings file: every option, its default, and the checks a loaded file must pass.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::buffer::BufferStorage;
use crate::encoding::EncoderChoice;
use crate::hotkey::{Hotkey, HotkeyError};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    #[default]
    H264,
    Hevc,
}

/// Complete recorder configuration. Every field has a default, so an empty file is valid.
#[expect(
    clippy::struct_excessive_bools,
    reason = "a flat settings file: each switch is independent and maps to one TOML key"
)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub output_dir: Option<PathBuf>,
    pub games: Vec<String>,
    /// Also record games recognised by where they are installed (Steam, Epic and other
    /// store library folders).
    pub auto_detect: bool,
    pub never_record: Vec<String>,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// The largest picture recorded: `source` (the game's own size), `1440p`, `1080p`,
    /// `720p` or `480p`. Bigger games are scaled down to it; smaller ones are left alone.
    pub resolution: Resolution,
    pub codec: Codec,
    /// What encodes: `automatic` (the graphics card, or the processor where it can't),
    /// `gpu` or `cpu`.
    pub encoder: EncoderChoice,
    pub buffer_seconds: u32,
    pub clip_seconds: u32,
    pub buffer_memory_mb: u32,
    pub buffer_storage: BufferStorage,
    pub keyframe_interval_seconds: u32,
    pub clip_hotkey: String,
    pub record_hotkey: String,
    /// Hotkey that bookmarks the moment (a key of its own), or empty for none.
    pub bookmark_hotkey: String,
    /// Hotkey that saves a picture of the game (a key of its own), or empty for none.
    pub screenshot_hotkey: String,
    pub auto_record: bool,
    pub capture_cursor: bool,
    /// Record everything the PC plays (the default output device) as an audio track.
    pub desktop_audio: bool,
    pub microphone: bool,
    pub audio_bitrate_kbps: u32,
    /// Play a short sound when a clip is saved, and a different one when it is not.
    pub save_sound: bool,
    pub sound_volume: u32,
    /// A 16-bit PCM `.wav` file to play instead of the built-in "saved" sound.
    pub custom_sound: Option<PathBuf>,
    /// Show a small notice over the game when a clip, bookmark or screenshot is taken.
    pub game_notices: bool,
    /// Also put each screenshot on the clipboard, ready to paste.
    pub screenshot_clipboard: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output_dir: None,
            // Games from the stores are found on their own; this list is for the rest.
            games: Vec::new(),
            auto_detect: true,
            never_record: Vec::new(),
            fps: 60,
            bitrate_mbps: 15,
            resolution: Resolution::Source,
            // Plays everywhere; HEVC is smaller but not every player or app can show it.
            codec: Codec::H264,
            encoder: EncoderChoice::Automatic,
            // As long as a clip: a longer buffer would hold footage no clip can reach.
            buffer_seconds: 30,
            clip_seconds: 30,
            buffer_memory_mb: 1024,
            buffer_storage: BufferStorage::Automatic,
            keyframe_interval_seconds: 1,
            clip_hotkey: "F8".into(),
            record_hotkey: "F9".into(),
            bookmark_hotkey: "F10".into(),
            screenshot_hotkey: "F12".into(),
            auto_record: false,
            capture_cursor: false,
            desktop_audio: true,
            // Off until asked for: clips get shared, and a voice in them should be a choice.
            microphone: false,
            audio_bitrate_kbps: 160,
            save_sound: true,
            sound_volume: 60,
            custom_sound: None,
            game_notices: true,
            screenshot_clipboard: true,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid config file: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("`{field}` must be between {min} and {max}, got {value}")]
    OutOfRange {
        field: &'static str,
        min: u32,
        max: u32,
        value: u32,
    },
    #[error("`clip_seconds` ({clip}) cannot exceed `buffer_seconds` ({buffer})")]
    ClipLongerThanBuffer { clip: u32, buffer: u32 },
    #[error("`audio_bitrate_kbps` must be 96, 128, 160 or 192, got {0}")]
    AudioBitrate(u32),
    #[error("hotkey `{key}`: {reason}")]
    Hotkey { key: String, reason: HotkeyError },
    #[error("the clip and record hotkeys must be different keys (both are {0})")]
    SameHotkeys(String),
    #[error("the bookmark hotkey needs a key of its own ({0} already saves or records)")]
    BookmarkHotkeyTaken(String),
    #[error("the screenshot hotkey needs a key of its own ({0} is already used)")]
    ScreenshotHotkeyTaken(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    #[default]
    #[serde(rename = "source")]
    Source,
    #[serde(rename = "1440p")]
    P1440,
    #[serde(rename = "1080p")]
    P1080,
    #[serde(rename = "720p")]
    P720,
    #[serde(rename = "480p")]
    P480,
}

impl Resolution {
    /// The box a picture has to fit, as (long side, short side); `None` for no limit.
    #[must_use]
    pub fn limit(self) -> Option<(u32, u32)> {
        match self {
            Self::Source => None,
            Self::P1440 => Some((2560, 1440)),
            Self::P1080 => Some((1920, 1080)),
            Self::P720 => Some((1280, 720)),
            Self::P480 => Some((854, 480)),
        }
    }
}

pub const AUDIO_BITRATES_KBPS: [u32; 4] = [96, 128, 160, 192];

impl Config {
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let mut config: Self = toml::from_str(text)?;
        config.settle_bookmark_hotkey();
        config.settle_screenshot_hotkey();
        config.validate()?;
        Ok(config)
    }

    /// A config from before bookmarks may already use the default bookmark key for
    /// something else; the bookmark key is then off rather than the file refused.
    fn settle_bookmark_hotkey(&mut self) {
        let (Ok(Some(bookmark)), Ok(clip), Ok(record)) =
            (self.bookmark_key(), self.clip_key(), self.record_key())
        else {
            return;
        };
        if bookmark == clip || bookmark == record {
            self.bookmark_hotkey.clear();
        }
    }

    fn settle_screenshot_hotkey(&mut self) {
        let Ok(Some(screenshot)) = self.screenshot_key() else {
            return;
        };
        let others = [
            self.clip_key().ok(),
            self.record_key().ok(),
            self.bookmark_key().ok().flatten(),
        ];
        if others.contains(&Some(screenshot)) {
            self.screenshot_hotkey.clear();
        }
    }

    #[must_use]
    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let check = |field, value, min, max| {
            if (min..=max).contains(&value) {
                Ok(())
            } else {
                Err(ConfigError::OutOfRange {
                    field,
                    min,
                    max,
                    value,
                })
            }
        };
        check("fps", self.fps, 1, 240)?;
        check("bitrate_mbps", self.bitrate_mbps, 1, 200)?;
        check("buffer_seconds", self.buffer_seconds, 5, 3600)?;
        check("clip_seconds", self.clip_seconds, 1, 3600)?;
        check("buffer_memory_mb", self.buffer_memory_mb, 64, 16_384)?;
        check("sound_volume", self.sound_volume, 0, 100)?;
        check(
            "keyframe_interval_seconds",
            self.keyframe_interval_seconds,
            1,
            10,
        )?;
        if self.clip_seconds > self.buffer_seconds {
            return Err(ConfigError::ClipLongerThanBuffer {
                clip: self.clip_seconds,
                buffer: self.buffer_seconds,
            });
        }
        if !AUDIO_BITRATES_KBPS.contains(&self.audio_bitrate_kbps) {
            return Err(ConfigError::AudioBitrate(self.audio_bitrate_kbps));
        }
        let clip = self.clip_key()?;
        let record = self.record_key()?;
        if record == clip {
            return Err(ConfigError::SameHotkeys(clip.to_string()));
        }
        if let Some(bookmark) = self.bookmark_key()?
            && (bookmark == clip || bookmark == record)
        {
            return Err(ConfigError::BookmarkHotkeyTaken(bookmark.to_string()));
        }
        if let Some(screenshot) = self.screenshot_key()?
            && (screenshot == clip
                || screenshot == record
                || self.bookmark_key()? == Some(screenshot))
        {
            return Err(ConfigError::ScreenshotHotkeyTaken(screenshot.to_string()));
        }
        Ok(())
    }

    pub fn clip_key(&self) -> Result<Hotkey, ConfigError> {
        read_key(&self.clip_hotkey)
    }

    pub fn record_key(&self) -> Result<Hotkey, ConfigError> {
        read_key(&self.record_hotkey)
    }

    pub fn bookmark_key(&self) -> Result<Option<Hotkey>, ConfigError> {
        if self.bookmark_hotkey.trim().is_empty() {
            Ok(None)
        } else {
            read_key(&self.bookmark_hotkey).map(Some)
        }
    }

    pub fn screenshot_key(&self) -> Result<Option<Hotkey>, ConfigError> {
        if self.screenshot_hotkey.trim().is_empty() {
            Ok(None)
        } else {
            read_key(&self.screenshot_hotkey).map(Some)
        }
    }

    #[must_use]
    pub fn buffer_duration(&self) -> Duration {
        Duration::from_secs(self.buffer_seconds.into())
    }

    #[must_use]
    pub fn clip_duration(&self) -> Duration {
        Duration::from_secs(self.clip_seconds.into())
    }

    #[must_use]
    pub fn buffer_memory_bytes(&self) -> usize {
        usize::try_from(u64::from(self.buffer_memory_mb) * 1024 * 1024).unwrap_or(usize::MAX)
    }

    #[must_use]
    pub fn is_game(&self, exe_name: &str) -> bool {
        self.games.iter().any(|g| matches_exe(g, exe_name))
    }

    #[must_use]
    pub fn is_never(&self, exe_name: &str) -> bool {
        self.never_record.iter().any(|g| matches_exe(g, exe_name))
    }

    /// Adds `exe_name` to the games list (and takes it off the never list).
    pub fn add_game(&mut self, exe_name: &str) {
        self.never_record.retain(|g| !matches_exe(g, exe_name));
        if !self.is_game(exe_name) {
            self.games.push(exe_name.to_owned());
        }
    }

    /// Adds `exe_name` to the never list (and takes it off the games list).
    pub fn never(&mut self, exe_name: &str) {
        self.games.retain(|g| !matches_exe(g, exe_name));
        if !self.is_never(exe_name) {
            self.never_record.push(exe_name.to_owned());
        }
    }
}

fn read_key(text: &str) -> Result<Hotkey, ConfigError> {
    text.parse().map_err(|reason| ConfigError::Hotkey {
        key: text.to_owned(),
        reason,
    })
}

fn matches_exe(pattern: &str, exe_name: &str) -> bool {
    if pattern.eq_ignore_ascii_case(exe_name) {
        return true;
    }
    let normalize = |s: &str| {
        let lower = s.to_ascii_lowercase();
        match lower.strip_prefix("fivem_b") {
            Some(rest) => {
                let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                format!("fivem{tail}")
            }
            None => lower,
        }
    };
    normalize(pattern) == normalize(exe_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_key_must_differ_from_clip_key() {
        let mut config = Config::default();
        assert_eq!(config.record_key().expect("F9").to_string(), "F9");
        config.record_hotkey = "f8".into();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::SameHotkeys(_))
        ));
        config.record_hotkey = "Shift+F8".into();
        assert!(config.validate().is_ok(), "same key, other modifiers");
        config.record_hotkey = "F25".into();
        assert!(matches!(config.validate(), Err(ConfigError::Hotkey { .. })));
    }

    #[test]
    fn bookmark_key_is_its_own_or_off() {
        let mut config = Config::default();
        assert_eq!(
            config.bookmark_key().expect("F10").map(|k| k.to_string()),
            Some("F10".into())
        );
        config.bookmark_hotkey = "f9".into();
        assert!(matches!(
            config.validate(),
            Err(ConfigError::BookmarkHotkeyTaken(key)) if key == "F9"
        ));
        config.bookmark_hotkey = String::new();
        assert_eq!(config.bookmark_key().expect("off"), None);
        assert!(config.validate().is_ok());
        config.bookmark_hotkey = "F30".into();
        assert!(matches!(config.validate(), Err(ConfigError::Hotkey { .. })));
        config.bookmark_hotkey = "Mouse 4".into();
        assert!(config.validate().is_ok());

        let old = Config::from_toml("clip_hotkey = \"F10\"").expect("loads");
        assert_eq!(old.bookmark_hotkey, "");
        let fresh = Config::from_toml("").expect("loads");
        assert_eq!(fresh.bookmark_hotkey, "F10");
    }

    #[test]
    fn adding_and_never_move_a_name_between_lists() {
        let mut config = Config::default();
        config.add_game("Hades.exe");
        config.add_game("hades.exe");
        assert_eq!(
            config
                .games
                .iter()
                .filter(|g| g.eq_ignore_ascii_case("hades.exe"))
                .count(),
            1
        );
        config.never("HADES.EXE");
        assert!(!config.is_game("Hades.exe"));
        assert!(config.is_never("hades.exe"));
        config.add_game("Hades.exe");
        assert!(config.is_game("Hades.exe") && !config.is_never("Hades.exe"));
    }

    #[test]
    fn audio_defaults_and_validation() {
        let config = Config::default();
        assert!(config.desktop_audio, "game sound is wanted in clips");
        assert!(!config.microphone, "a voice in clips is opted into");
        assert_eq!(config.audio_bitrate_kbps, 160);
        let old = Config::from_toml("fps = 60\n").expect("old config");
        assert!(old.desktop_audio);
        assert!(matches!(
            Config::from_toml("audio_bitrate_kbps = 100\n"),
            Err(ConfigError::AudioBitrate(100))
        ));
    }

    #[test]
    fn empty_file_gives_defaults() {
        let c = Config::from_toml("").expect("valid");
        assert_eq!(c, Config::default());
    }

    #[test]
    fn default_round_trips() {
        let text = Config::default().to_toml();
        assert_eq!(Config::from_toml(&text).expect("valid"), Config::default());
    }

    #[test]
    fn rejects_bad_values() {
        assert!(matches!(
            Config::from_toml("fps = 0"),
            Err(ConfigError::OutOfRange { .. })
        ));
        assert!(matches!(
            Config::from_toml("clip_seconds = 300\nbuffer_seconds = 60"),
            Err(ConfigError::ClipLongerThanBuffer { .. })
        ));
        assert!(matches!(
            Config::from_toml("clip_hotkey = \"F25\""),
            Err(ConfigError::Hotkey { .. })
        ));
        assert!(matches!(
            Config::from_toml("unknown = 1"),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn hotkey_parsing() {
        let c = Config {
            clip_hotkey: "ctrl+f12".into(),
            ..Config::default()
        };
        assert_eq!(c.clip_key().expect("valid").to_string(), "Ctrl+F12");
        let wrong = Config {
            clip_hotkey: "Left Click".into(),
            ..Config::default()
        };
        assert!(wrong.validate().is_err());
    }

    #[test]
    fn new_installs_start_light_and_private() {
        let config = Config::default();
        assert!(
            config.games.is_empty(),
            "store games are found; nobody else's list"
        );
        assert_eq!(config.codec, Codec::H264);
        assert_eq!(config.buffer_seconds, config.clip_seconds);
        assert!(!config.microphone && !config.auto_record && !config.capture_cursor);
    }

    #[test]
    fn fivem_build_names_match() {
        let c = Config {
            games: vec!["FiveM_GTAProcess.exe".into(), "cs2.exe".into()],
            ..Config::default()
        };
        assert!(c.is_game("FiveM_b3751_GTAProcess.exe"));
        assert!(c.is_game("CS2.EXE"));
        assert!(!c.is_game("explorer.exe"));
    }

    #[test]
    fn encoder_setting_reads_its_three_values() {
        for (text, choice) in [
            ("automatic", EncoderChoice::Automatic),
            ("gpu", EncoderChoice::Gpu),
            ("cpu", EncoderChoice::Cpu),
        ] {
            let config = Config::from_toml(&format!("encoder = \"{text}\"")).expect("valid");
            assert_eq!(config.encoder, choice);
        }
        assert_eq!(Config::default().encoder, EncoderChoice::Automatic);
        assert!(Config::from_toml("encoder = \"npu\"").is_err());
    }

    #[test]
    fn resolution_and_screenshot_key_read_and_settle() {
        let config = Config::from_toml("resolution = \"720p\"").expect("valid");
        assert_eq!(config.resolution.limit(), Some((1280, 720)));
        assert_eq!(Config::default().resolution, Resolution::Source);
        assert!(Config::from_toml("resolution = \"8k\"").is_err());
        // An older config that already uses F12 keeps it; the screenshot key is off.
        let old = Config::from_toml("clip_hotkey = \"F12\"").expect("valid");
        assert_eq!(old.screenshot_key().expect("readable"), None);
        let clash = Config {
            screenshot_hotkey: "F8".into(),
            ..Config::default()
        };
        assert!(matches!(
            clash.validate(),
            Err(ConfigError::ScreenshotHotkeyTaken(_))
        ));
    }
}
