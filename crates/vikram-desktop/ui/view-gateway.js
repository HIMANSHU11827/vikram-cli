(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { platforms: null, v3: null, loading: false, error: "" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.platforms && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      const [platforms, v3] = await Promise.all([
        vk.invoke("gateway_platforms").catch(function (e) { S.error = vk.errorText(e); return []; }),
        vk.invoke("v3_snapshot").catch(function () { return null; })
      ]);
      S.platforms = Array.isArray(platforms) ? platforms : [];
      S.v3 = v3;
    } catch (e) { S.error = vk.errorText(e); }
    S.loading = false;
    if (vk.state.view === "gateway") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("Messaging", { small: true, primary: true, icon: "message-square", onClick: function () { vk.setView("messaging"); } })
    ];
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.platforms) { root.appendChild(K.loadingState("Loading gateway status…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Gateway load issue", S.error));
    const v3 = S.v3 || {};
    const platforms = S.platforms || [];

    const cards = K.makeNode("div", "card-grid");
    cards.appendChild(K.card("V3 Gateway", [
      K.kvRow("Status", v3.connected ? "Connected" : "Offline"),
      K.kvRow("Endpoint", v3.gatewayUrl || "http://127.0.0.1:18789", { mono: true }),
      K.kvRow("Bots", String((v3.bots || []).length)),
      K.kvRow("Hives", String((v3.hives || []).length))
    ]));
    root.appendChild(cards);

    root.appendChild(K.sectionBlock("Messaging channels (" + platforms.length + ")", platforms.length
      ? platforms.map(function (p) {
          return K.listRow({
            icon: "message-square",
            label: p.name || "channel",
            desc: (p.fields || []).join(", "),
            pill: p.enabled ? "Enabled" : "Disabled",
            pillOn: !!p.enabled,
            onClick: function () { vk.setView("messaging"); }
          });
        })
      : [K.emptyState("message-square", "No gateway channels", "Configure channels in Messaging.")]));

    return root;
  }

  window.VK_MODULES.gateway = {
    icon: "radio",
    title: "Gateway",
    sub: "V3 HTTP/SSE gateway status and messaging platform bridges.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
