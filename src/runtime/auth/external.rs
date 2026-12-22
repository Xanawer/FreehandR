//! Credentials another tool owns: AWS, Microsoft Entra ID, or a command of the person's own. Nothing here is saved.
//! A token stays in this process until shortly before it expires, and one the service refused is fetched again.
//! What a helper printed never reaches a message: its output is the secret, and its errors may repeat it.
use super::{home, AuthError};
use crate::process;
use crate::runtime::http::{self, HttpError};
use crate::runtime::providers::host_of;
use crate::util::{self, Obj};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Long enough for a password manager to ask for a fingerprint.
const HELPER_TIMEOUT: Duration = Duration::from_secs(60);
const MARGIN_S: f64 = 300.0;
/// How long a command's key is reused; it does not say when it expires.
const COMMAND_TTL_S: f64 = 300.0;
const AWS_TOKEN_S: f64 = 12.0 * 3600.0;
const AZURE_RESOURCE: &str = "https://ai.azure.com";

fn text<'a>(cfg: &'a Obj, key: &str) -> &'a str {
    cfg.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn need(message: impl Into<String>) -> AuthError {
    AuthError::NeedLogin(message.into())
}

fn valid(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

// ---- the token cache -------------------------------------------------------------------------------------------- //

/// The token cached under *key*, else a new one from *fetch*, which says until when it can be reused.
fn cached(
    key: String,
    force_refresh: bool,
    fetch: impl FnOnce() -> Result<(String, f64), AuthError>,
) -> Result<String, AuthError> {
    static TOKENS: LazyLock<Mutex<HashMap<String, (String, f64)>>> = LazyLock::new(Mutex::default);
    let tokens = || TOKENS.lock().unwrap_or_else(|e| e.into_inner());
    if force_refresh {
        tokens().remove(&key);
    } else if let Some((token, until)) = tokens().get(&key) {
        if util::now() < *until {
            return Ok(token.clone());
        }
    }
    // Not under the lock: another session's helper must not wait for this one.
    let (token, until) = fetch()?;
    tokens().insert(key, (token.clone(), until));
    Ok(token)
}

/// *name* as an absolute path. An app opened from Finder does not have the shell's PATH, and a relative entry of
/// PATH could name a file of the current project.
fn find(name: &str) -> Option<PathBuf> {
    let executable =
        |p: &Path| p.is_absolute() && p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    util::which(name).filter(|p| executable(p)).or_else(|| {
        ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
            .iter()
            .map(|d| Path::new(d).join(name))
            .find(|p| executable(p))
    })
}

/// Run a helper away from the current project, and give back what it printed if it succeeded.
fn run(cmd: &mut Command, what: &str, failed: &str) -> Result<Vec<u8>, AuthError> {
    match process::capture(cmd.current_dir(home()), &[], HELPER_TIMEOUT, 256 * 1024) {
        Ok(out) if out.status.success() => Ok(out.stdout),
        Ok(_) => Err(need(failed)),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            Err(need(format!("{what} did not answer within {} seconds.", HELPER_TIMEOUT.as_secs())))
        }
        Err(_) => Err(need(format!("{what} could not be started."))),
    }
}

/// These tokens open a whole cloud account's models, so they only go to that cloud. A proxy on this machine is the
/// person's own.
fn local(base: &str) -> bool {
    matches!(host_of(base).as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

// ---- Amazon Bedrock --------------------------------------------------------------------------------------------- //

fn region_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The region in a Bedrock address. The token is only valid there.
fn aws_region(base: &str) -> Option<String> {
    if local(base) {
        return env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")).or(Some("us-east-1".into()));
    }
    let host = host_of(base);
    let region = if let Some(rest) = host.strip_suffix(".vpce.amazonaws.com") {
        rest.split_once(".bedrock-runtime.")?.1
    } else if let Some(rest) = host.strip_prefix("bedrock-mantle.") {
        rest.strip_suffix(".api.aws")?
    } else {
        host.strip_prefix("bedrock-runtime-fips.")
            .or_else(|| host.strip_prefix("bedrock-runtime."))?
            .strip_suffix(".amazonaws.com")?
    };
    (base.starts_with("https://") && region_name(region)).then(|| region.to_string())
}

struct AwsKeys {
    id: String,
    secret: String,
    session: Option<String>,
    expires: Option<f64>,
}

fn aws_env_keys() -> Option<AwsKeys> {
    let (id, secret) = (env("AWS_ACCESS_KEY_ID")?, env("AWS_SECRET_ACCESS_KEY")?);
    Some(AwsKeys { id, secret, session: env("AWS_SESSION_TOKEN"), expires: None })
}

const NO_AWS: &str = "No AWS credentials. Install the AWS CLI (version 2) and sign in with `aws configure sso` or \
`aws configure`, or set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY.";

/// The AWS CLI resolves every kind of profile (SSO, assumed roles, credential_process); its export is the one
/// interface to all of them.
fn aws_keys(profile: &str) -> Result<AwsKeys, AuthError> {
    if profile.is_empty() {
        if let Some(keys) = aws_env_keys() {
            return Ok(keys);
        }
    }
    let mut cmd = Command::new(find("aws").ok_or_else(|| need(NO_AWS))?);
    cmd.args(["configure", "export-credentials", "--format", "process"]);
    let flag = if profile.is_empty() { String::new() } else { format!(" --profile {profile}") };
    if !profile.is_empty() {
        cmd.args(["--profile", profile]);
    }
    let failed = format!(
        "The AWS CLI has no valid credentials{}. Run `aws sso login{flag}` or `aws configure{flag}`.",
        if profile.is_empty() { String::new() } else { format!(" for the profile {profile}") }
    );
    let out: Value = serde_json::from_slice(&run(&mut cmd, "The AWS CLI", &failed)?).map_err(|_| need(&*failed))?;
    let field = |k: &str| out[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let expires = field("Expiration").and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok());
    Ok(AwsKeys {
        id: field("AccessKeyId").ok_or_else(|| need(&*failed))?,
        secret: field("SecretAccessKey").ok_or_else(|| need(&*failed))?,
        session: field("SessionToken"),
        expires: expires.map(|t| t.timestamp() as f64),
    })
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new().chain_update(block.map(|b| b ^ 0x36)).chain_update(message).finalize();
    Sha256::new().chain_update(block.map(|b| b ^ 0x5c)).chain_update(inner).finalize().into()
}

/// The short-term Bedrock key AWS documents: a request signed in the query string (Signature Version 4), encoded.
/// https://github.com/aws/aws-bedrock-token-generator-python
fn bedrock_token(keys: &AwsKeys, region: &str, at: chrono::DateTime<chrono::Utc>) -> String {
    const ESCAPED: &percent_encoding::AsciiSet =
        &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    const HOST: &str = "bedrock.amazonaws.com";
    let (day, stamp) = (at.format("%Y%m%d").to_string(), at.format("%Y%m%dT%H%M%SZ").to_string());
    let scope = format!("{day}/{region}/bedrock/aws4_request");
    let credential = format!("{}/{scope}", keys.id);
    let expires = (AWS_TOKEN_S as u64).to_string();
    let mut params = vec![
        ("Action", "CallWithBearerToken"),
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
        ("X-Amz-Credential", &credential),
        ("X-Amz-Date", &stamp),
        ("X-Amz-Expires", &expires),
    ];
    if let Some(session) = &keys.session {
        params.push(("X-Amz-Security-Token", session));
    }
    params.push(("X-Amz-SignedHeaders", "host")); // the names are in order, as the signature needs them
    let escape = |s: &str| percent_encoding::utf8_percent_encode(s, ESCAPED).to_string();
    let query = params.iter().map(|(k, v)| format!("{k}={}", escape(v))).collect::<Vec<_>>().join("&");
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let request = format!("POST\n/\n{query}\nhost:{HOST}\n\nhost\n{}", hex(&Sha256::digest(b"")));
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex(&Sha256::digest(request.as_bytes())));
    let mut key = hmac(format!("AWS4{}", keys.secret).as_bytes(), day.as_bytes());
    for part in [region, "bedrock", "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let signature = hex(&hmac(&key, to_sign.as_bytes()));
    let url = format!("{HOST}/?{query}&X-Amz-Signature={signature}&Version=1");
    format!("bedrock-api-key-{}", base64::engine::general_purpose::STANDARD.encode(url))
}

fn aws_address(cfg: &Obj) -> Result<String, AuthError> {
    aws_region(text(cfg, "api_base")).ok_or_else(|| {
        need("An AWS sign-in is only sent to Amazon Bedrock: https://bedrock-runtime.<region>.amazonaws.com/...")
    })
}

/// Whether there is anything on this machine to get credentials from. An address is not needed to know.
pub fn aws_missing(profile: &str) -> Option<String> {
    let keys = profile.is_empty() && aws_env_keys().is_some();
    (!keys && find("aws").is_none()).then(|| NO_AWS.into())
}

pub fn aws_address_problem(cfg: &Obj) -> Option<String> {
    aws_address(cfg).err().map(|e| e.to_string())
}

pub fn aws_token(cfg: &Obj, force_refresh: bool) -> Result<String, AuthError> {
    let region = aws_address(cfg)?;
    let profile = text(cfg, "auth_source");
    let ambient = if profile.is_empty() {
        ["AWS_ACCESS_KEY_ID", "AWS_SESSION_TOKEN", "AWS_PROFILE"].map(|k| env(k).unwrap_or_default()).join("\0")
    } else {
        String::new()
    };
    cached(format!("aws\0{profile}\0{region}\0{ambient}"), force_refresh, || {
        let keys = aws_keys(profile)?;
        let now = chrono::Utc::now();
        // The token ends with the credentials that signed it, however long it was asked for.
        let until = keys.expires.unwrap_or(f64::MAX).min(now.timestamp() as f64 + AWS_TOKEN_S) - MARGIN_S;
        Ok((bedrock_token(&keys, &region, now), until))
    })
}

// ---- Microsoft Entra ID ----------------------------------------------------------------------------------------- //

const NO_AZURE: &str = "No Microsoft Entra credentials. Install the Azure CLI and run `az login`, or set \
AZURE_TENANT_ID, AZURE_CLIENT_ID and AZURE_CLIENT_SECRET.";

fn azure_address(cfg: &Obj) -> Result<(), AuthError> {
    let base = text(cfg, "api_base");
    let host = host_of(base);
    let own = [".openai.azure.com", ".services.ai.azure.com", ".cognitiveservices.azure.com"];
    if local(base) || (base.starts_with("https://") && own.iter().any(|s| host.ends_with(s))) {
        return Ok(());
    }
    Err(need(
        "A Microsoft Entra sign-in is only sent to Azure: https://<resource>.openai.azure.com/... or \
         https://<resource>.services.ai.azure.com/...",
    ))
}

struct App {
    tenant: String,
    client: String,
    /// The form field that proves it is this app, and its value.
    proof: (&'static str, String),
}

/// An app registration in the variables the Azure SDKs read: a secret, or a workload's federated token.
fn azure_app(tenant: &str) -> Option<App> {
    let tenant = Some(tenant.to_string()).filter(|t| !t.is_empty()).or_else(|| env("AZURE_TENANT_ID"))?;
    let client = env("AZURE_CLIENT_ID")?;
    let proof = match env("AZURE_CLIENT_SECRET") {
        Some(secret) => ("client_secret", secret),
        None => {
            let path = env("AZURE_FEDERATED_TOKEN_FILE")?;
            ("client_assertion", std::fs::read_to_string(path).ok()?.trim().to_string())
        }
    };
    Some(App { tenant, client, proof })
}

fn azure_app_token(app: &App) -> Result<(String, f64), AuthError> {
    let host = env("AZURE_AUTHORITY_HOST").unwrap_or_else(|| "https://login.microsoftonline.com".into());
    let named = app.tenant.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    if !named || !(host.starts_with("https://") || local(&host)) {
        return Err(need(
            "Check AZURE_TENANT_ID and AZURE_AUTHORITY_HOST: a tenant ID or domain, and an https address.",
        ));
    }
    let url = format!("{}/{}/oauth2/v2.0/token", host.trim_end_matches('/'), app.tenant);
    let scope = format!("{AZURE_RESOURCE}/.default");
    let mut form = vec![
        ("grant_type", "client_credentials"),
        ("client_id", &app.client),
        ("scope", &scope),
        (app.proof.0, &app.proof.1),
    ];
    if app.proof.0 == "client_assertion" {
        form.push(("client_assertion_type", "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"));
    }
    let reply = http::post_form(&url, &form, Duration::from_secs(30)).map_err(|e| match e {
        HttpError::Status { status, .. } if status < 500 && status != 429 => need(format!(
            "Microsoft Entra ID refused the app {} (HTTP {status}). Check AZURE_TENANT_ID, AZURE_CLIENT_ID and its \
             secret.",
            app.client
        )),
        _ => AuthError::Temporary("Microsoft Entra ID could not be reached.".into()),
    })?;
    let token = reply["access_token"].as_str().unwrap_or("").to_string();
    Ok((token, util::now() + reply["expires_in"].as_f64().unwrap_or(0.0) - MARGIN_S))
}

fn azure_cli_token(tenant: &str) -> Result<(String, f64), AuthError> {
    let mut cmd = Command::new(find("az").ok_or_else(|| need(NO_AZURE))?);
    cmd.args(["account", "get-access-token", "--resource", AZURE_RESOURCE, "--output", "json"]);
    let flag = if tenant.is_empty() { String::new() } else { format!(" --tenant {tenant}") };
    if !tenant.is_empty() {
        cmd.args(["--tenant", tenant]);
    }
    let failed = format!("The Azure CLI has no valid sign-in. Run `az login{flag}`.");
    let out: Value = serde_json::from_slice(&run(&mut cmd, "The Azure CLI", &failed)?).map_err(|_| need(&*failed))?;
    // Before version 2.54 it only gave a local time, so such a token is asked for each time.
    let until = out["expires_on"].as_f64().unwrap_or(0.0) - MARGIN_S;
    Ok((out["accessToken"].as_str().unwrap_or("").to_string(), until))
}

pub fn azure_missing(tenant: &str) -> Option<String> {
    (azure_app(tenant).is_none() && find("az").is_none()).then(|| NO_AZURE.into())
}

pub fn azure_address_problem(cfg: &Obj) -> Option<String> {
    azure_address(cfg).err().map(|e| e.to_string())
}

pub fn azure_token(cfg: &Obj, force_refresh: bool) -> Result<String, AuthError> {
    azure_address(cfg)?;
    let tenant = text(cfg, "auth_source");
    let app = azure_app(tenant);
    let who = app.as_ref().map_or(String::new(), |a| format!("{}\0{}", a.tenant, a.client));
    cached(format!("azure\0{tenant}\0{who}"), force_refresh, || {
        let (token, until) = match &app {
            Some(app) => azure_app_token(app)?,
            None => azure_cli_token(tenant)?,
        };
        if !valid(&token) {
            return Err(need("Microsoft Entra ID returned no usable token. Run `az login`."));
        }
        Ok((token, until))
    })
}

// ---- a command of the person's own ------------------------------------------------------------------------------ //

pub fn command_problem(cfg: &Obj) -> Option<String> {
    text(cfg, "auth_source").is_empty().then(|| {
        "\"auth\": \"command\" needs the command that prints the key, as \"auth_source\" in config.json, or \
         `freehand login SERVICE --key-command CMD`."
            .into()
    })
}

pub fn command_key(cfg: &Obj, force_refresh: bool) -> Result<String, AuthError> {
    if let Some(problem) = command_problem(cfg) {
        return Err(need(problem));
    }
    let command = text(cfg, "auth_source");
    cached(format!("command\0{command}"), force_refresh, || {
        let failed = "The command that prints the API key failed. Run it in a terminal to see why.";
        let out = run(Command::new("/bin/sh").args(["-c", command]), "The command that prints the API key", failed)?;
        let key = String::from_utf8(out).unwrap_or_default().trim().to_string();
        if !valid(&key) {
            return Err(need("The command that prints the API key must print the key and nothing else."));
        }
        Ok((key, util::now() + COMMAND_TTL_S))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cloud_token_only_goes_to_its_own_cloud() {
        let aws = |base: &str| aws_region(base);
        for (base, region) in [
            ("https://bedrock-runtime.us-east-1.amazonaws.com/anthropic", "us-east-1"),
            ("https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com/openai/v1", "us-gov-west-1"),
            ("https://vpce-0a1-b2.bedrock-runtime.eu-west-1.vpce.amazonaws.com/anthropic", "eu-west-1"),
            ("https://bedrock-mantle.us-west-2.api.aws/v1", "us-west-2"),
        ] {
            assert_eq!(aws(base).as_deref(), Some(region), "{base}");
        }
        for base in [
            "",
            "http://bedrock-runtime.us-east-1.amazonaws.com/anthropic",
            "https://bedrock-runtime.us-east-1.amazonaws.com.evil.example/anthropic",
            "https://evil.example/bedrock-runtime.us-east-1.amazonaws.com",
            "https://bedrock-runtime.us-east-1.amazonaws.com@evil.example/",
            "https://bucket.s3.amazonaws.com/",
            "https://bedrock-runtime.a.b.amazonaws.com/",
        ] {
            assert_eq!(aws(base), None, "{base}");
        }
        let azure = |base: &str| azure_address(serde_json::json!({ "api_base": base }).as_object().unwrap()).is_ok();
        assert!(azure("https://r.openai.azure.com/openai/v1") && azure("https://r.services.ai.azure.com/anthropic"));
        assert!(!azure("http://r.openai.azure.com/openai/v1") && !azure("https://r.openai.azure.com.evil.example/"));
        assert!(!azure("https://evil.example/r.openai.azure.com") && !azure(""));
    }

    /// The expected value is what botocore's SigV4QueryAuth gives for the same made-up credentials and time.
    #[test]
    fn a_bedrock_token_is_signed_like_the_aws_sdk_signs_it() {
        let at = chrono::DateTime::from_timestamp(1_790_000_000, 0).unwrap();
        let mut keys =
            AwsKeys { id: "AKIDEXAMPLE".into(), secret: "not/a+real=secret".into(), session: None, expires: None };
        let signature = |keys: &AwsKeys| {
            let token = bedrock_token(keys, "eu-west-1", at);
            let raw = base64::engine::general_purpose::STANDARD
                .decode(token.strip_prefix("bedrock-api-key-").unwrap())
                .unwrap();
            let url = String::from_utf8(raw).unwrap();
            assert!(
                url.starts_with("bedrock.amazonaws.com/?Action=CallWithBearerToken&") && url.ends_with("&Version=1")
            );
            url.split("X-Amz-Signature=").nth(1).unwrap().trim_end_matches("&Version=1").to_string()
        };
        assert_eq!(signature(&keys), "9d57117801d3e256330efd46f470f38e107a3140d7c53ab2ef76d663cb29e498");
        keys.session = Some("session/with+odd=characters".into());
        assert_eq!(signature(&keys), "44193454d09feb3a27eeb910a6bde4985123d446c01322e8aebb5b519fc4f7ef");
    }
}
