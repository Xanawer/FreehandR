"""Check conversation and workbench handoff between Python and Rust using offline model servers.

Run with the upstream checkout's virtual environment, as for scripts/tui_parity.py.
    "$FREEHAND_PY/.venv/bin/python" scripts/session_handoff.py
"""
from __future__ import annotations

import http.client
import json
import os
import re
import shlex
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path
from urllib.parse import urlsplit
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[1]
UPSTREAM = Path(os.environ.get("FREEHAND_PY") or ROOT.parent / "FreeHand").resolve()
sys.path[:0] = [str(UPSTREAM / "tests"), str(UPSTREAM / "src")]

from fake_providers import FakeAnthropic, FakeChat, text, thinking, tool_use  # noqa: E402
from fakes import FakeResponses, call, say  # noqa: E402
from freehand import mcp, session  # noqa: E402
from test_mcp import STDIO_SERVER  # noqa: E402

PYTHON = Path(os.environ.get("FREEHAND_PY_BIN") or UPSTREAM / ".venv/bin/freehand").absolute()
RUST = Path(os.environ.get("FREEHAND_RS_BIN") or ROOT / "target/release/freehand").absolute()


def exercise(root: Path, first: Path, second: Path, server, provider: str, model: str):
    home, project = root / ".freehand", root / "shared project"
    home.mkdir(mode=0o700)
    project.mkdir()
    settings = {
        "projects": {session.project_key(project): "trusted"},
        "api_base": server.url, "auth": "none", "session_titles": "off", "provider": provider, "model": model,
        "mcp_servers": {"files": {"command": "unused-local-server"}, "notes": {"url": server.url + "/unused"}},
    }
    # The Anthropic transport requires a nonempty header even for the local test server.
    assert server.url.startswith("http://127.0.0.1:")
    if provider == "anthropic":
        settings.update(auth="api_key", api_key_env="FH_LOOPBACK_ONLY")
    (home / "config.json").write_text(json.dumps(settings), encoding="utf-8")

    def run(program: Path, *args: str):
        env = dict(HOME=str(root), FREEHAND_HOME=str(home), PATH=f"{program.parent}:/usr/bin:/bin",
                   LANG="en_US.UTF-8", NO_COLOR="1", TERM="dumb", COLUMNS="100")
        if provider == "anthropic":
            env["FH_LOOPBACK_ONLY"] = uuid4().hex
        # Resume from elsewhere to exercise the stored working directory.
        result = subprocess.run([program, *args], cwd=root if "--resume" in args else project, env=env,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
        if result.returncode:
            raise RuntimeError(f"{program} {args} exited with {result.returncode}: {result.stderr}")
        return result.stdout

    assert "first reply" in run(first, "-p", "First message 日本語")
    directory, = (home / "sessions").iterdir()
    sid = directory.name
    assert "second reply" in run(second, "--resume", sid, "-p", "Write the file")
    assert (project / "answer").read_text() == "42"
    assert "last reply" in run(first, "--resume", sid, "-p", "Confirm")
    assert list((home / "sessions").iterdir()) == [directory]
    assert len(server.requests) == 4
    note = mcp.note(["files", "notes"], "freehand mcp")

    def history(body):
        return json.dumps(body["input" if provider == "openai-responses" else "messages"], ensure_ascii=False)

    for body in server.requests:
        assert [tool.get("function", tool)["name"] for tool in body["tools"]] == ["bash"]
        messages = history(body)
        assert messages.count(json.dumps(note)[1:-1]) == 1
        assert "unused-local-server" not in messages and "/unused" not in messages
        assert "First message 日本語" in messages
    last = history(server.requests[-1])
    for part in ("first reply", "Write the file", "tool output", "second reply", "Confirm"):
        assert part in last, f"lost message after resuming: {part}"

    def compare(*args: str):
        result = run(first, *args)
        # Only Python colours the code in an exported page.
        plain = [re.sub(r'<span class="t-.">(.*?)</span>', r"\1", text, flags=re.S) for text in (result, run(second, *args))]
        assert plain[0] == plain[1], f"output differs for {args}"
        return result

    assert "last reply" in compare("sessions", "export", sid)
    assert "last reply" in compare("sessions", "export", sid, "--html")
    assert compare("trace", "--verify", sid).startswith("4 of 4 requests rebuild exactly as sent")
    for n, original in enumerate(server.requests, 1):
        saved = json.loads(compare("trace", "--request", str(n), sid))
        # The Anthropic SDK adds this field after Freehand records the request parameters.
        if provider == "anthropic":
            assert "stream" not in saved
            saved["stream"] = True
        assert saved == original, f"unexpected wire body for {provider} request {n}"


def mcp_commands(root: Path):
    """Follow all three instructions with Python first on PATH, as when running an app bundle."""
    home, project = root / ".freehand", root / "shared project"
    home.mkdir(mode=0o700)
    project.mkdir()
    stdio = root / "example server.py"
    stdio.write_text(STDIO_SERVER)
    command = shlex.quote(str(RUST.resolve())) + " mcp"
    note = mcp.note(["files", "notes"], command)
    arguments = shlex.quote(json.dumps({"text": "hello"}))
    commands = ["tools files", "tools files echo", f"call files echo {arguments}"]
    script = [[call("bash", i, command=f"{command} {args}")] for i, args in enumerate(commands, 1)]
    with closing(FakeResponses([*script, [say("finished")]])) as server:
        settings = {
            "projects": {session.project_key(project): "trusted"},
            "api_base": server.url, "auth": "none", "session_titles": "off",
            "mcp_servers": {
                "files": {"command": sys.executable, "args": [str(stdio)]},
                "notes": {"url": server.url + "/unused"},
            },
        }
        (home / "config.json").write_text(json.dumps(settings), encoding="utf-8")
        env = dict(HOME=str(root), FREEHAND_HOME=str(home), PATH=f"{PYTHON.parent}:/usr/bin:/bin",
                   LANG="en_US.UTF-8", NO_COLOR="1", TERM="dumb")
        result = subprocess.run([RUST, "-p", "Use the echo tool"], env=env, cwd=project, capture_output=True,
                                stdin=subprocess.DEVNULL, text=True, timeout=30, check=True)
        assert "finished" in result.stdout
        assert len(server.requests) == 4
        first = server.requests[0]
        context = first["input"][0]["content"][0]["text"]
        assert context.count(note) == 1 and str(stdio) not in context and "/unused" not in context
        assert [tool["name"] for tool in first["tools"]] == ["bash"]
        expected = ["echo  Say it back.", "Input schema:", "hello | roots: -32601"]
        for body, text in zip(server.requests[1:], expected, strict=True):
            output = [e["output"] for e in body["input"] if e["type"] == "function_call_output"][-1]
            assert text in output and "[exit 0" in output, f"missing MCP result for {text}"


def drafts(root: Path):
    """Alternate real background services on one private profile, checking saved edits and tombstones."""
    home = root / ".freehand"
    home.mkdir(mode=0o700)
    address = home / "web.json"
    env = dict(HOME=str(root), FREEHAND_HOME=str(home), PATH="/usr/bin:/bin:/usr/sbin:/sbin",
               FREEHAND_WEB_IDLE_S="12", LANG="en_US.UTF-8")

    def start(program):
        cmd = subprocess.run([program, "web", "--background"], env=env, cwd=root, stdin=subprocess.DEVNULL,
                             capture_output=True, timeout=60, check=True)
        assert address.stat().st_mode & 0o777 == 0o600
        launch = json.loads(cmd.stdout)
        assert not launch["stale"] and launch["url"] == json.loads(address.read_bytes())["url"]
        return launch["reused"]

    def request(body=None, path="/api/workbench/state"):
        service = json.loads(address.read_bytes())
        url = urlsplit(service["url"])
        assert url.scheme == "http" and url.hostname == "127.0.0.1" and url.port
        headers = {"Authorization": "Bearer " + service["token"], "Content-Type": "application/json"}
        with closing(http.client.HTTPConnection(url.hostname, url.port, timeout=5)) as client:
            if body is None:
                client.request("GET", path, headers=headers)
            else:
                client.request("POST", path, json.dumps(body), headers)
            reply = client.getresponse()
            assert reply.status == 200, (path, reply.status)
            return json.loads(reply.read())

    def switch(program):
        assert not start(program)
        assert start(program)

    def patch(seq, edits):
        assert request({"client": "window1", "seq": seq, "changes": {"freehand.drafts": edits}})["ok"]

    def check(expected):
        assert json.loads(request()["freehand.drafts"]) == expected
        assert (home / "workbench.sqlite3").stat().st_mode & 0o777 == 0o600

    try:
        switch(PYTHON)
        patch(3, {"a": "unsent – 東京"})
        switch(RUST)
        check({"a": "unsent – 東京"})
        patch(2, {"a": "older", "b": {"content": "hello"}})
        switch(PYTHON)
        check({"a": "unsent – 東京", "b": {"content": "hello"}})
        patch(4, {"b": None})
        switch(RUST)
        patch(3, {"b": "stale edit"})
        check({"a": "unsent – 東京"})
    finally:
        if address.exists():
            try:
                request({}, "/api/shutdown")
            except (http.client.HTTPException, OSError):
                pass  # The service can finish shutting down before its response arrives.
            end = time.monotonic() + 30
            while address.exists() and time.monotonic() < end:
                time.sleep(0.1)
            assert not address.exists(), "temporary service did not shut down"


def main():
    if not __debug__:
        raise SystemExit("Run the handoff checks without Python optimization so assertions are active.")
    command = "printf 42 > answer && printf 'tool output'"
    cases = [
        ("openai-responses", "gpt-6.1-sol", FakeResponses, [
            [say("first reply")], [call("bash", 1, command=command)], [say("second reply")], [say("last reply")],
        ]),
        ("openai-chat", "example", FakeChat, [
            {"content": "first reply"}, {"reasoning": "Check", "tool_calls": [("bash", {"command": command})]},
            {"content": "second reply"}, {"content": "last reply"},
        ]),
        ("anthropic", "claude-opus-5-5", FakeAnthropic, [
            [text("first reply")], [thinking("Check", "sig"), tool_use("bash", 1, command=command)],
            [text("second reply")], [text("last reply")],
        ]),
    ]
    for provider, model, serve, script in cases:
        for first, second in ((PYTHON, RUST), (RUST, PYTHON)):
            with tempfile.TemporaryDirectory() as tmp, closing(serve(script)) as server:
                exercise(Path(tmp).resolve(), first, second, server, provider, model)
            print(provider, "Python → Rust → Python" if first == PYTHON else "Rust → Python → Rust", "passed")
    with tempfile.TemporaryDirectory() as tmp:
        mcp_commands(Path(tmp).resolve())
    print("MCP instructions and Bash calls passed with Python first on PATH")
    with tempfile.TemporaryDirectory() as tmp:
        drafts(Path(tmp).resolve())
    print("Workbench draft handoff passed")


if __name__ == "__main__":
    main()
