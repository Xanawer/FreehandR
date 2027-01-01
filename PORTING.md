# Porting notes: Python Freehand → Rust

This crate is a port of the Python [Freehand](https://github.com/microsoft/FreeHand). This file records which
Python version it follows, how the files map, what is ported, and what is not.

## The upstream reference

| What | Value |
| --- | --- |
| Python repository | `https://github.com/microsoft/FreeHand`, git remote `upstream` |
| Local branch with the Python code | **`Upstream`** (tracks `upstream/main`) |
| Ported from commit | `07b98ccab6429f568f07a8393a47fa691001c66f` (2026-12-31, version 0.2.2) |

The `main` branch holds the Rust port, including the shared web assets, optional desktop shell and
Python adapters for the Copilot SDK and Harbor. Use `Upstream` to read the original and compare changes.

FreehandR adapts the [web interface](assets/web) for phone screens and touch keyboards. When updating
the bundled page, keep these changes and run the [mobile layout checks](docs/desktop.md#development).

To find the upstream changes that are not ported yet:

1. `git fetch upstream && git branch -f Upstream upstream/main`
2. `git log --oneline 07b98cc..Upstream -- src/freehand desktop`
3. `git diff 07b98cc Upstream -- src/freehand/runtime`
4. Port the changes, with tests (see [AGENTS.md](AGENTS.md)).
5. Put the new commit in the table above, in the same change.

To read a Python file without a checkout: `git show Upstream:src/freehand/runtime/agent.py`.

## Compatibility

Both programs use the same files. A session that one program writes, the other can list, resume, export and
trace. Both read the same sign-in and settings in `$FREEHAND_HOME` (default `~/.freehand`).

Persistent effort has two forms. Where `supports_persistent` is true upstream (GPT-6.3 Astra with an API key at
OpenAI's own address), the request, the clock tool and the deadline are upstream's. Everywhere else it is a FreehandR extension based on [Codex 0.177.3](https://github.com/openai/codex/tree/rust-v0.177.3/codex-rs).
The session saves `reasoning_effort` as `persistent`. The Responses request uses `disabled`, following
[Codex's effort mapping](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/protocol/src/openai_models/reasoning_effort.rs).
[FreehandR's runtime](src/runtime/persistent.rs) supplies the guidance, UTC clock and renewable deadline in
the request and trace. The saved prompt and editable transcript stay unchanged. Choose a standard effort
before continuing such a session in Python Freehand.

The JSON files are byte-identical to Python's `json.dumps`. [src/pyjson.rs](src/pyjson.rs) does this:

| File | Python call | Rust function |
| --- | --- | --- |
| `transcript.json`, `.state/meta.json`, `messages.json`, `config.json` in `$FREEHAND_HOME` | `json.dumps(v, indent=1, ensure_ascii=False)` | `pyjson::write_json` |
| `session.json`, a session's `config.json`, `auth.json` | `json.dumps(v, indent=1)` | `pyjson::write_json_ascii` |
| `log/journal.jsonl` lines | `json.dumps(v, ensure_ascii=False)` | `pyjson` unicode style |

This matters for three reasons:

1. `meta.json` keeps the SHA-256 of `transcript.json`. The runtime uses it to see that the model edited the file.
2. `$FREEHAND_HOME/trace/<session>/requests.jsonl` keeps a hash of each request. `freehand trace --verify` rebuilds
   each request and compares.
3. A person can switch between the Python and the Rust program on one session.

## Reproducing the compatibility checks

Build the Rust binary with `cargo build --locked --release`. Set `FREEHAND_PY` to the absolute path of the
upstream checkout at the commit above. Install the Python checkout with its `dev` and `vertex` extras
in its `.venv`. The terminal tests also need `tmux`. From the Rust checkout, run the following commands.

```sh
cargo test --locked
cargo test --release --locked
cargo test --locked --no-default-features
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --no-default-features -- -D warnings
python3 -B -m unittest tests/test_parity.py tests/test_local_dmg.py
"$FREEHAND_PY/.venv/bin/python" scripts/provider_parity.py
"$FREEHAND_PY/.venv/bin/python" scripts/service_parity.py
"$FREEHAND_PY/.venv/bin/python" scripts/session_handoff.py
"$FREEHAND_PY/.venv/bin/python" scripts/tui_parity.py
"$FREEHAND_PY/.venv/bin/python" scripts/renderer_cases.py | cmp - tests/data/renderer.json
"$FREEHAND_PY/.venv/bin/python" scripts/syntax_cases.py | cmp - tests/data/syntax.json
scripts/parity.sh "$HOME/.freehand"
```

- [Session comparison](scripts/parity.sh) runs both programs on fresh copies of one snapshot at the same
  path. It compares the entire session list, Markdown exports, trace verification output and exit statuses.
  It needs Bash, rsync and Perl. The snapshot includes only regular files from `sessions/` and `trace/`,
  excluding `auth.json` and `auth.lock`. Reports in the private directory printed at the end can contain
  conversation data. Remove that directory after inspection. Matching reports can include matching failures,
  for example when neither program can find a trace.
- [Session handoff](scripts/session_handoff.py) alternates programs twice in the same conversation, starting
  from each implementation. It uses upstream's local Responses, Chat Completions and Anthropic test servers.
  It resumes from a different directory, exercises Bash in the saved project and checks the conversation,
  MCP instructions, Markdown and HTML exports, request bodies and trace hashes. Install the upstream Anthropic
  dependency to run the Messages cases. With Python first on `PATH`, the script checks the Rust command
  in the MCP instructions against upstream and uses it to list tools, inspect a schema and run a local tool.
  Set `FREEHAND_RS_BIN` to the absolute path of the bundled executable to repeat the checks on an app.
  A separate test alternates the two local workbench services on a disposable profile and checks that
  delayed saves cannot overwrite a new draft or restore a deleted one.
- [Terminal comparison](scripts/tui_parity.py) sends the same keys to both programs in a private tmux server
  with a fake model. It compares visible text, foreground and background colors, emphasis, cursor position
  and terminal modes. It masks timestamps, identifiers, ports, versions and animation phases.
  [Renderer fixtures](scripts/renderer_cases.py) cover command headers, output
  excerpts, summaries, retries, images, context edits, interrupted or redirected turns, CJK text and narrow
  tables. [Syntax fixtures](scripts/syntax_cases.py) record the theme colors and emphasis of visible code.
- [Provider comparison](scripts/provider_parity.py) checks synthetic requests and transcript conversions
  across model families, streaming options, reasoning efforts, tools and images without contacting a provider.
  Edited transcripts mix image formats, missing files, cache markers and attachments inside tool results.
- [Service comparison](scripts/service_parity.py) uses temporary homes and generated values. It signs in
  with one program, checks status and signs out with the other, then repeats in reverse. It checks file
  permissions, configuration and invalid inputs. A loopback server compares model requests, error messages
  and cache updates.
- [Model-visible checks](AGENTS.md) compare `tool_specs("root")` and `DEFAULT_CONFIG` with
  `cargo run --locked -q --example dump_specs`. Use `cmp src/prompt.md "$FREEHAND_PY/src/freehand/prompt.md"`
  to check the base prompt. The MCP tests also examine the first request received by a local fake provider.

Earlier interoperability checks on 2026-12-07 confirmed that Python could list, start, export and verify a
Rust-created session. Its `transcript.json`, `meta.json`, `session.json` and `config.json` survived a Python
JSON round trip byte for byte. The transcript hash matched, and both programs rebuilt both requests.

### Changes after 0.2.2 through 2026-12-31

This sync covers the 33 upstream commits after `1554f25` through `07b98cc`. The upstream version remains 0.2.2.

- Gateways recognize Chat Completions families and support exact model IDs and prefix rules in
  [`gateway.model_providers`](README.md#routing-models-through-one-gateway). Synced prices prefer the
  exact ID, then the longest matching deployment suffix. The terminal shows standard prices in its model
  picker and preserves literal image labels in history.
- A separate turn in the web queue keeps its model, connection and reasoning effort. Editing that effort
  applies to one message. A pending connection switch waits for earlier messages to finish.
- Reloading recovers unsent drafts. When the event stream confirms delivery, a lost HTTP reply no longer
  restores that message to the composer. The browser also picks up edits from other tabs, shows pasted
  link addresses and searches long conversations in batches.
- Undo and worktree setup keep the session that requested them. The Git panel tracks the latest selection,
  keeps commit drafts, and accepts feedback from diff line numbers. The terminal restores clipped output on
  resize while retaining FreehandR's scrollback and rendering caches.
- Workbench preserves document proportions and saves rejected drafts in a separate recovery file so the
  window can still open. Git commit drafts survive reloads independently of upstream's update system.

Microsoft release checks, installation and automatic restart remain excluded. FreehandR keeps its own
branding, phone layout and distribution instructions.

The default and CLI-only suites passed 867 and 790 tests respectively. Both skipped the optional pxpipe
socket test. Clippy passed with warnings treated as errors. The prompt, tools and default configuration
matched Python, as did 1,214 provider cases, 53 setup cases and 32 model-list cases. Release builds passed
the conversation, MCP and workbench draft handoffs.

All 81 selected upstream UI checks passed with FreehandR's assets. A broader comparison against the
Python service found 33 failures that also reproduced with the previous assets, including differences
in branding, settings, project loading and scroll behavior. The Rust-backed tests cover chat switches,
draft recovery and short phone layouts. The browser queue was also checked against a local fake provider.

### Sync through 0.2.2 on 2026-12-30

This update covers the 52 commits after `7796539` through `1554f25`, including the fixes after the Python
0.2.2 release. Windows-specific changes remain outside the supported platforms.

- The runtime writes tool calls before starting them and checkpoints each result. A second reader avoids repairing a
  running turn. A full input window discards incomplete output while preserving billed usage and steering.
  Chat Completions accounts for OpenRouter's router fee and reported upstream charge when using a provider key.
- Persistent MCP processes share a project root or an explicit server folder. The Git panel pushes a new feature
  branch under its own name unless configured for upstream tracking. A confirmation also covers the tracking change.
- File restoration already reads the saved contents before modifying the working tree. The store now keeps a private
  pack for uncommitted objects the project could prune. Maintenance protects local copies still needed by live
  checkpoints and recovery references. A missing blob prevents restoration and leaves the checkpoint available.
- First sends use the displayed connection. Activity excludes scripted runs, which still count towards Usage.
  The web service keeps eight idle histories in memory, plus histories in use or holding unsaved state.
  A request retains its conversation through an `Arc`. A new event sequence forces a fresh snapshot after eviction.
- The terminal opens a question card after a pause, handles clicks and numbered choices, and reviews multiple
  answers. It recognizes true color, reads an image on an empty paste and opens web links from rendered replies.
  The browser keeps FreehandR's phone layout, incremental Markdown rendering and durable queue of returned messages.

The prompt, tool declarations and default configuration matched Python, as did 1,214 provider cases, 53 setup cases
and 32 model-list cases. Release-mode session handoff passed in both directions for Responses, Chat Completions
and Messages. The offline MCP and draft handoffs, mobile layout, streamed replies and Electron smoke tests passed.
The default suite passed 853 tests and the CLI-only suite passed 776. Both skipped the isolated pxpipe socket
test. Clippy passed with warnings treated as errors in both configurations. Local browser checks covered
Activity paging across 5,000 rows, notification controls, relative Markdown links and retry progress.

### Snapshots, rewind and web fixes after 0.2.1

Upstream #1200, #1206, #1210, #1211 and #1212 were ported after the checks below. The tests cover the file, turn, disk
and history limits, cleanup of shared stores, stores that the previous version made, rewinding during a slow
checkpoint, and HTTP 413. The rewind dialog and the reply links were checked in headless Chromium.

At this commit the debug build passed 820 tests, and the build without the native window 743. All 1,214 provider cases,
53 service setup cases and 32 model-list cases matched Python again, as did the prompt, the `bash` tool and the default
configuration. Session handoff passed with a release build: a debug build hashes its own executable too slowly for the
check that switches between the two background services.

### Verification on 2026-12-29

These checks used Rust 1.100.1, macOS on Apple Silicon and Python Freehand 0.2.1 at `7796539`. Local test
servers simulated the providers. No live provider, sign-in or billing was tested.

- The debug build passed 794 tests, and the build without the native window 717, and Clippy reported no warnings.
- All 1,214 provider cases, 53 service setup cases and 32 model-list cases matched. The prompt, the tool
  definitions, the question tool and the default configuration matched.
- Session handoff passed in both directions for all three providers, with the Markdown export and the HTML export
  apart from syntax colors.
- The bundled page was driven in headless Chromium against a fake model: questions, Try again, file changes, paged
  history, the model picker, the Git panel, settings and a phone-sized window.
- The 121 terminal captures all differ, at least in the FreehandR name. The larger differences that were inspected
  come from FreehandR’s own services, commands and mouse mode.

### Verification on 2026-12-13

These checks used Rust 1.100.1 and the Python reference above. Local test servers simulated the providers.
Live account sign-in, subscription limits and billing remain untested.

- On Apple Silicon, the default debug and release builds each passed 568 tests. All 50 full-screen tests
  passed in three additional release runs. The CLI-only build passed 529 tests on both macOS and ARM64
  Alpine Linux. Both macOS feature sets passed Clippy with warnings treated as errors.
- All 1,198 provider cases, 52 service setup cases, 32 model-list cases and 121 terminal captures matched.
  The renderer matched 20 plain text fixtures and 16 samples of syntax highlighting or plain code.
  The base prompt, root tool definitions, default configuration, 25 web assets, model catalog and icons
  matched upstream.
- Session handoff passed in both directions for all three providers with the standalone CLI and the
  executable in each Mac application. Switching workbench services preserved draft revisions and deletions.
  With a different installation first on `PATH`, all three Rust executables listed tools, inspected a schema
  and called a local tool through the MCP command in the first message.
- The native window started with an isolated home, initialized the activity database and quit normally.
  The packaged workbench opened the requested conversation, connected to its local service and released it
  on exit. Both apps passed signature and resource checks on a local disk image and after copying them
  to a separate folder. The native app found the adjacent workbench and resumed the selected session.
  These checks cover startup and handoff. Other desktop interactions still need manual testing.
- An offline Harbor trial ran the Linux executable as an unprivileged user in Docker. The verifier awarded
  a reward of 1.0. Token and cost reporting matched the simulated response.

## File map

| Python (`Upstream` branch) | Rust (`main` branch) |
| --- | --- |
| `src/freehand/runtime/agent.py` | [src/runtime/agent.rs](src/runtime/agent.rs) (loop, retries, notes, transcript edits); [src/runtime/images.rs](src/runtime/images.rs); [src/runtime/pricing.rs](src/runtime/pricing.rs) |
| `src/freehand/runtime/providers.py` | [src/runtime/providers/](src/runtime/providers): `mod.rs` (trait, shared code), `responses.rs`, `chat.rs`, `anthropic.rs`, `convert.rs` (transcript conversion between APIs) |
| `src/freehand/runtime/wsclient.py`, `providers.py` | [WebSocket transport](src/runtime/wsclient.rs), [connection and proxy](src/runtime/wsclient/connect.rs), [loopback tests](tests/steering.rs) |
| `src/freehand/runtime/copilot.py`, `copilot_bridge.py` | [SDK transport](src/runtime/copilot.rs), [embedded adapter](assets/copilot_bridge.py), [desktop sign-in](src/gui/copilot.rs) |
| `src/freehand/runtime/compaction.py` | [src/runtime/compaction.rs](src/runtime/compaction.rs) |
| `src/freehand/runtime/auth.py` | [sign-in and credentials](src/runtime/auth.rs), [Google ADC](src/runtime/auth/google.rs), [which credential signs a request](src/runtime/auth/method.rs) |
| `src/freehand/runtime/calltrace.py` | [src/runtime/calltrace.rs](src/runtime/calltrace.rs) |
| `src/freehand/runtime/progress.py` | [src/runtime/progress.rs](src/runtime/progress.rs) |
| `src/freehand/runtime/shellenv.py` | [src/runtime/shellenv.rs](src/runtime/shellenv.rs) |
| `urllib` calls in the runtime | [src/runtime/http.rs](src/runtime/http.rs) (`ureq`, cancellable streams) |
| `json.dumps` | [src/pyjson.rs](src/pyjson.rs) |
| small helpers (atomic writes, locks, time) | [src/util.rs](src/util.rs) |
| `src/freehand/modelmetadata.py`, `model-metadata.json` | [catalog](src/modelmetadata.rs), [bundled data](assets/model-metadata.json), [discovery](src/models.rs), [picker](src/repl/models.rs) |
| `src/freehand/hooks.py`, `usercommands.py` | [lifecycle hooks](src/hooks.rs), [slash commands](src/usercommands.rs) |
| `src/freehand/acp.py`, `acp_mcp.py`, `control.py` | [ACP](src/acp.rs), [frames](src/acp/wire.rs), [content and replay](src/acp/content.rs), [private connections](src/acp/broker.rs), [sessions](src/control.rs), [events](src/control/events.rs) |
| `src/freehand/mcp.py` | [client and results](src/mcp.rs), [stdio and HTTP](src/mcp/transport.rs), [persistent proxy](src/mcp/proxy.rs), [commands](src/mcp/command.rs), [terminal](src/repl/mcp.rs) |
| `src/freehand/mcp_oauth.py` | [sign-in to MCP servers](src/mcp/oauth.rs) |
| `src/freehand/questions.py` | [questions](src/questions.rs), [terminal card](src/tui/ask.rs), [page](src/web/live/ask.rs), [native form](src/chat/ask.rs) |
| `src/freehand/runtime/imagefiles.py` | [image snapshots](src/runtime/imagefiles.rs) |
| `HistoryIndex` in `src/freehand/control.py` | [paged history](src/control/history.rs) |
| `src/freehand/suggestions.py`, `session.auto_title` | [isolated model calls](src/background.rs), [shared per-turn cache](src/background/suggestion.rs), [browser delivery](src/web/live/suggestions.rs) and [native suggestions](src/chat/suggestion.rs) |
| `src/freehand/session.py`, `connections.py` | [sessions and profiles](src/session.rs), [connection routes](src/web/workbench/connections.rs) |
| `src/freehand/export.py` (timeline and HTML), `ui.py` (replay and recovery) | [timeline](src/export.rs), [HTML](src/export/html.rs), [styles](assets/export.css), [replay](src/render/replay.rs), [diff](src/render/diff.rs), [recovery](src/repl/recovery.rs), [copy](src/repl/clipboard.rs) |
| `src/freehand/snapshots.py` | [src/snapshots.rs](src/snapshots.rs), [bounded staging](src/snapshots/stage.rs), [borrowed objects](src/snapshots/borrowed.rs), [turn checkpoints](src/snapshots/turn.rs), [restore](src/snapshots/restore.rs) |
| `src/freehand/snapshot_gc.py` | [snapshot cleanup](src/snapshots/maintain.rs) |
| `src/freehand/integrations/harbor.py` | [Harbor host plugin](integrations/harbor.py), [Rust trial preparation](src/cli/harbor.rs) |
| `src/freehand/__main__.py`, `cli.py` | [entry point](src/main.rs), [commands](src/cli.rs), [maintenance](src/cli/maintenance.rs), [diagnostics](src/cli/check.rs) |
| `src/freehand/stats.py`, `limits.py` | [local reports](src/cli/stats.rs), [plan limits](src/web/workbench/limits.rs) |
| `src/freehand/meter.py` | [palette, context bar and animation](src/meter.rs) |
| `src/freehand/workbench.py`, `gitflow.py` | [workbench](src/web/workbench.rs), [Git](src/web/workbench/git.rs), [worktree workflow](src/web/workbench/git/flow.rs), [project scripts](src/web/workbench/scripts.rs) |
| `src/freehand/terminals.py`, `terminal_child.py` | [PTYs and shell processes](src/web/terminals.rs) |
| `src/freehand/html_preview.py` | [isolated preview service](src/web/preview.rs) |
| `src/freehand/ui.py` (`Renderer`, `JsonEvents`, `run_headless`, the REPL) | [src/render.rs](src/render.rs), [src/repl.rs](src/repl.rs), `run_headless` in [src/cli.rs](src/cli.rs) |
| `src/freehand/ui.py` (`Md`), `style.py` | [Markdown](src/markdown.rs), [syntax colors](src/markdown/syntax.rs), [line wrapping](src/rich.rs) |
| `src/freehand/tui.py` (the input between two rules, the footer, the `/` command menu, the `?` shortcuts, Ctrl-C twice to quit, the model picker) | [src/tui.rs](src/tui.rs), the alternate screen and input, [the scrollable log](src/tui/log.rs) and [navigation](src/tui/navigation.rs) |
| `src/freehand/brand.py` (the logo's f in braille, the name and the slogan in the welcome) | [src/tui.rs](src/tui.rs) (`banner_rows`) with the current palette |
| `src/freehand/tui.py` (questions, editors, history) and sign-in | [src/tui/modal.rs](src/tui/modal.rs), [src/tui/drafts.rs](src/tui/drafts.rs), [src/repl/setup.rs](src/repl/setup.rs) |
| `src/freehand/terminal_theme.py`, `style.py` | [terminal input](src/tui/reader.rs), [appearance notifications](src/tui/appearance.rs), [palettes](src/theme.rs), [palette conversion](src/tui/color.rs) |
| `src/freehand/inputs.py` | [src/inputs.rs](src/inputs.rs), [attachments](src/inputs/attachments.rs), [project history](src/inputs/history.rs), [shell](src/inputs/shell.rs) and [src/process.rs](src/process.rs) (bounded subprocesses) |
| `src/freehand/prompt.md` | [src/prompt.md](src/prompt.md) (the same text) |
| `desktop/` | [Electron shell](desktop/main.js), [Rust launcher](src/cli/workbench.rs), [build and smoke test](desktop/scripts) |
| `src/freehand/web/`, `server.py`, `daemon.py`, `workbench_state.py`, `control.py` | [bundled page](assets/web), [server](src/web.rs), [routes](src/web/routes.rs), [live sessions](src/web/live.rs), [recovery](src/web/live/recovery.rs), [documents](src/web/files/documents.rs), [isolated HTML](src/web/preview.rs), [background service](src/web/daemon.rs), [SQLite state](src/web/storage.rs) |
| Desktop window and shared project list | [src/gui/](src/gui): `mod.rs` (window, sidebar, dialogs, settings), `view.rs` (conversation, composer, model menu), `md.rs` (Markdown), `theme.rs`, `icons.rs`, [projects](src/projects.rs), [model names and icons](src/modelicons.rs), `jobs.rs` (`login`/`models` in a child process); [src/chat.rs](src/chat.rs) (one conversation on a thread) |
| `src/freehand/modelicons.py`, `model-icons.json`, `web/assets/logo-*.svg`, `welcome-tagline.svg` | `icon_for` in [src/modelicons.rs](src/modelicons.rs); [assets/](assets) (copied) |
| `tests/fakes.py`, `tests/fake_providers.py` | [tests/agent_flow.rs](tests/agent_flow.rs) (fake HTTP server) |

## What is ported

| Area | Status |
| --- | --- |
| The agent loop: one `bash` tool, status line, harness notes, `transcript.json` edits, repair of unanswered calls, cancel | ported |
| Providers: OpenAI Responses, Chat Completions (OpenRouter, DeepSeek, Kimi, Qwen, GLM, …), Anthropic Messages | ported, HTTP + SSE |
| Responses over WebSocket | Interactive OpenAI GPT-6 and later by default. `mid_turn_steering` can opt a session in or out. Accepted messages stay queued until a continuation carries them. Tool calls and images preserve queue order. A refused upgrade or exhausted stream retry budget switches to HTTP for the session. Headless runs use HTTP. |
| `request_user_input`, the model's questions to the person | ported for the terminal, the browser and the native app. ACP and headless runs do not offer it, as upstream. |
| Try again after a failed request | ported for the browser. The terminal has no such action upstream either. |
| Prompt cache refresh during long commands, resumable turns, rollback of rejected edits and summaries, local images kept as snapshots | ported |
| Fixed instructions as the first message for GPT-6.3 Astra at OpenAI, so the prompt cache covers them | ported. A Codex sign-in keeps the usual layout, because it uses another endpoint. |
| Retries, error messages, usage-limit handling, context-full handling, compaction (opt-in, and the last-resort fallback at the edge of the window) | ported |
| Call trace (`$FREEHAND_HOME/trace/<session>/`) and `freehand trace` with `--request` and `--verify` | ported |
| Model capabilities, reasoning effort per service, saved model lists, `models --sync` | ported, with the upstream catalog bundled for offline use |
| ChatGPT sign-in, API keys (`login`, `logout`, `status`), `models`, `skills` | ported |
| Resume replay, /copy and /copy code, /diff, /undo, Esc Esc rewind | ported, including recovery after an explicit overwrite |
| Per-turn file snapshots in a private Git repository, diffs and conflict-aware restore | ported for terminal, native app, web and ACP sessions |
| Sessions: create, list, resume, continue, fork, rename, delete, Markdown export | ported |
| GitHub Copilot | [Setup and sign-in](docs/copilot.md). The optional official Python SDK runs out of process. The Rust loop owns Bash, cancellation, the editable history and call trace. |
| Vertex AI and Vertex AI Claude | [Application Default Credentials](src/runtime/auth/google.rs) uses Google’s Rust SDK for refresh. `login vertex` and `login vertex-claude` save the project and route only. The existing Google sign-in stays outside Freehand. |
| AWS and Microsoft Entra accounts, key commands, bearer keys | Not in Python. The `auth` values `aws`, `azure`, `command` and `bearer` and the optional key `auth_source` (a profile, a tenant or a command) exist only here; Python sends no credential with a session or connection that uses them. `config.json` files without them are unchanged. [Sign-ins of other tools](src/runtime/auth/external.rs) run the AWS or Azure CLI or the command and keep the result in memory only. |
| Service names | [One table](src/services.rs) lists the services for every interface. `--provider` takes any of them with an address of its own by name; OpenAI and Anthropic keep the names of their APIs (`openai-responses`, `anthropic`). Saving a service's key also keeps a connection for it. |
| Headless mode `-p` and `--json` (schema 1) | The activity line and final status use the terminal palette on stderr. Auto checks OSC 11 once with terminal input and output. JSON and pipes skip the query. |
| Full-screen terminal | The conversation reflows on resize. The input stays active during a turn. Enter queues a message, ↑ withdraws it and Esc or Ctrl-C stops the turn. On exit the terminal keeps the conversation. |
| Live activity | Command preview, elapsed time, token counts, queue, context usage and the animated meter follow the current step. Ctrl+O expands command output. |
| Navigation | `?` shows shortcuts, `/help` lists commands, `/model` or Alt-P opens the picker and `/resume` can search, switch folders, rename or trash sessions. |
| ACP v1 (`freehand acp`) | Concurrent editor sessions over stdio, streaming and cancellation, load and replay, embedded context, images, private stdio and HTTP MCP brokers. Only names and the socket location persist. |
| MCP add/list/remove, paginated tools and calls, media results, stdio and Streamable HTTP, opt-in persistent process | ported. The model is told only the server names and how to reach the CLI through Bash. |
| Self-contained HTML session export, Markdown export | /export defaults to HTML, the CLI uses --html or an .html or .htm filename. Inline images are limited to 8 MB each. |
| Terminal palettes, OSC 11 and mode 2031 appearance detection, saved context bar, grouped /help and /skills, Vim input | [theme](src/theme.rs), [appearance](src/tui/appearance.rs), [normal mode](src/tui/vim.rs) |
| Project file and folder completion, dragged or typed image paths, Ctrl-V image paste, long paste placeholders, shared per-folder history, private shell commands (`!!`) | ported |
| Personal lifecycle hooks and Markdown commands, trusted project commands, built-in /init and /review, skill shortcuts | ported |
| Context block of the first message (environment, `AGENTS.md`/`CLAUDE.md`, skills), project trust | ported |
| Container mode (hidden `freehand run`, `$FREEHAND_SESSION`) | ported, including [Harbor benchmarks](docs/harbor.md) with a Rust executable inside the task |
| `freehand web`, `--json`, `--background` | The upstream page is bundled. Loopback HTTP, bearer authentication, scoped asset tickets, workbench state, projects and search, sessions, streamed turns, following work in another process, shell, message queues and steering, images, model and effort, context, checkpoints, undo, rewind, branch and export are available. |
| Linked documents, CSV and text preview, PDF, file actions, isolated HTML and static assets | Model-written pages use a separate loopback origin with sandboxed, folder-scoped grants. Downloads stay attachments. |
| Workbench files, session Trash, workspaces, file export and promotion, service health and local usage | [routes](src/web/workbench.rs), [folders](src/web/workbench/folders.rs). A session keeps its workspace until removed from Trash. Invalid settings can be backed up and reset. |
| Git status, history, staging, branches, worktrees, merge-back, remotes, pull requests, project scripts | [Git](src/web/workbench/git.rs), [header and workflow](src/web/workbench/git/flow.rs), [personal scripts](src/web/workbench/scripts.rs). Worktrees inherit the selected project's trust and appear under it. |
| Browser preferences, sign-in, skills, MCP, connection profiles and per-connection model lists | [settings](src/web/settings.rs), [validation](src/web/workbench/advanced.rs), [connections](src/web/workbench/connections.rs). Saving a profile does not contact the provider. A live check refreshes the picker cache and keeps the saved list. |
| Plan limits | [plan reader](src/web/workbench/limits.rs) asks the local Codex CLI for actual windows, with a one-minute cache. Browser errors omit third-party diagnostic text and raw npm output. |
| Integrated terminals | [POSIX PTYs](src/web/terminals.rs) support input, resizing, interruption and bounded scrollback. Each belongs to one session. Commands and output stay out of the transcript. |
| `stats`, `doctor`, `gc`, `update`, `check` | [usage reports](src/cli/stats.rs), [maintenance](src/cli/maintenance.rs), [live provider diagnostics](src/cli/check.rs). Cleanup skips locked sessions, locked snapshot repositories and linked directory trees. Update uses Homebrew for the cask and prints source or release instructions for other builds. |
| Session names and next-message suggestions | A separate request can name a conversation after its first exchange. `session_titles` set to `off` disables this. Both the browser and the desktop request suggestions only with `next_question` enabled. Tab and Right accept a suggestion into an empty draft. Esc dismisses it. A persisted attempt prevents repeat charges across windows and restarts. Neither operation changes the conversation or its usage. |
| Desktop attachments and local images | [Drafts](src/chat/draft.rs) and [native viewer](src/gui/media.rs). Select files, drop, Shift-drop paths or paste an image. New desktop sessions include the upstream display note. Queued images are saved on delivery and replay follows rewinds. |
| Desktop equations | [Native TeX](src/gui/math.rs) follows the browser's delimiter rules, including tables and multi-line displays. The app renders locally with STIX Two Math. Click an equation to copy its source. Unsupported or unusually large formulas stay readable as TeX. The browser uses upstream MathML, so spacing and command coverage can differ. |
| Desktop search and export | [Search](src/gui/find.rs) with Ctrl or Cmd+K finds sessions, projects, actions and archived conversations. Both UIs search the same active messages and replies, excluding tool output. The session menu restores archives and exports HTML or Markdown. A fork under a reply keeps only the turns through that answer. The session menu forks the entire conversation. |
| Desktop activity | [Activity](src/gui/activity.rs) shows running sessions, failures, sessions that need review and past activity, including other processes. Review times share the browser's SQLite store. Only turns started by this window can be stopped here. |
| Desktop rewind | [Message actions](src/gui/rewind.rs) copy the message or go back to before it. Restore the conversation, files or both. A conversation rewind returns the message and available images to the draft. Conflicts disable the file choice. |
| Desktop details | [Changes and Context](src/gui/details.rs) compare the last message with the current folder or a completed turn with its saved end. Select one file, copy a patch, add review feedback to the draft, wrap long lines or inspect transcript previews. A confirmed [restore](src/chat/recovery.rs) checks the diff, other sessions and the files again. A whole turn uses the merge-aware restore plan. Reverting a single file explicitly restores its earlier contents. |
| Desktop interface | `freehand app`, a native egui window with the same look: sidebar of projects (pin, rename, archive, delete, fork), conversation with Markdown and the model's steps, composer with model and effort menu, settings (theme, thinking, progress updates, optional next questions, titles and sign-in). Settings keys `web_theme`, `show_thinking`, `web_projects` are shared with Python |

## Desktop builds

The native egui app and the optional [desktop workbench](docs/desktop.md) use the same Rust executable.
Use **Open in workbench** on a conversation to access the upstream panels, including Git worktrees, project
scripts, terminals and document previews. `freehand web` provides the panels in a browser. The workbench
packages the upstream Electron shell separately and shares its keyboard shortcuts, notifications, drafts
and recovery behavior. The local build has no Microsoft release feed, automatic updater or installer.
A busy older service keeps its turns and terminals until idle. If shutdown is refused, a second service
will not start.

## Terminal behavior

The terminal uses crossterm and terminput. The shared `mouse` setting controls wheel scrolling and drag-to-copy.
`/mouse off` restores terminal selection. Ctrl+F searches the log. Page Up, Page Down, End and Alt/Ctrl
arrows navigate it. Ctrl+O expands grouped shell commands and follows their output as it arrives.
The `@` menu respects Git ignores. `/status`, `/usage`, `/copy` and `/diff` work while a turn runs. A local
shell command shows live output and Esc or Ctrl-C stops just that command. Prefix it with `!!` to keep it local.

`/theme auto` queries the terminal on entry, resize and explicit refresh. Terminals supporting mode 2031 can
also report appearance changes while a picker is open. Exit restores the original terminal mode.
`PROMPT_TOOLKIT_COLOR_DEPTH` accepts `DEPTH_1_BIT`, `DEPTH_4_BIT`, `DEPTH_8_BIT` and `DEPTH_24_BIT`.
A nonempty `NO_COLOR` overrides the color depth. Otherwise, without an explicit depth, `COLORTERM=truecolor` or
`COLORTERM=24bit` selects the full palette. The answer shortcut defaults to F2 and can be set with `keys.answer`.
An SSH session shows the web address instead of asking a browser on the remote host to open it.

`/model` uses the connection’s saved list when available. Otherwise the terminal starts discovery in the
background and shares the request with the picker. For the official ChatGPT plan, a catalog older than
24 hours can update the automatic context window between turns. An explicit window or a change to the
connection or model takes precedence over a delayed response.

The terminal warns at 85% context usage. After a turn of at least 30 seconds, the default notification
is a bell. Set `notify` to `off` to silence it or `system` for a macOS notification.

Interrupting a response saves the streamed text under the session lock. The desktop window returns undelivered
messages to the draft on Stop. After a normal reply, remaining messages start the next turn. A branch copies
regular command output files so replay survives moving the original to trash. HTML export escapes literal
HTML and omits images reached through symbolic links or viewed outside the project.

## Not ported from 0.1.6 to 0.2.2

- **Going back when the API refuses an edit made while the session was closed** (`1ebb285`, #623). FreehandR takes such
  an edit up when it opens the session, as before. Together with a rewind or a crash, a port of it could lose messages.
- **Windows.** `osutil.py`, `winpty.py`, `safepath.py`'s junction checks, `install.ps1`, the Windows parts of the
  desktop shell and `docs/windows.md`. FreehandR builds for macOS and Linux.
- **Automatic updates.** `managed.py`, `pip_updates.py`, `updates.py`, `tool_updates.py`, `freehand update --rollback`
  and the desktop's `background-updates.js`. They install Microsoft's Python releases.
- **The search index** (`session_search.py`). Search reads the journals directly.
- **Resizing large images in the terminal** (`attachments.py`). The browser resizes them before sending. The terminal
  and the native app refuse an image over the limit and say so.
- **Tabs per connection in the terminal model picker.** Models on other connections appear below the
  current connection's list. The picker retains the readable name alongside the model ID.
- **Completion of a skill's name in the middle of a message.** A skill named there is still used.
- **The daily check for a newer release** in the terminal, for the same reason as automatic updates.
- **Syntax colors in exported HTML.** Code blocks keep their language label.

## Known differences

- **Additional protections in the Rust port.** Undo leaves what the person did to files while a question
  waited: `snapshots.json` gets a `pauses` list for such a turn, which Python ignores. A damaged transcript keeps the
  message sent after an edit. A failed request that another window went past is not sent again. Unsent messages stay in
  `.state/returns.json` until a draft with them is saved. A push or pull
  request is confirmed with its branch, destination and address, and refused if one of them changes. A branch that
  follows the base branch cannot be pushed into it for a pull request.
- **Images in replies.** Math or code in an image's description or path stays plain text there. Upstream puts its markup
  into the attribute, which breaks the image.
- **Cleanup of missing projects.** `freehand gc` keeps the undo data of a folder under `/Volumes`, `/media`, `/mnt` and
  the like: its disk may only be unplugged.
- **A file ignored later.** Once in a snapshot it stays covered, as in Git and in Python. Leaving it out halfway through
  a turn would let an undo overwrite it.
- **Interface languages.** The packs are upstream's. A text that differs from upstream's only in the program's name
  uses its translation. Text that only FreehandR has is in English and Simplified Chinese.
- **Snapshot staging.** Both versions read each changed file once, within the same limits. Python copies the files
  under their own names and runs `git add`. Rust hashes numbered copies and writes the index entries itself, so names
  that differ only in case stay apart. Rust also refreshes the index first, so unchanged files are not read each turn.
  A store can be shared by both.
- **Snapshot cleanup.** Rust skips a store that has a link anywhere in it, or a session that is linked or cannot be
  read. It keeps what a running turn needs for any time, and what an overwrite replaced for 30 days, under
  `refs/freehand-recovery/`.

1. Vim input covers insert and normal modes, counts, named registers, word and line operations and undo.
   Some prompt_toolkit bindings differ. Rust also reports a panic and its location after leaving the screen.
2. A reply that a service sends whole (without text deltas) is printed once at the end of the turn
   (`Renderer::finish_reply`).
3. The Rust program reports its own release in its banner and `--version`, for example `Freehand 0.2.2-r1 (Rust)`
   (see [AGENTS.md](AGENTS.md)). `meta.json` keeps `"version": "0.2.2"`, as in Python.
4. The renderer removes the 8-bit terminal controls (U+0080 to U+009F) too; the Python `ui.clean` removes only the
   7-bit ones.
5. A message stopped before the session takes it (the first of a turn, or queued ones that were to start the next
   step) goes back into the input with a "Not sent" line, and a new session's first-message context goes with the
   next message the session takes. Python (`Session.send`, `return_pending`) loses both in that short window.
   When the model gets a `!command`'s output, the queued messages on screen stay as they are; Python's
   `Session.observe` drops the oldest one, so a message typed at that moment can vanish from sight while still
   waiting to be sent.
6. A bash call that a stop cuts off (or a turn that breaks off) is over: the next turn's activity line says what
   that turn does. Python's `Renderer.interrupted` keeps the call, so its activity line says "Running" through the
   next turn until another command ends. Quitting while a turn's end waits for the context bar's slam cuts the
   slam short and prints its line at once; Python waits for the slam to play out first.
7. The Rust CLI uses Clap. Invalid invocations such as a missing option value can produce different usage
   text on stderr. Both programs exit with status 2 in these cases.
8. The terminal uses syntect and the two-face syntax definitions. Python uses Pygments, so the colors
   of individual tokens can differ. Unrecognized languages and very large or deeply nested code blocks
   fall back to plain text. Resizing the terminal reuses the parsed reply.
9. [RTK and PXPipe](README.md#rtk-and-pxpipe) are optional FreehandR integrations. Both default to off.
   Their [preferences](src/runtime/tuning.rs) are separate from the shared Python and session configs.
   [RTK](src/runtime/rtk.rs) filters the returned Bash text after capture. [PXPipe](src/runtime/providers/responses/pxpipe.rs)
   compacts exit and timing lines on the outgoing Responses request, not in the transcript.
   [Local helper statistics](src/runtime/telemetry.rs) and [proof references](src/runtime/telemetry/proof.rs)
   live in a private SQLite file. Verification uses the bundled `o200k_base` tokenizer and reads the session’s
   logs and call trace without changing their format. See [Check token savings](README.md#check-token-savings).
