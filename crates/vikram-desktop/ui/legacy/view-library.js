(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { skills: null, tools: null, q: "", loading: false, error: "" };

  function ensureStyles() {
    if (document.getElementById("vk-library-style")) return;
    const style = document.createElement("style");
    style.id = "vk-library-style";
    style.textContent =
      ".vk-skill-md-head{display:flex;align-items:center;justify-content:space-between;gap:8px;margin-top:12px}" +
      ".vk-skill-md-body{max-height:340px;overflow:auto;margin-top:8px}";
    document.head.appendChild(style);
  }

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
              await vk.invoke("skill_create", { name: name.value.trim(), description: "", body: content.value });
              close();
              K.toast("Skill created", { kind: "ok" });
              load(vk, true);
            } catch (e) { vk.showError("Create failed", e); }
          }
        }));
      }
    });
  }

  function renameSkill(vk, s, closeParent) {
    K.openModal({
      title: "Rename skill",
      sub: s.name || "Skill",
      render: function (body, close) {
        const nextName = K.field({ label: "New skill name", value: s.name || "" });
        body.appendChild(nextName.wrap);
        body.appendChild(K.button("Save", {
          primary: true,
          onClick: async function () {
            const val = nextName.value.trim();
            if (!val) { K.toast("Enter a skill name", { kind: "warn" }); return; }
            try {
              await vk.invoke("skill_rename", { name: s.name, newName: val });
              close();
              closeParent();
              K.toast("Skill renamed", { kind: "ok" });
              load(vk, true);
            } catch (e) { vk.showError("Rename failed", e); }
          }
        }));
      }
    });
  }

  function openSkill(vk, s) {
    ensureStyles();
    K.openModal({
      title: s.name || "Skill",
      sub: s.path || "",
      wide: true,
      render: function (body, close) {
        const enabled = s.enabled !== false;
        body.appendChild(K.kvRow("Status", enabled ? "Enabled" : "Disabled"));
        if (s.scope) body.appendChild(K.kvRow("Scope", s.scope));
        if (s.trust) body.appendChild(K.kvRow("Trust", String(s.trust)));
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
          K.button("Rename", {
            small: true,
            onClick: function () { renameSkill(vk, s, close); }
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

        const mdHead = K.makeNode("div", "vk-skill-md-head");
        mdHead.appendChild(K.makeNode("h3", "view-section-title", "SKILL.md"));
        let currentMd = "";
        const copyBtn = K.button("Copy SKILL.md", {
          small: true,
          icon: "copy",
          disabled: true,
          onClick: function () { K.copyText(currentMd); }
        });
        mdHead.appendChild(copyBtn);
        body.appendChild(mdHead);

        const mdBody = K.makeNode("div", "vk-skill-md-body");
        mdBody.appendChild(K.loadingState("Loading SKILL.md…"));
        body.appendChild(mdBody);

        vk.invoke("skill_get", { name: s.name }).then(function (detail) {
          if (!document.body.contains(mdBody)) return;
          K.clear(mdBody);
          if (!detail) {
            mdBody.appendChild(K.emptyState("book-open", "SKILL.md unavailable", "Skill details were not returned by the runtime."));
            return;
          }
          if (Array.isArray(detail.allowed_tools) && detail.allowed_tools.length) {
            mdBody.appendChild(K.kvRow("Allowed tools", detail.allowed_tools.join(", "), { mono: true }));
          }
          const md = detail.instructions || detail.content || detail.body || detail.markdown || "";
          currentMd = String(md);
          if (currentMd) {
            copyBtn.disabled = false;
            mdBody.appendChild(K.codeBlock(currentMd, { mono: true }));
          } else {
            mdBody.appendChild(K.makeNode("p", "view-section-empty", "SKILL.md body is empty."));
          }
        }).catch(function (e) {
          if (!document.body.contains(mdBody)) return;
          K.clear(mdBody);
          mdBody.appendChild(K.errorState(vk.errorText(e)));
        });
      }
    });
  }

  function build(vk) {
    ensureStyles();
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
