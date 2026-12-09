//! Explicit local operator attestations; never modify findings or gate receipts.
use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::local_records::{Store, now, read_regular};
use crate::plan::digest;
use crate::receipt::InputBinding;
use crate::review::{self, Report, RunStatus, Severity};
use crate::snapshot::{Comparison, Git};
use crate::{Result, SCHEMA_VERSION, lifecycle};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DispositionKind {
    Challenge,
    ReviewedRepair,
    Waiver,
}

#[derive(Args)]
pub(crate) struct Request {
    /// Original saved review ID.
    #[arg(long)]
    pub(crate) run: String,
    #[arg(long)]
    pub(crate) finding: String,
    /// Saved review of the intended target (defaults to original run).
    #[arg(long)]
    pub(crate) against: Option<String>,
    #[arg(long, value_enum)]
    pub(crate) kind: DispositionKind,
    #[arg(long)]
    pub(crate) reason: String,
    /// Name/identifier of the approving operator (not authenticated).
    #[arg(long)]
    pub(crate) approved_by: String,
    /// Explicit trusted human authorization of this exact disposition.
    #[arg(long, required = true)]
    pub(crate) authorized: bool,
    /// Local independently reviewed evidence artifact; only its digest is stored.
    #[arg(long, value_name = "FILE")]
    pub(crate) evidence: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u8,
    kind: DispositionKind,
    run: String,
    finding: String,
    severity: Severity,
    source_sha256: String,
    against: String,
    target_sha256: String,
    target: Comparison,
    inputs: InputBinding,
    approved_by: String,
    reason: String,
    evidence_sha256: Option<String>,
    recorded_at: u64,
}

#[derive(Serialize)]
pub(crate) struct Observation {
    pub(crate) id: String,
    pub(crate) status: &'static str,
    record: Record,
}

fn store(git: &Git, create: bool) -> Result<Option<Store>> {
    Store::open(git, "dispositions", "disposition-", create)
}

fn report_digest(report: &Report) -> Result<String> {
    Ok(digest(&serde_json::to_vec(report)?))
}

fn text_valid(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

pub(crate) fn record(
    git: &Git,
    comparison: Comparison,
    requirements: &str,
    request: Request,
) -> Result<Observation> {
    if !request.authorized
        || !text_valid(&request.approved_by, 128)
        || !text_valid(&request.reason, 4096)
    {
        return Err(
            "Explicit human authorization, an approver and a nonempty reason are required".into(),
        );
    }
    let source = review::load(git, Some(&request.run))?;
    let distinct_target = request
        .against
        .as_deref()
        .filter(|id| *id != source.run_id)
        .map(|id| review::load(git, Some(id)))
        .transpose()?;
    let target = distinct_target.as_ref().unwrap_or(&source);
    let finding = source
        .findings
        .iter()
        .find(|f| f.id == request.finding)
        .ok_or("No such anchored finding in original review")?;
    let prepared = target
        .input_binding
        .as_ref()
        .ok_or("Target review has no pinned input binding")?
        .prepare(git, comparison, requirements)?;
    let inputs = InputBinding::capture(&prepared, requirements)?;
    if target.comparison != prepared.plan.comparison
        || target.input_binding.as_ref() != Some(&inputs)
    {
        return Err(
            "Target review does not match the independently selected committed inputs".into(),
        );
    }
    let comparison = if source.run_id == target.run_id {
        lifecycle::validate_round(git, &source, requirements)?;
        None
    } else {
        Some(lifecycle::compare(git, &source, target, requirements)?)
    };
    let evidence_sha256 = request
        .evidence
        .as_deref()
        .map(|path| -> Result<String> {
            let bytes = read_regular(path, 256 * 1024)?;
            if bytes.is_empty() {
                return Err("Evidence artifact must not be empty".into());
            }
            Ok(digest(&bytes))
        })
        .transpose()?;
    match request.kind {
        DispositionKind::Challenge
            if source.run_id != target.run_id || evidence_sha256.is_none() =>
        {
            return Err(
                "A challenge requires independently reviewed evidence on the original snapshot"
                    .into(),
            );
        }
        DispositionKind::Waiver if distinct_target.is_some() => {
            return Err("A waiver must target the original saved review".into());
        }
        DispositionKind::ReviewedRepair
            if evidence_sha256.is_none()
                || source.comparison.head == target.comparison.head
                || !matches!(target.status, RunStatus::Clean | RunStatus::Findings)
                || target.checks.len() != prepared.plan.checks.len()
                || target.coverage.values().any(|status| {
                    !matches!(
                        status.as_str(),
                        "settled_with_findings" | "settled_no_findings"
                    )
                })
                || !prepared.plan.checks.iter().all(|planned| {
                    target
                        .checks
                        .iter()
                        .filter(|check| {
                            check.name == planned.name
                                && check.command_sha256 == planned.command_sha256
                                && check.status == "passed"
                                && check.exit_code == Some(0)
                                && check.stdout_sha256.is_some()
                                && check.stderr_sha256.is_some()
                        })
                        .count()
                        == 1
                })
                || !comparison
                    .as_ref()
                    .is_some_and(|comparison| comparison.covered_absence(&finding.id)) =>
        {
            return Err("Reviewed repair requires a changed head, later complete covered absence, passing required checks and independently reviewed evidence".into());
        }
        _ => {}
    }
    let source_sha256 = report_digest(&source)?;
    let target_sha256 = if distinct_target.is_some() {
        report_digest(target)?
    } else {
        source_sha256.clone()
    };
    let record = Record {
        schema_version: SCHEMA_VERSION,
        kind: request.kind,
        run: source.run_id.clone(),
        finding: finding.id.clone(),
        severity: finding.severity,
        source_sha256,
        against: target.run_id.clone(),
        target_sha256,
        target: prepared.plan.comparison.clone(),
        inputs,
        approved_by: request.approved_by,
        reason: request.reason,
        evidence_sha256,
        recorded_at: now()?,
    };
    let id = store(git, true)?
        .ok_or("Missing disposition store")?
        .append(&record)?;
    Ok(Observation {
        id,
        status: "current",
        record,
    })
}

pub(crate) fn show(
    git: &Git,
    comparison: Comparison,
    requirements: &str,
    run: &str,
    finding: &str,
) -> Result<Vec<Observation>> {
    let source = review::load(git, Some(run)).and_then(|report| {
        if !report.findings.iter().any(|row| row.id == finding) {
            return Err("No such anchored finding in original review".into());
        }
        report_digest(&report)
    });
    let Some(store) = store(git, false)? else {
        source?;
        return Ok(Vec::new());
    };
    let mut observations = Vec::new();
    let mut bindings = BTreeMap::new();
    for id in store.ids()? {
        let record: Record = store.load(&id)?;
        if record.schema_version != SCHEMA_VERSION {
            return Err("Unsupported local disposition record".into());
        }
        if record.run != run || record.finding != finding {
            continue;
        }
        let current = record.target == comparison
            && bindings
                .entry(record.inputs.capacity_version())
                .or_insert_with(|| {
                    record
                        .inputs
                        .prepare(git, comparison.clone(), requirements)
                        .and_then(|prepared| InputBinding::capture(&prepared, requirements))
                        .ok()
                })
                .as_ref()
                == Some(&record.inputs)
            && source
                .as_ref()
                .is_ok_and(|digest| *digest == record.source_sha256)
            && if record.against == run {
                record.target_sha256 == record.source_sha256
            } else {
                review::load(git, Some(&record.against))
                    .and_then(|target| report_digest(&target))
                    .is_ok_and(|hash| hash == record.target_sha256)
            };
        observations.push(Observation {
            id,
            status: if current { "current" } else { "stale" },
            record,
        });
    }
    if observations.is_empty() {
        source?;
    }
    observations.sort_by(|a, b| (a.record.recorded_at, &a.id).cmp(&(b.record.recorded_at, &b.id)));
    Ok(observations)
}
