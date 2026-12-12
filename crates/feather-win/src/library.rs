// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Finding game store library folders on this PC.
//!
//! Only places that hold nothing but games are used: Steam's `steamapps\common` in every
//! library, each Epic game's install folder, and the default game folders of GOG Galaxy,
//! the Xbox app, EA, Ubisoft, Riot and Rockstar. Folders that do not exist are skipped.

use std::path::PathBuf;

use feather_core::detect::{Libraries, Store, epic_install_location, steam_library_paths};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::core::HSTRING;

#[must_use]
pub fn find() -> Libraries {
    let mut folders: Vec<(PathBuf, Store)> = Vec::new();
    folders.extend(steam().into_iter().map(|p| (p, Store::Steam)));
    folders.extend(epic().into_iter().map(|p| (p, Store::Epic)));
    folders.extend(xbox().into_iter().map(|p| (p, Store::Xbox)));

    let program_files = env_path("ProgramFiles");
    let program_files_x86 = env_path("ProgramFiles(x86)");
    for (base, tail, store) in [
        (&program_files_x86, r"GOG Galaxy\Games", Store::Gog),
        (&program_files, r"EA Games", Store::Ea),
        (
            &program_files_x86,
            r"Ubisoft\Ubisoft Game Launcher\games",
            Store::Ubisoft,
        ),
        (&program_files, r"Rockstar Games", Store::Rockstar),
    ] {
        if let Some(base) = base {
            folders.push((base.join(tail), store));
        }
    }
    if let Some(ubisoft) = read_string(
        HKEY_LOCAL_MACHINE,
        r"SOFTWARE\WOW6432Node\Ubisoft\Launcher",
        "InstallDir",
    ) {
        folders.push((PathBuf::from(ubisoft).join("games"), Store::Ubisoft));
    }
    folders.push((PathBuf::from(r"C:\Riot Games"), Store::Riot));

    folders.retain(|(path, _)| path.is_dir());
    Libraries::new(folders)
}

fn steam() -> Vec<PathBuf> {
    let Some(root) = read_string(HKEY_CURRENT_USER, r"Software\Valve\Steam", "SteamPath") else {
        return Vec::new();
    };
    let root = PathBuf::from(root.replace('/', "\\"));
    let mut libraries = vec![root.clone()];
    if let Ok(vdf) = std::fs::read_to_string(root.join(r"steamapps\libraryfolders.vdf")) {
        libraries.extend(steam_library_paths(&vdf));
    }
    libraries
        .into_iter()
        .map(|library| library.join(r"steamapps\common"))
        .collect()
}

fn epic() -> Vec<PathBuf> {
    let Some(data) = env_path("ProgramData") else {
        return Vec::new();
    };
    let manifests = data.join(r"Epic\EpicGamesLauncher\Data\Manifests");
    let Ok(entries) = std::fs::read_dir(manifests) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("item"))
        })
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| epic_install_location(&text))
        .collect()
}

fn xbox() -> Vec<PathBuf> {
    (b'C'..=b'Z')
        .map(|letter| PathBuf::from(format!("{}:\\XboxGames", char::from(letter))))
        .filter(|path| path.is_dir())
        .collect()
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

/// A string value from the registry, or `None` if it is missing or unreadable.
fn read_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let key = HSTRING::from(key);
    let value = HSTRING::from(value);
    let mut buffer = vec![0u16; 260];
    loop {
        let mut bytes = u32::try_from(buffer.len() * 2).unwrap_or(u32::MAX);
        // SAFETY: `root` is a predefined key; the strings outlive the call; `buffer` is
        // writable for `bytes` bytes, and `bytes` is updated to what was written or needed.
        let status = unsafe {
            RegGetValueW(
                root,
                &key,
                &value,
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&raw mut bytes),
            )
        };
        match status {
            ERROR_SUCCESS => {
                let units = (bytes as usize / 2).min(buffer.len());
                let text: Vec<u16> = buffer[..units]
                    .iter()
                    .copied()
                    .take_while(|&u| u != 0)
                    .collect();
                return Some(String::from_utf16_lossy(&text));
            }
            ERROR_MORE_DATA => buffer.resize(bytes as usize / 2 + 1, 0),
            ERROR_FILE_NOT_FOUND => return None,
            other => {
                tracing::debug!(?other, "registry read failed");
                return None;
            }
        }
    }
}
