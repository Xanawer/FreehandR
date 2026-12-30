// Run with npm run test:mobile after cargo build. Exercise the browser UI without the desktop preload or an account.
"use strict";
const assert = require("node:assert/strict");
const { execFileSync, spawn, spawnSync } = require("node:child_process");
const { once } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { createInterface } = require("node:readline");

// Chromium writes to its profile even as it exits. Remove it from the parent after the window has closed.
if (!process.versions.electron) {
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), "freehand-phone-"));
  try {
    const env = { ...process.env, FREEHAND_TEST_ROOT: temp };
    delete env.ELECTRON_RUN_AS_NODE;
    const result = spawnSync(require("electron"), [__filename], { env, stdio: "inherit", timeout: 45000 });
    if (result.error) throw result.error;
    process.exitCode = result.status ?? 1;
  } finally {
    fs.rmSync(temp, { recursive: true, force: true });
  }
  return;
}

const { app, BrowserWindow } = require("electron");
const temp = process.env.FREEHAND_TEST_ROOT;
app.setPath("userData", temp);

async function checkPage(short) {
  const find = (selector) => document.querySelector(selector);
  const bounds = (selector) => find(selector).getBoundingClientRect();
  const failures = [];
  const check = (ok, message) => { if (!ok) failures.push(message); };
  const waitFor = async (selector) => {
    const start = performance.now();
    while (!find(selector)?.offsetWidth) {
      if (performance.now() - start > 5000) throw new Error("Missing " + selector);
      await new Promise(resolve => setTimeout(resolve, 30));
    }
  };
  await waitFor("#composer .branch");
  await waitFor("#model .name");
  check(document.activeElement !== find("#input"), "keyboard opened on its own");
  check(innerWidth === screen.width, "page width differs from phone width");
  check(matchMedia("(pointer: coarse)").matches, "touch emulation");
  check(parseFloat(getComputedStyle(find("#input")).fontSize) >= 16, "small input text");
  for (const selector of ["#menu", "#attach", "#send", ".panel-toggle"]) {
    const { width, height } = bounds(selector);
    check(Math.min(width, height) >= 40, "small touch target " + selector);
  }
  check(bounds("#model .name").width >= 60, "branch crowded out the model");
  find("#model").click();
  await waitFor(".models input");
  check(document.activeElement !== find(".models input"), "model picker opened the keyboard");
  find(".models input").focus();
  window.dispatchEvent(new Event("resize"));
  check(Boolean(find(".models input")), "keyboard resize closed the model picker");
  if (find(".models input")) find("#model").click();
  if (!short) {
    find(".panel-toggle").click();
    await waitFor(".drawer-tabs button");
    check(find("main").inert, "background is still interactive behind the panel");
    check(bounds("#drawer-close").right <= innerWidth, "panel close button off screen");
    check(bounds("#drawer-close").top < bounds(".drawer-tabs").bottom, "panel controls wrapped");
    find("#drawer-close").click();
    check(!find("main").inert, "chat not restored on closing the panel");
    find("#menu").click();
    find("#settings").click();
    await waitFor(".settings-select");
    for (const tab of ["appearance", "context"]) {
      const select = find(".settings-select");
      select.value = tab;
      select.dispatchEvent(new Event("change"));
      await waitFor(`.pane[data-tab="${tab}"] .card .what`);
      const page = find(".settings-page");
      check(page.scrollWidth <= page.clientWidth, tab + " scrolls sideways");
      for (const label of page.querySelectorAll(".card .what")) {
        if (label.getClientRects().length) check(label.offsetWidth >= 80, "cramped " + label.firstChild.textContent);
      }
    }
    find(".settings-close").click();
    if (find("#app").classList.contains("nav")) find("#hide-side").click();
  }
  const input = find("#input");
  input.focus();
  // Safari can pan and shrink only the visual viewport while the layout viewport stays full height.
  if (!short) {
    const viewport = window.visualViewport;
    const resize = async () => {
      viewport.dispatchEvent(new Event("resize"));
      await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
    };
    Object.defineProperty(viewport, "height", { configurable: true, value: 315 });
    Object.defineProperty(viewport, "offsetTop", { configurable: true, value: 55 });
    await resize();
    check(bounds("#send").bottom <= 370 && bounds("#head").top >= 55, "keyboard covered the conversation");
    delete viewport.height;
    delete viewport.offsetTop;
    await resize();
    check(bounds("#app").height === innerHeight, "conversation stayed small after keyboard closed");
  }
  const enter = new KeyboardEvent("keydown", { key: "Enter", cancelable: true, bubbles: true });
  check(input.dispatchEvent(enter), "Return intercepted instead of inserting a line");
  input.value = "/";
  input.dispatchEvent(new Event("input"));
  await waitFor("#popup button");
  check(bounds("#popup").top >= 0, "first slash command is off screen");
  input.value = "A long draft that wraps. ".repeat(20);
  input.dispatchEvent(new Event("input"));
  const files = new DataTransfer();
  for (let i = 1; i <= 6; i++) files.items.add(new File(["text"], "chapter-" + i + "-long-reading-notes.txt"));
  find("#file").files = files.files;
  find("#file").dispatchEvent(new Event("change"));
  await waitFor("#thumbs .file:nth-child(6):not(.reading)");
  check(bounds("#send").bottom <= innerHeight, "attachments pushed Send below the screen");
  for (let i = 0; i < 6; i++) find("#thumbs .file button").click();
  return failures;
}

// A reply is rendered again as each piece arrives, reusing earlier nodes. At every step it must match a fresh render.
function checkStreaming() {
  const code = "```python\ndef rows(text):\n    return text.splitlines()\n```\n\n";
  const intro = "The parser drops the last row when a file has no trailing newline, so the final record is lost.\n\n";
  const replies = {
    "a link before a table": "[Guide](https://example.org)\n\n| A | B |\n--- | ---\na | b\n\n" + intro,
    "code then list": intro + code
      + "1. Use `splitlines()`.\n2. Add a regression test.\n\n> Other files are unchanged.\n",
    "two code blocks": intro + code + "Then run it:\n\n" + code.replace("python", "sh") + "Both pass.\n",
    "code in a list": intro + "- First:\n\n  ```sh\n  cargo test\n  ```\n\n- Second.\n\nDone.\n",
    "math in a list": intro + "1. First:\n\n   $$\n   x = 1\n   $$\n\n2. Second.\n\nDone.\n",
  };
  const shown = (node) => [...node.children].map((child) => child.outerHTML).join("\n");
  const failures = [];
  for (const [name, reply] of Object.entries(replies)) {
    const live = document.body.appendChild(document.createElement("div"));
    for (let end = 0; end < reply.length;) {
      end = Math.min(end + 7, reply.length);
      const fresh = document.createElement("div");
      renderMarkdown(live, reply.slice(0, end));
      renderMarkdown(fresh, reply.slice(0, end));
      if (shown(live) !== shown(fresh)) {
        failures.push(`streamed reply differs from a fresh render (${name}, ${end} of ${reply.length} characters)`);
        break;
      }
    }
    if (name === "a link before a table") {
      if (live.querySelectorAll(".web-ref .web-copy").length !== 1) failures.push("missing or duplicate link copy");
      if (live.querySelectorAll("table tbody td").length !== 2) failures.push("table lost its unframed row");
    }
    live.remove();
  }
  return failures;
}

async function run() {
  const binary = process.env.FREEHAND_BIN || path.resolve(__dirname, "../../target/debug/freehand");
  const home = path.join(temp, "home"), cwd = path.join(temp, "work");
  fs.mkdirSync(home);
  const env = { PATH: process.env.PATH, HOME: temp, FREEHAND_HOME: home, SHELL: "/bin/bash" };
  execFileSync("git", ["init", "-q", "-b", "feature/mobile-navigation", cwd], { env });
  const id = "20261212-152000-abc123";
  const session = path.join(home, "sessions", id);
  fs.mkdirSync(session, { recursive: true });
  const config = {
    model: "gpt-6.1-sol", auth: "none", api_base: "http://127.0.0.1:1/v1", session_titles: "off",
  };
  fs.writeFileSync(path.join(home, "config.json"), JSON.stringify(config));
  fs.writeFileSync(path.join(session, "session.json"), JSON.stringify({ id, cwd, interactive: true }));
  fs.writeFileSync(path.join(session, "config.json"), JSON.stringify({ ...config, workdir: cwd }));
  const server = spawn(binary, ["web", "--json"], { cwd, env, stdio: ["ignore", "pipe", "ignore"] });
  const stopped = once(server, "exit");
  const timeout = setTimeout(() => { console.error("Mobile test timed out"); server.kill(); app.exit(1); }, 30000);
  try {
    const lines = createInterface({ input: server.stdout });
    const [address] = await Promise.race([once(lines, "line"), stopped]);
    if (typeof address !== "string") throw new Error("Freehand exited before announcing its address");
    const url = JSON.parse(address).url + "#" + id;
    const win = new BrowserWindow({ show: false, webPreferences: { backgroundThrottling: false } });
    const page = win.webContents;
    await win.loadURL("about:blank");
    page.debugger.attach();
    await page.debugger.sendCommand("Emulation.setTouchEmulationEnabled", { enabled: true });
    await page.debugger.sendCommand("Emulation.setEmulatedMedia", {
      features: [{ name: "prefers-reduced-motion", value: "reduce" }],
    });
    const failures = [];
    // A short viewport reproduces the space left above Android's on-screen keyboard.
    for (const [width, height] of [[320, 568], [390, 844], [412, 915], [375, 315], [844, 230]]) {
      await page.debugger.sendCommand("Emulation.setDeviceMetricsOverride", {
        width, height, deviceScaleFactor: 2, mobile: true,
      });
      await win.loadURL(url).catch(() => { throw new Error("Could not load Freehand"); });
      const problems = await page.executeJavaScript(`(${checkPage})(${height < 400})`);
      failures.push(...problems.map(problem => `${width}×${height}: ${problem}`));
    }
    failures.push(...await page.executeJavaScript(`(${checkStreaming})()`));
    assert(!failures.length, failures.join("\n"));
    console.log("Mobile layout and streamed reply checks passed");
  } finally {
    server.kill();
    await stopped;
    clearTimeout(timeout);
  }
}

app.whenReady().then(run).then(() => app.exit(0), err => { console.error(err.message); app.exit(1); });
