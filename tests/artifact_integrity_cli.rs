use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const NAMESPACE: &str = "revkit-development-artifact-v1";
const SIGNER: &str = "developer+build@example.test";
const ARTIFACT: &[u8] = b"ordinary build output\n";

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn ssh(root: &Path, args: &[&str]) {
    let output = Command::new("ssh-keygen")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn key(root: &Path, name: &str) -> String {
    ssh(
        root,
        &["-q", "-t", "ed25519", "-N", "", "-C", "fixture", "-f", name],
    );
    let text = fs::read_to_string(root.join(format!("{name}.pub"))).unwrap();
    format!("{SIGNER} {text}")
}

fn manifest(commit: &str, bytes: &[u8]) -> Value {
    json!({"kind":"development_artifact_manifest", "schema_version":1, "commit":commit,"artifact_sha256":hash(bytes)})
}

fn setup(root: &Path) -> Vec<u8> {
    let bytes = serde_json::to_vec(&manifest(COMMIT, ARTIFACT)).unwrap();
    fs::write(root.join("manifest.json"), &bytes).unwrap();
    fs::write(root.join("artifact.bin"), ARTIFACT).unwrap();
    bytes
}

fn sign(root: &Path, key: &str, namespace: &str, destination: &str) {
    ssh(
        root,
        &["-Y", "sign", "-f", key, "-n", namespace, "manifest.json"],
    );
    fs::rename(root.join("manifest.json.sig"), root.join(destination)).unwrap();
}

fn run(root: &Path, commit: &str, signer: &str, signature: &str, expected: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(root)
        .env("HOME", root)
        .args([
            "artifact-verify",
            "--commit",
            commit,
            "--signer",
            signer,
            "--manifest",
            "manifest.json",
            "--artifact",
            "artifact.bin",
            "--signature",
            signature,
            "--allowed-signers",
            "allowed_signers",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{}: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn error(root: &Path, commit: &str, signer: &str, signature: &str, reason: &str) {
    let report = run(root, commit, signer, signature, 1);
    assert_eq!(report["kind"], "error");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains(reason),
        "{report}"
    );
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    paths.sort();
    paths
}

#[test]
fn verifies_exact_manifest_artifact_and_current_policy_with_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest_bytes = setup(root);
    let old = key(root, "old");
    let new = key(root, "new");
    sign(root, "old", NAMESPACE, "old.sig");
    sign(root, "new", NAMESPACE, "new.sig");
    fs::write(root.join("allowed_signers"), &old).unwrap();
    let signature_bytes = fs::read(root.join("old.sig")).unwrap();
    let before = files(root);
    let verified = run(root, COMMIT, SIGNER, "old.sig", 0);
    assert_eq!(verified["kind"], "development_artifact_verification");
    assert_eq!(verified["schema_version"], 1);
    assert_eq!(verified["commit"], COMMIT);
    assert_eq!(verified["signer"], SIGNER);
    assert_eq!(verified["manifest_sha256"], hash(&manifest_bytes));
    assert_eq!(verified["artifact_sha256"], hash(ARTIFACT));
    assert_eq!(verified["signature_sha256"], hash(&signature_bytes));
    assert_eq!(verified["trust_policy_sha256"], hash(old.as_bytes()));
    assert_eq!(verified["signature_verified"], true);
    assert_eq!(verified["artifact_hash_matched"], true);
    assert_eq!(verified["authenticates_execution"], false);
    assert_eq!(verified["produces_review_verdict"], false);
    assert_eq!(verified, run(root, COMMIT, SIGNER, "old.sig", 0));
    assert_eq!(before, files(root));
    assert_eq!(
        fs::read(root.join("manifest.json")).unwrap(),
        manifest_bytes
    );
    assert_eq!(fs::read(root.join("artifact.bin")).unwrap(), ARTIFACT);
    assert_eq!(fs::read(root.join("old.sig")).unwrap(), signature_bytes);
    error(
        root,
        COMMIT,
        SIGNER,
        "new.sig",
        "SSH signature verification failed",
    );
    let overlap = format!("{old}{new}");
    fs::write(root.join("allowed_signers"), &overlap).unwrap();
    assert_eq!(
        run(root, COMMIT, SIGNER, "old.sig", 0)["trust_policy_sha256"],
        hash(overlap.as_bytes())
    );
    run(root, COMMIT, SIGNER, "new.sig", 0);
    fs::write(root.join("allowed_signers"), &new).unwrap();
    error(
        root,
        COMMIT,
        SIGNER,
        "old.sig",
        "SSH signature verification failed",
    );
    assert_eq!(
        run(root, COMMIT, SIGNER, "new.sig", 0)["trust_policy_sha256"],
        hash(new.as_bytes())
    );
}

#[test]
fn rejects_tampering_stale_commit_wrong_identity_and_wrong_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest_bytes = setup(root);
    fs::write(root.join("allowed_signers"), key(root, "trusted")).unwrap();
    sign(root, "trusted", NAMESPACE, "valid.sig");
    sign(root, "trusted", "unrelated-document", "wrong.sig");
    error(
        root,
        &"f".repeat(40),
        SIGNER,
        "valid.sig",
        "Manifest commit does not match",
    );
    error(
        root,
        COMMIT,
        "other@example.test",
        "valid.sig",
        "SSH signature verification failed",
    );
    error(
        root,
        COMMIT,
        SIGNER,
        "wrong.sig",
        "SSH signature verification failed",
    );
    fs::write(root.join("artifact.bin"), b"changed\n").unwrap();
    error(root, COMMIT, SIGNER, "valid.sig", "SHA-256 does not match");
    fs::write(root.join("artifact.bin"), ARTIFACT).unwrap();
    fs::write(
        root.join("manifest.json"),
        [&manifest_bytes[..], b"\n"].concat(),
    )
    .unwrap();
    error(
        root,
        COMMIT,
        SIGNER,
        "valid.sig",
        "SSH signature verification failed",
    );
    fs::write(root.join("manifest.json"), &manifest_bytes).unwrap();
    fs::write(root.join("valid.sig"), b"not a detached signature").unwrap();
    error(
        root,
        COMMIT,
        SIGNER,
        "valid.sig",
        "SSH signature verification failed",
    );
}

#[test]
fn rejects_malformed_manifest_missing_documents_and_oversize_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let original = setup(root);
    fs::write(root.join("allowed_signers"), key(root, "trusted")).unwrap();
    sign(root, "trusted", NAMESPACE, "valid.sig");
    for (malformed, reason) in [
        (
            json!(["development_artifact_manifest", 1, COMMIT, hash(ARTIFACT)]),
            "Invalid development artifact manifest",
        ),
        (
            json!({"kind":"development_artifact_manifest", "schema_version":1, "commit":COMMIT,"artifact_sha256":"invalid"}),
            "Invalid manifest artifact SHA-256",
        ),
        (
            json!({"kind":"development_artifact_manifest", "schema_version":2, "commit":COMMIT,"artifact_sha256":hash(ARTIFACT)}),
            "Unsupported development artifact manifest kind or version",
        ),
    ] {
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&malformed).unwrap(),
        )
        .unwrap();
        error(root, COMMIT, SIGNER, "valid.sig", reason);
    }
    fs::write(root.join("manifest.json"), &original).unwrap();
    run(root, COMMIT, SIGNER, "valid.sig", 0);
    assert_eq!(run(root, COMMIT, SIGNER, "missing.sig", 1)["kind"], "error");
    fs::File::create(root.join("artifact.bin"))
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    error(
        root,
        COMMIT,
        SIGNER,
        "valid.sig",
        "Local file exceeds its byte limit",
    );
}
