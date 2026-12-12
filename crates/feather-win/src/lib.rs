// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Windows platform layer for Feather.
//!
//! This crate owns every `unsafe` block in the project. The binary and `feather-core` are
//! safe Rust; they reach the OS only through the types exported here.
//!
//! The pipeline, end to end:
//!
//! 1. [`window`] finds the game window using the scorer from `feather-core`.
//! 2. [`capture`] pulls frames from Windows Graphics Capture into a GPU texture.
//! 3. [`recorder`] paces output at a fixed frame rate, duplicating the last frame when the
//!    game produced nothing new and dropping when the encoder falls behind.
//! 4. [`convert`] turns BGRA into NV12 on the GPU's video engine (no shader, no CPU copy).
//! 5. [`encoder`] feeds the vendor's hardware Media Foundation encoder and produces
//!    [`feather_core::EncodedPacket`]s into a [`feather_core::GopRing`].
//! 6. [`mux`] writes a ring snapshot to an MP4 file without re-encoding.
//!
//! On non-Windows targets the crate is empty so the workspace still builds and tests there.

#[cfg(windows)]
pub mod aac;
#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod audio_capture;
#[cfg(windows)]
pub mod autostart;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod clipboard;
#[cfg(windows)]
pub mod clock;
#[cfg(windows)]
mod com;
#[cfg(windows)]
pub mod console;
#[cfg(windows)]
pub mod convert;
#[cfg(windows)]
pub mod crash;
#[cfg(windows)]
pub mod d3d;
#[cfg(windows)]
pub mod disk;
#[cfg(windows)]
pub mod encoder;
#[cfg(windows)]
mod error;
#[cfg(windows)]
pub mod input;
#[cfg(windows)]
pub mod library;
#[cfg(windows)]
mod media;
#[cfg(windows)]
pub mod mux;
#[cfg(windows)]
pub mod preview;
#[cfg(windows)]
pub mod process;
#[cfg(windows)]
pub mod processor_encoder;
#[cfg(windows)]
pub mod recorder;
pub mod segments;
#[cfg(windows)]
pub mod shell;
#[cfg(windows)]
pub mod sound;
#[cfg(windows)]
pub mod thumbs;
#[cfg(windows)]
pub mod toast;
#[cfg(windows)]
pub mod tray;
#[cfg(windows)]
pub mod video_layer;
#[cfg(windows)]
pub mod window;

#[cfg(windows)]
pub use com::{ComApartment, MediaFoundation};
#[cfg(windows)]
pub use error::{Error, Result};
