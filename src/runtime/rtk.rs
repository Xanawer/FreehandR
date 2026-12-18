//! Only filter the returned text. Never rewrite a command, run it twice or replace its raw log or exit code.
use super::telemetry::{
    proof::Anchor,
    Outcome::{self, Failed, Skipped, Unchanged},
    Sample, Savings,
};
use super::tuning::{self, Tuning};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

// `rtk pipe` filters have different input formats from the RTK command wrappers. Do not feed them
// shell pipelines, structured data, a partial capture, or a mix of output from multiple commands.
fn filter(cmd: &str) -> Option<&'static str> {
    if cmd.contains(['|', '&', ';', '<', '>', '`', '$', '(', ')', '\n', '\r', '\\', '#']) {
        return None;
    }
    let words = shlex::split(cmd)?;
    let (program, args) = words.split_first()?;
    let has = |flags: &[&str]| {
        args.iter().any(|arg| flags.contains(&arg.split_once('=').map_or(arg.as_str(), |(name, _)| name)))
    };
    if has(&["-z", "-0", "--null", "--print0", "-print0", "--raw", "-json"])
        || args
            .iter()
            .any(|arg| arg.starts_with("--json") || arg.starts_with("--format") || arg.starts_with("--message-format"))
    {
        return None;
    }
    // The patch filter silently drops stat, name and other machine-readable sections.
    let diff_formats = [
        "--stat",
        "--numstat",
        "--shortstat",
        "--name-only",
        "--name-status",
        "--summary",
        "--word-diff",
        "--patch-with-stat",
        "--patch-with-raw",
    ];
    // With these actions the lines are not paths. fd accepts short option clusters (e.g. -HIx).
    let actions = ["-exec", "-execdir", "-ok", "-okdir", "-ls", "-printf", "-delete"];
    let fd_action = |arg: &String| {
        arg.starts_with("--exec")
            || arg == "--list-details"
            || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains(['x', 'X', 'l']))
    };
    match (program.as_str(), args.first().map(String::as_str)) {
        ("git", Some("diff")) if !has(&diff_formats) => Some("git-diff"),
        ("rg", Some("--files")) => Some("find"),
        ("cargo", Some("test")) => Some("cargo-test"),
        ("go", Some("test")) => Some("go-test"),
        ("pytest", _) => Some("pytest"),
        ("rg" | "grep", _) => Some("grep"),
        ("find" | "fd", _) if cmd.contains(['!', '{']) => None,
        ("find", _) if !has(&actions) => Some("find"),
        ("fd", _) if !args.iter().any(fd_action) => Some("find"),
        _ => None,
    }
}

pub(super) fn render(
    cmd: &str,
    text: &str,
    limit: usize,
    log: &Path,
    session: &Path,
    skip: Option<&'static str>,
) -> String {
    let ordinary = || super::agent::truncate_middle(text, limit, Some(&log.to_string_lossy()));
    let Ok(prefs) = Tuning::load() else { return ordinary() };
    if !prefs.rtk {
        return ordinary();
    }
    let start = Instant::now();
    let result = match skip {
        Some(reason) => Err(Skipped(reason)),
        None => compact(cmd, text, limit, log),
    };
    if prefs.telemetry {
        let mut sample = Sample::new(session, "rtk");
        if !matches!(result, Err(Skipped(_) | Failed("missing"))) {
            sample.elapsed = start.elapsed();
        }
        let outcome = match result {
            Ok(ref shown) => {
                // Compare with the actual fallback, including its truncation notice, not the full log.
                let baseline = ordinary();
                let before = if baseline.trim().is_empty() { "" } else { baseline.trim_end_matches('\n') };
                let mut totals = Savings::default();
                totals.measure(before, shown);
                sample.anchor = Anchor::result(log, limit, text, shown);
                Outcome::Compressed(totals)
            }
            Err(reason) => {
                sample.record(reason);
                return ordinary();
            }
        };
        sample.record(outcome);
    }
    result.unwrap_or_else(|_| ordinary())
}

fn compact(cmd: &str, text: &str, limit: usize, log: &Path) -> Result<String, Outcome> {
    if !(1024..=4_000_000).contains(&text.len()) {
        return Err(Skipped("size"));
    }
    if text.contains(['\0', '\u{fffd}']) {
        return Err(Skipped("non_text"));
    }
    let name = filter(cmd).ok_or(Skipped("unsupported_command"))?;
    // RTK drops lines that aren't file:line:match, e.g. context, diagnostics and single-file matches.
    if name == "grep"
        && !text.lines().all(|line| {
            let mut fields = line.splitn(3, ':');
            fields.next().is_some_and(|file| !file.is_empty())
                && fields.next().is_some_and(|n| n.parse::<u64>().is_ok())
                && fields.next().is_some()
        })
    {
        return Err(Skipped("match_format"));
    }
    let mut pipe = Command::new(tuning::rtk_bin().ok_or(Failed("missing"))?);
    pipe.args(["pipe", "--filter", name])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", super::auth::home())
        .env("RTK_TELEMETRY_DISABLED", "1")
        .current_dir(super::auth::home());
    let result = crate::process::capture(&mut pipe, text.as_bytes(), Duration::from_secs(1), text.len())
        .map_err(|e| if e.kind() == std::io::ErrorKind::TimedOut { Failed("timeout") } else { Failed("io") })?;
    if !result.status.success() || !result.stderr.is_empty() {
        return Err(Failed("helper_error"));
    }
    if result.stdout.len() >= text.len() {
        return Err(Unchanged);
    }
    let filtered = std::str::from_utf8(&result.stdout).map_err(|_| Failed("invalid_output"))?.trim_end_matches('\n');
    if filtered.trim().is_empty() || filtered.contains('\0') {
        return Err(Failed("invalid_output"));
    }
    // Count the recovery pointer in the budget. Don't trade ordinary truncation for a longer summary.
    let shown = format!("{filtered}\n[RTK · full output: {}]", log.display());
    let text_chars = if text.is_ascii() { text.len() } else { text.chars().count() };
    let shown_chars = if shown.is_ascii() { shown.len() } else { shown.chars().count() };
    let budget = text_chars.min(limit);
    (shown_chars <= budget * 9 / 10 && shown.len() < text.len()).then_some(shown).ok_or(Unchanged)
}

pub(super) fn probe() -> Result<(), Outcome> {
    let text: String = (0..120).map(|n| format!("example/src/file-{n}.rs\n")).collect();
    compact("find example", &text, 40_000, Path::new("sample.txt")).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leave_structured_and_non_listing_results_alone() {
        for cmd in [
            "fd . tree -x echo job-result",
            "fd -HIx cat",
            "fd -X wc -l",
            "fd -l",
            "fd --list-details",
            "find tree -ls",
            "find tree -printf %s",
            "go test -json ./...",
            "go test -json=true ./...",
            "git diff --numstat -p",
            "git diff --name-status",
            "git diff --word-diff=porcelain",
        ] {
            assert_eq!(filter(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn only_standalone_display_commands() {
        for (cmd, name) in
            [("cargo test --lib", "cargo-test"), ("rg -n 'some words' src", "grep"), ("git diff -- src", "git-diff")]
        {
            assert_eq!(filter(cmd), Some(name));
        }
        for cmd in [
            "git status",
            "git log",
            "find . -exec echo {} +",
            "git add .",
            "rtk git status",
            "git status --porcelain",
            "rg --json x",
            "ls | head",
            "git diff >file",
            "rg x && pwd",
            "git log\npwd",
            "find $(pwd)",
            "cargo test --message-format=json",
            "git log; echo",
            "git diff --raw",
            "rg 'bad",
            "cat a",
            "find . -print0",
        ] {
            assert_eq!(filter(cmd), None, "{cmd}");
        }
    }
}
