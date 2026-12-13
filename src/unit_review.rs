//! One manually authorized functional review unit, isolated from whole-review records.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{self, Status};
use crate::local_records::{Store, load_append_only, valid_record_id};
use crate::plan::{self, Admission, UnitPlan, digest};
use crate::receipt::InputBinding;
use crate::review::{self, Validation};
use crate::runtime::{Provenance, Resolved};
use crate::snapshot::{Comparison, Git, Selection};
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
            Status::Unavailable | Status::NotStarted => Self::Unavailable,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    estimated_cost_usd: Option<f64>,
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

fn store(git: &Git) -> Result<Store> {
    Ok(Store::open(git, "unit-runs", "unit-run-", true)?
        .expect("create record store")
        .with_record_limit(MAX_RECORD_BYTES))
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
    if !runtime.adapter.exact_selector(selector) {
        return Err("Unit review requires an exact provider/model selector for OMP".into());
    }
    let scope = scope(&unit)?;
    // Serialize writers across capacity admission and publication. Readers use the
    // append-only path and never contend with an in-flight review.
    let store = store(git)?;
    store.ensure_capacity()?;
    harness::install_interrupts()?;
    let start = Instant::now();
    // Unit reviews stay diff-only: no workspace, no tools.
    let execution = harness::run(
        runtime,
        git.root(),
        prompt,
        Some(start + timeout),
        false,
        None,
        None,
    );
    let mut provenance = runtime.provenance();
    provenance.harness_version = execution.harness_version.clone();
    provenance.native_inventory = execution.native_inventory;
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
        && !runtime.adapter.route_matches(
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
        runtime: provenance,
        requested_model: selector.to_owned(),
        provider: execution.provider,
        model: execution.model,
        timeout_seconds: timeout.as_secs(),
        elapsed_ms,
        usage: execution.usage,
        estimated_cost_usd: execution.estimated_cost_usd,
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
        || !record
            .runtime
            .adapter()
            .exact_selector(&record.requested_model)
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
    let matched_route = record.runtime.adapter().route_matches(
        &record.requested_model,
        record.provider.as_deref(),
        record.model.as_deref(),
    );
    if (!matched_route || record.execution != ExecutionState::Complete)
        && v.coverage.values().any(|value| value != "unsettled")
    {
        return Ok(false);
    }
    if record.execution == ExecutionState::Unavailable
        && (!v.findings.is_empty() || !v.leads.is_empty())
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
        if !match value.as_str() {
            "unsettled" => count <= 2 * crate::plan::MAX_FINDINGS_PER_FILE,
            "settled_no_findings" => {
                unit.plan.clean_verdict_supported(&unit.anchors, path) && count == 0
            }
            "settled_with_findings" => (1..=crate::plan::MAX_FINDINGS_PER_FILE).contains(&count),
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
    let result: UnitResult = load_append_only(git, "unit-runs", "unit-run-", id, MAX_RECORD_BYTES)?;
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

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum CoverageStatus {
    Settled,
    Incomplete,
    Uncovered,
    Unavailable,
    Conflicting,
}

#[derive(Default)]
struct PathEvidence {
    runs: Vec<String>,
    settled: Option<BTreeSet<(String, review::Severity)>>,
    partial_findings: BTreeSet<(String, review::Severity)>,
    conflict: bool,
    incomplete: bool,
    unavailable: bool,
}

impl PathEvidence {
    fn observe(
        &mut self,
        run: &str,
        coverage: &str,
        unavailable: bool,
        findings: BTreeSet<(String, review::Severity)>,
    ) {
        self.runs.push(run.to_owned());
        if coverage == "unsettled" {
            self.unavailable |= unavailable;
            self.incomplete |= !unavailable;
            self.partial_findings.extend(findings);
        } else if let Some(previous) = &self.settled {
            self.conflict |= *previous != findings;
        } else {
            self.settled = Some(findings);
        }
    }

    fn status(&self) -> CoverageStatus {
        if self.conflict
            || self
                .settled
                .as_ref()
                .is_some_and(|settled| !self.partial_findings.is_subset(settled))
        {
            CoverageStatus::Conflicting
        } else if self.settled.is_some() {
            CoverageStatus::Settled
        } else if self.incomplete {
            CoverageStatus::Incomplete
        } else if self.unavailable {
            CoverageStatus::Unavailable
        } else {
            CoverageStatus::Uncovered
        }
    }
}

#[derive(Serialize)]
struct PathCoverage {
    status: CoverageStatus,
    run_ids: Vec<String>,
}

#[derive(Default, Serialize)]
struct CoverageCounts {
    selected: usize,
    settled: usize,
    incomplete: usize,
    uncovered: usize,
    unavailable: usize,
    conflicting: usize,
}

#[derive(Serialize)]
struct RunObservation {
    run_id: String,
    consistency: &'static str,
    reason: Option<&'static str>,
    result: Option<UnitResult>,
}

impl RunObservation {
    fn rejected(run_id: &str, consistency: &'static str, reason: &'static str) -> Self {
        Self {
            run_id: run_id.to_owned(),
            consistency,
            reason: Some(reason),
            result: None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct UnitCoverage {
    kind: &'static str,
    schema_version: u8,
    comparison: Comparison,
    full_input_binding: InputBinding,
    full_admission: Admission,
    context_only_entries: usize,
    excluded_entries: usize,
    counts: CoverageCounts,
    settlement_percent: Option<f64>,
    paths: BTreeMap<String, PathCoverage>,
    runs: Vec<RunObservation>,
    authenticated: bool,
    whole_comparison_verdict: bool,
    cross_file_correctness: bool,
    checks_run: bool,
}

pub(crate) fn coverage(
    git: &Git,
    comparison: Comparison,
    requirements: &str,
    runs: &[String],
) -> Result<UnitCoverage> {
    let ids: BTreeSet<&str> = runs.iter().map(String::as_str).collect();
    if ids.is_empty() || ids.len() > 100 || ids.iter().any(|id| !valid_record_id("unit-run-", id)) {
        return Err("Specify 1–100 valid unit-run IDs".into());
    }
    let full = plan::prepare(git, comparison.clone(), requirements)?;
    if full
        .plan
        .admission
        .reasons
        .contains(&"classification_limit")
    {
        return Err(
            "Original comparison has incomplete classification; cannot reconcile coverage".into(),
        );
    }
    let binding = InputBinding::capture(&full, requirements)?;
    let expected_binding = serde_json::to_value(&binding)?;
    let expected_comparison = serde_json::to_value(&comparison)?;
    let mut paths: BTreeMap<_, _> = full
        .plan
        .unit
        .iter()
        .map(|path| (path.clone(), PathEvidence::default()))
        .collect();
    let mut observations = Vec::with_capacity(ids.len());
    for id in ids {
        let record =
            load_append_only::<UnitResult>(git, "unit-runs", "unit-run-", id, MAX_RECORD_BYTES);
        let record = match record {
            Ok(record) => record,
            Err(err) => {
                let (status, reason) = if err.downcast_ref::<io::Error>().is_some() {
                    ("unavailable", "Local unit result could not be read")
                } else {
                    ("invalid", "Local unit result could not be decoded")
                };
                observations.push(RunObservation::rejected(id, status, reason));
                continue;
            }
        };
        if record.run_id != id
            || record.kind != "review_unit_result"
            || record.schema_version != SCHEMA_VERSION
        {
            observations.push(RunObservation::rejected(
                id,
                "invalid",
                "Unit record identity or version mismatch",
            ));
            continue;
        }
        let assignment = serde_json::from_value::<Vec<String>>(record.scope["unit"].clone());
        let stored_binding =
            serde_json::from_value::<InputBinding>(record.scope["full_input_binding"].clone());
        let stored_comparison =
            serde_json::from_value::<Comparison>(record.scope["comparison"].clone());
        let Ok(assignment) = assignment else {
            observations.push(RunObservation::rejected(
                id,
                "invalid",
                "Invalid unit assignment",
            ));
            continue;
        };
        if stored_binding.is_err() || stored_comparison.is_err() {
            observations.push(RunObservation::rejected(
                id,
                "invalid",
                "Invalid unit input identity",
            ));
            continue;
        }
        if record.scope["full_input_binding"] != expected_binding
            || record.scope["comparison"] != expected_comparison
        {
            observations.push(RunObservation::rejected(
                id,
                "stale",
                "Unit result belongs to different committed inputs or requirements",
            ));
            continue;
        }
        let distinct: BTreeSet<_> = assignment.iter().collect();
        if assignment.is_empty()
            || distinct.len() != assignment.len()
            || assignment.iter().any(|path| !paths.contains_key(path))
        {
            observations.push(RunObservation::rejected(
                id,
                "invalid",
                "Unit assignment is outside the independent scope",
            ));
            continue;
        }
        let unit = plan::project_unit(git, &full.plan, &binding, requirements, &assignment)?;
        if !evidence_consistent(git, &unit, &record)? {
            observations.push(RunObservation::rejected(
                id,
                "invalid",
                "Unit result fails exact scope or evidence validation",
            ));
            continue;
        }
        let mut findings_by_path = BTreeMap::<_, BTreeSet<_>>::new();
        for finding in &record.evidence.findings {
            let path = unit
                .plan
                .assigned_anchor(
                    &unit.anchors,
                    finding.side,
                    &finding.path,
                    &finding.commit,
                    &finding.blob,
                    finding.line,
                )
                .expect("validated finding assignment");
            findings_by_path
                .entry(path)
                .or_default()
                .insert((finding.id.clone(), finding.severity));
        }
        for (path, status) in &record.evidence.coverage {
            paths
                .get_mut(path)
                .expect("validated coverage path")
                .observe(
                    id,
                    status,
                    record.status == UnitStatus::Unavailable,
                    findings_by_path.remove(path.as_str()).unwrap_or_default(),
                );
        }
        observations.push(RunObservation {
            run_id: id.to_owned(),
            consistency: "current",
            reason: None,
            result: Some(record),
        });
    }
    let mut counts = CoverageCounts {
        selected: paths.len(),
        ..Default::default()
    };
    let paths = paths
        .into_iter()
        .map(|(path, evidence)| {
            let status = evidence.status();
            match status {
                CoverageStatus::Settled => counts.settled += 1,
                CoverageStatus::Incomplete => counts.incomplete += 1,
                CoverageStatus::Uncovered => counts.uncovered += 1,
                CoverageStatus::Unavailable => counts.unavailable += 1,
                CoverageStatus::Conflicting => counts.conflicting += 1,
            }
            (
                path,
                PathCoverage {
                    status,
                    run_ids: evidence.runs,
                },
            )
        })
        .collect();
    let context_only_entries = full
        .plan
        .files
        .iter()
        .filter(|file| matches!(file.scope, Selection::ContextOnly { .. }))
        .count();
    let excluded_entries = full
        .plan
        .files
        .iter()
        .filter(|file| matches!(file.scope, Selection::Excluded { .. }))
        .count();
    let settlement_percent = settlement_percent(counts.settled, counts.selected);
    Ok(UnitCoverage {
        kind: "review_unit_coverage",
        schema_version: SCHEMA_VERSION,
        comparison,
        full_input_binding: binding,
        full_admission: full.plan.admission,
        context_only_entries,
        excluded_entries,
        counts,
        settlement_percent,
        paths,
        runs: observations,
        authenticated: false,
        whole_comparison_verdict: false,
        cross_file_correctness: false,
        checks_run: false,
    })
}

fn settlement_percent(settled: usize, selected: usize) -> Option<f64> {
    (selected != 0).then(|| {
        let rounded = (1000.0 * settled as f64 / selected as f64).round() / 10.0;
        if settled == selected {
            rounded
        } else {
            rounded.min(99.9)
        }
    })
}

impl UnitCoverage {
    pub(crate) fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(out, "Unit coverage for head {}", self.comparison.head)?;
        writeln!(
            out,
            "Settled: {}/{} ({})",
            self.counts.settled,
            self.counts.selected,
            self.settlement_percent
                .map_or_else(|| "n/a".to_owned(), |percent| format!("{percent:.1}%"))
        )?;
        writeln!(
            out,
            "Uncovered: {}; incomplete: {}; unavailable: {}; conflicting: {}",
            self.counts.uncovered,
            self.counts.incomplete,
            self.counts.unavailable,
            self.counts.conflicting
        )?;
        writeln!(
            out,
            "Context-only entries: {}; excluded entries: {}",
            self.context_only_entries, self.excluded_entries
        )?;
        for (path, coverage) in &self.paths {
            writeln!(
                out,
                "{path:?}: {} ({})",
                serde_json::to_value(coverage.status)?
                    .as_str()
                    .expect("status name"),
                coverage.run_ids.join(", ")
            )?;
        }
        for run in &self.runs {
            writeln!(out, "{}: {}", run.run_id, run.consistency)?;
            if let Some(reason) = run.reason {
                writeln!(out, "  {reason}")?;
            }
            if let Some(result) = &run.result {
                writeln!(out, "{}", serde_json::to_string_pretty(result)?)?;
            }
        }
        writeln!(
            out,
            "No whole-comparison verdict, cross-file correctness, authenticated execution or check evidence."
        )?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::settlement_percent;

    #[test]
    fn complete_scope_alone_reaches_full_settlement() {
        assert_eq!(settlement_percent(0, 0), None);
        assert_eq!(settlement_percent(2, 11), Some(18.2));
        assert_eq!(settlement_percent(1999, 2000), Some(99.9));
        assert_eq!(settlement_percent(2000, 2000), Some(100.0));
    }
}
