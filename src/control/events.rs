use super::Listener;
use crate::runtime::agent::{thousands, Observer};
use crate::{
    export, inputs, questions, render,
    util::{s, truthy},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub(crate) const OUTPUT_MAX: usize = 20_000;

pub(crate) fn clip(text: &str) -> String {
    if text.len() <= OUTPUT_MAX {
        return text.to_string();
    }
    let n = if text.is_ascii() { text.len() } else { text.chars().count() };
    if n <= OUTPUT_MAX {
        return text.to_string();
    }
    let half = OUTPUT_MAX / 2;
    let (start, end) = if text.is_ascii() {
        (&text[..half], &text[text.len() - half..])
    } else {
        let s_end = text.char_indices().nth(half).map_or(text.len(), |(i, _)| i);
        let e_start = text.char_indices().rev().nth(half - 1).map_or(0, |(i, _)| i);
        (&text[..s_end], &text[e_start..])
    };
    format!("{start}\n… {} characters …\n{end}", thousands((n - OUTPUT_MAX) as i64))
}

fn edit(data: &Value, you: bool) -> Value {
    if let Some(viewed) = data["viewed"].as_array().filter(|v| !v.is_empty()) {
        return json!({"type":"context_edit","viewed":true,"note":render::viewed_note(viewed)});
    }
    json!({"type":"context_edit","you":you,"note":render::edit_note(data),
        "tokens_before":data["tokens_before"],"tokens_after":data["tokens_after_est"]})
}

fn tool(outputs: &export::OutputReader, e: &Value) -> Value {
    let result = &e["result"];
    let done = truthy(Some(result));
    let args = e["args"].get("_truncated").map_or_else(|| e["args"].clone(), |c| json!({"command":c}));
    let mut item = json!({"type":"tool","name":e["kind"],"args":args,"done":done,"ok":true,"status":"",
        "at":result["ts"]});
    if !done {
        item["ok"] = json!(false);
        item["status"] = json!(if e["stopped"] == true { "stopped" } else { "no result" });
    } else if e["kind"] == questions::TOOL {
        let result = s(result, "result");
        let (status, output) = questions::receipt(result);
        item["status"] = json!(status);
        item["output"] = json!(clip(&output));
        item["answers"] = json!(questions::answered(result));
        item["request"] = json!(questions::pending_id(result));
        item["asked_at"] = e["called"].clone(); // the wait for an answer is not the model's work
    } else if e["kind"] == "bash" {
        let took = format!("{:.1}s", result["duration_s"].as_f64().unwrap_or_default());
        let killed = truthy(result.get("killed"));
        let ok = result["exit_code"] == 0 && !killed;
        // Wait to disk-clip until the body exceeds OUTPUT_MAX * 4 bytes so multi-byte UTF-8 under OUTPUT_MAX chars
        // is never prematurely clipped.
        let (raw, already_clipped) = outputs.bash_output_clipped_flag(e, OUTPUT_MAX * 4, OUTPUT_MAX / 2);
        let trimmed = raw.trim_end_matches('\n');
        item["output"] = json!(if already_clipped { trimmed.to_owned() } else { clip(trimmed) });
        item["ok"] = json!(ok);
        item["status"] = json!(if killed {
            format!("killed after {took}")
        } else if ok {
            took
        } else {
            format!("exit {} · {took}", result["exit_code"])
        });
    }
    item
}

/// Match pictures before filtering out rewound turns. A rewind preserves the old files for branch replay.
pub(crate) fn history(dir: &Path) -> Vec<Value> {
    page(dir, export::journal(dir), 0, 0)
}

/// A part of the journal that `first` turns and `images` attached images come before.
pub(super) fn page(dir: &Path, journal: Vec<Value>, first: usize, images: usize) -> Vec<Value> {
    let (events, pictures) = export::active_page(dir, journal, first, images);
    let (events, mut pictures) = (export::timeline_from(dir, events), pictures.into_iter());
    let outputs = export::OutputReader::new(dir);
    let mut out: Vec<Value> = Vec::with_capacity(events.len());
    let mut asked = first;
    for e in events {
        let at = &e["ts"];
        let event = match s(&e, "kind") {
            "user" => {
                let pictures = pictures
                    .next()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                    .collect::<Vec<_>>();
                let mut item = json!({"type":"user","text":e["text"],"queued":e["queued"],"at":at,
                    "images":e["images"],"pictures":pictures});
                if e["queued"] != true {
                    item["n"] = json!(asked);
                    asked += 1
                }
                item
            }
            "shared" => json!({"type":"shared","text":clip(s(&e,"text"))}),
            "assistant" | "reasoning" => {
                let kind = if e["kind"] == "reasoning" { "thought" } else { "assistant" };
                let mut item = json!({"type":kind,"text":e["text"],"at":at});
                if kind == "assistant" {
                    item["turn"] = e["turn"].clone();
                }
                item
            }
            "finish" => json!({"type":"finish","summary":e["summary"],"at":at}),
            "edit" => edit(&e, e["you"] == true),
            "compaction" | "compaction_failed" => json!({"type":"compaction","note":render::compaction_note(&e)}),
            "interrupt" => {
                if let Some(last) = out.last_mut().filter(|v| v["type"] == "assistant") {
                    last["cut"] = json!(true);
                }
                json!({"type":"interrupt","at":at})
            }
            "refusal" => json!({"type":"turn_end","status":"stopped_refusal","summary":""}),
            "turn_end" => json!({"type":"turn_end","status":e["status"],"summary":e["summary"],"at":at,
                "turn":e["turn"]}),
            "turn_resume" => json!({"type":"turn_resume","at":at}),
            "changes" => json!({"type":"changes","files":e["files"],"commit":e["commit"],"to":e["to"]}),
            "bash" | "apply_patch" | "view_image" | questions::TOOL => tool(&outputs, &e),
            _ => continue,
        };
        out.push(event);
    }
    out
}

struct Tail(mpsc::Sender<()>, Option<JoinHandle<()>>);
impl Drop for Tail {
    fn drop(&mut self) {
        let _ = self.0.send(());
        if let Some(handle) = self.1.take() {
            let _ = handle.join();
        }
    }
}

fn follow(path: PathBuf, command: &str, emit: Listener) -> Tail {
    let (stop, done) = mpsc::channel();
    let offset = command.len() + 3;
    let handle = thread::spawn(move || {
        let mut file = None;
        let mut n = 0;
        let mut pending = vec![];
        while n < OUTPUT_MAX && done.recv_timeout(Duration::from_millis(200)) == Err(mpsc::RecvTimeoutError::Timeout) {
            if file.is_none() {
                if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    continue;
                }
                let Ok(mut f) = std::fs::File::open(&path) else { continue };
                if std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(offset as u64)).is_err() {
                    break;
                }
                file = Some(f);
            }
            if file.as_mut().unwrap().take((OUTPUT_MAX * 4) as u64).read_to_end(&mut pending).is_err() {
                break;
            }
            let end = match std::str::from_utf8(&pending) {
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                _ => pending.len(),
            };
            if end == 0 {
                continue;
            }
            let delta = String::from_utf8_lossy(&pending[..end]).chars().take(OUTPUT_MAX - n).collect::<String>();
            n += delta.chars().count();
            emit(json!({"type":"tool_output","delta":delta}));
            pending.drain(..end);
        }
    });
    Tail(stop, Some(handle))
}

fn finished(data: &Value) -> Value {
    let result = s(data, "result");
    let (mut output, mut ok, mut status) = (result, true, String::new());
    if data["name"] == "bash" {
        let (body, tail) = result.rsplit_once('\n').unwrap_or(("", result));
        if tail.starts_with('[') {
            output = body;
            ok = tail.starts_with("[exit 0");
            status = tail.trim_matches(['[', ']']).split(", ").skip(usize::from(ok)).collect::<Vec<_>>().join(" · ");
        } else {
            ok = false;
            status = "not run".into();
        }
    }
    if data["name"] == questions::TOOL {
        let (status, output) = questions::receipt(result);
        return json!({"type":"tool_end","name":questions::TOOL,"output":clip(&output),"ok":!status.is_empty(),
            "status":status,"answers":questions::answered(result),"request":questions::pending_id(result)});
    }
    json!({"type":"tool_end","name":data["name"],"output":clip(output),"ok":ok,"status":status})
}

pub(crate) fn store_queued(dir: &Path, data: &Value) -> Vec<PathBuf> {
    data["images"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            let (_, payload) = s(part, "image_url").split_once(',')?;
            inputs::store_image(dir, &STANDARD.decode(payload).ok()?).ok()
        })
        .collect()
}

pub(super) fn observer(dir: PathBuf, emit: Listener) -> Observer {
    let mut tail = None;
    let mut retry = false;
    Box::new(move |kind, data| {
        let event = match kind {
            "model_call" => json!({"type":"model_call","turn":data["turn"]}),
            "stream" => {
                if retry {
                    retry = false;
                    emit(json!({"type":"retry_end"}));
                }
                match s(data, "event") {
                    "response.output_text.delta" => json!({"type":"text","delta":data["data"]["delta"]}),
                    "response.reasoning_summary_text.delta" => {
                        json!({"type":"reasoning","delta":data["data"]["delta"]})
                    }
                    "response.output_item.done" | "response.completed" | "response.reasoning_summary_part.done" => {
                        json!({"type":"block_end"})
                    }
                    _ => return,
                }
            }
            "tool_start" => {
                emit(json!({"type":"tool_start","name":data["name"],"args":data["args"]}));
                if data["name"] == "bash" {
                    tail = Some(follow(s(data, "output").into(), s(&data["args"], "command"), emit.clone()));
                }
                return;
            }
            "tool_end" => {
                tail.take();
                finished(data)
            }
            "turn_resume" => {
                retry = true;
                json!({"type":kind})
            }
            "compaction_start" => json!({"type":kind}),
            "compaction" | "compaction_failed" => {
                json!({"type":"compaction","note":render::compaction_note(data),
                    "tokens_after":data["estimated_tokens_after"]})
            }
            "usage" => json!({"type":kind,"used":data["last_context_tokens"],"meta":data}),
            "transcript_edit" => edit(data, data["when"] == "between turns"),
            "delivered" => {
                let pictures = store_queued(&dir, data)
                    .into_iter()
                    .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .collect::<Vec<_>>();
                json!({"type":"user","text":data["text"],"queued":true,"images":pictures.len(),"pictures":pictures})
            }
            "retry" | "transport_fallback" => {
                retry = kind == "retry";
                let mut ev = data.clone();
                ev["type"] = json!(kind);
                ev
            }
            _ => return,
        };
        emit(event)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_bash_history_clips_in_one_stage_and_preserves_true_omission_count() {
        let dir = tempfile::tempdir().unwrap();
        let out_dir = dir.path().join("log/outputs");
        std::fs::create_dir_all(&out_dir).unwrap();
        let out_path = out_dir.join("0001.txt");
        let mut content = String::from("$ big_cmd\n");
        for i in 0..8_000 {
            content.push_str(&format!("line-{i:05}: 0123456789abcdef0123456789abcdef\n"));
        }
        std::fs::write(&out_path, &content).unwrap();
        let event = json!({
            "kind": "bash",
            "args": {"command": "big_cmd"},
            "result": {"output": out_path.to_string_lossy(), "exit_code": 0, "duration_s": 0.2},
        });
        let outputs = export::OutputReader::new(dir.path());
        let item = tool(&outputs, &event);
        let text = item["output"].as_str().unwrap();
        assert!(text.starts_with("line-00000:"), "missing head");
        assert!(text.ends_with("line-07999: 0123456789abcdef0123456789abcdef"), "missing tail");
        assert!(!text.contains("characters …"), "must not double-clip already clipped output");
        let start = text.find("… (").unwrap() + "… (".len();
        let end = text[start..].find(" bytes omitted)").unwrap() + start;
        let omitted: usize = text[start..end].parse().unwrap();
        assert!(omitted > 300_000, "omission count should reflect original file (~340 KiB), got {omitted}");

        // Multi-byte UTF-8 output under OUTPUT_MAX characters (9,000 CJK chars = 27,000 bytes) must stay unclipped.
        let cjk_path = out_dir.join("0002.txt");
        let cjk_body = "界".repeat(9_000);
        std::fs::write(&cjk_path, format!("$ cjk_cmd\n{cjk_body}\n")).unwrap();
        let cjk_event = json!({
            "kind": "bash",
            "args": {"command": "cjk_cmd"},
            "result": {"output": cjk_path.to_string_lossy(), "exit_code": 0, "duration_s": 0.1},
        });
        let cjk_item = tool(&outputs, &cjk_event);
        assert_eq!(cjk_item["output"].as_str().unwrap(), cjk_body);
    }
}
