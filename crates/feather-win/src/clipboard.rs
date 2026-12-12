// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Putting a picture on the clipboard, so a screenshot can be pasted straight away.

use feather_core::picture::Frame;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_DIB;

use crate::error::{Context, Error, Result};

/// Replaces the clipboard's contents with `frame`, as a bitmap any program can paste.
pub fn set_image(frame: &Frame) -> Result<()> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let row = width * 4;
    if frame.bgra.len() != row * height || row == 0 {
        return Err(Error::Explained("the frame is not the size it says"));
    }
    let header = BITMAPINFOHEADER {
        biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
        biWidth: i32::try_from(frame.width).unwrap_or(i32::MAX),
        // Positive: rows run bottom to top, the only order every program reads.
        biHeight: i32::try_from(frame.height).unwrap_or(i32::MAX),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let header_bytes = size_of::<BITMAPINFOHEADER>();
    let total = header_bytes + frame.bgra.len();
    // SAFETY: a plain allocation; the handle is freed below unless the clipboard takes it.
    let memory: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, total) }.context("GlobalAlloc")?;
    // SAFETY: `memory` is a live movable block of `total` bytes; locking gives its address.
    let base = unsafe { GlobalLock(memory) }.cast::<u8>();
    if base.is_null() {
        // SAFETY: our own block, not yet given away.
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(Error::Explained("the clipboard memory could not be locked"));
    }
    // SAFETY: the block holds `total` bytes: the header, then `height` rows of `row`
    // bytes. Source rows come from `frame.bgra`, whose length was checked above, and the
    // two never overlap.
    unsafe {
        std::ptr::copy_nonoverlapping((&raw const header).cast::<u8>(), base, header_bytes);
        for y in 0..height {
            let source = frame.bgra.as_ptr().add((height - 1 - y) * row);
            std::ptr::copy_nonoverlapping(source, base.add(header_bytes + y * row), row);
        }
        let _ = GlobalUnlock(memory);
    }
    // SAFETY: the clipboard is opened, filled and closed on this thread, in that order;
    // once SetClipboardData succeeds the block belongs to Windows.
    let placed = unsafe {
        OpenClipboard(None).context("OpenClipboard").and_then(|()| {
            let placed = EmptyClipboard()
                .and_then(|()| SetClipboardData(u32::from(CF_DIB.0), Some(HANDLE(memory.0))))
                .map(drop)
                .context("SetClipboardData");
            let _ = CloseClipboard();
            placed
        })
    };
    if placed.is_err() {
        // SAFETY: the clipboard did not take the block, so it is still ours to free.
        let _ = unsafe { GlobalFree(Some(memory)) };
    }
    placed
}
