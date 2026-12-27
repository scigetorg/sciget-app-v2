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
use rune_update::trust::{SignatureMode, TargetSigningMeta, TrustPolicy};
use rune_update::zeroize::Zeroizing;

const SCENES: &[&str] = &[
    "catalog",
    "catalog-offline",
    "catalog-rosetta",
    "catalog-update-available",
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
    "settings-updates-checking",
    "settings-updates-available",
    "settings-updates-downloading",
    "settings-updates-ready",
    "settings-updates-downloaded",
    "settings-updates-error",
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
            if !(2..=3).contains(&rest.len()) {
                eprintln!("Usage: xtask generate-info-plist <OUT_PATH> <VERSION> [BUILD_NUMBER]");
                return ExitCode::FAILURE;
            }
            match generate_sciget_info_plist(&rest[1], rest.get(2).map(String::as_str)) {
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
            if !(4..=6).contains(&rest.len()) {
                eprintln!(
                    "Usage: xtask stage-macos-bundle <APP_BIN> <NDAPPX_BIN_OR_NONE> <OUT_APP_DIR> <VERSION> [BUILD_NUMBER] [ICON_ICNS]"
                );
                return ExitCode::FAILURE;
            }
            let ndappx = if rest[1] == "none" || rest[1].is_empty() {
                None
            } else {
                Some(Path::new(rest[1].as_str()))
            };
            let icon_icns = rest
                .get(5)
                .filter(|s| !s.is_empty() && s.as_str() != "none")
                .map(PathBuf::from)
                .or_else(|| {
                    let default = PathBuf::from("assets/icons/icon.icns");
                    default.is_file().then_some(default)
                });
            match stage_macos_app_bundle(
                Path::new(&rest[0]),
                ndappx,
                Path::new(&rest[2]),
                &rest[3],
                rest.get(4).map(String::as_str),
                icon_icns.as_deref(),
            ) {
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
                eprintln!(
                    "WARNING: SECRET_KEY_B64 below is a private Ed25519 release signing key. Store it only in GitHub Secrets (SCIGET_UPDATE_SIGNING_KEY) and clear your terminal history."
                );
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
        Some("render-homebrew-cask") => {
            let rest: Vec<String> = args.collect();
            match run_render_homebrew_cask(&rest) {
                Ok(out_path) => {
                    println!("Wrote verified Homebrew cask to {}", out_path.display());
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("render-homebrew-cask failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "Usage:\n  cargo run -p xtask -- snap-all [OUT_DIR]\n  cargo run -p xtask -- verify-openapi [PATH]\n  cargo run -p xtask -- generate-info-plist <OUT_PATH> <VERSION> [BUILD_NUMBER]\n  cargo run -p xtask -- stage-macos-bundle <APP_BIN> <NDAPPX_BIN|none> <OUT_APP_DIR> <VERSION> [BUILD_NUMBER] [ICON_ICNS]\n  cargo run -p xtask -- sign-macos-inside-out <APP> <HELPER> <ENTITLEMENTS> <IDENTITY> [--dry-run]\n  cargo run -p xtask -- keygen\n  cargo run -p xtask -- sign-manifest --version <VER> [--channel stable|beta] --sequence <N> --out <PATH> [--notes <TEXT>] --target <KEY>=<FILE>=<URL>...\n  cargo run -p xtask -- render-homebrew-cask --version <VER> --arm64-dmg <PATH> --x64-dmg <PATH> --out <PATH>"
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

/// Extracts Apple-compatible numeric dot-separated version components (e.g. `0.1.0-alpha.1` -> `0.1.0`).
fn numeric_macos_version(raw: &str) -> Result<String, String> {
    let core = raw.split(['-', '+']).next().unwrap_or("").trim();
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return Err(format!(
            "invalid macOS bundle version '{raw}' (expected 1-3 dot-separated integers)"
        ));
    }
    Ok(core.to_owned())
}

/// Generates Sciget App v2's deterministic macOS `Info.plist` XML via `rune-update`.
///
/// Apple requires `CFBundleShortVersionString` and `CFBundleVersion` to be 1–3 dot-separated
/// integers (no `-alpha.1` pre-release suffixes).
fn generate_sciget_info_plist(
    version: &str,
    build_number: Option<&str>,
) -> Result<String, String> {
    let short_ver = numeric_macos_version(version)?;
    let bundle_ver = match build_number.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => numeric_macos_version(b)?,
        None => short_ver.clone(),
    };
    let mut plist = InfoPlist::new("Sciget", "org.sciget.desktop", "sciget-app-v2", &bundle_ver)
        .with_short_version(&short_ver);
    plist.display_name = Some("Sciget".into());
    plist.icon_file = Some("Sciget.icns".into());
    plist.minimum_system_version = Some("13.0".into());
    plist.category = Some("public.app-category.developer-tools".into());
    plist.copyright = Some("Copyright © SciGet Contributors (BSD-3-Clause)".into());
    plist.url_schemes = vec![UrlScheme::new("org.sciget.desktop", vec!["sciget".into()])];
    // Preserve exact SemVer (including `-alpha.N` / `-beta.N`) for `rune-update`'s
    // `MacUpdateConfig.version_key` while keeping Apple's CFBundle* versions strictly numeric.
    plist
        .extra_strings
        .insert("ScigetFullVersion".into(), version.to_owned());
    render_info_plist(&plist).map_err(|e| e.to_string())
}

/// Assembles `Sciget.app/Contents/{Info.plist,MacOS/sciget-app-v2,Resources/Sciget.icns,Helpers/NeurodeskAppX}`.
fn stage_macos_app_bundle(
    app_bin: &Path,
    ndappx_bin: Option<&Path>,
    out_app_dir: &Path,
    version: &str,
    build_number: Option<&str>,
    icon_icns: Option<&Path>,
) -> Result<(), String> {
    let contents = out_app_dir.join("Contents");
    let macos_dir = contents.join("MacOS");
    fs::create_dir_all(&macos_dir).map_err(|e| e.to_string())?;
    fs::copy(app_bin, macos_dir.join("sciget-app-v2")).map_err(|e| e.to_string())?;

    if let Some(icon) = icon_icns {
        let resources_dir = contents.join("Resources");
        fs::create_dir_all(&resources_dir).map_err(|e| e.to_string())?;
        fs::copy(icon, resources_dir.join("Sciget.icns")).map_err(|e| e.to_string())?;
    }

    if let Some(helper) = ndappx_bin {
        let helpers_dir = contents.join("Helpers");
        fs::create_dir_all(&helpers_dir).map_err(|e| e.to_string())?;
        fs::copy(helper, helpers_dir.join("NeurodeskAppX")).map_err(|e| e.to_string())?;
    }

    let xml = generate_sciget_info_plist(version, build_number)?;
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
    let mut channel: String = "stable".into();
    let mut sequence: Option<u64> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut notes: Option<String> = None;
    let mut verify_pubkey_b64: Option<String> = None;
    let mut require_targets: Vec<String> = Vec::new();
    let mut allow_unsigned = false;
    let mut targets: Vec<TargetArtifactInput> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            "--channel" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "missing value for --channel".to_owned())?;
                if !matches!(raw.as_str(), "stable" | "beta") {
                    return Err(format!(
                        "invalid --channel '{raw}' (expected 'stable' or 'beta')"
                    ));
                }
                channel = raw.clone();
            }
            "--sequence" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "missing value for --sequence".to_owned())?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --sequence '{raw}': {e}"))?;
                if parsed == 0 {
                    return Err("--sequence must be >= 1".to_owned());
                }
                sequence = Some(parsed);
            }
            "--out" => {
                i += 1;
                out_path = args.get(i).map(PathBuf::from);
            }
            "--notes" => {
                i += 1;
                notes = args.get(i).cloned();
            }
            "--verify-pubkey" => {
                i += 1;
                verify_pubkey_b64 = args.get(i).cloned();
            }
            "--require-targets" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "missing value for --require-targets".to_owned())?;
                for key in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    require_targets.push(key.to_owned());
                }
            }
            "--allow-unsigned" => {
                allow_unsigned = true;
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
    let missing_required: Vec<&str> = require_targets
        .iter()
        .filter(|req| !targets.iter().any(|t| t.target_key == **req))
        .map(String::as_str)
        .collect();
    if !missing_required.is_empty() {
        return Err(format!(
            "missing required target artifacts: {}",
            missing_required.join(", ")
        ));
    }

    let keypair = match env::var("SCIGET_UPDATE_SIGNING_KEY") {
        Ok(raw) if !raw.trim().is_empty() => {
            let raw = Zeroizing::new(raw);
            let decoded = Zeroizing::new(
                STANDARD
                    .decode(raw.trim())
                    .map_err(|e| format!("invalid SCIGET_UPDATE_SIGNING_KEY base64: {e}"))?,
            );
            if decoded.len() != 32 {
                return Err(format!(
                    "SCIGET_UPDATE_SIGNING_KEY must decode to 32 bytes, got {}",
                    decoded.len()
                ));
            }
            let mut seed = Zeroizing::new([0u8; 32]);
            seed.copy_from_slice(&decoded);
            Some(Ed25519Keypair::from_secret(seed))
        }
        _ if allow_unsigned => None,
        _ => {
            return Err(
                "SCIGET_UPDATE_SIGNING_KEY is required to sign update manifests (pass --allow-unsigned only for unsigned dry-runs)"
                    .to_owned(),
            );
        }
    };

    if let Some(ref expected_pub) = verify_pubkey_b64 {
        let Some(ref kp) = keypair else {
            return Err("--verify-pubkey cannot be used with an unsigned manifest".into());
        };
        let actual_pub = kp.public_key_base64();
        if actual_pub != expected_pub.trim() {
            return Err(format!(
                "SCIGET_UPDATE_SIGNING_KEY public key mismatch: derived '{actual_pub}', expected '{}'",
                expected_pub.trim()
            ));
        }
    }

    let input = ManifestBuildInput {
        app: "sciget-app-v2".into(),
        artifact: "desktop".into(),
        channel,
        sequence,
        version: version.clone(),
        rollout_percent: 100,
        required: false,
        notes,
        targets: targets.clone(),
    };

    let manifest = build_and_sign_manifest(
        &input,
        keypair.as_ref().map(Ed25519Keypair::secret_key),
    )
    .map_err(|e| e.to_string())?;

    // Self-verify every target signature against the public key before writing to disk.
    if let Some(ref kp) = keypair {
        let pub_bytes = STANDARD
            .decode(kp.public_key_base64())
            .map_err(|e| format!("decode derived public key: {e}"))?;
        let pub_arr: [u8; 32] = pub_bytes
            .try_into()
            .map_err(|_| "derived public key length error".to_owned())?;
        let policy = TrustPolicy {
            ed25519_public_keys: vec![pub_arr],
            signature_mode: SignatureMode::Required,
            enforce_monotonic_sequence: true,
            ..Default::default()
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&manifest).map_err(|e| format!("reparse manifest: {e}"))?;
        for t in &targets {
            let sig = parsed["release"]["targets"][&t.target_key]["signature"].as_str();
            let meta = TargetSigningMeta {
                app: &input.app,
                artifact: &input.artifact,
                channel: &input.channel,
                sequence: input.sequence,
                version: &input.version,
                target_key: &t.target_key,
                size: t.size,
                checksum: t.checksum,
            };
            policy
                .verify_target(meta, sig, None)
                .map_err(|e| format!("self-verification failed for '{}': {e}", t.target_key))?;
        }
    }

    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&out_path, manifest).map_err(|e| e.to_string())?;
    Ok(out_path)
}

fn render_homebrew_cask_ruby(version: &str, arm64_sha256: &str, x64_sha256: &str) -> String {
    format!(
        r#"# Homebrew Cask for Sciget App v2 (org.sciget.desktop).
# Installs side-by-side alongside legacy Electron sciget-app.

cask "sciget-app-v2" do
  arch arm: "arm64", intel: "x64"

  version "{version}"
  sha256 arm:   "{arm64_sha256}",
         intel: "{x64_sha256}"

  url "https://github.com/scigetorg/sciget-app-v2/releases/download/v#{{version}}/Sciget-#{{version}}-macos-#{{arch}}.dmg"
  name "Sciget"
  desc "Native Rust desktop launcher for Sciget and Neurodesktop"
  homepage "https://github.com/scigetorg/sciget-app-v2"

  depends_on macos: ">= :ventura"

  app "Sciget.app"

  zap trash: [
    "~/Library/Application Support/org.sciget.desktop",
    "~/Library/Preferences/org.sciget.desktop.plist",
  ]
end
"#
    )
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let (_size, checksum) = sha256_reader(&mut file).map_err(|e| e.to_string())?;
    Ok(checksum.to_hex())
}

fn run_render_homebrew_cask(args: &[String]) -> Result<PathBuf, String> {
    let mut version: Option<String> = None;
    let mut arm64_dmg: Option<PathBuf> = None;
    let mut x64_dmg: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--version" => {
                i += 1;
                version = args.get(i).cloned();
            }
            "--arm64-dmg" => {
                i += 1;
                arm64_dmg = args.get(i).map(PathBuf::from);
            }
            "--x64-dmg" => {
                i += 1;
                x64_dmg = args.get(i).map(PathBuf::from);
            }
            "--out" => {
                i += 1;
                out_path = args.get(i).map(PathBuf::from);
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
        i += 1;
    }

    let version = version.ok_or_else(|| "missing --version".to_owned())?;
    let arm64_dmg = arm64_dmg.ok_or_else(|| "missing --arm64-dmg".to_owned())?;
    let x64_dmg = x64_dmg.ok_or_else(|| "missing --x64-dmg".to_owned())?;
    let out_path = out_path.ok_or_else(|| "missing --out".to_owned())?;

    let arm64_sha = sha256_file_hex(&arm64_dmg)?;
    let x64_sha = sha256_file_hex(&x64_dmg)?;
    let ruby = render_homebrew_cask_ruby(&version, &arm64_sha, &x64_sha);

    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&out_path, ruby).map_err(|e| e.to_string())?;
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
    fn generates_valid_sciget_info_plist_with_numeric_prerelease_versions_and_full_version() {
        let xml =
            generate_sciget_info_plist("0.2.0-alpha.1", Some("42")).expect("render Info.plist");
        assert!(xml.contains("<string>org.sciget.desktop</string>"));
        assert!(xml.contains("<string>sciget-app-v2</string>"));
        assert!(xml.contains("<string>Sciget.icns</string>"));
        assert!(xml.contains("<string>13.0</string>"));
        assert!(xml.contains("<string>sciget</string>"));
        assert!(xml.contains("<key>CFBundleShortVersionString</key>\n\t<string>0.2.0</string>"));
        assert!(xml.contains("<key>CFBundleVersion</key>\n\t<string>42</string>"));
        assert!(
            xml.contains("<key>ScigetFullVersion</key>\n\t<string>0.2.0-alpha.1</string>"),
            "ScigetFullVersion must preserve full SemVer prerelease string"
        );
    }

    #[test]
    fn xtask_scene_list_matches_app_state_scenes() {
        let state_src = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/app/src/state.rs"),
        )
        .expect("read crates/app/src/state.rs");
        let start = state_src
            .find("pub const SCENES: &[SceneEntry] = &[")
            .expect("find SCENES declaration");
        let block = &state_src[start..];
        let mut app_scenes = Vec::new();
        for line in block.lines().skip(1) {
            let trimmed = line.trim();
            if trimmed == "];" {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("(\"")
                && let Some(end) = rest.find('"')
            {
                app_scenes.push(rest[..end].to_owned());
            }
        }
        let xtask_scenes: Vec<String> = SCENES.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            xtask_scenes, app_scenes,
            "xtask SCENES drifted from crates/app/src/state.rs"
        );
    }

    #[test]
    fn stages_macos_bundle_with_icon_and_renders_verified_homebrew_cask() {
        let base = env::temp_dir().join(format!("xtask-bundle-cask-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let fake_bin = base.join("sciget-app-v2");
        let fake_icon = base.join("icon.icns");
        let app_dir = base.join("Sciget.app");
        fs::write(&fake_bin, b"binary").unwrap();
        fs::write(&fake_icon, b"icns-bytes").unwrap();

        stage_macos_app_bundle(
            &fake_bin,
            None,
            &app_dir,
            "0.1.0-alpha.1",
            Some("100"),
            Some(&fake_icon),
        )
        .expect("stage macOS bundle");
        assert!(app_dir.join("Contents/MacOS/sciget-app-v2").is_file());
        assert!(app_dir.join("Contents/Resources/Sciget.icns").is_file());
        assert!(app_dir.join("Contents/Info.plist").is_file());

        let arm_dmg = base.join("Sciget-0.1.0-alpha.1-macos-arm64.dmg");
        let x64_dmg = base.join("Sciget-0.1.0-alpha.1-macos-x64.dmg");
        let cask_out = base.join("sciget-app-v2.rb");
        fs::write(&arm_dmg, b"arm64-dmg-bytes").unwrap();
        fs::write(&x64_dmg, b"x64-dmg-bytes").unwrap();

        run_render_homebrew_cask(&[
            "--version".into(),
            "0.1.0-alpha.1".into(),
            "--arm64-dmg".into(),
            arm_dmg.display().to_string(),
            "--x64-dmg".into(),
            x64_dmg.display().to_string(),
            "--out".into(),
            cask_out.display().to_string(),
        ])
        .expect("render homebrew cask");

        let cask = fs::read_to_string(&cask_out).unwrap();
        let arm_sha = rune_update::packaging::sha256_checksum(b"arm64-dmg-bytes");
        let x64_sha = rune_update::packaging::sha256_checksum(b"x64-dmg-bytes");
        assert!(cask.contains("version \"0.1.0-alpha.1\""));
        assert!(cask.contains(&arm_sha.to_hex()));
        assert!(cask.contains(&x64_sha.to_hex()));
        assert!(!cask.contains("REPLACE_WITH_"));
        assert!(!cask.contains(":no_check"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sign_manifest_rejects_malformed_sequence_and_missing_key_by_default() {
        let err = run_sign_manifest(&[
            "--version".into(),
            "0.2.0".into(),
            "--sequence".into(),
            "not-a-number".into(),
            "--out".into(),
            "out.json".into(),
        ])
        .expect_err("malformed sequence must fail with parse error");
        assert!(err.contains("invalid --sequence"), "got: {err}");

        if env::var("SCIGET_UPDATE_SIGNING_KEY").is_err() {
            let tmp = env::temp_dir().join(format!("xtask-sign-test-{}", std::process::id()));
            fs::write(&tmp, b"payload").unwrap();
            let err = run_sign_manifest(&[
                "--version".into(),
                "0.2.0".into(),
                "--sequence".into(),
                "1".into(),
                "--out".into(),
                "out.json".into(),
                "--target".into(),
                format!("linux-x86_64={}=https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst", tmp.display()),
            ])
            .expect_err("missing signing key must fail without --allow-unsigned");
            let _ = fs::remove_file(&tmp);
            assert!(err.contains("SCIGET_UPDATE_SIGNING_KEY"), "got: {err}");
        }

        // --require-targets fails loudly when any expected platform archive is absent.
        let tmp = env::temp_dir().join(format!("xtask-req-targets-{}", std::process::id()));
        fs::write(&tmp, b"payload").unwrap();
        let err = run_sign_manifest(&[
            "--version".into(),
            "0.2.0".into(),
            "--channel".into(),
            "beta".into(),
            "--sequence".into(),
            "1".into(),
            "--allow-unsigned".into(),
            "--require-targets".into(),
            "linux-x86_64,darwin-aarch64".into(),
            "--out".into(),
            "out.json".into(),
            "--target".into(),
            format!("linux-x86_64={}=https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst", tmp.display()),
        ])
        .expect_err("missing required target must fail");
        let _ = fs::remove_file(&tmp);
        assert!(err.contains("darwin-aarch64"), "got: {err}");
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

    #[test]
    fn sign_manifest_produces_distinct_channel_bound_signatures_for_stable_and_beta() {
        let kp = generate_keypair().expect("keygen");
        let payload = b"dual-channel-signed-release-archive";
        let checksum = rune_update::packaging::sha256_checksum(payload);
        let target = TargetArtifactInput {
            target_key: "linux-x86_64".into(),
            url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.1.0/Sciget-linux-x86_64.tar.zst".into(),
            size: payload.len() as u64,
            checksum,
            patches: Vec::new(),
        };

        let stable_json = build_and_sign_manifest(
            &ManifestBuildInput {
                app: "sciget-app-v2".into(),
                artifact: "desktop".into(),
                channel: "stable".into(),
                sequence: 100,
                version: "0.1.0".into(),
                rollout_percent: 100,
                required: false,
                notes: None,
                targets: vec![target.clone()],
            },
            Some(kp.secret_key()),
        )
        .expect("sign stable manifest");

        let beta_json = build_and_sign_manifest(
            &ManifestBuildInput {
                app: "sciget-app-v2".into(),
                artifact: "desktop".into(),
                channel: "beta".into(),
                sequence: 100,
                version: "0.1.0".into(),
                rollout_percent: 100,
                required: false,
                notes: None,
                targets: vec![target],
            },
            Some(kp.secret_key()),
        )
        .expect("sign beta manifest");

        let stable_doc: serde_json::Value = serde_json::from_str(&stable_json).unwrap();
        let beta_doc: serde_json::Value = serde_json::from_str(&beta_json).unwrap();
        assert_eq!(stable_doc["channel"], "stable");
        assert_eq!(beta_doc["channel"], "beta");
        assert_ne!(
            stable_doc["release"]["targets"]["linux-x86_64"]["signature"],
            beta_doc["release"]["targets"]["linux-x86_64"]["signature"],
            "channel MUST be covered by Ed25519 signature"
        );
    }

    #[test]
    fn release_feed_guard_python_suite_passes() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../scripts/test_release_feed_guard.py");
        let python = if Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            "python3"
        } else {
            "python"
        };
        let output = Command::new(python)
            .arg("-B")
            .arg(&script)
            .output()
            .expect("run release_feed_guard python tests");
        assert!(
            output.status.success(),
            "release_feed_guard tests failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
