//! Verify a standalone signed development artifact under an operator-owned trust policy.
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    evidence_format::{OFFLINE_SCHEMA_VERSION, Object, commit_id, lowercase_hex},
    local_records::read_regular,
    plan::digest,
};

const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const NAMESPACE: &str = "revkit-development-artifact-v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    kind: String,
    schema_version: u8,
    commit: String,
    artifact_sha256: String,
}

#[derive(Serialize)]
pub(crate) struct Verification {
    kind: &'static str,
    schema_version: u8,
    commit: String,
    signer: String,
    manifest_sha256: String,
    artifact_sha256: String,
    signature_sha256: String,
    trust_policy_sha256: String,
    signature_verified: bool,
    artifact_hash_matched: bool,
    authenticates_execution: bool,
    produces_review_verdict: bool,
}

pub(crate) fn verify(
    expected_commit: &str,
    signer: &str,
    manifest_path: &Path,
    artifact_path: &Path,
    signature_path: &Path,
    allowed_signers_path: &Path,
) -> Result<Verification> {
    if !commit_id(expected_commit) {
        return Err("Expected a full nonzero lowercase Git commit ID".into());
    }
    if signer.is_empty()
        || signer.len() > 128
        || !signer
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@+-".contains(&b))
    {
        return Err("Invalid expected signer identity".into());
    }
    let manifest_bytes = read_regular(manifest_path, MAX_DOCUMENT_BYTES)?;
    let Object(manifest) = serde_json::from_slice::<Object<Manifest>>(&manifest_bytes)
        .map_err(|_| "Invalid development artifact manifest; expected v1 JSON with kind development_artifact_manifest, commit and artifact_sha256 (see artifact-verify --help)")?;
    if manifest.kind != "development_artifact_manifest"
        || manifest.schema_version != OFFLINE_SCHEMA_VERSION
    {
        return Err("Unsupported development artifact manifest kind or version".into());
    }
    if manifest.commit != expected_commit {
        return Err("Manifest commit does not match the independently supplied commit ID".into());
    }
    if !lowercase_hex(&manifest.artifact_sha256, 64) {
        return Err("Invalid manifest artifact SHA-256".into());
    }
    let artifact_sha256 = digest(&read_regular(artifact_path, MAX_ARTIFACT_BYTES)?);
    if artifact_sha256 != manifest.artifact_sha256 {
        return Err("Development artifact SHA-256 does not match manifest".into());
    }
    let signature = read_regular(signature_path, MAX_DOCUMENT_BYTES)?;
    let allowed_signers = read_regular(allowed_signers_path, MAX_DOCUMENT_BYTES)?;

    // Use the same bounded bytes that were validated and hashed, not mutable input paths.
    let scratch = tempfile::tempdir()?;
    let manifest_file = scratch.path().join("manifest");
    let signature_file = scratch.path().join("signature");
    let policy_file = scratch.path().join("allowed_signers");
    fs::write(&manifest_file, &manifest_bytes)?;
    fs::write(&signature_file, &signature)?;
    fs::write(&policy_file, &allowed_signers)?;
    let result = Command::new("ssh-keygen")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("-Y")
        .arg("verify")
        .arg("-f")
        .arg(&policy_file)
        .arg("-I")
        .arg(signer)
        .arg("-n")
        .arg(NAMESPACE)
        .arg("-s")
        .arg(&signature_file)
        .stdin(fs::File::open(&manifest_file)?)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "Cannot run system ssh-keygen for SSH signature verification")?;
    if !result.success() {
        return Err("SSH signature verification failed under supplied signer policy; check the expected signer, current trusted keys, manifest bytes and signature namespace".into());
    }
    Ok(Verification {
        kind: "development_artifact_verification",
        schema_version: OFFLINE_SCHEMA_VERSION,
        commit: manifest.commit,
        signer: signer.to_owned(),
        manifest_sha256: digest(&manifest_bytes),
        artifact_sha256,
        signature_sha256: digest(&signature),
        trust_policy_sha256: digest(&allowed_signers),
        signature_verified: true,
        artifact_hash_matched: true,
        authenticates_execution: false,
        produces_review_verdict: false,
    })
}
