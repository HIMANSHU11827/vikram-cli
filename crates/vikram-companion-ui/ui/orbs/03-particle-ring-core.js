/* Loom orb renderer — Particle Ring Core
   A bright core wrapped in a tilted accretion ring of flowing cyan/teal
   particles and pixel squares, with comet trails and a soft outer halo. */
(function () {
  "use strict";

  const { TAU, clamp, lerp, rgba, mix, glow } = window.LoomOrbKit;
  window.LoomOrbs = window.LoomOrbs || {};

  // Small seeded PRNG (mulberry32) so the particle layout is identical every load.
  function makeRng(seed) {
    let a = seed >>> 0;
    return function () {
      a = (a + 0x6d2b79f5) | 0;
      let t = Math.imul(a ^ (a >>> 15), 1 | a);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }

  // Ring geometry in 100-unit design space (u = size / 100).
  const MAIN = { rx: 33, ry: 11.5, tilt: -0.36 };
  const SUB = { rx: 24.5, ry: 8.2, tilt: 0.5 };

  function buildRing(rng, count, wMin, wMax, pixelChance, trailChance) {
    const out = [];
    for (let i = 0; i < count; i++) {
      const square = rng() < pixelChance;
      out.push({
        a0: (i / count) * TAU + (rng() - 0.5) * (TAU / count) * 0.85,
        w: (rng() < 0.12 ? -1 : 1) * lerp(wMin, wMax, rng()),
        lane: lerp(0.8, 1.1, rng()),
        bob: rng() * TAU,
        bobAmp: lerp(0.25, 0.95, rng()),
        size: square ? lerp(1.15, 2.05, rng()) : lerp(0.85, 2.15, rng()),
        tone: rng(),
        square,
        trail: rng() < trailChance ? (square ? 2 : 3) : 0,
        tw: rng() * TAU,
      });
    }
    return out;
  }

  const RNG = makeRng(0x51a7c0de);
  const MAIN_PARTS = buildRing(RNG, 72, 0.65, 1.35, 0.3, 0.17);
  const SUB_PARTS = buildRing(RNG, 22, 0.5, 1.05, 0.14, 0.1);
  for (const p of SUB_PARTS) p.size *= 0.82;

  // Per-mood tuning: [orbit speed, pulse amount, pulse rate, brightness].
  const MOODS = {
    rest: [1, 0.07, 1.6, 1],
    listen: [0.72, 0.055, 2.4, 0.96],
    think: [2.15, 0.045, 3.8, 1.05],
    talk: [1.25, 0.19, 7.2, 1.1],
    happy: [1.55, 0.11, 3.4, 1.24],
    concerned: [0.68, 0.07, 1.9, 0.84],
    attention: [0.95, 0.05, 2.1, 1.12],
  };

  function resolve(f) {
    const p = f.palette || {};
    const mood = MOODS[f.mood] ? f.mood : "rest";
    const tune = MOODS[mood];
    const neg = p.negative || "#ff6b5e";
    const shift = f.fatal ? 0.8 : mood === "concerned" ? 0.55 : 0;
    let ice = p.ice || "#f0fffb", mint = p.mint || "#7dffe0";
    let teal = p.teal || "#1fb8ad", deep = p.deep || "#0b3a40";
    const dark = p.dark || "#03101a";
    if (shift > 0) {
      ice = mix(ice, neg, shift * 0.35);
      mint = mix(mint, neg, shift * 0.7);
      teal = mix(teal, neg, shift * 0.85);
      deep = mix(deep, neg, shift * 0.25);
    }
    const off = !!f.offline;
    let energy = clamp(f.energy == null ? 0.3 : f.energy, 0, 1);
    if (off) energy *= 0.5;
    if (mood === "happy") energy = Math.min(1, energy + 0.2);
    const speed = tune[0] * (off ? 0.5 : 1) * (f.fatal ? 0.42 : 1);
    const bright = tune[3] * (off ? 0.62 : 1) * (f.fatal ? 0.78 : 1);
    const t = f.t || 0;
    let pulse = 1 + tune[1] * (off ? 0.6 : 1) * Math.sin(t * tune[2]);
    if (mood === "talk") pulse += 0.07 * Math.sin(t * 15.7 + 0.8) + 0.04 * Math.sin(t * 29.1);
    pulse = Math.max(0.7, pulse);
    // Quantised colour ramp: teal → mint → ice.
    const tones = [
      mix(teal, mint, 0), mix(teal, mint, 0.3), mix(teal, mint, 0.62),
      mix(mint, ice, 0.15), mix(mint, ice, 0.5), ice,
    ];
    return {
      mood, ice, mint, teal, deep, dark,
      speed, bright, alpha: off ? 0.55 : 1, energy, pulse, tones, t,
    };
  }

  function draw(ctx, f) {
    if (!ctx || !f) return;
    const s = Math.max(8, f.size || 44);
    const u = s / 100;
    const st = resolve(f);
    const { mood, ice, mint, teal, deep, dark, pulse, tones, t } = st;
    const px = clamp((f.pointer && f.pointer.x) || 0, -1, 1);
    const py = clamp((f.pointer && f.pointer.y) || 0, -1, 1);
    const lit = clamp(0.35 + 0.65 * st.energy, 0, 1);
    const glowK = st.bright * (0.72 + 0.42 * lit);
    const ringScale = 1 + (pulse - 1) * 0.6;
    const squash = 1 + py * 0.12;
    const tiltA = MAIN.tilt + px * 0.22 + py * 0.05;
    const tiltB = SUB.tilt - px * 0.2;
    const cA = Math.cos(tiltA), sA = Math.sin(tiltA);
    const cB = Math.cos(tiltB), sB = Math.sin(tiltB);

    const circle = (x, y, r, color, a) => {
      ctx.fillStyle = rgba(color, a);
      ctx.beginPath();
      ctx.arc(x, y, r, 0, TAU);
      ctx.fill();
    };
    const radial = (r0, r, stops) => {
      const g = ctx.createRadialGradient(0, 0, r0, 0, 0, r);
      for (const [o, c] of stops) g.addColorStop(o, c);
      ctx.fillStyle = g;
      ctx.beginPath();
      ctx.arc(0, 0, r, 0, TAU);
      ctx.fill();
    };

    ctx.save();
    ctx.globalAlpha = (typeof ctx.globalAlpha === "number" ? ctx.globalAlpha : 1) * st.alpha;

    // Soft dark backing circle — never fills the square.
    radial(u * 8, u * 48, [[0, rgba(dark, 0.94)], [0.62, rgba(deep, 0.58)], [1, rgba(dark, 0)]]);

    // Subtle outer halo and faint orbit guides.
    glow(ctx, px * u * 1.6, py * u * 1.6, u * 47, teal, clamp(0.2 * glowK, 0, 0.5));
    glow(ctx, 0, 0, u * 30 * pulse, mint, clamp(0.17 * glowK, 0, 0.5));
    ctx.lineWidth = Math.max(0.6, u * 0.7);
    ctx.strokeStyle = rgba(teal, clamp(0.18 + 0.14 * lit, 0, 0.4));
    ctx.beginPath();
    ctx.ellipse(0, 0, u * MAIN.rx * ringScale, u * MAIN.ry * squash * ringScale, tiltA, 0, TAU);
    ctx.stroke();
    ctx.strokeStyle = rgba(mint, clamp(0.1 + 0.1 * lit, 0, 0.3));
    ctx.beginPath();
    ctx.ellipse(0, 0, u * SUB.rx * ringScale, u * SUB.ry * squash * ringScale, tiltB, 0, TAU);
    ctx.stroke();

    function drawParticle(p, ring, cs, sn, front) {
      const dir = p.w < 0 ? -1 : 1;
      const th = p.a0 + t * st.speed * p.w;
      const depth = Math.sin(th);
      if ((depth >= 0) !== front) return;
      const df = front ? 0.6 + 0.4 * depth : 0.32 + 0.26 * (depth + 1);
      const tw = 0.82 + 0.18 * Math.sin(t * (2.1 + p.tone) + p.tw);
      const col = tones[Math.min(5, (p.tone * 6) | 0)];
      const k = p.lane * ringScale;
      const par = front ? 1.5 : -0.9;
      const bob = Math.sin(t * 1.3 + p.bob) * p.bobAmp * 0.5;

      // Comet trail behind the particle along its orbit.
      for (let j = p.trail; j >= 1; j--) {
        const ta = th - dir * j * 0.075;
        const lx = Math.cos(ta) * ring.rx * k;
        const ly = Math.sin(ta) * ring.ry * k * squash + bob * (j + 1);
        const rr = Math.max(0.42, (0.5 + 0.5 * depth) * p.size * (1 - j * 0.2) * u);
        circle((lx * cs - ly * sn + px * par) * u, (lx * sn + ly * cs + py * par) * u,
          rr, col, (0.5 * df * tw) / (j + 0.6));
      }

      const lx = Math.cos(th) * ring.rx * k;
      const ly = depth * ring.ry * k * squash + bob;
      const x = (lx * cs - ly * sn + px * par) * u;
      const y = (lx * sn + ly * cs + py * par) * u;
      const size = Math.max(0.5, p.size * (front ? 0.92 + 0.22 * depth : 0.72) * u);
      const a = clamp(df * tw * (front ? 0.95 : 0.8) * (0.7 + 0.3 * glowK), 0, 1);
      if (!p.square) {
        circle(x, y, size, col, a);
        return;
      }
      ctx.save();
      ctx.translate(x, y);
      ctx.rotate(p.tw + th * 0.7);
      ctx.fillStyle = rgba(col, a);
      ctx.fillRect(-size, -size, size * 2, size * 2);
      ctx.restore();
    }

    // Back halves of both rings, then the core, then the front halves.
    for (const p of SUB_PARTS) drawParticle(p, SUB, cB, sB, false);
    for (const p of MAIN_PARTS) drawParticle(p, MAIN, cA, sA, false);

    radial(u * 3, u * 17 * pulse, [[0, rgba(dark, 0.9)], [0.55, rgba(deep, 0.55)], [1, rgba(dark, 0)]]);
    const coreR = 6.4 * pulse;
    glow(ctx, 0, 0, u * 25 * pulse, mint, clamp(0.5 * glowK, 0, 0.8));
    glow(ctx, 0, 0, u * 12.5 * pulse, ice, clamp(0.75 * glowK, 0, 0.95));
    radial(0, u * coreR, [[0, rgba(ice, 1)], [0.45, rgba(mint, 0.95)], [1, rgba(teal, 0.85)]]);
    circle(-u * coreR * 0.2, -u * coreR * 0.22, Math.max(0.5, u * coreR * 0.32), ice, 0.9);

    for (const p of MAIN_PARTS) drawParticle(p, MAIN, cA, sA, true);
    for (const p of SUB_PARTS) drawParticle(p, SUB, cB, sB, true);

    // Mood-specific accents. Think: scan sweep travelling around the main ring.
    if (mood === "think") {
      const a = t * 2.6;
      ctx.save();
      ctx.lineCap = "round";
      ctx.lineWidth = Math.max(0.8, u * 1.9);
      ctx.strokeStyle = rgba(ice, clamp(0.55 * glowK, 0, 0.8));
      ctx.beginPath();
      ctx.ellipse(0, 0, u * MAIN.rx * ringScale, u * MAIN.ry * squash * ringScale, tiltA, a, a + 0.85);
      ctx.stroke();
      ctx.restore();
    }

    // Attention: bright orbiting bead outside the ring.
    if (mood === "attention") {
      const a = t * 2.3;
      const bx = Math.cos(a) * 37 * u, by = Math.sin(a) * 37 * 0.92 * u;
      const bp = 0.65 + 0.35 * Math.sin(t * 6.2);
      glow(ctx, bx, by, Math.max(0.7, u * 10 * bp), mint, clamp(0.55 * glowK, 0, 0.8));
      circle(bx, by, u * 3.3 * bp, mint, 0.5);
      circle(bx, by, u * 1.6, ice, 0.95);
    }

    // Happy: ray star flare plus a quick expanding ripple on mood entry.
    if (mood === "happy") {
      const fl = clamp(0.65 + 0.35 * Math.sin(t * 3.1), 0, 1);
      const r0 = u * (coreR + 2.5);
      const r1 = u * (coreR + 9.5 * (0.75 + 0.35 * lit));
      ctx.save();
      ctx.lineCap = "round";
      ctx.lineWidth = Math.max(0.7, u * 1.5);
      ctx.strokeStyle = rgba(ice, 0.5 * fl);
      ctx.beginPath();
      for (let i = 0; i < 8; i++) {
        const ang = i * (TAU / 8) + t * 0.15;
        const len = i % 2 ? r1 * 0.72 : r1;
        ctx.moveTo(Math.cos(ang) * r0, Math.sin(ang) * r0);
        ctx.lineTo(Math.cos(ang) * len, Math.sin(ang) * len);
      }
      ctx.stroke();
      ctx.restore();
      if (typeof f.sinceMood === "number" && f.sinceMood < 1.5) {
        const k = clamp(f.sinceMood / 1.4, 0, 1);
        const ease = 1 - (1 - k) * (1 - k);
        ctx.strokeStyle = rgba(mint, (1 - k) * 0.6);
        ctx.lineWidth = Math.max(0.7, u * 1.6 * (1 - k * 0.6));
        ctx.beginPath();
        ctx.arc(0, 0, u * (20 + 27 * ease), 0, TAU);
        ctx.stroke();
      }
    }

    ctx.restore();
  }

  window.LoomOrbs["particle-ring-core"] = {
    id: "particle-ring-core",
    name: "Particle Ring Core",
    draw,
  };
})();
