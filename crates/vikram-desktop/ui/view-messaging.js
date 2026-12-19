(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { data: null, loading: false, error: "", busy: "" };

  function isActive(vk) {
    return vk.state.view === "messaging";
  }

  async function load(vk, force) {
    if (S.loading) return;
    S.loading = true;
    if (force) S.error = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const list = await vk.invoke("list_platforms");
      S.data = Array.isArray(list) ? list : [];
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      if (!S.data) vk.showError("Messaging unavailable", e);
    }
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function actionButton(label, opts) {
    const btn = K.makeNode("button", "mini-btn" + (opts && opts.primary ? " is-primary" : "") + (opts && opts.danger ? " is-danger" : ""));
    btn.type = "button";
    btn.textContent = label;
    if (opts && opts.disabled) btn.disabled = true;
    if (opts && opts.title) btn.title = opts.title;
    if (opts && opts.onClick) btn.addEventListener("click", opts.onClick);
    return btn;
  }

  async function toggle(vk, platform, enabled) {
    const id = String(platform || "");
    if (!id || S.busy) return;
    S.busy = id;
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("set_platform_enabled", { platform: id, enabled: !!enabled });
      S.busy = "";
      await load(vk, true);
    } catch (e) {
      S.busy = "";
      vk.showError("Platform update failed", e);
      K.toast("Platform update failed: " + vk.errorText(e), { kind: "error" });
      if (isActive(vk)) vk.refreshView();
    }
  }

  function buildRow(vk, platform) {
    const id = String(platform.platform || platform.name || "");
    const name = String(platform.name || platform.platform || "Platform");
    const enabled = !!platform.enabled;
    const configured = !!platform.configured;
    const detail = platform.detail === null || platform.detail === undefined ? "" : String(platform.detail);
    const descParts = [];
    if (id && id !== name) descParts.push(id);
    if (detail) descParts.push(detail);
    const action = actionButton(enabled ? "Disable" : "Enable", {
      primary: !enabled,
      disabled: S.busy === id,
      onClick: function (event) {
        event.stopPropagation();
        toggle(vk, id, !enabled);
      }
    });
    return K.listRow({
      icon: "plug",
      label: name,
      desc: descParts.join(" · "),
      value: configured ? "Configured" : "Needs credential",
      pill: enabled ? "Enabled" : "Disabled",
      pillOn: enabled,
      action: action
    });
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) {
      root.appendChild(K.loadingState("Loading gateway platforms…"));
      return root;
    }
    if (S.error && !S.data) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk, true); } }));
      return root;
    }
    if (S.error) root.appendChild(K.banner("warn", "Could not refresh platforms", S.error));
    const list = S.data || [];
    if (!list.length) {
      root.appendChild(K.emptyState("message-square", "No gateway platforms configured.", "Platforms reported by the desktop runtime will appear here."));
      return root;
    }
    const rows = list.map(function (platform) { return buildRow(vk, platform); });
    root.appendChild(K.sectionBlock("Platforms (" + list.length + ")", rows));
    return root;
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
  }

  window.VK_MODULES.messaging = {
    icon: "message-square",
    title: "Messaging",
    sub: "Gateway platforms available to this Vikram instance.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
