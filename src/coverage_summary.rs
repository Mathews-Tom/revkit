//! Reconcile operator-declared coverage metadata. No review work is produced or executed.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Result,
    evidence_format::{OFFLINE_SCHEMA_VERSION, Object},
    local_records::read_regular,
    plan::digest,
};

const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    kind: String,
    schema_version: u8,
    input_sha256: String,
    items: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    kind: String,
    schema_version: u8,
    input_sha256: String,
    scope_sha256: String,
    observations: Vec<Object<Observation>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    item_sha256: String,
    status: Status,
    artifact_sha256: Option<String>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Covered,
    Uncovered,
    Unavailable,
}

#[derive(Default, Serialize)]
struct Counts {
    covered: usize,
    uncovered: usize,
    unavailable: usize,
    missing: usize,
}

#[derive(Default, Serialize)]
struct Overlap {
    covered_in_both: usize,
    covered_only_first: usize,
    covered_only_second: usize,
    covered_in_neither: usize,
}

fn sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_report(path: &Path) -> Result<(Report, String)> {
    let bytes = read_regular(path, MAX_BYTES)?;
    let Object(report) = serde_json::from_slice::<Object<Report>>(&bytes)
        .map_err(|_| "Invalid coverage observation document; expected v1 JSON with kind coverage_observations, input_sha256, scope_sha256 and observations (see coverage-summary --help)")?;
    Ok((report, digest(&bytes)))
}

fn validate<'a>(
    report: &'a Report,
    scope: &Scope,
    scope_digest: &str,
    items: &BTreeSet<&str>,
) -> Result<(BTreeMap<&'a str, Status>, Counts)> {
    if report.kind != "coverage_observations" || report.schema_version != OFFLINE_SCHEMA_VERSION {
        return Err("Unsupported coverage observation document kind or version".into());
    }
    if report.input_sha256 != scope.input_sha256 || report.scope_sha256 != scope_digest {
        return Err(
            "Coverage observations do not match the independently supplied input and scope".into(),
        );
    }
    let mut observed = BTreeMap::new();
    let mut counts = Counts::default();
    for Object(observation) in &report.observations {
        let item = observation.item_sha256.as_str();
        if !items.contains(item) {
            return Err("Observation refers to an item outside the declared scope".into());
        }
        if observed.insert(item, observation.status).is_some() {
            return Err("Duplicate coverage observation".into());
        }
        if observation
            .artifact_sha256
            .as_deref()
            .is_some_and(|id| !sha256(id))
            || (observation.status == Status::Covered && observation.artifact_sha256.is_none())
        {
            return Err("Invalid or missing coverage artifact digest".into());
        }
        match observation.status {
            Status::Covered => counts.covered += 1,
            Status::Uncovered => counts.uncovered += 1,
            Status::Unavailable => counts.unavailable += 1,
        }
    }
    counts.missing = items.len() - observed.len();
    Ok((observed, counts))
}

fn summarize(report_sha256: &str, counts: &Counts, expected: usize) -> Value {
    json!({
        "report_sha256": report_sha256,
        "counts": counts,
        "declared_coverage_complete": counts.covered == expected,
    })
}

pub(crate) fn inspect(
    scope_path: &Path,
    first_path: &Path,
    second_path: Option<&Path>,
) -> Result<Value> {
    let scope_bytes = read_regular(scope_path, MAX_BYTES)?;
    let Object(scope) = serde_json::from_slice::<Object<Scope>>(&scope_bytes)
        .map_err(|_| "Invalid coverage scope document; expected v1 JSON with kind coverage_scope, input_sha256 and items (see coverage-summary --help)")?;
    if scope.kind != "coverage_scope" || scope.schema_version != OFFLINE_SCHEMA_VERSION {
        return Err("Unsupported coverage scope document kind or version".into());
    }
    if !sha256(&scope.input_sha256) || scope.items.is_empty() {
        return Err(
            "Coverage scope requires a valid input digest and nonempty item inventory".into(),
        );
    }
    let mut items = BTreeSet::new();
    for item in &scope.items {
        if !sha256(item) || !items.insert(item.as_str()) {
            return Err("Invalid or duplicate coverage scope item digest".into());
        }
    }
    let scope_digest = digest(&scope_bytes);
    let expected = items.len();
    let (first, first_digest) = read_report(first_path)?;
    let (first_observed, first_counts) = validate(&first, &scope, &scope_digest, &items)?;
    let mut reports = vec![summarize(&first_digest, &first_counts, expected)];
    let comparison = if let Some(second_path) = second_path {
        let (second, second_digest) = read_report(second_path)?;
        if second_digest == first_digest {
            return Err("Cannot compare the same observation artifact twice".into());
        }
        let (second_observed, second_counts) = validate(&second, &scope, &scope_digest, &items)?;
        reports.push(summarize(&second_digest, &second_counts, expected));
        let mut overlap = Overlap::default();
        for item in items {
            match (
                first_observed.get(item) == Some(&Status::Covered),
                second_observed.get(item) == Some(&Status::Covered),
            ) {
                (true, true) => overlap.covered_in_both += 1,
                (true, false) => overlap.covered_only_first += 1,
                (false, true) => overlap.covered_only_second += 1,
                (false, false) => overlap.covered_in_neither += 1,
            }
        }
        Some(overlap)
    } else {
        None
    };
    Ok(json!({
        "kind": "coverage_summary",
        "schema_version": OFFLINE_SCHEMA_VERSION,
        "input_sha256": scope.input_sha256,
        "scope_sha256": scope_digest,
        "expected_items": expected,
        "reports": reports,
        "comparison": comparison,
        "source": "operator_declared_observations",
        "authenticates_execution": false,
        "verifies_artifact_contents": false,
        "produces_review_verdict": false,
    }))
}
