# Revkit User Guide

Start with the [README](../README.md) or the [offline HTML guide](../explainers/overview.html). Clone or download the repository, then open the guide index from disk. Both tracks and their examples work offline; the optional source links open GitHub.

- [Installation and build identity](#install-and-identify-your-build)
- [Pre-push review, the Claude Code author skill, and larger comparisons](#quickstart-pre-push-review)
- [Trust, context, runtime profiles, and offline imports](#trust-and-scope)
- [Results, portable receipts, and finding lifecycle](#results)
- [Local metrics](#local-metrics)
- [Deprecated offline evidence commands](#quickstart-offline-development-evidence)

## Install and identify your build

This guide covers **0.7.0**. You need Git, a current stable Rust toolchain for source installation, and a supported harness configured with an authorized model. Live Codex and Antigravity reviews require 0.6.0 or later; 0.5.3 supports only offline import for those harnesses.

**Registry package** (once 0.7.0 is published; use the source checkout below to try the candidate):

```sh
cargo install --locked --version '=0.7.0' revkit
revkit --version
```

**Source checkout** (including an unpublished candidate):

```sh
source_repo=/absolute/path/to/revkit
git -C "$source_repo" rev-parse HEAD
git --no-optional-locks -C "$source_repo" status --porcelain=v1
candidate="$(mktemp -d)"
cargo install --locked --path "$source_repo" --root "$candidate"
export PATH="$candidate/bin:$PATH"
```

Add `--offline` when the locked dependencies and package are already cached. The release targets Cargo source installation on macOS arm64 and Linux x86_64 and a signed Linux x86_64 archive. Consult the release record for the environments actually qualified. A source install does not publish anything; use a clean checkout for a reproducible source identity.

Confirm `revkit --version` reports the version you installed. If another installation takes precedence, select the intended executable explicitly. For a release rehearsal or reproducible record, also retain its installation source and SHA-256 (`shasum -a 256 "$(command -v revkit)"` on macOS or `sha256sum "$(command -v revkit)"` on Linux). A package version and fingerprint by themselves do not prove publisher authenticity.

0.5.0 is the first published release with optional review deadlines, trusted check diagnostics and operator observations. Intervening development revisions may support some or all of them while reporting 0.4.0; check the exact source revision and command help rather than relying only on the version string.

For signed releases, see the [project release trust record and verification instructions](https://github.com/Mathews-Tom/revkit/blob/main/docs/release-verification.md). The earlier 0.2.0 package is not covered by this signing policy.

The examples use `revkit` on `PATH`; `$REVKIT` in the reference examples means the explicitly selected executable (`REVKIT="$(command -v revkit)"`).

## Quickstart: pre-push review

On 0.7.0, use [guided setup](#guided-setup) in the Git checkout you want to review. It supports every live reviewer route without requiring you to edit TOML or install OMP for a different route. On 0.6.0, use `revkit setup` with OMP or [configure a runtime profile](#runtime-profiles) and register it with `revkit setup --profile NAME`.

Setup records the canonical checkout path and selected profile in `~/.revkit/settings.toml`, outside the checkout. It sends no source. Trust the checkout only when you authorize the selected harness and account to receive its committed source. A different checkout needs its own setup.

Review compares committed `HEAD` with the merge base of the locally known remote default branch (prefer `origin`, otherwise the sole remote). It prints the range before sending source, then anchored `file:line` findings and settled-path coverage. Uncommitted changes are not reviewed. When the remote default branch is missing, supply `--base` explicitly; Revkit never fetches it for you.

Read findings in the context of the change, address or dismiss them, and review the new commit again. A clean result only means no findings on settled review coverage; an incomplete run is never clean. See [Results](#results) for interpretation and exit codes, and [Portable receipts](#portable-receipts) for offline verification. For runtime readiness without a model request, use `revkit doctor`.

```sh
revkit plan                              # preview scope and admission without a reviewer
revkit review --base main --requirements 'Preview mode must not send.'
revkit review --commit HEAD --format json
```

`--base` pins the named ref for policy and compares its merge base with `HEAD` or `--head`. `--commit` compares a commit to its first parent (or the empty tree for a root). Full commit IDs allow replay after refs move. Git object reads are local-only. If a partial clone lacks a required object, fetch it explicitly. Use `revkit init` to create optional repository policy, then review and commit it on the trusted base.

`--trusted-local` remains available for an explicitly trusted one-off review and is required for `--run-checks`. Builds before 0.4.0 do not support `setup`; they require explicit comparison inputs and trust on every review.

When switching back to a published build that predates `setup`, use its original settings: those builds do not accept the new `[trusted_repositories]` table.

### Guided setup

Check that `revkit setup --help` offers `--guided`. Use a supported CLI and model you already use.

```sh
revkit setup --guided
revkit doctor
revkit plan --base main
revkit review --base main
```

1. Enter a new profile name, or type an existing profile name to reuse its settings.
2. For a new profile, choose OMP (`omp`), Claude Code (`claude`), Codex (`codex`) or Antigravity (`agy`). Use the displayed command on `PATH` or provide the absolute path to your CLI. Setup saves the resolved path in a new profile. If the CLI moves, create another profile with the new path.
3. Choose the model the CLI should use. OMP accepts `provider/model` or a blank line to use its configured default. For Claude Code, use `/status` in your existing Claude session to see which model is active, then look up its full ID in [Claude Code’s model configuration guide](https://code.claude.com/docs/en/model-config#available-models). Don’t enter an alias such as `sonnet` or `haiku`. The model must be available on your account. Codex and Antigravity need an exact model slug supported by the selected CLI.
4. Read the preview before typing `yes`. Anything else, or end of input, cancels without changing settings. Guided setup records the profile for this checkout and trusts it in one step, without setting a global default or changing global context. An explicit `--profile` or a review `--context` still overrides the corresponding default.

From an independent terminal, use the same commands on a committed feature branch. Adjust `main` to the intended base ref. Setup and doctor check local prerequisites, not model availability, account access, billing or quota. Neither starts the reviewer; `plan` previews the comparison without sending it. A plan or successful doctor check does not guarantee review admission.

The preview lists the default [source context](#trust-and-scope) used by `review` without `--context`. To share only the filtered patch, rules and supplied requirements, pass `--context diff` to `review`. Antigravity still requires `--context repository` on each invocation before repository reads, which are audited after execution rather than confined. Native Claude Code and Codex still refuse nested launches.

Guided setup reads one answer per line from stdin, whether that is a terminal or redirected input. Inspect the preview before confirming on first use. For existing automated callers, `revkit setup --profile NAME` remains noninteractive: it registers trust immediately and sets the global default if none exists.

### Revkit from inside Claude Code

Install Revkit and configure an approved review runtime first. Claude Code can be the author session that calls Revkit; it does not need to perform the review itself.

Install the [Revkit skill](../skills/revkit/SKILL.md) from an independently selected, trusted Revkit source checkout. For a first installation:

```sh
SOURCE_REPO=/absolute/path/to/revkit
SKILL_DIR="$HOME/.claude/skills/revkit"
mkdir -p "$HOME/.claude/skills" &&
  mkdir "$SKILL_DIR" &&
  cp "$SOURCE_REPO/skills/revkit/SKILL.md" "$SKILL_DIR/"
```

Invoke `/revkit` to view the operation menu. Select one operation, with its inputs, or ask in natural language:

| Invocation | Purpose |
|---|---|
| `/revkit doctor` | Inspect local runtime and policy readiness |
| `/revkit plan` | Inspect scope and admission without a review |
| `/revkit review` | Prepare and explicitly authorize one independent review |
| `/revkit findings RUN` | Inspect a saved review |
| `/revkit disposition` | Inspect or separately authorize a finding disposition |
| `/revkit rounds` | Compare saved review iterations |
| `/revkit receipt` | Export existing unsigned review evidence |
| `/revkit verify` | Verify a receipt offline against independently selected inputs |

After one-time setup, invoke `/revkit review` in an author session. The skill resolves the default comparison and presents its scope, route, model and destination in one confirmation. On approval it runs the pinned comparison and reports findings and coverage, without treating partial results as approval. Install the skill under `revkit` rather than keeping the former `revkit-pre-push` name alongside it.

Select an OMP profile for reviews started inside Claude Code; on 0.2.0 use explicit `--harness` and `--model`. Native Claude Code reviews work from an independent terminal, but the adapter refuses active Claude Code author sessions; no supported nested native route has been qualified and no automatic fallback is performed. A fresh reviewer is distinct from the author session; this does not prove model-family independence. In employer-owned repositories, use only approved software, accounts and source disclosure.

### Review larger comparisons

`plan` exits 0 when it produces a plan; it does not run a reviewer. The JSON `capacity.units` list assigns selected paths to one or more bounded requests; `capacity.unassigned_selected_paths` lists those that do not fit. `review_readiness` separates these counts from context-only and excluded entries. Review tries one request first, then up to eight deterministic file-level units. Each fresh session receives its assigned annotated patches, applicable rules, requirements (up to 64 KiB) and the context-only patches. In repository context, every session reads the same exported committed head. Requests are sent on stdin rather than as process arguments.

| Admission reason | Meaning |
|---|---|
| `file_limit` | Selected and context-only entries together exceed the configured file ceiling (default 25). |
| `changed_line_limit` | A request exceeds the configured changed-line ceiling (default 3,500), including context-only changes. |
| `prompt_byte_limit` | A request exceeds the configured byte ceiling (default 160 KiB), including annotation overhead, rules and requirements. |
| `classification_limit` | At least one changed entry could not be classified within the bounded inspection limit. |
| `single_path_limit` | At least one selected path does not fit in a request by itself. |
| `unit_budget` | The eight-request budget was exhausted. |
| `requirements_byte_limit` | The requirements and fixed review contract alone exceed the configured byte ceiling. |

Size fields can be `null` (not computed) when admission stops early. This is not a token budget. Do not trim legitimate requirements, rules or paths to manufacture admission.

Override the per-request limits in `.revkit/config.toml` on the independently trusted base without changing scope or requirements. The published 0.2.0 package rejects the `[limits]` section; 0.3.1 retains its original limits.

Upgrading from 0.3.1? Its `init` template wrote the old 1,500-line and 49,152-byte limits as explicit values. Automatic review continues to respect them. If those are only scaffolded defaults rather than intentional overrides, remove the old values on the trusted base to adopt the new defaults.

```toml
[limits]
max_files = 50            # 1–50; default 25
max_changed_lines = 5000  # 1–5000; default 3500
max_prompt_bytes = 262144 # 1–262144 (256 KiB); default 163840
```

Changes in the reviewed head or worktree do not take effect. The byte ceiling is not a model context, time or cost guarantee.

Starting with published 0.5.0, reviews have no overall wall-clock timeout by default. For unattended runs, pass `--timeout-seconds 1800` (or your chosen positive number of seconds); all reviewer sessions share that one deadline. A separate opt-in `--idle-timeout-seconds 300` stops an individual reviewer subprocess after that many seconds without stdout or stderr output; it resets on observed output, not on inferred model reasoning. Silence can be normal, and output does not prove productive investigation. Revkit reports unit starts and elapsed/quiet time on stderr on a best-effort basis without relaying reviewer text. Cancel a review with Ctrl-C. Checks, tree export and native version probes retain independent bounds. Published 0.4.0 uses a 120-second default review deadline with a 900-second maximum.

If one unit is incomplete or unavailable, later units are not launched. Paths that don't fit or weren't settled remain in the full coverage denominator; anchored partial findings are retained, but the report cannot be clean. The CLI saves one report for the comparison; `receipt export` produces one receipt. Manual unit commands retain the 0.3.1 admission and binding contract for existing evidence (including the 120 KiB maximum and legacy unit-review timeout); `doctor` flags a configured byte limit above that ceiling.

A content-identical regular-file rename with unchanged permissions can settle cleanly after a complete reviewer verdict, even when the diff has no selectable source lines. Revkit still reviews the rename under both paths' applicable rules and the selected context. A rename does not create a finding anchor; an unsupported finding remains an unsettled lead. Mode-only changes and renames that also change permissions still require selectable source lines.

Retain the original plan and its full comparison IDs. To inspect existing logical commits without changing the checkout:

```sh
git log --first-parent --oneline "$BASE..$HEAD_SHA"
# For a separately selected full commit ID whose first parent is independently trusted:
"$REVKIT" plan --commit "$COMMIT_SHA" --requirements "$REQUIREMENTS"
```

`--commit` pins a different comparison and uses its first parent as the policy base; independently confirm that policy and the applicable requirements for each commit. Reviewing individual commits does not settle the original comparison, even if every individual plan admits. Keep its uncovered scope visible.

### Plan an explicit unit of the original comparison

The legacy `unit-plan` measures one manually selected set of eligible files using the 0.3.1 budgets and input binding. It never runs a reviewer or checks and needs no runtime setup. Use the same independently selected base, head and requirements; the automatic whole-plan binding is distinct:

```sh
"$REVKIT" plan --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" --format json
"$REVKIT" unit-plan --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" \
  --path src/display.rs --path tests/display.rs --format json
```

Choose literal paths from the original plan's `unit` list; repeat `--path` for each. The full inventory is classified first, including exclusions and both sides of renames. If the original admission reasons contain `classification_limit`, neither `unit-plan` nor `unit-coverage` can use that comparison, even for listed paths. Unlike file, line and prompt limits, incomplete classification cannot be recovered by selecting a smaller unit. Unknown, duplicate, excluded and context-only paths are invalid selections. Every original context-only entry is retained automatically, and the original trusted policy, full comparison tier and inherited checks remain unchanged; checks are not runnable by a unit. Units use the same request limits; a particularly large file or retained context can still make a unit too large.

The JSON kind `review_unit_plan` identifies an offline artifact, not an ordinary plan or receipt. It includes the original `full_input_binding`, `full_admission` and `full_selected_paths`, a selection-specific `unit_sha256`, and `unit` / `unassigned_selected_paths`. The `review_readiness` counts are for the assigned unit; context-only and excluded entries describe the original comparison. Exit 0 means a plan was produced, even when refused; `review_performed` is always false and `reviewed_paths` is zero.

Retain the original comparison and each separate unit plan. Even a union of admitted units covering all selected paths is only planning reachability; it does not establish review completion, cross-file coverage, or merge eligibility.

For automatic review planning, `plan ... --capacity-units 3` optionally diagnoses whether the original selected scope is structurally impossible to fit within three requests at the current whole-review budgets. The `review_capacity` JSON object or text section reports per-path changed lines, conservative request-payload byte lower bounds and repeated context. `not_ruled_out` does not prove exact admission: rules, requirements, metadata, exact anchors and grouping add cost. The actual `capacity.units` list shows exact automatic admission; the diagnostic does not change it, run checks or reviewers, or establish coverage. Legacy `unit-plan` retains its earlier limits.

### Review and inspect one explicit unit

For one independently authorized ordinary functional review in a trusted checkout, copy the admitted unit's `unit_sha256` from the plan. Select an explicit OMP executable and exact provider/model, or an explicitly named configured profile with a concrete model. Supply the same comparison, requirements and paths:

```sh
"$REVKIT" unit-review --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" \
  --path src/display.rs --path tests/display.rs --unit-sha256 "$UNIT_SHA" \
  --trusted-local --profile "$PROFILE" --format json
"$REVKIT" unit-result --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" \
  --path src/display.rs --path tests/display.rs --run "$UNIT_RUN_ID" --format json
```

Review checks the approved digest before starting the selected runtime. It makes one attempt, runs no project checks, and saves a separate private `unit-run-…` record under the worktree's Git directory. Run units one at a time per worktree; writers are serialized to retain capacity for the result. Inspection of already saved results is offline and does not wait for an in-flight writer. It verifies correspondence to the independently selected inputs and recorded finding anchors, not producer authenticity or finding correctness. Exit codes: 0 settled without findings; 2 settled with findings; 3 incomplete; 6 unavailable; 4 stale on inspection; 1 invalid/refused. An incomplete attempt can contain valid partial findings; an unavailable attempt has no reviewer findings or leads. No automatic splitting, retry, whole-run latest update or receipt is supported.

### Reconcile saved unit coverage

Supply the independently selected original comparison and requirements, and repeat `--run` for the explicit local unit run IDs (up to 100 distinct IDs):

```sh
"$REVKIT" unit-coverage --base "$BASE" --head "$HEAD_SHA" \
  --requirements "$REQUIREMENTS" --run "$RUN_A" --run "$RUN_B" --format json
```

The `review_unit_coverage` report counts each selected path once. Compatible overlapping settlements count once; different settled finding sets, or additional anchored findings from an incomplete overlapping run, remain conflicting rather than being silently suppressed. A settled row can coexist with an incomplete observation that does not contradict it. Current incomplete and unavailable attempts remain visible. Stale, unreadable, or invalid records have separate diagnostics and confer no path coverage. The report retains each current original result, including findings, leads and runtime provenance; keep this output private.

Exit 0 means the diagnostic was produced, not that coverage is complete or that the comparison is approved; exit 1 means the request or independently reconstructed comparison is invalid. An empty eligible scope has no settlement percentage; 100% is reserved for a fully settled nonempty scope. Even 100% settlement is not authenticated execution, cross-file correctness, check evidence or a whole-comparison verdict. The command starts no runtime, runs no checks, and does not issue a receipt or change saved review results.

## Trust and scope

`--trusted-local` is for trusted checkouts only. This is **not a sandbox**. Revkit starts a fresh session of the selected runtime rather than resuming the author session. In diff mode, the OMP adapter passes `--no-tools`; an observed tool attempt makes the review incomplete. In repository mode OMP can use file tools, and Revkit can reject out-of-export activity only after it is reported. Valid anchored partial findings may still be saved and displayed. Detection does not prevent execution or side effects.

OMP's diff-mode tool restrictions depend on the installed version. OMP 19.1.1 started configured MCP connectors and could advertise tools despite `--no-tools`. With OMP 19.2.1, offline tests using the Opus review route and synthetic connector configurations observed zero advertised tools and no native or project MCP connector startup under Revkit's launch flags. OMP 19.2.1 also rejects combining `--no-tools` with explicit extensions or hooks. Do not weaken diff-mode restrictions to load instrumentation. These observations are version-specific, not a confinement guarantee or qualification of every connector, provider, or profile.

Set `--harness /path/to/omp` or `--model provider/model` to select OMP explicitly, or select a registered runtime profile. Revkit does not sign in, check billing, or try another model. Review sends the filtered patch, effective rules, and supplied requirements; only supply and review material you authorize that harness and model to receive. A local timeout is not a provider usage cap.

### Repository context

A diff shows what changed, not what the change affects. With repository context the reviewer can read a private temporary export of the committed head, so it can check callers, readers of a changed value and related tests. Available tools depend on the adapter. The export is removed when the review ends.

Repository context requires 0.4.0 or later. Use `--context diff` to restrict the input to the annotated diff without file tools.

```sh
revkit review --base "$BASE" --head "$HEAD_SHA" --trusted-local --profile claude
revkit review --base "$BASE" --head "$HEAD_SHA" --trusted-local --harness omp --context repository
revkit review --base "$BASE" --head "$HEAD_SHA" --trusted-local --profile claude --context diff
```

| Runtime | Default `--context` | File access and review checks |
|---|---|---|
| Claude Code profile | `repository` | Claude Code's restricted mode confines the file tools to the working directory. Revkit also checks every reported call. A read the harness refused is counted; any other call outside the export, and any tool on the repository other than read, search and list, leaves the review incomplete. The reviewer submits its answer through Claude Code's structured result, which is not a file tool; the review settles only when that submission equals the terminal result, and reviewer prose is ignored. |
| OMP | `diff` | Nothing confines OMP's file tools: they can read any path your account can and fetch URLs. Revkit checks every reported call and marks the review incomplete when one left the export, but only after the fact. It accepts plain relative paths and globs, or absolute ones under the export, with a line selector; any other spelling (`..`, `~`, quotes, a web address) counts as outside. Select `--context repository` on OMP for changes whose content you trust. |
| Codex CLI (0.6.0) | `repository` | Revkit's read-only tool serves files from the export and supplied evidence attachments, up to 32 KiB per call with byte-offset pagination. Revkit checks access to its reader before sending a repository review prompt and refuses recorded tool failures. This does not exclude other configured MCP servers or confine startup hooks. |
| Antigravity (0.6.0) | `diff` | Repository reads require explicit `--context repository`. Revkit checks the paths and outcomes of reported `read_file` calls, but Antigravity's file tools are not confined to the export. An outside read can send bytes to the model before Revkit returns an incomplete review. |

With repository context the reviewer can read any exported file, so its contents can reach the model provider. Revkit withholds paths denied by trusted policy and matches specific secret filenames and suffixes, including `.env`, `*.pem`, and `*.key`. It does not scan file contents for secrets or recognize every private key filename. Check the export before enabling repository context and add deny globs for other sensitive paths to the trusted-base policy.

```sh
revkit plan --base "$BASE" --head "$HEAD_SHA" --context repository
```

The preview builds the same filtered temporary export locally, lists its tree ID and included paths, and counts omissions. It does not run checks, start a reviewer, or grant approval. With `--format json`, `repository_context_preview` lists paths without file contents; the rest of the plan still includes applicable trusted rule text. Omit `--context` or pass `--context diff` to skip the export, even with a profile that defaults to repository context. The preview describes the export, not what the harness can access outside it.

The export also leaves out symbolic links and submodules, files over 1 MiB, and names the filesystem cannot keep apart. It leaves out files whose content matches a withheld file and files renamed from a withheld path. When what remains is over 20,000 files or 64 MiB, the review fails with an error rather than exporting part of it; review that change with `--context diff`.

The same admission limits apply in both modes, and a finding still anchors to a changed line. Repository-context reviews additionally record the reviewed tree, request digest, export counts and tool activity in their report and receipt. Manual `unit-review` sessions stay diff-only; automatic multi-unit `review` uses the selected context for every session. Receipts produced by 0.3.1 remain verifiable in 0.4.0; new automatic multi-unit and repository-context receipts require 0.4.0 or later.

### Runtime profiles

Select a globally registered profile in `~/.revkit/settings.toml`. The OMP examples are:

```toml
[runtime]
default = "local"

[profiles.local]
adapter = "omp"
executable = "omp"
use_default_model = true

[profiles.explicit]
adapter = "omp"
executable = "/absolute/path/to/omp"
model = "provider/model"
```

Supply exactly one of `model` or `use_default_model = true`. Profile executable paths must be absolute or a single name on `PATH`. Global settings and their parent directory cannot be group/world writable. In `<repo>/.revkit/settings.toml`, select only a profile registered globally:

```toml
[runtime]
profile = "explicit"
```

After trusting a checkout once, select any globally registered profile by name. Pin the comparison and context to keep those inputs fixed when switching. `plan` previews committed scope and request admission; add `--context repository` to preview the local export. The `review` command below selects diff context. Select repository context only after approving access to the committed export for the chosen profile. Run native Claude Code and Codex from an independent terminal.

```sh
revkit setup --profile local
PROFILE=claude                    # choose local, claude, codex or agy
revkit doctor --profile "$PROFILE"
revkit plan   --base "$BASE" --head "$HEAD_SHA" --profile "$PROFILE"
revkit review --base "$BASE" --head "$HEAD_SHA" --context diff --profile "$PROFILE"
```

**Starting in 0.6.0:** Set `context = "diff"` (or `"repository"`) next to `default` under `[runtime]` in `~/.revkit/settings.toml` to hold your default context fixed across OMP, Claude Code and Codex profiles. An explicit `--context` takes precedence. Without either setting, OMP defaults to diff; Claude Code and Codex default to repository. Antigravity requires `--context repository` on each invocation to enable repository reads. Checkout settings cannot select the context. Manual `unit-review` remains diff-only. Builds without this setting reject the new key; remove it from the settings used by those builds.

Precedence is `--profile NAME` or explicit `--harness`/`--model`, then the checkout profile registered by `setup`, then repository profile, then global default. Setup stores checkout registrations in the global file's `[trusted_repositories]` table, which cannot be supplied by the repository. A checkout profile can affect legacy or explicit review routing only when there is no registered profile; it cannot supply a new executable, adapter or model or grant itself trust. Invalid settings and unknown names fail closed. Without setup or explicit `--trusted-local`, review refuses before starting a harness. With no selected route, `plan` remains available and `doctor`/`review` report unavailable (exit 6). Review reports distinguish selected profile/model/routing source from observed model/provider. Runtime diagnostics are local configuration observations, not live qualification or confinement evidence.

Inspect two independently initiated saved reviews of identical pinned inputs using `revkit panel --first RUN_1 --second RUN_2 --requirements "$REQUIREMENTS" --format json`. This command runs nothing, preserves the two individual verdicts, compares coverage, and displays selected/observed identities and usage separately. It produces no combined verdict and does not establish model-family independence.

#### Experimental native Claude Code profile

Revkit supports an explicit Claude Code profile with a native model ID and executable. In a disposable loopback test, Revkit switched between OMP 19.6.0 and independent Claude Code 2.1.346 on the same pinned comparison. The installed Claude CLI version is not an allowlist: Revkit validates the stream and execution contract. The test does not establish production account compatibility, entitlement or billing.

```toml
[profiles.claude]
adapter = "claude_code"
executable = "claude"
model = "claude-sonnet-5-5"
```

The model is an example native ID, not an entitlement claim. Select a model authorized for your account. A native profile takes a full model ID, such as `claude-sonnet-5-5` or `claude-haiku-4-5-20251001`, not an alias. A name that can only be an alias, such as `sonnet` or `claude-sonnet-latest`, is refused before a reviewer starts. A versioned alias such as `claude-haiku-4-5` is spelled like a full ID, so Revkit cannot refuse it beforehand: Claude Code resolves it, the model that answers is not the one selected, and the review is incomplete. Select the ID the report shows as the observed model. Published 0.3.1 accepts only IDs that end in a date. From a separate terminal, register this profile using `revkit setup --profile claude`, or select it explicitly on `doctor`, `plan`, and `review`. Unit reviews still require exact inputs and `--trusted-local`. The native adapter observes the installed CLI version before review, checks that the initialization stream reports the same version, and records the locally observed version in the review result. `doctor` checks local configuration and executable availability, not account or version qualification.

Native execution refuses detected machine-managed settings and active Claude Code author sessions rather than attempting to override them. This does not establish that all enterprise or account policies are detected. If the author is currently inside Claude Code, the explicitly selected OMP route remains available for in-session review; no automatic fallback is performed. No supported native nested route has been qualified. No bypass is offered.

The same profile serves personal and organization subscription users, subject to their existing account policies. The adapter uses Claude Code's documented restricted mode with execution tools disabled; it does not suppress managed settings, hooks, telemetry, session logging or system instructions. No separate account classification or executable digest setting is required.

Plans label the selected native runtime context as `configured`. Reports and receipts retain that label and, when observed, counts of agents, plugins, skills and slash commands. These inventories describe available components, not proof of their execution, identity, authorization or isolation. Raw component names and paths are not retained. The native route remains unqualified for production account use; see the vendor's [managed settings](https://code.claude.com/docs/en/managed-settings) and [CLI reference](https://code.claude.com/docs/en/cli-reference).

Malformed initialization metadata, advertised tools, MCP servers or additional directories, observed tool or subagent activity, policy refusals, model mismatch, unsuccessful exit and malformed or incomplete streams leave coverage unsettled. Revkit does not retry, change runtime automatically or override policy. A clean result means no findings on settled coverage, not a security or independence attestation. Revkit retains token counts when available; local checks do not establish provider billing or entitlement.

The native stream accepts Claude Code's validated informational thinking-token event without treating it as a verdict or adding it to reported usage. Native Claude Code also accepts a single complete Markdown fence around a JSON object (matching three backticks or tildes, with no language tag or the exact `json` tag, and no surrounding prose). Settlement still requires the original assistant and terminal texts to match before envelope removal, as well as all typed schema, anchor, coverage and isolation checks. Incomplete fences, multiple documents, prose and invalid JSON are rejected. Diagnostics do not record rejected response text or parser errors. Other runtime adapters retain their existing JSON response contract.

The three paragraphs above describe `--context diff`. With repository context, the read, search and list tools are advertised and used, and the Markdown fence rule does not apply: the answer is the structured result described under [Repository context](#repository-context).

Repository reviews can still end incomplete after successful tool activity. In a signed-in synthetic comparison, Claude Code 2.1.357 with `claude-haiku-4-5-20251001` returned `Prompt is too long` after reading files on both 0.6.0 and the 0.7.0 candidate. Neither run settled coverage. This is an observed failure, not a measured model limit or a compatibility claim about other configurations.

#### Standalone Codex and Antigravity profiles

These live profiles require Revkit 0.6.0 or later. Use your existing CLI installation and an account authorized to receive the review inputs. Select an executable and startup configuration you trust, and specify a native model selector rather than `auto`, `default` or `latest`. No managed worker is required.

```toml
[profiles.codex]
adapter = "codex"
executable = "codex"
model = "gpt-6.2-sol"

[profiles.agy]
adapter = "antigravity"
executable = "agy"
model = "gemini-4-neon-medium"
```

Each launch starts a new noninteractive session in a private working directory outside the reviewed checkout. If `TMPDIR` would put that directory inside the checkout, Revkit refuses the launch. Neither adapter resumes a previous conversation. In repository context, the committed export is data the reviewer can read, not the launch directory. Operator-approved global settings, hooks and instructions are part of the selected harness's startup; Revkit does not suppress them or attest to their behavior. An active Codex author session is refused instead of resumed or bypassed.

Native CLI loopback tests covered Codex `0.177.4` with `gpt-5.5` and `gpt-6.2-sol`, and Antigravity `1.5.30` with `gemini-4-neon-medium`. Separate signed-in repository smokes completed on those CLI versions with `gpt-6.2-sol` and `gemini-4-neon-medium`, respectively. The test Codex account did not provide `gpt-5.5`; a configured selector does not establish model access or identify the model that answered. These checks do not establish compatibility with other account, model, or startup configurations.

Code-mode-only Codex models can call Revkit's committed-snapshot reader directly through MCP. Revkit disables the JavaScript host even when the model still sees `functions.exec`; an attempted execution leaves the review incomplete. A native hook that rejects a read result also leaves coverage unsettled. Antigravity repository context supports direct file reads, not repository search or directory listing.

Before a Codex repository review, Revkit checks that Codex can start the snapshot bridge and see both required tools. If the bridge is disabled, fails to start, or cannot be confirmed by the installed CLI, Revkit leaves the review incomplete without dispatching the prompt or falling back to diff mode. The ordinary profile does not exclude unrelated configured MCP servers.

A successful process exit alone does not settle a review. Revkit checks the fresh turn's events and typed verdicts and leaves coverage unsettled when it sees a failed execution or a denied, unrecognized or out-of-scope action. The configured selector is shown separately from an independently observed model. When the stream does not supply observed identity, token counts or USD estimates, those values remain unknown.

#### Managed Codex review worker

This optional configuration is for administrators who require a verified MCP policy before dispatch. For ordinary local review, use the profile above. To enforce the managed policy, use a dedicated Linux worker and a non-root review account. Install Revkit 0.6.0 at a stable path (for example, `/usr/local/bin/revkit`) and install the official Codex CLI. No Codex version is pinned; the installed CLI must report effective managed requirements and MCP status through its app server. Use the review account's native Codex sign-in and an authorized model. Do not copy another account's credentials or run reviews with `sudo`.

As the worker administrator:

1. Create `/run/revkit-codex` owned by the review user with mode `0700`, under root-owned `/run`. For example, with `REVIEW_USER` set: `sudo install -d -m 0700 -o "$REVIEW_USER" /run/revkit-codex`. Recreate it at boot; `/run` is normally temporary.
2. Generate the required fragment with `/usr/local/bin/revkit codex-worker-policy > revkit-codex-requirements.toml`. Merge it into Codex's `/etc/codex/requirements.toml`. Keep the generated MCP allowlist exact; it admits only Revkit's snapshot reader. Use root ownership and mode `0644` on the file and root ownership and mode `0755` on `/etc/codex`. Use real paths, not symlinks. Do not replace other organizational requirements.
3. Put approved hooks in Codex's managed `[hooks]` configuration and keep their files administrator-controlled. The fragment leaves hooks enabled, restricts execution to managed hooks, and disables plugins and apps. Personal hooks do not carry over automatically. Preserve native sign-in and account requirements.
4. After reviewing the merged file, run `sha256sum /etc/codex/requirements.toml` and give the review user the digest. After any policy change, review and approve the new digest. After moving Revkit, regenerate the fragment before approving it.

In the review user's `~/.revkit/settings.toml`, register this global profile, replacing the paths, model and digest as appropriate:

```toml
[profiles.codex_worker]
adapter = "codex"
executable = "/usr/local/bin/codex"
model = "gpt-6.2-sol"
codex_worker_policy_sha256 = "<approved lowercase sha256>"
```

From an independent terminal on the worker, in the checkout:

```sh
export TMPDIR=/run/revkit-codex
revkit doctor --profile codex_worker
revkit setup --profile codex_worker
revkit review --profile codex_worker --context repository --base "$BASE" --head "$HEAD_SHA"
```

Use `--context diff` for a review with no MCP servers. Repository mode admits only the snapshot bridge's `verify_scope` and `read_file`. `doctor` checks the local policy without starting Codex; review rechecks it, then verifies effective requirements and the MCP catalog without sending a review prompt. Missing or changed policy, mismatched requirements, or unexpected MCP servers leave a review incomplete without fallback. Do not remove the digest setting to work around a refusal: that selects the unmanaged route.

The boundary depends on the trusted worker administrator and installed Codex. It is not OS confinement and does not constrain what approved hooks can do. Revkit still audits the actual turn, including non-MCP tools. Qualification used an isolated loopback provider; it does not establish compatibility with a particular signed-in account, model entitlement, or organizational policy.

### Offline native result inspection

Keep the JSON plan for the exact committed inputs you intend to inspect. For a separately obtained defensive review export, select the recorded plan, the local artifact, and the same pinned commits and requirements:

```sh
revkit plan --base "$BASE" --head "$HEAD_SHA" --requirements "$REQUIREMENTS" --format json > plan.json
revkit inspect-result --adapter claude-code --base "$BASE" --head "$HEAD_SHA" \
  --requirements "$REQUIREMENTS" --plan-file plan.json --result-file result.json --format json
```

Supported read-only input formats:

| Adapter selector | Local input |
|---|---|
| `claude-code` | Claude Code JSON result object declaring success, with final result text containing plain JSON or one complete JSON fence as described above |
| `codex` | JSONL export with one started and completed turn and one completed assistant message. Starting in 0.6.0, accepts the exact pre-turn model-metadata advisory observed in Codex CLI 0.171.0; other errors, unsupported items, and failed or truncated turns are refused. |
| `antigravity` | A manually exported final typed JSON document. Starting in 0.6.0, also accepts `--output-format stream-json` from one fresh Antigravity turn with no observed tool calls. The stream must end in one successful result with the same text as the assistant deltas. Tool attempts, including refusals, and failed, truncated or mixed-conversation streams are refused. |

The final document must match Revkit's typed verdict schema. The inspector compares the supplied plan binding to the independently reconstructed plan, validates paths and anchors against pinned Git objects, and outputs a result SHA-256 and validation observations. `validation_complete` means the submitted data satisfies the local structural and coverage checks, not that any harness ran, received those inputs, or verified a defect. Exit 0 means inspection succeeded (including finding-bearing exports); exit 3 means incomplete structural or coverage validation; exit 1 means invalid input or unsupported export. No reviewer, configured check, metrics write, saved review, receipt, or panel lane is created. Inputs are bounded regular files; raw transcripts and session IDs are not copied into the result. These are offline format contracts tested with fixtures, not live runtime qualification.

Offline import checks the supplied artifact, not the original process. For example, the Codex CLI can report a tool refusal on stderr without including it in saved JSONL. Use `review --profile NAME` for the live adapter and its execution checks; importing a verdict is not a substitute.

### Review scope, rules and checks

Use `[scope] deny`, `exclude`, `generated`, and `include` arrays of repository-relative globs in `.revkit/config.toml`. Include overrides generated exclusions, not deny or explicit exclusion. `.revkit/policy.toml` can supply additional `deny` globs. Common secret paths are withheld. Symlinks, gitlinks, binary and unsupported files are not reviewed. Deletions supply context, not file verdicts. Automatic review can dispatch admitted paths in bounded units; unassigned paths remain unsettled.

For checked-in generated output such as a roadmap HTML page, declare its exact path or narrow glob on the trusted base; keep generator source and inputs in review scope. Do not classify a file as generated from its size, extension or claims in the reviewed change.

```toml
[scope]
generated = ["docs/roadmap.html"]
```

All supported builds list generated exclusions in the file inventory; 0.3.1 also lists them in `review_readiness.generated_excluded_paths`. A generated exclusion is not a clean verdict. Independently regenerate and compare the output, for example through a project CI check. Use `include` to review a known generated output when its contents need model inspection. Changing trusted policy applies to future independently selected comparisons, not to a previously retained plan.

Both sides of a detected rename contribute scope, rules, and tier. If Git cannot pair a protected deletion with a destination, unmatched additions are withheld and exact-head checks are refused.

Define Markdown rules in `.revkit/rules/` using `---` frontmatter with a unique `id`, optional `lens`, and optional `paths` and `replaces` string lists. Revkit also applies the trusted `## Code Review Rules` section of `AGENTS.md` and applicable built-in rules. A matching rule suppresses only the matching rules it names directly in `replaces`.

Optional `[checks]` entries map names to shell commands. `plan` shows their identities without running them. Add `--run-checks` to authorize trusted-base commands to execute **head code** in disposable copies of exact committed files. The check tree has no Git metadata and no inherited credentials in its command environment. Snapshots with protected files, links, unsupported entries, or paths that alias on the scratch filesystem are refused rather than run on altered inputs. The check deadline includes snapshot preparation. This is not confinement; authorize checks only for trusted code.

Checks are local by default: the reviewer does not receive their output. Starting with published 0.5.0, explicitly disclose diagnostics to a read-only repository reviewer with `revkit review --trusted-local --run-checks --include-check-evidence --context repository`. This runs the same trusted-base commands once, then supplies an additional read-only JSON evidence file containing the pinned head, outcomes, exit codes, output digests and bounded diagnostic tails (up to 4 KiB per stream, 16 KiB of captured bytes across at most 64 checks; the attachment itself is capped at 512 KiB). Omitted prefix bytes and lossy UTF-8 conversion are recorded. Unavailable captures keep their status and reason; they cannot be treated as successful checks. No new reviewer tool or command authority is granted.

Only use the disclosure flag when you trust the commands and their output to reach the configured model and remain in the local JSON report. `--format json` also emits these diagnostic tails to stdout; keep that output out of unintended logs or shared artifacts. Check output may contain sensitive data even when commands use disposable files and a cleared process environment; this is not a redaction or confinement boundary. Ordinary `--run-checks` retains the previous digest-only behaviour. If no reviewer request is made, no attachment is shared.

### Operator observations

Starting with published 0.5.0, use `revkit review --context repository --observations /path/to/observations.json` to explicitly share previously collected application observations with the same read-only reviewer. Obtain the exact comparison IDs from `revkit plan`. The following is the input shape (replace commit IDs with the reported IDs; use `null` for an empty-tree base):

```json
{
  "kind": "operator_observations",
  "schema_version": 1,
  "base": "<full comparison base commit>",
  "head": "<full reviewed head commit>",
  "observations": [
    {
      "side": "head",
      "kind": "measured",
      "environment": "Chromium 1.61, viewport 320 × 800",
      "fixture": "Synthetic account, three existing records",
      "scenario": "Open the overflow menu on the listing page",
      "claim": "The menu button is clipped and cannot be clicked.",
      "limitations": "Only this viewport and fixture were measured."
    }
  ]
}
```

Use `base` or `head` for `side`, and `measured` or `inferred` for `kind`. Supply 1–64 observations, each with five nonblank text fields (up to 4096 UTF-8 bytes per field). The entire regular local JSON file is capped at 64 KiB; unknown fields and mismatched comparison IDs are refused before review or checks. A comparison without a planned repository reviewer request is also refused. Keep the file outside committed source if it must not be disclosed through an ordinary repository export. Relative paths are resolved from the caller's working directory even with `--repo`.

This does not run the application, resolve embedded paths, access URLs, grant reviewer command execution or replace requirements. Explicitly check the file for sensitive data before disclosing it. Revkit copies the exact bytes once into the disposable repository export, separately from source and check evidence, and binds every dispatched request to the attachment. The operator supplies the provenance; Revkit does not authenticate it or prove the measurements.

## Results

`plan` measures the bytes in Revkit’s review request before OMP adds its own context. This is not a model token budget. Review displays harness-reported token counters in the default text output and in its JSON `usage` object. Keep the reported field names (including `cacheRead` and `cacheWrite` when present); do not sum an existing `totalTokens` counter with its components. Missing counters are unknown, not zero. In an automatic multi-unit review, a report-level counter is summed only when every attempted unit reported it; per-unit counters remain visible in `unit_runs`. These counters do not establish billed usage or subscription quota consumption, and comparing different changes does not isolate harness overhead.

**USD token-price estimates (0.6.0 and later):** Live OMP and Claude Code reviews can show a harness-supplied token-price estimate in USD. It is **not billed cost** and does not measure subscription quota use. In JSON, `review`, `findings`, and `unit-review` expose the optional `estimated_cost_usd` field. Automatic reviews can retain estimates for individual sessions in `unit_runs` even when no whole-review total is available. A missing estimate is unknown, not zero. OMP advisor events lack prices, so advisor activity leaves that estimate unknown. Revkit also omits a Claude Code estimate when the CLI reports an unknown pricing basis for any model.

Use `--format json` for versioned structured output, or `--format sarif` with `review` or `findings`. Saved reports are local to the worktree's Git directory. `findings [ID]` and `rules explain PATH` read the latest report or `--run ID` without a reviewer. Base-side anchors must point to removed lines and are not exported as current-head inline locations. Unanchored leads remain local.

The 0.2 reviewer protocol annotates selectable diff lines with request-scoped identifiers such as `a12`. Each returned finding supplies `anchor_id`, `severity`, and `note`; Revkit resolves its path, revision, blob, line, and excerpt from pinned source. Added and context lines resolve on the head; removed lines resolve on the base. Deleted-file context has no selectable identifiers. Unknown or cross-file identifiers leave the assigned path unsettled, not clean. A newly added zero-byte regular file or a content-identical regular-file rename with unchanged permissions can settle with an explicit clean verdict; neither provides a finding anchor. Other assigned files with no selectable source anchor, such as mode-only changes, remain unsettled. An anchored finding is not proof of the underlying defect. Custom reviewer harnesses must migrate to this response contract; saved report coordinates remain unchanged (`claimed_line` is null for new findings).

`revkit findings --run ID` shows the saved head, per-file coverage, and reasons alongside anchored findings. JSON output includes the saved `coverage` map and `reasons` array, even when filtering by finding ID. The 0.1.0 and 0.1.1 builds omit coverage and reasons from this lookup. A successful lookup does not mean the saved review completed; check its status. The lookup does not run the model or checks.

Revkit reports a numeric upstream HTTP error status when OMP supplies one on the failed assistant response. It does not copy OMP's raw error message. A process deadline is reported as a timeout, not an inferred provider error. Starting in 0.6.0, failed runs omit synthetic model identities and zero placeholders that do not establish model usage.

### Portable receipts

Export the latest saved review, or pass `--run ID` to select a particular run. Export always writes JSON, not the full local report:

```sh
receipt_dir="$(mktemp -d "${TMPDIR:-/tmp}/revkit-receipts.XXXXXX")"
RECEIPT="$receipt_dir/review.json"
revkit receipt export > "$RECEIPT"
revkit verify --base main --head HEAD \
  --requirements 'Preview mode must not send.' \
  --receipt "$RECEIPT" --format json
```

Use the same intended comparison and requirements as the review. The verifier resolves those inputs independently and rebuilds the committed scope, rule selection, review request and required check identities. It does not run a reviewer or any check, fetch missing objects, or obtain provider credentials. Old saved reviews without input bindings cannot be exported.

With `--repo`, a relative `--receipt` path is resolved from the caller's original working directory, not from the target checkout.

Receipts contain paths, pinned revisions, digests, severity and disposition, but omit raw requirements, prompts, excerpts, finding notes and check output. Inspect those metadata before sharing. A current receipt is **unsigned consistency evidence**, not proof of producer identity or execution. Obtain receipts through a trusted channel; never accept an arbitrary PR author's receipt as independent approval.

For an explicitly disclosed check-evidence review, receipts additionally carry the attachment filename, exact reviewed head, byte/count metadata and SHA-256 commitment. Verification reconstructs the sent request naming that commitment and checks its binding to the recorded review units; it does not recover the omitted diagnostic content or authenticate execution. The local report retains the bounded diagnostic content so its attachment digest can be checked before receipt export. The first published release supporting this extension is 0.5.0; development builds containing check-evidence support also verify it.

Observation-bearing receipts contain only the attachment identity, base/head, count, size and digest, not the original observation text. Offline `verify` reports `observation_content: commitment_only`. Supply `--observations /path/to/observations.json` to additionally validate the original file and match its exact bytes (`observation_content: matched`); even reformatting the JSON changes the digest (exit 4). An unusable file, including malformed JSON or a document for another comparison, returns an input error (exit 1). Neither verification status authenticates the operator or confirms the observations. Receipts with these observations cannot be restamped onto a different comparison. Review finding notes in the local report can still quote disclosed observations. The first published release supporting this extension is 0.5.0; development builds containing operator-observation support also verify it.

Verification uses the review exit codes below except that missing or stale receipts return 4 and unavailable/incomplete recorded reviews return 3. It makes no claim about files outside the reviewed scope.

#### PR transport

The producer can attach complete, check-settled evidence to the **exact** head commit in an explicitly named local Git notes ref. `attach` requires the same independent comparison and requirements as `verify`. It refuses to overwrite existing notes. A complete receipt with blocking findings is attached but still returns exit 2. Stale, incomplete and failed-check receipts are not attached.

```sh
revkit receipt attach --base main --head HEAD \
  --requirements 'Preview mode must not send.' \
  --receipt /path/to/private/review.json --notes-ref refs/notes/revkit
# Explicitly publish only after inspecting the receipt and authorizing transfer.
git push trusted-producer refs/notes/revkit:refs/notes/revkit
```

On a separate verifier checkout, retrieve the notes from a remote controlled by the trusted review producer. Configure that remote and supply the expected PR base and head IDs from trusted workflow metadata, independently of any receipt. Never take the notes ref or the verification command from PR-controlled content.

```sh
git fetch --no-tags trusted-producer refs/notes/revkit:refs/notes/trusted-revkit
revkit verify --base "$BASE_SHA" --head "$HEAD_SHA" \
  --requirements 'Preview mode must not send.' \
  --notes-ref refs/notes/trusted-revkit --format json
```

Revkit does not push or fetch notes itself. Notes are not part of the reviewed branch, and the verifier does not search other refs when a note is missing. Use a separately authenticated artifact channel with `--receipt FILE` when the forge cannot enforce trusted notes-ref publication. Git notes alone do not authenticate the producer.

#### Restamping after an equivalent rewrite

After a commit-message amend or other metadata-only history change, explicitly select the new comparison:

```sh
receipt_dir="$(mktemp -d "${TMPDIR:-/tmp}/revkit-receipts.XXXXXX")"
RESTAMPED="$receipt_dir/restamped.json"
revkit receipt restamp --base main --head HEAD \
  --requirements 'Preview mode must not send.' \
  --receipt /path/to/private/review.json > "$RESTAMPED"
revkit verify --base main --head HEAD \
  --requirements 'Preview mode must not send.' \
  --receipt "$RESTAMPED"
```

Restamping is conservative: the original and intended head, merge-base and trusted-base trees must be identical, the effective plan, reviewer request (apart from immutable comparison IDs), anchors and check identities must match, and the original review must have complete coverage and passing required checks. Patch equivalence alone is insufficient. Restamping preserves original finding IDs, anchors and check evidence and records a separate target binding; it does not claim the reviewer or checks reran. Blocking findings remain blocking.

Keep the original reviewed and base commits reachable and available in the verifier's local Git object store (for example through a separately retained trusted history ref). A verification lacking those historical objects cannot establish equivalence. Any non-equivalent change requires a fresh review. A restamp whose original evidence is incomplete or lacks passing checks is stale, not a valid receipt for the target; direct verification of the original receipt retains its original disposition.

### Finding lifecycle

Save the run IDs from two review rounds, then compare them without another reviewer call:

```sh
revkit lifecycle --before "$FIRST_RUN_ID" --after "$NEXT_RUN_ID" \
  --requirements 'Preview mode must not send.' --format json
```

Both runs must have input bindings and share the pinned requested base, merge base and trusted base; the reviewed heads can differ. Supply the same requirements used for both. Revkit reconstructs each plan locally and rejects missing historical inputs or inconsistent records. A repeated finding matches exact path, side, blob, line, excerpt and note, excluding the commit ID and severity; both original IDs and severities remain visible. It does not perform semantic matching when wording or source changes.

The comparison distinguishes `repeated`, `new`, `absent_on_covered_path`, `later_unsettled`, `later_model_skipped`, and `later_out_of_scope`. Coverage refers to the path assigned to the reviewer, including for base-side rename anchors. Successful comparison (exit 0) is an inspection result, not a clean review or repair verdict. No finding is resolved or waived and no saved report is modified.

#### Operator dispositions and display groups

Record a reasoned human waiver or an independently reviewed challenge on the original snapshot:

```sh
revkit disposition record --base "$BASE_SHA" --head "$HEAD_SHA" \
  --run "$RUN" --finding "$FINDING" --kind waiver \
  --reason 'Maintainer accepted this risk' --approved-by 'Maintainer' --authorized
revkit disposition show --base "$BASE_SHA" --head "$HEAD_SHA" \
  --run "$RUN" --finding "$FINDING"
```

For `--kind challenge`, also provide `--evidence FILE` containing operator-reviewed evidence. For `--kind reviewed-repair`, select the new head and supply `--against NEXT_RUN --evidence FILE`. Reviewed repair additionally requires changed head, complete later covered absence and passed required checks. The operator must actually review the evidence and authorize the precise disposition; the CLI binds its digest and both saved reports but does not establish that the claim is true or authenticate the approver. An absent finding or existence of a file is not proof. This applies to every severity, including P0/P1. Pass the same `--requirements` used in the reviews. Records are append-only; changed comparison, requirements or saved report content makes a record stale. The records are local attestations, not automatic suppression or portable gate overrides. All original findings, severity and receipt verdicts remain unchanged.

```sh
revkit group --run "$RUN" --member "shared cause=$FINDING" --format json
revkit rounds --run "$RUN" --run "$NEXT_RUN" --requirements "$REQUIREMENTS" --format json
```

Group labels are operator-supplied and do not merge finding identities. `rounds` accepts one initial run plus at most three distinct follow-up runs; keep the full ordered list and stop after the third follow-up. Comparison never starts reviews, modifies the checkout, or authorizes publication. Follow the [operator-invoked Revkit skill](../skills/revkit/SKILL.md) for the supervised workflow.

Opt-in `revkit debug capture --run RUN --ttl-seconds 3600` stores only diagnostic status and aggregate coverage/check/finding counts, not raw transcripts, file names or review text. `revkit debug show` deletes expired diagnostic records and lists the remaining records. Capture also prunes expired records. Maximum retention is 24 hours; deletion occurs on the next debug operation, not in a background daemon. Saved review reports and human disposition history are separate and are not deleted by diagnostic expiry.


| Exit | Meaning |
|---|---|
| `0` | Passed within the reported scope or successful lookup; P3 findings are advisory |
| `1` | Invalid request/configuration or local error |
| `2` | Blocking findings on a completed review |
| `3` | Incomplete execution or coverage; inspect the report for any verified partial findings |
| `4` | Missing or stale portable receipt (`verify` or `receipt attach`) |
| `5` | A configured check was missing, failed, or not authorized |
| `6` | Reviewer unavailable |

Reports show all applicable reasons. Incomplete or unavailable review takes precedence over check and finding exit codes; failing checks take precedence over findings. Tests use a scripted reviewer and need no provider account.

If OMP exits before returning a reviewer verdict, check the selected profile and model in OMP itself. Revkit leaves the review incomplete and does not copy OMP's stderr into the report.

## Local metrics

Revkit records review attempts locally by default in `~/.revkit/metrics/`. No metrics are uploaded. Use `revkit metrics show --format json` to inspect counts and `revkit metrics clear` to remove the records and PR attribution key. Records use owner-only files, retain at most 1,000 attempts, and expire after 90 days on the next recorded attempt. Expired attempts are excluded from inspection.

To select a repository-local store, first ignore `/.revkit/metrics/` in Git, then pass `--metrics-store repository` to `review` and `--store repository` to `metrics show` or `metrics clear`. Revkit refuses tracked or non-ignored repository stores. Each review writes to at most one store.

Disable collection per review with `--no-metrics`, or persist the opt-out in `~/.revkit/settings.toml` or `<repo>/.revkit/settings.toml`:

```toml
[metrics]
enabled = false
```

Either opt-out wins. Pass `--pr-id forge.example/org/repository#123` only when the PR identity is known; repeated attempts are counted separately but attributed PRs are deduplicated within the chosen store using a private keyed digest. Without an explicit ID, the attempt remains unattributed. No branch inference or forge request is made. `--harness-version` records an operator-known version without launching another executable. Raw paths, review inputs, findings, and PR identities are not collected. Local metrics failures warn separately and never cause a model retry or change the review verdict.

Counters retain original harness field names and reported-attempt denominators; absent usage/cost is unknown, not zero. Aggregate sums exceeding the JSON unsigned 64-bit integer range are exact decimal strings. Anchored counts represent comments, not adjudicated bugs. Do not compare model quality or cost across unmatched changes from these records.

**USD token-price estimates (0.6.0 and later):** `metrics show --format json` returns `estimated_cost` as an object with `usd`, `estimated_attempts`, and `unknown_attempts`, or `null` when no attempt has an estimate. `reported_cost` remains `null`. Revkit does not reprice older rows. The sum is an estimate for the attempts with reported prices, not billed cost for all attempts.

## Quickstart: offline development evidence

**Deprecated since 0.4.0:** `change-summary`, `worktree-summary`, `coverage-summary`, `ci-evidence`, `pr-evidence`, `artifact-verify`, `quality-report` and `r05-evidence`. All remain available in this release with unchanged input, output and exit-code contracts. Review commands, findings, receipts and receipt verification are not deprecated.

No OMP installation, provider configuration, `revkit init`, configured checks or model requests are needed for these commands. Use a trusted Git checkout and Git with `--attr-source` support for committed inventory. Start in the project you want to inspect, not the Revkit source checkout.

### How large is my committed change?

```sh
cd /absolute/path/to/project
HEAD_SHA="$(git rev-parse --verify 'HEAD^{commit}')"
"$REVKIT" change-summary --commit "$HEAD_SHA" --format json
```

Read `changed_entries`, `text_entries`, `binary_entries`, `added_lines` and `removed_lines`. This counts the commit against its first parent (or the empty tree for a root commit), independent of dirty files. A move counts as a deletion and an addition. For a branch comparison use `--base` and `--head` instead. This is aggregate inventory, not review scope, review admission or a verdict.

### What is staged or uncommitted?

Create a private directory outside the checkout and export status with your **normal Git environment** (including your usual `HOME`, ignore rules and configuration):

```sh
evidence="$(mktemp -d)"
git --no-optional-locks status --porcelain=v1 -z --no-renames --untracked-files=all \
  > "$evidence/status.bin" &&
mkdir "$evidence/home" &&
HOME="$evidence/home" "$REVKIT" worktree-summary --file "$evidence/status.bin" --format json
```

The last command demonstrates optional isolation of the consumer. Do not isolate Git when exporting an ordinary worktree status: changing `HOME` can change which files Git ignores. The summary counts only the supplied export and cannot tell whether it is current. Staged and unstaged counts can overlap; conflicts are separate. The raw export contains paths; keep it private.

### What does my existing CI evidence establish?

Use a retained ordinary build/test record, not a new run. For example, suppose that record explicitly states that the build and tests passed for the commit above but does not declare format or lint results. Confirm the record's full commit ID from its trusted run metadata independently of the local Git ID, and set `CI_LOG` to the actual retained record. This example maps those two genuine declarations into Revkit's input format; it is not a native CI log importer.

```sh
CI_COMMIT=replace_with_full_commit_from_run_metadata
CI_LOG=/absolute/path/to/existing-ci-log.txt
if [ "$CI_COMMIT" = "$HEAD_SHA" ] && [ -f "$CI_LOG" ]; then
  CI_SHA="$(shasum -a 256 "$CI_LOG" | awk '{print $1}')"
  cat > "$evidence/ci-evidence.json" <<EOF
{"kind":"ci_build_test_evidence","schema_version":1,"commit":"$CI_COMMIT","checks":[
  {"category":"build","status":"passed","artifact_sha256":"$CI_SHA"},
  {"category":"test","status":"passed","artifact_sha256":"$CI_SHA"}
]}
EOF
  ci_rc=0
  "$REVKIT" ci-evidence --commit "$HEAD_SHA" --file "$evidence/ci-evidence.json" --format json || ci_rc=$?
  printf 'exit=%s\n' "$ci_rc"
else
  printf 'Obtain a retained record for the intended commit before continuing.\n' >&2
fi
```

Replace `shasum -a 256` with `sha256sum` if necessary. Change category statuses to match the actual record; never fill missing categories with passes. Hash and retain the specific artifact supporting each declaration; reuse a digest only when the same artifact supports both claims.

For this two-pass example the expected exit is `2`: two passed, two missing, `declared_checks_passed: false`. Exit `0` requires four declared passes (`format`, `lint`, `build`, `test`); exit `1` means the input could not be accepted. A successful report does not authenticate CI execution or check the referenced evidence bytes. Keep the original evidence and generated files private.

### Recover from an unsuccessful offline command

| Problem | What to do |
|---|---|
| Unrecognized offline subcommand | Check `"$REVKIT" --help`; select a 0.3.1 or later installation rather than 0.2.0. |
| Committed comparison fails | Verify the Git refs and history locally. Check `git --attr-source=HEAD rev-parse HEAD` succeeds; older Git versions lacking that option cannot produce the committed summary. Obtain missing objects explicitly; Revkit does not fetch them. |
| Worktree export rejected | Regenerate the NUL-delimited export using the exact status command above. Do not pass `--repo` to `worktree-summary`. |
| Invalid evidence document | Use the required named fields, document kind and schema version from the [CI](#offline-ci-buildtest-evidence), [coverage](#offline-coverage-evidence-reconciliation), [artifact](#offline-development-artifact-integrity) or [quality](#offline-development-quality-reporting) reference. Raw CI logs, benchmark outputs and checksum lists are not these documents. |
| Valid but incomplete evidence | Read the reported missing/unavailable counts or denominator. Retain the incomplete result; obtain additional evidence only if it exists. Do not convert missing observations to passes. |
| Commit or scope mismatch | Independently identify the intended commit/scope and obtain matching evidence; do not relabel an artifact to make it pass. |

The [offline v1 command table](#offline-evidence-v1-compatibility-and-local-installation) describes all six contracts and exit meanings. Coverage requires an independently defined scope and observations; signature verification requires an existing detached signature and independent signer policy; quality reporting summarizes a selected daily cohort, not every CI run.

### Offline R05 evidence reporting

Summarize an operator-owned JSON evidence document without a Git checkout, harness, network request, metrics write, or saved review:

```sh
revkit r05-evidence --file observations.json --format json
```

The input has `kind: "r05_evidence_input"`, `schema_version: 1`, an `attempts` array and a `comparisons` array. Example fixture (illustrative identifiers only; not live qualification evidence):

```json
{
  "kind": "r05_evidence_input",
  "schema_version": 1,
  "attempts": [
    {
      "id": "fixture-1",
      "runtime": {
        "adapter": "codex",
        "version": "fixture",
        "platform": "macos-arm64",
        "channel": "fixture",
        "trust_mode": "trusted_local",
        "requested_model": "fixture/model",
        "observed_model": null
      },
      "origin": "fixture",
      "outcome": "complete",
      "input_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "result_sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "coverage_sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
      "assigned_paths": 4,
      "settled_paths": 4
    }
  ],
  "comparisons": []
}
```

Record actual observations only as `operator_observed`; keep `fixture` separate. Record the exact adapter (`omp`, `claude_code`, `codex`, `antigravity`), version, platform, channel, trust mode, requested model and observed model (null when unknown). Use lowercase SHA-256 identifiers of consistently serialized pinned comparison and input-binding evidence, the result artifact, and exact coverage observations; retain the underlying evidence privately. A `complete` observation requires nonempty assigned scope, full settlement and both result and coverage digests. Record `incomplete` and `unavailable` observations rather than omitting failures; unavailable observations have zero settled paths. Missing artifact digests are null.

Each comparison names `first` and `second` attempt IDs and carries `adjudication` (null when unavailable). A manual adjudication provides `first_candidates`, `second_candidates`, `confirmed_shared`, `confirmed_first_only` and `confirmed_second_only` as nonnegative integers, counting independently confirmed, deduplicated causes. Counts cannot exceed the respective candidate denominators. Comparisons require distinct complete operator observations with matching declared input and coverage digests and distinct result artifacts; otherwise the report records why they are not comparable. Do not attach adjudication to a non-comparable pair. There is no automatic adjudication, pooling across pairs, ranking, runtime selection or combined review verdict.

The report groups outcomes by exact declared tuple, separates fixtures from operator observations and reports the submitted quality counts with coverage denominators. All identities, digests, outcomes and counts are operator attestations, not independently verified evidence or proof that execution occurred. The report cannot qualify a runtime, establish model-family independence, select a default or alter a review verdict. Exit 0 means the document was structurally accepted, even with incomplete or non-comparable observations; invalid documents return exit 1. Input is a bounded (1 MiB) regular file. Keep credentials, raw transcripts, finding descriptions and source material out of these aggregate documents.

### Offline change inventory

Inspect aggregate committed change size even when a comparison exceeds the single-unit review limits:

```sh
revkit change-summary --base main --head HEAD --format json
revkit change-summary --commit HEAD --format json
```

The summary pins the same comparison revisions as `plan` and reports Git's numeric diff statistics: changed entries, text and binary entries, and added/removed text lines. Rename detection is disabled, so a move is counted as deletion plus addition. Git must support `--attr-source`; the committed head supplies tree attributes rather than the dirty worktree. User and repository-local Git attribute overrides can still affect binary classifications, so these are local Git observations, not portable review evidence. No paths or text are emitted, and trusted review scope, requirements, and model admission are not evaluated. A summary's zero exit code does not establish review completion. Git metadata output remains bounded; oversized output is rejected rather than truncated.

Inspect an operator-exported worktree status without reopening the worktree:

```sh
evidence="$(mktemp -d)"
git --no-optional-locks status --porcelain=v1 -z --no-renames --untracked-files=all > "$evidence/status.bin" &&
revkit worktree-summary --file "$evidence/status.bin" --format json
```

Use your ordinary Git configuration for the export; changing `HOME` or global ignore settings can change the inventory. The consuming command may run in an isolated environment without changing these captured counts.

The command consumes a bounded regular file (4 MiB), returns entry counts for staged, unstaged, overlapping staged-and-unstaged, untracked and conflicted states, and never opens paths mentioned by the export. Conflicts count separately from staged/unstaged; those two categories overlap. Rename/copy and ignored status records, malformed records and truncated input are rejected. The summary attests neither freshness nor correctness of the exported status. Keep the exported path metadata private. Neither command invokes a review runtime, runs configured checks, creates review units, writes review records, or produces a review verdict.

### Offline coverage evidence reconciliation

Summarize one operator-supplied observation document, or compare two against the same independently supplied scope:

```sh
revkit coverage-summary --scope scope.json --first observations.json --format json
revkit coverage-summary --scope scope.json --first observations.json \
  --second observations-other.json --format json
```

The scope document is a JSON object with `kind: "coverage_scope"`, `schema_version: 1`, `input_sha256` (the operator's independently recorded input identity) and a nonempty `items` array of unique opaque lowercase SHA-256 identifiers. The observation document is a JSON object with `kind: "coverage_observations"`, `schema_version: 1`, the same `input_sha256`, `scope_sha256` (SHA-256 of the exact scope document bytes), and an `observations` array. Each observation is a JSON object with `item_sha256`, `status` (`covered`, `uncovered`, or `unavailable`), and `artifact_sha256` (lowercase SHA-256 of retained evidence; required for `covered`, optional otherwise). Use separately supplied evidence and retain its underlying artifacts privately. The command does not generate items or retrieve artifacts.

The report counts covered, uncovered, unavailable and missing observations separately; omissions are missing, never covered. A duplicate item or observation, unknown item, malformed digest, stale binding or empty declared scope is rejected. When two byte-distinct observation documents match the same supplied scope and input identity, the comparison reports aggregate covered-in-both, covered-only-in-first, covered-only-in-second and covered-in-neither counts. Identical artifact bytes cannot be compared twice; different bytes do not establish independence.

For an ordinary release smoke checklist, define the expected items independently of the results, identify the exact candidate bytes and hash each stable item identifier consistently. Then map the retained smoke records to covered, uncovered or unavailable observations for that scope. Leave absent observations missing. Do not derive the expected inventory from the successful result rows alone or treat native test-coverage percentages as covered item counts.

The inputs are bounded regular files (4 MiB each); all declared input identities, status claims and referenced artifact digests are operator attestations. No item identifiers, paths, or artifact contents are emitted; no repository, runtime, checks, or review-record storage are accessed. `declared_coverage_complete` means every declared item has a covered observation, not that a review ran or that the underlying evidence is true. Exit 0 means structurally accepted (including incomplete coverage), exit 1 means invalid or mismatched evidence. The output cannot produce a review verdict, schedule work, or claim review quality.

### Offline CI build/test evidence

Validate an operator-supplied ordinary CI result document against a separately obtained full commit identity:

```sh
revkit ci-evidence --commit "$COMMIT_ID" --file ci-evidence.json --format json
```

The bounded regular JSON file (64 KiB maximum) must be an object with `kind: "ci_build_test_evidence"`, `schema_version: 1`, `commit` (the full lowercase 40- or 64-digit Git object ID), and a `checks` array. Each check must be an object with these named fields:

| Field | Accepted values |
|---|---|
| `category` | `format`, `lint`, `build`, or `test`; each at most once |
| `status` | `passed`, `failed`, or `skipped` |
| `artifact_sha256` | Lowercase 64-digit SHA-256 reference, required for passed/failed, optional or null for skipped |

The aggregate output identifies the declared commit and hashes the exact evidence file bytes. It separates passed, failed, skipped and missing counts and sets `declared_checks_passed` only when all four categories declare passes. Exit 0 indicates all four declared passes; exit 2 returns a summary of valid but failed or incomplete evidence; exit 1 rejects invalid input, a mismatched commit or an unreadable evidence document. Positional arrays in place of objects, duplicate fields or categories, and unknown fields, categories or statuses are rejected.

If one CI category contains several jobs, summarize it as one declaration only after inspecting all expected jobs and retain the underlying records. Mark it failed when an expected check actually fails; if execution or outcome is missing or cancellation is ambiguous, do not declare a pass. Record known skipped checks explicitly; omit categories that lack a supported observation. Avoid treating CI workflow-level success as evidence for optional or unobserved jobs.

This is a documentary check, not CI execution or authentication. The operator must obtain the expected commit independently and retain the underlying artifacts; the command does not resolve Git refs, contact CI, execute checks, open referenced artifacts, or produce review records or verdicts. It cannot publish results. Existing repository CI and review behavior are unchanged.

### Offline PR status evidence

Inspect an already retained GitHub PR status snapshot rather than manually translating it into four generic CI categories. Available starting in 0.3.1.

The native snapshot is the JSON output of `gh pr view N --json headRefOid,baseRefOid,statusCheckRollup`; larger exports with those fields also work. Keep the snapshot private. Obtain the intended full head/base commit IDs and the expected check names independently of the snapshot:

```sh
revkit pr-evidence --file pr-snapshot.json \
  --head "$HEAD_SHA" --base "$BASE_SHA" \
  --check-run "Rust checks" cargo \
  --check-run "" CodeRabbit \
  --status-context project/review \
  --format json
```

Select only the checks relevant to your handoff; repeat `--check-run WORKFLOW NAME` for exact GitHub CheckRun workflow/job names (empty workflow for external checks) and `--status-context CONTEXT` for exact commit status contexts. At least one distinct identity is required. The examples are illustrative, not a universal required-check policy.

The versioned `pr_evidence_summary` reports the source SHA-256, declared and expected head/base, and one outcome and observation count per selected identity. Exit 0 means every selected identity uniquely reports success; exit 2 indicates any pending, failed, skipped, neutral, cancelled, timed-out, action-required, stale, unavailable, missing or ambiguous outcome; exit 4 means head or base mismatch (no current check outcomes reported); exit 1 means invalid or unreadable input. Duplicate matching rows are ambiguous, not resolved by ordering. Unknown status values or inconsistent status/conclusion pairs are unavailable. The input is a bounded regular JSON file (4 MiB). Unused fields, including comments and URLs, are not emitted; unknown check observation types are rejected.

This is retained documentary evidence, not authentication of GitHub, execution or check publisher, proof of the actual checkout or merge tree, a live freshness check, approval/exception inference or merge eligibility decision. The operator selects the expected context and source independently. Use GitHub and repository controls for current status and approval policy. No service, repository, credential, check execution or review record is accessed.

### Offline development-artifact integrity

Verify an operator-supplied development artifact and detached OpenSSH signature using a separately obtained commit ID, expected signer and current trusted allowed-signers file:

```sh
revkit artifact-verify --commit "$COMMIT_ID" --signer developer@example.test \
  --manifest manifest.json --artifact build-output.bin \
  --signature manifest.json.sig --allowed-signers allowed_signers --format json
```

The signed manifest must be a JSON object with `kind: "development_artifact_manifest"`, `schema_version: 1`, `commit` (full lowercase nonzero 40- or 64-digit Git object ID), and `artifact_sha256` (SHA-256 of the exact artifact bytes in lowercase hex). No paths, commands or extra fields belong in the manifest. Use OpenSSH detached signatures with the namespace `revkit-development-artifact-v1`. All inputs are direct regular files; manifests, signatures and policy files are capped at 64 KiB each, and artifacts at 16 MiB. The verifier requires system OpenSSH `ssh-keygen` with `-Y verify` support (`/usr/bin:/bin`). It neither reads private keys nor creates signatures.

Use an independently maintained OpenSSH [allowed-signers file](https://man.openbsd.org/ssh-keygen#ALLOWED_SIGNERS) with explicit trusted public keys and principals. Keep that file separate from untrusted evidence. The expected `--signer` principal must be 1–128 ASCII letters, digits or characters from `._@+-`. For rotation, add a replacement key under the desired principal, then remove the retired key when overlap ends. Verification uses the supplied current policy, not historical trust or a claimed signature timestamp; retaining a retired key or permissive policy retains that trust. OpenSSH policy options and principal matching follow OpenSSH semantics.

Exit 0 means the declared commit matches the supplied commit, the artifact hash matches, and the manifest's exact bytes verify under the supplied signer policy. The summary includes manifest, artifact, signature and policy SHA-256 digests. Exit 1 rejects mismatched, missing, malformed, tampered or untrusted evidence. The result attests only to the signed byte binding under the supplied policy; independently confirm the expected commit and authenticity of the current policy. It does not establish how the artifact was built, freshness beyond the commit and policy comparison, or any code review verdict. No repository lookup, service access, finding import or review execution occurs.

### Offline development-quality reporting

Export a static report from a local document of operator-declared ordinary build and test outcomes:

```sh
revkit quality-report --file outcomes.json --format json > report.json
revkit quality-report --file outcomes.json --format text > report.md
```

The input is a regular JSON file of at most 256 KiB. Use the following structure:

```json
{
  "kind": "development_outcomes",
  "schema_version": 1,
  "days": [
    {"date": "2024-02-29", "build": "passed", "test": "failed"},
    {"date": "2024-03-01", "build": "skipped", "test": null}
  ]
}
```

Each day represents one operator-selected observation from a consistently defined cohort, not necessarily all runs that day. Dates must be unique Gregorian `YYYY-MM-DD` dates (years 0001–9999). Each build/test status is `passed`, `failed`, `skipped`, or absent/null (missing). Duplicate days or fields, invalid dates, unknown status values/fields and non-object rows are rejected. Dates not supplied are not counted; there is no assumed observation cadence.

Choose the daily cohort consistently (for example, the first completed routine CI observation per day). The format cannot represent multiple attempts on the same date or a distinct cancelled status. Retain those attempts separately, record the selection rule and do not interpret the resulting pass rate as the rate over every run.

The report shows overall and chronological monthly counts for each category, including observed days, passed, failed, skipped, missing and completed (`passed + failed`). The pass rate is `passed / completed`, rounded to the nearest basis point (JSON: `pass_rate_basis_points`; Markdown: percent with two decimal places). With no completed observations the rate is `null`/Unknown. The overall rate is calculated from overall counts, not the average of monthly percentages. An empty input array yields zero observations and unknown rates. Reports are deterministic for identical input bytes, identify those bytes by SHA-256, and include no individual daily records.

Exit 0 means structurally valid report input, even when builds or tests failed or evidence is missing; exit 1 means invalid/unreadable input. These are operator declarations, not verified executions, a release gate or reviewer calibration evidence. No repository access, network, check execution, rule updates or review verdicts occur.

### Offline evidence v1 compatibility and local installation

The six standalone commands below have independently versioned v1 JSON result contracts. For clients using `--format json`, the following result kinds, existing field names, types, count meanings, input limits, and exit meanings are stable within v1. Ignore added result fields; unknown input document versions are refused. CLI usage errors and diagnostic wording are not part of the result schema.

| Command | Result `kind` (`schema_version: 1`) | Exit 0 | Other exits |
|---|---|---|---|
| `change-summary` | `committed_change_summary` | Committed metadata counted | 1: invalid comparison or unreadable metadata |
| `worktree-summary` | `worktree_change_summary` | Export counted | 1: invalid or unreadable export |
| `coverage-summary` | `coverage_summary` | Structurally valid observations, even incomplete | 1: invalid or mismatched documents |
| `ci-evidence` | `ci_evidence_summary` | All four ordinary categories declare passes | 2: valid evidence with failed, skipped or missing checks; 1: invalid evidence |
| `artifact-verify` | `development_artifact_verification` | Manifest, artifact and supplied trust policy match | 1: invalid evidence or failed verification |
| `quality-report` | `development_quality_report` | Structurally valid observations, even failed or missing | 1: invalid or unreadable document |

The v1 contract does not cover review records, runtime adapters, receipts, or findings. Nonzero counts and boolean declarations in reports are data, not independently authenticated execution or review outcomes.

See [Install and identify your build](#install-and-identify-your-build) for isolated source installation and installed binary fingerprints. For a local rehearsal of artifact verification, have a trusted signer sign the exact `development_artifact_manifest` JSON bytes (see above) with `ssh-keygen -Y sign -n revkit-development-artifact-v1`, then supply the detached signature, expected commit and independently maintained allowed-signers policy to `artifact-verify`. Hash the actual installed binary, not a different build output. Use a disposable signing identity for local rehearsals and never trust a key merely because it accompanies the artifact. A local signature rehearsal demonstrates the verification contract, not publisher identity, reproducible builds, provenance, distribution-channel qualification or release approval. Keep non-published candidates and disposable keys local.

## Self-hosted GitHub advisory worker

On the worker host, extract the [verified worker bundle](release-verification.md#verify-only-the-worker-bundle) from the matching Revkit release into a new directory owned by the operator. Run the wizard from the extracted `revkit-worker-<version>` directory or from a trusted, pinned Revkit source checkout. The bundle does not install the Revkit executable or a coding harness. This worker is separate from the Actions pilot and any read-only webhook intake. The GitHub App reads exact revisions and writes advisory Checks. The RevKit profile in the reviewer account selects the subscription or API account that pays for reviews, not the PR author's credentials.

Create two dedicated non-admin OS accounts: a controller and a reviewer. Install administrator-controlled Python 3.11+, Git 2.31+, OpenSSL and Revkit. On macOS, use the actual Command Line Tools Git binary if `/usr/bin/git` times out for a fresh account. As the controller, run the following command, replacing the reviewer name, binary paths and profile. Use a new private configuration directory under the controller's home, and select an unused port with `--port` if needed.

```sh
python3 integrations/self-hosted/setup_worker.py \
  --reviewer revkit-review \
  --python /absolute/path/to/python3 --git /absolute/path/to/git \
  --revkit /absolute/path/to/revkit --profile worker-profile \
  --service-dir "$HOME/.revkit-worker"
```

The wizard selects launchd on macOS or systemd on Linux. It guides the administrator through the root-owned runtime and narrow sudo rule, confirms the reviewer UID without sending source, then walks the App owner through [registering a separate App](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app) and [installing it only on selected repositories](https://docs.github.com/en/apps/using-github-apps/installing-your-own-github-app). Keep the webhook inactive while entering the App and repository IDs and the path to its owner-only PEM.

Configure the harness account and matching RevKit profile only as the reviewer. Use an absolute path to the harness executable. The worker does not load the reviewer's login `PATH`; if the executable is a script that finds its interpreter through `PATH`, that interpreter must be available in the configured Git directory or the system default directories.

The worker refuses the review if the Git pack for the history reachable from both comparison commits exceeds 64 MiB. This is a repository history limit, not a PR diff size limit; even a one-line change can be refused. Retargeting a PR does not queue a review on its own. A subsequent eligible event, such as pushing a commit, can queue the comparison.

The wizard verifies the App key can sign locally, runs an offline synthetic review with the selected RevKit binary, and rehearses webhook-to-Check delivery against local fixtures. These checks do not validate GitHub access or model entitlement. After confirmation it creates a controller-owned private bundle with the allowlist, a generated webhook secret and an empty queue directory. It does not print the secret, overwrite an existing bundle, register an App, start a service, or enable the webhook.

### Install and activate the worker services

Before installing the sudo rule or running the printed administrator command, independently verify that the interpreter, executables, runtime files and all their parent directories are administrator-controlled. On macOS, use `ls -lde` to verify that these paths have no ACL allow entries. Do not run the staging script from the controller's checkout or install privileged definitions from a controller-writable location.

The administrator command stages definitions in `/opt/revkit-worker/services` by default, outside the service manager's search path. Review the definitions before installing them. Use your chosen runtime directory instead of `/opt/revkit-worker` below. Stop both services before updating the runtime. To replace installed definitions, remove them first as described under [Inspect, stop, or remove the services](#inspect-stop-or-remove-the-services). Install the receiver and controller from the same bundle, and keep the queue directory.

**macOS (launchd).** Install both plists disabled:

```sh
(
  set -eu
  for role in receiver controller; do
    target="/Library/LaunchDaemons/org.revkit.worker.$role.plist"
    if [ -e "$target" ] || [ -L "$target" ]; then
      printf 'Refusing to replace %s\n' "$target" >&2
      exit 1
    fi
  done
  for role in receiver controller; do
    label="org.revkit.worker.$role"
    sudo launchctl disable "system/$label"
    sudo install -o root -g wheel -m 0644 "/opt/revkit-worker/services/$label.plist" /Library/LaunchDaemons/
  done
)
```

**Linux (systemd).** Install both units without enabling them:

```sh
(
  set -eu
  for role in receiver controller; do
    target="/etc/systemd/system/revkit-worker-$role.service"
    if [ -e "$target" ] || [ -L "$target" ]; then
      printf 'Refusing to replace %s\n' "$target" >&2
      exit 1
    fi
  done
  sudo install -o root -g root -m 0644 /opt/revkit-worker/services/revkit-worker-receiver.service /opt/revkit-worker/services/revkit-worker-controller.service /etc/systemd/system/
  sudo systemctl daemon-reload
)
```

#### Start the receiver

Start only the receiver. Leave the controller stopped so PR deliveries can queue without triggering reviews.

**macOS (launchd):**

```sh
(
  set -eu
  label=org.revkit.worker.receiver
  cmp "/opt/revkit-worker/services/$label.plist" "/Library/LaunchDaemons/$label.plist"
  sudo launchctl enable "system/$label"
  sudo launchctl bootstrap system "/Library/LaunchDaemons/$label.plist"
)
```

**Linux (systemd):**

```sh
(
  set -eu
  name=revkit-worker-receiver.service
  cmp "/opt/revkit-worker/services/$name" "/etc/systemd/system/$name"
  sudo systemctl enable --now "$name"
)
```

Route the HTTPS proxy to the receiver's loopback port. Follow the [proxy requirements below](#run-without-a-service-manager) on both platforms.

#### Activate and verify the webhook

1. In the App's webhook settings, enter the HTTPS `/github` URL and matching webhook secret. For a wizard-created bundle, copy the `webhook-secret` value privately. Leave TLS verification enabled, activate the webhook, and save.
2. In **Permissions & events → Subscribe to events**, select **Pull request** and save. GitHub requires an active webhook before you can subscribe.
3. Under **Advanced → Recent Deliveries**, confirm the signed `ping` received HTTP `204`. Open or update a non-draft PR from the same repository against an allowlisted base, using a comparison the queue has not seen before. Confirm that its `pull_request` delivery received HTTP `202`. A successful ping alone does not confirm that GitHub sends PR events.

#### Start the controller

After both deliveries are confirmed and you authorize review dispatch, start the controller. It can immediately process queued PRs.

**macOS (launchd):**

```sh
(
  set -eu
  label=org.revkit.worker.controller
  cmp "/opt/revkit-worker/services/$label.plist" "/Library/LaunchDaemons/$label.plist"
  sudo launchctl enable "system/$label"
  sudo launchctl bootstrap system "/Library/LaunchDaemons/$label.plist"
)
```

**Linux (systemd):**

```sh
(
  set -eu
  name=revkit-worker-controller.service
  cmp "/opt/revkit-worker/services/$name" "/etc/systemd/system/$name"
  sudo systemctl enable --now "$name"
)
```

### Inspect, stop, or remove the services

- macOS: `sudo launchctl print system/org.revkit.worker.controller` shows controller state. Read `receiver.log` and `controller.log` in the private bundle as the controller. Restart an exited, still-loaded service with `sudo launchctl kickstart system/org.revkit.worker.<role>`. To stop and unload, run `sudo launchctl disable system/org.revkit.worker.<role>` and `sudo launchctl bootout system/org.revkit.worker.<role>` for `receiver` and `controller`. After unloading, use `enable` and `bootstrap` as above to start again. To uninstall, remove only their `org.revkit.worker.<role>.plist` files from `/Library/LaunchDaemons`.
- Linux: `systemctl status revkit-worker-controller.service` shows controller state; `sudo journalctl -u revkit-worker-controller.service -u revkit-worker-receiver.service` shows both logs. Restart a service with `sudo systemctl restart revkit-worker-<role>.service`. To stop both, run `sudo systemctl disable --now revkit-worker-controller.service revkit-worker-receiver.service`. To uninstall, remove only their two definitions from `/etc/systemd/system` and run `sudo systemctl daemon-reload`.
- The watch controller checks GitHub access before claiming any work. If the host boots without connectivity or the App key is invalid, jobs remain queued; correct the issue and restart the controller. Stopping mid-review interrupts the local attempt, but GitHub or the model provider can already have received a request. The controller does not replay interrupted attempts.
- Disable the App webhook before uninstalling. Archive the administrator-owned `<runtime>/services` directory to make room for a new staging run. Revoke the helper sudo rule when decommissioning the worker, before reassigning either UID. Keep the private bundle's `queue` directory to preserve comparison and review history.

### Run without a service manager

Use the same controller/reviewer account setup. Run `setup_worker.py` without `--service-dir` to configure only the sudo handoff, or with `--check --reviewer NAME` to probe an existing handoff without dispatching a review.

Use an operator-owned App with repository permissions **Contents: read**, **Pull requests: read**, and **Checks: write**. Install it only on the repositories to be reviewed. Keep the webhook inactive. Store the App private key and a random webhook secret of at least 32 bytes in separate mode-`0600` files owned by the controller.

Create an owner-private state directory (`mkdir -m 700 "$STATE"`), or reuse the wizard's `queue` directory. Use the same state directory and allowlist in both processes. For each permitted base branch, enter the numeric installation and repository IDs in the allowlist JSON:

```json
{"repositories":[{"installation_id":123,"repository_id":456,"base_ref":"main"}]}
```

Start the receiver first, as the non-root controller account:

```sh
python3 integrations/self-hosted/receiver.py \
  --port 18766 --state-dir "$STATE" --config "$ALLOWLIST" \
  --secret-file "$WEBHOOK_SECRET_FILE"
```

Route the App's HTTPS webhook URL at `/github` to `http://127.0.0.1:18766/github` using your HTTPS proxy and an unused loopback port. Keep the upstream private and separate from any existing intake. Buffer requests at the proxy and reject bodies over 256 KiB. Forward the original JSON bytes with `Content-Length`, `X-GitHub-Event`, and `X-Hub-Signature-256`; the signature authenticates the body, not the event header. Allow enough upstream time for the receiver's five-second read deadline and short SQLite lock waits. Keep the state, allowlist and credentials under trusted parent directories. The receiver and controller share a trusted OS account; the reviewer is isolated by a separate UID. Restart the receiver after rotating the webhook secret.

[Activate and verify the webhook](#activate-and-verify-the-webhook) before starting the controller in a separate terminal under the same account. Use the helper path and numeric reviewer UID confirmed by setup. If setup used a Git executable other than `/usr/bin/git`, pass the same absolute path with `--git`.

```sh
python3 integrations/self-hosted/controller.py --watch \
  --state-dir "$STATE" --config "$ALLOWLIST" \
  --app-id "$APP_ID" --app-key-file "$APP_KEY_FILE" \
  --reviewer-helper "$HELPER" --reviewer-uid "$REVIEWER_UID"
```

The receiver acknowledges a newly committed comparison with `202` and a signed ping, duplicate, or ignored event (such as a draft or fork PR) with `204`. Acknowledgement does not mean review completed. Run one controller per queue; replace `--watch` with `--once` to process at most one comparison and exit. Unlike `--watch`, `--once` checks the App key locally but does not check GitHub access before claiming work. An operational error stops the controller; correct it and restart. The receiver can keep queuing while dispatch is stopped.

Remove a repository or branch from the allowlist to stop future reviews for it. The controller rechecks the allowlist after fetching and before handing source to the reviewer, then again before posting the Check. Revocation cannot recall source already handed off or a request already sent. To stop all reviews, stop the controller.

Inspect state with `python3 integrations/self-hosted/worker.py --state-dir "$STATE"`. A fresh ready-for-review delivery for the same base and head can requeue a comparison marked `stale` before review started, provided the receiver recorded the comparison with ready-delivery tracking. Redelivery of the same event and reopening a PR at the same commits do not requeue it. Comparisons retained from an older worker without delivery history never requeue automatically; review them manually if still eligible.

A job left `claimed` is not automatically retried, even if GitHub failed before review started; inspect the failure and review the exact comparison manually if it is still eligible. For `publishing`, check GitHub for the exact head first: GitHub can have accepted a Check without its acknowledgement reaching the controller. After a receiver outage or failed delivery, inspect the App's Recent Deliveries and request redelivery; GitHub does not automatically retry. Keep the state directory on restart.

## Refresh the Explainer

Follow the [regeneration instructions](../explainers/contribute.html#regenerate) and the required [release freshness checklist](../CONTRIBUTING.md#before-publication-refresh-the-explainer-required). Readers need only a browser.

Maintainers: see [release instructions](releasing.md).

- [Apache-2.0 license](../LICENSE)
