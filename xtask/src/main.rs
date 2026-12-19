use std::env;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rune_update::packaging::{
    Ed25519Keypair, InfoPlist, ManifestBuildInput, TargetArtifactInput, UrlScheme,
    build_and_sign_manifest, generate_keypair, render_info_plist, sha256_reader,
};
use rune_update::zeroize::Zeroizing;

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
            let _ = fs::create_dir_all(&out_dir);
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
                    println!(
                        "Verified {count} required ndappx OpenAPI endpoints in {}",
                        path.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("OpenAPI verification failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("generate-info-plist") => {
            let rest: Vec<String> = args.collect();
            if rest.len() != 2 {
                eprintln!("Usage: xtask generate-info-plist <OUT_PATH> <VERSION>");
                return ExitCode::FAILURE;
            }
            match generate_sciget_info_plist(&rest[1]) {
                Ok(xml) => {
                    let out = Path::new(&rest[0]);
                    if let Some(parent) = out.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if let Err(err) = fs::write(out, xml) {
                        eprintln!("Failed to write Info.plist: {err}");
                        return ExitCode::FAILURE;
                    }
                    println!("Wrote macOS Info.plist to {}", out.display());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Failed to generate Info.plist: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("stage-macos-bundle") => {
            let rest: Vec<String> = args.collect();
            if rest.len() != 4 {
                eprintln!(
                    "Usage: xtask stage-macos-bundle <APP_BIN> <NDAPPX_BIN_OR_NONE> <OUT_APP_DIR> <VERSION>"
                );
                return ExitCode::FAILURE;
            }
            let ndappx = if rest[1] == "none" || rest[1].is_empty() {
                None
            } else {
                Some(Path::new(rest[1].as_str()))
            };
            match stage_macos_app_bundle(Path::new(&rest[0]), ndappx, Path::new(&rest[2]), &rest[3])
            {
                Ok(()) => {
                    println!("Staged macOS app bundle at {}", rest[2]);
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Failed to stage macOS bundle: {err}");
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
        Some("keygen") => match generate_keypair() {
            Ok(kp) => {
                println!("PUBLIC_KEY_B64={}", kp.public_key_base64());
                println!("SECRET_KEY_B64={}", *kp.secret_key_base64());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Ed25519 keygen failed: {err}");
                ExitCode::FAILURE
            }
        },
        Some("sign-manifest") => {
            let rest: Vec<String> = args.collect();
            match run_sign_manifest(&rest) {
                Ok(out_path) => {
                    println!("Wrote signed update manifest to {}", out_path.display());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("sign-manifest failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "Usage:\n  cargo run -p xtask -- snap-all [OUT_DIR]\n  cargo run -p xtask -- verify-openapi [PATH]\n  cargo run -p xtask -- generate-info-plist <OUT_PATH> <VERSION>\n  cargo run -p xtask -- stage-macos-bundle <APP_BIN> <NDAPPX_BIN|none> <OUT_APP_DIR> <VERSION>\n  cargo run -p xtask -- sign-macos-inside-out <APP> <HELPER> <ENTITLEMENTS> <IDENTITY> [--dry-run]\n  cargo run -p xtask -- keygen\n  cargo run -p xtask -- sign-manifest --version <VER> --sequence <N> --out <PATH> [--notes <TEXT>] --target <KEY>=<FILE>=<URL>..."
            );
            ExitCode::FAILURE
        }
    }
}

fn verify_openapi(path: &Path) -> Result<usize, String> {
    let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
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

/// Generates Sciget App v2's deterministic macOS `Info.plist` XML via `rune-update`.
fn generate_sciget_info_plist(version: &str) -> Result<String, String> {
    let mut plist = InfoPlist::new("Sciget", "org.sciget.desktop", "sciget-app-v2", version);
    plist.display_name = Some("Sciget".into());
    plist.minimum_system_version = Some("13.0".into());
    plist.category = Some("public.app-category.developer-tools".into());
    plist.copyright = Some("Copyright © SciGet Contributors (BSD-3-Clause)".into());
    plist.url_schemes = vec![UrlScheme::new("org.sciget.desktop", vec!["sciget".into()])];
    render_info_plist(&plist).map_err(|e| e.to_string())
}

/// Assembles `Sciget.app/Contents/{Info.plist,MacOS/sciget-app-v2,Helpers/NeurodeskAppX}`.
fn stage_macos_app_bundle(
    app_bin: &Path,
    ndappx_bin: Option<&Path>,
    out_app_dir: &Path,
    version: &str,
) -> Result<(), String> {
    let contents = out_app_dir.join("Contents");
    let macos_dir = contents.join("MacOS");
    fs::create_dir_all(&macos_dir).map_err(|e| e.to_string())?;
    fs::copy(app_bin, macos_dir.join("sciget-app-v2")).map_err(|e| e.to_string())?;

    if let Some(helper) = ndappx_bin {
        let helpers_dir = contents.join("Helpers");
        fs::create_dir_all(&helpers_dir).map_err(|e| e.to_string())?;
        fs::copy(helper, helpers_dir.join("NeurodeskAppX")).map_err(|e| e.to_string())?;
    }

    let xml = generate_sciget_info_plist(version)?;
    fs::write(contents.join("Info.plist"), xml).map_err(|e| e.to_string())?;
    Ok(())
}

/// Builds Apple's inside-out signing sequence WITHOUT `--deep`:
/// 1. Sign nested `Contents/Helpers/NeurodeskAppX` with `com.apple.security.hypervisor` entitlement (when present).
/// 2. Sign outer `.app` bundle separately WITHOUT hypervisor entitlement and WITHOUT `--deep`.
/// 3. Verify strict signature integrity.
fn build_macos_inside_out_signing_plan(
    app_bundle: &Path,
    helper_rel_path: &str,
    helper_entitlements: &Path,
    identity: &str,
) -> Vec<(String, Vec<String>)> {
    let mut plan = Vec::new();
    if !helper_rel_path.is_empty() && helper_rel_path != "none" {
        let helper_full = app_bundle.join(helper_rel_path);
        plan.push((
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
        ));
    }
    plan.push((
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
    ));
    plan.push((
        "codesign".into(),
        vec![
            "--verify".into(),
            "--strict".into(),
            "--verbose=2".into(),
            app_bundle.display().to_string(),
        ],
    ));
    plan
}

fn run_sign_manifest(args: &[String]) -> Result<PathBuf, String> {
    let mut version: Option<String> = None;
    let mut sequence: Option<u64> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut notes: Option<String> = None;
    let mut targets: Vec<TargetArtifactInput> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            "--sequence" => {
                i += 1;
                sequence = args.get(i).and_then(|s| s.parse::<u64>().ok());
            }
            "--out" => {
                i += 1;
                out_path = args.get(i).map(PathBuf::from);
            }
            "--notes" => {
                i += 1;
                notes = args.get(i).cloned();
            }
            "--target" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or_else(|| "missing value for --target".to_owned())?;
                let parts: Vec<&str> = spec.splitn(3, '=').collect();
                if parts.len() != 3 {
                    return Err(format!(
                        "invalid --target '{spec}' (expected KEY=FILE=URL)"
                    ));
                }
                let mut file =
                    File::open(parts[1]).map_err(|e| format!("open {}: {e}", parts[1]))?;
                let (size, checksum) = sha256_reader(&mut file).map_err(|e| e.to_string())?;
                targets.push(TargetArtifactInput {
                    target_key: parts[0].to_owned(),
                    url: parts[2].to_owned(),
                    size,
                    checksum,
                    patches: Vec::new(),
                });
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let version = version.ok_or_else(|| "missing --version".to_owned())?;
    let sequence = sequence.ok_or_else(|| "missing --sequence".to_owned())?;
    let out_path = out_path.ok_or_else(|| "missing --out".to_owned())?;
    if targets.is_empty() {
        return Err("at least one --target KEY=FILE=URL is required".into());
    }

    let keypair = match env::var("SCIGET_UPDATE_SIGNING_KEY") {
        Ok(raw) if !raw.trim().is_empty() => {
            let decoded = STANDARD
                .decode(raw.trim())
                .map_err(|e| format!("invalid SCIGET_UPDATE_SIGNING_KEY base64: {e}"))?;
            let seed: [u8; 32] = decoded.try_into().map_err(|v: Vec<u8>| {
                format!(
                    "SCIGET_UPDATE_SIGNING_KEY must decode to 32 bytes, got {}",
                    v.len()
                )
            })?;
            Some(Ed25519Keypair::from_secret(Zeroizing::new(seed)))
        }
        _ => None,
    };

    let manifest = build_and_sign_manifest(
        &ManifestBuildInput {
            app: "sciget-app-v2".into(),
            artifact: "desktop".into(),
            channel: "stable".into(),
            sequence,
            version,
            rollout_percent: 100,
            required: false,
            notes,
            targets,
        },
        keypair.as_ref().map(Ed25519Keypair::secret_key),
    )
    .map_err(|e| e.to_string())?;

    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&out_path, manifest).map_err(|e| e.to_string())?;
    Ok(out_path)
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
        assert!(
            plan[0]
                .1
                .last()
                .unwrap()
                .ends_with("Contents/Helpers/NeurodeskAppX")
        );
        // Step 2 signs the outer app WITHOUT entitlements.
        assert!(!plan[1].1.contains(&"--entitlements".to_owned()));
        assert_eq!(plan[1].1.last().unwrap(), "dist/Sciget.app");
    }

    #[test]
    fn generates_valid_sciget_info_plist() {
        let xml = generate_sciget_info_plist("0.2.0").expect("render Info.plist");
        assert!(xml.contains("<string>org.sciget.desktop</string>"));
        assert!(xml.contains("<string>sciget-app-v2</string>"));
        assert!(xml.contains("<string>13.0</string>"));
        assert!(xml.contains("<string>sciget</string>"));
    }

    #[test]
    fn signs_manifest_with_ed25519_keypair() {
        let kp = generate_keypair().expect("keygen");
        let payload = b"sciget-release-archive";
        let checksum = rune_update::packaging::sha256_checksum(payload);
        let json = build_and_sign_manifest(
            &ManifestBuildInput {
                app: "sciget-app-v2".into(),
                artifact: "desktop".into(),
                channel: "stable".into(),
                sequence: 1,
                version: "0.2.0".into(),
                rollout_percent: 100,
                required: false,
                notes: None,
                targets: vec![TargetArtifactInput {
                    target_key: "darwin-aarch64".into(),
                    url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-macos-arm64.tar.zst".into(),
                    size: payload.len() as u64,
                    checksum,
                    patches: Vec::new(),
                }],
            },
            Some(kp.secret_key()),
        )
        .expect("signed manifest");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(parsed["schema"], 1);
        assert!(
            parsed["release"]["targets"]["darwin-aarch64"]["signature"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }
}
