// Human-operated workbench. Nothing here runs an agent turn or silently adds text to the model's context.
"use strict";
(() => {
  const sections = [["files", "Files"], ["git", "Git"], ["terminal", "Terminal"],
    ["preview", "Web preview"], ["tasks", "Activity"], ["workspaces", "Workspaces"],
    ["usage", "Usage"], ["trash", "Trash"],
    ["skills", "Skills"], ["appearance", "Appearance"],
    ["health", "About"], ["compaction", "Context"], ["shortcuts", "Shortcuts"]];
  const prefs = recall("freehand.appearance", { font: "system", size: 14, density: "comfortable" });
  prefs.language ??= window.freehandI18n.browserLanguage();
  const { languages, tr } = window.freehandI18n;
  if (!languages.has(prefs.language)) prefs.language = "en";
  const label = (key) => { const s = sections.find((s) => s[0] === key); return tr(s[1]); };
  const defaultKeys = { new: "Mod+N", switcher: "Mod+K", settings: "Mod+,", sidebar: "Mod+B",
    files: "Alt+1", git: "Alt+2", terminal: "Mod+J", tasks: "Alt+4", health: "Alt+5", panel: "Mod+Alt+B" };
  let recordingKey = false;
  let cachedBindings = { ...defaultKeys, ...recall("freehand.keybindings", {}) };
  const syncKeys = () => {
    cachedBindings = { ...defaultKeys, ...recall("freehand.keybindings", {}) };
    desktop?.setShortcuts?.(cachedBindings).catch(() => toast("Native shortcut settings could not be updated."));
    const hint = $("new").querySelector("kbd");
    if (hint) hint.textContent = cachedBindings.new.replace("Mod+", MOD);
  };
  let selected = "files";
  // An unfinished message belongs to the repository across redraws and reloads.
  const commitDrafts = new Map(Object.entries(recall("freehand.commitDrafts", {})));
  function setCommitDraft(root, text) {
    if (text) commitDrafts.set(root, text);
    else commitDrafts.delete(root);
    keep("freehand.commitDrafts", Object.fromEntries(commitDrafts));
  }
  const filesAt = new Map();                          // the Files list's folder and options, per conversation
  // pages of the settings window (the workbench draws them there) and the settings tab each is on
  const settingsTab = { workspaces: "workspaces", usage: "usage", trash: "trash",
    skills: "skills", appearance: "appearance", health: "about", compaction: "context", shortcuts: "shortcuts" };
  const button = (text, run, cls = "") => {
    const node = el("button", "btn " + cls, text);
    node.type = "button";
    node.addEventListener("click", guard(async () => {
      node.disabled = true;
      try { await run(); } finally { node.disabled = false; }
    }));
    return node;
  };
  const text = (value, cls = "lede") => el("p", cls, value);
  // a settings page's pieces: a heading with tools beside it, a box, a box with its unit, a value read out
  const heading = (title, ...tools) => {
    const node = el("div", "section-head"), box = el("span", "section-tools");
    box.append(...tools);
    node.append(el("h3", "", title), box);
    return node;
  };
  const textBox = (value = "", type = "text", placeholder = "") => {
    const node = el("input");
    node.type = type;
    node.value = value ?? "";
    node.placeholder = placeholder;
    node.spellcheck = false;
    return node;
  };
  const iconButton = (glyph, title, run, cls = "") => {
    const node = el("button", `icon ${cls}`.trim());
    node.type = "button";
    node.append(icon(glyph));
    node.title = title;
    node.setAttribute("aria-label", title);
    node.addEventListener("click", guard(async () => {
      node.disabled = true;
      try { await run(); } finally { node.disabled = false; }
    }));
    return node;
  };
  const unit = (node, word) => { const box = el("span", "unit"); box.append(node, word); return box; };
  const value = (words) => el("span", "value", words);
  const actions = (note, ...buttons) => {
    const box = el("div", "settings-actions");
    if (note) box.append(el("span", "note", note));
    box.append(...buttons);
    return box;
  };
  const disclosure = (title, ...content) => {
    const box = el("details", "more-settings"), summary = el("summary");
    summary.append(icon("chev"), title);
    box.append(summary, ...content);
    return box;
  };
  // a shortcut as the system writes it: ⌥⌘B on a Mac, Ctrl+Alt+B elsewhere
  const pretty = (combo) => {
    const parts = combo.split("+"), key = parts.pop();
    if (MOD !== "⌘") return [...parts.map((p) => (p === "Mod" ? "Ctrl" : p)), key].join("+");
    return ["Alt", "Shift", "Mod"].filter((m) => parts.includes(m))
      .map((m) => ({ Alt: "⌥", Shift: "⇧", Mod: "⌘" })[m]).join("") + key;
  };
  const row = (...nodes) => { const n = el("div", "wb-row"); n.append(...nodes); return n; };
  const field = (title, value = "", type = "text") => {
    const wrap = el("label", "wb-field");
    const input = el(type === "textarea" ? "textarea" : "input");
    if (type !== "textarea") input.type = type;
    input.value = value;
    input.spellcheck = false;
    wrap.append(el("span", "", title), input);
    return { wrap, input };
  };
  const select = (options, value, change) => {
    const node = el("select");
    for (const [v, name] of options) { const opt = el("option", "", name); opt.value = v; node.append(opt); }
    node.value = value;
    if (change) node.addEventListener("change", () => change(node.value));
    return node;
  };
  const request = (name, data = {}, sid = view.session) => {
    const query = new URLSearchParams({ ...(sid ? { session: sid } : {}), ...data });
    return api(`/api/workbench/${name}?${query}`);
  };
  const post = async (name, data = {}, sid = view.session) => {
    const result = await api(`/api/workbench/${name}`, { session: sid, ...data });
    // Saving stays independent of the network, whichever editor submitted the connection.
    if (name === "connection" && result.check_required) checkConnection(result.id, sid, true);
    if (name === "connection" && data.operation === "delete") connectionChecks.delete(data.id);
    return result;
  };
  const connectionChecks = new Map();
  // the saved model list a connection is being edited to: ticking a checklist row edits only this map, so the
  // page is not redrawn (focus and scroll stay) and drafts of other connections are never touched
  const modelListDrafts = new Map();
  const updateConnectionChecks = () => document.querySelectorAll("[data-connection-check]")
    .forEach((node) => node.updateCheck());

  // Some servers send a shorter message for the same error. Keep the server text in English and diagnostics.
  const discoveryMessage = (error) => {
    if (document.documentElement.lang === "en") return error.message;
    const fallback = {
      discovery_unauthorized: "Authentication failed (HTTP 401). Check the API key or sign in again.",
      discovery_forbidden: "Access denied (HTTP 403). Check this credential's permissions.",
      discovery_timeout: "Connection check timed out. Try again later.",
      discovery_credentials: "Credentials are unavailable. Check the key variable or sign in again.",
      discovery_signin: "Could not refresh the sign-in. Check the network or sign in again.",
      discovery_network: "Could not reach the service. Check the address, network and TLS certificates.",
      discovery_unknown: "Could not load models. This service may not support model discovery; "
        + "a model ID can still be entered manually.",
    };
    return tr(fallback[error.code] || error.message);
  };
  const checkConnection = (id, sid, force = false) => {
    const previous = connectionChecks.get(id);
    if (previous && !force) return previous.promise;
    const check = { pending: true, models: null, error: null };
    connectionChecks.set(id, check);
    check.promise = (async () => {
      let timer;
      try {
        // Bound what the person waits for even during DNS resolution or a sign-in refresh.
        const got = await Promise.race([post("connection-models", { id }, sid), new Promise((resolve, reject) => {
          timer = setTimeout(() => reject(Object.assign(new Error("Connection check timed out. Try again later."),
            { code: "discovery_timeout" })), 5000);
        })]);
        check.models = got.models;
        check.metadata = got.metadata;
      } catch (error) { check.error = error; }
      finally {
        clearTimeout(timer);
        check.pending = false;
        // A newer save owns the status; late results from an older address or key must not repaint it.
        if (connectionChecks.get(id) === check) updateConnectionChecks();
      }
      return check;
    })();
    updateConnectionChecks();
    return check.promise;
  };
  const connectionCheckCard = (id, sid, current = () => true, changed = () => {}) => {
    const status = el("span", "connection-check-status");
    status.setAttribute("role", "status");
    const retry = button(tr("Check again"), () => checkConnection(id, sid, true));
    const node = card(tr("Connection check"), "", retry);
    node.classList.add("connection-check");
    node.dataset.connectionCheck = id;
    node.querySelector(".what").append(status);
    let rendered = null, pending;
    node.updateCheck = () => {
      node.hidden = !current();
      if (node.hidden) return;
      const check = connectionChecks.get(id);
      retry.disabled = Boolean(check?.pending);
      retry.textContent = check ? tr("Check again") : tr("Check connection");
      status.textContent = !check ? tr("Lists models using the saved address and credentials.")
        : tr("Saved · ") + (check.pending
        ? tr("Checking connection…") : check.error ? discoveryMessage(check.error)
          : check.models?.length ? tr(check.models.length === 1 ? "$1 model found."
            : "$1 models found.", check.models.length)
            : tr("No models listed; a model ID can still be entered manually."));
      if (active(node) && (rendered !== check || pending !== check?.pending)) {
        rendered = check; pending = check?.pending; changed(check);
      }
    };
    node.updateCheck();
    queueMicrotask(() => { if (active(node)) node.updateCheck(); });
    return node;
  };
  const danger = (title, detail, action = "Continue") => confirmDialog(title, detail, action, { danger: true });
  // Settings overlays a still-usable drawer; each surface owns its attached body independently.
  const active = (body) => body.isConnected
    && (!body.closest("dialog") || body.closest("dialog").open)
    && (!body.closest("#drawer") || !$("drawer").hidden);
  const size = (n) => n >= 1e9 ? `${(n / 1e9).toFixed(2)} GB` : fileSize(n || 0);
  const newSession = async () => { await ensureSession(); return Boolean(view.session); };
  const explainFolder = (body) => body.append(panelEmpty("folder", tr("No conversation yet"), tr(
    "A conversation's files, Git and preview show here. Starting one does not call a model."),
      button(tr("Start a conversation"),
    async () => { if (await newSession()) open(selected); }, "ink")));
  function feedback(path, lines = "", line = "") {
    guard(async () => {
      const quote = (line || window.getSelection()?.toString() || "").slice(0, 4000);
      const note = await askText(tr("Review feedback"), tr(
        "Describe the change you want. It will be added to your draft, not sent automatically."));
      if (!note) return;
      const reference = `${path}${lines ? ":" + lines : ""}`;
      putInInput(`Review: ${reference}\n${quote ? "```\n" + quote + "\n```\n" : ""}${note}`);
      keepDraft(); saveDrafts(); input.focus();
      toast(tr("Feedback added to draft"));
    })();
  }
  async function editor(path = ".", line = 1, sid = view.session) {
    await post("editor", { path, line, editor: recall("freehand.editor", "code") }, sid);
  }
  async function saveAs(path, sid) {
    const name = baseName(path);
    const destination = desktop?.saveAs ? await desktop.saveAs(name) : await askText("Save a copy",
      "Absolute destination path, including the new name. Existing files are never overwritten.");
    if (destination) { await post("save-as", { path, destination }, sid); toast("Copy saved"); }
  }
  // A gateway routes different brands of models. Its own mark stays the same when the model changes.
  const connectionService = (p, presets) => p.config?.gateway ? null
    : subscriptions.includes(p.config?.auth) ? presets.find((x) => x.id === p.config.auth)
      : presets.find((x) => x.id === p.preset && !oauthServices.includes(x.id))
        || presets.find((x) => x.id !== "custom" && (x.config.api_base || "") === (p.config?.api_base || "")
          && x.config.provider === (p.config?.provider || "openai-responses") && !subscriptions.includes(x.config.auth));
  const connectionMark = (p, presets) => {
    const name = p.name || "";
    if (p.icon || p.config?.gateway) return brandTile([], name, p.icon);
    const service = connectionService(p, presets);
    return service ? serviceTile(service.id, name) : brandTile([p.config?.model || p.default_model], name);
  };

  // where Models is: a connection open, adding one, or one's advanced settings; forgotten when Settings opens
  const oauthServices = ["codex", "claude", "claude-code", "opencode"];
  const subscriptions = ["chatgpt", ...oauthServices];
  // another tool on this computer holds the credential; there is no key to paste here
  const externalSignIns = ["aws", "azure", "command"];
  const modelsView = {};
  let settingsHost = null, settingsKey = "";
  // A page of the settings window, drawn into *host*; open() of the same page later draws it there again.
  async function render(key, host, options = {}) {
    await ready;
    if (!active(host)) return;
    settingsHost = host; settingsKey = key;
    const body = el("div", "workbench");
    body.dataset.section = key;
    host.replaceChildren(body);
    body.append(text(tr("Loading…")));
    try {
      await panels[key](body, view.session, options);
    } catch (error) {
      if (active(body)) body.replaceChildren(text(error.message, "wb-error"),
        button(tr("Try again"), () => render(key, host, options)));
    }
  }
  async function open(key = selected) {
    await ready;
    if (key === "terminal") { window.freehandPanels?.terminal.show(); return; }
    if (settingsTab[key]) {
      if (settingsHost?.isConnected && settingsHost.closest("dialog")?.open && settingsKey === key) {
        return render(key, settingsHost);
      }
      openSettings(settingsTab[key]);                 // not awaited: it settles when the window closes
      return;
    }
    const section = sections.find(([id]) => id === key);
    if (!section) return;
    selected = key;
    const sid = view.session;
    const body = el("div", "workbench");
    body.dataset.section = key;
    openDrawer("workbench", section[1], [iconButton("refresh", "Refresh", () => open(key), "refresh")],
      [body]);
    if (["files", "git", "preview"].includes(key) && !sid) { explainFolder(body); return; }
    body.append(text(tr("Loading…")));
    try {
      await panels[key](body, sid);
    } catch (error) {
      if (active(body)) body.replaceChildren(text(error.message, "wb-error"),
        button(tr("Try again"), () => open(key)));
    }
  }
  // These counts are by day of use, across services. Do not mix them into the provider's usage totals.
  function tuningPanel() {
    const box = el("section", "tuning-report"), result = el("div");
    const session = view.session;
    const choices = [["1", tr("Today")], ["7", tr("7 days")], ["30", tr("30 days")]];
    if (session) choices.push(["session", tr("This chat · 30 days")]);
    const range = select(choices, "7", () => load());
    range.setAttribute("aria-label", tr("Savings period"));
    result.setAttribute("aria-live", "polite");
    const states = { off: tr("Off"), active: tr("Active"), idle: tr("Idle"),
      degraded: tr("Degraded"), unavailable: tr("Unavailable") };
    const num = (n) => n.toLocaleString();
    function proofControls() {
      const group = el("div", "proof-controls"), status = el("span"), header = el("div", "proof-line");
      const panel = el("div", "proof-content");
      const labels = {
        verified: tr("Verified"), partial: tr("Older estimates excluded"),
        empty: tr("No recorded reductions in this chat."),
        unavailable: tr("No proof references for these older counts."),
        mismatch: tr("Counts differ from the recount."),
      };
      const verify = async (preview) => {
        status.textContent = tr("Checking local logs…");
        panel.replaceChildren();
        try {
          const { report, previews } = await post("tuning-proof", { preview }, session);
          if (!group.isConnected || session !== view.session) return;
          status.className = report.status === "verified" ? "proof-ok" : "";
          status.textContent = labels[report.status];
          if (!report.rows.length) return;
          const download = () => {
            // Only numeric results and fixed labels. Do not serialize the response containing excerpts.
            const file = new Blob([JSON.stringify(report, null, 2) + "\n"], { type: "application/json" });
            const link = el("a"); link.href = URL.createObjectURL(file); link.download = "freehandr-proof.json";
            link.click(); setTimeout(() => URL.revokeObjectURL(link.href), 1000);
          };
          const actions = el("div", "proof-line");
          actions.append(button(preview ? tr("Hide proof") : tr("View proof"),
            () => verify(!preview)), button(tr("Export counts"), download));
          panel.append(el("div", "proof-totals", ["rtk", "pxpipe"].map((key) => {
            const r = report[key], title = key === "rtk" ? "RTK" : "PXPipe";
            return tr("$1: $2 recorded / $3 recounted", title, num(r.recorded.tokens_saved), num(r.recounted.tokens_saved));
          }).join("  ·  ")), actions);
          if (!preview) {
            panel.append(text(tr("View proof reveals private tool output. Exports contain counts only."), "lede fine-print"));
            return;
          }
          const detail = el("div"), options = previews.map((_, i) => {
            const r = report.rows[i], helper = r.helper === "rtk" ? "RTK" : "PXPipe";
            return [String(i), `${helper} · ${tr("Request")} ${r.request} · ${num(r.tokens_before)} → ${num(r.tokens_after)}`];
          });
          const show = (i) => {
            const r = report.rows[i], pair = el("div", "proof-pair");
            for (const [key, label] of [["before", tr("Before")], ["after", tr("After")]]) {
              const side = el("div");
              side.append(el("b", "", label), el("pre", "", previews[i][key]));
              pair.append(side);
            }
            detail.replaceChildren(pair);
            if (r.provider_input_tokens != null) detail.append(text(tr("Provider-reported input: $1 tokens for the "
              + "whole request, not savings.", num(r.provider_input_tokens)), "lede fine-print"));
          };
          const choose = select(options, "0", show);
          choose.setAttribute("aria-label", tr("Result to compare"));
          panel.append(choose, detail, text(tr("Excerpts: first 20 batches, one timing line per PXPipe batch. "
            + "Counts use the full text."), "lede fine-print"));
          show(0);
        } catch (e) { status.className = ""; status.textContent = e.message; }
      };
      header.append(status);
      if (session) {
        status.textContent = tr("Check this chat against its logs and trace · 30 days");
        header.append(button(tr("Verify this chat"), async () => {
          if (range.value !== "session") {
            range.value = "session";
            await load(true);
          } else await verify(false);
        }));
      } else status.textContent = tr("Open a conversation to verify its savings.");
      group.append(header, panel);
      return { group, verify };
    }
    function renderHelper(name, s, body) {
      const card = el("div", "usage-limit-group"), title = el("div", "usage-limit-head");
      title.append(el("b", "", name), el("span", `plan ${s.health}`, states[s.health]));
      const figure = el("div", "tuning-figure");
      figure.append(el("b", "", num(s.tokens_saved)), el("span", "", body
        ? tr("body tokens saved") : tr("receipt tokens saved")));
      card.append(title, figure);
      const line = (label, value) => {
        const row = el("div", "tuning-stat");
        row.append(el("span", "", label), el("span", "", value));
        card.append(row);
      };
      line(tr("Before → after"), `${num(s.tokens_before)} → ${num(s.tokens_after)}`);
      if (s.legacy_estimate?.edits) line(tr("Legacy estimate (excluded)"), num(s.legacy_estimate.tokens_saved));
      line(tr("Compressed / eligible"), `${num(s.compressed)} / ${num(s.eligible)}`);
      line(tr("Failures / timeouts"), `${num(s.failed)} / ${num(s.timeouts)}`);
      line(tr("Mean helper time"), s.avg_ms == null ? "—" : `${num(s.avg_ms)} ms`);
      const last = s.last_success && new Date(s.last_success * 1000);
      line(tr("Last compression"), last ? last.toLocaleString(undefined,
        { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" }) : "—");
      if (s.eligible || s.skipped) {
        const details = el("details"), counts = [tr("$1 edits", num(s.edits)),
          tr("$1 skipped", num(s.skipped)),
          tr("$1 unchanged", num(s.unchanged)),
          tr("$1 incomplete", num(s.incomplete))];
        details.append(el("summary", "", tr("Activity and reasons")), el("div", "", counts.join(" · ")));
        for (const [reason, n] of Object.entries(s.reasons)) {
          details.append(el("div", "", `${reason.replaceAll("_", " ")}: ${num(n)}`));
        }
        card.append(details);
      }
      return card;
    }
    let revision = 0;
    async function load(check = false) {
      const id = ++revision, single = range.value === "session";
      try {
        const data = await request("tuning-stats", { days: single ? 30 : range.value }, single ? session : null);
        if (id !== revision) return;
        const cards = el("div", "usage-limits tuning-cards");
        cards.append(renderHelper("RTK", data.rtk, true), renderHelper("PXPipe", data.pxpipe, false));
        const proof = proofControls();
        result.replaceChildren(cards, proof.group);
        if (check === true) await proof.verify(false);
        if (!data.telemetry) result.prepend(text(tr("Local recording is off. Only earlier activity appears here."), "lede warn"));
        if (!data.rtk.enabled && !data.pxpipe.enabled) result.append(text(tr("Turn on a helper in General → Token "
          + "savings to record activity."),
        "lede fine-print"));
      } catch (e) {
        if (id === revision) result.replaceChildren(text(e.message, "lede warn"));
      }
    }
    box.append(heading(tr("Token savings"), range,
      iconButton("refresh", tr("Refresh savings"), load)), result,
      text(tr("Measured locally with o200k_base across services. RTK counts each result once. PXPipe counts "
        + "confirmed timing lines, including repeats. These are separate measures, not billing credits."), "lede fine-print"));
    load();
    return box;
  }

  // Spending through the period as one rising line: what was spent by each day, each session counted whole on the
  // day it was last used (by month for all time). A shape of the spending, not an invoice.
  const money = (n) => n > 0 && n < 0.01 ? "<$0.01"
    : `$${n.toLocaleString(document.documentElement.lang, { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
  function usageBuckets(found, period) {
    const byMonth = period === "year";
    const key = (t) => { const d = new Date(t * 1000);
      return byMonth ? `${d.getFullYear()}-${d.getMonth()}` : d.toDateString(); };
    const buckets = [], now = new Date();
    const name = (d) => d.toLocaleDateString(freehandI18n.dateLocale(), byMonth ? { month: "short" }
      : { month: "short", day: "numeric" });
    if (byMonth) {                                  // the whole year, the months still to come drawn empty
      for (let m = 0; m < 12; m++) { const d = new Date(now.getFullYear(), m, 1);
        buckets.push({ key: key(d / 1000), label: name(d), cost: 0 }); }
    } else {
      const days = period === "week" ? 7 : now.getDate();
      for (let i = days - 1; i >= 0; i--) { const d = new Date(now); d.setDate(now.getDate() - i);
        buckets.push({ key: key(d / 1000), label: name(d), cost: 0 }); }
    }
    const at = new Map(buckets.map((b) => [b.key, b]));
    for (const s of found) {
      const b = at.get(key(s.updated));
      if (b) b.cost += s.cost || 0;
    }
    let sum = 0;
    for (const b of buckets) { sum += b.cost; b.total = sum; }
    return buckets;
  }
  // a bar for each day (each month, for the year), each painted as the bars of the README's benchmark chart; the
  // hovered one says what was spent then and by then
  // How much of each plan is left, for the services that report it (/api/workbench/limits). Every service is drawn
  // the same way from the same shape; one that needs a program this machine lacks says which.
  function planLimits(items, again) {
    const box = el("div", "usage-limits");
    const until = (t) => {
      const mins = Math.max(0, Math.round((t * 1000 - Date.now()) / 60000)), d = Math.floor(mins / 1440);
      const h = Math.floor(mins % 1440 / 60), m = mins % 60;
      const span = d ? `${d}d ${h}h` : h ? `${h}h ${m}m` : `${m}m`;
      return tr("Resets in $1", span);
    };
    const name = (w) => w.minutes >= 10080 ? tr("Weekly limit")
      : w.minutes >= 1440 ? tr("$1-day limit", Math.round(w.minutes / 1440))
        : w.minutes ? tr("$1h limit", Math.round(w.minutes / 60))
          : tr("Limit");
    for (const item of items) {
      const group = el("div", "usage-limit-group"), head = el("div", "usage-limit-head");
      head.append(el("b", "", item.name));
      if (item.plan) head.append(el("span", "plan", item.plan));
      group.append(head);
      if (item.state === "ok") {
        for (const w of item.windows) {
          const left = Math.round(100 - w.used_percent), row = el("div", "usage-limit"), what = el("div", "what");
          what.append(el("b", "", name(w)), el("span", "", w.resets_at ? until(w.resets_at) : ""));
          const ring = el("span", "ring" + (left <= 10 ? " low" : ""));
          ring.style.setProperty("--left", String(left));
          ring.setAttribute("aria-hidden", "true");
          row.append(what, el("span", "left", tr("$1% left", left)), ring);
          group.append(row);
        }
      } else {
        const missing = item.state === "missing", hint = el("div", "usage-limit-hint");
        hint.append(text(missing ?
          tr("$1 reports what is left of a plan only through the $2, which is not installed on this "
              + "computer. Install it and sign in to see your limits here.", item.name, item.source)
            : item.state === "signed_out" ? tr("The $1 is installed but not signed in.",
              item.source)
              : tr("The $1 could not report your limits.", item.source)
                + (item.detail ? ` ${item.detail}` : "")));
        const steps = el("div", "steps");
        for (const command of missing ? [item.install, item.login] : [item.login]) {
          if (command) steps.append(el("code", "", command));
        }
        if (missing && item.can_install) {
          steps.append(button(tr("Install Codex CLI…"), async () => {
            // the button only asks; what will run is spelled out, and nothing runs until the person agrees
            const yes = await confirmDialog(tr("Install the Codex CLI?"),
              tr("Freehand will run “$1” on this computer. That downloads OpenAI's Codex command-line "
                  + "program from the npm registry and installs it for your user account, next to your "
                  + "other global npm programs. Nothing else is changed, and Freehand does not read "
                  + "Codex's sign-in. Afterwards, run “$2” in a terminal to sign in. You can remove it "
                  + "later with “npm uninstall -g @openai/codex”.", item.install, item.login),
              tr("Install"));
            if (!yes) return;
            const done = await post("limits-install", { service: item.id, confirm: true });
            if (!done.ok) toast(tr("Codex CLI was not installed.")
              + (done.detail ? ` ${done.detail}` : ""));
            await again();
          }, "ink"));
        }
        steps.append(button(tr("Check again"), again));
        hint.append(steps);
        group.append(hint);
      }
      const foot = el("p", "lede fine-print", item.state === "ok"
        ? tr("Reported by the $1 for the account it is signed in to. ", item.source) : "");
      if (item.manage) {
        const link = el("a", "", tr("Manage usage ↗"));
        link.href = item.manage; link.target = "_blank"; link.rel = "noopener noreferrer";
        foot.append(link);
      }
      group.append(foot);
      box.append(group);
    }
    return box;
  }

  function usageChart(found, period) {
    const buckets = usageBuckets(found, period), n = buckets.length;
    const top = Math.max(...buckets.map((b) => b.cost), 0.01);
    const chart = el("div", "usage-chart");
    chart.setAttribute("role", "img");
    chart.setAttribute("aria-label", tr("Estimated cost over time"));
    const plot = el("div", "plot"), hits = el("div", "hits"), tip = el("div", "usage-tip");
    const centre = (i) => (i + 0.5) / n * 100;
    const heights = buckets.map((b) => b.cost > 0 ? b.cost / top * 100 : 0);
    const show = (i) => {
      [...hits.children].forEach((slot, k) => slot.classList.toggle("on", k === i));
      const at = centre(i), { label, total } = buckets[i];
      tip.style.left = `${at}%`;
      tip.style.bottom = `calc(${heights[i]}% + 12px)`;
      tip.style.transform = `translateX(${-at}%)`;                  // the first and last stay inside the card
      tip.replaceChildren(el("span", "", label), el("b", "", money(buckets[i].cost)),
        el("span", "", tr("$1 to date", money(total))));
      chart.classList.add("reading");
    };
    buckets.forEach((b, i) => {
      const slot = el("div"), bar = el("div", "bar");
      if (heights[i]) { bar.style.height = `${heights[i]}%`; slot.append(bar); } else slot.classList.add("none");
      bar.style.animationDelay = `${Math.min(i * 12, 300)}ms`;
      slot.addEventListener("mouseenter", () => show(i));
      hits.append(slot);
    });
    hits.addEventListener("mouseleave", () => {
      chart.classList.remove("reading");
      for (const slot of hits.children) slot.classList.remove("on");
    });
    plot.append(hits, tip);
    const axis = el("div", "axis");
    for (const i of n > 2 ? [0, Math.floor((n - 1) / 2), n - 1] : [...buckets.keys()]) {
      const label = el("span", "", buckets[i].label);
      label.style.left = `${centre(i)}%`;
      label.style.transform = `translateX(${-centre(i)}%)`;
      axis.append(label);
    }
    chart.append(plot, axis);
    return chart;
  }
  // each model's share of the cost as a stretch of one ring, the ring itself the logo's colours all the way round
  // (yellow at the top, through orange, red, pink and violet, to blue and cyan), parted by a thin gap between
  // models; the total in its middle, a legend beside it, and pointing at either picks out both
  const SPECTRUM = ["#ffc42e", "#ff8a2a", "#ff4a4a", "#ff4d8d", "#d43dd0", "#7a4dff", "#3a78ff", "#22c3f3"];
  const hue = (t) => {
    const x = Math.min(Math.max(t, 0), 1) * (SPECTRUM.length - 1), i = Math.min(Math.floor(x), SPECTRUM.length - 2);
    const rgb = (c) => [1, 3, 5].map((k) => parseInt(c.slice(k, k + 2), 16));
    const [from, to] = [rgb(SPECTRUM[i]), rgb(SPECTRUM[i + 1])];
    return `rgb(${from.map((v, k) => Math.round(v + (to[k] - v) * (x - i))).join(" ")})`;
  };
  function modelRing(models, cost) {
    const box = el("div", "usage-models"), figure = el("div", "usage-ring"), legend = el("div", "usage-legend");
    const paint = el("div", "paint"), ranked = [...models].sort((a, b) => b[1].cost - a[1].cost);
    const middle = el("div", "middle"), centre = (big, small) => middle.replaceChildren(el("b", "", big),
      el("span", "", small));
    const whole = () => centre(money(cost), tr(ranked.length === 1 ? "$1 model" : "$1 models",
      ranked.length));
    // where each priced model's stretch starts and ends, as fractions of the way round
    const spans = [];
    let at = 0;
    for (const [, m] of ranked) {
      const part = cost > 0 ? m.cost / cost : 0;
      spans.push(part > 0 ? [at, at + part] : null);
      at += part;
    }
    const parts = spans.filter(Boolean).length, gap = parts > 1 ? 2.5 : 0;
    const draw = (k) => {
      const stops = [];
      spans.forEach((span, i) => {
        if (!span) return;
        const [start, end] = span.map((t) => t * 360), from = start + gap / 2, to = Math.max(end - gap / 2, from);
        const shade = (c) => k === null || k === i ? c : `color-mix(in srgb, ${c} 22%, transparent)`;
        stops.push(`transparent ${start}deg ${from}deg`);
        for (let d = from; d < to; d += 12) stops.push(`${shade(hue(d / 360))} ${d}deg`);
        stops.push(`${shade(hue(to / 360))} ${to}deg`, `transparent ${to}deg ${end}deg`);
      });
      paint.style.background = stops.length ? `conic-gradient(${stops.join(", ")})` : "var(--fill)";
    };
    // two services can offer a model of the same name: then each says which it is
    const names = ranked.map(([m]) => modelLabel(m) || "Unknown model");
    const lines = [];
    ranked.forEach(([name, m], i) => {
      const shown = modelLabel(name) || tr("Unknown model");
      const twin = names.filter((n) => n === shown).length > 1;
      const share = cost > 0 && m.cost > 0 ? Math.max(1, Math.round(m.cost / cost * 100)) : 0;
      const line = el("div", "usage-model"), what = el("div", "what"), dot = el("span", "dot");
      dot.style.background = spans[i] ? hue((spans[i][0] + spans[i][1]) / 2) : "var(--fill-strong)";
      what.append(el("b", "", shown), el("span", "", [twin ? name : "",
        tr(m.count === 1 ? "$1 conversation" : "$1 conversations", m.count)].filter(Boolean).join(" · ")));
      line.append(dot, what, el("span", "share", share ? `${share}%` : ""),
        el("span", "amount", m.cost > 0 || m.priced ? money(m.cost) : tr("No price")));
      line.title = name || "";
      line.addEventListener("mouseenter", () => pick(i));
      legend.append(line);
      lines.push([line, share, shown]);
    });
    let picked = null;
    const pick = (k) => {
      if (k === picked) return;
      picked = k;
      box.classList.toggle("reading", k !== null);
      lines.forEach(([line], i) => line.classList.toggle("on", i === k));
      draw(k);
      if (k === null || !lines[k][1]) whole(); else centre(`${lines[k][1]}%`, lines[k][2]);
    };
    // the ring is one painted circle: which stretch the pointer is on is read from its angle
    figure.addEventListener("mousemove", (event) => {
      const r = figure.getBoundingClientRect(), x = event.clientX - r.left - r.width / 2;
      const y = event.clientY - r.top - r.height / 2, far = Math.hypot(x, y) / (r.width / 2);
      const t = ((Math.atan2(x, -y) / (2 * Math.PI)) + 1) % 1;
      const k = far > 0.72 && far <= 1 ? spans.findIndex((span) => span && t >= span[0] && t < span[1]) : -1;
      pick(k < 0 ? null : k);
    });
    box.addEventListener("mouseleave", () => pick(null));
    draw(null);
    whole();
    figure.append(paint, middle);
    box.append(figure, legend);
    return box;
  }
  const panels = {
    // Leave mounted controls in English for the observer. Rebuilding the drawer to change languages
    // would lose the selected folder, draft commit message or live preview.
    async files(body, sid) {
      // where the list was, per conversation: back from a file, or the tab opened again, it is there still
      let { folder, root, order, mode } = filesAt.get(sid) || { folder: ".", root: "work", order: "name", mode: "all" };
      const tree = el("div", "file-tree"), bread = el("div", "wb-breadcrumb");
      // the filter says what it is in the field itself, as a search field does
      const search = el("input", "wb-filter");
      search.type = "search";
      search.placeholder = "Filter this folder";
      search.setAttribute("aria-label", search.placeholder);
      search.autocomplete = "off";
      search.spellcheck = false;
      let items = [];
      const select1 = (row) => {
        tree.querySelectorAll(".file-row.selected").forEach((r) => r.classList.remove("selected"));
        row.classList.add("selected");
      };
      // a row's other actions are in its menu, under the pointer, instead of a row of buttons above the list
      const rowMenu = (anchor, item, f) => {
        select1(item);
        if (f.directory) {
          popMenu(anchor, [f.name, ["Open", () => { folder = f.path; guard(load)(); }],
            ["Open in editor", () => editor(f.path, 1, sid)], "-", ["Copy path", () => copy(f.path, "path copied")]]);
        } else {
          const extra = [["Save as…", () => saveAs(f.path, sid)], ["Feedback", () => feedback(f.path)]];
          void fileMenu(anchor, sid, f.path, extra);
        }
      };
      const render = () => {
        const q = search.value.toLowerCase();
        const found = q ? items.filter((f) => f.name.toLowerCase().includes(q)) : items.slice();
        found.sort((a, b) => Number(b.directory) - Number(a.directory)
          || (order === "modified" ? b.modified - a.modified : a.name.localeCompare(b.name)));
        const frag = document.createDocumentFragment();
        for (const f of found) {
          const item = el("div", "file-row");
          const name = button("", async () => {
            select1(item);
            if (f.directory) { folder = f.path; await load(); } else previewFile(sid, f.path);
          }, f.directory ? "file-name folder" : "file-name");
          name.replaceChildren(el("span", "", f.name));
          // the same coloured mark a file has where a reply or a tab names it
          if (f.directory) name.prepend(icon("folder")); else name.insertAdjacentHTML("afterbegin", fileIcon(f.name));
          name.title = f.path;
          name.addEventListener("contextmenu", (event) => { event.preventDefault(); rowMenu(name, item, f); });
          const more = el("button", "icon row-more");
          more.type = "button";
          more.setAttribute("aria-label", `More for ${f.name}`);
          more.append(icon("more"));
          more.addEventListener("click", () => rowMenu(more, item, f));
          item.append(name, el("span", "sub", f.directory ? "" : size(f.bytes)), more);
          frag.append(item);
        }
        if (!found.length) {
          frag.append(text(search.value ? "Nothing here matches."
            : "This folder is empty.", "lede empty"));
        }
        tree.replaceChildren(frag);
      };
      let folderRequest = 0;
      const load = async () => {
        const id = ++folderRequest;
        const data = await request("files", { root, path: folder }, sid);
        if (id !== folderRequest || !active(body)) return;
        let listing = data.items;
        if (mode === "changed") {
          const changes = await api(`/api/sessions/${sid}/changes`);
          if (id !== folderRequest || !active(body)) return;
          const paths = new Set(changes.files.map((f) => pathKey(joinPath(data.root, f.path))));
          listing = listing.filter((f) => f.directory || paths.has(pathKey(f.path)));
        }
        folder = data.folder;
        filesAt.set(sid, { folder, root, order, mode });
        items = listing;
        // the folder as the steps from the top one, each a way back up
        const steps = [];
        const relative = pathKey(folder).startsWith(pathKey(data.root)) ? pathKey(folder).slice(data.root.length) : "";
        const inside = relative.split("/").filter(Boolean);
        const top = root === "session" ? "Conversation data" : baseName(data.root) || data.root;
        [top, ...inside].forEach((name, i) => {
          const target = joinPath(data.root, inside.slice(0, i).join("/"));
          if (i) steps.push(el("span", "crumb-sep", "/"));
          const step = button(name, () => { folder = target; return load(); }, "crumb");
          step.title = target;
          step.disabled = i === inside.length;
          steps.push(step);
        });
        bread.replaceChildren(...steps);
        bread.title = folder;
        render();
      };
      search.addEventListener("input", render);
      const promote = async () => {
        const destination = await askText("Move to project", "Choose a new absolute project folder. Files will be "
          + "copied or moved there. You will choose how to preserve the original files next.");
        if (!destination) return;
        const mode = await openDialog((box, done) => {
          box.append(el("h2", "", "Copy or move working files?"), text("The original conversation and its context "
            + "stay in place. Moving leaves its working folder empty and old file links may no longer work. "
            + "Shared workspaces can only be copied."), row(button("Cancel", () => done(null)),
            button("Copy (keep original)", () => done("copy")), button("Move files", () => done("move"))));
        });
        if (!mode) return;
        const done = await post("promote", { destination, move: mode === "move", confirm: true }, sid);
        await addProject(done.path);
        toast("Project ready. Start a new conversation there; the original conversation history is preserved.");
      };
      const tools = el("button", "icon");
      tools.type = "button";
      tools.title = "View options and actions";
      tools.setAttribute("aria-label", "Folder actions");
      tools.setAttribute("aria-haspopup", "menu");
      tools.append(icon("more"));
      const show = (toRoot, toMode) => () => { root = toRoot; mode = toMode; folder = "."; guard(load)(); };
      const sort = (by) => () => { order = by; filesAt.set(sid, { folder, root, order, mode }); render(); };
      tools.addEventListener("click", () => popMenu(tools, [
        "Show",
        ["All files", show("work", "all"), "", "", root === "work" && mode === "all"],
        ["Changed files", show("work", "changed"), "", "", root === "work" && mode === "changed"],
        ["Conversation data", show("session", "all"), "", "", root === "session"],
        "-",
        "Sort by",
        ["Name", sort("name"), "", "", order === "name"],
        ["Recently modified", sort("modified"), "", "", order === "modified"],
        "-",
        ["Open working folder", () => post("open-folder", {}, sid)],
        ["Open in editor", () => editor(".", 1, sid)],
        ["Move to project…", guard(promote)],
      ]));
      const bar = row(bread, tools);
      bar.classList.add("files-bar");
      body.replaceChildren(bar, search, tree);
      await load();
    },
    async git(body, sid, { keepTab = false } = {}) {
      const data = await request("git", {}, sid);
      if (!active(body)) return;
      if (data.repo === false) {                      // nothing went wrong and nothing would change on a second try
        body.replaceChildren(panelEmpty("gitbranch", "Not a Git repository",
          "This conversation's folder is not inside a Git repository, so there are no changes or history to show."));
        return;
      }
      const content = el("div", "git-content"), tabs = el("div", "wb-tabs git-tabs");
      const op = async (action, extra = {}) => {
        const tab = tabs.querySelector(".on");
        const result = await post("git", { action, ...extra }, sid);
        // Clear only the message that was committed, before the refreshed panel reads the draft.
        if (action === "commit" && commitDrafts.get(data.root) === extra.message) setCommitDraft(data.root, "");
        if (result.output) toast(result.output.slice(-300));
        if (result.path) {
          await addProject(result.path);
          toast("Worktree created. New conversations here have an isolated working folder.");
        } else if (sid === view.session && active(body)) {
          // A tab chosen while Git worked stays open, and shows the result too.
          if (tab?.classList.contains("on")) await open("git");
          else await panels.git(body, sid, { keepTab: true });
        }
      };
      const remote = async (action) => {
        const about = "Git credentials and hooks are used. Pull is fast-forward only; push never force-pushes.";
        if (action !== "push") {
          if (await danger(cap(action), `Use this branch's configured remote? ${about}`, cap(action))) {
            await op(action, { confirm: true });
          }
          return;
        }
        let upstream = "";
        if (!data.upstream) {
          upstream = await askText("Set upstream", "Remote name for this branch", data.remotes[0] || "origin");
          if (!upstream) return;
        }
        // The destination is named before it is confirmed, and the server pushes only there.
        const plan = await request("git-push-plan", { upstream }, sid);
        if (plan.branch !== data.branch) {              // switched in a terminal since this panel was drawn
          toast(`The branch is ${plan.branch} now. Nothing was pushed.`);
          await refresh();
          return;
        }
        if (await danger("Push", `Push ${plan.branch} to ${plan.to} (${plan.repo})? ${about}`, "Push")) {
          await op("push", { confirm: true, upstream, expect: plan.id });
        }
      };
      const summary = el("span", "git-branch");
      const branch = el("b", "", data.branch || "Detached HEAD");
      // cut with a mark when the panel is narrow: the whole name is in the hint
      branch.title = data.branch || "";
      summary.append(icon("gitbranch"), branch);
      const sync = data.ahead || data.behind ? `↑${data.ahead} ↓${data.behind}`
        : data.upstream ? "Up to date" : "No upstream";
      summary.append(el("span", "git-sync", sync));
      summary.title = [data.root, data.upstream || "No upstream"].join("\n");
      const more = iconButton("more", "Git actions", () => popMenu(more, [
        ...["fetch", "pull", "push"].map((action) => [cap(action), () => guard(remote)(action)]),
        ["Open in editor", () => guard(() => editor(".", 1, sid))()],
        "-",
        ["Stash (including untracked)", () => guard(op)("stash")],
        ["Pop stash", () => guard(op)("stash-pop")],
      ]), "git-options");
      more.setAttribute("aria-haspopup", "menu");
      const heading = row(summary, more);
      heading.classList.add("git-heading");
      const shown = keepTab && body.querySelector(".git-tabs .on")?.dataset.name || "Changes";
      body.replaceChildren(heading, tabs, content);
      let patchRequest = 0;
      const views = {
        Changes() {
          const chosen = new Set(), list = el("div", "git-files"), patch = el("div", "git-patch diff");
          const selection = row();
          selection.hidden = true;
          selection.classList.add("git-selection");
          patch.tabIndex = 0;
          const detail = el("div", "wb-review");
          const show = async (file, staged) => {
            const id = ++patchRequest;
            const diff = await request("git-diff", { path: file.path, staged: staged ? "1" : "0",
              untracked: file.index === "?" ? "1" : "0" }, sid);
            if (id !== patchRequest || !active(list)) return;
            // coloured as the conversation's diffs are, and opened with the file rather than below the fold
            patch.innerHTML = diff.patch ? diffHtml(diff.patch) : "";
            patch.onclick = (event) => {
              const num = event.target.closest(".d-num");
              if (!num || Number(num.dataset.line) <= 0) return;
              const quote = num.parentElement.querySelector(".d-text")?.textContent || "";
              feedback(file.path, num.dataset.line, quote);
            };
            patch.onkeydown = (event) => {
              if (event.target.matches(".d-num") && (event.key === "Enter" || event.key === " ")) {
                event.preventDefault();
                event.target.click();
              }
            };
            if (!diff.patch) patch.textContent = "No textual difference.";
            if (diff.cut) patch.append(text("Diff truncated"));
            list.querySelectorAll(".wb-row").forEach((r) => r.classList.toggle("on", r.dataset.path === file.path));
            detail.replaceChildren(row(text(staged ? "Staged" : "Working tree"),
              button("Preview", () => previewFile(sid, data.root + "/" + file.path)),
              button("Feedback", () => feedback(file.path)),
              button("Editor", () => editor(data.root + "/" + file.path, 1, sid))), patch);
          };
          for (const f of data.files) {
            const check = el("input"); check.type = "checkbox"; check.setAttribute("aria-label", `Select ${f.path}`);
            check.addEventListener("change", () => {
              if (check.checked) chosen.add(f); else chosen.delete(f);
              selection.hidden = !chosen.size;
            });
            const name = button("", () => show(f, false), "file-name");
            const code = `${f.index}${f.worktree}`.trim() || "M";
            const fresh = code[0] === "?";           // git's own "??" says nothing to a person; U as editors have it
            const state = el("span", `git-st st-${fresh ? "U" : code[0]}`, fresh ? "U" : code);
            if (fresh) state.title = "Untracked";
            // a long path gives up its folders first: the file's own name is what tells one row from the next
            const cut = f.path.replace(/\/+$/, "").lastIndexOf("/") + 1;
            name.replaceChildren(state, el("span", "file-dir", f.path.slice(0, cut)),
                                 el("span", "file-base", f.path.slice(cut)));
            name.title = f.path;
            const line = row(check, name);
            if (f.unchecked) {
              line.title = "A content filter this repository configures was not run, so this file may not have "
                + "changed";
              line.append(el("span", "git-unchecked", "not checked"));
            }
            line.dataset.path = f.path;
            if (f.index !== " " && f.index !== "?") line.append(button("Staged", () => show(f, true)));
            list.append(line);
          }
          if (!data.files.length) list.append(panelEmpty("checkCircle", "Nothing to commit",
            "Working tree clean"));
          const message = field("Commit message");
          message.wrap.classList.add("git-message");
          message.input.placeholder = "Commit message";
          message.input.value = commitDrafts.get(data.root) || "";
          message.input.addEventListener("input", () => setCommitDraft(data.root, message.input.value));
          const selectedPaths = (action) => {
            if (!chosen.size) throw new Error("Select files first.");
            const paths = [];
            for (const file of chosen) {
              // Restoring just the destination leaves the old path's deletion staged.
              if (action === "unstage" && file.index === "R") paths.push(file.from);
              paths.push(file.path);
            }
            return paths;
          };
          selection.append(button("Stage selected", () => op("stage", { paths: selectedPaths("stage") })),
            button("Unstage", () => op("unstage", { paths: selectedPaths("unstage") })),
            button("Discard unstaged…", async () => {
              const paths = selectedPaths("discard");
              if (await danger("Discard unstaged changes?", paths.join("\n"), "Discard"))
                await op("discard", { paths, confirm: true });
            }, "danger"));
          content.replaceChildren(list, selection, detail);
          if (data.files.length) {
            const commit = button("Commit staged", async () => {
              if (await confirmDialog("Commit staged files?", "Git hooks and signing run as configured. "
                + "Only the index is committed.", "Commit")) {
                await op("commit", { message: message.input.value });
              }
            });
            // the panel's one main action, once there is something for it to act on
            commit.classList.toggle("ink", data.files.some((f) => f.index !== " " && f.index !== "?"));
            const line = row(message.wrap, commit);
            line.classList.add("git-commit");
            content.append(line);
          }
          if (data.files.some((f) => `${f.index}${f.worktree}`.includes("U")
            || ["AA", "DD"].includes(`${f.index}${f.worktree}`))) {
            content.append(text("Resolve conflicting files in your editor, then stage."));
          }
          if (data.files.length) show(data.files[0], false).catch(() => {});
        },
        History() {
          content.replaceChildren();
          const detail = el("pre", "git-patch");
          for (const line of data.log.split("\n").filter(Boolean)) {
            content.append(button(line, async () => {
              const id = ++patchRequest;
              const found = await request("git-commit", { commit: line.split("\t")[0] }, sid);
              if (id !== patchRequest || !active(detail)) return;
              detail.textContent = found.patch + (found.cut ? "\n[Truncated]" : "");
            }, "commit-row"));
          }
          content.append(detail, el("h3", "", "Stashes"), el("pre", "", data.stashes.join("\n") || "No stashes"));
        },
        Branches() {
          content.replaceChildren();
          for (const branch of data.branches) content.append(row(el("code", "file-name", branch),
            button("Switch", () => op("switch", { branch })), button("Delete…", async () => {
              if (await danger("Delete branch?", "Only merged branches can be deleted here. Worktrees are kept.",
                "Delete"))
                await op("branch-delete", { branch, confirm: true });
            }), button("Merge…", async () => {
              if (await danger("Merge branch?", tr("Merge $1 into $2?", branch, data.branch), "Merge"))
                await op("merge", { branch });
            })));
          content.append(button("Create & switch branch…", async () => {
            const branch = await askText("New branch", "Branch name");
            if (branch) await op("branch", { branch });
          }));
        },
        Remotes() {
          content.replaceChildren(text("Git uses its own credentials. Do not put passwords in remote URLs."));
          for (const name of data.remotes) content.append(card(name, "", button("Remove…", async () => {
            if (await danger("Remove remote?", "Local branches and commits are kept.", "Remove"))
              await op("remote-remove", { name, confirm: true });
          })));
          content.append(button("Add remote…", async () => {
            const name = await askText("Remote name", "For example: origin");
            if (!name) return;
            const url = await askText("Remote URL", "HTTPS or git@host:repository; no embedded passwords.");
            if (url) await op("remote-add", { name, url, confirm: true });
          }));
        },
        Worktrees() {
          content.replaceChildren(text("Parallel conversations sharing a folder can overlap. A worktree isolates "
            + "files and the Git index while sharing repository history."));
          for (const w of data.worktrees) content.append(card(w.branch || "Detached HEAD", w.worktree,
            button("Open project", () => addProject(w.worktree)), button("Remove…", async () => {
              if (await danger("Remove worktree?", "Only a clean worktree without active conversations can be removed. "
                + "Git refuses dirty trees. The branch and history are kept.", "Remove"))
                await op("worktree-remove", { path: w.worktree, confirm: true });
            }, "danger")));
          content.append(button("New isolated worktree…", async () => {
            const branch = await askText("New worktree",
              "New branch name. The folder is managed under Freehand/worktrees.");
            if (branch) await op("worktree-add", { branch });
          }));
        },
      };
      for (const [name, draw] of Object.entries(views)) {
        const tab = button(name, () => {
          tabs.querySelectorAll("button").forEach((b) => b.classList.toggle("on", b.dataset.name === name)); draw();
        });
        tab.dataset.name = name; tabs.append(tab);
      }
      tabs.querySelector(`[data-name=${shown}]`).classList.add("on"); views[shown]();
    },
    async preview(body, sid) {
      const saved = recall("freehand.previewURLs", {});
      const frame = el("iframe", "dev-preview"); frame.title = "Local development server";
      frame.setAttribute("sandbox", "allow-scripts allow-forms allow-same-origin allow-modals allow-downloads");
      frame.referrerPolicy = "no-referrer";
      const tool = iconButton;
      const address = textBox(saved[sid] || "", "text", "localhost:3000");
      address.className = "preview-address";
      address.setAttribute("aria-label", "Development server URL");
      const stage = el("div", "preview-stage");
      const problem = el("p", "preview-problem");
      // a page as wide as the panel, or as a phone is
      let phone = recall("freehand.previewPhone", false);
      const fit = () => {
        stage.classList.toggle("phone", phone);
        for (const [node, on] of [[wide, !phone], [narrow, phone]]) node.setAttribute("aria-pressed", String(on));
      };
      const load = () => {
        const typed = address.value.trim() || "localhost:3000";
        const u = new URL(/^[a-z]+:\/\//i.test(typed) ? typed : `http://${typed}`);
        if (!["http:", "https:"].includes(u.protocol) || !["127.0.0.1", "localhost"].includes(u.hostname)
          || !u.port || u.username || u.password || u.port === location.port) throw new Error("Use a different local "
            + "development port, not Freehand's own service. Example: http://localhost:3000");
        address.value = typed;
        // Cookies are host-scoped, not port-scoped. Never disclose this app's cookie to a development server.
        u.hostname = location.hostname === "localhost" ? "127.0.0.1" : "localhost";
        frame.src = u.href;
        saved[sid] = typed; keep("freehand.previewURLs", saved);
        stage.replaceChildren(frame);
        problem.textContent = "A blank page? The server may refuse to be framed: open it in your browser.";
      };
      const connect = () => { try { load(); } catch (error) { problem.textContent = error.message; } };
      const form = el("form", "preview-bar");
      const wide = tool("monitor", "As wide as the panel", () => { phone = false;
        keep("freehand.previewPhone", false); fit(); }, "toggle");
      const narrow = tool("phone", "As wide as a phone", () => { phone = true;
        keep("freehand.previewPhone", true); fit(); }, "toggle");
      const devices = el("span", "preview-devices");
      devices.append(wide, narrow);
      form.append(tool("refresh", "Load again", connect), address, devices,
        tool("external", "Open in your browser", () => {
          connect(); if (frame.src) window.open(frame.src, "_blank", "noopener,noreferrer");
        }));
      form.addEventListener("submit", (event) => { event.preventDefault(); connect(); });
      const terminal = button("Open a terminal", () => window.freehandPanels?.terminal.show());
      const go = button("Open", connect, "ink");
      stage.append(panelEmpty("globe", "Preview a local site", "Start your dev server in a "
        + "terminal, then type its address above. Only addresses on this computer open here.", terminal, go));
      fit();
      body.replaceChildren(form, stage, problem);
      if (saved[sid]) connect();
    },
    async tasks(body) {
      // Cards are kept by conversation and changed in place as the list is fetched again, so a clock keeps
      // running, a button pressed keeps its state, and a card that leaves the tab folds away instead of vanishing.
      let filter = "running", first = true, items = [];
      const pageSize = 50;
      let limit = pageSize;
      const cards = new Map(), list = el("div", "act-list"), tabs = el("div", "wb-tabs act-tabs");
      const bar = el("div", "act-bar"), all = el("button", "btn act-all", tr("Mark all reviewed"));
      const more = button(tr("More…"), () => {
        const matches = items.filter(tests[filter]);
        for (const s of matches.slice(limit, limit + pageSize)) {
          const card = make(s);
          cards.set(s.id, card);
          fill(card, s);
          list.append(card);
        }
        limit += pageSize;
        more.hidden = matches.length <= limit;
      }, "act-more");
      all.type = "button";
      bar.append(tabs, all);
      const reviewedAt = (s) => (s.id in seen ? seen[s.id] : s.seen || 0);
      const unread = (s) => !s.busy && s.updated > reviewedAt(s) + 1;
      const failed = (s) => !s.busy && ["error", "failed", "interrupted"].includes(s.status);
      // failed ones wait here until looked at, as the unread do: reviewed, they leave, and All still lists them
      const tests = { answers: (s) => s.question_count > 0, running: (s) => s.busy,
        failed: (s) => failed(s) && unread(s), unread, all: () => true };
      const ago = (ts) => {
        const m = Math.round(Math.max(Date.now() / 1000 - ts, 0) / 60);
        return m < 1 ? tr("just now") : m < 60 ? tr("$1 min ago", m)
          : m < 1440 ? tr("$1 h ago", Math.round(m / 60))
            : tr("$1 d ago", Math.round(m / 1440));
      };
      const clock = (since) => {
        const t = Math.max(0, Math.floor(Date.now() / 1000 - since));
        const pad = (n) => String(n).padStart(2, "0");
        return t < 60 ? `${t}s` : t < 3600 ? `${Math.floor(t / 60)}:${pad(t % 60)}`
          : `${Math.floor(t / 3600)}:${pad(Math.floor(t / 60) % 60)}:${pad(t % 60)}`;
      };
      const doingText = (d) => !d ? tr("Working in another window")
        : { thinking: "Thinking", writing: tr("Writing"),
          retrying: tr("Retrying…"), compacting: tr("Compacting the context…") }[d.kind] || tr("Working");
      const statusText = (s) => ({ replied: tr("Done"), error: tr("Failed"),
        failed: tr("Failed"), interrupted: tr("Interrupted") })[s.status]
        || (s.status ? s.status.replace(/_/g, " ") : tr("Idle"));
      const leave = (card) => {                       // fold away, then go; the list says so when it is empty
        if (card.classList.contains("leaving")) return;
        card.style.height = `${card.offsetHeight}px`;
        card.classList.add("leaving");
        requestAnimationFrame(() => { card.style.height = "0px"; });
        setTimeout(() => { card.remove(); drawEmpty(); }, 260);
      };
      const review = (ids) => {
        const before = ids.map((id) => [id, seen[id]]);
        for (const id of ids) markSeen(id);
        drawSessions();
        for (const id of ids) if (cards.get(id) && !tests[filter](items.find((s) => s.id === id) || {})) {
          leave(cards.get(id)); cards.delete(id);
        }
        renderTasks();
        toast(ids.length === 1 ? tr("Marked as reviewed")
          : tr("$1 marked as reviewed", ids.length), [tr("Undo"), () => {
          for (const [id, at] of before) unmarkSeen(id, at);
          drawSessions();
          renderTasks();
        }]);
      };
      const make = (s) => {
        const card = el("div", "act-card");
        card.tabIndex = 0;
        card.setAttribute("role", "button");
        card.dataset.id = s.id;
        const dot = el("span", "act-dot"), main = el("div", "act-main"), side = el("div", "act-side");
        const title = el("div", "act-title"), sub = el("div", "act-sub"), now = el("div", "act-now");
        const actions = el("div", "act-actions");
        main.append(title, sub, now);
        card.append(dot, main, side, actions);
        const go = () => openSession(s.id);
        card.addEventListener("click", (event) => { if (!event.target.closest("button")) go(); });
        card.addEventListener("keydown", (event) => {
          if (event.key === "Enter" && event.target === card) { event.preventDefault(); go(); }
        });
        return card;
      };
      const fill = (card, s) => {
        const [dot, main, side, actions] = card.children;
        const [title, sub, now] = main.children;
        const answering = filter === "answers";
        const kind = answering ? "answers" : s.busy ? "working" : failed(s) ? "failed" : unread(s) ? "unread" : "idle";
        if (card.dataset.kind !== kind) {
          card.dataset.kind = kind;
          dot.className = `act-dot ${kind}`;
          if (kind === "working") dot.style.animationDelay = `-${(Date.now() % 5200) / 1000}s`;
          actions.replaceChildren();
          dot.replaceChildren();
          if (answering) {
            dot.append(icon("questionCircle"));
          } else if (s.busy) {
            // a small round stop, there while the row is pointed at or reached by keyboard
            const stop = el("button", "icon act-stop");
            stop.type = "button";
            stop.title = tr("Stop");
            stop.setAttribute("aria-label", tr("Stop"));
            stop.append(icon("stop"));
            stop.addEventListener("click", guard(async () => {
              stop.disabled = true;
              stop.title = tr("Stopping…");
              await api(`/api/sessions/${s.id}/interrupt`, {});
            }));
            actions.append(stop);
          } else if (kind !== "idle") {
            const done = el("button", "icon act-review");
            done.type = "button";
            done.title = tr("Mark reviewed");
            done.setAttribute("aria-label", done.title);
            done.append(icon("check"));
            done.addEventListener("click", () => review([s.id]));
            actions.append(done);
          }
        }
        const nextTitle = s.title || tr("(no title)");
        if (title.textContent !== nextTitle) title.textContent = nextTitle;
        // where, with what, and how far it has got: one quiet line
        const project = s.project === "No project" ? tr("Conversation") : s.project;
        const progress = s.busy && !answering ? [s.steps ? tr(s.steps === 1 ? "$1 step"
          : "$1 steps", s.steps) : "",
          s.commands ? tr(s.commands === 1 ? "$1 command" : "$1 commands", s.commands) : ""] : [];
        const nextSub = [project, s.branch, modelLabel(s.model), ...progress].filter(Boolean).join(" · ");
        if (sub.textContent !== nextSub) sub.textContent = nextSub;
        if (answering) {
          const count = s.question_count === 1 ? tr("1 question") : tr("$1 questions", s.question_count);
          side.replaceChildren(count, icon("chev"));
        } else if (s.busy) {
          const label = s.doing?.label, message = label || doingText(s.doing);
          const nowSig = "b:" + Boolean(label) + ":" + message;
          if (card.dataset.nowSig !== nowSig) {
            card.dataset.nowSig = nowSig;
            now.className = "act-now";
            now.replaceChildren(el("span", label ? "shimmer model-status" : "shimmer", message));
            now.title = label || "";
          }
          card.dataset.since = String(s.since || s.updated);
          const nextClock = clock(Number(card.dataset.since));
          const existingClock = side.firstElementChild;
          if (existingClock?.classList.contains("act-clock")) {
            if (existingClock.textContent !== nextClock) existingClock.textContent = nextClock;
          } else {
            side.replaceChildren(el("span", "act-clock", nextClock));
          }
        } else {
          const statusMsg = failed(s) && s.summary ? `${statusText(s)}: ${s.summary}` : statusText(s);
          const nowSig = `i:${failed(s) ? 1 : 0}:${s.summary || ""}:${statusMsg}`;
          if (card.dataset.nowSig !== nowSig) {
            card.dataset.nowSig = nowSig;
            now.className = "act-now" + (failed(s) ? " bad" : "");
            now.title = s.summary || "";
            now.textContent = statusMsg;
          }
          const nextAgo = ago(s.updated);
          const existingAgo = side.firstElementChild;
          if (existingAgo?.classList.contains("act-ago")) {
            if (existingAgo.textContent !== nextAgo) existingAgo.textContent = nextAgo;
          } else {
            side.replaceChildren(el("span", "act-ago", nextAgo));
          }
        }
      };
      const empty = () => panelEmpty("activity", { running: tr("Nothing running"),
        failed: tr("Nothing failed"), unread: tr("All caught up"),
        all: tr("No conversations") }[filter], {
        running: tr("Conversations that are working appear here, with what they are doing."),
        all: "" }[filter] ?? tr("Reviewed ones leave this list; All still has them."));
      const drawEmpty = () => {
        const none = !list.querySelector(".act-card:not(.leaving)"), shown = list.querySelector(".act-empty");
        if (none && !shown) { const e = empty(); e.classList.add("act-empty"); list.append(e); }
        if (!none && shown) shown.remove();
        all.hidden = !(filter === "failed" || filter === "unread") || none;
      };
      const drawTabs = () => {
        for (const tab of tabs.children) {
          const n = tab.dataset.filter === "all" ? 0 : items.filter(tests[tab.dataset.filter]).length;
          tab.hidden = tab.dataset.filter === "answers" && !n;
          tab.classList.toggle("on", tab.dataset.filter === filter);
          tab.querySelector(".count").textContent = n ? String(n) : "";
        }
      };
      const renderTasks = () => {
        const matches = items.filter(tests[filter]);
        const shown = matches.slice(0, limit);
        more.hidden = matches.length <= limit;
        const ids = new Set(shown.map((s) => s.id));
        for (const [id, card] of cards) if (!ids.has(id)) { leave(card); cards.delete(id); }
        let at = null;                                  // in the order of the list, new ones in their place
        for (const s of shown) {
          let card = cards.get(s.id);
          if (!card) { card = make(s); cards.set(s.id, card); card.classList.add("entering"); }
          fill(card, s);
          const next = at ? at.nextElementSibling : list.firstElementChild;
          if (next !== card) list.insertBefore(card, next);
          at = card;
        }
        drawTabs();
        drawEmpty();
      };
      const load = async () => {
        const data = await request("tasks");
        if (!active(body)) return;
        items = data.items;
        // Prioritize questions on open, but never interrupt someone browsing another tab on a refresh.
        const answers = items.some(tests.answers);
        if (first || (filter === "answers" && !answers)) {
          filter = answers ? "answers" : !items.some(tests.running) && items.some(unread) ? "unread" : "running";
        }
        if (first) body.replaceChildren(bar, list, more);
        first = false;
        renderTasks();
      };
      for (const [key, en] of [["answers", "To answer"], ["running", "Running"], ["failed", "Failed"],
        ["unread", "Needs review"], ["all", "All"]]) {
        const tab = el("button", "btn", tr(en));
        tab.type = "button";
        tab.dataset.filter = key;
        tab.append(el("span", "count"));
        tab.addEventListener("click", () => {
          if (filter === key) return;
          filter = key;
          limit = pageSize;
          for (const card of cards.values()) card.remove();
          cards.clear();
          list.replaceChildren();
          renderTasks();
        });
        tabs.append(tab);
      }
      all.addEventListener("click", () => review(items.filter(tests[filter]).map((s) => s.id)));
      // The sidebar already knows about live work. Don't hold it back while other windows and history load.
      const known = new Map();
      for (const s of activityRows(view.overview)) {
        const busy = rowBusy(s), question_count = liveRow(s) ? view.state.questions?.length : s.question_count;
        if (busy || question_count) known.set(s.id, { ...s, busy, question_count });
      }
      if (known.size) {
        const preview = el("div", "act-list");
        const rows = [...known.values()];
        filter = rows.some(tests.answers) ? "answers" : "running";
        for (const s of rows.filter(tests[filter]).slice(0, pageSize)) {
          const card = make(s);
          fill(card, { ...s, since: s.asked, doing: { kind: "working" } });
          preview.append(card);
        }
        body.prepend(preview);
      }
      await load();
      if (!active(body)) return;
      // A sidebar review changes local state; don't wait for the next server poll to reflect it here.
      addEventListener("freehand-read-change", renderTasks);
      const problem = text("", "wb-error");
      let tick = 0, refreshing = false;
      const timer = setInterval(() => {
        if (!active(body)) {
          removeEventListener("freehand-read-change", renderTasks);
          clearInterval(timer);
          return;
        }
        if (document.hidden) return;
        for (const card of cards.values()) {
          const clockNode = card.querySelector(".act-clock");
          if (clockNode) clockNode.textContent = clock(Number(card.dataset.since));
        }
        if (++tick % 3 === 0 && !refreshing) {
          refreshing = true;
          load().then(() => problem.remove()).catch((error) => {
            if (!active(body)) return;
            problem.textContent = error.message;
            bar.after(problem);
          }).finally(() => { refreshing = false; });
        }
      }, 1000);
    },
    async workspaces(body) {
      const data = await request("workspaces");
      if (!active(body)) return;
      const total = data.items.reduce((n, w) => n + w.bytes, 0);
      body.replaceChildren(card(tr("Space used"), tr("$1 free on this disk",
        size(data.free)), value(size(total))), el("h3", "", tr("Folders")));
      for (const w of data.items) {
        const owners = w.owners.map((o) => o.title || o.id);
        const files = `${w.files}${w.partial ? "+" : ""} ${tr(w.files === 1 ? "file" : "files")}`;
        const row = card(owners.length ? owners.join(", ") : tr("Not used by a conversation"),
          `${short(w.path)} · ${files}`, value(size(w.bytes)));
        row.querySelector(".what span")?.classList.add("mono");
        const live = w.owners.filter((o) => !o.trash);
        if (live.length === 1) row.append(button(tr("Open"), () => openSession(live[0].id)));
        if (!w.owners.length) row.append(button(tr("Clean up…"), async () => {
          const confirm = await askText(tr("Permanently remove workspace"),
            tr("Type $1 to delete these files. This cannot be undone. Export anything important first.", w.id));
          if (confirm) { await post("cleanup", { id: w.id, confirm }); await open("workspaces"); }
        }, "danger"));
        body.append(row);
      }
      if (!data.items.length) body.append(el("div", "card empty", tr("No workspaces yet.")));
      body.append(text(tr("A project folder is yours and is never cleaned up here. A workspace of a conversation in "
        + "the Trash stays until that conversation is deleted for good.")));
    },
    async usage(body, sid, { period = "week", service: selectedService } = {}) {
      const data = await request("usage");
      if (!active(body)) return;
      // The page is about one service at a time: what a plan covered is not money spent with a key. It opens on the
      // service of the conversation in view (or the one a new conversation would use).
      // Rows that do not say their service (a server from before they did) are all shown: none can be told apart.
      const known = data.items.some((s) => s.service);
      const current = known ? (view.state || view.overview || {}).service || "" : "";
      const services = [...new Set([current, ...data.items.map((s) => s.service)].filter(Boolean))];
      let service = selectedService ?? current, limitItems = [];
      body.languageOptions = () => ({ period, service });
      const mine = (s) => !service || s.service === service;
      const onPlan = () => Boolean(service) && data.items.some((s) => s.service === service && s.plan);
      const PERIODS = [["week", tr("7 days")], ["month", tr("This month")],
        ["year", tr("This year")]];
      const periods = seg(PERIODS, period, (v) => { period = v; draw(); });
      periods.setAttribute("role", "group");
      periods.setAttribute("aria-label", tr("Period"));
      const tokens = (n) => n >= 1e9 ? `${(n / 1e9).toFixed(1)}B` : n >= 1e6 ? `${(n / 1e6).toFixed(1)}M`
        : n >= 1e3 ? `${Math.round(n / 1e3)}K` : String(n);
      const since = (p, back = 0) => {
        const d = new Date();
        if (p === "year") d.setFullYear(d.getFullYear() - back, 0, 1);
        else if (p === "month") d.setMonth(d.getMonth() - back, 1);
        else d.setDate(d.getDate() - 7 * (back + 1));
        d.setHours(0, 0, 0, 0);
        return d.getTime() / 1000;
      };
      const result = el("div", "usage-result"), draw = () => {
        periods.querySelectorAll("button").forEach((b, i) => b.classList.toggle("on", PERIODS[i][0] === period));
        const from = since(period);
        const found = data.items.filter((s) => s.updated >= from && mine(s));
        const cost = found.reduce((n, s) => n + (s.cost || 0), 0);
        // the same stretch of the period before, so "up 30%" compares like with like
        let change = null;
        {
          const start = since(period, 1), stop = period === "week" ? from : start + (Date.now() / 1000 - from);
          const earlier = data.items.filter((s) => s.updated >= start && s.updated < stop && mine(s))
            .reduce((n, s) => n + (s.cost || 0), 0);
          if (earlier > 0) change = cost / earlier - 1;
        }

        const overview = el("div", "usage-overview"), head = el("div", "usage-head"), total = el("div", "usage-total");
        const whole = money(cost), cents = /^\$[\d,]+\.\d\d$/.test(whole) ? whole.slice(-3) : "";
        const figure = el("b", "", cents ? whole.slice(0, -3) : whole);
        if (cents) figure.append(el("small", "", cents));
        const caption = onPlan() ? { month: tr("Covered by your plan this month, at API prices"),
          week: tr("Covered by your plan in the last 7 days, at API prices"),
          year: tr("Covered by your plan this year, at API prices") }[period]
          : { month: tr("Spent this month"), week: tr("Spent in the last 7 days"),
            year: tr("Spent this year") }[period];
        total.append(el("span", "label", caption), figure);
        if (change !== null) {
          const was = { month: tr("the same days last month"),
            week: tr("the 7 days before"), year: tr("the same days last year") }[period];
          const pct = `${Math.abs(Math.round(change * 100))}%`;
          total.append(el("span", "change", change >= 0
            ? tr("↑ $1 on $2", pct, was) : tr("↓ $1 on $2", pct, was)));
        }
        head.append(total, periods);
        overview.append(head);
        // nothing spent in the period: a sentence that says so, not an empty chart that looks broken
        overview.append(cost > 0 ? usageChart(found, period)
          : el("div", "usage-empty", onPlan() ? tr("Nothing used on this plan in this period.")
            : tr("Nothing spent in this period.")));
        const figures = el("div", "usage-figures");
        const stat = (label, n) => { const box = el("div", "usage-stat");
          box.append(el("span", "", label), el("b", "", n)); return box; };
        figures.append(stat(tr("Conversations"), found.length.toLocaleString(document.documentElement.lang)),
          stat(tr("Per conversation"), found.length ? money(cost / found.length) : "—"),
          stat(tr("Input tokens"), tokens(found.reduce((n, s) => n + (s.input || 0), 0))),
          stat(tr("Output tokens"), tokens(found.reduce((n, s) => n + (s.output || 0), 0))));
        overview.append(figures);
        result.replaceChildren(overview);

        const models = new Map();
        for (const s of found) {
          const m = models.get(s.model) || { cost: 0, priced: false, count: 0 };
          m.cost += s.cost || 0; m.count += 1; m.priced = m.priced || s.cost_known !== false;
          models.set(s.model, m);
        }
        if (!models.size) return;
        result.append(el("h3", "", tr("By model")), modelRing(models, cost));
        if (found.some((s) => s.cost_known === false)) {
          result.append(text(tr("Some models have no known price, so the totals leave them out.")));
        }
      };
      // asked apart from the totals: a service may take seconds to answer, and the page should not wait for it
      const limitsBox = el("div", "usage-limits-slot");
      const drawLimits = () => {
        const shown = limitItems.filter((item) => !service || item.service === service);
        limitsBox.replaceChildren(...(shown.length ? [el("h3", "", tr("Plan limits")),
          planLimits(shown, () => loadLimits(true))] : []));
      };
      const loadLimits = async (fresh) => {
        const found = await request("limits", fresh ? { fresh: 1 } : {}).catch(() => ({ items: [] }));
        if (!active(body)) return;
        limitItems = found.items;
        drawLimits();
      };
      loadLimits(false);
      const filter = el("label", "usage-filter");
      filter.append(el("span", "", tr("Service")), select([["", tr("All services")],
        ...services.map((name) => [name, name])], service, (value) => { service = value; drawLimits(); draw(); }));
      filter.hidden = !services.length;
      body.replaceChildren(filter, limitsBox, result,
        text(data.note, "lede fine-print"),
        text(tr("A conversation counts in the period it was last used in, whole; this is not an invoice. Not every "
          + "service reports its quota, and none is made up here."), "lede fine-print"));
      body.append(tuningPanel());
      draw();
    },
    async trash(body) {
      const data = await request("trash");
      if (!active(body)) return;
      body.replaceChildren();
      for (const s of data.items) {
        const forget = button(tr("Delete…"), async () => {
          if (!await danger(tr("Delete for good?"),
            tr("“$1” and its history cannot be brought back. The files it changed stay as they are.",
              s.title || s.id), tr("Delete"))) return;
          await post("purge", { id: s.id, confirm: s.id }); await open("trash");
        }, "danger");
        forget.title = tr("Delete permanently");
        body.append(card(s.title || s.id, s.cwd ? short(s.cwd) : tr("No project"),
          button(tr("Restore"), async () => {
            const done = await post("restore", { id: s.id }); await loadOverview(); await openSession(done.id);
          }), forget));
      }
      if (!data.items.length) body.append(el("div", "card empty", tr("Trash is empty.")));
      body.append(text(tr("Restoring brings back the history, attachments and snapshots. Deleting for good does not "
        + "touch the files a conversation changed.")));
    },
    async compaction(body) {
      const data = await request("advanced");
      if (!active(body)) return;
      const sid = view.session;
      let defaults = data.values.compaction || {};
      let scope = sid ? "current" : "defaults";
      const draw = () => {
        const current = scope === "current";
        const saved = current ? view.state.compaction || {} : defaults;
        let enabled = Boolean(saved.enabled);
        const threshold = textBox(saved.threshold_tokens ?? "", "number", tr("Auto"));
        const reserve = textBox(saved.reserve_tokens ?? 16384, "number");
        const recent = textBox(saved.keep_recent_tokens ?? 20000, "number");
        threshold.min = "1";
        reserve.min = recent.min = "0";
        threshold.setAttribute("aria-label", tr("Start at (tokens)"));
        reserve.setAttribute("aria-label", tr("Headroom (tokens)"));
        recent.setAttribute("aria-label", tr("Keep recent (tokens)"));
        const overrides = field(tr("Per-model overrides (JSON)"),
          saved.model_overrides ? JSON.stringify(saved.model_overrides, null, 2) : "", "textarea");
        overrides.input.placeholder = '{ "model-name": { "threshold_tokens": 150000 } }';
        const tuning = el("div", "settings-block");
        tuning.append(el("h3", "", tr("When to summarize")),
          card(tr("Start at"), tr("Tokens in context. Empty: the window, less the headroom"),
            unit(threshold, "tokens")),
          card(tr("Headroom"), tr("Kept free for the model's reply"),
            unit(reserve, "tokens")),
          card(tr("Keep recent"), tr("The newest messages, kept word for word"),
            unit(recent, "tokens")),
          disclosure(tr("Per-model overrides"), overrides.wrap));
        tuning.hidden = !enabled;
        const target = select([["defaults", tr("New conversations")],
          ...(sid ? [["current", tr("This conversation and new ones")]] : [])], scope,
        (v) => { scope = v; draw(); });
        target.setAttribute("aria-label", tr("Apply to"));
        const save = button(tr("Save"), async () => {
          const next = { enabled, threshold_tokens: threshold.value.trim() ? Number(threshold.value) : null,
            reserve_tokens: Number(reserve.value), keep_recent_tokens: Number(recent.value) };
          if (overrides.input.value.trim()) next.model_overrides = JSON.parse(overrides.input.value);
          if (current) {
            const result = await api(`/api/sessions/${sid}/config`, { key: "compaction", value: next });
            if (view.session === sid) setState(result.state);
            toast(result.state.busy ? tr("Applies after the current turn")
              : tr("Context settings saved"));
          } else {
            await post("advanced", { values: { compaction: next } });
            defaults = next;
            toast(tr("Defaults saved for new conversations"));
          }
        }, "ink");
        body.replaceChildren(
          card(tr("Summarize automatically"), tr("Off: the model manages its own context. On: older "
            + "messages are summarized once the context fills up, and the original is archived."),
              toggle(enabled, (on) => {
            enabled = on; tuning.hidden = !on;
          }, tr("Summarize automatically"))),
          ...(sid ? [card(tr("Apply to"), "", target)] : []),
          tuning,
          actions("", save),
          text(tr("A summary loses detail and costs tokens of its own. A start above the window, less the headroom, "
            + "is capped there.")));
      };
      draw();
    },
    // Models, as a newcomer meets it: what new conversations will use and whether it works, the connections as
    // rows that open in place (model from a list, effort from three steps, the key pasted where it is missing),
    // and adding one as two steps: pick a service, then sign in or paste its key. Everything else about a
    // connection (protocol, endpoint, gateway, limits) is under its Advanced settings, the full editor.
    async models(body, sid, options = {}) {
      if (modelsView.advanced === "active") {
        modelsView.advanced = (await request("connections")).active;
        if (!active(body)) return;
      }
      if (modelsView.advanced) {
        const back = button(tr("Back to Models"), () => {
          modelsView.advanced = null; panels.models(body, sid, options);
        }, "quiet-btn back-link");
        back.prepend(icon("back"));
        const inner = el("div", "workbench");
        inner.dataset.section = "models";
        body.replaceChildren(back, inner);
        await panels.connections(inner, sid, { ...options, connectionId: modelsView.advanced,
          selected: (id) => { modelsView.advanced = id; options.selected?.(id); } });
        return;
      }
      let data = await request("connections");
      if (!active(body)) return;
      body.classList.add("models-simple");

      const ordered = [...data.presets.filter((p) => subscriptions.includes(p.id)),
        ...data.presets.filter((p) => ![...subscriptions, "custom", "ollama", "lmstudio"].includes(p.id)),
        ...["ollama", "lmstudio", "custom"].map((id) => data.presets.find((p) => p.id === id)).filter(Boolean)];
      const iconSettings = (p, line, sub) => {
        const icons = el("div", "connection-icons"), label = tr("Connection icon");
        icons.setAttribute("role", "group");
        icons.setAttribute("aria-label", label);
        const defaults = autoMonogram(p.name), letters = el("input"), custom = el("input");
        letters.type = "text";
        letters.placeholder = defaults.text;
        letters.autocomplete = "off";
        letters.title = tr("One or two characters");
        letters.setAttribute("aria-label", letters.title);
        custom.type = "color";
        custom.title = tr("Custom color");
        custom.setAttribute("aria-label", custom.title);
        const auto = button(tr("Auto"), () => update(null));
        auto.setAttribute("aria-label", auto.textContent);
        const titles = [tr("Blue"), tr("Violet"), tr("Pink"), tr("Orange"), tr("Green"), tr("Cyan")];
        const colors = connectionColors.map((color, i) => {
          const swatch = el("button", "icon-swatch");
          swatch.type = "button";
          swatch.style.backgroundColor = color;
          swatch.title = titles[i];
          swatch.setAttribute("aria-label", swatch.title);
          swatch.onclick = () => pick(color);
          return swatch;
        });
        const sync = (choice) => {
          letters.value = choice?.text || "";
          custom.value = choice?.color || defaults.color;
          auto.setAttribute("aria-pressed", String(!choice));
          colors.forEach((node, i) => node.setAttribute("aria-pressed", String(choice?.color === connectionColors[i])));
        };
        // Clicking a color also commits a focused text field. Keep those writes in order.
        let pending = Promise.resolve();
        const update = (choice) => {
          sync(choice);
          pending = pending.then(guard(async () => {
            try {
              await post("connection", { operation: "icon", id: p.id, icon: choice });
              p.icon = choice;
              line.querySelector(".svc-mark").replaceWith(connectionMark(p, data.presets));
            } catch (error) { sync(p.icon); throw error; }
          }));
        };
        const pick = (color) => {
          const text = [...letters.value.trim()].slice(0, 2).join("") || defaults.text;
          update({ text, color });
        };
        letters.onchange = custom.onchange = () => pick(custom.value);
        letters.onkeydown = (e) => { if (e.key === "Enter" && !e.isComposing) letters.blur(); };
        const palette = el("div", "icon-palette");
        palette.append(...colors, custom);
        icons.append(auto, letters, palette);
        sync(p.icon);
        return sub(label, "", icons);
      };
      const serviceOf = (p) => connectionService(p, data.presets);
      // a model as people say it (Claude Opus 5.5), with the gateway's word for where it comes from (acme);
      // the exact ID stays in the tooltip and in what is saved
      const modelOf = (p) => p.config.model || p.default_model || "";
      const nameOf = (id) => id ? [modelLabel(id), modelSource(id)].filter(Boolean).join(" · ") : "";
      const signs = (p) => p.config.provider === "copilot" || subscriptions.includes(p.config.auth)
        || (serviceOf(p)?.id === "chatgpt");
      const state = (p) => p.credential?.ready ? ["ok", tr("Ready")]
        : signs(p) || p.config.auth === "google" || externalSignIns.includes(p.config.auth)
          ? ["warn", tr("Needs you to sign in")]
          : ["warn", tr("Needs an API key")];
      const refreshConnections = async () => {
        await loadOverview();
        if (!view.session) { view.models = null; drawModel(); }
        data = await request("connections");
        if (active(body)) draw();
      };
      const save = async (p, change, key = null) => {
        await post("connection", { id: p.id, name: p.name, config: { ...p.config, ...change }, key });
        await refreshConnections();
      };
      const draw = () => {
        // Cancel and Other services replace the form without closing the Settings panel.
        signInVersion++;
        const current = data.items.find((p) => p.id === data.active);
        if (modelsView.open === undefined) {
          const first = current?.credential?.ready ? null : (current || null);
          modelsView.open = first ? first.id : null;
          if (!data.items.some((p) => p.credential?.ready)) modelsView.adding = modelsView.adding || "pick";
        }
        const nodes = [];
        // what new conversations use, and whether it works yet
        const hero = el("div", "models-hero");
        if (current) {
          const [tone, said] = state(current);
          const words = el("div", "what");
          const id = modelOf(current), title = el("b", "raw", id ? modelLabel(id) : current.name);
          title.title = id;
          words.append(el("span", "eyebrow", tr("New conversations use")), title,
            el("span", `status ${tone}`, [current.name, modelSource(id), said].filter(Boolean).join(" · ")));
          // the model's brand in the large tile: what new conversations use is a model, not a route
          const tile = brandTile([id], current.name);
          tile.classList.add("large");
          hero.append(tile, words);
        } else {
          hero.append(el("div", "what", tr("No model is set up yet. Pick a service below to start.")));
        }
        nodes.push(hero);
        if (modelsView.adding) nodes.push(...adding());
        else {
          const add = button(tr("Add connection"), () => { modelsView.adding = "pick"; draw(); }, "quiet-btn");
          add.prepend(icon("plus"));
          nodes.push(heading(tr("Your connections"), add));
          for (const p of data.items) nodes.push(...row(p, p.id === data.active));
        }
        body.replaceChildren(...nodes);
      };
      const row = (p, isDefault) => {
        const open = modelsView.open === p.id;
        const line = el("div", "card svc model-conn");
        line.dataset.connection = p.id;
        line.tabIndex = 0;
        line.setAttribute("role", "button");
        line.setAttribute("aria-expanded", String(open));
        const [tone, said] = state(p), what = el("div", "what"), sub = el("span", "svc-line");
        what.append(el("b", "raw", p.name));
        const shown = el("span", "svc-detail", nameOf(modelOf(p)));
        shown.title = modelOf(p);
        sub.append(shown, el("span", `state ${tone}`, said));
        what.append(sub);
        line.append(connectionMark(p, data.presets), what);
        if (isDefault) {
          const badge = el("span", "svc-default");
          badge.append(icon("check"), el("span", "", tr("Default")));
          badge.title = tr("New conversations use this connection");
          line.append(badge);
        } else {
          const use = button(tr("Make default"), async () => {
            await post("connection", { id: p.id, operation: "activate" });
            await loadOverview();
            data = await request("connections");
            if (active(body)) draw();
            toast(tr("New conversations will use $1", p.name));
          });
          use.classList.add("reveal");
          line.append(use);
        }
        const chevron = icon("down");
        chevron.classList.add("chevron");
        line.append(chevron);
        const toggleOpen = (event) => {
          if (event.target.closest("button")) return;
          modelsView.open = open ? null : p.id; modelsView.replacing = false; draw();
        };
        line.addEventListener("click", toggleOpen);
        line.addEventListener("keydown", (event) => {
          if (event.target === line && (event.key === "Enter" || event.key === " ")) {
            event.preventDefault(); toggleOpen(event);
          }
        });
        if (!open) return [line];
        line.classList.add("open");
        return [line, ...details(p, isDefault, line)];
      };
      const details = (p, isDefault, line) => {
        const rows = [];
        const sub = (title, detail, ...controls) => { const c = card(title, detail, ...controls);
          c.classList.add("conn-sub"); return c; };
        // the key first when it is missing: nothing else works without it
        const keyRow = () => {
          if (p.credential?.cliproxy) {
            const source = p.credential.source;
            const detail = source === "client-key" ? "~/.config/cliproxyapi/client-key"
              : source === "environment" ? "CLIPROXY_API_KEY" : source === "saved" ? tr("Saved key")
                : tr("Check ~/.config/cliproxyapi/client-key or CLIPROXY_API_KEY.");
            return sub(tr("CLIProxy client key"), detail);
          }
          if (p.config.auth === "none") return sub(tr("Key"), tr("Not needed for this service."));
          if (p.config.provider === "copilot") {
            return sub("GitHub Copilot", p.credential?.ready
              ? tr("Signed in with your Copilot subscription.")
              : tr("Requires the optional official SDK; uses your Copilot subscription."),
            button(tr("Sign in with GitHub"), () => signIn(refreshConnections, "copilot"), "ink"));
          }
          if (oauthServices.includes(p.config.auth)) {
            const service = p.config.auth, label = serviceOf(p).name;
            const refresh = async () => { data = await request("connections"); if (active(body)) draw(); };
            if (!p.credential?.ready) return sub(label, tr("Sign in to use this connection."),
              button(tr("Sign in"), () => signIn(refresh, service), "ink"));
            if (service === "claude-code") return sub(label, tr("Linked to Claude Code."),
              button(tr("Disconnect"), async () => {
                if (!await danger(tr("Disconnect Claude Code?"),
                  tr("Claude Code stays signed in. Freehand will stop using it."),
                  tr("Disconnect"))) return;
                await api("/api/logout", { service });
                await refresh();
              }, "quiet-btn"));
            return sub(label, tr("Signed in"), button(tr("Sign out"), async () => {
              if (!await danger(tr("Sign out of $1?", label),
                tr("Removes the local sign-in for all connections using this account."),
                tr("Sign out"))) return;
              await api("/api/logout", { service });
              await refresh();
            }, "quiet-btn"));
          }
          if (signs(p)) {
            if (p.credential?.ready) return sub(tr("ChatGPT"), tr("Signed in with your ChatGPT plan."));
            return sub(tr("ChatGPT"), tr("Sign in with your ChatGPT plan to use it."),
              button(tr("Sign in with ChatGPT"), () => signIn(refreshConnections), "ink"));
          }
          if (externalSignIns.includes(p.config.auth)) return sub(p.credential?.label || p.config.auth,
            p.credential?.problem || (p.config.auth === "command"
              ? tr("Your command prints the key when a request needs one. Change it in config.json.")
              : tr("Requests are signed with the account on this computer.")));
          // Vertex AI: Google's own tools keep the sign-in; there is no key to paste here
          if (p.config.auth === "google") return sub(tr("Google Cloud sign-in"),
            p.credential?.ready ? tr("Found on this computer.")
              : tr("Run `gcloud auth application-default login`, and install freehand-ai[vertex]."));
          const box = textBox("", "password", tr("Paste your API key"));
          box.autocomplete = "new-password";
          box.setAttribute("aria-label", "API key");
          const keep = button(tr("Save key"), async () => {
            if (!box.value.trim()) { box.focus(); return; }
            await save(p, {}, box.value.trim());
            toast(tr("Key saved"));
          }, "ink");
          const where = { environment: tr("From your environment."),
            saved: tr("Saved on this computer.") }[p.credential?.source];
          if (where && !modelsView.replacing) {
            const change = button(tr("Replace"), () => { modelsView.replacing = true; draw(); });
            return sub(tr("API key"), where, change);
          }
          const r = sub(tr("API key"), where || tr("Paste the key from your account with this service."), box, keep);
          r.classList.add("key-entry");
          box.addEventListener("keydown", (event) => { if (event.key === "Enter") keep.click(); });
          if (!where) setTimeout(() => box.isConnected && box.focus());
          return r;
        };
        let editingKey = false;
        const keyCard = keyRow();
        keyCard.addEventListener("input", () => { editingKey = true; checkCard.updateCheck(); });
        rows.push(keyCard);
        // the model, from what the service lists; any other ID can still be typed
        const currentModel = p.config.model || "";
        let listed = connectionChecks.get(p.id)?.models;
        const picker = select([], "");
        picker.setAttribute("aria-label", tr("Model"));
        const fillPicker = () => {
          const names = [...new Set([currentModel, ...(p.models || listed || [])].filter(Boolean))];
          picker.replaceChildren();
          const option = (value, label) => { const o = el("option", "", label); o.value = value; o.title = value;
            picker.append(o); };
          const fallback = p.default_model ? nameOf(p.default_model) : "";
          option("", fallback ? tr("Service default ($1)", fallback)
            : tr("Service default"));
          names.forEach((n) => option(n, nameOf(n)));
          option("\u0000other", tr("Other model…"));
          picker.value = currentModel;
        };
        fillPicker();
        const custom = textBox(currentModel, "text", tr("Model ID"));
        custom.setAttribute("aria-label", tr("Model ID"));
        custom.hidden = true;
        const choose = async (model) => {
          await save(p, { model });
          if (model && modelsView.pendingDefault === p.id) {
            modelsView.pendingDefault = null;
            await post("connection", { id: p.id, operation: "activate" });
            await loadOverview();
            if (!view.session) { view.models = null; drawModel(); }
            data = await request("connections");
            if (active(body)) draw();
            toast(tr("New conversations will use $1; another can be chosen here",
              modelLabel(model)));
          } else toast(tr("Model saved"));
        };
        picker.addEventListener("change", guard(async () => {
          if (picker.value === "\u0000other") { custom.hidden = false; custom.focus(); return; }
          await choose(picker.value || null);
        }));
        custom.addEventListener("change", guard(async () => {
          if (custom.value.trim() === currentModel) return;
          await choose(custom.value.trim() || null);
        }));
        const modelCard = sub(tr("Model"), "", picker, custom);
        const modelDetail = el("span");
        modelCard.querySelector(".what").append(modelDetail);
        rows.push(modelCard);
        // Models: the list this connection's pickers offer. Saved names and names the last check found are shown
        // (plus names typed below); ticking only edits a per-connection draft, so nothing is fetched or redrawn.
        // Which models the composer's picker offers for this connection. Two states, said outright: everything the
        // service lists (asked each time the picker opens), or only the ones turned on here (the service is not
        // asked). A change applies as it is made; there is no draft to save.
        const modelStatus = el("span", "model-list-status");
        modelStatus.setAttribute("role", "status");
        const modelMode = seg([["all", tr("All from the service")],
          ["chosen", tr("Only chosen")]], "all", (v) => guard(() => setMode(v))());
        modelMode.classList.add("model-list-mode");
        modelMode.setAttribute("role", "group");
        modelMode.setAttribute("aria-label", tr("Models in the picker"));
        const modelsCard = sub(tr("Models in the picker"), "", modelMode);
        modelsCard.classList.add("model-list-card");
        modelsCard.querySelector(".what").append(modelStatus);
        const modelFilter = textBox("", "search", tr("Search or add a model ID"));
        modelFilter.setAttribute("aria-label", tr("Search or add a model ID"));
        const checklist = el("div", "model-list");
        const modelListDraft = () => {
          let draft = modelListDrafts.get(p.id);
          if (!draft) {
            draft = { mode: "", order: [], last: [] };
            modelListDrafts.set(p.id, draft);
          }
          return draft;
        };
        const modeNow = () => (p.models?.length || modelListDrafts.get(p.id)?.mode === "chosen" ? "chosen" : "all");
        // the rows in their own order (in use, chosen, offered by the service, typed), independent of the search
        const candidateNames = () => {
          // a row keeps the place it first had (chosen, then offered by the service, then typed): turning it on
          // or off must not move it under the pointer, and one turned off stays to be turned on again
          const draft = modelListDraft();
          draft.order = [...new Set([...draft.order, ...(p.models || []), ...(listed || [])])];
          return [...new Set([...(currentModel ? [currentModel] : []), ...draft.order])];
        };
        const limitReason = (names) => (names.length > 1000
          ? tr("At most 1000 models can be chosen.")
          : names.some((name) => name.length > 1000)
            ? tr("Each model ID is at most 1000 characters.")
            : JSON.stringify(names).length > 100000
              ? tr("The list is too large to save.") : "");
        const saveModels = async (names) => {
          const reason = limitReason(names);
          if (reason) { toast(reason); drawModelsList(); return; }
          const before = p.models;
          p.models = names;                // the switch answers the click at once; the save follows
          drawModelsList();
          try {
            const save = post("connection", { operation: "models", id: p.id, models: names });
            await trackModelListSave(p.id, save);
            await loadOverview();
            if (!view.session) drawModel();
            data = await request("connections");
          } catch (error) {
            if (p.models === names) p.models = before;      // not saved: the card shows what the file still holds
            throw error;
          } finally {
            if (active(body)) {              // in place: the search, the focus and the scroll stay
              const selected = picker.value;
              fillPicker();
              if ([...picker.options].some((o) => o.value === selected)) picker.value = selected;
              drawModelsList();
            }
          }
        };
        const setMode = async (mode) => {
          if (mode === modeNow()) return;
          const draft = modelListDraft();
          draft.mode = mode;
          if (mode === "all") {
            draft.last = p.models || [];   // coming back restores what was chosen
            if (p.models?.length) await saveModels([]); else drawModelsList();
            return;
          }
          const start = draft.last.length ? draft.last : currentModel ? [currentModel] : [];
          if (start.length) await saveModels(start); else drawModelsList();
        };
        const setChosen = (name, on) => {
          const chosen = new Set(p.models || []);
          if (on) chosen.add(name); else chosen.delete(name);
          return saveModels(candidateNames().filter((n) => n === currentModel || chosen.has(n)));
        };
        const addTyped = async () => {
          const name = modelFilter.value.trim();
          if (!name) return;
          if (!candidateNames().includes(name)) modelListDraft().order.push(name);
          modelFilter.value = "";
          await setChosen(name, true);
        };
        const drawModelsList = () => {
          const mode = modeNow();
          const chosen = new Set(p.models || []);
          const discovered = new Set(listed || []);
          [...modelMode.children].forEach((b, i) => {
            const on = (i === 0) === (mode === "all");
            b.classList.toggle("on", on);
            b.setAttribute("aria-pressed", String(on));
          });
          modelTools.hidden = checklist.hidden = mode === "all";
          modelStatus.textContent = mode === "all"
            ? (listed?.length
              ? tr("Everything the service offers ($1 right now), asked each time the picker opens.", listed.length)
              : tr("Everything the service offers, asked each time the picker opens."))
            : chosen.size
              ? tr("Only the $1 turned on below. The service is not asked.",
                chosen.size)
              : tr("Turn on the models to list. Until then the picker shows everything the service offers.");
          if (mode === "all") { checklist.replaceChildren(); return; }
          const all = candidateNames();
          const query = modelFilter.value.trim();
          const needle = query.toLowerCase();
          // a check that finishes while the person works down the list must not drop their place
          const focusedName = checklist.contains(document.activeElement)
            ? document.activeElement.closest(".model-row")?.dataset.name : null;
          const scrolled = checklist.scrollTop;
          checklist.replaceChildren();
          for (const name of all.filter((n) => !needle || n.toLowerCase().includes(needle))) {
            const row = el("div", "model-row");
            row.dataset.name = name;
            const inUse = name === currentModel;
            row.append(el("span", "model-row-name", name));
            if (inUse) row.append(el("span", "model-row-mark", tr("in use")));
            // worth a word only against a list the service did give
            if (listed?.length && !discovered.has(name)) {
              row.append(el("span", "model-row-mark", tr("not listed by the service")));
            }
            const sw = toggle(inUse || chosen.has(name), (on) => guard(() => setChosen(name, on))(), name);
            sw.disabled = inUse;             // the composer shows the in-use model only when the list has it
            if (inUse) sw.title = tr("The model in use is always listed");
            row.append(sw);
            checklist.append(row);
          }
          if (query && !all.includes(query)) {
            const add = el("button", "model-row model-row-add");
            add.type = "button";
            add.append(icon("plus"), el("span", "model-row-name", tr("Add “$1”", query)));
            add.addEventListener("click", () => guard(addTyped)());
            checklist.append(add);
          }
          if (focusedName) {
            [...checklist.querySelectorAll(".model-row")].find((r) => r.dataset.name === focusedName)
              ?.querySelector(".switch")?.focus();
            checklist.scrollTop = scrolled;
          }
        };
        let filterTimer = 0;
        modelFilter.addEventListener("input", () => {
          clearTimeout(filterTimer);
          filterTimer = setTimeout(drawModelsList, 80);
        });
        modelFilter.addEventListener("keydown", (event) => {
          if (event.key === "Enter") { event.preventDefault(); guard(addTyped)(); }
        });
        const modelTools = el("div", "model-list-tools");
        modelTools.append(modelFilter);
        modelsCard.append(modelTools, checklist);
        drawModelsList();
        const updateModels = (check) => {
          listed = check?.models;
          const selected = picker.value;
          fillPicker();
          if ([...picker.options].some((o) => o.value === selected)) picker.value = selected;
          const offered = p.models?.length ? p.models : listed;
          const detail = modelsView.pendingDefault === p.id && !offered?.length
            ? tr("Choose a model to start using this connection.")
            : check?.pending ? tr("Loading the models this service offers…")
              : !offered?.length
                ? tr("Choose Other model to type a model ID.")
                : tr("Pick one, or choose Other model to type one.");
          modelDetail.textContent = detail;
          if (offered?.length && modelsView.pendingDefault === p.id && !p.config.model && selected !== "\u0000other") {
            guard(() => choose(offered[0]))();
          }
          if (!check?.pending) drawModelsList();   // a pending re-check must not rebuild under a ticking finger
        };
        const checkCard = connectionCheckCard(p.id, sid, () => !editingKey, updateModels);
        checkCard.classList.add("conn-sub");
        rows.push(checkCard);
        rows.push(modelsCard);
        if (p.credential?.ready && !connectionChecks.has(p.id)) checkConnection(p.id, sid);
        // effort in three steps, with the model's own default first
        const efforts = [["", tr("Default")], ["low", tr("Low")], ["medium", tr("Medium")],
          ["high", tr("High")]];
        const effortNow = p.config.reasoning_effort || "";
        if (effortNow && !efforts.some(([v]) => v === effortNow)) efforts.push([effortNow, effortNow]);
        rows.push(sub(tr("Thinking"), tr("How hard the model thinks before it answers."),
          seg(efforts, effortNow, guard(async (v) => {
          await save(p, { reasoning_effort: v || null });
          toast(tr("Saved"));
        }))));
        rows.push(iconSettings(p, line, sub));
        const more = el("div", "card conn-sub conn-links");
        const advanced = button(tr("Advanced settings"), () => {
          modelsView.advanced = p.id; panels.models(body, sid, options);
        }, "quiet-btn");
        more.append(advanced);
        if (!isDefault) {
          more.append(button(tr("Delete connection"), async () => {
            if (!await danger(tr("Delete connection?"), tr(
              "Only this saved connection is removed. Existing conversations and saved keys are kept."),
                tr("Delete connection"))) return;
            await post("connection", { operation: "delete", id: p.id, confirm: true });
            data = await request("connections");
            if (active(body)) draw();
          }, "quiet-btn danger"));
        }
        rows.push(more);
        return rows;
      };
      // adding a connection: the service first, then how to reach it
      const adding = () => {
        const nodes = [];
        const cancel = data.items.length ? button(tr("Cancel"), () => { modelsView.adding = null; draw(); },
          "quiet-btn") : null;
        if (modelsView.adding === "pick") {
          nodes.push(heading(tr("Add a connection"), ...(cancel ? [cancel] : [])),
            text(tr("Choose the service you have an account with.")));
          const grid = el("div", "service-grid");
          for (const preset of ordered) {
            const tile = el("button", "service-tile");
            tile.type = "button";
            tile.dataset.service = preset.id;
            const hint = preset.id === "copilot" ? tr("Your Copilot subscription, official SDK")
              : preset.id === "codex" ? tr("OpenAI subscription, no key")
              : preset.id === "opencode" ? tr("OpenCode Go subscription, no key")
              : preset.id === "claude-code" ? tr("Use the installed Claude Code CLI")
              : preset.id === "claude" ? tr("Anthropic subscription, no key")
              : preset.id === "chatgpt" ? tr("Your ChatGPT plan, no key")
              : preset.id === "cliproxy" ? tr("Local model pool")
              : ["ollama", "lmstudio"].includes(preset.id) ? tr("Runs on this computer")
                : preset.id === "custom" ? tr("Any compatible endpoint")
                  : preset.config.auth === "google" ? tr("Google Cloud sign-in, no key")
                    : tr("API key");
            const words = el("span", "words");
            words.append(el("b", "", preset.id === "chatgpt" ? "ChatGPT" : preset.name.replace(/ \(local\)$/, "")),
              el("span", "", hint));
            tile.append(preset.id === "custom" ? brandTile([], preset.name)
              : serviceTile(preset.id, preset.name), words);
            tile.addEventListener("click", () => { modelsView.adding = preset.id; draw(); });
            grid.append(tile);
          }
          nodes.push(grid);
          return nodes;
        }
        const preset = data.presets.find((p) => p.id === modelsView.adding);
        const back = button(tr("Other services"), () => { modelsView.adding = "pick"; draw(); },
          "quiet-btn back-link");
        back.prepend(icon("back"));
        const name = preset.id === "chatgpt" ? "ChatGPT" : preset.id === "custom" ? "" : preset.name;
        nodes.push(back, heading(name ? tr("Connect $1", name)
          : tr("Connect a compatible service"), ...(cancel ? [cancel] : [])));
        const rows = [];
        const config = { ...preset.config };
        const fieldsOf = {};
        let keyHeader = "api_key";
        const named = textBox(name, "text", tr("e.g. Work gateway"));
        named.setAttribute("aria-label", tr("Name"));
        if (preset.id === "custom") {
          rows.push(card(tr("Name"), tr("How it is listed here."), named));
          fieldsOf.api_base = textBox("", "url", "https://…/v1");
          fieldsOf.api_base.setAttribute("aria-label", tr("Address"));
          rows.push(card(tr("Address"), tr("The service's API address, usually ending in /v1."), fieldsOf.api_base));
          const speaks = seg([["openai-chat", tr("OpenAI compatible")], ["anthropic", "Anthropic"]],
            config.provider, (v) => {
              config.provider = v;
              sent.hidden = v !== "anthropic";
              speaks.querySelectorAll("button").forEach((b) => b.classList.toggle("on", b.dataset.value === v));
            });
          speaks.querySelectorAll("button").forEach((b, i) => { b.dataset.value = ["openai-chat", "anthropic"][i]; });
          // the Anthropic API has a key header of its own, which some gateways do not read
          const header = select([["api_key", "x-api-key"], ["bearer", "Authorization: Bearer"]], "api_key",
            (v) => { keyHeader = v; });
          header.setAttribute("aria-label", tr("Key header"));
          const sent = card(tr("Key header"), tr("How the service expects the key."), header);
          sent.hidden = config.provider !== "anthropic";
          rows.push(card(tr("Speaks"), "", speaks), sent);
        } else if (config.auth === "none") {
          fieldsOf.api_base = textBox(config.api_base || "", "url", "http://localhost…");
          fieldsOf.api_base.setAttribute("aria-label", tr("Address"));
          rows.push(card(tr("Address"), tr("Where it runs on this computer."),
            fieldsOf.api_base));
        }
        // what a service's address leaves open (Amazon Bedrock's region, an Azure resource), and the name Azure
        // calls a model by: asked here and filled in when the connection is added
        const placeNames = { region: [tr("Region"),
          tr("Where your account's models are enabled, like us-east-1.")], resource: [tr("Resource"),
          tr("Your resource's name, as it appears in its endpoint address.")],
          project: [tr("Project"), tr("Your Google Cloud project's ID, as `gcloud config get project` shows it.")] };
        const places = Object.entries(preset.places || {}).map(([place, spec]) => {
          const [title, hint] = placeNames[place] || [place, ""];
          const box = textBox(spec.value || "", "text", { region: "us-east-1", project: "my-project" }[place]
            || "my-resource");
          box.setAttribute("aria-label", title);
          rows.push(card(title, hint, box));
          return { place, spec, box };
        });
        const deployment = preset.deployment ? textBox(config.model || "", "text", config.model || "") : null;
        if (deployment) {
          deployment.setAttribute("aria-label", tr("Deployment"));
          rows.push(card(tr("Deployment"), tr("The name the model was given when it was deployed."), deployment));
        }
        const key = textBox("", "password", tr("Paste your API key"));
        key.autocomplete = "new-password";
        key.setAttribute("aria-label", "API key");
        if (preset.id === "cliproxy") {
          rows.push(card(tr("Local model pool"), config.gateway.api_base),
            card(tr("CLIProxy client key"), tr("Uses ~/.config/cliproxyapi/client-key or CLIPROXY_API_KEY. Checks "
              + "the model list before saving.")));
        } else if (config.auth === "api_key") {
          const known = data.items.find((p) => p.config.api_key_env && p.config.api_key_env === config.api_key_env
            && p.credential?.ready);
          const keyCard = card(tr("API key"), known ? tr("Already on this computer; leave empty to use it.") : name
            ? tr("From your $1 account.", name) : tr("From your service account."), key);
          if (preset.sign_in) {
            // the cloud's own account instead of a key: nothing is pasted or saved here
            const aws = preset.sign_in.auth === "aws";
            const title = aws ? tr("AWS sign-in") : tr("Microsoft Entra sign-in");
            const source = textBox("", "text", aws ? "default" : tr("The Azure CLI's"));
            const asks = aws ? tr("AWS profile") : tr("Tenant ID");
            source.setAttribute("aria-label", asks);
            const sourceCard = card(asks, preset.sign_in.problem || (aws
              ? tr("Optional. SSO, roles and access keys all work.")
              : tr("Optional. Uses the account of `az login`.")), source);
            const choose = (mode) => {
              config.auth = mode;
              keyCard.hidden = mode !== "api_key";
              sourceCard.hidden = mode === "api_key";
              if (mode !== "api_key") key.value = "";
            };
            const method = select([["api_key", tr("API key")], [preset.sign_in.auth, title]], "api_key", choose);
            method.setAttribute("aria-label", tr("Sign requests with"));
            fieldsOf.auth_source = source;
            rows.push(card(tr("Sign requests with"), "", method), sourceCard);
            choose("api_key");
          }
          rows.push(keyCard);
        }
        // Vertex AI: no key; requests are signed with the Google Cloud sign-in Google's own tools keep
        if (config.auth === "google") rows.push(card(tr("Google Cloud sign-in"),
          preset.signin || tr("Found on this computer; requests are signed with it.")));
        let asDefault = true;
        rows.push(card(tr("Use for new conversations"), "", toggle(true, (on) => { asDefault = on; },
          tr("Use for new conversations"))));
        nodes.push(...rows);
        const unique = (n) => {
          const taken = new Set(data.items.map((p) => p.name));
          if (!taken.has(n)) return n;
          for (let i = 2; ; i++) if (!taken.has(`${n} ${i}`)) return `${n} ${i}`;
        };
        const create = async () => {
          for (const [k, node] of Object.entries(fieldsOf)) config[k] = node.value.trim() || config[k] || null;
          if (config.auth === "api_key") delete config.auth_source;
          if (places.length) {
            let address = preset.address;
            for (const { place, spec, box } of places) {
              const value = box.value.trim();
              if (!new RegExp(`^(?:${spec.pattern})$`).test(value)) throw new Error(tr(`Enter ${spec.what}.`));
              address = address.replace(`{${place}}`, value);
            }
            config.api_base = address;
          }
          if (deployment) {
            if (!deployment.value.trim()) throw new Error(tr("Enter the deployment's name."));
            config.model = deployment.value.trim();
          }
          if (preset.id === "custom" && !config.api_base) throw new Error(tr("Enter the service's address."));
          if (preset.id === "custom") config.auth = !key.value.trim() ? "none"
            : config.provider === "anthropic" ? keyHeader : "api_key";
          // a connection to this service that never worked (a new install's own) is finished, not doubled
          const unfinished = preset.id !== "custom" && data.items.find((p) => serviceOf(p)?.id === preset.id
            && !p.credential?.ready);
          // a local server or a custom endpoint has no model anyone could name in advance: it is saved first, and
          // made the default once a model is chosen from what it lists
          const later = asDefault && !config.model && ["ollama", "lmstudio", "custom"].includes(preset.id);
          const result = await post("connection", unfinished
            ? { id: unfinished.id, name: unfinished.name, config: unfinished.config, preset: config,
              key: key.value.trim() || null, default: asDefault && !later }
            : { name: unique(named.value.trim() || name || "Custom"), config, key: key.value.trim() || null,
              default: asDefault && !later });
          if (later) modelsView.pendingDefault = result?.id;
          await loadOverview();
          if (!view.session) { view.models = null; drawModel(); }
          data = await request("connections");
          modelsView.adding = null;
          modelsView.open = result?.id || null;
          if (active(body)) draw();
          toast(tr("Connection added"));
        };
        if (preset.id === "copilot") {
          const ready = data.items.some((p) => p.config.provider === "copilot" && p.credential?.ready);
          nodes.push(actions(tr("Authorize with a GitHub device code. Requires freehand-ai[copilot]."),
          button(ready ? tr("Add") : tr("Sign in with GitHub"),
            () => ready ? create() : signIn(create, "copilot"), "ink")));
        } else if (oauthServices.includes(preset.id)) {
          const hint = preset.id === "claude-code"
            ? tr("Uses Claude Code on this computer for sign-in and requests. It opens a browser if needed.")
            : tr("Your browser will open for sign-in. No API key needed.");
          nodes.push(actions(hint,
            button(preset.ready ? tr("Add") : tr("Sign in"),
              () => preset.ready ? create() : signIn(create, preset.id), "ink")));
        } else if (preset.id === "chatgpt") {
          const ready = data.items.some((p) => serviceOf(p)?.id === "chatgpt" && p.credential?.ready);
          nodes.push(actions(tr("Opens ChatGPT in your browser to sign in."),
            button(ready ? tr("Add") : tr("Sign in with ChatGPT"),
              () => ready ? create() : signIn(create), "ink")));
        } else nodes.push(actions("", button(tr("Add connection"), create, "ink")));
        return nodes;
      };
      // SDK startup can take time on first use; keep polling until the device code is ready.
      const signIn = async (then, service = "chatgpt", agreed = false) => {
        // The action may be at the bottom of a scrolled page. Reveal each new message without moving focus.
        const reveal = (node) => { if (active(node)) node.scrollIntoView({ block: "nearest" }); };
        let signin;
        const version = ++signInVersion;
        const current = () => version === signInVersion && active(body);
        body.querySelector(".signin-notice")?.remove();       // one failure shown, however often it is tried
        try {
          ({ signin } = await api("/api/login", agreed ? { service, allow_plaintext: true } : { service }));
        } catch (error) {
          if (!current()) return;
          const notice = el("div", "card signin-notice", "");
          notice.append(text(error.message, "wb-error"));
          notice.setAttribute("role", "alert");
          body.prepend(notice);
          reveal(notice);
          return;
        }
        if (!current()) return;
        if (signin?.consent) {
          // Copilot's runtime runs with its keychain off: the person agrees to a credential file before any device
          // code is issued, instead of authorizing on GitHub and being refused afterwards.
          const ask = el("div", "card signin-consent",
            tr("Freehand runs the official Copilot runtime with its system keychain turned off, so your "
                + "GitHub sign-in is kept in a file under $1 instead of the keychain.", signin.consent));
          ask.setAttribute("role", "group");
          // Keep the original button busy through consent and the device flow. A second poller for the
          // same SDK login would otherwise run the connection callback twice.
          const accepted = await new Promise((resolve) => {
            ask.append(actions("", button(tr("Cancel"), () => resolve(false)),
              button(tr("Continue"), () => resolve(true), "ink")));
            body.querySelector(".signin-consent")?.remove();
            body.prepend(ask);
          });
          ask.remove();
          if (accepted && current()) return signIn(then, service, true);
          return;
        }
        let opened = false;
        const notice = el("div", "card signin-notice", tr("Starting sign-in…"));
        if (service === "claude-code") notice.textContent = tr("Connecting to Claude Code. If a browser opens on "
          + "this computer, finish signing in there.");
        notice.setAttribute("role", "status");
        body.prepend(notice);
        reveal(notice);
        try {
          for (let i = 0; i < 400 && current(); i++) {
            if (signin?.error) throw new Error(signin.error);
            if (signin?.url && !opened) {
              opened = true;
              window.open(signin.url, "_blank", "noopener");
              const link = el("a", "", tr("Open sign-in page"));
              link.href = signin.url; link.target = "_blank"; link.rel = "noopener noreferrer";
              notice.replaceChildren(text(signin.code
                ? tr("Enter code $1 on GitHub.", signin.code)
                : tr("Finish signing in in your browser.")), link);
              reveal(notice);
            }
            if (signin?.done) { await then(); notice.remove(); return; }
            await new Promise((r) => setTimeout(r, 1500));
            if (!current()) return;
            const next = await api(withCwd("/api/settings")).catch(() => null);
            // Settings reports the latest sign-in across services. An untagged result belongs to ChatGPT.
            if (next?.signin && (next.signin.service ?? "chatgpt") !== service) {
              notice.remove();
              return;
            }
            if (next?.signin) signin = next.signin;
          }
          if (current()) throw new Error(tr("Sign-in timed out. Try again."));
        } catch (error) {
          if (current()) notice.replaceChildren(text(error.message, "wb-error"));
          notice.setAttribute("role", "alert");
          reveal(notice);
        }
      };
      draw();
    },
    // how commands and requests behave, whatever the model: folded at the foot of General
    async limits(body) {
      const data = await request("advanced");
      if (!active(body)) return;
      const values = data.values, nodes = {};
      const defaults = { request_max_retries: 4, stream_max_retries: 5, stream_idle_timeout_ms: 300000 };
      const number = (key, title, detail, word = "") => {
        const node = textBox(values[key] ?? defaults[key] ?? "", "number", "");
        node.setAttribute("aria-label", title);
        nodes[key] = node;
        return card(title, detail, word ? unit(node, word) : node);
      };
      let network = values.unbounded_connection_retries ?? true;
      const policy = field(tr("Shell environment policy"), values.shell_environment_policy
        ? JSON.stringify(values.shell_environment_policy, null, 2) : "", "textarea");
      policy.input.setAttribute("aria-label", tr("Shell environment policy"));
      policy.wrap.querySelector("span").append(el("small", "", tr("Which variables commands see (JSON)")));
      const save = button(tr("Save"), async () => {
        const next = { unbounded_connection_retries: network };
        for (const [key, node] of Object.entries(nodes)) next[key] = node.value.trim() ? Number(node.value) : null;
        const typed = policy.input.value.trim();
        try { next.shell_environment_policy = typed ? JSON.parse(typed) : null; }
        catch { throw new Error(tr("The shell environment policy must be JSON.")); }
        await post("advanced", { values: next });
        toast(tr("Saved for new conversations"));
      }, "ink");
      body.replaceChildren(disclosure(tr("Commands and network"),
        number("bash_timeout_s", tr("Command timeout"), tr("How long one shell command may run"), "s"),
        number("request_max_retries", tr("Request retries"), tr("When a request fails")),
        number("stream_max_retries", tr("Reconnects"), tr("When a reply's stream breaks")),
        number("stream_idle_timeout_ms", tr("Silence before reconnecting"), "", "ms"),
        number("retry_budget_s", tr("Retry wait budget"), tr("Optional; excludes request time"), "s"),
        card(tr("Wait for the network"), tr("Keep retrying while the connection is down"),
          toggle(network, (on) => { network = on; }, tr("Wait for the network"))),
        policy.wrap,
        actions(tr("New conversations use these."), save)));
    },
    async connections(body, sid, options = {}) {
      let data = await request("connections");
      if (!active(body)) return;
      let selected = data.items.find((p) => p.id === options.connectionId)
        || data.items.find((p) => p.id === data.active);
      let dirty = false;
      const discard = async () => !dirty || await confirmDialog(tr("Discard unsaved changes?"),
        tr("The saved connection will not change."), tr("Discard changes"));
      const reload = async (id) => {
        options.selected?.(id);
        if (options.saved) await options.saved();
        else {
          data = await request("connections");
          if (active(body)) await redraw(data.items.find((p) => p.id === id)
            || data.items.find((p) => p.id === data.active));
        }
      };
      // what a row says under its name: the model, then whether it can be used yet
      const status = (p) => {
        const source = p.credential?.source;
        const signs = subscriptions.includes(p.config.auth) || p.config.provider === "copilot";
        const said = { environment: tr("Key from environment"), saved: tr("Key saved"),
          "client-key": tr("Local client key"),
          "sign-in": tr("Signed in"), none: tr("No key needed") }[source];
        return [p.config.model || p.default_model || tr("Service default"),
          said || (signs ? tr("Sign in below") : tr("Needs a key")), !said];
      };
      const redraw = async (profile) => {
        selected = profile; dirty = false;
        options.selected?.(profile.id);
        body.classList.add("connections-panel");
        // Every saved connection in sight, one row each: which is the default and which still needs a key is read
        // at a glance, and the one being edited is the one lit.
        const list = el("div", "connection-list");
        list.setAttribute("role", "list");
        list.setAttribute("aria-label", "Saved connections");
        const pick = async (p) => {
          if (p.id === selected.id) return;
          if (await discard()) await redraw(p);
        };
        const rowOf = (p) => {
          const row = el("div", "card svc connection-row");
          row.setAttribute("role", "listitem");
          row.dataset.connection = p.id || "";
          const isDefault = p.id && p.id === data.active, editing = p === profile || (p.id && p.id === profile.id);
          if (isDefault) row.classList.add("svc-current");
          if (editing) { row.classList.add("selected"); row.setAttribute("aria-current", "true"); }
          const tile = connectionMark(p, data.presets);
          const what = el("div", "what");
          // a name the person gave is theirs: "Gateway" stays Gateway in Chinese too
          what.append(el("b", p.name ? "raw" : "", p.name || tr("New connection")));
          if (p.id) {
            const [model, state, missing] = status(p);
            const line = el("span", "svc-line");
            line.append(el("span", "svc-detail mono", model), el("span", missing ? "state warn" : "state", state));
            what.append(line);
          } else what.append(el("span", "", tr("Not saved yet")));
          row.append(tile, what);
          if (isDefault) {
            const badge = el("span", "svc-default");
            badge.append(icon("check"), el("span", "", tr("Default")));
            badge.title = tr("New conversations use this connection");
            row.append(badge);
          } else if (p.id) {
            const makeDefault = button(tr("Make default"), async () => {
              if (dirty) throw new Error(tr("Save or cancel your changes first."));
              await post("connection", { id: p.id, operation: "activate" });
              await loadOverview();
              await reload(p.id);
              toast(tr("New conversations will use $1", p.name));
            });
            makeDefault.classList.add("reveal");
            row.append(makeDefault);
          }
          if (p.id && !editing) {
            row.tabIndex = 0;
            row.title = tr("Edit this connection");
            row.addEventListener("click", guard(async (event) => {
              if (!event.target.closest("button")) await pick(p);
            }));
            row.addEventListener("keydown", guard(async (event) => {
              if (event.target === row && (event.key === "Enter" || event.key === " ")) {
                event.preventDefault(); await pick(p);
              }
            }));
          }
          return row;
        };
        for (const p of data.items) list.append(rowOf(p));
        if (!profile.id) list.append(rowOf(profile));
        const add = button(tr("Add connection"), async () => {
          if (!await discard()) return;
          const preset = data.presets[0];
          await redraw({ name: "", config: { ...preset.config }, preset: preset.id });
        }, "quiet-btn");
        add.prepend(icon("plus"));
        add.disabled = !profile.id;
        const editor = el("div", "connection-editor");
        const title = profile.id ? tr("Edit $1", profile.name)
          : tr("New connection");
        body.replaceChildren(heading(tr("Connections"), add), list, heading(title), editor);
        const footer = [];
        if (profile.id && profile.id !== data.active) footer.push(button(tr("Delete connection"),
          async () => {
            if (!await danger(tr("Delete connection?"), tr(
              "Only this saved connection is removed. Existing conversations and saved keys are kept."),
                tr("Delete connection"))) return;
            await post("connection", { operation: "delete", id: profile.id, confirm: true });
            await reload(data.active);
          }, "danger quiet-btn delete"));
        footer.push(button(profile.id ? tr("Cancel changes") : tr("Cancel"), async () => {
          if (await discard()) await redraw(data.items.find((p) => p.id === (profile.id || data.active)));
        }));
        await panels.modelConfiguration(editor, true, { ...options, connection: profile, footer,
          presets: profile.id ? null : data.presets, pickPreset: async (id) => {
            const preset = data.presets.find((p) => p.id === id);
            if (!await discard()) return false;
            await redraw({ name: preset.id === "custom" ? "" : preset.name, config: { ...preset.config },
              preset: preset.id });
            return true;
          },
          isDefault: profile.id === data.active, saved: async (result) => {
            dirty = false;
            await reload(result?.id || profile.id);
          } });
        if (!active(editor)) return;
        editor.addEventListener("input", () => { dirty = true; });
        editor.addEventListener("change", () => { dirty = true; });
        editor.addEventListener("click", (event) => {
          if (event.target.closest('[role="switch"]')) dirty = true;
        });
      };
      await redraw(selected);
    },
    async modelConfiguration(body, modelOnly, options = {}) {
      const data = await request("advanced");
      if (!active(body)) return;
      const profile = options.connection;
      const values = profile ? profile.config : data.values;
      const profileName = textBox(profile?.name || "", "text", tr("e.g. Work gateway"));
      profileName.setAttribute("aria-label", "Connection name");
      let makeDefault = false, removeKey = false;
      const protocols = { "openai-responses": "OpenAI Responses", "openai-chat": "OpenAI Chat Completions",
        anthropic: "Anthropic Messages", copilot: "GitHub Copilot (official SDK)" };
      const provider = select(data.providers.map((p) => [p, protocols[p] || p]), values.provider || "openai-responses");
      provider.setAttribute("aria-label", "Protocol");
      const authentication = select([["auto", tr("Automatic")], ["api_key", tr("API key")],
        ["chatgpt", tr("ChatGPT sign-in")], ["codex", "Codex OAuth"], ["claude", "Claude OAuth"],
        ["claude-code", "Claude Code OAuth"], ["opencode", "OpenCode Go"],
        ["google", tr("Google Cloud sign-in")],
        ["bearer", tr("API key as a bearer token")],
        ["aws", tr("AWS sign-in")], ["azure", tr("Microsoft Entra sign-in")],
        // only a terminal can set the command, so it is listed where there is one
        ...(values.auth === "command" ? [["command", tr("Key from a command")]] : []),
        ["none", tr("No authentication")]],
      values.auth || "auto");
      authentication.setAttribute("aria-label", "Authentication");
      const fields = {};
      const numbers = new Set(["bash_timeout_s", "retry_budget_s", "request_max_retries", "stream_max_retries",
        "stream_idle_timeout_ms", "context_window", "max_output_tokens"]);
      const defaults = { request_max_retries: 4, stream_max_retries: 5, stream_idle_timeout_ms: 300000 };
      let network = values.unbounded_connection_retries ?? true;
      const entry = (key, title, detail, placeholder = "", word = "") => {
        const node = textBox(values[key] ?? defaults[key] ?? "", numbers.has(key) ? "number" : "text", placeholder);
        node.setAttribute("aria-label", title);
        fields[key] = node;
        return card(title, detail, word ? unit(node, word) : node);
      };
      const ready = profile?.credential?.ready;
      const key = textBox("", "password", profile && !ready ? tr("Paste your API key")
        : tr("Leave empty to keep the saved key"));
      key.autocomplete = "new-password";
      key.setAttribute("aria-label", profile ? "API key" : "Endpoint key");
      const jsonField = (name, title, detail) => {
        const f = field(title, values[name] ? JSON.stringify(values[name], null, 2) : "", "textarea");
        f.input.setAttribute("aria-label", title);
        f.wrap.querySelector("span").append(el("small", "", detail));
        fields[name] = f.input;
        return f.wrap;
      };
      const signInHint = text(tr("Save this connection, then sign in under Models. Use the official endpoint only."));
      const showSignIn = () => { signInHint.hidden = !subscriptions.includes(authentication.value); };
      authentication.addEventListener("change", showSignIn);
      showSignIn();
      const model = entry("model", profile ? tr("Model") : tr("Default model"),
        profile ? tr("Any model ID the service offers; empty uses its default.")
          : tr("Exact model ID. Custom IDs are welcome; empty uses the service default."),
            data.defaults?.models?.[provider.value] || "");
      model.classList.add("model-row");
      fields.model.setAttribute("aria-label", tr("Default model"));
      provider.addEventListener("change", () => {
        fields.model.placeholder = data.defaults?.models?.[provider.value] || "";
      });
      const effort = entry("reasoning_effort", tr("Reasoning effort"),
        tr("A level your model supports, such as low, medium or high."), data.defaults?.reasoning_effort || "high");
      const tierSelect = (value, inherited = false) => {
        const choices = [["", inherited ? tr("Inherit connection")
          : tr("Unspecified (server default)")],
        ["default", tr("Standard (default)")],
        ["priority", tr("Priority (fast mode)")],
        ["auto", tr("Automatic (auto)")], ["flex", "Flex (flex)"],
        ["fast", "Fast (fast)"], ["ultrafast", "Ultrafast (ultrafast)"], ["scale", "Scale (scale)"]];
        // Preserve explicit values from newer APIs or compatible services when editing other settings.
        if (value && !choices.some(([key]) => key === value)) choices.push([value, value]);
        return select(choices, value || "");
      };
      const tier = tierSelect(values.service_tier);
      tier.setAttribute("aria-label", tr("Processing tier"));
      fields.service_tier = tier;
      const tierCard = card(tr("Processing tier"), tr(
        "Unspecified sends no tier. Model and effort stay unchanged. Availability and pricing depend on the service; "
          + "Priority/Fast can cost more. ChatGPT plan support is not confirmed. Applies to new conversations only."),
            tier);
      const tierRows = [tierCard];
      const showTiers = () => {
        for (const row of tierRows) row.hidden = provider.value !== "openai-responses";
      };
      provider.addEventListener("change", showTiers);
      showTiers();
      const connection = [
        card(tr("Protocol"), tr("How Freehand talks to the service"), provider),
        entry("api_base", tr("Endpoint"),
          tr("Empty: the service's own. OpenAI APIs usually include /v1."), "https://…"),
        card(tr("Authentication"), tr("Automatic prefers ChatGPT on OpenAI's own endpoint. "
          + "Use API key for compatible services, or no authentication for a local server."), authentication),
        entry("api_key_env", tr("Key variable"), tr("Environment first, then saved credentials. "
          + "Use a separate variable for a custom service to avoid reusing another service's key."),
        "CUSTOM_API_KEY"),
      ];
      const sourceCard = entry("auth_source", tr("Profile or tenant"), tr("Optional: the AWS profile or the "
        + "Microsoft Entra tenant to sign in with."), "default");
      connection.splice(3, 0, sourceCard);
      let signedBy = authentication.value;
      const showSource = () => {
        // one sign-in's profile is not the next one's
        if (authentication.value !== signedBy) fields.auth_source.value = "";
        signedBy = authentication.value;
        sourceCard.hidden = !externalSignIns.includes(signedBy);
        fields.auth_source.readOnly = signedBy === "command";
      };
      authentication.addEventListener("change", showSource);
      showSource();
      const keyState = { environment: tr("From the environment variable"),
        "client-key": "~/.config/cliproxyapi/client-key",
        saved: tr("Saved on this computer. Paste a new one to replace it.") };
      const keyCard = profile
        ? card(tr("API key"), keyState[profile.credential?.source]
          || tr("Needed before this connection can be used."), key)
        : card(tr("Endpoint key"), tr("Optional replacement. Stored in auth.json, not config.json. "
          + "A key from the environment takes priority."), key);
      if (profile && !ready && profile.id) keyCard.classList.add("needs");
      if (!profile) connection.push(keyCard);
      if (profile?.credential?.saved) connection.push(card(tr("Remove saved key"), tr(
        "Applied when saving. Shared key variables affect other connections too; "
          + "environment variables stay unchanged."),
      toggle(false, (on) => { removeKey = on; forgetChoices(); }, tr("Remove saved key"))));
      const budgets = [
        entry("context_window", tr("Context window"), tr("Tokens available for context. Your entry overrides the "
          + "connection's catalog defaults."), "", "tokens"),
        entry("max_output_tokens", tr("Output token limit"), tr("Maximum tokens per reply. ChatGPT and Codex ignore "
          + "this setting."), "", "tokens"),
      ];
      const limitNote = text("", "model-limit-note");
      limitNote.setAttribute("role", "status");
      const automaticLimits = new Map(), manualLimits = new Set(), scopedLimits = new Set();
      const removedModelLimits = new Set();
      const metadata = new Map();
      let limitsRevision = 0, limitsTimer;
      for (const name of ["context_window", "max_output_tokens"]) {
        if (fields[name].value) manualLimits.add(name);
        fields[name].addEventListener("input", () => {
          manualLimits.add(name);
          automaticLimits.delete(name);
          fields[name].removeAttribute("data-catalog");
          const row = modelRows.find((row) => row.box.isConnected && row.id.value.trim() === fields.model.value.trim());
          if (scopedLimits.has(name) && row) row.inputs[name].value = fields[name].value;
        });
      }
      const refreshLimits = async () => {
        clearTimeout(limitsTimer);
        const revision = ++limitsRevision, id = fields.model.value.trim();
        let info = metadata.get(id), failed = false;
        if (id && !info) {
          try {
            info = (await request("model-metadata", { model: id }, null)).metadata || {};
            metadata.set(id, info);
          } catch { failed = true; }
        }
        if (!active(body) || revision !== limitsRevision || fields.model.value.trim() !== id) return;
        const saved = modelRows.find((row) => row.box.isConnected && row.id.value.trim() === id)?.inputs || {};
        let found = false, filled = false;
        for (const name of ["context_window", "max_output_tokens"]) {
          // An empty explicit model override inherits the connection; do not silently pin a catalog value.
          const suggested = saved[name] ? saved[name].value : (!removedModelLimits.has(id) && info?.[name]);
          found ||= Boolean(suggested);
          // Even an intentionally cleared field must survive a late lookup or a subsequent model pick.
          if (manualLimits.has(name)) continue;
          const value = suggested ? String(suggested) : "";
          fields[name].value = value;
          automaticLimits.set(name, value);
          if (saved[name]) scopedLimits.add(name);
          if (value) {
            fields[name].dataset.catalog = "true";
            scopedLimits.add(name);
            filled = true;
          } else fields[name].removeAttribute("data-catalog");
        }
        limitNote.textContent = filled ? tr(
          "Model limits filled in · Saved for this model only. Your entries are kept; service limits may differ.")
          : Object.keys(saved).length && !manualLimits.size ? tr(
            "This model inherits connection defaults. Empty output uses the runtime default.")
          : found ? tr("Your manual limits are kept. You can also set limits for individual models below.")
          : failed ? tr("Could not read the local catalog. You can still enter limits manually.")
          : id ? tr("No limits in the local catalog. Enter your service's limits, or leave empty for defaults.")
          : tr("Choose or type a model ID to fill limits from the local catalog. No network lookup is needed.");
      };
      fields.model.addEventListener("input", () => {
        ++limitsRevision;
        clearTimeout(limitsTimer);
        limitsTimer = setTimeout(refreshLimits, 150);
      });
      fields.model.addEventListener("change", () => { void refreshLimits(); });
      const requestFields = [
        jsonField("gateway", tr("Gateway (JSON)"), tr(
          "Uses api_base, api_key_env, accounts and optional anthropic_api_base. Overrides the endpoint; "
            + "routes by model name.")),
        jsonField("request_extra", tr("Extra request parameters (JSON)"), tr(
          "Chat Completions only. For example: {\"temperature\": 0.7}. Not applied to Responses or Anthropic.")),
      ];
      const modelOptions = el("div", "model-overrides");
      modelOptions.append(el("h4", "", tr("Per-model overrides")), text(tr(
        "Settings for one model ID of this connection. Empty fields use the connection's own.")));
      const modelRows = [];
      const addModel = (id = "", values = {}) => {
        const box = el("div", "connection-model-row");
        const idField = field(tr("Model ID"), id);
        idField.input.setAttribute("aria-label", "Override model ID");
        const inputs = {};
        for (const [key, title] of [["reasoning_effort", tr("Reasoning effort")],
          ["context_window", tr("Context window")],
          ["max_output_tokens", tr("Output token limit")]]) {
          const f = field(title, values[key] ?? "", key === "reasoning_effort" ? "text" : "number");
          f.input.setAttribute("aria-label", `Override ${key}`);
          inputs[key] = f.input;
          f.input.addEventListener("input", () => {
            if (idField.input.value.trim() !== fields.model.value.trim() || !scopedLimits.has(key)) return;
            fields[key].value = f.input.value;
            manualLimits.delete(key);
            automaticLimits.set(key, f.input.value);
          });
          box.append(f.wrap);
        }
        const modelTier = tierSelect(values.service_tier, true);
        modelTier.setAttribute("aria-label", "Override service_tier");
        inputs.service_tier = modelTier;
        const tierRow = field(tr("Processing tier"), "");
        tierRow.input.replaceWith(modelTier);
        tierRows.push(tierRow.wrap);
        box.append(tierRow.wrap);
        showTiers();
        // Request bodies remain opt-in raw JSON; they are never implied to work for every protocol.
        const extra = field(tr("Extra parameters (Chat only, JSON)"),
          values.request_extra ? JSON.stringify(values.request_extra, null, 2) : "", "textarea");
        extra.input.setAttribute("aria-label", "Override request_extra");
        inputs.request_extra = extra.input;
        box.prepend(idField.wrap);
        box.append(extra.wrap, button(tr("Remove model override"), () => {
          removedModelLimits.add(idField.input.value.trim());
          box.remove();
          void refreshLimits();
          box.dispatchEvent(new Event("input", { bubbles: true }));
          modelOptions.dispatchEvent(new Event("input", { bubbles: true }));
        }));
        modelRows.push({ box, id: idField.input, inputs });
        modelOptions.insertBefore(box, addOverride);
      };
      const addOverride = el("div", "override-add");
      addOverride.append(button(tr("Add model override"), () => {
        addModel(); modelOptions.dispatchEvent(new Event("input", { bubbles: true }));
      }));
      modelOptions.append(addOverride);
      for (const [id, config] of Object.entries(values.model_options || {})) addModel(id, config);
      const connectionState = () => JSON.stringify([provider.value, authentication.value, fields.api_base.value,
        fields.auth_source.value, fields.api_key_env.value, fields.gateway.value, key.value, removeKey]);
      let savedConnection = connectionState(), saving = false;
      const choices = select([["", tr("Choose a model…")]], "", (picked) => {
        if (picked) {
          fields.model.value = picked;
          fields.model.dispatchEvent(new Event("input", { bubbles: true }));
          void refreshLimits();
        }
      });
      choices.setAttribute("aria-label", "Available models");
      const available = card(tr("Available models"),
        tr("From this saved connection. You can also type a custom ID below."),
        choices);
      const checkCard = profile?.id ? connectionCheckCard(profile.id, view.session,
        () => !saving && connectionState() === savedConnection) : null;
      const forgetChoices = () => { available.remove(); checkCard?.updateCheck(); };
      for (const node of [provider, authentication, fields.api_base, fields.auth_source, fields.api_key_env,
        fields.gateway, key]) {
        node.addEventListener("input", forgetChoices);
        node.addEventListener("change", forgetChoices);
      }
      const browse = button(tr("Load models"), async () => {
        if (connectionState() !== savedConnection) {
          toast(tr("Save connection changes before loading models."));
          return;
        }
        const connection = savedConnection;
        if (profile && !profile.id) {
          toast(tr("Save this connection before loading models."));
          return;
        }
        const got = profile ? await checkConnection(profile.id, view.session) : await api(withCwd("/api/models"));
        if (!active(body) || saving || connectionState() !== connection) return;
        if (got.error) throw got.error;
        for (const [id, info] of Object.entries(got.metadata || {})) metadata.set(id, info);
        choices.replaceChildren();
        for (const [id, label] of [["", tr("Choose a model…")],
          ...got.models.map((id) => [id, id])]) {
          const option = el("option", "", label); option.value = id; choices.append(option);
        }
        if (got.models.length) model.before(available);
        else {
          available.remove();
          toast(tr("No models listed. You can still enter a custom ID."));
        }
      });
      // a link under the field it fills, so the box lines up with every other box
      browse.className = "link-btn load-models";
      model.querySelector(".what").append(browse);
      const save = button(profile ? tr("Save") : tr("Save defaults"), async () => {
        const selectedModel = fields.model.value.trim();
        await refreshLimits();
        if (fields.model.value.trim() !== selectedModel) throw new Error(tr(
          "The selected model changed. Review its limits and save again."));
        const next = { provider: provider.value, auth: authentication.value };
        // Preserve advanced image budgets that have no dedicated form field.
        if (values.image_max_bytes) next.image_max_bytes = values.image_max_bytes;
        if (!modelOnly) next.unbounded_connection_retries = network;
        const overrides = Object.create(null);
        for (const entry of modelRows.filter((r) => r.box.isConnected)) {
          const id = entry.id.value.trim();
          if (!id || Object.hasOwn(overrides, id)) throw new Error(tr(
            "Each override needs a unique model ID."));
          overrides[id] = {};
          const bytes = values.model_options?.[id]?.image_max_bytes;
          if (bytes) overrides[id].image_max_bytes = bytes;
          for (const [key, input] of Object.entries(entry.inputs)) {
            const value = input.value.trim();
            if (!value || (key === "service_tier" && provider.value !== "openai-responses")) continue;
            if (key === "request_extra") {
              try { overrides[id][key] = JSON.parse(value); }
              catch { throw new Error(tr("Extra parameters must be valid JSON.")); }
            } else overrides[id][key] = ["reasoning_effort", "service_tier"].includes(key) ? value : Number(value);
          }
        }
        for (const [name, node] of Object.entries(fields)) {
          const typed = name === "service_tier" && provider.value !== "openai-responses" ? "" : node.value.trim();
          const automatic = automaticLimits.has(name) && typed === automaticLimits.get(name);
          if (automatic || scopedLimits.has(name) && selectedModel) {
            // Edits to a suggested limit must change that model's value, not a lower-priority connection default.
            if (selectedModel && typed) {
              overrides[selectedModel] ||= {};
              if (automatic) overrides[selectedModel][name] ??= Number(typed);
              else overrides[selectedModel][name] = Number(typed);
            } else if (selectedModel && overrides[selectedModel] && !automatic) {
              delete overrides[selectedModel][name];
              if (!Object.keys(overrides[selectedModel]).length) delete overrides[selectedModel];
            }
            next[name] = null;
          } else if (["gateway", "request_extra", "shell_environment_policy"].includes(name) && typed) {
            try {
              next[name] = JSON.parse(typed);
              if (!next[name] || Array.isArray(next[name]) || typeof next[name] !== "object") throw new Error();
            } catch { throw new Error(tr("$1 must be a JSON object.", name)); }
          } else next[name] = !typed ? null : numbers.has(name) ? Number(typed) : typed;
        }
        next.model_options = Object.keys(overrides).length ? overrides : null;
        const name = next.gateway?.api_key_env || next.api_key_env
          || (next.provider === "anthropic" ? "ANTHROPIC_API_KEY" : "OPENAI_API_KEY");
        if (key.value && !/^[A-Z_][A-Z0-9_]{0,100}$/.test(name)) {
          throw new Error(tr("Use an uppercase key variable, such as CUSTOM_API_KEY."));
        }
        if ([...oauthServices, ...externalSignIns].includes(next.auth) && (key.value || removeKey)) {
          throw new Error(tr("Clear the API key change before switching to a sign-in."));
        }
        if (authentication.value === "chatgpt" && (next.provider !== "openai-responses" || next.gateway
            || next.api_base && next.api_base.replace(/\/+$/, "") !== "https://api.openai.com/v1")) {
          throw new Error(tr("ChatGPT sign-in is only for the official OpenAI Responses endpoint."));
        }
        // Lock the submitted draft so a late refresh cannot discard edits made during the save.
        // the whole page, Models' way back included, not only the form
        let lock = body.closest(".connections-panel") || body;
        lock = lock.parentElement?.closest("[data-section]") || lock;
        const controls = [...lock.querySelectorAll("input, select, textarea, button")]
          .map((node) => [node, node.disabled]);
        for (const [node] of controls) node.disabled = true;
        saving = true;
        try {
          let result;
          if (profile) {
            result = await post("connection", { id: profile.id || null, name: profileName.value,
              config: next, key: key.value || null, remove_key: removeKey, default: makeDefault });
            key.value = "";
          } else await post("advanced", { values: next });
          if (!profile && key.value) {
            try { await post("endpoint-key", { name, key: key.value }); }
            catch (error) { throw new Error(tr("Defaults saved, but the key was not saved: ") + error.message); }
            key.value = "";
          }
          savedConnection = connectionState();
          await loadOverview();
          if (!view.session) { view.models = null; drawModel(); log.replaceChildren(welcome()); }
          if (options.saved) await options.saved(result);
          toast(profile && !options.isDefault && !makeDefault ? tr("Connection saved")
            : tr("Defaults saved for new conversations"));
        } finally {
          saving = false;
          for (const [node, disabled] of controls) node.disabled = disabled;
        }
      }, "ink");
      const identity = [];
      if (options.presets) {
        const presets = select(options.presets.map((p) => [p.id, p.name]), profile.preset || "custom");
        presets.setAttribute("aria-label", "Service preset");
        presets.addEventListener("change", guard(async () => {
          if (!await options.pickPreset(presets.value)) presets.value = profile.preset || "custom";
        }));
        identity.push(card(tr("Service"), tr("A known service, or any compatible endpoint."), presets));
      }
      if (profile) identity.push(card(tr("Name"), "", profileName));
      const forNew = profile && !profile.id ? [card(tr("Use for new conversations"), "",
        toggle(false, (on) => { makeDefault = on; }, tr("Use for new conversations")))] : [];
      const showKey = () => {
        keyCard.hidden = provider.value === "copilot"
          || [...oauthServices, ...externalSignIns].includes(authentication.value)
          || (Boolean(profile) && ["chatgpt", "none"].includes(authentication.value));
      };
      authentication.addEventListener("change", showKey);
      showKey();
      if (modelOnly) {
        body.replaceChildren(...identity, ...(checkCard ? [checkCard] : []), model, ...budgets, limitNote,
          effort, tierCard, keyCard, ...forNew, signInHint,
          disclosure(tr("Endpoint and authentication"), ...connection, ...requestFields),
          disclosure(tr("Per-model overrides"), modelOptions),
          actions("", ...(options.footer || []), save));
      }
      if (profile && !profile.id && profile.preset === "custom") body.querySelector("details").open = true;
      void refreshLimits();
    },
    async skills(body) {
      const data = await request("skills");
      if (!active(body)) return;
      // a skill's own words for what it is for, from the description line of its front matter
      const about = (words) => ((words || "").match(/^description:\s*["']?(.+?)["']?\s*$/m) || [])[1] || "";
      const name = textBox("", "text", "release-notes"), content = field("SKILL.md", "", "textarea");
      name.setAttribute("aria-label", tr("Skill name"));
      content.input.rows = 14;
      content.input.placeholder = "---\nname: release-notes\ndescription: Write release notes from the git log\n---\n";
      let editing = false;
      const sheet = el("div", "settings-block skill-editor");
      sheet.hidden = true;
      const edit = (skill) => {
        name.value = skill ? skill.name : ""; content.input.value = skill ? skill.text : ""; editing = Boolean(skill);
        sheet.hidden = false;
        (skill ? content.input : name).focus();
      };
      const upload = el("input"); upload.type = "file"; upload.accept = ".md,text/markdown"; upload.hidden = true;
      upload.setAttribute("aria-label", "Import SKILL.md");
      upload.addEventListener("change", guard(async () => {
        const file = upload.files[0]; if (!file) return;
        if (file.size > 1e6) throw new Error("Skill files are limited to 1 MB.");
        edit(null);
        content.input.value = await file.text();
        name.value = (about(content.input.value) && (content.input.value.match(/^name:\s*(.+)$/m) || [])[1]?.trim())
          || file.name.replace(/\.md$/i, "").replace(/^SKILL$/i, "");
        upload.value = "";
      }));
      const rows = data.items.map((skill) => card(skill.name, about(skill.text) || short(skill.path),
        button(tr("Edit"), () => edit(skill)),
        button(tr("Remove…"), async () => {
          if (await danger("Remove skill?", skill.name, "Remove")) {
            await post("skill", { name: skill.name, remove: true, confirm: true }); await open("skills");
          }
        }, "danger")));
      const nameRow = card(tr("Name"), tr("Letters, digits and dashes"), name);
      sheet.append(el("h3", "", tr("Write a skill")), nameRow, content.wrap,
        actions(tr("Review a skill before you save it: conversations follow it."),
          button(tr("Cancel"), () => { sheet.hidden = true; }, "quiet-btn"),
          button(tr("Save skill"), async () => {
            const exists = data.items.some((s) => s.name === name.value.trim());
            if (exists && !editing && !await danger("Replace skill?", "New conversations can discover these "
              + "instructions.", "Replace")) return;
            await post("skill", { name: name.value.trim(), text: content.input.value, replace: editing || exists });
            await open("skills"); toast("Skill saved");
          }, "ink")));
      body.replaceChildren(heading(tr("Your skills"),
        button(tr("Import…"), () => upload.click()), button(tr("New skill"), () => edit(null))),
      ...rows, ...(rows.length ? [] : [el("div", "card empty",
        tr("No skills yet. Write one, or import a SKILL.md."))]), upload, sheet);
    },
    async appearance(body) {
      body.replaceChildren();
      // the theme is kept by the server (every page and window shares it); the rest below is this browser's
      const themeNow = ["light", "dark"].includes(document.documentElement.dataset.theme)
        ? document.documentElement.dataset.theme : "system";
      const change = (key, v) => { prefs[key] = v; keep("freehand.appearance", prefs); applyAppearance(); };
      const font = select([["system", "System"], ["serif", "Serif"],
        ["mono", "Monospace"]], prefs.font, (v) => change("font", v));
      // a size to pick from a list, as in the system's own settings, not a number to type and check
      const px = Math.min(22, Math.max(12, Number(prefs.size) || 14));
      const sizes = [...new Set([12, 13, 14, 15, 16, 17, 18, 20, 22, px])].sort((a, b) => a - b);
      const fontSize = select(sizes.map((n) => [String(n), `${n} px`]), String(px), (v) => change("size", Number(v)));
      const language = select(languages, prefs.language, (v) => change("language", v));
      font.setAttribute("aria-label", "Font"); fontSize.setAttribute("aria-label", "Font size");
      language.setAttribute("aria-label", "Language");
      body.append(el("h3", "", "Theme and spacing"),    // the page itself is "Appearance"
        card("Theme", "System follows your computer's light or dark setting", seg([["system", "System", "monitor"],
          ["light", "Light", "sun"], ["dark", "Dark", "moon"]], themeNow, async (choice) => {
          applyTheme(choice);                           // at once, before the server has it
          try { await api("/api/settings", { key: "web_theme", value: choice, ...locationBody() }); }
          catch (err) { toast(err.message); }
          if (active(body)) open("appearance");
        })),
        card("Density", "Room between lines of lists and messages",
          seg([["comfortable", "Comfortable"], ["compact", "Compact"]], prefs.density,
            (v) => { change("density", v); open("appearance"); })),
        el("h3", "", "Text"),
        card("Font", "Of conversations and the message box", font),
        card("Font size", "", fontSize),
        el("h3", "", "Language"),
        card("Language", "Of Freehand's own words; the model answers in yours",
          language));
    },
    async shortcuts(body) {
      body.replaceChildren();
      const bindings = recall("freehand.keybindings", {});
      let cancelCapture = null;
      const hostDialog = body.closest("dialog");
      const stopCapture = () => { if (cancelCapture) { cancelCapture(); cancelCapture = null; } };
      if (hostDialog) hostDialog.addEventListener("close", stopCapture, { once: true });
      for (const [id, fallback] of Object.entries(defaultKeys)) {
        const title = { new: tr("New conversation"), switcher: tr("Go anywhere"),
          settings: tr("Settings"), sidebar: tr("Show or hide the sidebar"),
          terminal: tr("Terminal"), panel: tr("Side panel"), files: tr("Files"),
          git: "Git", tasks: tr("Activity"), health: tr("About") }[id] || label(id);
        const bind = button(pretty(bindings[id] || fallback), () => {
          stopCapture();
          bind.textContent = tr("Press keys…");
          bind.classList.add("recording");
          recordingKey = true;
          const finishCapture = () => {
            document.removeEventListener("keydown", capture, true);
            recordingKey = false;
            bind.classList.remove("recording");
            cancelCapture = null;
          };
          const capture = (e) => {
            e.preventDefault(); e.stopImmediatePropagation();
            if (["Meta", "Control", "Alt", "Shift"].includes(e.key)) return;
            finishCapture();
            if (!active(body)) return;
            if (e.key === "Escape") { bind.textContent = pretty(bindings[id] || fallback); return; }
            const combo = chord(e);
            if (!(e.altKey || e.ctrlKey || e.metaKey) || e.key.length !== 1
              || ["Mod+Q", "Mod+W", "Mod+R", "Mod+L", "Mod+T", "Mod+C", "Mod+V", "Mod+X", "Mod+Z", "Mod+A"]
                .includes(combo)
              || Object.entries({ ...defaultKeys, ...bindings }).some(([k, v]) => k !== id && v === combo)) {
              toast("Choose a unique modified shortcut. Editing and system shortcuts are reserved.");
              bind.textContent = pretty(bindings[id] || fallback); return;
            }
            bindings[id] = combo; keep("freehand.keybindings", bindings); bind.textContent = pretty(combo); syncKeys();
          };
          cancelCapture = () => { finishCapture(); bind.textContent = pretty(bindings[id] || fallback); };
          document.addEventListener("keydown", capture, true);
        }, "keys-button");
        bind.dataset.combo = bindings[id] || fallback;
        bind.title = tr("Choose, then press the new keys. Esc keeps this one.");
        body.append(card(title, "", bind));
      }
      body.append(actions("", button(tr("Restore defaults"), () => { keep("freehand.keybindings", {});
        syncKeys(); open("shortcuts"); }, "quiet-btn")));
    },
    async health(body) {
      const data = await request("health");
      if (!active(body)) return;
      const draftError = window.freehandStorage?.error;
      const help = [];
      help.push(card(tr("Diagnostics"), tr("The service's state for a bug report, without your files or "
        + "keys"), button(tr("Copy diagnostics"),
        () => copy(JSON.stringify({ ...data, home: "[local user directory]", origin: location.origin,
          draft_error: window.freehandStorage?.error || null }, null, 2)))));
      help.push(card(tr("The message box"), tr("What you are writing is saved as you type"),
        button(tr("Flush drafts"), async () => {
        keepDraft(); saveDrafts(); await window.freehandStorage.flush(); toast(tr("Drafts saved"));
      }), button(tr("Export current draft"), () => {
        const blob = new Blob([JSON.stringify({ text: input.value, files: view.files, images: view.images },
          null, 2)], { type: "application/json" });
        const link = el("a"); link.href = URL.createObjectURL(blob); link.download = "freehand-draft.json";
        link.click(); setTimeout(() => URL.revokeObjectURL(link.href), 5000);
      })));
      if (desktop?.restartService) help.push(card(tr("Restart the service"), tr("Running turns stop a "
        + "restart. Terminals close; conversations and drafts are kept."), button(tr("Restart service…"), async () => {
        if (await danger("Restart local service?", "Running agent tasks block restart. Local terminals will be "
          + "closed. Conversations and saved drafts are kept.", "Restart")) {
          keepDraft(); saveDrafts(); await window.freehandStorage.flush(); await desktop.restartService();
        }
      })));
      if (desktop?.automaticUpdates) {
        const enabled = await desktop.automaticUpdates();
        if (!active(body)) return;
        const title = tr("Automatic updates");
        const control = toggle(enabled, async (next) => {
          control.disabled = true;
          try { await desktop.automaticUpdates(next); }
          catch {
            control.setAttribute("aria-checked", String(!next));
            toast(tr("Could not save update preference"));
          } finally { control.disabled = false; }
        }, title);
        const detail = desktop.platform === "darwin"
          ? tr("Download in the background. Install manually from Finder.")
          : tr("Download in the background and install on quit when idle.");
        help.push(card(title, detail, control));
      }
      if (desktop?.checkUpdates) help.push(card(tr("Updates"), "", button(tr("Check for updates"),
        async () => { const result = await desktop.checkUpdates(); toast(result.message); })));
      if (desktop?.platform === "win32" && desktop.quitFreehand) {
        const quit = button(tr("Quit Freehand completely"), () => desktop.quitFreehand());
        quit.title = "Ctrl+Q";
        help.push(card(tr("Application"), tr("Closing the window hides Freehand in the tray. "
          + "Quitting also stops the local service."), quit));
      }
      const config = card(tr("Configuration"), data.config_ok ? "" : data.config_error,
        value(data.config_ok ? tr("Valid") : tr("Invalid")));
      if (!data.config_ok) config.append(button(tr("Back up and reset…"), async () => {
        if (await danger("Reset invalid configuration?", "The original file is backed up, never discarded.",
          "Back up & reset")) {
          const done = await post("repair-config", { confirm: true }); toast(`Backup: ${done.backup}`); open("health");
        }
      }, "danger"));
      const started = new Date(data.started * 1000).toLocaleString(freehandI18n.dateLocale());
      body.replaceChildren(el("h3", "", tr("Local service")),
        card(tr("Status"), tr("Started $1", started),
          value(data.busy ? tr("Working") : tr("Healthy · idle"))),
        card(tr("Process"), "", value(`PID ${data.pid}`)),
        card("Git", "", value(data.git ? tr("Available") : tr("Not found"))),
        card(tr("Storage"), tr(data.terminals === 1 ? "$1 of interface data · $2 terminal"
          : "$1 of interface data · $2 terminals",
          size(data.ui_bytes), data.terminals), value(tr("$1 free",
            size(data.disk_free)))),
        config,
        ...(draftError ? [text(draftError, "lede warn")] : []),
        el("h3", "", tr("Help")), ...help);
    },
  };

  function chord(e) {
    const key = /^Key[A-Z]$/.test(e.code || "") ? e.code.slice(3)
      : /^Digit[0-9]$/.test(e.code || "") ? e.code.slice(5) : e.key.toUpperCase();
    return [(e.ctrlKey || e.metaKey) ? "Mod" : "", e.altKey ? "Alt" : "", e.shiftKey ? "Shift" : "", key]
      .filter(Boolean).join("+");
  }
  document.addEventListener("keydown", (event) => {
    if (recordingKey || event.isComposing || dialog.open) return;
    const bindings = cachedBindings;
    const combo = chord(event), found = Object.entries(bindings).find(([, key]) => key === combo);
    // in the terminal every key is the shell's, but the ones that hide it or the panel
    if (event.target.closest?.(".termdock") && !(found && ["terminal", "panel"].includes(found[0]))) return;
    if (found) {
      event.preventDefault(); event.stopImmediatePropagation();
      const actions = { new: clearSession, switcher: commandPalette, settings: openSettings, sidebar: toggleSide,
        terminal: () => window.freehandPanels?.terminal.toggle(), panel: () => window.freehandPanels?.togglePanel() };
      if (actions[found[0]]) actions[found[0]](); else open(found[0]);
    } else if (Object.values(defaultKeys).includes(combo)) {
      event.preventDefault(); event.stopImmediatePropagation();
    }
  }, true);
  function applyAppearance() {
    document.documentElement.dataset.density = prefs.density;
    document.documentElement.dataset.font = prefs.font;
    document.documentElement.style.setProperty("--user-font-size", `${prefs.size || 14}px`);
    return window.freehandLanguage(prefs.language);
  }
  const inbox = $("inbox");
  inbox.prepend(activityGlyph());
  inbox.addEventListener("click", () => open("tasks"));
  const storageStatus = el("button", "draft-storage-status");
  storageStatus.textContent = window.freehandStorage?.error || "";
  storageStatus.hidden = !storageStatus.textContent;
  storageStatus.setAttribute("role", "status");
  storageStatus.addEventListener("click", async () => {
    if (await window.freehandStorage.flush()) return;
    open("health");
  });
  $("dock").prepend(storageStatus);
  addEventListener("freehand-storage", (event) => {
    storageStatus.textContent = event.detail; storageStatus.hidden = !event.detail;
  });
  // Settings opening anew: Models starts from its overview, or from adding *adding* when a page asked for that
  const resetModels = (adding = null) => {
    for (const key of Object.keys(modelsView)) delete modelsView[key];
    if (adding === "advanced") modelsView.advanced = "active";     // the default connection's full editor
    else if (adding) modelsView.adding = adding;
  };
  window.freehandWorkbench = { open, render, feedback, editor, resetModels, selected: () => selected,
    actions: () => sections.map((s) => ({
      label: label(s[0]), detail: settingsTab[s[0]] ? tr("Settings") : tr("Side panel"),
      run: () => open(s[0]),
    })) };
  const ready = applyAppearance();
  addEventListener("freehand-language", () => {
    // Refresh read-only views that format dates and costs. Don't restart settings editors or a sign-in.
    const readOnly = ["health", "usage", "limits", "workspaces", "trash", "shortcuts"];
    if (settingsHost && active(settingsHost) && readOnly.includes(settingsKey)) {
      void render(settingsKey, settingsHost, settingsHost.firstElementChild?.languageOptions?.());
    }
    updateConnectionChecks();
    if (view.drawer === "workbench" && selected === "tasks") void open(selected);
  });
  syncKeys();
})();
