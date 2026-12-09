//! Bounded whole-review planning and conservative diagnostics for classified scope.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::num::NonZeroUsize;

use serde::Serialize;

use super::{
    Admission, Anchor, Batch, CapacityPlan, CapacityUnit, Plan, Prepared, REVIEW_CONTRACT,
    admit_with, annotate_patch, digest, project_paths,
};
use crate::Result;
use crate::policy::Policy;
use crate::snapshot::{File, Git, Selection};

const MAX_BATCHES: usize = 8;

impl CapacityUnit {
    fn new(plan: &Plan, prompt: &str) -> Self {
        Self {
            paths: plan.unit.clone(),
            admission: plan.admission.clone(),
            prompt_sha256: digest(prompt.as_bytes()),
        }
    }
}

fn try_batch(
    full: &Plan,
    selected: &BTreeSet<&str>,
    requirements: &str,
    patch_for: &mut impl FnMut(&File) -> Result<String>,
) -> Result<std::result::Result<Batch, Admission>> {
    let mut plan = project_paths(full, selected);
    let (prompt, anchors) = admit_with(&mut plan, requirements, patch_for)?;
    Ok(match prompt {
        Some(prompt) => Ok(Batch {
            plan,
            prompt,
            anchors,
        }),
        None => Err(plan.admission),
    })
}

fn note_reason(admission: &mut Admission, reason: &'static str) {
    if !admission.reasons.contains(&reason) {
        admission.reasons.push(reason);
    }
}

pub(super) fn prepare(
    git: &Git,
    plan: Plan,
    policy: Policy,
    requirements: &str,
) -> Result<Prepared> {
    // All trials use precisely the same pinned blobs. Keep raw patches only
    // during planning; anchor prefixes and JSON escaping depend on the unit.
    let mut cache = BTreeMap::<String, String>::new();
    let patch_for = |file: &File| -> Result<String> {
        let path = file.path.as_deref().expect("disclosed path");
        if let Some(patch) = cache.get(path) {
            return Ok(patch.clone());
        }
        let patch = git.patch(file)?;
        cache.insert(path.to_owned(), patch.clone());
        Ok(patch)
    };
    prepare_using(plan, policy, requirements, patch_for)
}

fn prepare_using(
    mut plan: Plan,
    policy: Policy,
    requirements: &str,
    mut patch_for: impl FnMut(&File) -> Result<String>,
) -> Result<Prepared> {
    let (prompt, mut anchors) = admit_with(&mut plan, requirements, &mut patch_for)?;
    let mut capacity = CapacityPlan {
        units: Vec::new(),
        unassigned_selected_paths: Vec::new(),
    };
    let mut batches = Vec::new();
    if let Some(prompt) = &prompt {
        capacity.units.push(CapacityUnit::new(&plan, prompt));
    } else {
        // A failed full admission may have accumulated anchors before hitting
        // its limit. Only anchors from admitted units can validate findings.
        anchors.clear();
        if plan.admission.status != "over_limit"
            || plan.admission.reasons.contains(&"classification_limit")
        {
            capacity.unassigned_selected_paths.clone_from(&plan.unit);
        } else if !requirements.is_empty()
            && payload_bytes(requirements) + REVIEW_CONTRACT.len() > plan.admission.max_prompt_bytes
        {
            note_reason(&mut plan.admission, "prompt_byte_limit");
            note_reason(&mut plan.admission, "requirements_byte_limit");
            capacity.unassigned_selected_paths.clone_from(&plan.unit);
        } else {
            let mut selected = BTreeSet::new();
            let mut current: Option<Batch> = None;
            let mut refusal_reasons = Vec::new();
            for (index, path) in plan.unit.iter().enumerate() {
                selected.insert(path.as_str());
                match try_batch(&plan, &selected, requirements, &mut patch_for)? {
                    Ok(batch) => {
                        current = Some(batch);
                        continue;
                    }
                    Err(admission) if current.is_none() => {
                        selected.clear();
                        capacity.unassigned_selected_paths.push(path.clone());
                        refusal_reasons.push("single_path_limit");
                        refusal_reasons.extend(admission.reasons);
                        continue;
                    }
                    Err(_) => {
                        selected.remove(path.as_str());
                    }
                }
                // An oversized path must not prevent subsequent eligible paths
                // from filling the current unit or starting another one.
                let singleton = BTreeSet::from([path.as_str()]);
                match try_batch(&plan, &singleton, requirements, &mut patch_for)? {
                    Ok(batch) => {
                        batches.push(current.take().expect("admitted preceding unit"));
                        if batches.len() == MAX_BATCHES {
                            capacity
                                .unassigned_selected_paths
                                .extend_from_slice(&plan.unit[index..]);
                            refusal_reasons.push("unit_budget");
                            break;
                        }
                        selected = singleton;
                        current = Some(batch);
                    }
                    Err(admission) => {
                        capacity.unassigned_selected_paths.push(path.clone());
                        refusal_reasons.push("single_path_limit");
                        refusal_reasons.extend(admission.reasons);
                    }
                }
            }
            if let Some(batch) = current {
                batches.push(batch);
            }

            let full_indices: BTreeMap<_, _> = plan
                .files
                .iter()
                .enumerate()
                .filter(|(_, file)| matches!(file.scope, Selection::Selected))
                .filter_map(|(index, file)| file.path.as_deref().map(|path| (path, index)))
                .collect();
            for batch in &batches {
                capacity
                    .units
                    .push(CapacityUnit::new(&batch.plan, &batch.prompt));
                anchors.extend(batch.anchors.iter().map(|anchor| {
                    let path = batch.plan.files[anchor.file_index]
                        .path
                        .as_deref()
                        .expect("assigned path");
                    Anchor {
                        file_index: full_indices[path],
                        side: anchor.side,
                        line: anchor.line,
                    }
                }));
            }

            if capacity.unassigned_selected_paths.is_empty() {
                plan.admission.status = "admitted";
                plan.admission.reasons.clear();
            } else {
                for reason in refusal_reasons {
                    note_reason(&mut plan.admission, reason);
                }
            }
            // There is no actual whole-review prompt in this mode. Unit
            // admissions retain exact emitted prompt sizes and line counts.
            plan.admission.prompt_bytes = None;
        }
    }
    plan.capacity = Some(capacity);
    Ok(Prepared {
        plan,
        policy,
        prompt,
        anchors,
        batches,
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SCHEMA_VERSION;
    use crate::plan::Side;
    use crate::policy::Rule;
    use crate::snapshot::Comparison;

    fn file(path: &str, scope: Selection) -> File {
        File {
            path: Some(path.into()),
            old_path: None,
            path_bytes_hex: None,
            change: "added",
            scope,
            old_mode: "000000".into(),
            new_mode: "100644".into(),
            old_blob: None,
            new_blob: Some(path.into()),
        }
    }

    fn planned(paths: &[&str], max_files: usize, max_changed_lines: usize) -> Prepared {
        let config =
            format!("[limits]\nmax_files={max_files}\nmax_changed_lines={max_changed_lines}");
        let policy = Policy::load_review(Some(&config), None, Vec::new(), None).unwrap();
        let mut files = vec![file("context", Selection::ContextOnly { reason: "test" })];
        files.extend(paths.iter().map(|path| file(path, Selection::Selected)));
        let unit = paths.iter().map(|path| (*path).to_owned()).collect();
        let effective_rules = paths
            .iter()
            .map(|path| ((*path).to_owned(), vec![format!("rule.{path}")]))
            .collect();
        let rules: Vec<_> = paths
            .iter()
            .map(|path| Rule {
                id: format!("rule.{path}"),
                source: "base".into(),
                body: format!("Review rule for {path}"),
            })
            .collect();
        let plan = Plan {
            kind: "plan",
            schema_version: SCHEMA_VERSION,
            comparison: Comparison {
                requested_base: Some("base".into()),
                base: Some("base".into()),
                head: "head".into(),
            },
            trusted_base: Some("base".into()),
            files,
            effective_rules,
            rule_bytes: rules.iter().map(|rule| rule.body.len()).sum(),
            rules,
            tier: "standard",
            unit,
            checks: Vec::new(),
            admission: Admission::new(policy.limits),
            capacity: None,
        };
        prepare_using(plan, policy, "operator requirements", |file| {
            if file.path.as_deref() == Some("oversized") {
                Ok("@@ -0,0 +1,4 @@\n+a\n+b\n+c\n+d\n".into())
            } else {
                Ok("@@ -0,0 +1,1 @@\n+x\n".into())
            }
        })
        .unwrap()
    }

    #[test]
    fn full_review_uses_original_prompt_when_it_fits() {
        let result = planned(&["a"], 2, 2);
        let prompt = result.prompt.as_ref().unwrap();
        assert!(result.batches.is_empty());
        let units = &result.plan.capacity.as_ref().unwrap().units;
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].paths, ["a"]);
        assert_eq!(units[0].prompt_sha256, digest(prompt.as_bytes()));
    }

    #[test]
    fn automatic_units_bind_context_rules_and_full_anchor_indices() {
        let result = planned(&["a", "b"], 2, 2);
        assert_eq!(result.plan.admission.status, "admitted");
        assert!(result.plan.admission.reasons.is_empty());
        assert_eq!(result.plan.admission.prompt_bytes, None);
        assert!(result.prompt.is_none());
        let capacity = result.plan.capacity.as_ref().unwrap();
        assert!(capacity.unassigned_selected_paths.is_empty());
        assert_eq!(capacity.units.len(), 2);
        for (batch, descriptor) in result.batches.iter().zip(&capacity.units) {
            let path = &batch.plan.unit[0];
            let (_, json) = batch.prompt.rsplit_once('\n').unwrap();
            let request: serde_json::Value = serde_json::from_str(json).unwrap();
            assert_eq!(request["requirements"], "operator requirements");
            assert_eq!(request["patches"][0]["path"], "context");
            assert_eq!(request["patches"][0]["context_only"], true);
            assert_eq!(request["rules"][0]["id"], format!("rule.{path}"));
            assert_eq!(request["rules"].as_array().unwrap().len(), 1);
            assert_eq!(descriptor.admission.changed_lines, Some(2));
            assert_eq!(descriptor.admission.prompt_bytes, Some(batch.prompt.len()));
            assert_eq!(descriptor.prompt_sha256, digest(batch.prompt.as_bytes()));
            assert_eq!(batch.anchors[0].file_index, 1);
            assert_eq!(
                batch
                    .plan
                    .assigned_anchor(&batch.anchors, Side::Head, path, "head", path, 1),
                Some(path.as_str())
            );
            assert_eq!(
                result.assigned_anchor(Side::Head, path, "head", path, 1),
                Some(path.as_str())
            );
        }
        assert_eq!(result.anchors[1].file_index, 2);
    }

    #[test]
    fn oversized_path_does_not_block_later_paths() {
        let result = planned(&["a", "oversized", "b"], 3, 3);
        let capacity = result.plan.capacity.as_ref().unwrap();
        assert_eq!(result.plan.admission.status, "over_limit");
        assert!(result.plan.admission.reasons.contains(&"single_path_limit"));
        assert_eq!(capacity.unassigned_selected_paths, ["oversized"]);
        assert_eq!(capacity.units[0].paths, ["a", "b"]);
        assert_eq!(result.anchors[1].file_index, 3);
    }

    #[test]
    fn unit_budget_records_every_remaining_path() {
        let result = planned(&["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"], 2, 2);
        let capacity = result.plan.capacity.as_ref().unwrap();
        assert_eq!(result.plan.admission.status, "over_limit");
        assert!(result.plan.admission.reasons.contains(&"unit_budget"));
        assert_eq!(capacity.units.len(), MAX_BATCHES);
        assert_eq!(capacity.unassigned_selected_paths, ["i", "j"]);
    }
}
