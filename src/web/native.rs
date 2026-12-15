//! The native window is another client of the detached workbench. Closing the event stream is not an interrupt.
use super::daemon;
use crate::{mcp, pyjson, session, util::s};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct DesktopSession {
    agent: ureq::Agent,
    base: String,
    token: String,
}

const UNAVAILABLE: &str = "Could not reach the local background service.";

impl DesktopSession {
    pub fn connect(dir: &Path, launch: bool) -> Result<Self, String> {
        let id = dir.file_name().and_then(|v| v.to_str()).filter(|v| mcp::valid_name(v));
        let id = id.filter(|id| dir == session::sessions_dir().join(id)).ok_or("Not a local session.")?;
        if launch {
            daemon::ensure().map_err(|e| e.to_string())?;
        }
        // Only the validated loopback address from web.json. Never forward the bearer through a proxy or redirect.
        let state = daemon::state().ok_or(UNAVAILABLE)?;
        let (url, _) = s(&state, "url").split_once("/?").ok_or(UNAVAILABLE)?;
        let agent = ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .timeout_connect(Duration::from_secs(2))
            .timeout_read(Duration::from_secs(35)) // two missed event-stream heartbeats
            .tls_config(crate::runtime::http::plain_tls_config())
            .build();
        Ok(Self { agent, base: format!("{url}/api/sessions/{id}"), token: s(&state, "token").into() })
    }

    fn request(&self, method: &str, action: &str) -> ureq::Request {
        self.agent
            .request(method, &format!("{}/{action}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
    }

    pub fn running(&self) -> bool {
        self.request("GET", "running")
            .set("Connection", "keep-alive")
            .timeout(Duration::from_secs(1))
            .call()
            .ok()
            .and_then(|r| serde_json::from_reader::<_, Value>(r.into_reader()).ok())
            .is_some_and(|v| v["running"] == true)
    }

    pub fn post(&self, action: &str, data: Value) -> Result<Value, String> {
        let req = self
            .request("POST", action)
            .set("Connection", "keep-alive")
            .timeout(Duration::from_secs(10))
            .set("Content-Type", "application/json");
        let response = match req.send_string(&pyjson::to_string(&data, pyjson::UNICODE)) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(_) => return Err(UNAVAILABLE.into()),
        };
        let ok = response.status() == 200;
        let body: Value = serde_json::from_reader(response.into_reader()).map_err(|_| UNAVAILABLE)?;
        if !ok {
            return Err(body["error"].as_str().unwrap_or(UNAVAILABLE).to_owned());
        }
        Ok(body)
    }

    /// Replay events from the instant the service accepted the message. On reopen the journal supplies history.
    pub fn watch(&self, after: Option<u64>, notify: crate::chat::Notify) -> Receiver<Value> {
        let mut req = self.request("GET", "events");
        if let Some(seq) = after {
            req = req.query("after", &seq.to_string());
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(response) = req.call() {
                for line in BufReader::new(response.into_reader()).lines().map_while(Result::ok) {
                    let Some(raw) = line.strip_prefix("data: ") else { continue };
                    let Ok(event) = serde_json::from_str::<Value>(raw) else { break };
                    let done = event["type"] == "idle"
                        || (event["type"] == "hello" && event["resumed"] != true && event["state"]["busy"] != true);
                    if tx.send(event).is_err() || done {
                        break;
                    }
                    notify();
                }
            }
            drop(tx);
            notify();
        });
        rx
    }
}
