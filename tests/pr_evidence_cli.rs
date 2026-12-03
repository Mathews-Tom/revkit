use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HEAD: &str = "1111111111111111111111111111111111111111";
const BASE: &str = "2222222222222222222222222222222222222222";
const OTHER: &str = "3333333333333333333333333333333333333333";

fn check(workflow: &str, name: &str, status: &str, conclusion: &str) -> Value {
    json!({"__typename":"CheckRun", "workflowName":workflow, "name":name,
           "status":status, "conclusion":conclusion, "detailsUrl":"private-detail"})
}

fn context(name: &str, state: &str) -> Value {
    json!({"__typename":"StatusContext", "context":name, "state":state})
}

fn snapshot(checks: Vec<Value>) -> Value {
    json!({"headRefOid":HEAD,"baseRefOid":BASE,"statusCheckRollup":checks,
           "comments":[{"body":"private-comment"}]})
}

fn write(dir: &Path, value: Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(&value).unwrap();
    fs::write(dir.join("snapshot.json"), &bytes).unwrap();
    bytes
}

fn run(dir: &Path, head: &str, base: &str, args: &[&str], exit: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(dir)
        .env("HOME", dir)
        .args([
            "pr-evidence",
            "--head",
            head,
            "--base",
            base,
            "--file",
            "snapshot.json",
            "--format",
            "json",
        ])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(exit),
        "{} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("private-detail") && !text.contains("private-comment"));
    serde_json::from_str(&text).unwrap()
}

#[test]
fn exact_workflow_and_context_identities_and_source_digest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = write(
        root,
        snapshot(vec![
            check("Cargo", "test", "COMPLETED", "SUCCESS"),
            check("Other", "test", "COMPLETED", "FAILURE"),
            check("", "ReviewBot", "COMPLETED", "SUCCESS"),
            context("test", "SUCCESS"),
        ]),
    );
    let args = [
        "--check-run",
        "Cargo",
        "test",
        "--check-run",
        "",
        "ReviewBot",
        "--status-context",
        "test",
    ];
    let report = run(root, HEAD, BASE, &args, 0);
    assert_eq!(report["kind"], "pr_evidence_summary");
    assert_eq!(report["schema_version"], 1);
    assert_eq!(
        report["evidence_sha256"],
        format!("{:x}", Sha256::digest(&bytes))
    );
    assert_eq!(report["declared_head"], HEAD);
    assert_eq!(report["declared_base"], BASE);
    assert_eq!(
        report["checks"],
        json!([
            {"identity":{"type":"check_run","workflow":"","name":"ReviewBot"},"outcome":"success","observations":1},
            {"identity":{"type":"check_run","workflow":"Cargo","name":"test"},"outcome":"success","observations":1},
            {"identity":{"type":"status_context","context":"test"},"outcome":"success","observations":1}
        ])
    );
    assert_eq!(report["authenticates_execution"], false);
    assert_eq!(report["establishes_live_freshness"], false);
    assert_eq!(report["produces_merge_verdict"], false);
    assert_eq!(report["all_expected_checks_report_success"], true);
    assert_eq!(run(root, HEAD, BASE, &args, 0), report);
    assert_eq!(fs::read(root.join("snapshot.json")).unwrap(), bytes);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn reports_non_success_missing_unavailable_and_ambiguous_without_flattening() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        snapshot(vec![
            check("CI", "failed", "COMPLETED", "FAILURE"),
            check("CI", "skipped", "COMPLETED", "SKIPPED"),
            check("CI", "neutral", "COMPLETED", "NEUTRAL"),
            check("CI", "cancelled", "COMPLETED", "CANCELLED"),
            check("CI", "pending", "IN_PROGRESS", ""),
            check("CI", "contradictory", "IN_PROGRESS", "SUCCESS"),
            check("CI", "unknown", "COMPLETED", "NEW_VALUE"),
            check("CI", "duplicate", "COMPLETED", "SUCCESS"),
            check("CI", "duplicate", "COMPLETED", "SUCCESS"),
            context("review", "EXPECTED"),
        ]),
    );
    let names = [
        "failed",
        "skipped",
        "neutral",
        "cancelled",
        "pending",
        "contradictory",
        "unknown",
        "duplicate",
        "missing",
    ];
    let mut args = vec!["--status-context", "review"];
    for name in names {
        args.extend(["--check-run", "CI", name]);
    }
    let report = run(root, HEAD, BASE, &args, 2);
    let checks = report["checks"].as_array().unwrap();
    for (name, outcome, count) in [
        ("failed", "failed", 1),
        ("skipped", "skipped", 1),
        ("neutral", "neutral", 1),
        ("cancelled", "cancelled", 1),
        ("pending", "pending", 1),
        ("contradictory", "unavailable", 1),
        ("unknown", "unavailable", 1),
        ("duplicate", "ambiguous", 2),
        ("missing", "missing", 0),
    ] {
        let row = checks
            .iter()
            .find(|c| c["identity"]["name"] == name)
            .unwrap();
        assert_eq!(row["outcome"], outcome);
        assert_eq!(row["observations"], count);
    }
    assert_eq!(checks.last().unwrap()["outcome"], "pending");
    assert_eq!(report["all_expected_checks_report_success"], false);
}

#[test]
fn stale_head_or_base_never_reports_current_check_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, snapshot(vec![context("review", "SUCCESS")]));
    for (head, base, head_matches, base_matches) in
        [(OTHER, BASE, false, true), (HEAD, OTHER, true, false)]
    {
        let report = run(root, head, base, &["--status-context", "review"], 4);
        assert_eq!(report["head_matches"], head_matches);
        assert_eq!(report["base_matches"], base_matches);
        assert_eq!(report["checks"], json!([]));
        assert_eq!(report["all_expected_checks_report_success"], false);
    }
}

#[test]
fn malformed_snapshots_and_ambiguous_expected_inputs_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let args = ["--status-context", "review"];
    for value in [
        json!({"headRefOid":HEAD,"baseRefOid":BASE}),
        json!({"headRefOid":"HEAD","baseRefOid":BASE,"statusCheckRollup":[]}),
        snapshot(vec![json!(["StatusContext", "review", "SUCCESS"])]),
        snapshot(vec![
            json!({"__typename":"StatusContext","context":"review"}),
        ]),
        snapshot(vec![
            json!({"__typename":"Other","context":"review","state":"SUCCESS"}),
        ]),
    ] {
        write(root, value);
        run(root, HEAD, BASE, &args, 1);
    }
    fs::write(root.join("snapshot.json"), format!(r#"{{"headRefOid":"{HEAD}","headRefOid":"{OTHER}","baseRefOid":"{BASE}","statusCheckRollup":[]}}"#)).unwrap();
    run(root, HEAD, BASE, &args, 1);
    fs::write(root.join("snapshot.json"), format!(r#"{{"headRefOid":"{HEAD}","baseRefOid":"{BASE}","statusCheckRollup":[{{"__typename":"StatusContext","context":"review","state":"FAILURE","state":"SUCCESS"}}]}}"#)).unwrap();
    run(root, HEAD, BASE, &args, 1);
    write(root, snapshot(vec![context("review", "SUCCESS")]));
    run(root, HEAD, BASE, &[], 1);
    run(
        root,
        HEAD,
        BASE,
        &["--status-context", "review", "--status-context", "review"],
        1,
    );
    run(root, "HEAD", BASE, &args, 1);
    run(
        root,
        HEAD,
        BASE,
        &["--status-context", "review", "--repo", "."],
        1,
    );
}
