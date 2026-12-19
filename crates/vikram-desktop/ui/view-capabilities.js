(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { data: null, loading: false, error: "", tab: "skills" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.data && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      S.data = await vk.invoke("capabilities");
    } catch (e) {
      S.error = vk.errorText(e);
      S.data = S.data || { skills: [], tools: [], mcp: [], errors: [] };
    }
    S.loading = false;
    if (vk.state.view === "capabilities") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("New skill", { small: true, primary: true, icon: "plus", onClick: function () { openCreateSkill(vk); } })
    ];
  }

  function openCreateSkill(vk) {
    K.openModal({
      title: "Create skill",
      sub: "Creates a local Vikram skill (SKILL.md) in your skills directory.",
      render: function (body, close) {
        const name = K.field({ label: "Name", placeholder: "my-skill" });
        const desc = K.field({ label: "Description", placeholder: "What this skill does" });
        const content = K.field({ label: "Instructions / body", kind: "textarea", rows: 10, placeholder: "Skill instructions..." , mono: true});
        body.appendChild(name.wrap); body.appendChild(desc.wrap); body.appendChild(content.wrap);
        body.appendChild(K.button("Create skill", { primary: true, onClick: async function () {
          const n = name.value.trim(); if (!n) return;
          try {
            await vk.invoke("skill_create", { name: n, description: desc.value.trim(), body: content.value });
            close(); K.toast("Skill created", { kind: "ok" }); load(vk, true);
          } catch (e) { vk.showError("Skill create failed", e); }
        }}));
      }
    });
  }

  function openSkill(vk, skill) {
    K.openModal({
      title: skill.name,
      sub: skill.description || "Skill details",
      wide: true,
      render: function (body, close) {
        body.appendChild(K.loadingState("Loading skill…"));
        vk.invoke("skill_get", { name: skill.name }).then(function (value) {
          body.textContent = "";
          const meta = makeMeta(vk, skill);
          body.appendChild(meta);
          body.appendChild(K.codeBlock(typeof value === "string" ? value : JSON.stringify(value, null, 2), { mono: true }));
          const bar = K.toolbar([
            K.button(skill.enabled ? "Disable" : "Enable", { small: true, onClick: async function () {
              try { await vk.invoke(skill.enabled ? "skill_disable" : "skill_enable", { name: skill.name }); close(); load(vk, true); } catch (e) { vk.showError("Skill toggle failed", e); }
            }}),
            K.button("Rename", { small: true, onClick: function () { close(); renameSkill(vk, skill); } }),
            K.button("Delete", { small: true, danger: true, onClick: async function () {
              const ok = await K.confirmDialog({ title: "Delete skill?", text: "Delete " + skill.name + "? This cannot be undone.", danger: true, confirmLabel: "Delete" });
              if (!ok) return;
              try { await vk.invoke("skill_delete", { name: skill.name }); close(); load(vk, true); } catch (e) { vk.showError("Delete failed", e); }
            }}),
            K.button("Copy name", { small: true, onClick: function () { K.copyText(skill.name); } })
          ]);
          body.appendChild(bar);
        }, function (e) {
          body.textContent = "";
          body.appendChild(K.errorState(vk.errorText(e)));
        });
      }
    });
  }

  function makeMeta(vk, skill) {
    const box = K.makeNode("div", "meta-grid");
    box.appendChild(K.kvRow("Scope", skill.scope || "—"));
    box.appendChild(K.kvRow("Enabled", skill.enabled ? "yes" : "no"));
    box.appendChild(K.kvRow("Description", skill.description || "—"));
    return box;
  }

  function renameSkill(vk, skill) {
    K.openModal({ title: "Rename skill", sub: skill.name, render: function (body, close) {
      const f = K.field({ label: "New name", value: skill.name });
      body.appendChild(f.wrap);
      body.appendChild(K.button("Rename", { primary: true, onClick: async function () {
        const nn = f.value.trim(); if (!nn || nn === skill.name) return;
        try { await vk.invoke("skill_rename", { name: skill.name, newName: nn }); close(); load(vk, true); } catch (e) { vk.showError("Rename failed", e); }
      }}));
    }});
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) { root.appendChild(K.loadingState("Loading capabilities from runtime…")); return root; }
    if (S.error && !S.data) { root.appendChild(K.errorState(S.error)); return root; }
    const data = S.data || { skills: [], tools: [], mcp: [], errors: [] };
    if (S.error) root.appendChild(K.banner("warn", "Some capability data could not be loaded", S.error));
    if (Array.isArray(data.errors) && data.errors.length) root.appendChild(K.banner("warn", "Runtime reported capability errors", data.errors.join(" · ")));

    root.appendChild(K.tabs([
      { id: "skills", label: "Skills (" + (data.skills || []).length + ")" },
      { id: "tools", label: "Tools (" + (data.tools || []).length + ")" },
      { id: "mcp", label: "MCP (" + (data.mcp || []).length + ")" },
      { id: "plugins", label: "Plugins" }
    ], S.tab, function (id) { S.tab = id; vk.refreshView(); }));

    if (S.tab === "skills") {
      const rows = (data.skills || []).map(function (skill) {
        return K.listRow({
          icon: "sparkles", label: skill.name, desc: skill.description || "", value: skill.scope || "",
          pill: skill.enabled ? "Enabled" : "Disabled", pillOn: !!skill.enabled,
          onClick: function () { openSkill(vk, skill); }
        });
      });
      if (!rows.length) root.appendChild(K.emptyState("sparkles", "No skills reported", "Create a skill or check your Vikram skills directory."));
      else root.appendChild(K.sectionBlock("Skills", rows));
    } else if (S.tab === "tools") {
      const rows = (data.tools || []).map(function (tool) {
        return K.listRow({
          icon: "terminal", label: tool.name, desc: tool.description || "",
          pill: tool.enabled ? "Enabled" : "Disabled", pillOn: !!tool.enabled,
          onClick: function () { toggleTool(vk, tool); }
        });
      });
      if (!rows.length) root.appendChild(K.emptyState("terminal", "No tools reported", "The runtime did not report any tools."));
      else root.appendChild(K.sectionBlock("Tools", rows));
    } else if (S.tab === "mcp") {
      const rows = (data.mcp || []).map(function (server) {
        return K.listRow({
          icon: "globe", label: server.name, desc: server.transport || "MCP server",
          value: String(server.tools || 0) + " tools", pill: "server", pillOn: true
        });
      });
      if (!rows.length) root.appendChild(K.emptyState("globe", "No MCP servers", "Add MCP servers in Connections or the MCP config."));
      else root.appendChild(K.sectionBlock("MCP servers", rows));
      root.appendChild(K.banner("info", "MCP config", "Use the Connections page to edit MCP server config and runtime visibility."));
    } else if (S.tab === "plugins") {
      root.appendChild(buildPlugins(vk));
    }
    return root;
  }

  async function toggleTool(vk, tool) {
    try {
      await vk.invoke(tool.enabled ? "tool_disable" : "tool_enable", { name: tool.name });
      K.toast((tool.enabled ? "Disabled " : "Enabled ") + tool.name, { kind: "ok" });
      load(vk, true);
    } catch (e) { vk.showError("Tool toggle failed", e); }
  }

  function buildPlugins(vk) {
    const wrap = K.makeNode("div");
    wrap.appendChild(K.loadingState("Loading plugins…"));
    vk.invoke("plugins_list").then(function (list) {
      wrap.textContent = "";
      const items = Array.isArray(list) ? list : [];
      const bar = K.toolbar([
        K.button("Install from path", { small: true, primary: true, icon: "plus", onClick: function () { installPlugin(vk); } })
      ]);
      wrap.appendChild(bar);
      if (!items.length) { wrap.appendChild(K.emptyState("plug", "No plugins installed", "Install a local plugin by path.")); return; }
      const rows = items.map(function (p) {
        return K.listRow({
          icon: "plug", label: p.name || p.id, desc: p.id, value: p.state || "",
          pill: p.enabled ? "Enabled" : "Disabled", pillOn: !!p.enabled,
          onClick: function () { pluginActions(vk, p); }
        });
      });
      wrap.appendChild(K.sectionBlock("Installed plugins", rows));
    }, function (e) {
      wrap.textContent = "";
      wrap.appendChild(K.errorState(vk.errorText(e)));
    });
    return wrap;
  }

  function installPlugin(vk) {
    K.openModal({ title: "Install plugin", sub: "Install a plugin from a local path.", render: function (body, close) {
      body.appendChild(K.banner("warn", "Security note", "Install only plugins you trust. The plugin path is passed to the runtime plugin installer."));
      const f = K.field({ label: "Plugin path", placeholder: "/path/to/plugin" });
      body.appendChild(f.wrap);
      body.appendChild(K.button("Install", { primary: true, onClick: async function () {
        const p = f.value.trim(); if (!p) return;
        try { const id = await vk.invoke("plugin_install", { path: p }); close(); K.toast("Plugin installed: " + id, { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Install failed", e); }
      }}));
    }});
  }

  function pluginActions(vk, p) {
    K.openModal({ title: p.name || p.id, sub: p.id, render: function (body, close) {
      body.appendChild(K.kvRow("State", p.state || "—"));
      body.appendChild(K.kvRow("Enabled", p.enabled ? "yes" : "no"));
      const bar = K.toolbar([
        K.button(p.enabled ? "Disable" : "Enable", { small: true, onClick: async function () {
          try { await vk.invoke("plugin_set_enabled", { id: p.id, enabled: !p.enabled }); close(); K.toast("Plugin updated", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Plugin update failed", e); }
        }}),
        K.button("Uninstall", { small: true, danger: true, onClick: async function () {
          const ok = await K.confirmDialog({ title: "Uninstall plugin?", text: "Remove " + (p.name || p.id) + "?", danger: true, confirmLabel: "Uninstall" });
          if (!ok) return;
          try { await vk.invoke("plugin_uninstall", { id: p.id }); close(); K.toast("Plugin removed", { kind: "ok" }); vk.refreshView(); } catch (e) { vk.showError("Uninstall failed", e); }
        }})
      ]);
      body.appendChild(bar);
    }});
  }

  window.VK_MODULES.capabilities = {
    icon: "shapes",
    title: "Capabilities",
    sub: "Skills, tools, MCP servers, and plugins reported by the running Vikram runtime.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
