//! An explicit, live check. The complete conversation, trace and Bash working directory are temporary.
use super::*;
use crate::util::Obj;
use providers::{Answer, CallError, OneShot, Sse};
use std::fs;

const CHECK_MODEL: &str = "gpt-6.1-sol";
const TASK: &str = "This is a connectivity check of the Freehand harness. Call the bash tool with command \
'echo freehand-check && cat check_token.txt' right now, then reply with its output.";

#[derive(clap::Args, Debug)]
pub struct Options {
    /// service preset, e.g. gemini or deepseek
    #[arg(value_parser = clap::builder::PossibleValuesParser::new(keyed_services().map(|(s, _)| s.name)))]
    service: Option<String>,
    #[arg(long, value_parser = super::provider_choices())]
    provider: Option<String>,
    #[arg(long)]
    api_base: Option<String>,
    #[arg(long)]
    api_key_env: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long, default_value="low", value_parser = ["low","medium","high"])]
    effort: String,
}

fn reasoning_round_trip(token: &str, model: &str, base: &str) -> Result<(bool, String), CallError> {
    let mut hooks = OneShot { cancel: Arc::default(), idle: Duration::from_secs(300) };
    let mut call = |items: &[Value]| -> Result<Value, CallError> {
        let body = json!({"model":model,"instructions":"You are a careful assistant.","store":false,"stream":true,
            "reasoning":{"effort":"high"},"include":["reasoning.encrypted_content"],"input":items});
        let headers =
            [("Content-Type".into(), "application/json".into()), ("Authorization".into(), format!("Bearer {token}"))];
        let url = format!("{}/responses", base.trim_end_matches('/'));
        match providers::post(&mut hooks, &url, &headers, body.as_object().unwrap())? {
            Answer::Stream(mut reply) => providers::responses::read_stream(&mut Sse::new(&mut reply), &mut hooks),
            Answer::Json(value) => Ok(value),
        }
    };
    let user = |text: &str| json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]});
    let mut items = vec![user(
        "A train leaves at 09:47 and arrives at 14:12; a second leg takes 2h55m after a \
        38-minute wait. At what time does the trip end? Answer with the time only.",
    )];
    let first = call(&items)?;
    let output = first["output"].as_array().map(Vec::as_slice).unwrap_or_default();
    for item in output {
        if item["type"] == "reasoning" && util::truthy(item.get("encrypted_content")) {
            let mut kept = Obj::new();
            for k in ["type", "id", "summary", "encrypted_content"] {
                if let Some(v) = item.get(k) {
                    kept.insert(k.into(), v.clone());
                }
            }
            items.push(Value::Object(kept));
        }
    }
    let count = items.len() - 1;
    if count == 0 {
        return Ok((false, "no encrypted reasoning item was returned".into()));
    }
    for item in output.iter().filter(|i| i["type"] == "message") {
        items.push(json!({"type":"message","role":"assistant","content":item["content"]}));
    }
    items.push(user("Add 1 hour 5 minutes to that. Time only."));
    let second = call(&items)?;
    Ok((second["status"] == "completed", format!("{count} item(s) returned and accepted on the next request")))
}

fn tool_succeeded(items: &[Value], provider: &str) -> bool {
    let has = |v: &Value| v.as_str().is_some_and(|s| s.contains("freehand-check"));
    items.iter().any(|item| match provider {
        RESPONSES => item["type"] == "function_call_output" && has(&item["output"]),
        ANTHROPIC => {
            item["role"] == "user"
                && item["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result" && has(&b["content"])))
        }
        _ => item["role"] == "tool" && has(&item["content"]),
    })
}

#[derive(Clone, Default)]
struct Counts {
    events: usize,
    completed: usize,
    items: usize,
}

fn exercise(mut cfg: Obj) -> std::io::Result<(bool, Obj, Vec<Value>, Counts)> {
    let tmp = tempfile::Builder::new().prefix("freehand-check-").tempdir()?;
    let dir = tmp.path().join("session");
    let work = tmp.path().join("work");
    fs::create_dir(&dir)?;
    fs::create_dir(&work)?;
    fs::write(work.join("check_token.txt"), "ok\n")?;
    fs::write(dir.join("prompt.md"), session::PROMPT)?;
    let context = session::context_block(&work, 40000, false);
    fs::write(dir.join("task.md"), format!("{context}{TASK}\n"))?;
    cfg.insert("workdir".into(), json!(work));
    util::write_json_ascii(&dir.join("config.json"), &Value::Object(cfg))?;
    let mut agent = Agent::new(&dir)?;
    agent.log_to_stderr = false;
    let counts = Arc::new(Mutex::new(Counts::default()));
    let write = counts.clone();
    agent.observer = Some(Box::new(move |kind, d| {
        if kind == "stream" {
            let mut c = write.lock().unwrap();
            c.events += 1;
            c.completed += usize::from(d["event"] == "response.completed");
            c.items += usize::from(d["event"] == "response.output_item.done");
        }
    }));
    watch_interrupts(&agent.shared);
    let ran = matches!(agent.run(), Ok(0));
    let counts = counts.lock().unwrap().clone();
    Ok((ran, agent.meta, agent.items, counts))
}

fn signed(cfg: &Obj) -> bool {
    cfg.get("auth").and_then(Value::as_str).and_then(Method::external).is_some()
}

pub(super) fn run(opts: Options, mut overrides: Obj) -> i32 {
    for (k, v) in [
        ("model", opts.model),
        ("provider", opts.provider),
        ("api_base", opts.api_base),
        ("api_key_env", opts.api_key_env),
    ] {
        if let Some(given) = v.filter(|v| !v.is_empty()) {
            overrides.insert(k.into(), json!(given));
        }
    }
    let requested = overrides.get("model").and_then(Value::as_str).map(str::to_owned);
    let mut settings = session::load_settings();
    if let Some(svc) = opts.service.as_deref().and_then(session::service) {
        let mut own = session::reaches_another(&settings, svc);
        // a service set up with a cloud account or a key command has no key to look for
        if !["provider", "api_base", "api_key_env"].iter().any(|k| overrides.contains_key(*k)) {
            let saved = session::one_off_settings(svc, &settings).unwrap_or_default();
            if signed(&saved) {
                own = true;
                for (k, v) in saved {
                    overrides.entry(k).or_insert(v);
                }
            }
        }
        if own {
            for key in session::connection_settings() {
                settings.remove(key);
            }
            settings.remove("active_connection");
        }
        overrides.entry("provider").or_insert(json!(svc.provider));
        let key = svc.api_key_env.filter(|_| !signed(&overrides));
        for (k, v) in [("api_key_env", key), ("model", svc.model)] {
            if let Some(val) = v {
                overrides.entry(k).or_insert(json!(val));
            }
        }
        match session::service_settings(svc.name, &[], None) {
            Ok(settings) => {
                if let Some(base) = settings.get("api_base") {
                    overrides.entry("api_base").or_insert(base.clone());
                }
            }
            Err(e) if !overrides.contains_key("api_base") => {
                eprintln!("{e} Pass --api-base with the service's address.");
                return 2;
            }
            _ => {}
        }
    }
    let mut cfg =
        session::config_from_settings(&std::env::current_dir().unwrap_or_default(), false, &overrides, &settings);
    let get = |key: &str| cfg.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let (name, base) = (get("provider"), get("api_base"));
    let store = auth::Store::default();
    let plan = matches!(get("auth").as_str(), "auto" | "chatgpt")
        && name == RESPONSES
        && base.trim_end_matches('/') == providers::defaults(RESPONSES).0.trim_end_matches('/')
        && !overrides.contains_key("api_key_env")
        && store.active().is_some_and(|a| util::truthy(a.get("refresh_token")));
    let mut ok = true;
    let mut report = |passed: bool, detail: &str| {
        ok &= passed;
        println!("  {} {}", if passed { "✓" } else { "✗" }, util::clean(detail));
    };
    let model = if plan {
        println!("Freehand {RUST_VERSION} check: Sign in with ChatGPT\n  {}", plan_line());
        println!("  This sends a few small requests on your ChatGPT plan.");
        let Ok(token) = store.access_token(false) else {
            report(false, "listing models failed: sign in to ChatGPT again");
            return 1;
        };
        let Ok(models) = fetch_models(RESPONSES, &token, &base) else {
            report(false, "listing models failed");
            return 1;
        };
        let names = models.iter().map(|(m, _, _)| m.as_str()).collect::<Vec<_>>();
        let sample = if names.is_empty() {
            "none".into()
        } else {
            names.iter().take(12).copied().collect::<Vec<_>>().join(", ")
        };
        report(!names.is_empty(), &format!("{} models available: {sample}", names.len()));
        cfg.clear();
        cfg.insert("auth".into(), json!("chatgpt"));
        requested.unwrap_or_else(|| {
            if names.contains(&CHECK_MODEL) {
                CHECK_MODEL.into()
            } else {
                names.first().copied().unwrap_or_default().to_owned()
            }
        })
    } else {
        if let Some(problem) = session::credentials_problem(&cfg) {
            eprintln!("{problem}");
            return 1;
        }
        println!("Freehand {RUST_VERSION} check: {name} at {}", util::clean(&base));
        let mut model = get("model");
        match crate::models::rows(&cfg, true).map_err(|e| e.message) {
            Ok(models) => {
                if model.is_empty() {
                    model = models.first().map(|(m, _, _)| m.clone()).unwrap_or_default();
                }
                let sample = models.iter().take(6).map(|(m, _, _)| m.as_str()).collect::<Vec<_>>().join(", ");
                let sample = if sample.is_empty() { "none" } else { &sample };
                report(!models.is_empty(), &format!("{} models listed (sample: {sample})", models.len()));
            }
            Err(e) => println!("  · model list skipped ({e})"),
        }
        model
    };
    if model.is_empty() {
        eprintln!("Pass --model MODEL (none configured and model list returned none).");
        return 1;
    }
    println!("  model for the run: {} (reasoning effort {})", util::clean(&model), opts.effort);
    cfg.insert("model".into(), json!(model));
    cfg.insert("reasoning_effort".into(), json!(opts.effort));
    cfg.insert("max_turns".into(), json!(6));
    let (ran, meta, items, counts) = match exercise(cfg) {
        Ok(result) => result,
        Err(e) => {
            eprintln!("Could not start the agent check: {e}");
            return 1;
        }
    };
    let n = |key: &str| meta.get(key).and_then(Value::as_u64).unwrap_or_default();
    let status = meta.get("status").and_then(Value::as_str).unwrap_or("incomplete");
    let calls = n("model_calls");
    let done = status == "done";
    report(done, &format!("agent run: status {status} after {calls} model calls"));
    report(
        counts.completed > 0 && counts.items > 0,
        &format!("streaming: {} completed responses, {} events", counts.completed, counts.events),
    );
    report(tool_succeeded(&items, &name), "function tool call (bash) accepted and executed");
    if plan {
        let (passed, detail) = store
            .access_token(false)
            .ok()
            .and_then(|token| reasoning_round_trip(&token, &model, &base).ok())
            .unwrap_or((false, "request failed".into()));
        report(passed, &format!("encrypted reasoning round trip: {detail}"));
        let messages = items.iter().filter(|v| v["role"] == "developer").count();
        report(
            messages > 0 && done && calls >= 2,
            &format!("developer-role status messages accepted ({messages} in the transcript)"),
        );
    } else {
        report(done && calls >= 2, &format!("multi-turn tool + status round trip accepted ({calls} model calls)"));
    }
    let tokens = |k| util::commas(n(k));
    println!(
        "  tokens: input {} (cached {}), output {}",
        tokens("input_tokens"),
        tokens("cached_tokens"),
        tokens("output_tokens")
    );
    if ok && ran {
        println!("All checks passed.");
        0
    } else {
        println!("Some checks failed.");
        1
    }
}
