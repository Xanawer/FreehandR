//! The Git header and worktree actions. Summary reads do not start a repository operation.
use super::*;
use crate::web::files;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    sync::{Condvar, Mutex},
    time::Instant,
};

type PrKey = (PathBuf, String);
type Cache = HashMap<PrKey, (Instant, Value)>;
#[derive(Default)]
pub(in crate::web) struct PullRequests {
    cache: Mutex<(Cache, HashSet<PrKey>)>,
    ready: Condvar,
}

type GhCacheEntry = Option<(Option<OsString>, bool)>;
static GH_CACHE: LazyLock<Mutex<GhCacheEntry>> = LazyLock::new(|| Mutex::new(None));

fn has_gh() -> bool {
    let path = std::env::var_os("PATH");
    {
        let guard = GH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_path, found)) = guard.as_ref() {
            if cached_path == &path {
                return *found;
            }
        }
    }
    let found = util::which("gh").is_some();
    *GH_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((path, found));
    found
}

impl PullRequests {
    fn get(&self, root: &Path, branch: &str) -> Value {
        let key = (root.to_owned(), branch.into());
        {
            let mut guard = self.cache.lock().unwrap();
            loop {
                if let Some((_, pr)) = guard.0.get(&key).filter(|(t, _)| t.elapsed() < Duration::from_secs(60)) {
                    return pr.clone();
                }
                if !guard.1.contains(&key) {
                    guard.1.insert(key.clone());
                    break;
                }
                guard = self.ready.wait(guard).unwrap();
            }
        }
        let text = run(root, "gh", &["pr", "view", branch, "--json", "number,url,state,title"], 8).unwrap_or_default();
        let data = serde_json::from_str::<Value>(&text).unwrap_or_default();
        let pr = if s(&data, "url").starts_with("https://") {
            json!({"number":data["number"],"url":data["url"],"state":data["state"],"title":data["title"]})
        } else {
            Value::Null
        };
        let mut guard = self.cache.lock().unwrap();
        guard.1.remove(&key);
        guard.0.retain(|_, (t, _)| t.elapsed() < Duration::from_secs(60));
        guard.0.insert(key, (Instant::now(), pr.clone()));
        self.ready.notify_all();
        pr
    }
}

static WEB_URL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?:[\w.-]+@([\w.-]+):|(?:https|ssh)://(?:[^@/]+@)?([\w.-]+)(?::\d+)?/)([\w./-]+)$").unwrap()
});

fn web_url(remote: &str) -> Option<String> {
    let groups = WEB_URL_RE.captures(remote.trim())?;
    let host = groups.get(1).or_else(|| groups.get(2))?.as_str();
    let path = groups[3].trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if path.is_empty() || path.split('/').any(|p| p == ".." || p == ".") {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

/// The "owner/name" a remote stands for, in lower case. A push can go to another address than a fetch.
fn repository(root: &Path, remote: &str, push: bool) -> Option<String> {
    let mut args = vec!["remote", "get-url"];
    if push {
        args.push("--push");
    }
    args.extend(["--", remote]);
    let url = web_url(&peek(root, &args))?;
    Some(url.strip_prefix("https://")?.split_once('/')?.1.to_lowercase())
}

fn main_tree(root: &Path) -> Result<PathBuf> {
    if root.join(".git").symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(root.to_path_buf());
    }
    let trees = worktrees(root)?;
    let path = trees.first().map(|t| s(t, "worktree")).unwrap_or_default();
    if path.is_empty() {
        return Err(problem(409, "The main Git worktree could not be found."));
    }
    Ok(Path::new(path).canonicalize()?)
}

fn quick(state: &Value) -> Value {
    let hint = |label: &str, why: &str| json!({"label":label,"action":null,"hint":why});
    let button = |label: &str, action: &str| json!({"label":label,"action":action});
    let open = s(&state["pr"], "state").eq_ignore_ascii_case("open");
    let default = state["branch"] == state["default"];
    let no_remote = s(state, "remote").is_empty();
    let behind = state["behind"] != 0;
    let ahead = state["ahead"] != 0;
    if state["repo"] != true {
        return hint("Commit", "This folder is not a Git repository.");
    }
    if s(state, "branch").is_empty() {
        return hint("Commit", "Switch to a branch first (the repository is on a detached HEAD).");
    }
    if state["changes"] != 0 {
        if no_remote || behind {
            button("Commit", "commit")
        } else if open || default {
            button("Commit & push", "commit-push")
        } else {
            button("Commit, push & PR", "commit-push-pr")
        }
    } else if no_remote {
        hint("Commit", "Nothing to commit, and no remote to push to.")
    } else if behind && ahead {
        hint("Sync", "The branch and its upstream have diverged: pull or rebase in the terminal.")
    } else if behind {
        button("Pull", "pull")
    } else if ahead && (default || open) {
        button("Push", "push")
    } else if ahead {
        button("Push & create PR", "push-pr")
    } else if open {
        button("View PR", "view-pr")
    } else if !default && !s(state, "upstream").is_empty() {
        button("Create PR", "pr")
    } else {
        hint("Up to date", "Nothing to commit or push.")
    }
}

fn pick_remote(text: &str) -> &str {
    if text.lines().any(|s| s == "origin") {
        "origin"
    } else {
        text.lines().next().unwrap_or_default()
    }
}

/// A read the header makes by itself.
fn peek(root: &Path, args: &[&str]) -> String {
    look(root, args).unwrap_or_default().trim().to_owned()
}

pub(in crate::web) fn summary(hub: &Hub, cwd: &Path, pr: bool) -> Result<Value> {
    if !session::may_be_git_repo(cwd) {
        return Ok(json!({"repo":false}));
    }
    let Ok(dir) = root(cwd) else {
        return Ok(json!({"repo":false}));
    };
    let root = &dir;
    let (st, remotes, branches_raw, main) = std::thread::scope(|sc| {
        let st_h = sc.spawn(|| status_v2(root));
        let rem_h = sc.spawn(|| peek(root, &["remote"]));
        let br_h = sc.spawn(|| {
            look(root, &["for-each-ref", "--sort=-committerdate", "--format=%(refname:short)", "refs/heads"])
        });
        let main = main_tree(root);
        (st_h.join().unwrap(), rem_h.join().unwrap(), br_h.join().unwrap(), main)
    });
    let st = st?;
    let branches_raw = branches_raw?;
    let main = main?;
    let (branch, files, upstream, mut ahead, behind) = (st.branch, st.files, st.upstream, st.ahead, st.behind);
    let remote = upstream.split_once('/').map(|(r, _)| r).unwrap_or_else(|| pick_remote(&remotes));
    let branches = branches_raw.lines().collect::<Vec<_>>();
    let need_ahead = upstream.is_empty() && !branch.is_empty() && !st.initial;
    let (ahead_opt, head, web_raw) = std::thread::scope(|sc| {
        let ahead_h =
            need_ahead.then(|| sc.spawn(|| peek(root, &["rev-list", "--count", "HEAD"]).parse().unwrap_or(0)));
        let head_h = (!remote.is_empty()).then(|| {
            let r = format!("refs/remotes/{remote}/HEAD");
            sc.spawn(move || peek(root, &["symbolic-ref", "--quiet", "--short", &r]))
        });
        let web = if remote.is_empty() { String::new() } else { peek(root, &["remote", "get-url", remote]) };
        (ahead_h.map(|h| h.join().unwrap()), head_h.map(|h| h.join().unwrap()).unwrap_or_default(), web)
    });
    if let Some(n) = ahead_opt {
        ahead = n;
    }
    let base = head
        .split_once('/')
        .map(|(_, branch)| branch)
        .unwrap_or_else(|| ["main", "master", "trunk"].into_iter().find(|b| branches.contains(b)).unwrap_or_default());
    let web = if remote.is_empty() { None } else { web_url(&web_raw) };
    let gh = has_gh();
    let pr = if pr && gh && !remote.is_empty() && !branch.is_empty() && branch != base {
        hub.pull_requests.get(root, &branch)
    } else {
        Value::Null
    };
    let changed = files.iter().take(20).map(|v| s(v, "path")).collect::<Vec<_>>();
    let mut data = json!({"repo":true,"root":root,"branch":branch,"changes":files.len(),"upstream":upstream,
        "changed":changed,"ahead":ahead,"behind":behind,"remote":remote,"default":base,"web":web,
        "worktree":&main!=root,"main":main,"gh":gh,"branches":branches,"pr":pr});
    let target = if upstream.is_empty() {
        (!remote.is_empty() && !branch.is_empty()).then(|| (remote.to_string(), branch.clone()))
    } else {
        push_target(root, &branch)
    };
    data["push_to"] = json!(target.map(|(r, b)| format!("{r}/{b}")).unwrap_or_default());
    // Named when it is not the repository that the branch's remote is read from.
    let to = data["push_to"].as_str().and_then(|to| to.split_once('/')).and_then(|(r, _)| repository(root, r, true));
    data["push_repo"] = json!(to.filter(|to| Some(to) != repository(root, remote, false).as_ref()));
    data["quick"] = quick(&data);
    Ok(data)
}

fn slug(text: &str) -> String {
    text.chars().map(|ch| if ch.is_ascii_alphanumeric() || "_.-".contains(ch) { ch } else { '-' }).collect()
}

pub(in crate::web) fn new_worktree(cwd: &Path, raw: &str, base: &str, grouped: bool) -> Result<(PathBuf, String)> {
    let root = &root(cwd)?;
    let branch = branch_name(root, raw)?;
    if git(root, &["for-each-ref", "--format=%(refname:short)", "refs/heads"])?.lines().any(|s| s == branch) {
        return Err(problem(409, &format!("A branch named {branch} already exists. Choose another name.")));
    }
    if !base.is_empty() {
        if base.starts_with('-') {
            return Err(problem(400, "Invalid base branch."));
        }
        git(root, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")])?;
    }
    let mut parent = auth::home().join("worktrees");
    if grouped {
        parent.push(slug(root.file_name().and_then(|s| s.to_str()).unwrap_or("repository")));
    }
    fs::create_dir_all(&parent)?;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let path = parent.join(format!("{}-{}", util::clip(&slug(&branch), 60), &suffix[..6]));
    let path = path.to_string_lossy();
    let mut args = vec!["worktree", "add", "-b", &branch, &path];
    if !base.is_empty() {
        args.push(base);
    }
    let out = long(root, &args)?;
    Ok((Path::new(path.as_ref()).canonicalize()?, out))
}

/// Where a push of the current branch goes: the branch, the remote, the branch there, and whether to set the
/// upstream. From the repository's state alone, so it can be shown first and checked again right before.
fn push_plan(root: &Path, upstream: Option<&str>) -> Result<(String, String, String, bool)> {
    let branch = query(root, &["branch", "--show-current"]);
    if branch.is_empty() {
        return Err(problem(400, "Switch to a branch before pushing."));
    }
    branch_name(root, &branch)?;
    let remotes = git(root, &["remote"])?;
    if remotes.trim().is_empty() {
        return Err(problem(400, "Add a remote in the Git panel before pushing."));
    }
    // By its exact name: never an option, an empty or an unknown name.
    let known = |name: &str| {
        if name.is_empty() || name.starts_with('-') || !remotes.lines().any(|r| r == name) {
            return Err(problem(400, "Choose a configured remote."));
        }
        Ok(name.to_string())
    };
    if let Some(name) = upstream {
        return Ok((branch.clone(), known(name)?, branch, true));
    }
    if query(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        return Ok((branch.clone(), known(pick_remote(&remotes))?, branch, true));
    }
    let (remote, into) = push_target(root, &branch).ok_or_else(|| {
        problem(409, "Git's configuration does not name one branch this push would update. Push from a terminal.")
    })?;
    Ok((branch, known(&remote)?, into, false))
}

/// Push the current branch to the one branch the plan names, as one explicit refspec: push.default or a remote's
/// push refspecs cannot widen it. `expect` is the "remote/branch" the confirmation showed. If that changed, nothing
/// is pushed and the person confirms again.
pub(super) fn push(root: &Path, upstream: Option<&str>, expect: Option<&str>) -> Result<String> {
    let (branch, remote, into, track) = push_plan(root, upstream)?;
    if expect.is_some_and(|e| e != format!("{remote}/{into}")) {
        return Err(problem(
            409,
            &format!(
                "The push target changed to {remote}/{into} after you confirmed. Nothing was pushed; check the branch \
                 and remote, then push again."
            ),
        ));
    }
    let refspec = format!("refs/heads/{branch}:refs/heads/{into}");
    branch_name(root, &into)?;
    // The repository's config does not choose the program run on the other side (a command-line --receive-pack wins
    // over remote.<name>.receivepack; a -c one would not), nor an ext:: transport.
    let mut args = vec!["-c", "protocol.ext.allow=never", "push", "--receive-pack=git-receive-pack"];
    if track {
        args.push("--set-upstream");
    }
    args.extend(["--", &remote, &refspec]);
    long(root, &args)
}

fn create_pr(hub: &Hub, root: &Path, d: &Value) -> Result<Value> {
    let state = summary(hub, root, false)?;
    let (branch, base) = (s(&state, "branch"), s(&state, "default"));
    if branch.is_empty() || base == branch {
        return Err(problem(
            400,
            &format!(
                "Create a branch for this work first: pull requests go into {}.",
                if base.is_empty() { "the default branch" } else { base }
            ),
        ));
    }
    // Either the push puts the commits somewhere, or they are already where the branch's upstream says.
    let upstream = s(&state, "upstream").split_once('/');
    let (at, head) = match upstream.filter(|_| state["ahead"] == 0) {
        Some((_, into)) if into == base => {
            return Err(problem(409, "This branch has no commits of its own to open a pull request for."));
        }
        Some((remote, into)) => (repository(root, remote, false), into.to_string()),
        None => {
            let (_, remote, into, _) = push_plan(root, None)?;
            push(root, None, d["expect"].as_str())?;
            (repository(root, &remote, true), into)
        }
    };
    hub.pull_requests.cache.lock().unwrap().0.remove(&(root.into(), branch.into()));
    // Commits in a fork are named by its owner. The pull request itself goes to `remote`.
    let owner = at.filter(|at| Some(at) != repository(root, s(&state, "remote"), false).as_ref());
    let owner = owner.as_deref().and_then(|path| path.split('/').next()).unwrap_or_default().to_string();
    if state["gh"] == true {
        let from = if owner.is_empty() { head } else { format!("{owner}:{head}") };
        let mut args = vec!["pr", "create", "--head", &from];
        if !base.is_empty() {
            args.extend(["--base", base]);
        }
        let (title, body) = (util::clip(s(d, "title"), 300), util::clip(s(d, "body"), 20000));
        if title.trim().is_empty() {
            args.push("--fill");
        } else {
            args.extend(["--title", &title, "--body", &body]);
        }
        let out = run(root, "gh", &args, 120)?;
        let url = out.split_whitespace().rev().find(|v| v.starts_with("https://")).unwrap_or_default();
        return Ok(json!({"url":url,"output":out,"created":true}));
    }
    let web = state["web"].as_str().ok_or_else(|| {
        problem(400, "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.")
    })?;
    let mut head = files::encoded(&head);
    if !owner.is_empty() {
        head = format!("{}:{head}", files::encoded(&owner));
    }
    let base = files::encoded(if base.is_empty() { "main" } else { base });
    Ok(json!({"url":format!("{web}/compare/{base}...{head}?expand=1"),"created":false}))
}

fn merge_back(hub: &Hub, root: &Path) -> Result<Value> {
    let main = &main_tree(root)?;
    if main == root {
        return Err(problem(400, "This conversation is not in a linked worktree."));
    }
    hub.idle_folder(main)?;
    let branch = query(root, &["branch", "--show-current"]);
    if branch.is_empty() {
        return Err(problem(400, "The worktree is not on a branch."));
    }
    let status = ["status", "--porcelain=v1", "--untracked-files=no"];
    if !git(root, &status)?.trim().is_empty() {
        return Err(problem(409, "Commit the worktree's changes first: only commits are merged."));
    }
    let target = query(main, &["branch", "--show-current"]);
    if target.is_empty() {
        return Err(problem(409, "The main folder is not on a branch."));
    }
    if branch == target {
        return Err(problem(409, "The main folder has this branch checked out already."));
    }
    if !git(main, &status)?.trim().is_empty() {
        return Err(problem(
            409,
            &format!(
                "The main folder ({}) has uncommitted changes. \
            Commit or stash them, then merge again.",
                main.display()
            ),
        ));
    }
    let merging = || git(main, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]).is_ok();
    if merging() {
        return Err(problem(409, "Finish the merge in the main folder first."));
    }
    match long(main, &["merge", "--no-ff", "--no-edit", &branch]) {
        Ok(out) => Ok(json!({"output":out,"into":target,"main":main,"branch":branch})),
        Err(e) if merging() => {
            git(main, &["merge", "--abort"])?;
            Err(problem(
                409,
                &format!(
                    "The merge into {target} conflicts, so it was undone; nothing changed in {}. \
                Merge in a terminal to resolve it.\n\n{}",
                    main.display(),
                    s(&e.data, "error")
                ),
            ))
        }
        Err(e) => Err(e),
    }
}

impl Hub {
    pub(super) fn git_flow(&self, root: &Path, op: &str, d: &Value) -> Result<Value> {
        if op != "commit-all" {
            confirm(d, "Confirm the push.")?;
        }
        if op == "merge-back" {
            return merge_back(self, root);
        }
        let mut out = String::new();
        if matches!(op, "commit-all" | "commit-push") || op == "create-pr" && !s(d, "message").trim().is_empty() {
            out = commit(root, d, true)?;
        }
        if matches!(op, "commit-push" | "push-auto") {
            out += &push(root, None, d["expect"].as_str())?;
        }
        if op == "create-pr" {
            let mut pr = create_pr(self, root, d)?;
            pr["commit"] = json!(out);
            return Ok(pr);
        }
        Ok(json!({"output":out}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_address_drops_user_and_port_and_encodes_only_web_remotes() {
        for address in
            ["git@github.com:me/proj.git", "ssh://git@github.com:22/me/proj", "https://github.com/me/proj.git/"]
        {
            assert_eq!(web_url(address).as_deref(), Some("https://github.com/me/proj"));
        }
        assert_eq!(web_url("/some/local/path"), None);
    }

    #[test]
    fn the_git_header_follows_the_current_branch_and_never_auto_pushes() {
        let mut v = json!({"repo":true,"branch":"main","default":"main","remote":"origin",
            "upstream":"origin/main","changes":0,"ahead":0,"behind":0});
        assert!(quick(&v)["action"].is_null());
        v["ahead"] = json!(1);
        assert_eq!(quick(&v)["action"], "push");
        v["behind"] = json!(1);
        assert!(quick(&v)["action"].is_null());
        v["ahead"] = json!(0);
        assert_eq!(quick(&v)["action"], "pull");
        v["branch"] = json!("feature");
        v["changes"] = json!(3);
        assert_eq!(quick(&v)["action"], "commit");
        v["behind"] = json!(0);
        assert_eq!(quick(&v)["action"], "commit-push-pr");
        v["pr"] = json!({"state":"OPEN"});
        assert_eq!(quick(&v)["action"], "commit-push");
    }
}
