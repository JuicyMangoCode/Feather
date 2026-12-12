// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Finding the game window.
//!
//! Enumeration only gathers facts. Which program counts as a game is decided by
//! [`feather_core::detect`], and which window wins by [`feather_core::score`], the same
//! rules the rest of the project is tested against.

use std::path::{Path, PathBuf};

use feather_core::Config;
use feather_core::detect::{Libraries, MIN_DETECTED_SIZE, Reason, classify, is_own};
use feather_core::score::{Candidate, CandidateKind, ScoreContext, best, outgrows};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GetClassNameW, GetClientRect, GetForegroundWindow, GetWindow,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
};
use windows::core::{BOOL, PWSTR};

/// A window handle that can cross threads.
///
/// An `HWND` is a process-independent identifier, not a pointer into our memory, so moving
/// it between threads is sound. Using a stale one makes API calls fail, never misbehave.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowHandle(usize);

impl From<HWND> for WindowHandle {
    fn from(hwnd: HWND) -> Self {
        Self(hwnd.0.addr())
    }
}

impl From<WindowHandle> for HWND {
    fn from(handle: WindowHandle) -> Self {
        Self(std::ptr::without_provenance_mut(handle.0))
    }
}

impl WindowHandle {
    #[must_use]
    pub fn exists(self) -> bool {
        // SAFETY: IsWindow accepts any value and only reports whether it names a window.
        unsafe { IsWindow(Some(self.into())) }.as_bool()
    }

    fn id(self) -> u64 {
        self.0 as u64
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameWindow {
    pub handle: WindowHandle,
    pub process_id: u32,
    pub exe: String,
    pub path: PathBuf,
    pub title: String,
    pub size: (u32, u32),
    pub reason: Reason,
}

/// A visible top-level window of another program, for the "add a game" list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningWindow {
    pub exe: String,
    pub path: PathBuf,
    pub title: String,
    pub size: (u32, u32),
    pub reason: Option<Reason>,
}

const SHELL: [&str; 6] = [
    "explorer.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
];

#[must_use]
pub fn running_windows(config: &Config, libraries: &Libraries) -> Vec<RunningWindow> {
    // SAFETY: plain call.
    let own = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
    let mut found: Vec<RunningWindow> = top_level_windows()
        .into_iter()
        .filter_map(|handle| {
            let facts = facts(handle)?;
            let ours = facts.process_id == own || is_own(&facts.exe);
            (!ours && !SHELL.contains(&facts.exe.to_lowercase().as_str())).then(|| RunningWindow {
                reason: classify(config, libraries, &facts.path),
                exe: facts.exe,
                path: facts.path,
                title: facts.title,
                size: facts.size,
            })
        })
        .collect();
    found.sort_by_key(|w| std::cmp::Reverse(u64::from(w.size.0) * u64::from(w.size.1)));
    let mut seen = std::collections::HashSet::new();
    found.retain(|w| seen.insert(w.exe.to_lowercase()));
    found
}

/// The executable of the window in front, if it belongs to another program.
#[must_use]
pub fn foreground_exe() -> Option<String> {
    // SAFETY: no arguments; returns a possibly-null handle.
    let hwnd = unsafe { GetForegroundWindow() };
    let mut process_id = 0_u32;
    // SAFETY: valid out pointer; a null window yields process 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut process_id)) };
    let path = process_path(process_id)?;
    file_name(&path).filter(|exe| !is_own(exe))
}

/// Picks the best game window among visible top-level windows of games (listed or
/// detected).
///
/// `current` is what is being recorded now, so a second window of the same game (a
/// launcher, a crash reporter) does not steal the recording.
#[must_use]
pub fn find_game_window(
    config: &Config,
    libraries: &Libraries,
    current: Option<&GameWindow>,
) -> Option<GameWindow> {
    let foreground = WindowHandle::from(
        // SAFETY: no arguments; returns a possibly-null handle.
        unsafe { GetForegroundWindow() },
    );
    let windows: Vec<GameWindow> = top_level_windows()
        .into_iter()
        .filter_map(|handle| describe(handle, config, libraries))
        .collect();
    let candidates: Vec<Candidate> = windows.iter().map(|w| candidate(w, foreground)).collect();
    let context = ScoreContext {
        prefer_windows: true,
        current: current.map(|c| (c.handle.id(), c.process_id)),
        ..ScoreContext::default()
    };
    let winner = best(&candidates, &context)?;
    if winner.minimized {
        return None;
    }
    windows.into_iter().find(|w| w.handle.id() == winner.id)
}

/// A game window that should be recorded instead of `current`: the one in front, when it
/// is much bigger than the one being recorded and that one isn't in front (see
/// [`outgrows`]). A game's console or splash window opens before its real window; this is
/// how the recording gets to the real one.
#[must_use]
pub fn better_window(
    config: &Config,
    libraries: &Libraries,
    current: &GameWindow,
) -> Option<GameWindow> {
    let foreground = WindowHandle::from(
        // SAFETY: no arguments; returns a possibly-null handle.
        unsafe { GetForegroundWindow() },
    );
    if foreground == current.handle {
        return None;
    }
    let front = describe(foreground, config, libraries)?;
    // The recorded window as it is now, not as it was when recording started.
    let size = facts(current.handle).map_or(current.size, |facts| facts.size);
    let recorded = candidate(
        &GameWindow {
            size,
            ..current.clone()
        },
        foreground,
    );
    outgrows(&candidate(&front, foreground), &recorded).then_some(front)
}

fn candidate(window: &GameWindow, foreground: WindowHandle) -> Candidate {
    Candidate {
        id: window.handle.id(),
        process_id: window.process_id,
        kind: CandidateKind::Window,
        title: window.title.clone(),
        focused: window.handle == foreground,
        // SAFETY: plain query on a handle that may be stale (then false).
        minimized: unsafe { IsIconic(window.handle.into()) }.as_bool(),
        width: window.size.0,
        height: window.size.1,
    }
}

fn top_level_windows() -> Vec<WindowHandle> {
    let mut found: Vec<WindowHandle> = Vec::new();
    // SAFETY: the callback only runs during this call, and the LPARAM is a pointer to
    // `found`, which outlives it and is not otherwise touched meanwhile.
    let result = unsafe {
        EnumWindows(
            Some(collect),
            LPARAM((&raw mut found).expose_provenance().cast_signed()),
        )
    };
    if let Err(error) = result {
        tracing::debug!(%error, "EnumWindows stopped early");
    }
    found
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut Vec` passed by `top_level_windows`, valid for the whole
    // enumeration, and EnumWindows calls us on the same thread, one call at a time.
    let found = unsafe {
        &mut *std::ptr::with_exposed_provenance_mut::<Vec<WindowHandle>>(lparam.0.cast_unsigned())
    };
    found.push(hwnd.into());
    true.into()
}

struct Facts {
    process_id: u32,
    exe: String,
    path: PathBuf,
    title: String,
    size: (u32, u32),
}

fn facts(handle: WindowHandle) -> Option<Facts> {
    let hwnd: HWND = handle.into();
    // SAFETY: plain queries; a stale handle yields false/errors, never UB.
    let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
    // SAFETY: as above. Owned windows (dialogs, tool windows) are never the game.
    let owned = unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| !owner.is_invalid());
    if !visible || owned || is_cloaked(hwnd) || is_console(hwnd) {
        return None;
    }
    let mut process_id = 0_u32;
    // SAFETY: valid out pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut process_id)) };
    let path = process_path(process_id)?;
    let exe = file_name(&path)?;
    let mut rect = RECT::default();
    // SAFETY: valid out pointer.
    unsafe { GetClientRect(hwnd, &raw mut rect) }.ok()?;
    let size = (
        rect.right.saturating_sub(rect.left).unsigned_abs(),
        rect.bottom.saturating_sub(rect.top).unsigned_abs(),
    );
    if size.0 < 2 || size.1 < 2 {
        return None;
    }
    Some(Facts {
        process_id,
        exe,
        path,
        title: window_title(hwnd),
        size,
    })
}

fn describe(handle: WindowHandle, config: &Config, libraries: &Libraries) -> Option<GameWindow> {
    let facts = facts(handle)?;
    let reason = classify(config, libraries, &facts.path)?;
    // Detected (not listed) programs must look like a game: launchers and splash screens
    // are smaller.
    if matches!(reason, Reason::Installed(_))
        && (facts.size.0 < MIN_DETECTED_SIZE.0 || facts.size.1 < MIN_DETECTED_SIZE.1)
    {
        return None;
    }
    Some(GameWindow {
        handle,
        process_id: facts.process_id,
        exe: facts.exe,
        path: facts.path,
        title: facts.title,
        size: facts.size,
        reason,
    })
}

/// Windows on other virtual desktops, and suspended UWP windows, are "cloaked": visible to
/// the API but not on screen.
fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0_u32;
    // SAFETY: the attribute is a DWORD and we pass a DWORD-sized buffer.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            u32::try_from(size_of::<u32>()).unwrap_or(4),
        )
    }
    .is_ok_and(|()| cloaked != 0)
}

/// Console windows belong, as far as Windows says, to the program writing to them, so a
/// game's debug console (or a mod's) would pass for the game. It never is.
fn is_console(hwnd: HWND) -> bool {
    const CONSOLES: [&str; 3] = [
        "ConsoleWindowClass",
        "PseudoConsoleWindow",
        "CASCADIA_HOSTING_WINDOW_CLASS",
    ];
    let mut buffer = [0_u16; 64];
    // SAFETY: the slice is writable for its whole length.
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) };
    let length = usize::try_from(length).unwrap_or(0).min(buffer.len());
    let class = String::from_utf16_lossy(&buffer[..length]);
    CONSOLES.contains(&class.as_str())
}

fn window_title(hwnd: HWND) -> String {
    let mut buffer = [0_u16; 256];
    // SAFETY: the slice is writable for its whole length.
    let length = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    let length = usize::try_from(length).unwrap_or(0).min(buffer.len());
    String::from_utf16_lossy(&buffer[..length])
}

fn process_path(process_id: u32) -> Option<PathBuf> {
    // SAFETY: limited query rights work for most processes, including elevated ones.
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }.ok()?;
    let process = OwnedHandle(process);
    let mut buffer = [0_u16; 1024];
    let mut length = u32::try_from(buffer.len()).unwrap_or(0);
    // SAFETY: `buffer` holds `length` u16s; the call writes at most that many and updates
    // `length` to the count written.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &raw mut length,
        )
    }
    .ok()?;
    let length = (length as usize).min(buffer.len());
    Some(PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
}

fn file_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed exactly once, here.
        if let Err(error) = unsafe { CloseHandle(self.0) } {
            tracing::debug!(%error, "CloseHandle");
        }
    }
}
