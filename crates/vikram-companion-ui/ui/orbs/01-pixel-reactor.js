(function () {
  "use strict";

  const K = window.LoomOrbKit;
  const { TAU, clamp, mix, rgba, glow } = K;
  window.LoomOrbs = window.LoomOrbs || {};

  // Deterministic PRNG: used at module init only, never inside draw().
  function mulberry32(seed) {
    let a = seed >>> 0;
    return function () {
      a = (a + 0x6d2b79f5) >>> 0;
      let t = a;
      t = Math.imul(t ^ (t >>> 15), t | 1);
      t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }
  const rng = mulberry32(0x51a7c0de);

  // ---- Precomputed geometry (all radii are fractions of size) ----

  // Concentric segmented rings: blocks, dashes and dots.
  function makeRing(radius, count, width, spin, fixedColor) {
    const step = TAU / count;
    const segs = [];
    for (let i = 0; i < count; i++) {
      const r = rng();
      const kind = r < 0.4 ? 0 : r < 0.76 ? 1 : 2; // 0 block, 1 dash, 2 dot
      const pick = rng();
      const colorIdx = fixedColor == null ? (pick < 0.5 ? 0 : pick < 0.82 ? 2 : 1) : fixedColor;
      const fill = kind === 0 ? 0.6 : kind === 1 ? 0.44 : 0.2;
      segs.push({
        a: i * step + step * (0.06 + rng() * 0.1),
        len: step * fill * (0.75 + rng() * 0.4),
        w: width * (kind === 0 ? 1.55 : kind === 1 ? 1.05 : 1.0),
        colorIdx,
        alpha: 0.45 + rng() * 0.5,
      });
    }
    return { radius, segs, spin };
  }

  const RINGS = [
    makeRing(0.414, 38, 0.0115, 1.0, null),
    makeRing(0.332, 24, 0.0145, -0.62, 1),
    makeRing(0.252, 16, 0.0185, 0.86, 0),
  ];

  // Short arcs made of discrete pixel squares.
  const PIXEL_ARCS = [
    { base: 0.4, span: 0.62, speed: -0.55, n: 6, ci: 2 },
    { base: 2.5, span: 0.72, speed: 0.45, n: 7, ci: 0 },
    { base: 4.55, span: 0.55, speed: -0.4, n: 5, ci: 1 },
  ];

  // Free floating particles (squares and dots) orbiting the core.
  const PARTICLES = [];
  for (let i = 0; i < 62; i++) {
    PARTICLES.push({
      ang: rng() * TAU, rad: 0.12 + Math.sqrt(rng()) * 0.285,
      spd: (0.14 + rng() * 0.42) * (rng() < 0.72 ? 1 : -1),
      size: 0.0042 + rng() * 0.0065, ph: rng() * TAU, tw: 1.1 + rng() * 2.2,
      kind: rng() < 0.45 ? 0 : 1, // 0 square, 1 dot
      ci: rng() < 0.55 ? 0 : rng() < 0.75 ? 2 : 1,
    });
  }

  const MOODS = {
    rest: { spin: 1.0, pulse: 1.6, glow: 0.62, scan: 1.0, rPulse: 0.01 },
    listen: { spin: 0.55, pulse: 1.0, glow: 0.62, scan: 0.7, rPulse: 0.008 },
    think: { spin: 2.35, pulse: 2.7, glow: 0.74, scan: 2.5, rPulse: 0.012 },
    talk: { spin: 1.05, pulse: 5.4, glow: 0.86, scan: 1.0, rPulse: 0.03 },
    happy: { spin: 1.5, pulse: 2.4, glow: 0.95, scan: 1.2, rPulse: 0.014 },
    concerned: { spin: 0.4, pulse: 1.25, glow: 0.5, scan: 0.6, rPulse: 0.008 },
    attention: { spin: 1.35, pulse: 2.3, glow: 0.9, scan: 1.2, rPulse: 0.012 },
  };

  function moodState(f) {
    const mood = f.mood && MOODS[f.mood] ? f.mood : "rest";
    const def = MOODS[mood], e = clamp(f.energy == null ? 0.35 : f.energy, 0, 1);
    let spin = def.spin * (0.85 + e * 0.3), scan = def.scan;
    let glowAmp = def.glow * (0.9 + e * 0.2), bright = 1, tint = 0, flare = 0, bead = 0;
    if (mood === "happy") { flare = 1; bright = 1.14; }
    else if (mood === "concerned") { tint = 0.62; bright = 0.88; }
    else if (mood === "attention") bead = 1;
    if (f.fatal) {
      tint = Math.max(tint, 0.9); bright *= 0.66; glowAmp *= 0.7;
      spin *= 0.3; scan *= 0.3; flare = 0; bead = 0;
    }
    if (f.offline) { bright *= 0.55; glowAmp *= 0.6; spin *= 0.45; scan *= 0.45; bead *= 0.6; }
    const entry = clamp((f.sinceMood == null ? 1 : f.sinceMood) / 0.45, 0, 1);
    const pulseRate = mood === "talk" ? def.pulse + e * 1.6 : def.pulse;
    return {
      mood, spin, scan, glowAmp, bright, tint, rPulse: def.rPulse,
      pulse: 0.5 + 0.5 * Math.sin((f.t || 0) * pulseRate),
      flare: flare * (0.55 + 0.45 * entry),
      bead: bead * (0.6 + 0.4 * entry),
    };
  }

  function tintColors(P, tint) {
    const pick = (c) => (tint > 0.001 ? mix(c, P.negative || "#ff6b6b", tint) : K.hexToRgb(c));
    return {
      ice: pick(P.ice || "#c8f9ff"), mint: pick(P.mint || "#7df0d2"),
      teal: pick(P.teal || "#2fb8b4"), accent: pick(P.accent || "#69a8ff"),
    };
  }

  function drawBacking(ctx, size, P, dim) {
    const dark = P.dark || "#031018", deep = P.deep || "#0a2433", base = Math.max(dim, 0.55);
    const g = ctx.createRadialGradient(0, 0, size * 0.04, 0, 0, size * 0.5);
    g.addColorStop(0, rgba(mix(dark, deep, 0.55), 0.95 * base));
    g.addColorStop(0.66, rgba(deep, 0.72 * base));
    g.addColorStop(1, rgba(deep, 0));
    ctx.save();
    ctx.fillStyle = g;
    ctx.beginPath(); ctx.arc(0, 0, size * 0.5, 0, TAU); ctx.fill();
    ctx.restore();
  }

  function draw(ctx, f) {
    if (!ctx || !f) return;
    const size = Math.max(1, +f.size || 1), t = +f.t || 0, P = f.palette || {};
    const m = moodState(f), cols = tintColors(P, m.tint), dim = m.bright;
    const ptr = f.pointer || { x: 0, y: 0 };
    const px = clamp(+ptr.x || 0, -1, 1), py = clamp(+ptr.y || 0, -1, 1);

    ctx.save();
    try {
      drawBacking(ctx, size, P, dim);

      // Subtle pointer parallax on the whole reactor.
      ctx.save();
      ctx.translate(px * size * 0.016, py * size * 0.016);

      const pulse = m.pulse;
      const coreK = 1 + m.rPulse * 1.4 * pulse;
      const ringCols = [cols.ice, cols.mint, cols.accent];

      // Radial halo and layered core glow.
      glow(ctx, 0, 0, size * (0.43 + 0.05 * m.flare), cols.teal, 0.3 * m.glowAmp * dim);
      glow(
        ctx, 0, 0, size * (0.21 + 0.04 * pulse) * coreK, cols.mint,
        0.56 * m.glowAmp * dim * (0.85 + 0.25 * pulse)
      );
      glow(ctx, 0, 0, size * 0.09 * coreK, cols.ice, 0.92 * m.glowAmp * dim, 0.25);

      // Concentric segmented rings.
      ctx.lineCap = "butt";
      const ringAlpha = m.mood === "talk" ? 0.72 + 0.36 * pulse : 0.9 + 0.14 * pulse;
      for (let ri = 0; ri < RINGS.length; ri++) {
        const ring = RINGS[ri];
        const rot = t * ring.spin * m.spin + ri * 0.9;
        const r = size * ring.radius * (1 + m.rPulse * pulse);
        for (let i = 0; i < ring.segs.length; i++) {
          const s = ring.segs[i];
          ctx.strokeStyle = rgba(ringCols[s.colorIdx], clamp(s.alpha * dim * (0.5 + 0.55 * m.glowAmp) * ringAlpha, 0, 1));
          ctx.lineWidth = Math.max(0.8, s.w * size);
          ctx.beginPath();
          ctx.arc(0, 0, r, s.a + rot, s.a + rot + s.len);
          ctx.stroke();
        }
      }

      // Pixel arcs (discrete axis-aligned squares along circular tracks).
      const pixR = size * 0.376 * (1 + m.rPulse * pulse);
      const pixBase = Math.max(1.2, size * 0.0115);
      for (let ai = 0; ai < PIXEL_ARCS.length; ai++) {
        const arc = PIXEL_ARCS[ai];
        const base = arc.base + t * arc.speed * m.spin;
        const dA = arc.span / arc.n;
        for (let k = 0; k < arc.n; k++) {
          const a = base + k * dA;
          const fade = 0.35 + 0.65 * (k / (arc.n - 1));
          const s = pixBase * (0.8 + 0.25 * fade);
          ctx.fillStyle = rgba(ringCols[arc.ci], clamp((0.35 + 0.5 * m.glowAmp) * fade * dim, 0, 1));
          ctx.fillRect(Math.cos(a) * pixR - s * 0.5, Math.sin(a) * pixR - s * 0.5, s, s);
        }
      }

      // Rotating scanner sweep with fading trail arcs and a leading ray.
      const scanR = size * 0.358 * (1 + m.rPulse * pulse);
      const scAng = t * 0.95 * m.scan * 0.75 + px * 0.7 + 1.1;
      for (let k = 0; k < 5; k++) {
        const a1 = scAng - k * 0.15;
        ctx.strokeStyle = rgba(cols.ice, (0.34 - k * 0.055) * m.glowAmp * dim);
        ctx.lineWidth = Math.max(0.9, size * (0.014 - k * 0.0016));
        ctx.beginPath();
        ctx.arc(0, 0, scanR, a1 - 0.16, a1);
        ctx.stroke();
      }
      ctx.strokeStyle = rgba(cols.ice, 0.42 * m.glowAmp * dim);
      ctx.lineWidth = Math.max(0.75, size * 0.007);
      ctx.beginPath();
      ctx.moveTo(Math.cos(scAng) * scanR * 0.8, Math.sin(scAng) * scanR * 0.8);
      ctx.lineTo(Math.cos(scAng) * scanR * 1.16, Math.sin(scAng) * scanR * 1.16);
      ctx.stroke();

      // Orbiting particles.
      for (let i = 0; i < PARTICLES.length; i++) {
        const p = PARTICLES[i];
        const a = p.ang + t * p.spd * m.spin * 1.15;
        const rr = (p.rad + Math.sin(t * 0.7 + p.ph) * 0.018) * size * (1 + m.rPulse * pulse * 0.6);
        const x = Math.cos(a) * rr;
        const y = Math.sin(a) * rr;
        const tw = 0.35 + 0.65 * Math.abs(Math.sin(t * p.tw + p.ph));
        const al = clamp(tw * (0.35 + 0.55 * m.glowAmp) * dim, 0, 1);
        if (al < 0.03) continue;
        ctx.fillStyle = rgba(ringCols[p.ci], al);
        const s = Math.max(1.1, p.size * size * (0.8 + 0.6 * tw));
        if (p.kind === 0) {
          ctx.fillRect(x - s * 0.5, y - s * 0.5, s, s);
        } else {
          ctx.beginPath();
          ctx.arc(x, y, Math.max(0.55, s * 0.42), 0, TAU);
          ctx.fill();
        }
      }

      // Core: bright white-cyan disc with a thin ring.
      const coreCol = mix(cols.ice, [255, 255, 255], 0.62);
      const coreR = size * (0.027 + 0.006 * pulse) * coreK;
      ctx.fillStyle = rgba(coreCol, clamp(0.92 * dim + 0.08, 0, 1));
      ctx.beginPath();
      ctx.arc(0, 0, coreR, 0, TAU);
      ctx.fill();
      ctx.strokeStyle = rgba(cols.ice, 0.55 * dim);
      ctx.lineWidth = Math.max(0.8, size * 0.009);
      ctx.beginPath();
      ctx.arc(0, 0, size * 0.068 * coreK, 0, TAU);
      ctx.stroke();

      // Cross flare for happy / attention.
      const fl = clamp(m.flare + m.bead * 0.45, 0, 1.4);
      if (fl > 0.02) {
        const len = size * (0.11 + 0.05 * pulse) * fl;
        const th = Math.max(0.8, size * 0.008);
        ctx.fillStyle = rgba(coreCol, clamp(0.55 * fl * dim, 0, 1));
        ctx.fillRect(-len, -th * 0.5, len * 2, th);
        ctx.fillRect(-th * 0.5, -len, th, len * 2);
      }

      // Attention: bright pixel bead riding the outer ring with trail.
      if (m.bead > 0.02) {
        const orbR = size * 0.414 * (1 + m.rPulse * pulse);
        const ba = t * (1.7 + (m.spin - 1) * 0.5) + 0.6 + px * 0.5;
        for (let k = 2; k >= 0; k--) {
          const a = ba - k * 0.09;
          const bx = Math.cos(a) * orbR;
          const by = Math.sin(a) * orbR;
          if (k === 0) {
            glow(ctx, bx, by, size * 0.065 * m.bead, cols.accent, 0.7 * m.bead * dim);
            const bs = Math.max(2.4, size * 0.028);
            ctx.fillStyle = rgba(coreCol, clamp(0.95 * dim * m.bead, 0, 1));
            ctx.fillRect(bx - bs * 0.5, by - bs * 0.5, bs, bs);
          } else {
            const bs = Math.max(1.3, size * 0.016) * (1 - k * 0.22);
            ctx.fillStyle = rgba(cols.ice, (0.42 - k * 0.14) * m.bead * dim);
            ctx.fillRect(bx - bs * 0.5, by - bs * 0.5, bs, bs);
          }
        }
      }

      ctx.restore();
    } finally {
      ctx.restore();
    }
  }

  window.LoomOrbs["pixel-reactor"] = { id: "pixel-reactor", name: "Pixel Reactor", draw };
})();
