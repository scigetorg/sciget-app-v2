use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rune_update::packaging::{
    Ed25519Keypair, InfoPlist, ManifestBuildInput, TargetArtifactInput, UrlScheme,
    build_and_sign_manifest, generate_keypair, render_info_plist, sha256_reader,
};
use rune_update::tar_zst::{Policy as TarZstPolicy, is_zstd, unpack_file as unpack_tar_zst_file};
use rune_update::trust::{SignatureMode, TargetSigningMeta, TrustPolicy};
use rune_update::win_install::extract_archive as extract_zip_archive;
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
        Some("verify-archive") => {
            let rest: Vec<String> = args.collect();
            match run_verify_archive(&rest) {
                Ok(summary) => {
                    println!("{summary}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("verify-archive failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "Usage:\n  cargo run -p xtask -- snap-all [OUT_DIR]\n  cargo run -p xtask -- verify-openapi [PATH]\n  cargo run -p xtask -- generate-info-plist <OUT_PATH> <VERSION> [BUILD_NUMBER]\n  cargo run -p xtask -- stage-macos-bundle <APP_BIN> <NDAPPX_BIN|none> <OUT_APP_DIR> <VERSION> [BUILD_NUMBER] [ICON_ICNS]\n  cargo run -p xtask -- sign-macos-inside-out <APP> <HELPER> <ENTITLEMENTS> <IDENTITY> [--dry-run]\n  cargo run -p xtask -- keygen\n  cargo run -p xtask -- sign-manifest --version <VER> [--channel stable|beta] --sequence <N> --out <PATH> [--notes <TEXT>] --target <KEY>=<FILE>=<URL>...\n  cargo run -p xtask -- render-homebrew-cask --version <VER> --arm64-dmg <PATH> --x64-dmg <PATH> --out <PATH>\n  cargo run -p xtask -- verify-archive --archive <PATH> --binary <REL_PATH> --expected-version <VER> [--channel <stable|beta>] [--sha256 <HEX>] [--required-root <DIR>] [--require-file <REL_PATH>...] [--check-help <REL_BIN>[=<TEXT>]...] [--check-plist-version <REL_PLIST>] [--check-no-appledouble] [--check-warm-banner] [--check-codesign <REL_APP>] [--check-entitlement <REL_BIN>=<KEY>...]"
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

static VERIFY_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct VerifyTempDir(PathBuf);

impl VerifyTempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let base = env::temp_dir();
        for attempt in 0..32u64 {
            let seq = VERIFY_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let nonce = (nanos as u64)
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(seq.wrapping_shl(16) ^ attempt ^ u64::from(std::process::id()));
            let dir = base.join(format!("{prefix}-{}-{nonce:016x}", std::process::id()));
            let mut builder = DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!("create private temp dir {}: {err}", dir.display()));
                }
            }
        }
        Err("could not allocate unique private temp dir after 32 attempts".to_owned())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for VerifyTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Default)]
struct VerifyArchiveOptions {
    archive: PathBuf,
    binary_rel: String,
    expected_version: String,
    channel: Option<String>,
    expected_sha256: Option<String>,
    required_root: Option<String>,
    require_files: Vec<String>,
    help_checks: Vec<(String, Option<String>)>,
    plist_rel: Option<String>,
    check_no_appledouble: bool,
    check_warm_banner: bool,
    codesign_rel: Option<String>,
    entitlement_checks: Vec<(String, String)>,
}

fn validate_safe_rel_path(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains(['\\', '\0']) {
        return Err(format!("invalid relative path '{raw}'"));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!("expected relative path, got '{raw}'"));
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            _ => return Err(format!("unsafe path component in '{raw}'")),
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("empty relative path '{raw}'"));
    }
    Ok(clean)
}

fn ensure_extracted_file(root: &Path, raw_rel: &str) -> Result<PathBuf, String> {
    let rel = validate_safe_rel_path(raw_rel)?;
    let full = root.join(&rel);
    let meta = fs::symlink_metadata(&full)
        .map_err(|e| format!("expected extracted file '{raw_rel}' missing: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "expected extracted regular file '{raw_rel}', found symlink or non-file"
        ));
    }
    Ok(full)
}

fn ensure_extracted_entry(root: &Path, raw_rel: &str) -> Result<PathBuf, String> {
    let rel = validate_safe_rel_path(raw_rel)?;
    let full = root.join(&rel);
    let meta = fs::symlink_metadata(&full)
        .map_err(|e| format!("expected extracted entry '{raw_rel}' missing: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "expected extracted entry '{raw_rel}' is a symlink"
        ));
    }
    Ok(full)
}

fn check_tree_has_no_appledouble(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("read extracted dir {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("._") {
                return Err(format!(
                    "found AppleDouble metadata entry '{}' inside release archive",
                    entry.path().display()
                ));
            }
            let ft = entry
                .file_type()
                .map_err(|e| format!("inspect {}: {e}", entry.path().display()))?;
            if ft.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

fn ensure_extracted_executable(root: &Path, raw_rel: &str) -> Result<PathBuf, String> {
    let path = ensure_extracted_file(root, raw_rel)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("inspect permissions of '{raw_rel}': {e}"))?;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "expected extracted executable '{raw_rel}' to have execute permission bit set"
            ));
        }
    }
    Ok(path)
}

/// Executes a command, retrying briefly on Linux `ETXTBSY` (`ExecutableFileBusy`) which can occur
/// when concurrent test threads write and immediately exec freshly created scripts/binaries.
fn run_command_with_etxtbsy_retry(mut build: impl FnMut() -> Command) -> io::Result<Output> {
    let mut backoff_ms = 10u64;
    for attempt in 0..6 {
        match build().output() {
            Ok(out) => return Ok(out),
            Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy && attempt < 5 => {
                thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(160);
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop returns on final attempt")
}

fn strip_xml_comments(xml: &str) -> Result<String, String> {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let Some(end) = after.find("-->") else {
            return Err("unterminated XML comment in plist".to_owned());
        };
        rest = &after[end + 3..];
    }
    out.push_str(rest);
    Ok(out)
}

fn extract_plist_dict_body(xml: &str) -> Result<String, String> {
    let clean = strip_xml_comments(xml)?;
    let plist_start = clean
        .find("<plist")
        .ok_or_else(|| "missing <plist> root element".to_owned())?;
    let plist_end = clean
        .rfind("</plist>")
        .ok_or_else(|| "missing </plist> closing tag".to_owned())?;
    if plist_end <= plist_start {
        return Err("malformed <plist> tags".to_owned());
    }
    let inner = &clean[plist_start..plist_end];
    let dict_start = inner
        .find("<dict>")
        .ok_or_else(|| "missing <dict> inside <plist>".to_owned())?;
    let dict_end = inner
        .rfind("</dict>")
        .ok_or_else(|| "missing </dict> inside <plist>".to_owned())?;
    if dict_end <= dict_start {
        return Err("malformed <dict> inside <plist>".to_owned());
    }
    Ok(inner[dict_start + "<dict>".len()..dict_end].to_owned())
}

fn extract_plist_string_value(xml: &str, key: &str) -> Result<Option<String>, String> {
    let body = extract_plist_dict_body(xml)?;
    let needle = format!("<key>{key}</key>");
    let Some(pos) = body.find(&needle) else {
        return Ok(None);
    };
    let after_key = body[pos + needle.len()..].trim_start();
    let Some(after_open) = after_key.strip_prefix("<string>") else {
        return Err(format!("plist key '{key}' is not followed by <string>"));
    };
    let Some(end) = after_open.find("</string>") else {
        return Err(format!("unterminated <string> for plist key '{key}'"));
    };
    Ok(Some(after_open[..end].to_owned()))
}

fn extract_plist_bool_value(xml: &str, key: &str) -> Result<Option<bool>, String> {
    let body = extract_plist_dict_body(xml)?;
    let needle = format!("<key>{key}</key>");
    let Some(pos) = body.find(&needle) else {
        return Ok(None);
    };
    let after_key = body[pos + needle.len()..].trim_start();
    if after_key.starts_with("<true/>") || after_key.starts_with("<true />") {
        Ok(Some(true))
    } else if after_key.starts_with("<false/>") || after_key.starts_with("<false />") {
        Ok(Some(false))
    } else {
        Err(format!("plist key '{key}' is not followed by <true/> or <false/>"))
    }
}

fn build_expected_channel(version: &str, override_channel: Option<&str>) -> Result<String, String> {
    if let Some(ch) = override_channel {
        if !matches!(ch, "stable" | "beta") {
            return Err(format!(
                "invalid --channel '{ch}' (expected 'stable' or 'beta')"
            ));
        }
        return Ok(ch.to_owned());
    }
    Ok(if version.contains('-') {
        "beta".to_owned()
    } else {
        "stable".to_owned()
    })
}

fn verify_archive(opts: &VerifyArchiveOptions) -> Result<String, String> {
    if opts.expected_version.trim().is_empty() {
        return Err("missing --expected-version".to_owned());
    }
    let channel = build_expected_channel(&opts.expected_version, opts.channel.as_deref())?;
    let expected_banner = format!("sciget-app-v2 {} ({channel})", opts.expected_version);

    // 1. Stream archive through `rune-update`'s SHA-256 reader and check header magic.
    let mut file = File::open(&opts.archive)
        .map_err(|e| format!("open archive '{}': {e}", opts.archive.display()))?;
    let (archive_size, checksum) = sha256_reader(&mut file)
        .map_err(|e| format!("hash archive '{}': {e}", opts.archive.display()))?;
    drop(file);
    if archive_size == 0 {
        return Err(format!("archive '{}' is empty", opts.archive.display()));
    }
    let actual_sha256 = checksum.to_hex();
    if let Some(ref expected_hex) = opts.expected_sha256 {
        let want = expected_hex.trim().to_ascii_lowercase();
        if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid --sha256 digest '{expected_hex}'"));
        }
        if actual_sha256 != want {
            return Err(format!(
                "archive SHA-256 mismatch: expected {want}, got {actual_sha256}"
            ));
        }
    }

    let mut magic = [0u8; 4];
    {
        let mut f = File::open(&opts.archive)
            .map_err(|e| format!("reopen archive '{}': {e}", opts.archive.display()))?;
        f.read_exact(&mut magic)
            .map_err(|e| format!("read archive header '{}': {e}", opts.archive.display()))?;
    }
    let archive_name_lower = opts
        .archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_zst_magic = is_zstd(&magic);
    let is_zip_magic = magic.starts_with(b"PK\x03\x04") || magic.starts_with(b"PK\x05\x06");

    if archive_name_lower.ends_with(".tar.zst") && !is_zst_magic {
        return Err(format!(
            "archive '{}' does not have a valid Zstandard magic header",
            opts.archive.display()
        ));
    }
    if archive_name_lower.ends_with(".zip") && !is_zip_magic {
        return Err(format!(
            "archive '{}' does not have a valid ZIP magic header",
            opts.archive.display()
        ));
    }

    // 2. Unpack using `rune-update`'s own hardened `.tar.zst` / `.zip` extractors into a clean temp dir.
    let temp = VerifyTempDir::new("xtask-verify-archive")?;
    let extract_dir = temp.path();

    if is_zst_magic {
        let policy = TarZstPolicy {
            symlinks: false,
            allow_extended_headers: true,
            portable_names: true,
            required_root: opts.required_root.as_deref(),
            ..TarZstPolicy::default()
        };
        unpack_tar_zst_file(&opts.archive, extract_dir, policy)
            .map_err(|e| format!("rune-update .tar.zst extraction failed: {e}"))?;
    } else if is_zip_magic {
        extract_zip_archive(&opts.archive, extract_dir)
            .map_err(|e| format!("rune-update .zip extraction failed: {e}"))?;
        if let Some(ref req_root) = opts.required_root {
            let mut found_root = false;
            for entry in fs::read_dir(extract_dir)
                .map_err(|e| format!("inspect extracted zip root: {e}"))?
            {
                let entry = entry.map_err(|e| format!("read extracted zip entry: {e}"))?;
                let name = entry.file_name();
                if name.to_string_lossy() != *req_root {
                    return Err(format!(
                        "unexpected top-level ZIP entry '{}' (expected only '{req_root}')",
                        name.to_string_lossy()
                    ));
                }
                if !entry
                    .file_type()
                    .map_err(|e| format!("inspect top-level entry: {e}"))?
                    .is_dir()
                {
                    return Err(format!("required ZIP root '{req_root}' is not a directory"));
                }
                found_root = true;
            }
            if !found_root {
                return Err(format!("ZIP archive missing required root '{req_root}'"));
            }
        }
    } else {
        return Err(format!(
            "unsupported or corrupt archive format for '{}' (expected .tar.zst or .zip)",
            opts.archive.display()
        ));
    }

    // 3. Verify extracted contents (AppleDouble absence, required files, plist version).
    if opts.check_no_appledouble {
        check_tree_has_no_appledouble(extract_dir)?;
    }

    let binary_path = ensure_extracted_executable(extract_dir, &opts.binary_rel)?;
    for req in &opts.require_files {
        let _ = ensure_extracted_file(extract_dir, req)?;
    }

    if let Some(ref plist_rel) = opts.plist_rel {
        let plist_path = ensure_extracted_file(extract_dir, plist_rel)?;
        let plist_xml = fs::read_to_string(&plist_path)
            .map_err(|e| format!("read extracted plist '{plist_rel}': {e}"))?;
        let actual_plist_ver = extract_plist_string_value(&plist_xml, "ScigetFullVersion")
            .map_err(|e| format!("invalid plist '{plist_rel}': {e}"))?
            .ok_or_else(|| format!("'{plist_rel}' missing ScigetFullVersion string key"))?;
        if actual_plist_ver != opts.expected_version {
            return Err(format!(
                "Info.plist ScigetFullVersion mismatch: expected '{}', got '{actual_plist_ver}'",
                opts.expected_version
            ));
        }
    }

    // 4. Execute extracted binary `--version` (and optional `RUNE_STAGE_WARM=1`) and match banner.
    let out = run_command_with_etxtbsy_retry(|| {
        let mut cmd = Command::new(&binary_path);
        cmd.arg("--version");
        cmd
    })
    .map_err(|e| format!("execute '{}' --version: {e}", binary_path.display()))?;
    if !out.status.success() {
        return Err(format!(
            "extracted binary '{}' --version exited with {}: {}",
            opts.binary_rel,
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let actual_banner = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if actual_banner != expected_banner {
        return Err(format!(
            "--version banner mismatch for '{}': expected '{expected_banner}', got '{actual_banner}'",
            opts.binary_rel
        ));
    }

    if opts.check_warm_banner {
        let warm_out = run_command_with_etxtbsy_retry(|| {
            let mut cmd = Command::new(&binary_path);
            cmd.env("RUNE_STAGE_WARM", "1").arg("--version");
            cmd
        })
        .map_err(|e| {
            format!(
                "execute RUNE_STAGE_WARM=1 '{}' --version: {e}",
                binary_path.display()
            )
        })?;
        if !warm_out.status.success() {
            return Err(format!(
                "extracted binary RUNE_STAGE_WARM=1 '{}' --version exited with {}: {}",
                opts.binary_rel,
                warm_out.status,
                String::from_utf8_lossy(&warm_out.stderr).trim()
            ));
        }
        let warm_banner = String::from_utf8_lossy(&warm_out.stdout).trim().to_owned();
        if warm_banner != expected_banner {
            return Err(format!(
                "RUNE_STAGE_WARM=1 --version banner mismatch: expected '{expected_banner}', got '{warm_banner}'"
            ));
        }
    }

    // 5. Execute any required helper `--help` checks (verifying executable bit on Unix + output).
    for (helper_rel, expected_substr) in &opts.help_checks {
        let helper_path = ensure_extracted_executable(extract_dir, helper_rel)?;
        let help_out = run_command_with_etxtbsy_retry(|| {
            let mut cmd = Command::new(&helper_path);
            cmd.arg("--help");
            cmd
        })
        .map_err(|e| format!("execute '{helper_rel}' --help: {e}"))?;
        if !help_out.status.success() {
            return Err(format!(
                "extracted helper '{helper_rel}' --help exited with {}: {}",
                help_out.status,
                String::from_utf8_lossy(&help_out.stderr).trim()
            ));
        }
        if let Some(substr) = expected_substr {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&help_out.stdout),
                String::from_utf8_lossy(&help_out.stderr)
            );
            if !combined.contains(substr) {
                return Err(format!(
                    "extracted helper '{helper_rel}' --help output missing expected text '{substr}'"
                ));
            }
        }
    }

    // 6. Optional macOS signature & entitlement verification on extracted payload.
    if let Some(ref codesign_rel) = opts.codesign_rel {
        let target = ensure_extracted_entry(extract_dir, codesign_rel)?;
        let cs = Command::new("codesign")
            .args(["--verify", "--deep", "--strict", "--verbose=2"])
            .arg(&target)
            .output()
            .map_err(|e| format!("invoke codesign --verify on '{codesign_rel}': {e}"))?;
        if !cs.status.success() {
            return Err(format!(
                "codesign --verify --deep --strict failed for '{codesign_rel}': {}",
                String::from_utf8_lossy(&cs.stderr).trim()
            ));
        }
    }

    for (rel_bin, entitlement_key) in &opts.entitlement_checks {
        let target = ensure_extracted_executable(extract_dir, rel_bin)?;
        let ent = Command::new("codesign")
            .args(["-d", "--entitlements", "-", "--xml"])
            .arg(&target)
            .output()
            .map_err(|e| format!("invoke codesign -d --entitlements on '{rel_bin}': {e}"))?;
        if !ent.status.success() {
            return Err(format!(
                "codesign -d --entitlements failed for '{rel_bin}': {}",
                String::from_utf8_lossy(&ent.stderr).trim()
            ));
        }
        let xml = String::from_utf8_lossy(&ent.stdout);
        let enabled = extract_plist_bool_value(&xml, entitlement_key).map_err(|e| {
            format!("parse entitlements plist for '{rel_bin}': {e}")
        })?;
        if enabled != Some(true) {
            return Err(format!(
                "extracted binary '{rel_bin}' does not have entitlement '{entitlement_key}' set to <true/>"
            ));
        }
    }

    Ok(format!(
        "Verified release archive {} ({archive_size} bytes, sha256={actual_sha256}, banner='{actual_banner}')",
        opts.archive.display()
    ))
}

fn run_verify_archive(args: &[String]) -> Result<String, String> {
    let mut opts = VerifyArchiveOptions::default();
    let mut has_archive = false;
    let mut has_binary = false;
    let mut has_version = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--archive" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --archive".to_owned())?;
                opts.archive = PathBuf::from(v);
                has_archive = true;
            }
            "--binary" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --binary".to_owned())?;
                opts.binary_rel = v.clone();
                has_binary = true;
            }
            "--expected-version" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --expected-version".to_owned())?;
                opts.expected_version = v.clone();
                has_version = true;
            }
            "--channel" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --channel".to_owned())?;
                opts.channel = Some(v.clone());
            }
            "--sha256" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --sha256".to_owned())?;
                opts.expected_sha256 = Some(v.clone());
            }
            "--required-root" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --required-root".to_owned())?;
                opts.required_root = Some(v.clone());
            }
            "--require-file" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --require-file".to_owned())?;
                opts.require_files.push(v.clone());
            }
            "--check-help" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or_else(|| "missing value for --check-help".to_owned())?;
                let (rel, expected) = match spec.split_once('=') {
                    Some((r, text)) if !text.is_empty() => (r, Some(text.to_owned())),
                    Some((r, _)) => (r, None),
                    None => (spec.as_str(), None),
                };
                if rel.is_empty() {
                    return Err(format!("invalid --check-help '{spec}' (empty path)"));
                }
                opts.help_checks.push((rel.to_owned(), expected));
            }
            "--check-plist-version" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --check-plist-version".to_owned())?;
                opts.plist_rel = Some(v.clone());
            }
            "--check-no-appledouble" => {
                opts.check_no_appledouble = true;
            }
            "--check-warm-banner" => {
                opts.check_warm_banner = true;
            }
            "--check-codesign" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| "missing value for --check-codesign".to_owned())?;
                opts.codesign_rel = Some(v.clone());
            }
            "--check-entitlement" => {
                i += 1;
                let spec = args
                    .get(i)
                    .ok_or_else(|| "missing value for --check-entitlement".to_owned())?;
                let (rel, key) = spec.split_once('=').ok_or_else(|| {
                    format!("invalid --check-entitlement '{spec}' (expected REL_BIN=ENTITLEMENT_KEY)")
                })?;
                if rel.is_empty() || key.is_empty() {
                    return Err(format!(
                        "invalid --check-entitlement '{spec}' (empty path or key)"
                    ));
                }
                opts.entitlement_checks
                    .push((rel.to_owned(), key.to_owned()));
            }
            other => return Err(format!("unknown flag '{other}'")),
        }
        i += 1;
    }

    if !has_archive {
        return Err("missing --archive".to_owned());
    }
    if !has_binary {
        return Err("missing --binary".to_owned());
    }
    if !has_version {
        return Err("missing --expected-version".to_owned());
    }

    verify_archive(&opts)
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

    /// Minimal RFC 8878 raw-block Zstandard frame encoder for deterministic cross-OS tests.
    fn wrap_zstd_raw_frame(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 32);
        // ZSTD_MAGIC (little-endian 0xFD2FB528)
        out.extend_from_slice(&[0x28, 0xB5, 0x2F, 0xFD]);
        // FHD = 0x00 (streaming, window descriptor follows),
        // Window_Descriptor = 0x38 (exponent 7 => 128 KiB window, >= MAX_BLOCK).
        out.push(0x00);
        out.push(0x38);
        // Emit <= 64 KiB raw blocks (Block_Type = 0).
        const MAX_BLOCK: usize = 64 * 1024;
        if payload.is_empty() {
            let hdr: u32 = 1; // Last_Block = 1, Block_Type = 0, Block_Size = 0
            out.extend_from_slice(&hdr.to_le_bytes()[..3]);
            return out;
        }
        let mut offset = 0;
        while offset < payload.len() {
            let end = (offset + MAX_BLOCK).min(payload.len());
            let chunk = &payload[offset..end];
            let last = u32::from(end == payload.len());
            let hdr: u32 = last | ((chunk.len() as u32) << 3);
            out.extend_from_slice(&hdr.to_le_bytes()[..3]);
            out.extend_from_slice(chunk);
            offset = end;
        }
        out
    }

    /// Minimal POSIX ustar tar builder supporting regular files, directories, and symlinks.
    fn build_test_tar_zst_raw(entries: &[(&str, &[u8], u32, u8, &str)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for &(name, data, mode, typeflag, linkname) in entries {
            let mut header = [0u8; 512];
            let name_bytes = name.as_bytes();
            assert!(name_bytes.len() <= 100, "test entry name too long: {name}");
            header[..name_bytes.len()].copy_from_slice(name_bytes);
            let mode_str = format!("{mode:07o}\0");
            header[100..108].copy_from_slice(mode_str.as_bytes());
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            let size_str = format!("{:011o}\0", data.len());
            header[124..136].copy_from_slice(size_str.as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].fill(b' ');
            header[156] = typeflag;
            let link_bytes = linkname.as_bytes();
            assert!(link_bytes.len() <= 100, "test linkname too long: {linkname}");
            header[157..157 + link_bytes.len()].copy_from_slice(link_bytes);
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            let cksum_str = format!("{checksum:06o}\0 ");
            header[148..156].copy_from_slice(cksum_str.as_bytes());
            tar.extend_from_slice(&header);
            tar.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar.resize(tar.len() + (512 - rem), 0);
            }
        }
        // Two 512-byte zero EOF blocks.
        tar.resize(tar.len() + 1024, 0);
        wrap_zstd_raw_frame(&tar)
    }

    fn build_test_tar_zst(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let raw: Vec<(&str, &[u8], u32, u8, &str)> = entries
            .iter()
            .map(|&(name, data, mode)| {
                let tf = if name.ends_with('/') { b'5' } else { b'0' };
                (name, data, mode, tf, "")
            })
            .collect();
        build_test_tar_zst_raw(&raw)
    }

    fn ieee_crc32(bytes: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// Minimal stored-method ZIP builder compatible with `rune-update`'s strict ZIP extractor.
    fn build_test_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, executable) in entries {
            let offset = out.len() as u32;
            let crc = ieee_crc32(data);
            let name_b = name.as_bytes();
            let ext_attrs: u32 = if executable {
                0o100755u32 << 16
            } else {
                0o100644u32 << 16
            };

            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0x0021u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_b);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            cd.extend_from_slice(&0x0314u16.to_le_bytes()); // Unix + 2.0
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0x0800u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0x0021u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&ext_attrs.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_b);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn mock_script(name_base: &str, output_text: &str) -> (String, Vec<u8>) {
        #[cfg(windows)]
        {
            (
                format!("{name_base}.cmd"),
                format!("@echo off\r\necho {output_text}\r\n").into_bytes(),
            )
        }
        #[cfg(not(windows))]
        {
            (
                name_base.to_owned(),
                format!("#!/bin/sh\nprintf '%s\\n' '{output_text}'\n").into_bytes(),
            )
        }
    }

    #[test]
    fn verify_archive_round_trips_tar_zst_and_rejects_corrupt_or_mismatched_payloads() {
        let dir = VerifyTempDir::new("xtask-verify-tarzst-test").unwrap();
        let (bin_name, bin_bytes) =
            mock_script("sciget-app-v2", "sciget-app-v2 0.1.0-alpha.6 (beta)");
        let (helper_name, helper_bytes) = mock_script("NeurodeskAppX", "Usage of NeurodeskAppX:");
        let plist = generate_sciget_info_plist("0.1.0-alpha.6", Some("123")).unwrap();
        let bin_rel = format!("Sciget.app/Contents/MacOS/{bin_name}");
        let helper_rel = format!("Sciget.app/Contents/Helpers/{helper_name}");
        let archive_bytes = build_test_tar_zst(&[
            (&bin_rel, &bin_bytes, 0o755),
            ("Sciget.app/Contents/Info.plist", plist.as_bytes(), 0o644),
            (&helper_rel, &helper_bytes, 0o755),
        ]);
        let archive_path = dir.path().join("Sciget-darwin-aarch64.tar.zst");
        fs::write(&archive_path, &archive_bytes).unwrap();
        let sha_hex = rune_update::packaging::sha256_checksum(&archive_bytes).to_hex();

        // 1. Happy path: valid .tar.zst with required root, plist, executable helper --help, sha256, warm banner.
        let summary = run_verify_archive(&[
            "--archive".into(),
            archive_path.display().to_string(),
            "--binary".into(),
            bin_rel.clone(),
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
            "--channel".into(),
            "beta".into(),
            "--sha256".into(),
            sha_hex,
            "--required-root".into(),
            "Sciget.app".into(),
            "--require-file".into(),
            helper_rel.clone(),
            "--check-help".into(),
            format!("{helper_rel}=Usage of NeurodeskAppX"),
            "--check-plist-version".into(),
            "Sciget.app/Contents/Info.plist".into(),
            "--check-no-appledouble".into(),
            "--check-warm-banner".into(),
        ])
        .expect("valid .tar.zst archive must verify");
        assert!(summary.contains("sciget-app-v2 0.1.0-alpha.6 (beta)"));

        // 2. Wrong expected version banner fails.
        let banner_err = run_verify_archive(&[
            "--archive".into(),
            archive_path.display().to_string(),
            "--binary".into(),
            bin_rel.clone(),
            "--expected-version".into(),
            "0.2.0".into(),
        ])
        .expect_err("wrong version banner must fail");
        assert!(
            banner_err.contains("banner mismatch"),
            "unexpected error: {banner_err}"
        );

        // 3. Wrong --required-root fails.
        let root_err = run_verify_archive(&[
            "--archive".into(),
            archive_path.display().to_string(),
            "--binary".into(),
            bin_rel.clone(),
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
            "--required-root".into(),
            "Other.app".into(),
        ])
        .expect_err("wrong required root must fail");
        assert!(
            root_err.contains("escapes required root"),
            "unexpected error: {root_err}"
        );

        // 4. Helper --check-help substring mismatch fails.
        let help_err = run_verify_archive(&[
            "--archive".into(),
            archive_path.display().to_string(),
            "--binary".into(),
            bin_rel.clone(),
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
            "--check-help".into(),
            format!("{helper_rel}=Nonexistent Banner"),
        ])
        .expect_err("helper --help mismatch must fail");
        assert!(
            help_err.contains("missing expected text"),
            "unexpected error: {help_err}"
        );

        // 5. Missing required binary fails.
        let missing_err = run_verify_archive(&[
            "--archive".into(),
            archive_path.display().to_string(),
            "--binary".into(),
            "Sciget.app/Contents/MacOS/does-not-exist".into(),
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
        ])
        .expect_err("missing binary must fail");
        assert!(
            missing_err.contains("missing"),
            "unexpected error: {missing_err}"
        );

        // 6. Corrupt .tar.zst payload fails extraction.
        let corrupt_path = dir.path().join("corrupt.tar.zst");
        let mut corrupt = archive_bytes.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid] ^= 0xFF;
        corrupt.truncate(mid + 4);
        fs::write(&corrupt_path, &corrupt).unwrap();
        let corrupt_err = run_verify_archive(&[
            "--archive".into(),
            corrupt_path.display().to_string(),
            "--binary".into(),
            bin_rel.clone(),
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
        ])
        .expect_err("corrupt .tar.zst must fail");
        assert!(
            corrupt_err.contains(".tar.zst extraction failed"),
            "unexpected error: {corrupt_err}"
        );

        // 7. Non-executable helper is rejected on Unix by --check-help.
        #[cfg(unix)]
        {
            let nonexec_bytes = build_test_tar_zst(&[
                (&bin_rel, &bin_bytes, 0o755),
                (&helper_rel, b"random-non-exec-bytes", 0o644),
            ]);
            let nonexec_path = dir.path().join("nonexec-helper.tar.zst");
            fs::write(&nonexec_path, &nonexec_bytes).unwrap();
            let nonexec_err = run_verify_archive(&[
                "--archive".into(),
                nonexec_path.display().to_string(),
                "--binary".into(),
                bin_rel.clone(),
                "--expected-version".into(),
                "0.1.0-alpha.6".into(),
                "--check-help".into(),
                format!("{helper_rel}=Usage of NeurodeskAppX"),
            ])
            .expect_err("non-executable helper must fail");
            assert!(
                nonexec_err.contains("execute permission"),
                "unexpected error: {nonexec_err}"
            );
        }

        // 8. Symlink and path-traversal entries inside .tar.zst are rejected.
        let sym_bytes = build_test_tar_zst_raw(&[
            (&bin_rel, &bin_bytes, 0o755, b'0', ""),
            ("Sciget.app/Contents/evil-link", b"", 0o777, b'2', "/etc/passwd"),
        ]);
        let sym_path = dir.path().join("symlink.tar.zst");
        fs::write(&sym_path, &sym_bytes).unwrap();
        assert!(
            run_verify_archive(&[
                "--archive".into(),
                sym_path.display().to_string(),
                "--binary".into(),
                bin_rel.clone(),
                "--expected-version".into(),
                "0.1.0-alpha.6".into(),
            ])
            .is_err(),
            "symlink entry in .tar.zst must be rejected"
        );

        let trav_bytes = build_test_tar_zst(&[("../escape", b"bad", 0o644)]);
        let trav_path = dir.path().join("traversal.tar.zst");
        fs::write(&trav_path, &trav_bytes).unwrap();
        assert!(
            run_verify_archive(&[
                "--archive".into(),
                trav_path.display().to_string(),
                "--binary".into(),
                bin_rel.clone(),
                "--expected-version".into(),
                "0.1.0-alpha.6".into(),
            ])
            .is_err(),
            "path traversal in .tar.zst must be rejected"
        );

        // 9. Plist version mismatch and XML comment decoy are rejected.
        let decoy_plist = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<plist version=\"1.0\"><dict>\n",
            "<!-- <key>ScigetFullVersion</key><string>0.1.0-alpha.6</string> -->\n",
            "<key>ScigetFullVersion</key><string>9.9.9</string>\n",
            "</dict></plist>\n"
        );
        let bad_plist_bytes = build_test_tar_zst(&[
            (&bin_rel, &bin_bytes, 0o755),
            ("Sciget.app/Contents/Info.plist", decoy_plist.as_bytes(), 0o644),
        ]);
        let bad_plist_path = dir.path().join("decoy-plist.tar.zst");
        fs::write(&bad_plist_path, &bad_plist_bytes).unwrap();
        let plist_err = run_verify_archive(&[
            "--archive".into(),
            bad_plist_path.display().to_string(),
            "--binary".into(),
            bin_rel.clone(),
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
            "--check-plist-version".into(),
            "Sciget.app/Contents/Info.plist".into(),
        ])
        .expect_err("mismatched plist with commented decoy must fail");
        assert!(
            plist_err.contains("ScigetFullVersion mismatch"),
            "unexpected error: {plist_err}"
        );

        // 10. AppleDouble entry is rejected by --check-no-appledouble.
        let ad_bytes = build_test_tar_zst(&[
            (&bin_rel, &bin_bytes, 0o755),
            ("Sciget.app/Contents/MacOS/._sciget-app-v2", b"ad", 0o644),
        ]);
        let ad_path = dir.path().join("appledouble.tar.zst");
        fs::write(&ad_path, &ad_bytes).unwrap();
        let ad_err = run_verify_archive(&[
            "--archive".into(),
            ad_path.display().to_string(),
            "--binary".into(),
            bin_rel,
            "--expected-version".into(),
            "0.1.0-alpha.6".into(),
            "--check-no-appledouble".into(),
        ])
        .expect_err("AppleDouble metadata must be rejected");
        assert!(
            ad_err.contains("AppleDouble"),
            "unexpected error: {ad_err}"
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
    fn verify_archive_round_trips_zip_and_rejects_corrupt_or_missing_binaries() {
        let dir = VerifyTempDir::new("xtask-verify-zip-test").unwrap();
        let (bin_name, bin_bytes) = mock_script("sciget-app-v2", "sciget-app-v2 0.2.0 (stable)");
        let (helper_name, helper_bytes) = mock_script("NeurodeskAppX", "Usage of NeurodeskAppX:");
        let zip_bytes = build_test_zip(&[
            (&bin_name, &bin_bytes, true),
            (&helper_name, &helper_bytes, true),
        ]);
        let zip_path = dir.path().join("Sciget-windows-x86_64.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();
        let sha_hex = rune_update::packaging::sha256_checksum(&zip_bytes).to_hex();

        // 1. Happy path: valid .zip with binary + executable helper --help + matching SHA-256.
        let summary = run_verify_archive(&[
            "--archive".into(),
            zip_path.display().to_string(),
            "--binary".into(),
            bin_name.clone(),
            "--expected-version".into(),
            "0.2.0".into(),
            "--sha256".into(),
            sha_hex,
            "--require-file".into(),
            helper_name.clone(),
            "--check-help".into(),
            format!("{helper_name}=Usage of NeurodeskAppX"),
            "--check-warm-banner".into(),
        ])
        .expect("valid .zip archive must verify");
        assert!(summary.contains("sciget-app-v2 0.2.0 (stable)"));

        // 2. SHA-256 mismatch fails before extraction.
        let bad_sha_err = run_verify_archive(&[
            "--archive".into(),
            zip_path.display().to_string(),
            "--binary".into(),
            bin_name.clone(),
            "--expected-version".into(),
            "0.2.0".into(),
            "--sha256".into(),
            "0".repeat(64),
        ])
        .expect_err("wrong SHA-256 must fail");
        assert!(
            bad_sha_err.contains("SHA-256 mismatch"),
            "unexpected error: {bad_sha_err}"
        );

        // 3. Missing required helper file fails.
        let missing_helper_err = run_verify_archive(&[
            "--archive".into(),
            zip_path.display().to_string(),
            "--binary".into(),
            bin_name.clone(),
            "--expected-version".into(),
            "0.2.0".into(),
            "--require-file".into(),
            "missing-helper.exe".into(),
        ])
        .expect_err("missing required helper file must fail");
        assert!(
            missing_helper_err.contains("missing"),
            "unexpected error: {missing_helper_err}"
        );

        // 4. Path traversal inside ZIP is rejected.
        let trav_zip = build_test_zip(&[("../escape.exe", b"bad", false)]);
        let trav_zip_path = dir.path().join("traversal.zip");
        fs::write(&trav_zip_path, &trav_zip).unwrap();
        assert!(
            run_verify_archive(&[
                "--archive".into(),
                trav_zip_path.display().to_string(),
                "--binary".into(),
                bin_name.clone(),
                "--expected-version".into(),
                "0.2.0".into(),
            ])
            .is_err(),
            "path traversal in .zip must be rejected"
        );

        // 5. Corrupt ZIP payload (bit flip causing CRC-32 failure) is rejected.
        let corrupt_zip_path = dir.path().join("corrupt.zip");
        let mut corrupt_zip = zip_bytes.clone();
        // Flip a byte inside the first entry's stored data (after 30-byte LFH + filename).
        let flip_idx = 30 + bin_name.len();
        corrupt_zip[flip_idx] ^= 0x55;
        fs::write(&corrupt_zip_path, &corrupt_zip).unwrap();
        let crc_err = run_verify_archive(&[
            "--archive".into(),
            corrupt_zip_path.display().to_string(),
            "--binary".into(),
            bin_name,
            "--expected-version".into(),
            "0.2.0".into(),
        ])
        .expect_err("corrupt ZIP CRC must fail");
        assert!(
            crc_err.contains(".zip extraction failed"),
            "unexpected error: {crc_err}"
        );
    }

    #[test]
    fn entitlement_plist_parser_requires_true_and_ignores_comments() {
        let valid = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.hypervisor</key>
  <true/>
</dict></plist>"#;
        assert_eq!(
            extract_plist_bool_value(valid, "com.apple.security.hypervisor").unwrap(),
            Some(true)
        );

        let disabled = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <!-- <key>com.apple.security.hypervisor</key><true/> -->
  <key>com.apple.security.hypervisor</key>
  <false/>
</dict></plist>"#;
        assert_eq!(
            extract_plist_bool_value(disabled, "com.apple.security.hypervisor").unwrap(),
            Some(false)
        );

        assert_eq!(
            extract_plist_bool_value(valid, "com.apple.security.missing").unwrap(),
            None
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
