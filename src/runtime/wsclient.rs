//! Responses WebSocket mode. A steering acknowledgement alone does not deliver a message. Only
//! a continuation carries it, so a response ending in a tool call leaves the original queue intact.
mod connect;
use super::{
    agent::Shared,
    providers::{responses::Responses, CallError, Hooks, Provider},
};
use crate::{
    pyjson,
    util::{s, Obj},
};
use connect::{Failure, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{cell::RefCell, collections::VecDeque, sync::OnceLock, time::Duration};
use tokio::time::{timeout, Instant};
use tokio_tungstenite::tungstenite::Message;

pub(crate) fn enabled(cfg: &Obj) -> bool {
    let get = |key: &str| cfg.get(key).and_then(Value::as_str).unwrap_or_default();
    if cfg.get("provider").is_some_and(|p| p != super::providers::RESPONSES) {
        return false;
    }
    if let Some(v) = cfg.get("mid_turn_steering") {
        if v == false || v == "off" {
            return false;
        }
        if v == true || v == "on" {
            return true;
        }
    }
    let model = get("model").rsplit('/').next().unwrap_or_default().to_lowercase();
    static MODELS: OnceLock<regex::Regex> = OnceLock::new();
    url::Url::parse(get("api_base")).is_ok_and(|u| u.host_str() == Some("api.openai.com"))
        && MODELS.get_or_init(|| regex::Regex::new(r"^gpt-(?:[6-9]|\d{2,})(?:[.\-]|$)").unwrap()).is_match(&model)
}

type Reply = Result<Value, CallError>;

thread_local! {
    static WS_RT: RefCell<Option<tokio::runtime::Runtime>> = const { RefCell::new(None) };
}

/// An upgrade refusal falls back immediately, before tracing a request. Once upgraded, a broken
/// stream uses the regular stream retry budget before it can fall back to HTTP.
pub(crate) fn exchange(
    url: &str,
    headers: Vec<(String, String)>,
    mut body: Obj,
    hooks: &mut dyn Hooks,
    shared: &Shared,
) -> Result<Reply, String> {
    let runtime = WS_RT
        .with(|slot| slot.borrow_mut().take())
        .map(Ok)
        .unwrap_or_else(|| tokio::runtime::Builder::new_current_thread().enable_all().build())
        .map_err(|_| "WebSocket connection failed (runtime unavailable).".to_owned())?;
    let idle = hooks.idle_timeout();
    let mut handshake_timed_out = false;
    let run = async {
        let mut connection = None;
        let end = Instant::now() + idle.min(Duration::from_secs(15));
        let handshake = tokio::time::timeout_at(end, connect::open(url, headers, &mut connection)).await;
        let mut ws = match handshake {
            Ok(Ok(socket)) => socket,
            Ok(Err(Failure::Refused(status, body_text, retry_after))) => {
                if matches!(status, 401 | 429) || status >= 500 {
                    hooks.sending(&body, "input", &[]);
                    let body = body_text.read(connection, end).await;
                    return Ok(Err(CallError::Http { status, body, retry_after }));
                }
                return Err(format!("WebSocket mode refused (HTTP {status})."));
            }
            Ok(Err(Failure::Connection(e))) => return Err(format!("WebSocket connection failed ({e}).")),
            Err(_) => {
                handshake_timed_out = true;
                return Err("WebSocket connection failed (timed out).".to_string());
            }
        };
        hooks.sending(&body, "input", &[]);
        hooks.started();
        body.remove("stream");
        body.remove("background");
        body.insert("type".into(), json!("response.create"));
        let reply = conversation(&mut ws, Value::Object(body), hooks, shared, idle).await;
        let _ = timeout(Duration::from_millis(50), ws.close(None)).await;
        Ok(reply)
    };
    let result = runtime.block_on(async {
        tokio::select! {biased;
            _ = shared.cancelled() => Ok(Err(CallError::Cancelled)),
            r = run => r,
        }
    });
    if handshake_timed_out || matches!(result, Ok(Err(CallError::Cancelled))) {
        // DNS on some systems blocks in the system resolver, even after the connect future is dropped.
        runtime.shutdown_background();
    } else {
        WS_RT.with(|slot| *slot.borrow_mut() = Some(runtime));
    }
    result
}

#[derive(Default)]
struct Chain {
    current: String,
    pending: VecDeque<String>,
    accepted: Vec<String>,
    consumed: Vec<String>,
    output: Vec<Value>,
    items: Vec<(u64, Value)>,
    previous: Vec<Value>,
    last: Option<Value>,
    ended: bool,
}

fn interrupted() -> CallError {
    CallError::StreamInterrupted("the WebSocket closed before the response finished".into())
}
fn stalled() -> CallError {
    CallError::StreamInterrupted("the WebSocket stalled: timed out waiting for response data".into())
}

async fn send(ws: &mut WebSocket<'_>, body: &Value, idle: Duration) -> Result<(), CallError> {
    timeout(idle, ws.send(Message::text(pyjson::dumps(body)))).await.map_err(|_| stalled())?.map_err(|_| interrupted())
}

impl Chain {
    async fn steer(&mut self, ws: &mut WebSocket<'_>, text: String, idle: Duration) {
        let msg = json!({"type":"response.steer","previous_response_id":self.current,"input":text});
        if send(ws, &msg, idle).await.is_ok() {
            self.pending.push_back(text);
        }
    }
    fn event(&mut self, mut d: Value, hooks: &mut dyn Hooks) -> Result<bool, CallError> {
        let kind = s(&d, "type").to_owned();
        match kind.as_str() {
            "response.steer.accepted" => {
                if let Some(text) = self.pending.pop_front() {
                    self.accepted.push(text);
                }
            }
            "response.steer.failed" => {
                self.pending.pop_front();
            }
            _ => {
                if kind == "response.created" {
                    if !self.current.is_empty() {
                        for text in self.accepted.drain(..) {
                            self.output.push(Responses.user(&[json!({"type":"input_text","text":text})]));
                            self.consumed.push(text);
                        }
                    }
                    self.current = s(&d["response"], "id").into();
                    self.items.clear();
                    self.ended = false;
                }
                hooks.on_stream(&kind, &d)?;
                match kind.as_str() {
                    "response.output_item.done" if d["item"].is_object() => {
                        let index = d["output_index"].as_u64().unwrap_or(self.items.len() as u64);
                        self.items.push((index, d["item"].take()));
                    }
                    "response.completed" | "response.incomplete" => {
                        let mut last = match d.get_mut("response").map(Value::take) {
                            Some(Value::Object(m)) => Value::Object(m),
                            _ => Value::Object(Obj::new()),
                        };
                        if !self.items.is_empty() {
                            self.items.sort_by_key(|p| p.0);
                            last["output"] = Value::Array(self.items.drain(..).map(|p| p.1).collect());
                        }
                        if let Some(Value::Array(items)) = last.get("output") {
                            self.output.extend(items.iter().cloned());
                        }
                        if let Some(prev) = self.last.replace(last) {
                            self.previous.push(prev);
                        }
                        self.ended = true;
                    }
                    "response.failed" | "error" => {
                        let detail =
                            if kind == "response.failed" { json!({"error":d["response"]["error"]}) } else { d };
                        let code =
                            detail["code"].as_str().or_else(|| detail["error"]["code"].as_str()).map(str::to_owned);
                        return Err(CallError::stream_failure(code, pyjson::dumps(&detail)));
                    }
                    _ => {}
                }
            }
        }
        let calls = self
            .last
            .as_ref()
            .and_then(|v| v["output"].as_array())
            .is_some_and(|items| items.iter().any(|v| v["type"] == "function_call"));
        Ok(self.ended && (calls || self.pending.is_empty() && self.accepted.is_empty()))
    }
    fn finish(self) -> Value {
        let mut result = self.last.unwrap();
        result["output"] = Value::Array(self.output);
        result["_steered"] = json!(self.consumed);
        result["_previous"] = Value::Array(self.previous);
        result
    }
}

async fn conversation(
    ws: &mut WebSocket<'_>,
    first: Value,
    hooks: &mut dyn Hooks,
    shared: &Shared,
    idle: Duration,
) -> Reply {
    let (_listening, mut queue) = shared.listen();
    send(ws, &first, idle).await?;
    let mut chain = Chain::default();
    let mut last = Instant::now();
    let mut progress = last;
    loop {
        let until = (last + idle).min(progress + idle.saturating_mul(4));
        tokio::select! { biased;
            _=tokio::time::sleep_until(until) => return Err(stalled()),
            Some(text)=queue.recv(), if !chain.current.is_empty()=>chain.steer(ws,text,idle).await,
            frame=ws.next()=>{
                last=Instant::now();
                match frame {
                    Some(Ok(Message::Ping(_)|Message::Pong(_)))=>{
                        timeout(idle,ws.flush()).await.map_err(|_|stalled())?.map_err(|_|interrupted())?;
                    }
                    Some(Ok(msg @ (Message::Text(_)|Message::Binary(_))))=>{
                        let Ok(event @ Value::Object(_)) = serde_json::from_slice(msg.into_data().as_ref()) else {
                            continue;
                        };
                        progress=last;
                        if chain.event(event,hooks)? { return Ok(chain.finish()); }
                    }
                    _=>return Err(interrupted()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn automatic_steering_is_only_for_recent_openai_responses_models() {
        let cfg = |model: &str, base: &str, setting: Value| {
            let v = json!({"model":model,"api_base":base,"mid_turn_steering":setting});
            enabled(v.as_object().unwrap())
        };
        let own = "https://api.openai.com/v1";
        assert!(cfg("gpt-6.1-sol", own, json!("auto")));
        assert!(cfg("org/GPT-10", own, Value::Null));
        assert!(!cfg("gpt-5.6", own, json!("auto")));
        assert!(!cfg("gpt-6", own, json!("off")));
        assert!(!cfg("gpt-6", "https://example.invalid/v1", Value::Null));
        assert!(cfg("custom", "http://localhost/v1", json!(true)));
    }
    #[test]
    fn an_image_and_later_text_do_not_go_to_the_live_transport() {
        let shared = Shared::default();
        let (_guard, mut rx) = shared.listen();
        shared.queue_message("same", vec![]);
        shared.queue_message("same", vec![json!({"type":"input_image"})]);
        shared.queue_message("later", vec![]);
        assert_eq!(rx.try_recv().unwrap(), "same");
        assert!(rx.try_recv().is_err());
        assert!(shared.unqueue("same"));
        assert!(!shared.unqueue("same"));
        assert_eq!(shared.take_pending().len(), 2);
    }
}
