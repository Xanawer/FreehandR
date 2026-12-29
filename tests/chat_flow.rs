//! The conversation the window shows (freehand::chat), driven against a fake model server on 127.0.0.1: a turn in a
//! worker thread, a message queued while the model works, Stop, and the same conversation read back from the files.

mod common;

use common::*;
use freehand::chat::Chat;
use freehand::conversation::{Entry, Step};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn chat_home(home: std::path::PathBuf) {
    freehand::util::write_json(&home.join("config.json"), &json!({"session_titles":"off"})).unwrap();
}

fn overrides(fake: &Fake) -> Map<String, Value> {
    let v = json!({"api_base": format!("{}/v1", fake.base), "api_key_env": KEY_ENV, "model": "gpt-6.1-sol",
                   "reasoning_effort": "low"});
    v.as_object().unwrap().clone()
}

fn new_chat(fake: &Fake) -> (tempfile::TempDir, Chat) {
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().canonicalize().unwrap();
    freehand::session::set_trust(&cwd, true).unwrap();
    let chat = Chat::new_with(&cwd, true, overrides(fake));
    (work, chat)
}

fn wait(chat: &mut Chat) {
    let t0 = Instant::now();
    while chat.busy() {
        chat.poll();
        assert!(t0.elapsed() < Duration::from_secs(20), "the turn did not end");
        std::thread::sleep(Duration::from_millis(20));
    }
    chat.poll();
}

fn wait_for_command(chat: &mut Chat) {
    let start = Instant::now();
    loop {
        chat.poll();
        if chat.conv.entries.iter().any(|e| matches!(e, Entry::Work(w) if w.commands() > 0)) {
            return;
        }
        assert!(chat.busy() && start.elapsed() < Duration::from_secs(20), "command did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn nothing() -> freehand::chat::Notify {
    Arc::new(|| {})
}

/// The conversation without the times of each work block, which differ between the live turn and its journal.
fn untimed(entries: &[Entry]) -> Vec<Entry> {
    entries
        .iter()
        .map(|e| match e {
            Entry::Work(w) => {
                let mut w = w.clone();
                w.started = 0.0;
                w.ended = Some(0.0);
                Entry::Work(w)
            }
            other => other.clone(),
        })
        .collect()
}

#[test]
fn a_message_runs_a_turn_and_the_session_is_created() {
    chat_home(test_home!());
    let fake = serve(vec![responses_call("c1", "echo hi"), responses_text("All done.")]);
    let (_work, mut chat) = new_chat(&fake);
    assert!(chat.dir.is_none(), "no session before the first message");
    chat.send("say hi", nothing()).unwrap();
    assert!(chat.busy());
    wait(&mut chat);

    let dir = chat.dir.clone().expect("the first message created the session");
    assert!(dir.join("messages.json").is_file());
    assert_eq!(chat.title, "say hi");
    assert!(chat.status.starts_with("gpt-6.1-sol · low · context 1.0K"), "{}", chat.status);
    let e = &chat.conv.entries;
    assert_eq!(e[0], Entry::User { text: "say hi".into(), queued: false, shared: false });
    let Entry::Work(w) = &e[1] else { panic!("{e:?}") };
    assert!(matches!(&w.steps[0], Step::Command { command, output, status: Some(st), .. }
        if command == "echo hi" && output == "hi" && st.starts_with("exit 0")));
    assert_eq!(e[2], Entry::Reply("All done.".into()));
    assert_eq!(e.len(), 3);

    let reqs = fake.requests.lock().unwrap().clone();
    let first = reqs[0].body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(first.starts_with("<context>") && first.ends_with("say hi"), "the first message carries the context");

    // the same conversation, read back from the session's files
    let again = Chat::open(&dir).unwrap();
    assert_eq!(untimed(&again.conv.entries), untimed(e));
    assert_eq!(again.title, "say hi");
    assert_eq!(again.model(), "gpt-6.1-sol");
}

#[test]
fn the_context_meter_follows_a_running_turn_and_a_reopened_session() {
    chat_home(test_home!());
    let fake = serve(vec![responses_call("call_1", "sleep 1"), responses_text("done")]);
    let (_work, mut chat) = new_chat(&fake);
    assert_eq!((chat.context.tokens, chat.context.share()), (0, None));
    chat.send("go", nothing()).unwrap();
    wait_for_command(&mut chat);
    assert!(chat.busy());
    assert_eq!((chat.context.tokens, chat.context.input), (1000, 1000));
    assert_eq!(chat.context.share(), Some(1000. / chat.context.window.unwrap() as f64));
    wait(&mut chat);
    assert_eq!((chat.context.tokens, chat.context.input, chat.context.output), (1000, 2000, 100));
    assert_eq!(Chat::open(chat.dir.as_ref().unwrap()).unwrap().context, chat.context);
}

#[test]
fn a_message_sent_while_the_model_works_is_delivered_to_it() {
    chat_home(test_home!());
    let fake = serve(vec![responses_call("c1", "sleep 1"), responses_text("Saw both.")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("start", nothing()).unwrap();
    wait_for_command(&mut chat);
    chat.send("also this", nothing()).unwrap();
    assert_eq!(chat.queued, vec!["also this".to_string()]);
    wait(&mut chat);

    assert!(chat.queued.is_empty());
    let e = &chat.conv.entries;
    assert!(e.contains(&Entry::User { text: "also this".into(), queued: true, shared: false }), "{e:?}");
    assert_eq!(e.last(), Some(&Entry::Reply("Saw both.".into())));
    let reqs = fake.requests.lock().unwrap().clone();
    let second = reqs[1].body["input"].to_string();
    assert!(second.contains("also this"), "the queued message went to the model");
}

#[test]
fn stop_ends_the_turn_and_the_conversation_goes_on() {
    chat_home(test_home!());
    let fake = serve(vec![responses_call("c1", "sleep 30"), responses_text("Fine.")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("wait long", nothing()).unwrap();
    wait_for_command(&mut chat);
    chat.send("never forward this", nothing()).unwrap();
    let t0 = Instant::now();
    chat.stop();
    wait(&mut chat);
    assert!(t0.elapsed() < Duration::from_secs(10), "the command was killed");
    let e = &chat.conv.entries;
    let Entry::Work(w) = &e[1] else { panic!("{e:?}") };
    assert!(matches!(&w.steps[0], Step::Command { status: Some(s), .. } if s == "stopped" || s.contains("exit")));
    assert!(matches!(e.last(), Some(Entry::Note { text, error: false }) if text.starts_with("Interrupted")));

    let marker = freehand::util::read_json(&chat.dir.as_ref().unwrap().join(".state/workbench.json")).unwrap();
    assert_eq!(marker["outcome"], "interrupted");
    assert!(marker["turn_id"].is_null());
    assert_eq!(chat.unsent, ["never forward this"]);
    chat.send("never mind", nothing()).unwrap();
    wait(&mut chat);
    assert_eq!(chat.conv.entries.last(), Some(&Entry::Reply("Fine.".into())));
    assert!(!fake.requests.lock().unwrap()[1].body["input"].to_string().contains("never forward this"));
}

#[test]
fn model_and_effort_chosen_before_the_first_message_are_used() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("ok")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.set_model("gpt-6.1-terra").unwrap();
    chat.set_effort("high").unwrap();
    assert_eq!((chat.model(), chat.effort()), ("gpt-6.1-terra".into(), "high".into()));
    assert!(chat.set_effort("extreme").is_err());
    chat.send("go", nothing()).unwrap();
    wait(&mut chat);
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].body["model"], "gpt-6.1-terra");
    assert_eq!(reqs[0].body["reasoning"]["effort"], "high");
    chat.set_effort("medium").unwrap();
    assert_eq!(chat.effort(), "medium", "an open session changes too");
}

#[test]
fn a_conversation_in_no_folder_gets_a_workspace_of_its_own() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("Done.")]);
    let mut chat = Chat::new_loose(overrides(&fake));
    chat.send("hello", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.clone().expect("the first message created the session");
    let info: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("session.json")).unwrap()).unwrap();
    assert_eq!(info["project"], Value::Null, "{info}");
    let workspace = freehand::runtime::auth::home().join("workspaces").join(dir.file_name().unwrap());
    assert_eq!(info["cwd"].as_str().unwrap(), workspace.canonicalize().unwrap().to_string_lossy());
    assert_eq!(chat.cwd, workspace.canonicalize().unwrap());
    assert_eq!(info["interactive"], json!(true));
}

#[test]
fn messages_after_the_last_model_call_start_the_next_turn_in_order() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("first reply"), responses_text("second reply")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("one", nothing()).unwrap();
    let start = Instant::now();
    while fake.requests.lock().unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(8));
        std::thread::sleep(Duration::from_millis(10));
    }
    chat.send("two", nothing()).unwrap();
    chat.send("three", nothing()).unwrap();
    wait(&mut chat);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let items = requests[1].body["input"].as_array().unwrap();
    assert_eq!(items[items.len() - 2]["content"][0]["text"], "two");
    assert_eq!(items.last().unwrap()["content"][0]["text"], "three");
    assert_eq!(chat.conv.entries.last(), Some(&Entry::Reply("second reply".into())));
}

#[test]
fn fork_keeps_regular_command_output_and_skips_symbolic_links() {
    chat_home(test_home!());
    let fake = serve(vec![responses_call("c1", "echo result"), responses_text("done")]);
    let (work, mut chat) = new_chat(&fake);
    chat.send("one", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.as_ref().unwrap();
    std::fs::create_dir_all(dir.join("images")).unwrap();
    let private = work.path().join("outside");
    std::fs::write(&private, "unrelated").unwrap();
    std::os::unix::fs::symlink(&private, dir.join("images/unrelated")).unwrap();
    let other = freehand::session::fork(dir).unwrap();
    let branch = Chat::open(&other).unwrap();
    assert_eq!(untimed(&branch.conv.entries), untimed(&chat.conv.entries));
    assert!(!other.join("images/unrelated").exists());
}

#[test]
fn a_fork_at_a_past_message_uses_the_same_cut_in_the_journal_and_the_transcript() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("one"), responses_text("two")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("first", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.clone().unwrap();
    let kept = freehand::session::transcript_items(&dir);
    chat.send("second", nothing()).unwrap();
    wait(&mut chat);
    let messages = [json!({"text":"first","index":0})];
    let other = freehand::session::fork_at(&dir, kept.clone(), Some(&messages), Some(1)).unwrap();
    let branch = Chat::open(&other).unwrap();
    assert_eq!(branch.conv.last_reply(), Some("one"));
    assert_eq!(freehand::session::transcript_items(&other), kept);
    assert_eq!(freehand::util::read_json(&other.join("messages.json")).unwrap(), json!(messages));
    assert_eq!(Chat::open(&dir).unwrap().conv.last_reply(), Some("two"));
    assert!(freehand::session::transcript_items(&dir).len() > kept.len());
}

#[test]
fn the_desktop_sends_an_image_and_replays_it_in_a_resumed_chat() {
    chat_home(test_home!());
    use freehand::chat::{Attachment, Draft};
    let fake = serve(vec![responses_text("![Plot](plot.png)")]);
    let (_work, mut chat) = new_chat(&fake);
    let data = b"\x89PNG\r\n\x1a\nimage";
    let picture = Attachment::image("plot.png", data.to_vec()).unwrap();
    let draft = Draft { text: String::new(), files: vec![picture] };
    chat.send_draft(&draft, nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.as_ref().unwrap();
    let prompt = std::fs::read_to_string(dir.join("prompt.md")).unwrap();
    assert!(prompt.contains("## Displaying images"));
    assert!(prompt.ends_with(freehand::session::INTERACTIVE_NOTE));
    let sent = &fake.requests.lock().unwrap()[0].body;
    assert!(sent["instructions"].as_str().unwrap().contains("## Displaying images"));
    let parts = &sent["input"][0]["content"];
    assert!(parts[0]["text"].as_str().unwrap().ends_with("(see the image)"));
    assert_eq!(parts[1], freehand::runtime::images::image_part(data).unwrap());
    assert_eq!(chat.conv.pictures[&0], [dir.join("images/0001.png")]);
    assert_eq!(std::fs::read(&chat.conv.pictures[&0][0]).unwrap(), data);
    let reopened = Chat::open(dir).unwrap();
    assert_eq!(chat.conv.pictures, reopened.conv.pictures);
    assert_eq!(untimed(&chat.conv.entries), untimed(&reopened.conv.entries));
}

#[test]
fn images_sent_during_a_turn_are_only_saved_on_delivery_and_stay_with_their_entry() {
    chat_home(test_home!());
    use freehand::chat::{Attachment, Draft};
    let fake = serve(vec![responses_call("test", "sleep 1"), responses_text("Got it.")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("start", nothing()).unwrap();
    wait_for_command(&mut chat);
    let data = b"GIF89asecond";
    let picture = Attachment::image("more.gif", data.to_vec()).unwrap();
    chat.send_draft(&Draft { text: "another".into(), files: vec![picture] }, nothing()).unwrap();
    wait(&mut chat);
    let saved = &chat.conv.pictures;
    let index = chat.conv.entries.iter().position(|e| matches!(e, Entry::User { queued: true, .. })).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(std::fs::read(&saved[&index][0]).unwrap(), data);
    assert_eq!(*saved, Chat::open(chat.dir.as_ref().unwrap()).unwrap().conv.pictures);
    let seen = fake.requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let message = seen[1].body["input"].as_array().unwrap().last().unwrap();
    assert_eq!(message["content"][1], freehand::runtime::images::image_part(data).unwrap());
}

#[test]
fn a_stopped_turn_returns_an_entire_queued_draft_without_leaving_a_picture_on_disk() {
    chat_home(test_home!());
    use freehand::chat::{Attachment, Draft};
    let fake = serve(vec![responses_call("test", "sleep 30")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("start", nothing()).unwrap();
    wait_for_command(&mut chat);
    let img = Attachment::image("x.gif", b"GIF89asample".to_vec()).unwrap();
    let path = Attachment::Local("folder/data file.pdf".into());
    let draft = Draft { text: "next".into(), files: vec![img, path] };
    chat.send_draft(&draft, nothing()).unwrap();
    chat.stop();
    wait(&mut chat);
    let mut restored = Draft::default();
    chat.restore(&mut restored);
    assert_eq!(restored, draft);
    assert!(!chat.dir.as_ref().unwrap().join("images").exists());
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn attachments_waiting_after_the_last_model_call_start_a_new_turn_once() {
    chat_home(test_home!());
    use freehand::chat::{Attachment, Draft};
    let fake = serve(vec![responses_text("first reply"), responses_text("second reply")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("one", nothing()).unwrap();
    let start = Instant::now();
    while fake.requests.lock().unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(8));
        std::thread::sleep(Duration::from_millis(10));
    }
    let data = b"GIF89asample";
    let img = Attachment::image("queued.gif", data.to_vec()).unwrap();
    chat.send_draft(&Draft { text: "second".into(), files: vec![img] }, nothing()).unwrap();
    wait(&mut chat);
    assert_eq!(chat.conv.pictures.len(), 1);
    assert_eq!(chat.conv.pictures, Chat::open(chat.dir.as_ref().unwrap()).unwrap().conv.pictures);
    let seen = fake.requests.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let message = seen[1].body["input"].as_array().unwrap().last().unwrap();
    assert_eq!(message["content"][1], freehand::runtime::images::image_part(data).unwrap());
}

#[test]
fn a_busy_session_returns_the_whole_draft_without_showing_it_as_accepted() {
    chat_home(test_home!());
    use freehand::chat::{Attachment, Draft};
    let fake = serve(vec![responses_text("first reply"), responses_text("second reply")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("one", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.as_ref().unwrap().clone();
    let lock = freehand::util::FileLock::exclusive(&dir.join(".state/session.lock")).unwrap();
    let img = Attachment::image("second.gif", b"GIF89asample".to_vec()).unwrap();
    let draft = Draft { text: "blocked".into(), files: vec![img] };
    chat.send_draft(&draft, nothing()).unwrap();
    wait(&mut chat);
    let mut restored = Draft::default();
    chat.restore(&mut restored);
    assert_eq!(restored, draft);
    assert!(!dir.join("images").exists());
    assert!(chat.conv.pictures.is_empty());
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    assert!(matches!(chat.conv.entries.last(), Some(Entry::Note { error: true, .. })));
    let shown = &chat.conv.entries[..chat.conv.entries.len() - 1];
    assert_eq!(untimed(shown), untimed(&Chat::open(&dir).unwrap().conv.entries));
    drop(lock);
    chat.send_draft(&restored, nothing()).unwrap();
    wait(&mut chat);
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
    assert_eq!(chat.conv.pictures.len(), 1);
    assert_eq!(chat.conv.entries.iter().filter(|e| matches!(e, Entry::User { .. })).count(), 2);
}

#[test]
fn continuing_after_another_window_adds_a_turn_refreshes_the_display_and_the_model_input() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("one"), responses_text("two"), responses_text("three")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("first", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.as_ref().unwrap().clone();
    let mut second = Chat::open(&dir).unwrap();
    second.send("from another window", nothing()).unwrap();
    wait(&mut second);
    chat.send("back here", nothing()).unwrap();
    wait(&mut chat);
    let requests = fake.requests.lock().unwrap();
    let input = requests[2].body["input"].as_array().unwrap();
    assert!(input.iter().any(|item| item["content"][0]["text"] == "from another window"));
    assert_eq!(untimed(&chat.conv.entries), untimed(&Chat::open(&dir).unwrap().conv.entries));
}

#[test]
fn desktop_turns_leave_browser_activity_and_checkpoint_metadata_and_rejection_keeps_it() {
    chat_home(test_home!());
    use freehand::util;
    let fake = serve(vec![responses_call("cmd", "echo one > note.md"), responses_text("done")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("write a note", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.as_ref().unwrap().clone();
    let path = dir.join(".state/workbench.json");
    let marker = util::read_json(&path).unwrap();
    assert_eq!(marker["outcome"], "replied");
    assert_eq!(marker["summary"], "");
    assert_eq!(marker["turn_id"].as_str().unwrap().len(), 32);
    let history = freehand::export::timeline(&dir);
    let change = history.iter().find(|item| item["kind"] == "changes").unwrap();
    assert_eq!(change["files"][0]["path"], "note.md");
    let snapshots = util::read_json(&dir.join("snapshots.json")).unwrap();
    assert_eq!(snapshots[0]["commit"], change["commit"]);
    assert_eq!(snapshots[0]["end"], change["to"]);
    let _lock = util::FileLock::exclusive(&dir.join(".state/session.lock")).unwrap();
    chat.send("do more", nothing()).unwrap();
    wait(&mut chat);
    assert_eq!(util::read_json(&path).unwrap(), marker);
}

#[test]
fn desktop_restores_only_a_confirmed_preview_and_notifies_the_next_turn() {
    chat_home(test_home!());
    use freehand::chat::UndoReview;
    use freehand::snapshots::Snapshots;
    use freehand::util;
    use std::fs;
    let fake = serve(vec![
        responses_call("write", "printf changed > a; printf created > b"),
        responses_text("updated"),
        responses_text("confirmed"),
    ]);
    let (work, mut chat) = new_chat(&fake);
    let a = work.path().join("a");
    let b = work.path().join("b");
    fs::write(&a, "initial").unwrap();
    chat.send("change both", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.clone().unwrap();
    let folder = Snapshots::new(&dir, work.path());
    let entry = folder.last().unwrap();
    let id = entry["commit"].as_str().unwrap();
    let diff = folder.diff(id, None, 1000, &[]).unwrap();
    let to = diff["to"].as_str().unwrap();
    let preview = |file| UndoReview::prepare(&dir, work.path(), id, to, file);
    let pending = preview(Some("a")).unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "changed");
    fs::write(&a, "my later edit").unwrap();
    assert!(chat.accept_undo(pending).is_err());
    assert!(preview(Some("a")).is_err());
    assert!(preview(None).is_err());
    assert_eq!(fs::read_to_string(&a).unwrap(), "my later edit");
    fs::write(&a, "changed").unwrap();
    let first = preview(Some("a")).unwrap();
    let _lock = util::FileLock::exclusive(&dir.join(".state/session.lock")).unwrap();
    assert!(chat.accept_undo(first).is_err());
    drop(_lock);
    let next = preview(Some("a")).unwrap();
    let other = dir.with_file_name(uuid::Uuid::new_v4().simple().to_string());
    fs::create_dir_all(other.join(".state")).unwrap();
    util::write_json(&other.join("config.json"), &json!({"workdir":work.path()})).unwrap();
    let _other = util::FileLock::exclusive(&other.join(".state/session.lock")).unwrap();
    assert!(chat.accept_undo(next).is_err());
    drop(_other);
    assert_eq!(chat.accept_undo(preview(Some("a")).unwrap()).unwrap(), 1);
    assert_eq!(fs::read_to_string(&a).unwrap(), "initial");
    assert_eq!(fs::read_to_string(&b).unwrap(), "created");
    assert_eq!(folder.entries().len(), 1);
    assert_eq!(chat.accept_undo(preview(None).unwrap()).unwrap(), 1);
    assert!(!b.exists());
    assert!(folder.entries().is_empty());
    let marker = util::read_json(&dir.join(".state/workbench.json")).unwrap();
    assert!(marker.get("turn_id").is_none());
    chat.send("check", nothing()).unwrap();
    wait(&mut chat);
    let req = &fake.requests.lock().unwrap()[2].body;
    let notes = req["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|i| i["content"].as_array().into_iter().flatten())
        .filter_map(|i| i["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(notes.matches("the user undid the file changes").count(), 2);
    assert!(notes.contains("“change both”"));
}

#[test]
fn desktop_branches_after_the_selected_reply_including_repeated_questions() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("One."), responses_text("Two."), responses_text("Three.")]);
    let (_work, mut chat) = new_chat(&fake);
    for _ in 0..2 {
        chat.send("again", nothing()).unwrap();
        wait(&mut chat);
    }
    let original = chat.dir.clone().unwrap();
    let branch = chat.branch(0).unwrap();
    let mut early = Chat::open(&branch).unwrap();
    assert_eq!(early.conv.entries.last(), Some(&Entry::Reply("One.".into())));
    let records = |d: &std::path::Path| freehand::util::read_json(&d.join("messages.json")).unwrap();
    assert_eq!(records(&branch).as_array().unwrap().len(), 1);
    let full = Chat::open(&chat.branch(1).unwrap()).unwrap();
    assert_eq!(untimed(&full.conv.entries), untimed(&chat.conv.entries));
    assert_eq!(records(full.dir.as_ref().unwrap()), records(&original));
    assert!(chat.branch(2).is_err());

    early.send("go on", nothing()).unwrap();
    assert!(early.branch(0).is_err());
    wait(&mut early);
    let reqs = fake.requests.lock().unwrap();
    let forked = reqs.last().unwrap().body["input"].to_string();
    assert!(forked.contains("One.") && !forked.contains("Two."));
    assert_eq!(Chat::open(&original).unwrap().conv.entries.last(), Some(&Entry::Reply("Two.".into())));
}

#[test]
fn a_desktop_rewind_restores_the_original_draft_and_all_selected_turns() {
    chat_home(test_home!());
    use freehand::chat::{Attachment, Draft, Rewind};
    use freehand::util;
    let fake = serve(vec![
        responses_call("write", "echo one > a"),
        responses_text("First reply."),
        responses_call("edit", "echo two >> a; echo new > b"),
        responses_text("Second reply."),
        responses_text("Again."),
    ]);
    let (work, mut chat) = new_chat(&fake);
    let data = b"GIF89aan image";
    let picture = Attachment::image("photo.gif", data.to_vec()).unwrap();
    chat.send_draft(&Draft { text: "draft one".into(), files: vec![picture] }, nothing()).unwrap();
    wait(&mut chat);
    chat.send("draft two", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.clone().unwrap();
    let a = work.path().join("a");
    assert!(chat.rewind_request(2).unwrap().prepare().is_err());
    let plan = chat.rewind_request(0).unwrap().prepare().unwrap();
    assert_eq!(plan.files.len(), 2);
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "one\ntwo\n");
    assert_eq!(chat.accept_rewind(plan, Rewind::Both).unwrap(), 2);
    assert!(!a.exists() && !work.path().join("b").exists());
    assert!(chat.conv.entries.is_empty() && Chat::open(&dir).unwrap().conv.entries.is_empty());
    assert_eq!(util::read_json(&dir.join("messages.json")).unwrap(), json!([]));
    assert_eq!(util::read_json(&dir.join("snapshots.json")).unwrap(), json!([]));
    assert_eq!(util::read_json(&dir.join("transcript.json")).unwrap()["items"], json!([]));
    assert!(util::read_json(&dir.join(".state/workbench.json")).unwrap().get("turn_id").is_none());

    let mut draft = Draft::plain("unsent");
    chat.restore(&mut draft);
    assert_eq!(draft.text, "draft one\n\nunsent");
    assert_eq!(draft.images().collect::<Vec<_>>(), vec![data.as_slice()]);
    chat.send_draft(&draft, nothing()).unwrap();
    wait(&mut chat);
    let requests = fake.requests.lock().unwrap();
    let text = requests[4].body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("<context>") && text.ends_with(&draft.text));
    assert!(!requests[4].body["input"].to_string().contains("Second reply."));
}

#[test]
fn a_desktop_rewind_honors_the_scope_and_rechecks_edits_and_other_windows() {
    chat_home(test_home!());
    use freehand::chat::{Draft, Rewind};
    use std::fs;
    let fake = serve(vec![
        responses_call("create", "echo one > a"),
        responses_text("Done one."),
        responses_call("add", "echo two > b"),
        responses_text("Done two."),
        responses_text("Checked."),
    ]);
    let (work, mut chat) = new_chat(&fake);
    let a = work.path().join("a");
    let b = work.path().join("b");
    chat.send("first", nothing()).unwrap();
    wait(&mut chat);
    let stale = chat.rewind_request(0).unwrap().prepare().unwrap();
    let dir = chat.dir.clone().unwrap();
    let mut other = Chat::open(&dir).unwrap();
    other.send("second", nothing()).unwrap();
    wait(&mut other);
    assert!(chat.accept_rewind(stale, Rewind::Both).is_err());
    assert!(a.exists() && b.exists());
    let next = chat.rewind_request(1).unwrap().prepare().unwrap();
    fs::write(&b, "my edit\n").unwrap();
    assert!(chat.accept_rewind(next, Rewind::Both).is_err());
    let conflict = chat.rewind_request(1).unwrap().prepare().unwrap();
    assert!(conflict.file_error.is_some());
    assert!(chat.accept_rewind(conflict, Rewind::Files).is_err());
    assert_eq!(fs::read_to_string(&b).unwrap(), "my edit\n");
    fs::write(&b, "two\n").unwrap();
    let files = chat.rewind_request(1).unwrap().prepare().unwrap();
    assert_eq!(chat.accept_rewind(files, Rewind::Files).unwrap(), 1);
    assert!(a.exists() && !b.exists());
    let mut draft = Draft::default();
    chat.restore(&mut draft);
    assert!(draft.is_empty());
    assert_eq!(chat.conv.entries.last(), Some(&Entry::Reply("Done two.".into())));
    let talk = chat.rewind_request(0).unwrap().prepare().unwrap();
    assert_eq!(chat.accept_rewind(talk, Rewind::Conversation).unwrap(), 0);
    chat.restore(&mut draft);
    assert!(a.exists() && !b.exists());
    assert_eq!(draft.text, "first");
    assert!(chat.conv.entries.is_empty());
    chat.send("check", nothing()).unwrap();
    wait(&mut chat);
    let requests = fake.requests.lock().unwrap();
    let text = requests.last().unwrap().body["input"].to_string();
    assert!(text.contains("the user put the files back") && !text.contains("the user rewound the conversation"));
    assert!(!text.contains("Done two."));
}

fn question_chat(fake: &Fake) -> (tempfile::TempDir, Chat) {
    let (work, chat) = new_chat(fake);
    freehand::session::save_setting("next_question", json!(true)).unwrap();
    (work, Chat::new_with(&chat.cwd, true, overrides(fake)))
}

fn start_question(chat: &mut Chat, draft: &freehand::chat::Draft) {
    let now = Instant::now();
    let delay = chat.update_question(draft, false, true, now, nothing());
    assert_eq!(delay, Some(Duration::from_millis(250)));
    chat.update_question(draft, false, true, now + delay.unwrap(), nothing());
}

#[test]
fn desktop_next_question_is_opt_in_once_per_reply_and_never_sends_a_draft() {
    chat_home(test_home!());
    use freehand::chat::Draft;
    let fake = serve(vec![
        responses_text("default"),
        responses_call("show", "echo private-output"),
        responses_text("Add one?"),
        responses_text("“Yes, add it.”"),
    ]);
    let (_original, mut off) = new_chat(&fake);
    off.send("Hello", nothing()).unwrap();
    wait(&mut off);
    let mut draft = Draft::default();
    assert_eq!(off.update_question(&draft, false, true, Instant::now(), nothing()), None);
    assert!(off.suggestion().is_none());
    assert_eq!(fake.requests.lock().unwrap().len(), 1);

    let (work, mut chat) = question_chat(&fake);
    std::fs::write(work.path().join("AGENTS.md"), "private-instructions").unwrap();
    chat.send("Fix a test", nothing()).unwrap();
    wait(&mut chat);
    let dir = chat.dir.clone().unwrap();
    let read = || ["transcript.json", ".state/meta.json", "log/journal.jsonl"].map(|p| std::fs::read(dir.join(p)));
    let before = read().map(Result::unwrap);
    assert!(chat.update_question(&draft, false, false, Instant::now(), nothing()).is_none());
    assert_eq!(fake.requests.lock().unwrap().len(), 3);
    start_question(&mut chat, &draft);
    let until = Instant::now() + Duration::from_secs(6);
    while chat.suggestion().is_none() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(10));
        chat.update_question(&draft, false, true, Instant::now(), nothing());
    }
    assert_eq!(chat.suggestion(), Some("Yes, add it."));
    assert!(!chat.accept_question(&mut Draft::plain("something else")));
    assert!(chat.accept_question(&mut draft));
    assert_eq!(draft.text, "Yes, add it.");
    assert!(!chat.busy());
    let mut reopened = Chat::open(&dir).unwrap();
    draft.text.clear();
    start_question(&mut reopened, &draft);
    assert_eq!(reopened.suggestion(), chat.suggestion());
    reopened.dismiss_question();
    assert!(reopened.suggestion().is_none());
    let mut dismissed = Chat::open(&dir).unwrap();
    start_question(&mut dismissed, &draft);
    assert!(dismissed.suggestion().is_none());
    assert!(read().map(Result::unwrap) == before);
    let seen = fake.requests.lock().unwrap();
    assert_eq!(seen.len(), 4);
    let pred = &seen[3].body;
    assert!(!pred.to_string().contains("private-"));
    assert_eq!(pred["tools"], json!([]));
    assert!(pred["input"].to_string().contains("Add one?"));
}

#[test]
fn desktop_draft_or_pending_attachment_stops_a_question_before_it_starts() {
    chat_home(test_home!());
    use freehand::chat::Draft;
    let fake = serve(vec![responses_text("one"), responses_text("two")]);
    let (_work, mut chat) = question_chat(&fake);
    for loading in [true, false] {
        chat.send("message", nothing()).unwrap();
        wait(&mut chat);
        let now = Instant::now();
        let empty = Draft::default();
        assert!(chat.update_question(&empty, false, true, now, nothing()).is_some());
        let changed = if loading { Draft::default() } else { Draft::plain(" ") };
        chat.update_question(&changed, loading, true, now + Duration::from_millis(50), nothing());
        chat.update_question(&empty, false, true, now + Duration::from_secs(1), nothing());
        assert!(chat.suggestion().is_none());
        assert!(!chat.dir.as_ref().unwrap().join(".state/suggestion.json").exists());
    }
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn ongoing_chat_changes_model_after_the_reply_and_keeps_the_session() {
    chat_home(test_home!());
    let fake = serve(vec![responses_text("first reply"), responses_text("second reply")]);
    let (_work, mut chat) = new_chat(&fake);
    chat.send("first message", nothing()).unwrap();
    let dir = chat.dir.clone().unwrap();
    let defaults = freehand::session::load_settings();
    chat.set_model("next-model").unwrap();
    assert_eq!(chat.model(), "gpt-6.1-sol");
    wait(&mut chat);
    assert_eq!(chat.model(), "next-model");
    chat.send("continue", nothing()).unwrap();
    wait(&mut chat);
    let req = fake.requests.lock().unwrap();
    assert_eq!(req[0].body["model"], "gpt-6.1-sol");
    assert_eq!(req[1].body["model"], "next-model");
    assert!(req[1].body["input"].to_string().contains("first reply"));
    assert_eq!(chat.dir.as_ref(), Some(&dir));
    assert_eq!(Chat::open(&dir).unwrap().model(), "next-model");
    assert_eq!(freehand::session::load_settings(), defaults);
}
