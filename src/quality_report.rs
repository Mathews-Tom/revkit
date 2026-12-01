//! Read-only ordinary build and test outcome reporting from operator declarations.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    evidence_format::{OFFLINE_SCHEMA_VERSION, Object},
    local_records::read_regular,
    plan::digest,
};

const MAX_BYTES: usize = 256 * 1024;
const BASIS_POINTS: usize = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    kind: String,
    schema_version: u8,
    days: Vec<Object<Day>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Day {
    date: String,
    build: Option<Outcome>,
    test: Option<Outcome>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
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
    completed: usize,
    pass_rate_basis_points: Option<usize>,
}

impl Counts {
    fn add(&mut self, outcome: Option<Outcome>) {
        match outcome {
            Some(Outcome::Passed) => self.passed += 1,
            Some(Outcome::Failed) => self.failed += 1,
            Some(Outcome::Skipped) => self.skipped += 1,
            None => self.missing += 1,
        }
    }

    fn finish(&mut self) {
        self.completed = self.passed + self.failed;
        self.pass_rate_basis_points = (self.completed != 0)
            .then(|| (self.passed * BASIS_POINTS + self.completed / 2) / self.completed);
    }
}

#[derive(Default, Serialize)]
struct Aggregate {
    observed_days: usize,
    build: Counts,
    test: Counts,
}

impl Aggregate {
    fn add(&mut self, day: &Day) {
        self.observed_days += 1;
        self.build.add(day.build);
        self.test.add(day.test);
    }

    fn finish(&mut self) {
        self.build.finish();
        self.test.finish();
    }
}

#[derive(Serialize)]
pub(crate) struct Report {
    kind: &'static str,
    schema_version: u8,
    input_sha256: String,
    overall: Aggregate,
    months: BTreeMap<String, Aggregate>,
    source: &'static str,
    authenticates_execution: bool,
    infers_unreported_days: bool,
    produces_review_verdict: bool,
}

fn month(date: &str) -> Result<&str> {
    let bytes = date.as_bytes();
    let invalid = "Invalid outcome date; expected Gregorian YYYY-MM-DD";
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return Err(invalid.into());
    }
    let year = date[..4].parse::<u32>()?;
    let month = date[5..7].parse::<u32>()?;
    let day = date[8..].parse::<u32>()?;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => 0,
    };
    if year == 0 || day == 0 || day > max_day {
        return Err(invalid.into());
    }
    Ok(&date[..7])
}

pub(crate) fn inspect(path: &Path) -> Result<Report> {
    let bytes = read_regular(path, MAX_BYTES)?;
    let Object(document) = serde_json::from_slice::<Object<Document>>(&bytes)
        .map_err(|_| "Invalid development outcome document; expected v1 JSON with kind development_outcomes and days (see quality-report --help)")?;
    if document.kind != "development_outcomes" || document.schema_version != OFFLINE_SCHEMA_VERSION
    {
        return Err("Unsupported development outcome document kind or version".into());
    }
    let mut seen = BTreeSet::new();
    let mut months = BTreeMap::<String, Aggregate>::new();
    let mut overall = Aggregate::default();
    for Object(day) in &document.days {
        let month = month(&day.date)?;
        if !seen.insert(day.date.as_str()) {
            return Err("Duplicate development outcome date".into());
        }
        overall.add(day);
        if let Some(aggregate) = months.get_mut(month) {
            aggregate.add(day);
        } else {
            let mut aggregate = Aggregate::default();
            aggregate.add(day);
            months.insert(month.to_owned(), aggregate);
        }
    }
    overall.finish();
    for aggregate in months.values_mut() {
        aggregate.finish();
    }
    Ok(Report {
        kind: "development_quality_report",
        schema_version: OFFLINE_SCHEMA_VERSION,
        input_sha256: digest(&bytes),
        overall,
        months,
        source: "operator_declared_build_test_outcomes",
        authenticates_execution: false,
        infers_unreported_days: false,
        produces_review_verdict: false,
    })
}

impl Report {
    pub(crate) fn markdown(&self, out: &mut dyn Write) -> std::io::Result<()> {
        writeln!(
            out,
            "# Development quality report\n\nInput SHA-256: `{}`\n",
            self.input_sha256
        )?;
        writeln!(
            out,
            "Operator-declared outcomes only. Unreported days are not inferred. Pass rate is passed / completed; skipped and missing are excluded. Unknown means no completed outcomes. No execution authentication or review verdict.\n"
        )?;
        writeln!(
            out,
            "| Period | Observed days | Category | Passed | Failed | Skipped | Missing | Completed | Pass rate |"
        )?;
        writeln!(out, "|---|---:|---|---:|---:|---:|---:|---:|---:|")?;
        for (period, aggregate) in std::iter::once(("Overall", &self.overall)).chain(
            self.months
                .iter()
                .map(|(period, aggregate)| (period.as_str(), aggregate)),
        ) {
            for (category, counts) in [("Build", &aggregate.build), ("Test", &aggregate.test)] {
                write!(
                    out,
                    "| {period} | {} | {category} | {} | {} | {} | {} | {} | ",
                    aggregate.observed_days,
                    counts.passed,
                    counts.failed,
                    counts.skipped,
                    counts.missing,
                    counts.completed
                )?;
                if let Some(rate) = counts.pass_rate_basis_points {
                    writeln!(out, "{}.{:02}% |", rate / 100, rate % 100)?;
                } else {
                    writeln!(out, "Unknown |")?;
                }
            }
        }
        Ok(())
    }
}
