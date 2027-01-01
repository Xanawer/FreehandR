//! The agent loop end to end against a fake model server on 127.0.0.1: no real API is called. Each test scripts the
//! server's replies (Responses, Messages or Chat Completions streams) and checks what the agent sent and wrote.

mod common;

use common::*;
use freehand::runtime::agent::{Agent, TurnError, NO_RESULT};
use serde_json::{json, Value};
use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A session directory with the given config (api_base, key variable and workdir filled in).
fn session(fake: &Fake, mut config: Value, task: &str) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("session");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let base =
        config.get("api_base").and_then(Value::as_str).map(|s| s.to_string()).unwrap_or(format!("{}/v1", fake.base));
    config["api_base"] = json!(base);
    config["api_key_env"] = json!(KEY_ENV);
    config["workdir"] = json!(work.to_string_lossy());
    if config.get("reasoning_effort").is_none() {
        config["reasoning_effort"] = json!("low");
    }
    std::fs::write(root.join("config.json"), config.to_string()).unwrap();
    std::fs::write(root.join("prompt.md"), "You are a test agent.\n").unwrap();
    std::fs::write(root.join("task.md"), task).unwrap();
    (tmp, root)
}

fn agent(root: &Path) -> Agent {
    let mut a = Agent::new(root).unwrap();
    a.log_to_stderr = false;
    a
}

fn transcript(root: &Path) -> Vec<Value> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(root.join("transcript.json")).unwrap()).unwrap();
    v["items"].as_array().unwrap().clone()
}

fn journal_kinds(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("log/journal.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["kind"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn responses_turn_runs_bash_and_writes_the_session_files() {
    test_home!();
    let fake = serve(vec![responses_call("call_1", "echo hi"), responses_text("All done.")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "say hi");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);

    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/v1/responses");
    assert_eq!(reqs[0].header("authorization"), Some(&*format!("Bearer {KEY}")));
    assert_eq!(reqs[0].body["model"], "gpt-6.1-sol");
    assert_eq!(reqs[0].body["instructions"], "You are a test agent.\n");
    assert_eq!(reqs[0].body["input"][0]["content"][0]["text"], "say hi");
    assert_eq!(reqs[0].body["tools"][0]["name"], "bash");
    let second = reqs[1].body["input"].as_array().unwrap();
    let output = second.iter().find(|i| i["type"] == "function_call_output").unwrap();
    assert_eq!(output["call_id"], "call_1");
    assert!(output["output"].as_str().unwrap().starts_with("hi\n[exit 0, "));

    let items = transcript(&root);
    let raw = std::fs::read_to_string(root.join("transcript.json")).unwrap();
    assert!(raw.starts_with("{\n \"items\": [\n  {") && raw.ends_with("]\n}\n"), "Python json.dumps(indent=1) layout");
    let status = items.iter().find(|i| i["role"] == "developer").unwrap();
    assert!(status["content"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("[harness] turn 1 | context 1,000 tokens | total in 1,000 (cached 200) out 50"));
    let reply = items.iter().rev().find(|i| i["role"] == "assistant").unwrap();
    assert_eq!(reply["content"][0]["text"], "All done.");
    // the status line follows every turn, the last one included, as in the Python runtime
    assert!(items.last().unwrap()["content"][0]["text"].as_str().unwrap().starts_with("[harness] turn 2 |"));

    let meta: Value = serde_json::from_str(&std::fs::read_to_string(root.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "done");
    assert_eq!(meta["finish_summary"], "All done.");
    assert_eq!(meta["model_calls"], 2);
    assert_eq!(meta["bash_calls"], 1);
    assert_eq!(meta["turn"], 2);
    assert!(root.join("log/outputs/t001_c1.txt").is_file());
    assert!(root.join(".state/transcript.last_good.json").is_file());
    assert_eq!(std::fs::read_to_string(root.join("log/result.md")).unwrap(), "# done\n\nAll done.\n");
    let kinds = journal_kinds(&root);
    for k in ["model_call", "tool_call", "tool_result", "assistant", "finish"] {
        assert!(kinds.contains(&k.to_string()), "journal has {k}: {kinds:?}");
    }
}

#[test]
fn persistent_guidance_lasts_one_turn_without_accumulating_in_history() {
    test_home!();
    let fake = serve(vec![responses_call("a", "echo ok"), responses_text("done"), responses_text("ordinary")]);
    let config = json!({"model":"gpt-6.3-astra", "reasoning_effort":"persistent"});
    let (_tmp, root) = session(&fake, config, "verify");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    assert_eq!(a.meta["model_calls"], 2);
    assert_eq!(a.cfg["reasoning_effort"], "persistent");
    assert!(!json!(transcript(&root)).to_string().contains("<persistent_mode>"));
    a.cfg.insert("reasoning_effort".into(), json!("medium"));
    assert_eq!(a.submit("next", vec![], true).unwrap().1, "ordinary");
    let requests = fake.requests.lock().unwrap();
    let mut deadlines = vec![];
    for req in &requests[..2] {
        assert_eq!(req.body["instructions"], "You are a test agent.\n");
        assert_eq!(req.body["reasoning"]["effort"], "disabled");
        assert_eq!(req.body["tools"].as_array().unwrap().len(), 1);
        let notes: Vec<_> = req.body["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "developer")
            .filter_map(|m| m["content"][0]["text"].as_str())
            .collect();
        let all = notes.join("\n");
        for tag in ["<persistent_mode>", "<developer_instructions>", "<current_time_reminder>"] {
            assert_eq!(all.matches(tag).count(), 1, "{tag}");
        }
        let deadline = all.lines().find(|s| s.starts_with("The task deadline is ")).unwrap();
        deadlines.push(deadline.to_owned());
    }
    assert_eq!(deadlines[0], deadlines[1]);
    let ordinary = &requests[2].body;
    assert_eq!(ordinary["reasoning"]["effort"], "medium");
    assert!(!ordinary.to_string().contains("<persistent_mode>"));
    assert!(!ordinary.to_string().contains("task deadline"));
    assert!(!ordinary.to_string().contains("<current_time_reminder>"));
    let trace = freehand::runtime::calltrace::Reader::new(a.trace.dir());
    assert!(trace.mismatches().is_empty());
    assert_eq!(trace.body(2).unwrap(), requests[1].body);
}

#[test]
fn persistent_sleep_wakes_for_queued_input_without_interrupting_other_commands() {
    test_home!();
    let fake = serve(vec![
        responses_call("a", "sleep 5"),
        responses_call("b", "sleep 0.1 && echo completed"),
        responses_text("done"),
    ]);
    let config = json!({"model":"gpt-6.3-astra", "reasoning_effort":"persistent"});
    let (_tmp, root) = session(&fake, config, "monitor");
    let mut a = agent(&root);
    let shared = a.shared.clone();
    a.observer = Some(Box::new(move |kind, _| {
        if kind == "tool_start" {
            shared.queue_message("update", vec![]);
        }
    }));
    assert_eq!(a.run().unwrap(), 0);
    let requests = fake.requests.lock().unwrap();
    let outputs: Vec<_> =
        requests[2].body["input"].as_array().unwrap().iter().filter_map(|item| item["output"].as_str()).collect();
    assert!(outputs[0].contains("woken by user input"), "{outputs:?}");
    assert!(outputs[1].starts_with("completed\n[exit 0, "), "{outputs:?}");
    assert_eq!(said_by_the_person(&root), ["monitor", "update", "update"]);
}

#[test]
fn persistent_still_obeys_the_turn_limit() {
    test_home!();
    let fake = serve(vec![responses_call("a", "echo ok")]);
    let config = json!({"model":"gpt-6.3-astra", "reasoning_effort":"persistent", "max_turns":1});
    let (_tmp, root) = session(&fake, config, "continue");
    let mut a = agent(&root);
    a.run().unwrap();
    assert_eq!(a.meta["status"], "stopped_max_turns");
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn a_server_error_is_retried() {
    test_home!();
    let fake = serve(vec![Reply::Status(500, r#"{"error": {"message": "boom"}}"#.into()), responses_text("ok")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "t");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
    assert_eq!(a.meta["throttle_waits"], 1);
    assert_eq!(a.meta["finish_summary"], "ok");
}

#[test]
fn a_rejected_key_ends_the_run_with_a_readable_error() {
    test_home!();
    let fake = serve(vec![Reply::Status(
        401,
        r#"{"error": {"message": "Incorrect API key", "code": "invalid_api_key"}}"#.into(),
    )]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "t");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 1);
    assert_eq!(fake.requests.lock().unwrap().len(), 1, "a non-retryable code is not retried");
    let summary = a.meta["finish_summary"].as_str().unwrap();
    assert!(summary.starts_with("127.0.0.1 did not accept the API key (HTTP 401): Incorrect API key."), "{summary}");
}

#[test]
fn an_edited_transcript_is_adopted_before_the_next_call() {
    test_home!();
    let fake = serve(vec![responses_text("first"), responses_text("second")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol", "max_turns": null}), "unused");
    let mut a = agent(&root);
    a.start().unwrap();
    assert_eq!(a.submit("hello", vec![], true).unwrap().0, "replied");
    // the person (or the model, through bash) rewrites the transcript between turns
    let edited =
        json!({"items": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "edited"}]}]});
    std::fs::write(root.join("transcript.json"), edited.to_string()).unwrap();
    assert_eq!(a.submit("again", vec![], true).unwrap(), ("replied".to_string(), "second".to_string()));
    let reqs = fake.requests.lock().unwrap().clone();
    let input = reqs[1].body["input"].as_array().unwrap();
    assert_eq!(input[0]["content"][0]["text"], "edited");
    let notes: Vec<&str> =
        input.iter().filter(|i| i["role"] == "developer").map(|i| i["content"][0]["text"].as_str().unwrap()).collect();
    // user, reply and status line before the edit; the edited file has one item
    assert!(notes.iter().any(|n| n.contains("loaded your edited transcript.json (3 -> 1 items)")), "{notes:?}");
    assert!(journal_kinds(&root).contains(&"transcript_edit".to_string()));
    assert_eq!(a.meta["transcript_edits"], 1);
}

#[test]
fn a_resumed_session_gives_unanswered_calls_a_result() {
    test_home!();
    let fake = serve(vec![]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "t");
    std::fs::create_dir_all(root.join(".state")).unwrap();
    std::fs::write(root.join(".state/meta.json"), json!({"turn": 3, "session_id": "abc"}).to_string()).unwrap();
    let items = json!({"items": [
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
        {"type": "function_call", "call_id": "c9", "name": "bash", "arguments": "{\"command\": \"sleep 100\"}"}]});
    std::fs::write(root.join("transcript.json"), items.to_string()).unwrap();
    let mut a = agent(&root);
    assert!(a.start().unwrap(), "resumed");
    let items = transcript(&root);
    assert_eq!(items[2], json!({"type": "function_call_output", "call_id": "c9", "output": NO_RESULT}));
    assert!(a.notes[0].contains("1 tool call(s) had no result"));
}

#[test]
fn cancelling_kills_the_running_command() {
    test_home!();
    let fake = serve(vec![responses_call("call_1", "sleep 30")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "t");
    let mut a = agent(&root);
    let shared = a.shared.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        shared.cancel();
    });
    let t0 = Instant::now();
    assert!(matches!(a.run(), Err(TurnError::Cancelled)));
    assert!(t0.elapsed() < Duration::from_secs(10), "the sleep was killed");
    a.interrupted();
    let items = transcript(&root);
    let last = items.iter().rev().find(|i| i["type"] == "function_call_output").unwrap();
    assert_eq!(last["output"], "[interrupted by the user before this finished]");
}

#[test]
fn anthropic_messages_stream_with_a_tool_call() {
    test_home!();
    let tool = sse(&[
        json!({"type": "message_start", "message": {"id": "m1", "type": "message", "role": "assistant",
            "model": "claude-opus-5-5",
               "content": [], "stop_reason": null, "usage": {"input_tokens": 100, "output_tokens": 1,
                   "cache_read_input_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "",
            "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "**Plan** \
            list"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1",
            "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta",
            "partial_json": "{\"command\": \"echo "}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta",
            "partial_json": "claude\", \"description\": \"Say\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null},
            "usage": {"output_tokens": 30}}),
        json!({"type": "message_stop"}),
    ]);
    let text = sse(&[
        json!({"type": "message_start", "message": {"id": "m2", "type": "message", "role": "assistant",
            "model": "claude-opus-5-5",
               "content": [], "usage": {"input_tokens": 50, "output_tokens": 1, "cache_read_input_tokens": 100}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Printed it."}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ]);
    let fake = serve(vec![Reply::Sse(tool), Reply::Sse(text)]);
    let (_tmp, root) =
        session(&fake, json!({"model": "claude-opus-5-5", "provider": "anthropic", "api_base": fake.base}), "t");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(reqs[0].header("x-api-key"), Some(KEY));
    assert_eq!(reqs[0].header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(reqs[0].body["stream"], true);
    assert_eq!(reqs[0].body["thinking"], json!({"type": "adaptive"}));
    // a headless run: nobody reads a description of each command
    assert_eq!(reqs[0].body["tools"][0]["input_schema"]["required"], json!(["command"]));
    let items = transcript(&root);
    assert_eq!(items[1]["content"][0], json!({"type": "thinking", "thinking": "**Plan** list", "signature": "sig"}));
    assert_eq!(items[1]["content"][1]["input"], json!({"command": "echo claude", "description": "Say"}));
    let result = &items[2]["content"][0];
    assert_eq!(result["tool_use_id"], "toolu_1");
    assert!(result["content"].as_str().unwrap().starts_with("claude\n[exit 0"));
    // the second request sends the first reply back with its thinking block and a cache breakpoint
    assert_eq!(reqs[1].body["messages"][1]["content"][0]["signature"], "sig");
    assert_eq!(a.meta["input_tokens"], 250);
    assert_eq!(a.meta["cached_tokens"], 100);
    assert_eq!(a.meta["finish_summary"], "Printed it.");
}

#[test]
fn chat_completions_stream_with_a_tool_call() {
    test_home!();
    let chunk = |delta: Value, finish: Value| {
        json!({"model": "m", "choices": [{"index": 0, "delta": delta,
        "finish_reason": finish}]})
    };
    let tool = sse(&[
        chunk(json!({"role": "assistant", "reasoning_content": "think"}), Value::Null),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "call_a", "type": "function", "function": {"name": "bash",
                "arguments": "{\"command\""}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls": [{"index": 0, "function": {"arguments": ": \"echo chat\", \"description\": \
                \"x\"}"}}]}),
            json!("tool_calls"),
        ),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 3}}),
    ]) + "data: [DONE]\n\n";
    let text = sse(&[chunk(json!({"content": "fine"}), json!("stop"))]) + "data: [DONE]\n\n";
    let fake = serve(vec![Reply::Sse(tool), Reply::Sse(text)]);
    let (_tmp, root) = session(&fake, json!({"model": "deepseek-v4-pro", "provider": "openai-chat"}), "t");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert_eq!(reqs[0].body["messages"][0], json!({"role": "system", "content": "You are a test agent.\n"}));
    assert_eq!(reqs[0].body["stream_options"], json!({"include_usage": true}));
    let items = transcript(&root);
    assert_eq!(
        items[1]["tool_calls"][0]["function"]["arguments"],
        "{\"command\": \"echo chat\", \"description\": \"x\"}"
    );
    assert_eq!(items[1]["reasoning_content"], "think");
    assert_eq!(items[2]["role"], "tool");
    assert!(items[2]["content"].as_str().unwrap().starts_with("chat\n[exit 0"));
    assert_eq!(a.meta["finish_summary"], "fine");
}

#[test]
fn the_command_line_prints_json_events_and_the_result() {
    let fake = serve(vec![responses_call("call_1", "echo from-cli"), responses_text("CLI done.")]);
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args([
            "-p",
            "run it",
            "--json",
            "--api-base",
            &format!("{}/v1", fake.base),
            "--api-key-env",
            KEY_ENV,
            "--effort",
            "low",
        ])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .env(KEY_ENV, KEY)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let events: Vec<Value> =
        String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(events[0]["type"], "session");
    assert_eq!(events[0]["schema"], 1);
    let types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert!(types.contains(&"tool_start") && types.contains(&"tool_end") && types.contains(&"text"), "{types:?}");
    let result = events.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "done");
    assert_eq!(result["summary"], "CLI done.");
    // the task carried the context block, and the session is listed for this directory
    let reqs = fake.requests.lock().unwrap().clone();
    let first = reqs[0].body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(first.starts_with("<context>\n<environment>\ncwd: ") && first.ends_with("</context>\n\nrun it\n"));
    let listed = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["sessions", "--all"])
        .env("FREEHAND_HOME", home.path())
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).contains("run it"));
}

#[test]
fn the_command_line_refuses_to_start_without_credentials() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["-p", "task", "--api-key-env", "FH_TEST_UNSET_KEY"])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home.path())
        .env_remove("FH_TEST_UNSET_KEY")
        .env_remove("OPENAI_API_KEY")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Not signed in."));
    assert!(
        std::fs::read_dir(home.path().join("sessions")).map(|d| d.count()).unwrap_or(0) == 0,
        "the session was removed"
    );
}

#[cfg(feature = "gui")]
#[test]
fn the_window_stops_before_opening_when_the_session_to_resume_is_unknown() {
    let home = test_home!();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["--resume", "no-such-session", "app"])
        .env("FREEHAND_HOME", home)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // a window that opens would wait for a person: close it, and fail
    let start = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() && start.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("No single session matches 'no-such-session'"), "{out:?}");
}

/// A Messages stream whose content blocks arrive whole; tool inputs stream as one JSON delta.
fn anthropic_reply(blocks: &[Value], stop: &str) -> Reply {
    let mut events = vec![json!({"type": "message_start", "message": {"id": "m", "type": "message",
        "role": "assistant", "model": "deepseek-v4-pro", "content": [], "usage": {"input_tokens": 10,
        "output_tokens": 1}}})];
    for (i, b) in blocks.iter().enumerate() {
        if b["type"] == "tool_use" {
            let mut start = b.clone();
            start["input"] = json!({});
            events.push(json!({"type": "content_block_start", "index": i, "content_block": start}));
            events.push(json!({"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta",
                "partial_json": b["input"].to_string()}}));
        } else {
            events.push(json!({"type": "content_block_start", "index": i, "content_block": b}));
        }
        events.push(json!({"type": "content_block_stop", "index": i}));
    }
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}));
    events.push(json!({"type": "message_stop"}));
    Reply::Sse(sse(&events))
}

fn bash_use(n: u32, command: &str) -> Value {
    json!({"type": "tool_use", "id": format!("toolu_bash_{n}"), "name": "bash",
        "input": {"command": command, "description": "Run"}})
}

/// The tool_use ids that an endpoint which does not join consecutive user messages finds without a tool_result in
/// the message right after their assistant message: it answers such a request with HTTP 400.
fn unpaired_calls(messages: &[Value]) -> Vec<String> {
    let ids = |m: &Value, kind: &str, key: &str| -> Vec<String> {
        m["content"]
            .as_array()
            .map(|c| c.iter().filter(|b| b["type"] == kind).map(|b| b[key].as_str().unwrap().to_string()).collect())
            .unwrap_or_default()
    };
    let mut missing = vec![];
    for (i, m) in messages.iter().enumerate() {
        if m["role"] != "assistant" {
            continue;
        }
        let after = messages.get(i + 1).filter(|n| n["role"] == "user").map(|n| ids(n, "tool_result", "tool_use_id"));
        let after = after.unwrap_or_default();
        missing.extend(ids(m, "tool_use", "id").into_iter().filter(|c| !after.contains(c)));
    }
    missing
}

fn result_ids(m: &Value) -> Vec<String> {
    m["content"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter(|b| b["type"] == "tool_result")
                .map(|b| b["tool_use_id"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn anthropic_parallel_tool_results_go_out_in_one_message() {
    test_home!();
    // Upstream #298: one user message per result is fine for Anthropic, which joins them; a compatible endpoint
    // (DeepSeek) answers 400 to every later request of the session.
    let fake = serve(vec![
        anthropic_reply(&[bash_use(1, "echo one"), bash_use(2, "echo two")], "tool_use"),
        anthropic_reply(&[json!({"type": "text", "text": "both ran"})], "end_turn"),
    ]);
    let config = json!({"model": "deepseek-v4-pro", "provider": "anthropic", "api_base": fake.base,
        "status_line": false});
    let (_tmp, root) = session(&fake, config, "t");
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    assert_eq!(a.meta["finish_summary"], "both ran");
    let reqs = fake.requests.lock().unwrap().clone();
    let sent = reqs[1].body["messages"].as_array().unwrap().clone();
    assert_eq!(unpaired_calls(&sent), Vec::<String>::new());
    let at = sent.iter().position(|m| m["role"] == "assistant").unwrap();
    assert_eq!(result_ids(&sent[at + 1]), ["toolu_bash_1", "toolu_bash_2"]);
    // The transcript keeps its shape: one message per result.
    let kept: Vec<Vec<String>> = transcript(&root).iter().map(result_ids).filter(|r| !r.is_empty()).collect();
    assert_eq!(kept, [["toolu_bash_1"], ["toolu_bash_2"]]);
}

#[test]
fn anthropic_result_added_after_a_crash_joins_the_ones_already_there() {
    test_home!();
    // The process stopped between two parallel calls: the repaired result must not sit in a message of its own.
    let fake = serve(vec![anthropic_reply(&[json!({"type": "text", "text": "resumed"})], "end_turn")]);
    let config = json!({"model": "deepseek-v4-pro", "provider": "anthropic", "api_base": fake.base,
        "status_line": false});
    let (_tmp, root) = session(&fake, config, "t");
    let mut a = agent(&root);
    a.start().unwrap();
    a.items = vec![
        json!({"role": "user", "content": [{"type": "text", "text": "t"}]}),
        json!({"role": "assistant", "content": [bash_use(1, "a"), bash_use(2, "b")]}),
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_bash_1", "content": "a"}]}),
    ];
    a.save_transcript(true).unwrap();
    a.save_meta();
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    assert_eq!(a.meta["finish_summary"], "resumed");
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let sent = reqs[0].body["messages"].as_array().unwrap().clone();
    assert_eq!(unpaired_calls(&sent), Vec::<String>::new());
    let at = sent.iter().position(|m| m["role"] == "assistant").unwrap();
    let mut ids = result_ids(&sent[at + 1]);
    ids.sort();
    assert_eq!(ids, ["toolu_bash_1", "toolu_bash_2"]);
}

/// A session whose files say it ran before: four turns, one message.
fn session_with_history(fake: &Fake) -> (tempfile::TempDir, PathBuf, String, String) {
    let (tmp, root) = session(fake, json!({"model": "gpt-6.1-sol"}), "t");
    std::fs::create_dir_all(root.join(".state")).unwrap();
    let transcript = r#"{"items": [{"role": "user", "content": "keep me"}]}"#.to_string();
    let meta = r#"{"turn": 4, "session_id": "keep-this"}"#.to_string();
    std::fs::write(root.join("transcript.json"), &transcript).unwrap();
    std::fs::write(root.join(".state/meta.json"), &meta).unwrap();
    (tmp, root, transcript, meta)
}

#[test]
fn a_second_process_leaves_a_busy_session_untouched() {
    test_home!();
    // Upstream #287: the crash handler wrote the empty state of a process that never loaded the session.
    let fake = serve(vec![]);
    let (_tmp, root, transcript, meta) = session_with_history(&fake);
    let lock = freehand::util::FileLock::try_exclusive(&root.join(".state/session.lock")).unwrap().unwrap();
    assert_eq!(freehand::runtime::agent::run_session(&root, false), 2);
    drop(lock);
    assert_eq!(std::fs::read_to_string(root.join("transcript.json")).unwrap(), transcript);
    assert_eq!(std::fs::read_to_string(root.join(".state/meta.json")).unwrap(), meta);
    assert!(!root.join(".state/last_error.txt").exists());
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn a_start_on_malformed_metadata_keeps_the_transcript() {
    test_home!();
    let fake = serve(vec![]);
    let (_tmp, root, transcript, _) = session_with_history(&fake);
    std::fs::write(root.join(".state/meta.json"), "{not json").unwrap();
    assert_eq!(freehand::runtime::agent::run_session(&root, false), 1);
    assert_eq!(std::fs::read_to_string(root.join("transcript.json")).unwrap(), transcript);
    let error = std::fs::read_to_string(root.join(".state/last_error.txt")).unwrap();
    assert!(error.contains("meta.json"), "{error}");
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn model_list_and_sign_in_requests_send_the_user_agent() {
    test_home!();
    // Upstream #364: gateways such as Cloudflare refuse a request without a User-Agent of its own (HTTP 403, 1010).
    use freehand::runtime::http;
    let body = r#"{"data": [{"id": "m1"}]}"#.to_string();
    let fake = serve(vec![Reply::Status(200, body.clone()), Reply::Status(200, body)]);
    let wait = Duration::from_secs(10);
    assert_eq!(http::get_json(&format!("{}/v1/models", fake.base), Some("key"), wait).unwrap()["data"][0]["id"], "m1");
    http::post_form(&format!("{}/oauth/token", fake.base), &[("grant_type", "refresh_token")], wait).unwrap();
    let agent = format!("freehand/{}", freehand::runtime::agent::VERSION);
    let reqs = fake.requests.lock().unwrap().clone();
    let seen: Vec<(&str, Option<&str>)> = reqs.iter().map(|r| (r.path.as_str(), r.header("user-agent"))).collect();
    assert_eq!(seen, [("/v1/models", Some(agent.as_str())), ("/oauth/token", Some(agent.as_str()))]);
}

/// An agent whose transcript holds four long exchanges, so that there is an older part to summarize.
fn long_conversation(fake: &Fake, compaction: Value) -> (tempfile::TempDir, PathBuf, Agent) {
    let config = json!({"model": "gpt-6.1-sol", "max_turns": null, "compaction": compaction});
    let (tmp, root) = session(fake, config, "unused");
    let mut a = agent(&root);
    a.start().unwrap();
    for i in 0..4 {
        a.items.push(json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": format!("question {i} {}", "x".repeat(4000))}]}));
        a.items.push(json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": format!("answer {i} {}", "y".repeat(4000))}]}));
    }
    (tmp, root, a)
}

fn first_text(a: &Agent) -> &str {
    a.items[0]["content"][0]["text"].as_str().unwrap()
}

const SUMMARIZED: &str = "The conversation history before this point was compacted into the following summary:";

#[test]
fn with_summaries_off_a_fallback_waits_for_the_window_edge() {
    test_home!();
    let fake = serve(vec![responses_text("checkpoint")]);
    // a start point chosen for opted-in compaction does not apply to the fallback
    let opts = json!({"enabled": false, "threshold_tokens": 1000, "reserve_tokens": 1000, "keep_recent_tokens": 1500});
    let (_tmp, root, mut a) = long_conversation(&fake, opts);
    let before = a.context_tokens();
    a.cfg.insert("context_window".into(), json!(before + 1000));
    assert!(!a.compact_context(false).unwrap());
    assert_eq!(fake.requests.lock().unwrap().len(), 0);
    a.cfg.insert("context_window".into(), json!(before + 999));
    assert!(a.compact_context(false).unwrap());
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    assert!(first_text(&a).starts_with(SUMMARIZED));
    let journal = std::fs::read_to_string(root.join("log/journal.jsonl")).unwrap();
    let event: Value =
        journal.lines().map(|l| serde_json::from_str(l).unwrap()).rfind(|e: &Value| e["kind"] == "compaction").unwrap();
    assert_eq!((&event["reason"], &event["fallback"]), (&json!("fallback"), &json!(true)));
    let keys: Vec<&String> = event.as_object().unwrap().keys().rev().take(3).collect();
    assert_eq!(keys, ["fallback", "reason", "archive"], "the key order of the Python journal");
}

#[test]
fn the_fallback_needs_a_known_window_before_the_overflow() {
    test_home!();
    let fake = serve(vec![]);
    let (_tmp, _root, mut a) = long_conversation(&fake, json!({"enabled": false, "threshold_tokens": 1000}));
    a.cfg.remove("context_window");
    assert!(!a.compact_context(false).unwrap());
    assert_eq!(fake.requests.lock().unwrap().len(), 0);
}

#[test]
fn persistent_budget_survives_overflow_without_guiding_the_summary() {
    test_home!();
    let too_long = Reply::Status(400, r#"{"error": {"message": "prompt is too long"}}"#.into());
    let fake = serve(vec![too_long, responses_text("checkpoint"), responses_text("finished")]);
    let (_tmp, _root, mut a) = long_conversation(&fake, json!({"enabled": false, "keep_recent_tokens": 1500}));
    a.cfg.insert("model".into(), json!("gpt-6.3-astra"));
    a.cfg.insert("reasoning_effort".into(), json!("persistent"));
    assert_eq!(a.run_turn(true).unwrap().0, "replied");
    let requests = fake.requests.lock().unwrap();
    let summary = requests[1].body.to_string();
    assert!(!summary.contains("<persistent_mode>"));
    assert!(!summary.contains("task deadline"));
    let deadline = |index: usize| {
        let input = requests[index].body["input"].as_array().unwrap();
        let budget = input.last().unwrap()["content"][0]["text"].as_str().unwrap();
        budget.lines().find(|s| s.starts_with("The task deadline is ")).unwrap().to_owned()
    };
    assert_eq!(deadline(0), deadline(2));
    assert!(first_text(&a).starts_with(SUMMARIZED));
}

#[test]
fn the_fallback_summarizes_once_on_overflow_then_retries() {
    test_home!();
    let too_long = || Reply::Status(400, r#"{"error": {"message": "prompt is too long"}}"#.into());
    let fake = serve(vec![too_long(), responses_text("checkpoint"), responses_text("finished")]);
    let (_tmp, _root, mut a) = long_conversation(&fake, json!({"enabled": false, "keep_recent_tokens": 1500}));
    assert_eq!(a.run_turn(true).unwrap(), ("replied".to_string(), "finished".to_string()));
    assert_eq!(fake.requests.lock().unwrap().len(), 3);
    assert!(first_text(&a).starts_with(SUMMARIZED));

    // still too long after the summary: the turn ends, without a second summary
    let fake = serve(vec![too_long(), responses_text("checkpoint"), too_long()]);
    let (_tmp, _root, mut a) = long_conversation(&fake, json!({"enabled": false, "keep_recent_tokens": 1500}));
    assert_eq!(a.run_turn(true).unwrap().0, "context_full");
    assert_eq!(fake.requests.lock().unwrap().len(), 3);

    // nothing older to summarize
    let fake = serve(vec![too_long()]);
    let (_tmp, _root, mut a) = long_conversation(&fake, json!({"enabled": false}));
    a.items.truncate(1);
    assert_eq!(a.run_turn(true).unwrap().0, "context_full");
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

const IMAGE_URL: &str = "data:image/png;base64,\
    iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a0u0AAAAASUVORK5CYII=";

/// A Chat Completions stream that answers with text.
fn chat_text(text: &str) -> Reply {
    let chunk = json!({"model": "m", "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]});
    Reply::Sse(sse(&[chunk]) + "data: [DONE]\n\n")
}

#[test]
fn gateway_routes_the_unpinned_deployment_once_then_pins_the_account() {
    let home = test_home!();
    let fake = serve(vec![chat_text("done")]);
    let gateway = json!({"api_base":format!("{}/v1", fake.base),"api_key_env":KEY_ENV,"accounts":{"gw-":"team-a"}});
    freehand::session::save_setting("gateway", gateway).unwrap();
    let config = json!({"model":"gw-prod-kimi-k3.1-pro"});
    let root = freehand::session::create(Some(&home), false, config.as_object().unwrap(), false).unwrap();
    std::fs::write(root.join("task.md"), "hello").unwrap();
    let saved = freehand::util::read_json(&root.join("config.json")).unwrap();
    assert_eq!(saved["provider"], "openai-chat");
    assert_eq!(saved["api_base"], format!("{}/v1", fake.base));
    let mut a = agent(&root);
    assert_eq!(a.run().unwrap(), 0);
    assert_eq!(a.cfg["provider"], "openai-chat");
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/chat/completions");
    assert_eq!(requests[0].body["model"], "gw/prod-kimi-k3.1-pro@team-a");
}

#[test]
fn a_422_naming_a_message_restores_the_last_accepted_transcript() {
    test_home!();
    // Python's test_422_missing_tool_call_id_restores_last_accepted_transcript (upstream 7011bcc). Here the edit is
    // written between turns, as in an_edited_transcript_is_adopted_before_the_next_call.
    let rejection = "Failed to deserialize the JSON body into the target type: messages[121]: missing field \
        `tool_call_id` at line 1 column 153954";
    let fake = serve(vec![
        chat_text("first"),
        Reply::Status(422, json!({"error": {"message": rejection}}).to_string()),
        chat_text("recovered"),
    ]);
    let (_tmp, root) = session(&fake, json!({"model": "fake", "provider": "openai-chat", "max_turns": null}), "t");
    let mut a = agent(&root);
    a.start().unwrap();
    assert_eq!(a.submit("hello", vec![], true).unwrap(), ("replied".to_string(), "first".to_string()));
    let mut items = transcript(&root);
    items.push(json!({"role": "tool", "content": "result without an id"}));
    std::fs::write(root.join("transcript.json"), json!({"items": items}).to_string()).unwrap();
    assert_eq!(a.submit("again", vec![], true).unwrap(), ("replied".to_string(), "recovered".to_string()));
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(root.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["transcript_edit_pending"], false);
    assert!(!transcript(&root).iter().any(|i| i["role"] == "tool" && i.get("tool_call_id").is_none()));
    assert_eq!(journal_kinds(&root).iter().filter(|k| *k == "transcript_revert").count(), 1);
    assert!(reqs[2].body["messages"].to_string().contains("HTTP 422"));
}

#[test]
fn a_schema_error_naming_image_url_is_not_an_image_rejection() {
    test_home!();
    // Python's test of the same name (upstream 7011bcc).
    let message = "Failed to deserialize the JSON body into the target type: messages[1]: unknown variant \
        `input_text`, expected one of `text`, `image_url`, `file`";
    let error = || Reply::Status(422, json!({"error": {"message": message}}).to_string());
    let fake = serve(vec![error(), error(), error()]);
    let (_tmp, root) = session(&fake, json!({"model": "fake", "provider": "openai-chat", "max_turns": 5}), "t");
    let image = json!({"type": "image_url", "image_url": {"url": IMAGE_URL}});
    let mut a = agent(&root);
    a.start().unwrap();
    a.items.push(json!({"role": "user", "content": [{"type": "text", "text": "Keep the investigation."}, image]}));
    a.save_transcript(true).unwrap();
    a.save_meta();
    assert_eq!(a.run().unwrap(), 1);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    let items = transcript(&root);
    assert!(items.iter().filter_map(|i| i["content"].as_array()).flatten().any(|p| *p == image));
    assert!(!journal_kinds(&root).contains(&"image_strip".to_string()));
}

#[test]
fn a_rejected_image_is_removed_before_retrying() {
    test_home!();
    let invalid = json!({"error": {"message": "Invalid image: cannot be decoded"}}).to_string();
    let fake = serve(vec![Reply::Status(400, invalid), chat_text("went on")]);
    let (_tmp, root) = session(&fake, json!({"model": "some-model", "provider": "openai-chat"}), "unused");
    let mut a = agent(&root);
    a.start().unwrap();
    a.items.push(json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": IMAGE_URL}}]}));
    a.save_transcript(true).unwrap();
    assert_eq!(a.run_turn(true).unwrap(), ("replied".to_string(), "went on".to_string()));
    assert!(journal_kinds(&root).contains(&"image_strip".to_string()));
}

// A stream that carries only keep-alives is as stalled as a silent one (Python's tests/test_stream_stall.py, upstream
// 036da27). The socket timeout counts bytes, and a service, or a proxy in front of it, that has stopped producing a
// reply can go on sending SSE comments or ping events for hours. Each one used to reset the timeout, so the call
// neither failed nor was retried. tests/steering.rs checks the same behavior with WebSocket pings.

const PING: &str = "event: ping\ndata: {\"type\": \"ping\"}\n\n";
const COMMENT: &str = ": keep-alive\n\n";
const SERVER_GIVES_UP: Duration = Duration::from_secs(8);
const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

fn event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// An event stream that starts with `head` and then carries only `beat`, every 20 ms, until the client hangs up or,
/// when it never does, for SERVER_GIVES_UP. The receiver learns whether the client hung up.
fn stall(head: &str, beat: &str) -> (Reply, mpsc::Receiver<bool>) {
    let (tx, rx) = mpsc::channel();
    let (head, beat) = (format!("{SSE_HEAD}{head}"), beat.to_string());
    let reply = Reply::Raw(Box::new(move |s: &mut TcpStream| {
        // Keep accepting the retry while the first connection is still learning about the hangup.
        // Otherwise a slow close consumes the entire read timeout of the scripted second response.
        let mut s = s.try_clone().unwrap();
        std::thread::spawn(move || {
            let end = Instant::now() + SERVER_GIVES_UP;
            let mut hung_up = s.write_all(head.as_bytes()).is_err();
            while !hung_up && Instant::now() < end {
                hung_up = s.write_all(beat.as_bytes()).and_then(|()| s.flush()).is_err();
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = tx.send(hung_up);
        });
    }));
    (reply, rx)
}

/// The first request is answered with `head` and then only `beat`, the retry with `done`. With stream_idle_timeout_ms
/// at 300, the client gives up on the keep-alives after 1.2 s (four times as long), retries, and keeps only the reply
/// that finished.
fn keepalives_only_are_retried(mut config: Value, head: &str, beat: &str, done: Reply) {
    let (reply, hung_up) = stall(head, beat);
    let fake = serve(vec![reply, done]);
    config["stream_idle_timeout_ms"] = json!(300);
    if config["provider"] == "anthropic" {
        config["api_base"] = json!(fake.base);
    }
    let (_tmp, root) = session(&fake, config, "t");
    let (tx, observed) = mpsc::channel();
    let mut a = agent(&root);
    a.observer = Some(Box::new(move |kind: &str, data: &Value| {
        if kind == "retry" {
            let _ = tx.send(data.clone());
        }
    }));
    assert_eq!(a.run().unwrap(), 0);
    let log = std::fs::read_to_string(root.join("log/harness.log")).unwrap();
    assert!(log.contains("(stream retry 1)"), "{log}");
    let gave_up = hung_up.recv_timeout(SERVER_GIVES_UP + Duration::from_secs(2));
    assert_eq!(gave_up, Ok(true), "the client waited on keep-alives until the server stopped sending them");
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
    let items = Value::Array(transcript(&root)).to_string();
    assert!(items.contains("done") && !items.contains("half a "), "{items}");
    let retries: Vec<Value> = observed.try_iter().collect();
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert_eq!((&retries[0]["layer"], &retries[0]["attempt"]), (&json!("stream"), &json!(1)));
    let detail = "the service did not answer in time (only keep-alives and no reply data for 1.2 s)";
    assert_eq!(retries[0]["detail"], detail);
}

fn anthropic_head() -> String {
    let message = json!({"id": "msg_0", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
        "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}});
    event("message_start", json!({"type": "message_start", "message": message}))
}

fn responses_head() -> String {
    event("response.created", json!({"type": "response.created", "response": {"id": "resp_0"}}))
}

#[test]
fn keepalives_only_anthropic_ping() {
    test_home!();
    let config = json!({"model": "claude-opus-5-5", "provider": "anthropic"});
    let done = anthropic_reply(&[json!({"type": "text", "text": "done"})], "end_turn");
    keepalives_only_are_retried(config, &anthropic_head(), PING, done);
}

#[test]
fn keepalives_only_anthropic_comment() {
    test_home!();
    let config = json!({"model": "claude-opus-5-5", "provider": "anthropic"});
    let done = anthropic_reply(&[json!({"type": "text", "text": "done"})], "end_turn");
    keepalives_only_are_retried(config, &anthropic_head(), COMMENT, done);
}

#[test]
fn keepalives_only_chat_comment() {
    test_home!();
    let half = json!({"choices": [{"index": 0, "delta": {"role": "assistant", "content": "half a "}}]});
    let config = json!({"model": "some/model", "provider": "openai-chat"});
    keepalives_only_are_retried(config, &format!("data: {half}\n\n"), COMMENT, chat_text("done"));
}

#[test]
fn keepalives_only_responses_comment() {
    test_home!();
    keepalives_only_are_retried(json!({"model": "gpt-6.1-sol"}), &responses_head(), COMMENT, responses_text("done"));
}

#[test]
fn keepalives_only_responses_keepalive() {
    test_home!();
    let beat = event("keepalive", json!({"type": "keepalive", "sequence_number": 7}));
    keepalives_only_are_retried(json!({"model": "gpt-6.1-sol"}), &responses_head(), &beat, responses_text("done"));
}

/// Each part of the reply comes well within the keep-alive limit; the whole of it takes longer than the limit.
#[test]
fn a_slow_reply_between_keepalives_is_not_cut() {
    test_home!();
    let texts = ["slow ", "but ", "all ", "of ", "it ", "there"];
    let blocks: Vec<Value> = texts.iter().map(|t| json!({"type": "text", "text": t})).collect();
    let Reply::Sse(events) = anthropic_reply(&blocks, "end_turn") else { panic!("not an event stream") };
    let (tx, took) = mpsc::channel();
    let reply = Reply::Raw(Box::new(move |s: &mut TcpStream| {
        let began = Instant::now();
        let _ = s.write_all(SSE_HEAD.as_bytes());
        for part in events.split_inclusive("\n\n") {
            let _ = s.write_all(part.as_bytes());
            // A twelfth of the limit between two parts: a loaded machine that stretches the sleeps does not reach it.
            for _ in 0..2 {
                let _ = s.write_all(format!("{PING}{COMMENT}").as_bytes()).and_then(|()| s.flush());
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = tx.send(began.elapsed());
    }));
    let fake = serve(vec![reply]);
    let config = json!({"model": "claude-opus-5-5", "provider": "anthropic", "api_base": fake.base,
        "stream_idle_timeout_ms": 300});
    let (_tmp, root) = session(&fake, config, "t");
    assert_eq!(agent(&root).run().unwrap(), 0);
    // The limit for a stream of keep-alives is four times stream_idle_timeout_ms: 1.2 s.
    let took = took.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(took > Duration::from_millis(1200), "the reply has to outlast the limit for this to show anything");
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    assert!(Value::Array(transcript(&root)).to_string().contains("there"));
}

/// A second Agent on the same session folder stands for another process: each takes the session's lock on a file
/// descriptor of its own.
fn free(root: &Path) -> bool {
    freehand::util::FileLock::try_exclusive(&root.join(".state/session.lock")).unwrap().is_some()
}

/// The last line of every message of the person.
fn said_by_the_person(root: &Path) -> Vec<String> {
    transcript(root)
        .iter()
        .filter(|i| i["role"] == "user")
        .map(|i| i["content"][0]["text"].as_str().unwrap().lines().last().unwrap().to_string())
        .collect()
}

/// Stop the turn as its first command starts.
fn stop_at_the_first_command(a: &mut Agent) {
    let shared = a.shared.clone();
    a.observer = Some(Box::new(move |kind, _| {
        if kind == "tool_start" {
            shared.cancel();
        }
    }));
}

#[test]
fn submit_tidies_a_stopped_turn_itself() {
    test_home!();
    // Upstream #497: the caller saved the stopped turn after the session lock was free again.
    let fake = serve(vec![responses_call("call_1", "sleep 30")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "unused");
    let mut a = agent(&root);
    a.start().unwrap();
    stop_at_the_first_command(&mut a);
    assert!(matches!(a.submit("run a command", vec![], true), Err(TurnError::Cancelled)));
    assert_eq!(journal_kinds(&root).iter().filter(|k| *k == "interrupt").count(), 1);
    let items = transcript(&root);
    let outputs: Vec<&Value> =
        items.iter().filter(|i| i["type"] == "function_call_output").map(|i| &i["output"]).collect();
    assert_eq!(outputs, ["[interrupted by the user before this finished]"]);
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(root.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "idle");
    assert!(free(&root));
}

#[test]
fn output_shared_between_turns_goes_after_what_another_window_did() {
    test_home!();
    let fake = serve(vec![responses_text("hi")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "unused");
    let (mut here, mut there) = (agent(&root), agent(&root));
    here.start().unwrap();
    there.start().unwrap();
    assert_eq!(there.submit("hello from the other window", vec![], true).unwrap().1, "hi");
    here.add_user_context("I ran this command myself:\n$ true").unwrap();
    assert_eq!(said_by_the_person(&root), ["hello from the other window", "$ true"]);
    assert!(!journal_kinds(&root).contains(&"transcript_edit".to_string()), "their turn is not an edit by hand");
}

#[test]
fn the_cleanup_of_a_stopped_turn_runs_under_the_session_lock() {
    test_home!();
    let fake = serve(vec![responses_call("call_1", "sleep 30")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "unused");
    let mut a = agent(&root);
    a.start().unwrap();
    stop_at_the_first_command(&mut a);
    let mut was_free = vec![];
    let result = a.submit_with("run a command", vec![], true, |a| {
        was_free.push(free(&a.h));
        a.interrupted();
    });
    assert!(matches!(result, Err(TurnError::Cancelled)));
    assert_eq!(was_free, [false]);
    assert!(free(&root));
}

#[test]
fn output_is_not_shared_into_a_turn_another_window_is_running() {
    test_home!();
    let fake = serve(vec![responses_text("hi")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "unused");
    let mut a = agent(&root);
    a.start().unwrap();
    a.submit("hello", vec![], true).unwrap();
    let before = transcript(&root);
    let lock = freehand::util::FileLock::try_exclusive(&root.join(".state/session.lock")).unwrap().unwrap();
    assert!(matches!(a.add_user_context("not now"), Err(TurnError::SessionBusy(_))));
    assert_eq!(transcript(&root), before);
    drop(lock);
    a.add_user_context("now").unwrap();
    assert_eq!(said_by_the_person(&root), ["hello", "now"]);
}

#[test]
fn a_turn_stopped_before_it_began_keeps_what_another_window_did() {
    test_home!();
    let fake = serve(vec![responses_text("hi")]);
    let (_tmp, root) = session(&fake, json!({"model": "gpt-6.1-sol"}), "unused");
    let (mut here, mut there) = (agent(&root), agent(&root));
    here.start().unwrap();
    there.start().unwrap();
    there.submit("hello from the other window", vec![], true).unwrap();
    here.shared.cancel(); // in the moment before the turn takes the lock
    assert!(matches!(here.submit("never sent", vec![], false), Err(TurnError::Cancelled)));
    assert_eq!(said_by_the_person(&root), ["hello from the other window"]);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn headless_separates_its_final_status_from_the_reply_even_with_pipes() {
    let fake = serve(vec![responses_text("Done.")]);
    let dirs = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["-p", "hello", "--api-base", &fake.base, "--api-key-env", KEY_ENV])
        .current_dir(dirs.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dirs.path())
        .env("FREEHAND_HOME", dirs.path().join("freehand"))
        .env(KEY_ENV, KEY)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"Done.\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.starts_with(" ├─ Done.\n\ngpt-6.1-sol · high · context "), "{stderr:?}");
}

#[test]
fn a_message_stopped_on_the_command_line_is_tidied_once() {
    let home = test_home!();
    let fake = serve(vec![responses_text("first"), responses_call("call_1", "sleep 30")]);
    let config = json!({"api_base": format!("{}/v1", fake.base), "api_key_env": KEY_ENV, "model": "gpt-6.1-sol"});
    let work = tempfile::tempdir().unwrap();
    let d = freehand::session::create(Some(work.path()), true, config.as_object().unwrap(), true).unwrap();
    let mut a = agent(&d);
    a.start().unwrap();
    a.submit("say first", vec![], true).unwrap();
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["-p", "run a command", "--resume", &d.file_name().unwrap().to_string_lossy()])
        .current_dir(work.path())
        .env("FREEHAND_HOME", home)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t0 = Instant::now();
    while !journal_kinds(&d).contains(&"tool_call".to_string()) && t0.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    use rustix::process::{kill_process, Pid, Signal};
    kill_process(Pid::from_child(&child), Signal::INT).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{out:?}");
    let kinds = journal_kinds(&d);
    assert_eq!(kinds.iter().filter(|k| *k == "interrupt").count(), 1);
    assert_eq!(kinds.last().unwrap(), "finish");
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(d.join(".state/meta.json")).unwrap()).unwrap();
    assert_eq!(meta["status"], "interrupted");
}

const OPENAI: &str = "sk-openai-made-up";

/// A session as the command line creates it, and its first turn.
fn first_turn(config: Value) -> (PathBuf, (String, String)) {
    freehand::runtime::auth::Store::default().set_api_key("OPENAI_API_KEY", Some(OPENAI)).unwrap();
    let work = tempfile::tempdir().unwrap();
    let d = freehand::session::create(Some(work.path()), true, config.as_object().unwrap(), true).unwrap();
    let mut a = agent(&d);
    a.start().unwrap();
    let said = a.submit("hi", vec![], true).unwrap();
    (d, said)
}

fn saved_config(d: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(d.join("config.json")).unwrap()).unwrap()
}

#[test]
fn another_address_is_not_sent_the_openai_key() {
    test_home!();
    // Upstream #498: an api_base without a key variable got OPENAI_API_KEY, a key of another service.
    for (provider, reply) in [("openai-chat", chat_text("ok")), ("openai-responses", responses_text("ok"))] {
        let fake = serve(vec![reply]);
        let base = format!("{}/v1", fake.base);
        let (d, said) = first_turn(json!({"provider": provider, "api_base": base, "model": "some-model"}));
        assert_eq!(said, ("replied".to_string(), "ok".to_string()), "a local server that needs no key still answers");
        assert_eq!(fake.requests.lock().unwrap()[0].header("authorization"), None, "{provider}");
        assert_eq!(saved_config(&d)["api_key_env"], Value::Null);
    }
}

#[test]
fn another_address_is_sent_the_key_that_is_named_for_it() {
    test_home!();
    for (env, key) in [(KEY_ENV, KEY), ("OPENAI_API_KEY", OPENAI)] {
        let fake = serve(vec![chat_text("ok")]);
        let config = json!({"provider": "openai-chat", "api_base": format!("{}/v1", fake.base), "model": "some-model",
            "api_key_env": env});
        first_turn(config);
        let sent = fake.requests.lock().unwrap()[0].header("authorization").unwrap().to_string();
        let real = std::env::var(env).unwrap_or(key.to_string());
        assert!(sent == format!("Bearer {real}"), "{env} signs the request");
    }
}

#[test]
fn a_saved_session_without_a_key_name_does_not_fall_back_to_the_openai_key() {
    test_home!();
    let fake = serve(vec![chat_text("first"), chat_text("second")]);
    let config = json!({"provider": "openai-chat", "api_base": format!("{}/v1", fake.base), "model": "some-model"});
    let (d, _) = first_turn(config);
    let mut cfg = saved_config(&d);
    cfg.as_object_mut().unwrap().shift_remove("api_key_env"); // the runtime's default used to stand in for it
    std::fs::write(d.join("config.json"), cfg.to_string()).unwrap();
    let mut a = agent(&d);
    a.start().unwrap();
    a.submit("again", vec![], true).unwrap();
    assert_eq!(a.cfg["api_key_env"], Value::Null);
    assert_eq!(fake.requests.lock().unwrap()[1].header("authorization"), None);
}

#[test]
fn a_rejected_request_that_carried_no_key_says_how_to_name_one() {
    test_home!();
    let fake = serve(vec![Reply::Status(401, r#"{"error": {"message": "missing bearer token"}}"#.into())]);
    let config = json!({"provider": "openai-chat", "api_base": format!("{}/v1", fake.base), "model": "some-model"});
    let (_, (status, said)) = first_turn(config);
    assert_eq!(status, "error");
    assert_eq!(
        said,
        "127.0.0.1 asked for an API key and none was sent (HTTP 401): missing bearer token. Name the variable that \
         holds the key for this address with --api-key-env (or \"api_key_env\" in config.json)."
    );

    // the Messages provider stops before it sends anything
    let fake = serve(vec![]);
    let (_, (_, said)) =
        first_turn(json!({"provider": "anthropic", "api_base": fake.base.clone(), "model": "claude-opus-5-5"}));
    assert!(said.contains("name the variable that holds the key for this address (\"api_key_env\")"), "{said}");
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn listing_models_at_another_address_does_not_send_the_openai_key() {
    let list = || Reply::Status(200, r#"{"data": [{"id": "m1"}]}"#.into());
    let fake = serve(vec![list(), list()]);
    let home = tempfile::tempdir().unwrap();
    let models = |settings: Value| {
        std::fs::write(home.path().join("config.json"), settings.to_string()).unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
            .arg("models")
            .env("FREEHAND_HOME", home.path())
            .env("OPENAI_API_KEY", OPENAI)
            .env(KEY_ENV, KEY)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "m1\n");
    };
    let base = format!("{}/v1", fake.base);
    models(json!({"provider": "openai-chat", "api_base": base}));
    models(json!({"provider": "openai-chat", "api_base": base, "api_key_env": KEY_ENV}));
    let reqs = fake.requests.lock().unwrap().clone();
    let sent: Vec<Option<&str>> = reqs.iter().map(|r| r.header("authorization")).collect();
    assert_eq!(sent, [None, Some(&*format!("Bearer {KEY}"))]);
}

#[test]
fn scripted_turns_leave_the_history_and_file_checkpoints_a_later_session_needs() {
    let home = test_home!();
    let fake = serve(vec![
        responses_call("c", "echo made > made"),
        responses_text("first answer"),
        responses_text("second answer"),
    ]);
    let config = json!({"api_base": format!("{}/v1", fake.base), "api_key_env": KEY_ENV, "model": "gpt-6.1-sol"});
    freehand::util::write_json(&home.join("config.json"), &config).unwrap();
    let work = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.args(args).current_dir(work.path()).env("FREEHAND_HOME", &home).output().unwrap()
    };
    assert!(run(&["-p", "first question"]).status.success());
    let d = freehand::session::all_sessions().remove(0).path;
    let id = d.file_name().unwrap().to_string_lossy().into_owned();
    let records = || freehand::util::read_json(&d.join("messages.json")).unwrap();
    // A turn refused because another one runs has no place in the history.
    let lock = freehand::util::FileLock::try_exclusive(&d.join(".state/session.lock")).unwrap().unwrap();
    assert_eq!(run(&["-p", "not this one", "--resume", &id]).status.code(), Some(2));
    drop(lock);
    assert!(run(&["-p", "second question", "--resume", &id]).status.success());
    let saved = records();
    let said: Vec<_> = saved.as_array().unwrap().iter().map(|r| r["text"].as_str().unwrap()).collect();
    assert_eq!(said, ["first question", "second question"]);
    assert_eq!(saved[0]["items"], 0);
    assert!(saved[1]["items"].as_i64().unwrap() > 1);
    let journal = std::fs::read_to_string(d.join("log/journal.jsonl")).unwrap();
    assert_eq!(journal.lines().filter(|l| l.contains("\"kind\": \"user\"")).count(), 2, "{journal}");
    let store = freehand::snapshots::Snapshots::new(&d, work.path());
    let start = saved[0]["commit"].as_str().unwrap();
    store.restore_to(start, true, false).unwrap();
    assert!(!work.path().join("made").exists());
}

#[test]
fn anthropic_only_continues_an_output_limit() {
    test_home!();
    for reason in ["model_context_window_exceeded", "max_tokens"] {
        let mut blocks = vec![json!({"type":"text","text":"unfinished"})];
        if reason != "max_tokens" {
            blocks.push(bash_use(7, "touch should-not-run"));
        }
        let fake = serve(vec![
            anthropic_reply(&blocks, reason),
            anthropic_reply(&[json!({"type":"text","text":"continued"})], "end_turn"),
        ]);
        let config = json!({"model":"deepseek-v4-pro","provider":"anthropic","api_base":fake.base,
            "status_line":false, "context_window":200000});
        let (tmp, root) = session(&fake, config, "t");
        let mut a = agent(&root);
        a.start().unwrap();
        let (status, reply) = a.submit("start", vec![], true).unwrap();
        let requests = fake.requests.lock().unwrap();
        if reason == "max_tokens" {
            assert_eq!(status, "replied");
            assert_eq!(reply, "continued");
            assert_eq!(requests.len(), 2);
            assert!(requests[1].body["messages"].to_string().contains("unfinished"));
        } else {
            assert!(!tmp.path().join("work/should-not-run").exists());
            assert_eq!(status, "context_full");
            assert!(reply.contains("200,000"));
            assert_eq!(requests.len(), 1);
            assert_eq!(a.meta["model_calls"], 1);
            assert_eq!(a.meta["output_tokens"], 5);
            assert_eq!(a.meta["tool_calls"], 0);
            assert_eq!(json!(transcript(&root)), requests[0].body["messages"]);
        }
    }
}
