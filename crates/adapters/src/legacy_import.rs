//! Read-only, opt-in importer for legacy Electron `sciget-app` (`neurodeskapp`) preferences.
//!
//! Strictly read-only: never writes, moves, or deletes Electron files, cookies,
//! tokens, Docker volumes, or TinyRange homes.

use std::fs;
use std::path::Path;

use sciget_core::{BackendKind, CvmfsMode, Settings, ThemeMode};
use sciget_webview::sanitize_url_for_recents;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacySettingsJson {
    theme: Option<String>,
    engine_type: Option<String>,
    cvmfs_mode: Option<String>,
    neurodesktop_storage_directory: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyAppDataJson {
    #[serde(default)]
    recent_remote_urls: Vec<LegacyRemoteUrl>,
}

#[derive(Debug, Deserialize)]
struct LegacyRemoteUrl {
    url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSummary {
    pub imported_fields: Vec<String>,
    pub imported_favorites: usize,
    pub imported_recents: usize,
}

/// Imports compatible user preferences from a legacy `neurodeskapp` config directory
/// into `target`, leaving the source directory completely untouched.
pub fn import_legacy_electron_settings(
    legacy_dir: &Path,
    target: &mut Settings,
) -> ImportSummary {
    let mut summary = ImportSummary {
        imported_fields: Vec::new(),
        imported_favorites: 0,
        imported_recents: 0,
    };

    if let Ok(raw) = fs::read_to_string(legacy_dir.join("settings.json"))
        && let Ok(parsed) = serde_json::from_str::<LegacySettingsJson>(&raw)
    {
        if let Some(theme) = parsed.theme {
            target.theme = match theme.as_str() {
                "light" => ThemeMode::Light,
                "dark" => ThemeMode::Dark,
                _ => ThemeMode::System,
            };
            summary.imported_fields.push("theme".into());
        }
        if let Some(engine) = parsed.engine_type {
            // Map TinyRange -> BuiltinVm since NeurodeskAppX replaces TinyRange.
            target.default_backend = match engine.as_str() {
                "docker" => BackendKind::Docker,
                "podman" => BackendKind::Podman,
                _ => BackendKind::BuiltinVm,
            };
            summary.imported_fields.push("default_backend".into());
        }
        if let Some(cvmfs) = parsed.cvmfs_mode {
            target.cvmfs_mode = match cvmfs.as_str() {
                "true" | "download" => CvmfsMode::Download,
                _ => CvmfsMode::Stream,
            };
            summary.imported_fields.push("cvmfs_mode".into());
        }
        if let Some(storage) = parsed.neurodesktop_storage_directory
            && !storage.trim().is_empty()
        {
            target.storage_directory = storage;
            summary.imported_fields.push("storage_directory".into());
        }
    }

    if let Ok(raw) = fs::read_to_string(legacy_dir.join("favorites.json"))
        && let Ok(favs) = serde_json::from_str::<Vec<String>>(&raw)
    {
        for id in favs {
            if !target.favorites.contains(&id) {
                target.favorites.push(id);
                summary.imported_favorites += 1;
            }
        }
    }

    if let Ok(raw) = fs::read_to_string(legacy_dir.join("app-data.json"))
        && let Ok(data) = serde_json::from_str::<LegacyAppDataJson>(&raw)
    {
        for item in data.recent_remote_urls {
            if let Ok(clean) = sanitize_url_for_recents(&item.url)
                && !target.recent_remote_urls.contains(&clean)
            {
                target.recent_remote_urls.push(clean);
                summary.imported_recents += 1;
            }
        }
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_settings_maps_tinyrange_and_strips_remote_tokens() {
        let dir = std::env::temp_dir().join(format!("sciget-legacy-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"theme":"dark","engineType":"tinyrange","cvmfsMode":"true","neurodesktopStorageDirectory":"/data/neuro"}"#,
        )
        .unwrap();
        fs::write(dir.join("favorites.json"), r#"["neuroimaging","microscopy"]"#).unwrap();
        fs::write(
            dir.join("app-data.json"),
            r#"{"recentRemoteUrls":[{"url":"https://play.neurodesk.org/lab?token=SECRET"},{"url":"http://bad.example.com/"}]}"#,
        )
        .unwrap();

        let mut settings = Settings::default();
        let summary = import_legacy_electron_settings(&dir, &mut settings);
        assert_eq!(settings.theme, ThemeMode::Dark);
        assert_eq!(settings.default_backend, BackendKind::BuiltinVm);
        assert_eq!(settings.cvmfs_mode, CvmfsMode::Download);
        assert_eq!(settings.storage_directory, "/data/neuro");
        assert_eq!(summary.imported_favorites, 2);
        assert_eq!(
            settings.recent_remote_urls,
            vec!["https://play.neurodesk.org/lab"]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
