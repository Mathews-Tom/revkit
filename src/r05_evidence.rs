//! Summarize operator-attested observations; neither execute nor authenticate a review.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Result, SCHEMA_VERSION, local_records::read_regular, plan::digest};

const MAX_BYTES: usize = 1024 * 1024;

#[derive(Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum Adapter {
    Omp,
    ClaudeCode,
    Codex,
    Antigravity,
}

#[derive(Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(deny_unknown_fields)]
struct RuntimeTuple {
    adapter: Adapter,
    version: String,
    platform: String,
    channel: String,
    trust_mode: String,
    requested_model: String,
    observed_model: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Origin {
    OperatorObserved,
    Fixture,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Complete,
    Incomplete,
    Unavailable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    id: String,
    runtime: RuntimeTuple,
    origin: Origin,
    outcome: Outcome,
    input_sha256: String,
    result_sha256: Option<String>,
    coverage_sha256: Option<String>,
    assigned_paths: u32,
    settled_paths: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    first: String,
    second: String,
    adjudication: Option<Adjudication>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Adjudication {
    first_candidates: u32,
    second_candidates: u32,
    confirmed_shared: u32,
    confirmed_first_only: u32,
    confirmed_second_only: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    kind: String,
    schema_version: u8,
    attempts: Vec<Attempt>,
    comparisons: Vec<Pair>,
}

#[derive(Default, Serialize)]
struct Totals {
    complete: u32,
    incomplete: u32,
    unavailable: u32,
}

impl Totals {
    fn add(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Complete => self.complete += 1,
            Outcome::Incomplete => self.incomplete += 1,
            Outcome::Unavailable => self.unavailable += 1,
        }
    }
}

#[derive(Default, Serialize)]
struct Observations {
    operator_observed: Totals,
    fixture: Totals,
}

fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:+".contains(&b))
}

fn sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_attempt(attempt: &Attempt) -> Result<()> {
    let runtime = &attempt.runtime;
    if ![
        &attempt.id,
        &runtime.version,
        &runtime.platform,
        &runtime.channel,
        &runtime.trust_mode,
        &runtime.requested_model,
    ]
    .into_iter()
    .all(|value| label(value))
        || runtime
            .observed_model
            .as_deref()
            .is_some_and(|value| !label(value))
    {
        return Err("Invalid attempt identity or runtime label".into());
    }
    if !sha256(&attempt.input_sha256)
        || attempt
            .result_sha256
            .as_deref()
            .is_some_and(|value| !sha256(value))
        || attempt
            .coverage_sha256
            .as_deref()
            .is_some_and(|value| !sha256(value))
    {
        return Err("Expected lowercase SHA-256 evidence identifiers".into());
    }
    if attempt.settled_paths > attempt.assigned_paths
        || (attempt.outcome == Outcome::Complete
            && (attempt.assigned_paths == 0
                || attempt.settled_paths != attempt.assigned_paths
                || attempt.result_sha256.is_none()
                || attempt.coverage_sha256.is_none()))
        || (attempt.outcome == Outcome::Unavailable && attempt.settled_paths != 0)
    {
        return Err("Attempt outcome is inconsistent with its coverage or result evidence".into());
    }
    Ok(())
}

fn comparison_reason(first: &Attempt, second: &Attempt) -> Option<&'static str> {
    if first.origin != Origin::OperatorObserved || second.origin != Origin::OperatorObserved {
        Some("fixture_observation")
    } else if first.outcome != Outcome::Complete || second.outcome != Outcome::Complete {
        Some("unsettled_observation")
    } else if first.input_sha256 != second.input_sha256 {
        Some("different_inputs")
    } else if first.coverage_sha256 != second.coverage_sha256
        || first.assigned_paths != second.assigned_paths
    {
        Some("different_coverage")
    } else if first.result_sha256 == second.result_sha256 {
        Some("reused_result_artifact")
    } else {
        None
    }
}

pub(crate) fn inspect(path: &Path) -> Result<Value> {
    let bytes = read_regular(path, MAX_BYTES)?;
    let input: Input =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid R05 evidence document")?;
    if input.kind != "r05_evidence_input" || input.schema_version != SCHEMA_VERSION {
        return Err("Unsupported R05 evidence document version or kind".into());
    }
    let mut attempts = BTreeMap::new();
    let mut tuples: BTreeMap<&RuntimeTuple, Observations> = BTreeMap::new();
    for attempt in &input.attempts {
        validate_attempt(attempt)?;
        if attempts.insert(attempt.id.as_str(), attempt).is_some() {
            return Err("Duplicate attempt identifier".into());
        }
        let group = tuples.entry(&attempt.runtime).or_default();
        match attempt.origin {
            Origin::OperatorObserved => group.operator_observed.add(attempt.outcome),
            Origin::Fixture => group.fixture.add(attempt.outcome),
        }
    }
    let mut pairs = BTreeSet::new();
    let mut comparisons = Vec::new();
    for pair in &input.comparisons {
        let first = attempts
            .get(pair.first.as_str())
            .ok_or("Unknown first attempt")?;
        let second = attempts
            .get(pair.second.as_str())
            .ok_or("Unknown second attempt")?;
        let first_id = first.id.as_str();
        let second_id = second.id.as_str();
        if first_id == second_id
            || !pairs.insert((first_id.min(second_id), first_id.max(second_id)))
        {
            return Err("Self comparison or duplicate attempt pair".into());
        }
        let reason = comparison_reason(first, second).or_else(|| {
            pair.adjudication
                .is_none()
                .then_some("missing_manual_adjudication")
        });
        if let Some(reason) = reason {
            if pair.adjudication.is_some() {
                return Err("Adjudication requires two distinct complete operator observations of matched inputs and coverage".into());
            }
            comparisons.push(json!({"first": pair.first, "second": pair.second, "comparable": false, "reason": reason}));
            continue;
        }
        let adjudication = pair.adjudication.as_ref().ok_or("Missing adjudication")?;
        if u64::from(adjudication.confirmed_shared) + u64::from(adjudication.confirmed_first_only)
            > u64::from(adjudication.first_candidates)
            || u64::from(adjudication.confirmed_shared)
                + u64::from(adjudication.confirmed_second_only)
                > u64::from(adjudication.second_candidates)
        {
            return Err("Confirmed causes exceed reported candidate counts".into());
        }
        comparisons.push(json!({"first": pair.first, "second": pair.second, "comparable": true, "assigned_paths": first.assigned_paths, "adjudication": adjudication}));
    }
    let compatibility: Vec<_> = tuples
        .into_iter()
        .map(|(runtime, observations)| json!({"runtime": runtime, "observations": observations}))
        .collect();
    Ok(json!({
        "kind": "r05_evidence_report", "schema_version": SCHEMA_VERSION,
        "document_sha256": digest(&bytes), "authenticates_execution": false,
        "establishes_qualification": false, "changes_review_verdict": false,
        "independence": "unverified", "compatibility": compatibility,
        "comparisons": comparisons,
    }))
}
