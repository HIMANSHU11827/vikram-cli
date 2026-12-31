(function () {
  "use strict";

  const K = window.LoomOrbKit;
  const TAU = K.TAU, clamp = K.clamp, lerp = K.lerp, rgba = K.rgba, mix = K.mix, glow = K.glow;

  const DEFAULT_PALETTE = {
    ice: "#c8fff4", mint: "#8cf5d6", teal: "#2bc4c9", deep: "#0b2636", dark: "#041019",
    accent: "#ffcf70", text: "#eefcff", muted: "#7f9ba6", positive: "#6ff0b0", negative: "#ff6b7a"
  };
  const MOODS = {
    rest:      { spin: 0.42, pulse: 0.20, hz: 0.55, halo: 0.58, flare: 0.00, drift: 0.55, bead: 0.00 },
    listen:    { spin: 0.25, pulse: 0.12, hz: 0.34, halo: 0.48, flare: 0.00, drift: 0.35, bead: 0.00 },
    think:     { spin: 1.50, pulse: 0.20, hz: 1.30, halo: 0.64, flare: 0.00, drift: 1.05, bead: 0.00 },
    talk:      { spin: 0.70, pulse: 0.42, hz: 2.40, halo: 0.82, flare: 0.00, drift: 0.86, bead: 0.00 },
    happy:     { spin: 0.96, pulse: 0.24, hz: 1.65, halo: 0.95, flare: 0.85, drift: 1.15, bead: 0.00 },
    concerned: { spin: 0.30, pulse: 0.16, hz: 0.90, halo: 0.42, flare: 0.00, drift: 0.45, bead: 0.00 },
    attention: { spin: 0.62, pulse: 0.18, hz: 1.10, halo: 0.74, flare: 0.28, drift: 0.70, bead: 1.00 }
  };
  // Angular quad silhouettes, each split into two facets along vertex 0 -> vertex 2.
  const SHAPES = [
    [[0.00, -1.22], [0.68, -0.10], [0.20, 1.18], [-0.66, 0.06]],
    [[-0.74, -0.62], [0.84, -0.88], [0.64, 0.78], [-0.56, 0.62]],
    [[0.04, -1.28], [0.70, 0.20], [-0.18, 1.12], [-0.72, -0.12]],
    [[-0.62, -0.98], [0.86, -0.44], [0.48, 0.72], [-0.60, 0.46]]
  ];

  function makeRng(seed) {
    let state = seed >>> 0;
    return function () {
      state = (state + 0x6d2b79f5) >>> 0;
      let x = Math.imul(state ^ (state >>> 15), 1 | state);
      x = (x + Math.imul(x ^ (x >>> 7), 61 | x)) ^ x;
      return ((x ^ (x >>> 14)) >>> 0) / 4294967296;
    };
  }

  // Deterministic scene data.
  const SHARDS = (function () {
    const rng = makeRng(0x5d1a7c3b), list = [];
    for (let i = 0; i < 11; i++) {
      list.push({
        a0: (i / 11) * TAU + (rng() - 0.5) * 0.5, r: 0.265 + rng() * 0.065, flat: 0.70 + rng() * 0.20,
        w: (i % 2 === 0 ? 1 : -1) * (0.64 + rng() * 0.30), size: 0.052 + rng() * 0.026,
        ax: 0.72 + rng() * 0.26, ay: 0.98 + rng() * 0.28, rot: rng() * TAU,
        spin: (rng() - 0.5) * 0.9, phase: rng() * TAU, shape: Math.floor(rng() * SHAPES.length),
        tint: rng(), dark: 0.25 + rng() * 0.55, par: 0.8 + rng() * 0.4, glint: i % 3 === 0
      });
    }
    return list;
  })();

  const PARTICLES = (function () {
    const rng = makeRng(0x2f6e2b17), list = [];
    for (let i = 0; i < 58; i++) {
      const pick = rng();
      list.push({
        a: rng() * TAU, phase: rng(), speed: 0.08 + rng() * 0.10,
        curl: (rng() - 0.5) * 1.05 + (i % 2 === 0 ? 0.16 : -0.16), s: 0.013 + rng() * 0.012,
        len: 0.8 + rng() * 0.7, alpha: 0.45 + rng() * 0.45, spark: rng() < 0.34,
        color: pick < 0.58 ? 0 : pick < 0.84 ? 1 : 2, wob: rng() * TAU
      });
    }
    return list;
  })();

  // ---- Drawing helpers -------------------------------------------------------
  function trace(ctx, pts, close) {
    ctx.beginPath();
    for (let i = 0; i < pts.length; i++) {
      if (i === 0) ctx.moveTo(pts[i][0], pts[i][1]);
      else ctx.lineTo(pts[i][0], pts[i][1]);
    }
    if (close) ctx.closePath();
  }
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
  function drawOrbitRing(ctx, cx, cy, rx, ry, rot, size, t, alpha, speed, colors) {
    ctx.save();
    ctx.strokeStyle = rgba(colors.teal, alpha * 0.92);
    ctx.lineWidth = Math.max(0.75, size * 0.008);
    ctx.setLineDash([size * 0.045, size * 0.035]);
    ctx.lineDashOffset = -t * size * 0.055 * speed;
    ctx.beginPath(); ctx.ellipse(cx, cy, rx, ry, rot, 0, TAU); ctx.stroke();
    ctx.strokeStyle = rgba(colors.mint, alpha * 0.28);
    ctx.lineWidth = Math.max(0.65, size * 0.006);
    ctx.setLineDash([]);
    ctx.beginPath(); ctx.ellipse(cx, cy, rx * 0.84, ry * 0.84, rot, 0, TAU); ctx.stroke();
    ctx.restore();
  }
  function drawParticles(ctx, st) {
    const { cx, cy, size, t, prof, aBase, drive, colors, px, py } = st;
    const drift = prof.drift * (0.72 + 0.28 * drive);
    ctx.save();
    ctx.lineCap = "round";
    for (let i = 0; i < PARTICLES.length; i++) {
      const p = PARTICLES[i];
      const age = ((p.phase + t * p.speed * drift) % 1 + 1) % 1;
      const ang = p.a + p.curl * age + Math.sin(t * 0.6 + p.wob) * 0.05;
      const rad = lerp(0.105, 0.445, Math.pow(age, 0.86)) * size;
      const x = cx * 0.6 + Math.cos(ang) * rad + px * size * 0.006;
      const y = cy * 0.6 + Math.sin(ang) * rad + py * size * 0.006;
      const fade = Math.min(1, age / 0.14) * Math.min(1, (1 - age) / 0.32);
      const flicker = 0.72 + 0.28 * Math.sin(t * 2.2 + p.wob + age * 5);
      const al = aBase * p.alpha * fade * flicker * (0.5 + 0.5 * drive);
      if (al < 0.012) continue;
      const col = p.color === 0 ? colors.ice : p.color === 1 ? colors.mint : colors.accent;
      if (p.spark) {
        const len = Math.max(1.2, size * (0.018 + 0.020 * age) * p.len), hx = Math.cos(ang) * len * 0.5, hy = Math.sin(ang) * len * 0.5;
        ctx.strokeStyle = rgba(col, al);
        ctx.lineWidth = Math.max(0.75, size * 0.007);
        trace(ctx, [[x - hx, y - hy], [x + hx, y + hy]], false);
        ctx.stroke();
      } else {
        const side = Math.max(1, p.s * size * (1.14 - 0.32 * age));
        ctx.fillStyle = rgba(col, al);
        ctx.fillRect(x - side * 0.5, y - side * 0.5, side, side);
      }
    }
    ctx.restore();
  }
  function drawShardQuad(ctx, s, ice, mint, teal, deep, size) {
    const shape = SHAPES[s.shape], ca = Math.cos(s.rot), sa = Math.sin(s.rot), pts = [];
    for (let i = 0; i < 4; i++) {
      const vx = shape[i][0] * s.ax * s.u, vy = shape[i][1] * s.ay * s.u;
      pts.push([s.x + vx * ca - vy * sa, s.y + vx * sa + vy * ca]);
    }
    const al = s.alpha;
    ctx.fillStyle = rgba(mix(ice, mint, s.tint), 0.48 * al);
    trace(ctx, [pts[0], pts[1], pts[2]], true); ctx.fill();
    ctx.fillStyle = rgba(mix(teal, deep, s.dark), 0.58 * al);
    trace(ctx, [pts[0], pts[2], pts[3]], true); ctx.fill();
    ctx.strokeStyle = rgba(ice, 0.42 * al);
    ctx.lineWidth = Math.max(0.6, size * 0.006);
    trace(ctx, [pts[0], pts[2]], false); ctx.stroke();
    ctx.strokeStyle = rgba(ice, 0.88 * al);
    ctx.lineWidth = Math.max(0.85, size * 0.011 * (0.82 + 0.34 * s.d01));
    trace(ctx, pts, true); ctx.stroke();
    if (s.glint) {
      const g = Math.max(1, size * 0.013);
      ctx.fillStyle = rgba(ice, 0.95 * al);
      ctx.fillRect(pts[0][0] - g * 0.5, pts[0][1] - g * 0.5, g, g);
    }
  }
  function drawShardSet(ctx, list, from, to, style) {
    if (from >= to) return;
    ctx.save();
    ctx.lineJoin = "miter";
    for (let i = from; i < to; i++) drawShardQuad(ctx, list[i], style.ice, style.mint, style.teal, style.deep, style.size);
    ctx.restore();
  }
  function drawCore(ctx, st, coreR) {
    const { cx, cy, size, t, prof, colors, beat, drive, flare, enter, aBase, mood } = st;
    const { ice, mint, teal } = colors;
    const speech = mood === "talk" ? 0.5 + 0.5 * beat : 0.08 + 0.08 * beat;
    const r1 = coreR * 1.46 + size * 0.007 * speech, r2 = coreR * 1.92 + size * 0.016 * speech;
    const scan = t * (0.75 + prof.spin * 1.45);
    glow(ctx, cx, cy, size * (0.33 + 0.08 * prof.halo), colors.sysTeal,
      clamp((0.22 + 0.25 * prof.halo) * aBase * (0.72 + 0.28 * drive), 0, 1), 0.22);
    glow(ctx, cx, cy, size * 0.22, ice,
      clamp((0.34 + 0.30 * prof.halo + flare * 0.16 + enter * 0.1) * aBase, 0, 1), 0.14);
    ctx.save();
    const g = ctx.createRadialGradient(cx, cy, 0, cx, cy, coreR);
    g.addColorStop(0, rgba(ice, 0.98 * aBase));
    g.addColorStop(0.32, rgba(ice, 0.90 * aBase));
    g.addColorStop(0.64, rgba(mint, 0.72 * aBase));
    g.addColorStop(0.88, rgba(teal, 0.40 * aBase));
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
    ctx.strokeStyle = rgba(ice, 0.82 * aBase);
    ctx.lineWidth = Math.max(1, size * 0.012);
    ctx.beginPath(); ctx.arc(cx, cy, r1, scan, scan + 0.95); ctx.stroke();
    ctx.beginPath(); ctx.arc(cx, cy, r2, -scan * 0.7 - 0.6, -scan * 0.7 - 0.12); ctx.stroke();
    const gs = Math.max(1.1, coreR * 0.25);
    ctx.fillStyle = rgba(ice, 0.95 * aBase);
    ctx.fillRect(cx - gs * 0.5, cy - gs * 0.5, gs, gs);
    ctx.restore();
  }
  function drawFlare(ctx, st, coreR) {
    if (st.flare <= 0.02) return;
    const { cx, cy, size, colors, flare, aBase } = st;
    const inner = coreR * 1.35, outer = Math.min(size * 0.42, coreR * (1.9 + flare * 2.55));
    const col = st.mood === "happy" ? colors.flare : colors.ice;
    ctx.save();
    ctx.strokeStyle = rgba(col, clamp((0.42 + 0.5 * flare) * aBase, 0, 1));
    ctx.lineWidth = Math.max(0.8, size * 0.009);
    ctx.lineCap = "round";
    ctx.beginPath();
    for (let i = 0; i < 4; i++) {
      const a = i * Math.PI * 0.5, c = Math.cos(a), s = Math.sin(a);
      ctx.moveTo(cx + c * inner, cy + s * inner);
      ctx.lineTo(cx + c * outer, cy + s * outer);
    }
    ctx.stroke();
    ctx.restore();
  }
  function drawBead(ctx, st, rx, ry, rot) {
    const { cx, cy, size, t, prof, colors, aBase, drive, enter } = st;
    const strength = clamp(prof.bead * (0.74 + 0.26 * drive + enter * 0.16), 0, 1);
    if (strength <= 0.02) return;
    const ang = -0.5 + t * (0.85 + prof.spin * 0.95) + st.px * 0.12;
    const ex = Math.cos(ang) * rx, ey = Math.sin(ang) * ry;
    const bx = cx + ex * Math.cos(rot) - ey * Math.sin(rot);
    const by = cy + ex * Math.sin(rot) + ey * Math.cos(rot);
    const dot = Math.max(1.5, size * 0.024);
    ctx.save();
    ctx.lineCap = "round";
    ctx.strokeStyle = rgba(colors.ice, 0.78 * strength * aBase);
    ctx.lineWidth = Math.max(0.9, size * 0.012);
    ctx.beginPath(); ctx.ellipse(cx, cy, rx, ry, rot, ang - 0.9, ang); ctx.stroke();
    ctx.restore();
    glow(ctx, bx, by, size * 0.085, colors.accent, clamp(0.62 * strength * aBase, 0, 1), 0.12);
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
    const colors = {
      ice: tone(pal.ice, 1), mint: tone(pal.mint, 0.8), teal: tone(pal.teal, 0.65),
      accent: tone(pal.accent, 0.55), flare: mix(tone(pal.ice, 1), pal.positive, 0.32),
      sysTeal: tone(pal.teal, 0.5)
    };
    const deep = neg > 0 ? mix(pal.deep, pal.negative, neg * 0.14) : pal.deep;
    const dark = neg > 0 ? mix(pal.dark, pal.negative, neg * 0.08) : pal.dark;
    const par = size * 0.032 * (offline ? 0.35 : 1), cx = px * par, cy = py * par;
    const beat = Math.sin(t * prof.hz * TAU + 0.35);
    const corePulse = 1 + (prof.pulse * beat + enter * 0.10) * (0.52 + 0.48 * drive);
    const coreR = size * 0.10 * (0.86 + 0.16 * drive) * corePulse;
    const flare = clamp(prof.flare * (0.72 + 0.28 * drive) * (0.86 + 0.14 * Math.sin(t * 3.6 + 0.8)) +
      (prof.flare > 0 ? enter * 0.12 : 0), 0, 1);
    drawBacking(ctx, size, deep, dark, aBase);
    glow(ctx, 0, 0, size * 0.47, colors.sysTeal,
      clamp((0.10 + 0.14 * prof.halo) * aBase * (0.7 + 0.3 * drive), 0, 1), 0.3);
    const ringRot = -0.36 + Math.sin(t * (0.2 + prof.spin * 0.12)) * (0.08 + 0.05 * prof.spin) + px * 0.18;
    const ringRx = size * 0.36, ringRy = ringRx * 0.47;
    drawOrbitRing(ctx, cx, cy, ringRx, ringRy, ringRot, size, t,
      aBase * (0.6 + 0.4 * drive), 0.5 + prof.spin, colors);
    const st = { cx, cy, size, t, prof, aBase, drive, colors, px, py, mood, beat, flare, enter };
    drawParticles(ctx, st);
    const spinRate = 0.75 + prof.spin * 0.35;
    const list = SHARDS.map(function (p) {
      const ang = p.a0 + t * prof.spin * p.w, ca = Math.cos(ang), sa = Math.sin(ang), d01 = sa * 0.5 + 0.5;
      return {
        shape: p.shape, depth: sa, d01: d01,
        x: cx + ca * p.r * size + px * size * 0.02 * p.par,
        y: cy + sa * p.r * size * p.flat + py * size * 0.02 * p.par,
        u: p.size * size * (0.72 + 0.36 * d01), ax: p.ax, ay: p.ay,
        rot: p.rot + t * p.spin * spinRate + Math.sin(t * 0.7 + p.phase) * 0.14 + px * 0.2 * p.par,
        tint: p.tint, dark: p.dark, glint: p.glint && d01 > 0.35,
        alpha: aBase * (0.46 + 0.56 * d01) * (0.72 + 0.28 * drive)
      };
    }).sort(function (a, b) { return a.depth - b.depth; });

    let split = 0;
    while (split < list.length && list[split].depth < 0) split++;
    const style = { ice: colors.ice, mint: colors.mint, teal: colors.teal, deep: deep, size: size };
    drawShardSet(ctx, list, 0, split, style);
    drawCore(ctx, st, coreR);
    drawShardSet(ctx, list, split, list.length, style);
    drawFlare(ctx, st, coreR);
    drawBead(ctx, st, ringRx, ringRy, ringRot);
  }

  window.LoomOrbs = window.LoomOrbs || {};
  window.LoomOrbs["digital-shard-orb"] = { id: "digital-shard-orb", name: "Digital Shard Orb", draw };
})();
