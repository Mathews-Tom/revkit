//! Unsigned review evidence: consistency verification, not producer authentication.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::plan::{Prepared, Side, digest};
use crate::review::{Report, RunStatus, Severity, UnitRun};
use crate::runtime::{Adapter, Provenance};
use crate::snapshot::{Comparison, Git};

const VERSION: u8 = 1;
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;
const TRUST_MODE: &str = "trusted_local";

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputBinding {
    plan_sha256: String,
    requirements_sha256: String,
    prompt_sha256: Option<String>,
    /// Absent for historical reports and manually selected units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capacity_version: Option<u8>,
}

impl InputBinding {
    pub(crate) fn capture(prepared: &Prepared, requirements: &str) -> Result<Self> {
        Ok(Self {
            plan_sha256: digest(&serde_json::to_vec(&prepared.plan)?),
            requirements_sha256: digest(requirements.as_bytes()),
            prompt_sha256: prepared
                .prompt
                .as_ref()
                .map(|prompt| digest(prompt.as_bytes())),
            capacity_version: prepared.plan.capacity.as_ref().map(|_| 1),
        })
    }

    pub(crate) fn capacity_version(&self) -> Option<u8> {
        self.capacity_version
    }

    pub(crate) fn prepare(
        &self,
        git: &Git,
        comparison: Comparison,
        requirements: &str,
    ) -> Result<Prepared> {
        match self.capacity_version {
            None => crate::plan::prepare(git, comparison, requirements),
            Some(1) => crate::plan::prepare_review(git, comparison, requirements),
            _ => Err("Unsupported review capacity version".into()),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FindingEvidence {
    id: String,
    path: String,
    side: Side,
    commit: String,
    blob: String,
    line: usize,
    severity: Severity,
    evidence_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CheckEvidence {
    name: String,
    command_sha256: String,
    status: String,
    exit_code: Option<i32>,
    stdout_sha256: Option<String>,
    stderr_sha256: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UnitEvidence {
    paths: Vec<String>,
    status: Option<RunStatus>,
    request_sha256: Option<String>,
}

/// The portion of saved unit execution evidence required for verification.
struct UnitEvidenceRef<'a> {
    paths: &'a [String],
    status: Option<RunStatus>,
    request_sha256: Option<&'a str>,
}

impl<'a> From<&'a UnitRun> for UnitEvidenceRef<'a> {
    fn from(unit: &'a UnitRun) -> Self {
        Self {
            paths: &unit.paths,
            status: unit.status,
            request_sha256: unit.request_sha256.as_deref(),
        }
    }
}

impl<'a> From<&'a UnitEvidence> for UnitEvidenceRef<'a> {
    fn from(unit: &'a UnitEvidence) -> Self {
        Self {
            paths: &unit.paths,
            status: unit.status,
            request_sha256: unit.request_sha256.as_deref(),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    comparison: Comparison,
    trusted_base: Option<String>,
    inputs: InputBinding,
    trust_mode: String,
    reviewer_protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime_context: Option<crate::runtime::RuntimeContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_inventory: Option<crate::runtime::NativeInventory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_policy: Option<crate::runtime::AccountPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repository_context: Option<crate::review::RepositoryContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    units: Option<Vec<UnitEvidence>>,
    revkit_version: String,
    observed_provider: Option<String>,
    observed_model: Option<String>,
    status: RunStatus,
    coverage: BTreeMap<String, String>,
    findings: Vec<FindingEvidence>,
    checks: Vec<CheckEvidence>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    kind: String,
    schema_version: u8,
    evidence: Evidence,
    evidence_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restamp: Option<Restamp>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Restamp {
    comparison: Comparison,
    inputs: InputBinding,
}

#[derive(Deserialize)]
struct ReceiptHeader {
    kind: String,
    schema_version: u64,
}

fn label(value: Option<String>) -> Option<String> {
    value.filter(|v| {
        !v.is_empty()
            && v.len() <= 128
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_./:-".contains(&b))
    })
}

pub(crate) fn export(report: Report) -> Result<Receipt> {
    if !verify_check_attachment(&report)? {
        return Err("Saved check diagnostics do not match the recorded attachment".into());
    }
    if report
        .repository_context
        .as_ref()
        .and_then(|context| context.observations.as_ref())
        .is_some_and(|binding| !binding.valid(&report.comparison) || report.unit_runs.is_none())
    {
        return Err("Saved operator observation binding is invalid".into());
    }
    let inputs = report
        .input_binding
        .ok_or("Saved review predates receipt input binding; review the change again")?;
    let findings = report
        .findings
        .into_iter()
        .map(|finding| {
            let evidence_sha256 = digest(&serde_json::to_vec(&finding)?);
            Ok(FindingEvidence {
                id: finding.id,
                path: finding.path,
                side: finding.side,
                commit: finding.commit,
                blob: finding.blob,
                line: finding.line,
                severity: finding.severity,
                evidence_sha256,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let evidence = Evidence {
        comparison: report.comparison,
        trusted_base: report.trusted_base,
        inputs,
        trust_mode: report.trust_mode,
        reviewer_protocol: report
            .runtime
            .as_ref()
            .map_or(Adapter::Omp, Provenance::adapter)
            .name()
            .to_owned(),
        runtime_context: report
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.runtime_context),
        native_inventory: report
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.native_inventory),
        account_policy: report
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.account_policy),
        executable_sha256: report
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.executable_sha256.clone()),
        repository_context: report.repository_context,
        units: report.unit_runs.map(|units| {
            units
                .into_iter()
                .map(|unit| UnitEvidence {
                    paths: unit.paths,
                    status: unit.status,
                    request_sha256: unit.request_sha256,
                })
                .collect()
        }),
        revkit_version: report
            .producer_version
            .ok_or("Saved review is missing its producer version")?,
        observed_provider: label(report.provider),
        observed_model: label(report.model),
        status: report.status,
        coverage: report.coverage,
        findings,
        checks: report
            .checks
            .into_iter()
            .map(|check| CheckEvidence {
                name: check.name,
                command_sha256: check.command_sha256,
                status: check.status,
                exit_code: check.exit_code,
                stdout_sha256: check.stdout_sha256,
                stderr_sha256: check.stderr_sha256,
            })
            .collect(),
    };
    let evidence_sha256 = digest(&serde_json::to_vec(&evidence)?);
    Ok(Receipt {
        kind: "receipt".to_owned(),
        schema_version: VERSION,
        evidence,
        evidence_sha256,
        restamp: None,
    })
}

#[derive(Serialize)]
pub(crate) struct Verification {
    kind: &'static str,
    schema_version: u8,
    pub(crate) status: &'static str,
    pub(crate) reason: &'static str,
    pub(crate) recorded_status: Option<&'static str>,
    pub(crate) head: String,
    pub(crate) reviewed_head: Option<String>,
    pub(crate) restamped: bool,
    pub(crate) exit_code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) observation_content: Option<&'static str>,
    authenticated: bool,
}

impl Verification {
    fn new(prepared: &Prepared, status: &'static str, reason: &'static str, exit_code: u8) -> Self {
        Self {
            kind: "verification",
            schema_version: VERSION,
            status,
            reason,
            recorded_status: None,
            head: prepared.plan.comparison.head.clone(),
            reviewed_head: None,
            restamped: false,
            exit_code,
            observation_content: None,
            authenticated: false,
        }
    }

    fn stale(prepared: &Prepared, reason: &'static str) -> Self {
        Self::new(prepared, "stale", reason, 4)
    }
}

fn hash_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn open_receipt(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("Receipt must be a regular file".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    let file: File = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err("Receipt must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err("Receipt exceeds the byte limit".into());
    }
    Ok(Some(bytes))
}

fn decode(bytes: &[u8]) -> Result<Option<Receipt>> {
    let header: ReceiptHeader = serde_json::from_slice(bytes)?;
    if header.kind != "receipt" || header.schema_version != u64::from(VERSION) {
        return Ok(None);
    }
    let receipt: Receipt = serde_json::from_slice(bytes)?;
    if receipt.evidence_sha256 != digest(&serde_json::to_vec(&receipt.evidence)?) {
        return Ok(None);
    }
    Ok(Some(receipt))
}

/// Reconstruct the exact planning generation named by the receipt, so
/// expanding today's admission budgets cannot invalidate historical inputs.
pub(crate) fn prepare_for_receipt(
    git: &Git,
    bytes: Option<&[u8]>,
    comparison: Comparison,
    requirements: &str,
) -> Result<Prepared> {
    let receipt = bytes.map(decode).transpose()?.flatten();
    match receipt {
        Some(receipt) => receipt
            .restamp
            .as_ref()
            .map_or(&receipt.evidence.inputs, |stamp| &stamp.inputs)
            .prepare(git, comparison, requirements),
        None => crate::plan::prepare_review(git, comparison, requirements),
    }
}

fn verify_check_attachment(report: &Report) -> Result<bool> {
    match report
        .repository_context
        .as_ref()
        .and_then(|context| context.check_evidence.as_ref())
    {
        Some(binding) => binding.matches(&report.comparison.head, &report.checks),
        None => Ok(true),
    }
}

pub(crate) fn verify_report_units(report: &Report, prepared: &Prepared) -> Result<bool> {
    if !verify_check_attachment(report)? {
        return Ok(false);
    }
    if report
        .repository_context
        .as_ref()
        .and_then(|context| context.observations.as_ref())
        .is_some_and(|binding| !binding.valid(&report.comparison))
    {
        return Ok(false);
    }
    verify_units(
        report.unit_runs.as_deref(),
        prepared,
        &report.coverage,
        report.status,
        report.repository_context.as_ref(),
        report
            .runtime
            .as_ref()
            .map_or(Adapter::Omp, Provenance::adapter),
    )
}

fn verify_units<'a, T>(
    units: Option<&'a [T]>,
    prepared: &Prepared,
    coverage: &BTreeMap<String, String>,
    status: RunStatus,
    repository_context: Option<&crate::review::RepositoryContext>,
    adapter: Adapter,
) -> Result<bool>
where
    UnitEvidenceRef<'a>: From<&'a T>,
{
    let Some(capacity) = &prepared.plan.capacity else {
        return Ok(units.is_none()
            && repository_context.is_none_or(|context| {
                context.check_evidence.is_none() && context.observations.is_none()
            }));
    };
    let Some(units) = units else {
        return Ok(false);
    };
    if units.len() != capacity.units.len() {
        return Ok(false);
    }
    let context = if repository_context.is_some() {
        crate::review::Context::Repository
    } else {
        crate::review::Context::Diff
    };
    let check_evidence = repository_context.and_then(|context| context.check_evidence.as_ref());
    let observations = repository_context.and_then(|context| context.observations.as_ref());
    let unsettled = |path: &String| {
        coverage
            .get(path)
            .is_some_and(|status| status == "unsettled")
    };
    let settled = |path: &String| {
        coverage.get(path).is_some_and(|status| {
            matches!(
                status.as_str(),
                "settled_no_findings" | "settled_with_findings"
            )
        })
    };
    let mut stopped = false;
    let mut all_settled = capacity.unassigned_selected_paths.is_empty();
    let mut requested = 0;
    for (unit, (plan, prompt, _)) in units.iter().zip(crate::review::planned_requests(prepared)) {
        let unit = UnitEvidenceRef::from(unit);
        if unit.paths != plan.unit.as_slice() {
            return Ok(false);
        }
        match unit.status {
            None => {
                if unit.request_sha256.is_some() || !unit.paths.iter().all(unsettled) {
                    return Ok(false);
                }
                stopped = true;
                all_settled = false;
            }
            Some(status) => {
                let request = crate::review::sent_request(
                    prompt,
                    context,
                    adapter,
                    check_evidence,
                    observations,
                )?;
                if stopped || unit.request_sha256 != Some(digest(request.as_bytes()).as_str()) {
                    return Ok(false);
                }
                requested += 1;
                match status {
                    RunStatus::Clean | RunStatus::Findings => {
                        if !unit.paths.iter().all(settled)
                            || (status == RunStatus::Findings)
                                != unit.paths.iter().any(|path| {
                                    coverage
                                        .get(path)
                                        .is_some_and(|value| value == "settled_with_findings")
                                })
                        {
                            return Ok(false);
                        }
                    }
                    RunStatus::Unavailable | RunStatus::Incomplete => {
                        if status == RunStatus::Unavailable && !unit.paths.iter().all(unsettled) {
                            return Ok(false);
                        }
                        stopped = true;
                        all_settled = false;
                    }
                    RunStatus::ChecksOnly => return Ok(false),
                }
            }
        }
    }
    if status != RunStatus::ChecksOnly && !capacity.unassigned_selected_paths.iter().all(unsettled)
    {
        return Ok(false);
    }
    if matches!(status, RunStatus::Clean | RunStatus::Findings)
        && (!all_settled || (requested == 0 && prepared.plan.admission.status != "no_changes"))
    {
        return Ok(false);
    }
    if status == RunStatus::Unavailable
        && (requested != 1
            || units
                .first()
                .and_then(|unit| UnitEvidenceRef::from(unit).status)
                != Some(RunStatus::Unavailable))
    {
        return Ok(false);
    }
    Ok(true)
}

pub(crate) fn verify(
    git: &Git,
    bytes: Option<&[u8]>,
    prepared: &Prepared,
    requirements: &str,
    observation_file: Option<&Path>,
) -> Result<Verification> {
    let Some(bytes) = bytes else {
        return Ok(Verification::new(
            prepared,
            "missing",
            "No receipt found",
            4,
        ));
    };
    let Some(receipt) = decode(bytes)? else {
        return Ok(Verification::stale(
            prepared,
            "Unsupported receipt kind/version or incorrect evidence digest",
        ));
    };
    let mut result = verify_receipt(git, &receipt, prepared, requirements)?;
    if result.exit_code == 4 {
        return Ok(result);
    }
    let binding = receipt
        .evidence
        .repository_context
        .as_ref()
        .and_then(|context| context.observations.as_ref());
    result.observation_content = match (binding, observation_file) {
        (Some(binding), Some(path)) => {
            let input =
                crate::observation_context::Input::read(path, &receipt.evidence.comparison)?;
            if !binding.matches(&input) {
                return Ok(Verification::stale(
                    prepared,
                    "Operator observation bytes do not match the receipt",
                ));
            }
            Some("matched")
        }
        (Some(_), None) => Some("commitment_only"),
        (None, Some(_)) => {
            return Ok(Verification::stale(
                prepared,
                "Receipt has no operator observation binding",
            ));
        }
        (None, None) => None,
    };
    Ok(result)
}

fn verify_evidence(
    git: &Git,
    e: &Evidence,
    prepared: &Prepared,
    requirements: &str,
) -> Result<Verification> {
    let answer = |status, reason, exit_code| Verification::new(prepared, status, reason, exit_code);
    let plan = &prepared.plan;
    let Some(adapter) = Adapter::from_protocol(&e.reviewer_protocol) else {
        return Ok(answer(
            "stale",
            "Receipt does not match the intended committed inputs",
            4,
        ));
    };
    if e.comparison != plan.comparison
        || e.trusted_base != plan.trusted_base
        || e.inputs != InputBinding::capture(prepared, requirements)?
        || e.trust_mode != TRUST_MODE
        || match e.account_policy {
            Some(crate::runtime::AccountPolicy::Organization) => {
                adapter != Adapter::ClaudeCode
                    || !e
                        .executable_sha256
                        .as_deref()
                        .is_some_and(crate::runtime::valid_sha256)
            }
            None => e.executable_sha256.is_some(),
        }
        || (e.runtime_context.is_some()
            && (adapter == Adapter::Omp || e.account_policy.is_some()))
        || (e.native_inventory.is_some()
            && (e.runtime_context.is_none() || adapter != Adapter::ClaudeCode))
        // A repository review names the tree its reviewer could read and the
        // request it was sent; both must be what this build would use.
        || e.repository_context.as_ref().is_some_and(|context| {
            git.tree_oid(&e.comparison.head).ok().as_deref() != Some(context.tree.as_str())
                || context.check_evidence.as_ref().is_some_and(|binding| {
                    e.units.is_none() || !binding.valid(&e.comparison.head, e.checks.len())
                })
                || context.observations.as_ref().is_some_and(|binding| {
                    e.units.is_none() || !binding.valid(&e.comparison)
                })
                || if let Some(units) = &e.units {
                    crate::review::request_set_digest(units.iter().filter_map(|unit| unit.request_sha256.as_deref()))
                        .ok().flatten().as_deref() != Some(context.request_sha256.as_str())
                } else {
                    prepared.prompt.as_deref()
                        .and_then(|prompt| crate::plan::repository_request(prompt, adapter))
                        .map(|request| digest(request.as_bytes()))
                        .as_deref() != Some(context.request_sha256.as_str())
                }
        })
    {
        return Ok(answer(
            "stale",
            "Receipt does not match the intended committed inputs",
            4,
        ));
    }
    let answer = |status, reason, exit_code| Verification {
        recorded_status: Some(e.status.name()),
        reviewed_head: Some(e.comparison.head.clone()),
        ..answer(status, reason, exit_code)
    };
    if e.coverage.len() != plan.unit.len()
        || !plan.unit.iter().all(|path| e.coverage.contains_key(path))
    {
        return Ok(answer(
            "incomplete",
            "Receipt does not cover the assigned paths",
            3,
        ));
    }
    if !verify_units(
        e.units.as_deref(),
        prepared,
        &e.coverage,
        e.status,
        e.repository_context.as_ref(),
        adapter,
    )? {
        return Ok(answer(
            "stale",
            "Receipt unit evidence does not match its planned requests and coverage",
            4,
        ));
    }
    let mut finding_ids = BTreeSet::new();
    let mut finding_paths = BTreeMap::new();
    for finding in &e.findings {
        if !hash_valid(&finding.id)
            || !hash_valid(&finding.evidence_sha256)
            || !finding_ids.insert(&finding.id)
        {
            return Ok(answer("stale", "Invalid or duplicate finding evidence", 4));
        }
        let Some(assigned) = prepared.assigned_anchor(
            finding.side,
            &finding.path,
            &finding.commit,
            &finding.blob,
            finding.line,
        ) else {
            return Ok(answer(
                "stale",
                "Finding coordinates do not match a selectable source anchor",
                4,
            ));
        };
        if e.units.as_ref().is_some_and(|units| {
            !units.iter().any(|unit| {
                matches!(
                    unit.status,
                    Some(RunStatus::Clean | RunStatus::Findings | RunStatus::Incomplete)
                ) && unit.paths.iter().any(|path| path == assigned)
            })
        }) {
            return Ok(answer(
                "stale",
                "Finding belongs to an unexecuted review unit",
                4,
            ));
        }
        *finding_paths.entry(assigned).or_insert(0usize) += 1;
    }
    let fully_settled = e
        .coverage
        .iter()
        .all(|(path, status)| match status.as_str() {
            "settled_with_findings" => finding_paths
                .get(path.as_str())
                .is_some_and(|&count| count <= crate::plan::MAX_FINDINGS_PER_FILE),
            "settled_no_findings" => {
                !finding_paths.contains_key(path.as_str())
                    && plan.clean_verdict_supported(&prepared.anchors, path)
            }
            _ => false,
        });
    let complete = match plan.admission.status {
        "admitted" => {
            fully_settled
                && match e.status {
                    RunStatus::Clean => e.findings.is_empty(),
                    RunStatus::Findings => !e.findings.is_empty(),
                    _ => false,
                }
        }
        "no_changes" => {
            e.status == RunStatus::Clean && e.findings.is_empty() && e.coverage.is_empty()
        }
        "checks_only" => {
            e.status == RunStatus::ChecksOnly
                && e.findings.is_empty()
                && e.coverage.values().all(|s| s == "model_skipped:tier_low")
                && !plan.checks.is_empty()
        }
        _ => false,
    };
    if !complete {
        return Ok(answer(
            "incomplete",
            "Recorded review or required coverage is incomplete",
            3,
        ));
    }
    let checks: BTreeMap<_, _> = e.checks.iter().map(|c| (&c.name, c)).collect();
    if checks.len() != e.checks.len()
        || checks.len() != plan.checks.len()
        || !plan.checks.iter().all(|p| {
            checks.get(&p.name).is_some_and(|c| {
                c.command_sha256 == p.command_sha256
                    && c.status == "passed"
                    && c.exit_code == Some(0)
                    && c.stdout_sha256.as_deref().is_some_and(hash_valid)
                    && c.stderr_sha256.as_deref().is_some_and(hash_valid)
            })
        })
    {
        return Ok(answer(
            "checks_failed",
            "Required check evidence is absent, mismatched or unsuccessful",
            5,
        ));
    }
    if e.findings.iter().any(|f| f.severity != Severity::P3) {
        return Ok(answer(
            "findings",
            "Current receipt records blocking findings",
            2,
        ));
    }
    Ok(answer(
        "current",
        "Unsigned receipt is consistent with the intended committed inputs",
        0,
    ))
}

fn verify_receipt(
    git: &Git,
    receipt: &Receipt,
    prepared: &Prepared,
    requirements: &str,
) -> Result<Verification> {
    let Some(stamp) = &receipt.restamp else {
        return verify_evidence(git, &receipt.evidence, prepared, requirements);
    };
    if receipt
        .evidence
        .repository_context
        .as_ref()
        .is_some_and(|context| context.observations.is_some())
        && receipt.evidence.comparison != stamp.comparison
    {
        return Ok(Verification::stale(
            prepared,
            "Operator observations are pinned to the original comparison",
        ));
    }
    if stamp.comparison != prepared.plan.comparison
        || stamp.inputs != InputBinding::capture(prepared, requirements)?
    {
        return Ok(Verification::stale(
            prepared,
            "Restamp does not match intended committed inputs",
        ));
    }
    let old = match historical(
        git,
        &receipt.evidence.comparison,
        &receipt.evidence.inputs,
        requirements,
    ) {
        Ok(old) => old,
        Err(_) => {
            return Ok(Verification::stale(
                prepared,
                "Original review comparison is unavailable",
            ));
        }
    };
    let mut result = verify_evidence(git, &receipt.evidence, &old, requirements)?;
    if !matches!(result.exit_code, 0 | 2) {
        return Ok(Verification::stale(
            prepared,
            "Original review or required check evidence is not eligible for restamping",
        ));
    }
    if !equivalent(git, &old, prepared)? {
        return Ok(Verification::stale(
            prepared,
            "Restamp equivalence cannot be proven",
        ));
    }
    result.head.clone_from(&prepared.plan.comparison.head);
    result.restamped = true;
    result.reason = if result.exit_code == 2 {
        "Equivalent original review records blocking findings"
    } else {
        "Original review and check evidence is equivalent; no new execution"
    };
    Ok(result)
}

fn historical(
    git: &Git,
    comparison: &Comparison,
    inputs: &InputBinding,
    requirements: &str,
) -> Result<Prepared> {
    inputs.prepare(git, git.replay(comparison)?, requirements)
}

/// Compare all three full trees and the effective review inputs. The only
/// permitted difference in the actual request is its pinned comparison IDs.
fn equivalent(git: &Git, original: &Prepared, target: &Prepared) -> Result<bool> {
    let a = &original.plan;
    let b = &target.plan;
    let tree = |commit: Option<&str>| commit.map(|commit| git.tree_oid(commit)).transpose();
    if git.tree_oid(&a.comparison.head)? != git.tree_oid(&b.comparison.head)?
        || tree(a.comparison.base.as_deref())? != tree(b.comparison.base.as_deref())?
        || tree(a.comparison.requested_base.as_deref())?
            != tree(b.comparison.requested_base.as_deref())?
        || tree(a.trusted_base.as_deref())? != tree(b.trusted_base.as_deref())?
        || original.anchors != target.anchors
    {
        return Ok(false);
    }
    fn effective_plan(prepared: &Prepared) -> Result<serde_json::Value> {
        let mut plan = serde_json::to_value(&prepared.plan)?;
        let fields = plan.as_object_mut().ok_or("Invalid plan encoding")?;
        fields.remove("comparison");
        fields.remove("trusted_base");
        if let Some(units) = fields
            .get_mut("capacity")
            .and_then(|capacity| capacity.get_mut("units"))
            .and_then(serde_json::Value::as_array_mut)
        {
            for unit in units {
                unit.as_object_mut()
                    .ok_or("Invalid capacity unit encoding")?
                    .remove("prompt_sha256");
            }
        }
        Ok(plan)
    }
    fn effective_prompts(prepared: &Prepared) -> Result<Vec<(&str, &str)>> {
        crate::review::planned_requests(prepared)
            .map(|(_, prompt, _)| {
                let projection = prompt.find("\n{").ok_or("Invalid review projection")? + 1;
                let (contract, json) = prompt.split_at(projection);
                let prefix = format!(
                    "{{\"comparison\":{},",
                    serde_json::to_string(&prepared.plan.comparison)?
                );
                let body = json
                    .strip_prefix(&prefix)
                    .ok_or("Invalid review comparison projection")?;
                Ok((contract, body))
            })
            .collect()
    }
    Ok(effective_plan(original)? == effective_plan(target)?
        && effective_prompts(original)? == effective_prompts(target)?)
}

pub(crate) fn restamp(
    git: &Git,
    bytes: &[u8],
    target: &Prepared,
    requirements: &str,
) -> Result<Receipt> {
    let mut receipt = decode(bytes)?.ok_or("Unsupported or invalid source receipt")?;
    if receipt
        .evidence
        .repository_context
        .as_ref()
        .is_some_and(|context| context.observations.is_some())
        && receipt.evidence.comparison != target.plan.comparison
    {
        return Err(
            "Operator observations are comparison-specific; a fresh review is required".into(),
        );
    }
    let old = historical(
        git,
        &receipt.evidence.comparison,
        &receipt.evidence.inputs,
        requirements,
    )?;
    let source = verify_evidence(git, &receipt.evidence, &old, requirements)?;
    if !matches!(source.exit_code, 0 | 2) {
        return Err("Source receipt lacks complete review and passing check evidence".into());
    }
    if let Some(stamp) = &receipt.restamp {
        let previous = historical(git, &stamp.comparison, &stamp.inputs, requirements)?;
        if stamp.inputs != InputBinding::capture(&previous, requirements)?
            || !equivalent(git, &old, &previous)?
        {
            return Err("Source restamp equivalence cannot be proven".into());
        }
    }
    if !equivalent(git, &old, target)? {
        return Err("Review inputs or check snapshot changed; a fresh review is required".into());
    }
    receipt.restamp = Some(Restamp {
        comparison: target.plan.comparison.clone(),
        inputs: InputBinding::capture(target, requirements)?,
    });
    Ok(receipt)
}
