//! Model catalog, effort fitting and the CLI boundary. No requests leave the test server.
mod common;
use common::*;
use freehand::util;
use serde_json::json;
use std::path::Path;
use std::process::Command;

fn cli(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_freehand"));
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("FREEHAND_HOME", home)
        .current_dir(home);
    c
}

#[test]
fn help_describes_the_picker_and_both_fork_flags() {
    let home = tempfile::tempdir().unwrap();
    let out = cli(home.path()).arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8(out.stdout).unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(help.contains("--fork-session"));
    assert!(help.contains("pick one from this directory"));
}

#[test]
fn reject_empty_chat_routing_options_before_creating_a_session() {
    for (base, model) in [("", "example"), ("http://127.0.0.1:1", ""), ("", "")] {
        let home = tempfile::tempdir().unwrap();
        let settings = json!({"api_base":"http://127.0.0.1:1","model":"saved-model"});
        util::write_json(&home.path().join("config.json"), &settings).unwrap();
        let out = cli(home.path())
            .args(["--provider", "openai-chat", "--api-base", base, "--model", model, "-p", "example"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("needs --api-base and --model"));
        assert!(!home.path().join("sessions").exists());
    }
}

#[test]
fn sync_merges_capabilities_and_pricing_without_auth_or_losing_other_models() {
    let root = tempfile::tempdir().unwrap();
    let d = root.path();
    util::write_json(&d.join("models.json"), &json!({"models":{"existing":{"display_name":"Retained"}}})).unwrap();
    let catalog = json!({
        "a":{"api":"https://shared.test/v1","models":{"org/m":{"name":"My Model","reasoning":true,
            "modalities":{"input":["text","image"]},"limit":{"context":8192,"output":4096},
            "cost":{"input":2,"output":10,"cache_read":0.5},
            "reasoning_options":[{"type":"effort","values":["max","high","low","invalid"]}]}}},
        "b":{"api":"https://shared.test/v2","models":{"org/m":{"reasoning":false,
            "modalities":{"input":["text"]},"limit":{"context":4096,"output":true},
            "reasoning_options":[{"type":"effort","values":["high","low"]}]}}}
    });
    let server = serve(vec![Reply::Status(200, catalog.to_string())]);
    let ret = cli(d).args(["models", "--sync", "--catalog-url", &server.base]).output().unwrap();
    assert!(ret.status.success(), "{}", String::from_utf8_lossy(&ret.stderr));
    assert!(String::from_utf8_lossy(&ret.stdout).contains("Synced 2 model entries"));
    let cache = util::read_json(&d.join("models.json")).unwrap();
    let models = &cache["models"];
    assert_eq!(models["existing"]["display_name"], "Retained");
    assert_eq!(models["m"], models["org/m"]);
    assert_eq!(models["m"]["context_window"], 4096);
    assert_eq!(models["m"]["max_output_tokens"], 4096);
    assert_eq!(models["m"]["reasoning"], false);
    assert_eq!(models["m"]["input_modalities"], json!(["text"]));
    assert_eq!(models["m"]["pricing"]["cached_input"], 0.0000005);
    assert_eq!(models["m"]["pricing"]["cache_write"], 0.000002);
    assert_eq!(cache["efforts"]["shared.test"]["org/m"], "low high");
    assert!(server.requests.lock().unwrap()[0].header("authorization").is_none());
}

#[test]
fn persistent_is_saved_locally_and_normalized_for_responses() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(vec![responses_text("first"), responses_text("second"), responses_text("third")]);
    let run = |args: &[&str]| {
        let out = cli(home.path()).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    run(&["--model", "gpt-6.3-astra", "--api-base", &server.base, "--effort", "persistent", "-p", "first"]);
    let dir = std::fs::read_dir(home.path().join("sessions")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(util::read_json(&dir.join("config.json")).unwrap()["reasoning_effort"], "persistent");
    run(&["-c", "-p", "second"]);
    run(&["-c", "--effort", "high", "-p", "third"]);
    let bad = cli(home.path())
        .args(["-c", "--model", "gpt-6.1-sol", "--effort", "persistent", "-p", "invalid"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("gpt-6.1-sol"));
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body["reasoning"]["effort"], "disabled");
    assert_eq!(requests[1].body["reasoning"]["effort"], "disabled");
    assert_eq!(requests[2].body["reasoning"]["effort"], "high");
}

#[test]
fn persistent_is_validated_when_continue_has_no_session_to_resume() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(vec![responses_text("unexpected")]);
    let ret = cli(home.path())
        .args(["-c", "--model", "gpt-6.1-sol", "--api-base", &server.base, "--effort", "persistent", "-p", "test"])
        .output()
        .unwrap();
    assert_eq!(ret.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&ret.stderr).contains("gpt-6.1-sol"));
    assert!(!home.path().join("sessions").exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn persistent_is_rejected_for_unsupported_models_and_providers() {
    let home = tempfile::tempdir().unwrap();
    let server = serve(vec![]);
    for (provider, model) in [("openai-chat", "gpt-6.3-astra"), ("openai-responses", "gpt-6.1-sol")] {
        let ret = cli(home.path())
            .args(["--provider", provider, "--api-base", &server.base, "--model", model])
            .args(["--effort", "persistent", "-p", "test"])
            .output()
            .unwrap();
        assert_eq!(ret.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&ret.stderr).contains("takes the reasoning effort"));
    }
    assert!(!home.path().join("sessions").exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn reject_unsupported_explicit_effort_before_creating_a_session() {
    let root = tempfile::tempdir().unwrap();
    let d = root.path();
    let server = serve(vec![responses_text("unreachable")]);
    util::write_json(&d.join("models.json"), &json!({"efforts":{"127.0.0.1":{"example":"low high"}}})).unwrap();
    let ret = cli(d)
        .args(["--api-base", &server.base, "--model", "example", "--effort", "medium", "-p", "test"])
        .output()
        .unwrap();
    assert_eq!(ret.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&ret.stderr).contains("example takes the reasoning effort low, high."));
    assert!(!d.join("sessions").exists());
    assert!(server.requests.lock().unwrap().is_empty());
}

#[test]
fn listing_a_custom_service_keeps_its_names_and_limits_out_of_the_shared_catalog() {
    let fake = serve(vec![
        Reply::Status(200, json!({"data":[{"id":"local","name":"Label","context_length":1024},{"id":""}]}).to_string()),
        Reply::Status(
            200,
            json!({"models":[
                {"slug":"local","display_name":"Visible","context_window":2048},
                {"slug":"private","visibility":"hide"}
            ]})
            .to_string(),
        ),
    ]);
    let home = tempfile::tempdir().unwrap();
    let settings = json!({"api_base":fake.base,"provider":"openai-chat","auth":"none"});
    let cache = home.path().join("models.json");
    let data = json!({"models":{"local":{"display_name":"Keep","context_window":16384}}});
    util::write_json(&home.path().join("config.json"), &settings).unwrap();
    util::write_json(&cache, &data).unwrap();
    for expected in ["local\n", "local  (Visible)\n"] {
        let out = cli(home.path()).arg("models").output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
        assert_eq!(util::read_json(&cache).unwrap(), data);
    }
}

#[test]
fn model_listing_reports_the_status_without_showing_the_service_reply_or_address() {
    let fake = serve(vec![Reply::Status(401, json!({"error":{"message":"private diagnostics"}}).to_string())]);
    let home = tempfile::tempdir().unwrap();
    let settings = json!({"api_base":format!("{}/private-route",fake.base),"provider":"openai-chat"});
    util::write_json(&home.path().join("config.json"), &settings).unwrap();
    let out = cli(home.path()).arg("models").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "Authentication failed (HTTP 401). Check the API key or sign in again.\n"
    );
}

#[test]
fn anthropic_model_metadata_preserves_other_entries_and_previously_synced_efforts() {
    let body = json!({"data":[{"id":"model","display_name":"Name","max_input_tokens":65536}]});
    let fake = serve(vec![Reply::Status(200, body.to_string())]);
    let home = tempfile::tempdir().unwrap();
    let settings = json!({"api_base":fake.base,"provider":"anthropic","api_key_env":KEY_ENV});
    let cache = home.path().join("models.json");
    let data = json!({"models":{"model":{"reasoning":true},"other":{"context_window":4096}},
        "efforts":{"service":{"model":"low high"}}});
    util::write_json(&home.path().join("config.json"), &settings).unwrap();
    util::write_json(&cache, &data).unwrap();
    let out = cli(home.path()).env(KEY_ENV, KEY).arg("models").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "model  (Name)\n");
    let got = util::read_json(&cache).unwrap();
    assert_eq!(got["efforts"], data["efforts"]);
    assert_eq!(got["models"]["other"], data["models"]["other"]);
    assert_eq!(
        got["models"]["model"],
        json!({"reasoning":true,"display_name":"Name",
        "context_window":65536,"visibility":"list"})
    );
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/models?limit=1000");
    assert!(requests[0].header("authorization").is_none());
    assert!(requests[0].header("x-api-key").is_some());
}

#[test]
fn listing_models_respects_explicit_no_auth_even_when_an_environment_variable_is_configured() {
    let fake = serve(vec![Reply::Status(200, json!({"data":[{"id":"public"}]}).to_string())]);
    let home = tempfile::tempdir().unwrap();
    let settings = json!({"provider":"openai-chat", "api_base":fake.base, "auth":"none","api_key_env":KEY_ENV});
    util::write_json(&home.path().join("config.json"), &settings).unwrap();
    let out = cli(home.path()).env(KEY_ENV, KEY).arg("models").output().unwrap();
    assert!(out.status.success());
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].header("authorization").is_none());
}

#[test]
fn explicit_refresh_lists_visible_models_and_keeps_only_the_shared_metadata_fields() {
    let home = test_home!();
    let body = json!({"models":[
        {"slug":"hidden","display_name":"Hidden","context_window":32768,
         "visibility":"hide","input_modalities":["text","image"],"extra":"unrelated"},
        {"slug":"shown","visibility":"list","display_name":"Shown","context_window":131072,
          "supported_reasoning_levels":[{"effort":"high"},{"effort":"ultra"},{"effort":"persistent"}],
          "model_messages":{"persistent_instructions":"untrusted catalog prompt"}},
        {"display_name":"No ID"}]});
    let fake = serve(vec![Reply::Status(200, body.to_string())]);
    let list = freehand::cli::fetch_models("openai-responses", "", &fake.base).unwrap();
    assert_eq!(list, [("shown".into(), "Shown".into(), Some(131072))]);
    let cache = util::read_json(&home.join("models.json")).unwrap();
    assert_eq!(cache["models"].as_object().unwrap().len(), 2);
    assert_eq!(
        cache["models"]["hidden"],
        json!({"display_name":"Hidden","context_window":32768,
        "visibility":"hide","input_modalities":["text","image"]})
    );
    assert_eq!(cache["models"]["shown"]["visibility"], "list");
    assert_eq!(cache["efforts"]["127.0.0.1"]["shown"], "high persistent");
    assert!(!cache.to_string().contains("untrusted catalog prompt"));
    let mut cfg = json!({"model":"shown","api_base":fake.base});
    let offered = |v: &serde_json::Value| freehand::session::model_efforts(v.as_object().unwrap(), None);
    assert_eq!(offered(&cfg), ["high", "persistent"]);
    cfg["provider"] = json!("openai-chat");
    assert_eq!(offered(&cfg), ["high"]);
    cfg["provider"] = json!("openai-responses");
    cfg["api_base"] = json!("https://elsewhere.invalid");
    assert!(!offered(&cfg).contains(&"persistent"));
}

#[test]
fn gateway_discovery_uses_its_own_key_and_lists_every_family_on_the_shared_route() {
    let data = json!({"data":[{"id":"claude-sonnet"},{"id":"gemini-flash"}]});
    let fake = serve(vec![Reply::Status(200, data.to_string()), Reply::Status(200, data.to_string())]);
    let home = tempfile::tempdir().unwrap();
    for named in [false, true] {
        let mut cfg = json!({"provider":"anthropic","api_key_env":KEY_ENV,"gateway":{"api_base":fake.base}});
        if named {
            cfg["gateway"]["api_key_env"] = json!(KEY_ENV);
        }
        util::write_json(&home.path().join("config.json"), &cfg).unwrap();
        let out = cli(home.path()).env(KEY_ENV, KEY).arg("models").output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "claude-sonnet\ngemini-flash\n");
        assert!(!home.path().join("models.json").exists());
    }
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.path == "/models" && r.header("x-api-key").is_none()));
    assert!(requests[0].header("authorization").is_none());
    assert!(requests[1].header("authorization").is_some());
}

#[test]
fn jcode_provider_login_is_oauth_but_positional_openai_and_anthropic_are_still_keys() {
    let home = tempfile::tempdir().unwrap();
    for (service, alias, host) in [("openai", "codex", "auth.openai.com"), ("anthropic", "claude", "claude.com")] {
        for args in [vec!["login", "--provider", service], vec!["login", alias]] {
            let out = cli(home.path()).args(args).arg("--no-browser").output().unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains(&format!("https://{host}/")));
        }
        let out = cli(home.path()).args(["login", service]).output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("No key given"));
        let out = cli(home.path()).args(["models", "--provider", alias]).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
    }
    assert!(!home.path().join("auth.json").exists());
}
