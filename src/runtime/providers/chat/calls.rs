//! Assemble the tool calls of a streamed Chat reply. Services differ: some leave out `index`, send null, or give
//! every call the same one. A piece that could belong to two calls is an error, never a guess.
use super::super::CallError;
use crate::util::truthy;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Tool-call IDs already in the transcript, so that a made-up ID never repeats one.
pub(super) fn used_ids(items: &[Value]) -> HashSet<String> {
    items
        .iter()
        .filter(|item| item["role"] == "assistant")
        .filter_map(|item| item["tool_calls"].as_array())
        .flatten()
        .filter_map(id_of)
        .collect()
}

fn id_of(call: &Value) -> Option<String> {
    call["id"].as_str().filter(|id| !id.is_empty()).map(str::to_string)
}

/// Give each call without an ID a unique one (`call_N`).
pub(super) fn fill_ids(calls: &mut [Value], used: &HashSet<String>) {
    let mut seen: HashSet<String> = used.iter().cloned().chain(calls.iter().filter_map(id_of)).collect();
    for (n, call) in calls.iter_mut().enumerate() {
        if id_of(call).is_none() && call.is_object() {
            let id = (n..).map(|k| format!("call_{k}")).find(|id| !seen.contains(id)).unwrap();
            call["id"] = json!(id);
            seen.insert(id);
        }
    }
}

struct Slot {
    index: i64,
    call: Value,
}

impl Slot {
    fn text(&self, key: &str) -> &str {
        self.call["function"][key].as_str().unwrap_or_default()
    }

    fn complete(&self) -> bool {
        serde_json::from_str::<Value>(self.text("arguments")).is_ok()
    }
}

#[derive(Default)]
pub(super) struct Assembler {
    slots: Vec<Slot>,
    by_index: HashMap<i64, usize>,
    /// Every call that a piece with this index went to. A service can move a call to another index.
    seen_at: HashMap<i64, BTreeSet<usize>>,
    by_id: HashMap<String, usize>,
    reused: HashSet<i64>,
    last: Option<usize>,
}

impl Assembler {
    fn open(&mut self, index: Option<i64>, id: Option<&str>) -> usize {
        let next = || self.slots.iter().map(|s| s.index).max().map_or(0, |n| n.saturating_add(1));
        let place = index.unwrap_or_else(next);
        let call = json!({"id": null, "type": "function", "function": {"name": "", "arguments": ""}});
        self.slots.push(Slot { index: place, call });
        let slot = self.slots.len() - 1;
        if let Some(index) = index {
            self.by_index.insert(index, slot);
        }
        if let Some(id) = id {
            self.by_id.insert(id.into(), slot);
        }
        slot
    }

    fn pick(&mut self, index: Option<i64>, id: Option<&str>, name: &str) -> Result<usize, CallError> {
        // A continuation without an ID must not complete a different parallel command by accident.
        if id.is_none() && self.slots.len() > 1 && index.is_none_or(|i| self.reused.contains(&i)) {
            let here = |n: &usize| index.is_none_or(|i| self.seen_at.get(&i).is_some_and(|seen| seen.contains(n)));
            let mut pending = (0..self.slots.len()).filter(|n| here(n) && !self.slots[*n].complete());
            match (pending.next(), pending.next()) {
                (Some(_), Some(_)) => {
                    let problem = "ambiguous tool-call continuation without a unique index or ID";
                    return Err(CallError::StreamInterrupted(problem.into()));
                }
                (Some(slot), None) => return Ok(slot),
                _ => {}
            }
        }
        let known = id.and_then(|id| self.by_id.get(id).copied());
        if let Some(index) = index {
            let Some(&slot) = self.by_index.get(&index) else {
                if let Some(slot) = known {
                    self.by_index.insert(index, slot);
                    return Ok(slot);
                }
                return Ok(self.open(Some(index), id));
            };
            let Some(id) = id else { return Ok(slot) };
            if id_of(&self.slots[slot].call).is_some_and(|own| own != id) {
                // The same index with another ID is a separate call.
                self.reused.insert(index);
                let slot = known.unwrap_or_else(|| self.open(Some(index), Some(id)));
                self.by_index.insert(index, slot);
                return Ok(slot);
            }
            self.by_id.insert(id.into(), slot);
            return Ok(slot);
        }
        if let Some(id) = id {
            if let Some(slot) = known {
                return Ok(slot);
            }
            if let Some(last) = self.last.filter(|n| name.is_empty() && self.slots[*n].call["id"].is_null()) {
                self.by_id.insert(id.into(), last);
                return Ok(last);
            }
            return Ok(self.open(None, Some(id)));
        }
        Ok(match self.last {
            // Without an index or an ID, a new name after complete arguments starts a new call.
            Some(n) if name.is_empty() || self.slots[n].text("name").is_empty() || !self.slots[n].complete() => n,
            _ => self.open(None, None),
        })
    }

    pub fn add(&mut self, piece: &Value) -> Result<(), CallError> {
        let Some(fields) = piece.as_object() else { return Ok(()) };
        let index = match &piece["index"] {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        };
        let id = id_of(piece);
        let name = piece["function"]["name"].as_str().unwrap_or_default();
        let slot = self.pick(index, id.as_deref(), name)?;
        if let Some(index) = index {
            self.seen_at.entry(index).or_default().insert(slot);
        }
        self.last = Some(slot);
        let call = &mut self.slots[slot].call;
        if let Some(id) = id {
            call["id"] = json!(id);
        }
        for key in ["name", "arguments"] {
            if let (Some(add), Value::String(text)) = (piece["function"][key].as_str(), &mut call["function"][key]) {
                text.push_str(add);
            }
        }
        // Keep vendor tool-call fields (e.g. Gemini `extra_content.google.thought_signature`).
        for (key, value) in fields {
            if ["index", "id", "type", "function"].contains(&key.as_str()) || value.is_null() {
                continue;
            }
            match (value, call.get_mut(key)) {
                (Value::Object(new), Some(Value::Object(old))) => {
                    old.extend(new.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
                _ => call[key] = value.clone(),
            }
        }
        Ok(())
    }

    pub fn finish(mut self, used: &HashSet<String>) -> Vec<Value> {
        self.slots.sort_by_key(|s| s.index); // stable: calls that share an index keep their order
        let mut calls: Vec<Value> = self.slots.into_iter().map(|s| s.call).collect();
        fill_ids(&mut calls, used);
        debug_assert!(calls.iter().all(|c| truthy(c.get("id"))));
        calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(pieces: &[Value]) -> Result<Vec<(String, String, String)>, CallError> {
        let mut calls = Assembler::default();
        for piece in pieces {
            calls.add(piece)?;
        }
        let text = |v: &Value| v.as_str().unwrap().to_string();
        let row = |c: &Value| (text(&c["id"]), text(&c["function"]["name"]), text(&c["function"]["arguments"]));
        Ok(calls.finish(&HashSet::from(["call_0".to_string()])).iter().map(row).collect())
    }

    fn piece(index: Value, id: Value, name: &str, arguments: &str) -> Value {
        json!({"index": index, "id": id, "function": {"name": name, "arguments": arguments}})
    }

    fn row(id: &str, arguments: &str) -> (String, String, String) {
        (id.into(), "bash".into(), arguments.into())
    }

    #[test]
    fn calls_are_told_apart_by_index_id_or_a_new_name() {
        let null = Value::Null;
        // one index for every call, as an older Ollama sends them
        let same = [piece(json!(0), json!("a"), "bash", "{\"n\":1}"), piece(json!(0), json!("b"), "bash", "{\"n\":2}")];
        assert_eq!(run(&same).unwrap(), [row("a", "{\"n\":1}"), row("b", "{\"n\":2}")]);
        // neither an index nor an ID: made-up IDs do not repeat one of the transcript
        let bare = [
            piece(null.clone(), null.clone(), "bash", "{\"n\""),
            piece(null.clone(), null.clone(), "", ":1}"),
            piece(null.clone(), null.clone(), "bash", "{\"n\":2}"),
        ];
        assert_eq!(run(&bare).unwrap(), [row("call_1", "{\"n\":1}"), row("call_2", "{\"n\":2}")]);
        // the ID comes after the name
        let late = [piece(null.clone(), null.clone(), "bash", "{"), piece(null.clone(), json!("x"), "", "}")];
        assert_eq!(run(&late).unwrap(), [row("x", "{}")]);
        // well-formed parallel calls, interleaved
        let usual = [
            piece(json!(1), json!("b"), "bash", "{\"n\""),
            piece(json!(0), json!("a"), "bash", "{\"n\""),
            piece(json!(1), null.clone(), "", ":2}"),
            piece(json!(0), null, "", ":1}"),
        ];
        assert_eq!(run(&usual).unwrap(), [row("a", "{\"n\":1}"), row("b", "{\"n\":2}")]);
    }

    #[test]
    fn a_piece_that_could_complete_two_commands_is_refused() {
        // The second call began at an index of its own and then moved to the first one's.
        let moved = [
            piece(json!(0), json!("a"), "bash", "{\"command\":\"touch A"),
            piece(json!(1), json!("b"), "bash", ""),
            piece(json!(0), json!("b"), "", "{\"command\":\"touch B"),
            piece(json!(0), Value::Null, "", "_end\"}"),
        ];
        assert!(matches!(run(&moved), Err(CallError::StreamInterrupted(_))));
        for index in [Value::Null, json!(0)] {
            let open = [
                piece(index.clone(), json!("a"), "bash", "{\"command\":\"rm "),
                piece(index.clone(), json!("b"), "bash", "{\"command\":\"ls "),
                piece(index, Value::Null, "", "x\"}"),
            ];
            assert!(matches!(run(&open), Err(CallError::StreamInterrupted(_))));
        }
    }
}
