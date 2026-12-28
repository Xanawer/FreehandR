//! The model's questions in the window. A turn in the background service keeps its questions there; a turn in this
//! process keeps them here.
use super::*;
use crate::questions::{self, Questions};
use crate::util::s;
use std::sync::Mutex;

/// Wakes the window when a question comes or goes. Takes the answers that the model did not wait for: they go out as
/// the person's messages.
#[derive(Default)]
pub(super) struct Outbox {
    replies: Mutex<Vec<String>>,
    wake: Mutex<Option<Notify>>,
}

impl questions::Host for Outbox {
    fn changed(&self) {
        let wake = self.wake.lock().unwrap().clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    fn send(&self, text: &str) -> Result<(), String> {
        self.replies.lock().unwrap().push(text.into());
        Ok(())
    }
}

pub(super) type Asked = Arc<Questions<Outbox>>;

pub(super) fn asked() -> Asked {
    Arc::new(Questions::new(Outbox::default()))
}

impl Chat {
    /// The open requests, those the model waits for first.
    pub fn questions(&self) -> Vec<Value> {
        let mut open = self.asks.clone();
        open.extend(self.questions.snapshot());
        open
    }

    #[cfg(all(test, feature = "gui"))]
    pub(crate) fn show_question(&mut self, request: Value) {
        self.asks.push(request);
    }

    /// Install the questions for a turn in this process.
    pub(super) fn ask_with(&self, agent: &mut Agent, notify: &Notify) {
        *self.questions.host.wake.lock().unwrap() = Some(notify.clone());
        agent.set_user_input(self.questions.clone());
    }

    /// The answers being typed for a request, one for each question.
    pub fn answers(&mut self, request: &Value) -> &mut Vec<String> {
        let n = request["questions"].as_array().map_or(0, Vec::len);
        let answers = self.answers.entry(s(request, "id").into()).or_insert_with(|| {
            // A reply that was taken back holds what was answered.
            let draft = request["draft"].as_array().into_iter().flatten();
            draft.map(|a| a.as_str().unwrap_or("").to_string()).collect()
        });
        answers.resize(n, String::new());
        answers
    }

    fn drafted(answers: &[String]) -> bool {
        answers.iter().any(|a| !a.trim().is_empty())
    }

    /// Tell the questions which have a draft: those do not expire with their turn. Forget answers to ones that are
    /// gone.
    pub(super) fn sync_answers(&mut self) {
        if self.answers.is_empty() {
            return;
        }
        let open = self.questions();
        self.answers.retain(|id, _| open.iter().any(|q| q["id"] == id.as_str()));
        for (id, answers) in &self.answers {
            self.questions.draft(id, Self::drafted(answers));
        }
    }

    /// The service samples each window's drafts as a turn ends.
    pub(super) fn report_drafts(&self, client: &crate::web::DesktopSession, check: &str) {
        let ids: Vec<_> = self.answers.iter().filter(|(_, a)| Self::drafted(a)).map(|(id, _)| id).collect();
        let _ = client.post("question-draft", json!({"check":check,"ids":ids}));
    }

    /// Answer a request, or skip it with None.
    pub fn answer(&mut self, id: &str, answers: Option<Vec<String>>, notify: Notify) -> Result<(), String> {
        if self.asks.iter().any(|q| q["id"] == id) {
            let dir = self.dir.as_ref().ok_or("the session is not open")?;
            let client = match &self.background {
                Some(bg) => bg.client.clone(),
                None => crate::web::DesktopSession::connect(dir, false)?,
            };
            client.post("answer", json!({"id":id,"answers":answers}))?;
            self.asks.retain(|q| q["id"] != id);
            if self.background.is_none() {
                // The answer started a turn there.
                self.watch_service(client, notify);
            }
        } else {
            self.questions.answer(id, answers)?;
            let replies = std::mem::take(&mut *self.questions.host.replies.lock().unwrap());
            for text in replies {
                self.send(&text, notify.clone())?;
            }
        }
        self.answers.remove(id);
        Ok(())
    }
}
