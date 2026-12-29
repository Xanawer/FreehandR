//! Run separately because these preferences are shared by every conversation.
mod common;
use common::*;
use freehand::{chat::Chat, session, util};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait(chat: &mut Chat) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while chat.busy() {
        chat.poll();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn native_communication_settings_are_shared_and_apply_after_the_running_turn() {
    let home = test_home!();
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().canonicalize().unwrap();
    let fake = serve(vec![responses_text("first"), responses_text("second")]);
    let cfg = json!({"session_titles":"off","api_base":format!("{}/v1",fake.base), "api_key_env":KEY_ENV,
        "model":"gpt-6.1-sol","progress_updates":true});
    util::write_json(&home.join("config.json"), &cfg).unwrap();
    session::set_trust(&cwd, true).unwrap();
    let mut chat = Chat::new_in(&cwd, true);
    assert!(chat.set_communication("api_base", false).is_err());
    chat.send("one", Arc::new(|| {})).unwrap();
    let mut other = Chat::new_in(&cwd, true);
    chat.set_communication("progress_updates", false).unwrap();
    assert_eq!(session::load_settings()["progress_updates"], false);
    wait(&mut chat);
    assert_eq!(chat.cfg["progress_updates"], false);
    // No session file is rewritten: the setting is read again wherever a conversation goes on.
    let path = chat.dir.clone().unwrap().join("config.json");
    assert_eq!(util::read_json(&path).unwrap()["progress_updates"], true);
    other.set_communication("next_question", true).unwrap();
    assert_eq!(Chat::open(chat.dir.as_deref().unwrap()).unwrap().cfg["next_question"], true);
    assert_eq!(Chat::new_in(&cwd, true).cfg["next_question"], true);
    chat.set_communication("next_question", false).unwrap();
    chat.set_communication("request_user_input", false).unwrap();
    assert_eq!((&chat.cfg["next_question"], &chat.cfg["request_user_input"]), (&json!(false), &json!(false)));
    chat.send("two", Arc::new(|| {})).unwrap();
    wait(&mut chat);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].body.to_string().contains("## Progress updates"));
    assert!(!requests[1].body.to_string().contains("## Progress updates"));
    let tools = |n: usize| requests[n].body["tools"].as_array().unwrap().len();
    assert_eq!((tools(0), tools(1)), (2, 1), "the model can no longer ask");
    assert_eq!(session::load_settings()["api_base"], cfg["api_base"]);
}
