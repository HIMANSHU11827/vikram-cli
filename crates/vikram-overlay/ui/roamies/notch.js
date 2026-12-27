// The notch capsule: the agent comes out of the top of the screen (a Mac's camera notch, where there is one) instead
// of popping up beside the cursor.
// A black capsule pours out of the notch (it starts exactly the notch's size, so it reads as the notch itself
// growing), spreads sideways with a little spring, and drops open when there's something to read. When the turn is
// over it folds back the same way and disappears into the notch. Inside: a small live JARVIS globe (jarvis.js, the
// same renderer as the sidekick), what it's doing, and the reply as it streams.
// Two styles (R.notch.style): 'drop' (the default) is a capsule that pours out of the notch like water, a liquid
// neck stretching and splitting off, floats just under the notch and plays with the cursor
// (the lens watches it, a click folds the reply away or opens it again), then rises back and melts
// into the notch the same way. 'spread' widens sideways out of the notch instead.
// The lens shows whichever look is picked (JARVIS's globe, a person, or the Roamie blob). While it speaks, a true
// waveform of its own voice (voice-out.js samples) runs in the status slot; while it listens, one that follows the mic.
// Screens without a notch get the same capsule hanging from the top edge, with nothing to hide in at rest.
// The overlay is click-through, so the host asks Roamie.notchHit(x, y) whether the cursor is over it.
// API: Roamie.notch.enabled (set by the host from the setting) .active .listen() .level(v) .heard(text) .think(text)
//      .tool(label) .text(chunk) .done({ speech, rate }) .fail(message) .say(text) .prompt(question, choices, onChoose)
//      .hello(words) .close() .rect()
(() => {
  const R = window.Roamie;
  if (typeof document === 'undefined' || !R) return;
  const clamp = (v, a, b) => (v < a ? a : v > b ? b : v);

  // ---------- look ----------
  const motion = matchMedia('(prefers-reduced-motion: reduce)');
  // Fillet where the capsule meets the top edge, flowing into the screen like the notch's own corners.
  const FILLET = 9;
  // Compact: the notch plus a wing either side for the globe and the status. Open: wide enough to read.
  const WING = 88, OPEN_W = 440, MAX_BODY = 7 * 20;
  // Drop: the pill's height, and how far below the notch it floats.
  // GAP is past the goo's reach, so the neck always breaks once the pill has settled.
  const DROP_ROW = 40, GAP = 15;
  // The widest the status gets before it ends in …: a long tool line used to stretch the pill to ~600px.
  const STATUS_MAX = 168;
  // Rating and thanks icons (drawn as CSS masks in the text's colour).
  const UP = '<path d="M5 7.2V13H3.2a.7.7 0 0 1-.7-.7V7.9a.7.7 0 0 1 .7-.7H5Zm0 0 2.6-4.4c.8 0 1.5.7 1.4 1.5L8.7 6.6h3.6c.9 0 1.5.8 1.3 1.6l-1 4a1.2 1.2 0 0 1-1.2.9H5"/>';
  const DOWN = '<path d="M11 8.8V3h1.8c.4 0 .7.3.7.7v4.4c0 .4-.3.7-.7.7H11Zm0 0-2.6 4.4c-.8 0-1.5-.7-1.4-1.5l.3-2.3H3.7c-.9 0-1.5-.8-1.3-1.6l1-4A1.2 1.2 0 0 1 4.6 3H11"/>';
  const CHECK = '<path d="m3.5 8.5 3 3 6-7"/>';
  const ICON = (d) => encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="#000" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">${d}</svg>`);

  const css = `
.nc { --ink: var(--roam-ink); --ink-2: var(--roam-muted); --ink-3: var(--roam-muted); --accent: var(--roam-mint);
  --w: 180px; --h: 32px; --r: 0px; --f: ${FILLET}px;
  --y: 0px; --gl: .4; --gr: .4; --glow-a: #6fd6ff; --glow-b: #2a6bff;
  position: fixed; top: var(--y); left: 50%; z-index: 9; box-sizing: border-box; width: var(--w); height: var(--h);
  transform-origin: 50% 0;
  /* Centred by its left edge (the host sets it from var(--w)), never a percentage translate: WebKit freezes those at
     the size an animation started at, so it came out off-centre. Squash and hover scale are set by the frame loop for
     the same reason (no animation handed to the GPU). */ background: #000; color: var(--ink); border-radius: 0 0 var(--r) var(--r);
  font: 400 13px/20px "Martian Mono", "Roamies Arabic", ui-monospace, Menlo, monospace;
  pointer-events: none; visibility: hidden; contain: layout style;
  transition: --w .46s cubic-bezier(.22, 1, .36, 1), --h .4s cubic-bezier(.22, 1, .36, 1), --r .4s cubic-bezier(.22, 1, .36, 1),
    top .6s cubic-bezier(.3, 1.35, .5, 1), box-shadow .35s ease, --glow-a .6s ease, --glow-b .6s ease; }
/* The size is animated through these (not width and height), so what's sized from them (the card, the glow's outline)
   follows the shape frame by frame. */
@property --w { syntax: '<length>'; inherits: true; initial-value: 180px; }
@property --h { syntax: '<length>'; inherits: true; initial-value: 32px; }
@property --r { syntax: '<length>'; inherits: true; initial-value: 0px; }
.nc.on { visibility: visible; }
.nc.hot { pointer-events: auto; cursor: default; }
/* Folding back: no spring, it should look like it's being drawn in. */
.nc.closing { transition: --w .34s cubic-bezier(.55, 0, .75, .2) .12s, --h .3s cubic-bezier(.5, 0, .7, .3), --r .3s ease-in,
  top .42s cubic-bezier(.6, 0, .8, .35) .08s; }
/* Drop: a floating pill, no fillets (the neck joins it to the notch instead), a shadow to lift it off the page. */
.nc.drop::before, .nc.drop::after { display: none; }
.nc.drop { border-radius: var(--r); }
.nc.drop.compact, .nc.drop.full { box-shadow: 0 12px 32px rgba(0, 0, 0, .34), 0 2px 6px rgba(0, 0, 0, .3), 0 0 0 1px rgba(120, 190, 255, .07); }
.nc.drop.hot { cursor: pointer; }
.nc.drop.full.hot { cursor: default; }
/* Drop: the name on the left glow, the globe in the middle like a camera lens, the status on the right glow. */
.nc.drop .nc-row { display: grid; grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr); gap: 12px; padding: 0 20px; }
.nc.drop .nc-mark { justify-self: start; max-width: 100%; overflow: hidden; text-overflow: ellipsis; }
.nc.drop .nc-status { justify-self: end; max-width: 100%; color: var(--ink); }
/* The pill never changes shape: the reply and Allow prompts open in their own card. Closed, the card is the pill's
   size, tucked under it; it slides down out of the pill as it widens and grows, and goes back up the same way. The
   text keeps its final width, so it doesn't re-wrap while the card grows. */
.nc.drop .nc-body { --cw: var(--w); top: 0; left: calc(50% - var(--cw) / 2); right: auto; width: var(--cw);
  height: var(--row); overflow: hidden; box-sizing: border-box; opacity: 0;
  background: #000; border-radius: 20px; pointer-events: none;
  box-shadow: 0 14px 36px rgba(0, 0, 0, .34), 0 2px 6px rgba(0, 0, 0, .3), 0 0 0 1px rgba(120, 190, 255, .07), inset 0 1px 0 rgba(255, 255, 255, .06);
  transition: opacity .12s ease .2s, --cw .32s cubic-bezier(.4, 0, .2, 1), height .3s cubic-bezier(.4, 0, .2, 1), top .32s cubic-bezier(.4, 0, .2, 1); }
.nc.drop.full .nc-body { --cw: var(--bw, 440px); top: calc(var(--row) + 8px); height: var(--bh, auto); opacity: 1; pointer-events: auto;
  transition: opacity .1s ease, --cw .44s cubic-bezier(.22, 1, .36, 1), height .4s cubic-bezier(.22, 1, .36, 1), top .52s cubic-bezier(.3, 1.25, .5, 1); }
@property --cw { syntax: '<length>'; inherits: false; initial-value: 0px; }
.nc.drop .nc-content { padding-block: 15px; }
/* The pill (its black, glow and contents) stays above the card while it slides out from under it. */
.nc.drop .nc-skin, .nc.drop .nc-row { z-index: 1; }
.nc.drop .nc-skin { background: #000; }
.nc.drop .nc-globe { width: 30px; height: 30px; border-radius: 50%; background: radial-gradient(circle, #0b1626 0, #000 72%);
  box-shadow: 0 0 0 2px #070a12, 0 0 0 3.5px rgba(255, 255, 255, .08), inset 0 0 6px #000; }

/* The concave corners either side, so the capsule flows out of the top edge instead of sitting under it. */
.nc::before, .nc::after { content: ""; position: absolute; top: 0; width: var(--f); height: var(--f); pointer-events: none; }
.nc::before { right: 100%; background: radial-gradient(circle at 0 100%, transparent calc(var(--f) - .5px), #000 var(--f)); }
.nc::after { left: 100%; background: radial-gradient(circle at 100% 100%, transparent calc(var(--f) - .5px), #000 var(--f)); }
/* The skin: light blooming in from both ends, and on the drop pill a glassy top highlight. */
.nc-skin { position: absolute; inset: 0; border-radius: inherit; overflow: hidden; pointer-events: none; opacity: 0; transition: opacity .3s ease .14s; }
.nc.compact .nc-skin, .nc.full .nc-skin { opacity: 1; }
.nc.closing .nc-skin { opacity: 0; transition: opacity .12s ease; }
/* Notch style: the light fills the whole outline, the flares where it meets the top edge included (the skin reaches
   over them and is cut to the outline: flares, sides, rounded bottom corners). Above the flares' own black. */
.nc:not(.drop) .nc-skin { left: calc(-1 * var(--f)); right: calc(-1 * var(--f)); border-radius: 0; z-index: 1;
  -webkit-mask: radial-gradient(circle at 0 100%, transparent calc(var(--f) - .5px), #000 var(--f)) 0 0 / var(--f) var(--f) no-repeat,
    radial-gradient(circle at 100% 100%, transparent calc(var(--f) - .5px), #000 var(--f)) 100% 0 / var(--f) var(--f) no-repeat,
    linear-gradient(#000, #000) var(--f) 0 / calc(100% - 2 * var(--f)) calc(100% - var(--r) + 1px) no-repeat,
    linear-gradient(#000, #000) calc(var(--f) + var(--r)) 100% / calc(100% - 2 * var(--f) - 2 * var(--r)) var(--r) no-repeat,
    radial-gradient(circle at 100% 0, #000 calc(var(--r) - .5px), transparent var(--r)) var(--f) 100% / var(--r) var(--r) no-repeat,
    radial-gradient(circle at 0 0, #000 calc(var(--r) - .5px), transparent var(--r)) calc(100% - var(--f)) 100% / var(--r) var(--r) no-repeat;
  mask: radial-gradient(circle at 0 100%, transparent calc(var(--f) - .5px), #000 var(--f)) 0 0 / var(--f) var(--f) no-repeat,
    radial-gradient(circle at 100% 100%, transparent calc(var(--f) - .5px), #000 var(--f)) 100% 0 / var(--f) var(--f) no-repeat,
    linear-gradient(#000, #000) var(--f) 0 / calc(100% - 2 * var(--f)) calc(100% - var(--r) + 1px) no-repeat,
    linear-gradient(#000, #000) calc(var(--f) + var(--r)) 100% / calc(100% - 2 * var(--f) - 2 * var(--r)) var(--r) no-repeat,
    radial-gradient(circle at 100% 0, #000 calc(var(--r) - .5px), transparent var(--r)) var(--f) 100% / var(--r) var(--r) no-repeat,
    radial-gradient(circle at 0 0, #000 calc(var(--r) - .5px), transparent var(--r)) calc(100% - var(--f)) 100% / var(--r) var(--r) no-repeat; }
.nc:not(.drop) .nc-row, .nc:not(.drop) .nc-body { z-index: 2; }
.nc.drop .nc-skin::after { content: ""; position: absolute; inset: 0; border-radius: inherit;
  background: linear-gradient(to bottom, rgba(255, 255, 255, .08), rgba(255, 255, 255, 0) 45%);
  box-shadow: inset 0 1px 0 rgba(255, 255, 255, .07); }
.nc-glow { position: absolute; top: calc(var(--row) * -.55); height: calc(var(--row) * 2.1); width: calc(var(--row) * 3.2); border-radius: 50%;
  background: radial-gradient(closest-side, color-mix(in srgb, var(--glow-a) 70%, #fff), var(--glow-a) 22%,
    color-mix(in srgb, var(--glow-b) 70%, transparent) 50%, transparent 100%);
  filter: blur(9px); --k: var(--gl); opacity: calc(.3 + var(--k) * .7); transform: scale(calc(.85 + var(--k) * .25)); }
.nc-glow.l { left: calc(var(--row) * -1.5); }
.nc-glow.r { right: calc(var(--row) * -1.5); --k: var(--gr); }
.nc:not(.drop) .nc-glow.l { left: calc(var(--f) - var(--row) * 1.5); }
.nc:not(.drop) .nc-glow.r { right: calc(var(--f) - var(--row) * 1.5); }
/* Each state has its colour: listening cyan, thinking indigo, responding blue, waiting for an OK a calm teal,
   trouble coral (the panel's and the cursor's error colour). The colours ease from one to the next (registered properties, see @property below). */
.nc[data-mode="listen"] { --glow-a: #7ff3ff; --glow-b: #1fa8ff; }
.nc[data-mode="think"], .nc[data-mode="tool"] { --glow-a: #a9b6ff; --glow-b: #5a4dff; }
.nc[data-mode="ask"] { --glow-a: #8ff5e0; --glow-b: #1fb5a0; }
.nc[data-mode="error"] { --glow-a: #ffb4a8; --glow-b: #ff6a5a; }
@property --glow-a { syntax: '<color>'; inherits: true; initial-value: #6fd6ff; }
@property --glow-b { syntax: '<color>'; inherits: true; initial-value: #2a6bff; }
.nc-mark { flex: none; color: #fff; font: 800 15px/1 "Doto", "Martian Mono", "Roamies Arabic", ui-monospace, monospace;
  letter-spacing: .02em; text-shadow: 0 0 10px rgba(0, 30, 90, .55); white-space: nowrap; }
.nc:not(.drop) .nc-globe { order: -1; }
.nc:not(.drop) .nc-status { margin-left: auto; max-width: min(${STATUS_MAX}px, var(--wing) - 20px); }
.nc:not(.drop) .nc-mark { max-width: calc(var(--wing) - 54px); overflow: hidden; text-overflow: ellipsis; }
.nc-row { position: absolute; left: 0; right: 0; top: 0; height: var(--row); display: flex; align-items: center; gap: 8px;
  padding: 0 16px 0 12px; box-sizing: border-box; opacity: 0; transition: opacity .18s ease .22s; }
.nc.full .nc-row, .nc.compact .nc-row { opacity: 1; }
@media (max-width: 420px) {
  .nc:not(.drop) .nc-globe { display: none; }
  .nc:not(.drop) .nc-mark { max-width: calc(var(--wing) - 16px); }
  .nc:not(.drop) .nc-row { padding-inline: 12px; }
  .nc:not(.drop) .nc-status { max-width: calc(var(--wing) - 16px); }
}
.nc.closing .nc-row, .nc.closing .nc-body { opacity: 0; transition: opacity .1s ease; }
/* desktop.html pins every canvas to the page's top-left (the sidekick's stage): not these. */
.nc canvas { position: static; left: auto; top: auto; transform: none; will-change: auto; cursor: inherit; touch-action: auto; }
.nc-globe { flex: none; width: 28px; height: 28px; image-rendering: pixelated; }
/* The status is capped (STATUS_MAX), so a long tool line ends in … instead of stretching the pill past the card. */
.nc-status { flex: none; display: flex; align-items: center; gap: 8px; color: var(--ink); white-space: nowrap; max-width: ${STATUS_MAX}px;
  overflow: hidden; text-overflow: ellipsis; }
/* Sentence case and a step quieter than the name: the name is who, the status is what's happening. */
.nc-label { display: inline-block; max-width: ${STATUS_MAX}px; overflow: hidden; text-overflow: ellipsis; will-change: transform, opacity;
  font-size: 12px; line-height: 1.4; color: var(--ink); }
/* The waveform and the lens ease in when they appear. */
@keyframes nc-in { from { opacity: 0; transform: scaleX(.3); } }
.nc[data-mode="listen"] .nc-wave, .nc[data-mode="talk"] .nc-wave { animation: nc-in .32s cubic-bezier(.2, .8, .2, 1); }
/* The waveform: the agent's own voice while it speaks, the mic while it listens. */
.nc-wave { display: none; width: 64px; height: 24px; }
.nc[data-mode="listen"] .nc-wave, .nc[data-mode="talk"] .nc-wave { display: block; }
.nc[data-mode="talk"] .nc-label, .nc[data-mode="listen"] .nc-label { display: none; }
/* Liquid: while it pours out of the notch or melts back in, a bridge of liquid glass (the goo layer below) joins the
   capsule to the notch; the capsule stays solid, its contents come in once it has split off. */
.nc.drop.liquid .nc-row, .nc.drop.liquid .nc-skin { opacity: 0; transition: opacity .12s ease; }
.nc.drop.liquid { box-shadow: none !important; }
.nc.drop .nc-skin, .nc.drop .nc-row { transition: opacity .16s ease; }
.nc-goo { position: fixed; top: 0; left: 0; width: 500px; height: 140px; z-index: 8; pointer-events: none; display: none; }
.nc-goo .g-layer { position: absolute; inset: 0; }
.nc-goo .g-fill { filter: url(#nc-fill-f); }
.nc-goo i { position: absolute; display: block; background: #000; }
.nc-goo .g-notch { border-radius: 0 0 14px 14px; }
.nc-goo .g-tongue { border-radius: 0 0 50% 50% / 0 0 16px 16px; }
.nc[data-mode="error"] .nc-status, .nc[data-mode="error"] .nc-label { color: #ffb4a8; }
.nc-body { position: absolute; left: 0; right: 0; top: var(--row); padding-inline: 20px; box-sizing: border-box; opacity: 0;
  transition: opacity .2s ease .18s; }
/* Words show the frame they arrive: no fade on the way in. */
.nc.full .nc-body { opacity: 1; transition: opacity 0s; }
/* Notch style: the reply is inside the shape, so it's cut to the shape while it grows and shrinks. */
.nc:not(.drop) .nc-body { clip-path: inset(0 0 max(0px, calc(100% - var(--h) + var(--row))) 0); }
.nc-content { width: calc(var(--bw, ${OPEN_W}px) - 40px); padding-block: 6px 16px; }
.nc-content [hidden] { display: none; }
/* The scrollbar has its own lane in the card's right margin (--sb wide), so it never sits over the words, whether the
   system draws it over the content (macOS's default) or beside it; the words keep the same width either way. */
.nc-text { --sb: 12px; margin: 0 calc(-1 * var(--sb)) 0 0; padding-right: var(--sb); box-sizing: border-box; scrollbar-gutter: stable;
  max-height: ${MAX_BODY}px; overflow: hidden auto; overscroll-behavior: contain; white-space: pre-wrap; overflow-wrap: anywhere; color: var(--ink);
  scrollbar-width: thin; scrollbar-color: rgba(120,255,226,.35) transparent;
  -webkit-mask-image: linear-gradient(to bottom, transparent 0, #000 14px, #000 calc(100% - 14px), transparent 100%); }
/* Long replies scroll (wheel or trackpad); the edges fade only where there's more to see. */
.nc-text::-webkit-scrollbar { width: 6px; }
.nc-text::-webkit-scrollbar-thumb { background: rgba(120,255,226,.35); border-radius: 3px; }
.nc-text::-webkit-scrollbar-track { background: transparent; }
.nc-text.top { -webkit-mask-image: linear-gradient(to bottom, #000 calc(100% - 14px), transparent 100%); }
.nc-text.end { -webkit-mask-image: linear-gradient(to bottom, transparent 0, #000 14px); }
.nc-text.top.end { -webkit-mask-image: none; }
.nc-heard { color: var(--ink-3); }
/* Each line is its own paragraph with its own direction (Arabic and Hebrew run right to left, in the Arabic font). */
.nc-line:dir(rtl) { font-family: "Roamies Arabic RTL", "Martian Mono", "Roamies Arabic", ui-monospace, Menlo, monospace; }
.nc-choices { display: flex; flex-wrap: wrap; gap: 8px; margin-top: 12px; }

.nc-choices button { display: inline-flex; align-items: center; gap: 8px; font: inherit; letter-spacing: inherit; line-height: 1.3; border-radius: var(--roam-radius);
  padding: 4px 14px; cursor: pointer; border: 1px solid var(--roam-edge); background: transparent; color: var(--ink);
  transition: background-color .15s ease, border-color .15s ease; }
.nc-choices button.k { padding: 5px 8px 5px 14px; }
.nc-choices button:hover { background: rgba(220, 255, 246, .08); }
.nc-choices button:first-child { background: var(--accent); border-color: var(--accent); color: #000; }
.nc-choices button:first-child:hover { background: #a8ffed; border-color: #a8ffed; }
.nc-choices button:focus-visible, .nc-choices button.sel { outline: 2px solid var(--ink); outline-offset: 2px; }
.nc-choices button:focus-visible { outline: 2px solid var(--ink); outline-offset: 2px; }
/* The key that answers it, inside its button. */
.nc-choices kbd { display: inline-grid; place-items: center; min-width: 18px; height: 18px; border-radius: 5px; font: 600 10px/1 "Martian Mono", ui-monospace, monospace;
  border: 1px solid rgba(220, 255, 246, .28); color: rgba(220, 255, 246, .7); }
.nc-choices button:first-child kbd { border-color: rgba(3, 39, 34, .35); color: rgba(3, 39, 34, .75); }
/* Was this right? under a reply that did something: a footer of its own, quiet buttons (not Allow's accent), and the
   thanks takes their place at the same height so the card doesn't jump. */
.nc-rate { display: flex; align-items: center; gap: 6px; margin-top: 10px; padding-top: 12px; min-height: 24px;
  border-top: 1px solid rgba(220, 255, 246, .1); font-size: 12px; line-height: 1.3; color: var(--ink-2); }
.nc-q { margin-inline-end: auto; }
.nc-rate button { display: inline-flex; align-items: center; gap: 6px; min-height: 24px; padding: 5px 10px; border: 0; border-radius: var(--roam-radius);
  font: inherit; letter-spacing: inherit; line-height: 1.3; background: transparent; color: rgba(220, 255, 246, .82); cursor: pointer;
  transition: background-color .15s ease, color .15s ease; }
.nc-rate button:hover { background: rgba(220, 255, 246, .1); color: var(--ink); }
.nc-rate button:focus-visible { outline: 2px solid var(--ink); outline-offset: 2px; }
.nc-rate button::before, .nc-thanks::before { content: ""; flex: none; width: 14px; height: 14px; background: currentColor;
  -webkit-mask: var(--ico) center / contain no-repeat; mask: var(--ico) center / contain no-repeat; }
.nc-rate .up { --ico: url("data:image/svg+xml,${ICON(UP)}"); }
.nc-rate .down { --ico: url("data:image/svg+xml,${ICON(DOWN)}"); }
.nc-thanks { display: inline-flex; align-items: center; gap: 8px; padding: 5px 0; color: rgba(220, 255, 246, .82);
  --ico: url("data:image/svg+xml,${ICON(CHECK)}"); animation: nc-thanks .28s cubic-bezier(.2, .8, .2, 1); }
.nc-thanks::before { background: var(--accent); }
@keyframes nc-thanks { from { opacity: 0; transform: translateY(3px); } }
@media (prefers-reduced-motion: reduce) {
  .nc, .nc.closing { transition: opacity .18s ease; }
  .nc-goo { display: none !important; }
  .nc *, .nc.closing * { transition: none !important; animation: none !important; }
}
.nc-sr { position: fixed; width: 1px; height: 1px; margin: -1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
@media (forced-colors: active) { .nc { border: 2px solid CanvasText; } }
`;
  const style = document.createElement('style');
  style.textContent = css;
  document.head.appendChild(style);

  const el = document.createElement('div');
  el.className = 'nc drop'; // the capsule is the default; 'spread' is the alternative
  // Screen readers hear the reply once it's whole (and Allow questions, and errors), not every streamed word.
  const sr = document.createElement('p');
  sr.className = 'nc-sr';
  sr.setAttribute('role', 'status');
  let announceT;
  const announce = (t) => { clearTimeout(announceT); sr.textContent = ''; announceT = setTimeout(() => { sr.textContent = String(t ?? '').replace(/\*\*|__|`|^#+\s*/gm, ''); }, 60); };
  el.innerHTML = '<div class="nc-skin" aria-hidden="true"><i class="nc-glow l"></i><i class="nc-glow r"></i></div>'
    + '<div class="nc-row"><span class="nc-mark">JARVIS</span><canvas class="nc-globe" aria-hidden="true"></canvas>'
    + '<div class="nc-status"><canvas class="nc-wave" aria-hidden="true"></canvas><span class="nc-label"></span></div></div>'
    + '<div class="nc-body"><div class="nc-content"><div class="nc-text"></div><div class="nc-choices" hidden></div><div class="nc-rate" hidden></div></div></div>';
  // Blur and threshold only the three shapes that form the liquid bridge.
  const goo = document.createElement('div');
  goo.className = 'nc-goo';
  goo.setAttribute('aria-hidden', 'true');
  const shapes = '<i class="g-notch"></i><i class="g-tongue"></i><i class="g-pill"></i>';
  goo.innerHTML = '<svg width="0" height="0" style="position:absolute">'
    + '<filter id="nc-fill-f" x="-20%" y="-20%" width="140%" height="140%" color-interpolation-filters="sRGB">'
    + '<feGaussianBlur in="SourceAlpha" stdDeviation="7" result="b"/>'
    + '<feColorMatrix in="b" type="matrix" values="0 0 0 0 0  0 0 0 0 0  0 0 0 0 0  0 0 0 34 -15" result="shape"/>'
    + '<feFlood flood-color="#000"/><feComposite in2="shape" operator="in"/></filter>'
    + `</svg><div class="g-layer g-fill">${shapes}</div>`;
  const gNotch = goo.querySelector('.g-notch'), gTongue = goo.querySelector('.g-tongue'), gPill = goo.querySelector('.g-pill');
  const place = (e, css) => Object.assign(e.style, css);
  const mount = () => { if (!el.isConnected) document.body.append(goo, el, sr); };
  if (document.body) mount(); else document.addEventListener('DOMContentLoaded', mount);
  // Text is measured to size the capsule: measure again once the fonts are in (else 'Searching the web' gets cut).
  document.fonts?.ready?.then(() => refit?.());
  document.fonts?.addEventListener?.('loadingdone', () => refit?.());
  const $ = (s) => el.querySelector(s);
  const body = $('.nc-body'), content = $('.nc-content'), mark = $('.nc-mark');
  const globe = $('.nc-globe'), label = $('.nc-label'), textEl = $('.nc-text'), choicesEl = $('.nc-choices'), rateEl = $('.nc-rate'), wave = $('.nc-wave');

  // ---------- geometry ----------
  // The notch as the shell reported it (main.rs safe_js): left edge, width and height in this screen's CSS px.
  const notch = () => {
    const n = R.safe?.notch;
    if (n && n.w > 0) return { x: n.x, w: n.w, h: n.h, real: true };
    // No notch: a capsule as tall as the menu bar (or a slim one), with nothing to hide in at rest.
    const h = clamp((R.safeTop0 ?? R.safe?.top) || 30, 26, 40);
    return { x: innerWidth / 2 - 90, w: 180, h, real: false };
  };
  const reduced = () => motion.matches;
  let shape = 'rest';
  const drop = () => el.classList.contains('drop');
  // While it's open, the top of the screen down to its bottom edge (card included) is the capsule's: R.safe.top is
  // raised so drawings, cards and the sidekick are placed below it. Put back when it closes.
  const reserve = (px) => {
    R.notchReserve = px;
    if (R.safeTop0 == null) R.safeTop0 = R.safe?.top ?? 0;
    if (R.safe) R.safe.top = Math.max(R.safeTop0, px);
  };
  // The shape it should have now: open for a prompt or a reply (unless folded), else the slim one.
  // The card waits for the pill to split off the notch, and goes back in before the pill does.
  const want = () => (!st.retractT && st.liq?.dir !== 'out' && (st.prompt || ((st.text || st.heard) && !st.folded)) ? 'full' : 'compact');
  const apply = (s) => {
    if (drop()) return applyDrop(s);
    el.style.setProperty('--y', '0px');
    const n = notch(), row = Math.max(n.h, 34);
    el.style.left = `calc(${n.x + n.w / 2}px - var(--w) / 2)`;
    el.style.setProperty('--row', `${row}px`);
    // Left wing: globe and name; right wing: the status. Both as wide as the wider one, so it stays centred.
    const wing = Math.max(WING, st.markW + 66, st.statusW + 34);
    let w = n.w, h = n.real ? n.h : 0, r = n.real ? n.h * 0.36 : 0;
    if (s === 'compact') { w = Math.min(innerWidth - 24, n.w + wing * 2); h = row; r = row / 2; }
    else if (s === 'full') {
      w = st.bodyW; h = row + st.bodyH; r = 26;
    }
    el.style.setProperty('--wing', `${Math.max(0, (w - n.w) / 2)}px`);
    el.style.setProperty('--w', `${Math.round(w)}px`);
    el.style.setProperty('--h', `${Math.round(h)}px`);
    el.style.setProperty('--r', `${Math.round(r)}px`);
    // The fillets only make sense against a real notch, or once there's a capsule to flow from.
    el.style.setProperty('--f', `${s === 'rest' && !n.real ? 0 : FILLET}px`);
    el.classList.toggle('compact', s === 'compact');
    el.classList.toggle('full', s === 'full');
    shape = s;
    reserve(s === 'rest' ? 0 : Math.round(h + 10));
  };
  // Drop: at rest a pill hidden inside the notch (or above the top edge); out, a pill floating GAP below it.
  const applyDrop = (s) => {
    const n = notch(), row = DROP_ROW;
    el.style.left = `calc(${n.x + n.w / 2}px - var(--w) / 2)`;
    el.style.setProperty('--row', `${row}px`);
    el.style.setProperty('--f', '0px');
    let w = n.real ? n.w * 0.62 : 120, h = n.real ? Math.min(n.h, row) : row, r = h / 2, y = n.real ? 0 : -row - 12;
    if (s !== 'rest') {
      const side = Math.max(st.markW, st.statusW);
      w = Math.min(OPEN_W, Math.max(200, 2 * (side + 20 + 12) + 30, st.minW || 0)); h = row; r = row / 2; y = n.h + GAP;
    }
    // Within a turn the pill only grows: a shorter status doesn't shrink it and grow it again a moment later.
    if (s !== 'rest') st.minW = w;
    el.style.setProperty('--w', `${Math.round(Math.min(w, innerWidth - 24))}px`);
    el.style.setProperty('--h', `${Math.round(h)}px`);
    el.style.setProperty('--r', `${Math.round(r)}px`);
    el.style.setProperty('--y', `${Math.round(y)}px`);
    el.classList.toggle('compact', s === 'compact');
    el.classList.toggle('full', s === 'full');
    shape = s;
    const card = s === 'full' ? 8 + st.bodyH : 0;
    reserve(s === 'rest' ? 0 : Math.round(y + h + card + 12));
  };

  // ---------- state ----------
  const st = { markW: 0, statusW: 0, bodyW: OPEN_W, bodyH: 0, mode: null, open: false, text: '', heard: '', mic: 0, lingerAt: 0, linger: 0, speech: null, prompt: null, hover: false, closeT: 0, folded: false, px: null, py: null, g: 0.4, look: 'jarvis', liq: null, follow: true };
  let raf = 0, last = 0;
  const jst = { t: 0, dt: 0.016, mode: null, act: null, actA: 0, open: 1, look: [0, 0], sq: 0, wide: 0, dizzy: 0, happy: 0, sleepy: 0, voice: null, heard: 0 };

  const statusEl = $('.nc-status');
  const setMode = (m, words = '') => {
    if (st.mode === m && label.textContent === words) return;
    st.mode = m;
    el.dataset.mode = m ?? '';
    label.textContent = words;
    st.statusW = null;
    statusEl.getAnimations?.().forEach((a) => a.cancel());
    if (!st.open || shape === 'rest') return;
    refit();
    if (!reduced() && m !== 'talk' && m !== 'listen') {
      statusEl.animate?.([{ opacity: 0.4, transform: 'translateY(2px)' }, { opacity: 1, transform: 'none' }],
        { duration: 160, easing: 'ease-out' });
    }
  };
  const show = () => {
    mount();
    R.wake?.();
    clearTimeout(st.closeT);
    if (st.retractT) { clearTimeout(st.retractT); st.retractT = 0; refit(); }
    if (st.open && !el.classList.contains('closing')) return;
    st.open = true;
    el.classList.remove('closing');
    if (!el.classList.contains('on')) {
      // From the notch's own size, with no transition, then let it spring out.
      el.style.transition = 'none';
      apply('rest');
      el.classList.add('on');
      void el.offsetWidth;
      el.style.transition = '';
    }
    pour('out');
    // Measured now it's open: text set while it was closed (a line said on its own, a prompt) wasn't.
    refit();
    if (!raf) { last = performance.now(); raf = requestAnimationFrame(frame); }
  };
  const close = () => {
    if (!st.open || st.retractT) return;
    clearTimeout(announceT);
    st.hover = false;
    // A card out: it slides back up into the pill first, then the pill goes into the notch.
    if (drop() && shape === 'full' && !reduced()) {
      st.prompt = null; st.lingerAt = 0; hot(false);
      st.retractT = setTimeout(() => { st.retractT = 0; close(); }, 320);
      apply('compact');
      return;
    }
    st.open = false; st.prompt = null; st.lingerAt = 0;
    pour('in');
    hot(false); el.classList.remove('hov');
    el.classList.add('closing');
    apply('rest');
    clearTimeout(st.closeT);
    st.closeT = setTimeout(() => {
      if (st.open) return;
      el.classList.remove('on', 'closing');
      st.liq = null; goo.style.display = 'none'; el.classList.remove('liquid'); st.folded = false; st.minW = 0; st.statusW = null;
      st.text = ''; st.heard = ''; st.speech = null; st.follow = true; textEl.textContent = ''; choicesEl.hidden = true; choicesEl.textContent = ''; unrate(); setMode(null, '');
    }, reduced() ? 200 : 760);
  };
  // Which ends of the text have more past them (they fade), and whether the newest line is in view.
  const edges = () => {
    const below = textEl.scrollHeight - textEl.scrollTop - textEl.clientHeight;
    textEl.classList.toggle('top', textEl.scrollTop <= 1);
    textEl.classList.toggle('end', below <= 1);
    return below;
  };
  // Only their own scrolling (wheel, trackpad, touch, keys, the scrollbar) decides it: replacing the text as words
  // stream in also moves it, and that mustn't count as scrolling up.
  let userAt = -Infinity;
  for (const ev of ['wheel', 'touchmove', 'pointerdown', 'keydown']) textEl.addEventListener(ev, () => { userAt = performance.now(); }, { passive: true });
  textEl.addEventListener('scroll', () => {
    const below = edges();
    if (performance.now() - userAt > 800) return;
    st.follow = below <= 4;
    st.lingerAt &&= performance.now(); // reading it: it doesn't fold away mid-scroll
  }, { passive: true });
  // Grows (or shrinks) to fit what's in it, once the text has laid out.
  // One re-fit per frame at most, however fast the words stream in.
  let fitQ = 0;
  const refit = () => {
    if (!st.open || fitQ) return;
    fitQ = requestAnimationFrame(() => {
      fitQ = 0;
      if (!st.open) return;
      // Measure the final width, not the animated shell. Hidden rows contribute neither height nor margins.
      const width = Math.min(drop() ? OPEN_W : Math.max(OPEN_W, notch().w + 2 * (WING + 20)), innerWidth - 24);
      body.style.setProperty('--bw', `${width}px`);
      const height = content.offsetHeight, scrollH = textEl.scrollHeight;
      // Measure the intrinsic text, not the space available partway through an animation.
      const markW = mark.scrollWidth;
      const statusW = Math.min(STATUS_MAX, Math.max(label.scrollWidth, wave.offsetWidth));
      if (st.follow && scrollH > textEl.clientHeight) textEl.scrollTop = scrollH;
      edges();
      const next = want();
      if (shape === next && width === st.bodyW && height === st.bodyH && st.statusW === statusW && st.markW === markW && !st.layoutDirty) return;
      st.layoutDirty = false;
      st.markW = markW; st.statusW = statusW; st.bodyW = width; st.bodyH = height;
      body.style.setProperty('--bh', `${height}px`);
      apply(next);
    });
  };
  const render = () => {
    const words = st.text || st.heard;
    textEl.classList.toggle('nc-heard', !st.text && !!st.heard);
    // Keep earlier lines mounted as tokens arrive, including when the reader scrolls back.
    const lines = words ? words.replace(/\*\*|__|`|^#+\s*/gm, '').split('\n') : [];
    const kids = textEl.children;
    while (kids.length > lines.length) kids[kids.length - 1].remove();
    for (let i = 0; i < lines.length; i++) {
      let d = kids[i];
      if (!d) {
        d = document.createElement('div'); d.className = 'nc-line'; d.dir = 'auto';
        textEl.appendChild(d);
      }
      const line = lines[i] || '\u200b';
      if (d.textContent !== line) d.textContent = line;
    }
    refit();
  };
  // It takes clicks only while it has buttons or something to read (hovering keeps it open).
  const hot = (on) => el.classList.toggle('hot', !!on);

  // ---------- the globe ----------
  const CELLS = 28;
  const gctx = globe.getContext('2d');
  const drawGlobe = (dt, playing, level) => {
    const dpr = devicePixelRatio || 1, px = Math.max(1, Math.round(dpr));
    if (globe.width !== CELLS * px) { globe.width = globe.height = CELLS * px; }
    gctx.clearRect(0, 0, globe.width, globe.height);
    jst.dt = dt; jst.t += dt;
    jst.mode = st.mode === 'error' ? null : playing ? 'talk' : st.mode === 'tool' ? 'think' : st.mode;
    jst.voice = playing ? level : null;
    jst.heard = st.mic;
    jst.happy = st.mode === 'done' ? 0.6 : 0;
    jst.mouth = playing ? (jst.voice > 0.35 ? 'talk2' : jst.voice > 0.08 ? 'talk1' : null) : st.mode === 'error' ? 'frown' : null;
    jst.brow = st.mode === 'think' || st.mode === 'tool' ? 'raised' : null;
    jst.reduced = reduced(); jst.spin ??= 0; jst.open = !jst.reduced && jst.t % 4.2 < .12 ? 0 : 1;
    const look = R.people?.[st.look] || (st.look === 'classic' ? R.classic : R.jarvis);
    const center = globe.width / 2;
    look?.body({ ctx: gctx }, center, center, center * .94, jst);
  };

  // ---------- the waveform ----------
  const wctx = wave.getContext('2d');
  const PTS = 36;
  const wv = new Float32Array(PTS), wv2 = new Float32Array(PTS);
  let wpeak = 0.2;
  const drawWave = (t) => {
    const dpr = devicePixelRatio || 1, W = 64, H = 24;
    if (wave.width !== Math.round(W * dpr)) { wave.width = Math.round(W * dpr); wave.height = Math.round(H * dpr); }
    wctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    wctx.clearRect(0, 0, W, H);
    const smp = R.voiceOut?.samples?.();
    if (smp) {
      // The real thing: the voice's last few milliseconds, each slice's strongest swing (sign kept), auto-gained
      // so quiet and loud speech both fill the slot, eased frame to frame so it flows instead of flickering.
      const seg = Math.floor(smp.length / PTS);
      let pk = 0;
      for (let i = 0; i < PTS; i++) {
        let m = 0;
        for (let j = i * seg; j < (i + 1) * seg; j++) if (Math.abs(smp[j]) > Math.abs(m)) m = smp[j];
        wv2[i] = m; pk = Math.max(pk, Math.abs(m));
      }
      wpeak += (Math.max(0.1, pk) - wpeak) * (pk > wpeak ? 0.2 : 0.04);
      // Neighbours blended in, then eased toward: it flows like a wave instead of flickering sample to sample.
      for (let i = 0; i < PTS; i++) {
        const v = (wv2[Math.max(0, i - 1)] + 2 * wv2[i] + wv2[Math.min(PTS - 1, i + 1)]) / 4 / wpeak;
        wv[i] += (v - wv[i]) * 0.3;
      }
    } else {
      // Listening: no samples from the mic here, so a wave whose height is the mic's level.
      const a = st.mode === 'listen' ? 0.15 + st.mic * 0.85 : 0;
      for (let i = 0; i < PTS; i++) {
        const x = i / PTS, target = a * (0.6 * Math.sin(x * 13 + t * 7.3) + 0.4 * Math.sin(x * 29 - t * 11.1));
        wv[i] += (target - wv[i]) * 0.3;
      }
    }
    // Pinned to the middle line at both ends (a Hann taper), so it reads as one wave and not a cut-off clip.
    const pt = (i, k) => [(i / (PTS - 1)) * W, H / 2 - wv[i] * k * (H / 2 - 2) * Math.sin(Math.PI * i / (PTS - 1)) ** 2];
    const path = (k) => {
      wctx.beginPath();
      let [x0, y0] = pt(0, k);
      wctx.moveTo(x0, y0);
      for (let i = 1; i < PTS; i++) { const [x1, y1] = pt(i, k); wctx.quadraticCurveTo(x0, y0, (x0 + x1) / 2, (y0 + y1) / 2); x0 = x1; y0 = y1; }
      wctx.lineTo(x0, y0);
    };
    wctx.lineCap = 'round'; wctx.lineJoin = 'round';
    // An echo underneath, flipped and dim, then the glow, then a bright core.
    path(-0.55); wctx.strokeStyle = 'rgba(70, 140, 255, .35)'; wctx.lineWidth = 1.2; wctx.shadowBlur = 0; wctx.stroke();
    path(1); wctx.strokeStyle = 'rgba(80, 170, 255, .55)'; wctx.lineWidth = 3.2; wctx.shadowColor = '#3d8bff'; wctx.shadowBlur = 8; wctx.stroke();
    wctx.strokeStyle = '#e9fbff'; wctx.lineWidth = 1.3; wctx.shadowBlur = 0; wctx.stroke();
  };

  // A reply can finish generating before its first audio chunk, or between two chunks.
  const speaking = () => st.speech != null && R.voiceOut?.finished
    ? !R.voiceOut.finished(st.speech) : !!(R.voiceOut?.speaking?.() || R.voiceOut?.playing?.());
  const frame = (now) => {
    const dt = Math.min(0.05, (now - last) / 1000); last = now;
    if (!el.classList.contains('on')) { raf = 0; return; }
    const playing = R.voiceOut?.playing?.(), level = playing ? R.voiceOut.level?.() ?? 0.4 : 0;
    if (drop()) dropStep(now);
    else if (st.liq || goo.style.display === 'block') { st.liq = null; goo.style.display = 'none'; el.classList.remove('liquid'); }
    if (drop() || innerWidth > 420) drawGlobe(dt, playing, level);
    // The glows, one each end:
    // listening: both breathe with the mic; thinking: a slow light drifting from one end to the other;
    // responding: both follow the voice, or flick softly with each word as text streams in; waiting for an OK: a slow
    // calm pulse; at rest after the answer: low and still.
    {
      const t = now / 1000, m = st.mode;
      let l, r;
      if (m === 'listen') { const v = 0.22 + st.mic * 0.78; l = v * (0.92 + 0.08 * Math.sin(t * 5)); r = v * (0.92 + 0.08 * Math.sin(t * 5 + 2)); }
      else if (playing) { const v = 0.25 + level * 0.75; l = r = v; }
      else if (m === 'think' || m === 'tool') { const p = 0.5 + 0.5 * Math.sin(t * 1.9); l = 0.3 + 0.6 * p; r = 0.3 + 0.6 * (1 - p); }
      else if (m === 'reply') { const flick = Math.exp(-(now - (st.tokAt ?? 0)) / 220); l = r = 0.5 + 0.35 * flick; }
      else if (m === 'ask') { l = r = 0.5 + 0.18 * Math.sin(t * 2.2); }
      else if (m === 'error') { l = r = 0.55; }
      else { l = r = 0.45 + 0.04 * Math.sin(t * 1.1); }
      const k = Math.min(1, dt * (m === 'listen' || playing ? 8 : 5));
      st.gl = (st.gl ?? 0.3) + (l - (st.gl ?? 0.3)) * k;
      st.gr = (st.gr ?? 0.3) + (r - (st.gr ?? 0.3)) * k;
      el.style.setProperty('--gl', st.gl.toFixed(3));
      el.style.setProperty('--gr', st.gr.toFixed(3));
    }
    const talking = speaking();
    if (st.open && !st.retractT && !st.prompt && st.mode !== 'listen' && st.mode !== 'error') {
      if (talking && (playing || st.speech != null || st.mode === 'talk')) setMode('talk');
      else if (!talking && st.mode === 'talk') {
        const status = st.lingerAt ? DONE : 'Answering';
        setMode(st.lingerAt ? 'done' : 'reply', st.folded && st.text ? st.text.replace(/\s+/g, ' ').trim() : status);
      }
    }
    if (st.open && (st.mode === 'listen' || st.mode === 'talk')) drawWave(now / 1000);
    if (st.open && st.lingerAt && !st.prompt) {
      if (talking || st.hover) st.lingerAt = now;
      else if (now - st.lingerAt > st.linger) close();
    }
    raf = requestAnimationFrame(frame);
  };

  // ---------- liquid ----------
  // pour('out'): the capsule leaves the notch like water: the notch bulges, a neck stretches down with the pill, thins
  // and splits, and the pill wobbles as it settles. pour('in') runs it backwards:
  // the notch reaches down, the pill squashes, stretches up into it and melts away.
  const OUT_MS = 820, IN_MS = 620;
  // Not on Linux: WebKitGTK draws the goo's filters as a solid black shape that breaks into stripes (#134).
  const LINUX = !!window.ROAMIE_LINUX;
  const pour = (dir) => {
    if (!drop() || reduced() || LINUX) { st.liq = null; return; }
    st.liq = { dir, t0: performance.now() };
    el.classList.add('liquid');
    goo.style.display = 'block';
    // Squash and stretch on the capsule itself, stepped by the frame loop (jellyStep).
    st.jelly = { kf: dir === 'out' ? JELLY_OUT : JELLY_IN, t0: st.liq.t0, ms: dir === 'out' ? OUT_MS : IN_MS };
  };
  // [time, x, y]. Out: it stretches as it pulls away, pinches off, and the release bounces it wide, then settles.
  // In: it squashes, stretches up toward the notch as the neck takes it, and is drawn in.
  const JELLY_OUT = [[0, 0.5, 0.6], [0.4, 0.9, 1.14], [0.62, 1.06, 0.9], [0.82, 0.985, 1.02], [1, 1, 1]];
  const JELLY_IN = [[0, 1, 1], [0.2, 1.05, 0.9], [0.58, 0.86, 1.14], [1, 0.5, 0.6]];
  // cubic-bezier(.33, .1, .3, 1), the jelly's easing.
  const ease = (t) => {
    let u = t;
    for (let i = 0; i < 6; i++) { const x = 3 * 0.33 * u * (1 - u) ** 2 + 3 * 0.3 * u * u * (1 - u) + u ** 3 - t, d = 3 * 0.33 * (1 - u) ** 2 + 6 * (0.3 - 0.33) * u * (1 - u) + 3 * (1 - 0.3) * u * u; if (Math.abs(d) < 1e-6) break; u = clamp(u - x / d, 0, 1); }
    return 3 * 0.1 * u * (1 - u) ** 2 + 3 * u * u * (1 - u) + u ** 3;
  };
  // The capsule's scale this frame: the jelly while it pours, times a slight swell while the cursor is on it.
  const jellyStep = (now) => {
    let sx = 1, sy = 1;
    const j = st.jelly;
    if (j) {
      const t = ease(clamp((now - j.t0) / j.ms, 0, 1));
      let k = 1;
      while (k < j.kf.length - 1 && j.kf[k][0] < t) k++;
      const [ta, xa, ya] = j.kf[k - 1], [tb, xb, yb] = j.kf[k], f = tb > ta ? clamp((t - ta) / (tb - ta), 0, 1) : 1;
      sx = xa + (xb - xa) * f; sy = ya + (yb - ya) * f;
      if (now - j.t0 >= j.ms) st.jelly = null;
    }
    st.hs = (st.hs ?? 1) + ((el.classList.contains('hov') ? 1.035 : 1) - (st.hs ?? 1)) * 0.25;
    if (Math.abs(st.hs - 1) < 0.001) st.hs = 1;
    el.style.scale = sx === 1 && sy === 1 && st.hs === 1 ? '' : `${(sx * st.hs).toFixed(4)} ${(sy * st.hs).toFixed(4)}`;
  };
  const liquidStep = (now) => {
    const q = st.liq;
    if (!q) return;
    const n = notch(), u = clamp((now - q.t0) / (q.dir === 'out' ? OUT_MS : IN_MS), 0, 1);
    const r = el.getBoundingClientRect(), cx = n.x + n.w / 2;
    const ox = cx - 250;
    goo.style.left = `${ox}px`;
    // The notch blob stays the notch (black on black), or a lip above the top edge on screens without one.
    const top = n.real ? 0 : -24, base = n.real ? n.h : 0, nw = n.real ? n.w : 120;
    // Inset: the blur's threshold grows a shape by a few px, and nothing may show around the real notch.
    place(gNotch, { left: `${cx - nw / 2 + 4 - ox}px`, top: `${top}px`, width: `${nw - 8}px`, height: `${base - top - 4}px` });
    // The tongue: a stream from the middle of the notch. Out: it holds on to the top of the pill as it falls, then
    // thins and pulls back up, and the stream splits. In: it reaches down, takes hold, and the pill rises up it.
    const reach = r.top + r.height * 0.4;
    let len, wid;
    if (q.dir === 'out') {
      // Holds the pill as it falls (a wide neck), then thins to a thread and snaps back up into the notch.
      if (u < 0.4) { len = reach; wid = 0.5 - 0.12 * (u / 0.4); }
      else { const k = clamp((u - 0.4) / 0.22, 0, 1), e = k * k * (3 - 2 * k); len = reach + (base - 14 - reach) * e; wid = 0.38 - 0.32 * e; }
    } else {
      // Reaches down, takes hold, widens as the pill rises into it.
      const k = clamp(u / 0.35, 0, 1), e = 1 - (1 - k) * (1 - k);
      len = base - 14 + (reach - base + 14) * e; wid = 0.08 + 0.42 * k;
    }
    place(gTongue, { left: `${cx - (nw * wid) / 2 - ox}px`, top: `${top}px`, width: `${nw * wid}px`, height: `${Math.max(0, len - top)}px` });
    // The pill blob follows the capsule exactly (its live box, jelly included).
    place(gPill, { left: `${r.left - ox}px`, top: `${r.top}px`, width: `${r.width}px`, height: `${r.height}px`, borderRadius: `${r.height / 2}px` });
    // The contents come in the moment the neck snaps, not after the wobble: words should never wait on the motion.
    // Once the neck has snapped (u 0.62) the goo has nothing left to show; its copy of the pill trails the real one by a
    // frame while it springs, so it's hidden at once (else a sliver of it peeks out above the capsule).
    if (q.dir === 'out' && u >= 0.55) el.classList.remove('liquid');
    if (q.dir === 'out' && u >= 0.64) { st.liq = null; goo.style.display = 'none'; refit(); return; }
    if (u >= 1) { st.liq = null; goo.style.display = 'none'; }
  };

  // Drop: the lens looks at the cursor. The pill itself stays put under the notch.
  const dropStep = (now) => {
    if (!reduced()) jellyStep(now);
    liquidStep(now);
    let look = [0, 0];
    if (st.open && !st.liq && st.px != null) {
      const n = notch(), dx = st.px - (n.x + n.w / 2), dy = st.py - (n.h + GAP + DROP_ROW / 2);
      const dist = Math.hypot(dx, dy);
      if (dist < 520) look = [clamp(dx / 260, -1, 1), clamp(dy / 200, -1, 1)];
    }
    jst.look = look;
  };

  // ---------- pointer ----------
  const within = (r, x, y) => x >= r.left && x <= r.right && y >= r.top && y <= r.bottom;
  const inside = (x, y) => {
    if (!st.open || st.retractT) return false;
    // The drop card hangs below the pill, outside its box.
    return within(el.getBoundingClientRect(), x, y) || (drop() && shape === 'full' && within(body.getBoundingClientRect(), x, y));
  };
  // Clicks go to the app below unless there's something to act on: Allow buttons, or a reply to fold or open.
  const takes = () => !!st.prompt || !!st.text;
  R.notchHit = (x, y, sample = true) => {
    if (!sample) return inside(x, y) && takes();
    st.px = x; st.py = y;
    const on = inside(x, y);
    st.hover = on;
    el.classList.toggle('hov', on && drop() && shape === 'compact');
    const take = on && takes();
    hot(take);
    return take;
  };
  // Linux takes clicks by region (host.js): the capsule's box, while it has something to click.
  R.notchTakes = () => st.open && !st.retractT && takes();
  R.notchRect = () => {
    if (!st.open || st.retractT) return null;
    const a = el.getBoundingClientRect(), b = drop() && shape === 'full' ? body.getBoundingClientRect() : a;
    const l = Math.min(a.left, b.left), t = Math.min(a.top, b.top);
    return [l, t, Math.max(a.right, b.right) - l, Math.max(a.bottom, b.bottom) - t];
  };
  // A click on the capsule (not a button) folds it away: the reply's been read.
  // Drop: a click folds the reply into the pill (its first words as the status) and opens it again.
  el.addEventListener('pointerdown', (e) => {
    if (e.target.closest('button, .nc-body') || st.prompt) return;
    if (!drop()) { if (!speaking() && !R.notch._busy?.()) close(); return; }
    if (!st.text || st.retractT) return;
    st.folded = !st.folded;
    if (st.folded) st.preFoldW = st.minW; else st.minW = st.preFoldW ?? 0;
    st.lingerAt &&= performance.now();
    if (st.mode !== 'talk') setMode(st.mode, st.folded ? st.text.replace(/\s+/g, ' ').trim() : st.mode === 'done' ? DONE : 'Answering');
    refit();
  });
  addEventListener('resize', () => { st.layoutDirty = true; refit(); });

  // ---------- API ----------
  // A new turn starts clean: anything left from the last one (a reply still lingering, or one folding away) goes.
  const fresh = () => {
    clearTimeout(announceT);
    st.text = ''; st.heard = ''; st.prompt = null; st.folded = false; st.lingerAt = 0; st.speech = null; st.minW = 0; st.statusW = null; st.follow = true;
    textEl.textContent = ''; choicesEl.hidden = true; choicesEl.textContent = ''; unrate();
    st.layoutDirty = true;
    if (st.open) refit();
  };
  const closing = () => !st.open || el.classList.contains('closing') || !!st.retractT;
  // Rating the reply: onRate(good) once, from Good or Wrong. Gone with the reply, a new turn, or an Allow question.
  function unrate() { st.rate = null; rateEl.hidden = true; rateEl.textContent = ''; }
  const rate = (onRate) => {
    st.rate = onRate;
    rateEl.textContent = '';
    const q = document.createElement('span');
    q.className = 'nc-q'; q.textContent = 'Was this right?';
    rateEl.appendChild(q);
    for (const [word, good] of [['Yes', true], ['No', false]]) {
      const b = document.createElement('button');
      b.type = 'button'; b.className = good ? 'up' : 'down'; b.textContent = word;
      b.setAttribute('aria-label', good ? 'Yes, that was right' : 'No, that was wrong');
      b.addEventListener('click', (e) => {
        e.stopPropagation?.();
        const f = st.rate; unrate();
        // Either answer is acknowledged in the buttons' place (No used to just make them vanish).
        const t = document.createElement('span');
        t.className = 'nc-thanks'; t.textContent = good ? 'Thanks, noted' : 'Noted. Tell me what to fix';
        rateEl.appendChild(t); rateEl.hidden = false; announce(t.textContent);
        st.lingerAt &&= performance.now();
        refit();
        f?.(good);
      });
      rateEl.appendChild(b);
    }
    rateEl.hidden = false;
    refit();
  };
  const DONE = 'Done';
  const linger = () => {
    // Long enough to read it: about a third of a second a word, between 3 and 14 seconds.
    const words = (st.text.match(/\S+/g) ?? []).length;
    st.linger = !st.text ? 0 : R.keepReplies ? Infinity : clamp(words * 320, 3000, 14000);
    st.lingerAt = performance.now();
  };
  R.notch = {
    enabled: false,
    get style() { return drop() ? 'drop' : 'spread'; },
    // The name on the capsule: the look's own (JARVIS, Roamie, …).
    set name(v) { mark.textContent = String(v || 'JARVIS'); refit(); },
    // The look in the lens: 'jarvis', a person ('anime', 'sarah', 'adrian', 'rita', 'ultren', 'glayos'), or 'classic' (the Roamie blob).
    set look(v) { st.look = String(v || 'jarvis'); jst.swing = null; },
    set style(v) {
      const d = v === 'drop';
      if (d === drop()) return;
      // Change placement in place: rebuilding after a timeout loses the reply and can undo Esc.
      el.classList.toggle('drop', d);
      st.liq = st.jelly = null; el.style.scale = ''; goo.style.display = 'none'; el.classList.remove('liquid', 'hov');
      st.layoutDirty = true;
      if (st.open) refit();
    },
    get speaking() { return st.open && !st.retractT && speaking(); },
    get active() { return st.open && !st.retractT; },
    listen() {
      fresh(); setMode('listen', 'Listening'); render(); show();
    },
    level(v) { st.mic = clamp(+v || 0, 0, 1); },
    heard(text) { st.heard = String(text ?? ''); if (!st.text) render(); },
    // Where replies show: 'capsule' (default) or 'cursor' (the sidekick's bubble; the capsule shows the state only).
    replies: 'capsule',
    // Replies at the cursor: the capsule shows it's answering, the words are elsewhere.
    // While an Allow question waits, nothing else takes the card: what comes meanwhile shows once it's answered.
    replying() { if (st.prompt) return; st.tokAt = performance.now(); st.lingerAt = 0; if (st.mode !== 'talk') setMode('reply', 'Answering'); show(); },
    // The answer is being drawn on screen: the capsule folds its text away (one place for the answer) and says so.
    // A click on the pill still opens the text.
    yieldTo(words) { if (st.prompt) return; st.folded = true; st.lingerAt = 0; setMode('tool', words || 'Showing you'); show(); refit(); },
    // A new request: clears the last reply, then thinks.
    begin() { fresh(); this.think(); },
    think(text) {
      if (st.prompt) return;
      if (closing() || st.lingerAt) fresh();
      st.lingerAt = 0;
      if (st.mode !== 'tool' || text == null) setMode('think', 'Thinking');
      show();
    },
    tool(words) { if (st.prompt) return; if (closing() || st.lingerAt) fresh(); st.lingerAt = 0; setMode('tool', words || 'Working'); show(); },
    text(chunk) {
      if (st.prompt) { st.reply = (st.reply ?? '') + chunk; return; }
      if (closing()) fresh();
      st.lingerAt = 0;
      if (!st.text) chunk = String(chunk).replace(/^\s+/, '');
      st.text += chunk; st.heard = ''; st.tokAt = performance.now();
      if (!st.folded && st.mode !== 'talk') setMode('reply', 'Answering');
      render(); show();
    },
    done({ speech, rate: onRate } = {}) {
      // A turn cut short by talking again ends while the mic is already on: the capsule stays listening.
      if (st.mode === 'listen' && st.open) return;
      st.speech = speech ?? null;
      // Regression: lingering under a prompt let the next status wipe the Allow buttons. Answering it lingers instead.
      if (st.prompt) return;
      const talking = speaking(), trimmed = st.text.trimEnd();
      if (st.text !== trimmed) { st.text = trimmed; render(); }
      if (!st.text && !talking) { close(); return; }
      if (talking) { setMode('talk'); show(); }
      else if (!st.folded && st.mode !== 'error') setMode('done', DONE);
      if (st.text && st.mode !== 'error') announce(st.text);
      linger();
      if (st.text && typeof onRate === 'function' && st.mode !== 'error') rate(onRate);
    },
    fail(message, speech) {
      if (st.mode === 'listen' && st.open) return;
      if (closing()) fresh();
      unrate();
      st.text = String(message ?? 'Something went wrong.'); st.speech = speech ?? null;
      setMode('error', 'Couldn’t finish'); render(); show(); linger(); announce(st.text);
    },
    // At launch or when summoned, in place of the Roamie waving by the cursor: the compact capsule says hi and folds
    // back in by itself. Never over a turn, a reply or a question already in it.
    hello(words = 'Hi there') {
      if (st.prompt || R.notch._busy?.() || (st.open && !closing() && (st.text || st.mode !== 'done'))) return false;
      fresh(); setMode('done', String(words)); show();
      st.linger = 2600; st.lingerAt = performance.now();
      return true;
    },
    // A line on its own (a reminder, a greeting): out, said, back in.
    say(text, speech) { if (st.prompt || (R.notch._busy?.() && st.text) || (this.speaking && !speech)) return; fresh(); this.text(text); this.done({ speech }); },
    // The reply moved to the research card: the capsule stops showing it.
    reset() { if (st.prompt) { st.reply = ''; return; } st.text = ''; st.heard = ''; render(); },
    // Allow / Don't allow. onChoose(i): the first answers yes. The host's hidden field still takes Y, N, Tab, Enter.
    prompt(question, choices, onChoose) {
      if (closing()) fresh();
      const me = { onChoose };
      st.prompt = me; st.lingerAt = 0; st.folded = false;
      unrate();
      st.reply = st.text; // the reply so far comes back once it's answered
      st.text = String(question ?? '');
      setMode('ask', 'Confirm');
      announce(st.text);
      choicesEl.textContent = '';
      choices.forEach((c, i) => {
        const b = document.createElement('button');
        b.type = 'button'; b.textContent = c;
        // A yes/no question: the key that answers it (the host's field takes Y and N) sits in its button.
        if (choices.length === 2) {
          const k = document.createElement('kbd');
          k.textContent = i ? 'N' : 'Y'; k.setAttribute('aria-hidden', 'true');
          b.appendChild(k); b.classList.add('k');
        }
        b.addEventListener('click', (e) => { e.stopPropagation(); onChoose(i); });
        choicesEl.appendChild(b);
      });
      choicesEl.hidden = false;
      render(); show();
      return {
        select: (i) => [...choicesEl.querySelectorAll('button')].forEach((b, j) => b.classList.toggle('sel', j === i)),
        close: () => {
          if (st.prompt !== me) return; // already answered, or the capsule went away
          st.prompt = null; choicesEl.hidden = true;
          st.text = st.reply ?? ''; st.reply = null; render();
          if (R.notch._busy?.()) R.notch.think(); else R.notch.done({ speech: st.speech });
        },
        set() {}, focus() {},
      };
    },
    close,
    rect: () => R.notchRect(),
    // The host says whether a turn is still going, so an answered prompt goes back to thinking instead of closing.
    _busy: null,
  };
})();
