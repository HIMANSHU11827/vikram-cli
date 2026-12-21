(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { platforms: null, v3: null, status: null, memory: [], tasks: [], cron: [], approvals: [], loading: false, error: "" };

  function countText(val, fallbackLen) {
    if (typeof val === "number" && Number.isFinite(val)) return String(val);
    if (typeof fallbackLen === "number") return String(fallbackLen);
    return "—";
  }

  function formatTupleDesc(item) {
    if (!item || typeof item !== "object") return String(item == null ? "" : item);
    if (item.value !== undefined) {
      return typeof item.value === "string" ? item.value : JSON.stringify(item.value);
    }
    if (item.text !== undefined) return String(item.text);
    if (item.content !== undefined) return String(item.content);
    return JSON.stringify(item).slice(0, 180);
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (S.platforms && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      const [platforms, v3, status, memory, tasks, cron, approvals] = await Promise.all([
        vk.invoke("gateway_platforms").catch(function (e) { S.error = vk.errorText(e); return []; }),
        vk.invoke("v3_snapshot").catch(function () { return null; }),
        vk.invoke("v3_status").catch(function () { return null; }),
        vk.invoke("v3_memory").catch(function () { return []; }),
        vk.invoke("v3_tasks").catch(function () { return []; }),
        vk.invoke("v3_cron").catch(function () { return []; }),
        vk.invoke("v3_approvals").catch(function () { return []; })
      ]);
      S.platforms = Array.isArray(platforms) ? platforms : [];
      S.v3 = v3;
      S.status = status && typeof status === "object" ? status : null;
      S.memory = Array.isArray(memory) ? memory : (memory && Array.isArray(memory.memory) ? memory.memory : []);
      S.tasks = Array.isArray(tasks) ? tasks : (tasks && Array.isArray(tasks.tasks) ? tasks.tasks : []);
      S.cron = Array.isArray(cron) ? cron : (cron && Array.isArray(cron.cron) ? cron.cron : []);
      S.approvals = Array.isArray(approvals) ? approvals : (approvals && Array.isArray(approvals.approvals) ? approvals.approvals : []);
    } catch (e) { S.error = vk.errorText(e); }
    S.loading = false;
    if (vk.state.view === "gateway") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("Messaging", { small: true, primary: true, icon: "message-square", onClick: function () { vk.setView("messaging"); } })
    ];
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.platforms) { root.appendChild(K.loadingState("Loading gateway status…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Gateway load issue", S.error));
    const v3 = S.v3 || {};
    const status = S.status || {};
    const connected = !!(v3.connected || status.ok);
    const agents = Array.isArray(v3.agents) ? v3.agents : [];
    const memory = Array.isArray(S.memory) ? S.memory : [];
    const tasks = Array.isArray(S.tasks) ? S.tasks : [];
    const cron = Array.isArray(S.cron) ? S.cron : [];
    const approvals = Array.isArray(S.approvals) ? S.approvals : [];
    const platforms = S.platforms || [];

    const cards = K.makeNode("div", "card-grid");
    cards.appendChild(K.card("V3 Gateway", [
      K.kvRow("Status", connected ? "Connected" : "Offline"),
      K.kvRow("Endpoint", v3.gatewayUrl || "http://127.0.0.1:18789", { mono: true }),
      K.kvRow("Version", status.version || "—", { mono: true }),
      K.kvRow("Belief version", status.belief_version != null ? String(status.belief_version) : "—", { mono: true }),
      K.kvRow("Active sessions", countText(status.active_session_count)),
      K.kvRow("Bots", countText(status.bot_count, (v3.bots || []).length)),
      K.kvRow("Hives", countText(status.hive_count, (v3.hives || []).length)),
      K.kvRow("Cron jobs", connected ? countText(status.cron_count, cron.length) : "—"),
      K.kvRow("Pending approvals", connected ? countText(status.approval_count, approvals.length) : "—")
    ]));
    root.appendChild(cards);

    root.appendChild(K.sectionBlock("Agents (" + agents.length + ")", agents.length
      ? agents.map(function (a) {
          return K.listRow({
            icon: "bot",
            label: a.name || a.id || "agent",
            desc: a.id || "",
            pill: a.activity || (a.active ? "active" : "standby"),
            pillOn: !!a.active
          });
        })
      : [K.emptyState("bot", "No active agents", "Active V3 subagent sessions will appear here.")]));

    root.appendChild(K.sectionBlock("Memory tuples (" + memory.length + ")", memory.length
      ? memory.map(function (m) {
          return K.listRow({
            icon: "database",
            label: (m && (m.key || m.id)) || "memory",
            desc: formatTupleDesc(m),
            value: m && m.id && m.key ? String(m.id) : ""
          });
        })
      : [K.emptyState("database", "No memory tuples", "Gateway memory tuples will appear here.")]));

    root.appendChild(K.sectionBlock("Tasks (" + tasks.length + ")", tasks.length
      ? tasks.map(function (t) {
          const taskStatus = t && t.status ? String(t.status) : "";
          const isOpen = taskStatus && !/^(done|completed|closed|cancelled|failed)$/i.test(taskStatus);
          return K.listRow({
            icon: "check-square",
            label: (t && (t.title || t.name || t.id)) || "task",
            desc: t && t.description ? String(t.description) : (t && t.id ? String(t.id) : ""),
            pill: taskStatus || undefined,
            pillOn: isOpen
          });
        })
      : [K.emptyState("check-square", "No tasks", "Gateway task tuples will appear here.")]));

    if (connected) {
      root.appendChild(K.sectionBlock("Cron jobs (" + cron.length + ")", cron.length
        ? cron.map(function (c) {
            const enabled = c && c.enabled !== false;
            return K.listRow({
              icon: "watch-smart",
              label: (c && (c.name || c.id)) || "cron",
              desc: c && c.schedule ? String(c.schedule) : formatTupleDesc(c),
              pill: enabled ? "Enabled" : "Disabled",
              pillOn: enabled
            });
          })
        : [K.emptyState("watch-smart", "No cron jobs", "Gateway cron jobs will appear here.")]));

      root.appendChild(K.sectionBlock("Pending approvals (" + approvals.length + ")", approvals.length
        ? approvals.map(function (a) {
            const aid = a && (a.approval || a.id || a.approvalId || a.approval_id || "");
            const desc = a && (a.resource || a.reason || a.verb)
              ? [a.verb, a.resource, a.reason].filter(Boolean).join(" · ")
              : formatTupleDesc(a);
            return K.listRow({
              icon: "shield",
              label: String(aid || "approval"),
              desc: desc || "Pending approval",
              pill: a && a.status ? String(a.status) : "Pending",
              pillOn: true
            });
          })
        : [K.emptyState("shield", "No pending approvals", "Gateway approvals will appear here.")]));
    }

    root.appendChild(K.sectionBlock("Messaging channels (" + platforms.length + ")", platforms.length
      ? platforms.map(function (p) {
          return K.listRow({
            icon: "message-square",
            label: p.name || "channel",
            desc: (p.fields || []).join(", "),
            pill: p.enabled ? "Enabled" : "Disabled",
            pillOn: !!p.enabled,
            onClick: function () { vk.setView("messaging"); }
          });
        })
      : [K.emptyState("message-square", "No gateway channels", "Configure channels in Messaging.")]));

    return root;
  }

  window.VK_MODULES.gateway = {
    icon: "radio",
    title: "Gateway",
    sub: "V3 HTTP/SSE gateway status and messaging platform bridges.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
