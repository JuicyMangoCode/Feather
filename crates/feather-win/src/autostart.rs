// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Starting with Windows: the user's `Run` key, and Task Manager's on/off mark for it.
//!
//! Everything is per user (`HKEY_CURRENT_USER`), so no admin rights are involved.

use std::path::Path;

use feather_core::autostart::{StartWithWindows, VALUE_NAME, approved, command_line, up_to_date};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_BINARY, REG_ROUTINE_FLAGS, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::HSTRING;

use crate::error::{Error, Result};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Where things stand for `exe`. An entry pointing at another copy of Feather counts as on:
/// [`repoint`] fixes it when this copy starts.
pub fn state() -> Result<StartWithWindows> {
    state_of(VALUE_NAME)
}

fn state_of(name: &str) -> Result<StartWithWindows> {
    if read_command(name)?.is_none() {
        return Ok(StartWithWindows::Off);
    }
    let mark = read(APPROVED_KEY, name, RRF_RT_REG_BINARY)?;
    Ok(if approved(mark.as_deref()) {
        StartWithWindows::On
    } else {
        StartWithWindows::DisabledInTaskManager
    })
}

/// Registers `exe` to start at sign-in. Turning it on here is an explicit choice, so a
/// "disabled" mark Task Manager left behind is cleared too.
pub fn enable(exe: &Path) -> Result<()> {
    let command = HSTRING::from(command_line(exe));
    let bytes = (command.len() + 1) * size_of::<u16>();
    // SAFETY: HKCU is a predefined key; the strings outlive the call and `bytes` covers
    // the command and its terminating NUL.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(VALUE_NAME),
            REG_SZ.0,
            Some(command.as_ptr().cast()),
            u32::try_from(bytes).unwrap_or(u32::MAX),
        )
    };
    check(status, "RegSetKeyValueW (Run)")?;
    delete(APPROVED_KEY, VALUE_NAME)
}

pub fn disable() -> Result<()> {
    delete(RUN_KEY, VALUE_NAME)?;
    delete(APPROVED_KEY, VALUE_NAME)
}

/// If Feather is registered but the entry isn't what it would write now (the folder was
/// moved, or the entry is from before starting in the background), rewrites it for `exe`.
/// Returns whether it changed anything.
pub fn repoint(exe: &Path) -> Result<bool> {
    match read_command(VALUE_NAME)? {
        Some(command) if !up_to_date(&command, exe) => {
            let mark = read(APPROVED_KEY, VALUE_NAME, RRF_RT_REG_BINARY)?;
            enable(exe)?;
            // Keep the user's Task Manager choice: moving the folder is not a vote.
            if let Some(mark) = mark.filter(|m| !approved(Some(m))) {
                write_binary(APPROVED_KEY, VALUE_NAME, &mark)?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn read_command(name: &str) -> Result<Option<String>> {
    Ok(read(RUN_KEY, name, RRF_RT_REG_SZ)?.map(|bytes| {
        let wide: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .take_while(|&unit| unit != 0)
            .collect();
        String::from_utf16_lossy(&wide)
    }))
}

/// The raw bytes of value `name` under `key`, or `None` if the key or value does not exist.
fn read(key: &str, name: &str, kind: REG_ROUTINE_FLAGS) -> Result<Option<Vec<u8>>> {
    let key = HSTRING::from(key);
    let name = HSTRING::from(name);
    let mut buffer = vec![0u8; 512];
    loop {
        let mut size = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // SAFETY: HKCU is a predefined key; the strings outlive the call; `buffer` is
        // writable for `size` bytes and `size` is updated with the bytes needed or written.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &key,
                &name,
                kind,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&raw mut size),
            )
        };
        match status {
            ERROR_SUCCESS => {
                buffer.truncate(size as usize);
                return Ok(Some(buffer));
            }
            ERROR_FILE_NOT_FOUND => return Ok(None),
            ERROR_MORE_DATA => buffer.resize(size as usize, 0),
            other => return check(other, "RegGetValueW").map(|()| None),
        }
    }
}

fn write_binary(key: &str, name: &str, data: &[u8]) -> Result<()> {
    // SAFETY: as in `enable`; `data` is valid for its length.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            REG_BINARY.0,
            Some(data.as_ptr().cast()),
            u32::try_from(data.len()).unwrap_or(u32::MAX),
        )
    };
    check(status, "RegSetKeyValueW (StartupApproved)")
}

fn delete(key: &str, name: &str) -> Result<()> {
    // SAFETY: HKCU is a predefined key; both strings outlive the call.
    let status =
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name)) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check(status, "RegDeleteKeyValueW")
}

fn check(status: WIN32_ERROR, what: &'static str) -> Result<()> {
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(Error::Windows {
            context: what,
            source: windows::core::Error::from_hresult(status.to_hresult()),
        })
    }
}
