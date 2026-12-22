(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { data: null, loading: false, error: "", runs: {} };

  function ensureStyles() {
    if (document.getElementById("vk-agents-style")) return;
    const style = document.createElement("style");
    style.id = "vk-agents-style";
    style.textContent =
      ".vk-roster-chips{display:flex;flex-wrap:wrap;gap:6px;margin:8px 0 12px}" +
      ".vk-roster-chip{display:inline-flex;align-items:center;gap:6px;padding:4px 8px 4px 10px;border-radius:999px;border:1px solid var(--line,rgba(255,255,255,.12));background:var(--surface-2,rgba(255,255,255,.05));font-size:12px}" +
      ".vk-roster-chip-rm{display:inline-flex;align-items:center;justify-content:center;width:16px;height:16px;border:0;border-radius:50%;background:transparent;color:inherit;opacity:.7;cursor:pointer;padding:0;font-size:13px;line-height:1}" +
      ".vk-roster-chip-rm:hover{opacity:1;background:rgba(255,90,90,.2);color:#ff8a8a}" +
      ".vk-row-actions{display:inline-flex;align-items:center;gap:6px;margin-left:8px;flex-shrink:0}" +
      ".vk-hive-run-panel{margin-top:12px;padding-top:12px;border-top:1px solid var(--line,rgba(255,255,255,.1))}" +
      ".vk-hive-msg{padding:8px 10px;border-radius:8px;border:1px solid var(--line,rgba(255,255,255,.08));background:var(--surface-2,rgba(255,255,255,.03));margin-top:6px;font-size:12px}" +
      ".vk-hive-msg-head{font-weight:600;margin-bottom:4px;opacity:.85}" +
      ".vk-hive-msg-body{white-space:pre-wrap;word-break:break-word}";
    document.head.appendChild(style);
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (S.data && !force) { vk.refreshView(); return; }
    S.loading = true;
    S.error = "";
    vk.refreshView();
    try {
      const [bots, rosters, local, approvals, tasks, memory] = await Promise.all([
        vk.invoke("list_bots").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("hive_rosters").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("hive_list_local").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("list_approvals").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("tasks_list").catch(function (e) { return { error: vk.errorText(e) }; }),
        vk.invoke("memory_list").catch(function (e) { return { error: vk.errorText(e) }; })
      ]);
      S.data = { bots: bots, rosters: rosters, local: local, approvals: approvals, tasks: tasks, memory: memory };
    } catch (e) {
      S.error = vk.errorText(e);
      S.data = S.data || {};
    }
    S.loading = false;
    if (vk.state.view === "agents") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("New roster", { small: true, primary: true, icon: "plus", onClick: function () { createRoster(vk); } })
    ];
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

  function build(vk) {
    ensureStyles();
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) { root.appendChild(K.loadingState("Loading agents…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Agents load issue", S.error));
    const d = S.data || {};

    const bots = Array.isArray(d.bots) ? d.bots : [];
    root.appendChild(K.sectionBlock("Bots / workers (" + bots.length + ")", bots.length
      ? bots.map(function (b) {
          return K.listRow({
            icon: "bot",
            label: b.name || b.id,
            desc: (b.role || "") + (b.task ? " · " + b.task : ""),
            value: b.stateLabel || b.state || "",
            onClick: function () { vk.setView("profiles"); }
          });
        })
      : [K.emptyState("bot", "No bots", "Create bots in Profiles / Bots.")]));

    const rosters = Array.isArray(d.rosters) ? d.rosters : [];
    root.appendChild(K.sectionBlock("Rosters (" + rosters.length + ")", rosters.length
      ? rosters.map(function (r) {
          return K.listRow({
            icon: "users",
            label: r.name || r.id,
            desc: String((r.members || []).length) + " members",
            value: r.working ? "working" : (r.paused ? "paused" : "idle"),
            onClick: function () { openRoster(vk, r); }
          });
        })
      : [K.emptyState("users", "No rosters", "Create a roster to group bots.")]));

    const local = Array.isArray(d.local) ? d.local : [];
    root.appendChild(K.sectionBlock("Local hives (" + local.length + ")", local.length
      ? local.map(function (h) {
          return K.listRow({
            icon: "hexagon",
            label: h.name || h.id,
            desc: h.objective || "",
            value: h.state || "",
            onClick: function () { openHive(vk, h); }
          });
        })
      : [K.emptyState("hexagon", "No local hives", "Local hive sessions will appear here.")]));

    const approvals = Array.isArray(d.approvals) ? d.approvals : [];
    root.appendChild(K.sectionBlock("Approvals (" + approvals.length + ")", approvals.length
      ? approvals.slice(0, 20).map(function (a) {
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
            action: act
          });
        })
      : [K.emptyState("shield", "No approvals", "No pending approvals.")]));

    const tasks = Array.isArray(d.tasks) ? d.tasks : (d.tasks && Array.isArray(d.tasks.tasks) ? d.tasks.tasks : []);
    root.appendChild(K.sectionBlock("Tasks (" + tasks.length + ")", tasks.length
      ? tasks.slice(0, 20).map(function (t) {
          const tid = taskIdOf(t);
          const st = String(t.state || t.status || "");
          const isDone = st.toLowerCase() === "completed";
          const act = K.makeNode("div", "vk-row-actions");
          if (tid && !isDone) {
            act.appendChild(K.button("Complete", {
              small: true,
              onClick: async function (e) {
                e.stopPropagation();
                try {
                  await vk.invoke("task_complete", { id: String(tid), taskState: "Completed" });
                  K.toast("Task completed", { kind: "ok" });
                  load(vk, true);
                } catch (err) { vk.showError("Complete task failed", err); }
              }
            }));
          }
          const descParts = [];
          if (tid && t.name) descParts.push(String(tid));
          if (t.session) descParts.push("session " + t.session);
          if (t.started_ms) descParts.push(K.fmtRelative(t.started_ms));
          return K.listRow({
            icon: "check-square",
            label: String(t.name || tid || "task"),
            desc: descParts.join(" · "),
            value: st,
            action: act
          });
        })
      : [K.emptyState("check-square", "No tasks", "No task records reported.")]));

    const mem = Array.isArray(d.memory) ? d.memory : [];
    root.appendChild(K.sectionBlock("Memory (" + mem.length + ")", mem.length
      ? mem.slice(0, 20).map(function (m) {
          return K.listRow({
            icon: "database",
            label: m.key || "(key)",
            desc: m.scope || "",
            value: K.shortText(m.value || "", 60)
          });
        })
      : [K.emptyState("database", "No memory records", "Memory records appear here.")]));

    return root;
  }

  function createRoster(vk) {
    K.openModal({
      title: "Create roster",
      sub: "Group bots into a roster.",
      render: function (body, close) {
        const name = K.field({ label: "Name" });
        body.appendChild(name.wrap);
        body.appendChild(K.button("Create", {
          primary: true,
          onClick: async function () {
            try {
              await vk.invoke("hive_roster_create", { name: name.value.trim() });
              close();
              K.toast("Roster created", { kind: "ok" });
              load(vk, true);
            } catch (e) { vk.showError("Create failed", e); }
          }
        }));
      }
    });
  }

  function openRoster(vk, r) {
    ensureStyles();
    K.openModal({
      title: r.name || r.id,
      sub: String((r.members || []).length) + " members",
      render: function (body, close) {
        body.appendChild(K.kvRow("ID", r.id || "—", { mono: true }));
        body.appendChild(K.kvRow("Working", String(!!r.working)));
        body.appendChild(K.kvRow("Paused", String(!!r.paused)));

        body.appendChild(K.makeNode("h3", "view-section-title", "Members"));
        const chipsWrap = K.makeNode("div", "vk-roster-chips");
        let members = Array.isArray(r.members) ? r.members.slice() : [];

        function renderChips() {
          K.clear(chipsWrap);
          if (!members.length) {
            chipsWrap.appendChild(K.makeNode("span", "view-section-empty", "No members in this roster."));
            return;
          }
          members.forEach(function (memberId) {
            const chip = K.makeNode("span", "vk-roster-chip");
            chip.appendChild(K.makeNode("span", "mono", String(memberId)));
            const rm = K.makeNode("button", "vk-roster-chip-rm", "×");
            rm.type = "button";
            rm.title = "Remove " + memberId + " from roster";
            rm.addEventListener("click", async function () {
              rm.disabled = true;
              try {
                await vk.invoke("hive_roster_remove_member", {
                  roster: String(r.name || r.id),
                  botId: String(memberId)
                });
                members = members.filter(function (m) { return m !== memberId; });
                r.members = members;
                renderChips();
                K.toast("Removed " + memberId, { kind: "ok" });
                load(vk, true);
              } catch (e) {
                rm.disabled = false;
                vk.showError("Remove member failed", e);
              }
            });
            chip.appendChild(rm);
            chipsWrap.appendChild(chip);
          });
        }

        renderChips();
        body.appendChild(chipsWrap);

        body.appendChild(K.toolbar([
          K.button("Delete roster", {
            danger: true,
            small: true,
            onClick: async function () {
              const ok = await K.confirmDialog({
                title: "Delete roster?",
                text: "Delete " + (r.name || r.id) + "?",
                danger: true,
                confirmLabel: "Delete"
              });
              if (!ok) return;
              try {
                await vk.invoke("hive_roster_delete", { name: r.name || r.id });
                close();
                K.toast("Roster deleted", { kind: "ok" });
                load(vk, true);
              } catch (e) { vk.showError("Delete failed", e); }
            }
          })
        ]));
      }
    });
  }

  function openHive(vk, h) {
    ensureStyles();
    let pollTimer = null;
    function stopPoll() {
      if (pollTimer) {
        clearInterval(pollTimer);
        pollTimer = null;
      }
    }

    K.openModal({
      title: h.name || h.id,
      sub: h.objective || "",
      wide: true,
      render: function (body) {
        body.appendChild(K.kvRow("State", h.state || "—"));
        body.appendChild(K.kvRow("Session", h.sessionId || "—", { mono: true }));
        body.appendChild(K.kvRow("Policy", h.policy || "—"));

        const prompt = K.field({
          label: "Run message",
          kind: "textarea",
          rows: 4,
          placeholder: "Message to run in this hive..."
        });
        body.appendChild(prompt.wrap);

        const runField = K.field({
          label: "Run ID",
          value: S.runs[h.id] || "",
          mono: true,
          placeholder: "Run ID to inspect or poll"
        });
        body.appendChild(runField.wrap);

        const resultPanel = K.makeNode("div", "vk-hive-run-panel");

        function renderRunStatus(outcome) {
          K.clear(resultPanel);
          if (!outcome) return;
          const status = String(outcome.status || "unknown");
          const head = K.makeNode("div", "vk-row-actions");
          head.appendChild(K.makeNode("strong", null, "Latest run"));
          head.appendChild(K.pill(status, status === "finished" ? "on" : (status === "failed" ? "danger" : "")));
          resultPanel.appendChild(head);
          if (outcome.run) resultPanel.appendChild(K.kvRow("Run", outcome.run, { mono: true }));
          if (outcome.error) resultPanel.appendChild(K.banner("warn", "Run error", outcome.error));
          const msgs = Array.isArray(outcome.messages) ? outcome.messages : [];
          if (msgs.length) {
            resultPanel.appendChild(K.makeNode("h4", "view-section-title", "Messages (" + msgs.length + ")"));
            msgs.forEach(function (m) {
              const box = K.makeNode("div", "vk-hive-msg");
              const who = m.sender || m.bot || m.role || "hive";
              box.appendChild(K.makeNode("div", "vk-hive-msg-head", String(who)));
              box.appendChild(K.makeNode("div", "vk-hive-msg-body", String(m.content || m.text || m.message || JSON.stringify(m))));
              resultPanel.appendChild(box);
            });
          } else if (status === "running") {
            resultPanel.appendChild(K.loadingState("Hive run in progress…"));
          } else {
            resultPanel.appendChild(K.makeNode("p", "view-section-empty", "No transcript messages reported."));
          }
        }

        async function pollOnce(runId) {
          const id = String(runId || runField.value || "").trim();
          if (!id) return;
          if (!document.body.contains(body)) { stopPoll(); return; }
          try {
            const outcome = await vk.invoke("hive_run_get", { run: id });
            renderRunStatus(outcome);
            if (!outcome || outcome.status !== "running") stopPoll();
          } catch (e) {
            stopPoll();
            K.clear(resultPanel);
            resultPanel.appendChild(K.errorState(vk.errorText(e)));
          }
        }

        function startPoll(runId) {
          stopPoll();
          pollOnce(runId);
          pollTimer = setInterval(function () { pollOnce(runId); }, 1500);
        }

        body.appendChild(K.toolbar([
          K.button("Run", {
            primary: true,
            small: true,
            onClick: async function () {
              try {
                const res = await vk.invoke("hive_run", {
                  hiveId: h.id,
                  message: prompt.value,
                  parallel: false
                });
                const runId = res && (res.run || res.id || res.runId);
                if (runId) {
                  S.runs[h.id] = String(runId);
                  runField.value = String(runId);
                  K.toast("Hive run started", { kind: "ok" });
                  startPoll(runId);
                } else {
                  K.toast("Hive run started", { kind: "ok" });
                  renderRunStatus(res);
                }
              } catch (e) { vk.showError("Run failed", e); }
            }
          }),
          K.button("Inspect / Poll", {
            small: true,
            icon: "refresh-cw",
            onClick: function () {
              const id = runField.value.trim();
              if (!id) { K.toast("Enter a Run ID first", { kind: "warn" }); return; }
              S.runs[h.id] = id;
              startPoll(id);
            }
          })
        ]));

        body.appendChild(resultPanel);
        if (S.runs[h.id]) startPoll(S.runs[h.id]);
      }
    });
  }

  window.VK_MODULES.agents = {
    icon: "users",
    title: "Agents",
    sub: "Bots, rosters, hives, tasks, approvals, and memory.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
