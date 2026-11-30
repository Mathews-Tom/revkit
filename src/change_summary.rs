//! Local aggregate change metadata, not a review plan or verdict.
use serde::Serialize;

use crate::{
    Result, evidence_format::OFFLINE_SCHEMA_VERSION, local_records::read_regular,
    snapshot::Comparison,
};
use std::path::Path;

#[derive(Default, Serialize)]
struct CommittedCounts {
    changed_entries: u64,
    text_entries: u64,
    binary_entries: u64,
    added_lines: u64,
    removed_lines: u64,
}

#[derive(Serialize)]
pub(crate) struct CommittedSummary<'a> {
    kind: &'static str,
    schema_version: u8,
    comparison: &'a Comparison,
    #[serde(flatten)]
    counts: CommittedCounts,
    review_scope: &'static str,
    produces_review_verdict: bool,
}

fn records(bytes: &[u8]) -> Result<impl Iterator<Item = &[u8]>> {
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err("Unterminated Git metadata record".into());
    }
    Ok(bytes
        .split_inclusive(|&b| b == 0)
        .map(|r| &r[..r.len() - 1]))
}

fn count(bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err("Invalid Git line count".into());
    }
    Ok(std::str::from_utf8(bytes)?.parse()?)
}

pub(crate) fn committed<'a>(
    comparison: &'a Comparison,
    bytes: &[u8],
) -> Result<CommittedSummary<'a>> {
    let mut counts = CommittedCounts::default();
    for record in records(bytes)? {
        let mut parts = record.splitn(3, |&b| b == b'\t');
        let added = parts.next().ok_or("Missing Git added count")?;
        let removed = parts.next().ok_or("Missing Git removed count")?;
        if parts.next().is_none_or(<[u8]>::is_empty) {
            return Err("Missing Git metadata path".into());
        }
        counts.changed_entries += 1;
        if added == b"-" && removed == b"-" {
            counts.binary_entries += 1;
        } else {
            counts.text_entries += 1;
            counts.added_lines = counts
                .added_lines
                .checked_add(count(added)?)
                .ok_or("Added line count overflow")?;
            counts.removed_lines = counts
                .removed_lines
                .checked_add(count(removed)?)
                .ok_or("Removed line count overflow")?;
        }
    }
    Ok(CommittedSummary {
        kind: "committed_change_summary",
        schema_version: OFFLINE_SCHEMA_VERSION,
        comparison,
        counts,
        review_scope: "not_evaluated",
        produces_review_verdict: false,
    })
}

#[derive(Default, Serialize)]
struct WorktreeCounts {
    staged: u64,
    unstaged: u64,
    staged_and_unstaged: u64,
    untracked: u64,
    conflicted: u64,
    entries: u64,
}

#[derive(Serialize)]
pub(crate) struct WorktreeSummary {
    kind: &'static str,
    schema_version: u8,
    #[serde(flatten)]
    counts: WorktreeCounts,
    source: &'static str,
    authenticates_current_worktree: bool,
    produces_review_verdict: bool,
}

pub(crate) fn worktree(path: &Path) -> Result<WorktreeSummary> {
    let bytes = read_regular(path, 4 * 1024 * 1024)?;
    let mut counts = WorktreeCounts::default();
    for record in records(&bytes)? {
        if record.len() < 4 || record[2] != b' ' {
            return Err("Invalid Git porcelain v1 record".into());
        }
        let status = &record[..2];
        counts.entries += 1;
        match status {
            b"??" => counts.untracked += 1,
            b"DD" | b"AU" | b"UD" | b"UA" | b"DU" | b"AA" | b"UU" => counts.conflicted += 1,
            _ => {
                let [index, worktree] = [status[0], status[1]];
                if !b" MADT".contains(&index) || !b" MADT".contains(&worktree) || status == b"  " {
                    return Err("Unsupported Git porcelain status; export with --no-renames and no ignored entries".into());
                }
                counts.staged += u64::from(index != b' ');
                counts.unstaged += u64::from(worktree != b' ');
                counts.staged_and_unstaged += u64::from(index != b' ' && worktree != b' ');
            }
        }
    }
    Ok(WorktreeSummary {
        kind: "worktree_change_summary",
        schema_version: OFFLINE_SCHEMA_VERSION,
        counts,
        source: "operator_supplied_porcelain_v1",
        authenticates_current_worktree: false,
        produces_review_verdict: false,
    })
}
