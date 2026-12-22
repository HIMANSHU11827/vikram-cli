(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

  const STYLE_ID = "vk-inbox-style";
  const CSS = [
    ".vk-inbox-page { max-width: 740px; margin: 0 auto; width: 100%; display: flex; flex-direction: column; gap: 16px; }",
    ".vk-inbox-bar { display: flex; align-items: center; justify-content: center; gap: 12px; position: relative; padding: 6px 0 10px; border-bottom: 1px solid var(--border-side, #242636); }",
    ".vk-inbox-heading { display: inline-flex; align-items: center; gap: 8px; }",
    ".vk-inbox-heading-title { font-size: 15px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-inbox-heading-count { font-size: 11px; font-weight: 600; padding: 1px 8px; border-radius: 999px; border: 1px solid var(--surface-border, #34384e); background: rgba(122, 162, 247, 0.1); color: var(--accent, #7aa2f7); }",
    ".vk-inbox-tools { position: absolute; right: 0; top: 50%; transform: translateY(-50%); display: flex; align-items: center; gap: 8px; }",
    ".vk-iconbtn { width: 28px; height: 28px; border-radius: 8px; border: 1px solid var(--surface-border, #34384e); background: #171926; color: var(--text-row, #858ba9); display: inline-flex; align-items: center; justify-content: center; cursor: pointer; }",
    ".vk-iconbtn:hover { color: var(--text-primary, #a1a8cb); border-color: var(--accent, #7aa2f7); }",
    ".vk-inbox-empty { display: flex; flex-direction: column; align-items: center; justify-content: center; text-align: center; min-height: 360px; padding: 32px 20px; gap: 10px; border: 1px solid var(--border-side, #242636); border-radius: 12px; background: rgba(20, 22, 32, 0.55); }",
    ".vk-inbox-empty-icon { color: var(--muted, #686e87); opacity: 0.75; margin-bottom: 4px; }",
    ".vk-inbox-empty-title { font-size: 15px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-inbox-empty-desc { font-size: 12px; color: var(--muted, #686e87); max-width: 360px; line-height: 1.5; }",
    ".vk-inbox-empty-actions { margin-top: 6px; }",
    ".vk-inbox-list { display: flex; flex-direction: column; gap: 10px; }",
    ".vk-inbox-row { display: flex; align-items: flex-start; gap: 12px; padding: 13px 15px; border-radius: 11px; border: 1px solid var(--border-side, #242636); background: rgba(22, 24, 34, 0.85); }",
    ".vk-inbox-row:hover { border-color: var(--surface-border, #34384e); background: rgba(26, 28, 40, 0.95); }",
    ".vk-inbox-dot { width: 8px; height: 8px; border-radius: 50%; margin-top: 5px; flex: 0 0 auto; }",
    ".vk-inbox-dot.is-on { background: #6fd395; box-shadow: 0 0 0 2px rgba(111, 211, 149, 0.16); }",
    ".vk-inbox-dot.is-err { background: #f07b7b; box-shadow: 0 0 0 2px rgba(240, 123, 123, 0.16); }",
    ".vk-inbox-dot.is-warn { background: #f3c677; box-shadow: 0 0 0 2px rgba(243, 198, 119, 0.16); }",
    ".vk-inbox-main { display: flex; flex-direction: column; gap: 6px; min-width: 0; flex: 1 1 auto; }",
    ".vk-inbox-topline { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }",
    ".vk-inbox-title { font-size: 13px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-inbox-stamp { margin-left: auto; font-size: 11px; color: var(--muted, #686e87); }",
    ".vk-inbox-summary { font-size: 12px; color: var(--text-row, #858ba9); line-height: 1.5; white-space: pre-wrap; word-break: break-word; }",
    ".vk-badge { display: inline-flex; align-items: center; padding: 2px 8px; border-radius: 999px; font-size: 10px; border: 1px solid var(--surface-border, #34384e); color: var(--muted, #686e87); }",
    ".vk-badge.is-on { color: #b9e7c4; border-color: #2e5a3a; background: #132219; }",
    ".vk-badge.is-err { color: #f0b4b4; border-color: #5a2f36; background: #2a171a; }",
    ".vk-badge.is-warn { color: #f3d299; border-color: #5e4a24; background: #282012; }"
  ].join("\n");

  function ensureStyle() {
    if (document.getElementById(STYLE_ID)) return;
    const style = document.createElement("style");
    style.id = STYLE_ID;
    style.textContent = CSS;
    document.head.appendChild(style);
  }

  const S = {
    data: null,
    loading: false,
    error: "",
    clearing: false
  };

  function isActive(vk) {
    return vk.state.view === "inbox";
  }

  function iconButton(title, iconName, onClick) {
    const btn = K.makeNode("button", "vk-iconbtn");
    btn.type = "button";
    btn.title = title;
    btn.setAttribute("aria-label", title);
    btn.appendChild(K.icon(iconName, 15));
    btn.addEventListener("click", onClick);
    return btn;
  }

  function statusKind(status) {
    const value = String(status || "").toLowerCase();
    if (value === "ok" || value === "success" || value === "delivered") return "on";
    if (value === "failed" || value === "error" || value === "fail") return "err";
    return "warn";
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (S.data && !force) {
      if (isActive(vk)) vk.refreshView();
      return;
    }
    S.loading = true;
    S.error = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const list = await vk.invoke("inbox_list");
      S.data = Array.isArray(list) ? list : [];
    } catch (e) {
      S.error = vk.errorText(e);
      if (!S.data) vk.showError("Inbox unavailable", e);
    }
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  async function clearInbox(vk) {
    if (S.clearing) return;
    const ok = await K.confirmDialog({
      title: "Clear inbox?",
      text: "Remove every stored scheduled-job result from the inbox? This cannot be undone.",
      danger: true,
      confirmLabel: "Clear inbox"
    });
    if (!ok) return;
    S.clearing = true;
    if (isActive(vk)) vk.refreshView();
    try {
      const removed = await vk.invoke("inbox_clear");
      S.clearing = false;
      K.toast(removed ? "Inbox cleared" : "Inbox was already empty", { kind: "ok" });
      await load(vk, true);
    } catch (e) {
      S.clearing = false;
      vk.showError("Clear failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  function buildRow(vk, notice) {
    const row = K.makeNode("div", "vk-inbox-row");
    const dot = K.makeNode("span", "vk-inbox-dot is-" + statusKind(notice && notice.status));
    row.appendChild(dot);
    const main = K.makeNode("div", "vk-inbox-main");
    const top = K.makeNode("div", "vk-inbox-topline");
    const title = notice && notice.name ? String(notice.name) : "Scheduled job result";
    top.appendChild(K.makeNode("span", "vk-inbox-title", title));
    if (notice && notice.status) {
      top.appendChild(K.makeNode("span", "vk-badge is-" + statusKind(notice.status), String(notice.status)));
    }
    if (notice && notice.stamp) {
      top.appendChild(K.makeNode("span", "vk-inbox-stamp", String(notice.stamp)));
    }
    main.appendChild(top);
    const summary = notice && notice.summary ? String(notice.summary) : "";
    const body = K.makeNode("div", "vk-inbox-summary", summary || "No summary was recorded for this result.");
    main.appendChild(body);
    row.appendChild(main);
    return row;
  }

  function build(vk) {
    ensureStyle();
    const root = K.makeNode("div", "view-body vk-page vk-inbox-page");
    if (S.loading && !S.data) {
      root.appendChild(K.loadingState("Loading inbox…"));
      return root;
    }
    if (S.error && !S.data) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk, true); } }));
      return root;
    }
    const items = S.data || [];

    const top = K.makeNode("div", "vk-inbox-bar");
    const heading = K.makeNode("div", "vk-inbox-heading");
    heading.appendChild(K.makeNode("span", "vk-inbox-heading-title", "Inbox"));
    heading.appendChild(K.makeNode("span", "vk-inbox-heading-count", String(items.length)));
    top.appendChild(heading);
    const tools = K.makeNode("div", "vk-inbox-tools");
    if (items.length) {
      tools.appendChild(K.button(S.clearing ? "Clearing…" : "Clear inbox", {
        small: true,
        danger: true,
        icon: "trash",
        disabled: S.clearing,
        onClick: function () { clearInbox(vk); }
      }));
    }
    tools.appendChild(iconButton("Refresh", "refresh-cw", function () { load(vk, true); }));
    top.appendChild(tools);
    root.appendChild(top);

    if (S.error) root.appendChild(K.banner("warn", "Could not refresh the inbox", S.error));

    if (!items.length) {
      const empty = K.makeNode("div", "vk-inbox-empty");
      const ic = K.icon("inbox", 26);
      ic.classList.add("vk-inbox-empty-icon");
      empty.appendChild(ic);
      empty.appendChild(K.makeNode("div", "vk-inbox-empty-title", "No results yet"));
      empty.appendChild(K.makeNode("div", "vk-inbox-empty-desc", "This Inbox shows results that scheduled jobs send here."));
      const actionsRow = K.makeNode("div", "vk-inbox-empty-actions");
      actionsRow.appendChild(K.button("Scheduled jobs", { small: true, onClick: function () { vk.setView("cron"); } }));
      empty.appendChild(actionsRow);
      root.appendChild(empty);
      return root;
    }

    const list = K.makeNode("div", "vk-inbox-list");
    items.forEach(function (notice) { list.appendChild(buildRow(vk, notice || {})); });
    root.appendChild(list);
    return root;
  }

  function actions(vk) {
    const buttons = [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
    if (S.data && S.data.length) {
      buttons.push(K.button("Clear inbox", { small: true, danger: true, icon: "trash", disabled: S.clearing, onClick: function () { clearInbox(vk); } }));
    }
    return buttons;
  }

  window.VK_MODULES.inbox = {
    icon: "inbox",
    title: "Inbox",
    sub: "Results that scheduled jobs send to this profile.",
    actions: actions,
    build: build,
    refresh: function (vk) { load(vk, true); },
    enter: function (vk) { load(vk, false); }
  };
})();
