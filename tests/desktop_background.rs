//! Exercise the native window's lifetime without a display or a real provider. The sending process exits while
//! a command is still blocked; the fake model must finish that exact turn, not receive a resubmission.
#![cfg(feature = "gui")]
mod common;

use common::*;
use freehand::chat::{Chat, Draft};
use freehand::{session, util};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn until(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(15), "timed out waiting for the background turn");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn close_does_not_cancel_or_resend_a_background_turn() {
    let Some(home) = isolated(|cmd| {
        cmd.env("FREEHAND_WEB_BUILD", "test-native");
    }) else {
        return;
    };
    if let Ok(work) = std::env::var("FH_TEST_DESKTOP_SENDER") {
        let mut chat = Chat::new_in(Path::new(&work), true);
        chat.send_desktop(&Draft::plain("start"), Arc::new(|| {}), true).unwrap();
        until(|| {
            chat.poll();
            Path::new(&work).join("working").exists()
        });
        assert!(chat.busy());
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let fake = serve(vec![
        responses_call("c1", "touch working; for i in {1..200}; do test -e resume && break; sleep .05; done"),
        responses_text("Finished in the background."),
        responses_call("c2", "sleep 30"),
        responses_text("Local turn."),
    ]);
    let cfg = json!({"session_titles":"off", "model":"gpt-6.1-sol", "api_base":format!("{}/v1",fake.base),
        "api_key_env":KEY_ENV});
    util::write_json(&home.join("config.json"), &cfg).unwrap();
    let server = Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["web", "--background"])
        .env("FREEHAND_WEB_IDLE_S", "3")
        .output()
        .unwrap();
    assert!(server.status.success());
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("FH_TEST_DESKTOP_SENDER", work.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    let dir = session::all_sessions().remove(0).path;
    std::fs::write(work.path().join("resume"), "").unwrap();
    until(|| fake.requests.lock().unwrap().len() == 2);
    until(|| util::read_json(&dir.join(".state/workbench.json")).is_ok_and(|v| v["outcome"] == "replied"));
    assert_eq!(Chat::open(&dir).unwrap().conv.last_reply(), Some("Finished in the background."));
    assert_eq!(fake.requests.lock().unwrap().len(), 2);

    let notify = || -> freehand::chat::Notify { Arc::new(|| {}) };
    let mut chat = Chat::open_desktop(&dir, notify()).unwrap();
    chat.send_desktop(&Draft::plain("another"), notify(), true).unwrap();
    until(|| {
        chat.poll();
        matches!(chat.conv.entries.last(), Some(freehand::conversation::Entry::Work(w)) if w.commands() > 0)
    });
    drop(chat);
    let mut reopened = Chat::open_desktop(&dir, notify()).unwrap();
    assert!(reopened.busy());
    let picture = freehand::chat::Attachment::image("a.gif", b"GIF89atest".to_vec()).unwrap();
    let follow_up = Draft { text: "wait for this".into(), files: vec![picture] };
    reopened.send_desktop(&follow_up, notify(), false).unwrap();
    assert_eq!(reopened.queued.len(), 1);
    reopened.set_communication("progress_updates", false, true).unwrap();
    reopened.stop();
    until(|| {
        reopened.poll();
        !reopened.busy()
    });
    assert_eq!(util::read_json(&dir.join(".state/workbench.json")).unwrap()["outcome"], "interrupted");
    let mut returned = Draft::default();
    reopened.restore(&mut returned);
    assert_eq!(returned, follow_up);
    assert_eq!(reopened.cfg["progress_updates"], false);
    assert_eq!(reopened.pending_communication("progress_updates"), None);
    assert_eq!(fake.requests.lock().unwrap().len(), 3);
    reopened.send_desktop(&Draft::plain("regular"), notify(), false).unwrap();
    until(|| {
        reopened.poll();
        !reopened.busy()
    });
    assert_eq!(reopened.conv.last_reply(), Some("Local turn."));
}

#[test]
fn ongoing_chat_remembers_a_background_model_change_after_the_window_closes() {
    let Some(home) = isolated(|cmd| {
        cmd.env("FREEHAND_WEB_BUILD", "test-native-switch");
    }) else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let fake = serve(vec![
        responses_call("switch", "touch waiting; for i in {1..200}; do test -e resume && break; sleep .05; done"),
        responses_text("First answer."),
        responses_text("Second answer."),
    ]);
    let cfg =
        json!({"session_titles":"off","model":"first","api_base":format!("{}/v1",fake.base),"api_key_env":KEY_ENV});
    util::write_json(&home.join("config.json"), &cfg).unwrap();
    let server = Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["web", "--background"])
        .env("FREEHAND_WEB_IDLE_S", "3")
        .output()
        .unwrap();
    assert!(server.status.success());
    let mut chat = Chat::new_in(work.path(), true);
    chat.send_desktop(&Draft::plain("start"), Arc::new(|| {}), true).unwrap();
    until(|| work.path().join("waiting").exists());
    let dir = chat.dir.clone().unwrap();
    chat.set_model("second").unwrap();
    drop(chat);
    std::fs::write(work.path().join("resume"), "").unwrap();
    until(|| util::read_json(&dir.join(".state/workbench.json")).is_ok_and(|v| v["outcome"] == "replied"));
    let mut reopened = Chat::open_desktop(&dir, Arc::new(|| {})).unwrap();
    until(|| {
        reopened.poll();
        !reopened.busy()
    });
    assert_eq!(reopened.model(), "second");
    reopened.send_desktop(&Draft::plain("continue"), Arc::new(|| {}), true).unwrap();
    until(|| {
        reopened.poll();
        !reopened.busy()
    });
    assert_eq!(reopened.conv.last_reply(), Some("Second answer."));
    let req = fake.requests.lock().unwrap();
    assert_eq!(req[1].body["model"], "first");
    assert_eq!(req[2].body["model"], "second");
    assert_eq!(session::load_settings()["model"], "first");
}

#[test]
fn a_question_reaches_the_window_from_a_local_and_from_a_background_turn() {
    let Some(home) = isolated(|cmd| {
        cmd.env("FREEHAND_WEB_BUILD", "test-native-questions");
    }) else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let ask = |wait: bool| json!({"wait": wait, "questions": [{"title": "Which colour?", "options": ["Red", "Blue"]}]});
    let fake = serve(vec![
        responses_ask("q1", ask(true)),
        responses_text("Local."),
        responses_ask("q2", ask(true)),
        responses_text("Service."),
        responses_ask("q3", ask(false)),
        responses_call("c", "sleep 1"),
        responses_text("Asked."),
        responses_text("Got it."),
    ]);
    let cfg = json!({"session_titles":"off","model":"gpt-6.1-sol","api_base":format!("{}/v1",fake.base),
        "api_key_env":KEY_ENV});
    util::write_json(&home.join("config.json"), &cfg).unwrap();
    let server = Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["web", "--background"])
        .env("FREEHAND_WEB_IDLE_S", "3")
        .output()
        .unwrap();
    assert!(server.status.success());
    let quiet = || Arc::new(|| {});
    let mut chat = Chat::new_in(work.path(), true);
    for (background, reply) in [(false, "Local."), (true, "Service.")] {
        chat.send_desktop(&Draft::plain("choose"), quiet(), background).unwrap();
        until(|| {
            chat.poll();
            !chat.questions().is_empty()
        });
        let request = chat.questions()[0].clone();
        assert_eq!((&request["wait"], chat.answers(&request).len()), (&json!(true), 1));
        chat.answer(request["id"].as_str().unwrap(), Some(vec!["Blue".into()]), quiet()).unwrap();
        until(|| {
            chat.poll();
            !chat.busy()
        });
        assert_eq!(chat.conv.last_reply(), Some(reply));
        assert!(chat.questions().is_empty());
        let shown = format!("{:?}", chat.conv.entries);
        assert!(shown.contains("Asked: Which colour?") && shown.contains("Which colour? → Blue"), "{shown}");
    }
    // A question with a draft outlives its turn. The answer then starts the next one.
    chat.send_desktop(&Draft::plain("later"), quiet(), true).unwrap();
    until(|| {
        chat.poll();
        !chat.questions().is_empty()
    });
    let request = chat.questions()[0].clone();
    chat.answers(&request)[0] = "Green".into();
    until(|| {
        chat.poll();
        !chat.busy()
    });
    assert_eq!(chat.questions().len(), 1);
    let answers = chat.answers(&request).clone();
    chat.answer(request["id"].as_str().unwrap(), Some(answers), quiet()).unwrap();
    until(|| {
        chat.poll();
        !chat.busy()
    });
    assert_eq!(chat.conv.last_reply(), Some("Got it."));
    let shown = format!("{:?}", chat.conv.entries);
    assert!(shown.contains("Which colour?\\nGreen") && !shown.contains("Reply to"), "{shown}");
}

#[test]
fn the_window_takes_back_only_its_own_message() {
    let Some(home) = isolated(|cmd| {
        cmd.env("FREEHAND_WEB_BUILD", "test-native-returns");
    }) else {
        return;
    };
    let work = tempfile::tempdir().unwrap();
    let ask = json!({"wait": true, "questions": [{"title": "Go on?"}]});
    let fake = serve(vec![responses_ask("q", ask)]);
    let cfg = json!({"session_titles":"off","model":"gpt-6.1-sol","api_base":format!("{}/v1",fake.base),
        "api_key_env":KEY_ENV});
    util::write_json(&home.join("config.json"), &cfg).unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_freehand"));
    let server = server.args(["web", "--background"]).env("FREEHAND_WEB_IDLE_S", "3").output().unwrap();
    assert!(server.status.success());
    let quiet = || Arc::new(|| {});
    let mut chat = Chat::new_in(work.path(), true);
    chat.send_desktop(&Draft::plain("start"), quiet(), true).unwrap();
    until(|| {
        chat.poll();
        !chat.questions().is_empty()
    });
    let info = util::read_json(&home.join("web.json")).unwrap();
    let (base, token) = info["url"].as_str().unwrap().split_once("/?token=").unwrap();
    let id = chat.dir.as_ref().unwrap().file_name().unwrap().to_string_lossy().into_owned();
    let path = format!("{base}/api/sessions/{id}");
    let auth = format!("Bearer {token}");
    let gif = "R0lGODlhAQABAAAAADs=";
    let theirs = json!({"text":"look here","mode":"steer","images":[{"name":"theirs.gif","data":gif}]});
    ureq::post(&format!("{path}/message"))
        .set("Authorization", &auth)
        .set("Content-Type", "application/json")
        .send_string(&theirs.to_string())
        .unwrap();
    chat.send_desktop(&Draft::plain("look here"), quiet(), true).unwrap();
    chat.stop();
    until(|| {
        chat.poll();
        !chat.busy()
    });
    let mut draft = Draft::default();
    chat.restore(&mut draft);
    assert_eq!((draft.text.as_str(), draft.files.len()), ("look here", 0));
    let read = || {
        let text = ureq::get(&path).set("Authorization", &auth).call().unwrap().into_string().unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["returned"].clone()
    };
    until(|| read()[0]["texts"].as_array().is_some_and(|texts| texts.len() == 1));
    assert_eq!((&read()[0]["texts"], &read()[0]["images"][0]["name"]), (&json!(["look here"]), &json!("theirs.gif")));
}
