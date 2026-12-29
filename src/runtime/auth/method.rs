//! How a config signs its requests: the one place that reads its "auth" setting. The agent, the model lists, the
//! checks before a session and every status line ask here, so they cannot disagree on which credential is used.
use super::{external, google_problem, google_token, oauth::OAuth, AuthError, Store};
use crate::runtime::{agent::plan_signs, cliproxy, providers};
use crate::util::Obj;
use serde_json::Value;

/// The "auth" settings that take their credential from another tool. "auto" never picks one: a cloud account found
/// on the machine must not start paying for requests because a key is missing.
pub const EXTERNAL: [Method; 3] = [Method::Aws, Method::Azure, Method::Command];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    OAuth(OAuth),
    /// The official Copilot SDK signs its own requests.
    Copilot,
    Google,
    Aws,
    Azure,
    Command,
    ChatGpt,
    CliProxy,
    /// An API key from the environment or auth.json. `bearer`: sent as `Authorization: Bearer` where the API's own
    /// header is another one, for gateways that take only that.
    Key {
        bearer: bool,
    },
    None,
}

fn mode(cfg: &Obj) -> &str {
    cfg.get("auth").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("auto")
}

fn provider(cfg: &Obj) -> &str {
    cfg.get("provider").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or(providers::RESPONSES)
}

/// What an external sign-in reads from: an AWS profile, an Entra tenant, or the command.
fn source(cfg: &Obj) -> Option<&str> {
    cfg.get("auth_source").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

impl Method {
    /// An error is an OAuth sign-in on an address it must not be sent to.
    pub fn of(cfg: &Obj) -> Result<Self, AuthError> {
        if provider(cfg) == providers::COPILOT {
            return Ok(Self::Copilot);
        }
        if let Some(p) = OAuth::selected(cfg)? {
            return Ok(Self::OAuth(p));
        }
        let mode = mode(cfg);
        if let Some(external) = Self::external(mode) {
            return Ok(external);
        }
        Ok(match mode {
            "google" => Self::Google,
            _ if plan_signs(cfg) => Self::ChatGpt,
            "auto" | "api_key" | "bearer" if cliproxy::active(cfg) => Self::CliProxy,
            "auto" | "api_key" => Self::Key { bearer: false },
            "bearer" => Self::Key { bearer: true },
            _ => Self::None,
        })
    }

    pub fn external(mode: &str) -> Option<Self> {
        EXTERNAL.into_iter().find(|m| m.id() == mode)
    }

    /// The name a request carries with it: what the provider picks its headers by and meta.json records.
    pub fn id(self) -> &'static str {
        match self {
            Self::OAuth(p) => p.id(),
            Self::Copilot => "copilot",
            Self::Google => "google",
            Self::Aws => "aws",
            Self::Azure => "azure",
            Self::Command => "command",
            Self::ChatGpt => "chatgpt",
            Self::CliProxy | Self::Key { bearer: false } => "api_key",
            Self::Key { bearer: true } => "bearer",
            Self::None => "none",
        }
    }

    /// For a sign-in of another tool, its name in a status line.
    pub fn external_label(self, cfg: &Obj) -> Option<String> {
        Some(match (self, source(cfg)) {
            (Self::Aws, Some(profile)) => format!("AWS profile {profile}"),
            (Self::Aws, None) => "AWS sign-in".into(),
            (Self::Azure, _) => "Microsoft Entra sign-in".into(),
            // not the command itself: it can name an account or a vault
            (Self::Command, _) => "key from a command".into(),
            _ => return None,
        })
    }

    /// What to do about a sign-in of another tool that the service refused.
    pub fn external_fix(self, cfg: &Obj) -> Option<String> {
        Some(match self {
            Self::Google => "Run `gcloud auth application-default login`, and check the account's access.".into(),
            Self::Aws => format!(
                "Run `aws sso login{}`, and check that the account may use this model in this region.",
                source(cfg).map(|p| format!(" --profile {p}")).unwrap_or_default()
            ),
            Self::Azure => "Run `az login`, and check the account's role on this resource.".into(),
            Self::Command => "Check what the command in \"auth_source\" prints.".into(),
            _ => return None,
        })
    }

    /// Why this sign-in must not be sent to the config's address.
    pub fn address_problem(self, cfg: &Obj) -> Option<String> {
        match self {
            Self::Aws => external::aws_address_problem(cfg),
            Self::Azure => external::azure_address_problem(cfg),
            _ => None,
        }
    }

    /// Why a sign-in of another tool cannot be used, as far as that shows without running it or using the network.
    pub fn external_problem(self, cfg: &Obj) -> Option<String> {
        self.address_problem(cfg).or_else(|| match self {
            Self::Google => google_problem(),
            Self::Aws => external::aws_missing(source(cfg).unwrap_or("")),
            Self::Azure => external::azure_missing(source(cfg).unwrap_or("")),
            Self::Command => external::command_problem(cfg),
            _ => None,
        })
    }

    /// The secret for the next request and the credential's `id`. "none" when there is no key to send.
    pub fn credential(self, cfg: &Obj, force_refresh: bool) -> Result<(Option<String>, &'static str), AuthError> {
        let token = match self {
            Self::Copilot | Self::None | Self::OAuth(OAuth::ClaudeCode) => None,
            Self::OAuth(p) => Some(Store::default().oauth_token(p, force_refresh)?),
            Self::Google => Some(google_token(force_refresh)?),
            Self::Aws => Some(external::aws_token(cfg, force_refresh)?),
            Self::Azure => Some(external::azure_token(cfg, force_refresh)?),
            Self::Command => Some(external::command_key(cfg, force_refresh)?),
            Self::ChatGpt => Some(Store::default().access_token(force_refresh)?),
            Self::CliProxy => Some(cliproxy::request_key(cfg).map_err(AuthError::NeedLogin)?),
            Self::Key { .. } => match providers::key_env(cfg, provider(cfg)).map(|e| providers::request_key(&e)) {
                Some(Ok(Some(key))) => Some(key),
                Some(Err(e)) => return Err(e),
                _ => return Ok((None, Self::None.id())),
            },
        };
        Ok((token, self.id()))
    }
}

/// Whether a request refused with *status* is worth one more with a new token of this *kind*.
pub fn renews(kind: &str, status: u16) -> bool {
    match status {
        // a key, or an SDK's own sign-in, is as good as it gets
        401 => !matches!(kind, "api_key" | "bearer" | "none" | "copilot" | "claude-code"),
        403 => kind == "aws", // Bedrock's answer to an expired token
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(cfg: Value) -> Method {
        Method::of(cfg.as_object().unwrap()).unwrap()
    }

    #[test]
    fn every_token_that_can_be_renewed_is_renewed_after_a_401() {
        for p in OAuth::ALL.into_iter().filter(|p| *p != OAuth::ClaudeCode) {
            assert!(renews(p.id(), 401), "{}", p.label());
        }
        for m in EXTERNAL.into_iter().chain([Method::ChatGpt, Method::Google]) {
            assert!(renews(m.id(), 401), "{m:?}");
        }
        for m in [Method::Key { bearer: false }, Method::Key { bearer: true }, Method::None, Method::Copilot] {
            assert!(!renews(m.id(), 401), "{m:?}");
        }
        assert!(renews("aws", 403) && !renews("azure", 403) && !renews("aws", 500));
    }

    #[test]
    fn the_auth_setting_names_the_method() {
        let base = "https://gateway.example/v1";
        for (mode, method) in [
            ("aws", Method::Aws),
            ("azure", Method::Azure),
            ("command", Method::Command),
            ("bearer", Method::Key { bearer: true }),
            ("api_key", Method::Key { bearer: false }),
            ("auto", Method::Key { bearer: false }),
            ("google", Method::Google),
            ("none", Method::None),
            ("a-later-version", Method::None),
        ] {
            assert_eq!(of(json!({"provider":"anthropic","api_base":base,"auth":mode})), method, "{mode}");
        }
        assert_eq!(of(json!({"provider":"copilot","auth":"aws"})), Method::Copilot);
        assert!(Method::of(json!({"auth":"claude","api_base":base}).as_object().unwrap()).is_err());
    }
}
