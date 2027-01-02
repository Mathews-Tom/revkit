use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::runtime::{Adapter, NativeInventory, Resolved};

#[cfg(unix)]
#[path = "antigravity_adapter.rs"]
mod antigravity_adapter;
#[cfg(unix)]
#[path = "codex_adapter.rs"]
mod codex_adapter;

#[cfg(unix)]
pub(crate) fn serve_codex_repository(root: &Path) -> std::io::Result<()> {
    codex_adapter::read_bridge(root)
}

#[cfg(unix)]
struct NativeTurn<'a> {
    stdout: &'a [u8],
    stderr: &'a [u8],
    success: bool,
    failure: Option<&'static str>,
    model: &'a str,
    directory: &'a Path,
    repository: bool,
    version: &'a str,
}

const CLAUDE_SYSTEM_PROMPT: &str = "Follow all applicable policies. For this review, use only the supplied review request and return only the requested JSON.";
const CLAUDE_REPOSITORY_SYSTEM_PROMPT: &str = "Follow all applicable policies. For this review, use only the supplied review request and the files under the working directory, and return only the requested JSON as the structured result.";
/// The completion the review request describes. A reviewer that has used
/// tools tends to wrap its answer in prose; Claude Code takes the answer
/// through its structured-result tool instead. Typed validation still decides
/// what is accepted.
const CLAUDE_COMPLETION_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["complete","verdicts"],"properties":{"complete":{"type":"boolean"},"verdicts":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["path","verdict","findings"],"properties":{"path":{"type":"string"},"verdict":{"enum":["clean","finding"]},"findings":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["severity","anchor_id","note"],"properties":{"severity":{"enum":["P0","P1","P2","P3"]},"anchor_id":{"type":"string"},"note":{"type":"string"}}}}}}}}}"#;

/// Captured output bound when the reviewer may read files: tool results
/// (file contents) travel through the event stream.
const REPOSITORY_OUTPUT_CAP: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Complete,
    Incomplete,
    Unavailable,
    NotStarted,
}

#[derive(Debug)]
pub(crate) struct Execution {
    pub(crate) status: Status,
    pub(crate) final_text: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) usage: Option<serde_json::Value>,
    pub(crate) estimated_cost_usd: Option<f64>,
    pub(crate) reason: Option<String>,
    pub(crate) harness_version: Option<String>,
    pub(crate) native_inventory: Option<NativeInventory>,
    /// Permitted read-only tool calls the harness reported.
    pub(crate) tool_calls: usize,
    /// Tool calls the harness itself refused (outside its confinement).
    pub(crate) denied_tool_calls: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum StopReason {
    Interrupted,
    Deadline,
}

impl StopReason {
    pub(crate) fn before_dispatch(self) -> &'static str {
        match self {
            Self::Interrupted => "Review cancelled by operator interrupt before reviewer dispatch.",
            Self::Deadline => "Shared review timeout elapsed before reviewer dispatch.",
        }
    }

    fn during_process(self) -> &'static str {
        match self {
            Self::Interrupted => "Process cancelled by operator interrupt.",
            Self::Deadline => "Process exceeded its execution timeout.",
        }
    }
}

pub(crate) fn stop_reason(deadline: Option<Instant>) -> Option<StopReason> {
    if interrupted() {
        Some(StopReason::Interrupted)
    } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Some(StopReason::Deadline)
    } else {
        None
    }
}

pub(crate) fn progress(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    use std::sync::{LazyLock, mpsc};

    static SENDER: LazyLock<mpsc::SyncSender<String>> = LazyLock::new(|| {
        let (sender, receiver) = mpsc::sync_channel::<String>(8);
        // A slow or disconnected diagnostic sink must not block process
        // supervision or shutdown. Never join this best-effort writer.
        let _ = std::thread::Builder::new()
            .name("revkit-progress".into())
            .spawn(move || {
                #[cfg(unix)]
                let mut sink = {
                    use std::os::fd::AsFd;
                    // Use an owned close-on-exec descriptor, not a held
                    // lock on the process-wide stderr handle.
                    let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() else {
                        return;
                    };
                    std::fs::File::from(fd)
                };
                #[cfg(not(unix))]
                let mut sink = std::io::stderr();
                while let Ok(message) = receiver.recv() {
                    if writeln!(sink, "{message}").is_err() {
                        break;
                    }
                }
            });
        sender
    });
    let _ = SENDER.try_send(message.to_string());
}

impl Execution {
    fn unavailable(reason: &str) -> Self {
        Self {
            status: Status::Unavailable,
            final_text: None,
            model: None,
            provider: None,
            usage: None,
            estimated_cost_usd: None,
            reason: Some(reason.to_owned()),
            harness_version: None,
            native_inventory: None,
            tool_calls: 0,
            denied_tool_calls: 0,
        }
    }

    fn not_started(reason: &str) -> Self {
        Self {
            status: Status::NotStarted,
            ..Self::unavailable(reason)
        }
    }
}

/// Run one fresh reviewer session. Only `workspace` enables reviewed-tree
/// reads; each adapter applies its own launch and tool-audit policy.
pub(crate) fn run(
    runtime: &Resolved,
    checkout: &Path,
    prompt: &str,
    deadline: Option<Instant>,
    progress: bool,
    idle_timeout: Option<Duration>,
    workspace: Option<&Path>,
) -> Execution {
    #[cfg(unix)]
    {
        unix::run(
            runtime,
            checkout,
            prompt,
            deadline,
            progress,
            idle_timeout,
            workspace,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (
            runtime,
            checkout,
            prompt,
            deadline,
            progress,
            idle_timeout,
            workspace,
        );
        Execution::unavailable(
            "Reviewer process-group supervision is unavailable on this platform.",
        )
    }
}

/// Whether a tool-supplied path stays inside `root` when resolved lexically.
/// URLs, home shorthands and any escape through `..` are outside.
fn inside(root: &Path, value: &str) -> bool {
    use std::path::Component;

    if value.is_empty() || value.contains("://") || value.starts_with('~') {
        return false;
    }
    let path = Path::new(value);
    let relative = if path.is_absolute() {
        match path.strip_prefix(root) {
            Ok(relative) => relative,
            Err(_) => return false,
        }
    } else {
        path
    };
    let mut depth = 0_usize;
    for component in relative.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

/// Whether one OMP `path` argument names only locations inside `root`.
/// Nothing confines OMP's file tools, and OMP rewrites what it is given before
/// resolving it: a leading `@` or `:`, quotes, `~`, escapes, `file:` and bare
/// web addresses, comma and space lists, brace alternatives. So this accepts a
/// conservative spelling instead of rejecting known escapes: `;`-separated
/// entries, each a relative path or glob (or an absolute one under `root`)
/// without `..`, with an optional line selector. Anything else is outside.
fn omp_inside(root: &Path, value: &str) -> bool {
    value.split(';').all(|entry| {
        let entry = entry.trim();
        let entry = entry.strip_prefix('!').unwrap_or(entry);
        let (path, selector) = match entry.split_once(':') {
            Some((path, selector)) => (path, Some(selector)),
            None => (entry, None),
        };
        // A selector is line ranges or `raw`; any other suffix may be a scheme
        // or a resource name.
        let selected = selector.is_none_or(|selector| {
            selector.split(':').all(|part| {
                part == "raw"
                    || (part.bytes().any(|byte| byte.is_ascii_digit())
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || b",+-".contains(&byte)))
            })
        });
        let relative = if path.starts_with('/') {
            Path::new(path)
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
        } else {
            (!path.is_empty()).then_some(path)
        };
        let Some(relative) = relative.filter(|_| selected) else {
            return false;
        };
        // OMP splits lists and alternatives at these characters; no part may
        // start again at a root, a shorthand or a web address.
        relative
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-*?[]()+=@{}, ".contains(&byte))
            && !relative.contains("..")
            && relative.split(['{', ',', ' ']).all(|part| {
                !part.starts_with(['/', '@', '-'])
                    && !part
                        .get(..4)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
            })
    })
}

/// Whether one reported tool call is a read-only file tool confined to `root`.
fn permitted_tool(
    adapter: Adapter,
    root: &Path,
    name: Option<&str>,
    args: &serde_json::Value,
) -> bool {
    use serde_json::Value;

    let Some(args) = args.as_object() else {
        return false;
    };
    // `Some(None)` is an absent argument; `None` one that is not a string.
    let string = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(value)) => Some(Some(value.as_str())),
        Some(_) => None,
    };
    match adapter {
        Adapter::Omp => {
            // An argument this check does not know could carry a location.
            const KNOWN: [&str; 8] = [
                "path",
                "pattern",
                "case",
                "gitignore",
                "skip",
                "hidden",
                "limit",
                "i",
            ];
            matches!(name, Some("read" | "grep" | "glob"))
                && args.keys().all(|key| KNOWN.contains(&key.as_str()))
                && match string("path") {
                    Some(Some(path)) => omp_inside(root, path),
                    // Search and list default to the working directory.
                    Some(None) => name != Some("read"),
                    None => false,
                }
        }
        Adapter::ClaudeCode => {
            // `pattern` is a location for Glob and an expression for Grep.
            let locations: &[&str] = match name {
                Some("Read" | "Grep") => &["file_path", "path"],
                Some("Glob") => &["file_path", "path", "pattern"],
                _ => return false,
            };
            (name != Some("Read") || args.get("file_path").is_some_and(Value::is_string))
                && locations.iter().all(|key| match string(key) {
                    Some(location) => location.is_none_or(|location| inside(root, location)),
                    None => false,
                })
        }
        Adapter::Codex | Adapter::Antigravity => false,
    }
}

pub(crate) fn available_executable(executable: &Path) -> Option<PathBuf> {
    fn runnable(path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|meta| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                meta.is_file() && meta.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                meta.is_file()
            }
        })
    }
    let cwd = std::env::current_dir().ok()?;
    if executable.is_absolute() || executable.as_os_str().as_encoded_bytes().contains(&b'/') {
        let path = cwd.join(executable);
        return runnable(&path).then_some(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| cwd.join(dir).join(executable))
        .find(|path| runnable(path))
}

pub(crate) fn bounded(
    command: &mut std::process::Command,
    timeout: Duration,
) -> Result<std::process::Output, &'static str> {
    #[cfg(unix)]
    {
        unix::bounded_until(command, Instant::now() + timeout, 1024 * 1024)
    }
    #[cfg(not(unix))]
    {
        let _ = (command, timeout);
        Err("Process-group supervision is unavailable on this platform.")
    }
}

#[cfg(unix)]
pub(crate) fn bounded_stdout_until(
    command: &mut std::process::Command,
    deadline: Instant,
    max_bytes: usize,
) -> Result<std::process::Output, &'static str> {
    unix::bounded_capture(command, deadline, unix::OutputLimit::Stdout(max_bytes))
}

pub(crate) fn install_interrupts() -> std::io::Result<()> {
    #[cfg(unix)]
    // Review callers keep cooperative cancellation until the process exits.
    std::mem::forget(unix::InterruptHandlers::install()?);
    Ok(())
}

#[cfg(unix)]
pub(crate) fn with_interrupts<T>(operation: impl FnOnce() -> crate::Result<T>) -> crate::Result<T> {
    let mut handlers = unix::InterruptHandlers::install()?;
    let result = operation();
    handlers.restore()?;
    result
}

pub(crate) fn interrupted() -> bool {
    #[cfg(unix)]
    return unix::interrupted();
    #[cfg(not(unix))]
    false
}

#[derive(Default)]
struct Transcript<'a> {
    final_text: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    usage: Option<serde_json::Value>,
    stopped: bool,
    provider_error_status: Option<u64>,
    terminal: bool,
    tools: bool,
    malformed: bool,
    /// Exported tree the reviewer may read; `None` allows no tool at all.
    workspace: Option<&'a Path>,
    tool_calls: usize,
    outside: bool,
    /// Counters summed over every request of a tool-using session; one
    /// message's counters describe only its own request.
    session_usage: serde_json::Map<String, serde_json::Value>,
    cost_usd: f64,
    cost_incomplete: bool,
}

fn quoted_cost(value: Option<&serde_json::Value>) -> Option<f64> {
    // A zero is also used by harnesses that have no price for the model.
    value
        .and_then(serde_json::Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost > 0.0)
}

impl<'a> Transcript<'a> {
    fn parse(bytes: &[u8], workspace: Option<&'a Path>) -> Self {
        let mut transcript = Self {
            workspace,
            ..Self::default()
        };
        // Parse complete records independently, so a truncated final record does not
        // discard useful assistant text from an earlier record.
        for line in bytes.split(|byte| *byte == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
                transcript.malformed = true;
                transcript.terminal = false;
                continue;
            };
            let Some(kind) = event.get("type").and_then(serde_json::Value::as_str) else {
                transcript.malformed = true;
                transcript.terminal = false;
                continue;
            };
            // Advisor events do not affect completion, but report no advisor usage cost.
            if matches!(kind, "advisor_yielded" | "advisor_cost_changed") {
                transcript.cost_incomplete = true;
                continue;
            }
            // Primary and unknown events invalidate earlier completion until a
            // subsequent terminal agent_end proves the primary run finished.
            transcript.terminal = false;
            match kind {
                "message_end" | "turn_end" => {
                    let message = event.get("message").unwrap_or(&event);
                    if message.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
                    {
                        // `turn_end` repeats the message; count its usage once.
                        transcript.assistant(message, true, kind == "message_end");
                    }
                    if workspace.is_none() && event.get("toolResults").is_some_and(nonempty) {
                        transcript.tools = true;
                    }
                }
                "agent_end" => {
                    transcript.terminal = event.get("isTerminal")
                        != Some(&serde_json::Value::Bool(false))
                        && !event.get("awaitingAsyncWork").is_some_and(nonempty);
                    if let Some(messages) =
                        event.get("messages").and_then(serde_json::Value::as_array)
                    {
                        for message in messages {
                            transcript.tool_blocks(message);
                        }
                        // A final snapshot can salvage text, but cannot replace
                        // the required assistant message_end/turn_end evidence.
                        if transcript.final_text.is_none()
                            && let Some(message) = messages.iter().rev().find(|message| {
                                message.get("role").and_then(serde_json::Value::as_str)
                                    == Some("assistant")
                            })
                        {
                            transcript.assistant(message, false, false);
                        }
                    }
                }
                "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                    match workspace {
                        None => transcript.tools = true,
                        Some(root) if kind == "tool_execution_start" => {
                            // Only calls that stayed inside the tree count as
                            // read-only calls; any other leaves the run incomplete.
                            if permitted_tool(
                                Adapter::Omp,
                                root,
                                event.get("toolName").and_then(serde_json::Value::as_str),
                                event.get("args").unwrap_or(&serde_json::Value::Null),
                            ) {
                                transcript.tool_calls += 1;
                            } else {
                                transcript.outside = true;
                            }
                        }
                        Some(_) => {}
                    }
                }
                _ => {}
            }
        }
        transcript
    }

    fn assistant(&mut self, message: &serde_json::Value, ended: bool, counted: bool) {
        let upstream_error = message["stopReason"] == "error";
        let model = message["model"]
            .as_str()
            .filter(|model| !upstream_error && !model.is_empty());
        let provider = message["provider"]
            .as_str()
            .filter(|provider| !upstream_error && !provider.is_empty());
        self.cost_incomplete |= self
            .model
            .as_deref()
            .zip(model)
            .is_some_and(|(old, new)| old != new)
            || self
                .provider
                .as_deref()
                .zip(provider)
                .is_some_and(|(old, new)| old != new);
        if let Some(model) = model
            && self.model.as_deref() != Some(model)
        {
            self.model = Some(model.to_owned());
        }
        if let Some(provider) = provider
            && self.provider.as_deref() != Some(provider)
        {
            self.provider = Some(provider.to_owned());
        }
        if counted {
            if let Some(cost) = quoted_cost(message["usage"]["cost"].get("total"))
                && model.is_some()
                && provider.is_some()
            {
                self.cost_usd += cost;
            } else {
                self.cost_incomplete = true;
            }
        }
        if let Some(usage) = message.get("usage").and_then(serde_json::Value::as_object) {
            let mut tokens = serde_json::Map::new();
            for key in [
                "input",
                "output",
                "cacheRead",
                "cacheWrite",
                "totalTokens",
                "inputTokens",
                "outputTokens",
                "cacheReadTokens",
                "cacheWriteTokens",
                "input_tokens",
                "output_tokens",
                "total_tokens",
                "prompt_tokens",
                "completion_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
                "reasoning",
                "reasoningTokens",
                "reasoning_tokens",
            ] {
                if let Some(value) = usage.get(key)
                    && value.is_u64()
                {
                    tokens.insert(key.to_owned(), value.clone());
                }
            }
            if upstream_error && tokens.values().all(|count| count.as_u64() == Some(0)) {
                tokens.clear();
            }
            if counted && self.workspace.is_some() {
                for (key, value) in &tokens {
                    if let Some(count) = value.as_u64() {
                        let total = self
                            .session_usage
                            .get(key)
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        self.session_usage
                            .insert(key.clone(), (total + count).into());
                    }
                }
            }
            if !upstream_error || !tokens.is_empty() {
                self.usage = (!tokens.is_empty()).then_some(serde_json::Value::Object(tokens));
            }
        }
        let mut text = String::new();
        let tool_call = has_tool_call(message);
        if let Some(content) = message.get("content").and_then(serde_json::Value::as_array) {
            for block in content {
                if block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                    && let Some(part) = block.get("text").and_then(serde_json::Value::as_str)
                {
                    text.push_str(part);
                }
            }
        }
        self.tool_blocks(message);
        let usable = !text.trim().is_empty();
        if ended {
            let stop_reason = message
                .get("stopReason")
                .and_then(serde_json::Value::as_str);
            self.stopped = usable && !tool_call && stop_reason == Some("stop");
            self.provider_error_status = if stop_reason == Some("error") {
                message
                    .get("errorStatus")
                    .and_then(serde_json::Value::as_u64)
                    .filter(|status| (400..600).contains(status))
            } else {
                None
            };
        }
        if usable {
            self.final_text = Some(text);
        }
    }

    /// Record the tool-call blocks of one message. Without a workspace any
    /// call is a violation; with one, each must be a permitted read-only call.
    fn tool_blocks(&mut self, message: &serde_json::Value) {
        let Some(root) = self.workspace else {
            self.tools |= has_tool_call(message);
            return;
        };
        self.outside |= message.get("tool_calls").is_some_and(nonempty);
        for block in message
            .get("content")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
        {
            if matches!(
                block.get("type").and_then(serde_json::Value::as_str),
                Some("toolCall" | "tool_call" | "tool_use")
            ) {
                self.outside |= !permitted_tool(
                    Adapter::Omp,
                    root,
                    block.get("name").and_then(serde_json::Value::as_str),
                    block.get("arguments").unwrap_or(&serde_json::Value::Null),
                );
            }
        }
    }

    fn finish(self, success: bool, failure: Option<&str>) -> Execution {
        let reason = if let Some(failure) = failure {
            Some(failure.to_owned())
        } else if !self.malformed
            && !self.tools
            && let Some(status) = self.provider_error_status
        {
            Some(format!("OMP reported an upstream error (HTTP {status})."))
        } else {
            let reason = if !success {
                if self.final_text.is_none()
                    && !self.terminal
                    && !self.malformed
                    && !self.tools
                    && !self.outside
                {
                    Some(
                        "OMP exited before returning a reviewer verdict. Check sign-in and access to the selected model in OMP using the same profile, then retry.",
                    )
                } else {
                    Some("OMP exited unsuccessfully.")
                }
            } else if self.malformed {
                Some("OMP returned an invalid event stream.")
            } else if self.tools {
                Some("OMP attempted tool use.")
            } else if self.outside {
                Some("OMP reviewer used a tool or path outside the exported repository tree.")
            } else if !self.stopped {
                Some("OMP did not finish an assistant text response with stopReason stop.")
            } else if !self.terminal {
                Some("OMP did not finish with a terminal agent_end event.")
            } else {
                None
            };
            reason.map(str::to_owned)
        };
        Execution {
            status: if reason.is_none() {
                Status::Complete
            } else {
                Status::Incomplete
            },
            final_text: self.final_text,
            model: self.model,
            provider: self.provider,
            usage: if self.session_usage.is_empty() {
                self.usage
            } else {
                Some(serde_json::Value::Object(self.session_usage))
            },
            estimated_cost_usd: (reason.is_none()
                && !self.cost_incomplete
                && self.cost_usd.is_finite()
                && self.cost_usd > 0.0)
                .then_some(self.cost_usd),
            reason,
            harness_version: None,
            native_inventory: None,
            tool_calls: self.tool_calls,
            denied_tool_calls: 0,
        }
    }
}

fn has_tool_call(message: &serde_json::Value) -> bool {
    message.get("tool_calls").is_some_and(nonempty)
        || message
            .get("content")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|content| {
                content.iter().any(|block| {
                    matches!(
                        block.get("type").and_then(serde_json::Value::as_str),
                        Some("toolCall" | "tool_call" | "tool_use")
                    )
                })
            })
}

fn nonempty(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::Array(value) => !value.is_empty(),
        serde_json::Value::Object(value) => !value.is_empty(),
        serde_json::Value::String(value) => !value.is_empty(),
        serde_json::Value::Number(value) => value.as_u64() != Some(0),
    }
}

/// Remove one complete Claude JSON code fence, without searching for or
/// repairing JSON embedded in prose. Call only after checking the raw stream.
pub(crate) fn normalize_claude_completion(text: &mut String) {
    let trimmed = text.trim();
    let Some((opening, body)) = trimmed.split_once('\n') else {
        return;
    };
    let marker = match opening.strip_suffix('\r').unwrap_or(opening) {
        "```" | "```json" => "```",
        "~~~" | "~~~json" => "~~~",
        _ => return,
    };
    let Some((payload, closing)) = body.rsplit_once('\n') else {
        return;
    };
    if closing != marker || !payload.trim_ascii_start().starts_with('{') {
        return;
    }
    // Preserve the exact JSON bytes for typed validation, without allocating.
    let start = text.len() - text.trim_start().len() + opening.len() + 1;
    text.truncate(start + payload.len());
    text.replace_range(..start, "");
}

// Native stream-json has a different terminal protocol from OMP and from
// offline Claude JSON exports. In particular, a terminal result alone cannot
// demonstrate that the actual invocation had the intended tool surface: none,
// or with `repository` exactly the read-only file tools confined to `scratch`.
fn claude_execution(
    bytes: &[u8],
    success: bool,
    failure: Option<&str>,
    selector: &str,
    scratch: &Path,
    repository: bool,
    version: &str,
) -> Execution {
    use serde_json::Value;

    let mut text = String::new();
    let mut model = None;
    let mut session: Option<String> = None;
    let mut message_id: Option<String> = None;
    let mut initialized = false;
    let mut terminal = false;
    let mut malformed = false;
    // Only fixed diagnostic labels enter reports; never copy native error text.
    let mut diagnostics = std::collections::BTreeSet::new();
    let mut stopped = false;
    let mut usage = None;
    let mut estimated_cost_usd = None;
    let mut native_inventory = None;
    // Calls inside the tree; the harness's refusals are taken out at the end.
    let mut inside_calls = std::collections::BTreeSet::new();
    let mut denied_tool_calls = 0_usize;
    // Calls outside the tree are tolerated only when the harness refused them.
    let mut outside_calls = std::collections::BTreeSet::new();
    // The last structured result the reviewer submitted in repository mode.
    let mut structured: Option<Value> = None;
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(event) = serde_json::from_slice::<Value>(line) else {
            malformed = true;
            continue;
        };
        if terminal {
            malformed = true;
            continue;
        }
        match event["session_id"].as_str() {
            Some(id)
                if !id.is_empty() && session.as_deref().is_none_or(|current| current == id) =>
            {
                if session.is_none() {
                    session = Some(id.to_owned());
                }
            }
            _ => {
                malformed = true;
                continue;
            }
        }
        match event["type"].as_str() {
            Some("system") if event["subtype"] == "ui_invalidate" => {}
            Some("system") if event["subtype"] == "init" && !initialized => {
                initialized = true;
                let tools = event["tools"].as_array();
                if repository {
                    let names: std::collections::BTreeSet<_> =
                        tools.into_iter().flatten().map(Value::as_str).collect();
                    if names
                        != [
                            Some("Glob"),
                            Some("Grep"),
                            Some("Read"),
                            Some("StructuredOutput"),
                        ]
                        .into()
                        || tools.is_none_or(|tools| tools.len() != 4)
                    {
                        diagnostics.insert("Claude Code initial isolation metadata: tools must be exactly the read-only file tools and the structured result.");
                    }
                } else if !tools.is_some_and(Vec::is_empty) {
                    diagnostics.insert(
                        "Claude Code initial isolation metadata: tools must be an empty array.",
                    );
                }
                for (key, reason) in [
                    (
                        "mcp_servers",
                        "Claude Code initial isolation metadata: mcp_servers must be an empty array.",
                    ),
                    (
                        "additional_directories",
                        "Claude Code initial isolation metadata: additional_directories must be an empty array.",
                    ),
                ] {
                    if !event[key].as_array().is_some_and(Vec::is_empty) {
                        diagnostics.insert(reason);
                    }
                }
                // Presence is context, not evidence that a component executed
                // or that the configured runtime is independently isolated.
                let string_count = |key: &str| {
                    event[key].as_array().and_then(|items| {
                        items
                            .iter()
                            .all(|item| item.as_str().is_some_and(|s| !s.is_empty()))
                            .then_some(items.len())
                    })
                };
                let agents = string_count("agents");
                let skills = string_count("skills");
                let slash_commands = string_count("slash_commands");
                let plugins = event["plugins"].as_array().and_then(|items| {
                    items
                        .iter()
                        .all(|item| {
                            ["path", "source"]
                                .iter()
                                .all(|key| item[*key].as_str().is_some_and(|s| !s.is_empty()))
                        })
                        .then_some(items.len())
                });
                for (count, reason) in [
                    (
                        agents,
                        "Claude Code initial context metadata: agents must be an array of nonempty strings.",
                    ),
                    (
                        plugins,
                        "Claude Code initial context metadata: plugins must be an array of entries with nonempty path and source strings.",
                    ),
                    (
                        skills,
                        "Claude Code initial context metadata: skills must be an array of nonempty strings.",
                    ),
                    (
                        slash_commands,
                        "Claude Code initial context metadata: slash_commands must be an array of nonempty strings.",
                    ),
                ] {
                    if count.is_none() {
                        diagnostics.insert(reason);
                    }
                }
                if let (Some(agents), Some(plugins), Some(skills), Some(slash_commands)) =
                    (agents, plugins, skills, slash_commands)
                {
                    native_inventory = Some(NativeInventory {
                        agents,
                        plugins,
                        skills,
                        slash_commands,
                    });
                }
                let correct_directory = event["cwd"]
                    .as_str()
                    .is_some_and(|cwd| Path::new(cwd) == scratch);
                if !correct_directory {
                    diagnostics.insert("Claude Code initial isolation metadata: cwd did not match the isolated working directory.");
                }
                if event["claude_code_version"].as_str() != Some(version) {
                    diagnostics.insert("Claude Code initial isolation metadata: claude_code_version did not match the locally observed version.");
                }
                if event["permissionMode"] != "dontAsk" {
                    diagnostics.insert("Claude Code initial isolation metadata: permissionMode did not match the required mode.");
                }
                if event["model"] != selector {
                    diagnostics
                        .insert("Claude Code initial model did not match the requested model.");
                }
            }
            // This informational counter is not a verdict or evidence of tool use.
            Some("system") if event["subtype"] == "thinking_tokens" && initialized => {
                if !event.as_object().is_some_and(|object| object.len() == 6)
                    || !event["uuid"].as_str().is_some_and(|id| !id.is_empty())
                    || !event["estimated_tokens"].is_u64()
                    || !event["estimated_tokens_delta"].is_u64()
                {
                    malformed = true;
                }
            }
            Some("rate_limit_event") if initialized => {}
            Some("assistant") if initialized => {
                if !event["error"].is_null() {
                    diagnostics.insert(match event["error"].as_str() {
                        Some("authentication_failed") => {
                            "Claude Code reported an authentication error."
                        }
                        Some("billing_error") => "Claude Code reported a billing error.",
                        Some("rate_limit") => "Claude Code reported a rate-limit error.",
                        Some("invalid_request") => "Claude Code reported an invalid request.",
                        Some("server_error") => "Claude Code reported a server error.",
                        _ => "Claude Code reported an unclassified assistant error.",
                    });
                }
                let message = &event["message"];
                if message["role"] != "assistant"
                    || event.get("parent_tool_use_id") != Some(&Value::Null)
                {
                    malformed = true;
                }
                match message["id"].as_str() {
                    Some(id) if !id.is_empty() => {
                        if message_id.as_deref() != Some(id) {
                            // Each tool round starts a new assistant message.
                            if message_id.is_some() && !repository {
                                malformed = true;
                            }
                            message_id = Some(id.to_owned());
                        }
                    }
                    _ => malformed = true,
                }
                match message["model"].as_str() {
                    Some(observed) if !observed.is_empty() => {
                        if model.as_deref().is_some_and(|current| current != observed) {
                            malformed = true;
                        }
                        model = Some(observed.to_owned());
                        if observed == "<synthetic>" {
                            diagnostics.insert("Claude Code reported a synthetic assistant model; provider execution is unconfirmed.");
                        }
                        if observed != selector {
                            diagnostics.insert(
                                "Claude Code assistant model did not match the requested model. If the requested name is an alias, select the full model ID it resolves to.",
                            );
                        }
                    }
                    _ => malformed = true,
                }
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        match block["type"].as_str() {
                            // With tools the completion is the structured
                            // result; reviewer prose is not evidence.
                            Some("text") => match block["text"].as_str() {
                                Some(part) if !repository => text.push_str(part),
                                Some(_) => {}
                                None => malformed = true,
                            },
                            Some("thinking" | "redacted_thinking") => {}
                            Some("tool_use")
                                if repository && block["name"] == "StructuredOutput" =>
                            {
                                structured = Some(block["input"].clone());
                            }
                            Some("tool_use") if repository => {
                                if !matches!(block["name"].as_str(), Some("Read" | "Grep" | "Glob"))
                                {
                                    diagnostics.insert("Claude Code reviewer attempted a tool other than the read-only file tools.");
                                } else {
                                    let calls = if permitted_tool(
                                        Adapter::ClaudeCode,
                                        scratch,
                                        block["name"].as_str(),
                                        &block["input"],
                                    ) {
                                        &mut inside_calls
                                    } else {
                                        &mut outside_calls
                                    };
                                    match block["id"].as_str() {
                                        Some(id) if !id.is_empty() => {
                                            calls.insert(id.to_owned());
                                        }
                                        _ => malformed = true,
                                    }
                                }
                            }
                            // Any other content block could be tool activity.
                            _ => {
                                diagnostics.insert("Claude Code returned unsupported assistant content; tool isolation is unconfirmed.");
                            }
                        }
                    }
                } else {
                    malformed = true;
                }
            }
            // Tool results return file contents to the reviewer; no verdict.
            // The harness's own reminder to submit the structured result is
            // the only other user record it writes.
            Some("user") if initialized && repository => {
                let message = &event["message"];
                let reminder = event["isSynthetic"] == true;
                if message["role"] != "user"
                    || !message["content"].as_array().is_some_and(|blocks| {
                        !blocks.is_empty()
                            && blocks.iter().all(|block| {
                                if reminder {
                                    block["text"].as_str().is_some_and(|text| {
                                        text.starts_with("[structured-output-enforce]")
                                    })
                                } else {
                                    block["type"] == "tool_result"
                                }
                            })
                    })
                {
                    malformed = true;
                }
            }
            // The harness refused a call outside its confinement. The terminal
            // result lists every refusal, so nothing is counted here.
            Some("system")
                if event["subtype"] == "permission_denied" && initialized && repository => {}
            Some("result") if initialized => {
                terminal = true;
                let settled = if repository {
                    matches!(event["stop_reason"].as_str(), Some("tool_use" | "end_turn"))
                        && event["num_turns"].as_u64().is_some_and(|turns| turns >= 1)
                        && structured.as_ref().is_some_and(|submitted| {
                            submitted.is_object()
                                && event.get("structured_output") == Some(submitted)
                        })
                } else {
                    event["stop_reason"] == "end_turn"
                        && event["num_turns"] == 1
                        && event["result"]
                            .as_str()
                            .is_some_and(|result| result.trim() == text.trim())
                        && !text.trim().is_empty()
                };
                stopped = event["subtype"] == "success"
                    && event["is_error"] == false
                    && event["terminal_reason"] == "completed"
                    && settled;
                // A terminal snapshot can salvage valid findings when earlier
                // assistant records were lost, but cannot settle coverage.
                if repository {
                    if structured.is_none() && event["structured_output"].is_object() {
                        structured = Some(event["structured_output"].clone());
                    }
                } else if text.trim().is_empty()
                    && let Some(result) = event["result"].as_str()
                {
                    text = result.to_owned();
                }
                let denials = event["permission_denials"].as_array();
                // A refused call read nothing, wherever it pointed.
                for denial in denials.into_iter().flatten() {
                    if let Some(id) = denial["tool_use_id"].as_str() {
                        outside_calls.remove(id);
                        inside_calls.remove(id);
                    }
                }
                denied_tool_calls = denials.map_or(0, Vec::len);
                if !outside_calls.is_empty() {
                    diagnostics.insert("Claude Code reviewer read outside the exported repository tree without a recorded refusal.");
                }
                let refusals_expected = denials.is_some_and(|denials| {
                    if repository {
                        denials.iter().all(|denial| {
                            matches!(denial["tool_name"].as_str(), Some("Read" | "Grep" | "Glob"))
                        })
                    } else {
                        denials.is_empty()
                    }
                });
                if !refusals_expected
                    || event["subagent_stats"]["spawned"] != 0
                    || event["safety_stops"] != 0
                    || event["usage"].get("server_tool_use").is_some_and(|value| {
                        !value.as_object().is_some_and(|counters| {
                            counters.values().all(|count| count.as_u64() == Some(0))
                        })
                    })
                {
                    diagnostics.insert("Claude Code terminal isolation metadata did not match the required configuration.");
                }
                if event["is_error"] == true {
                    diagnostics.insert("Claude Code reported a terminal error.");
                }
                // The terminal counters cover the invocation; individual assistant
                // counters are not accumulated again. CLI cost is not a bill.
                let counters = [
                    "input_tokens",
                    "output_tokens",
                    "cache_read_input_tokens",
                    "cache_creation_input_tokens",
                ]
                .into_iter()
                .filter_map(|key| {
                    event["usage"][key]
                        .as_u64()
                        .map(|count| (key.to_owned(), Value::from(count)))
                })
                .collect::<serde_json::Map<_, _>>();
                usage = (!counters.is_empty()).then_some(Value::Object(counters));
                // Older results omit the price basis. When present, it must not
                // admit a fallback price into the invocation estimate.
                let pricing_known = event.get("modelUsage").is_none_or(|models| {
                    models.as_object().is_some_and(|models| {
                        models.values().all(|entry| {
                            entry.as_object().is_some_and(|entry| {
                                entry.get("costBasis").is_none_or(|basis| {
                                    matches!(basis.as_str(), Some("list" | "managed"))
                                })
                            })
                        })
                    })
                });
                if pricing_known {
                    estimated_cost_usd = quoted_cost(event.get("total_cost_usd"));
                }
            }
            _ => malformed = true,
        }
    }
    if let Some(reason) = failure {
        diagnostics.insert(reason);
    } else if !success {
        diagnostics.insert("Claude Code exited unsuccessfully.");
    }
    if malformed {
        diagnostics
            .insert("Claude Code returned an unsupported, invalid or out-of-order event stream.");
    }
    if !initialized {
        diagnostics.insert("Claude Code did not report initialization.");
    }
    if model.is_none() {
        diagnostics.insert("Claude Code did not report an assistant model.");
    }
    if !terminal {
        diagnostics.insert("Claude Code did not report a terminal result.");
    } else if !stopped {
        diagnostics
            .insert("Claude Code did not finish with a matching successful terminal result.");
    }
    let reason =
        (!diagnostics.is_empty()).then(|| diagnostics.into_iter().collect::<Vec<_>>().join(" "));
    if let Some(submitted) = structured {
        text = submitted.to_string();
    }
    normalize_claude_completion(&mut text);
    let synthetic = model.as_deref() == Some("<synthetic>");
    Execution {
        status: if reason.is_none() {
            Status::Complete
        } else {
            Status::Incomplete
        },
        final_text: (!text.trim().is_empty()).then_some(text),
        model: model.filter(|_| !synthetic),
        // The CLI's model accounting provider label does not identify the
        // actual endpoint/account route (even a local stub may report firstParty).
        provider: None,
        usage: usage.filter(|_| !synthetic),
        estimated_cost_usd: estimated_cost_usd.filter(|_| reason.is_none()),
        reason,
        harness_version: Some(version.to_owned()),
        native_inventory,
        tool_calls: inside_calls.len(),
        denied_tool_calls,
    }
}

#[cfg(unix)]
mod unix {
    use super::{
        Adapter, CLAUDE_COMPLETION_SCHEMA, CLAUDE_REPOSITORY_SYSTEM_PROMPT, CLAUDE_SYSTEM_PROMPT,
        Execution, NativeTurn, REPOSITORY_OUTPUT_CAP, Resolved, Transcript, antigravity_adapter,
        claude_execution, codex_adapter,
    };
    use std::io::{self, Read, Seek, SeekFrom, Write};
    use std::net::Shutdown;
    use std::os::fd::{AsRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Output, Stdio};
    use std::time::{Duration, Instant};

    const OUTPUT_CAP: usize = 1024 * 1024;

    fn standalone_version(
        executable: &std::path::Path,
        directory: &std::path::Path,
        adapter: Adapter,
        deadline: Option<Instant>,
    ) -> Option<String> {
        let identity = executable_identity(executable)?;
        let limit = Instant::now() + Duration::from_secs(10);
        let version = bounded_until(
            Command::new(executable)
                .arg("--version")
                .current_dir(directory),
            deadline.map_or(limit, |end| end.min(limit)),
            4096,
        )
        .ok()?;
        let text = std::str::from_utf8(&version.stdout).ok()?.trim();
        let token = if adapter == Adapter::Codex {
            text.strip_prefix("codex-cli ")?
        } else {
            text
        };
        (version.status.success()
            && token.len() <= 128
            && token.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
            && executable_identity(executable) == Some(identity))
        .then(|| token.to_owned())
    }

    pub(super) fn run(
        runtime: &Resolved,
        checkout: &std::path::Path,
        prompt: &str,
        deadline: Option<Instant>,
        progress: bool,
        idle_timeout: Option<Duration>,
        workspace: Option<&std::path::Path>,
    ) -> Execution {
        let adapter = runtime.adapter;
        let model = runtime.model.as_deref();
        if let Some(reason) = super::stop_reason(deadline) {
            return Execution::not_started(reason.before_dispatch());
        }
        let worker_policy = runtime.codex_worker_policy_sha256.as_deref();
        let prelaunch_failure = |reason| {
            if worker_policy.is_some() {
                Execution::not_started(reason)
            } else {
                Execution::unavailable(reason)
            }
        };
        if let Some(policy) = worker_policy
            && let Err(reason) = crate::codex_worker::admit(policy)
        {
            return Execution::not_started(reason);
        }
        let Some(executable) = super::available_executable(&runtime.executable) else {
            return prelaunch_failure("Could not resolve the configured reviewer executable path.");
        };
        let executable = if adapter != Adapter::Omp {
            match executable.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    return prelaunch_failure(
                        "Could not canonicalize the native reviewer executable.",
                    );
                }
            }
        } else {
            executable
        };
        let standalone = matches!(adapter, Adapter::Codex | Adapter::Antigravity);
        // A standalone harness may load startup instructions from its cwd.
        // Keep untrusted head files under a data-only child, not the launch root.
        let scratch = match (workspace, standalone) {
            (Some(_), false) => None,
            _ => match tempfile::tempdir() {
                Ok(scratch) => Some(scratch),
                Err(_) => {
                    return prelaunch_failure(
                        "Could not create an isolated reviewer working directory.",
                    );
                }
            },
        };
        let Ok(directory) = scratch
            .as_ref()
            .map(tempfile::TempDir::path)
            .or(workspace)
            .expect("workspace or scratch directory")
            .canonicalize()
        else {
            return prelaunch_failure(
                "Could not canonicalize the isolated reviewer working directory.",
            );
        };
        if standalone {
            let Ok(checkout) = checkout.canonicalize() else {
                return prelaunch_failure("Could not resolve the reviewed checkout.");
            };
            if directory.starts_with(checkout) {
                return prelaunch_failure(
                    "Standalone reviewers must launch outside the reviewed checkout. Set TMPDIR outside that checkout.",
                );
            }
        }
        if standalone
            && let Some(workspace) = workspace
            && workspace
                .canonicalize()
                .and_then(|root| std::os::unix::fs::symlink(root, directory.join("snapshot")))
                .is_err()
        {
            return prelaunch_failure(
                "Could not attach the committed snapshot to the standalone reviewer.",
            );
        }
        let mut command = Command::new(&executable);
        command.current_dir(&directory).env("PWD", &directory);
        let mut native_version = None;
        let mut codex_bridge = None;
        match adapter {
            Adapter::Omp => {
                command.args([
                    "--print",
                    "--mode",
                    "json",
                    "--no-session",
                    "--no-extensions",
                    "--no-tools",
                ]);
                // `--no-tools` leaves exactly the built-in tools named here.
                if workspace.is_some() {
                    command.arg("--tools=read,grep,glob");
                }
                command.args([
                    "--no-skills",
                    "--no-rules",
                    "--no-context-files",
                    "--no-title",
                    "--no-lsp",
                    "--offline",
                ])
            }
            Adapter::ClaudeCode => {
                // Preserve machine-managed settings and nested-session guards.
                // The executable version identifies this invocation, not an allowlist.
                if managed_claude_settings() || std::env::var_os("CLAUDECODE").is_some() {
                    return Execution::unavailable(
                        "Native Claude Code requires an independent invocation without detected machine-managed settings.",
                    );
                }
                if !model.is_some_and(|selector| adapter.exact_selector(selector)) {
                    return Execution::unavailable(
                        "Native Claude Code requires a full model ID, not an alias.",
                    );
                }
                let Some(identity) = executable_identity(&executable) else {
                    return Execution::unavailable(
                        "Could not identify the native reviewer executable.",
                    );
                };
                // The version probe is not a review; bound it even when
                // the operator selects no overall review deadline.
                let probe_deadline = Instant::now() + Duration::from_secs(120);
                let version = match bounded_until(
                    Command::new(&executable)
                        .arg("--version")
                        .current_dir(&directory),
                    deadline.map_or(probe_deadline, |d| d.min(probe_deadline)),
                    4096,
                ) {
                    Ok(output) => output,
                    Err(reason) => match super::stop_reason(deadline) {
                        Some(stop) => return Execution::not_started(stop.before_dispatch()),
                        None => {
                            return Execution::unavailable(&format!(
                                "Native Claude Code version check failed: {reason}"
                            ));
                        }
                    },
                };
                let observed = std::str::from_utf8(&version.stdout)
                    .ok()
                    .and_then(|text| text.trim().strip_suffix(" (Claude Code)"))
                    .filter(|token| {
                        token.len() <= 128
                            && token.as_bytes().first().is_some_and(u8::is_ascii_digit)
                            && token.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+')
                            })
                    });
                let Some(observed) = observed.filter(|_| version.status.success()) else {
                    return Execution::unavailable(
                        "Could not identify the native Claude Code version.",
                    );
                };
                native_version = Some(observed.to_owned());
                if executable_identity(&executable) != Some(identity) {
                    return Execution::unavailable(
                        "Native Claude Code executable changed during its version check.",
                    );
                }
                command.args([
                    "--print",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--input-format",
                    "text",
                ]);
                // Restricted mode retains managed settings. Do not suppress hooks,
                // managed MCP, telemetry, session logging or system instructions.
                // It also confines the file tools to the working directory.
                command.arg("--restricted");
                if workspace.is_some() {
                    command.args([
                        "--tools",
                        "Read,Grep,Glob",
                        "--json-schema",
                        CLAUDE_COMPLETION_SCHEMA,
                    ]);
                } else {
                    command.args(["--tools", "", "--disallowedTools", "*"]);
                }
                command.args([
                    "--permission-mode",
                    "dontAsk",
                    "--append-system-prompt",
                    if workspace.is_some() {
                        CLAUDE_REPOSITORY_SYSTEM_PROMPT
                    } else {
                        CLAUDE_SYSTEM_PROMPT
                    },
                ]);
                &mut command
            }
            Adapter::Codex | Adapter::Antigravity => {
                if adapter == Adapter::Codex && std::env::var_os("CODEX_THREAD_ID").is_some() {
                    return prelaunch_failure(
                        "Standalone Codex requires a launch outside the active Codex author session.",
                    );
                }
                let Some(version) = standalone_version(&executable, &directory, adapter, deadline)
                else {
                    return match super::stop_reason(deadline) {
                        Some(reason) => Execution::not_started(reason.before_dispatch()),
                        None => {
                            prelaunch_failure("Could not verify the standalone reviewer version.")
                        }
                    };
                };
                native_version = Some(version);
                match adapter {
                    Adapter::Codex => {
                        match codex_adapter::configure(
                            &mut command,
                            workspace.is_some(),
                            worker_policy.is_some(),
                        ) {
                            Ok(bridge) => codex_bridge = bridge,
                            Err(_) => {
                                return prelaunch_failure(
                                    "Could not configure the Codex review launch.",
                                );
                            }
                        }
                    }
                    Adapter::Antigravity => {
                        antigravity_adapter::configure(&mut command, workspace.is_some())
                    }
                    _ => unreachable!(),
                }
                &mut command
            }
        };
        let mut codex_identity = None;
        if codex_bridge.is_some() || worker_policy.is_some() {
            if let Some(policy) = worker_policy
                && let Err(reason) = crate::codex_worker::admit(policy)
            {
                return Execution::not_started(reason);
            }
            codex_identity = executable_identity(&executable);
            let probe = codex_adapter::Probe {
                bridge: codex_bridge.as_ref(),
                managed: worker_policy.is_some(),
            };
            if codex_identity.is_none()
                || !codex_probe_ready(&executable, &directory, &probe, deadline)
                || executable_identity(&executable) != codex_identity
            {
                let reason = super::stop_reason(deadline).map_or(
                    if probe.managed {
                        codex_adapter::WORKER_UNAVAILABLE
                    } else {
                        codex_adapter::BRIDGE_UNAVAILABLE
                    },
                    super::StopReason::before_dispatch,
                );
                return Execution::not_started(reason);
            }
            if let Some(policy) = worker_policy
                && let Err(reason) = crate::codex_worker::admit(policy)
            {
                return Execution::not_started(reason);
            }
        }
        if let Some(model) = model {
            command.arg("--model").arg(model);
        }
        if adapter == Adapter::Codex {
            command.arg("-");
        }
        let input = match adapter {
            Adapter::Antigravity => std::borrow::Cow::Owned(antigravity_adapter::input(prompt)),
            _ => std::borrow::Cow::Borrowed(prompt),
        };
        // Seekable anonymous input avoids exposing source in argv or needing
        // a concurrent pipe writer. Native adapters may frame the prompt.
        let stdin = match prompt_stdin(&input) {
            Ok(stdin) => stdin,
            Err(_) => {
                return prelaunch_failure("Could not prepare the reviewer prompt input.");
            }
        };
        let cap = if workspace.is_some() {
            REPOSITORY_OUTPUT_CAP
        } else {
            OUTPUT_CAP
        };
        if codex_identity.is_some() && executable_identity(&executable) != codex_identity {
            return Execution::not_started("Codex executable changed after the launch probe.");
        }
        match supervise(&mut command, stdin, deadline, cap, progress, idle_timeout) {
            Ok(None) => Execution::not_started(
                super::stop_reason(deadline)
                    .expect("dispatch stopped")
                    .before_dispatch(),
            ),
            Ok(Some(capture)) => {
                let success = capture.status.is_some_and(|status| status.success());
                match adapter {
                    Adapter::Omp => {
                        Transcript::parse(&capture.stdout, workspace.map(|_| directory.as_path()))
                            .finish(success, capture.failure)
                    }
                    Adapter::ClaudeCode => claude_execution(
                        &capture.stdout,
                        success,
                        capture.failure,
                        model.expect("native model required"),
                        &directory,
                        workspace.is_some(),
                        native_version.as_deref().expect("native version required"),
                    ),
                    Adapter::Codex | Adapter::Antigravity => {
                        let turn = NativeTurn {
                            stdout: &capture.stdout,
                            stderr: &capture.stderr,
                            success,
                            failure: capture.failure,
                            model: model.expect("native model required"),
                            directory: &directory,
                            repository: workspace.is_some(),
                            version: native_version.as_deref().expect("native version required"),
                        };
                        if adapter == Adapter::Codex {
                            codex_adapter::execution(turn)
                        } else {
                            antigravity_adapter::execution(turn)
                        }
                    }
                }
            }
            Err(reason) => Execution::unavailable(reason),
        }
    }

    fn codex_probe_ready(
        executable: &std::path::Path,
        directory: &std::path::Path,
        preflight: &codex_adapter::Probe<'_>,
        deadline: Option<Instant>,
    ) -> bool {
        use codex_adapter::ProbeStatus;
        let Ok((writer, input)) = UnixStream::pair() else {
            return false;
        };
        if preflight.start(&writer).is_err() {
            return false;
        }
        let mut probe = Command::new(executable);
        probe.current_dir(directory).env("PWD", directory);
        preflight.configure(&mut probe);
        let limit = Instant::now() + Duration::from_secs(10);
        let mut ready = None;
        let mut catalog_sent = !preflight.managed;
        // EOF cancels outstanding app-server requests. Close input only after
        // the reply; the review prompt never goes to this process.
        let result = supervise_with_stdout(
            &mut probe,
            OwnedFd::from(input).into(),
            Some(deadline.map_or(limit, |end| end.min(limit))),
            OutputLimit::Combined(64 * 1024),
            false,
            None,
            |stdout| {
                if ready.is_none() {
                    ready = match preflight.status(stdout, catalog_sent) {
                        ProbeStatus::Waiting => None,
                        ProbeStatus::RequirementsReady => {
                            catalog_sent = true;
                            preflight.request_catalog(&writer).err().map(|_| false)
                        }
                        ProbeStatus::Finished(result) => Some(result),
                    };
                    if ready.is_some() {
                        let _ = writer.shutdown(Shutdown::Write);
                    }
                }
            },
        );
        matches!(result, Ok(Some(capture)) if capture.failure.is_none() && capture.status.is_some_and(|status| status.success()))
            && ready == Some(true)
    }

    fn prompt_stdin(prompt: &str) -> io::Result<Stdio> {
        let mut input = tempfile::tempfile()?;
        input.write_all(prompt.as_bytes())?;
        input.seek(SeekFrom::Start(0))?;
        Ok(Stdio::from(input))
    }

    fn executable_identity(path: &std::path::Path) -> Option<(u64, u64, u64, i64, i64, i64, i64)> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        meta.is_file().then(|| {
            (
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        })
    }

    fn managed_claude_settings() -> bool {
        #[cfg(target_os = "macos")]
        let paths = [
            "/Library/Application Support/ClaudeCode/managed-settings.json",
            "/Library/Application Support/ClaudeCode/managed-settings.d",
            "/Library/Application Support/ClaudeCode/managed-mcp.json",
            "/Library/Managed Preferences/com.anthropic.claudecode.plist",
            "/Library/Preferences/com.anthropic.claudecode.plist",
        ];
        #[cfg(target_os = "linux")]
        let paths = [
            "/etc/claude-code/managed-settings.json",
            "/etc/claude-code/managed-settings.d",
            "/etc/claude-code/managed-mcp.json",
        ];
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        return true;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        paths.iter().any(|path| {
            !matches!(
                std::fs::symlink_metadata(path),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            )
        })
    }

    pub(super) fn bounded_until(
        command: &mut Command,
        deadline: Instant,
        max_bytes: usize,
    ) -> Result<Output, &'static str> {
        bounded_capture(command, deadline, OutputLimit::Combined(max_bytes))
    }

    pub(super) enum OutputLimit {
        Combined(usize),
        /// Do not capture stderr or charge it against the stdout limit.
        Stdout(usize),
    }

    pub(super) fn bounded_capture(
        command: &mut Command,
        deadline: Instant,
        limit: OutputLimit,
    ) -> Result<Output, &'static str> {
        let capture = supervise_with_stdout(
            command,
            Stdio::null(),
            Some(deadline),
            limit,
            false,
            None,
            |_| {},
        )?
        .ok_or("Process deadline elapsed or cancelled before dispatch.")?;
        if let Some(reason) = capture.failure {
            return Err(reason);
        }
        Ok(Output {
            status: capture
                .status
                .ok_or("Could not observe the process status.")?,
            stdout: capture.stdout,
            stderr: capture.stderr,
        })
    }

    struct Capture {
        status: Option<ExitStatus>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        failure: Option<&'static str>,
    }

    static INTERRUPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    extern "C" fn interrupt(_: libc::c_int) {
        INTERRUPTED.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn interrupted() -> bool {
        INTERRUPTED.load(std::sync::atomic::Ordering::Relaxed)
    }

    const INTERRUPT_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

    pub(super) struct InterruptHandlers([Option<libc::sigaction>; INTERRUPT_SIGNALS.len()]);

    impl InterruptHandlers {
        pub(super) fn install() -> io::Result<Self> {
            let mut handlers = Self([None; INTERRUPT_SIGNALS.len()]);
            // The handler only sets a lock-free flag. Cleanup happens in the owner thread.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = interrupt as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                for (signal, saved) in INTERRUPT_SIGNALS.into_iter().zip(&mut handlers.0) {
                    let mut previous = std::mem::MaybeUninit::uninit();
                    if libc::sigaction(signal, &action, previous.as_mut_ptr()) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    *saved = Some(previous.assume_init());
                }
            }
            Ok(handlers)
        }

        pub(super) fn restore(&mut self) -> io::Result<()> {
            for (signal, saved) in INTERRUPT_SIGNALS.into_iter().zip(&mut self.0) {
                if let Some(previous) = saved {
                    if unsafe { libc::sigaction(signal, previous, std::ptr::null_mut()) } < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    *saved = None;
                }
            }
            Ok(())
        }
    }

    impl Drop for InterruptHandlers {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }

    fn supervise(
        command: &mut Command,
        stdin: Stdio,
        deadline: Option<Instant>,
        max_bytes: usize,
        progress: bool,
        idle_timeout: Option<Duration>,
    ) -> Result<Option<Capture>, &'static str> {
        supervise_with_stdout(
            command,
            stdin,
            deadline,
            OutputLimit::Combined(max_bytes),
            progress,
            idle_timeout,
            |_| {},
        )
    }

    fn supervise_with_stdout(
        command: &mut Command,
        stdin: Stdio,
        deadline: Option<Instant>,
        limit: OutputLimit,
        progress: bool,
        idle_timeout: Option<Duration>,
        mut on_stdout: impl FnMut(&[u8]),
    ) -> Result<Option<Capture>, &'static str> {
        let (max_bytes, stderr) = match limit {
            OutputLimit::Combined(max_bytes) => (max_bytes, Stdio::piped()),
            OutputLimit::Stdout(max_bytes) => (max_bytes, Stdio::null()),
        };
        command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(stderr)
            .process_group(0);
        if super::stop_reason(deadline).is_some() {
            return Ok(None);
        }
        let mut child = command
            .spawn()
            .map_err(|_| "Could not start the process.")?;
        let Some(mut stdout) = child.stdout.take() else {
            terminate(&mut child);
            return Err("Could not capture process output.");
        };
        let mut stderr = child.stderr.take();
        if nonblocking(stdout.as_raw_fd()).is_err()
            || stderr
                .as_ref()
                .is_some_and(|pipe| nonblocking(pipe.as_raw_fd()).is_err())
        {
            terminate(&mut child);
            return Err("Could not supervise process output safely.");
        }
        let mut bytes = Vec::new();
        let mut diagnostics = Vec::new();
        let mut total = 0;
        let mut stdout_open = true;
        let mut exited = None;
        let mut failure = None;
        let started = Instant::now();
        let mut last_output = started;
        let mut last_report = started;
        loop {
            if let Some(reason) = super::stop_reason(deadline) {
                failure = Some(reason.during_process());
                break;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    exited = Some(status);
                    // Kill descendants even when the leader exited normally.
                    // Never wait for EOF: a descendant could retain either pipe.
                    kill_group(&child);
                }
                Ok(None) => {}
                Err(_) => {
                    failure = Some("Could not observe the process status.");
                    break;
                }
            }
            let before = total;
            let stdout_before = bytes.len();
            if stdout_open {
                match drain(&mut stdout, Some(&mut bytes), &mut total, max_bytes) {
                    Ok(open) => stdout_open = open,
                    Err(reason) => {
                        failure = Some(reason);
                        break;
                    }
                }
            }
            if let Some(pipe) = &mut stderr {
                match drain(pipe, Some(&mut diagnostics), &mut total, max_bytes) {
                    Ok(true) => {}
                    Ok(false) => stderr = None,
                    Err(reason) => {
                        failure = Some(reason);
                        break;
                    }
                }
            }
            if let Some(reason) = super::stop_reason(deadline) {
                failure = Some(reason.during_process());
                break;
            }
            if bytes.len() != stdout_before {
                on_stdout(&bytes);
            }
            if exited.is_some() {
                break;
            }
            let now = Instant::now();
            if total != before {
                last_output = now;
            }
            let quiet = now.duration_since(last_output);
            if idle_timeout.is_some_and(|timeout| quiet >= timeout) {
                failure = Some("Process exceeded its configured output inactivity timeout.");
                break;
            }
            if progress && now.duration_since(last_report) >= Duration::from_secs(15) {
                super::progress(format_args!(
                    "Reviewer running: {}s elapsed; {}s since last process output.",
                    now.duration_since(started).as_secs(),
                    quiet.as_secs()
                ));
                last_report = now;
            }
            let mut remaining = Duration::from_millis(20);
            if let Some(deadline) = deadline {
                remaining = remaining.min(deadline.saturating_duration_since(now));
            }
            if let Some(timeout) = idle_timeout {
                remaining = remaining.min(timeout.saturating_sub(quiet));
            }
            let delay = remaining.as_millis().min(20) as libc::c_int;
            let mut fds = [
                libc::pollfd {
                    fd: if stdout_open { stdout.as_raw_fd() } else { -1 },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stderr.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // The only descriptors passed to poll are our owned, nonblocking pipes.
            let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, delay) };
            if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                failure = Some("Could not supervise process output safely.");
                break;
            }
        }
        if failure.is_some() {
            terminate(&mut child);
            // Preserve immediately available text without ever blocking on an
            // inherited descriptor. A full output budget must not grow further.
            if total < max_bytes {
                let _ = drain(&mut stdout, Some(&mut bytes), &mut total, max_bytes);
            }
        }
        Ok(Some(Capture {
            status: exited,
            stdout: bytes,
            stderr: diagnostics,
            failure,
        }))
    }

    #[test]
    fn expired_absolute_deadline_does_not_dispatch() {
        let scratch = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "touch dispatched"])
            .current_dir(scratch.path());
        assert!(
            supervise(
                &mut command,
                Stdio::null(),
                Some(Instant::now()),
                4096,
                false,
                None
            )
            .unwrap()
            .is_none()
        );
        assert!(!scratch.path().join("dispatched").exists());
    }

    #[test]
    fn absent_deadline_allows_quiet_process_to_finish_past_a_short_explicit_deadline() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 0.5; printf done"]);
        let capture = supervise(
            &mut command,
            Stdio::null(),
            Some(Instant::now() + Duration::from_millis(100)),
            4096,
            false,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            capture.failure,
            Some("Process exceeded its execution timeout.")
        );
        let capture = supervise(&mut command, Stdio::null(), None, 4096, true, None)
            .unwrap()
            .unwrap();
        assert!(capture.status.unwrap().success());
        assert_eq!(capture.stdout, b"done");
        assert_eq!(capture.failure, None);
    }

    #[test]
    fn inactivity_watchdog_resets_on_both_process_streams() {
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "sleep 0.6; printf a; sleep 0.6; printf b >&2; sleep 0.6; printf c",
        ]);
        let capture = supervise(
            &mut command,
            Stdio::null(),
            Some(Instant::now() + Duration::from_secs(5)),
            4096,
            true,
            Some(Duration::from_secs(1)),
        )
        .unwrap()
        .unwrap();
        assert!(capture.status.unwrap().success());
        assert_eq!(capture.stdout, b"ac");
        assert_eq!(capture.stderr, b"b");
        assert_eq!(capture.failure, None);
    }

    fn nonblocking(fd: RawFd) -> io::Result<()> {
        // fcntl borrows a live owned pipe and preserves its existing flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn drain(
        reader: &mut impl Read,
        mut capture: Option<&mut Vec<u8>>,
        total: &mut usize,
        max_bytes: usize,
    ) -> Result<bool, &'static str> {
        let mut buffer = [0_u8; 8192];
        loop {
            // Read one extra byte to distinguish exactly-at-cap output from overflow.
            let limit = buffer
                .len()
                .min(max_bytes.saturating_sub(*total).saturating_add(1));
            match reader.read(&mut buffer[..limit]) {
                Ok(0) => return Ok(false),
                Ok(count) => {
                    let kept = count.min(max_bytes.saturating_sub(*total));
                    if let Some(capture) = capture.as_deref_mut() {
                        capture.extend_from_slice(&buffer[..kept]);
                    }
                    *total += kept;
                    if count > kept {
                        return Err("Process exceeded the output limit.");
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err("Could not read process output."),
            }
        }
    }

    fn kill_group(child: &Child) {
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            // The child created its own process group before exec. Negative pid
            // targets that group, including descendants with inherited pipes.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }

    fn terminate(child: &mut Child) {
        kill_group(child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::{Adapter, Status, Transcript, permitted_tool};
    use serde_json::json;
    use std::path::Path;

    const COMPLETE: &str = concat!(
        "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"text\",\"text\":\"done\"}],\"stopReason\":\"stop\"}}\n",
        "{\"type\":\"agent_end\"}\n",
    );

    #[test]
    fn advisor_tail_preserves_primary_completion_but_makes_cost_unknown() {
        let priced = COMPLETE.replace(
            "\"role\":\"assistant\",",
            "\"role\":\"assistant\",\"model\":\"priced-model\",\"provider\":\"fixture\",\
             \"usage\":{\"cost\":{\"total\":0.25}},",
        );
        let primary = Transcript::parse(priced.as_bytes(), None).finish(true, None);
        assert_eq!(primary.estimated_cost_usd, Some(0.25));
        for kind in ["advisor_cost_changed", "advisor_yielded"] {
            let events = format!("{priced}{{\"type\":\"{kind}\"}}\n");
            let report = Transcript::parse(events.as_bytes(), None).finish(true, None);
            assert_eq!(report.status, Status::Complete);
            assert_eq!(report.estimated_cost_usd, None);
        }
    }

    #[test]
    fn primary_and_unknown_tails_require_another_terminal_event() {
        for kind in [
            "agent_start",
            "message_start",
            "agent_pause",
            "advisor_unknown",
            "unknown",
        ] {
            let events =
                format!("{COMPLETE}{{\"type\":\"{kind}\"}}\n{{\"type\":\"advisor_yielded\"}}\n");
            assert_eq!(
                Transcript::parse(events.as_bytes(), None)
                    .finish(true, None)
                    .status,
                Status::Incomplete
            );
            let events = format!("{events}{{\"type\":\"agent_end\"}}\n");
            assert_eq!(
                Transcript::parse(events.as_bytes(), None)
                    .finish(true, None)
                    .status,
                Status::Complete
            );
        }
    }

    #[test]
    fn advisor_tail_does_not_complete_a_yielded_primary() {
        let events = format!(
            "{COMPLETE}{{\"type\":\"agent_end\",\"isTerminal\":false}}\n\
             {{\"type\":\"advisor_cost_changed\"}}\n{{\"type\":\"advisor_yielded\"}}\n"
        );
        assert_eq!(
            Transcript::parse(events.as_bytes(), None)
                .finish(true, None)
                .status,
            Status::Incomplete
        );
    }

    #[test]
    fn read_only_tools_stay_inside_the_exported_tree() {
        let root = Path::new("/private/tmp/export/tree");
        let omp = |name: &str, args| permitted_tool(Adapter::Omp, root, Some(name), &args);
        for path in [
            "src/lib.rs",
            "./src/lib.rs",
            "README.md:1-50",
            "/private/tmp/export/tree/src/lib.rs:10-20",
            "/private/tmp/export/tree",
            "src/a.rs; tests/b.rs",
            "src;!**/*.test.ts",
            "apps/web/**/*.{ts,tsx}",
            "packages/@scope/pkg/app/(group)/[slug]/page.tsx:raw:2-4",
        ] {
            assert!(omp("read", json!({"path": path})), "{path}");
        }
        // OMP rewrites paths before it resolves them; every spelling that could
        // end outside the tree, or at a web address, is refused.
        for path in [
            "",
            "../outside",
            "src/../../outside",
            "./src/../Cargo.toml",
            "/etc/hosts",
            "/private/tmp/export/tree/../secret",
            "/private/tmp/export/tree-sibling/file",
            "~/.ssh/id_ed25519",
            "https://example.com/?q=leak",
            "https:/example.com/leak",
            "www.example.com/leak",
            "WWW.example.com",
            "ssh://host/file",
            "local:/notes.md",
            "file:///etc/hosts",
            "src/a.rs;/etc/hosts",
            "@/etc/hosts",
            "@~/.ssh/id_ed25519",
            ":/etc/hosts",
            ":../../outside",
            "\"/etc/hosts\"",
            "src/lib.rs,/etc/hosts",
            "src,www.example.com/leak",
            "src /etc",
            "{src,/etc}/hosts",
            "src{,@/etc/hosts",
            "{src,..}/..",
            "src\\ /etc",
            "%2e%2e/outside",
            "$HOME/.ssh/id_ed25519",
            "src/lib.rs:10,/etc/hosts",
            "agent:main",
            "src/lib.rs:+",
            "src/lib.rs:",
        ] {
            assert!(!omp("read", json!({"path": path})), "{path}");
            assert!(
                !omp("grep", json!({"pattern": "x", "path": path})),
                "{path}"
            );
        }
        assert!(!omp("read", json!({"path": "src/lib.rs", "url": "x"})));
        // Search and list default to the working directory; read needs a target.
        assert!(omp("grep", json!({"pattern": "https://"})));
        assert!(omp("glob", json!({})));
        assert!(!omp("read", json!({})));
        assert!(!omp("grep", json!({"pattern": "x", "path": 7})));
        for name in ["bash", "write", "edit", "Read"] {
            assert!(!omp(name, json!({"path": "src/lib.rs"})), "{name}");
        }
        let claude =
            |name: &str, args| permitted_tool(Adapter::ClaudeCode, root, Some(name), &args);
        assert!(claude(
            "Read",
            json!({"file_path": "/private/tmp/export/tree/a.py"})
        ));
        assert!(!claude("Read", json!({"file_path": "/etc/hosts"})));
        assert!(!claude("Read", json!({"path": "a.py"})));
        assert!(claude("Glob", json!({"pattern": "**/*.py"})));
        assert!(claude("Grep", json!({"pattern": "/etc/hosts"})));
        assert!(!claude("Glob", json!({"pattern": "/etc/host*"})));
        assert!(!claude("Glob", json!({"pattern": "../*"})));
        assert!(!claude("Bash", json!({"command": "ls"})));
    }
}
