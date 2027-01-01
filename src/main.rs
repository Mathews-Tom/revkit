mod artifact_integrity;
mod change_summary;
mod check_context;
mod ci_evidence;
mod codex_worker;
mod coverage_summary;
mod debug_records;
mod disposition;
mod evidence_format;
mod harness;
mod lifecycle;
mod local_records;
mod metrics;
mod native_result;
mod observation_context;
mod plan;
mod policy;
mod pr_evidence;
mod quality_report;
mod r05_evidence;
mod receipt;
mod review;
mod runtime;
mod snapshot;
mod unit_review;

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;

use plan::Plan;
use review::Report;
use snapshot::{Comparison, Git, Selection};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const SCHEMA_VERSION: u8 = 1;

#[derive(Clone, Copy, Default, ValueEnum)]
enum Format {
    #[default]
    Text,
    Json,
    Sarif,
}

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Start in a trusted Git checkout: revkit setup, then revkit review after committing your changes. Use revkit plan to inspect scope without contacting a model.\nUse <COMMAND> --help for input formats and exit meanings. --version identifies the package version, not installation provenance."
)]
struct Cli {
    #[arg(long, global = true, value_enum, default_value = "text")]
    format: Format,
    #[arg(long, global = true, value_name = "DIR")]
    repo: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct RevisionTarget {
    #[arg(long, required_unless_present = "commit", conflicts_with = "commit")]
    base: Option<String>,
    #[arg(long, requires = "base")]
    head: Option<String>,
    #[arg(long)]
    commit: Option<String>,
}

#[derive(Args)]
struct Target {
    #[command(flatten)]
    revision: RevisionTarget,
    /// Additional operator requirements; supply the same value to plan and review.
    #[arg(long, default_value = "")]
    requirements: String,
}

impl Target {
    fn pin(&self, git: &Git) -> Result<Comparison> {
        self.revision.pin(git)
    }
}

impl RevisionTarget {
    fn pin(&self, git: &Git) -> Result<Comparison> {
        if let Some(commit) = &self.commit {
            git.single(commit)
        } else {
            git.range(
                self.base.as_deref().ok_or("select --base or --commit")?,
                self.head.as_deref().unwrap_or("HEAD"),
            )
        }
    }
}

#[derive(Args)]
struct ReviewTarget {
    /// Trusted base revision (defaults to the local remote default branch).
    #[arg(long, conflicts_with = "commit")]
    base: Option<String>,
    /// Committed head (defaults to HEAD).
    #[arg(long, conflicts_with = "commit")]
    head: Option<String>,
    /// Review a single commit instead of a range.
    #[arg(long)]
    commit: Option<String>,
    /// Additional operator requirements.
    #[arg(long, default_value = "")]
    requirements: String,
}

impl ReviewTarget {
    fn pin(&self, git: &Git) -> Result<Comparison> {
        match (&self.commit, &self.base) {
            (Some(commit), _) => git.single(commit),
            (None, Some(base)) => git.range(base, self.head.as_deref().unwrap_or("HEAD")),
            (None, None) => git.default_range(self.head.as_deref().unwrap_or("HEAD")),
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Write initial configuration without overwriting existing files.
    Init,
    /// Trust this checkout and select its default reviewer in user-owned settings.
    Setup {
        /// Existing global runtime profile; defaults to this checkout's profile, then the global default or OMP starter.
        #[arg(long)]
        profile: Option<String>,
        /// Choose a reviewer and confirm checkout trust using stdin (text output only).
        #[arg(long, conflicts_with = "profile")]
        guided: bool,
    },
    /// Print the native Codex requirements fragment for a managed Linux worker.
    CodexWorkerPolicy,
    /// Check local Git, base policy, and local reviewer prerequisites. No sign-in or model calls.
    Doctor {
        #[command(flatten)]
        runtime: runtime::Selection,
        #[arg(long)]
        base: Option<String>,
    },
    /// Preview a committed Git comparison without a reviewer or checks.
    #[command(
        after_help = "Exit 0 means the plan was produced, not that a review ran. Inspect admission, capacity and review_readiness: an over-limit plan may admit some paths while leaving others unassigned."
    )]
    Plan {
        #[command(flatten)]
        target: ReviewTarget,
        #[command(flatten)]
        runtime: runtime::Selection,
        /// With `repository`, list the files in the local committed export.
        #[arg(long, value_enum)]
        context: Option<review::Context>,
        /// Diagnose lower-bound capacity for at most N review units; runs no reviewer.
        #[arg(long, value_name = "N")]
        capacity_units: Option<NonZeroUsize>,
    },
    /// Plan one explicitly selected file-level unit of a committed comparison; never review it.
    #[command(
        after_help = "Repeat --path for exact selected paths from the original plan; no globs. All context-only entries and original policy apply. Exit 0 means a unit plan was produced, even if refused. This is not a review receipt or full-comparison coverage."
    )]
    UnitPlan {
        #[command(flatten)]
        target: Target,
        #[arg(long = "path", required = true, value_name = "PATH")]
        paths: Vec<String>,
    },
    /// Review one explicitly authorized unit for ordinary functional correctness only.
    UnitReview {
        #[command(flatten)]
        target: Target,
        #[arg(long = "path", required = true, value_name = "PATH")]
        paths: Vec<String>,
        /// Expected SHA-256 from the independently approved unit plan.
        #[arg(long)]
        unit_sha256: String,
        #[command(flatten)]
        runtime: runtime::Selection,
        /// Explicit consent for a trusted checkout; not a sandbox.
        #[arg(long)]
        trusted_local: bool,
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=180))]
        timeout_seconds: u64,
    },
    /// Inspect an explicit saved unit result against independently selected inputs offline.
    UnitResult {
        #[command(flatten)]
        target: Target,
        #[arg(long = "path", required = true, value_name = "PATH")]
        paths: Vec<String>,
        #[arg(long, value_name = "UNIT_RUN_ID")]
        run: String,
    },
    /// Reconcile explicitly supplied saved functional unit runs against a committed comparison offline.
    #[command(
        after_help = "Repeat --run with explicit unit-run IDs. No reviewer, checks, or latest lookup. Exit 0 means a diagnostic report was produced, not that review coverage is complete or that the comparison is approved."
    )]
    UnitCoverage {
        #[command(flatten)]
        target: Target,
        #[arg(long = "run", required = true, value_name = "UNIT_RUN_ID")]
        runs: Vec<String>,
    },
    /// Deprecated: summarize committed change size without paths, source contents, or a review.
    #[command(
        after_help = "Example: revkit change-summary --commit HEAD --format json\nRequires Git with --attr-source support and local comparison objects. Counts metadata, not review scope or a verdict."
    )]
    ChangeSummary {
        #[command(flatten)]
        target: RevisionTarget,
    },
    /// Deprecated: summarize a manually exported, NUL-delimited Git porcelain v1 status file.
    #[command(
        after_help = "Export using your normal Git environment:\n  status_file=\"$(mktemp)\"\n  git --no-optional-locks status --porcelain=v1 -z --no-renames --untracked-files=all > \"$status_file\" && revkit worktree-summary --file \"$status_file\" --format json\nKeep the raw export private; the summary does not establish freshness."
    )]
    WorktreeSummary {
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
    },
    /// Deprecated: reconcile one or compare two operator-declared coverage documents offline.
    #[command(
        after_help = "Use JSON with schema_version 1 and kind coverage_scope (input_sha256, items) or coverage_observations (input_sha256, scope_sha256, observations). Bind observations to the exact independent scope bytes. Exit 0 means structurally accepted, including incomplete coverage; inspect declared_coverage_complete. See https://github.com/Mathews-Tom/revkit/blob/main/docs/user-guide.md#offline-coverage-evidence-reconciliation for the input fields."
    )]
    CoverageSummary {
        /// Independently supplied scope document.
        #[arg(long, value_name = "FILE")]
        scope: PathBuf,
        /// First observation document.
        #[arg(long, value_name = "FILE")]
        first: PathBuf,
        /// Optional second observation document bound to the same scope.
        #[arg(long, value_name = "FILE")]
        second: Option<PathBuf>,
    },
    /// Deprecated: validate operator-declared ordinary build/test evidence against a full commit ID.
    #[command(
        after_help = "Use JSON with schema_version 1, kind ci_build_test_evidence, commit, and checks. Each check has category (format/lint/build/test), status (passed/failed/skipped), and artifact_sha256 for completed checks. Supply the expected commit independently. Exit 0: four declared passes; 2: valid incomplete or failed evidence; 1: invalid input. No execution is authenticated."
    )]
    CiEvidence {
        /// Independently supplied full Git commit ID (40 or 64 lowercase hex digits).
        #[arg(long, value_name = "OID")]
        commit: String,
        /// Local structured evidence document; no checkout or CI service is queried.
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
    },
    /// Deprecated: inspect a retained GitHub PR status snapshot against independent inputs.
    #[command(
        after_help = "Consumes saved gh pr view JSON with headRefOid, baseRefOid and statusCheckRollup. Repeat --check-run WORKFLOW NAME (empty workflow for external checks) or --status-context CONTEXT. Exit 0: every selected check reports success; 2: failed or incomplete selected checks; 4: stale head/base; 1: invalid input. No live freshness, authentication or merge verdict."
    )]
    PrEvidence {
        /// Independently supplied full PR head commit ID.
        #[arg(long, value_name = "OID")]
        head: String,
        /// Independently supplied full PR base commit ID.
        #[arg(long, value_name = "OID")]
        base: String,
        /// Retained native GitHub PR JSON snapshot.
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
        /// Exact CheckRun workflow and name. Repeat for each expected check.
        #[arg(long, num_args = 2, value_names = ["WORKFLOW", "NAME"])]
        check_run: Vec<String>,
        /// Exact commit StatusContext. Repeat for each expected context.
        #[arg(long, value_name = "CONTEXT")]
        status_context: Vec<String>,
    },
    /// Deprecated: verify a signed local development artifact under an explicit SSH signer policy.
    #[command(
        after_help = "Requires an independently trusted OpenSSH allowed-signers policy and a detached signature over a v1 development_artifact_manifest JSON document (commit, artifact_sha256). Namespace: revkit-development-artifact-v1. Exit 0 verifies the signed byte binding, not execution or publisher provenance."
    )]
    ArtifactVerify {
        /// Independently supplied full Git commit ID.
        #[arg(long, value_name = "OID")]
        commit: String,
        /// Expected SSH signer principal.
        #[arg(long)]
        signer: String,
        /// Signed JSON manifest.
        #[arg(long, value_name = "FILE")]
        manifest: PathBuf,
        /// Local artifact whose exact bytes are hashed.
        #[arg(long, value_name = "FILE")]
        artifact: PathBuf,
        /// Detached OpenSSH signature of the manifest.
        #[arg(long, value_name = "FILE")]
        signature: PathBuf,
        /// Independently supplied current OpenSSH allowed-signers file.
        #[arg(long, value_name = "FILE")]
        allowed_signers: PathBuf,
    },
    /// Deprecated: export aggregate ordinary build/test outcomes as Markdown (text) or JSON.
    #[command(
        after_help = "Use JSON with schema_version 1, kind development_outcomes and days: one observation per Gregorian date, with build/test status passed, failed or skipped; omit or use null for missing. Exit 0 means valid input, not that every check passed. Rates exclude missing and skipped outcomes."
    )]
    QualityReport {
        /// Local structured daily outcome document.
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
    },
    /// Review committed inputs in one or more fresh configured harness sessions.
    Review {
        #[command(flatten)]
        target: ReviewTarget,
        #[command(flatten)]
        runtime: runtime::Selection,
        /// Explicit one-time trust instead of registered trust; not a confinement boundary.
        #[arg(long)]
        trusted_local: bool,
        /// Also run trusted-base check commands on disposable exact-head files.
        #[arg(long, requires = "trusted_local")]
        run_checks: bool,
        /// Share bounded diagnostics from those checks with the read-only repository reviewer.
        #[arg(long, requires = "run_checks")]
        include_check_evidence: bool,
        /// Explicitly disclose bounded local observations to the repository reviewer.
        #[arg(long, value_name = "FILE")]
        observations: Option<PathBuf>,
        /// Optional shared wall-clock deadline in seconds for all review sessions; none by default.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_seconds: Option<u64>,
        /// Optional per-session timeout in seconds without stdout or stderr output.
        /// Silence may be normal model reasoning; disabled by default.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        idle_timeout_seconds: Option<u64>,
        /// What the reviewer may read: `diff` (the annotated diff, no tools) or
        /// `repository` (also the committed head, through read-only file tools).
        /// Default: repository for Claude Code profiles; diff for OMP, whose
        /// file tools are not confined to the exported tree.
        #[arg(long, value_enum)]
        context: Option<review::Context>,
        #[command(flatten)]
        metrics: metrics::Options,
    },
    /// Validate an operator-supplied native result offline; does not create a review receipt.
    InspectResult {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_enum)]
        adapter: native_result::Adapter,
        /// Previously exported plan JSON containing the pinned input binding.
        #[arg(long, value_name = "FILE")]
        plan_file: PathBuf,
        /// Local exported result; no runtime or checks are invoked.
        #[arg(long, value_name = "FILE")]
        result_file: PathBuf,
    },
    /// Deprecated: summarize operator-attested compatibility and quality observations offline.
    R05Evidence {
        /// Local aggregate evidence document; no reviewer or Git checkout required.
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
    },
    /// Read anchored findings from a saved local review.
    Findings {
        id: Option<String>,
        #[arg(long)]
        run: Option<String>,
    },
    /// Compare two saved review rounds without resolving findings or running a reviewer.
    Lifecycle {
        #[arg(long, value_name = "RUN_ID")]
        before: String,
        #[arg(long, value_name = "RUN_ID")]
        after: String,
        /// Operator requirements used in both saved reviews.
        #[arg(long, default_value = "")]
        requirements: String,
    },
    /// Inspect two separately authorized saved reviews of identical inputs; launches nothing.
    Panel {
        #[arg(long, value_name = "RUN_ID")]
        first: String,
        #[arg(long, value_name = "RUN_ID")]
        second: String,
        #[arg(long, default_value = "")]
        requirements: String,
    },
    /// Record or inspect human-authorized local finding dispositions.
    Disposition {
        #[command(subcommand)]
        command: DispositionCommand,
    },
    /// Group immutable saved findings for display using operator-assigned labels.
    Group {
        #[arg(long)]
        run: String,
        /// Group assignment in LABEL=FINDING_ID form; repeat to add members.
        #[arg(long = "member", required = true)]
        members: Vec<String>,
    },
    /// Inspect an initial review and up to three explicit follow-up reviews.
    Rounds {
        #[arg(long = "run", required = true)]
        runs: Vec<String>,
        #[arg(long, default_value = "")]
        requirements: String,
    },
    /// Capture or prune private, expiring review diagnostic metadata.
    Debug {
        #[command(subcommand)]
        command: DebugCommand,
    },
    /// Inspect rules from a saved local review.
    Rules {
        #[command(subcommand)]
        command: RulesCommand,
    },
    /// Export a portable unsigned receipt from a saved local review.
    Receipt {
        #[command(subcommand)]
        command: ReceiptCommand,
    },
    /// Verify a receipt against independently selected committed inputs; no reviewer or checks.
    Verify {
        #[command(flatten)]
        target: Target,
        #[arg(
            long,
            value_name = "FILE",
            required_unless_present = "notes_ref",
            conflicts_with = "notes_ref"
        )]
        receipt: Option<PathBuf>,
        /// Explicit local notes ref obtained independently from a trusted producer.
        #[arg(long, value_name = "REF")]
        notes_ref: Option<String>,
        /// Optionally match the original operator observation file to its receipt binding.
        #[arg(long, value_name = "FILE")]
        observations: Option<PathBuf>,
    },
    /// Inspect or explicitly delete local review metrics.
    Metrics {
        #[arg(long, value_enum, default_value = "global", global = true)]
        store: metrics::Location,
        #[command(subcommand)]
        command: MetricsCommand,
    },
}

#[derive(Subcommand)]
enum DispositionCommand {
    Record {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        request: disposition::Request,
    },
    Show {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        run: String,
        #[arg(long)]
        finding: String,
    },
}

#[derive(Subcommand)]
enum DebugCommand {
    Capture {
        #[arg(long)]
        run: String,
        #[arg(long, default_value_t = 3600, value_parser = clap::value_parser!(u64).range(1..=86400))]
        ttl_seconds: u64,
    },
    /// Remove expired debug records and list remaining diagnostic metadata.
    Show,
}

#[derive(Subcommand)]
enum RulesCommand {
    /// Explain the effective trusted rules for an assigned path.
    Explain {
        path: String,
        #[arg(long)]
        run: Option<String>,
    },
}

#[derive(Subcommand)]
enum ReceiptCommand {
    /// Write the minimized JSON receipt to stdout.
    Export {
        #[arg(long)]
        run: Option<String>,
    },
    /// Attach verified complete evidence to its exact head in a local Git notes ref.
    Attach {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_name = "FILE")]
        receipt: PathBuf,
        #[arg(long, value_name = "REF")]
        notes_ref: String,
    },
    /// Reuse original evidence only when all effective inputs and check snapshots match.
    Restamp {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_name = "FILE")]
        receipt: PathBuf,
    },
}

#[derive(Subcommand)]
enum MetricsCommand {
    /// Show aggregate counts for retained attempts.
    Show,
    /// Delete retained attempts and the PR attribution key from the selected store.
    Clear,
}

fn run(mut cli: Cli, out: &mut impl Write) -> Result<u8> {
    if matches!(cli.format, Format::Sarif)
        && !matches!(
            cli.command,
            Command::Review { .. } | Command::Findings { .. }
        )
    {
        return Err("SARIF is available for review and findings only".into());
    }
    if let Command::WorktreeSummary { file } = &cli.command {
        if cli.repo.is_some() {
            return Err("Worktree summary consumes an export, not --repo".into());
        }
        let summary = change_summary::worktree(file)?;
        return emit(out, cli.format, &summary, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
        })
        .map(|_| 0);
    }
    if let Command::CoverageSummary {
        scope,
        first,
        second,
    } = &cli.command
    {
        if cli.repo.is_some() {
            return Err("Coverage summary consumes operator documents, not --repo".into());
        }
        let summary = coverage_summary::inspect(scope, first, second.as_deref())?;
        return emit(out, cli.format, &summary, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
        })
        .map(|_| 0);
    }
    if let Command::CiEvidence { commit, file } = &cli.command {
        if cli.repo.is_some() {
            return Err("CI evidence consumes an operator document, not --repo".into());
        }
        let summary = ci_evidence::inspect(commit, file)?;
        emit(out, cli.format, &summary, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
        })?;
        return Ok(summary.exit_code());
    }
    if let Command::PrEvidence {
        head,
        base,
        file,
        check_run,
        status_context,
    } = &cli.command
    {
        if cli.repo.is_some() {
            return Err("PR evidence consumes a local snapshot, not --repo".into());
        }
        let summary = pr_evidence::inspect(head, base, file, check_run, status_context)?;
        emit(out, cli.format, &summary, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
        })?;
        return Ok(summary.exit_code());
    }
    if let Command::ArtifactVerify {
        commit,
        signer,
        manifest,
        artifact,
        signature,
        allowed_signers,
    } = &cli.command
    {
        if cli.repo.is_some() {
            return Err("Artifact verification consumes local files, not --repo".into());
        }
        let result = artifact_integrity::verify(
            commit,
            signer,
            manifest,
            artifact,
            signature,
            allowed_signers,
        )?;
        return emit(out, cli.format, &result, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
        })
        .map(|_| 0);
    }
    if let Command::QualityReport { file } = &cli.command {
        if cli.repo.is_some() {
            return Err("Quality report consumes an operator document, not --repo".into());
        }
        let report = quality_report::inspect(file)?;
        return emit(out, cli.format, &report, |out| report.markdown(out)).map(|_| 0);
    }
    if let Command::R05Evidence { file } = &cli.command {
        if cli.repo.is_some() {
            return Err("R05 evidence inspection does not use --repo".into());
        }
        let summary = r05_evidence::inspect(file)?;
        return emit(out, cli.format, &summary, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
        })
        .map(|_| 0);
    }
    if let Command::Review { runtime, .. }
    | Command::Doctor { runtime, .. }
    | Command::Plan { runtime, .. }
    | Command::UnitReview { runtime, .. } = &mut cli.command
    {
        runtime.normalize()?;
    }
    let receipt_path = match &mut cli.command {
        Command::Verify { receipt, .. } => receipt.as_mut(),
        Command::Receipt {
            command:
                ReceiptCommand::Attach { receipt, .. } | ReceiptCommand::Restamp { receipt, .. },
        } => Some(receipt),
        Command::Disposition {
            command: DispositionCommand::Record { request, .. },
        } => request.evidence.as_mut(),
        _ => None,
    };
    if let Some(receipt) = receipt_path
        && receipt.is_relative()
    {
        *receipt = env::current_dir()?.join(&*receipt);
    }
    if let Command::Review { observations, .. } | Command::Verify { observations, .. } =
        &mut cli.command
        && let Some(path) = observations
        && path.is_relative()
    {
        *path = env::current_dir()?.join(&*path);
    }
    if let Command::InspectResult {
        plan_file,
        result_file,
        ..
    } = &mut cli.command
    {
        let cwd = env::current_dir()?;
        for path in [plan_file, result_file] {
            if path.is_relative() {
                *path = cwd.join(&*path);
            }
        }
    }
    if matches!(cli.command, Command::CodexWorkerPolicy) {
        if !matches!(cli.format, Format::Text) {
            return Err("codex-worker-policy prints TOML; omit --format".into());
        }
        write!(out, "{}", codex_worker::policy_template()?)?;
        return Ok(0);
    }
    if let Some(repo) = cli.repo {
        env::set_current_dir(repo)?;
    }
    if let Command::Metrics { store, command } = &cli.command {
        let git = match store {
            metrics::Location::Global => None,
            metrics::Location::Repository => Some(Git::current()?),
        };
        let summary = match command {
            MetricsCommand::Show => metrics::show(*store, git.as_ref())?,
            MetricsCommand::Clear => metrics::clear(*store, git.as_ref())?,
        };
        return emit(out, cli.format, &summary, |out| {
            writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
        })
        .map(|_| 0);
    }
    let git = Git::current()?;
    let format = cli.format;
    match cli.command {
        Command::CodexWorkerPolicy => unreachable!("handled without a checkout"),
        Command::Init => init(&git, format, out)?,
        Command::Setup { profile, guided } => {
            let selected = if guided {
                if !matches!(format, Format::Text) {
                    return Err("revkit setup --guided requires --format text; use setup --profile NAME for a noninteractive JSON command".into());
                }
                let Some(name) = runtime::setup_guided(&git, &mut io::stdin().lock(), out)? else {
                    writeln!(out, "Setup cancelled. No settings changed.")?;
                    return Ok(1);
                };
                name
            } else {
                runtime::setup(&git, profile)?
            };
            emit(
                out,
                format,
                &json!({"kind": "setup", "repository": git.root(), "profile": selected}),
                |out| {
                    let next = if guided {
                        "Run revkit doctor and revkit plan before reviewing your committed change."
                    } else {
                        "Run revkit review on a committed feature branch."
                    };
                    writeln!(
                        out,
                        "Trusted repository: {:?}; default profile: {selected}. {next}",
                        git.root()
                    )
                },
            )?;
        }
        Command::Doctor { runtime, base } => {
            let resolution = runtime::resolve(&git, runtime)?;
            return doctor(&git, &resolution, base.as_deref(), format, out);
        }
        Command::Plan {
            target,
            runtime,
            context,
            capacity_units,
        } => {
            let resolution = runtime::resolve(&git, runtime)?;
            let prepared = plan::prepare_review(&git, target.pin(&git)?, &target.requirements)?;
            let export = if context == Some(review::Context::Repository) {
                harness::install_interrupts()?;
                Some(git.preview_review_tree(&prepared.plan.comparison, &prepared.policy)?)
            } else {
                None
            };
            let readiness = ReviewReadiness::from_plan(&prepared.plan);
            let capacity = capacity_units
                .map(|budget| plan::capacity::inspect(&git, &prepared.plan, budget))
                .transpose()?;
            let mut value = serde_json::to_value(&prepared.plan)?;
            value["runtime"] = serde_json::to_value(&resolution)?;
            value["default_review_context"] = serde_json::to_value(resolution.default_context())?;
            value["input_binding"] = serde_json::to_value(receipt::InputBinding::capture(
                &prepared,
                &target.requirements,
            )?)?;
            value["review_readiness"] = serde_json::to_value(&readiness)?;
            if let Some(capacity) = &capacity {
                value["review_capacity"] = serde_json::to_value(capacity)?;
            }
            if let Some(export) = &export {
                value["repository_context_preview"] = serde_json::to_value(export)?;
            }
            emit(out, format, &value, |out| {
                text_plan(out, &prepared.plan, &readiness, false)?;
                if let Some(capacity) = &capacity {
                    capacity.text(out)?;
                }
                if let Some(export) = &export {
                    writeln!(
                        out,
                        "Repository context: tree {}; {} exported files, {} omitted.",
                        export.tree,
                        export.paths.len(),
                        export.omitted_files
                    )?;
                    for path in &export.paths {
                        writeln!(out, "  {path:?}")?;
                    }
                }
                text_runtime(out, &resolution)
            })?;
        }
        Command::UnitPlan { target, paths } => {
            let unit = plan::prepare_unit(&git, target.pin(&git)?, &target.requirements, &paths)?;
            let readiness = ReviewReadiness::from_unit(&unit.plan);
            let mut value = serde_json::to_value(&unit)?;
            value["review_readiness"] = serde_json::to_value(&readiness)?;
            emit(out, format, &value, |out| {
                writeln!(
                    out,
                    "Explicit review unit (planning only): {}",
                    unit.unit_sha256
                )?;
                writeln!(
                    out,
                    "Original comparison: {} selected paths; admission: {}; {} assigned to this unit; {} not assigned",
                    unit.full_selected_paths,
                    unit.full_admission.status,
                    unit.plan.unit.len(),
                    unit.unassigned_selected_paths.len()
                )?;
                writeln!(
                    out,
                    "Original input binding: {}",
                    serde_json::to_string(&unit.full_input_binding)?
                )?;
                text_plan(out, &unit.plan, &readiness, true)?;
                for path in &unit.unassigned_selected_paths {
                    writeln!(out, "{path:?}\tnot assigned to this unit")?;
                }
                writeln!(out, "No whole-comparison review or coverage verdict.")
            })?;
        }
        Command::UnitReview {
            target,
            paths,
            unit_sha256,
            runtime,
            trusted_local,
            timeout_seconds,
        } => {
            if !trusted_local {
                return Err("Unit review requires --trusted-local".into());
            }
            if runtime.profile.is_none() && (runtime.harness.is_none() || runtime.model.is_none()) {
                return Err(
                    "Select an explicit runtime profile or both --harness and --model".into(),
                );
            }
            let unit = plan::prepare_unit(&git, target.pin(&git)?, &target.requirements, &paths)?;
            let resolution = runtime::resolve(&git, runtime)?;
            let runtime = resolution
                .selected
                .as_ref()
                .ok_or("Unit runtime not configured")?;
            let result = unit_review::run(
                &git,
                unit,
                &unit_sha256,
                runtime,
                Duration::from_secs(timeout_seconds),
            )?;
            emit(out, format, &result, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
            })?;
            return Ok(result.status.exit_code());
        }
        Command::UnitResult { target, paths, run } => {
            let unit = plan::prepare_unit(&git, target.pin(&git)?, &target.requirements, &paths)?;
            let inspection = unit_review::inspect(&git, &unit, &run)?;
            emit(out, format, &inspection, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&inspection)?)
            })?;
            return Ok(inspection.exit_code());
        }
        Command::UnitCoverage { target, runs } => {
            let coverage =
                unit_review::coverage(&git, target.pin(&git)?, &target.requirements, &runs)?;
            emit(out, format, &coverage, |out| coverage.text(out))?;
        }
        Command::ChangeSummary { target } => {
            let comparison = target.pin(&git).map_err(|err| {
                format!("{err}; verify the intended commit refs with git rev-parse and obtain missing history explicitly")
            })?;
            let metadata = git.numstat(&comparison).map_err(|err| {
                format!("{err}; check Git supports --attr-source and the comparison objects are available locally")
            })?;
            let summary = change_summary::committed(&comparison, &metadata)?;
            emit(out, format, &summary, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&summary)?)
            })?;
        }
        Command::InspectResult {
            target,
            adapter,
            plan_file,
            result_file,
        } => {
            let inspection = native_result::inspect(
                &git,
                target.pin(&git)?,
                &target.requirements,
                adapter,
                &plan_file,
                &result_file,
            )?;
            emit(out, format, &inspection, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&inspection)?)
            })?;
            return Ok(if inspection.validation_complete { 0 } else { 3 });
        }
        Command::Review {
            target,
            runtime,
            trusted_local,
            run_checks,
            include_check_evidence,
            observations,
            timeout_seconds,
            idle_timeout_seconds,
            context,
            metrics,
        } => {
            let resolution = runtime::resolve(&git, runtime)?;
            if !trusted_local && !resolution.trusted {
                return Err("Repository not trusted yet. Run revkit setup once (only for a checkout you trust).".into());
            }
            let context = context.or_else(|| resolution.default_context());
            let Some(runtime) = &resolution.selected else {
                if matches!(format, Format::Sarif) {
                    eprintln!(
                        "Runtime unconfigured; run doctor or plan for settings and starter profile."
                    );
                } else {
                    emit(
                        out,
                        format,
                        &json!({"kind":"review_unconfigured","schema_version":SCHEMA_VERSION,"runtime":resolution}),
                        |out| text_runtime(out, &resolution),
                    )?;
                }
                return Ok(6);
            };
            let context = context.expect("selected runtime has a default review context");
            if include_check_evidence && context != review::Context::Repository {
                return Err("--include-check-evidence requires repository context".into());
            }
            if observations.is_some() && context != review::Context::Repository {
                return Err("--observations requires repository context".into());
            }
            let check_mode = if include_check_evidence {
                review::CheckMode::Share
            } else if run_checks {
                review::CheckMode::Run
            } else {
                review::CheckMode::Skip
            };
            if context == review::Context::Repository && runtime.adapter == runtime::Adapter::Omp {
                eprintln!(
                    "Note: OMP file tools are not confined to the exported tree. A read outside it, or of a URL, marks this review incomplete after the fact."
                );
            }
            if matches!(
                runtime.adapter,
                runtime::Adapter::Codex | runtime::Adapter::Antigravity
            ) {
                eprintln!(
                    "Note: The selected harness loads operator-approved startup configuration. Revkit checks observed tool activity after execution; it is not a sandbox."
                );
            }
            let start = Instant::now();
            let mut report = None;
            let result = (|| {
                harness::install_interrupts()?;
                let comparison = target.pin(&git)?;
                let observations = observations
                    .as_deref()
                    .map(|path| observation_context::Input::read(path, &comparison))
                    .transpose()?;
                if matches!(format, Format::Text) {
                    writeln!(
                        out,
                        "Reviewing {}..{}",
                        comparison.base.as_deref().unwrap_or("(empty tree)"),
                        comparison.head
                    )?;
                    writeln!(out, "Uncommitted changes are not reviewed.")?;
                    out.flush()?;
                } else {
                    eprintln!(
                        "Reviewing {}..{}",
                        comparison.base.as_deref().unwrap_or("(empty tree)"),
                        comparison.head
                    );
                    eprintln!("Uncommitted changes are not reviewed.");
                }
                let prepared = plan::prepare_review(&git, comparison, &target.requirements)?;
                report = Some(review::run(
                    &git,
                    prepared,
                    runtime,
                    review::Options {
                        timeout: timeout_seconds.map(Duration::from_secs),
                        idle_timeout: idle_timeout_seconds.map(Duration::from_secs),
                        check_mode,
                        context,
                        observations: observations.as_ref(),
                    },
                    &target.requirements,
                )?);
                let report = report.as_mut().expect("review returned a report");
                if include_check_evidence
                    && report
                        .repository_context
                        .as_ref()
                        .is_none_or(|context| context.check_evidence.is_none())
                {
                    eprintln!("No check evidence attachment recorded for a reviewer request.");
                }
                if observations.is_some()
                    && report
                        .repository_context
                        .as_ref()
                        .is_none_or(|context| context.observations.is_none())
                {
                    eprintln!(
                        "No operator observation attachment recorded for a reviewer request."
                    );
                }
                review::save(&git, report)?;
                show_report(out, format, report)?;
                Ok(report.exit_code())
            })();
            if resolution.metrics_enabled
                && let Err(err) = metrics::record(
                    &git,
                    &metrics,
                    runtime,
                    report.as_ref(),
                    start.elapsed().as_millis(),
                    result.as_ref().copied().unwrap_or(1),
                )
            {
                eprintln!("Warning: local metrics not recorded: {err}");
            }
            return result;
        }
        Command::Findings { id, run } => {
            let report = review::load(&git, run.as_deref())?;
            let findings: Vec<_> = report
                .findings
                .iter()
                .filter(|f| id.as_ref().is_none_or(|id| *id == f.id))
                .collect();
            if findings.is_empty() && id.is_some() {
                return Err("No anchored finding with that ID in this review".into());
            }
            if matches!(format, Format::Sarif) {
                write_json(out, &report.sarif(id.as_deref()))?;
            } else {
                emit(
                    out,
                    format,
                    &json!({"kind": "findings", "schema_version": SCHEMA_VERSION, "run_id": report.run_id,
                    "head": report.comparison.head, "status": report.status,
                    "coverage": report.coverage, "reasons": report.reasons, "findings": findings,
                    "runtime": report.runtime, "model": report.model, "provider": report.provider,
                    "usage": report.usage, "estimated_cost_usd": report.estimated_cost_usd}),
                    |out| {
                        writeln!(out, "Review {} ({})", report.run_id, report.status.name())?;
                        if id.is_none() {
                            writeln!(out, "Head: {}", report.comparison.head)?;
                            text_review_runtime(out, &report)?;
                            text_review_coverage(out, &report)?;
                        }
                        if findings.is_empty() {
                            writeln!(out, "No anchored findings.")?;
                        }
                        for finding in findings {
                            text_finding(out, finding)?;
                        }
                        Ok(())
                    },
                )?;
            }
        }
        Command::Lifecycle {
            before,
            after,
            requirements,
        } => {
            let before = review::load(&git, Some(&before))?;
            let after = review::load(&git, Some(&after))?;
            let comparison = lifecycle::compare(&git, &before, &after, &requirements)?;
            emit(out, format, &comparison, |out| comparison.render(out))?;
        }
        Command::Panel {
            first,
            second,
            requirements,
        } => {
            let first = review::load(&git, Some(&first))?;
            let second = review::load(&git, Some(&second))?;
            if first.comparison != second.comparison || first.input_binding != second.input_binding
            {
                return Err("Panel inspection requires identical pinned review inputs".into());
            }
            let comparison = lifecycle::compare(&git, &first, &second, &requirements)?;
            let lanes: Vec<_> = [&first, &second]
                .iter()
                .map(|report| {
                    json!({
                        "run_id": report.run_id, "runtime":report.runtime,
                        "model":report.model, "provider":report.provider, "status":report.status,
                        "exit_code": report.exit_code(), "coverage":report.coverage,
                        "findings":report.findings.len(), "usage":report.usage
                    })
                })
                .collect();
            let result = json!({"kind":"saved_panel","schema_version":SCHEMA_VERSION,
                "head":first.comparison.head,"lanes":lanes,"comparison":comparison,
                "independence":"unverified","combined_verdict":null});
            emit(out, format, &result, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
            })?;
        }
        Command::Disposition { command } => match command {
            DispositionCommand::Record { target, request } => {
                let item =
                    disposition::record(&git, target.pin(&git)?, &target.requirements, request)?;
                let result = json!({"kind":"disposition", "schema_version":SCHEMA_VERSION, "observation":item, "authenticated":false, "changes_review_verdict":false});
                emit(out, format, &result, |out| {
                    writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
                })?;
            }
            DispositionCommand::Show {
                target,
                run,
                finding,
            } => {
                let records = disposition::show(
                    &git,
                    target.pin(&git)?,
                    &target.requirements,
                    &run,
                    &finding,
                )?;
                let result = json!({"kind":"dispositions", "schema_version":SCHEMA_VERSION, "observations":records, "authenticated":false, "changes_review_verdict":false});
                emit(out, format, &result, |out| {
                    writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
                })?;
            }
        },
        Command::Group { run, members } => {
            let report = review::load(&git, Some(&run))?;
            let result = lifecycle::group(&report, &members)?;
            emit(out, format, &result, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
            })?;
        }
        Command::Rounds { runs, requirements } => {
            let result = lifecycle::rounds(&git, &runs, &requirements)?;
            emit(out, format, &result, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
            })?;
        }
        Command::Debug { command } => {
            let result = match command {
                DebugCommand::Capture { run, ttl_seconds } => {
                    let report = review::load(&git, Some(&run))?;
                    json!({"kind":"debug_capture","schema_version":SCHEMA_VERSION,"entry":debug_records::capture(&git, &report, ttl_seconds)?})
                }
                DebugCommand::Show => {
                    let (entries, removed) = debug_records::list(&git)?;
                    json!({"kind":"debug","schema_version":SCHEMA_VERSION,"entries":entries,"expired_removed":removed})
                }
            };
            emit(out, format, &result, |out| {
                writeln!(out, "{}", serde_json::to_string_pretty(&result)?)
            })?;
        }
        Command::Rules {
            command: RulesCommand::Explain { path, run },
        } => {
            let report = review::load(&git, run.as_deref())?;
            let path = git.relative_path(&path)?;
            let rule_ids = report
                .effective_rules
                .get(&path)
                .ok_or("Path was not assigned in this review")?;
            let rules: Vec<_> = rule_ids
                .iter()
                .map(|id| {
                    report
                        .rules
                        .iter()
                        .find(|rule| rule.id == *id)
                        .ok_or("Local report is missing an effective rule")
                })
                .collect::<std::result::Result<_, _>>()?;
            emit(
                out,
                format,
                &json!({"kind": "rules", "schema_version": SCHEMA_VERSION, "run_id": report.run_id,
                "trusted_base": report.trusted_base, "path": path, "rules": rules}),
                |out| {
                    writeln!(out, "Rules for {path:?} in {}", report.run_id)?;
                    for rule in rules {
                        writeln!(
                            out,
                            "{} ({:?}, {} bytes)\n{}",
                            rule.id,
                            rule.source,
                            rule.body.len(),
                            rule.body
                        )?;
                    }
                    Ok(())
                },
            )?;
        }
        Command::Receipt {
            command: ReceiptCommand::Export { run },
        } => {
            let receipt = receipt::export(review::load(&git, run.as_deref())?)?;
            write_json(out, &receipt)?;
        }
        Command::Receipt {
            command: ReceiptCommand::Restamp { target, receipt },
        } => {
            let bytes = receipt::open_receipt(&receipt)?.ok_or("No source receipt found")?;
            let prepared = receipt::prepare_for_receipt(
                &git,
                Some(&bytes),
                target.pin(&git)?,
                &target.requirements,
            )?;
            let result = receipt::restamp(&git, &bytes, &prepared, &target.requirements)?;
            write_json(out, &result)?;
        }
        Command::Receipt {
            command:
                ReceiptCommand::Attach {
                    target,
                    receipt,
                    notes_ref,
                },
        } => {
            let bytes = receipt::open_receipt(&receipt)?;
            let prepared = receipt::prepare_for_receipt(
                &git,
                bytes.as_deref(),
                target.pin(&git)?,
                &target.requirements,
            )?;
            let result = receipt::verify(
                &git,
                bytes.as_deref(),
                &prepared,
                &target.requirements,
                None,
            )?;
            let attached = matches!(result.exit_code, 0 | 2);
            if attached {
                git.attach_receipt(
                    &notes_ref,
                    &result.head,
                    bytes.as_deref().expect("verified receipt"),
                )?;
            }
            emit(
                out,
                format,
                &json!({"kind":"receipt_attachment", "schema_version":SCHEMA_VERSION,
                "attached":attached,"notes_ref":notes_ref,"verification":result}),
                |out| {
                    if attached {
                        writeln!(
                            out,
                            "Attached receipt for {} to {notes_ref:?}; recorded review: {}",
                            result.head,
                            result.recorded_status.unwrap_or("unknown")
                        )
                    } else {
                        writeln!(out, "Not attached: {}", result.reason)
                    }
                },
            )?;
            return Ok(result.exit_code);
        }
        Command::Verify {
            target,
            receipt,
            notes_ref,
            observations,
        } => {
            let comparison = target.pin(&git)?;
            let bytes = if let Some(path) = receipt {
                receipt::open_receipt(&path)?
            } else {
                git.receipt_note(
                    notes_ref.as_deref().ok_or("Select a receipt source")?,
                    &comparison.head,
                    receipt::MAX_BYTES as u64,
                )?
            };
            let prepared = receipt::prepare_for_receipt(
                &git,
                bytes.as_deref(),
                comparison,
                &target.requirements,
            )?;
            let result = receipt::verify(
                &git,
                bytes.as_deref(),
                &prepared,
                &target.requirements,
                observations.as_deref(),
            )?;
            emit(out, format, &result, |out| {
                writeln!(
                    out,
                    "{}: {} (head {})",
                    result.status, result.reason, result.head
                )?;
                if let Some(status) = result.recorded_status {
                    writeln!(out, "Recorded review: {status}")?;
                }
                if let Some(status) = result.observation_content {
                    writeln!(out, "Operator observation content: {status}")?;
                }

                if result.restamped {
                    writeln!(
                        out,
                        "Restamped from reviewed head {} (no rerun)",
                        result.reviewed_head.as_deref().expect("restamped evidence")
                    )?;
                }
                writeln!(
                    out,
                    "Unsigned evidence; producer authentication not performed."
                )
            })?;
            return Ok(result.exit_code);
        }
        Command::Metrics { .. } => unreachable!("metrics handled before repository discovery"),
        Command::R05Evidence { .. } => unreachable!("evidence handled before repository discovery"),
        Command::WorktreeSummary { .. } => {
            unreachable!("worktree summary handled before repository discovery")
        }
        Command::CoverageSummary { .. } => {
            unreachable!("coverage summary handled before repository discovery")
        }
        Command::CiEvidence { .. } => {
            unreachable!("CI evidence handled before repository discovery")
        }
        Command::PrEvidence { .. } => {
            unreachable!("PR evidence handled before repository discovery")
        }
        Command::ArtifactVerify { .. } => {
            unreachable!("artifact verification handled before repository discovery")
        }
        Command::QualityReport { .. } => {
            unreachable!("quality report handled before repository discovery")
        }
    }
    Ok(0)
}

fn init(git: &Git, format: Format, out: &mut impl Write) -> Result<()> {
    let dir = git.root().join(".revkit");
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&dir)?.is_dir() => {}
        Err(err) => return Err(err.into()),
    }
    let mut paths = Vec::new();
    for (path, contents) in [
        (policy::CONFIG_PATH, policy::DEFAULT_CONFIG),
        (
            ".revkit/policy.toml",
            "# Denied paths are never supplied to reviewers or checks.\ndeny = []\n",
        ),
    ] {
        let file = git.root().join(path);
        let status = match fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() => "existing",
            Ok(_) => return Err(format!("Refusing to use non-regular setup path {path}").into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut draft = tempfile::NamedTempFile::new_in(&dir)?;
                draft.write_all(contents.as_bytes())?;
                draft.persist_noclobber(file)?;
                "created"
            }
            Err(err) => return Err(err.into()),
        };
        paths.push((path, status));
    }
    emit(
        out,
        format,
        &json!({"kind": "init", "schema_version": SCHEMA_VERSION,
        "files": paths.iter().map(|(path, status)| json!({"path": path,"status": status})).collect::<Vec<_>>(),
        "next": "Commit the setup on the trusted base before reviewing against it"}),
        |out| {
            for (path, status) in paths {
                writeln!(out, "{status}: {path}")?;
            }
            writeln!(
                out,
                "Commit setup on the trusted base before reviewing against it."
            )
        },
    )
}

fn doctor(
    git: &Git,
    runtime: &runtime::Resolution,
    base: Option<&str>,
    format: Format,
    out: &mut impl Write,
) -> Result<u8> {
    let pinned = base.map(|rev| git.resolve_commit(rev)).transpose()?;
    let policy = plan::policy_at_review(git, pinned.as_deref())?;
    let executable = runtime
        .selected
        .as_ref()
        .and_then(|selected| harness::available_executable(&selected.executable));
    let worker_policy = runtime
        .selected
        .as_ref()
        .and_then(|selected| selected.codex_worker_policy_sha256.as_deref())
        .map(codex_worker::admit);
    let worker_error = worker_policy.and_then(std::result::Result::err);
    let ready = cfg!(unix) && executable.is_some() && worker_error.is_none();
    let legacy_unit_limits_supported = policy.legacy_unit_limits_supported;
    let mut report = json!({"kind": "doctor", "schema_version": SCHEMA_VERSION, "ready": ready,
        "git_root": git.root(), "trusted_base": pinned, "check_names": policy.checks.keys().collect::<Vec<_>>(),
        "legacy_unit_limits_supported": legacy_unit_limits_supported,
        "trust_mode": "trusted_local", "confinement": false, "harness": runtime.selected.as_ref().map(|s| s.adapter.harness_name()), "executable": executable,
        "requested_model": runtime.selected.as_ref().and_then(|selected| selected.model.as_deref()), "profile_checked": false, "runtime":runtime,
        "default_review_context": runtime.default_context(), "account_access": "unverified",
        "launch_limits": runtime.selected.as_ref().map(|selected| selected.adapter.local_limits())});
    if let Some(result) = worker_policy {
        report["codex_worker_policy"] = json!({"ready": result.is_ok(), "reason": worker_error});
    }
    emit(out, format, &report, |out| {
        writeln!(out, "Git worktree: {:?}", git.root())?;
        writeln!(
            out,
            "Trusted policy: {}; {} configured checks",
            pinned
                .as_deref()
                .unwrap_or("built-in defaults (pass --base to validate repository policy)"),
            policy.checks.len()
        )?;
        if !legacy_unit_limits_supported {
            writeln!(
                out,
                "The trusted-base byte limit is supported for automatic review, but exceeds the legacy manual-unit ceiling (120 KiB)."
            )?;
        }
        text_runtime(out, runtime)?;
        if ready {
            let selected = runtime.selected.as_ref().expect("ready runtime");
            writeln!(
                out,
                "Local executable check passed for {}: {executable:?}",
                selected.adapter.harness_name()
            )?;
        } else if (!cfg!(unix) || executable.is_none()) && runtime.selected.is_some() {
            writeln!(
                out,
                "Reviewer unavailable: a configured executable and Unix process supervision are required. Put the selected CLI on PATH or rerun revkit setup --guided with its absolute path."
            )?;
        }
        if let Some(reason) = worker_error {
            writeln!(out, "{reason}")?;
        } else if worker_policy.is_some() {
            writeln!(
                out,
                "Managed Codex policy matches. Effective policy and MCP status are checked at review launch."
            )?;
        }
        if let Some(selected) = &runtime.selected {
            writeln!(out, "{}", selected.adapter.local_limits())?;
        }
        writeln!(
            out,
            "Trusted-local only; no confinement. Harness capabilities are checked at launch. No sign-in or model checks performed; account access and billing are unverified."
        )
    })?;
    Ok(if ready { 0 } else { 6 })
}

fn text_runtime(out: &mut dyn Write, runtime: &runtime::Resolution) -> io::Result<()> {
    if let Some(selected) = &runtime.selected {
        writeln!(out, "Runtime: {}", serde_json::to_string(selected)?)?;
        if let Some(context) = runtime.default_context() {
            writeln!(
                out,
                "Default review context: {}",
                runtime::context_description(context)
            )?;
        }
    } else {
        writeln!(
            out,
            "Runtime unconfigured. Global settings: {:?}; repository settings: {:?}",
            runtime.global_settings, runtime.repository_settings
        )?;
        writeln!(
            out,
            "Choose a reviewer with revkit setup --guided, or use these suggested global settings (not written):\n{}",
            runtime.starter.unwrap_or_default()
        )?;
    }
    Ok(())
}

/// Display-only guidance; deliberately outside the receipt-bound Plan.
#[derive(Serialize)]
struct ReviewReadiness {
    selected_paths: usize,
    model_admitted_paths: usize,
    selected_not_admitted: usize,
    context_only_paths: usize,
    excluded_entries: usize,
    generated_excluded_paths: Vec<String>,
    recovery: Vec<&'static str>,
}

impl ReviewReadiness {
    fn from_plan(plan: &Plan) -> Self {
        Self::with_recovery(
            plan,
            &[
                "Retain the full comparison; automatically planned units cover only their assigned paths. Unassigned paths remain unsettled.",
                "A single over-limit commit still needs another review method or genuinely smaller logical changes. Independent commit reviews do not establish full coverage of this comparison; do not remove paths, rules or requirements merely to fit.",
            ],
        )
    }

    fn from_unit(plan: &Plan) -> Self {
        Self::with_recovery(
            plan,
            &[
                "Retain this refused unit. Select a smaller logical set of eligible files in a new unit plan against the same original comparison.",
                "All original context-only entries and policy still apply. A single over-limit file needs another review method; unit planning is not full-comparison review coverage.",
            ],
        )
    }

    fn with_recovery(plan: &Plan, steps: &[&'static str]) -> Self {
        let selected_paths = plan.unit.len();
        let model_admitted_paths = match &plan.capacity {
            Some(capacity) => capacity.units.iter().map(|unit| unit.paths.len()).sum(),
            None if plan.admission.status == "admitted" => selected_paths,
            None => 0,
        };
        let mut context_only_paths = 0;
        let mut excluded_entries = 0;
        let mut generated_excluded_paths = Vec::new();
        for file in &plan.files {
            match file.scope {
                Selection::Selected => {}
                Selection::ContextOnly { .. } => context_only_paths += 1,
                Selection::Excluded { reason } => {
                    excluded_entries += 1;
                    if reason == "generated"
                        && let Some(path) = &file.path
                    {
                        generated_excluded_paths.push(path.clone());
                    }
                }
            }
        }
        let mut recovery = Vec::new();
        if plan.admission.status == "over_limit" {
            for reason in &plan.admission.reasons {
                match *reason {
                    "file_limit" => recovery.push(
                        "Too many selected and context-only entries for one review request.",
                    ),
                    "changed_line_limit" => recovery.push(
                        "The changed-line budget was exceeded, including context-only patches.",
                    ),
                    "prompt_byte_limit" => recovery.push(
                        "The request-byte budget was exceeded; patches, rules, requirements and annotation overhead share this budget.",
                    ),
                    "classification_limit" => recovery.push(
                        "At least one entry could not be classified within the bounded inspection limit.",
                    ),
                    "single_path_limit" => recovery.push(
                        "At least one selected path cannot fit even in a request by itself.",
                    ),
                    "unit_budget" => recovery.push(
                        "The maximum of eight automatic review units has been reached.",
                    ),
                    "requirements_byte_limit" => recovery.push(
                        "The requirements and review contract already exceed the trusted-base request-byte budget; no file-level partition can fit.",
                    ),
                    _ => {}
                }
            }
            recovery.extend_from_slice(steps);
            if plan.admission.reasons.iter().any(|reason| {
                matches!(
                    *reason,
                    "file_limit" | "changed_line_limit" | "prompt_byte_limit"
                )
            }) {
                recovery.push("Use plan --capacity-units to identify expensive paths. For future comparisons, set bounded [limits] in .revkit/config.toml on the trusted base, and declare independently verified generated derivatives in [scope] generated. Excluded output is not reviewed; verify it separately.");
            }
            if plan.capacity.is_some()
                && plan.admission.max_changed_lines == 1500
                && plan.admission.max_prompt_bytes == 49152
            {
                recovery.push("These are the 0.3.1 scaffolded limits. If they were not intentional overrides, remove the old limit values in a trusted-base commit to use the new defaults.");
            }
        }
        Self {
            selected_paths,
            model_admitted_paths,
            selected_not_admitted: selected_paths - model_admitted_paths,
            context_only_paths,
            excluded_entries,
            generated_excluded_paths,
            recovery,
        }
    }
}

fn text_plan(
    out: &mut dyn Write,
    plan: &Plan,
    readiness: &ReviewReadiness,
    explicit_unit: bool,
) -> io::Result<()> {
    writeln!(
        out,
        "Comparison: {}..{}",
        plan.comparison.base.as_deref().unwrap_or("(empty tree)"),
        plan.comparison.head
    )?;
    writeln!(
        out,
        "Trusted policy: {}",
        plan.trusted_base.as_deref().unwrap_or("built-in defaults")
    )?;
    writeln!(
        out,
        "Tier: {}; unit: {} selected; admission: {}",
        plan.tier,
        plan.unit.len(),
        plan.admission.status
    )?;
    writeln!(
        out,
        "Model scope: {} of {} selected paths admitted; {} not admitted; {} context-only; {} excluded entries. No review performed.",
        readiness.model_admitted_paths,
        readiness.selected_paths,
        readiness.selected_not_admitted,
        readiness.context_only_paths,
        readiness.excluded_entries
    )?;
    if !readiness.generated_excluded_paths.is_empty() {
        writeln!(
            out,
            "Generated artifacts: {} excluded from model review; verify their output separately. See excluded: generated entries.",
            readiness.generated_excluded_paths.len()
        )?;
    }
    let admission = &plan.admission;
    if let Some(capacity) = &plan.capacity {
        writeln!(out, "Automatic review units: {}", capacity.units.len())?;
        for (index, unit) in capacity.units.iter().enumerate() {
            writeln!(
                out,
                "  Unit {}: {} selected paths; {} request bytes; {} changed lines",
                index + 1,
                unit.paths.len(),
                unit.admission.prompt_bytes.unwrap_or(0),
                unit.admission.changed_lines.unwrap_or(0)
            )?;
            if capacity.units.len() > 1 {
                for path in &unit.paths {
                    writeln!(out, "    {path:?}")?;
                }
            }
        }
        for path in &capacity.unassigned_selected_paths {
            writeln!(out, "  Not admitted: {path:?}")?;
        }
    }
    if plan
        .capacity
        .as_ref()
        .is_some_and(|capacity| capacity.units.len() > 1)
    {
        writeln!(
            out,
            "Per-request limits: {} entries (selected + context-only), {} changed lines, {} bytes (before harness context; not a token budget)",
            admission.max_files, admission.max_changed_lines, admission.max_prompt_bytes
        )?;
    } else {
        writeln!(
            out,
            "Limits: {} of {} request entries (selected + context-only); changed lines {} / {}; request bytes {} / {} (before harness context; not a token budget)",
            readiness.selected_paths + readiness.context_only_paths,
            admission.max_files,
            admission
                .changed_lines
                .map_or_else(|| "not computed".to_owned(), |n| n.to_string()),
            admission.max_changed_lines,
            admission
                .prompt_bytes
                .map_or_else(|| "not computed".to_owned(), |n| n.to_string()),
            admission.max_prompt_bytes
        )?;
    }
    for reason in &plan.admission.reasons {
        writeln!(out, "  {reason}")?;
    }
    for step in &readiness.recovery {
        writeln!(out, "  Recovery: {step}")?;
    }
    writeln!(
        out,
        "Effective rules: {} ({} bytes)",
        plan.rules.len(),
        plan.rule_bytes
    )?;
    for rule in &plan.rules {
        writeln!(out, "  {} from {:?}", rule.id, rule.source)?;
    }
    for file in &plan.files {
        if let Some(path) = &file.path {
            write!(out, "{path:?}")?;
        } else if let Some(hex) = &file.path_bytes_hex {
            write!(out, "<path bytes: {hex}>")?;
        } else {
            write!(out, "<withheld path>")?;
        }
        match file.scope {
            Selection::Selected => {
                write!(out, "\tselected")?;
                if let Some(ids) = file
                    .path
                    .as_ref()
                    .and_then(|path| plan.effective_rules.get(path))
                    && !ids.is_empty()
                {
                    write!(out, " ({})", ids.join(", "))?;
                }
                writeln!(out)?;
            }
            Selection::Excluded { reason } => writeln!(out, "\texcluded: {reason}")?,
            Selection::ContextOnly { reason } => writeln!(out, "\tcontext only: {reason}")?,
        }
    }
    for check in &plan.checks {
        if explicit_unit {
            writeln!(
                out,
                "Inherited check: {} (not runnable by this unit)",
                check.name
            )?;
        } else {
            writeln!(out, "Planned check: {} (requires --run-checks)", check.name)?;
        }
    }
    Ok(())
}

fn text_review_runtime(out: &mut dyn Write, report: &Report) -> io::Result<()> {
    if let Some(runtime) = &report.runtime {
        writeln!(out, "Selected runtime: {}", serde_json::to_string(runtime)?)?;
    }
    writeln!(
        out,
        "Observed provider/model: {:?} / {:?}",
        report.provider, report.model
    )?;
    if let Some(cost) = report.estimated_cost_usd {
        writeln!(out, "Estimated usage cost (not billed): USD {cost:.9}")?;
    }
    Ok(())
}

fn show_report(out: &mut impl Write, format: Format, report: &Report) -> Result<()> {
    if matches!(format, Format::Sarif) {
        return write_json(out, &report.sarif(None));
    }
    emit(out, format, report, |out| {
        writeln!(
            out,
            "Review {}: {} (exit {})",
            report.run_id,
            report.status.name(),
            report.exit_code()
        )?;
        writeln!(
            out,
            "Trust: trusted-local; no confinement. Head: {}",
            report.comparison.head
        )?;
        text_review_runtime(out, report)?;
        if let Some(context) = &report.repository_context {
            writeln!(
                out,
                "Context: repository tree {}; {} files exported, {} omitted; {} read-only tool calls, {} refused",
                context.tree,
                context.exported_files,
                context.omitted_files,
                context.tool_calls,
                context.denied_tool_calls
            )?;
            if let Some(evidence) = &context.check_evidence {
                writeln!(
                    out,
                    "Check evidence shared: {} checks, {} bytes (SHA-256 {})",
                    evidence.check_count, evidence.bytes, evidence.sha256
                )?;
            }
            if let Some(binding) = &context.observations {
                writeln!(
                    out,
                    "Operator observations shared: {} observations, {} bytes (SHA-256 {})",
                    binding.observation_count, binding.bytes, binding.sha256
                )?;
            }
        }
        if let Some(units) = &report.unit_runs {
            let completed = units
                .iter()
                .filter(|unit| {
                    matches!(
                        unit.status,
                        Some(review::RunStatus::Clean | review::RunStatus::Findings)
                    )
                })
                .count();
            writeln!(out, "Review units: {completed}/{} completed", units.len())?;
            for (index, unit) in units.iter().enumerate() {
                writeln!(
                    out,
                    "  Unit {}: {} ({} paths)",
                    index + 1,
                    unit.status.map_or("not_run", review::RunStatus::name),
                    unit.paths.len()
                )?;
            }
        }
        write!(out, "Harness token counters (not billing or quota):")?;
        if let Some(usage) = report.usage.as_ref().and_then(|usage| usage.as_object()) {
            for (name, count) in usage {
                write!(out, " {name}={count}")?;
            }
        } else {
            write!(out, " not reported")?;
        }
        writeln!(out)?;
        text_review_coverage(out, report)?;
        for check in &report.checks {
            writeln!(out, "Check {}: {}", check.name, check.status)?;
        }
        for finding in &report.findings {
            text_finding(out, finding)?;
        }
        for lead in &report.leads {
            writeln!(out, "Unanchored lead {:?}: {:?}", lead.path, lead.note)?;
        }
        if let Some(entries) = report.exclusions.as_array() {
            for entry in entries {
                let path = entry["path"]
                    .as_str()
                    .or_else(|| entry["path_bytes_hex"].as_str())
                    .unwrap_or("<withheld path>");
                let reason = entry["scope"]["reason"].as_str().unwrap_or("unspecified");
                writeln!(out, "  Not assigned {path:?}: {reason}")?;
            }
        }
        Ok(())
    })
}

fn text_review_coverage(out: &mut dyn Write, report: &Report) -> io::Result<()> {
    let settled = report
        .coverage
        .values()
        .filter(|status| status.starts_with("settled_"))
        .count();
    writeln!(
        out,
        "Coverage: {settled}/{} paths settled",
        report.coverage.len()
    )?;
    for (path, status) in &report.coverage {
        writeln!(out, "  {path:?}: {status}")?;
    }
    for reason in &report.reasons {
        writeln!(out, "  {reason:?}")?;
    }
    Ok(())
}

fn text_finding(out: &mut dyn Write, finding: &review::Finding) -> io::Result<()> {
    writeln!(
        out,
        "{} {}:{} ({}) {} {:?}",
        finding.severity.name(),
        finding.path.escape_debug(),
        finding.line,
        finding.side.name(),
        finding.id,
        finding.note
    )
}

fn emit(
    out: &mut impl Write,
    format: Format,
    value: &impl Serialize,
    text: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> Result<()> {
    match format {
        Format::Text => Ok(text(out)?),
        Format::Json => write_json(out, value),
        Format::Sarif => Err("Unsupported output format".into()),
    }
}

fn write_json(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out)?;
    Ok(())
}

fn error(out: &mut impl Write, format: Format, code: &str, message: &str) -> ExitCode {
    match format {
        Format::Text => eprintln!("{message}"),
        _ => {
            if write_json(
                out,
                &json!({"kind": "error", "schema_version": SCHEMA_VERSION,
                "error": {"code": code, "message": message}}),
            )
            .is_err()
            {
                eprintln!("Cannot write result");
            }
        }
    }
    ExitCode::FAILURE
}

fn requested_format(args: &[OsString]) -> Format {
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next().and_then(|arg| arg.to_str()) {
        let value = match arg {
            "--" => break,
            "--format" => args.next().and_then(|arg| arg.to_str()),
            arg => arg.strip_prefix("--format="),
        };
        match value {
            Some("json") => return Format::Json,
            Some("sarif") => return Format::Sarif,
            _ => {}
        }
    }
    Format::Text
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().collect();
    #[cfg(unix)]
    if args
        .get(1)
        .is_some_and(|arg| arg == codex_worker::READER_ENTRY)
    {
        return if args.len() == 3
            && harness::serve_codex_repository(std::path::Path::new(&args[2])).is_ok()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let requested = requested_format(&args);
    let mut out = io::stdout().lock();
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) if err.exit_code() == 0 => {
            if matches!(requested, Format::Json) {
                return match write_json(
                    &mut out,
                    &json!({"kind": "help", "schema_version": SCHEMA_VERSION, "text": err.to_string()}),
                ) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(_) => ExitCode::FAILURE,
                };
            }
            err.exit();
        }
        Err(err) => return error(&mut out, requested, "invalid_arguments", &err.to_string()),
    };
    let format = cli.format;
    match run(cli, &mut out) {
        Ok(code) => ExitCode::from(code),
        Err(err) => error(&mut out, format, "request_failed", &err.to_string()),
    }
}
