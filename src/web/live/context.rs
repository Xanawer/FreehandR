//! Summaries for the context inspector. Keep image data and opaque reasoning out of previews.
use super::*;

fn count_image_markers(v: &Value) -> usize {
    match v {
        Value::String(s) => usize::from(s == "input_image" || s == "image"),
        Value::Array(items) => items.iter().map(count_image_markers).sum(),
        Value::Object(map) => {
            map.iter().map(|(k, val)| usize::from(k == "input_image" || k == "image") + count_image_markers(val)).sum()
        }
        _ => 0,
    }
}

fn item_summary(item: &Value) -> Value {
    let chars = pyjson::char_len(item, pyjson::UNICODE);
    let images = if chars < 5_000_000 { count_image_markers(item) } else { 0 };
    let (role, typ) = (s(item, "role"), s(item, "type"));
    let content = &item["content"];
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    let has = |t: &str| blocks.iter().any(|b| b["type"] == t);
    let mut kind = if typ == "reasoning"
        || (has("thinking") || has("redacted_thinking")) && !has("text") && !has("tool_use")
    {
        "reasoning"
    } else if typ == "function_call" || role == "assistant" && (util::truthy(item.get("tool_calls")) || has("tool_use"))
    {
        "call"
    } else if typ == "function_call_output" || role == "tool" || has("tool_result") {
        "result"
    } else if matches!(role, "user" | "assistant") {
        role
    } else {
        "note"
    };
    let mut texts = vec![content.as_str().unwrap_or_default()];
    for block in blocks {
        if let Some(text) =
            [s(block, "text"), s(block, "content"), s(&block["input"], "command")].into_iter().find(|x| !x.is_empty())
        {
            texts.push(text);
        }
    }
    texts.push(s(item, "output"));
    texts.extend(item["summary"].as_array().into_iter().flatten().map(|p| s(p, "text")));
    let args;
    if typ == "function_call" {
        let raw = s(item, "arguments");
        args = serde_json::from_str::<Value>(raw).unwrap_or_default();
        let cmd = s(&args, "command");
        texts.push(if cmd.is_empty() { raw } else { cmd });
    }
    for call in item["tool_calls"].as_array().into_iter().flatten() {
        texts.push(s(&call["function"], "arguments"));
    }
    let preview = util::clip(&texts.join(" ").split_whitespace().collect::<Vec<_>>().join(" "), 160);
    if kind == "user" && preview.starts_with("[harness]") {
        kind = "note";
    }
    json!({"kind":kind,"chars":chars,"preview":preview,"images":images})
}

impl Conversation {
    pub fn context(&self) -> Value {
        let path = self.dir.join("transcript.json");
        let (tokens, window, rows) = {
            let v = self.inner.lock().unwrap();
            let tokens = v.meta.get("last_context_tokens").and_then(Value::as_u64).unwrap_or_default();
            let window = v.cfg.get("context_window").cloned();
            let rows = v.session.as_ref().map(|session| session.agent.items.iter().map(item_summary).collect());
            (tokens, window, rows)
        };
        let rows = rows.unwrap_or_else(|| read_items(&path));
        summarize(&path, rows, tokens, window)
    }
}

fn read_items(path: &Path) -> Vec<Value> {
    let data = util::read_json(path).unwrap_or_default();
    data.get("items").unwrap_or(&data).as_array().into_iter().flatten().map(item_summary).collect()
}

#[cfg(feature = "gui")]
pub(crate) fn saved_context(dir: &Path) -> Value {
    let meta = util::read_json(&dir.join(".state/meta.json")).unwrap_or_default();
    let cfg = util::read_json(&dir.join("config.json")).unwrap_or_default();
    let tokens = meta["last_context_tokens"].as_u64().unwrap_or_default();
    let path = dir.join("transcript.json");
    summarize(&path, read_items(&path), tokens, cfg.get("context_window").cloned())
}

fn summarize(path: &Path, mut rows: Vec<Value>, tokens: u64, window: Option<Value>) -> Value {
    let total = rows.iter().filter_map(|v| v["chars"].as_f64()).sum::<f64>().max(1.);
    let per = if tokens == 0 { 0.25 } else { tokens as f64 / total };
    for row in &mut rows {
        row["tokens"] = json!((row["chars"].as_f64().unwrap_or_default() * per).round_ties_even() as u64);
    }
    json!({"items":rows,"tokens":tokens,"window":window,"path":path})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn previews_cover_all_transcript_formats_without_showing_image_bytes() {
        let input = json!({"role":"user","content":[{"type":"input_text","text":"hello\n世界"},
                            {"type":"input_image","image_url":"hidden"}]});
        let summary = item_summary(&input);
        assert_eq!(summary["preview"], "hello 世界");
        assert_eq!(summary["images"], 1);
        assert_eq!(item_summary(&json!({"role":"user","content":"[harness] context"}))["kind"], "note");
        let call = json!({"role":"assistant","content":[{"type":"tool_use","input":{"command":"pwd"}}]});
        assert_eq!(item_summary(&call)["preview"], "pwd");
        assert_eq!(item_summary(&call)["kind"], "call");
        assert_eq!(item_summary(&json!({"role":"tool","content":"hello"}))["kind"], "result");
        assert_eq!(item_summary(&json!({"content":[{"type":"redacted_thinking"}]}))["kind"], "reasoning");
        let tricky = json!({
            "role": "user",
            "content": [
                {"type": "input_text", "text": "line1\nline2\t\"quoted\" \\ \"input_image\" 🦀 世界 \u{0007}"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                {"type": "image", "source": {"data": "BBBB"}},
                {"num": -42, "float": 3.5, "ok": true, "nil": null}
            ]
        });
        let raw = pyjson::to_string(&tricky, pyjson::UNICODE);
        assert_eq!(pyjson::char_len(&tricky, pyjson::UNICODE), raw.chars().count());
        assert_eq!(
            count_image_markers(&tricky),
            raw.matches("\"input_image\"").count() + raw.matches("\"image\"").count()
        );
    }
}
