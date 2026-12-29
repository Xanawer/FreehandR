use super::{describe, oauth, proxy, result_text, servers, valid_name, Cancel, Client, Object, Result, TIMEOUT};
use crate::util::s;
use crate::{pyjson, render, session, util};
use clap::Subcommand;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

#[derive(Debug, Subcommand)]
pub enum Action {
    /// List servers configured in config.json.
    List,
    /// Add a server. Use --url URL or put the command and its arguments after --.
    Add {
        server: String,
        #[arg(long)]
        url: Option<String>,
        #[arg(long, value_name = "NAME=VALUE")]
        header: Vec<String>,
        #[arg(long, value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// Reuse a stdio server across calls. It exits after 5 minutes idle.
        #[arg(long)]
        persistent: bool,
        #[arg(last = true, value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Remove a server.
    Remove { server: String },
    /// Sign in to a server that asks for OAuth. The token is kept and renews itself.
    Login {
        server: String,
        /// Print the sign-in link instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Local port for the browser to come back to (0: any).
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// Seconds to wait for the sign-in.
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// Forget a server's sign-in.
    Logout { server: String },
    /// Show the server's tools or the input schema of one tool.
    Tools {
        server: String,
        tool: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long,default_value_t=TIMEOUT)]
        timeout: f64,
    },
    /// Call a tool with JSON arguments. A dash reads the arguments from stdin.
    Call {
        server: String,
        tool: String,
        #[arg(default_value = "{}")]
        arguments: String,
        #[arg(long,default_value_t=TIMEOUT)]
        timeout: f64,
    },
    #[command(name = "_daemon", hide = true)]
    Daemon { server: String },
}

fn pairs(values: Vec<String>) -> Result<Object> {
    let mut pairs = Object::new();
    for v in values {
        let (k, value) = v.split_once('=').filter(|(k, _)| !k.is_empty()).ok_or("Expected NAME=VALUE.")?;
        pairs.insert(k.into(), json!(value));
    }
    Ok(pairs)
}

fn change(server: &str, spec: Option<Value>) -> Result<()> {
    let _lock = session::settings_lock().map_err(|e| e.to_string())?;
    let mut data = session::read_settings()?;
    let mut current = data.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(v) = spec {
        current.insert(server.into(), v);
    } else if current.shift_remove(server).is_none() {
        return Err(format!("No MCP server is called '{server}'."));
    }
    data.insert("mcp_servers".into(), Value::Object(current));
    session::sync_connection(&mut data);
    session::write_settings(&data).map_err(|e| e.to_string())
}

fn add(
    server: String,
    url: Option<String>,
    env: Vec<String>,
    header: Vec<String>,
    persistent: bool,
    argv: Vec<String>,
) -> Result<i32> {
    if !valid_name(&server) {
        return Err("A server's name is letters, digits, `_`, `.` and `-`.".into());
    }
    let env = pairs(env)?;
    let headers = pairs(header)?;
    let mut spec = match (url.filter(|s| !s.is_empty()), argv.split_first()) {
        (Some(url), None) => json!({"url":url}),
        (None, Some((cmd, opts))) => json!({"command":cmd,"args":opts}),
        _ => return Err("Give either --url URL or, after `--`, the command that starts the server.".into()),
    };
    if spec.get("url").is_some() {
        if !headers.is_empty() {
            spec["headers"] = Value::Object(headers);
        }
    } else {
        if !env.is_empty() {
            spec["env"] = Value::Object(env);
        }
        if persistent {
            spec["persistent"] = json!(true);
        }
    }
    let label = render::clean(&describe(&spec));
    change(&server, Some(spec))?;
    println!("Added {server}: {label}");
    println!("New sessions are told about it; `freehand mcp tools {server}` checks that it answers.");
    Ok(0)
}

fn show_tools(server: &str, tools: &[Value], name: Option<&str>, json: bool) -> Result<i32> {
    if json {
        println!("{}", pyjson::to_string(&json!(tools), pyjson::FILE));
    } else if let Some(name) = name {
        let Some(item) = tools.iter().find(|v| v["name"] == name) else {
            let list = tools.iter().map(|v| s(v, "name")).collect::<Vec<_>>().join(", ");
            return Err(format!("has no tool '{name}'; it has: {list}."));
        };
        let schema = item.get("inputSchema").filter(|v| v.is_object()).cloned().unwrap_or(json!({}));
        println!(
            "{}\n{}\n\nInput schema:\n{}",
            render::clean(name),
            render::clean(s(item, "description").trim()),
            pyjson::to_string(&schema, pyjson::FILE)
        );
    } else if tools.is_empty() {
        println!("{server} offers no tools.");
    } else {
        for tool in tools {
            let desc = s(tool, "description").trim().lines().next().unwrap_or("");
            println!("{}  {}", render::clean(s(tool, "name")), render::clean(&util::clip(desc, 160)));
        }
    }
    Ok(0)
}

fn execute(action: Action) -> std::result::Result<i32, (i32, String)> {
    let mut known = servers(&session::read_settings().map_err(|e| (2, e))?);
    if matches!(action, Action::List | Action::Tools { .. } | Action::Call { .. }) {
        if let Some(dir) = std::env::var_os("FREEHAND_SESSION").filter(|v| !v.is_empty()) {
            super::bound_servers(&mut known, std::path::Path::new(&dir)).map_err(|e| (1, e))?;
        }
    }
    let (name, t) = match &action {
        Action::Tools { server, timeout, .. } | Action::Call { server, timeout, .. } => (server.clone(), *timeout),
        Action::Daemon { server } | Action::Login { server, .. } => (server.clone(), TIMEOUT),
        Action::Logout { server } => {
            let had = oauth::forget(server).map_err(|e| (1, e))?;
            println!(
                "{}",
                if had { format!("Signed out of {server}.") } else { format!("Not signed in to {server}.") }
            );
            return Ok(0);
        }
        Action::List => {
            for (name, v) in &known {
                let signed = oauth::entry(name, s(v, "url")).is_some();
                let tag = match (v["persistent"] == true, signed) {
                    (true, _) => " (persistent)",
                    (_, true) => " (signed in)",
                    _ => "",
                };
                println!("{}  {}{tag}", render::clean(name), render::clean(&describe(v)));
            }
            if known.is_empty() {
                println!(
                    "No MCP servers. Add one with `freehand mcp add NAME -- COMMAND [ARGS...]` or \
                `freehand mcp add NAME --url URL`."
                );
            }
            return Ok(0);
        }
        Action::Remove { server } => {
            change(server, None).map_err(|e| (1, e))?;
            oauth::forget(server).map_err(|e| (1, e))?;
            println!("Removed {server}.");
            return Ok(0);
        }
        Action::Add { .. } => {
            let Action::Add { server, url, header, env, persistent, argv } = action else { unreachable!() };
            return add(server, url, env, header, persistent, argv).map_err(|e| (2, e));
        }
    };
    let Some(spec) = known.get(&name) else {
        let rest = if known.is_empty() {
            "none is set up (`freehand mcp add`)".to_string()
        } else {
            format!("there are: {}", known.keys().cloned().collect::<Vec<_>>().join(", "))
        };
        return Err((2, format!("No MCP server is called '{name}'; {rest}.")));
    };
    let fail = |reason: String| (1, format!("{name}: {reason}"));
    match action {
        Action::Login { no_browser, port, timeout, .. } => {
            if !util::truthy(spec.get("url")) || spec.get("_acp_socket").is_some() {
                return Err((2, format!("{name} is not reached over HTTP, so there is nothing to sign in to.")));
            }
            let own = |h: &Object| h.keys().any(|k| k.eq_ignore_ascii_case("authorization"));
            if spec["headers"].as_object().is_some_and(own) {
                let why = "has an Authorization header in config.json, which is used instead of a sign-in.";
                return Err((2, format!("{name} {why}")));
            }
            let say = |text: &str| println!("{}", render::clean(text));
            let timeout = Duration::from_secs(timeout);
            let opts = oauth::Options { browser: !no_browser, port, timeout, say: &say };
            let renews = oauth::login(&name, spec, &opts).map_err(fail)?;
            let left = if renews { "it is renewed by itself" } else { "sign in again when it stops working" };
            println!("Signed in to {name}; {left}.\n`freehand mcp tools {name}` checks that it answers.");
            Ok(0)
        }
        Action::Daemon { .. } => proxy::serve(&name, spec, Duration::from_secs(300)).map(|_| 0).map_err(fail),
        Action::Tools { tool, json, .. } => {
            let mut client = Client::open(&name, spec, t, Cancel::default()).map_err(fail)?;
            let list = client.tools().map_err(fail)?;
            show_tools(&name, &list, tool.as_deref(), json).map_err(|e| (1, format!("{name} {e}")))
        }
        Action::Call { tool, mut arguments, .. } => {
            if arguments == "-" {
                arguments.clear();
                std::io::stdin().read_to_string(&mut arguments).map_err(|e| (2, e.to_string()))?;
            }
            if arguments.is_empty() {
                arguments = "{}".into();
            }
            let params: Value = serde_json::from_str(&arguments)
                .map_err(|e| (2, format!("The arguments are not valid JSON ({e}).")))?;
            if !params.is_object() {
                return Err((2, "The arguments must be a JSON object, e.g. '{\"path\": \"README.md\"}'.".into()));
            }
            let mut client = Client::open(&name, spec, t, Cancel::default()).map_err(fail)?;
            let response = client.call(&tool, params).map_err(fail)?;
            println!("{}", render::clean(&result_text(&response, None)));
            Ok(i32::from(response["isError"] == true))
        }
        _ => unreachable!(),
    }
}

pub fn run(action: Option<Action>) -> i32 {
    execute(action.unwrap_or(Action::List)).unwrap_or_else(|(code, e)| {
        eprintln!("{}", render::clean(&e));
        code
    })
}
