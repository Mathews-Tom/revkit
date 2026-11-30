use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const ARTIFACT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn check(category: &str, status: &str) -> Value {
    json!({
        "category": category,
        "status": status,
        "artifact_sha256": if status == "skipped" { None } else { Some(ARTIFACT) }
    })
}

fn evidence(commit: &str, checks: Vec<Value>) -> Value {
    json!({"kind":"ci_build_test_evidence", "schema_version":1, "commit":commit, "checks":checks})
}

fn write(dir: &Path, value: &Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(value).unwrap();
    fs::write(dir.join("evidence.json"), &bytes).unwrap();
    bytes
}

fn run(dir: &Path, commit: &str, exit_code: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(dir)
        .env("HOME", dir)
        .args([
            "ci-evidence",
            "--commit",
            commit,
            "--file",
            "evidence.json",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(exit_code),
        "{}: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn complete_evidence_is_bound_to_full_commit_and_exact_document_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for commit in [COMMIT, ARTIFACT] {
        let bytes = write(
            root,
            &evidence(
                commit,
                vec![
                    check("test", "passed"),
                    check("build", "passed"),
                    check("lint", "passed"),
                    check("format", "passed"),
                ],
            ),
        );
        let report = run(root, commit, 0);
        assert_eq!(report["kind"], "ci_evidence_summary");
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["expected_checks"], 4);
        assert_eq!(report["commit"], commit);
        assert_eq!(
            report["evidence_sha256"],
            format!("{:x}", Sha256::digest(&bytes))
        );
        assert_eq!(
            report["counts"],
            json!({"passed":4,"failed":0,"skipped":0,"missing":0})
        );
        assert_eq!(report["declared_checks_passed"], true);
        assert_eq!(report["authenticates_execution"], false);
        assert_eq!(report["verifies_artifact_contents"], false);
        assert_eq!(report["produces_review_verdict"], false);
        assert_eq!(fs::read(root.join("evidence.json")).unwrap(), bytes);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        assert_eq!(run(root, commit, 0), report);
    }
}

#[test]
fn failed_skipped_and_missing_are_distinct_and_never_pass() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (checks, counts) in [
        (
            vec![],
            json!({"passed":0,"failed":0,"skipped":0,"missing":4}),
        ),
        (
            vec![
                check("format", "passed"),
                check("lint", "failed"),
                check("test", "skipped"),
            ],
            json!({"passed":1,"failed":1,"skipped":1,"missing":1}),
        ),
        (
            vec![
                check("format", "passed"),
                check("lint", "passed"),
                check("build", "passed"),
                check("test", "failed"),
            ],
            json!({"passed":3,"failed":1,"skipped":0,"missing":0}),
        ),
    ] {
        write(root, &evidence(COMMIT, checks));
        let report = run(root, COMMIT, 2);
        assert_eq!(report["counts"], counts);
        assert_eq!(report["declared_checks_passed"], false);
    }
}

#[test]
fn rejects_stale_malformed_ambiguous_and_unsupported_documents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let duplicate = evidence(
        COMMIT,
        vec![check("format", "passed"), check("format", "failed")],
    );
    let unsupported = evidence(COMMIT, vec![check("security_review", "passed")]);
    let invalid_status = evidence(COMMIT, vec![check("test", "unknown")]);
    let mut malformed = check("build", "passed");
    malformed["artifact_sha256"] = json!("A".repeat(64));
    let mut missing = check("lint", "failed");
    missing["artifact_sha256"] = Value::Null;
    let mut wrong_version = evidence(COMMIT, vec![]);
    wrong_version["schema_version"] = json!(2);
    let mut unknown_field = evidence(COMMIT, vec![]);
    unknown_field["command"] = json!("not accepted");
    for (document, reason) in [
        (duplicate, "Duplicate CI check category"),
        (unsupported, "Invalid CI build/test evidence"),
        (invalid_status, "Invalid CI build/test evidence"),
        (evidence(COMMIT, vec![malformed]), "artifact digest"),
        (evidence(COMMIT, vec![missing]), "artifact digest"),
        (evidence(&"f".repeat(40), vec![]), "does not match"),
        (wrong_version, "Unsupported CI evidence"),
        (unknown_field, "Invalid CI build/test evidence"),
    ] {
        write(root, &document);
        let error = run(root, COMMIT, 1);
        assert_eq!(error["kind"], "error");
        assert!(error["error"]["message"].as_str().unwrap().contains(reason));
    }
    write(root, &evidence(COMMIT, vec![]));
    for invalid in [
        "main",
        &COMMIT[..7],
        &"0".repeat(40),
        &COMMIT.to_uppercase(),
    ] {
        let report = run(root, invalid, 1);
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("full nonzero lowercase Git commit")
        );
    }
    fs::write(root.join("evidence.json"), vec![b' '; 64 * 1024 + 1]).unwrap();
    assert_eq!(run(root, COMMIT, 1)["kind"], "error");
    fs::remove_file(root.join("evidence.json")).unwrap();
    assert_eq!(run(root, COMMIT, 1)["kind"], "error");
}

#[test]
fn rejects_positional_arrays_and_duplicate_object_fields() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let outer_array = json!(["ci_build_test_evidence", 1, COMMIT, []]);
    let nested_array = evidence(COMMIT, vec![json!(["format", "passed", ARTIFACT])]);
    for document in [outer_array, nested_array] {
        write(root, &document);
        let report = run(root, COMMIT, 1);
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid CI build/test evidence")
        );
    }
    for bytes in [
        format!(
            r#"{{"kind":"ci_build_test_evidence","schema_version":1,"commit":"{COMMIT}","commit":"{COMMIT}","checks":[]}}"#
        ),
        format!(
            r#"{{"kind":"ci_build_test_evidence","schema_version":1,"commit":"{COMMIT}","checks":[{{"category":"format","category":"format","status":"passed","artifact_sha256":"{ARTIFACT}"}}]}}"#
        ),
    ] {
        fs::write(root.join("evidence.json"), bytes).unwrap();
        let report = run(root, COMMIT, 1);
        assert!(
            report["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid CI build/test evidence")
        );
    }
}
