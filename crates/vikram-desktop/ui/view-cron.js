(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = {
    data: null,
    loading: false,
    error: "",
    actionError: "",
    busyId: "",
    creating: false,
    form: { name: "", schedule: "", prompt: "" }
  };

  function isActive(vk) {
    return vk.state.view === "cron";
  }

  function fmtTime(ms) {
    if (ms === null || ms === undefined || ms === "") return "—";
    const value = Number(ms);
    if (!Number.isFinite(value) || value <= 0) return "—";
    try {
      return new Date(value).toLocaleString();
    } catch (e) {
      return String(ms);
    }
  }

  async function load(vk, force) {
    if (S.loading) return;
    S.loading = true;
    if (force) S.error = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const list = await vk.invoke("list_cron_jobs");
      S.data = Array.isArray(list) ? list : [];
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      vk.showError("Scheduled jobs unavailable", e);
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

  async function toggleJob(vk, job) {
    if (S.busyId || !job.id) return;
    S.busyId = job.id;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_set_enabled", { id: job.id, enabled: !job.enabled });
      S.busyId = "";
      await load(vk, true);
    } catch (e) {
      S.busyId = "";
      S.actionError = vk.errorText(e);
      vk.showError("Job update failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function deleteJob(vk, job) {
    if (S.busyId || !job.id) return;
    const label = job.name || job.id;
    let ok = true;
    if (K.confirmDialog) {
      ok = await K.confirmDialog({
        title: "Delete scheduled job?",
        text: "Delete \"" + label + "\"? This cannot be undone.",
        danger: true,
        confirmLabel: "Delete"
      });
    }
    if (!ok) return;
    S.busyId = job.id;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_delete", { id: job.id });
      S.busyId = "";
      await load(vk, true);
      K.toast("Deleted " + label, { kind: "ok" });
    } catch (e) {
      S.busyId = "";
      S.actionError = vk.errorText(e);
      vk.showError("Delete failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function createJob(vk) {
    if (S.creating) return;
    const name = String(S.form.name || "").trim();
    const schedule = String(S.form.schedule || "").trim();
    const prompt = String(S.form.prompt || "").trim();
    if (!name || !schedule || !prompt) {
      S.actionError = "Name, schedule, and prompt are required.";
      vk.showError("Create job failed", S.actionError);
      if (isActive(vk)) vk.refreshView();
      return;
    }
    S.creating = true;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_create", { name: name, schedule: schedule, prompt: prompt });
      S.form = { name: "", schedule: "", prompt: "" };
      S.creating = false;
      await load(vk, true);
      K.toast("Job created", { kind: "ok" });
    } catch (e) {
      S.creating = false;
      S.actionError = vk.errorText(e);
      vk.showError("Create job failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  function formField(labelText, opts) {
    const wrap = K.makeNode("label", "ui-field");
    wrap.appendChild(K.makeNode("span", "ui-field-label", labelText));
    let input;
    if (opts && opts.multiline) {
      input = document.createElement("textarea");
      input.className = "ui-input ui-textarea";
      input.rows = opts.rows || 3;
    } else {
      input = document.createElement("input");
      input.className = "ui-input";
      input.type = "text";
    }
    if (opts && opts.placeholder) input.placeholder = opts.placeholder;
    if (opts && opts.value) input.value = opts.value;
    if (opts && opts.onInput) input.addEventListener("input", function () { opts.onInput(input.value); });
    wrap.appendChild(input);
    return wrap;
  }

  function buildForm(vk) {
    const wrap = K.makeNode("div", "ui-form-card");
    wrap.appendChild(K.makeNode("h2", "view-section-title", "New job"));
    const form = K.makeNode("div", "ui-form");
    form.appendChild(formField("Name", {
      placeholder: "morning-report",
      value: S.form.name,
      onInput: function (value) { S.form.name = value; }
    }));
    form.appendChild(formField("Schedule", {
      placeholder: "every 1h or cron expression",
      value: S.form.schedule,
      onInput: function (value) { S.form.schedule = value; }
    }));
    form.appendChild(formField("Prompt", {
      placeholder: "What should Vikram do when this job runs?",
      value: S.form.prompt,
      multiline: true,
      rows: 3,
      onInput: function (value) { S.form.prompt = value; }
    }));
    const bar = K.makeNode("div", "ui-form-actions");
    bar.appendChild(actionButton(S.creating ? "Creating…" : "Create job", {
      primary: true,
      disabled: S.creating,
      onClick: function () { createJob(vk); }
    }));
    form.appendChild(bar);
    wrap.appendChild(form);
    return wrap;
  }

  function buildRow(vk, job) {
    const row = K.makeNode("div", "list-row");
    const ic = K.icon("watch-smart", 15);
    ic.classList.add("row-icon");
    row.appendChild(ic);
    const main = K.makeNode("div", "row-main");
    main.appendChild(K.makeNode("span", "row-label", String(job.name || job.id || "Job")));
    const desc = K.makeNode("span", "row-desc", String(job.schedule || ""));
    if (job.promptPreview) desc.title = String(job.promptPreview);
    main.appendChild(desc);
    main.appendChild(K.makeNode("span", "row-sub", "Last run: " + fmtTime(job.lastRunMs) + " · Next run: " + fmtTime(job.nextRunMs)));
    row.appendChild(main);
    row.appendChild(K.makeNode("span", "pill" + (job.enabled ? " is-on" : ""), job.enabled ? "Enabled" : "Disabled"));
    const actionsWrap = K.makeNode("div", "row-actions");
    actionsWrap.appendChild(actionButton(job.enabled ? "Disable" : "Enable", {
      disabled: S.busyId === job.id,
      onClick: function () { toggleJob(vk, job); }
    }));
    actionsWrap.appendChild(actionButton("Delete", {
      danger: true,
      disabled: S.busyId === job.id,
      onClick: function () { deleteJob(vk, job); }
    }));
    row.appendChild(actionsWrap);
    return row;
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
    if (S.loading && !S.data) {
      root.appendChild(K.loadingState("Loading scheduled jobs…"));
      return root;
    }
    if (S.error && !S.data) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk, true); } }));
      return root;
    }
    if (S.error) root.appendChild(K.banner("warn", "Could not refresh scheduled jobs", S.error));
    if (S.actionError) root.appendChild(K.banner("warn", "Action failed", S.actionError));
    root.appendChild(buildForm(vk));
    const list = S.data || [];
    if (!list.length) {
      root.appendChild(K.makeNode("h2", "view-section-title", "Jobs"));
      root.appendChild(K.emptyState("watch-smart", "No scheduled jobs.", "Create a job above or with the Vikram CLI."));
      return root;
    }
    const rows = list.map(function (job) { return buildRow(vk, job); });
    root.appendChild(K.sectionBlock("Jobs (" + list.length + ")", rows));
    return root;
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
  }

  window.VK_MODULES.cron = {
    icon: "watch-smart",
    title: "Scheduled jobs",
    sub: "Jobs the Vikram daemon runs on a schedule.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
