//! Persistent application settings stored atomically in the OS app-config directory.
//!
//! `Settings` contains user preferences only (backend, resources, storage path, favorites,
//! token-stripped remote recents, theme, consent) — never bearer or Jupyter tokens.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use sciget_core::Settings;
use uuid::Uuid;

/// Default path for persisted `sciget-app-v2` settings, or `None` when the user has no private
/// configuration directory.
pub fn default_settings_path() -> Option<PathBuf> {
    settings_path_from(|key| std::env::var_os(key))
}

fn settings_path_from(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let dir = |key: &str| var(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    let config_dir = if cfg!(target_os = "macos") {
        dir("HOME")?.join("Library/Application Support/org.sciget.desktop")
    } else if cfg!(target_os = "windows") {
        dir("APPDATA")?.join("org.sciget.desktop")
    } else {
        dir("XDG_CONFIG_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| dir("HOME").map(|home| home.join(".config")))?
            .join("sciget-app-v2")
    };
    Some(config_dir.join("settings.json"))
}

/// Loads persisted settings from disk, falling back to `Settings::default()` if the file
/// does not exist or cannot be parsed.
pub fn load_settings() -> Settings {
    default_settings_path().map_or_else(Settings::default, |path| load_settings_from(&path))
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
    let path = default_settings_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no private user configuration directory is available",
        )
    })?;
    save_settings_to(&path, settings)
}

pub fn save_settings_to(path: &Path, settings: &Settings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp.{}", Uuid::new_v4()));
    let written = write_new_private_file(&tmp, json.as_bytes()).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Creates `path`, readable and writable by the current user only on Unix, and writes `bytes`.
fn write_new_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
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

    #[test]
    fn settings_path_requires_a_user_directory() {
        assert_eq!(settings_path_from(|_| None), None);
        assert_eq!(settings_path_from(|_| Some(OsString::new())), None);

        let home = std::env::temp_dir().join("sciget-prefs-home");
        let path = settings_path_from(|_| Some(home.clone().into_os_string())).unwrap();
        assert!(path.starts_with(&home));
        assert!(path.ends_with("settings.json"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_settings_are_private_and_leave_no_temporary_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("sciget-prefs-mode-{}", Uuid::new_v4()));
        let path = dir.join("settings.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        save_settings_to(&path, &Settings::default()).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["settings.json"]);

        let _ = fs::remove_dir_all(&dir);
    }
}
