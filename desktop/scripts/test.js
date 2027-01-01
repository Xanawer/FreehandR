// Test the real main process with an in-memory window. No Electron, provider or running service is needed.
"use strict";
const assert = require("node:assert/strict");
const { randomBytes } = require("node:crypto");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");
const main = fs.readFileSync(path.join(__dirname, "..", "main.js"), "utf8");
const recovery = require("../recovery");
const { Screen } = require("../../assets/web/terminal");

test("styling at the right margin still wraps, and a wide character never leaves half a cell", () => {
  const screen = new Screen(3, 10);
  screen.write("0123456789\x1b[31m\x1b[?25hZ");
  assert.equal(screen.text(), "0123456789\nZ");
  screen.write("\r界abc\r\x1b[2GX");
  assert.equal(screen.text(), "0123456789\n Xabc");
  assert.deepEqual(screen.runs()[1].filter(run => run.cursor).map(run => run.text), ["a"]);
});

test("a resize restores clipped output unless the shell overwrote it", () => {
  const screen = new Screen(4, 12);
  screen.write("123456789界");
  screen.resize(4, 10);
  assert.equal(screen.text(), "123456789");
  assert.equal(screen.runs()[0].map(run => run.text).join(""), "123456789 ");
  screen.resize(4, 12);
  assert.equal(screen.text(), "123456789界");
  screen.resize(4, 10);
  screen.write("\r\x1b[9CX");
  screen.resize(4, 12);
  assert.equal(screen.text(), "123456789X");
});

test("repeatedly growing and shrinking the terminal reuses scrollback slots in order", () => {
  const screen = new Screen(2, 10);
  screen.scrollbackMax = 3;
  screen.write("A\r\nB\r\nC");
  for (const line of ["D", "E", "F", "G"]) {
    const before = screen.text(true);
    screen.resize(3, 12);
    screen.resize(2, 10);
    assert.equal(screen.text(true), before);
    screen.write("\r\n" + line);
  }
  assert.equal(screen.text(true), "C\nD\nE\nF\nG");
  assert.equal(screen.runs().length, 5);
});

test("a full-screen program can resize and save its cursor without losing the shell's scrollback", () => {
  const screen = new Screen(8, 20);
  const lines = ["one", "two", "three", "four", "five", "six", "seven", "$ "];
  screen.write(lines.join("\r\n") + "\x1b[?1049h\x1b[2;5H\x1b7");
  screen.resize(4, 20);
  screen.write("\x1b[?1049lx");
  assert.equal(screen.text(true), lines.join("\n") + "x");
  assert.deepEqual([screen.x, screen.y], [3, 3]);
});

function launch(args = [], options = {}) {
  const app = Object.assign(new EventEmitter(), {
    isPackaged: true, requestSingleInstanceLock: () => true, whenReady: () => new Promise(() => {}),
    getPath: () => "/profile",
  });
  const env = { PATH: "/installed" };
  const files = new Set(["/installed/freehand"]);
  const sent = [], starts = [], handlers = new Map();
  let next = "http://127.0.0.1:8888/?token=" + randomBytes(24).toString("base64url");
  let win;
  class Window extends EventEmitter {
    constructor() {
      super();
      win = this;
      this.webContents = Object.assign(new EventEmitter(), {
        send: (...args) => sent.push(args), setWindowOpenHandler() {}, isLoadingMainFrame: () => this.loading,
      });
    }
    loadURL(url) { this.hash = new URL(url).hash; this.loading = true; }
    loaded() { this.loading = false; this.webContents.emit("did-finish-load"); }
    show() {}
    isDestroyed() { return false; }
    isMinimized() { return true; }
    restore() { this.restored = true; }
    focus() { this.focused = true; }
  }
  const context = vm.createContext({
    __dirname: "/repo/desktop", URL, setTimeout, clearTimeout, setInterval() {}, AbortSignal, fetch: options.fetch,
    process: { argv: args, env, platform: "darwin", resourcesPath: "/resources" },
    require(name) {
      if (name === "electron") return { app, BrowserWindow: Window, ...options.electron,
        ipcMain: { on() {}, handle(action, fn) { handlers.set(action, fn); } } };
      if (name === "./notice") return { createNotices: () => ({}) };
      if (name === "./recovery") return options.recovery || { read: () => ({}) };
      if (name === "node:fs") return {
        constants: fs.constants, readFileSync: () => JSON.stringify({ session: "#previous" }),
        promises: options.fs,
        accessSync(file) { if (!files.has(file)) throw new Error("missing"); },
      };
      if (name === "node:os") return { homedir: () => "/home" };
      if (name === "node:child_process") return { spawn(bin, args) {
        starts.push([bin, ...args]);
        const child = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter() });
        queueMicrotask(() => {
          const line = JSON.stringify({ url: next });
          child.stdout.emit("data", line.slice(0, 5));
          child.emit("exit", 0);
          child.stdout.emit("data", line.slice(5) + "\n");
          child.emit("close", 0);
        });
        return child;
      } };
      if (name === "node:path") return path;
      throw new Error("Unexpected dependency");
    },
  });
  vm.runInContext(main, context);
  return { app, env, files, starts, sent, cli: context.findFreehand,
    replay: context.replayRecovery,
    thumbnail: file => handlers.get("file-thumbnail")({ sender: win.webContents, senderFrame: { url: next } }, file),
    second: (id) => app.emit("second-instance", {}, ["app", "--freehand-session=" + id]),
    async open() { await context.launchWithRecovery(); return win; },
    start(url) { next = url; return context.startServer("/bin/freehand"); } };
}

test("a missing Rust build never selects the installation on PATH", () => {
  const { app, cli, env, files } = launch();
  assert.equal(cli(), null);
  files.add("/resources/freehand/freehand");
  assert.equal(cli(), "/resources/freehand/freehand");
  app.isPackaged = false;
  files.add("/repo/target/debug/freehand");
  assert.equal(cli(), "/repo/target/debug/freehand");
  files.add("/repo/target/release/freehand");
  assert.equal(cli(), "/repo/target/release/freehand");
  env.FREEHAND_BIN = "/explicit/freehand";
  assert.equal(cli(), env.FREEHAND_BIN);
  env.FREEHAND_BIN = "./freehand";
  assert.equal(cli(), null);
});

test("an explicit session wins over saved state, including while a window opens", async () => {
  const h = launch(["--freehand-session=20261212-102400-def456"]);
  h.env.FREEHAND_BIN = "/rust/freehand";
  const win = await h.open();
  assert.equal(win.hash, "#20261212-102400-def456");
  h.second("waiting");
  assert.equal(h.sent.length, 0);
  win.loaded();
  h.second("current");
  h.second("../bad");
  assert.ok(win.focused && win.restored);
  assert.deepEqual(h.starts, [["/rust/freehand", "web", "--background"]]);
  assert.deepEqual(h.sent, [["command", "session", "waiting"], ["command", "session", "current"]]);
});

test("bad initial arguments leave the previous conversation in place", async () => {
  const h = launch(["--freehand-session=bad?other"]);
  h.env.FREEHAND_BIN = "/rust/freehand";
  assert.equal((await h.open()).hash, "#previous");
});

test("document thumbnails keep the aspect ratio returned by the OS", async () => {
  let box;
  const nativeImage = { async createThumbnailFromPath(file, size) {
    box = { ...size };
    return { isEmpty: () => false, toDataURL: () => "stretched", toPNG: () => Buffer.from("page") };
  } };
  const h = launch([], { electron: { nativeImage }, fs: { stat: async () => ({ isFile: () => true, size: 300 }) } });
  h.env.FREEHAND_BIN = "/rust/freehand";
  await h.open();
  assert.equal(await h.thumbnail("/project/page.pdf"), "data:image/png;base64,cGFnZQ==");
  assert.deepEqual(box, { width: 320, height: 320 });
});

test("recovery removes duplicate pixels on send and only acknowledges the version it saved", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "freehand-recovery-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const file = path.join(root, "recovery.json");
  const http = fs.readFileSync(path.join(__dirname, "../../src/web/http.rs"), "utf8");
  assert.equal(recovery.SERVICE_MAX, Number(/BODY_LIMIT: usize = ([\d_]+)/.exec(http)[1].replaceAll("_", "")));
  const image = { data: "YWJj", url: "data:image/png;base64,YWJj" };
  const pending = { "freehand.draftImages": { first: [image], removed: null }, "freehand.drafts": { s: "notes" } };
  recovery.save(file, pending);
  const backup = recovery.preserve(file, pending);
  recovery.save(file, { "freehand.drafts": { s: "newer" } });
  recovery.ack(file, pending);
  assert.deepEqual(recovery.read(backup), pending);
  assert.equal(fs.statSync(backup).mode & 0o777, 0o600);
  assert.deepEqual(recovery.read(file), { "freehand.drafts": { s: "newer" } });
  assert.deepEqual(recovery.forService(pending)["freehand.draftImages"], { first: [{ data: "YWJj" }], removed: null });
});

test("one refused image draft cannot prevent startup or discard other drafts", async () => {
  for (const refusal of [400, 413, "too big"]) {
    const saved = [], notices = [], backups = [];
    const large = { a: [{ data: "x".repeat(500) }] }, small = { b: [{ data: "YWJj" }] };
    const text = { "freehand.drafts": { a: "keep" } };
    const pending = { "freehand.draftImages": { ...large, ...small }, ...text };
    const acknowledged = [];
    const h = launch([], {
      recovery: {
        ...recovery, read: () => pending, ack: (_, patch) => {
          if (patch["freehand.draftImages"]?.a) assert.equal(backups.length, 1);
          acknowledged.push(structuredClone(patch));
        },
        fits: body => refusal !== "too big" || JSON.stringify(body).length <= 400,
        preserve: (_, patch) => { backups.push(structuredClone(patch)); return "/backup"; },
      },
      fetch: async (_, request) => {
        const { changes } = JSON.parse(request.body);
        if (changes["freehand.draftImages"]?.a) {
          assert.notEqual(refusal, "too big");
          return { ok: false, status: refusal, json: async () => ({ error: "Draft rejected" }) };
        }
        saved.push(changes);
        return { ok: true, json: async () => ({}) };
      },
      electron: { dialog: { async showMessageBox(options) {
        assert.equal(options.type, "warning", options.detail);
        notices.push(options);
        return { response: 0 };
      } } },
    });
    h.env.FREEHAND_BIN = "/rust/freehand";
    assert.equal((await h.open()).hash, "#previous");
    assert.deepEqual(saved, [text, { "freehand.draftImages": small }]);
    assert.deepEqual(backups, [{ "freehand.draftImages": large }]);
    assert.deepEqual(acknowledged, [text, { "freehand.draftImages": small }, { "freehand.draftImages": large }]);
    assert.equal(notices.length, 1);
  }
});

test("a transient service failure leaves the recovery copy for another try", async () => {
  let pending = {};
  const h = launch([], {
    recovery: { ...recovery, read: () => pending, ack: () => assert.fail("unexpected ack"),
      preserve: () => assert.fail("unexpected backup") },
    fetch: async () => ({ ok: false, status: 503, json: async () => ({ error: "Service restarting" }) }),
  });
  h.env.FREEHAND_BIN = "/rust/freehand";
  await h.open();
  pending = { "freehand.drafts": { a: "retry" } };
  await assert.rejects(h.replay(), /Service restarting/);
});

test("refuse incompatible service addresses without disclosing them", async () => {
  const h = launch();
  const key = randomBytes(24).toString("base64url");
  const valid = "http://127.0.0.1:8888/?token=" + key;
  for (const url of [valid.replace("127.0.0.1", "example.invalid"), valid + "#x", valid + "&token=" + key,
    "http://127.0.0.1:8888/"]) {
    await assert.rejects(h.start(url), (e) => e.message.includes("no valid") && !e.message.includes(key));
  }
});

test("recovery WAL repairs torn trailing records and never resurrects acked drafts on compaction crash", () => {
  const os = require("node:os");
  const recoveryPath = require.resolve(path.join(__dirname, "..", "recovery.js"));
  const freshRecovery = () => {
    delete require.cache[recoveryPath];
    return require(recoveryPath);
  };
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "fh-rec-crash-"));
  const file = path.join(dir, "draft-recovery.json");
  const wal = file + ".log";
  try {
    const big = "X".repeat(200_000);
    // Blocker 1: torn WAL tail without trailing newline must be repaired before the next save appends.
    let rec = freshRecovery();
    rec.save(file, { "freehand.draftImages": { s0: [big] } });
    rec.save(file, { "freehand.drafts": { s1: "before-crash" } });
    fs.appendFileSync(wal, '{"g":"stale","op":"s","c":{"freehand.drafts":{"s2":"torn');
    rec = freshRecovery();
    rec.save(file, { "freehand.drafts": { s3: "after-recovery" } });
    rec = freshRecovery();
    const afterTorn = rec.read(file);
    assert.equal(afterTorn["freehand.drafts"].s1, "before-crash");
    assert.equal(afterTorn["freehand.drafts"].s3, "after-recovery");
    assert.equal(afterTorn["freehand.drafts"].s2, undefined);

    // Blocker 2: crash after compaction rename before unlinking old WAL must never resurrect acked drafts.
    const oldWal = fs.readFileSync(wal);
    rec.ack(file, {
      "freehand.draftImages": { s0: [big] },
      "freehand.drafts": { s1: "before-crash", s3: "after-recovery" },
    });
    assert.equal(fs.existsSync(wal), false);
    // Simulate a crash right after renameSync(tmp, file) and before unlinkSync(wal) by restoring the old WAL.
    fs.writeFileSync(wal, oldWal);
    rec = freshRecovery();
    assert.deepEqual(rec.read(file), {});

    // Round 2 blocker: transient WAL read error must propagate and never poison cache or let ack discard unread drafts.
    rec = freshRecovery();
    rec.save(file, { "freehand.draftImages": { s0: [big] } });
    rec.save(file, { "freehand.drafts": { s4: "unread-wal-draft" } });
    rec = freshRecovery();
    const origRead = fs.readFileSync;
    let failOnce = true;
    fs.readFileSync = function patchedRead(target, ...rest) {
      if (failOnce && target === wal) {
        failOnce = false;
        const err = new Error("transient WAL I/O failure");
        err.code = "EIO";
        throw err;
      }
      return origRead.call(this, target, ...rest);
    };
    try {
      assert.throws(() => rec.read(file), /transient WAL I\/O failure/);
    } finally {
      fs.readFileSync = origRead;
    }
    assert.equal(rec.read(file)["freehand.drafts"].s4, "unread-wal-draft");
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
