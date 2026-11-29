//! Opt-in, metadata-only diagnostics; no harness transcript or credentials.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::local_records::{Store, now};
use crate::review::Report;
use crate::{Result, SCHEMA_VERSION, snapshot::Git};

const MAX_TTL: u64 = 86_400;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Diagnostic {
    schema_version: u8,
    created_at: u64,
    expires_at: u64,
    status: String,
    coverage: BTreeMap<String, usize>,
    findings: usize,
    checks: usize,
    failed_checks: usize,
}

#[derive(Serialize)]
pub(crate) struct Entry {
    id: String,
    diagnostic: Diagnostic,
}

fn prune(store: &Store, time: u64) -> Result<(Vec<Entry>, usize)> {
    let mut entries = Vec::new();
    let mut removed = 0;
    for id in store.ids()? {
        let diagnostic: Diagnostic = store.load(&id)?;
        if diagnostic.schema_version != SCHEMA_VERSION
            || diagnostic.expires_at <= diagnostic.created_at
            || diagnostic.expires_at - diagnostic.created_at > MAX_TTL
            || diagnostic.created_at > time
        {
            return Err("Invalid private debug metadata".into());
        }
        if diagnostic.expires_at <= time {
            store.remove(&id)?;
            removed += 1;
        } else {
            entries.push(Entry { id, diagnostic });
        }
    }
    Ok((entries, removed))
}

pub(crate) fn capture(git: &Git, report: &Report, ttl: u64) -> Result<Entry> {
    if !(1..=MAX_TTL).contains(&ttl) {
        return Err("Debug retention must be between 1 and 86400 seconds".into());
    }
    let store = Store::open(git, "debug", "debug-", true)?.ok_or("Missing debug store")?;
    let time = now()?;
    prune(&store, time)?;
    let mut coverage = BTreeMap::new();
    for status in report.coverage.values() {
        let status = match status.as_str() {
            "settled_with_findings"
            | "settled_no_findings"
            | "unsettled"
            | "model_skipped:tier_low" => status.as_str(),
            _ => return Err("Invalid saved coverage status".into()),
        };
        *coverage.entry(status.to_owned()).or_insert(0) += 1;
    }
    let diagnostic = Diagnostic {
        schema_version: SCHEMA_VERSION,
        created_at: time,
        expires_at: time + ttl,
        status: report.status.name().to_owned(),
        coverage,
        findings: report.findings.len(),
        checks: report.checks.len(),
        failed_checks: report
            .checks
            .iter()
            .filter(|check| check.status != "passed")
            .count(),
    };
    let id = store.append(&diagnostic)?;
    Ok(Entry { id, diagnostic })
}

pub(crate) fn list(git: &Git) -> Result<(Vec<Entry>, usize)> {
    let Some(store) = Store::open(git, "debug", "debug-", false)? else {
        return Ok((Vec::new(), 0));
    };
    prune(&store, now()?)
}
