//! The interactive session on its full screen as a person runs it: the program in a pseudo-terminal of its own,
//! against the fake model server, with a home of its own (tests/test_fullscreen.py, tests/test_tui_details.py).
mod common;
#[path = "../src/platform/session.rs"]
#[allow(dead_code)]
mod session;

use common::*;
use regex::Regex;
use serde_json::json;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);

/// The program in a pseudo-terminal of 100 x 30 cells. Its home and Freehand home are fresh folders whose settings
/// send the model calls to *api_base* and trust the folder it works in; the key is the fake one.
struct Pty {
    master: std::fs::File,
    out: Arc<Mutex<Vec<u8>>>,
    child: Child,
    freehand_home: PathBuf,
    work: PathBuf,
    /// The terminal's settings before the program started.
    initial: libc::termios,
    _dirs: tempfile::TempDir,
}

impl Pty {
    fn start(api_base: &str) -> Pty {
        Pty::start_with(api_base, false)
    }

    /// With *piped*, the program's stdout is a pipe (read it with `stdout`) and only its input and stderr are the
    /// terminal.
    fn start_with(api_base: &str, piped: bool) -> Pty {
        Pty::start_args(api_base, piped, &[])
    }

    /// The program run with *args*.
    fn start_args(api_base: &str, piped: bool, args: &[&str]) -> Pty {
        Self::start_theme(api_base, piped, args, "dark")
    }

    fn start_theme(api_base: &str, piped: bool, args: &[&str], theme: &str) -> Pty {
        Self::start_config(api_base, piped, args, json!({"theme": theme}))
    }

    fn start_config(api_base: &str, piped: bool, args: &[&str], options: serde_json::Value) -> Pty {
        Self::start_env(api_base, piped, args, options, &[])
    }

    fn truecolor(api_base: &str) -> Pty {
        Self::start_env(
            api_base,
            false,
            &[],
            json!({}),
            &[("PROMPT_TOOLKIT_COLOR_DEPTH", "DEPTH_24_BIT"), ("COLORTERM", "truecolor")],
        )
    }

    fn start_env(api_base: &str, piped: bool, args: &[&str], options: serde_json::Value, env: &[(&str, &str)]) -> Pty {
        let dirs = tempfile::tempdir().unwrap();
        let (home, freehand_home, work) =
            (dirs.path().join("home"), dirs.path().join("freehand-home"), dirs.path().join("work"));
        for d in [&home, &freehand_home, &work] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut settings = json!({"api_base": api_base, "theme": "dark", "session_titles": "off",
            "projects": {freehand::session::project_key(&work): "trusted"}});
        settings.as_object_mut().unwrap().extend(options.as_object().unwrap().clone());
        std::fs::write(freehand_home.join("config.json"), settings.to_string()).unwrap();
        let size = libc::winsize { ws_row: 30, ws_col: 100, ws_xpixel: 0, ws_ypixel: 0 };
        let pair = nix::pty::openpty(&size, None).unwrap();
        let (master, slave) = (std::fs::File::from(pair.master), pair.slave);
        let initial = termios(&slave);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_freehand"));
        cmd.args(args);
        // No keys or Freehand home. Never open a real browser if the sign-in menu changes.
        cmd.env_clear()
            .current_dir(&work)
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("FREEHAND_HOME", &freehand_home)
            .env("FREEHAND_CATALOG_SYNC", "off")
            .env("SSH_TTY", "test")
            .env("TERM", "xterm-256color")
            .env("LANG", "en_US.UTF-8")
            .env("OPENAI_API_KEY", KEY)
            .envs(env.iter().copied())
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(if piped { Stdio::piped() } else { Stdio::from(slave.try_clone().unwrap()) })
            .stderr(Stdio::from(slave));
        session::terminal_session(&mut cmd);
        let child = cmd.spawn().unwrap();
        drop(cmd); // the copies of the terminal's end here close: reading ends when the program does
        let out = Arc::new(Mutex::new(vec![]));
        let (mut reader, sink) = (master.try_clone().unwrap(), out.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Pty { master, out, child, freehand_home, work, initial, _dirs: dirs }
    }

    /// The folder of the session the program opened (it has one from the start).
    fn session_dir(&self) -> PathBuf {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(self.freehand_home.join("sessions"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.join(".state").is_dir())
            .collect();
        assert_eq!(dirs.len(), 1, "one session: {dirs:?}");
        dirs.pop().unwrap()
    }

    /// Everything the program wrote to the terminal.
    fn raw(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    /// The terminal's settings now (the program's end and this one share them).
    fn termios(&self) -> libc::termios {
        termios(&self.master)
    }

    /// What the program wrote to its stdout when that is a pipe, read once it has ended.
    fn stdout(&mut self) -> String {
        let mut text = String::new();
        self.child.stdout.take().expect("a piped stdout").read_to_string(&mut text).unwrap();
        text
    }

    fn send(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
        self.master.flush().unwrap();
    }

    /// Wait until the screen has shown *what* (with the terminal codes taken out) *times* times.
    fn wait_for(&self, what: &str, times: usize) {
        wait_until(|| plain(&self.raw()).matches(what).count() >= times, &format!("{what:?} x{times}"), self);
    }

    /// Wait until the input shows *text* after the screen last showed *mark*: a turn prints its last lines before
    /// the screen gives the input back, so a key sent on *mark* alone can find the input still empty.
    fn wait_input(&self, mark: &str, text: &str) {
        let want = format!("› {text}");
        let shown = || {
            let p = plain(&self.raw());
            p.rfind(mark).is_some_and(|i| p[i..].contains(&want))
        };
        wait_until(shown, &format!("{want:?} after {mark:?}"), self);
    }

    fn wait_exit(&mut self) -> i32 {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                std::thread::sleep(Duration::from_millis(200)); // the last output, read by the thread
                return status.code().unwrap_or(-1);
            }
            assert!(Instant::now() < end, "the program did not end; it showed:\n{}", plain(&self.raw()));
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until(check: impl Fn() -> bool, what: &str, pty: &Pty) {
    let end = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < end, "timed out waiting for {what}; the screen showed:\n{}", plain(&pty.raw()));
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn termios(fd: &impl AsFd) -> libc::termios {
    nix::sys::termios::tcgetattr(fd).unwrap().into()
}

/// What a terminal program changes in the settings: the input, output and local modes and the control keys.
fn settings(t: &libc::termios) -> (libc::tcflag_t, libc::tcflag_t, libc::tcflag_t, Vec<libc::cc_t>) {
    (t.c_iflag, t.c_oflag, t.c_lflag, t.c_cc.to_vec())
}

/// The text of terminal output without its control sequences.
fn plain(raw: &str) -> String {
    let re = Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()=>][0-9A-Z]?").unwrap();
    re.replace_all(raw, "").into_owned()
}

/// What the program left DEC private mode *n* in: set, reset, or None when it never touched it.
fn mode(raw: &str, n: u32) -> Option<bool> {
    let re = Regex::new(r"\x1b\[\?([0-9;]+)([hl])").unwrap();
    let n = n.to_string();
    re.captures_iter(raw).filter(|c| c[1].split(';').any(|p| p == n)).last().map(|c| &c[2] == "h")
}

fn reply_text(text: &str) -> String {
    reply_with_usage(text, usage())
}

fn reply_with_usage(text: &str, usage: serde_json::Value) -> String {
    sse(&[
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": {"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text",
                   "text": text}]}}),
        json!({"type": "response.completed", "response": {"status": "completed", "model": "gpt-6.1-sol",
            "usage": usage}}),
    ])
}

/// A reply the server keeps until the sender says to send it (or is dropped), so the model is surely working.
fn held(text: &str) -> (Reply, mpsc::Sender<()>) {
    let (go, wait) = mpsc::channel();
    let body = reply_text(text);
    let reply = Reply::Raw(Box::new(move |stream| {
        let _ = wait.recv_timeout(WAIT);
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(format!("{head}{body}").as_bytes());
        let _ = stream.flush();
    }));
    (reply, go)
}

/// The text of the last message the person sent in a request (the first one carries the context block first).
fn last_user_text(req: &Req) -> String {
    let input = req.body["input"].as_array().cloned().unwrap_or_default();
    let message = input.iter().rev().find(|i| i["role"] == "user").cloned().unwrap_or_default();
    let parts = message["content"].as_array().cloned().unwrap_or_default();
    parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("")
}

#[test]
fn quitting_gives_the_terminal_back_as_it_was_and_leaves_the_conversation_in_its_scrollback() {
    let fake = serve(vec![responses_text(&"hello ".repeat(60))]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    let raw = pty.raw();
    let welcome = raw.find("Give the model a freehand!").unwrap();
    assert!(raw.find("\x1b[?1049h").is_some_and(|at| at < welcome), "the welcome is drawn on the alternate screen");
    assert_eq!(mode(&raw, 7), Some(false), "no line wrap on the full screen");
    pty.send("hi\r");
    pty.wait_input("Worked for", "Ask anything"); // the turn is over: Ctrl-D now quits, not asks
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    // the terminal's own settings too: line editing, echo, and Ctrl-C and Ctrl-Z for the shell
    assert_eq!(settings(&pty.termios()), settings(&pty.initial), "the terminal's settings are given back");
    let raw = pty.raw();
    // left as the full screen sets them, the shell afterwards would cut every long line at the edge (no wrapping) or
    // print mouse movements as text
    assert_eq!(mode(&raw, 1049), Some(false), "the alternate screen is left");
    assert_eq!(mode(&raw, 7), Some(true), "lines wrap again");
    assert_ne!(mode(&raw, 25), Some(false), "the cursor shows");
    for mouse in [1000, 1002, 1003, 1006] {
        assert_ne!(mode(&raw, mouse), Some(true), "mouse mode {mouse} is off");
    }
    assert_ne!(mode(&raw, 2004), Some(true), "bracketed paste is off");
    assert_eq!(raw.matches("\x1b[?1049h").count(), 1, "the alternate screen is entered once");
    // what was said stays in the scrollback, written out once the alternate screen is gone
    let after = plain(raw.rsplit("\x1b[?1049l").next().unwrap());
    assert!(after.contains("Freehand") && after.contains("› hi"), "{after}");
    // all of it and once: the reply is 60 words
    assert_eq!((after.matches("› hi").count(), after.matches("hello").count()), (1, 60), "{after}");
    let (hello, saved) = (after.find("hello hello").unwrap(), after.find("Session saved").unwrap());
    assert!(hello < saved && after.contains("--resume "), "{after}");
    let before = after[..saved].replace("\r\n", "\n"); // the terminal starts each new line at its left edge
    assert!(Regex::new(r"Worked for \d+s\n\n$").unwrap().is_match(&before), "a blank line before the goodbye: {after}");
}

#[test]
fn ctrl_z_cannot_stop_the_program_while_a_command_runs_on_the_full_screen() {
    // The wait stays in raw mode. Neither Ctrl-C nor Ctrl-Z can signal the whole terminal process group.
    let fake = serve(vec![]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("!touch started; while [ ! -e go ]; do sleep 0.05; done\r");
    wait_until(|| pty.work.join("started").exists(), "the command", &pty);
    let during = pty.termios();
    assert_eq!(during.c_lflag & (libc::ICANON | libc::ISIG), 0);
    pty.send("\x1a");
    std::fs::write(pty.work.join("go"), "").unwrap();
    pty.wait_for("The model will see this output", 1);
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    assert_eq!(settings(&pty.termios()), settings(&pty.initial), "the terminal's settings are given back");
}

#[test]
fn resume_says_on_stderr_that_nothing_matches_when_the_output_is_not_a_terminal() {
    // without a terminal for its output there is no full screen: stdout is the session's text, notes go to stderr
    let fake = serve(vec![]);
    let mut pty = Pty::start_with(&fake.base, true);
    // its input box is drawn on stdout: the program reads keys once the terminal is raw (typed before, Enter is a
    // line feed, which the input keeps)
    wait_until(|| pty.termios().c_lflag & libc::ICANON == 0, "the input box", &pty);
    pty.send("/resume no-such-session\r");
    pty.wait_for("No single session matches", 1);
    pty.send("/quit\r");
    assert_eq!(pty.wait_exit(), 0);
    let out = pty.stdout();
    assert!(out.contains("Freehand") && !out.contains("No single session"), "{out}");
}

#[test]
fn a_message_written_while_the_model_works_waits_for_its_next_step() {
    let (first, release) = held("first reply");
    let fake = serve(vec![first, responses_text("second reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("first\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "the first request", &pty);
    pty.wait_for("enter queues a message", 1);
    pty.send("second\r");
    pty.wait_for("↳ second · at the next step", 1);
    release.send(()).unwrap();
    // the model had no next step: the message is the next turn
    pty.wait_for("Worked for", 2);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(last_user_text(&requests[1]), "second");
    let after = plain(pty.raw().rsplit("\x1b[?1049l").next().unwrap());
    let order: Vec<usize> =
        ["› first", "first reply", "› second", "second reply"].iter().map(|t| after.find(t).unwrap()).collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{after}");
}

#[test]
fn ctrl_d_warns_while_a_turn_runs_and_quits_as_soon_as_the_input_is_idle() {
    let (first, release) = held("Done.");
    let fake = serve(vec![first]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("first\r");
    wait_until(|| !fake.requests.lock().unwrap().is_empty(), "request", &pty);
    pty.send("\x04");
    pty.wait_for("Ctrl-D again stops it and quits", 1);
    release.send(()).unwrap();
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn esc_stops_the_model_and_what_it_did_not_get_goes_back_before_what_is_typed() {
    let (first, release) = held("too late");
    let fake = serve(vec![first, responses_text("ok")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("run the long job\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "the first request", &pty);
    pty.send("and then this\r");
    pty.wait_for("↳ and then this", 1);
    pty.send("typed meanwhile");
    pty.wait_for("› typed meanwhile", 1);
    pty.send("\x1b");
    pty.wait_for("Not sent: and then this · back in the input", 1);
    pty.wait_for("Interrupted", 1);
    pty.wait_input("back in the input", "and then this");
    drop(release); // the server goes on to the next request
    pty.send("\r"); // what is in the input now
    pty.wait_for("Worked for", 1);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(last_user_text(&requests[1]), "and then this\n\ntyped meanwhile");
}

#[test]
fn up_on_an_empty_input_takes_back_a_queued_message_before_the_model_reads_it() {
    let (first, release) = held("done");
    let fake = serve(vec![first, responses_text("ok")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("run the job\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "the first request", &pty);
    pty.send("oops, not this\r");
    pty.wait_for("↳ oops, not this", 1);
    pty.send("\x1b[A");
    pty.wait_for("› oops, not this", 1);
    release.send(()).unwrap();
    pty.wait_for("Worked for", 1);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(fake.requests.lock().unwrap().len(), 1, "nothing was left queued to send after the turn");
    pty.send("\r"); // the message taken back, sent now
    pty.wait_for("Worked for", 2);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(last_user_text(&requests[1]), "oops, not this");
}

#[test]
fn a_queued_message_the_next_turn_does_not_take_goes_back_to_the_input() {
    let (first, release) = held("first reply");
    let fake = serve(vec![first, responses_text("second reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("first\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "the first request", &pty);
    pty.send("second\r");
    pty.wait_for("↳ second", 1);
    // the turn the queued message starts finds the session taken (another Freehand holds a new lock file), so it
    // stops before the message is sent, as a stop pressed between the two turns does
    let lock = pty.session_dir().join(".state/session.lock");
    std::fs::remove_file(&lock).unwrap();
    let other = freehand::util::FileLock::try_exclusive(&lock).unwrap().expect("the new lock");
    release.send(()).unwrap();
    pty.wait_input("Not sent: second · back in the input", "second");
    drop(other);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    pty.send("\r"); // the message back in the input, sent now
    pty.wait_for("Worked for", 2);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(last_user_text(&requests[1]), "second");
}

#[test]
fn the_context_goes_with_the_first_message_the_session_takes() {
    let fake = serve(vec![responses_text("ok")]);
    let mut pty = Pty::start(&fake.base);
    std::fs::write(pty.work.join("AGENTS.md"), "Indent with tabs (marker 7f3a).\n").unwrap();
    pty.wait_for("Ask anything", 1);
    // the first message stops before the session takes it: the session runs in another Freehand
    let lock = pty.session_dir().join(".state/session.lock");
    let other = freehand::util::FileLock::try_exclusive(&lock).unwrap().expect("the lock");
    pty.send("first\r");
    pty.wait_input("Not sent: first · back in the input", "first");
    drop(other);
    pty.send("\r");
    pty.wait_for("Worked for", 1);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    let requests = fake.requests.lock().unwrap();
    let text = last_user_text(&requests[0]);
    assert!(text.contains("marker 7f3a") && text.ends_with("first"), "{text}");
}

#[test]
fn a_command_that_outlasts_the_turn_gives_its_output_to_the_session() {
    let (first, release) = held("the turn's reply");
    // a second reply in case the turn ends after the command after all: its output is then the next message
    let fake = serve(vec![first, responses_text("ok")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("run the job\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "the first request", &pty);
    // the command starts while the model works and runs on until the test lets it end, after the turn
    pty.send("!touch started; while [ ! -e go ]; do sleep 0.05; done; echo out$((40+1))\r");
    let work = pty.work.clone();
    wait_until(|| work.join("started").exists(), "the command", &pty);
    release.send(()).unwrap();
    let transcript = pty.session_dir().join("transcript.json");
    let has = |what: &str| std::fs::read_to_string(&transcript).is_ok_and(|t| t.contains(what));
    wait_until(|| has("the turn's reply"), "the turn's reply", &pty);
    // the turn has given its reply; what remains of it (closing its queue) takes microseconds
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(work.join("go"), "").unwrap();
    wait_until(|| has("out41"), "the command's output in the saved conversation", &pty);
    pty.send("\x04\x04"); // twice: once is enough between turns, a turn needs a second
    assert_eq!(pty.wait_exit(), 0);
}

/// A command that rewrites the session's transcript as one message of about 15K tokens: a context edit well past half
/// a percent of the window, so the stage plays.
const EDIT: &str = concat!(
    r#"{ printf '%s' '{"items": [{"type": "message", "role": "user", "#,
    r#""content": [{"type": "input_text", "text": "'; "#,
    r#"head -c 60000 /dev/zero | tr '\0' x; printf '%s' '"}]}]}'; } > "$FREEHAND_SESSION/transcript.json""#,
);

#[test]
fn a_prompt_given_with_the_command_plays_the_stage_when_its_turn_edits_the_context() {
    // the first turn starts before the screen draws: the stage needs the session's context window by then too
    let fake = serve(vec![responses_call("c1", EDIT), responses_text("done")]);
    let mut pty = Pty::start_args(&fake.base, false, &["edit it"]);
    pty.wait_for("The model is editing its own context", 1);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
}

#[test]
fn quitting_while_the_turns_end_waits_for_the_stage_cuts_it_short() {
    // the reply has come, and the turn's end waits for the slam to play out; the person quits meanwhile: the stage
    // is cut short and its line kept, not waited out with the screen frozen
    let fake = serve(vec![responses_call("c1", EDIT), responses_text("done")]);
    let mut pty = Pty::start_args(&fake.base, false, &["edit it"]);
    pty.wait_for("The model is editing its own context", 1);
    wait_until(|| fake.requests.lock().unwrap().len() == 2, "the reply", &pty);
    std::thread::sleep(Duration::from_millis(500)); // the turn's end is now waiting for the stage
    let t0 = Instant::now();
    pty.send("\x04\x04"); // a turn needs a second
    assert_eq!(pty.wait_exit(), 0);
    assert!(t0.elapsed() < Duration::from_secs(4), "quitting took {:?}", t0.elapsed());
    let raw = pty.raw();
    let scrollback = plain(&raw[raw.rfind("\x1b[?1049l").unwrap()..]);
    assert!(scrollback.contains("The model edited its own context"), "the stage's line is kept: {scrollback}");
}

#[test]
fn a_headless_run_on_a_terminal_shows_what_the_model_does_on_stderr_until_it_replies() {
    // Python's ui.Spinner: while the reply is held, stderr (the terminal) shows the pen going round and what the
    // model does, redrawn in place in the theme's colours for a 256-colour terminal; the reply clears it
    let (reply, release) = held("Done.");
    let fake = serve(vec![reply]);
    let mut pty = Pty::start_args(&fake.base, true, &["-p", "hi"]);
    pty.wait_for("thinking… 0s", 2);
    release.send(()).unwrap();
    assert_eq!(pty.wait_exit(), 0);
    let raw = pty.raw();
    let first = "\r\x1b[38;5;141m◜\x1b[0m \x1b[38;5;247mthinking… 0s\x1b[0m\x1b[K";
    let second = "\r\x1b[38;5;141m◠\x1b[0m \x1b[38;5;247mthinking… 0s\x1b[0m\x1b[K";
    assert!(raw.contains(&format!("{first}{second}")), "{raw:?}");
    // cleared before the reply; then once more before the status line, as the item's end starts it again
    let cleared = raw.find("\r\x1b[K").unwrap();
    assert!(raw.find("Done.").unwrap() > cleared, "the line is cleared before the reply: {raw:?}");
    assert!(raw.contains("\x1b[38;5;240m ├─ \x1b[0mDone."), "{raw:?}");
    assert!(raw.contains("\r\x1b[K\r\n\x1b[38;5;247mgpt-6.1-sol · high"), "{raw:?}");
    assert_eq!(pty.stdout(), "Done.\n");
}

#[test]
fn headless_auto_detects_light_once_and_restores_the_terminal_before_work() {
    let (reply, release) = held("Done with `code`.");
    let fake = serve(vec![reply]);
    let mut p = Pty::start_theme(&fake.base, false, &["-p", "test"], "auto");
    let query = "\x1b]11;?\x1b\\";
    wait_until(|| p.raw().contains(query) || !fake.requests.lock().unwrap().is_empty(), "OSC 11 or model call", &p);
    assert_eq!(p.raw().matches(query).count(), 1);
    p.send("\x1b]11;rgb:ff/ff/ff\x1b\\");
    p.wait_for("thinking…", 1);
    // macOS marks pending input for reprocessing when ICANON is restored, until the next read.
    let mut actual = p.termios();
    actual.c_lflag &= !libc::PENDIN;
    assert_eq!(settings(&actual), settings(&p.initial));
    release.send(()).unwrap();
    assert_eq!(p.wait_exit(), 0);
    let raw = p.raw();
    assert_eq!(raw.matches(query).count(), 1);
    assert!(!raw.contains("?2031"), "headless never subscribes to appearance changes");
    assert!(raw.contains("\x1b[38;5;63m◜"), "{raw:?}");
    assert!(raw.contains("\x1b[38;5;248m ├─ \x1b[0mDone with \x1b[38;5;26mcode\x1b[0m."), "{raw:?}");
    assert!(raw.contains("\r\n\x1b[38;5;241mgpt-6.1-sol"), "{raw:?}");
}

#[test]
fn headless_leaves_pipes_and_json_free_of_terminal_queries() {
    let fake = serve(vec![responses_text("Done."), responses_text("Done."), responses_text("Done.")]);
    let mut p = Pty::start_theme(&fake.base, true, &["-p", "test"], "auto");
    assert_eq!(p.wait_exit(), 0);
    assert_eq!(p.stdout(), "Done.\n");
    assert!(!p.raw().contains("\x1b]11;"));
    for json in [true, false] {
        let args: &[&str] = if json { &["-p", "test", "--json"] } else { &["-p", "test"] };
        let mut p = Pty::start_theme(&fake.base, false, args, "auto");
        assert_eq!(p.wait_exit(), 0);
        assert_eq!(settings(&p.termios()), settings(&p.initial));
        let raw = p.raw();
        if json {
            assert!(!raw.contains('\x1b'));
            for line in raw.lines() {
                assert!(serde_json::from_str::<serde_json::Value>(line).is_ok());
            }
        } else {
            assert!(raw.contains("\x1b]11;?\x1b\\"));
            assert!(raw.contains("\x1b[38;5;247mgpt-6.1-sol"), "fall back to dark when no report comes");
        }
    }
}

#[test]
fn mouse_reporting_can_be_disabled_and_the_choice_survives_exit() {
    let fake = serve(vec![]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    assert_eq!(mode(&p.raw(), 1006), Some(true));
    p.send("/mouse off\r");
    p.wait_for("Mouse off:", 1);
    assert_eq!(mode(&p.raw(), 1006), Some(false));
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    let cfg = freehand::util::read_json(&p.freehand_home.join("config.json")).unwrap();
    assert_eq!(cfg["mouse"], false);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn wheel_paging_and_search_return_to_the_draft_without_sending_it() {
    let fake = serve(vec![responses_text(&"lots of matches in this paragraph\n\n".repeat(30))]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("show me\r");
    p.wait_input("Worked for", "Ask anything");
    p.send("unfinished\x1b[<64;2;2M");
    p.wait_for("3 newer lines", 1);
    p.send("\x1b[5~");
    p.wait_for("26 newer lines", 1);
    p.send("\x06matches");
    p.wait_for("30 of 30", 1);
    p.send("\rn");
    p.wait_for("28 of 30", 1);
    p.send("\x03");
    p.wait_input("28 of 30", "unfinished");
    p.send("\x03\x04");
    assert_eq!(p.wait_exit(), 0);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn control_o_opens_a_group_then_folds_it_back_also_in_the_scrollback() {
    let fake = serve(vec![
        responses_call("a", "echo printed-once"),
        responses_call("b", "pwd"),
        responses_text("two commands"),
    ]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("do it\r");
    p.wait_input("Worked for", "Ask anything");
    assert!(plain(&p.raw()).contains("Ran 2 shell commands"));
    p.send("\x0f");
    p.wait_for("Showing every command", 1);
    assert!(plain(&p.raw()).contains("│    printed-once"));
    p.send("\x0f");
    p.wait_for("Commands folded", 1);
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    let raw = p.raw();
    let after = plain(raw.rsplit("\x1b[?1049l").next().unwrap());
    assert!(after.contains("Ran 2 shell commands") && !after.contains("printed-once"), "{after}");
}

#[test]
fn the_footer_shows_current_usage_before_a_turn_ends() {
    let (last, release) = held("ok");
    let fake = serve(vec![responses_call("c1", "true"), last]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("hello\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 2, "second call", &p);
    p.wait_for("Thinking", 1);
    std::thread::sleep(Duration::from_millis(250));
    assert!(plain(&p.raw()).contains("context ━"), "context usage missing while waiting for the reply");
    p.send("/usage\r");
    p.wait_for("This session: 1 model call · in 1,000 (20% cached) · out 50", 1);
    p.send("/status\r");
    p.wait_for("model calls 1 · tool calls 1 · context edits 0", 1);
    p.wait_for("OPENAI_API_KEY in the environment", 1);
    assert!(!plain(&p.raw()).contains(KEY));
    release.send(()).unwrap();
    p.wait_input("Worked for", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
}

#[test]
fn shared_history_is_appended_without_overwriting_other_programs_edits() {
    let fake = serve(vec![responses_text("got it")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    let history = pty.freehand_home.join("history");
    let old = "\n# yesterday · /somewhere\n+other session\n";
    std::fs::write(&history, old).unwrap();
    pty.send("first\x1b\rsecond\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    let written = std::fs::read_to_string(history).unwrap();
    assert!(written.starts_with(old));
    assert!(written.contains(" · ") && written.ends_with("+first\n+second\n"), "{written:?}");
}

#[test]
fn a_leading_space_makes_shell_text_literal_and_private_commands_stay_local() {
    let fake = serve(vec![responses_text("ok")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("!!echo just_local\r");
    pty.wait_input("      just_local", "Ask anything");
    pty.send(" !touch should_not_exist\r");
    wait_until(
        || !fake.requests.lock().unwrap().is_empty() || pty.work.join("should_not_exist").exists(),
        "handled message",
        &pty,
    );
    assert!(!pty.work.join("should_not_exist").exists());
    pty.wait_input("Worked for", "Ask anything");
    let input = fake.requests.lock().unwrap()[0].body["input"].to_string();
    assert!(input.contains(" !touch should_not_exist"));
    assert!(!input.contains("just_local"));
}

#[test]
fn bracketed_paste_and_image_paths_reach_the_model_and_session_files() {
    let fake = serve(vec![responses_text("received")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    let image = b"\x89PNG\r\n\x1a\nabc";
    std::fs::write(pty.work.join("demo picture.png"), image).unwrap();
    let body = "plenty of lines\n".repeat(23);
    pty.send(&format!("inspect \x1b[200~demo picture.png\x1b[201~\x1b[200~{body}\x1b[201~please\r"));
    pty.wait_input("Worked for", "Ask anything");
    let reqs = fake.requests.lock().unwrap();
    let content = &reqs[0].body["input"][0]["content"];
    let parts = content.as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert!(parts[0]["text"].as_str().unwrap().ends_with(&format!("inspect [Image #1] {body} please")));
    assert_eq!(parts[1], freehand::runtime::images::image_part(image).unwrap());
    assert_eq!(std::fs::read(pty.session_dir().join("images/0001.png")).unwrap(), image);
    let out = plain(&pty.raw());
    assert!(out.contains("[Pasted text #1 +23 lines]") && out.contains("demo picture.png · 11 bytes"));
    let history = std::fs::read_to_string(pty.freehand_home.join("history")).unwrap();
    assert!(history.contains("demo picture.png") && history.contains("plenty of lines"));
    assert!(!history.contains("[Image") && !history.contains("[Pasted text"));
}

#[test]
fn queued_pastes_can_be_taken_back_and_images_wait_for_their_own_turn() {
    let (first, release) = held("first reply");
    let fake = serve(vec![first, responses_text("second reply"), responses_text("third reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    std::fs::write(pty.work.join("shot.png"), b"\x89PNG\r\n\x1a\nabc").unwrap();
    pty.send("first\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "the first request", &pty);
    pty.wait_for("enter queues a message", 1);
    let body = "line\n".repeat(24);
    pty.send(&format!("\x1b[200~{body}\x1b[201~question\r"));
    pty.wait_for("↳ [Pasted text #1 +24 lines]", 1);
    pty.send("\x1b[A");
    pty.wait_input("↳ [Pasted text #1 +24 lines]", "[Pasted text #1 +24 lines] question");
    pty.send(" again\r");
    pty.wait_for("↳ [Pasted text #1 +24 lines] question again", 1);
    pty.send("look at shot.png\r");
    pty.wait_for("Images go with a new message", 1);
    release.send(()).unwrap();
    pty.wait_for("Worked for", 2);
    assert_eq!(last_user_text(&fake.requests.lock().unwrap()[1]), format!("{body} question again"));
    pty.send("\r");
    // A redraw repeats lines, so the screen alone does not say that the last turn has run.
    wait_until(|| fake.requests.lock().unwrap().len() == 3, "the third request", &pty);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].body["input"].to_string().contains("data:image/png;base64,"));
}

#[test]
fn escape_stops_only_the_persons_command_and_its_output_is_never_shared() {
    let (first, release) = held("still working");
    let fake = serve(vec![first, responses_text("second reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("keep going\r");
    wait_until(|| fake.requests.lock().unwrap().len() == 1, "first", &pty);
    pty.send("!printf 'tail%s\\n' $((5+6)); touch started; sleep 2; touch completed\r");
    wait_until(|| pty.work.join("started").exists(), "the command", &pty);
    std::thread::sleep(Duration::from_millis(220));
    let live = plain(&pty.raw());
    assert!(live.contains("tail11") && live.contains("esc to stop waiting"), "missing live output");
    pty.send("\x1b");
    pty.wait_for("stopped: printf", 1);
    assert!(!pty.work.join("completed").exists());
    release.send(()).unwrap();
    pty.wait_input("Worked for", "Ask anything");
    pty.send("again\r");
    pty.wait_for("Worked for", 2);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body["input"].to_string().contains("still working"));
    assert!(!requests[1].body["input"].to_string().contains("tail11"));
}

#[test]
fn ctrl_r_recalls_a_filtered_message_without_losing_the_draft_and_ctrl_c_clears_it() {
    let fake = serve(vec![responses_text("saved")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("yesterday\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("tomorrow\x12yest");
    std::thread::sleep(Duration::from_millis(250));
    assert!(plain(&pty.raw()).contains("Search what you sent"));
    pty.send("\r");
    pty.wait_input("Search what you sent", "yesterday");
    pty.send("\x1b[A");
    pty.wait_input("Search what you sent", "tomorrow");
    pty.send("\x03");
    pty.wait_for("Cleared · ↑ brings it back", 1);
    pty.send("\x1b[A");
    pty.wait_input("Cleared · ↑ brings it back", "tomorrow");
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn setup_masks_the_key_and_keeps_it_out_of_the_message_history_and_scrollback() {
    let mut pty = Pty::start_args("", false, &["--provider", "anthropic"]);
    pty.wait_for("Set up FreehandR", 1);
    pty.wait_for("Continue with Codex", 1);
    pty.wait_for("Continue with Claude", 1);
    pty.send("\x1b[B\x1b[B\r");
    pty.wait_for("enter save", 1);
    let value = format!("{}{}", "temporary", std::process::id());
    pty.send(&format!("\x1b[200~   {value}\r\n\x1b[201~"));
    pty.wait_for("characters", 1);
    assert!(!pty.raw().contains(&value));
    pty.send("\r");
    pty.wait_for("Use Anthropic for new sessions?", 1);
    pty.send("\x1b[B\r");
    pty.wait_input("Use Anthropic for new sessions?", "Ask anything");
    let store = freehand::runtime::auth::Store::new(Some(&pty.freehand_home));
    assert!(store.api_keys().get("ANTHROPIC_API_KEY").and_then(|v| v.as_str()) == Some(value.as_str()));
    pty.send("/logout\r");
    pty.wait_for("Removed the saved Anthropic API key", 1);
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    assert!(!store.api_keys().contains_key("ANTHROPIC_API_KEY"));
    assert!(!pty.raw().contains(&value));
    let history = std::fs::read_to_string(pty.freehand_home.join("history")).unwrap_or_default();
    assert!(!history.contains(&value));
}

#[test]
fn checkpoints_cover_an_agents_commands_and_link_the_user_message_to_the_right_commit() {
    let fake = serve(vec![responses_call("c", "printf hello > result.txt"), responses_text("finished")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    let dir = pty.session_dir();
    let snapshots = freehand::snapshots::Snapshots::at(&pty.freehand_home, &dir, &pty.work);
    std::fs::create_dir_all(&snapshots.git_dir).unwrap();
    let lock = freehand::util::FileLock::exclusive(&snapshots.git_dir.join("freehand.lock")).unwrap();
    pty.send("make a greeting\r");
    wait_until(|| !fake.requests.lock().unwrap().is_empty(), "model request during snapshot", &pty);
    std::thread::sleep(Duration::from_millis(250));
    assert!(!pty.work.join("result.txt").exists());
    drop(lock);
    pty.wait_input("Worked for", "Ask anything");
    let entry = snapshots.last().unwrap();
    let first = entry["commit"].as_str().unwrap();
    let last = entry["end"].as_str().unwrap();
    let messages = freehand::util::read_json(&dir.join("messages.json")).unwrap();
    assert_eq!(messages[0]["commit"], first);
    assert_eq!(messages[0]["text"], "make a greeting");
    let diff = snapshots.diff(first, Some(last), 400, &[]).unwrap();
    assert_eq!(diff["files"][0]["path"], "result.txt");
    assert_eq!(diff["files"][0]["status"], "A");
    assert_eq!(entry["owner"], dir.file_name().unwrap().to_string_lossy().as_ref());
}

#[test]
fn diff_and_undo_show_the_edits_and_default_to_keeping_them() {
    let fake = serve(vec![responses_call("c", "echo hello > hello.txt"), responses_text("written")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("greeting\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("/diff\r");
    pty.wait_for("1 file changed since your last message", 1);
    pty.wait_for("+hello", 1);
    pty.send("/undo\r");
    pty.wait_for("Undo these changes?", 1);
    assert!(pty.raw().contains("\x1b[38;5;247m  remove (added)    \x1b[0mhello.txt"));
    pty.send("\r");
    pty.wait_for("Kept.", 1);
    assert!(pty.work.join("hello.txt").exists());
    pty.send("/undo\r");
    pty.wait_for("Undo these changes?", 2);
    pty.send("\x1b[B\r");
    pty.wait_for("Undone: 1 file restored", 1);
    assert!(!pty.work.join("hello.txt").exists());
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn rewind_restores_files_and_transcript_and_prefills_the_input() {
    let fake = serve(vec![
        responses_text("kept reply"),
        responses_call("c", "touch made"),
        responses_text("discarded"),
        responses_text("new ending"),
    ]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("first\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("my last message\r");
    pty.wait_input("discarded", "Ask anything");
    pty.send("\x1b");
    pty.wait_for("Esc again to rewind", 1);
    pty.send("\x1b");
    pty.wait_for("Go back to before one of your messages", 1);
    pty.send("\r");
    pty.wait_for("Restore code and conversation", 1);
    pty.send("\r");
    pty.wait_input("Rewound to before", "my last message");
    assert!(!pty.work.join("made").exists());
    let dir = pty.session_dir();
    let messages = freehand::util::read_json(&dir.join("messages.json")).unwrap();
    assert_eq!(messages.as_array().unwrap().len(), 1);
    pty.send(" again\r");
    pty.wait_for("new ending", 1);
    let requests = fake.requests.lock().unwrap();
    let items = requests[3].body["input"].to_string();
    assert!(items.contains("kept reply"));
    assert!(items.contains("my last message again"));
    assert!(!items.contains("discarded"));
}

#[test]
fn resume_draws_the_conversation_and_omits_rewound_messages() {
    let fake = serve(vec![responses_text("remembered")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("question\r");
    pty.wait_input("Worked for", "Ask anything");
    let dir = pty.session_dir();
    let id = dir.file_name().unwrap().to_string_lossy();
    pty.send("/new\r");
    wait_until(
        || {
            std::fs::read_dir(pty.freehand_home.join("sessions"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().join(".state").is_dir())
                .count()
                == 2
        },
        "new session",
        &pty,
    );
    let path = dir.join("log/journal.jsonl");
    for row in [json!({"kind":"user","text":"deleted line"}), json!({"kind":"rewind","users":1})] {
        freehand::util::append_line(&path, &freehand::pyjson::dumps(&row)).unwrap();
    }
    pty.send(&format!("/resume {id}\r"));
    pty.wait_for("Resumed · 1 model calls so far", 1);
    let shown = plain(&pty.raw());
    let replay = shown.rsplit_once("/resume").unwrap().1;
    assert!(replay.contains("remembered") && replay.contains("question") && !replay.contains("deleted line"));
}

#[test]
fn session_picker_renames_and_returns_to_an_earlier_session_without_leaving_the_screen() {
    let fake = serve(vec![responses_text("my first reply")]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("first\r");
    p.wait_input("Worked for", "Ask anything");
    let original = p.session_dir();
    p.send("/new\r");
    wait_until(
        || {
            std::fs::read_dir(p.freehand_home.join("sessions"))
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.path().join(".state").is_dir())
                .count()
                == 2
        },
        "second session",
        &p,
    );
    p.send("/resume\r");
    p.wait_for("ctrl+r rename", 1);
    p.send("\x12");
    p.wait_for("Rename the session", 1);
    p.send("\x15renamed from menu\r");
    wait_until(|| freehand::session::info(&original).unwrap().title == "renamed from menu", "new name", &p);
    p.send("\x04");
    p.wait_for("No, keep it", 1);
    p.send("\r");
    p.wait_for("ctrl+r rename", 3);
    p.send("\r");
    p.wait_for("Resumed · 1 model calls so far", 1);
    assert_eq!(p.raw().matches("\x1b[?1049l").count(), 0);
    assert!(original.exists());
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn thinking_picker_persists_the_choice_and_undo_in_a_new_session_does_not_touch_the_previous_session() {
    let fake = serve(vec![]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("/thinking\r");
    p.wait_for("nothing anywhere", 1);
    p.send("\x1b[B\r");
    p.wait_for("Reasoning summaries: full", 1);
    let data = freehand::util::read_json(&p.freehand_home.join("config.json")).unwrap();
    assert_eq!(data["show_thinking"], "full");
    p.send("/undo\r");
    p.wait_for("Nothing to undo in this session.", 1);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn persistent_on_the_command_line_does_not_carry_over_to_slash_new() {
    let fake = serve(vec![responses_text("ordinary")]);
    let args = ["--model", "gpt-6.3-astra", "--effort", "persistent"];
    let mut p = Pty::start_args(&fake.base, false, &args);
    p.wait_for("Ask anything", 1);
    let initial = freehand::util::read_json(&p.session_dir().join("config.json")).unwrap();
    assert_eq!(initial["reasoning_effort"], "persistent");
    p.send("/new\r");
    p.wait_input("New session", "Ask anything");
    p.send("check this\r");
    p.wait_input("Worked for", "Ask anything");
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests[0].body["model"], "gpt-6.3-astra");
    assert_eq!(requests[0].body["reasoning"]["effort"], "high");
    assert!(!requests[0].body["input"].to_string().contains("<persistent_mode>"));
}

#[test]
fn persistent_effort_is_an_explicit_session_choice() {
    let fake = serve(vec![responses_text("verified")]);
    let mut p = Pty::start_args(&fake.base, false, &["--model", "gpt-6.3-astra"]);
    p.wait_for("Ask anything", 1);
    p.send("/effort persistent\r");
    p.wait_for("Reasoning effort: persistent", 1);
    let config = p.session_dir().join("config.json");
    assert_eq!(freehand::util::read_json(&config).unwrap()["reasoning_effort"], "persistent");
    let defaults = freehand::util::read_json(&p.freehand_home.join("config.json")).unwrap();
    assert_ne!(defaults["reasoning_effort"], "persistent");
    p.send("check this\r");
    p.wait_input("Worked for", "Ask anything");
    p.send("/effort high\r");
    p.wait_for("Reasoning effort: high", 1);
    assert_eq!(freehand::util::read_json(&config).unwrap()["reasoning_effort"], "high");
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests[0].body["reasoning"]["effort"], "disabled");
    assert!(requests[0].body["input"].to_string().contains("<persistent_mode>"));
}

#[test]
fn effort_follows_the_service_and_an_older_session_cannot_rewrite_new_connection_defaults() {
    let fake = serve(vec![responses_text("done")]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    let home = &p.freehand_home;
    let settings = home.join("config.json");
    let mut data = freehand::util::read_json(&settings).unwrap();
    data["active_connection"] = json!("new");
    data["reasoning_effort"] = json!("max");
    data["connections"] = json!({"current":{"name":"local","config":{"api_base":fake.base},
        "models":["gpt-6.1-sol","think","fixed"]}});
    freehand::util::write_json(&settings, &data).unwrap();
    freehand::util::write_json(
        &home.join("models.json"),
        &json!({"efforts":{
            "127.0.0.1":{"think":"none high","fixed":"","gpt-6.1-sol":"low medium high"}
        }}),
    )
    .unwrap();
    p.send("/effort low\r");
    p.wait_for("Reasoning effort: low", 1);
    assert_eq!(freehand::util::read_json(&settings).unwrap()["reasoning_effort"], "max");
    p.send("/model\r");
    p.wait_for("Used for this session and new ones", 1);
    p.send("thin\r");
    p.wait_for("Model: think", 1);
    p.wait_for("Reasoning effort: low → on", 1);
    p.send("/effort off\r");
    p.wait_for("Reasoning effort: off", 1);
    let cfg = freehand::util::read_json(&p.session_dir().join("config.json")).unwrap();
    assert_eq!(cfg["reasoning_effort"], "none");
    p.send("/model fixed\r");
    p.wait_for("Model: fixed", 1);
    p.send("/effort\r");
    p.wait_for("The reasoning effort of fixed cannot be set.", 1);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn project_command_expands_for_the_model_and_preserves_what_was_typed_in_the_log() {
    let fake = serve(vec![responses_text("answer"), responses_text("literal")]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    let folder = p.work.join(".freehand/commands");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("greet.md"), "---\ndescription: a greeting\n---\nHello $ARGUMENTS").unwrap();
    let path = p.freehand_home.join("config.json");
    let mut cfg = freehand::util::read_json(&path).unwrap();
    cfg["hooks"] = json!({"post_turn":"cat >> events"});
    freehand::util::write_json(&path, &cfg).unwrap();
    p.send("/new\r");
    p.wait_input("New session", "Ask anything");
    p.send("/greett friend\r");
    p.wait_for("Did you mean /greet?", 1);
    assert!(fake.requests.lock().unwrap().is_empty());
    p.send("\x15/greet");
    p.wait_for("a greeting", 1);
    p.send(" my friend\r");
    p.wait_input("Worked for", "Ask anything");
    assert!(plain(&p.raw()).contains("› /greet my friend"));
    let events = std::fs::read_to_string(p.work.join("events")).unwrap();
    let event: serde_json::Value = serde_json::from_str(&events).unwrap();
    assert_eq!(event["event"], "post_turn");
    assert_eq!(event["status"], "replied");
    p.send(" /greet literal\r");
    p.wait_for("Worked for", 2);
    let calls = fake.requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(last_user_text(&calls[0]).ends_with("Hello my friend"));
    assert!(last_user_text(&calls[1]).ends_with("/greet literal"));
}

#[test]
fn a_reply_interrupted_in_mid_sentence_is_saved_once_for_the_next_turn() {
    let (release, wait) = mpsc::channel::<()>();
    let fake = serve(vec![
        Reply::Raw(Box::new(move |stream| {
            let body = sse(&[
                json!({"type": "response.output_text.delta", "delta": "  This is "}),
                json!({"type": "response.output_text.delta", "delta": "halfway done.  \n\n"}),
            ]);
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(format!("{head}{body}").as_bytes());
            let _ = stream.flush();
            let _ = wait.recv_timeout(WAIT);
        })),
        responses_text("next"),
    ]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("run\r");
    pty.wait_for("halfway done.", 1);
    pty.send("\x1b");
    pty.wait_input("Interrupted", "Ask anything");
    drop(release);
    let log = std::fs::read_to_string(pty.session_dir().join("log/journal.jsonl")).unwrap();
    assert_eq!(log.matches("This is halfway done.").count(), 1);
    assert!(log.find("halfway").unwrap() < log.find("\"kind\": \"interrupt\"").unwrap());
    pty.send("next please\r");
    pty.wait_for("Worked for", 1);
    let reqs = fake.requests.lock().unwrap();
    let items = reqs[1].body["input"].as_array().unwrap();
    let said: Vec<_> = items.iter().filter(|v| v["role"] == "assistant").collect();
    assert_eq!(said.len(), 1);
    assert_eq!(said[0]["content"][0], json!({"type":"output_text", "text":"This is halfway done."}));
}

#[test]
fn the_theme_changes_existing_lines_and_background_replies_do_not_go_into_the_input() {
    let fake = serve(vec![responses_text("got it")]);
    let mut p = Pty::truecolor(&fake.base);
    p.wait_for("Ask anything", 1);
    let before = p.raw().len();
    p.send("/theme light\r");
    p.wait_input("Theme: light", "Ask anything");
    assert!(p.raw()[before..].contains("\x1b[3;38;2;102;102;107mGive the model"));
    let path = p.freehand_home.join("config.json");
    assert_eq!(freehand::util::read_json(&path).unwrap()["theme"], "light");
    p.send("/theme\r");
    p.wait_for("follow terminal appearance", 1);
    p.send("\x1b[A\x1b[A\r");
    p.wait_input("Theme: auto", "Ask anything");
    assert!(p.raw().contains("\x1b]11;?\x1b\\"));
    let mark = p.raw().len();
    p.send("one \x0c");
    p.wait_for("› one ", 1);
    wait_until(|| p.raw()[mark..].contains("38;2;102;102;107mGive the model"), "retain light without a reply", &p);
    let mark = p.raw().len();
    p.send("\x1b]11;rgb:00/00/00\x07two");
    p.wait_for("› one two", 1);
    assert!(p.raw()[mark..].contains("38;2;156;156;161mGive the model"));
    let mark = p.raw().len();
    p.send("\x1b]11;rgb:ffff/ffff/ffff\x1b\\ three\r");
    wait_until(|| p.raw()[mark..].contains("38;2;102;102;107mGive the model"), "light from OSC 11", &p);
    p.wait_for("Worked for", 1);
    assert_eq!(freehand::util::read_json(&path).unwrap()["theme"], "auto");
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(last_user_text(&requests[0]).ends_with("one two three"));
}

#[test]
fn vim_mode_edits_before_submitting_and_the_choice_is_saved() {
    let fake = serve(vec![responses_text("done")]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("/vim\r");
    p.wait_input("Vim keys in the input", "Ask anything");
    let path = p.freehand_home.join("config.json");
    assert_eq!(freehand::util::read_json(&path).unwrap()["editor_mode"], "vim");
    p.send("hello world\x1b");
    p.wait_for("NORMAL", 1);
    p.send("0xxA!\r");
    p.wait_input("Worked for", "Ask anything");
    p.send("/vim off\r");
    p.wait_for("The usual keys", 1);
    assert_eq!(freehand::util::read_json(&path).unwrap()["editor_mode"], "emacs");
    let calls = fake.requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(last_user_text(&calls[0]).ends_with("llo world!"));
}

#[test]
fn session_export_defaults_to_html_and_honors_a_markdown_extension() {
    let fake = serve(vec![responses_text("All **done**.")]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("export this\r");
    p.wait_input("Worked for", "Ask anything");
    p.send("/export\r");
    p.wait_for(".html", 1);
    let name = p.session_dir().file_name().unwrap().to_string_lossy().into_owned();
    let html = p.work.join(format!("freehand-{name}.html"));
    wait_until(|| html.exists(), "exported HTML", &p);
    assert!(std::fs::read_to_string(html).unwrap().contains("All <strong>done</strong>."));
    p.send("/export notes.MARKDOWN\r");
    p.wait_for("Saved notes.MARKDOWN", 1);
    let md = std::fs::read_to_string(p.work.join("notes.MARKDOWN")).unwrap();
    assert!(md.contains("All **done**."));
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn mcp_picker_only_contacts_the_selected_server_and_shows_its_tools() {
    let fake = serve(vec![]);
    let mcp = serve(vec![
        Reply::Status(200, json!({"id":1,"result":{}}).to_string()),
        Reply::Status(202, String::new()),
        Reply::Status(
            200,
            json!({"id":2,"result":{
            "tools":[{"name":"read_file","description":"Read one file.\nMore information."}]}})
            .to_string(),
        ),
    ]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("/mcp\r");
    p.wait_for("No MCP servers.", 1);
    let path = p.freehand_home.join("config.json");
    let mut cfg = freehand::util::read_json(&path).unwrap();
    cfg["mcp_servers"] = json!({"localtest":{"url":mcp.base},"other":{"command":"not-chosen"}});
    freehand::util::write_json(&path, &cfg).unwrap();
    p.send("/mcp\r");
    p.wait_for("Enter asks a server for its tools", 1);
    assert!(mcp.requests.lock().unwrap().is_empty());
    p.send("localtest\r");
    p.wait_for("Read one file.", 1);
    assert!(!plain(&p.raw()).contains("More information."));
    assert!(fake.requests.lock().unwrap().is_empty());
    assert_eq!(mcp.requests.lock().unwrap().len(), 3);
}

#[test]
fn titles_picker_saves_codex_and_signed_out_chats_never_send_title_requests_to_the_chat_model() {
    let fake = serve(vec![responses_text("First reply"), responses_text("Second reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("/titles\r");
    pty.wait_for("GPT-6.2 Sol", 1);
    pty.send("\x1b[B\x1b[B\r");
    pty.wait_input("Sign in with ChatGPT", "Ask anything");
    let file = pty.freehand_home.join("config.json");
    assert_eq!(freehand::util::read_json(&file).unwrap()["session_titles"], "codex");
    pty.send("Fix the parser\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("How did you test it?\r");
    pty.wait_for("Second reply", 1);
    pty.wait_for("Worked for", 2);
    assert_eq!(freehand::session::info(&pty.session_dir()).unwrap().title, "Fix the parser");
    pty.send("/titles auto\r");
    pty.wait_input("Conversation titles: auto", "Ask anything");
    assert_eq!(freehand::util::read_json(&file).unwrap()["session_titles"], "auto");
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn the_first_successful_terminal_turn_names_the_conversation_once() {
    let fake = serve(vec![responses_text("Welcome."), responses_text("Greeting the model"), responses_text("Again.")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    let file = pty.freehand_home.join("config.json");
    let mut cfg = freehand::util::read_json(&file).unwrap();
    cfg.as_object_mut().unwrap().remove("session_titles");
    freehand::util::write_json(&file, &cfg).unwrap();
    pty.send("hello there\r");
    pty.wait_input("Worked for", "Ask anything");
    let dir = pty.session_dir();
    wait_until(|| freehand::session::info(&dir).is_some_and(|i| i.title == "Greeting the model"), "the title", &pty);
    pty.send("and then?\r");
    pty.wait_for("Worked for", 2);
    pty.wait_input("Worked for", "Ask anything");
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    assert_eq!(fake.requests.lock().unwrap().len(), 3);
}

#[test]
fn automatic_appearance_reports_do_not_interrupt_turns_or_consume_typed_keys() {
    let (first, send) = held("ok");
    let fake = serve(vec![first, responses_text("again")]);
    let mut p = Pty::truecolor(&fake.base);
    p.wait_for("Ask anything", 1);
    assert!(!p.raw().contains("\x1b[?2031$p"));
    p.send("/theme auto\r");
    p.wait_input("Theme: auto", "Ask anything");
    assert!(p.raw().contains("\x1b[?2031$p"));
    p.send("\x1b[?2031;2$y");
    wait_until(|| mode(&p.raw(), 2031) == Some(true), "appearance notifications enabled", &p);
    assert!(p.raw().contains("\x1b[?996n"));
    p.send("first\r");
    wait_until(|| !fake.requests.lock().unwrap().is_empty(), "the model is working", &p);
    let mark = p.raw().len();
    p.send("wait\x1b[?997;");
    std::thread::sleep(Duration::from_millis(290));
    p.send("2ning\x1b[?997;9n!");
    p.wait_for("› waiting!", 1);
    assert!(p.raw()[mark..].contains("38;2;102;102;107"));
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    send.send(()).unwrap();
    p.wait_for("Worked for", 1);
    p.send("\r");
    p.wait_for("Worked for", 2);
    assert!(last_user_text(&fake.requests.lock().unwrap()[1]).ends_with("waiting!"));
    p.send("/theme\r");
    p.wait_for("follow terminal appearance", 1);
    let mark = p.raw().len();
    p.send("\x1b[?997;1n");
    wait_until(|| p.raw()[mark..].contains("38;2;156;156;161"), "dark picker", &p);
    assert!(plain(&p.raw()[mark..]).contains("follow terminal appearance"));
    p.send("\x1b");
    p.wait_input("follow terminal appearance", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    assert_eq!(mode(&p.raw(), 2031), Some(false));
    assert_eq!(settings(&p.termios()), settings(&p.initial));
}

#[test]
fn a_manual_palette_ignores_late_reports_and_preserves_bracketed_text() {
    let server = serve(vec![responses_text("ok")]);
    let mut p = Pty::start(&server.base);
    p.wait_for("Ask anything", 1);
    p.send("\x1b[?997;2ndraft");
    p.wait_for("› draft", 1);
    p.send("\x1b[200~ paste\x1b[?997;1n\x1b[201~\r");
    p.wait_for("Worked for", 1);
    let requests = server.requests.lock().unwrap();
    assert!(last_user_text(&requests[0]).ends_with("draft paste\x1b[?997;1n"));
    assert_eq!(mode(&p.raw(), 2031), None);
}

#[test]
fn warn_at_eighty_five_percent_of_the_model_window_after_the_turn() {
    let response = |text: &str, n| {
        let mut usage = usage();
        usage["input_tokens"] = json!(n);
        Reply::Sse(reply_with_usage(text, usage))
    };
    let fake = serve(vec![response("first reply", 424_999), response("second reply", 425_000)]);
    let mut p = Pty::start_args(&fake.base, false, &["--model", "gpt-6.1-sol"]);
    p.wait_for("Ask anything", 1);
    p.send("below\r");
    p.wait_input("Worked for", "Ask anything");
    assert!(!plain(&p.raw()).contains("The context is "));
    p.send("threshold\r");
    p.wait_input("second reply", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    let raw = p.raw();
    let scrollback = plain(raw.rsplit_once("\x1b[?1049l").unwrap().1);
    assert_eq!(scrollback.matches("The context is 85% full.").count(), 1, "{scrollback}");
    assert!(scrollback.contains("The model sees this too and can trim its transcript"));
    assert!(!scrollback.contains('\x07'));
}

#[test]
fn model_picker_reuses_the_list_fetched_before_it_opens() {
    let fake = serve(vec![Reply::Status(200, json!({"data":[{"id":"warm-model"}]}).to_string())]);
    let options = json!({"provider":"anthropic", "api_key_env":"OPENAI_API_KEY"});
    let mut p = Pty::start_config(&fake.base, false, &[], options);
    p.wait_for("Ask anything", 1);
    wait_until(|| p.freehand_home.join("models.json").exists(), "background model list", &p);
    p.send("/model\r");
    p.wait_for("warm-model", 1);
    assert!(!plain(&p.raw()).contains("Listing the models"));
    p.send("\x1b");
    p.wait_input("warm-model", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/models?limit=1000");
    assert!(requests[0].header("authorization").is_none());
    assert!(requests[0].header("x-api-key").is_some());
}

#[test]
fn model_picker_waits_for_the_pending_request_without_blocking_startup_or_sending_a_second_one() {
    let (send, recv) = mpsc::channel();
    let fake = serve(vec![Reply::Raw(Box::new(move |stream| {
        let _ = recv.recv_timeout(WAIT);
        let data = json!({"data":[{"id":"slow-model"}]});
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{data}");
    }))]);
    let mut p = Pty::start_config(&fake.base, false, &[], json!({"auth":"none"}));
    p.wait_for("Ask anything", 1);
    wait_until(|| !fake.requests.lock().unwrap().is_empty(), "startup model request", &p);
    p.send("/model\r");
    p.wait_for("Listing the models", 1);
    send.send(()).unwrap();
    p.wait_for("slow-model", 1);
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/models");
    assert!(requests[0].header("authorization").is_none());
    assert!(!p.freehand_home.join("models.json").exists());
}

#[test]
fn model_picker_skips_background_discovery_for_the_connections_saved_list() {
    let fake = serve(vec![]);
    let options = json!({"auth":"none","connections":{"current":{
        "name":"saved", "config":{"api_base":fake.base,"auth":"none"}, "models":["saved-model"]}}});
    let mut p = Pty::start_config(&fake.base, false, &[], options);
    p.wait_for("Ask anything", 1);
    p.send("/model\r");
    p.wait_for("saved-model", 1);
    p.send("\x1b");
    p.wait_input("saved-model", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn model_picker_shows_synced_prices_behind_a_gateway_prefix_without_changing_the_id() {
    let fake = serve(vec![]);
    let model = "team-prod-new-model";
    let options = json!({"auth":"none","model":model,"connections":{"current":{
        "name":"saved","config":{"api_base":fake.base,"auth":"none"},"models":[model,"unknown"]}}});
    let mut p = Pty::start_config(&fake.base, false, &[], options);
    p.wait_for("Ask anything", 1);
    let cache = json!({"models":{"new-model":{"pricing":{
        "input":8e-6, "cached_input":4e-7, "cache_write":1e-5, "output":4e-5}}}});
    freehand::util::write_json(&p.freehand_home.join("models.json"), &cache).unwrap();
    p.send("/model\r");
    p.wait_for("unknown", 1);
    let screen = plain(&p.raw());
    assert!(screen.contains("Standard USD / 1M tokens"), "{screen}");
    assert!(screen.contains("in $8  read $0.4  write $10  out $40"), "{screen}");
    assert!(screen.contains("team-prod-new-model · current"), "{screen}");
    p.send("\x1b");
    p.wait_input("unknown", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn failed_background_discovery_is_quiet_and_the_picker_can_retry() {
    let (send, recv) = mpsc::channel();
    let fake = serve(vec![
        Reply::Raw(Box::new(move |stream| {
            let _ = recv.recv_timeout(WAIT);
            let _ = write!(stream, "HTTP/1.1 503 Error\r\nConnection: close\r\n\r\nprivate diagnostics");
        })),
        Reply::Status(200, json!({"data":[{"id":"recovered-list"}]}).to_string()),
    ]);
    let mut p = Pty::start_config(&fake.base, false, &[], json!({"auth":"none"}));
    p.wait_for("Ask anything", 1);
    wait_until(|| !fake.requests.lock().unwrap().is_empty(), "startup model request", &p);
    p.send("/model\r");
    p.wait_for("Listing the models", 1);
    send.send(()).unwrap();
    p.wait_input("could not list models", "Ask anything");
    assert!(!plain(&p.raw()).contains("private diagnostics"));
    p.send("/model\r");
    p.wait_for("recovered-list", 1);
    assert_eq!(fake.requests.lock().unwrap().len(), 2);
}

#[test]
fn control_o_follows_a_running_command_beyond_the_activity_tail() {
    let command = "printf 'start-%s\\n' first; while [ ! -f more ]; do sleep .05; done; \
        printf 'middle-%s\\n' newly-arrived; printf 'tail-%s\\n' 1 2 3 4 5 6; \
        for i in {1..200}; do [ -f finish ] && break; sleep .05; done";
    let fake = serve(vec![responses_call("growing", command), responses_text("end reply")]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    p.send("follow output\r");
    p.wait_for("start-first", 1);
    p.send("\x0f");
    p.wait_for("Showing every command", 1);
    std::fs::write(p.work.join("more"), "").unwrap();
    p.wait_for("tail-6", 1);
    let end = Instant::now() + Duration::from_secs(4);
    while !plain(&p.raw()).contains("middle-newly-arrived") && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let live = plain(&p.raw());
    std::fs::write(p.work.join("finish"), "").unwrap();
    p.wait_input("Worked for", "Ask anything");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    assert!(live.contains("middle-newly-arrived"), "only the four-line activity tail updated");
    let raw = p.raw();
    let after = plain(raw.rsplit_once("\x1b[?1049l").unwrap().1);
    assert_eq!(after.matches("middle-newly-arrived").count(), 1, "redrawing duplicated the result");
}

#[test]
fn the_log_uses_the_terminal_palette_before_the_input_area_maps_the_screen() {
    let fake = serve(vec![]);
    let mut p = Pty::start(&fake.base);
    p.wait_for("Ask anything", 1);
    assert!(p.raw().contains("38;5;45m⠒"), "Rich rounds the logo to cyan on a 256-color terminal");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
    assert!(p.raw().rsplit_once("\x1b[?1049l").unwrap().1.contains("38;5;45m⠒"));
}

#[test]
fn full_screen_uses_the_requested_color_depth_and_bold_accent_prompt() {
    let fake = serve(vec![]);
    for (env, prompt, dim) in [
        (vec![], "1;38;5;141m› ", "38;5;247mAsk anything"),
        (
            vec![("PROMPT_TOOLKIT_COLOR_DEPTH", "DEPTH_24_BIT")],
            "1;38;2;164;139;255m› ",
            "38;2;156;156;161mAsk anything",
        ),
        (vec![("PROMPT_TOOLKIT_COLOR_DEPTH", "DEPTH_4_BIT")], "1;37m› ", "90mAsk anything"),
        (vec![("PROMPT_TOOLKIT_COLOR_DEPTH", "DEPTH_24_BIT"), ("NO_COLOR", "1")], "1m› ", "Ask anything"),
    ] {
        let mut p = Pty::start_env(&fake.base, false, &[], json!({}), &env);
        p.wait_for("Ask anything", 1);
        let raw = p.raw();
        assert!(raw.contains(prompt), "wrong prompt style with {env:?}");
        assert!(raw.contains(dim), "wrong placeholder style with {env:?}");
        if env.len() == 2 {
            assert!(!raw.contains("38;") && !raw.contains("48;"));
        }
        p.send("\x04");
        assert_eq!(p.wait_exit(), 0);
    }
}

#[test]
fn a_herdr_pane_reopens_the_session_on_screen_after_new() {
    let fake = serve(vec![]);
    let mut pty = Pty::start_env(&fake.base, false, &[], json!({}), &[("OSC7577_TOKEN", "token")]);
    let commands = |pty: &Pty| -> Vec<String> {
        let report = Regex::new(r"\x1b\]7577;[^\x1b]*:argv=([^:\x1b]+):mac=").unwrap();
        report.captures_iter(&pty.raw()).map(|c| c[1].to_string()).collect()
    };
    wait_until(|| commands(&pty).len() == 1, "the first resume report", &pty);
    pty.wait_for("Ask anything", 1);
    pty.send("/new\r");
    pty.wait_for("New session", 1);
    wait_until(|| commands(&pty).len() == 2, "a resume report for the new session", &pty);
    let seen = commands(&pty);
    assert_ne!(seen[0], seen[1]);
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
}

#[test]
fn login_asks_how_a_cloud_service_is_signed_in_to_and_saves_no_key_for_an_aws_profile() {
    use std::os::unix::fs::PermissionsExt;
    let tools = tempfile::tempdir().unwrap();
    let (aws, log) = (tools.path().join("aws"), tools.path().join("aws.log"));
    let answer = r#"{"Version":1,"AccessKeyId":"AKIDMADEUP","SecretAccessKey":"made-up-secret"}"#;
    std::fs::write(&aws, format!("#!/bin/sh\necho \"$*\" >> '{}'\necho '{answer}'\n", log.display())).unwrap();
    std::fs::set_permissions(&aws, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", tools.path().display());
    let fake = serve(vec![]);
    let mut pty = Pty::start_env(&fake.base, false, &[], json!({}), &[("PATH", &path)]);
    pty.wait_for("Ask anything", 1);
    pty.send("/login\r");
    pty.wait_for("Another service", 1);
    pty.send("\x1b[B\x1b[B\x1b[B\r");
    pty.wait_for("Which service?", 1);
    pty.send("Amazon\r"); // typing narrows the list to the first Bedrock entry
    pty.wait_for("Amazon Bedrock region", 1);
    pty.send("\r");
    pty.wait_for("How are requests to Amazon Bedrock signed?", 1);
    pty.send("\r");
    pty.wait_for("AWS profile", 1);
    pty.send("\r");
    let config = || freehand::util::read_json(&pty.freehand_home.join("config.json")).unwrap();
    wait_until(|| config()["auth"] == "aws", "the saved sign-in", &pty);
    assert_eq!(config()["auth_source"], "default");
    assert_eq!(config()["api_base"], "https://bedrock-runtime.us-east-1.amazonaws.com/anthropic");
    assert!(std::fs::read_to_string(&log).unwrap().contains("--profile default"));
    let shown = plain(&pty.raw());
    assert!(!shown.contains("made-up-secret") && !config().to_string().contains("AKIDMADEUP"), "{shown}");
    assert!(!pty.freehand_home.join("auth.json").exists());
}

/// Another Freehand on the session *pty* has open: a real process, as a browser or a second terminal would be.
fn other_window(pty: &Pty, message: &str) -> Child {
    let id = pty.session_dir().file_name().unwrap().to_string_lossy().into_owned();
    Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args(["--resume", &id, "-p", message])
        .env_clear()
        .current_dir(&pty.work)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", pty.freehand_home.with_file_name("home"))
        .env("FREEHAND_HOME", &pty.freehand_home)
        .env("OPENAI_API_KEY", KEY)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Quit, and return the conversation as it was left on the screen: each line once, unlike the frames drawn before.
fn quit_and_read(pty: &mut Pty) -> String {
    pty.send("\x04");
    assert_eq!(pty.wait_exit(), 0);
    plain(pty.raw().rsplit("\x1b[?1049l").next().unwrap())
}

/// Each of *texts* is in *shown* once, in this order.
fn assert_once_in_order(shown: &str, texts: &[&str]) {
    let at: Vec<_> = texts
        .iter()
        .map(|text| {
            assert_eq!(shown.matches(text).count(), 1, "{text:?} once in:\n{shown}");
            shown.find(text)
        })
        .collect();
    assert!(at.is_sorted(), "{texts:?} in order in:\n{shown}");
}

#[test]
fn a_turn_from_another_window_appears_once_while_idle_and_keeps_the_draft() {
    let (theirs, release) = held("browser reply");
    let fake = serve(vec![responses_text("terminal reply"), theirs, responses_text("last reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("from terminal\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("!!echo local-only\r");
    pty.wait_input("      local-only", "Ask anything"); // keys pressed while a command runs are not kept
    pty.send("my draft");
    pty.wait_for("› my draft", 1);
    let mut other = other_window(&pty, "from browser");
    wait_until(|| fake.requests.lock().unwrap().len() == 2, "the other window's request", &pty);
    // a turn still running there is not drawn half done
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!plain(&pty.raw()).contains("from browser"), "{}", plain(&pty.raw()));
    release.send(()).unwrap();
    assert!(other.wait().unwrap().success());
    pty.wait_for("browser reply", 1);
    pty.send("\r"); // the draft is still in the input
    pty.wait_for("last reply", 1);
    pty.wait_input("last reply", "Ask anything");
    // the terminal's own turn is not taken for another window's
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(last_user_text(&fake.requests.lock().unwrap()[2]), "my draft");
    let shown = quit_and_read(&mut pty);
    let turns = ["› from terminal", "terminal reply", "› from browser", "browser reply", "› my draft", "last reply"];
    assert_once_in_order(&shown, &turns);
    assert_once_in_order(&shown, &["Continued in another window"]);
    assert!(shown.contains("local-only"), "what only this terminal showed stays: {shown}");
}

#[test]
fn a_turn_from_another_window_comes_before_what_is_sent_or_shared_right_after_it() {
    // on a pipe nothing is followed while idle, so only sending or sharing can catch up
    for (line, kept, mark) in [
        ("next question\r", "last reply", "last reply"),
        ("!echo shared-text\r", "shared-text", "The model will see this output"),
    ] {
        let replies = ["terminal reply", "browser reply", "last reply"];
        let fake = serve(replies.map(responses_text).into());
        let mut pty = Pty::start_with(&fake.base, true);
        wait_until(|| pty.termios().c_lflag & libc::ICANON == 0, "the input box", &pty);
        let journal = pty.session_dir().join("log/journal.jsonl");
        let saved = |text: &str| std::fs::read_to_string(&journal).is_ok_and(|rows| rows.contains(text));
        let raw_again = |pty: &Pty| wait_until(|| pty.termios().c_lflag & libc::ICANON == 0, "the input box", pty);
        pty.send("from terminal\r");
        wait_until(|| saved("terminal reply"), "the terminal's turn", &pty);
        std::thread::sleep(Duration::from_millis(500));
        raw_again(&pty);
        assert!(other_window(&pty, "from browser").wait().unwrap().success());
        pty.send(line);
        wait_until(|| saved(kept), kept, &pty);
        std::thread::sleep(Duration::from_millis(500));
        raw_again(&pty);
        pty.send("/quit\r");
        assert_eq!(pty.wait_exit(), 0);
        let shown = plain(&pty.stdout());
        let at = |text: &str| shown.rfind(text).unwrap_or_else(|| panic!("no {text:?} in:\n{shown}"));
        assert_eq!(shown.matches("browser reply").count(), 1, "{shown}");
        assert!(at("terminal reply") < at("from browser") && at("from browser") < at("browser reply"), "{shown}");
        assert!(at("browser reply") < at(mark), "{shown}");
    }
}

#[test]
fn a_chat_started_in_another_window_is_not_started_again_here() {
    let fake = serve(vec![responses_text("browser reply"), responses_text("terminal reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    assert!(other_window(&pty, "from browser").wait().unwrap().success());
    pty.wait_for("browser reply", 1);
    pty.send("from terminal\r");
    pty.wait_for("terminal reply", 1);
    pty.wait_input("terminal reply", "Ask anything");
    // the context block goes with a session's first message only
    assert_eq!(last_user_text(&fake.requests.lock().unwrap()[1]), "from terminal");
    assert_once_in_order(&quit_and_read(&mut pty), &["› from browser", "browser reply", "› from terminal"]);
}

#[test]
fn a_rewind_in_another_window_takes_its_messages_off_the_screen() {
    let fake = serve(vec![responses_text("first reply"), responses_text("second reply")]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    for (message, reply) in [("one", "first reply"), ("two", "second reply")] {
        pty.send(&format!("{message}\r"));
        pty.wait_for(reply, 1);
        pty.wait_input(reply, "Ask anything");
    }
    let row = freehand::pyjson::dumps(&json!({"kind": "rewind", "users": 1}));
    freehand::util::append_line(&pty.session_dir().join("log/journal.jsonl"), &row).unwrap();
    pty.wait_for("Changed in another window", 1);
    let shown = quit_and_read(&mut pty);
    assert_once_in_order(&shown, &["› one", "first reply"]);
    assert!(!shown.contains("second reply"), "{shown}");
}

#[test]
fn an_edit_shared_from_this_terminal_is_not_taken_for_another_window() {
    let fake = serve(vec![responses_text("terminal reply")]);
    let mut pty = Pty::start_env(&fake.base, false, &[], json!({}), &[("EDITOR", "sed -i.bak s/terminal/edited/")]);
    pty.wait_for("Ask anything", 1);
    pty.send("hello\r");
    pty.wait_input("Worked for", "Ask anything");
    pty.send("/context\r");
    pty.wait_for("Your edits are sent", 1);
    pty.send("!echo shared-text\r");
    pty.wait_for("The model will see this output", 1);
    std::thread::sleep(Duration::from_millis(2500));
    let shown = quit_and_read(&mut pty);
    assert_once_in_order(&shown, &["terminal reply", "You edited the context", "The model will see this output"]);
    assert!(!shown.contains("another window"), "{shown}");
}

#[test]
fn a_terminal_opened_while_another_window_works_shows_the_finished_turn_once() {
    let (theirs, release) = held("browser reply");
    let fake = serve(vec![responses_text("terminal reply"), theirs]);
    let mut pty = Pty::start(&fake.base);
    pty.wait_for("Ask anything", 1);
    pty.send("from terminal\r");
    pty.wait_input("Worked for", "Ask anything");
    let dir = pty.session_dir();
    let id = dir.file_name().unwrap().to_string_lossy().into_owned();
    let mut other = other_window(&pty, "from browser");
    wait_until(|| fake.requests.lock().unwrap().len() == 2, "the other window's request", &pty);
    pty.send(&format!("/resume {id}\r"));
    pty.wait_for("Resumed · ", 1);
    release.send(()).unwrap();
    assert!(other.wait().unwrap().success());
    pty.wait_for("browser reply", 1);
    std::thread::sleep(Duration::from_millis(2500));
    let shown = quit_and_read(&mut pty);
    assert_once_in_order(&shown, &["› from terminal", "terminal reply", "› from browser", "browser reply"]);
}

#[test]
fn a_question_is_answered_above_the_input_and_the_status_line_stays_with_the_person() {
    let questions = json!([{"title": "Which colour?", "options": ["Red", "Blue"]}, {"title": "What size?"}]);
    let fake =
        serve(vec![responses_ask("q1", json!({"wait": true, "questions": questions})), responses_text("Noted.")]);
    let status = json!({"status_line": {"command": "cat >/dev/null; echo my status"}});
    let mut pty = Pty::start_config(&fake.base, false, &[], status);
    pty.wait_for("for shortcuts", 1);
    pty.wait_for("my status", 1);
    pty.send("choose for me\r");
    pty.wait_for("Which colour?", 1);
    pty.wait_for("F2 returns to your message", 1);
    pty.send("\x1bOQ");
    pty.wait_for("F2 to answer", 1);
    pty.send("\x1bOQ2"); // choose the second answer by number
    pty.wait_for("What size?", 1);
    pty.send("Large\r");
    pty.wait_for("Review your answers", 1);
    pty.send("\r");
    pty.wait_for("Noted.", 1);
    let reqs = fake.requests.lock().unwrap();
    let sent = reqs[1].body["input"].to_string();
    assert!(sent.contains("Blue") && sent.contains("Large") && !sent.contains("my status"), "{sent}");
    drop(reqs);
    pty.wait_input("Noted.", "Ask anything");
    let shown = quit_and_read(&mut pty);
    assert_once_in_order(&shown, &["Asked 2 questions", "Which colour?", "Blue", "What size?", "Large", "Noted."]);
}
