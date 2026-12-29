//! Review checkpoints and explicitly choose whether to restore the conversation, the working files, or both.
use super::Repl;
use crate::export;
use crate::rich::seg;
use crate::snapshots::{self, Changes, Error, Restore};
use crate::tui::{self, Choices};
use crate::util::{self, s};
use serde_json::{json, Value};

fn label(entry: &Value) -> String {
    let text = s(entry, "label");
    if text.chars().count() >= 80 && !text.ends_with('…') {
        format!("{text}…")
    } else {
        text.to_string()
    }
}

fn listing(paths: &[String]) -> String {
    let mut shown = paths.iter().take(20).cloned().collect::<Vec<_>>().join(", ");
    if paths.len() > 20 {
        shown += &format!(" and {} more", paths.len() - 20)
    }
    shown
}

fn names(changes: &Changes) -> String {
    listing(&changes.iter().map(|(_, p)| p.clone()).collect::<Vec<_>>())
}

fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

pub(super) fn diff(snapshots: &snapshots::Snapshots, renderer: &std::sync::Mutex<crate::render::Renderer>, arg: &str) {
    let report = |text: &str, style: &str| renderer.lock().unwrap().info(text, style);
    if let Some(note) = snapshots.disabled() {
        report(&note.replace("undo is off", "there are no file checkpoints"), "warn");
        return;
    }
    let entries = snapshots.entries();
    let every = arg == "all" || arg.starts_with("all ");
    let path = if every { arg[3..].trim() } else { arg };
    let Some(entry) = (if every { entries.first() } else { entries.last() }) else {
        report("Nothing to compare with yet: the files are recorded when you send a message.", "dim");
        return;
    };
    let paths = if path.is_empty() { vec![] } else { vec![path.to_string()] };
    let diff = match snapshots.diff(s(entry, "commit"), None, 10_000_000, &paths) {
        Ok(found) => found,
        Err(e) => return report(&format!("Could not compare the files: {e}"), "err"),
    };
    let which = if every && entries.len() > 1 { "your first message" } else { "your last message" };
    let mut since = format!("since {which}, “{}”", tui::fit(&label(entry), 50));
    if !every && entries.len() > 1 {
        since += " (/diff all: the whole session)"
    }
    if diff["files"].as_array().is_none_or(Vec::is_empty) {
        let where_ = if path.is_empty() { String::new() } else { format!(" in {path}") };
        report(&format!("No file changes {since}{where_}."), "dim");
        return;
    }
    renderer.lock().unwrap().diff(&diff, &since);
}

impl Repl {
    pub(super) fn diff(&self, arg: &str) {
        diff(&self.snapshots, &self.renderer, arg)
    }

    fn confirm(&self, title: &str, no: (&str, &str), yes: (&str, &str)) -> bool {
        let Some(log) = &self.log else { return false };
        let rows = vec![(no.0.into(), no.1.into()), (yes.0.into(), yes.1.into())];
        Choices::new(title, rows).fixed().pick(log) == Some(1)
    }

    fn recover_files(&self, plan: Restore) -> Option<Changes> {
        let conflicts = plan.conflicts();
        let overwrite = !conflicts.is_empty();
        if overwrite {
            self.report(&Error::Conflict(conflicts).to_string(), "warn");
            if !self.confirm(
                "Overwrite those changes too?",
                ("No, keep my changes", "nothing is restored"),
                ("Yes, overwrite them", "/undo right after puts them back"),
            ) {
                return None;
            }
        }
        match self.snapshots.apply(plan, overwrite) {
            Ok(changes) => Some(changes),
            Err(e) => {
                self.report(&format!("The files could not be restored: {e}"), "err");
                None
            }
        }
    }

    fn put_back(&mut self) -> bool {
        let Some((before, paths)) = self.snapshots.take_overwritten() else { return false };
        let what = tui::fit(&listing(&paths), 60);
        if paths.is_empty()
            || !self.confirm(
                &format!("Put back your changes to {what} that the rewind replaced?"),
                ("No, undo the last turn instead", ""),
                ("Yes, put them back", ""),
            )
        {
            return false;
        }
        match self.snapshots.restore_paths(&before, &paths) {
            Err(e) => self.report(&format!("The files could not be restored: {e}"), "err"),
            Ok(done) => {
                if !done.is_empty() {
                    let note =
                        format!("[harness] the user put back their own changes to these files: {}.", names(&done));
                    self.agent.notes.push(note);
                }
                self.report(&format!("Put back {}.", files(done.len())), "dim");
            }
        }
        true
    }

    pub(super) fn undo(&mut self) {
        let _lock = match self.agent.session_lock() {
            Ok(lock) => lock,
            Err(e) => return self.report(&e.to_string(), "err"),
        };
        self.catch_up();
        if let Some(note) = self.snapshots.disabled() {
            return self.report(&note, "warn");
        }
        if self.put_back() {
            return;
        }
        let Some(last) = self.snapshots.last() else { return self.report("Nothing to undo in this session.", "dim") };
        let plan = match self.snapshots.preview_restore_to(s(&last, "commit"), false) {
            Ok(plan) => plan,
            Err(e) => return self.report(&format!("The files could not be restored: {e}"), "err"),
        };
        let changes = plan.changes();
        let title = label(&last);
        if changes.is_empty() {
            if self.recover_files(plan).is_some() {
                let note = format!("No file changes since before “{title}”. /undo again to go further back.");
                self.report(&note, "dim");
            }
            return;
        }
        let mut show = vec![seg(format!("Restore the files to how they were before “{title}”:"), "")];
        for (status, path) in changes.iter().take(30) {
            let name = match status.as_str() {
                "A" => "remove (added)",
                "M" => "restore",
                "D" => "restore (deleted)",
                other => other,
            };
            show.push(seg(format!("\n  {name:<18}"), "dim"));
            show.push(seg(path, ""));
        }
        if changes.len() > 30 {
            show.push(seg(format!("\n  … {} more", changes.len() - 30), "dim"));
        }
        self.renderer.lock().unwrap().info_parts(show);
        if !self.confirm("Undo these changes?", ("No, keep them", ""), ("Yes, restore these files", "")) {
            return self.report("Kept.", "dim");
        }
        let Some(done) = self.recover_files(plan) else { return };
        self.agent.notes.push(format!(
            "[harness] the user undid the file changes made since their message \
            “{}”; these files are back to their earlier state: {}.",
            s(&last, "label"),
            names(&done)
        ));
        let n = files(done.len());
        self.report(&format!("Undone: {n} restored. The model will be told with your next message."), "ok");
    }

    pub(super) fn rewind(&mut self) -> Option<String> {
        let log = self.log.clone()?;
        // A text reply can end before its checkpoint and its message's record are saved.
        snapshots::settle(&self.dir.join("snapshots.json"));
        let _lock = match self.agent.session_lock() {
            Ok(lock) => lock,
            Err(e) => {
                self.report(&e.to_string(), "err");
                return None;
            }
        };
        self.catch_up();
        self.agent.load_transcript_if_edited("between turns");
        self.all_shown(); // an edit made here has just been reported
        let shown: Vec<_> =
            export::timeline(&self.dir).into_iter().filter(|e| e["kind"] == "user" && e["queued"] != true).collect();
        if shown.is_empty() {
            self.report("Nothing to rewind yet.", "dim");
            return None;
        }
        let messages = self.dir.join("messages.json");
        let mut records = snapshots::entries(&messages);
        let at = |i: usize| (i + records.len()).checked_sub(shown.len());
        let firsts: Vec<_> = shown.iter().map(|e| s(e, "text").trim().lines().next().unwrap_or("")).collect();
        let rows = firsts
            .iter()
            .enumerate()
            .map(|(i, first)| {
                let age = at(i)
                    .and_then(|n| records.get(n))
                    .and_then(|r| r["time"].as_f64())
                    .map(tui::ago)
                    .unwrap_or_default();
                (first.to_string(), age)
            })
            .collect();
        let pick = Choices::new("Rewind", rows)
            .initial(shown.len() - 1)
            .subtitle("Go back to before one of your messages: the conversation, the files, or both")
            .pick(&log)?;
        let index = at(pick);
        let record = index.and_then(|i| records.get(i));
        let text = s(&shown[pick], "text");
        let first = firsts[pick];
        let nth = firsts[..pick].iter().filter(|&&f| f == first).count();
        let cut = export::cut_point(&self.agent.items, record, text, nth);
        let plan = record
            .and_then(|r| r["commit"].as_str())
            .filter(|_| self.snapshots.disabled().is_none())
            .and_then(|id| self.snapshots.preview_restore_to(id, true).ok());
        let changes = plan.as_ref().map(Restore::changes).unwrap_or_default();
        let n = files(changes.len());
        let mut options = vec![];
        if !changes.is_empty() && cut.is_some() {
            options.push(("Restore code and conversation", format!("{n} and everything from this message on")));
        }
        if cut.is_some() {
            options.push(("Restore conversation", "keep the files as they are".to_string()))
        }
        if !changes.is_empty() {
            options.push(("Restore code", format!("{n}; keep the conversation")))
        }
        if options.is_empty() {
            self.report(
                "Nothing to restore: the files have not changed since, and a context edit took this message \
                out of the transcript.",
                "dim",
            );
            return None;
        }
        options.push(("Never mind", String::new()));
        let rows = options.iter().map(|(a, b)| (a.to_string(), b.clone())).collect();
        let heading = format!("Rewind to before “{}”", tui::fit(first, 50));
        let what = options[Choices::new(&heading, rows).fixed().pick(&log)?].0;
        let code = what.contains("code");
        let conversation = what.contains("conversation");
        let listing = names(&changes);
        let summary = match (code, conversation) {
            (true, true) => format!("the conversation and {n}"),
            (true, false) => format!("{n}; the conversation stays"),
            (false, true) => "the conversation; the files stay as they are".to_string(),
            _ => return None,
        };
        let mut accepted = None;
        if let Some(items) = self.agent.accepted_items().filter(|_| conversation) {
            accepted = export::accepted_cut(&items, record, text, nth);
            if accepted.is_none() {
                self.report(export::EDIT_WAITS, "err");
                return None;
            }
        }
        if code {
            self.recover_files(plan?)?;
        }
        if conversation {
            let cut = cut?;
            if let Err(e) = self.agent.rewind_to(cut, accepted) {
                self.report(&format!("The conversation could not be restored: {e}"), "err");
                return None;
            }
            self.questions.clear();
            self.agent.meta.insert("status".into(), json!("idle"));
            self.agent.meta.insert("finish_summary".into(), Value::Null);
            self.agent.journal("rewind", json!({"users":pick}));
            self.agent.save_meta();
            records.truncate(index.unwrap_or(0));
            let saved = util::write_json(&messages, &Value::Array(records));
            self.fresh |= cut == 0;
            self.agent.context_est = None;
            if !code && !changes.is_empty() {
                self.agent.notes.push(format!(
                    "[harness] the user rewound the conversation to before one of their messages; \
                    the files kept the changes made after it: {listing}."
                ));
            }
            self.draw_conversation(false, false, true);
            self.all_shown(); // the whole of it: the lock held now is this terminal's own
            if let Err(e) = saved {
                self.report(&format!("Could not update the message index: {e}"), "err")
            }
        } else {
            self.agent.notes.push(format!(
                "[harness] the user put the files back as they were before their message \
                “{}”: {listing}.",
                util::clip(first, 80)
            ));
        }
        self.report(&format!("Rewound to before “{}”: {summary}.", tui::fit(first, 60)), "ok");
        conversation.then(|| text.to_owned())
    }
}
