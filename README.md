<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-on-dark.svg">
    <img src="assets/logo-on-light.svg" width="416" alt="FreehandR">
  </picture>
</h1>

<p align="center">
  <strong>A coding agent written in Rust</strong><br>
  Start a session in your terminal and pick it up in the desktop app or your browser.
</p>

<p align="center">
  <a href="#install-a-release">Install</a> ·
  <a href="#run-this-checkout">Build</a> ·
  <a href="#sign-in">Sign in</a> ·
  <a href="#use">Usage</a> ·
  <a href="#windows-and-editors">Editors</a>
</p>

<p align="center">
  <a href="https://xanawer.github.io/FreehandR-releases/demo/">
    <picture>
      <source media="(prefers-reduced-motion: reduce) and (prefers-color-scheme: dark)"
              srcset="docs/github/browser-dark.png">
      <source media="(prefers-reduced-motion: reduce)" srcset="docs/github/browser-light.png">
      <img src="docs/github/demo.webp" width="1120"
           alt="One FreehandR session: diagnose a bug in the terminal, fix it in the Mac app and test it in the browser.">
    </picture>
  </a><br>
  <a href="https://xanawer.github.io/FreehandR-releases/demo/">Watch in HD with playback controls and transcript</a>
</p>

FreehandR builds on the [Rust port](https://github.com/shchahrykovich/FreeHand-Rust) of
[Microsoft FreeHand](https://github.com/microsoft/FreeHand). The model gets a short prompt, a `bash` tool
and the ability to edit its transcript. Interactive sessions can also ask you questions. The Rust CLI,
terminal, native window and browser interface share sessions and settings with Python Freehand 0.2.2. [Porting notes](PORTING.md) track the exact upstream
commit and the remaining differences. [Compare CLI benchmarks](#cli-benchmarks).

> **Freehand runs shell commands with your permissions, without a sandbox or a confirmation step.**
> By default, the model's `bash` commands inherit environment variables that may contain credentials.
> Set `"shell_environment_policy": {"inherit": "core"}` in `config.json` to limit what they inherit.
> This does not restrict access to files or the network.
> Use a container or a VM for projects you do not trust. Only enable hooks, skills and MCP servers you trust.

## Install a release

See the [download page](https://xanawer.github.io/FreehandR-releases/) or choose a version from
[public releases](https://github.com/Xanawer/FreehandR-releases/releases). You don't need access to the source
repository. Download the installer **and `SHA256SUMS` from the same release** to a fresh folder, then follow the
verification and installation commands in that release's notes. If your platform isn't listed, see
[Run this checkout](#run-this-checkout).

- **Linux x86-64** (glibc 2.35+): the `.tar.gz` contains `freehandr` for the terminal, ACP and local browser.
  Install it in `~/.local/bin` and ensure that directory is on your `PATH`.
- **macOS 13+ on Apple Silicon**: for versions with a signed `.dmg`, drag `FreehandR.app` to Applications.
  The CLI is `/Applications/FreehandR.app/Contents/MacOS/freehand`. The workbench is separate.

For an older build, select its version rather than **Latest**. Quit the app and back up `~/.freehand` before
replacing an installation. Release builds use `update` to show the download page, not to rebuild `main`.

## Run this checkout

Use Rust 1.96 or newer for the default build with the native window. The smaller build without the window
requires Rust 1.95 or newer and includes the command-line and web interfaces. Both work without a Python
installation of Freehand.

```sh
cargo build --release --locked
./target/release/freehand --version
./target/release/freehand doctor
```

Use the full path to the binary above in place of `freehand` below to keep an existing installation on your
PATH. To try it with an empty profile, set `export FREEHAND_HOME="$(mktemp -d)"` in a separate shell before
starting it. Keep that directory if you want to keep the new sessions and settings.

```sh
# CLI, terminal, ACP and web without the native window
cargo build --release --locked --no-default-features
# Optional installation in ~/.cargo/bin
cargo install --locked --path .
```

The default build has been tested on Apple Silicon macOS. The build without the native window has also been
tested on ARM64 Linux with musl. [GitHub Copilot](docs/copilot.md) uses the official SDK through a Python
adapter. [Harbor](docs/harbor.md) uses Python on the benchmark host. The optional
[desktop workbench](docs/desktop.md) uses Node.js and Electron.

## Install FreehandR on macOS

On an Apple Silicon Mac, build the native window and copy it into your Applications folder.
The optional [desktop workbench](docs/desktop.md) can sit alongside it.

```sh
scripts/build-app.sh
mkdir -p "$HOME/Applications" "$HOME/.local/bin"
ditto build/FreehandR.app "$HOME/Applications/FreehandR.app"
install -m 755 scripts/freehandr "$HOME/.local/bin/freehandr"
open "$HOME/Applications/FreehandR.app"
```

With `~/.local/bin` on your PATH, use `freehandr` in place of `freehand` in the examples below.
The launcher preserves an existing `freehand` installation. Both use the same sign-in, provider defaults
and sessions in `~/.freehand` unless you set `FREEHAND_HOME`.

In the native app, click the model name, then **Switch connection** to browse saved providers. Or type a
provider name or model ID to search across saved lists. Picking a different connection keeps an unsent new
chat's draft. In an existing conversation, confirm **Switch in this chat** to keep the conversation, draft and
folder. Your next message shares the conversation history, including tool results and images, with that provider.
Choose **New chat** instead to start without that history.

You can pick a model while a reply is running. The current turn finishes on its original model, then your choice
takes effect. Pick the current model again to cancel the pending switch.

Click a star to pin a model to the top of its connection's list. Choosing a model does not change your default.
To change the default provider and model for future chats, start a new chat, pick a connection, and click
**Set default** beside the model. **Refresh the list** checks only the current connection.

### Get fixes from `main`

After the one-time install above, run these commands from any directory. If your app predates the
updater, repeat the install once from a checkout that includes it.

```sh
freehandr update --check   # compare the installed commit with Xanawer/FreehandR main
freehandr update           # update the native app and the CLI it contains
freehandr update --all     # also rebuild the installed Workbench and T3 Code provider
```

Push fixes to `main` as usual. No release, tag or version bump is needed. Updates use your Git access
to `https://github.com/Xanawer/FreehandR.git` and the same Rust and Mac build tools as the initial install.
They build in a temporary clone, not your working checkout. A failed build leaves the installed apps alone.
Restart open apps and provider sessions after updating. Your settings, sign-in and sessions stay in place.

`--all` rebuilds companions even if the native app is current. It looks for `~/Applications/Freehand Workbench.app`
(requires Node.js 22.12+ and npm) and the `freehandr-acp` launcher in `~/.local/share/freehandr-t3/bin`.
Only the provider executable changes, not the launcher or its profile. Homebrew installations still use Homebrew.

## Sign in

```bash
freehand login --default         # sign in through the browser and use ChatGPT for new sessions
freehand login openai            # or save an API key: openai, anthropic, openrouter, deepseek, gemini, ...
freehand status                  # what is signed in
```

An API key in the environment also works, for example `OPENAI_API_KEY` or `ANTHROPIC_API_KEY`.
These two are sent only to OpenAI's and Anthropic's own addresses. With an `--api-base` of your own (a gateway, a
proxy, a local server) no key is sent unless `--api-key-env` (or `api_key_env` in `config.json`) names one.

### Codex and Claude OAuth

Choose **Continue with Codex** or **Continue with Claude** in `/login`. In Workbench, open **Settings → Models →
Add a connection**. In the native app, look under **Subscription sign-in**. You can also sign in from the terminal:

```sh
freehand login codex --default    # same as: freehand login --provider openai --default
freehand login claude --default   # same as: freehand login --provider claude --default
```

`--default` selects the account for new sessions. Omit it to keep an existing default. Use `freehand --provider codex`
or `freehand --provider claude` for one new session. `freehand models --provider claude` lists the account's models.
The original `freehand login` still uses Freehand's ChatGPT sign-in. **`login openai` and `login anthropic` still
save API keys**; `login --provider openai` and `login --provider anthropic` start OAuth instead.

For SSH or a machine without a browser, add `--no-browser`. Open the printed link on your own device. For Codex,
paste the full `localhost` callback URL from the address bar, even if the page cannot load. For Claude, paste the
code from the provider. Use only the hidden sign-in prompt, not the chat or shell command line.

FreehandR stores each sign-in separately in `auth.json` and refreshes it automatically. It does not read credentials
from other apps. These connections use the provider's own endpoint, never a gateway or a fallback API key.
Access depends on your account and the provider's OAuth permissions. `freehand logout codex` and
`freehand logout claude` remove the local sign-in. To revoke access, use the provider's account settings.

### AWS, Azure and Google accounts

Amazon Bedrock, Azure OpenAI, Claude in Microsoft Foundry and Vertex AI can use the account you already have
instead of an API key:

```sh
freehand login bedrock --auth aws                 # the environment's AWS credentials, or the default profile
freehand login bedrock --profile work --region eu-west-1
freehand login azure --auth azure --resource NAME --deployment NAME
freehand login azure-claude --tenant TENANT --resource NAME --deployment NAME
freehand login vertex --project PROJECT           # Google Application Default Credentials
freehand --provider bedrock                       # use a saved service for one session
```

- **AWS**: `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` if set, otherwise the AWS CLI, which also covers SSO,
  assumed roles and `credential_process`. Freehand signs a short-term Bedrock token with them on your computer.
  `bedrock-openai` is Bedrock's OpenAI-compatible API.
- **Azure**: an app registration if `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and `AZURE_CLIENT_SECRET` (or
  `AZURE_FEDERATED_TOKEN_FILE`) are set, otherwise the Azure CLI after `az login`.

`login` checks that it can get a credential before it saves anything, not that the account may use the model:
`freehand check --provider bedrock` sends a small live request for that. Freehand saves only the profile or tenant
name, never a cloud credential, and sends the token only to that cloud's own addresses. It never picks a cloud account by itself: you
choose it here, in `/login`, or in Workbench under **Settings → Models**. An API key still works for Bedrock and
Azure: leave out `--auth`.

### Password managers and gateways

`--key-command` runs a shell command for the key when one is needed, so that the key is never saved:

```sh
freehand login openai --key-command 'op read op://work/openai/key'
freehand login anthropic --key-command 'vault kv get -field=key secret/anthropic' --default
```

The command prints the key and nothing else. Its answer is kept in memory for five minutes, and the command runs
again if the service refuses the key. Only the terminal and `config.json` can set or change a command, not Workbench.

For a gateway, name its address and how it takes its key in `~/.freehand/config.json`:

```json
{
 "provider": "anthropic",
 "api_base": "https://gateway.example.com",
 "auth": "bearer",
 "api_key_env": "GATEWAY_KEY"
}
```

Save the key with `freehand login --key-env GATEWAY_KEY`, or set the variable. These are the values of `auth`:

| `auth` | What signs a request |
| --- | --- |
| `auto` (default) | ChatGPT sign-in where it applies, otherwise the API key |
| `chatgpt` | the ChatGPT sign-in only |
| `api_key` | an API key only, in the header the API expects |
| `bearer` | an API key as `Authorization: Bearer`, for Anthropic-style gateways that take only that |
| `command` | the key that the shell command in `auth_source` prints |
| `aws` | an AWS account; `auth_source` names the profile |
| `azure` | a Microsoft Entra account; `auth_source` names the tenant |
| `google` | Google Application Default Credentials |
| `none` | nothing, for a local server |

### Routing models through one gateway

For a gateway serving multiple APIs, set `gateway` in `~/.freehand/config.json`. In Workbench, enter the
inner object in **Gateway (JSON)**. This example sends `private-large` to Responses, other `private-` models
to Chat Completions and `team-writer` to Anthropic Messages.

```json
{
  "gateway": {
    "api_base": "http://127.0.0.1:4000/v1",
    "api_key_env": "GATEWAY_KEY",
    "model_providers": {
      "private-*": "openai-chat",
      "private-large": "openai-responses",
      "team-writer": "anthropic"
    }
  }
}
```

Rules match the case-sensitive model ID in the picker before account pinning. An exact match wins,
followed by the longest matching prefix ending in `*`. Use `*` alone to set a fallback for all other IDs.
New sessions use the latest rules. Existing sessions keep their saved gateway settings.

Without a matching rule, Claude uses Messages at `anthropic_api_base` or the base without its final `/v1`.
Gemini, DeepSeek, Kimi, Moonshot, Qwen, QwQ, GLM, ChatGLM, MiniMax, Grok, GPT-OSS, Llama, Gemma, Phi and
the Mistral family use Chat Completions. Other models use Responses. Both OpenAI APIs use `api_base` as given.

### Abliteration AI

Add an **Abliteration AI** API key in Settings or use the terminal. The preset uses
`https://api.abliteration.ai/v1` and reads `ABLITERATION_API_KEY` from the environment or the saved key.

```sh
freehand login abliteration              # enter the key at the hidden prompt
freehand models --provider abliteration  # list models without sending a prompt
freehand --provider abliteration         # use the saved profile for one session
```

### OpenCode Go

Choose **Continue with OpenCode Go** in `/login`, **OpenCode Go** under **Settings → Models → Add a connection**
in Workbench, or **OpenCode Go** under **Subscription sign-in** in the native app. In the terminal:

```sh
freehand login opencode --default      # approve the device sign-in in the browser
freehand models --provider opencode    # list the Go models
freehand --provider opencode           # use it for one session
freehand logout opencode               # remove the local sign-in
```

The sign-in uses OpenCode's device flow: FreehandR prints and opens a link, and polls until you approve it in the
Console. Requests go to `https://opencode.ai/inference/go/openai/v1` with your OpenCode Go account and carry a stable
`x-opencode-session` header per conversation. FreehandR stores this sign-in separately in `auth.json` and refreshes
it automatically; use counts toward your OpenCode Go plan. Without `--default` your current default connection stays
as it is.

### Use an installed Claude Code instead

Choose **Use Claude Code OAuth** in `/login`, or **Claude Code OAuth** in the native app or Workbench under the
sign-in options above. This is separate from **Claude OAuth**. The `claude` executable handles sign-in, refresh,
model discovery and requests. FreehandR still runs the tools and keeps the conversation.

```sh
freehand login claude-code --default    # use the installed Claude Code for new sessions
freehand models --provider claude-code  # list its models without sending a prompt
freehand --provider claude-code         # use it for one session
freehand logout claude-code             # disconnect locally, without logging out of Claude Code
```

For another installation, set `FREEHAND_CLAUDE_BIN` to its absolute path when linking. If you use a separate
`CLAUDE_CONFIG_DIR`, set its absolute path at the same time. For example:

```sh
FREEHAND_CLAUDE_BIN=/opt/homebrew/bin/claude freehand login claude-code --no-browser
```

FreehandR saves the paths, not Claude Code's tokens. Link again to change installations. Without `--no-browser`,
a local login starts `claude auth login --claudeai` if needed. Over SSH or with `--no-browser`, sign in with
Claude Code first. Use a current Claude Code with a Claude.ai subscription, not Console billing or a gateway.
Requests count toward your Claude Code usage. Each model turn starts the CLI in print mode with its built-in tools
and session persistence disabled. FreehandR removes the private temporary history when the request ends.

### Local CLIProxy pool

With CLIProxyAPI running on this computer, use its client key and live model list without pasting a key:

```sh
freehand login cliproxy                # check the key and list size; no completion or settings change
freehand --cliproxy models             # list model IDs, including account prefixes
freehand --cliproxy --model MODEL      # one new terminal session; also works with -p
freehand acp --cliproxy                # live editor picker, no T3 Code catalog required
freehand login cliproxy --default      # optional: use the pool for new conversations
```

In the terminal, choose **Use CLIProxy for new sessions** under `/login`. In the native app, go to
**Settings → Local model pool**. In the browser or workbench, use **Settings → Models → Add connection → CLIProxy**.
Previous connections remain available. Resume an existing chat without `--cliproxy`; it keeps its original connection.

The local preset uses `http://127.0.0.1:8317/v1`. For another local port, set `FREEHAND_CLIPROXY_PORT`
when starting Freehand, including when resuming. It checks `CLIPROXY_API_KEY`, a key previously saved under
that name, then `~/.config/cliproxyapi/client-key`. The file is read for each request, not imported
into Freehand. Freehand does not need the management key. Use a custom gateway for a remote proxy.

The pool routes Claude through Messages, Gemini through Chat Completions and other models through Responses.
Use the full ID to select a specific account. For example, `team/claude-opus-5-5` keeps the `team/` prefix.
Model availability depends on the pool. The separate [conversation title setting](#conversation-titles)
still applies; choose `off` to skip that extra request.

## Use

```sh
freehand                                      # interactive session in the current directory
freehand "explain how the tests run"          # start with a message
freehand -p "fix the failing test"            # summary on stdout, activity on stderr
freehand -p "fix the failing test" --json     # one JSON event per line
freehand -c                                   # continue the latest session here
freehand --resume                             # choose a session in the terminal
freehand --resume ID --fork                   # continue in a copy
freehand sessions list --all
freehand sessions export ID -o conversation.html
freehand trace --verify ID                    # rebuild recorded requests locally
```

In the terminal, `/help` lists commands. Use `/model` to choose a model, `@` to find project files and `/diff`
to review edits. Enter queues a message during a turn. The up arrow takes it back. Esc or Ctrl-C stops a turn.
Questions open above the input after you pause typing. Click a choice, press its number or choose the row
for your own answer. Review multiple answers before sending. F2 switches between the card and your draft.
Esc or F3 skips the open request.
Press Esc twice at the prompt to rewind. `!command` shares shell output with the model and `!!command` keeps
it local. Ctrl-D leaves an empty prompt.

The terminal opens the model picker with the connection’s saved list when available. Otherwise it starts
fetching the list in the background at launch. Where available, prices show standard USD per million
tokens for input, cache reads, cache writes and output. Your provider’s actual rates may differ.

At 85% context usage the terminal displays a warning.
In the native window and the browser, the ring beside the model's name shows how full the context is. It turns
amber at 85% and red at 95%, and follows a running turn. Click it to see what fills the context.

In the browser and Workbench, messages queued for a separate turn keep the model you chose when you sent
them. Open the queue to see what runs next. Use the effort control on a message to change just that turn.

A turn lasting at least 30 seconds rings the bell. Set `"notify": "off"` in `config.json` to silence it or
`"notify": "system"` for a macOS notification.

### Questions, retries and your own settings

In an interactive session the model can ask up to three questions at once and go on, or wait for the answers.
The terminal, the browser and the native app show them above the message box. Scripts (`-p`) never ask. Set
`"request_user_input": false` in `config.json` to turn this off for new sessions.

**Try again** in the browser sends a failed request once more with the same conversation, without a second message.

These `config.json` settings are optional:

| Setting | Effect |
| --- | --- |
| `"instruction_fallbacks": ["CLAUDE.md"]` | file names to read in a folder without an `AGENTS.md`. `[]` reads only `AGENTS.md` |
| `"status_line": {"command": "…", "refresh_s": 30}` | shows the first line your command prints above the terminal's footer. It gets the session's facts as JSON on stdin. The model does not see it |
| `"hooks": {"on_session_end": "…"}` | runs when the terminal leaves a session |
| `"cache_keepalive_s": 240` | with Claude, refreshes the prompt cache while a long command runs, as long as that costs less than writing the cache again. `null` turns it off |
| `"keys": {"answer": "f4"}` | changes the terminal question shortcut from F2. Function keys except F3 and Ctrl combinations such as `ctrl-y` are available |
| `"model_catalog_url": null` | stops the daily background read of public model prices and limits from models.dev |

`/add-dir FOLDER` makes the files of another folder available to `@` in this project, and `/remove-dir` takes it
off. Name a skill anywhere in a message, as in `check this with /review-style`. Skills in `~/.agents/skills` are
shared with other agents that read that folder.

### Persistent mode

For a long-running task, choose **Persistent** under **Reasoning effort** or use `/effort persistent` in the
terminal. Start a session from the command line with a compatible OpenAI Responses model.

```sh
freehand --model gpt-6.3-astra --effort persistent -p "Fix the failing tests and verify the full suite"
```

Persistent asks the model to follow work through to completion, check the results and stay with requested
monitoring. Each user turn gets a 24-hour budget that renews on the first request after 12 hours. The model
can finish earlier. The process running the turn must stay alive. Normal turn, cost and command limits still apply.
Longer runs can incur more charges.

With GPT-6.3 Astra and an OpenAI API key at OpenAI's own address, OpenAI runs Persistent itself and sets the
deadline. With a ChatGPT plan, a gateway or another model, FreehandR supplies the guidance and the clock.

The choice stays with this session. Use `/effort high` or choose another effort to turn it off. Passing
`--effort` when resuming an existing session overrides its saved choice for that invocation only.
Esc or Ctrl-C stops the current turn in the terminal. New input wakes a standalone `sleep N` wait.

### Windows and editors

```sh
freehand app                       # native Rust window
freehand -c app                    # open the latest session here
freehand web                       # local browser interface, Ctrl-C to stop
freehand web --no-open             # print the private link
freehand --resume ID app --workbench
freehand acp                       # stdio server for an ACP-compatible editor
```

To use the Rust agent in [T3 Code with CLIProxy or a Codex Pool](docs/t3-code.md), add it as a local ACP provider.
The model picker follows the pool's catalog and saves model and reasoning choices per session.

In a [Herdr](docs/herdr.md) pane `freehand` reports its state, its session title and a resume command over OSC, so
Herdr's agents list, tab bar and notifications follow it like a built-in agent.

In the native app, click the magnifying glass beside **Projects** to filter folders by name or path and
threads by title. Esc clears the filter. Cmd/Ctrl+K still searches conversations and actions.

**Settings → Desktop** has two switches, both on by default:

- **Working threads on top** lists running threads across projects first. When a turn finishes, its thread
  returns to its usual place, including any pin.
- **Keep running after quit** sends new turns to the local background service. Closing the window or quitting
  the app leaves them running. Reopen a thread to follow it, send another message or press Stop. Changing
  this setting does not move a turn already in progress. The service exits when idle. It cannot keep working
  through a shutdown or restart of your computer. Model usage can continue while the app is closed.

Drop files or paste images into the composer. Review patches in Changes.
**Open in workbench** takes the same session to the separately built
[workbench](docs/desktop.md) for Git, terminals and document previews. Those panels also work in the browser.
Keep the loopback service link private. Anyone with access to it can run commands as you.

### Models and integrations

```sh
freehand models
freehand --provider anthropic --model MODEL
freehand --provider openrouter --model MODEL     # or gemini, deepseek, bedrock, azure, ...
freehand --provider openai-chat --api-base https://openrouter.ai/api/v1 --api-key-env OPENROUTER_API_KEY --model MODEL
freehand mcp add NAME -- COMMAND ARG
freehand mcp list
freehand mcp tools NAME
freehand mcp call NAME TOOL '{}'
```

`freehand mcp add` also accepts `--url URL` for an HTTP server. If the server asks for a sign-in, the first call
opens your browser. `freehand mcp login NAME` does it ahead of time (`--no-browser` prints the link) and
`freehand mcp logout NAME` forgets it. The tokens stay in `~/.freehand/mcp-oauth.json` and renew themselves. Give the
server's final address: redirects are not followed. Freehand tells the model the configured server
names and how to use the CLI through Bash. It keeps the same single model tool.

Progress updates, the model's questions and suggested next questions are one setting each for every conversation.
A change applies to open ones after the turn in progress. Suggested next questions in the desktop and browser use a
separate request when you enable
`"next_question": true`. Model prices and limits are read from
models.dev at most once a day, and `freehand models --sync` fetches them now. `freehand check`
runs a live provider test that can incur charges. `freehand stats` and `freehand doctor` work offline.
`freehand gc --dry-run` previews cleanup.

Undo covers files up to 10 MiB, and up to 100 MiB of changes per turn. Ignored files, partial downloads and folders
such as `node_modules` are left out. A session keeps its last 100 file checkpoints, and they expire after 30 days
without a new one. Conversations and your own files are never removed by this.

### RTK and PXPipe

Choose **Settings → Token savings** in the Mac app or **Settings → General → Token savings** in the browser
and Workbench. From the terminal:

```sh
freehand tuning                        # show helper detection, switches and recording status
freehand tuning --rtk on               # change just RTK
freehand tuning --pxpipe on            # change just PXPipe
freehand tuning --rtk off --pxpipe off # turn both off
```

Both are **off by default**, even if an earlier build found a helper automatically. The switches apply to
subsequent calls across FreehandR sessions. FreehandR saves them in `~/.freehand/freehandr-tuning.json`,
not the shared `config.json`. It doesn't install hooks, start a proxy or change other clients. If a helper
is missing, fails or returns an invalid result, FreehandR uses its normal output.

- **RTK** needs a local `rtk` with `pipe --filter` support. Link it at `~/.freehand/rtk` or install it in
  `~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin`, `/usr/local/bin` or `/usr/bin`. FreehandR runs the
  original Bash command once. For large, successful results from supported searches, file listings, Git
  diffs and test runs, it passes the output to RTK locally. The model gets a summary and the path to the
  full log only if that saves at least 10% of the character budget. Failed commands keep their diagnostics.
- **PXPipe** needs the FreehandR v5 receipt adapter at `~/.pxpipe/freehandr/receipts-v5.sock`, not just
  the regular PXPipe HTTP server. On GPT-6.3 Astra and GPT-6.2 Sol through ChatGPT sign-in or CLIProxy, it
  shortens Bash result lines such as `[exit 0, 0.2s]` to `[200ms exit 0]` in outgoing requests only. The
  local adapter receives the model name, exit codes, durations and usage counts, never prompts, command
  text, output or credentials. The saved transcript keeps the original timing lines.

With a separate `FREEHAND_HOME`, FreehandR checks only `rtk` and `receipts-v5.sock` inside that directory.

#### Check token savings

Open **Settings → Usage → Token savings** in the browser or Workbench, or **Settings → Token savings**
in the Mac app. Choose today, 7 days, 30 days or the current chat (30 days). Refresh to see new activity.
These counters cover all services, independently of the service and billing period selected in Usage.

```sh
freehand tuning doctor                            # check enabled helpers with sample data, no model call
freehand tuning stats                             # last 7 local calendar days, including today
freehand tuning stats --days 1 --json             # today's counts, reasons and timestamps
freehand tuning stats --session ID --days 30      # use an ID or unique prefix from freehand sessions
freehand tuning --telemetry off                   # pause recording; keep helpers and earlier counts
freehand tuning --telemetry on                    # resume recording
freehand tuning clear --yes                       # erase local helper history for all sessions
```

**Active** means a compression succeeded in the last 24 hours within the selected period. **Degraded**
means the latest helper attempt failed; **unavailable** means the binary or socket wasn't found. An
**idle** helper might simply have had no suitable input. Expand **Activity and reasons** to see skips,
unchanged results and failures. Timeouts are a subset of failures. Mean helper time excludes the Bash
command and model request. The doctor's synthetic checks don't count as usage.

RTK and PXPipe measure standalone text with the bundled `o200k_base` vocabulary. Nothing downloads at
runtime. This gives a consistent comparison across services, not necessarily the tokenizer your provider uses.

- **RTK** counts each shortened result once. The baseline is the text after FreehandR’s usual truncation.
  The new count includes the link to the full log. A negative saving means the shorter text used more tokens.
  Older four-characters-per-token estimates appear separately, outside the measured total.
- **PXPipe** counts edited Bash timing lines on completed requests confirmed by the adapter. A later
  request may repeat the same lines. The fast count for this fixed format is checked with the full tokenizer
  when you verify a chat.

Don't add these figures or subtract them from billed usage. They do not measure whole-session savings,
answer quality, caching effects or money saved.

##### Verify a conversation

Open a saved conversation and choose **Verify this chat** under Token savings. This switches the view to
that conversation’s last 30 days. **View proof** reveals local excerpts that may contain private output;
**Hide proof** hides them. The first 20 batches have previews (one timing line per PXPipe batch). Counts
use the full text. **Export counts** saves only the numerical report and fixed labels.

```sh
freehand sessions                                      # find a session ID
freehand tuning verify --session ID                    # check the last 30 days, without displaying output
freehand tuning verify --session ID --show             # include private excerpts on this terminal only
freehand tuning verify --session ID --export proof.json # create a new counts-only file
freehand tuning verify --session ID --check proof.json  # compare with a fresh local recount
```

`--json` prints the report. `--days N` selects 1–30 local calendar days. Use the same period for `--check`.
An export is a snapshot: new activity, expiring records or an edited report can make the comparison fail.
It contains per-request numbers, not session IDs, timestamps, commands, paths, hashes or excerpts. A recipient
can check the arithmetic; reproducing the recount requires the original local evidence. It is not a signed receipt.

**Verified** means the recorded compression totals match a fresh recount and the saved requests rebuild
against their trace hashes. RTK checks the original log and finds the summary in a request. PXPipe rebuilds
the original timing line from the recorded exit code and duration and checks the edited line in the completed
request. Provider input, where available, is for the **whole request** and can appear on several rows for the
same request. It is not the amount saved. No shell command is rerun and no model or helper is called.

Only a fully verified CLI check exits successfully. Missing, altered, oversized or pre-index evidence cannot
be fully verified. This includes summaries not yet sent in a request. Verification checks local consistency,
not whether the server received a request or whether every event was recorded.

Local recording defaults to on **for enabled helpers only**. FreehandR doesn't upload these statistics.
`$FREEHAND_HOME/freehandr-tuning.sqlite3` stores daily counts, sizes, timings, outcome categories and
timestamps under a hashed chat ID. For successful reductions it also stores numeric references, output
limits, content hashes and numeric receipt data. It never copies the prompt, command, output, path or
credential into the database. Records older than 30 local calendar days are pruned on the next write.
Busy or unavailable storage can miss a count; the chat continues. Pausing or clearing these records does
not delete the original session logs, request traces, exported reports or the helpers’ own logs.

### Conversation titles

When you sign in with ChatGPT in FreehandR (`freehand login`) and allow plan usage, **Codex (GPT-6.2 Sol)**
names new conversations by default. Without plan access, the default is the chat model. Your chat keeps its
own model and connection.

After the first successful reply, Codex sends up to 2,000 characters of the request and 1,000 of the final
reply to OpenAI in a separate request on your ChatGPT plan. If that request fails, the first line stays
visible. A manual title always wins.

Choose **Conversation titles** in Settings (under **General** in the browser and workbench), or run
`/titles` in the terminal. Explicit choices survive sign-in changes. Use `/titles auto` for the chat model,
`/titles codex` for Codex only, or `/titles off` to skip the extra request. Remove `session_titles` from
`config.json` to follow the sign-in default again.

## Files

Freehand stores its local state under `$FREEHAND_HOME` (default `~/.freehand`). Keep the directory and any
copies private. Sessions and traces can include prompts, local files and command output.

| Path | What |
| --- | --- |
| `sessions/<id>/transcript.json` | what the model sees; the model may edit it |
| `sessions/<id>/log/` | `journal.jsonl` (every call, command and note), full command outputs, `result.md` |
| `sessions/<id>/.state/meta.json` | counters, tokens, cost |
| `trace/<id>/` | every request as sent, for `freehand trace` |
| `auth.json` | sign-ins and saved API keys (mode 0600) |
| `config.json` | your settings |

## CLI benchmarks

FreehandR finished a new session with one scripted reply in **37 ms**, compared with **522 ms** for
Microsoft FreeHand. Median peak resident memory for that command was **23.1 MiB** and **45.8 MiB**, respectively.

<picture>
  <source media="(max-width: 700px) and (prefers-color-scheme: dark)" srcset="benchmarks/mobile-dark.svg">
  <source media="(max-width: 700px)" srcset="benchmarks/mobile-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="benchmarks/desktop-dark.svg">
  <img src="benchmarks/desktop-light.svg" width="960"
       alt="Median time and peak memory for four CLI commands. FreehandR used less of both in all four. Values below.">
</picture>

**This measures CLI overhead, not model speed.** A local server returned the same scripted replies to
both CLIs. Real requests also include network and inference time.

<details>
<summary>Exact results · FreehandR 0.1.5-r1 vs Microsoft FreeHand 0.1.5</summary>

Each cell shows the median time from process start to exit and the median peak resident memory (RSS).

| Command | FreehandR (Rust) | FreeHand (Python) |
| --- | ---: | ---: |
| Print the version | 2.48 ms · 5.88 MiB | 130.41 ms · 22.12 MiB |
| Start a session and get one reply | 36.73 ms · 23.14 MiB | 522.28 ms · 45.80 MiB |
| Resume, run `cat value.txt` and get a reply | 45.39 ms · 12.91 MiB | 528.55 ms · 43.77 MiB |
| Export the two-turn session to Markdown | 3.01 ms · 8.00 MiB | 130.86 ms · 22.62 MiB |

</details>

We ran 30 pairs on one Google Colab CPU VM (2 vCPUs, Intel Xeon, Python 3.13.18), alternating which CLI ran first.
[Method, p95 times and reproduction steps](benchmarks/README.md) · [Raw samples](benchmarks/samples.csv)

## Development

Run `cargo test --locked` and `cargo clippy --locked --all-targets -- -D warnings`. Tests use local fake
model services. See [AGENTS.md](AGENTS.md) for repository rules and [PORTING.md](PORTING.md) for the upstream
reference, comparison scripts and compatibility details.

For feedback on an idea for the upstream Python project, ask in `#contributors` on the
[FreeHand Discord](https://discord.gg/FPwy4egNnw).

## The macOS app

`scripts/build-app.sh` builds and signs `build/FreehandR.app` for local use. Its bundle ID is
`io.github.xanawer.freehandr`. Finder opens the native window. The `freehandr` command opens the terminal UI.

To package the native app and the [workbench](docs/desktop.md) together for local use, build both apps and
run `scripts/local-dmg.sh`. It verifies both bundles and writes a disk image and SHA-256 checksum in `dist/`.

## Publishing

Use the [release workflow](.github/workflows/release.yml) for a test build, a repository release or distribution
through a separate public downloads repository. See [Publishing FreehandR](docs/publishing.md) for versioning,
signing, the local Mac-only publisher, GitHub Pages and Homebrew setup.

## License

MIT, as the original. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
