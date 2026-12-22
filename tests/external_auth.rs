//! Credentials other tools own: AWS, Microsoft Entra ID and a key command. The `aws` and `az` here are scripts, the
//! model and token servers run on loopback, and every secret is made up.
mod common;
use base64::Engine;
use common::*;
use freehand::{pyjson, util};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const LEAK: &str = "helper-said-something-private";

fn cli(root: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_freehand"));
    c.env_clear()
        .env("HOME", root)
        .env("PATH", format!("{}:/usr/bin:/bin", root.join("bin").display()))
        .env("FREEHAND_HOME", root.join("home"))
        .env("FREEHAND_SESSION", root.join("session"))
        .stdin(Stdio::null())
        .current_dir(root);
    c
}

/// A program on PATH that logs its arguments and runs *body*, with $n the number of this run.
fn tool(root: &Path, name: &str, body: &str) {
    let path = root.join("bin").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let log = root.join(format!("{name}.log"));
    let log = log.display();
    fs::write(&path, format!("#!/bin/sh\necho \"$*\" >> '{log}'\nn=$(($(wc -l < '{log}')))\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn runs(root: &Path, name: &str) -> Vec<String> {
    fs::read_to_string(root.join(format!("{name}.log"))).unwrap_or_default().lines().map(str::to_string).collect()
}

const AWS: &str = r#"echo "{\"Version\":1,\"AccessKeyId\":\"AKID$n\",\"SecretAccessKey\":\"made-up-secret\",\
\"SessionToken\":\"made-up-session\",\"Expiration\":\"2099-01-01T00:00:00+00:00\"}""#;
const AZ: &str = r#"echo "{\"accessToken\":\"entra-token-$n\",\"expires_on\":4070908800}""#;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn settings(root: &Path) -> Value {
    util::read_json(&root.join("home/config.json")).unwrap()
}

/// Every file below *dir*, so that no trace, transcript or log is overlooked.
fn everything(dir: &Path) -> String {
    let mut all = String::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            all += &everything(&path);
        } else {
            all += &text(&fs::read(path).unwrap_or_default());
        }
    }
    all
}

fn claude() -> Reply {
    Reply::Status(
        200,
        pyjson::dumps(&json!({"type":"message","role":"assistant","model":"claude-opus-5-5","stop_reason":"end_turn",
            "content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":5,"output_tokens":1}})),
    )
}

/// One headless session against *replies*, with *extra* settings.
fn drive(root: &Path, replies: Vec<Reply>, extra: Value, env: &[(&str, &str)]) -> (Fake, Output) {
    let dir = root.join("session");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("task.md"), "say hello").unwrap();
    fs::write(dir.join("prompt.md"), "offline").unwrap();
    let api = serve(replies);
    let mut cfg = json!({"provider":"anthropic","model":"claude-opus-5-5","workdir":root,"max_turns":3,
        "api_base":format!("{}/anthropic", api.base),"max_retries":0,"retry_budget_s":5,"stream_idle_timeout_ms":3000});
    cfg.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    util::write_json_ascii(&dir.join("config.json"), &cfg).unwrap();
    let out = cli(root).envs(env.iter().copied()).arg("run").output().unwrap();
    (api, out)
}

fn never_written(root: &Path, out: &Output, secrets: &[&str]) {
    let seen =
        everything(&root.join("session")) + &everything(&root.join("home")) + &text(&out.stderr) + &text(&out.stdout);
    for secret in secrets {
        assert!(!seen.contains(secret), "a secret was written");
    }
}

#[test]
fn a_command_prints_the_key_and_runs_again_once_when_it_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "vault", r#"echo "made-up-key-$n""#);
    let refused = || Reply::Status(401, "{}".into());
    let extra = json!({"auth":"command","auth_source":"vault read key"});
    let (api, out) = drive(root, vec![refused(), claude()], extra, &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(runs(root, "vault"), ["read key", "read key"]);
    let reqs = api.requests.lock().unwrap();
    for (r, key) in reqs.iter().zip(["made-up-key-1", "made-up-key-2"]) {
        // the gateway may want either header, and the command does not say which
        assert_eq!(r.header("x-api-key"), Some(key));
        assert_eq!(r.header("authorization"), Some(&*format!("Bearer {key}")));
    }
    assert_eq!(reqs.len(), 2);
    never_written(root, &out, &["made-up-key"]);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "vault", r#"echo "made-up-key-$n""#);
    let extra = json!({"auth":"command","auth_source":"vault read key"});
    let (api, out) = drive(root, vec![refused(), refused(), claude()], extra, &[]);
    assert!(!out.status.success());
    assert_eq!((api.requests.lock().unwrap().len(), runs(root, "vault").len()), (2, 2));
}

#[test]
fn a_failing_helper_is_explained_without_repeating_what_it_said() {
    for body in [format!("echo {LEAK}; echo {LEAK} >&2; exit 1"), format!("echo '{LEAK} and more'")] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        tool(root, "vault", &body);
        let (api, out) = drive(root, vec![], json!({"auth":"command","auth_source":"vault"}), &[]);
        assert!(!out.status.success());
        assert!(everything(&root.join("session")).contains("command that prints the API key"));
        assert!(api.requests.lock().unwrap().is_empty());
        never_written(root, &out, &[LEAK]);

        let args = ["login", "openrouter", "--key-command", "vault", "--default"];
        let out = cli(root).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(!root.join("home/config.json").exists());
        never_written(root, &out, &[LEAK]);
    }
}

#[test]
fn bedrock_takes_a_token_signed_with_the_aws_profile_and_a_new_one_after_a_403() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "aws", AWS);
    let extra = json!({"auth":"aws","auth_source":"prod"});
    let env = [("AWS_REGION", "eu-west-1"), ("AWS_ACCESS_KEY_ID", "OTHER"), ("AWS_SECRET_ACCESS_KEY", "other")];
    let (api, out) = drive(root, vec![Reply::Status(403, "{}".into()), claude()], extra, &env);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(runs(root, "aws"), ["configure export-credentials --format process --profile prod"; 2]);
    let reqs = api.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    for (i, r) in reqs.iter().enumerate() {
        assert_eq!(r.path, "/anthropic/v1/messages");
        assert!(r.header("authorization").is_none());
        let token = r.header("x-api-key").unwrap().strip_prefix("bedrock-api-key-").unwrap();
        let url = text(&base64::engine::general_purpose::STANDARD.decode(token).unwrap());
        assert!(
            url.contains(&format!("X-Amz-Credential=AKID{}%2F", i + 1)) && url.contains("%2Feu-west-1%2Fbedrock%2F")
        );
        assert!(url.contains("X-Amz-Security-Token=made-up-session") && !url.contains("made-up-secret"));
    }
    never_written(root, &out, &["bedrock-api-key-", "made-up-s"]);
}

#[test]
fn azure_takes_an_entra_token_of_an_app_or_of_the_azure_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let grant = |n: u8| Reply::Status(200, format!(r#"{{"access_token":"app-token-{n}","expires_in":3600}}"#));
    let entra = serve(vec![grant(1), grant(2)]);
    let env = [
        ("AZURE_AUTHORITY_HOST", &*entra.base),
        ("AZURE_TENANT_ID", "my-tenant"),
        ("AZURE_CLIENT_ID", "my-app"),
        ("AZURE_CLIENT_SECRET", "made-up-secret"),
    ];
    let (api, out) = drive(root, vec![Reply::Status(401, "{}".into()), claude()], json!({"auth":"azure"}), &env);
    assert!(out.status.success(), "{}", text(&out.stderr));
    for (i, r) in api.requests.lock().unwrap().iter().enumerate() {
        assert_eq!(r.header("authorization"), Some(&*format!("Bearer app-token-{}", i + 1)));
        assert!(r.header("x-api-key").is_none());
    }
    let asked = entra.requests.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].path, "/my-tenant/oauth2/v2.0/token");
    assert_eq!(asked[0].body["scope"], "https://ai.azure.com/.default");
    assert_eq!(asked[0].body["client_secret"], "made-up-secret");
    never_written(root, &out, &["app-token", "made-up-secret"]);

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "az", AZ);
    let (api, out) = drive(root, vec![claude()], json!({"auth":"azure","auth_source":"my-tenant"}), &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(api.requests.lock().unwrap()[0].header("authorization"), Some("Bearer entra-token-1"));
    let asked = "account get-access-token --resource https://ai.azure.com --output json --tenant my-tenant";
    assert_eq!(runs(root, "az"), [asked]);
    never_written(root, &out, &["entra-token"]);
}

#[test]
fn a_cloud_token_is_not_sent_to_another_address() {
    for (mode, base) in [("aws", "https://gateway.invalid/v1"), ("azure", "https://gateway.invalid/v1")] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        tool(root, "aws", AWS);
        tool(root, "az", AZ);
        let (_, out) = drive(root, vec![], json!({"auth":mode,"api_base":base}), &[]);
        assert!(!out.status.success());
        assert!(everything(&root.join("session")).contains("is only sent to"));
        assert!(runs(root, "aws").is_empty() && runs(root, "az").is_empty());
    }
}

#[test]
fn a_gateway_key_can_go_out_as_a_bearer_token() {
    let tmp = tempfile::tempdir().unwrap();
    let extra = json!({"auth":"bearer","api_key_env":KEY_ENV});
    let (api, out) = drive(tmp.path(), vec![claude()], extra, &[(KEY_ENV, KEY)]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let reqs = api.requests.lock().unwrap();
    assert_eq!(reqs[0].header("authorization"), Some(&*format!("Bearer {KEY}")));
    assert!(reqs[0].header("x-api-key").is_none());
}

#[test]
fn login_keeps_the_account_with_the_service_and_provider_brings_it_back() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "aws", AWS);
    tool(root, "az", AZ);
    let run = |args: &[&str]| cli(root).args(args).output().unwrap();

    // the first credential is the default; nothing secret is saved
    let out = run(&["login", "bedrock", "--profile", "prod", "--region", "eu-west-1"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("New sessions use Amazon Bedrock"));
    let cfg = settings(root);
    assert_eq!((&cfg["auth"], &cfg["auth_source"]), (&json!("aws"), &json!("prod")));
    assert_eq!(cfg["api_base"], "https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic");
    assert!(cfg["api_key_env"].is_null() && !root.join("home/auth.json").exists());
    let out = run(&["status"]);
    assert!(out.status.success() && text(&out.stdout).contains("Authentication: AWS profile prod"));

    // a later one is kept beside it
    let out = run(&["login", "azure", "--auth", "azure", "--resource", "my-res", "--deployment", "my-gpt"]);
    assert!(text(&out.stdout).contains("freehand --provider azure"), "{}", text(&out.stderr));
    assert_eq!(settings(root)["auth"], "aws");
    let profiles = settings(root)["connections"].clone();
    let names: Vec<_> = profiles.as_object().unwrap().values().map(|p| p["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"Amazon Bedrock (AWS profile prod)"), "{names:?}");
    assert!(names.contains(&"Azure OpenAI (Microsoft Entra sign-in)"), "{names:?}");

    // --provider uses what the service was set up with, and says what is missing where it was not
    let out = run(&["models", "--provider", "bedrock"]);
    assert!(text(&out.stderr).contains("enter a model or inference profile ID"), "{}", text(&out.stderr));
    for args in [&["--provider", "azure-claude", "-p", "hi"][..], &["models", "--provider", "azure-claude"]] {
        let out = run(args);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("freehand login azure-claude"), "{}", text(&out.stderr));
    }
    let out = run(&["--provider", "groq", "-p", "hi"]);
    assert!(text(&out.stderr).contains("No Groq key. Run `freehand login groq`"), "{}", text(&out.stderr));
}

#[test]
fn login_refuses_a_sign_in_that_does_not_fit_or_does_not_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "aws", &format!("echo {LEAK} >&2; exit 255"));
    for (args, said) in [
        (&["login", "bedrock", "--profile", "prod"][..], "Run `aws sso login --profile prod`"),
        (&["login", "groq", "--auth", "aws"], "takes an API key"),
        (&["login", "azure", "--auth", "aws", "--resource", "r"], "--auth azure"),
        (&["login", "codex", "--auth", "aws"], "are for a service with API keys"),
        (&["login", "bedrock", "--auth", "aws", "--region", "evil.example/"], "region"),
    ] {
        let out = cli(root).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out.stderr).contains(said), "{args:?}: {}", text(&out.stderr));
        assert!(!text(&out.stderr).contains(LEAK) && !root.join("home/config.json").exists());
    }
}

#[test]
fn check_uses_the_sign_in_a_service_was_saved_with() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Each helper works for the login only, so that the check ends before it could reach a real service.
    tool(root, "aws", &format!("[ $n -gt 1 ] && exit 1\n{AWS}"));
    tool(root, "vault", "[ $n -gt 1 ] && exit 1\necho made-up-key");
    let run = |args: &[&str]| cli(root).env("HTTPS_PROXY", "http://127.0.0.1:9").args(args).output().unwrap();
    for (login, helper, address) in [
        (
            &["login", "bedrock", "--profile", "prod", "--region", "eu-west-1"][..],
            "aws",
            "https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic",
        ),
        // Bedrock is the default by now and speaks the same API: this key must not go to its address
        (&["login", "anthropic", "--key-command", "vault read"], "vault", "https://api.anthropic.com"),
    ] {
        let out = run(login);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let out = run(&["check", login[1]]);
        assert!(!out.status.success());
        let said = text(&out.stdout) + &text(&out.stderr);
        assert!(!said.contains("API key: `freehand login"), "{said}");
        assert!(said.contains(&format!(" at {address}")), "{said}");
        assert!(runs(root, helper).len() > 1, "{helper} was not asked: {said}");
    }
    // a key named for this check still comes first
    let before = runs(root, "aws").len();
    run(&["check", "bedrock", "--api-key-env", "FH_UNSET_KEY"]);
    assert_eq!(runs(root, "aws").len(), before);
}

#[test]
fn a_service_sharing_its_api_with_the_default_takes_nothing_from_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "aws", AWS);
    tool(root, "vault", "[ $n -gt 1 ] && exit 1\necho made-up-key");
    let run = |args: &[&str]| cli(root).env("HTTPS_PROXY", "http://127.0.0.1:9").args(args).output().unwrap();
    assert!(run(&["login", "bedrock", "--profile", "prod"]).status.success());
    // without a key it says so, instead of trying Bedrock's address
    let out = run(&["check", "anthropic"]);
    assert!(out.stdout.is_empty() && text(&out.stderr).contains("No Anthropic API key"), "{}", text(&out.stdout));
    assert!(run(&["login", "anthropic", "--key-command", "vault read"]).status.success());
    let said = text(&run(&["check", "anthropic"]).stdout);
    assert!(said.contains(" at https://api.anthropic.com\n"), "{said}");
    assert!(said.contains("model for the run: claude-") && !said.contains("global.anthropic"), "{said}");
    assert_eq!(settings(root)["auth"], "aws", "the default stays");
}

#[test]
fn a_key_saved_beside_a_default_with_the_same_api_can_be_picked() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    tool(root, "aws", AWS);
    assert!(cli(root).args(["login", "bedrock", "--profile", "prod"]).output().unwrap().status.success());
    let mut child =
        cli(root).args(["login", "anthropic"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"made-up-key\n").unwrap();
    let said = text(&child.wait_with_output().unwrap().stdout);
    // `--provider anthropic` names the API, which here is Bedrock's
    assert!(said.contains("/model") && !said.contains("--provider anthropic"), "{said}");
    let cfg = settings(root);
    assert_eq!(cfg["auth"], "aws");
    assert!(cfg["connections"].as_object().unwrap().values().any(|p| p["name"] == "Anthropic"), "{cfg}");
}
