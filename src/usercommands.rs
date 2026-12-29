//! Slash commands that expand to a message. Arguments are always plain text.
use crate::runtime::auth;
use crate::{session, util};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub kind: &'static str,
    pub path: PathBuf,
}

const BUILTIN: &[(&str, &str, &str)] = &[
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work \
        here: how to set it up, build, lint and run the tests (the exact commands), how the code is \
        laid out, and the conventions and rules that matter here. Keep it short and specific to this \
        repository. If there is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a \
        careful reviewer would: bugs, missed cases, and anything that does not do what it seems to \
        mean, most important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

fn name_ok(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn body(text: &str) -> String {
    let mut lines = util::splitlines(text);
    if lines.next().is_some_and(|s| s.trim() == "---") {
        while let Some(line) = lines.next() {
            if line.trim() == "---" {
                return lines.collect::<Vec<_>>().join("\n");
            }
        }
    }
    text.to_string()
}

fn description(text: &str) -> String {
    let meta = session::front_matter(text);
    let content = body(text);
    let first = content.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").trim_start_matches('#').trim();
    let about = meta.get("description").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(first);
    util::clip(&about.split_whitespace().collect::<Vec<_>>().join(" "), 200)
}

fn command_dirs(home: &Path, cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![home.join("commands")];
    if project {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
        if let Some(root) = session::git_root(&cwd).filter(|r| r != &cwd) {
            dirs.push(root.join(".freehand/commands"))
        }
        dirs.push(cwd.join(".freehand/commands"))
    }
    dirs
}

fn read(file: &Path, limit: u64) -> Option<String> {
    use std::io::Read;
    if !file.is_file() {
        return None;
    }
    let mut bytes = vec![];
    fs::File::open(file).ok()?.take(limit).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n"))
}

pub fn available(cwd: &Path, project: bool) -> Vec<Command> {
    available_except(cwd, project, None)
}

pub(crate) fn available_except(cwd: &Path, project: bool, reserved: Option<&[&str]>) -> Vec<Command> {
    let mut found = BTreeMap::new();
    for &(name, about, _) in BUILTIN {
        found.insert(
            name.to_string(),
            Command { name: name.into(), description: about.into(), kind: "builtin", path: PathBuf::new() },
        );
    }
    for skill in session::skills(cwd, project) {
        let name = skill.name.to_lowercase();
        if name_ok(&name) {
            let about = util::clip(&skill.description, 200);
            let description = if about.is_empty() { "a skill".into() } else { about };
            found.insert(name.clone(), Command { name, description, kind: "skill", path: skill.path });
        }
    }
    for root in command_dirs(&auth::home(), cwd, project) {
        let Ok(dir) = fs::read_dir(root) else { continue };
        let mut paths: Vec<_> =
            dir.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md")).collect();
        paths.sort();
        for path in paths {
            let name = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
            if !name_ok(&name) {
                continue;
            }
            if let Some(text) = read(&path, 80000) {
                let description = description(&util::clip(&text, 20_000));
                found.insert(name.clone(), Command { name, description, kind: "file", path });
            }
        }
    }
    if let Some(names) = reserved {
        found.retain(|name, _| !names.contains(&name.as_str()));
    } else {
        for (name, _) in crate::repl::HELP {
            found.remove(name.trim_start_matches('/'));
        }
    }
    found.into_values().collect()
}

fn skill_note(name: &str, path: &Path) -> String {
    format!("Use the \x60{name}\x60 skill: read {} first and follow it.", path.display())
}

/// A message without its code: a command in an example is not one the person gave.
fn prose(text: &str) -> String {
    if !text.contains('`') && !text.contains("~~~") {
        return text.into();
    }
    let mut out = vec![];
    let mut fence: Option<String> = None;
    let mut ticks = 0;
    for line in text.split('\n') {
        let bare = line.trim();
        if let Some(open) = &fence {
            if bare.starts_with(open.as_str()) && bare.trim_start_matches(&open[..1]).is_empty() {
                fence = None;
            }
            out.push(String::new());
            continue;
        }
        let mark = bare.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = mark.map_or(0, |m| bare.chars().take_while(|c| *c == m).count());
        if run >= 3 {
            (fence, ticks) = (Some(bare[..run].into()), 0);
            out.push(String::new());
            continue;
        }
        let (mut kept, mut rest) = (String::new(), line);
        while !rest.is_empty() {
            let n = rest.bytes().take_while(|b| *b == b'`').count();
            if n > 0 {
                ticks = if ticks == n {
                    0
                } else if ticks > 0 {
                    ticks
                } else {
                    n
                };
                kept.push_str(&rest[..n]);
                rest = &rest[n..];
                continue;
            }
            let end = rest.find('`').unwrap_or(rest.len());
            if ticks == 0 {
                kept.push_str(&rest[..end]);
            }
            rest = &rest[end..];
        }
        out.push(kept);
    }
    out.join("\n")
}

/// The /names in a message, in lower case, once each.
fn inline_names(text: &str) -> Vec<String> {
    let text = prose(text);
    let mut found: Vec<String> = vec![];
    for (at, _) in text.match_indices('/') {
        if text[..at].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        let rest = &text[at + 1..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))).unwrap_or(rest.len());
        let next = rest[end..].chars().next();
        let name = rest[..end].to_ascii_lowercase();
        if name_ok(&name)
            && !next.is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '.'))
            && !found.contains(&name)
        {
            found.push(name);
        }
    }
    found
}

/// Tell the model to read the skills that a message names, wherever they are in it.
fn with_skills(cwd: &Path, text: &str, project: bool, reserved: Option<&[&str]>, leading: Option<&str>) -> String {
    let names = if text.contains('/') { inline_names(text) } else { vec![] };
    if names.is_empty() {
        return text.into();
    }
    let known = available_except(cwd, project, reserved);
    let notes: Vec<_> = names
        .iter()
        .filter(|n| Some(n.as_str()) != leading)
        .filter_map(|n| known.iter().find(|c| c.kind == "skill" && c.name == *n))
        .map(|c| skill_note(&c.name, &c.path))
        .collect();
    if notes.is_empty() {
        return text.into();
    }
    format!("{}\n\n{}", text.trim_end(), notes.join("\n"))
}

pub fn expand(cwd: &Path, text: &str, project: bool) -> Option<String> {
    expand_except(cwd, text, project, None)
}

pub(crate) fn expand_except(cwd: &Path, text: &str, project: bool, reserved: Option<&[&str]>) -> Option<String> {
    let Some(raw) = text.trim().strip_prefix('/') else {
        return Some(with_skills(cwd, text, project, reserved, None)).filter(|t| t != text);
    };
    let (name, rest) = raw.split_once(' ').unwrap_or((raw, ""));
    let name = name.to_lowercase();
    if !name_ok(&name) {
        return None;
    }
    let is_reserved = match reserved {
        Some(names) => names.contains(&name.as_str()),
        None => crate::repl::HELP.iter().any(|(n, _)| n.trim_start_matches('/') == name),
    };
    if is_reserved {
        return None;
    }
    let args = rest.trim();
    // Precedence (highest first): file commands (later dir wins) > skills > builtins.
    let mut template: Option<String> = None;
    for root in command_dirs(&auth::home(), cwd, project).into_iter().rev() {
        let exact = root.join(format!("{name}.md"));
        if let Some(text) = read(&exact, u64::MAX) {
            template = Some(body(&text));
            break;
        }
        // Fallback for case-differing filenames on case-sensitive filesystems.
        if let Ok(dir) = fs::read_dir(&root) {
            let mut matched: Vec<PathBuf> = dir
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|x| x == "md")
                        && p.file_stem().is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case(&name))
                })
                .collect();
            matched.sort();
            if let Some(path) = matched.last() {
                if let Some(text) = read(path, u64::MAX) {
                    template = Some(body(&text));
                    break;
                }
            }
        }
    }
    if template.is_none() {
        if let Some(skill) =
            session::skills(cwd, project).into_iter().rev().find(|s| s.name.eq_ignore_ascii_case(&name))
        {
            let args = with_skills(cwd, args, project, reserved, Some(&name));
            return Some(format!("{}\n\n{args}", skill_note(&name, &skill.path)).trim_end().to_string());
        }
    }
    let template = template.or_else(|| BUILTIN.iter().find(|c| c.0 == name).map(|c| c.2.to_string()))?;
    let expanded = if template.contains("$ARGUMENTS") {
        template.replace("$ARGUMENTS", args)
    } else if !args.is_empty() {
        format!("{}\n\n{args}", template.trim_end())
    } else {
        template
    };
    Some(expanded.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn front_matter_empty_commands_and_reserved_names() {
        assert_eq!(description("---\ndescription: a  title\n---\nbody"), "a title");
        assert_eq!(description("---\nno: value\n---\n# section"), "section");
        assert_eq!(body("---\nunfinished"), "---\nunfinished");
        assert!(name_ok("a-b_c9") && !name_ok("_abc") && !name_ok("../file"));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".freehand/commands");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("quit.md"), "hidden").unwrap();
        assert!(expand(dir.path(), "/quit", true).is_none());
        assert!(expand(dir.path(), "/review edits", true).unwrap().ends_with("any file.\n\nedits"));
    }
}
