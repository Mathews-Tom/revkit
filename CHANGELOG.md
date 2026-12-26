# Changelog

## 0.8.0

- Run the self-hosted GitHub advisory worker under separate controller and reviewer accounts. The setup wizard creates private configuration and rehearses a review with offline fixtures. The administrator stages inactive launchd or systemd definitions and enables the services and webhook separately.
- Download the versioned, signed-manifest worker bundle separately from the Revkit executable. The GitHub App posts advisory Checks on exact PR revisions; the review uses the reviewer account's configured harness and billing, not the PR author's account.

## 0.7.0

- Run `revkit setup --guided` to create or reuse an OMP, Claude Code, Codex CLI or Antigravity profile without editing TOML. Review the executable, model and source context before trusting the checkout. Guided setup does not launch the reviewer or set a global default. Existing noninteractive setup is unchanged.
- First-review instructions now start with the coding CLI you already use and explain how to identify a full Claude Code model ID. Setup and `doctor` do not validate account access or guarantee the reviewer will finish.
- Known limitation: native Claude Code repository reviews can end incomplete when the harness rejects a later request, even on small changes. Claude Code 2.1.357 with `claude-haiku-4-5-20251001` returned `Prompt is too long` on the same synthetic change in both 0.6.0 and the candidate. Revkit does not retry or change the model.
- Maintainers can compare recorded attempts on pinned committed inputs with the repository’s offline evaluation script. A valid first attempt remains eligible if its session is reused only by later retries in the same revision. The script does not run a reviewer and is not an installed Revkit command.

## 0.6.0

- Run live diff and repository reviews with your existing Codex CLI and authorized account. Repository reviews stop before sending the prompt when Codex cannot confirm access to the snapshot reader. That check does not exclude other configured MCP servers. The reader can page through long lines and large evidence attachments. Offline JSONL import remains separate.
- Run live reviews with your existing Antigravity CLI and authorized account. Repository reads require explicit `--context repository`: Revkit audits reported file reads after execution but does not confine them to the export. Offline verdict and stream import remain separate from live review.
- Administrators can opt into a managed Linux Codex worker when they require a pre-dispatch MCP policy. The worker rejects missing, changed, or ineffective policy before sending the review prompt. Diff-only reviews admit no MCP servers; repository reviews admit only Revkit's snapshot reader. The policy does not sandbox approved hooks.
- Set an operator-owned default review context for OMP, Claude Code, and Codex profiles. An explicit `--context` still takes precedence.
- Keep failed-provider placeholders out of the observed model and usage fields when OMP or Claude Code did not confirm them.
- Accept the Codex CLI 0.171.0 pre-turn model metadata advisory on offline import without accepting failed turns or claiming execution.
- Record harness-reported USD usage estimates separately from token counters in local OMP and Claude Code review results and metrics. An estimate is not a bill or a subscription charge; unpriced or incomplete estimates stay unknown.

## 0.5.3

- Explain when OMP exits before returning a reviewer verdict and suggest checking sign-in and model access in the same OMP profile. The review stays incomplete (exit `3`); Revkit does not expose OMP's stderr or assume an authentication failure.

## 0.5.2

- Complete reviews that include a newly added zero-byte regular file when the reviewer explicitly marks it clean. Findings still require real source anchors.

## 0.5.1

- Complete reviews that include a content-identical regular-file rename with unchanged permissions. A clean verdict no longer needs a source-line anchor for that rename. Findings still need real source anchors, and other anchorless changes remain incomplete.

## 0.5.0

- Let reviews complete without an overall timeout by default. Set an explicit shared `--timeout-seconds` budget for unattended runs or a separate per-session `--idle-timeout-seconds` watchdog based on observed process output. Show unit progress and quiet time without claiming silence is a stall; retain cancellation, independent stage bounds and honest incomplete coverage. Legacy manual unit-review timeouts are unchanged.
- Explicitly disclose bounded diagnostic output from trusted-base checks with `review --trusted-local --run-checks --include-check-evidence --context repository`. Bind the evidence to the reviewed head and reviewer request. Keep diagnostics local by default and raw attachment contents out of portable receipts; no additional reviewer execution authority.
- Explicitly disclose bounded local operator observations with `review --context repository --observations FILE`. Preserve measured versus inferred claims, exact comparison and scenario provenance without adding reviewer execution authority. Verify portable digest commitments offline, or match the original observation file with `verify --observations FILE`.

## 0.4.0

- Let the reviewer read the committed head, not only the diff. `review --context repository` starts it in a private export of the reviewed head with read-only file tools, so a finding can rest on a file the change did not touch. This is the default for Claude Code profiles, whose restricted mode confines the tools to the export. OMP stays diff-only unless selected, because OMP does not confine its file tools.
- Leave withheld, secret-looking, linked and oversized entries out of the export, and fail with an error when the head is too large to export.
- Leave a repository review incomplete when the reviewer uses any tool on the repository other than read, search and list, or reaches outside the export without the harness refusing it. On Claude Code the reviewer submits its answer through the structured result, which is not counted as a tool call.
- Record the reviewed tree, a digest of the request and the tool-call counts in repository reviews and their receipts. Existing diff-only receipts remain verifiable; repository receipts require this version or later.
- Accept current Claude Code model IDs, which carry no date, such as `claude-sonnet-5-5`. A Claude Code profile required an ID ending in a date, which left only older models selectable. Aliases are still refused: by name where the name can only be an alias, otherwise when the model that answers is not the one selected.
- Run `revkit setup` once in a trusted checkout to save its reviewer profile in user-owned settings. Then `revkit review` compares committed HEAD with the merge base of the local remote default branch, shows the resolved range, warns about uncommitted changes, and prints anchored findings and settled-path coverage. Explicit comparison and runtime flags remain supported.
- Review larger committed comparisons automatically in up to eight bounded fresh sessions, sharing one deadline and producing one report and receipt. Keep explicit trusted-base limits; raise default request budgets and accept up to 64 KiB of requirements. Unassigned and unfinished paths remain unsettled; a partial review cannot report clean. Existing 0.3.1 reports and receipts remain verifiable.
- **Breaking for custom reviewer harnesses:** supply the exact review request on stdin, not as a positional argument, so requests larger than the operating system's argument limit can be delivered.
- Deprecate `change-summary`, `worktree-summary`, `coverage-summary`, `ci-evidence`, `pr-evidence`, `artifact-verify`, `quality-report` and `r05-evidence` in favor of focusing Revkit on committed-change review. All eight commands retain their input, output and exit-code contracts in 0.4.0. Deprecation is indicated in CLI help and the README; no runtime warnings are added to command output.

## 0.3.1

First 0.3 release intended for public distribution. The signed 0.3.0 tag is retained; its publication was stopped before registry upload or GitHub release promotion.

- Preserve annotated release tag objects in protected GitHub Actions checkouts and rehearse the verified tag checkout in CI. Update pinned GitHub Actions to supported Node.js 24 runtimes.
- Inspect retained GitHub PR status snapshots offline against independently supplied head, base and named checks; preserve pending, failed, missing, ambiguous and other non-success outcomes without inferring merge eligibility.
- Show model-admitted and unadmitted selected paths, context-only and excluded entries, and limit-specific recovery guidance in offline review plans without changing admission or receipt bindings.
- Plan manually selected file-level review units offline against the exact original comparison, retaining deletion context, full policy tier, unchanged admission limits and explicit unassigned scope; distinguish unit plans from whole-review receipts.
- Review one explicitly authorized admitted functional unit and inspect its separately saved result offline against independent exact inputs; preserve whole-review evidence, run no project checks and produce no aggregate verdict.
- Reconcile explicitly supplied local functional unit runs offline against the original committed comparison, counting each path once and retaining coverage gaps, conflicts and original findings without a whole-comparison verdict.
- Diagnose whether an explicit review-unit budget can fit the original selected scope, including repeated context, conservative payload lower bounds and individually oversized paths, without changing admission or running a reviewer.
- Configure bounded review request capacity in trusted-base policy; whole plans, explicit units and verification share the effective ceilings. Preserve default limits and report generated-artifact exclusions separately with recovery guidance.
- Add explicit Claude Code profiles for whole and individual unit reviews using existing authorized subscriptions and applicable account policy. Record the observed harness version and validate stream consistency rather than requiring a fixed version. No separate account classification or executable digest configuration is required.
- Record configured native runtime context and redacted component counts in review reports and receipts; distinguish malformed metadata, forbidden capabilities or activity, model mismatches and incomplete terminal or typed results without exposing arbitrary runtime metadata or rejected response text. Existing OMP and historical receipt formats remain readable.
- Recognize the Claude Code informational thinking-token event and one complete JSON Markdown envelope without accepting unknown events, mismatched terminal results, invalid typed verdicts, or unsettled coverage.
- Rename the Claude Code skill to `revkit` and expose a single operation-selecting entry point for local diagnostics, planning, authorized review and saved-evidence workflows; a bare invocation only displays the menu.
- Export minimized unsigned receipts for newly saved reviews; verify exact committed inputs, coverage, finding coordinates and required check evidence offline.
- Attach verified receipts to explicit local Git notes refs and verify trusted transported notes against independent PR inputs. Restamp only for proven identical comparison trees, plan, reviewer request and check evidence; retain original review provenance.
- Compare two pinned saved review rounds offline, preserving original finding IDs and severity and distinguishing exact repeats, newly reported findings, covered absence and unsettled or skipped scope without treating absence as repair.
- Record explicit human-authorized local challenge, reviewed-repair and waiver attestations against pinned snapshots; inspect stale history without changing raw findings or receipt verdicts.
- Add display-only finding groups, bounded review-round inspection, supervised pre-push skill and optional expiring diagnostic metadata.
- Add operator-owned OMP runtime profiles with explicit CLI/repository/global precedence and no implicit runtime launch; expose offline diagnostics and selected-route provenance separately from observed model identity.
- Inspect two separately initiated, exact-input saved reviews offline, with per-run provenance and coverage; do not infer family independence or produce a combined verdict.
- Validate manually supplied Claude Code JSON results, single-turn Codex JSONL and Antigravity final JSON offline against an independently pinned plan; keep inspection distinct from review execution or receipt evidence.
- Report manually supplied R05 compatibility observations by exact declared runtime tuple, separating fixtures from operator observations and showing matched-input human-adjudicated quality counts without authenticating execution, qualifying a runtime or changing a review verdict.
- Add offline aggregate committed change-size and operator-exported worktree status summaries, independent of review scope, runtime selection, review records and verdicts.
- Reconcile and compare operator-declared offline coverage counts against an independently supplied exact scope and input identity; keep missing/unavailable observations separate and produce no review verdict.
- Validate operator-declared ordinary CI build/test evidence offline against an independently supplied full commit ID; distinguish passed, failed, skipped and missing declarations without executing or authenticating checks.
- Verify standalone signed development artifacts offline against an independent full commit ID and current OpenSSH allowed-signers policy; report exact manifest, artifact, signature and policy digests without importing findings.
- Export deterministic offline ordinary development-quality summaries as JSON or Markdown, with monthly and overall build/test counts, explicit completed denominators and separate missing/skipped observations.
- Freeze standalone offline inventory, coverage, CI evidence, artifact verification and quality-report v1 result and exit contracts independently of review-record schemas; document local locked offline installation and artifact trust limitations.
- Separate published and development installation guidance, document an offline-first evidence workflow, and add command help and recovery guidance for unsupported or incomplete offline inputs without changing v1 results or exits.
- Require named JSON objects consistently in coverage scope and observation documents, matching the other standalone evidence commands.
- Prepare the signed preview distribution with a canonical Linux x86_64 archive and shared crates.io source package, independent release verification, and target-specific redistribution notices. The release manifest is separate from the standalone development-artifact v1 contract.

## 0.2.0

- **Breaking for custom reviewer harnesses:** replace model-generated source excerpts and line numbers with deterministic request-scoped diff anchors. Resolve coordinates and excerpts against pinned Git blobs, and keep paths with unknown, cross-file, or unavailable source anchors unsettled. Existing saved finding coordinates remain readable.
- Distinguish offline review request size from harness-reported token counters and show the counters in the default review output.
- Show the saved head, per-file coverage, and run reasons when listing saved findings in text mode.
- Show OMP-reported upstream HTTP error statuses without saving raw provider diagnostics; keep process timeouts distinct.
- Include per-file coverage and run reasons in saved findings JSON.
- Document the version-specific `--no-tools` isolation observations for OMP 19.1.1 and 19.2.1, including the latter's explicit extension and hook restriction. Revkit remains trusted-local, not a sandbox.
- Record default-on owner-private local review metrics with an opt-out, selectable ignored repository store, per-attempt and deduplicated explicit PR counts, bounded retention, and offline inspection/deletion.
- Keep local review accounting independent of review verdicts, with bounded lock waits, cleanup of abandoned staging files, and explicit unknown usage rather than estimated costs.

## 0.1.1

- First release through crates.io Trusted Publishing. No CLI or dependency changes since `0.1.0`.

## 0.1.0

- Add `init`, `doctor`, and an offline `plan` for pinned Git ranges and single commits. Show trusted-base rules, scope, planned checks, and single-unit admission without running a reviewer or checks.
- Add explicit trusted-local OMP review with typed per-file coverage, exact anchors, opt-in head checks, and distinct incomplete and unavailable outcomes.
- Add versioned JSON and SARIF reports plus local finding and effective-rule lookup.
- Preserve trusted rules and risk tiers across renames, withhold ambiguous protected moves, and verify base anchors against removed lines. Report unavailable-check reasons and how to open a saved run when updating `latest` fails.
