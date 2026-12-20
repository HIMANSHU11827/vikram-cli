(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { tab: "about", tabFilter: "", loading: false, config: null, effective: null, env: [], error: "" };

  const TABS = [
    { id: "about", label: "About" },
    { id: "config-model", label: "Model" },
    { id: "config-chat", label: "Chat" },
    { id: "config-appearance", label: "Appearance" },
    { id: "config-workspace", label: "Workspace" },
    { id: "config-safety", label: "Safety" },
    { id: "config-browser", label: "Browser" },
    { id: "config-memory", label: "Memory & Context" },
    { id: "config-advanced", label: "Advanced" },
    { id: "providers", label: "Providers" },
    { id: "keys", label: "Keys / Env" },
    { id: "connections", label: "Connections" },
    { id: "gateway", label: "Gateway" },
    { id: "plugins", label: "Plugins" },
    { id: "sessions", label: "Sessions" },
    { id: "usage", label: "Usage" },
    { id: "notifications", label: "Notifications" },
    { id: "keybinds", label: "Shortcuts" },
    { id: "system", label: "System" },
    { id: "backup", label: "Backup" },
    { id: "billing", label: "Billing" },
    { id: "vault", label: "Vault" },
    { id: "web-access", label: "Web Access" },
    { id: "voice", label: "Voice" }
  ];

  function normalizeTab(id) {
    const v = String(id || "about").trim().toLowerCase();
    if (v === "memory & context" || v === "memory") return "config-memory";
    if (v === "shortcuts") return "keybinds";
    if (v.indexOf("config:") === 0) return "config-" + v.slice(7);
    const found = TABS.find(function (t) { return t.id === v; });
    return found ? found.id : "about";
  }

  async function loadCore(vk, force) {
    if (S.loading) return;
    if (S.config && S.effective && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = "";
    try {
      const results = await Promise.allSettled([vk.invoke("config_get"), vk.invoke("config_effective"), vk.invoke("env_list")]);
      if (results[0].status === "fulfilled") S.config = results[0].value;
      if (results[1].status === "fulfilled") S.effective = results[1].value;
      if (results[2].status === "fulfilled") S.env = Array.isArray(results[2].value) ? results[2].value : [];
      const errs = results.filter(function (r) { return r.status === "rejected"; }).map(function (r) { return vk.errorText(r.reason); });
      S.error = errs.join("; ");
    } catch (e) { S.error = vk.errorText(e); }
    S.loading = false;
    if (vk.state.view === "settings") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Reload config", { small: true, icon: "refresh-cw", onClick: async function () { try { await vk.invoke("config_reload"); K.toast("Config reloaded", { kind: "ok" }); loadCore(vk, true); } catch (e) { vk.showError("Reload failed", e); } } }),
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { loadCore(vk, true); } })
    ];
  }

  function currentCfg() { return S.effective || S.config || {}; }

  function savePatch(vk, patch, msg) {
    return vk.invoke("config_update", { patch: patch }).then(function (cfg) {
      S.config = cfg; S.effective = cfg; K.toast(msg || "Settings saved", { kind: "ok" }); vk.refreshView();
    }, function (e) { vk.showError("Save failed", e); });
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body settings-view");
    S.tab = normalizeTab(S.tab || vk.state.settingsTab);
    vk.state.settingsTab = S.tab;
    const search = K.field({ label: "Filter settings", value: S.tabFilter, placeholder: "Search settings tabs (model, keys, voice, backup...)" });
    search.input.addEventListener("input", function (e) { S.tabFilter = e.target.value || ""; vk.refreshView(); });
    root.appendChild(search.wrap);
    const q = S.tabFilter.trim().toLowerCase();
    const visibleTabs = q ? TABS.filter(function (t) { return (t.label + " " + t.id).toLowerCase().indexOf(q) !== -1; }) : TABS;
    if (visibleTabs.length && !visibleTabs.some(function (t) { return t.id === S.tab; })) {
      S.tab = visibleTabs[0].id;
      vk.state.settingsTab = S.tab;
    }
    root.appendChild(K.tabs(visibleTabs.length ? visibleTabs : TABS, S.tab, function (id) { S.tab = id; vk.state.settingsTab = id; vk.refreshView(); }));
    if (S.loading && !S.config && !S.effective) { root.appendChild(K.loadingState("Loading settings…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Some settings data could not be loaded", S.error));
    const cfg = currentCfg();

    if (S.tab === "about") root.appendChild(buildAbout(vk, cfg));
    else if (S.tab === "config-model") root.appendChild(buildModel(vk, cfg));
    else if (S.tab === "config-chat") root.appendChild(buildChat(vk, cfg));
    else if (S.tab === "config-appearance") root.appendChild(buildAppearance(vk, cfg));
    else if (S.tab === "config-workspace") root.appendChild(buildWorkspace(vk, cfg));
    else if (S.tab === "config-safety") root.appendChild(buildSafety(vk, cfg));
    else if (S.tab === "config-browser") root.appendChild(buildBrowser(vk, cfg));
    else if (S.tab === "config-memory") root.appendChild(buildMemory(vk, cfg));
    else if (S.tab === "config-advanced") root.appendChild(buildAdvanced(vk, cfg));
    else if (S.tab === "providers") root.appendChild(buildProviders(vk, cfg));
    else if (S.tab === "keys") root.appendChild(buildKeys(vk, cfg));
    else if (S.tab === "connections") root.appendChild(buildConnections(vk, cfg));
    else if (S.tab === "gateway") root.appendChild(buildGateway(vk, cfg));
    else if (S.tab === "plugins") root.appendChild(buildPlugins(vk));
    else if (S.tab === "sessions") root.appendChild(buildSessions(vk));
    else if (S.tab === "usage") root.appendChild(buildUsage(vk));
    else if (S.tab === "notifications") root.appendChild(buildNotifications(vk));
    else if (S.tab === "keybinds") root.appendChild(buildKeybinds(vk));
    else if (S.tab === "system") root.appendChild(buildSystem(vk));
    else if (S.tab === "backup") root.appendChild(buildBackup(vk, cfg));
    else if (S.tab === "billing") root.appendChild(buildBilling(vk));
    else if (S.tab === "vault") root.appendChild(buildVault(vk));
    else if (S.tab === "web-access") root.appendChild(buildWebAccess(vk, cfg));
    else if (S.tab === "voice") root.appendChild(buildVoice(vk, cfg));
    else root.appendChild(K.emptyState("settings", "Unknown settings tab", S.tab));
    return root;
  }

  function buildAbout(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const card = K.makeNode("div", "card-grid");
    card.appendChild(K.card("Vikram Desktop", [K.kvRow("Version", vk.state.appVersion || "—"), K.kvRow("Backend", vk.state.backend || "—"), K.kvRow("Workspace", vk.state.workspace || "—"), K.kvRow("Mode", vk.state.mode || "—")], { sub: "Tauri desktop surface for Vikram." }));
    card.appendChild(K.card("Config paths", [K.kvRow("Config", (S._system && S._system.configPath) || "Loaded from runtime"), K.kvRow("Database", (S._system && S._system.databasePath) || "—"), K.kvRow("MCP config", (S._system && S._system.mcpConfigPath) || "—"), K.kvRow("Plugins dir", (S._system && S._system.pluginsDir) || "—")], { sub: "System details load in the System tab." }));
    box.appendChild(card);
    box.appendChild(K.sectionBlock("Current model", [K.listRow({ icon: "sparkles", label: "Model", value: cfg.model || "—" }), K.listRow({ icon: "globe", label: "Provider", value: cfg.provider || "—" }), K.listRow({ icon: "link", label: "Base URL", value: cfg.base_url || "—" })]));
    return box;
  }

  function buildModel(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const model = K.field({ label: "Model", value: cfg.model || "", placeholder: "model name" });
    const provider = K.field({ label: "Provider kind", value: cfg.provider || "openai", placeholder: "openai / anthropic" });
    const baseUrl = K.field({ label: "Base URL", value: cfg.base_url || "", placeholder: "https://..." });
    const apiKeyEnv = K.field({ label: "API key env var", value: cfg.api_key_env || "", placeholder: "OPENAI_API_KEY" });
    const fallback = K.field({ label: "Fallback model", value: cfg.fallback_model || "", placeholder: "optional fallback model" });
    const titleModel = K.field({ label: "Title model", value: cfg.title_model || "", placeholder: "optional" });
    const ctx = K.field({ label: "Context window", value: cfg.context_window || "", type: "number" });
    const maxOut = K.field({ label: "Max output tokens", value: cfg.max_output_tokens || "", type: "number" });
    [model, provider, baseUrl, apiKeyEnv, fallback, titleModel, ctx, maxOut].forEach(function (f) { box.appendChild(f.wrap); });
    box.appendChild(K.toolbar([
      K.button("Save model settings", { primary: true, onClick: function () {
        const patch = { model: model.value.trim(), provider: provider.value.trim() || "openai", base_url: baseUrl.value.trim(), api_key_env: apiKeyEnv.value.trim(), fallback_model: fallback.value.trim(), title_model: titleModel.value.trim() };
        if (ctx.value.trim()) patch.context_window = Number(ctx.value);
        if (maxOut.value.trim()) patch.max_output_tokens = Number(maxOut.value);
        savePatch(vk, patch, "Model settings saved");
      }}),
      K.button("Refresh models from provider", { onClick: async function () { try { await vk.invoke("refresh_models"); K.toast("Model refresh requested", { kind: "ok" }); } catch (e) { vk.showError("Refresh failed", e); } } })
    ]));
    return box;
  }

  function buildChat(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const c = cfg.context || {};
    const strategy = K.field({ label: "Context strategy", kind: "select", value: c.strategy || "managed", options: [{ value: "recent", label: "recent" }, { value: "managed", label: "managed" }] });
    const retain = K.field({ label: "Recent messages to retain", value: c.recent_messages_to_retain == null ? 12 : c.recent_messages_to_retain, type: "number" });
    const chars = K.field({ label: "Max recent chars", value: c.max_recent_chars == null ? 12000 : c.max_recent_chars, type: "number" });
    const threshold = K.field({ label: "Compaction threshold ratio", value: c.compaction_threshold_ratio == null ? 0.8 : c.compaction_threshold_ratio, type: "number" });
    const maxSteps = K.field({ label: "Max steps", value: cfg.max_steps == null ? "" : cfg.max_steps, type: "number" });
    const deadline = K.field({ label: "Turn deadline (secs)", value: cfg.turn_deadline_secs == null ? "" : cfg.turn_deadline_secs, type: "number" });
    const learning = K.field({ label: "Learning review every", value: cfg.learning_review_every == null ? "" : cfg.learning_review_every, type: "number" });
    const nudge = K.field({ label: "Memory nudge interval", value: cfg.memory_nudge_interval == null ? "" : cfg.memory_nudge_interval, type: "number" });
    [strategy, retain, chars, threshold, maxSteps, deadline, learning, nudge].forEach(function (f) { box.appendChild(f.wrap); });
    box.appendChild(K.button("Save chat settings", { primary: true, onClick: function () {
      savePatch(vk, { context: { strategy: strategy.value, recent_messages_to_retain: Number(retain.value), max_recent_chars: Number(chars.value), compaction_threshold_ratio: Number(threshold.value) }, max_steps: Number(maxSteps.value), turn_deadline_secs: Number(deadline.value), learning_review_every: Number(learning.value), memory_nudge_interval: Number(nudge.value) }, "Chat settings saved");
    }}));
    return box;
  }

  function buildAppearance(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const theme = cfg.theme || {};
    const layout = cfg.layout || {};
    const preset = K.field({ label: "Theme preset", kind: "select", value: theme.preset || "vikram", options: ["vikram","midnight","forest","mono","neon","ocean","rose","solar"].map(function (v) { return { value: v, label: v }; }) });
    const layoutPreset = K.field({ label: "Layout preset", kind: "select", value: layout.preset || "classic", options: ["classic","focus","wide","compact"].map(function (v) { return { value: v, label: v }; }) });
    const density = K.field({ label: "Density", kind: "select", value: layout.density || "comfortable", options: ["comfortable","compact"].map(function (v) { return { value: v, label: v }; }) });
    const panels = K.field({ label: "Panels", value: layout.panels || "hidden" });
    const tabs = K.toggle({ label: "Show tabs", checked: layout.tabs !== false });
    const status = K.toggle({ label: "Show status", checked: layout.status !== false });
    const shortcuts = K.toggle({ label: "Show shortcuts", checked: !!layout.shortcuts });
    [preset, layoutPreset, density, panels].forEach(function (f) { box.appendChild(f.wrap); });
    [tabs, status, shortcuts].forEach(function (t) { box.appendChild(t.wrap); });
    box.appendChild(K.button("Save appearance settings", { primary: true, onClick: function () {
      savePatch(vk, { theme: { preset: preset.value }, layout: { preset: layoutPreset.value, density: density.value, panels: panels.value, tabs: tabs.checked, status: status.checked, shortcuts: shortcuts.checked } }, "Appearance settings saved");
    }}));
    box.appendChild(K.banner("info", "Scope", "This saves Vikram runtime theme/layout config. The Tauri desktop already uses the Vikram dark visual style; some layout fields may affect TUI/runtime consumers more than this webview."));
    return box;
  }

  function buildWorkspace(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const root = K.field({ label: "Workspace root", value: cfg.workspace_root || "", placeholder: "/path/to/workspace" });
    const usageMode = K.field({ label: "Usage mode", kind: "select", value: cfg.usage_mode || "owner", options: ["owner","team","users"].map(function (v) { return { value: v, label: v }; }) });
    const companion = K.field({ label: "Companion", kind: "select", value: cfg.companion || "off", options: ["off","docked","cursor"].map(function (v) { return { value: v, label: v }; }) });
    const companionForm = K.field({ label: "Companion form", kind: "select", value: cfg.companion_form || "sphere", options: ["sphere","cursor"].map(function (v) { return { value: v, label: v }; }) });
    box.appendChild(root.wrap); box.appendChild(usageMode.wrap); box.appendChild(companion.wrap); box.appendChild(companionForm.wrap);
    box.appendChild(K.button("Save workspace settings", { primary: true, onClick: function () {
      savePatch(vk, { workspace_root: root.value.trim(), usage_mode: usageMode.value, companion: companion.value, companion_form: companionForm.value }, "Workspace settings saved");
    }}));
    return box;
  }

  function buildSafety(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const sec = cfg.security || {};
    const mode = K.field({ label: "Permission mode", kind: "select", value: cfg.mode || "ask", options: ["ask","accept-edits","plan","auto","unattended","bypass","allow-list"].map(function (v) { return { value: v, label: v }; }) });
    box.appendChild(mode.wrap);
    const allowNetwork = K.toggle({ label: "Sandbox allows network", checked: !!(sec.sandbox && sec.sandbox.allow_network) });
    const sandboxEnabled = K.toggle({ label: "Sandbox enabled", checked: !(sec.sandbox && sec.sandbox.enabled === false) });
    box.appendChild(sandboxEnabled.wrap); box.appendChild(allowNetwork.wrap);
    const disableBypass = K.toggle({ label: "Disable bypass mode", checked: !!sec.disable_bypass });
    const disableAutoApprove = K.toggle({ label: "Disable auto-approve", checked: !!sec.disable_auto_approve });
    const disableAlwaysAllow = K.toggle({ label: "Disable always-allow", checked: !!sec.disable_always_allow });
    [disableBypass, disableAutoApprove, disableAlwaysAllow].forEach(function (t) { box.appendChild(t.wrap); });
    box.appendChild(K.button("Save safety settings", { primary: true, onClick: function () {
      savePatch(vk, { mode: mode.value, security: { sandbox: { enabled: sandboxEnabled.checked, allow_network: allowNetwork.checked }, disable_bypass: disableBypass.checked, disable_auto_approve: disableAutoApprove.checked, disable_always_allow: disableAlwaysAllow.checked } }, "Safety settings saved");
    }}));
    box.appendChild(K.banner("info", "Tool permissions", "Per-tool permission rules exist in config (security.tool_permissions). Advanced JSON editing is available in the Advanced tab."));
    return box;
  }

  function buildBrowser(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    box.appendChild(K.banner("info", "Browser settings", "Browser/tool behavior is managed by runtime config and tools. No separate desktop browser-control backend is exposed beyond tool configuration."));
    box.appendChild(K.kvRow("Workspace", cfg.workspace_root || "—"));
    box.appendChild(K.kvRow("Sandbox enabled", String(!(cfg.security && cfg.security.sandbox && cfg.security.sandbox.enabled === false))));
    return box;
  }

  function buildMemory(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const memProvider = K.field({ label: "Memory provider", value: cfg.memory_provider || "builtin" });
    const ctx = cfg.context || {};
    const strategy = K.field({ label: "Context strategy", value: ctx.strategy || "managed" });
    box.appendChild(memProvider.wrap); box.appendChild(strategy.wrap);
    box.appendChild(K.button("Save memory settings", { primary: true, onClick: function () {
      savePatch(vk, { memory_provider: memProvider.value.trim() || "builtin", context: { strategy: strategy.value.trim() || "managed" } }, "Memory settings saved");
    }}));
    box.appendChild(K.makeNode("h3", "view-section-title", "Memory records"));
    const list = K.makeNode("div");
    list.appendChild(K.loadingState("Loading memory…"));
    box.appendChild(list);
    vk.invoke("memory_list").then(function (items) {
      list.textContent = "";
      const arr = Array.isArray(items) ? items : [];
      if (!arr.length) { list.appendChild(K.emptyState("database", "No memory records", "Saved memory records will appear here.")); return; }
      const rows = arr.map(function (m) {
        return K.listRow({ icon: "database", label: m.key || "(key)", desc: m.scope || "scope", value: K.shortText(m.value || "", 80), onClick: function () { openMemory(vk, m); } });
      });
      list.appendChild(K.sectionBlock("Records", rows));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    box.appendChild(K.toolbar([K.button("New memory record", { small: true, primary: true, icon: "plus", onClick: function () { openMemory(vk, null); } })]));
    return box;
  }

  function openMemory(vk, item) {
    K.openModal({ title: item ? "Memory record" : "New memory record", sub: item ? (item.scope || "") : "Save a memory record.", wide: true, render: function (body, close) {
      const key = K.field({ label: "Key", value: item ? item.key : "" });
      const scope = K.field({ label: "Scope", value: item ? item.scope : "global" });
      const value = K.field({ label: "Value", kind: "textarea", rows: 8, value: item ? item.value : "", mono: true });
      body.appendChild(key.wrap); body.appendChild(scope.wrap); body.appendChild(value.wrap);
      const bar = K.toolbar([
        K.button("Save", { primary: true, onClick: async function () {
          try { await vk.invoke("memory_save", { key: key.value.trim(), value: value.value, scope: scope.value.trim() || "global" }); close(); K.toast("Memory saved", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Save failed", e); }
        } }),
      ]);
      if (item) bar.appendChild(K.button("Delete", { danger: true, onClick: async function () {
        const ok = await K.confirmDialog({ title: "Delete memory?", text: "Delete " + item.key + "?", danger: true, confirmLabel: "Delete" });
        if (!ok) return;
        try { await vk.invoke("memory_delete", { key: item.key, scope: item.scope || "global" }); close(); K.toast("Memory deleted", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Delete failed", e); }
      }}));
      body.appendChild(bar);
    }});
  }

  function isSecretKey(key) {
    return /(token|secret|password|api[_-]?key|credential|auth|private[_-]?key|bearer)/i.test(String(key || ""));
  }
  function redactConfig(value, keyName) {
    if (Array.isArray(value)) return value.map(function (v) { return redactConfig(v, keyName); });
    if (value && typeof value === "object") {
      const out = {};
      Object.keys(value).forEach(function (k) {
        out[k] = isSecretKey(k) ? redactConfig(value[k], k) : redactConfig(value[k], k);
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
    const box = K.makeNode("div", "settings-pane");
    let revealed = false;
    box.appendChild(K.banner("warn", "Advanced config", "Edits are merged into config.json via config_update. Unknown keys are rejected by backend validation. Secret-like fields are masked by default."));
    const raw = K.field({ label: "Config JSON (merge patch)", kind: "textarea", rows: 20, value: JSON.stringify(redactConfig(cfg), null, 2), mono: true });
    box.appendChild(raw.wrap);
    const reveal = K.toggle({ label: "Show secret-like values", desc: "Off by default to avoid accidental leakage. Revealing shows raw config values in this UI.", checked: false, onChange: function (v) {
      revealed = v;
      raw.value = JSON.stringify(v ? (S.effective || S.config || {}) : redactConfig(S.effective || S.config || {}), null, 2);
    }});
    box.appendChild(reveal.wrap);
    box.appendChild(K.toolbar([
      K.button("Apply JSON patch", { primary: true, onClick: function () {
        let patch;
        try { patch = JSON.parse(raw.value); } catch (e) { vk.showError("Invalid JSON", e); return; }
        if (containsRedacted(patch)) { vk.showError("Refusing to apply", "Config contains ***REDACTED*** placeholders. Reveal secrets or remove masked fields before applying."); return; }
        savePatch(vk, patch, "Config updated");
      }}),
      K.button("Reload from disk", { onClick: async function () { try { await vk.invoke("config_reload"); await loadCore(vk, true); raw.value = JSON.stringify(revealed ? (S.effective || S.config || {}) : redactConfig(S.effective || S.config || {}), null, 2); } catch (e) { vk.showError("Reload failed", e); } } }),
      K.button("Copy JSON", { onClick: function () { K.copyText(raw.value); } })
    ]));
    return box;
  }

  function buildProviders(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    box.appendChild(K.sectionBlock("Active provider", [
      K.listRow({ icon: "globe", label: "Provider", value: cfg.provider || "—" }),
      K.listRow({ icon: "link", label: "Base URL", value: cfg.base_url || "—" }),
      K.listRow({ icon: "key", label: "API key env", value: cfg.api_key_env || "—" }),
      K.listRow({ icon: "sparkles", label: "Model", value: cfg.model || "—" })
    ]));
    const p = (cfg.providers || []);
    const rows = p.map(function (item) {
      return K.listRow({ icon: "server", label: item.name || item.provider || "provider", desc: item.base_url || "", value: item.model || "", pill: item.provider || "provider" });
    });
    if (rows.length) box.appendChild(K.sectionBlock("Configured providers", rows));
    else box.appendChild(K.emptyState("server", "No named providers configured", "Use the form below to set the active provider or add a config patch in Advanced."));

    const baseUrl = K.field({ label: "Set active base URL", value: cfg.base_url || "" });
    const apiKeyEnv = K.field({ label: "Set active API key env", value: cfg.api_key_env || "" });
    const provider = K.field({ label: "Set active provider kind", value: cfg.provider || "openai" });
    box.appendChild(baseUrl.wrap); box.appendChild(apiKeyEnv.wrap); box.appendChild(provider.wrap);
    box.appendChild(K.button("Apply active provider", { primary: true, onClick: async function () {
      try { await vk.invoke("set_provider", { baseUrl: baseUrl.value.trim(), apiKeyEnv: apiKeyEnv.value.trim(), provider: provider.value.trim() || "openai" }); K.toast("Provider updated", { kind: "ok" }); loadCore(vk, true); } catch (e) { vk.showError("Provider update failed", e); }
    }}));
    box.appendChild(K.banner("info", "Custom endpoints / local models", "Named provider lists and local model setup are managed through config. Use Advanced JSON for full provider arrays when needed; this page exposes the real active-provider backend commands."));
    return box;
  }

  function buildKeys(vk) {
    const box = K.makeNode("div", "settings-pane");
    const list = K.makeNode("div");
    box.appendChild(K.banner("info", "Environment keys", "Values are never shown. You can set/update a key in $VIKRAM_HOME/.env."));
    box.appendChild(list);
    function render() {
      list.textContent = "";
      const rows = (S.env || []).map(function (item) {
        return K.listRow({ icon: "key", label: item.name, desc: item.source || "", pill: item.present ? "Present" : "Missing", pillOn: !!item.present, onClick: function () { editEnv(vk, item); } });
      });
      if (!rows.length) list.appendChild(K.emptyState("key", "No env keys reported", "The runtime did not report any env keys."));
      else list.appendChild(K.sectionBlock("Keys", rows));
    }
    render();
    box.appendChild(K.toolbar([K.button("Refresh keys", { small: true, onClick: async function () { try { S.env = await vk.invoke("env_list"); render(); } catch (e) { vk.showError("Env list failed", e); } } }), K.button("Add/update key", { small: true, primary: true, icon: "plus", onClick: function () { editEnv(vk, null); } })]));
    return box;
  }

  function editEnv(vk, item) {
    K.openModal({ title: item ? "Update env key" : "Set env key", sub: "Stored in $VIKRAM_HOME/.env. Value is not displayed after save.", render: function (body, close) {
      const name = K.field({ label: "Name", value: item ? item.name : "", placeholder: "OPENAI_API_KEY" });
      const value = K.field({ label: "Value", value: "", placeholder: item && item.present ? "(leave blank to keep no change / enter new value)" : "secret value", type: "password" });
      body.appendChild(name.wrap); body.appendChild(value.wrap);
      body.appendChild(K.button("Save", { primary: true, onClick: async function () {
        const n = name.value.trim(); if (!n) return;
        try { await vk.invoke("env_set", { name: n, value: value.value }); close(); K.toast("Env key saved", { kind: "ok" }); S.env = await vk.invoke("env_list"); vk.refreshView(); } catch (e) { vk.showError("Save failed", e); }
      }}));
    }});
  }

  function buildConnections(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const conn = cfg.connection || {};
    box.appendChild(K.sectionBlock("Current connection", [
      K.listRow({ icon: "plug", label: "Mode", value: conn.mode || "local" }),
      K.listRow({ icon: "user", label: "Name", value: conn.name || "—" }),
      K.listRow({ icon: "link", label: "Remote URL", value: conn.remote_url || "—" }),
      K.listRow({ icon: "key", label: "Token env", value: conn.token_env || "—" }),
      K.listRow({ icon: "terminal", label: "SSH host", value: conn.ssh_host || "—" })
    ]));
    box.appendChild(K.banner("info", "MCP / Gateway", "Use the Connections and Gateway pages for MCP servers and messaging platform credentials. This tab shows the runtime connection config summary."));
    const mode = K.field({ label: "Connection mode", value: conn.mode || "local" });
    const name = K.field({ label: "Name", value: conn.name || "" });
    const remote = K.field({ label: "Remote URL", value: conn.remote_url || "" });
    const tokenEnv = K.field({ label: "Token env", value: conn.token_env || "" });
    [mode, name, remote, tokenEnv].forEach(function (f) { box.appendChild(f.wrap); });
    box.appendChild(K.button("Save connection settings", { primary: true, onClick: function () {
      savePatch(vk, { connection: { mode: mode.value.trim() || "local", name: name.value.trim(), remote_url: remote.value.trim(), token_env: tokenEnv.value.trim() } }, "Connection settings saved");
    }}));
    return box;
  }

  function buildGateway(vk) {
    const box = K.makeNode("div", "settings-pane");
    box.appendChild(K.banner("info", "Gateway", "Messaging platform credentials and enabled state are managed here using real gateway config commands."));
    const list = K.makeNode("div"); list.appendChild(K.loadingState("Loading gateway platforms…")); box.appendChild(list);
    vk.invoke("gateway_platforms").then(function (items) {
      list.textContent = "";
      (Array.isArray(items) ? items : []).forEach(function (p) {
        const rows = [];
        rows.push(K.listRow({ icon: "message-square", label: p.name, desc: (p.fields || []).join(", ") || "No credential fields reported", pill: p.enabled ? "Enabled" : "Disabled", pillOn: !!p.enabled, value: p.configured ? "configured" : "not configured" }));
        const actions = K.toolbar([
          K.button(p.enabled ? "Disable" : "Enable", { small: true, onClick: async function () { try { await vk.invoke("gateway_set_enabled", { platform: p.name, enabled: !p.enabled }); K.toast("Gateway updated", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Update failed", e); } } }),
          K.button("Set credential", { small: true, primary: true, onClick: function () { setGatewayCredential(vk, p); } })
        ]);
        const wrap = K.makeNode("div", "settings-subblock");
        rows.forEach(function (r) { wrap.appendChild(r); }); wrap.appendChild(actions); list.appendChild(wrap);
      });
      if (!Array.isArray(items) || !items.length) list.appendChild(K.emptyState("message-square", "No gateway platforms reported", "Gateway config has no platforms to show."));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    return box;
  }

  function setGatewayCredential(vk, platform) {
    K.openModal({ title: "Set gateway credential", sub: platform.name, render: function (body, close) {
      const fieldName = K.field({ label: "Field", kind: "select", value: (platform.fields || [])[0] || "", options: (platform.fields || []).map(function (f) { return { value: f, label: f }; }) });
      if (!(platform.fields || []).length) { body.appendChild(K.errorState("No credential fields reported for this platform.")); return; }
      const value = K.field({ label: "Value", type: "password", placeholder: "secret value" });
      body.appendChild(fieldName.wrap); body.appendChild(value.wrap);
      body.appendChild(K.button("Save credential", { primary: true, onClick: async function () {
        try { await vk.invoke("gateway_set_credential", { platform: platform.name, field: fieldName.value, value: value.value }); close(); K.toast("Credential saved", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Save failed", e); }
      }}));
    }});
  }

  function buildPlugins(vk) {
    const box = K.makeNode("div", "settings-pane");
    const list = K.makeNode("div"); list.appendChild(K.loadingState("Loading plugins…")); box.appendChild(list);
    vk.invoke("plugins_list").then(function (items) {
      list.textContent = "";
      const rows = (Array.isArray(items) ? items : []).map(function (p) {
        return K.listRow({ icon: "plug", label: p.name || p.id, desc: p.id, value: p.state || "", pill: p.enabled ? "Enabled" : "Disabled", pillOn: !!p.enabled, onClick: function () { togglePlugin(vk, p); } });
      });
      if (!rows.length) list.appendChild(K.emptyState("plug", "No plugins installed", "Install plugins from Capabilities > Plugins."));
      else list.appendChild(K.sectionBlock("Plugins", rows));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    return box;
  }

  async function togglePlugin(vk, p) {
    try { await vk.invoke("plugin_set_enabled", { id: p.id, enabled: !p.enabled }); K.toast("Plugin updated", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Plugin update failed", e); }
  }

  function buildSessions(vk) {
    const box = K.makeNode("div", "settings-pane");
    box.appendChild(K.makeNode("p", "view-sub", "Active sessions are in the sidebar. Archived sessions are managed here."));
    const list = K.makeNode("div"); list.appendChild(K.loadingState("Loading archived sessions…")); box.appendChild(list);
    vk.invoke("list_archived_sessions").then(function (items) {
      list.textContent = "";
      const arr = Array.isArray(items) ? items : [];
      if (!arr.length) { list.appendChild(K.emptyState("archive", "No archived sessions", "Archived sessions will appear here.")); return; }
      const rows = arr.map(function (s) {
        return K.listRow({ icon: "archive", label: s.title || s.id, desc: s.id, value: K.fmtRelative(s.updatedMs || s.createdMs), onClick: function () { archivedActions(vk, s); } });
      });
      list.appendChild(K.sectionBlock("Archived sessions", rows));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    return box;
  }

  function archivedActions(vk, s) {
    K.openModal({ title: s.title || "Archived session", sub: s.id, render: function (body, close) {
      body.appendChild(K.kvRow("Created", K.fmtTime(s.createdMs)));
      body.appendChild(K.kvRow("Updated", K.fmtTime(s.updatedMs)));
      body.appendChild(K.kvRow("Model", s.model || "—"));
      body.appendChild(K.toolbar([
        K.button("Unarchive", { primary: true, onClick: async function () { try { await vk.invoke("unarchive_session", { sessionId: s.id }); close(); K.toast("Session unarchived", { kind: "ok" }); vk.refreshSessions(); vk.refreshView(); } catch (e) { vk.showError("Unarchive failed", e); } } }),
        K.button("Delete", { danger: true, onClick: async function () { const ok = await K.confirmDialog({ title: "Delete session?", text: "Delete " + (s.title || s.id) + "? This cannot be undone.", danger: true, confirmLabel: "Delete" }); if (!ok) return; try { await vk.invoke("delete_session", { sessionId: s.id }); close(); K.toast("Session deleted", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Delete failed", e); } } })
      ]));
    }});
  }

  function buildUsage(vk) {
    const box = K.makeNode("div", "settings-pane");
    const list = K.makeNode("div"); list.appendChild(K.loadingState("Loading usage…")); box.appendChild(list);
    vk.invoke("usage_overview").then(function (data) {
      list.textContent = "";
      const totals = (data && data.totals) || {};
      const cards = K.makeNode("div", "card-grid");
      cards.appendChild(K.card("Tokens", [K.kvRow("Prompt", K.fmtNumber(totals.promptTokens)), K.kvRow("Completion", K.fmtNumber(totals.completionTokens)), K.kvRow("Total", K.fmtNumber(totals.totalTokens)), K.kvRow("Cache read", K.fmtNumber(totals.cacheReadTokens))]));
      cards.appendChild(K.card("Requests", [K.kvRow("Requests", K.fmtNumber(totals.requests)), K.kvRow("Measured", K.fmtNumber(totals.measuredRequests)), K.kvRow("Cost state", totals.costState || "—"), K.kvRow("Estimated USD", totals.estimatedCostUsd == null ? "—" : String(totals.estimatedCostUsd))]));
      list.appendChild(cards);
      const sessions = (data && data.sessions) || [];
      if (!sessions.length) { list.appendChild(K.emptyState("activity", "No usage sessions", "Usage will appear after model calls.")); return; }
      const rows = sessions.slice(0, 50).map(function (s) {
        return K.listRow({ icon: "activity", label: s.title || s.sessionId, desc: s.sessionId, value: K.fmtNumber(s.totalTokens) + " tok", onClick: function () { openUsageSession(vk, s.sessionId); } });
      });
      list.appendChild(K.sectionBlock("Sessions", rows));
      if (data && data.truncated) list.appendChild(K.banner("info", "Truncated", "Showing a subset of sessions with usage (" + data.totalSessionsWithUsage + " total)."));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    return box;
  }

  function openUsageSession(vk, sessionId) {
    K.openModal({ title: "Session usage", sub: sessionId, wide: true, render: function (body) {
      body.appendChild(K.loadingState("Loading usage detail…"));
      vk.invoke("usage_session", { sessionId: sessionId, limit: 200 }).then(function (detail) {
        body.textContent = "";
        const totals = detail.totals || {};
        body.appendChild(K.sectionBlock("Totals", [K.listRow({ icon: "activity", label: "Total tokens", value: K.fmtNumber(totals.totalTokens) }), K.listRow({ icon: "activity", label: "Prompt", value: K.fmtNumber(totals.promptTokens) }), K.listRow({ icon: "activity", label: "Completion", value: K.fmtNumber(totals.completionTokens) })]));
        const rows = (detail.rows || []).map(function (r) { return K.listRow({ icon: "dot-grid", label: r.model || "model", desc: r.provider || "", value: K.fmtNumber(r.totalTokens) + " tok" }); });
        body.appendChild(K.sectionBlock("Requests", rows.length ? rows : [K.emptyState("activity", "No rows", "No usage rows for this session.") ]));
      }, function (e) { body.textContent = ""; body.appendChild(K.errorState(vk.errorText(e))); });
    }});
  }

  function buildNotifications(vk) {
    const box = K.makeNode("div", "settings-pane");
    const key = "vikram.desktop.notifications";
    const prefs = loadPrefs(key, { desktop: false, sound: false, turnDone: true, errors: true });
    box.appendChild(K.banner("info", "Desktop notifications", "These are local UI preferences in this desktop app. Native OS notification/sound backends are not wired yet."));
    const d = K.toggle({ label: "Desktop alerts (local preference)", desc: "Stored locally. Native OS notification delivery is not wired in this Tauri build.", checked: !!prefs.desktop, onChange: function (v) { prefs.desktop = v; savePrefs(key, prefs); } });
    const s = K.toggle({ label: "Sounds (local preference)", desc: "Stored locally. Sound playback backend is not wired yet.", checked: !!prefs.sound, onChange: function (v) { prefs.sound = v; savePrefs(key, prefs); } });
    const t = K.toggle({ label: "Notify on turn completion", desc: "Local preference for future notification wiring.", checked: !!prefs.turnDone, onChange: function (v) { prefs.turnDone = v; savePrefs(key, prefs); } });
    const e = K.toggle({ label: "Notify on errors", desc: "Local preference for future notification wiring.", checked: !!prefs.errors, onChange: function (v) { prefs.errors = v; savePrefs(key, prefs); } });
    [d,s,t,e].forEach(function (x) { box.appendChild(x.wrap); });
    return box;
  }

  function buildKeybinds(vk) {
    const box = K.makeNode("div", "settings-pane");
    box.appendChild(K.sectionBlock("Keyboard shortcuts", [
      K.listRow({ icon: "command", label: "New session", value: "Ctrl/Cmd + N" }),
      K.listRow({ icon: "command", label: "Command palette", value: "Ctrl/Cmd + K" }),
      K.listRow({ icon: "command", label: "Quick palette / go to", value: "Ctrl/Cmd + P" }),
      K.listRow({ icon: "command", label: "Settings", value: "Ctrl/Cmd + ," }),
      K.listRow({ icon: "command", label: "Command center", value: "Ctrl/Cmd + ." }),
      K.listRow({ icon: "command", label: "Toggle sidebar", value: "Ctrl/Cmd + B" }),
      K.listRow({ icon: "command", label: "Toggle right panel", value: "Ctrl/Cmd + J" }),
      K.listRow({ icon: "command", label: "Shortcuts / keybinds", value: "Ctrl/Cmd + /" }),
      K.listRow({ icon: "command", label: "Send message", value: "Enter" })
    ]));
    box.appendChild(K.banner("info", "Customization", "Global keybind customization and HUD gesture/screen-capture bindings are not exposed by the Tauri backend yet. Built-in shortcuts are active."));
    return box;
  }

  function buildSystem(vk) {
    const box = K.makeNode("div", "settings-pane");
    const list = K.makeNode("div"); list.appendChild(K.loadingState("Loading system info…")); box.appendChild(list);
    vk.invoke("system_info").then(function (info) {
      S._system = info || {};
      list.textContent = "";
      const cards = K.makeNode("div", "card-grid");
      cards.appendChild(K.card("App", [K.kvRow("Version", info.appVersion || "—"), K.kvRow("Platform", info.platform || "—"), K.kvRow("Home", info.home || "—"), K.kvRow("Workspace", info.workspace || "—")]));
      cards.appendChild(K.card("Backend", [K.kvRow("Backend", info.backend || "—"), K.kvRow("Mode", info.mode || "—"), K.kvRow("Config", info.configPath || "—"), K.kvRow("DB", info.databasePath || "—")]));
      list.appendChild(cards);
      const daemon = info.daemon || {};
      list.appendChild(K.sectionBlock("Daemon", [
        K.listRow({ icon: "activity", label: "Status", value: daemon.status || "—" }),
        K.listRow({ icon: "activity", label: "Status error", value: daemon.statusError || "—" }),
        K.listRow({ icon: "heart-pulse", label: "Health", value: daemon.health ? JSON.stringify(daemon.health) : "—" }),
        K.listRow({ icon: "alert-triangle", label: "Health error", value: daemon.healthError || "—" })
      ]));
      if (daemon.owner) {
        list.appendChild(K.sectionBlock("Daemon owner", [K.listRow({ icon: "user", label: "Owner", value: typeof daemon.owner === "object" ? JSON.stringify(daemon.owner) : String(daemon.owner) })]));
      }
      list.appendChild(K.toolbar([K.button("Copy system info", { small: true, onClick: function () { K.copyText(JSON.stringify(info, null, 2)); } })]));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    return box;
  }

  function buildWebAccess(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const web = cfg.web || {};
    box.appendChild(K.sectionBlock("Web access config", [
      K.listRow({ icon: "globe", label: "Listen", value: web.listen || "—" }),
      K.listRow({ icon: "hash", label: "Port", value: web.port == null ? "—" : String(web.port) }),
      K.listRow({ icon: "globe", label: "Public", value: String(!!web.public) }),
      K.listRow({ icon: "shield", label: "Trust proxy", value: String(!!web.trust_proxy) }),
      K.listRow({ icon: "shield", label: "User permission", value: web.user_permission || "—" }),
      K.listRow({ icon: "link", label: "Allow host", value: web.allow_host || "—" })
    ]));
    box.appendChild(K.banner("info", "Editing", "Web access values are part of runtime config. Use Advanced JSON for full web config edits; this page surfaces the real configured state."));
    return box;
  }

  function buildBackup(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const sessions = Array.isArray(vk.state.sessions) ? vk.state.sessions : [];
    box.appendChild(K.sectionBlock("Config & session export", [
      K.listRow({ icon: "database", label: "Runtime config snapshot", desc: "Copy full runtime config JSON to clipboard", value: Object.keys(cfg || {}).length + " keys", onClick: function () { K.copyText(JSON.stringify(cfg, null, 2)); K.toast("Config copied to clipboard", { kind: "ok" }); } }),
      K.listRow({ icon: "files", label: "Sessions available", desc: "Click any session below to export its transcript", value: String(sessions.length) })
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

  function buildBilling(vk) {
    const box = K.makeNode("div", "settings-pane");
    const list = K.makeNode("div");
    list.appendChild(K.loadingState("Loading spend overview…"));
    box.appendChild(list);
    vk.invoke("usage_overview").then(function (data) {
      list.textContent = "";
      const totals = (data && data.totals) || {};
      const cards = K.makeNode("div", "card-grid");
      cards.appendChild(K.card("Estimated spend", [
        K.kvRow("Total requests", K.fmtNumber(totals.requests)),
        K.kvRow("Total tokens", K.fmtNumber(totals.totalTokens)),
        K.kvRow("Estimated USD", totals.estimatedCostUsd == null ? "—" : "$" + Number(totals.estimatedCostUsd).toFixed(4))
      ]));
      list.appendChild(cards);
      const rows = (data && Array.isArray(data.sessions)) ? data.sessions : [];
      list.appendChild(K.sectionBlock("Per-session usage (" + rows.length + ")", rows.length
        ? rows.slice(0, 20).map(function (r) {
            return K.listRow({
              icon: "credit-card",
              label: r.title || r.sessionId || "session",
              desc: K.fmtNumber(r.totalTokens) + " tokens",
              value: r.estimatedCostUsd == null ? "unpriced" : "$" + Number(r.estimatedCostUsd).toFixed(4)
            });
          })
        : [K.emptyState("credit-card", "No usage recorded yet", "Session token and cost usage appears here.")]));
    }, function (e) { list.textContent = ""; list.appendChild(K.errorState(vk.errorText(e))); });
    return box;
  }

  function buildVault(vk) {
    const box = K.makeNode("div", "settings-pane");
    const env = Array.isArray(S.env) ? S.env : [];
    box.appendChild(K.toolbar([
      K.button("Add / update secret", {
        primary: true, small: true, icon: "plus",
        onClick: function () {
          K.openModal({
            title: "Set environment secret",
            sub: "Persisted to Vikram's private .env store.",
            render: function (body, close) {
              const name = K.field({ label: "Variable name", placeholder: "OPENAI_API_KEY" });
              const val = K.field({ label: "Secret value", kind: "password", placeholder: "sk-..." });
              body.appendChild(name.wrap);
              body.appendChild(val.wrap);
              body.appendChild(K.button("Save secret", {
                primary: true,
                onClick: async function () {
                  try {
                    await vk.invoke("env_set", { key: name.value.trim(), value: val.value });
                    close();
                    K.toast("Secret saved", { kind: "ok" });
                    loadCore(vk, true);
                  } catch (e) { vk.showError("Save failed", e); }
                }
              }));
            }
          });
        }
      })
    ]));
    box.appendChild(K.sectionBlock("Stored keys & environment secrets (" + env.length + ")", env.length
      ? env.map(function (item) {
          const k = item.key || item.name || String(item);
          const present = item.present !== false;
          return K.listRow({
            icon: "key",
            label: k,
            desc: item.source || "env",
            pill: present ? "Set" : "Missing",
            pillOn: present
          });
        })
      : [K.emptyState("key", "No secrets configured", "Add API keys here or in Keys / Env.")]));
    return box;
  }

  function buildVoice(vk, cfg) {
    const box = K.makeNode("div", "settings-pane");
    const voice = cfg.voice || {};
    const mode = K.field({ label: "Dictation mode", value: voice.mode || "offline", placeholder: "offline | cloud | disabled" });
    const lang = K.field({ label: "Language", value: voice.language || "en", placeholder: "en" });
    const autoPaste = K.toggle({ label: "Auto-insert transcription into composer", checked: voice.auto_paste !== false });
    box.appendChild(mode.wrap);
    box.appendChild(lang.wrap);
    box.appendChild(autoPaste.wrap);
    box.appendChild(K.toolbar([
      K.button("Save voice settings", {
        primary: true, small: true,
        onClick: function () {
          saveConfig(vk, { voice: { mode: mode.value.trim() || "offline", language: lang.value.trim() || "en", auto_paste: autoPaste.checked } }, "Voice settings saved");
        }
      })
    ]));
    return box;
  }

  function loadPrefs(key, defaults) {
    try { const raw = localStorage.getItem(key); if (!raw) return Object.assign({}, defaults); return Object.assign({}, defaults, JSON.parse(raw)); } catch (e) { return Object.assign({}, defaults); }
  }
  function savePrefs(key, value) {
    try { localStorage.setItem(key, JSON.stringify(value)); } catch (e) {}
  }

  window.VK_MODULES.settings = {
    icon: "settings",
    title: "Settings",
    sub: "Configure Vikram runtime, connections, providers, and desktop preferences.",
    actions: actions,
    build: build,
    enter: function (vk) { loadCore(vk, false); },
    selectTab: function (tab) { S.tab = normalizeTab(tab); }
  };
})();
