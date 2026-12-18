//! The selected Claude Code installation owns its login. Only pin how to run it, never its tokens.
use super::{oauth::OAuth, AuthError, Store};
use crate::{platform, process, util};
use serde_json::{json, Value};
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MISSING: &str = "Claude Code not found. Install it or set FREEHAND_CLAUDE_BIN to its absolute path and run \
    `freehand login claude-code`.";
const SIGN_IN: &str = "Claude Code needs a Claude.ai subscription sign-in. Run `claude auth login --claudeai`, \
    then `freehand login claude-code`.";

fn executable(path: &Path) -> bool {
    path.is_absolute() && path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn discover() -> Option<PathBuf> {
    if let Some(bin) = std::env::var_os("FREEHAND_CLAUDE_BIN") {
        return Some(PathBuf::from(bin)).filter(|p| executable(p));
    }
    // Finder may not have the shell's PATH. Never run a relative path from the current project.
    util::which("claude").filter(|p| executable(p)).or_else(|| {
        [util::home_dir().join(".local/bin/claude"), "/opt/homebrew/bin/claude".into(), "/usr/local/bin/claude".into()]
            .into_iter()
            .find(|p| executable(p))
    })
}

fn command(link: &Value) -> Result<Command, AuthError> {
    let path = link["binary"].as_str().map(Path::new).ok_or_else(|| OAuth::ClaudeCode.need_login())?;
    if !executable(path) {
        return Err(AuthError::NeedLogin(MISSING.into()));
    }
    let mut cmd = Command::new(path);
    // Neither inherited API keys nor a gateway should silently change the account or billing route.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ANTHROPIC_") || key.to_string_lossy().starts_with("CLAUDE_CODE_") {
            cmd.env_remove(key);
        }
    }
    cmd.env_remove("CLAUDE_CONFIG_DIR").env_remove("CLAUDECODE");
    if let Some(dir) = link["config_dir"].as_str() {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    cmd.current_dir(std::env::temp_dir())
        .env("CLAUDE_CODE_SAFE_MODE", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
    Ok(cmd)
}

fn signed_in(link: &Value) -> Result<bool, AuthError> {
    let invalid = || AuthError::NeedLogin("Could not check Claude Code. Run `claude auth status --json`.".into());
    let mut status = command(link)?;
    let out = process::capture(status.args(["auth", "status", "--json"]), &[], Duration::from_secs(10), 65536)
        .map_err(|_| invalid())?;
    let data: Value = serde_json::from_slice(&out.stdout).map_err(|_| invalid())?;
    match data["loggedIn"].as_bool() {
        Some(false) => Ok(false),
        Some(true)
            if out.status.success() && data["authMethod"] == "claude.ai" && data["apiProvider"] == "firstParty" =>
        {
            Ok(true)
        }
        Some(true) => Err(AuthError::NeedLogin(SIGN_IN.into())),
        None => Err(invalid()),
    }
}

/// Recheck on each request: Claude Code may have signed out or switched to Console billing since linking.
pub(crate) fn connected() -> Result<Command, AuthError> {
    let data = Store::default().load_arc();
    let link = data.get("oauth").map(|o| &o[OAuth::ClaudeCode.id()]).ok_or_else(|| OAuth::ClaudeCode.need_login())?;
    if !signed_in(link)? {
        return Err(AuthError::NeedLogin(SIGN_IN.into()));
    }
    command(link)
}

// The binary opens its own browser. Its output may contain a private authorization URL; never forward it.
fn browser(mut cmd: Command, cancelled: &dyn Fn() -> bool) -> Result<(), AuthError> {
    let mut child = cmd
        .args(["auth", "login", "--claudeai"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|_| AuthError::NeedLogin(MISSING.into()))?;
    let end = Instant::now() + Duration::from_secs(600);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err(AuthError::NeedLogin(SIGN_IN.into())),
            Ok(None) if !cancelled() && Instant::now() < end => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                platform::signal_group(&child, rustix::process::Signal::KILL);
                let _ = child.wait();
                return Err(AuthError::Temporary("Claude Code sign-in cancelled or timed out.".into()));
            }
        }
    }
}

pub(crate) fn login(allow_browser: bool, cancelled: &dyn Fn() -> bool) -> Result<(), AuthError> {
    let bin = discover().ok_or_else(|| AuthError::NeedLogin(MISSING.into()))?;
    let mut link = json!({"binary":bin});
    if let Some(dir) = std::env::var("CLAUDE_CONFIG_DIR").ok().filter(|d| !d.is_empty()) {
        if !Path::new(&dir).is_absolute() {
            return Err(AuthError::NeedLogin("Use an absolute CLAUDE_CONFIG_DIR for Claude Code.".into()));
        }
        link["config_dir"] = json!(dir);
    }
    if !signed_in(&link)? {
        if !allow_browser || cancelled() {
            return Err(AuthError::NeedLogin(SIGN_IN.into()));
        }
        browser(command(&link)?, cancelled)?;
        if !signed_in(&link)? {
            return Err(AuthError::NeedLogin(SIGN_IN.into()));
        }
    }
    Store::default().save_oauth(OAuth::ClaudeCode, link, cancelled)
}
