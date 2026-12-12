// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Records native crashes in the run's log.
//!
//! A Rust panic is logged by the panic hook, but an access violation in Windows or driver
//! code (or in our own `unsafe`) kills the process without a word. This installs an
//! unhandled-exception filter that appends the exception, the faulting module and offset,
//! and the unwound call stack to the log, then lets Windows carry on (so Windows Error
//! Reporting still sees the crash). Offsets into `feather.exe` map to source with the
//! unstripped build of the same commit.
//!
//! The filter runs on the crashing thread with whatever stack is left (and possibly a
//! damaged heap), so it allocates nothing and writes each line as soon as it is formatted.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::{
    CONTEXT, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, RtlLookupFunctionEntry,
    RtlVirtualUnwind, SetUnhandledExceptionFilter, UNW_FLAG_NHANDLER,
};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::core::PCWSTR;

const MAX_FRAMES: usize = 32;
const ACCESS_VIOLATION: u32 = 0xC000_0005;

static LOG: OnceLock<File> = OnceLock::new();

pub fn install(log: &Path) -> std::io::Result<()> {
    let file = OpenOptions::new().append(true).open(log)?;
    let _ = LOG.set(file);
    // SAFETY: `filter` has the required signature and only reads what Windows passes it.
    unsafe { SetUnhandledExceptionFilter(Some(filter)) };
    Ok(())
}

struct Line {
    bytes: [u8; 512],
    len: usize,
}

impl Line {
    const fn new() -> Self {
        Self {
            bytes: [0; 512],
            len: 0,
        }
    }

    fn emit(&mut self) {
        let _ = self.write_char('\n');
        if let Some(mut log) = LOG.get() {
            let _ = log.write_all(&self.bytes[..self.len]);
        }
        self.len = 0;
    }
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let room = self.bytes.len() - self.len;
        let take = s.len().min(room);
        self.bytes[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

#[repr(C, align(16))]
struct Aligned(CONTEXT);

unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows passes valid exception pointers to the filter; they are only read.
    let (record, context) = unsafe {
        let info = &*info;
        (&*info.ExceptionRecord, &*info.ContextRecord)
    };
    let code = record.ExceptionCode.0.cast_unsigned();
    let mut line = Line::new();
    let _ = write!(
        line,
        "CRASH: native exception 0x{code:08X} on thread {}",
        // SAFETY: plain call.
        unsafe { GetCurrentThreadId() }
    );
    let _ = write!(line, " at ");
    write_location(&mut line, record.ExceptionAddress as usize);
    if code == ACCESS_VIOLATION && record.NumberParameters >= 2 {
        let what = match record.ExceptionInformation[0] {
            0 => "reading",
            1 => "writing",
            8 => "executing",
            _ => "touching",
        };
        let _ = write!(line, ", {what} 0x{:X}", record.ExceptionInformation[1]);
    }
    line.emit();

    let mut unwound = Aligned(*context);
    for frame in 0..MAX_FRAMES {
        let pc = unwound.0.Rip;
        if pc == 0 {
            break;
        }
        let _ = write!(line, "  #{frame:02} ");
        write_location(&mut line, usize::try_from(pc).unwrap_or(0));
        line.emit();
        let mut base = 0u64;
        // SAFETY: looks up unwind data for an address; returns null for leaf functions.
        let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut base, None) };
        if entry.is_null() {
            let sp = unwound.0.Rsp;
            if sp == 0 || !sp.is_multiple_of(8) {
                break;
            }
            // SAFETY: the stack pointer of the faulting thread, which is mapped; a corrupt
            // one would fault here, ending the report early, which is no worse.
            unwound.0.Rip = unsafe { *(sp as *const u64) };
            unwound.0.Rsp = sp + 8;
            continue;
        }
        let mut handler_data = std::ptr::null_mut();
        let mut establisher = 0u64;
        // SAFETY: `entry` belongs to `base` and `pc`; the context is ours and aligned.
        unsafe {
            RtlVirtualUnwind(
                UNW_FLAG_NHANDLER,
                base,
                pc,
                entry,
                &raw mut unwound.0,
                &raw mut handler_data,
                &raw mut establisher,
                None,
            );
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}

fn write_location(line: &mut Line, address: usize) {
    let mut module = HMODULE::default();
    // SAFETY: FROM_ADDRESS treats the "name" as an address inside a module; the reference
    // count is left alone, so nothing needs releasing.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(address as *const u16),
            &raw mut module,
        )
    }
    .is_ok();
    if !found {
        let _ = write!(line, "0x{address:X}");
        return;
    }
    let mut path = [0u16; 260];
    // SAFETY: a module handle from above and a buffer of the stated size.
    let len = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
    let path = &path[..len.min(path.len())];
    let name_start = path
        .iter()
        .rposition(|&c| c == u16::from(b'\\'))
        .map_or(0, |i| i + 1);
    for c in char::decode_utf16(path[name_start..].iter().copied()) {
        let _ = line.write_char(c.unwrap_or('?'));
    }
    let _ = write!(line, "+0x{:X}", address - module.0 as usize);
}
