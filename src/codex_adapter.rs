//! Codex exec JSONL and its optional snapshot-only MCP transport.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path};
use std::process::Command;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Execution, NativeTurn, Status, inside};
use crate::codex_worker::{READER_ENTRY, SERVER};

const NAMESPACE: &str = "mcp__revkit_review_snapshot";
const VERIFY: &str = "verify_scope";
const READ: &str = "read_file";
const VERIFIED: &str = "Revkit committed snapshot is available.";
const BRIDGE_WITNESS: &str = "REVKIT_CODEX_BRIDGE_WITNESS";
const BRIDGE_SCOPE: &str = "project_root_markers=[]";
pub(super) const BRIDGE_UNAVAILABLE: &str = "Codex snapshot bridge was unavailable before reviewer dispatch. Check Codex MCP status support and the policy for revkit_review_snapshot.";
pub(super) const WORKER_UNAVAILABLE: &str = "Managed Codex requirements or the expected MCP tool set could not be confirmed before reviewer dispatch. Check Codex app-server support and the installed worker policy.";
const REFUSED: &str = "Revkit could not read the requested snapshot text. Use a relative file path and, for large files, a smaller line range or byte pagination.";
const CODE_HOST_DISABLED: &str = "Code Mode is unavailable because code-mode host is disabled. Code mode will fail closed; enable `features.code_mode_host` and install `codex-code-mode-host`.";
const MAX_RESPONSE: usize = 32 * 1024;
const PAGE_PREFIX: &str = "Next byte_offset: ";
const PAGE_SEPARATOR: &str = "\n\n";
const PAGE_OVERHEAD: usize =
    PAGE_PREFIX.len() + (u64::MAX.ilog10() as usize + 1) + PAGE_SEPARATOR.len();
const PAGE_BYTES: usize = MAX_RESPONSE - PAGE_OVERHEAD;
const MAX_LINES: usize = 200;
const MAX_REQUEST: u64 = 64 * 1024;

pub(super) fn configure(
    command: &mut Command,
    repository: bool,
    managed: bool,
) -> io::Result<Option<Bridge>> {
    command.args([
        "exec",
        "--json",
        "--ephemeral",
        "--skip-git-repo-check",
        "--color",
        "never",
        "--sandbox",
        "read-only",
        "--disable",
        "shell_tool",
        "--disable",
        "unified_exec",
        "--disable",
        "code_mode_only",
        "--disable",
        "default_mode_request_user_input",
        "--disable",
        "view_image",
        "--disable",
        "image_generation",
        "--disable",
        "multi_agent_v2",
        "-c",
        "agents.enabled=false",
        "-c",
        "approval_policy=\"never\"",
        "-c",
        "web_search=\"disabled\"",
        // Model metadata can still advertise functions.exec. Disable its host,
        // not just the feature that selects code mode for other models.
        "-c",
        "features.code_mode_host={enabled=false,disable_in_process_fallback=false}",
    ]);
    command.arg("-c").arg(format!(
        "features.code_mode={{enabled=false,direct_only_tool_namespaces=[\"{NAMESPACE}\"]}}"
    ));
    // JSONL omits some dispatched tools and unsupported calls. The native
    // trace-safe target reports tool identity, not arguments or file content.
    command.env(
        "RUST_LOG",
        "warn,codex_core::tools::router=error,codex_otel.trace_safe=info",
    );
    if !repository {
        if managed {
            managed_diff(command);
        }
        return Ok(None);
    }
    let launch = command
        .get_current_dir()
        .ok_or_else(|| io::Error::other("Missing Codex review launch directory"))?;
    let bridge = Bridge::new(launch)?;
    bridge.install(command);
    Ok(Some(bridge))
}

pub(super) struct Bridge {
    config: String,
    witness: String,
}

impl Bridge {
    fn new(launch: &Path) -> io::Result<Self> {
        let root = launch.join("snapshot").canonicalize()?;
        let exe = std::env::current_exe()?.canonicalize()?;
        let root = root
            .to_str()
            .ok_or_else(|| io::Error::other("Codex snapshot path must be UTF-8"))?;
        let exe = exe
            .to_str()
            .ok_or_else(|| io::Error::other("Revkit executable path must be UTF-8"))?;
        // Each launch has a private working directory, including units sharing a
        // snapshot. A catalog from an earlier launch cannot prove this bridge ran.
        let witness = crate::plan::digest(launch.as_os_str().as_encoded_bytes());
        let config = format!(
            "mcp_servers.{SERVER}={{command={},args=[\"{READER_ENTRY}\",{root}],cwd={root},env={{{BRIDGE_WITNESS}=\"{witness}\"}},required=true,enabled_tools=[\"{VERIFY}\",\"{READ}\"],startup_readiness=\"connection\",default_tools_approval_mode=\"approve\",omit_tools_from=[\"deferred\",\"code_mode\"]}}",
            toml::Value::String(exe.to_owned()),
            root = toml::Value::String(root.to_owned()),
        );
        Ok(Self { config, witness })
    }

    fn install(&self, command: &mut Command) {
        // The named status request is global. Keep project layers from ancestors
        // of TMPDIR out of the actual review so both resolve the same bridge.
        command.args(["-c", BRIDGE_SCOPE, "-c", &self.config]);
    }

    fn matches_server(&self, server: &Value) -> bool {
        let Some(tools) = server["tools"].as_object() else {
            return false;
        };
        server["name"] == SERVER
            && server["pluginId"].is_null()
            && server["httpOrigin"].is_null()
            && server["httpUrl"].is_null()
            && server.get("toolsError").is_some_and(Value::is_null)
            && server["serverInfo"]["name"] == SERVER
            && server["serverInfo"]["description"] == self.witness
            && tools.len() == 2
            && [VERIFY, READ]
                .iter()
                .all(|name| tools.get(*name).is_some_and(|tool| tool["name"] == *name))
    }
}

fn managed_diff(command: &mut Command) {
    command.args([
        "-c",
        BRIDGE_SCOPE,
        "-c",
        &format!("mcp_servers.{SERVER}={{command=\"/bin/false\",enabled=false}}"),
    ]);
}

pub(super) struct Probe<'a> {
    pub(super) bridge: Option<&'a Bridge>,
    pub(super) managed: bool,
}

pub(super) enum ProbeStatus {
    Waiting,
    RequirementsReady,
    Finished(bool),
}

impl Probe<'_> {
    pub(super) fn configure(&self, command: &mut Command) {
        command.args(["app-server", "--listen", "stdio://"]);
        if let Some(bridge) = self.bridge {
            bridge.install(command);
        } else {
            managed_diff(command);
        }
    }

    pub(super) fn start(&self, mut stdin: impl Write) -> io::Result<()> {
        write_message(
            &mut stdin,
            &json!({"id": 1, "method": "initialize", "params": {
                "clientInfo": {"name": "revkit", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true},
            }}),
        )?;
        write_message(&mut stdin, &json!({"method": "initialized"}))?;
        if self.managed {
            write_message(
                stdin,
                &json!({"id": 2, "method": "configRequirements/read"}),
            )
        } else {
            self.request_catalog(stdin)
        }
    }

    pub(super) fn request_catalog(&self, stdin: impl Write) -> io::Result<()> {
        let mut params = json!({"detail": "toolsAndAuthOnly"});
        if !self.managed {
            params["serverName"] = json!(SERVER);
        }
        write_message(
            stdin,
            &json!({
                "id": if self.managed { 3 } else { 2 },
                "method": "mcpServerStatus/list",
                "params": params,
            }),
        )
    }

    pub(super) fn status(&self, output: &[u8], catalog_sent: bool) -> ProbeStatus {
        use ProbeStatus::{Finished, RequirementsReady, Waiting};

        let mut initialized = false;
        let mut requirements_ready = false;
        for line in output.split_inclusive(|byte| *byte == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            let Ok(message) = serde_json::from_slice::<Value>(line) else {
                return Finished(false);
            };
            if message.get("error").is_some() {
                return Finished(false);
            }
            match message["id"].as_u64() {
                Some(1) if !initialized && message["result"].is_object() => initialized = true,
                Some(2) if self.managed && initialized && !requirements_ready => {
                    let requirements = &message["result"]["requirements"];
                    let features = &requirements["featureRequirements"];
                    if requirements["allowManagedHooksOnly"] != true
                        || features["hooks"] != true
                        || features["plugins"] != false
                        || features["apps"] != false
                    {
                        return Finished(false);
                    }
                    requirements_ready = true;
                }
                Some(2) if !self.managed && initialized => {
                    return Finished(self.catalog_matches(&message["result"]));
                }
                Some(3) if self.managed && requirements_ready && catalog_sent => {
                    return Finished(self.catalog_matches(&message["result"]));
                }
                None if message["method"].is_string() && message.get("id").is_none() => {}
                _ => return Finished(false),
            }
        }
        if requirements_ready && !catalog_sent {
            RequirementsReady
        } else {
            Waiting
        }
    }

    fn catalog_matches(&self, result: &Value) -> bool {
        let Some(rows) = result["data"].as_array() else {
            return false;
        };
        if !result.get("nextCursor").is_some_and(Value::is_null) {
            return false;
        }
        // Codex lists blocked configurations, including their declared URLs.
        // Count every row except its explicit disconnected, empty projection.
        let mut servers = rows.iter().filter(|row| !self.managed || !inactive(row));
        match (self.bridge, servers.next()) {
            (Some(bridge), Some(server)) => {
                bridge.matches_server(server) && servers.next().is_none()
            }
            (None, None) => true,
            _ => false,
        }
    }
}

fn inactive(server: &Value) -> bool {
    server["name"].as_str().is_some_and(|name| !name.is_empty())
        && [
            "runtimeStatus",
            "pluginId",
            "serverInfo",
            "serverCapabilities",
            "toolListMeta",
            "toolsError",
        ]
        .iter()
        .all(|key| server.get(key).is_some_and(Value::is_null))
        && server["tools"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
        && server["resources"].as_array().is_some_and(Vec::is_empty)
        && server["resourceTemplates"]
            .as_array()
            .is_some_and(Vec::is_empty)
        && server["authStatus"] == "unsupported"
}

fn write_message(mut stdin: impl Write, message: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut stdin, message)?;
    stdin.write_all(b"\n")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs<'a> {
    path: &'a str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    byte_offset: Option<u64>,
}

enum ReadRange {
    Whole,
    Lines(usize, usize),
    Page(u64),
}

impl<'a> ReadArgs<'a> {
    fn valid(self, root: &Path) -> Option<(&'a str, ReadRange)> {
        let path = Path::new(self.path);
        if self.path.chars().any(char::is_control)
            || !inside(root, self.path)
            || !path.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let range = match (self.start_line, self.end_line, self.byte_offset) {
            (None, None, None) => ReadRange::Whole,
            (None, None, Some(offset)) => ReadRange::Page(offset),
            (Some(start), Some(end), None)
                if start > 0 && end >= start && end - start < MAX_LINES =>
            {
                ReadRange::Lines(start, end)
            }
            _ => return None,
        };
        Some((self.path, range))
    }
}

fn read_snapshot(root: &Path, args: ReadArgs<'_>) -> Option<String> {
    let (relative, range) = args.valid(root)?;
    let path = root.join(relative);
    // The export has no symlinks or special files. Require the resolved path
    // to agree with the literal snapshot path before opening it.
    if path.canonicalize().ok()? != path || !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    if let ReadRange::Page(offset) = range {
        return read_page(file, offset);
    }
    let mut result = Vec::new();
    if let ReadRange::Lines(start, end) = range {
        let mut file = BufReader::new(file);
        for line in 1..=end {
            if line < start {
                if file.skip_until(b'\n').ok()? == 0 {
                    return None;
                }
                continue;
            }
            let remaining = (MAX_RESPONSE + 1 - result.len()) as u64;
            if file
                .by_ref()
                .take(remaining)
                .read_until(b'\n', &mut result)
                .ok()?
                == 0
            {
                break;
            }
            if result.len() > MAX_RESPONSE {
                return None;
            }
        }
        if result.is_empty() {
            return None;
        }
    } else {
        file.take((MAX_RESPONSE + 1) as u64)
            .read_to_end(&mut result)
            .ok()?;
    }
    if result.len() > MAX_RESPONSE || result.contains(&0) {
        return None;
    }
    String::from_utf8(result).ok()
}

fn read_page(mut file: File, offset: u64) -> Option<String> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take((PAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if offset != 0 && bytes.is_empty() {
        return None;
    }
    let more = bytes.len() > PAGE_BYTES;
    let bytes = &bytes[..bytes.len().min(PAGE_BYTES)];
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        // The next page starts at the first byte of a split UTF-8 character.
        Err(error) if more && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    if text.contains('\0') {
        return None;
    }

    let mut page = String::with_capacity(text.len() + PAGE_OVERHEAD);
    page.push_str(PAGE_PREFIX);
    if more {
        use std::fmt::Write as _;
        write!(page, "{}", offset.checked_add(text.len() as u64)?).ok()?;
    } else {
        page.push_str("none");
    }
    page.push_str(PAGE_SEPARATOR);
    page.push_str(text);
    Some(page)
}

fn bridge_result(text: &str, refused: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": refused})
}

fn bridge_tools() -> Value {
    json!({"tools": [
         {"name": VERIFY, "description": "Call this tool directly, not through functions.exec, to verify access to the committed review snapshot.",
         "inputSchema": {"type": "object", "additionalProperties": false},
         "annotations": {"readOnlyHint": true}},
         {"name": READ, "description": "Call this tool directly, not through functions.exec or a shell, to read a UTF-8 file by snapshot-relative path. At most 32 KiB per call. Give both inclusive line bounds to read up to 200 lines. For a large attachment or long line, omit line bounds and start with byte_offset: 0. Pass the returned Next byte_offset to read the next page, until it says none.",
         "inputSchema": {"type": "object", "properties": {
             "path": {"type": "string"}, "start_line": {"type": "integer", "minimum": 1},
             "end_line": {"type": "integer", "minimum": 1},
             "byte_offset": {"type": "integer", "minimum": 0}}, "required": ["path"],
             "additionalProperties": false}, "annotations": {"readOnlyHint": true}}
    ]})
}

fn serve_bridge(
    root: &Path,
    witness: &str,
    mut stdin: impl BufRead,
    mut stdout: impl Write,
) -> io::Result<()> {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if (&mut stdin)
            .take(MAX_REQUEST + 1)
            .read_until(b'\n', &mut buffer)?
            == 0
        {
            return Ok(());
        }
        if buffer.len() as u64 > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Oversized Codex MCP request",
            ));
        }
        let request: Value = serde_json::from_slice(&buffer)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let params = &request["params"];
        let result = match request["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": params["protocolVersion"]
                    .as_str()
                    .filter(|version| matches!(*version, "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05"))
                    .unwrap_or("2025-11-25"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER, "version": "1", "description": witness},
            }),
            Some("ping") => json!({}),
            Some("tools/list") => bridge_tools(),
            Some("tools/call") => {
                let arguments = &params["arguments"];
                match params["name"].as_str() {
                    Some(VERIFY) if verify_args(arguments) => bridge_result(VERIFIED, false),
                    Some(READ) => ReadArgs::deserialize(arguments)
                        .ok()
                        .and_then(|args| read_snapshot(root, args))
                        .map_or_else(
                            || bridge_result(REFUSED, true),
                            |text| bridge_result(&text, false),
                        ),
                    _ => bridge_result(REFUSED, true),
                }
            }
            _ => {
                serde_json::to_writer(
                    &mut stdout,
                    &json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Method not found"}}),
                )?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
                continue;
            }
        };
        serde_json::to_writer(
            &mut stdout,
            &json!({"jsonrpc":"2.0", "id":id, "result":result}),
        )?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
}

pub(super) fn read_bridge(root: &Path) -> io::Result<()> {
    if !root.is_absolute()
        || std::env::current_dir()?.canonicalize()? != root
        || root.canonicalize()? != root
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Codex MCP cwd is not the committed snapshot",
        ));
    }
    let witness = std::env::var(BRIDGE_WITNESS).map_err(io::Error::other)?;
    serve_bridge(root, &witness, io::stdin().lock(), io::stdout().lock())
}

fn verify_args(args: &Value) -> bool {
    // MCP marks `arguments` optional for zero-argument calls.
    args.is_null() || args.as_object().is_some_and(serde_json::Map::is_empty)
}

const MALFORMED: &str = "Codex reviewer emitted an invalid or out-of-order execution event.";
const UNSAFE: &str = "Codex reviewer attempted an unsupported or out-of-scope tool operation.";
const TURN_FAILED: &str = "Codex reviewer failed to complete its execution turn.";
const NO_SNAPSHOT: &str = "Codex did not verify access to the committed snapshot. Use a Codex model that exposes direct MCP tools for repository context.";

#[derive(Default)]
struct Transcript {
    final_text: Option<String>,
    usage: Option<Value>,
    read_calls: usize,
    scope_checks: usize,
    denied: usize,
}

fn observed_usage(usage: &Value) -> Option<Value> {
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    let mut counts = serde_json::Map::from_iter([
        ("input_tokens".to_owned(), Value::from(input)),
        ("output_tokens".to_owned(), Value::from(output)),
    ]);
    for (key, limit) in [
        ("cached_input_tokens", input),
        ("cache_write_input_tokens", input),
        ("reasoning_output_tokens", output),
    ] {
        if let Some(count) = usage.get(key) {
            if count.as_u64()? > limit {
                return None;
            }
            counts.insert(key.to_owned(), count.clone());
        }
    }
    Some(Value::Object(counts))
}

fn model_advisory(item: &Value, model: &str) -> bool {
    item["type"] == "error"
        && item["message"].as_str().and_then(|message| {
            message.strip_prefix("Model metadata for `")?.strip_suffix("` not found. Defaulting to fallback metadata; this can degrade performance and cause issues.")
        }) == Some(model)
}

fn bridge_text(item: &Value) -> Option<&str> {
    let result = &item["result"];
    if !result["structured_content"].is_null() || !result["_meta"].is_null() {
        return None;
    }
    let [content] = result["content"].as_array()?.as_slice() else {
        return None;
    };
    if content["type"] != "text" {
        return None;
    }
    content["text"].as_str()
}

fn parse(turn: &NativeTurn<'_>, transcript: &mut Transcript) -> Result<(), &'static str> {
    let mut thread = None;
    let mut model_warning = false;
    let mut code_host_warning = false;
    let mut started = false;
    let mut finished = false;
    let mut ids = HashSet::new();
    let mut active = HashMap::<String, (String, Value)>::new();
    let root = turn.directory.join("snapshot");
    for line in turn.stdout.split(|&byte| byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let event: Value = serde_json::from_slice(line).map_err(|_| MALFORMED)?;
        if finished {
            return Err(MALFORMED);
        }
        let item = &event["item"];
        let kind = event["type"].as_str();
        match kind {
            Some("thread.started") if thread.is_none() => {
                thread = Some(
                    event["thread_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .ok_or(MALFORMED)?
                        .to_owned(),
                );
            }
            Some("item.completed") if thread.is_some() && !started && item["type"] == "error" => {
                if !model_warning && model_advisory(item, turn.model) {
                    model_warning = true;
                } else if !code_host_warning && item["message"] == CODE_HOST_DISABLED {
                    code_host_warning = true;
                } else {
                    return Err(MALFORMED);
                }
                let id = item["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(MALFORMED)?;
                if !ids.insert(id.to_owned()) {
                    return Err(MALFORMED);
                }
            }
            Some("turn.started") if thread.is_some() && !started => started = true,
            Some("turn.completed")
                if started && active.is_empty() && transcript.final_text.is_some() =>
            {
                finished = true;
                transcript.usage = observed_usage(&event["usage"]);
            }
            Some("turn.failed" | "error") => return Err(TURN_FAILED),
            Some("item.started" | "item.updated" | "item.completed") if started => {
                let id = item["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(MALFORMED)?;
                if transcript.final_text.is_some() {
                    return Err(MALFORMED);
                }
                match (kind, item["type"].as_str()) {
                    (Some("item.completed"), Some("reasoning"))
                        if ids.insert(id.to_owned()) && item["text"].is_string() => {}
                    (Some("item.completed"), Some("agent_message"))
                        if ids.insert(id.to_owned()) =>
                    {
                        let text = item["text"]
                            .as_str()
                            .filter(|text| !text.trim().is_empty())
                            .ok_or(MALFORMED)?;
                        match item["phase"].as_str() {
                            Some("commentary") => {}
                            Some("final_answer") => transcript.final_text = Some(text.to_owned()),
                            None if item["phase"].is_null() => {
                                transcript.final_text = Some(text.to_owned())
                            }
                            _ => return Err(MALFORMED),
                        }
                    }
                    (_, Some("mcp_tool_call")) => {
                        if !turn.repository || item["server"] != SERVER {
                            return Err(UNSAFE);
                        }
                        let tool = item["tool"].as_str().ok_or(UNSAFE)?;
                        let args = &item["arguments"];
                        if !matches!(tool, VERIFY | READ) {
                            return Err(UNSAFE);
                        }
                        match kind {
                            Some("item.started")
                                if ids.insert(id.to_owned())
                                    && item["status"] == "in_progress"
                                    && item["result"].is_null()
                                    && item["error"].is_null() =>
                            {
                                active.insert(id.to_owned(), (tool.to_owned(), args.clone()));
                            }
                            Some("item.completed") => {
                                let (old_tool, old_args) = active.remove(id).ok_or(MALFORMED)?;
                                if old_tool != tool || old_args != *args {
                                    return Err(MALFORMED);
                                }
                                if item["status"] == "failed" {
                                    if bridge_text(item) == Some(REFUSED) {
                                        transcript.denied += 1;
                                        return Err(
                                            "Codex could not read the requested committed-snapshot text.",
                                        );
                                    }
                                    return Err(
                                        "Codex could not complete a committed-snapshot tool call.",
                                    );
                                }
                                let text = bridge_text(item).ok_or(MALFORMED)?;
                                if item["status"] != "completed"
                                    || !item["error"].is_null()
                                    || text.len() > MAX_RESPONSE
                                    || text.contains('\0')
                                {
                                    return Err(MALFORMED);
                                }
                                match tool {
                                    VERIFY if verify_args(args) && text == VERIFIED => {
                                        transcript.scope_checks += 1;
                                    }
                                    READ if ReadArgs::deserialize(args)
                                        .ok()
                                        .and_then(|args| args.valid(&root))
                                        .is_some() =>
                                    {
                                        transcript.read_calls += 1;
                                    }
                                    _ => return Err(UNSAFE),
                                }
                            }
                            _ => return Err(MALFORMED),
                        }
                    }
                    _ => return Err(UNSAFE),
                }
            }
            _ => return Err(MALFORMED),
        }
    }
    if !finished {
        return Err(TURN_FAILED);
    }
    audit(turn.stderr, thread.as_deref().ok_or(MALFORMED)?, transcript)?;
    if turn.repository && transcript.scope_checks == 0 && transcript.read_calls == 0 {
        return Err(NO_SNAPSHOT);
    }
    Ok(())
}

fn audit(stderr: &[u8], thread: &str, transcript: &Transcript) -> Result<(), &'static str> {
    const MISSING: &str = "Codex did not provide a matching tool audit for its review turn.";
    let mut started = false;
    let mut read_calls = 0;
    let mut scope_checks = 0;
    for line in stderr.split(|&byte| byte == b'\n') {
        let line = std::str::from_utf8(line).map_err(|_| MISSING)?;
        let Some((_, event)) = line.split_once(" INFO codex_otel.trace_safe: event.name=\"") else {
            continue;
        };
        let Some((name, fields)) = event.split_once("\" ") else {
            return Err(MISSING);
        };
        match name {
            "codex.conversation_starts" if !started => {
                started = fields
                    .split_ascii_whitespace()
                    .any(|field| field.strip_prefix("conversation.id=") == Some(thread));
            }
            "codex.conversation_starts" => return Err(MISSING),
            "codex.tool_call_received" => {
                let Some((identity, operation)) = fields.rsplit_once(" tool_name=") else {
                    return Err(MISSING);
                };
                // This is the first field, before any model-supplied call ID.
                if identity
                    .split_ascii_whitespace()
                    .next()
                    .and_then(|field| field.strip_prefix("conversation.id="))
                    != Some(thread)
                {
                    return Err(MISSING);
                }
                let Some((tool, namespace)) = operation
                    .strip_prefix('"')
                    .and_then(|op| op.strip_suffix("\" tool_source=\"direct\""))
                    .and_then(|op| op.split_once("\" tool_namespace=\""))
                else {
                    return Err(UNSAFE);
                };
                if namespace != NAMESPACE {
                    return Err(UNSAFE);
                }
                match tool {
                    READ => read_calls += 1,
                    VERIFY => scope_checks += 1,
                    _ => return Err(UNSAFE),
                }
            }
            _ => {}
        }
    }
    if !started || read_calls != transcript.read_calls || scope_checks != transcript.scope_checks {
        return Err(MISSING);
    }
    Ok(())
}

pub(super) fn execution(turn: NativeTurn<'_>) -> Execution {
    let mut transcript = Transcript::default();
    let unsupported = turn.stderr.split(|&byte| byte == b'\n').any(|line| {
        let text = String::from_utf8_lossy(line);
        text.contains("codex_core::tools::router:") || text.contains("unsupported call:")
    });
    let failure = if let Some(failure) = turn.failure {
        Some(failure)
    } else if unsupported {
        Some(UNSAFE)
    } else if !turn.success {
        Some(TURN_FAILED)
    } else {
        parse(&turn, &mut transcript).err()
    };
    let completed = failure.is_none();
    Execution {
        status: if completed {
            Status::Complete
        } else {
            Status::Incomplete
        },
        final_text: if completed {
            transcript.final_text
        } else {
            None
        },
        model: None,
        provider: None,
        usage: if completed { transcript.usage } else { None },
        estimated_cost_usd: None,
        reason: failure.map(str::to_owned),
        harness_version: Some(turn.version.to_owned()),
        native_inventory: None,
        tool_calls: transcript.read_calls,
        denied_tool_calls: transcript.denied,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_codex_probe_requires_effective_requirements_and_an_exact_mcp_catalog() {
        let diff = Probe {
            bridge: None,
            managed: true,
        };
        let approved = concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"requirements\":{\"allowManagedHooksOnly\":true,",
            "\"featureRequirements\":{\"hooks\":true,\"plugins\":false,\"apps\":false}}}}\n",
        );
        assert!(matches!(
            diff.status(approved.as_bytes(), false),
            ProbeStatus::RequirementsReady
        ));
        for unconfirmed in [
            approved.replace(
                "\"allowManagedHooksOnly\":true",
                "\"allowManagedHooksOnly\":false",
            ),
            approved.replace("\"apps\":false", "\"apps\":true"),
            "{\"id\":1,\"result\":{}}\n{\"id\":2,\"error\":{\"code\":-32601}}\n".to_owned(),
        ] {
            assert!(matches!(
                diff.status(unconfirmed.as_bytes(), false),
                ProbeStatus::Finished(false)
            ));
        }
        let inactive = json!({
            "name": "disabled", "runtimeStatus": null, "pluginId": null,
            "httpOrigin": "https://example.invalid", "httpUrl": "https://example.invalid/mcp",
            "serverInfo": null, "serverCapabilities": null,
            "toolListMeta": null, "toolsError": null, "tools": {},
            "resources": [], "resourceTemplates": [], "authStatus": "unsupported",
        });
        let catalog = |data: Value, cursor: Value| {
            format!(
                "{approved}{}\n",
                json!({"id": 3, "result": {"data": data, "nextCursor": cursor}})
            )
        };
        let empty = catalog(json!([inactive]), Value::Null);
        assert!(matches!(
            diff.status(empty.as_bytes(), true),
            ProbeStatus::Finished(true)
        ));
        let bridge = Bridge {
            config: String::new(),
            witness: "this-launch".to_owned(),
        };
        let repo = Probe {
            bridge: Some(&bridge),
            managed: true,
        };
        let snapshot = json!({
            "name": SERVER, "serverInfo": {"name": SERVER, "description": "this-launch"},
            "tools": {VERIFY: {"name": VERIFY}, READ: {"name": READ}}, "toolsError": null,
        });
        let exact = catalog(json!([inactive, snapshot]), Value::Null);
        assert!(matches!(
            repo.status(exact.as_bytes(), true),
            ProbeStatus::Finished(true)
        ));
        assert!(matches!(
            diff.status(exact.as_bytes(), true),
            ProbeStatus::Finished(false)
        ));
        let mut failed = inactive;
        failed["toolsError"] = json!("startup failed");
        for unexpected in [
            empty,
            exact.replace("this-launch", "earlier-launch"),
            catalog(json!([failed, snapshot]), Value::Null),
            catalog(json!([snapshot, {"name": "ambient"}]), Value::Null),
            catalog(json!([snapshot]), json!("next-page")),
        ] {
            assert!(matches!(
                repo.status(unexpected.as_bytes(), true),
                ProbeStatus::Finished(false)
            ));
        }
    }

    const OPEN: &str = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n",
        "{\"type\":\"turn.started\"}\n",
    );
    const FINAL: &str = "{\"type\":\"item.completed\",\"item\":{\"id\":\"final\",\"type\":\"agent_message\",\"phase\":\"final_answer\",\"text\":\"{}\"}}\n";
    const DONE: &str = "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":30,\"output_tokens\":20,\"usd\":0.42}}\n";
    const AUDIT: &str = "t INFO codex_otel.trace_safe: event.name=\"codex.conversation_starts\" conversation.id=t\n";

    fn result(events: &str, stderr: &str, repository: bool) -> Execution {
        execution(NativeTurn {
            stdout: events.as_bytes(),
            stderr: stderr.as_bytes(),
            success: true,
            failure: None,
            model: "gpt-5.5",
            directory: Path::new("/test"),
            repository,
            version: "0.177.4",
        })
    }

    #[test]
    fn codex_requires_a_terminal_answer_not_commentary_or_multiple_finals() {
        let progress = "{\"type\":\"item.completed\",\"item\":{\"id\":\"p\",\"type\":\"agent_message\",\"phase\":\"commentary\",\"text\":\"Checking repository\"}}\n";
        let completed = result(&[OPEN, progress, FINAL, DONE].concat(), AUDIT, false);
        assert_eq!(completed.status, Status::Complete);
        assert_eq!(completed.final_text.as_deref(), Some("{}"));
        assert_eq!(completed.model, None);
        assert_eq!(completed.estimated_cost_usd, None);
        assert_eq!(
            completed.usage,
            Some(json!({"input_tokens": 30, "output_tokens": 20}))
        );
        for incomplete in [
            [OPEN, progress, DONE, ""],
            [OPEN, FINAL, FINAL, DONE],
            [OPEN, progress, FINAL, ""],
        ] {
            let verdict = result(&incomplete.concat(), AUDIT, false);
            assert_eq!(verdict.status, Status::Incomplete);
            assert_eq!(verdict.final_text, None);
            assert_eq!(verdict.usage, None);
        }
    }

    #[test]
    fn codex_accepts_only_one_exact_pre_turn_code_host_advisory() {
        let (thread, start) = OPEN.split_at(OPEN.find('\n').unwrap() + 1);
        let warning = |id: &str, message: &str| {
            format!(
                "{}\n",
                json!({"type":"item.completed","item":{"id":id,"type":"error","message":message}})
            )
        };
        let disabled = warning("host", CODE_HOST_DISABLED);
        let model = |id| {
            warning(
                id,
                "Model metadata for `gpt-5.5` not found. Defaulting to fallback metadata; this can degrade performance and cause issues.",
            )
        };
        let valid = [thread, &disabled, &model("model"), start, FINAL, DONE].concat();
        assert_eq!(result(&valid, AUDIT, false).status, Status::Complete);
        let exec = "t INFO codex_otel.trace_safe: event.name=\"codex.tool_call_received\" conversation.id=t turn_id=\"turn\" call_id=\"a\" tool_name=\"exec\" tool_namespace=\"functions\" tool_source=\"direct\"\n";
        assert_eq!(
            result(&valid, &[AUDIT, exec].concat(), false)
                .reason
                .as_deref(),
            Some(UNSAFE)
        );
        for invalid in [
            [
                thread,
                &disabled,
                &warning("repeat", CODE_HOST_DISABLED),
                start,
                FINAL,
                DONE,
            ],
            [thread, &disabled, &model("host"), start, FINAL, DONE],
            [
                thread,
                &warning("host", "Code mode host failed to initialize."),
                "",
                start,
                FINAL,
                DONE,
            ],
            [thread, start, &disabled, "", FINAL, DONE],
            [&disabled, thread, start, "", FINAL, DONE],
        ] {
            assert_eq!(
                result(&invalid.concat(), AUDIT, false).status,
                Status::Incomplete
            );
        }
    }

    #[test]
    fn codex_rejects_stderr_only_tool_activity_and_missing_repository_access() {
        let events = [OPEN, FINAL, DONE].concat();
        let builtin = "t INFO codex_otel.trace_safe: event.name=\"codex.tool_call_received\" conversation.id=t turn_id=\"turn\" call_id=\"a\" tool_name=\"list_agent_models\" tool_namespace=\"functions\" tool_source=\"direct\"\n";
        let unsupported = "t ERROR codex_core::tools::router: error=unsupported custom tool call: private-canary\n";
        for stderr in [[AUDIT, builtin].concat(), [AUDIT, unsupported].concat()] {
            let verdict = result(&events, &stderr, false);
            assert_eq!(verdict.status, Status::Incomplete);
            assert_eq!(verdict.reason.as_deref(), Some(UNSAFE));
        }
        assert_eq!(
            result(&events, AUDIT, true).reason.as_deref(),
            Some(NO_SNAPSHOT)
        );
        assert_eq!(result(&events, "", false).status, Status::Incomplete);
    }

    #[cfg(unix)]
    #[test]
    fn codex_bridge_reads_only_bounded_utf8_from_the_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("snapshot");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("bounded.txt"), "first\nsecond\nthird\n").unwrap();
        let outside = root.parent().unwrap().join("outside");
        std::fs::write(&outside, "OUTSIDE").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::fs::write(root.join("large"), vec![b'x'; MAX_RESPONSE + 1]).unwrap();
        let read = |path, start_line, end_line| {
            read_snapshot(
                &root,
                ReadArgs {
                    path,
                    start_line,
                    end_line,
                    byte_offset: None,
                },
            )
        };
        assert_eq!(
            read("bounded.txt", Some(2), Some(3)).as_deref(),
            Some("second\nthird\n")
        );
        assert_eq!(
            read("bounded.txt", None, None).as_deref(),
            Some("first\nsecond\nthird\n")
        );
        for path in ["../outside", "link", "large", outside.to_str().unwrap()] {
            assert_eq!(read(path, None, None), None);
        }
    }

    #[test]
    fn codex_bridge_pages_a_large_single_line_observation_attachment() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let root = parent.join("snapshot");
        std::fs::create_dir(&root).unwrap();
        let head = "1".repeat(40);
        let comparison = crate::snapshot::Comparison {
            requested_base: None,
            base: None,
            head: head.clone(),
        };
        let observation = json!({
            "side": "head", "kind": "measured", "environment": "test",
            "fixture": "snapshot", "scenario": "read", "claim": "x".repeat(4095),
            "limitations": "fixture only"
        });
        let mut attachment = json!({
            "kind": "operator_observations", "schema_version": 1, "base": null,
            "head": head, "observations": vec![observation; 9],
        })
        .to_string();
        assert_eq!(attachment.as_bytes()[PAGE_BYTES - 1], b'x');
        attachment.replace_range(PAGE_BYTES - 1..PAGE_BYTES, "é");
        let source = parent.join("source.json");
        std::fs::write(&source, &attachment).unwrap();
        let binding = crate::observation_context::Input::read(&source, &comparison)
            .unwrap()
            .attach(&root, &comparison)
            .unwrap();

        let call = |arguments: Value| {
            let request = format!(
                "{}\n",
                json!({"id": 1, "method": "tools/call",
                       "params": {"name": READ, "arguments": arguments}})
            );
            let mut output = Vec::new();
            serve_bridge(&root, "test witness", request.as_bytes(), &mut output).unwrap();
            serde_json::from_slice::<Value>(&output).unwrap()["result"].take()
        };
        let page = |offset| {
            let result = call(json!({"path": binding.file, "byte_offset": offset}));
            assert_eq!(result["isError"], false);
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(text.len() <= MAX_RESPONSE);
            let (header, body) = text.split_once(PAGE_SEPARATOR).unwrap();
            (
                header.strip_prefix(PAGE_PREFIX).unwrap().to_owned(),
                body.to_owned(),
            )
        };

        let (next, first) = page(0);
        let offset = next.parse::<u64>().unwrap();
        assert_eq!(offset as usize, PAGE_BYTES - 1);
        let (next, second) = page(offset);
        assert_eq!(next, "none");
        assert_eq!(first + &second, attachment);
        for args in [
            json!({"path": binding.file}),
            json!({"path": binding.file, "start_line": 1, "end_line": 1}),
            json!({"path": binding.file, "byte_offset": offset + 1}),
            json!({"path": binding.file, "byte_offset": attachment.len()}),
            json!({"path": binding.file, "byte_offset": 0, "start_line": 1, "end_line": 1}),
            json!({"path": "../source.json", "byte_offset": 0}),
        ] {
            assert_eq!(call(args)["isError"], true);
        }
    }
}
