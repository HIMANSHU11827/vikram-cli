(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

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
      empty.appendChild(K.makeNode("div", "vk-inbox-empty-title", "No results yet"));
      empty.appendChild(K.makeNode("div", "vk-inbox-empty-desc", "This Inbox shows results that this profile's scheduled jobs send here. Check a job's delivery settings and recent runs in Scheduled jobs."));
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
