(() => {
  "use strict";

  // ---------------------------------------------------------------- bridge
  const post = (msg) => {
    try {
      window.webkit.messageHandlers.loom.postMessage(JSON.stringify(msg));
    } catch (e) {
      console.error("loom bridge unavailable", e);
    }
  };

  // ---------------------------------------------------------------- looks
  const LOOKS = {
    weft:      { ice: "#e6fffa", mint: "#78ffe2", teal: "#28c4b8", deep: "#0e5c60", dark: "#061618", accent: "#78ffe2", text: "#d7f7f1", muted: "#7fa6a2", panel: "rgba(8,18,19,0.985)", panelAlt: "rgba(12,26,28,0.985)", edge: "rgba(120,255,226,0.20)", positive: "#78ffe2", negative: "#ff8a7a" },
    kiln:      { ice: "#fff3e0", mint: "#ffb26b", teal: "#e06d2f", deep: "#7a2e0d", dark: "#1a0c06", accent: "#ffb26b", text: "#fbe6d2", muted: "#b58f78", panel: "rgba(24,12,7,0.985)", panelAlt: "rgba(34,17,10,0.985)", edge: "rgba(255,178,107,0.22)", positive: "#ffb26b", negative: "#ff6b6b" },
    orchard:   { ice: "#fff0fa", mint: "#ff9edb", teal: "#d94fa8", deep: "#6e1d55", dark: "#1c0816", accent: "#ff9edb", text: "#fbe0f1", muted: "#b88aa9", panel: "rgba(25,8,20,0.985)", panelAlt: "rgba(36,12,29,0.985)", edge: "rgba(255,158,219,0.22)", positive: "#ff9edb", negative: "#ff7a8a" },
    dusk:      { ice: "#eef2ff", mint: "#9bb0ff", teal: "#5c6cf0", deep: "#2b2f8a", dark: "#0b0d24", accent: "#9bb0ff", text: "#dee4ff", muted: "#8b95c4", panel: "rgba(10,12,30,0.985)", panelAlt: "rgba(16,19,44,0.985)", edge: "rgba(155,176,255,0.22)", positive: "#9bb0ff", negative: "#ff8a9a" },
    carbon:    { ice: "#f4fbff", mint: "#c7e3f0", teal: "#7fa6bd", deep: "#3c5566", dark: "#0a1116", accent: "#c7e3f0", text: "#e2eef5", muted: "#8ea3b0", panel: "rgba(10,16,20,0.985)", panelAlt: "rgba(16,26,32,0.985)", edge: "rgba(199,227,240,0.20)", positive: "#c7e3f0", negative: "#ff8a7a" },
    newsprint: { ice: "#fffbe6", mint: "#ffe08a", teal: "#d9a521", deep: "#7a5a10", dark: "#181204", accent: "#ffe08a", text: "#f7efce", muted: "#b3a476", panel: "rgba(22,17,5,0.985)", panelAlt: "rgba(32,25,9,0.985)", edge: "rgba(255,224,138,0.22)", positive: "#ffe08a", negative: "#ff7a6a" },
  };

  const MODE_LABELS = { docked: "Dock", float: "Cursor", rail: "HUD rail", paired: "Paired" };
  const MOOD_KEYS = { neutral: "rest", listening: "listen", thinking: "think", speaking: "talk", happy: "happy", concerned: "concerned", attention: "attention" };

  function hexA(hex, alpha) {
    const h = String(hex || "#061618").replace("#", "");
    const n = parseInt(h.length === 3 ? h.split("").map((c) => c + c).join("") : h, 16);
    if (Number.isNaN(n)) return `rgba(6,22,24,${alpha})`;
    return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${alpha})`;
  }

  function applyLook(look) {
    const p = LOOKS[look] || LOOKS.weft;
    const root = document.documentElement.style;
    for (const key of ["ice", "mint", "teal", "deep", "dark", "accent", "text", "muted", "positive", "negative"]) {
      root.setProperty("--" + key, p[key]);
    }
    root.setProperty("--panel", p.panel);
    root.setProperty("--panel-alt", p.panelAlt);
    root.setProperty("--edge", p.edge);
    root.setProperty("--orb-disc-1", hexA(p.dark, 0.95));
    root.setProperty("--orb-disc-2", hexA(p.dark, 0.78));
    root.setProperty("--orb-disc-0", hexA(p.dark, 0));
  }

  // ---------------------------------------------------------------- DOM refs
  const $ = (id) => document.getElementById(id);
  const cluster = $("cluster");
  const cloth = $("cloth"), clothStatus = $("cloth-status"), clothBody = $("cloth-body");
  const cardsEl = $("cards");
  const shuttle = $("shuttle"), shuttleInput = $("shuttle-input"), shuttleSend = $("shuttle-send"), shuttleError = $("shuttle-error");
  const indexEl = $("index"), indexDetail = $("index-detail"), indexPermValue = $("index-perm-value"), indexPermError = $("index-perm-error");
  const indexAvatarValue = $("index-avatar-value"), indexLookValue = $("index-look-value"), indexModeValue = $("index-mode-value"), indexFormValue = $("index-form-value");
  const indexStopRow = $("index-stop-row");
  const rail = $("rail"), orbBtn = $("orb-btn"), orbCanvas = $("orb"), moodEl = $("mood"), connChip = $("conn-chip"), permChip = $("perm-chip"), menuBtn = $("menu-btn");
  const stage = $("stage"), orbBigBtn = $("orb-big-btn"), orbBigCanvas = $("orb-big"), moodBig = $("mood-big"), stageStatus = $("stage-status"), connText = $("conn-text"), menuBig = $("menu-big");

  let state = null;
  let lastCardsSig = "";
  let lastSize = { w: 0, h: 0 };
  let lastFocusKey = "";
  let lastHostShuttleText = "";
  let wasShuttleOpen = false;
  let userEditingShuttle = false;
  let moodSince = performance.now();

  // ---------------------------------------------------------------- state render
  function update(next) {
    if (!next || typeof next !== "object") return;
    const prevMood = state && state.mood_key;
    state = next;
    if (prevMood !== state.mood_key) moodSince = performance.now();
    applyLook(state.look);

    const wide = !!(state.cloth_visible || state.shuttle_open || (state.cards && state.cards.length) || state.index_open);
    cluster.className = "mode-" + (state.mode || "docked") + (wide ? " wide" : "");
    cluster.style.width = (state.mode === "rail" ? 360 : (wide ? 420 : 210)) + "px";
    const viewportH = state.viewport && state.viewport.h ? Number(state.viewport.h) : 0;
    const maxH = viewportH > 0 ? Math.max(160, Math.floor(viewportH - (state.mode === "rail" ? 24 : 44))) : 0;
    cluster.style.maxHeight = maxH ? maxH + "px" : "";

    // stage (default presence in docked / cursor / paired modes)
    moodBig.textContent = state.mood || "REST";
    connText.textContent = state.connection.label;
    stageStatus.className = state.connection.role || "muted";

    // HUD rail
    moodEl.textContent = state.mood || "REST";
    connChip.textContent = state.connection.label;
    connChip.className = "chip " + (state.connection.role || "muted");
    permChip.textContent = state.permissions.label;
    const permNeg = state.permissions.disabled || !!state.permissions.row_error;
    permChip.className = "chip " + (permNeg ? "negative" : state.permissions.loading ? "muted" : "text");
    permChip.style.color = permNeg ? "var(--negative)" : state.permissions.loading ? "var(--muted)" : "var(--text)";

    // cloth
    cloth.classList.toggle("hidden", !state.cloth_visible);
    if (state.cloth_visible) {
      clothStatus.textContent = state.cloth_status;
      const blank = !state.caption || !state.caption.trim();
      const placeholder = blank && (state.streaming || state.turn_active);
      clothBody.textContent = blank ? (placeholder ? "…" : "") : state.caption;
      clothBody.classList.toggle("placeholder", placeholder);
      clothBody.classList.toggle("streaming", !!state.streaming);
    }

    // shuttle
    shuttle.classList.toggle("hidden", !state.shuttle_open);
    if (state.shuttle_open) {
      const hostText = state.shuttle_text || "";
      if (!wasShuttleOpen) {
        lastHostShuttleText = hostText;
        shuttleInput.value = hostText;
        userEditingShuttle = false;
      } else if (hostText !== lastHostShuttleText) {
        lastHostShuttleText = hostText;
        shuttleInput.value = hostText;
        userEditingShuttle = false;
      }
      autoGrow(shuttleInput);
      const stop = !!state.turn_active;
      const blank = !shuttleInput.value.trim();
      shuttleSend.textContent = stop ? "Stop" : "Send";
      shuttleSend.className = "btn " + (stop ? "danger" : blank ? "disabled" : "primary");
    } else {
      lastHostShuttleText = "";
      userEditingShuttle = false;
    }
    wasShuttleOpen = !!state.shuttle_open;
    shuttleError.textContent = state.shuttle_error || "";
    shuttleError.classList.toggle("hidden", !state.shuttle_error);

    // index
    indexEl.classList.toggle("hidden", !state.index_open);
    if (state.index_open) {
      const d = state.connection.detail || "";
      indexDetail.textContent = d;
      indexDetail.className = d ? (state.connection.detail_role === "negative" ? "negative" : "") : "hidden";
      indexStopRow.classList.toggle("dim", !state.turn_active);
      const pv = state.permissions.row_value;
      indexPermValue.textContent = pv;
      indexPermValue.className = "value" + (permNeg ? " negative" : "");
      indexPermError.textContent = state.permissions.row_error || "";
      indexPermError.classList.toggle("hidden", !state.permissions.row_error);
      indexAvatarValue.textContent = state.avatar_label || state.avatar || "Hybrid Core";
      indexLookValue.textContent = state.look;
      indexModeValue.textContent = MODE_LABELS[state.mode] || state.mode;
      indexFormValue.textContent = state.form;
    }

    // cards (structural rebuild only when the serialized cards change)
    const cards = state.cards || [];
    const sig = JSON.stringify(cards);
    if (sig !== lastCardsSig) {
      lastCardsSig = sig;
      rebuildCards(cards);
    }

    // focus handling
    const fk = state.focus ? (state.focus.kind + ":" + (state.focus.id || "")) : "none";
    if (state.shuttle_open && state.focus && state.focus.kind === "shuttle" && fk !== lastFocusKey) {
      shuttleInput.focus({ preventScroll: true });
    }
    if (state.focus && state.focus.kind === "card") {
      const inp = cardsEl.querySelector(`[data-answer-id="${CSS.escape(state.focus.id || "")}"]`);
      if (inp && fk !== lastFocusKey) inp.focus({ preventScroll: true });
    }
    lastFocusKey = fk;

    requestAnimationFrame(reportSize);
  }

  function autoGrow(el) {
    el.style.height = "auto";
    el.style.height = Math.min(120, Math.max(32, el.scrollHeight)) + "px";
  }

  function reportSize() {
    const r = cluster.getBoundingClientRect();
    const w = Math.max(1, Math.ceil(r.width));
    const h = Math.max(1, Math.ceil(r.height));
    if (Math.abs(w - lastSize.w) > 0.5 || Math.abs(h - lastSize.h) > 0.5) {
      lastSize = { w, h };
      post({ type: "size", w, h });
    }
  }

  // ---------------------------------------------------------------- cards
  const esc = (s) => String(s == null ? "" : s);

  function rebuildCards(cards) {
    const active = document.activeElement;
    const activeAnswerId = active && active.dataset ? active.dataset.answerId : null;
    const activeValue = activeAnswerId ? active.value : null;
    cardsEl.innerHTML = "";
    for (const c of cards) {
      const el = document.createElement("div");
      el.className = "swatch card";
      el.dataset.requestId = c.request_id;
      if (c.kind === "approval") {
        const eyebrow = document.createElement("div");
        eyebrow.className = "eyebrow";
        eyebrow.textContent = "APPROVAL";
        const tool = document.createElement("div");
        tool.className = "card-title";
        tool.textContent = esc(c.tool);
        el.append(eyebrow, tool);
        if (c.preview && c.preview.trim()) {
          const pv = document.createElement("div");
          pv.className = "card-text";
          pv.textContent = c.preview;
          el.append(pv);
        }
        const actions = document.createElement("div");
        actions.className = "card-actions";
        const allow = document.createElement("button");
        allow.type = "button";
        const deny = document.createElement("button");
        deny.type = "button";
        const busy = c.busy;
        allow.textContent = busy === "allow" ? "Approving…" : "Allow once";
        deny.textContent = busy === "deny" ? "Denying…" : "Deny";
        if (busy) {
          allow.className = "btn disabled"; deny.className = "btn disabled";
          allow.disabled = true; deny.disabled = true;
        } else {
          allow.className = "btn primary"; deny.className = "btn danger";
        }
        allow.addEventListener("click", () => post({ type: "click", target: { approval_allow: c.request_id } }));
        deny.addEventListener("click", () => post({ type: "click", target: { approval_deny: c.request_id } }));
        actions.append(allow, deny);
        el.append(actions);
        if (c.error) {
          const er = document.createElement("div");
          er.className = "card-error"; er.textContent = c.error; el.append(er);
        }
      } else if (c.kind === "question") {
        const eyebrow = document.createElement("div");
        eyebrow.className = "eyebrow"; eyebrow.textContent = "QUESTION";
        const q = document.createElement("div");
        q.className = "card-question"; q.textContent = esc(c.question);
        el.append(eyebrow, q);
        const busy = c.busy;
        if (c.choices && c.choices.length) {
          const choices = document.createElement("div");
          choices.className = "card-choices";
          c.choices.forEach((choice, i) => {
            const b = document.createElement("button");
            b.type = "button"; b.className = "btn choice secondary";
            b.textContent = choice;
            if (busy) { b.disabled = true; b.classList.add("disabled"); }
            b.addEventListener("click", () => post({ type: "click", target: { question_choice: { request_id: c.request_id, index: i } } }));
            choices.append(b);
          });
          el.append(choices);
        }
        const row = document.createElement("div");
        row.className = "card-answer-row";
        const inp = document.createElement("input");
        inp.type = "text"; inp.className = "text-input"; inp.placeholder = "Type your answer…";
        inp.dataset.answerId = c.request_id;
        inp.value = (activeAnswerId === c.request_id && activeValue != null) ? activeValue : (c.answer || "");
        inp.disabled = !!busy;
        inp.addEventListener("focus", () => post({ type: "click", target: { question_input: c.request_id } }));
        inp.addEventListener("keydown", (e) => {
          if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); sendAnswer(c.request_id, inp.value); }
        });
        const send = document.createElement("button");
        send.type = "button";
        send.textContent = busy ? "Sending…" : "Send";
        send.className = "btn " + (busy ? "disabled" : "primary");
        send.disabled = !!busy;
        send.addEventListener("click", () => sendAnswer(c.request_id, inp.value));
        row.append(inp, send);
        el.append(row);
        if (c.error) {
          const er = document.createElement("div");
          er.className = "card-error"; er.textContent = c.error; el.append(er);
        }
      } else {
        const title = esc(c.title || "");
        const eyebrow = document.createElement("div");
        eyebrow.className = "eyebrow" + (title.toUpperCase() === "ERROR" ? " negative" : "");
        eyebrow.textContent = title || "NOTICE";
        el.append(eyebrow);
        if (c.text && c.text.trim()) {
          const t = document.createElement("div");
          t.className = "card-text strong"; t.textContent = c.text; el.append(t);
        }
        const actions = document.createElement("div");
        actions.className = "card-actions";
        const dismiss = document.createElement("button");
        dismiss.type = "button"; dismiss.className = "btn secondary"; dismiss.textContent = "Dismiss";
        dismiss.addEventListener("click", () => post({ type: "click", target: { card_dismiss: c.request_id } }));
        actions.append(dismiss);
        el.append(actions);
      }
      cardsEl.append(el);
    }
    if (activeAnswerId) {
      const inp = cardsEl.querySelector(`[data-answer-id="${CSS.escape(activeAnswerId)}"]`);
      if (inp) { inp.focus({ preventScroll: true }); const n = inp.value.length; inp.setSelectionRange(n, n); }
    }
  }

  function sendAnswer(requestId, text) {
    post({ type: "answer", request_id: requestId, text: text || "" });
  }

  // ---------------------------------------------------------------- orb buttons + drag
  function bindOrb(btn) {
    btn.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      post({ type: "click", target: "menu" });
    });

    btn.addEventListener("click", () => {
      // In float (cursor) mode the pointerup handler emits the click itself so drags never toggle.
      if (state && state.mode === "float") return;
      post({ type: "click", target: "presence" });
    });

    let dragging = false, moved = false, dist = 0, lastX = 0, lastY = 0;
    btn.addEventListener("pointerdown", (e) => {
      if (!state || state.mode !== "float" || e.button !== 0) return;
      dragging = true; moved = false; dist = 0;
      lastX = e.screenX; lastY = e.screenY;
      try { btn.setPointerCapture(e.pointerId); } catch (_) {}
      post({ type: "drag_start" });
      e.preventDefault();
    });
    btn.addEventListener("pointermove", (e) => {
      if (!dragging) return;
      let dx = e.screenX - lastX;
      let dy = e.screenY - lastY;
      if (!dx && !dy) {
        // Fall back to coalesced movement when screen coordinates are unavailable.
        dx = e.movementX || 0;
        dy = e.movementY || 0;
      }
      lastX = e.screenX; lastY = e.screenY;
      if (!dx && !dy) return;
      dist += Math.abs(dx) + Math.abs(dy);
      if (dist > 3) moved = true;
      post({ type: "drag", dx, dy });
    });
    const endDrag = (e) => {
      if (!dragging) return;
      dragging = false;
      try { btn.releasePointerCapture(e.pointerId); } catch (_) {}
      post({ type: "drag_end" });
      if (!moved && e.type === "pointerup") post({ type: "click", target: "presence" });
    };
    btn.addEventListener("pointerup", endDrag);
    btn.addEventListener("pointercancel", endDrag);
  }
  bindOrb(orbBtn);
  bindOrb(orbBigBtn);

  document.addEventListener("click", (e) => {
    const t = e.target.closest("[data-target]");
    if (!t) return;
    post({ type: "click", target: t.dataset.target });
  });

  // ---------------------------------------------------------------- shuttle input
  function submitShuttle() {
    if (!state) return;
    if (state.turn_active) {
      post({ type: "click", target: "send_or_stop" });
      return;
    }
    const text = shuttleInput.value;
    if (text.trim()) {
      shuttleInput.value = "";
      userEditingShuttle = false;
      autoGrow(shuttleInput);
    }
    post({ type: "send", text });
  }

  shuttleSend.addEventListener("click", submitShuttle);
  shuttleInput.addEventListener("input", () => { userEditingShuttle = true; autoGrow(shuttleInput); updateSendButton(); });
  shuttleInput.addEventListener("focus", () => { post({ type: "click", target: "shuttle_input" }); });
  shuttleInput.addEventListener("blur", () => { userEditingShuttle = false; });
  shuttleInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      if (state && !state.turn_active) submitShuttle();
    }
  });

  function updateSendButton() {
    if (!state || !state.shuttle_open) return;
    const stop = !!state.turn_active;
    const blank = !shuttleInput.value.trim();
    shuttleSend.textContent = stop ? "Stop" : "Send";
    shuttleSend.className = "btn " + (stop ? "danger" : blank ? "disabled" : "primary");
  }

  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") post({ type: "key", key: "escape" });
  });

  // ---------------------------------------------------------------- orb renderer loop
  const orbCtx = orbCanvas.getContext("2d");
  const orbBigCtx = orbBigCanvas.getContext("2d");
  const TAU = Math.PI * 2;
  const clamp = (v, a, b) => Math.max(a, Math.min(b, v));
  let pointer = { x: 0, y: 0 };

  document.addEventListener("pointermove", (e) => {
    pointer.x = clamp((e.clientX / Math.max(1, innerWidth)) * 2 - 1, -1, 1);
    pointer.y = clamp((e.clientY / Math.max(1, innerHeight)) * 2 - 1, -1, 1);
  });

  function frameFor(t, dt, st) {
    const p = LOOKS[st.look] || LOOKS.weft;
    const moodKey = st.mood_key || "neutral";
    const mood = MOOD_KEYS[moodKey] || "rest";
    const lvl = clamp(st.voice_level || st.level || 0, 0, 1);
    const offline = !!(st.connection && st.connection.offline);
    const fatal = !!(st.connection && st.connection.fatal);
    let energy = 0.14;
    if (mood === "listen") energy = 0.28 + lvl * 0.50 + 0.06 * Math.sin(t * 3.1);
    else if (mood === "think") energy = 0.25 + 0.05 * Math.sin(t * 5);
    else if (mood === "talk") energy = 0.42 + lvl * 0.50 + 0.07 * Math.sin(t * 13);
    else if (mood === "happy") energy = 0.62;
    else if (mood === "concerned") energy = 0.36;
    else if (mood === "attention") energy = 0.45;
    if (offline || fatal) energy *= 0.35;
    return {
      size: 0,
      t,
      dt,
      energy: clamp(energy, 0, 1),
      mood,
      moodKey,
      palette: {
        ice: p.ice, mint: p.mint, teal: p.teal, deep: p.deep, dark: p.dark,
        accent: p.accent, text: p.text, muted: p.muted, positive: p.positive, negative: p.negative,
      },
      pointer,
      offline,
      fatal,
      sinceMood: (performance.now() - moodSince) / 1000,
    };
  }

  function drawFallback(ctx, f) {
    const K = window.LoomOrbKit;
    if (!K) return;
    const R = f.size * 0.40;
    K.glow(ctx, 0, 0, R * 2.2, f.palette.teal, 0.32);
    ctx.fillStyle = f.palette.dark;
    ctx.beginPath(); ctx.arc(0, 0, R, 0, TAU); ctx.fill();
    ctx.strokeStyle = K.rgba(f.palette.mint, 0.8);
    ctx.lineWidth = Math.max(1, R * 0.06);
    ctx.beginPath(); ctx.arc(0, 0, R * 0.92, 0, TAU); ctx.stroke();
    K.glow(ctx, 0, 0, R * 1.4, f.palette.ice, 0.25 + 0.35 * f.energy);
    ctx.fillStyle = f.palette.ice;
    ctx.beginPath(); ctx.arc(0, 0, R * (0.24 + 0.10 * f.energy), 0, TAU); ctx.fill();
  }

  function drawOrb(canvas, ctx, cssSize, f, st) {
    if (!st) return;
    // Cap the backing store at 1.5x: plenty for a glowing orb and ~4x cheaper on hi-DPI.
    const dpr = Math.min(1.5, Math.max(1, window.devicePixelRatio || 1));
    const px = Math.max(1, Math.round(cssSize * dpr));
    if (canvas.width !== px || canvas.height !== px) {
      canvas.width = px;
      canvas.height = px;
    }
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.clearRect(0, 0, px, px);
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.save();
    ctx.translate(cssSize / 2, cssSize / 2);
    const frame = Object.assign({}, f, { size: cssSize });
    const registry = window.LoomOrbs || {};
    const renderer = registry[st.avatar] || registry["hybrid-core"];
    try {
      if (renderer && typeof renderer.draw === "function") renderer.draw(ctx, frame);
      else drawFallback(ctx, frame);
    } catch (err) {
      console.error("orb render failed", st.avatar, err);
      drawFallback(ctx, frame);
    }
    ctx.restore();
    ctx.setTransform(1, 0, 0, 1, 0, 0);
  }

  let start = performance.now();
  let lastFrame = start;
  function frame(now) {
    const t = (now - start) / 1000;
    const dt = Math.min(0.1, Math.max(0, (now - lastFrame) / 1000));
    lastFrame = now;
    if (state) {
      const f = frameFor(t, dt, state);
      if (state.mode === "rail") drawOrb(orbCanvas, orbCtx, 44, f, state);
      else drawOrb(orbBigCanvas, orbBigCtx, orbBigCanvas.clientWidth || 136, f, state);
    }
    requestAnimationFrame(frame);
  }
  requestAnimationFrame(frame);

  // ---------------------------------------------------------------- boot
  window.Loom = { update };
  post({ type: "ready" });
})();
