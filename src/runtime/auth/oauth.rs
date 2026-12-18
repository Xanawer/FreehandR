//! Explicit subscription logins, independent of Freehand's dynamically registered ChatGPT account and API keys.
use super::{b64url, error_code, http, query_params, random_token, AuthError, Callback, HttpError, Store};
use crate::runtime::providers::{self, ANTHROPIC, CHAT, RESPONSES};
use crate::util;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

type Obj = Map<String, Value>;

pub const CODEX_BASE: &str = "https://chatgpt.com/backend-api/codex";
pub const OPENCODE_BASE: &str = "https://opencode.ai/inference/go/openai/v1";
const OPENCODE_CONSOLE: &str = "https://opencode.ai/console";
const OPENCODE_TOKEN_URL: &str = "https://opencode.ai/console/auth/device/token";
const OPENCODE_CLIENT: &str = "opencode-cli";
const CLAUDE_BETA: &str = "oauth-2025-04-20,claude-code-20250219";
const CLAUDE_MANUAL: &str = "https://platform.claude.com/oauth/code/callback";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OAuth {
    Codex,
    Claude,
    ClaudeCode,
    OpenCode,
}

impl OAuth {
    pub const ALL: [Self; 4] = [Self::Codex, Self::Claude, Self::ClaudeCode, Self::OpenCode];

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::ClaudeCode => "claude-code",
            Self::OpenCode => "opencode",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex OAuth",
            Self::Claude => "Claude OAuth",
            Self::ClaudeCode => "Claude Code OAuth",
            Self::OpenCode => "OpenCode Go",
        }
    }

    pub fn provider(self) -> &'static str {
        match self {
            Self::Codex => RESPONSES,
            Self::Claude | Self::ClaudeCode => ANTHROPIC,
            Self::OpenCode => CHAT,
        }
    }

    /// The official endpoint when it is not the provider's default one.
    pub fn api_base(self) -> Option<&'static str> {
        (self == Self::OpenCode).then_some(OPENCODE_BASE)
    }

    pub fn default_model(self) -> Option<&'static str> {
        (self == Self::OpenCode).then_some("deepseek-v4.1-flash")
    }

    // Public PKCE client identifiers. The verifier is generated for each attempt and never appears in the URL.
    fn client(self) -> &'static str {
        match self {
            Self::ClaudeCode => unreachable!("Claude Code handles its own token exchange"),
            Self::Codex => "app_EMoamEEZ73f0CkXaXp7hrann",
            Self::Claude => "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
            Self::OpenCode => OPENCODE_CLIENT,
        }
    }

    fn token_url(self) -> &'static str {
        match self {
            Self::ClaudeCode => unreachable!("Claude Code handles its own token exchange"),
            Self::Codex => "https://auth.openai.com/oauth/token",
            Self::Claude => "https://platform.claude.com/v1/oauth/token",
            Self::OpenCode => OPENCODE_TOKEN_URL,
        }
    }

    /// Use the same restriction for calls, catalog discovery and profile validation. Never fall back to a key
    /// (and possibly a different bill) when the user explicitly selected OAuth.
    pub fn selected(cfg: &Obj) -> Result<Option<Self>, AuthError> {
        let text = |k: &str| cfg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        let Some(p) = text("auth").and_then(Self::from_id) else { return Ok(None) };
        let (default_base, env) = providers::defaults(p.provider());
        let base = p.api_base().unwrap_or(default_base);
        let configured = text("api_base").unwrap_or(default_base);
        let base_ok = match p.api_base() {
            Some(official) => configured.trim_end_matches('/') == official,
            None => configured.trim_end_matches('/') == base.trim_end_matches('/'),
        };
        if text("provider").unwrap_or(RESPONSES) != p.provider()
            || !base_ok
            || text("api_key_env").is_some_and(|v| v != env)
            || util::truthy(cfg.get("gateway"))
        {
            return Err(AuthError::NeedLogin(format!(
                "{} requires the official {} endpoint without a gateway or custom key.",
                p.label(),
                p.provider()
            )));
        }
        Ok(Some(p))
    }

    pub(crate) fn headers(self, token: &str) -> Vec<(String, String)> {
        let mut headers = vec![("Authorization".into(), format!("Bearer {token}"))];
        match self {
            Self::Codex => {
                headers.push(("originator".into(), "codex_cli_rs".into()));
                // This is only an account routing hint. Authentication is always by bearer token.
                if let Ok(claims) = super::jwt_claims(token) {
                    if let Some(id) = claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str() {
                        headers.push(("ChatGPT-Account-Id".into(), id.into()));
                    }
                }
            }
            Self::ClaudeCode => return vec![],
            Self::Claude => headers.push(("anthropic-beta".into(), CLAUDE_BETA.into())),
            Self::OpenCode => {}
        }
        headers
    }

    pub fn need_login(self) -> AuthError {
        AuthError::NeedLogin(format!("{} requires sign-in. Run `freehand login {}`.", self.label(), self.id()))
    }

    pub fn begin(self, port: u16, manual: bool) -> Result<Login, AuthError> {
        if self == Self::ClaudeCode {
            return Err(self.need_login());
        }
        if self == Self::OpenCode {
            return self.begin_device(OPENCODE_CONSOLE);
        }
        let state = random_token(32);
        let verifier = random_token(32);
        let path = if self == Self::Codex { super::CALLBACK_PATH } else { "/callback" };
        let callback = if manual {
            None
        } else {
            let cb = Callback::start(state.clone(), port, path).map_err(io_error)?;
            // The Codex redirect must use the registered port, not a random fallback.
            if self == Self::Codex && port != 0 && cb.port != port {
                return Err(AuthError::Temporary(format!(
                    "Port {port} is busy. Try `freehand login codex --no-browser`."
                )));
            }
            Some(cb)
        };
        let redirect = if self == Self::Claude && manual {
            CLAUDE_MANUAL.into()
        } else {
            format!("http://localhost:{}{path}", callback.as_ref().map_or(port, |cb| cb.port))
        };
        let (base, scope) = match self {
            Self::Codex => ("https://auth.openai.com/oauth/authorize", "openid profile email offline_access"),
            Self::ClaudeCode => return Err(self.need_login()),
            Self::Claude => ("https://claude.com/cai/oauth/authorize", "user:profile user:inference"),
            Self::OpenCode => unreachable!("device flow returns above"),
        };
        let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        params.extend_pairs([
            ("client_id", self.client()),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("scope", scope),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("state", &state),
        ]);
        match self {
            Self::Codex => params.extend_pairs([
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("originator", "codex_cli_rs"),
            ]),
            Self::ClaudeCode => return Err(self.need_login()),
            Self::Claude => params.append_pair("code", "true"),
            Self::OpenCode => unreachable!("device flow returns above"),
        };
        let url = format!("{base}?{}", params.finish());
        Ok(Login { provider: self, callback, redirect, url, state, verifier, device: None })
    }

    /// OpenCode Console device sign-in: the browser authorizes a code while this process polls for the token.
    fn begin_device(self, console: &str) -> Result<Login, AuthError> {
        let url = format!("{}/auth/device/code", console.trim_end_matches('/'));
        let body = json!({"client_id": OPENCODE_CLIENT, "supports_org_scope": true});
        let reply = http::post_json(&url, &body, Duration::from_secs(30)).map_err(|e| match e {
            HttpError::Status { status, .. } => {
                AuthError::Temporary(format!("{} sign-in failed to start (HTTP {status}).", self.label()))
            }
            _ => AuthError::Temporary(format!("{} sign-in failed to start. Check your connection.", self.label())),
        })?;
        let field = |name: &str| reply[name].as_str().filter(|s| !s.is_empty());
        let code =
            field("device_code").ok_or_else(|| AuthError::Temporary("Incomplete device sign-in response.".into()))?;
        let relative = field("verification_uri_complete")
            .or_else(|| field("verification_uri"))
            .ok_or_else(|| AuthError::Temporary("Incomplete device sign-in response.".into()))?;
        let base = url::Url::parse(console).map_err(|e| AuthError::Temporary(e.to_string()))?;
        let url = base
            .join(relative)
            .map_err(|e| AuthError::Temporary(format!("Invalid device sign-in URL: {e}")))?
            .to_string();
        let expires = reply["expires_in"].as_u64().filter(|n| *n > 0).unwrap_or(600) as f64;
        let interval = reply["interval"].as_u64().unwrap_or(5).clamp(0, 60);
        Ok(Login {
            provider: self,
            callback: None,
            url,
            redirect: String::new(),
            state: String::new(),
            verifier: String::new(),
            device: Some(DeviceLogin {
                code: code.to_string(),
                interval: Duration::from_secs(interval),
                expires_at: util::now() + expires,
            }),
        })
    }

    fn request(self, url: &str, fields: &[(&str, &str)]) -> Result<Value, AuthError> {
        let timeout = Duration::from_secs(30);
        let result = match self {
            Self::Codex | Self::OpenCode => http::post_form(url, fields, timeout),
            Self::ClaudeCode => return Err(self.need_login()),
            Self::Claude => http::post_json(url, &Value::from_iter(fields.iter().copied()), timeout),
        };
        // An error body can echo code, verifier or token. Only display the HTTP status.
        result.map_err(|e| match e {
            HttpError::Status { status, body } => {
                if error_code(&body).is_some_and(|c| super::TERMINAL_REFRESH_ERRORS.contains(&c.as_str())) {
                    self.need_login()
                } else {
                    AuthError::Temporary(format!("{} token request failed (HTTP {status}).", self.label()))
                }
            }
            _ => AuthError::Temporary(format!("{} token request failed. Check your connection.", self.label())),
        })
    }

    fn record(self, reply: &Value, previous: Option<&str>) -> Result<Value, AuthError> {
        let invalid = || AuthError::Temporary(format!("Incomplete {} token response.", self.label()));
        let field = |name: &str| reply[name].as_str().filter(|s| !s.trim().is_empty());
        let access = field("access_token").ok_or_else(invalid)?;
        let refresh = field("refresh_token").or(previous).ok_or_else(invalid)?;
        let seconds = reply["expires_in"].as_u64().filter(|n| *n > 0).ok_or_else(invalid)?;
        if self == Self::Claude && field("scope").is_some_and(|s| !s.split_whitespace().any(|v| v == "user:inference"))
        {
            return Err(AuthError::NeedLogin(
                "Claude did not grant user:inference. Try `freehand login claude`.".into(),
            ));
        }
        Ok(json!({"access_token": access, "refresh_token": refresh, "expires_at": util::now() + seconds as f64}))
    }
}

fn io_error(e: std::io::Error) -> AuthError {
    AuthError::Temporary(e.to_string())
}

struct DeviceLogin {
    code: String,
    interval: Duration,
    expires_at: f64,
}

pub struct Login {
    provider: OAuth,
    callback: Option<Callback>,
    pub url: String,
    redirect: String,
    state: String,
    verifier: String,
    device: Option<DeviceLogin>,
}

impl Login {
    fn pasted(&self, input: &str) -> Result<String, AuthError> {
        let bad = || AuthError::NeedLogin("The callback does not match this sign-in. Use the latest link.".into());
        let input = input.trim();
        let query = if let Some((base, query)) = input.split_once('?') {
            if !base.is_empty() && base != self.redirect {
                return Err(bad());
            }
            query
        } else if self.provider == OAuth::Claude && !input.contains('=') {
            // The hosted Claude code page can return either a code or code#state. PKCE binds a bare code.
            let (code, state) = input.split_once('#').unwrap_or((input, &self.state));
            if state != self.state || code.is_empty() {
                return Err(bad());
            }
            return Ok(code.into());
        } else {
            input
        };
        let q = query_params(query);
        if q.contains_key("error") || q.get("state").and_then(Value::as_str) != Some(&self.state) {
            return Err(bad());
        }
        q.get("code").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(bad)
    }

    pub fn finish(self, store: &Store, input: Option<&str>, cancelled: &dyn Fn() -> bool) -> Result<(), AuthError> {
        if self.provider == OAuth::OpenCode {
            return self.finish_device(store, cancelled, OPENCODE_TOKEN_URL);
        }
        let url = self.provider.token_url();
        self.finish_at(store, input, cancelled, url)
    }

    fn finish_device(self, store: &Store, cancelled: &dyn Fn() -> bool, url: &str) -> Result<(), AuthError> {
        let p = self.provider;
        let device = self.device.ok_or_else(|| AuthError::Temporary("Incomplete device sign-in attempt.".into()))?;
        let mut interval = device.interval;
        loop {
            if cancelled() {
                return Err(AuthError::Temporary("Sign-in cancelled.".into()));
            }
            if util::now() >= device.expires_at {
                return Err(AuthError::NeedLogin(format!("{} sign-in timed out. Try again.", p.label())));
            }
            let fields = [
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("device_code", device.code.as_str()),
                ("client_id", p.client()),
            ];
            match http::post_form(url, &fields, Duration::from_secs(30)) {
                Ok(reply) => {
                    let record = p.record(&reply, None)?;
                    return store.save_oauth(p, record, cancelled);
                }
                Err(HttpError::Status { status, body }) => {
                    let data: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    match data["error"].as_str() {
                        Some("authorization_pending") => {}
                        Some("slow_down") => interval += Duration::from_secs(5),
                        Some("expired_token") => {
                            return Err(AuthError::NeedLogin(format!("{} sign-in timed out. Try again.", p.label())))
                        }
                        Some("access_denied") => {
                            return Err(AuthError::NeedLogin(format!("{} sign-in declined.", p.label())))
                        }
                        _ if status == 400 && error_code(&body).is_some_and(|c| c == "invalid_grant") => {
                            return Err(AuthError::NeedLogin(format!(
                                "{} sign-in expired. Run `freehand login {}` again.",
                                p.label(),
                                p.id()
                            )))
                        }
                        _ => {
                            return Err(AuthError::Temporary(format!("{} sign-in failed (HTTP {status}).", p.label())))
                        }
                    }
                }
                Err(_) => {
                    return Err(AuthError::Temporary(format!("{} sign-in failed. Check your connection.", p.label())))
                }
            }
            let wait_until = util::now() + interval.as_secs_f64();
            while util::now() < wait_until {
                if cancelled() {
                    return Err(AuthError::Temporary("Sign-in cancelled.".into()));
                }
                std::thread::sleep(Duration::from_millis(100).min(interval));
            }
        }
    }

    fn finish_at(
        mut self,
        store: &Store,
        input: Option<&str>,
        cancelled: &dyn Fn() -> bool,
        url: &str,
    ) -> Result<(), AuthError> {
        let check = || if cancelled() { Err(AuthError::Temporary("Sign-in cancelled.".into())) } else { Ok(()) };
        check()?;
        let code = if let Some(cb) = self.callback.take() {
            let q = cb.wait(Duration::from_secs(600), cancelled)?;
            if q.contains_key("error") {
                return Err(AuthError::NeedLogin("Sign-in declined.".into()));
            }
            q["code"].as_str().unwrap_or_default().to_string()
        } else {
            self.pasted(input.unwrap_or_default())?
        };
        check()?;
        let p = self.provider;
        let mut fields = vec![
            ("grant_type", "authorization_code"),
            ("client_id", p.client()),
            ("code", &code),
            ("redirect_uri", &self.redirect),
            ("code_verifier", &self.verifier),
        ];
        if p == OAuth::Claude {
            fields.push(("state", &self.state));
        }
        let record = p.record(&p.request(url, &fields)?, None)?;
        store.save_oauth(p, record, cancelled)
    }
}

impl Store {
    pub(super) fn save_oauth(&self, p: OAuth, record: Value, cancelled: &dyn Fn() -> bool) -> Result<(), AuthError> {
        let _lock = self.locked().map_err(io_error)?;
        if cancelled() {
            return Err(AuthError::Temporary("Sign-in cancelled.".into()));
        }
        let mut data = self.load();
        let records = data
            .entry("oauth")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| AuthError::Temporary("Invalid OAuth section in auth.json. Nothing saved.".into()))?;
        records.insert(p.id().into(), record);
        self.save(&data).map_err(io_error)
    }

    pub fn has_oauth(&self, p: OAuth) -> bool {
        let key = if p == OAuth::ClaudeCode { "binary" } else { "refresh_token" };
        self.load_arc().get("oauth").is_some_and(|v| v[p.id()][key].as_str().is_some_and(|s| !s.is_empty()))
    }

    pub fn remove_oauth(&self, p: OAuth) -> std::io::Result<()> {
        let _lock = self.locked()?;
        let mut data = self.load();
        if let Some(records) = data.get_mut("oauth").and_then(Value::as_object_mut) {
            records.remove(p.id());
            self.save(&data)?;
        }
        Ok(())
    }

    pub fn oauth_token(&self, p: OAuth, force: bool) -> Result<String, AuthError> {
        if p == OAuth::ClaudeCode {
            return Err(p.need_login());
        }
        self.oauth_token_at(p, force, p.token_url())
    }

    fn oauth_token_at(&self, p: OAuth, force: bool, url: &str) -> Result<String, AuthError> {
        let fresh = |r: &Value| {
            r["expires_at"].as_f64().unwrap_or_default() > util::now() + super::REFRESH_MARGIN_S
                && r["access_token"].as_str().is_some_and(|s| !s.is_empty())
                && r["refresh_token"].as_str().is_some_and(|s| !s.is_empty())
        };
        let seen_access = {
            let data = self.load_arc();
            let seen = data.get("oauth").map(|o| &o[p.id()]).unwrap_or(&Value::Null);
            if !force && fresh(seen) {
                return Ok(seen["access_token"].as_str().unwrap_or_default().into());
            }
            seen["access_token"].as_str().map(str::to_owned)
        };
        // Refresh tokens rotate. Re-read after taking the cross-process lock so another window can win.
        let _lock = self.locked().map_err(io_error)?;
        let mut data = self.load();
        let current = data.get("oauth").map(|o| o[p.id()].clone()).unwrap_or_default();
        let refresh = current["refresh_token"].as_str().filter(|v| !v.is_empty()).ok_or_else(|| p.need_login())?;
        if fresh(&current) && seen_access.as_deref() != current["access_token"].as_str() {
            return Ok(current["access_token"].as_str().unwrap_or_default().into());
        }
        let fields = [("grant_type", "refresh_token"), ("client_id", p.client()), ("refresh_token", refresh)];
        let reply = match p.request(url, &fields) {
            Err(e @ AuthError::NeedLogin(_)) => {
                if let Some(records) = data.get_mut("oauth").and_then(Value::as_object_mut) {
                    records.remove(p.id());
                    self.save(&data).map_err(io_error)?;
                }
                return Err(e);
            }
            other => other?,
        };
        let updated = p.record(&reply, Some(refresh))?;
        let access = updated["access_token"].as_str().unwrap_or_default().to_owned();
        data.get_mut("oauth").unwrap()[p.id()] = updated;
        self.save(&data).map_err(io_error)?;
        Ok(access)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const DIRECT: [OAuth; 2] = [OAuth::Codex, OAuth::Claude];
    use crate::common::{serve, Reply};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn pkce_and_pasted_callbacks_are_bound_to_the_attempt() {
        for provider in DIRECT {
            let login = provider.begin(1455, true).unwrap();
            let (base, query) = login.url.split_once('?').unwrap();
            let params = query_params(query);
            assert_eq!(params["client_id"], provider.client());
            assert_eq!(params["code_challenge_method"], "S256");
            assert!(params["code_challenge"] == b64url(&Sha256::digest(login.verifier.as_bytes())));
            assert!(!login.url.contains(&login.verifier));
            assert!(login.state != login.verifier);
            let callback = format!("{}?code=a%2Bb&state={}", login.redirect, login.state);
            assert_eq!(login.pasted(&callback).unwrap(), "a+b");
            assert!(login.pasted("?code=x&state=wrong").is_err());
            assert!(login.pasted("?code=x").is_err());
            assert!(login.pasted(&format!("{callback}&error=denied")).is_err());
            assert!(login.pasted(&callback.replace(&login.redirect, "https://example.org")).is_err());
            assert!(provider.begin(1455, true).unwrap().pasted(&callback).is_err());
            match provider {
                OAuth::ClaudeCode | OAuth::OpenCode => unreachable!(),
                OAuth::Claude => {
                    assert_eq!(base, "https://claude.com/cai/oauth/authorize");
                    assert_eq!(params["redirect_uri"], CLAUDE_MANUAL);
                    assert!(params["scope"].as_str().unwrap().split_whitespace().any(|s| s == "user:inference"));
                    assert_eq!(login.pasted("abc").unwrap(), "abc");
                    assert_eq!(login.pasted(&format!("abc#{}", login.state)).unwrap(), "abc");
                    assert!(login.pasted("abc#other").is_err());
                }
                OAuth::Codex => {
                    assert_eq!(base, "https://auth.openai.com/oauth/authorize");
                    assert_eq!(params["redirect_uri"], "http://localhost:1455/auth/callback");
                    assert!(login.pasted("abc").is_err());
                }
            }
        }
    }

    fn browser_code(p: OAuth) -> Login {
        let login = p.begin(0, false).unwrap();
        let url = login.redirect.replace("localhost", "127.0.0.1");
        let agent = http::agent_for(&url, Duration::from_secs(2));
        let request = |state: &str| match agent.get(&format!("{url}?code=abc&state={state}")).call() {
            Ok(r) | Err(ureq::Error::Status(_, r)) => r.status(),
            Err(_) => panic!("loopback request failed"),
        };
        assert_eq!(request("bad"), 400);
        assert_eq!(request(&login.state), 200);
        login
    }

    #[test]
    fn cancellation_before_exchange_does_not_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(Some(dir.path()));
        let fake = serve(vec![]);
        let login = browser_code(OAuth::Codex);
        assert!(login.finish_at(&store, None, &|| true, &fake.base).is_err());
        assert!(fake.requests.lock().unwrap().is_empty());
        assert!(!store.path.exists());
    }

    #[test]
    fn browser_logins_coexist_and_local_logout_removes_only_the_chosen_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(Some(dir.path()));
        for p in DIRECT {
            let fake = serve(vec![reply(json!({"access_token":random_token(12),
                "refresh_token":random_token(12),"expires_in":3600}))]);
            browser_code(p).finish_at(&store, None, &|| false, &fake.base).unwrap();
            assert_eq!(fake.requests.lock().unwrap()[0].body["grant_type"], "authorization_code");
        }
        assert!(DIRECT.iter().all(|&p| store.has_oauth(p)));
        store.remove_oauth(OAuth::Codex).unwrap();
        assert!(!store.has_oauth(OAuth::Codex));
        assert!(store.has_oauth(OAuth::Claude));
    }

    fn reply(body: Value) -> Reply {
        Reply::Status(200, body.to_string())
    }

    #[test]
    fn exchange_refresh_rotation_and_terminal_errors_are_provider_specific() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(Some(dir.path()));
        store.set_api_key("TEST", Some(&random_token(12))).unwrap();
        for p in DIRECT {
            let login = p.begin(1455, true).unwrap();
            let state = login.state.clone();
            let verifier = login.verifier.clone();
            let input = format!("?code=abc&state={state}");
            let (access, refresh, rotated) = (random_token(12), random_token(12), random_token(12));
            let fake = serve(vec![
                reply(json!({"access_token":access,"refresh_token":refresh,"expires_in":3600})),
                reply(json!({"access_token":random_token(12),"refresh_token":rotated,"expires_in":1})),
                reply(json!({"access_token":random_token(12),"expires_in":3600})),
                Reply::Status(503, rotated.clone()),
                Reply::Status(400, json!({"error":"invalid_grant"}).to_string()),
            ]);
            login.finish_at(&store, Some(&input), &|| false, &fake.base).unwrap();
            assert_eq!(std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777, 0o600);
            assert!(store.has_oauth(p));
            assert!(!store.has_login());
            assert!(store.oauth_token_at(p, false, &fake.base).unwrap() == access);
            assert_eq!(fake.requests.lock().unwrap().len(), 1);
            store.oauth_token_at(p, true, &fake.base).unwrap();
            store.oauth_token_at(p, false, &fake.base).unwrap();
            let error = store.oauth_token_at(p, true, &fake.base).unwrap_err();
            assert!(!error.to_string().contains(&rotated));
            assert!(store.has_oauth(p));
            assert!(matches!(store.oauth_token_at(p, true, &fake.base), Err(AuthError::NeedLogin(_))));
            assert!(!store.has_oauth(p));
            assert!(store.api_keys().contains_key("TEST"));
            let requests = fake.requests.lock().unwrap();
            let first = &requests[0];
            let content = first.header("content-type").unwrap();
            match p {
                OAuth::ClaudeCode | OAuth::OpenCode => unreachable!(),
                OAuth::Claude => {
                    assert!(content.starts_with("application/json"));
                    assert!(first.body["state"] == state);
                }
                OAuth::Codex => assert!(content.starts_with("application/x-www-form-urlencoded")),
            }
            assert!(first.body["code_verifier"] == verifier);
            assert_eq!(first.body["grant_type"], "authorization_code");
            assert_eq!(first.body["client_id"], p.client());
            assert!(requests[1].body["refresh_token"] == refresh);
            for r in &requests[2..] {
                assert_eq!(r.body["grant_type"], "refresh_token");
                assert!(r.body["refresh_token"] == rotated);
            }
        }
    }

    #[test]
    fn reject_incomplete_or_profile_only_tokens() {
        let mut response = json!({"access_token":random_token(12),"expires_in":3600});
        assert!(OAuth::Codex.record(&response, None).is_err());
        response["scope"] = json!("user:profile");
        assert!(OAuth::Claude.record(&response, Some(&random_token(12))).is_err());
    }

    #[test]
    fn explicit_oauth_refuses_mixed_credentials_and_endpoints() {
        for p in OAuth::ALL {
            let mut cfg = json!({"provider":p.provider(), "auth":p.id()});
            if let Some(base) = p.api_base() {
                cfg["api_base"] = json!(base);
            }
            assert_eq!(OAuth::selected(cfg.as_object().unwrap()).unwrap(), Some(p));
            let wrong_provider = if p.provider() == "anthropic" { "openai-responses" } else { "anthropic" };
            for (k, v) in [
                ("provider", json!(wrong_provider)),
                ("api_base", json!("https://proxy.example/v1")),
                ("api_key_env", json!("OTHER_KEY")),
                ("gateway", json!({"api_base":"https://proxy.example"})),
            ] {
                let mut invalid = cfg.clone();
                invalid[k] = v;
                assert!(OAuth::selected(invalid.as_object().unwrap()).is_err());
            }
        }
        let missing_base = json!({"provider":"openai-chat", "auth":"opencode"});
        assert!(OAuth::selected(missing_base.as_object().unwrap()).is_err());
    }

    #[test]
    fn opencode_device_login_polls_until_approved_and_saves_rotating_tokens() {
        let fake = serve(vec![
            reply(json!({"device_code":"dev-code","user_code":"ABCD-EFGH",
                "verification_uri_complete":"/console/device?user_code=ABCD-EFGH","expires_in":600,"interval":0})),
            Reply::Status(400, json!({"error":"authorization_pending"}).to_string()),
            reply(json!({"access_token":"st_test","refresh_token":"rt_test","expires_in":3600})),
            reply(json!({"access_token":"st_next","refresh_token":"rt_next","expires_in":3600})),
            Reply::Status(400, json!({"error":"invalid_grant","error_description":"expired"}).to_string()),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(Some(dir.path()));
        let login = OAuth::OpenCode.begin_device(&fake.base).unwrap();
        assert_eq!(login.url, format!("{}/console/device?user_code=ABCD-EFGH", fake.base));
        login.finish_device(&store, &|| false, &format!("{}/auth/device/token", fake.base)).unwrap();
        assert!(store.has_oauth(OAuth::OpenCode));
        assert_eq!(store.oauth_token_at(OAuth::OpenCode, false, &fake.base).unwrap(), "st_test");
        assert_eq!(store.oauth_token_at(OAuth::OpenCode, true, &fake.base).unwrap(), "st_next");
        assert!(matches!(store.oauth_token_at(OAuth::OpenCode, true, &fake.base), Err(AuthError::NeedLogin(_))));
        assert!(!store.has_oauth(OAuth::OpenCode));
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests[0].path, "/auth/device/code");
        assert_eq!(requests[0].body["client_id"], "opencode-cli");
        assert_eq!(requests[0].body["supports_org_scope"], true);
        assert_eq!(requests[1].path, "/auth/device/token");
        assert_eq!(requests[1].body["grant_type"], "urn:ietf:params:oauth:grant-type:device_code");
        assert_eq!(requests[1].body["device_code"], "dev-code");
        assert_eq!(requests[1].body["client_id"], "opencode-cli");
        assert_eq!(requests[3].body["grant_type"], "refresh_token");
        assert_eq!(requests[3].body["refresh_token"], "rt_test");
        assert_eq!(requests[3].body["client_id"], "opencode-cli");
    }
}
