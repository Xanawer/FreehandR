//! Read synthetic service fixtures from scripts/provider_parity.py. No transport or sign-in is involved.
use freehand::runtime::providers::{anthropic::Anthropic, chat::Chat, convert, responses::Responses, Request};
use serde_json::{json, Value};
use std::io::{self, BufRead};

fn evaluate(case: Value) -> Value {
    let cfg = case["cfg"].as_object().unwrap();
    let items = case["items"].as_array().unwrap();
    let request = Request {
        cfg,
        prompt: case["prompt"].as_str().unwrap(),
        items,
        tools: case["tools"].as_array().unwrap(),
        session_id: case["meta"]["session_id"].as_str().unwrap(),
        request_ends: &mut vec![],
        no_stream_options: &mut (case["_no_stream_options"] == true),
        summary: false,
        cache_wire: &mut None,
    };
    match case["op"].as_str().unwrap() {
        "chat" => Value::Object(Chat.body(&request)),
        "responses" => Value::Object(Responses.body(&request, case["plan"] == true)),
        "anthropic" => Value::Object(Anthropic::params(&request)),
        "convert" => json!(convert::convert(items, case["src"].as_str().unwrap(), case["dst"].as_str().unwrap())),
        _ => panic!("unknown fixture"),
    }
}

fn main() -> io::Result<()> {
    for line in io::stdin().lock().lines() {
        let result = evaluate(serde_json::from_str(&line?)?);
        println!("{}", freehand::pyjson::dumps(&result));
    }
    Ok(())
}
