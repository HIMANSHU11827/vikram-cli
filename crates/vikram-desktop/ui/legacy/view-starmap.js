(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { data: null, loading: false, error: "", zoom: 1 };
  const BASE_W = 860;
  const BASE_H = 520;
  const ROUTE_BY_TYPE = {
    bot: "profiles",
    skill: "library",
    roster: "agents",
    memory: "learning"
  };

  function ensureStyles() {
    if (document.getElementById("vk-starmap-style")) return;
    const style = document.createElement("style");
    style.id = "vk-starmap-style";
    style.textContent =
      ".starmap-wrap{position:relative}" +
      ".vk-starmap-controls{position:absolute;top:10px;right:10px;display:inline-flex;align-items:center;gap:4px;padding:4px;border-radius:10px;border:1px solid var(--line,rgba(255,255,255,.12));background:rgba(13,17,24,.82);backdrop-filter:blur(6px);z-index:2}" +
      ".vk-starmap-zoom-label{font-size:11px;min-width:38px;text-align:center;opacity:.8;font-variant-numeric:tabular-nums}" +
      ".vk-starmap-node-link{cursor:pointer}" +
      ".vk-starmap-node-link circle{transition:fill-opacity .15s ease,stroke-width .15s ease}" +
      ".vk-starmap-node-link:hover circle{fill-opacity:1;stroke:#ffffff;stroke-width:1.5}" +
      ".vk-starmap-node-link:hover text{fill:#ffffff}";
    document.head.appendChild(style);
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (S.data && !force) { vk.refreshView(); return; }
    S.loading = true;
    S.error = "";
    vk.refreshView();
    try {
      const [caps, bots, memory, rosters] = await Promise.all([
        vk.invoke("capabilities").catch(function () { return { skills: [], tools: [], mcp: [] }; }),
        vk.invoke("list_bots").catch(function () { return []; }),
        vk.invoke("memory_list").catch(function () { return []; }),
        vk.invoke("hive_rosters").catch(function () { return []; })
      ]);
      S.data = {
        caps: caps,
        bots: Array.isArray(bots) ? bots : [],
        memory: Array.isArray(memory) ? memory : [],
        rosters: Array.isArray(rosters) ? rosters : []
      };
    } catch (e) {
      S.error = vk.errorText(e);
      S.data = S.data || {};
    }
    S.loading = false;
    if (vk.state.view === "starmap") vk.refreshView();
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
  }

  function applyZoom(svg, zoomLabel) {
    const z = S.zoom;
    const w = BASE_W / z;
    const h = BASE_H / z;
    const x = (BASE_W - w) / 2;
    const y = (BASE_H - h) / 2;
    svg.setAttribute("viewBox", x.toFixed(1) + " " + y.toFixed(1) + " " + w.toFixed(1) + " " + h.toFixed(1));
    if (zoomLabel) zoomLabel.textContent = Math.round(z * 100) + "%";
  }

  function setZoom(next, svg, zoomLabel) {
    S.zoom = Math.max(0.5, Math.min(2.5, Math.round(next * 100) / 100));
    applyZoom(svg, zoomLabel);
  }

  function build(vk) {
    ensureStyles();
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) { root.appendChild(K.loadingState("Loading starmap…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Starmap load issue", S.error));

    const d = S.data || {};
    const caps = d.caps || {};
    const skills = (caps.skills || []).slice(0, 24);
    const tools = (caps.tools || []).slice(0, 18);
    const bots = (d.bots || []).slice(0, 16);
    const mem = (d.memory || []).slice(0, 16);
    const rosters = (d.rosters || []).slice(0, 12);

    const nodes = [];
    function add(type, label, x, y, color) {
      nodes.push({ type: type, label: label, x: x, y: y, color: color });
    }
    add("core", "Vikram", 420, 260, "#8eb0ff");
    skills.forEach(function (s, i) { const a = (i / Math.max(1, skills.length)) * Math.PI * 2; add("skill", s.name, 420 + Math.cos(a) * 240, 260 + Math.sin(a) * 170, "#7bd88f"); });
    tools.forEach(function (t, i) { const a = (i / Math.max(1, tools.length)) * Math.PI * 2; add("tool", t.name, 420 + Math.cos(a) * 120, 260 + Math.sin(a) * 90, "#f2cc60"); });
    bots.forEach(function (b, i) { const a = (i / Math.max(1, bots.length)) * Math.PI * 2; add("bot", b.name || b.id, 120 + Math.cos(a) * 70, 120 + Math.sin(a) * 50, "#ff8a8a"); });
    mem.forEach(function (m, i) { const a = (i / Math.max(1, mem.length)) * Math.PI * 2; add("memory", m.key || "memory", 740 + Math.cos(a) * 80, 120 + Math.sin(a) * 55, "#a78bfa"); });
    rosters.forEach(function (r, i) { const a = (i / Math.max(1, rosters.length)) * Math.PI * 2; add("roster", r.name || r.id, 740 + Math.cos(a) * 70, 420 + Math.sin(a) * 50, "#6ee7d8"); });

    const wrap = K.makeNode("div", "starmap-wrap");
    const svgNS = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(svgNS, "svg");
    svg.setAttribute("class", "starmap-svg");

    const zoomLabel = K.makeNode("span", "vk-starmap-zoom-label", Math.round(S.zoom * 100) + "%");
    applyZoom(svg, zoomLabel);

    const controls = K.makeNode("div", "vk-starmap-controls");
    controls.appendChild(K.button("-", { small: true, title: "Zoom out", onClick: function () { setZoom(S.zoom - 0.25, svg, zoomLabel); } }));
    controls.appendChild(zoomLabel);
    controls.appendChild(K.button("+", { small: true, title: "Zoom in", onClick: function () { setZoom(S.zoom + 0.25, svg, zoomLabel); } }));
    controls.appendChild(K.button("Reset", { small: true, title: "Reset zoom", onClick: function () { setZoom(1, svg, zoomLabel); } }));
    wrap.appendChild(controls);

    function line(x1, y1, x2, y2, stroke, op) {
      const l = document.createElementNS(svgNS, "line");
      l.setAttribute("x1", x1);
      l.setAttribute("y1", y1);
      l.setAttribute("x2", x2);
      l.setAttribute("y2", y2);
      l.setAttribute("stroke", stroke);
      l.setAttribute("stroke-opacity", op || "0.25");
      l.setAttribute("stroke-width", "1");
      svg.appendChild(l);
    }

    nodes.forEach(function (n) {
      if (n.type !== "core") line(420, 260, n.x, n.y, n.color, 0.18);
    });

    nodes.forEach(function (n) {
      const g = document.createElementNS(svgNS, "g");
      const targetView = ROUTE_BY_TYPE[n.type];
      if (targetView) {
        g.setAttribute("class", "vk-starmap-node-link");
        g.setAttribute("role", "button");
        g.setAttribute("tabindex", "0");
        const title = document.createElementNS(svgNS, "title");
        title.textContent = String(n.label || n.type) + " — Open " + targetView;
        g.appendChild(title);
        g.addEventListener("click", function () { vk.setView(targetView); });
        g.addEventListener("keydown", function (e) {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            vk.setView(targetView);
          }
        });
      }

      const c = document.createElementNS(svgNS, "circle");
      c.setAttribute("cx", n.x);
      c.setAttribute("cy", n.y);
      c.setAttribute("r", n.type === "core" ? 22 : (n.type === "tool" ? 7 : 9));
      c.setAttribute("fill", n.color);
      c.setAttribute("fill-opacity", n.type === "core" ? "0.95" : "0.75");
      g.appendChild(c);

      const t = document.createElementNS(svgNS, "text");
      t.setAttribute("x", n.x + (n.type === "core" ? 0 : 12));
      t.setAttribute("y", n.y + 4);
      t.setAttribute("fill", "#d7dcf0");
      t.setAttribute("font-size", n.type === "core" ? "13" : "9");
      if (n.type === "core") t.setAttribute("text-anchor", "middle");
      t.textContent = String(n.label || "").slice(0, 24);
      g.appendChild(t);
      svg.appendChild(g);
    });

    wrap.appendChild(svg);
    root.appendChild(wrap);

    const legend = K.makeNode("div", "starmap-legend");
    [["core", "#8eb0ff"], ["skill", "#7bd88f"], ["tool", "#f2cc60"], ["bot", "#ff8a8a"], ["memory", "#a78bfa"], ["roster", "#6ee7d8"]].forEach(function (it) {
      const item = K.makeNode("span", "legend-item");
      const dot = K.makeNode("span", "legend-dot");
      dot.style.background = it[1];
      item.appendChild(dot);
      item.appendChild(document.createTextNode(it[0]));
      legend.appendChild(item);
    });
    root.appendChild(legend);

    root.appendChild(K.banner("info", "Starmap", "Generated from live runtime objects (skills, tools, bots, memory, rosters). Click any bot, skill, roster, or memory node to jump to its view."));
    return root;
  }

  window.VK_MODULES.starmap = {
    icon: "orbit",
    title: "Starmap",
    sub: "Visual map of runtime objects connected to Vikram.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
