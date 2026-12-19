(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const MAX_PREVIEW_MESSAGES = 40;
  const MAX_PREVIEW_TEXT = 2000;
  const S = {
    data: null,
    loading: false,
    error: "",
    actionError: "",
    preview: null,
    previewToken: 0,
    busyId: ""
  };

  function isActive(vk) {
    return vk.state.view === "session-import";
  }

  function fmtTime(ms) {
    if (ms === null || ms === undefined || ms === "") return "—";
    const value = Number(ms);
    if (!Number.isFinite(value) || value <= 0) return "—";
    try {
      return new Date(value).toLocaleString();
    } catch (e) {
      return String(ms);
    }
  }

  function itemKey(item) {
    if (item.id) return String(item.id);
    return String(item.source || "") + "|" + String(item.path || "");
  }

  async function load(vk) {
    if (S.loading) return;
    S.loading = true;
    if (isActive(vk)) vk.refreshView();
    try {
      const data = await vk.invoke("list_imports");
      const source = data && typeof data === "object" ? data : {};
      S.data = {
        claude: Array.isArray(source.claude) ? source.claude : [],
        codex: Array.isArray(source.codex) ? source.codex : [],
        skippedHuge: Number(source.skippedHuge || 0)
      };
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      if (!S.data) vk.showError("Import discovery failed", e);
    }
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function actionButton(label, opts) {
    const btn = K.makeNode("button", "mini-btn" + (opts && opts.primary ? " is-primary" : "") + (opts && opts.danger ? " is-danger" : ""));
    btn.type = "button";
    btn.textContent = label;
    if (opts && opts.disabled) btn.disabled = true;
    if (opts && opts.title) btn.title = opts.title;
    if (opts && opts.onClick) btn.addEventListener("click", opts.onClick);
    return btn;
  }

  async function preview(vk, item) {
    const key = itemKey(item);
    const source = String(item.source || "");
    const path = String(item.path || "");
    if (!path) return;
    const token = S.previewToken + 1;
    S.previewToken = token;
    S.preview = { key: key, item: item, loading: true, error: "", messages: [], totalCount: 0 };
    if (isActive(vk)) vk.refreshView();
    try {
      const reply = await vk.invoke("preview_import", { source: source, path: path });
      if (S.previewToken !== token) return;
      const messages = Array.isArray(reply) ? reply : reply && Array.isArray(reply.messages) ? reply.messages : [];
      S.preview = {
        key: key,
        item: item,
        loading: false,
        error: "",
        messages: messages,
        totalCount: reply && typeof reply === "object" && !Array.isArray(reply) && typeof reply.totalCount === "number"
          ? reply.totalCount
          : messages.length
      };
    } catch (e) {
      if (S.previewToken !== token) return;
      S.preview = { key: key, item: item, loading: false, error: vk.errorText(e), messages: [], totalCount: 0 };
      vk.showError("Preview failed", e);
    }
    if (isActive(vk)) vk.refreshView();
  }

  async function importSession(vk, item) {
    const key = itemKey(item);
    if (S.busyId) return;
    const source = String(item.source || "");
    const path = String(item.path || "");
    if (!path) return;
    S.busyId = key;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const result = await vk.invoke("import_session", { source: source, path: path });
      S.busyId = "";
      await vk.refreshSessions();
      const sessionId = result && (result.sessionId || result.session_id)
        ? String(result.sessionId || result.session_id)
        : "";
      const title = result && result.title ? String(result.title) : String(item.title || "");
      if (sessionId) {
        vk.showNotice("Session imported", title);
        vk.openSession(sessionId);
      } else {
        vk.setView("chat");
        vk.showNotice("Session imported", title);
      }
      K.toast("Session imported", { kind: "ok" });
    } catch (e) {
      S.busyId = "";
      S.actionError = vk.errorText(e);
      vk.showError("Import failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  function buildRow(vk, item) {
    const key = itemKey(item);
    const title = item.title ? String(item.title) : K.splitPath(String(item.path || "")).name || "Untitled session";
    const path = String(item.path || "");
    const count = Number(item.messages || 0);
    const selected = S.preview && S.preview.key === key;
    const busy = S.busyId === key;
    const row = K.makeNode("div", "list-row list-row-click" + (selected ? " is-selected" : ""));
    row.setAttribute("role", "button");
    row.setAttribute("tabindex", "0");
    row.title = path;
    const ic = K.icon("file-text", 15);
    ic.classList.add("row-icon");
    row.appendChild(ic);
    const main = K.makeNode("div", "row-main");
    main.appendChild(K.makeNode("span", "row-label", title));
    const desc = K.makeNode("span", "row-desc", path);
    desc.title = path;
    main.appendChild(desc);
    row.appendChild(main);
    row.appendChild(K.makeNode("span", "row-meta", String(count) + " messages · " + fmtTime(item.modifiedMs)));
    row.appendChild(actionButton(busy ? "Importing…" : "Import session", {
      primary: true,
      disabled: busy,
      onClick: function (event) {
        event.stopPropagation();
        importSession(vk, item);
      }
    }));
    row.addEventListener("click", function () { preview(vk, item); });
    row.addEventListener("keydown", function (event) {
      if (event.target !== row) return;
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      preview(vk, item);
    });
    return row;
  }

  function buildSection(vk, title, items) {
    const frag = document.createDocumentFragment();
    frag.appendChild(K.makeNode("h2", "view-section-title", title + " (" + items.length + ")"));
    if (!items.length) {
      frag.appendChild(K.makeNode("p", "view-section-empty", "None found."));
      return frag;
    }
    const list = K.makeNode("div", "list-rows");
    items.forEach(function (item) { list.appendChild(buildRow(vk, item || {})); });
    frag.appendChild(list);
    return frag;
  }

  function buildPreview(vk) {
    const frag = document.createDocumentFragment();
    const current = S.preview;
    if (!current) return frag;
    const title = current.item && current.item.title ? String(current.item.title) : K.splitPath(String(current.item && current.item.path || "")).name;
    frag.appendChild(K.makeNode("h2", "view-section-title", "Preview"));
    const panel = K.makeNode("div", "preview-panel");
    const head = K.makeNode("div", "preview-panel-head");
    head.appendChild(K.makeNode("span", null, title || "Session preview"));
    const pathNode = K.makeNode("span", "preview-panel-path", String(current.item && current.item.path || ""));
    head.appendChild(pathNode);
    panel.appendChild(head);
    if (current.loading) {
      panel.appendChild(K.loadingState("Loading preview…"));
      frag.appendChild(panel);
      return frag;
    }
    if (current.error) {
      panel.appendChild(K.errorState(current.error));
      panel.appendChild(K.button("Retry", { small: true, onClick: function () { preview(vk, current.item); } }));
      frag.appendChild(panel);
      return frag;
    }
    const messages = Array.isArray(current.messages) ? current.messages : [];
    if (!messages.length) {
      panel.appendChild(K.emptyState("file-text", "No preview messages", "The parser returned no messages for this session."));
      frag.appendChild(panel);
      return frag;
    }
    const displayed = messages.slice(0, MAX_PREVIEW_MESSAGES);
    if (messages.length > displayed.length) {
      panel.appendChild(K.makeNode("p", "preview-note", "Showing the first " + displayed.length + " of " + messages.length + " messages. All messages are included when you import."));
    }
    const list = K.makeNode("div", "preview-list");
    displayed.forEach(function (msg) {
      const role = msg && msg.role ? String(msg.role) : "message";
      const text = msg && msg.text !== undefined && msg.text !== null ? String(msg.text) : "";
      const box = K.makeNode("div", "preview-msg");
      box.appendChild(K.makeNode("div", "preview-role", role));
      box.appendChild(K.makeNode("div", "preview-text", K.capText ? K.capText(text, MAX_PREVIEW_TEXT) : text));
      list.appendChild(box);
    });
    panel.appendChild(list);
    frag.appendChild(panel);
    return frag;
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) {
      root.appendChild(K.loadingState("Discovering external sessions…"));
      return root;
    }
    if (S.error && !S.data) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk); } }));
      return root;
    }
    if (S.error) root.appendChild(K.banner("warn", "Could not refresh external sessions", S.error));
    if (S.actionError) root.appendChild(K.banner("warn", "Action failed", S.actionError));
    const data = S.data || { claude: [], codex: [], skippedHuge: 0 };
    if (data.skippedHuge > 0) {
      root.appendChild(K.banner("info", "Skipped oversized sessions", String(data.skippedHuge) + " session file(s) larger than the import limit were skipped."));
    }
    if (!data.claude.length && !data.codex.length) {
      root.appendChild(K.emptyState("cloud-download-badge", "No external sessions found.", "No Claude Code or Codex sessions were discovered on this computer."));
      return root;
    }
    root.appendChild(buildSection(vk, "Claude Code", data.claude));
    root.appendChild(buildSection(vk, "Codex", data.codex));
    root.appendChild(buildPreview(vk));
    return root;
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk); } })];
  }

  window.VK_MODULES["session-import"] = {
    icon: "cloud-download-badge",
    title: "Import session",
    sub: "Bring sessions from Claude Code or Codex into Vikram.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk); }
  };
})();
