// Project tools stay together so the conversation has room even when a side panel is open.
// These are the person's actions: none runs a model or adds a tool to its context.
(() => {
  const T = window.FreehandTerminal;
  const { tr } = window.freehandI18n;
  let summary = null, summaryFor = "", summaryReq = 0, scripts = [], scriptsFor = "";
  let scriptsRevision = 0;

  // ---- where the controls act: the open conversation, else the project chosen on the new-session page ----------
  const place = () => (view.session ? { session: view.session }
    : view.cwd ? { folder: view.cwd } : null);
  const placeKey = () => (view.session ? `s:${view.session}` : view.cwd ? `f:${view.cwd}` : "");
  const get = (name, data = {}) => {
    const where = place();
    if (!where) return Promise.reject(new Error(tr("Choose a project first.")));
    return api(`/api/workbench/${name}?${new URLSearchParams({ ...where, ...data })}`);
  };
  const post = (name, data = {}) => api(`/api/workbench/${name}`, { ...place(), ...data });
  const button = (cls, title, ...children) => {
    const b = el("button", cls);
    b.type = "button";
    if (title) { b.title = title; b.setAttribute("aria-label", title); }
    b.append(...children);
    return b;
  };
  const openUrl = (url) => { if (url) window.open(url, "_blank", "noopener"); };

  // ---- header ---------------------------------------------------------------------------------------------------
  const workspaceButton = button("icon workspace-menu", "Workspace overview", icon("overview"));
  workspaceButton.setAttribute("aria-haspopup", "menu");
  workspaceButton.dataset.menu = "workspace";
  const panelToggle = button("icon panel-toggle", "", icon("panel"));
  $("more").after(workspaceButton, panelToggle);

  function drawHeader() {
    const hasPlace = Boolean(place());
    workspaceButton.disabled = !hasPlace;
    const panelOpen = !$("drawer").hidden;
    panelToggle.disabled = false;
    panelToggle.title = `${panelOpen ? tr("Hide the side panel")
      : tr("Show the side panel: changes, files, Git, preview")} (${MOD}${ALT}B)`;
    panelToggle.setAttribute("aria-label", panelToggle.title);
    panelToggle.setAttribute("aria-pressed", String(panelOpen));
    const terminalLabel = document.querySelector(".workspace-overview .overview-terminal .menu-label");
    if (terminalLabel) terminalLabel.textContent = tr(dock.hidden ? "Terminal" : "Hide terminal");
  }
  const overviewRow = (label, action, glyph, hint = "", cls = "") => {
    const row = el("span", "overview-row");
    row.append(typeof glyph === "string" ? icon(glyph) : glyph, el("span", "menu-label", label),
      el("span", "overview-hint", hint));
    return [row, action, cls];
  };
  function drawChangeCount() {
    const row = document.querySelector(".workspace-overview .overview-changes");
    if (!row) return;
    const count = view.changes?.files.length || 0;
    row.querySelector(".overview-hint").textContent = count
      ? tr(count === 1 ? "$1 file" : "$1 files", count) : "";
    const label = view.changes?.label;
    row.title = label ? tr("What the files changed since “$1”",
      label.length > 60 ? label.slice(0, 59) + "…" : label)
      : tr("What the files changed since your last message");
  }
  addEventListener("freehand-changes", drawChangeCount);
  // The editor chosen in Settings, by name and, for VS Code, by its own blue mark.
  const EDITORS = { code: "VS Code", cursor: "Cursor", windsurf: "Windsurf", zed: "Zed" };
  function editorLabel() {
    const name = EDITORS[recall("freehand.editor", "code")];
    return name ? tr("Open in $1", name) : tr("Open in editor");
  }
  function editorRow() {
    const id = recall("freehand.editor", "code");
    let glyph = "code";
    if (id === "code" && typeof FILE_ICONS !== "undefined") {
      const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      svg.setAttribute("class", "i file-type fi-vscode");
      svg.setAttribute("viewBox", "0 0 16 16");
      svg.setAttribute("aria-hidden", "true");
      svg.innerHTML = FILE_ICONS.symbols.vscode;
      glyph = svg;
    }
    return overviewRow(editorLabel(),
      () => guard(() => window.freehandWorkbench.editor("."))(), glyph, "", "overview-editor");
  }
  // Everything is in this one list, short as it is; the web preview is a tab of the side panel.
  workspaceButton.addEventListener("click", () => {
    const project = view.session ? view.state?.project : view.cwd;
    const quick = summary?.quick;
    popMenu(workspaceButton, [
      overviewRow("Files", () => openPanel("files"), "file"),
      ...(view.session ? [overviewRow("Changes", () => openPanel("changes"), "pencil", "",
        "overview-changes")] : []),
      overviewRow(tr(dock.hidden ? "Terminal" : "Hide terminal"),
        () => terminal.toggle(), "terminal", `${MOD}J`, "overview-terminal"),
      ...(view.session ? ["-", editorRow()] : []),
      ...(summary?.repo && view.session ? ["-",
        ...(quick?.action ? [overviewRow(tr(quick.label),
          () => guard(runGit)(quick.action), "git", "", "git-action")]
          : quick?.hint ? [overviewRow(tr(quick.label), () => toast(tr(quick.hint)), "git", "", "git-reason")] : []),
        overviewRow("Git actions…", showGitMenu, "more")] : []),
      ...(project ? ["-", overviewRow("Project scripts…", showScriptsMenu, "terminal")] : []),
    ], "workspace-overview");
    drawChangeCount();
    const quickButton = document.querySelector(".workspace-overview .git-action");
    if (quickButton) quickButton.title = describe(quick.action);
    // Nothing to do here now: the row says why, on hover and when it is chosen.
    const reason = document.querySelector(".workspace-overview .git-reason");
    if (reason) reason.title = tr(quick.hint);
  });
  function showScriptsMenu() {
    popMenu(workspaceButton, [
      ...scripts.map((s) => [s.name, () => guard(runScript)(s)]),
      ...(scripts.length ? ["-"] : []),
      [tr(scripts.length ? "Edit scripts…" : "Add script…"),
        () => guard(editScripts)()],
    ], "workspace-scripts");
  }
  const ALT = /Mac/.test(navigator.platform) ? "⌥" : "Alt+";
  function describe(action) {
    const s = summary || {};
    const to = s.push_to || s.upstream || (s.remote ? `${s.remote}/${s.branch}` : "");
    return {
      commit: tr(s.changes === 1 ? "Commit $1 changed file on $2"
          : "Commit all $1 changed files on $2", s.changes, s.branch),
      "commit-push": tr("Commit all changes and push to $1", to),
      "commit-push-pr": tr("Commit, push to $1 and open a pull request into $2", to,
        s.default),
      push: tr(s.ahead === 1 ? "Push $1 commit to $2"
          : "Push $1 commits to $2", s.ahead, to),
      "push-pr": tr("Push and open a pull request into $1", s.default),
      pr: tr("Open a pull request into $1", s.default),
      pull: tr(s.behind === 1 ? "Pull $1 commit from $2"
          : "Pull $1 commits from $2", s.behind, s.upstream),
      "view-pr": s.pr?.url || "",
    }[action] || "";
  }

  let lastRefreshAt = 0;
  async function refresh({ pr = true } = {}) {
    const key = placeKey();
    const id = ++summaryReq, revision = scriptsRevision;
    lastRefreshAt = Date.now();
    if (!key) { summary = null; scripts = []; drawAll(); return; }
    try {
      const [s, sc] = await Promise.all([get("git-summary", pr ? {} : { pr: "0" }),
        scriptsFor === key ? Promise.resolve({ items: scripts }) : get("scripts")]);
      if (id !== summaryReq) return;
      summary = s; summaryFor = key;
      // A background refresh must not replace scripts just saved through the workspace menu.
      if (revision === scriptsRevision) { scripts = sc.items || []; scriptsFor = key; }
    } catch {
      if (id !== summaryReq) return;
      summary = null;
    }
    drawAll();
  }
  let refreshTimer = 0;
  const soon = (delay = 250) => { clearTimeout(refreshTimer); refreshTimer = setTimeout(() => refresh(), delay); };
  function drawAll() { drawHeader(); drawBranch(); }

  // ---- the Git action ----------------------------------------------------------------------------------------------
  async function commitMessage() {
    // a start the person edits: the conversation's title, or the files it touches (no model writes it)
    const names = (summary?.changed || []).map((p) => p.split("/").pop());
    const title = view.state?.title || (names.length ? `Update ${names.slice(0, 3).join(", ")}`
      + (summary.changes > 3 ? ` and ${summary.changes - 3} more` : "") : "");
    return askText(tr("Commit message"), describe(summary?.quick?.action) || "", title,
      { action: tr("Continue") });
  }
  async function runGit(action) {
    const s = summary;
    if (!s?.repo) return;
    const to = (s.push_to || s.upstream || `${s.remote}/${s.branch}`) + (s.push_repo ? ` (${s.push_repo})` : "");
    // The target the person confirms is sent back: the server pushes only if it is still where the branch goes.
    const expect = s.push_id || undefined;
    const sure = (title, detail, act) => confirmDialog(title, detail, act);
    let result = null;
    if (action === "commit") {
      const message = await commitMessage(); if (!message) return;
      result = await post("git", { action: "commit-all", message });
      toast(tr("Committed"));
    } else if (action === "commit-push") {
      const message = await commitMessage(); if (!message) return;
      if (!await sure(tr("Commit and push?"), tr("All changes are committed on $1 and pushed to $2.",
        s.branch, to), tr("Commit & push"))) return;
      result = await post("git", { action: "commit-push", message, confirm: true, expect });
      toast(tr("Committed and pushed"));
    } else if (action === "commit-push-pr" || action === "push-pr" || action === "pr") {
      const message = action === "commit-push-pr" ? await commitMessage() : "";
      if (action === "commit-push-pr" && !message) return;
      const how = s.gh ? tr("with the GitHub CLI (gh)")
        : tr("on the repository's web page, where you write it");
      // The push can go to a fork. The request is opened in the repository the branch follows.
      const pushes = message || !s.upstream || s.ahead, into = `${s.remote}/${s.default}`
        + (s.pr_repo ? ` (${s.pr_repo})` : "");
      if (!await sure(tr("Open a pull request?"), pushes
        ? tr("$1 is pushed to $2 and a pull request into $3 is opened $4.", s.branch, to, into, how)
        : tr("A pull request from $1 into $2 is opened $3.", s.upstream, into, how), tr("Continue"))) return;
      result = await post("git", { action: "create-pr", message, confirm: true,
        expect: (message ? s.pr_commit_id : s.pr_id) || undefined });
      if (result.url) openUrl(result.url);
      toast(result.created ? tr("Pull request opened") : tr("Opened the pull request page"));
    } else if (action === "push") {
      if (!await sure(tr("Push?"), tr(s.ahead === 1 ? "$1 commit on $2 goes to $3."
          : "$1 commits on $2 go to $3.", s.ahead,
        s.branch, to), tr("Push"))) return;
      result = await post("git", { action: "push-auto", confirm: true, expect });
      toast(tr("Pushed"));
    } else if (action === "pull") {
      if (!await sure(tr("Pull?"), tr("Fast-forward $1 to $2.", s.branch, s.upstream),
        tr("Pull"))) return;
      result = await post("git", { action: "pull", confirm: true });
      toast(tr("Pulled"));
    } else if (action === "view-pr") {
      openUrl(s.pr?.url);
    } else if (action === "merge-back") {
      const main = summary.main;
      if (!await sure(tr("Merge into the main folder?"),
        tr("The commits of $1 are merged into the branch checked out in $2. A merge that conflicts is "
            + "undone.", s.branch, short(main)), tr("Merge"))) return;
      result = await post("git", { action: "merge-back", confirm: true });
      toast(tr("Merged into $1", result.into));
    }
    await refresh();
    return result;
  }
  function showGitMenu() {
    const s = summary;
    if (!s?.repo) return;
    const can = (cond, row) => (cond ? [row] : []);
    popMenu(workspaceButton, [
      `${s.branch || "HEAD"}${s.upstream ? ` → ${s.upstream}` : ""}`,
      ...can(s.changes, [tr("Commit all changes…"), () => guard(runGit)("commit")]),
      ...can(s.remote && (s.ahead || !s.upstream), [tr("Push"), () => guard(runGit)("push")]),
      ...can(s.remote && s.behind, [tr("Pull"), () => guard(runGit)("pull")]),
      ...(s.pr?.url ? [[tr("View pull request"), () => openUrl(s.pr.url)]]
        : s.remote && s.branch && s.branch !== s.default ? [[tr("Create pull request…"),
          () => guard(runGit)("pr")]] : []),
      ...can(s.worktree, [tr(`Merge into the main folder…`), () => guard(runGit)("merge-back")]),
      "-",
      [tr("Open the Git panel"), () => openPanel("git")],
    ]);
  }

  // ---- project scripts ----------------------------------------------------------------------------------------------
  async function editScripts() {
    let items = scripts.map((s) => ({ ...s }));
    const saved = await openDialog((box, done) => {
      const list = el("div", "script-list");
      const draw = () => {
        list.replaceChildren(...items.map((item, i) => {
          const row = el("div", "script-row");
          const name = el("input"); name.value = item.name; name.placeholder = tr("Name (Dev server)");
          const command = el("input"); command.value = item.command; command.placeholder = "npm run dev";
          command.spellcheck = false; name.spellcheck = false;
          name.addEventListener("input", () => { item.name = name.value; });
          command.addEventListener("input", () => { item.command = command.value; });
          const setup = el("label", "setup");
          const box2 = el("input"); box2.type = "checkbox"; box2.checked = item.setup;
          box2.addEventListener("change", () => { item.setup = box2.checked; });
          setup.append(box2, tr("Run in new worktrees"));
          const remove = button("icon", tr("Remove"), icon("close"));
          remove.addEventListener("click", () => { items.splice(i, 1); draw(); });
          row.append(name, command, setup, remove);
          return row;
        }));
      };
      const add = el("button", "btn", tr("Add a script"));
      add.type = "button";
      add.addEventListener("click", () => { items.push({ name: "", command: "", setup: false }); draw();
        list.lastElementChild?.querySelector("input")?.focus(); });
      const row = el("div", "row");
      const cancel = el("button", "quiet", tr("Cancel")); cancel.type = "button";
      cancel.addEventListener("click", () => done(null));
      const save = el("button", "primary", tr("Save")); save.type = "button";
      save.addEventListener("click", () => done(items.filter((i) => i.name.trim() || i.command.trim())));
      row.append(cancel, save);
      box.append(el("h2", "", tr("Project scripts")), el("p", "", tr("Commands you run often in this "
        + "project. Run starts one in a terminal of the conversation's folder; nothing is sent to the model. They are "
        + "kept in your Freehand settings, not in the repository.")), list, add, row);
      if (!items.length) items.push({ name: "", command: "", setup: false });
      draw();
    }, "wide scripts");
    if (!saved) return;
    scripts = (await post("scripts", { items: saved })).items;
    scriptsRevision++;
    scriptsFor = placeKey();
    drawHeader();
    toast(tr("Scripts saved"));
  }
  async function runScript(item) {
    if (!view.session && !(await ensureSession())) return;
    await terminal.start(item.command, item.name);
  }

  // ---- the branch, under the message --------------------------------------------------------------------------------
  const branchChip = button("chip branch", "");
  branchChip.setAttribute("aria-haspopup", "dialog");
  $("attach").after(branchChip);
  function drawBranch() {
    const s = summary;
    const next = view.session ? null : view.nextWorktree;
    branchChip.hidden = !s?.repo || (!view.session && !view.cwd);
    if (branchChip.hidden) return;
    const label = next ? `${tr("New worktree")} · ${next.branch}`
      : `${s.branch || tr("detached")}${s.worktree ? ` · ${tr("worktree")}` : ""}`;
    branchChip.replaceChildren(icon("gitbranch"), el("span", "raw", label), icon("down"));
    branchChip.classList.toggle("worktree", Boolean(next || s.worktree));
    const what = next ? tr("The conversation starts in a new folder on branch $1, from $2",
      next.branch, next.base || s.branch)
      : s.worktree ? tr("A worktree of $1", short(s.main))
        : tr("The branch the work is on");
    // a long branch name is cut in the bar: the whole of it is in the hint
    branchChip.title = next ? what : `${label}\n${what}`;
  }
  const suggestBranch = () => {
    const words = (input.value || "").toLowerCase().match(/[a-z0-9]+/g) || [];
    const slug = words.slice(0, 5).join("-").slice(0, 40);
    return `freehand/${slug || new Date().toISOString().slice(0, 10)}`;
  };
  async function chooseWorktree(base) {
    const branch = await askText(tr("New worktree"),
      tr("The conversation gets a folder of its own on a new branch from $1, so it can work beside "
          + "others without touching your checkout. Name the branch:", base), suggestBranch(),
    { action: tr("Use worktree") });
    if (!branch) return;
    view.nextWorktree = { branch: branch.trim(), base };
    drawBranch();
  }
  function branchMenu(before, branches, select, after = []) {
    if (toggleMenuClosed(branchChip)) return;
    closeMenus();
    view.menuFrom = branchChip;
    branchChip.setAttribute("aria-expanded", "true");
    const switching = Boolean(view.session);
    const pop = el("div", "pop branches-menu");
    pop.setAttribute("role", "dialog");
    pop.setAttribute("aria-label", tr("Choose a branch"));
    const actions = (rows, cls) => {
      const box = el("div", cls);
      for (const row of rows) {
        if (row === "-") { box.append(el("hr")); continue; }
        if (typeof row === "string") { box.append(el("div", "sub", row)); continue; }
        const [label, action, chosen] = row;
        const b = button("", "", label);
        if (typeof chosen === "boolean") {            // where it works now: ticked as a choice is in every menu
          b.setAttribute("aria-current", String(chosen));
          const tick = el("span", "menu-tick");
          if (chosen) tick.append(icon("check"));
          b.append(tick);
        }
        b.addEventListener("click", () => { closeMenus(); action(); });
        box.append(b);
      }
      return box;
    };
    const search = el("input");
    search.type = "search";
    search.placeholder = tr("Search branches");
    search.setAttribute("aria-label", search.placeholder);
    search.setAttribute("aria-controls", "branch-list");
    search.autocomplete = "off";
    const list = el("div", "branch-list");
    list.id = "branch-list";
    list.setAttribute("role", "menu");
    list.setAttribute("aria-label", tr("Branches"));
    const draw = () => {
      const q = search.value.trim().toLowerCase();
      list.replaceChildren();
      for (const name of branches.filter((b) => b.toLowerCase().includes(q))) {
        const b = button("raw", "", switching ? tr("Switch to $1", name) : name);
        b.title = name;
        b.tabIndex = -1;
        b.setAttribute("role", "menuitem");
        b.addEventListener("click", () => { closeMenus(); select(name); });
        list.append(b);
      }
      if (!list.childElementCount) list.append(el("p", "empty", q ? tr("No branches match")
        : tr("No other branches")));
    };
    pop.addEventListener("keydown", (event) => {
      if (composing(event) || event.ctrlKey || event.metaKey || event.altKey) return;
      if (event.target !== search && !list.contains(event.target)) return;
      const items = [...list.querySelectorAll("button")], at = items.indexOf(document.activeElement);
      if (event.key === "Enter" && event.target === search) {
        event.preventDefault();
        items[0]?.click();
      } else if (["ArrowDown", "ArrowUp"].includes(event.key)
          || (at >= 0 && ["Home", "End"].includes(event.key))) {
        event.preventDefault();
        const next = event.key === "Home" ? 0 : event.key === "End" ? items.length - 1
          : (at + (event.key === "ArrowDown" ? 1 : items.length - 1)
             + (at < 0 && event.key === "ArrowUp" ? 1 : 0)) % items.length;
        items[next]?.focus();
      }
    });
    pop.append(actions(before, "branch-before"), search, list);
    if (after.length) pop.append(actions(after, "branch-after"));
    draw();
    document.body.append(pop);
    const box = branchChip.getBoundingClientRect();
    const belowRoom = innerHeight - box.bottom - 16, aboveRoom = box.top - 16;
    const below = belowRoom >= pop.offsetHeight || belowRoom >= aboveRoom;
    const chrome = pop.offsetHeight - list.offsetHeight;
    list.style.maxHeight = `${Math.max(0, Math.min(320, (below ? belowRoom : aboveRoom) - chrome))}px`;
    const place = () => {
      const left = Math.min(Math.max(box.right - pop.offsetWidth, 8), innerWidth - pop.offsetWidth - 8);
      pop.style.left = `${left}px`;
      pop.style.top = `${below ? box.bottom + 6 : Math.max(box.top - pop.offsetHeight - 6, 8)}px`;
      growFrom(pop, box, left, below);
    };
    // Filtering keeps the popup attached to the chip, on the same side as the unfiltered list.
    search.addEventListener("input", () => { draw(); place(); });
    place();
    if (!touchScreen.matches) search.focus({ preventScroll: true });
    watchMenu(pop, branchChip);
  }
  branchChip.addEventListener("click", () => {
    const s = summary;
    if (!s?.repo) return;
    const others = (s.branches || []).filter((b) => b !== s.branch);
    if (!view.session) {
      branchMenu([
        tr("Where the conversation works"),
        [`${tr("Local")} · ${s.branch || "HEAD"}`, () => { view.nextWorktree = null; drawBranch(); },
          !view.nextWorktree],
        [tr("New worktree from $1…", s.branch || "HEAD"),
          () => guard(chooseWorktree)(s.branch || "HEAD")],
        ...(others.length ? ["-", tr("New worktree from another branch")] : []),
      ], others, guard(chooseWorktree));
      return;
    }
    branchMenu([
      `${tr("On")} ${s.branch || "HEAD"}${s.changes ? ` · ${s.changes} ${tr("changed")}` : ""}`,
    ], others, guard(async (branch) => {
      await post("git", { action: "switch", branch });
      toast(tr("On $1", branch));
      await refresh();
    }), [
      "-",
      [tr("New branch…"), () => guard(async () => {
        const name = await askText(tr("New branch"), tr("From $1; your changes come along.",
          s.branch || "HEAD"), suggestBranch(), { action: tr("Create") });
        if (!name) return;
        await post("git", { action: "branch", branch: name.trim() }); await refresh();
      })()],
      "-",
      [tr("Open the Git panel"), () => openPanel("git")],
    ]);
  });
  // what a new conversation is created with: its worktree, then the person's setup scripts in it
  window.freehandNewSession = () => (view.nextWorktree && view.cwd ? { worktree: view.nextWorktree } : {});
  addEventListener("freehand-session-created", (event) => {
    const { id, worktree } = event.detail;
    if (!worktree || !id) return;
    view.nextWorktree = null;
    const setup = scripts.filter((s) => s.setup);
    // The user can switch conversations before setup starts or between scripts.
    setTimeout(guard(async () => {
      for (const s of setup) await terminal.start(s.command, s.name, id);
    }), 300);
  });

  // ---- the side panel's tabs ----------------------------------------------------------------------------------------
  const TABS = [["changes", "Changes"], ["files", "Files"], ["git", "Git"],
    ["preview", "Preview"]];
  // in the panel's header, in its title's place: the tab says what the panel shows
  const tabs = el("nav", "drawer-tabs");
  tabs.setAttribute("aria-label", tr("Side panel"));
  $("drawer-title").before(tabs);
  // a file opened from the list (or a link) goes back to the list, as a folder does in Finder
  const back = button("icon drawer-back", "Files", icon("back"));
  back.hidden = true;
  back.addEventListener("click", () => openPanel("files"));
  tabs.before(back);
  function openPanel(key) {
    if (!TABS.some(([tab]) => tab === key) || (key === "changes" && !view.session)) key = "files";
    keep("freehand.panelTab", key);
    if (key === "changes") return guard(showChanges)();
    return window.freehandWorkbench.open(key);
  }
  function drawTabs(kind) {
    const focused = tabs.contains(document.activeElement) ? document.activeElement.dataset.panel : null;
    // a document open from the list is not the list: the panel goes back to it instead
    const active = kind === "workbench" ? window.freehandWorkbench?.selected() : kind === "files" ? null : kind;
    tabs.hidden = !TABS.some(([key]) => key === active);
    back.hidden = kind !== "files";
    $("drawer").classList.toggle("tabbed", !tabs.hidden);
    if (active === "tasks") $("inbox").setAttribute("aria-current", "page");
    else $("inbox").removeAttribute("aria-current");
    tabs.replaceChildren(...TABS.map(([key, en]) => {
      const b = button(key === active ? "on" : "", "", tr(en));
      b.dataset.panel = key;
      b.setAttribute("aria-current", String(key === active));
      b.addEventListener("click", () => openPanel(key));
      return b;
    }));
    if (focused && !tabs.hidden) tabs.querySelector(`[data-panel="${focused}"]`)?.focus({ preventScroll: true });
    drawHeader();
  }
  function togglePanel() {
    if (!$("drawer").hidden) { closeDrawer(); return; }
    // what was looked at last, while it still has something to show: a preview only where a site was opened, and
    // changes only in a conversation; else what this conversation changed, if anything, or its files
    const sid = view.session, saved = recall("freehand.panelTab", null);
    const shows = { changes: Boolean(sid), files: true, git: Boolean(summary?.repo),
      preview: Boolean(sid && recall("freehand.previewURLs", {})[sid]) };
    openPanel(saved && shows[saved] ? saved : sid && view.changes?.files?.length ? "changes" : "files");
  }
  panelToggle.addEventListener("click", togglePanel);

  // ---- the terminal drawer ------------------------------------------------------------------------------------------
  const dock = el("section", "termdock");
  dock.id = "termdock";
  dock.hidden = true;
  dock.setAttribute("aria-label", tr("Terminal"));
  const grip = el("div", "term-grip");
  const bar = el("div", "term-bar"), termTabs = el("div", "term-tabs");
  const add = button("icon", tr("New terminal"), icon("plus"));
  const interrupt = button("quiet", tr("Send Ctrl-C"), "^C");
  const clear = button("quiet", tr("Clear the screen"), tr("Clear"));
  const hide = button("icon", tr("Hide the terminal"), icon("down"));
  bar.append(termTabs, add, el("span", "grow"), interrupt, clear, hide);
  const screenNode = el("div", "terminal-screen");
  const keys = el("textarea", "term-input");
  keys.setAttribute("aria-label", tr("Terminal input"));
  keys.autocapitalize = "off"; keys.spellcheck = false; keys.setAttribute("autocorrect", "off");
  const status = el("div", "term-status");
  // a long folder is cut at the end of the line: the whole of it is a pointer away
  status.addEventListener("mouseenter", () => {
    status.title = status.scrollWidth > status.clientWidth ? status.textContent : "";
  });
  dock.append(grip, bar, screenNode, keys, status);
  $("dock").after(dock);

  const terminal = (() => {
    let list = [], current = null, cursor = 0, polling = null, timer = 0, owner = "", lastOutput = 0;
    let revision = 0, loading = null, creating = null;
    const starting = new Map();
    const live = (version, sid) => version === revision && sid === view.session && !dock.hidden;
    const screen = new T.Screen(24, 80, (reply) => send(reply));
    const send = (text) => current && owner === view.session
      && post("terminal", { action: "input", session: owner, id: current.id, text })
      .catch((err) => { status.textContent = err.message; });
    const name = (t, i) => t.name || `${tr("Terminal")} ${i + 1}`;
    function drawTermTabs() {
      termTabs.replaceChildren(...list.map((t, i) => {
        const tab = el("span", `term-tab${t.id === current?.id ? " on" : ""}`);
        const pick = button("", "", name(t, i));
        pick.addEventListener("click", () => choose(t));
        const close = button("icon", tr("Close this terminal"), icon("close"));
        close.addEventListener("click", () => guard(closeTerminal)(t));
        tab.append(pick, close);
        return tab;
      }));
      // with more terminals than the bar is wide, the one in use is never left out of sight
      termTabs.querySelector(".on")?.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
    let drawFrame = 0;
    function draw() {
      if (!drawFrame) drawFrame = requestAnimationFrame(() => { drawFrame = 0; T.render(screen, screenNode); });
    }
    function choose(t) {
      current = t; cursor = 0; screen.reset(); draw(); drawTermTabs(); fit(true); poll();
      if (!dock.hidden && !dialog.open) keys.focus();
    }
    async function poll() {
      if (!current || dock.hidden) return;
      const id = current.id, sid = owner, version = revision;
      const request = `${version}:${id}`;
      if (polling === request) return;
      polling = request;
      try {
        const found = (await get("terminals", { session: sid, id, after: cursor })).items[0];
        if (!found || !live(version, sid) || current?.id !== id) return;
        if (found.reset) screen.reset();
        if (found.output) { screen.write(found.output); lastOutput = Date.now(); draw(); }
        cursor = found.cursor;
        status.textContent = found.exit === null || found.exit === undefined ? short(found.cwd)
          : `${tr("Exited")} (${found.exit}) · ${short(found.cwd)}`;
      } catch (err) { if (live(version, sid)) status.textContent = err.message; }
      finally { if (polling === request) polling = null; }
    }
    const tick = () => {
      clearTimeout(timer);
      if (dock.hidden) return;
      const version = revision;
      poll().finally(() => {
        if (version === revision && !dock.hidden) {
          const delay = document.hidden ? 1000 : Date.now() - lastOutput < 2000 ? 60 : 250;
          timer = setTimeout(tick, delay);
        }
      });
    };
    document.addEventListener("visibilitychange", () => { if (!document.hidden && !dock.hidden) tick(); });
    let cell = null, fitFrame = 0, resizeTimer = 0;
    function fit(force = false) {
      if (dock.hidden) return;
      if (!cell) {
        const probe = el("div", "", "W".repeat(10));        // a line as lines are drawn: its height is theirs
        probe.style.cssText = "position:absolute;visibility:hidden;width:max-content";
        screenNode.append(probe);
        const box = probe.getBoundingClientRect();
        cell = { w: box.width / 10 || 8, h: box.height || 17 };
        probe.remove();
      }
      const style = getComputedStyle(screenNode);
      const width = screenNode.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
      const height = screenNode.clientHeight - parseFloat(style.paddingTop) - parseFloat(style.paddingBottom);
      const rows = Math.max(4, Math.floor(height / cell.h)), cols = Math.max(20, Math.floor(width / cell.w));
      if (!force && rows === screen.rows && cols === screen.cols) return;
      screen.resize(rows, cols);
      draw();
      if (current && owner === view.session) {
        clearTimeout(resizeTimer);
        const sid = owner, id = current.id;
        resizeTimer = setTimeout(() => {
          if (current?.id === id && owner === sid && !dock.hidden) {
            post("terminal", { action: "resize", session: sid, id, rows: screen.rows, cols: screen.cols }).catch(() => {});
          }
        }, force ? 0 : 100);
      }
    }
    new ResizeObserver(() => {
      if (!fitFrame) fitFrame = requestAnimationFrame(() => { fitFrame = 0; fit(); });
    }).observe(screenNode);
    async function load(version) {
      // a terminal belongs to a conversation: opened on the new-session page, it makes one (no model call)
      if (!view.session && view.cwd !== undefined) {
        if (!creating) creating = ensureSession().finally(() => { creating = null; });
        await creating;
      }
      const sid = view.session;
      if (!live(version, sid)) return;
      if (!view.session) {
        list = []; current = null; owner = ""; drawTermTabs(); screen.reset(); draw();
        status.textContent = tr("A terminal belongs to a conversation. Send a first message, or create one.");
        return;
      }
      if (owner !== sid) { owner = sid; current = null; }
      const found = await get("terminals", { session: sid, meta: "1" });
      if (!live(version, sid)) return;
      list = found.items;
      if (!list.length) { await start(); return; }
      if (!current || !list.some((t) => t.id === current.id)) choose(list[0]); else drawTermTabs();
    }
    async function start(command, label, sid = view.session) {
      if (!sid) { return show(); }
      const version = revision;
      if (sid === view.session && dock.hidden) { dock.hidden = false; layout(); }
      let pending = command ? null : starting.get(sid);
      if (!pending) {
        pending = post("terminal", { action: "start", session: sid,
          ...(command ? { command, name: label || "" } : {}) });
        if (!command) {
          starting.set(sid, pending);
          const clear = () => { if (starting.get(sid) === pending) starting.delete(sid); };
          pending.then(clear, clear);
        }
      }
      const t = await pending;
      if (!live(version, sid)) return;
      owner = sid;
      list = list.filter((x) => x.id !== t.id).concat(t);
      choose(t);
      tick();
    }
    async function closeTerminal(t) {
      const sid = owner, version = revision;
      await post("terminal", { action: "close", session: sid, id: t.id });
      if (!live(version, sid)) return;
      list = list.filter((x) => x.id !== t.id);
      if (current?.id === t.id) { current = null; if (list.length) choose(list[0]); else { screen.reset(); draw(); } }
      drawTermTabs();
      if (!list.length) hideDock();
    }
    function show() {
      dock.hidden = false;
      layout();
      if (loading?.version === revision) return loading.promise;
      const version = revision;
      status.textContent = tr("Loading…");
      const promise = load(version).catch((err) => {
        if (version !== revision || dock.hidden) return;
        const retry = button("quiet", "", tr("Try again"));
        retry.addEventListener("click", show);
        status.replaceChildren(document.createTextNode(err.message + " "), retry);
      }).finally(() => { if (loading?.version === version) loading = null; });
      loading = { version, promise };
      tick();
      return promise;
    }
    function hideDock() {
      revision += 1;
      dock.hidden = true; layout(); clearTimeout(timer); input.focus();
    }
    function layout() {
      app.classList.toggle("term", !dock.hidden);
      drawHeader();
      requestAnimationFrame(() => fit(true));
    }
    keys.addEventListener("keydown", (event) => {
      if (event.isComposing) return;
      if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "c" &&
        window.getSelection()?.toString()) return;
      if (event.metaKey && event.key.toLowerCase() === "v") return;          // the paste event sends it
      if (event.key.length === 1 && !event.ctrlKey && !event.altKey && !event.metaKey) return;   // the input event
      const value = T.keyInput(event, screen);
      if (value) { event.preventDefault(); event.stopPropagation(); send(value); }
    });
    keys.addEventListener("input", (event) => {
      if (event.isComposing) return;
      if (keys.value) { send(keys.value); keys.value = ""; }
    });
    keys.addEventListener("compositionend", () => { if (keys.value) { send(keys.value); keys.value = ""; } });
    keys.addEventListener("paste", (event) => {
      event.preventDefault();
      const text = event.clipboardData.getData("text");
      send(screen.bracketedPaste ? `\x1b[200~${text}\x1b[201~` : text);
    });
    screenNode.addEventListener("mouseup", () => { if (!window.getSelection()?.toString()) keys.focus(); });
    add.addEventListener("click", () => guard(async () => {
      add.disabled = true;
      try { await start(); } finally { add.disabled = false; }
    })());
    interrupt.addEventListener("click", () => { send("\x03"); keys.focus(); });
    clear.addEventListener("click",
      () => { screen.write("\x1b[H\x1b[2J\x1b[3J"); draw(); send("\x0c"); keys.focus(); });
    hide.addEventListener("click", hideDock);
    // the drawer's height, dragged at its top edge and kept
    const height = recall("freehand.termHeight", 260);
    document.documentElement.style.setProperty("--term-height", `${height}px`);
    grip.addEventListener("pointerdown", (event) => {
      event.preventDefault();
      const startY = event.clientY, from = dock.getBoundingClientRect().height;
      let latestH = from, raf = 0;
      const move = (e) => {
        latestH = Math.max(120, Math.min(innerHeight - 200, from + startY - e.clientY));
        if (!raf) raf = requestAnimationFrame(() => {
          raf = 0;
          document.documentElement.style.setProperty("--term-height", `${latestH}px`);
        });
      };
      const up = (e) => {
        if (raf) { cancelAnimationFrame(raf); raf = 0; }
        removeEventListener("pointermove", move); removeEventListener("pointerup", up);
        const h = Math.max(120, Math.min(innerHeight - 200, from + startY - e.clientY));
        document.documentElement.style.setProperty("--term-height", `${h}px`);
        keep("freehand.termHeight", h);
        fit();
      };
      addEventListener("pointermove", move); addEventListener("pointerup", up);
    });
    return { show, hide: hideDock, toggle: () => (dock.hidden ? show() : hideDock()), start,
      sessionChanged: () => {
        revision += 1;
        list = []; current = null; owner = ""; drawTermTabs(); screen.reset(); draw();
        if (!dock.hidden) show();
      }, screen };
  })();

  // ---- following the page -------------------------------------------------------------------------------------------
  let lastKey = "", wasBusy = false;
  addEventListener("freehand-state", () => {
    const key = placeKey();
    const busy = Boolean(view.state?.busy);
    if (key !== lastKey) {
      lastKey = key; summary = null; scriptsFor = ""; scripts = [];
      if (!view.session || key.startsWith("s:")) view.nextWorktree = view.session ? null : view.nextWorktree;
      drawAll(); soon(0); terminal.sessionChanged();
    } else if (wasBusy && !busy) soon(400);                 // a turn has ended: what it changed shows
    wasBusy = busy;
    drawHeader();
  });
  addEventListener("freehand-language", () => {
    drawAll();
    tabs.setAttribute("aria-label", tr("Side panel"));
    if (view.drawer) drawTabs(view.drawer);
    const menu = document.querySelector(".workspace-overview");
    if (!menu) return;
    drawChangeCount();
    const editor = menu.querySelector(".overview-editor .menu-label");
    if (editor) editor.textContent = editorLabel();
    const action = menu.querySelector(".git-action");
    if (action && summary?.quick) {
      const { label, action: key } = summary.quick;
      action.querySelector(".menu-label").textContent = tr(label);
      action.title = describe(key);
    }
  });
  addEventListener("focus", () => {
    if (placeKey() !== summaryFor || Date.now() - lastRefreshAt >= 5000) soon(100);
  });
  window.freehandPanels = { drawTabs, openPanel, togglePanel, terminal, refresh, summary: () => summary };
  drawAll();
})();
