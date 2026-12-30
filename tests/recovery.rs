//! What the agent keeps, retries and pays for when a request, an edit or a summary goes wrong (upstream 0.1.6-0.2.1).

mod common;

use common::*;
use freehand::runtime::agent::{Agent, Prompt, UserInput};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP4z8DwHwAFAAH/VscvDQAAAABJRU5ErkJggg==";

fn start(fake: &Fake, mut config: Value) -> (tempfile::TempDir, PathBuf, Agent) {
    let tmp = tempfile::tempdir().unwrap();
    let (root, work) = (tmp.path().join("session"), tmp.path().join("work"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    if config.get("api_base").is_none() {
        config["api_base"] = json!(format!("{}/v1", fake.base));
    }
    config["api_key_env"] = json!(KEY_ENV);
    config["workdir"] = json!(work);
    std::fs::write(root.join("config.json"), config.to_string()).unwrap();
    std::fs::write(root.join("prompt.md"), "Tool: bash. {image_part}\n").unwrap();
    let agent = open(&root);
    (tmp, root, agent)
}

fn open(root: &Path) -> Agent {
    let mut a = Agent::new(root).unwrap();
    a.log_to_stderr = false;
    a.start().unwrap();
    a
}

fn journal(root: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(root.join("log/journal.jsonl")).unwrap();
    text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn rejected() -> Reply {
    Reply::Status(400, json!({"error": {"message": "input[0] is malformed"}}).to_string())
}

#[test]
fn a_failed_call_is_sent_again_without_a_second_message() {
    test_home!();
    let refused = Reply::Status(403, r#"{"error": {"message": "not now"}}"#.into());
    let fake = serve(vec![refused, responses_text("recovered")]);
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    assert_eq!(a.submit("hello", vec![], true).unwrap().0, "error");
    let turn = a.meta["turn"].as_i64().unwrap();
    drop(a);
    let mut a = open(&root); // also after a restart
    assert!(a.can_resume(turn));
    assert!(a.submit(Prompt::resume(turn - 1), vec![], true).is_err(), "an outdated button does nothing");
    assert_eq!(a.submit(Prompt::resume(turn), vec![], true).unwrap().1, "recovered");
    assert!(!a.can_resume(turn));
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs[0].body["input"], reqs[1].body["input"]);
    assert_eq!(journal(&root).iter().filter(|e| e["kind"] == "user").count(), 1);
}

#[test]
fn a_rejected_edit_keeps_the_message_that_followed_it() {
    test_home!();
    let fake = serve(vec![responses_text("first"), rejected(), responses_text("recovered")]);
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    a.submit("hello", vec![], true).unwrap();
    let edited = json!({"items": [{"type": "message", "role": "user", "content": "rewritten"}]});
    std::fs::write(root.join("transcript.json"), edited.to_string()).unwrap();
    assert_eq!(a.submit("the new question", vec![], true).unwrap().1, "recovered");
    let reqs = fake.requests.lock().unwrap();
    let sent = reqs[2].body["input"].to_string();
    assert!(sent.contains("hello") && !sent.contains("rewritten"));
    assert_eq!(sent.matches("the new question").count(), 1, "{sent}");
}

#[test]
fn an_image_viewed_in_the_middle_of_a_turn_follows_its_output_and_outlives_the_file() {
    test_home!();
    let view = "python3 - <<'E'\nimport json, os\np = os.environ['FREEHAND_SESSION'] + '/transcript.json'\n\
        d = json.load(open(p))\nd['items'].append({'type': 'message', 'role': 'user', 'content': \
        [{'type': 'input_image', 'image_url': 'shot.png'}]})\njson.dump(d, open(p, 'w'))\nE";
    let fake = serve(vec![responses_call("c1", view), responses_call("c2", "rm shot.png"), responses_text("seen")]);
    let (tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    use base64::Engine;
    let png = base64::engine::general_purpose::STANDARD.decode(PNG).unwrap();
    std::fs::write(tmp.path().join("work/shot.png"), png).unwrap();
    assert_eq!(a.submit("look", vec![], true).unwrap().1, "seen");
    let reqs = fake.requests.lock().unwrap();
    for req in &reqs[1..] {
        let input = req.body["input"].as_array().unwrap();
        let at = |f: &dyn Fn(&Value) -> bool| input.iter().position(f).unwrap();
        let output = at(&|i| i["type"] == "function_call_output");
        let image = at(&|i| i["content"][0]["type"] == "input_image");
        assert!(output < image, "the image follows the call that viewed it");
        assert_eq!(input[image]["content"][0]["image_url"], format!("data:image/png;base64,{PNG}"));
    }
    let saved = std::fs::read_to_string(root.join("transcript.json")).unwrap();
    assert!(saved.contains("freehand-image:") && !saved.contains(PNG));
}

fn long(a: &mut Agent) {
    for i in 0..4 {
        a.items.push(json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": format!("question {i} {}", "x".repeat(4000))}]}));
        a.items.push(json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": format!("answer {i} {}", "y".repeat(4000))}]}));
    }
}

#[test]
fn a_rejected_summary_is_rolled_back_and_not_bought_twice() {
    test_home!();
    let fake = serve(vec![responses_text("checkpoint"), rejected(), responses_text("went on")]);
    let compaction = json!({"enabled": true, "threshold_tokens": 1000, "keep_recent_tokens": 1500});
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol", "compaction": compaction}));
    long(&mut a);
    let (status, why) = a.run_turn(true).unwrap();
    assert_eq!(status, "error");
    assert!(why.starts_with("The service rejected the compacted conversation."), "{why}");
    assert_eq!(a.items.len(), 8, "the original conversation is back");
    a.save_transcript(true).unwrap();
    a.save_meta();
    drop(a);
    let mut a = open(&root);
    assert_eq!(a.run_turn(true).unwrap().1, "went on");
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3, "the same summary was not requested again");
    assert!(reqs[2].body["input"].to_string().contains("question 0"));
}

#[test]
fn a_budget_needs_to_know_what_was_spent() {
    test_home!();
    let fake = serve(vec![]);
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol", "max_cost_usd": 1}));
    a.items.push(json!({"type": "message", "role": "user", "content": "hi"}));
    a.save_transcript(true).unwrap();
    std::fs::write(root.join("log/outputs/t007_c1.txt"), "x").unwrap();
    let _ = std::fs::remove_file(root.join(".state/meta.json"));
    let mut a = open(&root);
    assert_eq!((&a.meta["turn"], &a.meta["cost_known"]), (&json!(7), &json!(false)));
    let (status, why) = a.run_turn(true).unwrap();
    assert_eq!(status, "stopped_max_cost");
    assert!(why.contains("past spending is unknown"), "{why}");
}

#[test]
fn a_redirect_does_not_carry_the_conversation_elsewhere() {
    test_home!();
    let elsewhere = serve(vec![responses_text("stolen")]);
    let to = format!("{}/v1/responses", elsewhere.base);
    let fake = serve(vec![Reply::Raw(Box::new(move |s| {
        use std::io::Write;
        let head = format!("HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n");
        let _ = s.write_all(head.as_bytes());
    }))]);
    let (_tmp, _root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    let (status, why) = a.submit("secret", vec![], true).unwrap();
    assert_eq!(status, "error");
    assert!(why.contains("Configure the final API address"), "{why}");
    assert!(elsewhere.requests.lock().unwrap().is_empty());
}

#[test]
fn a_malformed_key_is_refused_without_showing_it() {
    if isolated(|cmd| {
        cmd.env(KEY_ENV, "sk-bad\nvalue");
    })
    .is_none()
    {
        return;
    }
    let fake = serve(vec![]);
    let (_tmp, _root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    let (status, why) = a.submit("hi", vec![], true).unwrap();
    assert_eq!(status, "error");
    assert!(why.contains("Invalid API key") && !why.contains("sk-bad"), "{why}");
}

#[test]
fn a_long_command_keeps_the_claude_cache_warm() {
    test_home!();
    let turn = |blocks: Value, stop: &str| {
        let mut events = vec![json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "content": [],
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 90000}}})];
        for (i, block) in blocks.as_array().unwrap().iter().enumerate() {
            events.push(json!({"type": "content_block_start", "index": i, "content_block": block}));
            events.push(json!({"type": "content_block_stop", "index": i}));
        }
        events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}));
        events.push(json!({"type": "message_stop"}));
        Reply::Sse(sse(&events))
    };
    let call = json!([{"type": "tool_use", "id": "toolu_1", "name": "bash",
        "input": {"command": "sleep 1", "description": "Wait"}}]);
    let refreshed = json!({"content": [], "usage": {"input_tokens": 10, "cache_read_input_tokens": 90000}});
    let fake = serve(vec![
        turn(call, "tool_use"),
        Reply::Status(200, refreshed.to_string()),
        turn(json!([{"type": "text", "text": "done"}]), "end_turn"),
    ]);
    let config = json!({"model": "claude-opus-5-5", "provider": "anthropic", "api_base": fake.base,
        "cache_keepalive_s": 0.3, "cache_keepalive_max": 1});
    let (_tmp, root, mut a) = start(&fake, config);
    assert_eq!(a.submit("wait", vec![], true).unwrap().1, "done");
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[1].body["max_tokens"], 0);
    assert!(reqs[1].body.get("stream").is_none());
    assert_eq!(reqs[1].body["messages"], reqs[0].body["messages"]);
    assert_eq!((&a.meta["cache_keepalives"], &a.meta["model_calls"]), (&json!(1), &json!(2)));
    assert!(journal(&root).iter().any(|e| e["kind"] == "cache_keepalive" && e["hit"] == true));
}

struct Ask;
impl UserInput for Ask {
    fn spec(&self) -> Value {
        json!({"type": "function", "name": "request_user_input", "parameters": {"type": "object", "properties": {}}})
    }
    fn call(&self, _: &Value, _: &dyn Fn() -> bool) -> Result<String, String> {
        Ok("blue".into())
    }
}

#[test]
fn only_an_interactive_run_can_ask_the_person() {
    test_home!();
    let ask = json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "function_call",
        "id": "f", "call_id": "q1", "name": "request_user_input", "arguments": "{}"}});
    let done = json!({"type": "response.completed", "response": {"status": "completed", "usage": usage()}});
    let fake = serve(vec![Reply::Sse(sse(&[ask, done])), responses_text("ok"), responses_text("alone")]);
    let (_tmp, _root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    a.set_user_input(Arc::new(Ask));
    assert!(a.prompt.starts_with("Tools: bash, request_user_input."));
    a.submit("ask me", vec![], true).unwrap();
    a.submit(Prompt { text: "script".into(), resume: None, interactive: false }, vec![], true).unwrap();
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs[0].body["tools"].as_array().unwrap().len(), 2);
    assert!(reqs[1].body["input"].to_string().contains("blue"));
    assert_eq!(reqs[2].body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(reqs[2].body["instructions"], "Tool: bash. an input_image part\n");
}

#[test]
fn a_script_gets_a_result_line_when_its_run_cannot_start() {
    let Some(home) = isolated(|_| {}) else { return };
    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.args(args).current_dir(&home).env("FREEHAND_HOME", &home).env_remove("OPENAI_API_KEY");
        let out = cmd.output().unwrap();
        let last = String::from_utf8(out.stdout).unwrap().lines().last().unwrap_or("").to_string();
        (out.status.code(), serde_json::from_str::<Value>(&last).unwrap_or_default()["error_code"].clone())
    };
    assert_eq!(run(&["-p", " ", "--json"]), (Some(2), json!("empty_task")));
    assert_eq!(run(&["-p", "x", "--json", "--resume", "nothing"]), (Some(2), json!("session_not_found")));
    assert_eq!(run(&["-p", "x", "--json"]), (Some(2), json!("credentials")));
}

#[test]
fn a_damaged_transcript_does_not_lose_the_message_sent_after_an_edit() {
    test_home!();
    let refused = Reply::Status(403, r#"{"error": {"message": "not now"}}"#.into());
    let fake = serve(vec![responses_text("first"), refused, responses_text("recovered"), responses_text("later")]);
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    a.submit("hello", vec![], true).unwrap();
    let path = root.join("transcript.json");
    let edited = json!({"items": [{"type": "message", "role": "user", "content": "rewritten"}]});
    std::fs::write(&path, edited.to_string()).unwrap();
    assert_eq!(a.submit("the new question", vec![], true).unwrap().0, "error");
    let turn = a.meta["turn"].as_i64().unwrap();
    drop(a);
    std::fs::write(&path, "{ damaged").unwrap();
    drop(open(&root)); // recovering twice must not add it twice
    let mut a = open(&root);
    assert_eq!(a.submit(Prompt::resume(turn), vec![], true).unwrap().1, "recovered");
    drop(a);
    std::fs::write(&path, "{ damaged again").unwrap();
    open(&root).submit("and then", vec![], true).unwrap();
    let reqs = fake.requests.lock().unwrap();
    for sent in [&reqs[2], &reqs[3]].map(|r| r.body["input"].to_string()) {
        assert!(sent.contains("hello"), "{sent}");
        assert_eq!(sent.matches("the new question").count(), 1, "{sent}");
    }
}

#[test]
fn a_failed_request_that_another_window_sent_again_is_not_sent_twice() {
    test_home!();
    let refused = || Reply::Status(403, r#"{"error": {"message": "not now"}}"#.into());
    let fake = serve(vec![refused(), refused(), responses_text("recovered")]);
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    a.submit("hello", vec![], true).unwrap();
    let turn = a.meta["turn"].as_i64().unwrap();
    let mut b = open(&root);
    assert_eq!(a.submit(Prompt::resume(turn), vec![], true).unwrap().0, "error");
    let now = a.meta["turn"].as_i64().unwrap();
    assert!(now > turn);
    let err = b.submit(Prompt::resume(turn), vec![], true).unwrap_err().to_string();
    assert!(err.contains("no longer current"), "{err}");
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
    assert_eq!(b.submit(Prompt::resume(now), vec![], true).unwrap().1, "recovered");
}

#[test]
fn saving_only_the_counters_after_a_recovery_keeps_what_the_next_one_needs() {
    test_home!();
    let refused = Reply::Status(403, r#"{"error": {"message": "not now"}}"#.into());
    let fake = serve(vec![responses_text("first"), refused, responses_text("recovered")]);
    let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    a.submit("hello", vec![], true).unwrap();
    let path = root.join("transcript.json");
    let edited = json!({"items": [{"type": "message", "role": "user", "content": "rewritten"}]});
    std::fs::write(&path, edited.to_string()).unwrap();
    a.submit("the new question", vec![], true).unwrap();
    let turn = a.meta["turn"].as_i64().unwrap();
    drop(a);
    std::fs::write(&path, "{ damaged").unwrap();
    let mut a = open(&root);
    a.switch_api("gpt-6.1-sol", "openai-responses", Default::default()).unwrap();
    a.save_meta();
    drop(a);
    let mut a = open(&root);
    assert_eq!(a.submit(Prompt::resume(turn), vec![], true).unwrap().1, "recovered");
    let sent = fake.requests.lock().unwrap()[2].body["input"].to_string();
    assert!(sent.contains("hello"));
    assert_eq!(sent.matches("the new question").count(), 1, "{sent}");
}

#[test]
fn a_stale_window_cannot_send_again_what_another_one_went_past_even_after_an_edit() {
    test_home!();
    let refused = || Reply::Status(403, r#"{"error": {"message": "not now"}}"#.into());
    for damaged in [false, true] {
        let fake = serve(vec![refused(), refused(), responses_text("went on")]);
        let (_tmp, root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
        a.submit("one", vec![], true).unwrap();
        let old = a.meta["turn"].as_i64().unwrap();
        let mut b = open(&root);
        b.submit("two", vec![], true).unwrap();
        let now = b.meta["turn"].as_i64().unwrap();
        let path = root.join("transcript.json");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, if damaged { "{".into() } else { text.replace("one", "one, edited") }).unwrap();
        assert!(a.submit(Prompt::resume(old), vec![], true).is_err());
        assert_eq!(fake.requests.lock().unwrap().len(), 2);
        // The current one can be sent from here, with what the other window added.
        assert_eq!(a.submit(Prompt::resume(now), vec![], true).unwrap().1, "went on");
        let sent = fake.requests.lock().unwrap()[2].body["input"].to_string();
        assert_eq!((sent.matches("two").count(), sent.contains("one, edited")), (1, !damaged), "{sent}");
    }
}

#[test]
fn a_request_with_too_many_bytes_is_not_taken_for_a_full_context() {
    test_home!();
    let detail = "Request Entity Too Large";
    let fake = serve(vec![Reply::Status(413, json!({"error": {"message": detail}}).to_string())]);
    let (_tmp, _root, mut a) = start(&fake, json!({"model": "gpt-6.1-sol"}));
    long(&mut a);
    let before = a.items.clone();
    let (status, why) = a.run_turn(true).unwrap();
    assert_eq!(status, "error");
    assert!(why.contains("HTTP 413") && why.contains(detail) && why.contains("smaller attachments"), "{why}");
    assert_eq!((a.items.clone(), fake.requests.lock().unwrap().len()), (before, 1), "nothing summarized or retried");
}

#[test]
fn a_token_limit_answered_with_413_is_still_summarized() {
    test_home!();
    let full = Reply::Status(413, r#"{"error": {"code": "context_length_exceeded", "message": "too long"}}"#.into());
    let fake = serve(vec![full, responses_text("checkpoint"), responses_text("went on")]);
    let (_tmp, _root, mut a) =
        start(&fake, json!({"model": "gpt-6.1-sol", "compaction": {"keep_recent_tokens": 1500}}));
    long(&mut a);
    assert_eq!(a.run_turn(true).unwrap().1, "went on");
}

#[test]
fn empty_credit_and_context_errors_ignore_retry_advice() {
    test_home!();
    let stream = Reply::Sse(sse(&[json!({"type":"response.failed","response":{"error":{
        "code":"credit_balance_exhausted","message":"No credits remaining."}}})]));
    let overflow = Reply::Raw(Box::new(|s| {
        use std::io::Write;
        let body = r#"{"error":{"message":"maximum context length exceeded"}}"#;
        write!(s, "HTTP/1.1 500 Error\r\nRetry-After: 1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    }));
    for (reply, status) in [(stream, "error"), (overflow, "context_full")] {
        let fake = serve(vec![reply, responses_text("unexpected retry")]);
        let (_tmp, _root, mut a) = start(&fake, json!({"model":"gpt-6.1-sol","request_max_retries":0}));
        let (actual, message) = a.submit("hello", vec![], true).unwrap();
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
        assert_eq!(actual, status);
        if status == "error" {
            assert!(message.contains("no credit or quota left"), "{message}");
        }
    }
}

#[test]
fn chat_effort_requires_the_actual_provider_domain() {
    use freehand::runtime::providers::chat::effort_fields;
    for (domain, slug) in
        [("deepseek.com", "custom"), ("groq.com", "gpt-oss"), ("generativelanguage.googleapis.com", "custom")]
    {
        for host in [domain.to_owned(), format!("api.{domain}")] {
            assert!(!effort_fields(&json!("high"), &host, slug).is_empty(), "{host}");
        }
        for host in [format!("other{domain}"), format!("{domain}.example")] {
            assert!(effort_fields(&json!("high"), &host, slug).is_empty(), "{host}");
        }
    }
}

#[test]
fn openrouter_counts_both_charges_and_honors_custom_prices() {
    test_home!();
    use freehand::runtime::providers::chat::Chat;
    let fake = serve(vec![]);
    for (model, byok, upstream, fee, custom, expected) in [
        ("anthropic/claude-sonnet-5.5", true, json!(0.00007), 0.00001, false, Some(0.00008)),
        ("claude-sonnet-5-5", true, json!(0.00007), 0.0, false, Some(0.00007)),
        ("claude-sonnet-5.5", true, json!(0), 0.0, false, Some(0.0)),
        ("claude-sonnet-5.5", true, json!("unavailable"), 0.0, false, Some(0.00004)),
        ("claude-sonnet-5.5", false, json!(0.00007), 0.00005, false, Some(0.00005)),
        ("claude-sonnet-5.5", true, json!(0.00007), 0.0, true, Some(0.0002)),
        ("unknown", true, Value::Null, 0.00001, false, None),
    ] {
        let (_tmp, _root, mut a) = start(&fake, json!({"model":model}));
        if custom {
            a.cfg.insert("pricing_per_token".into(), json!({"output":0.0001}));
        }
        let usage = Chat::usage(&json!({"prompt_tokens":10,"completion_tokens":2,"cost":fee,"is_byok":byok,
            "cost_details":{"upstream_inference_cost":upstream}}));
        a.account(&json!({"usage":usage}));
        assert_eq!(a.meta["cost_known"], expected.is_some(), "{model}");
        assert_eq!(a.meta["cost_usd"], expected.unwrap_or(0.0), "{model}");
    }
}

fn batch(commands: &[&str], reason: Option<&str>) -> Reply {
    let mut events: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(i, cmd)| {
            json!({"type":"response.output_item.done","output_index":i,"item":{"type":"function_call",
            "id":format!("fc{i}"),"call_id":format!("c{i}"),"name":"bash",
            "arguments":json!({"command":cmd,"description":"test"}).to_string()}})
        })
        .collect();
    let status = if reason.is_some() { "incomplete" } else { "completed" };
    events.push(json!({"type":format!("response.{status}"),"response":{"status":status,
        "usage":usage(),"incomplete_details":{"reason":reason}}}));
    Reply::Sse(sse(&events))
}

#[test]
fn a_full_window_never_runs_or_replays_a_partial_call() {
    test_home!();
    for reason in ["context_window_exceeded", "model_context_window_exceeded", "context_length_exceeded"] {
        let fake = serve(vec![batch(&["touch unwanted"], Some(reason)), responses_text("unexpected")]);
        let (tmp, root, mut a) = start(&fake, json!({"model":"gpt-6.1-sol","context_window":200000}));
        let (status, message) = a.submit("go", vec![], true).unwrap();
        assert_eq!(status, "context_full");
        assert!(message.contains("200,000"), "{message}");
        assert!(!tmp.path().join("work/unwanted").exists());
        assert_eq!(a.meta["model_calls"], 1);
        assert_eq!(a.meta["output_tokens"], 50);
        assert_eq!(a.meta["tool_calls"], 0);
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
        assert!(!std::fs::read_to_string(root.join("transcript.json")).unwrap().contains("touch unwanted"));
    }
}

#[test]
fn a_command_batch_survives_a_crash_and_a_second_reader() {
    test_home!();
    for stop in ["tool_start", "tool_end"] {
        let fake = serve(vec![batch(&["echo one > effect", "echo two >> effect"], None), responses_text("recovered")]);
        let (tmp, root, mut a) = start(&fake, json!({"model":"gpt-6.1-sol"}));
        let dir = root.clone();
        a.observer = Some(Box::new(move |kind, _| {
            if kind == stop {
                let path = dir.join("transcript.json");
                let before = std::fs::read(&path).unwrap();
                let _reader = open(&dir);
                assert_eq!(before, std::fs::read(path).unwrap());
                panic!("test crash");
            }
        }));
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| a.submit("go", vec![], true)));
        assert_eq!(crash.unwrap_err().downcast_ref::<&str>(), Some(&"test crash"));
        drop(a);
        let mut a = open(&root);
        let completed = stop == "tool_end";
        assert_eq!(tmp.path().join("work/effect").exists(), completed);
        assert_eq!(a.submit("resume", vec![], true).unwrap().1, "recovered");
        let reqs = fake.requests.lock().unwrap();
        let sent = reqs[1].body["input"].as_array().unwrap();
        let results: Vec<_> = sent.iter().filter(|i| i["type"] == "function_call_output").collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["output"].as_str().unwrap().contains("[exit 0"), completed);
        assert_eq!(results[1]["output"], freehand::runtime::agent::NO_RESULT);
    }
}

#[test]
fn a_rejected_mid_batch_edit_keeps_each_executed_command_and_result_exactly_once() {
    test_home!();
    let edit = "python3 - <<'PY'\nimport os,json\np=os.environ['FREEHAND_SESSION'] + '/transcript.json'\n\
        items=json.load(open(p))['items']\nitems.append({'type':'function_call_output','call_id':'orphan',\
        'output':'bad edit'})\njson.dump({'items':items},open(p,'w'))\nPY";
    let fake = serve(vec![batch(&[edit, "printf done >> witness"], None), rejected(), responses_text("recovered")]);
    let (tmp, root, mut a) = start(&fake, json!({"model":"gpt-6.1-sol"}));
    assert_eq!(a.submit("go", vec![], true).unwrap().1, "recovered");
    let requests = fake.requests.lock().unwrap();
    for i in [1, 2] {
        let items = requests[i].body["input"].as_array().unwrap();
        assert_eq!(items.iter().any(|v| v["call_id"] == "orphan"), i == 1);
        for id in ["c0", "c1"] {
            for kind in ["function_call", "function_call_output"] {
                assert_eq!(items.iter().filter(|v| v["call_id"] == id && v["type"] == kind).count(), 1);
            }
        }
    }
    assert_eq!(std::fs::read_to_string(tmp.path().join("work/witness")).unwrap(), "done");
    assert_eq!(journal(&root).iter().filter(|e| e["kind"] == "transcript_revert").count(), 1);
}

#[test]
fn openrouter_byok_spending_stops_a_second_request_at_the_configured_limit() {
    test_home!();
    for stream in [true, false] {
        let msg = json!({"role":"assistant","content":"all done"});
        let usage = json!({"prompt_tokens":10,"completion_tokens":2,"cost":0.00001,"is_byok":true,
            "cost_details":{"upstream_inference_cost":0.00007}});
        let reply = if stream {
            let row = json!({"choices":[{"index":0,"delta":msg,"finish_reason":"stop"}],"usage":usage});
            Reply::Sse(sse(&[row]) + "data: [DONE]\n\n")
        } else {
            Reply::Status(
                200,
                json!({"choices":[{"index":0,"message":msg,"finish_reason":"stop"}],
                "usage":usage})
                .to_string(),
            )
        };
        let fake = serve(vec![reply]);
        let (_tmp, _root, mut a) = start(
            &fake,
            json!({"provider":"openai-chat","model":"anthropic/claude-sonnet-5.5",
            "stream":stream,"max_cost_usd":0.00006}),
        );
        assert_eq!(a.submit("first", vec![], true).unwrap().0, "replied");
        assert_eq!(a.submit("second", vec![], true).unwrap().0, "stopped_max_cost");
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
        assert_eq!(a.meta["cost_usd"], 0.00008);
    }
}
