(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { items: null, loading: false, error: "" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.items && !force) { vk.refreshView(); return; }
    S.loading = true;
    S.error = "";
    vk.refreshView();
    try {
      S.items = await vk.invoke("list_bots");
    } catch (e) {
      S.error = vk.errorText(e);
      S.items = S.items || [];
    }
    S.loading = false;
    if (vk.state.view === "profiles") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); vk.loadBots(); } }),
      K.button("New bot", { small: true, primary: true, icon: "plus", onClick: function () { createBot(vk); } })
    ];
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.items) { root.appendChild(K.loadingState("Loading bots/profiles…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Bots load issue", S.error));
    const items = Array.isArray(S.items) ? S.items : [];
    if (!items.length) {
      root.appendChild(K.emptyState("bot", "No bots/profiles", "Create a bot profile to give Vikram specialized roles."));
      return root;
    }
    const rows = items.map(function (b) {
      return K.listRow({
        icon: "bot",
        label: b.name || b.id,
        desc: (b.role || "") + (b.description ? " · " + b.description : ""),
        value: b.stateLabel || b.state || "",
        pill: b.state || "bot",
        pillOn: String(b.state || "").toLowerCase() === "working",
        onClick: function () { openBot(vk, b); }
      });
    });
    root.appendChild(K.sectionBlock("Bots / profiles", rows));
    return root;
  }

  function createBot(vk) {
    K.openModal({
      title: "Create bot",
      sub: "Creates a real Vikram bot profile.",
      render: function (body, close) {
        const name = K.field({ label: "Name", placeholder: "researcher" });
        const role = K.field({ label: "Role", placeholder: "researcher" });
        const desc = K.field({ label: "Description", kind: "textarea", rows: 4, placeholder: "What this bot is for" });
        body.appendChild(name.wrap);
        body.appendChild(role.wrap);
        body.appendChild(desc.wrap);
        body.appendChild(K.button("Create", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("bot_create", { name: name.value.trim(), role: role.value.trim(), description: desc.value });
              close();
              K.toast("Bot created", { kind: "ok" });
              load(vk, true);
              vk.loadBots();
            } catch (e) { vk.showError("Create failed", e); }
          }
        }));
      }
    });
  }

  function openBot(vk, b) {
    K.openModal({
      title: b.name || b.id,
      sub: b.id,
      wide: true,
      render: function (body, close) {
        body.appendChild(K.kvRow("Role", b.role || "—"));
        const stateRow = K.kvRow("State", b.stateLabel || b.state || "—");
        body.appendChild(stateRow);
        body.appendChild(K.kvRow("Session", b.session || "—", { mono: true }));
        body.appendChild(K.kvRow("Description", b.description || "—"));
        if (b.task) body.appendChild(K.kvRow("Task", b.task));

        async function runControl(control, label, nextState) {
          try {
            await vk.invoke("bot_control", { botId: b.id, control: control });
            K.toast(label, { kind: "ok" });
            const valEl = stateRow.querySelector(".kv-val");
            if (valEl && nextState) valEl.textContent = nextState;
            load(vk, true);
            vk.loadBots();
          } catch (e) { vk.showError("Control failed", e); }
        }

        body.appendChild(K.makeNode("h3", "view-section-title", "Control"));
        body.appendChild(K.toolbar([
          K.button("Start", { small: true, primary: true, icon: "play", onClick: function () { runControl("resume", "Bot started", "working"); } }),
          K.button("Pause", { small: true, icon: "pause", onClick: function () { runControl("pause", "Bot paused", "paused"); } }),
          K.button("Stop", { small: true, danger: true, icon: "square", onClick: function () { runControl("stop", "Bot stopped", "stopped"); } })
        ]));

        body.appendChild(K.makeNode("h3", "view-section-title", "Soul / prompt"));
        const soul = K.field({ label: "Soul", kind: "textarea", rows: 10, value: b.soul || "", mono: true });
        body.appendChild(soul.wrap);

        body.appendChild(K.toolbar([
          K.button("Save soul", {
            primary: true,
            small: true,
            onClick: async function () {
              try {
                await vk.invoke("bot_set_soul", { botId: b.id, soul: soul.value });
                K.toast("Soul saved", { kind: "ok" });
                load(vk, true);
              } catch (e) { vk.showError("Save failed", e); }
            }
          }),
          K.button("Chat", {
            small: true,
            onClick: async function () {
              try {
                const sid = await vk.invoke("bot_chat", { botId: b.id });
                close();
                if (sid) vk.openSession(sid);
                vk.loadBots();
              } catch (e) { vk.showError("Open chat failed", e); }
            }
          }),
          K.button("New chat", {
            small: true,
            onClick: async function () {
              try {
                const sid = await vk.invoke("bot_new_chat", { botId: b.id });
                close();
                if (sid) vk.openSession(sid);
                vk.loadBots();
                load(vk, true);
              } catch (e) { vk.showError("New chat failed", e); }
            }
          }),
          K.button("Rename", { small: true, onClick: function () { renameBot(vk, b, close); } }),
          K.button("Set role", { small: true, onClick: function () { setRole(vk, b, close); } }),
          K.button("Delete", {
            small: true,
            danger: true,
            onClick: async function () {
              const ok = await K.confirmDialog({
                title: "Delete bot?",
                text: "Delete " + (b.name || b.id) + "?",
                danger: true,
                confirmLabel: "Delete"
              });
              if (!ok) return;
              try {
                await vk.invoke("bot_delete", { botId: b.id });
                close();
                K.toast("Bot deleted", { kind: "ok" });
                load(vk, true);
                vk.loadBots();
              } catch (e) { vk.showError("Delete failed", e); }
            }
          })
        ]));
      }
    });
  }

  function renameBot(vk, b, closeParent) {
    K.openModal({
      title: "Rename bot",
      sub: b.name || b.id,
      render: function (body, close) {
        const f = K.field({ label: "Name", value: b.name || "" });
        body.appendChild(f.wrap);
        body.appendChild(K.button("Save", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("bot_rename", { botId: b.id, name: f.value.trim() });
              close();
              closeParent();
              load(vk, true);
              vk.loadBots();
            } catch (e) { vk.showError("Rename failed", e); }
          }
        }));
      }
    });
  }

  function setRole(vk, b, closeParent) {
    K.openModal({
      title: "Set role",
      sub: b.name || b.id,
      render: function (body, close) {
        const f = K.field({ label: "Role", value: b.role || "" });
        body.appendChild(f.wrap);
        body.appendChild(K.button("Save", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("bot_set_role", { botId: b.id, role: f.value.trim() });
              close();
              closeParent();
              load(vk, true);
              vk.loadBots();
            } catch (e) { vk.showError("Role update failed", e); }
          }
        }));
      }
    });
  }

  window.VK_MODULES.profiles = {
    icon: "bot",
    title: "Profiles / Bots",
    sub: "Bot profiles, souls, and dedicated chats.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
