// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Starting with Windows: the pure parts.
//!
//! Feather registers itself the way Task Manager's "Startup apps" page expects: a value
//! under the user's `Run` key holding the quoted path to `feather.exe`, with
//! [`BACKGROUND_ARG`] so a start at sign-in goes straight to the tray. Task Manager
//! records its own on/off choice separately, in `StartupApproved`, and that choice is
//! read and shown, not silently overridden.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const VALUE_NAME: &str = "Feather";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartWithWindows {
    #[default]
    Off,
    On,
    DisabledInTaskManager,
}

/// Starts the recorder in the tray only. Without it, starting Feather also opens its
/// window, as anyone opening a program expects; with it (signing in to Windows, or the
/// window starting a recorder it found missing) nothing pops up.
pub const BACKGROUND_ARG: &str = "--background";

/// The `Run` value for `exe`: the path in quotes, so spaces in it are safe, and
/// [`BACKGROUND_ARG`].
#[must_use]
pub fn command_line(exe: &Path) -> String {
    format!("\"{}\" {BACKGROUND_ARG}", exe.display())
}

/// Whether a `Run` value is exactly what Feather would write for `exe` now (it starts
/// `exe`, in the background). An older entry, or one for a moved folder, is not.
#[must_use]
pub fn up_to_date(command: &str, exe: &Path) -> bool {
    starts(command, exe)
        && command
            .split_whitespace()
            .any(|part| part == BACKGROUND_ARG)
}

/// The program a `Run` value starts: the quoted path, or everything up to the first
/// space when unquoted. Arguments are ignored.
#[must_use]
pub fn program_of(command: &str) -> PathBuf {
    let command = command.trim();
    let program = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => command.split(' ').next().unwrap_or(command),
    };
    PathBuf::from(program)
}

/// Whether a `Run` value already starts `exe` (paths compared case-insensitively, as
/// Windows does).
#[must_use]
pub fn starts(command: &str, exe: &Path) -> bool {
    program_of(command)
        .to_string_lossy()
        .eq_ignore_ascii_case(&exe.to_string_lossy())
}

/// Reads Task Manager's mark for an entry. Its first byte is even when the entry is
/// allowed to run and odd when the user turned it off; the rest is when that happened.
/// No mark means allowed.
#[must_use]
pub fn approved(mark: Option<&[u8]>) -> bool {
    mark.and_then(<[u8]>::first)
        .is_none_or(|flags| flags & 1 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths_with_spaces() {
        let exe = Path::new(r"C:\Users\Alice\Desktop\game tools\feather.exe");
        let command = command_line(exe);
        assert_eq!(
            command,
            r#""C:\Users\Alice\Desktop\game tools\feather.exe" --background"#
        );
        assert_eq!(program_of(&command), exe);
        assert!(starts(&command, exe));
        assert!(up_to_date(&command, exe));
    }

    #[test]
    fn entries_without_the_background_argument_are_out_of_date() {
        let exe = Path::new(r"C:\Tools\feather.exe");
        assert!(
            !up_to_date(r#""C:\Tools\feather.exe""#, exe),
            "from before the argument"
        );
        assert!(
            !up_to_date(r#""D:\Old\feather.exe" --background"#, exe),
            "moved"
        );
        assert!(up_to_date(r#""c:\tools\FEATHER.EXE" --background"#, exe));
    }

    #[test]
    fn reads_unquoted_and_argument_forms() {
        assert_eq!(
            program_of(r"C:\Tools\feather.exe --hidden"),
            Path::new(r"C:\Tools\feather.exe")
        );
        assert_eq!(
            program_of(r#"  "C:\A B\feather.exe" --x "#),
            Path::new(r"C:\A B\feather.exe")
        );
        assert_eq!(program_of(""), Path::new(""));
    }

    #[test]
    fn matching_ignores_case_but_not_location() {
        let exe = Path::new(r"C:\Tools\feather.exe");
        assert!(starts(r#""c:\tools\FEATHER.EXE""#, exe));
        assert!(!starts(r#""D:\Old\feather.exe""#, exe));
    }

    #[test]
    fn task_manager_mark() {
        assert!(approved(None));
        assert!(approved(Some(&[])));
        assert!(approved(Some(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])));
        assert!(!approved(Some(&[3, 0, 0, 0, 0x8a, 0x1f, 0, 0, 0, 0, 0, 0])));
    }

    #[test]
    fn wire_names() {
        let names: Vec<String> = [
            StartWithWindows::Off,
            StartWithWindows::On,
            StartWithWindows::DisabledInTaskManager,
        ]
        .iter()
        .map(|s| serde_json::to_string(s).expect("serialises"))
        .collect();
        assert_eq!(
            names,
            [r#""off""#, r#""on""#, r#""disabled_in_task_manager""#]
        );
    }
}
