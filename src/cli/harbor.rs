//! Prepare a Harbor trial inside its task container. Keep the benchmark defaults tied to this
//! binary's runtime and embedded prompt, even if a different Freehand is installed on the host.
use super::*;
use crate::{pyjson, util::s};
use std::io::{self, Write};

fn coerce(raw: &Value, like: &Value) -> io::Result<Value> {
    let value = match raw {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        _ => raw.to_string(),
    };
    let lower = value.to_ascii_lowercase();
    let yes = matches!(lower.as_str(), "1" | "true" | "yes" | "on");
    if like.is_boolean() || (like == "auto" && (yes || matches!(lower.as_str(), "0" | "false" | "no" | "off"))) {
        return Ok(json!(yes));
    }
    if like.is_object() || like.is_array() {
        return serde_json::from_str(&value).map_err(|_| io::Error::other("expected JSON"));
    }
    if like.is_null() || like.is_number() {
        if matches!(lower.as_str(), "null" | "none") {
            return Ok(Value::Null);
        }
        if value.contains('.') {
            if let Ok(n) = value.trim().parse::<f64>() {
                return Ok(json!(n));
            }
        } else if let Ok(n) = value.trim().parse::<i64>() {
            return Ok(json!(n));
        }
        if raw.is_array() || raw.is_object() {
            return Ok(raw.clone());
        }
    }
    Ok(Value::String(value))
}

fn config(request: &Value) -> io::Result<Value> {
    let mut cfg = Value::Object(agent::default_config());
    cfg["stream"] = json!(false);
    cfg["prompt_cache_key"] = json!(false);
    cfg["auth"] = json!("api_key");
    let model = s(request, "model");
    if !model.is_empty() {
        cfg["model"] = json!(model.split_once('/').map_or(model, |(_, name)| name));
    }
    if let Some(options) = request.get("overrides") {
        for (key, raw) in options.as_object().ok_or_else(|| io::Error::other("expected an options object"))? {
            if key == "_doc" || cfg.get(key).is_none() {
                eprintln!("freehand: ignoring unknown agent kwarg {}", util::clean(key));
                continue;
            }
            if key == "pricing_per_token" {
                // The default is null, which does not say that an object is wanted.
                let prices = raw.as_str().map_or(Ok(raw.clone()), serde_json::from_str);
                cfg[key] = prices
                    .ok()
                    .filter(|v| v.is_object() || v.is_null())
                    .ok_or_else(|| io::Error::other("invalid pricing_per_token: it must be a JSON object or null"))?;
                continue;
            }
            cfg[key] = coerce(raw, &cfg[key]).map_err(|e| io::Error::other(format!("invalid {key}: {e}")))?;
        }
    }
    Ok(cfg)
}

fn stage(root: &Path, request: Value) -> io::Result<()> {
    let cfg = config(&request)?;
    let user = request["user"].as_str().unwrap_or("an unknown user");
    let instruction = request["instruction"].as_str().ok_or_else(|| io::Error::other("missing task"))?;
    let note = format!("<environment>\ncwd: /app (the task's container; you are {user})\n</environment>\n\n");
    let task = format!("{note}{}\n", instruction.trim());
    let options = pyjson::to_string(&cfg, pyjson::FILE_ASCII) + "\n";
    let files = [("config.json", options.as_str()), ("task.md", &task), ("prompt.md", session::PROMPT)];
    let _guard = util::FileLock::directory(root)?;
    if files.iter().any(|(name, _)| root.join(name).exists())
        || root.join("transcript.json").exists()
        || root.join(".state/meta.json").exists()
    {
        return Err(io::Error::other("the session already exists"));
    }
    for (name, data) in files {
        std::fs::File::create_new(root.join(name))?.write_all(data.as_bytes())?;
    }
    Ok(())
}

pub(super) fn prepare() -> i32 {
    let Some(root) = std::env::var_os("FREEHAND_SESSION").filter(|v| !v.is_empty()) else {
        eprintln!("freehand: set FREEHAND_SESSION to the new trial directory");
        return 2;
    };
    let input = serde_json::from_reader(io::stdin().lock()).map_err(|_| io::Error::other("invalid trial JSON"));
    match input.and_then(|v| stage(Path::new(&root), v)) {
        Ok(()) => {
            println!("{VERSION}");
            0
        }
        Err(e) => {
            eprintln!("freehand: cannot prepare the Harbor trial: {e}");
            2
        }
    }
}
