(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { skills: null, tools: null, q: "", loading: false, error: "" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.skills && S.tools && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      const [skills, tools] = await Promise.all([
        vk.invoke("skill_list").catch(function (e) { S.error = vk.errorText(e); return []; }),
        vk.invoke("tools_list").catch(function () { return []; })
      ]);
      S.skills = Array.isArray(skills) ? skills : [];
      S.tools = Array.isArray(tools) ? tools : [];
    } catch (e) { S.error = vk.errorText(e); }
    S.loading = false;
    if (vk.state.view === "library") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("New skill", { small: true, primary: true, icon: "plus", onClick: function () { createSkill(vk); } })
    ];
  }

  function createSkill(vk) {
    K.openModal({
      title: "Create skill",
      sub: "Add a reusable skill to Vikram's library.",
      render: function (body, close) {
        const name = K.field({ label: "Skill name", placeholder: "my-skill" });
        const content = K.field({ label: "Skill markdown (SKILL.md)", kind: "textarea", rows: 10, mono: true, placeholder: "# Skill instructions..." });
        body.appendChild(name.wrap);
        body.appendChild(content.wrap);
        body.appendChild(K.button("Create", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("skill_create", { name: name.value.trim(), content: content.value });
              close();
              K.toast("Skill created", { kind: "ok" });
              load(vk, true);
            } catch (e) { vk.showError("Create failed", e); }
          }
        }));
      }
    });
  }

  function openSkill(vk, s) {
    K.openModal({
      title: s.name || "Skill",
      sub: s.path || "",
      wide: true,
      render: function (body, close) {
        const enabled = s.enabled !== false;
        body.appendChild(K.kvRow("Status", enabled ? "Enabled" : "Disabled"));
        if (s.description) body.appendChild(K.kvRow("Description", s.description));
        body.appendChild(K.toolbar([
          K.button(enabled ? "Disable" : "Enable", {
            small: true,
            onClick: async function () {
              try {
                await vk.invoke(enabled ? "skill_disable" : "skill_enable", { name: s.name });
                close();
                K.toast(enabled ? "Skill disabled" : "Skill enabled", { kind: "ok" });
                load(vk, true);
              } catch (e) { vk.showError("Toggle failed", e); }
            }
          }),
          K.button("Delete", {
            danger: true, small: true,
            onClick: async function () {
              const ok = await K.confirmDialog({ title: "Delete skill?", text: "Delete " + s.name + "?", danger: true, confirmLabel: "Delete" });
              if (!ok) return;
              try {
                await vk.invoke("skill_delete", { name: s.name });
                close();
                K.toast("Skill deleted", { kind: "ok" });
                load(vk, true);
              } catch (e) { vk.showError("Delete failed", e); }
            }
          })
        ]));
      }
    });
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.skills) { root.appendChild(K.loadingState("Loading library…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Library load issue", S.error));

    const search = K.field({ label: "Filter library", value: S.q, placeholder: "Search skills or tools..." });
    search.input.addEventListener("input", function (e) { S.q = e.target.value || ""; vk.refreshView(); });
    root.appendChild(search.wrap);

    const q = S.q.trim().toLowerCase();
    const skills = (S.skills || []).filter(function (s) {
      return !q || ((s.name || "") + " " + (s.description || "")).toLowerCase().indexOf(q) !== -1;
    });
    const tools = (S.tools || []).filter(function (t) {
      return !q || ((t.name || "") + " " + (t.description || "")).toLowerCase().indexOf(q) !== -1;
    });

    root.appendChild(K.sectionBlock("Skills (" + skills.length + ")", skills.length
      ? skills.map(function (s) {
          return K.listRow({
            icon: "book-open",
            label: s.name || "skill",
            desc: s.description || s.path || "",
            pill: s.enabled === false ? "Disabled" : "Enabled",
            pillOn: s.enabled !== false,
            onClick: function () { openSkill(vk, s); }
          });
        })
      : [K.emptyState("book-open", "No matching skills", "Create a new skill or clear the filter.")]));

    root.appendChild(K.sectionBlock("Tools (" + tools.length + ")", tools.length
      ? tools.map(function (t) {
          const on = t.enabled !== false;
          return K.listRow({
            icon: "wrench",
            label: t.name || "tool",
            desc: t.description || "",
            pill: on ? "Enabled" : "Disabled",
            pillOn: on,
            onClick: async function () {
              try {
                await vk.invoke(on ? "tool_disable" : "tool_enable", { name: t.name });
                K.toast((on ? "Disabled " : "Enabled ") + t.name, { kind: "ok" });
                load(vk, true);
              } catch (e) { vk.showError("Tool toggle failed", e); }
            }
          });
        })
      : [K.emptyState("wrench", "No matching tools", "Tools reported by the runtime appear here.")]));

    return root;
  }

  window.VK_MODULES.library = {
    icon: "book-open",
    title: "Library",
    sub: "Manage reusable skills and runtime tool availability.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
