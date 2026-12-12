// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Where Feather keeps its files, and loading and saving the settings file.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use feather_core::Config;

pub(crate) fn config_path() -> Result<PathBuf> {
    let app_data = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    Ok(PathBuf::from(app_data).join("Feather").join("config.toml"))
}

pub(crate) fn local_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Feather"))
}

pub(crate) fn output_dir(config: &Config) -> Result<PathBuf> {
    if let Some(dir) = &config.output_dir {
        return Ok(dir.clone());
    }
    let profile = std::env::var_os("USERPROFILE").context("USERPROFILE is not set")?;
    Ok(PathBuf::from(profile).join("Videos").join("Feather"))
}

/// Loads and validates the config at `path`. A missing file is created with the defaults,
/// so the user has something to edit. A file that exists but is invalid is an error: a
/// typo should be fixed, not silently replaced.
pub(crate) fn load_or_create(path: &Path) -> Result<Config> {
    let config = match fs::read_to_string(path) {
        Ok(text) => Config::from_toml(&text)
            .with_context(|| format!("{} is not a valid config", path.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let config = Config::default();
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            }
            fs::write(path, config.to_toml())
                .with_context(|| format!("writing default config to {}", path.display()))?;
            tracing::info!(path = %path.display(), "wrote default config");
            config
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    if let Err(error) = config.validate() {
        bail!("{}: {error}", path.display());
    }
    Ok(config)
}

/// Validates `config` and writes it to `path` atomically: a crash mid-write leaves the
/// previous file intact.
pub(crate) fn save(path: &Path, config: &Config) -> Result<()> {
    config.validate()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let partial = path.with_extension("toml.part");
    fs::write(&partial, config.to_toml())
        .with_context(|| format!("writing {}", partial.display()))?;
    fs::rename(&partial, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("feather-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_defaults_when_missing_then_reads_them_back() {
        let dir = scratch("defaults");
        let path = dir.join("nested").join("config.toml");
        let created = load_or_create(&path).expect("created");
        assert_eq!(created, Config::default());
        assert!(path.exists());
        assert_eq!(load_or_create(&path).expect("reloaded"), created);
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn rejects_invalid_files_instead_of_overwriting_them() {
        let dir = scratch("invalid");
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        fs::write(&path, "fps = 0\n").expect("write");
        assert!(load_or_create(&path).is_err());
        assert_eq!(fs::read_to_string(&path).expect("read"), "fps = 0\n");
        fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn save_validates_then_replaces_atomically() {
        let dir = scratch("save");
        let path = dir.join("config.toml");
        let mut config = Config {
            fps: 30,
            ..Config::default()
        };
        save(&path, &config).expect("saved");
        assert_eq!(load_or_create(&path).expect("loaded").fps, 30);

        config.fps = 0;
        assert!(save(&path, &config).is_err());
        assert_eq!(
            load_or_create(&path).expect("kept").fps,
            30,
            "invalid config not written"
        );
        assert!(!path.with_extension("toml.part").exists());
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
