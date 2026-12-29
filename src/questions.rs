//! The model's questions to the person. They belong to the interactive host: a late answer is a user message, not a
//! second tool result.

use crate::runtime::agent::UserInput;
use crate::{
    pyjson,
    util::{s, Obj},
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const TOOL: &str = "request_user_input";
type Reply<T> = Result<T, String>;

pub fn spec() -> Value {
    json!({
        "type": "function",
        "name": TOOL,
        // Responses may otherwise require request_id even when asking a new question.
        "strict": false,
        "description":
            "Ask the user only when missing information, preferences, or genuine ambiguity cannot be resolved \
             by exploration and would materially affect the outcome. Prefer reasonable assumptions over routine \
             confirmation. Send one to three short, self-contained questions together; each accepts one option \
             or free text. Set wait=true to wait for the reply now, or leave wait=false (default) to get a \
             request_id and keep working on independent steps while replies arrive as user messages. If you \
             later need an answer from a pending request, pass only request_id and wait=true instead of asking \
             again. Unanswered requests without a draft expire when you finish the turn. While questions are \
             pending, use append=true only for new, independent questions.",
        "parameters": {
            "type": "object",
            "properties": {
                "wait": {"type": "boolean",
                    "description": "Wait for the answers instead of continuing. Default false."},
                "request_id": {"type": "string",
                    "description":
                        "Pending request ID from an earlier wait=false call. \
                         Pass with wait=true and omit questions and append."},
                "append": {"type": "boolean",
                    "description": "Ask a separate group without replacing pending questions."},
                "questions": {
                    "type": "array", "minItems": 1, "maxItems": 3,
                    "description":
                        "Present independent questions together in display order. \
                         Do not combine separate facts or decisions to ask fewer questions.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "title": {
                                "type": "string",
                                "description":
                                    "One clear, concise question about a single fact or decision. \
                                     Include the context needed to answer it.",
                            },
                            "options": {
                                "type": "array", "items": {"type": "string"}, "maxItems": 6,
                                "description":
                                    "Suggested single-select answers. Each must directly answer the question. \
                                     Keep choices concise, meaningful, and mutually exclusive. \
                                     Do not combine independent decisions or add assumptions. \
                                     Offer common answers when useful; omit options when free text alone is \
                                     more appropriate. Do not include Other or a free-text placeholder. \
                                     The UI provides free-text input automatically.",
                            },
                        },
                        "required": ["title"], "additionalProperties": false,
                    },
                },
            },
            "additionalProperties": false,
        },
    })
}

/// Python's str.isprintable, for what a question may hold: no control, format or line separator characters.
fn printable(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{feff}' | '\u{200b}'..='\u{200f}')
            || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
            || (c.is_whitespace() && c != ' ')
    })
}

fn flag(args: &Obj, key: &str) -> Option<bool> {
    args.get(key).map_or(Some(false), Value::as_bool)
}

pub fn validate(args: &Value) -> Reply<()> {
    let empty = Map::new();
    let args = args.as_object().unwrap_or(&empty);
    let fail = |text: &str| Err(text.to_string());
    if let Some(id) = args.get("request_id") {
        let valid = id.as_str().is_some_and(|k| !k.trim().is_empty() && printable(k));
        if args.len() != 2 || args.get("wait") != Some(&Value::Bool(true)) || !valid {
            return fail("to wait for an existing request, provide only request_id and wait=true");
        }
        return Ok(());
    }
    if args.keys().any(|k| !matches!(k.as_str(), "questions" | "wait" | "append")) || flag(args, "wait").is_none() {
        return fail("expected questions and an optional boolean wait");
    }
    if flag(args, "append").is_none() {
        return fail("append must be a boolean");
    }
    let Some(questions) = args.get("questions").and_then(Value::as_array).filter(|q| (1..=3).contains(&q.len())) else {
        return fail("provide one to three questions");
    };
    for q in questions {
        let Some(q) = q.as_object().filter(|q| q.keys().all(|k| matches!(k.as_str(), "title" | "options"))) else {
            return fail("each question needs a title and optional options");
        };
        let none = vec![];
        let options = match q.get("options") {
            None => &none,
            Some(Value::Array(a)) if a.len() <= 6 => a,
            _ => return fail("provide at most six options per question"),
        };
        let ok = |t: &str| !t.trim().is_empty() && t.chars().count() <= 500 && printable(t);
        if !std::iter::once(q.get("title").unwrap_or(&Value::Null)).chain(options).all(|t| t.as_str().is_some_and(ok)) {
            return fail("use non-empty, single-line questions and options up to 500 characters each");
        }
    }
    Ok(())
}

/// (short status, text) of a request's result, for a transcript.
pub fn receipt(result: &str) -> (&'static str, String) {
    let data: Value = serde_json::from_str(result).unwrap_or_default();
    match s(&data, "status") {
        "pending" => ("Asked", "Sent to the conversation".into()),
        "already_pending" => ("Pending", "Questions already pending".into()),
        "not_pending" => ("Not pending", "No longer waiting for this request".into()),
        "skipped" => ("Skipped", "Skipped".into()),
        "answered" => {
            let lines: Vec<_> =
                answered(result).iter().map(|a| format!("{} → {}", s(a, "question"), s(a, "answer"))).collect();
            ("Answered", lines.join("\n"))
        }
        _ => ("", result.into()),
    }
}

/// The id of a request that went on without waiting, which the later "Reply to <id>:" message names. Else "".
pub fn pending_id(result: &str) -> String {
    let data: Value = serde_json::from_str(result).unwrap_or_default();
    if s(&data, "status") == "pending" {
        s(&data, "request_id").into()
    } else {
        String::new()
    }
}

/// The questions with what the person answered, for a host that lays them out itself. Empty unless answered.
pub fn answered(result: &str) -> Vec<Value> {
    let data: Value = serde_json::from_str(result).unwrap_or_default();
    let rows = data["answers"].as_array().into_iter().flatten().filter(|a| a.is_object());
    rows.map(|a| json!({"question": s(a, "question"), "answer": s(a, "answer")})).collect()
}

/// A message as the person said it: answers to questions without the form they were sent in.
pub fn said(text: &str) -> &str {
    let form = text.strip_prefix("Reply to ").and_then(|t| t.split_once(":\n"));
    match form.filter(|(id, _)| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        Some((_, answers)) => answers,
        None => text,
    }
}

#[derive(Default)]
struct State {
    pending: Vec<Value>,
    /// Only asynchronous requests from the current turn can expire. Draft text stays in the interface.
    drafts: Obj,
    /// The answer to the request a tool call waits for.
    waiting: Option<Value>,
    /// Answered without the model waiting: see `reopen`.
    replied: HashMap<String, Value>,
    /// Draft checks without an answer yet, each with the window it went to.
    checks: Vec<(String, u64)>,
}

impl State {
    fn at(&self, key: &str) -> Option<usize> {
        self.pending.iter().position(|q| q["id"] == key)
    }
}

/// What an interface does with the questions: show a change, and send a late reply as the person's message.
pub trait Host: Send + Sync {
    fn changed(&self);
    fn send(&self, text: &str) -> Reply<()>;
    /// The open windows that can hold a draft.
    fn windows(&self) -> Vec<u64> {
        vec![]
    }
    /// Ask one of them which requests have a draft. False when it has closed.
    fn ask_drafts(&self, _window: u64, _check: &str) -> bool {
        false
    }
}

pub struct Questions<H> {
    pub host: H,
    state: Mutex<State>,
    moved: Condvar,
}

impl<H: Host> Questions<H> {
    pub fn new(host: H) -> Self {
        Self { host, state: Mutex::default(), moved: Condvar::new() }
    }

    /// The open requests, those the model waits for first.
    pub fn snapshot(&self) -> Vec<Value> {
        let mut open = self.state.lock().unwrap().pending.clone();
        open.sort_by_key(|q| q["wait"] != true);
        open
    }

    pub fn draft(&self, key: &str, active: bool) {
        if let Some(d) = self.state.lock().unwrap().drafts.get_mut(key) {
            *d = json!(active);
        }
    }

    /// A window's answer to `ask_drafts`. Late, repeated ones and those from a previous turn are ignored.
    pub fn report_drafts(&self, check: &str, ids: &[String]) {
        let mut state = self.state.lock().unwrap();
        let Some(at) = state.checks.iter().position(|(c, _)| c == check) else { return };
        state.checks.remove(at);
        for id in ids {
            if let Some(d) = state.drafts.get_mut(id) {
                *d = json!(true);
            }
        }
        self.moved.notify_all();
    }

    /// A window closed: its drafts are gone with it.
    pub fn forget(&self, window: u64) {
        self.state.lock().unwrap().checks.retain(|(_, w)| *w != window);
        self.moved.notify_all();
    }

    /// The turn is over: what was asked in it without a draft is not a question any more.
    pub fn finish_turn(&self, success: bool) {
        let mut state = self.state.lock().unwrap();
        if !success || state.drafts.is_empty() {
            state.drafts.clear();
            return;
        }
        // Sample each live form once, rather than racing a last keystroke sent on a different connection. A sleeping
        // window must not hold up a queued turn.
        // The host has a lock of its own, never taken under this one. An answer can come before the next line runs,
        // so a check is known before it is sent, and one window cannot answer for another.
        drop(state);
        let new = |window| (uuid::Uuid::new_v4().simple().to_string(), window);
        let checks: Vec<_> = self.host.windows().into_iter().map(new).collect();
        self.state.lock().unwrap().checks.clone_from(&checks);
        for (check, window) in checks {
            if !self.host.ask_drafts(window, &check) {
                self.forget(window);
            }
        }
        state = self.state.lock().unwrap();
        let wait = Duration::from_secs(1);
        let (mut state, _) = self.moved.wait_timeout_while(state, wait, |s| !s.checks.is_empty()).unwrap();
        state.checks.clear();
        let drafts = std::mem::take(&mut state.drafts);
        let before = state.pending.len();
        state.pending.retain(|q| q["wait"] == true || drafts.get(s(q, "id")) != Some(&Value::Bool(false)));
        let expired = state.pending.len() < before;
        drop(state);
        if expired {
            self.host.changed();
        }
    }

    fn already_pending(state: &State, args: &Value) -> Option<String> {
        if state.pending.is_empty() {
            return None;
        }
        // Never infer equivalent permissions or silently discard part of a group.
        let asked = |title: &Value| {
            state
                .pending
                .iter()
                .any(|r| r["questions"].as_array().is_some_and(|q| q.iter().any(|q| q["title"] == *title)))
        };
        if args["append"] == true && args["questions"].as_array()?.iter().all(|q| !asked(&q["title"])) {
            return None;
        }
        let pending: Vec<_> = state
            .pending
            .iter()
            .map(|r| {
                let titles: Vec<_> =
                    r["questions"].as_array().into_iter().flatten().map(|q| q["title"].clone()).collect();
                json!({"request_id": r["id"], "questions": titles})
            })
            .collect();
        let reply = json!({"status": "already_pending", "pending": pending,
            "message": "Nothing added. Wait with request_id and wait=true, or use append=true with only new questions \
                and distinct titles."});
        Some(pyjson::to_string(&reply, pyjson::UNICODE))
    }

    fn ask(&self, args: &Value, stopped: &dyn Fn() -> bool) -> Reply<String> {
        validate(args)?;
        let wait = args["wait"] == true;
        let key = {
            let mut state = self.state.lock().unwrap();
            if stopped() {
                return Err("stopped".into());
            }
            let key = if let Some(id) = args["request_id"].as_str() {
                // An answer that won the lock has already taken the user-message route. Never replay it.
                let Some(at) = state.at(id) else {
                    return Ok(pyjson::dumps(&json!({"status": "not_pending", "request_id": id,
                        "message": "Check for a reply with this ID. Do not infer an answer."})));
                };
                state.pending[at]["wait"] = json!(true);
                id.to_string()
            } else {
                if let Some(existing) = Self::already_pending(&state, args) {
                    return Ok(existing);
                }
                let key = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                state.pending.push(json!({"id": key, "wait": wait, "questions": args["questions"]}));
                if !wait {
                    state.drafts.insert(key.clone(), json!(false));
                }
                key
            };
            if wait {
                state.waiting = None;
            }
            key
        };
        self.host.changed();
        if !wait {
            return Ok(pyjson::dumps(&json!({"status": "pending", "request_id": key})));
        }
        // Tools execute in order, so only one call can be blocked.
        let mut state = self.state.lock().unwrap();
        loop {
            if stopped() {
                return Err("stopped".into());
            }
            if let Some(answer) = state.waiting.take() {
                return Ok(pyjson::to_string(&answer, pyjson::UNICODE));
            }
            state = self.moved.wait_timeout(state, Duration::from_millis(100)).unwrap().0;
        }
    }

    /// The person's answers, one for each question, or None to skip them all.
    pub fn answer(&self, key: &str, answers: Option<Vec<String>>) -> Reply<()> {
        let mut state = self.state.lock().unwrap();
        let at = state.at(key).ok_or("This question is no longer pending.")?;
        let request = state.pending[at].clone();
        let titles: Vec<_> =
            request["questions"].as_array().into_iter().flatten().map(|q| q["title"].clone()).collect();
        let mut result = json!({"status": if answers.is_some() { "answered" } else { "skipped" }, "request_id": key});
        let answers = answers.map(|a| a.iter().map(|t| t.trim().to_string()).collect::<Vec<_>>());
        if let Some(answers) = &answers {
            if answers.len() != titles.len() || answers.iter().any(String::is_empty) {
                return Err("Answer each question before submitting.".into());
            }
            result["answers"] = titles.iter().zip(answers).map(|(q, a)| json!({"question": q, "answer": a})).collect();
        }
        state.pending.remove(at);
        if request["wait"] == true {
            state.waiting = Some(result);
            self.moved.notify_all();
        } else {
            let mut lines = vec![format!("Reply to {key}:")];
            if answers.is_none() {
                lines.push("Skipped.".into());
            }
            for a in result["answers"].as_array().into_iter().flatten() {
                lines.extend([s(a, "question").to_string(), s(a, "answer").to_string()]);
            }
            // Sending can start a turn or show the queue: never under this lock.
            drop(state);
            let sent = self.host.send(&lines.join("\n"));
            state = self.state.lock().unwrap();
            if let Err(e) = sent {
                state.pending.push(request);
                return Err(e);
            }
            let mut request = request;
            request["draft"] = json!(answers);
            state.replied.insert(key.into(), request);
        }
        state.drafts.shift_remove(key);
        drop(state);
        self.host.changed();
        Ok(())
    }

    /// A reply taken back before the model read it is not a message to edit: its questions are open again, holding
    /// what was answered.
    pub fn reopen(&self, text: &str) -> bool {
        let head = text.lines().next().unwrap_or("");
        let Some(key) = head.strip_prefix("Reply to ").and_then(|k| k.strip_suffix(':')) else { return false };
        let mut state = self.state.lock().unwrap();
        let Some(request) = state.replied.remove(key) else { return false };
        state.pending.push(request);
        true
    }

    /// Drop every question. Like `reopen`, the caller shows the change with its own.
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        *state = State::default();
        self.moved.notify_all();
    }

    /// Wait until something is asked, answered or cleared, for an interface that polls.
    pub fn wait_open(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if !self.state.lock().unwrap().pending.is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

impl<H: Host> UserInput for Questions<H> {
    fn spec(&self) -> Value {
        spec()
    }

    fn call(&self, args: &Value, stopped: &dyn Fn() -> bool) -> Reply<String> {
        self.ask(args, stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Fake {
        sent: Mutex<Vec<String>>,
        windows: Vec<u64>,
        asked: Mutex<Vec<(u64, String)>>,
        /// Answers a check before `ask_drafts` returns, as the first window.
        quick: std::sync::OnceLock<(std::sync::Weak<Questions<Fake>>, String)>,
    }
    impl Host for Fake {
        fn changed(&self) {}
        fn send(&self, text: &str) -> Reply<()> {
            self.sent.lock().unwrap().push(text.into());
            Ok(())
        }
        fn windows(&self) -> Vec<u64> {
            self.windows.clone()
        }
        fn ask_drafts(&self, window: u64, check: &str) -> bool {
            self.asked.lock().unwrap().push((window, check.into()));
            if let Some((questions, id)) = self.quick.get().filter(|_| window == 1) {
                let questions = questions.upgrade().unwrap();
                for _ in 0..3 {
                    questions.report_drafts(check, std::slice::from_ref(id));
                }
            }
            window != 9 // closed
        }
    }

    fn ask(q: &Questions<Fake>, args: Value) -> Value {
        serde_json::from_str(&q.ask(&args, &|| false).unwrap()).unwrap()
    }

    #[test]
    fn a_late_answer_is_a_message_and_can_be_taken_back() {
        let q = Questions::new(Fake::default());
        let asked = ask(&q, json!({"questions": [{"title": "Colour?", "options": ["Red", "Blue"]}]}));
        let id = s(&asked, "request_id").to_string();
        assert_eq!(asked["status"], "pending");
        // The same question again adds nothing.
        assert_eq!(ask(&q, json!({"questions": [{"title": "Colour?"}]}))["status"], "already_pending");
        assert_eq!(ask(&q, json!({"append": true, "questions": [{"title": "Size?"}]}))["status"], "pending");
        assert!(q.answer(&id, Some(vec![" ".into()])).is_err());
        q.answer(&id, Some(vec![" Blue ".into()])).unwrap();
        let sent = q.host.sent.lock().unwrap().join("");
        assert_eq!(sent, format!("Reply to {id}:\nColour?\nBlue"));
        assert_eq!(ask(&q, json!({"request_id": id, "wait": true}))["status"], "not_pending");
        assert!(q.reopen(&sent) && !q.reopen(&sent));
        assert_eq!(q.snapshot().iter().find(|r| r["id"] == id.as_str()).unwrap()["draft"], json!(["Blue"]));
    }

    #[test]
    fn a_waiting_call_gets_the_answer_or_ends_when_stopped() {
        let q = Arc::new(Questions::new(Fake::default()));
        let other = q.clone();
        let call = std::thread::spawn(move || ask(&other, json!({"wait": true, "questions": [{"title": "Go?"}]})));
        assert!(q.wait_open(Duration::from_secs(5)));
        q.answer(s(&q.snapshot()[0], "id"), None).unwrap();
        assert_eq!(call.join().unwrap()["status"], "skipped");
        assert!(q.host.sent.lock().unwrap().is_empty());
        assert!(q.ask(&json!({"wait": true, "questions": [{"title": "Go?"}]}), &|| true).is_err());
    }

    #[test]
    fn questions_without_a_draft_expire_with_a_finished_turn() {
        let q = Questions::new(Fake::default());
        let kept = s(&ask(&q, json!({"questions": [{"title": "A?"}]})), "request_id").to_string();
        ask(&q, json!({"append": true, "questions": [{"title": "B?"}]}));
        q.draft(&kept, true);
        q.finish_turn(true);
        assert_eq!(q.snapshot().len(), 1);
        assert_eq!(q.snapshot()[0]["id"], kept.as_str());
        // A window that never answers holds the turn up for a second at most.
        let slow = Questions::new(Fake { windows: vec![2], ..Default::default() });
        ask(&slow, json!({"questions": [{"title": "A?"}]}));
        slow.finish_turn(true);
        assert!(slow.snapshot().is_empty());
    }

    #[test]
    fn a_draft_reported_at_once_counts_and_one_window_cannot_answer_for_another() {
        let q = Arc::new(Questions::new(Fake { windows: vec![1, 9], ..Default::default() }));
        let id = s(&ask(&q, json!({"questions": [{"title": "A?"}]})), "request_id").to_string();
        assert!(q.host.quick.set((Arc::downgrade(&q), id.clone())).is_ok());
        let begin = Instant::now();
        q.finish_turn(true);
        assert_eq!(q.snapshot()[0]["id"], id.as_str());
        assert!(begin.elapsed() < Duration::from_millis(500), "the closed window is not waited for");
        // The repeated reports of window 1 leave window 2's own check open.
        let q = Arc::new(Questions::new(Fake { windows: vec![1, 2], ..Default::default() }));
        let id = s(&ask(&q, json!({"questions": [{"title": "A?"}]})), "request_id").to_string();
        let other = s(&ask(&q, json!({"append": true, "questions": [{"title": "B?"}]})), "request_id").to_string();
        assert!(q.host.quick.set((Arc::downgrade(&q), id)).is_ok());
        let turn = q.clone();
        let turn = std::thread::spawn(move || turn.finish_turn(true));
        let check = loop {
            if let Some((_, check)) = q.host.asked.lock().unwrap().iter().find(|(window, _)| *window == 2) {
                break check.clone();
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        q.report_drafts(&check, &[other]);
        turn.join().unwrap();
        assert_eq!(q.snapshot().len(), 2);
    }

    #[test]
    fn malformed_requests_are_refused() {
        for bad in [
            json!({}),
            json!({"questions": []}),
            json!({"questions": [{"title": "a\nb"}]}),
            json!({"questions": [{"title": "a", "options": ["1","2","3","4","5","6","7"]}]}),
            json!({"questions": [{"title": "a", "note": 1}]}),
            json!({"questions": [{"title": "a"}], "wait": "yes"}),
            json!({"request_id": "x"}),
        ] {
            assert!(validate(&bad).is_err(), "{bad}");
        }
    }
}
