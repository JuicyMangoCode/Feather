// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Clip thumbnails: where each one lives, and which ones are stale.
//!
//! A thumbnail is a small JPEG in `%LOCALAPPDATA%\Feather\thumbs`, named after the clip's
//! size and modified time rather than its name: renaming a clip keeps both, so its
//! thumbnail follows for free, while a trimmed or re-saved clip is a new file and gets a
//! new one. Thumbnails whose clip is gone are cleared when the list is refreshed.

use std::collections::HashSet;
use std::hash::BuildHasher;

/// Width of a stored thumbnail in pixels; the height follows the clip's shape. Room for
/// a bigger preview later.
pub const WIDTH: u32 = 320;

/// Width the clip list loads thumbnails at: twice the 96 px it draws them, for sharp
/// pictures on high-DPI screens without holding full-size ones in memory.
pub const LIST_WIDTH: u32 = 192;

#[must_use]
pub fn file_name(bytes: u64, modified_ms: u64) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes
        .to_le_bytes()
        .into_iter()
        .chain(modified_ms.to_le_bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}.jpg")
}

/// Which of `existing` (file names in the thumbnails folder) belong to no clip in `live`
/// and can go, along with any half-written ones a crash left. Only names this module
/// made are considered.
#[must_use]
pub fn stale<'a, S: BuildHasher>(
    existing: impl IntoIterator<Item = &'a str>,
    live: &HashSet<String, S>,
) -> Vec<&'a str> {
    existing
        .into_iter()
        .filter(|name| (is_ours(name) && !live.contains(*name)) || is_ours_partial(name))
        .collect()
}

fn is_ours(name: &str) -> bool {
    name.len() == 20
        && name.get(16..) == Some(".jpg")
        && name[..16].bytes().all(|b| b.is_ascii_hexdigit())
}

/// A thumbnail being written when a crash cut it off: 16 hex digits and ".part".
fn is_ours_partial(name: &str) -> bool {
    name.len() == 21
        && name.get(16..) == Some(".part")
        && name[..16].bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_depend_on_size_and_time_only() {
        let a = file_name(1000, 5);
        assert_eq!(a, file_name(1000, 5), "stable");
        assert_ne!(a, file_name(1001, 5));
        assert_ne!(a, file_name(1000, 6));
        assert!(is_ours(&a));
        assert_eq!(file_name(0, 0), "88201fb960ff6465.jpg");
    }

    #[test]
    fn stale_leaves_foreign_files_and_live_thumbnails() {
        let kept = file_name(1, 1);
        let gone = file_name(2, 2);
        let live: HashSet<String> = [kept.clone()].into_iter().collect();
        let existing = [
            kept.as_str(),
            gone.as_str(),
            "desktop.ini",
            "notes.jpg",
            "notes.part",
            "x.part",
            "0123456789abcdef.part",
        ];
        assert_eq!(
            stale(existing, &live),
            vec![gone.as_str(), "0123456789abcdef.part"],
            "half-written thumbnails go too; other files stay"
        );
    }
}
