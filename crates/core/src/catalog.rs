use std::collections::{BTreeMap, BTreeSet};

use semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub const CATALOG_SCHEMA_VERSION: u32 = 1;
pub const MAX_REMOTE_URLS: usize = 10;
pub const MAX_TAGS: usize = 20;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CatalogError {
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("unsupported catalog schema version: {0} (expected {CATALOG_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion(u32),
    #[error("catalog contains no valid launchable domains")]
    EmptyCatalog,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSupport {
    pub image: String,
    pub default_tag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub title: String,
    pub description: String,
    pub registry: String,
    pub default_version: String,
    pub container_name: String,
    pub volume_mount: String,
    pub default_storage_mount: String,
    pub remote_urls: Vec<String>,
    pub release_history_url: Option<String>,
    pub tags: Vec<String>,
    pub min_app_version: Option<String>,
    /// Populated when this domain is certified to run inside `NeurodeskAppX --headless`.
    pub vm_support: Option<VmSupport>,
}

impl CatalogEntry {
    /// Image reference used for Docker/Podman containers.
    pub fn container_image(&self, version: Option<&str>) -> String {
        let tag = version.unwrap_or(&self.default_version);
        format!("{}:{tag}", self.registry)
    }

    /// Image reference used for Built-in VM (`NeurodeskAppX`), if supported.
    pub fn vm_image(&self, version: Option<&str>) -> Option<String> {
        let vm = self.vm_support.as_ref()?;
        let tag = version
            .or(vm.default_tag.as_deref())
            .unwrap_or("latest");
        if vm.image.contains('@') || vm.image.rsplit('/').next().is_some_and(|s| s.contains(':')) {
            Some(vm.image.clone())
        } else {
            Some(format!("{}:{tag}", vm.image))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub entries: Vec<CatalogEntry>,
    pub warnings: Vec<String>,
}

impl Catalog {
    pub fn get(&self, id: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Parses and validates a `domains.json` payload.
    /// Invalid or incompatible individual entries are skipped with warnings;
    /// catalog-only domains (lacking `registry`/`containerName`) are ignored cleanly.
    pub fn parse_domains_json(
        raw: &str,
        app_version: &Version,
        fallback: Option<&Catalog>,
    ) -> Result<Self, CatalogError> {
        let doc: RawDomainsFile =
            serde_json::from_str(raw).map_err(|e| CatalogError::Json(e.to_string()))?;
        if doc.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(CatalogError::UnsupportedSchemaVersion(doc.schema_version));
        }

        let mut warnings = Vec::new();
        let mut by_id: BTreeMap<String, CatalogEntry> = BTreeMap::new();
        let mut seen_container_names: BTreeSet<String> = BTreeSet::new();

        for (id, raw_entry) in doc.domains {
            if !is_valid_container_id(&id) {
                warnings.push(format!("Skipped invalid domain id: {id:?}"));
                continue;
            }
            if is_catalog_only(&raw_entry) {
                continue;
            }
            let fallback_vm = fallback
                .and_then(|f| f.get(&id))
                .and_then(|e| e.vm_support.as_ref());
            match validate_entry(&id, raw_entry, app_version, fallback_vm) {
                Ok(entry) => {
                    if !seen_container_names.insert(entry.container_name.clone()) {
                        warnings.push(format!(
                            "Skipped duplicate containerName '{}' on domain '{id}'",
                            entry.container_name
                        ));
                        continue;
                    }
                    by_id.insert(id, entry);
                }
                Err(errs) => {
                    warnings.push(format!("Domain '{id}' rejected: {}", errs.join("; ")));
                    if let Some(prev) = fallback.and_then(|f| f.get(&id))
                        && seen_container_names.insert(prev.container_name.clone())
                    {
                        by_id.insert(id, prev.clone());
                    }
                }
            }
        }

        if by_id.is_empty() {
            return Err(CatalogError::EmptyCatalog);
        }

        Ok(Self {
            entries: by_id.into_values().collect(),
            warnings,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDomainsFile {
    schema_version: u32,
    domains: BTreeMap<String, RawDomainEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNdappxConfig {
    image: Option<String>,
    default_tag: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDomainEntry {
    title: Option<String>,
    description: Option<String>,
    registry: Option<String>,
    default_version: Option<String>,
    container_name: Option<String>,
    volume_mount: Option<String>,
    default_storage_mount: Option<String>,
    remote_url: Option<Vec<String>>,
    release_history_url: Option<String>,
    tags: Option<Vec<String>>,
    min_app_version: Option<String>,
    ndappx: Option<RawNdappxConfig>,
}

fn is_catalog_only(entry: &RawDomainEntry) -> bool {
    entry.registry.is_none()
        && entry.container_name.is_none()
        && entry.default_version.is_none()
}

fn validate_entry(
    id: &str,
    raw: RawDomainEntry,
    app_version: &Version,
    fallback_vm: Option<&VmSupport>,
) -> Result<CatalogEntry, Vec<String>> {
    let mut errors = Vec::new();

    if let Some(ref min_ver) = raw.min_app_version {
        match Version::parse(min_ver) {
            Ok(req) if app_version < &req => {
                errors.push(format!("requires app version >= {req}"));
            }
            Err(_) => errors.push(format!("invalid minAppVersion '{min_ver}'")),
            Ok(_) => {}
        }
    }

    let title = require_pattern(raw.title, "title", is_valid_title, &mut errors);
    let description = require_pattern(
        raw.description,
        "description",
        is_valid_description,
        &mut errors,
    );
    let registry = require_pattern(raw.registry, "registry", is_valid_registry, &mut errors);
    let default_version = require_pattern(
        raw.default_version,
        "defaultVersion",
        is_valid_tag,
        &mut errors,
    );
    let container_name = require_pattern(
        raw.container_name,
        "containerName",
        is_valid_docker_name,
        &mut errors,
    );
    let volume_mount = require_pattern(
        raw.volume_mount,
        "volumeMount",
        is_valid_docker_name,
        &mut errors,
    );
    let default_storage_mount = require_pattern(
        raw.default_storage_mount,
        "defaultStorageMount",
        is_valid_storage_mount,
        &mut errors,
    );

    let mut remote_urls = Vec::new();
    if let Some(urls) = raw.remote_url {
        if urls.len() > MAX_REMOTE_URLS {
            errors.push(format!("remoteUrl exceeds {MAX_REMOTE_URLS} entries"));
        }
        for u in urls {
            if is_valid_https_url(&u) {
                remote_urls.push(u);
            } else {
                errors.push(format!("invalid remoteUrl '{u}'"));
            }
        }
    }

    let release_history_url = match raw.release_history_url {
        Some(u) if is_valid_https_url(&u) => Some(u),
        Some(u) => {
            errors.push(format!("invalid releaseHistoryUrl '{u}'"));
            None
        }
        None => None,
    };

    let mut tags = Vec::new();
    if let Some(raw_tags) = raw.tags {
        if raw_tags.len() > MAX_TAGS {
            errors.push(format!("tags exceeds {MAX_TAGS} entries"));
        }
        for t in raw_tags {
            if is_valid_tag_label(&t) {
                tags.push(t);
            } else {
                errors.push(format!("invalid tag '{t}'"));
            }
        }
    }

    // Explicit VM support from catalog `ndappx.image`; when a remote catalog entry omits `ndappx`,
    // preserve the fallback (bundled) catalog's `vm_support` plus built-in compatibility mapping
    // for Neurodesktop (`neuroimaging`) until `apps-catalog` adds the `ndappx` field.
    let vm_support = match raw.ndappx {
        Some(cfg) => match cfg.image {
            Some(img) if is_valid_registry(&img) => Some(VmSupport {
                image: img,
                default_tag: cfg.default_tag.filter(|t| is_valid_tag(t)),
            }),
            Some(bad) => {
                errors.push(format!("invalid ndappx.image '{bad}'"));
                None
            }
            None => None,
        },
        None => fallback_vm.cloned().or_else(|| {
            (id == "neuroimaging").then(|| VmSupport {
                image: "ghcr.io/neurodesk/neurodesktop".to_owned(),
                default_tag: Some("latest".to_owned()),
            })
        }),
    };

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(CatalogEntry {
        id: id.to_owned(),
        title,
        description,
        registry,
        default_version,
        container_name,
        volume_mount,
        default_storage_mount,
        remote_urls,
        release_history_url,
        tags,
        min_app_version: raw.min_app_version,
        vm_support,
    })
}

fn require_pattern(
    value: Option<String>,
    field: &str,
    predicate: fn(&str) -> bool,
    errors: &mut Vec<String>,
) -> String {
    match value {
        Some(v) if predicate(&v) => v,
        Some(v) => {
            errors.push(format!("invalid {field} '{v}'"));
            String::new()
        }
        None => {
            errors.push(format!("missing {field}"));
            String::new()
        }
    }
}

pub fn is_valid_container_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    let mut prev_hyphen = false;
    for &b in &bytes[1..] {
        if b == b'-' {
            if prev_hyphen {
                return false;
            }
            prev_hyphen = true;
        } else if b.is_ascii_lowercase() || b.is_ascii_digit() {
            prev_hyphen = false;
        } else {
            return false;
        }
    }
    !prev_hyphen
}

pub fn is_valid_registry(s: &str) -> bool {
    if s.is_empty() || s.len() > 255 {
        return false;
    }
    let segments: Vec<&str> = s.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        if seg.is_empty() {
            return false;
        }
        let host_part = if idx == 0 {
            match seg.split_once(':') {
                Some((host, port)) => {
                    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
                        return false;
                    }
                    host
                }
                None => seg,
            }
        } else {
            seg
        };
        if host_part.is_empty()
            || !host_part.as_bytes()[0].is_ascii_lowercase()
                && !host_part.as_bytes()[0].is_ascii_digit()
        {
            return false;
        }
        if !host_part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
        {
            return false;
        }
        if !host_part
            .as_bytes()
            .last()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return false;
        }
    }
    true
}

pub fn is_valid_tag(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return false;
    }
    if !(bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_') {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn is_valid_docker_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn is_valid_storage_mount(s: &str) -> bool {
    is_valid_docker_name(s) && s != "." && s != ".."
}

pub fn is_valid_title(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes.iter().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'(' | b')' | b'-')
    })
}

pub fn is_valid_tag_label(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 40 || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'-'))
}

pub fn is_valid_description(s: &str) -> bool {
    !s.is_empty() && s.len() <= 2000 && !s.chars().any(|c| matches!(c, '<' | '>' | '&'))
}

pub fn is_valid_https_url(s: &str) -> bool {
    if s.chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\\'))
    {
        return false;
    }
    match Url::parse(s) {
        Ok(u) => {
            u.scheme() == "https"
                && u.host_str().is_some_and(|h| !h.is_empty())
                && u.username().is_empty()
                && u.password().is_none()
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLED: &str = include_str!("../../../assets/bundled-domains.json");

    #[test]
    fn parses_real_bundled_domains_json() {
        let catalog =
            Catalog::parse_domains_json(BUNDLED, &Version::new(2, 2, 0), None).unwrap();
        assert!(catalog.entries.len() >= 6, "expected real domains");
        let neuro = catalog.get("neuroimaging").expect("neuroimaging domain");
        assert_eq!(neuro.title, "neurodesk");
        assert!(neuro.vm_support.is_some());
        assert_eq!(
            neuro.vm_image(None).as_deref(),
            Some("ghcr.io/neurodesk/neurodesktop:latest")
        );

        let micro = catalog.get("microscopy").expect("microscopy domain");
        assert!(micro.vm_support.is_none());
    }

    #[test]
    fn rejects_shell_injection_and_http_urls() {
        let bad = r#"{
            "schemaVersion": 1,
            "domains": {
                "bad-domain": {
                    "title": "Bad",
                    "description": "ok",
                    "registry": "docker.io/foo;rm -rf /",
                    "defaultVersion": "latest",
                    "containerName": "bad",
                    "volumeMount": "bad-home",
                    "defaultStorageMount": "bad-storage",
                    "remoteUrl": ["http://insecure.example.com/"]
                }
            }
        }"#;
        let err = Catalog::parse_domains_json(bad, &Version::new(2, 2, 0), None).unwrap_err();
        assert_eq!(err, CatalogError::EmptyCatalog);
    }

    #[test]
    fn respects_min_app_version_gating() {
        let raw = r#"{
            "schemaVersion": 1,
            "domains": {
                "future": {
                    "title": "Future",
                    "description": "Needs v9",
                    "registry": "ghcr.io/scigetorg/future",
                    "defaultVersion": "latest",
                    "containerName": "future",
                    "volumeMount": "future-home",
                    "defaultStorageMount": "future-storage",
                    "minAppVersion": "9.0.0"
                }
            }
        }"#;
        let err = Catalog::parse_domains_json(raw, &Version::new(2, 2, 0), None).unwrap_err();
        assert_eq!(err, CatalogError::EmptyCatalog);
    }

    #[test]
    fn preserves_fallback_vm_support_when_remote_omits_ndappx() {
        let bundled = r#"{
            "schemaVersion": 1,
            "domains": {
                "genomics": {
                    "title": "genomics",
                    "description": "Genomics suite",
                    "registry": "ghcr.io/scigetorg/genomics",
                    "defaultVersion": "latest",
                    "containerName": "genomics",
                    "volumeMount": "genomics-home",
                    "defaultStorageMount": "genomics-storage",
                    "ndappx": {
                        "image": "ghcr.io/scigetorg/genomics-vm",
                        "defaultTag": "v1"
                    }
                }
            }
        }"#;
        let fallback =
            Catalog::parse_domains_json(bundled, &Version::new(2, 2, 0), None).unwrap();
        let remote_without_ndappx = r#"{
            "schemaVersion": 1,
            "domains": {
                "genomics": {
                    "title": "genomics",
                    "description": "Genomics suite refreshed",
                    "registry": "ghcr.io/scigetorg/genomics",
                    "defaultVersion": "2026-12",
                    "containerName": "genomics",
                    "volumeMount": "genomics-home",
                    "defaultStorageMount": "genomics-storage"
                }
            }
        }"#;
        let refreshed = Catalog::parse_domains_json(
            remote_without_ndappx,
            &Version::new(2, 2, 0),
            Some(&fallback),
        )
        .unwrap();
        let entry = refreshed.get("genomics").expect("genomics entry");
        assert_eq!(entry.default_version, "2026-12");
        assert_eq!(
            entry.vm_image(None).as_deref(),
            Some("ghcr.io/scigetorg/genomics-vm:v1")
        );
    }
}
