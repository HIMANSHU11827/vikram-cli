// Type to ask: a slim text field beside the cursor, opened by a tap of the typing shortcut, the Ask button, the tray
// or `roamies --ask`. It rides with the cursor like the listening pill does (voice/wave.swift), so it's always where
// you're looking and never in the way, and it's a real textarea: caret, selection, paste and IME just work.
// The research card's look (agent-panel.js): the rounded frame, dark glass, Martian Mono.
// Click away and it closes; anything typed comes back, selected, the next time it opens (Esc or sending drops it).
// The overlay is click-through, so the host asks Roamie.askBarHit(x, y) whether the cursor is over it.
// API: Roamie.askBar.open({ placeholder, value, label, cursor, onKey, onPress, onLeft }) .ptr(x, y) .focus() .close() .value .isOpen
(() => {
  const R = window.Roamie;
  // Clear of the arrow: right of it and just below its tip, or left of it and above near the screen's edges.
  const AHEAD = 18, BELOW = 8, BEHIND = 8;
  // Where its top-left goes for a cursor [x, y], its size [w, h] and the room it may use { l, t, r, b }.
  R.askBarPlace = (cursor, size, bounds) => {
    const [cx, cy] = cursor, [w, h] = size;
    let x = cx + AHEAD, y = cy + BELOW;
    if (x + w > bounds.r) x = cx - BEHIND - w;
    if (y + h > bounds.b) y = cy - BELOW - h;
    return [Math.round(Math.max(bounds.l, Math.min(x, bounds.r - w))), Math.round(Math.max(bounds.t, Math.min(y, bounds.b - h)))];
  };
  if (typeof document === 'undefined') return;

  const LINE = 18, LINES = 5;
  const css = `
.ab { --ink: var(--roam-ink); --ink-2: #b4d8d1; --ink-3: var(--roam-muted); --accent: var(--roam-mint); --line-hi: var(--roam-edge); --s: 2px;
  border: 1px solid var(--roam-edge); border-radius: var(--roam-radius); box-shadow: 0 5px 16px rgba(0,0,0,.24);
  position: fixed; left: 0; top: 0; z-index: 6; width: 320px; max-width: calc(100vw - 16px); box-sizing: border-box; padding: 1px;
  background: var(--roam-panel); color: var(--roam-ink); cursor: text; will-change: transform;
  opacity: 0; visibility: hidden; pointer-events: none; transition: opacity .14s cubic-bezier(.2, .8, .2, 1), visibility 0s .14s; }
.ab.on { opacity: 1; visibility: visible; pointer-events: auto; transition: opacity .14s cubic-bezier(.2, .8, .2, 1); }
.ab-in { display: flex; align-items: flex-start; gap: 8px; padding: 8px 12px; background: transparent; color: var(--ink); border-radius: calc(var(--roam-radius) - 1px); }
.ab:focus-within { border-color: var(--accent); }
.ab-mark { border-radius: 50%; flex: none; width: 6px; height: 6px; margin-top: 6px; background: var(--accent); box-shadow: 0 0 6px var(--accent); }
.ab-in .ab-text { display: block; flex: 1; min-width: 0; height: 18px; box-sizing: border-box; margin: 0; padding: 0; border: 0; border-radius: 0;
  resize: none; overflow-x: hidden; overflow-y: hidden; overflow-wrap: anywhere; overscroll-behavior: contain;
  scrollbar-width: thin; scrollbar-color: var(--line-hi) transparent; appearance: none; -webkit-appearance: none;
  background-color: transparent; color: var(--ink); caret-color: var(--accent);
  font: 500 13.5px/18px var(--roam-mono); cursor: text; }
/* Focus shows as the caret. The see-through outline is the ring forced-colours modes draw instead. */
.ab-in .ab-text:focus-visible { outline: 2px solid transparent; outline-offset: 0; }
.ab-in .ab-text::placeholder { color: var(--ink-3); opacity: 1; }
/* 12.5px, as in the capsule: at 13.5px the dots under a final ي fall outside the 18px line and are cut off. */
.ab-in .ab-text:dir(rtl) { font-size: 12.5px; font-family: "Roamies Arabic RTL", var(--roam-mono); }
.ab-in .ab-text::selection { background: #1f5f58; color: #e8fffa; }
@media (prefers-reduced-motion: reduce) { .ab, .ab.on { transition: none; } }
@media (forced-colors: active) { .ab { clip-path: none; padding: 0; border: 2px solid CanvasText; } .ab-in { clip-path: none; } .ab-mark { background: CanvasText; box-shadow: none; } }
`;
  const style = document.createElement('style');
  style.textContent = css;
  document.head.appendChild(style);

  let el = null, ta = null, on = false, draft = '', pick = false, at = [0, 0], size = [320, 38], cursor = null, openedAt = 0, cb = {};
  const bounds = () => { const S = R.safe ?? { top: 0, right: 0, bottom: 0, left: 0 }; return { l: S.left + 8, t: S.top + 8, r: innerWidth - S.right - 8, b: innerHeight - S.bottom - 8 }; };
  const put = (p) => { at = p; el.style.transform = `translate(${p[0]}px, ${p[1]}px)`; };
  const over = (x, y) => x >= at[0] && x <= at[0] + size[0] && y >= at[1] && y <= at[1] + size[1];
  // It holds still while the cursor is on it (so it can be clicked); else it's beside the cursor.
  const held = () => !cursor || over(cursor[0], cursor[1]);
  const follow = () => { if (!held()) put(R.askBarPlace(cursor, size, bounds())); };
  // One line, growing to five as you type (then it scrolls).
  const fit = () => {
    ta.style.height = `${LINE}px`;
    const full = ta.scrollHeight;
    ta.style.height = `${Math.max(LINE, Math.min(full, LINE * LINES))}px`;
    ta.style.overflowY = full > LINE * LINES ? 'auto' : 'hidden';
    size = [el.offsetWidth, el.offsetHeight];
    // Taller now: beside the cursor still, or (held still) kept on screen where it is.
    const B = bounds();
    if (held()) put([Math.max(B.l, Math.min(at[0], B.r - size[0])), Math.max(B.t, Math.min(at[1], B.b - size[1]))]);
    else follow();
  };
  const build = () => {
    el = document.createElement('div'); el.className = 'ab';
    const inner = document.createElement('div'); inner.className = 'ab-in';
    const mark = document.createElement('span'); mark.className = 'ab-mark'; mark.setAttribute('aria-hidden', 'true');
    ta = document.createElement('textarea'); ta.className = 'ab-text'; ta.rows = 1; ta.dir = 'auto'; // typing Arabic or Hebrew runs right to left
    ta.autocomplete = 'off'; ta.spellcheck = false; ta.setAttribute('autocapitalize', 'off'); ta.setAttribute('enterkeyhint', 'send');
    ta.addEventListener('input', fit);
    ta.addEventListener('keydown', (e) => { if (on) cb.onKey?.(e); });
    ta.addEventListener('blur', () => {
      if (!on) return;
      // A stray blur while it opens (the window is still becoming the one that takes keys): ask for them again.
      if (performance.now() - openedAt < 300) { cb.onPress?.(); return; }
      const kept = ta.value;
      cb.onLeft?.();
      draft = kept.trim() ? kept : '';
    });
    // A click anywhere on it takes the keys back (the overlay has to be made the key window first: the host does it).
    el.addEventListener('pointerdown', (e) => { if (e.target !== ta) e.preventDefault(); cb.onPress?.(); });
    inner.append(mark, ta);
    el.append(inner);
    document.body.append(el);
  };

  const api = {
    get isOpen() { return on; },
    get value() { return ta ? ta.value : ''; },
    open({ placeholder = '', value = '', label = '', cursor: c = null, onKey, onPress, onLeft } = {}) {
      if (!el) build();
      cb = { onKey, onPress, onLeft };
      const back = !value && draft;
      ta.value = back ? draft : String(value); ta.placeholder = placeholder;
      draft = '';
      if (label) ta.setAttribute('aria-label', label);
      // No cursor seen yet (Wayland, until it crosses the overlay): the upper middle of the screen.
      const B = bounds();
      cursor = c ?? cursor ?? [(B.l + B.r) / 2 - 160 - AHEAD, B.t + (B.b - B.t) / 3];
      at = [-1e5, -1e5]; // nowhere yet, so the first placement is never "held still under the cursor"
      on = true; openedAt = performance.now();
      // Measured (which settles its starting, see-through style) and then shown at once, so it fades in and can
      // take the keys straight away: a hidden field can't be focused.
      fit();
      el.classList.add('on');
      pick = !!back; // selected once it has the keys: typing replaces it, an arrow key keeps it
      return api;
    },
    // The cursor moved (every sample the host gets).
    ptr(x, y) { cursor = [x, y]; if (on) follow(); },
    focus() { if (!on) return; ta.focus({ preventScroll: true }); if (pick) { pick = false; ta.select(); } },
    close() {
      if (!el || !on) return;
      on = false; draft = ''; pick = false; cb = {};
      el.classList.remove('on');
      ta.blur(); // what was typed stays while it fades out; the next open clears it
    },
  };
  R.askBar = api;
  R.askBarHit = (x, y) => on && over(x, y);
  // Where it is, as [x, y, w, h] (null when closed): part of the window's click shape on Linux (host.js).
  R.askBarRect = () => (on ? [at[0], at[1], size[0], size[1]] : null);
})();
