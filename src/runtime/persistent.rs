//! Codex 0.177.3 Persistent effort, adapted to Freehand's single Bash tool.
//! A budget belongs to a user turn, which can span many requests, retries and transcript edits.

use super::{agent::plan_signs, providers};
use crate::modelmetadata::{self, PERSISTENT};
use crate::util::{truthy, Obj};
use chrono::{DateTime, TimeDelta, Utc};

pub(super) const INSTRUCTIONS: &str = r#"<persistent_mode>
Work persistently toward the user's goal. Keep track of outstanding requests, including those from before a
follow-up message. Respect changes of direction, pauses, cancellations, deadlines and the limits of the user's
authorization. Ask before expanding the scope or taking actions that require new permission.

Follow operations you start through to their outcome. Investigate failures, try other approaches when blocked,
and verify the result against the user's success criteria. Look for useful follow-ups that directly advance the
goal. Before finishing, consider what you would do if the user said “keep going”. Do that work now when it would
meaningfully improve or verify the result. Avoid unrelated changes and work that merely fills time.

For monitoring, keep the turn open until the requested stopping condition is met. Use available time for other
useful work first. When waiting is necessary, use a standalone `sleep N` in Bash with timeout_s longer than N.
New input wakes that wait. Use `date -u` to check the time. Do not create automations to continue a task.

Share meaningful results or answers while you work by including them alongside a tool call. A reply without a
tool call ends the turn. Finish when the active goals are satisfied and verified, or when further progress
genuinely needs the user's input or authorization. Explain any remaining blocker clearly.
</persistent_mode>"#;

/// Models whose persistence and clock the API itself runs. The model name alone does not establish that on a gateway
/// or a ChatGPT plan: those use this module's guidance and clock instead.
const HOSTED: &[&str] = &["gpt-6.3-astra"];

/// Whether the Responses API's own Persistent reasoning answers this config (Python's `supports_persistent`).
pub(crate) fn native(cfg: &Obj) -> bool {
    selected(cfg) && supports_native(cfg)
}

pub(crate) fn supports_native(cfg: &Obj) -> bool {
    let text = |k: &str| cfg.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    text("provider").unwrap_or(providers::RESPONSES) == providers::RESPONSES
        && text("model").is_some_and(|m| HOSTED.contains(&m))
        && at_openai(cfg)
        && matches!(text("auth").unwrap_or("auto"), "auto" | "api_key")
        && !plan_signs(cfg)
}

/// Whether a Responses request goes to OpenAI's own address, not through a gateway.
pub(super) fn at_openai(cfg: &Obj) -> bool {
    let (base, _) = providers::defaults(providers::RESPONSES);
    let at = cfg.get("api_base").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(base);
    !truthy(cfg.get("gateway")) && at.trim_end_matches('/') == base
}

fn selected(cfg: &Obj) -> bool {
    cfg.get("reasoning_effort").and_then(|v| v.as_str()) == Some(PERSISTENT)
}

const BUDGET: TimeDelta = TimeDelta::hours(24);
const RENEW_AFTER: TimeDelta = TimeDelta::hours(12);
const UTC_FORMAT: &str = "%Y-%m-%d %H:%M:%S UTC";

/// Only a plain sleep can be interrupted safely. A compound command may still have work to do.
pub(super) fn is_wait(command: &str) -> bool {
    let mut words = command.split_ascii_whitespace();
    words.next() == Some("sleep")
        && words.next().and_then(|s| s.parse::<u32>().ok()).is_some()
        && words.next().is_none()
}

pub(super) struct Turn {
    start: DateTime<Utc>,
}

impl Turn {
    pub(super) fn start(cfg: &Obj) -> Result<Option<Self>, String> {
        if !selected(cfg) || supports_native(cfg) {
            return Ok(None);
        }
        // Clients can have their own model catalog. Enforce the transport constraint here for every client.
        if !modelmetadata::persistent_provider(cfg) {
            return Err("Persistent mode requires a compatible OpenAI Responses connection.".into());
        }
        Ok(Some(Self { start: Utc::now() }))
    }

    fn deadline(&mut self, now: DateTime<Utc>) -> DateTime<Utc> {
        // A long wait renews once from now. It never moves the runtime's real start time or limits.
        if now - self.start >= RENEW_AFTER {
            self.start = now;
        }
        self.start + BUDGET
    }

    pub(super) fn budget(&mut self, now: DateTime<Utc>) -> String {
        let deadline = self.deadline(now).format(UTC_FORMAT);
        let now = now.format(UTC_FORMAT);
        format!(
            "<developer_instructions>Use the available 24-hour budget for thorough work and verification. \
             The deadline renews after 12 hours of ongoing work. Respect any earlier limit the user sets. \
             Finish promptly once the goal is met.</developer_instructions>\n\n\
             The task deadline is {deadline}.\n\n<current_time_reminder>It is {now}.</current_time_reminder>"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_deadline_renews_from_the_first_request_due() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let mut turn = Turn { start };
        let hours = TimeDelta::hours;
        assert_eq!(turn.deadline(start), start + hours(24));
        assert_eq!(turn.deadline(start + hours(12) - TimeDelta::seconds(1)), start + hours(24));
        assert_eq!(turn.deadline(start + hours(12)), start + hours(36));
        assert_eq!(turn.deadline(start + hours(55)), start + hours(79));
        assert_eq!(turn.deadline(start + hours(56)), start + hours(79));
        let mut next = Turn { start: start + hours(56) };
        assert_eq!(next.deadline(start + hours(56)), start + hours(80));
    }
}
