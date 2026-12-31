(function () {
  "use strict";

  const { TAU, clamp, rgba, mix, glow } = window.LoomOrbKit;

  function makeRng(seed) {
    let s = seed >>> 0;
    return function () {
      s = (Math.imul(s, 1664525) + 1013904223) >>> 0;
      return s / 4294967296;
    };
  }

  function norm(v) {
    const l = Math.sqrt(v[0] * v[0] + v[1] * v[1] + v[2] * v[2]) || 1;
    return [v[0] / l, v[1] / l, v[2] / l];
  }

  function buildMesh() {
    const phi = (1 + Math.sqrt(5)) / 2;
    const raw = [
      [-1, phi, 0], [1, phi, 0], [-1, -phi, 0], [1, -phi, 0], [0, -1, phi], [0, 1, phi],
      [0, -1, -phi], [0, 1, -phi], [phi, 0, -1], [phi, 0, 1], [-phi, 0, -1], [-phi, 0, 1],
    ];
    const base = raw.map(norm);
    const faces = [
      [0, 11, 5], [0, 5, 1], [0, 1, 7], [0, 7, 10], [0, 10, 11], [1, 5, 9], [5, 11, 4], [11, 10, 2], [10, 7, 6], [7, 1, 8],
      [3, 9, 4], [3, 4, 2], [3, 2, 6], [3, 6, 8], [3, 8, 9], [4, 9, 5], [2, 4, 11], [6, 2, 10], [8, 6, 7], [9, 8, 1],
    ];
    const addEdge = (edges, seen, a, b) => {
      const key = a < b ? a + ":" + b : b + ":" + a;
      if (!seen.has(key)) { seen.add(key); edges.push([a, b]); }
    };
    const coarseEdges = [], cs = new Set();
    for (let i = 0; i < faces.length; i++) {
      const [a, b, c] = faces[i];
      addEdge(coarseEdges, cs, a, b); addEdge(coarseEdges, cs, b, c); addEdge(coarseEdges, cs, c, a);
    }
    const fine = base.map((v) => v.slice()), mids = new Map();
    const midpoint = (a, b) => {
      const key = a < b ? a + ":" + b : b + ":" + a;
      if (mids.has(key)) return mids.get(key);
      const A = base[a], B = base[b], idx = fine.length;
      fine.push(norm([A[0] + B[0], A[1] + B[1], A[2] + B[2]]));
      mids.set(key, idx);
      return idx;
    };
    const fineEdges = [], fs = new Set();
    for (let i = 0; i < faces.length; i++) {
      const [a, b, c] = faces[i];
      const ab = midpoint(a, b), bc = midpoint(b, c), ca = midpoint(c, a);
      addEdge(fineEdges, fs, a, ab); addEdge(fineEdges, fs, a, ca); addEdge(fineEdges, fs, b, ab); addEdge(fineEdges, fs, b, bc);
      addEdge(fineEdges, fs, c, bc); addEdge(fineEdges, fs, c, ca); addEdge(fineEdges, fs, ab, bc); addEdge(fineEdges, fs, ab, ca); addEdge(fineEdges, fs, bc, ca);
    }
    return { coarse: { verts: base, edges: coarseEdges }, fine: { verts: fine, edges: fineEdges } };
  }

  const MESH = buildMesh();

  const GLINTS = (() => {
    const rng = makeRng(0x08a11ce);
    const out = [];
    for (let i = 0; i < 14; i++) {
      out.push({
        a: (i / 14) * TAU + (rng() - 0.5) * 0.35,
        r: 1.04 + rng() * 0.17,
        dir: rng() < 0.5 ? -1 : 1,
        size: 0.016 + rng() * 0.014,
        ph: rng() * TAU,
        tw: 0.9 + rng() * 1.7,
        cross: i % 4 === 0,
      });
    }
    return out;
  })();

  function project(v, R, yaw, pitch, roll) {
    const cy = Math.cos(yaw), sy = Math.sin(yaw);
    const x1 = v[0] * cy + v[2] * sy;
    const z1 = -v[0] * sy + v[2] * cy;
    const cp = Math.cos(pitch), sp = Math.sin(pitch);
    const y2 = v[1] * cp - z1 * sp;
    const z2 = v[1] * sp + z1 * cp;
    const cr = Math.cos(roll), sr = Math.sin(roll);
    const x3 = x1 * cr - y2 * sr;
    const y3 = x1 * sr + y2 * cr;
    const p = 6.5 / (6.5 - z2);
    return [x3 * R * p, y3 * R * p, z2];
  }

  function strokeSegs(ctx, segs, color, alpha, width) {
    if (!segs.length) return;
    ctx.strokeStyle = rgba(color, alpha);
    ctx.lineWidth = width;
    ctx.beginPath();
    for (let i = 0; i < segs.length; i++) {
      const s = segs[i];
      ctx.moveTo(s[0], s[1]);
      ctx.lineTo(s[2], s[3]);
    }
    ctx.stroke();
  }

  function draw(ctx, f) {
    const t = f.t || 0;
    const since = clamp(f.sinceMood || 0, 0, 3600);
    const size = Math.max(8, f.size || 44);
    const R = size * 0.365;
    const e = clamp(f.energy == null ? 0.3 : f.energy, 0, 1);
    const mood = f.mood || "rest";
    const p = f.palette || {};
    const px = f.pointer ? clamp(f.pointer.x || 0, -1, 1) : 0;
    const py = f.pointer ? clamp(f.pointer.y || 0, -1, 1) : 0;
    const offline = !!f.offline;
    const fatal = !!f.fatal;

    let spinMul = 1, energyBase = 0.25 + 0.5 * e, pulseAmp = 0.035, pulseFreq = 1.8, boost = 0, scan = false;
    if (mood === "listen") { spinMul = 0.55; energyBase = 0.28 + 0.42 * e; pulseAmp = 0.045; pulseFreq = 1.15; }
    else if (mood === "think") { spinMul = 2.35; energyBase = 0.45 + 0.45 * e; pulseAmp = 0.03; pulseFreq = 4.5; scan = true; }
    else if (mood === "talk") { spinMul = 1.15; energyBase = 0.55 + 0.42 * e; pulseAmp = 0.13 + 0.06 * e; pulseFreq = 7.2; }
    else if (mood === "happy") { spinMul = 1.45; energyBase = 0.78 + 0.22 * e; pulseAmp = 0.06; pulseFreq = 2.8; boost = 0.22; }
    else if (mood === "concerned") { spinMul = 0.5; energyBase = 0.3 + 0.3 * e; pulseAmp = 0.045; pulseFreq = 1.45; }
    else if (mood === "attention") { spinMul = 1.25; energyBase = 0.55 + 0.4 * e; pulseAmp = 0.055; pulseFreq = 3.2; boost = 0.08; }
    if (offline) { energyBase *= 0.5; spinMul *= 0.5; }
    if (fatal) { energyBase *= 0.5; spinMul *= 0.35; }

    const energy = clamp(energyBase, 0, 1);
    const phaseT = (t - since) + since * spinMul;
    const pulse = Math.sin(t * pulseFreq) * pulseAmp;
    const dim = (offline ? 0.52 : 1) * (fatal ? 0.84 : 1);
    const neg = p.negative || "#ff8a7a";
    const negT = fatal ? 1 : (mood === "concerned" ? 0.78 : 0);
    const ice = negT ? mix(p.ice || "#e6fffa", neg, 0.68 * negT) : (p.ice || "#e6fffa");
    const mint = negT ? mix(p.mint || "#78ffe2", neg, 0.88 * negT) : (p.mint || "#78ffe2");
    const teal = negT ? mix(p.teal || "#28c4b8", neg, 0.82 * negT) : (p.teal || "#28c4b8");
    const deep = negT ? mix(p.deep || "#0e5c60", neg, 0.3 * negT) : (p.deep || "#0e5c60");
    const dark = p.dark || "#061618";

    const geo = R >= 30 ? MESH.fine : MESH.coarse;
    const verts = geo.verts;
    const yaw = 0.6 + phaseT * 0.3 + px * 0.5;
    const pitch = -0.28 + Math.sin(t * 0.35) * 0.1 + py * 0.28;
    const roll = 0.18 + Math.sin(t * 0.22) * 0.06 + px * 0.16;
    const proj = new Array(verts.length);
    for (let i = 0; i < verts.length; i++) proj[i] = project(verts[i], R, yaw, pitch, roll);

    ctx.save();
    ctx.globalAlpha = dim;
    ctx.lineCap = "round";
    ctx.lineJoin = "round";

    const bgR = R * 1.28;
    const bg = ctx.createRadialGradient(0, 0, bgR * 0.06, 0, 0, bgR);
    bg.addColorStop(0, rgba(dark, 0.96));
    bg.addColorStop(0.5, rgba(deep, 0.7));
    bg.addColorStop(0.82, rgba(dark, 0.62));
    bg.addColorStop(1, rgba(dark, 0));
    ctx.fillStyle = bg;
    ctx.beginPath(); ctx.arc(0, 0, bgR, 0, TAU); ctx.fill();

    const halo = ctx.createRadialGradient(0, 0, R * 0.15, 0, 0, R * 1.34);
    halo.addColorStop(0, rgba(teal, 0.2 + 0.24 * energy + boost * 0.22));
    halo.addColorStop(0.58, rgba(mint, 0.05 + 0.08 * energy));
    halo.addColorStop(1, rgba(teal, 0));
    ctx.fillStyle = halo;
    ctx.beginPath(); ctx.arc(0, 0, R * 1.34, 0, TAU); ctx.fill();

    const backFar = [], backNear = [], frontLow = [], frontMid = [], frontHigh = [];
    for (let i = 0; i < geo.edges.length; i++) {
      const A = proj[geo.edges[i][0]], B = proj[geo.edges[i][1]];
      const z = (A[2] + B[2]) * 0.5;
      const seg = [A[0], A[1], B[0], B[1]];
      if (z < -0.32) backFar.push(seg);
      else if (z < 0) backNear.push(seg);
      else if (z < 0.34) frontLow.push(seg);
      else if (z < 0.7) frontMid.push(seg);
      else frontHigh.push(seg);
    }

    const baseW = Math.max(0.72, R * 0.022) * (1 + 0.16 * energy + boost * 0.5);
    strokeSegs(ctx, backFar, teal, 0.1 + 0.06 * energy + boost * 0.04, baseW * 0.85);
    strokeSegs(ctx, backNear, teal, 0.2 + 0.1 * energy, baseW);

    const nodeHalf = clamp(R * (0.044 + 0.014 * energy) + boost * R * 0.02, 1.05, 4.2);
    const rim = Math.max(0.7, R * 0.016);
    const drawVerts = (back) => {
      for (let i = 0; i < proj.length; i++) {
        const pt = proj[i], z = pt[2];
        if (back ? z >= 0 : z < 0) continue;
        const origin = i < 12 ? 1.08 : 0.88;
        const tw = 0.82 + 0.18 * Math.sin(t * (1.6 + energy) + i * 2.17);
        if (back) {
          const h = Math.max(1.0, nodeHalf * origin * (0.62 + 0.22 * (z + 1)));
          const a = (0.22 + 0.26 * (z + 1)) * tw;
          ctx.fillStyle = rgba(dark, 0.72);
          ctx.fillRect(pt[0] - h - rim, pt[1] - h - rim, (h + rim) * 2, (h + rim) * 2);
          ctx.fillStyle = rgba(teal, a);
          ctx.fillRect(pt[0] - h, pt[1] - h, h * 2, h * 2);
        } else {
          const depth = 0.5 + 0.5 * z, col = z > 0.42 ? ice : mint;
          const h = nodeHalf * origin * (0.78 + 0.36 * depth), a = clamp((0.42 + 0.58 * depth) * tw, 0, 1);
          ctx.fillStyle = rgba(dark, 0.8);
          ctx.fillRect(pt[0] - h - rim, pt[1] - h - rim, (h + rim) * 2, (h + rim) * 2);
          ctx.fillStyle = rgba(col, a);
          ctx.fillRect(pt[0] - h, pt[1] - h, h * 2, h * 2);
          if (h > 1.75) {
            const hi = Math.max(1.0, h * 0.72);
            ctx.fillStyle = rgba(ice, 0.78 * a); ctx.fillRect(pt[0] - hi / 2, pt[1] - hi / 2, hi, hi);
          }
        }
      }
    };
    drawVerts(true);

    const coreR = R * 0.78;
    const cg = ctx.createRadialGradient(0, 0, 0, 0, 0, coreR);
    cg.addColorStop(0, rgba(ice, clamp(0.3 + 0.32 * energy + pulse * 1.6 + boost * 0.4, 0, 0.9)));
    cg.addColorStop(0.24, rgba(mint, clamp(0.2 + 0.18 * energy + boost * 0.3, 0, 0.8)));
    cg.addColorStop(0.58, rgba(teal, 0.13 + 0.13 * energy));
    cg.addColorStop(1, rgba(teal, 0));
    ctx.fillStyle = cg;
    ctx.beginPath(); ctx.arc(0, 0, coreR, 0, TAU); ctx.fill();
    glow(ctx, 0, 0, R * (0.34 + 0.06 * energy + pulse), ice, 0.16 + 0.2 * energy + boost * 0.2, 0.2);

    const nh = clamp(R * (0.034 + 0.018 * energy + pulse * 0.22), 1.1, 3.6);
    ctx.fillStyle = rgba(dark, 0.78); ctx.fillRect(-nh - 1.1, -nh - 1.1, (nh + 1.1) * 2, (nh + 1.1) * 2);
    ctx.fillStyle = rgba(ice, 0.9); ctx.fillRect(-nh, -nh, nh * 2, nh * 2);

    if (mood === "happy") {
      const r0 = R * 0.14, r1 = R * (0.3 + 0.05 * Math.sin(t * 3.2)) + pulse * R;
      ctx.save();
      ctx.strokeStyle = rgba(ice, 0.5 + 0.2 * Math.sin(t * 2.4)); ctx.lineWidth = Math.max(0.8, R * 0.018);
      ctx.beginPath();
      for (let i = 0; i < 4; i++) {
        const a = Math.PI / 4 + (i * Math.PI) / 2, c = Math.cos(a), s = Math.sin(a);
        ctx.moveTo(c * r0, s * r0); ctx.lineTo(c * r1, s * r1);
      }
      ctx.stroke();
      ctx.restore();
    }

    strokeSegs(ctx, frontMid, mint, 0.08 + 0.06 * energy, baseW * 4.2);
    strokeSegs(ctx, frontHigh, ice, 0.13 + 0.09 * energy + boost * 0.1, baseW * 4.8);
    strokeSegs(ctx, frontLow, mint, 0.34 + 0.16 * energy + boost * 0.2, baseW * 1.05);
    strokeSegs(ctx, frontMid, mint, 0.55 + 0.2 * energy + boost * 0.25, baseW * 1.3);
    strokeSegs(ctx, frontHigh, ice, 0.82 + 0.15 * energy, baseW * 1.55);

    drawVerts(false);

    if (scan) {
      const si = Math.floor((((phaseT * 2.2) % proj.length) + proj.length) % proj.length);
      const sp = proj[si];
      const sa = sp[2] > -0.15 ? 0.86 : 0.36;
      glow(ctx, sp[0], sp[1], R * 0.24, ice, 0.4 * sa + 0.12, 0.22);
      const hs = Math.max(1.9, nodeHalf * 1.32);
      ctx.fillStyle = rgba(ice, sa);
      ctx.fillRect(sp[0] - hs, sp[1] - hs, hs * 2, hs * 2);
    }

    for (let i = 0; i < GLINTS.length; i++) {
      const g = GLINTS[i], gr = g.r * R;
      const ang = g.a + phaseT * 0.06 * g.dir + px * 0.05;
      const x = Math.cos(ang) * gr + px * R * 0.025, y = Math.sin(ang) * gr * 0.95 + py * R * 0.02;
      const tw = 0.5 + 0.5 * Math.sin(t * g.tw + g.ph);
      const gs = Math.max(0.75, R * g.size * (0.75 + 0.5 * tw)), ga = (0.24 + 0.62 * tw) * (0.5 + 0.5 * energy);
      ctx.fillStyle = rgba(i % 3 === 0 ? ice : mint, ga); ctx.fillRect(x - gs, y - gs, gs * 2, gs * 2);
      if (g.cross && gs > 1.0) {
        const len = gs * (2.4 + tw);
        ctx.strokeStyle = rgba(ice, ga * 0.75); ctx.lineWidth = Math.max(0.65, R * 0.012);
        ctx.beginPath();
        ctx.moveTo(x - len, y); ctx.lineTo(x + len, y);
        ctx.moveTo(x, y - len); ctx.lineTo(x, y + len);
        ctx.stroke();
      }
    }

    if (mood === "attention" || mood === "happy") {
      const age = clamp(since, 0, 10), happy = mood === "happy";
      const angle = (t - age) * 0.85 + age * (happy ? 1.5 : 2.4) + 0.6;
      const bx = Math.cos(angle) * R * 1.17, by = Math.sin(angle) * R * 1.17 * 0.95;
      const bp = 0.7 + 0.3 * Math.sin(t * 6.2);
      const bHalf = clamp(R * (happy ? 0.046 : 0.062), 1.25, 3.6);
      glow(ctx, bx, by, R * (0.15 + 0.04 * bp), ice, (happy ? 0.55 : 0.8) * bp, 0.22);
      ctx.fillStyle = rgba(dark, 0.85);
      ctx.fillRect(bx - bHalf - 1.1, by - bHalf - 1.1, (bHalf + 1.1) * 2, (bHalf + 1.1) * 2);
      ctx.fillStyle = rgba(ice, 0.98); ctx.fillRect(bx - bHalf, by - bHalf, bHalf * 2, bHalf * 2);
      const dur = happy ? 1.8 : 0.95;
      if (age < dur) {
        const u = clamp(age / dur, 0, 1);
        ctx.strokeStyle = rgba(ice, (1 - u) * (happy ? 0.58 : 0.72));
        ctx.lineWidth = Math.max(0.8, R * 0.026 * (1 - 0.4 * u));
        ctx.beginPath(); ctx.arc(0, 0, R * (0.86 + u * 0.44), 0, TAU); ctx.stroke();
      }
    }

    ctx.restore();
  }

  window.LoomOrbs["mesh-pixel-sphere"] = { id: "mesh-pixel-sphere", name: "Mesh Pixel Sphere", draw };
})();
