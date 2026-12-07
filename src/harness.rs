use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::runtime::{Adapter, Resolved};

// This is an isolation/protocol compatibility pin, not account-route qualification.
const CLAUDE_VERSION: &str = "2.1.337";
const CLAUDE_SYSTEM_PROMPT: &str = "You are an independent reviewer. Use only the supplied review request. Return only the requested JSON.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Complete,
    Incomplete,
    Unavailable,
}

#[derive(Debug)]
pub(crate) struct Execution {
    pub(crate) status: Status,
    pub(crate) final_text: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) usage: Option<serde_json::Value>,
    pub(crate) reason: Option<String>,
    pub(crate) harness_version: Option<String>,
}

impl Execution {
    fn unavailable(reason: &str) -> Self {
        Self {
            status: Status::Unavailable,
            final_text: None,
            model: None,
            provider: None,
            usage: None,
            reason: Some(reason.to_owned()),
            harness_version: None,
        }
    }
}

pub(crate) fn run(runtime: &Resolved, prompt: &str, timeout: Duration) -> Execution {
    #[cfg(unix)]
    {
        unix::run(runtime, prompt, timeout)
    }
    #[cfg(not(unix))]
    {
        let _ = (runtime, prompt, timeout);
        Execution::unavailable(
            "Reviewer process-group supervision is unavailable on this platform.",
        )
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
    bounded_with_cap(command, timeout, 1024 * 1024)
}

pub(crate) fn bounded_with_cap(
    command: &mut std::process::Command,
    timeout: Duration,
    max_bytes: usize,
) -> Result<std::process::Output, &'static str> {
    #[cfg(unix)]
    {
        unix::bounded(command, timeout, max_bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = (command, timeout, max_bytes);
        Err("Process-group supervision is unavailable on this platform.")
    }
}

pub(crate) fn install_interrupts() -> std::io::Result<()> {
    #[cfg(unix)]
    unix::install_interrupts()?;
    Ok(())
}

pub(crate) fn interrupted() -> bool {
    #[cfg(unix)]
    return unix::interrupted();
    #[cfg(not(unix))]
    false
}

#[derive(Default)]
struct Transcript {
    final_text: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    usage: Option<serde_json::Value>,
    stopped: bool,
    provider_error_status: Option<u64>,
    terminal: bool,
    tools: bool,
    malformed: bool,
}

impl Transcript {
    fn parse(bytes: &[u8]) -> Self {
        let mut transcript = Self::default();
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
            // These explicit advisor-only notifications cannot resume primary work.
            // Confirmed in OMP's AgentSessionEvent and RPC wire event definitions.
            if matches!(kind, "advisor_yielded" | "advisor_cost_changed") {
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
                        transcript.assistant(message, true);
                    }
                    if event.get("toolResults").is_some_and(nonempty) {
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
                        transcript.tools |= messages.iter().any(has_tool_call);
                        // A final snapshot can salvage text, but cannot replace
                        // the required assistant message_end/turn_end evidence.
                        if transcript.final_text.is_none()
                            && let Some(message) = messages.iter().rev().find(|message| {
                                message.get("role").and_then(serde_json::Value::as_str)
                                    == Some("assistant")
                            })
                        {
                            transcript.assistant(message, false);
                        }
                    }
                }
                "tool_execution_start" | "tool_execution_update" | "tool_execution_end" => {
                    transcript.tools = true;
                }
                _ => {}
            }
        }
        transcript
    }

    fn assistant(&mut self, message: &serde_json::Value, ended: bool) {
        if let Some(model) = message.get("model").and_then(serde_json::Value::as_str)
            && !model.is_empty()
        {
            self.model = Some(model.to_owned());
        }
        if let Some(provider) = message.get("provider").and_then(serde_json::Value::as_str)
            && !provider.is_empty()
        {
            self.provider = Some(provider.to_owned());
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
                    && value.is_number()
                {
                    tokens.insert(key.to_owned(), value.clone());
                }
            }
            self.usage = (!tokens.is_empty()).then_some(serde_json::Value::Object(tokens));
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
        self.tools |= tool_call;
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
                Some("OMP exited unsuccessfully.")
            } else if self.malformed {
                Some("OMP returned an invalid event stream.")
            } else if self.tools {
                Some("OMP attempted tool use.")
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
            usage: self.usage,
            reason,
            harness_version: None,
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
// demonstrate that the actual invocation had an empty tool surface.
fn claude_execution(
    bytes: &[u8],
    success: bool,
    failure: Option<&str>,
    selector: &str,
    scratch: &Path,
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
                for (key, reason) in [
                    (
                        "tools",
                        "Claude Code initial isolation metadata: tools must be an empty array.",
                    ),
                    (
                        "mcp_servers",
                        "Claude Code initial isolation metadata: mcp_servers must be an empty array.",
                    ),
                    (
                        "skills",
                        "Claude Code initial isolation metadata: skills must be an empty array.",
                    ),
                    (
                        "slash_commands",
                        "Claude Code initial isolation metadata: slash_commands must be an empty array.",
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
                let known_agents = event["agents"].as_array().is_some_and(|agents| {
                    agents.iter().all(|agent| {
                        matches!(
                            agent.as_str(),
                            Some(
                                "claude"
                                    | "Explore"
                                    | "general-purpose"
                                    | "Plan"
                                    | "statusline-setup"
                            )
                        )
                    })
                });
                let mut builtin_plugins = true;
                if let Some(plugins) = event["plugins"].as_array() {
                    for plugin in plugins {
                        if !plugin.is_object() {
                            diagnostics
                                .insert("Claude Code plugin metadata: an entry is not an object.");
                            builtin_plugins = false;
                            continue;
                        }
                        match plugin["path"].as_str() {
                            Some("builtin") => {}
                            Some(_) => {
                                diagnostics.insert("Claude Code plugin metadata: an entry has a non-built-in path.");
                                builtin_plugins = false;
                            }
                            None => {
                                diagnostics.insert(
                                    "Claude Code plugin metadata: an entry lacks a string path.",
                                );
                                builtin_plugins = false;
                            }
                        }
                        match plugin["source"].as_str() {
                            Some(
                                "cc-plugin-agents-md@builtin"
                                | "cc-plugin-privacy@builtin"
                                | "cc-plugin-plugin-authoring@builtin"
                                | "cc-plugin-verbs@builtin",
                            ) => {}
                            source => {
                                builtin_plugins = false;
                                diagnostics.insert(match source {
                                    Some("cc-plugin-telemetry@builtin") if plugin["path"] == "builtin" => "Claude Code plugin metadata: telemetry source reported with a built-in path; not recognized.",
                                    Some("cc-plugin-telemetry@builtin") => "Claude Code plugin metadata: telemetry source reported without a built-in path; not recognized.",
                                    // Diagnostic-only exact-name candidates from the pinned
                                    // executable's literal inventory. A match is not provenance.
                                    Some("cc-plugin-claude-test@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-claude-test@builtin.",
                                    Some("cc-plugin-diff@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-diff@builtin.",
                                    Some("cc-plugin-easel@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-easel@builtin.",
                                    Some("cc-plugin-example-prompts@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-example-prompts@builtin.",
                                    Some("cc-plugin-hipaa-default@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-hipaa-default@builtin.",
                                    Some("cc-plugin-keep-awake@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-keep-awake@builtin.",
                                    Some("cc-plugin-mermaid@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-mermaid@builtin.",
                                    Some("cc-plugin-mods-guide@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-mods-guide@builtin.",
                                    Some("cc-plugin-promos@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-promos@builtin.",
                                    Some("cc-plugin-responsive-mode@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-responsive-mode@builtin.",
                                    Some("cc-plugin-sec-default@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-sec-default@builtin.",
                                    Some("cc-plugin-terminal-progress@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-terminal-progress@builtin.",
                                    Some("cc-plugin-tips@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-tips@builtin.",
                                    Some("cc-plugin-title-mark@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-title-mark@builtin.",
                                    Some("cc-plugin-you-should-know@builtin") => "Claude Code plugin metadata: unrecognized executable-name source claim: cc-plugin-you-should-know@builtin.",
                                    Some(source) if source.ends_with("@builtin") => "Claude Code plugin metadata: an unrecognized built-in source claim.",
                                    Some(_) => "Claude Code plugin metadata: an unrecognized source.",
                                    None => "Claude Code plugin metadata: an entry lacks a string source.",
                                });
                            }
                        }
                    }
                } else {
                    diagnostics
                        .insert("Claude Code plugin metadata: plugins is missing or not an array.");
                    builtin_plugins = false;
                }
                let correct_directory = event["cwd"]
                    .as_str()
                    .is_some_and(|cwd| Path::new(cwd) == scratch);
                if !known_agents {
                    diagnostics.insert("Claude Code initial isolation metadata: agents must be an array of recognized built-in agents.");
                }
                if !builtin_plugins {
                    diagnostics.insert("Claude Code initial isolation metadata: plugins must be an array of recognized built-in plugins.");
                }
                if !correct_directory {
                    diagnostics.insert("Claude Code initial isolation metadata: cwd did not match the isolated working directory.");
                }
                if event["claude_code_version"] != CLAUDE_VERSION {
                    diagnostics.insert("Claude Code initial isolation metadata: claude_code_version did not match the supported version.");
                }
                if event["permissionMode"] != "dontAsk" {
                    diagnostics.insert("Claude Code initial isolation metadata: permissionMode did not match the required mode.");
                }
                if event["model"] != selector {
                    diagnostics
                        .insert("Claude Code initial model did not match the requested model.");
                }
            }
            // Pinned 2.1.337 emits this informational counter before assistant
            // thinking/text blocks. It is not a verdict or evidence of tool use.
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
                    Some(id)
                        if !id.is_empty()
                            && message_id.as_deref().is_none_or(|current| current == id) =>
                    {
                        if message_id.is_none() {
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
                                "Claude Code assistant model did not match the requested model.",
                            );
                        }
                    }
                    _ => malformed = true,
                }
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        match block["type"].as_str() {
                            Some("text") => match block["text"].as_str() {
                                Some(part) => text.push_str(part),
                                None => malformed = true,
                            },
                            Some("thinking" | "redacted_thinking") => {}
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
            Some("result") if initialized => {
                terminal = true;
                stopped = event["subtype"] == "success"
                    && event["is_error"] == false
                    && event["stop_reason"] == "end_turn"
                    && event["terminal_reason"] == "completed"
                    && event["num_turns"] == 1
                    && event["result"]
                        .as_str()
                        .is_some_and(|result| result.trim() == text.trim())
                    && !text.trim().is_empty();
                // A terminal snapshot can salvage valid findings when earlier
                // assistant records were lost, but cannot settle coverage.
                if text.trim().is_empty()
                    && let Some(result) = event["result"].as_str()
                {
                    text = result.to_owned();
                }
                if !event["permission_denials"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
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
    normalize_claude_completion(&mut text);
    Execution {
        status: if reason.is_none() {
            Status::Complete
        } else {
            Status::Incomplete
        },
        final_text: (!text.trim().is_empty()).then_some(text),
        model,
        // The CLI's model accounting provider label does not identify the
        // actual endpoint/account route (even a local stub may report firstParty).
        provider: None,
        usage,
        reason,
        harness_version: Some(CLAUDE_VERSION.to_owned()),
    }
}

#[cfg(unix)]
mod unix {
    use super::{
        Adapter, CLAUDE_SYSTEM_PROMPT, CLAUDE_VERSION, Execution, Resolved, Transcript,
        claude_execution,
    };
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Output, Stdio};
    use std::time::{Duration, Instant};

    const OUTPUT_CAP: usize = 1024 * 1024;

    pub(super) fn run(runtime: &Resolved, prompt: &str, timeout: Duration) -> Execution {
        let adapter = runtime.adapter;
        let model = runtime.model.as_deref();
        let start = Instant::now();
        let Some(executable) = super::available_executable(&runtime.executable) else {
            return Execution::unavailable(
                "Could not resolve the configured reviewer executable path.",
            );
        };
        let executable = if adapter == Adapter::ClaudeCode {
            match executable.canonicalize() {
                Ok(path) => path,
                Err(_) => {
                    return Execution::unavailable(
                        "Could not canonicalize the native reviewer executable.",
                    );
                }
            }
        } else {
            executable
        };
        let Ok(scratch) = tempfile::tempdir() else {
            return Execution::unavailable(
                "Could not create an isolated reviewer working directory.",
            );
        };
        let Ok(directory) = scratch.path().canonicalize() else {
            return Execution::unavailable(
                "Could not canonicalize the isolated reviewer working directory.",
            );
        };
        let mut command = Command::new(&executable);
        match adapter {
            Adapter::Omp => command.args([
                "--print",
                "--mode",
                "json",
                "--no-session",
                "--no-extensions",
                "--no-tools",
                "--no-skills",
                "--no-rules",
                "--no-context-files",
                "--no-title",
                "--no-lsp",
                "--offline",
            ]),
            Adapter::ClaudeCode => {
                // Fail before disclosing a request to an untested CLI or known
                // machine-managed settings. Never override nested-session guards.
                if managed_claude_settings() || std::env::var_os("CLAUDECODE").is_some() {
                    return Execution::unavailable(
                        "Native Claude Code requires an unmanaged, independent local invocation.",
                    );
                }
                if !model.is_some_and(|selector| adapter.exact_selector(selector)) {
                    return Execution::unavailable(
                        "Native Claude Code requires an explicit dated model ID.",
                    );
                }
                let Some(identity) = executable_identity(&executable) else {
                    return Execution::unavailable(
                        "Could not identify the native reviewer executable.",
                    );
                };
                let version = match bounded(
                    Command::new(&executable)
                        .arg("--version")
                        .current_dir(&directory),
                    timeout.saturating_sub(start.elapsed()),
                    4096,
                ) {
                    Ok(output) => output,
                    Err(reason) => return Execution::unavailable(reason),
                };
                if !version.status.success()
                    || String::from_utf8_lossy(&version.stdout).trim()
                        != format!("{CLAUDE_VERSION} (Claude Code)")
                {
                    return Execution::unavailable(
                        "Unsupported native Claude Code version or failed local version check.",
                    );
                }
                if executable_identity(&executable) != Some(identity) {
                    return Execution::unavailable(
                        "Native Claude Code executable changed during its version check.",
                    );
                }
                command
                    .args([
                        "--print",
                        "--output-format",
                        "stream-json",
                        "--verbose",
                        "--input-format",
                        "text",
                        "--no-session-persistence",
                        "--strict-mcp-config",
                        "--setting-sources",
                        "",
                        "--tools",
                        "",
                        "--disable-slash-commands",
                        "--no-chrome",
                        "--settings",
                        "{\"disableAllHooks\":true}",
                        "--permission-mode",
                        "dontAsk",
                        "--permission-prompts",
                        "none",
                        "--system-prompt",
                        CLAUDE_SYSTEM_PROMPT,
                    ])
                    .env("DISABLE_AUTOUPDATER", "1")
                    .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
                    .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
            }
        };
        if let Some(model) = model {
            command.arg("--model").arg(model);
        }
        command
            .arg("--")
            .arg(prompt)
            .current_dir(&directory)
            .env("PWD", &directory);
        let remaining = if adapter == Adapter::ClaudeCode {
            timeout.saturating_sub(start.elapsed())
        } else {
            timeout
        };
        if remaining.is_zero() {
            return Execution::unavailable(
                "Reviewer deadline elapsed before the review could start.",
            );
        }
        match supervise(&mut command, remaining, OUTPUT_CAP) {
            Ok(capture) => {
                let success = capture.status.is_some_and(|status| status.success());
                match adapter {
                    Adapter::Omp => {
                        Transcript::parse(&capture.stdout).finish(success, capture.failure)
                    }
                    Adapter::ClaudeCode => claude_execution(
                        &capture.stdout,
                        success,
                        capture.failure,
                        model.expect("native model required"),
                        &directory,
                    ),
                }
            }
            Err(reason) => Execution::unavailable(reason),
        }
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

    pub(super) fn bounded(
        command: &mut Command,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Output, &'static str> {
        let capture = supervise(command, timeout, max_bytes)?;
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

    pub(super) fn install_interrupts() -> io::Result<()> {
        // The handler only sets a lock-free flag. Cleanup happens in the owner thread.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = interrupt as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                if libc::sigaction(signal, &action, std::ptr::null_mut()) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        Ok(())
    }

    fn supervise(
        command: &mut Command,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Capture, &'static str> {
        if interrupted() {
            return Ok(Capture {
                status: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                failure: Some("Process cancelled by operator interrupt."),
            });
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let start = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|_| "Could not start the process.")?;
        let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take())
        else {
            terminate(&mut child);
            return Err("Could not capture process output.");
        };
        if nonblocking(stdout.as_raw_fd()).is_err() || nonblocking(stderr.as_raw_fd()).is_err() {
            terminate(&mut child);
            return Err("Could not supervise process output safely.");
        }
        let mut bytes = Vec::new();
        let mut diagnostics = Vec::new();
        let mut total = 0;
        let mut stdout_open = true;
        let mut stderr_open = true;
        let mut exited = None;
        let mut failure = None;
        loop {
            if interrupted() {
                failure = Some("Process cancelled by operator interrupt.");
                break;
            }
            if start.elapsed() >= timeout {
                failure = Some("Process exceeded its execution timeout.");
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
            if stdout_open {
                match drain(&mut stdout, Some(&mut bytes), &mut total, max_bytes) {
                    Ok(open) => stdout_open = open,
                    Err(reason) => {
                        failure = Some(reason);
                        break;
                    }
                }
            }
            if stderr_open {
                match drain(&mut stderr, Some(&mut diagnostics), &mut total, max_bytes) {
                    Ok(open) => stderr_open = open,
                    Err(reason) => {
                        failure = Some(reason);
                        break;
                    }
                }
            }
            if exited.is_some() {
                break;
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            let delay = remaining.as_millis().min(20) as libc::c_int;
            let mut fds = [
                libc::pollfd {
                    fd: if stdout_open { stdout.as_raw_fd() } else { -1 },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if stderr_open { stderr.as_raw_fd() } else { -1 },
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
        Ok(Capture {
            status: exited,
            stdout: bytes,
            stderr: diagnostics,
            failure,
        })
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
                        return Err("Process exceeded the combined output limit.");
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
    use super::{Status, Transcript};

    const COMPLETE: &str = concat!(
        "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",",
        "\"content\":[{\"type\":\"text\",\"text\":\"done\"}],\"stopReason\":\"stop\"}}\n",
        "{\"type\":\"agent_end\"}\n",
    );

    #[test]
    fn advisor_tail_preserves_primary_completion() {
        let events = format!(
            "{COMPLETE}{{\"type\":\"advisor_cost_changed\"}}\n{{\"type\":\"advisor_yielded\"}}\n"
        );
        assert_eq!(
            Transcript::parse(events.as_bytes())
                .finish(true, None)
                .status,
            Status::Complete
        );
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
                Transcript::parse(events.as_bytes())
                    .finish(true, None)
                    .status,
                Status::Incomplete
            );
            let events = format!("{events}{{\"type\":\"agent_end\"}}\n");
            assert_eq!(
                Transcript::parse(events.as_bytes())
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
            Transcript::parse(events.as_bytes())
                .finish(true, None)
                .status,
            Status::Incomplete
        );
    }
}
