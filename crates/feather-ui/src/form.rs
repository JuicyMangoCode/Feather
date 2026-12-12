// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! What the window shows, as plain data: settings form fields, sizes and ages. Kept free of
//! UI types so it can be tested anywhere.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use feather_core::autostart::StartWithWindows;
use feather_core::buffer::{BufferReason, BufferStorage, Storage};
use feather_core::config::Resolution;
use feather_core::control::{BufferInfo, RecorderState, RecordingInfo, Status};
use feather_core::detect::Reason;
use feather_core::encoding::{EncoderChoice, ProcessorReason};
use feather_core::time::spoken_length;
use feather_core::{Codec, Config, config::AUDIO_BITRATES_KBPS, disk};

pub(crate) const CODECS: [&str; 2] = ["H.264", "HEVC"];

#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the settings tick boxes one to one"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SettingsForm {
    // Numbers are typed text, checked on Apply: the window uses plain number fields because
    // Slint's spin boxes change value whenever the mouse wheel passes over them.
    pub(crate) fps: String,
    pub(crate) bitrate_mbps: String,
    pub(crate) codec: String,
    pub(crate) encoder: String,
    pub(crate) clip_seconds: String,
    pub(crate) buffer_seconds: String,
    pub(crate) buffer_memory_mb: String,
    pub(crate) buffer_storage: String,
    pub(crate) hotkey: String,
    pub(crate) record_hotkey: String,
    pub(crate) bookmark_hotkey: String,
    pub(crate) screenshot_hotkey: String,
    pub(crate) resolution: String,
    pub(crate) auto_record: bool,
    pub(crate) desktop_audio: bool,
    pub(crate) microphone: bool,
    pub(crate) save_sound: bool,
    pub(crate) game_notices: bool,
    pub(crate) screenshot_clipboard: bool,
    pub(crate) sound_volume: String,
    pub(crate) custom_sound: String,
    pub(crate) audio_bitrate_kbps: String,
    pub(crate) capture_cursor: bool,
    pub(crate) games: String,
    pub(crate) auto_detect: bool,
    pub(crate) never_record: String,
    pub(crate) clips_folder: String,
}

impl SettingsForm {
    pub(crate) fn from_config(config: &Config) -> Self {
        Self {
            fps: config.fps.to_string(),
            bitrate_mbps: config.bitrate_mbps.to_string(),
            codec: codec_label(config.codec).to_owned(),
            encoder: encoder_label(config.encoder).to_owned(),
            clip_seconds: config.clip_seconds.to_string(),
            buffer_seconds: config.buffer_seconds.to_string(),
            buffer_memory_mb: config.buffer_memory_mb.to_string(),
            buffer_storage: storage_label(config.buffer_storage).to_owned(),
            hotkey: spelled(&config.clip_hotkey),
            record_hotkey: spelled(&config.record_hotkey),
            bookmark_hotkey: if config.bookmark_hotkey.trim().is_empty() {
                NO_KEY.to_owned()
            } else {
                spelled(&config.bookmark_hotkey)
            },
            screenshot_hotkey: if config.screenshot_hotkey.trim().is_empty() {
                NO_KEY.to_owned()
            } else {
                spelled(&config.screenshot_hotkey)
            },
            resolution: resolution_label(config.resolution).to_owned(),
            auto_record: config.auto_record,
            desktop_audio: config.desktop_audio,
            microphone: config.microphone,
            save_sound: config.save_sound,
            game_notices: config.game_notices,
            screenshot_clipboard: config.screenshot_clipboard,
            sound_volume: config.sound_volume.to_string(),
            custom_sound: config
                .custom_sound
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            audio_bitrate_kbps: config.audio_bitrate_kbps.to_string(),
            capture_cursor: config.capture_cursor,
            games: config.games.join("\n"),
            auto_detect: config.auto_detect,
            never_record: config.never_record.join("\n"),
            clips_folder: config
                .output_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        }
    }

    /// The config this form describes, starting from `base` so settings the form does not
    /// show are kept. Validated; the error is fit to show the user.
    pub(crate) fn to_config(&self, base: &Config) -> Result<Config, String> {
        let codec = match self.codec.as_str() {
            "H.264" => Codec::H264,
            "HEVC" => Codec::Hevc,
            other => return Err(format!("unknown codec {other}")),
        };
        let audio_bitrate_kbps: u32 = self
            .audio_bitrate_kbps
            .parse()
            .map_err(|_| format!("unknown audio bitrate {}", self.audio_bitrate_kbps))?;
        let games = lines(&self.games);
        // With store games found automatically an empty list is normal; without, Feather
        // would have nothing it could ever record.
        if games.is_empty() && !self.auto_detect {
            return Err(String::from(
                "with finding games switched off, list at least one game to record",
            ));
        }
        let folder = self.clips_folder.trim();
        let config = Config {
            fps: number("Frames per second", &self.fps)?,
            bitrate_mbps: number("Bitrate", &self.bitrate_mbps)?,
            codec,
            encoder: ENCODERS
                .iter()
                .find(|(_, label)| *label == self.encoder)
                .map(|(choice, _)| *choice)
                .ok_or_else(|| format!("unknown encoder {}", self.encoder))?,
            clip_seconds: number("Clip length", &self.clip_seconds)?,
            buffer_seconds: number("Buffer length", &self.buffer_seconds)?,
            buffer_memory_mb: number("Memory limit", &self.buffer_memory_mb)?,
            buffer_storage: STORAGES
                .iter()
                .find(|(_, label)| *label == self.buffer_storage)
                .map(|(storage, _)| *storage)
                .ok_or_else(|| format!("unknown buffer storage {}", self.buffer_storage))?,
            clip_hotkey: self.hotkey.clone(),
            record_hotkey: self.record_hotkey.clone(),
            bookmark_hotkey: if self.bookmark_hotkey == NO_KEY {
                String::new()
            } else {
                self.bookmark_hotkey.clone()
            },
            screenshot_hotkey: if self.screenshot_hotkey == NO_KEY {
                String::new()
            } else {
                self.screenshot_hotkey.clone()
            },
            resolution: RESOLUTIONS
                .iter()
                .find(|(_, label)| *label == self.resolution)
                .map(|(resolution, _)| *resolution)
                .ok_or_else(|| format!("unknown resolution {}", self.resolution))?,
            auto_record: self.auto_record,
            desktop_audio: self.desktop_audio,
            microphone: self.microphone,
            save_sound: self.save_sound,
            game_notices: self.game_notices,
            screenshot_clipboard: self.screenshot_clipboard,
            sound_volume: number("Volume", &self.sound_volume)?,
            custom_sound: {
                // Quotes come along when a path is copied from Explorer ("Copy as path").
                let path = self.custom_sound.trim().trim_matches('"');
                (!path.is_empty()).then(|| PathBuf::from(path))
            },
            audio_bitrate_kbps,
            capture_cursor: self.capture_cursor,
            games,
            auto_detect: self.auto_detect,
            never_record: lines(&self.never_record),
            output_dir: (!folder.is_empty()).then(|| PathBuf::from(folder)),
            ..base.clone()
        };
        config.validate().map_err(|error| error.to_string())?;
        Ok(config)
    }
}

const STORAGES: [(BufferStorage, &str); 3] = [
    (BufferStorage::Automatic, "Automatic"),
    (BufferStorage::Memory, "Memory"),
    (BufferStorage::Disk, "Disk"),
];

pub(crate) fn storages() -> Vec<String> {
    STORAGES
        .iter()
        .map(|(_, label)| (*label).to_owned())
        .collect()
}

fn storage_label(storage: BufferStorage) -> &'static str {
    STORAGES
        .iter()
        .find(|(s, _)| *s == storage)
        .map_or("Automatic", |(_, label)| label)
}

/// Resolutions and their labels, in menu order. The window's quality presets name these
/// labels, so the two change together.
const RESOLUTIONS: [(Resolution, &str); 5] = [
    (Resolution::Source, "Same as game"),
    (Resolution::P1440, "1440p"),
    (Resolution::P1080, "1080p"),
    (Resolution::P720, "720p"),
    (Resolution::P480, "480p"),
];

pub(crate) fn resolutions() -> Vec<String> {
    RESOLUTIONS
        .iter()
        .map(|(_, label)| (*label).to_owned())
        .collect()
}

fn resolution_label(resolution: Resolution) -> &'static str {
    RESOLUTIONS
        .iter()
        .find(|(r, _)| *r == resolution)
        .map_or("Same as game", |(_, label)| label)
}

const ENCODERS: [(EncoderChoice, &str); 3] = [
    (EncoderChoice::Automatic, "Automatic"),
    (EncoderChoice::Gpu, "Graphics card"),
    (EncoderChoice::Cpu, "Processor"),
];

pub(crate) fn encoders() -> Vec<String> {
    ENCODERS
        .iter()
        .map(|(_, label)| (*label).to_owned())
        .collect()
}

fn encoder_label(choice: EncoderChoice) -> &'static str {
    ENCODERS
        .iter()
        .find(|(c, _)| *c == choice)
        .map_or("Automatic", |(_, label)| label)
}

pub(crate) fn encoder_line(status: &Status) -> String {
    let Some(name) = &status.encoder else {
        return String::from("Not recording");
    };
    match status.processor {
        None => name.clone(),
        Some(ProcessorReason::Chosen) => String::from("Processor, as set in Settings"),
        Some(ProcessorReason::NoHardware) => {
            String::from("Processor, as the graphics card can't encode")
        }
        Some(ProcessorReason::HardwareFailed) => {
            String::from("Processor, after the graphics card's encoder kept failing")
        }
    }
}

/// What the encoder setting comes to on this PC, shown under it. Empty when the graphics
/// card encodes as it should.
pub(crate) fn encoder_note(status: &Status) -> &'static str {
    match status.processor {
        Some(ProcessorReason::Chosen) => {
            "Recording on the processor, at up to 720p and 60 fps in H.264. Games may run a little slower."
        }
        Some(ProcessorReason::NoHardware) => {
            "This PC's graphics can't encode video, so Feather records on the processor, at up to 720p and 60 fps in H.264. Games may run a little slower."
        }
        Some(ProcessorReason::HardwareFailed) => {
            "The graphics card's encoder kept failing, so Feather moved to the processor, at up to 720p. Restarting Feather or changing this setting tries the graphics card again."
        }
        None if status.hardware_encoder == Some(false) => {
            "This PC's graphics can't encode video, so nothing gets recorded with Graphics card. Automatic uses the processor instead."
        }
        None => "",
    }
}

pub(crate) fn buffer_line(info: &BufferInfo) -> (String, bool) {
    let held = spoken_length(Duration::from_secs(info.held_seconds));
    let target = spoken_length(Duration::from_secs(info.target_seconds));
    let amount = if info.held_seconds + 1 >= info.target_seconds {
        target
    } else {
        format!("{held} of {target}")
    };
    let place = match info.storage {
        Storage::Memory => format!("in memory ({})", size(info.memory_bytes)),
        Storage::Disk => format!(
            "on disk ({}, plus {} in memory)",
            size(info.disk_bytes),
            size(info.memory_bytes)
        ),
    };
    let mut line = format!("{amount} {place}");
    let mut warn = false;
    if let Some(failure) = &info.failure {
        let _ = write!(
            line,
            ". The disk buffer failed ({failure}), so it's in memory"
        );
        warn = true;
    } else if info.reason == BufferReason::DriveTooFull {
        line.push_str(". The clips drive is too full for a disk buffer");
        warn = true;
    } else if info.reason == BufferReason::TooBig {
        line.push_str(", too big for the memory limit");
    }
    if let Some(holds) = info.memory_holds_seconds {
        let _ = write!(
            line,
            ". The memory limit only holds {}: raise it, or use Automatic to buffer on disk",
            spoken_length(Duration::from_secs(holds))
        );
        warn = true;
    }
    (line, warn)
}

/// The line above the clips list: how many, how big, how many favorites.
pub(crate) fn clips_summary(count: usize, bytes: u64, favorites: usize) -> String {
    let clips = match count {
        0 => return String::from("No clips yet"),
        1 => format!("1 clip, {}", size(bytes)),
        n => format!("{n} clips, {}", size(bytes)),
    };
    match favorites {
        0 => clips,
        1 => format!("{clips}, 1 favorite"),
        n => format!("{clips}, {n} favorites"),
    }
}

/// A hotkey in its usual spelling (`ctrl+f8` reads as `Ctrl+F8`); kept as written if it
/// can't be read, so the error shows on Apply.
fn spelled(key: &str) -> String {
    key.parse::<feather_core::hotkey::Hotkey>()
        .map_or_else(|_| key.to_owned(), |key| key.to_string())
}

pub(crate) fn bookmark_count(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => String::from("1 bookmark"),
        n => format!("{n} bookmarks"),
    }
}

pub(crate) const NO_KEY: &str = "None";

pub(crate) fn audio_bitrates() -> Vec<String> {
    AUDIO_BITRATES_KBPS
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn codec_label(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => CODECS[0],
        Codec::Hevc => CODECS[1],
    }
}

pub(crate) fn headline(status: &Status) -> String {
    match (&status.state, &status.game) {
        (RecorderState::Recording, Some(game)) => format!("Recording {}", game.exe),
        (RecorderState::Recording, None) => String::from("Recording"),
        (RecorderState::WaitingForGame, _) => String::from("Waiting for a game"),
    }
}

/// `540 MB`, `1.2 GB`.
/// The line under the start-with-Windows switch, if it needs one.
pub(crate) fn start_note(state: StartWithWindows) -> &'static str {
    match state {
        StartWithWindows::Off | StartWithWindows::On => "",
        StartWithWindows::DisabledInTaskManager => {
            "Switched off in Task Manager's Startup apps. Ticking this turns it back on."
        }
    }
}

/// The Status tab's free-space line.
/// The long recording line: `12 min so far, 1.4 GB`, marked when it started on its own.
pub(crate) fn recording_line(recording: &RecordingInfo) -> String {
    let line = format!(
        "{} so far, {}",
        spoken_length(Duration::from_secs(recording.seconds)),
        disk::format_bytes(recording.bytes)
    );
    if recording.automatic {
        format!("{line} (automatic)")
    } else {
        line
    }
}

pub(crate) fn free_space(status: &Status) -> String {
    match status.disk_free_bytes {
        None => "Unknown".into(),
        Some(free) if status.disk_low => {
            format!(
                "{} (too full to save clips; recording carries on)",
                disk::format_bytes(free)
            )
        }
        Some(free) => disk::format_bytes(free),
    }
}

pub(crate) fn size(bytes: u64) -> String {
    disk::format_bytes(bytes)
}

/// How long ago, from two millisecond timestamps: `just now`, `5 min ago`, `3 h ago`,
/// `2 days ago`.
pub(crate) fn age(then_ms: u64, now_ms: u64) -> String {
    let minutes = now_ms.saturating_sub(then_ms) / 60_000;
    match minutes {
        0 => String::from("just now"),
        1..=59 => format!("{minutes} min ago"),
        60..=2879 => format!("{} h ago", minutes / 60),
        _ => format!("{} days ago", minutes / 1440),
    }
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// How the Games tab describes a running program, and which buttons it offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowStatus {
    pub(crate) text: String,
    pub(crate) can_add: bool,
    pub(crate) can_never: bool,
}

pub(crate) fn window_status(exe: &str, reason: Option<Reason>, config: &Config) -> WindowStatus {
    let never = config.is_never(exe);
    let listed = config.is_game(exe);
    let text = match reason {
        Some(reason) => format!("Recorded: {reason}"),
        None if never => String::from("Never recorded"),
        None if !config.auto_detect && listed => String::from("Recorded: on your games list"),
        None => String::from("Not recorded"),
    };
    WindowStatus {
        text,
        can_add: !listed,
        can_never: !never,
    }
}

fn number(field: &str, text: &str) -> Result<u32, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{field} must be a whole number"))
}

#[cfg(test)]
mod tests {
    use feather_core::detect::Store;

    use super::*;

    #[test]
    fn clips_summary_counts_clips_and_favorites() {
        assert_eq!(clips_summary(0, 0, 0), "No clips yet");
        assert_eq!(clips_summary(1, 2 * 1024 * 1024, 0), "1 clip, 2 MB");
        assert_eq!(
            clips_summary(3, 3 * 1024 * 1024 * 1024, 1),
            "3 clips, 3.0 GB, 1 favorite"
        );
        assert_eq!(clips_summary(4, 1024, 2), "4 clips, 1 KB, 2 favorites");
    }

    fn info(storage: Storage, reason: BufferReason) -> BufferInfo {
        BufferInfo {
            storage,
            reason,
            target_seconds: 1800,
            held_seconds: 1800,
            memory_bytes: 2 * 1024 * 1024,
            disk_bytes: 3_650_000_000,
            memory_holds_seconds: None,
            failure: None,
        }
    }

    #[test]
    fn buffer_line_says_where_how_much_and_why() {
        let (line, warn) = buffer_line(&info(Storage::Disk, BufferReason::TooBig));
        assert_eq!(
            line,
            "30 min on disk (3.4 GB, plus 2 MB in memory), too big for the memory limit"
        );
        assert!(!warn);

        let mut filling = info(Storage::Memory, BufferReason::Fits);
        filling.held_seconds = 45;
        filling.target_seconds = 120;
        assert_eq!(buffer_line(&filling).0, "45 s of 2 min in memory (2 MB)");

        let mut short = info(Storage::Memory, BufferReason::Chosen);
        short.memory_holds_seconds = Some(520);
        let (line, warn) = buffer_line(&short);
        assert!(line.contains("only holds 8 min"), "{line}");
        assert!(warn);

        let (line, warn) = buffer_line(&info(Storage::Memory, BufferReason::DriveTooFull));
        assert!(
            line.contains("too full for a disk buffer") && warn,
            "{line}"
        );

        let mut failed = info(Storage::Memory, BufferReason::TooBig);
        failed.failure = Some("disk full".into());
        let (line, warn) = buffer_line(&failed);
        assert!(line.contains("failed (disk full)") && warn, "{line}");
    }

    #[test]
    fn buffer_storage_round_trips() {
        let config = Config::default();
        let mut form = SettingsForm::from_config(&config);
        assert_eq!(form.buffer_storage, "Automatic");
        form.buffer_storage = "Disk".into();
        assert_eq!(
            form.to_config(&config).expect("valid").buffer_storage,
            BufferStorage::Disk
        );
        form.buffer_storage = "Cloud".into();
        assert!(form.to_config(&config).is_err());
    }

    #[test]
    fn recording_line_says_how_long_and_how_big() {
        let mut recording = RecordingInfo {
            seconds: 3 * 3600 + 7 * 60,
            bytes: 21 * 1024 * 1024 * 1024 + 300 * 1024 * 1024,
            automatic: false,
        };
        assert_eq!(recording_line(&recording), "3 h 07 min so far, 21.3 GB");
        recording.automatic = true;
        assert!(recording_line(&recording).ends_with("(automatic)"));
    }

    #[test]
    fn hotkeys_show_in_their_usual_spelling() {
        let config = Config {
            clip_hotkey: "ctrl+shift+f8".into(),
            record_hotkey: "mouse5".into(),
            bookmark_hotkey: "Not a key".into(),
            ..Config::default()
        };
        let form = SettingsForm::from_config(&config);
        assert_eq!(form.hotkey, "Ctrl+Shift+F8");
        assert_eq!(form.record_hotkey, "Mouse 5");
        assert_eq!(
            form.bookmark_hotkey, "Not a key",
            "left for Apply to report"
        );
        assert!(form.to_config(&Config::default()).is_err());
    }

    #[test]
    fn bookmark_counts_read_naturally() {
        assert_eq!(bookmark_count(0), "");
        assert_eq!(bookmark_count(1), "1 bookmark");
        assert_eq!(bookmark_count(12), "12 bookmarks");
    }

    #[test]
    fn bookmark_key_can_be_off_but_not_shared() {
        let config = Config::default();
        let mut form = SettingsForm::from_config(&config);
        assert_eq!(form.bookmark_hotkey, "F10");
        form.bookmark_hotkey = NO_KEY.into();
        assert_eq!(form.to_config(&config).expect("valid").bookmark_hotkey, "");
        let off = Config {
            bookmark_hotkey: String::new(),
            ..Config::default()
        };
        assert_eq!(SettingsForm::from_config(&off).bookmark_hotkey, NO_KEY);
        form.bookmark_hotkey = "F8".into();
        let error = form.to_config(&config).expect_err("taken");
        assert!(error.contains("bookmark"), "{error}");
    }

    #[test]
    fn record_key_and_automatic_recording_round_trip() {
        let config = Config::default();
        let mut form = SettingsForm::from_config(&config);
        assert_eq!(form.record_hotkey, "F9");
        assert!(!form.auto_record);
        form.auto_record = true;
        form.record_hotkey = "F11".into();
        let changed = form.to_config(&config).expect("valid");
        assert!(changed.auto_record);
        assert_eq!(changed.record_hotkey, "F11");
        form.record_hotkey = form.hotkey.clone();
        assert!(form.to_config(&config).is_err(), "same key twice");
    }

    #[test]
    fn round_trips_the_default_config() {
        let config = Config::default();
        let form = SettingsForm::from_config(&config);
        assert_eq!(form.to_config(&config), Ok(config));
    }

    #[test]
    fn keeps_settings_the_form_does_not_show_and_trims_games() {
        let base = Config {
            keyframe_interval_seconds: 2,
            ..Config::default()
        };
        let mut form = SettingsForm::from_config(&base);
        form.games = "  cs2.exe \n\n GTA5.exe\n".into();
        form.codec = "H.264".into();
        let config = form.to_config(&base).expect("valid");
        assert_eq!(config.keyframe_interval_seconds, 2);
        assert_eq!(config.games, ["cs2.exe", "GTA5.exe"]);
        assert_eq!(config.codec, Codec::H264);
        assert_eq!(config.output_dir, None);
    }

    #[test]
    fn sound_settings_round_trip_and_strip_explorer_quotes() {
        let base = Config::default();
        let mut form = SettingsForm::from_config(&base);
        assert!(form.save_sound);
        assert_eq!(form.sound_volume, "60");
        assert_eq!(form.custom_sound, "");
        form.sound_volume = "25".into();
        form.custom_sound = r#""C:\Sounds\ding.wav""#.into();
        let config = form.to_config(&base).expect("valid");
        assert_eq!(config.sound_volume, 25);
        assert_eq!(
            config.custom_sound,
            Some(PathBuf::from(r"C:\Sounds\ding.wav"))
        );
        form.sound_volume = "150".into();
        assert!(form.to_config(&base).is_err(), "volume above 100");
    }

    #[test]
    fn games_tab_offers_the_right_buttons() {
        let mut config = Config {
            games: vec!["cs2.exe".into()],
            ..Config::default()
        };
        let detected = window_status("Hades.exe", Some(Reason::Installed(Store::Steam)), &config);
        assert_eq!(detected.text, "Recorded: installed from Steam");
        assert!(detected.can_add && detected.can_never);

        let listed = window_status("cs2.exe", Some(Reason::YourList), &config);
        assert!(!listed.can_add && listed.can_never);

        config.never("Steam.exe");
        let never = window_status("steam.exe", None, &config);
        assert_eq!(never.text, "Never recorded");
        assert!(never.can_add && !never.can_never);

        assert_eq!(
            window_status("notepad.exe", None, &config).text,
            "Not recorded"
        );
    }

    #[test]
    fn never_list_and_detection_round_trip() {
        let base = Config {
            games: vec!["cs2.exe".into()],
            ..Config::default()
        };
        let mut form = SettingsForm::from_config(&base);
        assert!(form.auto_detect);
        form.auto_detect = false;
        form.never_record = " Steam.exe \n\nEpicGamesLauncher.exe".into();
        let config = form.to_config(&base).expect("valid");
        assert!(!config.auto_detect);
        assert_eq!(config.never_record, ["Steam.exe", "EpicGamesLauncher.exe"]);
    }

    fn status_for_tests() -> Status {
        Status {
            state: RecorderState::Recording,
            game: None,
            encoder: None,
            screenshot_hotkey: String::new(),
            processor: None,
            hardware_encoder: Some(true),
            resolution: None,
            fps: 60,
            buffered_seconds: 0,
            audio_tracks: vec![],
            hotkey: "F8".into(),
            clip_seconds: 30,
            clips_dir: PathBuf::from("clips"),
            disk_free_bytes: None,
            disk_low: false,
            start_with_windows: StartWithWindows::Off,
            recording: None,
            record_hotkey: "F9".into(),
            bookmark_hotkey: "F10".into(),
            buffer: None,
        }
    }

    #[test]
    fn resolution_and_screenshot_key_round_trip() {
        let config = Config::default();
        let mut form = SettingsForm::from_config(&config);
        assert_eq!(form.resolution, "Same as game");
        assert_eq!(form.screenshot_hotkey, "F12");
        form.resolution = "720p".into();
        form.screenshot_hotkey = NO_KEY.into();
        let saved = form.to_config(&config).expect("valid");
        assert_eq!(saved.resolution, Resolution::P720);
        assert_eq!(saved.screenshot_hotkey, "");
        form.resolution = "8K".into();
        assert!(form.to_config(&config).is_err());
    }

    #[test]
    fn encoder_round_trips() {
        let config = Config::default();
        let mut form = SettingsForm::from_config(&config);
        assert_eq!(form.encoder, "Automatic");
        form.encoder = "Processor".into();
        assert_eq!(
            form.to_config(&config).expect("valid").encoder,
            EncoderChoice::Cpu
        );
        form.encoder = "Quantum".into();
        assert!(form.to_config(&config).is_err());
    }

    #[test]
    fn encoder_status_says_why_the_processor_records() {
        let mut status = Status {
            encoder: Some("NVIDIA H.264 Encoder MFT".into()),
            ..status_for_tests()
        };
        assert_eq!(encoder_line(&status), "NVIDIA H.264 Encoder MFT");
        assert_eq!(encoder_note(&status), "");
        status.processor = Some(ProcessorReason::NoHardware);
        assert!(encoder_line(&status).starts_with("Processor"));
        assert!(encoder_note(&status).contains("can't encode"));
        status.processor = None;
        status.hardware_encoder = Some(false);
        assert!(encoder_note(&status).contains("nothing gets recorded"));
        status.encoder = None;
        assert_eq!(encoder_line(&status), "Not recording");
    }

    #[test]
    fn start_note_only_when_task_manager_disagrees() {
        assert_eq!(start_note(StartWithWindows::Off), "");
        assert_eq!(start_note(StartWithWindows::On), "");
        assert!(start_note(StartWithWindows::DisabledInTaskManager).contains("Task Manager"));
    }

    #[test]
    fn free_space_says_when_saving_is_blocked() {
        let mut status = status_for_tests();
        assert_eq!(free_space(&status), "Unknown");
        status.disk_free_bytes = Some(250 * 1024 * 1024 * 1024);
        assert_eq!(free_space(&status), "250 GB");
        status.disk_free_bytes = Some(1_288_490_189);
        status.disk_low = true;
        assert!(free_space(&status).starts_with("1.2 GB (too full"));
    }

    #[test]
    fn explains_what_is_wrong() {
        let base = Config::default();
        let mut form = SettingsForm::from_config(&base);
        form.clip_seconds = "500".into();
        form.buffer_seconds = "120".into();
        assert!(form.to_config(&base).is_err(), "clip longer than buffer");

        let mut form = SettingsForm::from_config(&base);
        form.fps = " 6O ".into();
        assert_eq!(
            form.to_config(&base),
            Err("Frames per second must be a whole number".into())
        );
        form.fps = " 120 ".into();
        assert_eq!(form.to_config(&base).map(|c| c.fps), Ok(120));

        let mut form = SettingsForm::from_config(&base);
        form.games = "\n \n".into();
        assert!(form.to_config(&base).is_ok(), "store games are still found");
        form.auto_detect = false;
        assert_eq!(
            form.to_config(&base),
            Err("with finding games switched off, list at least one game to record".into())
        );
    }

    #[test]
    fn sizes_and_ages_read_naturally() {
        assert_eq!(size(1), "1 byte");
        assert_eq!(size(540 * 1024 * 1024), "540 MB");
        assert_eq!(size(1_288_490_189), "1.2 GB");
        assert_eq!(age(0, 30_000), "just now");
        assert_eq!(age(0, 5 * 60_000), "5 min ago");
        assert_eq!(age(0, 3 * 3_600_000), "3 h ago");
        assert_eq!(age(0, 3 * 86_400_000), "3 days ago");
        assert_eq!(audio_bitrates(), ["96", "128", "160", "192"]);
    }
}
