use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const SCENES: &[&str] = &[
    "catalog",
    "catalog-offline",
    "engine-picker",
    "version-picker",
    "preflight",
    "pulling",
    "booting",
    "running-vm",
    "running-vm-gpu-fallback",
    "running-docker",
    "stopping",
    "failed",
    "settings",
    "settings-resources",
    "settings-storage",
    "settings-privacy",
    "settings-updates",
    "settings-advanced",
    "remote-connect",
    "consent",
    "about",
    "confirm-stop",
    "confirm-quit",
    "glass-desktop",
    "jupyter-window",
];

const REQUIRED_OPENAPI_PATHS: &[&str] = &[
    "/v1/info",
    "/v1/virtualization",
    "/v1/images/pull",
    "/v1/operations/{operation_id}",
    "/v1/vms",
    "/v1/vms/{vm_id}",
    "/v1/vms/{vm_id}/glass",
    "/v1/vms/{vm_id}/diagnostics",
    "/v1/vms/{vm_id}/screenshot",
    "/v1/vms/{vm_id}/stop",
    "/v1/shutdown",
];

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("snap-all") => {
            let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "target/snaps".into()));
            let _ = std::fs::create_dir_all(&out_dir);
            for scene in SCENES {
                let path = out_dir.join(format!("{scene}.png"));
                let status = Command::new("cargo")
                    .args([
                        "run",
                        "-p",
                        "sciget-app-v2",
                        "--",
                        "--scene",
                        scene,
                        "--snap",
                        path.to_str().unwrap(),
                        "--settle",
                    ])
                    .status()
                    .expect("run sciget-app-v2");
                if !status.success() {
                    eprintln!("snapshot failed for scene {scene}");
                    return ExitCode::FAILURE;
                }
            }
            println!(
                "Rendered {} scene snapshots to {}",
                SCENES.len(),
                out_dir.display()
            );
            ExitCode::SUCCESS
        }
        Some("verify-openapi") => {
            let path = PathBuf::from(
                args.next()
                    .unwrap_or_else(|| "third_party/ndappx/headless.openapi.json".into()),
            );
            match verify_openapi(&path) {
                Ok(count) => {
                    println!("Verified {count} required ndappx OpenAPI endpoints in {}", path.display());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("OpenAPI verification failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("sign-macos-inside-out") => {
            let rest: Vec<String> = args.collect();
            let dry_run = rest.iter().any(|a| a == "--dry-run");
            let positional: Vec<&str> = rest
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            if positional.len() != 4 {
                eprintln!(
                    "Usage: xtask sign-macos-inside-out <APP_BUNDLE> <HELPER_REL_PATH> <ENTITLEMENTS_PLIST> <IDENTITY> [--dry-run]"
                );
                return ExitCode::FAILURE;
            }
            let plan = build_macos_inside_out_signing_plan(
                Path::new(positional[0]),
                positional[1],
                Path::new(positional[2]),
                positional[3],
            );
            for cmd in &plan {
                println!("$ {} {}", cmd.0, cmd.1.join(" "));
                if !dry_run {
                    let status = Command::new(&cmd.0)
                        .args(&cmd.1)
                        .status()
                        .expect("invoke codesign");
                    if !status.success() {
                        eprintln!("codesign step failed");
                        return ExitCode::FAILURE;
                    }
                }
            }
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!(
                "Usage:\n  cargo run -p xtask -- snap-all [OUT_DIR]\n  cargo run -p xtask -- verify-openapi [PATH]\n  cargo run -p xtask -- sign-macos-inside-out <APP> <HELPER> <ENTITLEMENTS> <IDENTITY> [--dry-run]"
            );
            ExitCode::FAILURE
        }
    }
}

fn verify_openapi(path: &Path) -> Result<usize, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let json: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let paths = json
        .get("paths")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "missing top-level `paths` object".to_owned())?;
    let mut missing = Vec::new();
    for &req in REQUIRED_OPENAPI_PATHS {
        if !paths.contains_key(req) {
            missing.push(req);
        }
    }
    if !missing.is_empty() {
        return Err(format!("missing paths: {}", missing.join(", ")));
    }
    Ok(REQUIRED_OPENAPI_PATHS.len())
}

/// Builds Apple's inside-out signing sequence WITHOUT `--deep`:
/// 1. Sign nested `Contents/Helpers/NeurodeskAppX` with `com.apple.security.hypervisor` entitlement.
/// 2. Sign outer `.app` bundle separately WITHOUT hypervisor entitlement and WITHOUT `--deep`.
/// 3. Verify strict signature integrity.
fn build_macos_inside_out_signing_plan(
    app_bundle: &Path,
    helper_rel_path: &str,
    helper_entitlements: &Path,
    identity: &str,
) -> Vec<(String, Vec<String>)> {
    let helper_full = app_bundle.join(helper_rel_path);
    vec![
        (
            "codesign".into(),
            vec![
                "--force".into(),
                "--options".into(),
                "runtime".into(),
                "--timestamp".into(),
                "--entitlements".into(),
                helper_entitlements.display().to_string(),
                "--sign".into(),
                identity.into(),
                helper_full.display().to_string(),
            ],
        ),
        (
            "codesign".into(),
            vec![
                "--force".into(),
                "--options".into(),
                "runtime".into(),
                "--timestamp".into(),
                "--sign".into(),
                identity.into(),
                app_bundle.display().to_string(),
            ],
        ),
        (
            "codesign".into(),
            vec![
                "--verify".into(),
                "--strict".into(),
                "--verbose=2".into(),
                app_bundle.display().to_string(),
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendored_ndappx_openapi_contains_all_required_endpoints() {
        let spec = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../third_party/ndappx/headless.openapi.json");
        let count = verify_openapi(&spec).expect("valid OpenAPI spec");
        assert_eq!(count, REQUIRED_OPENAPI_PATHS.len());
    }

    #[test]
    fn macos_signing_plan_is_inside_out_and_never_uses_deep() {
        let plan = build_macos_inside_out_signing_plan(
            Path::new("dist/Sciget.app"),
            "Contents/Helpers/NeurodeskAppX",
            Path::new("packaging/macos/ndappx.entitlements.plist"),
            "Developer ID Application: Example",
        );
        assert_eq!(plan.len(), 3);
        for (_, args) in &plan {
            assert!(!args.contains(&"--deep".to_owned()), "must never use --deep");
        }
        // Step 1 signs the helper WITH entitlements.
        assert!(plan[0].1.contains(&"--entitlements".to_owned()));
        assert!(plan[0]
            .1
            .last()
            .unwrap()
            .ends_with("Contents/Helpers/NeurodeskAppX"));
        // Step 2 signs the outer app WITHOUT entitlements.
        assert!(!plan[1].1.contains(&"--entitlements".to_owned()));
        assert_eq!(plan[1].1.last().unwrap(), "dist/Sciget.app");
    }
}
