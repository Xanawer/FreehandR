//! Coordinate browser requests and SSE delivery. The cache also serves native conversations.
use super::*;
use crate::background::suggestion::{self, result};

impl Conversation {
    pub(super) fn cancel_prediction(&self, v: &mut Inner) {
        if let Some(shared) = v.prediction.take() {
            shared.cancel();
            if let Some(turn) = v.suggestion.as_str() {
                let _ = suggestion::cancel(&self.dir, turn, false);
            }
        }
    }

    pub(super) fn invalidate_suggestion(&self, v: &mut Inner, persist: bool) {
        self.cancel_prediction(v);
        let old = v.suggestion.take();
        if persist && !old.is_null() {
            suggestion::invalidate(&self.dir, Some(&old));
        }
    }

    pub fn suggest(self: &Arc<Self>, turn: &str, cancel: bool) -> Result<Value> {
        let mut v = self.inner.lock().unwrap();
        self.follow(&mut v, true);
        let answer = |status| result(turn, status, "");
        if turn.is_empty() || v.suggestion != turn {
            return Ok(answer("stale"));
        }
        if cancel {
            if let Some(shared) = v.prediction.take() {
                shared.cancel();
            }
            return Ok(suggestion::cancel(&self.dir, turn, true)?);
        }
        if self.closed.load(Ordering::Acquire)
            || v.session.is_none()
            || v.elsewhere
            || locked(&self.dir)
            || v.cfg.get("next_question") != Some(&Value::Bool(true))
        {
            return Ok(answer("disabled"));
        }
        if let Some(saved) = suggestion::claim(&self.dir, turn, v.prediction.is_some())? {
            return Ok(saved);
        }
        let shared = Arc::new(Shared::default());
        v.prediction = Some(shared.clone());
        let id = turn.to_owned();
        let weak = Arc::downgrade(self);
        let worker = suggestion::launch(&self.dir, turn, v.cfg.clone(), shared, move |shared, reply| {
            if let Some(c) = weak.upgrade() {
                c.publish_prediction(&id, shared, reply);
            }
        });
        if worker.is_err() {
            self.cancel_prediction(&mut v);
            return Ok(answer("cancelled"));
        }
        Ok(answer("pending"))
    }

    fn publish_prediction(&self, turn: &str, shared: &Arc<Shared>, reply: Option<String>) {
        let mut v = self.inner.lock().unwrap();
        if !v.prediction.as_ref().is_some_and(|active| Arc::ptr_eq(shared, active)) {
            return;
        }
        v.prediction = None;
        let active = !self.closed.load(Ordering::Acquire)
            && v.session.is_some()
            && v.suggestion == turn
            && v.cfg.get("next_question") == Some(&Value::Bool(true));
        if let Some(mut data) = suggestion::finish(&self.dir, turn, shared, reply, v.journal_size, active) {
            data["type"] = json!("suggestion");
            self.emit(&mut v, data);
        }
    }
}
