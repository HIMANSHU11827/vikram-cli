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
    { rx: 0.385, ry: 0.132, tilt: -0.42, spin: 0.62, alpha: 0.3 },
    { rx: 0.332, ry: 0.104, tilt: 0.66, spin: -0.78, alpha: 0.24 },
  ];
  const SHARDS = [];
  const SPARKS = [];

  (function seedParticles() {
    const rand = mulberry32(0xa1c0ffee);
    for (let i = 0; i < 9; i++) {
      const ring = RINGS[i % 2], hero = i < 2;
      SHARDS.push({
        rx: ring.rx * (0.93 + rand() * 0.13), ry: ring.ry * (0.92 + rand() * 0.16),
        tilt: ring.tilt + (rand() - 0.5) * 0.14, wob: ring.spin,
        phase: (i / 9) * TAU + rand() * 0.6, speed: ring.spin * (0.82 + rand() * 0.3),
        size: (hero ? 0.046 : 0.029) + rand() * (hero ? 0.008 : 0.018),
        hero, lean: rand(),
      });
    }
    for (let i = 0; i < 14; i++) {
      SPARKS.push({
        radius: 0.305 + rand() * 0.132, squash: 0.8 + rand() * 0.18,
        phase: (i / 14) * TAU + rand() * 0.5, speed: 0.65 + rand() * 1.15,
        size: 0.012 + rand() * 0.009, twin: rand() > 0.62, tint: rand(),
      });
    }
  })();

  function drawBacking(c, s, dark, deep) {
    const r = s * 0.47, g = c.createRadialGradient(0, 0, s * 0.02, 0, 0, r);
    g.addColorStop(0, rgba(dark, 0.96));
    g.addColorStop(0.56, rgba(deep, 0.9));
    g.addColorStop(0.84, rgba(mix(deep, dark, 0.45), 0.62));
    g.addColorStop(1, rgba(dark, 0));
    c.fillStyle = g;
    c.beginPath(); c.arc(0, 0, r, 0, TAU); c.fill();
  }

  function drawRing(c, ring, s, t, color, boost) {
    c.save();
    c.rotate(ring.tilt + Math.sin(t * 0.35 + ring.spin) * 0.06);
    c.beginPath(); c.ellipse(0, 0, ring.rx * s, ring.ry * s, 0, 0, TAU);
    c.strokeStyle = rgba(color, clamp(ring.alpha * boost, 0, 1));
    c.lineWidth = Math.max(0.8, s * 0.008);
    c.setLineDash([Math.max(1.5, s * 0.018), Math.max(2, s * 0.032)]);
    c.lineDashOffset = t * ring.spin * s * 0.12;
    c.lineCap = "round";
    c.stroke();
    c.restore();
  }

  function drawShard(c, x, y, h, rot, fillA, fillB, ice, alpha, lw) {
    const w = h * 0.62;
    c.save();
    c.translate(x, y);
    c.rotate(rot);
    c.beginPath(); c.moveTo(0, -h); c.lineTo(w, 0); c.lineTo(0, h); c.closePath();
    c.fillStyle = rgba(fillA, alpha * 0.72); c.fill();
    c.beginPath(); c.moveTo(0, -h); c.lineTo(-w, 0); c.lineTo(0, h); c.closePath();
    c.fillStyle = rgba(fillB, alpha * 0.58); c.fill();
    c.beginPath(); c.moveTo(0, -h); c.lineTo(w, 0); c.lineTo(0, h); c.lineTo(-w, 0); c.closePath();
    c.strokeStyle = rgba(ice, alpha * 0.85); c.lineWidth = lw; c.lineJoin = "miter"; c.stroke();
    c.beginPath(); c.moveTo(0, -h); c.lineTo(0, h);
    c.strokeStyle = rgba(ice, alpha * 0.32); c.lineWidth = lw * 0.7; c.stroke();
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
    const accent = shift ? mix(pal.accent || pal.mint || "#5ad7ff", neg, 0.62 * shift) : pal.accent || pal.mint || "#5ad7ff";
    const deep = pal.deep || "#0b2433", dark = pal.dark || "#050d17";
    const flare = pal.positive ? mix(pal.positive, ice, 0.35) : ice;

    let speedMul = 1, orbitMul = 1, pulseRate = 2, pulseAmp = 0.28, gain = 1;
    if (mood === "listen") { speedMul = 0.6; orbitMul = 0.72; pulseRate = 1.25; pulseAmp = 0.18; }
    else if (mood === "think") { speedMul = 2.1; orbitMul = 1.9; pulseRate = 3.4; pulseAmp = 0.26; }
    else if (mood === "talk") { speedMul = 1.2; orbitMul = 1.25; pulseRate = 5.2; pulseAmp = 0.55; }
    else if (mood === "happy") { speedMul = 1.55; orbitMul = 1.5; pulseRate = 3.7; pulseAmp = 0.36; gain = 1.22; }
    else if (mood === "concerned") { speedMul = 0.72; orbitMul = 0.7; pulseRate = 2.1; pulseAmp = 0.24; gain = 0.82; }
    else if (mood === "attention") { speedMul = 1.15; orbitMul = 1.2; pulseRate = 2.7; pulseAmp = 0.26; gain = 1.06; }
    if (fatal) { speedMul *= 0.7; orbitMul *= 0.6; pulseAmp *= 0.55; gain *= 0.82; }
    if (offline) { speedMul *= 0.45; orbitMul *= 0.42; pulseAmp *= 0.5; gain *= 0.55; }
    gain *= 0.88 + en * 0.24;
    const gA = clamp(gain, 0.35, 1.35);

    const pulse = 0.5 + 0.5 * Math.sin(t * pulseRate + 0.3);
    const throb = clamp(0.72 + pulseAmp * (0.4 + 1.2 * pulse), 0.35, 1.7);
    const beat = 1 + pulseAmp * 0.14 * (pulse * 2 - 1);
    const spin = t * 0.62 * speedMul + 0.35;
    const orbitBoost = orbitMul * (0.82 + 0.38 * en);
    const parX = px * s * 0.026, parY = py * s * 0.022;

    ctx.save();
    if (offline) ctx.globalAlpha = 0.6;
    drawBacking(ctx, s, dark, fatal ? mix(deep, neg, 0.16) : deep);
    glow(ctx, 0, 0, s * 0.5, mix(teal, accent, 0.25), clamp((0.2 + 0.22 * en) * gA * (0.8 + 0.2 * throb), 0, 1), 0.1);
    glow(ctx, 0, 0, s * 0.34, mint, clamp((0.18 + 0.16 * en) * gA * throb, 0, 1), 0.08);

    const ringColorA = mix(mint, teal, 0.35);

    function drawShardLayer(front) {
      for (let i = 0; i < SHARDS.length; i++) {
        const sh = SHARDS[i];
        const ang = sh.phase + t * sh.speed * orbitBoost, depth = Math.sin(ang);
        if (front ? depth < 0 : depth >= 0) continue;
        const tilt = sh.tilt + Math.sin(t * 0.35 + sh.wob) * 0.06;
        const ex = Math.cos(ang) * sh.rx * s, ey = Math.sin(ang) * sh.ry * s;
        const x = ex * Math.cos(tilt) - ey * Math.sin(tilt), y = ex * Math.sin(tilt) + ey * Math.cos(tilt);
        const zf = 0.5 + 0.5 * depth, h = s * sh.size * (0.74 + 0.36 * zf);
        const alpha = clamp((front ? 0.62 + 0.34 * zf : 0.28 + 0.26 * zf) * gA, 0, 1);
        const rot = sh.lean * 0.8 + ang * 0.35 + (sh.hero ? t * 0.45 * speedMul : 0);
        if (sh.hero) glow(ctx, x, y, h * 4.4, ice, alpha * (front ? 0.28 : 0.14), 0.05);
        const fillA = sh.hero || sh.lean < 0.5 ? ice : mint;
        const fillB = sh.hero ? mix(accent, teal, 0.35) : sh.lean > 0.68 ? accent : teal;
        drawShard(ctx, x, y, h, rot, fillA, fillB, ice, alpha, clamp(s * 0.0075, 0.8, 1.35));
      }
    }

    ctx.save();
    ctx.translate(parX, parY);
    drawRing(ctx, RINGS[0], s, t, ringColorA, 0.85 + 0.3 * en);
    drawRing(ctx, RINGS[1], s, t, accent, 0.7 + 0.25 * en);
    drawShardLayer(false);
    ctx.restore();

    // Crystal core.
    let cx = parX * 0.8, cy = Math.sin(t * 1.45 * speedMul + 0.7) * s * 0.012 + parY * 0.8;
    if (mood === "concerned" || fatal) cx += Math.sin(t * 17.3) * s * 0.0022;
    ctx.save();
    ctx.translate(cx, cy);
    glow(ctx, 0, 0, s * 0.29 * beat, ice, clamp((0.4 + 0.22 * en) * gA * throb, 0, 1), 0.06);
    glow(ctx, 0, 0, s * 0.22 * beat, mint, clamp((0.32 + 0.2 * en) * gA * throb, 0, 1), 0.1);

    const H = s * 0.24 * beat, W = s * 0.178 * beat;
    const top = { x: 0, y: -H * 1.09, z: 0 }, bot = { x: 0, y: H * 1.07, z: 0 }, eq = [];
    for (let k = 0; k < 4; k++) {
      const th = spin + k * Math.PI * 0.5, z = Math.sin(th);
      eq.push({ x: Math.cos(th) * W, y: z * W * 0.42, z });
    }
    const faces = [];
    for (let k = 0; k < 4; k++) {
      const e1 = eq[k], e2 = eq[(k + 1) % 4], z = (e1.z + e2.z) * 0.5;
      faces.push({ a: top, b: e1, c: e2, z, isTop: true }, { a: bot, b: e2, c: e1, z, isTop: false });
    }
    faces.sort(function (a, b) { return a.z - b.z; });

    for (let i = 0; i < faces.length; i++) {
      const face = faces[i], lit = 0.5 + 0.5 * face.z;
      let col, fa;
      if (face.isTop) {
        col = mix(mix(teal, mint, 0.35 + 0.45 * lit), ice, 0.12 + 0.38 * lit);
        fa = 0.3 + 0.3 * lit;
      } else {
        col = mix(mix(deep, teal, 0.35 + 0.35 * lit), accent, 0.16 + 0.2 * lit);
        col = mix(col, mint, 0.12 + 0.22 * lit);
        fa = 0.3 + 0.22 * lit;
      }
      fa = clamp(fa * (0.82 + 0.2 * en) * clamp(gA, 0.7, 1.15), 0, 1);
      ctx.beginPath(); ctx.moveTo(face.a.x, face.a.y); ctx.lineTo(face.b.x, face.b.y); ctx.lineTo(face.c.x, face.c.y); ctx.closePath();
      ctx.fillStyle = rgba(col, fa); ctx.fill();
    }

    // Rear facet ridges stay quiet; front ridges stay crisp.
    for (let pass = 0; pass < 2; pass++) {
      ctx.beginPath();
      let any = false;
      for (let i = 0; i < eq.length; i++) {
        if ((eq[i].z >= 0) !== (pass === 1)) continue;
        any = true;
        ctx.moveTo(top.x, top.y); ctx.lineTo(eq[i].x, eq[i].y); ctx.lineTo(bot.x, bot.y);
      }
      if (!any) continue;
      ctx.strokeStyle = rgba(ice, (pass === 1 ? 0.62 : 0.22) * clamp(gA, 0.7, 1.15));
      ctx.lineWidth = clamp(s * 0.0072, 0.8, 1.35) * (pass === 1 ? 1 : 0.8);
      ctx.lineJoin = "round";
      ctx.stroke();
    }

    // Bright inner heart.
    const heart = ctx.createRadialGradient(0, 0, 0, 0, 0, W * 0.48);
    heart.addColorStop(0, rgba(ice, clamp(0.95 * gA * throb, 0, 1)));
    heart.addColorStop(0.42, rgba(ice, clamp(0.55 * gA, 0, 1)));
    heart.addColorStop(1, rgba(mint, 0));
    ctx.beginPath(); ctx.moveTo(0, -H * 0.34); ctx.lineTo(W * 0.3, 0); ctx.lineTo(0, H * 0.36); ctx.lineTo(-W * 0.3, 0); ctx.closePath();
    ctx.fillStyle = heart; ctx.fill();

    // Silhouette edges with a soft bloom then a crisp ice line.
    let right = eq[0], left = eq[0];
    for (let i = 1; i < eq.length; i++) {
      if (eq[i].x > right.x) right = eq[i];
      if (eq[i].x < left.x) left = eq[i];
    }
    const edgeW = clamp(s * 0.011, 1, 1.9);
    ctx.beginPath(); ctx.moveTo(top.x, top.y); ctx.lineTo(right.x, right.y); ctx.lineTo(bot.x, bot.y); ctx.lineTo(left.x, left.y); ctx.closePath();
    ctx.lineJoin = "round";
    ctx.strokeStyle = rgba(mint, 0.22 * clamp(gA, 0.7, 1.15)); ctx.lineWidth = edgeW * 2.6; ctx.stroke();
    ctx.strokeStyle = rgba(ice, clamp(0.92 * gA, 0, 1)); ctx.lineWidth = edgeW; ctx.stroke();

    // Moving glint along the upper-right edge.
    const gl = 0.22 + 0.58 * (0.5 + 0.5 * Math.sin(t * (1.3 + en * 1.2) * speedMul + 0.4));
    const gx = lerp(top.x, right.x, gl), gy = lerp(top.y, right.y, gl), glintLen = s * 0.04 * (0.7 + 0.5 * pulse);
    ctx.beginPath();
    for (let q = 0; q < 8; q++) {
      const rr = q % 2 === 0 ? glintLen : glintLen * 0.24, aa = (q * Math.PI) / 4;
      if (q === 0) ctx.moveTo(gx + Math.cos(aa) * rr, gy + Math.sin(aa) * rr);
      else ctx.lineTo(gx + Math.cos(aa) * rr, gy + Math.sin(aa) * rr);
    }
    ctx.closePath();
    ctx.fillStyle = rgba(ice, clamp((0.45 + 0.45 * pulse) * gA, 0, 1));
    ctx.fill();

    if (fatal) {
      ctx.beginPath(); ctx.moveTo(W * 0.35, -H * 0.8); ctx.lineTo(W * 0.05, -H * 0.25); ctx.lineTo(W * 0.28, H * 0.08);
      ctx.lineTo(-W * 0.05, H * 0.35); ctx.lineTo(W * 0.16, H * 0.82);
      ctx.strokeStyle = rgba(neg, 0.85); ctx.lineWidth = clamp(s * 0.012, 1, 1.8); ctx.lineCap = "round"; ctx.lineJoin = "round"; ctx.stroke();
    }
    ctx.restore();

    // Front shards and pixel sparks.
    ctx.save();
    ctx.translate(parX * 1.1, parY * 1.1);
    drawShardLayer(true);
    for (let i = 0; i < SPARKS.length; i++) {
      const sp = SPARKS[i], ang = sp.phase + t * sp.speed * orbitBoost * 1.1;
      const x = Math.cos(ang) * sp.radius * s, y = Math.sin(ang) * sp.radius * sp.squash * s;
      const zf = 0.5 + 0.5 * Math.sin(ang + 0.7), sz = Math.max(1.1, s * sp.size * (0.75 + 0.5 * zf));
      const tw = 0.8 + 0.3 * Math.sin(t * 3.1 * speedMul + sp.phase * 3), a = clamp((0.32 + 0.62 * zf) * tw * gA, 0, 1);
      const col = sp.tint > 0.8 ? accent : sp.tint > 0.45 ? ice : mint;
      ctx.fillStyle = rgba(col, a); ctx.fillRect(x - sz * 0.5, y - sz * 0.5, sz, sz);
      if (sp.twin) {
        const ox = Math.cos(ang) * sz * 1.15, oy = Math.sin(ang) * sz * 1.15;
        ctx.fillStyle = rgba(col, a * 0.6); ctx.fillRect(x + ox - sz * 0.28, y + oy - sz * 0.28, sz * 0.56, sz * 0.56);
      }
    }
    ctx.restore();

    // Attention orbit bead.
    if (mood === "attention") {
      const a = t * 2.6, bx = Math.cos(a) * s * 0.445, by = Math.sin(a) * s * 0.445 * 0.92, bs = Math.max(1.9, s * 0.028);
      glow(ctx, bx, by, s * 0.1, ice, clamp(0.58 * gA, 0, 1), 0.05);
      ctx.save(); ctx.translate(bx, by); ctx.rotate(Math.PI / 4 + t * 0.8);
      ctx.fillStyle = rgba(ice, 0.96); ctx.fillRect(-bs * 0.5, -bs * 0.5, bs, bs);
      ctx.strokeStyle = rgba(accent, 0.82); ctx.lineWidth = clamp(s * 0.008, 0.8, 1.3); ctx.strokeRect(-bs * 0.5, -bs * 0.5, bs, bs);
      ctx.restore();
      const a2 = a - 0.18;
      ctx.fillStyle = rgba(mint, 0.38 * gA);
      ctx.fillRect(Math.cos(a2) * s * 0.428 - bs * 0.22, Math.sin(a2) * s * 0.428 * 0.92 - bs * 0.22, bs * 0.44, bs * 0.44);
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
  window.LoomOrbs["ai-crystal"] = { id: "ai-crystal", name: "AI Crystal", draw };
})();
