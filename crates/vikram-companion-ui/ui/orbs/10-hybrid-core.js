(function () {
  "use strict";

  const { TAU, clamp, lerp, rgba, mix, glow } = window.LoomOrbKit;

  function mulberry32(seed) {
    let a = seed >>> 0;
    return function () {
      a = (a + 0x6d2b79f5) | 0;
      let t = Math.imul(a ^ (a >>> 15), 1 | a);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }

  const RINGS = [
    { r: 0.205, w: 0.026, n: 12, smallN: 10, duty: 0.56, spin: 1.05, alpha: 0.92, tone: 0, hi: 0.46, arcs: [{ at: 0.35, len: 0.8 }] },
    { r: 0.275, w: 0.022, n: 18, smallN: 13, duty: 0.48, spin: -0.72, alpha: 0.82, tone: 1, hi: 0.58, arcs: [{ at: 1.15, len: 0.88 }] },
    { r: 0.345, w: 0.028, n: 14, smallN: 9, duty: 0.36, spin: 0.46, alpha: 0.86, tone: 2, hi: 0.5, arcs: [{ at: 2.05, len: 0.4 }, { at: 2.05 + Math.PI * 0.92, len: 0.32 }] },
    { r: 0.415, w: 0.011, n: 26, smallN: 16, duty: 0.34, spin: -0.24, alpha: 0.6, tone: 3, hi: 0.82, arcs: [{ at: 0.2, len: 0.995 }] },
  ];
  const NODES = [], FLECKS = [], DRIFT = [];

  (function seedParticles() {
    const rand = mulberry32(0x4a415256);
    for (let i = 0; i < 7; i++) {
      NODES.push({
        radius: 0.396 + rand() * 0.05, squash: 0.9 + rand() * 0.08, tilt: (rand() - 0.5) * 0.5,
        phase: (i / 7) * TAU + rand() * 0.4, speed: 0.55 + rand() * 0.55, dir: i === 5 ? -1 : 1,
        size: 0.024 + rand() * 0.014, hero: i < 2, tint: i % 3,
      });
    }
    for (let i = 0; i < 5; i++) {
      FLECKS.push({
        radius: 0.252 + rand() * 0.078, phase: (i / 5) * TAU + 0.4 + rand() * 0.5,
        speed: (0.9 + rand() * 0.8) * (i % 2 ? -1 : 1), size: 0.022 + rand() * 0.016,
        spin: (rand() - 0.5) * 2.2, tint: rand(),
      });
    }
    for (let i = 0; i < 16; i++) {
      DRIFT.push({
        phase: rand(), angle: rand() * TAU, speed: 0.035 + rand() * 0.05,
        inner: 0.13 + rand() * 0.08, outer: 0.4 + rand() * 0.06,
        size: 0.01 + rand() * 0.01, sway: (rand() - 0.5) * 0.8, tint: rand(),
      });
    }
  })();

  function drawBacking(c, s, dark, deep) {
    const r = s * 0.47, g = c.createRadialGradient(0, 0, s * 0.02, 0, 0, r);
    g.addColorStop(0, rgba(dark, 0.97));
    g.addColorStop(0.56, rgba(deep, 0.9));
    g.addColorStop(0.84, rgba(mix(deep, dark, 0.45), 0.62));
    g.addColorStop(1, rgba(dark, 0));
    c.fillStyle = g;
    c.beginPath(); c.arc(0, 0, r, 0, TAU); c.fill();
  }

  function drawRings(c, s, t, speedMul, cols, gA) {
    c.save();
    c.lineCap = "butt";
    const isSmall = s < 70;
    for (let k = 0; k < RINGS.length; k++) {
      const ring = RINGS[k], r = ring.r * s, width = clamp(s * ring.w, ring.tone === 3 ? 1.05 : isSmall ? 1.3 : 1.15, 4.2);
      const count = isSmall ? ring.smallN : ring.n;
      const circ = TAU * r, dash = Math.max(1.1, (circ * ring.duty) / count), gap = Math.max(1.3, (circ * (1 - ring.duty)) / count);
      c.strokeStyle = rgba(cols.tone[ring.tone], clamp(ring.alpha * gA, 0, 1));
      c.lineWidth = width;
      c.setLineDash([dash, gap]);
      for (let j = 0; j < ring.arcs.length; j++) {
        const a0 = ring.arcs[j].at + t * ring.spin * speedMul;
        c.beginPath(); c.arc(0, 0, r, a0, a0 + ring.arcs[j].len * TAU); c.stroke();
      }
      const first = ring.arcs[0], a0 = first.at + t * ring.spin * speedMul;
      const hiSpan = clamp(0.075 / ring.r, 0.16, 0.4);
      const hiA = a0 + first.len * TAU * ring.hi + Math.sin(t * 0.8 + ring.spin) * 0.03;
      c.setLineDash([]);
      c.strokeStyle = rgba(cols.hi, clamp((ring.tone === 3 ? 0.85 : 0.72) * gA, 0, 1));
      c.lineWidth = width * (ring.tone === 3 ? 1.7 : 1.35);
      c.beginPath(); c.arc(0, 0, r, hiA, hiA + hiSpan); c.stroke();
    }
    c.restore();
  }

  function drawSweep(c, s, angle, width, teal, ice, gA) {
    const steps = 5, step = width / steps, R = s * 0.447;
    c.save();
    for (let i = 0; i < steps; i++) {
      const a1 = angle - width + i * step, a2 = a1 + step + 0.012;
      c.beginPath(); c.moveTo(0, 0); c.arc(0, 0, R, a1, a2); c.closePath();
      c.fillStyle = rgba(mix(teal, ice, i / (steps - 1)), (0.025 + 0.032 * i) * gA);
      c.fill();
    }
    c.strokeStyle = rgba(ice, clamp(0.55 * gA, 0, 1));
    c.lineWidth = clamp(s * 0.008, 0.9, 1.45);
    c.beginPath(); c.moveTo(Math.cos(angle) * s * 0.105, Math.sin(angle) * s * 0.105);
    c.lineTo(Math.cos(angle) * R, Math.sin(angle) * R); c.stroke();
    const qs = Math.max(1.5, s * 0.022);
    c.fillStyle = rgba(ice, clamp(0.8 * gA, 0, 1));
    c.fillRect(Math.cos(angle) * R - qs * 0.5, Math.sin(angle) * R - qs * 0.5, qs, qs);
    c.restore();
  }

  function drawDiamond(c, x, y, h, rot, fillA, fillB, edge, alpha, lw) {
    const w = h * 0.58;
    c.save(); c.translate(x, y); c.rotate(rot);
    c.beginPath(); c.moveTo(0, -h); c.lineTo(w, 0); c.lineTo(0, h); c.closePath();
    c.fillStyle = rgba(fillA, alpha * 0.75); c.fill();
    c.beginPath(); c.moveTo(0, -h); c.lineTo(-w, 0); c.lineTo(0, h); c.closePath();
    c.fillStyle = rgba(fillB, alpha * 0.55); c.fill();
    c.beginPath(); c.moveTo(0, -h); c.lineTo(w, 0); c.lineTo(0, h); c.lineTo(-w, 0); c.closePath();
    c.strokeStyle = rgba(edge, alpha * 0.8); c.lineWidth = lw; c.stroke();
    c.restore();
  }

  function draw(ctx, f) {
    f = f || {};
    const s = Math.max(1, f.size || 1), t = f.t || 0, mood = f.mood || "rest", pal = f.palette || {};
    const offline = !!f.offline, fatal = !!f.fatal;
    const energy = clamp(f.energy != null ? f.energy : 0.35, 0, 1), en = offline ? energy * 0.3 : energy;
    const pointer = f.pointer || { x: 0, y: 0 }, px = clamp(pointer.x || 0, -1, 1), py = clamp(pointer.y || 0, -1, 1);
    const since = clamp(f.sinceMood != null ? f.sinceMood : 99, 0, 10);

    const neg = pal.negative || "#ff5d73";
    const shift = fatal ? 0.92 : mood === "concerned" ? 0.62 : 0;
    const ice = shift ? mix(pal.ice || "#effcff", neg, 0.3 * shift) : pal.ice || "#effcff";
    const mint = shift ? mix(pal.mint || "#77f5e3", neg, 0.72 * shift) : pal.mint || "#77f5e3";
    const teal = shift ? mix(pal.teal || "#1fb6c9", neg, 0.66 * shift) : pal.teal || "#1fb6c9";
    const accent = shift ? mix(pal.accent || pal.mint || "#5ad7ff", neg, 0.6 * shift) : pal.accent || pal.mint || "#5ad7ff";
    const deep = pal.deep || "#0b2433", dark = pal.dark || "#050d17";
    const flare = pal.positive ? mix(pal.positive, ice, 0.35) : ice;

    let speedMul = 1, scanMul = 1, orbitMul = 1, pulseRate = 2.2, pulseAmp = 0.28, gain = 1;
    if (mood === "listen") { speedMul = 0.55; scanMul = 0.55; orbitMul = 0.65; pulseRate = 1.2; pulseAmp = 0.16; gain = 0.96; }
    else if (mood === "think") { speedMul = 2.05; scanMul = 2.5; orbitMul = 1.8; pulseRate = 3.3; pulseAmp = 0.25; gain = 1.05; }
    else if (mood === "talk") { speedMul = 1.25; scanMul = 1.2; orbitMul = 1.25; pulseRate = 5.4; pulseAmp = 0.6; gain = 1.05; }
    else if (mood === "happy") { speedMul = 1.55; scanMul = 1.55; orbitMul = 1.5; pulseRate = 3.7; pulseAmp = 0.36; gain = 1.24; }
    else if (mood === "concerned") { speedMul = 0.7; scanMul = 0.75; orbitMul = 0.7; pulseRate = 2.05; pulseAmp = 0.24; gain = 0.82; }
    else if (mood === "attention") { speedMul = 1.15; scanMul = 1.35; orbitMul = 1.25; pulseRate = 2.75; pulseAmp = 0.28; gain = 1.08; }
    if (fatal) { speedMul *= 0.65; scanMul *= 0.55; orbitMul *= 0.55; pulseAmp *= 0.5; gain *= 0.84; }
    if (offline) { speedMul *= 0.45; scanMul *= 0.4; orbitMul *= 0.42; pulseAmp *= 0.5; gain *= 0.55; }
    gain *= 0.88 + en * 0.24;
    const gA = clamp(gain, 0.35, 1.35);

    const pulse = 0.5 + 0.5 * Math.sin(t * pulseRate + 0.2);
    const throb = clamp(0.72 + pulseAmp * (0.4 + 1.2 * pulse), 0.35, 1.7);
    const beat = 1 + pulseAmp * 0.13 * (pulse * 2 - 1);
    const orbitBoost = orbitMul * (0.82 + 0.38 * en);
    const mechSpeed = speedMul * (0.82 + 0.36 * en);
    const scanAngle = 0.55 + t * 1.15 * scanMul * (0.75 + 0.45 * en);
    const scanFlicker = fatal ? 0.65 + 0.35 * Math.sin(t * 17.3) : 1;
    const parX = px * s * 0.028, parY = py * s * 0.024, small = s < 70;

    ctx.save();
    if (offline) ctx.globalAlpha = 0.6;
    drawBacking(ctx, s, dark, fatal ? mix(deep, neg, 0.18) : deep);
    glow(ctx, 0, 0, s * 0.5, mix(teal, accent, 0.25), clamp((0.2 + 0.22 * en) * gA * (0.8 + 0.2 * throb), 0, 1), 0.1);
    glow(ctx, 0, 0, s * 0.36, mint, clamp((0.18 + 0.18 * en) * gA * throb, 0, 1), 0.08);

    ctx.save();
    ctx.translate(parX, parY);

    // Scanner sweep behind the segmented rings.
    drawSweep(ctx, s, scanAngle, 0.9 + (mood === "think" ? 0.28 : 0), teal, ice, gA * scanFlicker);

    // Drifting pixel dust.
    const driftMul = 0.62 + 0.5 * orbitBoost + en * 0.45;
    for (let i = 0; i < DRIFT.length; i++) {
      if (small && (i & 1)) continue;
      const d = DRIFT[i];
      let life = (d.phase + t * d.speed * driftMul) % 1;
      if (life < 0) life += 1;
      const r = lerp(d.inner, d.outer, life) * s;
      const a = d.angle + Math.sin(t * 0.35 + d.phase * 7) * 0.12 + life * d.sway;
      const sz = Math.max(1.05, s * d.size * (0.7 + 0.5 * life));
      const da = Math.pow(Math.sin(Math.PI * life), 0.7) * (d.tint > 0.7 ? 0.75 : 0.55) * gA;
      const col = d.tint > 0.72 ? accent : d.tint > 0.4 ? ice : mint;
      ctx.fillStyle = rgba(col, clamp(da, 0, 1));
      ctx.fillRect(Math.cos(a) * r - sz * 0.5, Math.sin(a) * r - sz * 0.5, sz, sz);
    }

    // Concentric segmented block rings.
    const cols = {
      tone: [mix(teal, ice, 0.6), mix(teal, mint, 0.72), mix(mint, ice, 0.22), mix(teal, mint, 0.25)],
      hi: ice,
    };
    drawRings(ctx, s, t, mechSpeed, cols, gA);

    // Core well and halo, then the radial spokes.
    ctx.beginPath(); ctx.arc(0, 0, s * 0.112, 0, TAU); ctx.fillStyle = rgba(dark, 0.86); ctx.fill();
    glow(ctx, 0, 0, s * 0.3 * beat, mint, clamp((0.32 + 0.16 * en) * gA * throb, 0, 1), 0.06);

    const innerR = s * 0.108, outerR = s * 0.188;
    ctx.save();
    ctx.rotate(t * 0.38 * speedMul + 0.2);
    ctx.lineCap = "butt";
    ctx.beginPath();
    const spokeCount = small ? 8 : 12;
    for (let i = 0; i < spokeCount; i++) {
      const a = (i / spokeCount) * TAU, long = i % 2 === 0;
      const r1 = long ? innerR : innerR + s * 0.008, r2 = long ? outerR : outerR - s * 0.018;
      ctx.moveTo(Math.cos(a) * r1, Math.sin(a) * r1); ctx.lineTo(Math.cos(a) * r2, Math.sin(a) * r2);
    }
    ctx.strokeStyle = rgba(mix(mint, ice, 0.65), clamp((0.48 + 0.26 * en) * gA, 0, 1));
    ctx.lineWidth = clamp(s * 0.008, 0.85, 1.4); ctx.stroke();
    ctx.beginPath();
    for (let i = 0; i < 4; i++) {
      const a = i * Math.PI * 0.5;
      ctx.moveTo(Math.cos(a) * innerR, Math.sin(a) * innerR);
      ctx.lineTo(Math.cos(a) * (outerR + s * 0.004), Math.sin(a) * (outerR + s * 0.004));
    }
    ctx.strokeStyle = rgba(ice, clamp(0.82 * gA, 0, 1));
    ctx.lineWidth = clamp(s * 0.012, 1, 1.7); ctx.stroke();
    ctx.restore();

    // White-cyan gradient core with a hot center.
    const coreR = s * 0.078 * beat, cg = ctx.createRadialGradient(0, 0, 0, 0, 0, coreR * 1.18);
    cg.addColorStop(0, rgba(ice, clamp(0.98 * gA, 0, 1)));
    cg.addColorStop(0.36, rgba(ice, clamp(0.94 * gA, 0, 1)));
    cg.addColorStop(0.62, rgba(mint, clamp(0.68 * gA, 0, 1)));
    cg.addColorStop(0.86, rgba(teal, clamp(0.22 * gA, 0, 1)));
    cg.addColorStop(1, rgba(teal, 0));
    ctx.fillStyle = cg; ctx.beginPath(); ctx.arc(0, 0, coreR * 1.18, 0, TAU); ctx.fill();
    ctx.fillStyle = rgba(ice, clamp(0.95 * gA, 0, 1));
    ctx.beginPath(); ctx.arc(0, 0, Math.max(1.2, coreR * 0.42), 0, TAU); ctx.fill();

    // Orbiting crystal flecks.
    for (let i = 0; i < FLECKS.length; i++) {
      const fl = FLECKS[i], a = fl.phase + t * fl.speed * orbitBoost, r = fl.radius * s;
      const zf = 0.5 + 0.5 * Math.sin(a + 0.5), h = Math.max(1.25, s * fl.size * (0.76 + 0.3 * zf));
      const fa = clamp((0.5 + 0.4 * zf) * gA, 0, 1);
      const fillA = fl.tint > 0.55 ? ice : mint, fillB = fl.tint < 0.3 ? accent : teal;
      drawDiamond(ctx, Math.cos(a) * r, Math.sin(a) * r * 0.95, h, a * 0.6 + t * fl.spin * orbitBoost, fillA, fillB, ice, fa, clamp(s * 0.006, 0.75, 1.1));
    }

    // Orbiting pixel nodes.
    for (let i = 0; i < NODES.length; i++) {
      const nd = NODES[i], a = nd.phase + t * nd.speed * nd.dir * orbitBoost;
      const ex = Math.cos(a) * nd.radius * s, ey = Math.sin(a) * nd.radius * nd.squash * s;
      const x = ex * Math.cos(nd.tilt) - ey * Math.sin(nd.tilt), y = ex * Math.sin(nd.tilt) + ey * Math.cos(nd.tilt);
      const zf = 0.5 + 0.5 * Math.sin(a), sz = Math.max(1.25, s * nd.size * (0.72 + 0.36 * zf));
      const na = clamp((0.45 + 0.5 * zf) * gA, 0, 1), col = nd.tint === 0 ? accent : nd.tint === 1 ? ice : mint;
      if (nd.hero) glow(ctx, x, y, s * 0.065, ice, clamp(0.3 * na, 0, 1), 0.05);
      ctx.fillStyle = rgba(col, na); ctx.fillRect(x - sz * 0.5, y - sz * 0.5, sz, sz);
      if (sz >= 2.8) {
        const cut = sz * 0.38;
        ctx.fillStyle = rgba(dark, 0.85); ctx.fillRect(x - cut * 0.5, y - cut * 0.5, cut, cut);
      }
    }

    // Periodic highlight pulse ring.
    const pulseCycle = 0.34 * (mood === "happy" ? 1.8 : mood === "think" ? 1.35 : mood === "listen" ? 0.72 : 1) *
      (0.8 + 0.4 * en) * (offline ? 0.4 : 1) * (fatal ? 0.6 : 1);
    const hp = (t * pulseCycle + 0.36) % 1;
    ctx.strokeStyle = rgba(ice, clamp((1 - hp) * (1 - hp) * 0.55 * gA, 0, 1));
    ctx.lineWidth = clamp(s * 0.012 * (1 - 0.35 * hp), 1, 1.9);
    ctx.beginPath(); ctx.arc(0, 0, s * lerp(0.165, 0.455, hp), 0, TAU); ctx.stroke();
    ctx.restore();

    // Attention orbit bead with a short pixel trail.
    if (mood === "attention") {
      const a = t * 2.7, bx = Math.cos(a) * s * 0.445, by = Math.sin(a) * s * 0.445 * 0.93, bs = Math.max(2, s * 0.032);
      glow(ctx, bx, by, s * 0.095, ice, clamp(0.58 * gA, 0, 1), 0.05);
      ctx.save(); ctx.translate(bx, by); ctx.rotate(Math.PI / 4 + t * 0.8);
      ctx.fillStyle = rgba(ice, 0.96); ctx.fillRect(-bs * 0.5, -bs * 0.5, bs, bs);
      ctx.strokeStyle = rgba(accent, 0.85); ctx.lineWidth = clamp(s * 0.008, 0.8, 1.3); ctx.strokeRect(-bs * 0.5, -bs * 0.5, bs, bs);
      ctx.restore();
      for (let i = 1; i <= 2; i++) {
        const a2 = a - i * 0.13, ts = bs * (0.52 - i * 0.14);
        ctx.fillStyle = rgba(i === 1 ? mint : accent, (0.36 - i * 0.1) * gA);
        ctx.fillRect(Math.cos(a2) * s * 0.432 - ts * 0.5, Math.sin(a2) * s * 0.432 * 0.93 - ts * 0.5, ts, ts);
      }
    }

    // Happy flare.
    if (mood === "happy" && since < 1.5) {
      const u = clamp(since / 1.35, 0, 1), inv = 1 - u;
      ctx.strokeStyle = rgba(flare, 0.65 * inv); ctx.lineWidth = clamp(s * 0.012, 1, 1.8);
      ctx.beginPath(); ctx.arc(0, 0, s * (0.27 + 0.2 * u), 0, TAU); ctx.stroke();
      ctx.beginPath();
      for (let i = 0; i < 8; i++) {
        const a = (i / 8) * TAU + 0.2, r1 = s * (0.33 + 0.12 * u), r2 = r1 + s * 0.055 * inv;
        ctx.moveTo(Math.cos(a) * r1, Math.sin(a) * r1); ctx.lineTo(Math.cos(a) * r2, Math.sin(a) * r2);
      }
      ctx.strokeStyle = rgba(ice, 0.55 * inv); ctx.lineWidth = clamp(s * 0.009, 0.85, 1.4); ctx.lineCap = "round"; ctx.stroke();
    }

    ctx.restore();
  }

  window.LoomOrbs = window.LoomOrbs || {};
  window.LoomOrbs["hybrid-core"] = { id: "hybrid-core", name: "Hybrid Core", draw };
})();
