//! What the sidebar lists, and the window's settings.
//!
//! The settings are the Python window's, in the shared config.json: `web_theme`, `show_thinking` and
//! `web_projects` ({"added": [...], "hidden": [...]}), so both windows show the same projects and look. The list
//! follows the Python server's `projects` and `overview` (server.py): interactive sessions only, grouped by their
//! project folder, the folder written to last first.

use crate::session::{self, Info};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The Python window's theme when none is set.
pub const DEFAULT_THEME: &str = "dark";
/// The Python window shows thoughts as text when nothing is set.
pub const DEFAULT_THINKING: &str = "full";
/// Sessions listed per project at first, as in the Python window.
pub const MAX_LISTED: usize = 60;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WebProjects {
    pub added: Vec<String>,
    pub hidden: Vec<String>,
    /// The names the person gave their folders. Only shown: a project is still its folder.
    pub names: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// "system", "light" or "dark".
    pub theme: String,
    /// "off", "titles" or "full".
    pub thinking: String,
    pub working_first: bool,
    pub keep_running: bool,
    pub projects: WebProjects,
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

impl Settings {
    pub fn from_map(data: &Map<String, Value>) -> Settings {
        let pick = |key: &str, allowed: &[&str], default: &str| {
            data.get(key).and_then(Value::as_str).filter(|v| allowed.contains(v)).unwrap_or(default).to_string()
        };
        let wp = data.get("web_projects");
        Settings {
            theme: pick("web_theme", &["system", "light", "dark"], DEFAULT_THEME),
            thinking: pick("show_thinking", &["off", "titles", "full"], DEFAULT_THINKING),
            working_first: data.get("app_working_first").and_then(Value::as_bool).unwrap_or(true),
            keep_running: data.get("app_keep_running").and_then(Value::as_bool).unwrap_or(true),
            projects: WebProjects {
                added: strings(wp.and_then(|w| w.get("added"))),
                hidden: strings(wp.and_then(|w| w.get("hidden"))),
                names: wp
                    .and_then(|w| w.get("names"))
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(p, n)| Some((p.clone(), n.as_str().filter(|n| !n.is_empty())?.to_string())))
                    .collect(),
            },
        }
    }

    pub fn load() -> Settings {
        Settings::from_map(&session::load_settings_arc())
    }
}

/// The value of `web_projects` after putting a folder on the list (*listed*) or taking it off, as the Python
/// server's `list_project`: an added folder goes last, a hidden one is remembered so its sessions stay out of sight.
pub fn listed(p: &WebProjects, path: &str, listed: bool) -> Value {
    listed_many(p, &[path], listed)
}

fn listed_many(p: &WebProjects, paths: &[&str], on: bool) -> Value {
    let mut seen = HashSet::new();
    let paths: Vec<_> = paths.iter().copied().filter(|path| seen.insert(*path)).collect();
    let unchanged = |v: &[String]| v.iter().filter(|s| !seen.contains(s.as_str())).cloned().collect::<Vec<_>>();
    let mut added = unchanged(&p.added);
    let mut hidden = unchanged(&p.hidden);
    let target = if on { &mut added } else { &mut hidden };
    target.extend(paths.into_iter().map(str::to_owned));
    json!({"added": added, "hidden": hidden})
}

/// Put a folder on the sidebar or take it off; its sessions are not touched.
pub fn list_project(path: &Path, on: bool) -> Result<(), String> {
    list_projects(&[&path.to_string_lossy()], on)
}

/// Merge the whole selection under the settings lock, including changes made while the picker was open.
pub(crate) fn list_projects(paths: &[&str], on: bool) -> Result<(), String> {
    let _lock = session::settings_lock().map_err(|e| e.to_string())?;
    let mut data = session::read_settings()?;
    let projects = Settings::from_map(&data).projects;
    let mut saved = data.get("web_projects").and_then(Value::as_object).cloned().unwrap_or_default();
    saved.extend(listed_many(&projects, paths, on).as_object().cloned().unwrap_or_default());
    data.insert("web_projects".into(), Value::Object(saved));
    session::sync_connection(&mut data);
    session::write_settings(&data).map_err(|e| e.to_string())
}

/// Name a project in the sidebar, or with an empty name go back to its folder's.
pub(crate) fn rename_project(path: &Path, name: &str) -> Result<(), String> {
    let _lock = session::settings_lock().map_err(|e| e.to_string())?;
    let mut data = session::read_settings()?;
    let mut saved = data.get("web_projects").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut names = saved.get("names").and_then(Value::as_object).cloned().unwrap_or_default();
    let key = path.to_string_lossy().into_owned();
    match name.trim() {
        "" => names.shift_remove(&key),
        name => names.insert(key, json!(name)),
    };
    saved.insert("names".into(), Value::Object(names));
    data.insert("web_projects".into(), Value::Object(saved));
    session::write_settings(&data).map_err(|e| e.to_string())
}

/// The saved name of each folder, otherwise just enough parent folders to tell the projects apart.
fn names(paths: &[String], saved: &HashMap<String, String>) -> Vec<String> {
    let parts: Vec<Vec<_>> = paths.iter().map(|p| Path::new(p).components().collect()).collect();
    let mut counts: HashMap<&[std::path::Component], usize> = HashMap::new();
    // Renamed folders count too, so editing one label does not change the others.
    for folders in &parts {
        for i in 0..folders.len() {
            *counts.entry(&folders[i..]).or_default() += 1;
        }
    }
    let name = |(path, folders): (&String, &Vec<std::path::Component>)| {
        if let Some(name) = saved.get(path) {
            return name.clone();
        }
        let n = folders.len();
        let size = (1..=n).find(|k| *k == n || counts[&folders[n - k..]] == 1).unwrap_or(0);
        folders[n - size..].iter().collect::<PathBuf>().to_string_lossy().into_owned()
    };
    paths.iter().zip(&parts).map(name).collect()
}

/// Whether a project is found under its shown name or its folder's.
pub(crate) fn matches(name: &str, path: Option<&Path>, needle: &str) -> bool {
    let folder = path.and_then(Path::file_name).map(|f| f.to_string_lossy().to_lowercase());
    name.to_lowercase().contains(needle) || folder.is_some_and(|f| f.contains(needle))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub dir: PathBuf,
    pub title: String,
    /// When the person last wrote in it (seconds since the epoch).
    pub asked: f64,
    pub pinned: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    /// None: the conversations started outside a project folder.
    pub path: Option<PathBuf>,
    pub name: String,
    pub sessions: Vec<Row>,
    pub missing: bool,
}

fn flag(s: &Info, key: &str) -> bool {
    s.data.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn row(s: &Info) -> Row {
    Row { dir: s.path.clone(), title: s.title.clone(), asked: s.asked, pinned: flag(s, "pinned") }
}

/// The sidebar's projects (Python `projects`): folders with interactive sessions, the one written to last first,
/// then *cwd* and the added folders without a session yet (the last added first); hidden folders are left out,
/// except *cwd*. Archived sessions are not listed; pinned ones come first in their project. *sessions* come newest
/// first, as `session::all_sessions` gives them.
pub fn projects(sessions: &[Info], saved: &WebProjects, cwd: Option<&Path>) -> Vec<Project> {
    let mut order: Vec<String> = vec![];
    let mut rows: std::collections::HashMap<String, Vec<Row>> = Default::default();
    for s in sessions.iter().filter(|s| flag(s, "interactive")) {
        let Some(folder) = s.project() else { continue };
        if !rows.contains_key(&folder) {
            order.push(folder.clone());
        }
        let list = rows.entry(folder).or_default();
        if !flag(s, "archived") {
            list.push(row(s));
        }
    }
    for list in rows.values_mut() {
        list.sort_by_key(|r| !r.pinned); // stable: pinned first, each part newest first
    }
    let cwd = cwd.map(|c| c.to_string_lossy().into_owned());
    let mut fresh: Vec<String> = vec![];
    let mut fresh_set: std::collections::HashSet<&str> = Default::default();
    for p in cwd.iter().chain(saved.added.iter().rev()) {
        if !rows.contains_key(p) && fresh_set.insert(p.as_str()) && Path::new(p).is_dir() {
            fresh.push(p.clone());
        }
    }
    let hidden: std::collections::HashSet<&str> = saved.hidden.iter().map(String::as_str).collect();
    let fresh_known: std::collections::HashSet<String> = fresh.iter().cloned().collect();
    let shown: Vec<String> =
        order.into_iter().chain(fresh).filter(|p| Some(p) == cwd.as_ref() || !hidden.contains(p.as_str())).collect();
    let names = names(&shown, &saved.names);
    shown
        .iter()
        .zip(names)
        .map(|(p, name)| {
            let missing = !fresh_known.contains(p) && !Path::new(p).is_dir();
            Project { path: Some(PathBuf::from(p)), name, sessions: rows.remove(p).unwrap_or_default(), missing }
        })
        .collect()
}

/// The conversations started outside a project folder (Python `overview`'s "No project").
pub fn loose(sessions: &[Info]) -> Vec<Row> {
    let mut out: Vec<Row> = sessions
        .iter()
        .filter(|s| flag(s, "interactive") && s.project().is_none() && !flag(s, "archived"))
        .map(row)
        .collect();
    out.sort_by_key(|r| !r.pinned);
    out
}

/// A session's project under the name the person gave it.
pub(crate) fn project_name(info: &Info, names: &HashMap<String, String>) -> String {
    info.project().and_then(|p| names.get(&p).cloned()).unwrap_or_else(|| session_project(info))
}

pub(crate) fn session_project(info: &Info) -> String {
    info.project()
        .map(|p| Path::new(&p).file_name().unwrap_or_default().to_string_lossy().into_owned())
        .unwrap_or_else(|| "No project".into())
}

/// Return the first visible line in the active conversation, skipping commands, private output and rewound turns.
/// The palette shows title matches immediately and asks a worker to search journals after typing pauses.
pub(crate) fn search<'a>(
    sessions: &'a [Info],
    names: &HashMap<String, String>,
    needle: &str,
    full: bool,
    cancelled: impl Fn() -> bool,
) -> Vec<(&'a Info, String)> {
    sessions
        .iter()
        .take_while(|_| !cancelled())
        .filter(|i| i.interactive() && i.cwd().is_some() && (full || !flag(i, "archived")))
        .filter_map(|i| {
            let folder = i.project().map(PathBuf::from);
            if i.title.to_lowercase().contains(needle) || matches(&project_name(i, names), folder.as_deref(), needle) {
                Some((i, String::new()))
            } else if full {
                line_match(&i.path, needle).map(|line| (i, line))
            } else {
                None
            }
        })
        .take(40)
        .collect()
}

fn contains_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let Some((&first, _)) = needle_lower.split_first() else { return true };
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let first_upper = first.to_ascii_uppercase();
    let end = haystack.len() - needle_lower.len();
    let mut i = 0;
    while i <= end {
        let b = haystack[i];
        if (b == first || b == first_upper) && haystack[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower) {
            return true;
        }
        i += 1;
    }
    false
}

fn is_text_message_line(line: &[u8]) -> bool {
    let has = |pat: &[u8]| line.windows(pat.len()).any(|w| w == pat);
    has(b"\"kind\":\"user\"")
        || has(b"\"kind\": \"user\"")
        || has(b"\"kind\":\"assistant\"")
        || has(b"\"kind\": \"assistant\"")
}

fn line_match(dir: &Path, needle: &str) -> Option<String> {
    use crate::export;
    use std::io::{BufRead, BufReader};
    let f = std::fs::File::open(dir.join("log/journal.jsonl")).ok()?;
    let mut reader = BufReader::with_capacity(32 * 1024, f);
    let mut line_buf = String::with_capacity(1024);
    let ascii = needle.is_ascii();
    let needle_bytes = needle.as_bytes();
    let mut any_hit = false;
    loop {
        line_buf.clear();
        match reader.read_line(&mut line_buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if !is_text_message_line(line_buf.as_bytes()) {
                    continue;
                }
                let matched = if ascii {
                    contains_ascii_icase(line_buf.as_bytes(), needle_bytes)
                } else {
                    line_buf.to_lowercase().contains(needle)
                };
                if matched {
                    any_hit = true;
                    break;
                }
            }
        }
    }
    if !any_hit {
        return None;
    }
    export::active_text_messages(dir).iter().flat_map(|t| t.lines()).map(str::trim).find_map(|line| {
        if ascii && !contains_ascii_icase(line.as_bytes(), needle_bytes) {
            return None;
        }
        let lower = line.to_lowercase();
        let index = lower[..lower.find(needle)?].chars().count();
        let mut snippet = if index > 40 { "…".to_string() } else { String::new() };
        let width = 80.max(needle.chars().count() + 40);
        snippet.extend(line.chars().skip(index.saturating_sub(40)).take(width + index.min(40)));
        Some(snippet)
    })
}

/// Lift running rows before applying the per-project limit or folds. Leave pins and idle rows in their usual order.
#[cfg(feature = "gui")]
pub(crate) fn take_working(groups: &mut [Project], busy: &HashSet<PathBuf>) -> Vec<(String, Row)> {
    let mut working = Vec::new();
    for g in groups {
        for row in g.sessions.extract_if(.., |r| busy.contains(&r.dir)) {
            working.push((g.name.clone(), row));
        }
    }
    working.sort_by(|a, b| b.1.asked.total_cmp(&a.1.asked));
    working
}

/// Filter the sidebar by session title, project name or folder path.
pub fn filter(projects: Vec<Project>, query: &str) -> Vec<Project> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return projects;
    }
    projects
        .into_iter()
        .filter_map(|mut p| {
            if !matches(&p.name, p.path.as_deref(), &q)
                && !p.path.as_ref().is_some_and(|d| d.to_string_lossy().to_lowercase().contains(&q))
            {
                p.sessions.retain(|r| r.title.to_lowercase().contains(&q));
                if p.sessions.is_empty() {
                    return None;
                }
            }
            Some(p)
        })
        .collect()
}

/// "now", "5m", "3h", "2d", "4w": how long ago, for the sidebar.
pub fn age(now: f64, then: f64) -> String {
    let s = (now - then).max(0.0) as i64;
    match s {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        86_400..=604_799 => format!("{}d", s / 86_400),
        _ => format!("{}w", s / 604_800),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(dir: &str, project: Option<&str>, title: &str, asked: f64, extra: Value) -> Info {
        let mut data = Map::new();
        data.insert("project".into(), project.map(|p| json!(p)).unwrap_or(Value::Null));
        data.insert("interactive".into(), json!(true));
        if let Value::Object(e) = extra {
            data.extend(e);
        }
        Info {
            data,
            meta: Map::new(),
            path: PathBuf::from(dir),
            turns: 1,
            updated: asked,
            asked,
            has_messages: true,
            title: title.into(),
        }
    }

    fn names(p: &[Project]) -> Vec<&str> {
        p.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn interactive_sessions_are_grouped_by_project_newest_first() {
        let sessions = [
            info("/s/3", Some("/code/textkit"), "Add word_count", 30.0, json!({})),
            info("/s/2", Some("/code/api"), "Fix login", 20.0, json!({})),
            info("/s/h", Some("/code/api"), "Headless run", 15.0, json!({"interactive": false})),
            info("/s/1", Some("/code/textkit"), "Old", 10.0, json!({})),
            info("/s/0", None, "Loose task", 5.0, json!({})),
        ];
        let g = projects(&sessions, &WebProjects::default(), None);
        assert_eq!(names(&g), ["textkit", "api"]);
        assert_eq!(g[0].sessions.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Add word_count", "Old"]);
        assert_eq!(g[1].sessions.len(), 1, "a headless (-p) session is not listed, as in the Python window");
        assert_eq!(loose(&sessions).len(), 1);
    }

    #[test]
    fn pinned_sessions_come_first_and_archived_ones_are_left_out() {
        let sessions = [
            info("/s/3", Some("/p"), "new", 30.0, json!({})),
            info("/s/2", Some("/p"), "pinned", 20.0, json!({"pinned": true})),
            info("/s/1", Some("/p"), "archived", 10.0, json!({"archived": true})),
        ];
        let g = projects(&sessions, &WebProjects::default(), None);
        assert_eq!(g[0].sessions.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["pinned", "new"]);
    }

    #[test]
    fn added_folders_follow_hidden_ones_are_left_out_and_the_current_one_is_always_there() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, c) = (dir.path().join("a"), dir.path().join("b"), dir.path().join("c"));
        for d in [&a, &b, &c] {
            std::fs::create_dir(d).unwrap();
        }
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let sessions = [info("/s/1", Some(&s(&a)), "t", 1.0, json!({}))];
        let saved = WebProjects {
            added: vec![s(&b), s(&c), "/no/such/folder".into()],
            hidden: vec![s(&a), s(&c)],
            ..Default::default()
        };
        assert_eq!(names(&projects(&sessions, &saved, None)), ["b"]);
        assert_eq!(names(&projects(&sessions, &saved, Some(&c))), ["c", "b"], "the folder in use is listed");
    }

    #[test]
    fn two_folders_of_one_name_show_the_folder_above() {
        let sessions =
            [info("/s/2", Some("/x/proj"), "t", 2.0, json!({})), info("/s/1", Some("/y/proj"), "t", 1.0, json!({}))];
        assert_eq!(names(&projects(&sessions, &WebProjects::default(), None)), ["x/proj", "y/proj"]);
    }

    #[test]
    fn listing_and_hiding_a_folder_writes_what_the_python_server_writes() {
        let p = WebProjects { added: vec!["/a".into(), "/b".into()], hidden: vec!["/c".into()], ..Default::default() };
        assert_eq!(listed(&p, "/c", true), json!({"added": ["/a", "/b", "/c"], "hidden": []}));
        assert_eq!(listed(&p, "/a", false), json!({"added": ["/b"], "hidden": ["/c", "/a"]}));
    }

    #[test]
    fn batch_listing_deduplicates_and_only_restores_selected_hidden_projects() {
        let p = WebProjects {
            added: vec!["/a".into(), "/b".into()],
            hidden: vec!["/c".into(), "/d".into()],
            ..Default::default()
        };
        let saved = listed_many(&p, &["/b", "/c", "/c", "/e"], true);
        assert_eq!(saved, json!({"added": ["/a", "/b", "/c", "/e"], "hidden": ["/d"]}));
    }

    #[test]
    fn settings_fall_back_to_the_python_defaults() {
        let s = Settings::from_map(&Map::new());
        assert_eq!((s.theme.as_str(), s.thinking.as_str()), ("dark", "full"));
        let data = json!({"web_theme": "light", "show_thinking": "bogus", "web_projects": {"added": ["/a"]}});
        let s = Settings::from_map(data.as_object().unwrap());
        assert_eq!((s.theme.as_str(), s.thinking.as_str()), ("light", "full"));
        assert_eq!(s.projects.added, ["/a"]);
    }

    #[test]
    fn a_search_snippet_contains_the_entire_match() {
        let dir = tempfile::tempdir().unwrap();
        let needle = "語".repeat(120);
        let text = format!("{} {needle} end", "x".repeat(60));
        std::fs::create_dir(dir.path().join("log")).unwrap();
        let event = serde_json::json!({"kind":"user", "text":text});
        std::fs::write(dir.path().join("log/journal.jsonl"), event.to_string()).unwrap();
        assert!(line_match(dir.path(), &needle).unwrap().contains(&needle));
    }

    #[test]
    fn search_keeps_matching_titles_and_projects() {
        let sessions = [info("/s/1", Some("/code/textkit"), "Add word_count", 1.0, json!({}))];
        let g = projects(&sessions, &WebProjects::default(), None);
        assert_eq!(filter(g.clone(), "WORD")[0].sessions.len(), 1);
        assert_eq!(filter(g.clone(), "textkit")[0].sessions.len(), 1, "the project name matches too");
        assert_eq!(filter(g.clone(), " /CODE/tex ")[0].sessions.len(), 1);
        assert!(filter(g, "nothing").is_empty());
    }

    #[test]
    fn native_window_preferences_default_on_and_respect_opt_out() {
        let s = Settings::from_map(&Map::new());
        assert!(s.working_first && s.keep_running);
        let data = json!({"app_working_first": false, "app_keep_running": false});
        let s = Settings::from_map(data.as_object().unwrap());
        assert!(!s.working_first && !s.keep_running);
    }

    #[cfg(feature = "gui")]
    #[test]
    fn working_rows_cross_projects_once_and_leave_pins_in_place() {
        let sessions = [
            info("/s/5", Some("/a"), "idle", 50., json!({})),
            info("/s/4", Some("/b"), "running", 40., json!({})),
            info("/s/3", None, "loose", 30., json!({})),
            info("/s/2", Some("/a"), "pinned", 20., json!({"pinned": true})),
            info("/s/1", Some("/a"), "older", 10., json!({})),
        ];
        let mut groups = projects(&sessions, &WebProjects::default(), None);
        groups.push(Project { path: None, name: "No project".into(), sessions: loose(&sessions), missing: false });
        let busy = ["/s/1".into(), "/s/3".into(), "/s/4".into()].into();
        let rows = take_working(&mut groups, &busy);
        let titles = rows.iter().map(|(p, r)| (p.as_str(), r.title.as_str())).collect::<Vec<_>>();
        assert_eq!(titles, [("b", "running"), ("No project", "loose"), ("a", "older")]);
        let rest: Vec<_> = groups.iter().flat_map(|g| g.sessions.iter().map(|r| r.title.as_str())).collect();
        assert_eq!(rest, ["pinned", "idle"]);
    }

    #[test]
    fn ages_are_short() {
        assert_eq!(age(100.0, 90.0), "now");
        assert_eq!(age(1000.0, 400.0), "10m");
        assert_eq!(age(10_000.0, 0.0), "2h");
        assert_eq!(age(200_000.0, 0.0), "2d");
        assert_eq!(age(2_000_000.0, 0.0), "3w");
    }
}
