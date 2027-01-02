//! Read-only inspection of operator-supplied review exports. These are not run receipts.
use std::io::{BufReader, Read};
use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::{Execution, Status, normalize_claude_completion};
use crate::local_records::{open_regular, read_regular};
use crate::plan::digest;
use crate::receipt::InputBinding;
use crate::review::{self, Validation};
use crate::snapshot::{Comparison, Git, MAX_REVIEW_TREE_LIST_BYTES};
use crate::{Result, SCHEMA_VERSION};

const MAX_EXPORT_BYTES: usize = 1024 * 1024;
// Allow the ordinary plan plus its optional repository inventory. JSON escaping
// can use six bytes per path byte; the Git listing already bounds path framing.
const MAX_PLAN_BYTES: u64 = 4 * 1024 * 1024 + 6 * MAX_REVIEW_TREE_LIST_BYTES;

#[derive(Clone, Copy, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Adapter {
    ClaudeCode,
    Codex,
    Antigravity,
}

#[derive(Deserialize)]
struct PlanExport {
    kind: String,
    schema_version: u8,
    comparison: Comparison,
    input_binding: InputBinding,
}

#[derive(Serialize)]
pub(crate) struct Inspection {
    kind: &'static str,
    schema_version: u8,
    adapter: Adapter,
    source_format: &'static str,
    comparison: Comparison,
    input_binding: InputBinding,
    result_sha256: String,
    pub(crate) validation_complete: bool,
    authenticates_execution: bool,
    changes_review_verdict: bool,
    #[serde(flatten)]
    evidence: Validation,
}

#[derive(Deserialize)]
struct ClaudeResult {
    #[serde(rename = "type")]
    kind: String,
    subtype: String,
    is_error: bool,
    result: String,
}

fn claude(bytes: &[u8]) -> Result<String> {
    let mut result: ClaudeResult =
        serde_json::from_slice(bytes).map_err(|_| "Expected a Claude Code JSON result object")?;
    if result.kind != "result" || result.subtype != "success" || result.is_error {
        return Err("Claude Code export does not declare success".into());
    }
    normalize_claude_completion(&mut result.result);
    Ok(result.result)
}

fn codex_metadata_advisory(item: &Value) -> bool {
    item["type"] == "error"
        && item["message"].as_str().is_some_and(|message| {
            message
                .strip_prefix("Model metadata for `")
                .and_then(|message| message.strip_suffix("` not found. Defaulting to fallback metadata; this can degrade performance and cause issues."))
                .is_some_and(|model| {
                    !model.is_empty()
                        && model.len() <= 256
                        && model.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_./:".contains(&byte))
                })
        })
}

fn codex(bytes: &[u8]) -> Result<String> {
    let mut thread = false;
    let mut advisory = false;
    let mut started = false;
    let mut completed = false;
    let mut message = None;
    for line in bytes.split(|&byte| byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let event: Value = serde_json::from_slice(line).map_err(|_| "Invalid Codex JSONL event")?;
        if completed {
            return Err("Unexpected event after completed Codex turn".into());
        }
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") if !thread && !started => thread = true,
            // Observed in Codex CLI 0.171.0. It is not execution evidence
            // and does not permit errors within or after a turn.
            Some("item.completed")
                if thread && !started && !advisory && codex_metadata_advisory(&event["item"]) =>
            {
                advisory = true;
            }
            Some("turn.started") if thread && !started => started = true,
            Some("item.started" | "item.updated" | "item.completed") if started => {
                let item = event.get("item").ok_or("Missing Codex event item")?;
                match item.get("type").and_then(Value::as_str) {
                    Some("reasoning") => {}
                    Some("agent_message")
                        if event["type"] == "item.completed" && message.is_none() =>
                    {
                        message = Some(
                            item.get("text")
                                .and_then(Value::as_str)
                                .ok_or("Missing Codex assistant result text")?
                                .to_owned(),
                        );
                    }
                    _ => {
                        return Err(
                            "Unsupported or ambiguous Codex item in offline review export".into(),
                        );
                    }
                }
            }
            Some("turn.completed") if started && message.is_some() => completed = true,
            _ => return Err("Unsupported, failed or out-of-order Codex export event".into()),
        }
    }
    if !completed {
        return Err("Codex export has no completed turn".into());
    }
    message.ok_or_else(|| "Codex export has no final assistant result".into())
}

#[derive(Deserialize)]
struct AntigravityEventMarker<'a> {
    #[serde(rename = "event")]
    _event: &'a str,
}

fn antigravity(bytes: &[u8]) -> Result<(String, &'static str)> {
    let text = std::str::from_utf8(bytes)?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines
        .next()
        .filter(|line| serde_json::from_str::<AntigravityEventMarker<'_>>(line).is_ok())
    else {
        return Ok((text.to_owned(), "manual_final_json"));
    };

    let init: Value = serde_json::from_str(first).map_err(|_| "Invalid Antigravity JSONL event")?;
    let conversation = init["conversation_id"]
        .as_str()
        .filter(|id| !id.is_empty() && init["event"] == "init" && init["init"].is_object())
        .ok_or("Antigravity export has no initial conversation")?;
    let mut user_done = false;
    let mut response_done = false;
    let mut step_index = 0;
    let mut assistant = String::new();
    while let Some(line) = lines.next() {
        let event: Value =
            serde_json::from_str(line).map_err(|_| "Invalid Antigravity JSONL event")?;
        match event["event"].as_str() {
            Some("step_update") => {
                let step = &event["step_update"];
                if !step["tool_name"].is_null() || !step["tool_info"].is_null() {
                    return Err("Antigravity offline import does not accept tool activity".into());
                }
                match (
                    step["conversation_id"].as_str(),
                    step["step_type"].as_str(),
                    step["step_index"].as_u64(),
                    step["state"].as_str(),
                ) {
                    (Some(id), Some("user_input"), Some(0), Some("DONE"))
                        if id == conversation && !user_done && step["text_delta"].is_null() =>
                    {
                        user_done = true;
                    }
                    (
                        Some(id),
                        Some("agent_response"),
                        Some(1),
                        Some(state @ ("ACTIVE" | "DONE")),
                    ) if id == conversation && user_done && !response_done => {
                        match step["text_delta"].as_str() {
                            Some(delta) => assistant.push_str(delta),
                            None if state == "DONE" && step["text_delta"].is_null() => {}
                            None => return Err("Missing Antigravity assistant text delta".into()),
                        }
                        response_done = state == "DONE";
                        step_index = 1;
                    }
                    (Some(id), Some("checkpoint"), Some(index), Some("DONE"))
                        if id == conversation
                            && response_done
                            && index > step_index
                            && step["text_delta"].is_null() =>
                    {
                        step_index = index;
                    }
                    _ => return Err("Unsupported or ambiguous Antigravity export step".into()),
                }
            }
            Some("result") if response_done => {
                let result = &event["result"];
                if result["conversation_id"].as_str() == Some(conversation)
                    && result["status"] == "SUCCESS"
                    && result["num_turns"] == 1
                    && result["error"].is_null()
                    && result["finished_reason"].is_null()
                    && !assistant.trim().is_empty()
                    && result["response"].as_str() == Some(assistant.as_str())
                    && lines.next().is_none()
                {
                    return Ok((assistant, "antigravity_jsonl_turn"));
                }
                return Err("Failed, conflicting or repeated Antigravity terminal result".into());
            }
            _ => return Err("Unsupported, failed or out-of-order Antigravity export event".into()),
        }
    }
    Err("Antigravity export has no completed turn".into())
}

pub(crate) fn inspect(
    git: &Git,
    comparison: Comparison,
    requirements: &str,
    adapter: Adapter,
    plan_file: &Path,
    result_file: &Path,
) -> Result<Inspection> {
    // Inspection needs the binding, not a copy of the potentially large path list.
    let mut plan = BufReader::new(open_regular(plan_file)?).take(MAX_PLAN_BYTES + 1);
    let imported_plan = serde_json::from_reader::<_, PlanExport>(&mut plan);
    if plan.limit() == 0 {
        return Err("Local file exceeds its byte limit".into());
    }
    let imported_plan =
        imported_plan.map_err(|_| "Expected a plan JSON export with exact input binding")?;
    let prepared = imported_plan
        .input_binding
        .prepare(git, comparison, requirements)?;
    let input_binding = InputBinding::capture(&prepared, requirements)?;
    if imported_plan.kind != "plan"
        || imported_plan.schema_version != SCHEMA_VERSION
        || imported_plan.comparison != prepared.plan.comparison
        || imported_plan.input_binding != input_binding
    {
        return Err(
            "Offline result plan does not match independently pinned committed inputs".into(),
        );
    }
    if prepared.plan.admission.status != "admitted" || prepared.prompt.is_none() {
        return Err(
            "Offline result inspection needs an admitted single-request review plan".into(),
        );
    }
    let bytes = read_regular(result_file, MAX_EXPORT_BYTES)?;
    let (text, source_format) = match adapter {
        Adapter::ClaudeCode => (claude(&bytes)?, "claude_code_json_result"),
        Adapter::Codex => (codex(&bytes)?, "codex_jsonl_turn"),
        Adapter::Antigravity => antigravity(&bytes)?,
    };
    // Treat the supplied final result as data only. Complete here means the
    // submitted document declares completion, not that a runtime was observed.
    let execution = Execution {
        status: Status::Complete,
        final_text: Some(text),
        model: None,
        provider: None,
        usage: None,
        estimated_cost_usd: None,
        reason: None,
        harness_version: None,
        native_inventory: None,
        tool_calls: 0,
        denied_tool_calls: 0,
    };
    let evidence = review::validate(git, &prepared.plan, &prepared.anchors, &execution)?;
    Ok(Inspection {
        kind: "offline_result_inspection",
        schema_version: SCHEMA_VERSION,
        adapter,
        source_format,
        comparison: prepared.plan.comparison,
        input_binding,
        result_sha256: digest(&bytes),
        validation_complete: evidence.reasons.is_empty(),
        authenticates_execution: false,
        changes_review_verdict: false,
        evidence,
    })
}
