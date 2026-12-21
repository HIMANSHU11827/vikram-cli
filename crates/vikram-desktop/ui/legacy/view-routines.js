(function () {
  "use strict";
  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { cron: null, triggers: null, loading: false, error: "" };

  async function load(vk, force) {
    if (S.loading) return;
    if (S.cron && S.triggers && !force) { vk.refreshView(); return; }
    S.loading = true; S.error = ""; vk.refreshView();
    try {
      const [cron, triggers] = await Promise.all([
        vk.invoke("cron_list").catch(function (e) { S.error = vk.errorText(e); return []; }),
        vk.invoke("triggers_list").catch(function () { return []; })
      ]);
      S.cron = Array.isArray(cron) ? cron : [];
      S.triggers = Array.isArray(triggers) ? triggers : [];
    } catch (e) { S.error = vk.errorText(e); }
    S.loading = false;
    if (vk.state.view === "routines") vk.refreshView();
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("Open cron", { small: true, primary: true, icon: "watch-smart", onClick: function () { vk.setView("cron"); } })
    ];
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.cron) { root.appendChild(K.loadingState("Loading routines…")); return root; }
    if (S.error) root.appendChild(K.banner("warn", "Routines load issue", S.error));
    const jobs = S.cron || [];
    const triggers = S.triggers || [];

    root.appendChild(K.sectionBlock("Scheduled routines (" + jobs.length + ")", jobs.length
      ? jobs.map(function (j) {
          return K.listRow({
            icon: "workflow",
            label: j.name || j.id || "routine",
            desc: (j.schedule || "") + (j.prompt ? " · " + K.shortText(j.prompt, 100) : ""),
            pill: j.enabled ? "Enabled" : "Paused",
            pillOn: !!j.enabled,
            onClick: function () { vk.setView("cron"); }
          });
        })
      : [K.emptyState("workflow", "No scheduled routines", "Create scheduled jobs in Scheduled jobs.")]));

    root.appendChild(K.sectionBlock("Event triggers (" + triggers.length + ")", triggers.length
      ? triggers.map(function (t) {
          return K.listRow({
            icon: "zap",
            label: String(t),
            desc: "Runtime webhook / signal trigger",
            onClick: function () { vk.setView("webhooks"); }
          });
        })
      : [K.emptyState("zap", "No triggers registered", "Webhook and daemon triggers appear here.")]));

    return root;
  }

  window.VK_MODULES.routines = {
    icon: "workflow",
    title: "Routines",
    sub: "Recurring automations, cron schedules, and event-driven triggers.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
