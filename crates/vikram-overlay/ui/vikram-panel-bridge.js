(() => {
  "use strict";

  const boot = window.__VIKRAM_BOOT__ && typeof window.__VIKRAM_BOOT__ === "object" ? window.__VIKRAM_BOOT__ : {};
  const gatewayBase = String(boot.gateway_v2 || boot.gateway || "http://127.0.0.1:4096")
    .trim()
    .replace(/\/v2\/events\/?$/i, "")
    .replace(/\/+$/, "");
  const token = boot.token || "";
  const sessionId = boot.session_id || "companion";
  const trace = !!boot.trace;

  const LOOKS = [
    ["classic", "Roamie"],
    ["jarvis", "JARVIS"],
    ["glayos", "GlayOS"],
    ["ultren", "Ultren"],
    ["anime", "Anime Girl"],
    ["sarah", "Sarah"],
    ["adrian", "Adrian"],
    ["rita", "Rita X"],
  ];
  const LOOK_IDS = LOOKS.map((x) => x[0]);
  const SIZES = [["default", "Default"], ["small", "Small"], ["cursor", "Cursor"]];
  const SIZE_IDS = SIZES.map((x) => x[0]);
  const MODES = ["docked", "cursor", "notch", "both"];
  const ACTION_POSTURES = ["accept edit", "auto", "unattended", "bypass", "allow list"];
  const AUTO_POSTURES = ["auto", "unattended", "bypass"];
  const EFFORT_SLOTS = ["default", "computer", "code", "agents", "draw", "web", "backup1", "backup2"];

  const TALK_PAIRS = [
    ["control+option", "Control+Option"],
    ["option+command", "Option+Command"],
    ["control+command", "Control+Command"],
    ["control+shift", "Control+Shift"],
    ["option+shift", "Option+Shift"],
  ];
  const WRITE_PAIRS = [
    ["option+command", "Option+Command"],
    ["control+command", "Control+Command"],
    ["control+shift", "Control+Shift"],
    ["option+shift", "Option+Shift"],
  ];
  const GEMINI_VOICES = [["Zephyr", "Bright"], ["Puck", "Upbeat"], ["Charon", "Informative"], ["Kore", "Firm"]]
    .map(([id, style]) => ({ id, style }));
  const GEMINI_MODELS = [
    { id: "gemini-3.8-flash-lite-tts", name: "Flash Lite", per10s: 0.0015 },
    { id: "gemini-3.8-flash-tts", name: "Flash", per10s: 0.00225 },
  ];
  const FISH_MODELS = [
    { id: "drama-3", name: "Drama 3", perM: 50, promo: { perM: 10, until: "2026-12-01T08:00:00Z" } },
    { id: "s2.1-pro", name: "S2.1 Pro", perM: 15 },
  ];
  const HYBRID_JOBS = [
    { kind: "code", label: "Coding and commands", value: "" },
    { kind: "computer", label: "Computer use", value: "" },
    { kind: "web", label: "Web research", value: "" },
    { kind: "draw", label: "Drawing", value: "" },
    { kind: "agents", label: "Background agents", value: "" },
  ];
  const CREW = [
    { id: "scout", label: "Scout", hint: "Web research.", value: "", via: "", uses: "" },
    { id: "builder", label: "Builder", hint: "Code, pages and scripts.", value: "", via: "", uses: "" },
    { id: "writer", label: "Writer", hint: "Documents, slides and copy.", value: "", via: "", uses: "" },
  ];
  const PROVIDER_LABELS = {
    anthropic: "Anthropic",
    openai: "OpenAI",
    gemini: "Gemini",
    google: "Google",
    moonshot: "Kimi (Moonshot)",
    kimi: "Kimi (Moonshot)",
    xai: "xAI",
    deepseek: "DeepSeek",
    openrouter: "OpenRouter",
    ollama: "Local models",
    lmstudio: "Local models",
    local: "Local models",
    vikram: "Vikram",
    default: "Vikram",
  };

  const isObj = (v) => !!v && typeof v === "object" && !Array.isArray(v);
  const str = (v, fallback = "") => (typeof v === "string" && v.trim() ? v.trim() : fallback);
  const clamp = (v, a, b) => (v < a ? a : v > b ? b : v);

  function log(...args) {
    if (!trace) return;
    try {
      const text = args.map((a) => {
        if (a instanceof Error) return a.stack || a.message;
        if (typeof a === "object") { try { return JSON.stringify(a); } catch (_) { return String(a); } }
        return String(a);
      }).join(" ");
      console.log("[vikram-panel-bridge]", text);
    } catch (_) {}
  }

  function authHeaders(extra = {}) {
    const h = { ...extra };
    if (token) h.Authorization = `Bearer ${token}`;
    return h;
  }

  async function gatewayFetch(path, opts = {}) {
    const headers = authHeaders(opts.headers || {});
    if (opts.body && !headers["Content-Type"]) headers["Content-Type"] = "application/json";
    return fetch(gatewayBase + path, { ...opts, headers });
  }

  async function getJson(path, fallback = null) {
    try {
      const resp = await gatewayFetch(path);
      if (!resp.ok) return fallback;
      return await resp.json();
    } catch (e) {
      log("GET failed", path, e);
      return fallback;
    }
  }

  async function postJson(path, body) {
    try {
      const resp = await gatewayFetch(path, { method: "POST", body: JSON.stringify(body == null ? {} : body) });
      const data = await resp.json().catch(() => null);
      if (!resp.ok) log("POST failed", path, resp.status, data);
      return { ok: resp.ok, status: resp.status, data };
    } catch (e) {
      log("POST error", path, e);
      return { ok: false, error: String(e) };
    }
  }

  function errorText(res, fallback) {
    if (res && isObj(res.data) && typeof res.data.error === "string" && res.data.error) return res.data.error;
    if (res && typeof res.error === "string" && res.error) return res.error;
    return fallback;
  }

  function postBridge(msg) {
    if (typeof window.__vikramPanelPost === "function") {
      try { window.__vikramPanelPost(msg); return; } catch (_) {}
    }
    try {
      const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.vikram;
      if (handler && typeof handler.postMessage === "function") handler.postMessage(JSON.stringify(msg));
    } catch (_) {}
  }

  function nextId(prefix) {
    submitSeq += 1;
    return `${prefix || "panel"}-${Date.now().toString(36)}-${submitSeq.toString(36)}`;
  }

  // ---------------------------------------------------------------- pure helpers

  function lookName(id) {
    const found = LOOKS.find(([key]) => key === id);
    return found ? found[1] : "Roamie";
  }

  function notchFromMode(mode) {
    return mode === "notch" || mode === "both" ? "drop" : "off";
  }

  function postureInfo(posture) {
    const p = String(posture || "").trim().toLowerCase();
    return { actions: ACTION_POSTURES.includes(p), skipAllow: AUTO_POSTURES.includes(p) };
  }

  function providerLabel(id) {
    const key = String(id || "").trim().toLowerCase();
    if (PROVIDER_LABELS[key]) return PROVIDER_LABELS[key];
    if (!key) return "Vikram";
    return key.split(/[-_\s]+/).filter(Boolean).map((part) => part[0].toUpperCase() + part.slice(1)).join(" ");
  }

  function prettyModelName(id) {
    const raw = String(id || "").trim();
    if (!raw) return "";
    const shortRaw = raw.includes("/") ? raw.slice(raw.lastIndexOf("/") + 1) : raw;
    const cleaned = shortRaw.replace(/[:_]+/g, " ").replace(/-+/g, " ").replace(/\s+/g, " ").trim();
    if (!cleaned) return raw;
    return cleaned.split(" ").map((part) => {
      const low = part.toLowerCase();
      if (["gpt", "glm", "llm", "tts", "api", "ai", "vl", "gpu", "mcp"].includes(low)) return part.toUpperCase();
      return part ? part[0].toUpperCase() + part.slice(1) : part;
    }).join(" ");
  }

  function listOf(data, keys) {
    if (Array.isArray(data)) return data;
    if (!isObj(data)) return [];
    for (const key of keys) {
      if (Array.isArray(data[key])) return data[key];
    }
    return [];
  }

  function formatWhen(value) {
    if (value == null || value === "") return "";
    if (typeof value === "number" && Number.isFinite(value)) {
      const d = new Date(value);
      if (Number.isNaN(d.getTime())) return "";
      try {
        return d.toLocaleString(undefined, { weekday: "short", day: "numeric", month: "short", hour: "numeric", minute: "2-digit" });
      } catch (_) {
        return d.toLocaleString();
      }
    }
    if (typeof value === "string") return value;
    return "";
  }

  function mapFacts(memoryData) {
    const out = [];
    const rows = listOf(memoryData, ["memory", "facts", "items", "results"]);
    rows.forEach((p, i) => {
      if (!isObj(p) || p.deleted === true) return;
      const id = str(p.id) || str(p.key) || `fact-${i}`;
      let text = p.value ?? p.text ?? p.content ?? p.fact ?? p.summary ?? p.memory ?? "";
      if (isObj(text) || Array.isArray(text)) {
        try { text = JSON.stringify(text); } catch (_) { text = String(text); }
      }
      const line = String(text == null ? "" : text).trim();
      if (!line) return;
      out.push({ id, text: line });
    });
    return out;
  }

  function mapCommitments(tasksData, now = Date.now()) {
    const out = [];
    listOf(tasksData, ["tasks", "commitments", "items"]).forEach((p, i) => {
      if (!isObj(p) || p.deleted === true) return;
      if (p.completed === true || p.done === true || p.status === "completed" || p.status === "done") return;
      const id = str(p.id) || str(p.task_id) || `task-${i}`;
      let text = p.text ?? p.title ?? p.name ?? p.prompt ?? p.description ?? p.summary ?? "";
      if (isObj(text) || Array.isArray(text)) {
        try { text = JSON.stringify(text); } catch (_) { text = String(text); }
      }
      const line = String(text == null ? "" : text).trim() || id;
      const rawWhen = p.when ?? p.due ?? p.due_ms ?? p.due_at ?? p.dueAt ?? p.dueMs ?? p.scheduled_for ?? p.scheduledFor;
      const whenMs = typeof rawWhen === "number" ? rawWhen : Number.NaN;
      const when = typeof rawWhen === "number" ? formatWhen(rawWhen) : formatWhen(rawWhen);
      const overdue = p.overdue === true || (Number.isFinite(whenMs) && whenMs > 0 && whenMs < now);
      out.push({ id, text: line, when, overdue });
    });
    return out;
  }

  function mapJobs(cronData) {
    const out = [];
    listOf(cronData, ["jobs", "cron", "cron_jobs"]).forEach((p, i) => {
      if (!isObj(p) || p.deleted === true) return;
      const id = str(p.id) || str(p.jobId) || str(p.job_id) || str(p.name) || `job-${i}`;
      const title = str(p.name) || str(p.title) || str(p.label) || id;
      const paused = p.enabled === false || p.paused === true || p.disabled === true;
      const repeat = str(p.schedule) || str(p.repeat) || str(p.cron) || "";
      const next = paused ? "Paused" : (str(p.next) || (repeat ? `Next: ${repeat}` : "Scheduled"));
      const last = str(p.last) || str(p.last_result) || str(p.lastResult) || str(p.last_run) || "";
      const bad = p.bad === true || p.last_error != null || p.error != null || p.status === "error";
      out.push({ id, title, paused, next, repeat, last, bad });
    });
    return out;
  }

  function mapSkills(skillsData) {
    const out = [];
    listOf(skillsData, ["skills", "items"]).forEach((p) => {
      if (!isObj(p) || p.deleted === true) return;
      const name = str(p.name) || str(p.slug) || str(p.id);
      if (!name) return;
      out.push({
        slug: str(p.slug) || name,
        name,
        description: str(p.description) || str(p.desc) || str(p.summary) || "",
      });
    });
    return out;
  }

  function mapConnections(mcpConfig, mcpPool) {
    const byName = new Map();
    const configServers = listOf(mcpConfig, ["servers", "mcpServers"]);
    for (const item of configServers) {
      if (!isObj(item)) continue;
      const name = str(item.name);
      if (!name) continue;
      const command = str(item.command) || str(item.url);
      const args = Array.isArray(item.args) ? item.args.map((x) => String(x)) : (typeof item.args === "string" ? [item.args] : []);
      const where = [command, ...args].filter(Boolean).join(" ").trim();
      const transport = str(item.transport);
      const remote = /^(https?:|wss?:)/i.test(command) || /^(http|sse|streamable|ws)/i.test(transport);
      const enabled = item.enabled !== false;
      byName.set(name, {
        name,
        remote,
        where: where || "MCP server",
        enabled,
        state: enabled ? "idle" : "off",
        toolCount: 0,
        error: null,
        trust: typeof item.trust === "string" && item.trust ? item.trust : "ask",
      });
    }
    const poolServers = listOf(mcpPool, ["servers", "pool"]);
    for (const item of poolServers) {
      if (!isObj(item)) continue;
      const name = str(item.name);
      if (!name) continue;
      const transport = str(item.transport);
      const remote = /^(http|sse|streamable|ws)/i.test(transport);
      const toolCount = Number(item.tool_count ?? item.toolCount ?? item.tools ?? 0) || 0;
      const healthy = item.healthy !== false && item.state !== "error";
      const error = healthy ? null : str(item.error) || "The server didn't answer.";
      const prev = byName.get(name);
      if (prev) {
        prev.remote = prev.remote || remote;
        prev.toolCount = toolCount;
        prev.error = error;
        if (prev.enabled) prev.state = healthy ? "connected" : "error";
      } else {
        byName.set(name, {
          name,
          remote,
          where: transport || "MCP server",
          enabled: true,
          state: healthy ? "connected" : "error",
          toolCount,
          error,
          trust: "ask",
        });
      }
    }
    return Array.from(byName.values());
  }

  function modelIdsFrom(modelsJson, config, providerId) {
    const out = [];
    const seen = new Set();
    const add = (raw) => {
      if (typeof raw !== "string") {
        if (isObj(raw)) raw = raw.id ?? raw.name ?? raw.model;
        else return;
      }
      const id = String(raw || "").trim();
      if (!id || seen.has(id)) return;
      seen.add(id);
      out.push({ id, name: prettyModelName(id), levels: [] });
    };
    for (const m of listOf(modelsJson, ["models", "items"])) add(m);
    if (Array.isArray(config && config.providers)) {
      for (const entry of config.providers) {
        if (!isObj(entry)) continue;
        const id = str(entry.provider) || str(entry.id) || str(entry.name);
        if (providerId && id && id !== providerId) continue;
        add(entry.model);
        if (Array.isArray(entry.models)) for (const m of entry.models) add(m);
      }
    }
    if (!out.length) add(config && config.model);
    return out;
  }

  function parseModelSelection(raw) {
    const spec = String(raw || "");
    const at = spec.indexOf(":");
    if (at < 0) return { provider: "", model: spec.trim() };
    return { provider: spec.slice(0, at).trim(), model: spec.slice(at + 1).trim() };
  }

  function buildState(raw = {}) {
    const b = isObj(raw.boot) ? raw.boot : boot;
    const config = isObj(raw.config) ? raw.config : {};
    const status = isObj(raw.status) ? raw.status : {};
    const comp = isObj(config.companion) ? config.companion : {};
    const permissions = isObj(raw.permissions) ? raw.permissions : {};
    const voiceStatus = isObj(raw.voice) ? raw.voice : {};

    const posture = str(permissions.permission) || str(permissions.mode) || str(config.permissions) || "";
    const perm = postureInfo(posture);

    const bootLook = LOOK_IDS.includes(str(b.look).toLowerCase()) ? str(b.look).toLowerCase() : "";
    const compLook = LOOK_IDS.includes(str(comp.look).toLowerCase()) ? str(comp.look).toLowerCase() : "";
    const look = compLook || bootLook || "classic";

    const bootForm = str(b.form).toLowerCase();
    const compSize = SIZE_IDS.includes(str(comp.size).toLowerCase()) ? str(comp.size).toLowerCase() : "";
    const size = compSize || (bootForm === "cursor" ? "cursor" : "default");

    const compMode = MODES.includes(str(comp.mode).toLowerCase()) ? str(comp.mode).toLowerCase() : "";
    const bootMode = MODES.includes(str(b.mode).toLowerCase()) ? str(b.mode).toLowerCase() : "";
    const mode = compMode || bootMode || "docked";

    const muted = voiceStatus.muted === true;
    const live = voiceStatus.live === true;

    const providerId = str(config.provider) || str(config.provider_id) || str(config.providerId) || "vikram";
    const modelEntries = modelIdsFrom(raw.models, config, providerId === "local" ? "" : providerId);
    const cfgModel = str(config.model);
    const statusModel = str(status.model);
    const modelId = cfgModel || statusModel || (modelEntries.length ? modelEntries[0].id : "");
    const model = modelId ? {
      provider: providerId,
      id: modelId,
      name: prettyModelName(modelId),
      providerLabel: providerLabel(providerId),
    } : null;

    const providers = [];
    if (providerId === "local") {
      providers.push({
        id: "local",
        label: "Local models",
        on: true,
        method: "local",
        key: false,
        keySaved: false,
        signedIn: false,
        models: modelEntries,
        textModels: [],
      });
    } else {
      providers.push({
        id: providerId,
        label: providerLabel(providerId),
        on: true,
        method: "key",
        key: true,
        keySaved: true,
        signedIn: true,
        models: modelEntries,
        textModels: [],
      });
      providers.push({
        id: "local",
        label: "Local models",
        on: false,
        method: "local",
        models: [],
        textModels: [],
      });
    }

    const rawVolume = Number(comp.volume);
    const volume = Number.isFinite(rawVolume) ? Math.round(clamp(rawVolume, 0, 1) * 100) : 100;

    const sound = comp.sound !== false;
    const keepReplies = comp.keep_replies === true;
    const replies = comp.replies === "text" ? "text" : "voice";
    const tts = comp.tts === "gemini" ? "gemini" : "fish";
    const fishModel = str(comp.fish_model) || "drama-3";
    const lite = comp.lite === true;
    const hybridOn = comp.hybrid === true;
    const backupsOn = comp.backups === true;
    const subagentsOn = comp.subagents === true;
    const learnSkills = comp.learn_skills === true;
    const recentActivity = comp.recent_activity !== false;

    const efforts = {};
    for (const slot of EFFORT_SLOTS) {
      const v = isObj(comp.efforts) && typeof comp.efforts[slot] === "string" ? comp.efforts[slot] : "";
      efforts[slot] = v;
    }

    const hybrid = {
      on: hybridOn,
      jobs: HYBRID_JOBS.map((j) => ({ ...j })),
      active: "",
    };
    if (isObj(comp.hybrid_jobs)) {
      for (const job of hybrid.jobs) {
        if (typeof comp.hybrid_jobs[job.kind] === "string") job.value = comp.hybrid_jobs[job.kind];
      }
    }

    const fallbacks = {
      on: backupsOn,
      slots: Array.isArray(comp.fallback_slots) && comp.fallback_slots.length >= 2
        ? [String(comp.fallback_slots[0] ?? ""), String(comp.fallback_slots[1] ?? "")]
        : ["", ""],
      limited: [],
      using: "",
    };

    const delegate = comp.delegate === "auto" ? "auto" : "ask";
    const crew = CREW.map((c) => ({ ...c }));
    if (isObj(comp.crew)) {
      for (const c of crew) {
        if (typeof comp.crew[c.id] === "string") c.value = comp.crew[c.id];
      }
    }

    const voice = {
      on: !muted,
      keys: "Ctrl+Alt",
      ready: true,
      mac: false,
      lang: "auto",
      langOnline: null,
      studioSpeak: "short",
      mute: false,
      autoListen: false,
      listenEvery: false,
      listenSecs: 8,
      listenChoices: [3, 5, 8, 10, 15],
      mics: [],
      mic: "",
      micAuto: "",
      wake: false,
      wakeWord: false,
      wakeName: "Vikram",
      download: null,
      liveVoice: live,
      snoozeListen: false,
    };

    const version = str(b.version) || str(status.version) || "0.2.0";

    return {
      version,
      os: "linux",
      snap: false,
      status: { state: "ready", text: "Ready" },
      busy: false,
      canNew: true,
      model,
      providers,
      localServers: [],
      loggingIn: null,
      recent: [],
      recentActivity,
      usage: { requests: 0, tokens: 0, input: 0, cacheRead: 0, cacheWrite: 0, out: 0 },
      usageHistory: [],
      usageTotals: { week: { tokens: 0, requests: 0 }, month: { tokens: 0, requests: 0 } },
      trustAll: false,
      facts: mapFacts(raw.memory),
      commitments: mapCommitments(raw.tasks),
      jobs: mapJobs(raw.cron),
      skills: mapSkills(raw.skills),
      learnSkills,
      connections: mapConnections(raw.mcpConfig, raw.mcpPool),
      name: lookName(look),
      look,
      looks: LOOKS.map((x) => [x[0], x[1]]),
      size,
      sizes: SIZES.map((x) => [x[0], x[1]]),
      replies,
      keepReplies,
      fishKey: true,
      fishModel,
      fishFree: false,
      fishLongModel: null,
      fishLongAfter: 400,
      fishLongAfters: [200, 400, 800],
      fishLongApp: false,
      fishModels: FISH_MODELS.map((m) => ({ ...m, promo: m.promo ? { ...m.promo } : undefined })),
      tts,
      geminiKey: false,
      geminiVoice: "Kore",
      geminiVoices: GEMINI_VOICES.map((v) => ({ ...v })),
      geminiShared: false,
      geminiModel: "gemini-3.8-flash-lite-tts",
      geminiModels: GEMINI_MODELS.map((m) => ({ ...m })),
      hybrid,
      subagents: { on: subagentsOn, delegate, crew },
      fallbacks,
      efforts,
      lite,
      voice,
      volume,
      askKeys: "Ctrl+Shift",
      brief: null,
      focus: { until: null, task: "", list: [], custom: false },
      sync: null,
      shortcuts: {
        talk: { value: "control+option", pairs: TALK_PAIRS.map((x) => [x[0], x[1]]) },
        keys: [
          { id: "summon", words: "Control+Option+S" },
          { id: "snap", words: "Control+Option+A" },
          { id: "list", words: "Control+Option+L" },
        ],
      },
      writeKeys: { value: "option+command", pairs: WRITE_PAIRS.map((x) => [x[0], x[1]]) },
      sound,
      notch: notchFromMode(mode),
      notchReal: false,
      gameMode: null,
      login: null,
      actions: perm.actions,
      skipAllow: perm.skipAllow,
      update: { available: null, installing: false, checking: false, result: null },
      intro: false,
      problem: null,
      whatsNewFrom: null,
    };
  }

  // ---------------------------------------------------------------- runtime state

  let currentState = null;
  let refreshSeq = 0;
  let submitSeq = 0;
  let lastPermission = "";

  function ensureState() {
    if (!currentState) currentState = buildState({ boot });
    return currentState;
  }

  function emitState() {
    if (!currentState) return;
    if (typeof window.__panel === "function") {
      try { window.__panel({ kind: "state", state: currentState }); } catch (e) { log("emit state failed", e); }
    }
  }

  function emitNote(text, bad = false, copy = false) {
    if (typeof window.__panel !== "function") return;
    try { window.__panel({ kind: "note", text: String(text), bad: !!bad, copy: !!copy }); } catch (e) { log("emit note failed", e); }
  }

  function patchCompanion(patch) {
    return postJson("/v2/config/update", { patch: { companion: patch } });
  }

  async function fetchAll() {
    const [config, status, models, permissions, voice, memory, tasks, cron, mcpConfig, mcpPool] = await Promise.all([
      getJson("/v2/config", {}),
      getJson("/v2/status", null),
      getJson("/v2/models", null),
      getJson("/v2/permissions", null),
      getJson("/v2/voice/status", null),
      getJson("/v2/memory", null),
      getJson("/v2/tasks", null),
      getJson("/v2/cron", null),
      getJson("/v2/mcp/config", null),
      getJson("/v2/mcp/pool", null),
    ]);
    let skills = await getJson("/v2/runtime/skills", null);
    if (!skills) skills = await getJson("/v2/skills", null);
    return { config, status, models, permissions, voice, memory, tasks, cron, skills, mcpConfig, mcpPool };
  }

  async function refresh() {
    const my = ++refreshSeq;
    let raw = {};
    try { raw = await fetchAll(); } catch (e) { log("refresh failed", e); raw = {}; }
    if (my !== refreshSeq) return currentState;
    try {
      currentState = buildState({ ...raw, boot });
    } catch (e) {
      log("build state failed", e);
      if (!currentState) {
        try { currentState = buildState({ boot }); } catch (_) {}
      }
    }
    const p = isObj(raw.permissions) ? str(raw.permissions.permission) || str(raw.permissions.mode) : "";
    if (p) lastPermission = p.toLowerCase();
    emitState();
    return currentState;
  }

  async function handleAsk(msg) {
    const id = msg.id;
    const text = String(msg.text == null ? "" : msg.text);
    let error = null;
    if (!text.trim()) {
      error = "Type a question first.";
    } else {
      const res = await postJson("/v2/submit", {
        id: nextId("sub"),
        session_id: sessionId,
        epoch: 0,
        op: { op: "user_prompt", text, delivery: "queue" },
      });
      if (!res || !res.ok) error = errorText(res, "Could not send your question. Try again.");
    }
    if (typeof window.__panel === "function") {
      try { window.__panel({ kind: "asked", id, error }); } catch (e) { log("asked failed", e); }
    }
  }

  async function handleMenu(rawId) {
    const id = String(rawId == null ? "" : rawId);
    if (!id) return;
    const st = ensureState();
    const apply = (key, value) => postBridge({ type: "apply_setting", key, value });

    if (id.startsWith("look:")) {
      const look = id.slice(5);
      if (LOOK_IDS.includes(look)) {
        st.look = look;
        st.name = lookName(look);
        apply("look", look);
        patchCompanion({ look });
        emitState();
      }
      return;
    }

    if (id.startsWith("size:")) {
      const size = id.slice(5);
      if (SIZE_IDS.includes(size)) {
        st.size = size;
        apply("size", size);
        patchCompanion({ size });
        emitState();
      }
      return;
    }

    if (id === "sound") {
      st.sound = !st.sound;
      apply("sound", !!st.sound);
      patchCompanion({ sound: !!st.sound });
      emitState();
      return;
    }

    if (id === "keepreplies") {
      st.keepReplies = !st.keepReplies;
      apply("keep_replies", !!st.keepReplies);
      patchCompanion({ keep_replies: !!st.keepReplies });
      emitState();
      return;
    }

    if (id === "notch_off" || id === "notch_drop" || id === "notch_spread") {
      const which = id.slice(6);
      const mode = which === "off" ? "docked" : "notch";
      st.notch = which;
      apply("mode", mode);
      patchCompanion({ mode, notch: mode === "notch" });
      emitState();
      return;
    }

    if (id.startsWith("mode:")) {
      const mode = id.slice(5);
      if (MODES.includes(mode)) {
        st.notch = notchFromMode(mode);
        apply("mode", mode);
        patchCompanion({ mode, notch: mode === "notch" || mode === "both" });
        emitState();
      }
      return;
    }

    if (id === "gamemode") {
      if (st.gameMode != null) {
        st.gameMode = !st.gameMode;
        apply("gamemode", st.gameMode);
        emitState();
      }
      return;
    }

    if (id.startsWith("replies:")) {
      const replies = id.slice(8) === "text" ? "text" : "voice";
      st.replies = replies;
      patchCompanion({ replies });
      emitState();
      return;
    }

    if (id.startsWith("volume:")) {
      const n = Number(id.slice(7));
      if (Number.isFinite(n)) {
        const v = Math.round(clamp(n, 0, 100));
        st.volume = v;
        patchCompanion({ volume: v / 100 });
        emitState();
      }
      return;
    }

    if (id.startsWith("model:")) {
      const selection = parseModelSelection(id.slice(6));
      if (!selection.model) return;
      if (selection.provider && selection.provider !== "vikram") {
        await postJson("/v2/config/provider", { provider: selection.provider, model: selection.model });
      } else {
        await postJson("/v2/config/update", { patch: { model: selection.model } });
      }
      await refresh();
      return;
    }

    if (id === "actions") {
      const next = st.actions
        ? "plan"
        : (ACTION_POSTURES.includes(lastPermission) ? lastPermission : "accept edit");
      const res = await postJson("/v2/permissions", { permission: next });
      if (res && res.ok) {
        lastPermission = next;
        const p = postureInfo(next);
        st.actions = p.actions;
        st.skipAllow = p.skipAllow;
        emitState();
      } else {
        emitNote(errorText(res, "Couldn't change permissions."), true);
      }
      return;
    }

    if (id === "skipallow") {
      const next = st.skipAllow ? "accept edit" : "auto";
      const res = await postJson("/v2/permissions", { permission: next });
      if (res && res.ok) {
        lastPermission = next;
        const p = postureInfo(next);
        st.actions = p.actions;
        st.skipAllow = p.skipAllow;
        emitState();
      } else {
        emitNote(errorText(res, "Couldn't change permissions."), true);
      }
      return;
    }

    if (id === "hybrid") {
      st.hybrid.on = !st.hybrid.on;
      patchCompanion({ hybrid: st.hybrid.on });
      emitState();
      return;
    }

    if (id === "backups") {
      st.fallbacks.on = !st.fallbacks.on;
      patchCompanion({ backups: st.fallbacks.on });
      emitState();
      return;
    }

    if (id === "subagents") {
      st.subagents.on = !st.subagents.on;
      patchCompanion({ subagents: st.subagents.on });
      emitState();
      return;
    }

    if (id === "lite") {
      st.lite = !st.lite;
      patchCompanion({ lite: st.lite });
      emitState();
      return;
    }

    if (id.startsWith("effort_")) {
      const at = id.indexOf(":");
      if (at > 7) {
        const slot = id.slice(7, at);
        const level = id.slice(at + 1);
        if (isObj(st.efforts) && Object.prototype.hasOwnProperty.call(st.efforts, slot)) {
          st.efforts[slot] = level;
          const owned = {};
          for (const k of Object.keys(st.efforts)) owned[k] = st.efforts[k];
          patchCompanion({ efforts: owned });
          emitState();
        }
      }
      return;
    }

    if (id.startsWith("heavyall:")) {
      const value = id.slice(9);
      if (st.hybrid && Array.isArray(st.hybrid.jobs)) for (const j of st.hybrid.jobs) j.value = value;
      patchCompanion({ hybrid_jobs: hybridJobMap(st.hybrid) });
      emitState();
      return;
    }

    if (id.startsWith("heavy_")) {
      const at = id.indexOf(":");
      if (at > 6) {
        const kind = id.slice(6, at);
        const value = id.slice(at + 1);
        const job = (st.hybrid?.jobs || []).find((x) => x.kind === kind);
        if (job) {
          job.value = value;
          patchCompanion({ hybrid_jobs: hybridJobMap(st.hybrid) });
          emitState();
        }
      }
      return;
    }

    if (id.startsWith("fallback_")) {
      const at = id.indexOf(":");
      if (at > 9) {
        const idx = Number(id.slice(9, at));
        const value = id.slice(at + 1);
        if (st.fallbacks && Array.isArray(st.fallbacks.slots) && idx >= 1 && idx <= 2) {
          st.fallbacks.slots[idx - 1] = value;
          patchCompanion({ fallback_slots: st.fallbacks.slots.slice(0, 2) });
          emitState();
        }
      }
      return;
    }

    if (id === "delegate_ask" || id === "delegate_auto") {
      st.subagents.delegate = id === "delegate_auto" ? "auto" : "ask";
      patchCompanion({ delegate: st.subagents.delegate });
      emitState();
      return;
    }

    if (id.startsWith("crew_")) {
      const at = id.indexOf(":");
      if (at > 5) {
        const crewId = id.slice(5, at);
        const value = id.slice(at + 1);
        const member = (st.subagents.crew || []).find((x) => x.id === crewId);
        if (member) {
          member.value = value;
          const map = {};
          for (const c of st.subagents.crew) map[c.id] = c.value;
          patchCompanion({ crew: map });
          emitState();
        }
      }
      return;
    }

    if (id.startsWith("local:thinks:")) {
      const modelId = id.slice(13);
      for (const p of st.providers || []) {
        for (const m of p.models || []) {
          if (m.id === modelId) {
            m.thinkingOverride = !m.thinkingOverride;
            m.levels = m.thinkingOverride ? ["low", "medium", "high"] : [];
          }
        }
      }
      emitState();
      return;
    }

    if (id === "fishkey_remove" || id === "geminikey_remove") {
      emitNote("Voice keys are managed in Vikram's configuration.");
      return;
    }

    if (id.startsWith("tts:")) {
      const tts = id.slice(4);
      if (tts === "fish" || tts === "gemini") {
        st.tts = tts;
        patchCompanion({ tts });
        emitState();
      }
      return;
    }

    if (id.startsWith("fishmodel:")) {
      st.fishModel = id.slice(10);
      patchCompanion({ fish_model: st.fishModel });
      emitState();
      return;
    }

    if (id.startsWith("fishlong:")) {
      const v = id.slice(9);
      st.fishLongModel = v === "off" ? null : v;
      emitState();
      return;
    }

    if (id.startsWith("fishlongafter:")) {
      const n = Number(id.slice(14));
      if (Number.isFinite(n)) st.fishLongAfter = n;
      emitState();
      return;
    }

    if (id === "fishlongapp") {
      st.fishLongApp = !st.fishLongApp;
      emitState();
      return;
    }

    if (id === "fishvoice_reset") {
      st.fishVoice = null;
      emitState();
      return;
    }

    if (id.startsWith("geminivoice:")) {
      st.geminiVoice = id.slice(12);
      emitState();
      return;
    }

    if (id.startsWith("geminimodel:")) {
      st.geminiModel = id.slice(13);
      emitState();
      return;
    }

    if (id.startsWith("studiospeak_")) {
      st.voice.studioSpeak = id.slice(12);
      emitState();
      return;
    }

    if (id === "voicestudio_check") {
      emitNote("VoiceStudio isn't available on this computer.");
      return;
    }

    if (id.startsWith("studiovoice:")) {
      if (st.studio && typeof st.studio === "object") {
        const v = id.slice(12);
        st.studio.voice = v === "default" ? null : v;
      }
      emitState();
      return;
    }

    if (id === "voice") {
      const nextOn = !st.voice.on;
      st.voice.on = nextOn;
      postJson("/v2/voice/toggle", { muted: !nextOn });
      emitState();
      return;
    }

    if (id === "livevoice") {
      st.voice.liveVoice = !st.voice.liveVoice;
      postJson("/v2/voice/toggle", { live: !!st.voice.liveVoice });
      emitState();
      return;
    }

    if (id === "autolisten") {
      st.voice.autoListen = !st.voice.autoListen;
      emitState();
      return;
    }

    if (id === "listenevery") {
      st.voice.listenEvery = !st.voice.listenEvery;
      emitState();
      return;
    }

    if (id === "snoozelisten") {
      st.voice.snoozeListen = !st.voice.snoozeListen;
      emitState();
      return;
    }

    if (id === "wakeword") {
      st.voice.wakeWord = !st.voice.wakeWord;
      emitState();
      return;
    }

    if (id === "mutetalk") {
      st.voice.mute = !st.voice.mute;
      emitState();
      return;
    }

    if (id === "voicedl") {
      emitNote("Voice downloads aren't available on Linux.");
      return;
    }

    if (id.startsWith("listensecs:")) {
      const n = Number(id.slice(11));
      if (Number.isFinite(n)) st.voice.listenSecs = n;
      emitState();
      return;
    }

    if (id.startsWith("speechlang:")) {
      st.voice.lang = id.slice(11);
      st.voice.langOnline = ["ar-SA", "he-IL"].includes(st.voice.lang) ? true : null;
      emitState();
      return;
    }

    if (id.startsWith("mic:")) {
      st.voice.mic = id.slice(4);
      emitState();
      return;
    }

    if (id === "wakename") {
      emitNote("The wake word is fixed in Vikram.");
      return;
    }

    if (id.startsWith("forgetall")) {
      const facts = Array.isArray(st.facts) ? st.facts.slice() : [];
      if (facts.length) {
        await Promise.all(facts.map((f) => postJson("/v2/memory/delete", { key: String(f.id) })));
        await refresh();
      }
      return;
    }

    if (id.startsWith("forget:")) {
      const key = id.slice(7);
      if (!key) return;
      await postJson("/v2/memory/delete", { key });
      await refresh();
      return;
    }

    if (id.startsWith("done:") || id.startsWith("drop:")) {
      const taskId = id.slice(id.indexOf(":") + 1);
      if (!taskId) return;
      await postJson("/v2/tasks/complete", { id: taskId });
      await refresh();
      return;
    }

    if (id.startsWith("job:run:")) {
      const jobId = id.slice(8);
      if (!jobId) return;
      const res = await postJson("/v2/cron/run", { id: jobId });
      await refresh();
      if (!res || !res.ok) emitNote(errorText(res, "Couldn't start the job."), true);
      return;
    }

    if (id.startsWith("job:pause:") || id.startsWith("job:resume:")) {
      const resume = id.startsWith("job:resume:");
      const jobId = id.slice(resume ? 11 : 10);
      if (!jobId) return;
      const job = (Array.isArray(st.jobs) ? st.jobs : []).find((x) => x.id === jobId);
      if (job) job.paused = !resume;
      const res = await postJson("/v2/cron/update", { id: jobId, enabled: resume });
      if (res && res.ok) await refresh(); else emitState();
      return;
    }

    if (id.startsWith("job:remove:")) {
      const jobId = id.slice(11);
      if (!jobId) return;
      await postJson("/v2/cron/delete", { id: jobId });
      await refresh();
      return;
    }

    if (id.startsWith("skill:forget:")) {
      const slug = id.slice(13);
      if (!slug) return;
      const res = await postJson("/v2/skills/delete", { name: slug });
      await refresh();
      if (!res || !res.ok) emitNote(errorText(res, "Couldn't remove the skill."), true);
      return;
    }

    if (id.startsWith("skill:view:")) {
      emitNote("Skills live in Vikram's skills folder.");
      return;
    }

    if (id.startsWith("mcp:on:") || id.startsWith("mcp:off:")) {
      const on = id.startsWith("mcp:on:");
      const name = id.slice(on ? 7 : 8);
      if (!name) return;
      const res = await postJson("/v2/mcp/config/toggle", { name, enabled: on });
      await refresh();
      if (!res || !res.ok) emitNote(errorText(res, `Couldn't turn ${name} ${on ? "on" : "off"}.`), true);
      return;
    }

    if (id.startsWith("mcp:remove:")) {
      const name = id.slice(11);
      if (!name) return;
      const res = await postJson("/v2/mcp/config/remove", { name });
      await refresh();
      if (!res || !res.ok) emitNote(errorText(res, `Couldn't remove ${name}.`), true);
      return;
    }

    if (id.startsWith("mcp:trust:")) {
      const parts = id.split(":");
      const name = parts[2];
      const mode = parts[3];
      if (name && mode && Array.isArray(st.connections)) {
        st.connections = st.connections.map((x) => (x.name === name ? { ...x, trust: mode } : x));
      }
      emitState();
      return;
    }

    if (id === "mcp:trustall") {
      st.trustAll = !st.trustAll;
      emitState();
      return;
    }

    if (id.startsWith("mcp:login:")) {
      emitNote("Sign in to that app from Vikram's connections.");
      return;
    }

    if (id === "askconnect") {
      emitNote("Ask Vikram to connect an app.");
      return;
    }

    if (id === "recentactivity") {
      st.recentActivity = !st.recentActivity;
      patchCompanion({ recent_activity: st.recentActivity });
      emitState();
      return;
    }

    if (id === "learnskills") {
      st.learnSkills = !st.learnSkills;
      patchCompanion({ learn_skills: st.learnSkills });
      emitState();
      return;
    }

    if (id === "morningbrief") {
      if (st.brief) st.brief.on = !st.brief.on;
      emitState();
      return;
    }

    if (id === "brieftodoist") {
      if (st.brief) st.brief.todoist = !st.brief.todoist;
      emitState();
      return;
    }

    if (id === "focusstop") {
      if (st.focus) st.focus.until = null;
      emitState();
      return;
    }

    if (id === "distractions") {
      emitNote("The distraction list isn't configurable here.");
      return;
    }

    if (id === "syncsetup" || id === "syncstop" || id === "syncallow") {
      emitNote("Memory sync isn't available in Vikram.");
      return;
    }

    if (id === "intro") {
      emitNote("Getting to know you isn't available from the panel yet.");
      return;
    }

    if (id.startsWith("talk:")) {
      const value = id.slice(5);
      if (st.shortcuts && st.shortcuts.talk) st.shortcuts.talk.value = value;
      emitState();
      return;
    }

    if (id.startsWith("write:")) {
      const value = id.slice(6);
      if (st.writeKeys) st.writeKeys.value = value;
      emitState();
      return;
    }

    if (id.startsWith("shortcut:")) {
      const rest = id.slice(9);
      const at = rest.indexOf(":");
      if (at > 0) {
        const which = rest.slice(0, at);
        const combo = rest.slice(at + 1);
        if (which === "talk" && st.shortcuts && st.shortcuts.talk) {
          st.shortcuts.talk.value = combo.toLowerCase();
        } else {
          const entry = (st.shortcuts?.keys || []).find((x) => x.id === which);
          if (entry) entry.words = combo;
        }
        emitState();
      }
      return;
    }

    if (id === "copy_problem") {
      if (typeof window.__panel === "function") window.__panel({ kind: "copied", which: "problem", ok: true });
      return;
    }

    if (id === "setup" || id === "logs" || id === "diagnostics") {
      emitNote("That isn't available in this panel yet.");
      return;
    }

    if (id === "update" || id === "install_update") {
      emitNote("Vikram CLI updates are managed from your terminal.");
      return;
    }

    if (id === "quit") {
      emitNote("Quit Vikram CLI from the terminal or tray.");
      return;
    }

    if (id === "new" || id === "list" || id === "stop" || id === "show" || id === "snap") {
      emitNote("That isn't available in this panel yet.");
      return;
    }

    if (id === "login" || id.startsWith("login:") || id.startsWith("signout:")) {
      emitNote("Provider sign-in is set in Vikram's configuration.");
      return;
    }

    if (id.startsWith("local:")) {
      emitNote("Local model servers aren't configured.");
      return;
    }

    if (id === "copy_bind") return;

    return;
  }

  function hybridJobMap(hybrid) {
    const map = {};
    if (hybrid && Array.isArray(hybrid.jobs)) {
      for (const j of hybrid.jobs) map[j.kind] = j.value;
    }
    return map;
  }

  async function onSidecarMessage(msg) {
    if (!isObj(msg)) return;
    const type = String(msg.type || "");
    try {
      if (type === "panel_open") {
        await refresh();
        return;
      }
      if (type === "panel_ask") {
        await handleAsk(msg);
        return;
      }
      if (type === "menu") {
        await handleMenu(msg.id);
        return;
      }
      if (type === "copy_problem") {
        if (typeof window.__panel === "function") window.__panel({ kind: "copied", which: "problem", ok: true });
        return;
      }
      if (type === "open_link") {
        const url = String(msg.url || "");
        if (/^(https?:|mailto:)/i.test(url)) postBridge({ type: "open_link", url });
        return;
      }
      if (type === "panel_local_add" || type === "panel_local_models") {
        emitNote("Local model servers aren't configured in Vikram.");
        return;
      }
      if (type === "panel_key" || type === "panel_fishvoice" || type === "panel_fishkey" || type === "panel_geminikey") {
        emitNote("Keys are set in Vikram's configuration.");
        return;
      }
      if (type === "copy_bind") return;
    } catch (e) {
      log("message failed", type, e);
    }
  }

  window.VikramPanelBridge = {
    onSidecarMessage,
    refresh,
    internals: {
      buildState,
      lookName,
      notchFromMode,
      postureInfo,
      providerLabel,
      prettyModelName,
      mapFacts,
      mapCommitments,
      mapJobs,
      mapSkills,
      mapConnections,
      parseModelSelection,
      listOf,
      constants: { LOOKS, SIZES, MODES, EFFORT_SLOTS },
    },
  };
})();
