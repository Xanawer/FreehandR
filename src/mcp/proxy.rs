//! A persistent stdio endpoint serves one request at a time. The socket name matches the Python CLI so that
//! both binaries can share one running instance. Server credentials are never written to the socket directory.
use super::{expired, fields, timeout, Cancel, Client, Result, LIMIT, TIMEOUT};
use crate::runtime::auth;
use crate::util::{s, truthy};
use crate::{pyjson, util};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn server_folder(spec: &Value) -> Result<PathBuf> {
    let here = std::env::current_dir().map_err(io)?;
    if let Some(cwd) = spec["cwd"].as_str().filter(|s| !s.is_empty()) {
        return here.join(cwd).canonicalize().map_err(io);
    }
    Ok(crate::session::git_root(&here).unwrap_or(here))
}

fn socket_path(name: &str, spec: &Value, folder: &Path) -> Result<PathBuf> {
    let args = spec.get("args").filter(|a| truthy(Some(a))).cloned().unwrap_or(json!([]));
    let body = json!({"args":args,"command":spec["command"],"cwd":folder,"env":fields(spec,"env")});
    let signature = &util::sha_hex(pyjson::dumps(&body).as_bytes())[..12];
    let root = auth::home().join("mcp");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root).map_err(io)?;
    let short: String =
        name.chars().take(20).map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '_' }).collect();
    let path = root.join(format!("{short}-{signature}.sock"));
    if path.as_os_str().len() <= 96 {
        return Ok(path);
    }
    let uid = rustix::process::getuid().as_raw();
    let file = format!("fh-mcp-{uid}-{signature}.sock");
    // Match tempfile.gettempdir(). With TMPDIR unset, macOS's std::env::temp_dir() picks a
    // per-user directory while Python uses /tmp. Both clients have to reach the very same socket.
    let dirs = ["TMPDIR", "TEMP", "TMP"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .chain(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from));
    for dir in dirs {
        let Ok(dir) = std::path::absolute(dir) else { continue };
        let socket = dir.join(&file);
        if socket.as_os_str().len() < 103 && tempfile::tempfile_in(dir).is_ok() {
            return Ok(socket);
        }
    }
    Err("No usable temporary directory for the persistent MCP socket.".into())
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn ident(path: &Path) -> Option<(u64, u64)> {
    let m = path.symlink_metadata().ok()?;
    (m.file_type().is_socket() && m.uid() == rustix::process::getuid().as_raw()).then_some((m.dev(), m.ino()))
}

struct Bound(PathBuf, Option<(u64, u64)>);
impl Drop for Bound {
    fn drop(&mut self) {
        if self.1.is_some() && ident(&self.0) == self.1 {
            let _ = fs::remove_file(&self.0);
        }
    }
}

pub(crate) fn exchange(path: &Path, payload: &Value, t: Duration) -> Result<Value> {
    if ident(path).is_none() {
        return Err("the persistent MCP proxy could not be reached".into());
    }
    let mut stream =
        UnixStream::connect(path).map_err(|e| format!("the persistent MCP proxy could not be reached ({e})"))?;
    let err = |e: std::io::Error| {
        if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) {
            expired(t)
        } else {
            format!("the persistent MCP proxy could not be reached ({e})")
        }
    };
    stream.set_write_timeout(Some(t)).map_err(err)?;
    stream.set_read_timeout(Some(t)).map_err(err)?;
    writeln!(stream, "{}", pyjson::to_string(payload, pyjson::UNICODE)).map_err(err)?;
    stream.shutdown(Shutdown::Write).map_err(err)?;
    let mut buf = vec![];
    stream.take(LIMIT as u64 + 1).read_to_end(&mut buf).map_err(err)?;
    if buf.is_empty() {
        return Err("the persistent MCP proxy closed without answering".into());
    }
    let msg = serde_json::from_slice::<Value>(&buf)
        .ok()
        .filter(Value::is_object)
        .ok_or("the persistent MCP proxy returned an invalid reply")?;
    if let Some(reason) = msg["error"].as_str().filter(|v| !v.is_empty()) {
        return Err(reason.to_owned());
    }
    Ok(msg)
}

pub(super) struct Proxy {
    path: PathBuf,
    session: Option<String>,
}

impl Proxy {
    pub fn new(name: &str, spec: &Value, t: Duration, cancel: &Cancel) -> Result<Self> {
        if let Some(path) = spec["_acp_socket"].as_str() {
            if spec["_acp_removed"] == true {
                return Err("This MCP server is no longer supplied by the ACP client.".into());
            }
            return Ok(Self { path: path.into(), session: Some(name.into()) });
        }
        let path = socket_path(name, spec, &server_folder(spec)?)?;
        let proxy = Self { path, session: None };
        let path = &proxy.path;
        let ping = || exchange(path, &json!({"op":"ping"}), Duration::from_secs(2).min(t));
        if let Some(id) = ident(path) {
            if ping().is_ok() {
                return Ok(proxy);
            }
            // A slow live server is owned by its running process. Remove only a refused, stale socket.
            if let Err(e) = UnixStream::connect(path) {
                if e.kind() == std::io::ErrorKind::ConnectionRefused {
                    drop(Bound(path.clone(), Some(id)));
                }
            }
        } else if path.symlink_metadata().is_ok() {
            return Err("the MCP socket path is already in use".into());
        }
        let mut cmd = Command::new(std::env::current_exe().map_err(io)?);
        cmd.args(["mcp", "_daemon", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        crate::platform::new_session(&mut cmd);
        let mut daemon = cmd.spawn().map_err(io)?;
        let end = Instant::now() + t.min(Duration::from_secs(15));
        let mut wait = Duration::from_millis(2);
        while Instant::now() < end && !cancel.load(Ordering::Relaxed) {
            if ident(path).is_some() && ping().is_ok() {
                std::thread::spawn(move || {
                    let _ = daemon.wait();
                });
                return Ok(proxy);
            }
            if daemon.try_wait().map_err(io)?.is_some() && ident(path).is_none() {
                break;
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(40));
        }
        let _ = daemon.kill();
        let _ = daemon.wait();
        Err("the persistent server did not start in time".into())
    }

    pub fn request(&self, op: &str, params: Value, t: Duration) -> Result<Value> {
        let mut body = json!({"op":op,"timeout":t.as_secs_f64()});
        if op == "call" {
            body["tool"] = params["name"].clone();
            body["arguments"] = params["arguments"].clone();
        }
        if let Some(session) = &self.session {
            body.as_object_mut().unwrap().remove("op");
            body["name"] = json!(session);
            body["method"] = json!(op);
            return exchange(&self.path, &body, t.saturating_add(Duration::from_secs(2)))
                .ok()
                .and_then(|m| m.get("result").cloned())
                .ok_or_else(|| "Session MCP request failed or disconnected; reconnect the ACP client.".into());
        }
        let response = exchange(&self.path, &body, t)?;
        Ok(response[if op == "tools" { "tools" } else { "result" }].clone())
    }
}

fn dispatch(client: &mut Client, request: &Value) -> Result<Value> {
    client.timeout = timeout(request["timeout"].as_f64().unwrap_or(TIMEOUT))?;
    match s(request, "op") {
        "ping" | "stop" => Ok(json!({"ok":true})),
        "tools" => Ok(json!({"tools":client.tools()?})),
        "call" => Ok(json!({"result":client.call(s(request,"tool"),request["arguments"].clone())?})),
        op => Err(format!("unknown op '{op}'")),
    }
}

pub(super) fn serve(name: &str, spec: &Value, idle: Duration) -> Result<()> {
    let folder = server_folder(spec)?;
    let path = socket_path(name, spec, &folder)?;
    let mut resolved = spec.clone();
    // Resolve a relative cwd just once, against the calling project.
    resolved["cwd"] = json!(folder);
    // Only this dedicated, still single-threaded process changes the mask.
    let mask = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
    let result = UnixListener::bind(&path);
    rustix::process::umask(mask);
    let server = result.map_err(io)?;
    let bound = Bound(path.clone(), ident(&path));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(io)?;
    server.set_nonblocking(true).map_err(io)?;
    let mut client = Client::direct(name, &resolved, timeout(TIMEOUT)?, Cancel::default(), true)?;
    let mut last = Instant::now();
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd;
    while last.elapsed() < idle && client.transport.alive() {
        let (mut sock, _) = match server.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let rem = idle.saturating_sub(last.elapsed()).min(Duration::from_millis(500));
                let ms = rem.as_millis().clamp(1, u16::MAX as u128) as u16;
                let _ = poll(&mut [PollFd::new(server.as_fd(), PollFlags::POLLIN)], PollTimeout::from(ms));
                continue;
            }
            Err(e) => return Err(io(e)),
        };
        sock.set_nonblocking(false).map_err(io)?;
        sock.set_read_timeout(Some(Duration::from_secs(10))).map_err(io)?;
        sock.set_write_timeout(Some(Duration::from_secs(10))).map_err(io)?;
        let mut buf = vec![];
        if BufReader::new((&sock).take(LIMIT as u64)).read_until(b'\n', &mut buf).is_err() {
            continue;
        }
        let Ok(req) = serde_json::from_slice::<Value>(&buf) else { continue };
        let reply = dispatch(&mut client, &req).unwrap_or_else(|e| json!({"error":e}));
        let stop = req["op"] == "stop" || !client.transport.alive();
        if stop {
            drop(bound);
            let _ = writeln!(sock, "{}", pyjson::dumps(&reply));
            break;
        }
        let _ = writeln!(sock, "{}", pyjson::dumps(&reply));
        last = Instant::now();
    }
    Ok(())
}
