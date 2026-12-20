(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { memory: null, skills: null, loading: false, error: "" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.memory && S.skills && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      const [mem, skills] = await Promise.all([
        vk.invoke("memory_list").catch(function (e) { S.error = vk.errorText(e); return []; }),
        vk.invoke("skill_list").catch(function () { return []; })
      ]);
      S.memory = Array.isArray(mem) ? mem : [];
      S.skills = Array.isArray(skills) ? skills : [];
    } catch (e) {
      S.error = vk.errorText(e);
    }
    S.loading = false;
    if (vk.state.view === "learning") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("Add memory", { small: true, primary: true, icon: "plus", onClick: function () { addMemory(vk); } })
    ];
  }

  function addMemory(vk) {
    K.openModal({
      title: "Save memory record",
      sub: "Persists a memory entry into Vikram's memory store.",
      render: function (body, close) {
        const key = K.field({ label: "Key", placeholder: "user.preference.editor" });
        const scope = K.field({ label: "Scope", value: "user", placeholder: "user | project | session" });
        const val = K.field({ label: "Value", kind: "textarea", rows: 5, placeholder: "Memory content..." });
        body.appendChild(key.wrap);
        body.appendChild(scope.wrap);
        body.appendChild(val.wrap);
        body.appendChild(K.button("Save", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("memory_save", { key: key.value.trim(), value: val.value, scope: scope.value.trim() || "user" });
              close();
              K.toast("Memory saved", { kind: "ok" });
              load(vk, true);
            } catch (e) { vk.showError("Save failed", e); }
          }
        }));
      }
    });
  }

  function openMemory(vk, m) {
    K.openModal({
      title: m.key || "Memory",
      sub: m.scope || "user",
      wide: true,
      render: function (body, close) {
        body.appendChild(K.kvRow("Key", m.key || "—", { mono: true }));
        body.appendChild(K.kvRow("Scope", m.scope || "user"));
        const val = K.field({ label: "Value", kind: "textarea", rows: 8, value: m.value || "", mono: true });
        body.appendChild(val.wrap);
        body.appendChild(K.toolbar([
          K.button("Save", {
            primary: true, small: true,
            onClick: async function () {
              try {
                await vk.invoke("memory_save", { key: m.key, value: val.value, scope: m.scope || "user" });
                close();
                K.toast("Memory updated", { kind: "ok" });
                load(vk, true);
              } catch (e) { vk.showError("Update failed", e); }
            }
          }),
          K.button("Delete", {
            danger: true, small: true,
            onClick: async function () {
              const ok = await K.confirmDialog({ title: "Delete memory?", text: "Delete " + (m.key || "entry") + "?", danger: true, confirmLabel: "Delete" });
              if (!ok) return;
              try {
                await vk.invoke("memory_delete", { key: m.key, scope: m.scope || "user" });
                close();
                K.toast("Memory deleted", { kind: "ok" });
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
    if (S.loading && !S.memory) { root.appendChild(K.loadingState("Loading learning & memory…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Learning load issue", S.error));
    const mem = S.memory || [];
    const skills = S.skills || [];

    const cards = K.makeNode("div", "card-grid");
    cards.appendChild(K.card("Memory store", [
      K.kvRow("Records", String(mem.length)),
      K.kvRow("User scope", String(mem.filter(function (m) { return (m.scope || "user") === "user"; }).length)),
      K.kvRow("Project scope", String(mem.filter(function (m) { return m.scope === "project"; }).length))
    ]));
    cards.appendChild(K.card("Procedural skills", [
      K.kvRow("Total skills", String(skills.length)),
      K.kvRow("Enabled", String(skills.filter(function (s) { return s.enabled !== false; }).length))
    ]));
    root.appendChild(cards);

    root.appendChild(K.sectionBlock("Memory records (" + mem.length + ")", mem.length
      ? mem.map(function (m) {
          return K.listRow({
            icon: "brain",
            label: m.key || "(key)",
            desc: K.shortText(m.value || "", 140),
            value: m.scope || "user",
            onClick: function () { openMemory(vk, m); }
          });
        })
      : [K.emptyState("brain", "No memory records yet", "Save preferences, facts, and project context here.")]));

    root.appendChild(K.sectionBlock("Learned skills (" + skills.length + ")", skills.length
      ? skills.slice(0, 25).map(function (s) {
          return K.listRow({
            icon: "sparkles",
            label: s.name || s.id || "skill",
            desc: s.description || "",
            pill: s.enabled === false ? "Disabled" : "Enabled",
            pillOn: s.enabled !== false,
            onClick: function () { vk.setView("library"); }
          });
        })
      : [K.emptyState("sparkles", "No learned skills", "Skills appear in Library and Capabilities.")]));

    return root;
  }

  window.VK_MODULES.learning = {
    icon: "brain",
    title: "Learning & Memory",
    sub: "Persistent memory records, user preferences, and learned procedural skills.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
