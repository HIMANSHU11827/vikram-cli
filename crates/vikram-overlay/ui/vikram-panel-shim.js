(() => {
  "use strict";
  if (window.__VIKRAM_PANEL_SHIM__) return;
  window.__VIKRAM_PANEL_SHIM__ = true;

  const queued = [];
  let pump = 0;

  const post = (msg) => {
    try {
      const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.vikram;
      if (handler && typeof handler.postMessage === "function") handler.postMessage(JSON.stringify(msg));
    } catch (_) {}
  };
  window.__vikramPanelPost = post;

  const deliver = (msg) => {
    const bridge = window.VikramPanelBridge;
    if (bridge && typeof bridge.onSidecarMessage === "function") {
      try { bridge.onSidecarMessage(msg); } catch (_) {}
      return;
    }
    queued.push(msg);
    if (!pump) {
      pump = setInterval(() => {
        const ready = window.VikramPanelBridge;
        if (!ready || typeof ready.onSidecarMessage !== "function") return;
        clearInterval(pump);
        pump = 0;
        while (queued.length) {
          try { ready.onSidecarMessage(queued.shift()); } catch (_) {}
        }
      }, 20);
    }
  };

  window.__TAURI__ = window.__TAURI__ || {};
  window.__TAURI__.core = window.__TAURI__.core || {};
  window.__TAURI__.core.invoke = async (cmd, args = {}) => {
    switch (cmd) {
      case "sidecar_send":
        deliver(args && typeof args === "object" ? args.msg || {} : {});
        return null;
      case "panel_hide":
        post({ type: "panel_close" });
        return null;
      case "panel_scale":
        return null;
      default:
        return null;
    }
  };
})();
