(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

  const S = {
    tab: "skills",
    query: "",
    selected: { plugins: "", skills: "", connectors: "", tools: "" },
    loading: false,
    error: "",
    busy: "",
    skills: [],
    tools: [],
    plugins: [],
    mcpRuntime: [],
    mcpConfig: [],
    errors: [],
    skillDetails: {},
    skillLoading: {}
  };

  function ensureStyles() {
    if (document.getElementById("vk-cap-styles")) return;
    const style = document.createElement("style");
    style.id = "vk-cap-styles";
    style.textContent = [
      ".vk-cap-root { display: flex; flex-direction: column; gap: 12px; max-width: 1180px; height: 100%; min-height: 0; }",
      ".vk-cap-tabs { display: flex; align-items: center; gap: 4px; border-bottom: 1px solid var(--surface-border, #34384e); padding: 0 2px; }",
      ".vk-cap-tab { position: relative; display: inline-flex; align-items: center; gap: 7px; padding: 9px 14px; border: 0; border-bottom: 2px solid transparent; margin-bottom: -1px; background: transparent; color: var(--muted, #686e87); font: inherit; font-size: 12.5px; font-weight: 500; cursor: pointer; transition: color 0.14s ease, border-color 0.14s ease; }",
      ".vk-cap-tab:hover { color: var(--text-primary, #a1a8cb); }",
      ".vk-cap-tab.is-active { color: var(--text-primary, #a1a8cb); border-bottom-color: var(--accent, #7aa2f7); font-weight: 600; }",
      ".vk-cap-tab-count { font-size: 11px; padding: 1px 6px; border-radius: 999px; background: rgba(122, 162, 247, 0.12); color: var(--text-row, #858ba9); }",
      ".vk-cap-tab.is-active .vk-cap-tab-count { background: rgba(122, 162, 247, 0.22); color: var(--accent, #7aa2f7); }",
      ".vk-cap-bar { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }",
      ".vk-cap-search { flex: 1; min-width: 220px; display: flex; align-items: center; gap: 8px; padding: 7px 11px; border: 1px solid var(--surface-border, #34384e); border-radius: 8px; background: var(--bg-composer, #1a1a20); color: var(--text-primary, #a1a8cb); }",
      ".vk-cap-search:focus-within { border-color: var(--accent, #7aa2f7); }",
      ".vk-cap-search input { flex: 1; border: 0; outline: 0; background: transparent; color: inherit; font: inherit; font-size: 12.5px; }",
      ".vk-cap-search input::placeholder { color: var(--muted, #686e87); }",
      ".vk-cap-split { display: grid; grid-template-columns: 340px 1fr; gap: 14px; min-height: 420px; flex: 1; align-items: start; }",
      "@media (max-width: 820px) { .vk-cap-split { grid-template-columns: 1fr; } }",
      ".vk-cap-list { display: flex; flex-direction: column; gap: 8px; max-height: calc(100vh - 230px); overflow-y: auto; padding-right: 4px; }",
      ".vk-cap-card { display: flex; flex-direction: column; gap: 7px; text-align: left; width: 100%; padding: 11px 12px; border: 1px solid var(--surface-border, #34384e); border-radius: 10px; background: #141722; color: var(--text-row, #858ba9); cursor: pointer; transition: border-color 0.14s ease, background 0.14s ease; }",
      ".vk-cap-card:hover { border-color: #444b68; background: #181c29; }",
      ".vk-cap-card.is-selected { border-color: var(--accent, #7aa2f7); background: #1b2030; }",
      ".vk-cap-card-top { display: flex; align-items: center; gap: 9px; min-width: 0; }",
      ".vk-cap-icon { width: 28px; height: 28px; border-radius: 7px; display: inline-flex; align-items: center; justify-content: center; background: #1e2334; color: var(--accent, #7aa2f7); flex-shrink: 0; }",
      ".vk-cap-icon-lg { width: 38px; height: 38px; border-radius: 10px; }",
      ".vk-cap-name { flex: 1; min-width: 0; font-size: 13px; font-weight: 600; color: var(--text-primary, #a1a8cb); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }",
      ".vk-cap-desc { font-size: 11.5px; color: var(--muted, #686e87); line-height: 1.4; display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; }",
      ".vk-cap-card-foot { display: flex; align-items: center; justify-content: space-between; gap: 8px; margin-top: 2px; }",
      ".vk-cap-tag { font-size: 10.5px; padding: 2px 7px; border-radius: 6px; border: 1px solid #2b3044; background: #191d2b; color: var(--text-row, #858ba9); text-transform: lowercase; }",
      ".vk-cap-pill { font-size: 10.5px; font-weight: 600; padding: 2px 8px; border-radius: 999px; }",
      ".vk-cap-pill.is-on { background: rgba(52, 211, 153, 0.14); color: #34d399; border: 1px solid rgba(52, 211, 153, 0.28); }",
      ".vk-cap-pill.is-off { background: rgba(104, 110, 135, 0.14); color: var(--muted, #686e87); border: 1px solid rgba(104, 110, 135, 0.28); }",
      ".vk-cap-detail { border: 1px solid var(--surface-border, #34384e); border-radius: 12px; background: #131621; padding: 18px; min-height: 360px; display: flex; flex-direction: column; gap: 14px; }",
      ".vk-cap-detail-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; flex-wrap: wrap; border-bottom: 1px solid #24283b; padding-bottom: 14px; }",
      ".vk-cap-detail-id { display: flex; align-items: center; gap: 12px; min-width: 0; }",
      ".vk-cap-detail-title { font-size: 16px; font-weight: 600; color: var(--text-primary, #a1a8cb); margin: 0 0 4px; }",
      ".vk-cap-detail-badges { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }",
      ".vk-cap-detail-actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }",
      ".vk-cap-detail-desc { font-size: 12.5px; color: var(--text-row, #858ba9); line-height: 1.5; }",
      ".vk-cap-kv-box { display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 10px; padding: 12px; border-radius: 9px; background: #171b28; border: 1px solid #262b3e; }",
      ".vk-cap-kv-label { font-size: 10.5px; text-transform: uppercase; letter-spacing: 0.05em; color: var(--muted, #686e87); margin-bottom: 3px; }",
      ".vk-cap-kv-val { font-size: 12px; color: var(--text-primary, #a1a8cb); word-break: break-word; }",
      ".vk-cap-kv-val.mono { font-family: 'JetBrains Mono', monospace; font-size: 11.5px; }",
      ".vk-cap-code { margin: 0; padding: 12px; border-radius: 9px; background: #0f121b; border: 1px solid #252a3c; color: var(--text-primary, #a1a8cb); font-family: 'JetBrains Mono', monospace; font-size: 11.5px; line-height: 1.5; overflow: auto; max-height: 320px; white-space: pre-wrap; word-break: break-word; }",
      ".vk-cap-sec-label { font-size: 10.5px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.06em; color: var(--muted, #686e87); }",
      ".vk-cap-empty { padding: 36px 18px; text-align: center; color: var(--muted, #686e87); border: 1px dashed #2b3044; border-radius: 10px; }"
    ].join("\n");
    document.head.appendChild(style);
  }

  function isActive(vk) {
    return vk.state.view === "capabilities";
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (!force && (S.skills.length || S.tools.length || S.plugins.length || S.mcpConfig.length || S.mcpRuntime.length)) {
      if (isActive(vk)) vk.refreshView();
      return;
    }
    S.loading = true;
    if (force) S.error = "";
    if (isActive(vk)) vk.refreshView();

    const settled = await Promise.allSettled([
      vk.invoke("capabilities"),
      vk.invoke("plugins_list"),
      vk.invoke("mcp_config_list"),
      vk.invoke("skill_list"),
      vk.invoke("tools_list")
    ]);

    const capRes = settled[0].status === "fulfilled" ? settled[0].value : null;
    const plugRes = settled[1].status === "fulfilled" ? settled[1].value : null;
    const mcpCfgRes = settled[2].status === "fulfilled" ? settled[2].value : null;
    const skillRes = settled[3].status === "fulfilled" ? settled[3].value : null;
    const toolRes = settled[4].status === "fulfilled" ? settled[4].value : null;

    if (capRes) {
      S.skills = Array.isArray(capRes.skills) ? capRes.skills : [];
      S.tools = Array.isArray(capRes.tools) ? capRes.tools : [];
      S.mcpRuntime = Array.isArray(capRes.mcp) ? capRes.mcp : [];
      S.errors = Array.isArray(capRes.errors) ? capRes.errors : [];
    }
    if (Array.isArray(skillRes) && (!capRes || !S.skills.length)) {
      S.skills = skillRes;
    }
    if (Array.isArray(toolRes) && (!capRes || !S.tools.length)) {
      S.tools = toolRes;
    }
    if (Array.isArray(plugRes)) {
      S.plugins = plugRes;
    }
    if (Array.isArray(mcpCfgRes)) {
      S.mcpConfig = mcpCfgRes;
    }

    const failures = settled.filter(function (r) { return r.status === "rejected"; });
    if (failures.length === settled.length) {
      S.error = vk.errorText(failures[0].reason);
    } else {
      S.error = "";
    }

    if (force) {
      S.skillDetails = {};
    }

    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function fetchSkillDetail(vk, name) {
    if (!name || S.skillLoading[name] || S.skillDetails[name] !== undefined) return;
    S.skillLoading[name] = true;
    vk.invoke("skill_get", { name: name }).then(function (val) {
      S.skillDetails[name] = val;
      S.skillLoading[name] = false;
      if (isActive(vk)) vk.refreshView();
    }).catch(function (e) {
      S.skillDetails[name] = { error: vk.errorText(e) };
      S.skillLoading[name] = false;
      if (isActive(vk)) vk.refreshView();
    });
  }

  function mergedConnectors() {
    const byName = {};
    const out = [];
    S.mcpConfig.forEach(function (cfg) {
      const item = {
        name: cfg.name,
        command: cfg.command || "",
        args: Array.isArray(cfg.args) ? cfg.args : [],
        envKeys: Array.isArray(cfg.envKeys) ? cfg.envKeys : [],
        enabled: !!cfg.enabled,
        timeoutSecs: cfg.timeoutSecs,
        configured: true,
        transport: "stdio",
        tools: 0
      };
      byName[cfg.name] = item;
      out.push(item);
    });
    S.mcpRuntime.forEach(function (rt) {
      if (byName[rt.name]) {
        byName[rt.name].transport = rt.transport || byName[rt.name].transport;
        byName[rt.name].tools = rt.tools || 0;
        byName[rt.name].runtimeActive = true;
      } else {
        out.push({
          name: rt.name,
          command: "",
          args: [],
          envKeys: [],
          enabled: true,
          timeoutSecs: null,
          configured: false,
          runtimeActive: true,
          transport: rt.transport || "mcp",
          tools: rt.tools || 0
        });
      }
    });
    return out;
  }

  function humanToolName(raw) {
    const s = String(raw || "").trim();
    if (!s) return "Tool";
    return s.split(/[._-]+/).map(function (part) {
      const low = part.toLowerCase();
      if (low === "lcm" || low === "mcp" || low === "ui" || low === "api" || low === "ssh" || low === "http") {
        return low.toUpperCase();
      }
      return low.charAt(0).toUpperCase() + low.slice(1);
    }).join(" ");
  }

  function currentItems() {
    if (S.tab === "plugins") {
      return S.plugins.map(function (p) {
        return {
          key: p.id || p.name,
          icon: "plug",
          name: p.name || p.id,
          desc: p.description || p.desc || (p.path ? "Installed at " + p.path : "Installed Vikram plugin"),
          tag: p.state || (p.enabled ? "active" : "disabled"),
          enabled: !!p.enabled,
          raw: p
        };
      });
    }
    if (S.tab === "skills") {
      return S.skills.map(function (sk) {
        return {
          key: sk.name,
          icon: "sparkles",
          name: sk.name,
          desc: sk.description || "Local Vikram skill",
          tag: sk.scope || "skill",
          enabled: !!sk.enabled,
          raw: sk
        };
      });
    }
    if (S.tab === "connectors") {
      return mergedConnectors().map(function (c) {
        return {
          key: c.name,
          icon: "globe",
          name: c.name,
          desc: c.command ? (c.command + (c.args.length ? " " + c.args.join(" ") : "")) : (c.transport || "MCP server"),
          tag: c.transport || "mcp",
          enabled: !!c.enabled,
          raw: c
        };
      });
    }
    return S.tools.map(function (t) {
      return {
        key: t.name,
        icon: "terminal",
        name: humanToolName(t.name),
        desc: t.description || t.desc || "Runtime tool",
        tag: t.name,
        enabled: !!t.enabled,
        raw: t
      };
    });
  }

  function openCreateSkill(vk) {
    K.openModal({
      title: "Create skill",
      sub: "Creates a local Vikram skill (SKILL.md) in your skills directory.",
      render: function (body, close) {
        const name = K.field({ label: "Name", placeholder: "my-skill" });
        const desc = K.field({ label: "Description", placeholder: "What this skill does" });
        const content = K.field({ label: "Instructions / body", kind: "textarea", rows: 10, placeholder: "Skill instructions...", mono: true });
        body.appendChild(name.wrap);
        body.appendChild(desc.wrap);
        body.appendChild(content.wrap);
        body.appendChild(K.button("Create skill", {
          primary: true,
          onClick: async function () {
            const n = name.value.trim();
            if (!n) return;
            try {
              await vk.invoke("skill_create", { name: n, description: desc.value.trim(), body: content.value });
              close();
              K.toast("Skill created", { kind: "ok" });
              S.tab = "skills";
              S.selected.skills = n;
              await load(vk, true);
            } catch (e) {
              vk.showError("Skill create failed", e);
            }
          }
        }));
      }
    });
  }

  function openImportSkill(vk) {
    K.openModal({
      title: "Import skill",
      sub: "Import an existing skill directory or SKILL.md path.",
      render: function (body, close) {
        const f = K.field({ label: "Skill path", placeholder: "/path/to/skill" });
        body.appendChild(f.wrap);
        body.appendChild(K.button("Import", {
          primary: true,
          onClick: async function () {
            const p = f.value.trim();
            if (!p) return;
            try {
              await vk.invoke("skill_import", { path: p });
              close();
              K.toast("Skill imported", { kind: "ok" });
              S.tab = "skills";
              await load(vk, true);
            } catch (e) {
              vk.showError("Skill import failed", e);
            }
          }
        }));
      }
    });
  }

  function openInstallPlugin(vk) {
    K.openModal({
      title: "Install plugin",
      sub: "Install a plugin from a local path.",
      render: function (body, close) {
        body.appendChild(K.banner("warn", "Security note", "Install only plugins you trust. The plugin path is passed to the runtime plugin installer."));
        const f = K.field({ label: "Plugin path", placeholder: "/path/to/plugin" });
        body.appendChild(f.wrap);
        body.appendChild(K.button("Install", {
          primary: true,
          onClick: async function () {
            const p = f.value.trim();
            if (!p) return;
            try {
              const id = await vk.invoke("plugin_install", { path: p });
              close();
              K.toast("Plugin installed: " + id, { kind: "ok" });
              S.tab = "plugins";
              S.selected.plugins = id;
              await load(vk, true);
            } catch (e) {
              vk.showError("Install failed", e);
            }
          }
        }));
      }
    });
  }

  function openRenameSkill(vk, skill) {
    K.openModal({
      title: "Rename skill",
      sub: skill.name,
      render: function (body, close) {
        const f = K.field({ label: "New name", value: skill.name });
        body.appendChild(f.wrap);
        body.appendChild(K.button("Rename", {
          primary: true,
          onClick: async function () {
            const nn = f.value.trim();
            if (!nn || nn === skill.name) return;
            try {
              await vk.invoke("skill_rename", { name: skill.name, newName: nn });
              close();
              S.selected.skills = nn;
              K.toast("Skill renamed", { kind: "ok" });
              await load(vk, true);
            } catch (e) {
              vk.showError("Rename failed", e);
            }
          }
        }));
      }
    });
  }

  function kvItem(label, value, mono) {
    const box = K.makeNode("div");
    box.appendChild(K.makeNode("div", "vk-cap-kv-label", label));
    box.appendChild(K.makeNode("div", "vk-cap-kv-val" + (mono ? " mono" : ""), value == null || value === "" ? "—" : String(value)));
    return box;
  }

  function buildDetail(vk, item) {
    const pane = K.makeNode("div", "vk-cap-detail");
    if (!item) {
      pane.appendChild(K.makeNode("div", "vk-cap-empty", "Select an item from the list to inspect and configure it."));
      return pane;
    }

    const head = K.makeNode("div", "vk-cap-detail-head");
    const idBox = K.makeNode("div", "vk-cap-detail-id");
    const iconBox = K.makeNode("span", "vk-cap-icon vk-cap-icon-lg");
    iconBox.appendChild(K.icon(item.icon, 18));
    idBox.appendChild(iconBox);

    const titles = K.makeNode("div");
    titles.appendChild(K.makeNode("h3", "vk-cap-detail-title", item.name));
    const badges = K.makeNode("div", "vk-cap-detail-badges");
    badges.appendChild(K.makeNode("span", "vk-cap-tag", item.tag));
    badges.appendChild(K.makeNode("span", "vk-cap-pill " + (item.enabled ? "is-on" : "is-off"), item.enabled ? "Enabled" : "Disabled"));
    titles.appendChild(badges);
    idBox.appendChild(titles);
    head.appendChild(idBox);

    const actBar = K.makeNode("div", "vk-cap-detail-actions");
    const busy = S.busy === S.tab + ":" + item.key;

    if (S.tab === "skills") {
      const sk = item.raw;
      actBar.appendChild(K.button(sk.enabled ? "Disable" : "Enable", {
        small: true,
        primary: !sk.enabled,
        disabled: busy,
        onClick: async function () {
          S.busy = S.tab + ":" + item.key;
          vk.refreshView();
          try {
            await vk.invoke(sk.enabled ? "skill_disable" : "skill_enable", { name: sk.name });
            K.toast((sk.enabled ? "Disabled " : "Enabled ") + sk.name, { kind: "ok" });
            await load(vk, true);
          } catch (e) {
            vk.showError("Skill update failed", e);
          } finally {
            S.busy = "";
            if (isActive(vk)) vk.refreshView();
          }
        }
      }));
      actBar.appendChild(K.button("Rename", { small: true, disabled: busy, onClick: function () { openRenameSkill(vk, sk); } }));
      actBar.appendChild(K.button("Delete", {
        small: true,
        danger: true,
        disabled: busy,
        onClick: async function () {
          const ok = await K.confirmDialog({
            title: "Delete skill?",
            text: "Delete " + sk.name + "? This cannot be undone.",
            danger: true,
            confirmLabel: "Delete"
          });
          if (!ok) return;
          S.busy = S.tab + ":" + item.key;
          vk.refreshView();
          try {
            await vk.invoke("skill_delete", { name: sk.name });
            S.selected.skills = "";
            K.toast("Skill deleted", { kind: "ok" });
            await load(vk, true);
          } catch (e) {
            vk.showError("Delete failed", e);
          } finally {
            S.busy = "";
            if (isActive(vk)) vk.refreshView();
          }
        }
      }));
    } else if (S.tab === "plugins") {
      const p = item.raw;
      actBar.appendChild(K.button(p.enabled ? "Disable" : "Enable", {
        small: true,
        primary: !p.enabled,
        disabled: busy,
        onClick: async function () {
          S.busy = S.tab + ":" + item.key;
          vk.refreshView();
          try {
            await vk.invoke("plugin_set_enabled", { id: p.id, enabled: !p.enabled });
            K.toast((p.enabled ? "Disabled " : "Enabled ") + (p.name || p.id), { kind: "ok" });
            await load(vk, true);
          } catch (e) {
            vk.showError("Plugin update failed", e);
          } finally {
            S.busy = "";
            if (isActive(vk)) vk.refreshView();
          }
        }
      }));
      actBar.appendChild(K.button("Uninstall", {
        small: true,
        danger: true,
        disabled: busy,
        onClick: async function () {
          const ok = await K.confirmDialog({
            title: "Uninstall plugin?",
            text: "Remove " + (p.name || p.id) + "?",
            danger: true,
            confirmLabel: "Uninstall"
          });
          if (!ok) return;
          S.busy = S.tab + ":" + item.key;
          vk.refreshView();
          try {
            await vk.invoke("plugin_uninstall", { id: p.id });
            S.selected.plugins = "";
            K.toast("Plugin uninstalled", { kind: "ok" });
            await load(vk, true);
          } catch (e) {
            vk.showError("Uninstall failed", e);
          } finally {
            S.busy = "";
            if (isActive(vk)) vk.refreshView();
          }
        }
      }));
    } else if (S.tab === "tools") {
      const t = item.raw;
      actBar.appendChild(K.button(t.enabled ? "Disable" : "Enable", {
        small: true,
        primary: !t.enabled,
        disabled: busy,
        onClick: async function () {
          S.busy = S.tab + ":" + item.key;
          vk.refreshView();
          try {
            await vk.invoke(t.enabled ? "tool_disable" : "tool_enable", { name: t.name });
            K.toast((t.enabled ? "Disabled " : "Enabled ") + t.name, { kind: "ok" });
            await load(vk, true);
          } catch (e) {
            vk.showError("Tool toggle failed", e);
          } finally {
            S.busy = "";
            if (isActive(vk)) vk.refreshView();
          }
        }
      }));
    } else if (S.tab === "connectors") {
      const c = item.raw;
      if (c.configured) {
        actBar.appendChild(K.button(c.enabled ? "Disable" : "Enable", {
          small: true,
          primary: !c.enabled,
          disabled: busy,
          onClick: async function () {
            S.busy = S.tab + ":" + item.key;
            vk.refreshView();
            try {
              await vk.invoke("mcp_config_set_enabled", { name: c.name, enabled: !c.enabled });
              K.toast((c.enabled ? "Disabled " : "Enabled ") + c.name, { kind: "ok" });
              await load(vk, true);
            } catch (e) {
              vk.showError("Connector update failed", e);
            } finally {
              S.busy = "";
              if (isActive(vk)) vk.refreshView();
            }
          }
        }));
      }
      actBar.appendChild(K.button("Manage in Connections", {
        small: true,
        onClick: function () {
          if (typeof vk.setView === "function") vk.setView("connections");
        }
      }));
    }

    head.appendChild(actBar);
    pane.appendChild(head);

    pane.appendChild(K.makeNode("div", "vk-cap-desc", item.desc || "No description provided."));

    const kvBox = K.makeNode("div", "vk-cap-kv-box");
    if (S.tab === "skills") {
      kvBox.appendChild(kvItem("Scope", item.raw.scope || "local"));
      kvBox.appendChild(kvItem("Status", item.enabled ? "Enabled" : "Disabled"));
    } else if (S.tab === "plugins") {
      kvBox.appendChild(kvItem("Plugin ID", item.raw.id, true));
      kvBox.appendChild(kvItem("Runtime State", item.raw.state || (item.enabled ? "Active" : "Disabled")));
      kvBox.appendChild(kvItem("Status", item.enabled ? "Enabled" : "Disabled"));
      if (item.raw.path) kvBox.appendChild(kvItem("Path", item.raw.path, true));
    } else if (S.tab === "connectors") {
      const c = item.raw;
      kvBox.appendChild(kvItem("Transport", c.transport || "stdio"));
      kvBox.appendChild(kvItem("Runtime Tools", String(c.tools || 0)));
      kvBox.appendChild(kvItem("Command", c.command || "—", true));
      kvBox.appendChild(kvItem("Timeout", c.timeoutSecs ? c.timeoutSecs + "s" : "Default"));
    } else {
      kvBox.appendChild(kvItem("Tool Name", item.raw.name, true));
      kvBox.appendChild(kvItem("Status", item.enabled ? "Enabled" : "Disabled"));
    }
    pane.appendChild(kvBox);

    if (S.tab === "skills") {
      const skName = item.raw.name;
      pane.appendChild(K.makeNode("div", "vk-cap-sec-label", "SKILL CONTENT"));
      if (S.skillDetails[skName] === undefined) {
        fetchSkillDetail(vk, skName);
        pane.appendChild(K.loadingState("Loading skill content…"));
      } else {
        const val = S.skillDetails[skName];
        const text = typeof val === "string"
          ? val
          : (val && typeof val.body === "string" ? val.body : JSON.stringify(val, null, 2));
        pane.appendChild(K.makeNode("pre", "vk-cap-code", text || "(empty)"));
      }
    } else if (S.tab === "connectors" && item.raw.envKeys && item.raw.envKeys.length) {
      pane.appendChild(K.makeNode("div", "vk-cap-sec-label", "ENVIRONMENT KEYS"));
      pane.appendChild(K.makeNode("pre", "vk-cap-code", item.raw.envKeys.join("\n")));
    }

    return pane;
  }

  function build(vk) {
    ensureStyles();
    const root = K.makeNode("div", "view-body vk-cap-root");

    if (S.loading && !S.skills.length && !S.tools.length && !S.plugins.length && !S.mcpConfig.length) {
      root.appendChild(K.loadingState("Loading capabilities from runtime…"));
      return root;
    }
    if (S.error && !S.skills.length && !S.tools.length && !S.plugins.length) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk, true); } }));
      return root;
    }
    if (S.error) root.appendChild(K.banner("warn", "Some capability data could not be loaded", S.error));
    if (S.errors.length) root.appendChild(K.banner("warn", "Runtime reported capability errors", S.errors.join(" · ")));

    const connectors = mergedConnectors();
    const tabDefs = [
      { id: "plugins", label: "Plugins", count: S.plugins.length },
      { id: "skills", label: "Skills", count: S.skills.length },
      { id: "connectors", label: "Connectors", count: connectors.length },
      { id: "tools", label: "Tools", count: S.tools.length }
    ];

    const tabBar = K.makeNode("div", "vk-cap-tabs");
    tabDefs.forEach(function (t) {
      const btn = K.makeNode("button", "vk-cap-tab" + (S.tab === t.id ? " is-active" : ""));
      btn.type = "button";
      btn.appendChild(document.createTextNode(t.label));
      if (t.id === "skills" || t.id === "tools" || t.count > 0) {
        btn.appendChild(K.makeNode("span", "vk-cap-tab-count", String(t.count)));
      }
      btn.addEventListener("click", function () {
        if (S.tab === t.id) return;
        S.tab = t.id;
        vk.refreshView();
      });
      tabBar.appendChild(btn);
    });
    root.appendChild(tabBar);

    const bar = K.makeNode("div", "vk-cap-bar");
    const searchWrap = K.makeNode("div", "vk-cap-search");
    searchWrap.appendChild(K.icon("search", 14));
    const searchInput = document.createElement("input");
    searchInput.type = "text";
    searchInput.placeholder = "Search plugins/skills/tools...";
    searchInput.value = S.query;
    searchInput.autocomplete = "off";
    searchInput.spellcheck = false;
    searchWrap.appendChild(searchInput);
    bar.appendChild(searchWrap);

    bar.appendChild(K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }));
    if (S.tab === "plugins") {
      bar.appendChild(K.button("Install plugin", { small: true, primary: true, icon: "plus", onClick: function () { openInstallPlugin(vk); } }));
    } else {
      bar.appendChild(K.button("Import skill", { small: true, icon: "upload", onClick: function () { openImportSkill(vk); } }));
      bar.appendChild(K.button("New skill", { small: true, primary: true, icon: "plus", onClick: function () { openCreateSkill(vk); } }));
    }
    root.appendChild(bar);

    const split = K.makeNode("div", "vk-cap-split");
    const listEl = K.makeNode("div", "vk-cap-list");
    const detailWrap = K.makeNode("div");
    split.appendChild(listEl);
    split.appendChild(detailWrap);
    root.appendChild(split);

    function paint() {
      const all = currentItems();
      const q = String(S.query || "").trim().toLowerCase();
      const visible = all.filter(function (it) {
        if (!q) return true;
        return (it.name + " " + it.desc + " " + it.tag).toLowerCase().indexOf(q) !== -1;
      });

      let sel = S.selected[S.tab];
      if (!visible.some(function (it) { return it.key === sel; })) {
        sel = visible.length ? visible[0].key : "";
        S.selected[S.tab] = sel;
      }

      listEl.textContent = "";
      if (!visible.length) {
        listEl.appendChild(K.makeNode("div", "vk-cap-empty", q ? "No matching items." : "No items in this category."));
      } else {
        visible.forEach(function (it) {
          const card = K.makeNode("button", "vk-cap-card" + (it.key === sel ? " is-selected" : ""));
          card.type = "button";

          const top = K.makeNode("div", "vk-cap-card-top");
          const ic = K.makeNode("span", "vk-cap-icon");
          ic.appendChild(K.icon(it.icon, 14));
          top.appendChild(ic);
          top.appendChild(K.makeNode("span", "vk-cap-name", it.name));
          card.appendChild(top);

          card.appendChild(K.makeNode("div", "vk-cap-desc", it.desc));

          const foot = K.makeNode("div", "vk-cap-card-foot");
          foot.appendChild(K.makeNode("span", "vk-cap-tag", it.tag));
          foot.appendChild(K.makeNode("span", "vk-cap-pill " + (it.enabled ? "is-on" : "is-off"), it.enabled ? "Enabled" : "Disabled"));
          card.appendChild(foot);

          card.addEventListener("click", function () {
            if (S.selected[S.tab] === it.key) return;
            S.selected[S.tab] = it.key;
            paint();
          });
          listEl.appendChild(card);
        });
      }

      detailWrap.textContent = "";
      const active = visible.filter(function (it) { return it.key === sel; })[0] || null;
      detailWrap.appendChild(buildDetail(vk, active));
    }

    searchInput.addEventListener("input", function () {
      S.query = searchInput.value;
      paint();
    });

    paint();
    return root;
  }

  function actions() {
    return [];
  }

  window.VK_MODULES.capabilities = {
    icon: "shapes",
    title: "Capabilities",
    sub: "Plugins, skills, MCP connectors, and tools reported by the running Vikram runtime.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
