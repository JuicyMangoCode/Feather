// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The notification-area (tray) icon: the recorder's only always-present UI.
//!
//! A hidden window on its own thread owns the icon. Left-click opens settings; the
//! right-click menu saves a clip, opens the clips folder, opens settings or quits. The icon
//! is a red dot while recording and a grey ring while waiting, drawn at runtime at the
//! size Windows uses for tray icons, so it is sharp at any display scale.
//!
//! It also handles two things a windowless app would otherwise miss: Explorer restarting
//! (the icon is added again when the taskbar comes back) and Windows signing out (the
//! recorder is asked to quit cleanly before the process is ended).

use std::cell::Cell;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NONE, NIIF_NOSOUND, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, HICON, IMAGE_ICON, LR_DEFAULTCOLOR, LoadImageW, MF_SEPARATOR, MF_STRING,
    MSG, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SM_CXSMICON,
    SetForegroundWindow, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_NULL, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{PCWSTR, w};

use crate::error::{Context, Error, Result};

const WM_TRAY: u32 = WM_APP + 1;
const WM_TRAY_UPDATE: u32 = WM_APP + 2;
const ICON_ID: u32 = 1;
const MENU_SAVE: usize = 1;
const MENU_CLIPS: usize = 2;
const MENU_SETTINGS: usize = 3;
const MENU_QUIT: usize = 4;
/// Icon resource ids, as in `assets/feather.rc`: the app icon (also the tray's idle icon)
/// and the tray icon while recording.
const APP_ICON: u16 = 1;
const RECORDING_ICON: u16 = 2;
const MENU_RECORD: usize = 5;
/// How long a sign-out waits for the recorder to finish a save before Windows ends us.
const END_SESSION_GRACE: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    SaveClip,
    ToggleRecording,
    OpenClips,
    OpenSettings,
    Quit,
    /// The user locked the PC (or switched user): stop capturing until it is unlocked.
    SessionLocked,
    SessionUnlocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayState {
    Waiting,
    Recording,
}

#[derive(Debug)]
struct Notification {
    title: String,
    text: String,
    warning: bool,
}

#[derive(Debug)]
struct Pending {
    state: TrayState,
    long_recording: bool,
    tip: String,
    notification: Option<Notification>,
}

#[derive(Debug)]
pub struct Tray {
    window: usize,
    pending: Arc<Mutex<Pending>>,
    thread: Option<JoinHandle<()>>,
}

impl Tray {
    pub fn spawn(actions: Sender<TrayAction>) -> Result<Self> {
        let pending = Arc::new(Mutex::new(Pending {
            state: TrayState::Waiting,
            long_recording: false,
            tip: String::from("Feather"),
            notification: None,
        }));
        let (ready_tx, ready_rx) = bounded::<Result<usize>>(1);
        let thread = std::thread::Builder::new().name("tray".into()).spawn({
            let pending = Arc::clone(&pending);
            move || run_window(actions, pending, &ready_tx)
        })?;
        let window = match ready_rx.recv() {
            Ok(Ok(window)) => window,
            Ok(Err(error)) => {
                let _ = thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(Error::ThreadPanicked("tray"));
            }
        };
        Ok(Self {
            window,
            pending,
            thread: Some(thread),
        })
    }

    /// Updates the icon, its tooltip (at most 127 characters are shown) and whether the
    /// menu offers to stop a long recording.
    pub fn set(&self, state: TrayState, long_recording: bool, tip: &str) {
        {
            let mut pending = self.pending.lock();
            pending.state = state;
            pending.long_recording = long_recording;
            tip.clone_into(&mut pending.tip);
        }
        self.post(WM_TRAY_UPDATE);
    }

    /// Shows a notification from the icon. With `warning`, it carries the warning icon.
    pub fn notify(&self, title: &str, text: &str, warning: bool) {
        self.pending.lock().notification = Some(Notification {
            title: title.to_owned(),
            text: text.to_owned(),
            warning,
        });
        self.post(WM_TRAY_UPDATE);
    }

    fn post(&self, message: u32) {
        let hwnd = HWND(std::ptr::without_provenance_mut(self.window));
        // SAFETY: posting a message with no pointers to our own window; if the window is
        // already gone the call just fails.
        if let Err(error) = unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) } {
            tracing::debug!(%error, "posting to the tray window");
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(WM_CLOSE);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("tray thread panicked");
        }
    }
}

/// Everything the window procedure needs. Only ever borrowed shared: `TrackPopupMenu` runs
/// a nested message loop that re-enters the window procedure, so no `&mut` may exist.
struct WindowState {
    actions: Sender<TrayAction>,
    pending: Arc<Mutex<Pending>>,
    recording_icon: HICON,
    waiting_icon: HICON,
    taskbar_created: u32,
    shown: Cell<TrayState>,
}

fn run_window(
    actions: Sender<TrayAction>,
    pending: Arc<Mutex<Pending>>,
    ready: &Sender<Result<usize>>,
) {
    let state = match create_state(actions, pending) {
        Ok(state) => state,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let hwnd = match create_window(&state) {
        Ok(hwnd) => hwnd,
        Err(error) => {
            let _ = ready.send(Err(error));
            destroy_icons(&state);
            return;
        }
    };
    let _ = ready.send(Ok(hwnd.0.addr()));

    let mut message = MSG::default();
    // SAFETY: standard message loop for windows owned by this thread.
    unsafe {
        while GetMessageW(&raw mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
    }
    // The window is destroyed by now (WM_CLOSE → DestroyWindow → WM_DESTROY → quit), so
    // nothing refers to `state` any more.
    destroy_icons(&state);
}

fn create_state(
    actions: Sender<TrayAction>,
    pending: Arc<Mutex<Pending>>,
) -> Result<Box<WindowState>> {
    // SAFETY: plain query.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
    let recording_icon = load_icon(size, TrayState::Recording)?;
    let waiting_icon = load_icon(size, TrayState::Waiting)?;
    // SAFETY: registers (or looks up) a system-wide message id from a constant string.
    let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    Ok(Box::new(WindowState {
        actions,
        pending,
        recording_icon,
        waiting_icon,
        taskbar_created,
        shown: Cell::new(TrayState::Waiting),
    }))
}

fn create_window(state: &WindowState) -> Result<HWND> {
    // SAFETY: the handle of our own executable.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .context("GetModuleHandleW")?
        .into();
    let class = w!("feather-tray");
    let class_info = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `class_info` is complete and outlives the call. Registering twice (a second
    // tray in one process) fails harmlessly and creation below still finds the class.
    unsafe { RegisterClassExW(&raw const class_info) };
    // SAFETY: a plain, never-shown top-level window (not message-only: those do not receive
    // the TaskbarCreated broadcast).
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Feather"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .context("CreateWindowExW (tray)")?;
    // SAFETY: stores a pointer to `state`, which outlives the window: the message loop in
    // `run_window` only returns after the window is destroyed.
    unsafe {
        SetWindowLongPtrW(
            hwnd,
            GWLP_USERDATA,
            std::ptr::from_ref(state).expose_provenance().cast_signed(),
        )
    };
    add_icon(hwnd, state);
    // SAFETY: our own window; unregistered in WM_DESTROY.
    if let Err(error) = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } {
        tracing::warn!(%error, "lock notifications unavailable; recording continues while locked");
    }
    Ok(hwnd)
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: GWLP_USERDATA is zero until `create_window` stores the state pointer, and the
    // state outlives the window (see `run_window`). Only shared references are made.
    let state = unsafe {
        let raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        std::ptr::with_exposed_provenance::<WindowState>(raw.cast_unsigned()).as_ref()
    };
    let Some(state) = state else {
        // SAFETY: default handling for messages before the state is attached.
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };
    match message {
        WM_TRAY => {
            let event = u32::try_from(lparam.0 & 0xffff).unwrap_or(0);
            if event == WM_CONTEXTMENU {
                show_menu(hwnd, state, wparam);
            } else if event == NIN_SELECT || event == NIN_SELECT | NINF_KEY {
                let _ = state.actions.send(TrayAction::OpenSettings);
            }
            LRESULT(0)
        }
        WM_TRAY_UPDATE => {
            apply_pending(hwnd, state);
            LRESULT(0)
        }
        WM_ENDSESSION if wparam.0 != 0 => {
            // Windows ends the process once this returns; give the recorder time to stop.
            let _ = state.actions.send(TrayAction::Quit);
            std::thread::sleep(END_SESSION_GRACE);
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: our own window, on its own thread.
            if let Err(error) = unsafe { DestroyWindow(hwnd) } {
                tracing::debug!(%error, "DestroyWindow (tray)");
            }
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            let change = u32::try_from(wparam.0).unwrap_or(0);
            if change == WTS_SESSION_LOCK {
                let _ = state.actions.send(TrayAction::SessionLocked);
            } else if change == WTS_SESSION_UNLOCK {
                let _ = state.actions.send(TrayAction::SessionUnlocked);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: registered in `create_window` for this window.
            let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
            remove_icon(hwnd);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        m if m == state.taskbar_created => {
            add_icon(hwnd, state);
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: ICON_ID,
        ..Default::default()
    }
}

fn add_icon(hwnd: HWND, state: &WindowState) {
    let (tray_state, tip) = {
        let pending = state.pending.lock();
        (pending.state, pending.tip.clone())
    };
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon_for(state, tray_state);
    copy_wide(&mut data.szTip, &tip);
    data.Anonymous = NOTIFYICONDATAW_0 {
        uVersion: NOTIFYICON_VERSION_4,
    };
    // SAFETY: `data` is complete and valid for each call.
    let added = unsafe {
        Shell_NotifyIconW(NIM_ADD, &raw const data).as_bool()
            && Shell_NotifyIconW(NIM_SETVERSION, &raw const data).as_bool()
    };
    if added {
        state.shown.set(tray_state);
    } else {
        tracing::warn!("could not add the tray icon");
    }
}

fn apply_pending(hwnd: HWND, state: &WindowState) {
    let (tray_state, tip, notification) = {
        let mut pending = state.pending.lock();
        (
            pending.state,
            pending.tip.clone(),
            pending.notification.take(),
        )
    };
    let mut data = icon_data(hwnd);
    data.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
    data.hIcon = icon_for(state, tray_state);
    copy_wide(&mut data.szTip, &tip);
    if let Some(notification) = notification {
        data.uFlags |= NIF_INFO;
        copy_wide(&mut data.szInfoTitle, &notification.title);
        copy_wide(&mut data.szInfo, &notification.text);
        data.dwInfoFlags = if notification.warning {
            NIIF_WARNING
        } else {
            NIIF_NONE | NIIF_NOSOUND
        };
    }
    // SAFETY: `data` is complete and valid for the call.
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) }.as_bool() {
        state.shown.set(tray_state);
    }
}

fn remove_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    // SAFETY: `data` identifies our icon; removing an absent icon fails harmlessly.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
}

fn show_menu(hwnd: HWND, state: &WindowState, anchor: WPARAM) {
    // Version 4 passes the anchor point in wparam: x in the low word, y in the high word.
    let x = i32::from(i16::from_ne_bytes(
        u16::try_from(anchor.0 & 0xffff).unwrap_or(0).to_ne_bytes(),
    ));
    let y = i32::from(i16::from_ne_bytes(
        u16::try_from((anchor.0 >> 16) & 0xffff)
            .unwrap_or(0)
            .to_ne_bytes(),
    ));
    let recording = state.shown.get() == TrayState::Recording;
    let long_recording = state.pending.lock().long_recording;
    // SAFETY: a menu we create, show and destroy within this call, on the window's thread.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let save = if recording {
            w!("Save clip")
        } else {
            w!("Save clip (not recording)")
        };
        let record = if long_recording {
            w!("Stop recording")
        } else {
            w!("Record until stopped")
        };
        let built = AppendMenuW(menu, MF_STRING, MENU_SAVE, save)
            .and_then(|()| AppendMenuW(menu, MF_STRING, MENU_RECORD, record))
            .and_then(|()| AppendMenuW(menu, MF_STRING, MENU_CLIPS, w!("Open clips folder")))
            .and_then(|()| AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings")))
            .and_then(|()| AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()))
            .and_then(|()| AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Quit Feather")));
        let _ = SetForegroundWindow(hwnd);
        let chosen = if built.is_ok() {
            TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                x,
                y,
                None,
                hwnd,
                None,
            )
            .0
        } else {
            0
        };
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        chosen
    };
    let action = match usize::try_from(chosen).unwrap_or(0) {
        MENU_SAVE => TrayAction::SaveClip,
        MENU_RECORD => TrayAction::ToggleRecording,
        MENU_CLIPS => TrayAction::OpenClips,
        MENU_SETTINGS => TrayAction::OpenSettings,
        MENU_QUIT => TrayAction::Quit,
        _ => return,
    };
    let _ = state.actions.send(action);
}

fn icon_for(state: &WindowState, tray_state: TrayState) -> HICON {
    match tray_state {
        TrayState::Recording => state.recording_icon,
        TrayState::Waiting => state.waiting_icon,
    }
}

fn destroy_icons(state: &WindowState) {
    for icon in [state.recording_icon, state.waiting_icon] {
        // SAFETY: icons we created and no longer show.
        let _ = unsafe { DestroyIcon(icon) };
    }
}

/// The tray icon for `state` at `size` pixels, from this executable's icon resources
/// (see `assets/feather.rc`). Windows picks the drawing made for that size when there is
/// one and scales the nearest otherwise.
fn load_icon(size: i32, state: TrayState) -> Result<HICON> {
    let id = match state {
        TrayState::Waiting => APP_ICON,
        TrayState::Recording => RECORDING_ICON,
    };
    // SAFETY: the handle of our own executable.
    let instance: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .context("GetModuleHandleW")?
        .into();
    // SAFETY: a resource id passed as MAKEINTRESOURCE; the icon is ours to destroy (not
    // LR_SHARED), which `destroy_icons` does.
    let handle = unsafe {
        LoadImageW(
            Some(instance),
            PCWSTR(usize::from(id) as *const u16),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
    }
    .context("LoadImageW (tray icon)")?;
    Ok(HICON(handle.0))
}

fn copy_wide(field: &mut [u16], text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let count = units.len().min(field.len().saturating_sub(1));
    field[..count].copy_from_slice(&units[..count]);
    field[count] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Square sizes in an `.ico` file, from its directory (a width byte of 0 means 256).
    fn ico_sizes(bytes: &[u8]) -> Vec<u32> {
        assert_eq!(&bytes[..4], &[0, 0, 1, 0], "an icon file");
        let count = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
        (0..count)
            .map(|i| {
                let entry = &bytes[6 + i * 16..6 + i * 16 + 16];
                assert_eq!(entry[0], entry[1], "square");
                if entry[0] == 0 {
                    256
                } else {
                    u32::from(entry[0])
                }
            })
            .collect()
    }

    #[test]
    fn the_embedded_icons_cover_every_size_windows_asks_for() {
        let mut app = ico_sizes(include_bytes!("../../../assets/feather.ico"));
        app.sort_unstable();
        assert_eq!(app, [16, 20, 24, 32, 40, 48, 64, 128, 256]);
        let mut recording = ico_sizes(include_bytes!("../../../assets/feather-recording.ico"));
        recording.sort_unstable();
        assert_eq!(recording, [16, 20, 24, 32, 40, 48, 64]);
    }

    #[test]
    fn wide_fields_truncate_and_terminate() {
        let mut field = [7_u16; 4];
        copy_wide(&mut field, "abcdef");
        assert_eq!(field, [97, 98, 99, 0]);
    }
}
