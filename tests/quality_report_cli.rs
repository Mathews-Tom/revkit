use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn document(days: Vec<Value>) -> Value {
    json!({"kind":"development_outcomes", "schema_version":1, "days":days})
}

fn write(root: &Path, value: &Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(value).unwrap();
    fs::write(root.join("outcomes.json"), &bytes).unwrap();
    bytes
}

fn run(root: &Path, args: &[&str], expected: i32) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_revkit"))
        .current_dir(root)
        .env("HOME", root)
        .args(["quality-report", "--file", "outcomes.json"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{}: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn report(root: &Path, expected: i32) -> Value {
    serde_json::from_slice(&run(root, &["--format", "json"], expected).stdout).unwrap()
}

fn counts(
    passed: usize,
    failed: usize,
    skipped: usize,
    missing: usize,
    rate: Option<usize>,
) -> Value {
    json!({"passed":passed,"failed":failed,"skipped":skipped,"missing":missing,"completed":passed+failed,"pass_rate_basis_points":rate})
}

#[test]
fn monthly_and_overall_rates_use_completed_observations_and_export_deterministically() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bytes = write(
        root,
        &document(vec![
            json!({"date":"2024-03-10", "build":"skipped", "test":"failed"}),
            json!({"date":"2024-02-29", "build":"passed", "test":null}),
            json!({"date":"2024-02-10", "build":"failed", "test":"skipped"}),
            json!({"date":"2024-03-02", "build":"passed", "test":"passed"}),
            json!({"date":"2024-03-01", "test":"failed"}),
            json!({"date":"2024-05-01"}),
        ]),
    );
    let result = report(root, 0);
    assert_eq!(result["kind"], "development_quality_report");
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["source"], "operator_declared_build_test_outcomes");
    assert_eq!(
        result["input_sha256"],
        format!("{:x}", Sha256::digest(&bytes))
    );
    assert_eq!(
        result["overall"],
        json!({"observed_days":6,"build":counts(2,1,1,2,Some(6667)),"test":counts(1,2,1,2,Some(3333))})
    );
    assert_eq!(
        result["months"],
        json!({
            "2024-02":{"observed_days":2,"build":counts(1,1,0,0,Some(5000)),"test":counts(0,0,1,1,None)},
            "2024-03":{"observed_days":3,"build":counts(1,0,1,1,Some(10000)),"test":counts(1,2,0,0,Some(3333))},
            "2024-05":{"observed_days":1,"build":counts(0,0,0,1,None),"test":counts(0,0,0,1,None)},
        })
    );
    for field in [
        "authenticates_execution",
        "infers_unreported_days",
        "produces_review_verdict",
    ] {
        assert_eq!(result[field], false);
    }
    let json_once = run(root, &["--format", "json"], 0).stdout;
    assert_eq!(json_once, run(root, &["--format", "json"], 0).stdout);
    let text = String::from_utf8(run(root, &[], 0).stdout).unwrap();
    let rows: Vec<_> = text
        .lines()
        .filter(|line| line.starts_with("| Overall") || line.starts_with("| 2024-"))
        .collect();
    assert_eq!(
        rows,
        [
            "| Overall | 6 | Build | 2 | 1 | 1 | 2 | 3 | 66.67% |",
            "| Overall | 6 | Test | 1 | 2 | 1 | 2 | 3 | 33.33% |",
            "| 2024-02 | 2 | Build | 1 | 1 | 0 | 0 | 2 | 50.00% |",
            "| 2024-02 | 2 | Test | 0 | 0 | 1 | 1 | 0 | Unknown |",
            "| 2024-03 | 3 | Build | 1 | 0 | 1 | 1 | 1 | 100.00% |",
            "| 2024-03 | 3 | Test | 1 | 2 | 0 | 0 | 3 | 33.33% |",
            "| 2024-05 | 1 | Build | 0 | 0 | 0 | 1 | 0 | Unknown |",
            "| 2024-05 | 1 | Test | 0 | 0 | 0 | 1 | 0 | Unknown |",
        ]
    );
    assert_eq!(text.as_bytes(), run(root, &["--format", "text"], 0).stdout);
    assert!(!text.contains("2024-04"));
    assert_eq!(fs::read(root.join("outcomes.json")).unwrap(), bytes);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
}

#[test]
fn empty_and_all_failed_are_distinct_from_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, &document(vec![]));
    let empty = report(root, 0);
    assert_eq!(empty["months"], json!({}));
    assert_eq!(
        empty["overall"],
        json!({"observed_days":0,"build":counts(0,0,0,0,None),"test":counts(0,0,0,0,None)})
    );
    write(
        root,
        &document(vec![json!({"date":"2000-02-29", "test":"failed"})]),
    );
    let failed = report(root, 0);
    assert_eq!(failed["overall"]["build"], counts(0, 0, 0, 1, None));
    assert_eq!(failed["overall"]["test"], counts(0, 1, 0, 0, Some(0)));
    let markdown = String::from_utf8(run(root, &["--format", "text"], 0).stdout).unwrap();
    assert!(markdown.contains("| Overall | 1 | Build | 0 | 0 | 0 | 1 | 0 | Unknown |"));
    assert!(markdown.contains("| Overall | 1 | Test | 0 | 1 | 0 | 0 | 1 | 0.00% |"));
}

#[test]
fn rejects_bad_dates_duplicate_days_and_nonobject_documents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for date in [
        "2023-02-29",
        "1900-02-29",
        "2024-04-31",
        "2024-00-01",
        "2024-01-00",
        "0000-01-01",
        "2024-1-01",
        "2024-13-01",
        "2024-01-01T00:00:00Z",
        "2024-01-💥",
    ] {
        write(root, &document(vec![json!({"date":date})]));
        let error = report(root, 1);
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Invalid outcome date")
        );
    }
    let row = json!({"date":"2024-01-01","build":"passed"});
    write(root, &document(vec![row.clone(), row]));
    assert!(
        report(root, 1)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Duplicate development outcome date")
    );
    for invalid in [
        json!(["development_outcomes", 1, []]),
        document(vec![json!(["2024-01-01", "passed", null])]),
        document(vec![json!({"date":"2024-01-01","test":"unknown"})]),
        document(vec![json!({"date":"2024-01-01","note":"extra"})]),
        json!({"kind":"development_outcomes","schema_version":2,"days":[]}),
    ] {
        write(root, &invalid);
        assert_eq!(report(root, 1)["kind"], "error");
    }
    fs::write(root.join("outcomes.json"), br#"{"kind":"development_outcomes","schema_version":1,"days":[{"date":"2024-01-01","build":"passed","build":"failed"}]}"#).unwrap();
    assert_eq!(report(root, 1)["kind"], "error");
    fs::write(root.join("outcomes.json"), vec![b' '; 256 * 1024 + 1]).unwrap();
    assert!(
        report(root, 1)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("byte limit")
    );
    fs::remove_file(root.join("outcomes.json")).unwrap();
    assert_eq!(report(root, 1)["kind"], "error");
}
