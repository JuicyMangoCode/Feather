// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The error type for everything that touches Windows, and helpers that name the call
//! that failed.

use feather_core::ClipError;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A Windows API call failed. `context` names the call so logs are actionable.
    #[error("{context} failed")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },
    #[error("no hardware {codec} encoder found on {adapter}")]
    NoHardwareEncoder {
        codec: &'static str,
        adapter: String,
    },
    /// A hardware encoder was found but cannot be driven the way the recorder needs.
    #[error("encoder {name} is unusable: {reason}")]
    UnsupportedEncoder { name: String, reason: &'static str },
    #[error("unsupported audio format: {bits}-bit {}", if *float { "float" } else { "integer" })]
    UnsupportedAudio { bits: u16, float: bool },
    /// No AAC encoder is installed (Windows N editions without the Media Feature Pack).
    #[error("no AAC encoder found; on Windows N install the Media Feature Pack")]
    NoAacEncoder,
    /// The encoder has not produced its stream format yet, so nothing can be muxed.
    #[error("the encoder has not produced any output yet")]
    NoStreamFormat,
    #[error(transparent)]
    Clip(#[from] ClipError),
    #[error("file error")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Explained(&'static str),
    #[error("{0} thread panicked")]
    ThreadPanicked(&'static str),
    /// The video encoder could not start, or stopped working. Kept apart from capture
    /// failures because only these count against the graphics card's encoder.
    #[error(transparent)]
    Encoder(Box<Error>),
}

impl Error {
    #[must_use]
    pub fn is_encoder(&self) -> bool {
        matches!(self, Self::Encoder(_))
    }

    #[must_use]
    pub fn is_no_hardware_encoder(&self) -> bool {
        match self {
            Self::NoHardwareEncoder { .. } => true,
            Self::Encoder(inner) => inner.is_no_hardware_encoder(),
            _ => false,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub(crate) trait Context<T> {
    fn context(self, what: &'static str) -> Result<T>;
}

impl<T> Context<T> for windows::core::Result<T> {
    fn context(self, what: &'static str) -> Result<T> {
        self.map_err(|source| Error::Windows {
            context: what,
            source,
        })
    }
}

/// Runs a group of related Windows calls as one step. `?` inside the closure returns from
/// the step, and a failure is reported under `what`.
pub(crate) fn step<T>(
    what: &'static str,
    calls: impl FnOnce() -> windows::core::Result<T>,
) -> Result<T> {
    calls().context(what)
}

/// Turns an out-parameter that the API promised to fill into a value, or an error if a
/// misbehaving driver left it empty.
pub(crate) fn filled<T>(value: Option<T>, what: &'static str) -> Result<T> {
    value.ok_or(Error::Windows {
        context: what,
        source: windows::core::Error::from_hresult(windows::Win32::Foundation::E_POINTER),
    })
}
