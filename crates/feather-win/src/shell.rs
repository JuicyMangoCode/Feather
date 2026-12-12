// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Clip file operations the way Explorer does them: delete to the Recycle Bin, rename
//! without ever overwriting.

use std::path::Path;
use std::sync::mpsc;

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_SHARING_VIOLATION,
};
use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IShellItem,
    SHCreateItemFromParsingName,
};
use windows::core::HSTRING;

use crate::com::ComApartment;
use crate::error::{Context, Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deleted {
    /// The file is in the Recycle Bin (or, if it was too big for the bin, deleted after
    /// Windows asked and you agreed).
    Done,
    /// You said no when Windows asked to delete it for good; the file is still there.
    Kept,
}

/// Moves `path` to the Recycle Bin, the way Explorer's Delete does: undoable from the bin.
/// If the bin can't take it (bigger than the bin's limit), Windows itself asks before
/// deleting it for good. Runs on its own thread, since the shell needs a single-threaded
/// COM apartment; blocks until done.
pub fn recycle(path: &Path) -> Result<Deleted> {
    let path = path.to_owned();
    let (done, result) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("recycle".into())
        .spawn(move || {
            let _ = done.send(recycle_here(&path));
        })?;
    result
        .recv()
        .unwrap_or(Err(Error::Explained("the delete stopped unexpectedly")))
}

fn recycle_here(path: &Path) -> Result<Deleted> {
    let _com = ComApartment::init_sta()?;
    // SAFETY: a COM class id and interface from the SDK, in an initialised apartment.
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }.context("FileOperation")?;
    // SAFETY: plain calls on a live object. RECYCLEONDELETE with ALLOWUNDO sends to the
    // bin; NOCONFIRMATION skips "are you sure", but WANTNUKEWARNING still asks before
    // anything is deleted for good.
    unsafe {
        operation
            .SetOperationFlags(
                FOF_ALLOWUNDO
                    | FOF_NOCONFIRMATION
                    | FOF_WANTNUKEWARNING
                    | FOF_SILENT
                    | FOF_NOERRORUI
                    | FOFX_RECYCLEONDELETE
                    | FOFX_EARLYFAILURE,
            )
            .context("IFileOperation::SetOperationFlags")?;
    }
    // SAFETY: a path string that outlives the call; no bind context.
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None) }
        .map_err(|e| friendly(&e, "finding the clip"))?;
    // SAFETY: live objects; no progress sink.
    unsafe {
        operation
            .DeleteItem(&item, None)
            .context("IFileOperation::DeleteItem")?;
        operation
            .PerformOperations()
            .map_err(|e| friendly(&e, "moving the clip to the Recycle Bin"))?;
    }
    // SAFETY: plain query after the operations ran.
    let aborted = unsafe { operation.GetAnyOperationsAborted() }
        .context("IFileOperation::GetAnyOperationsAborted")?;
    Ok(if aborted.as_bool() || path.exists() {
        Deleted::Kept
    } else {
        Deleted::Done
    })
}

/// Renames `from` to `to` in place. Never replaces an existing file: a clip of that name
/// already there is an error.
pub fn rename(from: &Path, to: &Path) -> Result<()> {
    // SAFETY: two path strings that outlive the call; no flags, so an existing target
    // makes the call fail instead of being replaced.
    unsafe { MoveFileExW(&HSTRING::from(from), &HSTRING::from(to), MOVE_FILE_FLAGS(0)) }
        .map_err(|e| friendly(&e, "renaming the clip"))
}

fn friendly(error: &windows::core::Error, doing: &'static str) -> Error {
    let code = error.code();
    let message = if code == ERROR_SHARING_VIOLATION.to_hresult() {
        "the clip is open in another program; close it there and try again"
    } else if code == ERROR_ALREADY_EXISTS.to_hresult() || code == ERROR_FILE_EXISTS.to_hresult() {
        "a clip with that name already exists"
    } else if code == ERROR_FILE_NOT_FOUND.to_hresult() {
        "the clip isn't there any more"
    } else if code == ERROR_ACCESS_DENIED.to_hresult() {
        "Windows denied access to the clip"
    } else {
        return Error::Windows {
            context: doing,
            source: error.clone(),
        };
    };
    Error::Explained(message)
}
