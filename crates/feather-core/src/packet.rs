// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Encoded video and audio as it moves from the encoders to the buffer and the files.

use std::time::Duration;

use bytes::Bytes;

use crate::time::MediaTime;

/// One encoded access unit (a video frame or an audio frame) as produced by an encoder.
///
/// `data` is reference-counted, so cloning a packet never copies the payload. That is what
/// makes ring-buffer snapshots cheap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedPacket {
    pub pts: MediaTime,
    pub dts: MediaTime,
    pub duration: Duration,
    /// Whether a decoder can start here (IDR frame for video; always true for audio).
    pub keyframe: bool,
    pub data: Bytes,
}

impl EncodedPacket {
    #[must_use]
    pub fn end(&self) -> MediaTime {
        self.pts + self.duration
    }
}
