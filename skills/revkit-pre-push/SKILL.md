---
name: revkit-pre-push
description: Use when the developer explicitly asks for a Revkit review of committed changes, an independent pre-push review with Revkit, or asks to inspect or follow up on a saved Revkit review.
---

# Revkit pre-push

An operator-supervised workflow for ordinary functional changes in trusted repositories. Claude Code can be the author session; Revkit calls a separate configured reviewer in a fresh session. Session separation is not proof of model-family independence or confinement.

The trigger (including `/revkit-pre-push`) authorizes **offline preparation only**, not disclosure to a reviewer. Do not trigger from an ordinary edit, commit or push request. No author-session substitute for the independent review, automatic retries, fallback, code changes, checks, commits or push. This skill is not a hook or merge gate.

## 1. Pin the input and discover the installed runtime

- Ask the operator to select the trusted repository, approved trusted base, intended committed head and exact requirements (including an explicitly agreed empty string). Resolve each chosen revision locally to a full commit ID with `git -C "$REPO" rev-parse --verify --end-of-options "$REV^{commit}"`; confirm the full IDs and requirements with the operator. Do not infer a trusted base from the default branch, current checkout, receipt or reviewer output. Do not include staged, unstaged or untracked changes. If the inputs or committed trusted policy are missing, stop; do not initialize, edit policy, fetch or commit on the operator's behalf.
- Identify the actual Revkit executable (`command -v revkit`, or the operator's explicit path) and run its `--version`, `--help`, `plan --help`, `doctor --help` and `review --help`. Retain the executable path and version throughout. Package version alone does not identify a development build; inspect command capabilities rather than presuming features from `0.3.0`. Do not install or replace a binary during this workflow.
- Ask for the approved reviewer route, configured model and destination (including account/organization when applicable). Use a specific existing executable/profile and model; do not inspect credentials, sign in, probe an account, or change runtime configuration. Use only rights-cleared source, approved software and an approved account. If approval or configuration is unclear, stop.

| Actual CLI | Route options for `doctor` and `review` | Route options for `plan` |
|---|---|---|
| Published 0.2.0 | `--harness /absolute/path/to/omp --model provider/model` | None |
| Build exposing `--profile` | Named operator-approved global profile (`--profile NAME`) **or** supported explicit OMP options as above | Same options as the selected route, if advertised |

On 0.2.0, OMP is required for review; Claude Code here is only the author. Preview builds may also be OMP-only. A `--profile` flag is not evidence of native Claude Code support. For a requested native route, require an installed build that exposes and recognizes that configured adapter, plus operator confirmation that the exact runtime tuple is approved. Never pass `claude` as an OMP harness or substitute OMP when native is requested. Unknown, unsupported or unavailable route: report and stop; no review.

Revkit's experimental native adapter refuses execution from within an active Claude Code session; no supported nested route has been qualified. For a native request, report that boundary and stop before dispatch; the operator may conduct a separately authorized native review from a separate terminal. Never bypass the guard or change the requested reviewer. In-session review with an explicitly selected OMP route remains available.

## 2. Plan locally, then pause for consent

Use the actual absolute executable and repo paths. The examples use shell variables for the independently selected full IDs and exact requirements; preserve quoting. Append route flags only to commands supporting them (above).

```sh
"$REVKIT" --repo "$REPO" plan --base "$BASE" --head "$HEAD_SHA" \
  --requirements "$REQUIREMENTS" --format json
```

- Present the plan's trusted/requested base, actual merge base and head, effective rules, requirements, selected paths, context-only paths, exclusions with reasons, and admission status, reason(s), measured sizes and limits. If `input_binding` or `review_readiness` is present, retain it and show readiness counts. Otherwise use `files`, `unit` and `admission`; don't invent preview fields. Exit 0 means a plan was produced, **not** that it was admitted. Nothing has been reviewed yet.
- Stop if the plan fails, refuses admission, has unavailable or incomplete input/classification, has no model-assigned scope, or disagrees with the operator's intended comparison. Preserve the original result; do not narrow scope, alter rules/requirements, expand limits or split into units to obtain admission. Report the actual reason and await a separate operator decision.
- For an admitted plan, use `doctor --base "$BASE" --format json` with the same explicitly selected reviewer route, without a live provider probe. Present local readiness and the selected executable/profile/model. Stop on missing or mismatched runtime readiness. Local readiness does not prove an account route works.
- In a **separate turn**, request explicit consent for one review: exact repository and full commit IDs (including merge base), exact requirements, planned rules and paths, what will be disclosed (filtered committed patch including context, effective rules and requirements), destination, selected runtime/profile/model, admission limits and a specific local timeout. Explain that timeout is not a billing/token cap and that tools are not authorized. Review consent must cover the exact plan, not a general willingness to use Revkit. Approval in an earlier request, a successful plan or a Claude Code tool permission prompt is not this consent. If all approval conditions cannot be shown together, do not dispatch.

If the operator declines, is silent, changes the input or grants only partial consent, do not dispatch. Changed inputs or route require fresh local preparation and consent.

## 3. Run once and report the actual result

Only after the explicit decision, invoke a single review of the exact approved input and route. Reconfirm the binary, plan and runtime locally if they may have changed; stop on drift. For published 0.2.0 or an explicitly selected OMP route:

```sh
"$REVKIT" --repo "$REPO" review --base "$BASE" --head "$HEAD_SHA" \
  --requirements "$REQUIREMENTS" --harness "$OMP" --model "$MODEL" \
  --trusted-local --timeout-seconds "$TIMEOUT_SECONDS" --format json
```

For a supported, explicitly selected profile, replace the harness/model pair with `--profile "$PROFILE"`; no implicit default or fallback. Do not add `--run-checks`. `--trusted-local` requires a trusted checkout; it is not a sandbox. Capture the exit status and JSON even for a nonzero exit.

Record the exact returned run ID, never assume the latest run is this attempt. When a saved run exists, inspect it offline even if execution was incomplete:

```sh
"$REVKIT" --repo "$REPO" findings --run "$RUN" --format json
```

Present the saved head, original findings with IDs/severities and anchored locations (including base-side vs head-side), per-path coverage and unsettled/skipped/excluded paths with reasons, selected versus observed runtime/model, checks actually recorded and exit/status. Preserve partial findings and unknown fields; never infer zero findings, complete coverage, executed checks or billing from absent data. An anchored finding is a candidate for operator adjudication, not proof of a defect. An admitted plan is not coverage; a successful findings lookup is not a successful review. On incomplete/unavailable results, say so and stop rather than treating them as clean or rerunning. Do not declare approval to push, even for a complete zero-finding run.

## 4. Follow-up only on operator request

Published 0.2.0 supports `findings` and `rules explain` on saved runs, but not `group`, `disposition`, `rounds`, `receipt` or `verify`. On other builds, check the actual top-level help and relevant command help first; skip unsupported operations and label the limitation. Do not simulate their evidence.

- With operator-confirmed grouping, use `group --run RUN --member 'LABEL=FINDING_ID'` to display common causes without altering original findings or severities.
- For a supported `disposition record`, independently select the exact target snapshot and evidence; obtain explicit human consent for each finding, action, approver and reason before using `--authorized`. A challenge or reviewed repair requires separately reviewed benign evidence; a waiver records a reason, not technical proof. Read command help for the supported arguments. A citation or later absence is not proof.
- Any correction is outside this skill and separately authorized. For a later committed head, repeat planning and consent, using the initial pinned trusted base and requirements exactly. If the trusted base or merge base changes, start a separate sequence. Retain run IDs in order, including incomplete runs; at most three follow-up attempts. If available, `rounds --run INITIAL --run FOLLOWUP ... --requirements REQUIREMENTS --format json` compares coverage and lifecycle offline. Inspect current/stale dispositions; do not presume repair when a finding disappears.
- If supported and requested, `receipt export --run RUN` exports unsigned evidence. Use `verify --base BASE --head HEAD_SHA --requirements REQUIREMENTS --receipt FILE --format json` against independently selected exact inputs (never derive them from the receipt); retain the original verdict. An unsigned receipt is not authenticated approval.

Finish with the exact head, original findings, coverage, current/stale human attestations if supported, checks actually recorded, and remaining decisions. No push, merge or publication.
