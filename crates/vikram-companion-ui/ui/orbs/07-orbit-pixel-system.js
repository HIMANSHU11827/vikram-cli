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

  function orbitPoint(u, rx, ry, rot) {
    const x = Math.cos(u) * rx;
    const y = Math.sin(u) * ry;
    const c = Math.cos(rot);
    const s = Math.sin(rot);
    return { x: x * c - y * s, y: x * s + y * c, depth: Math.sin(u) };
  }

  const DUST = (() => {
    const rng = makeRng(0x07c0ffee);
    const out = [];
    for (let i = 0; i < 16; i++) {
      out.push({
        a: rng() * TAU,
        r: 0.34 + rng() * 0.72,
        spd: (0.4 + rng() * 0.9) * (rng() < 0.5 ? -1 : 1),
        ph: rng() * TAU,
        tw: 0.7 + rng() * 1.5,
        s: 0.016 + rng() * 0.012,
        hot: rng() < 0.3,
      });
    }
    return out;
  })();

  const ORBITS = [
    { rx: 1.0, ry: 0.42, rot: -0.36, phase: 0.35, speed: 0.62, dir: 1, color: 0, dash: "short", tilt: 1 },
    { rx: 0.84, ry: 0.56, rot: 0.58, phase: 2.5, speed: 0.86, dir: -1, color: 1, dash: "arc", tilt: -1 },
    { rx: 0.68, ry: 0.32, rot: 1.08, phase: 4.3, speed: 1.08, dir: 1, color: 0, dash: "long", tilt: 1 },
    { rx: 0.52, ry: 0.36, rot: -1.02, phase: 1.3, speed: 1.32, dir: -1, color: 1, dash: "arc", tilt: -1 },
  ];

  function draw(ctx, f) {
    const t = f.t || 0;
    const since = clamp(f.sinceMood || 0, 0, 3600);
    const size = Math.max(8, f.size || 44);
    const R = size * 0.38;
    const e = clamp(f.energy == null ? 0.3 : f.energy, 0, 1);
    const mood = f.mood || "rest";
    const p = f.palette || {};
    const px = f.pointer ? clamp(f.pointer.x || 0, -1, 1) : 0;
    const py = f.pointer ? clamp(f.pointer.y || 0, -1, 1) : 0;
    const offline = !!f.offline;
    const fatal = !!f.fatal;

    let speed = 1;
    let energyBase = 0.25 + 0.5 * e;
    let pulseAmp = 0.04;
    let pulseFreq = 1.8;
    let boost = 0;
    let scan = false;
    if (mood === "listen") { speed = 0.55; energyBase = 0.3 + 0.42 * e; pulseAmp = 0.05; pulseFreq = 1.15; }
    else if (mood === "think") { speed = 1.9; energyBase = 0.5 + 0.4 * e; pulseAmp = 0.03; pulseFreq = 4.4; scan = true; }
    else if (mood === "talk") { speed = 1.15; energyBase = 0.55 + 0.42 * e; pulseAmp = 0.12 + 0.07 * e; pulseFreq = 7.2; }
    else if (mood === "happy") { speed = 1.35; energyBase = 0.76 + 0.24 * e; pulseAmp = 0.07; pulseFreq = 2.8; boost = 0.2; }
    else if (mood === "concerned") { speed = 0.6; energyBase = 0.3 + 0.3 * e; pulseAmp = 0.045; pulseFreq = 1.45; }
    else if (mood === "attention") { speed = 1.08; energyBase = 0.55 + 0.4 * e; pulseAmp = 0.06; pulseFreq = 3.4; boost = 0.08; }
    if (offline) { energyBase *= 0.5; speed *= 0.5; }
    if (fatal) { energyBase *= 0.5; speed *= 0.35; }

    const energy = clamp(energyBase, 0, 1);
    const phaseT = (t - since) + since * speed;
    const pulse = Math.sin(t * pulseFreq) * pulseAmp;
    const dim = (offline ? 0.52 : 1) * (fatal ? 0.84 : 1);
    const neg = p.negative || "#ff8a7a";
    const negT = fatal ? 1 : (mood === "concerned" ? 0.78 : 0);
    const ice = negT ? mix(p.ice || "#e6fffa", neg, 0.68 * negT) : (p.ice || "#e6fffa");
    const mint = negT ? mix(p.mint || "#78ffe2", neg, 0.88 * negT) : (p.mint || "#78ffe2");
    const teal = negT ? mix(p.teal || "#28c4b8", neg, 0.82 * negT) : (p.teal || "#28c4b8");
    const deep = negT ? mix(p.deep || "#0e5c60", neg, 0.3 * negT) : (p.deep || "#0e5c60");
    const dark = p.dark || "#061618";

    ctx.save();
    ctx.globalAlpha = dim;

    const bgR = R * 1.25;
    const bg = ctx.createRadialGradient(0, 0, bgR * 0.06, 0, 0, bgR);
    bg.addColorStop(0, rgba(dark, 0.96));
    bg.addColorStop(0.5, rgba(deep, 0.7));
    bg.addColorStop(0.82, rgba(dark, 0.62));
    bg.addColorStop(1, rgba(dark, 0));
    ctx.fillStyle = bg;
    ctx.beginPath(); ctx.arc(0, 0, bgR, 0, TAU); ctx.fill();

    const halo = ctx.createRadialGradient(0, 0, R * 0.1, 0, 0, R * 1.3);
    halo.addColorStop(0, rgba(teal, 0.2 + 0.24 * energy + boost * 0.25));
    halo.addColorStop(0.55, rgba(mint, 0.06 + 0.08 * energy));
    halo.addColorStop(1, rgba(teal, 0));
    ctx.fillStyle = halo;
    ctx.beginPath(); ctx.arc(0, 0, R * 1.3, 0, TAU); ctx.fill();

    for (let i = 0; i < DUST.length; i++) {
      const d = DUST[i];
      const a = d.a + phaseT * 0.05 * d.spd;
      const x = Math.cos(a) * d.r * R;
      const y = Math.sin(a) * d.r * R * 0.86;
      const tw = 0.5 + 0.5 * Math.sin(t * d.tw + d.ph);
      const s = Math.max(0.75, R * d.s);
      ctx.fillStyle = rgba(d.hot ? ice : mint, (0.16 + 0.5 * tw) * (0.45 + 0.55 * energy));
      ctx.fillRect(x - s / 2, y - s / 2, s, s);
    }

    const tickOuter = R * 1.1;
    ctx.save();
    ctx.rotate(phaseT * 0.04);
    ctx.lineCap = "butt";
    ctx.strokeStyle = rgba(mint, 0.24 + 0.22 * energy);
    ctx.lineWidth = Math.max(0.65, R * 0.014);
    ctx.beginPath();
    for (let i = 0; i < 16; i++) {
      if (i % 4 === 0) continue;
      const a = (i / 16) * TAU;
      const c = Math.cos(a), s = Math.sin(a);
      ctx.moveTo(c * tickOuter, s * tickOuter);
      ctx.lineTo(c * (tickOuter + R * 0.055), s * (tickOuter + R * 0.055));
    }
    ctx.stroke();
    ctx.strokeStyle = rgba(ice, 0.44 + 0.36 * energy + boost * 0.4);
    ctx.lineWidth = Math.max(0.8, R * 0.022);
    ctx.beginPath();
    for (let i = 0; i < 16; i += 4) {
      const a = (i / 16) * TAU;
      const c = Math.cos(a), s = Math.sin(a);
      ctx.moveTo(c * (tickOuter - R * 0.015), s * (tickOuter - R * 0.015));
      ctx.lineTo(c * (tickOuter + R * 0.105), s * (tickOuter + R * 0.105));
    }
    ctx.stroke();
    ctx.restore();

    ctx.save();
    ctx.translate(px * R * 0.035, py * R * 0.035);

    const lw = Math.max(0.75, R * 0.022);
    const nodes = [];
    for (let i = 0; i < ORBITS.length; i++) {
      const o = ORBITS[i];
      const rx = o.rx * R;
      const ry = o.ry * R;
      const rot = o.rot + Math.sin(phaseT * 0.23 + o.phase) * 0.06 + (px * 0.14 + py * 0.05) * o.tilt;
      const lineCol = o.color === 0 ? mint : teal;
      const hiCol = o.color === 0 ? ice : mint;

      ctx.save();
      ctx.rotate(rot);
      ctx.lineCap = "round";
      ctx.strokeStyle = rgba(dark, 0.78);
      ctx.lineWidth = lw * 3.1;
      ctx.beginPath(); ctx.ellipse(0, 0, rx, ry, 0, 0, TAU); ctx.stroke();
      ctx.strokeStyle = rgba(lineCol, 0.34 + 0.3 * energy + boost * 0.25);
      ctx.lineWidth = lw;
      ctx.beginPath(); ctx.ellipse(0, 0, rx, ry, 0, 0, TAU); ctx.stroke();

      if (o.dash === "arc") {
        const len = 0.72 + 0.3 * energy + (scan ? 0.18 : 0);
        const start = phaseT * o.speed * 0.82 * o.dir * (scan ? 1.35 : 1) + o.phase * 1.7;
        ctx.strokeStyle = rgba(hiCol, 0.16 + 0.12 * energy + boost * 0.12);
        ctx.lineWidth = lw * 4.6;
        ctx.beginPath(); ctx.ellipse(0, 0, rx, ry, 0, start, start + len); ctx.stroke();
        ctx.strokeStyle = rgba(hiCol, 0.86);
        ctx.lineWidth = lw * 1.35;
        ctx.beginPath(); ctx.ellipse(0, 0, rx, ry, 0, start, start + len); ctx.stroke();
      } else {
        const shortDash = o.dash === "short";
        const d1 = shortDash ? Math.max(1.0, R * 0.045) : Math.max(2.2, R * 0.14);
        const d2 = shortDash ? Math.max(1.6, R * 0.075) : Math.max(1.8, R * 0.1);
        ctx.setLineDash([d1, d2]);
        ctx.lineDashOffset = -phaseT * o.speed * R * 0.11 * o.dir;
        ctx.strokeStyle = rgba(hiCol, 0.62 + 0.2 * energy);
        ctx.lineWidth = lw * 1.1;
        ctx.beginPath(); ctx.ellipse(0, 0, rx, ry, 0, 0, TAU); ctx.stroke();
        ctx.setLineDash([]);
      }
      ctx.restore();

      const speedU = o.speed * 0.95 * o.dir;
      nodes.push({ i, k: 0, u: o.phase + phaseT * speedU, rx, ry, rot, travel: o.dir });
      nodes.push({ i, k: 1, u: o.phase + 2.55 - phaseT * speedU * 1.38, rx, ry, rot, travel: -o.dir });
    }

    const coreR = R * (0.13 + 0.035 * energy + pulse * 0.6);
    glow(ctx, 0, 0, R * (0.46 + 0.1 * energy + pulse), teal, 0.46 + 0.22 * energy + boost * 0.2, 0.2);
    glow(ctx, 0, 0, coreR * 2.8, mint, 0.62 + 0.24 * energy, 0.24);
    ctx.fillStyle = rgba(dark, 0.92);
    ctx.beginPath(); ctx.arc(0, 0, coreR * 1.55, 0, TAU); ctx.fill();
    ctx.strokeStyle = rgba(deep, 0.85);
    ctx.lineWidth = Math.max(0.8, R * 0.024);
    ctx.beginPath(); ctx.arc(0, 0, coreR * 1.4, 0, TAU); ctx.stroke();
    const cg = ctx.createRadialGradient(0, 0, 0, 0, 0, coreR);
    cg.addColorStop(0, rgba(ice, 1));
    cg.addColorStop(0.34, rgba(mint, 0.95));
    cg.addColorStop(0.72, rgba(teal, 0.66));
    cg.addColorStop(1, rgba(teal, 0));
    ctx.fillStyle = cg;
    ctx.beginPath(); ctx.arc(0, 0, coreR, 0, TAU); ctx.fill();
    const hot = Math.max(1.5, coreR * 0.56);
    ctx.fillStyle = rgba(ice, 0.96);
    ctx.fillRect(-hot / 2, -hot / 2, hot, hot);

    if (mood === "happy") {
      const flareLen = coreR * (2.25 + 0.45 * Math.sin(t * 2.6));
      ctx.save();
      ctx.strokeStyle = rgba(ice, 0.58 + 0.16 * Math.sin(t * 2.4));
      ctx.lineWidth = Math.max(0.8, R * 0.02);
      ctx.lineCap = "round";
      ctx.beginPath();
      for (let i = 0; i < 4; i++) {
        const a = Math.PI / 4 + (i * Math.PI) / 2;
        const c = Math.cos(a), s = Math.sin(a);
        ctx.moveTo(c * coreR * 1.15, s * coreR * 1.15);
        ctx.lineTo(c * flareLen, s * flareLen);
      }
      ctx.stroke();
      ctx.restore();
    }

    nodes.sort((a, b) => Math.sin(a.u) - Math.sin(b.u));
    const nodeBase = clamp(R * (0.044 + 0.016 * energy), 1.25, 4.0) * (1 + boost * 0.75);
    const rim = Math.max(0.8, R * 0.02);
    for (let n = 0; n < nodes.length; n++) {
      const nd = nodes[n];
      const main = nd.k === 0;
      const pt = orbitPoint(nd.u, nd.rx, nd.ry, nd.rot);
      const front = 0.5 + 0.5 * pt.depth;
      const alpha = 0.38 + 0.62 * front;
      const half = Math.max(1.05, nodeBase * (main ? 1 : 0.62) * (0.82 + 0.24 * front));
      const col = nd.i % 2 === 0 ? (front > 0.35 ? ice : mint) : (front > 0.6 ? mint : teal);
      const tailCount = main ? 2 : 1;
      for (let k = 1; k <= tailCount; k++) {
        const tp = orbitPoint(nd.u - nd.travel * k * (main ? 0.085 : 0.075), nd.rx, nd.ry, nd.rot);
        const ts = Math.max(0.85, half * (main ? 0.55 : 0.7) * (1 - k * 0.16));
        ctx.fillStyle = rgba(col, alpha * (0.38 - k * 0.12));
        ctx.fillRect(tp.x - ts, tp.y - ts, ts * 2, ts * 2);
      }
      ctx.fillStyle = rgba(dark, 0.72 * alpha);
      ctx.fillRect(pt.x - half - rim, pt.y - half - rim, (half + rim) * 2, (half + rim) * 2);
      ctx.fillStyle = rgba(col, alpha);
      ctx.fillRect(pt.x - half, pt.y - half, half * 2, half * 2);
      if (main && half > 1.5) {
        const inner = Math.max(0.9, half * 0.52);
        ctx.fillStyle = rgba(ice, 0.82 * alpha);
        ctx.fillRect(pt.x - inner / 2, pt.y - inner / 2, inner, inner);
      }
    }

    if (mood === "attention" || mood === "happy") {
      const age = clamp(since, 0, 10);
      const angle = (t - age) * 0.9 + age * (mood === "attention" ? 2.35 : 1.5) + 0.65;
      const bx = Math.cos(angle) * R * 1.08;
      const by = Math.sin(angle) * R * 1.08 * 0.95;
      const bp = 0.72 + 0.28 * Math.sin(t * 6.4);
      const bHalf = Math.max(1.45, R * (mood === "attention" ? 0.064 : 0.05));
      glow(ctx, bx, by, R * (0.16 + 0.04 * bp), ice, (mood === "attention" ? 0.8 : 0.55) * bp, 0.22);
      ctx.fillStyle = rgba(dark, 0.85);
      ctx.fillRect(bx - bHalf - 1, by - bHalf - 1, (bHalf + 1) * 2, (bHalf + 1) * 2);
      ctx.fillStyle = rgba(ice, 0.98);
      ctx.fillRect(bx - bHalf, by - bHalf, bHalf * 2, bHalf * 2);
      const dur = mood === "happy" ? 1.8 : 0.95;
      if (age < dur) {
        const u = clamp(age / dur, 0, 1);
        ctx.strokeStyle = rgba(ice, (1 - u) * (mood === "happy" ? 0.58 : 0.72));
        ctx.lineWidth = Math.max(0.8, R * 0.028 * (1 - 0.4 * u));
        ctx.beginPath(); ctx.arc(0, 0, R * (0.86 + u * 0.34), 0, TAU); ctx.stroke();
      }
    }

    ctx.restore();
    ctx.restore();
  }

  window.LoomOrbs["orbit-pixel-system"] = { id: "orbit-pixel-system", name: "Orbit Pixel System", draw };
})();
