(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { data: null, loading: false, error: "" };

  function ensureStyles() {
    if (document.getElementById("vk-cc-style")) return;
    const style = document.createElement("style");
    style.id = "vk-cc-style";
    style.textContent =
      ".vk-row-actions{display:inline-flex;align-items:center;gap:6px;margin-left:8px;flex-shrink:0}" +
      ".vk-kpi-strip{display:grid;grid-template-columns:repeat(auto-fit,minmax(130px,1fr));gap:10px;margin-bottom:14px}" +
      ".vk-kpi{padding:10px 12px;border-radius:10px;border:1px solid var(--line,rgba(255,255,255,.1));background:var(--surface-2,rgba(255,255,255,.03))}" +
      ".vk-kpi-label{font-size:11px;opacity:.7;text-transform:uppercase;letter-spacing:.04em}" +
      ".vk-kpi-val{font-size:18px;font-weight:600;margin-top:4px}";
    document.head.appendChild(style);
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (S.data && !force) { vk.refreshView(); return; }
    S.loading = true;
    S.error = "";
    vk.refreshView();
    try {
      const [status, metrics, usage, system, approvals, tasks] = await Promise.all([
        vk.invoke("runtime_status").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("runtime_metrics").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("usage_overview").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("system_info").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("list_approvals").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("tasks_list").catch(function (e) { return { error: vk.errorText(e) }; })
      ]);
      S.data = { status: status, metrics: metrics, usage: usage, system: system, approvals: approvals, tasks: tasks };
    } catch (e) {
      S.error = vk.errorText(e);
      S.data = S.data || {};
    }
    S.loading = false;
    if (vk.state.view === "command-center") vk.refreshView();
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
  }

  function approvalIdOf(a) {
    return a && (a.approval || a.id || a.approvalId || a.approval_id || "");
  }

  function approvalDescOf(a) {
    if (!a) return "";
    const parts = [];
    if (a.verb) parts.push(String(a.verb));
    if (a.resource) parts.push(String(a.resource));
    if (a.reason) parts.push(String(a.reason));
    const preview = K.approvalPreviewText(a.preview);
    if (preview) parts.push(K.shortText(preview, 100));
    return parts.join(" · ") || "Pending approval";
  }

  function taskIdOf(t) {
    return t && (t.id || t.taskId || t.task_id || "");
  }

  function kpiTile(label, value) {
    const box = K.makeNode("div", "vk-kpi");
    box.appendChild(K.makeNode("div", "vk-kpi-label", label));
    box.appendChild(K.makeNode("div", "vk-kpi-val", value == null || value === "" ? "—" : String(value)));
    return box;
  }

  function buildRuntimeRows(st, met, sys, vk) {
    if (typeof st === "string") {
      return [
        K.kvRow("Status", st),
        K.kvRow("Backend", sys.backend || vk.state.backend || "—"),
        K.kvRow("Mode", sys.mode || vk.state.mode || "—")
      ];
    }
    if (!st || typeof st !== "object") {
      return [
        K.kvRow("Status", "—"),
        K.kvRow("Backend", sys.backend || vk.state.backend || "—"),
        K.kvRow("Mode", sys.mode || vk.state.mode || "—")
      ];
    }
    if (st.error) {
      return [
        K.kvRow("Status", "Unavailable (" + st.error + ")"),
        K.kvRow("Backend", sys.backend || vk.state.backend || "—"),
        K.kvRow("Mode", sys.mode || vk.state.mode || "—")
      ];
    }
    const stateLabel = st.state || st.status || st.activity || (st.busy ? "Busy" : (st.idle === false ? "Active" : "Ready"));
    const rows = [
      K.kvRow("State", String(stateLabel)),
      K.kvRow("Model", st.model || met.model || vk.state.model || "—"),
      K.kvRow("Provider", st.provider || met.provider || "—"),
      K.kvRow("Backend", sys.backend || vk.state.backend || "—"),
      K.kvRow("Mode", sys.mode || vk.state.mode || "—")
    ];
    if (st.session || st.active_session) rows.push(K.kvRow("Session", st.session || st.active_session, { mono: true }));
    if (st.thinking !== undefined || met.thinking !== undefined) {
      rows.push(K.kvRow("Reasoning", (st.thinking || met.thinking) ? "Enabled" : "Off"));
    }
    return rows;
  }

  function buildMetricsRows(met) {
    if (!met || typeof met !== "object") return [K.kvRow("Metrics", met == null ? "—" : String(met))];
    if (met.error) return [K.kvRow("Metrics", "Unavailable (" + met.error + ")")];
    const ctxUsed = met.context_used != null ? K.fmtNumber(met.context_used) : "—";
    const ctxWin = met.context_window != null ? " / " + K.fmtNumber(met.context_window) : "";
    const tokRate = met.tokens_per_sec != null ? Number(met.tokens_per_sec).toFixed(1) + " tok/s" : "—";
    const elapsed = met.turn_elapsed_ms != null ? K.fmtDuration(met.turn_elapsed_ms) : (met.elapsed_ms != null ? K.fmtDuration(met.elapsed_ms) : "—");
    return [
      K.kvRow("Context", ctxUsed + ctxWin),
      K.kvRow("Speed", tokRate),
      K.kvRow("Turn time", elapsed),
      K.kvRow("Compactions", K.fmtNumber(met.context_compactions)),
      K.kvRow("MCP", K.fmtNumber(met.mcp_connected) + " / " + K.fmtNumber(met.mcp_configured)),
      K.kvRow("Plugins", K.fmtNumber(met.plugins_loaded) + " / " + K.fmtNumber(met.plugins_installed)),
      K.kvRow("Skills", K.fmtNumber(met.skills_loaded) + " / " + K.fmtNumber(met.skills_discovered))
    ];
  }

  function build(vk) {
    ensureStyles();
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) { root.appendChild(K.loadingState("Loading command center…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Command center issue", S.error));
    const d = S.data || {};
    const st = d.status || {};
    const met = d.metrics || {};
    const usage = (d.usage && d.usage.totals) || {};
    const sys = d.system || {};

    const approvals = Array.isArray(d.approvals) ? d.approvals : (d.approvals && d.approvals.error ? [] : []);
    const tasks = Array.isArray(d.tasks) ? d.tasks : (d.tasks && Array.isArray(d.tasks.tasks) ? d.tasks.tasks : []);

    const kpis = K.makeNode("div", "vk-kpi-strip");
    kpis.appendChild(kpiTile("Active bots", met.bots_active != null ? K.fmtNumber(met.bots_active) : "0"));
    kpis.appendChild(kpiTile("Background tasks", met.background_tasks != null ? K.fmtNumber(met.background_tasks) : String(tasks.length)));
    kpis.appendChild(kpiTile("Pending approvals", String(approvals.length)));
    kpis.appendChild(kpiTile("Speed", met.tokens_per_sec != null ? Number(met.tokens_per_sec).toFixed(1) + " tok/s" : "—"));
    kpis.appendChild(kpiTile("Total tokens", K.fmtNumber(usage.totalTokens)));
    root.appendChild(kpis);

    const cards = K.makeNode("div", "card-grid");
    cards.appendChild(K.card("Runtime", buildRuntimeRows(st, met, sys, vk)));
    cards.appendChild(K.card("Usage totals", [
      K.kvRow("Requests", K.fmtNumber(usage.requests)),
      K.kvRow("Total tokens", K.fmtNumber(usage.totalTokens)),
      K.kvRow("Est. USD", usage.estimatedCostUsd == null ? "—" : "$" + Number(usage.estimatedCostUsd).toFixed(4))
    ]));
    cards.appendChild(K.card("Metrics", buildMetricsRows(met)));
    root.appendChild(cards);

    if (d.approvals && d.approvals.error) root.appendChild(K.banner("warn", "Approvals unavailable", d.approvals.error));
    root.appendChild(K.sectionBlock("Approvals (" + approvals.length + ")", approvals.length
      ? approvals.map(function (a) {
          const aid = approvalIdOf(a);
          const act = K.makeNode("div", "vk-row-actions");
          if (aid) {
            act.appendChild(K.button("Allow", {
              primary: true,
              small: true,
              onClick: async function (e) {
                e.stopPropagation();
                try {
                  await vk.invoke("answer_approval", { approval: String(aid), allow: true, persist: false });
                  K.toast("Approval allowed", { kind: "ok" });
                  load(vk, true);
                } catch (err) { vk.showError("Approval failed", err); }
              }
            }));
            act.appendChild(K.button("Deny", {
              danger: true,
              small: true,
              onClick: async function (e) {
                e.stopPropagation();
                try {
                  await vk.invoke("answer_approval", { approval: String(aid), allow: false, persist: false });
                  K.toast("Approval denied", { kind: "ok" });
                  load(vk, true);
                } catch (err) { vk.showError("Approval failed", err); }
              }
            }));
          }
          return K.listRow({
            icon: "shield",
            label: String(aid || "approval"),
            desc: approvalDescOf(a),
            action: act,
            onClick: function () { approvalAction(vk, a); }
          });
        })
      : [K.emptyState("shield", "No pending approvals", "Approvals will appear when the runtime asks for them.")]));

    if (d.tasks && d.tasks.error) root.appendChild(K.banner("warn", "Tasks unavailable", d.tasks.error));
    root.appendChild(K.sectionBlock("Tasks (" + tasks.length + ")", tasks.length
      ? tasks.slice(0, 50).map(function (t) {
          const id = taskIdOf(t);
          const status = String(t.state || t.status || "");
          const isDone = status.toLowerCase() === "completed";
          const act = K.makeNode("div", "vk-row-actions");
          if (id && !isDone) {
            act.appendChild(K.button("Complete", {
              small: true,
              onClick: async function (e) {
                e.stopPropagation();
                try {
                  await vk.invoke("task_complete", { id: String(id), taskState: "Completed" });
                  K.toast("Task completed", { kind: "ok" });
                  load(vk, true);
                } catch (err) { vk.showError("Complete task failed", err); }
              }
            }));
          }
          const descParts = [];
          if (id && t.name) descParts.push(String(id));
          if (t.session) descParts.push("session " + t.session);
          if (t.started_ms) descParts.push(K.fmtRelative(t.started_ms));
          return K.listRow({
            icon: "check-square",
            label: String(t.name || id || "(task)"),
            desc: descParts.join(" · "),
            value: status,
            action: act
          });
        })
      : [K.emptyState("check-square", "No tasks reported", "Task graph items will appear here.")]));

    root.appendChild(K.sectionBlock("System", [
      K.listRow({ icon: "monitor", label: "Platform", value: sys.platform || "—" }),
      K.listRow({ icon: "home", label: "Home", value: sys.home || "—" }),
      K.listRow({ icon: "database", label: "DB", value: sys.databasePath || "—" })
    ]));
    return root;
  }

  function approvalAction(vk, a) {
    const id = approvalIdOf(a);
    K.openModal({
      title: "Approval",
      sub: id ? String(id) : "No approval id",
      wide: true,
      render: function (body, close) {
        if (a.session) body.appendChild(K.kvRow("Session", a.session, { mono: true }));
        if (a.verb) body.appendChild(K.kvRow("Verb", a.verb));
        if (a.resource) body.appendChild(K.kvRow("Resource", a.resource, { mono: true }));
        if (a.reason) body.appendChild(K.kvRow("Reason", a.reason));
        if (a.amendment) body.appendChild(K.kvRow("Amendment", a.amendment));
        const preview = K.approvalPreviewText(a.preview);
        if (preview) {
          body.appendChild(K.makeNode("h3", "view-section-title", "Preview"));
          body.appendChild(K.codeBlock(preview, { mono: true }));
        }
        if (id) {
          body.appendChild(K.toolbar([
            K.button("Allow", {
              primary: true,
              small: true,
              onClick: async function () {
                try {
                  await vk.invoke("answer_approval", { approval: String(id), allow: true, persist: false });
                  close();
                  K.toast("Approval allowed", { kind: "ok" });
                  load(vk, true);
                } catch (e) { vk.showError("Approval failed", e); }
              }
            }),
            K.button("Deny", {
              danger: true,
              small: true,
              onClick: async function () {
                try {
                  await vk.invoke("answer_approval", { approval: String(id), allow: false, persist: false });
                  close();
                  K.toast("Approval denied", { kind: "ok" });
                  load(vk, true);
                } catch (e) { vk.showError("Approval failed", e); }
              }
            })
          ]));
        }
      }
    });
  }

  window.VK_MODULES["command-center"] = {
    icon: "activity",
    title: "Command center",
    sub: "Runtime status, metrics, usage, approvals, and tasks.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
