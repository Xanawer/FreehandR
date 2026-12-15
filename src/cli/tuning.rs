//! FreehandR's local helper preferences, counters and offline checks.
use crate::runtime::{
    telemetry,
    tuning::{self, Tuning},
};
use crate::{pyjson, session};
use clap::{Args, Subcommand};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Options {
    /// Shorten large successful command results with local RTK
    #[arg(long, value_parser = ["on", "off"])]
    rtk: Option<String>,
    /// Compact Bash exit and timing lines with the FreehandR PXPipe v5 helper
    #[arg(long, value_parser = ["on", "off"])]
    pxpipe: Option<String>,
    /// Record local counters for enabled helpers (on by default, no uploads)
    #[arg(long, value_parser = ["on", "off"])]
    telemetry: Option<String>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand, Debug)]
enum Action {
    /// Show local savings and reliability by helper
    Stats {
        /// Local calendar days including today (1–30)
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(i32).range(1..=30))]
        days: i32,
        /// Only this session (a unique ID prefix is enough)
        #[arg(long)]
        session: Option<String>,
        /// Machine-readable counters
        #[arg(long)]
        json: bool,
    },
    /// Recount a chat's saved results against its raw logs and request trace. Never calls a model.
    Verify {
        /// One session ID or unique prefix, from `freehand sessions`
        #[arg(long)]
        session: String,
        /// Calendar days to check (including today)
        #[arg(long,default_value_t=30,value_parser=clap::value_parser!(i32).range(1..=30))]
        days: i32,
        /// Print only the counts-only JSON report
        #[arg(long)]
        json: bool,
        /// Reveal private before/after excerpts locally (never included in exported JSON)
        #[arg(long, conflicts_with = "json")]
        show: bool,
        /// Write counts and verification results to a new private file
        #[arg(long, conflicts_with = "check")]
        export: Option<PathBuf>,
        /// Compare an earlier export to a fresh verification of the same chat and days
        #[arg(long)]
        check: Option<PathBuf>,
    },
    /// Test enabled helpers on synthetic input. No model request or usage recorded.
    Doctor,
    /// Erase local helper statistics for all sessions. Does not change settings.
    Clear {
        #[arg(long, required = true)]
        yes: bool,
    },
}

pub fn run(opts: Options) -> i32 {
    match execute(opts) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn execute(opts: Options) -> Result<(), String> {
    let state = |on: bool| if on { "on" } else { "off" };
    match opts.action {
        Some(Action::Clear { yes: true }) => {
            telemetry::clear()?;
            println!("Local tuning history cleared.");
        }
        Some(Action::Clear { yes: false }) => return Err("Pass --yes to clear local tuning history.".into()),
        Some(Action::Stats { days, session, json }) => {
            let dir = session
                .map(|id| session::find(&id).filter(|_| !id.is_empty()).ok_or("No unique session matches that ID."))
                .transpose()?;
            let data = telemetry::report(days, dir.as_deref())?;
            if json {
                println!("{}", pyjson::dumps(&data));
            } else {
                let scope = if dir.is_some() { "one session" } else { "all sessions" };
                println!(
                    "Token savings · {scope} · {days} day(s) · local telemetry {}",
                    state(data["telemetry"] == true)
                );
                print_stats("RTK", &data["rtk"], "measured · o200k_base result bodies");
                print_stats("PXPipe", &data["pxpipe"], "o200k_base · confirmed receipt edits, including repeats");
                println!("Separate measurements. Do not add them or subtract them from billed usage.");
            }
        }
        Some(Action::Verify { session: id, days, json, show, export, check }) => {
            let dir = session::find(&id).filter(|_| !id.is_empty()).ok_or("No unique session matches that ID.")?;
            let audit = telemetry::proof::verify(&dir, days, show)?;
            if let Some(path) = export {
                audit.export(&path)?;
            }
            if let Some(path) = check {
                if !path.metadata().is_ok_and(|m| m.is_file() && m.len() <= 8_000_000) || path.is_symlink() {
                    return Err("Choose a regular counts-only report file.".into());
                }
                let previous = crate::util::read_json(&path).map_err(|_| "Cannot read the report.")?;
                if previous != audit.report {
                    return Err("Report differs. Check the session, period and whether the chat has changed.".into());
                }
                eprintln!("Report matches the local recount.");
            }
            if json {
                println!("{}", pyjson::dumps(&audit.report));
            } else {
                print_proof(&audit);
            }
            if !audit.verified() {
                return Err("Not fully verified. No claim of savings for unverified data.".into());
            }
        }
        Some(Action::Doctor) => {
            let data = telemetry::report(7, None)?;
            let mut failed = false;
            for (name, key) in [("RTK", "rtk"), ("PXPipe", "pxpipe")] {
                let helper = &data[key];
                if helper["enabled"] != true {
                    println!("{name}: off · not tested");
                    continue;
                }
                let status = match tuning::probe(key == "rtk") {
                    Ok(()) => "passed",
                    Err(e) => {
                        failed = true;
                        e
                    }
                };
                println!(
                    "{name}: {status} · last compression: {} · failures (7 days): {}",
                    timestamp(&helper["last_success"]),
                    helper["failed"]
                );
            }
            if data["telemetry"] == false {
                println!("Local recording is off. History is not current.");
            }
            if failed {
                return Err("Check your RTK pipe installation and FreehandR PXPipe v5 socket.".into());
            }
        }
        None => {
            if opts.rtk.is_some() || opts.pxpipe.is_some() || opts.telemetry.is_some() {
                let on = |v: String| v == "on";
                Tuning::save(opts.rtk.map(on), opts.pxpipe.map(on), opts.telemetry.map(on))?;
            }
            let prefs = Tuning::load()?;
            println!("RTK: {} ({})", state(prefs.rtk), tuning::rtk_status());
            println!("PXPipe: {} ({})", state(prefs.pxpipe), tuning::pxpipe_status());
            println!("Local telemetry: {} · freehand tuning stats", state(prefs.telemetry));
        }
    }
    Ok(())
}

fn timestamp(value: &Value) -> String {
    value
        .as_i64()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "none in period".into())
}

fn print_stats(name: &str, s: &Value, method: &str) {
    println!("\n{name} · {} · last compression: {}", s["health"].as_str().unwrap_or(""), timestamp(&s["last_success"]));
    println!("  {} → {} tokens · {} saved ({method})", s["tokens_before"], s["tokens_after"], s["tokens_saved"]);
    println!(
        "  {} → {} characters · {} edits · mean helper time: {}",
        s["chars_before"],
        s["chars_after"],
        s["edits"],
        s["avg_ms"].as_f64().map(|x| format!("{x:.2} ms")).unwrap_or_else(|| "—".into())
    );
    println!(
        "  {} of {} eligible compressed · {} skipped · {} unchanged · {} incomplete · {} failed ({} timeouts)",
        s["compressed"], s["eligible"], s["skipped"], s["unchanged"], s["incomplete"], s["failed"], s["timeouts"]
    );
    if s["legacy_estimate"]["edits"] != 0 {
        println!("  Legacy estimate (excluded): {} tokens saved", s["legacy_estimate"]["tokens_saved"]);
    }
    if let Some(reasons) = s["reasons"].as_object().filter(|r| !r.is_empty()) {
        println!("  {}", reasons.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(" · "));
    }
}

fn print_proof(audit: &telemetry::proof::Audit) {
    let report = &audit.report;
    println!("Savings check · {} · {} days · o200k_base", report["status"].as_str().unwrap_or(""), report["days"]);
    for (title, key) in [("RTK bodies", "rtk"), ("PXPipe receipts", "pxpipe")] {
        let s = &report[key];
        let c = &s["recounted"];
        println!(
            "{title}: {} recorded, {} recounted ({} → {} tokens, {} edits)",
            s["recorded"]["tokens_saved"], c["tokens_saved"], c["tokens_before"], c["tokens_after"], c["edits"]
        );
    }
    if report["rtk"]["legacy_estimate"]["edits"] != 0 {
        println!("Legacy RTK estimates lack proof references and are excluded.");
    }
    for (i, row) in report["rows"].as_array().into_iter().flatten().enumerate() {
        let provider = row["provider_input_tokens"].as_u64().map_or_else(|| "unavailable".into(), |n| n.to_string());
        println!(
            "Request {} · {} · {} → {} · provider input (whole request): {provider}",
            row["request"],
            row["helper"].as_str().unwrap_or(""),
            row["tokens_before"],
            row["tokens_after"]
        );
        if let Some(excerpt) = audit.previews.get(i) {
            // Escape terminal control sequences from arbitrary command output.
            println!("  Before: {}\n  After:  {}", pyjson::dumps(&excerpt["before"]), pyjson::dumps(&excerpt["after"]));
        }
    }
    println!("Standalone text only. Receipts may repeat. Do not sum these figures or infer billing credits.");
}
