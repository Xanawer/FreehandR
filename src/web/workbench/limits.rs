//! Fetch actual plan windows from the local Codex app server. A missing window must never be
//! interpreted as unused quota. No account response or raw process output goes into the cache.
use super::*;
use crate::{json_process::Process, process};
use std::{
    os::unix::fs::PermissionsExt,
    process::Command,
    sync::{atomic::AtomicBool, Mutex},
    time::{Duration, Instant},
};

const INSTALL: &str = "npm install -g @openai/codex";
const LOGIN: &str = "codex login";
const TIMEOUT: Duration = Duration::from_secs(15);

fn find(program: &str) -> Option<PathBuf> {
    if let Some(p) = util::which(program) {
        return Some(p);
    }
    let mut places = vec![];
    if let Some(node) = util::which("node").and_then(|p| p.canonicalize().ok()) {
        places.push(node.with_file_name(program));
    }
    if program == "codex" {
        places.push(util::home_dir().join(".local/bin/codex"));
        places.extend(["/opt/homebrew/bin/codex".into(), "/usr/local/bin/codex".into()]);
    }
    places.into_iter().find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

fn rpc(cmd: &mut Command) -> std::result::Result<Value, String> {
    let mut child = Process::start(cmd, true, None)?;
    let cancel = AtomicBool::new(false);
    let end = Instant::now() + TIMEOUT;
    for message in [
        json!({"id":0,"method":"initialize","params":{"clientInfo":{
            "name":"freehand","title":"Freehand","version":VERSION}}}),
        json!({"method":"initialized"}),
        json!({"id":1,"method":"account/read","params":{"refreshToken":true}}),
        json!({"id":2,"method":"account/rateLimits/read"}),
    ] {
        child.send(&message, end, TIMEOUT, &cancel)?;
        if let Some(id) = message.get("id") {
            loop {
                let answer = child.receive(end, TIMEOUT, &cancel)?;
                if &answer["id"] == id {
                    if *id == 2 {
                        return Ok(answer);
                    }
                    break;
                }
            }
        }
    }
    unreachable!()
}

fn snapshot(reply: &Value) -> Value {
    if let Some(err) = reply.get("error") {
        let msg = s(err, "message").to_lowercase();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"].iter().any(|part| msg.contains(part));
        let (state, detail) = if signed_out {
            ("signed_out", "Sign in to the Codex CLI to read plan limits.")
        } else {
            ("error", "Codex could not read this account's limits.")
        };
        return json!({"state":state,"login":LOGIN,"detail":detail});
    }
    let r = &reply["result"];
    let mut data = &r["rateLimitsByLimitId"]["codex"];
    if data.as_object().is_none_or(Obj::is_empty) {
        data = &r["rateLimits"];
    }
    let mut windows = vec![];
    for id in ["primary", "secondary"] {
        let w = &data[id];
        if let Some(percent) = w["usedPercent"].as_f64() {
            let positive = |k: &str| w[k].as_f64().filter(|v| *v > 0.);
            windows.push(json!({"id":id,"used_percent":percent.clamp(0.,100.),
                "minutes":positive("windowDurationMins").map(|v| v as i64),"resets_at":positive("resetsAt")}));
        }
    }
    if windows.is_empty() {
        json!({"state":"error","detail":"Codex returned no limits for this account."})
    } else {
        json!({"state":"ok","plan":s(data,"planType"),"windows":windows})
    }
}

fn read() -> Value {
    let Some(codex) = find("codex") else {
        return json!({"state":"missing","install":INSTALL,"login":LOGIN,"can_install":find("npm").is_some()});
    };
    match rpc(Command::new(codex).arg("app-server")) {
        Ok(reply) => snapshot(&reply),
        Err(e) => json!({"state":"error","detail":util::clip(&e,200)}),
    }
}

fn install() -> Value {
    let Some(npm) = find("npm") else {
        return json!({"ok":false,"detail":"npm was not found. Install Node.js first, then try again."});
    };
    let cmd = &mut Command::new(npm);
    cmd.args(INSTALL.split_whitespace().skip(1));
    match process::capture(cmd, &[], Duration::from_secs(300), 4096) {
        Ok(out) if out.status.success() && find("codex").is_some() => json!({"ok":true,"detail":""}),
        Ok(_) => json!({"ok":false,"detail":"Could not install the Codex CLI. Check npm and try again."}),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            json!({"ok":false,"detail":"The installation did not finish in time."})
        }
        Err(e) => json!({"ok":false,"detail":util::clip(&e.to_string(),300)}),
    }
}

#[derive(Default)]
pub(in crate::web) struct Cache {
    slot: Mutex<Option<(Instant, Value)>>,
    fetch_lock: Mutex<()>,
}

impl Cache {
    pub(super) fn list(&self, fresh: bool) -> Value {
        if !auth::Store::default().has_login() {
            return json!({"items":[]});
        }
        self.cached(fresh, read)
    }

    fn cached(&self, fresh: bool, get: impl FnOnce() -> Value) -> Value {
        if !fresh {
            if let Some((when, last)) = self.slot.lock().unwrap().as_ref() {
                if when.elapsed() < Duration::from_secs(60) {
                    return last.clone();
                }
            }
        }
        let _inflight = self.fetch_lock.lock().unwrap();
        if !fresh {
            if let Some((when, last)) = self.slot.lock().unwrap().as_ref() {
                if when.elapsed() < Duration::from_secs(60) {
                    return last.clone();
                }
            }
        }
        let fetched = get();
        let mut item = json!({"id":"chatgpt","name":"ChatGPT","source":"Codex CLI","manage":auth::USAGE_URL,
            "service":"ChatGPT plan","checked":util::now()});
        item.as_object_mut().unwrap().extend(fetched.as_object().unwrap().clone());
        let result = json!({"items":[item]});
        *self.slot.lock().unwrap() = Some((Instant::now(), result.clone()));
        result
    }
    pub(super) fn install(&self, d: &Value) -> Result<Value> {
        advanced::require(d["confirm"] == true, "Confirm the installation first.")?;
        if d["service"] != "chatgpt" {
            return Ok(json!({"ok":false,"detail":"Nothing to install for this service."}));
        }
        let result = install();
        self.slot.lock().unwrap().take();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_server_ignores_notifications_and_uses_the_codex_snapshot_when_available() {
        let script = r#"
        read -r init && echo '{"method":"noise"}' && echo '{"id":0,"result":{}}'
        read -r ready && read -r account && echo '{"id":1,"result":{}}'
        read -r limits
        case "$init$ready$account$limits" in
        *initialize*initialized*account/read*refreshToken*account/rateLimits/read*) ;;
        *) exit 1 ;;
        esac
        echo '{"id":2,"result":{"rateLimits":{},"rateLimitsByLimitId":{"codex":{"planType":"plus",
        "primary":{"usedPercent":4,"resetsAt":123,"windowDurationMins":300},"secondary":{"usedPercent":110}}}}}' |
        tr -d '\n'
        echo
        "#;
        let reply = rpc(Command::new("sh").args(["-c", script])).unwrap();
        let got = snapshot(&reply);
        assert_eq!(got["plan"], "plus");
        assert_eq!(
            got["windows"],
            json!([
            {"id":"primary","minutes":300,"used_percent":4.0,"resets_at":123.0},
            {"id":"secondary","minutes":null,"used_percent":100.0,"resets_at":null}])
        );
    }

    #[test]
    fn the_page_uses_a_cached_snapshot_until_an_explicit_refresh() {
        let cache = Cache::default();
        let one = cache.cached(false, || json!({"state":"missing"}));
        assert_eq!(one["items"][0]["service"], "ChatGPT plan");
        assert_eq!(cache.cached(false, || panic!("should not fetch again")), one);
        let next = cache.cached(true, || json!({"state":"signed_out"}));
        assert_eq!(next["items"][0]["state"], "signed_out");
        assert_eq!(cache.cached(false, || unreachable!()), next);
    }

    #[test]
    fn no_fabricated_quota_on_errors_and_no_raw_account_messages() {
        let err = snapshot(&json!({"error":{"message":"401 unauthorized internal-body"}}));
        assert_eq!(err["state"], "signed_out");
        assert!(!err.to_string().contains("internal-body"));
        assert_eq!(snapshot(&json!({"result":{}}))["state"], "error");
        let single = snapshot(&json!({"result":{"rateLimits":{"primary":{"usedPercent":-4}}}}));
        assert_eq!(single["windows"][0]["used_percent"], 0.0);
    }
}
