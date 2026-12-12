// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! A small notice over the game: "Clip saved", "Bookmarked".
//!
//! It is an ordinary window that sits on top, lets every click through and never takes
//! focus. Nothing is put inside the game, so it can't show over a game in exclusive
//! fullscreen (the sounds cover that case); borderless and windowed games show it. The
//! recording captures only the game's own window, so the notice is never in a clip.
//!
//! The picture comes from [`feather_core::notice_art`]. This module only puts it on
//! screen: a layered window whose pixels carry their own transparency, slid in from the
//! right, held while its line drains, then faded out.

#![allow(
    clippy::missing_const_for_thread_local,
    reason = "the initializer is const; clippy misreports it when std is rebuilt (-Zbuild-std)"
)]

use std::cell::RefCell;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use crossbeam_channel::{Sender, bounded};
use feather_core::notice_art::{Art, Card, Fonts};
use parking_lot::Mutex;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetMonitorInfoW,
    HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_TOPMOST, KillTimer, MSG,
    PostMessageW, PostQuitMessage, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetTimer, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::error::{Error, Result};
use crate::window::WindowHandle;

const WM_SHOW: u32 = WM_APP + 1;
const TICK_TIMER: usize = 1;
/// About one screen refresh, so the slide and the draining line move smoothly.
const TICK_MS: u32 = 15;
const SLIDE_IN_MS: f32 = 260.0;
const STAY_MS: f32 = 3400.0;
const FADE_OUT_MS: f32 = 220.0;
/// How far to the right the notice starts its slide, and its gap from the screen's
/// edges, in pixels at 100% scaling.
const SLIDE: f32 = 28.0;
const EDGE: f32 = 20.0;

/// A notice waiting to be shown.
struct Pending {
    card: Card,
    /// The game's window: the notice goes on its monitor.
    near: Option<WindowHandle>,
}

/// The notice window, on a thread of its own.
#[derive(Debug)]
pub struct Toast {
    window: usize,
    pending: Arc<Mutex<Option<Pending>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.card.title)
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

    /// Shows `card` for a few seconds in the top right corner of the monitor `near` is
    /// on. A notice already showing is replaced.
    pub fn show(&self, card: Card, near: Option<WindowHandle>) {
        *self.pending.lock() = Some(Pending { card, near });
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

/// The pixels Windows reads the notice from: a bitmap whose memory we can write, held
/// in a device context. Freed on drop.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    /// What `dc` held before `bitmap`, put back before the bitmap is deleted.
    before: HGDIOBJ,
    bits: *mut u8,
    bytes: usize,
    size: SIZE,
}

impl Surface {
    fn new(width: u32, height: u32) -> Option<Self> {
        let (wide, high) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
                biWidth: wide,
                // Negative: rows run top to bottom, the order the picture is drawn in.
                biHeight: -high,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: `info` describes a 32-bit bitmap and outlives the call; `bits` receives
        // the address of its pixels, owned by the bitmap. The context is ours to delete.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let Ok(bitmap) = CreateDIBSection(
                Some(dc),
                &raw const info,
                DIB_RGB_COLORS,
                &raw mut bits,
                None,
                0,
            ) else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
                return None;
            }
            let before = SelectObject(dc, HGDIOBJ(bitmap.0));
            Some(Self {
                dc,
                bitmap,
                before,
                bits: bits.cast(),
                bytes: width as usize * height as usize * 4,
                size: SIZE { cx: wide, cy: high },
            })
        }
    }

    fn fill(&self, pixels: &[u8]) {
        if pixels.len() != self.bytes {
            return;
        }
        // SAFETY: `bits` points at the bitmap's `bytes` bytes of pixels, alive as long as
        // `self`; the source is a separate slice of the same length.
        unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), self.bits, self.bytes) };
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: our own context and bitmap; the bitmap is deselected before deletion.
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

/// The notice on screen now.
struct Showing {
    art: Art,
    surface: Surface,
    /// Where the window rests once it has slid in.
    rest: POINT,
    slide: f32,
    since: Instant,
    /// The line's length last drawn, in pixels, so the picture is only redrawn when the
    /// line has visibly moved.
    drawn: i32,
}

/// What the window procedure needs between messages. Only the toast thread touches it.
struct State {
    pending: Arc<Mutex<Option<Pending>>>,
    fonts: Fonts,
    showing: Option<Showing>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Segoe UI, which every supported Windows has, in regular and semibold.
fn load_fonts() -> Result<Fonts> {
    let folder = std::path::PathBuf::from(
        std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into()),
    )
    .join("Fonts");
    let regular = std::fs::read(folder.join("segoeui.ttf"))?;
    let bold = ["seguisb.ttf", "segoeuib.ttf"]
        .iter()
        .find_map(|name| std::fs::read(folder.join(name)).ok())
        .unwrap_or_else(|| regular.clone());
    Fonts::from_files(regular, bold).ok_or(Error::Explained("Segoe UI could not be read"))
}

fn run(pending: Arc<Mutex<Option<Pending>>>, ready: &Sender<Result<usize>>) {
    // Sharp on any monitor; without it Windows would stretch the window's picture.
    // SAFETY: affects this thread only.
    let _ = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let window = match load_fonts().and_then(|fonts| Ok((fonts, open_window()?))) {
        Ok((fonts, window)) => {
            STATE.set(Some(State {
                pending,
                fonts,
                showing: None,
            }));
            window
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(window.0.addr()));
    let mut message = MSG::default();
    // SAFETY: valid out pointer; this thread's messages. 0 is WM_QUIT, -1 an error.
    while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: a message just received on this thread.
        unsafe { DispatchMessageW(&raw const message) };
    }
    drop(STATE.take());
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
                    tick(window, state);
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
    reason = "positions of a small window, rounded to whole pixels"
)]
fn whole(value: f32) -> i32 {
    value.round() as i32
}

/// Draws the pending notice, places it in the top right corner of the game's monitor
/// and starts it sliding in.
fn show(window: HWND, state: &mut State) {
    let Some(Pending { card, near }) = state.pending.lock().take() else {
        return;
    };
    let monitor = match near {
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

    let Some(art) = Art::new(&card, &state.fonts, scale) else {
        return;
    };
    let (width, height) = art.size();
    let Some(surface) = Surface::new(width, height) else {
        return;
    };
    surface.fill(&art.pixels(1.0));
    // The picture has a clear margin for its shadow; the card itself keeps `EDGE` from
    // the monitor's edges.
    let margin = i32::try_from(art.margin()).unwrap_or(0);
    let rest = POINT {
        x: info.rcMonitor.right - whole(EDGE * scale) - surface.size.cx + margin,
        y: info.rcMonitor.top + whole(EDGE * scale) - margin,
    };
    state.showing = Some(Showing {
        art,
        surface,
        rest,
        slide: SLIDE * scale,
        since: Instant::now(),
        drawn: i32::MAX,
    });
    tick(window, state);
    // SAFETY: our own window, shown without taking focus; the timer is ours too.
    unsafe {
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        SetTimer(Some(window), TICK_TIMER, TICK_MS, None);
    }
}

/// Moves the notice along: sliding in, draining its line, fading out, then gone.
fn tick(window: HWND, state: &mut State) {
    let Some(showing) = &mut state.showing else {
        return;
    };
    let elapsed = showing.since.elapsed().as_secs_f32() * 1000.0;
    let (offset, opacity, left) = if elapsed < SLIDE_IN_MS {
        // Fast at first, settling gently.
        let eased = 1.0 - (1.0 - elapsed / SLIDE_IN_MS).powi(3);
        (showing.slide * (1.0 - eased), eased, 1.0)
    } else if elapsed < SLIDE_IN_MS + STAY_MS {
        (0.0, 1.0, 1.0 - (elapsed - SLIDE_IN_MS) / STAY_MS)
    } else if elapsed < SLIDE_IN_MS + STAY_MS + FADE_OUT_MS {
        let gone = (elapsed - SLIDE_IN_MS - STAY_MS) / FADE_OUT_MS;
        (0.0, 1.0 - gone, 0.0)
    } else {
        // SAFETY: our own timer and window.
        unsafe {
            let _ = KillTimer(Some(window), TICK_TIMER);
            let _ = ShowWindow(window, SW_HIDE);
        }
        state.showing = None;
        return;
    };

    #[expect(clippy::cast_precision_loss, reason = "a window's width is small")]
    let line = whole(left * showing.surface.size.cx as f32);
    if line != showing.drawn {
        showing.surface.fill(&showing.art.pixels(left));
        showing.drawn = line;
    }
    let place = POINT {
        x: showing.rest.x + whole(offset),
        y: showing.rest.y,
    };
    let origin = POINT::default();
    let blend = BLENDFUNCTION {
        BlendOp: u8::try_from(AC_SRC_OVER).unwrap_or(0),
        BlendFlags: 0,
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to 0..=255 first"
        )]
        SourceConstantAlpha: (opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
        AlphaFormat: u8::try_from(AC_SRC_ALPHA).unwrap_or(1),
    };
    // SAFETY: every pointer is to a value that outlives the call; the source context
    // holds the bitmap that was just filled, and its size matches `size`.
    let _ = unsafe {
        UpdateLayeredWindow(
            window,
            None,
            Some(&raw const place),
            Some(&raw const showing.surface.size),
            Some(showing.surface.dc),
            Some(&raw const origin),
            COLORREF(0),
            Some(&raw const blend),
            ULW_ALPHA,
        )
    };
}
