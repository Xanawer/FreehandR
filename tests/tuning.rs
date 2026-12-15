//! Run the actual CLI with a private home. Neither the user's helpers nor a real model take part.
mod common;
use common::*;
use freehand::util;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;

fn cli(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.env_clear().env("PATH", "/usr/bin:/bin").env("HOME", home).env("FREEHAND_HOME", home).current_dir(home);
    cmd
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tuning_is_explicit_independent_and_preserves_other_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let path = home.join("freehandr-tuning.json");
    let initial = run(cli(home).arg("tuning"));
    assert!(initial.contains("RTK: off") && initial.contains("PXPipe: off"));
    assert!(!path.exists());
    run(cli(home).args(["tuning", "--pxpipe", "on", "--rtk", "on"]));
    let status = run(cli(home).args(["tuning", "--rtk", "off"]));
    assert!(status.contains("RTK: off") && status.contains("PXPipe: on"));
    assert_eq!(util::read_json(&path).unwrap(), json!({"rtk":false,"pxpipe":true}));
    assert!(!home.join("config.json").exists());
    assert!(!cli(home).args(["tuning", "--rtk", "/tmp/untrusted"]).output().unwrap().status.success());
    fs::write(&path, "broken").unwrap();
    assert!(!cli(home).args(["tuning", "--rtk", "on"]).output().unwrap().status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), "broken");
}

#[test]
fn independent_writers_share_only_the_tuning_file_and_ignore_project_helpers() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("private profile");
    let project = tmp.path().join("work");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&project).unwrap();
    let path = home.join("freehandr-tuning.json");
    fs::write(&path, r#"{"future":1}"#).unwrap();
    fs::write(home.join("config.json"), r#"{"rtk":true,"pxpipe":true}"#).unwrap();
    fs::write(project.join("rtk"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(project.join("rtk"), fs::Permissions::from_mode(0o700)).unwrap();
    let _listener = UnixListener::bind(project.join("receipts-v5.sock")).unwrap();
    let status = run(cli(&home).current_dir(&project).env("PATH", &project).arg("tuning"));
    assert!(status.contains("RTK: off (RTK not found)"));
    assert!(status.contains("PXPipe: off (v5 socket not found)"));
    std::thread::scope(|scope| {
        for option in ["--rtk", "--pxpipe"] {
            let home = &home;
            scope.spawn(move || run(cli(home).args(["tuning", option, "on"])));
        }
    });
    assert_eq!(util::read_json(&path).unwrap(), json!({"future":1,"rtk":true,"pxpipe":true}));
    assert_eq!(fs::read_to_string(home.join("config.json")).unwrap(), r#"{"rtk":true,"pxpipe":true}"#);
}

fn stats(home: &Path) -> Value {
    serde_json::from_str(&run(cli(home).args(["tuning", "stats", "--json"]))).unwrap()
}

const DB: &str = "freehandr-tuning.sqlite3";

#[test]
fn stats_doctor_and_clear_are_explicit_and_reading_does_not_create_history() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    assert_eq!(stats(home)["rtk"]["health"], "off");
    assert!(run(cli(home).args(["tuning", "doctor"])).contains("off · not tested"));
    for bad in ["0", "31", "NaN"] {
        assert!(!cli(home).args(["tuning", "stats", "--days", bad]).output().unwrap().status.success());
    }
    assert!(!cli(home).args(["tuning", "stats", "--session", "none"]).output().unwrap().status.success());
    assert!(!cli(home).args(["tuning", "clear"]).output().unwrap().status.success());
    run(cli(home).args(["tuning", "--rtk", "on"]));
    assert!(!cli(home).args(["tuning", "doctor"]).output().unwrap().status.success());
    assert_eq!(stats(home)["rtk"]["health"], "unavailable");
    assert!(!home.join(DB).exists());
}

fn result(request: &Req) -> &str {
    let input = request.body["input"].as_array().unwrap();
    let output = input.iter().find(|x| x["type"] == "function_call_output").unwrap();
    output["output"].as_str().unwrap()
}

#[test]
fn rtk_is_post_processing_only_and_fails_open() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("tree")).unwrap();
    for i in 0..70 {
        fs::write(home.join(format!("tree/long-filename-{i}.rs")), "").unwrap();
    }
    let bin = home.join("rtk");
    fs::write(
        &bin,
        r#"#!/bin/sh
set -e
test "$*" = 'pipe --filter find'
test -z "$FH_TEST_KEY"
while IFS= read -r line; do printf '%s\n' "$line"; done > input
printf 'summary\n'
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    let turn = |command| {
        let fake = serve(vec![responses_call("c1", command), responses_text("ok")]);
        run(cli(home).env(KEY_ENV, KEY).args([
            "-p",
            "test",
            "--api-base",
            &format!("{}/v1", fake.base),
            "--api-key-env",
            KEY_ENV,
        ]));
        let requests = fake.requests.lock().unwrap();
        result(&requests[1]).to_owned()
    };
    let plain = turn("find tree");
    assert!(!home.join(DB).exists());
    assert!(plain.contains("long-filename-69.rs") && !home.join("input").exists());
    run(cli(home).args(["tuning", "--rtk", "on"]));
    let compact = turn("find tree");
    let path = compact.strip_prefix("summary\n[RTK · full output: ").unwrap().split_once("]\n[exit 0, ").unwrap().0;
    let input = fs::read_to_string(home.join("input")).unwrap();
    assert!(input.contains("long-filename-69.rs"));
    assert_eq!(fs::read_to_string(path).unwrap(), format!("$ find tree\n{input}"));
    let dir = Path::new(path).ancestors().nth(3).unwrap();
    let sid = dir.file_name().unwrap().to_str().unwrap();
    let report = || -> Value {
        let opts = ["tuning", "stats", "--session", sid, "--days", "1", "--json"];
        serde_json::from_str(&run(cli(home).args(opts))).unwrap()
    };
    let data = report();
    assert_eq!(data["session_only"], true);
    let s = &data["rtk"];
    assert_eq!(s["health"], "active");
    assert_eq!(s["compressed"], 1);
    assert_eq!(s["chars_before"], input.trim_end().chars().count());
    let visible = compact.rsplit_once('\n').unwrap().0.chars().count();
    assert_eq!(s["chars_after"], visible);
    assert_eq!(s["method"], "o200k_base_bodies");
    let enc = tiktoken::get_encoding("o200k_base").unwrap();
    assert_eq!(s["tokens_after"], enc.count(compact.rsplit_once('\n').unwrap().0));
    assert_eq!(s["tokens_before"], enc.count(input.trim_end_matches('\n')));
    assert_eq!(data["pxpipe"]["eligible"], 0);
    assert_eq!(fs::metadata(home.join(DB)).unwrap().permissions().mode() & 0o777, 0o600);
    let audit = |options: &[&str]| {
        let mut cmd = cli(home);
        cmd.args(["tuning", "verify", "--session", sid]).args(options);
        cmd
    };
    let export = home.join("counts.json");
    let local = run(&mut audit(&["--show", "--export", "counts.json"]));
    assert!(local.contains("long-filename-") && local.contains("summary"));
    let counts = fs::read_to_string(&export).unwrap();
    let mut proof: Value = serde_json::from_str(&counts).unwrap();
    assert_eq!(proof["status"], "verified");
    assert_eq!(proof["rtk"]["recounted"]["tokens_before"], s["tokens_before"]);
    assert_eq!(proof["rows"][0]["provider_input_tokens"], 1000);
    assert_eq!(proof["rows"][0]["request"], 2);
    assert_eq!(fs::metadata(&export).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!audit(&["--export", "counts.json"]).output().unwrap().status.success());
    run(&mut audit(&["--check", "counts.json"]));
    proof["rtk"]["recounted"]["tokens_before"] = json!(0);
    util::write_json(&export, &proof).unwrap();
    assert!(!audit(&["--check", "counts.json"]).output().unwrap().status.success());
    let trace = home.join("trace").join(sid).join("requests.jsonl");
    let original = fs::read_to_string(&trace).unwrap();
    fs::write(&trace, original.replacen("\"sha\":\"", "\"sha\":\"0", 1)).unwrap();
    assert!(!audit(&["--json"]).output().unwrap().status.success());
    fs::write(&trace, original).unwrap();
    let raw = fs::read(path).unwrap();
    fs::write(path, "$ find tree\nforged result").unwrap();
    assert!(!audit(&["--show"]).output().unwrap().status.success());
    fs::remove_file(path).unwrap();
    assert!(!audit(&[]).output().unwrap().status.success());
    std::os::unix::fs::symlink(&export, path).unwrap();
    assert!(!audit(&[]).output().unwrap().status.success());
    fs::remove_file(path).unwrap();
    fs::write(path, raw).unwrap();
    let db = rusqlite::Connection::open(home.join(DB)).unwrap();
    db.execute("UPDATE daily SET tokens_after=tokens_after+1 WHERE kind='compressed'", []).unwrap();
    let changed = audit(&["--json"]).output().unwrap();
    assert!(!changed.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&changed.stdout).unwrap()["status"], "mismatch");
    db.execute("UPDATE daily SET tokens_after=tokens_after-1 WHERE kind='compressed'", []).unwrap();
    drop(db);
    let bytes = fs::read(home.join(DB)).unwrap();
    for private in [sid, path, "find tree", "long-filename-69.rs", "summary", KEY] {
        assert!(!String::from_utf8_lossy(&bytes).contains(private));
        assert!(!counts.contains(private));
    }
    run(cli(home).args(["tuning", "--telemetry", "off"]));
    assert!(turn("find tree").contains("summary"));
    assert_eq!(fs::read(home.join(DB)).unwrap(), bytes);
    run(cli(home).args(["tuning", "--telemetry", "on"]));
    fs::remove_file(home.join("input")).unwrap();
    assert!(turn("find tree missing").contains("[exit 1, "));
    assert!(!home.join("input").exists());
    for body in [
        "exit 1",
        "cat",
        "echo",
        "echo warning >&2; echo summary",
        "printf '\\377'",
        "printf 'a\\0b'",
        "cat >/dev/null; sleep 3; echo too-late",
    ] {
        fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        assert!(turn("find tree").contains("long-filename-69.rs"), "helper script: {body}");
    }
    let data = stats(home);
    let s = &data["rtk"];
    assert_eq!(s["health"], "degraded");
    assert_eq!(s["eligible"], 8);
    assert_eq!(s["compressed"], 1);
    assert_eq!(s["skipped"], 1);
    assert_eq!(s["unchanged"], 1);
    assert_eq!(s["failed"], 6);
    assert_eq!(s["timeouts"], 1);
    assert_eq!(s["reasons"]["command_failed"], 1);
    assert_eq!(s["reasons"]["invalid_output"], 3);
    assert_eq!(report()["rtk"]["failed"], 0);
    fs::remove_file(&bin).unwrap();
    assert!(turn("find tree").contains("long-filename-69.rs"));
    assert_eq!(stats(home)["rtk"]["reasons"]["missing"], 1);
    run(cli(home).args(["tuning", "clear", "--yes"]));
    assert_eq!(stats(home)["rtk"]["eligible"], 0);
    let cleared = audit(&["--json"]).output().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&cleared.stdout).unwrap()["status"], "empty");
    assert_eq!(stats(home)["rtk"]["enabled"], true);
    fs::write(home.join(DB), "invalid database").unwrap();
    assert!(turn("find tree").contains("long-filename-69.rs"));
    assert!(!cli(home).args(["tuning", "stats"]).output().unwrap().status.success());
    assert_eq!(fs::read_to_string(home.join(DB)).unwrap(), "invalid database");
}

#[test]
fn savings_exclude_truncation_and_include_the_rtk_recovery_pointer() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("tree")).unwrap();
    for i in 0..240 {
        fs::write(home.join(format!("tree/{i}-{}-猫", "a".repeat(180))), "").unwrap();
    }
    let bin = home.join("rtk");
    fs::write(&bin, "#!/bin/sh\ncat > input; echo summary\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
    run(cli(home).args(["tuning", "--rtk", "on"]));
    let fake = serve(vec![responses_call("c1", "find tree"), responses_text("ok")]);
    let base = format!("{}/v1", fake.base);
    run(cli(home).env(KEY_ENV, KEY).args(["-p", "test", "--api-base", &base, "--api-key-env", KEY_ENV]));
    let reqs = fake.requests.lock().unwrap();
    let text = result(&reqs[1]).rsplit_once('\n').unwrap().0;
    assert!(text.starts_with("summary"), "{:?}, {}", text.chars().take(180).collect::<String>(), stats(home));
    let path = text.strip_prefix("summary\n[RTK · full output: ").unwrap().strip_suffix(']').unwrap();
    let input = fs::read_to_string(home.join("input")).unwrap();
    let baseline = freehand::runtime::agent::truncate_middle(&input, 40_000, Some(path));
    assert!(baseline.len() < input.len());
    let data = stats(home);
    let s = &data["rtk"];
    let before = baseline.trim_end_matches('\n').chars().count();
    assert_eq!(s["chars_before"], before);
    let enc = tiktoken::get_encoding("o200k_base").unwrap();
    assert_eq!(s["tokens_saved"], enc.count(baseline.trim_end_matches('\n')) - enc.count(text));
    let sid = Path::new(path).ancestors().nth(3).unwrap().file_name().unwrap().to_str().unwrap();
    let report = run(cli(home).args(["tuning", "verify", "--session", sid, "--json"]));
    assert_eq!(serde_json::from_str::<Value>(&report).unwrap()["status"], "verified");
}

#[test]
fn pxpipe_only_sends_numeric_receipts_and_completed_usage_when_enabled() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let listener = UnixListener::bind(home.join("receipts-v5.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let turn = || {
        let fake = serve(vec![proxy_catalog(), responses_call("c1", "echo private"), responses_text("ok")]);
        let mut cmd = cli(home);
        local_proxy(&mut cmd, home, &fake);
        run(cmd.args(["--cliproxy", "--model", "gpt-6.2-sol", "-p", "private prompt"]));
        let requests = fake.requests.lock().unwrap();
        result(&requests[2]).to_owned()
    };
    assert!(turn().starts_with("private\n[exit 0, "));
    assert!(listener.accept().is_err());
    run(cli(home).args(["tuning", "--pxpipe", "on"]));
    let prefs = home.join("freehandr-tuning.json");
    let helper = std::thread::spawn(move || {
        use std::time::{Duration, Instant};
        let end = Instant::now() + Duration::from_secs(60);
        let id = "0".repeat(32);
        // The last request fails at the model; it must have a preview but no completion.
        for action in ["preview", "accept", "preview", "reject", "preview", "pause", "preview"] {
            let mut client = loop {
                if let Ok((client, _)) = listener.accept() {
                    break client;
                }
                assert!(Instant::now() < end, "missing PXPipe request {action}");
                std::thread::sleep(Duration::from_millis(2));
            };
            client.set_nonblocking(false).unwrap();
            let mut line = String::new();
            BufReader::new(&client).read_line(&mut line).unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if action == "preview" {
                let n = msg[2][0][1].as_u64().unwrap();
                assert_eq!(msg, json!([1, "gpt-6.2-sol", [[0, n]]]));
                let time = match n {
                    1..=99 => format!("{}ms", n * 100),
                    _ => format!("{}.{}s", n / 10, n % 10),
                };
                writeln!(client, "{}", json!([id, [format!("[{time} exit 0]")]])).unwrap();
            } else {
                assert_eq!(msg, json!([2, id, 1000, 200, 50]));
                if action == "pause" {
                    // Turn off recording while a request still has a pending sample.
                    fs::write(&prefs, r#"{"pxpipe":true,"telemetry":false}"#).unwrap();
                }
                writeln!(client, "{}", action != "reject").unwrap();
            }
        }
    });
    let dirs = || fs::read_dir(home.join("sessions")).unwrap().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let old = dirs();
    let compact = turn();
    let dir = dirs().into_iter().find(|d| !old.contains(d)).unwrap();
    let sid = dir.file_name().unwrap().to_str().unwrap();
    let counts = run(cli(home).args(["tuning", "verify", "--session", sid, "--json"]));
    assert!(!counts.contains("private"));
    let proof: Value = serde_json::from_str(&counts).unwrap();
    assert_eq!(proof["status"], "verified");
    assert_eq!(proof["pxpipe"]["recounted"]["tokens_before"], 11);
    assert_eq!(proof["pxpipe"]["recounted"]["tokens_after"], proof["pxpipe"]["recorded"]["tokens_after"]);
    let data = stats(home);
    let px = &data["pxpipe"];
    assert_eq!(px["eligible"], 1);
    assert_eq!(px["compressed"], 1);
    assert_eq!(px["reasons"]["no_receipts"], 1);
    assert_eq!(px["edits"], 1);
    assert_eq!(px["tokens_before"], 11);
    assert_eq!(px["chars_after"], compact.rsplit_once('\n').unwrap().1.len());
    assert_eq!(data["rtk"]["eligible"], 0);
    assert!(!String::from_utf8_lossy(&fs::read(home.join(DB)).unwrap()).contains("private"));
    assert!(compact.starts_with("private\n[") && compact.ends_with(" exit 0]"), "{compact}");
    assert!(turn().ends_with(" exit 0]"));
    let rejected = stats(home);
    assert_eq!(rejected["pxpipe"]["reasons"]["unconfirmed"], 1);
    assert_eq!(rejected["pxpipe"]["tokens_saved"], px["tokens_saved"]);
    assert!(turn().ends_with(" exit 0]"));
    let paused = stats(home);
    assert_eq!(paused["telemetry"], false);
    assert_eq!(paused["pxpipe"]["compressed"], 1);
    run(cli(home).args(["tuning", "--telemetry", "on"]));
    let fake = serve(vec![proxy_catalog(), responses_call("c1", "echo private"), Reply::Status(400, "{}".into())]);
    let mut cmd = cli(home);
    local_proxy(&mut cmd, home, &fake);
    let out = cmd.args(["--cliproxy", "--model", "gpt-6.2-sol", "-p", "private prompt"]).output().unwrap();
    assert!(!out.status.success());
    helper.join().unwrap();
    let interrupted = stats(home);
    assert_eq!(interrupted["pxpipe"]["incomplete"], 1);
    assert_eq!(interrupted["pxpipe"]["tokens_saved"], px["tokens_saved"]);
    assert!(turn().starts_with("private\n[exit 0, "));
    let after = stats(home);
    assert_eq!(after["pxpipe"]["failed"], 2);
    assert_eq!(after["pxpipe"]["tokens_saved"], px["tokens_saved"]);
}

#[test]
fn legacy_estimates_cannot_pass_as_measured_or_verified() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join("sessions/old")).unwrap();
    let db = rusqlite::Connection::open(home.join(DB)).unwrap();
    fs::set_permissions(home.join(DB), fs::Permissions::from_mode(0o600)).unwrap();
    db.execute_batch(
        "CREATE TABLE daily(day,session,helper,kind,reason,calls,edits,tokens_before,tokens_after,
        chars_before,chars_after,timed,micros,latest)",
    )
    .unwrap();
    use chrono::Datelike;
    let day = chrono::Local::now().num_days_from_ce();
    db.execute(
        "INSERT INTO daily VALUES(?,?,'rtk','compressed','',1,1,900,200,3600,800,1,2000,1)",
        rusqlite::params![day, util::sha_hex(b"old")],
    )
    .unwrap();
    drop(db);
    let s = stats(home);
    assert_eq!(s["rtk"]["legacy_estimate"]["tokens_saved"], 700);
    assert_eq!(s["rtk"]["tokens_saved"], 0);
    let check = cli(home).args(["tuning", "verify", "--session", "old", "--json"]).output().unwrap();
    assert!(!check.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&check.stdout).unwrap()["status"], "unavailable");
    run(cli(home).args(["tuning", "clear", "--yes"]));
    assert_eq!(stats(home)["rtk"]["legacy_estimate"]["edits"], 0);
}
