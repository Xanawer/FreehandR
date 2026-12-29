//! Freehand runtime: one ReAct loop; the model decides everything else, including what stays in its context.
//!
//! A run lives in a session directory ($FREEHAND_SESSION, default /freehand). Only transcript edits are adopted at
//! run time:
//!
//!   prompt.md         system prompt; loaded once at startup
//!   config.json       runtime settings; loaded once at startup
//!   task.md           the task statement (first user message)
//!   transcript.json   the input items sent to the model, rewritten after every turn; an edited file replaces the
//!                     in-memory transcript before the next call (reverted, with the error shown, if the API
//!                     rejects it)
//!   log/              journal.jsonl (every call/tool/note), harness.log, outputs/ (full tool outputs), result.md
//!   .state/           meta.json (counters, hashes), transcript.last_good.json, last_error.txt
//!
//! The files are the same as the Python runtime writes, so one session can be continued by either.

use super::auth::{
    self,
    method::{renews, Method},
    oauth::OAuth,
    AuthError,
};
use super::calltrace::{trace_dir, Trace};
use super::compaction;
use super::http::NetError;
use super::persistent;
use super::pricing::{self, base_model, LONG_CONTEXT_ABOVE};
use super::progress;
use super::providers::{self, Call, CallError, Hooks, Provider, Request};
use super::shellenv;
use super::{imagefiles, images};
use crate::pyjson;
use crate::util::{self, float, round, sha_hex, truthy, FileLock};
use rand::Rng;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The upstream (Python) version this port follows. It goes where Python writes its version: `meta.json`, the
/// User-Agent, the JSON events.
pub const VERSION: &str = "0.2.1";
/// The release of this port: `VERSION`, or `VERSION-r<N>` for a later release on the same upstream version.
pub const RUST_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RETRY_DELAY_S: f64 = 0.2;
pub const CONNECTION_RETRY_DELAY_S: f64 = 5.0;
pub const LOCAL_REFUSED_TRIES: u32 = 3;
pub const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
/// Error codes retrying cannot fix (Sign in with ChatGPT, API quota/auth, and rejected requests).
pub const NON_RETRYABLE_CODES: &[&str] = &[
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "insufficient_quota",
    "quota_exceeded",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "context_length_exceeded",
    "model_not_found",
    "content_policy_violation",
    "invalid_prompt",
    "reasoning_deadline_exceeded",
];
pub const DEADLINE_EXPIRED: &str = "The Persistent reasoning deadline expired.";
pub const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";

fn regex(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("valid regex"))
}

/// The APIs' answers to a tool call without a result (Messages, Responses, Chat Completions).
fn unpaired() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    regex(
        &R,
        concat!(
            r"(?i)`tool_use` ids were found without `tool_result` blocks|",
            r"No tool output found for function call|must be followed by tool messages responding to each|",
            r"number of function response parts|not the same number of function calls and responses",
        ),
    )
}

fn non_retryable(code: Option<&str>) -> bool {
    code.map(|c| NON_RETRYABLE_CODES.contains(&c)).unwrap_or(false)
}

pub fn default_config() -> Map<String, Value> {
    static DEFAULT: OnceLock<Map<String, Value>> = OnceLock::new();
    DEFAULT.get_or_init(build_default_config).clone()
}

fn build_default_config() -> Map<String, Value> {
    let v = json!({
        "model": "gpt-6-astra",
        "api_base": "https://api.openai.com/v1",
        "provider": "openai-responses",
        "api_key_env": "OPENAI_API_KEY",
        "auth": "auto",
        "stream": true,
        "prompt_cache_key": true,
        "reasoning_effort": "high",
        "reasoning_summary": null,
        "service_tier": null,
        "progress_updates": false,
        "max_output_tokens": null,
        "parallel_tool_calls": true,
        "keep_reasoning_items": true,
        "compaction": compaction::defaults(),
        "workdir": "/app",
        "bash_timeout_s": 120,
        "cache_keepalive_s": 240,
        "cache_keepalive_max": null,
        "tool_output_max_chars": 40000,
        "image_max_bytes": 4000000,
        "status_line": true,
        "max_turns": 1000,
        "max_cost_usd": null,
        "pricing_per_token": null,
        "context_window": null,
        "shell_environment_policy": null,
        "send_reasoning": "auto",
        "request_extra": null,
        "accounts": null,
        "retry_budget_s": null,
        "request_max_retries": 4,
        "stream_max_retries": 5,
        "unbounded_connection_retries": true,
        "stream_idle_timeout_ms": 300000,
        "_doc": {
            "model": "logical model name sent to the API (the proxy at api_base maps it to deployments)",
            "api_base": "OpenAI-compatible Responses API base URL including the version; POST {api_base}/responses",
            "provider": "openai-responses | anthropic | openai-chat: the API, and the native format of transcript.json",
            "api_key_env": "environment variable holding the API key; unset = no key (e.g. behind a proxy)",
            "auth": "auto | chatgpt | api_key | google | none: auto uses the ChatGPT sign-in (`freehand login`) when \
                there is one, otherwise the API key from api_key_env, otherwise no Authorization header; google sends \
                an access token from the Google Cloud sign-in (Vertex AI)",
            "stream": "stream responses as server-sent events; always on with a ChatGPT sign-in, which requires it",
            "prompt_cache_key": "send the session ID as prompt_cache_key and as the session_id header, so the provider \
                routes every turn of the session to the same prompt cache",
            "reasoning_effort": "reasoning effort or persistent on supported Responses models",
            "reasoning_summary": "auto | concise | detailed: ask for reasoning summaries to show the person; null = \
                none",
            "service_tier": "openai-responses: processing tier sent unchanged, e.g. priority; null = omit the field",
            "progress_updates": "progress instructions and bounded silence reminders; interactive sessions default to \
                true",
            "max_output_tokens": "cap on output tokens per model call; null = no cap",
            "parallel_tool_calls": "whether the model may emit several tool calls in one turn (they run in order)",
            "keep_reasoning_items": "keep encrypted reasoning items in the transcript (continuity of reasoning across \
                turns)",
            "workdir": "cwd of bash and the base for relative paths",
            "bash_timeout_s": "default seconds before a bash command is killed (bash may pass timeout_s per call)",
            "cache_keepalive_s": "anthropic: while a command runs, refresh the prompt cache this many seconds after \
                the last request began, so that a wait longer than the cache's five-minute lifetime does not make the \
                next call write the whole context again; null or 0 = never",
            "cache_keepalive_max": "most refreshes during one command; null = as many as cost less than writing the \
                context again at the model's prices",
            "tool_output_max_chars": "a tool result longer than this is truncated in the middle in the transcript; the \
                full text is saved under log/outputs/",
            "image_max_bytes": "largest image file attached from the person's message (pasted, dropped or named)",
            "status_line": "append a one-line status (turn, context size, tokens, cost, elapsed) after every turn",
            "max_turns": "maximum loop iterations per run or user message; null = unlimited",
            "max_cost_usd": "the loop stops when the accumulated cost exceeds this; null = unlimited",
            "pricing_per_token": "USD per token used for the cost shown to you: input, cached_input, output and \
                optionally cache_write (default: the input rate); null = the built-in price of the model (a gateway \
                prefix such as gw- is ignored), or no cost shown when the model is unknown",
            "context_window": "the model's context window in tokens, shown to you in the status line; null = not shown",
            "shell_environment_policy": "Subprocess env filter: inherit (all|core|none), ignore_default_excludes, \
                exclude, include_only, set",
            "send_reasoning": "openai-chat: auto | true | false: send earlier reasoning back where the model expects \
                it",
            "request_extra": "openai-chat: extra request fields for the service, e.g. {\"reasoning\": {\"effort\": \
                \"high\"}}",
            "retry_budget_s": "optional cap on accumulated retry waits per model call, excluding request time; null = \
                use retry counts and keep waiting for a lost network",
            "request_max_retries": "HTTP request retries (0-100, default 4)",
            "stream_max_retries": "stream reconnection retries per transport (0-100, default 5)",
            "unbounded_connection_retries": "keep waiting for failed remote connections until cancelled",
            "stream_idle_timeout_ms": "milliseconds without response data before reconnecting (default 300000)",
            "accounts": "gateway prefix -> one account behind it, e.g. {\"gw-\": \"team-a\"}: gw-gpt-6-astra is \
                requested as gw/gpt-6-astra@team-a (LiteLLM deployment names); null = the gateway picks"
        }
    });
    v.as_object().cloned().unwrap()
}

/// The one tool, bash. Its description names the account commands run as (root in most task containers). Nobody reads
/// the calls of a headless run, so only an interactive one asks for a description of each command.
pub fn tool_specs(user: &str, interactive: bool) -> Vec<Value> {
    let mut specs = described_specs(user);
    if !interactive {
        let params = &mut specs[0]["parameters"];
        params["properties"].as_object_mut().expect("bash has properties").shift_remove("description");
        params["required"] = json!(["command"]);
    }
    specs
}

fn described_specs(user: &str) -> Vec<Value> {
    vec![json!({
        "type": "function",
        "name": "bash",
        "description": format!(
            "Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr \
                and the \
    exit code; the process group is killed after timeout_s seconds (default from config.json). For a job that should \
    keep \
    running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later."),
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"},
                "description": {
                    "type": "string",
                    "description": "Required: a clear, concise description of what this command does, in active voice \
                        and in the \
    person's language. Never use words like 'complex' or 'risk'; just describe what it does. Use plain words, not \
    internal \
    reasoning. Do not echo the command's text, flags or file paths: the person often reads this description without \
    seeing \
    the command. For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English words, or \
    similarly \
    concise in the person's language): ls → 'List files in current directory'; git status → 'Show working tree \
    status'; \
    npm install → 'Install package dependencies'. For commands harder to parse at a glance (pipes, obscure flags, \
    etc.), add \
    enough context to clarify what they do: find . -name '*.tmp' -delete → 'Find and delete temporary files \
    recursively'; \
    git reset --hard origin/main → 'Discard all local changes and match remote main'; curl -s url | jq '.data[]' → \
    'Fetch \
    JSON from URL and extract data array elements'."
                }
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }
    })]
}

/// Why a tool call cannot run as given, or None. Streamed tool inputs can arrive truncated or mistyped.
pub fn invalid_arguments(name: &str, args: &Value) -> Option<String> {
    let Some(obj) = args.as_object() else {
        return Some(format!("{name}: arguments must be a JSON object; nothing was run"));
    };
    if name == "bash" && !obj.get("command").map(Value::is_string).unwrap_or(false) {
        let received: String = pyjson::dumps(args).chars().take(500).collect();
        return Some(format!("{name}: missing or invalid argument(s) command; nothing was run. Received: {received}"));
    }
    if name == "bash" {
        if let Some(t) = obj.get("timeout_s").filter(|t| !t.is_null()) {
            let ok = t.is_number()
                || t.as_str()
                    .map(|s| !s.trim().is_empty() && s.trim().chars().all(|c| c.is_ascii_digit()))
                    .unwrap_or(false);
            if !ok {
                return Some("bash: timeout_s must be a number of seconds; nothing was run".into());
            }
        }
    }
    None
}

/// Cut the middle out of a long tool result; the full text stays in `full_path`.
pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    if limit == 0 || text.len() <= limit {
        return text.to_string();
    }
    let n = if text.is_ascii() { text.len() } else { text.chars().count() };
    if n <= limit {
        return text.to_string();
    }
    let head = limit / 2;
    let tail = limit - head;
    let removed = n - head - tail;
    let wher = full_path.map(|p| format!("; full output: {p}")).unwrap_or_default();
    let (h, t) = if text.is_ascii() {
        (&text[..head], &text[text.len() - tail..])
    } else {
        let h_end = text.char_indices().nth(head).map_or(text.len(), |(i, _)| i);
        let t_start = text.char_indices().rev().nth(tail - 1).map_or(0, |(i, _)| i);
        (&text[..h_end], &text[t_start..])
    };
    format!("{h}\n…[{removed} chars truncated{wher}]…\n{t}")
}

/// `f"{n:,}"`.
pub fn thousands(n: i64) -> String {
    let mut digits = [0u8; 20];
    let mut v = n.unsigned_abs();
    let mut pos = digits.len();
    loop {
        pos -= 1;
        digits[pos] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let slice = &digits[pos..];
    let mut out = String::with_capacity(slice.len() + slice.len() / 3 + usize::from(n < 0));
    if n < 0 {
        out.push('-');
    }
    for (i, &b) in slice.iter().enumerate() {
        if i > 0 && (slice.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// The message inside a service's error body: {"error": {"message"}} (OpenAI, Anthropic, most gateways), a list of
/// those (Google), {"message"} or {"detail"}; an HTML page by its title; anything else as it came, cut short.
pub fn error_detail(body: &str) -> String {
    let text = body.trim();
    let mut data: Option<Value> = serde_json::from_str(text).ok();
    if let Some(Value::Array(a)) = &data {
        data = a.first().cloned();
    }
    if let Some(Value::Object(d)) = &data {
        let inner = d.get("error").cloned().unwrap_or(Value::Object(d.clone()));
        match &inner {
            Value::String(s) => return innermost(s),
            Value::Object(i) => {
                for key in ["message", "detail", "error_description"] {
                    if let Some(s) = i.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                        return innermost(s);
                    }
                }
            }
            _ => {}
        }
        if let Some(s) = d.get("detail").and_then(Value::as_str) {
            return innermost(s);
        }
    }
    static TITLE: OnceLock<Regex> = OnceLock::new();
    if let Some(c) = regex(&TITLE, r"(?is)<title>(.*?)</title>").captures(text) {
        return util::clip(c[1].trim(), 200);
    }
    static TAG: OnceLock<Regex> = OnceLock::new();
    static WS: OnceLock<Regex> = OnceLock::new();
    let stripped = regex(&TAG, r"<[^>]+>").replace_all(text, " ");
    let flat = regex(&WS, r"\s+").replace_all(&stripped, " ").trim().to_string();
    if flat.is_empty() {
        "no details".into()
    } else {
        util::clip(&flat, 400)
    }
}

/// A gateway puts the service's whole error body inside its own message; the service's message says what is wrong.
fn innermost(message: &str) -> String {
    if let Some(start) = message.find('{') {
        let mut it = serde_json::Deserializer::from_str(&message[start..]).into_iter::<Value>();
        if let Some(Ok(inner)) = it.next() {
            if inner.is_object() || inner.is_array() {
                let deeper = error_detail(&pyjson::dumps(&inner));
                if deeper != "no details" && !deeper.starts_with('{') {
                    return deeper;
                }
            }
        }
    }
    static WS: OnceLock<Regex> = OnceLock::new();
    util::clip(regex(&WS, r"\s+").replace_all(message, " ").trim(), 400)
}

/// Some gateways report image validation as an HTTP 200 stream with an unknown error code.
pub fn image_input_error(body: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    static REJECTED: OnceLock<Regex> = OnceLock::new();
    // A generic processing failure can also be transient. Only treat an explicit input rejection as permanent.
    if auth::error_code(body).as_deref() == Some("invalid_request_error")
        && regex(&REJECTED, r"(?i)^could not process (?:the )?image[.!]?$").is_match(&error_detail(body))
    {
        return true;
    }
    regex(
        &R,
        concat!(
            r"(?i)input_image image_url normalization error|\binvalid_image(?:_[a-z]+)?\b|\binvalid image\b|",
            r"\bimage data\b.*\b(?:invalid|valid image|decode)\b",
        ),
    )
    .is_match(body)
}

/// A connection refused by an address on this machine (localhost, 127.x, ::1): nothing listens there.
pub fn refused_here(err: &NetError, api_base: &str) -> bool {
    let host = providers::host_of(api_base);
    let host = host.trim_matches(|c| c == '[' || c == ']');
    matches!(err, NetError::Refused(_)) && (["localhost", "::1", "0.0.0.0"].contains(&host) || host.starts_with("127."))
}

pub fn retry_delay(attempt: u32) -> f64 {
    RETRY_DELAY_S * 2f64.powi(attempt.min(32) as i32) * rand::thread_rng().gen_range(0.9..1.1)
}

/// An API call that failed for good. `status` 0: no answer at all (the connection, not the service).
#[derive(Debug, Clone)]
pub struct ModelError {
    pub status: u16,
    pub body: String,
    pub code: Option<String>,
    pub retried_s: f64,
}

impl ModelError {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        let body = body.into();
        let code = auth::error_code(&body);
        ModelError { status, body, code, retried_s: 0.0 }
    }

    pub fn rejects_transcript_edit(&self) -> bool {
        if self.status == 400 {
            return true;
        }
        let message = error_detail(&self.body);
        if self.status == 422 {
            // Only content-schema diagnostics identify the edited history, not tool definitions or model settings.
            static A: OnceLock<Regex> = OnceLock::new();
            static B: OnceLock<Regex> = OnceLock::new();
            // The Python pattern ends in the lookahead (?=\s|:|$), which the regex crate lacks. A plain group
            // gives the same is_match result.
            return regex(&A, r"(?i)\b(?:messages|input)(?:\[\d+\]|\.\d+)(?:\.content)?(?:\s|:|$)").is_match(&message)
                && regex(&B, r"(?i)\b(?:missing field|invalid type|unknown variant|unknown field)\b")
                    .is_match(&message);
        }
        // A gateway can accept the HTTP request and reject its tool history inside the stream.
        if self.status != 200 || !matches!(self.code.as_deref(), Some("validation_error" | "invalid_request_error")) {
            return false;
        }
        message.to_lowercase().contains("no tool call found for function call output") || unpaired().is_match(&message)
    }

    pub fn overflow(&self) -> bool {
        compaction::overflow(self.code.as_deref(), &self.body)
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status != 0 {
            write!(f, "HTTP {}: {}", self.status, util::clip(&self.body, 2000))
        } else {
            write!(f, "{}", util::clip(&self.body, 2000))
        }
    }
}

/// Why a model call ended without a response.
#[derive(Debug)]
pub enum CallFail {
    Model(ModelError),
    NeedLogin(String),
    Cancelled,
}

/// Where a turn's own changes to files stop and start again.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Step {
    Asking,
    Running,
}
/// Gets the commands started so far.
pub(crate) type Boundary = Arc<dyn Fn(Step, u64) + Send + Sync>;

/// Why a turn could not run.
#[derive(Debug)]
pub enum TurnError {
    /// The person stopped the turn.
    Cancelled,
    /// Another Freehand process is running a turn in this session directory.
    SessionBusy(String),
    Io(String),
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TurnError::Cancelled => write!(f, "cancelled"),
            TurnError::SessionBusy(m) | TurnError::Io(m) => write!(f, "{m}"),
        }
    }
}

impl From<std::io::Error> for TurnError {
    fn from(e: std::io::Error) -> Self {
        TurnError::Io(e.to_string())
    }
}

#[derive(Debug)]
pub struct Cancelled;

impl From<Cancelled> for TurnError {
    fn from(_: Cancelled) -> Self {
        TurnError::Cancelled
    }
}

impl From<Cancelled> for CallFail {
    fn from(_: Cancelled) -> Self {
        CallFail::Cancelled
    }
}

/// The parts of an agent another thread may touch: the cancel flag and the queue of messages typed during a turn.
#[derive(Default)]
pub struct Shared {
    pub cancel: Arc<AtomicBool>,
    cancel_notify: tokio::sync::Notify,
    inbox: Mutex<Vec<(String, Vec<Value>)>>,
    live: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    ws_off: AtomicBool,
}

impl Shared {
    /// Stop the running turn: the model call is abandoned, the running command is killed.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub(crate) async fn cancelled(&self) {
        loop {
            let notified = self.cancel_notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// Keep a whole message for the next call.
    pub fn queue_message(&self, text: &str, images: Vec<Value>) {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.push((text.to_string(), images));
        // An image must wait for the next request. Later text must not overtake it.
        if inbox.iter().all(|(_, parts)| parts.is_empty()) {
            if let Some(sender) = self.live.lock().unwrap().as_ref() {
                let _ = sender.send(text.to_owned());
            }
        }
    }

    pub(crate) fn steerable(&self, cfg: &Map<String, Value>) -> bool {
        !self.ws_off.load(Ordering::Acquire) && super::wsclient::enabled(cfg)
    }

    pub(crate) fn listen(&self) -> (impl Drop + '_, tokio::sync::mpsc::UnboundedReceiver<String>) {
        struct Live<'a>(&'a Shared);
        impl Drop for Live<'_> {
            fn drop(&mut self) {
                self.0.live.lock().unwrap().take();
            }
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *self.live.lock().unwrap() = Some(tx);
        (Live(self), rx)
    }

    fn consume(&self, text: &str) {
        let mut inbox = self.inbox.lock().unwrap();
        if let Some(i) = inbox.iter().position(|(t, parts)| t == text && parts.is_empty()) {
            inbox.remove(i);
        }
    }

    /// Take back the latest matching message.
    pub fn unqueue(&self, text: &str) -> bool {
        self.withdraw(text).is_some()
    }

    /// Take back the latest matching message with its image parts; None when it was not withdrawn.
    pub fn withdraw(&self, text: &str) -> Option<Vec<Value>> {
        let mut inbox = self.inbox.lock().unwrap();
        let i = inbox.iter().rposition(|(t, _)| t == text)?;
        // The live transport may already have it.
        if inbox[i].1.is_empty() && self.live.lock().unwrap().is_some() {
            return None;
        }
        Some(inbox.remove(i).1)
    }

    /// Start only the first follow-up, leaving the others available for the next model step.
    pub(crate) fn take_one(&self) -> Option<(String, Vec<Value>)> {
        let mut inbox = self.inbox.lock().unwrap();
        if inbox.is_empty() {
            None
        } else {
            Some(inbox.remove(0))
        }
    }

    pub fn take_pending(&self) -> Vec<(String, Vec<Value>)> {
        std::mem::take(&mut *self.inbox.lock().unwrap())
    }
}

/// A message for a turn, or a failed model call to retry from the saved conversation.
#[derive(Debug, Clone)]
pub struct Prompt {
    pub text: String,
    /// The failed turn to go on with; the text and images are then not used.
    pub resume: Option<i64>,
    pub interactive: bool,
}

impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Prompt { text: text.into(), resume: None, interactive: true }
    }
}

impl From<&String> for Prompt {
    fn from(text: &String) -> Self {
        text.as_str().into()
    }
}

impl Prompt {
    pub fn resume(turn: i64) -> Self {
        Prompt { text: String::new(), resume: Some(turn), interactive: true }
    }
}

/// The tool that asks the person. Only interfaces that can collect answers install it.
pub trait UserInput: Send + Sync {
    fn spec(&self) -> Value;
    /// The result for the model. `stopped` says that the person stopped the turn: return at once.
    fn call(&self, args: &Value, stopped: &dyn Fn() -> bool) -> Result<String, String>;
}

/// The exact cached prefix of the last request, kept only while its tools run.
pub struct CacheWire {
    pub url: String,
    pub body: Map<String, Value>,
    pub kind: String,
    pub started: Instant,
    pub tokens: i64,
}

/// The usage of a refresh, or the status of the error that answered it.
type CacheAnswer = Result<Value, Option<u16>>;

/// The prompt-cache refreshes during one command.
struct KeepAlive {
    interval: Duration,
    read: f64,
    stop_at: f64,
    budget: Option<f64>,
    left: u64,
    running: Option<(std::sync::mpsc::Receiver<CacheAnswer>, Arc<AtomicBool>)>,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        if let Some((_, stop)) = &self.running {
            stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Waits up to the given time; true once commands may run.
pub type ToolsGate = Box<dyn Fn(Duration) -> bool + Send>;
pub type PreBash = Box<dyn Fn(&str) -> Option<String> + Send>;
pub type PostBash = Box<dyn Fn(&str, i64, f64) + Send>;
pub type Observer = Box<dyn FnMut(&str, &Value) + Send>;

/// The summary request of compaction: its own items, prompt, tools and settings over the agent's transports.
struct SummaryInput {
    cfg: Map<String, Value>,
    items: Vec<Value>,
}

enum Last {
    Model(ModelError),
    Text(String),
}

enum SendErr {
    Call(CallError),
    Final(ModelError),
}

pub struct Agent {
    pub h: PathBuf,
    pub log_dir: PathBuf,
    pub state_dir: PathBuf,
    pub out_dir: PathBuf,
    pub cfg: Map<String, Value>,
    pub prompt: String,
    pub items: Vec<Value>,
    pub transcript_sha: String,
    saved_stamp: Option<util::FileStamp>,
    pub saved_len: usize,
    pub saved_bytes: usize,
    /// An edited transcript has not yet been accepted by the API.
    pub edited_pending: bool,
    /// The current turn's items outside the provisional edit: what a rejected edit keeps.
    edit_tail: Vec<Value>,
    /// Commands this process has started, for a turn to know whether it can have changed files. A stopped one counts,
    /// a question to the person does not.
    pub(crate) commands_started: u64,
    /// transcript.json was edited while no process had the session open. The edit is taken up by the next turn, like
    /// one made between turns; until then `items` is the last accepted conversation.
    offline_edit: bool,
    /// The estimated context after an edit, until a request reports usage.
    pub context_est: Option<i64>,
    /// Harness notes queued for the next turn.
    pub notes: Vec<String>,
    /// `start()` has read the session's transcript and metadata: only then is there state of this session to save.
    pub state_loaded: bool,
    pub meta: Map<String, Value>,
    pub shared: Arc<Shared>,
    /// Only interfaces that can accept a message during a turn opt into live steering.
    pub steerable: bool,
    last_websocket: bool,
    pub trace: Trace,
    pub request_ends: Vec<usize>,
    pub observer: Option<Observer>,
    partial: Option<(usize, String)>,
    pub pre_bash_hook: Option<PreBash>,
    pub post_bash_hook: Option<PostBash>,
    pub log_to_stderr: bool,
    /// How the person signs in again where they are (the interface: /login).
    pub login_hint: String,
    pub user: String,
    pub provider: Arc<dyn Provider>,
    /// Whether the last `submit` put its message in the transcript. It returns before that when the session runs
    /// in another process or a stop came first, and the message is then still the caller's.
    pub submitted: bool,
    /// Work that overlaps the first request but should finish before a command can change files.
    pub tools_gate: Option<ToolsGate>,
    /// Told when a question starts to wait for the person, and before each command.
    pub(crate) boundary: Option<Boundary>,
    req: Option<i64>,
    summary: String,
    pending_summaries: Vec<String>,
    compacting: bool,
    summary_input: Option<SummaryInput>,
    response_started: bool,
    retry_waited: f64,
    no_stream_options: bool,
    tools_cache: Vec<Value>,
    user_input: Option<Arc<dyn UserInput>>,
    interactive: bool,
    /// The history a compaction replaced and whether an edit was pending then, until the API accepts the summary.
    rollback: Option<(Vec<Value>, bool)>,
    summary_key: String,
    last_wire: Option<CacheWire>,
    keepalive_off: bool,
}

fn ival(m: &Map<String, Value>, k: &str) -> i64 {
    m.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0)
}

fn fval(m: &Map<String, Value>, k: &str) -> f64 {
    m.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

/// Whether the ChatGPT sign-in signs this config's calls. Only OpenAI's own address gets it, and not when the config
/// names a key of its own: a gateway or a local server must never be sent the person's ChatGPT token.
pub fn plan_signs(cfg: &Map<String, Value>) -> bool {
    if cfg.get("provider").and_then(Value::as_str).unwrap_or(providers::RESPONSES) != providers::RESPONSES {
        return false;
    }
    let mode = cfg.get("auth").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    let (default_base, default_env) = providers::defaults(providers::RESPONSES);
    let base = cfg.get("api_base").and_then(Value::as_str).filter(|b| !b.is_empty()).unwrap_or(default_base);
    if base.trim_end_matches('/') != default_base.trim_end_matches('/') {
        return false;
    }
    if let Some(env) = cfg.get("api_key_env").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        if env != default_env && providers::api_key(env).is_some() {
            return false;
        }
    }
    auth::Store::default().has_login()
}

/// The items of a transcript file: `{"items": [...]}` or, as the model may write it, the bare list.
fn transcript_items(raw: &[u8]) -> Result<Vec<Value>, String> {
    let items = match serde_json::from_slice(raw).map_err(|e| e.to_string())? {
        Value::Object(mut m) => m.shift_remove("items").ok_or("'items'")?,
        other => other,
    };
    match items {
        Value::Array(a) if a.iter().all(Value::is_object) => Ok(a),
        _ => Err("expected {\"items\": [ {...}, ... ]}".into()),
    }
}

fn reasoning_ids(items: &[Value]) -> Vec<String> {
    let ids = items.iter().filter(|it| it["type"] == "reasoning");
    ids.filter_map(|it| it.get("id").and_then(Value::as_str).map(str::to_string)).collect()
}

/// The deadline item of the last Persistent turn.
fn latest_deadline(items: &[Value]) -> Option<&Value> {
    items.iter().rev().find(|it| it["type"] == "reasoning_deadline" && truthy(it.get("deadline")))
}

struct CallHooks<'a> {
    session: &'a Path,
    trace: &'a mut Trace,
    observer: &'a mut Option<Observer>,
    partial: &'a mut Option<(usize, String)>,
    req: &'a mut Option<i64>,
    summary: &'a mut String,
    pending: &'a mut Vec<String>,
    started: &'a mut bool,
    compacting: bool,
    turn: i64,
    cancel: Arc<AtomicBool>,
    idle: Duration,
}

impl Hooks for CallHooks<'_> {
    fn tuning_session(&self) -> Option<&Path> {
        Some(self.session)
    }

    fn tuning_request(&self) -> Option<i64> {
        *self.req
    }

    fn sending(&mut self, body: &Map<String, Value>, key: &str, cache_points: &[usize]) {
        *self.req = Some(self.trace.request(body, key, self.turn, cache_points));
    }

    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), CallError> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(CallError::Cancelled);
        }
        if self.compacting {
            return Ok(());
        }
        if kind == "response.output_text.delta" {
            if let Some((_, text)) = self.partial {
                text.push_str(data["delta"].as_str().unwrap_or_default());
            }
        } else if kind == "response.reasoning_summary_text.delta" {
            self.summary.push_str(data.get("delta").and_then(Value::as_str).unwrap_or(""));
        } else if kind == "response.reasoning_summary_part.done" && !self.summary.is_empty() {
            let mut f = Map::new();
            f.insert("text".into(), json!(self.summary));
            self.trace.note(*self.req, "summary", f);
            // A failed attempt's thoughts must not reappear after reloading the conversation.
            self.pending.push(util::clip(self.summary, 20000));
            self.summary.clear();
        }
        if let Some(obs) = self.observer.as_mut() {
            let payload = match kind {
                "response.output_text.delta" | "response.reasoning_summary_text.delta" => {
                    json!({"event": kind, "data": {"delta": data.get("delta").and_then(Value::as_str).unwrap_or("")}})
                }
                _ => json!({"event": kind, "data": {}}),
            };
            obs("stream", &payload);
        }
        Ok(())
    }

    fn started(&mut self) {
        *self.started = true;
    }

    fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    fn idle_timeout(&self) -> Duration {
        self.idle
    }
}

impl Agent {
    pub fn new(root: &Path) -> std::io::Result<Agent> {
        let log_dir = root.join("log");
        let state_dir = root.join(".state");
        let out_dir = log_dir.join("outputs");
        for d in [&log_dir, &state_dir, &out_dir] {
            std::fs::create_dir_all(d)?;
        }
        let user =
            std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_else(|_| "the current user".into());
        let tools_cache = tool_specs(&user, true);
        let meta = obj(json!({
            "turn": 0, "t0": float(util::now()), "status": "running", "finish_summary": null, "model_calls": 0,
            "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0,
            "cost_usd": 0.0, "last_context_tokens": 0, "model_latency_s": 0.0, "throttle_waits": 0,
                "throttle_wait_s": 0.0,
            "tool_calls": 0, "bash_calls": 0, "patches": 0, "images": 0, "restarts": 0, "crashes": 0,
            "transcript_edits": 0, "config_reloads": 0, "prompt_reloads": 0, "src_hash": "", "transcript_sha": "",
            "version": VERSION, "cost_known": true, "session_id": uuid::Uuid::new_v4().simple().to_string(),
                "auth": null,
        }));
        Ok(Agent {
            h: root.to_path_buf(),
            log_dir,
            state_dir,
            out_dir,
            cfg: default_config(),
            prompt: String::new(),
            items: vec![],
            transcript_sha: String::new(),
            saved_stamp: None,
            saved_len: 0,
            saved_bytes: 0,
            edited_pending: false,
            edit_tail: vec![],
            offline_edit: false,
            commands_started: 0,
            context_est: None,
            notes: vec![],
            state_loaded: false,
            meta,
            shared: Arc::new(Shared::default()),
            steerable: false,
            last_websocket: false,
            trace: Trace::new(&trace_dir(root)),
            request_ends: vec![],
            observer: None,
            partial: None,
            pre_bash_hook: None,
            post_bash_hook: None,
            log_to_stderr: true,
            login_hint: "`freehand login`".into(),
            user,
            provider: providers::get(None).expect("the default provider"),
            submitted: false,
            tools_gate: None,
            boundary: None,
            req: None,
            summary: String::new(),
            pending_summaries: vec![],
            compacting: false,
            summary_input: None,
            response_started: false,
            retry_waited: 0.0,
            no_stream_options: false,
            tools_cache,
            user_input: None,
            interactive: true,
            rollback: None,
            summary_key: String::new(),
            last_wire: None,
            keepalive_off: false,
        })
    }

    pub fn tools(&self) -> Vec<Value> {
        self.tools_cache.clone()
    }

    fn user_input_enabled(&self) -> bool {
        self.interactive
            && self.user_input.is_some()
            && self.cfg.get("request_user_input").is_none_or(|v| v == &Value::Bool(true))
    }

    /// The tools depend on the interface, the kind of run and one setting; requests and fingerprints share this list.
    fn refresh_tools(&mut self) {
        self.tools_cache = tool_specs(&self.user, self.interactive);
        if self.user_input_enabled() {
            self.tools_cache.extend(self.user_input.as_ref().map(|u| u.spec()));
        }
    }

    /// Install the tool that asks the person, before `start` or between turns.
    pub fn set_user_input(&mut self, tool: Arc<dyn UserInput>) {
        self.user_input = Some(tool);
        self.refresh_tools();
        if self.state_loaded {
            self.load_prompt();
        }
    }

    pub fn model(&self) -> String {
        self.cfg.get("model").and_then(Value::as_str).unwrap_or("").to_string()
    }

    fn cfg_str(&self, k: &str) -> String {
        self.cfg.get(k).and_then(Value::as_str).unwrap_or("").to_string()
    }

    // ---- files ------------------------------------------------------------------------------------------------- //

    pub fn log(&mut self, msg: &str) {
        let line = format!("{} {msg}", util::strftime_local("%H:%M:%S"));
        let _ = util::append_line(&self.log_dir.join("harness.log"), &line);
        if self.log_to_stderr {
            eprintln!("{line}");
        }
        self.observe_with("log", || json!({"message": msg}));
    }

    pub fn observe(&mut self, kind: &str, data: Value) {
        self.observe_with(kind, || data);
    }

    fn observe_with(&mut self, kind: &str, data: impl FnOnce() -> Value) {
        if let Some(obs) = self.observer.as_mut() {
            match kind {
                "model_call" => self.partial = Some((self.items.len(), String::new())),
                "retry" | "transport_fallback" => {
                    if let Some((_, text)) = &mut self.partial {
                        text.clear();
                    }
                }
                "compaction_start" | "compaction" | "compaction_failed" => self.partial = None,
                _ => {}
            }
            let payload = data();
            obs(kind, &payload);
        }
    }

    pub fn journal(&self, kind: &str, fields: Value) {
        let mut rec = Map::new();
        rec.insert("ts".into(), float(round(util::now(), 3)));
        rec.insert("turn".into(), json!(ival(&self.meta, "turn")));
        rec.insert("kind".into(), json!(kind));
        if let Value::Object(f) = fields {
            rec.extend(f);
        }
        let _ = util::append_line(
            &self.log_dir.join("journal.jsonl"),
            &pyjson::to_string(&Value::Object(rec), pyjson::UNICODE),
        );
    }

    fn check_cancel(&self) -> Result<(), Cancelled> {
        if self.shared.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    fn sleep(&self, seconds: f64) -> Result<(), Cancelled> {
        let end = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
        loop {
            self.check_cancel()?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            std::thread::sleep((end - now).min(Duration::from_millis(50)));
        }
    }

    pub fn reset_cancel(&self) {
        self.shared.cancel.store(false, Ordering::SeqCst);
    }

    pub fn load_config(&mut self) {
        let p = self.h.join("config.json");
        let raw = match std::fs::read(&p) {
            Ok(r) => r,
            Err(_) => {
                let d = Value::Object(default_config());
                util::write_json(&p, &d).unwrap_or_default()
            }
        };
        let parsed: Result<Map<String, Value>, String> = (|| {
            let data: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            let data = data.as_object().cloned().ok_or("config.json must be a JSON object")?;
            compaction::validate(data.get("compaction"))?;
            for key in ["progress_updates", "request_user_input"] {
                if data.get(key).is_some_and(|v| !v.is_boolean()) {
                    return Err(format!("{key} must be true or false"));
                }
            }
            Ok(data)
        })();
        match parsed {
            Ok(data) => {
                let names_a_key = truthy(data.get("api_key_env"));
                let mut cfg = default_config();
                cfg.extend(data);
                if !names_a_key {
                    // Not the default OPENAI_API_KEY for a config that names none: key_env decides, by the address.
                    cfg.insert("api_key_env".into(), Value::Null);
                }
                self.cfg = cfg;
                self.refresh_tools();
            }
            Err(e) => self
                .notes
                .push(format!("[harness] config.json is not valid JSON ({e}); the previous settings stay in effect.")),
        }
    }

    pub fn load_prompt(&mut self) {
        let p = self.h.join("prompt.md");
        let raw = std::fs::read_to_string(&p).unwrap_or_else(|_| {
            let d = "You are a coding agent.\n".to_string();
            let _ = std::fs::write(&p, &d);
            d
        });
        // The prompt names the transcript by its real path, and an image in the words of the transcript's API format.
        self.prompt = raw
            .replace("{transcript_path}", &self.h.join("transcript.json").to_string_lossy())
            .replace("{image_part}", self.provider.image_part());
        if self.user_input_enabled() {
            self.prompt = self.prompt.replacen("Tool: bash.", "Tools: bash, request_user_input.", 1);
        }
        if self.cfg.get("progress_updates") == Some(&json!(true)) {
            self.prompt.push_str(progress::PROMPT);
        }
    }

    /// Between turns: move the session to another API. transcript.json is converted to that API's format, earlier
    /// reasoning is left out (it only verifies for the model that wrote it), and the model is told.
    pub fn switch_api(&mut self, model: &str, provider: &str, settings: Map<String, Value>) -> Result<(), String> {
        self.load_transcript_if_edited("between turns");
        let old = self.provider.name();
        imagefiles::capture(&mut self.items, old, &self.h, &self.cfg);
        let mut items = providers::convert::convert(&self.items, old, provider)
            .ok_or_else(|| format!("a session cannot move from {old} to {provider}; start a new one with /new"))?;
        let new_provider = providers::get(Some(provider))?;
        let (before, previous) = (self.items.len(), self.model());
        // Two accounts can use the same wire format. Do not forward the old one's private reasoning or
        // provider-specific signatures just because no conversion was necessary.
        let changed = old != provider || self.provider.strip_reasoning(&mut items) > 0;
        if changed && before > 0 {
            let previous_items = std::mem::replace(&mut self.items, items);
            let pending = std::mem::replace(&mut self.edited_pending, false);
            let tail = std::mem::take(&mut self.edit_tail);
            if let Err(e) = self.save_transcript(true) {
                self.items = previous_items;
                self.edited_pending = pending;
                self.edit_tail = tail;
                self.save_transcript(true).map_err(|err| format!("{e}. Could not restore transcript: {err}"))?;
                return Err(e.to_string());
            }
        }
        self.cfg.insert("model".into(), json!(model));
        self.cfg.insert("provider".into(), json!(provider));
        self.cfg.extend(settings);
        self.provider = new_provider;
        self.load_prompt();
        self.request_ends.clear();
        self.last_wire = None;
        self.keepalive_off = false;
        self.no_stream_options = false;
        if changed && before > 0 {
            self.notes.push(format!(
                "[harness] the person switched the model from {previous} to {model}. {} was converted to the {} API \
                    format; \
earlier reasoning could not be carried over.",
                self.h.join("transcript.json").display(),
                providers::format_name(provider)
            ));
            self.journal(
                "api_switch",
                json!({"model": model, "before": old, "after": provider, "items_before": before,
                                              "items_after": self.items.len()}),
            );
            self.save_meta();
        }
        Ok(())
    }

    /// A harness note to the model, where the API takes one.
    pub fn append_note(&mut self, text: &str) {
        let model = self.model();
        self.provider.add_note(&mut self.items, &model, text);
    }

    pub fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let text = self.notes.join("\n");
            self.notes.clear();
            self.append_note(&text);
        }
    }

    /// Give tool calls left without a result (a crash mid-turn) an error result, so the next request is valid.
    pub(crate) fn refresh_prompt(&mut self) {
        self.refresh_tools();
        self.load_prompt();
    }

    pub fn repair_tool_pairs(&mut self) -> usize {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they returned; \
each got an error result. Re-run them if still needed."
            ));
            self.journal("tool_result_repair", json!({"added": added}));
            let _ = self.save_transcript(true);
            self.save_meta();
        }
        added
    }

    /// A response that a safety classifier stopped ends the turn: none of it is kept or run, and it is not retried.
    pub fn handle_refusal(&mut self, resp: &Value) -> Option<String> {
        let mut details = resp.get("refusal").filter(|v| !v.is_null()).cloned();
        let output = resp.get("output").and_then(Value::as_array).cloned().unwrap_or_default();
        if details.is_none() {
            let refused = output.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("message")
                    && item
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|c| c.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("refusal")))
                        .unwrap_or(false)
            });
            if refused {
                details = Some(json!({"type": "refusal"}));
            }
        }
        let details = details?;
        let category = details.get("category").and_then(Value::as_str).map(str::to_string);
        self.journal("refusal", json!({"details": details, "discarded_blocks": output.len()}));
        let mut f = Map::new();
        f.insert("category".into(), category.clone().map(Value::from).unwrap_or(Value::Null));
        f.insert("discarded_blocks".into(), json!(output.len()));
        self.trace.note(self.req, "refusal", f);
        let model = self.model();
        self.log(&format!("classifier refusal [{}] on {model}: stopped", category.as_deref().unwrap_or("unknown")));
        Some(format!(
            "the model's safety classifier declined this turn{}; nothing from that response was kept or run",
            category.map(|c| format!(" ({c})")).unwrap_or_default()
        ))
    }

    pub fn save_transcript(&mut self, good: bool) -> std::io::Result<()> {
        imagefiles::capture(&mut self.items, self.provider.name(), &self.h, &self.cfg);
        self.meta.insert("transcript_edit_pending".into(), json!(self.edited_pending));
        if self.edited_pending && !self.edit_tail.is_empty() {
            self.meta.insert("transcript_edit_tail".into(), json!(self.edit_tail));
        } else {
            self.meta.shift_remove("transcript_edit_tail");
        }
        let path = self.h.join("transcript.json");
        let raw = pyjson::to_string_items_file(&self.items).into_bytes();
        if self.edited_pending {
            // First what tells the edit from the messages after it. Stopped in between, the next process would take
            // all of it for an edit made meanwhile, and drop the messages with it if the API refuses it.
            self.meta.insert("transcript_sha".into(), json!(sha_hex(&raw)));
            self.save_meta();
        }
        util::write_atomic(&path, &raw)?;
        self.saved_stamp = util::FileStamp::path(&path);
        self.saved_bytes = raw.len();
        self.transcript_sha = sha_hex(&raw);
        self.saved_len = self.items.len();
        self.meta.insert("transcript_sha".into(), json!(self.transcript_sha));
        // An edited transcript becomes "last good" only once the API has accepted it; a crashed turn never does.
        if good && !self.edited_pending {
            std::fs::copy(&path, self.state_dir.join("transcript.last_good.json"))?;
        }
        Ok(())
    }

    /// Adopt an edited transcript.json and keep the current turn's unsaved output. An append-only image edit follows
    /// that output, so it preserves the conversation prefix of reasoning already generated.
    pub fn load_transcript_if_edited(&mut self, when: &str) {
        let path = self.h.join("transcript.json");
        let cur_stamp = util::FileStamp::path(&path);
        if let (Some(prev), Some(cur)) = (self.saved_stamp, cur_stamp) {
            if prev == cur {
                return;
            }
        }
        let raw = match std::fs::read(&path) {
            Ok(r) => r,
            Err(_) => return,
        };
        let digest = sha_hex(&raw);
        if digest == self.transcript_sha {
            self.saved_stamp = cur_stamp;
            return;
        }
        self.saved_stamp = cur_stamp;
        let tail: Vec<Value> = self.items.get(self.saved_len..).map(<[Value]>::to_vec).unwrap_or_default();
        let items = match transcript_items(&raw) {
            Ok(i) => i,
            Err(e) => {
                self.notes.push(format!(
                    "[harness] transcript.json was edited but could not be loaded ({e}); the previous transcript is \
                        used."
                ));
                self.transcript_sha = digest;
                return;
            }
        };
        let before = self.saved_len.min(self.items.len());
        let bytes_before = self.saved_bytes;
        let old: Vec<Value> = self.items[..before].to_vec();
        let turn = ival(&self.meta, "turn");
        let append_view = when == "mid-turn"
            && items.len() > before
            && items[..before] == old[..]
            && items[before..].iter().all(images::image_message);
        self.trace.edit(turn, when, &old, &items);
        let n_items = items.len();
        if !self.edited_pending {
            self.edit_tail = tail.clone();
        }
        if append_view {
            self.items.extend_from_slice(&items[before..]);
        } else {
            self.items = items.clone();
            self.items.extend(tail.iter().cloned());
            // What the file now holds, so that a second edit before the next save takes only the items added after it.
            self.saved_len = n_items;
            self.saved_bytes = raw.len();
        }
        self.transcript_sha = digest;
        self.edited_pending = true;
        let edits = ival(&self.meta, "transcript_edits") + 1;
        self.meta.insert("transcript_edits".into(), json!(edits));
        let kept = if tail.is_empty() || append_view {
            String::new()
        } else {
            format!("; the {} items of the current turn were appended after them", tail.len())
        };
        self.notes.push(format!("[harness] loaded your edited transcript.json ({before} -> {n_items} items{kept})."));
        let t0 = self.context_est.unwrap_or_else(|| ival(&self.meta, "last_context_tokens"));
        let old_val = Value::Array(old);
        let items_val = Value::Array(items);
        let (t1, i0, i1) = images::estimate_tokens(t0, &old_val, &items_val);
        self.context_est = t1;
        let viewed = if when != "between turns" { images::viewed_images(&old_val, &items_val) } else { None };
        let t0v = if t0 != 0 { json!(t0) } else { Value::Null };
        self.journal(
            "transcript_edit",
            json!({"when": when, "items_before": before, "items_after": n_items, "tail": tail.len(),
            "bytes_before": bytes_before, "bytes_after": raw.len(), "tokens_before": t0v, "tokens_after_est": t1,
            "images_before": i0, "images_after": i1, "viewed": viewed}),
        );
        if std::mem::take(&mut self.offline_edit) {
            self.repair_tool_pairs();
        }
        self.observe(
            "transcript_edit",
            json!({"when": when, "before": before, "after": n_items,
            "bytes_before": bytes_before,
            "bytes_after": raw.len(), "tokens_before": t0v, "tokens_after_est": t1, "images_before": i0,
                "images_after": i1,
            "viewed": viewed}),
        );
    }

    /// Between turns: take up what another Freehand process did with this session since this one last saved it.
    pub fn sync(&mut self) -> bool {
        let Ok(Value::Object(disk)) = util::read_json(&self.state_dir.join("meta.json")) else { return false };
        let theirs = disk.get("transcript_sha").and_then(Value::as_str).unwrap_or("").to_string();
        if theirs.is_empty() {
            return false;
        }
        // A request that failed again leaves the conversation as it was, but not the turn.
        let moved = ["turn", "status"].iter().any(|key| disk.get(*key) != self.meta.get(*key));
        let raw = if theirs == self.transcript_sha { None } else { std::fs::read(self.h.join("transcript.json")).ok() };
        match raw {
            Some(raw) if sha_hex(&raw) == theirs => {}
            // Damaged since: the good copy has what the other process saved, and this one's items do not.
            Some(raw) if moved && transcript_items(&raw).is_err() => {}
            // The same conversation, or an edit of theirs. An edit is reported where it is loaded, not here.
            _ => {
                if moved {
                    self.meta.extend(disk);
                    self.take_pending_edit();
                }
                return false;
            }
        }
        if self.load_state().is_err() {
            return false;
        }
        self.context_est = None;
        true
    }

    fn take_pending_edit(&mut self) {
        self.edited_pending = truthy(self.meta.get("transcript_edit_pending"));
        self.edit_tail = match self.meta.get("transcript_edit_tail").and_then(Value::as_array) {
            Some(tail) if self.edited_pending => tail.clone(),
            _ => vec![],
        };
    }

    pub fn save_meta(&mut self) {
        let t0 = fval(&self.meta, "t0");
        self.meta.insert("elapsed_s".into(), float(round(util::now() - t0, 1)));
        let raw = pyjson::to_string_object_with_newline(&self.meta, pyjson::FILE);
        let _ = util::write_atomic(&self.state_dir.join("meta.json"), raw.as_bytes());
    }

    /// A crash can leave an output on disk before the corresponding journal entry or counter update.
    fn recover_turn(&self) -> i64 {
        static NAME: OnceLock<Regex> = OnceLock::new();
        let name = regex(&NAME, r"^t([0-9]+)_c[0-9]+\.txt$");
        let outputs = std::fs::read_dir(&self.out_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| name.captures(&e.file_name().to_string_lossy()).and_then(|c| c[1].parse::<i64>().ok()));
        // The last write may have been interrupted: a line that does not parse is skipped.
        let journal = std::fs::read(self.log_dir.join("journal.jsonl")).unwrap_or_default();
        let recorded = journal
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .filter_map(|record| record.get("turn").and_then(Value::as_i64));
        outputs.chain(recorded).max().unwrap_or(0).max(0)
    }

    /// The last accepted transcript, if the one in the file is a later edit that no process has taken up yet. An edit
    /// that still waits for the API's answer has marks of its own.
    fn before_offline_edit(&self, meta: &Map<String, Value>, raw: &[u8]) -> Option<(Vec<u8>, Vec<Value>)> {
        let saved = meta.get("transcript_sha").and_then(Value::as_str).filter(|sha| !sha.is_empty())?;
        if self.edited_pending || sha_hex(raw) == saved || transcript_items(raw).is_err() {
            return None;
        }
        let good = std::fs::read(self.state_dir.join("transcript.last_good.json")).ok()?;
        // Stopped between saving the transcript and the counters: this is no edit.
        if good == raw {
            return None;
        }
        let items = transcript_items(&good).ok()?;
        Some((good, items))
    }

    /// Resume after a restart. Returns true when a previous state existed. Metadata that cannot be read, or a broken
    /// transcript without a good copy, is an error: starting afresh would write over the session.
    pub fn load_state(&mut self) -> Result<bool, String> {
        let path = self.state_dir.join("meta.json");
        let meta = match util::read_json(&path) {
            Ok(Value::Object(m)) => m,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("cannot read {}: {e}", path.display()));
            }
            _ => Map::new(),
        };
        self.meta.extend(meta.clone());
        if meta.get("turn").and_then(Value::as_i64).is_none_or(|t| t < 0) {
            let turn = self.recover_turn();
            self.meta.insert("turn".into(), json!(turn));
        }
        if !meta.contains_key("transcript_edit_tail") {
            self.meta.shift_remove("transcript_edit_tail");
        }
        self.take_pending_edit();
        self.offline_edit = false;
        let p = self.h.join("transcript.json");
        let raw = match std::fs::read(&p) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(!meta.is_empty()),
            Err(e) => return Err(format!("cannot read {}: {e}", p.display())),
        };
        let accepted = self.before_offline_edit(&meta, &raw);
        self.offline_edit = accepted.is_some();
        match transcript_items(&raw) {
            Ok(_) if self.offline_edit => {
                let (good, items) = accepted.unwrap();
                self.items = items;
                self.transcript_sha = sha_hex(&good);
                self.saved_stamp = None; // so that the next turn looks at the file
                self.saved_bytes = good.len();
            }
            Ok(items) => {
                // Stopped between saving the transcript and its marks: a transcript that is the good copy has no edit.
                let good = || std::fs::read(self.state_dir.join("transcript.last_good.json"));
                if self.edited_pending && good().is_ok_and(|good| good == raw) {
                    self.edited_pending = false;
                    self.edit_tail.clear();
                }
                self.items = items;
                self.transcript_sha = sha_hex(&raw);
                self.saved_stamp = util::FileStamp::path(&p);
                self.saved_bytes = raw.len();
            }
            Err(_) => {
                let path = self.state_dir.join("transcript.last_good.json");
                let good = std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                self.items = transcript_items(&good)
                    .map_err(|_| format!("transcript.json and {} hold no transcript", path.display()))?;
                // The good copy is from before the edit: the messages that followed it are kept apart. Together they
                // are the conversation again, so the next save makes them the good copy. `meta` keeps both marks until
                // then: it can be saved without the transcript, and the next recovery needs them.
                self.items.append(&mut self.edit_tail);
                self.edited_pending = false;
                self.transcript_sha = String::new();
                self.saved_stamp = None;
                self.saved_bytes = 0;
            }
        }
        self.saved_len = self.items.len();
        // A crash can leave the conversation on disk before its counters. Missing spend isn't zero spend.
        if !self.items.is_empty() && !meta.contains_key("cost_usd") {
            self.meta.insert("cost_known".into(), json!(false));
        }
        Ok(!meta.is_empty() || !self.items.is_empty())
    }

    // ---- model ------------------------------------------------------------------------------------------------- //

    /// The secret for the next call and which credential it is: a sign-in, "api_key" or "none".
    pub fn credentials(&self, force_refresh: bool) -> Result<(Option<String>, &'static str), AuthError> {
        if self.provider.name() == providers::COPILOT {
            return Ok((None, "copilot"));
        }
        let cfg = self.summary_input.as_ref().map(|s| &s.cfg).unwrap_or(&self.cfg);
        let method = Method::of(cfg)?;
        if matches!(method, Method::OAuth(p) if self.provider.name() != p.provider()) {
            return Err(AuthError::NeedLogin("OAuth provider mismatch.".into()));
        }
        method.credential(cfg, force_refresh)
    }

    fn retry_limit(&self, key: &str) -> u32 {
        let fallback = match key {
            "request_max_retries" => 4,
            "stream_max_retries" => 5,
            _ => 0,
        };
        let n = self.cfg.get(key).and_then(Value::as_i64).unwrap_or(fallback);
        n.clamp(0, 100) as u32
    }

    #[allow(clippy::too_many_arguments)]
    fn backoff(
        &mut self,
        wait: f64,
        reason: &str,
        attempt: u32,
        status: Option<u16>,
        detail: &str,
        layer: &str,
        max_retries: Option<u32>,
    ) -> Result<bool, Cancelled> {
        // An explicitly configured budget remains an additional cap on waits, not a request deadline.
        if let Some(budget) = self.cfg.get("retry_budget_s").and_then(Value::as_f64) {
            if self.retry_waited + wait > budget {
                return Ok(false);
            }
        }
        self.log(&format!(
            "model call failed ({reason}); retrying in {}s ({layer} retry {})",
            fmt_g(wait),
            attempt + 1
        ));
        self.observe(
            "retry",
            json!({"reason": reason, "status": status, "wait_s": wait, "attempt": attempt + 1,
            "detail": util::clip(detail, 2000), "layer": layer, "max_retries": max_retries,
            "retry_at": util::now() + wait, "waiting_for_network": layer == "connection"}),
        );
        self.sleep(wait)?;
        self.retry_waited += wait;
        if let Some(s) = status {
            if s == 429 || s >= 500 {
                let n = ival(&self.meta, "throttle_waits") + 1;
                self.meta.insert("throttle_waits".into(), json!(n));
                let w = fval(&self.meta, "throttle_wait_s") + wait;
                self.meta.insert("throttle_wait_s".into(), float(w));
            }
        }
        Ok(true)
    }

    fn outcome(&mut self, ok: bool, fields: Map<String, Value>) {
        if let Some(n) = self.req {
            self.trace.response(n, ok, fields);
        }
    }

    fn fallback_http(&mut self, detail: &str) {
        self.shared.ws_off.store(true, Ordering::Release);
        self.last_websocket = false;
        let message = "Falling back from WebSockets to HTTPS transport.";
        self.log(&format!("{message} {detail}"));
        self.observe("transport_fallback", json!({"message":message,"detail":util::clip(detail,2000)}));
    }

    fn send_once(&mut self, token: Option<&str>, kind: &str) -> Result<Value, CallError> {
        let t1 = Instant::now();
        self.req = None;
        self.summary.clear();
        self.pending_summaries.clear();
        self.response_started = false;
        let idle_ms = self.cfg.get("stream_idle_timeout_ms").and_then(Value::as_f64).unwrap_or(300000.0);
        let idle = Duration::from_secs_f64((idle_ms / 1000.0).max(0.001));
        let provider = self.provider.clone();
        let session_id = self.meta.get("session_id").and_then(Value::as_str).unwrap_or("").to_string();
        let turn = ival(&self.meta, "turn");
        let mut summary_ends: Vec<usize> = vec![];
        self.last_websocket = self.steerable && self.summary_input.is_none() && self.shared.steerable(&self.cfg);
        let result = {
            let Agent {
                cfg,
                prompt,
                items,
                trace,
                observer,
                partial,
                req,
                summary,
                pending_summaries,
                response_started,
                request_ends,
                no_stream_options,
                summary_input,
                compacting,
                shared,
                tools_cache,
                last_wire,
                keepalive_off,
                h,
                ..
            } = self;
            let sent = imagefiles::outgoing(items, provider.name(), h);
            let mut wire = None;
            let mut hooks = CallHooks {
                session: h,
                trace,
                observer,
                partial,
                req,
                summary,
                pending: pending_summaries,
                started: response_started,
                compacting: *compacting,
                turn,
                cancel: shared.cancel.clone(),
                idle,
            };
            let mut request = match summary_input {
                Some(s) => Request {
                    cfg: &s.cfg,
                    prompt: compaction::SYSTEM,
                    items: &s.items,
                    tools: &[],
                    session_id: &session_id,
                    request_ends: &mut summary_ends,
                    no_stream_options,
                    summary: true,
                    cache_wire: &mut wire,
                },
                None => Request {
                    cfg,
                    prompt,
                    items: sent.as_deref().unwrap_or(items),
                    tools: tools_cache,
                    session_id: &session_id,
                    request_ends,
                    no_stream_options,
                    summary: false,
                    cache_wire: &mut wire,
                },
            };
            let out = if self.last_websocket {
                match providers::responses::send_ws(&request, token, kind, &mut hooks, shared) {
                    Ok(out) => out,
                    Err(detail) => {
                        self.check_cancel().map_err(|_| CallError::Cancelled)?;
                        self.fallback_http(&detail);
                        return self.send_once(token, kind);
                    }
                }
            } else {
                provider.send(&mut request, token, kind, &mut hooks)
            };
            *last_wire = wire.filter(|_| !*keepalive_off);
            out
        };
        let latency = round(t1.elapsed().as_secs_f64(), 3);
        match result {
            Err(e) => {
                let mut f = Map::new();
                f.insert("latency_s".into(), float(latency));
                let (etype, status, body) = match &e {
                    CallError::Http { status, body, .. } => ("HTTPStatusError", json!(status), body.clone()),
                    CallError::StreamFailure { body, .. } => ("StreamFailure", Value::Null, body.clone()),
                    CallError::StreamInterrupted(m) => ("StreamInterrupted", Value::Null, m.clone()),
                    CallError::Net(n) => ("ConnectionError", Value::Null, n.message().to_string()),
                    CallError::Json(m) => ("JSONDecodeError", Value::Null, m.clone()),
                    CallError::Cancelled => ("Cancelled", Value::Null, String::new()),
                };
                f.insert("error_type".into(), json!(etype));
                f.insert("status".into(), status);
                f.insert("code".into(), auth::error_code(&body).map(Value::from).unwrap_or(Value::Null));
                f.insert("error".into(), json!(body));
                self.outcome(false, f);
                Err(e)
            }
            Ok(mut out) => {
                if let Some(Value::Array(previous)) = out.as_object_mut().and_then(|m| m.remove("_previous")) {
                    for reply in previous {
                        self.account(&reply);
                    }
                }
                let secs = t1.elapsed().as_secs_f64();
                out["_latency_s"] = float(secs);
                let mut f = Map::new();
                f.insert("latency_s".into(), float(round(secs, 3)));
                f.insert("status".into(), out.get("status").cloned().unwrap_or(Value::Null));
                f.insert("output".into(), out.get("output").cloned().unwrap_or(Value::Null));
                f.insert("usage".into(), out.get("usage").cloned().unwrap_or(Value::Null));
                for k in ["incomplete_details", "refusal", "stop_reason"] {
                    if truthy(out.get(k)) {
                        f.insert(k.into(), out[k].clone());
                    }
                }
                self.outcome(true, f);
                for s in std::mem::take(&mut self.pending_summaries) {
                    self.journal("reasoning", json!({"text": s}));
                }
                Ok(out)
            }
        }
    }

    fn send_request(&mut self, token: Option<&str>, kind: &str) -> Result<Value, SendErr> {
        let limit = self.retry_limit("request_max_retries");
        let api_base = self.cfg_str("api_base");
        let mut attempt = 0;
        loop {
            if self.check_cancel().is_err() {
                return Err(SendErr::Call(CallError::Cancelled));
            }
            match self.send_once(token, kind) {
                Ok(r) => return Ok(r),
                Err(CallError::Http { status, body, retry_after }) => {
                    let err = ModelError::new(status, body.clone());
                    // Some servers report an overflow as a 5xx; resending cannot make it fit.
                    if status < 500 || non_retryable(err.code.as_deref()) || err.overflow() || attempt == limit {
                        return Err(SendErr::Call(CallError::Http { status, body, retry_after }));
                    }
                    let wait = retry_after.unwrap_or_else(|| retry_delay(attempt));
                    match self.backoff(
                        wait,
                        &format!("HTTP {status}"),
                        attempt,
                        Some(status),
                        &error_detail(&body),
                        "request",
                        Some(limit),
                    ) {
                        Err(Cancelled) => return Err(SendErr::Call(CallError::Cancelled)),
                        Ok(false) => return Err(SendErr::Final(self.gave_up(Last::Model(err), false))),
                        Ok(true) => {}
                    }
                }
                Err(CallError::Net(n)) => {
                    if self.check_cancel().is_err() {
                        return Err(SendErr::Call(CallError::Cancelled));
                    }
                    if let NetError::Tls { cert: true, .. } = n {
                        return Err(SendErr::Final(ModelError::new(0, n.describe())));
                    }
                    let local = refused_here(&n, &api_base);
                    if local && attempt + 1 >= LOCAL_REFUSED_TRIES {
                        return Err(SendErr::Final(self.gave_up(Last::Text(n.describe()), true)));
                    }
                    if attempt == limit {
                        return Err(SendErr::Call(CallError::Net(n)));
                    }
                    let max = if local { limit.min(2) } else { limit };
                    match self.backoff(retry_delay(attempt), &n.describe(), attempt, None, "", "request", Some(max)) {
                        Err(Cancelled) => return Err(SendErr::Call(CallError::Cancelled)),
                        Ok(false) => return Err(SendErr::Final(self.gave_up(Last::Text(n.describe()), false))),
                        Ok(true) => {}
                    }
                }
                Err(other) => return Err(SendErr::Call(other)),
            }
            attempt += 1;
        }
    }

    fn gave_up(&mut self, last: Last, local: bool) -> ModelError {
        let waited = format!("after retrying for {:.0}s", self.retry_waited);
        let mut err = match last {
            Last::Model(m) => ModelError::new(m.status, m.body),
            _ if local => {
                let base = self.cfg_str("api_base");
                let wher = url::Url::parse(&base)
                    .ok()
                    .map(|u| {
                        format!(
                            "{}{}",
                            u.host_str().unwrap_or(""),
                            u.port().map(|p| format!(":{p}")).unwrap_or_default()
                        )
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or(base);
                ModelError::new(
                    0,
                    format!(
                    "nothing is listening at {wher} (the connection was refused). That address is on this machine: \
                        start \
the server there (a gateway such as LiteLLM, or Ollama), or point api_base at the right port. Not retried for longer, \
because waiting does not start a server"),
                )
            }
            Last::Text(t) => ModelError::new(0, t),
        };
        err.retried_s = self.retry_waited;
        self.log(&format!("model call failed {waited}: {err}"));
        err
    }

    /// A failed model call in words the person can act on: who answered, what it means, the service's own message,
    /// and what to do; the raw body stays in the call trace.
    pub fn failure_text(&self, exc: &ModelError) -> String {
        let host = url::Url::parse(&self.cfg_str("api_base"))
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or("the service".into());
        let mut detail = if exc.status != 0 { error_detail(&exc.body) } else { exc.body.clone() };
        static LINK: OnceLock<Regex> = OnceLock::new();
        if !(detail.ends_with('.')
            || detail.ends_with('!')
            || detail.ends_with('?')
            || regex(&LINK, r"https?://\S+$").is_match(&detail))
        {
            detail.push('.');
        }
        let chatgpt = self.meta.get("auth").and_then(Value::as_str) == Some("chatgpt");
        let env = providers::key_env(&self.cfg, self.provider.name());
        let retried = if exc.retried_s > 0.0 {
            format!(", still after retrying for {:.0}s", exc.retried_s)
        } else {
            String::new()
        };
        // A sign-in of another tool is repaired there; no key of ours is missing.
        let refused_sign_in = |host: &str, status: u16, detail: &str| {
            let fix = Method::of(&self.cfg).ok()?.external_fix(&self.cfg)?;
            Some(format!("{host} did not accept the sign-in (HTTP {status}): {detail} {fix}"))
        };
        let s = exc.status;
        match s {
            0 => format!("No answer from {host}{retried}: {detail}"),
            401 if self.provider.name() == providers::COPILOT => {
                "GitHub Copilot sign-in was not accepted. Run `freehand login copilot` to sign in again.".into()
            }
            401 => {
                if let Some(p) = self.meta.get("auth").and_then(Value::as_str).and_then(OAuth::from_id) {
                    return format!("{} was not accepted (HTTP 401). Run `freehand login {}`.", p.label(), p.id());
                }
                if let Some(text) = refused_sign_in(&host, 401, &detail) {
                    return text;
                }
                let fix = match env {
                    _ if chatgpt => format!("Run {} to sign in again.", self.login_hint),
                    Some(env) => format!("Check the key in ${env}, or save a new one with {}.", self.login_hint),
                    // nothing was sent to refuse: the provider's own key stays with the provider's own address
                    None => {
                        return format!(
                            "{host} asked for an API key and none was sent (HTTP 401): {detail} Name the variable that \
                             holds the key for this address with --api-key-env (or \"api_key_env\" in config.json)."
                        )
                    }
                };
                format!(
                    "{host} did not accept the {} (HTTP 401): {detail} {fix}",
                    if chatgpt {
                        "ChatGPT \
                    sign-in"
                    } else {
                        "API key"
                    }
                )
            }
            _ if s == 402 || exc.code.as_deref() == Some("insufficient_quota") => {
                format!("{host} says the account has no credit or quota left (HTTP {s}): {detail}")
            }
            403 => refused_sign_in(&host, 403, &detail)
                .unwrap_or_else(|| format!("{host} refused the request (HTTP 403): {detail}")),
            404 => format!(
                "{host} does not know the model {} or the address (HTTP 404): {detail} Pick another model with /model, \
                    or check api_base.",
                self.model()
            ),
            413 => format!(
                "The request is too large for {host} (HTTP 413): {detail} Earlier images count toward the size limit. \
                 Try fewer or smaller attachments, or start a new conversation."
            ),
            429 => format!("{host} is limiting requests from this account (HTTP 429){retried}: {detail}"),
            _ if s >= 500 => format!("{host} is failing (HTTP {s}){retried}: {detail}"),
            200 => format!("{host} sent a reply that could not be read{retried}: {detail}"),
            _ => format!("{host} answered HTTP {s}: {detail}"),
        }
    }

    pub fn call_model(&mut self) -> Result<Value, CallFail> {
        let (mut force_refresh, mut refreshed) = (false, false);
        let (mut unreadable, mut retries, mut connection_retries) = (0u32, 0u32, 0u32);
        let limit = self.retry_limit("stream_max_retries");
        self.retry_waited = 0.0;
        let mut last: Last;
        let api_base = self.cfg_str("api_base");
        loop {
            self.check_cancel()?;
            let (mut retry_after, mut status, mut detail): (Option<f64>, Option<u16>, String) =
                (None, None, String::new());
            let (token, kind) = match self.credentials(force_refresh) {
                Ok(c) => c,
                Err(AuthError::NeedLogin(m)) => return Err(CallFail::NeedLogin(m)),
                Err(AuthError::Temporary(m)) => {
                    self.check_cancel()?;
                    if retries >= limit
                        || !self.backoff(
                            retry_delay(retries),
                            &format!("sign-in refresh: {m}"),
                            retries,
                            None,
                            "",
                            "stream",
                            Some(limit),
                        )?
                    {
                        return Err(CallFail::Model(self.gave_up(Last::Text(m), false)));
                    }
                    retries += 1;
                    continue;
                }
            };
            force_refresh = false;
            self.meta.insert("auth".into(), json!(kind));
            let reason: String;
            match self.send_request(token.as_deref(), kind) {
                Ok(r) => return Ok(r),
                Err(SendErr::Final(m)) => return Err(CallFail::Model(m)),
                Err(SendErr::Call(CallError::Cancelled)) => return Err(CallFail::Cancelled),
                Err(SendErr::Call(CallError::Json(e))) => {
                    self.check_cancel()?;
                    unreadable += 1;
                    let m = ModelError::new(200, format!("the API returned a response that could not be parsed ({e})"));
                    if unreadable > 1 {
                        return Err(CallFail::Model(m));
                    }
                    last = Last::Model(m);
                    reason = "the response could not be read".into();
                    status = Some(200);
                }
                Err(SendErr::Call(CallError::Http { status: s, body, retry_after: ra })) => {
                    self.check_cancel()?;
                    let m = ModelError::new(s, body.clone());
                    if renews(kind, s) && !refreshed {
                        refreshed = true;
                        force_refresh = true;
                        continue;
                    }
                    if non_retryable(m.code.as_deref()) {
                        return Err(CallFail::Model(m));
                    }
                    // HTTP 5xx has already used its request retries. Only server advice permits another batch.
                    let rate_limit = matches!(m.code.as_deref(), Some("rate_limit_exceeded" | "rate_limit_error"));
                    if !(s == 408 || s == 409 || (s == 429 && rate_limit) || ((s == 429 || s >= 500) && ra.is_some())) {
                        return Err(CallFail::Model(self.gave_up(Last::Model(m), false)));
                    }
                    last = Last::Model(m);
                    retry_after = ra;
                    status = Some(s);
                    reason = format!("HTTP {s}");
                    detail = error_detail(&body);
                }
                Err(SendErr::Call(CallError::StreamFailure { code, body, retry_after: ra })) => {
                    self.check_cancel()?;
                    let st = if code.as_deref() == Some(USAGE_LIMIT_CODE) { 429 } else { 200 };
                    let m = ModelError::new(st, body.clone());
                    if non_retryable(code.as_deref())
                        || image_input_error(&body)
                        || m.overflow()
                        || (self.edited_pending && m.rejects_transcript_edit())
                    {
                        return Err(CallFail::Model(m));
                    }
                    retry_after = ra;
                    if matches!(code.as_deref(), Some("server_overloaded" | "policy_capacity_unavailable"))
                        && ra.is_none()
                    {
                        return Err(CallFail::Model(m));
                    }
                    status = Some(st);
                    reason = format!("the stream failed ({})", code.as_deref().unwrap_or("None"));
                    detail = error_detail(&body);
                    last = Last::Model(m);
                }
                Err(SendErr::Call(CallError::StreamInterrupted(msg))) => {
                    self.check_cancel()?;
                    reason = "the connection was cut before the reply was finished".into();
                    last = Last::Text(reason.clone());
                    detail = msg;
                }
                Err(SendErr::Call(CallError::Net(n))) => {
                    self.check_cancel()?;
                    reason = n.describe();
                    last = Last::Text(reason.clone());
                    if refused_here(&n, &api_base) {
                        return Err(CallFail::Model(self.gave_up(last, true)));
                    }
                    // Timeouts have a bounded stream budget; a lost network can recover without a new user turn.
                    if n.connection_failure()
                        && self.cfg.get("unbounded_connection_retries").map(|v| truthy(Some(v))).unwrap_or(true)
                    {
                        let wait = (CONNECTION_RETRY_DELAY_S * 2f64.powi(connection_retries.min(4) as i32)).min(60.0);
                        if !self.backoff(wait, &reason, connection_retries, None, &reason, "connection", None)? {
                            break;
                        }
                        connection_retries += 1;
                        continue;
                    }
                }
            }
            self.check_cancel()?;
            if retries >= limit {
                if self.last_websocket {
                    if let Some(wait) = retry_after {
                        if !self.backoff(wait, &reason, retries, status, &detail, "stream", Some(limit))? {
                            break;
                        }
                    }
                    self.fallback_http(if detail.is_empty() { &reason } else { &detail });
                    retries = 0;
                    continue;
                }
                break;
            }
            let wait = retry_after.unwrap_or_else(|| retry_delay(retries));
            if !self.backoff(wait, &reason, retries, status, &detail, "stream", Some(limit))? {
                break;
            }
            retries += 1;
        }
        Err(CallFail::Model(self.gave_up(last, false)))
    }

    /// The prices for a request with `inp` input tokens, or None for an unknown model.
    fn rates(&self, inp: i64) -> Option<Value> {
        let model = self.model();
        let pr = self
            .cfg
            .get("pricing_per_token")
            .filter(|p| truthy(Some(p)))
            .cloned()
            .or_else(|| pricing::lookup(&base_model(&model)).cloned())
            .or_else(|| pricing::cached_pricing(&model))?;
        let above = pr.get("long_above").and_then(Value::as_i64).filter(|a| *a != 0).unwrap_or(LONG_CONTEXT_ABOVE);
        Some(if truthy(pr.get("long")) && inp > above { pr["long"].clone() } else { pr })
    }

    pub fn account(&mut self, resp: &Value) {
        self.account_with(resp, false);
    }

    fn account_with(&mut self, resp: &Value, keepalive: bool) {
        let u = resp.get("usage").cloned().unwrap_or(json!({}));
        let int = |v: Option<&Value>| v.and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))).unwrap_or(0);
        let inp = int(u.get("input_tokens"));
        let cached = int(u.get("input_tokens_details").and_then(|d| d.get("cached_tokens")));
        let written = int(u.get("input_tokens_details").and_then(|d| d.get("cache_write_tokens")));
        let out = int(u.get("output_tokens"));
        let reasoning = int(u.get("output_tokens_details").and_then(|d| d.get("reasoning_tokens")));
        let priced = self.model();
        let (cost, has_cost) = if let Some(rate) = self.rates(inp) {
            let r = |k: &str| rate.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            let plain = (inp - cached - written).max(0); // input tokens neither read from nor written to the cache
            let write_rate = rate.get("cache_write").and_then(Value::as_f64).unwrap_or_else(|| r("input"));
            (
                plain as f64 * r("input")
                    + cached as f64 * r("cached_input")
                    + written as f64 * write_rate
                    + out as f64 * r("output"),
                true,
            )
        } else if let Some(c) = u.get("cost_usd").and_then(Value::as_f64) {
            (c, true)
        } else {
            self.meta.insert("cost_known".into(), json!(false));
            (0.0, false)
        };
        let m = &mut self.meta;
        let add = |m: &mut Map<String, Value>, k: &str, n: i64| {
            let v = ival(m, k) + n;
            m.insert(k.into(), json!(v));
        };
        add(m, "input_tokens", inp);
        add(m, "cached_tokens", cached);
        add(m, "cache_write_tokens", written);
        add(m, "output_tokens", out);
        add(m, "reasoning_tokens", reasoning);
        let total = round(fval(m, "cost_usd") + cost, 6);
        m.insert("cost_usd".into(), float(total));
        if keepalive {
            add(m, "cache_keepalives", 1);
            let spent = round(fval(m, "cache_keepalive_cost_usd") + cost, 6);
            m.insert("cache_keepalive_cost_usd".into(), float(spent));
            // Even a partial rewrite can cost more than many reads. Don't pay for another one.
            let before = self.last_wire.as_ref().map_or(i64::MAX, |w| w.tokens);
            let hit = cached >= before && written == 0 && out == 0;
            if !hit {
                self.last_wire = None;
            }
            self.journal(
                "cache_keepalive",
                json!({"ok": true, "hit": hit, "input_tokens": inp, "cached_tokens": cached,
                    "cache_write_tokens": written, "output_tokens": out,
                    "cost_usd": if has_cost { float(round(cost, 6)) } else { Value::Null }}),
            );
            return;
        }
        add(m, "model_calls", 1);
        // The Copilot SDK measures the imported conversation; its billed input can describe a shorter one.
        let context = resp
            .get("_provider_context_tokens")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0 && self.provider.name() == providers::COPILOT);
        m.insert("last_context_tokens".into(), json!(context.unwrap_or(inp)));
        let latency = resp.get("_latency_s").and_then(Value::as_f64).unwrap_or(0.0);
        let lat = round(fval(m, "model_latency_s") + latency, 1);
        m.insert("model_latency_s".into(), float(lat));
        self.context_est = None;
        let mut rec = obj(json!({"request": self.req, "model": resp.get("model").cloned().unwrap_or(Value::Null),
                "request_model": priced}));
        if self.compacting {
            rec.insert("purpose".into(), json!("compaction"));
        }
        rec.extend(obj(json!({"status": resp.get("status").cloned().unwrap_or(Value::Null), "input_tokens": inp,
            "cached_tokens": cached, "cache_write_tokens": written, "output_tokens": out, "reasoning_tokens": reasoning,
            "cost_usd": if has_cost { float(round(cost, 6)) } else { Value::Null },
            "latency_s": float(round(latency, 1)),
                "incomplete": resp.get("incomplete_details").cloned().unwrap_or(Value::Null)})));
        self.journal("model_call", Value::Object(rec));
        // The worker owns the agent during a turn. Publish the updated counters before the next tool or call.
        if self.observer.is_some() {
            self.observe("usage", Value::Object(self.meta.clone()));
        }
    }

    fn budget_stop(&self) -> Option<String> {
        let limit = self.cfg.get("max_cost_usd").filter(|v| !v.is_null())?;
        let shown = pyjson::dumps(limit);
        if !self.meta.get("cost_known").is_none_or(|v| truthy(Some(v))) {
            return Some(format!(
                "Cannot enforce max_cost_usd={shown}: past spending is unknown. Start a new session with known pricing \
                 (pricing_per_token) and a remaining budget. Setting prices now cannot recover past costs."
            ));
        }
        (fval(&self.meta, "cost_usd") >= limit.as_f64()?).then(|| format!("max_cost_usd={shown} reached"))
    }

    fn compaction_event(&mut self, kind: &str, fields: Value) {
        self.journal(kind, fields.clone());
        self.observe(kind, fields);
    }

    fn request_fingerprint(&self) -> String {
        compaction::request_fingerprint(&json!(self.model()), self.provider.name(), &self.prompt, &self.tools_cache)
    }

    pub fn context_tokens(&self) -> i64 {
        compaction::context_tokens(&self.meta, &self.items, &self.prompt, &self.tools_cache, self.request_fingerprint())
    }

    /// Replace the older history with a summary: opt-in, and a last resort while it is off. Returns whether the
    /// transcript was compacted.
    pub fn compact_context(&mut self, force: bool) -> Result<bool, Cancelled> {
        self.compact_context_with(force, None).map(|(compacted, _)| compacted)
    }

    fn compact_context_with(
        &mut self,
        force: bool,
        req_fp: Option<(&str, bool)>,
    ) -> Result<(bool, Option<String>), Cancelled> {
        let mut opts = compaction::settings(&self.cfg);
        let enabled = truthy(opts.get("enabled"));
        if !enabled {
            // Off, compaction is still a last resort at the window's edge: a turn that overflows is lost anyway, and a
            // model that keeps its own context short never gets there. The person's start point is for opting in.
            opts.insert("threshold_tokens".into(), Value::Null);
        }
        let limit = compaction::threshold(&self.cfg, &opts);
        if !force && limit.is_none() {
            return Ok((false, None));
        }
        let owned_fp;
        let (fp, want_full) = match req_fp {
            Some((s, want)) => (s, want),
            None => {
                owned_fp = self.request_fingerprint();
                (owned_fp.as_str(), false)
            }
        };
        let (before, full_prefix) = compaction::context_tokens_and_prefix(
            &self.meta,
            &self.items,
            &self.prompt,
            &self.tools_cache,
            fp,
            want_full && !force,
        );
        if !force && limit.map(|l| before <= l).unwrap_or(true) {
            return Ok((false, full_prefix));
        }
        let keep = opts.get("keep_recent_tokens").and_then(Value::as_i64).unwrap_or(20000);
        let Some(prepared) = compaction::prepare(&self.items, keep) else {
            return Ok((false, full_prefix));
        };
        self.compact_prepared(prepared, before, force, enabled).map(|ok| (ok, None))
    }

    fn compact_prepared(
        &mut self,
        prepared: compaction::Prepared,
        before: i64,
        force: bool,
        enabled: bool,
    ) -> Result<bool, Cancelled> {
        self.check_cancel()?;
        // A follow-up may change the retained tail without changing the paid summary request at all.
        let summary_key = compaction::fingerprint(&json!([
            self.provider.name(),
            self.cfg.get("model"),
            self.cfg.get("api_base"),
            prepared.previous,
            prepared.history,
            prepared.prefix
        ]));
        if self.meta.get("rejected_compaction").and_then(Value::as_str) == Some(&summary_key) {
            return Ok(false);
        }
        let original = self.items.clone();
        let original_cfg = self.cfg.clone();
        let (last_context, context_est) = (self.meta.get("last_context_tokens").cloned(), self.context_est);
        let original_sha = self.transcript_sha.clone();
        let reason = match (force, enabled) {
            (true, _) => "overflow",
            (false, true) => "threshold",
            (false, false) => "fallback",
        };
        self.observe("compaction_start", json!({"tokens_before": before, "reason": reason}));
        let mut tasks = vec![(prepared.history.clone(), prepared.previous.clone(), false)];
        if !prepared.prefix.is_empty() {
            tasks.push((prepared.prefix.clone(), String::new(), true));
        }
        self.compacting = true;
        let result: Result<String, String> = (|| {
            let mut parts = vec![];
            for (messages, previous, split) in tasks {
                if messages.is_empty() && previous.is_empty() {
                    continue;
                }
                // A split summary can have spent the budget on its first part.
                if let Some(stop) = self.budget_stop() {
                    return Err(stop);
                }
                let content = compaction::prompt(&messages, self.provider.name(), &previous, split);
                let items = vec![self.provider.user(&[json!({"type": "input_text", "text": content})])];
                let mut cap =
                    original_cfg.get("max_output_tokens").and_then(Value::as_i64).filter(|n| *n != 0).unwrap_or(16384);
                if let Some(window) = original_cfg.get("context_window").and_then(Value::as_i64).filter(|w| *w != 0) {
                    cap = cap.min(
                        window
                            - compaction::estimate(&Value::Array(items.clone()))
                            - compaction::estimate(&json!(compaction::SYSTEM))
                            - 1024,
                    );
                }
                if cap < 256 {
                    return Err("not enough context space to generate a summary".into());
                }
                let mut extra =
                    original_cfg.get("request_extra").and_then(Value::as_object).cloned().unwrap_or_default();
                for key in [
                    "tools",
                    "tool_choice",
                    "parallel_tool_calls",
                    "messages",
                    "input",
                    "system",
                    "instructions",
                    "max_tokens",
                    "max_completion_tokens",
                    "max_output_tokens",
                    "response_format",
                    "text",
                ] {
                    extra.remove(key);
                }
                let mut cfg = original_cfg.clone();
                cfg.insert("max_output_tokens".into(), json!(cap));
                cfg.insert("mid_turn_steering".into(), json!("off"));
                cfg.insert("parallel_tool_calls".into(), json!(true));
                cfg.insert("request_extra".into(), Value::Object(extra));
                self.summary_input = Some(SummaryInput { cfg, items });
                let resp = match self.call_model() {
                    Ok(r) => r,
                    Err(CallFail::Cancelled) => return Err("\u{0}cancelled".into()),
                    Err(CallFail::Model(m)) => return Err(self.failure_text(&m)),
                    Err(CallFail::NeedLogin(m)) => return Err(m),
                };
                self.account(&resp);
                self.meta.insert("last_context_tokens".into(), last_context.clone().unwrap_or(json!(0)));
                self.context_est = context_est;
                let (_, calls, reply) = self.provider.digest(&resp, false);
                let refused = truthy(resp.get("refusal"))
                    || resp.get("stop_reason").and_then(Value::as_str) == Some("refusal")
                    || resp
                        .get("output")
                        .and_then(Value::as_array)
                        .map(|o| {
                            o.iter().any(|it| {
                                it.get("content")
                                    .and_then(Value::as_array)
                                    .map(|c| c.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("refusal")))
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false);
                if resp.get("status").and_then(Value::as_str) != Some("completed")
                    || !calls.is_empty()
                    || reply.trim().is_empty()
                    || refused
                {
                    return Err("the summary was empty, incomplete, refused, or contained tool calls".into());
                }
                parts.push(format!(
                    "{}{}",
                    if split { "## Current Task (Early Messages)\n" } else { "" },
                    reply.trim()
                ));
            }
            Ok(parts.join("\n\n"))
        })();
        self.compacting = false;
        self.summary_input = None;
        self.meta.insert("last_context_tokens".into(), last_context.unwrap_or(json!(0)));
        self.context_est = context_est;
        self.save_meta();
        let summary = match result {
            Ok(s) => s,
            Err(e) if e == "\u{0}cancelled" => return Err(Cancelled),
            Err(e) => {
                // Keep the error out of model context; the person's original history remains authoritative.
                self.compaction_event("compaction_failed", json!({"error": e}));
                return Ok(false);
            }
        };
        self.check_cancel()?;
        let mut replacement = vec![self.provider.user(&[json!({"type": "input_text",
            "text": format!("{}{summary}{}", compaction::PREFIX, compaction::SUFFIX)})])];
        let mut kept = prepared.kept.clone();
        if matches!(self.provider.name(), providers::ANTHROPIC | providers::RESPONSES) {
            // Signed thinking and encrypted reasoning belong to the prefix the summary replaced.
            self.provider.strip_reasoning(&mut kept);
        }
        if persistent::native(&original_cfg) {
            replacement.extend(latest_deadline(&original).filter(|d| !kept.contains(d)).cloned());
        }
        replacement.extend(kept);
        if summary.is_empty()
            || compaction::estimate(&Value::Array(replacement.clone()))
                >= compaction::estimate(&Value::Array(original.clone()))
        {
            self.compaction_event("compaction_failed", json!({"error": "the summary would not reduce the context"}));
            return Ok(false);
        }
        // A concurrent transcript edit must win over the summary of the old version.
        self.load_transcript_if_edited("before the call");
        if self.transcript_sha != original_sha {
            self.compaction_event(
                "compaction_failed",
                json!({"error": "the transcript changed while summarizing; kept the edit"}),
            );
            return Ok(false);
        }
        let turn = ival(&self.meta, "turn");
        let archive =
            self.out_dir.join(format!("compaction-{turn:04}-{}.json", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let _ = util::write_json(&archive, &json!({"items": original}));
        self.trace.edit(turn, "compaction", &original, &replacement);
        let new_items = replacement.len();
        self.summary_key = summary_key;
        self.rollback = Some((original.clone(), self.edited_pending));
        self.items = replacement;
        self.request_ends.clear();
        self.meta.remove("compaction_usage");
        self.context_est = Some(self.context_tokens());
        self.edited_pending = true;
        let _ = self.save_transcript(true);
        self.save_meta();
        self.compaction_event(
            "compaction",
            json!({"tokens_before": before, "estimated_tokens_after": self.context_est,
            "old_items": original.len(), "new_items": new_items, "archive": archive.to_string_lossy(),
                "reason": reason, "fallback": !enabled}),
        );
        Ok(true)
    }

    // ---- tools ------------------------------------------------------------------------------------------------- //

    pub fn out_path(&self, k: usize) -> PathBuf {
        self.out_dir.join(format!("t{:03}_c{k}.txt", ival(&self.meta, "turn")))
    }

    /// Whether and how often to refresh the prompt cache while the next command runs. A refresh is only useful while
    /// all of them together cost less than the cache write they can save.
    fn keepalive(&self) -> Option<KeepAlive> {
        let wire = self.last_wire.as_ref()?;
        let interval = self.cfg.get("cache_keepalive_s").and_then(Value::as_f64).filter(|s| *s > 0.0 && *s < 300.0)?;
        let rates = self.rates(ival(&self.meta, "last_context_tokens"))?;
        let rate = |k: &str| rates.get(k).and_then(Value::as_f64);
        let read = rate("cached_input").unwrap_or(0.0);
        let write = rate("cache_write").or_else(|| rate("input")).unwrap_or(0.0);
        (0.0 < read && read < write).then(|| KeepAlive {
            interval: Duration::from_secs_f64(interval),
            read,
            stop_at: fval(&self.meta, "cost_usd") + wire.tokens as f64 * (write - read),
            budget: self.cfg.get("max_cost_usd").and_then(Value::as_f64).filter(|b| *b != 0.0),
            left: self.cfg.get("cache_keepalive_max").and_then(Value::as_u64).unwrap_or(200),
            running: None,
        })
    }

    /// Start a refresh that is due, or take up the answer of the one under way, without waiting for either: a slow
    /// request must never delay killing the command. Returns whether to go on with refreshes.
    fn refresh_cache(&mut self, k: &mut KeepAlive, deadline: Instant) -> bool {
        use std::sync::mpsc::TryRecvError;
        if let Some((rx, _)) = &k.running {
            let answer = match rx.try_recv() {
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => Err(None),
                Ok(answer) => answer,
            };
            k.running = None;
            match answer {
                Ok(usage) => self.account_with(&json!({"usage": usage}), true),
                Err(status) => {
                    self.last_wire = None;
                    self.keepalive_off = matches!(status, Some(400 | 404 | 422));
                    self.journal("cache_keepalive", json!({"ok": false, "status": status}));
                }
            }
        }
        let Some(wire) = &self.last_wire else { return false };
        let age = wire.started.elapsed();
        if age < k.interval {
            return wire.started + k.interval < deadline;
        }
        let after = fval(&self.meta, "cost_usd") + wire.tokens as f64 * k.read;
        // Once it expired, a refresh would buy the very write it is there to save.
        let expired = age >= Duration::from_secs(300);
        if k.left == 0 || expired || after >= k.stop_at || k.budget.is_some_and(|b| after > b) {
            return false;
        }
        k.left -= 1;
        let (provider, cfg) = (self.provider.clone(), self.cfg.clone());
        let (url, body, kind) = (wire.url.clone(), wire.body.clone(), wire.kind.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let idle = self.cfg.get("stream_idle_timeout_ms").and_then(Value::as_f64).unwrap_or(300000.0) / 1000.0;
        let timeout = Duration::from_secs_f64(idle.clamp(0.001, 30.0));
        k.running = Some((rx, stop.clone()));
        if let Some(wire) = &mut self.last_wire {
            wire.started = Instant::now();
        }
        std::thread::spawn(move || {
            // Provider error bodies are neither logged nor allowed to fail the command.
            let answer = match Method::of(&cfg).and_then(|m| m.credential(&cfg, false)) {
                Ok((Some(token), now)) if now == kind => {
                    provider.keepalive(&cfg, &token, &kind, &url, body, timeout, stop)
                }
                _ => Err(None),
            };
            let _ = tx.send(answer);
        });
        true
    }

    fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String, TurnError> {
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
        let raw_timeout = args.get("timeout_s").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| {
            self.cfg.get("bash_timeout_s").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(120))
        });
        let parsed = match &raw_timeout {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        let Some(t) = parsed.filter(|t| t.is_finite()) else {
            return Ok(format!(
                "bash: timeout_s must be a number of seconds, got {}; the command was not run",
                util::clip(&pyjson::dumps(&raw_timeout), 200)
            ));
        };
        let timeout = t.trunc() as i64;
        if !(1..=86400).contains(&timeout) {
            return Ok(format!(
                "bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"
            ));
        }
        let cwd = {
            let w = self.cfg_str("workdir");
            if w.is_empty() {
                "/app".to_string()
            } else {
                w
            }
        };
        std::fs::create_dir_all(&cwd)?;
        let outfile = self.out_path(k);
        let policy = self.cfg.get("shell_environment_policy").filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        let filtered_env = policy.map(|p| {
            let env: BTreeMap<String, String> = std::env::vars().collect();
            let mut env = shellenv::filter_env(&env, Some(p));
            if super::cliproxy::active(&self.cfg) {
                env.remove(super::cliproxy::ENV);
            }
            env.insert("FREEHAND_SESSION".into(), self.h.to_string_lossy().into_owned());
            env
        });
        if let Some(why) = self.pre_bash_hook.as_ref().and_then(|hook| hook(&cmd)).filter(|s| !s.is_empty()) {
            return Ok(format!("bash: blocked by hook: {why}"));
        }
        self.check_cancel()?;
        let t1 = Instant::now();
        let shell = {
            type BashCache = Option<(Option<std::ffi::OsString>, PathBuf)>;
            static BASH_CACHE: OnceLock<Mutex<BashCache>> = OnceLock::new();
            let path_env = std::env::var_os("PATH");
            let cache = BASH_CACHE.get_or_init(|| Mutex::new(None));
            let hit =
                cache.lock().ok().and_then(|g| g.as_ref().filter(|(p, _)| *p == path_env).map(|(_, b)| b.clone()));
            hit.unwrap_or_else(|| {
                let resolved =
                    util::which("bash").or_else(|| util::which("sh")).unwrap_or_else(|| PathBuf::from("bash"));
                if let Ok(mut g) = cache.lock() {
                    *g = Some((path_env, resolved.clone()));
                }
                resolved
            })
        };
        let mut f = std::fs::File::create(&outfile)?;
        f.write_all(format!("$ {cmd}\n").as_bytes())?;
        f.flush()?;
        let mut command = Command::new(&shell);
        command.arg("-lc").arg(&cmd).current_dir(&cwd).stdin(Stdio::null()).stdout(f.try_clone()?).stderr(f);
        if let Some(env) = &filtered_env {
            command.env_clear().envs(env);
        } else {
            if super::cliproxy::active(&self.cfg) {
                command.env_remove(super::cliproxy::ENV);
            }
            command.env("FREEHAND_SESSION", &self.h);
        }
        crate::platform::new_session(&mut command);
        let mut child = command.spawn()?;
        self.commands_started += 1;
        let deadline = Instant::now() + Duration::from_secs(timeout as u64);
        let wake_on_input = self.cfg.get("reasoning_effort").and_then(Value::as_str)
            == Some(crate::modelmetadata::PERSISTENT)
            && persistent::is_wait(&cmd);
        let mut keepalive = self.keepalive();
        let mut killed = false;
        let mut poll_step = Duration::from_micros(500);
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if self.shared.is_cancelled() {
                crate::platform::signal_group(&child, rustix::process::Signal::KILL);
                let _ = child.wait();
                return Err(TurnError::Cancelled); // the turn ends, the output is not shown to the model
            }
            if wake_on_input && !self.shared.inbox.lock().unwrap().is_empty() {
                crate::platform::signal_group(&child, rustix::process::Signal::KILL);
                let status = child.wait()?;
                writeln!(std::fs::OpenOptions::new().append(true).open(&outfile)?, "[woken by user input]")?;
                break status;
            }
            if Instant::now() >= deadline {
                killed = true;
                crate::platform::signal_group(&child, rustix::process::Signal::KILL);
                break child.wait()?;
            }
            if let Some(k) = keepalive.as_mut() {
                if !self.refresh_cache(k, deadline) {
                    keepalive = None;
                }
            }
            std::thread::sleep(poll_step);
            poll_step = (poll_step * 2).min(Duration::from_millis(20));
        };
        if keepalive.is_some_and(|k| k.running.is_some()) {
            self.last_wire = None; // cut off: the cache may or may not have been refreshed
        }
        use std::os::unix::process::ExitStatusExt;
        let rc: i64 = status.code().map(i64::from).or_else(|| status.signal().map(|s| -(s as i64))).unwrap_or(-1);
        let dur = t1.elapsed().as_secs_f64();
        self.check_cancel()?;
        if let Some(hook) = &self.post_bash_hook {
            hook(&cmd, rc, dur);
        }
        let size = std::fs::metadata(&outfile)?.len();
        let mut raw = Vec::with_capacity(size.min(4_000_256) as usize);
        let mut fh = std::fs::File::open(&outfile)?;
        if size <= 4_000_000 {
            fh.read_to_end(&mut raw)?;
        } else {
            raw.resize(2_000_000, 0);
            fh.read_exact(&mut raw)?;
            raw.extend_from_slice(
                format!("\n…[{} bytes omitted here; full output: {}]…\n", size - 4_000_000, outfile.display())
                    .as_bytes(),
            );
            fh.seek(SeekFrom::Start(size - 2_000_000))?;
            fh.read_to_end(&mut raw)?;
        }
        let owned_text = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        let prefix = format!("$ {cmd}\n");
        let text = owned_text.strip_prefix(&prefix).unwrap_or(&owned_text);
        let char_count = if text.is_ascii() { text.len() } else { text.chars().count() };
        let n = ival(&self.meta, "bash_calls") + 1;
        self.meta.insert("bash_calls".into(), json!(n));
        self.journal(
            "tool_result",
            json!({"tool": "bash", "exit_code": rc, "killed": killed, "duration_s": float(round(dur, 1)),
            "chars": char_count, "output": outfile.to_string_lossy()}),
        );
        let limit =
            self.cfg.get("tool_output_max_chars").and_then(Value::as_u64).filter(|n| *n != 0).unwrap_or(40000) as usize;
        let skip =
            if rc != 0 || killed { Some("command_failed") } else { (size > 4_000_000).then_some("partial_capture") };
        let shown = super::rtk::render(&cmd, text, limit, &outfile, &self.h, skip);
        let tail =
            if killed { format!("[killed after {timeout}s timeout]") } else { format!("[exit {rc}, {dur:.1}s]") };
        Ok(if shown.trim().is_empty() { tail } else { format!("{}\n{tail}", shown.trim_end_matches('\n')) })
    }

    /// Advisory lock per session directory so two processes (CLI and another interface) cannot corrupt one session.
    pub(crate) fn session_lock(&self) -> Result<FileLock, TurnError> {
        match FileLock::try_exclusive(&self.state_dir.join("session.lock"))? {
            Some(l) => Ok(l),
            None => Err(TurnError::SessionBusy(format!(
                "session {} is already running in another Freehand process",
                self.h.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            ))),
        }
    }

    // ---- loop -------------------------------------------------------------------------------------------------- //

    pub fn status_line(&self) -> String {
        let m = &self.meta;
        let cost = if m.get("cost_known").map(|v| truthy(Some(v))).unwrap_or(true) {
            format!(" | ${:.2}", fval(m, "cost_usd"))
        } else {
            String::new()
        };
        let window = self
            .cfg
            .get("context_window")
            .and_then(Value::as_i64)
            .filter(|w| *w != 0)
            .map(|w| format!(" / {}", thousands(w)))
            .unwrap_or_default();
        // The Copilot SDK imports the whole conversation again, so its next size is known only as an estimate.
        let used = match self.context_est {
            Some(est) if self.provider.name() == providers::COPILOT => est,
            _ => ival(m, "last_context_tokens"),
        };
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost} | {:.1} min elapsed",
            ival(m, "turn"),
            thousands(used),
            thousands(ival(m, "input_tokens")),
            thousands(ival(m, "cached_tokens")),
            thousands(ival(m, "output_tokens")),
            (util::now() - fval(m, "t0")) / 60.0
        )
    }

    pub fn finish(&mut self, status: &str, summary: &str) {
        self.meta.insert("status".into(), json!(status));
        self.meta.insert("finish_summary".into(), json!(summary));
        let _ = std::fs::write(self.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"));
        self.journal("finish", json!({"status": status, "summary": util::clip(summary, 2000)}));
        let _ = self.save_transcript(true);
        self.save_meta();
        let cost = if self.meta.get("cost_known").map(|v| truthy(Some(v))).unwrap_or(true) {
            format!("${:.2}", fval(&self.meta, "cost_usd"))
        } else {
            "cost unknown".into()
        };
        let turn = ival(&self.meta, "turn");
        self.log(&format!("finished: {status} after {turn} turns, {cost}"));
    }

    /// Load state, config and prompt. Returns whether an earlier run of this session was resumed.
    pub fn start(&mut self) -> Result<bool, String> {
        self.start_with_repair(true)
    }

    /// A reader joining a running turn must not repair a tool call whose result is still pending.
    pub(crate) fn start_with_repair(&mut self, repair: bool) -> Result<bool, String> {
        let resumed = self.load_state()?;
        self.state_loaded = true;
        self.load_config();
        let name = self.cfg.get("provider").and_then(Value::as_str).map(str::to_string);
        self.provider = providers::get(name.as_deref())?;
        if let Some(window) = self.provider.window(&self.cfg, &self.meta) {
            self.cfg.insert("context_window".into(), json!(window));
        }
        self.load_prompt();
        self.meta.insert("src_hash".into(), json!(sha_hex(format!("freehand-rs {RUST_VERSION}").as_bytes())));
        // A repair saves the transcript, which would write over an edit that has not been taken up.
        if resumed && repair && !self.offline_edit {
            self.repair_tool_pairs();
        }
        Ok(resumed)
    }

    /// Headless: work on task.md until the model replies without a tool call or a stop condition is reached.
    pub fn run(&mut self) -> Result<i32, TurnError> {
        self.run_recorded(|_, _| Ok(()), |(), _| {})
    }

    /// `run`, with a caller's record of a new session's first turn. `begin` gets the task, under the session lock.
    pub fn run_recorded<T>(
        &mut self,
        begin: impl FnOnce(&mut Agent, &str) -> Result<T, TurnError>,
        end: impl FnOnce(T, &mut Agent),
    ) -> Result<i32, TurnError> {
        let _lock = self.session_lock()?;
        let resumed = self.start().map_err(TurnError::Io)?;
        let mut guard = None;
        if !resumed {
            let task = std::fs::read_to_string(self.h.join("task.md")).unwrap_or_else(|_| "No task given.".into());
            guard = Some(begin(self, &task)?);
            self.items = vec![self.provider.user(&[json!({"type": "input_text", "text": task})])];
            self.journal("user", json!({"text": task}));
            self.save_transcript(true)?;
            let msg = format!(
                "start: model={} effort={} api={}",
                self.model(),
                self.cfg_str("reasoning_effort"),
                self.cfg_str("api_base")
            );
            self.log(&msg);
        } else {
            let msg = format!("resumed at turn {} ({} items)", ival(&self.meta, "turn"), self.items.len());
            self.log(&msg);
        }
        let result = self.run_turn(false);
        if let Some(guard) = guard {
            end(guard, self);
        }
        let (status, summary) = result?;
        self.finish(&status, &summary);
        Ok(if status == "error" || status == "stopped_usage_limit" { 1 } else { 0 })
    }

    /// Interactive, between turns: something the person shares without asking for a turn (e.g. `!command`). Fails with
    /// SessionBusy while another Freehand process runs a turn of this session.
    pub fn add_user_context(&mut self, text: &str) -> Result<(), TurnError> {
        // Unlocked, this save could land inside another process's turn and replace what that turn had written.
        let _lock = self.session_lock()?;
        self.sync();
        self.load_transcript_if_edited("between turns");
        self.append_user(text, vec![]);
        self.journal("user", json!({"text": text, "context_only": true}));
        self.save_transcript(true)?;
        if self.edited_pending {
            self.save_meta();
        }
        Ok(())
    }

    fn append_user(&mut self, text: &str, images: Vec<Value>) -> Value {
        let attached = !images.is_empty();
        let mut parts = vec![json!({"type": "input_text", "text": text})];
        parts.extend(images);
        let mut item = self.provider.user(&parts);
        if self.edited_pending {
            if attached {
                // The recovery tail and the transcript must share the snapshot, not the inline attachment.
                item = imagefiles::capture_pending(item, self.provider.name(), &self.h, &self.cfg);
            }
            self.edit_tail.push(item.clone());
        }
        self.items.push(item.clone());
        item
    }

    /// The transcript that the next turn starts from: the file, if it was edited while no process had it open.
    pub(crate) fn file_sha(&self) -> String {
        let edited = || std::fs::read(self.h.join("transcript.json")).ok().map(|raw| sha_hex(&raw));
        self.offline_edit.then(edited).flatten().unwrap_or_else(|| self.transcript_sha.clone())
    }

    /// What a rejected edit would put back: the last accepted conversation and what followed it. None when no edit
    /// waits for the API's answer.
    pub(crate) fn accepted_items(&self) -> Option<Vec<Value>> {
        let mut items = self.last_good().filter(|_| self.edited_pending)?;
        items.extend(self.edit_tail.iter().cloned());
        Some(items)
    }

    fn last_good(&self) -> Option<Vec<Value>> {
        transcript_items(&std::fs::read(self.state_dir.join("transcript.last_good.json")).ok()?).ok()
    }

    /// Go back to the first `cut` items. `accepted` is the same place in `accepted_items`: what the person took away
    /// must not return with a rejected edit.
    pub(crate) fn rewind_to(&mut self, cut: usize, accepted: Option<usize>) -> std::io::Result<()> {
        let path = self.state_dir.join("transcript.last_good.json");
        let (items, tail, mut old) = (self.items.clone(), self.edit_tail.clone(), None);
        match accepted.zip(self.last_good()) {
            Some((at, mut good)) => {
                self.items.truncate(cut);
                self.edit_tail.truncate(at.saturating_sub(good.len()));
                if at < good.len() {
                    old = std::fs::read(&path).ok();
                    good.truncate(at);
                    util::write_atomic(&path, pyjson::to_string_items_file(&good).as_bytes())?;
                }
            }
            None => self.cut_items(cut),
        }
        self.save_transcript(true).inspect_err(|_| {
            (self.items, self.edit_tail) = (items, tail);
            if let Some(old) = old {
                let _ = util::write_atomic(&path, &old);
            }
        })
    }

    /// Drop the items from `cut` on, also from what a rejected edit would put back.
    fn cut_items(&mut self, cut: usize) {
        for item in self.items.drain(cut.min(self.items.len())..).rev() {
            if self.edit_tail.last() == Some(&item) {
                self.edit_tail.pop();
            }
        }
    }

    /// Whether the failed model call of `turn` can be sent again from the saved conversation.
    pub fn can_resume(&self, turn: i64) -> bool {
        !self.items.is_empty()
            && self.meta.get("status").and_then(Value::as_str) == Some("error")
            && ival(&self.meta, "turn") == turn
    }

    /// Interactive: add the person's message (and any images) and run one turn. Returns (status, summary or reply).
    /// A turn the person stops is tidied here, by `interrupted`, before the Cancelled goes on to the caller.
    pub fn submit(
        &mut self,
        prompt: impl Into<Prompt>,
        images: Vec<Value>,
        clear_cancel: bool,
    ) -> Result<(String, String), TurnError> {
        self.submit_with(prompt, images, clear_cancel, Agent::interrupted)
    }

    /// `submit` with a cleanup of the caller's own for a stopped turn.
    pub fn submit_with(
        &mut self,
        prompt: impl Into<Prompt>,
        images: Vec<Value>,
        clear_cancel: bool,
        on_cancel: impl FnOnce(&mut Agent),
    ) -> Result<(String, String), TurnError> {
        self.submit_guarded(prompt, images, clear_cancel, on_cancel, |_| Ok(()), |_, _| {})
    }

    /// Pair a caller's preparation and cleanup with one accepted turn. The lock protects side files as well
    /// as the transcript, so a busy session cannot record an extra message, image or file checkpoint.
    pub fn submit_guarded<T>(
        &mut self,
        prompt: impl Into<Prompt>,
        images: Vec<Value>,
        clear_cancel: bool,
        on_cancel: impl FnOnce(&mut Agent),
        begin: impl FnOnce(&mut Agent) -> Result<T, TurnError>,
        end: impl FnOnce(T, &mut Agent),
    ) -> Result<(String, String), TurnError> {
        self.submit_recorded(prompt, images, clear_cancel, on_cancel, begin, |guard, agent, _| end(guard, agent))
    }

    /// Record the outcome inside the same session lock as the accepted user message.
    pub(crate) fn submit_recorded<T>(
        &mut self,
        prompt: impl Into<Prompt>,
        images: Vec<Value>,
        clear_cancel: bool,
        on_cancel: impl FnOnce(&mut Agent),
        begin: impl FnOnce(&mut Agent) -> Result<T, TurnError>,
        end: impl FnOnce(T, &mut Agent, &Result<(String, String), TurnError>),
    ) -> Result<(String, String), TurnError> {
        let prompt = prompt.into();
        self.submitted = false;
        self.partial = None;
        let _lock = self.session_lock()?;
        self.sync();
        if clear_cancel {
            self.reset_cancel();
        }
        let mut guard = None;
        let result = if self.shared.is_cancelled() {
            Err(TurnError::Cancelled)
        } else {
            self.load_transcript_if_edited("between turns");
            // Another process may have advanced the session since the button was clicked.
            if prompt.resume.is_some_and(|turn| !self.can_resume(turn)) {
                return Err(TurnError::Io("This failed request is no longer current.".into()));
            }
            guard = Some(begin(self)?);
            self.submitted_turn(prompt, images)
        };
        if matches!(result, Err(TurnError::Cancelled)) {
            on_cancel(self);
        }
        self.partial = None;
        if let Some(guard) = guard {
            end(guard, self, &result);
        }
        result
    }

    fn submitted_turn(&mut self, prompt: Prompt, images: Vec<Value>) -> Result<(String, String), TurnError> {
        self.flush_notes();
        if prompt.resume.is_some() {
            self.submitted = true;
            self.journal("turn_resume", json!({}));
            self.observe("turn_resume", json!({}));
        } else {
            let n_images = images.len();
            self.append_user(&prompt.text, images);
            self.submitted = true;
            self.journal("user", json!({"text": prompt.text, "images": n_images}));
        }
        self.meta.insert("status".into(), json!("running"));
        self.save_transcript(true)?;
        if self.edited_pending {
            self.save_meta();
        }
        let (mut status, summary) = match self.run_turn(prompt.interactive) {
            // A live error alone disappears on reload. The details can hold paths, so only its kind goes in history.
            Err(TurnError::Io(e)) => {
                self.log(&format!("the turn failed: {e}"));
                ("error".into(), "The turn failed unexpectedly (input or output error).".into())
            }
            other => other?,
        };
        if status == "done" {
            status = "replied".into(); // a headless follow-up still replies within a resumable session
        }
        let ok = status == "replied";
        self.meta.insert("status".into(), json!(if ok { "idle".to_string() } else { status.clone() }));
        self.meta.insert("finish_summary".into(), if ok { Value::Null } else { json!(summary) });
        if status == "error" {
            self.journal("turn_end", json!({"status": status, "summary": summary}));
        }
        self.save_meta();
        Ok((status, summary))
    }

    /// The person stopped the turn. Close tool calls left without a result so the transcript stays valid. `submit`
    /// calls this itself, under the session lock; call it only for a turn that did not go through it.
    pub fn interrupted(&mut self) {
        self.finish_interrupt(None);
    }

    /// Keep only the unfinished reply this interface streamed. A completed call already contributed its items.
    pub fn interrupted_with_reply(&mut self) {
        let partial = self.partial.take().and_then(|(at, text)| {
            let text = text.trim();
            if text.is_empty() || at != self.items.len() {
                return None;
            }
            let item = match self.provider.name() {
                providers::RESPONSES => json!({"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":text}]}),
                providers::CHAT | providers::COPILOT => json!({"role":"assistant","content":text}),
                providers::ANTHROPIC => json!({"role":"assistant","content":[{"type":"text","text":text}]}),
                _ => return None,
            };
            self.journal("assistant", json!({"text":text}));
            Some(item)
        });
        self.finish_interrupt(partial);
    }

    fn finish_interrupt(&mut self, partial: Option<Value>) {
        for call_id in self.provider.open_calls(&self.items) {
            let r = self.provider.tool_result(&call_id, "[interrupted by the user before this finished]");
            self.items.push(r);
        }
        self.notes.push("[harness] the user interrupted your previous turn.".into());
        self.journal("interrupt", json!({}));
        self.items.extend(partial);
        self.meta.insert("status".into(), json!("idle"));
        self.reset_cancel();
        let _ = self.save_transcript(true);
        self.save_meta();
    }

    fn context_full(&self) -> String {
        let window = self
            .cfg
            .get("context_window")
            .and_then(Value::as_i64)
            .filter(|w| *w != 0)
            .map(|w| format!(" of {}", thousands(w)))
            .unwrap_or_default();
        format!(
            "the context no longer fits the model's window{window} tokens (last request: {} tokens before this turn)",
            thousands(ival(&self.meta, "last_context_tokens"))
        )
    }

    fn restore_last_good(&mut self) -> bool {
        match util::read_json(&self.state_dir.join("transcript.last_good.json")) {
            Ok(v) => match v.get("items").and_then(Value::as_array) {
                Some(items) => {
                    self.items = items.clone();
                    self.items.append(&mut self.edit_tail);
                    true
                }
                None => false,
            },
            Err(_) => false,
        }
    }

    /// Responses sends the whole history each time. Keep these developer messages in the traced request only,
    /// so a new effort, a summary or a fork cannot inherit stale instructions or deadlines.
    fn call_for_turn(&mut self, persistent: Option<&mut persistent::Turn>) -> Result<Value, CallFail> {
        let Some(turn) = persistent else { return self.call_model() };
        let len = self.items.len();
        self.append_note(persistent::INSTRUCTIONS);
        self.append_note(&turn.budget(chrono::Utc::now()));
        let result = self.call_model();
        self.items.truncate(len);
        result
    }

    /// Call the model and run its tools until the turn ends; returns (status, summary). A turn ends when the model
    /// replies without a tool call (summary = the reply; status "done" headless, "replied" interactive) or a stop
    /// condition is reached.
    pub fn run_turn(&mut self, interactive: bool) -> Result<(String, String), TurnError> {
        // A session can move between an interactive interface and a headless script.
        if self.interactive != interactive {
            self.interactive = interactive;
            self.refresh_tools();
            if self.user_input.is_some() {
                self.load_prompt();
            }
        }
        let native = persistent::native(&self.cfg);
        let mut deadline = if native && !interactive { latest_deadline(&self.items).cloned() } else { None };
        let mut persistent = match persistent::Turn::start(&self.cfg) {
            Ok(turn) => turn,
            Err(message) => return Ok(("error".into(), message)),
        };
        let start_turn = ival(&self.meta, "turn");
        let mut empty_replies = 0;
        let mut progress = if self.cfg.get("progress_updates") == Some(&json!(true)) {
            Some(progress::Reminder::default())
        } else {
            None
        };
        self.rollback = None;
        loop {
            let max_turns =
                self.cfg.get("max_turns").and_then(Value::as_i64).filter(|n| *n != 0).unwrap_or(1_000_000_000);
            if ival(&self.meta, "turn") - start_turn >= max_turns {
                return Ok((
                    "stopped_max_turns".into(),
                    format!("max_turns={} reached", pyjson::dumps(self.cfg.get("max_turns").unwrap_or(&Value::Null))),
                ));
            }
            if let Some(reason) = self.budget_stop() {
                return Ok(("stopped_max_cost".into(), reason));
            }
            self.check_cancel()?;
            self.load_transcript_if_edited("before the call");
            if deadline.is_some() && latest_deadline(&self.items) != deadline.as_ref() {
                return Ok((
                    "error".into(),
                    "The edited transcript changed the Persistent deadline. Restore it to continue.".into(),
                ));
            }
            // Older histories and offline edits may still refer to local files. Freeze them before the first send.
            if imagefiles::capture(&mut self.items, self.provider.name(), &self.h, &self.cfg) {
                self.save_transcript(true)?;
            }
            self.flush_notes();
            let pending = self.shared.take_pending();
            for (text, images) in &pending {
                let message = self.append_user(text, images.clone());
                // A message arrived while the forced summary was running.
                if let Some((items, _)) = &mut self.rollback {
                    items.push(message);
                }
            }
            // Once a message is shown as delivered, a failed request must be resumable even after a restart.
            if !pending.is_empty() {
                self.save_transcript(true)?;
                self.save_meta();
            }
            for (text, images) in pending {
                self.journal("user", json!({"text": text, "queued": true, "images": images.len()}));
                self.observe("delivered", json!({"text": text, "images": images}));
            }
            let turn = ival(&self.meta, "turn") + 1;
            self.meta.insert("turn".into(), json!(turn));
            let compaction_on = compaction::enabled(&self.cfg);
            let req_fp = if compaction_on || self.rollback.is_none() { Some(self.request_fingerprint()) } else { None };
            let mut cached_full = None;
            if self.rollback.is_none() {
                let (_, full) = self.compact_context_with(false, req_fp.as_deref().map(|s| (s, compaction_on)))?;
                cached_full = full;
            }
            if let Some(reason) = self.budget_stop() {
                return Ok(("stopped_max_cost".into(), reason));
            }
            if let Some(p) = progress.as_mut() {
                if let Some(note) = p.note() {
                    self.append_note(note);
                    self.journal("progress_reminder", json!({"count": p.sent}));
                    self.save_transcript(true)?;
                    cached_full = None;
                }
            }
            self.observe("model_call", json!({"turn": turn}));
            let checkpoint = if compaction_on {
                let fp = req_fp.unwrap_or_else(|| self.request_fingerprint());
                Some(match cached_full {
                    Some(prefix) => json!({"count": self.items.len(), "prefix": prefix, "request": fp}),
                    None => compaction::usage_checkpoint(&self.items, fp),
                })
            } else {
                None
            };
            let resp = match self.call_for_turn(persistent.as_mut()) {
                Ok(r) => r,
                Err(CallFail::Cancelled) => return Err(TurnError::Cancelled),
                Err(CallFail::NeedLogin(m)) => return Ok(("error".into(), m)),
                Err(CallFail::Model(exc)) => {
                    static EFFORT: OnceLock<Regex> = OnceLock::new();
                    static IMG: OnceLock<Regex> = OnceLock::new();
                    static REASONING: OnceLock<Regex> = OnceLock::new();
                    static CONTEXT: OnceLock<Regex> = OnceLock::new();
                    static PERSIST: OnceLock<Regex> = OnceLock::new();
                    if native && exc.code.as_deref() == Some("reasoning_deadline_exceeded") {
                        return Ok(("error".into(), DEADLINE_EXPIRED.into()));
                    }
                    if native
                        && matches!(exc.status, 200 | 400 | 422)
                        && regex(&PERSIST, r"(?i)persistent|clock|reasoning_deadline").is_match(&exc.body)
                    {
                        let why = self.failure_text(&exc);
                        return Ok(("error".into(), format!("Persistent reasoning was rejected: {why}")));
                    }
                    // An effort validation error cannot be repaired by rewriting the conversation or dropping thinking.
                    if exc.status == 400 && regex(&EFFORT, r"(?i)\beffort\b|\breasoning_effort\b").is_match(&exc.body) {
                        return Ok(("error".into(), self.failure_text(&exc)));
                    }
                    if exc.overflow() {
                        if self.rollback.is_none() && self.compact_context(true)? {
                            continue;
                        }
                        return Ok(("context_full".into(), self.context_full()));
                    }
                    if exc.status == 413 {
                        return Ok(("error".into(), self.failure_text(&exc)));
                    }
                    // Only a manual edit should revert immediately. A compacted tail may just need the same image,
                    // tool-pair or reasoning repair as an ordinary request, without paying for a new summary.
                    if self.rollback.is_none()
                        && self.edited_pending
                        && exc.rejects_transcript_edit()
                        && self.state_dir.join("transcript.last_good.json").is_file()
                        && self.restore_last_good()
                    {
                        let reason = if exc.status == 400 || exc.status == 422 {
                            format!("HTTP {}", exc.status)
                        } else {
                            "stream validation".into()
                        };
                        let body = util::clip(&exc.body, 1500);
                        self.append_note(&format!(
                            "[harness] the API rejected your edited transcript ({reason}); the \
                            last accepted transcript was restored. Error: {body}"
                        ));
                        self.journal("transcript_revert", json!({"error": body}));
                        self.edited_pending = false;
                        self.save_transcript(true)?;
                        self.save_meta();
                        continue;
                    }
                    if exc.status == 400 && unpaired().is_match(&exc.body) && self.repair_tool_pairs() > 0 {
                        continue;
                    }
                    let image_rejected = ((exc.status == 400 || exc.status == 422)
                        && (regex(&IMG, r"(?i)\b(?:image|vision|multimodal)\b").is_match(&exc.body)
                            || image_input_error(&exc.body)))
                        || (exc.status == 200 && image_input_error(&exc.body));
                    if image_rejected && self.provider.strip_images(&mut self.items) > 0 {
                        // A rejected image part poisons every later request: drop the attachments and keep going.
                        let body = util::clip(&exc.body, 1000);
                        if exc.status == 400 || exc.status == 422 {
                            self.append_note(&format!(
                                "[harness] the API rejected an attached image (HTTP {}), so \
                                every image attached so far was removed from your transcript. Inspect such files with \
                                bash before viewing them. Error: {body}",
                                exc.status
                            ));
                        }
                        self.journal("image_strip", json!({"error": body}));
                        self.save_transcript(true)?;
                        self.save_meta();
                        continue;
                    }
                    if exc.status == 400
                        && regex(&REASONING, r"(?i)reasoning|encrypted|thinking|signature|thought").is_match(&exc.body)
                        && self.provider.strip_reasoning(&mut self.items) > 0
                    {
                        // Encrypted reasoning only verifies for the model that produced it, e.g. after /model.
                        let body = util::clip(&exc.body, 1000);
                        self.append_note(&format!(
                            "[harness] the API rejected earlier reasoning items (HTTP 400), so \
                            they were removed from your transcript. Error: {body}"
                        ));
                        self.journal("reasoning_strip", json!({"error": body}));
                        self.save_transcript(true)?;
                        self.save_meta();
                        continue;
                    }
                    if exc.rejects_transcript_edit() {
                        if let Some((items, pending)) = self.rollback.take() {
                            // Retrying the restored, over-threshold history would pay for the same summary again.
                            self.meta.insert("rejected_compaction".into(), json!(self.summary_key));
                            self.items = items;
                            self.edited_pending = pending;
                            if !pending {
                                self.edit_tail.clear();
                            }
                            self.context_est = Some(self.context_tokens());
                            let body = util::clip(&exc.body, 1500);
                            self.journal("transcript_revert", json!({"reason": "compaction", "error": body}));
                            self.save_transcript(true)?;
                            self.save_meta();
                            let why = self.failure_text(&exc);
                            return Ok((
                                "error".into(),
                                format!(
                                    "The service rejected the compacted conversation. Restored the original and \
                                     stopped to avoid repeated summary charges. {why}"
                                ),
                            ));
                        }
                    }
                    if exc.code.as_deref() == Some(USAGE_LIMIT_CODE) {
                        return Ok((
                            "stopped_usage_limit".into(),
                            format!(
                            "Usage limit reached on your ChatGPT plan (or on Freehand's share of it). Manage usage: \
                                {}", auth::USAGE_URL),
                        ));
                    }
                    if exc.code.as_deref() == Some("context_length_exceeded")
                        || regex(
                            &CONTEXT,
                            concat!(
                                r"(?i)context (length|window)|maximum context|prompt is too long|",
                                r"input token count.*exceeds|",
                                r"exceeded the model's context size",
                            ),
                        )
                        .is_match(&exc.body)
                    {
                        return Ok(("context_full".into(), self.context_full()));
                    }
                    return Ok(("error".into(), self.failure_text(&exc)));
                }
            };
            self.meta.shift_remove("rejected_compaction");
            self.edited_pending = false; // the API accepted what we sent
            self.edit_tail.clear();
            for text in resp["_steered"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                self.shared.consume(text);
                self.journal("user", json!({"text":text,"queued":true,"steered":true}));
                self.observe("delivered", json!({"text":text,"steered":true}));
            }
            self.account(&resp);
            self.rollback = None;
            if let Some(mut cp) = checkpoint {
                cp["tokens"] = json!(ival(&self.meta, "last_context_tokens"));
                self.meta.insert("compaction_usage".into(), cp);
            }
            if let Some(refused) = self.handle_refusal(&resp) {
                self.save_transcript(true)?;
                self.save_meta();
                return Ok(("stopped_refusal".into(), refused));
            }
            if native && resp["incomplete_details"]["reason"] == "reasoning_deadline_exceeded" {
                return Ok(("error".into(), DEADLINE_EXPIRED.into()));
            }
            let keep = native || self.cfg.get("keep_reasoning_items").map(|v| truthy(Some(v))).unwrap_or(true);
            let (new_items, calls, reply) = self.provider.digest(&resp, keep);
            let incomplete = resp.get("status").and_then(Value::as_str) == Some("incomplete");
            // Reasoning or thinking blocks the API dropped, e.g. after edits.
            let transformations = resp.get("input_transformations").filter(|v| truthy(Some(v))).cloned();
            if let Some(entries) = &transformations {
                self.journal("input_transformations", json!({"entries": entries}));
            }
            let removed = transformations.as_ref().and_then(Value::as_array).cloned().unwrap_or_default();
            if native {
                deadline = latest_deadline(&new_items).cloned().or(deadline);
                if deadline.is_none() {
                    return Ok((
                        "error".into(),
                        "No Persistent deadline returned. Check whether this connection supports it.".into(),
                    ));
                }
            }
            if calls.is_empty() && reply.trim().is_empty() && !incomplete {
                // A completed request can still contain no answer. Retry without adding empty assistant turns.
                empty_replies += 1;
                let kept: Vec<Value> = new_items
                    .into_iter()
                    .filter(|it| native || it.get("role").and_then(Value::as_str) == Some("user"))
                    .collect();
                // The retry must honor input removals, but not drop what this response added.
                let added = reasoning_ids(&kept);
                self.items.extend(kept);
                self.provider.prune_transformations(&mut self.items, &removed, &added);
                self.save_transcript(true)?;
                self.save_meta();
                if empty_replies >= 3 {
                    return Ok((
                        "error".into(),
                        "the model returned no assistant text or tool calls in 3 consecutive \
                        responses; no final answer was received"
                            .into(),
                    ));
                }
                self.log(&format!(
                    "model returned no assistant text or tool calls; retrying in {}s ({empty_replies}/2)",
                    fmt_g(RETRY_DELAY_S)
                ));
                self.observe(
                    "retry",
                    json!({"reason": "the model sent an empty reply", "status": null, "wait_s": RETRY_DELAY_S,
                    "attempt": empty_replies, "max_retries": 2, "layer": "empty"}),
                );
                self.sleep(RETRY_DELAY_S)?;
                continue;
            }
            empty_replies = 0;
            if let Some(p) = progress.as_mut() {
                p.observe(&reply);
            }
            let response_start = self.items.len();
            let added = reasoning_ids(&new_items);
            self.items.extend(new_items);
            if incomplete {
                self.notes.push(format!(
                    "[harness] the model response was cut off: {}",
                    pyjson::dumps(resp.get("incomplete_details").unwrap_or(&Value::Null))
                ));
            }
            if !reply.is_empty() {
                self.journal("assistant", json!({"text": reply}));
            }
            let n_calls = calls.len();
            for (k, call) in calls.into_iter().enumerate() {
                let k = k + 1;
                self.check_cancel()?;
                let Call { call_id, name, arguments, invalid } = call;
                let (args, mut result) =
                    match serde_json::from_str::<Value>(if arguments.is_empty() { "{}" } else { &arguments }) {
                        Err(e) => (json!({}), Some(format!("{name}: arguments are not valid JSON ({e})"))),
                        Ok(a) => {
                            let r = invalid.clone().or_else(|| invalid_arguments(&name, &a));
                            (a, r)
                        }
                    };
                let n = ival(&self.meta, "tool_calls") + 1;
                self.meta.insert("tool_calls".into(), json!(n));
                self.journal("tool_call", json!({"tool": name, "args": pyjson::to_string(&args, pyjson::UNICODE)}));
                let output = if name == "bash" && result.is_none() {
                    json!(self.out_path(k).to_string_lossy())
                } else {
                    Value::Null
                };
                if let Some(gate) = self.tools_gate.take_if(|_| name == "bash") {
                    // Polled, so that Stop works while the work is slow.
                    while !gate(Duration::from_millis(50)) {
                        self.check_cancel()?;
                    }
                    self.check_cancel()?;
                }
                let step = match name.as_str() {
                    "bash" => Some(Step::Running),
                    "request_user_input" if args["wait"] == true => Some(Step::Asking),
                    _ => None,
                };
                if let (Some(step), Some(boundary)) = (step, self.boundary.clone()) {
                    boundary(step, self.commands_started);
                    self.check_cancel()?;
                }
                self.observe_with("tool_start", || json!({"name": &name, "args": &args, "output": &output}));
                if result.is_none() {
                    result = Some(if name == "bash" {
                        match self.tool_bash(&args, k) {
                            Ok(r) => r,
                            Err(TurnError::Cancelled) => return Err(TurnError::Cancelled),
                            Err(e) => {
                                // A tool error is the model's to see, not a crash.
                                let r = format!("{name}: the tool call failed ({e})");
                                self.journal("tool_error", json!({"tool": name, "error": util::clip(&r, 3000)}));
                                r
                            }
                        }
                    } else if name == "request_user_input" && self.user_input_enabled() {
                        let ask = self.user_input.clone().expect("an enabled tool is installed");
                        let shared = self.shared.clone();
                        let answer = ask.call(&args, &|| shared.is_cancelled());
                        self.check_cancel()?;
                        match answer {
                            Ok(result) => {
                                self.journal("tool_result", json!({"tool": name, "result": result}));
                                result
                            }
                            Err(e) => {
                                let r = format!("{name}: the tool call failed (ValueError: {e})");
                                self.journal("tool_error", json!({"tool": name, "error": util::clip(&r, 3000)}));
                                r
                            }
                        }
                    } else {
                        format!("unknown tool {name}")
                    });
                }
                let result = result.unwrap_or_default();
                let item = self.provider.tool_result(&call_id, &result);
                self.items.push(item);
                self.observe_with("tool_end", || json!({"name": &name, "args": &args, "result": &result}));
            }
            // The next disposable session imports the new tool output too. Keep this estimate out of billing.
            if n_calls > 0 && self.provider.name() == providers::COPILOT {
                let grown = compaction::estimate_slice(&self.items[response_start.min(self.items.len())..]);
                self.context_est = Some(ival(&self.meta, "last_context_tokens") + grown);
            }
            self.load_transcript_if_edited("mid-turn"); // edited through bash during this turn: keep the edit
            self.provider.prune_transformations(&mut self.items, &removed, &added);
            self.flush_notes(); // so transcript.json is exactly what the next call sends
            if self.cfg.get("status_line").map(|v| truthy(Some(v))).unwrap_or(true) {
                let line = self.status_line();
                self.append_note(&line);
            }
            self.save_transcript(true)?;
            self.save_meta();
            let line = self.status_line();
            let msg = format!("{} | {n_calls} tool calls | {} items", &line[10..], self.items.len());
            self.log(&msg);
            // A reply cut off by the output limit is not the model's decision to stop: it gets another call.
            if n_calls == 0 && !incomplete {
                return Ok((if interactive { "replied" } else { "done" }.into(), reply));
            }
        }
    }
}

/// Python's `f"{x:g}"` for the small waits that appear in logs.
pub fn fmt_g(x: f64) -> String {
    let s = format!("{:.6}", x);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() {
        "0".into()
    } else {
        s.to_string()
    }
}

/// The runtime as a program on its own (container mode): run $FREEHAND_SESSION's task, record a crash.
pub fn container_main() -> i32 {
    let root = PathBuf::from(std::env::var("FREEHAND_SESSION").unwrap_or_else(|_| "/freehand".into()));
    run_session(&root, true)
}

/// Run the session in `root` to its end and record a crash; the exit code of `freehand run`.
pub fn run_session(root: &Path, log_to_stderr: bool) -> i32 {
    let mut agent = match Agent::new(root) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("cannot use {}: {e}", root.display());
            return 2;
        }
    };
    agent.log_to_stderr = log_to_stderr;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| agent.run()));
    let msg = match result {
        Ok(Ok(rc)) => return rc,
        Ok(Err(TurnError::SessionBusy(e))) => {
            // Another process owns the session. Its files are current; this process loaded nothing to save.
            agent.log(&format!("not started: {e}"));
            return 2;
        }
        Ok(Err(TurnError::Cancelled)) => {
            agent.log("stopped: cancelled");
            return 1;
        }
        Ok(Err(TurnError::Io(e))) => e,
        Err(panic) => panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default(),
    };
    agent.log(&format!("crash:\n{msg}"));
    agent.meta.insert("status".into(), json!("error"));
    let n = ival(&agent.meta, "crashes") + 1;
    agent.meta.insert("crashes".into(), json!(n));
    agent.meta.insert("finish_summary".into(), json!("harness process crashed; see .state/last_error.txt"));
    if agent.state_loaded {
        let _ = agent.save_transcript(false);
        agent.save_meta();
    }
    let _ = std::fs::write(agent.state_dir.join("last_error.txt"), msg);
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_is_marked_on_disk_before_the_conversation_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut a = Agent::new(tmp.path()).unwrap();
        a.log_to_stderr = false;
        a.start().unwrap();
        let said = |text: &str| json!({"role": "user", "content": text});
        (a.items, a.edit_tail, a.edited_pending) =
            (vec![said("edited"), said("sent since")], vec![said("sent since")], true);
        // Nothing can take the transcript's place, as if the process ended just before.
        std::fs::create_dir_all(tmp.path().join("transcript.json/x")).unwrap();
        assert!(a.save_transcript(true).is_err());
        let meta = util::read_json(&tmp.path().join(".state/meta.json")).unwrap();
        assert_eq!(meta["transcript_edit_pending"], true);
        assert_eq!(meta["transcript_edit_tail"], json!([said("sent since")]));
    }

    #[test]
    fn error_details() {
        assert_eq!(error_detail(r#"{"error": {"message": "bad key"}}"#), "bad key");
        assert_eq!(error_detail(r#"[{"error": {"message": "google says"}}]"#), "google says");
        assert_eq!(error_detail(r#"{"detail": "nope"}"#), "nope");
        assert_eq!(error_detail("<html><title> 502 Bad Gateway </title></html>"), "502 Bad Gateway");
        assert_eq!(error_detail(""), "no details");
        let wrapped = concat!(
            r#"{"error": {"message": "litellm.APIError: {\"error\": {\"message\": "#,
            r#"\"You have exceeded your monthly quota\"}} model group failed"}}"#
        );
        assert_eq!(error_detail(wrapped), "You have exceeded your monthly quota");
    }

    #[test]
    fn arguments_are_checked() {
        assert!(invalid_arguments("bash", &json!([])).is_some());
        assert!(invalid_arguments("bash", &json!({"command": 1})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "x"})).is_some());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": "30"})).is_none());
        assert!(invalid_arguments("bash", &json!({"command": "ls", "timeout_s": 3.5})).is_none());
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let t = truncate_middle("abcdefghij", 4, Some("/o.txt"));
        assert_eq!(t, "ab\n…[6 chars truncated; full output: /o.txt]…\nij");
        assert_eq!(truncate_middle("abc", 4, None), "abc");
    }

    #[test]
    fn number_formats() {
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(12), "12");
        assert_eq!(fmt_g(0.2), "0.2");
        assert_eq!(fmt_g(5.0), "5");
    }

    #[test]
    fn a_422_reverts_an_edit_only_when_it_names_a_message() {
        // The cases of Python's test_422_recovery_is_bounded_and_unrelated_errors_do_not_revert, and the error of
        // test_422_missing_tool_call_id_restores_last_accepted_transcript (upstream 7011bcc).
        let missing_url = "Failed to deserialize the JSON body into the target type: messages[1].content: missing \
            field `url`";
        let missing_id = "Failed to deserialize the JSON body into the target type: messages[121]: missing field \
            `tool_call_id` at line 1 column 153954";
        for (message, reverts) in [
            ("tools[0]: missing field `name`", false),
            ("reasoning_effort: invalid value", false),
            ("messages[1].content: exceeds the service size limit", false),
            ("messages[1]: unknown variant `input_text`, expected one of `text`, `image_url`, `file`", true),
            (missing_url, true),
            (missing_id, true),
        ] {
            let body = json!({"error": {"message": message}}).to_string();
            assert_eq!(ModelError::new(422, &body).rejects_transcript_edit(), reverts, "{message}");
        }
    }

    #[test]
    fn edits_rejected_by_the_api() {
        assert!(ModelError::new(400, "x").rejects_transcript_edit());
        let m = ModelError::new(422, r#"{"detail": "messages[3].content: missing field `text`"}"#);
        assert!(m.rejects_transcript_edit());
        assert!(!ModelError::new(422, r#"{"detail": "tools[0]: missing field"}"#).rejects_transcript_edit());
        // Upstream #239: the message itself is named, not its content
        for (message, rejected) in [
            ("messages[121]: missing field `tool_call_id` at line 1 column 153954", true),
            ("messages[1]: unknown variant `input_text`, expected one of `text`, `image_url`, `file`", true),
            ("input.3: invalid type", true),
            ("reasoning_effort: invalid value", false),
            ("messages[1].content: exceeds the service size limit", false),
            ("messages[1].name: unknown field", false),
            ("missing field `url`", false),
        ] {
            let m = ModelError::new(422, json!({"error": {"message": message}}).to_string());
            assert_eq!(m.rejects_transcript_edit(), rejected, "{message}");
        }
        let s = ModelError::new(
            200,
            r#"{"error": {"code": "invalid_request_error", "message": "No tool output found for function call c1"}}"#,
        );
        assert!(s.rejects_transcript_edit());
    }

    #[test]
    fn local_refusals() {
        assert!(refused_here(&NetError::Refused("x".into()), "http://127.0.0.1:4000/v1"));
        assert!(refused_here(&NetError::Refused("x".into()), "http://[::1]:4000/v1"));
        assert!(!refused_here(&NetError::Refused("x".into()), "https://api.openai.com/v1"));
        assert!(!refused_here(&NetError::Timeout("x".into()), "http://localhost"));
    }

    #[test]
    fn tool_spec_shape() {
        let t = &tool_specs("root", true)[0];
        assert_eq!(t["parameters"]["required"], json!(["command", "description"]));
        let keys: Vec<&String> = t["parameters"]["properties"].as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["command", "timeout_s", "description"]);
        assert!(t["description"].as_str().unwrap().contains("as root in the workdir"));
        let headless = &tool_specs("root", false)[0]["parameters"];
        assert_eq!(headless["required"], json!(["command"]));
        assert!(headless["properties"].get("description").is_none());
    }
}
