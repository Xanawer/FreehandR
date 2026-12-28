//! Print the tool specs and the default config as JSON, to compare them with the Python Freehand (see AGENTS.md).
fn main() {
    let specs = freehand::runtime::agent::tool_specs("root", true);
    let cfg = serde_json::Value::Object(freehand::runtime::agent::default_config());
    println!("{}", serde_json::json!({"tools": specs, "config": cfg}));
}
