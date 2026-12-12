// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The control protocol between the recorder and a UI (or any other client).
//!
//! One JSON value per line, UTF-8, over a local stream. Three kinds of line:
//!
//! * a **call** from the client: `{"id":1,"method":"get_status"}`, with `"params"` when the
//!   method takes any;
//! * a **reply** to a call, carrying its id: `{"id":1,"ok":{"kind":"status","data":{…}}}`
//!   or `{"id":1,"error":{"code":"invalid_config","message":"…"}}`;
//! * an **event** pushed to subscribed clients, with no id: `{"event":"clip_saved","data":{…}}`.
//!
//! The first call on a connection must be `hello` with the token the recorder published
//! for the current user. Anything else closes the connection.

use crate::buffer;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::autostart::StartWithWindows;
use crate::config::Config;
use crate::detect::Reason;

/// Version of this protocol. A client sends the version it speaks in `hello`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Longest line either side accepts. A whole config is a few hundred bytes.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub id: u64,
    #[serde(flatten)]
    pub request: Request,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Request {
    Hello {
        token: String,
        protocol: u32,
    },
    GetStatus,
    GetConfig,
    /// Replace the configuration. It is validated, saved and applied. Boxed because a
    /// config is much larger than every other request.
    SetConfig(Box<Config>),
    /// Save a clip of the last `clip_seconds`. The reply only acknowledges; the result
    /// arrives as a `clip_saved` or `clip_failed` event.
    SaveClip,
    ListClips,
    Subscribe,
    /// Stop the recorder. Clips still being written are finished first; the reply comes
    /// before the recorder exits.
    Quit,
    /// Turn starting with Windows on or off. Replies with the status, which shows the
    /// result (including whether Task Manager has it switched off).
    SetStartWithWindows {
        enabled: bool,
    },
    /// Start a long recording of the current game. The reply only acknowledges; the
    /// status shows it running.
    StartRecording,
    /// Stop the long recording. The file is finished in the background and announced
    /// with a `clip_saved` event.
    StopRecording,
    ListWindows,
    /// Put an executable on the games list. Replies with the config now in effect.
    AddGame {
        exe: String,
    },
    /// Put an executable on the never-record list. Replies with the config now in effect.
    NeverRecord {
        exe: String,
    },
    /// Open the Feather window, or bring it to the front. The recorder opens it itself, so
    /// the window counts as part of Feather (its sounds are left out of desktop audio).
    OpenWindow,
    /// Listen for the next key or button pressed anywhere, to pick a hotkey. Hotkeys
    /// rest meanwhile. Each step arrives as a `key_capture` event; the last is `picked`,
    /// `cleared`, `cancelled` or `timed_out`. A new capture replaces one in progress.
    CaptureKey,
    /// Stop listening for a key; a `cancelled` event follows if one was being picked.
    CancelKeyCapture,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub id: u64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "one short-lived value per call, decoded and matched at once"
)]
pub enum Outcome {
    Ok(Answer),
    Error(Failure),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum Answer {
    Welcome { protocol: u32, version: String },
    Status(Status),
    Config(Config),
    Clips(Vec<ClipEntry>),
    Windows(Vec<WindowEntry>),
    Accepted,
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub code: FailureCode,
    pub message: String,
}

impl Failure {
    pub fn new(code: FailureCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCode {
    Unauthorized,
    UnsupportedProtocol,
    BadRequest,
    InvalidConfig,
    NothingRecorded,
    /// The recorder is too busy to take the call (for example the save queue is full).
    Busy,
    DiskFull,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    Status(Status),
    ClipSaved(ClipEntry),
    ClipFailed {
        message: String,
    },
    ConfigChanged(Config),
    /// The recorder is shutting down on purpose (quit from the tray, a client, or
    /// Windows signing out). The connection closes after this; without it, a closed
    /// connection means the recorder stopped unexpectedly.
    Stopping,
    KeyCapture(KeyCapture),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "step")]
pub enum KeyCapture {
    Waiting { held: Vec<String> },
    Picked { key: String },
    Cleared,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: RecorderState,
    pub game: Option<GameInfo>,
    pub encoder: Option<String>,
    #[serde(default)]
    pub screenshot_hotkey: String,
    /// Why recording is (or would be) on the processor; `None` while the graphics card
    /// encodes.
    #[serde(default)]
    pub processor: Option<crate::encoding::ProcessorReason>,
    /// Whether this PC has a graphics card encoder; `None` until the recorder has looked.
    #[serde(default)]
    pub hardware_encoder: Option<bool>,
    pub resolution: Option<[u32; 2]>,
    pub fps: u32,
    /// Seconds of video currently in the buffer (a clip can be at most this long).
    pub buffered_seconds: u64,
    pub audio_tracks: Vec<String>,
    pub hotkey: String,
    pub clip_seconds: u32,
    pub clips_dir: PathBuf,
    /// Free bytes on the clips drive at the last check, if it could be read.
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    /// Whether the clips drive is too full for a typical clip to be saved.
    #[serde(default)]
    pub disk_low: bool,
    #[serde(default)]
    pub start_with_windows: StartWithWindows,
    #[serde(default)]
    pub recording: Option<RecordingInfo>,
    #[serde(default)]
    pub record_hotkey: String,
    /// The bookmark hotkey, for example `F10`; empty when bookmarking by key is off.
    #[serde(default)]
    pub bookmark_hotkey: String,
    /// Where the buffer is and what it holds, while a game is recorded.
    #[serde(default)]
    pub buffer: Option<BufferInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferInfo {
    pub storage: buffer::Storage,
    pub reason: buffer::BufferReason,
    pub target_seconds: u64,
    pub held_seconds: u64,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    /// In memory, how much the memory ceiling holds when that is less than configured.
    pub memory_holds_seconds: Option<u64>,
    pub failure: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingInfo {
    pub seconds: u64,
    pub bytes: u64,
    pub automatic: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderState {
    WaitingForGame,
    Recording,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInfo {
    pub exe: String,
    pub title: String,
    #[serde(default)]
    pub reason: Option<Reason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowEntry {
    pub exe: String,
    pub path: PathBuf,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub reason: Option<Reason>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipEntry {
    pub name: String,
    pub path: PathBuf,
    pub bytes: u64,
    pub modified_ms: u64,
}

/// Serialises any protocol message as one line, newline included.
///
/// # Panics
///
/// Never in practice: every protocol type serialises infallibly to JSON.
#[must_use]
pub fn to_line<T: Serialize>(message: &T) -> String {
    #[expect(
        clippy::expect_used,
        reason = "protocol types have no non-string map keys or failing impls"
    )]
    let mut line = serde_json::to_string(message).expect("protocol types always serialise");
    line.push('\n');
    line
}

/// Parses one line as a call. A failure carries the id when the line had one, so the
/// error can still be matched to the call.
pub fn parse_call(line: &str) -> Result<Call, (Option<u64>, Failure)> {
    serde_json::from_str::<Call>(line).map_err(|error| {
        let id = serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("id").and_then(serde_json::Value::as_u64));
        (id, Failure::new(FailureCode::BadRequest, error.to_string()))
    })
}

/// Compares a presented token with the expected one in time that does not depend on where
/// they first differ.
#[must_use]
pub fn tokens_match(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_have_the_documented_wire_shape() {
        let call = parse_call(r#"{"id":7,"method":"get_status"}"#).expect("parses");
        assert_eq!(
            call,
            Call {
                id: 7,
                request: Request::GetStatus
            }
        );

        let hello = parse_call(r#"{"id":1,"method":"hello","params":{"token":"t","protocol":1}}"#)
            .expect("parses");
        assert_eq!(
            hello.request,
            Request::Hello {
                token: "t".into(),
                protocol: 1
            }
        );

        let line = to_line(&Call {
            id: 3,
            request: Request::SaveClip,
        });
        assert_eq!(line, "{\"id\":3,\"method\":\"save_clip\"}\n");
    }

    #[test]
    fn quit_takes_no_params() {
        let call = parse_call(r#"{"id":4,"method":"quit"}"#).expect("parses");
        assert_eq!(call.request, Request::Quit);
        let call = parse_call(r#"{"id":5,"method":"open_window"}"#).expect("parses");
        assert_eq!(call.request, Request::OpenWindow);
        let call = parse_call(r#"{"id":6,"method":"capture_key"}"#).expect("parses");
        assert_eq!(call.request, Request::CaptureKey);
        let event = serde_json::to_string(&Event::KeyCapture(KeyCapture::Picked {
            key: "Ctrl+F8".into(),
        }))
        .expect("serializes");
        assert!(
            event.contains(r#""step":"picked""#) && event.contains("Ctrl+F8"),
            "{event}"
        );
    }

    #[test]
    fn set_config_round_trips_and_rejects_unknown_fields() {
        let config = Config::default();
        let line = to_line(&Call {
            id: 2,
            request: Request::SetConfig(Box::new(config.clone())),
        });
        assert_eq!(
            parse_call(line.trim()).expect("round trip").request,
            Request::SetConfig(Box::new(config))
        );

        let bad = r#"{"id":9,"method":"set_config","params":{"fsp":60}}"#;
        let (id, failure) = parse_call(bad).expect_err("unknown field");
        assert_eq!(id, Some(9));
        assert_eq!(failure.code, FailureCode::BadRequest);
    }

    #[test]
    fn replies_and_events_have_the_documented_wire_shape() {
        let ok = to_line(&Reply {
            id: 1,
            outcome: Outcome::Ok(Answer::Accepted),
        });
        assert_eq!(ok, "{\"id\":1,\"ok\":{\"kind\":\"accepted\"}}\n");

        let err = to_line(&Reply {
            id: 2,
            outcome: Outcome::Error(Failure::new(FailureCode::NothingRecorded, "no game yet")),
        });
        assert_eq!(
            err,
            "{\"id\":2,\"error\":{\"code\":\"nothing_recorded\",\"message\":\"no game yet\"}}\n"
        );

        let event = to_line(&Event::ClipFailed {
            message: "disk full".into(),
        });
        assert_eq!(
            event,
            "{\"event\":\"clip_failed\",\"data\":{\"message\":\"disk full\"}}\n"
        );
    }

    #[test]
    fn config_answers_round_trip_despite_strict_config_fields() {
        let reply = Reply {
            id: 4,
            outcome: Outcome::Ok(Answer::Config(Config::default())),
        };
        let back: Reply = serde_json::from_str(&to_line(&reply)).expect("round trip");
        assert_eq!(back, reply);
    }

    #[test]
    fn garbage_is_a_bad_request_without_an_id() {
        let (id, failure) = parse_call("GET / HTTP/1.1").expect_err("not json");
        assert_eq!(id, None);
        assert_eq!(failure.code, FailureCode::BadRequest);
    }

    #[test]
    fn token_comparison() {
        assert!(tokens_match("abc", "abc"));
        assert!(!tokens_match("abd", "abc"));
        assert!(!tokens_match("ab", "abc"));
    }
}
