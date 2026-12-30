//! Start a scripted MCP server using the test binary itself. All homes and endpoints are local to this test.
mod common;
use common::*;
use freehand::util;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn cli(tmp: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
    cmd.env_clear()
        .env("HOME", tmp)
        .env("FREEHAND_HOME", tmp)
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("ECHO_LABEL", "value on this call")
        .current_dir(tmp);
    cmd
}

fn succeeds(cmd: &mut Command) -> String {
    let res = cmd.output().unwrap();
    assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));
    String::from_utf8(res.stdout).unwrap()
}

#[test]
fn stdio_fixture() {
    if std::env::var_os("FH_ECHO_SERVER").is_none() {
        return;
    }
    println!();
    let mut seen = 0;
    let mut ping = false;
    let mut unsupported = false;
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let m: Value = serde_json::from_str(&line).unwrap();
        let id = &m["id"];
        let args = &m["params"];
        let result = match m["method"].as_str().unwrap_or_default() {
            "initialize" => {
                assert_eq!(args["clientInfo"]["name"], "freehand");
                assert_eq!(args["protocolVersion"], "2025-06-18");
                json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})
            }
            "notifications/initialized" => {
                println!(r#"{{"id":"remote","method":"ping"}}"#);
                println!(r#"{{"id":"roots","method":"roots/list"}}"#);
                println!(r#"{{"method":"notifications/tools/list_changed"}}"#);
                continue;
            }
            "tools/list" if args["cursor"].is_null() => json!({"tools":[{"name":"echo",
                "description":"First line.\nSecond line.","inputSchema":{"required":["text"]}}],"nextCursor":"next"}),
            "tools/list" => json!({"tools":[{"name":"more"}]}),
            "tools/call" => {
                seen += 1;
                let label = std::env::var("FH_ECHO_SERVER").unwrap();
                match args["name"].as_str().unwrap() {
                    "where" => json!({"content":[{"type":"text","text":format!("{} {}",
                        std::process::id(),std::env::current_dir().unwrap().display())}]}),
                    "slow" => {
                        std::thread::sleep(Duration::from_secs(15));
                        json!({})
                    }
                    "fail" => json!({"content":[{"type":"text","text":"bad input"}],"isError":true}),
                    _ => json!({"content":[{"type":"text","text":format!("{} | {label} | {seen}",
                        args["arguments"]["text"].as_str().unwrap_or_default())}]}),
                }
            }
            "" if id == "remote" => {
                ping = m["result"] == json!({});
                continue;
            }
            "" if id == "roots" => {
                unsupported = m["error"]["code"] == -32601;
                continue;
            }
            _ => continue,
        };
        println!("{}", json!({"id":id,"result":result}));
        std::io::stdout().flush().unwrap();
    }
    if seen > 0 && ping && unsupported {
        println!("done");
    }
}

fn add(dir: &Path, persist: bool) {
    let mut cmd = cli(dir);
    cmd.args(["mcp", "add", "files", "--env", "FH_ECHO_SERVER=${ECHO_LABEL}"]);
    if persist {
        cmd.arg("--persistent");
    }
    cmd.arg("--").arg(std::env::current_exe().unwrap()).args(["--exact", "stdio_fixture", "--nocapture"]);
    assert!(succeeds(&mut cmd).contains("Added files"));
}

#[test]
fn list_add_paginate_call_stdin_and_remove() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    add(d, false);
    assert!(succeeds(cli(d).arg("mcp")).contains("files  "));
    let cfg = fs::read_to_string(d.join("config.json")).unwrap();
    assert!(cfg.contains("${ECHO_LABEL}") && !cfg.contains("value on this call"));
    assert_eq!(succeeds(cli(d).args(["mcp", "tools", "files"])), "echo  First line.\nmore  \n");
    let one = succeeds(cli(d).args(["mcp", "tools", "files", "echo"]));
    assert!(one.contains("Second line.\n\nInput schema:") && one.contains("\"required\": [\n  \"text\""));
    let all = succeeds(cli(d).args(["mcp", "tools", "files", "--json"]));
    assert_eq!(serde_json::from_str::<Value>(&all).unwrap()[1]["name"], "more");
    let mut child = cli(d)
        .args(["mcp", "call", "files", "echo", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"text":"from stdin"}"#).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(String::from_utf8(result.stdout).unwrap(), "from stdin | value on this call | 1\n");
    let res = cli(d).args(["mcp", "call", "files", "fail"]).output().unwrap();
    assert_eq!(res.status.code(), Some(1));
    assert_eq!(res.stdout, b"bad input\n");
    assert_eq!(succeeds(cli(d).args(["mcp", "remove", "files"])), "Removed files.\n");
    assert_eq!(cli(d).args(["mcp", "tools", "files"]).status().unwrap().code(), Some(2));
}

#[test]
fn a_model_can_use_a_configured_server_from_bash_without_an_extra_runtime_tool() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    add(d, false);
    let cmd = format!("'{}' mcp call files echo '{{\"text\":\"from the model\"}}'", env!("CARGO_BIN_EXE_freehand"));
    let fake = serve(vec![responses_call("c1", &cmd), responses_text("finished")]);
    let mut cfg = util::read_json(&d.join("config.json")).unwrap();
    cfg["api_base"] = json!(fake.base);
    util::write_json(&d.join("config.json"), &cfg).unwrap();
    let work = d.join("work");
    fs::create_dir_all(&work).unwrap();
    succeeds(cli(d).current_dir(&work).args(["-p", "use the echo tool"]));
    let requests = fake.requests.lock().unwrap();
    let text = requests[0].body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("<mcp_servers>") && text.contains("\n- files\n</mcp_servers>") && !text.contains("ECHO_LABEL")
    );
    assert!(text.contains("mcp tools <server> <tool>") && text.contains("mcp call <server> <tool>"));
    assert!(requests[1].body["input"].to_string().contains("from the model | value on this call | 1"));
    assert!(requests[0].body["tools"].as_array().unwrap().iter().all(|t| t["name"] != "mcp" && t["name"] != "echo"));
}

#[test]
fn timeouts_and_non_objects_are_rejected_before_any_slow_call() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    add(d, false);
    let start = Instant::now();
    for bad in ["NaN", "inf", "0"] {
        let r = cli(d).args(["mcp", "call", "files", "slow", "--timeout", bad]).output().unwrap();
        assert!(!r.status.success());
    }
    assert_eq!(cli(d).args(["mcp", "call", "files", "slow", "[]"]).output().unwrap().status.code(), Some(2));
    let ret = cli(d).args(["mcp", "call", "files", "slow", "--timeout", "0.4"]).output().unwrap();
    assert_eq!(ret.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&ret.stderr).contains("no answer from the server in 0.4 seconds"));
    assert!(start.elapsed() < Duration::from_secs(8));
}

fn initialized() -> Reply {
    Reply::Raw(Box::new(|stream| {
        let body = json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26"}}).to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: local-one\r\n\
            Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
    }))
}

#[test]
fn streamable_http_propagates_negotiation_but_only_saves_header_templates() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let fake = serve(vec![
        Reply::Status(401, "request declined".into()),
        initialized(),
        Reply::Status(202, String::new()),
        Reply::Sse(sse(&[
            json!({"method":"notifications/progress"}),
            json!({"id":2,"result":{"tools":[{"name":"find","description":"Search the docs."}]}}),
        ])),
        initialized(),
        Reply::Status(202, String::new()),
        Reply::Status(
            200,
            json!([{"id":10,"result":{}},{"id":2,"result":{
            "content":[{"type":"text","text":"result text"},{"type":"resource_link","uri":"custom://more"}]}}])
            .to_string(),
        ),
    ]);
    let url = format!("{}/mcp", fake.base);
    succeeds(cli(d).args(["mcp", "add", "docs", "--url", &url, "--header", "X-Label=${ECHO_LABEL}"]));
    let r = cli(d).args(["mcp", "tools", "docs"]).output().unwrap();
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("docs: the server answered HTTP 401"));
    assert_eq!(succeeds(cli(d).args(["mcp", "tools", "docs"])), "find  Search the docs.\n");
    let out = succeeds(cli(d).args(["mcp", "call", "docs", "find", r#"{"q":"local"}"#]));
    assert_eq!(out, "result text\n[resource custom://more]\n");
    assert!(!fs::read_to_string(d.join("config.json")).unwrap().contains("value on this call"));
    let seen = fake.requests.lock().unwrap();
    assert_eq!(seen.len(), 7);
    let last = seen.last().unwrap();
    assert_eq!(last.header("Mcp-Session-Id"), Some("local-one"));
    assert_eq!(last.header("MCP-Protocol-Version"), Some("2025-03-26"));
    assert_eq!(last.header("X-Label"), Some("value on this call"));
    assert_eq!(last.body["method"], "tools/call");
    assert_eq!(last.body["params"]["arguments"]["q"], "local");
}

#[test]
fn persisted_stdio_shares_the_process_and_releases_the_socket() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let d = tmp.path();
    struct Stop<'a>(&'a Path);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            for f in fs::read_dir(self.0.join("mcp")).into_iter().flatten().flatten() {
                if let Ok(mut sock) = UnixStream::connect(f.path()) {
                    let _ = writeln!(sock, r#"{{"op":"stop"}}"#);
                }
            }
        }
    }
    add(d, true);
    let stop = Stop(d);
    let call = || succeeds(cli(d).args(["mcp", "call", "files", "echo", r#"{"text":"again"}"#]));
    assert_eq!(call(), "again | value on this call | 1\n");
    assert_eq!(call(), "again | value on this call | 2\n");
    let file = fs::read_dir(d.join("mcp")).unwrap().flatten().find(|e| e.file_type().unwrap().is_socket()).unwrap();
    let first = d.join("first");
    let below = first.join("sub");
    let second = d.join("second");
    for folder in [&below, &second] {
        fs::create_dir_all(folder.join("tools/tools")).unwrap();
    }
    succeeds(Command::new("git").args(["init", "-q"]).arg(&first));
    let location = |dir: &Path| succeeds(cli(d).current_dir(dir).args(["mcp", "call", "files", "where"]));
    let a = location(&first);
    assert!(a.trim().ends_with(first.canonicalize().unwrap().to_str().unwrap()), "{a}");
    assert_eq!(location(&below), a);
    assert!(location(&second).trim().ends_with(second.canonicalize().unwrap().to_str().unwrap()));
    let cfg = d.join("config.json");
    let mut data = util::read_json(&cfg).unwrap();
    data["mcp_servers"]["files"]["cwd"] = json!("tools");
    util::write_json(&cfg, &data).unwrap();
    for dir in [&below, &second] {
        let actual = location(dir);
        assert!(actual.trim().ends_with(dir.join("tools").canonicalize().unwrap().to_str().unwrap()), "{actual}");
    }
    data["mcp_servers"]["files"]["cwd"] = json!(first);
    util::write_json(&cfg, &data).unwrap();
    assert_eq!(location(&second), a);
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    drop(stop);
    let start = Instant::now();
    while file.path().exists() {
        assert!(start.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn invalid_session_bindings_and_removed_servers_never_fall_back_to_personal_servers() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    add(d, false);
    let folder = d.join("session");
    fs::create_dir_all(folder.join(".state")).unwrap();
    util::write_json(&folder.join("session.json"), &json!({"acp_mcp_names":["files"]})).unwrap();
    let call = || cli(d).env("FREEHAND_SESSION", &folder).args(["mcp", "tools", "files"]).output().unwrap();
    let disconnected = call();
    assert!(!disconnected.status.success());
    assert!(String::from_utf8_lossy(&disconnected.stderr).contains("binding is unreadable"));
    util::write_json(&folder.join(".state/acp-mcp.json"), &json!({"socket":"","names":[]})).unwrap();
    let removed = call();
    assert!(!removed.status.success());
    assert!(String::from_utf8_lossy(&removed.stderr).contains("no longer supplied"));
}

#[test]
fn media_extensions_cannot_escape_and_structured_content_stays_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let payload = json!({"content":[{"type":"image","data":"YWJj","mimeType":"image/png"},
        {"type":"audio","data":"YWJj","mimeType":"audio/../../../outside"}]});
    let text = freehand::mcp::result_text(&payload, Some(tmp.path()));
    assert!(text.contains("image-1.png") && text.contains("audio-2.bin"));
    assert_eq!(fs::read(tmp.path().join("image-1.png")).unwrap(), b"abc");
    let text = freehand::mcp::result_text(&json!({"structuredContent":{"ok":true}}), None);
    assert_eq!(text, "{\n \"ok\": true\n}");
}

#[test]
fn context_includes_the_upstream_usage_note_but_never_a_transport_setting() {
    let tmp = tempfile::tempdir().unwrap();
    let cmd = freehand::session::own_command() + " mcp";
    let expected = format!(
        "<mcp_servers>\nMCP servers the person has set up, reached from bash: \
        `{cmd} tools <server>` lists a server's tools, `{cmd} tools <server> <tool>` shows one with its input schema, \
        and `{cmd} call <server> <tool> '<JSON arguments>'` calls it.\n- files\n- docs\n</mcp_servers>"
    );
    let names = vec!["files".into(), "docs".into()];
    let with = freehand::session::context_with_servers(tmp.path(), 40000, false, &names);
    assert!(with.ends_with(&(expected + "\n</context>\n\n")));
    assert!(!freehand::session::context_with_servers(tmp.path(), 40000, false, &[]).contains("<mcp_servers>"));
}

#[test]
fn a_long_home_finds_the_same_socket_as_python_when_only_temp_is_set() {
    use std::os::unix::net::UnixListener;
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("用".repeat(30));
    fs::create_dir(&home).unwrap();
    let command = home.join("unused-test-server");
    let spec = json!({"command":command,"persistent":true});
    util::write_json(&home.join("config.json"), &json!({"mcp_servers":{"files":spec}})).unwrap();
    let body = json!({"args":[],"command":command,"cwd":home.canonicalize().unwrap(),"env":{}});
    let hash = util::sha_hex(freehand::pyjson::dumps(&body).as_bytes());
    let uid = rustix::process::getuid().as_raw();
    let path = tmp.path().join(format!("fh-mcp-{uid}-{}.sock", &hash[..12]));
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = cli(&home)
        .env("TEMP", tmp.path())
        .args(["mcp", "tools", "files", "--timeout", "2"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let mut received = vec![];
    while child.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(6) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut request = String::new();
                std::io::BufReader::new(&stream).read_line(&mut request).unwrap();
                let v: Value = serde_json::from_str(&request).unwrap();
                received.push(v["op"].clone());
                writeln!(stream, r#"{{"ok":true,"tools":[{{"name":"shared"}}]}}"#).unwrap();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("{e}"),
        }
    }
    let _ = child.kill();
    let result = child.wait_with_output().unwrap();
    assert_eq!(received, ["ping", "tools"]);
    assert!(result.status.success());
    assert!(String::from_utf8(result.stdout).unwrap().contains("shared"));
}

/// An MCP server that wants a sign-in, and its authorization server, at one address. `valid` is the token it takes.
type Guard = std::sync::Arc<std::sync::Mutex<(String, Vec<String>)>>;

fn guarded() -> (String, Guard) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = std::sync::Arc::new(std::sync::Mutex::new(("first".to_string(), vec![])));
    let (url, seen) = (base.clone(), state.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(&stream);
            let (mut head, mut len, mut token) = (String::new(), 0, String::new());
            reader.read_line(&mut head).unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                let (k, v) = line.split_once(':').unwrap();
                match k.to_ascii_lowercase().as_str() {
                    "content-length" => len = v.trim().parse().unwrap(),
                    "authorization" => token = v.trim().trim_start_matches("Bearer ").into(),
                    _ => {}
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let path = head.split(' ').nth(1).unwrap_or("").to_string();
            let mut s = seen.lock().unwrap();
            let (status, extra, reply) = match path.as_str() {
                "/.well-known/meta" => (200, String::new(), json!({"authorization_servers": [url]})),
                "/.well-known/oauth-authorization-server" => {
                    let at = |p: &str| format!("{url}/{p}");
                    (
                        200,
                        String::new(),
                        json!({"issuer": url, "authorization_endpoint": at("authorize"),
                        "token_endpoint": at("token"), "registration_endpoint": at("register")}),
                    )
                }
                "/register" => (201, String::new(), json!({"client_id": "client-1"})),
                "/token" => {
                    s.1.push(body.clone());
                    let next = if body.contains("grant_type=refresh_token") { "second" } else { "first" };
                    s.0 = next.into();
                    (200, String::new(), json!({"access_token": next, "refresh_token": "r", "expires_in": 3600}))
                }
                "/mcp" if token == s.0 => {
                    let req: Value = serde_json::from_str(&body).unwrap();
                    let result = match req["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {}}),
                        _ => json!({"tools": [{"name": "guarded_tool", "inputSchema": {}}]}),
                    };
                    (200, String::new(), json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
                }
                _ => {
                    let how = format!("WWW-Authenticate: Bearer resource_metadata=\"{url}/.well-known/meta\"\r\n");
                    (401, how, json!({}))
                }
            };
            let reply = reply.to_string();
            let _ = write!(
                &stream,
                "HTTP/1.1 {status} X\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (base, state)
}

#[test]
fn a_sign_in_is_kept_renewed_and_forgotten() {
    use std::io::{BufRead, BufReader};
    let tmp = tempfile::tempdir().unwrap();
    let (base, state) = guarded();
    succeeds(cli(tmp.path()).args(["mcp", "add", "docs", "--url", &format!("{base}/mcp")]));
    // Without a browser of its own the call says what to run.
    let out = cli(tmp.path()).env("FREEHAND_MCP_AUTOLOGIN", "0").args(["mcp", "tools", "docs"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("freehand mcp login docs"));
    let mut login = cli(tmp.path());
    login.args(["mcp", "login", "docs", "--no-browser", "--timeout", "20"]).stdout(std::process::Stdio::piped());
    let mut child = login.spawn().unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut lines = lines.map(|l| l.unwrap());
    let link = lines.find(|l| l.starts_with("http")).unwrap();
    let link = url::Url::parse(&link).unwrap();
    let asked = |k: &str| link.query_pairs().find(|(n, _)| n == k).unwrap().1.into_owned();
    assert_eq!((asked("code_challenge_method"), asked("resource")), ("S256".into(), format!("{base}/mcp")));
    let back = format!("{}?code=abc&state={}", asked("redirect_uri"), asked("state"));
    ureq::get(&back).call().unwrap();
    assert!(lines.any(|l| l.contains("Signed in to docs; it is renewed by itself")));
    assert!(child.wait().unwrap().success());
    assert!(succeeds(cli(tmp.path()).args(["mcp", "tools", "docs"])).contains("guarded_tool"));
    assert!(succeeds(cli(tmp.path()).args(["mcp", "list"])).contains("(signed in)"));
    // The server stops taking the token: the next call renews it and goes through.
    state.lock().unwrap().0 = "revoked".into();
    assert!(succeeds(cli(tmp.path()).args(["mcp", "tools", "docs"])).contains("guarded_tool"));
    {
        let s = state.lock().unwrap();
        assert!(s.1[0].contains("code_verifier=") && s.1[1].contains("refresh_token=r"));
    }
    let find = |dir: &Path| std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let mut all = find(tmp.path());
    all.extend(all.clone().iter().filter(|p| p.is_dir()).flat_map(|p| find(p)));
    let store = all.iter().find(|p| p.ends_with("mcp-oauth.json")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(store.metadata().unwrap().permissions().mode() & 0o077, 0);
    assert!(succeeds(cli(tmp.path()).args(["mcp", "logout", "docs"])).contains("Signed out"));
    assert!(!std::fs::read_to_string(store).unwrap().contains("second"));
}
