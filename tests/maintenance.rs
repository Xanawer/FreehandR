//! Exercise the command dispatcher and disk maintenance only in a private home.
mod common;
use freehand::{pyjson, util};
use serde_json::json;
use std::{
    fs::{self, File, FileTimes},
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime},
};

struct Home {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}
impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("freehand");
        fs::create_dir(&home).unwrap();
        Self { _tmp: tmp, root, home }
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.env_clear().env("PATH", "/usr/bin:/bin").env("HOME", &self.root).env("FREEHAND_HOME", &self.home);
        cmd.current_dir(&self.root);
        cmd
    }
    fn run(&self, args: &[&str]) -> String {
        let out = self.command().args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        stdout(&out)
    }
    fn write(&self, path: &str, data: &str) -> PathBuf {
        let p = self.home.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}
fn age(path: &Path) {
    let old = SystemTime::now() - Duration::from_secs(45 * 86400);
    File::open(path).unwrap().set_times(FileTimes::new().set_modified(old)).unwrap();
}

#[test]
fn gc_distinguishes_retained_sessions_from_orphans_and_only_collects_expired_outputs() {
    let h = Home::new();
    let trash = h.write("trash/old/blob", "old");
    age(trash.parent().unwrap());
    h.write("trash/restorable-1797000000/.trashed-at", "");
    age(&h.home.join("trash/restorable-1797000000"));
    let retained = h.write("trace/restorable/blob", "safe");
    let orphan = h.write("trace/missing/blob", "orphan");
    let output = h.write("sessions/live/log/outputs/data", "output");
    let meta = h.write("sessions/live/.state/meta.json", "{}");
    age(&meta);
    let trace = h.write("trace/live/requests.jsonl", "");
    let gone = h.write("snapshots/old/workdir", h.root.join("missing").to_str().unwrap());
    age(gone.parent().unwrap());
    let usb = h.write("snapshots/unmounted/workdir", h.root.join("missing").to_str().unwrap());
    // A disk that is not plugged in now.
    let disk = h.write("snapshots/disk/workdir", "/Volumes/freehand-test-not-plugged-in/project");
    age(disk.parent().unwrap());
    // Not a folder that Freehand works in: it is not even looked for.
    symlink("loop", h.root.join("loop")).unwrap();
    h.write("snapshots/relative/workdir", "loop/project");
    let rotated = h.write("web.log.1", "old file");
    let current = h.write("web.log", "open");
    let dry = h.run(&["gc", "--dry-run"]);
    assert!(dry.contains("would remove") && dry.contains("Would free"));
    for p in [&trash, &orphan, &output, &gone, &rotated] {
        assert!(p.exists());
    }
    let log = h.run(&["gc"]);
    assert!(log.contains("Freed"));
    for p in [&trash, &orphan, &output, &gone, &rotated] {
        assert!(!p.exists());
    }
    for p in [&retained, &meta, &trace, &usb, &disk, &current] {
        assert!(p.exists());
    }
    assert!(h.run(&["gc"]).contains("Nothing to clean"));
}

#[test]
fn garbage_collection_never_follows_a_link_or_cleans_a_locked_session() {
    let h = Home::new();
    let target = h.root.join("outside");
    fs::create_dir_all(target.join("log/outputs")).unwrap();
    let data = target.join("log/outputs/data");
    fs::write(&data, "keep").unwrap();
    let busy = h.write("sessions/busy/log/outputs/data", "keep");
    let _lock = util::FileLock::exclusive(&h.home.join("sessions/busy/.state/session.lock")).unwrap();
    let active = h.write("snapshots/active/workdir", h.root.join("missing").to_str().unwrap());
    let _snapshot_lock = util::FileLock::exclusive(&h.home.join("snapshots/active/freehand.lock")).unwrap();
    symlink(&target, h.home.join("sessions/link")).unwrap();
    symlink(&target, h.home.join("trash")).unwrap();
    fs::create_dir_all(h.home.join("sessions/untrusted")).unwrap();
    symlink(target.join("log"), h.home.join("sessions/untrusted/log")).unwrap();
    h.run(&["gc", "--days", "0"]);
    assert!(busy.exists() && data.exists() && active.exists());
}

#[test]
fn doctor_checks_private_permissions_and_removes_even_unescaped_proxy_user_information() {
    let h = Home::new();
    h.write("config.json", r#"{"auth":"none","provider":"openai-chat","api_base":"http://localhost:9000/v1"}"#);
    let f = h.write("web.json", "{}");
    fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
    let marker = uuid::Uuid::new_v4().simple().to_string();
    let out = h
        .command()
        .env("HTTPS_PROXY", format!("http://{marker}:/#?@a@host:8888"))
        .env("HTTP_PROXY", format!("user:{marker}@[::1:8000"))
        .arg("doctor")
        .output()
        .unwrap();
    let text = stdout(&out);
    assert!(!text.contains(&marker));
    assert!(text.contains("HTTPS_PROXY=http://***@host:8888") && text.contains("HTTP_PROXY=***@[::1:8000"));
    assert_eq!(out.status.code(), Some(1));
    assert!(text.contains("✗ web.json") && text.contains("chmod 600") && text.contains("disk"));
    fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(h.run(&["doctor"]).contains("✓ web.json"));
}

#[test]
fn stats_count_cumulative_rollouts_once_and_deduplicate_partial_claude_messages() {
    let h = Home::new();
    assert!(h.run(&["stats"]).contains("Nothing recorded"));
    let data = json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "total_token_usage":{"input_tokens":1000000,"cached_input_tokens":200000,"output_tokens":20000}}}});
    let context = json!({"type":"turn_context","payload":{"model":"unknown"}});
    let line = pyjson::dumps(&data);
    h.write("../.codex/sessions/2025/a/rollout-01.jsonl", &format!("{context}\n{line}\ngarbage\n{line}\n"));
    let msg = json!({"type":"assistant","requestId":"same","message":{"id":"part","model":"other","usage":{
        "input_tokens":300000,"cache_read_input_tokens":100000,"cache_creation_input_tokens":100000,
        "output_tokens":6000}}});
    h.write("../.claude/projects/one/ask.jsonl", &format!("{msg}\n{msg}\n"));
    h.write("sessions/a/session.json", r#"{"id":"a"}"#);
    h.write("sessions/a/config.json", r#"{"model":"local"}"#);
    let meta = json!({"turn":1,"model_calls":5,"input_tokens":1_500_000,"cached_tokens":750_000,
        "output_tokens":5000,"cost_known":true,"cost_usd":1234.125});
    h.write("sessions/a/.state/meta.json", &pyjson::dumps(&meta));
    let report = h.run(&["stats", "--by-model"]);
    let flat = report.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("Freehand · local 1 5 1.50M 50% 0.005M $1,234.12"), "{report}");
    assert!(flat.contains("Codex · unknown 1 2 1.00M 20% 0.020M $0.00 + unpriced"), "{report}");
    assert!(flat.contains("Claude Code · other 1 1 0.50M 20% 0.006M $0.00 + unpriced"));
    assert!(!h.run(&["stats", "--days", "0"]).contains(" + unpriced"));
}

#[test]
fn installed_update_points_to_the_builds_release_host() {
    let h = Home::new();
    let exe = h.root.join("freehandr");
    fs::copy(env!("CARGO_BIN_EXE_freehand"), &exe).unwrap();
    let out = Command::new(exe).env_clear().env("HOME", &h.root).args(["update", "--check"]).output().unwrap();
    let repo = option_env!("FH_RELEASE_REPO").unwrap_or("Xanawer/FreehandR");
    assert!(out.status.success());
    assert!(stdout(&out).contains(&format!("https://github.com/{repo}/releases/latest")));
}

#[test]
fn a_source_update_describes_the_checkout_and_never_runs_an_installer() {
    let h = Home::new();
    let out = h.run(&["update"]);
    assert!(out.contains("git pull") || out.contains("/releases/latest"));
    assert!(!out.contains("pip install"));
    assert!(!h.command().args(["gc", "--days", "NaN"]).output().unwrap().status.success());
}

#[test]
fn provider_check_runs_the_upstream_task_in_disposable_storage_and_tests_a_real_tool_round_trip() {
    use common::{responses_call, responses_text, serve, Reply};
    let fake = serve(vec![
        Reply::Status(200, r#"{"data":[{"id":"test-provider"}]}"#.into()),
        responses_call("local", "echo freehand-check && cat check_token.txt"),
        responses_text("freehand-check\nok"),
    ]);
    let h = Home::new();
    let out = h.run(&["check", "--api-base", &fake.base, "--provider", "openai-responses", "--model", "test-provider"]);
    assert!(out.contains("All checks passed."), "{out}");
    assert!(out.contains("2 completed responses") && out.contains("1 models listed"));
    assert!(!h.home.join("sessions").exists() && !h.root.join("check_token.txt").exists());
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].path, "/models");
    assert!(reqs.iter().all(|r| r.header("authorization").is_none()));
    assert!(reqs[1].body["input"].to_string().contains("This is a connectivity check of the Freehand harness."));
    assert_eq!(reqs[1].body["reasoning"]["effort"], "low");
    assert!(reqs[2].body["input"].to_string().contains("freehand-check\\nok"));
}

#[test]
fn a_check_without_a_real_tool_result_is_not_successful() {
    use common::{responses_text, serve, Reply};
    let fake = serve(vec![Reply::Status(200, r#"{"data":[]}"#.into()), responses_text("freehand-check")]);
    let h = Home::new();
    let out = h.command().args(["check", "--api-base", &fake.base, "--model", "isolated"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stdout(&out).contains("Some checks failed."));
}

#[test]
fn an_incomplete_request_fails_verification_without_overwriting_a_saved_export() {
    let home = Home::new();
    home.write("sessions/demo/session.json", "{}");
    let trace_dir = home.home.join("trace/demo");
    let mut trace = freehand::runtime::calltrace::Trace::new(&trace_dir);
    let body = json!({"messages":[{"role":"user","content":[{"text":"hello"}]}],"model":"local"});
    trace.request(body.as_object().unwrap(), "messages", 1, &[]);
    trace.request(body.as_object().unwrap(), "messages", 1, &[0]);
    let args = ["trace", "demo", "--verify"];
    assert_eq!(home.run(&args), "2 of 2 requests rebuild exactly as sent\n");

    let blobs = trace_dir.join("blobs.jsonl");
    let data = fs::read_to_string(&blobs).unwrap();
    fs::write(blobs, data.split_once('\n').unwrap().1).unwrap();
    let failed = home.command().args(args).output().unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(stdout(&failed), "0 of 2 requests rebuild exactly as sent; these do not: 1, 2\n");
    let path = home.write("saved.json", "previous");
    let request = home.command().args(["trace", "demo", "--request", "2", "-o"]).arg(&path).output().unwrap();
    assert_eq!(request.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&request.stderr).contains("trace is incomplete"));
    assert_eq!(fs::read_to_string(path).unwrap(), "previous");
}
