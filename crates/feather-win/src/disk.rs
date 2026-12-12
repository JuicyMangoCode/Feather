// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Free space on the drive that holds a folder.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::PCWSTR;

use crate::error::{Context, Result};

/// Bytes available to this user on the drive holding `dir` (quotas included).
///
/// `dir` must exist; it can be any folder on the drive, including a mounted folder or a
/// network share.
pub fn free_bytes(dir: &Path) -> Result<u64> {
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the out pointer is a valid
    // u64 and the two optional totals are not requested.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&raw mut available), None, None) }
        .context("GetDiskFreeSpaceExW")?;
    Ok(available)
}
