// Test the real main process with an in-memory window. No Electron, provider or running service is needed.
"use strict";
const assert = require("node:assert/strict");
const { randomBytes } = require("node:crypto");
const { EventEmitter } = require("node:events");
const fs = require("node:fs");
const path = require("node:path");
const { test } = require("node:test");
const vm = require("node:vm");
const main = fs.readFileSync(path.join(__dirname, "..", "main.js"), "utf8");

function launch(args = []) {
  const app = Object.assign(new EventEmitter(), {
    isPackaged: true, requestSingleInstanceLock: () => true, whenReady: () => new Promise(() => {}),
    getPath: () => "/profile",
  });
  const env = { PATH: "/installed" };
  const files = new Set(["/installed/freehand"]);
  const sent = [], starts = [];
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
    __dirname: "/repo/desktop", URL, setTimeout, clearTimeout, setInterval() {},
    process: { argv: args, env, platform: "darwin", resourcesPath: "/resources" },
    require(name) {
      if (name === "electron") return { app, BrowserWindow: Window, ipcMain: { on() {}, handle() {} } };
      if (name === "./notice") return { createNotices: () => ({}) };
      if (name === "./recovery") return { read: () => ({}) };
      if (name === "node:fs") return {
        constants: fs.constants, readFileSync: () => JSON.stringify({ session: "#previous" }),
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
