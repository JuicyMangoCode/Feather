// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Listing the clips folder for the window and the command-line client.

use std::fs;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use feather_core::control::ClipEntry;

pub(crate) fn entry(path: &Path) -> io::Result<ClipEntry> {
    let metadata = fs::metadata(path)?;
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    Ok(ClipEntry {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_path_buf(),
        bytes: metadata.len(),
        modified_ms,
    })
}

/// Finished clips in `dir` (`.mp4`, not the `.part` files still being written), newest
/// first. A missing folder is an empty list.
pub(crate) fn list(dir: &Path) -> io::Result<Vec<ClipEntry>> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut clips: Vec<ClipEntry> = read
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
        })
        .filter_map(|p| entry(&p).ok())
        .collect();
    clips.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then(a.name.cmp(&b.name)));
    Ok(clips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_finished_mp4s_newest_first() {
        let dir = std::env::temp_dir().join(format!("feather-clips-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("old.mp4"), b"a").expect("old");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("new.MP4"), b"bb").expect("new");
        fs::write(dir.join("writing.mp4.part"), b"x").expect("part");
        fs::write(dir.join("notes.txt"), b"x").expect("other");

        let clips = list(&dir).expect("list");
        let names: Vec<&str> = clips.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["new.MP4", "old.mp4"]);
        assert_eq!(clips[0].bytes, 2);
        assert_eq!(list(&dir.join("missing")).expect("missing ok"), Vec::new());
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
