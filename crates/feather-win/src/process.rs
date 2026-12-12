// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Process-level conveniences: one instance per user session (for the windowless recorder
//! and for the settings window, whose later launches raise the open window instead), and a
//! visible error when there is no console to print it to.

use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentProcessId, INFINITE, OpenEventW,
    SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, MB_ICONERROR, MB_OK, MessageBoxW, SW_RESTORE, SetForegroundWindow,
    ShowWindow,
};
use windows::core::{BOOL, HSTRING};

use crate::error::{Context, Result};

/// Held for as long as this process is the one recorder of the user's session.
#[derive(Debug)]
pub struct SingleInstance(HANDLE);

// SAFETY: a mutex handle is a process-wide kernel object reference, usable from any thread.
unsafe impl Send for SingleInstance {}

impl SingleInstance {
    pub fn claim(name: &str) -> Result<Option<Self>> {
        let name = HSTRING::from(format!("Local\\{name}"));
        // SAFETY: default security, not initially owned; the name outlives the call.
        let handle = unsafe { CreateMutexW(None, false, &name) }.context("CreateMutexW")?;
        // SAFETY: read immediately after the call it describes.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: our own handle to the existing mutex, closed once.
            let _ = unsafe { CloseHandle(handle) };
            return Ok(None);
        }
        Ok(Some(Self(handle)))
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: the handle from `claim`, closed exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[derive(Debug)]
pub enum Launch {
    /// This process owns the window; keep the value alive for as long as the window is open.
    First(WindowInstance),
    /// The window was already open and has been asked to come to the front; just exit.
    AlreadyOpen,
}

/// The one copy of a windowed app in this session, and the doorbell later launches ring.
#[derive(Debug)]
pub struct WindowInstance {
    _instance: SingleInstance,
    doorbell: Doorbell,
}

#[derive(Debug)]
struct Doorbell(HANDLE);

// SAFETY: an event handle is a process-wide kernel object reference, usable from any thread.
unsafe impl Send for Doorbell {}

impl Drop for Doorbell {
    fn drop(&mut self) {
        // SAFETY: our own event handle, closed exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl WindowInstance {
    /// Claims `name` for this process, or, if another process already has it, asks that one
    /// to bring its window to the front.
    pub fn claim(name: &str) -> Result<Launch> {
        let doorbell = HSTRING::from(format!("Local\\{name}-show"));
        let Some(instance) = SingleInstance::claim(name)? else {
            ring(&doorbell)?;
            return Ok(Launch::AlreadyOpen);
        };
        // SAFETY: default security, auto-reset, not signalled; the name outlives the call.
        let event =
            unsafe { CreateEventW(None, false, false, &doorbell) }.context("CreateEventW")?;
        Ok(Launch::First(Self {
            _instance: instance,
            doorbell: Doorbell(event),
        }))
    }

    /// Raises this process's window whenever a later launch rings, for as long as the
    /// process lives. The waiting thread is parked in the kernel and costs nothing.
    pub fn raise_on_request(self) -> Result<()> {
        std::thread::Builder::new()
            .name("raise-window".into())
            .spawn(move || {
                let this = self;
                loop {
                    // SAFETY: a valid event handle owned by `this`, which this thread keeps alive.
                    if unsafe { WaitForSingleObject(this.doorbell.0, INFINITE) } != WAIT_OBJECT_0 {
                        tracing::warn!("window doorbell wait failed; later launches open nothing");
                        return;
                    }
                    bring_own_window_to_front();
                }
            })
            .map(drop)
            .map_err(crate::Error::Io)
    }
}

/// Rings the open instance's doorbell. The first instance creates its event just after
/// taking the mutex, so a launch racing it retries briefly.
fn ring(doorbell: &HSTRING) -> Result<()> {
    let mut attempt = 0;
    let event = loop {
        // SAFETY: opens an existing named event; the name outlives the call.
        match unsafe {
            OpenEventW(
                EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE,
                false,
                doorbell,
            )
        } {
            Ok(event) => break event,
            Err(_) if attempt < 20 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error).context("OpenEventW"),
        }
    };
    // This process was just started by the user, so it may hand foreground rights on;
    // without that, Windows would only flash the other window's taskbar button.
    // SAFETY: plain call; failure only means the window flashes instead of coming forward.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    // SAFETY: a valid event handle opened above, closed once below.
    let rung = unsafe { SetEvent(event) }.context("SetEvent");
    // SAFETY: as above.
    let _ = unsafe { CloseHandle(event) };
    rung
}

pub fn bring_own_window_to_front() {
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only runs during this call, and the LPARAM points at `found`,
    // which outlives it and is not otherwise touched meanwhile.
    let _ = unsafe {
        EnumWindows(
            Some(own_window),
            LPARAM((&raw mut found).expose_provenance().cast_signed()),
        )
    };
    let Some(window) = found else {
        return;
    };
    // SAFETY: plain calls on a window of our own process; a stale handle makes them fail.
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        let _ = SetForegroundWindow(window);
    }
}

unsafe extern "system" fn own_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut pid = 0;
    // SAFETY: plain queries on a handle EnumWindows just gave us.
    let (visible, owned) = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        (
            IsWindowVisible(hwnd).as_bool(),
            GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()),
        )
    };
    // SAFETY: plain call.
    if pid != unsafe { GetCurrentProcessId() } || !visible || owned {
        return true.into();
    }
    // SAFETY: `lparam` is the `&mut Option<HWND>` from `bring_own_window_to_front`, valid for
    // the whole enumeration, which calls us on its own thread one call at a time.
    let found = unsafe {
        &mut *std::ptr::with_exposed_provenance_mut::<Option<HWND>>(lparam.0.cast_unsigned())
    };
    *found = Some(hwnd);
    false.into()
}

/// Whether process `process_id` runs elevated (as administrator) while this one does not.
/// `None` when it cannot be told. An elevated process often refuses to be queried at all,
/// so a refusal while we are not elevated counts as elevated.
#[must_use]
pub fn elevated_beyond_us(process_id: u32) -> Option<bool> {
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn token_elevated(process: HANDLE) -> Option<bool> {
        let mut token = HANDLE::default();
        // SAFETY: `process` is a valid process handle; `token` is a valid out pointer.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }.ok()?;
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        // SAFETY: the buffer is a TOKEN_ELEVATION of the size passed.
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(4),
                &raw mut returned,
            )
        };
        // SAFETY: our own token handle, closed once.
        let _ = unsafe { CloseHandle(token) };
        read.ok()?;
        Some(elevation.TokenIsElevated != 0)
    }

    // SAFETY: the pseudo-handle of this process needs no closing.
    if token_elevated(unsafe { GetCurrentProcess() })? {
        return Some(false);
    }
    // SAFETY: limited query rights; the handle is closed below.
    let Ok(process) =
        (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) })
    else {
        return Some(true);
    };
    let elevated = token_elevated(process).unwrap_or(true);
    // SAFETY: our own handle, closed once.
    let _ = unsafe { CloseHandle(process) };
    Some(elevated)
}

/// Keeps Windows from showing a "stopped working" dialog if this process crashes; for a
/// probe child whose crash is an expected answer.
pub fn no_crash_dialogs() {
    use windows::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    };
    // SAFETY: plain call that sets this process's error mode.
    unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
}

/// Shows a blocking error dialog. For failures the user must see in an app without a
/// console window.
pub fn show_error(title: &str, text: &str) {
    // SAFETY: owner-less message box; both strings outlive the call.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            &HSTRING::from(title),
            MB_OK | MB_ICONERROR,
        );
    }
}
