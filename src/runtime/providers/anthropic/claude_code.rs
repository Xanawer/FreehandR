//! One Claude Code print-mode turn. The SDK control channel advertises Freehand's tools, but never
//! executes them. Freehand validates and runs the returned calls after the whole message is complete.
use super::{assemble, CallError, Hooks, Map, Value};
use crate::json_process::Process;
use crate::runtime::auth::{claude_code, AuthError};
use serde_json::json;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};
use uuid::Uuid;

const PREFIX: &str = "mcp__freehand__";
const FAILED: &str = "Claude Code could not complete the request. Check `claude auth status`, the model and your \
    subscription, and update Claude Code if needed.";
const WRONG_ACCOUNT: &str = "Claude Code did not select its Claude.ai sign-in. Check `claude auth status`.";

fn failure(message: &str) -> CallError {
    CallError::Http { status: 400, body: message.into(), retry_after: None }
}

fn command() -> Result<Command, AuthError> {
    let mut cmd = claude_code::connected()?;
    cmd.env("ENABLE_TOOL_SEARCH", "false").args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-session-persistence",
        "--prompt-suggestions",
        "false",
        "--disable-slash-commands",
        "--setting-sources",
        "",
        "--tools",
        "",
        "--strict-mcp-config",
        "--max-turns",
        "1",
        "--permission-mode",
        "dontAsk",
        "--no-chrome",
    ]);
    Ok(cmd)
}

struct Bridge {
    child: Process,
    cancel: Arc<AtomicBool>,
    idle: Duration,
    tools: Vec<Value>,
    forwarded: Vec<Value>,
}

impl Bridge {
    fn start(mut cmd: Command, tools: Vec<Value>, cancel: Arc<AtomicBool>, idle: Duration) -> Result<Self, CallError> {
        if !tools.is_empty() {
            cmd.args(["--allowedTools", "mcp__freehand"]);
        }
        let child = Process::strict(&mut cmd).map_err(|_| failure(FAILED))?;
        Ok(Self { child, cancel, idle, tools, forwarded: vec![] })
    }

    fn stopped(&self) -> CallError {
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            CallError::Cancelled
        } else {
            failure(FAILED)
        }
    }

    fn send(&mut self, msg: &Value) -> Result<(), CallError> {
        self.child.send(msg, Instant::now() + self.idle, self.idle, &self.cancel).map_err(|_| self.stopped())
    }

    fn initialize(&mut self) -> Result<Value, CallError> {
        let servers = if self.tools.is_empty() { vec![] } else { vec!["freehand"] };
        self.send(&json!({"type":"control_request","request_id":"init",
            "request":{"subtype":"initialize","sdkMcpServers":servers}}))?;
        let mut reply = self.next("control_response")?;
        let response = &mut reply["response"];
        if response["request_id"] != "init" || response["subtype"] != "success" {
            return Err(failure(FAILED));
        }
        let account = &response["response"]["account"];
        if account["apiProvider"] != "firstParty" || account["apiKeySource"].as_str().is_some_and(|s| s != "none") {
            return Err(failure(WRONG_ACCOUNT));
        }
        Ok(response["response"]["models"].take())
    }

    fn next(&mut self, expected: &str) -> Result<Value, CallError> {
        let end = Instant::now() + self.idle;
        loop {
            let row = self.child.receive(end, self.idle, &self.cancel).map_err(|_| self.stopped())?;
            match row["type"].as_str().unwrap_or_default() {
                t if t == expected => return Ok(row),
                "control_request" => self.control(&row)?,
                "system" if row["subtype"] == "permission_denied" => return Err(failure("Claude Code denied a tool.")),
                "system" | "assistant" | "user" | "rate_limit_event" | "keep_alive" | "tool_progress" => (),
                _ => return Err(failure(FAILED)),
            }
        }
    }

    fn control(&mut self, row: &Value) -> Result<(), CallError> {
        let req = &row["request"];
        if req["subtype"] != "mcp_message" || req["server_name"] != "freehand" || self.tools.is_empty() {
            return Err(failure(FAILED));
        }
        let msg = &req["message"];
        let result = match msg["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion":msg["params"]["protocolVersion"],
                "serverInfo":{"name":"freehand","version":env!("CARGO_PKG_VERSION")},"capabilities":{"tools":{}}}),
            "notifications/initialized" | "ping" => json!({}),
            "tools/list" => json!({"tools":self.tools}),
            "tools/call" => {
                self.forwarded.push(msg["params"].clone());
                json!({"content":[]})
            }
            _ => return Err(failure(FAILED)),
        };
        self.send(&json!({"type":"control_response","response":{"subtype":"success","request_id":row["request_id"],
            "response":{"mcp_response":{"jsonrpc":"2.0","id":msg["id"],"result":result}}}}))
    }
}

/// The initialization response lists the models Claude Code offers. No prompt or completion is needed.
pub(crate) fn models() -> Result<Vec<String>, AuthError> {
    let error = |_| AuthError::NeedLogin(FAILED.into());
    let mut bridge = Bridge::start(command()?, vec![], Arc::default(), Duration::from_secs(15)).map_err(error)?;
    let available = bridge.initialize().map_err(error)?;
    let mut ids = vec![];
    for model in available.as_array().into_iter().flatten() {
        let Some(id) = model["resolvedModel"].as_str().or_else(|| model["value"].as_str()) else { continue };
        if id.starts_with("claude-") && !id.contains(char::is_whitespace) && !ids.iter().any(|m| m == id) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        return Err(AuthError::Temporary("Claude Code returned no model IDs. Try updating Claude Code.".into()));
    }
    Ok(ids)
}

// Print mode queues stdin as new prompts, not ordered history. Replay prior messages through --resume,
// including tool results (the CLI discards those on stdin). Never put prompts or history on the command line.
fn prepare(cmd: &mut Command, dir: &std::path::Path, params: &mut Map<String, Value>) -> io::Result<Value> {
    let prompt = dir.join("system.txt");
    std::fs::write(&prompt, params["system"].as_str().unwrap_or_default())?;
    cmd.current_dir(dir).arg("--system-prompt-file").arg(prompt).arg("--model").arg(params["model"].as_str().unwrap());
    if let Some(effort @ ("low" | "medium" | "high" | "xhigh" | "max")) =
        params.get("output_config").and_then(|v| v["effort"].as_str())
    {
        cmd.args(["--effort", effort]);
    }
    if params.get("thinking").is_some_and(|v| v["type"] == "disabled") {
        cmd.env("MAX_THINKING_TOKENS", "0");
    }
    cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", params["max_tokens"].to_string());
    let messages = params.get_mut("messages").unwrap().as_array_mut().unwrap();
    for m in &mut *messages {
        if m["role"] == "system" {
            m["role"] = json!("user");
        }
        for block in m["content"].as_array_mut().into_iter().flatten() {
            if block["type"] == "tool_use" {
                block["name"] = json!(format!("{PREFIX}{}", block["name"].as_str().unwrap_or_default()));
            }
        }
    }
    let last = messages.last().is_some_and(|m| {
        m["role"] == "user"
            && !m["content"].as_array().is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
    });
    let input = if last { messages.pop().unwrap() } else { json!({"role":"user","content":"Continue."}) };
    if !messages.is_empty() {
        let path = dir.join("history.jsonl");
        let mut file = io::BufWriter::new(std::fs::File::create(&path)?);
        let session = Uuid::new_v4().to_string();
        let mut parent = None;
        for m in messages.drain(..) {
            let id = Uuid::new_v4().to_string();
            let role = m.get("role").and_then(Value::as_str).unwrap_or("").to_owned();
            let row = json!({"type":role,"uuid":id,"parentUuid":parent,"sessionId":session,"message":m,
                "isSidechain":false,"cwd":dir,"timestamp":chrono::Utc::now().to_rfc3339()});
            writeln!(file, "{}", crate::pyjson::dumps(&row))?;
            parent = Some(id);
        }
        file.flush()?;
        cmd.arg("--resume").arg(path).arg("--fork-session");
    }
    Ok(json!({"type":"user","message":input,"session_id":"","parent_tool_use_id":null}))
}

pub(super) fn send(mut params: Map<String, Value>, hooks: &mut dyn Hooks) -> Result<Value, CallError> {
    let mut cmd = command().map_err(|e| failure(&e.to_string()))?;
    let io_error = |_| failure("Could not prepare private Claude Code history.");
    let dir = tempfile::Builder::new()
        .prefix("freehand-claude-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(io_error)?;
    hooks.sending(&params, "messages", &[]);
    let input = prepare(&mut cmd, dir.path(), &mut params).map_err(io_error)?;
    let tools = params["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| json!({"name":t["name"],"description":t["description"],"inputSchema":t["input_schema"]}))
        .collect();
    let mut bridge = Bridge::start(cmd, tools, hooks.cancel_flag(), hooks.idle_timeout())?;
    bridge.initialize()?;
    bridge.send(&input)?;
    hooks.started();
    let mut data = assemble(hooks, || {
        let mut row = bridge.next("stream_event")?;
        let event = row["event"].take();
        if event["type"] == "error" || !row["parent_tool_use_id"].is_null() {
            return Err(failure(FAILED));
        }
        Ok(Some((None, event)))
    })?;
    let result = bridge.next("result")?;
    // The one-turn limit is intentional: another model request must wait for Freehand's actual tool results.
    if result["subtype"] != "success" && !(result["subtype"] == "error_max_turns" && data["stop_reason"] == "tool_use")
    {
        return Err(failure(FAILED));
    }
    for block in data["content"].as_array_mut().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
        let Some(name) = block["name"].as_str().and_then(|s| s.strip_prefix(PREFIX)) else {
            return Err(failure(FAILED));
        };
        if !bridge.forwarded.iter().any(|p| {
            p["name"] == name && p["arguments"] == block["input"] && p["_meta"]["claudecode/toolUseId"] == block["id"]
        }) {
            return Err(failure("Claude Code did not forward the requested tool. No tool was run."));
        }
        block["name"] = json!(name);
    }
    Ok(data)
}
