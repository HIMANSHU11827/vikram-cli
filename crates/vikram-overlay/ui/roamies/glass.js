// Shared surface and drawing tokens.
(() => {
  const R = window.Roamie;
  if (!R || typeof document === 'undefined') return;
  const clamp = (v, a, b) => Math.max(a, Math.min(b, v));
  const ACC = '#78ffe2', HOT = '#e6fffa', MID = '#28c4b8', DEEP = '#0e5c60', EDGE = 'rgba(3,39,34,0.6)';
  const GLASS = 'rgba(6,22,24,0.94)', TEXT = '#dcfff6', DIM = '#8ab8b0', CORAL = '#ff8a7a', NOTE = '#e9a196';
  const BORDER = '#478e84', PANEL = '#061618', INKDARK = '#032722', RADIUS = 12;
  const DATA = [ACC, '#7cc8ff', '#ffcf5c', '#b9a4ff', CORAL, '#b6f36b'];
  const motion = (seconds) => window.matchMedia?.('(prefers-reduced-motion: reduce)').matches ? 0 : seconds;
  const MONO = '"Martian Mono", "Roamies Arabic", ui-monospace, monospace';
  const hex = (h) => [1, 3, 5].map((i) => parseInt(h.slice(i, i + 2), 16));
  const rgba = (h, a) => `rgba(${hex(h).join(',')},${a})`;

  for (const [role, value] of Object.entries({ ink: TEXT, muted: DIM, mint: ACC, edge: BORDER, panel: GLASS, dark: INKDARK, error: CORAL, mono: MONO, radius: `${RADIUS}px`, fade: `${motion(0.16)}s` })) {
    document.documentElement.style.setProperty(`--roam-${role}`, value);
  }

  function surface(x, y, w, h, radius = RADIUS, tail) {
    const p = new Path2D(), r = Math.min(radius, w / 2, h / 2);
    if (!tail) { p.roundRect(x, y, w, h, r); return p; }
    // Walk clockwise so the tail replaces the border rather than crossing it.
    function side(name, a, b, dx, dy, length) {
      const point = (u, depth = 0) => [a + dx * u + dy * depth, b + dy * u - dx * depth];
      if (tail.side === name && length > 2 * r + 4) {
        const half = Math.min((tail.w ?? 14) / 2, length / 2 - r);
        const at = clamp(dx ? (tail.at - a) * dx : (tail.at - b) * dy, r + half, length - r - half);
        const [tx, ty] = tail.to ?? point(at, 14), d = clamp((tx - a) * dy - (ty - b) * dx, 6, tail.max ?? 18);
        p.lineTo(...point(at - half));
        p.quadraticCurveTo(...point(at - half / 2), ...point((tx - a) * dx + (ty - b) * dy, d));
        p.quadraticCurveTo(...point(at + half / 2), ...point(at + half));
      }
      p.arcTo(...point(length), ...point(length, -r), r);
    }
    p.moveTo(x + r, y); side('top', x, y, 1, 0, w); side('right', x + w, y, 0, 1, h);
    side('bottom', x + w, y + h, -1, 0, w); side('left', x, y + h, 0, -1, h);
    p.closePath(); return p;
  }
  function chrome(c, x, y, w, h, o = {}) {
    const path = o.path || surface(x, y, w, h, o.corner, o.tail);
    c.save(); c.fillStyle = o.fill || GLASS; c.shadowColor = 'rgba(0,0,0,0.26)'; c.shadowBlur = 12; c.shadowOffsetY = 4; c.fill(path);
    c.shadowBlur = c.shadowOffsetY = 0; c.strokeStyle = o.edge || BORDER; c.lineWidth = 1; c.stroke(path); c.restore();
  }

  const meas = document.createElement('canvas').getContext('2d');
  const textW = (s, font) => { meas.font = font; return meas.measureText(String(s ?? '')).width; };
  // Words typing themselves in; the last couple land white. Returns the full width.
  function typed(c, str, x, y, font, color, u = 1, o = {}) {
    str = String(str ?? '');
    c.save(); c.font = R.rtlFont ? R.rtlFont(str, font) : font; c.textBaseline = o.baseline || 'middle'; c.textAlign = 'left';
    const full = c.measureText(str).width, x0 = o.anchor === 'middle' ? x - full / 2 : o.anchor === 'end' ? x - full : x;
    const n = Math.floor(str.length * clamp(u, 0, 1));
    if (n >= str.length) { c.fillStyle = color; c.fillText(str, x0, y); }
    else if (n > 0) { const head = str.slice(0, Math.max(0, n - 2)); c.fillStyle = color; c.fillText(head, x0, y); c.fillStyle = '#ffffff'; c.fillText(str.slice(head.length, n), x0 + c.measureText(head).width, y); }
    c.restore();
    return full;
  }
  // Lines of at most w px (a word wider than a line is broken); past max rows the last one ends in an ellipsis.
  function wrapRows(str, w, font, max = Infinity) {
    meas.font = font;
    const fits = (t) => meas.measureText(t).width <= w, rows = [];
    for (const para of String(str ?? '').split('\n')) {
      let row = '';
      for (let wd of para.split(/\s+/).filter(Boolean)) {
        const tr = row ? `${row} ${wd}` : wd;
        if (fits(tr)) { row = tr; continue; }
        if (row) { rows.push(row); row = ''; }
        while (!fits(wd)) { let k = wd.length - 1; while (k > 1 && !fits(wd.slice(0, k))) k--; rows.push(wd.slice(0, k)); wd = wd.slice(k); }
        row = wd;
      }
      rows.push(row);
    }
    if (rows.length > max) {
      const rest = rows.splice(max), full = `${rows[max - 1]} ${rest.join(' ')}`;
      let last = full;
      while (last && !fits(`${last}…`)) last = last.slice(0, -1);
      // End on a whole word when one is close, rather than mid-word.
      const sp = last.lastIndexOf(' ');
      if (full[last.length] !== ' ' && sp > last.length * 0.6) last = last.slice(0, sp);
      rows[max - 1] = `${last.trimEnd()}…`;
    }
    return rows;
  }
  // A hand-drawn ring: a slightly wobbly circle that overshoots where it closes, the same each time for one seed.
  const ringPts = (cx, cy, r, seed = 0) => Array.from({ length: 34 }, (_, i) => {
    const a = -2.2 + (i / 30) * Math.PI * 2, k = 1 + 0.06 * Math.sin(i * 1.7 + seed) + (i > 28 ? 0.08 : 0);
    return [cx + Math.cos(a) * r * k, cy + Math.sin(a) * r * k];
  });
  // The pen's stroke (a dark edge so it reads on white, then the colour with a soft glow), drawn up to u of its length.
  function pen(c, pts, color, w = 2.2, u = 1) {
    const n = Math.max(2, Math.ceil(pts.length * clamp(u, 0, 1)));
    if (u <= 0) return;
    const path = new Path2D(); pts.slice(0, n).forEach((q, i) => (i ? path.lineTo(q[0], q[1]) : path.moveTo(q[0], q[1])));
    c.save(); c.lineCap = 'round'; c.lineJoin = 'round';
    c.strokeStyle = EDGE; c.lineWidth = w + 2; c.stroke(path);
    c.shadowColor = rgba(color, 0.7); c.shadowBlur = 6; c.strokeStyle = color; c.lineWidth = w; c.stroke(path);
    c.restore();
  }

  const CHIP_F = `700 11px ${MONO}`, INK_DARK = '#032722';
  const mix = (a, b, k) => `rgb(${hex(a).map((v, i) => Math.round(v + (hex(b)[i] - v) * k)).join(',')})`;
  const chipW = (label) => Math.round(textW(label, CHIP_F) + 22);
  function chipFace(c, x, y, w, h, o = {}) {
    const accent = o.color || ACC;
    c.save();
    if (o.focus) { c.strokeStyle = HOT; c.lineWidth = 2; c.stroke(surface(x - 3, y - 3, w + 6, h + 6, RADIUS + 3)); }
    const face = surface(x, y, w, h);
    c.fillStyle = o.filled ? (o.down ? mix(accent, INKDARK, .18) : o.hover ? mix(accent, HOT, .32) : accent)
      : (o.down ? DEEP : o.hover ? mix(PANEL, accent, .16) : PANEL);
    c.fill(face); c.lineWidth = 1; c.strokeStyle = o.filled || o.hover ? accent : BORDER; c.stroke(face); c.restore();
  }
  function chip(c, x, y, w, h, label, o = {}) {
    chipFace(c, x, y, w, h, o);
    c.save(); c.font = R.rtlFont?.(label, CHIP_F) || CHIP_F; c.textAlign = 'center'; c.textBaseline = 'middle'; c.fillStyle = o.filled ? INKDARK : TEXT;
    c.fillText(String(label ?? ''), x + w / 2, y + h / 2 + 0.5); c.restore();
  }

  R.glass = { ACC, HOT, MID, DEEP, EDGE, GLASS, TEXT, DIM, CORAL, NOTE, MONO, rgba, BORDER, PANEL, INKDARK, RADIUS, DATA, motion, surface, chipFace, chrome, textW, typed, wrapRows, ringPts, pen, chip, chipW, CHIP_H: 23 };
})();
