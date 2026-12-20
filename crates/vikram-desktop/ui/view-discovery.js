(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { caps: null, plugins: null, loading: false, error: "" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.caps && S.plugins && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      const [caps, plugins] = await Promise.all([
        vk.invoke("capabilities").catch(function (e) { S.error = vk.errorText(e); return { skills: [], tools: [], mcp: [] }; }),
        vk.invoke("plugins_list").catch(function () { return []; })
      ]);
      S.caps = caps || { skills: [], tools: [], mcp: [] };
      S.plugins = Array.isArray(plugins) ? plugins : [];
    } catch (e) { S.error = vk.errorText(e); }
    S.loading = false;
    if (vk.state.view === "discovery") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("Import skill", { small: true, primary: true, icon: "download", onClick: function () { importSkill(vk); } })
    ];
  }

  function importSkill(vk) {
    K.openModal({
      title: "Import skill",
      sub: "Import a skill folder or SKILL.md path into Vikram.",
      render: function (body, close) {
        const src = K.field({ label: "Source path or URL", placeholder: "/path/to/skill" });
        body.appendChild(src.wrap);
        body.appendChild(K.button("Import", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("skill_import", { source: src.value.trim() });
              close();
              K.toast("Skill imported", { kind: "ok" });
              load(vk, true);
            } catch (e) { vk.showError("Import failed", e); }
          }
        }));
      }
    });
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.caps) { root.appendChild(K.loadingState("Loading discovery catalog…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Discovery issue", S.error));
    const caps = S.caps || {};
    const plugins = S.plugins || [];
    const skills = caps.skills || [];
    const mcp = caps.mcp || [];

    root.appendChild(K.sectionBlock("Installed plugins (" + plugins.length + ")", plugins.length
      ? plugins.map(function (p) {
          const on = p.enabled !== false;
          return K.listRow({
            icon: "blocks",
            label: p.name || p.id || "plugin",
            desc: p.description || p.version || "",
            pill: on ? "Enabled" : "Disabled",
            pillOn: on,
            onClick: function () { vk.openSettings("plugins"); }
          });
        })
      : [K.emptyState("blocks", "No plugins installed", "Install plugins from Settings → Plugins.")]));

    root.appendChild(K.sectionBlock("Available skills (" + skills.length + ")", skills.length
      ? skills.slice(0, 30).map(function (s) {
          return K.listRow({
            icon: "sparkles",
            label: s.name || "skill",
            desc: s.description || "",
            onClick: function () { vk.setView("library"); }
          });
        })
      : [K.emptyState("sparkles", "No skills found", "Import or create skills in Library.")]));

    root.appendChild(K.sectionBlock("MCP integrations (" + mcp.length + ")", mcp.length
      ? mcp.map(function (m) {
          return K.listRow({
            icon: "plug",
            label: m.name || m.id || "mcp",
            desc: m.command || "",
            onClick: function () { vk.setView("connections"); }
          });
        })
      : [K.emptyState("plug", "No MCP servers", "Configure MCP servers in Connections.")]));

    return root;
  }

  window.VK_MODULES.discovery = {
    icon: "compass",
    title: "Discovery",
    sub: "Explore installed plugins, skills, and MCP integrations.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
