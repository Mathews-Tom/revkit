//! Unsigned review evidence: consistency verification, not producer authentication.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::plan::{Prepared, Side, digest};
use crate::review::{Report, RunStatus, Severity};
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
        })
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
            .map_or(
                crate::runtime::Adapter::Omp,
                crate::runtime::Provenance::adapter,
            )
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

pub(crate) fn verify(
    git: &Git,
    bytes: Option<&[u8]>,
    prepared: &Prepared,
    requirements: &str,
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
    verify_receipt(git, &receipt, prepared, requirements)
}

fn verify_evidence(
    git: &Git,
    e: &Evidence,
    prepared: &Prepared,
    requirements: &str,
) -> Result<Verification> {
    let answer = |status, reason, exit_code| Verification::new(prepared, status, reason, exit_code);
    let plan = &prepared.plan;
    if e.comparison != plan.comparison
        || e.trusted_base != plan.trusted_base
        || e.inputs != InputBinding::capture(prepared, requirements)?
        || e.trust_mode != TRUST_MODE
        || !matches!(e.reviewer_protocol.as_str(), "omp" | "claude_code")
        || match e.account_policy {
            Some(crate::runtime::AccountPolicy::Organization) => {
                e.reviewer_protocol != "claude_code"
                    || !e
                        .executable_sha256
                        .as_deref()
                        .is_some_and(crate::runtime::valid_sha256)
            }
            None => e.executable_sha256.is_some(),
        }
        || (e.runtime_context.is_some()
            && (e.reviewer_protocol != "claude_code" || e.account_policy.is_some()))
        || (e.native_inventory.is_some() && e.runtime_context.is_none())
        // A repository review names the tree its reviewer could read and the
        // request it was sent; both must be what this build would use.
        || e.repository_context.as_ref().is_some_and(|context| {
            git.tree_oid(&e.comparison.head).ok().as_deref() != Some(context.tree.as_str())
                || prepared
                    .prompt
                    .as_deref()
                    .and_then(crate::plan::repository_request)
                    .map(|request| digest(request.as_bytes()))
                    .as_deref()
                    != Some(context.request_sha256.as_str())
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
        *finding_paths.entry(assigned).or_insert(0usize) += 1;
    }
    let fully_settled = e
        .coverage
        .iter()
        .all(|(path, status)| match status.as_str() {
            "settled_with_findings" => finding_paths
                .get(path.as_str())
                .is_some_and(|&count| count <= crate::plan::MAX_FINDINGS_PER_FILE),
            "settled_no_findings" => !finding_paths.contains_key(path.as_str()),
            _ => false,
        });
    let complete = match plan.admission.status {
        "admitted" => {
            fully_settled
                && plan.unit.iter().all(|path| {
                    prepared
                        .anchors
                        .iter()
                        .any(|anchor| plan.files[anchor.file_index].path.as_ref() == Some(path))
                })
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
    if stamp.comparison != prepared.plan.comparison
        || stamp.inputs != InputBinding::capture(prepared, requirements)?
    {
        return Ok(Verification::stale(
            prepared,
            "Restamp does not match intended committed inputs",
        ));
    }
    let old = match historical(git, &receipt.evidence.comparison, requirements) {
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

fn historical(git: &Git, comparison: &Comparison, requirements: &str) -> Result<Prepared> {
    crate::plan::prepare(git, git.replay(comparison)?, requirements)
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
        Ok(plan)
    }
    fn effective_prompt(prepared: &Prepared) -> Result<Option<(&str, &str)>> {
        let Some(prompt) = prepared.prompt.as_deref() else {
            return Ok(None);
        };
        let projection = prompt.find("\n{").ok_or("Invalid review projection")? + 1;
        let (contract, json) = prompt.split_at(projection);
        let prefix = format!(
            "{{\"comparison\":{},",
            serde_json::to_string(&prepared.plan.comparison)?
        );
        let body = json
            .strip_prefix(&prefix)
            .ok_or("Invalid review comparison projection")?;
        Ok(Some((contract, body)))
    }
    Ok(effective_plan(original)? == effective_plan(target)?
        && effective_prompt(original)? == effective_prompt(target)?)
}

pub(crate) fn restamp(
    git: &Git,
    bytes: &[u8],
    target: &Prepared,
    requirements: &str,
) -> Result<Receipt> {
    let mut receipt = decode(bytes)?.ok_or("Unsupported or invalid source receipt")?;
    let old = historical(git, &receipt.evidence.comparison, requirements)?;
    let source = verify_evidence(git, &receipt.evidence, &old, requirements)?;
    if !matches!(source.exit_code, 0 | 2) {
        return Err("Source receipt lacks complete review and passing check evidence".into());
    }
    if let Some(stamp) = &receipt.restamp {
        let previous = historical(git, &stamp.comparison, requirements)?;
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
