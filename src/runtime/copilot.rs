//! Transport to the optional, official Copilot SDK. Freehand owns the editable transcript and Bash
//! loop. The SDK gets one inference turn in a disposable session and owns its own credential store.
use super::{
    auth,
    providers::{chat::Chat, Call, CallError, Hooks, Provider, Request, COPILOT},
};
use crate::{
    json_process::Process,
    process, pyjson,
    util::{self, s, truthy, Obj},
};
use serde_json::{json, Value};
use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const ADAPTER: &str = include_str!("../../assets/copilot_bridge.py");
pub const INSTALL: &str = "Copilot needs Python 3.11+ and microsoft-copilot-sdk==2.0.6. See docs/copilot.md.";
const INVALID: &str = "The Copilot adapter sent an invalid response.";
const IDLE: Duration = Duration::from_secs(60);
const PYTHON: &str = "FREEHAND_COPILOT_PYTHON";
const START: &str = "Could not start the Copilot SDK adapter.";
const BASE: &str = "https://api.githubcopilot.com";
const SIGN_IN: &str = "Not signed in with GitHub Copilot. Run `freehand login copilot`.";

pub fn storage() -> PathBuf {
    auth::home().join("copilot-sdk")
}

pub fn storage_notice() -> String {
    format!(
        "Freehand runs the official Copilot runtime with its system keychain turned off, so your GitHub sign-in \
             is kept in a file under {} instead of the keychain.",
        storage().display()
    )
}

pub fn available() -> bool {
    if env::var_os(PYTHON).is_some_and(|s| !s.is_empty()) {
        return true;
    }
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(|| {
        let check = "import sys,importlib.metadata as m\n\
                     sys.exit(0 if sys.version_info >= (3,11) and m.version('microsoft-copilot-sdk')=='2.0.6' else 1)";
        process::capture(Command::new("python3").args(["-I", "-c", check]), &[], Duration::from_secs(5), 256)
            .is_ok_and(|out| out.status.success())
    })
}

fn status_path() -> PathBuf {
    auth::home().join("copilot-status.json")
}

pub fn cached_status() -> Value {
    type StatusCache = Option<(PathBuf, Option<util::FileStamp>, Value)>;
    static CACHE: OnceLock<Mutex<StatusCache>> = OnceLock::new();
    let path = status_path();
    let stamp = util::FileStamp::path(&path);
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(st) = stamp {
        if let Ok(guard) = cache.lock() {
            if let Some((cp, Some(cs), val)) = guard.as_ref() {
                if *cp == path && *cs == st {
                    return val.clone();
                }
            }
        }
    }
    let val = util::read_json(&path).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((path, stamp, val.clone()));
    }
    val
}

fn remember(status: &Value) -> Result<(), String> {
    let meta = json!({"authenticated":status["authenticated"]==true,"login":s(status,"login")});
    util::write_atomic(&status_path(), pyjson::dumps(&meta).as_bytes())
        .map_err(|_| "Could not save Copilot display metadata.".to_string())
}

fn configured() -> bool {
    cached_status()["authenticated"] == true
        || ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"]
            .iter()
            .any(|k| env::var_os(k).is_some_and(|v| !v.is_empty()))
}
pub fn ready() -> bool {
    configured() && available()
}
pub fn problem() -> Option<String> {
    if !available() {
        Some(INSTALL.into())
    } else if !configured() {
        Some(SIGN_IN.into())
    } else {
        None
    }
}

fn failure(status: u16, body: impl Into<String>) -> CallError {
    CallError::Http { status, body: body.into(), retry_after: None }
}

fn describe(e: CallError) -> String {
    match e {
        CallError::Http { body, .. } => body,
        CallError::Cancelled => "Cancelled.".into(),
        _ => INVALID.into(),
    }
}

/// The status file is atomically replaced by sign-in or logout in any Freehand process.
fn identity() -> Option<(u64, i64, i64)> {
    fs::metadata(status_path()).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec()))
}

struct Adapter {
    child: Process,
    identity: Option<(u64, i64, i64)>,
    expires: Instant,
}

impl Adapter {
    fn start() -> Result<Self, CallError> {
        if !available() {
            return Err(failure(400, INSTALL));
        }
        let python = env::var_os(PYTHON).filter(|s| !s.is_empty()).unwrap_or_else(|| "python3".into());
        // -I keeps imports out of the project directory and ignores PYTHONPATH. No credentials are
        // passed as arguments or copied into an SDK request by Freehand.
        let mut cmd = Command::new(python);
        cmd.args(["-I", "-u", "-c", ADAPTER]).env("FREEHAND_HOME", auth::home());
        for (key, _) in env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"COPILOT_PROVIDER")
                || key == "GITHUB_COPILOT_API_TOKEN"
                || key == "COPILOT_API_URL"
            {
                cmd.env_remove(key);
            }
        }
        let identity = identity();
        let child = Process::strict(&mut cmd).map_err(|_| failure(400, format!("{START} {INSTALL}")))?;
        Ok(Self { child, identity, expires: Instant::now() + IDLE })
    }

    fn request(
        &mut self,
        operation: &str,
        body: Obj,
        timeout: Duration,
        cancel: &AtomicBool,
        mut notify: impl FnMut(&Value) -> Result<(), CallError>,
    ) -> Result<Value, CallError> {
        let mut request = Obj::with_capacity(body.len() + 1);
        request.insert("operation".into(), json!(operation));
        request.extend(body);
        let request = Value::Object(request);
        let mut end = Instant::now() + timeout;
        let stopped = |end: Instant| {
            if cancel.load(Ordering::Relaxed) {
                CallError::Cancelled
            } else if Instant::now() >= end {
                failure(408, "Copilot timed out; retry or check your connection.")
            } else {
                failure(400, format!("The Copilot adapter stopped. Check its installation. {INSTALL}"))
            }
        };
        self.child.send(&request, end, timeout, cancel).map_err(|_| stopped(end))?;
        loop {
            let msg = self.child.receive(end, timeout, cancel).map_err(|_| stopped(end))?;
            if !msg.is_object() {
                return Err(failure(400, INVALID));
            }
            if let Some(error) = msg.get("error") {
                let status = msg["status"].as_u64().filter(|n| (400..=599).contains(n)).unwrap_or(400) as u16;
                return Err(failure(status, util::clean(error.as_str().unwrap_or(INVALID))));
            }
            if let Some(result) = msg.get("result") {
                if !result.is_object() {
                    return Err(failure(400, INVALID));
                }
                return Ok(result.clone());
            }
            if operation == "call" {
                end = Instant::now() + timeout;
            }
            notify(&msg)?;
        }
    }
}

pub fn login(cancel: &AtomicBool, mut notify: impl FnMut(&str, &str)) -> Result<String, String> {
    // Interfaces call this only after the person consents to SDK file storage.
    let mut data = Obj::new();
    data.insert("allow_plaintext".into(), json!(true));
    let result = Adapter::start()
        .map_err(describe)?
        .request("login", data, Duration::from_secs(600), cancel, |msg| {
            if let Some(v) = msg.get("login") {
                let (url, code) = (s(v, "url"), s(v, "code"));
                if url.trim_end_matches('/') != "https://github.com/login/device"
                    || code.is_empty()
                    || code.len() > 128
                    || code.chars().any(char::is_control)
                {
                    return Err(failure(400, INVALID));
                }
                notify(url, code);
            }
            Ok(())
        })
        .map_err(describe)?;
    remember(&result)?;
    if result["authenticated"] != true {
        return Err("GitHub Copilot sign-in was not completed.".into());
    }
    let name = s(&result, "login");
    Ok(if name.is_empty() { "your GitHub account".into() } else { util::clean(name) })
}

fn invoke(operation: &str) -> Result<Value, String> {
    Adapter::start()
        .map_err(describe)?
        .request(operation, Obj::new(), Duration::from_secs(300), &AtomicBool::new(false), |_| Ok(()))
        .map_err(describe)
}

pub fn logout() -> Result<bool, String> {
    let result = invoke("logout")?;
    remember(&result)?;
    Ok(result["authenticated"] == true)
}

pub fn models() -> Result<Vec<(String, String, Option<i64>)>, String> {
    let result = invoke("models")?;
    let entries = result["models"].as_array().ok_or(INVALID)?;
    remember(&result["status"])?;
    Ok(entries
        .iter()
        .filter_map(|model| {
            let id = s(model, "slug");
            (!id.is_empty()).then(|| (util::clean(id), util::clean(s(model, "name")), None))
        })
        .collect())
}

#[derive(Default)]
pub(super) struct Copilot {
    live: Arc<Mutex<Option<Adapter>>>,
    /// The context window taken from a measurement, unlike one the config names.
    applied: Mutex<Option<i64>>,
}

impl Copilot {
    // A weak reference lets closing a session release its runtime immediately. Reusing it resets
    // the deadline without creating another idle thread per model call.
    fn reap_when_idle(&self, mut delay: Duration) {
        let slot = Arc::downgrade(&self.live);
        std::thread::spawn(move || loop {
            std::thread::sleep(delay);
            let Some(live) = slot.upgrade() else { return };
            let mut guard = live.lock().unwrap();
            let Some(adapter) = guard.as_ref() else { return };
            let Some(wait) = adapter.expires.checked_duration_since(Instant::now()) else {
                guard.take();
                return;
            };
            delay = wait;
        });
    }
}

impl Provider for Copilot {
    fn name(&self) -> &'static str {
        COPILOT
    }
    fn api_base(&self) -> &'static str {
        BASE
    }
    fn api_key_env(&self) -> &'static str {
        "COPILOT_GITHUB_TOKEN"
    }
    fn image_part(&self) -> &'static str {
        Chat.image_part()
    }
    fn user(&self, parts: &[Value]) -> Value {
        Chat.user(parts)
    }
    fn note(&self, text: &str) -> Value {
        Chat.note(text)
    }
    fn tool_result(&self, id: &str, output: &str) -> Value {
        Chat.tool_result(id, output)
    }
    fn digest(&self, resp: &Value, keep: bool) -> (Vec<Value>, Vec<Call>, String) {
        Chat.digest(resp, keep)
    }
    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        Chat.open_calls(items)
    }
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        Chat.pair_calls(items, text)
    }
    fn strip_images(&self, items: &mut [Value]) -> usize {
        Chat.strip_images(items)
    }
    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        Chat.strip_reasoning(items)
    }

    /// The service's own limit for the model, within a smaller window the config sets.
    fn window(&self, cfg: &Obj, meta: &Obj) -> Option<i64> {
        let sample = meta.get("copilot_window").filter(|s| s.get("model") == cfg.get("model"))?;
        let limit = sample["limit"].as_i64().filter(|n| *n > 0)?;
        let set = cfg.get("context_window").and_then(Value::as_i64).filter(|n| *n > 0);
        // The window a measurement filled in must not stay a ceiling once the service allows more.
        let set = set.filter(|n| Some(*n) != *self.applied.lock().unwrap());
        let window = set.map_or(limit, |n| n.min(limit));
        *self.applied.lock().unwrap() = set.is_none().then_some(window);
        Some(window)
    }

    fn send(&self, req: &mut Request, _: Option<&str>, _: &str, hooks: &mut dyn Hooks) -> Result<Value, CallError> {
        let cfg = req.cfg;
        let base = cfg.get("api_base").and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or(BASE);
        if base.trim_end_matches('/') != BASE
            || truthy(cfg.get("gateway"))
            || cfg.get("auth").is_some_and(|v| !v.is_null() && v != "auto")
            || truthy(cfg.get("request_extra"))
            || truthy(cfg.get("max_output_tokens"))
        {
            return Err(failure(
                400,
                "Copilot uses the official SDK sign-in; custom endpoints, authentication modes, \
                request_extra and max_output_tokens are not supported.",
            ));
        }
        let Value::Object(body) = json!({"model":cfg.get("model"),"prompt":req.prompt,"items":req.items,
            "tools":req.tools,"effort":cfg.get("reasoning_effort")})
        else {
            unreachable!()
        };
        hooks.sending(&body, "items", &[]);
        let cancel = hooks.cancel_flag();
        let mut live = self.live.lock().unwrap();
        let first = live.is_none();
        let reuse =
            live.as_mut().is_some_and(|a| a.identity == identity() && a.expires > Instant::now() && a.child.alive());
        let mut adapter = if reuse {
            live.take().unwrap()
        } else {
            live.take();
            Adapter::start()?
        };
        let result = adapter.request("call", body, hooks.idle_timeout(), &cancel, |msg| {
            let event = s(msg, "event");
            if !event.is_empty() {
                hooks.started();
                hooks.on_stream(event, &msg["data"])?;
            }
            Ok(())
        })?;
        if !result["output"].is_object() || !matches!(s(&result, "status"), "completed" | "incomplete") {
            return Err(failure(400, INVALID));
        }
        adapter.expires = Instant::now() + IDLE;
        *live = Some(adapter);
        if first {
            self.reap_when_idle(IDLE);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn silent() -> Adapter {
        let child = Process::strict(Command::new("sleep").arg("30")).unwrap();
        Adapter { child, identity: None, expires: Instant::now() + IDLE }
    }

    #[test]
    fn a_large_blocked_request_times_out_and_can_be_cancelled() {
        let input = json!({"items":["x".repeat(2_000_000)]});
        for interrupt in [false, true] {
            let mut helper = silent();
            let cancel = Arc::new(AtomicBool::new(false));
            if interrupt {
                let flag = cancel.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(40));
                    flag.store(true, Ordering::Release);
                });
            }
            let timeout = if interrupt { Duration::from_secs(6) } else { Duration::from_millis(100) };
            let start = Instant::now();
            let outcome = helper.request("call", input.as_object().unwrap().clone(), timeout, &cancel, |_| Ok(()));
            if interrupt {
                assert!(matches!(outcome, Err(CallError::Cancelled)));
            } else {
                assert!(matches!(outcome, Err(CallError::Http { status: 408, .. })));
            }
            assert!(start.elapsed() < Duration::from_secs(4));
        }
    }

    #[test]
    fn an_idle_session_releases_the_sdk_process() {
        let provider = Copilot::default();
        let mut helper = silent();
        let delay = Duration::from_millis(30);
        helper.expires = Instant::now() + delay;
        *provider.live.lock().unwrap() = Some(helper);
        provider.reap_when_idle(delay);
        let end = Instant::now() + Duration::from_secs(4);
        while provider.live.lock().unwrap().is_some() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
