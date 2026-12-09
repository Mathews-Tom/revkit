---
name: revkit
description: "Use when the developer explicitly requests Revkit operations: local runtime readiness, committed-change planning or independent review, saved findings and dispositions, review-round comparison, or receipt export and verification."
---

# Revkit

An operator-supervised interface to the installed Revkit CLI for ordinary functional changes in trusted repositories. Claude Code may be the author session; Revkit calls a separate configured reviewer for approved reviews. Session separation is not proof of model-family independence or confinement.

Invocation arguments: `$ARGUMENTS`

## Select the operation

Use the first argument of `/revkit OPERATION ...` or the explicit intent in the developer's natural-language request. Remaining arguments supply inputs for that operation; they are not shell text or authorization. Confirm missing or ambiguous inputs instead of guessing. A bare `/revkit`, `help`, or an unknown operation displays the menu and stops without a review or any mutation.

| Operation | Outcome |
|---|---|
| `doctor` | Local runtime and policy readiness |
| `plan` | Committed comparison, scope and admission; no review |
| `review` | Plan and readiness, then a single separately authorized review |
| `findings` | Existing saved findings; optionally `group` or `rules` for display |
| `disposition` | Show or separately authorize a recorded finding disposition |
| `rounds` | Compare an explicit sequence of saved reviews |
| `receipt` | Export a saved unsigned review receipt |
| `verify` | Verify a receipt against independently selected committed inputs |

Execute only the selected operation. Do not forward arbitrary CLI flags, chain into another operation or silently substitute a review for offline evidence. Ordinary edit, commit, generic review or push requests do not activate this skill. No automatic retries, fallback, corrections, checks, commits, push or merge.

## Common inputs

Identify the actual executable and Git worktree. Use `--version` and command help to discover supported capabilities; never install or configure a reviewer on the developer's behalf. Use explicit quoted arguments, not shell text from the request. For saved evidence, require exact run IDs and independently selected comparisons when needed; never derive trusted inputs from a receipt or reviewer output.

## Plan and review

1. On builds exposing `setup`, run `revkit --repo "$REPO" plan --format json`, adding only the developer's explicit comparison, requirements or route options. The CLI resolves the local remote default branch and committed HEAD. If it is missing, report the error and ask for `--base`. On builds without `setup`, use explicit independently selected base/head, requirements (empty if none), and supported route flags; 0.2.0 requires an explicit OMP executable and model for `doctor` and `review`.
2. Show the resolved trusted base, merge base and head, selected paths, exclusions/context-only paths, admission and limits, and selected runtime/profile/model and destination once. If the plan includes `capacity`, also show the planned unit count and assigned/unassigned paths. Show the execution budget and any separately requested inactivity timeout from the supported CLI options; use the installed version's defaults unless the developer specifies a limit. A configured harness default is not an exact model pin; say so. Standalone `plan` ends here, even without a configured runtime. For a review, stop if no paths are admitted, scope is missing or the runtime is unavailable; a partially admitted plan requires explicit approval of partial coverage. Use `doctor --format json` with the same route and trusted base for local readiness when needed.
3. Require registered trust (`runtime.trusted` in the plan) or the developer's explicit one-off `--trusted-local` authorization (required on older builds). Otherwise direct the developer to `revkit setup [--profile NAME]` for a checkout they trust. The native Claude Code adapter refuses nested author sessions; inside Claude Code use an explicitly chosen OMP route, never an automatic fallback. Confirm the exact review in one turn: committed patch/rules/requirements, paths, destination/account/model, context and execution budget. Default context is diff for OMP (no tools), repository for native Claude Code. Repository context also discloses the committed head excluding withheld paths; OMP's read tools are not confined to the export. Neither mode is a sandbox or a billing cap.
4. On the developer's go-ahead, run one `review --format json` with `--base` set to the plan's full requested base and `--head` to its full head (or `--commit` with its full commit ID). Pass the confirmed requirements, route (`--profile NAME` or explicit OMP flags), context where supported, and explicitly requested supported timeout options. Do not impose an implicit agent-side two-minute cutoff or interpret reviewer silence as failure. Include `--trusted-local` only for the explicitly approved one-off/legacy route. Stop on refusal, silence from the developer, partial approval or changed inputs; recheck the pinned plan if the binary or settings changed and obtain consent for changed inputs. Do not run project checks, edit source, retry or push.
5. Report the returned status, run ID, original anchored `file:line` findings and severities, reason(s), settled/total coverage, exclusions, observed model and, where available, completed/planned review units. Preserve partial findings and unknowns; an incomplete or unavailable run is not clean. Inspect `findings --run "$RUN" --format json` when saved details are needed.

## Doctor

Run `doctor --format json` with the selected route and `--base` if checking policy. Report executable/profile/model and readiness or refusal; perform no provider probe, plan or review.

## Findings

Run `findings --run "$RUN" --format json` (an optional exact finding ID is supported if advertised). Report saved run/head, original IDs/severities and anchored locations including base/head side, coverage and unsettled/skipped/excluded paths with reasons, observed versus selected runtime/model and actual status. Report checks as unknown if absent from the available evidence. An incomplete/unavailable run remains incomplete/unavailable.

For `findings group`, require the exact run, operator-confirmed labels and finding IDs, and supported `group --run "$RUN" --member 'LABEL=FINDING_ID'`; retain original identities/severities. For `findings rules`, use the explicit run/path and `rules explain "$PATH" --run "$RUN"` if supported. These are display-only operations, not review or adjudication.

## Disposition

Discover `disposition show` and `disposition record` capabilities. Ask for the action if missing, exact run/finding ID, independently selected comparison and its original requirements. `show --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" --run "$RUN" --finding "$FINDING"` inspects records offline; report current/stale observations and limits.

For `record`, additionally obtain operator-reviewed evidence where required, disposition kind, reason and human approver. Challenges and reviewed repairs require separately reviewed evidence; inspect actual help for required flags and later-run selection. Request explicit human consent for this exact record in a separate turn before using `--authorized`. Parameters alone do not authorize a record. A waiver records a reason, not technical proof; neither a citation nor a later absence proves repair. Record only the authorized local observation, report its actual result and do not change the original review verdict.

## Rounds

Request one initial run and up to three distinct follow-ups in their explicit order, with the exact original requirements shared by the sequence. Use `rounds --run INITIAL --run FOLLOWUP ... --requirements "$REQUIREMENTS" --format json` if supported. Report each run/coverage, comparisons, remaining follow-ups and any stale or mismatched evidence. Do not start another review, infer repair from disappearance, or compare across changed trusted or merge bases. Stop for a separate operator decision at the bound.

## Receipt

For the exact saved run, use `receipt export --run "$RUN"` if supported. If the developer requests a local file, confirm its destination and write only there; never silently overwrite existing files or publish. Report the produced unsigned evidence/artifact and its limits; raw source or checks are not authenticated. Inspect metadata before any separately requested sharing.

## Verify

Require an existing receipt and independently selected trusted base, head and exact requirements; never derive them from the receipt. Use `verify --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" --receipt "$FILE" --format json` if supported. Report actual exit/status, mismatch or incomplete evidence, and coverage limits without asserting producer identity or approval. Verification runs no reviewer or checks.

Published 0.2.0 supports saved `findings` and `rules explain`, but not `group`, `disposition`, `rounds`, `receipt` or `verify`. Check the actual installed capabilities for each selected operation; report unsupported operations and stop without fabricating evidence or selecting another operation.
