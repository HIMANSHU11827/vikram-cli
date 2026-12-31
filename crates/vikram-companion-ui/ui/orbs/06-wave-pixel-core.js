(function () {
  "use strict";

  const K = window.LoomOrbKit;
  const TAU = K.TAU, clamp = K.clamp, rgba = K.rgba, mix = K.mix, glow = K.glow;

  const DEFAULT_PALETTE = {
    ice: "#c8fff4", mint: "#8cf5d6", teal: "#2bc4c9", deep: "#0b2636", dark: "#041019",
    accent: "#ffcf70", text: "#eefcff", muted: "#7f9ba6", positive: "#6ff0b0", negative: "#ff6b7a"
  };
  const MOODS = {
    rest:      { flow: 1.00, pulse: 0.20, hz: 0.55, halo: 0.58, wave: 0.04, flare: 0.00, bead: 0.00 },
    listen:    { flow: 0.52, pulse: 0.12, hz: 0.34, halo: 0.48, wave: 0.00, flare: 0.00, bead: 0.00 },
    think:     { flow: 2.15, pulse: 0.20, hz: 1.30, halo: 0.64, wave: 0.04, flare: 0.00, bead: 0.00 },
    talk:      { flow: 1.60, pulse: 0.44, hz: 2.45, halo: 0.84, wave: 0.18, flare: 0.00, bead: 0.00 },
    happy:     { flow: 1.35, pulse: 0.24, hz: 1.65, halo: 0.96, wave: 0.08, flare: 0.82, bead: 0.00 },
    concerned: { flow: 0.60, pulse: 0.16, hz: 0.90, halo: 0.42, wave: 0.02, flare: 0.00, bead: 0.00 },
    attention: { flow: 0.90, pulse: 0.18, hz: 1.10, halo: 0.74, wave: 0.03, flare: 0.26, bead: 1.00 }
  };

  // Two pixel ribbons weave across the orb. Ribbon 0 flows right, ribbon 1 flows left.
  const COLS = 30, ROWS = 2, L_FRAC = 0.425, AMP_FRAC = 0.132;
  const K0 = 7.2, K1 = 8.4, PH0 = 0.55, PH1 = 2.35, FLOW_RATE = 0.95;
  function makeRng(seed) {
    let state = seed >>> 0;
    return function () {
      state = (state + 0x6d2b79f5) >>> 0;
      let x = Math.imul(state ^ (state >>> 15), 1 | state);
      x = (x + Math.imul(x ^ (x >>> 7), 61 | x)) ^ x;
      return ((x ^ (x >>> 14)) >>> 0) / 4294967296;
    };
  }
  // Deterministic pixel and particle data.
  const JITTER = (function () {
    const rng = makeRng(0x7b1e5eed), list = [];
    for (let i = 0; i < 2 * ROWS * COLS; i++) {
      list.push({ s: 0.82 + rng() * 0.34, t: rng(), a: 0.72 + rng() * 0.28 });
    }
    return list;
  })();

  const PARTICLES = (function () {
    const rng = makeRng(0x91c3a57d), list = [];
    for (let i = 0; i < 48; i++) {
      const pick = rng(), spark = rng() < 0.42;
      list.push({
        a: rng() * TAU, r: 0.155 + Math.pow(rng(), 0.85) * 0.25,
        w: (i % 2 === 0 ? 1 : -1) * (0.10 + rng() * 0.26), phase: rng() * TAU,
        s: 0.012 + rng() * 0.011, len: 0.8 + rng() * 0.8, alpha: 0.42 + rng() * 0.45,
        spark: spark, front: rng() < 0.30, wob: rng() * TAU,
        color: pick < 0.56 ? 0 : pick < 0.82 ? 1 : 2
      });
    }
    return list;
  })();
  // ---- Drawing helpers -------------------------------------------------------
  function drawBacking(ctx, size, deep, dark, alpha) {
    const g = ctx.createRadialGradient(0, 0, size * 0.03, 0, 0, size * 0.5);
    g.addColorStop(0, rgba(deep, 0.94 * alpha));
    g.addColorStop(0.6, rgba(dark, 0.86 * alpha));
    g.addColorStop(0.86, rgba(dark, 0.52 * alpha));
    g.addColorStop(1, rgba(dark, 0));
    ctx.save();
    ctx.fillStyle = g;
    ctx.beginPath(); ctx.arc(0, 0, size * 0.5, 0, TAU); ctx.fill();
    ctx.restore();
  }
  function drawOrbitRing(ctx, cx, cy, rad, size, t, alpha, flow, colors) {
    ctx.save();
    ctx.strokeStyle = rgba(colors.teal, alpha * 0.85);
    ctx.lineWidth = Math.max(0.75, size * 0.008);
    ctx.setLineDash([size * 0.028, size * 0.042]); ctx.lineDashOffset = -t * size * 0.04 * (0.5 + flow);
    ctx.beginPath(); ctx.arc(cx, cy, rad, 0, TAU); ctx.stroke();
    ctx.restore();
  }
  function drawParticles(ctx, st, front) {
    const { cx, cy, size, t, prof, aBase, drive, colors } = st;
    const rate = 0.55 + prof.flow * 0.6;
    ctx.save();
    ctx.lineCap = "round";
    for (let i = 0; i < PARTICLES.length; i++) {
      const p = PARTICLES[i];
      if (p.front !== front) continue;
      const ang = p.a + t * p.w * rate;
      const rad = (p.r + 0.014 * Math.sin(t * 0.9 + p.phase)) * size;
      const x = cx + Math.cos(ang) * rad, y = cy + Math.sin(ang) * rad * 0.94;
      const tw = 0.62 + 0.38 * Math.sin(t * (1.1 + 0.5 * p.phase) + p.wob);
      const al = aBase * p.alpha * tw * (0.55 + 0.45 * drive);
      if (al < 0.012) continue;
      const col = p.color === 0 ? colors.ice : p.color === 1 ? colors.mint : colors.accent;
      if (p.spark) {
        const len = Math.max(1.2, size * (0.027 + 0.011 * Math.sin(t * 0.8 + p.wob)) * p.len);
        const dx = Math.cos(ang), dy = Math.sin(ang);
        ctx.strokeStyle = rgba(col, al); ctx.lineWidth = Math.max(0.75, size * 0.007);
        ctx.beginPath();
        ctx.moveTo(x - dx * len * 0.5, y - dy * len * 0.5); ctx.lineTo(x + dx * len * 0.5, y + dy * len * 0.5);
        ctx.stroke();
      } else {
        const side = Math.max(1, p.s * size);
        ctx.fillStyle = rgba(col, al);
        ctx.fillRect(x - side * 0.5, y - side * 0.5, side, side);
      }
    }
    ctx.restore();
  }
  function drawRibbonPass(ctx, st, front) {
    const { cx, cy, t, prof, flow, amp, cosR, sinR, len, cellBase, aBase, drive, colors } = st;
    const vis = 0.82 + 0.18 * prof.halo;
    ctx.save();
    for (let ribbon = 0; ribbon < 2; ribbon++) {
      for (let row = 0; row < ROWS; row++) {
        const rowPhase = (row - 0.5) * 0.24;
        for (let col = 0; col < COLS; col++) {
          const s = -1 + (2 * (col + 0.5)) / COLS;
          const q = (ribbon === 0 ? s * K0 - t * flow + PH0 : -s * K1 - t * flow * 1.22 + PH1) + rowPhase;
          const z = Math.cos(q);
          if (front ? z < 0 : z >= 0) continue;
          const d01 = 0.5 + 0.5 * z;
          const lx = s * len;
          const ly = amp * (0.56 + 0.44 * Math.cos(s * Math.PI * 0.5)) * Math.sin(q);
          const gx = cx + lx * cosR - ly * sinR, gy = cy + lx * sinR + ly * cosR;
          const j = JITTER[(ribbon * ROWS + row) * COLS + col];
          const edge = clamp((1 - Math.abs(s)) / 0.16, 0, 1);
          const al = aBase * edge * j.a * (0.34 + 0.62 * d01) * (0.62 + 0.38 * drive) * vis;
          const side = Math.max(1.15, cellBase * j.s * (0.76 + 0.36 * d01));
          const k = clamp((ribbon === 0 ? 0.26 + 0.68 * d01 : 0.08 + 0.82 * d01) + 0.14 * (j.t - 0.5), 0, 1);
          const colr = ribbon === 0 ? mix(colors.mint, colors.ice, k) : mix(colors.teal, colors.ice, k);
          ctx.fillStyle = rgba(colr, al);
          ctx.fillRect(gx - side * 0.5, gy - side * 0.5, side, side);
        }
      }
    }
    ctx.restore();
  }
  function drawCore(ctx, st, coreR) {
    const { cx, cy, size, t, prof, colors, beat, drive, flare, enter, aBase, mood } = st;
    const { ice, mint, teal } = colors;
    const speech = mood === "talk" ? 0.5 + 0.5 * beat : 0.08 + 0.08 * beat;
    const r1 = coreR * 1.48 + size * 0.007 * speech, r2 = coreR * 1.94 + size * 0.014 * speech;
    const scan = t * (0.75 + prof.flow * 1.15);
    glow(ctx, cx, cy, size * (0.32 + 0.08 * prof.halo + 0.04 * prof.wave), colors.sysTeal,
      clamp((0.22 + 0.25 * prof.halo) * aBase * (0.72 + 0.28 * drive), 0, 1), 0.22);
    glow(ctx, cx, cy, size * 0.215, ice,
      clamp((0.32 + 0.30 * prof.halo + flare * 0.15 + enter * 0.10) * aBase, 0, 1), 0.14);
    ctx.save();
    const g = ctx.createRadialGradient(cx, cy, 0, cx, cy, coreR);
    g.addColorStop(0, rgba(ice, 0.98 * aBase)); g.addColorStop(0.32, rgba(ice, 0.90 * aBase));
    g.addColorStop(0.64, rgba(mint, 0.72 * aBase)); g.addColorStop(0.88, rgba(teal, 0.40 * aBase));
    g.addColorStop(1, rgba(teal, 0));
    ctx.fillStyle = g;
    ctx.beginPath(); ctx.arc(cx, cy, coreR, 0, TAU); ctx.fill();
    ctx.lineCap = "round";
    ctx.strokeStyle = rgba(mint, 0.55 * aBase);
    ctx.lineWidth = Math.max(0.8, size * 0.009);
    ctx.beginPath(); ctx.arc(cx, cy, r1, 0, TAU); ctx.stroke();
    ctx.strokeStyle = rgba(teal, 0.34 * aBase);
    ctx.lineWidth = Math.max(0.7, size * 0.007);
    ctx.beginPath(); ctx.arc(cx, cy, r2, 0, TAU); ctx.stroke();
    if (mood === "talk") {
      ctx.strokeStyle = rgba(teal, 0.24 * aBase);
      ctx.beginPath(); ctx.arc(cx, cy, coreR * (2.26 + 0.4 * speech), 0, TAU); ctx.stroke();
    }
    ctx.strokeStyle = rgba(ice, 0.82 * aBase);
    ctx.lineWidth = Math.max(1, size * 0.012);
    ctx.beginPath(); ctx.arc(cx, cy, r1, scan, scan + 0.95); ctx.stroke();
    ctx.beginPath(); ctx.arc(cx, cy, r2, -scan * 0.7 - 0.6, -scan * 0.7 - 0.12); ctx.stroke();
    // Five pixel squares form a tiny diamond at the heart of the core.
    const cell = Math.max(1.15, coreR * 0.28), gap = cell * 1.2;
    ctx.fillStyle = rgba(colors.hot, 0.9 * aBase);
    ctx.fillRect(cx - gap - cell * 0.5, cy - cell * 0.5, cell, cell);
    ctx.fillRect(cx + gap - cell * 0.5, cy - cell * 0.5, cell, cell);
    ctx.fillRect(cx - cell * 0.5, cy - gap - cell * 0.5, cell, cell);
    ctx.fillRect(cx - cell * 0.5, cy + gap - cell * 0.5, cell, cell);
    ctx.fillStyle = rgba(ice, 0.96 * aBase);
    ctx.fillRect(cx - cell * 0.5, cy - cell * 0.5, cell, cell);
    ctx.restore();
  }
  function drawNodes(ctx, st) {
    const { cx, cy, size, t, prof, colors, aBase, drive, flow, amp, cosR, sinR, len, flare } = st;
    const side = Math.max(1.5, size * (0.024 + 0.004 * prof.halo));
    const col1 = mix(colors.ice, colors.accent, 0.55);
    ctx.save();
    for (let ribbon = 0; ribbon < 2; ribbon++) {
      for (let k = -2; k <= 2; k++) {
        const crest = Math.PI * 0.5 + TAU * k;
        const s = ribbon === 0
          ? (crest + t * flow - PH0) / K0
          : (PH1 + Math.PI * 0.5 - TAU * k - t * flow * 1.22) / K1;
        if (Math.abs(s) >= 0.88) continue;
        const env = 0.56 + 0.44 * Math.cos(s * Math.PI * 0.5);
        const lx = s * len, ly = (ribbon === 0 ? amp : -amp) * env;
        const gx = cx + lx * cosR - ly * sinR, gy = cy + lx * sinR + ly * cosR;
        const edge = clamp((0.88 - Math.abs(s)) / 0.18, 0, 1);
        const pulse = 0.82 + 0.18 * Math.sin(t * 2.4 + k * 1.7 + ribbon * 1.3);
        const al = clamp(aBase * edge * pulse * (0.62 + 0.38 * drive) * (0.78 + 0.22 * prof.halo + flare * 0.18), 0, 1);
        if (al < 0.015) continue;
        const col = ribbon === 0 ? colors.ice : col1;
        glow(ctx, gx, gy, size * (0.052 + 0.014 * prof.halo), ribbon === 0 ? colors.ice : colors.accent, clamp(al * 0.72, 0, 1), 0.12);
        ctx.fillStyle = rgba(col, clamp(al * 1.05, 0, 1));
        ctx.fillRect(gx - side * 0.5, gy - side * 0.5, side, side);
      }
    }
    ctx.restore();
  }
  function drawFlare(ctx, st, coreR) {
    if (st.flare <= 0.02) return;
    const { cx, cy, size, colors, flare, aBase } = st;
    const inner = coreR * 1.35, outer = Math.min(size * 0.40, coreR * (1.9 + flare * 2.45));
    const col = st.mood === "happy" ? colors.flare : colors.ice;
    ctx.save();
    ctx.strokeStyle = rgba(col, clamp((0.42 + 0.5 * flare) * aBase, 0, 1));
    ctx.lineWidth = Math.max(0.8, size * 0.009);
    ctx.lineCap = "round";
    ctx.beginPath();
    for (let i = 0; i < 4; i++) {
      const a = i * Math.PI * 0.5, c = Math.cos(a), s = Math.sin(a);
      ctx.moveTo(cx + c * inner, cy + s * inner); ctx.lineTo(cx + c * outer, cy + s * outer);
    }
    ctx.stroke();
    ctx.restore();
  }
  function drawBead(ctx, st, rad) {
    const { cx, cy, size, t, prof, colors, aBase, drive, enter } = st;
    const strength = clamp(prof.bead * (0.74 + 0.26 * drive + enter * 0.16), 0, 1);
    if (strength <= 0.02) return;
    const ang = -0.4 + t * (0.85 + prof.flow * 0.75) + st.px * 0.12;
    const bx = cx + Math.cos(ang) * rad, by = cy + Math.sin(ang) * rad;
    const dot = Math.max(1.5, size * 0.024);
    ctx.save();
    ctx.lineCap = "round";
    ctx.strokeStyle = rgba(colors.ice, 0.78 * strength * aBase);
    ctx.lineWidth = Math.max(0.9, size * 0.012);
    ctx.beginPath(); ctx.arc(cx, cy, rad, ang - 0.85, ang); ctx.stroke();
    ctx.restore();
    glow(ctx, bx, by, size * 0.11, colors.accent, clamp(0.62 * strength * aBase, 0, 1), 0.12);
    ctx.save();
    ctx.fillStyle = rgba(colors.ice, 0.96 * aBase);
    ctx.beginPath(); ctx.arc(bx, by, dot, 0, TAU); ctx.fill();
    ctx.strokeStyle = rgba(colors.accent, 0.9 * aBase);
    ctx.lineWidth = Math.max(0.8, size * 0.008);
    ctx.stroke();
    ctx.restore();
  }
  // ---- Main render -----------------------------------------------------------
  function draw(ctx, f) {
    const size = Math.max(1, f.size || 1), pal = f.palette || DEFAULT_PALETTE, t = f.t || 0;
    const offline = !!f.offline, fatal = !!f.fatal;
    const mood = fatal ? "concerned" : (f.mood || f.moodKey || "rest"), prof = MOODS[mood] || MOODS.rest;
    const pointer = f.pointer || {}, px = clamp(pointer.x || 0, -1, 1), py = clamp(pointer.y || 0, -1, 1);
    const energy = clamp(typeof f.energy === "number" ? f.energy : 0.5, 0, 1);
    const e = offline ? energy * 0.35 : energy, drive = 0.34 + 0.66 * e;
    const aBase = (offline ? 0.48 : 1) * (0.76 + 0.24 * drive);
    const since = clamp(typeof f.sinceMood === "number" ? f.sinceMood : 9, 0, 9);
    const enter = offline ? 0 : Math.exp(-since * 5);
    const neg = fatal ? 0.85 : mood === "concerned" ? 0.64 : 0;
    const tone = function (col, k) { return neg > 0 ? mix(col, pal.negative, neg * k) : col; };
    const ice = tone(pal.ice, 1), mint = tone(pal.mint, 0.8), teal = tone(pal.teal, 0.65);
    const accent = tone(pal.accent, 0.55);
    const colors = {
      ice: ice, mint: mint, teal: teal, accent: accent,
      hot: mix(ice, accent, 0.38), flare: mix(ice, pal.positive, 0.32), sysTeal: tone(pal.teal, 0.5)
    };
    const deep = neg > 0 ? mix(pal.deep, pal.negative, neg * 0.14) : pal.deep;
    const dark = neg > 0 ? mix(pal.dark, pal.negative, neg * 0.08) : pal.dark;
    const par = size * 0.032 * (offline ? 0.35 : 1), cx = px * par, cy = py * par;
    const beat = Math.sin(t * prof.hz * TAU + 0.35);
    const corePulse = 1 + (prof.pulse * beat + enter * 0.10) * (0.52 + 0.48 * drive);
    const coreR = size * 0.108 * (0.86 + 0.16 * drive) * corePulse;
    const amp = size * AMP_FRAC * (1 + prof.wave * beat * (0.55 + 0.45 * drive));
    const flow = FLOW_RATE * prof.flow;
    const bandRot = -0.14 + Math.sin(t * (0.22 + prof.flow * 0.10)) * 0.05 + px * 0.18 + py * 0.05;
    const flare = clamp(prof.flare * (0.72 + 0.28 * drive) * (0.86 + 0.14 * Math.sin(t * 3.6 + 0.8)) +
      (prof.flare > 0 ? enter * 0.12 : 0), 0, 1);

    drawBacking(ctx, size, deep, dark, aBase);
    glow(ctx, 0, 0, size * 0.47, colors.sysTeal,
      clamp((0.10 + 0.14 * prof.halo) * aBase * (0.7 + 0.3 * drive), 0, 1), 0.3);
    glow(ctx, cx, cy, size * 0.30, colors.mint,
      clamp((0.07 + 0.10 * prof.halo) * aBase, 0, 1), 0.18);

    const ringRad = size * 0.345;
    drawOrbitRing(ctx, cx, cy, ringRad, size, t, aBase * (0.6 + 0.4 * drive), flow, colors);

    const st = {
      cx, cy, size, t, prof, aBase, drive, colors, px, py, mood, beat, flare, enter, flow, amp,
      cosR: Math.cos(bandRot), sinR: Math.sin(bandRot), len: L_FRAC * size, cellBase: size * 0.030
    };
    drawParticles(ctx, st, false);
    drawRibbonPass(ctx, st, false);
    drawCore(ctx, st, coreR);
    drawRibbonPass(ctx, st, true);
    drawNodes(ctx, st);
    drawFlare(ctx, st, coreR);
    drawBead(ctx, st, ringRad);
    drawParticles(ctx, st, true);
  }

  window.LoomOrbs = window.LoomOrbs || {};
  window.LoomOrbs["wave-pixel-core"] = { id: "wave-pixel-core", name: "Wave Pixel Core", draw };
})();
