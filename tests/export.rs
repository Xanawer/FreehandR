//! Replaying a journal, including the shorter records of old sessions.
use freehand::conversation::{Conversation, Entry};
use freehand::{pyjson, util};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn session() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("log/outputs")).unwrap();
    dir
}

fn record(dir: &Path, events: &[Value]) {
    let path = dir.join("log/journal.jsonl");
    util::append_line(&path, "incomplete").unwrap();
    for e in events {
        util::append_line(&path, &pyjson::to_string(e, pyjson::UNICODE)).unwrap();
    }
}

#[test]
fn rewind_ignores_queued_messages_and_shell_output_and_replaces_later_turns() {
    let tmp = session();
    let d = tmp.path();
    record(
        d,
        &[
            json!({"kind":"user","text":"<context>instructions</context>\nfirst","images":1,"ts":12.5}),
            json!({"kind":"user","text":"also","queued":true}),
            json!({"kind":"user","text":"shell","context_only":true}),
            json!({"kind":"assistant","text":"done"}),
            json!({"kind":"user","text":"removed"}),
            json!({"kind":"assistant","text":"lost"}),
            json!({"kind":"rewind","users":1}),
            json!({"kind":"user","text":"second"}),
            json!({"kind":"assistant","text":"kept"}),
        ],
    );
    let window = Conversation::load(d);
    assert_eq!(window.entries.len(), 6);
    assert_eq!(window.entries[5], Entry::Reply("kept".into()));
}

#[test]
fn command_output_is_local_to_the_session_even_in_a_copied_or_tampered_journal() {
    let tmp = session();
    let d = tmp.path();
    let outside = tmp.path().join("task.md");
    fs::write(&outside, "$ ignored\nexcluded").unwrap();
    record(
        d,
        &[
            json!({"kind":"user","text":"try"}),
            json!({"kind":"tool_call","tool":"bash","args":"{}"}),
            json!({"kind":"tool_result","tool":"bash","output":outside,"exit_code":0}),
        ],
    );
    assert!(!format!("{:?}", Conversation::load(d)).contains("excluded"));
}

#[test]
fn recover_old_journal_prefixes_and_stopped_calls_after_a_rewind() {
    use freehand::export::timeline;
    let tmp = session();
    let d = tmp.path();
    let text = "a".repeat(4000);
    let full = format!("{text} complete");
    let args = json!({"command":"中".repeat(700)});
    let raw = pyjson::dumps(&args);
    util::write_json(
        &d.join("transcript.json"),
        &json!({"items":[
            {"role":"assistant","content":[{"text":full}]},{"arguments":raw}
        ]}),
    )
    .unwrap();
    record(
        d,
        &[
            json!({"kind":"user","text":"<context>do not display</context> test"}),
            json!({"kind":"tool_call","tool":"bash","args":&raw[..3000]}),
            json!({"kind":"tool_result","tool":"bash","exit_code":0}),
            json!({"kind":"assistant","text":text}),
            json!({"kind":"user","text":"discard"}),
            json!({"kind":"tool_call","tool":"bash","args":"{}"}),
            json!({"kind":"rewind","users":1}),
            json!({"kind":"tool_call","tool":"bash","args":"{\"command\": \"abc\\u123"}),
            json!({"kind":"interrupt","ts":14}),
        ],
    );
    let items = timeline(d);
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["text"], "test");
    assert_eq!(items[1]["args"], args);
    assert_eq!(items[1]["result"]["exit_code"], 0);
    assert_eq!(items[2]["text"], full);
    assert_eq!(items[2]["partial"], false);
    assert_eq!(items[3]["args"], json!({"command":"abc","_partial":true}));
    assert_eq!(items[3]["stopped"], true);
    assert_eq!(items[4], json!({"kind":"interrupt","ts":14}));
}

#[test]
fn output_of_multiline_commands_follows_a_copied_session_but_never_links() {
    use freehand::export::bash_output;
    let tmp = session();
    let d = tmp.path();
    let dest = d.join("log/outputs/file.txt");
    let item = json!({"args":{"command":"a\nb"},"result":{"output":"/old/log/outputs/file.txt"}});
    fs::write(&dest, "$ a\nb\nhello\n").unwrap();
    assert_eq!(bash_output(d, &item), "hello\n");
    fs::remove_file(&dest).unwrap();
    fs::write(d.join("secret"), "$ a\nb\nsecret").unwrap();
    std::os::unix::fs::symlink(d.join("secret"), dest).unwrap();
    assert_eq!(bash_output(d, &item), "");
}

#[test]
fn cli_exports_a_self_contained_page_with_escaped_text_local_images_and_command_results() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path().join("sessions/example");
    for subdir in ["log/outputs", "images", ".state"] {
        fs::create_dir_all(d.join(subdir)).unwrap();
    }
    let put = |name: &str, value: Value| {
        util::write_json(&d.join(name), &value).unwrap();
    };
    put("session.json", json!({"id":"example","title":"A <session>","created":"2026-12-10T10:30:10","cwd":"/work"}));
    put("config.json", json!({"model":"demo","reasoning_effort":"low"}));
    put(".state/meta.json", json!({"model_calls":2,"input_tokens":1500,"cached_tokens":750,"cost_usd":0.125}));
    fs::write(d.join("images/001.png"), b"\x89PNG\r\n\x1a\nexample").unwrap();
    let other = tmp.path().join("outside.png");
    fs::write(&other, b"\x89PNG\r\n\x1a\nother").unwrap();
    std::os::unix::fs::symlink(&other, d.join("images/002.png")).unwrap();
    fs::write(d.join("log/outputs/hello"), "$ echo hello\nhello <world>\n").unwrap();
    record(
        &d,
        &[
            json!({"kind":"user","text":"<context>private</context>\n\nwhat is <here>?","images":2}),
            json!({"kind":"tool_call","tool":"bash","args":r#"{"command":"echo hello"}"#}),
            json!({"kind":"tool_result","tool":"bash","exit_code":0,"duration_s":0.3,
                "output":"/old/log/outputs/hello"}),
            json!({"kind":"tool_call","tool":"apply_patch",
                "args":r#"{"patch":"*** Update File: /work/README\n+<tag>"}"#}),
            json!({"kind":"tool_result","tool":"apply_patch","ok":true}),
            json!({"kind":"assistant","text":"All **good**. <script>alert(2)</script> [x](javascript:alert)"}),
            json!({"kind":"interrupt"}),
        ],
    );
    let cli = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_freehand"))
            .args(["sessions", "export", "exam"])
            .args(args)
            .env_clear()
            .env("FREEHAND_HOME", tmp.path())
            .env("HOME", tmp.path())
            .current_dir(tmp.path())
            .output()
            .unwrap()
    };
    let res = cli(&["--html"]);
    assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));
    let page = String::from_utf8(res.stdout).unwrap();
    assert!(page.starts_with("<!doctype html>"));
    for expected in [
        "A &lt;session&gt;",
        "what is &lt;here&gt;?",
        "<strong>good</strong>",
        r#"<pre class="out">hello &lt;world&gt;</pre>"#,
        "0.3s",
        "Worked",
        "README",
        "+&lt;tag&gt;",
        "2 model calls",
        "1,500 tokens in (50% cached)",
        "Interrupted",
    ] {
        assert!(page.contains(expected), "missing {expected}");
    }
    assert_eq!(page.matches("data:image/png;base64,").count(), 1);
    assert!(!page.contains("<script>") && !page.contains("href=\"javascript:") && !page.contains("private"));
    assert!(cli(&["-o", "example.HTM"]).status.success());
    let saved = fs::read_to_string(tmp.path().join("example.HTM")).unwrap();
    assert_eq!(page.split("<footer>").next(), saved.split("<footer>").next());
    let md = cli(&[]);
    assert!(md.status.success() && !md.stdout.starts_with(b"<!doctype"));
}

#[test]
fn a_rewind_keeps_only_the_replacement_messages_own_picture() {
    let tmp = session();
    let dir = tmp.path();
    for contents in [b"GIF89afirst", b"GIF89aother"] {
        freehand::inputs::store_image(dir, contents).unwrap();
    }
    record(
        dir,
        &[
            json!({"kind":"user","text":"discard","images":1,"ts":5}),
            json!({"kind":"rewind","users":0,"ts":6}),
            json!({"kind":"user","text":"replacement","images":1,"ts":7}),
        ],
    );
    let html = freehand::export::export_html(dir);
    assert!(html.contains("0002.gif"));
    assert!(!html.contains("0001.gif"));
}
