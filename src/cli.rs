//! Command line entry point: the interactive session, headless runs and the subcommands.

mod check;
mod harbor;
#[cfg(target_os = "macos")]
mod mac_update;
mod maintenance;
mod stats;
mod tuning;
pub(crate) mod workbench;

use crate::render::{self, JsonEvents, Renderer, JSON_SCHEMA};
use crate::runtime::agent::{self, Agent, TurnError, RUST_VERSION, VERSION};
use crate::runtime::auth::oauth::OAuth;
use crate::runtime::calltrace;
use crate::runtime::providers::{self, ANTHROPIC, CHAT, COPILOT, RESPONSES};
use crate::runtime::{agent::Shared, auth, auth::method::Method, cliproxy, copilot};
use crate::services::{keyed_services, one_off};
use crate::session;
use crate::util;
use clap::{Parser, Subcommand};
use serde_json::{json, Map, Value};
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const UNTRUSTED_HEADLESS: &str =
    "This folder is not trusted, so its AGENTS.md and project skills are left out. To \
load them, run `freehand` here once and trust the folder.";

/// What --provider takes: an API, a subscription sign-in, or a service with an address of its own. "anthropic" is the
/// API, and OpenAI's is the default one.
fn provider_choices() -> clap::builder::PossibleValuesParser {
    let services = session::services().iter().filter(|s| one_off(s.name).is_some()).map(|s| s.name);
    let sign_ins = OAuth::ALL.into_iter().map(OAuth::id);
    clap::builder::PossibleValuesParser::new(
        [RESPONSES, ANTHROPIC, CHAT, COPILOT].into_iter().chain(sign_ins).chain(services),
    )
}

#[derive(Parser, Debug)]
#[command(name = "freehand", version = RUST_VERSION)]
#[command(about = "An agent harness that leaves the decisions to the model. Run \
without a command for an interactive session in the current directory.")]
pub struct Cli {
    /// run TASK without the interactive UI; activity goes to stderr, the final summary to stdout. `-p -` reads TASK
    /// from standard input
    #[arg(short = 'p', long = "print", value_name = "TASK", allow_hyphen_values = true)]
    pub task: Option<String>,
    /// with -p: print one JSON event per line on stdout (text, tool_start, tool_end, context_edit, ..., then result)
    #[arg(long)]
    pub json: bool,
    /// continue the most recent session in this directory (with -p: TASK is its next message)
    #[arg(short = 'c', long = "continue")]
    pub cont: bool,
    /// resume a session by ID (prefix), or pick one from this directory
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "SESSION")]
    pub resume: Option<String>,
    /// with --resume or -c: go on in a copy of the session, leaving it as it was
    #[arg(long, visible_alias = "fork-session")]
    pub fork: bool,
    /// model for this session
    #[arg(long)]
    pub model: Option<String>,
    /// reasoning effort for this session (none turns thinking off, persistent follows long-running tasks)
    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(crate::modelmetadata::LEVELS.iter().copied()))]
    pub effort: Option<String>,
    /// model API (OpenAI Responses by default), a subscription sign-in, or a service as `freehand login` set it up
    #[arg(long, value_parser = provider_choices())]
    pub provider: Option<String>,
    /// API base URL, e.g. https://openrouter.ai/api/v1 for --provider openai-chat
    #[arg(long)]
    pub api_base: Option<String>,
    /// environment variable that holds the API key
    #[arg(long)]
    pub api_key_env: Option<String>,
    /// use the local CLIProxy pool for a new session, models or acp (does not change the default)
    #[arg(long, global = true)]
    pub cliproxy: bool,
    #[command(subcommand)]
    pub command: Option<Cmd>,
    /// the session's first message, when the first word is not a command
    #[arg(skip)]
    pub first: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Sign in with a subscription or a cloud account, or save a service API key
    Login(LoginArgs),
    /// revoke ChatGPT sign-in or remove a saved login (codex, claude, claude-code, opencode, copilot) or API key
    Logout {
        #[arg(default_value = "chatgpt")]
        service: String,
        /// remove the key saved under this variable's name
        #[arg(long, value_name = "NAME")]
        key_env: Option<String>,
    },
    /// show the sign-in and which API keys are there
    Status,
    /// list the models you can use
    Models {
        /// default: the provider of new sessions
        #[arg(long, value_parser = provider_choices())]
        provider: Option<String>,
        /// refresh model capabilities and pricing from the catalog
        #[arg(long)]
        sync: bool,
        /// override the catalog JSON URL for --sync
        #[arg(long)]
        catalog_url: Option<String>,
    },
    /// list, export or delete sessions
    Sessions {
        #[arg(default_value = "list", value_parser = ["list", "export", "rm"])]
        action: String,
        /// session ID (a unique prefix is enough)
        id: Option<String>,
        /// list sessions from every directory
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// export: write to this file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// export: a self-contained web page instead of Markdown
        #[arg(long)]
        html: bool,
        /// rm: do not ask
        #[arg(short, long)]
        yes: bool,
    },
    /// what each model call of a session was sent and got back
    Trace {
        /// session ID (a unique prefix; default: the latest session here)
        id: Option<String>,
        /// print request N exactly as it was sent (JSON)
        #[arg(long)]
        request: Option<i64>,
        /// rebuild every request and check it against its hash
        #[arg(long)]
        verify: bool,
        /// --request: write to this file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Open the browser interface on this machine only.
    Web {
        /// Port on 127.0.0.1 (default: any free one)
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Print the address without opening a browser
        #[arg(long)]
        no_open: bool,
        /// Find or start a background server for the desktop client
        #[arg(long)]
        background: bool,
        #[arg(long, hide = true)]
        daemon: bool,
        /// Print one JSON line for the program that started this server
        #[arg(long)]
        json: bool,
    },
    /// Connect an editor over ACP v1 on standard input and output.
    Acp {
        /// Use a T3 Code Codex provider's cached model catalog with --api-base and --api-key-env
        #[arg(long, value_name = "FILE")]
        t3_codex: Option<PathBuf>,
    },
    /// Configure MCP servers, inspect tools or call one.
    Mcp {
        #[command(subcommand)]
        action: Option<crate::mcp::Action>,
    },
    /// list the skills a session here is told about
    Skills,
    /// live provider check with a small streamed agent run and a Bash command
    Check(check::Options),
    /// token use for Freehand, Codex and Claude Code from local logs
    Stats {
        /// time range in days
        #[arg(long, default_value_t = 7., value_parser = maintenance::days, allow_negative_numbers = true)]
        days: f64,
        /// one row per tool and model
        #[arg(long)]
        by_model: bool,
    },
    /// offline environment and private file permission checks
    Doctor,
    /// Show or change FreehandR-only output filters. Both are off by default.
    Tuning(tuning::Options),
    /// reclaim space under FREEHAND_HOME
    Gc {
        /// remove trash and tool outputs older than this many days
        #[arg(long, default_value_t = 30., value_parser = maintenance::days, allow_negative_numbers = true)]
        days: f64,
        /// list what would be deleted
        #[arg(long)]
        dry_run: bool,
    },
    /// Update a local Mac app from Xanawer/FreehandR main, upgrade Homebrew or show instructions
    Update {
        /// Check for changes without building or installing anything
        #[arg(long)]
        check: bool,
        /// Also rebuild the installed Workbench and T3 provider (local Mac app only)
        #[arg(long, conflicts_with = "check")]
        all: bool,
    },
    /// open the desktop window: projects, conversations and a composer, on the same sessions
    App {
        /// open the full desktop workbench with the Rust service
        #[arg(long)]
        workbench: bool,
    },
    /// run the session in $FREEHAND_SESSION (default /freehand) headless: the container mode of the runtime
    #[command(hide = true)]
    Run {
        /// Build the benchmark files from a single JSON object on stdin.
        #[arg(long)]
        prepare_harbor: bool,
    },
}

#[derive(clap::Args, Debug)]
pub struct LoginArgs {
    /// chatgpt, codex, claude, claude-code, opencode or copilot to sign in; openai, anthropic, bedrock, azure or
    /// another service for its key or cloud account; cliproxy for a pool
    #[arg(default_value = "chatgpt")]
    service: String,
    /// OAuth provider instead of a service name (openai = codex, anthropic = claude)
    #[arg(long, value_parser = ["openai", "codex", "anthropic", "claude", "claude-code", "opencode"],
          conflicts_with_all = ["service", "key_env", "auth", "profile", "tenant", "key_command"])]
    provider: Option<String>,
    /// save a key under this variable's name instead, for a gateway or another service that config.json names
    /// with "api_key_env"
    #[arg(long, value_name = "NAME", conflicts_with_all = ["auth", "profile", "tenant", "key_command"])]
    key_env: Option<String>,
    /// sign requests with this cloud account instead of an API key: aws for bedrock, azure for azure and azure-claude
    #[arg(long, value_parser = ["aws", "azure"])]
    auth: Option<String>,
    /// the AWS profile to use (implies --auth aws; default: the environment's credentials or default profile)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["tenant", "key_command"])]
    profile: Option<String>,
    /// the Microsoft Entra tenant to use (implies --auth azure; default: the Azure CLI's)
    #[arg(long, value_name = "ID", conflicts_with = "key_command")]
    tenant: Option<String>,
    /// run this shell command for the API key when one is needed, instead of saving a key: a password manager or a
    /// company sign-in, like "op read op://work/openai/key"
    #[arg(long, value_name = "CMD", conflicts_with = "auth")]
    key_command: Option<String>,
    /// make this the provider of new sessions
    #[arg(long)]
    default: bool,
    /// the region of a regional service (bedrock: default AWS_REGION or us-east-1)
    #[arg(long)]
    region: Option<String>,
    /// the resource name in an Azure service's address (azure, azure-claude)
    #[arg(long)]
    resource: Option<String>,
    /// Google Cloud project ID for vertex or vertex-claude
    #[arg(long)]
    project: Option<String>,
    /// the deployment name an Azure service calls the model by
    #[arg(long)]
    deployment: Option<String>,
    /// register another ChatGPT account
    #[arg(long)]
    new_account: bool,
    /// local callback port
    #[arg(long, default_value_t = auth::DEFAULT_PORT)]
    port: u16,
    /// do not open a browser; for claude-code, require an existing Claude Code sign-in
    #[arg(long)]
    no_browser: bool,
    /// Copilot only: agree to keep the GitHub sign-in in a file under the private Freehand home
    #[arg(long)]
    allow_plaintext: bool,
}

impl LoginArgs {
    /// The sign-in that replaces an API key: the "auth" setting and what it reads from.
    fn signed_by(&self) -> Option<(&str, Option<&str>)> {
        if let Some(command) = &self.key_command {
            return Some(("command", Some(command)));
        }
        let mode = self.auth.as_deref();
        match (&self.profile, &self.tenant) {
            (Some(profile), _) => Some(("aws", Some(profile))),
            (_, Some(tenant)) => Some(("azure", Some(tenant))),
            _ => mode.map(|mode| (mode, None)),
        }
    }
}

const COMMANDS: &[&str] = &[
    "login", "logout", "status", "models", "sessions", "trace", "web", "acp", "mcp", "skills", "stats", "doctor", "gc",
    "update", "check", "app", "run", "help", "tuning",
];
const VALUE_OPTIONS: &[&str] = &["-p", "--print", "--model", "--effort", "--provider", "--api-base", "--api-key-env"];

/// `freehand "fix the failing test"`: a first word that is not a subcommand is the session's first message. Returns
/// the arguments without it, and the message.
pub fn first_message(argv: &[String]) -> (Vec<String>, Option<String>) {
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--" {
            return (argv.to_vec(), None);
        }
        if arg.starts_with('-') && arg != "-" {
            i += if VALUE_OPTIONS.contains(&arg.as_str()) { 2 } else { 1 };
            if arg == "--resume" && i < argv.len() && !argv[i].starts_with('-') && !COMMANDS.contains(&argv[i].as_str())
            {
                i += 1; // its optional session ID
            }
            continue;
        }
        if COMMANDS.contains(&arg.as_str()) {
            return (argv.to_vec(), None);
        }
        let mut rest = argv[..i].to_vec();
        rest.extend_from_slice(&argv[i + 1..]);
        return (rest, Some(arg.clone()));
    }
    (argv.to_vec(), None)
}

/// The cancel flag of the turn running now; Ctrl-C sets it.
fn current() -> &'static Mutex<Option<Arc<Shared>>> {
    static C: OnceLock<Mutex<Option<Arc<Shared>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

pub fn watch_interrupts(shared: &Arc<Shared>) {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    *current().lock().unwrap() = Some(shared.clone());
    INSTALLED.get_or_init(|| {
        let _ = ctrlc::set_handler(|| {
            if let Some(s) = current().lock().unwrap().as_ref() {
                s.cancel();
            }
        });
    });
}

/// True when *exe* is the program of a macOS app bundle (`X.app/Contents/MacOS/`) and was given nothing to do:
/// Finder opened the app, and the app is the window. In a terminal the bare command stays the interactive mode.
pub fn opened_as_app(exe: Option<&Path>, args: &[String]) -> bool {
    let Some(exe) = exe else { return false };
    let macos = exe.parent();
    let contents = macos.and_then(Path::parent);
    let bundle = contents.and_then(Path::parent);
    let in_bundle = macos.is_some_and(|d| d.ends_with("Contents/MacOS"))
        && bundle.is_some_and(|b| b.extension().is_some_and(|e| e == "app"));
    in_bundle && args.iter().all(|a| a.starts_with("-psn_"))
}

pub fn main(argv: Vec<String>) -> i32 {
    let code = run_command(argv);
    // A text reply does not wait for its file checkpoint. The process does.
    crate::snapshots::settle_all();
    code
}

fn run_command(argv: Vec<String>) -> i32 {
    if argv == ["__acp_mcp__"] {
        return crate::acp::worker();
    }
    let (rest, first) = first_message(&argv);
    let mut full = vec!["freehand".to_string()];
    full.extend(rest);
    let mut args = match Cli::try_parse_from(full) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    args.first = first;
    if args.first.is_some() && args.task.is_some() {
        eprintln!(
            "freehand: error: give the task once: after -p, or as '{}' without -p",
            args.first.as_deref().unwrap_or("")
        );
        return 2;
    }
    if !matches!(
        args.command,
        Some(Cmd::Web { .. } | Cmd::Run { .. } | Cmd::App { workbench: true } | Cmd::Update { .. })
    ) {
        if let Err(e) = session::read_settings() {
            eprintln!("{e}"); // The browser can back up and repair invalid settings from Service health.
            return 2;
        }
    }
    let mut overrides = Map::new();
    for (k, v) in [
        ("model", &args.model),
        ("reasoning_effort", &args.effort),
        ("provider", &args.provider),
        ("api_base", &args.api_base),
        ("api_key_env", &args.api_key_env),
    ] {
        if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
            overrides.insert(k.into(), json!(v));
        }
    }
    let new = matches!(args.command, None | Some(Cmd::Acp { .. })) && !args.cont && args.resume.is_none();
    if let Some(problem) =
        args.provider.as_deref().filter(|_| new).and_then(|p| service_problem(p, &session::load_settings()))
    {
        eprintln!("{problem}");
        return 2;
    }
    if args.cliproxy {
        let supported = matches!(
            args.command,
            None | Some(Cmd::Acp { t3_codex: None })
                | Some(Cmd::Models { provider: None, sync: false, catalog_url: None })
        );
        if !supported
            || args.cont
            || args.resume.is_some()
            || args.provider.is_some()
            || args.api_base.is_some()
            || args.api_key_env.is_some()
        {
            eprintln!("Use --cliproxy for new sessions, models or acp, without other connection flags.");
            return 2;
        }
        if matches!(args.command, Some(Cmd::Models { .. })) {
            return list_proxy();
        }
        overrides.insert("gateway".into(), cliproxy::gateway());
        let names = match crate::models::list(&overrides) {
            Ok(names) => names,
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        };
        let model = overrides.entry("model").or_insert_with(|| json!(names[0]));
        if !names.iter().any(|id| model == id) {
            eprintln!("Model not listed by CLIProxy. See `freehand --cliproxy models`.");
            return 2;
        }
    }
    if let Some(cmd) = args.command.take() {
        return match cmd {
            Cmd::Login(args) => cmd_login(args),
            Cmd::Logout { service, key_env } => cmd_logout(&service, key_env),
            Cmd::Status => cmd_status(),
            Cmd::Models { provider, sync, catalog_url } => {
                if sync {
                    cmd_sync(catalog_url.as_deref().filter(|s| !s.is_empty()))
                } else {
                    cmd_models(provider)
                }
            }
            Cmd::Sessions { action, id, all, limit, output, html, yes } => {
                cmd_sessions(&action, id, all, limit, output, html, yes)
            }
            Cmd::Trace { id, request, verify, output } => cmd_trace(id, request, verify, output),
            Cmd::Acp { t3_codex } => crate::acp::run(overrides, t3_codex.as_deref()),
            Cmd::Web { port, no_open, background, daemon, json } => {
                crate::web::run(port, no_open, background, daemon, json)
            }
            Cmd::Mcp { action } => crate::mcp::run(action),
            Cmd::Skills => cmd_skills(),
            Cmd::Check(opts) => check::run(opts, overrides),
            Cmd::Doctor => maintenance::doctor(),
            Cmd::Tuning(opts) => tuning::run(opts),
            Cmd::Stats { days, by_model } => stats::report(days, by_model),
            Cmd::Gc { days, dry_run } => maintenance::gc(days, dry_run),
            Cmd::Update { check, all } => maintenance::update(check, all),
            Cmd::App { workbench } => cmd_app(args.resume.as_deref(), args.cont, workbench),
            Cmd::Run { prepare_harbor: true } => harbor::prepare(),
            Cmd::Run { prepare_harbor: false } => agent::container_main(),
        };
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if args.provider.as_deref() == Some(CHAT)
        && !(overrides.contains_key("api_base") && overrides.contains_key("model"))
    {
        eprintln!(
            "--provider openai-chat needs --api-base and --model (for example --api-base https://openrouter.ai/api/v1 \
--model <model id> --api-key-env OPENROUTER_API_KEY)."
        );
        return 2;
    }
    if let Some(task) = args.task.clone() {
        return run_print(&task, &cwd, overrides, args.json, args.cont, args.resume.clone(), args.fork);
    }
    crate::repl::run_interactive(&cwd, &args, overrides)
}

/// Check after session selection because --continue and --resume can also start a new session.
pub(crate) fn new_effort_problem(cwd: &Path, overrides: &Map<String, Value>) -> Option<String> {
    let level = overrides.get("reasoning_effort")?.as_str()?;
    let cfg = session::new_config(cwd, false, overrides);
    let offered = session::model_efforts(&cfg, None);
    let model = cfg.get("model").and_then(Value::as_str).unwrap_or_default();
    if offered.contains(&level) {
        None
    } else if offered.is_empty() {
        Some(format!("The reasoning effort of {model} cannot be set."))
    } else {
        Some(format!("{model} takes the reasoning effort {}.", offered.join(", ")))
    }
}

/// A resumed session keeps its transcript format. Model and effort flags apply only to this invocation.
pub(crate) fn resume_overrides(cfg: &mut Map<String, Value>, overrides: &Map<String, Value>) -> Option<String> {
    use crate::modelmetadata::{fit_effort, PERSISTENT};
    let bound = ["provider", "api_base", "api_key_env"];
    let flags: Vec<_> =
        bound.iter().filter(|k| overrides.contains_key(**k)).map(|k| format!("--{}", k.replace('_', "-"))).collect();
    if !flags.is_empty() {
        eprintln!("Ignored for a resumed session: {}.", flags.join(", "));
    }
    // A new model brings its own context window and output limits, as /model and a new session give it. Repeating the
    // saved model is not a model switch.
    if let Some(model) = overrides.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
        if cfg.get("model").and_then(Value::as_str) != Some(model) {
            let mut wanted = cfg.clone();
            wanted.extend(
                overrides.iter().filter(|(k, _)| !bound.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())),
            );
            cfg.extend(session::model_changes(&wanted, model));
        }
    }
    for (key, value) in overrides {
        if !bound.contains(&key.as_str()) {
            cfg.insert(key.clone(), value.clone());
        }
    }
    if cfg.get("reasoning_effort").and_then(Value::as_str) == Some(PERSISTENT)
        && (overrides.contains_key("model") || overrides.contains_key("reasoning_effort"))
    {
        let offered = session::model_efforts(cfg, None);
        if !offered.contains(&PERSISTENT) {
            if overrides.contains_key("reasoning_effort") {
                let model = cfg.get("model").and_then(Value::as_str).unwrap_or_default();
                return Some(format!("Persistent mode is unavailable for {model} on this connection."));
            }
            cfg.insert("reasoning_effort".into(), fit_effort(&json!(PERSISTENT), &offered));
        }
    }
    None
}

/// A problem before anything ran. A script reading the events still gets its result line.
fn startup_error(problem: &str, code: &str, as_json: bool) -> i32 {
    eprintln!("{problem}");
    if as_json {
        let line = json!({"type": "result", "status": "error", "error_code": code, "summary": problem});
        println!("{}", crate::pyjson::dumps(&line));
    }
    2
}

/// Headless: one task, activity on stderr, the model's final reply on stdout. With *cont* or *resume* the task is the
/// next message of an earlier session, or with *fork* of a copy of it; `-` reads the task from standard input.
pub fn run_print(
    task: &str,
    cwd: &Path,
    overrides: Map<String, Value>,
    as_json: bool,
    cont: bool,
    resume: Option<String>,
    fork: bool,
) -> i32 {
    let mut task = task.to_string();
    if task.trim() == "-" {
        task.clear();
        let _ = std::io::stdin().read_to_string(&mut task);
    }
    if task.trim().is_empty() {
        let problem = "No task: give it after -p, or use `-p -` and write it to standard input.";
        return startup_error(problem, "empty_task", as_json);
    }
    let mut d: Option<PathBuf> = None;
    match resume.as_deref() {
        Some(id) if !id.is_empty() => match session::find(id) {
            Some(found) => d = Some(found),
            None => {
                let problem = format!("No single session matches '{id}' (see `freehand sessions --all`).");
                return startup_error(&problem, "session_not_found", as_json);
            }
        },
        _ if cont || resume.is_some() => match session::for_cwd(cwd, false).first() {
            Some(s) => d = Some(s.path.clone()),
            None => eprintln!("No earlier session in this directory; starting a new one."),
        },
        _ => {}
    }
    if let Some(old) = d.as_mut().filter(|_| fork) {
        // Go on in a copy: the session picked stays as it was.
        let name = |d: &Path| d.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match session::fork(old) {
            Ok(new) => {
                eprintln!("Forked {} into {}.", name(old), name(&new));
                *old = new;
            }
            Err(e) => return startup_error(&e, "fork_failed", as_json),
        }
    }
    let (rc, summary) = match d {
        Some(d) => run_headless(&d, as_json, Some(task.trim()), &overrides),
        None => {
            if let Some(problem) = new_effort_problem(cwd, &overrides) {
                return startup_error(&problem, "invalid_request", as_json);
            }
            let trusted = session::trust(cwd) == Some(true);
            if !trusted && (!session::project_files(cwd).is_empty() || session::has_project_skills(cwd)) {
                eprintln!("{UNTRUSTED_HEADLESS}");
            }
            let d = match session::create(Some(cwd), false, &overrides, true) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("Cannot create a session: {e}");
                    return 2;
                }
            };
            let mut probe_cfg = agent::default_config();
            if let Ok(Value::Object(saved)) = util::read_json(&d.join("config.json")) {
                let names_a_key = util::truthy(saved.get("api_key_env"));
                probe_cfg.extend(saved);
                if !names_a_key {
                    probe_cfg.insert("api_key_env".into(), Value::Null);
                }
            }
            if let Some(problem) = session::credentials_problem(&probe_cfg) {
                // before any request: the service would only answer 401
                let _ = std::fs::remove_dir_all(&d);
                let _ = std::fs::remove_dir_all(calltrace::trace_dir(&d));
                return startup_error(&problem, "credentials", as_json);
            }
            let expanded = crate::usercommands::expand(cwd, task.trim(), trusted).filter(|s| !s.is_empty());
            let text = expanded.as_deref().unwrap_or_else(|| task.trim());
            let body = format!("{}{}\n", session::context_block(cwd, 40000, trusted), text);
            if let Err(e) = std::fs::write(d.join("task.md"), body) {
                eprintln!("Cannot write the task: {e}");
                return 2;
            }
            run_headless(&d, as_json, None, &Map::new())
        }
    };
    if !summary.is_empty() {
        // the answer is what stdout is for: `x=$(freehand -p ...)` must not take an error for one
        if rc == 0 {
            println!("{summary}");
        } else {
            eprintln!("{summary}");
        }
    }
    rc
}

/// Run a session without the interface. A new one works on its task.md; with *message* an earlier one gets that as
/// its next message and ends when the model replies. Returns (exit code, the reply to print).
pub fn run_headless(d: &Path, as_json: bool, message: Option<&str>, overrides: &Map<String, Value>) -> (i32, String) {
    let mut agent = match Agent::new(d) {
        Ok(a) => a,
        Err(e) => return (2, format!("cannot open {}: {e}", d.display())),
    };
    let workdir = crate::hooks::workdir(d);
    crate::hooks::attach(&mut agent, &workdir);
    agent.log_to_stderr = false;
    let events: Option<Arc<Mutex<JsonEvents<std::io::Stdout>>>> =
        as_json.then(|| Arc::new(Mutex::new(JsonEvents { out: std::io::stdout() })));
    watch_interrupts(&agent.shared);
    let renderer = Arc::new(Mutex::new(if as_json {
        Renderer::new(Box::new(std::io::sink()), false)
    } else {
        let settings = crate::session::load_settings();
        Renderer::stderr(settings.get("theme").and_then(Value::as_str))
    }));
    match &events {
        Some(ev) => {
            let ev2 = ev.clone();
            agent.observer = Some(Box::new(move |k, v| ev2.lock().unwrap().observe(k, v)));
            ev.lock().unwrap().emit(
                &json!({"type": "session", "schema": JSON_SCHEMA, "id": d.file_name().unwrap().to_string_lossy(),
                "path": d.to_string_lossy(), "version": VERSION, "resumed": message.is_some()}),
            );
        }
        None => {
            let r2 = renderer.clone();
            agent.observer = Some(Box::new(move |k, v| r2.lock().unwrap().observe(k, v)));
        }
    }
    let stopped = |agent: &mut Agent| {
        renderer.lock().unwrap().stop_headless();
        agent.interrupted();
        agent.finish("interrupted", "interrupted by the user");
    };
    let result: Result<(String, String, i32), TurnError> = match message {
        None => agent.run().map(|rc| {
            let status = agent.meta.get("status").and_then(Value::as_str).unwrap_or("").to_string();
            let summary = agent.meta.get("finish_summary").and_then(Value::as_str).unwrap_or("").to_string();
            (status, summary, rc)
        }),
        Some(text) => {
            if let Err(e) = agent.start() {
                return (2, e);
            }
            let error =
                resume_overrides(&mut agent.cfg, overrides).or_else(|| session::credentials_problem(&agent.cfg));
            if let Some(problem) = error {
                if let Some(ev) = &events {
                    ev.lock().unwrap().emit(&json!({"type": "result", "status": "error", "summary": problem,
                        "session": d.to_string_lossy(), "error_code": "credentials"}));
                    return (2, String::new());
                }
                return (2, problem);
            }
            let trusted = agent.cfg.get("project_instructions") != Some(&Value::Bool(false));
            let expanded = crate::usercommands::expand(&workdir, text, trusted).filter(|s| !s.is_empty());
            let message = expanded.as_deref().unwrap_or(text);
            // The message index and cancellation cleanup belong to the same locked turn.
            agent
                .submit_guarded(
                    agent::Prompt { text: message.into(), resume: None, interactive: false },
                    vec![],
                    false,
                    stopped,
                    |a| {
                        record_message(d, a.items.len(), message);
                        Ok(())
                    },
                    |_, _| {},
                )
                .map(|(status, summary)| {
                    let rc = if status == "error" || status == "stopped_usage_limit" { 1 } else { 0 };
                    (status, summary, rc)
                })
        }
    };
    let (status, summary, rc) = match result {
        Ok(r) => r,
        Err(TurnError::Cancelled) => {
            if message.is_none() {
                stopped(&mut agent);
            }
            if events.is_none() {
                return (130, String::new());
            }
            // A script reading the events still gets its result line.
            ("interrupted".into(), "interrupted by the user".into(), 130)
        }
        Err(e) => {
            let busy = matches!(e, TurnError::SessionBusy(_));
            if let Some(ev) = &events {
                ev.lock().unwrap().emit(&json!({"type": "result", "status": "error", "summary": e.to_string(),
                    "session": d.to_string_lossy(), "error_code": if busy { "session_busy" } else { "run_failed" }}));
            }
            return (if busy { 2 } else { 1 }, e.to_string());
        }
    };
    if let Some(ev) = &events {
        let m = &agent.meta;
        let usage: Map<String, Value> = [
            "model_calls",
            "tool_calls",
            "input_tokens",
            "cached_tokens",
            "cache_write_tokens",
            "output_tokens",
            "cost_usd",
        ]
        .iter()
        .map(|k| (k.to_string(), m.get(*k).cloned().unwrap_or(Value::Null)))
        .collect();
        ev.lock()
            .unwrap()
            .emit(&json!({"type": "result", "status": status, "summary": summary, "session": d.to_string_lossy(),
            "model": agent.cfg.get("model"), "usage": usage}));
        return (rc, String::new());
    }
    let line = format!("{} · {status} · session {}", render::status_text(&agent), d.display());
    renderer.lock().unwrap().headless_status(&line);
    (rc, summary)
}

/// Each message that started a turn: where the transcript stood before it (messages.json, as the Python interface
/// keeps it; session lists are ordered by its last time).
pub fn record_message(d: &Path, items: usize, text: &str) {
    let path = d.join("messages.json");
    let mut records = util::read_json(&path).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default();
    records.push(json!({"items": items, "commit": null, "text": text.chars().take(4000).collect::<String>(),
        "time": util::float(util::now())}));
    let _ = util::write_json(&path, &Value::Array(records));
}

// ---- sign-in ------------------------------------------------------------------------------------ //

pub fn plan_line() -> String {
    format!("Using ChatGPT plan · Manage usage: {}", auth::USAGE_URL)
}

/// A key typed without echo, or the first line of a pipe; never an argument, which the shell would record.
fn read_secret(prompt: &str) -> std::io::Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        return Ok(line.trim().to_string());
    }
    crate::platform::without_echo(&stdin, || {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        eprintln!();
        Ok(line.trim().to_string())
    })
}

/// A line typed at a terminal, or *offered* when nothing is typed or nobody is there to type it.
fn read_line(prompt: &str, offered: &str) -> String {
    if !std::io::stdin().is_terminal() {
        return offered.to_string();
    }
    if offered.is_empty() {
        eprint!("{prompt}: ");
    } else {
        eprint!("{prompt} [{offered}]: ");
    }
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let t = line.trim();
    if t.is_empty() {
        offered.to_string()
    } else {
        t.to_string()
    }
}

/// Whether anything can sign a request already. The first credential becomes the default; a later one does not take
/// new sessions over unasked.
fn has_credential(store: &auth::Store) -> bool {
    store.has_login()
        || OAuth::ALL.iter().any(|&p| store.has_oauth(p))
        || copilot::ready()
        || keyed_services().any(|(_, env)| providers::api_key(env).is_some())
        || Method::of(&session::load_settings())
            .is_ok_and(|m| m == Method::Google || Method::external(m.id()).is_some())
}

/// What saving a credential came to.
pub(crate) struct Saved {
    /// what to tell the person
    pub said: Vec<String>,
    /// the connection it signs, for `session::set_default_provider`
    pub settings: Map<String, Value>,
    /// another provider is still the default
    pub other: bool,
}

/// Keep *settings* as a connection of *svc* and, when it is the only credential there is (*first*) or *default* is
/// set, make it the one new sessions use.
fn use_service(
    svc: &session::Service,
    settings: Map<String, Value>,
    first: bool,
    default: bool,
    mut said: Vec<String>,
) -> Result<Saved, String> {
    let now = session::load_settings();
    let current = now.get("provider").and_then(Value::as_str).unwrap_or(RESPONSES);
    let elsewhere = current == svc.provider && session::reaches_another(&now, svc);
    let same = !elsewhere
        && current == svc.provider
        && now.get("auth_source") == settings.get("auth_source")
        && settings.iter().filter(|(k, _)| *k != "model").all(|(k, v)| now.get(k) == Some(v));
    if default || (!same && first) {
        let dropped = session::set_default_provider(svc.provider, &settings)?;
        let note = if dropped.is_empty() {
            ".".to_string()
        } else {
            format!(
                " (removed the previous provider's {} from {}).",
                dropped.join(", "),
                session::settings_path().display()
            )
        };
        said.push(format!("New sessions use {}{note}", svc.label));
        return Ok(Saved { said, settings, other: false });
    }
    // The region, resource or account it was set up with stays with it, for --provider and the model picker.
    if !same && (elsewhere || one_off(svc.name).is_some() || settings.contains_key("auth_source")) {
        session::save_provider(svc.provider, &settings, false)?;
    }
    Ok(Saved { said, settings, other: !same })
}

/// Save an API key under the service's variable in auth.json, and keep the service's connection (`use_service`).
pub(crate) fn save_key(
    svc: &session::Service,
    key: &str,
    default: bool,
    places: &[(String, String)],
    model: Option<&str>,
) -> Result<Saved, String> {
    let name = svc.api_key_env.ok_or("This service has no key variable.")?;
    let settings = session::service_settings(svc.name, places, model)?;
    let store = auth::Store::default();
    let first = !has_credential(&store);
    let said = vec![save_named(&store, name, key)?];
    use_service(svc, settings, first, default, said)
}

fn save_named(store: &auth::Store, name: &str, key: &str) -> Result<String, String> {
    store.set_api_key(name, Some(key)).map_err(|e| e.to_string())?;
    Ok(format!(
        "Saved in {} (only your account can read it). It is used when {name} is not set in the environment.",
        store.path.display()
    ))
}

/// Use a cloud account or a key command for *svc*. It has to work once before anything is saved.
pub(crate) fn save_signed(
    svc: &session::Service,
    (mode, source): (&str, Option<&str>),
    default: bool,
    places: &[(String, String)],
    model: Option<&str>,
) -> Result<Saved, String> {
    let method = Method::external(mode).ok_or("Unknown sign-in.")?;
    if method != Method::Command && svc.sign_in != Some(mode) {
        return Err(match svc.sign_in {
            Some(own) => format!("{} is signed in to with --auth {own}.", svc.label),
            None => format!("{} takes an API key: `freehand login {}`, or --key-command.", svc.label, svc.name),
        });
    }
    let settings = session::signed_settings(svc.name, places, model, mode, source)?;
    let mut cfg = settings.clone();
    cfg.insert("provider".into(), json!(svc.provider));
    method.credential(&cfg, true).map_err(|e| e.to_string())?;
    let said = vec![match method {
        Method::Command => "The command printed a key. It runs again when a session needs one; no key is saved.".into(),
        _ => format!(
            "{} gave a token for {}. No key is saved.",
            method.external_label(&cfg).unwrap_or_default(),
            svc.label
        ),
    }];
    let first = !has_credential(&auth::Store::default());
    use_service(svc, settings, first, default, said)
}

/// On a machine reached over SSH, or in a container, the browser that signs in is on another computer.
pub(crate) fn remote_sign_in(port: u16) -> Option<String> {
    if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return Some(format!(
            "This is a remote machine: the sign-in ends at 127.0.0.1:{port} here. Forward that port from your own \
                computer \
first (ssh -L {port}:127.0.0.1:{port} <this host>), then open the link there."
        ));
    }
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return Some(format!(
            "This is a container: the sign-in ends at 127.0.0.1:{port} inside it, which your browser cannot reach. \
                Sign in \
on your own machine instead, or publish the port."
        ));
    }
    None
}

pub(crate) fn use_google(svc: &session::Service, project: &str, show_file: bool) -> Result<String, String> {
    if let Some(problem) = session::place_problem("project", project) {
        return Err(problem.to_owned());
    }
    let settings = session::service_settings(svc.name, &[("project".into(), project.into())], None)?;
    let dropped = session::set_default_provider(svc.provider, &settings)?;
    let mut message = format!("New sessions use {} in the project {project}", svc.label);
    if !dropped.is_empty() {
        let path = if show_file { format!(" from {}", session::settings_path().display()) } else { String::new() };
        message.push_str(&format!(" (removed the previous provider's {}{path})", dropped.join(", ")));
    }
    Ok(message + ".")
}

fn cmd_login(args: LoginArgs) -> i32 {
    let service = match args.provider.as_deref() {
        Some("openai" | "codex") => "codex",
        Some("anthropic" | "claude") => "claude",
        Some(other) => other,
        None => &args.service,
    };
    let done = |result: Result<String, String>| match result {
        Ok(said) => {
            if !said.is_empty() {
                println!("{said}");
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    };
    if let Some(env) = &args.key_env {
        return done(read_key(env).and_then(|key| {
            let said = save_named(&auth::Store::default(), env, &key)?;
            Ok(format!("{said}\nName it in the settings that use it: \"api_key_env\": \"{env}\"."))
        }));
    }
    if let Some(svc) = session::service(service).filter(|s| s.api_key_env.is_some()) {
        return done(login_service(svc, &args));
    }
    if args.signed_by().is_some() {
        eprintln!("--auth, --profile, --tenant and --key-command are for a service with API keys, like bedrock.");
        return 2;
    }
    if let Some(p) = oauth_service(service) {
        return done(login_oauth(p, args.default, args.no_browser, args.port).map(|()| String::new()));
    }
    match service {
        "cliproxy" => return done(login_proxy(args.default)),
        COPILOT => return login_copilot(args.default, args.no_browser, args.allow_plaintext),
        "chatgpt" => {}
        _ => {
            if let Some(svc) = session::service(service) {
                return login_google(svc, args.project);
            }
            eprintln!(
                "Unknown service '{service}'. Try chatgpt, codex, claude, claude-code, opencode, cliproxy, \
                copilot, {}.",
                session::services().iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
            );
            return 2;
        }
    }
    login_chatgpt(args.new_account, args.port, args.no_browser, args.default)
}

fn read_key(label: &str) -> Result<String, String> {
    let key = read_secret(&format!("{label} API key (not shown): ")).map_err(|e| e.to_string())?;
    if key.is_empty() {
        return Err("No key given; nothing was saved.".into());
    }
    Ok(key)
}

/// A service with an API key, or the cloud account or command that stands in for one.
fn login_service(svc: &session::Service, args: &LoginArgs) -> Result<String, String> {
    // the places the service's address leaves open, from the flags or typed at a terminal
    let mut places = vec![];
    for (place, offered) in session::service_places(svc.name) {
        let given = match place.as_str() {
            "region" => args.region.clone(),
            "resource" => args.resource.clone(),
            _ => None,
        };
        let value = given.unwrap_or_else(|| read_line(&format!("{} {place}", svc.label), &offered)).trim().to_string();
        if let Some(problem) = session::place_problem(&place, &value) {
            return Err(format!(
                "{problem}{}",
                if value.is_empty() { format!(" Pass --{place}.") } else { String::new() }
            ));
        }
        places.push((place, value));
    }
    let model = svc.deployment.then(|| {
        let prompt = format!("{} deployment name", svc.label);
        args.deployment.clone().unwrap_or_else(|| read_line(&prompt, svc.model.unwrap_or(""))).trim().to_string()
    });
    let Saved { mut said, other, .. } = match args.signed_by() {
        Some(signed) => save_signed(svc, signed, args.default, &places, model.as_deref())?,
        None => save_key(svc, &read_key(svc.label)?, args.default, &places, model.as_deref())?,
    };
    if other {
        // OpenAI and Anthropic are named by their API, and a key is all their preset has to say.
        let name = if one_off(svc.name).is_some() { svc.name } else { svc.provider };
        let signed = args.signed_by().is_some();
        // --provider would find the default connection where that is the same API at another address
        let now = session::load_settings();
        let hidden = now.get("provider") == Some(&json!(svc.provider)) && session::reaches_another(&now, svc);
        let default = format!("make it the default: `freehand login {} --default`", svc.name);
        said.push(if one_off(svc.name).is_none() && (signed || hidden) {
            let options = if signed { " with the same options" } else { "" };
            format!("Pick it with /model in a session, or {default}{options}.")
        } else {
            format!("Use it with `freehand --provider {name}`, or {default}.")
        });
    }
    Ok(said.join("\n"))
}

fn login_google(svc: &session::Service, project: Option<String>) -> i32 {
    let offered = session::service_places(svc.name).into_iter().next().map(|p| p.1).unwrap_or_default();
    let value = project.unwrap_or_else(|| read_line(&format!("{} project", svc.label), &offered));
    let value = value.trim();
    match use_google(svc, value, true) {
        Ok(msg) => println!("{msg}"),
        Err(e) => {
            eprintln!("{e}{}", if value.is_empty() { " Pass --project." } else { "" });
            return 1;
        }
    }
    if let Some(problem) = auth::google_problem() {
        eprintln!("{problem}");
    }
    0
}

fn login_chatgpt(new_account: bool, port: u16, no_browser: bool, default: bool) -> i32 {
    let store = auth::Store::default();
    let hint = remote_sign_in(port);
    if let Some(h) = &hint {
        eprintln!("{h}");
    }
    let quiet = no_browser || hint.is_some();
    let open = move |url: &str| {
        if quiet {
            eprintln!("Open this link to sign in:\n{url}");
        } else {
            eprintln!("Opening your browser to sign in. If it does not open, use this link:\n{url}");
            auth::open_browser(url);
        }
    };
    let notify = |m: &str| eprintln!("{m}");
    let (acct, first) = match auth::login(&store, new_account, port, &open, &notify, Duration::from_secs(600)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Sign-in failed: {e:?}");
            return 1;
        }
    };
    let who =
        acct.get("email").and_then(Value::as_str).or_else(|| acct.get("subject").and_then(Value::as_str)).unwrap_or("");
    println!("Signed in with ChatGPT as {who}.");
    if !util::truthy(acct.get("plan_usage")) {
        println!(
            "Plan usage was not granted, so Freehand cannot use your ChatGPT plan with this sign-in. Run `freehand \
login` again and allow it, or use your own API key (`freehand login openai`)."
        );
        return 1;
    }
    if first {
        println!(
            "\nYou're using your ChatGPT plan\nFreehand's requests count toward your ChatGPT plan usage. You can cap \
Freehand's weekly share or check your usage at {}\n",
            auth::USAGE_URL
        );
    }
    println!("{}", plan_line());
    if default {
        if let Err(e) = session::set_default_provider(RESPONSES, &Map::new()) {
            eprintln!("{e}");
            return 1;
        }
    }
    0
}

fn oauth_service(service: &str) -> Option<OAuth> {
    match service {
        "anthropic-oauth" => Some(OAuth::Claude),
        "openai-oauth" => Some(OAuth::Codex),
        _ => OAuth::from_id(service),
    }
}

fn login_oauth(p: OAuth, default: bool, no_browser: bool, port: u16) -> Result<(), String> {
    let store = auth::Store::default();
    let settings = session::load_settings();
    let first = !["provider", "gateway", "api_base", "active_connection"].iter().any(|k| settings.contains_key(*k))
        && !has_credential(&store);
    let manual = no_browser || remote_sign_in(port).is_some();
    if p == OAuth::ClaudeCode {
        if !manual {
            eprintln!("Checking Claude Code. If a browser opens, finish signing in there.");
        }
        auth::claude_code::login(!manual, &|| false).map_err(|e| e.to_string())?;
    } else if p == OAuth::OpenCode {
        let login = p.begin(port, true).map_err(|e| e.to_string())?;
        eprintln!("Open this link to sign in with {} and approve it in your browser:\n{}", p.label(), login.url);
        if !manual {
            auth::open_browser(&login.url);
        }
        login.finish(&store, None, &|| false).map_err(|e| e.to_string())?;
    } else {
        let login = p.begin(port, manual).map_err(|e| e.to_string())?;
        let input = if manual {
            eprintln!("Open this link to sign in with {}:\n{}", p.label(), login.url);
            let prompt = if p == OAuth::Codex {
                "Paste the full localhost URL from the address bar, even if the page cannot load: "
            } else {
                "Paste the Claude authorization code or callback URL: "
            };
            Some(read_secret(prompt).map_err(|e| e.to_string())?)
        } else {
            eprintln!(
                "Finish signing in with {} in the browser. If it does not open, visit:\n{}",
                p.label(),
                login.url
            );
            auth::open_browser(&login.url);
            None
        };
        login.finish(&store, input.as_deref(), &|| false).map_err(|e| e.to_string())?;
    }
    println!("Signed in with {}.", p.label());
    if first || default {
        session::default_oauth(p)?;
        println!("New sessions use {}.", p.label());
    } else {
        if p == OAuth::OpenCode {
            session::save_oauth_profile(p, false)?;
        }
        println!("Use `freehand --provider {}` for a new session, or sign in with --default.", p.id());
    }
    Ok(())
}

fn login_copilot(default: bool, no_browser: bool, allow_plaintext: bool) -> i32 {
    if !allow_plaintext {
        println!("{}", copilot::storage_notice());
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "Copilot sign-in needs your agreement to that: pass --allow-plaintext, or use a supported \
                environment token; see docs/copilot.md."
            );
            return 1;
        }
        print!("Keep the sign-in in that file? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "yes" | "y") {
            println!("Nothing was saved.");
            return 1;
        }
    }
    println!("Starting the official Copilot runtime (first use may download it).");
    let _ = std::io::stdout().flush();
    let shared = Arc::new(Shared::default());
    watch_interrupts(&shared);
    let who = match copilot::login(&shared.cancel, |url, code| {
        println!("Open {url} and enter code {code}.");
        let _ = std::io::stdout().flush();
        if !no_browser {
            auth::open_browser(url);
        }
    }) {
        Ok(name) => name,
        Err(e) => {
            eprintln!("Copilot sign-in failed: {e}");
            return 1;
        }
    };
    println!("Signed in with GitHub Copilot as {who}.");
    println!("Requests use your Copilot subscription and are subject to its usage limits and billing.");
    if default {
        if let Err(e) = session::set_default_provider(COPILOT, &Map::new()) {
            eprintln!("{e}");
            return 1;
        }
    } else {
        println!("Use `freehand --provider copilot`, or sign in with --default for new sessions.");
    }
    0
}

fn cmd_logout(service: &str, key_env: Option<String>) -> i32 {
    if let Some(p) = oauth_service(service).filter(|_| key_env.is_none()) {
        return match auth::Store::default().remove_oauth(p) {
            Ok(()) if p == OAuth::ClaudeCode => {
                println!("Disconnected Claude Code. Its own sign-in was not changed.");
                0
            }
            Ok(()) => {
                println!("Removed {} locally. Revoke access in your provider's account settings.", p.label());
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }
    if key_env.is_none() && service == COPILOT {
        let still_signed = match copilot::logout() {
            Ok(still_signed) => still_signed,
            Err(e) => {
                eprintln!("Copilot sign-out failed: {e}");
                return 1;
            }
        };
        println!("Removed the active Copilot-managed sign-in. Credentials are managed by the official SDK runtime.");
        if still_signed {
            println!("Another credential source remains active; check COPILOT_GITHUB_TOKEN, GH_TOKEN and gh auth.");
        }
        println!("To revoke authorization, use GitHub Settings > Applications > Authorized OAuth Apps.");
        return 0;
    }
    let store = auth::Store::default();
    let target = match &key_env {
        Some(env) => Some((env.clone(), env.clone())),
        None => {
            keyed_services().find(|(s, _)| s.name == service).map(|(s, env)| (s.label.to_string(), env.to_string()))
        }
    };
    if let Some((label, name)) = target {
        match store.set_api_key(&name, None) {
            Ok(true) => println!("Removed the saved {label} API key."),
            Ok(false) => println!("No {label} API key is saved."),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        return 0;
    }
    if service != "chatgpt" {
        eprintln!("Unknown service '{service}'.");
        return 2;
    }
    if !store.active().map(|a| util::truthy(a.get("refresh_token"))).unwrap_or(false) {
        println!("Not signed in.");
        return 0;
    }
    if auth::logout(&store) {
        println!("Signed out; the refresh token was revoked.");
    } else {
        println!(
            "Signed out locally, but revocation could not be confirmed. To be sure, disconnect Freehand in ChatGPT \
Settings > Security and login > Sign in with ChatGPT."
        );
    }
    0
}

/// Every credential Freehand could use, without showing any of them.
fn cmd_status() -> i32 {
    let store = auth::Store::default();
    let acct = store.active();
    let signed_in = acct.as_ref().map(|a| util::truthy(a.get("refresh_token"))).unwrap_or(false);
    if let (true, Some(a)) = (signed_in, &acct) {
        let who =
            a.get("email").and_then(Value::as_str).or_else(|| a.get("subject").and_then(Value::as_str)).unwrap_or("");
        println!("Signed in with ChatGPT as {who}");
        if util::truthy(a.get("plan_usage")) {
            println!("{}", plan_line());
        } else {
            println!("Plan usage is not enabled for this sign-in; run `freehand login` again and allow it.");
        }
        let left = a.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0) - util::now();
        let state =
            if left > 0.0 { format!("valid for {} min", (left / 60.0).floor() as i64) } else { "expired".into() };
        println!("Access token: {state} (refreshed automatically)");
    } else {
        println!("Not signed in with ChatGPT (`freehand login`).");
    }
    let mut oauth_ready = false;
    for p in OAuth::ALL {
        if p == OAuth::ClaudeCode && store.has_oauth(p) {
            match auth::claude_code::connected() {
                Ok(_) => {
                    println!("Claude Code OAuth: linked (sign-in managed by Claude Code).");
                    oauth_ready = true;
                }
                Err(e) => println!("Claude Code OAuth: {e}"),
            }
        } else if store.has_oauth(p) {
            println!("{}: signed in (refreshed automatically).", p.label());
            oauth_ready = true;
        }
    }
    let saved = store.api_keys();
    let mut names: Vec<String> =
        keyed_services().map(|(_, env)| env.to_string()).chain(saved.keys().cloned()).collect();
    names.sort();
    names.dedup();
    let found: Vec<(String, &str)> = names
        .into_iter()
        .filter_map(|n| {
            if std::env::var(&n).map(|v| !v.is_empty()).unwrap_or(false) {
                Some((n, "environment"))
            } else if saved.contains_key(&n) {
                Some((n, "saved"))
            } else {
                None
            }
        })
        .collect();
    for (name, wher) in &found {
        println!("API key {name}: {wher}");
    }
    let settings = session::load_settings();
    let mut proxy_ready = false;
    if cliproxy::active(&settings) {
        match cliproxy::credential() {
            Ok((_, source)) => {
                proxy_ready = true;
                println!("CLIProxy: {} ({source})", cliproxy::base());
            }
            Err(e) => println!("{e}"),
        }
    }
    if found.is_empty() && !proxy_ready {
        println!("No API keys (`freehand login openai`, `freehand login anthropic`, or the environment).");
    }
    let copilot_ready = copilot::ready();
    if copilot_ready {
        println!("GitHub Copilot: configured (official runtime verifies credentials when used).");
    }
    println!(
        "Provider of new sessions: {}{}",
        settings.get("provider").and_then(Value::as_str).unwrap_or(RESPONSES),
        if session::gateway().is_some() { " (through the gateway in config.json)" } else { "" }
    );
    if let Ok(Some(p)) = OAuth::selected(&settings) {
        println!("Authentication: {}", p.label());
    }
    let mut external_ready = false;
    if let Ok(method) = Method::of(&settings) {
        if let Some(label) = method.external_label(&settings) {
            let problem = method.external_problem(&settings);
            external_ready = problem.is_none();
            println!("Authentication: {label}{}", problem.map(|p| format!(". {p}")).unwrap_or_default());
        }
    }
    println!("Credentials: {}", store.path.display());
    if signed_in || oauth_ready || !found.is_empty() || copilot_ready || proxy_ready || external_ready {
        0
    } else {
        1
    }
}

/// Explicit metadata refresh for provider checks. Plain discovery keeps the list in memory.
pub fn fetch_models(name: &str, token: &str, base: &str) -> Result<Vec<(String, String, Option<i64>)>, String> {
    if name == COPILOT {
        return copilot::models().map_err(|e| crate::models::discovery_error(&e));
    }
    crate::models::query(name, token, base, true).map_err(|e| e.message)
}

fn cmd_sync(url: Option<&str>) -> i32 {
    match session::sync_catalog(url) {
        Ok(0) => println!("Catalog sync is disabled (`model_catalog_url` is empty/null) or returned no entries."),
        Ok(n) => println!("Synced {n} model entries into {}.", auth::home().join("models.json").display()),
        Err(e) => {
            eprintln!("Could not sync model catalog: {e}");
            return 1;
        }
    }
    0
}

pub(crate) fn login_proxy(default: bool) -> Result<String, String> {
    let mut preset = crate::models::proxy_preset();
    let names = crate::models::discover(&preset).map_err(|e| e.message)?;
    let summary = format!("CLIProxy at {}: {} chat models.", cliproxy::base(), names.len());
    if !default {
        return Ok(format!("{summary} Use --cliproxy or run `freehand login cliproxy --default`."));
    }
    preset.insert("model".into(), json!(names[0]));
    session::set_default_provider(RESPONSES, &preset)?;
    Ok(format!("{summary} New sessions use CLIProxy."))
}

fn list_proxy() -> i32 {
    match crate::models::list(&crate::models::proxy_preset()) {
        Ok(names) => {
            for name in names {
                println!("{name}");
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// The models of the provider new sessions use (or --provider), with whatever credential a session would.
fn cmd_models(provider: Option<String>) -> i32 {
    let settings = session::load_settings();
    if provider.is_none() && cliproxy::active(&settings) {
        return list_proxy();
    }
    if let Some(problem) = provider.as_deref().and_then(|p| service_problem(p, &settings)) {
        eprintln!("{problem}");
        return 1;
    }
    let overrides = Map::from_iter(provider.map(|p| ("provider".to_string(), json!(p))));
    let cfg = session::new_config(&std::env::current_dir().unwrap_or_default(), false, &overrides);
    if cfg.get("api_base").and_then(Value::as_str).is_none_or(str::is_empty) {
        eprintln!("This provider has no address of its own: set \"api_base\" in config.json.");
        return 1;
    }
    if !util::truthy(cfg.get("gateway")) {
        if let Some(problem) = session::credentials_problem(&cfg) {
            eprintln!("{problem}");
            return 1;
        }
    }
    print_models(crate::models::rows(&cfg, false))
}

/// Why `--provider <service>` cannot start: a place in its address was never filled in, or it has no key. A Chat
/// Completions address of the person's own may need no key, but a service in the catalog does.
fn service_problem(name: &str, settings: &Map<String, Value>) -> Option<String> {
    let svc = one_off(name)?;
    let mut cfg = match session::one_off_settings(svc, settings) {
        Ok(cfg) => cfg,
        Err(e) => return Some(e),
    };
    cfg.insert("provider".into(), json!(svc.provider));
    if let Some(problem) = session::credentials_problem(&cfg) {
        return Some(problem);
    }
    let env = providers::key_env(&cfg, svc.provider).unwrap_or_default();
    let keyless = matches!(Method::of(&cfg), Ok(Method::Key { .. })) && providers::api_key(&env).is_none();
    keyless.then(|| format!("No {} key. Run `freehand login {}` or set {env}.", svc.label, svc.name))
}

fn print_models(result: Result<crate::models::Catalog, crate::models::DiscoveryError>) -> i32 {
    match result {
        Ok(models) => {
            for (slug, n, _) in models {
                if n == slug {
                    println!("{slug}");
                } else {
                    println!("{slug}  ({n})");
                }
            }
            0
        }
        Err(e) => {
            eprintln!("{}", e.message);
            1
        }
    }
}

/// The window. With `--resume ID` or `-c` it opens on that session, as `-p` would go on in it; an unknown ID stops
/// here, before a window opens.
fn cmd_app(resume: Option<&str>, cont: bool, full: bool) -> i32 {
    let cwd = std::env::current_dir().ok();
    let session = match resume {
        Some(id) if !id.is_empty() => match session::find(id) {
            Some(found) => Some(found),
            None => {
                eprintln!("No single session matches '{id}' (see `freehand sessions --all`).");
                return 2;
            }
        },
        _ if cont || resume.is_some() => {
            let here = cwd.as_deref().and_then(|c| session::for_cwd(c, false).first().map(|s| s.path.clone()));
            if here.is_none() {
                eprintln!("No earlier session in this directory; starting a new one.");
            }
            here
        }
        _ => None,
    };
    if full {
        return match workbench::launch(session.as_deref()).and_then(|mut child| child.wait().map_err(|e| e.to_string()))
        {
            Ok(status) if status.success() => 0,
            Ok(_) => {
                eprintln!("The desktop workbench exited with an error.");
                1
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        };
    }
    #[cfg(feature = "gui")]
    {
        crate::gui::run(cwd, session)
    }
    #[cfg(not(feature = "gui"))]
    {
        let _ = session;
        eprintln!("This freehand was built without the window; build it with the \"gui\" feature (the default).");
        2
    }
}

// ---- sessions ----------------------------------------------------------------------------------- //

fn cmd_sessions(
    action: &str,
    id: Option<String>,
    all: bool,
    limit: usize,
    output: Option<PathBuf>,
    html: bool,
    yes: bool,
) -> i32 {
    if action == "rm" || action == "export" {
        let Some(d) = id.as_deref().and_then(session::find) else {
            eprintln!("No single session matches '{}' (see `freehand sessions`).", id.unwrap_or_default());
            return 1;
        };
        if action == "export" {
            let html = html
                || output
                    .as_ref()
                    .and_then(|o| o.extension())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"));
            let text = if html { crate::export::export_html(&d) } else { session::export_markdown(&d, 60) };
            match output {
                Some(o) => {
                    if let Err(e) = std::fs::write(&o, text) {
                        eprintln!("{e}");
                        return 1;
                    }
                    println!("Exported to {}", o.display());
                }
                None => println!("{text}"),
            }
            return 0;
        }
        if !yes {
            let title =
                session::info(&d).map(|i| i.title).filter(|t| !t.is_empty()).unwrap_or_else(|| "untitled".into());
            print!("Delete session {} ({title})? [y/N] ", d.file_name().unwrap().to_string_lossy());
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().lock().read_line(&mut answer);
            if answer.is_empty() {
                eprintln!("\nNo answer; nothing was deleted (use -y).");
                return 1;
            }
            if answer.trim().to_lowercase() != "y" {
                return 1;
            }
        }
        // Never from under a turn that is running, here or in another window.
        match util::FileLock::try_exclusive(&d.join(".state/session.lock")) {
            Ok(Some(_lock)) => {
                if let Err(e) = std::fs::remove_dir_all(&d) {
                    eprintln!("{e}");
                    return 1;
                }
            }
            Ok(None) => {
                eprintln!("The model is working on this session in another Freehand window or terminal.");
                return 1;
            }
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
        let _ = std::fs::remove_dir_all(calltrace::trace_dir(&d));
        println!("Deleted {}", d.file_name().unwrap().to_string_lossy());
        return 0;
    }
    let rows: Vec<session::Info> = if all {
        session::all_sessions()
    } else if let Ok(cwd) = std::env::current_dir() {
        session::for_cwd(&cwd, false)
    } else {
        vec![]
    };
    for r in rows.iter().take(limit) {
        let i = |k: &str| r.meta.get(k).and_then(Value::as_i64).unwrap_or(0);
        let when = chrono::DateTime::from_timestamp(r.updated as i64, 0)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let wher = if all { format!("  {}", r.cwd().unwrap_or_default()) } else { String::new() };
        let title = if r.title.is_empty() { "(untitled)".to_string() } else { r.title.chars().take(60).collect() };
        println!(
            "{}  {when}  {:>4} calls  {:>6.2}M in  {title}{wher}",
            r.id(),
            i("model_calls"),
            i("input_tokens") as f64 / 1e6
        );
    }
    if rows.is_empty() {
        println!("{}", if all { "No sessions yet." } else { "No sessions here yet." });
    }
    0
}

/// What every model call of a session was sent and got back, from its trace.
fn cmd_trace(id: Option<String>, request: Option<i64>, verify: bool, output: Option<PathBuf>) -> i32 {
    let d = match &id {
        Some(id) => session::find(id),
        None => std::env::current_dir().ok().and_then(|c| session::for_cwd(&c, false).first().map(|s| s.path.clone())),
    };
    let Some(d) = d else {
        match id {
            Some(id) => eprintln!("No single session matches '{id}' (see `freehand sessions`)."),
            None => eprintln!("No session here yet (pass a session ID)."),
        }
        return 1;
    };
    let dir = calltrace::trace_dir(&d);
    let r = calltrace::Reader::new(&dir);
    let name = d.file_name().unwrap().to_string_lossy().into_owned();
    if r.requests.is_empty() {
        eprintln!("{name} has no call trace: sessions record one from this version of Freehand on.");
        return 1;
    }
    if let Some(n) = request {
        let Some(body) = r.body(n) else {
            if r.requests.contains_key(&n) {
                eprintln!("Request {n} cannot be rebuilt because its trace is incomplete.");
            } else {
                eprintln!("No request {n}; this session has 1 to {}.", r.requests.keys().max().unwrap());
            }
            return 1;
        };
        let text = crate::pyjson::to_string(&body, crate::pyjson::FILE) + "\n";
        match output {
            Some(o) => {
                if let Err(e) = std::fs::write(&o, text) {
                    eprintln!("{e}");
                    return 1;
                }
                println!(
                    "Request {n} written to {}{}",
                    o.display(),
                    if r.check(n) { "" } else { " (it does NOT match the recorded hash)" }
                );
            }
            None => print!("{text}"),
        }
        return 0;
    }
    if verify {
        let bad: Vec<String> = r.mismatches().iter().map(i64::to_string).collect();
        let tail = if bad.is_empty() { String::new() } else { format!("; these do not: {}", bad.join(", ")) };
        println!("{} of {} requests rebuild exactly as sent{tail}", r.requests.len() - bad.len(), r.requests.len());
        return if bad.is_empty() { 0 } else { 1 };
    }
    let mut edits: std::collections::BTreeMap<i64, Vec<&Value>> = std::collections::BTreeMap::new();
    for ev in &r.edits {
        edits.entry(ev.get("turn").and_then(Value::as_i64).unwrap_or(0)).or_default().push(ev);
    }
    let size: u64 = std::fs::read_dir(&dir)
        .map(|rd| rd.filter_map(Result::ok).filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0);
    let failed = r.responses.values().flatten().filter(|x| !util::truthy(x.get("ok"))).count();
    let n_edits: usize = edits.values().map(Vec::len).sum();
    println!(
        "{name} · {} requests ({failed} failed) · {n_edits} context edits · trace {:.1} MB",
        r.requests.len(),
        size as f64 / 1e6
    );
    println!("{:>4}  {:>4}  {:>5}  {:>4}  outcome", "#", "turn", "items", "new");
    let len = |v: Option<&Value>| v.and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    for (n, rec) in &r.requests {
        let turn = rec.get("turn").and_then(Value::as_i64).unwrap_or(0);
        for ev in edits.remove(&(turn - 1)).unwrap_or_default() {
            println!(
                "      edit ({}): {} items removed, {} written, {} in the transcript after it",
                ev.get("when").and_then(Value::as_str).unwrap_or(""),
                len(ev.get("removed")),
                len(ev.get("added")),
                len(ev.get("after"))
            );
        }
        let empty = json!({});
        let o = r.responses.get(n).and_then(|v| v.last()).unwrap_or(&empty);
        let u = o.get("usage").cloned().unwrap_or(json!({}));
        let what = if util::truthy(o.get("ok")) {
            format!(
                "ok · {} in, {} out",
                agent::thousands(u.get("input_tokens").and_then(Value::as_i64).unwrap_or(0)),
                agent::thousands(u.get("output_tokens").and_then(Value::as_i64).unwrap_or(0))
            )
        } else if o.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
            let why =
                o.get("status").filter(|s| util::truthy(Some(s))).or_else(|| o.get("error_type")).map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                });
            format!("failed: {}", why.unwrap_or_else(|| "no answer".into()))
        } else {
            "no outcome (cut short)".into()
        };
        println!(
            "{n:>4}  {turn:>4}  {:>5}  {:>4}  {what}",
            rec.get("items").and_then(Value::as_i64).unwrap_or(0),
            len(rec.get("add"))
        );
    }
    println!("freehand trace ID --request N prints a request exactly as sent; --verify checks them all.");
    0
}

/// The skills a session started here would be told about, and where they are looked for.
fn cmd_skills() -> i32 {
    let cwd = std::env::current_dir().unwrap_or_default();
    let trusted = session::trust(&cwd) == Some(true);
    let found = session::skills(&cwd, trusted);
    for s in &found {
        println!("{}  {}\n    {}", s.name, s.description.chars().take(100).collect::<String>(), s.path.display());
    }
    if found.is_empty() {
        println!("No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:");
        for (d, _) in session::skill_dirs(&cwd, trusted) {
            println!("  {}", d.display());
        }
    }
    if !trusted {
        println!("This folder is not trusted, so its own skills are left out.");
    }
    0
}

#[cfg(test)]
mod tests {

    #[test]
    fn the_program_in_an_app_bundle_opens_the_window_when_given_nothing() {
        let bundled = Path::new("/Applications/FreehandR.app/Contents/MacOS/freehand");
        assert!(opened_as_app(Some(bundled), &[]));
        // older macOS adds a process serial number when Finder opens an app
        assert!(opened_as_app(Some(bundled), &["-psn_0_12345".to_string()]));
        assert!(!opened_as_app(Some(bundled), &["-p".to_string(), "hi".to_string()]));
        assert!(!opened_as_app(Some(Path::new("/usr/local/bin/freehand")), &[]));
        assert!(!opened_as_app(Some(Path::new("/x/NotAnApp/Contents/MacOS/freehand")), &[]));
        assert!(!opened_as_app(None, &[]));
    }

    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn first_word_is_the_first_message() {
        assert_eq!(first_message(&v(&["fix the test"])), (vec![], Some("fix the test".into())));
        assert_eq!(first_message(&v(&["--model", "x", "hi"])), (v(&["--model", "x"]), Some("hi".into())));
        assert_eq!(first_message(&v(&["--resume", "abc", "hi"])), (v(&["--resume", "abc"]), Some("hi".into())));
        assert_eq!(first_message(&v(&["sessions", "list"])), (v(&["sessions", "list"]), None));
        assert_eq!(first_message(&v(&["-p", "task"])), (v(&["-p", "task"]), None));
    }

    #[test]
    fn arguments_parse() {
        let a = Cli::try_parse_from(v(&["freehand", "-p", "-", "--json", "--effort", "low"])).unwrap();
        assert_eq!(a.task.as_deref(), Some("-"));
        assert!(a.json);
        let a = Cli::try_parse_from(v(&["freehand", "--resume"])).unwrap();
        assert_eq!(a.resume.as_deref(), Some(""));
        let a = Cli::try_parse_from(v(&["freehand", "sessions", "export", "2026", "-o", "x.md"])).unwrap();
        assert!(matches!(a.command, Some(Cmd::Sessions { ref action, .. }) if action == "export"));
        assert!(Cli::try_parse_from(v(&["freehand", "--effort", "huge"])).is_err());
    }
}
