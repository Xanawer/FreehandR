//! The editor's environment and headers stay in memory. Bash sees a session-local Unix socket and names.
//! Each server lives in a worker process group so cancellation can also stop a blocked HTTP exchange.
use super::MAX_BYTES;
use crate::util::{self, s, FileLock, Obj};
use crate::{mcp, pyjson, session};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::{
    fs::PermissionsExt,
    net::{UnixListener, UnixStream},
    process::CommandExt,
};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub(super) fn validate(raw: &Value, cwd: &Path) -> Option<Obj> {
    let items = raw.as_array().filter(|items| items.len() <= 64)?;
    let known = mcp::servers(&session::load_settings());
    let mut specs = Obj::new();
    for item in items {
        let name = s(item, "name");
        if !mcp::valid_name(name) || name.len() > 128 || specs.contains_key(name) || known.contains_key(name) {
            return None;
        }
        let kind = match item.get("type") {
            Some(k) => k.as_str()?,
            None => "stdio",
        };
        let pairs = item[if kind == "http" { "headers" } else { "env" }].as_array()?;
        let mut values = Obj::new();
        for pair in pairs {
            let k = s(pair, "name");
            let v = pair["value"].as_str()?;
            if k.is_empty() || k.contains('\0') || v.contains('\0') || values.contains_key(k) {
                return None;
            }
            if kind == "http" {
                if !k.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&c))
                    || v.contains(['\r', '\n'])
                {
                    return None;
                }
            } else if k.contains('=') {
                return None;
            }
            values.insert(k.to_string(), json!(v));
        }
        let spec = match kind {
            "stdio" => {
                let command = s(item, "command");
                let args = item["args"].as_array()?;
                if command.is_empty()
                    || command.contains('\0')
                    || args.iter().any(|a| a.as_str().is_none_or(|s| s.contains('\0')))
                {
                    return None;
                }
                json!({"command":command,"args":args,"env":values,"cwd":cwd,"_literal":true})
            }
            "http" => {
                let url = url::Url::parse(s(item, "url")).ok()?;
                if !matches!(url.scheme(), "http" | "https")
                    || !url.has_host()
                    || url.fragment().is_some()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.port() == Some(0)
                {
                    return None;
                }
                json!({"url":item["url"],"headers":values,"_literal":true})
            }
            _ => return None,
        };
        specs.insert(name.to_string(), spec);
    }
    Some(specs)
}

fn read(reader: &mut impl BufRead) -> Option<Value> {
    let mut raw = vec![];
    let n = reader.take((MAX_BYTES + 1) as u64).read_until(b'\n', &mut raw).ok()?;
    if n == 0 || n > MAX_BYTES || raw.last() != Some(&b'\n') {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

fn failure() -> Value {
    json!({"error":"Session MCP request failed."})
}

fn serve_worker() -> Option<()> {
    let mut reader = io::stdin().lock();
    let hello = read(&mut reader)?;
    let mut client = mcp::Client::direct("", &hello["spec"], Duration::from_secs(120), Arc::default(), false).ok()?;
    while let Some(msg) = read(&mut reader) {
        let reply = match s(&msg, "method") {
            "tools" => client.tools().map(Value::Array),
            "call" if msg["arguments"].is_object() => client.call(msg["tool"].as_str()?, msg["arguments"].clone()),
            _ => return None,
        }
        .map(|v| json!({"result":v}))
        .unwrap_or_else(|_| failure());
        writeln!(io::stdout(), "{}", pyjson::dumps(&reply)).ok()?;
    }
    Some(())
}
pub(crate) fn worker() -> i32 {
    i32::from(serve_worker().is_none())
}

struct Worker {
    child: Child,
    channel: UnixStream,
}
impl Worker {
    fn new() -> io::Result<Self> {
        let (channel, pipe) = UnixStream::pair()?;
        let child = Command::new(std::env::current_exe()?)
            .arg("__acp_mcp__")
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(pipe.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(pipe)))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { child, channel })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // We created the group and have not reaped its leader. Its PID cannot have been reused.
        crate::platform::signal_group(&self.child, rustix::process::Signal::KILL);
        let _ = self.child.wait();
    }
}

struct Slot {
    spec: Value,
    operation: Mutex<()>,
    worker: Mutex<Option<Worker>>,
}

impl Slot {
    fn request(&self, req: &Value, allowed: impl Fn() -> bool) -> Option<Value> {
        // A queued operation could run after the CLI that sent it has already timed out.
        let _exclusive = self.operation.try_lock().ok()?;
        let (mut channel, init) = {
            let mut guard = self.worker.lock().ok()?;
            if !allowed() {
                return None;
            }
            let init = guard.is_none();
            if init {
                *guard = Some(Worker::new().ok()?);
            }
            (guard.as_ref()?.channel.try_clone().ok()?, init)
        };
        let t = Duration::from_secs_f64(req["timeout"].as_f64().unwrap_or(120.).clamp(0.1, 120.));
        let result = (|| {
            channel.set_write_timeout(Some(t)).ok()?;
            channel.set_read_timeout(Some(t)).ok()?;
            if init {
                let hello = json!({"name":req["name"],"spec":self.spec});
                writeln!(channel, "{}", pyjson::dumps(&hello)).ok()?;
            }
            writeln!(channel, "{}", pyjson::dumps(req)).ok()?;
            let reply = read(&mut BufReader::new(channel))?;
            (allowed() && reply.get("result").is_some()).then_some(reply)
        })();
        if result.is_none() {
            self.worker.lock().ok()?.take();
        }
        result
    }

    fn stop(&self, closing: bool) {
        let mut worker = self.worker.lock().unwrap();
        if closing || self.operation.try_lock().is_err() {
            worker.take();
        }
    }
}

struct State {
    closed: AtomicBool,
    epoch: AtomicUsize,
    slots: HashMap<String, Slot>,
    clients: AtomicUsize,
}

impl State {
    fn stop(&self, closing: bool) {
        if closing {
            self.closed.store(true, Ordering::Release);
        }
        self.epoch.fetch_add(1, Ordering::AcqRel);
        for slot in self.slots.values() {
            slot.stop(closing)
        }
    }

    fn handle(&self, mut stream: UnixStream, epoch: usize) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let reply = read(&mut BufReader::new(&stream))
            .and_then(|r| {
                let slot = self.slots.get(r["name"].as_str()?)?;
                slot.request(&r, || !self.closed.load(Ordering::Acquire) && self.epoch.load(Ordering::Acquire) == epoch)
            })
            .unwrap_or_else(failure);
        let _ = writeln!(stream, "{}", pyjson::dumps(&reply));
        self.clients.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct Broker {
    state: Arc<State>,
    handle: Option<JoinHandle<()>>,
    wake: UnixStream,
    _root: tempfile::TempDir,
    _lease: FileLock,
}

impl Broker {
    pub(super) fn bind(dir: &Path, specs: Obj) -> io::Result<Self> {
        let store = dir.join(".state");
        fs::create_dir_all(&store)?;
        let lease = FileLock::try_exclusive(&store.join("acp.lock"))?.ok_or(io::ErrorKind::WouldBlock)?;
        let binding = mcp::binding(dir, true).map_err(io::Error::other)?.unwrap_or_default();
        let mut names = BTreeSet::new();
        for key in ["names", "removed"] {
            names.extend(binding[key].as_array().into_iter().flatten().filter_map(Value::as_str));
        }
        let removed = names.iter().copied().filter(|n| !specs.contains_key(*n)).collect::<Vec<_>>();
        names.extend(specs.keys().map(String::as_str));
        let root = tempfile::Builder::new().prefix("freehand-acp-").tempdir_in("/tmp")?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let socket = root.path().join("mcp.sock");
        let listener = UnixListener::bind(&socket)?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        let mut info = util::read_json_or(&dir.join("session.json"), json!({}))?;
        info["acp_mcp_names"] = json!(names);
        util::write_json_ascii(&dir.join("session.json"), &info)?;
        let marker = json!({"socket":socket,"names":specs.keys().collect::<Vec<_>>(),"removed":removed});
        util::write_json_ascii(&dir.join(mcp::MARKER), &marker)?;
        let slots = specs
            .into_iter()
            .map(|(name, spec)| (name, Slot { spec, operation: Mutex::new(()), worker: Mutex::new(None) }))
            .collect();
        let state = Arc::new(State { slots, closed: false.into(), epoch: 0.into(), clients: 0.into() });
        let shared = state.clone();
        // The session may be removed while an editor still holds it. Waking accept must work even then.
        let (wake, stop) = UnixStream::pair()?;
        listener.set_nonblocking(true)?;
        let handle = thread::Builder::new().name("acp-mcp".into()).spawn(move || {
            use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
            let mut fds = [listener.as_fd(), stop.as_fd()].map(|fd| PollFd::new(fd, PollFlags::POLLIN));
            loop {
                match poll(&mut fds, PollTimeout::NONE) {
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(_) => break,
                    Ok(_) => {}
                }
                if fds[1].any() != Some(false) || shared.closed.load(Ordering::Acquire) {
                    break;
                }
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(_) => break,
                };
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if shared.clients.load(Ordering::Acquire) >= 32 {
                    continue;
                }
                shared.clients.fetch_add(1, Ordering::AcqRel);
                let holder = shared.clone();
                let epoch = holder.epoch.load(Ordering::Acquire);
                if thread::Builder::new().spawn(move || holder.handle(stream, epoch)).is_err() {
                    shared.clients.fetch_sub(1, Ordering::AcqRel);
                }
            }
        })?;
        Ok(Self { state, handle: Some(handle), wake, _root: root, _lease: lease })
    }

    pub(super) fn cancel(&self) {
        self.state.stop(false)
    }
}
impl Drop for Broker {
    fn drop(&mut self) {
        self.state.stop(true);
        let _ = self.wake.shutdown(std::net::Shutdown::Both);
        if let Some(thread) = self.handle.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_bad_bindings_even_when_no_prompt_has_started() {
        for url in ["file:///a", "https://user@localhost", "http://x:0/", "http://x/#fragment", "https://a:99999"] {
            assert!(validate(&json!([{"name":"x","url":url,"type":"http","headers":[]}]), Path::new("/")).is_none());
        }
        let good = json!({"name":"test.valid","url":"http://localhost","type":"http","headers":[]});
        assert!(validate(&json!([good]), Path::new("/")).is_some());
        assert!(validate(&json!([good, good]), Path::new("/")).is_none());
        let bad = json!({"name":"test.valid","url":"http://localhost","type":"http","headers":[
            {"name":"test","value":"x\nother:value"}]});
        assert!(validate(&json!([bad]), Path::new("/")).is_none());
    }
}
