//! Conservative capacity diagnostics for the unchanged, explicitly classified scope.
use std::io::{self, Write};
use std::num::NonZeroUsize;

use serde::Serialize;

use super::{Plan, REVIEW_CONTRACT, annotate_patch};
use crate::Result;
use crate::snapshot::{Git, Selection};

#[derive(Default, Serialize)]
struct Cost {
    paths: usize,
    changed_lines: usize,
    payload_bytes_lower_bound: usize,
}

#[derive(Serialize)]
struct PathCost<'a> {
    path: &'a str,
    scope: &'static str,
    changed_lines: usize,
    payload_bytes_lower_bound: usize,
}

impl Cost {
    fn add(&mut self, cost: &PathCost<'_>) {
        self.paths += 1;
        self.changed_lines += cost.changed_lines;
        self.payload_bytes_lower_bound += cost.payload_bytes_lower_bound;
    }
}

#[derive(Serialize)]
struct UnitLowerBounds {
    files: usize,
    changed_lines: usize,
    payload_bytes: usize,
}

#[derive(Serialize)]
pub(crate) struct Diagnostic<'a> {
    unit_budget: usize,
    status: &'static str,
    reasons: Vec<&'static str>,
    fixed_request_bytes_lower_bound: usize,
    selected: Option<Cost>,
    context_per_unit: Option<Cost>,
    paths: Vec<PathCost<'a>>,
    oversized_paths: Vec<&'a str>,
    unit_lower_bounds: Option<UnitLowerBounds>,
    minimum_units_lower_bound: Option<usize>,
}

/// Count mandatory JSON string escapes without allocating serialized patches.
/// Surrounding quotes and per-file metadata are deliberately not included.
fn payload_bytes(patch: &str) -> usize {
    patch.len()
        + patch
            .bytes()
            .map(|byte| match byte {
                b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
                0..=31 => 5,
                _ => 0,
            })
            .sum::<usize>()
}

pub(crate) fn inspect<'a>(
    git: &Git,
    plan: &'a Plan,
    budget: NonZeroUsize,
) -> Result<Diagnostic<'a>> {
    let mut result = Diagnostic {
        unit_budget: budget.get(),
        status: "unavailable",
        reasons: Vec::new(),
        fixed_request_bytes_lower_bound: REVIEW_CONTRACT.len(),
        selected: None,
        context_per_unit: None,
        paths: Vec::new(),
        oversized_paths: Vec::new(),
        unit_lower_bounds: None,
        minimum_units_lower_bound: None,
    };
    if plan.admission.reasons.contains(&"classification_limit") {
        result.reasons.push("classification_limit");
        return Ok(result);
    }
    if plan.unit.is_empty() {
        result.status = "not_applicable";
        result.reasons.push("no_model_targets");
        return Ok(result);
    }
    if plan.tier == "checks_only" {
        result.reasons.push("checks_only");
        return Ok(result);
    }

    let mut selected = Cost::default();
    let mut context = Cost::default();
    for file in &plan.files {
        let context_only = match file.scope {
            Selection::Selected => false,
            Selection::ContextOnly { .. } => true,
            Selection::Excluded { .. } => continue,
        };
        let patch = git.patch(file)?;
        let (stats, _) = annotate_patch(&patch, None, &mut Vec::new())?;
        let cost = PathCost {
            path: file.path.as_deref().expect("disclosed path"),
            scope: if context_only {
                "context_only"
            } else {
                "selected"
            },
            changed_lines: stats.changed_lines,
            // Every assigned hunk row has a prefix such as `a1 `; deletion
            // context carries no anchors. Extra digits only increase the cost.
            payload_bytes_lower_bound: payload_bytes(&patch)
                + if context_only {
                    0
                } else {
                    3 * stats.anchor_rows
                },
        };
        if context_only {
            context.add(&cost);
        } else {
            selected.add(&cost);
        }
        result.paths.push(cost);
    }

    let admission = &plan.admission;
    let file_capacity = admission.max_files.saturating_sub(context.paths);
    let line_capacity = admission
        .max_changed_lines
        .saturating_sub(context.changed_lines);
    let fixed_bytes = result.fixed_request_bytes_lower_bound + context.payload_bytes_lower_bound;
    let byte_capacity = admission.max_prompt_bytes.saturating_sub(fixed_bytes);
    if file_capacity == 0 {
        result.reasons.push("context_file_limit");
    }
    if context.changed_lines > admission.max_changed_lines {
        result.reasons.push("context_changed_line_limit");
    }
    if byte_capacity == 0 {
        result.reasons.push("context_payload_limit");
    }
    if result.reasons.is_empty() {
        for cost in &result.paths {
            if cost.scope == "selected"
                && (cost.changed_lines > line_capacity
                    || cost.payload_bytes_lower_bound > byte_capacity)
            {
                result.oversized_paths.push(cost.path);
            }
        }
        if !result.oversized_paths.is_empty() {
            result.reasons.push("single_path_limit");
        } else {
            let bounds = UnitLowerBounds {
                files: selected.paths.div_ceil(file_capacity),
                // If context uses the entire line allowance, individual
                // selected costs have already been verified to be zero.
                changed_lines: if line_capacity == 0 {
                    0
                } else {
                    selected.changed_lines.div_ceil(line_capacity)
                },
                payload_bytes: selected.payload_bytes_lower_bound.div_ceil(byte_capacity),
            };
            let minimum = bounds
                .files
                .max(bounds.changed_lines)
                .max(bounds.payload_bytes);
            if bounds.files > budget.get() {
                result.reasons.push("file_count_lower_bound");
            }
            if bounds.changed_lines > budget.get() {
                result.reasons.push("changed_line_lower_bound");
            }
            if bounds.payload_bytes > budget.get() {
                result.reasons.push("payload_lower_bound");
            }
            result.minimum_units_lower_bound = Some(minimum);
            result.unit_lower_bounds = Some(bounds);
        }
    }
    result.status = if result.reasons.is_empty() {
        "not_ruled_out"
    } else {
        "structurally_impossible"
    };
    result.selected = Some(selected);
    result.context_per_unit = Some(context);
    Ok(result)
}

impl Diagnostic<'_> {
    pub(crate) fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        writeln!(
            out,
            "Review capacity (at most {} units): {}",
            self.unit_budget, self.status
        )?;
        if let Some(minimum) = self.minimum_units_lower_bound {
            writeln!(out, "  Minimum necessary units (lower bound): {minimum}")?;
        }
        for reason in &self.reasons {
            writeln!(out, "  {reason}")?;
        }
        if let (Some(selected), Some(context)) = (&self.selected, &self.context_per_unit) {
            writeln!(
                out,
                "  Selected: {} paths, {} changed lines, at least {} payload bytes",
                selected.paths, selected.changed_lines, selected.payload_bytes_lower_bound
            )?;
            writeln!(
                out,
                "  Repeated context per unit: {} paths, {} changed lines, at least {} payload bytes",
                context.paths, context.changed_lines, context.payload_bytes_lower_bound
            )?;
            writeln!(
                out,
                "  Fixed request bytes per unit (lower bound): {}",
                self.fixed_request_bytes_lower_bound
            )?;
            for path in &self.paths {
                writeln!(
                    out,
                    "  {:?} ({}) — {} changed lines, at least {} payload bytes",
                    path.path, path.scope, path.changed_lines, path.payload_bytes_lower_bound
                )?;
            }
            for path in &self.oversized_paths {
                writeln!(out, "  Individual path cannot fit with context: {path:?}")?;
            }
        }
        writeln!(
            out,
            "  Lower bounds only; rules, requirements, remaining request overhead and extra anchor digits can increase cost. Not an admission or review. Use unit-plan for exact admission."
        )
    }
}
