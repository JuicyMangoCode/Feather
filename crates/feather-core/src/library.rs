// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! What Feather remembers about clips beyond the files themselves.
//!
//! The clips folder is the library: every `.mp4` in it is a clip, with no index to fall out
//! of step. The only thing the files can't say is which ones you marked as favorites; that
//! list lives in `%APPDATA%\Feather\library.toml`, keyed by file name. Renaming a clip in
//! Feather carries its favorite along, and storage cleanup never touches a favorite.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Library {
    #[serde(default)]
    pub favorites: BTreeSet<String>,
}

impl Library {
    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    /// Writes `path` whole: a new file is written and renamed over the old one, so a crash
    /// never leaves half a list.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(self).map_err(io::Error::other)?;
        let partial = path.with_extension("toml.part");
        fs::write(&partial, text)?;
        fs::rename(&partial, path)
    }

    #[must_use]
    pub fn is_favorite(&self, name: &str) -> bool {
        self.favorites.contains(name)
    }

    pub fn set_favorite(&mut self, name: &str, favorite: bool) -> bool {
        if favorite {
            self.favorites.insert(name.to_owned())
        } else {
            self.favorites.remove(name)
        }
    }

    pub fn renamed(&mut self, old: &str, new: &str) {
        if self.favorites.remove(old) {
            self.favorites.insert(new.to_owned());
        }
    }

    pub fn forget(&mut self, name: &str) {
        self.favorites.remove(name);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameError {
    Empty,
    Character(char),
    Reserved(String),
    TooLong,
}

impl fmt::Display for NameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the name is empty"),
            Self::Character(c) if c.is_control() => {
                f.write_str("names can't contain control characters")
            }
            Self::Character(c) => write!(f, "names can't contain {c}"),
            Self::Reserved(name) => write!(f, "{name} is a name Windows reserves"),
            Self::TooLong => write!(f, "names can be at most {MAX_NAME} characters"),
        }
    }
}

impl std::error::Error for NameError {}

/// Longest file name accepted, `.mp4` included. Windows allows 255, but the folder's path
/// counts toward old programs' 260-character limit, so leave room.
pub const MAX_NAME: usize = 150;

const FORBIDDEN: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Turns what the user typed into a clip file name: trimmed, `.mp4` added if missing,
/// and refused if Windows wouldn't accept it as a file name.
pub fn clip_name(typed: &str) -> Result<String, NameError> {
    let typed = typed.trim();
    let stem = typed
        .len()
        .checked_sub(4)
        .filter(|&i| typed.is_char_boundary(i) && typed[i..].eq_ignore_ascii_case(".mp4"))
        .map_or(typed, |i| &typed[..i]);
    // Windows drops trailing dots and spaces, which would make the name not what was typed.
    let stem = stem.trim_end_matches(['.', ' ']);
    if stem.is_empty() {
        return Err(NameError::Empty);
    }
    if let Some(c) = stem
        .chars()
        .find(|c| FORBIDDEN.contains(c) || c.is_control())
    {
        return Err(NameError::Character(c));
    }
    let device = stem.split('.').next().unwrap_or(stem).trim_end();
    if is_reserved(device) {
        return Err(NameError::Reserved(device.to_owned()));
    }
    let name = format!("{stem}.mp4");
    if name.chars().count() > MAX_NAME {
        return Err(NameError::TooLong);
    }
    Ok(name)
}

fn is_reserved(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        upper.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_get_mp4_and_lose_what_windows_would_drop() {
        assert_eq!(clip_name("best round").as_deref(), Ok("best round.mp4"));
        assert_eq!(
            clip_name("  best round.MP4  ").as_deref(),
            Ok("best round.mp4")
        );
        assert_eq!(clip_name("v1.2 final").as_deref(), Ok("v1.2 final.mp4"));
        assert_eq!(
            clip_name("ends with dots...").as_deref(),
            Ok("ends with dots.mp4")
        );
        assert_eq!(clip_name("été 2026 🎮").as_deref(), Ok("été 2026 🎮.mp4"));
    }

    #[test]
    fn names_windows_refuses_are_refused() {
        assert_eq!(clip_name("   "), Err(NameError::Empty));
        assert_eq!(clip_name(".mp4"), Err(NameError::Empty));
        assert_eq!(clip_name("a/b"), Err(NameError::Character('/')));
        assert_eq!(clip_name("what?"), Err(NameError::Character('?')));
        assert_eq!(clip_name("tab\there"), Err(NameError::Character('\t')));
        assert_eq!(clip_name("con"), Err(NameError::Reserved("con".into())));
        assert_eq!(
            clip_name("COM1.mp4"),
            Err(NameError::Reserved("COM1".into()))
        );
        assert_eq!(
            clip_name("nul.backup"),
            Err(NameError::Reserved("nul".into()))
        );
        assert!(clip_name("console").is_ok());
        assert!(clip_name("COM10").is_ok());
        assert_eq!(clip_name(&"x".repeat(200)), Err(NameError::TooLong));
        assert!(clip_name(&"x".repeat(MAX_NAME - 4)).is_ok());
        assert_eq!(
            NameError::Character('?').to_string(),
            "names can't contain ?"
        );
    }

    #[test]
    fn favorites_follow_renames_and_survive_a_round_trip() {
        let dir = std::env::temp_dir().join(format!("feather-library-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("library.toml");
        let mut library = Library::load(&path).expect("missing is empty");
        assert!(library.favorites.is_empty());

        assert!(library.set_favorite("a.mp4", true));
        assert!(!library.set_favorite("a.mp4", true), "already a favorite");
        library.set_favorite("b.mp4", true);
        library.renamed("a.mp4", "ace.mp4");
        library.renamed("not-a-favorite.mp4", "x.mp4");
        library.forget("b.mp4");
        library.save(&path).expect("save");

        let back = Library::load(&path).expect("load");
        assert_eq!(back, library);
        assert!(back.is_favorite("ace.mp4"));
        assert!(!back.is_favorite("a.mp4") && !back.is_favorite("x.mp4"));
        assert!(!dir.join("library.toml.part").exists());

        fs::write(&path, "favourites = []").expect("write");
        assert!(
            Library::load(&path).is_err(),
            "typos are reported, not ignored"
        );
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
