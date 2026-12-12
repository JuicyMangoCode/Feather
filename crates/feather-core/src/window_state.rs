// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! How the Feather window was left, so it opens the same way: kept in
//! `%APPDATA%\Feather\window.toml`. Recorder settings live in the config; this is only
//! about the window itself.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    pub sidebar_folded: bool,
    pub clips_grid: bool,
}

impl WindowState {
    /// Reads `path`. A missing or unreadable file is the default layout: nothing here is
    /// worth refusing to open the window over.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string(self).map_err(io::Error::other)?;
        let partial = path.with_extension("toml.part");
        fs::write(&partial, text)?;
        fs::rename(&partial, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_defaults_when_missing_or_bad() {
        let dir = std::env::temp_dir().join(format!("feather-window-{}", std::process::id()));
        let path = dir.join("window.toml");
        assert_eq!(WindowState::load(&path), WindowState::default());

        let folded = WindowState {
            sidebar_folded: true,
            clips_grid: true,
        };
        folded.save(&path).expect("save");
        assert_eq!(WindowState::load(&path), folded);

        fs::write(&path, "sidebar_folded = \"sideways\"").expect("write");
        assert_eq!(
            WindowState::load(&path),
            WindowState::default(),
            "bad file: defaults"
        );

        fs::write(
            &path,
            "something_new = 1\nsidebar_folded = true\nclips_grid = true",
        )
        .expect("write");
        assert_eq!(
            WindowState::load(&path),
            folded,
            "fields from a newer Feather are ignored, not fatal"
        );
        fs::remove_dir_all(&dir).expect("clean up");
    }
}
