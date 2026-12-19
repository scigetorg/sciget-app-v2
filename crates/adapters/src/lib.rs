//! Backend adapters, catalog loading/caching, and platform integration.

use std::process::Command;

use sciget_core::{Availability, BackendKind, BlockCode, Catalog, CatalogError};
use semver::Version;

pub const BUNDLED_DOMAINS_JSON: &str = include_str!("../../../assets/bundled-domains.json");

/// Loads and validates the bundled offline catalog snapshot.
pub fn load_bundled_catalog(app_version: &Version) -> Result<Catalog, CatalogError> {
    Catalog::parse_domains_json(BUNDLED_DOMAINS_JSON, app_version, None)
}

/// Probes local availability of container engines (Docker / Podman) without spawning a shell.
pub fn probe_container_engine(kind: BackendKind) -> Availability {
    let bin = match kind {
        BackendKind::Docker => "docker",
        BackendKind::Podman => "podman",
        BackendKind::BuiltinVm => {
            return Availability::Blocked {
                code: BlockCode::VirtualizationUnavailable,
                hint: "Probe Built-in VM via NeurodeskAppX --headless /v1/virtualization".into(),
            };
        }
    };
    match Command::new(bin).arg("info").output() {
        Ok(out) if out.status.success() => Availability::Ready,
        Ok(_) => Availability::Blocked {
            code: BlockCode::DaemonNotRunning,
            hint: format!("{bin} is installed but its daemon is not reachable"),
        },
        Err(_) => Availability::Blocked {
            code: BlockCode::EngineMissing,
            hint: format!("Install {bin} or switch to Built-in VM"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalog_loads_cleanly() {
        let cat = load_bundled_catalog(&Version::new(2, 2, 0)).unwrap();
        assert!(cat.get("neuroimaging").is_some());
    }
}
