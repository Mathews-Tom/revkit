use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::{json, value::RawValue};

use super::{Execution, NativeTurn, Status};

pub(super) fn configure(command: &mut Command, repository: bool) {
    // These settings override action permissions, not the operator's startup
    // customizations. The terminal sandbox does not confine Antigravity's own
    // file tools; repository paths must also pass the recorded-activity audit.
    let mut deny = vec![
        "write_file(*)",
        "command(*)",
        "unsandboxed(*)",
        "read_url(*)",
        "execute_url(*)",
        "mcp(*)",
    ];
    if !repository {
        deny.push("read_file(*)");
    }
    let settings = json!({
        "agentMode": "",
        "toolPermission": "request-review",
        "permissions": {"allow": [], "ask": [], "deny": deny},
    });
    command
        .args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--sandbox",
            "--settings",
        ])
        .arg(settings.to_string());
}

pub(super) fn input(prompt: &str) -> String {
    #[derive(Serialize)]
    struct Message<'a> {
        content: &'a str,
    }
    #[derive(Serialize)]
    struct Input<'a> {
        event: &'static str,
        message: Message<'a>,
    }

    let mut line = serde_json::to_string(&Input {
        event: "user",
        message: Message { content: prompt },
    })
    .expect("Antigravity stdin uses a string-only JSON envelope");
    line.push('\n');
    line
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum EventKind {
    Init,
    StepUpdate,
    Result,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    event: EventKind,
    conversation_id: Option<String>,
    init: Option<Init>,
    #[serde(borrow)]
    step_update: Option<Step<'a>>,
    result: Option<Terminal>,
}

#[derive(Deserialize)]
struct Init {
    cwd: PathBuf,
    model: Option<String>,
    permission_mode: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum StepKind {
    UserInput,
    AgentResponse,
    Tool,
    Checkpoint,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum StepState {
    Active,
    Done,
    Error,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step<'a> {
    conversation_id: String,
    step_index: u64,
    step_type: StepKind,
    state: StepState,
    text_delta: Option<String>,
    tool_name: Option<String>,
    #[serde(borrow)]
    tool_info: Option<ToolInfo<'a>>,
    #[serde(rename = "duration_seconds")]
    _duration: Option<f64>,
    #[serde(rename = "usage")]
    _usage: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolInfo<'a> {
    name: String,
    #[serde(borrow)]
    parameters: &'a RawValue,
    output: Option<IgnoredAny>,
    error: Option<ToolError>,
}

#[derive(Deserialize)]
struct ToolError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

impl ToolError {
    fn refused(&self) -> bool {
        self.kind == "TOOL_ERROR"
            && (self.message.starts_with("permission check failed for ")
                || self.message.starts_with("unknown tool: "))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFile {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "StartLine")]
    _start_line: Option<i64>,
    #[serde(rename = "EndLine")]
    _end_line: Option<i64>,
    #[serde(rename = "ByteOffset")]
    _byte_offset: Option<i64>,
}

struct Snapshot {
    link: PathBuf,
    root: PathBuf,
}

impl Snapshot {
    fn resolve(launch: &Path) -> Result<Self, &'static str> {
        let link = launch.join("snapshot");
        let root = link
            .canonicalize()
            .map_err(|_| "Antigravity review could not bind the committed snapshot.")?;
        Ok(Self { link, root })
    }

    fn contains_file(&self, value: &str) -> bool {
        if value.contains(['\\', ':']) || value.chars().any(char::is_control) {
            return false;
        }
        let path = Path::new(value);
        let relative = if path.is_absolute() {
            path.strip_prefix(&self.link)
                .or_else(|_| path.strip_prefix(&self.root))
        } else {
            path.strip_prefix(".")
                .unwrap_or(path)
                .strip_prefix("snapshot")
        };
        let Ok(relative) = relative else {
            return false;
        };
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return false;
        }
        let target = self.root.join(relative);
        // The export contains only ordinary files/directories. The single
        // launch-directory alias is allowed; a link within the export is not.
        target
            .canonicalize()
            .is_ok_and(|resolved| resolved == target)
            && target.is_file()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal {
    conversation_id: String,
    status: String,
    num_turns: u64,
    response: String,
    error: Option<String>,
    finished_reason: Option<String>,
    usage: Option<Usage>,
    #[serde(rename = "duration_seconds")]
    _duration: Option<f64>,
}

#[derive(Deserialize, Serialize)]
struct Usage {
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_tokens: Option<u64>,
}

#[derive(Default)]
struct Audit {
    tool_calls: usize,
    denied_tool_calls: usize,
    unsafe_tool: bool,
    failed_tool: bool,
}

enum Active<'a> {
    Response(usize),
    Tool(ToolInfo<'a>),
}

const BAD_STREAM: &str = "Antigravity reviewer returned a malformed or ambiguous event stream.";
const BAD_TERMINAL: &str =
    "Antigravity reviewer did not return a matching successful terminal result.";

fn collect(
    turn: &NativeTurn<'_>,
    audit: &mut Audit,
) -> Result<(String, Option<Usage>), &'static str> {
    // Decode each envelope directly so tool arguments can borrow their bytes.
    let mut events = turn
        .stdout
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .map(serde_json::from_slice::<Envelope<'_>>);
    let Some(Ok(Envelope {
        event: EventKind::Init,
        conversation_id: Some(conversation_id),
        init: Some(init),
        step_update: None,
        result: None,
    })) = events.next()
    else {
        return Err(BAD_STREAM);
    };
    if conversation_id.is_empty() || init.cwd.as_os_str() != turn.directory.as_os_str() {
        return Err(
            "Antigravity reviewer did not confirm the required launch directory and conversation.",
        );
    }
    if init.model.is_some_and(|model| model != turn.model) {
        return Err("Antigravity reviewer reported a different model selector.");
    }
    if init
        .permission_mode
        .is_some_and(|mode| mode != "request-review")
    {
        return Err("Antigravity reviewer reported an unexpected permission mode.");
    }
    let Some(Ok(Envelope {
        event: EventKind::StepUpdate,
        conversation_id: None,
        init: None,
        step_update: Some(user),
        result: None,
    })) = events.next()
    else {
        return Err(BAD_STREAM);
    };
    if user.conversation_id != conversation_id
        || user.step_index != 0
        || user.step_type != StepKind::UserInput
        || user.state != StepState::Done
        || user.text_delta.is_some()
        || user.tool_name.is_some()
        || user.tool_info.is_some()
    {
        return Err(BAD_STREAM);
    }

    let snapshot = turn
        .repository
        .then(|| Snapshot::resolve(turn.directory))
        .transpose()?;
    let mut index = 0;
    let mut active = None;
    let mut assistant_seen = false;
    let mut final_response = false;
    let mut reply = String::new();
    while let Some(event) = events.next() {
        let step = match event.map_err(|_| BAD_STREAM)? {
            Envelope {
                event: EventKind::StepUpdate,
                conversation_id: None,
                init: None,
                step_update: Some(step),
                result: None,
            } => step,
            Envelope {
                event: EventKind::Result,
                conversation_id: None,
                init: None,
                step_update: None,
                result: Some(result),
            } => {
                if result.conversation_id != conversation_id
                    || result.status != "SUCCESS"
                    || result.num_turns != 1
                    || result.error.is_some()
                    || result.finished_reason.is_some()
                    || active.is_some()
                    || !final_response
                    || reply.trim().is_empty()
                    || result.response != reply
                    || events.next().is_some()
                {
                    return Err(BAD_TERMINAL);
                }
                return Ok((reply, result.usage));
            }
            _ => return Err(BAD_STREAM),
        };
        let ordered = if active.is_some() {
            step.step_index == index
        } else {
            step.step_index > index
        };
        if !ordered || step.conversation_id != conversation_id {
            return Err(BAD_STREAM);
        }
        index = step.step_index;
        match (step.step_type, step.state, active.take()) {
            (StepKind::AgentResponse, state @ (StepState::Active | StepState::Done), previous) => {
                if step.tool_name.is_some() || step.tool_info.is_some() {
                    return Err(BAD_STREAM);
                }
                let start = match previous {
                    None => reply.len(),
                    Some(Active::Response(start)) => start,
                    Some(Active::Tool(_)) => return Err(BAD_STREAM),
                };
                if let Some(delta) = step.text_delta {
                    reply.push_str(&delta);
                } else if state == StepState::Active {
                    return Err(BAD_STREAM);
                }
                if state == StepState::Active {
                    active = Some(Active::Response(start));
                } else {
                    assistant_seen = true;
                    final_response = !reply[start..].trim().is_empty();
                }
            }
            (StepKind::Tool, state, previous) if assistant_seen && step.text_delta.is_none() => {
                final_response = false;
                let tool = step.tool_info.ok_or(BAD_STREAM)?;
                if tool.name.is_empty()
                    || step.tool_name.as_deref() != Some(tool.name.as_str())
                    || !tool.parameters.get().starts_with('{')
                {
                    return Err(BAD_STREAM);
                }
                match (state, previous) {
                    (StepState::Active, None) if tool.error.is_none() && tool.output.is_none() => {
                        active = Some(Active::Tool(tool));
                    }
                    (StepState::Done | StepState::Error, Some(Active::Tool(start)))
                        if start.name == tool.name
                            && start.parameters.get() == tool.parameters.get() =>
                    {
                        match tool.error {
                            Some(error) if !error.kind.is_empty() => {
                                audit.failed_tool = true;
                                audit.denied_tool_calls += usize::from(error.refused());
                            }
                            None if state == StepState::Done => {
                                if tool.name == "read_file"
                                    && snapshot.as_ref().is_some_and(|snapshot| {
                                        serde_json::from_str::<ReadFile>(tool.parameters.get())
                                            .is_ok_and(|args| snapshot.contains_file(&args.path))
                                    })
                                {
                                    audit.tool_calls += 1;
                                } else {
                                    audit.unsafe_tool = true;
                                }
                            }
                            _ => return Err(BAD_STREAM),
                        }
                    }
                    _ => return Err(BAD_STREAM),
                }
            }
            (StepKind::Checkpoint, StepState::Done, None)
                if final_response
                    && step.text_delta.is_none()
                    && step.tool_name.is_none()
                    && step.tool_info.is_none() => {}
            _ => return Err(BAD_STREAM),
        }
    }
    Err(BAD_TERMINAL)
}

pub(super) fn execution(turn: NativeTurn<'_>) -> Execution {
    let mut audit = Audit::default();
    let result = if let Some(failure) = turn.failure {
        Err(failure)
    } else if !turn.success {
        Err("Antigravity reviewer exited unsuccessfully.")
    } else {
        collect(&turn, &mut audit).and_then(|completion| {
            if audit.unsafe_tool {
                Err("Antigravity reviewer reported activity outside the allowed read scope.")
            } else if audit.failed_tool {
                Err("Antigravity reviewer reported a failed or refused tool action.")
            } else if turn.stderr.iter().any(|byte| !byte.is_ascii_whitespace()) {
                // Headless permission refusals can also be reported on stderr.
                Err("Antigravity reviewer reported diagnostics outside its event stream.")
            } else {
                Ok(completion)
            }
        })
    };
    let (status, final_text, usage, reason) = match result {
        Ok((text, usage)) => (
            Status::Complete,
            Some(text),
            usage.and_then(|usage| {
                let value = serde_json::to_value(usage).expect("Antigravity usage is integer-only");
                value
                    .as_object()
                    .is_some_and(|tokens| !tokens.is_empty())
                    .then_some(value)
            }),
            None,
        ),
        Err(reason) => (Status::Incomplete, None, None, Some(reason.to_owned())),
    };
    Execution {
        status,
        final_text,
        // The startup model field echoes the requested selector, not the provider model.
        model: None,
        provider: None,
        usage,
        estimated_cost_usd: None,
        reason,
        harness_version: Some(turn.version.to_owned()),
        native_inventory: None,
        tool_calls: audit.tool_calls,
        denied_tool_calls: audit.denied_tool_calls,
    }
}
