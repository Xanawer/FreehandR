// Freehand's desktop app: a window around `freehand web`.
//
// The shell has no agent logic. It asks the bundled (or development) CLI for the browser interface's server running
// in the background (`freehand web --background`, which starts one when there is none), and shows its page. The
// server outlives the app: quitting it, or closing its window, leaves running turns running, and opening it again
// shows them. The server ends by itself once idle. Sessions, settings and credentials are the terminal's, in
// ~/.freehand.
const { app, BrowserWindow, Menu, dialog, ipcMain, shell, nativeImage, nativeTheme, screen } = require("electron");
const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const ICON = path.join(__dirname, "icon.png");
// macOS draws an icon as it is given, so the Dock's has the margin every Mac icon has; the full one would look large
const DOCK_ICON = path.join(__dirname, "..", "assets", "icon-mac.png");
const SMOKE = process.env.FREEHAND_DESKTOP_SMOKE === "1";   // load the page, report, quit: for checking a build
const recovery = require("./recovery");
const { createNotices } = require("./notice");
const INSTALL = "cargo build --locked --release";
let win = null;
let unseenTurns = 0;
let serviceBin = null, restarting = null, serviceStale = false;
let address = null;                                   // the page's address, token included
let allowedOrigin = null;                             // updated whenever keepServer starts a server on a new port

// The command in PATH may belong to the Python installation. Use the Rust build next to this shell.
function findFreehand() {
  const explicit = process.env.FREEHAND_BIN;
  if (explicit) return path.isAbsolute(explicit) ? explicit : null;
  const built = app.isPackaged ? [path.join(process.resourcesPath, "freehand", "freehand")]
    : ["release", "debug"].map((profile) => path.resolve(__dirname, "..", "target", profile, "freehand"));
  for (const candidate of [...built, readState().cli]) {
    if (!candidate || !path.isAbsolute(candidate)) continue;
    try {
      fs.accessSync(candidate, fs.constants.X_OK);
      return candidate;
    } catch { /* missing or moved */ }
  }
  return null;
}

const statePath = () => path.join(app.getPath("userData"), "state.json");

function requestedSession(args = []) {
  const prefix = "--freehand-session=";
  const id = args.find((arg) => arg.startsWith(prefix))?.slice(prefix.length) || "";
  return /^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/.test(id) ? id : "";
}
let selected = requestedSession(process.argv);

// What the app keeps between starts: the folder last worked in, and where the window was.
let cachedState = null;
let stateWriteTimer = null;
let stateDirty = false;
function readState() {
  if (cachedState) return cachedState;
  try {
    const state = JSON.parse(fs.readFileSync(statePath(), "utf8"));
    cachedState = state && typeof state === "object" ? state : {};
  } catch {
    cachedState = {};                                 // first start
  }
  return cachedState;
}

function flushStateSync() {
  if (stateWriteTimer) { clearTimeout(stateWriteTimer); stateWriteTimer = null; }
  if (!stateDirty || !cachedState) return;
  stateDirty = false;
  try {
    fs.mkdirSync(path.dirname(statePath()), { recursive: true });
    fs.writeFileSync(statePath(), JSON.stringify(cachedState) + "\n");
  } catch {
    // not worth stopping for
  }
}

function remember(changes) {
  const state = { ...readState(), ...changes };
  cachedState = state;
  stateDirty = true;
  if (!fs.promises) { flushStateSync(); return; }
  if (stateWriteTimer) return;
  stateWriteTimer = setTimeout(() => {
    stateWriteTimer = null;
    if (!stateDirty) return;
    stateDirty = false;
    const file = statePath();
    const body = JSON.stringify(cachedState) + "\n";
    fs.promises.mkdir(path.dirname(file), { recursive: true })
      .then(() => fs.promises.writeFile(file, body))
      .catch(() => {});
  }, 150);
}

const isFolder = (folder) => {
  try {
    return typeof folder === "string" && fs.statSync(folder).isDirectory();
  } catch {
    return false;
  }
};
const selectedFolder = () => {
  const { folder } = readState();
  return isFolder(folder) ? folder : null;
};
const lastFolder = () => selectedFolder() || os.homedir();
const rememberFolder = (folder) => { if (folder === null || isFolder(folder)) remember({ folder }); };

// Resolves to the page's address and whether a busy older build is still serving it.
function startServer(bin) {
  return new Promise((resolve, reject) => {
    let out = "";
    const run = spawn(bin, ["web", "--background"], { cwd: lastFolder(), stdio: ["ignore", "pipe", "pipe"] });
    const timer = setTimeout(() => { run.kill();
      reject(new Error("Local service startup timed out (45 seconds).")); }, 45000);
    run.on("error", (error) => { clearTimeout(timer); reject(error); });
    run.stdout.on("data", (chunk) => { out += chunk; });
    run.stderr.resume?.();
    run.on("close", (code) => {
      clearTimeout(timer);
      try {
        if (code !== 0) throw new Error("The service did not start.");
        const server = JSON.parse(out.split("\n")[0]);
        const url = new URL(server.url);
        if (url.protocol !== "http:" || url.hostname !== "127.0.0.1" || url.pathname !== "/" || !url.port
          || url.username || url.password || url.hash || !/^\?token=[a-zA-Z0-9_-]+$/.test(url.search))
          throw new Error("The CLI returned an invalid local service address.");
        resolve({ url: url.href, stale: server.stale === true });
      } catch {
        reject(new Error(`The Rust CLI returned no valid local service address (exit ${code}).`));
      }
    });
  });
}

// While the app is open it keeps the server alive and recovers it if it stops answering. A busy older build is
// replaced once idle; ensure() checks again before stopping it, since another window may have started a task.
function keepServer(bin) {
  let misses = 0, checking = false;
  setInterval(async () => {
    if (!address || !win || restarting || checking) return;
    checking = true;
    try {
      let replace = false;
      const url = new URL(address);
      try {
        const reply = await fetch(`${url.origin}/api/ping`,
          { headers: { Authorization: `Bearer ${url.searchParams.get("token")}` }, signal: AbortSignal.timeout(5000) });
        misses = reply.ok ? 0 : misses + 1;
        if (reply.ok && serviceStale) replace = (await reply.json()).busy === false;
      } catch {
        misses += 1;
      }
      if (replace || misses >= 2) {
        misses = 0;
        try {
          await restartService(false, bin);
        } catch {
          // tried again in a minute
        }
      }
    } finally { checking = false; }
  }, 60_000);
}

function showServiceUpdate() {
  if (!win || !serviceStale) return;
  const message = "The app was updated. The local service will switch to the new version when running tasks finish.";
  // The running service may still be serving a page from before language packs were added.
  win.webContents.executeJavaScript(`notice(window.freehandI18n?.translate(${JSON.stringify(message)})
    ?? ${JSON.stringify(message)});`)
    .catch(() => {});
}

// Asks the page to do something its own keys also do: "new", "settings", "find" (sessions), "findtext", "findnext",
// "findprev" (the conversation), "sidebar", or "folder" with a path.
const tell = (name, value) => { if (win) win.webContents.send("command", name, value); };

async function pickFolder() {
  const picked = await dialog.showOpenDialog(win, { properties: ["openDirectory", "createDirectory"] });
  if (picked.canceled || !picked.filePaths.length) return null;
  rememberFolder(picked.filePaths[0]);
  return picked.filePaths[0];
}

function buildMenu() {
  const mac = process.platform === "darwin";
  const shortcuts = readState().shortcuts || {};
  const accelerator = (name, fallback) => (shortcuts[name] || fallback).replace("Mod", "CmdOrCtrl");
  const settings = { label: "Settings…", accelerator: accelerator("settings", "Mod+,"), click: () => tell("settings") };
  // Electron's zoomIn answers to Ctrl+Plus, which a keyboard types as Ctrl+Shift+=. Ctrl+= zooms in as it does in a
  // browser, and so do the number pad's keys.
  const zoomKeys = mac ? [] : [["zoomIn", "CmdOrCtrl+="], ["zoomIn", "CmdOrCtrl+numadd"],
    ["zoomOut", "CmdOrCtrl+numsub"]].map(([role, accelerator]) => ({ role, accelerator, visible: false }));
  Menu.setApplicationMenu(Menu.buildFromTemplate([
    ...(mac ? [{ role: "appMenu", submenu: [{ role: "about" }, { type: "separator" }, settings,
                                             { type: "separator" }, { role: "hide" }, { role: "hideOthers" },
                                             { role: "unhide" }, { type: "separator" }, { role: "quit" }] }] : []),
    { label: "File", submenu: [
      { label: "New Session", accelerator: accelerator("new", "Mod+N"), click: () => tell("new") },
      { label: "Open Folder…", accelerator: "CmdOrCtrl+O",
        click: async () => { const folder = await pickFolder(); if (folder) tell("folder", folder); } },
      { label: "Go Anywhere…", accelerator: accelerator("switcher", "Mod+K"), click: () => tell("find") },
      ...(mac ? [] : [{ type: "separator" }, settings, { type: "separator" }, { role: "quit" }]),
    ] },
    { label: "Edit", submenu: [
      { role: "undo" }, { role: "redo" }, { type: "separator" }, { role: "cut" }, { role: "copy" },
      { role: "paste" }, { role: "selectAll" }, { type: "separator" },
      // Electron has no find of its own: the page's looks through the conversation, folded work included
      { label: "Find…", accelerator: "CmdOrCtrl+F", click: () => tell("findtext") },
      { label: "Find Next", accelerator: "CmdOrCtrl+G", click: () => tell("findnext") },
      { label: "Find Previous", accelerator: "CmdOrCtrl+Shift+G", click: () => tell("findprev") },
    ] },
    { label: "View", submenu: [
      ...[["files", "Files", "Alt+1"], ["git", "Git", "Alt+2"], ["terminal", "Terminal", "Alt+3"],
        ["tasks", "Inbox", "Alt+4"], ["health", "Service Health", "Alt+5"]].map(([key, label, fallback]) => ({
          label, accelerator: accelerator(key, fallback), click: () => tell("workbench", key),
        })),
      { type: "separator" }, { label: "Toggle Sidebar", accelerator: accelerator("sidebar", "Mod+B"),
        click: () => tell("sidebar") },
                               { type: "separator" }, { role: "reload" }, { role: "toggleDevTools" },
                               { type: "separator" },
                               { role: "resetZoom" }, { role: "zoomIn" }, { role: "zoomOut" }, ...zoomKeys,
                               { type: "separator" }, { role: "togglefullscreen" }] },
    { role: "windowMenu" },
    { label: "Help", submenu: [
      { label: "Service Health & Recovery", click: () => tell("workbench", "health") },
    ] },
  ]));
}

function createWindow(url) {
  allowedOrigin = new URL(url).origin;
  const bounds = readState().bounds || {};
  win = new BrowserWindow({
    width: bounds.width || 1280, height: bounds.height || 860, x: bounds.x, y: bounds.y, minWidth: 420,
    // shown once the page has drawn its first frame, never as an empty window first; until then, and while it is
    // resized, the window is the colour of the system's appearance
    minHeight: 480, show: false, title: "FreehandR", icon: ICON,
    backgroundColor: nativeTheme?.shouldUseDarkColors ? "#0f0f11" : "#ffffff",
    // on macOS the page draws its own top edge and the window's buttons sit in the sidebar
    ...(process.platform === "darwin" ? { titleBarStyle: "hiddenInset" } : {}),
    webPreferences: { preload: path.join(__dirname, "preload.js"), contextIsolation: true, nodeIntegration: false,
                      sandbox: true },
  });
  if (!app.isPackaged) {
    require("./development").install(win.webContents.session,
      path.join(__dirname, "..", "assets", "web"), () => allowedOrigin);
  }
  win.on("close", () => { if (!SMOKE && !win.isFullScreen()) remember({ bounds: win.getNormalBounds() }); });
  win.on("focus", () => {
    notices.clear();
    unseenTurns = 0;
    if (app.dock) app.dock.setBadge("");
    win.flashFrame(false);
  });
  // The window shows Freehand's own page and nothing else: links the model writes open in the browser.
  win.webContents.setWindowOpenHandler(({ url: target }) => {
    if (/^https?:\/\//.test(target)) shell.openExternal(target);
    return { action: "deny" };
  });
  win.webContents.on("context-menu", (_, { isEditable, selectionText, editFlags }) => {
    if (isEditable) {
      Menu.buildFromTemplate([
        { role: "undo", enabled: editFlags.canUndo }, { role: "redo", enabled: editFlags.canRedo },
        { type: "separator" },
        { role: "cut", enabled: editFlags.canCut }, { role: "copy", enabled: editFlags.canCopy },
        { role: "paste", enabled: editFlags.canPaste },
        { type: "separator" }, { role: "selectAll", enabled: editFlags.canSelectAll },
      ]).popup({ window: win });
    } else if (selectionText && editFlags.canCopy) {
      Menu.buildFromTemplate([{ role: "copy" }]).popup({ window: win });
    }
  });
  win.webContents.on("will-navigate", (event, target) => {
    let targetOrigin = "";
    try { targetOrigin = new URL(target).origin; } catch { targetOrigin = ""; }
    if (targetOrigin !== allowedOrigin) {
      event.preventDefault();
      if (/^https?:\/\//.test(target)) shell.openExternal(target);
    }
  });
  let pendingSession = "";
  win.webContents.on("did-finish-load", () => {
    if (pendingSession) tell("session", pendingSession);
    pendingSession = "";
  });
  win.on("open-session", (id) => {
    if (win.webContents.isLoadingMainFrame()) pendingSession = id;
    else tell("session", id);
  });
  if (SMOKE) {
    win.webContents.once("did-finish-load", async () => {
      const opened = selected ? `view.session === ${JSON.stringify(selected)}` : "true";
      await win.webContents.executeJavaScript("new Promise(resolve => {const started = Date.now(); " +
        "const ready = () => typeof view !== 'undefined' && view.overview && " + opened + "; " +
        "const check = () => ready() || Date.now() - started > 10000 " +
        "? resolve() : setTimeout(check, 100); check();})");
      const report = await win.webContents.executeJavaScript(
        "({title: document.title, page: Boolean(document.getElementById('app')), " +
        "bridge: typeof window.freehandDesktop?.pickFolder, about: document.getElementById('about')?.textContent, " +
        "headerButtons: document.querySelectorAll('.head-tools > button').length, " +
        "workspaceOverview: Boolean(document.querySelector('.workspace-menu.icon')), " +
        "ready: typeof view !== 'undefined' && Boolean(view.overview), " +
        "opened: typeof view !== 'undefined' && " + opened + ", signedIn: !location.search.includes('token=')})");
      if (process.env.FREEHAND_DESKTOP_SHOT) {        // a picture of the window, for looking at a build
        fs.writeFileSync(process.env.FREEHAND_DESKTOP_SHOT, (await win.webContents.capturePage()).toPNG());
      }
      console.log(JSON.stringify(report));
      app.exit(report.page && report.ready && report.opened && report.bridge === "function" ? 0 : 1);
    });
  }
  if (!SMOKE) {
    let shown = false;
    const reveal = () => {
      if (shown || !win || win.isDestroyed()) return;
      shown = true;
      win.show();
    };
    win.once("ready-to-show", reveal);
    // a page that failed to load, or never drew, still gets its window
    win.webContents.once("did-finish-load", reveal);
    win.webContents.once("did-fail-load", reveal);
  }
  win.webContents.on("did-finish-load", showServiceUpdate);
  win.loadURL(url);
  win.webContents.on("did-navigate-in-page", (_event, target, isMainFrame) => {
    if (isMainFrame) {
      const url = new URL(target);
      if (url.origin === allowedOrigin) remember({ session: url.hash });
    }
  });
  win.on("closed", () => { win = null; notices.close(); });
}

ipcMain.handle("pick-folder", (event) => { assertTrusted(event); return pickFolder(); });
ipcMain.handle("last-folder", (event) => { assertTrusted(event); return selectedFolder(); });
ipcMain.on("folder", (event, folder) => { if (trusted(event)) rememberFolder(folder); });
ipcMain.on("focus", (event) => {                     // a notification of the page was clicked
  if (!trusted(event) || !win) return;
  if (win.isMinimized()) win.restore();
  win.show();
  win.focus();
});
// A turn ended out of sight, with notifications on: Freehand's own card (notice.js), which needs no signature.
const notices = createNotices({ BrowserWindow, screen, platform: process.platform, onOpen(id) {
  if (!win) return;
  if (win.isMinimized()) win.restore();
  win.show();
  win.focus();
  if (id) tell("session", id);
} });
ipcMain.on("notify", (event, title, body, id, look) => {
  if (!trusted(event) || !win || win.isFocused()) return;
  look = look && typeof look === "object" ? look : {};
  void notices.show({ title: String(title || "FreehandR").slice(0, 200), body: String(body || "").slice(0, 500),
                      id: String(id || ""), ok: Boolean(look.ok), dark: Boolean(look.dark),
                      lang: String(look.lang || "en").slice(0, 16) });
});
ipcMain.on("notice-resize", (event, height) => notices.resized(event.sender, height));
ipcMain.on("notice-open", (event, id) => notices.clicked(event.sender, id));
ipcMain.on("notice-pointer", (event, over) => notices.pointer(event.sender, over));
ipcMain.on("attention", (event) => {                 // a turn ended while the person was looking elsewhere
  if (!trusted(event) || !win || win.isFocused()) return;
  unseenTurns += 1;
  if (app.dock) app.dock.setBadge(String(unseenTurns)); else win.flashFrame(true);
});

// A check of a build is an app of its own: with the app's folder it would find the open app's lock and quit at once,
// reporting nothing, as if it had passed (and bring the open app's window forward).
if (SMOKE) app.setPath("userData", fs.mkdtempSync(path.join(os.tmpdir(), "freehand-smoke-")));
if (!app.requestSingleInstanceLock()) {
  app.quit();
} else {
  app.on("second-instance", (_event, args) => {
    const id = requestedSession(args);
    if (!win) { if (id) selected = id; return; }
    if (win.isMinimized()) win.restore();
    win.focus();
    if (id) win.emit("open-session", id);
  });
  app.on("before-quit", () => { app.isQuitting = true; flushStateSync(); });   // the server and its running turns carry on
  app.on("window-all-closed", () => app.quit());
  app.whenReady().then(async () => {
    if (app.dock && !app.isPackaged) app.dock.setIcon(DOCK_ICON);   // run from source, the Dock would show Electron's
    buildMenu();
    await launchWithRecovery();
  });
}

const recoveryPath = () => path.join(app.getPath("userData"), "draft-recovery.json");
function trusted(event) {
  const source = event?.senderFrame?.url || "";
  try {
    return event.sender === win?.webContents && (!event.sender.mainFrame || event.senderFrame === event.sender.mainFrame)
      && new URL(source).origin === allowedOrigin;
  } catch { return false; }
}
function assertTrusted(event) {
  if (!trusted(event)) throw new Error("Untrusted window");
}
async function callService(route, body, url = address) {
  const base = new URL(url);
  const result = await fetch(base.origin + route, { method: body === undefined ? "GET" : "POST",
    headers: { Authorization: `Bearer ${base.searchParams.get("token")}`, "Content-Type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }), signal: AbortSignal.timeout(10000) });
  const data = await result.json();
  if (!result.ok) {
    const error = new Error(data.error || "The local service refused this operation.");
    error.status = result.status;
    throw error;
  }
  return data;
}
async function replayRecovery() {
  const changes = recovery.read(recoveryPath());
  if (!Object.keys(changes).length || await replay(changes)) return;
  // One draft that is too large must not take the other drafts out of the app with it.
  const refused = {};
  for (const part of recovery.parts(changes)) {
    if (await replay(part)) continue;
    for (const [key, value] of Object.entries(part)) {
      refused[key] = value && typeof value === "object" ? { ...refused[key], ...value } : value;
    }
  }
  if (!Object.keys(refused).length) return;
  // Retrying a rejected draft on every launch would keep the window from ever opening.
  const backup = recovery.preserve(recoveryPath(), refused);
  recovery.ack(recoveryPath(), refused);
  const answer = await dialog.showMessageBox({ type: "warning", title: "FreehandR",
    message: "Some unsaved changes could not be restored.",
    detail: `FreehandR saved a separate recovery copy at\n${backup}`,
    buttons: ["Continue", "Show in folder"], defaultId: 0, cancelId: 0 });
  if (answer.response === 1) shell.showItemInFolder(backup);
}
// False when the service will never take these changes; other failures are worth another try.
async function replay(changes) {
  const body = { changes: recovery.forService(changes) };
  // The service hangs up on a larger request before reading it, which looks like a lost connection here.
  if (!recovery.fits(body)) return false;
  try { await callService("/api/workbench/state", body); } catch (error) {
    if (error.status === 400 || error.status === 413) return false;
    throw error;
  }
  recovery.ack(recoveryPath(), changes);
  return true;
}
async function restartService(stop = true, bin = serviceBin) {
  if (restarting) return restarting;
  restarting = (async () => {
    const hash = win ? new URL(win.webContents.getURL()).hash : readState().session || "";
    if (win) await win.webContents.executeJavaScript(
      "keepDraft(); saveDrafts(); document.body.inert = true; notice('Reconnecting to the local service…'); " +
      "window.freehandStorage?.flush()");
    if (stop && address) {
      await callService("/api/shutdown", {});
      await new Promise((resolve) => setTimeout(resolve, 750));
    }
    const server = await startServer(bin);
    serviceStale = server.stale;
    if (server.stale && server.url === address) {
      showServiceUpdate();
      return;                                         // it became busy again: leave its page and stream in place
    }
    address = server.url;
    allowedOrigin = new URL(address).origin;
    await replayRecovery();
    if (win) await win.loadURL(address + hash);
  })();
  try { await restarting; } finally {
    restarting = null;
    if (win) win.webContents.executeJavaScript("document.body.inert = false").catch(() => {});
  }
}
async function launchWithRecovery() {
  let error = "";
  while (true) {
    serviceBin = findFreehand();
    if (serviceBin) {
      try {
        const server = await startServer(serviceBin);
        address = server.url;
        serviceStale = server.stale;
        await replayRecovery();
        const saved = readState().session;
        const previous = typeof saved === "string" && saved.startsWith("#") ? saved : "";
        createWindow(address + (selected ? "#" + selected : previous));
        keepServer(serviceBin);
        return;
      } catch (failure) { error = failure.message; }
    } else error = "The bundled CLI is missing. Reinstall FreehandR, or choose an existing CLI for development.";
    if (SMOKE) { app.exit(1); return; }
    const answer = await dialog.showMessageBox({ type: "error", title: "FreehandR recovery",
      message: "The local service could not start",
      detail: error + "\n\nConversations and credentials were not removed.",
      buttons: ["Retry", "Choose CLI…", "Open data folder", "Installation help", "Quit"], defaultId: 0, cancelId: 4 });
    if (answer.response === 4) { app.quit(); return; }
    if (answer.response === 1) {
      const chosen = await dialog.showOpenDialog({ title: "Choose the freehand executable", properties: ["openFile"] });
      if (!chosen.canceled && chosen.filePaths[0]) remember({ cli: chosen.filePaths[0] });
    }
    if (answer.response === 2) await shell.openPath(process.env.FREEHAND_HOME || path.join(os.homedir(), ".freehand"));
    if (answer.response === 3) await dialog.showMessageBox({ type: "info", message: "Development installation",
      detail: "Build the Rust executable from the root of the source checkout with\n\n" + INSTALL });
  }
}
ipcMain.handle("file-thumbnail", async (event, file) => {
  if (!trusted(event)) throw new Error("Untrusted window");
  // Ask the OS for a thumbnail, never launch the file or a document application. Unsupported types stay as icons.
  if (!["darwin", "win32"].includes(process.platform) || typeof file !== "string" || file.includes("\0")
    || !path.isAbsolute(file) || /^(?:\\\\|\/\/)/.test(file)
    || !/\.(pdf|xlsx?|ods|docx?|odt|pptx?|odp|pages|numbers|key)$/i.test(file)) return "";
  try {
    const stat = await fs.promises.stat(file);
    if (!stat.isFile() || stat.size > 64_000_000) return "";
    // On macOS toDataURL stretches the page to the requested box. PNG keeps the original proportions.
    const image = await nativeImage.createThumbnailFromPath(file, { width: 320, height: 320 });
    return image.isEmpty() ? "" : "data:image/png;base64," + image.toPNG().toString("base64");
  } catch { return ""; }
});
ipcMain.handle("save-as", async (event, name) => {
  if (!trusted(event)) throw new Error("Untrusted window");
  const result = await dialog.showSaveDialog(win, { defaultPath: path.basename(String(name || "artifact")) });
  return result.canceled ? null : result.filePath;
});
ipcMain.handle("restart-service", async (event) => {
  if (!trusted(event)) throw new Error("Untrusted window");
  await restartService(true);
  return { ok: true };
});
ipcMain.handle("save-ui-state", (event, changes) => {
  if (!trusted(event)) throw new Error("Untrusted window");
  recovery.save(recoveryPath(), changes);
});
ipcMain.handle("ack-ui-state", (event, changes) => {
  if (!trusted(event)) throw new Error("Untrusted window");
  recovery.ack(recoveryPath(), changes);
});
ipcMain.handle("set-shortcuts", (event, keys) => {
  if (!trusted(event) || !keys || typeof keys !== "object") throw new Error("Untrusted shortcut request");
  const allowed = new Set(["new", "switcher", "settings", "sidebar", "files", "git", "terminal", "tasks", "health",
    "panel"]);
  const values = Object.values(keys);
  if (new Set(values).size !== values.length || Object.entries(keys).some(([key, value]) => !allowed.has(key)
    || typeof value !== "string" || !/^(?:Mod\+)?(?:Alt\+)?(?:Shift\+)?[A-Z0-9,./;`=-]$/.test(value)
    || !value.includes("+") || ["Mod+Q", "Mod+W", "Mod+R", "Mod+L", "Mod+T", "Mod+C", "Mod+V", "Mod+X",
      "Mod+Z", "Mod+A"].includes(value))) throw new Error("Invalid or conflicting shortcut");
  remember({ shortcuts: keys });
  buildMenu();
});
