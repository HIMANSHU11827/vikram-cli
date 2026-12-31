(function () {
  "use strict";

  const K = window.LoomOrbKit;
  const { TAU, clamp, mix, rgba, glow, hexToRgb } = K;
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
  const rng = mulberry32(0x9e3779b9);

  // ---- Precomputed unit-sphere data ----
  const LAND = [];       // dense, brighter cluster points suggesting continents
  const OCEAN = [];      // sparse lattice of pixels/dots over the rest of the sphere
  const GRID_LINES = []; // 5 latitude parallels (index 2 = equator) + 8 meridians
  const ORB_PHASES = [0.5, 3.7];
  const norm3 = (v) => { const l = Math.hypot(v[0], v[1], v[2]) || 1; return [v[0] / l, v[1] / l, v[2] / l]; };
  const cross3 = (a, b) => [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];

  for (let b = 0; b < 10; b++) {
    // Blob centers spread over the sphere with a jittered golden-angle spiral.
    const lat = Math.asin(clamp(1 - ((b + 0.5) / 10) * 2, -1, 1));
    const lon = b * 2.399963 + (rng() - 0.5) * 0.9;
    const c = [Math.cos(lat) * Math.cos(lon), Math.sin(lat), Math.cos(lat) * Math.sin(lon)];
    const t1 = norm3(cross3(c, Math.abs(c[1]) > 0.9 ? [1, 0, 0] : [0, 1, 0]));
    const t2 = cross3(c, t1);
    const radius = 0.34 + rng() * 0.3;
    const count = 14 + Math.floor(rng() * 9);
    for (let i = 0; i < count; i++) {
      const core = rng() < 0.58;
      const rr = radius * (core ? Math.sqrt(rng()) * 0.52 : 0.45 + Math.sqrt(rng()) * 0.55);
      const u = rng() * TAU, cu = Math.cos(rr), su = Math.sin(rr);
      const du = Math.cos(u), dv = Math.sin(u), pick = rng();
      LAND.push({
        x: c[0] * cu + (t1[0] * du + t2[0] * dv) * su,
        y: c[1] * cu + (t1[1] * du + t2[1] * dv) * su,
        z: c[2] * cu + (t1[2] * du + t2[2] * dv) * su,
        core, square: rng() < 0.42,
        colorIdx: pick < 0.5 ? 0 : pick < 0.82 ? 1 : 2,
        ph: rng() * TAU, tw: 1.4 + rng() * 1.8,
      });
    }
  }
  for (let i = 0; i < 64; i++) {
    const y = 1 - ((i + 0.5) / 64) * 2, r = Math.sqrt(Math.max(0, 1 - y * y));
    const th = i * 2.399963229728653;
    OCEAN.push({
      x: Math.cos(th) * r, y, z: Math.sin(th) * r,
      square: rng() < 0.5, ph: rng() * TAU, tw: 0.9 + rng() * 1.4,
    });
  }
  for (let li = 0; li < 5; li++) {
    const lat = ((-60 + li * 30) * Math.PI) / 180, y = Math.sin(lat), r = Math.cos(lat), pts = [];
    for (let i = 0; i <= 36; i++) { const a = (i / 36) * TAU; pts.push([Math.cos(a) * r, y, Math.sin(a) * r]); }
    GRID_LINES.push(pts);
  }
  for (let mi = 0; mi < 8; mi++) {
    const lon = ((mi * 45 + 22.5) * Math.PI) / 180, cl = Math.cos(lon), sl = Math.sin(lon), pts = [];
    for (let i = 0; i <= 24; i++) { const a = (i / 24) * Math.PI, r = Math.sin(a); pts.push([cl * r, Math.cos(a), sl * r]); }
    GRID_LINES.push(pts);
  }

  // yaw multiplies the base 0.55 rad/s rotation; pulse is the breathing rate.
  const MOODS = {
    rest: { yaw: 1.0, scan: 1.0, pulse: 1.6, glow: 0.62, rPulse: 0.012 },
    listen: { yaw: 0.6, scan: 0.55, pulse: 1.0, glow: 0.62, rPulse: 0.008 },
    think: { yaw: 3.0, scan: 2.6, pulse: 2.4, glow: 0.72, rPulse: 0.012 },
    talk: { yaw: 0.85, scan: 1.0, pulse: 5.4, glow: 0.85, rPulse: 0.035 },
    happy: { yaw: 1.35, scan: 1.25, pulse: 2.4, glow: 0.95, rPulse: 0.014 },
    concerned: { yaw: 0.35, scan: 0.5, pulse: 1.2, glow: 0.48, rPulse: 0.008 },
    attention: { yaw: 1.15, scan: 1.1, pulse: 2.2, glow: 0.9, rPulse: 0.012 },
  };

  function moodState(f) {
    const mood = f.mood && MOODS[f.mood] ? f.mood : "rest";
    const def = MOODS[mood], e = clamp(f.energy == null ? 0.35 : f.energy, 0, 1);
    let yaw = def.yaw * (0.85 + e * 0.3), scan = def.scan;
    let glowAmp = def.glow * (0.9 + e * 0.2), bright = 1, tint = 0, flare = 0, bead = 0;
    if (mood === "happy") { flare = 1; bright = 1.16; bead = 0.4; }
    else if (mood === "concerned") { tint = 0.62; bright = 0.88; }
    else if (mood === "attention") bead = 1;
    if (f.fatal) {
      tint = Math.max(tint, 0.9); bright *= 0.66; glowAmp *= 0.7;
      yaw *= 0.3; scan *= 0.3; flare = 0; bead *= 0.4;
    }
    if (f.offline) { bright *= 0.55; glowAmp *= 0.6; yaw *= 0.45; scan *= 0.45; bead *= 0.6; }
    const entry = clamp((f.sinceMood == null ? 1 : f.sinceMood) / 0.45, 0, 1);
    const pulseRate = mood === "talk" ? def.pulse + e * 1.6 : def.pulse;
    return {
      yaw, scan, glowAmp, bright, tint, rPulse: def.rPulse,
      pulse: 0.5 + 0.5 * Math.sin((f.t || 0) * pulseRate),
      flare: flare * (0.55 + 0.45 * entry),
      bead: bead * (0.6 + 0.4 * entry),
    };
  }

  function tintColors(P, tint) {
    const pick = (c) => (tint > 0.001 ? mix(c, P.negative || "#ff6b6b", tint) : hexToRgb(c));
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
    const m = moodState(f), cols = tintColors(P, m.tint);
    const ptr = f.pointer || { x: 0, y: 0 };
    const px = clamp(+ptr.x || 0, -1, 1), py = clamp(+ptr.y || 0, -1, 1);
    const R = size * 0.335, pulse = m.pulse, coreK = 1 + m.rPulse * pulse, dim = m.bright;
    const pointCols = [cols.ice, cols.mint, cols.accent];
    const coreCol = mix(cols.ice, [255, 255, 255], 0.6);

    // Orientation: yaw spin, fixed axial tilt, gentle wobble and pointer nudges.
    const yaw = t * 0.55 * m.yaw + px * 0.45 + 0.7;
    const tilt = -0.36 + 0.06 * Math.sin(t * 0.3) + py * 0.18;
    const pitch = 0.14 + py * 0.28 + 0.04 * Math.sin(t * 0.27);
    const cY = Math.cos(yaw), sY = Math.sin(yaw), cT = Math.cos(tilt), sT = Math.sin(tilt);
    const cP = Math.cos(pitch), sP = Math.sin(pitch);
    const out = { x: 0, y: 0, z: 0 };
    const project = (x, y, z) => {
      const x1 = x * cY + z * sY, z1 = z * cY - x * sY;
      const x2 = x1 * cT - y * sT, y2 = x1 * sT + y * cT;
      const y3 = y2 * cP - z1 * sP, z3 = y2 * sP + z1 * cP;
      const persp = 1 + 0.1 * z3;
      out.x = x2 * R * persp; out.y = y3 * R * persp; out.z = z3;
      return out;
    };

    // Orbit ring: back half drawn behind the globe, front half in front.
    const ringRx = size * 0.41, ringRy = size * 0.12, ringTilt = -0.38 + 0.07 * Math.sin(t * 0.3) - py * 0.14;
    const drawOrbit = (front) => {
      ctx.save();
      ctx.rotate(ringTilt);
      ctx.strokeStyle = rgba(cols.accent, (front ? 0.46 + 0.28 * m.bead : 0.2) * m.glowAmp * dim);
      ctx.lineWidth = Math.max(0.8, size * (front ? 0.006 : 0.0045));
      ctx.beginPath();
      if (front) ctx.ellipse(0, 0, ringRx, ringRy, 0, 0, Math.PI);
      else ctx.ellipse(0, 0, ringRx, ringRy, 0, Math.PI, TAU);
      ctx.stroke(); ctx.restore();
    };

    const drawGrid = (frontPass) => {
      for (let li = 0; li < GRID_LINES.length; li++) {
        const pts = GRID_LINES[li], equator = li === 2;
        ctx.beginPath();
        let pen = false;
        for (let i = 0; i < pts.length; i++) {
          const p = pts[i], q = project(p[0], p[1], p[2]);
          if (frontPass && q.z <= 0) { pen = false; continue; }
          if (pen) ctx.lineTo(q.x, q.y); else { ctx.moveTo(q.x, q.y); pen = true; }
        }
        if (frontPass) {
          ctx.strokeStyle = rgba(cols.mint, (equator ? 0.34 : 0.24) * m.glowAmp * dim);
          ctx.lineWidth = Math.max(0.7, size * (equator ? 0.0075 : 0.005));
        } else {
          ctx.strokeStyle = rgba(cols.teal, 0.2 * m.glowAmp * dim);
          ctx.lineWidth = Math.max(0.6, size * 0.004);
        }
        ctx.stroke();
      }
    };

    const drawPoints = (front) => {
      // Sparse ocean lattice pixels.
      for (let i = 0; i < OCEAN.length; i++) {
        const p = OCEAN[i], q = project(p.x, p.y, p.z);
        if ((q.z > 0) !== front) continue;
        const d01 = (q.z + 1) * 0.5, tw = 0.72 + 0.28 * Math.sin(t * p.tw + p.ph);
        const al = clamp((0.2 + 0.42 * d01) * tw * 0.62 * dim, 0, 1);
        if (al < 0.02) continue;
        ctx.fillStyle = rgba(cols.teal, al);
        if (p.square) {
          const s = Math.max(1, size * 0.011);
          ctx.fillRect(q.x - s * 0.5, q.y - s * 0.5, s, s);
        } else {
          ctx.beginPath();
          ctx.arc(q.x, q.y, Math.max(0.55, size * 0.0042), 0, TAU);
          ctx.fill();
        }
      }
      // Dense continent clusters (dots + pixel squares), depth-shaded.
      for (let i = 0; i < LAND.length; i++) {
        const p = LAND[i], q = project(p.x, p.y, p.z);
        if ((q.z > 0) !== front) continue;
        const d01 = (q.z + 1) * 0.5;
        if (!front && d01 < 0.2) continue;
        const depth = front ? 0.52 + 0.48 * d01 : 0.14 + 0.2 * d01;
        const tw = 0.84 + 0.16 * Math.sin(t * p.tw + p.ph);
        const al = clamp(depth * tw * (p.core ? 1.16 : 0.82) * dim, 0, 1);
        if (al < 0.02) continue;
        const k = front ? 1 : 0.78;
        ctx.fillStyle = rgba(pointCols[p.colorIdx], al);
        if (p.square) {
          const s = Math.max(1.4, size * (p.core ? 0.022 : 0.016)) * k;
          ctx.fillRect(q.x - s * 0.5, q.y - s * 0.5, s, s);
        } else {
          const r = Math.max(0.7, size * (p.core ? 0.0105 : 0.0078)) * k;
          ctx.beginPath(); ctx.arc(q.x, q.y, r, 0, TAU); ctx.fill();
        }
      }
    };

    ctx.save();
    try {
      drawBacking(ctx, size, P, dim);

      // Holographic halo behind the globe.
      glow(ctx, 0, 0, size * 0.47, cols.teal, 0.26 * m.glowAmp * dim);
      glow(ctx, 0, 0, size * 0.27 * coreK, cols.accent, 0.34 * m.glowAmp * dim);
      glow(ctx, 0, 0, size * 0.15 * coreK, cols.mint, 0.46 * m.glowAmp * dim * (0.85 + 0.3 * pulse));
      drawOrbit(false);

      // Thin hologram shell boundary.
      ctx.strokeStyle = rgba(cols.teal, 0.16 * m.glowAmp * dim);
      ctx.lineWidth = Math.max(0.7, size * 0.006);
      ctx.beginPath(); ctx.arc(0, 0, R * (1 + m.rPulse * pulse * 0.5), 0, TAU); ctx.stroke();

      drawGrid(false); drawPoints(false); drawPoints(true); drawGrid(true);

      // Sweeping latitude scan ring.
      const latS = Math.sin(t * 0.6 * m.scan + 0.6) * 1.08;
      const sy = Math.sin(latS), sr = Math.cos(latS);
      ctx.beginPath();
      for (let i = 0; i <= 44; i++) {
        const a = (i / 44) * TAU, q = project(Math.cos(a) * sr, sy, Math.sin(a) * sr);
        if (i === 0) ctx.moveTo(q.x, q.y); else ctx.lineTo(q.x, q.y);
      }
      ctx.strokeStyle = rgba(cols.ice, (0.38 + 0.22 * m.glowAmp) * dim);
      ctx.lineWidth = Math.max(0.9, size * 0.009);
      ctx.stroke();

      drawOrbit(true);

      // Orbit beads (one pixel square, one dot).
      const cr = Math.cos(ringTilt), sr2 = Math.sin(ringTilt);
      const orbA = t * 0.72 * m.yaw + px * 0.3;
      for (let i = 0; i < ORB_PHASES.length; i++) {
        const a = orbA + ORB_PHASES[i];
        const lx = ringRx * Math.cos(a), ly = ringRy * Math.sin(a);
        const bx = lx * cr - ly * sr2, by = lx * sr2 + ly * cr, front = Math.sin(a) > 0;
        const rad = Math.max(2, size * 0.022) * (1 + 0.8 * m.bead) * (front ? 1 : 0.75);
        const al = clamp((front ? 0.95 : 0.5) * dim, 0, 1);
        if (front) glow(ctx, bx, by, rad * 3.4, cols.accent, 0.5 * m.glowAmp * al * (0.55 + 0.45 * m.bead));
        ctx.fillStyle = rgba(i === 0 ? cols.ice : cols.accent, al);
        if (i === 0) {
          ctx.fillRect(bx - rad * 0.5, by - rad * 0.5, rad, rad);
        } else {
          ctx.beginPath(); ctx.arc(bx, by, rad * 0.5, 0, TAU); ctx.fill();
        }
      }

      // Small bright core with ring and optional flare.
      glow(ctx, 0, 0, size * 0.1 * coreK, cols.ice, 0.85 * m.glowAmp * dim, 0.2);
      ctx.strokeStyle = rgba(cols.ice, 0.5 * m.glowAmp * dim);
      ctx.lineWidth = Math.max(0.8, size * 0.009);
      ctx.beginPath(); ctx.arc(0, 0, size * 0.082 * coreK, 0, TAU); ctx.stroke();
      ctx.fillStyle = rgba(coreCol, clamp(0.95 * dim, 0, 1));
      ctx.beginPath(); ctx.arc(0, 0, size * (0.03 + 0.006 * pulse) * coreK, 0, TAU); ctx.fill();

      const fl = clamp(m.flare + m.bead * 0.35, 0, 1.4);
      if (fl > 0.02) {
        const len = size * (0.12 + 0.05 * pulse) * fl, th = Math.max(0.8, size * 0.008);
        ctx.fillStyle = rgba(coreCol, clamp(0.45 * fl * dim, 0, 1));
        ctx.fillRect(-len, -th * 0.5, len * 2, th);
        ctx.fillRect(-th * 0.5, -len, th, len * 2);
      }
    } finally {
      ctx.restore();
    }
  }

  window.LoomOrbs["holographic-globe"] = { id: "holographic-globe", name: "Holographic Globe", draw };
})();
