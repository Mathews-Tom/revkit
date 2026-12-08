//! Observations across review rounds, never a repair or waiver decision.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use serde::Serialize;

use crate::plan::Prepared;
use crate::receipt::InputBinding;
use crate::review::{Finding, Report, RunStatus, Severity};
use crate::snapshot::Git;
use crate::{Result, SCHEMA_VERSION};

#[derive(Serialize)]
struct Round<'a> {
    run_id: &'a str,
    head: &'a str,
    status: RunStatus,
}

impl<'a> From<&'a Report> for Round<'a> {
    fn from(report: &'a Report) -> Self {
        Self {
            run_id: &report.run_id,
            head: &report.comparison.head,
            status: report.status,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct FindingRef<'a> {
    id: &'a str,
    path: &'a str,
    assigned_path: &'a str,
    coverage: &'a str,
    severity: Severity,
}

impl<'a> FindingRef<'a> {
    fn new(finding: &'a Finding, assigned_path: &'a str, coverage: &'a str) -> Self {
        Self {
            id: &finding.id,
            path: &finding.path,
            assigned_path,
            coverage,
            severity: finding.severity,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Observation {
    Repeated,
    New,
    AbsentOnCoveredPath,
    LaterUnsettled,
    LaterModelSkipped,
    LaterOutOfScope,
}

impl Observation {
    fn name(self) -> &'static str {
        match self {
            Self::Repeated => "repeated",
            Self::New => "new",
            Self::AbsentOnCoveredPath => "absent_on_covered_path",
            Self::LaterUnsettled => "later_unsettled",
            Self::LaterModelSkipped => "later_model_skipped",
            Self::LaterOutOfScope => "later_out_of_scope",
        }
    }
}

#[derive(Serialize)]
struct Entry<'a> {
    observation: Observation,
    before: Option<FindingRef<'a>>,
    after: Option<FindingRef<'a>>,
}

#[derive(Serialize)]
pub(crate) struct Lifecycle<'a> {
    kind: &'static str,
    schema_version: u8,
    before: Round<'a>,
    after: Round<'a>,
    proves_repair: bool,
    entries: Vec<Entry<'a>>,
}

impl Lifecycle<'_> {
    pub(crate) fn covered_absence(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| {
            matches!(entry.observation, Observation::AbsentOnCoveredPath)
                && entry.before.is_some_and(|finding| finding.id == id)
        })
    }
}

impl Lifecycle<'_> {
    pub(crate) fn render(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(
            out,
            "Review {} ({}) -> {} ({})",
            self.before.run_id,
            self.before.status.name(),
            self.after.run_id,
            self.after.status.name()
        )?;
        writeln!(out, "Heads: {} -> {}", self.before.head, self.after.head)?;
        for row in &self.entries {
            write!(out, "{}:", row.observation.name())?;
            if let Some(before) = row.before {
                write!(
                    out,
                    " before {} {} {:?} ({})",
                    before.id,
                    before.severity.name(),
                    before.assigned_path,
                    before.coverage
                )?;
            }
            if let Some(after) = row.after {
                write!(
                    out,
                    " after {} {} {:?} ({})",
                    after.id,
                    after.severity.name(),
                    after.assigned_path,
                    after.coverage
                )?;
            }
            writeln!(out)?;
        }
        writeln!(
            out,
            "Observations only; absence does not prove repair. No findings were resolved or waived."
        )
    }
}

fn reconstruct(git: &Git, report: &Report, requirements: &str) -> Result<Prepared> {
    let prepared = report
        .input_binding
        .as_ref()
        .ok_or("Saved review does not have a pinned input binding")?
        .prepare(git, git.replay(&report.comparison)?, requirements)?;
    if report.trusted_base != prepared.plan.trusted_base
        || report.trust_mode != "trusted_local"
        || report.input_binding.as_ref() != Some(&InputBinding::capture(&prepared, requirements)?)
    {
        return Err("Saved review does not match the pinned plan and supplied requirements".into());
    }
    if report.coverage.len() != prepared.plan.unit.len()
        || !prepared.plan.unit.iter().all(|path| {
            report.coverage.get(path).is_some_and(|status| {
                matches!(
                    status.as_str(),
                    "settled_no_findings"
                        | "settled_with_findings"
                        | "unsettled"
                        | "model_skipped:tier_low"
                )
            })
        })
    {
        return Err("Saved review coverage does not match its assigned paths".into());
    }
    Ok(prepared)
}

type Key<'a> = (&'a str, &'a str, &'a str, usize, &'a str, &'a str);

fn key(finding: &Finding) -> Key<'_> {
    (
        &finding.path,
        finding.side.name(),
        &finding.blob,
        finding.line,
        &finding.excerpt,
        &finding.note,
    )
}

fn indexed<'a>(
    report: &'a Report,
    prepared: &Prepared,
) -> Result<BTreeMap<Key<'a>, FindingRef<'a>>> {
    let mut index = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let mut with_findings = BTreeSet::new();
    let mut anchored_paths = BTreeSet::new();
    for anchor in &prepared.anchors {
        if let Some(path) = prepared.plan.files[anchor.file_index].path.as_deref() {
            anchored_paths.insert(path);
        }
    }
    let modeled_paths: BTreeSet<&str> = if let Some(capacity) = &prepared.plan.capacity {
        let runs = report
            .unit_runs
            .as_deref()
            .ok_or("Saved review is missing its unit evidence")?;
        if runs.len() != capacity.units.len()
            || runs
                .iter()
                .zip(&capacity.units)
                .any(|(run, unit)| run.paths != unit.paths)
        {
            return Err("Saved review units do not match the pinned plan".into());
        }
        runs.iter()
            .filter(|run| {
                matches!(
                    run.status,
                    Some(RunStatus::Clean | RunStatus::Findings | RunStatus::Incomplete)
                )
            })
            .flat_map(|run| run.paths.iter().map(String::as_str))
            .collect()
    } else if prepared.plan.admission.status == "admitted" {
        prepared.plan.unit.iter().map(String::as_str).collect()
    } else {
        BTreeSet::new()
    };
    for finding in &report.findings {
        let assigned = prepared
            .assigned_anchor(
                finding.side,
                &finding.path,
                &finding.commit,
                &finding.blob,
                finding.line,
            )
            .ok_or("Saved finding is not a selectable anchor in its pinned comparison")?;
        let (assigned, status) = report
            .coverage
            .get_key_value(assigned)
            .ok_or("Saved finding has no assigned coverage")?;
        if !modeled_paths.contains(assigned.as_str())
            || !matches!(status.as_str(), "settled_with_findings" | "unsettled")
            || !ids.insert(&finding.id)
            || index
                .insert(key(finding), FindingRef::new(finding, assigned, status))
                .is_some()
        {
            return Err("Inconsistent or duplicate saved finding evidence".into());
        }
        with_findings.insert(assigned.as_str());
    }
    for (path, status) in &report.coverage {
        if (status == "settled_with_findings" && !with_findings.contains(path.as_str()))
            || (matches!(
                status.as_str(),
                "settled_with_findings" | "settled_no_findings"
            ) && (!modeled_paths.contains(path.as_str())
                || !anchored_paths.contains(path.as_str())))
            || (status == "model_skipped:tier_low"
                && prepared.plan.admission.status != "checks_only")
        {
            return Err("Saved coverage cannot be reconciled with its recorded evidence".into());
        }
    }
    Ok(index)
}

pub(crate) fn validate_round(git: &Git, report: &Report, requirements: &str) -> Result<()> {
    let prepared = reconstruct(git, report, requirements)?;
    indexed(report, &prepared)?;
    Ok(())
}

pub(crate) fn compare<'a>(
    git: &Git,
    before: &'a Report,
    after: &'a Report,
    requirements: &str,
) -> Result<Lifecycle<'a>> {
    if before.run_id == after.run_id {
        return Err("Select two distinct saved review runs".into());
    }
    if before.comparison.base != after.comparison.base
        || before.comparison.requested_base != after.comparison.requested_base
        || before.trusted_base != after.trusted_base
    {
        return Err(
            "Review rounds require the same pinned comparison base and trusted base".into(),
        );
    }
    let old_plan = reconstruct(git, before, requirements)?;
    let new_plan = reconstruct(git, after, requirements)?;
    let old = indexed(before, &old_plan)?;
    let mut new = indexed(after, &new_plan)?;
    let mut entries = Vec::with_capacity(old.len() + new.len());
    for (key, finding) in old {
        let next = new.remove(&key);
        let observation = if next.is_some() {
            Observation::Repeated
        } else {
            // A base-side anchor follows the base file's actual assignment in
            // the later comparison, not the prior rename destination.
            let later_path = if key.1 == "base" {
                new_plan
                    .plan
                    .files
                    .iter()
                    .find(|file| {
                        file.old_blob.as_deref() == Some(key.2)
                            && file.old_path.as_deref().or(file.path.as_deref()) == Some(key.0)
                            && matches!(file.scope, crate::snapshot::Selection::Selected)
                    })
                    .and_then(|file| file.path.as_deref())
            } else {
                Some(finding.assigned_path)
            };
            match later_path
                .and_then(|path| after.coverage.get(path))
                .map(String::as_str)
            {
                Some("settled_no_findings" | "settled_with_findings") => {
                    Observation::AbsentOnCoveredPath
                }
                Some("model_skipped:tier_low") => Observation::LaterModelSkipped,
                Some(_) => Observation::LaterUnsettled,
                None => Observation::LaterOutOfScope,
            }
        };
        entries.push(Entry {
            observation,
            before: Some(finding),
            after: next,
        });
    }
    entries.extend(new.into_values().map(|finding| Entry {
        observation: Observation::New,
        before: None,
        after: Some(finding),
    }));
    Ok(Lifecycle {
        kind: "lifecycle",
        schema_version: SCHEMA_VERSION,
        before: before.into(),
        after: after.into(),
        proves_repair: false,
        entries,
    })
}

pub(crate) fn group(report: &Report, members: &[String]) -> Result<serde_json::Value> {
    let mut assignments = BTreeMap::new();
    let mut groups = BTreeMap::<&str, Vec<&Finding>>::new();
    for member in members {
        let (label, id) = member.split_once('=').ok_or("Use LABEL=FINDING_ID")?;
        if label.trim().is_empty() || label.len() > 128 || label.chars().any(char::is_control) {
            return Err("Invalid group label".into());
        }
        if !report.findings.iter().any(|finding| finding.id == id) {
            return Err("Group member is not a finding in the saved review".into());
        }
        if assignments.insert(id, label).is_some() {
            return Err("A finding may belong to only one display group".into());
        }
    }
    let mut ungrouped = Vec::new();
    for finding in &report.findings {
        if let Some(label) = assignments.get(finding.id.as_str()) {
            groups.entry(label).or_default().push(finding);
        } else {
            ungrouped.push(finding);
        }
    }
    Ok(serde_json::json!({
        "kind":"finding_groups", "schema_version": SCHEMA_VERSION,
        "run_id": report.run_id, "head": report.comparison.head,
        "review_status": report.status, "groups": groups, "ungrouped": ungrouped,
        "changes_review_verdict": false
    }))
}

pub(crate) fn rounds(git: &Git, ids: &[String], requirements: &str) -> Result<serde_json::Value> {
    if ids.is_empty() || ids.len() > 4 || ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return Err(
            "Supply one initial review and at most three distinct follow-up reviews".into(),
        );
    }
    let reports = ids
        .iter()
        .map(|id| crate::review::load(git, Some(id)))
        .collect::<Result<Vec<_>>>()?;
    let mut comparisons = Vec::new();
    if reports.len() == 1 {
        validate_round(git, &reports[0], requirements)?;
    } else {
        for pair in reports.windows(2) {
            comparisons.push(compare(git, &pair[0], &pair[1], requirements)?);
        }
    }
    let rounds: Vec<_> = reports.iter().map(Round::from).collect();
    Ok(serde_json::json!({
        "kind": "review_rounds", "schema_version": SCHEMA_VERSION,
        "rounds":rounds, "comparisons":comparisons,
        "followups_used":ids.len()-1, "followups_remaining":4-ids.len(),
        "stop_for_operator":ids.len() == 4, "proves_repair":false,
        "changes_review_verdict":false
    }))
}
