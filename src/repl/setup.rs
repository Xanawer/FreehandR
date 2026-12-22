//! Interactive sign-in uses the same credential store and service presets as the command line.
use super::Repl;
use crate::cli;
use crate::runtime::{auth, auth::oauth::OAuth, copilot};
use crate::services::keyed_services;
use crate::session;
use crate::tui::{self, Choices, ScreenLog};
use crate::util;
use serde_json::{json, Map, Value};
use std::sync::atomic::Ordering;
use std::time::Duration;

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

/// What signs a service's requests: a pasted key, or the "auth" setting and what it reads from.
enum Signed {
    Key,
    By(&'static str, Option<String>),
    Cancelled,
}

impl Repl {
    pub(super) fn report(&self, text: &str, style: &str) {
        self.renderer.lock().unwrap().info(&crate::render::clean(text), style);
    }

    pub(super) fn titles(&self, arg: &str) {
        let modes = session::TITLE_MODES;
        let settings = session::load_settings();
        let signed_in = auth::Store::default().has_login();
        let default = session::default_title_mode(signed_in);
        let current = session::title_preference(&settings).unwrap_or(default);
        let mut mode = arg;
        if arg.is_empty() {
            let details = ["keep the first line", "use the chat model", "use GPT-6.2 Sol on your ChatGPT plan"];
            let rows = modes
                .iter()
                .zip(details)
                .map(|(&name, detail)| {
                    let suffix = if name == default { " (default)" } else { "" };
                    (name.to_owned(), format!("{detail}{suffix}"))
                })
                .collect();
            let at = modes.iter().position(|m| *m == current).unwrap_or_default();
            let picker = Choices::new("Conversation titles", rows)
                .subtitle("One extra request with excerpts from the message and reply.")
                .initial(at)
                .fixed();
            mode = self.log.as_deref().and_then(|log| picker.pick(log)).map(|i| modes[i]).unwrap_or(current);
        }
        if !modes.contains(&mode) {
            return self.report("Usage: /titles auto | codex | off", "err");
        }
        if mode != current || !arg.is_empty() {
            if let Err(e) = session::save_setting("session_titles", json!(mode)) {
                return self.report(&e, "err");
            }
        }
        self.report(&format!("Conversation titles: {mode}"), "");
        if mode == "codex" && !signed_in {
            self.report(
                "Sign in with ChatGPT using /login to generate titles. Until then, chats use the first line.",
                "dim",
            );
        }
    }

    pub(super) fn login(&mut self) -> bool {
        let Some(log) = self.log.clone() else {
            self.say("Use freehand login in a terminal.");
            return false;
        };
        let missing = session::credentials_problem(&self.agent.cfg).is_some();
        let rows = pairs(&[
            ("Continue with ChatGPT", "your Plus or Pro plan; opens the browser"),
            ("Paste an OpenAI API key", "kept in auth.json, never shown"),
            ("Paste an Anthropic API key", "for Claude models; kept the same way"),
            (
                "Another service: OpenRouter, Bedrock, Azure…",
                "its API key or cloud account; or a gateway or local server",
            ),
            ("Continue with GitHub Copilot", "your Copilot subscription; requires the optional official SDK"),
            ("Use CLIProxy for new sessions", "check the local model pool using its client key"),
            ("Continue with Codex", "OpenAI OAuth; use for new sessions"),
            ("Continue with Claude", "Anthropic OAuth; use for new sessions"),
            ("Use Claude Code OAuth", "use the installed Claude Code and its sign-in for new sessions"),
            ("Continue with OpenCode Go", "OpenCode account; approve the sign-in in your browser"),
        ]);
        let why = if missing { "Nothing to sign requests with yet. " } else { "" };
        let pick = Choices::new(if missing { "Set up FreehandR" } else { "Sign in" }, rows)
            .fixed()
            .subtitle(&format!("{why}Pick how the model is reached; /login brings this list back."))
            .pick(&log);
        let result = match pick {
            Some(0) => self.login_chatgpt(&log),
            Some(1) => self.login_service(&log, "openai", false),
            Some(2) => self.login_service(&log, "anthropic", false),
            Some(3) => self.other_service(&log),
            Some(4) => self.login_copilot(&log),
            Some(5) => cli::login_proxy(true).map(|msg| self.report(&msg, "ok")),
            Some(6) => self.login_oauth(&log, OAuth::Codex),
            Some(7) => self.login_oauth(&log, OAuth::Claude),
            Some(8) => self.login_oauth(&log, OAuth::ClaudeCode),
            Some(9) => self.login_oauth(&log, OAuth::OpenCode),
            _ => Ok(()),
        };
        if let Err(e) = result {
            self.report(&e, "err");
        }
        let ready = if pick.is_some() { self.adopt_credentials() } else { !missing };
        if missing && !ready {
            self.report("Nothing to sign requests with yet: /login brings the choices back.", "warn");
        }
        ready
    }

    fn other_service(&self, log: &ScreenLog) -> Result<(), String> {
        let others: Vec<_> = session::services().iter().filter(|s| !matches!(s.name, "openai" | "anthropic")).collect();
        let mut rows: Vec<_> = others.iter().map(|s| (s.label.to_owned(), s.model.unwrap_or("").to_owned())).collect();
        rows.push(("A gateway or a local server".into(), "LiteLLM, Ollama, vLLM: how to set one up".into()));
        let Some(i) = Choices::new("Which service?", rows)
            .subtitle(
                "Its API key or cloud account is asked \
            for next; a key is kept in auth.json.",
            )
            .pick(log)
        else {
            return Ok(());
        };
        if let Some(s) = others.get(i) {
            return self.login_service(log, s.name, true);
        }
        let path = session::settings_path();
        self.report(
            &format!(
                "Set api_base and provider in {} for a local server, or gateway for a server \
            that serves several model families. Use freehand login --key-env NAME to save its key.",
                path.display()
            ),
            "dim",
        );
        Ok(())
    }

    fn login_oauth(&self, log: &ScreenLog, p: OAuth) -> Result<(), String> {
        let remote = cli::remote_sign_in(auth::DEFAULT_PORT).is_some();
        if p == OAuth::ClaudeCode {
            let result = tui::wait(log, "Connecting to Claude Code", move |flag, _| {
                auth::claude_code::login(!remote, &|| flag.load(Ordering::SeqCst))
            });
            let Some(result) = result else { return Ok(()) };
            result.map_err(|e| e.to_string())?;
            session::default_oauth(p)?;
            self.report("New sessions use Claude Code OAuth.", "ok");
            return Ok(());
        }
        if p == OAuth::OpenCode {
            let login = p.begin(auth::DEFAULT_PORT, true).map_err(|e| e.to_string())?;
            let url = login.url.clone();
            let result = tui::wait(log, "Waiting for OpenCode Go sign-in", move |flag, notes| {
                let _ = notes.send(format!("Approve the sign-in in your browser:\n{url}"));
                if !remote {
                    auth::open_browser(&url);
                }
                login.finish(&auth::Store::default(), None, &|| flag.load(Ordering::SeqCst))
            });
            let Some(result) = result else { return Ok(()) };
            result.map_err(|e| e.to_string())?;
            session::default_oauth(p)?;
            self.report("Signed in. New sessions use OpenCode Go.", "ok");
            return Ok(());
        }
        let login = p.begin(auth::DEFAULT_PORT, remote).map_err(|e| e.to_string())?;
        let input = if remote {
            let title =
                if p == OAuth::Codex { "Paste the full localhost callback URL" } else { "Paste the Claude code" };
            let Some(value) = tui::ask(log, title, &format!("Open this link to sign in: {}", login.url), "", true)
            else {
                return Ok(());
            };
            Some(value)
        } else {
            None
        };
        let result = tui::wait(log, "Waiting for sign-in", move |flag, notes| {
            if !remote {
                let _ = notes.send(format!("If the browser does not open, visit:\n{}", login.url));
                auth::open_browser(&login.url);
            }
            login.finish(&auth::Store::default(), input.as_deref(), &|| flag.load(Ordering::SeqCst))
        });
        let Some(result) = result else { return Ok(()) };
        result.map_err(|e| e.to_string())?;
        session::default_oauth(p)?;
        self.report(&format!("Signed in. New sessions use {}.", p.label()), "ok");
        Ok(())
    }

    fn login_copilot(&self, log: &ScreenLog) -> Result<(), String> {
        let options = pairs(&[("Continue", "shows a GitHub device code next"), ("Cancel", "nothing is saved")]);
        if Choices::new("Keep the GitHub sign-in in a file?", options)
            .fixed()
            .subtitle(&copilot::storage_notice())
            .pick(log)
            != Some(0)
        {
            self.report("Copilot sign-in cancelled; nothing was saved.", "dim");
            return Ok(());
        }
        let result = tui::wait(log, "Waiting for GitHub Copilot sign-in", |flag, notes| {
            copilot::login(&flag, |url, code| {
                let _ = notes.send(format!("Open {url} and enter code {code}."));
                if cli::remote_sign_in(auth::DEFAULT_PORT).is_none() {
                    auth::open_browser(url);
                }
            })
        });
        let Some(result) = result else {
            self.report("Stopped waiting for the browser.", "dim");
            return Ok(());
        };
        let who = result.map_err(|e| format!("Copilot sign-in failed: {e}"))?;
        session::set_default_provider(crate::runtime::providers::COPILOT, &Map::new())?;
        self.report(&format!("Signed in with GitHub Copilot as {who}."), "dim");
        self.report("Requests use your Copilot subscription and are subject to its usage limits and billing.", "dim");
        Ok(())
    }

    fn login_chatgpt(&self, log: &ScreenLog) -> Result<(), String> {
        let result = tui::wait(log, "Waiting for the sign-in in your browser", |flag, notes| {
            let remote = cli::remote_sign_in(auth::DEFAULT_PORT);
            let open = |url: &str| {
                if remote.is_none() {
                    auth::open_browser(url);
                }
            };
            let notify = |text: &str| {
                let _ = notes.send(text.to_string());
                if let Some(hint) = &remote {
                    let _ = notes.send(hint.clone());
                }
            };
            auth::login_cancelable(
                &auth::Store::default(),
                false,
                auth::DEFAULT_PORT,
                &open,
                &notify,
                Duration::from_secs(600),
                &|| flag.load(Ordering::SeqCst),
            )
        });
        let Some(result) = result else {
            self.report("Stopped waiting for the browser.", "dim");
            return Ok(());
        };
        let (account, first) = result.map_err(|e| format!("Sign-in failed: {e}"))?;
        if !util::truthy(account.get("plan_usage")) {
            return Err("Plan usage was not granted. /login again and allow it, or save an API key.".into());
        }
        let who = account
            .get("email")
            .and_then(Value::as_str)
            .or_else(|| account.get("subject").and_then(Value::as_str))
            .unwrap_or("");
        self.report(&format!("Signed in with ChatGPT as {who}."), "ok");
        if first {
            self.report(
                &format!("Freehand's requests count toward your ChatGPT plan usage. Manage usage: {}", auth::USAGE_URL),
                "bold",
            );
        }
        Ok(())
    }

    fn login_service(&self, log: &ScreenLog, name: &str, default: bool) -> Result<(), String> {
        let svc = session::service(name).ok_or_else(|| format!("Unknown service: {name}"))?;
        let label = svc.label;
        let mut places = vec![];
        for (place, offered) in session::service_places(name) {
            let detail = match place.as_str() {
                "region" => "Where its models are called, like us-east-1 or eu-west-1.",
                "resource" => "Your resource's name, as it appears in its endpoint address.",
                "project" => "Your Google Cloud project's ID.",
                _ => "",
            };
            let Some(value) = tui::ask(log, &format!("{label} {place}"), detail, &offered, false) else {
                return Ok(());
            };
            if let Some(problem) = session::place_problem(&place, &value) {
                return Err(problem.to_string());
            }
            places.push((place, value));
        }
        let model = if svc.deployment {
            let Some(value) = tui::ask(
                log,
                &format!("{label} deployment name"),
                "The name the model was given when it was deployed.",
                svc.model.unwrap_or(""),
                false,
            ) else {
                return Ok(());
            };
            Some(value)
        } else {
            None
        };
        if svc.auth == Some("google") {
            let project = places.iter().find(|(k, _)| k == "project").map(|(_, v)| v.as_str()).unwrap_or("");
            self.report(&cli::use_google(svc, project, false)?, "ok");
            if let Some(problem) = auth::google_problem() {
                self.report(&problem, "dim");
            }
            return Ok(());
        }
        let mut saved = match self.other_sign_in(log, svc)? {
            Signed::Cancelled => return Ok(()),
            Signed::By(mode, source) => {
                let (places, model) = (places.clone(), model.clone());
                let done = tui::wait(log, "Checking the sign-in", move |_, _| {
                    cli::save_signed(svc, (mode, source.as_deref()), default, &places, model.as_deref())
                });
                let Some(done) = done else { return Ok(()) };
                done?
            }
            Signed::Key => {
                let Some(saved) = self.ask_key(log, svc, default, &places, model.as_deref())? else { return Ok(()) };
                saved
            }
        };
        self.report(&saved.said.remove(0), "ok");
        for line in saved.said {
            self.report(&line, "dim");
        }
        if saved.other {
            let question = format!("Use {label} for new sessions?");
            let rows = vec![
                ("Yes".into(), format!("new sessions use {label} and its models")),
                ("No".into(), "keep the provider you have".into()),
            ];
            if Choices::new(&question, rows).fixed().pick(log) == Some(0) {
                session::set_default_provider(svc.provider, &saved.settings)?;
                self.report(&format!("New sessions use {label}."), "dim");
            }
        }
        Ok(())
    }

    /// For a service that also takes a cloud account: which one signs its requests.
    fn other_sign_in(&self, log: &ScreenLog, svc: &'static session::Service) -> Result<Signed, String> {
        let Some(mode) = svc.sign_in else { return Ok(Signed::Key) };
        let account = match mode {
            "aws" => ("AWS sign-in", "a profile of the AWS CLI: SSO, a role or access keys"),
            _ => ("Microsoft Entra sign-in", "the account of the Azure CLI, or an app in the environment"),
        };
        let rows = pairs(&[
            account,
            ("API key", "paste it; kept in auth.json"),
            ("Key from a command", "a password manager or a company sign-in prints it when it is needed"),
        ]);
        let title = format!("How are requests to {} signed?", svc.label);
        match Choices::new(&title, rows).fixed().pick(log) {
            // Credentials in the environment are no profile, and naming one would pass them over.
            Some(0) if mode == "aws" && std::env::var_os("AWS_ACCESS_KEY_ID").is_none() => {
                let offered = std::env::var("AWS_PROFILE").unwrap_or_else(|_| "default".into());
                let detail = "As `aws configure list-profiles` shows it.";
                let profile = tui::ask(log, "AWS profile", detail, &offered, false);
                Ok(profile.map_or(Signed::Cancelled, |p| Signed::By(mode, Some(p))))
            }
            Some(0) => Ok(Signed::By(mode, None)),
            Some(1) => Ok(Signed::Key),
            Some(2) => {
                let detail = "It runs in a shell and prints only the key, like: op read op://work/bedrock/key";
                let command = tui::ask(log, "Command that prints the key", detail, "", false);
                Ok(command.map_or(Signed::Cancelled, |c| Signed::By("command", Some(c))))
            }
            _ => Ok(Signed::Cancelled),
        }
    }

    fn ask_key(
        &self,
        log: &ScreenLog,
        svc: &session::Service,
        default: bool,
        places: &[(String, String)],
        model: Option<&str>,
    ) -> Result<Option<cli::Saved>, String> {
        let label = svc.label;
        let env = svc.api_key_env.ok_or("This service has no key variable.")?;
        let path = auth::Store::default().path;
        let title = format!("{label} API key");
        let detail = format!(
            "Paste or type it; it is not shown. It is saved in {}, which only your account can read.",
            path.display()
        );
        let Some(key) = tui::ask(log, &title, &detail, "", true) else {
            self.report("No key given; nothing was saved.", "dim");
            return Ok(None);
        };
        let mut saved = cli::save_key(svc, &key, default, places, model)?;
        drop(key);
        saved.said[0] = format!("{label} API key saved in {}.", path.display());
        if std::env::var_os(env).is_some() {
            saved.said.push(format!("{env} is set in the environment and comes first."));
        }
        Ok(Some(saved))
    }

    fn adopt_credentials(&mut self) -> bool {
        if session::credentials_problem(&self.agent.cfg).is_none() {
            return true;
        }
        if !self.agent.items.is_empty() {
            return false;
        }
        let mut overrides = Map::new();
        overrides.insert("project_instructions".into(), json!(self.trusted()));
        let cfg = session::new_config(&self.cwd, true, &overrides);
        if session::credentials_problem(&cfg).is_some() {
            return false;
        }
        let Ok(dir) = session::create(Some(&self.cwd), true, &overrides, true) else { return false };
        self.switch_to(dir);
        let ready = session::credentials_problem(&self.agent.cfg).is_none();
        if ready {
            self.report(
                &format!("This session now uses {} ({}).", self.agent.model(), self.agent.provider.name()),
                "dim",
            );
        }
        ready
    }

    pub(super) fn logout(&mut self) {
        let Some(log) = self.log.clone() else {
            self.say("Use freehand logout in a terminal.");
            return;
        };
        let store = auth::Store::default();
        enum Saved {
            ChatGPT,
            Login(OAuth),
            Key(String),
        }
        let mut found = vec![];
        for p in OAuth::ALL {
            if store.has_oauth(p) {
                let note =
                    if p == OAuth::ClaudeCode { "disconnect without signing out" } else { "remove local sign-in" };
                found.push((Saved::Login(p), p.label().into(), note.into()));
            }
        }
        if store.has_login() {
            let account = store.active().unwrap_or_default();
            let email = account.get("email").and_then(Value::as_str).unwrap_or("");
            found.push((Saved::ChatGPT, "ChatGPT sign-in".to_string(), email.to_string()));
        }
        let mut names = store.api_keys().into_iter().map(|p| p.0).collect::<Vec<_>>();
        names.sort();
        for name in names {
            let label = keyed_services()
                .find(|(_, env)| *env == name)
                .map_or_else(|| format!("API key {name}"), |(s, _)| format!("{} API key", s.label));
            found.push((Saved::Key(name.clone()), label, format!("saved as {name}")));
        }
        if found.is_empty() {
            self.report("Nothing to remove: no sign-in or saved API key.", "dim");
            return;
        }
        if found.len() > 1 {
            let mut rows: Vec<_> = found.iter().map(|(_, label, detail)| (label.clone(), detail.clone())).collect();
            rows.push(("All of them".into(), "all sign-ins listed here and every saved key".into()));
            let Some(i) = Choices::new("Remove which credential?", rows)
                .fixed()
                .subtitle("It is removed from auth.json; a key in the environment is not touched.")
                .pick(&log)
            else {
                return;
            };
            if i < found.len() {
                found = vec![found.swap_remove(i)];
            }
        }
        for (name, label, _) in found {
            if let Saved::Login(p) = name {
                match store.remove_oauth(p) {
                    Ok(()) => self.report(&format!("Removed {label} locally."), "dim"),
                    Err(e) => self.report(&e.to_string(), "err"),
                }
            } else if let Saved::Key(name) = name {
                match store.set_api_key(&name, None) {
                    Ok(_) => {
                        let extra = if std::env::var_os(&name).is_some() {
                            format!(" {name} is still set in the environment and stays in use.")
                        } else {
                            String::new()
                        };
                        self.report(&format!("Removed the saved {label}.{extra}"), "dim");
                    }
                    Err(e) => self.report(&e.to_string(), "err"),
                }
            } else {
                let result =
                    tui::wait(&log, "Revoking the ChatGPT sign-in", |_, _| auth::logout(&auth::Store::default()));
                self.report(
                    match result {
                        Some(true) => "Signed out of ChatGPT.",
                        Some(false) => "Signed out of ChatGPT here; revocation was not confirmed.",
                        None => "Still revoking the ChatGPT sign-in in the background.",
                    },
                    "dim",
                );
            }
        }
        if session::credentials_problem(&self.agent.cfg).is_some() {
            self.report("This session has nothing to sign requests with now: /login.", "warn");
        }
    }
}
