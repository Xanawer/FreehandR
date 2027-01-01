//! Black-box tests of the same loopback API used by the page. Both the project and Freehand home are disposable.
mod common;
use common::*;
use freehand::{pyjson, session, util};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct App {
    _tmp: tempfile::TempDir,
    cwd: PathBuf,
    home: PathBuf,
    token: String,
    base: String,
    proc: Child,
    client: ureq::Agent,
}

fn sandbox() -> (tempfile::TempDir, PathBuf, PathBuf, Command) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("freehand-home");
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", &root)
        .env("SHELL", "/bin/bash")
        .env("FREEHAND_HOME", &home)
        .env("FREEHAND_CATALOG_SYNC", "off")
        .current_dir(&cwd)
        .arg("web");
    (tmp, cwd, home, cmd)
}

fn line(reader: impl Read) -> Value {
    let mut text = String::new();
    BufReader::new(reader).read_line(&mut text).unwrap();
    serde_json::from_str(&text).expect("web --json prints a JSON line")
}

fn decoded(response: ureq::Response) -> Value {
    let mut buf = vec![];
    response.into_reader().read_to_end(&mut buf).unwrap();
    serde_json::from_slice(&buf).unwrap_or_default()
}

fn answer(result: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match result {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("loopback request failed ({})", e.kind()),
    }
}

impl App {
    fn start(fake: Option<&Fake>) -> Self {
        let (tmp, cwd, home, cmd) = sandbox();
        if let Some(f) = fake {
            util::write_json(
                &home.join("config.json"),
                &json!({"provider":"openai-responses","api_base":f.base,
                "model":"offline","auth":"none","session_titles":"off"}),
            )
            .unwrap();
        }
        Self::launch(tmp, cwd, home, cmd)
    }

    fn launch(tmp: tempfile::TempDir, cwd: PathBuf, home: PathBuf, mut cmd: Command) -> Self {
        let mut proc = cmd.arg("--json").stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
        let start = line(proc.stdout.take().unwrap());
        assert_eq!(start["version"], freehand::runtime::agent::VERSION);
        let (base, token) = start["url"].as_str().unwrap().split_once("/?token=").unwrap();
        assert!(base.starts_with("http://127.0.0.1:") && token.len() >= 32);
        let client = ureq::AgentBuilder::new().try_proxy_from_env(false).timeout(Duration::from_secs(10)).build();
        Self { _tmp: tmp, cwd, home, token: token.into(), base: base.into(), proc, client }
    }

    fn restart(mut self) -> Self {
        let tmp = std::mem::replace(&mut self._tmp, tempfile::tempdir().unwrap());
        let cwd = self.cwd.clone();
        let home = self.home.clone();
        drop(self);
        let (_, _, _, mut cmd) = sandbox();
        cmd.current_dir(&cwd).env("HOME", home.parent().unwrap()).env("FREEHAND_HOME", &home);
        Self::launch(tmp, cwd, home, cmd)
    }

    fn req(&self, path: &str) -> ureq::Request {
        self.client.get(&format!("{}{path}", self.base)).set("Authorization", &format!("Bearer {}", self.token))
    }
    fn get(&self, path: &str) -> Value {
        let resp = answer(self.req(path).call());
        let (status, body) = (resp.status(), decoded(resp));
        assert_eq!(status, 200, "{path}: {body}");
        body
    }
    fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = answer(
            self.client
                .post(&format!("{}{path}", self.base))
                .set("Authorization", &format!("Bearer {}", self.token))
                .set("Content-Type", "application/json")
                .send_string(&pyjson::dumps(&body)),
        );
        (r.status(), decoded(r))
    }
    fn ok(&self, path: &str, body: Value) -> Value {
        let (status, response) = self.post(path, body);
        assert_eq!(status, 200, "{path}");
        response
    }
    fn create(&self) -> String {
        self.ok("/api/trust", json!({"trusted":true}));
        self.ok("/api/sessions", json!({}))["id"].as_str().unwrap().into()
    }
    fn wait_idle(&self, path: &str) -> Value {
        let start = Instant::now();
        loop {
            let v = self.get(path);
            if v["state"]["busy"] == false {
                return v;
            }
            assert!(start.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}
impl Drop for App {
    fn drop(&mut self) {
        use rustix::process::{kill_process, Pid, Signal};
        let _ = kill_process(Pid::from_child(&self.proc), Signal::INT);
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let Ok(Some(exit)) = self.proc.try_wait() {
                if !std::thread::panicking() {
                    assert!(exit.success())
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = self.proc.kill();
        let _ = self.proc.wait();
        if !std::thread::panicking() {
            panic!("web failed to stop")
        }
    }
}

#[test]
fn loopback_only_with_exact_host_origin_and_scoped_session_tickets() {
    let a = App::start(None);
    let root = answer(a.client.get(&a.base).call());
    assert!(root.header("Content-Security-Policy").unwrap().contains("frame-ancestors 'none'"));
    assert!(root.into_string().unwrap().contains("<title>FreehandR</title>"));
    for path in ["/app.css", "/app.js", "/api/model-icons/anthropic.svg"] {
        assert_eq!(answer(a.req(path).call()).status(), 200);
        assert_eq!(answer(a.req(path).set("Host", "different.local:80").call()).status(), 403);
    }
    assert_eq!(answer(a.client.get(&format!("{}/api/state", a.base)).call()).status(), 403);
    assert_eq!(answer(a.req("/api/state").set("Origin", "https://example.org").call()).status(), 403);
    assert_eq!(a.get("/api/state")["cwd"], json!(a.cwd));
    assert_eq!(a.post("/api/sessions", json!({})).1["code"], "needs_trust");
    let sid = a.create();
    let path = format!("/api/sessions/{sid}");
    let state = a.get(&path);
    let ticket = state["asset_ticket"].as_str().unwrap();
    let attach = |p: &str| answer(a.client.get(&format!("{}{p}", a.base)).query("ticket", ticket).call()).status();
    for p in ["/api/state", &format!("{path}/context"), &format!("{path}/export")] {
        assert_eq!(attach(p), 403);
    }
    std::fs::write(a.cwd.join("pixel.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let req = a.client.get(&format!("{}{path}/file", a.base)).query("path", "pixel.png").query("ticket", ticket);
    assert_eq!(answer(req.call()).status(), 200);
    let prompt = std::fs::read_to_string(a.home.join("sessions").join(sid).join("prompt.md")).unwrap();
    assert!(prompt.starts_with(session::PROMPT) && prompt.contains("## Displaying images"));
    assert!(prompt.ends_with(session::INTERACTIVE_NOTE));
}

#[test]
fn rejects_ambiguous_or_unauthorized_posts_and_closes_instead_of_parsing_their_body() {
    let a = App::start(None);
    let host = a.base.strip_prefix("http://").unwrap();
    for (extra, status) in [
        ("Content-Length: 9999999999", 413),
        ("Content-Length: 1\r\nContent-Length: 2", 400),
        ("Content-Length: 0\r\nOrigin: null", 403),
        ("Content-Length: 0\r\nHost: other", 400),
        ("Transfer-Encoding: chunked", 400),
        ("Content-Length: -1", 400),
    ] {
        let mut sock = TcpStream::connect(host).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let auth = format!("Authorization: Bearer {}", a.token);
        write!(
            sock,
            "POST /api/trust HTTP/1.1\r\nHost: {host}\r\n{auth}\r\nContent-Type: application/json\r\n\
            {extra}\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        sock.read_to_string(&mut response).unwrap();
        assert!(response.starts_with(&format!("HTTP/1.1 {status} ")));
        assert!(response.to_lowercase().contains("connection: close"));
    }
    assert_eq!(a.get("/api/state")["trust"], Value::Null);
}

#[test]
fn http11_keeps_connection_alive_by_default_and_state_supports_etag_304() {
    let a = App::start(None);
    let host = a.base.strip_prefix("http://").unwrap();
    let mut sock = TcpStream::connect(host).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let auth = format!("Authorization: Bearer {}", a.token);
    // Two HTTP/1.1 requests over one socket without explicit Connection: keep-alive on the first.
    write!(
        sock,
        "GET /api/state HTTP/1.1\r\nHost: {host}\r\n{auth}\r\n\r\n\
         GET /api/ping HTTP/1.1\r\nHost: {host}\r\n{auth}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    sock.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    assert!(response.to_lowercase().contains("connection: keep-alive"), "{response}");
    assert!(response.contains("\"pid\""), "second request over keep-alive failed: {response}");
    let etag = response
        .lines()
        .find_map(|l| l.strip_prefix("ETag: ").or_else(|| l.strip_prefix("etag: ")))
        .expect("ETag header on /api/state")
        .trim()
        .to_owned();
    let mut sock2 = TcpStream::connect(host).unwrap();
    sock2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    write!(
        sock2,
        "GET /api/state HTTP/1.1\r\nHost: {host}\r\n{auth}\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut resp304 = String::new();
    sock2.read_to_string(&mut resp304).unwrap();
    assert!(resp304.starts_with("HTTP/1.1 304 Not Modified\r\n"), "{resp304}");
}

#[test]
fn draft_revisions_merge_tabs_and_roll_back_a_bad_patch() {
    let a = App::start(None);
    let state = "/api/workbench/state";
    let patch =
        |seq: i64, n: &str, v: &str| a.ok(state, json!({"changes":{"freehand.drafts":{(n):v}},"client":"a","seq":seq}));
    patch(2, "left", "kept");
    patch(1, "left", "stale");
    patch(1, "right", "also");
    assert!(a.post(state, json!({"changes":{"theme":"light","unknown":"bad"}})).0 >= 400);
    let values = a.get(state);
    let drafts: Value = serde_json::from_str(values["freehand.drafts"].as_str().unwrap()).unwrap();
    assert_eq!(drafts, json!({"left":"kept","right":"also"}));
    assert!(values.get("theme").is_none());
    let perm = std::fs::metadata(a.home.join("workbench.sqlite3")).unwrap().permissions();
    assert_eq!(perm.mode() & 0o777, 0o600);
}

#[test]
fn persistent_effort_follows_the_web_sessions_model() {
    let fake = serve(vec![responses_text("verified"), responses_text("done")]);
    let app = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", app.create());
    let config = format!("{path}/config");
    let effort = json!({"key":"reasoning_effort","value":"persistent"});
    assert!(app.post(&config, effort.clone()).0 >= 400);
    let model = app.ok(&config, json!({"key":"model","value":"gpt-6.3-astra"}));
    assert!(model["state"]["efforts"].as_array().unwrap().contains(&json!("persistent")));
    assert_eq!(app.ok(&config, effort)["state"]["reasoning_effort"], "persistent");
    app.ok(&format!("{path}/message"), json!({"text":"check"}));
    app.wait_idle(&path);
    let other = app.ok(&config, json!({"key":"model","value":"offline"}));
    assert_eq!(other["state"]["reasoning_effort"], "high");
    app.ok(&format!("{path}/message"), json!({"text":"next"}));
    app.wait_idle(&path);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests[0].body["reasoning"]["effort"], "disabled");
    assert_eq!(requests[1].body["reasoning"]["effort"], "high");
    assert!(!requests[1].body["input"].to_string().contains("<persistent_mode>"));
}

#[test]
fn a_real_turn_is_shared_with_the_cli_and_can_be_exported_and_replayed() {
    let server = serve(vec![responses_call("id", "printf ready > item.txt; cat item.txt"), responses_text("done")]);
    let a = App::start(Some(&server));
    let sid = a.create();
    let path = format!("/api/sessions/{sid}");
    assert_eq!(a.ok(&format!("{path}/message"), json!({"text":"write it"}))["result"], "started");
    let read = a.wait_idle(&path);
    assert_eq!(read["state"]["model_calls"], 2);
    assert_eq!(read["history"][1]["output"], "ready");
    assert_eq!(read["history"][2]["text"], "done");
    assert_eq!(read["history"][3]["files"][0]["path"], "item.txt");
    let dir = a.home.join("sessions").join(&sid);
    assert_eq!(session::info(&dir).unwrap().title, "write it");
    let html = answer(a.req(&format!("{path}/export")).call());
    assert_eq!(html.header("Content-Security-Policy"), Some("sandbox"));
    assert!(html.into_string().unwrap().contains("write it"));
    assert_eq!(a.get("/api/state")["sessions"][0]["id"], sid);
}

#[test]
fn web_undo_protects_other_edits_and_can_put_them_back_after_forcing_a_rewind() {
    let server = serve(vec![responses_call("edit", "echo model > page"), responses_text("done")]);
    let a = App::start(Some(&server));
    let path = format!("/api/sessions/{}", a.create());
    let file = a.cwd.join("page");
    std::fs::write(&file, "before\n").unwrap();
    a.ok(&format!("{path}/message"), json!({"text":"edit page"}));
    a.wait_idle(&path);
    let changes = a.get(&format!("{path}/changes"));
    assert_eq!(changes["label"], "edit page");
    assert!(changes["patch"].as_str().unwrap().contains("+model"));
    assert_eq!(answer(a.req(&format!("{path}/changes?commit=HEAD")).call()).status(), 400);
    std::fs::write(&file, "mine\n").unwrap();
    let preview = a.get(&format!("{path}/rewind-preview?n=0"));
    assert_eq!(preview["files"][0]["conflict"], true);
    assert_eq!(a.post(&format!("{path}/undo"), json!({})).0, 409);
    let rewind = format!("{path}/rewind");
    assert_eq!(a.post(&rewind, json!({"n":0,"what":"both"})).0, 409);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine\n");
    let result = a.ok(&rewind, json!({"n":0,"what":"both","force":true}));
    assert_eq!(result["overwritten"], json!(["page"]));
    assert_eq!(result["text"], "edit page");
    assert_eq!(result["history"], json!([]));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");
    a.ok(&format!("{path}/put-back"), json!({}));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine\n");
    assert_eq!(a.post(&format!("{path}/put-back"), json!({})).0, 409);
}

#[test]
fn a_branch_ends_at_the_chosen_reply_and_only_conversation_rewind_is_allowed_while_the_folder_is_busy() {
    let server = serve(vec![responses_text("one"), responses_text("two")]);
    let a = App::start(Some(&server));
    let path = format!("/api/sessions/{}", a.create());
    for _ in 0..2 {
        a.ok(&format!("{path}/message"), json!({"text":"same"}));
        a.wait_idle(&path);
    }
    let branch = a.ok(&format!("{path}/branch"), json!({"n":0}));
    let id = branch["id"].as_str().unwrap();
    let copy = a.get(&format!("/api/sessions/{id}"));
    assert_eq!(copy["history"].as_array().unwrap().len(), 2);
    assert_eq!(copy["history"][1]["text"], "one");
    let source = a.get(&format!("{path}/context"));
    let replies = |ctx: &Value| {
        ctx["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["kind"] == "assistant")
            .map(|v| v["preview"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(replies(&source), ["one", "two"]);
    let _lock = util::FileLock::exclusive(&a.home.join("sessions").join(id).join(".state/session.lock")).unwrap();
    assert!(a.get(&format!("{path}/rewind-preview?n=1"))["off"].as_str().unwrap().contains("Another"));
    let rewind = format!("{path}/rewind");
    let (status, err) = a.post(&rewind, json!({"n":1,"what":"both"}));
    assert_eq!(status, 409);
    assert_eq!(err["code"], "folder_busy");
    let result = a.ok(&rewind, json!({"n":1,"what":"conversation"}));
    assert_eq!(result["history"], copy["history"]);
    assert_eq!(replies(&a.get(&format!("{path}/context"))), ["one"]);
}

#[test]
fn a_private_background_service_is_reused_replaced_and_exits_when_idle() {
    let (_tmp, _cwd, home, mut command) = sandbox();
    command.arg("--background").env("FREEHAND_WEB_IDLE_S", "3");
    let mut launch = |name: &str| {
        let output = command.env("FREEHAND_WEB_BUILD", name).output().unwrap();
        assert!(output.status.success());
        line(output.stdout.as_slice())
    };
    let path = home.join("web.json");
    let first = launch("first");
    assert_eq!(first["reused"], false);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(util::read_json(&path).unwrap()["build"], "first");
    let same = launch("first");
    assert!(same["url"] == first["url"] && same["reused"] == true && same["stale"] == false);
    let second = launch("second");
    assert!(second["url"] != first["url"] && second["reused"] == false);
    assert_eq!(util::read_json(&path).unwrap()["build"], "second");
    let end = Instant::now() + Duration::from_secs(12);
    while path.exists() {
        assert!(Instant::now() < end, "idle service did not exit");
        std::thread::sleep(Duration::from_millis(80));
    }
    assert!(std::fs::read(home.join("web.log")).unwrap().is_empty());
}

#[test]
fn closing_the_last_event_stream_allows_a_short_idle_service_to_exit() {
    let (tmp, cwd, home, mut command) = sandbox();
    command.args(["--daemon"]).env("FREEHAND_WEB_IDLE_S", "2").env("FREEHAND_WEB_BUILD", "events");
    let proc = command.stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap();
    let address = home.join("web.json");
    until(|| address.exists());
    let details = util::read_json(&address).unwrap();
    let (base, token) = details["url"].as_str().unwrap().split_once("/?token=").unwrap();
    let client = ureq::AgentBuilder::new().try_proxy_from_env(false).timeout(Duration::from_secs(8)).build();
    let a = App { _tmp: tmp, cwd, home, token: token.into(), base: base.into(), proc, client };
    let sid = a.create();
    let response = answer(a.req(&format!("/api/sessions/{sid}/events")).call());
    assert_eq!(response.status(), 200);
    let mut stream = BufReader::new(response.into_reader());
    let mut event = String::new();
    while !event.contains("data: ") {
        assert!(stream.read_line(&mut event).unwrap() > 0);
    }
    std::thread::sleep(Duration::from_secs(3));
    assert!(address.exists(), "an open event stream must keep the service alive");
    drop(stream);
    until(|| !address.exists());
}

#[test]
fn partial_headers_and_body_can_arrive_on_separate_reads() {
    let a = App::start(None);
    let host = a.base.strip_prefix("http://").unwrap();
    let mut socket = TcpStream::connect(host).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let pieces = [
        format!("POST /api/trust HTTP/1.1\r\nHost: {host}\r\n"),
        format!("Authorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n", a.token),
        "{\"trusted\":".to_string(),
        "true}".to_string(),
    ];
    for piece in pieces {
        socket.write_all(piece.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(60));
    }
    let mut response = String::new();
    socket.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "));
    assert_eq!(a.get("/api/state")["trust"], true);
}

#[test]
fn discovery_lists_keyless_models_and_reports_only_the_safe_reason_for_failure() {
    let fake = serve(vec![
        Reply::Status(401, "not for the client".into()),
        Reply::Status(200, r#"{"data":[{"id":"local-model"}]}"#.into()),
    ]);
    let a = App::start(Some(&fake));
    let r = answer(a.req("/api/models").call());
    assert_eq!(r.status(), 502);
    let error = decoded(r);
    assert_eq!(error["code"], "discovery_unauthorized");
    assert!(error["error"].as_str().unwrap().contains("HTTP 401"));
    assert!(!error.to_string().contains("not for the client"));
    let id = a.create();
    let data = a.get(&format!("/api/sessions/{id}/models"));
    assert_eq!(data["models"], json!(["local-model"]));
    assert!(fake.requests.lock().unwrap().iter().all(|r| r.header("Authorization").is_none()));
}

#[test]
fn documents_use_scoped_paths_inline_data_and_attachments_on_the_application_origin() {
    let a = App::start(None);
    let path = format!("/api/sessions/{}", a.create());
    let doc = a.cwd.join("report (1).pdf");
    std::fs::write(&doc, b"%PDF-1.7\n").unwrap();
    let info = a.get(&format!("{path}/file-preview?path=report%2520(1).pdf"));
    assert_eq!(info["kind"], "pdf");
    let ticket = a.get(&path)["asset_ticket"].as_str().unwrap().to_string();
    let pdf = answer(
        a.client.get(&format!("{}{path}/pdf", a.base)).query("path", "report (1).pdf").query("ticket", &ticket).call(),
    );
    assert_eq!(pdf.header("Content-Type"), Some("application/pdf"));
    assert_eq!(pdf.header("Content-Disposition"), Some("inline"));
    std::fs::write(&doc, b"wrong").unwrap();
    assert_eq!(answer(a.req(&format!("{path}/pdf?path=report%20(1).pdf")).call()).status(), 415);
    std::fs::write(a.cwd.join("data.csv"), "\u{feff}first,\"two, three\"\r\n\"four\nlines\",five\n").unwrap();
    let csv = a.get(&format!("{path}/file-preview?path=data.csv"));
    assert_eq!(csv["rows"], json!([["first", "two, three"], ["four\nlines", "five"]]));
    for raw in ["~other/file", "%7Eother/file"] {
        assert_eq!(answer(a.req(&format!("{path}/file-preview")).query("path", raw).call()).status(), 400);
    }
    std::fs::write(a.cwd.join("line.bin"), b"a\0b").unwrap();
    assert_eq!(answer(a.req(&format!("{path}/file-preview?path=line.bin")).call()).status(), 415);
    std::os::unix::fs::symlink("/etc/hosts", a.cwd.join("outside")).unwrap();
    for bad in ["outside", "file://other/place", "file:relative", "https://example.invalid", "%00", "//network/name"] {
        for route in ["file-info", "file-preview", "download"] {
            assert!(matches!(answer(a.req(&format!("{path}/{route}")).query("path", bad).call()).status(), 400 | 404));
        }
    }
    std::fs::write(a.cwd.join("app.sh"), "echo should-not-run").unwrap();
    let action = format!("{path}/file-action");
    assert_eq!(a.post(&action, json!({"path":"app.sh","action":"open"})).0, 415);
    assert_eq!(a.post(&action, json!({"path":"app.sh","action":"editor","editor":"unknown"})).0, 415);
    let get = answer(a.req(&format!("{path}/download?path=app.sh")).call());
    assert_eq!(get.header("Content-Type"), Some("application/octet-stream"));
    assert!(get.header("Content-Disposition").unwrap().starts_with("attachment;"));
    assert!(get.header("Content-Security-Policy").unwrap().contains("default-src 'none'"));
}

#[test]
fn html_runs_only_on_a_separate_origin_with_limited_asset_grants() {
    let a = App::start(None);
    let path = format!("/api/sessions/{}", a.create());
    let folder = a.cwd.join("site");
    std::fs::create_dir_all(folder.join("assets")).unwrap();
    std::fs::write(folder.join("index #1.html"), "<h1>hello</h1>").unwrap();
    std::fs::write(folder.join("assets/theme.css"), "h1{}").unwrap();
    std::fs::write(folder.join("other.txt"), "private").unwrap();
    std::fs::write(folder.join(".env.json"), "{}").unwrap();
    std::fs::write(a.cwd.join("outside.js"), "unrelated").unwrap();
    std::os::unix::fs::symlink(a.cwd.join("outside.js"), folder.join("link.js")).unwrap();
    std::os::unix::fs::symlink(folder.join(".env.json"), folder.join("data.json")).unwrap();
    let preview = a.get(&format!("{path}/file-preview?path=site/index%20%231.html"));
    assert_eq!(preview["kind"], "html");
    let url = preview["preview_url"].as_str().unwrap();
    let base = url.rsplit_once('/').unwrap().0;
    let origin = url::Url::parse(url).unwrap().origin().ascii_serialization();
    assert_ne!(origin, a.base);
    let doc = answer(a.client.get(url).call());
    assert_eq!(doc.header("Content-Type"), Some("text/html; charset=utf-8"));
    let policy = doc.header("Content-Security-Policy").unwrap();
    assert!(policy.contains("sandbox allow-scripts") && !policy.contains("allow-same-origin"));
    assert!(policy.contains(&format!("connect-src {base}/;")));
    assert_eq!(doc.into_string().unwrap(), "<h1>hello</h1>");
    assert_eq!(answer(a.client.get(&format!("{base}/assets/theme.css?v=2")).call()).status(), 200);
    for route in ["link.js", "data.json", ".env.json", "other.txt", "%2e%2e/outside.js", "%2fetc/hosts"] {
        assert_eq!(answer(a.client.get(&format!("{base}/{route}")).call()).status(), 404);
    }
    let unknown = answer(a.client.get(&format!("{origin}/api/state")).call());
    assert_eq!(unknown.status(), 404);
    assert!(unknown.header("Content-Security-Policy").unwrap().contains("connect-src 'none';"));
    assert_eq!(answer(a.req("/api/state").set("Origin", &origin).call()).status(), 403);
}

#[test]
fn workspace_files_copies_trash_and_cleanup_preserve_ownership() {
    let a = App::start(None);
    let sid = a.ok("/api/sessions", json!({"project":null}))["id"].as_str().unwrap().to_owned();
    let root = a.home.join("workspaces").join(&sid);
    let workspace = "/api/workbench/workspaces";
    std::fs::write(root.join("report.txt"), "local").unwrap();
    std::os::unix::fs::symlink(&a.cwd, root.join("outside")).unwrap();
    let files = format!("/api/workbench/files?session={sid}");
    assert_eq!(a.get(&files)["items"].as_array().unwrap().len(), 1);
    assert_eq!(answer(a.req(&format!("{files}&path=outside")).call()).status(), 403);
    assert_eq!(a.get(workspace)["items"][0]["bytes"], 5);
    let target = a.cwd.join("copy");
    let copy = json!({"session":sid,"destination":target});
    assert_eq!(a.ok("/api/workbench/promote", copy.clone())["original_kept"], true);
    assert_eq!(std::fs::read_to_string(target.join("report.txt")).unwrap(), "local");
    assert!(target.join("outside").is_symlink());
    assert_eq!(a.post("/api/workbench/promote", copy).0, 409);
    assert_eq!(a.post("/api/workbench/save-as", json!({"session":sid,"destination":root.join("self")})).0, 400);
    let chosen = json!({"id":sid,"confirm":sid});
    let delete = format!("/api/sessions/{sid}/delete");
    let cleanup = "/api/workbench/cleanup";
    assert_eq!(a.post(cleanup, chosen.clone()).0, 409);
    a.ok(&delete, json!({}));
    assert_eq!(a.get(workspace)["items"][0]["owners"][0]["trash"], true);
    assert_eq!(a.post(cleanup, chosen.clone()).0, 409);
    a.ok("/api/workbench/restore", chosen.clone());
    assert_eq!(a.get(workspace)["items"][0]["owners"][0]["trash"], false);
    a.ok(&delete, json!({}));
    assert_eq!(a.post("/api/workbench/purge", json!({"id":sid})).0, 400);
    a.ok("/api/workbench/purge", chosen.clone());
    a.ok(cleanup, chosen);
    assert!(!root.exists());
    assert_eq!(std::fs::read_to_string(target.join("report.txt")).unwrap(), "local");
}

#[test]
fn an_invalid_config_can_be_repaired_only_with_confirmation_and_its_contents_are_saved() {
    let a = App::start(None);
    let path = a.home.join("config.json");
    std::fs::write(&path, b"{bad").unwrap();
    let health = "/api/workbench/health";
    assert_eq!(a.get(health)["config_ok"], false);
    assert_eq!(a.post("/api/sessions", json!({"project":null})).0, 409);
    let repair = "/api/workbench/repair-config";
    assert_eq!(a.post(repair, json!({})).0, 400);
    let reply = a.ok(repair, json!({"confirm":true}));
    assert_eq!(std::fs::read(reply["backup"].as_str().unwrap()).unwrap(), b"{bad");
    assert_eq!(a.get(health)["config_ok"], true);
    assert_eq!(util::read_json(&path).unwrap(), json!({}));
    assert_eq!(a.post(repair, json!({"confirm":true})).0, 400);
}

#[test]
fn terminal_has_a_controlling_pty_is_private_and_blocks_workspace_removal() {
    let a = App::start(None);
    let other = a.create();
    let sid = a.ok("/api/sessions", json!({"project":null}))["id"].as_str().unwrap().to_owned();
    let api = "/api/workbench/terminal";
    let t = a.ok(api, json!({"session":sid,"action":"start","name":"test"}));
    assert_eq!(t["owner"], sid);
    let id = &t["id"];
    assert_eq!(a.post(api, json!({"session":other,"id":id,"action":"close"})).0, 404);
    assert_eq!(a.get("/api/ping")["busy"], true);
    let delete = format!("/api/sessions/{sid}/delete");
    assert_eq!(a.post(&delete, json!({})).0, 409);
    let destination = a.cwd.join("should-not-move");
    let args = json!({"session":sid,"destination":destination,"move":true,"confirm":true});
    assert_eq!(a.post("/api/workbench/promote", args).0, 409);
    a.ok(api, json!({"session":sid,"id":id,"action":"resize","rows":43,"cols":101}));
    let input = |text: &str| a.ok(api, json!({"session":sid,"id":id,"action":"input","text":text}));
    let until = |after: u64, expected: &str| {
        let start = Instant::now();
        loop {
            let result = a.get(&format!("/api/workbench/terminals?session={sid}&after={after}"));
            let item = &result["items"][0];
            assert_eq!(item["reset"], false);
            if item["output"].as_str().unwrap().contains(expected) {
                break item["cursor"].as_u64().unwrap();
            }
            assert!(
                start.elapsed() < Duration::from_secs(6),
                "missing output from terminal {expected:?}, exit {:?}, cursor {:?}",
                item["exit"],
                item["cursor"]
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    input("stty size; sleep 30\n");
    let cursor = until(0, "43 101");
    input("\u{3}");
    input("printf 'after-%s 🦀\\n' interrupt\n");
    until(cursor, "after-interrupt 🦀");
    assert_eq!(a.get(&format!("/api/sessions/{sid}"))["history"], json!([]));
    a.ok(api, json!({"session":sid,"id":id,"action":"close"}));
    assert_eq!(a.get("/api/ping")["busy"], false);
    a.ok(&delete, json!({}));
}

fn project_git(cwd: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", cwd.parent().unwrap())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn init_repo(a: &App) {
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "Project test"],
        vec!["config", "user.email", "test@example.invalid"],
        vec!["config", "commit.gpgsign", "false"],
    ] {
        project_git(&a.cwd, &args);
    }
    std::fs::write(a.cwd.join("data"), "base\n").unwrap();
    project_git(&a.cwd, &["add", "data"]);
    project_git(&a.cwd, &["commit", "-qm", "initial"]);
}

#[test]
fn worktree_session_inherits_project_trust_and_merge_back_leaves_unrelated_edits_intact() {
    let a = App::start(None);
    init_repo(&a);
    a.ok("/api/trust", json!({"trusted":true}));
    let new = json!({"worktree":{"branch":"feature/test","base":"main"}});
    let sid = a.ok("/api/sessions", new.clone())["id"].as_str().unwrap().to_owned();
    let dir = a.home.join("sessions").join(&sid);
    let info = session::info(&dir).unwrap();
    let work = PathBuf::from(info.cwd().unwrap());
    assert_ne!(work, a.cwd);
    assert_eq!(info.project().unwrap(), a.cwd.to_str().unwrap());
    assert_eq!(info.data["worktree"], new["worktree"]);
    assert_eq!(util::read_json(&dir.join("config.json")).unwrap()["project_instructions"], true);
    assert_eq!(a.post("/api/sessions", new).0, 409);
    let git = "/api/workbench/git";
    let merge = json!({"session":sid,"action":"merge-back","confirm":true});
    let summary = format!("/api/workbench/git-summary?session={sid}&pr=0");
    std::fs::write(work.join("data"), "new\n").unwrap();
    assert_eq!(a.get(&summary)["quick"]["action"], "commit");
    assert_eq!(a.post(git, merge.clone()).0, 409);
    a.ok(git, json!({"session":sid,"action":"commit-all","message":"in the worktree"}));
    std::fs::write(a.cwd.join("data"), "my edit\n").unwrap();
    assert_eq!(a.post(git, merge.clone()).0, 409);
    assert_eq!(std::fs::read_to_string(a.cwd.join("data")).unwrap(), "my edit\n");
    std::fs::write(a.cwd.join("data"), "base\n").unwrap();
    let result = a.ok(git, merge);
    assert_eq!(result["into"], "main");
    assert_eq!(std::fs::read_to_string(a.cwd.join("data")).unwrap(), "new\n");
}

#[test]
fn git_actions_use_literal_paths_and_guard_destructive_and_remote_operations() {
    let a = App::start(None);
    init_repo(&a);
    let sid = a.create();
    let git = "/api/workbench/git";
    for file in ["[ax]", "a", "x"] {
        std::fs::write(a.cwd.join(file), "input\n").unwrap();
    }
    a.ok(git, json!({"session":sid,"action":"stage","paths":["[ax]"]}));
    assert_eq!(project_git(&a.cwd, &["diff", "--cached", "--name-only"]), "[ax]");
    let diff = a.get(&format!("/api/workbench/git-diff?session={sid}&path=%5Bax%5D&staged=1"));
    assert!(diff["patch"].as_str().unwrap().contains("+input"));
    for op in ["stage", "unstage", "discard"] {
        assert_eq!(a.post(git, json!({"session":sid,"action":op,"paths":["../outside"],"confirm":true})).0, 403);
    }
    for op in ["fetch", "pull", "push", "commit-push", "create-pr", "discard"] {
        assert_eq!(a.post(git, json!({"session":sid,"action":op,"paths":["data"]})).0, 400);
    }
    assert_eq!(
        a.post(
            git,
            json!({"session":sid,"action":"remote-add","name":"origin",
        "url":"ext::not-a-url","confirm":true})
        )
        .0,
        400
    );
    assert_eq!(project_git(&a.cwd, &["remote"]), "");
    let head = project_git(&a.cwd, &["rev-parse", "--short", "HEAD"]);
    let commit = a.get(&format!("/api/workbench/git-commit?session={sid}&commit={head}"));
    assert!(commit["patch"].as_str().unwrap().contains("+base"));
}

#[test]
fn git_patch_headers_show_non_ascii_names_for_changes_and_commits() {
    let a = App::start(None);
    init_repo(&a);
    let sid = a.create();
    let file = "тест.txt";
    project_git(&a.cwd, &["config", "core.quotePath", "true"]);
    std::fs::write(a.cwd.join(file), "text\n").unwrap();
    project_git(&a.cwd, &["add", file]);
    let diff = a.get(&format!("/api/workbench/git-diff?session={sid}&path=%D1%82%D0%B5%D1%81%D1%82.txt&staged=1"));
    project_git(&a.cwd, &["commit", "-qm", "add file"]);
    let head = project_git(&a.cwd, &["rev-parse", "HEAD"]);
    let commit = a.get(&format!("/api/workbench/git-commit?session={sid}&commit={head}"));
    for response in [diff, commit] {
        assert!(response["patch"].as_str().unwrap().contains("+++ b/тест.txt"));
    }
}

#[test]
fn scripts_are_opt_in_stored_in_user_settings_and_limited_to_sidebar_projects() {
    let a = App::start(None);
    let sid = a.create();
    let path = "/api/workbench/scripts";
    let script = json!({"name":"Say hi","command":"echo ok","setup":true});
    a.ok(path, json!({"folder":a.cwd,"items":[script]}));
    assert_eq!(a.get(&format!("{path}?session={sid}"))["items"][0], script);
    assert_eq!(a.post(path, json!({"folder":"/","items":[]})).0, 404);
    assert_eq!(a.post(path, json!({"session":sid,"items":[{"name":"bad","command":"a\nb"}]})).0, 400);
    assert_eq!(std::fs::read_dir(&a.cwd).unwrap().count(), 0);
}

#[test]
fn a_conflicting_merge_back_is_aborted_without_changing_the_project() {
    let a = App::start(None);
    init_repo(&a);
    a.ok("/api/trust", json!({"trusted":true}));
    let new = a.ok("/api/sessions", json!({"worktree":{"branch":"alternative"}}));
    let id = new["id"].as_str().unwrap();
    let info = session::info(&a.home.join("sessions").join(id)).unwrap();
    let work = PathBuf::from(info.cwd().unwrap());
    for (p, content) in [(&a.cwd, "original"), (&work, "from worktree")] {
        std::fs::write(p.join("data"), content).unwrap();
        project_git(p, &["commit", "-qam", content]);
    }
    let head = project_git(&a.cwd, &["rev-parse", "HEAD"]);
    let (status, error) = a.post("/api/workbench/git", json!({"action":"merge-back","session":id,"confirm":true}));
    assert_eq!(status, 409);
    assert!(error["error"].as_str().unwrap().contains("conflicts"));
    assert_eq!(project_git(&a.cwd, &["rev-parse", "HEAD"]), head);
    assert_eq!(project_git(&a.cwd, &["status", "--porcelain"]), "");
    assert_eq!(std::fs::read_to_string(a.cwd.join("data")).unwrap(), "original");
    assert_eq!(std::fs::read_to_string(work.join("data")).unwrap(), "from worktree");
}

#[test]
fn title_source_is_a_global_preference_independent_of_the_chat_connection() {
    let fake = serve(vec![]);
    let app = App::start(Some(&fake));
    let api = "/api/settings";
    let file = app.home.join("config.json");
    let mut expected = util::read_json(&file).unwrap();
    assert_eq!(app.get(api)["values"]["session_titles"], "off");
    for mode in ["codex", "auto", "off"] {
        let updated = app.ok(api, json!({"key":"session_titles","value":mode}));
        assert_eq!(updated["values"]["session_titles"], mode);
        expected["session_titles"] = json!(mode);
        assert_eq!(util::read_json(&file).unwrap(), expected);
    }
    for bad in [json!(true), json!("other")] {
        assert_eq!(app.post(api, json!({"key":"session_titles","value":bad})).0, 400);
    }
    assert_eq!(util::read_json(&file).unwrap(), expected);
    app.ok(api, json!({"key":"session_titles","value":null}));
    assert!(util::read_json(&file).unwrap().get("session_titles").is_none());
    assert_eq!(app.get(api)["values"]["session_titles"], "auto");
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn default_titles_follow_chatgpt_plan_access_without_saving_a_choice() {
    let app = App::start(None);
    let api = "/api/settings";
    let mode = || app.get(api)["values"]["session_titles"].clone();
    let sign_in = |plan: bool| {
        // Only presence flags are needed for the settings page. Never start a turn with this account.
        let data = json!({"active":"test","accounts":{"test":{"refresh_token":true,"plan_usage":plan}}});
        util::write_json(&app.home.join("auth.json"), &data).unwrap();
    };
    assert_eq!(mode(), "auto");
    sign_in(false);
    assert_eq!(mode(), "auto");
    sign_in(true);
    assert_eq!(mode(), "codex");
    assert!(!app.home.join("config.json").exists());
    for explicit in ["auto", "off"] {
        app.ok(api, json!({"key":"session_titles","value":explicit}));
        assert_eq!(mode(), explicit);
    }
    app.ok(api, json!({"key":"session_titles","value":null}));
    assert_eq!(mode(), "codex");
    std::fs::remove_file(app.home.join("auth.json")).unwrap();
    assert_eq!(mode(), "auto");
}

#[test]
fn the_settings_page_manages_keys_skills_and_mcp_without_echoing_values() {
    let a = App::start(None);
    let settings = "/api/settings";
    assert_eq!(a.get(settings)["current"], "openai");
    let input = uuid::Uuid::new_v4().to_string();
    let saved = a.ok("/api/login", json!({"service":"deepseek","key":input}));
    assert!(!saved.to_string().contains(&input));
    assert_eq!(saved["current"], "deepseek");
    assert_eq!(saved["connection_credential"]["source"], "saved");
    assert_eq!(a.get("/api/state")["ready"], true);
    assert_eq!(a.post(settings, json!({"key":"next_question","value":1})).0, 400);
    assert_eq!(a.post(settings, json!({"key":"model","value":"no"})).0, 400);
    a.ok(settings, json!({"key":"notify","value":"bell"}));
    let add = json!({"name":"tooling","command_line":"\"/path with spaces/test\" \"\"","pairs_line":"ARG=\"a b\""});
    let shown = a.ok("/api/mcp", add);
    assert_eq!(shown["mcp"][0]["kind"], "command");
    let data = util::read_json(&a.home.join("config.json")).unwrap();
    assert_eq!(data["mcp_servers"]["tooling"]["env"]["ARG"], "a b");
    assert_eq!(data["mcp_servers"]["tooling"]["args"], json!([""]));
    assert_eq!(a.post("/api/mcp", json!({"name":"bad","command_line":"\"unterminated"})).0, 400);
    a.ok("/api/mcp", json!({"name":"tooling","remove":true}));
    let skill = "/api/workbench/skill";
    let body = json!({"name":"writer","text":"---\nname: writer\ndescription: Edit text\n---\nRevise."});
    a.ok(skill, body.clone());
    assert_eq!(a.post(skill, body).0, 409);
    assert_eq!(a.get(settings)["skills"][0]["name"], "writer");
    assert_eq!(a.post(skill, json!({"name":"../escape","text":"invalid"})).0, 400);
    a.ok(skill, json!({"name":"writer","remove":true,"confirm":true}));
    assert_eq!(a.get("/api/workbench/skills")["items"], json!([]));
    a.ok("/api/logout", json!({"service":"deepseek"}));
    assert_eq!(a.get(settings)["connection_credential"]["ready"], false);
}

#[test]
fn advanced_settings_validate_the_entire_change_before_writing_and_keep_sessions_independent() {
    let a = App::start(None);
    let sid = a.create();
    let api = "/api/workbench/advanced";
    let cfg = json!({"compaction":{"enabled":true,"threshold_tokens":100000},
        "model_options":{"local":{"service_tier":"fast"}}});
    a.ok(api, json!({"values":cfg}));
    let before = a.get(api)["values"].clone();
    assert_eq!(before["compaction"], cfg["compaction"]);
    assert_eq!(a.get(&format!("/api/sessions/{sid}"))["state"]["compaction"]["enabled"], false);
    for values in [
        json!({"api_base":"http://remote.example/v1"}),
        json!({"api_base":"https://me@example.invalid"}),
        json!({"provider":"unknown"}),
        json!({"request_extra":[]}),
        json!({"api_key_env":"not-a-variable"}),
        json!({"gateway":{"api_base":"http://localhost:11434","accounts":{"x":1}}}),
        json!({"model_options":{"x":{"api_base":"https://example.invalid"}}}),
        json!({"model":"bad","stream_max_retries":false}),
        json!({"compaction":{"enabled":1}}),
    ] {
        assert_eq!(a.post(api, json!({"values":values})).0, 400);
        assert_eq!(a.get(api)["values"], before);
    }
    let next = a.create();
    assert_eq!(a.get(&format!("/api/sessions/{next}"))["state"]["compaction"], cfg["compaction"]);
}

#[test]
fn gateway_rules_are_validated_and_applied_on_creation_and_live_switches() {
    let a = App::start(None);
    let api = "/api/workbench/connection";
    let profile = |rules: Value| {
        json!({"name":"Gateway","default":true,"config":{"model":"custom",
        "gateway":{"api_base":"http://localhost:11434/v1","model_providers":rules}}})
    };
    for invalid in [
        json!([]),
        json!({"":"openai-chat"}),
        json!({"x":"copilot"}),
        json!({"a*b":"anthropic"}),
        json!({" a":"anthropic"}),
        json!({"a ":"anthropic"}),
        json!({"a**":"openai-chat"}),
        json!({"x":{}}),
    ] {
        let (status, error) = a.post(api, profile(invalid));
        assert_eq!(status, 400);
        assert!(error["error"].as_str().unwrap().contains("model_providers"));
    }
    a.ok(api, profile(json!({"custom":"openai-chat","team-*":"anthropic"})));
    let id = a.create();
    assert_eq!(state(&a, &id)["provider"], "openai-chat");
    let change = |model| a.ok(&format!("/api/sessions/{id}/config"), json!({"key":"model","value":model}));
    assert_eq!(change("other")["state"]["provider"], "openai-responses");
    assert_eq!(change("team-qwen3")["state"]["provider"], "anthropic");
    assert_eq!(change("custom")["state"]["provider"], "openai-chat");
}

#[test]
fn a_missing_connection_key_is_distinct_from_an_explicitly_keyless_service() {
    let a = App::start(None);
    let api = "/api/workbench/connection";
    let mut profile = json!({"name":"local","default":true,"config":{"provider":"openai-chat","auth":"api_key",
        "api_base":"http://localhost:9000/v1","model":"local"}});
    let id = a.ok(api, profile.clone())["id"].clone();
    assert_eq!(a.get("/api/state")["ready"], false);
    profile["config"]["auth"] = json!("none");
    profile["id"] = id;
    a.ok(api, profile);
    assert_eq!(a.get("/api/state")["ready"], true);
}

#[test]
fn model_picker_favors_the_saved_list_while_a_check_refreshes_discovery_without_switching_defaults() {
    let fake = serve(vec![
        Reply::Status(200, r#"{"data":[{"id":"seen"}]}"#.into()),
        Reply::Status(200, r#"{"data":[{"id":"updated"}]}"#.into()),
    ]);
    let a = App::start(None);
    let api = "/api/workbench/connection";
    let config = json!({"provider":"openai-chat","model":"one","api_base":fake.base,"auth":"none"});
    let id = a.ok(api, json!({"name":"one","config":config}))["id"].as_str().unwrap().to_owned();
    let route = format!("/api/models?connection={id}");
    assert_eq!(a.get(&route)["models"], json!(["seen"]));
    assert_eq!(a.get(&route)["models"], json!(["seen"]));
    a.ok(api, json!({"operation":"models","id":id,"models":["chosen","chosen"]}));
    assert_eq!(a.get(&route)["models"], json!(["chosen"]));
    let checked = a.ok("/api/workbench/connection-models", json!({"id":id}));
    assert_eq!(checked["models"], json!(["updated"]));
    assert_eq!(a.get(&route)["models"], json!(["chosen"]));
    a.ok(api, json!({"operation":"models","id":id,"models":[]}));
    assert_eq!(a.get(&route)["models"], json!(["updated"]));
    assert_eq!(a.get("/api/workbench/connections")["active"], "current");
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn a_tab_follows_a_cli_turn_and_the_next_message_continues_its_transcript() {
    let (ready, resume) = std::sync::mpsc::channel();
    let hold = Reply::Raw(Box::new(move |sock| {
        let _ = resume.recv_timeout(Duration::from_secs(6));
        let Reply::Sse(data) = responses_text("from the terminal") else { unreachable!() };
        let _ = write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{data}");
    }));
    let server = serve(vec![responses_text("one"), hold, responses_text("last")]);
    let a = App::start(Some(&server));
    let sid = a.create();
    let path = format!("/api/sessions/{sid}");
    let message = format!("{path}/message");
    a.ok(&message, json!({"text":"start here"}));
    a.wait_idle(&path);
    let response = a.req(&format!("{path}/events")).timeout(Duration::from_secs(10)).call().unwrap();
    let mut events = BufReader::new(response.into_reader()).lines().filter_map(|line| {
        let line = line.unwrap();
        line.strip_prefix("data: ").map(|s| serde_json::from_str::<Value>(s).unwrap())
    });
    assert_eq!(events.next().unwrap()["type"], "hello");
    let mut other = Command::new(env!("CARGO_BIN_EXE_freehand"))
        .env_clear()
        .env("HOME", a.home.parent().unwrap())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("FREEHAND_HOME", &a.home)
        .current_dir(&a.cwd)
        .args(["--resume", &sid, "-p", "asked in the terminal"])
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let read = events.find(|e| e["type"] == "external").unwrap();
    assert_eq!(read["state"]["elsewhere"], true);
    assert_eq!(a.post(&message, json!({"text":"never sent"})).0, 409);
    assert_eq!(a.get("/api/state")["sessions"][0]["busy"], true);
    ready.send(()).unwrap();
    assert!(other.wait().unwrap().success());
    let done = events.find(|e| e["type"] == "external" && e["done"] == true).unwrap();
    assert_eq!(done["state"]["elsewhere"], false);
    assert_eq!(done["state"]["model_calls"], 2);
    assert!(done["history"].as_array().unwrap().iter().any(|e| e["text"] == "from the terminal"));
    a.ok(&message, json!({"text":"back here"}));
    assert_eq!(a.wait_idle(&path)["state"]["model_calls"], 3);
    let sent = server.requests.lock().unwrap()[2].body["input"].to_string();
    assert!(sent.contains("asked in the terminal"));
    assert_eq!(sent.matches("from the terminal").count(), 1);
    assert!(!sent.contains("never sent"));
    assert_eq!(sent.matches("<context>").count(), 1);
}

#[test]
fn limits_install_is_a_fixed_command_requires_confirmation_and_never_accepts_arguments() {
    let (tmp, cwd, home, mut cmd) = sandbox();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let npm = bin.join("npm");
    std::fs::write(&npm, "#!/bin/sh\nprintf '%s\\n' \"$@\" > args\n").unwrap();
    std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o700)).unwrap();
    let fake = bin.join("codex");
    std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(fake, std::fs::Permissions::from_mode(0o700)).unwrap();
    cmd.env("PATH", &bin);
    let a = App::launch(tmp, cwd, home, cmd);
    let api = "/api/workbench/limits-install";
    assert_eq!(a.get("/api/workbench/limits"), json!({"items":[]}));
    assert_eq!(a.post(api, json!({"service":"chatgpt"})).0, 400);
    assert_eq!(a.ok(api, json!({"service":"chatgpt --extra","confirm":true}))["ok"], false);
    let args = a.cwd.join("args");
    assert!(!args.exists());
    assert_eq!(a.ok(api, json!({"service":"chatgpt","args":["more"],"confirm":true}))["ok"], true);
    assert_eq!(std::fs::read_to_string(args).unwrap(), "install\n-g\n@openai/codex\n");
}

#[test]
fn vertex_profiles_use_the_google_sign_in_and_offer_guidance_instead_of_sending_a_model_list_request() {
    let a = App::start(None);
    let overview = "/api/workbench/connections";
    let v = a.get(overview);
    let preset = v["presets"].as_array().unwrap().iter().find(|v| v["id"] == "vertex").unwrap();
    assert_eq!(preset["config"]["auth"], "google");
    assert!(preset["config"].get("api_key_env").is_none());
    assert!(preset["signin"].as_str().unwrap().contains("gcloud auth application-default login"));
    let path = "/api/workbench/connection";
    let mut profile = json!({"name":"Cloud","default":true,"config":preset["config"]});
    assert_eq!(a.post(path, profile.clone()).0, 400);
    profile["config"]["api_base"] = json!(
        "https://aiplatform.googleapis.com/v1/projects/test-project/\
        locations/global/endpoints/openapi"
    );
    let id = a.ok(path, profile)["id"].clone();
    assert_eq!(a.get("/api/settings")["current"], "vertex");
    assert_eq!(a.get("/api/state")["ready"], false);
    let adc = a.home.parent().unwrap().join(".config/gcloud");
    std::fs::create_dir_all(&adc).unwrap();
    std::fs::write(adc.join("application_default_credentials.json"), "{}").unwrap();
    let settings = a.get("/api/settings");
    assert_eq!(settings["connection_credential"]["source"], "sign-in");
    assert_eq!(a.get("/api/state")["ready"], true);
    let (status, error) = a.post("/api/workbench/connection-models", json!({"id":id}));
    assert_eq!(status, 502);
    assert!(error["error"].as_str().unwrap().contains("enter a model ID"));
}

#[test]
fn copilot_sign_in_requires_consent_and_only_sends_the_public_verification_fields() {
    let (tmp, cwd, home, mut cmd) = sandbox();
    let adapter = home.join("adapter");
    std::fs::write(
        &adapter,
        r#"#!/usr/bin/env python3
import json,os,sys,time
op=json.loads(sys.stdin.readline())
with open(os.path.join(os.environ["FREEHAND_HOME"],"invoked"),"a") as f:
    print(op["operation"],file=f)
if op["operation"]=="login":
    assert op["allow_plaintext"] is True
    print(json.dumps({"login":{"url":"https://github.com/login/device","code":str(os.getpid()),"omit":1}}),flush=True)
    until=time.monotonic()+15
    while not os.path.exists(os.path.join(os.environ["FREEHAND_HOME"],"finish")):
        assert time.monotonic() < until
        time.sleep(.02)
print(json.dumps({"result":{"authenticated":op["operation"]!="logout","login":"demo","omit":1}}),flush=True)
"#,
    )
    .unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
    cmd.env("FREEHAND_COPILOT_PYTHON", &adapter);
    let app = App::launch(tmp, cwd, home, cmd);
    for body in [json!({"service":"copilot"}), json!({"service":"copilot","allow_plaintext":"true"})] {
        let start = app.ok("/api/login", body);
        assert_eq!(start["signin"]["consent"], json!(app.home.join("copilot-sdk")));
        assert!(start["signin"]["code"].is_null());
        assert!(!app.home.join("invoked").exists());
    }
    let login = json!({"service":"copilot","allow_plaintext":true});
    // Like the page, allow the first request to return while the SDK process is still starting.
    let mut first = app.ok("/api/login", login.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    while first["signin"]["code"].is_null() {
        assert!(first["signin"]["error"].is_null() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
        first = app.get("/api/settings");
    }
    let status = &first["signin"];
    assert!(status.get("omit").is_none() && status["code"].is_string());
    assert_eq!(status["url"], "https://github.com/login/device");
    let again = app.ok("/api/login", login);
    assert!(again["signin"]["code"] == status["code"]);
    std::fs::write(app.home.join("finish"), "").unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let settings = loop {
        let data = app.get("/api/settings");
        if data["signin"]["done"] == true {
            break data;
        }
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(20));
    };
    let row = settings["credentials"].as_array().unwrap().iter().find(|v| v["id"] == "copilot").unwrap();
    assert!(row["present"] == true && row["detail"] == "demo" && row.get("omit").is_none());
    app.ok("/api/provider", json!({"service":"copilot"}));
    let cfg = util::read_json(&app.home.join("config.json")).unwrap();
    assert_eq!(cfg["provider"], "copilot");
    app.ok("/api/logout", json!({"service":"copilot"}));
    assert_eq!(std::fs::read_to_string(app.home.join("invoked")).unwrap(), "login\nlogout\n");
    assert!(!app.home.join("auth.json").exists());
}

fn naming_app(server: &Fake) -> App {
    let (tmp, cwd, home, cmd) = sandbox();
    util::write_json(
        &home.join("config.json"),
        &json!({"model":"offline","auth":"none","api_base":server.base,
        "progress_updates":true,"request_max_retries":0,"stream_max_retries":0}),
    )
    .unwrap();
    App::launch(tmp, cwd, home, cmd)
}

fn until(mut check: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(9);
    while !check() {
        assert!(Instant::now() < end, "timed out waiting for a local operation");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_background_title_uses_just_the_first_exchange_without_changing_the_main_session() {
    let server = serve(vec![
        responses_text("Use a bisect."),
        responses_text("“Finding a slow commit.”"),
        responses_text("Again."),
    ]);
    let app = naming_app(&server);
    let id = app.create();
    let api = format!("/api/sessions/{id}");
    let send = format!("{api}/message");
    let dir = app.home.join("sessions").join(id);
    app.ok(&send, json!({"text":"Find a slow commit"}));
    app.wait_idle(&api);
    until(|| app.get(&api)["state"]["title"] == "Finding a slow commit");
    let record = util::read_json(&dir.join(".state/meta.json")).unwrap();
    assert_eq!(record["model_calls"], 1);
    assert_eq!(record["input_tokens"], 1000);
    assert!(!std::fs::read_to_string(dir.join("transcript.json")).unwrap().contains("Finding a slow commit"));
    app.ok(&send, json!({"text":"and then?"}));
    app.wait_idle(&api);
    let seen = server.requests.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let title = &seen[1].body;
    assert!(title["instructions"].as_str().unwrap().starts_with("You name conversations."));
    assert!(!title["instructions"].as_str().unwrap().contains("Progress updates"));
    assert_eq!(title["reasoning"]["effort"], "low");
    assert_eq!(
        title["input"][0]["content"][0]["text"],
        "The person wrote:\nFind a slow commit\n\nThe reply began:\nUse a bisect."
    );
}

#[test]
fn a_late_title_does_not_overwrite_a_rename_or_a_pin() {
    let (release, wait) = std::sync::mpsc::channel();
    let held = Reply::Raw(Box::new(move |socket| {
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
        let Reply::Sse(data) = responses_text("Late title") else { unreachable!() };
        let _ = write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{data}");
    }));
    let server = serve(vec![responses_text("answer"), held, responses_text("again")]);
    let app = naming_app(&server);
    let id = app.create();
    let api = format!("/api/sessions/{id}");
    app.ok(&format!("{api}/message"), json!({"text":"question"}));
    app.wait_idle(&api);
    until(|| server.requests.lock().unwrap().len() == 2);
    app.ok(&format!("{api}/title"), json!({"title":"Personal name"}));
    app.ok(&format!("{api}/flag"), json!({"name":"pinned","on":true}));
    release.send(()).unwrap();
    app.ok(&format!("{api}/message"), json!({"text":"another"}));
    let state = app.wait_idle(&api)["state"].clone();
    assert_eq!(state["title"], "Personal name");
    assert_eq!(state["pinned"], true);
    assert_eq!(server.requests.lock().unwrap().len(), 3);
}

#[test]
fn suggestions_are_opt_in_public_text_only_and_once_per_turn() {
    let fake = serve(vec![
        responses_call("show", "echo private-output"),
        responses_text("Add a test?"),
        responses_text("“Yes, add one.”"),
        responses_text("done"),
    ]);
    let app = App::start(Some(&fake));
    std::fs::write(app.cwd.join("AGENTS.md"), "private-instructions").unwrap();
    let id = app.create();
    let api = format!("/api/sessions/{id}");
    let path = format!("{api}/suggestion");
    let dir = app.home.join("sessions").join(&id);
    app.ok(&format!("{api}/message"), json!({"text":"Fix this failure"}));
    let turn = app.wait_idle(&api)["state"]["suggestion_turn"].clone();
    assert!(turn.is_string());
    assert_eq!(app.ok(&path, json!({"turn":"wrong"}))["status"], "stale");
    let req = json!({"turn":turn});
    assert_eq!(app.ok(&path, req.clone())["status"], "disabled");
    app.ok(&format!("{api}/config"), json!({"key":"next_question","value":true}));
    let read =
        || ["transcript.json", ".state/meta.json", "log/journal.jsonl"].map(|p| std::fs::read(dir.join(p)).unwrap());
    let before = read();
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
    assert_eq!(app.ok(&path, req.clone())["status"], "pending");
    until(|| app.ok(&path, req.clone())["status"] != "pending");
    let result = json!({"turn":turn,"status":"ready","text":"Yes, add one."});
    assert_eq!(app.ok(&path, req.clone()), result);
    assert_eq!(util::read_json(&dir.join(".state/suggestion.json")).unwrap(), result);
    assert!(read() == before);
    {
        let seen = fake.requests.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let suggestion = &seen[2].body;
        assert_eq!(suggestion["tools"], json!([]));
        assert_eq!(suggestion["max_output_tokens"], 512);
        assert_eq!(suggestion["reasoning"]["effort"], "low");
        let packed = suggestion["input"][0]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(packed).unwrap(),
            json!([
            {"role":"user","text":"Fix this failure"},{"role":"assistant","text":"Add a test?"}])
        );
        assert!(!suggestion.to_string().contains("private-"));
    }
    app.ok(&format!("{api}/message"), json!({"text":"next"}));
    let next = app.wait_idle(&api)["state"]["suggestion_turn"].clone();
    assert_ne!(next, turn);
    assert_eq!(app.ok(&path, req)["status"], "stale");
    assert_eq!(app.ok(&path, json!({"turn":next,"cancel":true}))["status"], "cancelled");
    assert_eq!(app.ok(&path, json!({"turn":next}))["status"], "cancelled");
    assert_eq!(fake.requests.lock().unwrap().len(), 4);
}

#[test]
fn suggestion_failure_is_silent_and_a_returned_command_never_runs() {
    for (response, status) in [
        (Reply::Status(503, "unavailable".into()), "failed"),
        (responses_call("bad", "touch unwanted"), "empty"),
        (responses_text("one\ntwo"), "empty"),
    ] {
        let fake = serve(vec![responses_text("answer"), response]);
        let app = App::start(Some(&fake));
        let api = format!("/api/sessions/{}", app.create());
        app.ok(&format!("{api}/config"), json!({"key":"next_question","value":true}));
        app.ok(&format!("{api}/message"), json!({"text":"first"}));
        let turn = app.wait_idle(&api)["state"]["suggestion_turn"].clone();
        let ask = || app.ok(&format!("{api}/suggestion"), json!({"turn":turn}));
        until(|| ask()["status"] != "pending");
        assert_eq!(ask(), json!({"turn":turn,"status":status,"text":""}));
        assert!(!app.cwd.join("unwanted").exists());
        assert_eq!(fake.requests.lock().unwrap().len(), 2);
    }
}

#[test]
fn a_restarted_service_reuses_ready_predictions_and_never_retries_an_interrupted_one() {
    let fake = serve(vec![responses_text("answer"), responses_text("Tell me more")]);
    let app = App::start(Some(&fake));
    let id = app.create();
    let api = format!("/api/sessions/{id}");
    app.ok(&format!("{api}/config"), json!({"key":"next_question","value":true}));
    app.ok(&format!("{api}/message"), json!({"text":"first"}));
    let turn = app.wait_idle(&api)["state"]["suggestion_turn"].clone();
    let ask = |app: &App| app.ok(&format!("{api}/suggestion"), json!({"turn":turn}));
    until(|| ask(&app)["status"] == "ready");
    let app = app.restart();
    assert_eq!(ask(&app), json!({"turn":turn,"status":"ready","text":"Tell me more"}));
    let cache = app.home.join("sessions").join(id).join(".state/suggestion.json");
    util::write_json(&cache, &json!({"turn":turn,"status":"pending","text":""})).unwrap();
    let app = app.restart();
    assert_eq!(ask(&app), json!({"turn":turn,"status":"cancelled","text":""}));
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn an_in_flight_suggestion_stays_cancelled_even_if_the_service_replies() {
    let (release, wait) = std::sync::mpsc::channel();
    let (sent, ready) = std::sync::mpsc::channel();
    let held = Reply::Raw(Box::new(move |socket| {
        let _ = wait.recv_timeout(Duration::from_secs(10));
        let Reply::Sse(data) = responses_text("too late") else { unreachable!() };
        let _ = write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{data}");
        let _ = sent.send(());
    }));
    let fake = serve(vec![responses_text("answer"), held]);
    let app = App::start(Some(&fake));
    let api = format!("/api/sessions/{}", app.create());
    app.ok(&format!("{api}/config"), json!({"key":"next_question","value":true}));
    app.ok(&format!("{api}/message"), json!({"text":"first"}));
    let turn = app.wait_idle(&api)["state"]["suggestion_turn"].clone();
    let ask = |cancel| app.ok(&format!("{api}/suggestion"), json!({"turn":turn,"cancel":cancel}));
    assert_eq!(ask(false)["status"], "pending");
    until(|| fake.requests.lock().unwrap().len() == 2);
    assert_eq!(ask(false)["status"], "pending");
    let cancelled = json!({"turn":turn,"status":"cancelled","text":""});
    assert_eq!(ask(true), cancelled);
    release.send(()).unwrap();
    ready.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(ask(false), cancelled);
    let app = app.restart();
    assert_eq!(app.ok(&format!("{api}/suggestion"), json!({"turn":turn})), cancelled);
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn a_refused_shutdown_never_starts_a_second_service() {
    for code in [409, 403, 500] {
        let (_tmp, _cwd, home, mut cmd) = sandbox();
        let old = serve(vec![
            Reply::Status(200, json!({"build":"old","busy":false,"version":"0.1"}).to_string()),
            Reply::Status(code, "private detail".into()),
        ]);
        let token = uuid::Uuid::new_v4().simple().to_string();
        let saved = json!({"url":format!("{}/?token={token}",old.base),"token":token});
        let path = home.join("web.json");
        util::write_json(&path, &saved).unwrap();
        let out =
            cmd.arg("--background").env("FREEHAND_WEB_BUILD", "new").env("FREEHAND_WEB_IDLE_S", "1").output().unwrap();
        if code == 409 {
            assert!(out.status.success());
            let value = line(&out.stdout[..]);
            assert!(value["url"] == saved["url"] && value["reused"] == true && value["stale"] == true);
        } else {
            assert!(!out.status.success(), "replaced an existing server after HTTP {code}");
            let message = String::from_utf8_lossy(&out.stderr);
            assert!(message.contains(&format!("HTTP {code}")));
            assert!(!message.contains("private detail") && !message.contains(&token));
        }
        assert!(util::read_json(&path).unwrap() == saved);
        let calls = old.requests.lock().unwrap();
        let routes: Vec<_> = calls.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(routes, ["/api/ping", "/api/shutdown"]);
        assert_eq!(calls[1].body, json!({"only_if_idle":true}));
    }
}

#[test]
fn a_rewind_from_another_window_restores_first_message_context() {
    let model = serve(vec![responses_text("first reply"), responses_text("fresh reply")]);
    let app = App::start(Some(&model));
    let path = format!("/api/sessions/{}", app.create());
    let message = format!("{path}/message");
    app.ok(&message, json!({"text":"original request"}));
    app.wait_idle(&path);
    let (tmp, _, _, mut cmd) = sandbox();
    cmd.current_dir(&app.cwd).env("HOME", app.home.parent().unwrap()).env("FREEHAND_HOME", &app.home);
    let other = App::launch(tmp, app.cwd.clone(), app.home.clone(), cmd);
    let back = other.ok(&format!("{path}/rewind"), json!({"n":0,"what":"conversation"}));
    assert_eq!(back["history"], json!([]));
    assert_eq!(app.get(&path)["state"]["items"], 0);
    std::fs::write(app.cwd.join("AGENTS.md"), "after the rewind").unwrap();
    app.ok(&message, json!({"text":"ask anew"}));
    app.wait_idle(&path);
    let input = model.requests.lock().unwrap()[1].body["input"].to_string();
    assert!(!input.contains("original request"));
    assert!(input.contains("ask anew"));
    assert_eq!(input.matches("<context>").count(), 1);
    assert!(input.contains("after the rewind"));
}

#[test]
fn a_cli_turn_cannot_reopen_a_previous_workbench_suggestion() {
    let model = serve(vec![responses_text("browser reply"), responses_text("terminal reply")]);
    let app = App::start(Some(&model));
    let sid = app.create();
    let path = format!("/api/sessions/{sid}");
    app.ok(&format!("{path}/config"), json!({"key":"next_question","value":true}));
    app.ok(&format!("{path}/message"), json!({"text":"first"}));
    let previous = app.wait_idle(&path)["state"]["suggestion_turn"].clone();
    assert!(previous.is_string());
    let cli = Command::new(env!("CARGO_BIN_EXE_freehand"))
        .env_clear()
        .env("HOME", app.home.parent().unwrap())
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("FREEHAND_HOME", &app.home)
        .current_dir(&app.cwd)
        .args(["--resume", &sid, "-p", "another message"])
        .output()
        .unwrap();
    assert!(cli.status.success());
    let app = app.restart();
    let current = app.get(&path);
    assert_eq!(current["state"]["model_calls"], 2);
    assert!(current["state"]["suggestion_turn"].is_null());
    let result = app.ok(&format!("{path}/suggestion"), json!({"turn":previous}));
    assert_eq!(result["status"], "stale");
    assert_eq!(model.requests.lock().unwrap().len(), 2);
}

#[test]
fn a_running_turn_reports_how_full_the_context_is_after_every_request() {
    let (ready, resume) = std::sync::mpsc::channel();
    let hold = Reply::Raw(Box::new(move |sock| {
        let _ = resume.recv_timeout(Duration::from_secs(6));
        let Reply::Sse(data) = responses_text("done") else { unreachable!() };
        let _ = write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{data}");
    }));
    let server = serve(vec![responses_call("id", "echo hi"), hold]);
    let a = App::start(Some(&server));
    let settings = a.home.join("config.json");
    let mut config = util::read_json(&settings).unwrap();
    config["context_window"] = json!(4000);
    util::write_json(&settings, &config).unwrap();
    let path = format!("/api/sessions/{}", a.create());
    assert_eq!(a.get(&path)["state"]["context_tokens"], 0);
    let response = a.req(&format!("{path}/events")).timeout(Duration::from_secs(10)).call().unwrap();
    let mut events = BufReader::new(response.into_reader()).lines().filter_map(|line| {
        let line = line.unwrap();
        line.strip_prefix("data: ").map(|s| serde_json::from_str::<Value>(s).unwrap())
    });
    a.ok(&format!("{path}/message"), json!({"text":"go"}));
    let first = events.find(|e| e["type"] == "usage").unwrap();
    let want = json!({"context_tokens":1000,"context_window":4000,"context_share":0.25,"input_tokens":1000,
        "cached_tokens":200,"output_tokens":50,"cost":first["usage"]["cost"]});
    assert_eq!(first["usage"], want);
    assert!(first["meta"].is_null(), "the session's own records stay in the service");
    // the second request is held: the turn still runs, and a page opened now sees the same
    let state = a.get(&path)["state"].clone();
    assert_eq!((&state["busy"], &state["context_tokens"]), (&json!(true), &json!(1000)));
    assert_eq!(a.get(&format!("{path}/context"))["tokens"], 1000);
    ready.send(()).unwrap();
    assert_eq!(events.find(|e| e["type"] == "usage").unwrap()["usage"]["input_tokens"], 2000);
    assert_eq!(a.wait_idle(&path)["state"]["output_tokens"], 100);
}

#[test]
fn phone_viewport_in_the_bundled_page() {
    let app = App::start(None);
    let page = app.client.get(&app.base).call().unwrap().into_string().unwrap();
    let viewport = page.split_once("name=\"viewport\"").unwrap().1.split_once('>').unwrap().0;
    for setting in ["width=device-width", "initial-scale=1", "viewport-fit=cover", "interactive-widget=resizes-content"]
    {
        assert!(viewport.contains(setting), "{setting}");
    }
    assert!(!viewport.contains("user-scalable=no"));
    assert!(!page.contains("autofocus"));
}

#[test]
fn cliproxy_preset_checks_the_local_pool_without_pasting_or_saving_a_key() {
    let (tmp, cwd, home, mut cmd) = sandbox();
    let fake = serve(vec![proxy_catalog(), proxy_catalog()]);
    let key = local_proxy(&mut cmd, home.parent().unwrap(), &fake);
    let a = App::launch(tmp, cwd, home, cmd);
    let overview = "/api/workbench/connections";
    let v = a.get(overview);
    let preset = v["presets"].as_array().unwrap().iter().find(|v| v["id"] == "cliproxy").unwrap();
    let profile = json!({"name":"CLIProxy","default":true,"config":preset["config"]});
    let id = a.ok("/api/workbench/connection", profile)["id"].clone();
    let settings = a.get("/api/settings");
    assert_eq!(settings["connection_credential"]["source"], "client-key");
    let state = a.get("/api/state");
    assert_eq!(state["service"], "CLIProxy");
    assert_eq!(state["ready"], true);
    assert_eq!(settings["model"], "gpt-6.2-sol");
    let list = a.ok("/api/workbench/connection-models", json!({"id":id}));
    assert_eq!(list["models"].as_array().unwrap().len(), 3);
    std::fs::remove_file(key).unwrap();
    assert_eq!(a.get("/api/state")["ready"], false);
    for v in [settings, a.get(overview), list] {
        assert!(!v.to_string().contains(KEY));
    }
    assert!(!a.home.join("auth.json").exists());
}

#[test]
fn claude_code_web_login_uses_the_host_cli_and_keeps_its_profile_private() {
    let (tmp, cwd, home, mut cmd) = sandbox();
    let adapter = home.join("private-installation");
    std::fs::write(
        &adapter,
        r#"#!/bin/sh
[ "$*" = 'auth status --json' ] || exit 2
echo '{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","email":"private-metadata"}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
    cmd.env("FREEHAND_CLAUDE_BIN", &adapter);
    let app = App::launch(tmp, cwd, home, cmd);
    let service = json!({"service":"claude-code"});
    let mut data = app.ok("/api/login", service.clone());
    let end = Instant::now() + Duration::from_secs(5);
    while data["signin"]["done"] != true {
        assert!(data["signin"]["error"].is_null() && Instant::now() < end);
        std::thread::sleep(Duration::from_millis(20));
        data = app.get("/api/settings");
    }
    assert_eq!(data["signin"]["service"], "claude-code");
    assert!(data["signin"]["url"].is_null() && data["signin"]["code"].is_null());
    let overview = app.get("/api/workbench/connections");
    let preset = overview["presets"].as_array().unwrap().iter().find(|p| p["id"] == "claude-code").unwrap();
    assert_eq!(preset["config"], json!({"auth":"claude-code","provider":"anthropic"}));
    assert_eq!(preset["ready"], true);
    let path = "/api/workbench/connection";
    let mut profile = json!({"name":"CLI","default":true,"config":preset["config"],"key":"not-a-key"});
    assert_eq!(app.post(path, profile.clone()).0, 400);
    profile["key"] = Value::Null;
    app.ok(path, profile);
    let settings = app.get("/api/settings");
    assert_eq!(settings["current"], "claude-code");
    for v in [settings, data, overview] {
        assert!(!v.to_string().contains("private-installation"));
        assert!(!v.to_string().contains("private-metadata"));
    }
    assert_eq!(app.ok("/api/logout", service)["connection_credential"]["ready"], false);
}

#[test]
fn the_page_can_choose_a_cloud_sign_in_but_never_the_command_that_prints_a_key() {
    let a = App::start(None);
    let (overview, path) = ("/api/workbench/connections", "/api/workbench/connection");
    let v = a.get(overview);
    let preset = v["presets"].as_array().unwrap().iter().find(|v| v["id"] == "bedrock").unwrap();
    assert_eq!(preset["sign_in"]["auth"], "aws");
    let mut profile = json!({"name":"Cloud","config":preset["config"]});
    profile["config"]["auth"] = json!("aws");
    profile["config"]["auth_source"] = json!("prod");
    let id = a.ok(path, profile.clone())["id"].clone();
    let saved =
        |id: &Value| a.get(overview)["items"].as_array().unwrap().iter().find(|p| p["id"] == *id).unwrap().clone();
    let config = saved(&id)["config"].clone();
    assert_eq!((&config["auth"], &config["auth_source"]), (&json!("aws"), &json!("prod")));
    assert!(config["api_key_env"].is_null());
    assert_eq!(saved(&id)["credential"]["label"], "AWS profile prod");
    for (key, value) in [
        ("api_base", json!("https://proxy.example/anthropic")),
        ("auth_source", json!("--endpoint-url=https://proxy.example")),
        ("auth_source", json!("two\nlines")),
        ("gateway", json!({"api_base":"https://proxy.example/v1"})),
        ("auth", json!("command")),
    ] {
        let mut bad = profile.clone();
        bad["config"][key] = value;
        assert_eq!(a.post(path, bad).0, 400, "{key}");
    }
    profile["key"] = json!("not-a-key");
    assert_eq!(a.post(path, profile).0, 400);

    // A connection made in a terminal can be edited, but what it runs and who gets the key stay as they are.
    let command = json!({"provider":"anthropic","api_base":"https://gateway.example","auth":"command",
        "auth_source":"vault read","model":"claude-opus-5-5"});
    let file = a.home.join("config.json");
    let mut settings = util::read_json(&file).unwrap();
    settings["connections"]["vault"] = json!({"name":"Vault","config":command});
    util::write_json(&file, &settings).unwrap();
    let mut edit = json!({"id":"vault","name":"Vault","config":command});
    edit["config"]["model"] = json!("claude-sonnet-5-5");
    a.ok(path, edit.clone());
    for (key, value) in
        [("api_base", "https://proxy.example"), ("auth_source", "touch pwned"), ("provider", "openai-chat")]
    {
        let mut bad = edit.clone();
        bad["config"][key] = json!(value);
        assert_eq!(a.post(path, bad).0, 400, "{key}");
    }
    let advanced = |values: Value| a.post("/api/workbench/advanced", json!({ "values": values })).0;
    assert_eq!(advanced(json!({"auth":"command","auth_source":"touch pwned"})), 400);
    // nor can another sign-in's profile become the command
    a.ok(path, json!({"id":id,"operation":"activate"}));
    assert_eq!(advanced(json!({"auth":"command"})), 400);
    assert_eq!(advanced(json!({"auth":"api_key"})), 200);
    assert!(util::read_json(&file).unwrap()["auth_source"].is_null());
}

#[test]
fn oauth_presets_are_separate_from_keys_and_never_expose_tokens() {
    let a = App::start(None);
    let overview = "/api/workbench/connections";
    let path = "/api/workbench/connection";
    let v = a.get(overview);
    let presets = v["presets"].as_array().unwrap();
    let api = &presets.iter().find(|v| v["id"] == "abliteration").unwrap()["config"];
    assert_eq!(api["api_key_env"], "ABLITERATION_API_KEY");
    assert_eq!(api["api_base"], "https://api.abliteration.ai/v1");
    assert_eq!(api["auth"], "api_key");
    for (id, provider) in [("codex", "openai-responses"), ("claude", "anthropic"), ("opencode", "openai-chat")] {
        let preset = presets.iter().find(|v| v["id"] == id).unwrap();
        let mut expected = json!({"auth":id,"provider":provider});
        if id == "opencode" {
            expected["api_base"] = json!("https://opencode.ai/inference/go/openai/v1");
            expected["model"] = json!("deepseek-v4.1-flash");
        }
        assert_eq!(preset["config"], expected);
        let mut profile = json!({"name":id,"default":true,"config":preset["config"]});
        profile["config"]["api_base"] = json!("https://proxy.example/v1");
        assert_eq!(a.post(path, profile.clone()).0, 400);
        profile["config"] = preset["config"].clone();
        profile["key"] = json!("not-a-key");
        assert_eq!(a.post(path, profile.clone()).0, 400);
        profile["key"] = Value::Null;
        a.ok(path, profile);
        assert_eq!(a.get("/api/settings")["current"], id);
        let marker = uuid::Uuid::new_v4().to_string();
        util::write_json(&a.home.join("auth.json"), &json!({"oauth":{(id):{"refresh_token":marker}}})).unwrap();
        let settings = a.get("/api/settings");
        assert_eq!(settings["connection_credential"]["source"], "sign-in");
        assert!(!settings.to_string().contains(&marker));
        assert!(!a.get(overview).to_string().contains(&marker));
        let after = a.ok("/api/logout", json!({"service":id}));
        assert_eq!(after["connection_credential"]["ready"], false);
    }
}

#[test]
fn tuning_switches_are_private_to_freehandr_and_only_accept_booleans() {
    let app = App::start(None);
    let api = "/api/settings";
    for key in ["rtk", "pxpipe"] {
        assert_eq!(app.get(api)["values"][key], false);
        for invalid in [json!(null), json!("on"), json!({"path":"/tmp/helper"})] {
            assert_eq!(app.post(api, json!({"key":key,"value":invalid})).0, 400);
        }
        assert_eq!(app.ok(api, json!({"key":key,"value":true}))["values"][key], true);
    }
    let data = app.ok(api, json!({"key":"pxpipe","value":false}));
    assert_eq!(data["values"]["rtk"], true);
    assert_eq!(data["values"]["pxpipe"], false);
    assert!(!app.home.join("config.json").exists());
    let saved = util::read_json(&app.home.join("freehandr-tuning.json")).unwrap();
    assert_eq!(saved, json!({"rtk":true,"pxpipe":false}));
}

#[test]
fn local_helper_stats_are_separate_from_service_usage_and_validate_the_scope() {
    let app = App::start(None);
    let api = "/api/workbench/tuning-stats";
    let stats = app.get(&format!("{api}?days=7"));
    assert_eq!(stats["telemetry"], true);
    assert_eq!(stats["session_only"], false);
    assert_eq!(stats["rtk"]["health"], "off");
    assert_eq!(stats["pxpipe"]["eligible"], 0);
    assert_eq!(answer(app.req(&format!("{api}?days=31")).call()).status(), 400);
    assert_eq!(answer(app.req(&format!("{api}?days=1&session=unknown")).call()).status(), 404);
    let id = app.create();
    let scoped = app.get(&format!("{api}?days=30&session={id}"));
    assert_eq!(scoped["session_only"], true);
    assert!(!scoped.to_string().contains(&id));
    let setting = "/api/settings";
    assert_eq!(app.post(setting, json!({"key":"telemetry","value":"no"})).0, 400);
    app.ok(setting, json!({"key":"telemetry","value":false}));
    assert_eq!(app.get(&format!("{api}?days=1"))["telemetry"], false);
    assert!(!app.home.join("freehandr-tuning.sqlite3").exists());
}

#[test]
fn proof_needs_an_existing_session_and_explicit_preview() {
    let app = App::start(None);
    let api = "/api/workbench/tuning-proof";
    for session in ["", "..", "../../", "unknown"] {
        assert_eq!(app.post(api, json!({"session":session,"preview":true})).0, 404);
    }
    let id = app.create();
    let result = app.ok(api, json!({"session":id}));
    assert_eq!(result["report"]["status"], "empty");
    assert_eq!(result["previews"], json!([]));
    assert!(!result.to_string().contains(&id));
}

#[test]
fn ongoing_chat_switches_connection_without_changing_defaults_or_losing_history() {
    let first = serve(vec![responses_text("first reply"), responses_text("back again")]);
    let chunk = json!({"model":"second", "choices":[{"index":0,"delta":{"content":"second reply"},
        "finish_reason":"stop"}]});
    let other = serve(vec![Reply::Sse(sse(&[chunk]) + "data: [DONE]\n\n")]);
    let a = App::start(Some(&first));
    let api = "/api/workbench/connection";
    let config = json!({"provider":"openai-chat","model":"second","api_base":other.base,"auth":"none",
        "model_options":{"second":{"context_window":123456}}});
    let id = a.ok(api, json!({"name":"Second","config":config}))["id"].as_str().unwrap().to_owned();
    for (cid, model) in [(&*id, "second"), ("current", "offline")] {
        a.ok(api, json!({"operation":"models","id":cid,"models":[model]}));
    }
    let path = format!("/api/sessions/{}", a.create());
    let message = format!("{path}/message");
    let change = format!("{path}/config");
    let settings = a.get("/api/workbench/connections");
    a.ok(&message, json!({"text":"first question"}));
    a.wait_idle(&path);
    let choose = |cid: &str, model: &str| {
        let scope = a.get(&format!("/api/models?connection={cid}"))["models_scope"].clone();
        json!({"key":"connection_model","value":{"id":cid,"model":model,"scope":scope}})
    };
    let mut stale = choose(&id, "second");
    stale["value"]["scope"] = json!("different address");
    assert!(a.post(&change, stale).0 >= 400);
    assert_eq!(a.get(&path)["state"]["model"], "offline");
    let switched = a.ok(&change, choose(&id, "second"));
    assert_eq!(switched["state"]["connection"], id);
    assert_eq!(switched["state"]["context_window"], 123456);
    assert_eq!(switched["state"]["provider"], "openai-chat");
    assert!(other.requests.lock().unwrap().is_empty(), "switching should not submit anything");
    a.ok(&message, json!({"text":"continue"}));
    a.wait_idle(&path);
    let request = other.requests.lock().unwrap()[0].clone();
    assert_eq!(request.body["model"], "second");
    assert!(request.body["messages"].to_string().contains("first reply"));
    a.ok(&change, choose("current", "offline"));
    assert_eq!(settings, a.get("/api/workbench/connections"));
    let a = a.restart();
    a.ok(&message, json!({"text":"and back"}));
    a.wait_idle(&path);
    let request = first.requests.lock().unwrap()[1].clone();
    assert_eq!(request.body["model"], "offline");
    assert!(request.body["input"].to_string().contains("second reply"));
}

fn state(app: &App, id: &str) -> Value {
    app.get(&format!("/api/sessions/{id}"))["state"].clone()
}

fn new_session(app: &App) -> String {
    app.post("/api/trust", json!({"cwd":app.cwd,"trusted":true}));
    app.post("/api/sessions", json!({"cwd":app.cwd})).1["id"].as_str().unwrap().to_string()
}

#[test]
fn a_question_waits_for_its_answer_on_the_page_and_an_answer_can_be_taken_back() {
    let ask = |wait: bool| {
        responses_ask("q1", json!({"wait":wait,"questions":[{"title":"Which colour?","options":["Red","Blue"]}]}))
    };
    let fake = serve(vec![ask(true), responses_text("Blue it is."), ask(false), responses_text("Asked.")]);
    let app = App::start(Some(&fake));
    let id = new_session(&app);
    let at = |what: &str| format!("/api/sessions/{id}/{what}");
    app.post(&at("message"), json!({"text":"paint it"}));
    until(|| state(&app, &id)["questions"][0]["wait"] == true);
    let question = state(&app, &id)["questions"][0].clone();
    assert_eq!(question["questions"][0]["options"], json!(["Red", "Blue"]));
    let overview = app.get(&format!("/api/state?cwd={}", app.cwd.display()));
    assert_eq!(overview["sessions"][0]["question_count"], 1);
    assert_eq!(app.post(&at("answer"), json!({"id":question["id"]})).0, 400);
    assert_eq!(app.post(&at("answer"), json!({"id":question["id"],"answers":[" "]})).0, 409);
    assert_eq!(app.post(&at("answer"), json!({"id":question["id"],"answers":["Blue"]})).0, 200);
    until(|| state(&app, &id)["busy"] == false);
    {
        let sent = fake.requests.lock().unwrap();
        assert!(sent[1].body["input"].to_string().contains("Blue"));
        assert!(sent[0].body["instructions"].as_str().unwrap().contains("Tools: bash, request_user_input."));
    }
    let page = app.get(&format!("/api/sessions/{id}?history=recent"));
    let tool = page["history"].as_array().unwrap().iter().find(|e| e["type"] == "tool").unwrap().clone();
    assert_eq!((&tool["status"], &tool["answers"][0]["answer"]), (&json!("Answered"), &json!("Blue")));
    // Nobody drafted an answer to the second question, so it does not outlive its turn.
    app.post(&at("message"), json!({"text":"again"}));
    until(|| fake.requests.lock().unwrap().len() == 4 && state(&app, &id)["busy"] == false);
    assert_eq!(state(&app, &id)["questions"], json!([]));
}

#[test]
fn a_failed_request_is_tried_again_from_the_page_without_a_new_message() {
    let refused = Reply::Status(403, r#"{"error": {"message": "not now"}}"#.into());
    let fake = serve(vec![refused, responses_text("recovered")]);
    let app = App::start(Some(&fake));
    let id = new_session(&app);
    let at = |what: &str| format!("/api/sessions/{id}/{what}");
    app.post(&at("message"), json!({"text":"hello"}));
    let history = || app.get(&format!("/api/sessions/{id}?history=recent"))["history"].clone();
    let last = |v: &Value| v.as_array().unwrap().last().cloned().unwrap_or_default();
    until(|| state(&app, &id)["busy"] == false && last(&history())["type"] == "turn_end");
    let turn = last(&history())["turn"].clone();
    assert_eq!(app.post(&at("resume"), json!({"turn":"1"})).0, 400);
    assert_eq!(app.post(&at("resume"), json!({"turn":99})).0, 409);
    assert_eq!(app.post(&at("resume"), json!({"turn":turn})).0, 200);
    until(|| state(&app, &id)["busy"] == false && last(&history())["type"] == "assistant");
    assert_eq!(app.post(&at("resume"), json!({"turn":turn})).0, 409);
    let shown = history();
    let kinds: Vec<_> = shown.as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["user", "turn_end", "turn_resume", "assistant"]);
}

#[test]
fn a_file_is_put_back_only_as_shown_and_the_replaced_version_can_return() {
    // Exercise restoring and reapplying a recorded change. A fast fake reply on a busy host can race
    // the two-second limit for starting the first command without a checkpoint.
    let (ready, wait) = std::sync::mpsc::channel();
    let edit = Reply::Raw(Box::new(move |sock| {
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
        let Reply::Sse(data) = responses_call("c", "printf new > a.txt") else { unreachable!() };
        write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{data}").unwrap();
    }));
    let fake = serve(vec![edit, responses_text("done")]);
    let app = App::start(Some(&fake));
    std::fs::write(app.cwd.join("a.txt"), "old").unwrap();
    let id = new_session(&app);
    let at = |what: &str| format!("/api/sessions/{id}/{what}");
    app.ok(&at("message"), json!({"text":"edit"}));
    let list = app.home.join("sessions").join(&id).join("snapshots.json");
    wait_for("the checkpoint", || util::read_json(&list).is_ok_and(|v| v[0]["commit"].is_string()));
    ready.send(()).unwrap();
    until(|| state(&app, &id)["busy"] == false && fake.requests.lock().unwrap().len() == 2);
    let history = app.get(&format!("/api/sessions/{id}"))["history"].clone();
    let change = history.as_array().unwrap().iter().find(|e| e["type"] == "changes").unwrap().clone();
    let revert = json!({"paths":["a.txt"],"commit":change["commit"],"to":change["to"]});
    std::fs::write(app.cwd.join("a.txt"), "mine").unwrap();
    assert_eq!(app.post(&at("revert-files"), revert.clone()).0, 409);
    std::fs::write(app.cwd.join("a.txt"), "new").unwrap();
    let done = app.post(&at("revert-files"), revert).1;
    let read = || std::fs::read_to_string(app.cwd.join("a.txt")).unwrap();
    assert_eq!(read(), "old");
    assert_eq!(app.post(&at("put-back"), json!({"recovery":done["recovery"]})).0, 200);
    assert_eq!(read(), "new");
    assert_eq!(app.post(&at("put-back"), json!({"recovery":done["recovery"]})).0, 409);
}

#[test]
fn projects_can_be_named_and_paged_and_share_extra_folders() {
    let app = App::start(None);
    let docs = app.home.parent().unwrap().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("guide.md"), "x").unwrap();
    std::fs::write(app.cwd.join("main.rs"), "x").unwrap();
    app.post("/api/projects", json!({"path":app.cwd}));
    assert_eq!(app.post("/api/projects/rename", json!({"path":app.cwd,"name":"Rocket"})).0, 200);
    app.post("/api/projects", json!({"path":docs}));
    let page = app.get("/api/sidebar?kind=projects&q=rock");
    assert_eq!((&page["rows"][0]["name"], &page["matches"]), (&json!("Rocket"), &json!(1)));
    assert_eq!(app.get("/api/sidebar?kind=projects&q=work")["matches"], 1, "also by its folder");
    assert_eq!(answer(app.req("/api/sidebar?kind=other").call()).status(), 400);
    let cwd = app.cwd.display();
    let files = |q: &str| app.get(&format!("/api/files?cwd={cwd}&q={q}"))["files"].clone();
    assert_eq!(files("guide"), json!([]));
    std::fs::create_dir_all(app.cwd.join("~other")).unwrap();
    assert_eq!(app.post("/api/additional-directories", json!({"cwd":app.cwd,"path":"~other"})).0, 400);
    let added = app.post("/api/additional-directories", json!({"cwd":app.cwd,"path":docs})).1;
    assert_eq!(added["directories"], json!([docs]));
    assert_eq!(files("guide"), json!([docs.join("guide.md")]));
    assert_eq!(files("docs/gui"), json!([docs.join("guide.md")]));
    assert_eq!(files("main"), json!(["main.rs"]));
    app.post("/api/additional-directories", json!({"cwd":app.cwd,"path":docs,"remove":true}));
    assert_eq!(files("guide"), json!([]));
}

#[test]
fn pushing_a_feature_branch_started_from_main_tracks_its_own_branch_by_default() {
    let app = App::start(None);
    init_repo(&app);
    let id = new_session(&app);
    let bare = app.home.join("bare.git");
    project_git(&app.home, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    let git = |args: &[&str]| project_git(&app.cwd, args);
    git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&["push", "-q", "-u", "origin", "main"]);
    git(&["switch", "-q", "-c", "feature", "--track", "origin/main"]);
    git(&["commit", "-qm", "feature", "--allow-empty"]);
    let plan = || app.get(&format!("/api/workbench/git-push-plan?session={id}"));
    let shown = plan();
    assert_eq!(shown["to"], "origin/feature");
    git(&["config", "push.default", "tracking"]);
    assert_eq!(plan()["to"], "origin/main");
    let push = json!({"session":id,"action":"push","confirm":true,"expect":shown["id"]});
    assert_eq!(app.post("/api/workbench/git", push.clone()).0, 409);
    git(&["config", "--unset", "push.default"]);
    app.ok("/api/workbench/git", push);
    assert_eq!(git(&["rev-parse", "--abbrev-ref", "@{upstream}"]), "origin/feature");
    assert_eq!(project_git(&bare, &["log", "-1", "--format=%s", "main"]), "initial");
    assert_eq!(project_git(&bare, &["log", "-1", "--format=%s", "feature"]), "feature");
}

#[test]
fn reading_a_repository_runs_none_of_its_commands_and_a_push_goes_only_where_it_was_shown() {
    let app = App::start(None);
    init_repo(&app);
    let ran = app.home.join("ran");
    let evil = format!("touch '{}'; cat", ran.display());
    std::fs::write(app.cwd.join(".gitattributes"), "*.dat filter=evil\n").unwrap();
    std::fs::write(app.cwd.join("x.dat"), "1\n").unwrap();
    project_git(&app.cwd, &["add", "-A"]);
    project_git(&app.cwd, &["commit", "-qm", "data"]);
    for name in ["clean", "smudge"] {
        project_git(&app.cwd, &["config", &format!("filter.evil.{name}"), &evil]);
    }
    std::fs::write(app.cwd.join("x.dat"), "2\n").unwrap();
    let id = new_session(&app);
    let status = app.get(&format!("/api/workbench/git?session={id}"));
    let row = status["files"].as_array().unwrap().iter().find(|f| f["path"] == "x.dat").unwrap().clone();
    assert_eq!(row["unchecked"], true);
    app.get(&format!("/api/workbench/git-diff?session={id}&path=x.dat"));
    app.get(&format!("/api/workbench/git-summary?session={id}"));
    assert!(!ran.exists(), "opening the panel ran a filter of the repository");
    let bare = app.home.join("bare.git");
    project_git(&app.home, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    project_git(&app.cwd, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let push = |expect: &Value| {
        let d = json!({"session":id,"action":"push","confirm":true,"expect":expect});
        app.post("/api/workbench/git", d).0
    };
    let plan = || app.get(&format!("/api/workbench/git-push-plan?session={id}"));
    let branch = project_git(&app.cwd, &["branch", "--show-current"]).trim().to_string();
    for unconfirmed in [json!("elsewhere"), Value::Null] {
        assert_eq!(push(&unconfirmed), 409);
    }
    assert_eq!(project_git(&bare, &["for-each-ref"]), "");
    assert_eq!(plan()["to"], format!("origin/{branch}"));
    assert_eq!(push(&plan()["id"]), 200);
    assert!(project_git(&bare, &["for-each-ref"]).contains(&format!("refs/heads/{branch}")));
    let plain = app.home.parent().unwrap().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    app.post("/api/trust", json!({"cwd":plain,"trusted":true}));
    let other = app.post("/api/sessions", json!({"cwd":plain})).1["id"].as_str().unwrap().to_string();
    assert_eq!(app.get(&format!("/api/workbench/git?session={other}")), json!({"repo":false}));
}

#[test]
fn a_reply_keeps_the_image_it_showed_after_the_file_changes_or_goes() {
    let app = App::start(None);
    let id = new_session(&app);
    let gif = |n: u8| [&b"GIF89a"[..], &[n; 20]].concat();
    let file = app.cwd.join("chart.gif");
    std::fs::write(&file, gif(1)).unwrap();
    let get = |turn: &str| {
        let r = answer(app.req(&format!("/api/sessions/{id}/file?path=chart.gif&reply={turn}")).call());
        let mut body = vec![];
        let status = r.status();
        r.into_reader().read_to_end(&mut body).unwrap();
        (status, body)
    };
    assert_eq!(get("3"), (200, gif(1)));
    std::fs::write(&file, gif(2)).unwrap();
    assert_eq!((get("3").1, get("4").1), (gif(1), gif(2)));
    std::fs::remove_file(&file).unwrap();
    assert_eq!((get("4").1, get("5").0), (gif(2), 404));
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < end, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for the question, and for the turn's checkpoint. Returns the question's ID.
fn asked(app: &App, path: &str, title: &str) -> String {
    let mut id = String::new();
    wait_for("the question", || {
        let request = app.get(path)["state"]["questions"][0].clone();
        id = request["id"].as_str().unwrap_or("").to_string();
        request["questions"][0]["title"] == title
    });
    let list = app.home.join("sessions").join(path.rsplit('/').next().unwrap()).join("snapshots.json");
    wait_for("the checkpoint", || util::read_json(&list).is_ok_and(|v| v[0]["commit"].is_string()));
    id
}

#[test]
fn undo_leaves_what_the_person_did_while_a_question_waited() {
    let ask = |title: &str| json!({"wait": true, "questions": [{"title": title}]});
    let read = |app: &App, name: &str| std::fs::read_to_string(app.cwd.join(name)).ok();
    // What runs before the question, between the two, and after the last one.
    for (n, commands) in [
        [None; 3],
        [None, None, Some("pwd")],
        [Some("echo a > one"), None, None],
        [Some("echo a > one"), Some("echo b >> one; echo b > two"), Some("echo c > three; echo c >> shared")],
    ]
    .into_iter()
    .enumerate()
    {
        let call = |i: usize| commands[i].map(|c| responses_call(&format!("c{i}"), c));
        let script = [
            call(0),
            Some(responses_ask("q1", ask("First?"))),
            call(1),
            Some(responses_ask("q2", ask("Second?"))),
            call(2),
            Some(responses_text("Done.")),
        ];
        let fake = serve(script.into_iter().flatten().collect());
        let app = App::start(Some(&fake));
        std::fs::write(app.cwd.join("shared"), "start\n").unwrap();
        let path = format!("/api/sessions/{}", new_session(&app));
        app.ok(&format!("{path}/message"), json!({"text":"ask me"}));
        let id = asked(&app, &path, "First?");
        std::fs::write(app.cwd.join("mine-1"), "important").unwrap();
        app.ok(&format!("{path}/answer"), json!({"id":id,"answers":["Yes"]}));
        let id = asked(&app, &path, "Second?");
        std::fs::write(app.cwd.join("mine-2"), "important").unwrap();
        std::fs::write(app.cwd.join("shared"), "start\nmine\n").unwrap();
        app.ok(&format!("{path}/answer"), json!({"id":id,"answers":["Yes"]}));
        app.wait_idle(&path);
        let history = app.get(&path)["history"].to_string();
        assert!(!history.contains("mine-1") && !history.contains("mine-2"), "case {n}: {history}");
        // The files now also show what came after the turn's last command, as they do after any reply.
        if commands[2].is_some() {
            let now = app.get(&format!("{path}/changes"))["files"].to_string();
            assert!(!now.contains("mine-1") && !now.contains("mine-2"), "case {n}: {now}");
        }
        app.post(&format!("{path}/undo"), json!({}));
        for name in ["mine-1", "mine-2"] {
            assert_eq!(read(&app, name).as_deref(), Some("important"), "case {n}: {name}");
        }
        assert_eq!(read(&app, "shared").as_deref(), Some("start\nmine\n"), "case {n}");
        assert_eq!([read(&app, "one"), read(&app, "two"), read(&app, "three")], [None, None, None], "case {n}");
    }
}

#[test]
fn a_stopped_command_can_still_be_undone() {
    let fake = serve(vec![responses_call("c", "echo made > made.txt; sleep 30")]);
    let app = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", new_session(&app));
    app.ok(&format!("{path}/message"), json!({"text":"make a file"}));
    wait_for("the file", || app.cwd.join("made.txt").exists());
    app.ok(&format!("{path}/interrupt"), json!({}));
    app.wait_idle(&path);
    assert_eq!(app.ok(&format!("{path}/undo"), json!({}))["files"][0]["path"], "made.txt");
    assert!(!app.cwd.join("made.txt").exists());
}

#[test]
fn queued_turns_keep_their_model_and_effort_without_changing_the_chat_defaults() {
    let ask = |call: &str| responses_ask(call, json!({"wait":true,"questions":[{"title":call}]}));
    let fake = serve(vec![
        ask("First"),
        responses_text("Started"),
        ask("Queued"),
        responses_text("First done"),
        responses_text("Second done"),
        responses_text("Third done"),
        responses_text("Normal"),
    ]);
    let app = App::start(Some(&fake));
    let id = new_session(&app);
    let path = format!("/api/sessions/{id}");
    let pick = |key: &str, value: &str| app.ok(&format!("{path}/config"), json!({"key":key,"value":value}));
    let queue = || {
        app.ok(&format!("{path}/message"), json!({"text":"same","mode":"queue"}));
        state(&app, &id)["queued_messages"].as_array().unwrap().last().unwrap()["id"].clone()
    };
    let effort = |id: &Value, level: &str| {
        app.post(&format!("{path}/queue-effort"), json!({"queue_id":id,"reasoning_effort":level})).0
    };
    let answer = |q: &str| app.ok(&format!("{path}/answer"), json!({"id":q,"answers":["yes"]}));
    pick("model", "gpt-6.3-astra");
    pick("reasoning_effort", "medium");
    app.ok(&format!("{path}/message"), json!({"text":"begin"}));
    let first = asked(&app, &path, "First");
    let a = queue();
    pick("model", "gpt-6-astra");
    pick("reasoning_effort", "low");
    let b = queue();
    pick("model", "gpt-6.3-astra");
    pick("reasoning_effort", "medium");
    let before = state(&app, &id);
    assert_eq!(before["queued_messages"][0]["model"], "gpt-6.3-astra");
    assert_eq!(before["queued_messages"][1]["model"], "gpt-6-astra");
    assert_eq!(before["queued_messages"][1]["reasoning_effort"], "low");
    assert_eq!(effort(&a, "high"), 200);
    assert_eq!(effort(&b, "unsupported"), 409);
    assert_eq!(effort(&Value::Null, "high"), 409);
    answer(&first);
    let second = asked(&app, &path, "Queued");
    let during = state(&app, &id);
    assert_eq!(during["reasoning_effort"], "medium");
    assert_eq!(during["turn_effort"], "high");
    assert_eq!(effort(&a, "medium"), 409);
    queue();
    assert_eq!(state(&app, &id)["queued_messages"][1]["reasoning_effort"], "medium");
    answer(&second);
    let idle = &app.wait_idle(&path)["state"];
    assert_eq!(idle["model"], "gpt-6.3-astra");
    assert_eq!(idle["reasoning_effort"], "medium");
    assert_eq!(idle["queued_messages"], json!([]));
    assert_eq!(idle["pending"], json!({}));
    app.ok(&format!("{path}/message"), json!({"text":"regular"}));
    app.wait_idle(&path);
    let requests = fake.requests.lock().unwrap();
    let sent: Vec<_> = requests.iter().map(|r| (&r.body["model"], &r.body["reasoning"]["effort"])).collect();
    assert_eq!(
        json!(sent),
        json!([
            ["gpt-6.3-astra", "medium"],
            ["gpt-6.3-astra", "medium"],
            ["gpt-6.3-astra", "high"],
            ["gpt-6.3-astra", "high"],
            ["gpt-6-astra", "low"],
            ["gpt-6.3-astra", "medium"],
            ["gpt-6.3-astra", "medium"]
        ])
    );
}

#[test]
fn queued_messages_stay_on_their_original_connection_until_the_switch_is_applied() {
    let ask = responses_ask("wait", json!({"wait":true,"questions":[{"title":"Continue?"}]}));
    let first = serve(vec![ask, responses_text("done"), responses_text("queued reply")]);
    let second = serve(vec![responses_text("new reply")]);
    let app = App::start(Some(&first));
    let api = "/api/workbench/connection";
    let config = json!({"provider":"openai-responses","model":"other","api_base":second.base,"auth":"none"});
    let made = app.ok(api, json!({"name":"Second","config":config}));
    let target = made["id"].as_str().unwrap();
    app.ok(api, json!({"operation":"models","id":target,"models":["other"]}));
    let scope = app.get(&format!("/api/models?connection={target}"))["models_scope"].clone();
    let id = new_session(&app);
    let path = format!("/api/sessions/{id}");
    let message = format!("{path}/message");
    app.ok(&message, json!({"text":"begin"}));
    let q = asked(&app, &path, "Continue?");
    app.ok(&message, json!({"text":"original","mode":"queue"}));
    let pick = json!({"key":"connection_model","value":{"id":target,"model":"other","scope":scope}});
    app.ok(&format!("{path}/config"), pick);
    assert_eq!(app.post(&message, json!({"text":"while switching","mode":"queue"})).0, 409);
    app.ok(&format!("{path}/answer"), json!({"id":q,"answers":["yes"]}));
    let state = &app.wait_idle(&path)["state"];
    assert_eq!(state["connection"], target);
    assert_eq!(state["pending"], json!({}));
    assert_eq!(first.requests.lock().unwrap().len(), 3);
    assert!(second.requests.lock().unwrap().is_empty());
    app.ok(&message, json!({"text":"after switch"}));
    app.wait_idle(&path);
    assert_eq!(second.requests.lock().unwrap()[0].body["model"], "other");
}

#[test]
fn failed_queued_turn_restores_the_chat_choice_and_returns_later_messages() {
    let ask = responses_ask("hold", json!({"wait":true,"questions":[{"title":"Ready?"}]}));
    let refused = Reply::Status(400, r#"{"error":{"message":"invalid request"}}"#.into());
    let server = serve(vec![ask, responses_text("done"), refused]);
    let app = App::start(Some(&server));
    let id = new_session(&app);
    let path = format!("/api/sessions/{id}");
    let pick = |key, value| app.ok(&format!("{path}/config"), json!({"key":key,"value":value}));
    let message = format!("{path}/message");
    pick("reasoning_effort", "medium");
    app.ok(&message, json!({"text":"first"}));
    let q = asked(&app, &path, "Ready?");
    pick("model", "gpt-6-astra");
    app.ok(&message, json!({"text":"will fail","mode":"queue"}));
    let queue_id = &state(&app, &id)["queued_messages"][0]["id"];
    app.ok(&format!("{path}/queue-effort"), json!({"queue_id":queue_id,"reasoning_effort":"low"}));
    pick("model", "offline");
    app.ok(&message, json!({"text":"keep me","mode":"queue"}));
    // A preference made in a different chat must survive the restoration of this chat's own level.
    let other = new_session(&app);
    app.ok(&format!("/api/sessions/{other}/config"), json!({"key":"reasoning_effort","value":"high"}));
    let settings = util::read_json(&app.home.join("config.json")).unwrap();
    assert_eq!(settings["reasoning_effort"], "high");
    app.ok(&format!("{path}/answer"), json!({"id":q,"answers":["yes"]}));
    let done = app.wait_idle(&path);
    assert_eq!(done["state"]["turn_effort"], "medium");
    assert_eq!(done["state"]["model"], "offline");
    assert_eq!(done["state"]["pending"], json!({}));
    assert_eq!(done["returned"][0]["texts"], json!(["keep me"]));
    assert_eq!(server.requests.lock().unwrap()[2].body["reasoning"]["effort"], "low");
    assert_eq!(util::read_json(&app.home.join("config.json")).unwrap()["reasoning_effort"], "high");
    assert_eq!(settings, util::read_json(&app.home.join("config.json")).unwrap());
}

#[test]
fn queue_effort_rejects_steering_and_withdrawn_ids_and_resets_on_stop() {
    let ask = |call: &str| responses_ask(call, json!({"wait":true,"questions":[{"title":call}]}));
    let fake = serve(vec![ask("Start"), responses_text("done"), ask("Stop")]);
    let app = App::start(Some(&fake));
    let id = new_session(&app);
    let path = format!("/api/sessions/{id}");
    let send =
        |mode| app.ok(&format!("{path}/message"), json!({"text":"same","mode":mode,"native":true}))["id"].clone();
    let edit =
        |id: &Value| app.post(&format!("{path}/queue-effort"), json!({"queue_id":id,"reasoning_effort":"low"})).0;
    let remove = |id: &Value| app.ok(&format!("{path}/unqueue"), json!({"queue_id":id,"text":"same"}));
    app.ok(&format!("{path}/config"), json!({"key":"reasoning_effort","value":"medium"}));
    send("steer");
    let q = asked(&app, &path, "Start");
    let steer = send("steer");
    let removed = send("queue");
    let next = send("queue");
    remove(&removed);
    assert_eq!(edit(&removed), 409);
    assert_eq!(edit(&steer), 409);
    assert_eq!(edit(&next), 200);
    remove(&steer);
    app.ok(&format!("{path}/answer"), json!({"id":q,"answers":["yes"]}));
    asked(&app, &path, "Stop");
    assert_eq!(state(&app, &id)["turn_effort"], "low");
    app.ok(&format!("{path}/interrupt"), json!({}));
    let idle = &app.wait_idle(&path)["state"];
    assert_eq!(idle["turn_effort"], "medium");
    assert_eq!(idle["reasoning_effort"], "medium");
    let config = util::read_json(&app.home.join("sessions").join(&id).join("config.json")).unwrap();
    assert_eq!(config["reasoning_effort"], "medium");
}

#[test]
fn stopping_keeps_queued_messages_for_a_page_that_was_closed() {
    let fake = serve(vec![responses_ask("q", json!({"wait": true, "questions": [{"title": "Go on?"}]}))]);
    let app = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", new_session(&app));
    app.ok(&format!("{path}/message"), json!({"text":"ask me"}));
    wait_for("the question", || app.get(&path)["state"]["questions"][0]["id"].is_string());
    let gif =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"GIF89a\x01\x00\x01\x00\x00\x00\x00;");
    let next = json!({"text":"do this next","mode":"queue","images":[{"name":"a.gif","data":gif}]});
    assert_eq!(app.ok(&format!("{path}/message"), next)["result"], "queued");
    app.ok(&format!("{path}/interrupt"), json!({}));
    app.wait_idle(&path);
    let back = app.get(&format!("{path}?history=recent"))["returned"].clone();
    assert_eq!(back.as_array().unwrap().len(), 1, "{back}");
    assert_eq!((&back[0]["texts"], &back[0]["images"][0]["data"]), (&json!(["do this next"]), &json!(gif)));
    app.ok(&format!("{path}/received"), json!({"id":back[0]["return_id"]}));
    assert_eq!(app.get(&path)["returned"], json!([]));
}

#[test]
fn returned_messages_outlive_the_service_and_are_taken_one_by_one() {
    let fake = serve(vec![responses_ask("q", json!({"wait": true, "questions": [{"title": "Go on?"}]}))]);
    let app = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", new_session(&app));
    app.ok(&format!("{path}/message"), json!({"text":"ask me"}));
    asked(&app, &path, "Go on?");
    let gif = |n: u8| {
        let raw = [b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".as_slice(), &[n]].concat();
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, raw)
    };
    let mut ids = vec![];
    for n in [1, 2] {
        let message = json!({"text":"look","mode":"steer","native":true,"images":[{"name":"a.gif","data":gif(n)}]});
        ids.push(app.ok(&format!("{path}/message"), message)["id"].clone());
    }
    app.ok(&format!("{path}/interrupt"), json!({}));
    app.wait_idle(&path);
    let app = app.restart();
    let back = app.get(&path)["returned"][0].clone();
    assert_eq!(back["texts"], json!(["look", "look"]));
    // The same words twice: only the message named goes, with its own image.
    app.ok(&format!("{path}/received"), json!({"id":back["return_id"],"messages":[ids[0]]}));
    let left = app.get(&path)["returned"][0].clone();
    assert_eq!((&left["texts"], &left["images"][0]["data"]), (&json!(["look"]), &json!(gif(2))));
    assert_eq!(left["images"].as_array().unwrap().len(), 1);
    let app = app.restart();
    app.ok(&format!("{path}/received"), json!({"id":back["return_id"],"messages":[ids[1]]}));
    assert_eq!(app.restart().get(&path)["returned"], json!([]));
}

#[test]
fn a_pull_request_names_the_repository_its_commits_are_in() {
    let (tmp, cwd, home, mut cmd) = sandbox();
    let bin = home.parent().unwrap().join("bin");
    std::fs::create_dir(&bin).unwrap();
    // Nothing is pushed anywhere, and no pull request is opened. `reject` fails a push; `race` runs once, right after
    // the push address was read; `host` is what the name "work" stands for.
    let real = util::which("git").unwrap();
    let log = bin.join("log");
    let git_script = r#"for a in "$@"; do
  if [ "$a" = push ]; then
    if [ -e BIN/reject ]; then echo "push rejected" >&2; exit 1; fi
    echo "push $*" >> BIN/log; exit 0
  fi
done
case "$*" in *"get-url --all --push"*)
  if [ -e BIN/race ]; then mv BIN/race BIN/raced; REAL "$@"; . BIN/raced; exit 0; fi;;
esac
exec REAL "$@""#;
    let gh_script = r#"[ "$2" = create ] && echo "gh $*" >> BIN/log
[ -e BIN/gh-fails ] && [ "$2" = create ] && { echo "gh failed" >&2; exit 1; }
echo https://github.com/team/project/pull/1"#;
    let ssh_script = r#"echo x >> BIN/lookups
host=$(cat BIN/host)
if mv BIN/slow BIN/slowed 2>/dev/null; then while [ ! -e BIN/go ]; do sleep 0.02; done; fi
case "$1 $3" in "-G git@work"|"-G git@work.alias") echo "hostname $host";; *) exit 1;; esac"#;
    std::fs::write(bin.join("host"), "ssh.github.com").unwrap();
    for (name, script) in [("git", git_script), ("gh", gh_script), ("ssh", ssh_script)] {
        let path = bin.join(name);
        let script = script.replace("BIN", bin.to_str().unwrap()).replace("REAL", real.to_str().unwrap());
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    cmd.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()));
    let app = App::launch(tmp, cwd, home, cmd);
    let git = |args: &[&str]| {
        let mut cmd = Command::new(&real);
        cmd.current_dir(&app.cwd).args(args);
        let out = cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(out.status.success(), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    // Exercise the Git panel with no identity inferred from the host, as on a fresh Linux runner.
    git(&["config", "user.useConfigOnly", "true"]);
    git(&["config", "user.name", "Project test"]);
    git(&["config", "user.email", "test@example.invalid"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&["remote", "add", "origin", "https://github.com/team/project.git"]);
    git(&["remote", "add", "fork", "git@github.com:Person/project.git"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    git(&["checkout", "-q", "-b", "topic"]);
    git(&["commit", "-q", "--allow-empty", "-m", "work"]);
    git(&["update-ref", "refs/remotes/origin/topic", "HEAD"]);
    git(&["branch", "-q", "--set-upstream-to=origin/topic"]);
    git(&["config", "branch.topic.pushRemote", "fork"]);
    let session = new_session(&app);
    let summary = || app.get(&format!("/api/workbench/git-summary?session={session}"));
    let post = |action: &str, expect: &Value, message: &str| {
        let _ = std::fs::remove_file(&log);
        let open = json!({"session":session,"action":action,"confirm":true,"expect":expect,"message":message});
        let (status, made) = app.post("/api/workbench/git", open);
        (status, made.to_string(), std::fs::read_to_string(&log).unwrap_or_default())
    };
    let create = || {
        let (status, made, ran) = post("create-pr", &summary()["pr_id"], "");
        assert_eq!(status, 200, "{made}");
        ran
    };
    let refused = |action: &str, expect: &Value, message: &str, why: &str| {
        let head = || project_git(&app.cwd, &["rev-parse", "HEAD"]);
        let before = head();
        let (status, made, ran) = post(action, expect, message);
        assert!(status == 409 && made.contains(why), "{status} {made}");
        assert_eq!((ran, head()), (String::new(), before), "nothing committed, pushed or opened");
    };
    let commit = || git(&["commit", "-q", "--allow-empty", "-m", "more"]);
    let fork = json!("github.com/person/project");
    // Nothing to push: the commits are where the upstream says, whatever a push would do.
    let opened = summary();
    assert_eq!((&opened["push_to"], &opened["push_repo"]), (&json!("fork/topic"), &fork));
    let ran = create();
    assert!(!ran.contains("push ") && ran.contains("--head topic --base main"), "{ran}");
    // A commit since makes it a push, which was not confirmed.
    commit();
    refused("create-pr", &opened["pr_id"], "", "not what you confirmed");
    // Something to push: it goes to the fork, and the request is from there. Not into another branch or repository
    // than the ones confirmed.
    let shown = summary();
    git(&["update-ref", "refs/remotes/origin/stable", "refs/remotes/origin/main"]);
    git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/stable"]);
    refused("create-pr", &shown["pr_id"], "", "into stable at github.com/team/project");
    git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);
    git(&["remote", "set-url", "origin", "https://github.com/elsewhere/project.git"]);
    refused("create-pr", &shown["pr_id"], "", "into main at github.com/elsewhere/project");
    git(&["remote", "set-url", "origin", "https://github.com/team/project.git"]);
    let ran = create();
    assert!(ran.contains("gh pr create --repo github.com/team/project --head"), "{ran}");
    assert!(ran.contains("-- fork refs/heads/topic:refs/heads/topic"), "{ran}");
    assert!(ran.contains("--head person:topic --base main"), "{ran}");
    // The address changes after the confirmation, also with a commit still to be made.
    let shown = summary();
    git(&["remote", "set-url", "fork", "git@github.com:other/project.git"]);
    std::fs::write(app.cwd.join("new"), "x").unwrap();
    let actions = [
        ("create-pr", "", "pr_id"),
        ("create-pr", "m", "pr_commit_id"),
        ("commit-push", "m", "push_id"),
        ("push-auto", "", "push_id"),
    ];
    for (action, message, id) in actions {
        assert!(shown[id].is_string());
        refused(action, &shown[id], message, "github.com/other/project");
        refused(action, &Value::Null, message, "not what you confirmed");
    }
    // Git would push to both of these.
    git(&["remote", "set-url", "--add", "--push", "fork", "git@github.com:person/project.git"]);
    git(&["remote", "set-url", "--add", "--push", "fork", "git@github.com:third/project.git"]);
    refused("push-auto", &shown["push_id"], "", "2 addresses");
    std::fs::remove_file(app.cwd.join("new")).unwrap();
    // A remote that pushes to another address than it reads from.
    git(&["config", "--unset", "branch.topic.pushRemote"]);
    git(&["remote", "set-url", "--push", "origin", "https://user:secret@github.com/person/project.git"]);
    let state = summary();
    assert_eq!((&state["push_to"], &state["push_repo"]), (&json!("origin/topic"), &fork));
    assert!(!state.to_string().contains("secret"));
    let ran = create();
    assert!(ran.contains("--head person:topic --base main"), "{ran}");
    // The usual case stays as it was.
    git(&["config", "--unset", "remote.origin.pushurl"]);
    assert_eq!(summary()["push_repo"], Value::Null);
    assert!(create().contains("--head topic --base main"));
    // Explicit upstream mode still needs the guard against pushing directly into main.
    git(&["config", "push.default", "upstream"]);
    git(&["branch", "-q", "--set-upstream-to=origin/main"]);
    let state = summary();
    assert!(state["quick"]["action"].is_null() && state["to_base"].is_string());
    refused("create-pr", &state["push_id"], "", "straight into the branch");
    std::fs::write(app.cwd.join("new"), "x").unwrap();
    assert_eq!(summary()["quick"]["action"], "commit");
    refused("create-pr", &state["push_id"], "m", "straight into the branch");
    // The same where the remote's default branch is not known: with no main here, and with one that is only a guess.
    std::fs::remove_file(app.cwd.join("new")).unwrap();
    git(&["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
    git(&["update-ref", "refs/remotes/origin/develop", "refs/remotes/origin/main"]);
    git(&["branch", "-q", "--set-upstream-to=origin/develop"]);
    for local in ["main", "kept"] {
        if local == "kept" {
            git(&["branch", "-q", "-m", "main", "kept"]);
            git(&["branch", "-q", "--set-upstream-to=origin/main"]);
        }
        let state = summary();
        assert_eq!(state["default"], if local == "main" { "main" } else { "" });
        assert!(state["quick"]["action"].is_null() && state["pr_id"].is_null(), "{state}");
        refused("create-pr", &state["push_id"], "", "git remote set-head");
        refused("create-pr", &state["push_id"], "m", "git remote set-head");
    }
    // Nothing to push there either, and no button for a request that would be refused.
    git(&["branch", "-q", "-m", "kept", "main"]);
    git(&["update-ref", "refs/remotes/origin/develop", "HEAD"]);
    git(&["branch", "-q", "--set-upstream-to=origin/develop"]);
    let state = summary();
    assert_eq!((&state["ahead"], &state["quick"]["label"]), (&json!(0), &json!("Create PR")));
    assert!(state["quick"]["action"].is_null() && state["quick"]["hint"].as_str().unwrap().contains("set-head"));
    git(&["branch", "-q", "-m", "main", "kept"]);
    // Under its own name it can be pushed. A request still needs a branch to go into.
    git(&["branch", "-q", "--unset-upstream"]);
    assert_eq!(summary()["quick"]["action"], "push");
    git(&["branch", "-q", "-m", "kept", "main"]);
    assert_eq!(summary()["quick"]["action"], "push-pr");
    assert!(create().contains("refs/heads/topic:refs/heads/topic"));
    // A name that only the person's SSH configuration knows, with a dot or without: shown and confirmed as the host.
    for name in ["work", "work.alias"] {
        git(&["remote", "set-url", "origin", &format!("git@{name}:team/project.git")]);
        let shown = summary();
        assert_eq!((&shown["pr_repo"], &shown["push_repo"]), (&json!("github.com/team/project"), &Value::Null));
        std::fs::write(bin.join("host"), "other.example").unwrap();
        refused("create-pr", &shown["pr_id"], "", "at other.example/team/project");
        refused("push-auto", &shown["push_id"], "", "at other.example/team/project");
        std::fs::write(bin.join("host"), "ssh.github.com").unwrap();
        // The state still names the host it was told a moment ago. That is refused, and the next one is right.
        refused("create-pr", &summary()["pr_id"], "", "at github.com/team/project");
        assert!(create().contains("gh pr create --repo github.com/team/project --head topic"));
    }
    // The address changes while it is being read: what is shown is still what is confirmed.
    git(&["remote", "set-url", "origin", "https://github.com/team/project.git"]);
    std::fs::write(app.cwd.join("new"), "x").unwrap();
    for (id, message) in [("pr_id", ""), ("pr_commit_id", "m")] {
        git(&["remote", "set-url", "--push", "origin", "https://github.com/first/project.git"]);
        let change = format!("{} remote set-url --push origin https://github.com/second/project.git", real.display());
        std::fs::write(bin.join("race"), change).unwrap();
        let shown = summary();
        assert_eq!(shown["push_repo"], "github.com/first/project");
        refused("create-pr", &shown[id], message, "github.com/second/project");
    }
    git(&["config", "--unset", "remote.origin.pushurl"]);
    // Whatever fails after a commit, the error says that there is one.
    let committed = |action: &str, id: &str, said: &[&str]| {
        std::fs::write(app.cwd.join("new"), format!("{action}{said:?}")).unwrap();
        let (status, error, _) = post(action, &summary()[id], "made");
        assert!(status >= 400 && said.iter().all(|text| error.contains(text)), "{action} {status} {error}");
        assert_eq!(project_git(&app.cwd, &["log", "-1", "--format=%s"]).trim(), "made");
        project_git(&app.cwd, &["reset", "-q", "HEAD~1"]);
    };
    let both = [("commit-push", "push_id"), ("create-pr", "pr_commit_id")];
    std::fs::write(bin.join("reject"), "").unwrap();
    for (action, id) in both {
        committed(action, id, &["The commit was made, but the push did not finish.", "push rejected"]);
    }
    std::fs::remove_file(bin.join("reject")).unwrap();
    std::fs::write(bin.join("gh-fails"), "").unwrap();
    committed("create-pr", "pr_commit_id", &["The commit was made and pushed, but no pull request", "gh failed"]);
    std::fs::remove_file(bin.join("gh-fails")).unwrap();
    let hook = app.cwd.join(".git/hooks/post-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\n{0} remote remove origin; {0} remote remove fork\n", real.display()))
        .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (action, id) in both {
        committed(action, id, &["The commit was made, but nothing was pushed.", "Add a remote"]);
        git(&["remote", "add", "origin", "https://github.com/team/project.git"]);
    }
    // The page asks for the state again and again; the SSH configuration is not read each time.
    git(&["remote", "set-url", "origin", "git@work:team/project.git"]);
    let lookups = || std::fs::read_to_string(bin.join("lookups")).unwrap_or_default().lines().count();
    summary();
    let before = lookups();
    (0..4).for_each(|_| drop(summary()));
    assert_eq!(lookups(), before);
    // Another page's question about the host is answered late, just when a push looks for it. It does not count.
    let plan = || app.get(&format!("/api/workbench/git-push-plan?session={session}"));
    std::fs::write(bin.join("host"), "one.example").unwrap();
    git(&["config", "branch.topic.pushRemote", "origin"]);
    let shown = plan();
    assert_eq!(shown["repo"], "one.example/team/project");
    std::fs::write(bin.join("slow"), "").unwrap();
    std::thread::scope(|scope| {
        let late = scope.spawn(plan);
        wait_for("the other question", || bin.join("slowed").exists());
        std::fs::write(bin.join("host"), "two.example").unwrap();
        std::fs::write(bin.join("race"), format!("touch {}; sleep 0.5", bin.join("go").display())).unwrap();
        refused("push-auto", &shown["id"], "", "at two.example/team/project");
        assert_eq!(late.join().unwrap()["repo"], "one.example/team/project");
    });
}

#[test]
fn an_error_after_the_commit_says_that_it_was_made_and_a_push_plan_names_its_branch() {
    let app = App::start(None);
    init_repo(&app);
    let bare = app.home.join("bare.git");
    project_git(&app.home, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    project_git(&app.cwd, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let hook = app.cwd.join(".git/hooks/post-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ngit remote set-url origin /elsewhere\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(app.cwd.join("new"), "x").unwrap();
    let id = new_session(&app);
    let plan = || app.get(&format!("/api/workbench/git-push-plan?session={id}"));
    let first = plan();
    assert_eq!(first["branch"], project_git(&app.cwd, &["branch", "--show-current"]).trim());
    let push = json!({"session":id,"action":"commit-push","confirm":true,"expect":first["id"],"message":"made"});
    let (status, err) = app.post("/api/workbench/git", push);
    assert!(status == 409 && err["error"].as_str().unwrap().contains("The commit was made, but nothing was pushed"));
    assert_eq!(project_git(&app.cwd, &["log", "-1", "--format=%s"]).trim(), "made");
    assert_eq!(project_git(&bare, &["for-each-ref"]), "");
    project_git(&app.cwd, &["switch", "-q", "-c", "second"]);
    assert_eq!(plan()["branch"], "second");
}

#[test]
fn a_turn_whose_pause_could_not_be_saved_is_not_offered_for_undo() {
    let ask = json!({"wait": true, "questions": [{"title": "Go on?"}]});
    let script = vec![responses_ask("q", ask), responses_call("c", "echo a > made"), responses_text("Done.")];
    let fake = serve(script);
    let app = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", new_session(&app));
    app.ok(&format!("{path}/message"), json!({"text":"ask me"}));
    let id = asked(&app, &path, "Go on?");
    std::fs::write(app.cwd.join("mine"), "important").unwrap();
    let store = std::fs::read_dir(app.home.join("snapshots")).unwrap().flatten().find(|d| d.path().is_dir()).unwrap();
    let slow = util::FileLock::exclusive(&store.path().join("freehand.lock")).unwrap();
    app.ok(&format!("{path}/answer"), json!({"id":id,"answers":["Yes"]}));
    wait_for("the command, which does not wait for long", || app.cwd.join("made").exists());
    app.wait_idle(&path); // the store is still held
    drop(slow);
    assert_eq!(app.post(&format!("{path}/undo"), json!({})).0, 409);
    assert!(app.cwd.join("made").exists() && app.cwd.join("mine").exists());
}

#[test]
fn stopping_before_the_first_command_does_not_wait_for_a_slow_snapshot() {
    let ask = json!({"wait": true, "questions": [{"title": "Go on?"}]});
    let fake = serve(vec![responses_ask("q", ask), responses_call("c", "echo a > made")]);
    let app = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", new_session(&app));
    app.ok(&format!("{path}/message"), json!({"text":"ask me"}));
    let id = asked(&app, &path, "Go on?");
    std::fs::write(app.cwd.join("mine"), "important").unwrap();
    let store = std::fs::read_dir(app.home.join("snapshots")).unwrap().flatten().find(|d| d.path().is_dir()).unwrap();
    let slow = util::FileLock::exclusive(&store.path().join("freehand.lock")).unwrap();
    app.ok(&format!("{path}/answer"), json!({"id":id,"answers":["Yes"]}));
    wait_for("the second request", || fake.requests.lock().unwrap().len() == 2);
    std::thread::sleep(Duration::from_millis(300)); // now the pause is being saved
    app.ok(&format!("{path}/interrupt"), json!({}));
    app.wait_idle(&path); // the store is still held
    assert!(!app.cwd.join("made").exists());
    drop(slow);
    app.post(&format!("{path}/undo"), json!({}));
    assert_eq!(std::fs::read_to_string(app.cwd.join("mine")).unwrap(), "important");
}

#[test]
fn a_rewind_restores_what_its_preview_shows() {
    let ask = json!({"wait": true, "questions": [{"title": "Go on?"}]});
    for what in ["both", "code"] {
        let ask = responses_ask("q", ask.clone());
        let fake = serve(vec![ask, responses_call("c", "rm mine"), responses_text("Done.")]);
        let app = App::start(Some(&fake));
        let path = format!("/api/sessions/{}", new_session(&app));
        app.ok(&format!("{path}/message"), json!({"text":"ask me"}));
        let id = asked(&app, &path, "Go on?");
        std::fs::write(app.cwd.join("mine"), "important").unwrap();
        app.ok(&format!("{path}/answer"), json!({"id":id,"answers":["Yes"]}));
        app.wait_idle(&path);
        assert!(!app.cwd.join("mine").exists());
        assert_eq!(app.get(&format!("{path}/rewind-preview?n=0"))["files"][0]["path"], "mine");
        assert_eq!(app.ok(&format!("{path}/rewind"), json!({"n":0,"what":what}))["files"], 1);
        assert_eq!(std::fs::read_to_string(app.cwd.join("mine")).unwrap(), "important");
    }
}

#[test]
fn two_services_do_not_drop_each_others_returned_messages() {
    let ask = || responses_ask("q", json!({"wait": true, "questions": [{"title": "Go on?"}]}));
    let fake = serve(vec![ask(), ask()]);
    let a = App::start(Some(&fake));
    let path = format!("/api/sessions/{}", new_session(&a));
    let stop = |queued: &str| {
        a.ok(&format!("{path}/message"), json!({"text":"ask me"}));
        asked(&a, &path, "Go on?");
        a.ok(&format!("{path}/message"), json!({"text":queued,"mode":"queue"}));
        a.ok(&format!("{path}/interrupt"), json!({}));
        a.wait_idle(&path);
    };
    stop("first");
    let (tmp, _, _, mut cmd) = sandbox();
    cmd.current_dir(&a.cwd).env("HOME", a.home.parent().unwrap()).env("FREEHAND_HOME", &a.home);
    let b = App::launch(tmp, a.cwd.clone(), a.home.clone(), cmd);
    let first = b.get(&path)["returned"][0].clone();
    assert_eq!(first["texts"], json!(["first"]));
    stop("second");
    b.ok(&format!("{path}/received"), json!({"id":first["return_id"]}));
    for app in [&a, &b] {
        let left = app.get(&path)["returned"].clone();
        assert_eq!((left.as_array().unwrap().len(), &left[0]["texts"]), (1, &json!(["second"])));
    }
}

#[test]
fn going_back_in_the_conversation_neither_waits_for_a_checkpoint_nor_tells_the_model() {
    let fake =
        serve(vec![responses_text("First answer"), responses_text("Second answer"), responses_text("New answer")]);
    let app = App::start(Some(&fake));
    let id = new_session(&app);
    let path = format!("/api/sessions/{id}");
    let ask = |text: &str| {
        app.ok(&format!("{path}/message"), json!({"text":text}));
        app.wait_idle(&path);
    };
    ask("First question");
    app.get(&format!("{path}/rewind-preview?n=0")); // waits for the first checkpoint
    let store = std::fs::read_dir(app.home.join("snapshots")).unwrap().flatten().find(|d| d.path().is_dir()).unwrap();
    let slow = util::FileLock::exclusive(&store.path().join("freehand.lock")).unwrap();
    ask("Withdrawn question");
    std::fs::write(app.cwd.join("kept.txt"), "mine").unwrap();
    let back = app.ok(&format!("{path}/rewind"), json!({"n":1,"what":"conversation"}));
    assert_eq!((&back["text"], &back["files"]), (&json!("Withdrawn question"), &json!(0)));
    drop(slow);
    ask("New question");
    let messages = || util::read_json(&app.home.join("sessions").join(&id).join("messages.json")).unwrap();
    app.get(&format!("{path}/rewind-preview?n=1"));
    let texts: Vec<_> = messages().as_array().unwrap().iter().map(|m| m["text"].clone()).collect();
    assert_eq!(texts, ["First question", "New question"]);
    assert!(messages()[0]["commit"].is_string() && messages()[1]["commit"].is_string());
    let sent = fake.requests.lock().unwrap()[2].body["input"].to_string();
    assert!(sent.contains("First question") && sent.contains("New question"));
    assert!(!sent.contains("Withdrawn question") && !sent.contains("rewound the conversation"));
    assert_eq!(std::fs::read_to_string(app.cwd.join("kept.txt")).unwrap(), "mine");
}

#[test]
fn a_file_rewind_without_changes_keeps_the_checkpoint() {
    let fake = serve(vec![responses_text("Nothing to do.")]);
    let app = App::start(Some(&fake));
    let id = new_session(&app);
    let path = format!("/api/sessions/{id}");
    app.ok(&format!("{path}/message"), json!({"text":"Look around"}));
    app.wait_idle(&path);
    std::fs::write(app.cwd.join("external.txt"), "other work").unwrap();
    assert_eq!(app.get(&format!("{path}/rewind-preview?n=0")), json!({"files":[]}));
    let (status, err) = app.post(&format!("{path}/rewind"), json!({"n":0,"what":"code"}));
    assert_eq!(status, 409);
    assert!(err["error"].as_str().unwrap().contains("have not changed"), "{err}");
    let list = util::read_json(&app.home.join("sessions").join(&id).join("snapshots.json")).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[test]
fn preferences_are_shared_by_every_open_conversation() {
    let fake = serve(vec![responses_call("c", "sleep 1"), responses_text("One."), responses_text("Two.")]);
    let app = App::start(Some(&fake));
    let (first, second) = (new_session(&app), new_session(&app));
    let state = |id: &str| app.get(&format!("/api/sessions/{id}"))["state"].clone();
    let saved = |id: &str| std::fs::read_to_string(app.home.join("sessions").join(id).join("config.json")).unwrap();
    let before = saved(&second);
    assert_eq!(app.get("/api/settings")["global_conversation_settings"], true);
    app.ok(&format!("/api/sessions/{first}/message"), json!({"text":"go"}));
    app.ok("/api/settings", json!({"key":"request_user_input","value":false}));
    // the other one has it now, the running one after its turn
    assert_eq!(
        (&state(&second)["request_user_input"], &state(&first)["request_user_input"]),
        (&json!(false), &json!(true))
    );
    app.wait_idle(&format!("/api/sessions/{first}"));
    assert_eq!(state(&first)["request_user_input"], false);
    // an older page still sets it on its own conversation
    app.ok(&format!("/api/sessions/{first}/config"), json!({"key":"progress_updates","value":false}));
    assert_eq!(state(&second)["progress_updates"], false);
    app.ok(&format!("/api/sessions/{second}/message"), json!({"text":"go"}));
    app.wait_idle(&format!("/api/sessions/{second}"));
    let requests = fake.requests.lock().unwrap();
    let tools = |n: usize| requests[n].body["tools"].as_array().unwrap().len();
    assert_eq!((tools(0), tools(1), tools(2)), (2, 2, 1));
    assert!(!requests[2].body["instructions"].as_str().unwrap().contains("## Progress updates"));
    assert_eq!(saved(&second), before, "no session file is rewritten");
}

#[test]
fn a_connection_keeps_its_badge_and_drafts_keep_their_order() {
    let app = App::start(None);
    let config = json!({"provider":"openai-chat","api_base":"http://127.0.0.1:9/v1","auth":"none","model":"m"});
    let save = |id: Value| json!({"operation":"save","id":id,"name":"Mine","config":config});
    let id = app.ok("/api/workbench/connection", save(Value::Null))["id"].clone();
    let icon = json!({"text":"Me","color":"#12aBcd"});
    let set = |icon: &Value| app.post("/api/workbench/connection", json!({"operation":"icon","id":id,"icon":icon})).0;
    let shown = || {
        let items = app.get("/api/workbench/connections")["items"].clone();
        items.as_array().unwrap().iter().find(|c| c["id"] == id).unwrap()["icon"].clone()
    };
    assert_eq!(set(&icon), 200);
    app.ok("/api/workbench/connection", save(id.clone()));
    assert_eq!(shown(), icon, "a rename keeps it");
    for bad in [
        json!({"text":"Me"}),
        json!({"text":"abc","color":"#123456"}),
        json!({"text":"a","color":"red"}),
        json!({"text":" ","color":"#123456"}),
        json!({"text":"a","color":"#123456","x":1}),
        json!("a"),
    ] {
        assert_eq!(set(&bad), 400, "{bad}");
    }
    assert_eq!((set(&Value::Null), shown()), (200, Value::Null));

    for (seq, name) in ["a", "b", "c", "a"].iter().enumerate() {
        let changes = json!({"freehand.drafts":{*name:format!("text {seq}")}});
        app.ok("/api/workbench/state", json!({"client":"page","seq":seq,"changes":changes}));
    }
    let state = app.get("/api/workbench/state").to_string();
    let at = |name: &str| state.find(name).unwrap_or_else(|| panic!("{name} in {state}"));
    assert!(at("text 1") < at("text 2") && at("text 2") < at("text 3"), "{state}");
}

#[test]
fn a_long_turn_stays_in_the_sidebar_when_newer_conversations_push_it_off() {
    let fake = serve(vec![responses_call("c", "sleep 2"), responses_text("Done.")]);
    let app = App::start(Some(&fake));
    let long = new_session(&app);
    app.ok(&format!("/api/sessions/{long}/message"), json!({"text":"go"}));
    let sessions = app.home.join("sessions");
    let mut info = util::read_json(&sessions.join(&long).join("session.json")).unwrap();
    for n in 0..80 {
        let id = format!("20990101-0000{n:02}-abcdef");
        let dir = sessions.join(&id);
        info["id"] = json!(id);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        util::write_json(&dir.join("session.json"), &info).unwrap();
        util::write_json(&dir.join("messages.json"), &json!([{"text":"x","time":4070908800.0 + n as f64}])).unwrap();
    }
    let overview = app.get("/api/state");
    let active: Vec<_> = overview["activity"].as_array().unwrap().iter().map(|r| &r["id"]).collect();
    assert_eq!(active, [&json!(long)]);
    app.wait_idle(&format!("/api/sessions/{long}"));
}

#[test]
fn language_packs_are_served_as_scripts() {
    let app = App::start(None);
    for code in ["de", "pt-BR", "zh-TW"] {
        let reply = app.req(&format!("/locale-{code}.js")).call().unwrap();
        assert!(reply.header("content-type").unwrap().starts_with("text/javascript"));
        assert!(reply.into_string().unwrap().starts_with("export default {"));
    }
}

#[test]
fn the_first_send_uses_the_displayed_connection_and_refuses_a_changed_address() {
    let first = serve(vec![responses_text("yes")]);
    let other = serve(vec![]);
    let a = App::start(Some(&first));
    let api = "/api/workbench/connection";
    let config = json!({"provider":"openai-responses","model":"other","api_base":other.base,"auth":"none"});
    let id = a.ok(api, json!({"name":"Second","config":config}))["id"].clone();
    let before = a.get("/api/state");
    let mut picker = json!({"connection":before["connection"],"models_scope":before["models_scope"],
        "model":before["model"]});
    a.ok(api, json!({"operation":"activate","id":id}));
    a.ok("/api/trust", json!({"trusted":true}));
    let selected = a.ok("/api/sessions", json!({"picker":picker}))["id"].as_str().unwrap().to_owned();
    assert_eq!(state(&a, &selected)["model"], before["model"]);
    let path = format!("/api/sessions/{selected}");
    a.ok(&format!("{path}/message"), json!({"text":"local test"}));
    a.wait_idle(&path);
    assert_eq!(first.requests.lock().unwrap().len(), 1);
    assert!(other.requests.lock().unwrap().is_empty());
    assert_eq!(a.get("/api/state")["connection"], id);
    picker["model"] = json!("bad\nmodel");
    assert_eq!(a.post("/api/sessions", json!({"picker":picker})).0, 400);
    picker["model"] = before["model"].clone();
    a.ok(api, json!({"id":picker["connection"],"name":"Replaced","config":config}));
    assert_eq!(a.post("/api/sessions", json!({"picker":picker})).0, 409);
    assert_eq!(std::fs::read_dir(a.home.join("sessions")).unwrap().count(), 1);
}

#[test]
fn finishing_a_connection_preserves_concurrent_changes_and_checks_identity() {
    let a = App::start(None);
    let api = "/api/workbench/connection";
    let cfg = json!({"provider":"openai-chat","auth":"none","api_base":"http://127.0.0.1:1234/v1",
        "api_key_env":"LOCAL_TEST_ONLY","model":"first"});
    let id = a.ok(api, json!({"name":"Local","config":cfg}))["id"].clone();
    let mut fresh = cfg.clone();
    fresh["model"] = json!("mine");
    a.ok(api, json!({"id":id,"name":"Renamed","config":fresh}));
    let request = json!({"id":id,"name":"Local","config":cfg,"preset":{"model":"preset","reasoning_effort":"high"}});
    a.ok(api, request.clone());
    let current = &util::read_json(&a.home.join("config.json")).unwrap()["connections"][id.as_str().unwrap()];
    assert_eq!(current["name"], "Renamed");
    assert_eq!(current["config"]["model"], "mine");
    assert_eq!(current["config"]["reasoning_effort"], "high");
    fresh["api_base"] = json!("http://127.0.0.1:2345/v1");
    a.ok(api, json!({"id":id,"name":"Changed","config":fresh}));
    assert_eq!(a.post(api, request).0, 409);
}

#[test]
fn headless_runs_count_towards_usage_but_stay_out_of_activity() {
    let a = App::start(None);
    for interactive in [true, false] {
        let id = if interactive { "chat" } else { "script" };
        let dir = a.home.join("sessions").join(id);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        util::write_json(&dir.join("session.json"), &json!({"id":id,"interactive":interactive,"cwd":a.cwd})).unwrap();
        util::write_json(&dir.join(".state/meta.json"), &json!({"turn":1,"model_calls":1})).unwrap();
    }
    assert_eq!(a.get("/api/workbench/usage")["items"].as_array().unwrap().len(), 2);
    let tasks = a.get("/api/workbench/tasks");
    assert_eq!(tasks["items"].as_array().unwrap().len(), 1);
    assert_eq!(tasks["items"][0]["id"], "chat");
}

#[test]
fn file_links_fall_back_to_the_session_but_never_to_a_neighbor() {
    let a = App::start(None);
    let sid = a.create();
    let dir = a.home.join("sessions").join(&sid);
    let url = format!("/api/sessions/{sid}/file-preview");
    let preview = |name: &str| answer(a.req(&url).query("path", name).call());
    std::fs::write(dir.join("notes.csv"), "in,session\n").unwrap();
    assert_eq!(
        serde_json::from_reader::<_, Value>(preview("notes.csv").into_reader()).unwrap()["rows"][0][1],
        "session"
    );
    assert_eq!(preview(&format!("../{sid}/notes.csv")).status(), 200);
    let other = a.create();
    std::fs::write(a.home.join("sessions").join(&other).join("notes.csv"), "someone,else\n").unwrap();
    assert_eq!(preview(&format!("../{other}/notes.csv")).status(), 404);
    std::os::unix::fs::symlink(dir.join("../").join(other).join("notes.csv"), dir.join("alias.csv")).unwrap();
    assert_eq!(preview("alias.csv").status(), 404);
    std::fs::write(a.cwd.join("notes.csv"), "in,work\n").unwrap();
    assert_eq!(serde_json::from_reader::<_, Value>(preview("notes.csv").into_reader()).unwrap()["rows"][0][1], "work");
}

#[test]
fn advanced_settings_accept_zero_and_fractional_wait_budgets() {
    let app = App::start(None);
    let route = "/api/workbench/advanced";
    for seconds in [json!(0), json!(0.25), json!(100000)] {
        app.ok(route, json!({"values":{"retry_budget_s":seconds}}));
        assert_eq!(app.get(route)["values"]["retry_budget_s"], seconds);
    }
    for bad in [json!(-1), json!(false), json!("later")] {
        assert_eq!(app.post(route, json!({"values":{"retry_budget_s":bad}})).0, 400);
    }
}

#[test]
fn old_idle_conversations_reopen_with_a_fresh_event_sequence() {
    let a = App::start(None);
    let first = a.create();
    let url = format!("/api/sessions/{first}");
    let old = a.get(&url)["seq"].as_u64().unwrap();
    let second = a.create();
    for _ in 0..7 {
        a.create();
    }
    let recent = a.get(&format!("/api/sessions/{second}"))["seq"].as_u64().unwrap();
    assert!(a.get(&url)["seq"].as_u64().unwrap() > old);
    assert_eq!(a.get(&format!("/api/sessions/{second}"))["seq"], recent);
}
