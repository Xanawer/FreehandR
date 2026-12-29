"""Compare request construction and transcript conversions offline against an upstream checkout.

Run from the Rust root with the upstream virtualenv's Python. No account, provider or session is opened.
    "$FREEHAND_PY/.venv/bin/python" scripts/provider_parity.py
"""
from __future__ import annotations

import itertools
import json
import os
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
PY_CHECKOUT = Path(os.environ.get("FREEHAND_PY") or ROOT.parent / "FreeHand").resolve()
sys.path.insert(0, str(PY_CHECKOUT / "src"))

from freehand.runtime import providers as p  # noqa: E402

# Include a call and its result, mixed content, a system note and an interrupted item. Only synthetic data.
ITEMS = [
    {"role": "user", "content": [{"type": "input_text", "text": "list 测试"},
                                 {"type": "input_image", "image_url": "data:image/png;base64,iVBORw0KGgo="}]},
    {"type": "reasoning", "id": "interrupted", "summary": []},
    {"type": "function_call", "id": "old", "name": "bash", "call_id": "call|long/nonstandard.id",
     "arguments": '{"command":"ls"}'},
    {"type": "function_call_output", "call_id": "call|long/nonstandard.id", "output": "example"},
    {"role": "user", "content": "continue"},
    {"type": "message", "id": "reply", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
]
TOOLS = [{"type": "function", "name": "bash", "description": "run",
          "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}]
HOSTS = {
    "api.openai.com": ["gpt-5", "gpt-6.1-sol", "gpt-7-astra", "o3"],
    "openrouter.ai": ["anthropic/claude-opus-5-5", "google/gemini-4-neon", "minimax/minimax-m4"],
    "api.deepseek.com": ["deepseek-v3.2", "deepseek-v4-pro", "deepseek-flash", "deepseek-v5-pro"],
    "api.mistral.ai": ["mistral-large-4", "deepseek-v4-pro", "mistral-medium-26"],
    "api.moonshot.ai": ["kimi-k2.5", "kimi-k2.7", "kimi-k3", "kimi-k4"],
    "api.z.ai": ["glm-4.7", "glm-5.2", "glm-5.3", "glm-6"],
    "dashscope.aliyuncs.com": ["qwen3.8", "qwen4", "qwen5-max"],
    "generativelanguage.googleapis.com": ["gemini-4-neon"],
    "gateway.invalid": ["model", "glm-6", "kimi-k4", "MiniMax-M4", "deepseek-v4", "claude-opus-6"],
}
for domain in ("api.minimax.io", "api.minimax.cn", "api.minimaxi.com"):
    HOSTS[domain] = ["MiniMax-M4", "MiniMax-M3.1-Flash", "MiniMax-M3", "MiniMax-M2.5"]
EFFORT = [None, "none", "off", "low", "medium", "high", "xhigh", "max"]


def case(op, model, items, host="gateway.invalid", **options):
    cfg = dict(model=model, api_base=f"https://{host}/v1", stream=True, parallel_tool_calls=True, **options)
    return SimpleNamespace(op=op, cfg=cfg, items=items, prompt="Offline comparison.", tools=TOOLS,
                           meta={"session_id": "00000000000040008000000000000001"})


def cases():
    formats = (p.RESPONSES, p.CHAT, p.ANTHROPIC, p.COPILOT)
    transcripts = {dst: p.convert(ITEMS, p.RESPONSES, dst) for dst in formats}
    for src, dst in itertools.product(formats, repeat=2):
        a = case("convert", "", transcripts[src])
        a.src, a.dst = src, dst
        yield a, p.convert(a.items, src, dst)
    for plan, effort, stream in itertools.product([False, True], EFFORT, [False, True]):
        a = case("responses", "gpt-6.1-sol", ITEMS, reasoning_effort=effort, reasoning_summary="auto",
                 max_output_tokens=1024, service_tier="default")
        a.cfg.update(stream=stream, parallel_tool_calls=not stream)
        a.plan = plan
        yield a, p.Responses().body(a, plan)
    # Fixed instructions go first in the input only for Astra at OpenAI's own address.
    for plan, model, host, effort in itertools.product([False, True], ["gpt-6.3-astra", "gpt-6.2-astra"],
                                                       ["api.openai.com", "gateway.example"], ["medium", "high"]):
        a = case("responses", model, ITEMS, host, reasoning_effort=effort)
        a.plan = plan
        yield a, p.Responses().body(a, plan)
    for name, effort in itertools.product(["claude-3-5-sonnet", "claude-opus-5-5", "claude-opus-6"], EFFORT):
        items = transcripts[p.ANTHROPIC] + [{"role": "system", "content": "note"}]
        a = case("anthropic", name, items, reasoning_effort=effort, reasoning_summary="auto")
        a.cfg.update(parallel_tool_calls=False)
        yield a, p.Anthropic().params(a)
    for host, models in HOSTS.items():
        for name, effort, style in itertools.product(models, EFFORT, ["auto", "on", "off"]):
            items = transcripts[p.CHAT] + [{"role": "assistant", "content": None, "reasoning_content": "partial"}]
            a = case("chat", name, items, host, reasoning_effort=effort, send_reasoning=style, max_output_tokens=99)
            a._no_stream_options = style == "off"
            if style == "on":
                a.cfg["request_extra"] = {"temperature": 0.1, "reasoning_effort": "low"}
            yield a, p.Chat().body(a)


def edited_transcripts(workdir):
    """Requests after an edit mixes provider-specific text, tool results and attachments."""
    data = "iVBORw0KGgo="
    url = "data:image/png;base64," + data
    native = {"type": "image_url", "image_url": {"url": url, "detail": "high"}}
    sources = [
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}},
        {"type": "image", "source": {"type": "url", "url": "https://example.invalid/a.png"}},
        {"type": "image", "source": {}},
    ]
    attachments = [
        native,
        {"type": "image_url", "image_url": url, "detail": "low"},
        {"type": "image_url", "image_url": {"image_url": native}},
        {"type": "input_image", "image_url": url, "detail": "auto"},
        *sources,
        {"type": "image_url", "image_url": {"url": ""}},
        {"type": "image_url", "image_url": {"image_url": []}},
        {"type": "image_url"},
    ]
    for image, (host, model) in itertools.product(attachments, [
        ("api.deepseek.com", "deepseek-v4-pro"), ("openrouter.ai", "anthropic/claude-opus-5-5"),
        ("api.mistral.ai", "mistral-large-4"), ("gateway.invalid", "example"),
    ]):
        items = [
            {"role": "assistant", "content": None, "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": [
                {"type": "output_text", "text": "第一行"}, {"type": "text", "text": "\nsecond line"}, image]},
            {"role": "user", "content": [
                {"type": "input_text", "text": "check the attachment"},
                {**image, "cache_control": {"type": "ephemeral"}},
            ]},
        ]
        a = case("chat", model, items, host)
        yield a, p.Chat().body(a)

    # Look at file signatures, including paths in tool results. The tests only read this disposable folder.
    images = [*sources, {"type": "image", "path": "missing.png"}, {"type": "image", "path": "a\0b"}]
    for i, header in enumerate([b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff\xe0", b"GIF89a", b"RIFF....WEBP", b"text"]):
        path = workdir / f"attachment {i}.txt"
        path.write_bytes(header + b"synthetic data")
        images.append({"type": "image", "path": path.name})
        images.append({"type": "image", "path": str(path)})
    for image, nested in itertools.product(images, (False, True)):
        parts = [{"type": "text", "text": "see image"}, {**image, "cache_control": {"type": "ephemeral"}}]
        items = [{"role": "user", "content": parts}]
        if nested:
            items = [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "bash", "input": {}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": parts}]},
            ]
        a = case("anthropic", "claude-opus-5-5", items, workdir=str(workdir))
        yield a, p.Anthropic().params(a)


def compare(workdir):
    rows = [*cases(), *edited_transcripts(workdir)]
    result = subprocess.run(["cargo", "run", "--quiet", "--locked", "--example", "provider_cases"],
                            input="".join(json.dumps(vars(row)) + "\n" for row, _ in rows),
                            cwd=ROOT, text=True, stdout=subprocess.PIPE, check=True)
    totals, different = Counter(), Counter()
    for (row, wanted), got in zip(rows, result.stdout.splitlines(), strict=True):
        totals[row.op] += 1
        if json.loads(got) != wanted:
            different[row.op, row.cfg["model"], getattr(row, "src", ""), getattr(row, "dst", "")] += 1
    print("Compared", sum(totals.values()), "cases", dict(totals))
    for group, count in different.items():
        print("Differences", *group, count)
    return int(bool(different))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        raise SystemExit(compare(Path(directory).resolve()))
