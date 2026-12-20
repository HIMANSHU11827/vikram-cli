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
        active: typeof item.active === "boolean" ? item.active : isActiveActivity(activity)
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
          var model = lsGet(MODEL_KEY, status.model || "default");
          var models = Array.isArray(status.models) && status.models.length
            ? status.models.slice()
            : [model];
          if (models.indexOf(model) === -1) models.unshift(model);
          return {
            appVersion: status.version || "v2",
            appUpdate: "",
            backend: status && status.ok ? "Gateway v2" : "Offline",
            workspace: lsGet(WORKSPACE_KEY, status.workspace || "~"),
            profileInitial: "V",
            model: model,
            reasoning: lsGet(REASONING_KEY, "Off"),
            models: models,
            reasoningOptions: ["Off", "On", "Low", "Med", "High"],
            mode: lsGet(MODE_KEY, status.mode || "code"),
            allowedModes: ["ask", "code", "architect", "plan"],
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
        var nextMode = String(a.mode || "code");
        lsSet(MODE_KEY, nextMode);
        return Promise.resolve(nextMode);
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
        var current = lsGet(MODEL_KEY, "default");
        return Promise.resolve([current]);
      }

      case "workspace_files": {
        return Promise.resolve([]);
      }

      case "workspace_read_file": {
        return Promise.resolve("");
      }

      case "workspace_git_review": {
        return Promise.resolve({ branch: "", clean: true, files: [], diff: "" });
      }

      case "workspace_run_shell": {
        return Promise.resolve({ ok: false, code: 1, stdout: "", stderr: "Shell execution requires desktop host" });
      }

      case "rename_session": {
        var rMeta = loadSessionMeta();
        var rId = String(a.sessionId || a.session_id || "");
        if (rId) {
          rMeta[rId] = Object.assign({}, rMeta[rId], { title: String(a.title || "") });
          saveSessionMeta(rMeta);
        }
        return Promise.resolve(null);
      }

      case "archive_session": {
        var aMeta = loadSessionMeta();
        var aId = String(a.sessionId || a.session_id || "");
        if (aId) {
          aMeta[aId] = Object.assign({}, aMeta[aId], { archived: true });
          saveSessionMeta(aMeta);
        }
        return Promise.resolve(null);
      }

      case "delete_session": {
        var dMeta = loadSessionMeta();
        var dId = String(a.sessionId || a.session_id || "");
        if (dId) {
          dMeta[dId] = Object.assign({}, dMeta[dId], { deleted: true });
          saveSessionMeta(dMeta);
        }
        return Promise.resolve(null);
      }

      case "export_session": {
        var eId = String(a.sessionId || a.session_id || "");
        var rows = transcriptCache[eId] || [];
        var md = rows.map(function (r) {
          return "**" + (r.role || "message") + "**: " + (r.text || "");
        }).join("\n\n");
        return Promise.resolve(md);
      }

      case "bot_chat":
      case "set_verify_command":
      case "record_feedback": {
        return Promise.resolve(null);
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
