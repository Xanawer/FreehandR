//! Prepare the same benchmark session the Harbor adapter uploads and run it against a local provider.
mod common;
use common::*;
use freehand::{pyjson, runtime::agent, session, util};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn container(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("FREEHAND_SESSION", root)
        .current_dir(root)
        .arg("run");
    cmd
}

fn prepare(root: &Path, request: &Value) -> Output {
    let mut child = container(root)
        .arg("--prepare-harbor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(pyjson::dumps(request).as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn benchmark_is_nonstreaming_uses_the_tagged_proxy_and_leaves_an_unknown_cost_open() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let reply = json!({"status":"completed","model":"test","usage":usage(),"output":[
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"result"}]}]});
    let server = serve(vec![Reply::Status(200, reply.to_string())]);
    let r = prepare(
        root,
        &json!({"user":"runner","model":"provider/test","instruction":"  Make it work.  ",
        "overrides":{"workdir":root, "reasoning_effort":"low","api_base":format!("{}/t/job/v1", server.base),
        "max_turns":"3","send_reasoning":"no","max_cost_usd":"2.5","unused_setting":"skip me"}}),
    );
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    assert_eq!(String::from_utf8_lossy(&r.stdout).trim(), agent::VERSION);
    assert!(String::from_utf8_lossy(&r.stderr).contains("unused_setting"));
    let task = "<environment>\ncwd: /app (the task's container; you are runner)\n</environment>\n\nMake it work.\n";
    assert_eq!(std::fs::read_to_string(root.join("task.md")).unwrap(), task);
    assert_eq!(std::fs::read_to_string(root.join("prompt.md")).unwrap(), session::PROMPT);
    let cfg = util::read_json(&root.join("config.json")).unwrap();
    assert!(cfg.get("unused_setting").is_none());
    assert_eq!(cfg["auth"], "api_key");
    assert_eq!(cfg["send_reasoning"], false);
    assert_eq!(cfg["max_turns"], 3);
    assert_eq!(cfg["max_cost_usd"], 2.5);
    assert_eq!(cfg["context_window"], Value::Null);
    // The model's own rates apply, unless the run names others.
    assert!(cfg.get("pricing_per_token").is_none_or(serde_json::Value::is_null));
    let finish = container(root).output().unwrap();
    assert!(finish.status.success(), "{}", String::from_utf8_lossy(&finish.stderr));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/t/job/v1/responses");
    assert_eq!(request.body["model"], "test");
    assert!(request.body.get("stream").is_none_or(|v| v == false));
    assert!(request.body.get("prompt_cache_key").is_none());
    assert_eq!(request.body["input"][0]["content"][0]["text"], task);
    let meta = util::read_json(&root.join(".state/meta.json")).unwrap();
    assert_eq!(meta["input_tokens"], 1000);
    assert_eq!(meta["cached_tokens"], 200);
    assert_eq!(meta["output_tokens"], 50);
    assert_eq!(meta["cost_known"], false, "a model without a known price");
    assert!(std::fs::read_to_string(root.join("log/result.md")).unwrap().contains("result"));
}

#[test]
fn preparation_validates_options_before_writing_and_protects_existing_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut request = json!({"user":"worker","instruction":"first","overrides":{"pricing_per_token":"bad json"}});
    assert!(!prepare(root, &request).status.success());
    assert!(!root.join("config.json").exists());
    request["overrides"] = json!({"pricing_per_token":"{\"input\": 0.01}", "prompt_cache_key":"on",
        "compaction":{"enabled":false},"_doc":"replace","context_window":"None","stream":"yes"});
    assert!(prepare(root, &request).status.success());
    let cfg = util::read_json(&root.join("config.json")).unwrap();
    assert_eq!(cfg["pricing_per_token"], json!({"input":0.01}));
    assert_eq!(cfg["compaction"], json!({"enabled":false}));
    assert_eq!(cfg["stream"], true);
    assert_eq!(cfg["prompt_cache_key"], true);
    assert!(cfg["context_window"].is_null() && cfg["_doc"].is_object());
    request["instruction"] = json!("second");
    assert!(!prepare(root, &request).status.success());
    assert!(std::fs::read_to_string(root.join("task.md")).unwrap().ends_with("first\n"));
}
