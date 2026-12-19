//! Signed update checks backed by `rune-update`'s canonical `schema: 1` Ed25519 manifest trust
//! policy (`TrustPolicy::verify_target`) and monotonic sequence anti-rollback checks.

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rune_update::model::Checksum;
use rune_update::trust::{SequenceState, SignatureMode, TargetSigningMeta, TrustPolicy};
use semver::Version;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

/// Serializable mirror of `rune_update::trust::SequenceState` for persisting monotonic
/// anti-rollback state in app preferences across update checks and restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedUpdateSequence {
    pub last_sequence: u64,
    pub last_digest: String,
}

impl From<&SequenceState> for PersistedUpdateSequence {
    fn from(s: &SequenceState) -> Self {
        Self {
            last_sequence: s.last_sequence,
            last_digest: s.last_digest.clone(),
        }
    }
}

impl PersistedUpdateSequence {
    pub fn to_sequence_state(&self) -> SequenceState {
        SequenceState {
            last_sequence: self.last_sequence,
            last_digest: self.last_digest.clone(),
        }
    }
}

pub const DEFAULT_UPDATE_FEED_URL: &str =
    "https://github.com/scigetorg/sciget-app-v2/releases/latest/download/latest.json";
pub const UPDATE_APP_ID: &str = "sciget-app-v2";
pub const UPDATE_ARTIFACT_ID: &str = "desktop";
pub const UPDATE_CHANNEL: &str = "stable";
const MAX_MANIFEST_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum UpdateCheckError {
    #[error("update URL must be https (or loopback http for tests): {0}")]
    InvalidUrl(String),
    #[error("failed to fetch update manifest: {0}")]
    Network(String),
    #[error("update manifest exceeded {MAX_MANIFEST_BYTES} bytes")]
    TooLarge,
    #[error("malformed update manifest: {0}")]
    Malformed(String),
    #[error("no release target entry found for platform '{0}'")]
    TargetMissing(String),
    #[error("cryptographic signature or sequence verification failed: {0}")]
    Verification(String),
    #[error("invalid semver version '{0}'")]
    InvalidVersion(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current_version: String,
    },
    Available {
        version: String,
        sequence: u64,
        url: String,
        sha256_hex: String,
        size: u64,
        notes: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct ManifestV1 {
    schema: u64,
    app: String,
    artifact: String,
    channel: String,
    sequence: u64,
    release: ReleaseV1,
}

#[derive(Debug, Deserialize)]
struct ReleaseV1 {
    version: String,
    notes: Option<String>,
    targets: BTreeMap<String, TargetV1>,
}

#[derive(Debug, Deserialize)]
struct TargetV1 {
    url: String,
    size: u64,
    sha256: Option<String>,
    signature: Option<String>,
}

/// Returns the canonical `rune-update` target key for the host OS/architecture.
pub fn current_target_key() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-aarch64",
        ("macos", "x86_64") => "darwin-x86_64",
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        _ => "unknown",
    }
}

/// Decodes standard-base64 32-byte Ed25519 verifying public keys.
pub fn decode_ed25519_public_keys(keys_b64: &[&str]) -> Result<Vec<[u8; 32]>, UpdateCheckError> {
    let mut out = Vec::with_capacity(keys_b64.len());
    for raw in keys_b64 {
        let bytes = STANDARD
            .decode(raw.trim())
            .map_err(|e| UpdateCheckError::Verification(format!("bad base64 public key: {e}")))?;
        let arr: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
            UpdateCheckError::Verification(format!(
                "Ed25519 public key must be 32 bytes, got {}",
                v.len()
            ))
        })?;
        out.push(arr);
    }
    Ok(out)
}

/// Parses and cryptographically verifies a canonical `rune-update` `schema: 1` manifest against
/// `trusted_pubkeys_b64` and `previous_sequence`.
pub fn verify_signed_manifest(
    manifest_json: &str,
    trusted_pubkeys_b64: &[&str],
    current_version: &str,
    target_key: &str,
    previous_sequence: Option<&SequenceState>,
) -> Result<(UpdateCheckOutcome, Option<SequenceState>), UpdateCheckError> {
    let doc: ManifestV1 = serde_json::from_str(manifest_json)
        .map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;
    if doc.schema != 1 {
        return Err(UpdateCheckError::Malformed(format!(
            "unsupported manifest schema {}",
            doc.schema
        )));
    }
    if doc.app != UPDATE_APP_ID || doc.artifact != UPDATE_ARTIFACT_ID {
        return Err(UpdateCheckError::Verification(format!(
            "manifest identity mismatch: got {}/{}, expected {UPDATE_APP_ID}/{UPDATE_ARTIFACT_ID}",
            doc.app, doc.artifact
        )));
    }

    let target = doc
        .release
        .targets
        .get(target_key)
        .ok_or_else(|| UpdateCheckError::TargetMissing(target_key.to_owned()))?;
    validate_update_url(&target.url)?;

    let sha256_hex = target
        .sha256
        .as_deref()
        .ok_or_else(|| UpdateCheckError::Malformed("target missing sha256 digest".into()))?;
    let checksum = Checksum::from_hex_sha256(sha256_hex)
        .map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;

    let pubkeys = decode_ed25519_public_keys(trusted_pubkeys_b64)?;
    let policy = TrustPolicy {
        ed25519_public_keys: pubkeys,
        signature_mode: SignatureMode::Required,
        enforce_monotonic_sequence: true,
        ..Default::default()
    };

    let meta = TargetSigningMeta {
        app: &doc.app,
        artifact: &doc.artifact,
        channel: &doc.channel,
        sequence: doc.sequence,
        version: &doc.release.version,
        target_key,
        size: target.size,
        checksum,
    };

    let next_seq = policy
        .verify_target(meta, target.signature.as_deref(), previous_sequence)
        .map_err(|e| UpdateCheckError::Verification(e.to_string()))?;

    let cur = Version::parse(current_version)
        .map_err(|_| UpdateCheckError::InvalidVersion(current_version.to_owned()))?;
    let offered = Version::parse(&doc.release.version)
        .map_err(|_| UpdateCheckError::InvalidVersion(doc.release.version.clone()))?;

    if offered > cur {
        Ok((
            UpdateCheckOutcome::Available {
                version: doc.release.version,
                sequence: doc.sequence,
                url: target.url.clone(),
                sha256_hex: checksum.to_hex(),
                size: target.size,
                notes: doc.release.notes,
            },
            next_seq,
        ))
    } else {
        Ok((
            UpdateCheckOutcome::UpToDate {
                current_version: current_version.to_owned(),
            },
            next_seq,
        ))
    }
}

/// Fetches a signed `latest.json` manifest over HTTPS (or loopback HTTP for tests) and verifies it.
pub fn check_for_updates(
    feed_url: &str,
    trusted_pubkeys_b64: &[&str],
    current_version: &str,
    target_key: &str,
    previous_sequence: Option<&SequenceState>,
) -> Result<(UpdateCheckOutcome, Option<SequenceState>), UpdateCheckError> {
    validate_update_url(feed_url)?;
    let config = ureq::Agent::config_builder()
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(10)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut resp = agent
        .get(feed_url)
        .call()
        .map_err(|e| UpdateCheckError::Network(e.to_string()))?;

    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| UpdateCheckError::Network(e.to_string()))?;
    if buf.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateCheckError::TooLarge);
    }
    let body =
        String::from_utf8(buf).map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;
    verify_signed_manifest(
        &body,
        trusted_pubkeys_b64,
        current_version,
        target_key,
        previous_sequence,
    )
}

fn validate_update_url(raw: &str) -> Result<(), UpdateCheckError> {
    let parsed = Url::parse(raw).map_err(|_| UpdateCheckError::InvalidUrl(raw.to_owned()))?;
    let ok = parsed.scheme() == "https"
        || (parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost")));
    if !ok {
        return Err(UpdateCheckError::InvalidUrl(raw.to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rune_update::packaging::{
        ManifestBuildInput, TargetArtifactInput, build_and_sign_manifest, generate_keypair,
        sha256_checksum,
    };

    use super::*;

    #[test]
    fn signed_manifest_verifies_updates_and_rejects_tampering_or_rollback() {
        let kp = generate_keypair().expect("generate Ed25519 keypair");
        let pub_b64 = kp.public_key_base64();
        let payload = b"fake-signed-sciget-tar-zst-payload";
        let checksum = sha256_checksum(payload);

        let manifest = build_and_sign_manifest(
            &ManifestBuildInput {
                app: UPDATE_APP_ID.into(),
                artifact: UPDATE_ARTIFACT_ID.into(),
                channel: UPDATE_CHANNEL.into(),
                sequence: 5,
                version: "0.2.0".into(),
                rollout_percent: 100,
                required: false,
                notes: Some("Integrated Glass desktop release".into()),
                targets: vec![TargetArtifactInput {
                    target_key: "linux-x86_64".into(),
                    url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/sciget-linux-x86_64.tar.zst".into(),
                    size: payload.len() as u64,
                    checksum,
                    patches: Vec::new(),
                }],
            },
            Some(kp.secret_key()),
        )
        .expect("sign manifest");

        // Newer version passes Ed25519 verification and reports Available.
        let (outcome, seq) = verify_signed_manifest(
            &manifest,
            &[pub_b64.as_str()],
            "0.1.0-alpha.1",
            "linux-x86_64",
            None,
        )
        .expect("verify valid manifest");
        match outcome {
            UpdateCheckOutcome::Available {
                version, sequence, ..
            } => {
                assert_eq!(version, "0.2.0");
                assert_eq!(sequence, 5);
            }
            other => panic!("expected Available, got {other:?}"),
        }
        let seq = seq.expect("monotonic sequence state");
        assert_eq!(seq.last_sequence, 5);

        // Same version reports UpToDate.
        let (up_to_date, _) = verify_signed_manifest(
            &manifest,
            &[pub_b64.as_str()],
            "0.2.0",
            "linux-x86_64",
            Some(&seq),
        )
        .expect("same version ok");
        assert!(matches!(up_to_date, UpdateCheckOutcome::UpToDate { .. }));

        // Tampering with size breaks canonical Ed25519 signature verification.
        let tampered = manifest.replace(
            &format!("\"size\": {}", payload.len()),
            &format!("\"size\": {}", payload.len() + 1),
        );
        assert!(matches!(
            verify_signed_manifest(&tampered, &[pub_b64.as_str()], "0.1.0", "linux-x86_64", None),
            Err(UpdateCheckError::Verification(_))
        ));

        // Sequence rollback (sequence 4 after 5) is strictly rejected even with a valid signature!
        let rollback_manifest = build_and_sign_manifest(
            &ManifestBuildInput {
                app: UPDATE_APP_ID.into(),
                artifact: UPDATE_ARTIFACT_ID.into(),
                channel: UPDATE_CHANNEL.into(),
                sequence: 4,
                version: "0.3.0".into(),
                rollout_percent: 100,
                required: false,
                notes: None,
                targets: vec![TargetArtifactInput {
                    target_key: "linux-x86_64".into(),
                    url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.3.0/sciget-linux-x86_64.tar.zst".into(),
                    size: payload.len() as u64,
                    checksum,
                    patches: Vec::new(),
                }],
            },
            Some(kp.secret_key()),
        )
        .expect("sign rollback manifest");
        assert!(matches!(
            verify_signed_manifest(
                &rollback_manifest,
                &[pub_b64.as_str()],
                "0.2.0",
                "linux-x86_64",
                Some(&seq),
            ),
            Err(UpdateCheckError::Verification(_))
        ));
    }
}
