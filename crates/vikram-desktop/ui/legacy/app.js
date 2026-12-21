
(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const VK = window.VK = window.VK || {};

  const ICON_SET = window.ICONS || {};
  const KIT = window.VKKit || {};
  const tauriCore = window.__TAURI__ && window.__TAURI__.core ? window.__TAURI__.core : null;
  const tauriEvent = window.__TAURI__ && window.__TAURI__.event ? window.__TAURI__.event : null;
  const PIN_KEY = "vikram.desktop.pins";

  function icon(name, size) {
    if (KIT.icon) return KIT.icon(name, size);
    const wrap = document.createElement("span");
    wrap.className = "ic";
    const svg = ICON_SET[name];
    if (svg) wrap.innerHTML = svg;
    const el = wrap.firstElementChild;
    if (el) {
      const px = String(size || 16);
      el.setAttribute("width", px);
      el.setAttribute("height", px);
    }
    return wrap;
  }

  function hydrateIcons(root) {
    if (KIT.hydrateIcons) return KIT.hydrateIcons(root || document);
    const hosts = (root || document).querySelectorAll("[data-icon]");
    Array.prototype.forEach.call(hosts, function (host) {
      const name = host.getAttribute("data-icon");
      const size = parseInt(host.getAttribute("data-icon-size"), 10) || 16;
      host.removeAttribute("data-icon");
      host.removeAttribute("data-icon-size");
      host.classList.add("ic-host");
      host.textContent = "";
      host.appendChild(icon(name, size));
    });
  }

  function makeNode(tag, className, text) {
    if (KIT.makeNode) return KIT.makeNode(tag, className, text);
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = text;
    return node;
  }

  function loadPins() {
    try {
      const raw = window.localStorage.getItem(PIN_KEY);
      const list = raw ? JSON.parse(raw) : [];
      return new Set(Array.isArray(list) ? list.map(String) : []);
    } catch (err) {
      return new Set();
    }
  }

  function savePins(pins) {
    try {
      window.localStorage.setItem(PIN_KEY, JSON.stringify(Array.from(pins)));
    } catch (err) {
      return;
    }
  }

  function hasBackend() {
    return !!(tauriCore && typeof tauriCore.invoke === "function");
  }

  function invokeCore(cmd, args) {
    if (!hasBackend()) {
      return Promise.reject(new Error("desktop backend bridge is unavailable"));
    }
    return tauriCore.invoke(cmd, args || {});
  }

  function errorText(err) {
    if (!err) return "unknown error";
    if (typeof err === "string") return err;
    if (err.message) return err.message;
    try {
      return JSON.stringify(err);
    } catch (e) {
      return String(err);
    }
  }

  function initialState() {
    return {
      appVersion: "",
      appUpdate: "",
      backend: "Connecting",
      v3Connected: false,
      workspace: "",
      profileInitial: "",
      model: "",
      reasoning: "Off",
      models: [],
      reasoningOptions: ["Off", "On", "Low", "Med", "High"],
      mode: "",
      allowedModes: [],
      sessions: [],
      pins: loadPins(),
      activeSessionId: null,
      viewingSessionId: null,
      view: "landing",
      renderedView: "",
      viewDirty: true,
      tab: "sessions",
      search: "",
      sessionFilter: "all",
      sidebarOpen: true,
      rightPanelOpen: false,
      streaming: null,
      busy: false,
      busySessionId: null,
      sending: false,
      pendingNew: false,
      pendingText: "",
      toolStatus: "",
      loadingId: null,
      bots: null,
      botsLoading: false,
      agents: [],
      hives: [],
      openTabs: [],
      activeTabKey: null,
      cacheWarm: false,
      spinnerFrame: 0,
      pendingApprovals: {},
      pendingQuestions: {},
      attachments: [],
      notice: null,
      settingsTab: "about",
      rightTab: "live",
      rpFilesDir: "",
      rpFilesEntries: [],
      rpFilesLoading: false,
      rpFilesError: "",
      rpFilesLoadedDir: null,
      rpReview: null,
      rpReviewLoading: false,
      rpReviewError: "",
      rpReviewLoaded: false,
      rpTermCmd: "",
      rpTermRunning: false,
      rpTermHistory: []
    };
  }

  const SPINNER_FRAMES = ["·", "✢", "✳", "✶", "✻", "✽"];
  let spinnerTimer = null;

  function isActiveStateName(status) {
    const s = String(status || "").toLowerCase();
    return (
      s === "thinking" ||
      s === "planning" ||
      s === "searching" ||
      s === "reading" ||
      s === "analyzing" ||
      s === "coding" ||
      s === "working" ||
      s === "executing" ||
      s === "delegating" ||
      s === "deploying" ||
      s === "running"
    );
  }

  function syncSpinnerTimer() {
    const hasActive =
      (state.agents || []).some(function (a) { return isActiveStateName(a.activity || a.status); }) ||
      (state.bots || []).some(function (b) { return isActiveStateName(b.activity || b.status); });
    if (hasActive && !spinnerTimer) {
      spinnerTimer = window.setInterval(function () {
        state.spinnerFrame = (state.spinnerFrame + 1) % SPINNER_FRAMES.length;
        const nodes = document.querySelectorAll(".claude-spinner[data-spinning='true']");
        const sym = SPINNER_FRAMES[state.spinnerFrame];
        for (let i = 0; i < nodes.length; i += 1) {
          nodes[i].textContent = sym;
        }
      }, 120);
    } else if (!hasActive && spinnerTimer) {
      window.clearInterval(spinnerTimer);
      spinnerTimer = null;
    }
  }

  const state = initialState();
  const expandedReasoning = Object.create(null);
  const expandedTools = Object.create(null);
  const promptHistory = [];
  let promptHistoryIndex = -1;
  let promptDraft = "";
  let activeCtxMenu = null;
  let slashMenuEl = null;
  let slashActiveIndex = 0;
  let slashMatches = [];

  const el = {
    app: document.getElementById("app"),
    sidebar: document.getElementById("sidebar"),
    tabs: document.getElementById("sb-tabs"),
    sbSessions: document.getElementById("sb-sessions"),
    sbBots: document.getElementById("sb-bots"),
    sbBotsList: document.getElementById("sb-bots-list"),
    btnBotAdd: document.getElementById("btn-bot-add"),
    btnSessionFilter: document.getElementById("btn-session-filter"),
    sideRail: document.getElementById("side-rail"),
    nav: document.getElementById("sb-nav"),
    searchInput: document.getElementById("search-input"),
    pinEmpty: document.getElementById("pin-empty"),
    pinnedList: document.getElementById("pinned-list"),
    sessionList: document.getElementById("session-list"),
    landingView: document.getElementById("landing-view"),
    chatView: document.getElementById("chat-view"),
    chatScroll: document.getElementById("chat-scroll"),
    viewPanel: document.getElementById("view-panel"),
    composerShell: document.getElementById("composer-shell"),
    composerAttachments: document.getElementById("composer-attachments"),
    attachInput: document.getElementById("attach-input"),
    notice: document.getElementById("notice"),
    noticeTitle: document.getElementById("notice-title"),
    noticeText: document.getElementById("notice-text"),
    msgInput: document.getElementById("msg-input"),
    modelWrap: document.getElementById("model-wrap"),
    modelBtn: document.getElementById("model-btn"),
    modelLabel: document.getElementById("model-label"),
    modelMenu: document.getElementById("model-menu"),
    reasonWrap: document.getElementById("reason-wrap"),
    reasonBtn: document.getElementById("reason-btn"),
    reasonLabel: document.getElementById("reason-label"),
    reasonMenu: document.getElementById("reason-menu"),
    btnSend: document.getElementById("btn-send"),
    btnSidebar: document.getElementById("btn-sidebar"),
    btnNewTab: document.getElementById("btn-new-tab"),
    tabStrip: document.getElementById("tab-strip"),
    sessionTab: document.getElementById("session-tab"),
    sessionTabLabel: document.getElementById("session-tab-label"),
    stCacheItem: document.getElementById("st-cache-item"),
    stCache: document.getElementById("st-cache"),
    btnSettings: document.getElementById("btn-settings"),
    btnPalette: document.getElementById("btn-palette"),
    btnTheme: document.getElementById("btn-theme"),
    btnPanelRight: document.getElementById("btn-panel-right"),
    btnAttach: document.getElementById("btn-attach"),
    btnMic: document.getElementById("btn-mic"),
    btnEnd: document.getElementById("btn-end"),
    stBackend: document.getElementById("st-backend"),
    stWorkspace: document.getElementById("st-workspace"),
    modeWrap: document.getElementById("mode-wrap"),
    stModeBtn: document.getElementById("st-mode-btn"),
    stMode: document.getElementById("st-mode"),
    modeMenu: document.getElementById("mode-menu"),
    stVersion: document.getElementById("st-version"),
    stUpdate: document.getElementById("st-update"),
    footHome: document.getElementById("foot-home"),
    footProfile: document.getElementById("foot-profile"),
    profileInitial: document.getElementById("profile-initial"),
    footNew: document.getElementById("foot-new"),
    footImport: document.getElementById("foot-import"),
    footMore: document.getElementById("foot-more"),
    footPlug: document.getElementById("foot-plug"),
    rightPanel: document.getElementById("right-panel"),
    rpBody: document.getElementById("rp-body")
  };

  function showNotice(title, text) {
    state.notice = { title: title || "Notice", text: text || "" };
    renderNotice();
  }

  function clearNotice() {
    state.notice = null;
    renderNotice();
  }

  function showError(prefix, err) {
    const message = errorText(err);
    showNotice("Error", prefix ? prefix + ": " + message : message);
  }

  function backendLabel(status) {
    if (!status) return "Backend unknown";
    if (typeof status === "string") {
      if (status === "Active" || status === "Idle") return "Backend ready";
      if (status === "Initializing") return "Backend starting";
      if (status === "Stopping") return "Backend stopping";
      return status;
    }
    if (typeof status === "object" && status.Error) {
      return "Backend error: " + String(status.Error);
    }
    return "Backend unknown";
  }

  function modeLabel(mode) {
    const text = String(mode || "").trim();
    if (!text) return "";
    return text.split(/[_-]+/).map(function (part) {
      return part ? (part.charAt(0).toUpperCase() + part.slice(1)) : "";
    }).join(" ");
  }

  function activeSession() {
    const list = state.sessions || [];
    for (let i = 0; i < list.length; i += 1) {
      if (list[i].id === state.activeSessionId) return list[i];
    }
    return null;
  }

  function findSessionById(id) {
    const list = state.sessions || [];
    for (let i = 0; i < list.length; i += 1) {
      if (list[i].id === id) return list[i];
    }
    return null;
  }

  function normalizeKind(kind) {
    if (kind === "user") return "user";
    if (kind === "reasoning") return "reasoning";
    if (kind === "tool") return "tool";
    return "assistant";
  }

  function normalizeMessages(list) {
    const out = [];
    if (!Array.isArray(list)) return out;
    for (let i = 0; i < list.length; i += 1) {
      const raw = list[i];
      if (!raw || typeof raw !== "object") continue;
      const item = {
        kind: normalizeKind(raw.kind || raw.role),
        text: String(raw.text === undefined || raw.text === null ? "" : raw.text)
      };
      if (raw.title || raw.name) item.title = String(raw.title || raw.name);
      if (typeof raw.ok === "boolean") item.ok = raw.ok;
      out.push(item);
    }
    return out;
  }

  function normalizeApproval(raw) {
    if (!raw || typeof raw !== "object") return null;
    const approvalId = raw.approval === undefined || raw.approval === null ? "" : String(raw.approval);
    if (!approvalId) return null;
    const sessionId = raw.session === undefined || raw.session === null ? (raw.sessionId ? String(raw.sessionId) : "") : String(raw.session);
    return {
      approval: approvalId,
      session: sessionId,
      verb: raw.verb === undefined || raw.verb === null ? "" : String(raw.verb),
      resource: raw.resource === undefined || raw.resource === null ? "" : String(raw.resource),
      reason: raw.reason === undefined || raw.reason === null ? "" : String(raw.reason),
      amendment: raw.amendment === undefined || raw.amendment === null ? "" : String(raw.amendment),
      preview: raw.preview === undefined ? null : raw.preview
    };
  }

  function normalizeQuestion(raw) {
    if (!raw || typeof raw !== "object") return null;
    const requestId = raw.requestId === undefined || raw.requestId === null
      ? (raw.request_id === undefined || raw.request_id === null ? "" : String(raw.request_id))
      : String(raw.requestId);
    if (!requestId) return null;
    const sessionId = raw.session === undefined || raw.session === null ? (raw.sessionId ? String(raw.sessionId) : "") : String(raw.session);
    const choices = Array.isArray(raw.choices) ? raw.choices.map(function (choice) { return String(choice); }) : [];
    return {
      requestId: requestId,
      session: sessionId,
      question: raw.question === undefined || raw.question === null ? "" : String(raw.question),
      choices: choices
    };
  }

  function approvalPreviewText(preview) {
    if (KIT.approvalPreviewText) return KIT.approvalPreviewText(preview);
    if (preview === null || preview === undefined) return "";
    try {
      return typeof preview === "string" ? preview : JSON.stringify(preview, null, 2);
    } catch (err) {
      return String(preview);
    }
  }

  function capText(text, max) {
    if (KIT.capText) return KIT.capText(text, max);
    const value = String(text === null || text === undefined ? "" : text);
    if (!max || value.length <= max) return value;
    return value.slice(0, max) + "…";
  }

  function forgetApproval(approvalId) {
    const key = approvalId === undefined || approvalId === null ? "" : String(approvalId);
    if (!key) return;
    if (state.pendingApprovals[key]) {
      delete state.pendingApprovals[key];
      if (state.view === "chat") renderChat();
    }
  }

  function forgetQuestion(requestId) {
    const key = requestId === undefined || requestId === null ? "" : String(requestId);
    if (!key) return;
    if (state.pendingQuestions[key]) {
      delete state.pendingQuestions[key];
      if (state.view === "chat") renderChat();
    }
  }

  function normalizeRows(result) {
    const raw = Array.isArray(result)
      ? result
      : result && typeof result === "object" && Array.isArray(result.rows)
        ? result.rows
        : [];
    return normalizeMessages(raw);
  }

  function normalizeGroup(group) {
    if (group === "today" || group === "thisWeek" || group === "thisMonth" || group === "older") {
      return group;
    }
    if (typeof group === "string" && group) return group;
    return "today";
  }

  function normalizeSession(raw) {
    if (!raw || typeof raw !== "object" || !raw.id) return null;
    const hasMessages = Array.isArray(raw.messages);
    return {
      id: String(raw.id),
      title: typeof raw.title === "string" && raw.title ? raw.title : "New session",
      age: typeof raw.age === "string" ? raw.age : "",
      group: normalizeGroup(raw.group),
      status: typeof raw.status === "string" ? raw.status : "idle",
      updatedMs: typeof raw.updatedMs === "number" ? raw.updatedMs : 0,
      messageCount: typeof raw.messages === "number" ? raw.messages : 0,
      model: typeof raw.model === "string" ? raw.model : null,
      open: !!raw.open,
      loaded: hasMessages,
      messages: hasMessages ? normalizeMessages(raw.messages) : null
    };
  }

  function isPinned(id) {
    return state.pins.has(String(id));
  }

  function scrollToBottom() {
    if (!el.chatScroll) return;
    el.chatScroll.scrollTop = el.chatScroll.scrollHeight;
    if (typeof window.requestAnimationFrame === "function") {
      window.requestAnimationFrame(function () {
        el.chatScroll.scrollTop = el.chatScroll.scrollHeight;
      });
    }
  }

  function rowsForWireMessage(message) {
    const out = [];
    if (!message || typeof message !== "object") return out;
    const role = message.role;
    const blocks = Array.isArray(message.blocks) ? message.blocks : [];
    if (role === "system") return out;
    if (role === "tool") {
      for (let i = 0; i < blocks.length; i += 1) {
        const block = blocks[i];
        if (block && block.type === "tool_result") {
          out.push({ kind: "tool", text: String(block.content || ""), ok: !!block.ok });
        }
      }
      return out;
    }
    if (role === "user") {
      const parts = [];
      for (let i = 0; i < blocks.length; i += 1) {
        const block = blocks[i];
        if (block && block.type === "text" && block.text) parts.push(String(block.text));
      }
      const text = parts.join("\n");
      if (text.trim()) out.push({ kind: "user", text: text });
      return out;
    }
    let pending = "";
    const flush = function () {
      if (pending.trim()) out.push({ kind: "assistant", text: pending });
      pending = "";
    };
    for (let i = 0; i < blocks.length; i += 1) {
      const block = blocks[i];
      if (!block || typeof block !== "object") continue;
      if (block.type === "text") {
        if (pending) pending += "\n";
        pending += String(block.text || "");
      } else if (block.type === "reasoning") {
        flush();
        const text = String(block.text || "");
        if (text.trim()) out.push({ kind: "reasoning", text: text });
      } else if (block.type === "tool_call") {
        flush();
        const call = block.call || {};
        let args = "";
        try {
          args = JSON.stringify(call.arguments === undefined ? {} : call.arguments);
        } catch (err) {
          args = "";
        }
        out.push({
          kind: "tool",
          title: String(call.name || "tool"),
          text: args.length > 200 ? args.slice(0, 200) + "…" : args
        });
      } else if (block.type === "tool_result") {
        flush();
        out.push({ kind: "tool", text: String(block.content || ""), ok: !!block.ok });
      }
    }
    flush();
    return out;
  }

  function escapeHtml(value) {
    return String(value == null ? "" : value)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function renderInlineMarkdown(raw) {
    const codeTokens = [];
    const withTokens = String(raw || "").replace(/`([^`\n]+)`/g, function (_m, code) {
      const idx = codeTokens.length;
      codeTokens.push('<code class="md-inline-code">' + escapeHtml(code) + "</code>");
      return "\u0000CODE" + idx + "\u0000";
    });
    let html = escapeHtml(withTokens);
    html = html.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, function (_m, label, url) {
      const decodedUrl = String(url || "").replace(/&amp;/g, "&");
      if (/^(https?:\/\/|mailto:)/i.test(decodedUrl)) {
        return '<a class="md-link" href="' + escapeHtml(decodedUrl) + '" target="_blank" rel="noopener noreferrer">' + label + "</a>";
      }
      return label;
    });
    html = html.replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>");
    html = html.replace(/\u0000CODE(\d+)\u0000/g, function (_m, idx) {
      return codeTokens[Number(idx)] || "";
    });
    return html;
  }

  function renderMarkdownBlock(container, text) {
    const lines = String(text || "").split("\n");
    let i = 0;
    let paraLines = [];

    function flushPara() {
      if (!paraLines.length) return;
      const p = document.createElement("p");
      p.className = "md-p";
      p.innerHTML = paraLines.map(renderInlineMarkdown).join("<br>");
      container.appendChild(p);
      paraLines = [];
    }

    while (i < lines.length) {
      const line = lines[i];
      const trimmed = line.trim();
      if (!trimmed) {
        flushPara();
        i += 1;
        continue;
      }
      const headingMatch = /^(#{1,6})\s+(.+)$/.exec(trimmed);
      if (headingMatch) {
        flushPara();
        const level = Math.min(6, headingMatch[1].length);
        const h = document.createElement("h" + level);
        h.className = "md-h md-h" + level;
        h.innerHTML = renderInlineMarkdown(headingMatch[2]);
        container.appendChild(h);
        i += 1;
        continue;
      }
      if (/^\s*[-*]\s+/.test(line)) {
        flushPara();
        const ul = document.createElement("ul");
        ul.className = "md-list";
        while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
          const li = document.createElement("li");
          li.innerHTML = renderInlineMarkdown(lines[i].replace(/^\s*[-*]\s+/, ""));
          ul.appendChild(li);
          i += 1;
        }
        container.appendChild(ul);
        continue;
      }
      if (/^\s*\d+\.\s+/.test(line)) {
        flushPara();
        const ol = document.createElement("ol");
        ol.className = "md-list";
        while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
          const li = document.createElement("li");
          li.innerHTML = renderInlineMarkdown(lines[i].replace(/^\s*\d+\.\s+/, ""));
          ol.appendChild(li);
          i += 1;
        }
        container.appendChild(ol);
        continue;
      }
      paraLines.push(line);
      i += 1;
    }
    flushPara();
  }

  function renderAssistantMarkdown(container, rawText) {
    const src = String(rawText || "");
    const fenceRe = /```([^\n`]*)\n([\s\S]*?)```/g;
    let lastIndex = 0;
    let match;
    while ((match = fenceRe.exec(src)) !== null) {
      if (match.index > lastIndex) {
        renderMarkdownBlock(container, src.slice(lastIndex, match.index));
      }
      const lang = String(match[1] || "").trim();
      const code = String(match[2] || "").replace(/\n$/, "");
      const wrap = makeNode("div", "md-code-wrap");
      const head = makeNode("div", "md-code-head");
      head.appendChild(makeNode("span", "md-code-lang", lang || "code"));
      const copyBtn = makeNode("button", "md-code-copy", "Copy");
      copyBtn.type = "button";
      copyBtn.addEventListener("click", function (event) {
        event.stopPropagation();
        KIT.copyText(code);
        copyBtn.textContent = "Copied";
        window.setTimeout(function () { copyBtn.textContent = "Copy"; }, 1400);
      });
      head.appendChild(copyBtn);
      wrap.appendChild(head);
      const pre = makeNode("pre", "md-code");
      const codeEl = makeNode("code", null, code);
      pre.appendChild(codeEl);
      wrap.appendChild(pre);
      container.appendChild(wrap);
      lastIndex = fenceRe.lastIndex;
    }
    if (lastIndex < src.length) {
      renderMarkdownBlock(container, src.slice(lastIndex));
    }
  }

  function messageNode(session, message, index) {
    const kind = message.kind || "assistant";

    if (kind === "user") {
      return makeNode("div", "msg-user", message.text || "");
    }

    if (kind === "reasoning") {
      const wrap = makeNode("div", "msg-reasoning");
      const key = message.streamKey || String(session.id || "") + ":" + String(index);
      const row = makeNode("button", "msg-reasoning-row");
      row.type = "button";
      row.appendChild(makeNode("span", null, "Thought"));
      const chev = makeNode("span", "reasoning-chev");
      chev.appendChild(icon("chevron-right", 11));
      row.appendChild(chev);
      const body = makeNode("div", "msg-reasoning-text", message.text || "");
      const open = !!expandedReasoning[key];
      row.classList.toggle("is-open", open);
      body.hidden = !open;
      row.addEventListener("click", function () {
        const next = !expandedReasoning[key];
        if (next) expandedReasoning[key] = true;
        else delete expandedReasoning[key];
        row.classList.toggle("is-open", next);
        body.hidden = !next;
      });
      wrap.appendChild(row);
      wrap.appendChild(body);
      return wrap;
    }

    if (kind === "tool") {
      const key = message.streamKey || String(session.id || "") + ":tool:" + String(index);
      const open = !!expandedTools[key];
      const statusCls = message.ok === true ? " is-ok" : message.ok === false ? " is-fail" : "";
      const card = makeNode("div", "msg-tool-card" + statusCls + (open ? " is-open" : ""));

      const head = makeNode("button", "msg-tool-head");
      head.type = "button";
      const status = makeNode("span", "msg-tool-status");
      if (message.ok === true) status.appendChild(icon("check", 11));
      else if (message.ok === false) status.appendChild(icon("x", 11));
      else status.appendChild(makeNode("span", "msg-tool-dot"));
      head.appendChild(status);

      head.appendChild(makeNode("span", "msg-tool-name", message.title || "Tool"));

      const text = String(message.text || "");
      const previewText = text.replace(/\s+/g, " ").trim();
      const preview = makeNode("span", "msg-tool-preview", previewText);
      head.appendChild(preview);

      const chev = makeNode("span", "msg-tool-chev");
      chev.appendChild(icon("chevron-right", 11));
      head.appendChild(chev);

      const body = makeNode("div", "msg-tool-body");
      body.hidden = !open;
      body.appendChild(makeNode("pre", "msg-tool-pre", text));

      head.addEventListener("click", function () {
        const next = !expandedTools[key];
        if (next) expandedTools[key] = true;
        else delete expandedTools[key];
        card.classList.toggle("is-open", next);
        body.hidden = !next;
      });

      card.appendChild(head);
      card.appendChild(body);
      return card;
    }

    const wrap = makeNode("div", "msg-assistant");
    const body = makeNode("div", "msg-assistant-body");
    const rawText = String(message.text || "");
    renderAssistantMarkdown(body, rawText);
    wrap.appendChild(body);

    const actions = makeNode("div", "msg-actions");
    const copyBtn = makeNode("button", "msg-action-btn");
    copyBtn.type = "button";
    copyBtn.title = "Copy message";
    copyBtn.appendChild(icon("copy", 12));
    const copyLabel = makeNode("span", null, "Copy");
    copyBtn.appendChild(copyLabel);
    copyBtn.addEventListener("click", function (event) {
      event.stopPropagation();
      KIT.copyText(rawText);
      copyLabel.textContent = "Copied";
      window.setTimeout(function () { copyLabel.textContent = "Copy"; }, 1400);
    });
    actions.appendChild(copyBtn);
    wrap.appendChild(actions);
    return wrap;
  }

  function pendingForSession(sessionId) {
    const approvals = [];
    const questions = [];
    Object.keys(state.pendingApprovals || {}).forEach(function (key) {
      const item = state.pendingApprovals[key];
      if (item && item.session === sessionId) approvals.push(item);
    });
    Object.keys(state.pendingQuestions || {}).forEach(function (key) {
      const item = state.pendingQuestions[key];
      if (item && item.session === sessionId) questions.push(item);
    });
    return { approvals: approvals, questions: questions };
  }

  function pendingButton(label, className, onClick) {
    const btn = makeNode("button", "mini-btn " + (className || ""));
    btn.type = "button";
    btn.textContent = label;
    btn.addEventListener("click", function (event) {
      if (event) {
        event.preventDefault();
        event.stopPropagation();
      }
      onClick();
    });
    return btn;
  }

  function buildApprovalCard(approval) {
    const card = makeNode("div", "approval-card");
    const head = makeNode("div", "approval-head");
    head.appendChild(makeNode("span", "approval-title", "Allow " + (approval.verb || "this action") + "?"));
    card.appendChild(head);
    if (approval.resource) {
      const resource = makeNode("div", "approval-resource-full", approval.resource);
      resource.title = approval.resource;
      card.appendChild(resource);
    }
    if (approval.reason) card.appendChild(makeNode("div", "approval-reason", approval.reason));
    if (approval.amendment) {
      card.appendChild(makeNode("div", "approval-amendment", "Amendment: " + approval.amendment));
    }
    const previewText = approvalPreviewText(approval.preview);
    if (previewText) {
      const pre = makeNode("pre", "preview-block", capText(previewText, 6000));
      if (previewText.length > 6000) pre.title = "Preview truncated";
      card.appendChild(pre);
    }
    const actions = makeNode("div", "row-actions");
    actions.appendChild(pendingButton("Allow once", "is-primary", function () { answerChatApproval(approval, true, false); }));
    if (approval.amendment) {
      actions.appendChild(pendingButton("Always allow", "", function () { answerChatApproval(approval, true, true); }));
    }
    actions.appendChild(pendingButton("Deny", "is-danger", function () { answerChatApproval(approval, false, false); }));
    card.appendChild(actions);
    return card;
  }

  function buildQuestionCard(question) {
    const card = makeNode("div", "question-card");
    const head = makeNode("div", "approval-head");
    head.appendChild(makeNode("span", "approval-title", "Question"));
    card.appendChild(head);
    card.appendChild(makeNode("div", "question-text", question.question || ""));
    if (question.choices && question.choices.length) {
      const choices = makeNode("div", "question-choices");
      question.choices.forEach(function (choice) {
        choices.appendChild(pendingButton(choice, "", function () { answerChatQuestion(question, choice); }));
      });
      card.appendChild(choices);
    }
    const row = makeNode("div", "question-answer-row");
    const input = makeNode("input", "ui-input");
    input.type = "text";
    input.placeholder = "Type an answer";
    input.autocomplete = "off";
    input.spellcheck = false;
    const submit = function () {
      const answer = String(input.value || "").trim();
      if (!answer) {
        input.focus();
        return;
      }
      answerChatQuestion(question, answer);
    };
    input.addEventListener("keydown", function (event) {
      if (event.key === "Enter") {
        event.preventDefault();
        submit();
      }
    });
    row.appendChild(input);
    row.appendChild(pendingButton("Send", "is-primary", submit));
    row.appendChild(pendingButton("Dismiss", "", function () { dismissChatQuestion(question); }));
    card.appendChild(row);
    return card;
  }

  function answerChatApproval(approval, allow, persist) {
    const saved = state.pendingApprovals[approval.approval];
    delete state.pendingApprovals[approval.approval];
    if (state.view === "chat") renderChat();
    invokeCore("answer_approval", {
      approval: approval.approval,
      allow: !!allow,
      persist: !!persist
    }).then(
      function () {
        refreshSessions();
        reloadActiveTranscript();
        refreshInboxModule();
      },
      function (err) {
        if (saved) state.pendingApprovals[saved.approval] = saved;
        if (state.view === "chat") renderChat();
        showError("Approval failed", err);
      }
    );
  }

  function answerChatQuestion(question, answer) {
    const saved = state.pendingQuestions[question.requestId];
    delete state.pendingQuestions[question.requestId];
    if (state.view === "chat") renderChat();
    invokeCore("answer_question", {
      requestId: question.requestId,
      answer: String(answer || "")
    }).then(
      function () {
        refreshSessions();
        reloadActiveTranscript();
        refreshInboxModule();
      },
      function (err) {
        if (saved) state.pendingQuestions[saved.requestId] = saved;
        if (state.view === "chat") renderChat();
        showError("Answer failed", err);
      }
    );
  }

  function dismissChatQuestion(question) {
    const saved = state.pendingQuestions[question.requestId];
    delete state.pendingQuestions[question.requestId];
    if (state.view === "chat") renderChat();
    invokeCore("dismiss_question", { requestId: question.requestId }).then(
      function () {
        refreshInboxModule();
      },
      function (err) {
        if (saved) state.pendingQuestions[saved.requestId] = saved;
        if (state.view === "chat") renderChat();
        showError("Dismiss failed", err);
      }
    );
  }

  function refreshInboxModule() {
    if (state.view !== "inbox") return;
    const mod = getModule("inbox");
    if (mod && typeof mod.refresh === "function") {
      try { mod.refresh(VK); return; } catch (err) { /* fall through to rerender */ }
    }
    refreshView();
  }

  function renderChat() {
    const session = activeSession();
    const messages = session && Array.isArray(session.messages) ? session.messages : [];
    el.chatScroll.textContent = "";

    if (!session) {
      el.chatScroll.appendChild(makeNode("div", "chat-empty", "Select or start a session."));
      return;
    }

    const pending = pendingForSession(session.id);
    const pendingCount = pending.approvals.length + pending.questions.length;

    if (messages.length === 0 && !state.busy && !state.streaming && !pendingCount) {
      el.chatScroll.appendChild(makeNode("div", "chat-empty", "Start a conversation"));
      return;
    }

    for (let i = 0; i < messages.length; i += 1) {
      el.chatScroll.appendChild(messageNode(session, messages[i], i));
    }

    if (state.streaming) {
      const base = messages.length;
      if (state.streaming.reasoning) {
        el.chatScroll.appendChild(
          messageNode(
            session,
            { kind: "reasoning", text: state.streaming.reasoning, streamKey: "stream:" + session.id },
            base
          )
        );
      }
      if (state.streaming.assistant) {
        el.chatScroll.appendChild(
          messageNode(session, { kind: "assistant", text: state.streaming.assistant }, base + 1)
        );
      }
    }

    if (state.busy) {
      const status = makeNode("div", "msg-status", state.toolStatus || "Working…");
      el.chatScroll.appendChild(status);
    }

    if (pendingCount) {
      const wrap = makeNode("div", "chat-pending");
      pending.approvals.forEach(function (approval) {
        wrap.appendChild(buildApprovalCard(approval));
      });
      pending.questions.forEach(function (question) {
        wrap.appendChild(buildQuestionCard(question));
      });
      el.chatScroll.appendChild(wrap);
    }
  }

  function filteredSessions() {
    const query = String(state.search || "").trim().toLowerCase();
    let list = state.sessions || [];
    if (state.sessionFilter === "pinned") {
      list = list.filter(function (s) { return isPinned(s.id); });
    } else if (state.sessionFilter === "running") {
      list = list.filter(function (s) { return String(s.status || "").toLowerCase() === "running"; });
    }
    if (!query) return list;
    return list.filter(function (session) {
      return String(session.title || "").toLowerCase().indexOf(query) !== -1;
    });
  }

  function findRow(sessionId) {
    const groups = [el.pinnedList, el.sessionList];
    for (let g = 0; g < groups.length; g += 1) {
      const rows = groups[g].children;
      for (let i = 0; i < rows.length; i += 1) {
        if (rows[i].getAttribute("data-session-id") === sessionId) return rows[i];
      }
    }
    return null;
  }

  function startRename(session, titleNode) {
    if (!titleNode || !titleNode.parentNode) return;
    const previous = session.title || "";
    const input = makeNode("input", "session-rename");
    input.type = "text";
    input.value = previous;
    input.spellcheck = false;
    input.autocomplete = "off";
    titleNode.replaceWith(input);
    input.focus();
    input.select();
    let finished = false;

    const finish = function (commit) {
      if (finished) return;
      finished = true;
      const next = input.value.trim();
      if (!commit || !next || next === previous) {
        renderAll();
        return;
      }
      session.title = next;
      renderAll();
      invokeCore("rename_session", { sessionId: session.id, title: next }).then(
        function (ok) {
          if (ok === false) {
            session.title = previous;
            renderAll();
          }
          refreshSessions();
        },
        function (err) {
          session.title = previous;
          renderAll();
          showError("Rename failed", err);
        }
      );
    };

    input.addEventListener("mousedown", function (event) { event.stopPropagation(); });
    input.addEventListener("click", function (event) { event.stopPropagation(); });
    input.addEventListener("dblclick", function (event) { event.stopPropagation(); });
    input.addEventListener("keydown", function (event) {
      event.stopPropagation();
      if (event.key === "Enter") { event.preventDefault(); finish(true); }
      else if (event.key === "Escape") { event.preventDefault(); finish(false); }
    });
    input.addEventListener("blur", function () { finish(true); });
  }

  function beginRename(sessionId) {
    const session = findSessionById(sessionId) || activeSession();
    if (!session || session.id !== sessionId) return;
    const row = findRow(sessionId);
    const titleNode = row ? row.querySelector(".session-title") : null;
    if (titleNode) startRename(session, titleNode);
  }

  function closeContextMenu() {
    if (activeCtxMenu && activeCtxMenu.parentNode) {
      activeCtxMenu.parentNode.removeChild(activeCtxMenu);
    }
    activeCtxMenu = null;
  }

  function exportSessionModal(session) {
    if (!session) return;
    invokeCore("export_session", { sessionId: session.id, format: "markdown" }).then(function (text) {
      if (KIT.openModal) {
        KIT.openModal({
          title: "Session export",
          sub: "Markdown export (copy it from here).",
          wide: true,
          render: function (node) { node.appendChild(KIT.codeBlock(String(text || ""))); },
          actions: [{ label: "Copy", primary: true, onClick: function (close) { KIT.copyText(String(text || "")); close(); } }, { label: "Close", onClick: function (close) { close(); } }]
        });
      }
    }, function (err) { showError("Export failed", err); });
  }

  function openSessionContextMenu(session, event) {
    event.preventDefault();
    event.stopPropagation();
    closeContextMenu();
    closePopovers();

    const menu = makeNode("div", "ctx-menu");
    const add = function (label, iconName, fn, danger) {
      const btn = makeNode("button", "ctx-item" + (danger ? " is-danger" : ""));
      btn.type = "button";
      btn.appendChild(icon(iconName, 13));
      btn.appendChild(makeNode("span", null, label));
      btn.addEventListener("click", function (e) {
        e.stopPropagation();
        closeContextMenu();
        fn();
      });
      menu.appendChild(btn);
    };

    add(isPinned(session.id) ? "Unpin" : "Pin", "pin", function () {
      togglePin(session.id);
    });
    add("Rename", "pencil", function () {
      beginRename(session.id);
    });
    add("Compact", "layers", function () {
      invokeCore("compact_session", { sessionId: session.id }).then(function () {
        showNotice("Session compacted", "Context was compacted.");
        if (state.activeSessionId === session.id) reloadActiveTranscript();
      }, function (err) { showError("Compact failed", err); });
    });
    add("Export", "file-text", function () {
      exportSessionModal(session);
    });
    add("Archive", "archive", function () {
      invokeCore("archive_session", { sessionId: session.id }).then(function () {
        showNotice("Session archived", session.title || session.id);
        closeTab(tabKeyFor("session", session.id));
        if (state.pins && typeof state.pins.delete === "function" && state.pins.delete(session.id)) {
          savePins(state.pins);
        }
        if (state.activeSessionId === session.id) {
          state.activeSessionId = null;
          state.view = "landing";
        }
        refreshSessions();
        renderAll();
      }, function (err) { showError("Archive failed", err); });
    });
    add("Copy ID", "copy", function () {
      KIT.copyText(session.id);
      showNotice("Copied", session.id);
    });
    add("Delete", "trash", function () {
      invokeCore("delete_session", { sessionId: session.id }).then(function () {
        showNotice("Session deleted", session.title || session.id);
        closeTab(tabKeyFor("session", session.id));
        if (state.pins && typeof state.pins.delete === "function" && state.pins.delete(session.id)) {
          savePins(state.pins);
        }
        if (state.activeSessionId === session.id) {
          state.activeSessionId = null;
          state.view = "landing";
        }
        refreshSessions();
        renderAll();
      }, function (err) { showError("Delete failed", err); });
    }, true);

    menu.style.left = "0px";
    menu.style.top = "0px";
    document.body.appendChild(menu);
    const rect = menu.getBoundingClientRect();
    const x = Math.min(event.clientX, Math.max(8, window.innerWidth - rect.width - 8));
    const y = Math.min(event.clientY, Math.max(8, window.innerHeight - rect.height - 8));
    menu.style.left = x + "px";
    menu.style.top = y + "px";
    activeCtxMenu = menu;
  }

  function sessionRow(session) {
    const row = makeNode("div", "session-row");
    row.setAttribute("data-session-id", session.id);
    row.setAttribute("tabindex", "0");
    row.setAttribute("role", "button");
    if (session.id === state.activeSessionId && state.view === "chat") {
      row.classList.add("is-selected");
    }
    row.appendChild(makeNode("span", "session-dot"));
    const title = makeNode("span", "session-title", session.title || "New session");
    row.appendChild(title);
    row.appendChild(makeNode("span", "session-age", session.age || ""));

    row.addEventListener("click", function (event) {
      if (event.shiftKey) {
        event.preventDefault();
        togglePin(session.id);
        return;
      }
      openSession(session.id);
    });

    row.addEventListener("contextmenu", function (event) {
      openSessionContextMenu(session, event);
    });

    row.addEventListener("keydown", function (event) {
      if (event.target !== row) return;
      if (event.key !== "Enter" && event.key !== " ") return;
      event.preventDefault();
      if (event.shiftKey) togglePin(session.id);
      else openSession(session.id);
    });

    title.addEventListener("dblclick", function (event) {
      event.preventDefault();
      event.stopPropagation();
      if (state.activeSessionId !== session.id || state.view !== "chat") {
        openSession(session.id);
      } else {
        beginRename(session.id);
      }
    });

    return row;
  }

  function groupCaption(label) {
    const cap = makeNode("div", "group-caption");
    cap.appendChild(makeNode("span", "caption-text", label));
    cap.appendChild(makeNode("span", "caption-line"));
    return cap;
  }

  function renderSessions() {
    const visible = filteredSessions();
    const pinned = visible.filter(function (session) { return isPinned(session.id); });
    const rest = visible.filter(function (session) { return !isPinned(session.id); });

    el.pinnedList.textContent = "";
    for (let i = 0; i < pinned.length; i += 1) {
      el.pinnedList.appendChild(sessionRow(pinned[i]));
    }

    el.pinEmpty.hidden = pinned.length > 0;

    const groups = ["today", "thisWeek", "thisMonth", "older"];
    const groupOrder = groups.slice();
    for (let u = 0; u < rest.length; u += 1) {
      if (groupOrder.indexOf(rest[u].group) === -1) groupOrder.push(rest[u].group);
    }

    el.sessionList.textContent = "";
    for (let g = 0; g < groupOrder.length; g += 1) {
      const group = groupOrder[g];
      const rows = rest.filter(function (session) { return session.group === group; });
      if (!rows.length) continue;
      if (group === "thisWeek") el.sessionList.appendChild(groupCaption("EARLIER THIS WEEK"));
      else if (group === "thisMonth") el.sessionList.appendChild(groupCaption("EARLIER THIS MONTH"));
      else if (group === "older") el.sessionList.appendChild(groupCaption("EARLIER"));
      else if (group !== "today") el.sessionList.appendChild(groupCaption(String(group).toUpperCase()));
      for (let r = 0; r < rows.length; r += 1) {
        el.sessionList.appendChild(sessionRow(rows[r]));
      }
    }
  }

  function formatUpdate(value) {
    if (typeof value !== "string" || !value) return "";
    if (value.charAt(0) === "(" && value.charAt(value.length - 1) === ")") return value;
    return "(" + value + ")";
  }

  function renderStatus() {
    if (el.stBackend) {
      if (state.v3Connected) {
        const baseBackend = state.backend && state.backend !== "Connecting" ? state.backend + " · V3" : "V3 Gateway";
        el.stBackend.textContent = baseBackend;
        el.stBackend.classList.add("is-v3");
        el.stBackend.title = "Connected to V3 Gateway (/v2/*)";
      } else {
        el.stBackend.textContent = state.backend || "";
        el.stBackend.classList.remove("is-v3");
        el.stBackend.title = "";
      }
    }
    el.stWorkspace.textContent = state.workspace || "";
    el.stMode.textContent = modeLabel(state.mode) || "";
    if (el.stWorkspace) {
      el.stWorkspace.title = "Click to switch workspace";
      el.stWorkspace.classList.add("is-clickable");
    }
    if (el.stModeBtn) {
      el.stModeBtn.title = "Permission mode" + (state.mode ? ": " + modeLabel(state.mode) : "");
    }
    el.stVersion.textContent = state.appVersion || "";
    const update = formatUpdate(state.appUpdate);
    el.stUpdate.textContent = update;
    el.stUpdate.hidden = !update;
    el.profileInitial.textContent = state.profileInitial || "V";
    if (el.stCache && el.stCacheItem) {
      el.stCache.textContent = state.cacheWarm ? "Cache warm" : "Cache cold";
      el.stCacheItem.classList.toggle("is-warm", !!state.cacheWarm);
    }
  }

  function renderModelMenu() {
    el.modelMenu.textContent = "";
    const models = (state.models || []).slice();
    if (state.model && models.indexOf(state.model) === -1) models.unshift(state.model);
    if (!models.length) {
      const empty = makeNode("div", "popover-empty", "No models reported yet");
      el.modelMenu.appendChild(empty);
      return;
    }
    for (let i = 0; i < models.length; i += 1) {
      const name = models[i];
      const item = makeNode("button", "popover-item" + (name === state.model ? " is-selected" : ""));
      item.type = "button";
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", name === state.model ? "true" : "false");
      item.title = name;
      item.appendChild(makeNode("span", "popover-item-name", name));
      if (name === state.model) {
        const check = makeNode("span", "popover-item-check");
        check.appendChild(icon("check", 12));
        item.appendChild(check);
      }
      item.addEventListener("click", function (event) { event.stopPropagation(); chooseModel(name); });
      el.modelMenu.appendChild(item);
    }
  }

  function renderReasonMenu() {
    el.reasonMenu.textContent = "";
    const options = state.reasoningOptions || [];
    for (let i = 0; i < options.length; i += 1) {
      const name = options[i];
      const item = makeNode("button", "popover-item" + (name === state.reasoning ? " is-selected" : ""));
      item.type = "button";
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", name === state.reasoning ? "true" : "false");
      item.appendChild(makeNode("span", "popover-item-name", name));
      if (name === state.reasoning) {
        const check = makeNode("span", "popover-item-check");
        check.appendChild(icon("check", 12));
        item.appendChild(check);
      }
      item.addEventListener("click", function (event) { event.stopPropagation(); chooseReasoning(name); });
      el.reasonMenu.appendChild(item);
    }
  }

  function renderModeMenu() {
    if (!el.modeMenu) return;
    el.modeMenu.textContent = "";
    const modes = state.allowedModes || [];
    if (!modes.length) {
      el.modeMenu.appendChild(makeNode("div", "popover-empty", "No permission modes reported"));
      return;
    }
    for (let i = 0; i < modes.length; i += 1) {
      const mode = String(modes[i]);
      const item = makeNode("button", "popover-item" + (mode === state.mode ? " is-selected" : ""));
      item.type = "button";
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", mode === state.mode ? "true" : "false");
      item.appendChild(makeNode("span", "popover-item-name", modeLabel(mode)));
      if (mode === state.mode) {
        const check = makeNode("span", "popover-item-check");
        check.appendChild(icon("check", 12));
        item.appendChild(check);
      }
      item.addEventListener("click", function (event) { event.stopPropagation(); chooseMode(mode); });
      el.modeMenu.appendChild(item);
    }
  }

  function renderModel() {
    el.modelLabel.textContent = state.model || "No model";
    el.modelBtn.title = state.model || "No model configured";
    el.reasonLabel.textContent = state.reasoning || "Off";
    renderModelMenu();
    renderReasonMenu();
    renderModeMenu();
  }

  function tabKeyFor(kind, id) {
    return String(kind || "session") + ":" + String(id || "new");
  }

  function ensureTab(kind, id, title) {
    const key = tabKeyFor(kind, id);
    let existing = null;
    for (let i = 0; i < state.openTabs.length; i += 1) {
      if (state.openTabs[i].key === key) {
        existing = state.openTabs[i];
        break;
      }
    }
    if (!existing) {
      existing = { key: key, kind: kind, id: id, title: title || "New session" };
      state.openTabs.push(existing);
    } else if (title) {
      existing.title = title;
    }
    state.activeTabKey = key;
    return existing;
  }

  function closeTab(key) {
    const idx = state.openTabs.findIndex(function (t) { return t.key === key; });
    if (idx === -1) return;
    state.openTabs.splice(idx, 1);
    if (state.activeTabKey === key) {
      const next = state.openTabs[Math.min(idx, state.openTabs.length - 1)] || null;
      if (next) {
        activateTab(next);
      } else {
        state.activeTabKey = null;
        state.activeSessionId = null;
        state.view = "landing";
        renderAll();
      }
    } else {
      renderTab();
    }
  }

  function activateTab(tab) {
    if (!tab) return;
    state.activeTabKey = tab.key;
    if (tab.kind === "session") {
      if (tab.id && tab.id !== "new") {
        openSession(tab.id);
      } else {
        newSession();
      }
      return;
    }
    openEntityTab(tab.kind, tab.id, tab.title);
  }

  function openEntityTab(kind, id, title) {
    ensureTab(kind, id, title || id);
    const key = tabKeyFor(kind, id);
    state.activeTabKey = key;
    if (kind === "bot" || kind === "hive" || kind === "agent") {
      const sessionMatch = (state.sessions || []).find(function (s) {
        return s.id === id || s.entityId === id;
      });
      if (sessionMatch) {
        openSession(sessionMatch.id);
        return;
      }
      if (kind === "bot") {
        invokeCore("bot_chat", { botId: id }).then(
          function (sid) {
            if (sid) openSession(String(sid));
            else setView("profiles");
          },
          function () { setView("profiles"); }
        );
        return;
      }
      setView("agents");
    }
  }

  function renderTab() {
    const session = activeSession();
    if (session && state.view === "chat") {
      ensureTab("session", session.id, session.title || "New session");
    }
    if (!el.tabStrip) return;
    el.tabStrip.textContent = "";
    const tabs = state.openTabs.length
      ? state.openTabs
      : [{ key: "session:new", kind: "session", id: "new", title: session ? (session.title || "New session") : "New session" }];

    for (let i = 0; i < tabs.length; i += 1) {
      const tab = tabs[i];
      const isActive = state.activeTabKey ? tab.key === state.activeTabKey : i === 0;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "session-tab" + (isActive ? " is-active" : "");
      btn.title = tab.title || "New session";

      const dot = makeNode("span", "tab-dot");
      dot.appendChild(icon("circle", 6));
      btn.appendChild(dot);

      const label = makeNode("span", "session-tab-label", String(tab.title || "New session").toUpperCase());
      btn.appendChild(label);

      if (tabs.length > 1 || tab.id !== "new") {
        const closeBtn = makeNode("span", "tab-close", "×");
        closeBtn.title = "Close tab";
        closeBtn.addEventListener("click", function (event) {
          event.stopPropagation();
          closeTab(tab.key);
        });
        btn.appendChild(closeBtn);
      }

      btn.addEventListener("click", function () {
        activateTab(tab);
      });
      btn.addEventListener("dblclick", function () {
        if (tab.kind === "session" && tab.id && tab.id !== "new") {
          beginRename(tab.id);
        }
      });

      el.tabStrip.appendChild(btn);
    }
  }

  function renderTabs() {
    const tabs = el.tabs.querySelectorAll(".sb-tab");
    Array.prototype.forEach.call(tabs, function (tab) {
      tab.classList.toggle("is-active", tab.getAttribute("data-tab") === state.tab);
    });
    el.sbSessions.hidden = state.tab !== "sessions";
    el.sbBots.hidden = state.tab !== "bots";
    if (state.tab === "bots" && state.bots === null && !state.botsLoading) {
      loadBots();
    }
  }

  function renderSidebar() {
    el.sidebar.classList.toggle("is-collapsed", !state.sidebarOpen);
    el.app.classList.toggle("sidebar-collapsed", !state.sidebarOpen);
  }

  function normalizeView(name) {
    const v = String(name || "landing").trim().toLowerCase();
    if (v === "scheduled") return "cron";
    if (v === "import") return "session-import";
    if (v === "chat/new" || v === "new") return "chat";
    return v;
  }

  function isChatView(name) {
    const v = normalizeView(name);
    return v === "landing" || v === "chat";
  }

  function getModule(name) {
    const key = normalizeView(name);
    return window.VK_MODULES[key] || null;
  }

  function renderNavCurrent() {
    const current = normalizeView(state.view);
    const rows = el.nav.querySelectorAll(".nav-row");
    Array.prototype.forEach.call(rows, function (row) {
      const view = normalizeView(row.getAttribute("data-view"));
      row.classList.toggle("is-current", !!view && !isChatView(current) && current === view);
    });
  }

  function renderNotice() {
    const notice = state.notice;
    if (!notice) {
      el.notice.classList.add("hidden");
      el.noticeTitle.textContent = "";
      el.noticeText.textContent = "";
      return;
    }
    el.noticeTitle.textContent = notice.title || "Notice";
    el.noticeText.textContent = notice.text ? " " + notice.text : "";
    el.noticeTitle.title = notice.text || "";
    el.notice.classList.remove("hidden");
  }

  function insertAtPath(relPath) {
    if (!el.msgInput || !relPath) return;
    const mention = "@" + relPath;
    const cur = String(el.msgInput.value || "");
    const sep = cur && !/\s$/.test(cur) ? " " : "";
    el.msgInput.value = cur + sep + mention + " ";
    el.msgInput.dispatchEvent(new Event("input", { bubbles: true }));
    el.msgInput.focus();
    if (KIT.toast) KIT.toast("Inserted " + mention, { kind: "info" });
  }

  function openWorkspaceFileModal(relPath) {
    if (!relPath) return;
    invokeCore("workspace_read_file", { relPath: relPath }).then(function (text) {
      if (KIT.openModal) {
        KIT.openModal({
          title: relPath,
          sub: "Workspace file preview (max 64 KB)",
          wide: true,
          render: function (node) {
            node.appendChild(KIT.codeBlock(String(text || "")));
          },
          actions: [
            { label: "+ @path", onClick: function (close) { insertAtPath(relPath); close(); } },
            { label: "Copy", primary: true, onClick: function (close) { KIT.copyText(String(text || "")); close(); } },
            { label: "Close", onClick: function (close) { close(); } }
          ]
        });
      }
    }, function (err) {
      showError("Cannot read file", err);
    });
  }

  function loadRightPanelFiles(subdir, force) {
    const target = subdir || "";
    if (state.rpFilesLoading && !force) return;
    if (!force && state.rpFilesLoadedDir === target) return;
    state.rpFilesDir = target;
    state.rpFilesLoading = true;
    state.rpFilesError = "";
    renderRightPanel();
    invokeCore("workspace_files", { subdir: target || null }).then(function (entries) {
      state.rpFilesLoading = false;
      state.rpFilesLoadedDir = target;
      state.rpFilesEntries = Array.isArray(entries) ? entries : [];
      renderRightPanel();
    }, function (err) {
      state.rpFilesLoading = false;
      state.rpFilesLoadedDir = target;
      state.rpFilesEntries = [];
      state.rpFilesError = errorText(err);
      renderRightPanel();
    });
  }

  function loadRightPanelReview(force) {
    if (state.rpReviewLoading && !force) return;
    if (!force && state.rpReviewLoaded) return;
    state.rpReviewLoading = true;
    state.rpReviewError = "";
    renderRightPanel();
    invokeCore("workspace_git_review").then(function (review) {
      state.rpReviewLoading = false;
      state.rpReviewLoaded = true;
      state.rpReview = review || null;
      renderRightPanel();
    }, function (err) {
      state.rpReviewLoading = false;
      state.rpReviewLoaded = true;
      state.rpReview = null;
      state.rpReviewError = errorText(err);
      renderRightPanel();
    });
  }

  function runRightPanelCommand(rawCmd) {
    const cmd = String(rawCmd != null ? rawCmd : state.rpTermCmd || "").trim();
    if (!cmd || state.rpTermRunning) return;
    state.rpTermCmd = cmd;
    state.rpTermRunning = true;
    renderRightPanel();
    invokeCore("workspace_run_shell", { command: cmd }).then(function (res) {
      state.rpTermRunning = false;
      state.rpTermHistory.push({
        cmd: cmd,
        exitCode: res && typeof res.exitCode === "number" ? res.exitCode : (res && typeof res.code === "number" ? res.code : 0),
        stdout: res && res.stdout ? String(res.stdout) : "",
        stderr: res && res.stderr ? String(res.stderr) : "",
        timedOut: !!(res && res.timedOut),
        error: ""
      });
      if (state.rpTermHistory.length > 30) {
        state.rpTermHistory.shift();
      }
      renderRightPanel();
    }, function (err) {
      state.rpTermRunning = false;
      state.rpTermHistory.push({
        cmd: cmd,
        exitCode: -1,
        stdout: "",
        stderr: "",
        timedOut: false,
        error: errorText(err)
      });
      if (state.rpTermHistory.length > 30) {
        state.rpTermHistory.shift();
      }
      renderRightPanel();
    });
  }

  function openSwitchWorkspaceModal() {
    if (!KIT.openModal) return;
    KIT.openModal({
      title: "Switch workspace",
      sub: "Enter a local directory path to use for Files, Review, and Terminal.",
      render: function (node, close) {
        const f = KIT.field({
          label: "Workspace path",
          placeholder: "/path/to/workspace",
          value: state.workspace || ""
        });
        node.appendChild(f.wrap);
        const bar = makeNode("div", "modal-inline-actions");
        bar.appendChild(KIT.button("Switch", {
          primary: true,
          onClick: function () {
            const nextPath = f.value.trim();
            if (!nextPath) return;
            invokeCore("set_workspace", { path: nextPath }).then(function (canonical) {
              state.workspace = canonical || nextPath;
              state.rpFilesDir = "";
              state.rpFilesLoadedDir = null;
              state.rpFilesEntries = [];
              state.rpFilesError = "";
              state.rpReview = null;
              state.rpReviewLoaded = false;
              state.rpReviewError = "";
              renderStatus();
              if (state.rightPanelOpen && state.rightTab === "files") {
                loadRightPanelFiles("", true);
              } else if (state.rightPanelOpen && state.rightTab === "review") {
                loadRightPanelReview(true);
              } else {
                renderRightPanel();
              }
              close();
              showNotice("Workspace switched", state.workspace);
            }, function (err) {
              showError("Switch workspace failed", err);
            });
          }
        }));
        bar.appendChild(KIT.button("Cancel", {
          onClick: function () { close(); }
        }));
        node.appendChild(bar);
      }
    });
  }

  function formatFileSize(bytes) {
    const n = Number(bytes) || 0;
    if (n < 1024) return n + " B";
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + " KB";
    return (n / (1024 * 1024)).toFixed(1) + " MB";
  }

  function renderRightPanel() {
    el.rightPanel.hidden = !state.rightPanelOpen;
    if (el.sideRail) el.sideRail.hidden = !!state.rightPanelOpen;
    if (state.rightTab === "terminal") {
      const activeTerm = el.rpBody.querySelector(".rp-term-input");
      if (activeTerm && document.activeElement === activeTerm) {
        return;
      }
    }
    el.rpBody.textContent = "";

    const tabBar = makeNode("div", "rp-tabs");
    const tabs = [
      { id: "live", label: "LIVE" },
      { id: "files", label: "FILES" },
      { id: "review", label: "REVIEW" },
      { id: "terminal", label: "TERMINAL" }
    ];
    for (let t = 0; t < tabs.length; t += 1) {
      const def = tabs[t];
      const btn = makeNode("button", "rp-tab" + (state.rightTab === def.id ? " is-active" : ""), def.label);
      btn.type = "button";
      btn.addEventListener("click", function () {
        state.rightTab = def.id;
        if (def.id === "files" && state.rpFilesLoadedDir === null) {
          loadRightPanelFiles(state.rpFilesDir, false);
        } else if (def.id === "review" && !state.rpReviewLoaded) {
          loadRightPanelReview(false);
        } else {
          renderRightPanel();
        }
      });
      tabBar.appendChild(btn);
    }
    el.rpBody.appendChild(tabBar);

    if (state.rightTab === "files") {
      syncSpinnerTimer();
      const bar = makeNode("div", "rp-toolbar");
      const crumbs = makeNode("span", "rp-crumb", state.rpFilesDir ? state.rpFilesDir : "/");
      crumbs.title = state.rpFilesDir || "/";
      bar.appendChild(crumbs);
      const actions = makeNode("div", "rp-toolbar-actions");
      if (state.rpFilesDir) {
        const upBtn = makeNode("button", "rp-mini-btn", "..");
        upBtn.type = "button";
        upBtn.title = "Parent directory";
        upBtn.addEventListener("click", function () {
          const parts = state.rpFilesDir.split("/").filter(Boolean);
          parts.pop();
          loadRightPanelFiles(parts.join("/"), true);
        });
        actions.appendChild(upBtn);
      }
      const refBtn = makeNode("button", "rp-mini-btn", "↻");
      refBtn.type = "button";
      refBtn.title = "Refresh files";
      refBtn.addEventListener("click", function () {
        loadRightPanelFiles(state.rpFilesDir, true);
      });
      actions.appendChild(refBtn);
      bar.appendChild(actions);
      el.rpBody.appendChild(bar);

      if (state.rpFilesLoading) {
        el.rpBody.appendChild(makeNode("div", "rp-empty", "Loading files…"));
        return;
      }
      if (state.rpFilesError) {
        el.rpBody.appendChild(makeNode("div", "rp-empty rp-error", state.rpFilesError));
        return;
      }
      if (!state.rpFilesEntries.length) {
        el.rpBody.appendChild(makeNode("div", "rp-empty", "Empty directory"));
        return;
      }

      const list = makeNode("div", "rp-file-list");
      for (let i = 0; i < state.rpFilesEntries.length; i += 1) {
        const entry = state.rpFilesEntries[i];
        const row = makeNode("div", "rp-file-row");
        const mainBtn = makeNode("button", "rp-file-main");
        mainBtn.type = "button";
        mainBtn.title = entry.path;
        mainBtn.appendChild(makeNode("span", "rp-file-kind", entry.isDir ? "▸" : "•"));
        mainBtn.appendChild(makeNode("span", "rp-file-name" + (entry.isDir ? " is-dir" : ""), entry.name));
        if (!entry.isDir) {
          mainBtn.appendChild(makeNode("span", "rp-file-size", formatFileSize(entry.size)));
        }
        mainBtn.addEventListener("click", function () {
          if (entry.isDir) {
            loadRightPanelFiles(entry.path, true);
          } else {
            openWorkspaceFileModal(entry.path);
          }
        });
        row.appendChild(mainBtn);

        const atBtn = makeNode("button", "rp-mini-btn rp-at-btn", "+@");
        atBtn.type = "button";
        atBtn.title = "Insert @" + entry.path + " into prompt";
        atBtn.addEventListener("click", function (ev) {
          ev.stopPropagation();
          insertAtPath(entry.path);
        });
        row.appendChild(atBtn);
        list.appendChild(row);
      }
      el.rpBody.appendChild(list);
      return;
    }

    if (state.rightTab === "review") {
      syncSpinnerTimer();
      const bar = makeNode("div", "rp-toolbar");
      const rev = state.rpReview;
      const revEntries = rev ? (Array.isArray(rev.entries) ? rev.entries : (Array.isArray(rev.files) ? rev.files : [])) : [];
      const revDirty = rev ? (typeof rev.dirty === "boolean" ? rev.dirty : (typeof rev.clean === "boolean" ? !rev.clean : revEntries.length > 0)) : false;
      const revDiff = rev ? (rev.diffStat || rev.diff || "") : "";
      const branchLabel = rev && rev.branch ? rev.branch : "git";
      bar.appendChild(makeNode("span", "rp-branch-pill", branchLabel));
      const actions = makeNode("div", "rp-toolbar-actions");
      if (rev) {
        actions.appendChild(makeNode("span", "rp-dirty-pill " + (revDirty ? "is-dirty" : "is-clean"), revDirty ? "dirty" : "clean"));
      }
      const refBtn = makeNode("button", "rp-mini-btn", "↻");
      refBtn.type = "button";
      refBtn.title = "Refresh git review";
      refBtn.addEventListener("click", function () {
        loadRightPanelReview(true);
      });
      actions.appendChild(refBtn);
      bar.appendChild(actions);
      el.rpBody.appendChild(bar);

      if (state.rpReviewLoading) {
        el.rpBody.appendChild(makeNode("div", "rp-empty", "Checking git status…"));
        return;
      }
      if (state.rpReviewError) {
        el.rpBody.appendChild(makeNode("div", "rp-empty rp-error", state.rpReviewError));
        return;
      }
      if (!rev) {
        el.rpBody.appendChild(makeNode("div", "rp-empty", "No git status loaded"));
        return;
      }
      if (!revEntries.length) {
        el.rpBody.appendChild(makeNode("div", "rp-empty", "Working tree clean"));
      } else {
        const list = makeNode("div", "rp-file-list");
        for (let i = 0; i < revEntries.length; i += 1) {
          const item = revEntries[i];
          const row = makeNode("div", "rp-file-row");
          const mainBtn = makeNode("button", "rp-file-main");
          mainBtn.type = "button";
          mainBtn.title = item.path;
          mainBtn.appendChild(makeNode("span", "rp-git-status", item.status || "?"));
          mainBtn.appendChild(makeNode("span", "rp-file-name", item.path));
          mainBtn.addEventListener("click", function () {
            if (String(item.status || "").indexOf("D") === -1) {
              openWorkspaceFileModal(item.path);
            }
          });
          row.appendChild(mainBtn);

          const atBtn = makeNode("button", "rp-mini-btn rp-at-btn", "+@");
          atBtn.type = "button";
          atBtn.title = "Insert @" + item.path + " into prompt";
          atBtn.addEventListener("click", function (ev) {
            ev.stopPropagation();
            insertAtPath(item.path);
          });
          row.appendChild(atBtn);
          list.appendChild(row);
        }
        el.rpBody.appendChild(list);
      }
      if (revDiff) {
        const sec = makeNode("div", "rp-section");
        sec.appendChild(makeNode("div", "rp-section-head", "DIFF STAT"));
        sec.appendChild(makeNode("pre", "rp-diff-stat", revDiff));
        el.rpBody.appendChild(sec);
      }
      return;
    }

    if (state.rightTab === "terminal") {
      syncSpinnerTimer();
      const presetsBar = makeNode("div", "rp-term-presets");
      const presets = ["git status", "cargo test", "ls -la"];
      for (let i = 0; i < presets.length; i += 1) {
        const cmd = presets[i];
        const pBtn = makeNode("button", "rp-mini-btn", cmd);
        pBtn.type = "button";
        pBtn.disabled = state.rpTermRunning;
        pBtn.addEventListener("click", function () {
          runRightPanelCommand(cmd);
        });
        presetsBar.appendChild(pBtn);
      }
      if (state.rpTermHistory.length) {
        const clrBtn = makeNode("button", "rp-mini-btn rp-term-clear", "Clear");
        clrBtn.type = "button";
        clrBtn.disabled = state.rpTermRunning;
        clrBtn.addEventListener("click", function () {
          state.rpTermHistory = [];
          renderRightPanel();
        });
        presetsBar.appendChild(clrBtn);
      }
      el.rpBody.appendChild(presetsBar);

      const form = makeNode("div", "rp-term-form");
      const input = makeNode("input", "rp-term-input");
      input.type = "text";
      input.placeholder = "Run shell command...";
      input.value = state.rpTermCmd || "";
      input.disabled = state.rpTermRunning;
      input.addEventListener("input", function () {
        state.rpTermCmd = input.value;
      });
      input.addEventListener("keydown", function (ev) {
        if (ev.key === "Enter") {
          ev.preventDefault();
          runRightPanelCommand(input.value);
        }
      });
      form.appendChild(input);

      const runBtn = makeNode("button", "rp-mini-btn rp-term-run", state.rpTermRunning ? "…" : "Run");
      runBtn.type = "button";
      runBtn.disabled = state.rpTermRunning;
      runBtn.addEventListener("click", function () {
        runRightPanelCommand(input.value);
      });
      form.appendChild(runBtn);
      el.rpBody.appendChild(form);

      const historyEl = makeNode("div", "rp-term-history");
      if (!state.rpTermHistory.length) {
        historyEl.appendChild(makeNode("div", "rp-empty", "Run a command in the active workspace."));
      } else {
        for (let i = 0; i < state.rpTermHistory.length; i += 1) {
          const item = state.rpTermHistory[i];
          const card = makeNode("div", "rp-term-entry");
          const head = makeNode("div", "rp-term-entry-head");
          head.appendChild(makeNode("span", "rp-term-cmd", "$ " + item.cmd));
          const ok = !item.error && !item.timedOut && item.exitCode === 0;
          const badgeText = item.error ? "error" : (item.timedOut ? "timeout" : ("exit " + item.exitCode));
          head.appendChild(makeNode("span", "rp-term-exit " + (ok ? "is-ok" : "is-fail"), badgeText));
          card.appendChild(head);
          if (item.error) {
            card.appendChild(makeNode("pre", "rp-term-stderr", item.error));
          }
          if (item.stdout) {
            card.appendChild(makeNode("pre", "rp-term-stdout", item.stdout));
          }
          if (item.stderr) {
            card.appendChild(makeNode("pre", "rp-term-stderr", item.stderr));
          }
          if (!item.error && !item.stdout && !item.stderr) {
            card.appendChild(makeNode("div", "rp-term-noout", "(no output)"));
          }
          historyEl.appendChild(card);
        }
      }
      el.rpBody.appendChild(historyEl);
      historyEl.scrollTop = historyEl.scrollHeight;
      return;
    }

    const agents = Array.isArray(state.agents) ? state.agents : [];
    const bots = Array.isArray(state.bots) ? state.bots : [];
    const hives = Array.isArray(state.hives) ? state.hives : [];

    if (agents.length) {
      const sec = makeNode("div", "rp-section");
      sec.appendChild(makeNode("div", "rp-section-head", "AGENTS"));
      for (let i = 0; i < agents.length; i += 1) {
        const ag = agents[i];
        const act = ag.activity || ag.status || "standby";
        const spinning = isActiveStateName(act);
        const row = makeNode("button", "rp-entity-row" + (state.activeTabKey === tabKeyFor("agent", ag.id || ag.name) ? " is-selected" : ""));
        row.type = "button";
        const top = makeNode("div", "rp-entity-top");
        const left = makeNode("div", "rp-entity-left");
        const sp = makeNode("span", "claude-spinner", spinning ? SPINNER_FRAMES[state.spinnerFrame] : "");
        if (spinning) sp.setAttribute("data-spinning", "true");
        left.appendChild(sp);
        left.appendChild(makeNode("span", "rp-entity-name", ag.name || ag.id || "agent"));
        top.appendChild(left);
        row.appendChild(top);
        row.appendChild(makeNode("div", "rp-entity-activity", "-> " + act));
        row.addEventListener("click", function () {
          openEntityTab("agent", ag.id || ag.name, ag.name || ag.id);
        });
        sec.appendChild(row);
      }
      el.rpBody.appendChild(sec);
    }

    if (bots.length) {
      const sec = makeNode("div", "rp-section");
      sec.appendChild(makeNode("div", "rp-section-head", "BOTS"));
      for (let i = 0; i < bots.length; i += 1) {
        const bot = bots[i];
        const act = bot.activity || bot.status || "standby";
        const spinning = isActiveStateName(act);
        const row = makeNode("button", "rp-entity-row" + (state.activeTabKey === tabKeyFor("bot", bot.id || bot.name) ? " is-selected" : ""));
        row.type = "button";
        const top = makeNode("div", "rp-entity-top");
        const left = makeNode("div", "rp-entity-left");
        const sp = makeNode("span", "claude-spinner", spinning ? SPINNER_FRAMES[state.spinnerFrame] : "");
        if (spinning) sp.setAttribute("data-spinning", "true");
        left.appendChild(sp);
        left.appendChild(makeNode("span", "rp-entity-name", bot.name || bot.id || "bot"));
        top.appendChild(left);
        row.appendChild(top);
        row.appendChild(makeNode("div", "rp-entity-activity", "-> " + act));
        row.addEventListener("click", function () {
          openEntityTab("bot", bot.id || bot.name, bot.name || bot.id);
        });
        sec.appendChild(row);
      }
      el.rpBody.appendChild(sec);
    }

    if (hives.length) {
      const sec = makeNode("div", "rp-section");
      sec.appendChild(makeNode("div", "rp-section-head", "HIVES"));
      for (let i = 0; i < hives.length; i += 1) {
        const hive = hives[i];
        const row = makeNode("button", "rp-entity-row" + (state.activeTabKey === tabKeyFor("hive", hive.id || hive.name) ? " is-selected" : ""));
        row.type = "button";
        const top = makeNode("div", "rp-entity-top");
        const left = makeNode("div", "rp-entity-left");
        left.appendChild(makeNode("span", "rp-entity-name", hive.name || hive.id || "hive"));
        top.appendChild(left);
        if (hive.active) {
          const plasma = makeNode("span", "hive-plasma");
          plasma.setAttribute("aria-label", "Active hive");
          for (let s = 0; s < 5; s += 1) {
            plasma.appendChild(makeNode("span", "hive-plasma-seg"));
          }
          top.appendChild(plasma);
        }
        row.appendChild(top);
        row.addEventListener("click", function () {
          openEntityTab("hive", hive.id || hive.name, hive.name || hive.id);
        });
        sec.appendChild(row);
      }
      el.rpBody.appendChild(sec);
    }

    syncSpinnerTimer();

    const detailsSec = makeNode("div", "rp-section");
    detailsSec.appendChild(makeNode("div", "rp-section-head", "DETAILS"));
    const session = activeSession();
    const rows = [];
    if (session) {
      rows.push(["Session", session.title || "New session"]);
      rows.push(["Status", session.status || "idle"]);
      rows.push(["Loaded messages", String(session.messageCount || 0)]);
      rows.push(["Model", session.model || state.model || ""]);
    }
    rows.push(["Selected model", state.model || ""]);
    rows.push(["Reasoning", state.reasoning || ""]);
    rows.push(["Permission mode", modeLabel(state.mode) || ""]);
    rows.push(["Workspace", state.workspace || ""]);
    rows.push(["Backend", state.backend || ""]);
    rows.push(["Version", state.appVersion || ""]);
    for (let i = 0; i < rows.length; i += 1) {
      const row = makeNode("div", "rp-row");
      row.appendChild(makeNode("span", "rp-key", rows[i][0]));
      row.appendChild(makeNode("span", "rp-val", rows[i][1]));
      detailsSec.appendChild(row);
    }
    el.rpBody.appendChild(detailsSec);
  }

  function viewHeadDefault(iconName, title, sub) {
    if (KIT.viewHead) return KIT.viewHead(iconName, title, sub);
    const frag = document.createDocumentFragment();
    const head = makeNode("div", "view-head");
    const ic = icon(iconName, 18);
    ic.classList.add("view-icon");
    head.appendChild(ic);
    head.appendChild(makeNode("h1", "view-title", title));
    frag.appendChild(head);
    if (sub) frag.appendChild(makeNode("p", "view-sub", sub));
    return frag;
  }

  function renderView(name) {
    const key = normalizeView(name);
    const mod = getModule(key);
    el.viewPanel.textContent = "";
    const iconName = (mod && mod.icon) || "shapes";
    const title = (mod && mod.title) || key;
    const sub = (mod && mod.sub) || "";
    const headWrap = makeNode("div", "view-head-wrap");
    const headMain = makeNode("div", "view-head-main");
    headMain.appendChild(viewHeadDefault(iconName, title, sub));
    headWrap.appendChild(headMain);
    const actions = makeNode("div", "view-actions");
    if (mod && typeof mod.actions === "function") {
      try {
        const built = mod.actions(VK);
        if (Array.isArray(built)) built.forEach(function (n) { if (n) actions.appendChild(n); });
        else if (built) actions.appendChild(built);
      } catch (err) {
        console.error("view actions failed", key, err);
      }
    }
    if (actions.childNodes.length) headWrap.appendChild(actions);
    el.viewPanel.appendChild(headWrap);

    if (!mod || typeof mod.build !== "function") {
      el.viewPanel.appendChild(KIT.emptyState ? KIT.emptyState("shapes", "View not available", "No module is registered for " + key + ".") : makeNode("div", "empty-state", "View not available: " + key));
      return;
    }
    try {
      const body = mod.build(VK);
      if (body instanceof Node) el.viewPanel.appendChild(body);
      else if (Array.isArray(body)) body.forEach(function (n) { if (n) el.viewPanel.appendChild(n); });
      else if (body !== null && body !== undefined) el.viewPanel.appendChild(makeNode("div", "view-error", String(body)));
    } catch (err) {
      console.error("view build failed", key, err);
      el.viewPanel.appendChild(makeNode("p", "view-error", "This view failed to render: " + errorText(err)));
    }
  }

  function renderStage() {
    if (state.view === "chat" && !activeSession()) state.view = "landing";
    state.view = normalizeView(state.view);
    const isLanding = state.view === "landing";
    const isChat = state.view === "chat";
    const isView = !isLanding && !isChat;
    el.landingView.hidden = !isLanding;
    el.chatView.hidden = !isChat;
    el.viewPanel.hidden = !isView;
    el.composerShell.hidden = isView;
    if (isChat) {
      renderChat();
    } else if (isView) {
      if (state.viewDirty || state.renderedView !== state.view) {
        renderView(state.view);
        state.renderedView = state.view;
        state.viewDirty = false;
      }
    }
  }

  function refreshView() {
    state.viewDirty = true;
    if (!isChatView(state.view)) {
      renderStage();
    }
  }

  const BOT_AVATAR_TONES = ["purple", "blue", "teal", "amber"];

  function botAge(ms) {
    const created = Number(ms);
    if (!created || !isFinite(created)) return "";
    const diff = Date.now() - created;
    if (diff < 0) return "now";
    const sec = Math.floor(diff / 1000);
    if (sec < 60) return "now";
    const min = Math.floor(sec / 60);
    if (min < 60) return min + "m";
    const hr = Math.floor(min / 60);
    if (hr < 24) return hr + "h";
    const day = Math.floor(hr / 24);
    if (day < 30) return day + "d";
    const month = Math.floor(day / 30);
    if (month < 12) return month + "mo";
    return Math.floor(day / 365) + "y";
  }

  function botPreview(bot) {
    const candidates = [bot.task, bot.description, bot.role, bot.stateLabel];
    for (let i = 0; i < candidates.length; i += 1) {
      const text = String(candidates[i] === undefined || candidates[i] === null ? "" : candidates[i]).trim();
      if (text) return text;
    }
    return "";
  }

  function botStateTone(stateName, stateLabel) {
    const raw = String(stateName || stateLabel || "").toLowerCase();
    if (raw.indexOf("work") !== -1 || raw.indexOf("run") !== -1 || raw.indexOf("busy") !== -1 || raw.indexOf("active") !== -1) return "working";
    if (raw.indexOf("error") !== -1 || raw.indexOf("fail") !== -1 || raw.indexOf("offline") !== -1) return "error";
    if (raw.indexOf("wait") !== -1 || raw.indexOf("block") !== -1 || raw.indexOf("approval") !== -1) return "waiting";
    return "idle";
  }

  function renderBots() {
    const host = el.sbBotsList || el.sbBots;
    if (!host) return;
    host.textContent = "";
    if (state.botsLoading) {
      host.appendChild(makeNode("div", "sb-empty", "Loading bots…"));
      return;
    }
    const list = state.bots || [];
    if (!list.length) {
      host.appendChild(makeNode("div", "sb-empty", "No bots."));
      return;
    }
    for (let i = 0; i < list.length; i += 1) {
      const bot = list[i] || {};
      const name = bot.name || bot.id || "Bot";
      const selected = !!(bot.session && bot.session === state.activeSessionId && state.view === "chat");
      const card = makeNode("div", "bot-card" + (selected ? " is-selected" : ""));
      card.setAttribute("tabindex", "0");
      card.setAttribute("role", "button");
      card.setAttribute("data-bot-id", bot.id || "");

      const tone = BOT_AVATAR_TONES[i % BOT_AVATAR_TONES.length];
      const avatar = makeNode("div", "bot-avatar bot-avatar-" + tone);
      const initial = makeNode("span", "bot-avatar-initial", name.charAt(0).toUpperCase());
      const img = document.createElement("img");
      img.className = "bot-avatar-img";
      img.src = "assets/figma-agent-robot.svg";
      img.alt = "";
      img.draggable = false;
      initial.hidden = true;
      img.addEventListener("error", function () {
        img.hidden = true;
        initial.hidden = false;
      });
      avatar.appendChild(img);
      avatar.appendChild(initial);
      card.appendChild(avatar);

      const main = makeNode("div", "bot-main");
      const top = makeNode("div", "bot-top");
      const dot = makeNode("span", "bot-status-dot is-" + botStateTone(bot.state, bot.stateLabel));
      dot.title = bot.stateLabel || bot.state || "";
      top.appendChild(dot);
      top.appendChild(makeNode("span", "bot-name", name));
      const age = botAge(bot.createdMs);
      const ageNode = makeNode("span", "bot-age", age);
      if (bot.createdMs) ageNode.title = new Date(Number(bot.createdMs)).toLocaleString();
      top.appendChild(ageNode);
      main.appendChild(top);

      const preview = botPreview(bot);
      main.appendChild(makeNode("div", "bot-sub", preview));
      card.appendChild(main);

      const titleBits = [];
      if (bot.role) titleBits.push(bot.role);
      if (bot.task) titleBits.push(bot.task);
      else if (bot.description) titleBits.push(bot.description);
      if (bot.stateLabel) titleBits.push(bot.stateLabel);
      card.title = titleBits.join(" — ");

      const open = function () {
        if (bot.session) {
          openSession(bot.session);
          return;
        }
        if (!bot.id) {
          showNotice("Bot", name + " has no chat session yet.");
          return;
        }
        invokeCore("bot_chat", { botId: bot.id }).then(
          function (sessionId) {
            if (sessionId) {
              bot.session = sessionId;
              refreshSessions().then(function () {
                openSession(sessionId);
              });
            } else {
              showNotice("Bot", name + " has no chat session yet.");
            }
          },
          function (err) {
            showError("Bot chat failed", err);
          }
        );
      };
      card.addEventListener("click", open);
      card.addEventListener("keydown", function (event) {
        if (event.target !== card) return;
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        open();
      });
      host.appendChild(card);
    }
  }

  function syncSendAndThemeButtons() {
    if (el.btnSend) {
      el.btnSend.classList.toggle("is-busy", !!state.busy);
      el.btnSend.title = state.busy ? "Stop generation (Esc)" : "Send (Enter)";
      el.btnSend.setAttribute("aria-label", state.busy ? "Stop generation" : "Send");
      el.btnSend.textContent = "";
      el.btnSend.appendChild(icon(state.busy ? "square" : "arrow-up", 14));
    }
    if (el.btnTheme) {
      const isLight = document.documentElement.getAttribute("data-theme") === "light";
      el.btnTheme.textContent = "";
      el.btnTheme.appendChild(icon(isLight ? "moon" : "sun", 13));
      el.btnTheme.title = isLight ? "Switch to dark theme" : "Switch to light theme";
    }
  }

  function renderAll() {
    renderTab();
    renderStatus();
    renderModel();
    renderTabs();
    renderSidebar();
    renderNavCurrent();
    renderNotice();
    renderSessions();
    renderBots();
    renderStage();
    renderRightPanel();
    syncSendAndThemeButtons();
  }

  function loadBots() {
    state.botsLoading = true;
    renderBots();
    invokeCore("list_bots").then(
      function (list) {
        state.bots = Array.isArray(list) ? list : [];
        state.botsLoading = false;
        renderBots();
      },
      function (err) {
        state.bots = [];
        state.botsLoading = false;
        renderBots();
        showError("Bots unavailable", err);
      }
    );
  }

  function leaveView(name) {
    const mod = getModule(name);
    if (mod && typeof mod.leave === "function") {
      try { mod.leave(VK); } catch (err) { console.error("view leave failed", name, err); }
    }
  }

  function enterView(name) {
    const mod = getModule(name);
    if (mod && typeof mod.enter === "function") {
      try { mod.enter(VK); } catch (err) { console.error("view enter failed", name, err); }
    }
  }

  function openSession(id) {
    if (!hasBackend()) {
      showError("Cannot open session", "desktop backend bridge is unavailable");
      return;
    }
    const target = String(id);
    if (state.loadingId === target) return;
    state.loadingId = target;
    invokeCore("open_session", { sessionId: target }).then(
      function (reply) {
        const replyId = String((reply && (reply.sessionId || reply.session_id)) || target);
        // Ignore stale responses if user selected another session.
        if (state.loadingId !== target) return;
        state.loadingId = null;
        let session = findSessionById(replyId) || findSessionById(target);
        if (!session) {
          session = normalizeSession({
            id: replyId,
            title: (reply && reply.title) || "Session",
            group: "today",
            age: "now",
            status: "idle"
          });
          state.sessions.unshift(session);
        }
        session.id = replyId;
        if (reply && reply.title) session.title = reply.title;
        if (reply && reply.model) {
          session.model = reply.model;
          state.model = reply.model;
        }
        session.messages = normalizeRows(reply && reply.rows);
        session.loaded = true;
        session.messageCount = session.messages.length;
        const prev = state.view;
        if (!isChatView(prev)) leaveView(prev);
        state.activeSessionId = session.id;
        state.view = "chat";
        state.tab = "sessions";
        // Preserve busy/streaming only if they belong to this session.
        if (state.busySessionId !== session.id) {
          state.streaming = null;
          state.busy = false;
          state.toolStatus = "";
          state.sending = false;
        }
        renderAll();
        scrollToBottom();
      },
      function (err) {
        if (state.loadingId === target) state.loadingId = null;
        showError("Could not open session", err);
      }
    );
  }

  function togglePin(id) {
    const key = String(id);
    if (state.pins.has(key)) state.pins.delete(key);
    else state.pins.add(key);
    savePins(state.pins);
    renderSessions();
    renderRightPanel();
  }

  function setView(view) {
    const next = normalizeView(view || "landing");
    const prev = normalizeView(state.view);
    if (!isChatView(prev) && prev !== next) leaveView(prev);
    state.view = next;
    state.viewDirty = true;
    if (!isChatView(next)) {
      // entering a non-chat view
    } else {
      state.renderedView = "";
    }
    renderAll();
    if (!isChatView(next)) enterView(next);
    if (state.view === "chat") scrollToBottom();
  }

  function setTab(tab) {
    state.tab = tab === "bots" ? "bots" : "sessions";
    renderTabs();
    if (state.tab === "bots" && state.bots === null && !state.botsLoading) loadBots();
  }

  function toggleSidebar() {
    state.sidebarOpen = !state.sidebarOpen;
    renderSidebar();
  }

  function toggleRightPanel() {
    state.rightPanelOpen = !state.rightPanelOpen;
    renderRightPanel();
  }

  function refreshActiveView() {
    refreshView();
  }

  function requestModelList() {
    invokeCore("refresh_models").then(function () {}, function (err) { showError("Model list unavailable", err); });
  }

  function closeModeMenu() {
    if (!el.modeMenu || !el.modeMenu.hidden) {
      if (el.modeMenu) el.modeMenu.hidden = true;
      if (el.stModeBtn) el.stModeBtn.setAttribute("aria-expanded", "false");
    }
  }

  function openPopover(which) {
    if (which === "model") {
      el.reasonMenu.hidden = true;
      el.reasonBtn.setAttribute("aria-expanded", "false");
      closeModeMenu();
      renderModelMenu();
      el.modelMenu.hidden = false;
      el.modelBtn.setAttribute("aria-expanded", "true");
      if (state.model) requestModelList();
    } else {
      el.modelMenu.hidden = true;
      el.modelBtn.setAttribute("aria-expanded", "false");
      closeModeMenu();
      renderReasonMenu();
      el.reasonMenu.hidden = false;
      el.reasonBtn.setAttribute("aria-expanded", "true");
    }
  }

  function closePopovers() {
    if (!el.modelMenu.hidden) {
      el.modelMenu.hidden = true;
      el.modelBtn.setAttribute("aria-expanded", "false");
    }
    if (!el.reasonMenu.hidden) {
      el.reasonMenu.hidden = true;
      el.reasonBtn.setAttribute("aria-expanded", "false");
    }
    closeModeMenu();
    closeContextMenu();
    closeSlashMenu();
  }

  function togglePopover(which) {
    if (which === "model") {
      if (el.modelMenu.hidden) openPopover("model");
      else closePopovers();
    } else {
      if (el.reasonMenu.hidden) openPopover("reason");
      else closePopovers();
    }
  }

  function toggleModeMenu() {
    if (!el.modeMenu) return;
    if (!el.modeMenu.hidden) {
      closeModeMenu();
      return;
    }
    el.modelMenu.hidden = true;
    el.modelBtn.setAttribute("aria-expanded", "false");
    el.reasonMenu.hidden = true;
    el.reasonBtn.setAttribute("aria-expanded", "false");
    renderModeMenu();
    el.modeMenu.hidden = false;
    el.stModeBtn.setAttribute("aria-expanded", "true");
  }

  function chooseMode(mode) {
    closePopovers();
    if (!state.activeSessionId) {
      showNotice("Permission mode", "Open a session to change permission mode");
      if (KIT.toast) KIT.toast("Open a session to change permission mode", { kind: "warn" });
      return;
    }
    invokeCore("set_mode", {
      sessionId: state.activeSessionId || "",
      mode: mode
    }).then(
      function (result) {
        state.mode = typeof result === "string" && result ? result : mode;
        renderAll();
      },
      function (err) {
        showError("Mode change failed", err);
        if (KIT.toast) KIT.toast("Mode change failed: " + errorText(err), { kind: "error" });
      }
    );
  }

  function chooseModel(model) {
    closePopovers();
    invokeCore("set_model", {
      sessionId: state.activeSessionId || "",
      model: model
    }).then(
      function (result) {
        state.model = typeof result === "string" && result ? result : model;
        const session = activeSession();
        if (session) session.model = state.model;
        renderAll();
      },
      function (err) {
        showError("Model change failed", err);
      }
    );
  }

  function chooseReasoning(reasoning) {
    closePopovers();
    invokeCore("set_reasoning", { reasoning: reasoning }).then(
      function (result) {
        state.reasoning = typeof result === "string" && result ? result : reasoning;
        renderAll();
      },
      function (err) {
        showError("Reasoning change failed", err);
      }
    );
  }

  function newSession() {
    const prev = normalizeView(state.view);
    if (!isChatView(prev)) leaveView(prev);
    state.tab = "sessions";
    state.activeSessionId = null;
    state.view = "landing";
    state.renderedView = "";
    state.streaming = null;
    state.busy = false;
    state.toolStatus = "";
    ensureTab("session", "new", "New session");
    renderAll();
    el.msgInput.focus();
  }

  function ensureUserRow(session, text) {
    if (!Array.isArray(session.messages)) session.messages = [];
    const last = session.messages[session.messages.length - 1];
    if (last && last.kind === "user" && last.text === text) return;
    session.messages.push({ kind: "user", text: text });
  }

  function adoptPendingSession(id) {
    if (!state.pendingNew) return;
    let session = findSessionById(id);
    if (!session) {
      session = normalizeSession({
        id: id,
        title: "New session",
        age: "now",
        group: "today",
        status: "running",
        updatedMs: Date.now(),
        messages: []
      });
      state.sessions.unshift(session);
    }
    session.loaded = true;
    if (!Array.isArray(session.messages)) session.messages = [];
    ensureUserRow(session, state.pendingText);
    session.messageCount = session.messages.length;
    state.activeSessionId = id;
    state.pendingNew = false;
    state.pendingText = "";
  }

  function formatAttachmentSize(bytes) {
    if (!bytes || bytes <= 0) return "";
    if (bytes < 1024) return bytes + " B";
    if (bytes < 1048576) return (bytes / 1024).toFixed(1) + " KB";
    return (bytes / 1048576).toFixed(1) + " MB";
  }

  function renderAttachments() {
    if (!el.composerAttachments) return;
    el.composerAttachments.textContent = "";
    if (!state.attachments.length) {
      el.composerAttachments.hidden = true;
      return;
    }
    el.composerAttachments.hidden = false;
    state.attachments.forEach(function (att, idx) {
      const chip = makeNode("div", "attachment-chip");
      const iconWrap = makeNode("span", "attachment-chip-icon");
      iconWrap.appendChild(icon(att.type && att.type.indexOf("image/") === 0 ? "image" : "paperclip", 12));
      chip.appendChild(iconWrap);

      const nameNode = makeNode("span", "attachment-chip-name", att.name);
      nameNode.title = att.path || att.name;
      chip.appendChild(nameNode);

      const sizeText = formatAttachmentSize(att.size);
      if (sizeText) {
        chip.appendChild(makeNode("span", "attachment-chip-size", sizeText));
      }

      const removeBtn = document.createElement("button");
      removeBtn.type = "button";
      removeBtn.className = "attachment-chip-remove";
      removeBtn.textContent = "×";
      removeBtn.title = "Remove attachment";
      removeBtn.setAttribute("aria-label", "Remove attachment");
      removeBtn.addEventListener("click", function () {
        state.attachments.splice(idx, 1);
        renderAttachments();
      });
      chip.appendChild(removeBtn);

      el.composerAttachments.appendChild(chip);
    });
  }

  function addAttachments(fileList) {
    if (!fileList || !fileList.length) return;
    for (let i = 0; i < fileList.length; i += 1) {
      const file = fileList[i];
      if (!file) continue;
      const fallbackExt = file.type && file.type.indexOf("/") !== -1 ? "." + file.type.split("/")[1].replace(/[^a-z0-9]/gi, "") : "";
      const name = file.name || ("pasted-file" + fallbackExt);
      state.attachments.push({
        name: name,
        size: typeof file.size === "number" ? file.size : 0,
        type: file.type || "",
        path: file.path || ""
      });
    }
    renderAttachments();
  }

  function formatAttachmentMetadata(attachments) {
    return attachments.map(function (att) {
      const parts = [];
      if (att.type) parts.push(att.type);
      const sizeText = formatAttachmentSize(att.size);
      if (sizeText) parts.push(sizeText);
      if (att.path) parts.push(att.path);
      return "[Attached: " + att.name + (parts.length ? " (" + parts.join(", ") + ")" : "") + "]";
    }).join("\n");
  }

  function resizeComposerInput() {
    if (!el.msgInput) return;
    el.msgInput.style.height = "auto";
    const h = el.msgInput.scrollHeight || 22;
    el.msgInput.style.height = Math.min(h, 160) + "px";
  }

  function recordPromptHistory(text) {
    const trimmed = String(text || "").trim();
    if (!trimmed) return;
    if (!promptHistory.length || promptHistory[promptHistory.length - 1] !== trimmed) {
      promptHistory.push(trimmed);
      if (promptHistory.length > 100) promptHistory.shift();
    }
    promptHistoryIndex = -1;
    promptDraft = "";
  }

  const SLASH_COMMANDS = [
    { name: "/new", desc: "Start a new session" },
    { name: "/compact", desc: "Compact active session" },
    { name: "/export", desc: "Export active session as markdown" },
    { name: "/settings", desc: "Open settings" },
    { name: "/capabilities", desc: "Open capabilities" },
    { name: "/cron", desc: "Open scheduled jobs" },
    { name: "/agents", desc: "Open agents" },
    { name: "/clear", desc: "Clear current chat view" }
  ];

  function closeSlashMenu() {
    if (slashMenuEl && slashMenuEl.parentNode) {
      slashMenuEl.parentNode.removeChild(slashMenuEl);
    }
    slashMenuEl = null;
    slashMatches = [];
    slashActiveIndex = 0;
  }

  function runSlashCommand(cmdName) {
    closeSlashMenu();
    el.msgInput.value = "";
    resizeComposerInput();
    const session = activeSession();
    if (cmdName === "/new") {
      newSession();
    } else if (cmdName === "/compact") {
      if (!session) { showNotice("Compact", "No active session."); return; }
      invokeCore("compact_session", { sessionId: session.id }).then(function () {
        showNotice("Session compacted", "Context was compacted.");
        reloadActiveTranscript();
      }, function (err) { showError("Compact failed", err); });
    } else if (cmdName === "/export") {
      if (!session) { showNotice("Export", "No active session."); return; }
      exportSessionModal(session);
    } else if (cmdName === "/settings") {
      openSettings("about");
    } else if (cmdName === "/capabilities") {
      setView("capabilities");
    } else if (cmdName === "/cron") {
      setView("cron");
    } else if (cmdName === "/agents") {
      setView("agents");
    } else if (cmdName === "/clear") {
      if (session) {
        session.messages = [];
        renderStage();
      } else {
        newSession();
      }
    }
  }

  function renderSlashMenu() {
    if (!slashMatches.length) {
      closeSlashMenu();
      return;
    }
    if (!slashMenuEl) {
      slashMenuEl = makeNode("div", "slash-menu");
      if (el.composerShell) el.composerShell.appendChild(slashMenuEl);
    }
    slashMenuEl.textContent = "";
    if (slashActiveIndex >= slashMatches.length) slashActiveIndex = 0;
    if (slashActiveIndex < 0) slashActiveIndex = slashMatches.length - 1;
    slashMatches.forEach(function (item, idx) {
      const btn = makeNode("button", "slash-item" + (idx === slashActiveIndex ? " is-active" : ""));
      btn.type = "button";
      btn.appendChild(makeNode("span", "slash-name", item.name));
      btn.appendChild(makeNode("span", "slash-desc", item.desc));
      btn.addEventListener("mousedown", function (e) {
        e.preventDefault();
        runSlashCommand(item.name);
      });
      slashMenuEl.appendChild(btn);
    });
  }

  function updateSlashMenu() {
    const val = String(el.msgInput.value || "");
    if (!/^\/[a-z0-9-]*$/i.test(val)) {
      closeSlashMenu();
      return;
    }
    const q = val.toLowerCase();
    slashMatches = SLASH_COMMANDS.filter(function (c) {
      return c.name.indexOf(q) === 0;
    });
    slashActiveIndex = 0;
    renderSlashMenu();
  }

  function steerMessage() {
    const rawText = String(el.msgInput.value || "").trim();
    if (!rawText) return;
    const session = activeSession();
    if (!session || !session.id) {
      showNotice("Busy", "Wait for the current turn to finish.");
      return;
    }
    recordPromptHistory(rawText);
    closeSlashMenu();
    el.msgInput.value = "";
    resizeComposerInput();
    invokeCore("steer_session", { sessionId: session.id, text: rawText }).then(
      function () {
        showNotice("Steered", rawText);
      },
      function (err) {
        showError("Steer failed", err);
      }
    );
  }

  function sendMessage() {
    const rawText = String(el.msgInput.value || "").trim();
    const attachments = state.attachments.slice();
    if (!rawText && !attachments.length) return;
    if (rawText) recordPromptHistory(rawText);
    closeSlashMenu();
    const attachmentMeta = attachments.length ? formatAttachmentMetadata(attachments) : "";
    const text = rawText && attachmentMeta ? rawText + "\n\n" + attachmentMeta : (rawText || attachmentMeta);
    closePopovers();
    const session = activeSession();
    const sessionId = session ? session.id : "";
    const activeTab = (state.openTabs || []).find(function (t) { return t.key === state.activeTabKey; }) || null;
    const isV3EntityTab = !!(
      state.v3Connected &&
      activeTab &&
      (activeTab.kind === "agent" || activeTab.kind === "bot" || activeTab.kind === "hive") &&
      activeTab.id
    );
    if (session && (session.loaded || isV3EntityTab)) {
      ensureUserRow(session, text);
      session.messageCount = session.messages.length;
    } else if (!session) {
      state.pendingNew = true;
      state.pendingText = text;
      if (isV3EntityTab) adoptPendingSession(activeTab.id);
    }
    state.busy = true;
    state.sending = true;
    state.busySessionId = sessionId || state.activeSessionId || null;
    state.streaming = { assistant: "", reasoning: "" };
    state.toolStatus = "Working…";
    el.msgInput.value = "";
    resizeComposerInput();
    state.attachments = [];
    renderAttachments();
    renderAll();
    scrollToBottom();
    function submitViaV3(targetId, outgoing) {
      return invokeCore("v3_submit_message", {
        sessionId: targetId,
        text: outgoing
      }).then(
        function () {
          state.sending = false;
          loadV3Snapshot();
          renderAll();
        },
        function (err) {
          state.sending = false;
          state.busy = false;
          state.streaming = null;
          state.toolStatus = "";
          if (state.pendingNew) {
            state.pendingNew = false;
            state.pendingText = "";
          }
          showError("Send failed", err);
          renderAll();
        }
      );
    }
    if (isV3EntityTab) {
      submitViaV3(sessionId || activeTab.id, text);
      return;
    }
    invokeCore("send_message", {
      sessionId: sessionId,
      text: text,
      model: state.model || null,
      attachments: attachments.length ? attachments : undefined
    }).then(
      function (ack) {
        state.sending = false;
        if (ack && ack.sessionId) {
          state.busySessionId = ack.sessionId;
          if (state.pendingNew) adoptPendingSession(ack.sessionId);
          else if (!state.activeSessionId) state.activeSessionId = ack.sessionId;
        }
        state.view = "chat";
        renderAll();
        refreshSessions();
      },
      function (err) {
        if (state.v3Connected && state.activeSessionId) {
          if (session && !session.loaded) {
            ensureUserRow(session, text);
            session.messageCount = session.messages.length;
          }
          submitViaV3(state.activeSessionId, text);
          return;
        }
        state.sending = false;
        state.busy = false;
        state.busySessionId = null;
        state.streaming = null;
        state.toolStatus = "";
        if (state.pendingNew) {
          state.pendingNew = false;
          state.pendingText = "";
        }
        showError("Send failed", err);
        renderAll();
      }
    );
  }

  function cancelTurn() {
    const session = activeSession();
    if (!session) return;
    invokeCore("cancel_turn", { sessionId: session.id }).then(
      function () {
        state.busy = false;
        state.busySessionId = null;
        state.streaming = null;
        state.toolStatus = "";
        state.sending = false;
        renderAll();
      },
      function (err) {
        showError("Cancel failed", err);
      }
    );
  }

  function refreshSessions() {
    if (!hasBackend()) return Promise.resolve();
    return invokeCore("refresh_sessions").then(
      function (list) {
        const old = {};
        for (let i = 0; i < state.sessions.length; i += 1) {
          old[state.sessions[i].id] = state.sessions[i];
        }
        const merged = [];
        (Array.isArray(list) ? list : []).forEach(function (raw) {
          const session = normalizeSession(raw);
          if (!session) return;
          const previous = old[session.id];
          if (previous && previous.loaded) {
            session.loaded = true;
            session.messages = previous.messages;
          }
          merged.push(session);
        });
        state.sessions = merged;
        if (state.activeSessionId && !findSessionById(state.activeSessionId)) {
          state.activeSessionId = null;
          if (state.view === "chat") state.view = "landing";
        }
        renderTab();
        renderSessions();
        renderRightPanel();
      },
      function () {}
    );
  }

  function loadPendingItems() {
    if (!hasBackend()) return;
    invokeCore("list_approvals").then(
      function (list) {
        const map = {};
        (Array.isArray(list) ? list : []).forEach(function (raw) {
          const item = normalizeApproval(raw);
          if (item) map[item.approval] = item;
        });
        state.pendingApprovals = map;
        if (state.view === "chat") renderChat();
        if (state.view === "inbox") refreshInboxModule();
      },
      function () {}
    );
    invokeCore("list_questions").then(
      function (list) {
        const map = {};
        (Array.isArray(list) ? list : []).forEach(function (raw) {
          const item = normalizeQuestion(raw);
          if (item) map[item.requestId] = item;
        });
        state.pendingQuestions = map;
        if (state.view === "chat") renderChat();
        if (state.view === "inbox") refreshInboxModule();
      },
      function () {}
    );
  }

  function reloadActiveTranscript() {
    const session = activeSession();
    if (!session) return;
    invokeCore("open_session", { sessionId: session.id }).then(
      function (reply) {
        if (!reply) return;
        session.messages = normalizeRows(reply.rows);
        session.loaded = true;
        session.messageCount = session.messages.length;
        if (reply.title) session.title = reply.title;
        if (reply.model) session.model = reply.model;
        renderAll();
        scrollToBottom();
      },
      function () {}
    );
  }

  function handleVikramEvent(payload) {
    if (!payload || typeof payload !== "object") return;
    const kind = String(payload.type || payload.kind || "");
    const id = payload.session ? String(payload.session) : "";

    if (kind === "approval_requested") {
      const approval = normalizeApproval(payload);
      if (approval) {
        state.pendingApprovals[approval.approval] = approval;
        if (state.view === "chat" && approval.session && state.activeSessionId === approval.session) {
          renderChat();
          scrollToBottom();
        }
      }
      refreshInboxModule();
      return;
    }

    if (kind === "approval_resolved") {
      const approvalId = payload.approval === undefined || payload.approval === null ? "" : String(payload.approval);
      if (approvalId && state.pendingApprovals[approvalId]) {
        delete state.pendingApprovals[approvalId];
      }
      if (state.view === "chat") renderChat();
      refreshInboxModule();
      return;
    }

    if (kind === "user_question") {
      const question = normalizeQuestion(payload);
      if (question) {
        state.pendingQuestions[question.requestId] = question;
        if (state.view === "chat" && question.session && state.activeSessionId === question.session) {
          renderChat();
          scrollToBottom();
        }
      }
      refreshInboxModule();
      return;
    }

    if (kind === "user_answer_resolved") {
      const requestId = payload.request_id !== undefined && payload.request_id !== null
        ? String(payload.request_id)
        : (payload.requestId !== undefined && payload.requestId !== null ? String(payload.requestId) : "");
      if (requestId && state.pendingQuestions[requestId]) {
        delete state.pendingQuestions[requestId];
      }
      if (state.view === "chat") renderChat();
      refreshInboxModule();
      return;
    }

    if (kind === "stream_started") {
      if (state.pendingNew) adoptPendingSession(id);
      if (id && state.activeSessionId === id) {
        state.busy = true;
        state.busySessionId = id;
        state.streaming = { assistant: "", reasoning: "" };
        state.toolStatus = "Working…";
        renderAll();
        scrollToBottom();
      }
      return;
    }

    if (kind === "stream_thinking_delta") {
      if (id && state.activeSessionId === id && state.streaming) {
        state.streaming.reasoning += String(payload.text || "");
        state.busy = true;
        state.busySessionId = id;
        renderChat();
        scrollToBottom();
      }
      return;
    }

    if (kind === "stream_delta") {
      if (id && state.activeSessionId === id && state.streaming) {
        state.streaming.assistant += String(payload.text || "");
        state.busy = true;
        state.busySessionId = id;
        renderChat();
        scrollToBottom();
      }
      return;
    }

    if (kind === "stream_reset") {
      if (id && state.activeSessionId === id && state.streaming) {
        state.streaming.assistant = "";
        state.streaming.reasoning = "";
        renderChat();
      }
      return;
    }

    if (kind === "message_committed") {
      if (state.pendingNew) adoptPendingSession(id);
      const session = findSessionById(id);
      if (session && session.loaded && payload.message) {
        const rows = rowsForWireMessage(payload.message);
        for (let i = 0; i < rows.length; i += 1) session.messages.push(rows[i]);
        session.messageCount = session.messages.length;
      }
      if (id && state.activeSessionId === id) {
        if (state.streaming) {
          state.streaming.assistant = "";
          state.streaming.reasoning = "";
        }
        renderAll();
        scrollToBottom();
      }
      return;
    }

    if (kind === "tool_started") {
      if (id && state.activeSessionId === id) {
        state.toolStatus = "Running " + String(payload.name || "tool") + "…";
        state.busy = true;
        state.busySessionId = id;
        renderAll();
      }
      return;
    }

    if (kind === "tool_finished") {
      if (id && state.activeSessionId === id) {
        state.toolStatus = payload.ok ? "Working…" : "Tool failed";
        renderAll();
      }
      return;
    }

    if (kind === "turn_finished") {
      if (id && state.activeSessionId === id) {
        state.busy = false;
        state.busySessionId = null;
        state.streaming = null;
        state.toolStatus = "";
        state.sending = false;
        renderAll();
      }
      refreshSessions();
      if (id && state.activeSessionId === id) reloadActiveTranscript();
      return;
    }

    if (kind === "session_created" || kind === "session_updated" || kind === "session_closed") {
      refreshSessions();
      return;
    }

    if (kind === "status") {
      if (payload.status) state.backend = backendLabel(payload.status);
      renderStatus();
      return;
    }

    if (kind === "metrics") {
      renderStatus();
      return;
    }

    if (kind === "models_listed") {
      const models = Array.isArray(payload.models) ? payload.models.map(String) : [];
      state.models = models;
      if (payload.selectedModel) state.model = String(payload.selectedModel);
      if (state.model && state.models.indexOf(state.model) === -1) {
        state.models.unshift(state.model);
      }
      renderModel();
      return;
    }

    if (kind === "error") {
      const errMsg = payload.message || payload.detail || payload.text || "unknown error";
      showError("Runtime", errMsg);
      try {
        const notifRaw = window.localStorage.getItem("vikram.desktop.notifications");
        const notif = notifRaw ? JSON.parse(notifRaw) : {};
        if (notif.desktop && notif.onError !== false && typeof window.Notification === "function" && window.Notification.permission === "granted") {
          new window.Notification("Vikram Runtime Error", { body: String(errMsg).slice(0, 140) });
        }
      } catch (e) {}
      if (id && state.activeSessionId === id) {
        state.busy = false;
        state.busySessionId = null;
        state.streaming = null;
        state.toolStatus = "";
        state.sending = false;
        renderAll();
      }
      return;
    }

    if (kind === "notice") {
      const level = payload.level ? String(payload.level) : "";
      const title = payload.title || (level ? level.charAt(0).toUpperCase() + level.slice(1) : "Notice");
      showNotice(title, payload.text || "");
      return;
    }

    if (kind === "stream_closed") {
      return;
    }
  }

  function listenEvents() {
    if (!tauriEvent || typeof tauriEvent.listen !== "function") return;
    tauriEvent.listen("vikram-event", function (event) {
      handleVikramEvent(event && event.payload ? event.payload : null);
    }).then(
      function () {},
      function (err) {
        showError("Event bridge unavailable", err);
      }
    );

    tauriEvent.listen("v3-activity", function (event) {
      const p = event && event.payload ? event.payload : null;
      if (!p || !p.entityId) return;
      if (typeof p.cacheWarm === "boolean") {
        state.cacheWarm = p.cacheWarm;
        renderStatus();
      }
      const listKey = p.entityType === "bot" ? "bots" : (p.entityType === "hive" ? "hives" : "agents");
      if (!Array.isArray(state[listKey])) state[listKey] = [];
      const list = state[listKey];
      const idx = list.findIndex(function (item) {
        return (item.id || item.name) === p.entityId;
      });
      const entry = {
        id: p.entityId,
        name: p.name || p.entityId,
        activity: p.entityType === "hive" ? "" : (p.activity || "standby"),
        active: !!p.active
      };
      if (idx === -1) list.push(entry);
      else list[idx] = Object.assign({}, list[idx], entry);
      renderRightPanel();
    }).then(function () {}, function () {});
  }

  function mergeBootstrap(data) {
    if (!data || typeof data !== "object") return;
    state.appVersion = data.appVersion || state.appVersion;
    state.appUpdate = data.appUpdate || "";
    state.backend = data.backend || state.backend;
    state.workspace = data.workspace || state.workspace;
    state.profileInitial = data.profileInitial || state.profileInitial;
    state.model = data.model || state.model;
    state.reasoning = data.reasoning || state.reasoning;
    state.models = Array.isArray(data.models) ? data.models.slice() : state.models;
    state.reasoningOptions = Array.isArray(data.reasoningOptions)
      ? data.reasoningOptions.slice()
      : state.reasoningOptions;
    state.mode = data.mode || state.mode;
    state.allowedModes = Array.isArray(data.allowedModes) ? data.allowedModes.slice() : state.allowedModes;
    const sessions = [];
    (Array.isArray(data.sessions) ? data.sessions : []).forEach(function (raw) {
      const session = normalizeSession(raw);
      if (session) sessions.push(session);
    });
    state.sessions = sessions;
  }

  function boot() {
    renderAll();
    if (!hasBackend()) {
      showNotice("Desktop bridge unavailable", "Open this UI inside the Vikram Tauri app.");
      return;
    }
    invokeCore("bootstrap").then(
      function (data) {
        mergeBootstrap(data);
        renderAll();
        refreshSessions();
        loadPendingItems();
        loadV3Snapshot();
      },
      function (err) {
        showError("Bootstrap failed", err);
        renderAll();
      }
    );
  }

  function loadV3Snapshot() {
    if (!hasBackend()) return;
    invokeCore("v3_snapshot").then(
      function (snap) {
        if (!snap) return;
        state.v3Connected = !!snap.connected;
        if (Array.isArray(snap.agents)) state.agents = snap.agents;
        if (Array.isArray(snap.bots)) state.bots = snap.bots;
        if (Array.isArray(snap.hives)) state.hives = snap.hives;
        if (typeof snap.cacheWarm === "boolean") state.cacheWarm = snap.cacheWarm;
        renderRightPanel();
        renderStatus();
      },
      function () {
        state.v3Connected = false;
        renderStatus();
      }
    );
  }

  function openSettings(tab) {
    if (tab) state.settingsTab = String(tab);
    setView("settings");
    const mod = getModule("settings");
    if (mod && typeof mod.selectTab === "function") {
      try { mod.selectTab(state.settingsTab); } catch (err) { /* ignore */ }
    }
    refreshView();
  }

  function prefillComposer(text) {
    el.msgInput.value = String(text || "");
    resizeComposerInput();
    el.msgInput.dispatchEvent(new Event("input", { bubbles: true }));
    el.msgInput.focus();
  }

  function openComposerActions() {
    const session = activeSession();
    const body = makeNode("div", "menu-list");
    const add = function (label, iconName, fn, danger) {
      const btn = makeNode("button", "menu-item" + (danger ? " is-danger" : ""));
      btn.type = "button";
      btn.appendChild(icon(iconName, 14));
      btn.appendChild(makeNode("span", null, label));
      btn.addEventListener("click", function () { KIT.closeModal(); fn(); });
      body.appendChild(btn);
    };

    add("New session", "plus", function () { newSession(); });
    add("Open settings", "settings", function () { openSettings("about"); });
    add("Command palette", "search", function () { if (window.VKPalette && window.VKPalette.open) window.VKPalette.open(); else showNotice("Command palette", "Palette is not available yet."); });

    if (session) {
      add("Compact session", "layers", function () {
        invokeCore("compact_session", { sessionId: session.id }).then(function () {
          showNotice("Session compacted", "Context was compacted.");
          reloadActiveTranscript();
        }, function (err) { showError("Compact failed", err); });
      });
      add("Archive session", "archive", function () {
        invokeCore("archive_session", { sessionId: session.id }).then(function () {
          showNotice("Session archived", session.title || session.id);
          state.activeSessionId = null;
          state.view = "landing";
          refreshSessions();
          renderAll();
        }, function (err) { showError("Archive failed", err); });
      });
      add("Export session (markdown)", "file-text", function () {
        invokeCore("export_session", { sessionId: session.id, format: "markdown" }).then(function (text) {
          if (KIT.openModal) {
            KIT.openModal({
              title: "Session export",
              sub: "Markdown export (copy it from here).",
              wide: true,
              render: function (node) { node.appendChild(KIT.codeBlock(String(text || ""))); },
              actions: [{ label: "Copy", primary: true, onClick: function (close) { KIT.copyText(String(text || "")); close(); } }, { label: "Close", onClick: function (close) { close(); } }]
            });
          }
        }, function (err) { showError("Export failed", err); });
      });
      add("Copy session ID", "copy", function () { KIT.copyText(session.id); });
      add("Set verify command", "badge-check", function () {
        const current = "";
        KIT.openModal({
          title: "Verify command",
          sub: "Runs as the session verification command. Leave empty to clear.",
          render: function (node, close) {
            const f = KIT.field({ label: "Command", placeholder: "cargo test -p ...", value: current });
            node.appendChild(f.wrap);
            const bar = makeNode("div", "modal-inline-actions");
            bar.appendChild(KIT.button("Save", { primary: true, onClick: function () {
              invokeCore("set_verify_command", { sessionId: session.id, command: f.value.trim() || null }).then(function () {
                close(); showNotice("Verify command saved", f.value.trim() || "Cleared");
              }, function (err) { showError("Save failed", err); });
            }}));
            bar.appendChild(KIT.button("Clear", { onClick: function () {
              invokeCore("set_verify_command", { sessionId: session.id, command: null }).then(function () { close(); showNotice("Verify command cleared", ""); }, function (err) { showError("Clear failed", err); });
            }}));
            node.appendChild(bar);
          }
        });
      });
      add("Send feedback note", "message-square", function () {
        KIT.openModal({
          title: "Session feedback",
          sub: "Saved as runtime feedback for this session.",
          render: function (node, close) {
            const f = KIT.field({ label: "Feedback", kind: "textarea", rows: 5, placeholder: "What should Vikram learn or remember?" });
            node.appendChild(f.wrap);
            node.appendChild(KIT.button("Save feedback", { primary: true, onClick: function () {
              const text = f.value.trim();
              if (!text) return;
              invokeCore("record_feedback", { sessionId: session.id, text: text }).then(function () { close(); showNotice("Feedback saved", ""); }, function (err) { showError("Feedback failed", err); });
            }}));
          }
        });
      });
    }

    if (KIT.openModal) {
      KIT.openModal({ title: "Actions", sub: session ? (session.title || "Current session") : "Desktop actions", render: function (node) { node.appendChild(body); } });
    }
  }

  function openPagesMenu() {
    const pages = [
      ["command-center", "Command center", "activity"],
      ["capabilities", "Capabilities", "shapes"],
      ["messaging", "Messaging", "message-square"],
      ["inbox", "Inbox", "inbox"],
      ["artifacts", "Artifacts", "files"],
      ["cron", "Scheduled jobs", "watch-smart"],
      ["connections", "Connections", "plug"],
      ["session-import", "Import session", "cloud-download-badge"],
      ["learning", "Learning & Memory", "brain"],
      ["library", "Library", "book-open"],
      ["routines", "Routines", "workflow"],
      ["discovery", "Discovery", "compass"],
      ["gateway", "Gateway", "radio"],
      ["agents", "Agents & Hives", "users"],
      ["profiles", "Profiles / Bots", "bot"],
      ["starmap", "Starmap", "orbit"],
      ["webhooks", "Webhooks", "webhook"],
      ["design-system", "Design system", "shapes"],
      ["settings", "Settings", "settings"]
    ];
    if (KIT.openModal) {
      const grid = makeNode("div", "pages-launcher-grid");
      pages.forEach(function (p) {
        const btn = makeNode("button", "menu-item");
        btn.type = "button";
        btn.appendChild(icon(p[2], 14));
        btn.appendChild(makeNode("span", null, p[1]));
        btn.addEventListener("click", function () {
          KIT.closeModal();
          if (p[0] === "settings") openSettings("about");
          else setView(p[0]);
        });
        grid.appendChild(btn);
      });
      KIT.openModal({ title: "Pages & Workspace", sub: "Jump to any Vikram Desktop page (Ctrl+K for full palette)", wide: true, render: function (node) { node.appendChild(grid); } });
    }
  }

  function wireEvents() {
    el.btnSidebar.addEventListener("click", toggleSidebar);
    el.btnNewTab.addEventListener("click", newSession);
    el.footNew.addEventListener("click", newSession);
    el.footHome.addEventListener("click", function () {
      state.activeSessionId = null;
      state.activeTabKey = null;
      state.pendingNew = false;
      setView("landing");
    });
    const landingView = document.getElementById("landing-view");
    if (landingView) {
      landingView.addEventListener("click", function (event) {
        const chip = event.target && event.target.closest ? event.target.closest(".quick-chip") : null;
        if (!chip) return;
        const prompt = chip.getAttribute("data-prompt");
        if (prompt) prefillComposer(prompt);
      });
    }
    el.btnSettings.addEventListener("click", function () { openSettings("about"); });
    if (el.btnPalette) {
      el.btnPalette.addEventListener("click", function () {
        if (window.VKPalette && typeof window.VKPalette.toggle === "function") {
          window.VKPalette.toggle(VK);
        }
      });
    }
    if (el.btnTheme) {
      el.btnTheme.addEventListener("click", function () {
        const cur = document.documentElement.getAttribute("data-theme") === "light" ? "light" : "dark";
        const next = cur === "light" ? "dark" : "light";
        try {
          const raw = window.localStorage.getItem("vikram.desktop.appearance");
          const saved = raw ? JSON.parse(raw) : {};
          saved.themeMode = next;
          window.localStorage.setItem("vikram.desktop.appearance", JSON.stringify(saved));
        } catch (e) {}
        document.documentElement.setAttribute("data-theme", next);
        const meta = document.querySelector('meta[name="color-scheme"]');
        if (meta) meta.setAttribute("content", next);
        syncSendAndThemeButtons();
      });
    }
    el.btnPanelRight.addEventListener("click", toggleRightPanel);
    if (el.stWorkspace) {
      el.stWorkspace.addEventListener("click", function () {
        openSwitchWorkspaceModal();
      });
    }
    if (el.btnBotAdd) {
      el.btnBotAdd.addEventListener("click", function () {
        setView("profiles");
      });
    }
    if (el.sideRail) {
      el.sideRail.addEventListener("click", function () {
        toggleRightPanel();
      });
    }
    if (el.btnSessionFilter) {
      el.btnSessionFilter.addEventListener("click", function () {
        const order = ["all", "pinned", "running"];
        const idx = order.indexOf(state.sessionFilter || "all");
        state.sessionFilter = order[(idx + 1) % order.length];
        el.btnSessionFilter.classList.toggle("is-active", state.sessionFilter !== "all");
        el.btnSessionFilter.title = "Filter sessions: " + state.sessionFilter;
        renderSessions();
        if (KIT.toast) KIT.toast("Sessions filter: " + state.sessionFilter, { kind: "info" });
      });
    }
    el.footProfile.addEventListener("click", function () { setView("profiles"); });
    el.footImport.addEventListener("click", function () { setView("session-import"); });
    el.footPlug.addEventListener("click", function () { setView("connections"); });
    el.footMore.addEventListener("click", openPagesMenu);
    el.btnEnd.addEventListener("click", openComposerActions);
    el.btnAttach.addEventListener("click", function () {
      if (el.attachInput) {
        el.attachInput.value = "";
        el.attachInput.click();
      }
    });
    if (el.attachInput) {
      el.attachInput.addEventListener("change", function (event) {
        if (event.target.files && event.target.files.length) {
          addAttachments(event.target.files);
        }
        event.target.value = "";
      });
    }
    el.btnMic.addEventListener("click", function () {
      const SR = window.SpeechRecognition || window.webkitSpeechRecognition;
      if (!SR) {
        openSettings("voice");
        return;
      }
      try {
        let voiceLang = "en-US";
        try {
          const vr = window.localStorage.getItem("vikram.desktop.voice");
          if (vr) {
            const vp = JSON.parse(vr);
            if (vp && vp.lang) voiceLang = String(vp.lang);
          }
        } catch (e) {}
        const rec = new SR();
        rec.lang = voiceLang;
        rec.interimResults = false;
        rec.maxAlternatives = 1;
        rec.onresult = function (e) {
          const text = e.results && e.results[0] && e.results[0][0] ? e.results[0][0].transcript : "";
          if (text) {
            el.msgInput.value = (el.msgInput.value ? el.msgInput.value + " " : "") + text;
            resizeComposerInput();
            updateSlashMenu();
            el.msgInput.focus();
          }
        };
        rec.onerror = function () { openSettings("voice"); };
        rec.start();
        if (KIT.toast) KIT.toast("Listening…", { kind: "info" });
      } catch (e) {
        openSettings("voice");
      }
    });

    el.searchInput.addEventListener("input", function (event) {
      state.search = event.target.value || "";
      renderSessions();
    });

    el.tabs.addEventListener("click", function (event) {
      const btn = event.target.closest(".sb-tab");
      if (!btn) return;
      setTab(btn.getAttribute("data-tab"));
    });

    el.nav.addEventListener("click", function (event) {
      const row = event.target.closest(".nav-row");
      if (!row) return;
      const action = row.getAttribute("data-action");
      if (action === "new-session") {
        newSession();
        return;
      }
      if (action === "view") {
        const view = row.getAttribute("data-view");
        if (view) setView(view);
      }
    });

    el.modelBtn.addEventListener("click", function (event) {
      event.stopPropagation();
      togglePopover("model");
    });
    el.reasonBtn.addEventListener("click", function (event) {
      event.stopPropagation();
      togglePopover("reason");
    });
    if (el.stWorkspace) {
      el.stWorkspace.title = "Click to switch workspace";
      el.stWorkspace.classList.add("is-clickable");
    }
    if (el.stModeBtn) {
      el.stModeBtn.addEventListener("click", function (event) {
        event.stopPropagation();
        toggleModeMenu();
      });
    }
    document.addEventListener("click", function (event) {
      if (activeCtxMenu && !activeCtxMenu.contains(event.target)) {
        closeContextMenu();
      }
      const inMode = el.modeWrap && el.modeWrap.contains(event.target);
      if (!el.modelWrap.contains(event.target) && !el.reasonWrap.contains(event.target) && !inMode) {
        closePopovers();
      }
    });

    el.btnSend.addEventListener("click", function () {
      if (state.busy) cancelTurn();
      else sendMessage();
    });

    el.msgInput.addEventListener("input", function () {
      resizeComposerInput();
      updateSlashMenu();
    });

    el.msgInput.addEventListener("keydown", function (event) {
      if (slashMenuEl && slashMatches.length) {
        if (event.key === "ArrowDown") {
          event.preventDefault();
          slashActiveIndex = (slashActiveIndex + 1) % slashMatches.length;
          renderSlashMenu();
          return;
        }
        if (event.key === "ArrowUp") {
          event.preventDefault();
          slashActiveIndex = (slashActiveIndex - 1 + slashMatches.length) % slashMatches.length;
          renderSlashMenu();
          return;
        }
        if (event.key === "Tab" || (event.key === "Enter" && !event.shiftKey && !event.isComposing)) {
          event.preventDefault();
          const chosen = slashMatches[slashActiveIndex] || slashMatches[0];
          if (chosen) runSlashCommand(chosen.name);
          return;
        }
        if (event.key === "Escape") {
          event.preventDefault();
          closeSlashMenu();
          return;
        }
      }

      if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
        event.preventDefault();
        if (state.busy) steerMessage();
        else sendMessage();
        return;
      }

      if (event.key === "Escape" && state.busy) {
        event.preventDefault();
        cancelTurn();
        return;
      }

      const val = String(el.msgInput.value || "");
      const isSingleLine = val.indexOf("\n") === -1;
      if (event.key === "ArrowUp" && isSingleLine && promptHistory.length) {
        event.preventDefault();
        if (promptHistoryIndex === -1) {
          promptDraft = val;
          promptHistoryIndex = promptHistory.length - 1;
        } else if (promptHistoryIndex > 0) {
          promptHistoryIndex -= 1;
        }
        el.msgInput.value = promptHistory[promptHistoryIndex] || "";
        resizeComposerInput();
        return;
      }
      if (event.key === "ArrowDown" && isSingleLine && promptHistoryIndex !== -1) {
        event.preventDefault();
        if (promptHistoryIndex < promptHistory.length - 1) {
          promptHistoryIndex += 1;
          el.msgInput.value = promptHistory[promptHistoryIndex] || "";
        } else {
          promptHistoryIndex = -1;
          el.msgInput.value = promptDraft;
        }
        resizeComposerInput();
      }
    });

    el.msgInput.addEventListener("paste", function (event) {
      const cd = event.clipboardData;
      if (!cd) return;
      const files = [];
      if (cd.files && cd.files.length) {
        for (let i = 0; i < cd.files.length; i += 1) {
          files.push(cd.files[i]);
        }
      } else if (cd.items && cd.items.length) {
        for (let i = 0; i < cd.items.length; i += 1) {
          if (cd.items[i].kind === "file") {
            const f = cd.items[i].getAsFile();
            if (f) files.push(f);
          }
        }
      }
      if (files.length) {
        event.preventDefault();
        addAttachments(files);
      }
    });

    window.addEventListener("keydown", function (event) {
      const mod = event.ctrlKey || event.metaKey;
      const key = String(event.key || "").toLowerCase();
      if (mod && !event.shiftKey && !event.altKey && (key === "n" || key === "t")) {
        event.preventDefault();
        newSession();
        return;
      }
      if (mod && !event.shiftKey && !event.altKey && key === "w") {
        event.preventDefault();
        const keyToClose = state.activeTabKey || (state.openTabs[0] && state.openTabs[0].key);
        if (keyToClose) closeTab(keyToClose);
        return;
      }
      if (event.altKey && !mod && !event.shiftKey) {
        const digitMatch = /^Digit([1-9])$/.exec(event.code || "");
        const tabNum = /^[1-9]$/.test(event.key) ? Number(event.key) : (digitMatch ? Number(digitMatch[1]) : 0);
        if (tabNum >= 1 && tabNum <= 9) {
          const targetTab = state.openTabs[tabNum - 1];
          if (targetTab) {
            event.preventDefault();
            activateTab(targetTab);
            return;
          }
        }
      }
      if (event.key === "Escape") {
        if (slashMenuEl) {
          closeSlashMenu();
          return;
        }
        if (state.busy) {
          cancelTurn();
        }
        closePopovers();
      }
    });
  }

  // Expose VK API for route modules / palette.
  VK.state = state;
  VK.el = el;
  VK.invoke = invokeCore;
  VK.hasBackend = hasBackend;
  VK.errorText = errorText;
  VK.showNotice = showNotice;
  VK.showError = showError;
  VK.clearNotice = clearNotice;
  VK.renderAll = renderAll;
  VK.renderStage = renderStage;
  VK.renderView = renderView;
  VK.refreshView = refreshView;
  VK.setView = setView;
  VK.refreshViewNow = refreshView;
  VK.openSession = openSession;
  VK.newSession = newSession;
  VK.closeTab = closeTab;
  VK.activateTab = activateTab;
  VK.refreshSessions = refreshSessions;
  VK.loadBots = loadBots;
  VK.refreshBots = loadBots;
  VK.togglePin = togglePin;
  VK.setTab = setTab;
  VK.toggleSidebar = toggleSidebar;
  VK.toggleRightPanel = toggleRightPanel;
  VK.icon = icon;
  VK.hydrateIcons = hydrateIcons;
  VK.makeNode = makeNode;
  VK.kit = KIT;
  VK.prefillComposer = prefillComposer;
  VK.openSettings = openSettings;
  VK.normalizeView = normalizeView;
  VK.getModule = getModule;
  VK.reloadActiveTranscript = reloadActiveTranscript;
  VK.forgetApproval = forgetApproval;
  VK.forgetQuestion = forgetQuestion;
  VK.refreshPending = loadPendingItems;
  VK.approvalPreviewText = approvalPreviewText;

  function init() {
    if (window.innerWidth <= 640) state.sidebarOpen = false;
    hydrateIcons(document);
    wireEvents();
    listenEvents();
    boot();
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
