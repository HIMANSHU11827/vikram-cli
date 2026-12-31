(function () {
  "use strict";

  const TAU = Math.PI * 2;

  function clamp(v, a, b) {
    return Math.max(a, Math.min(b, v));
  }

  function lerp(a, b, t) {
    return a + (b - a) * t;
  }

  function hexToRgb(color) {
    if (Array.isArray(color)) return color;
    if (typeof color !== "string") return [120, 255, 226];
    let h = color.trim();
    if (h.startsWith("rgb")) {
      const m = h.match(/[\d.]+/g);
      if (m && m.length >= 3) return [+m[0], +m[1], +m[2]];
      return [120, 255, 226];
    }
    h = h.replace("#", "");
    if (h.length === 3) h = h.split("").map((c) => c + c).join("");
    if (h.length < 6) return [120, 255, 226];
    const n = parseInt(h.slice(0, 6), 16);
    if (Number.isNaN(n)) return [120, 255, 226];
    return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
  }

  function rgba(color, alpha) {
    const rgb = hexToRgb(color);
    return `rgba(${Math.round(rgb[0])},${Math.round(rgb[1])},${Math.round(rgb[2])},${clamp(alpha, 0, 1)})`;
  }

  function mix(c1, c2, t) {
    const a = hexToRgb(c1);
    const b = hexToRgb(c2);
    return [lerp(a[0], b[0], t), lerp(a[1], b[1], t), lerp(a[2], b[2], t)];
  }

  // Soft radial glow. Restores fillStyle/globalAlpha so callers stay clean.
  function glow(ctx, x, y, r, color, alpha, core) {
    if (r <= 0) return;
    const a = clamp(alpha == null ? 1 : alpha, 0, 1);
    if (a <= 0) return;
    const g = ctx.createRadialGradient(x, y, 0, x, y, r);
    const c0 = core == null ? 0.0 : clamp(core, 0, 0.9);
    g.addColorStop(0, rgba(color, a));
    g.addColorStop(c0 > 0 ? c0 : 0.4, rgba(color, a * 0.45));
    g.addColorStop(1, rgba(color, 0));
    ctx.save();
    ctx.fillStyle = g;
    ctx.beginPath();
    ctx.arc(x, y, r, 0, TAU);
    ctx.fill();
    ctx.restore();
  }

  window.LoomOrbKit = { TAU, clamp, lerp, hexToRgb, rgba, mix, glow };
  window.LoomOrbs = window.LoomOrbs || {};
})();
