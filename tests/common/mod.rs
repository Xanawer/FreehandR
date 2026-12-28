//! A fake model server on 127.0.0.1 for the offline tests: it records each request and answers with scripted
//! replies (server-sent event streams or error statuses). No real API is called.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const KEY_ENV: &str = "FH_TEST_KEY";
pub const KEY: &str = "test-key-not-a-secret";

mod home;

pub fn isolated(configure: impl FnOnce(&mut std::process::Command)) -> Option<PathBuf> {
    home::isolated(|cmd| {
        cmd.env(KEY_ENV, KEY);
        configure(cmd);
    })
}

/// Only the child continues into the body of the test.
#[allow(unused_macros)]
macro_rules! test_home {
    () => {
        match $crate::common::isolated(|_| {}) {
            Some(home) => home,
            None => return,
        }
    };
}
#[allow(unused_imports)]
pub(crate) use test_home;

#[derive(Debug, Clone)]
pub struct Req {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Req {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub enum Reply {
    Sse(String),
    Status(u16, String),
    /// The test writes the whole answer itself, status line and headers included.
    Raw(Box<dyn FnOnce(&mut TcpStream) + Send>),
}

pub struct Fake {
    pub base: String,
    pub requests: Arc<Mutex<Vec<Req>>>,
}

/// Serve the scripted replies, one per request, in order.
pub fn serve(replies: Vec<Reply>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(vec![]));
    let seen = requests.clone();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
            let mut headers = vec![];
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            let len: usize = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.parse().unwrap())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            let form = headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("content-type") && value.starts_with("application/x-www-form-urlencoded")
            });
            let body = if form {
                Value::from_iter(url::form_urlencoded::parse(&body).into_owned())
            } else {
                serde_json::from_slice(&body).unwrap_or(Value::Null)
            };
            seen.lock().unwrap().push(Req { path, headers, body });
            let out = match replies.next() {
                Some(Reply::Raw(answer)) => {
                    answer(&mut stream);
                    continue;
                }
                Some(Reply::Sse(text)) => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: \
                    close\r\n\r\n{text}"
                ),
                Some(Reply::Status(code, text)) => format!(
                    "HTTP/1.1 {code} Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: \
                        close\r\n\r\n{text}",
                    text.len()
                ),
                None => "HTTP/1.1 500 Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_string(),
            };
            let _ = stream.write_all(out.as_bytes());
            let _ = stream.flush();
        }
    });
    Fake { base, requests }
}

pub fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

pub fn usage() -> Value {
    json!({"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 200}, "output_tokens": 50,
           "output_tokens_details": {"reasoning_tokens": 10}})
}

/// The model asks the person.
#[allow(dead_code)]
pub fn responses_ask(id: &str, args: Value) -> Reply {
    let item = json!({"type": "function_call", "id": id, "call_id": id, "name": "request_user_input",
        "arguments": args.to_string()});
    Reply::Sse(sse(&[
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"status": "completed", "usage": usage()}}),
    ]))
}

pub fn responses_call(call_id: &str, command: &str) -> Reply {
    let args = json!({"command": command, "description": "Run a test command"}).to_string();
    Reply::Sse(sse(&[
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": {"type": "function_call", "id": "fc_1", "call_id": call_id, "name": "bash", "arguments": args}}),
        json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6.1-sol",
            "usage": usage()}}),
    ]))
}

pub fn responses_text(text: &str) -> Reply {
    Reply::Sse(sse(&[
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text",
                   "text": text}]}}),
        json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6.1-sol",
            "usage": usage()}}),
    ]))
}

pub fn proxy_catalog() -> Reply {
    let rows = json!({"data":[{"id":"team/claude-opus-5-5"},{"id":"gpt-image-2"},{"id":"gpt-6.2-sol"},
        {"id":"gemini-4-neon"},{"id":"gpt-6.2-sol"},{"id":"bad\nid"},{"id":""},{}]});
    Reply::Status(200, rows.to_string())
}

pub fn local_proxy(cmd: &mut std::process::Command, home: &Path, fake: &Fake) -> PathBuf {
    cmd.env("FREEHAND_CLIPROXY_PORT", fake.base.rsplit_once(':').unwrap().1);
    let dir = home.join(".config/cliproxyapi");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("client-key");
    std::fs::write(&path, format!("{KEY}\n")).unwrap();
    path
}
