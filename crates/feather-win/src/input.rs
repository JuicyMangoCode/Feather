// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Global hotkeys through Raw Input.
//!
//! A hidden message-only window registers for the keyboard and the mouse with
//! `RIDEV_INPUTSINK`, so Windows sends it a copy of every key and button while another
//! window (the game) has focus. Raw Input only observes: the game still gets the key,
//! so a hotkey never steals F8 from a console. There is no hook and nothing injected into
//! other processes. Matching and picking keys are `feather_core::hotkey`'s; this module
//! only turns `WM_INPUT` into its [`Input`]s.
//!
//! As with any input, a window running as administrator in front can't be heard from a
//! normal process; such a game can't be recorded without running Feather as
//! administrator either.

use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, bounded};
use feather_core::hotkey::{
    Change, Held, Hotkey, Input, Modifiers, MouseButton, Pick, pick, picking,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RI_KEY_BREAK, RegisterClassExW,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

use crate::error::{Error, Result};

const GENERIC_DESKTOP: u16 = 1;
const MOUSE: u16 = 2;
const KEYBOARD: u16 = 6;

const MOUSE_BUTTONS: [(u16, u16, MouseButton); 5] = [
    (0x0001, 0x0002, MouseButton::Left),
    (0x0004, 0x0008, MouseButton::Right),
    (0x0010, 0x0020, MouseButton::Middle),
    (0x0040, 0x0080, MouseButton::Back),
    (0x0100, 0x0200, MouseButton::Forward),
];

/// The virtual-key code raw input reports for the hidden halves of escaped sequences.
const FAKE_KEY: u16 = 0xFF;

#[derive(Debug, Default)]
struct Shared {
    bindings: Vec<(Hotkey, Sender<()>)>,
    /// Set while a key is being picked in settings: presses go here, and hotkeys rest.
    picking: Option<Sender<Pick>>,
}

#[derive(Debug)]
pub struct KeyListener {
    shared: Arc<Mutex<Shared>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl KeyListener {
    pub fn spawn() -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (ready_tx, ready_rx) = bounded::<Result<u32>>(1);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("input".into())
            .spawn(move || listen(&thread_shared, &ready_tx))?;
        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                shared,
                thread_id,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::ThreadPanicked("input"))
            }
        }
    }

    /// Replaces the hotkeys: a press of each sends `()` on its sender. A full sender
    /// means a press is already waiting; the extra one is dropped.
    pub fn bind(&self, bindings: Vec<(Hotkey, Sender<()>)>) {
        self.lock().bindings = bindings;
    }

    /// Sends every step of picking a key to `updates` instead of firing hotkeys, until
    /// [`stop_picking`](Self::stop_picking).
    pub fn start_picking(&self, updates: Sender<Pick>) {
        self.lock().picking = Some(updates);
    }

    pub fn stop_picking(&self) {
        self.lock().picking = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        // The state is replaced whole, so a panic mid-update can't leave it half-written.
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for KeyListener {
    fn drop(&mut self) {
        // The queue exists (the thread peeked before reporting ready), so this only fails
        // if the thread already exited.
        for _ in 0..3 {
            // SAFETY: posting a message with no pointers to a thread id we own.
            if unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("input thread panicked");
        }
    }
}

fn listen(shared: &Mutex<Shared>, ready: &Sender<Result<u32>>) {
    let window = match open_window() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let devices = |flags, target| {
        [KEYBOARD, MOUSE].map(|usage| RAWINPUTDEVICE {
            usUsagePage: GENERIC_DESKTOP,
            usUsage: usage,
            dwFlags: flags,
            hwndTarget: target,
        })
    };
    let size = u32::try_from(size_of::<RAWINPUTDEVICE>()).unwrap_or(0);
    // SAFETY: the array outlives the call and `size` is its element size.
    if let Err(source) = unsafe { RegisterRawInputDevices(&devices(RIDEV_INPUTSINK, window), size) }
    {
        // SAFETY: our own window, on the thread that created it.
        let _ = unsafe { DestroyWindow(window) };
        let _ = ready.send(Err(Error::Windows {
            context: "RegisterRawInputDevices",
            source,
        }));
        return;
    }

    let mut message = MSG::default();
    // Forces the thread's message queue to exist before anyone posts WM_QUIT to it.
    // SAFETY: valid out pointer; no removal.
    let _ = unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: no arguments.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    let mut held = Held::default();
    loop {
        // SAFETY: valid out pointer; this thread's messages.
        let status = unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0;
        if status <= 0 {
            break;
        }
        if message.message == WM_INPUT {
            for input in read(HRAWINPUT(message.lParam.0 as *mut _)) {
                handle(shared, &mut held, input);
            }
        }
        // WM_INPUT must reach DefWindowProc, which frees the system's copy.
        // SAFETY: a message just received on this thread.
        unsafe { DispatchMessageW(&raw const message) };
    }

    // SAFETY: removing this process's registrations; no target window with RIDEV_REMOVE.
    let _ = unsafe { RegisterRawInputDevices(&devices(RIDEV_REMOVE, HWND::default()), size) };
    // SAFETY: our own window, on the thread that created it.
    let _ = unsafe { DestroyWindow(window) };
}

/// A message-only window: it never shows and only receives what is sent to it.
fn open_window() -> Result<HWND> {
    let windows_error = |context| move |source| Error::Windows { context, source };
    // SAFETY: the current module's handle; no strings involved.
    let instance =
        unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(windows_error("GetModuleHandleW"))?;
    let class = w!("feather-input");
    let class_info = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `class_info` is complete and outlives the call. Registering twice (a second
    // listener in one process) fails harmlessly and creation below still finds the class.
    unsafe { RegisterClassExW(&raw const class_info) };
    // SAFETY: a message-only window of the class above; nothing is passed by pointer.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Feather input"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(windows_error("CreateWindowExW (input)"))
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: forwarding the arguments Windows gave us, unchanged.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn read(handle: HRAWINPUT) -> Vec<Input> {
    let mut raw = RAWINPUT::default();
    let mut size = u32::try_from(size_of::<RAWINPUT>()).unwrap_or(0);
    let header = u32::try_from(size_of::<RAWINPUTHEADER>()).unwrap_or(0);
    // SAFETY: `raw` is a whole RAWINPUT and `size` says so; keyboard and mouse input
    // always fit one (only HID input can be longer, and none is registered). On a size
    // problem the call fails and nothing is read.
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some((&raw mut raw).cast()),
            &raw mut size,
            header,
        )
    };
    if read == u32::MAX || read == 0 {
        return Vec::new();
    }
    match raw.header.dwType {
        kind if kind == RIM_TYPEKEYBOARD.0 => {
            // SAFETY: the header says this is keyboard input.
            let keyboard = unsafe { raw.data.keyboard };
            if keyboard.VKey == FAKE_KEY || keyboard.VKey > 0xFF {
                return Vec::new();
            }
            let code = u8::try_from(keyboard.VKey).unwrap_or(0);
            let released = u32::from(keyboard.Flags) & RI_KEY_BREAK != 0;
            vec![if released {
                Input::KeyUp(code)
            } else {
                Input::KeyDown(code)
            }]
        }
        kind if kind == RIM_TYPEMOUSE.0 => {
            // SAFETY: the header says this is mouse input; the button flags are the low
            // half of the button union.
            let flags = unsafe { raw.data.mouse.Anonymous.Anonymous.usButtonFlags };
            let mut inputs = Vec::new();
            for (down, up, button) in MOUSE_BUTTONS {
                if flags & down != 0 {
                    inputs.push(Input::MouseDown(button));
                }
                if flags & up != 0 {
                    inputs.push(Input::MouseUp(button));
                }
            }
            inputs
        }
        _ => Vec::new(),
    }
}

fn handle(shared: &Mutex<Shared>, held: &mut Held, input: Input) {
    let mut change = held.apply(input, Instant::now());
    if let Change::Pressed(trigger, modifiers) = change
        && !modifiers.is_empty()
    {
        // A release can be missed (the lock screen takes the keyboard): trust only what
        // Windows says is still down.
        let actual = modifiers_down();
        held.correct(actual);
        change = Change::Pressed(trigger, modifiers.and(actual));
    }
    let state = shared.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(updates) = &state.picking {
        if let Some(step) = picking(change) {
            let _ = updates.try_send(step);
        }
        return;
    }
    if let Change::Pressed(trigger, modifiers) = change
        && let Some(pressed) = pick(&state.bindings, trigger, modifiers)
    {
        let _ = pressed.try_send(());
    }
}

fn modifiers_down() -> Modifiers {
    let down = |key: u16| {
        // SAFETY: no pointers; the high bit means the key is down.
        let state = unsafe { GetAsyncKeyState(i32::from(key)) };
        state < 0
    };
    [
        (VK_CONTROL.0, Modifiers::CTRL),
        (VK_MENU.0, Modifiers::ALT),
        (VK_SHIFT.0, Modifiers::SHIFT),
        (VK_LWIN.0, Modifiers::WIN),
        (VK_RWIN.0, Modifiers::WIN),
    ]
    .into_iter()
    .filter(|&(key, _)| down(key))
    .fold(Modifiers::NONE, |all, (_, modifier)| all.with(modifier))
}
