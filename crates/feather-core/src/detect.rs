// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Deciding which programs are games.
//!
//! Three sources, strongest first: the user's "never record" list, the user's games list,
//! and (when automatic detection is on) where the program is installed: anything running
//! from a game store's library folder is taken to be a game, unless its name marks it as
//! a launcher, crash reporter, installer or anti-cheat helper. The platform layer finds
//! the library folders and checks the window itself (visible, unowned, big enough).

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Config;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Store {
    Steam,
    Epic,
    Gog,
    Xbox,
    Ea,
    Ubisoft,
    Riot,
    Rockstar,
}

impl Store {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Steam => "Steam",
            Self::Epic => "Epic Games",
            Self::Gog => "GOG",
            Self::Xbox => "Xbox",
            Self::Ea => "EA",
            Self::Ubisoft => "Ubisoft",
            Self::Riot => "Riot",
            Self::Rockstar => "Rockstar",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "store", rename_all = "snake_case")]
pub enum Reason {
    YourList,
    Installed(Store),
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::YourList => f.write_str("on your games list"),
            Self::Installed(store) => write!(f, "installed from {}", store.name()),
        }
    }
}

/// Smallest window a detected (not listed) game may have: smaller ones are launchers,
/// splash screens or tool windows.
pub const MIN_DETECTED_SIZE: (u32, u32) = (640, 480);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Libraries {
    roots: Vec<(String, Store)>,
}

impl Libraries {
    #[must_use]
    pub fn new(folders: impl IntoIterator<Item = (PathBuf, Store)>) -> Self {
        let mut roots: Vec<(String, Store)> = folders
            .into_iter()
            .map(|(path, store)| (folder_key(&path), store))
            .filter(|(key, _)| key.len() > 3)
            .collect();
        roots.sort();
        roots.dedup();
        Self { roots }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.roots.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    #[must_use]
    pub fn store_of(&self, exe_path: &Path) -> Option<Store> {
        let path = exe_path.to_string_lossy().replace('/', "\\").to_lowercase();
        self.roots
            .iter()
            .find(|(root, _)| path.starts_with(root.as_str()))
            .map(|&(_, store)| store)
    }
}

fn folder_key(path: &Path) -> String {
    let mut key = path.to_string_lossy().replace('/', "\\").to_lowercase();
    while key.ends_with('\\') {
        key.pop();
    }
    key.push('\\');
    key
}

pub const OWN_EXES: [&str; 3] = ["feather.exe", "feather-ui.exe", "featherctl.exe"];

#[must_use]
pub fn is_own(exe: &str) -> bool {
    OWN_EXES.iter().any(|own| own.eq_ignore_ascii_case(exe))
}

#[must_use]
pub fn classify(config: &Config, libraries: &Libraries, exe_path: &Path) -> Option<Reason> {
    let path = exe_path.to_string_lossy();
    // Split by hand: these are Windows paths, and tests also run where `\\` is not a separator.
    let name = path.rsplit(['\\', '/']).next().filter(|n| !n.is_empty())?;
    if is_own(name) || config.is_never(name) {
        return None;
    }
    if config.is_game(name) {
        return Some(Reason::YourList);
    }
    if !config.auto_detect || is_helper(name) {
        return None;
    }
    libraries.store_of(exe_path).map(Reason::Installed)
}

#[must_use]
pub fn is_helper(exe_name: &str) -> bool {
    const CONTAINS: [&str; 22] = [
        "launcher",
        "crashhandler",
        "crashreport",
        "crash_report",
        "crashpad",
        "errorreport",
        "bugreport",
        "setup",
        "installer",
        "uninst",
        "updater",
        "redist",
        "easyanticheat",
        "beservice",
        "battleye",
        "anticheat",
        "webhelper",
        "cefprocess",
        "dedicatedserver",
        "riotclient",
        "socialclub",
        "touchup",
    ];
    // Software Steam also sells, which installs into the same library folders as games.
    const SOFTWARE: [&str; 13] = [
        "obs64",
        "obs32",
        "blender",
        "krita",
        "aseprite",
        "wallpaper32",
        "wallpaper64",
        "ui32",
        "losslessscaling",
        "soundpad",
        "vrmonitor",
        "vrserver",
        "rpgmv",
    ];
    const EXACT: [&str; 6] = [
        "eac",
        "dxsetup",
        "cleanup",
        "unitycrashhandler64",
        "vgc",
        "start",
    ];
    let lower = exe_name.to_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    CONTAINS.iter().any(|word| stem.contains(word))
        || EXACT.contains(&stem)
        || SOFTWARE.contains(&stem)
}

/// Library folder paths listed in Steam's `libraryfolders.vdf`.
///
/// The file is Valve's `KeyValues` text format; every library is a block with a `"path"`
/// key. Backslashes are escaped (`D:\\SteamLibrary`).
#[must_use]
pub fn steam_library_paths(vdf: &str) -> Vec<PathBuf> {
    vdf.lines()
        .filter_map(|line| {
            let mut quoted = line.split('"').skip(1).step_by(2);
            let key = quoted.next()?;
            let value = quoted.next()?;
            key.eq_ignore_ascii_case("path")
                .then(|| PathBuf::from(value.replace("\\\\", "\\")))
        })
        .collect()
}

#[must_use]
pub fn epic_install_location(manifest: &str) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_str(manifest).ok()?;
    let location = value.get("InstallLocation")?.as_str()?;
    (!location.is_empty()).then(|| PathBuf::from(location))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feather_never_records_itself() {
        let mut config = Config::default();
        config.games.push("Feather-UI.exe".into());
        let libraries = Libraries::new(vec![]);
        assert!(is_own("FEATHER.EXE") && is_own("featherctl.exe"));
        assert!(!is_own("featherfall.exe"));
        assert_eq!(
            classify(
                &config,
                &libraries,
                Path::new(r"C:\Tools\Feather\feather-ui.exe")
            ),
            None,
            "not even when listed"
        );
    }

    fn libraries() -> Libraries {
        Libraries::new([
            (
                PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\common"),
                Store::Steam,
            ),
            (
                PathBuf::from(r"D:\SteamLibrary\steamapps\common\"),
                Store::Steam,
            ),
            (
                PathBuf::from(r"C:\Program Files\Epic Games\Fortnite"),
                Store::Epic,
            ),
            (
                PathBuf::from(r"C:\Program Files\Rockstar Games"),
                Store::Rockstar,
            ),
        ])
    }

    #[test]
    fn library_match_ignores_case_and_needs_a_whole_folder() {
        let libs = libraries();
        assert_eq!(libs.len(), 4);
        assert_eq!(
            libs.store_of(Path::new(
                r"d:\steamlibrary\steamapps\common\Hades\x64\Hades.exe"
            )),
            Some(Store::Steam)
        );
        assert_eq!(
            libs.store_of(Path::new(
                r"C:\Program Files\Epic Games\FortniteTools\x.exe"
            )),
            None
        );
        assert_eq!(
            libs.store_of(Path::new(r"C:\Program Files (x86)\Steam\steam.exe")),
            None,
            "the Steam client itself is not in steamapps"
        );
    }

    #[test]
    fn lists_win_and_never_beats_everything() {
        let libs = libraries();
        let game = Path::new(r"D:\SteamLibrary\steamapps\common\Hades\Hades.exe");
        let mut config = Config::default();
        assert_eq!(
            classify(&config, &libs, game),
            Some(Reason::Installed(Store::Steam))
        );

        config.games.push("Hades.exe".into());
        assert_eq!(classify(&config, &libs, game), Some(Reason::YourList));

        config.never_record.push("hades.EXE".into());
        assert_eq!(classify(&config, &libs, game), None);
    }

    #[test]
    fn detection_can_be_switched_off() {
        let libs = libraries();
        let config = Config {
            auto_detect: false,
            games: vec!["cs2.exe".into()],
            ..Config::default()
        };
        let game = Path::new(r"D:\SteamLibrary\steamapps\common\Hades\Hades.exe");
        assert_eq!(classify(&config, &libs, game), None);
        let listed = Path::new(r"C:\Anywhere\cs2.exe");
        assert_eq!(classify(&config, &libs, listed), Some(Reason::YourList));
    }

    #[test]
    fn helpers_in_game_folders_are_skipped() {
        let libs = libraries();
        // An empty list, so GTA5.exe (listed by default) has to be found by its folder.
        let config = Config {
            games: Vec::new(),
            ..Config::default()
        };
        for helper in [
            r"C:\Program Files\Rockstar Games\Launcher\Launcher.exe",
            r"D:\SteamLibrary\steamapps\common\Game\UnityCrashHandler64.exe",
            r"D:\SteamLibrary\steamapps\common\Game\EasyAntiCheat\EasyAntiCheat_EOS_Setup.exe",
            r"D:\SteamLibrary\steamapps\common\Game\_CommonRedist\vcredist_x64.exe",
            r"C:\Program Files\Epic Games\Fortnite\CrashReportClient.exe",
            r"D:\SteamLibrary\steamapps\common\OBS Studio\bin\64bit\obs64.exe",
            r"D:\SteamLibrary\steamapps\common\wallpaper_engine\ui32.exe",
            r"D:\SteamLibrary\steamapps\common\Lossless Scaling\LosslessScaling.exe",
        ] {
            assert_eq!(
                classify(&config, &libs, Path::new(helper)),
                None,
                "{helper}"
            );
        }
        assert_eq!(
            classify(
                &config,
                &libs,
                Path::new(r"C:\Program Files\Rockstar Games\Grand Theft Auto V\GTA5.exe")
            ),
            Some(Reason::Installed(Store::Rockstar))
        );
    }

    #[test]
    fn reads_steam_library_folders() {
        let vdf = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
		"label"		""
		"apps"
		{
			"228980"		"405160829"
		}
	}
	"1"
	{
		"path"		"D:\\SteamLibrary"
	}
}
"#;
        assert_eq!(
            steam_library_paths(vdf),
            [
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"D:\SteamLibrary")
            ]
        );
        assert_eq!(steam_library_paths("garbage"), Vec::<PathBuf>::new());
    }

    #[test]
    fn reads_epic_manifests() {
        let manifest = r#"{"FormatVersion":0,"DisplayName":"Fortnite","InstallLocation":"C:\\Program Files\\Epic Games\\Fortnite","LaunchExecutable":"FortniteGame/Binaries/Win64/FortniteLauncher.exe"}"#;
        assert_eq!(
            epic_install_location(manifest),
            Some(PathBuf::from(r"C:\Program Files\Epic Games\Fortnite"))
        );
        assert_eq!(epic_install_location(r#"{"InstallLocation":""}"#), None);
        assert_eq!(epic_install_location("not json"), None);
    }

    #[test]
    fn reasons_read_naturally_and_serialise_stably() {
        assert_eq!(Reason::YourList.to_string(), "on your games list");
        assert_eq!(
            Reason::Installed(Store::Epic).to_string(),
            "installed from Epic Games"
        );
        assert_eq!(
            serde_json::to_string(&Reason::Installed(Store::Steam)).expect("json"),
            r#"{"kind":"installed","store":"steam"}"#
        );
    }
}
