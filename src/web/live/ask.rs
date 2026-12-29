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

    fn windows(&self) -> Vec<u64> {
        self.0.upgrade().map(|c| c.inner.lock().unwrap().windows.keys().copied().collect()).unwrap_or_default()
    }

    fn ask_drafts(&self, window: u64, check: &str) -> bool {
        let Some(c) = self.0.upgrade() else { return false };
        let mut v = c.inner.lock().unwrap();
        let Some(checks) = v.windows.get_mut(&window) else { return false };
        checks.push(check.into());
        c.changed.notify_all();
        true
    }
}

/// One reader of the event stream, for as long as it is connected.
pub(super) struct Window<'a> {
    conversation: &'a Conversation,
    pub id: u64,
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        self.conversation.watchers.fetch_sub(1, Ordering::AcqRel);
        self.conversation.inner.lock().unwrap().windows.remove(&self.id);
        self.conversation.questions.forget(self.id);
    }
}

impl Conversation {
    pub(super) fn window(&self) -> Window<'_> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.watchers.fetch_add(1, Ordering::AcqRel);
        self.inner.lock().unwrap().windows.insert(id, vec![]);
        Window { conversation: self, id }
    }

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
