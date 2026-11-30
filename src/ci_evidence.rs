//! Validate operator-declared ordinary CI results without accessing a checkout or CI service.
use std::{collections::BTreeSet, fmt, marker::PhantomData, path::Path};

use serde::{Deserialize, Serialize, de};

use crate::{Result, SCHEMA_VERSION, local_records::read_regular, plan::digest};

const MAX_BYTES: usize = 64 * 1024;
const EXPECTED_CHECKS: usize = 4;

// Derived struct deserializers also accept positional sequences. Require maps
// while delegating field validation (including duplicates) to the derived types.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: de::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct ObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> de::Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<M: de::MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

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

fn lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn commit_id(value: &str) -> bool {
    (lowercase_hex(value, 40) || lowercase_hex(value, 64)) && value.bytes().any(|b| b != b'0')
}

pub(crate) fn inspect(expected_commit: &str, path: &Path) -> Result<Summary> {
    if !commit_id(expected_commit) {
        return Err("Expected a full nonzero lowercase Git commit ID".into());
    }
    let bytes = read_regular(path, MAX_BYTES)?;
    let Object(evidence) = serde_json::from_slice::<Object<Evidence>>(&bytes)
        .map_err(|_| "Invalid CI build/test evidence document")?;
    if evidence.kind != "ci_build_test_evidence" || evidence.schema_version != SCHEMA_VERSION {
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
        schema_version: SCHEMA_VERSION,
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
