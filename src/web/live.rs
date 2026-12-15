//! One controller per open session. Only the worker owns the agent during a turn. The state lock covers
//! its queue, display and replay sequence, and is always released before model calls or network writes.
mod context;
#[cfg(feature = "gui")]
pub(crate) use context::saved_context;
mod queue;
mod recovery;
mod settings;
mod suggestions;
use super::{sidebar, Error, Result};
use crate::background::suggestion::{journal_size, turn_id};
use crate::control::Session;
use crate::runtime::agent::Shared;
use crate::{
    models, pyjson, render, session,
    snapshots::Snapshots,
    util::{self, s, FileLock, Obj},
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(super) struct Conversation {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub snaps: Snapshots,
    shared: Arc<Shared>,
    inner: Mutex<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
    changed: Condvar,
    watchers: AtomicUsize,
    closed: AtomicBool,
}

struct Inner {
    session: Option<Session>,
    journal_size: u64,
    elsewhere: bool,
    cfg: Obj,
    meta: Obj,
    items: usize,
    since: f64,
    first: String,
    stopping: bool,
    retry: Value,
    transport: Value,
    doing: Value,
    shell: Option<Arc<AtomicBool>>,
    queue: Vec<queue::FollowUp>,
    pending: Obj,
    suggestion: Value,
    prediction: Option<Arc<Shared>>,
    seq: u64,
    events: VecDeque<Arc<String>>,
}

const EVENT_RING_CAP: usize = 2048;

fn format_sse_frame(seq: u64, event: &Value) -> Arc<String> {
    let body = pyjson::to_string(event, pyjson::UNICODE);
    let mut frame = String::with_capacity(body.len() + 32);
    use std::fmt::Write as _;
    let _ = write!(frame, "id: {seq}\ndata: {body}\n\n");
    Arc::new(frame)
}

impl Inner {
    fn refresh(&mut self, session: &Session) {
        self.cfg.clone_from(&session.agent.cfg);
        self.meta.clone_from(&session.agent.meta);
        self.items = session.agent.items.len();
        self.journal_size = journal_size(&session.agent.h);
        self.elsewhere = false;
    }
    fn remember(&mut self, mut e: Value) {
        match s(&e, "type") {
            "retry" => self.retry = e.clone(),
            "model_call" | "text" | "reasoning" | "tool_start" | "retry_end" | "turn_end" | "transport_fallback" => {
                self.retry = Value::Null
            }
            _ => {}
        }
        match s(&e, "type") {
            "transport_fallback" => self.transport = e.clone(),
            "model_call" | "turn_end" => self.transport = Value::Null,
            _ => {}
        }
        self.doing = doing(&e, &self.doing);
        self.seq += 1;
        e["seq"] = json!(self.seq);
        if self.events.len() == EVENT_RING_CAP {
            self.events.pop_front();
        }
        self.events.push_back(format_sse_frame(self.seq, &e));
    }
    fn replay(&self, after: u64) -> Option<Vec<Arc<String>>> {
        if after > self.seq || self.seq - after > self.events.len() as u64 {
            return None;
        }
        Some(self.events.iter().skip(self.events.len() - (self.seq - after) as usize).cloned().collect())
    }
}

pub(super) fn doing(e: &Value, was: &Value) -> Value {
    let mut next = match s(e, "type") {
        "model_call" | "reasoning" | "tool_end" | "retry_end" => json!({"kind":"thinking"}),
        "text" => json!({"kind":"writing"}),
        "tool_start" => {
            let args = &e["args"];
            let label = util::clip(&s(args, "description").split_whitespace().collect::<Vec<_>>().join(" "), 120);
            let mut result = if e["name"] == "bash" {
                let text = if label.is_empty() {
                    s(args, "command").lines().map(str::trim).find(|s| !s.is_empty()).unwrap_or("")
                } else {
                    &label
                };
                json!({"kind":"command","text":util::clip(text,160)})
            } else {
                json!({"kind":"tool","text":e["name"]})
            };
            if !label.is_empty() {
                result["label"] = json!(label);
            }
            result
        }
        "retry" => json!({"kind":"retrying"}),
        "compaction_start" => json!({"kind":"compacting"}),
        "turn_end" | "idle" | "interrupt" => return Value::Null,
        _ => return was.clone(),
    };
    if next["label"].is_null() && was["label"].is_string() {
        next["label"] = was["label"].clone()
    }
    next
}

pub(super) fn locked(dir: &Path) -> bool {
    FileLock::held(&dir.join(".state/session.lock"))
}

impl Conversation {
    pub fn open(dir: PathBuf, cwd: PathBuf) -> Result<Arc<Self>> {
        let session = Session::new(&dir, &cwd).map_err(Error::refused)?;
        let shared = session.agent.shared.clone();
        let snaps = session.snaps.clone();
        let suggestion = turn_id(&dir);
        let inner = Inner {
            cfg: session.agent.cfg.clone(),
            meta: session.agent.meta.clone(),
            items: session.agent.items.len(),
            journal_size: journal_size(&dir),
            elsewhere: locked(&dir),
            session: Some(session),
            since: 0.,
            first: String::new(),
            stopping: false,
            retry: Value::Null,
            transport: Value::Null,
            doing: Value::Null,
            shell: None,
            queue: vec![],
            pending: Obj::new(),
            suggestion,
            prediction: None,
            seq: 0,
            events: VecDeque::new(),
        };
        Ok(Arc::new(Self {
            dir,
            cwd,
            snaps,
            shared,
            inner: Mutex::new(inner),
            worker: Mutex::default(),
            changed: Condvar::new(),
            watchers: 0.into(),
            closed: false.into(),
        }))
    }
    pub fn config(&self) -> Obj {
        self.inner.lock().unwrap().cfg.clone()
    }
    pub fn trusted(&self) -> bool {
        self.inner.lock().unwrap().cfg.get("project_instructions") != Some(&Value::Bool(false))
    }
    pub fn workdir(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap()
            .cfg
            .get("workdir")
            .and_then(Value::as_str)
            .map(sidebar::expand)
            .unwrap_or_else(|| self.cwd.clone())
    }
    pub fn busy(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.session.is_none() || inner.shell.is_some()
    }
    pub fn busy_or_elsewhere(&self) -> bool {
        self.busy() || locked(&self.dir)
    }
    pub fn watched(&self) -> bool {
        self.watchers.load(Ordering::Acquire) > 0
    }
    pub fn activity(&self, row: &mut Value) {
        let v = self.inner.lock().unwrap();
        if v.session.is_none() {
            row["since"] = json!(v.since);
            row["doing"] = v.doing.clone();
        }
    }

    pub fn starting(&self) -> Option<(f64, String)> {
        let v = self.inner.lock().unwrap();
        v.session.is_none().then(|| (v.since, v.first.clone()))
    }
    fn state_of(&self, v: &Inner) -> Value {
        let (cfg, m) = (&v.cfg, &v.meta);
        let info = session::info(&self.dir);
        let title = info.as_ref().map(|i| i.title.as_str()).filter(|s| !s.is_empty()).unwrap_or(&v.first);
        let busy = v.session.is_none();
        let elsewhere = !busy && locked(&self.dir);
        let key = |k: &str| cfg.get(k).and_then(Value::as_str).unwrap_or_default();
        let count = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0);
        let mut account = render::plan_of(cfg, m);
        if (account.starts_with("Not signed in")
            || account.ends_with("no API key")
            || account.ends_with("--api-key-env names one"))
            && session::credentials_problem(cfg).is_none()
        {
            let base = key("api_base");
            account = format!("Using {}", if base.is_empty() { "the configured service" } else { base });
        }
        let account = account
            .replace("/login, or set", "sign in under Settings, or set")
            .replace("no key: freehand login anthropic", "no key: add one under Settings");
        let pending = v.pending.get("model").and_then(Value::as_str);
        let messages = v.queue.iter().map(|q| &q.entry).collect::<Vec<_>>();
        let queued = v.queue.iter().map(|q| &q.text).collect::<Vec<_>>();
        let flags = |k| info.as_ref().is_some_and(|i| sidebar::flag(i, k));
        let mut state = json!({"id":self.dir.file_name().unwrap_or_default().to_string_lossy(),"title":title,
            "cwd":self.cwd,"busy":busy,"project":info.as_ref().and_then(session::Info::project),"stopping":v.stopping,
            "retry":v.retry,"transport_notice":v.transport,"elsewhere":elsewhere,"pinned":flags("pinned"),
            "archived":flags("archived"),"model":cfg.get("model"),"reasoning_effort":cfg.get("reasoning_effort"),
            "efforts":session::model_efforts(cfg,pending),"compaction":cfg.get("compaction"),
            "progress_updates":cfg.get("progress_updates")==Some(&Value::Bool(true)),
            "next_question":cfg.get("next_question")==Some(&Value::Bool(true)),"suggestion_turn":v.suggestion,
            "provider":key("provider"),"models_scope":models::scope(cfg),
            "connection":cfg.get("connection_id").and_then(Value::as_str).unwrap_or("current"),
            "service":sidebar::service(cfg,m.get("auth").and_then(Value::as_str).unwrap_or("")),
            "account":account,"context_tokens":count("last_context_tokens"),"context_window":cfg.get("context_window"),
            "context_share":render::footer_of(cfg,m).level,"cost":render::cost_of(m,false),
            "model_calls":count("model_calls"),"since":busy.then_some(v.since),"steer":self.shared.steerable(cfg),
            "commands":count("bash_calls"),"items":v.items,"undo_off":self.snaps.disabled(),
            "queued":queued,"queued_messages":messages,"pending":v.pending});
        if elsewhere {
            state["since"] = json!(info.map(|i| i.asked))
        }
        state
    }
    /// Watch only while a tab is reading. A shared cursor prevents duplicate broadcasts to multiple
    /// tabs. Avoid probing the session lock on every tick, which can prevent another writer starting.
    fn follow(&self, v: &mut Inner) {
        if v.session.is_none() || self.closed.load(Ordering::Acquire) {
            return;
        }
        let size = journal_size(&self.dir);
        if size == v.journal_size && !v.elsewhere {
            return;
        }
        let was = v.elsewhere;
        let now = locked(&self.dir);
        if size == v.journal_size && was == now {
            return;
        }
        self.invalidate_suggestion(v, false);
        if !now {
            let mut session = v.session.take().unwrap();
            session.agent.sync();
            v.suggestion = turn_id(&self.dir);
            v.refresh(&session);
            v.session = Some(session);
        }
        v.journal_size = size;
        v.elsewhere = now;
        let history = crate::control::history(&self.dir);
        let state = self.state_of(v);
        self.emit(v, json!({"type":"external","history":history,"state":state,"done":was && !now}));
    }

    pub fn state(&self) -> Value {
        let mut v = self.inner.lock().unwrap();
        self.follow(&mut v);
        self.state_of(&v)
    }
    fn emit(&self, v: &mut Inner, event: Value) {
        v.remember(event);
        self.changed.notify_all();
    }
    pub fn signal(&self, event: Value) {
        self.emit(&mut self.inner.lock().unwrap(), event)
    }
    pub fn interrupt(&self) {
        let mut v = self.inner.lock().unwrap();
        if let Some(shell) = &v.shell {
            shell.store(true, Ordering::Release);
            return;
        }
        if v.session.is_none() && !v.stopping {
            v.stopping = true;
            self.emit(&mut v, json!({"type":"stopping"}));
            self.shared.cancel();
        }
    }
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        {
            let mut v = self.inner.lock().unwrap();
            self.cancel_prediction(&mut v);
            if let Some(session) = &v.session {
                session.titling.cancel();
            }
        }
        self.interrupt();
        self.shared.cancel();
        self.changed.notify_all();
    }
    pub fn join(&self) {
        if let Some(worker) = self.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
    }

    pub fn events(
        &self,
        mut out: &TcpStream,
        after: Option<u64>,
        closing: &AtomicBool,
        interval: Duration,
    ) -> io::Result<()> {
        struct Watching<'a>(&'a AtomicUsize);
        impl Drop for Watching<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.watchers.fetch_add(1, Ordering::AcqRel);
        let _watch = Watching(&self.watchers);
        let mut seq;
        let mut heartbeat = Instant::now();
        let mut pending = {
            let mut v = self.inner.lock().unwrap();
            self.follow(&mut v);
            let missed = after.and_then(|n| v.replay(n));
            seq = v.seq;
            let hello = json!({"type":"hello","state":self.state_of(&v),"resumed":missed.is_some(),"seq":seq});
            let mut pending = vec![format_sse_frame(seq, &hello)];
            pending.extend(missed.unwrap_or_default());
            pending
        };
        out.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
            Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        )?;
        let mut batch = String::new();
        while !closing.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire) {
            if pending.is_empty() && heartbeat.elapsed() >= interval {
                out.write_all(b": ping\n\n")?;
                heartbeat = Instant::now();
            }
            if pending.len() == 1 {
                out.write_all(pending[0].as_bytes())?;
            } else if !pending.is_empty() {
                batch.clear();
                let total: usize = pending.iter().map(|s| s.len()).sum();
                batch.reserve(total.saturating_sub(batch.capacity()));
                for frame in &pending {
                    batch.push_str(frame);
                }
                out.write_all(batch.as_bytes())?;
            }
            out.flush()?;
            let v = self.inner.lock().unwrap();
            let (mut v, timed) = self
                .changed
                .wait_timeout_while(v, Duration::from_millis(500), |v| {
                    seq == v.seq && !self.closed.load(Ordering::Acquire)
                })
                .unwrap();
            if timed.timed_out() {
                self.follow(&mut v);
            }
            // Reconnect from a fresh snapshot if the reader has fallen behind the entire ring buffer.
            let Some(events) = v.replay(seq) else { break };
            pending = events;
            seq = v.seq;
        }
        Ok(())
    }
}
