//! One manually authorized functional review unit, isolated from whole-review records.
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{self, Status};
use crate::local_records::Store;
use crate::plan::{UnitPlan, digest};
use crate::review::{self, Validation};
use crate::runtime::{Provenance, Resolved};
use crate::snapshot::Git;
use crate::{Result, SCHEMA_VERSION};

const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnitStatus {
    SettledNoFindings,
    SettledWithFindings,
    Incomplete,
    Unavailable,
}

impl UnitStatus {
    pub(crate) fn exit_code(self) -> u8 {
        match self {
            Self::SettledNoFindings => 0,
            Self::SettledWithFindings => 2,
            Self::Incomplete => 3,
            Self::Unavailable => 6,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExecutionState {
    Complete,
    Incomplete,
    Unavailable,
}

impl From<Status> for ExecutionState {
    fn from(status: Status) -> Self {
        match status {
            Status::Complete => Self::Complete,
            Status::Incomplete => Self::Incomplete,
            Status::Unavailable => Self::Unavailable,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnitResult {
    kind: String,
    schema_version: u8,
    pub(crate) run_id: String,
    producer_version: String,
    trust_mode: String,
    scope: Value,
    runtime: Provenance,
    requested_model: String,
    provider: Option<String>,
    model: Option<String>,
    timeout_seconds: u64,
    elapsed_ms: u128,
    usage: Option<Value>,
    execution: ExecutionState,
    pub(crate) status: UnitStatus,
    checks_run: bool,
    whole_comparison_verdict: bool,
    evidence: Validation,
}

#[derive(Serialize)]
pub(crate) struct Inspection {
    kind: &'static str,
    schema_version: u8,
    run_id: String,
    consistency: &'static str,
    authenticated: bool,
    whole_comparison_verdict: bool,
    reason: Option<&'static str>,
    result: Option<UnitResult>,
}

impl Inspection {
    pub(crate) fn exit_code(&self) -> u8 {
        self.result.as_ref().map_or(4, |r| r.status.exit_code())
    }
}

fn scope(unit: &UnitPlan) -> Result<Value> {
    let mut scope = serde_json::to_value(unit)?;
    // Preserve rule identities and input binding without persisting prompt bodies.
    for rule in scope["rules"]
        .as_array_mut()
        .expect("serialized plan rules")
    {
        rule.as_object_mut()
            .expect("serialized rule")
            .remove("body");
    }
    Ok(scope)
}

fn store(git: &Git, create: bool) -> Result<Store> {
    Ok(Store::open(git, "unit-runs", "unit-run-", create)?
        .ok_or("No local unit review record found")?
        .with_record_limit(MAX_RECORD_BYTES))
}

fn route_matches(selector: &str, provider: Option<&str>, model: Option<&str>) -> bool {
    selector.split_once('/').is_some_and(|(p, m)| {
        !p.is_empty() && !m.is_empty() && provider == Some(p) && model == Some(m)
    })
}

fn status(execution: ExecutionState, evidence: &Validation) -> UnitStatus {
    if execution == ExecutionState::Unavailable {
        UnitStatus::Unavailable
    } else if execution != ExecutionState::Complete
        || !evidence.reasons.is_empty()
        || !evidence.leads.is_empty()
        || evidence.coverage.values().any(|value| value == "unsettled")
    {
        UnitStatus::Incomplete
    } else if evidence.findings.is_empty() {
        UnitStatus::SettledNoFindings
    } else {
        UnitStatus::SettledWithFindings
    }
}

pub(crate) fn run(
    git: &Git,
    unit: UnitPlan,
    expected: &str,
    runtime: &Resolved,
    timeout: Duration,
) -> Result<UnitResult> {
    if unit.unit_sha256 != expected {
        return Err("Unit identity does not match the independently approved plan".into());
    }
    let prompt = unit
        .prompt
        .as_deref()
        .filter(|_| unit.plan.admission.status == "admitted")
        .ok_or("Only an admitted unit can be reviewed")?;
    let selector = runtime
        .model
        .as_deref()
        .ok_or("Unit review requires an explicit model")?;
    if !selector
        .split_once('/')
        .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
    {
        return Err("Unit review requires an exact provider/model selector".into());
    }
    let scope = scope(&unit)?;
    let store = store(git, true)?;
    store.ensure_capacity()?;
    harness::install_interrupts()?;
    let start = Instant::now();
    let execution = harness::run(&runtime.executable, Some(selector), prompt, timeout);
    let execution_state = ExecutionState::from(execution.status);
    let mut evidence = match review::validate(git, &unit.plan, &unit.anchors, &execution) {
        Ok(value) => value,
        Err(_) => Validation {
            coverage: unit
                .plan
                .unit
                .iter()
                .map(|path| (path.clone(), "unsettled".to_owned()))
                .collect(),
            reasons: vec!["Could not validate against the pinned unit objects".to_owned()],
            findings: Vec::new(),
            leads: Vec::new(),
        },
    };
    if execution_state != ExecutionState::Unavailable
        && !route_matches(
            selector,
            execution.provider.as_deref(),
            execution.model.as_deref(),
        )
    {
        // Do not treat rows from an unconfirmed route as settled evidence.
        evidence
            .coverage
            .values_mut()
            .for_each(|value| *value = "unsettled".to_owned());
        evidence
            .reasons
            .push("Observed runtime identity does not match the requested route".to_owned());
    }
    let status = status(execution_state, &evidence);
    let elapsed_ms = start.elapsed().as_millis();
    let (_, result) = store.append_with_id(|id| UnitResult {
        kind: "review_unit_result".to_owned(),
        schema_version: SCHEMA_VERSION,
        run_id: id.to_owned(),
        producer_version: env!("CARGO_PKG_VERSION").to_owned(),
        trust_mode: "trusted_local".to_owned(),
        scope,
        runtime: runtime.provenance(),
        requested_model: selector.to_owned(),
        provider: execution.provider,
        model: execution.model,
        timeout_seconds: timeout.as_secs(),
        elapsed_ms,
        usage: execution.usage,
        execution: execution_state,
        status,
        checks_run: false,
        whole_comparison_verdict: false,
        evidence,
    })?;
    Ok(result)
}

fn evidence_consistent(git: &Git, unit: &UnitPlan, record: &UnitResult) -> Result<bool> {
    let v = &record.evidence;
    if record.scope != scope(unit)?
        || record.kind != "review_unit_result"
        || record.runtime.requested_model() != Some(record.requested_model.as_str())
        || record.schema_version != SCHEMA_VERSION
        || record.trust_mode != "trusted_local"
        || record.checks_run
        || record.whole_comparison_verdict
        || !(1..=180).contains(&record.timeout_seconds)
        || unit.plan.admission.status != "admitted"
        || v.coverage.len() != unit.plan.unit.len()
        || unit
            .plan
            .unit
            .iter()
            .any(|path| !v.coverage.contains_key(path))
        || record.status != status(record.execution, v)
    {
        return Ok(false);
    }
    let matched_route = route_matches(
        &record.requested_model,
        record.provider.as_deref(),
        record.model.as_deref(),
    );
    if (!matched_route || record.execution != ExecutionState::Complete)
        && v.coverage.values().any(|value| value != "unsettled")
    {
        return Ok(false);
    }
    if matches!(
        record.status,
        UnitStatus::SettledNoFindings | UnitStatus::SettledWithFindings
    ) && !matched_route
    {
        return Ok(false);
    }
    let mut ids = BTreeSet::new();
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut blobs = BTreeMap::<&str, String>::new();
    for f in &v.findings {
        let Some(path) =
            unit.plan
                .assigned_anchor(&unit.anchors, f.side, &f.path, &f.commit, &f.blob, f.line)
        else {
            return Ok(false);
        };
        if f.claimed_line.is_some()
            || f.note.trim().is_empty()
            || f.note.len() > 2048
            || !ids.insert(&f.id)
        {
            return Ok(false);
        }
        let text = match blobs.entry(&f.blob) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(git.blob_text(&f.blob)?)
            }
        };
        if text.lines().nth(f.line - 1) != Some(f.excerpt.as_str())
            || f.id
                != digest(&serde_json::to_vec(&(
                    &f.path, f.side, &f.commit, f.line, &f.excerpt, &f.note,
                ))?)
        {
            return Ok(false);
        }
        *counts.entry(path).or_default() += 1;
    }
    for (path, value) in &v.coverage {
        let count = counts.get(path.as_str()).copied().unwrap_or(0);
        let has_anchor = unit
            .anchors
            .iter()
            .any(|a| unit.plan.files[a.file_index].path.as_ref() == Some(path));
        if !match value.as_str() {
            "unsettled" => count <= 2 * crate::plan::MAX_FINDINGS_PER_FILE,
            "settled_no_findings" => has_anchor && count == 0,
            "settled_with_findings" => {
                has_anchor && (1..=crate::plan::MAX_FINDINGS_PER_FILE).contains(&count)
            }
            _ => false,
        } {
            return Ok(false);
        }
    }
    Ok(v.leads.iter().all(|lead| {
        v.coverage
            .get(&lead.path)
            .is_some_and(|value| value == "unsettled")
    }))
}

pub(crate) fn inspect(git: &Git, unit: &UnitPlan, id: &str) -> Result<Inspection> {
    let result: UnitResult = store(git, false)?.load(id)?;
    let current = result.run_id == id && evidence_consistent(git, unit, &result)?;
    Ok(Inspection {
        kind: "review_unit_inspection",
        schema_version: SCHEMA_VERSION,
        run_id: id.to_owned(),
        consistency: if current { "current" } else { "stale" },
        authenticated: false,
        whole_comparison_verdict: false,
        reason: (!current).then_some("Unit result does not match the independently reconstructed inputs or evidence constraints"),
        result: current.then_some(result),
    })
}
