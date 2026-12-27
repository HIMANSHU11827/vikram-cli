(() => {
  "use strict";
  if (window.__VIKRAM_SHIM__) return;
  window.__VIKRAM_SHIM__ = true;
  window.ROAMIE_LINUX = true;

  const queued = [];
  let pump = 0;

  const post = (msg) => {
    try {
      const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.vikram;
      if (handler && typeof handler.postMessage === "function") {
        handler.postMessage(JSON.stringify(msg));
      }
    } catch (_) {}
  };
  window.__vikramPost = post;

  window.addEventListener("error", (event) => {
    post({
      type: "debug",
      kind: "js_error",
      message: String(event.message || ""),
      source: String(event.filename || ""),
      line: event.lineno || 0,
      col: event.colno || 0,
    });
  });
  window.addEventListener("unhandledrejection", (event) => {
    const reason = event.reason;
    post({
      type: "debug",
      kind: "js_rejection",
      message: String((reason && (reason.stack || reason.message)) || reason || ""),
    });
  });

  const deliver = (msg) => {
    const bridge = window.VikramBridge;
    if (bridge && typeof bridge.onSidecarMessage === "function") {
      bridge.onSidecarMessage(msg);
      return;
    }
    queued.push(msg);
    if (!pump) {
      pump = setInterval(() => {
        const ready = window.VikramBridge;
        if (!ready || typeof ready.onSidecarMessage !== "function") return;
        clearInterval(pump);
        pump = 0;
        while (queued.length) ready.onSidecarMessage(queued.shift());
      }, 20);
    }
  };

  const rectList = (raw) => {
    const out = [];
    if (!Array.isArray(raw)) return out;
    if (raw.length && typeof raw[0] === "object" && raw[0] !== null) {
      for (const r of raw) {
        const x = Number(r.x), y = Number(r.y), w = Number(r.w), h = Number(r.h);
        if ([x, y, w, h].every(Number.isFinite) && w > 0 && h > 0) out.push({ x, y, w, h });
      }
      return out;
    }
    for (let i = 0; i + 3 < raw.length; i += 4) {
      const x = Number(raw[i]), y = Number(raw[i + 1]), w = Number(raw[i + 2]), h = Number(raw[i + 3]);
      if ([x, y, w, h].every(Number.isFinite) && w > 0 && h > 0) out.push({ x, y, w, h });
    }
    return out;
  };

  window.__TAURI__ = window.__TAURI__ || {};
  window.__TAURI__.core = window.__TAURI__.core || {};
  window.__TAURI__.core.invoke = async (cmd, args = {}) => {
    switch (cmd) {
      case "sidecar_send":
        if (window.__VIKRAM_BOOT__ && window.__VIKRAM_BOOT__.trace) {
          try { post({ type: "debug", kind: "sidecar_send", message: JSON.stringify(args.msg || {}).slice(0, 240) }); } catch (_) {}
        }
        deliver(args.msg || {});
        return null;
      case "set_hit_rects":
        post({ type: "set_hit_rects", rects: rectList(args.rects) });
        return null;
      case "set_typing":
        post({ type: "set_keyboard", enabled: !!args.on });
        return null;
      case "set_hot":
        return null;
      case "esc_watch":
        post({ type: "esc_watch", on: !!args.on });
        return null;
      case "ink_wait":
        post({ type: "ink_wait", on: !!args.on });
        return null;
      case "buddy":
        return false;
      case "panel_hide":
        post({ type: "panel_hide" });
        return null;
      case "panel_scale":
        post({ type: "panel_scale", dpr: Number(args.dpr) || 1 });
        return null;
      default:
        return null;
    }
  };
})();
