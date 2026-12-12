// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Bookmarks: moments marked in a clip, with the bookmark hotkey while playing or in the
//! editor afterwards.
//!
//! Each clip's bookmarks are kept beside the favorites, in
//! `%APPDATA%\Feather\bookmarks\<clip name>.toml`, keyed by file name like favorites are.
//! A file per clip means the recorder (writing a new clip's bookmarks) and the window
//! (editing an older clip's) never write the same file. Renaming a clip in Feather takes
//! its bookmarks along; trimming keeps the ones inside the part kept, moved to match.
//!
//! The key works in clips as well as long recordings: the recorder remembers presses for
//! as long as the buffer reaches back, and a clip saved later takes the ones it covers.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::MediaTime;

/// Presses this close to an existing bookmark are the same moment, not a new one.
pub const SAME_MOMENT: Duration = Duration::from_millis(750);
/// The most bookmarks one clip keeps; a held-down or stuck key can't grow a file forever.
pub const MOST: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A clip's bookmarks, in time order, no two within [`SAME_MOMENT`] of each other.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bookmarks {
    #[serde(default, rename = "mark")]
    marks: Vec<Mark>,
}

impl Bookmarks {
    /// The bookmarks among `times` (recorder timestamps) that fall inside a clip starting
    /// at `origin` and lasting `length`, as offsets into it. A press just after the last
    /// picture (still being encoded when the clip was cut) lands on the end.
    #[must_use]
    pub fn from_times(
        times: impl IntoIterator<Item = MediaTime>,
        origin: MediaTime,
        length: Duration,
    ) -> Self {
        let mut bookmarks = Self::default();
        for time in times {
            if time < origin {
                continue;
            }
            let at = time.saturating_since(origin);
            if at <= length + SAME_MOMENT {
                bookmarks.add(at.min(length));
            }
        }
        bookmarks
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let mut bookmarks: Self = match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        bookmarks.marks.sort_by_key(|mark| mark.at_ms);
        bookmarks.marks.truncate(MOST);
        Ok(bookmarks)
    }

    /// Writes `path` whole (a new file renamed over the old). No bookmarks removes it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if self.marks.is_empty() {
            return match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(self).map_err(io::Error::other)?;
        let partial = path.with_extension("toml.part");
        fs::write(&partial, text)?;
        fs::rename(&partial, path)
    }

    #[must_use]
    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.marks.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// Marks `at`. `false` if a bookmark is already that close, or the clip has [`MOST`].
    pub fn add(&mut self, at: Duration) -> bool {
        let at_ms = millis(at);
        if self.marks.len() >= MOST || self.near(at, SAME_MOMENT).is_some() {
            return false;
        }
        let index = self.marks.partition_point(|mark| mark.at_ms < at_ms);
        self.marks.insert(index, Mark { at_ms, name: None });
        true
    }

    #[must_use]
    pub fn near(&self, at: Duration, within: Duration) -> Option<usize> {
        let at_ms = millis(at);
        let within_ms = millis(within);
        self.marks
            .iter()
            .enumerate()
            .map(|(index, mark)| (index, mark.at_ms.abs_diff(at_ms)))
            .filter(|&(_, gap)| gap <= within_ms)
            .min_by_key(|&(_, gap)| gap)
            .map(|(index, _)| index)
    }

    /// Removes the bookmark nearest `at` within `within`. Returns it, if there was one.
    pub fn remove_near(&mut self, at: Duration, within: Duration) -> Option<Mark> {
        self.near(at, within).map(|index| self.marks.remove(index))
    }

    /// The bookmarks of `start..=end` as a clip of its own: the ones inside, counted
    /// from `start`.
    #[must_use]
    pub fn cut(&self, start: Duration, end: Duration) -> Self {
        let (start_ms, end_ms) = (millis(start), millis(end));
        Self {
            marks: self
                .marks
                .iter()
                .filter(|mark| (start_ms..=end_ms).contains(&mark.at_ms))
                .map(|mark| Mark {
                    at_ms: mark.at_ms - start_ms,
                    name: mark.name.clone(),
                })
                .collect(),
        }
    }
}

#[must_use]
pub fn folder() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("Feather").join("bookmarks"))
}

/// Where the bookmarks of the clip named `clip_name` are kept, in the folder `dir`.
#[must_use]
pub fn file_for(dir: &Path, clip_name: &str) -> PathBuf {
    dir.join(format!("{clip_name}.toml"))
}

/// Follows a rename from `old` to `new` (clip file names). With nothing to move, any
/// bookmarks left under `new` (by a clip of that name deleted outside Feather) go, so the
/// renamed clip doesn't take on someone else's.
pub fn renamed(dir: &Path, old: &str, new: &str) -> io::Result<()> {
    let target = file_for(dir, new);
    match fs::rename(file_for(dir, old), &target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => forget_file(&target),
        other => other,
    }
}

pub fn forget(dir: &Path, clip_name: &str) -> io::Result<()> {
    forget_file(&file_for(dir, clip_name))
}

fn forget_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// How many bookmarks each clip in `dir` has, by clip file name. Unreadable files are
/// left out (the clip shows none) rather than failing the lot.
#[must_use]
pub fn counts(dir: &Path) -> std::collections::HashMap<String, usize> {
    let Ok(entries) = fs::read_dir(dir) else {
        return std::collections::HashMap::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let clip = name.strip_suffix(".toml")?.to_owned();
            let count = Bookmarks::load(&entry.path()).ok()?.len();
            Some((clip, count))
        })
        .collect()
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    fn times(bookmarks: &Bookmarks) -> Vec<u64> {
        bookmarks.marks().iter().map(|m| m.at_ms).collect()
    }

    #[test]
    fn presses_inside_the_clip_become_offsets_into_it() {
        let origin = MediaTime::from_nanos(100_000_000_000);
        let at = |ms: i64| MediaTime::from_nanos(100_000_000_000 + ms * 1_000_000);
        let presses = [
            MediaTime::from_nanos(90_000_000_000), // before the clip
            at(1500),
            at(1900), // the same moment pressed twice
            at(12_250),
            at(30_000), // the very end still counts
            at(30_500), // just after: the end, which already has one
            at(31_000), // after
        ];
        let bookmarks = Bookmarks::from_times(presses, origin, secs(30.0));
        assert_eq!(times(&bookmarks), [1500, 12_250, 30_000]);
        let late = Bookmarks::from_times([at(30_400)], origin, secs(30.0));
        assert_eq!(
            times(&late),
            [30_000],
            "a press as the clip was cut lands on its end"
        );
    }

    #[test]
    fn adding_keeps_order_and_skips_the_same_moment() {
        let mut bookmarks = Bookmarks::default();
        assert!(bookmarks.add(secs(10.0)));
        assert!(bookmarks.add(secs(2.0)));
        assert!(!bookmarks.add(secs(10.5)), "within the same moment");
        assert!(bookmarks.add(secs(11.0)));
        assert_eq!(times(&bookmarks), [2000, 10_000, 11_000]);

        let mut full = Bookmarks::default();
        for i in 0..MOST + 10 {
            full.add(Duration::from_secs(i as u64));
        }
        assert_eq!(full.len(), MOST);
    }

    #[test]
    fn the_nearest_one_within_reach_is_removed() {
        let mut bookmarks = Bookmarks::default();
        bookmarks.add(secs(5.0));
        bookmarks.add(secs(6.0));
        assert_eq!(bookmarks.remove_near(secs(8.0), secs(1.0)), None);
        let removed = bookmarks.remove_near(secs(5.8), secs(1.0)).expect("near 6");
        assert_eq!(removed.at_ms, 6000);
        assert_eq!(times(&bookmarks), [5000]);
    }

    #[test]
    fn a_trim_keeps_whats_inside_counted_from_the_new_start() {
        let mut bookmarks = Bookmarks::default();
        for s in [1.0, 10.0, 25.0, 40.0, 60.0] {
            bookmarks.add(secs(s));
        }
        let kept = bookmarks.cut(secs(10.0), secs(40.0));
        assert_eq!(times(&kept), [0, 15_000, 30_000], "both ends count");
        assert!(bookmarks.cut(secs(41.0), secs(59.0)).is_empty());
    }

    #[test]
    fn files_round_trip_and_none_means_no_file() {
        let dir = std::env::temp_dir().join(format!("feather-bookmarks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = file_for(&dir, "ace.mp4");
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("ace.mp4.toml")
        );
        assert!(Bookmarks::load(&path).expect("missing").is_empty());

        let mut bookmarks = Bookmarks::default();
        bookmarks.add(secs(3.0));
        bookmarks.add(secs(1.0));
        bookmarks.save(&path).expect("save");
        assert_eq!(Bookmarks::load(&path).expect("load"), bookmarks);
        assert!(!dir.join("ace.mp4.toml.part").exists());

        renamed(&dir, "ace.mp4", "clutch.mp4").expect("rename");
        let moved = file_for(&dir, "clutch.mp4");
        assert_eq!(Bookmarks::load(&moved).expect("load"), bookmarks);
        renamed(&dir, "nothing.mp4", "else.mp4").expect("nothing to move is fine");

        fs::write(
            &moved,
            "[[mark]]\nat_ms = 9000\n\n[[mark]]\nat_ms = 2000\nname = \"x\"\n",
        )
        .expect("write");
        let read = Bookmarks::load(&moved).expect("load");
        assert_eq!(times(&read), [2000, 9000]);
        assert_eq!(read.marks()[0].name.as_deref(), Some("x"));

        Bookmarks::default().save(&moved).expect("empty");
        assert!(!moved.exists(), "no bookmarks, no file");
        Bookmarks::default()
            .save(&moved)
            .expect("already gone is fine");

        fs::write(&moved, "marks = []").expect("write");
        assert!(Bookmarks::load(&moved).is_err(), "typos are reported");
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
