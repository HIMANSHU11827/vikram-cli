(function () {
  "use strict";

  if (window.__TAURI__ && window.__TAURI__.core) return;

  var TOKEN_KEY = "vikram.gateway.token";
  var MODE_KEY = "vikram.gateway.mode";
  var MODEL_KEY = "vikram.gateway.model";
  var REASONING_KEY = "vikram.gateway.reasoning";
  var WORKSPACE_KEY = "vikram.gateway.workspace";
  var SESSION_META_KEY = "vikram.gateway.sessionMeta";

  function readToken() {
    try {
      var params = new URLSearchParams(window.location.search || "");
      var fromUrl = params.get("token");
      if (fromUrl && fromUrl.trim()) {
        var clean = fromUrl.trim();
        try {
          window.localStorage.setItem(TOKEN_KEY, clean);
        } catch (e) { /* ignore storage errors */ }
        return clean;
      }
    } catch (e) { /* ignore URL errors */ }
    try {
      var stored = window.localStorage.getItem(TOKEN_KEY);
      return stored && stored.trim() ? stored.trim() : "";
    } catch (e) {
      return "";
    }
  }

  function lsGet(key, fallback) {
    try {
      var v = window.localStorage.getItem(key);
      return v !== null && v !== undefined && v !== "" ? v : fallback;
    } catch (e) {
      return fallback;
    }
  }

  function lsSet(key, value) {
    try {
      if (value === null || value === undefined) {
        window.localStorage.removeItem(key);
      } else {
        window.localStorage.setItem(key, String(value));
      }
    } catch (e) { /* ignore */ }
  }

  function loadSessionMeta() {
    try {
      var raw = window.localStorage.getItem(SESSION_META_KEY);
      var parsed = raw ? JSON.parse(raw) : {};
      return parsed && typeof parsed === "object" ? parsed : {};
    } catch (e) {
      return {};
    }
  }

  function saveSessionMeta(meta) {
    try {
      window.localStorage.setItem(SESSION_META_KEY, JSON.stringify(meta || {}));
    } catch (e) { /* ignore */ }
  }

  var token = readToken();
  var transcriptCache = Object.create(null);

  function authHeaders(extra) {
    var headers = Object.assign({ Accept: "application/json" }, extra || {});
    if (token) headers.Authorization = "Bearer " + token;
    return headers;
  }

  function apiFetch(path, options) {
    var opts = Object.assign({}, options || {});
    opts.headers = authHeaders(opts.headers);
    return fetch(path, opts).then(function (resp) {
      if (!resp.ok) {
        return resp.text().then(function (txt) {
          var msg = "HTTP " + resp.status;
          try {
            var parsed = JSON.parse(txt);
            if (parsed && parsed.error) msg = parsed.error;
          } catch (e) {
            if (txt) msg = txt;
          }
          throw new Error(msg);
        });
      }
      var ct = resp.headers.get("content-type") || "";
      if (ct.indexOf("application/json") !== -1) {
        return resp.json();
      }
      return resp.text().then(function (txt) {
        try {
          return txt ? JSON.parse(txt) : null;
        } catch (e) {
          return txt;
        }
      });
    });
  }

  function apiGetSafe(path, fallback) {
    return apiFetch(path, { method: "GET" }).catch(function () {
      return fallback;
    });
  }

  function apiPost(path, body) {
    return apiFetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body || {})
    });
  }

  function settledValue(res, fallback) {
    return res && res.status === "fulfilled" && res.value !== undefined && res.value !== null
      ? res.value
      : fallback;
  }

  function formatAge(tsMs) {
    if (!tsMs || typeof tsMs !== "number") return "";
    var diffSec = Math.max(0, Math.floor((Date.now() - tsMs) / 1000));
    if (diffSec < 60) return "now";
    var diffMin = Math.floor(diffSec / 60);
    if (diffMin < 60) return diffMin + "m";
    var diffHr = Math.floor(diffMin / 60);
    if (diffHr < 24) return diffHr + "h";
    var diffDay = Math.floor(diffHr / 24);
    return diffDay + "d";
  }

  function groupForTs(tsMs) {
    if (!tsMs || typeof tsMs !== "number") return "today";
    var diffMs = Math.max(0, Date.now() - tsMs);
    var day = 86400000;
    if (diffMs < day) return "today";
    if (diffMs < 7 * day) return "thisWeek";
    if (diffMs < 30 * day) return "thisMonth";
    return "older";
  }

  function mapSessions(payload) {
    var list = Array.isArray(payload)
      ? payload
      : payload && Array.isArray(payload.sessions)
        ? payload.sessions
        : [];
    var meta = loadSessionMeta();
    var out = [];
    for (var i = 0; i < list.length; i += 1) {
      var raw = list[i];
      if (!raw || typeof raw !== "object") continue;
      var id = raw.id || raw.session_id;
      if (!id) continue;
      var sid = String(id);
      var m = meta[sid] || {};
      if (m.deleted || m.archived) continue;
      var updatedMs = typeof raw.updatedMs === "number"
        ? raw.updatedMs
        : (typeof raw.last_ts_ms === "number" ? raw.last_ts_ms : 0);
      var preview = typeof raw.preview === "string" ? raw.preview.trim() : "";
      var title = m.title || raw.title || (preview ? preview.slice(0, 60) : sid);
      var msgCount = typeof raw.messages === "number"
        ? raw.messages
        : (typeof raw.event_count === "number" ? raw.event_count : 0);
      out.push({
        id: sid,
        title: title,
        age: raw.age || formatAge(updatedMs),
        group: raw.group || groupForTs(updatedMs),
        status: raw.status || "idle",
        updatedMs: updatedMs,
        messages: Array.isArray(raw.messages) ? raw.messages : msgCount,
        model: raw.model || null,
        open: !!raw.open
      });
    }
    return out;
  }

  function isActiveActivity(activity) {
    var s = String(activity || "").toLowerCase();
    return (
      s === "thinking" ||
      s === "planning" ||
      s === "searching" ||
      s === "reading" ||
      s === "analyzing" ||
      s === "coding" ||
      s === "working" ||
      s === "executing" ||
      s === "delegating" ||
      s === "deploying" ||
      s === "running" ||
      s === "active"
    );
  }

  function parseEntityRows(payload, key) {
    var items = Array.isArray(payload)
      ? payload
      : payload && Array.isArray(payload[key])
        ? payload[key]
        : payload && Array.isArray(payload.bots)
          ? payload.bots
          : [];
    var out = [];
    for (var i = 0; i < items.length; i += 1) {
      var item = items[i];
      if (!item || typeof item !== "object") continue;
      var id = item.id || item.name || item.session_id;
      if (!id) continue;
      var activity = item.activity || item.status || "standby";
      out.push({
        id: String(id),
        name: String(item.name || id),
        activity: String(activity),
        active: typeof item.active === "boolean" ? item.active : isActiveActivity(activity),
        role: item.role || "",
        description: item.description || "",
        soul: item.soul || "",
        state: item.state || String(activity),
        stateLabel: item.stateLabel || String(activity),
        session: item.session || item.session_id || null,
        task: item.task || ""
      });
    }
    return out;
  }

  function parseHiveRows(payload) {
    var items = Array.isArray(payload)
      ? payload
      : payload && Array.isArray(payload.hives)
        ? payload.hives
        : [];
    var out = [];
    for (var i = 0; i < items.length; i += 1) {
      var item = items[i];
      if (!item || typeof item !== "object") continue;
      var id = item.id || item.name;
      if (!id) continue;
      out.push({
        id: String(id),
        name: String(item.name || id),
        activity: "",
        active: !!item.active
      });
    }
    return out;
  }

  function mapApprovals(payload) {
    var list = Array.isArray(payload)
      ? payload
      : payload && Array.isArray(payload.approvals)
        ? payload.approvals
        : [];
    return list.map(function (raw) {
      if (!raw || typeof raw !== "object") return raw;
      return {
        approval: raw.approval || raw.request_id || raw.id || "",
        session: raw.session || raw.session_id || "",
        verb: raw.verb || raw.tool || "",
        resource: raw.resource || "",
        reason: raw.reason || "",
        amendment: raw.amendment || "",
        preview: raw.preview !== undefined ? raw.preview : null
      };
    }).filter(function (item) { return item && item.approval; });
  }

  function makeSubmissionId() {
    return "web-" + Date.now() + "-" + Math.random().toString(36).slice(2, 7);
  }

  function cacheRow(sessionId, row) {
    if (!sessionId || !row) return;
    if (!transcriptCache[sessionId]) transcriptCache[sessionId] = [];
    transcriptCache[sessionId].push(row);
  }

  function submitOp(sessionId, op) {
    return apiPost("/v2/submit", {
      id: makeSubmissionId(),
      session_id: sessionId || ("web-" + Date.now()),
      epoch: 0,
      op: op
    });
  }

  function resolveOp(sessionId, op) {
    return apiPost("/v2/approvals/resolve", {
      id: makeSubmissionId(),
      session_id: sessionId || "default",
      epoch: 0,
      op: op
    });
  }

  function invoke(cmd, args) {
    var a = args || {};

    switch (cmd) {
      case "bootstrap": {
        return Promise.allSettled([
          apiGetSafe("/v2/status", null),
          apiGetSafe("/v2/sessions", { sessions: [] }),
          apiGetSafe("/v2/bots", { bots: [] }),
          apiGetSafe("/v2/approvals", { approvals: [] }),
          apiGetSafe("/v2/skills", { skills: [] }),
          apiGetSafe("/v2/tools", { tools: [] })
        ]).then(function (results) {
          var status = settledValue(results[0], {}) || {};
          var sessions = mapSessions(settledValue(results[1], { sessions: [] }));
          var storedModel = lsGet(MODEL_KEY, "");
          var model = (storedModel && storedModel !== "default")
            ? storedModel
            : (status.model || storedModel || "default");
          var storedWs = lsGet(WORKSPACE_KEY, "");
          var workspace = (storedWs && storedWs !== "~")
            ? storedWs
            : (status.workspace || storedWs || "~");
          var models = Array.isArray(status.models) && status.models.length
            ? status.models.slice()
            : [model];
          if (models.indexOf(model) === -1) models.unshift(model);
          var storedMode = lsGet(MODE_KEY, "");
          var allowed = ["ask", "accept_edits", "plan", "auto", "auto_safe", "unattended", "bypass", "allow_list"];
          var mode = (storedMode && allowed.indexOf(storedMode) !== -1)
            ? storedMode
            : (status.mode && allowed.indexOf(status.mode) !== -1 ? status.mode : "accept_edits");
          return {
            appVersion: status.version || "v2",
            appUpdate: "",
            backend: status && status.ok ? "Gateway v2" : "Offline",
            workspace: workspace,
            profileInitial: "V",
            model: model,
            reasoning: lsGet(REASONING_KEY, "Off"),
            models: models,
            reasoningOptions: ["Off", "On", "Low", "Med", "High"],
            mode: mode,
            allowedModes: allowed,
            sessions: sessions
          };
        });
      }

      case "v3_snapshot": {
        return Promise.allSettled([
          apiGetSafe("/v2/status", null),
          apiGetSafe("/v2/sessions", null),
          apiGetSafe("/v2/bots", null),
          apiGetSafe("/v2/hives", null),
          apiGetSafe("/v2/agents", null),
          apiGetSafe("/v2/cron", null),
          apiGetSafe("/v2/skills", null),
          apiGetSafe("/v2/tools", null),
          apiGetSafe("/v2/dreamer", null),
          apiGetSafe("/v2/inbox", null),
          apiGetSafe("/v2/guide", null),
          apiGetSafe("/v2/mcp/pool", null)
        ]).then(function (results) {
          var status = settledValue(results[0], null);
          var sessions = settledValue(results[1], null);
          var bots = settledValue(results[2], null);
          var hives = settledValue(results[3], null);
          var agents = settledValue(results[4], null);
          var connected = !!(status || sessions || bots || hives || agents);
          return {
            connected: connected,
            gatewayUrl: window.location.origin,
            cacheWarm: connected,
            agents: parseEntityRows(agents, "agents"),
            bots: parseEntityRows(bots, "bots"),
            hives: parseHiveRows(hives),
            status: status,
            sessions: sessions,
            cron: settledValue(results[5], null),
            skills: settledValue(results[6], null),
            tools: settledValue(results[7], null),
            dreamer: settledValue(results[8], null),
            inbox: settledValue(results[9], null),
            guide: settledValue(results[10], null),
            mcpPool: settledValue(results[11], null)
          };
        });
      }

      case "v3_submit_message":
      case "send_message": {
        var sessionId = String(a.sessionId || a.session_id || "").trim();
        if (!sessionId) sessionId = "web-" + Date.now();
        var text = String(a.text !== undefined ? a.text : (a.prompt || "")).trim();
        if (!text) return Promise.reject(new Error("message is empty"));
        cacheRow(sessionId, { role: "user", text: text });
        return submitOp(sessionId, {
          op: "user_prompt",
          text: text,
          delivery: "steer"
        }).then(function () {
          return {
            sessionId: sessionId,
            title: text.slice(0, 60),
            model: a.model || null
          };
        });
      }

      case "steer_session": {
        var steerSid = String(a.sessionId || a.session_id || "");
        var steerText = String(a.text || "");
        return submitOp(steerSid, { op: "steer", text: steerText }).then(function () {
          return null;
        });
      }

      case "cancel_turn": {
        return submitOp(String(a.sessionId || a.session_id || ""), {
          op: "interrupt"
        }).then(function () {
          return null;
        });
      }

      case "compact_session": {
        return submitOp(String(a.sessionId || a.session_id || ""), {
          op: "compact_now"
        }).then(function () {
          return null;
        });
      }

      case "refresh_sessions": {
        return apiGetSafe("/v2/sessions", { sessions: [] }).then(mapSessions);
      }

      case "open_session": {
        var openId = String(a.sessionId || a.session_id || "").trim();
        if (!openId) return Promise.reject(new Error("session id is empty"));
        return apiFetch("/v2/sessions/" + encodeURIComponent(openId), { method: "GET" })
          .then(function (reply) {
            if (reply && typeof reply === "object") {
              var rows = Array.isArray(reply.rows)
                ? reply.rows
                : (Array.isArray(reply.messages) ? reply.messages : (transcriptCache[openId] || []));
              return {
                sessionId: String(reply.sessionId || reply.session_id || openId),
                title: reply.title || openId,
                model: reply.model || null,
                rows: rows
              };
            }
            throw new Error("empty reply");
          })
          .catch(function () {
            return apiGetSafe("/v2/sessions", { sessions: [] }).then(function (payload) {
              var list = mapSessions(payload);
              var found = null;
              for (var i = 0; i < list.length; i += 1) {
                if (list[i].id === openId) {
                  found = list[i];
                  break;
                }
              }
              return {
                sessionId: openId,
                title: found ? found.title : openId,
                model: found ? found.model : null,
                rows: transcriptCache[openId] ? transcriptCache[openId].slice() : []
              };
            });
          });
      }

      case "list_bots": {
        return apiGetSafe("/v2/bots", { bots: [] }).then(function (payload) {
          return parseEntityRows(payload, "bots");
        });
      }

      case "list_approvals": {
        return apiGetSafe("/v2/approvals", { approvals: [] }).then(mapApprovals);
      }

      case "list_questions": {
        return Promise.resolve([]);
      }

      case "answer_approval": {
        var requestId = String(a.approval || a.requestId || a.request_id || "");
        var allow = !!a.allow;
        var persist = !!a.persist;
        var decision = allow
          ? { decision: persist ? "allow_always" : "allow_once" }
          : { decision: "deny", reason: null };
        return resolveOp(String(a.sessionId || a.session_id || "default"), {
          op: "approve",
          request_id: requestId,
          decision: decision
        }).then(function () {
          return null;
        });
      }

      case "answer_question": {
        return resolveOp(String(a.sessionId || a.session_id || "default"), {
          op: "answer_ask_user",
          request_id: String(a.requestId || a.request_id || ""),
          answer: String(a.answer || "")
        }).then(function () {
          return null;
        });
      }

      case "dismiss_question": {
        return Promise.resolve(null);
      }

      case "set_mode": {
        var nextMode = String(a.mode || "accept_edits");
        lsSet(MODE_KEY, nextMode);
        return apiPost("/v2/config/update", { patch: { permission_mode: nextMode } })
          .then(function () { return nextMode; })
          .catch(function () { return nextMode; });
      }

      case "set_model": {
        var nextModel = String(a.model || "default");
        lsSet(MODEL_KEY, nextModel);
        return Promise.resolve(nextModel);
      }

      case "set_reasoning": {
        var nextReasoning = String(a.reasoning || "Off");
        lsSet(REASONING_KEY, nextReasoning);
        return Promise.resolve(nextReasoning);
      }

      case "set_workspace": {
        var nextPath = String(a.path || "~");
        lsSet(WORKSPACE_KEY, nextPath);
        return Promise.resolve(nextPath);
      }

      case "refresh_models": {
        return apiGetSafe("/v2/models", { models: [] }).then(function (res) {
          var list = res && Array.isArray(res.models) ? res.models : [];
          var current = lsGet(MODEL_KEY, "default");
          if (list.indexOf(current) === -1) list.unshift(current);
          return list;
        });
      }

      case "workspace_files": {
        var sub = a.subdir || a.dir || "";
        var dirParam = sub ? "?dir=" + encodeURIComponent(String(sub)) : "";
        return apiGetSafe("/v2/workspace/files" + dirParam, { files: [] }).then(function (res) {
          var list = res && Array.isArray(res.files) ? res.files : (Array.isArray(res) ? res : []);
          return list.map(function (it) {
            return Object.assign({}, it, {
              relPath: it.relPath || it.path || it.name || "",
              isDir: typeof it.isDir === "boolean" ? it.isDir : !!it.is_dir
            });
          });
        });
      }

      case "workspace_read_file": {
        var filePath = String(a.relPath || a.path || "");
        if (!filePath) return Promise.resolve("");
        return apiFetch("/v2/workspace/file?path=" + encodeURIComponent(filePath), { method: "GET" })
          .then(function (res) {
            return res && typeof res.content === "string" ? res.content : (typeof res === "string" ? res : "");
          })
          .catch(function () { return ""; });
      }

      case "workspace_git_review": {
        return apiGetSafe("/v2/workspace/git", { branch: "", clean: true, files: [], diff: "" });
      }

      case "workspace_run_shell": {
        return apiPost("/v2/workspace/shell", { command: a.command || "" });
      }

      case "v3_status":
      case "runtime_status": {
        return apiGetSafe("/v2/status", { ok: false, backend: "Gateway v2" });
      }

      case "runtime_metrics": {
        return Promise.all([
          apiGetSafe("/v2/status", {}),
          apiGetSafe("/v2/skills", { skills: [] }),
          apiGetSafe("/v2/mcp/pool", { servers: [] }),
          apiGetSafe("/v2/tasks", { tasks: [] })
        ]).then(function (res) {
          var st = res[0] || {};
          var skills = res[1] && Array.isArray(res[1].skills) ? res[1].skills : [];
          var mcp = res[2] && Array.isArray(res[2].servers) ? res[2].servers : [];
          var tasks = res[3] && Array.isArray(res[3].tasks) ? res[3].tasks : [];
          return {
            context_used: st.context_used || 0,
            context_window: st.context_window || 0,
            tokens_per_sec: st.tokens_per_sec || 0,
            turn_elapsed_ms: st.turn_elapsed_ms || 0,
            context_compactions: st.context_compactions || 0,
            mcp_connected: mcp.length,
            mcp_configured: mcp.length,
            plugins_loaded: 0,
            plugins_installed: 0,
            skills_loaded: skills.length,
            skills_discovered: skills.length,
            bots_active: st.bots || 0,
            background_tasks: tasks.length
          };
        });
      }

      case "usage_overview": {
        return apiGetSafe("/v2/status", {}).then(function (st) {
          return {
            totals: {
              costState: "estimated",
              estimatedCostUsd: st.estimated_cost_usd || 0,
              promptTokens: st.prompt_tokens || 0,
              completionTokens: st.completion_tokens || 0,
              totalTokens: st.total_tokens || 0,
              measuredRequests: st.requests || 0,
              cacheReadTokens: st.cache_read_tokens || 0,
              requests: st.requests || 0
            },
            sessions: []
          };
        });
      }

      case "usage_session": {
        return Promise.resolve({
          totals: { totalTokens: 0, promptTokens: 0, completionTokens: 0 },
          rows: []
        });
      }

      case "system_info": {
        return apiGetSafe("/v2/status", {}).then(function (st) {
          return {
            platform: (typeof navigator !== "undefined" && navigator.platform) ? navigator.platform : "web",
            appVersion: st.version || "v2",
            backend: "Gateway v2 (Web)",
            workspace: lsGet(WORKSPACE_KEY, st.workspace || "~"),
            mode: lsGet(MODE_KEY, st.mode || "code"),
            model: lsGet(MODEL_KEY, st.model || "default"),
            daemon: { status: st.ok ? "running" : "offline" },
            databasePath: "gateway-v2",
            configPath: "gateway-v2"
          };
        });
      }

      case "v3_cron":
      case "cron_list":
      case "list_cron_jobs": {
        return apiGetSafe("/v2/cron", { jobs: [] }).then(function (res) {
          return res && Array.isArray(res.jobs) ? res.jobs : (Array.isArray(res) ? res : []);
        });
      }

      case "v3_memory":
      case "memory_list": {
        return apiGetSafe("/v2/memory", { memory: [] }).then(function (res) {
          return res && Array.isArray(res.memory) ? res.memory : (Array.isArray(res) ? res : []);
        });
      }

      case "v3_tasks":
      case "tasks_list": {
        return apiGetSafe("/v2/tasks", { tasks: [] }).then(function (res) {
          return res && Array.isArray(res.tasks) ? res.tasks : (Array.isArray(res) ? res : []);
        });
      }

      case "v3_approvals":
      case "allow_list": {
        return apiGetSafe("/v2/approvals", { rules: [], approvals: [] }).then(function (res) {
          if (Array.isArray(res)) return res;
          if (res && Array.isArray(res.rules)) return res.rules;
          if (res && Array.isArray(res.approvals)) return res.approvals;
          return [];
        });
      }

      case "skill_list": {
        return apiGetSafe("/v2/runtime/skills", { skills: [] }).then(function (res) {
          return res && Array.isArray(res.skills) ? res.skills : (Array.isArray(res) ? res : []);
        });
      }

      case "tools_list": {
        return apiGetSafe("/v2/runtime/tools", { tools: [] }).then(function (res) {
          return res && Array.isArray(res.tools) ? res.tools : (Array.isArray(res) ? res : []);
        });
      }

      case "capabilities": {
        return Promise.all([
          apiGetSafe("/v2/runtime/skills", { skills: [] }),
          apiGetSafe("/v2/runtime/tools", { tools: [] }),
          apiGetSafe("/v2/mcp/pool", { servers: [] }),
          apiGetSafe("/v2/mcp/config", { servers: [] })
        ]).then(function (res) {
          var pool = res[2] && Array.isArray(res[2].servers) ? res[2].servers : [];
          var cfgMcp = res[3] && Array.isArray(res[3].servers) ? res[3].servers : [];
          return {
            skills: res[0] && Array.isArray(res[0].skills) ? res[0].skills : [],
            tools: res[1] && Array.isArray(res[1].tools) ? res[1].tools : [],
            mcp: pool.length ? pool : cfgMcp
          };
        });
      }

      case "mcp_runtime_list": {
        return apiGetSafe("/v2/mcp/pool", { servers: [] }).then(function (res) {
          return res && Array.isArray(res.servers) ? res.servers : (Array.isArray(res) ? res : []);
        });
      }

      case "mcp_config_list": {
        return apiGetSafe("/v2/mcp/config", { servers: [] }).then(function (res) {
          return res && Array.isArray(res.servers) ? res.servers : (Array.isArray(res) ? res : []);
        });
      }

      case "mcp_config_save": {
        return apiPost("/v2/mcp/config/save", a);
      }

      case "mcp_config_set_enabled": {
        return apiPost("/v2/mcp/config/toggle", { name: a.name || "", enabled: !!a.enabled });
      }

      case "mcp_config_remove": {
        return apiPost("/v2/mcp/config/remove", { name: a.name || "" });
      }

      case "inbox_list": {
        return apiGetSafe("/v2/inbox", { untold: [] }).then(function (res) {
          return res && Array.isArray(res.untold) ? res.untold : (Array.isArray(res) ? res : []);
        });
      }

      case "inbox_clear": {
        return apiGetSafe("/v2/inbox", { untold: [] }).then(function (res) {
          var items = res && Array.isArray(res.untold) ? res.untold : [];
          var ids = items.map(function (it) { return it && (it.id || it.item_id); }).filter(Boolean);
          if (!ids.length) return 0;
          return apiPost("/v2/inbox/ack", { ids: ids }).then(function () { return ids.length; });
        });
      }

      case "hive_rosters":
      case "hive_list_local": {
        return apiGetSafe("/v2/hives", { hives: [] }).then(function (res) {
          return res && Array.isArray(res.hives) ? res.hives : (Array.isArray(res) ? res : []);
        });
      }

      case "config_get":
      case "config_effective":
      case "config_reload": {
        return apiGetSafe("/v2/config", {}).then(function (cfg) {
          cfg = cfg && typeof cfg === "object" ? cfg : {};
          if (!cfg.model) cfg.model = lsGet(MODEL_KEY, "default");
          if (!cfg.workspace_root) cfg.workspace_root = lsGet(WORKSPACE_KEY, "~");
          if (!cfg.permission_mode) cfg.permission_mode = lsGet(MODE_KEY, "code");
          if (!cfg.theme) cfg.theme = { preset: "vikram" };
          if (!cfg.layout) cfg.layout = { density: "comfortable", tabs: true, status: true };
          if (!cfg.web) cfg.web = { listen: window.location.hostname, port: window.location.port || 7890 };
          return cfg;
        });
      }

      case "config_update": {
        return apiPost("/v2/config/update", { patch: a.patch || a });
      }

      case "set_provider": {
        return apiPost("/v2/config/provider", a);
      }

      case "env_list": {
        return apiGetSafe("/v2/env", { env: [] }).then(function (res) {
          return res && Array.isArray(res.env) ? res.env : [];
        });
      }

      case "env_set": {
        return apiPost("/v2/env/set", { name: a.name || "", value: a.value || "" });
      }

      case "skill_get": {
        return apiFetch("/v2/skills/detail?name=" + encodeURIComponent(String(a.name || "")), { method: "GET" })
          .catch(function () { return null; });
      }

      case "skill_create": {
        return apiPost("/v2/skills/create", a);
      }

      case "skill_rename": {
        return apiPost("/v2/skills/rename", a);
      }

      case "skill_delete": {
        return apiPost("/v2/skills/delete", { name: a.name || "" });
      }

      case "skill_import": {
        return apiPost("/v2/skills/import", { path: a.path || a.source || "" });
      }

      case "skill_enable": {
        return apiPost("/v2/skills/toggle", { name: a.name || "", enabled: true });
      }

      case "skill_disable": {
        return apiPost("/v2/skills/toggle", { name: a.name || "", enabled: false });
      }

      case "tool_enable": {
        return apiPost("/v2/tools/toggle", { name: a.name || "", enabled: true });
      }

      case "tool_disable": {
        return apiPost("/v2/tools/toggle", { name: a.name || "", enabled: false });
      }

      case "plugins_list": {
        return apiGetSafe("/v2/plugins", { plugins: [] }).then(function (res) {
          return res && Array.isArray(res.plugins) ? res.plugins : [];
        });
      }

      case "plugin_set_enabled": {
        return apiPost("/v2/plugins/toggle", { id: a.id || "", enabled: !!a.enabled });
      }

      case "plugin_install": {
        return apiPost("/v2/plugins/install", { path: a.path || "" }).then(function (res) {
          return res && res.id ? res.id : null;
        });
      }

      case "plugin_uninstall": {
        return apiPost("/v2/plugins/uninstall", { id: a.id || "" });
      }

      case "gateway_platforms": {
        return apiGetSafe("/v2/platforms", { platforms: [] }).then(function (res) {
          return res && Array.isArray(res.platforms) ? res.platforms : [];
        });
      }

      case "gateway_set_enabled": {
        return apiPost("/v2/platforms/toggle", { platform: a.platform || "", enabled: !!a.enabled });
      }

      case "gateway_set_credential": {
        return apiPost("/v2/platforms/credential", a);
      }

      case "cron_get": {
        return apiFetch("/v2/cron/get?needle=" + encodeURIComponent(String(a.needle || a.id || "")), { method: "GET" })
          .catch(function () { return null; });
      }

      case "cron_history": {
        return apiGetSafe("/v2/cron/history?needle=" + encodeURIComponent(String(a.needle || a.id || "")), { history: [] })
          .then(function (res) { return res && Array.isArray(res.history) ? res.history : []; });
      }

      case "cron_update": {
        return apiPost("/v2/cron/update", a);
      }

      case "cron_run_now": {
        return apiPost("/v2/cron/run", { needle: a.needle || a.id || "" });
      }

      case "bot_control":
      case "bot_rename":
      case "bot_set_role":
      case "bot_set_soul": {
        return apiPost("/v2/bots/update", a);
      }

      case "hive_roster_remove_member": {
        return apiPost("/v2/hives/remove_member", a);
      }

      case "list_archived_sessions": {
        return apiGetSafe("/v2/sessions/archived", { sessions: [] }).then(function (res) {
          return res && Array.isArray(res.sessions) ? res.sessions : [];
        });
      }

      case "unarchive_session": {
        var uMeta = loadSessionMeta();
        var uId = String(a.sessionId || a.session_id || "");
        if (uId && uMeta[uId]) {
          delete uMeta[uId].archived;
          saveSessionMeta(uMeta);
        }
        return apiPost("/v2/sessions/meta", { sessionId: uId, archived: false });
      }

      case "artifacts_list": {
        return apiGetSafe("/v2/artifacts", { artifacts: [] }).then(function (res) {
          var list = res && Array.isArray(res.artifacts) ? res.artifacts : (Array.isArray(res) ? res : []);
          return list.map(function (it) {
            return Object.assign({}, it, { sizeBytes: it.sizeBytes !== undefined ? it.sizeBytes : (it.size || 0) });
          });
        });
      }

      case "artifact_read": {
        var artPath = String(a.path || "");
        if (!artPath) return Promise.resolve({ path: "", text: "" });
        return apiFetch("/v2/artifact?path=" + encodeURIComponent(artPath), { method: "GET" })
          .then(function (res) {
            var text = res && typeof res.content === "string" ? res.content : (typeof res === "string" ? res : "");
            return { path: artPath, text: text };
          })
          .catch(function () { return { path: artPath, text: "" }; });
      }

      case "memory_save": {
        return apiPost("/v2/memory/save", {
          key: a.key || "",
          scope: a.scope || "user",
          value: a.value || ""
        });
      }

      case "memory_delete": {
        return apiPost("/v2/memory/delete", { key: a.key || "" });
      }

      case "task_complete": {
        return apiPost("/v2/tasks/complete", { id: a.id || "" });
      }

      case "cron_create": {
        return apiPost("/v2/cron/create", a);
      }

      case "cron_set_enabled": {
        return apiPost("/v2/cron/toggle", { id: a.id || a.needle || "", enabled: !!a.enabled });
      }

      case "cron_delete": {
        return apiPost("/v2/cron/delete", { id: a.id || a.needle || "" });
      }

      case "bot_create": {
        return apiPost("/v2/bots/create", a);
      }

      case "bot_delete": {
        return apiPost("/v2/bots/delete", { botId: a.botId || a.id || "" });
      }

      case "bot_chat":
      case "bot_new_chat": {
        var bid = String(a.botId || a.id || "default");
        return Promise.resolve("bot-" + bid);
      }

      case "hive_roster_create": {
        return apiPost("/v2/hives/create", a);
      }

      case "hive_roster_delete": {
        return apiPost("/v2/hives/delete", { name: a.name || a.id || "" });
      }

      case "allow_rule": {
        return apiPost("/v2/approvals/rule/add", {
          verb: a.verb || a.amendment || "*",
          resource: a.resource || a.sessionId || "*"
        });
      }

      case "unallow_rule": {
        var targetId = a.id ? String(a.id) : "";
        if (targetId) {
          return apiPost("/v2/approvals/rule/remove", { id: targetId });
        }
        var ruleIdx = typeof a.index === "number" ? a.index : -1;
        if (ruleIdx < 0) return Promise.resolve(null);
        return apiGetSafe("/v2/approvals", { rules: [] }).then(function (res) {
          var rules = res && Array.isArray(res.rules) ? res.rules : [];
          var found = rules[ruleIdx];
          var rid = found && found.id ? String(found.id) : "";
          if (!rid) return null;
          return apiPost("/v2/approvals/rule/remove", { id: rid });
        });
      }

      case "triggers_list": {
        return apiGetSafe("/v2/triggers", { triggers: [] }).then(function (res) {
          return res && Array.isArray(res.triggers) ? res.triggers : [];
        });
      }

      case "trigger_fire": {
        return apiPost("/v2/triggers/fire", a);
      }

      case "hive_run": {
        return apiPost("/v2/hives/run", a);
      }

      case "hive_run_get": {
        return apiFetch("/v2/hives/run/get?run=" + encodeURIComponent(String(a.run || "")), { method: "GET" })
          .catch(function () { return null; });
      }

      case "list_imports": {
        return apiGetSafe("/v2/imports", { imports: [] }).then(function (res) {
          return res && Array.isArray(res.imports) ? res.imports : [];
        });
      }

      case "rename_session": {
        var rMeta = loadSessionMeta();
        var rId = String(a.sessionId || a.session_id || "");
        if (rId) {
          rMeta[rId] = Object.assign({}, rMeta[rId], { title: String(a.title || "") });
          saveSessionMeta(rMeta);
          return apiPost("/v2/sessions/meta", { sessionId: rId, title: String(a.title || "") }).catch(function () { return null; });
        }
        return Promise.resolve(null);
      }

      case "archive_session": {
        var aMeta = loadSessionMeta();
        var aId = String(a.sessionId || a.session_id || "");
        if (aId) {
          aMeta[aId] = Object.assign({}, aMeta[aId], { archived: true });
          saveSessionMeta(aMeta);
          return apiPost("/v2/sessions/meta", { sessionId: aId, archived: true }).catch(function () { return null; });
        }
        return Promise.resolve(null);
      }

      case "delete_session": {
        var dMeta = loadSessionMeta();
        var dId = String(a.sessionId || a.session_id || "");
        if (dId) {
          dMeta[dId] = Object.assign({}, dMeta[dId], { deleted: true });
          saveSessionMeta(dMeta);
          return apiFetch("/v2/sessions/" + encodeURIComponent(dId), { method: "DELETE" }).catch(function () { return null; });
        }
        return Promise.resolve(null);
      }

      case "export_session": {
        var eId = String(a.sessionId || a.session_id || "");
        if (!eId) return Promise.resolve("");
        return apiFetch("/v2/sessions/" + encodeURIComponent(eId), { method: "GET" })
          .then(function (reply) {
            var rows = reply && Array.isArray(reply.rows) ? reply.rows : (transcriptCache[eId] || []);
            return rows.map(function (r) {
              return "**" + (r.role || r.kind || "message") + "**: " + (r.text || "");
            }).join("\n\n");
          })
          .catch(function () {
            var rows = transcriptCache[eId] || [];
            return rows.map(function (r) {
              return "**" + (r.role || r.kind || "message") + "**: " + (r.text || "");
            }).join("\n\n");
          });
      }

      case "set_verify_command": {
        return apiPost("/v2/verify_command", { command: a.command || "" });
      }

      case "record_feedback": {
        return apiPost("/v2/feedback", { feedback: a.feedback || a.text || "" });
      }

      default: {
        return Promise.resolve(null);
      }
    }
  }

  var listeners = Object.create(null);
  var eventSource = null;

  function emit(eventName, payload) {
    var list = listeners[eventName];
    if (!list || !list.length) return;
    var evt = { event: eventName, payload: payload };
    for (var i = 0; i < list.length; i += 1) {
      try {
        list[i](evt);
      } catch (e) { /* isolate listener errors */ }
    }
  }

  function dispatchGatewayEvent(raw) {
    if (!raw || typeof raw !== "object") return;
    if (raw.type || raw.kind) {
      emit("vikram-event", raw);
      return;
    }
    var msg = raw.msg;
    if (!msg || typeof msg !== "object") return;
    var session = raw.session_id ? String(raw.session_id) : "";
    var kind = String(msg.kind || "");

    switch (kind) {
      case "turn_started":
        emit("vikram-event", { type: "stream_started", session: session });
        break;
      case "thinking_delta":
        emit("vikram-event", { type: "stream_thinking_delta", session: session, text: msg.text || "" });
        break;
      case "text_delta":
        emit("vikram-event", { type: "stream_delta", session: session, text: msg.text || "" });
        break;
      case "tool_call_started":
        emit("vikram-event", {
          type: "tool_started",
          session: session,
          name: msg.tool || "tool",
          call_id: msg.call_id || ""
        });
        break;
      case "tool_call_completed":
        emit("vikram-event", {
          type: "tool_finished",
          session: session,
          name: msg.tool || "tool",
          ok: msg.ok !== false,
          call_id: msg.call_id || ""
        });
        break;
      case "tool_call_aborted":
        emit("vikram-event", {
          type: "tool_finished",
          session: session,
          name: msg.tool || "tool",
          ok: false,
          call_id: msg.call_id || ""
        });
        break;
      case "approval_requested":
        emit("vikram-event", {
          type: "approval_requested",
          session: session,
          approval: msg.request_id || "",
          verb: msg.tool || "",
          resource: "",
          reason: "",
          preview: msg.preview || ""
        });
        break;
      case "ask_user_requested":
        emit("vikram-event", {
          type: "user_question",
          session: session,
          requestId: msg.request_id || "",
          question: msg.question || "",
          choices: Array.isArray(msg.choices) ? msg.choices : []
        });
        break;
      case "turn_finished":
        emit("vikram-event", {
          type: "turn_finished",
          session: session,
          outcome: msg.outcome || null,
          usage: msg.usage || null
        });
        break;
      case "error":
        emit("vikram-event", {
          type: "error",
          session: session,
          message: msg.message || "unknown error"
        });
        break;
      case "entity_activity":
        emit("v3-activity", {
          entityType: msg.entity_type || "agent",
          entityId: msg.entity_id || "",
          name: msg.name || msg.entity_id || "",
          activity: msg.activity || "standby",
          active: !!msg.active,
          cacheWarm: typeof msg.cache_warm === "boolean" ? msg.cache_warm : undefined
        });
        break;
      default:
        break;
    }
  }

  function ensureEventSource() {
    if (eventSource || typeof window.EventSource !== "function") return;
    var url = "/v2/events" + (token ? "?token=" + encodeURIComponent(token) : "");
    eventSource = new window.EventSource(url);
    eventSource.onmessage = function (ev) {
      if (!ev || !ev.data) return;
      try {
        dispatchGatewayEvent(JSON.parse(ev.data));
      } catch (e) { /* ignore malformed SSE frame */ }
    };
    eventSource.onerror = function () {
      /* EventSource reconnects automatically */
    };
  }

  function listen(eventName, callback) {
    if (typeof callback !== "function") {
      return Promise.resolve(function () {});
    }
    if (!listeners[eventName]) listeners[eventName] = [];
    listeners[eventName].push(callback);
    ensureEventSource();

    var active = true;
    return Promise.resolve(function unlisten() {
      if (!active) return;
      active = false;
      var list = listeners[eventName];
      if (!list) return;
      var idx = list.indexOf(callback);
      if (idx !== -1) list.splice(idx, 1);
    });
  }

  window.__TAURI__ = {
    core: { invoke: invoke },
    event: { listen: listen }
  };
})();
