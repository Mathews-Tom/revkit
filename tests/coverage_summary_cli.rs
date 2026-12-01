use std::{fs, path::Path, process::Command};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn id(value: char) -> String {
    value.to_string().repeat(64)
}

fn scope(items: Vec<String>) -> Value {
    json!({"kind":"coverage_scope", "schema_version":1, "input_sha256":id('a'), "items":items})
}

fn report(scope_hash: &str, observations: Vec<Value>) -> Value {
    json!({"kind":"coverage_observations", "schema_version":1, "input_sha256":id('a'), "scope_sha256":scope_hash, "observations":observations})
}

fn observation(value: char, status: &str) -> Value {
    json!({"item_sha256":id(value), "status":status, "artifact_sha256":if status == "covered" { Some(id('e')) } else { None }})
}

fn write(dir: &Path, name: &str, value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap();
    fs::write(dir.join(name), &bytes).unwrap();
    hash(&bytes)
}

fn run(dir: &Path, second: bool, code: i32) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_revkit"));
    command.args([
        "coverage-summary",
        "--scope",
        "scope.json",
        "--first",
        "first.json",
        "--format",
        "json",
    ]);
    if second {
        command.args(["--second", "second.json"]);
    }
    let output = command.current_dir(dir).env("HOME", dir).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn distinguishes_missing_and_unavailable_and_compares_only_aggregate_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let scope_hash = write(root, "scope.json", &scope(('1'..='5').map(id).collect()));
    let first = report(
        &scope_hash,
        vec![
            observation('1', "covered"),
            observation('2', "covered"),
            observation('3', "uncovered"),
            observation('4', "unavailable"),
        ],
    );
    let first_hash = write(root, "first.json", &first);
    let second = report(
        &scope_hash,
        vec![
            observation('2', "covered"),
            observation('3', "covered"),
            observation('5', "uncovered"),
        ],
    );
    let second_hash = write(root, "second.json", &second);
    let result = run(root, true, 0);
    assert_eq!(result["kind"], "coverage_summary");
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["input_sha256"], id('a'));
    assert_eq!(result["source"], "operator_declared_observations");
    assert_eq!(result["expected_items"], 5);
    assert_eq!(result["scope_sha256"], scope_hash);
    assert_eq!(result["reports"][0]["report_sha256"], first_hash);
    assert_eq!(result["reports"][1]["report_sha256"], second_hash);
    assert_eq!(
        result["reports"][0]["counts"],
        json!({"covered":2,"uncovered":1,"unavailable":1,"missing":1})
    );
    assert_eq!(
        result["reports"][1]["counts"],
        json!({"covered":2,"uncovered":1,"unavailable":0,"missing":2})
    );
    assert_eq!(
        result["comparison"],
        json!({"covered_in_both":1,"covered_only_first":1,"covered_only_second":1,"covered_in_neither":2})
    );
    assert_eq!(result["reports"][0]["declared_coverage_complete"], false);
    assert_eq!(result["reports"][1]["declared_coverage_complete"], false);
    assert_eq!(result["authenticates_execution"], false);
    assert_eq!(result["verifies_artifact_contents"], false);
    assert_eq!(result["produces_review_verdict"], false);
    assert!(!result.to_string().contains(&id('1')));
    assert_eq!(
        hash(&fs::read(root.join("first.json")).unwrap()),
        first_hash
    );
    assert_eq!(
        hash(&fs::read(root.join("second.json")).unwrap()),
        second_hash
    );
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
}

#[test]
fn complete_is_declared_only_and_rejects_duplicate_or_mismatched_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let inventory = scope(vec![id('1'), id('2')]);
    let scope_hash = write(root, "scope.json", &inventory);
    let first = report(
        &scope_hash,
        vec![observation('1', "covered"), observation('2', "covered")],
    );
    write(root, "first.json", &first);
    let result = run(root, false, 0);
    assert_eq!(result["reports"][0]["declared_coverage_complete"], true);
    assert_eq!(result["comparison"], Value::Null);
    write(root, "second.json", &first);
    let same = run(root, true, 1);
    assert!(
        same["error"]["message"]
            .as_str()
            .unwrap()
            .contains("same observation artifact")
    );
    for field in ["scope_sha256", "input_sha256"] {
        let mut other = first.clone();
        other[field] = json!(id('f'));
        write(root, "second.json", &other);
        let invalid = run(root, true, 1);
        assert!(
            invalid["error"]["message"]
                .as_str()
                .unwrap()
                .contains("do not match")
        );
    }
    fs::write(
        root.join("scope.json"),
        serde_json::to_vec_pretty(&inventory).unwrap(),
    )
    .unwrap();
    let drift = run(root, false, 1);
    assert!(
        drift["error"]["message"]
            .as_str()
            .unwrap()
            .contains("do not match")
    );
}

#[test]
fn rejects_ambiguous_scope_and_unknown_or_invalid_coverage_observations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let scope_hash = write(root, "scope.json", &scope(vec![id('1'), id('2')]));
    let mut wrong_report = report(&scope_hash, vec![]);
    wrong_report["schema_version"] = json!(2);
    write(root, "first.json", &wrong_report);
    assert!(
        run(root, false, 1)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unsupported coverage observation document kind or version")
    );
    let mut invalid_digest = observation('1', "covered");
    invalid_digest["artifact_sha256"] = json!(id('E'));
    let mut missing_digest = observation('1', "covered");
    missing_digest["artifact_sha256"] = Value::Null;
    for (items, reason) in [
        (
            vec![observation('1', "covered"), observation('1', "unavailable")],
            "Duplicate coverage observation",
        ),
        (
            vec![observation('3', "covered")],
            "outside the declared scope",
        ),
        (vec![invalid_digest], "artifact digest"),
        (vec![missing_digest], "artifact digest"),
    ] {
        write(root, "first.json", &report(&scope_hash, items));
        let result = run(root, false, 1);
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(reason)
        );
    }
    write(root, "scope.json", &scope(vec![id('1'), id('1')]));
    let duplicate = run(root, false, 1);
    assert!(
        duplicate["error"]["message"]
            .as_str()
            .unwrap()
            .contains("duplicate coverage scope")
    );
    write(root, "scope.json", &scope(vec![id('G')]));
    let malformed_item = run(root, false, 1);
    assert!(
        malformed_item["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Invalid or duplicate coverage scope")
    );
    let mut invalid_input = scope(vec![id('1')]);
    invalid_input["input_sha256"] = json!("not-a-digest");
    write(root, "scope.json", &invalid_input);
    let malformed_input = run(root, false, 1);
    assert!(
        malformed_input["error"]["message"]
            .as_str()
            .unwrap()
            .contains("valid input digest")
    );
    write(root, "scope.json", &scope(vec![]));
    let empty = run(root, false, 1);
    assert!(
        empty["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nonempty item inventory")
    );
    let mut wrong_scope = scope(vec![id('1')]);
    wrong_scope["schema_version"] = json!(2);
    write(root, "scope.json", &wrong_scope);
    assert!(
        run(root, false, 1)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unsupported coverage scope document kind or version")
    );
}

#[test]
fn coverage_documents_require_named_json_objects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let inventory = scope(vec![id('1')]);
    let scope_hash = write(root, "scope.json", &inventory);
    let first = report(&scope_hash, vec![observation('1', "covered")]);
    write(root, "first.json", &first);
    assert_eq!(run(root, false, 0)["reports"][0]["counts"]["covered"], 1);

    let positional_scope = json!(["coverage_scope", 1, id('a'), [id('1')]]);
    let positional_report = json!([
        "coverage_observations",
        1,
        id('a'),
        scope_hash,
        [observation('1', "covered")]
    ]);
    let positional_observation = json!([id('1'), "covered", id('e')]);
    let invalid_documents = [
        ("scope.json", positional_scope, false, "scope document"),
        (
            "first.json",
            positional_report,
            false,
            "observation document",
        ),
        (
            "second.json",
            report(&scope_hash, vec![positional_observation]),
            true,
            "observation document",
        ),
    ];
    for (name, document, second, diagnostic) in invalid_documents {
        write(root, "scope.json", &inventory);
        write(root, "first.json", &first);
        write(root, name, &document);
        let result = run(root, second, 1);
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(diagnostic)
        );
        assert!(result.get("reports").is_none());
    }
}
