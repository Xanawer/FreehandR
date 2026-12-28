//! The model's questions on the page. An answer the model did not wait for is the person's next message.
use super::*;
use crate::questions;
use std::sync::Weak;

pub(in crate::web) struct Host(pub Weak<Conversation>);

impl questions::Host for Host {
    fn changed(&self) {
        if let Some(c) = self.0.upgrade() {
            let mut v = c.inner.lock().unwrap();
            let state = c.state_of(&v);
            c.emit(&mut v, json!({"type":"questions_changed","state":state}));
        }
    }

    fn send(&self, text: &str) -> std::result::Result<(), String> {
        let c = self.0.upgrade().ok_or("This conversation is closed.")?;
        c.send(text, vec![], "steer", false).map(|_| ()).map_err(|e| s(&e.data, "error").to_string())
    }

    fn ask_drafts(&self, check: &str) -> usize {
        let Some(c) = self.0.upgrade() else { return 0 };
        // Under the lock, so each window counted here gets the event.
        let mut v = c.inner.lock().unwrap();
        c.emit(&mut v, json!({"type":"question_drafts","check":check}));
        c.watchers.load(Ordering::Acquire)
    }
}

impl Conversation {
    pub fn answer(&self, id: &str, answers: Option<Vec<String>>) -> Result<()> {
        if self.inner.lock().unwrap().stopping {
            return Err(Error::refused("This turn is stopping."));
        }
        self.questions.answer(id, answers).map_err(Error::refused)
    }

    pub fn report_drafts(&self, check: &str, ids: &[String]) {
        self.questions.report_drafts(check, ids);
    }
}
