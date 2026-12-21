(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

  const S = {
    tab: "model-main",
    modelExpanded: true,
    navQuery: "",
    loading: false,
    config: null,
    effective: null,
    env: [],
    error: ""
  };

  const APPEARANCE_KEY = "vikram.desktop.appearance";
  const ACCENT_COLORS = [
    { value: "#4a84fe", label: "Nous Blue" },
    { value: "#2dd4bf", label: "Aqua" },
    { value: "#8585ff", label: "Indigo" },
    { value: "#3fd68a", label: "Emerald" },
    { value: "#f59e0b", label: "Amber" },
    { value: "#f472b6", label: "Rose" }
  ];

  function applyAppearancePrefs(prefs) {
    if (!prefs || typeof prefs !== "object") return;
    const root = document.documentElement;
    if (!root) return;
    const themeMode = prefs.themeMode === "light" ? "light" : "dark";
    root.setAttribute("data-theme", themeMode);
    const meta = document.querySelector('meta[name="color-scheme"]');
    if (meta) meta.setAttribute("content", themeMode);
    if (root.style) {
      let accent = prefs.accent;
      if (accent && accent.toLowerCase() === "#0053fd" && themeMode === "dark") accent = "#4a84fe";
      if (accent && accent.toLowerCase() === "#4a84fe" && themeMode === "light") accent = "#0053fd";
      if (accent && accent.toLowerCase() === "#2dd4bf" && !prefs.accentChosen) accent = themeMode === "light" ? "#0053fd" : "#4a84fe";
      if (accent) root.style.setProperty("--accent", accent);
      if (prefs.density === "compact") {
        root.style.setProperty("--vk-density-pad", "6px 10px");
        root.style.setProperty("--vk-density-gap", "4px");
      } else {
        root.style.setProperty("--vk-density-pad", "10px 14px");
        root.style.setProperty("--vk-density-gap", "8px");
      }
    }
    root.dataset.density = prefs.density || "comfortable";
    root.dataset.showTabs = prefs.tabs === false ? "false" : "true";
    root.dataset.showStatus = prefs.status === false ? "false" : "true";
    root.dataset.showShortcuts = prefs.shortcuts === false ? "false" : "true";
  }

  try {
    const storedApp = window.localStorage.getItem(APPEARANCE_KEY);
    if (storedApp) applyAppearancePrefs(JSON.parse(storedApp));
  } catch (e) {}

  const MODEL_SUBTABS = [
    { id: "model-main", label: "Main model" },
    { id: "model-aux", label: "Auxiliary models" },
    { id: "model-subagents", label: "Subagents" },
    { id: "model-moa", label: "Mixture of Agents" }
  ];

  const NAV_ITEMS = [
    { id: "config-chat", label: "Chat", icon: "message-square" },
    { id: "config-appearance", label: "Appearance", icon: "sun" },
    { id: "config-workspace", label: "Workspace", icon: "folder" },
    { id: "config-safety", label: "Safety", icon: "shield" },
    { id: "config-browser", label: "Browser", icon: "globe" },
    { id: "vault", label: "Passwords & Vault", icon: "lock-keyhole" },
    { id: "config-memory", label: "Memory & Context", icon: "brain" },
    { id: "voice", label: "Voice", icon: "mic" },
    { id: "config-advanced", label: "Advanced", icon: "sliders-horizontal" },
    { id: "notifications", label: "Notifications", icon: "bell" },
    { id: "billing", label: "Billing", icon: "credit-card" },
    { id: "providers", label: "Providers", icon: "server" },
    { id: "gateway", label: "Gateways", icon: "radio" },
    { id: "web-access", label: "Web access", icon: "wifi" },
    { id: "keybinds", label: "Keyboard Shortcuts", icon: "keyboard" },
    { id: "keys", label: "Tools & Keys", icon: "wrench" },
    { id: "sessions", label: "Sessions", icon: "files" },
    { id: "backup", label: "Backup & Transfer", icon: "database" }
  ];

  const TAB_META = {
    "model-main": { group: "Model", label: "Main model", sub: "Configure the primary model, provider endpoint, and token limits." },
    "model-aux": { group: "Model", label: "Auxiliary models", sub: "Configure secondary models for titles, fallbacks, and fast helper tasks." },
    "model-subagents": { group: "Model", label: "Subagents", sub: "Execution limits and defaults for delegated subagent runs." },
    "model-moa": { group: "Model", label: "Mixture of Agents", sub: "Multi-model synthesis and runtime orchestration settings." },
    "config-chat": { group: "Chat", label: "Chat", sub: "Context retention, compaction thresholds, and turn limits." },
    "config-appearance": { group: "Appearance", label: "Appearance", sub: "Theme preset, layout density, and panel visibility." },
    "config-workspace": { group: "Workspace", label: "Workspace", sub: "Default workspace root, usage mode, and companion settings." },
    "config-safety": { group: "Safety", label: "Safety", sub: "Permission mode, sandbox isolation, and approval guardrails." },
    "config-browser": { group: "Browser", label: "Browser", sub: "Runtime browser tool isolation and workspace context." },
    "vault": { group: "Passwords & Vault", label: "Passwords & Vault", sub: "Manage API keys and encrypted environment secrets." },
    "config-memory": { group: "Memory & Context", label: "Memory & Context", sub: "Memory provider, context strategy, and stored memory records." },
    "voice": { group: "Voice", label: "Voice", sub: "Dictation mode, language, and composer auto-insert." },
    "config-advanced": { group: "Advanced", label: "Advanced", sub: "System diagnostics, paths, and raw runtime JSON configuration." },
    "notifications": { group: "Notifications", label: "Notifications", sub: "Desktop alert and sound preferences." },
    "billing": { group: "Billing", label: "Billing", sub: "Estimated spend, token totals, and per-session usage breakdown." },
    "providers": { group: "Providers", label: "Providers", sub: "Active provider endpoint, API key environment variable, and presets." },
    "gateway": { group: "Gateways", label: "Gateways", sub: "Messaging platform gateways and runtime connection settings." },
    "web-access": { group: "Web access", label: "Web access", sub: "Gateway HTTP listener, port, and proxy permissions." },
    "keybinds": { group: "Keyboard Shortcuts", label: "Keyboard Shortcuts", sub: "Built-in desktop keyboard shortcuts." },
    "keys": { group: "Tools & Keys", label: "Tools & Keys", sub: "Environment keys and installed runtime plugins." },
    "sessions": { group: "Sessions", label: "Sessions", sub: "Manage archived chat sessions." },
    "backup": { group: "Backup & Transfer", label: "Backup & Transfer", sub: "Export runtime configuration and session transcripts." }
  };

  function isModelTab(id) {
    return MODEL_SUBTABS.some(function (t) { return t.id === id; });
  }

  function normalizeTab(id) {
    const v = String(id || "model-main").trim().toLowerCase();
    if (v === "about" || v === "config-model" || v === "model" || v === "config:model") return "model-main";
    if (v === "auxiliary" || v === "aux") return "model-aux";
    if (v === "subagents") return "model-subagents";
    if (v === "moa" || v === "mixture") return "model-moa";
    if (v === "memory & context" || v === "memory") return "config-memory";
    if (v === "shortcuts" || v === "keyboard shortcuts") return "keybinds";
    if (v === "tools & keys") return "keys";
    if (v === "plugins" || v === "usage" || v === "connections" || v === "system") {
      if (v === "plugins") return "keys";
      if (v === "usage") return "billing";
      if (v === "connections") return "gateway";
      if (v === "system") return "config-advanced";
    }
    if (v === "passwords & vault") return "vault";
    if (v === "backup & transfer") return "backup";
    if (v === "gateways") return "gateway";
    if (v === "web access") return "web-access";
    if (v.indexOf("config:") === 0) {
      const mapped = "config-" + v.slice(7);
      if (TAB_META[mapped]) return mapped;
    }
    return TAB_META[v] ? v : "model-main";
  }

  function closeSettings(vk) {
    const target = vk.state.activeSessionId ? "chat" : "landing";
    vk.setView(target);
  }

  let escBound = false;
  function bindEscape(vk) {
    if (escBound) return;
    escBound = true;
    window.addEventListener("keydown", function (e) {
      if (e.key !== "Escape") return;
      if (!window.VK || window.VK.state.view !== "settings") return;
      const modalOpen = document.querySelector(".modal-backdrop:not([hidden])");
      const paletteRoot = document.getElementById("palette-root");
      if (modalOpen || (paletteRoot && !paletteRoot.hidden)) return;
      e.preventDefault();
      closeSettings(window.VK || vk);
    });
  }

  async function loadCore(vk, force) {
    if (S.loading) return;
    if (S.config && S.effective && !force) { vk.refreshView(); return; }
    S.loading = true;
    S.error = "";
    try {
      const results = await Promise.allSettled([
        vk.invoke("config_get"),
        vk.invoke("config_effective"),
        vk.invoke("env_list")
      ]);
      if (results[0].status === "fulfilled") S.config = results[0].value;
      if (results[1].status === "fulfilled") S.effective = results[1].value;
      if (results[2].status === "fulfilled") S.env = Array.isArray(results[2].value) ? results[2].value : [];
      const errs = results.filter(function (r) { return r.status === "rejected"; }).map(function (r) { return vk.errorText(r.reason); });
      S.error = errs.join("; ");
    } catch (e) {
      S.error = vk.errorText(e);
    }
    S.loading = false;
    if (vk.state.view === "settings") vk.refreshView();
  }

  function currentCfg() { return S.effective || S.config || {}; }

  function savePatch(vk, patch, msg) {
    return vk.invoke("config_update", { patch: patch }).then(function (cfg) {
      if (cfg && typeof cfg === "object") {
        S.config = cfg;
        S.effective = cfg;
      }
      K.toast(msg || "Settings saved", { kind: "ok" });
      vk.refreshView();
    }, function (e) {
      vk.showError("Save failed", e);
    });
  }

  function actions() {
    return [];
  }

  /* --- UI primitives for 2-column settings rows --- */

  function makeInput(opts) {
    opts = opts || {};
    const inp = document.createElement("input");
    inp.type = opts.type || "text";
    inp.className = "vk-settings-input" + (opts.mono ? " is-mono" : "");
    inp.value = opts.value == null ? "" : String(opts.value);
    if (opts.placeholder) inp.placeholder = opts.placeholder;
    return inp;
  }

  function makeSelect(opts) {
    opts = opts || {};
    const sel = document.createElement("select");
    sel.className = "vk-settings-select";
    (opts.options || []).forEach(function (opt) {
      const o = document.createElement("option");
      const val = typeof opt === "string" ? opt : opt.value;
      const lbl = typeof opt === "string" ? opt : opt.label;
      o.value = val;
      o.textContent = lbl;
      if (String(val) === String(opts.value)) o.selected = true;
      sel.appendChild(o);
    });
    return sel;
  }

  function makeSwitch(opts) {
    opts = opts || {};
    let checked = !!opts.checked;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "vk-settings-switch" + (checked ? " is-on" : "");
    btn.setAttribute("role", "switch");
    btn.setAttribute("aria-checked", checked ? "true" : "false");
    const thumb = K.makeNode("span", "vk-settings-switch-thumb");
    btn.appendChild(thumb);
    btn.addEventListener("click", function () {
      checked = !checked;
      btn.classList.toggle("is-on", checked);
      btn.setAttribute("aria-checked", checked ? "true" : "false");
      if (typeof opts.onChange === "function") opts.onChange(checked);
    });
    return {
      el: btn,
      get checked() { return checked; },
      set checked(v) {
        checked = !!v;
        btn.classList.toggle("is-on", checked);
        btn.setAttribute("aria-checked", checked ? "true" : "false");
      }
    };
  }

  function settingRow(opts) {
    const row = K.makeNode("div", "vk-settings-row");
    const info = K.makeNode("div", "vk-settings-row-info");
    info.appendChild(K.makeNode("div", "vk-settings-row-label", opts.label || ""));
    if (opts.desc) info.appendChild(K.makeNode("div", "vk-settings-row-desc", opts.desc));
    row.appendChild(info);
    const ctrl = K.makeNode("div", "vk-settings-row-control");
    if (opts.control instanceof Node) ctrl.appendChild(opts.control);
    else if (Array.isArray(opts.control)) opts.control.forEach(function (n) { if (n) ctrl.appendChild(n); });
    row.appendChild(ctrl);
    return row;
  }

  function settingGroup(title, rows, desc) {
    const sec = K.makeNode("div", "vk-settings-section");
    if (title) {
      const head = K.makeNode("div", "vk-settings-section-head");
      head.appendChild(K.makeNode("div", "vk-settings-section-title", title));
      if (desc) head.appendChild(K.makeNode("div", "vk-settings-section-desc", desc));
      sec.appendChild(head);
    }
    const card = K.makeNode("div", "vk-settings-group");
    (rows || []).forEach(function (r) { if (r) card.appendChild(r); });
    sec.appendChild(card);
    return sec;
  }

  function actionBar(buttons) {
    const bar = K.makeNode("div", "vk-settings-actions");
    (buttons || []).forEach(function (b) { if (b) bar.appendChild(b); });
    return bar;
  }

  /* --- Main modal shell --- */

  function build(vk) {
    bindEscape(vk);
    S.tab = normalizeTab(vk.state.settingsTab || S.tab);
    vk.state.settingsTab = S.tab;
    if (isModelTab(S.tab)) S.modelExpanded = true;

    const root = K.makeNode("div", "view-body vk-settings-root");
    const overlay = K.makeNode("div", "vk-settings-overlay");
    overlay.addEventListener("click", function (e) {
      if (e.target === overlay) closeSettings(vk);
    });

    const modal = K.makeNode("div", "vk-settings-modal");
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");
    modal.setAttribute("aria-label", "Settings");

    // Top bar
    const topbar = K.makeNode("div", "vk-settings-topbar");
    const topLeft = K.makeNode("div", "vk-settings-topbar-left");
    topLeft.appendChild(K.icon("settings", 15));
    topLeft.appendChild(K.makeNode("span", "vk-settings-topbar-title", "Settings"));
    topbar.appendChild(topLeft);

    const topRight = K.makeNode("div", "vk-settings-topbar-right");
    const searchBtn = K.makeNode("button", "vk-settings-search-btn");
    searchBtn.type = "button";
    searchBtn.appendChild(K.icon("search", 13));
    searchBtn.appendChild(K.makeNode("span", "vk-settings-search-text", "Search"));
    searchBtn.appendChild(K.makeNode("kbd", "vk-settings-kbd", "Ctrl+K"));
    searchBtn.addEventListener("click", function () {
      if (window.VKPalette && typeof window.VKPalette.open === "function") {
        window.VKPalette.open(vk);
      }
    });
    topRight.appendChild(searchBtn);

    const reloadBtn = K.makeNode("button", "vk-settings-icon-btn");
    reloadBtn.type = "button";
    reloadBtn.title = "Reload config";
    reloadBtn.setAttribute("aria-label", "Reload config");
    reloadBtn.appendChild(K.icon("refresh-cw", 14));
    reloadBtn.addEventListener("click", async function () {
      try {
        await vk.invoke("config_reload");
        K.toast("Config reloaded", { kind: "ok" });
        loadCore(vk, true);
      } catch (e) {
        vk.showError("Reload failed", e);
      }
    });
    topRight.appendChild(reloadBtn);

    const closeBtn = K.makeNode("button", "vk-settings-close-btn");
    closeBtn.type = "button";
    closeBtn.title = "Close settings (Esc)";
    closeBtn.setAttribute("aria-label", "Close settings");
    closeBtn.appendChild(K.icon("x", 16));
    closeBtn.addEventListener("click", function () { closeSettings(vk); });
    topRight.appendChild(closeBtn);

    topbar.appendChild(topRight);
    modal.appendChild(topbar);

    // Body: Sidebar + Main content
    const body = K.makeNode("div", "vk-settings-body");
    const sidebar = K.makeNode("aside", "vk-settings-sidebar");

    // Live settings search
    const searchWrap = K.makeNode("div", "vk-settings-nav-search");
    searchWrap.style.marginBottom = "6px";
    const navSearchInput = makeInput({
      type: "search",
      value: S.navQuery,
      placeholder: "Filter settings…"
    });
    navSearchInput.setAttribute("aria-label", "Filter settings");
    navSearchInput.style.width = "100%";
    searchWrap.appendChild(navSearchInput);
    sidebar.appendChild(searchWrap);

    const navHost = K.makeNode("div", "vk-settings-nav-host");
    navHost.style.display = "flex";
    navHost.style.flexDirection = "column";
    navHost.style.gap = "4px";
    sidebar.appendChild(navHost);

    function renderSidebarNav() {
      navHost.textContent = "";
      const q = String(S.navQuery || "").trim().toLowerCase();

      // Expandable Model group
      const modelGroupMatch = !q || "model".indexOf(q) !== -1;
      const matchingSubs = MODEL_SUBTABS.filter(function (sub) {
        if (!q) return true;
        const meta = TAB_META[sub.id];
        return sub.label.toLowerCase().indexOf(q) !== -1 ||
          sub.id.toLowerCase().indexOf(q) !== -1 ||
          (meta && meta.sub && meta.sub.toLowerCase().indexOf(q) !== -1);
      });
      const showModel = modelGroupMatch || matchingSubs.length > 0;
      const subsToShow = (q && matchingSubs.length > 0) ? matchingSubs : MODEL_SUBTABS;

      if (showModel) {
        const modelGroup = K.makeNode("div", "vk-settings-nav-group");
        const modelHeader = K.makeNode("button", "vk-settings-nav-item vk-settings-nav-parent" + (isModelTab(S.tab) ? " is-active-parent" : ""));
        modelHeader.type = "button";
        const modelLeft = K.makeNode("span", "vk-settings-nav-left");
        modelLeft.appendChild(K.icon("sparkles", 14));
        modelLeft.appendChild(K.makeNode("span", null, "Model"));
        modelHeader.appendChild(modelLeft);
        const expanded = q ? true : S.modelExpanded;
        modelHeader.appendChild(K.icon(expanded ? "chevron-down" : "chevron-right", 13));
        modelHeader.addEventListener("click", function () {
          S.modelExpanded = !S.modelExpanded;
          vk.refreshView();
        });
        modelGroup.appendChild(modelHeader);

        if (expanded) {
          const subList = K.makeNode("div", "vk-settings-nav-sublist");
          subsToShow.forEach(function (sub) {
            const subBtn = K.makeNode("button", "vk-settings-nav-subitem" + (S.tab === sub.id ? " is-active" : ""));
            subBtn.type = "button";
            subBtn.textContent = sub.label;
            subBtn.addEventListener("click", function () {
              S.tab = sub.id;
              vk.state.settingsTab = sub.id;
              vk.refreshView();
            });
            subList.appendChild(subBtn);
          });
          modelGroup.appendChild(subList);
        }
        navHost.appendChild(modelGroup);
      }

      // Remaining navigation items
      const filteredNav = NAV_ITEMS.filter(function (item) {
        if (!q) return true;
        const meta = TAB_META[item.id];
        return item.label.toLowerCase().indexOf(q) !== -1 ||
          item.id.toLowerCase().indexOf(q) !== -1 ||
          (meta && meta.sub && meta.sub.toLowerCase().indexOf(q) !== -1);
      });

      if (filteredNav.length) {
        const navList = K.makeNode("div", "vk-settings-nav-list");
        filteredNav.forEach(function (item) {
          const btn = K.makeNode("button", "vk-settings-nav-item" + (S.tab === item.id ? " is-active" : ""));
          btn.type = "button";
          const left = K.makeNode("span", "vk-settings-nav-left");
          left.appendChild(K.icon(item.icon, 14));
          left.appendChild(K.makeNode("span", null, item.label));
          btn.appendChild(left);
          btn.addEventListener("click", function () {
            S.tab = item.id;
            vk.state.settingsTab = item.id;
            vk.refreshView();
          });
          navList.appendChild(btn);
        });
        navHost.appendChild(navList);
      }

      if (!showModel && !filteredNav.length) {
        const empty = K.makeNode("div", "vk-settings-nav-empty", "No matching settings");
        empty.style.padding = "10px";
        empty.style.fontSize = "12px";
        empty.style.color = "var(--muted, #686e87)";
        navHost.appendChild(empty);
      }
    }

    navSearchInput.addEventListener("input", function () {
      S.navQuery = navSearchInput.value;
      renderSidebarNav();
    });
    renderSidebarNav();
    body.appendChild(sidebar);

    // Right content pane
    const main = K.makeNode("div", "vk-settings-main");
    const meta = TAB_META[S.tab] || { group: "Settings", label: S.tab, sub: "" };

    // Breadcrumb
    const crumb = K.makeNode("div", "vk-settings-breadcrumb");
    const rootCrumb = K.makeNode("button", "vk-settings-crumb-link", "Settings");
    rootCrumb.type = "button";
    rootCrumb.addEventListener("click", function () {
      S.tab = "model-main";
      vk.state.settingsTab = "model-main";
      vk.refreshView();
    });
    crumb.appendChild(rootCrumb);
    crumb.appendChild(K.makeNode("span", "vk-settings-crumb-sep", ">"));
    if (meta.group && meta.group !== meta.label) {
      const groupCrumb = K.makeNode("span", "vk-settings-crumb-parent", meta.group);
      crumb.appendChild(groupCrumb);
      crumb.appendChild(K.makeNode("span", "vk-settings-crumb-sep", ">"));
    }
    crumb.appendChild(K.makeNode("span", "vk-settings-crumb-current", meta.label));
    main.appendChild(crumb);

    // Section header
    const header = K.makeNode("div", "vk-settings-header");
    header.appendChild(K.makeNode("h2", "vk-settings-title", meta.label));
    if (meta.sub) header.appendChild(K.makeNode("p", "vk-settings-sub", meta.sub));
    main.appendChild(header);

    if (S.loading && !S.config && !S.effective) {
      main.appendChild(K.loadingState("Loading settings…"));
    } else {
      if (S.error) main.appendChild(K.banner("warn", "Some settings data could not be loaded", S.error));
      const cfg = currentCfg();
      main.appendChild(renderTabContent(vk, cfg, S.tab));
    }

    body.appendChild(main);
    modal.appendChild(body);
    overlay.appendChild(modal);
    root.appendChild(overlay);
    return root;
  }

  function renderTabContent(vk, cfg, tab) {
    if (tab === "model-main") return buildModelMain(vk, cfg);
    if (tab === "model-aux") return buildModelAux(vk, cfg);
    if (tab === "model-subagents") return buildModelSubagents(vk, cfg);
    if (tab === "model-moa") return buildModelMoa(vk, cfg);
    if (tab === "config-chat") return buildChat(vk, cfg);
    if (tab === "config-appearance") return buildAppearance(vk, cfg);
    if (tab === "config-workspace") return buildWorkspace(vk, cfg);
    if (tab === "config-safety") return buildSafety(vk, cfg);
    if (tab === "config-browser") return buildBrowser(vk, cfg);
    if (tab === "vault") return buildVault(vk);
    if (tab === "config-memory") return buildMemory(vk, cfg);
    if (tab === "voice") return buildVoice(vk, cfg);
    if (tab === "config-advanced") return buildAdvanced(vk, cfg);
    if (tab === "notifications") return buildNotifications(vk);
    if (tab === "billing") return buildBilling(vk);
    if (tab === "providers") return buildProviders(vk, cfg);
    if (tab === "gateway") return buildGateway(vk, cfg);
    if (tab === "web-access") return buildWebAccess(vk, cfg);
    if (tab === "keybinds") return buildKeybinds(vk);
    if (tab === "keys") return buildKeys(vk);
    if (tab === "sessions") return buildSessions(vk);
    if (tab === "backup") return buildBackup(vk, cfg);
    return K.emptyState("settings", "Unknown settings tab", tab);
  }

  /* --- Model tabs --- */

  function buildModelMain(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const model = makeInput({ value: cfg.model || "", placeholder: "e.g. claude-sonnet-4-5 or gpt-5" });
    const provider = makeSelect({
      value: cfg.provider || "openai",
      options: ["openai", "anthropic", "openrouter", "ollama", "custom"].map(function (v) { return { value: v, label: v }; })
    });
    const baseUrl = makeInput({ value: cfg.base_url || "", placeholder: "https://api.openai.com/v1", mono: true });
    const apiKeyEnv = makeInput({ value: cfg.api_key_env || "", placeholder: "OPENAI_API_KEY", mono: true });
    const ctx = makeInput({ value: cfg.context_window == null ? "" : cfg.context_window, type: "number", placeholder: "128000" });
    const maxOut = makeInput({ value: cfg.max_output_tokens == null ? "" : cfg.max_output_tokens, type: "number", placeholder: "8192" });

    box.appendChild(settingGroup("Primary model", [
      settingRow({ label: "Model", desc: "Default model identifier used for chat turns.", control: model }),
      settingRow({ label: "Provider kind", desc: "API protocol used to communicate with the endpoint.", control: provider }),
      settingRow({ label: "Base URL", desc: "Custom API base URL if not using the default provider endpoint.", control: baseUrl }),
      settingRow({ label: "API key env var", desc: "Environment variable name holding the provider secret.", control: apiKeyEnv })
    ]));

    box.appendChild(settingGroup("Token limits", [
      settingRow({ label: "Context window", desc: "Maximum input context window size in tokens.", control: ctx }),
      settingRow({ label: "Max output tokens", desc: "Maximum tokens generated per assistant response.", control: maxOut })
    ]));

    box.appendChild(actionBar([
      K.button("Refresh models", {
        icon: "refresh-cw",
        onClick: async function () {
          try {
            await vk.invoke("refresh_models");
            K.toast("Model refresh requested", { kind: "ok" });
          } catch (e) {
            vk.showError("Refresh failed", e);
          }
        }
      }),
      K.button("Save main model", {
        primary: true,
        onClick: function () {
          const patch = {
            model: model.value.trim(),
            provider: provider.value.trim() || "openai",
            base_url: baseUrl.value.trim(),
            api_key_env: apiKeyEnv.value.trim()
          };
          if (ctx.value.trim()) patch.context_window = Number(ctx.value);
          if (maxOut.value.trim()) patch.max_output_tokens = Number(maxOut.value);
          savePatch(vk, patch, "Main model settings saved");
        }
      })
    ]));
    return box;
  }

  function buildModelAux(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const titleModel = makeInput({ value: cfg.title_model || "", placeholder: "optional fast model for titles" });
    const fallback = makeInput({ value: cfg.fallback_model || "", placeholder: "optional fallback model" });

    box.appendChild(settingGroup("Auxiliary & fallback models", [
      settingRow({ label: "Title model", desc: "Lightweight model used to generate session titles.", control: titleModel }),
      settingRow({ label: "Fallback model", desc: "Backup model used if the primary model fails or is unavailable.", control: fallback })
    ]));

    box.appendChild(actionBar([
      K.button("Save auxiliary models", {
        primary: true,
        onClick: function () {
          savePatch(vk, {
            title_model: titleModel.value.trim(),
            fallback_model: fallback.value.trim()
          }, "Auxiliary model settings saved");
        }
      })
    ]));
    return box;
  }

  function buildModelSubagents(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const maxSteps = makeInput({ value: cfg.max_steps == null ? "" : cfg.max_steps, type: "number", placeholder: "e.g. 40" });
    const deadline = makeInput({ value: cfg.turn_deadline_secs == null ? "" : cfg.turn_deadline_secs, type: "number", placeholder: "e.g. 300" });

    box.appendChild(settingGroup("Subagent execution limits", [
      settingRow({ label: "Max steps per turn", desc: "Maximum tool-calling steps allowed in a turn or subagent run.", control: maxSteps }),
      settingRow({ label: "Turn deadline (seconds)", desc: "Hard timeout in seconds before a turn is interrupted.", control: deadline })
    ]));

    const openAgentsBtn = K.button("Open Agents view", {
      icon: "users",
      onClick: function () { vk.setView("agents"); }
    });
    box.appendChild(settingGroup("Runtime agents", [
      settingRow({ label: "Active rosters & hives", desc: "Inspect running subagents, bots, and hives in the Agents view.", control: openAgentsBtn })
    ]));

    box.appendChild(actionBar([
      K.button("Save subagent limits", {
        primary: true,
        onClick: function () {
          const patch = {};
          if (maxSteps.value.trim()) patch.max_steps = Number(maxSteps.value);
          if (deadline.value.trim()) patch.turn_deadline_secs = Number(deadline.value);
          savePatch(vk, patch, "Subagent settings saved");
        }
      })
    ]));
    return box;
  }

  function buildModelMoa(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    box.appendChild(settingGroup("Mixture of Agents", [
      settingRow({
        label: "Primary synthesizer model",
        desc: "Active primary model used when synthesizing responses.",
        control: K.makeNode("span", "vk-settings-value-pill", cfg.model || "—")
      }),
      settingRow({
        label: "Fallback model",
        desc: "Secondary model configured in runtime.",
        control: K.makeNode("span", "vk-settings-value-pill", cfg.fallback_model || "None")
      }),
      settingRow({
        label: "Slash command",
        desc: "Use /moa in chat or configure provider arrays in Advanced JSON.",
        control: K.button("Open Advanced JSON", {
          onClick: function () {
            S.tab = "config-advanced";
            vk.state.settingsTab = "config-advanced";
            vk.refreshView();
          }
        })
      })
    ]));
    return box;
  }

  /* --- Chat / Appearance / Workspace / Safety / Browser --- */

  function buildChat(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const c = cfg.context || {};
    const strategy = makeSelect({
      value: c.strategy || "managed",
      options: [{ value: "recent", label: "recent" }, { value: "managed", label: "managed" }]
    });
    const retain = makeInput({ value: c.recent_messages_to_retain == null ? 12 : c.recent_messages_to_retain, type: "number" });
    const chars = makeInput({ value: c.max_recent_chars == null ? 12000 : c.max_recent_chars, type: "number" });
    const threshold = makeInput({ value: c.compaction_threshold_ratio == null ? 0.8 : c.compaction_threshold_ratio, type: "number" });
    const maxSteps = makeInput({ value: cfg.max_steps == null ? "" : cfg.max_steps, type: "number" });
    const deadline = makeInput({ value: cfg.turn_deadline_secs == null ? "" : cfg.turn_deadline_secs, type: "number" });
    const learning = makeInput({ value: cfg.learning_review_every == null ? "" : cfg.learning_review_every, type: "number" });
    const nudge = makeInput({ value: cfg.memory_nudge_interval == null ? "" : cfg.memory_nudge_interval, type: "number" });

    box.appendChild(settingGroup("Context management", [
      settingRow({ label: "Context strategy", desc: "How conversation history is compacted when nearing limits.", control: strategy }),
      settingRow({ label: "Recent messages to retain", desc: "Minimum number of recent messages preserved during compaction.", control: retain }),
      settingRow({ label: "Max recent chars", desc: "Character budget for retained recent messages.", control: chars }),
      settingRow({ label: "Compaction threshold ratio", desc: "Fraction of context window that triggers compaction (0.0 – 1.0).", control: threshold })
    ]));

    box.appendChild(settingGroup("Turn & learning intervals", [
      settingRow({ label: "Max steps", desc: "Maximum steps per assistant turn.", control: maxSteps }),
      settingRow({ label: "Turn deadline (secs)", desc: "Maximum duration for a single turn.", control: deadline }),
      settingRow({ label: "Learning review every", desc: "Number of turns between automatic learning reviews.", control: learning }),
      settingRow({ label: "Memory nudge interval", desc: "Interval for memory extraction nudges.", control: nudge })
    ]));

    box.appendChild(actionBar([
      K.button("Save chat settings", {
        primary: true,
        onClick: function () {
          savePatch(vk, {
            context: {
              strategy: strategy.value,
              recent_messages_to_retain: Number(retain.value),
              max_recent_chars: Number(chars.value),
              compaction_threshold_ratio: Number(threshold.value)
            },
            max_steps: Number(maxSteps.value),
            turn_deadline_secs: Number(deadline.value),
            learning_review_every: Number(learning.value),
            memory_nudge_interval: Number(nudge.value)
          }, "Chat settings saved");
        }
      })
    ]));
    return box;
  }

  function buildAppearance(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const theme = cfg.theme || {};
    const layout = cfg.layout || {};
    const appPrefs = loadPrefs(APPEARANCE_KEY, {
      themeMode: document.documentElement.getAttribute("data-theme") || "dark",
      accent: "#4a84fe",
      density: layout.density || "comfortable",
      tabs: layout.tabs !== false,
      status: layout.status !== false,
      shortcuts: layout.shortcuts !== false
    });
    applyAppearancePrefs(appPrefs);

    const surfaceTheme = makeSelect({
      value: appPrefs.themeMode || "dark",
      options: [
        { value: "dark", label: "Dark (Hermes Ink)" },
        { value: "light", label: "Light (GitHub Paper)" }
      ]
    });
    surfaceTheme.addEventListener("change", function () {
      appPrefs.themeMode = surfaceTheme.value;
      savePrefs(APPEARANCE_KEY, appPrefs);
      applyAppearancePrefs(appPrefs);
    });

    const preset = makeSelect({
      value: theme.preset || "vikram",
      options: ["vikram", "midnight", "forest", "mono", "neon", "ocean", "rose", "solar"].map(function (v) { return { value: v, label: v }; })
    });
    const layoutPreset = makeSelect({
      value: layout.preset || "classic",
      options: ["classic", "focus", "wide", "compact"].map(function (v) { return { value: v, label: v }; })
    });
    const density = makeSelect({
      value: appPrefs.density || layout.density || "comfortable",
      options: [
        { value: "comfortable", label: "Comfortable" },
        { value: "compact", label: "Compact" }
      ]
    });
    density.addEventListener("change", function () {
      appPrefs.density = density.value;
      savePrefs(APPEARANCE_KEY, appPrefs);
      applyAppearancePrefs(appPrefs);
    });

    const accentWrap = K.makeNode("div", "vk-settings-accent-picker");
    accentWrap.style.display = "flex";
    accentWrap.style.flexWrap = "wrap";
    accentWrap.style.gap = "6px";
    const accentButtons = [];
    function syncAccentButtons() {
      accentButtons.forEach(function (entry) {
        const active = String(appPrefs.accent).toLowerCase() === entry.value.toLowerCase();
        entry.btn.classList.toggle("is-active", active);
        entry.btn.style.borderColor = active ? entry.value : "var(--surface-border, #34384e)";
        entry.btn.style.background = active ? "rgba(255, 255, 255, 0.08)" : "transparent";
      });
    }
    ACCENT_COLORS.forEach(function (c) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "vk-settings-accent-btn";
      btn.style.display = "inline-flex";
      btn.style.alignItems = "center";
      btn.style.gap = "6px";
      btn.style.padding = "4px 9px";
      btn.style.borderRadius = "6px";
      btn.style.border = "1px solid var(--surface-border, #34384e)";
      btn.style.fontSize = "12px";
      btn.style.color = "var(--text-primary, #a1a8cb)";
      btn.style.cursor = "pointer";
      const dot = document.createElement("span");
      dot.style.width = "10px";
      dot.style.height = "10px";
      dot.style.borderRadius = "999px";
      dot.style.background = c.value;
      dot.style.display = "inline-block";
      btn.appendChild(dot);
      btn.appendChild(document.createTextNode(c.label));
      btn.addEventListener("click", function () {
        appPrefs.accent = c.value;
        appPrefs.accentChosen = true;
        savePrefs(APPEARANCE_KEY, appPrefs);
        applyAppearancePrefs(appPrefs);
        syncAccentButtons();
      });
      accentButtons.push({ value: c.value, btn: btn });
      accentWrap.appendChild(btn);
    });
    syncAccentButtons();

    const panels = makeInput({ value: layout.panels || "hidden" });
    const tabs = makeSwitch({
      checked: appPrefs.tabs !== false,
      onChange: function (v) {
        appPrefs.tabs = v;
        savePrefs(APPEARANCE_KEY, appPrefs);
        applyAppearancePrefs(appPrefs);
      }
    });
    const status = makeSwitch({
      checked: appPrefs.status !== false,
      onChange: function (v) {
        appPrefs.status = v;
        savePrefs(APPEARANCE_KEY, appPrefs);
        applyAppearancePrefs(appPrefs);
      }
    });
    const shortcuts = makeSwitch({
      checked: appPrefs.shortcuts !== false,
      onChange: function (v) {
        appPrefs.shortcuts = v;
        savePrefs(APPEARANCE_KEY, appPrefs);
        applyAppearancePrefs(appPrefs);
      }
    });

    box.appendChild(settingGroup("Theme & layout", [
      settingRow({ label: "Surface theme", desc: "Hermes dark ink or clean light surface.", control: surfaceTheme }),
      settingRow({ label: "Accent color", desc: "Live desktop accent highlight color.", control: accentWrap }),
      settingRow({ label: "Theme preset", desc: "Runtime color theme preset.", control: preset }),
      settingRow({ label: "Layout preset", desc: "Workspace panel arrangement preset.", control: layoutPreset }),
      settingRow({ label: "Density", desc: "Spacing density for lists and messages.", control: density }),
      settingRow({ label: "Panels", desc: "Default side panel visibility state.", control: panels })
    ]));

    box.appendChild(settingGroup("Chrome visibility", [
      settingRow({ label: "Show tabs", desc: "Display session tabs in the top bar.", control: tabs.el }),
      settingRow({ label: "Show status", desc: "Display runtime status indicators.", control: status.el }),
      settingRow({ label: "Show shortcuts", desc: "Display keyboard shortcut hints.", control: shortcuts.el })
    ]));

    box.appendChild(actionBar([
      K.button("Save appearance settings", {
        primary: true,
        onClick: function () {
          appPrefs.density = density.value;
          savePrefs(APPEARANCE_KEY, appPrefs);
          applyAppearancePrefs(appPrefs);
          savePatch(vk, {
            theme: { preset: preset.value },
            layout: {
              preset: layoutPreset.value,
              density: density.value,
              panels: panels.value,
              tabs: tabs.checked,
              status: status.checked,
              shortcuts: shortcuts.checked
            }
          }, "Appearance settings saved");
        }
      })
    ]));
    return box;
  }

  function buildWorkspace(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const root = makeInput({ value: cfg.workspace_root || "", placeholder: "/path/to/workspace", mono: true });
    const usageMode = makeSelect({
      value: cfg.usage_mode || "owner",
      options: ["owner", "team", "users"].map(function (v) { return { value: v, label: v }; })
    });
    const companion = makeSelect({
      value: cfg.companion || "off",
      options: ["off", "docked", "cursor"].map(function (v) { return { value: v, label: v }; })
    });
    const companionForm = makeSelect({
      value: cfg.companion_form || "sphere",
      options: ["sphere", "cursor"].map(function (v) { return { value: v, label: v }; })
    });

    box.appendChild(settingGroup("Workspace & companion", [
      settingRow({ label: "Workspace root", desc: "Default working directory for tools and file operations.", control: root }),
      settingRow({ label: "Usage mode", desc: "Access scope for workspace sessions.", control: usageMode }),
      settingRow({ label: "Companion", desc: "Desktop companion overlay mode.", control: companion }),
      settingRow({ label: "Companion form", desc: "Visual style of the companion indicator.", control: companionForm })
    ]));

    box.appendChild(actionBar([
      K.button("Save workspace settings", {
        primary: true,
        onClick: function () {
          savePatch(vk, {
            workspace_root: root.value.trim(),
            usage_mode: usageMode.value,
            companion: companion.value,
            companion_form: companionForm.value
          }, "Workspace settings saved");
        }
      })
    ]));
    return box;
  }

  function buildSafety(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const sec = cfg.security || {};
    const mode = makeSelect({
      value: cfg.mode || "ask",
      options: ["ask", "accept-edits", "plan", "auto", "unattended", "bypass", "allow-list"].map(function (v) { return { value: v, label: v }; })
    });
    const sandboxEnabled = makeSwitch({ checked: !(sec.sandbox && sec.sandbox.enabled === false) });
    const allowNetwork = makeSwitch({ checked: !!(sec.sandbox && sec.sandbox.allow_network) });
    const disableBypass = makeSwitch({ checked: !!sec.disable_bypass });
    const disableAutoApprove = makeSwitch({ checked: !!sec.disable_auto_approve });
    const disableAlwaysAllow = makeSwitch({ checked: !!sec.disable_always_allow });

    box.appendChild(settingGroup("Approvals & sandbox", [
      settingRow({ label: "Permission mode", desc: "Controls when tool calls require explicit user approval.", control: mode }),
      settingRow({ label: "Sandbox enabled", desc: "Isolate command execution inside the runtime sandbox.", control: sandboxEnabled.el }),
      settingRow({ label: "Sandbox allows network", desc: "Permit outbound network requests from sandboxed commands.", control: allowNetwork.el })
    ]));

    box.appendChild(settingGroup("Guardrails", [
      settingRow({ label: "Disable bypass mode", desc: "Prevent switching to unrestricted bypass approval mode.", control: disableBypass.el }),
      settingRow({ label: "Disable auto-approve", desc: "Require confirmation instead of auto-approving edits.", control: disableAutoApprove.el }),
      settingRow({ label: "Disable always-allow", desc: "Disallow persistent always-allow rules for tools.", control: disableAlwaysAllow.el })
    ]));

    box.appendChild(actionBar([
      K.button("Save safety settings", {
        primary: true,
        onClick: function () {
          savePatch(vk, {
            mode: mode.value,
            security: {
              sandbox: { enabled: sandboxEnabled.checked, allow_network: allowNetwork.checked },
              disable_bypass: disableBypass.checked,
              disable_auto_approve: disableAutoApprove.checked,
              disable_always_allow: disableAlwaysAllow.checked
            }
          }, "Safety settings saved");
        }
      })
    ]));

    const rulesHost = K.makeNode("div");
    box.appendChild(rulesHost);

    function formatResource(res) {
      if (!res) return "";
      if (typeof res === "string") return res === "Any" ? "*" : res;
      if (res.Exact != null) return String(res.Exact);
      if (res.Subtree != null) return String(res.Subtree) + "/**";
      if (res.Prefix != null) return String(res.Prefix) + " *";
      return JSON.stringify(res);
    }

    function formatAllowRule(rule, idx) {
      if (typeof rule === "string") return { title: rule, desc: "Rule #" + (idx + 1) };
      if (rule && typeof rule === "object") {
        const actions = Array.isArray(rule.actions) ? rule.actions.join(", ") : (rule.action || "");
        const res = formatResource(rule.resource);
        const title = [actions, rule.verb_prefix, res].filter(Boolean).join(" · ") || JSON.stringify(rule);
        const outcome = rule.outcome ? (typeof rule.outcome === "string" ? rule.outcome : JSON.stringify(rule.outcome)) : "Allow";
        return { title: title, desc: "Rule #" + (idx + 1) + " · " + outcome };
      }
      return { title: String(rule), desc: "Rule #" + (idx + 1) };
    }

    function openAddAllowRuleModal() {
      K.openModal({
        title: "Add permission allow-rule",
        sub: "Add an amendment rule for allow-list mode.",
        render: function (mBody, close) {
          const amendment = K.field({
            label: "Rule amendment",
            value: "",
            placeholder: "e.g. Allow bash: cargo test *",
            mono: true
          });
          mBody.appendChild(amendment.wrap);
          mBody.appendChild(K.button("Add rule", {
            primary: true,
            onClick: async function () {
              const val = amendment.value.trim();
              if (!val) return;
              try {
                await vk.invoke("allow_rule", {
                  sessionId: vk.state.activeSessionId || "",
                  amendment: val
                });
                close();
                K.toast("Allow rule added", { kind: "ok" });
                loadAllowRules();
              } catch (e) {
                vk.showError("Add rule failed", e);
              }
            }
          }));
        }
      });
    }

    function loadAllowRules() {
      rulesHost.textContent = "";
      rulesHost.appendChild(K.loadingState("Loading allow-rules…"));
      vk.invoke("allow_list").then(function (items) {
        rulesHost.textContent = "";
        const arr = Array.isArray(items) ? items : [];
        const rows = [
          settingRow({
            label: "Permission Allow-Rules",
            desc: "Persistent allow-rules evaluated when running in allow-list mode.",
            control: K.button("Add rule", {
              primary: true,
              small: true,
              icon: "plus",
              onClick: openAddAllowRuleModal
            })
          })
        ];
        if (!arr.length) {
          rulesHost.appendChild(settingGroup("Permission Allow-Rules (0)", rows));
          rulesHost.appendChild(K.emptyState("shield", "No allow-rules configured", "Add a rule to permit specific tools or commands."));
          return;
        }
        arr.forEach(function (rule, idx) {
          const info = formatAllowRule(rule, idx);
          const removeBtn = K.button("Remove", {
            small: true,
            danger: true,
            onClick: async function () {
              try {
                await vk.invoke("unallow_rule", { index: idx });
                K.toast("Allow rule removed", { kind: "ok" });
                loadAllowRules();
              } catch (e) {
                vk.showError("Remove rule failed", e);
              }
            }
          });
          rows.push(settingRow({
            label: info.title,
            desc: info.desc,
            control: removeBtn
          }));
        });
        rulesHost.appendChild(settingGroup("Permission Allow-Rules (" + arr.length + ")", rows));
      }, function (e) {
        rulesHost.textContent = "";
        rulesHost.appendChild(K.errorState(vk.errorText(e)));
      });
    }

    loadAllowRules();
    return box;
  }

  function buildBrowser(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const sandboxOn = !(cfg.security && cfg.security.sandbox && cfg.security.sandbox.enabled === false);
    const netOn = !!(cfg.security && cfg.security.sandbox && cfg.security.sandbox.allow_network);
    box.appendChild(settingGroup("Browser runtime", [
      settingRow({ label: "Workspace root", desc: "Directory accessible to browser and file tools.", control: K.makeNode("span", "vk-settings-value-pill", cfg.workspace_root || "—") }),
      settingRow({ label: "Sandbox enabled", desc: "Managed under Safety settings.", control: K.makeNode("span", "vk-settings-value-pill", sandboxOn ? "Enabled" : "Disabled") }),
      settingRow({ label: "Network access", desc: "Outbound network status in sandbox.", control: K.makeNode("span", "vk-settings-value-pill", netOn ? "Allowed" : "Restricted") })
    ]));
    box.appendChild(K.banner("info", "Browser tools", "Browser tool behavior is governed by runtime config and Safety sandbox rules."));
    return box;
  }

  /* --- Passwords & Vault --- */

  function buildVault(vk) {
    const box = K.makeNode("div", "vk-settings-pane");
    const env = Array.isArray(S.env) ? S.env : [];

    box.appendChild(settingGroup("Vault actions", [
      settingRow({
        label: "Environment secrets",
        desc: "Secrets are stored in Vikram's private .env store and never displayed after saving.",
        control: K.button("Add / update secret", {
          primary: true,
          small: true,
          icon: "plus",
          onClick: function () { openEnvModal(vk, null); }
        })
      })
    ]));

    if (!env.length) {
      box.appendChild(K.emptyState("lock-keyhole", "No secrets configured", "Add API keys or tokens to store them in .env."));
    } else {
      const rows = env.map(function (item) {
        const k = item.key || item.name || String(item);
        const present = item.present !== false;
        const badge = K.makeNode("span", "vk-settings-status-pill" + (present ? " is-ok" : ""), present ? "Set" : "Missing");
        const editBtn = K.button("Update", { small: true, onClick: function () { openEnvModal(vk, { name: k, present: present }); } });
        return settingRow({
          label: k,
          desc: item.source || "env",
          control: [badge, editBtn]
        });
      });
      box.appendChild(settingGroup("Stored keys & secrets (" + env.length + ")", rows));
    }
    return box;
  }

  function openEnvModal(vk, item) {
    K.openModal({
      title: item ? "Update secret" : "Set environment secret",
      sub: "Stored in $VIKRAM_HOME/.env. Value is not displayed after save.",
      render: function (body, close) {
        const name = K.field({ label: "Variable name", value: item ? (item.name || item.key || "") : "", placeholder: "OPENAI_API_KEY" });
        const value = K.field({ label: "Secret value", value: "", placeholder: item && item.present ? "(enter new value)" : "sk-...", type: "password" });
        body.appendChild(name.wrap);
        body.appendChild(value.wrap);
        body.appendChild(K.button("Save secret", {
          primary: true,
          onClick: async function () {
            const n = name.value.trim();
            if (!n) return;
            try {
              await vk.invoke("env_set", { name: n, value: value.value });
              close();
              K.toast("Secret saved", { kind: "ok" });
              S.env = await vk.invoke("env_list");
              vk.refreshView();
            } catch (e) {
              vk.showError("Save failed", e);
            }
          }
        }));
      }
    });
  }

  /* --- Memory & Context --- */

  function buildMemory(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const memProvider = makeInput({ value: cfg.memory_provider || "builtin" });
    const ctx = cfg.context || {};
    const strategy = makeSelect({
      value: ctx.strategy || "managed",
      options: [{ value: "managed", label: "managed" }, { value: "recent", label: "recent" }]
    });

    box.appendChild(settingGroup("Memory configuration", [
      settingRow({ label: "Memory provider", desc: "Storage backend used for persistent memory records.", control: memProvider }),
      settingRow({ label: "Context strategy", desc: "Context compaction strategy for long conversations.", control: strategy })
    ]));

    box.appendChild(actionBar([
      K.button("New memory record", { small: true, icon: "plus", onClick: function () { openMemory(vk, null); } }),
      K.button("Save memory settings", {
        primary: true,
        onClick: function () {
          savePatch(vk, {
            memory_provider: memProvider.value.trim() || "builtin",
            context: { strategy: strategy.value.trim() || "managed" }
          }, "Memory settings saved");
        }
      })
    ]));

    const list = K.makeNode("div");
    list.appendChild(K.loadingState("Loading memory…"));
    box.appendChild(list);
    vk.invoke("memory_list").then(function (items) {
      list.textContent = "";
      const arr = Array.isArray(items) ? items : [];
      if (!arr.length) {
        list.appendChild(K.emptyState("database", "No memory records", "Saved memory records will appear here."));
        return;
      }
      const rows = arr.map(function (m) {
        return K.listRow({
          icon: "database",
          label: m.key || "(key)",
          desc: m.scope || "scope",
          value: K.shortText(m.value || "", 80),
          onClick: function () { openMemory(vk, m); }
        });
      });
      list.appendChild(K.sectionBlock("Memory records (" + arr.length + ")", rows));
    }, function (e) {
      list.textContent = "";
      list.appendChild(K.errorState(vk.errorText(e)));
    });
    return box;
  }

  function openMemory(vk, item) {
    K.openModal({
      title: item ? "Memory record" : "New memory record",
      sub: item ? (item.scope || "") : "Save a memory record.",
      wide: true,
      render: function (body, close) {
        const key = K.field({ label: "Key", value: item ? item.key : "" });
        const scope = K.field({ label: "Scope", value: item ? item.scope : "global" });
        const value = K.field({ label: "Value", kind: "textarea", rows: 8, value: item ? item.value : "", mono: true });
        body.appendChild(key.wrap);
        body.appendChild(scope.wrap);
        body.appendChild(value.wrap);
        const bar = K.toolbar([
          K.button("Save", {
            primary: true,
            onClick: async function () {
              try {
                await vk.invoke("memory_save", { key: key.value.trim(), value: value.value, scope: scope.value.trim() || "global" });
                close();
                K.toast("Memory saved", { kind: "ok" });
                vk.refreshView();
              } catch (e) { vk.showError("Save failed", e); }
            }
          })
        ]);
        if (item) {
          bar.appendChild(K.button("Delete", {
            danger: true,
            onClick: async function () {
              const ok = await K.confirmDialog({ title: "Delete memory?", text: "Delete " + item.key + "?", danger: true, confirmLabel: "Delete" });
              if (!ok) return;
              try {
                await vk.invoke("memory_delete", { key: item.key, scope: item.scope || "global" });
                close();
                K.toast("Memory deleted", { kind: "ok" });
                vk.refreshView();
              } catch (e) { vk.showError("Delete failed", e); }
            }
          }));
        }
        body.appendChild(bar);
      }
    });
  }

  /* --- Voice --- */

  function buildVoice() {
    const box = K.makeNode("div", "vk-settings-pane");
    const voiceKey = "vikram.desktop.voice";
    const voice = loadPrefs(voiceKey, { mode: "browser", lang: "en-US", auto_paste: true });
    const mode = makeSelect({
      value: voice.mode || "browser",
      options: [{ value: "browser", label: "Browser SpeechRecognition" }, { value: "offline", label: "Offline" }, { value: "disabled", label: "Disabled" }]
    });
    const lang = makeInput({ value: voice.lang || "en-US", placeholder: "en-US" });
    const autoPaste = makeSwitch({ checked: voice.auto_paste !== false });

    box.appendChild(settingGroup("Dictation", [
      settingRow({ label: "Dictation mode", desc: "Speech-to-text mode used by the composer mic button.", control: mode }),
      settingRow({ label: "Language", desc: "BCP-47 language code for transcription (e.g. en-US).", control: lang }),
      settingRow({ label: "Auto-insert transcription", desc: "Automatically insert recognized speech into the composer.", control: autoPaste.el })
    ]));

    box.appendChild(actionBar([
      K.button("Save voice settings", {
        primary: true,
        onClick: function () {
          savePrefs(voiceKey, {
            mode: mode.value.trim() || "browser",
            lang: lang.value.trim() || "en-US",
            auto_paste: autoPaste.checked
          });
          K.toast("Voice settings saved", { kind: "ok" });
        }
      })
    ]));
    return box;
  }

  /* --- Advanced & System Info --- */

  function isSecretKey(key) {
    return /(token|secret|password|api[_-]?key|credential|auth|private[_-]?key|bearer)/i.test(String(key || ""));
  }
  function redactConfig(value, keyName) {
    if (Array.isArray(value)) return value.map(function (v) { return redactConfig(v, keyName); });
    if (value && typeof value === "object") {
      const out = {};
      Object.keys(value).forEach(function (k) {
        out[k] = redactConfig(value[k], k);
      });
      return out;
    }
    if (keyName && isSecretKey(keyName)) {
      if (value === null || value === undefined || value === "") return value;
      return "***REDACTED***";
    }
    return value;
  }
  function containsRedacted(value) {
    if (value === "***REDACTED***") return true;
    if (Array.isArray(value)) return value.some(containsRedacted);
    if (value && typeof value === "object") return Object.keys(value).some(function (k) { return containsRedacted(value[k]); });
    return false;
  }

  function buildAdvanced(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    let revealed = false;

    const sysHost = K.makeNode("div");
    sysHost.appendChild(K.loadingState("Loading system info…"));
    box.appendChild(sysHost);
    vk.invoke("system_info").then(function (info) {
      S._system = info || {};
      sysHost.textContent = "";
      const daemon = info.daemon || {};
      sysHost.appendChild(settingGroup("System & paths", [
        settingRow({ label: "App version", desc: "Platform: " + (info.platform || "—"), control: K.makeNode("span", "vk-settings-value-pill", info.appVersion || vk.state.appVersion || "—") }),
        settingRow({ label: "Backend / Mode", desc: "Daemon status: " + (daemon.status || "—"), control: K.makeNode("span", "vk-settings-value-pill", (info.backend || "—") + " · " + (info.mode || "—")) }),
        settingRow({ label: "Config path", desc: info.databasePath ? ("DB: " + info.databasePath) : "", control: K.makeNode("span", "vk-settings-value-pill is-mono", info.configPath || "—") })
      ]));
    }, function (e) {
      sysHost.textContent = "";
      sysHost.appendChild(K.errorState(vk.errorText(e)));
    });

    box.appendChild(K.banner("warn", "Raw JSON config", "Edits are merged into config.json via config_update. Unknown keys are rejected by backend validation. Secret-like fields are masked by default."));
    const raw = K.field({ label: "Config JSON (merge patch)", kind: "textarea", rows: 16, value: JSON.stringify(redactConfig(cfg), null, 2), mono: true });
    box.appendChild(raw.wrap);

    const revealSwitch = makeSwitch({
      checked: false,
      onChange: function (v) {
        revealed = v;
        raw.value = JSON.stringify(v ? (S.effective || S.config || {}) : redactConfig(S.effective || S.config || {}), null, 2);
      }
    });
    box.appendChild(settingGroup("Visibility", [
      settingRow({ label: "Show secret-like values", desc: "Off by default to avoid accidental leakage.", control: revealSwitch.el })
    ]));

    box.appendChild(actionBar([
      K.button("Copy JSON", { onClick: function () { K.copyText(raw.value); } }),
      K.button("Reload from disk", {
        onClick: async function () {
          try {
            await vk.invoke("config_reload");
            await loadCore(vk, true);
            raw.value = JSON.stringify(revealed ? (S.effective || S.config || {}) : redactConfig(S.effective || S.config || {}), null, 2);
          } catch (e) { vk.showError("Reload failed", e); }
        }
      }),
      K.button("Apply JSON patch", {
        primary: true,
        onClick: function () {
          let patch;
          try { patch = JSON.parse(raw.value); } catch (e) { vk.showError("Invalid JSON", e); return; }
          if (containsRedacted(patch)) {
            vk.showError("Refusing to apply", "Config contains ***REDACTED*** placeholders. Reveal secrets or remove masked fields before applying.");
            return;
          }
          savePatch(vk, patch, "Config updated");
        }
      })
    ]));
    return box;
  }

  /* --- Notifications --- */

  function buildNotifications() {
    const box = K.makeNode("div", "vk-settings-pane");
    const key = "vikram.desktop.notifications";
    const prefs = loadPrefs(key, { desktop: false, sound: false, turnDone: true, onError: true });
    const d = makeSwitch({
      checked: !!prefs.desktop,
      onChange: function (v) {
        prefs.desktop = v;
        savePrefs(key, prefs);
        if (v && typeof window.Notification === "function" && window.Notification.permission === "default") {
          window.Notification.requestPermission().catch(function () {});
        }
      }
    });
    const s = makeSwitch({ checked: !!prefs.sound, onChange: function (v) { prefs.sound = v; savePrefs(key, prefs); } });
    const t = makeSwitch({ checked: !!prefs.turnDone, onChange: function (v) { prefs.turnDone = v; savePrefs(key, prefs); } });
    const e = makeSwitch({ checked: prefs.onError !== false, onChange: function (v) { prefs.onError = v; savePrefs(key, prefs); } });

    box.appendChild(settingGroup("Desktop alerts", [
      settingRow({ label: "Desktop notifications", desc: "Local UI preference for OS notification delivery.", control: d.el }),
      settingRow({ label: "Notification sounds", desc: "Local UI preference for alert sounds.", control: s.el }),
      settingRow({ label: "Notify on turn completion", desc: "Alert when an assistant turn finishes.", control: t.el }),
      settingRow({ label: "Notify on errors", desc: "Alert when a tool or model request errors.", control: e.el })
    ]));
    return box;
  }

  /* --- Billing & Usage --- */

  function buildBilling(vk) {
    const box = K.makeNode("div", "vk-settings-pane");
    const list = K.makeNode("div");
    list.appendChild(K.loadingState("Loading spend & usage overview…"));
    box.appendChild(list);
    vk.invoke("usage_overview").then(function (data) {
      list.textContent = "";
      const totals = (data && data.totals) || {};
      list.appendChild(settingGroup("Usage & estimated spend", [
        settingRow({ label: "Estimated USD", desc: "Cost state: " + (totals.costState || "—"), control: K.makeNode("span", "vk-settings-value-pill", totals.estimatedCostUsd == null ? "—" : "$" + Number(totals.estimatedCostUsd).toFixed(4)) }),
        settingRow({ label: "Total tokens", desc: "Prompt: " + K.fmtNumber(totals.promptTokens) + " · Completion: " + K.fmtNumber(totals.completionTokens), control: K.makeNode("span", "vk-settings-value-pill", K.fmtNumber(totals.totalTokens)) }),
        settingRow({ label: "Total requests", desc: "Measured: " + K.fmtNumber(totals.measuredRequests) + " · Cache read: " + K.fmtNumber(totals.cacheReadTokens), control: K.makeNode("span", "vk-settings-value-pill", K.fmtNumber(totals.requests)) })
      ]));

      const sessions = (data && Array.isArray(data.sessions)) ? data.sessions : [];
      if (!sessions.length) {
        list.appendChild(K.emptyState("credit-card", "No usage recorded yet", "Session token and cost usage appears after model calls."));
        return;
      }
      const rows = sessions.slice(0, 30).map(function (s) {
        return K.listRow({
          icon: "activity",
          label: s.title || s.sessionId || "session",
          desc: K.fmtNumber(s.totalTokens) + " tokens",
          value: s.estimatedCostUsd == null ? "unpriced" : "$" + Number(s.estimatedCostUsd).toFixed(4),
          onClick: function () { openUsageSession(vk, s.sessionId); }
        });
      });
      list.appendChild(K.sectionBlock("Per-session usage (" + sessions.length + ")", rows));
      if (data && data.truncated) list.appendChild(K.banner("info", "Truncated", "Showing a subset of sessions with usage (" + data.totalSessionsWithUsage + " total)."));
    }, function (e) {
      list.textContent = "";
      list.appendChild(K.errorState(vk.errorText(e)));
    });
    return box;
  }

  function openUsageSession(vk, sessionId) {
    K.openModal({
      title: "Session usage",
      sub: sessionId,
      wide: true,
      render: function (body) {
        body.appendChild(K.loadingState("Loading usage detail…"));
        vk.invoke("usage_session", { sessionId: sessionId, limit: 200 }).then(function (detail) {
          body.textContent = "";
          detail = detail || {};
          const totals = detail.totals || {};
          body.appendChild(K.sectionBlock("Totals", [
            K.listRow({ icon: "activity", label: "Total tokens", value: K.fmtNumber(totals.totalTokens) }),
            K.listRow({ icon: "activity", label: "Prompt", value: K.fmtNumber(totals.promptTokens) }),
            K.listRow({ icon: "activity", label: "Completion", value: K.fmtNumber(totals.completionTokens) })
          ]));
          const rows = (detail.rows || []).map(function (r) {
            return K.listRow({ icon: "dot-grid", label: r.model || "model", desc: r.provider || "", value: K.fmtNumber(r.totalTokens) + " tok" });
          });
          body.appendChild(K.sectionBlock("Requests", rows.length ? rows : [K.emptyState("activity", "No rows", "No usage rows for this session.")]));
        }, function (e) {
          body.textContent = "";
          body.appendChild(K.errorState(vk.errorText(e)));
        });
      }
    });
  }

  /* --- Providers --- */

  function buildProviders(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const provider = makeInput({ value: cfg.provider || "openai", placeholder: "openai / anthropic" });
    const baseUrl = makeInput({ value: cfg.base_url || "", placeholder: "https://...", mono: true });
    const apiKeyEnv = makeInput({ value: cfg.api_key_env || "", placeholder: "OPENAI_API_KEY", mono: true });

    box.appendChild(settingGroup("Active provider", [
      settingRow({ label: "Provider kind", desc: "Protocol adapter for the active provider.", control: provider }),
      settingRow({ label: "Base URL", desc: "Endpoint URL for API requests.", control: baseUrl }),
      settingRow({ label: "API key env var", desc: "Environment variable containing the API key.", control: apiKeyEnv })
    ]));

    box.appendChild(actionBar([
      K.button("Apply active provider", {
        primary: true,
        onClick: async function () {
          try {
            await vk.invoke("set_provider", {
              baseUrl: baseUrl.value.trim(),
              apiKeyEnv: apiKeyEnv.value.trim(),
              provider: provider.value.trim() || "openai"
            });
            K.toast("Provider updated", { kind: "ok" });
            loadCore(vk, true);
          } catch (e) {
            vk.showError("Provider update failed", e);
          }
        }
      })
    ]));

    const p = Array.isArray(cfg.providers) ? cfg.providers : [];
    if (p.length) {
      const rows = p.map(function (item) {
        return K.listRow({ icon: "server", label: item.name || item.provider || "provider", desc: item.base_url || "", value: item.model || "", pill: item.provider || "provider" });
      });
      box.appendChild(K.sectionBlock("Configured providers", rows));
    }
    return box;
  }

  /* --- Gateways & Connections --- */

  function buildGateway(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const conn = cfg.connection || {};
    const mode = makeInput({ value: conn.mode || "local" });
    const name = makeInput({ value: conn.name || "" });
    const remote = makeInput({ value: conn.remote_url || "", mono: true });
    const tokenEnv = makeInput({ value: conn.token_env || "", mono: true });

    box.appendChild(settingGroup("Runtime connection", [
      settingRow({ label: "Connection mode", desc: "Local daemon or remote gateway URL.", control: mode }),
      settingRow({ label: "Profile name", desc: "Optional connection profile identifier.", control: name }),
      settingRow({ label: "Remote URL", desc: "Remote Vikram gateway endpoint.", control: remote }),
      settingRow({ label: "Token env var", desc: "Environment variable holding the gateway auth token.", control: tokenEnv })
    ]));

    box.appendChild(actionBar([
      K.button("Save connection", {
        primary: true,
        onClick: function () {
          savePatch(vk, {
            connection: {
              mode: mode.value.trim() || "local",
              name: name.value.trim(),
              remote_url: remote.value.trim(),
              token_env: tokenEnv.value.trim()
            }
          }, "Connection settings saved");
        }
      })
    ]));

    const list = K.makeNode("div");
    list.appendChild(K.loadingState("Loading gateway platforms…"));
    box.appendChild(list);
    vk.invoke("gateway_platforms").then(function (items) {
      list.textContent = "";
      const arr = Array.isArray(items) ? items : [];
      if (!arr.length) {
        list.appendChild(K.emptyState("radio", "No gateway platforms reported", "Gateway config has no platforms to show."));
        return;
      }
      const rows = arr.map(function (p) {
        const sw = makeSwitch({
          checked: !!p.enabled,
          onChange: async function (next) {
            try {
              await vk.invoke("gateway_set_enabled", { platform: p.name, enabled: next });
              K.toast("Gateway updated", { kind: "ok" });
              vk.refreshView();
            } catch (e) {
              sw.checked = !next;
              vk.showError("Update failed", e);
            }
          }
        });
        const credBtn = K.button("Set credential", { small: true, onClick: function () { setGatewayCredential(vk, p); } });
        return settingRow({
          label: p.name,
          desc: ((p.fields || []).join(", ") || "No credential fields") + " · " + (p.configured ? "configured" : "not configured"),
          control: [credBtn, sw.el]
        });
      });
      list.appendChild(settingGroup("Messaging gateways", rows));
    }, function (e) {
      list.textContent = "";
      list.appendChild(K.errorState(vk.errorText(e)));
    });
    return box;
  }

  function setGatewayCredential(vk, platform) {
    K.openModal({
      title: "Set gateway credential",
      sub: platform.name,
      render: function (body, close) {
        if (!(platform.fields || []).length) {
          body.appendChild(K.errorState("No credential fields reported for this platform."));
          return;
        }
        const fieldName = K.field({
          label: "Field",
          kind: "select",
          value: (platform.fields || [])[0] || "",
          options: (platform.fields || []).map(function (f) { return { value: f, label: f }; })
        });
        const value = K.field({ label: "Value", type: "password", placeholder: "secret value" });
        body.appendChild(fieldName.wrap);
        body.appendChild(value.wrap);
        body.appendChild(K.button("Save credential", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("gateway_set_credential", { platform: platform.name, field: fieldName.value, value: value.value });
              close();
              K.toast("Credential saved", { kind: "ok" });
              vk.refreshView();
            } catch (e) { vk.showError("Save failed", e); }
          }
        }));
      }
    });
  }

  /* --- Web access --- */

  function buildWebAccess(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const web = cfg.web || {};
    box.appendChild(settingGroup("Web listener", [
      settingRow({ label: "Listen address", desc: "Bind address for the web server.", control: K.makeNode("span", "vk-settings-value-pill is-mono", web.listen || "—") }),
      settingRow({ label: "Port", desc: "Listening port.", control: K.makeNode("span", "vk-settings-value-pill", web.port == null ? "—" : String(web.port)) }),
      settingRow({ label: "Public access", desc: "Whether external hosts are permitted.", control: K.makeNode("span", "vk-settings-value-pill", web.public ? "Enabled" : "Disabled") }),
      settingRow({ label: "Trust proxy", desc: "Honor X-Forwarded-* headers.", control: K.makeNode("span", "vk-settings-value-pill", web.trust_proxy ? "Enabled" : "Disabled") }),
      settingRow({ label: "User permission", desc: "Default permission level for web users.", control: K.makeNode("span", "vk-settings-value-pill", web.user_permission || "—") }),
      settingRow({ label: "Allow host", desc: "Allowed Host header pattern.", control: K.makeNode("span", "vk-settings-value-pill is-mono", web.allow_host || "—") })
    ]));
    box.appendChild(K.banner("info", "Editing", "Web access values are part of runtime config. Use Advanced JSON to modify web listener fields."));
    return box;
  }

  /* --- Keyboard Shortcuts --- */

  function buildKeybinds() {
    const box = K.makeNode("div", "vk-settings-pane");
    const shortcuts = [
      ["New session", "Start a new chat session", "Ctrl/Cmd + N"],
      ["Command palette", "Quick jump to views, settings, and sessions", "Ctrl/Cmd + K"],
      ["Quick go-to", "Open navigation palette", "Ctrl/Cmd + P"],
      ["Settings", "Open Settings modal", "Ctrl/Cmd + ,"],
      ["Command center", "Open runtime overview", "Ctrl/Cmd + ."],
      ["Toggle sidebar", "Show or hide left sidebar", "Ctrl/Cmd + B"],
      ["Toggle right panel", "Show or hide right details panel", "Ctrl/Cmd + J"],
      ["Shortcuts", "Open Keyboard Shortcuts", "Ctrl/Cmd + /"],
      ["Close settings", "Return to previous view", "Esc"],
      ["Send message", "Submit composer message", "Enter"]
    ];
    box.appendChild(settingGroup("Built-in shortcuts", shortcuts.map(function (s) {
      return settingRow({
        label: s[0],
        desc: s[1],
        control: K.makeNode("kbd", "vk-settings-kbd", s[2])
      });
    })));
    return box;
  }

  /* --- Tools & Keys (Env + Plugins) --- */

  function buildKeys(vk) {
    const box = K.makeNode("div", "vk-settings-pane");
    const envHost = K.makeNode("div");
    box.appendChild(actionBar([
      K.button("Refresh keys", {
        small: true,
        icon: "refresh-cw",
        onClick: async function () {
          try {
            S.env = await vk.invoke("env_list");
            renderEnv();
          } catch (e) { vk.showError("Env list failed", e); }
        }
      }),
      K.button("Add / update key", { small: true, primary: true, icon: "plus", onClick: function () { openEnvModal(vk, null); } })
    ]));
    box.appendChild(envHost);

    function renderEnv() {
      envHost.textContent = "";
      const arr = Array.isArray(S.env) ? S.env : [];
      if (!arr.length) {
        envHost.appendChild(K.emptyState("key-round", "No env keys reported", "The runtime did not report any env keys."));
        return;
      }
      const rows = arr.map(function (item) {
        const badge = K.makeNode("span", "vk-settings-status-pill" + (item.present ? " is-ok" : ""), item.present ? "Present" : "Missing");
        const btn = K.button("Edit", { small: true, onClick: function () { openEnvModal(vk, item); } });
        return settingRow({ label: item.name || item.key, desc: item.source || "env", control: [badge, btn] });
      });
      envHost.appendChild(settingGroup("Environment keys ($VIKRAM_HOME/.env)", rows));
    }
    renderEnv();

    const pluginHost = K.makeNode("div");
    box.appendChild(pluginHost);

    function openInstallPluginModal() {
      K.openModal({
        title: "Install plugin",
        sub: "Install a plugin from a local directory or manifest path.",
        render: function (mBody, close) {
          const pathField = K.field({
            label: "Plugin path",
            value: "",
            placeholder: "/path/to/plugin",
            mono: true
          });
          mBody.appendChild(pathField.wrap);
          mBody.appendChild(K.button("Install", {
            primary: true,
            onClick: async function () {
              const p = pathField.value.trim();
              if (!p) return;
              try {
                await vk.invoke("plugin_install", { path: p });
                close();
                K.toast("Plugin installed", { kind: "ok" });
                loadPlugins();
              } catch (e) {
                vk.showError("Install failed", e);
              }
            }
          }));
        }
      });
    }

    function loadPlugins() {
      pluginHost.textContent = "";
      pluginHost.appendChild(K.loadingState("Loading plugins…"));
      vk.invoke("plugins_list").then(function (items) {
        pluginHost.textContent = "";
        const arr = Array.isArray(items) ? items : [];
        const installBtn = K.button("Install plugin", {
          small: true,
          primary: true,
          icon: "plus",
          onClick: openInstallPluginModal
        });
        const rows = [
          settingRow({
            label: "Manage plugins",
            desc: "Install new plugins or enable, disable, and uninstall existing ones.",
            control: installBtn
          })
        ];
        if (!arr.length) {
          pluginHost.appendChild(settingGroup("Installed plugins (0)", rows));
          pluginHost.appendChild(K.emptyState("plug", "No plugins installed", "Install a plugin using a local path or from Discovery."));
          return;
        }
        arr.forEach(function (p) {
          const sw = makeSwitch({
            checked: !!p.enabled,
            onChange: async function (next) {
              try {
                await vk.invoke("plugin_set_enabled", { id: p.id, enabled: next });
                K.toast("Plugin updated", { kind: "ok" });
                loadPlugins();
              } catch (e) {
                sw.checked = !next;
                vk.showError("Plugin update failed", e);
              }
            }
          });
          const uninstallBtn = K.button("Uninstall", {
            small: true,
            danger: true,
            onClick: async function () {
              const ok = await K.confirmDialog({
                title: "Uninstall plugin?",
                text: "Uninstall " + (p.name || p.id) + "?",
                danger: true,
                confirmLabel: "Uninstall"
              });
              if (!ok) return;
              try {
                await vk.invoke("plugin_uninstall", { id: p.id });
                K.toast("Plugin uninstalled", { kind: "ok" });
                loadPlugins();
              } catch (e) {
                vk.showError("Uninstall failed", e);
              }
            }
          });
          rows.push(settingRow({
            label: p.name || p.id,
            desc: p.id + (p.state ? " · " + p.state : ""),
            control: [uninstallBtn, sw.el]
          }));
        });
        pluginHost.appendChild(settingGroup("Installed plugins (" + arr.length + ")", rows));
      }, function (e) {
        pluginHost.textContent = "";
        pluginHost.appendChild(K.errorState(vk.errorText(e)));
      });
    }

    loadPlugins();
    return box;
  }

  /* --- Sessions --- */

  function buildSessions(vk) {
    const box = K.makeNode("div", "vk-settings-pane");
    const list = K.makeNode("div");
    list.appendChild(K.loadingState("Loading archived sessions…"));
    box.appendChild(list);
    vk.invoke("list_archived_sessions").then(function (items) {
      list.textContent = "";
      const arr = Array.isArray(items) ? items : [];
      if (!arr.length) {
        list.appendChild(K.emptyState("archive", "No archived sessions", "Archived sessions will appear here."));
        return;
      }
      const rows = arr.map(function (s) {
        return K.listRow({
          icon: "archive",
          label: s.title || s.id,
          desc: s.id,
          value: K.fmtRelative(s.updatedMs || s.createdMs),
          onClick: function () { archivedActions(vk, s); }
        });
      });
      list.appendChild(K.sectionBlock("Archived sessions (" + arr.length + ")", rows));
    }, function (e) {
      list.textContent = "";
      list.appendChild(K.errorState(vk.errorText(e)));
    });
    return box;
  }

  function archivedActions(vk, s) {
    K.openModal({
      title: s.title || "Archived session",
      sub: s.id,
      render: function (body, close) {
        body.appendChild(K.kvRow("Created", K.fmtTime(s.createdMs)));
        body.appendChild(K.kvRow("Updated", K.fmtTime(s.updatedMs)));
        body.appendChild(K.kvRow("Model", s.model || "—"));
        body.appendChild(K.toolbar([
          K.button("Unarchive", {
            primary: true,
            onClick: async function () {
              try {
                await vk.invoke("unarchive_session", { sessionId: s.id });
                close();
                K.toast("Session unarchived", { kind: "ok" });
                vk.refreshSessions();
                vk.refreshView();
              } catch (e) { vk.showError("Unarchive failed", e); }
            }
          }),
          K.button("Delete", {
            danger: true,
            onClick: async function () {
              const ok = await K.confirmDialog({ title: "Delete session?", text: "Delete " + (s.title || s.id) + "? This cannot be undone.", danger: true, confirmLabel: "Delete" });
              if (!ok) return;
              try {
                await vk.invoke("delete_session", { sessionId: s.id });
                close();
                K.toast("Session deleted", { kind: "ok" });
                vk.refreshView();
              } catch (e) { vk.showError("Delete failed", e); }
            }
          })
        ]));
      }
    });
  }

  /* --- Backup & Transfer --- */

  function buildBackup(vk, cfg) {
    const box = K.makeNode("div", "vk-settings-pane");
    const sessions = Array.isArray(vk.state.sessions) ? vk.state.sessions : [];

    box.appendChild(settingGroup("Configuration backup", [
      settingRow({
        label: "Runtime config snapshot",
        desc: Object.keys(cfg || {}).length + " top-level keys (secrets redacted).",
        control: K.button("Copy JSON", {
          small: true,
          icon: "copy",
          onClick: function () {
            K.copyText(JSON.stringify(redactConfig(cfg), null, 2));
            K.toast("Config copied to clipboard", { kind: "ok" });
          }
        })
      }),
      settingRow({
        label: "Available sessions",
        desc: "Export any active session transcript below.",
        control: K.makeNode("span", "vk-settings-value-pill", String(sessions.length))
      })
    ]));

    if (sessions.length) {
      box.appendChild(K.sectionBlock("Export session transcript", sessions.slice(0, 15).map(function (s) {
        return K.listRow({
          icon: "download",
          label: s.title || s.id,
          desc: s.id,
          value: "Export",
          onClick: async function () {
            try {
              const out = await vk.invoke("export_session", { sessionId: s.id });
              K.copyText(typeof out === "string" ? out : JSON.stringify(out, null, 2));
              K.toast("Session exported to clipboard", { kind: "ok" });
            } catch (e) { vk.showError("Export failed", e); }
          }
        });
      })));
    }
    return box;
  }

  function loadPrefs(key, defaults) {
    try {
      const raw = localStorage.getItem(key);
      if (!raw) return Object.assign({}, defaults);
      return Object.assign({}, defaults, JSON.parse(raw));
    } catch (e) {
      return Object.assign({}, defaults);
    }
  }
  function savePrefs(key, value) {
    try { localStorage.setItem(key, JSON.stringify(value)); } catch (e) {}
  }

  applyAppearancePrefs(loadPrefs(APPEARANCE_KEY, { accent: "#4a84fe", density: "comfortable" }));

  window.VK_MODULES.settings = {
    icon: "settings",
    title: "Settings",
    sub: "Configure Vikram runtime, models, connections, and desktop preferences.",
    actions: actions,
    build: build,
    enter: function (vk) { loadCore(vk, false); },
    selectTab: function (tab) {
      S.tab = normalizeTab(tab);
      if (isModelTab(S.tab)) S.modelExpanded = true;
    }
  };
})();
