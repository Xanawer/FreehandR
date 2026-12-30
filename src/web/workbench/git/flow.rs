//! The Git header and worktree actions. Summary reads do not start a repository operation.
use super::*;
use crate::web::files;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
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

/// The addresses a remote is read from, or pushed to.
fn addresses(root: &Path, remote: &str, push: bool) -> Vec<String> {
    let mut args = vec!["remote", "get-url", "--all"];
    if push {
        args.push("--push");
    }
    args.extend(["--", remote]);
    peek(root, &args).lines().map(str::to_string).collect()
}

/// A remote's address with the host it stands for: the name in it can be one from the person's SSH configuration.
#[derive(Clone, PartialEq)]
struct Address {
    url: String,
    host: Option<String>,
}

/// "user@host" of an address that Git reaches through SSH.
fn ssh_login(url: &str) -> Option<&str> {
    let login = match url.split_once("://") {
        Some(("ssh", rest)) => {
            let login = rest.split('/').next()?;
            login.rsplit_once(':').filter(|(_, port)| port.bytes().all(|c| c.is_ascii_digit())).map_or(login, |l| l.0)
        }
        Some(_) => return None,
        None => url.split_once(':')?.0,
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-@".contains(c);
    (!login.is_empty() && !login.starts_with('-') && login.chars().all(plain)).then_some(login)
}

/// Whether the host behind an SSH login may be the one that was asked for a moment ago.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Hosts {
    /// To show the state of Git, which the page does again and again. A person's SSH configuration can run a command
    /// for each question.
    Remembered,
    /// For all that is confirmed or done: another request's answer, which can be late, never counts here.
    Asked,
}

type HostKey = (PathBuf, String);
static HOSTS: Mutex<BTreeMap<HostKey, (Instant, Option<String>)>> = Mutex::new(BTreeMap::new());
const HOST_AGE: Duration = Duration::from_secs(60);

fn ssh_host(root: &Path, login: &str, hosts: Hosts) -> Option<String> {
    let key = (root.to_path_buf(), login.to_string());
    if hosts == Hosts::Remembered {
        let mut known = HOSTS.lock().unwrap();
        known.retain(|_, (at, _)| at.elapsed() < HOST_AGE);
        if let Some((_, host)) = known.get(&key) {
            return host.clone();
        }
    }
    let asked = Instant::now();
    let host = run(root, "ssh", &["-G", "--", login], 5).ok().and_then(|text| {
        let host = text.lines().find_map(|line| line.strip_prefix("hostname "))?.trim().to_lowercase();
        Some(if host == "ssh.github.com" { "github.com".into() } else { host })
    });
    let mut known = HOSTS.lock().unwrap();
    if known.get(&key).is_none_or(|(at, _)| *at <= asked) {
        known.insert(key, (asked, host.clone()));
    }
    host
}

impl Address {
    fn of(root: &Path, url: String, hosts: Hosts) -> Self {
        let host = ssh_login(&url).and_then(|login| ssh_host(root, login, hosts));
        Self { url, host }
    }

    /// The page of the repository.
    fn web(&self) -> Option<String> {
        let web = web_url(&self.url)?;
        let (host, path) = web.strip_prefix("https://")?.split_once('/')?;
        Some(format!("https://{}/{path}", self.host.as_deref().unwrap_or(host)))
    }

    /// As a person knows it: "github.com/owner/name", or a path or other address without its credentials.
    fn place(&self) -> String {
        match self.web() {
            Some(web) => web.trim_start_matches("https://").to_lowercase(),
            None => match self.url.split_once("://") {
                Some((scheme, rest)) => {
                    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
                    format!("{scheme}://{}/{path}", host.rsplit('@').next().unwrap_or(host))
                }
                None => self.url.clone(),
            },
        }
    }

    /// "owner/name" of a repository on the web.
    fn repository(&self) -> Option<String> {
        Some(self.web()?.strip_prefix("https://")?.split_once('/')?.1.to_lowercase())
    }

    /// The repository for gh's --repo, which else picks one of the remotes. None for an address it cannot name.
    fn for_gh(&self) -> Option<String> {
        let web = self.web()?;
        let name = web.strip_prefix("https://")?;
        name.split_once('/').filter(|(host, _)| host.contains('.')).map(|_| name.to_string())
    }

    fn id(&self) -> Value {
        json!([self.url, self.host])
    }
}

/// Everything that a confirmation shows or stands for, read once: what is shown is what is confirmed.
struct Ways {
    plan: Result<Plan>,
    /// Where the branch's remote is read from.
    read: Address,
}

impl Ways {
    fn of(root: &Path, state: &Value, hosts: Hosts) -> Self {
        let plan = plan(root, None, hosts).and_then(|plan| {
            if plan.branch != s(state, "branch") {
                return Err(problem(409, "The branch changed meanwhile. Try again."));
            }
            Ok(plan)
        });
        let url = addresses(root, s(state, "remote"), false).into_iter().next().unwrap_or_default();
        Self { plan, read: Address::of(root, url, hosts) }
    }

    fn plan(&self) -> Result<&Plan> {
        self.plan.as_ref().map_err(|e| Error::new(e.status, s(&e.data, "error")))
    }
}

/// Say before an error what was done until then.
fn after<T>(done: &str, result: Result<T>) -> Result<T> {
    result.map_err(|mut e| {
        if !done.is_empty() {
            e.data["error"] = json!(format!("{done} {}", s(&e.data, "error")));
        }
        e
    })
}

const COMMITTED: &str = "The commit was made, but nothing was pushed.";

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
    // Without a default branch there is nothing to make a pull request for.
    let default = state["branch"] == state["default"] || s(state, "default").is_empty();
    let to_base = state["to_base"].as_str();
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
        if no_remote || behind || to_base.is_some() {
            button("Commit", "commit")
        } else if open || default || !state["pr_commit_off"].is_null() {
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
    } else if let Some(why) = to_base.filter(|_| ahead) {
        hint("Push", why)
    } else if ahead && (default || open || !state["pr_off"].is_null()) {
        button("Push", "push")
    } else if ahead {
        button("Push & create PR", "push-pr")
    } else if open {
        button("View PR", "view-pr")
    } else if !default && !s(state, "upstream").is_empty() {
        match state["pr_off"].as_str() {
            Some(why) => hint("Create PR", why),
            None => button("Create PR", "pr"),
        }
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
    let (ahead_opt, head) = std::thread::scope(|sc| {
        let ahead_h =
            need_ahead.then(|| sc.spawn(|| peek(root, &["rev-list", "--count", "HEAD"]).parse().unwrap_or(0)));
        let head_h = (!remote.is_empty()).then(|| {
            let r = format!("refs/remotes/{remote}/HEAD");
            sc.spawn(move || peek(root, &["symbolic-ref", "--quiet", "--short", &r]))
        });
        (ahead_h.map(|h| h.join().unwrap()), head_h.map(|h| h.join().unwrap()).unwrap_or_default())
    });
    if let Some(n) = ahead_opt {
        ahead = n;
    }
    let base = head
        .split_once('/')
        .map(|(_, branch)| branch)
        .unwrap_or_else(|| ["main", "master", "trunk"].into_iter().find(|b| branches.contains(b)).unwrap_or_default());
    let gh = has_gh();
    let pr = if pr && gh && !remote.is_empty() && !branch.is_empty() && branch != base {
        hub.pull_requests.get(root, &branch)
    } else {
        Value::Null
    };
    let changed = files.iter().take(20).map(|v| s(v, "path")).collect::<Vec<_>>();
    let mut data = json!({"repo":true,"root":root,"branch":branch,"changes":files.len(),"upstream":upstream,
        "changed":changed,"ahead":ahead,"behind":behind,"remote":remote,"default":base,"default_known":!head.is_empty(),
        "web":Value::Null,"worktree":&main!=root,"main":main,"gh":gh,"branches":branches,"pr":pr});
    if !remote.is_empty() {
        let ways = Ways::of(root, &data, Hosts::Remembered);
        data["web"] = json!(ways.read.web());
        data["pr_repo"] = json!(ways.read.place());
        // Without a plan the reason comes with the attempt.
        if let Ok(plan) = &ways.plan {
            let shown = plan.shown();
            data["push_to"] = shown["to"].clone();
            // Named where it is not the one that the branch's remote is read from.
            data["push_repo"] = json!((data["pr_repo"] != shown["repo"]).then_some(&shown["repo"]));
            data["push_id"] = shown["id"].clone();
            data["to_base"] = json!(into_base(&data, &plan.into).filter(|_| plan.into != branch));
        }
        // As things are, and after the commit that comes first where there are changes: the ID, or why there is none.
        for (id, off, more) in [("pr_id", "pr_off", false), ("pr_commit_id", "pr_commit_off", true)] {
            match PullRequest::of(&ways, &data, more) {
                Ok(request) => data[id] = json!(request.id()),
                Err(e) => data[off] = e.data["error"].clone(),
            }
        }
    }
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

/// One push: the current branch, to one branch of one repository. From the repository's state alone, so it can be shown
/// first and checked again right before.
#[derive(Clone)]
pub(super) struct Plan {
    branch: String,
    remote: String,
    into: String,
    /// Set the upstream too.
    track: bool,
    at: Address,
}

impl Plan {
    /// What a confirmation stands for. The page sends it back: with another branch, destination or address nothing is
    /// done and the person confirms again.
    fn id(&self) -> String {
        let all = json!(["push", self.branch, self.remote, self.into, self.track, self.at.id()]);
        util::sha_hex(crate::pyjson::dumps(&all).as_bytes())
    }

    fn check(&self, expect: Option<&str>) -> Result<()> {
        if expect == Some(&self.id()) {
            return Ok(());
        }
        Err(problem(
            409,
            &format!(
                "This would push {} to {}/{} at {}, which is not what you confirmed. Check the branch and remote, \
                 then try again.",
                self.branch,
                self.remote,
                self.into,
                self.at.place()
            ),
        ))
    }

    /// For a confirmation: the branch, the branch it goes to, and the repository.
    fn shown(&self) -> Value {
        let to = format!("{}/{}", self.remote, self.into);
        json!({"branch":self.branch,"to":to,"repo":self.at.place(),"id":self.id()})
    }
}

pub(in crate::web) fn push_preview(cwd: &Path, upstream: &str) -> Result<Value> {
    let root = &root(cwd)?;
    Ok(plan(root, Some(upstream).filter(|name| !name.is_empty()), Hosts::Asked)?.shown())
}

pub(super) fn plan(root: &Path, upstream: Option<&str>, hosts: Hosts) -> Result<Plan> {
    let (branch, remote, into, track) = target(root, upstream)?;
    branch_name(root, &into)?;
    // Git pushes to every address of the remote. Only one can be shown and confirmed.
    let mut urls = addresses(root, &remote, true);
    if urls.len() != 1 {
        return Err(problem(
            409,
            &format!("{remote} pushes to {} addresses. Push from a terminal, or set one push URL.", urls.len()),
        ));
    }
    Ok(Plan { branch, remote, into, track, at: Address::of(root, urls.remove(0), hosts) })
}

/// The branch, the remote, the branch there, and whether to set the upstream.
fn target(root: &Path, upstream: Option<&str>) -> Result<(String, String, String, bool)> {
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
    let (remote, into, track) = push_target(root, &branch).ok_or_else(|| {
        problem(409, "Git's configuration does not name one branch this push would update. Push from a terminal.")
    })?;
    Ok((branch, known(&remote)?, into, track))
}

/// Push as one explicit refspec: push.default or a remote's push refspecs cannot widen it.
fn send(root: &Path, plan: &Plan) -> Result<String> {
    let Plan { branch, remote, into, track, .. } = plan;
    let refspec = format!("refs/heads/{branch}:refs/heads/{into}");
    // The repository's config does not choose the program run on the other side (a command-line --receive-pack wins
    // over remote.<name>.receivepack; a -c one would not), nor an ext:: transport.
    let mut args = vec!["-c", "protocol.ext.allow=never", "push", "--receive-pack=git-receive-pack"];
    if *track {
        args.push("--set-upstream");
    }
    args.extend(["--", remote, &refspec]);
    long(root, &args)
}

pub(super) fn push(root: &Path, upstream: Option<&str>, expect: Option<&str>) -> Result<String> {
    let plan = plan(root, upstream, Hosts::Asked)?;
    plan.check(expect)?;
    send(root, &plan)
}

const TO_BASE: &str = "A push of this branch goes straight into the branch that pull requests are made for. Push it \
    under its own name first, in a terminal: git push -u REMOTE BRANCH";

const NO_BASE: &str = "The branch that pull requests are made for is not known here. Run \
    git remote set-head REMOTE --auto in a terminal, then try again.";

/// Why a push of `branch` into `into` is no way to ask for a review. Without the remote's own word for its default
/// branch, `default` is a guess: then only a push to the branch's own name surely leaves it alone.
fn into_base(state: &Value, into: &str) -> Option<&'static str> {
    let (branch, base) = (s(state, "branch"), s(state, "default"));
    if into == base && branch != base {
        Some(TO_BASE)
    } else if base.is_empty() || state["default_known"] != true && into != branch {
        Some(NO_BASE)
    } else {
        None
    }
}

/// Where a pull request's commits come from.
enum From {
    /// They are pushed first.
    Push(Plan),
    /// They are in the branch's upstream already: the address, and the branch there.
    Upstream(Address, String),
}

impl From {
    fn of(ways: &Ways, state: &Value, more: bool) -> Result<Self> {
        let upstream = s(state, "upstream").split_once('/').filter(|_| state["ahead"] == 0 && !more);
        if let Some((_, into)) = upstream {
            if into == s(state, "default") {
                return Err(problem(409, "This branch has no commits of its own to open a pull request for."));
            }
            if let Some(why) = into_base(state, into) {
                return Err(problem(409, why));
            }
            return Ok(Self::Upstream(ways.read.clone(), into.into()));
        }
        let plan = ways.plan()?;
        match into_base(state, &plan.into) {
            Some(why) => Err(problem(409, why)),
            None => Ok(Self::Push(plan.clone())),
        }
    }
}

/// A pull request as it is confirmed: whose commits, and into which branch of which repository.
struct PullRequest {
    branch: String,
    from: From,
    at: Address,
    base: String,
}

impl PullRequest {
    /// `more`: a commit is made first, so there is something to push.
    fn of(ways: &Ways, state: &Value, more: bool) -> Result<Self> {
        let from = From::of(ways, state, more)?;
        let at = ways.read.clone();
        if state["gh"] == true && at.for_gh().is_none() {
            let why = format!("The GitHub CLI cannot open a pull request at {}.", at.place());
            return Err(problem(409, &why));
        }
        Ok(Self { branch: s(state, "branch").into(), from, at, base: s(state, "default").into() })
    }

    /// See `Plan::id`. Opening a request without a push is another thing to confirm than one with it.
    fn id(&self) -> String {
        let from = match &self.from {
            From::Push(plan) => json!(["push", plan.id()]),
            From::Upstream(at, into) => json!(["open", at.id(), into]),
        };
        let all = json!(["pr", self.branch, from, self.at.id(), self.base]);
        util::sha_hex(crate::pyjson::dumps(&all).as_bytes())
    }

    fn check(&self, expect: Option<&str>) -> Result<()> {
        if expect == Some(&self.id()) {
            return Ok(());
        }
        let from = match &self.from {
            From::Push(plan) => {
                format!("push {} to {}/{} at {}", self.branch, plan.remote, plan.into, plan.at.place())
            }
            From::Upstream(at, into) => format!("take {into} at {}", at.place()),
        };
        Err(problem(
            409,
            &format!(
                "This would {from} for a pull request into {} at {}, which is not what you confirmed. Check \
                 the branch and remote, then try again.",
                self.base,
                self.at.place()
            ),
        ))
    }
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
    // All of it is settled before anything is done.
    let message = !s(d, "message").trim().is_empty();
    let expect = d["expect"].as_str();
    const NOTHING: &str = "Nothing was committed, pushed or opened.";
    let settle = |state: &Value| {
        let request = PullRequest::of(&Ways::of(root, state, Hosts::Asked), state, message)?;
        request.check(expect).map(|()| request)
    };
    let mut request = after(NOTHING, settle(&state))?;
    let mut done = String::new();
    if message {
        done = commit(root, d, true)?;
        // A commit hook can have changed the branch or the remotes.
        request = after(COMMITTED, summary(hub, root, false).and_then(|state| settle(&state)))?;
    }
    let PullRequest { branch, from, at: into, base } = request;
    let (branch, base) = (branch.as_str(), base.as_str());
    let (at, head, so_far) = match from {
        From::Push(plan) => {
            let so_far = if message { "The commit was made, but the push did not finish." } else { "" };
            after(so_far, send(root, &plan))?;
            (
                plan.at,
                plan.into,
                if message { "The commit was made and pushed, but" } else { "The branch was pushed, but" },
            )
        }
        From::Upstream(at, into) => (at, into, ""),
    };
    let so_far = if so_far.is_empty() { String::new() } else { format!("{so_far} no pull request was opened.") };
    hub.pull_requests.cache.lock().unwrap().0.remove(&(root.into(), branch.into()));
    // Commits in a fork are named by its owner.
    let owner = at.repository().filter(|from| Some(from) != into.repository().as_ref());
    let owner = owner.as_deref().and_then(|path| path.split('/').next()).unwrap_or_default().to_string();
    if let Some(repo) = into.for_gh().filter(|_| state["gh"] == true) {
        let from = if owner.is_empty() { head } else { format!("{owner}:{head}") };
        let mut args = vec!["pr", "create", "--repo", &repo, "--head", &from];
        args.extend(["--base", base]);
        let (title, body) = (util::clip(s(d, "title"), 300), util::clip(s(d, "body"), 20000));
        if title.trim().is_empty() {
            args.push("--fill");
        } else {
            args.extend(["--title", &title, "--body", &body]);
        }
        let out = after(&so_far, run(root, "gh", &args, 120))?;
        let url = out.split_whitespace().rev().find(|v| v.starts_with("https://")).unwrap_or_default();
        return Ok(json!({"url":url,"output":out,"created":true,"commit":done}));
    }
    let web = into.web().ok_or_else(|| {
        problem(400, "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.")
    });
    let web = after(&so_far, web)?;
    let mut head = files::encoded(&head);
    if !owner.is_empty() {
        head = format!("{}:{head}", files::encoded(&owner));
    }
    let base = files::encoded(base);
    Ok(json!({"url":format!("{web}/compare/{base}...{head}?expand=1"),"created":false,"commit":done}))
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
        if op == "create-pr" {
            return create_pr(self, root, d);
        }
        let expect = d["expect"].as_str();
        if op == "commit-push" {
            after(
                "Nothing was committed or pushed.",
                plan(root, None, Hosts::Asked).and_then(|plan| plan.check(expect)),
            )?;
        }
        let mut out = String::new();
        if matches!(op, "commit-all" | "commit-push") {
            out = commit(root, d, true)?;
        }
        if matches!(op, "commit-push" | "push-auto") {
            let committed = op == "commit-push";
            let plan = plan(root, None, Hosts::Asked).and_then(|plan| plan.check(expect).map(|()| plan));
            let plan = after(if committed { COMMITTED } else { "Nothing was pushed." }, plan)?;
            let so_far = if committed { "The commit was made, but the push did not finish." } else { "" };
            out += &after(so_far, send(root, &plan))?;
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
