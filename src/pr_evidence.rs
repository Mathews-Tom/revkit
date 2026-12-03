//! Inspect retained GitHub PR status snapshots without contacting the forge.
use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    evidence_format::{Object, commit_id},
    local_records::read_regular,
    plan::digest,
};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const SCHEMA_VERSION: u8 = 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    head_ref_oid: String,
    base_ref_oid: String,
    status_check_rollup: Vec<Object<Observation>>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum Observation {
    CheckRun {
        #[serde(rename = "workflowName")]
        workflow: String,
        name: String,
        status: String,
        conclusion: Option<String>,
    },
    StatusContext {
        context: String,
        state: String,
    },
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Identity {
    CheckRun { workflow: String, name: String },
    StatusContext { context: String },
}

impl Identity {
    fn valid(&self) -> bool {
        match self {
            Self::CheckRun { workflow, name } => {
                !workflow.chars().any(char::is_control) && valid_name(name)
            }
            Self::StatusContext { context } => valid_name(context),
        }
    }
}

fn valid_name(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Success,
    Failed,
    Pending,
    Skipped,
    Neutral,
    Cancelled,
    TimedOut,
    ActionRequired,
    Stale,
    Unavailable,
    Missing,
    Ambiguous,
}

impl Observation {
    fn into_result(self) -> (Identity, Outcome) {
        match self {
            Self::CheckRun {
                workflow,
                name,
                status,
                conclusion,
            } => {
                let outcome = match (status.as_str(), conclusion.as_deref()) {
                    ("COMPLETED", Some("SUCCESS")) => Outcome::Success,
                    ("COMPLETED", Some("FAILURE" | "STARTUP_FAILURE")) => Outcome::Failed,
                    ("COMPLETED", Some("SKIPPED")) => Outcome::Skipped,
                    ("COMPLETED", Some("NEUTRAL")) => Outcome::Neutral,
                    ("COMPLETED", Some("CANCELLED")) => Outcome::Cancelled,
                    ("COMPLETED", Some("TIMED_OUT")) => Outcome::TimedOut,
                    ("COMPLETED", Some("ACTION_REQUIRED")) => Outcome::ActionRequired,
                    ("COMPLETED", Some("STALE")) => Outcome::Stale,
                    (
                        "QUEUED" | "IN_PROGRESS" | "WAITING" | "REQUESTED" | "PENDING",
                        None | Some(""),
                    ) => Outcome::Pending,
                    _ => Outcome::Unavailable,
                };
                (Identity::CheckRun { workflow, name }, outcome)
            }
            Self::StatusContext { context, state } => {
                let outcome = match state.as_str() {
                    "SUCCESS" => Outcome::Success,
                    "FAILURE" | "ERROR" => Outcome::Failed,
                    "PENDING" | "EXPECTED" => Outcome::Pending,
                    _ => Outcome::Unavailable,
                };
                (Identity::StatusContext { context }, outcome)
            }
        }
    }
}

#[derive(Serialize)]
struct Check {
    identity: Identity,
    outcome: Outcome,
    observations: usize,
}

#[derive(Serialize)]
pub(crate) struct Summary {
    kind: &'static str,
    schema_version: u8,
    evidence_sha256: String,
    expected_head: String,
    expected_base: String,
    declared_head: String,
    declared_base: String,
    head_matches: bool,
    base_matches: bool,
    expected_checks: usize,
    checks: Vec<Check>,
    all_expected_checks_report_success: bool,
    authenticates_execution: bool,
    establishes_live_freshness: bool,
    produces_merge_verdict: bool,
}

impl Summary {
    pub(crate) fn exit_code(&self) -> u8 {
        if !self.head_matches || !self.base_matches {
            4
        } else if self.all_expected_checks_report_success {
            0
        } else {
            2
        }
    }
}

pub(crate) fn inspect(
    head: &str,
    base: &str,
    path: &Path,
    check_runs: &[String],
    status_contexts: &[String],
) -> Result<Summary> {
    if !commit_id(head) || !commit_id(base) {
        return Err("Expected full nonzero lowercase head and base Git commit IDs".into());
    }
    let mut expected = BTreeMap::new();
    let (pairs, remainder) = check_runs.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("Supply complete expected check identities".into());
    }
    for identity in pairs
        .iter()
        .map(|[workflow, name]| Identity::CheckRun {
            workflow: workflow.clone(),
            name: name.clone(),
        })
        .chain(
            status_contexts
                .iter()
                .cloned()
                .map(|context| Identity::StatusContext { context }),
        )
    {
        if !identity.valid()
            || expected
                .insert(identity, (0usize, Outcome::Missing))
                .is_some()
        {
            return Err("Invalid or duplicate expected check identity".into());
        }
    }
    if expected.is_empty() {
        return Err("Supply at least one complete expected check identity".into());
    }
    let bytes = read_regular(path, MAX_BYTES)?;
    let Object(snapshot) = serde_json::from_slice::<Object<Snapshot>>(&bytes)
        .map_err(|_| "Invalid GitHub PR snapshot; expected gh pr view JSON with headRefOid, baseRefOid and statusCheckRollup")?;
    if !commit_id(&snapshot.head_ref_oid) || !commit_id(&snapshot.base_ref_oid) {
        return Err("Invalid declared head or base Git commit ID".into());
    }
    let head_matches = snapshot.head_ref_oid == head;
    let base_matches = snapshot.base_ref_oid == base;
    let expected_checks = expected.len();
    for Object(observation) in snapshot.status_check_rollup {
        let (identity, outcome) = observation.into_result();
        if !identity.valid() {
            return Err("Invalid observed check identity".into());
        }
        if let Some((count, result)) = expected.get_mut(&identity) {
            *count += 1;
            *result = if *count == 1 {
                outcome
            } else {
                Outcome::Ambiguous
            };
        }
    }
    let checks = if head_matches && base_matches {
        expected
            .into_iter()
            .map(|(identity, (observations, outcome))| Check {
                identity,
                observations,
                outcome,
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let all_expected_checks_report_success = head_matches
        && base_matches
        && checks.iter().all(|check| check.outcome == Outcome::Success);
    Ok(Summary {
        kind: "pr_evidence_summary",
        schema_version: SCHEMA_VERSION,
        evidence_sha256: digest(&bytes),
        expected_head: head.into(),
        expected_base: base.into(),
        declared_head: snapshot.head_ref_oid,
        declared_base: snapshot.base_ref_oid,
        head_matches,
        base_matches,
        expected_checks,
        checks,
        all_expected_checks_report_success,
        authenticates_execution: false,
        establishes_live_freshness: false,
        produces_merge_verdict: false,
    })
}
