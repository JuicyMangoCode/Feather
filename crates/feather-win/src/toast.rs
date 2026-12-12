// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! A small notice over the game: "Clip saved", "Bookmarked".
//!
//! It is an ordinary window that sits on top, lets every click through and never takes
//! focus. Nothing is put inside the game, so it can't show over a game in exclusive
//! fullscreen (the sounds cover that case); borderless and windowed games show it. The
//! recording captures only the game's own window, so the notice is never in a clip.

#![allow(
    clippy::missing_const_for_thread_local,
    reason = "the initializer is const; clippy misreports it when std is rebuilt (-Zbuild-std)"
)]

use std::cell::RefCell;
use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CreateFontW, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
    Ellipse, EndPaint, FW_SEMIBOLD, FillRect, GetDC, GetMonitorInfoW, GetStockObject,
    GetTextExtentPoint32W, HFONT, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow, NULL_PEN, PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, TRANSPARENT, TextOutW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_TOPMOST, KillTimer,
    LWA_ALPHA, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::error::{Error, Result};
use crate::window::WindowHandle;

const WM_SHOW: u32 = WM_APP + 1;
const HIDE_TIMER: usize = 1;
const FADE_TIMER: usize = 2;
/// How long a notice stays before it fades.
const STAY_MS: u32 = 2600;
const FADE_STEP_MS: u32 = 30;
const OPAQUE: u8 = 236;
const FADE_STEP: u8 = 34;

const BACKGROUND: COLORREF = COLORREF(0x001e_1c1c);
const TEXT: COLORREF = COLORREF(0x00f2_f2f2);
/// Green and red, as 0x00BBGGRR.
const GOOD: COLORREF = COLORREF(0x0050_af4c);
const BAD: COLORREF = COLORREF(0x0035_39e5);

/// A notice waiting to be shown.
struct Notice {
    text: String,
    good: bool,
    /// The game's window: the notice goes on its monitor.
    near: Option<WindowHandle>,
}

/// The notice window, on a thread of its own.
#[derive(Debug)]
pub struct Toast {
    window: usize,
    pending: Arc<Mutex<Option<Notice>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Toast {
    pub fn spawn() -> Result<Self> {
        let pending = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = bounded::<Result<usize>>(1);
        let thread = std::thread::Builder::new().name("toast".into()).spawn({
            let pending = Arc::clone(&pending);
            move || run(pending, &ready_tx)
        })?;
        match ready_rx.recv() {
            Ok(Ok(window)) => Ok(Self {
                window,
                pending,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::ThreadPanicked("toast"))
            }
        }
    }

    /// Shows `text` for a moment, with a green dot for good news and a red one for bad,
    /// on the monitor `near` is on. A notice already showing is replaced.
    pub fn show(&self, text: &str, good: bool, near: Option<WindowHandle>) {
        *self.pending.lock() = Some(Notice {
            text: text.to_owned(),
            good,
            near,
        });
        self.post(WM_SHOW);
    }

    fn post(&self, message: u32) {
        let window = HWND(std::ptr::without_provenance_mut(self.window));
        // SAFETY: posting to our own window; a window already gone makes the call fail.
        let _ = unsafe { PostMessageW(Some(window), message, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for Toast {
    fn drop(&mut self) {
        self.post(WM_CLOSE);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the window procedure needs between messages. Only the toast thread touches it.
struct State {
    pending: Arc<Mutex<Option<Notice>>>,
    text: Vec<u16>,
    good: bool,
    font: HFONT,
    /// Pixels per 96-dpi unit on the monitor the notice is on.
    scale: f32,
    alpha: u8,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn run(pending: Arc<Mutex<Option<Notice>>>, ready: &Sender<Result<usize>>) {
    // Sharp text on any monitor; without it Windows would stretch the window's picture.
    // SAFETY: affects this thread only.
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let window = match open_window() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    STATE.set(Some(State {
        pending,
        text: Vec::new(),
        good: true,
        font: HFONT::default(),
        scale: 1.0,
        alpha: OPAQUE,
    }));
    let _ = ready.send(Ok(window.0.addr()));
    let mut message = MSG::default();
    // SAFETY: valid out pointer; this thread's messages. 0 is WM_QUIT, -1 an error.
    while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: a message just received on this thread.
        unsafe { DispatchMessageW(&raw const message) };
    }
    if let Some(state) = STATE.take()
        && !state.font.is_invalid()
    {
        // SAFETY: our own font, no longer selected anywhere.
        let _ = unsafe { DeleteObject(HGDIOBJ(state.font.0)) };
    }
}

fn open_window() -> Result<HWND> {
    let windows_error = |context| move |source| Error::Windows { context, source };
    // SAFETY: the current module's handle; no strings involved.
    let instance =
        unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(windows_error("GetModuleHandleW"))?;
    let class = w!("feather-toast");
    let class_info = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `class_info` is complete and outlives the call.
    unsafe { RegisterClassExW(&raw const class_info) };
    // On top, see-through to clicks, never focused, and not in the taskbar or Alt+Tab.
    let style =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    // SAFETY: a hidden popup of the class above; nothing is passed by pointer.
    unsafe {
        CreateWindowExW(
            style,
            class,
            w!("Feather notice"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(windows_error("CreateWindowExW (toast)"))
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_SHOW => {
            STATE.with_borrow_mut(|state| {
                if let Some(state) = state {
                    show(window, state);
                }
            });
            LRESULT(0)
        }
        WM_TIMER => {
            STATE.with_borrow_mut(|state| {
                if let Some(state) = state {
                    tick(window, wparam.0, state);
                }
            });
            LRESULT(0)
        }
        WM_PAINT => {
            STATE.with_borrow(|state| {
                if let Some(state) = state {
                    paint(window, state);
                }
            });
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: forwarding the arguments Windows gave us, unchanged.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "sizes of a small window, rounded to whole pixels"
)]
fn px(units: f32, scale: f32) -> i32 {
    (units * scale).round() as i32
}

/// Sizes the window to the pending notice, puts it in the top right corner of the game's
/// monitor and shows it without taking focus.
fn show(window: HWND, state: &mut State) {
    let Some(notice) = state.pending.lock().take() else {
        return;
    };
    state.text = notice.text.encode_utf16().collect();
    state.good = notice.good;
    state.alpha = OPAQUE;

    let monitor = match notice.near {
        // SAFETY: plain lookups; a stale window handle falls back to the primary monitor.
        Some(near) => unsafe { MonitorFromWindow(near.into(), MONITOR_DEFAULTTOPRIMARY) },
        // SAFETY: as above, for the origin.
        None => unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) },
    };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `info` is a whole MONITORINFO with its size filled in.
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return;
    }
    let (mut dpi_x, mut dpi_y) = (96_u32, 96_u32);
    // SAFETY: valid out pointers; on failure they keep 96.
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) };
    #[expect(clippy::cast_precision_loss, reason = "a dpi value is small")]
    let scale = dpi_x.max(48) as f32 / 96.0;
    state.scale = scale;

    // SAFETY: GDI objects created, used and released here; the old font is ours and no
    // device context has it selected between paints.
    let text_size = unsafe {
        if !state.font.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(state.font.0));
        }
        state.font = CreateFontW(
            -px(15.0, scale),
            0,
            0,
            0,
            FW_SEMIBOLD.0.cast_signed(),
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let dc = GetDC(Some(window));
        let previous = SelectObject(dc, HGDIOBJ(state.font.0));
        let mut size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &state.text, &raw mut size);
        SelectObject(dc, previous);
        ReleaseDC(Some(window), dc);
        size
    };

    let height = px(40.0, scale);
    // Left pad, dot, gap, text, right pad.
    let width = px(16.0 + 10.0 + 10.0 + 18.0, scale) + text_size.cx;
    let margin = px(24.0, scale);
    let x = info.rcMonitor.right - width - margin;
    let y = info.rcMonitor.top + margin;
    let corner = px(12.0, scale);
    // SAFETY: our own window; the region belongs to the window once set.
    unsafe {
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, corner, corner);
        let _ = SetWindowRgn(window, Some(region), true);
        let _ = SetLayeredWindowAttributes(window, COLORREF(0), OPAQUE, LWA_ALPHA);
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(window), None, true);
        let _ = KillTimer(Some(window), FADE_TIMER);
        SetTimer(Some(window), HIDE_TIMER, STAY_MS, None);
    }
}

/// The stay is over: fade out in a few steps, then hide.
fn tick(window: HWND, timer: usize, state: &mut State) {
    // SAFETY: timers and attributes of our own window.
    unsafe {
        if timer == HIDE_TIMER {
            let _ = KillTimer(Some(window), HIDE_TIMER);
            SetTimer(Some(window), FADE_TIMER, FADE_STEP_MS, None);
            return;
        }
        state.alpha = state.alpha.saturating_sub(FADE_STEP);
        if state.alpha == 0 {
            let _ = KillTimer(Some(window), FADE_TIMER);
            let _ = ShowWindow(window, SW_HIDE);
        } else {
            let _ = SetLayeredWindowAttributes(window, COLORREF(0), state.alpha, LWA_ALPHA);
        }
    }
}

fn paint(window: HWND, state: &State) {
    let scale = state.scale;
    let mut paint = PAINTSTRUCT::default();
    // SAFETY: BeginPaint and EndPaint bracket the drawing; every brush made here is
    // deleted here, and the objects selected before are put back.
    unsafe {
        let dc = BeginPaint(window, &raw mut paint);
        let mut area = RECT::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(window, &raw mut area);
        let background = CreateSolidBrush(BACKGROUND);
        FillRect(dc, &raw const area, background);
        let _ = DeleteObject(HGDIOBJ(background.0));

        let dot = CreateSolidBrush(if state.good { GOOD } else { BAD });
        let old_brush = SelectObject(dc, HGDIOBJ(dot.0));
        let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let (left, size) = (px(16.0, scale), px(10.0, scale));
        let top = (area.bottom - size) / 2;
        let _ = Ellipse(dc, left, top, left + size + 1, top + size + 1);
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        let _ = DeleteObject(HGDIOBJ(dot.0));

        let old_font = SelectObject(dc, HGDIOBJ(state.font.0));
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, TEXT);
        let mut text_size = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &state.text, &raw mut text_size);
        let _ = TextOutW(
            dc,
            left + size + px(10.0, scale),
            (area.bottom - text_size.cy) / 2,
            &state.text,
        );
        SelectObject(dc, old_font);
        let _ = EndPaint(window, &raw const paint);
    }
}
