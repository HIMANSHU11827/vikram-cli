(() => {
  "use strict";

  const boot = window.__VIKRAM_BOOT__ && typeof window.__VIKRAM_BOOT__ === "object" ? window.__VIKRAM_BOOT__ : {};
  const gatewayBase = String(boot.gateway_v2 || boot.gateway || "http://127.0.0.1:4096")
    .trim()
    .replace(/\/v2\/events\/?$/i, "")
    .replace(/\/+$/, "");
  const token = boot.token || "";
  const sessionId = boot.session_id || "companion";

  const ROAMIE_LOOKS = ["classic", "jarvis", "glayos", "ultren", "anime", "sarah", "adrian", "rita"];
  const STORE_KEY = "vikram.companion.settings.v2";

  const clamp = (v, a, b) => (v < a ? a : v > b ? b : v);
  const nowMs = () => performance.now();

  const hostQueue = [];
  let hostPump = 0;
  function host(m) {
    const fn = window.__roamieHost;
    if (typeof fn === "function") { fn(m); return; }
    hostQueue.push(m);
    if (!hostPump) {
      hostPump = setInterval(() => {
        if (typeof window.__roamieHost !== "function") return;
        clearInterval(hostPump);
        hostPump = 0;
        while (hostQueue.length) window.__roamieHost(hostQueue.shift());
      }, 20);
    }
  }

  function loadStoredSettings() {
    try {
      const raw = localStorage.getItem(STORE_KEY);
      if (!raw) return {};
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === "object" ? parsed : {};
    } catch (_) {
      return {};
    }
  }
  function saveStoredSettings() {
    try { localStorage.setItem(STORE_KEY, JSON.stringify(settings)); } catch (_) {}
  }

  function defaultLook() {
    const look = String(boot.look || "").trim().toLowerCase();
    if (ROAMIE_LOOKS.includes(look)) return look;
    const form = String(boot.form || "").trim().toLowerCase();
    if (form === "sphere" || form === "gyro") return "jarvis";
    if (form === "blob" || form === "companion") return "classic";
    return "classic";
  }
  function defaultSize() {
    return String(boot.form || "").trim().toLowerCase() === "cursor" ? "cursor" : "default";
  }
  function defaultNotch() {
    const mode = String(boot.mode || "").trim().toLowerCase();
    return mode === "notch" || mode === "both";
  }

  const stored = loadStoredSettings();
  const bootLook = ROAMIE_LOOKS.includes(String(boot.look || "").trim().toLowerCase())
    ? String(boot.look).trim().toLowerCase()
    : null;
  const bootMode = String(boot.mode || "").trim().toLowerCase();
  const modes = ["docked", "cursor", "notch", "both"];
  const settings = {
    look: bootLook || (ROAMIE_LOOKS.includes(String(stored.look || "")) ? stored.look : defaultLook()),
    size: boot.form && String(boot.form).trim().toLowerCase() === "cursor"
      ? "cursor"
      : (["default", "small", "cursor"].includes(stored.size) ? stored.size : defaultSize()),
    mode: modes.includes(bootMode) ? bootMode : (modes.includes(stored.mode) ? stored.mode : "docked"),
    notch: bootMode === "notch" || bootMode === "both" ? true : (typeof stored.notch === "boolean" ? stored.notch : defaultNotch()),
    sound: stored.sound !== false,
    keep_replies: !!stored.keep_replies,
    volume: Number.isFinite(Number(stored.volume)) ? clamp(Number(stored.volume), 0, 1) : 0.6,
  };
  settings.notch = settings.mode === "notch" || settings.mode === "both";

  let persistTimer = 0;
  function persistCompanionSettings() {
    clearTimeout(persistTimer);
    persistTimer = setTimeout(() => {
      postJson("/v2/config/update", {
        companion: {
          look: settings.look,
          size: settings.size,
          mode: settings.mode,
          notch: !!settings.notch,
          sound: !!settings.sound,
          keep_replies: !!settings.keep_replies,
          volume: settings.volume,
        },
      });
    }, 60);
  }

  function log(...args) {
    if (window.__VIKRAM_TRACE__ || boot.trace) {
      const text = args.map((a) => {
        if (a instanceof Error) return a.stack || a.message;
        if (typeof a === "object") { try { return JSON.stringify(a); } catch (_) { return String(a); } }
        return String(a);
      }).join(" ");
      try { console.log("[vikram-bridge]", text); } catch (_) {}
      if (typeof window.__vikramPost === "function") window.__vikramPost({ type: "debug", kind: "bridge", message: text });
    }
  }

  let submitSeq = 0;
  function nextId(prefix) {
    submitSeq += 1;
    return `${prefix || "vic"}-${Date.now().toString(36)}-${submitSeq.toString(36)}`;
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
      const resp = await gatewayFetch(path, { method: "POST", body: JSON.stringify(body) });
      const data = await resp.json().catch(() => null);
      if (!resp.ok) log("POST failed", path, resp.status, data);
      return { ok: resp.ok, status: resp.status, data };
    } catch (e) {
      log("POST error", path, e);
      return { ok: false, error: String(e) };
    }
  }

  function submission(op, sid = sessionId) {
    return { id: nextId("sub"), session_id: sid, epoch: 0, op };
  }
  async function submitOp(op, sid = sessionId) {
    return postJson("/v2/submit", submission(op, sid));
  }

  function postBridge(msg) {
    if (typeof window.__vikramPost === "function") window.__vikramPost(msg);
  }

  function parsePreview(raw) {
    if (!raw) return {};
    if (typeof raw === "object") return raw;
    try {
      const parsed = JSON.parse(String(raw));
      return parsed && typeof parsed === "object" ? parsed : {};
    } catch (_) {
      return {};
    }
  }
  function baseName(p) {
    return String(p ?? "").split(/[\\/]/).filter(Boolean).pop() || "";
  }
  function hostOf(u) {
    try { return new URL(String(u)).hostname.replace(/^www\./, ""); } catch (_) { return String(u ?? "").slice(0, 32); }
  }
  function shortText(v, n = 36) {
    let s = v;
    if (s && typeof s === "object") { try { s = JSON.stringify(s); } catch (_) { s = String(s); } }
    return String(s ?? "").replace(/\s+/g, " ").trim().slice(0, n);
  }

  function toolAnim(name, args = {}, summary = "") {
    const raw = String(name ?? "").trim();
    const n = raw.toLowerCase();
    const base = raw.includes(".") ? raw.split(".").pop().toLowerCase() : n;
    const a = args && typeof args === "object" ? args : {};

    if (n === "draw" || n === "computer.guide" || n === "plan_steps") return null;

    if (n === "take_screenshot" || n === "screenshot" || n === "computer.screenshot" || base === "screenshot") {
      const t = String(a.target ?? "screen").trim();
      const app = t === "screen" || t === "front" || t.startsWith("window:") ? "" : t.slice(0, 24);
      if (n === "take_screenshot" || n === "screenshot") return { tool: "look", variant: app ? "window" : "screen", label: "looking at", detail: app || "your screen" };
      return { tool: "look", variant: app ? "window" : "screen", label: "looking at", detail: app || "your screen" };
    }
    if (n === "list_windows") return { tool: "read", variant: "many", label: "checking", detail: "your windows" };
    if (n === "desktop_snapshot") return { tool: "read", variant: "many", label: "checking", detail: "the desktop" };
    if (n === "pointer_drag") return { tool: "run", variant: "progress", label: "dragging", detail: "the mouse" };
    if (n === "read_window") return { tool: "read", variant: "search", label: "reading", detail: String(a.target ?? "front").slice(0, 24) };
    if (n === "act_in_app") return { tool: "write", variant: "edit", label: "working in", detail: String(a.target ?? "front").slice(0, 24) };
    if (n === "see_photo") return { tool: "look", variant: "window", label: "looking at", detail: a.url ? hostOf(a.url) : "a picture" };

    if (["read_file", "fs.read", "doc.read", "output.read", "skills.read", "memory.read"].includes(n) || n === "read_file") {
      return { tool: "read", variant: "file", label: "reading", detail: shortText(baseName(a.path ?? a.file ?? a.file_path) || a.title, 28) };
    }
    if (["list_files", "fs.list", "fs.glob", "output.list", "skills.list", "memory.list", "lcm.describe"].includes(n)) {
      const detail = baseName(a.dir ?? a.path ?? a.directory);
      return { tool: "read", variant: "many", label: "looking in", detail: detail ? `${detail}/` : "your files" };
    }
    if (["search_files", "fs.search", "code_search", "codeindex", "memory.search", "lcm.grep", "web.search", "web_search"].includes(n)) {
      if (n === "web.search" || n === "web_search") return { tool: "web", variant: "search", label: "searching", detail: "the web" };
      return { tool: "read", variant: "search", label: "searching for", detail: `"${shortText(a.pattern ?? a.query ?? a.q ?? "", 24)}"` };
    }
    if (["web_fetch", "web.fetch", "web.read", "http", "http.fetch"].includes(n) || (base === "fetch" && /web|http/.test(n))) {
      return { tool: "web", variant: "fetch", label: "reading", detail: hostOf(a.url ?? a.href ?? "") };
    }

    if (["write_file", "fs.write", "fs.edit", "fs.append", "fs.patch", "fs.copy", "fs.move"].includes(n)) {
      const path = a.path ?? a.file ?? a.file_path ?? a.to;
      const edit = n !== "write_file" || !!a.old_string || !!a.old_str || !!a.search || a.mode === "edit" || a.mode === "append";
      return { tool: "write", variant: edit ? "edit" : "create", label: edit ? "editing" : "creating", detail: shortText(baseName(path), 28) };
    }
    if (n.includes("delete") || n.includes("remove")) {
      return { tool: "write", variant: "delete", label: "deleting", detail: shortText(baseName(a.path ?? a.file ?? a.name), 28) };
    }

    if (["run_command", "shell.run", "process", "process.start", "process.restart", "process.signal", "git", "verify.run", "build.run", "build_check", "deploy.run"].includes(n) || n.startsWith("git.") || n.endsWith("_check")) {
      const detail = a.command ?? a.cmd ?? a.args ?? summary ?? "";
      return { tool: "run", variant: "progress", label: "running", detail: shortText(Array.isArray(detail) ? detail.join(" ") : detail, 40) };
    }

    if (n.startsWith("browser.")) {
      if (base === "screenshot") return { tool: "look", variant: "window", label: "looking at", detail: "a browser tab" };
      if (base === "navigate" || base === "open" || base === "fetch" || base === "links" || base === "text" || base === "dom") {
        return { tool: "web", variant: "fetch", label: "reading", detail: hostOf(a.url ?? a.href ?? "a page") };
      }
      if (base === "click" || base === "type" || base === "scroll" || base === "submit" || base === "select") {
        return { tool: "run", variant: "progress", label: "working in", detail: "the browser" };
      }
      return { tool: "web", variant: "fetch", label: "checking", detail: hostOf(a.url ?? "a page") };
    }

    if (n.startsWith("computer.") || n.startsWith("mouse.") || n === "computer") {
      const verb = base.replace(/_/g, " ");
      return { tool: "run", variant: "progress", label: "working in", detail: shortText(verb || summary || "an app", 32) };
    }

    if (n.startsWith("lsp.") || base === "definition" || base === "references" || base === "diagnostics" || base === "symbols" || base === "hover") {
      return { tool: "read", variant: "search", label: "checking", detail: shortText(a.path ? baseName(a.path) : summary, 26) };
    }
    if (n.includes("search") || n.includes("find") || n.includes("grep") || n.includes("query") || n.includes("list")) {
      return { tool: "read", variant: "search", label: "searching for", detail: `"${shortText(a.query ?? a.pattern ?? a.q ?? summary, 24)}"` };
    }
    if (n.includes("write") || n.includes("edit") || n.includes("create") || n.includes("save") || n.includes("append") || n.includes("patch")) {
      return { tool: "write", variant: "edit", label: "editing", detail: shortText(baseName(a.path ?? a.file ?? "") || summary, 28) };
    }
    if (n.includes("read") || n.includes("open") || n.includes("cat") || n.includes("show") || n.includes("view")) {
      return { tool: "read", variant: "file", label: "reading", detail: shortText(baseName(a.path ?? a.file ?? "") || summary, 28) };
    }
    if (n.includes("screenshot") || n.includes("look") || n.includes("camera") || n.includes("image") || n.includes("photo")) {
      return { tool: "look", variant: "screen", label: "looking at", detail: shortText(summary || "your screen", 28) };
    }

    return { tool: "run", variant: "progress", label: "working", detail: shortText(summary || n.replace(/[._-]/g, " "), 40) };
  }

  function asPoint(p) {
    if (Array.isArray(p) && p.length >= 2 && Number.isFinite(Number(p[0])) && Number.isFinite(Number(p[1]))) return [Number(p[0]), Number(p[1])];
    if (p && typeof p === "object" && Number.isFinite(Number(p.x)) && Number.isFinite(Number(p.y))) return [Number(p.x), Number(p.y)];
    return null;
  }
  function cleanPoints(list) {
    if (!Array.isArray(list)) return [];
    const out = [];
    for (const p of list) { const pt = asPoint(p); if (pt) out.push(pt); }
    return out;
  }
  function boxOfPoints(pts) {
    let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
    for (const [x, y] of pts) { x0 = Math.min(x0, x); y0 = Math.min(y0, y); x1 = Math.max(x1, x); y1 = Math.max(y1, y); }
    if (!Number.isFinite(x0)) return [0, 0, 1, 1];
    return [x0, y0, Math.max(1, x1 - x0), Math.max(1, y1 - y0)];
  }

  function flowMark(title, nodesIn, linksIn) {
    const nodes = (Array.isArray(nodesIn) ? nodesIn : []).map((n, i) => ({
      id: String(n.id ?? `n${i + 1}`),
      text: String(n.text ?? n.label ?? n.title ?? n.id ?? `Node ${i + 1}`),
      shape: n.shape || "round",
      tone: n.tone,
    }));
    if (!nodes.length) return null;
    const ids = new Set(nodes.map((n) => n.id));
    const links = (Array.isArray(linksIn) ? linksIn : []).map((l) => ({ from: String(l.from ?? ""), to: String(l.to ?? ""), label: l.label || "", flow: !!(l.flow || l.animate) }))
      .filter((l) => ids.has(l.from) && ids.has(l.to) && l.from !== l.to);
    const rank = new Map(nodes.map((n) => [n.id, 0]));
    const incoming = new Map(nodes.map((n) => [n.id, 0]));
    for (const l of links) incoming.set(l.to, (incoming.get(l.to) || 0) + 1);
    const roots = nodes.filter((n) => !incoming.get(n.id));
    const order = roots.length ? roots.map((n) => n.id) : [nodes[0].id];
    const seen = new Set();
    for (let pass = 0; pass < nodes.length; pass++) {
      for (const l of links) {
        if (seen.has(l.to)) continue;
        const next = (rank.get(l.from) ?? 0) + 1;
        if (next > (rank.get(l.to) ?? 0)) rank.set(l.to, Math.min(next, nodes.length - 1));
      }
      for (const id of order) seen.add(id);
      for (const l of links) seen.add(l.to);
    }
    const maxRank = Math.max(0, ...rank.values());
    const layers = Array.from({ length: maxRank + 1 }, () => []);
    nodes.forEach((n, i) => { const r = Math.min(maxRank, rank.get(n.id) ?? Math.min(i, maxRank)); layers[r].push(n.id); });
    const cleanLayers = layers.filter((l) => l.length).map((l) => l);
    const back = links.map((l, k) => ((rank.get(l.from) ?? 0) >= (rank.get(l.to) ?? 0) ? k : -1)).filter((k) => k >= 0);
    return { kind: "flow", part: "", title: String(title || "flow"), nodes, links, lay: { layers: cleanLayers, via: links.map(() => []), back }, tone: "accent" };
  }

  function buildDrawMarks(part, beat, fallbackSay, fallbackLabel) {
    const marks = [];
    const label = String(beat.label ?? fallbackLabel ?? "");
    const say = String(beat.say ?? fallbackSay ?? "");
    const push = (m) => { m.part = m.part || part; if (!m.tone) m.tone = "accent"; marks.push(m); };

    if (Array.isArray(beat.marks)) {
      for (const m of beat.marks) {
        if (!m || typeof m !== "object") continue;
        const item = { ...m };
        if (item.kind === "ring" || item.kind === "frame" || item.kind === "rect" || item.kind === "circle" || item.kind === "highlight" || item.kind === "underline" || item.kind === "strike") {
          if (!item.at && farray(item.points)) {
            const [x, y, w, h] = boxOfPoints(cleanPoints(beat.points));
            item.at = { rect: [x, y, w, h], r: Math.min(w, h) / 2, role: "region", name: "" };
          }
          if (item.at && Array.isArray(item.at)) item.at = { rect: item.at.map(Number) };
          if (item.at && !item.at.rect && Array.isArray(item.at)) item.at = { rect: item.at.map(Number) };
          if (!item.at) item.at = { rect: [0, 0, 1, 1] };
        }
        push(item);
      }
    }

    const ring = beat.ring;
    if (ring && typeof ring === "object") {
      const cx = Number(ring.cx ?? (Array.isArray(ring) ? ring[0] : NaN));
      const cy = Number(ring.cy ?? (Array.isArray(ring) ? ring[1] : NaN));
      const r = Math.max(4, Number(ring.r ?? ring.radius ?? (Array.isArray(ring) ? ring[2] : NaN)) || 24);
      if (Number.isFinite(cx) && Number.isFinite(cy)) {
        push({ kind: "ring", at: { rect: [cx - r, cy - r, 2 * r, 2 * r], r, role: "region", name: label }, label });
      }
    }
    const arrow = beat.arrow;
    if (arrow && typeof arrow === "object") {
      const from = asPoint(arrow.from);
      const to = asPoint(arrow.to);
      if (from && to) push({ kind: "arrow", points: [from, to], label, flow: !!beat.flow });
    }
    const box = beat.box ?? beat.rect;
    if (box && typeof box === "object" && !Array.isArray(box)) {
      const x = Number(box.x), y = Number(box.y), w = Number(box.w ?? box.width), h = Number(box.h ?? box.height);
      if ([x, y, w, h].every(Number.isFinite) && w > 0 && h > 0) {
        push({ kind: "rect", at: { rect: [x, y, w, h], role: "region", name: label }, label });
      }
    }
    if (farray(beat.points)) {
      const pts = cleanPoints(beat.points);
      if (pts.length >= 2) push({ kind: "line", points: pts, label });
    }

    if (beat.card && typeof beat.card === "object") {
      const c = beat.card;
      push({
        kind: "card",
        title: String(c.title || beat.title || "answer"),
        heading: String(c.heading || beat.heading || ""),
        text: String(c.text || beat.text || say || ""),
        items: Array.isArray(c.items) ? c.items.map(String) : [],
        sources: Array.isArray(c.sources) ? c.sources : undefined,
      });
    }
    if (Array.isArray(beat.bars) && beat.bars.length) {
      const bars = beat.bars.map((b) => ({ label: String(b.label ?? b.name ?? ""), value: Number(b.value ?? b.val ?? 0), tone: b.tone, unit: b.unit }));
      const unit = beat.unit || bars.find((b) => b.unit)?.unit;
      push({ kind: "bars", title: String(beat.title || label || "chart"), bars, unit });
    }
    if (Array.isArray(beat.plots) && beat.plots.length) {
      push({ kind: "graph", title: String(beat.title || label || "chart"), plots: beat.plots.map((p) => ({ ...p, points: cleanPoints(p.points) })), dots: beat.dots, keys: beat.keys, x_range: beat.x_range, y_range: beat.y_range });
    }
    if (Array.isArray(beat.nodes) && beat.nodes.length) {
      const fm = flowMark(beat.title || label || "flow", beat.nodes, beat.links);
      if (fm) { push({ ...fm, part }); marks[marks.length - 1].part = part; }
    }
    if (Array.isArray(beat.columns) && Array.isArray(beat.rows)) {
      push({ kind: "table", title: String(beat.title || label || "table"), columns: beat.columns.map(String), rows: beat.rows.map((r) => (Array.isArray(r) ? r : [""])) });
    }
    if (Array.isArray(beat.events) && beat.events.length) {
      push({ kind: "timeline", title: String(beat.title || label || "timeline"), events: beat.events.map((e) => ({ when: String(e.when ?? ""), text: String(e.text ?? e.title ?? e.detail ?? "") })) });
    }
    const model = beat.model3d || beat.parts3d;
    if (Array.isArray(model) && model.length) {
      push({
        kind: "model",
        title: String(beat.title || label || "model"),
        parts: model.map((p) => {
          const sz = Array.isArray(p.size) ? p.size : [Number(p.size) || 1, Number(p.size) || 1, Number(p.size) || 1];
          return { ...p, size: sz, at: Array.isArray(p.at) ? p.at : [0, 0, 0], rot: Array.isArray(p.rot) ? p.rot : [0, 0, 0] };
        }),
      });
    }
    if (Array.isArray(beat.countries) && beat.countries.length) {
      push({ kind: "mindmap", title: String(beat.title || label || "places"), branches: beat.countries.slice(0, 8).map((c) => ({ text: typeof c === "string" ? c : String(c.name ?? c.label ?? ""), items: [] })) });
    }
    if (Array.isArray(beat.places) && beat.places.length) {
      push({ kind: "mindmap", title: String(beat.title || label || "places"), branches: beat.places.slice(0, 8).map((c) => ({ text: typeof c === "string" ? c : String(c.name ?? c.label ?? ""), items: [] })) });
    }
    return { marks, say, label };
  }
  function farray(v) { return Array.isArray(v) && v.length >= 2; }

  function emitDraw(id, args) {
    const raw = args && typeof args === "object" ? args : {};
    const drawId = String(id || nextId("draw"));
    const part = drawId.replace(/[^a-z0-9]/gi, "").slice(-8) || "draw";
    const fallbackSay = String(raw.say || raw.label || raw.summary || "");
    const fallbackLabel = String(raw.label || raw.say || "");
    const inputs = Array.isArray(raw.beats) && raw.beats.length ? raw.beats : [raw];
    const beats = [];
    for (const b of inputs) {
      if (!b || typeof b !== "object") continue;
      const built = buildDrawMarks(part, b, fallbackSay, fallbackLabel);
      if (!built.marks.length) continue;
      const caption = String(b.caption ?? built.say ?? fallbackSay ?? built.label ?? "");
      const beat = { say: built.say, caption, marks: built.marks };
      if (b.wait) beat.wait = b.wait;
      beats.push(beat);
    }
    if (!beats.length) return false;
    beats.forEach((b, i) => { b.n = i + 1; });
    host({ kind: "agent", e: { type: "draw", id: drawId, seg: 0, beats, edits: [], last: true, win: null, busy: [] } });
    return true;
  }

  function emitPlanSteps(id, args) {
    const raw = args && typeof args === "object" ? args : {};
    const rawSteps = Array.isArray(raw.steps) ? raw.steps : [];
    if (!rawSteps.length) return false;
    const steps = rawSteps.map((s) => {
      const status = String(s.status || "pending").toLowerCase();
      return {
        text: String(s.title ?? s.text ?? s.step ?? ""),
        state: status === "done" || status === "completed" ? "ok" : status === "in_progress" || status === "active" || status === "running" ? "now" : "todo",
      };
    });
    const final = !steps.some((s) => s.state === "now");
    host({ kind: "agent", e: { type: "trail", steps, head: String(raw.title || raw.head || "your request"), final } });
    return true;
  }

  function emitGuide(id, args) {
    const raw = args && typeof args === "object" ? args : {};
    const action = String(raw.action || raw.kind || "").toLowerCase();
    if (action === "clear") {
      host({ kind: "agent", e: { type: "ink_clear", screen: true } });
      return true;
    }
    const draw = { ...raw };
    if (action === "ring") draw.ring = { cx: Number(raw.x ?? raw.cx), cy: Number(raw.y ?? raw.cy), r: Math.max(8, Number(raw.radius ?? raw.r) || 24) };
    else if (action === "rect" || action === "box") draw.box = { x: Number(raw.x), y: Number(raw.y), w: Number(raw.width ?? raw.w), h: Number(raw.height ?? raw.h) };
    else if (action === "callout") draw.label = String(raw.text ?? raw.label ?? "Here");
    else if (raw.x != null && raw.y != null) draw.ring = { cx: Number(raw.x), cy: Number(raw.y), r: Math.max(8, Number(raw.radius) || 22) };
    return emitDraw(id, draw);
  }

  function normalizeOutcome(ev) {
    const raw = ev && ev.outcome;
    let kind = "completed";
    let reason = "";
    if (typeof raw === "string") kind = raw;
    else if (raw && typeof raw === "object") {
      kind = raw.outcome || raw.kind || "completed";
      if (typeof raw === "object") {
        const rest = raw[Object.keys(raw).find((k) => k !== "outcome" && k !== "kind") || ""];
        if (rest && typeof rest === "object") reason = rest.reason || rest.error || rest.message || "";
        else if (typeof rest === "string") reason = rest;
      }
    }
    if (ev && ev.error) reason = ev.error;
    if (ev && ev.message) reason = ev.message;
    return { kind, reason: String(reason || "") };
  }

  function approvalDecision(text) {
    const t = String(text ?? "").trim().toLowerCase();
    if (t === "yes" || t === "allow" || t === "allow_once" || t === "allow once" || t === "ok" || t === "true") return "allow_once";
    if (t === "always" || t === "allow_always" || t === "allow always") return "allow_always";
    if (t === "session" || t === "allow_session" || t === "allow session") return "allow_session";
    return "deny";
  }

  const pendingAsks = new Map();
  const LOCAL_ASK_ID = "vikram-local-ask";
  let turnActive = false;
  let lastTextAt = 0;
  let pendingText = "";
  let tagOpen = true;
  let toolCount = 0;
  let startupTurn = false;
  const agentTracker = new Map();
  const synth = { level: 0, until: 0 };
  const EMOTE_ALIASES = { hype: "hype", upset: "upset", remind: "remind", motivate: "motivate", wave: "wave", idea: "motivate", note: "remind", ask: "wave" };

  function humanizeError(raw) {
    let s = String(raw || "Something went wrong").replace(/\s+/g, " ").trim();
    if (/503|service unavailable|content safety screening|temporarily unavailable/i.test(s)) {
      return "The AI provider is temporarily unavailable. Please try again.";
    }
    if (/429|rate limit|quota|resource_exhausted/i.test(s)) {
      return "The AI provider is busy right now. Please try again in a moment.";
    }
    if (/timed out|timeout/i.test(s)) return "That took too long. Please try again.";
    s = s.replace(/^(provider error:\s*)+/i, "").replace(/^provider stream error:\s*/i, "").replace(/^HTTP\s*\d+\s*[^:]*:\s*/i, "");
    return s.length > 200 ? `${s.slice(0, 197)}…` : s;
  }
  function resetTurnUi() {
    pendingText = "";
    tagOpen = true;
    toolCount = 0;
  }
  function flushText() {
    if (!pendingText) return;
    const text = pendingText;
    pendingText = "";
    host({ kind: "agent", e: { type: "text", text } });
  }
  function pushText(chunk) {
    if (!chunk) return;
    if (!tagOpen) {
      host({ kind: "agent", e: { type: "text", text: chunk } });
      return;
    }
    pendingText += chunk;
    const s = pendingText.replace(/^\s+/, "");
    if (s.startsWith("[")) {
      const close = s.indexOf("]");
      if (close >= 0 && close <= 20 && !s.slice(1, close).includes(" ")) {
        const tag = s.slice(1, close).trim().toLowerCase();
        const emote = EMOTE_ALIASES[tag];
        if (emote) host({ kind: "agent", e: { type: "emote", action: emote } });
        pendingText = s.slice(close + 1).replace(/^\s+/, "");
        tagOpen = false;
        flushText();
        return;
      }
      if (close < 0 && s.length < 22) return;
      pendingText = s;
      tagOpen = false;
      flushText();
      return;
    }
    pendingText = s;
    tagOpen = false;
    flushText();
  }
  function ensureTurnStarted() {
    if (turnActive) return;
    turnActive = true;
    resetTurnUi();
    host({ kind: "agent", e: { type: "start" } });
  }
  function emitRemindersList(args) {
    const items = Array.isArray(args.reminders)
      ? args.reminders
      : (Array.isArray(args.steps) ? args.steps.map((s, i) => ({ id: `rem-${i + 1}`, text: s.title || s.text || "", done: s.status === "done", when: "" })) : []);
    const today = items.map((it, i) => ({
      id: String(it.id ?? `rem-${i + 1}`),
      text: String(it.text ?? it.title ?? ""),
      done: !!it.done,
      overdue: !!it.overdue,
      when: String(it.when ?? ""),
    }));
    host({ kind: "list", today, later: [], seconds: 25, toggle: false });
    return today.length > 0;
  }
  function handleEntityActivity(ev) {
    if (!ev || !ev.entity_id) return;
    const type = String(ev.entity_type || "agent").toLowerCase();
    if (type !== "agent" && type !== "subagent") return;
    const id = String(ev.entity_id);
    const title = String(ev.display_name || id);
    if (id === "vikram" || id === "companion" || title.toLowerCase() === "vikram") return;
    if (!(id.startsWith("agent-") || id.startsWith("subagent-") || id.startsWith("verifier-"))) return;
    const activity = String(ev.activity || "working").toLowerCase();
    const now = Date.now();
    const prev = agentTracker.get(id);
    const started = prev ? prev.started : now;
    const basePub = (state, step, extra = {}) => ({
      id,
      title,
      type: "agent",
      sub: String(ev.task || ""),
      state,
      step,
      tool: activity,
      started,
      ended: state === "working" ? null : now,
      workMs: now - started,
      live: state === "working",
      ask: null,
      reason: null,
      result: null,
      ...extra,
    });
    if (activity === "completed") {
      agentTracker.delete(id);
      host({ kind: "agents", e: { type: "done", agent: basePub("done", "Done", { result: { outcome: String(ev.task || "Completed"), files: [], place: null } }) } });
      return;
    }
    if (activity === "failed") {
      agentTracker.delete(id);
      host({ kind: "agents", e: { type: "fail", agent: basePub("failed", "Failed", { reason: String(ev.task || "Something went wrong") }) } });
      return;
    }
    if (activity === "cancelled") {
      agentTracker.delete(id);
      host({ kind: "agents", e: { type: "gone", agent: basePub("stopped", "Stopped") } });
      return;
    }
    if (activity === "waiting_input") {
      agentTracker.set(id, { started, title });
      host({ kind: "agents", e: { type: "ask", agent: basePub("waiting", "Waiting for your answer", { ask: { question: String(ev.task || "Waiting for your input") } }) } });
      return;
    }
    agentTracker.set(id, { started, title });
    const step = String(ev.task || (activity ? activity[0].toUpperCase() + activity.slice(1) : "Working"));
    host({ kind: "agents", e: { type: prev ? "update" : "launch", agent: basePub("working", step) } });
  }

  function wrapVoiceOut() {
    const R = window.Roamie;
    const vo = R && R.voiceOut;
    if (!vo || vo.__vikramWrapped) return;
    const origPlaying = typeof vo.playing === "function" ? vo.playing.bind(vo) : () => false;
    const origLevel = typeof vo.level === "function" ? vo.level.bind(vo) : () => 0;
    vo.playing = () => origPlaying() || (nowMs() < synth.until && synth.level > 0.015);
    vo.level = () => (origPlaying() ? origLevel() : (nowMs() < synth.until ? synth.level : 0));
    vo.__vikramWrapped = true;
  }

  function findSidekick() {
    const tiles = window.Roamie && window.Roamie.tiles;
    return (tiles && tiles.find((t) => t.creature && t.creature.agent)?.creature?.agent) || null;
  }

  function applyPlacementMode(initial = false) {
    const mode = settings.mode;
    settings.notch = mode === "notch" || mode === "both";
    host({ kind: "notch", on: settings.notch, style: "drop" });
    if (mode === "docked") {
      if (initial) host({ kind: "summon", show: true });
      setTimeout(() => {
        const agent = findSidekick();
        if (!agent) return;
        agent.setAuto?.(false);
        agent.show?.({ summoned: true });
        host({ kind: "avatar_pin", corner: "bottom-right", margin: 14 });
      }, 220);
    } else if (mode === "cursor") {
      setTimeout(() => {
        const agent = findSidekick();
        agent?.setAuto?.(true);
        agent?.unpin?.();
      }, 40);
      if (initial) host({ kind: "summon", show: true });
    } else if (!initial) {
      findSidekick()?.hide?.({ instant: false });
    }
  }

  function applySetting(key, value) {
    const v = value;
    if (key === "look" && ROAMIE_LOOKS.includes(String(v))) {
      settings.look = String(v);
      saveStoredSettings();
      host({ kind: "look", look: settings.look });
      persistCompanionSettings();
    } else if (key === "size" && ["default", "small", "cursor"].includes(String(v))) {
      settings.size = String(v);
      saveStoredSettings();
      host({ kind: "size", size: settings.size });
      persistCompanionSettings();
    } else if (key === "mode" && ["docked", "cursor", "notch", "both"].includes(String(v))) {
      settings.mode = String(v);
      saveStoredSettings();
      applyPlacementMode(false);
      if (settings.mode === "docked" || settings.mode === "cursor") host({ kind: "summon", show: true });
      persistCompanionSettings();
    } else if (key === "sound" || key === "keep_replies") {
      const on = v === true || v === "true" || v === 1 || v === "1";
      settings[key] = on;
      saveStoredSettings();
      host(key === "sound" ? { kind: "sound", on } : { kind: "keep_replies", on });
      persistCompanionSettings();
    }
  }

  function emitSettings() {
    host({ kind: "sound", on: settings.sound });
    host({ kind: "keep_replies", on: !!settings.keep_replies });
    host({ kind: "volume", v: settings.volume });
    host({ kind: "notch", on: !!settings.notch, style: "drop" });
    host({ kind: "size", size: settings.size });
    host({ kind: "look", look: settings.look });
  }

  async function ready() {
    log("ui_ready");
    const cfg = await getJson("/v2/config", {});
    log("config", cfg && typeof cfg === "object" ? "ok" : "empty");
    if (cfg && typeof cfg === "object") {
      const comp = cfg.companion && typeof cfg.companion === "object" ? cfg.companion : {};
      if (!bootLook && ROAMIE_LOOKS.includes(String(comp.look || ""))) settings.look = comp.look;
      if (!(String(boot.form || "").trim().toLowerCase() === "cursor") && ["default", "small", "cursor"].includes(comp.size)) settings.size = comp.size;
      if (bootMode !== "notch" && bootMode !== "both" && typeof comp.notch === "boolean") settings.notch = comp.notch;
      if (typeof comp.sound === "boolean") settings.sound = comp.sound;
      if (typeof comp.keep_replies === "boolean") settings.keep_replies = comp.keep_replies;
      if (Number.isFinite(Number(comp.volume))) settings.volume = clamp(Number(comp.volume), 0, 1);
    }
    wrapVoiceOut();
    emitSettings();
    applyPlacementMode(true);
    persistCompanionSettings();
    setTimeout(() => host({ kind: "greet" }), settings.mode === "docked" ? 420 : 120);
    log("ready emitted", settings);
    connectEvents();
  }

  async function answerAsk(m) {
    const ask = pendingAsks.get(String(m.id));
    const text = m.text == null ? null : m.text;
    if (!ask) return;
    pendingAsks.delete(String(m.id));
    if (ask.kind === "approval") {
      const decision = approvalDecision(text);
      await postJson("/v2/approvals/resolve", submission({ op: "approve", request_id: ask.requestId, decision }));
    } else {
      let answer = text == null ? "" : String(text);
      if (ask.choices && ask.choices.length === 2) {
        answer = text === "yes" ? ask.choices[0] : ask.choices[1];
      }
      await postJson("/v2/approvals/resolve", submission({ op: "answer_ask_user", request_id: ask.requestId, answer }));
    }
  }

  function onSidecarMessage(m) {
    if (!m || typeof m !== "object") return;
    log("app -> bridge", m.type);
    switch (m.type) {
      case "ui_ready":
        ready();
        break;
      case "answer":
        if (String(m.id || "") === LOCAL_ASK_ID) {
          const text = String(m.text ?? "").trim();
          if (text) {
            submitOp({ op: "user_prompt", text, delivery: "queue" });
          }
          break;
        }
        answerAsk(m);
        break;
      case "menu": {
        const id = String(m.id || "");
        if (id === "stop") {
          submitOp({ op: "interrupt" });
        } else if (id === "show") {
          host({ kind: "summon", show: true });
        } else if (id === "hide") {
          host({ kind: "summon", show: false });
        }
        break;
      }
      case "open_link": {
        const url = String(m.url || "").trim();
        if (/^(https?:|mailto:)/i.test(url)) postBridge({ type: "open_link", url });
        break;
      }
      case "feedback":
        postJson("/v2/feedback", {
          feedback: m.good ? "good" : "wrong",
          good: !!m.good,
          rating: m.good ? "good" : "wrong",
          session_id: sessionId,
        }).then(() => host({ kind: "agent", e: { type: "tool_end", id: "feedback", isError: !m.good } }));
        break;
      case "auto_listen":
      case "reply_said":
      case "listen_cancel":
      case "ink_cleared":
        break;
      default:
        break;
    }
  }

  function handleEvent(frame) {
    if (!frame || typeof frame !== "object") return;
    const sid = frame.session_id;
    if (sid && sid !== sessionId) return;
    const ev = frame.msg && typeof frame.msg === "object" ? frame.msg : frame;
    if (!ev || typeof ev !== "object") return;
    if (ev.kind === "stop_vetoed") log("gateway -> bridge", ev.kind, ev.gate, ev.reason);
    else if (ev.kind === "user_prompt") log("gateway -> bridge", ev.kind, String(ev.text || "").slice(0, 120));
    else log("gateway -> bridge", ev.kind);
    switch (ev.kind) {
      case "user_prompt":
        startupTurn = String(ev.text || "").startsWith("[Companion startup");
        break;
      case "turn_started":
        turnActive = true;
        resetTurnUi();
        host({ kind: "agent", e: { type: "start" } });
        break;
      case "step_started":
        break;
      case "thinking_delta":
        ensureTurnStarted();
        lastTextAt = nowMs();
        host({ kind: "agent", e: { type: "thinking", text: ev.text || "" } });
        break;
      case "text_delta": {
        ensureTurnStarted();
        const text = ev.text || "";
        if (!text) break;
        lastTextAt = nowMs();
        pushText(text);
        break;
      }
      case "tool_call_started": {
        ensureTurnStarted();
        lastTextAt = nowMs();
        toolCount += 1;
        const args = parsePreview(ev.input_preview);
        const toolName = String(ev.tool || "").toLowerCase();
        if (toolName === "draw") { emitDraw(ev.call_id, args); break; }
        if (toolName === "plan_steps") {
          if (String(ev.call_id || "").startsWith("reminders_") || Array.isArray(args.reminders)) emitRemindersList(args);
          else emitPlanSteps(ev.call_id, args);
          break;
        }
        if (toolName === "computer.guide") { emitGuide(ev.call_id, args); break; }
        if (toolName === "pin_avatar") {
          const x = Number(args.x), y = Number(args.y);
          if (Number.isFinite(x) && Number.isFinite(y)) {
            const origin = (window.Roamie && window.Roamie.origin) || { x: 0, y: 0 };
            host({ kind: "avatar_pin", x: x - (origin.x || 0), y: y - (origin.y || 0) });
          }
          break;
        }
        if (toolName === "about_vikram" || toolName === "about_roamies") break;
        const anim = toolAnim(ev.tool, args, ev.summary || "");
        if (!anim) break;
        host({ kind: "agent", e: { type: "tool", id: ev.call_id || nextId("tool"), anim } });
        break;
      }
      case "tool_call_completed":
        host({ kind: "agent", e: { type: "tool_end", id: ev.call_id, isError: ev.ok === false } });
        break;
      case "tool_call_aborted":
        host({ kind: "agent", e: { type: "tool_end", id: ev.call_id, isError: true } });
        break;
      case "approval_requested": {
        const id = String(ev.request_id || nextId("approval"));
        pendingAsks.set(id, { kind: "approval", requestId: id });
        const prompt = `Allow ${ev.tool || "this action"}?${ev.preview ? ` ${shortText(ev.preview, 120)}` : ""}`;
        host({ kind: "ask", id, prompt, choices: ["Allow", "Deny"] });
        break;
      }
      case "ask_user_requested": {
        const id = String(ev.request_id || nextId("ask"));
        const choices = Array.isArray(ev.choices) ? ev.choices.map(String).slice(0, 6) : [];
        pendingAsks.set(id, { kind: "question", requestId: id, choices });
        const question = String(ev.question || "A question for you");
        if (choices.length === 2) {
          host({ kind: "ask", id, prompt: question, choices });
        } else {
          const prompt = choices.length ? `${question}\n${choices.map((c, i) => `${i + 1}. ${c}`).join("\n")}` : question;
          host({ kind: "ask", id, prompt, bar: true });
        }
        break;
      }
      case "turn_finished": {
        const { kind, reason } = normalizeOutcome(ev);
        flushText();
        const rate = toolCount > 0;
        turnActive = false;
        if (kind === "completed") {
          host({ kind: "agent", e: { type: "done", rate } });
        } else if (startupTurn) {
          host({ kind: "agent", e: { type: "done" } });
        } else {
          const message = kind === "failed" ? (reason || "Something went wrong") : kind === "cancelled" ? "Stopped." : kind === "refused" ? (reason || "I can't do that.") : (reason || "I ran out of budget for this turn.");
          host({ kind: "agent", e: { type: "error", message: humanizeError(message) } });
        }
        break;
      }
      case "error":
        flushText();
        turnActive = false;
        if (startupTurn) {
          host({ kind: "agent", e: { type: "done" } });
        } else {
          host({ kind: "agent", e: { type: "error", message: humanizeError(ev.message || ev.text || "Something went wrong") } });
        }
        break;
      case "entity_activity":
        handleEntityActivity(ev);
        break;
      case "voice":
      case "live":
        host(ev);
        break;
      case "approval_resolved":
      case "ask_user_resolved": {
        const id = String(ev.request_id || "");
        if (id) {
          pendingAsks.delete(id);
          host({ kind: "cancel_ask", id });
        }
        break;
      }
      case "voice_level": {
        const level = clamp(Number(ev.level ?? ev.rms ?? ev.voice_level ?? 0) || 0, 0, 1);
        if (turnActive || nowMs() - lastTextAt < 6000) {
          synth.level = level;
          synth.until = nowMs() + (level > 0.01 ? 450 : 60);
          wrapVoiceOut();
        } else {
          host({ kind: "voice", type: "level", v: level });
        }
        break;
      }
      case "voice_transcript":
      case "stt_partial":
      case "stt_final":
      case "transcript": {
        const text = ev.text || ev.transcript || "";
        if (!text) break;
        host({ kind: "voice", type: ev.kind === "stt_partial" ? "partial" : "final", text });
        break;
      }
      case "companion_say":
      case "focus_nudge": {
        const text = String(ev.text || "");
        if (text) host({ kind: "say", text, mood: ev.mood || "remind" });
        break;
      }
      case "reminder_due": {
        const text = String(ev.text || ev.label || "Reminder");
        host({ kind: "say", text: `Reminder: ${text}`, mood: "remind" });
        break;
      }
      case "pet_frame":
        break;
      default:
        break;
    }
  }

  let sseAbort = null;
  let sseRetry = 0;
  async function connectEvents() {
    if (sseAbort) return;
    const ctrl = new AbortController();
    sseAbort = ctrl;
    const url = `${gatewayBase}/v2/events?session_id=${encodeURIComponent(sessionId)}`;
    try {
      const resp = await fetch(url, {
        headers: authHeaders({ Accept: "text/event-stream" }),
        signal: ctrl.signal,
      });
      if (!resp.ok || !resp.body) {
        throw new Error(`events HTTP ${resp.status}`);
      }
      sseRetry = 0;
      const reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buf = "";
      let dataLines = [];
      const flush = () => {
        if (!dataLines.length) return;
        const raw = dataLines.join("\n");
        dataLines = [];
        try { handleEvent(JSON.parse(raw)); } catch (e) { log("bad SSE frame", e); }
      };
      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        let idx;
        while ((idx = buf.indexOf("\n")) >= 0) {
          const line = buf.slice(0, idx).replace(/\r$/, "");
          buf = buf.slice(idx + 1);
          if (line === "") { flush(); continue; }
          if (line.startsWith("data:")) dataLines.push(line.slice(5).replace(/^ /, ""));
        }
      }
    } catch (e) {
      if (!(e && e.name === "AbortError")) log("SSE failed", e);
    }
    if (sseAbort === ctrl) sseAbort = null;
    sseRetry = Math.min(sseRetry + 1, 5);
    setTimeout(connectEvents, sseRetry === 1 ? 1500 : Math.min(1500 * sseRetry, 8000));
  }

  function openLocalAsk() {
    host({ kind: "ask", id: LOCAL_ASK_ID, prompt: "Ask Vikram anything...", placeholder: "Ask Vikram anything...", bar: true });
  }

  function installAskTriggers() {
    window.addEventListener("dblclick", (e) => {
      const t = e.target;
      if (t && t.closest && t.closest("input, textarea, button, a, [contenteditable='true']")) return;
      openLocalAsk();
    }, true);
    window.addEventListener("keydown", (e) => {
      if (e.key === " " && (e.ctrlKey || e.metaKey || e.altKey) && !e.repeat) {
        e.preventDefault();
        openLocalAsk();
      }
    }, true);
    window.addEventListener("contextmenu", (e) => {
      const t = e.target;
      if (t && t.closest && t.closest("input, textarea, [contenteditable='true']")) return;
      e.preventDefault();
      postBridge({
        type: "open_settings",
        settings: {
          look: settings.look,
          size: settings.size,
          mode: settings.mode,
          sound: !!settings.sound,
          keep_replies: !!settings.keep_replies,
          notch: !!settings.notch,
        },
      });
    }, true);
  }

  setTimeout(() => { wrapVoiceOut(); installAskTriggers(); }, 0);

  window.VikramBridge = {
    onSidecarMessage,
    host,
    handleEvent,
    settings,
    applySetting,
    internals: { toolAnim, normalizeOutcome, approvalDecision, parsePreview, emitDraw, emitPlanSteps, emitGuide, emitRemindersList, handleEntityActivity, humanizeError, buildDrawMarks, flowMark },
  };
})();
