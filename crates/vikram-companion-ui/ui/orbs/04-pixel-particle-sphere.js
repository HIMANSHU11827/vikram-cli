/* Loom orb renderer — Pixel Particle Sphere
   Voxel-like sphere of pixel squares with depth shading, a glowing core shining
   through the shell, and drifting lanes of sparkle particles. */
(function () {
  "use strict";

  const { TAU, clamp, lerp, rgba, mix, glow } = window.LoomOrbKit;
  window.LoomOrbs = window.LoomOrbs || {};

  // Small seeded PRNG (mulberry32) so the layout is identical every load.
  function makeRng(seed) {
    let a = seed >>> 0;
    return function () {
      a = (a + 0x6d2b79f5) | 0;
      let t = Math.imul(a ^ (a >>> 15), 1 | a);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }

  // Sphere radius / orbit lanes in 100-unit design space (u = size / 100).
  const R_SPHERE = 27;
  const LANES = [
    { rx: 35.5, ry: 12.5, tilt: -0.42 },
    { rx: 34.0, ry: 13.0, tilt: 0.52 },
    { rx: 31.5, ry: 22.0, tilt: -0.16 },
    { rx: 36.5, ry: 16.5, tilt: 0.22 },
  ];

  // Pixel shell: staggered latitude rows of square cells on the unit sphere.
  const CELLS = (() => {
    const rng = makeRng(0x9e3779b1);
    const cells = [];
    for (let r = 0; r < 12; r++) {
      const lat = (-75 + ((r + 0.5) * 150) / 12) * (Math.PI / 180);
      const cl = Math.cos(lat), sl = Math.sin(lat);
      const count = Math.max(5, Math.round(15 * cl));
      const offset = (r % 2) * (Math.PI / count) + rng() * 0.12;
      for (let i = 0; i < count; i++) {
        const lon = offset + (i / count) * TAU + (rng() - 0.5) * 0.1;
        cells.push({
          cl, sl,
          cosLon: Math.cos(lon), sinLon: Math.sin(lon),
          h: lerp(3.55, 4.25, rng()), tw: rng() * TAU,
          twSpeed: lerp(1.4, 3.4, rng()), jit: lerp(-0.06, 0.06, rng()),
        });
      }
    }
    return cells;
  })();

  // Drifting sparkle particles assigned to the orbit lanes.
  const FLOW = (() => {
    const rng = makeRng(0x0f10a7e5);
    const speeds = [1.05, -0.8, 0.62, -0.5];
    const out = [];
    for (let i = 0; i < 34; i++) {
      const lane = LANES[i % LANES.length];
      const rf = lerp(0.88, 1.12, rng());
      out.push({
        a0: rng() * TAU,
        w: speeds[i % speeds.length] * lerp(0.75, 1.25, rng()),
        rx: lane.rx * rf, ry: lane.ry * rf, tilt: lane.tilt,
        size: lerp(0.7, 1.75, rng()), tone: rng(),
        trail: i % 5 === 0 ? 2 : 0, tw: rng() * TAU,
      });
    }
    return out;
  })();

  // Per-mood tuning: [drift speed, pulse amount, pulse rate, brightness].
  const MOODS = {
    rest: [1, 0.06, 1.5, 1],
    listen: [0.72, 0.055, 2.4, 0.96],
    think: [2.3, 0.04, 3.6, 1.05],
    talk: [1.2, 0.2, 7.0, 1.1],
    happy: [1.5, 0.1, 3.3, 1.24],
    concerned: [0.62, 0.06, 1.9, 0.84],
    attention: [0.92, 0.05, 2.1, 1.12],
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
      ice = mix(ice, neg, shift * 0.35); mint = mix(mint, neg, shift * 0.7);
      teal = mix(teal, neg, shift * 0.85); deep = mix(deep, neg, shift * 0.25);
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
    // Depth-shading ramp for front cells: deep → teal → mint → ice.
    const ramp = [mix(deep, teal, 0.3), mix(deep, teal, 0.6), mix(deep, teal, 0.9),
      mix(teal, mint, 0.28), mix(teal, mint, 0.58), mix(teal, mint, 0.88), mix(mint, ice, 0.45), ice];
    // Particle tones: teal → mint → ice.
    const tones = [mix(teal, mint, 0.05), mix(teal, mint, 0.35), mix(teal, mint, 0.68),
      mix(mint, ice, 0.2), mix(mint, ice, 0.55), ice];
    return { mood, ice, mint, teal, deep, dark, speed, bright, alpha: off ? 0.55 : 1, energy, pulse, ramp, tones, t };
  }

  function draw(ctx, f) {
    if (!ctx || !f) return;
    const s = Math.max(8, f.size || 44);
    const u = s / 100;
    const st = resolve(f);
    const { mood, ice, mint, teal, deep, dark, pulse, ramp, tones, t } = st;
    const px = clamp((f.pointer && f.pointer.x) || 0, -1, 1);
    const py = clamp((f.pointer && f.pointer.y) || 0, -1, 1);
    const lit = clamp(0.35 + 0.65 * st.energy, 0, 1);
    const gk = st.bright * (0.72 + 0.42 * lit);
    const shine = clamp(0.3 + 0.7 * lit, 0, 1);
    // Sphere orientation: pointer nudges yaw and tilt slightly.
    const spin = t * 0.42 * st.speed + px * 0.5;
    const cS = Math.cos(spin), sS = Math.sin(spin);
    const tiltX = 0.12 + py * 0.22;
    const cT = Math.cos(tiltX), sT = Math.sin(tiltX);
    const R = R_SPHERE * (1 + (pulse - 1) * 0.35);

    const circle = (x, y, r, color, a) => {
      ctx.fillStyle = rgba(color, a);
      ctx.beginPath(); ctx.arc(x, y, r, 0, TAU); ctx.fill();
    };
    const radial = (r0, r, stops) => {
      const g = ctx.createRadialGradient(0, 0, r0, 0, 0, r);
      for (const [o, c] of stops) g.addColorStop(o, c);
      ctx.fillStyle = g;
      ctx.beginPath(); ctx.arc(0, 0, r, 0, TAU); ctx.fill();
    };

    ctx.save();
    ctx.globalAlpha = (typeof ctx.globalAlpha === "number" ? ctx.globalAlpha : 1) * st.alpha;

    // Soft dark backing circle — never fills the square.
    radial(u * 8, u * 48, [[0, rgba(dark, 0.94)], [0.62, rgba(deep, 0.58)], [1, rgba(dark, 0)]]);

    // Halo and orbit lane guides.
    glow(ctx, px * u * 1.4, py * u * 1.4, u * 47, teal, clamp(0.2 * gk, 0, 0.5));
    glow(ctx, 0, 0, u * R * 1.25, mint, clamp(0.16 * gk, 0, 0.45));
    ctx.lineWidth = Math.max(0.6, u * 0.65);
    for (let i = 0; i < LANES.length; i++) {
      const ln = LANES[i], base = i === 2 ? 0.1 : 0.16;
      ctx.strokeStyle = rgba(i === 2 ? mint : teal, clamp(base + 0.1 * lit, 0, 0.34));
      ctx.beginPath(); ctx.ellipse(0, 0, u * ln.rx, u * ln.ry, ln.tilt, 0, TAU); ctx.stroke();
    }

    function drawFlow(front) {
      for (const q of FLOW) {
        const dir = q.w < 0 ? -1 : 1;
        const th = q.a0 + t * st.speed * q.w;
        const depth = Math.sin(th);
        if ((depth >= 0) !== front) continue;
        const ct = Math.cos(q.tilt), sn = Math.sin(q.tilt);
        const df = front ? 0.5 + 0.5 * depth : 0.2 + 0.24 * (depth + 1);
        const tw = 0.78 + 0.22 * Math.sin(t * (2.3 + q.tone * 1.6) + q.tw);
        const col = tones[Math.min(5, (q.tone * 6) | 0)];
        const par = front ? 1.8 : -1.0, tr = 0.45 * df * tw;
        for (let j = q.trail; j >= 1; j--) {
          const ta = th - dir * j * 0.09;
          const lx = Math.cos(ta) * q.rx, ly = Math.sin(ta) * q.ry;
          circle((lx * ct - ly * sn + px * par) * u, (lx * sn + ly * ct + py * par) * u,
            Math.max(0.42, q.size * 0.55 * (1 - j * 0.2) * u), col, tr / (j + 0.5));
        }
        const lx = Math.cos(th) * q.rx, ly = depth * q.ry;
        circle((lx * ct - ly * sn + px * par) * u, (lx * sn + ly * ct + py * par) * u,
          Math.max(0.5, q.size * (front ? 0.9 + 0.2 * depth : 0.7) * u), col,
          clamp(df * tw * (0.65 + 0.35 * gk), 0, 1));
      }
    }

    // "Think" mode sweeps a bright latitude band down the sphere.
    const scanOn = mood === "think";
    const scanY = scanOn ? (((t * 0.85) % 1) * 2 - 1) * R * 0.9 : 0;
    const scanBand = R * 0.24;

    function drawCells(front) {
      for (const c of CELLS) {
        const x0 = c.cl * c.cosLon, z0 = c.cl * c.sinLon;
        const nx = x0 * cS + z0 * sS;
        const z1 = z0 * cS - x0 * sS;
        const ny = c.sl * cT - z1 * sT;
        const nz = c.sl * sT + z1 * cT;
        if ((nz >= 0) !== front) continue;
        const bulge = 1 + 0.028 * Math.sin(t * c.twSpeed + c.tw);
        const xd = nx * R * bulge, yd = ny * R * bulge;

        if (!front) {
          // Far hemisphere: dim ghost shell visible through the gaps.
          const hb = Math.max(0.4, c.h * (0.62 + 0.1 * nz) * u);
          const x = (xd - px * 0.8) * u, y = (yd - py * 0.8) * u;
          ctx.fillStyle = rgba(ramp[1], 0.14 + 0.15 * (nz + 1));
          ctx.fillRect(x - hb, y - hb, hb * 2, hb * 2);
          continue;
        }
        // Near hemisphere: light from upper-left-front, twinkle and scan boost.
        let b = clamp(nx * -0.45 + ny * -0.55 + nz * 0.7, 0, 1);
        b = clamp(b * (0.92 + 0.12 * lit) + c.jit, 0, 1);
        if (scanOn) {
          const d = Math.abs(yd - scanY);
          if (d < scanBand) b = Math.min(1, b + 0.6 * (1 - d / scanBand));
        }
        b = clamp(b * (0.86 + 0.14 * Math.sin(t * c.twSpeed + c.tw)), 0, 1);
        const sizeK = 1 + 0.05 * Math.sin(t * c.twSpeed * 0.7 + c.tw);
        const h = Math.max(0.45, c.h * (0.8 + 0.24 * nz) * sizeK * u);
        const x = (xd + px * 0.9) * u, y = (yd + py * 0.9) * u;
        ctx.fillStyle = rgba(ramp[Math.min(7, (b * 8) | 0)], clamp((0.62 + 0.42 * b) * (0.8 + 0.2 * gk), 0, 1));
        ctx.fillRect(x - h, y - h, h * 2, h * 2);
      }
    }

    // Back half: flow particles behind the sphere, then the far pixel shell.
    drawFlow(false); drawCells(false);

    // Inner shadow keeps the far shell from showing through the core.
    radial(u * R * 0.2, u * R * 1.04, [[0, rgba(dark, 0.86)], [0.72, rgba(deep, 0.6)], [1, rgba(dark, 0)]]);

    // Glowing core beneath the front shell.
    const coreR = R * 0.5;
    glow(ctx, 0, 0, u * R, mint, clamp(0.46 * gk, 0, 0.75));
    glow(ctx, 0, 0, u * R * 0.6, ice, clamp(0.4 * gk, 0, 0.7));
    radial(0, u * coreR, [[0, rgba(ice, 0.98)], [0.4, rgba(mint, 0.88)], [0.8, rgba(teal, 0.62)], [1, rgba(teal, 0)]]);

    // Front pixel shell, then the core light bleeding over it.
    drawCells(true);
    radial(0, u * R * 1.02, [[0, rgba(ice, clamp(0.32 * shine * gk, 0, 0.6))],
      [0.32, rgba(mint, clamp(0.2 * shine * gk, 0, 0.45))], [0.72, rgba(teal, 0.06)], [1, rgba(teal, 0)]]);
    const dotR = Math.max(0.7, u * 3.1 * pulse);
    glow(ctx, 0, 0, dotR * 4.2, ice, clamp(0.6 * gk, 0, 0.85));
    circle(0, 0, dotR, ice, 0.95);

    // Front half: flow particles over the sphere.
    drawFlow(true);

    // Mood-specific accents. Attention: bright orbiting bead outside the sphere.
    if (mood === "attention") {
      const a = t * 2.3;
      const bx = Math.cos(a) * 37 * u, by = Math.sin(a) * 37 * 0.92 * u;
      const bp = 0.65 + 0.35 * Math.sin(t * 6.2);
      glow(ctx, bx, by, Math.max(0.7, u * 10 * bp), mint, clamp(0.55 * gk, 0, 0.8));
      circle(bx, by, u * 3.3 * bp, mint, 0.5);
      circle(bx, by, u * 1.6, ice, 0.95);
    }

    // Happy: eight-point flare just off the shell plus an expanding ripple.
    if (mood === "happy") {
      const fl = 0.62 + 0.38 * Math.sin(t * 3.2);
      const r0 = u * R * 1.16, r1 = u * R * (1.36 + 0.14 * lit);
      ctx.save();
      ctx.lineCap = "round";
      ctx.lineWidth = Math.max(0.7, u * 1.5);
      ctx.strokeStyle = rgba(ice, 0.5 * fl);
      ctx.beginPath();
      for (let i = 0; i < 8; i++) {
        const ang = i * (TAU / 8) + t * 0.2;
        const len = i % 2 ? r1 * 0.8 : r1;
        ctx.moveTo(Math.cos(ang) * r0, Math.sin(ang) * r0);
        ctx.lineTo(Math.cos(ang) * len, Math.sin(ang) * len);
      }
      ctx.stroke();
      ctx.restore();
      if (typeof f.sinceMood === "number" && f.sinceMood < 1.5) {
        const k = clamp(f.sinceMood / 1.4, 0, 1), ease = 1 - (1 - k) * (1 - k);
        ctx.strokeStyle = rgba(mint, (1 - k) * 0.6);
        ctx.lineWidth = Math.max(0.7, u * 1.6 * (1 - k * 0.6));
        ctx.beginPath();
        ctx.arc(0, 0, u * R * (1.06 + 0.42 * ease), 0, TAU);
        ctx.stroke();
      }
    }

    ctx.restore();
  }

  window.LoomOrbs["pixel-particle-sphere"] = {
    id: "pixel-particle-sphere",
    name: "Pixel Particle Sphere",
    draw,
  };
})();
