//! Validate operator-declared ordinary CI results without accessing a checkout or CI service.
use std::{collections::BTreeSet, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    evidence_format::{OFFLINE_SCHEMA_VERSION, Object, commit_id, lowercase_hex},
    local_records::read_regular,
    plan::digest,
};

const MAX_BYTES: usize = 64 * 1024;
const EXPECTED_CHECKS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    kind: String,
    schema_version: u8,
    commit: String,
    checks: Vec<Object<Check>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    category: Category,
    status: Status,
    artifact_sha256: Option<String>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Category {
    Format,
    Lint,
    Build,
    Test,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Passed,
    Failed,
    Skipped,
}

#[derive(Default, Serialize)]
struct Counts {
    passed: usize,
    failed: usize,
    skipped: usize,
    missing: usize,
}

#[derive(Serialize)]
pub(crate) struct Summary {
    kind: &'static str,
    schema_version: u8,
    commit: String,
    evidence_sha256: String,
    expected_checks: usize,
    counts: Counts,
    declared_checks_passed: bool,
    authenticates_execution: bool,
    verifies_artifact_contents: bool,
    produces_review_verdict: bool,
}

impl Summary {
    pub(crate) fn exit_code(&self) -> u8 {
        if self.declared_checks_passed { 0 } else { 2 }
    }
}

pub(crate) fn inspect(expected_commit: &str, path: &Path) -> Result<Summary> {
    if !commit_id(expected_commit) {
        return Err("Expected a full nonzero lowercase Git commit ID".into());
    }
    let bytes = read_regular(path, MAX_BYTES)?;
    let Object(evidence) = serde_json::from_slice::<Object<Evidence>>(&bytes)
        .map_err(|_| "Invalid CI build/test evidence document; expected v1 JSON with kind ci_build_test_evidence, commit and checks (see ci-evidence --help)")?;
    if evidence.kind != "ci_build_test_evidence"
        || evidence.schema_version != OFFLINE_SCHEMA_VERSION
    {
        return Err("Unsupported CI evidence document kind or version".into());
    }
    if evidence.commit != expected_commit {
        return Err(
            "CI evidence commit does not match the independently supplied commit ID".into(),
        );
    }
    let mut seen = BTreeSet::new();
    let mut counts = Counts::default();
    for Object(check) in evidence.checks {
        if !seen.insert(check.category) {
            return Err("Duplicate CI check category".into());
        }
        if check
            .artifact_sha256
            .as_deref()
            .is_some_and(|id| !lowercase_hex(id, 64))
            || (check.status != Status::Skipped && check.artifact_sha256.is_none())
        {
            return Err("Invalid or missing completed-check artifact digest".into());
        }
        match check.status {
            Status::Passed => counts.passed += 1,
            Status::Failed => counts.failed += 1,
            Status::Skipped => counts.skipped += 1,
        }
    }
    counts.missing = EXPECTED_CHECKS - seen.len();
    let declared_checks_passed = counts.passed == EXPECTED_CHECKS;
    Ok(Summary {
        kind: "ci_evidence_summary",
        schema_version: OFFLINE_SCHEMA_VERSION,
        commit: evidence.commit,
        evidence_sha256: digest(&bytes),
        expected_checks: EXPECTED_CHECKS,
        counts,
        declared_checks_passed,
        authenticates_execution: false,
        verifies_artifact_contents: false,
        produces_review_verdict: false,
    })
}
