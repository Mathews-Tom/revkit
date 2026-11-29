use std::{fs, process::Command};

use serde_json::{Value, json};

fn attempt(id: &str, version: &str, origin: &str, result: char) -> Value {
    json!({
        "id": id, "origin": origin, "outcome": "complete",
        "runtime": { "adapter": "codex", "version": version, "platform": "macos-arm64",
            "channel": "subscription", "trust_mode": "trusted_local",
            "requested_model": "fixture/model", "observed_model": null },
        "input_sha256": "a".repeat(64), "coverage_sha256": "b".repeat(64),
        "result_sha256": result.to_string().repeat(64), "assigned_paths": 4, "settled_paths": 4
    })
}

fn packet(attempts: &[Value], comparisons: &[Value]) -> Value {
    json!({"kind":"r05_evidence_input", "schema_version":1, "attempts":attempts, "comparisons":comparisons})
}

fn adjudication() -> Value {
    json!({"first_candidates":5,"second_candidates":4,"confirmed_shared":2,"confirmed_first_only":1,"confirmed_second_only":2})
}

fn run(input: &Value, code: i32) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("evidence.json");
    let bytes = serde_json::to_vec(input).unwrap();
    fs::write(&file, &bytes).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_revkit"))
        .args([
            "r05-evidence",
            "--file",
            "evidence.json",
            "--format",
            "json",
        ])
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn reports_exact_runtime_observations_and_manual_quality_without_claiming_qualification() {
    let first = attempt("first", "1.0.0", "operator_observed", 'c');
    let second = attempt("second", "1.1.0", "operator_observed", 'd');
    let fixture = attempt("fixture", "1.0.0", "fixture", 'e');
    let mut unavailable = attempt("unavailable", "1.0.0", "operator_observed", 'f');
    unavailable["outcome"] = json!("unavailable");
    unavailable["settled_paths"] = json!(0);
    unavailable["result_sha256"] = Value::Null;
    unavailable["coverage_sha256"] = Value::Null;
    let input = packet(
        &[first, second, fixture, unavailable],
        &[
            json!({"first":"first", "second":"second", "adjudication":adjudication()}),
            json!({"first":"first", "second":"fixture", "adjudication":null}),
            json!({"first":"first", "second":"unavailable", "adjudication":null}),
        ],
    );
    let output = run(&input, 0);
    let compatibility = output["compatibility"].as_array().unwrap();
    assert_eq!(compatibility.len(), 2);
    assert_eq!(compatibility[0]["runtime"]["version"], "1.0.0");
    assert_eq!(
        compatibility[0]["observations"]["operator_observed"],
        json!({"complete":1,"incomplete":0,"unavailable":1})
    );
    assert_eq!(compatibility[0]["observations"]["fixture"]["complete"], 1);
    assert_eq!(
        compatibility[1]["observations"]["operator_observed"]["complete"],
        1
    );
    let comparisons = output["comparisons"].as_array().unwrap();
    assert_eq!(comparisons[0]["comparable"], true);
    assert_eq!(comparisons[0]["adjudication"], adjudication());
    assert_eq!(comparisons[1]["reason"], "fixture_observation");
    assert_eq!(comparisons[2]["reason"], "unsettled_observation");
    assert_eq!(output["authenticates_execution"], false);
    assert_eq!(output["establishes_qualification"], false);
    assert_eq!(output["changes_review_verdict"], false);
    assert_eq!(output["independence"], "unverified");
}

#[test]
fn distinguishes_mismatched_inputs_coverage_and_reused_artifacts() {
    let first = attempt("first", "1.0.0", "operator_observed", 'c');
    let mut input_mismatch = attempt("different-input", "1.0.0", "operator_observed", 'd');
    input_mismatch["input_sha256"] = json!("e".repeat(64));
    let mut coverage_mismatch = attempt("different-coverage", "1.0.0", "operator_observed", 'd');
    coverage_mismatch["coverage_sha256"] = json!("e".repeat(64));
    let reused = attempt("reused", "1.0.0", "operator_observed", 'c');
    let observations = [first, input_mismatch, coverage_mismatch, reused];
    let pairs: Vec<_> = ["different-input", "different-coverage", "reused"]
        .iter()
        .map(|second| json!({"first":"first", "second": second,"adjudication":null}))
        .collect();
    let output = run(&packet(&observations, &pairs), 0);
    let reasons: Vec<_> = output["comparisons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| pair["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        reasons,
        [
            "different_inputs",
            "different_coverage",
            "reused_result_artifact"
        ]
    );
    run(
        &packet(
            &observations,
            &[json!({"first":"first","second":"different-input","adjudication":adjudication()})],
        ),
        1,
    );
}

#[test]
fn rejects_inconsistent_observations_and_duplicate_or_impossible_adjudications() {
    let first = attempt("first", "1.0.0", "operator_observed", 'c');
    let second = attempt("second", "1.0.0", "operator_observed", 'd');
    let mut inconsistent = first.clone();
    inconsistent["settled_paths"] = json!(3);
    run(&packet(&[inconsistent], &[]), 1);
    run(&packet(&[first.clone(), first.clone()], &[]), 1);
    let pair = json!({"first":"first","second":"second","adjudication":null});
    let reverse = json!({"first":"second","second":"first","adjudication":null});
    run(
        &packet(&[first.clone(), second.clone()], &[pair, reverse]),
        1,
    );
    let mut impossible = adjudication();
    impossible["confirmed_shared"] = json!(u32::MAX);
    run(
        &packet(
            &[first, second],
            &[json!({"first":"first","second":"second","adjudication":impossible})],
        ),
        1,
    );
}
