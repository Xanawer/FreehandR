//! How full the model's context is, for the meter beside the model's name in the window and on the page.
use super::cost_of;
use crate::runtime::agent::Agent;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextUse {
    /// What the last request sent, or the runtime's estimate after an edit or a compaction. 0: nothing sent yet.
    pub tokens: u64,
    pub window: Option<u64>,
    /// The session's totals, and what they cost ("" when the price is unknown).
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    pub cost: String,
    /// A compaction asks for its summary in requests of their own: what they send is not the conversation.
    summarizing: bool,
}

impl ContextUse {
    pub fn of(cfg: &Map<String, Value>, meta: &Map<String, Value>) -> Self {
        let count = |k: &str| meta.get(k).and_then(Value::as_u64).unwrap_or(0);
        Self {
            tokens: count("last_context_tokens"),
            window: cfg.get("context_window").and_then(Value::as_u64).filter(|w| *w > 0),
            input: count("input_tokens"),
            cached: count("cached_tokens"),
            output: count("output_tokens"),
            cost: cost_of(meta, false),
            summarizing: false,
        }
    }

    pub fn of_agent(agent: &Agent) -> Self {
        let mut now = Self::of(&agent.cfg, &agent.meta);
        now.estimate(agent.context_est.and_then(|n| u64::try_from(n).ok()));
        now
    }

    /// The used share of the window, at most 1. None before the first request, or when the window is not known.
    pub fn share(&self) -> Option<f64> {
        self.window.filter(|_| self.tokens > 0).map(|w| (self.tokens as f64 / w as f64).min(1.0))
    }

    fn estimate(&mut self, tokens: Option<u64>) {
        if let Some(n) = tokens.filter(|_| self.tokens > 0) {
            self.tokens = n;
        }
    }

    /// Follow a running turn, from the runtime's own events or as `control` passes them on. The worker has the agent
    /// until the turn ends, so its counters cannot be read.
    pub(crate) fn observe(&mut self, cfg: &Map<String, Value>, kind: &str, data: &Value) {
        match kind {
            "usage" => {
                let Some(meta) = data.as_object() else { return };
                let now = Self::of(cfg, meta);
                let tokens = if self.summarizing { self.tokens } else { now.tokens };
                *self = Self { tokens, summarizing: self.summarizing, ..now };
            }
            "compaction_start" => self.summarizing = true,
            "compaction" | "compaction_failed" | "transcript_edit" | "context_edit" => {
                if kind.starts_with("compaction") {
                    self.summarizing = false;
                }
                let keys = ["tokens_after", "tokens_after_est", "estimated_tokens_after"];
                self.estimate(keys.iter().find_map(|k| data[*k].as_u64()));
            }
            _ => {}
        }
    }

    pub(crate) fn json(&self) -> Value {
        json!({"context_tokens":self.tokens,"context_window":self.window,"context_share":self.share(),
            "input_tokens":self.input,"cached_tokens":self.cached,"output_tokens":self.output,"cost":self.cost})
    }

    /// What `json` made, from the local service.
    pub(crate) fn from_json(v: &Value) -> Option<Self> {
        let count = |k: &str| v[k].as_u64().unwrap_or(0);
        Some(Self {
            tokens: v["context_tokens"].as_u64()?,
            window: v["context_window"].as_u64().filter(|w| *w > 0),
            input: count("input_tokens"),
            cached: count("cached_tokens"),
            output: count("output_tokens"),
            cost: v["cost"].as_str().unwrap_or_default().into(),
            summarizing: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_turn_moves_the_context_but_a_compactions_own_requests_do_not() {
        let cfg = json!({"context_window": 1000}).as_object().unwrap().clone();
        let mut now = ContextUse::default();
        now.observe(&cfg, "transcript_edit", &json!({"tokens_after_est": 40}));
        assert_eq!((now.tokens, now.share()), (0, None), "nothing has been sent yet");
        let meta = |last: u64, input: u64| json!({"last_context_tokens": last, "input_tokens": input, "cost_usd": 0.5});
        now.observe(&cfg, "usage", &meta(400, 400));
        assert_eq!((now.tokens, now.share(), now.cost.as_str()), (400, Some(0.4), "$0.50"));
        now.observe(&cfg, "context_edit", &json!({"tokens_after": 250}));
        assert_eq!(now.share(), Some(0.25));
        now.observe(&cfg, "context_edit", &json!({"viewed": true}));
        assert_eq!(now.tokens, 250);

        now.observe(&cfg, "compaction_start", &json!({}));
        now.observe(&cfg, "usage", &meta(900, 1300));
        assert_eq!((now.tokens, now.input), (250, 1300), "the summary's request is paid for, not kept");
        now.observe(&cfg, "compaction", &json!({"estimated_tokens_after": 90}));
        assert_eq!(now.tokens, 90);
        now.observe(&cfg, "usage", &meta(5000, 6300));
        assert_eq!((now.tokens, now.share()), (5000, Some(1.0)));
        assert_eq!(ContextUse::from_json(&now.json()), Some(now));
        assert_eq!(ContextUse::from_json(&json!({"type": "text"})), None);
    }
}
