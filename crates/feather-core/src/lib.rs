// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Platform-independent logic for the Feather recorder.
//!
//! Everything here is pure, deterministic and unit-tested. Platform code (capture,
//! encoding, muxing) lives in `feather-win` and talks to this crate through plain data:
//! [`EncodedPacket`]s go into a [`GopRing`], and a [`ClipPlan`] decides which part of the
//! ring becomes a clip.

#![forbid(unsafe_code)]

pub mod audio;
pub mod autostart;
pub mod bitstream;
pub mod bookmarks;
pub mod buffer;
pub mod client;
pub mod clip;
pub mod config;
pub mod control;
pub mod detect;
pub mod disk;
pub mod encoding;
pub mod events;
pub mod feedback;
pub mod fmp4;
pub mod geometry;
pub mod hotkey;
pub mod library;
pub mod mp4_finish;
pub mod mp4_tracks;
pub mod mp4_trim;
pub mod notice;
pub mod notice_art;
pub mod packet;
pub mod picture;
pub mod ring;
pub mod score;
pub mod thumbs;
pub mod time;
pub mod window_state;

pub use clip::{ClipError, ClipPlan, interleave, plan_clip};
pub use config::{Codec, Config, ConfigError};
pub use packet::EncodedPacket;
pub use ring::{ChunkPolicy, Gop, GopRing, PushOutcome, RingLimits, Snapshot};
pub use time::MediaTime;
