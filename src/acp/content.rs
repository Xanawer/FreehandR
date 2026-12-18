use super::{string, wire::Output, Error, Result, MAX_BYTES};
use crate::control::{self, Images};
use crate::runtime::images::image_mime;
use crate::util::s;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(super) fn parse(blocks: &Value) -> Result<(String, Images)> {
    let blocks = blocks
        .as_array()
        .filter(|b| !b.is_empty())
        .ok_or(Error::invalid("prompt must be a nonempty list of content blocks."))?;
    let mut texts = vec![];
    let mut images = vec![];
    for block in blocks {
        if !block.is_object() {
            return Err(Error::invalid("Content blocks must be objects."));
        }
        match s(block, "type") {
            "text" => {
                texts.push(block["text"].as_str().ok_or(Error::invalid("Text content must be a string."))?.to_string())
            }
            "resource_link" => texts.push(format!("{}: {}", string(block, "name")?, string(block, "uri")?)),
            "image" | "resource" => {
                let image = block["type"] == "image";
                let r = if image { block } else { &block["resource"] };
                if !r.is_object() {
                    return Err(Error::invalid("resource must be an object."));
                }
                let label = if image { "image" } else { string(r, "uri")? };
                if !image {
                    if let Some(text) = r["text"].as_str() {
                        texts.push(format!("{label}:\n{text}"));
                        continue;
                    }
                }
                let data = STANDARD
                    .decode(string(r, if image { "data" } else { "blob" })?)
                    .map_err(|_| Error::invalid("Invalid base64 content."))?;
                let mime = s(r, "mimeType");
                if mime.starts_with("image/") {
                    if image_mime(&data) != mime {
                        return Err(Error::invalid("Unsupported image format or mismatched MIME type."));
                    }
                    images.push((label.to_string(), data));
                } else if !image {
                    let text = String::from_utf8(data)
                        .map_err(|_| Error::invalid("Binary resources other than images are not supported."))?;
                    texts.push(format!("{label}:\n{text}"));
                } else {
                    return Err(Error::invalid("Image content requires a supported image MIME type."));
                }
            }
            _ => return Err(Error::invalid("Unsupported prompt content type.")),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > control::IMAGES_MAX || text.trim().is_empty() && images.is_empty() {
        return Err(Error::invalid("The prompt is empty or contains too many images (maximum 8)."));
    }
    Ok((text, images))
}

pub(super) struct Updates {
    pub sid: String,
    wire: Output,
    tool: Option<String>,
    output: String,
    output_chars: usize,
}

impl Updates {
    pub fn new(sid: String, wire: Output) -> Self {
        Self { sid, wire, tool: None, output: String::new(), output_chars: 0 }
    }

    fn update(&self, update: Value) {
        self.wire.send(&json!({"jsonrpc":"2.0","method":"session/update",
            "params":{"sessionId":self.sid,"update":update}}));
    }

    pub fn text(&self, kind: &str, text: &str) {
        if !text.is_empty() {
            self.update(json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}));
        }
    }

    fn start(&mut self, event: &Value) {
        self.tool = Some(uuid::Uuid::new_v4().simple().to_string());
        self.output.clear();
        self.output_chars = 0;
        let args = &event["args"];
        let name = s(event, "name");
        let title = args["description"].as_str().filter(|s| !s.is_empty()).unwrap_or(name);
        let kind = if name == "bash" { "execute" } else { "other" };
        self.update(json!({"sessionUpdate":"tool_call","toolCallId":self.tool,"title":title,
            "kind":kind,"status":"in_progress","rawInput":args}));
    }

    fn progress(&self, text: &str, status: &str) {
        if let Some(id) = &self.tool {
            self.update(json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":status,
                "content":[{"type":"content","content":{"type":"text","text":text}}]}));
        }
    }

    pub fn finish(&mut self) {
        if self.tool.is_some() {
            self.progress(&self.output, "failed");
            self.tool = None;
        }
    }

    pub fn event(&mut self, event: Value) {
        match s(&event, "type") {
            "text" => self.text("agent_message_chunk", s(&event, "delta")),
            "reasoning" => self.text("agent_thought_chunk", s(&event, "delta")),
            "retry" | "transport_fallback" => {
                self.text("agent_message_chunk", "\n\n[Retrying the model request; partial output may repeat.]\n\n")
            }
            "tool_start" => self.start(&event),
            "tool_output" if self.tool.is_some() => {
                let left = control::OUTPUT_MAX.saturating_sub(self.output_chars);
                if left > 0 {
                    let delta = s(&event, "delta");
                    let added = if delta.is_ascii() {
                        let take = delta.len().min(left);
                        self.output.push_str(&delta[..take]);
                        take
                    } else {
                        let mut count = 0;
                        let mut byte_end = 0;
                        for (i, c) in delta.char_indices() {
                            if count == left {
                                break;
                            }
                            byte_end = i + c.len_utf8();
                            count += 1;
                        }
                        self.output.push_str(&delta[..byte_end]);
                        count
                    };
                    self.output_chars += added;
                    if added > 0 {
                        self.progress(&self.output, "in_progress");
                    }
                }
            }
            "tool_end" | "tool" => {
                if event["type"] == "tool" {
                    self.start(&event)
                }
                self.progress(s(&event, "output"), if event["ok"] == true { "completed" } else { "failed" });
                self.tool = None;
            }
            _ => {}
        }
    }

    fn picture(&self, dir: &Path, name: &str) {
        let folder = dir.join("images");
        if !folder.symlink_metadata().is_ok_and(|m| m.is_dir()) || name.contains('/') {
            return;
        }
        let path = folder.join(name);
        let Ok(meta) = path.symlink_metadata() else { return };
        if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
            return;
        }
        let Ok(file) = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path) else { return };
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > MAX_BYTES {
            return;
        }
        let mime = image_mime(&bytes);
        if !mime.is_empty() {
            self.update(json!({"sessionUpdate":"user_message_chunk",
                "content":{"type":"image","mimeType":mime,"data":STANDARD.encode(bytes)}}));
        }
    }

    pub fn replay(&mut self, dir: &Path) {
        for e in control::history(dir) {
            match s(&e, "type") {
                "user" => {
                    self.text("user_message_chunk", s(&e, "text"));
                    for name in e["pictures"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                        self.picture(dir, name);
                    }
                }
                "assistant" => self.text("agent_message_chunk", s(&e, "text")),
                "thought" => self.text("agent_thought_chunk", s(&e, "text")),
                "tool" => self.event(e),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_empty_and_non_utf8_context_and_checks_image_count() {
        assert!(parse(&json!([{"type":"text","text":" "}])).is_err());
        assert!(parse(&json!([{"type":"resource","resource":{"uri":"u","blob":"/w=="}}])).is_err());
        let img = json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="});
        assert!(parse(&Value::Array(vec![img.clone(); 8])).is_ok());
        assert!(parse(&Value::Array(vec![img; 9])).is_err());
        let link = json!({"type":"resource_link","uri":"file:///a","name":"A"});
        let emb = json!({"type":"resource","resource":{"uri":"u","blob":"aGk="}});
        assert_eq!(parse(&json!([link, emb])).unwrap().0, "A: file:///a\n\nu:\nhi");
    }
}
