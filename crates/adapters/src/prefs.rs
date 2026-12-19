//! Persistent application settings stored atomically in the OS app-config directory.
//!
//! `Settings` contains user preferences only (backend, resources, storage path, favorites,
//! token-stripped remote recents, theme, consent) — never bearer or Jupyter tokens.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sciget_core::Settings;

/// Default path for persisted `sciget-app-v2` settings.
pub fn default_settings_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library/Application Support/org.sciget.desktop/settings.json");
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata)
            .join("org.sciget.desktop")
            .join("settings.json");
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return p.join("sciget-app-v2/settings.json");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".config/sciget-app-v2/settings.json");
        }
    }
    std::env::temp_dir().join("sciget-app-v2-settings.json")
}

/// Loads persisted settings from disk, falling back to `Settings::default()` if the file
/// does not exist or cannot be parsed.
pub fn load_settings() -> Settings {
    load_settings_from(&default_settings_path())
}

pub fn load_settings_from(path: &Path) -> Settings {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|err| {
            log::warn!(
                "Ignoring unreadable settings file {}: {err}",
                path.display()
            );
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

/// Atomically persists settings via a sibling temporary file + rename.
pub fn save_settings(settings: &Settings) -> io::Result<()> {
    save_settings_to(&default_settings_path(), settings)
}

pub fn save_settings_to(path: &Path, settings: &Settings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, json)?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sciget_core::{BackendKind, GpuChoice, ThemeMode};

    use super::*;

    #[test]
    fn settings_round_trip_atomically() {
        let dir = std::env::temp_dir().join(format!("sciget-prefs-test-{}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = fs::remove_dir_all(&dir);

        let mut s = Settings {
            default_backend: BackendKind::Docker,
            theme: ThemeMode::Dark,
            storage_directory: "/data/neuro".into(),
            favorites: vec!["neuroimaging".into()],
            ..Settings::default()
        };
        s.resources.cpus = 6;
        s.resources.gpu = GpuChoice::Off;

        save_settings_to(&path, &s).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded, s);

        let _ = fs::remove_dir_all(&dir);
    }
}
