// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Guards that start COM and Media Foundation on a thread and shut them down on drop.

use std::marker::PhantomData;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, COINIT_MULTITHREADED, CoInitializeEx,
    CoUninitialize,
};

use crate::error::{Context, Result};

/// Joins the calling thread to the multithreaded COM apartment until dropped.
///
/// The guard is `!Send`: COM requires `CoUninitialize` on the thread that initialised it.
#[derive(Debug)]
#[must_use = "COM is uninitialised as soon as the guard is dropped"]
pub struct ComApartment {
    _not_send: PhantomData<*const ()>,
}

impl ComApartment {
    /// Initialises COM for this thread in a single-threaded apartment, as some shell
    /// objects (`IFileOperation`) require.
    pub fn init_sta() -> Result<Self> {
        // SAFETY: as in `init_mta`; S_FALSE (already an STA) is balanced the same way.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
            .ok()
            .context("CoInitializeEx")?;
        Ok(Self {
            _not_send: PhantomData,
        })
    }

    pub fn init_mta() -> Result<Self> {
        // SAFETY: the reserved pointer must be null (None). A success (including S_FALSE
        // when the thread was already in the MTA) is balanced by CoUninitialize in Drop on
        // this same thread, which `!Send` guarantees.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .context("CoInitializeEx")?;
        Ok(Self {
            _not_send: PhantomData,
        })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: balanced with the successful CoInitializeEx in `init_mta` on this thread.
        unsafe { CoUninitialize() };
    }
}

/// Keeps the Media Foundation platform started until dropped.
///
/// `MFStartup` is reference counted, so holding one of these in `main` for the life of
/// the process is enough; worker threads only need a [`ComApartment`].
#[derive(Debug)]
#[must_use = "Media Foundation shuts down as soon as the guard is dropped"]
pub struct MediaFoundation {
    _private: (),
}

impl MediaFoundation {
    pub fn start() -> Result<Self> {
        // SAFETY: plain call with constant arguments; balanced by MFShutdown in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.context("MFStartup")?;
        Ok(Self { _private: () })
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        // SAFETY: balanced with the successful MFStartup in `start`.
        if let Err(error) = unsafe { MFShutdown() } {
            tracing::warn!(%error, "MFShutdown failed");
        }
    }
}
