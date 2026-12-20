(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

  const STYLE_ID = "vk-cron-style";
  const CSS = [
    ".vk-cron-root { max-width: none; height: 100%; }",
    ".vk-cron-panel { display: flex; flex-direction: column; border: 1px solid var(--surface-border, #34384e); background: var(--bg-main, #171720); border-radius: 12px; overflow: hidden; min-height: 540px; }",
    ".vk-cron-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding: 12px 16px; border-bottom: 1px solid var(--border-side, #242636); background: rgba(29, 30, 42, 0.55); }",
    ".vk-cron-head-titles { display: flex; align-items: baseline; gap: 10px; min-width: 0; }",
    ".vk-cron-title { font-size: 13px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-count { font-size: 11px; color: var(--muted, #686e87); }",
    ".vk-cron-head-actions { display: flex; align-items: center; gap: 8px; }",
    ".vk-cron-cols { display: grid; grid-template-columns: 260px 1fr; flex: 1 1 auto; min-height: 480px; }",
    ".vk-cron-side { display: flex; flex-direction: column; border-right: 1px solid var(--border-side, #242636); background: rgba(22, 23, 33, 0.7); padding: 10px; gap: 8px; overflow-y: auto; max-height: calc(100vh - 200px); }",
    ".vk-cron-side-top { display: flex; align-items: center; gap: 6px; }",
    ".vk-cron-search { flex: 1 1 auto; min-width: 0; display: flex; align-items: center; gap: 7px; padding: 6px 9px; border: 1px solid var(--surface-border, #34384e); border-radius: 8px; background: #12131c; color: var(--muted, #686e87); }",
    ".vk-cron-search:focus-within { border-color: var(--accent, #7aa2f7); color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-search-input { width: 100%; min-width: 0; background: transparent; border: none; outline: none; color: var(--text-primary, #a1a8cb); font-size: 11.5px; }",
    ".vk-cron-search-input::placeholder { color: var(--muted, #686e87); }",
    ".vk-cron-add { width: 28px; height: 28px; border-radius: 8px; border: 1px solid var(--surface-border, #34384e); background: #1b1d2b; color: var(--text-primary, #a1a8cb); display: inline-flex; align-items: center; justify-content: center; flex: 0 0 auto; cursor: pointer; }",
    ".vk-cron-add:hover { border-color: var(--accent, #7aa2f7); background: #23273a; }",
    ".vk-cron-joblist { display: flex; flex-direction: column; gap: 3px; }",
    ".vk-cron-job { display: flex; align-items: center; gap: 8px; width: 100%; text-align: left; padding: 7px 9px; border-radius: 8px; border: 1px solid transparent; cursor: pointer; }",
    ".vk-cron-job:hover { background: rgba(255, 255, 255, 0.04); }",
    ".vk-cron-job.is-selected { background: rgba(122, 162, 247, 0.12); border-color: rgba(122, 162, 247, 0.32); }",
    ".vk-cron-job-dot { width: 7px; height: 7px; border-radius: 50%; flex: 0 0 auto; }",
    ".vk-cron-job-dot.is-on { background: #6fd395; box-shadow: 0 0 0 2px rgba(111, 211, 149, 0.15); }",
    ".vk-cron-job-dot.is-off { background: var(--muted, #686e87); }",
    ".vk-cron-job-text { display: flex; flex-direction: column; min-width: 0; flex: 1 1 auto; gap: 1px; }",
    ".vk-cron-job-name { font-size: 12px; font-weight: 500; color: var(--text-primary, #a1a8cb); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
    ".vk-cron-job-sched { font-size: 10.5px; color: var(--muted, #686e87); font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
    ".vk-cron-side-empty { display: flex; align-items: center; justify-content: space-between; gap: 8px; padding: 8px 6px; border: 1px dashed var(--surface-border, #34384e); border-radius: 8px; }",
    ".vk-cron-side-empty-text { font-size: 11px; color: var(--muted, #686e87); padding: 4px 6px; }",
    ".vk-cron-bp-head { font-size: 10px; font-weight: 600; letter-spacing: 0.08em; color: var(--muted, #686e87); padding: 8px 6px 2px; border-top: 1px solid var(--border-side, #242636); margin-top: 4px; }",
    ".vk-cron-bplist { display: flex; flex-direction: column; gap: 2px; }",
    ".vk-cron-bp { display: flex; align-items: center; gap: 7px; width: 100%; text-align: left; padding: 6px 8px; border-radius: 7px; border: 1px solid transparent; color: var(--text-row, #858ba9); font-size: 11.5px; cursor: pointer; }",
    ".vk-cron-bp:hover { background: rgba(255, 255, 255, 0.04); color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-bp.is-active { background: rgba(122, 162, 247, 0.12); border-color: rgba(122, 162, 247, 0.3); color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-bp-icon { color: var(--accent, #7aa2f7); opacity: 0.85; flex: 0 0 auto; }",
    ".vk-cron-bp-title { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
    ".vk-cron-main { padding: 18px 20px; overflow-y: auto; max-height: calc(100vh - 200px); min-width: 0; }",
    ".vk-cron-empty { display: flex; flex-direction: column; align-items: center; justify-content: center; text-align: center; min-height: 360px; padding: 24px; gap: 10px; }",
    ".vk-empty-icon { color: var(--muted, #686e87); opacity: 0.75; margin-bottom: 4px; }",
    ".vk-empty-title { font-size: 14px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-empty-desc { font-size: 12px; color: var(--muted, #686e87); max-width: 380px; line-height: 1.5; }",
    ".vk-empty-actions { margin-top: 6px; }",
    ".vk-cron-detail { display: flex; flex-direction: column; gap: 14px; }",
    ".vk-cron-detail-head { display: flex; align-items: flex-start; justify-content: space-between; gap: 12px; flex-wrap: wrap; }",
    ".vk-cron-detail-titles { display: flex; flex-direction: column; gap: 3px; min-width: 0; }",
    ".vk-cron-detail-name { font-size: 16px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-detail-sched { font-size: 11.5px; color: var(--muted, #686e87); font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; }",
    ".vk-cron-actions { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }",
    ".vk-detail-badges { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }",
    ".vk-badge { display: inline-flex; align-items: center; padding: 2px 8px; border-radius: 999px; font-size: 10.5px; border: 1px solid var(--surface-border, #34384e); color: var(--muted, #686e87); background: rgba(255, 255, 255, 0.03); }",
    ".vk-badge.is-on { color: #b9e7c4; border-color: #2e5a3a; background: #132219; }",
    ".vk-badge.is-off { color: var(--muted, #686e87); border-color: var(--surface-border, #34384e); }",
    ".vk-badge.is-err { color: #f0b4b4; border-color: #5a2f36; background: #2a171a; }",
    ".vk-badge.is-warn { color: #f3d299; border-color: #5e4a24; background: #282012; }",
    ".vk-section { border: 1px solid var(--border-side, #242636); background: rgba(18, 20, 30, 0.65); border-radius: 10px; padding: 12px 14px; display: flex; flex-direction: column; gap: 8px; }",
    ".vk-section-title { font-size: 10px; font-weight: 600; letter-spacing: 0.08em; color: var(--muted, #686e87); }",
    ".vk-section-note { font-size: 12px; color: var(--muted, #686e87); }",
    ".vk-meta-row { display: flex; align-items: baseline; justify-content: space-between; gap: 12px; padding: 4px 0; border-bottom: 1px solid rgba(255, 255, 255, 0.04); font-size: 12px; }",
    ".vk-meta-row:last-child { border-bottom: none; }",
    ".vk-meta-key { color: var(--muted, #686e87); flex: 0 0 auto; }",
    ".vk-meta-val { color: var(--text-primary, #a1a8cb); text-align: right; word-break: break-word; }",
    ".vk-cron-history { display: flex; flex-direction: column; gap: 8px; }",
    ".vk-cron-run { display: flex; align-items: flex-start; gap: 10px; padding: 8px 10px; border-radius: 8px; border: 1px solid var(--border-side, #242636); background: rgba(14, 16, 24, 0.65); }",
    ".vk-cron-run-main { display: flex; flex-direction: column; gap: 3px; min-width: 0; flex: 1 1 auto; }",
    ".vk-cron-run-time { font-size: 11px; color: var(--muted, #686e87); }",
    ".vk-cron-run-text { font-size: 12px; color: var(--text-row, #858ba9); white-space: pre-wrap; word-break: break-word; }",
    ".vk-cron-form { display: flex; flex-direction: column; gap: 12px; max-width: 640px; }",
    ".vk-cron-form-head { display: flex; flex-direction: column; gap: 4px; }",
    ".vk-cron-form-title { font-size: 15px; font-weight: 600; color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-form-desc { font-size: 12px; color: var(--muted, #686e87); line-height: 1.45; }",
    ".vk-cron-form-note { font-size: 11.5px; color: var(--accent, #7aa2f7); background: rgba(122, 162, 247, 0.08); border: 1px solid rgba(122, 162, 247, 0.25); border-radius: 8px; padding: 7px 10px; }",
    ".vk-cron-field { display: flex; flex-direction: column; gap: 5px; }",
    ".vk-cron-field-label { font-size: 11px; font-weight: 500; color: var(--text-primary, #a1a8cb); }",
    ".vk-cron-input { width: 100%; border: 1px solid var(--surface-border, #34384e); background: #10121b; color: var(--text-primary, #a1a8cb); border-radius: 8px; padding: 8px 10px; font: inherit; font-size: 12px; outline: none; }",
    ".vk-cron-input:focus { border-color: var(--accent, #7aa2f7); }",
    ".vk-cron-textarea { min-height: 150px; resize: vertical; line-height: 1.5; font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; }",
    ".vk-cron-field-hint { font-size: 11px; color: var(--muted, #686e87); }",
    ".vk-cron-form-error { font-size: 12px; color: #f0b4b4; background: #2a171a; border: 1px solid #5a2f36; border-radius: 8px; padding: 8px 10px; }",
    ".vk-cron-form-actions { display: flex; align-items: center; justify-content: flex-end; gap: 8px; padding-top: 4px; }",
    ".vk-iconbtn { width: 28px; height: 28px; border-radius: 8px; border: 1px solid var(--surface-border, #34384e); background: #171926; color: var(--text-row, #858ba9); display: inline-flex; align-items: center; justify-content: center; cursor: pointer; }",
    ".vk-iconbtn:hover { color: var(--text-primary, #a1a8cb); border-color: var(--accent, #7aa2f7); }",
    "@media (max-width: 780px) { .vk-cron-cols { grid-template-columns: 1fr; } .vk-cron-side { border-right: none; border-bottom: 1px solid var(--border-side, #242636); max-height: 240px; } }"
  ].join("\n");

  function ensureStyle() {
    if (document.getElementById(STYLE_ID)) return;
    const style = document.createElement("style");
    style.id = STYLE_ID;
    style.textContent = CSS;
    document.head.appendChild(style);
  }

  const BLUEPRINTS = [
    {
      key: "morning-brief",
      title: "Morning briefing",
      description: "A short daily briefing: today's calendar, weather, and anything urgent waiting on you.",
      schedule: "0 8 * * *",
      prompt: "Produce a concise morning briefing for the user: today's calendar events, the local weather, and any urgent items. Read calendar and mail from whatever the user has connected (connected apps such as Gmail, Google Calendar or Outlook, or a set-up mail/calendar skill). Use today's exact local day window; flag overlapping or back-to-back meetings; note prep for meetings that a recent email relates to; list mail that needs a reply or has a deadline today. Suggest actions in the brief, but do not send mail, edit events, or create tasks. Keep it short and scannable. If no calendar or mail source is connected, give a brief good-morning with the date and weather and offer to connect calendar/email."
    },
    {
      key: "important-mail",
      title: "Important-mail monitor",
      description: "Check your inbox periodically and ping you only about mail that actually needs attention.",
      schedule: "*/30 * * * *",
      prompt: "Check the user's inbox for new messages since the last run. Surface ONLY mail matching: needs a reply today, is from my manager or family, or mentions a deadline. Score candidates with the urgency classifier and deliver only what clears the bar; if nothing does, respond with [SILENT]. Requires a connected mail source; if none is configured, explain how to connect one and stop."
    },
    {
      key: "weekly-review",
      title: "Weekly review",
      description: "A weekly recap: what got done, what's still open, and what's coming up.",
      schedule: "0 18 * * 0",
      prompt: "Run the weekly-review-planning skill's procedure for the user: review the completed week and coming 1-2 weeks across connected calendar, tasks, notes, and email; surface commitments, stalled projects, and waiting items; build a capacity-aware plan for next week. Recommendations and drafts only — no mutations without approval. Keep the output in the skill's seven-section shape."
    },
    {
      key: "workday-start",
      title: "Workday start reminder",
      description: "A weekday nudge with your agenda and top priorities.",
      schedule: "0 9 * * 1-5",
      prompt: "Give the user a brief weekday start-of-day nudge: today's calendar and the 1-3 highest-priority things to focus on, inferred from recent context and any task tools. Encouraging, short, one message."
    },
    {
      key: "custom-reminder",
      title: "Custom reminder",
      description: "A recurring reminder in your own words, on your schedule.",
      schedule: "0 14 * * *",
      prompt: "Remind the user: take a break and stretch"
    },
    {
      key: "evening-winddown",
      title: "Evening wind-down",
      description: "An end-of-day check-in: tomorrow's calendar at a glance and anything you should prep tonight.",
      schedule: "0 21 * * *",
      prompt: "Give the user a short evening wind-down: tomorrow's calendar, any early commitments to prep for, and one gentle nudge to wrap up loose ends from today. Keep it calm and brief — one message. If no calendar is connected, just offer a friendly sign-off and the weather for tomorrow."
    },
    {
      key: "news-digest",
      title: "Topic news digest",
      description: "A recurring digest on a topic you care about — deduped against what was already sent.",
      schedule: "0 18 * * 1-5",
      prompt: "Search the web for new and noteworthy items about: AI and technology. Dedupe against what you sent in previous runs — only include genuinely new developments. Deliver a tight digest of at most 5 bullets, each one line with a link. If nothing new since last run, respond with [SILENT]."
    },
    {
      key: "bill-renewal-watch",
      title: "Bills & renewals reminder",
      description: "A heads-up before a recurring payment, subscription renewal, or due date.",
      schedule: "0 10 * * *",
      prompt: "Remind the user about an upcoming payment or renewal: my streaming subscription renews soon. Phrase it as an actionable heads-up (e.g. 'review or cancel before it renews'), not just a notification. One short message."
    },
    {
      key: "price-watch",
      title: "Price & availability watch",
      description: "Watch an exact product, flight, hotel, or listing and alert when your condition is met.",
      schedule: "0 */6 * * *",
      prompt: "Load the product-price-monitor skill and run the tick for this watch: a product URL or exact flight/hotel/listing description. Alert condition: the all-in price drops below my target. Compare the normalized all-in price/availability against stored state, suppress duplicate alerts, and never overwrite last-known-good state with a failed fetch. If no condition is met, respond with [SILENT]. On the first run, execute the skill's setup phase first: pin the exact item, verify one live fetch, and write the watch contract state file."
    },
    {
      key: "competitor-watch",
      title: "Competitor news watch",
      description: "Track named companies for material news — launches, pricing, funding, filings.",
      schedule: "0 9 * * 1",
      prompt: "Load the competitor-news-monitor skill and run the tick for this watch: companies two or three competitors, by canonical name; event categories product launches, pricing changes, funding, partnerships, executive moves, incidents. Collect incrementally from the last cutoff, deduplicate by underlying event, score materiality against the watch contract, and deliver a cited digest of material events only. If there are no material events, respond with [SILENT]. On the first run, execute the skill's setup phase first: freeze the watchlist, build source coverage, and write the watch contract state file."
    },
    {
      key: "habit-checkin",
      title: "Habit check-in",
      description: "A recurring nudge to keep a habit on track and reflect on whether you did it.",
      schedule: "0 20 * * *",
      prompt: "Nudge the user about their habit: 20 minutes of reading. Ask whether they did it today, keep it warm and non-judgmental, and offer a one-line word of encouragement. One short message."
    },
    {
      key: "hydration-move",
      title: "Hydration & movement nudge",
      description: "A periodic nudge during the day to drink water, stand up, and stretch.",
      schedule: "0 9-17/1 * * 1-5",
      prompt: "Send the user a brief, friendly nudge to drink some water, stand up, and stretch for a moment. Vary the wording each time so it doesn't feel robotic. One short line."
    },
    {
      key: "meal-plan",
      title: "Weekly meal plan",
      description: "A weekly meal plan plus a consolidated grocery list.",
      schedule: "0 17 * * 0",
      prompt: "Build the user a meal plan for the coming week: dinner only per day, suited to a no restrictions diet and roughly quick cooking effort. Include a consolidated grocery list grouped by aisle. Keep blueprints simple and skimmable."
    },
    {
      key: "learn-daily",
      title: "Daily learning drip",
      description: "One bite-sized lesson a day on a topic you want to learn.",
      schedule: "30 8 * * 1-5",
      prompt: "Teach the user one bite-sized lesson about: Spanish vocabulary. Build on earlier lessons so it progresses rather than repeating. Keep it to a couple of short paragraphs with one concrete example, and end with a single question to check understanding."
    },
    {
      key: "gratitude-journal",
      title: "Gratitude & reflection prompt",
      description: "A gentle evening prompt to reflect on the day and note what went well.",
      schedule: "30 21 * * *",
      prompt: "Send the user a short, warm reflection prompt for the end of the day — invite them to note one thing that went well, one thing they are grateful for, and one small win. If they reply, acknowledge it kindly. One message."
    },
    {
      key: "on-this-day",
      title: "On-this-day discovery",
      description: "A daily dose of curiosity: a notable historical event, fact, or word for the day.",
      schedule: "30 7 * * *",
      prompt: "Give the user one interesting 'on this day in history' item for today — keep it short, surprising, and genuinely interesting. One or two sentences, no filler."
    }
  ];

  const S = {
    data: null,
    loading: false,
    error: "",
    actionError: "",
    query: "",
    selectedId: "",
    mode: "detail",
    blueprintKey: "",
    form: { name: "", schedule: "", prompt: "" },
    creating: false,
    saving: false,
    busyId: "",
    detail: null,
    detailLoading: false,
    detailToken: 0,
    history: null,
    historyLoading: false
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

  function findJob(id) {
    const list = S.data || [];
    for (let i = 0; i < list.length; i += 1) {
      if (list[i].id === id) return list[i];
    }
    return null;
  }

  function currentDetail(job) {
    if (!S.detail || !job) return null;
    if (S.detail.id && job.id && S.detail.id !== job.id) return null;
    return S.detail;
  }

  async function loadDetail(vk, id) {
    const token = ++S.detailToken;
    S.detailLoading = true;
    S.historyLoading = true;
    const tasks = [
      vk.invoke("cron_get", { needle: id }).then(function (value) {
        return { ok: true, value: value };
      }, function (e) {
        return { ok: false, error: vk.errorText(e) };
      }),
      vk.invoke("cron_history", { needle: id, limit: 20 }).then(function (value) {
        return Array.isArray(value) ? value : [];
      }, function () {
        return [];
      })
    ];
    const results = await Promise.all(tasks);
    if (token !== S.detailToken) return;
    if (results[0].ok) {
      S.detail = results[0].value || null;
      if (S.detail) {
        S.actionError = "";
      }
    } else {
      S.detail = null;
      S.actionError = results[0].error;
    }
    S.history = results[1] || [];
    S.detailLoading = false;
    S.historyLoading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function ensureSelection(vk) {
    const list = S.data || [];
    let found = false;
    list.forEach(function (job) { if (job.id === S.selectedId) found = true; });
    if (!found) {
      S.selectedId = list.length ? list[0].id : "";
      S.detail = null;
      S.history = null;
      S.detailToken += 1;
      if (S.selectedId) loadDetail(vk, S.selectedId);
    }
  }

  async function load(vk, force) {
    if (S.loading) return;
    if (S.data && !force) {
      if (isActive(vk)) vk.refreshView();
      return;
    }
    S.loading = true;
    if (force) S.error = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const list = await vk.invoke("list_cron_jobs");
      S.data = Array.isArray(list) ? list : [];
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      if (!S.data) vk.showError("Scheduled jobs unavailable", e);
    }
    S.loading = false;
    ensureSelection(vk);
    if (isActive(vk)) vk.refreshView();
  }

  function selectJob(vk, id) {
    if (S.selectedId === id && S.mode === "detail") return;
    S.selectedId = id;
    S.mode = "detail";
    S.actionError = "";
    S.detail = null;
    S.history = null;
    loadDetail(vk, id);
    if (isActive(vk)) vk.refreshView();
  }

  function openCreate(vk, blueprint) {
    S.mode = "create";
    S.blueprintKey = blueprint ? blueprint.key : "";
    S.form = blueprint
      ? { name: blueprint.title, schedule: blueprint.schedule, prompt: blueprint.prompt }
      : { name: "", schedule: "", prompt: "" };
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
  }

  function openEdit(vk) {
    const job = findJob(S.selectedId);
    if (!job) return;
    const detail = currentDetail(job);
    S.mode = "edit";
    S.blueprintKey = "";
    S.form = {
      name: detail && detail.name ? detail.name : String(job.name || ""),
      schedule: detail && detail.schedule ? detail.schedule : String(job.schedule || ""),
      prompt: detail && detail.prompt ? detail.prompt : String(job.promptPreview || "")
    };
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
  }

  function closeForm(vk) {
    S.mode = "detail";
    S.blueprintKey = "";
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
  }

  async function toggleJob(vk, job) {
    if (S.busyId || !job || !job.id) return;
    S.busyId = job.id;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_set_enabled", { id: job.id, enabled: !job.enabled });
      S.busyId = "";
      K.toast(job.enabled ? "Cron paused" : "Cron resumed", { kind: "ok" });
      await load(vk, true);
      loadDetail(vk, job.id);
    } catch (e) {
      S.busyId = "";
      S.actionError = vk.errorText(e);
      vk.showError("Job update failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function runNow(vk, job) {
    if (S.busyId || !job || !job.id) return;
    S.busyId = job.id;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_run_now", { needle: job.id });
      S.busyId = "";
      K.toast("Cron triggered", { kind: "ok" });
      await load(vk, true);
      loadDetail(vk, job.id);
    } catch (e) {
      S.busyId = "";
      S.actionError = vk.errorText(e);
      vk.showError("Trigger failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function deleteJob(vk, job) {
    if (S.busyId || !job || !job.id) return;
    const label = job.name || job.id;
    const ok = await K.confirmDialog({
      title: "Delete cron job?",
      text: "This will remove " + label + " permanently. It will stop firing immediately.",
      danger: true,
      confirmLabel: "Delete"
    });
    if (!ok) return;
    S.busyId = job.id;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_delete", { id: job.id });
      S.busyId = "";
      S.selectedId = "";
      S.detail = null;
      S.history = null;
      S.mode = "detail";
      K.toast("Cron deleted", { kind: "ok" });
      await load(vk, true);
    } catch (e) {
      S.busyId = "";
      S.actionError = vk.errorText(e);
      vk.showError("Delete failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  function validateForm() {
    const name = String(S.form.name || "").trim();
    const schedule = String(S.form.schedule || "").trim();
    const prompt = String(S.form.prompt || "").trim();
    if (!name) return "Name is required.";
    if (!schedule) return "Schedule is required.";
    if (!prompt) return "Prompt is required.";
    return "";
  }

  async function createJob(vk) {
    if (S.creating) return;
    const problem = validateForm();
    if (problem) {
      S.actionError = problem;
      vk.showError("Create job failed", problem);
      if (isActive(vk)) vk.refreshView();
      return;
    }
    const name = String(S.form.name || "").trim();
    const schedule = String(S.form.schedule || "").trim();
    const prompt = String(S.form.prompt || "").trim();
    S.creating = true;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const created = await vk.invoke("cron_create", { name: name, schedule: schedule, prompt: prompt });
      S.creating = false;
      S.mode = "detail";
      S.blueprintKey = "";
      S.form = { name: "", schedule: "", prompt: "" };
      K.toast("Cron created", { kind: "ok" });
      await load(vk, true);
      const createdId = created && (created.id || created.jobId || created.job_id) ? String(created.id || created.jobId || created.job_id) : "";
      let target = null;
      if (createdId) {
        (S.data || []).forEach(function (job) {
          if (!target && String(job.id) === createdId) target = job;
        });
      }
      if (!target) {
        (S.data || []).forEach(function (job) {
          if (!target && job.name === name) target = job;
        });
      }
      if (target) {
        S.selectedId = target.id;
        loadDetail(vk, target.id);
        if (isActive(vk)) vk.refreshView();
      }
    } catch (e) {
      S.creating = false;
      S.actionError = vk.errorText(e);
      vk.showError("Create job failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function saveEdit(vk) {
    if (S.saving) return;
    const job = findJob(S.selectedId);
    if (!job) return;
    const problem = validateForm();
    if (problem) {
      S.actionError = problem;
      vk.showError("Save failed", problem);
      if (isActive(vk)) vk.refreshView();
      return;
    }
    const patch = {
      name: String(S.form.name || "").trim(),
      schedule: String(S.form.schedule || "").trim(),
      prompt: String(S.form.prompt || "").trim()
    };
    S.saving = true;
    S.actionError = "";
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("cron_update", { needle: job.id, patch: patch });
      S.saving = false;
      S.mode = "detail";
      K.toast("Cron updated", { kind: "ok" });
      await load(vk, true);
      loadDetail(vk, job.id);
    } catch (e) {
      S.saving = false;
      S.actionError = vk.errorText(e);
      vk.showError("Save failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  function iconButton(title, iconName, onClick, disabled) {
    const btn = K.makeNode("button", "vk-iconbtn");
    btn.type = "button";
    btn.title = title;
    btn.setAttribute("aria-label", title);
    btn.disabled = !!disabled;
    btn.appendChild(K.icon(iconName, 14));
    btn.addEventListener("click", onClick);
    return btn;
  }

  function badge(text, kind) {
    return K.makeNode("span", "vk-badge" + (kind ? " is-" + kind : ""), text);
  }

  function metaRow(key, value, mono) {
    const row = K.makeNode("div", "vk-meta-row");
    row.appendChild(K.makeNode("span", "vk-meta-key", key));
    row.appendChild(K.makeNode("span", "vk-meta-val" + (mono ? " mono" : ""), value === null || value === undefined || value === "" ? "—" : String(value)));
    return row;
  }

  function section(title, content) {
    const box = K.makeNode("div", "vk-section");
    box.appendChild(K.makeNode("div", "vk-section-title", title));
    if (Array.isArray(content)) {
      content.forEach(function (node) { if (node) box.appendChild(node); });
    } else if (content) {
      box.appendChild(content);
    }
    return box;
  }

  function formField(labelText, opts) {
    const wrap = K.makeNode("label", "vk-cron-field");
    wrap.appendChild(K.makeNode("span", "vk-cron-field-label", labelText));
    let input;
    if (opts.multiline) {
      input = document.createElement("textarea");
      input.className = "vk-cron-input vk-cron-textarea";
      input.rows = opts.rows || 8;
    } else {
      input = document.createElement("input");
      input.className = "vk-cron-input";
      input.type = "text";
    }
    if (opts.placeholder) input.placeholder = opts.placeholder;
    input.value = opts.value || "";
    input.spellcheck = false;
    input.autocomplete = "off";
    input.addEventListener("input", function () { opts.onInput(input.value); });
    wrap.appendChild(input);
    if (opts.hint) wrap.appendChild(K.makeNode("span", "vk-cron-field-hint", opts.hint));
    return wrap;
  }

  function buildForm(vk) {
    const editing = S.mode === "edit";
    const wrap = K.makeNode("div", "vk-cron-form");
    const head = K.makeNode("div", "vk-cron-form-head");
    head.appendChild(K.makeNode("div", "vk-cron-form-title", editing ? "Edit cron job" : "New cron job"));
    head.appendChild(K.makeNode("div", "vk-cron-form-desc", editing
      ? "Update the schedule, prompt, or name. Changes apply on the next run."
      : "Schedule a prompt to run automatically. Use cron syntax or a natural phrase like \"every 15 minutes\"."));
    wrap.appendChild(head);
    if (!editing && S.blueprintKey) {
      let title = S.blueprintKey;
      BLUEPRINTS.forEach(function (bp) { if (bp.key === S.blueprintKey) title = bp.title; });
      wrap.appendChild(K.makeNode("div", "vk-cron-form-note", "Prefilled from the blueprint: " + title));
    }
    wrap.appendChild(formField("Name", {
      placeholder: "Morning briefing",
      value: S.form.name,
      onInput: function (value) { S.form.name = value; }
    }));
    wrap.appendChild(formField("Schedule", {
      placeholder: "0 9 * * * or every 1h",
      value: S.form.schedule,
      hint: "Cron expression, or phrases like \"every 1h\" or \"weekdays at 9am\".",
      onInput: function (value) { S.form.schedule = value; }
    }));
    wrap.appendChild(formField("Prompt", {
      placeholder: "Summarize my unread threads and send me the top 5...",
      value: S.form.prompt,
      multiline: true,
      rows: 9,
      onInput: function (value) { S.form.prompt = value; }
    }));
    if (S.actionError) wrap.appendChild(K.makeNode("div", "vk-cron-form-error", S.actionError));
    const bar = K.makeNode("div", "vk-cron-form-actions");
    bar.appendChild(K.button("Cancel", { small: true, onClick: function () { closeForm(vk); } }));
    if (editing) {
      bar.appendChild(K.button(S.saving ? "Saving…" : "Save changes", { small: true, primary: true, disabled: S.saving, onClick: function () { saveEdit(vk); } }));
    } else {
      bar.appendChild(K.button(S.creating ? "Creating…" : "Create job", { small: true, primary: true, disabled: S.creating, onClick: function () { createJob(vk); } }));
    }
    wrap.appendChild(bar);
    return wrap;
  }

  function buildHistory() {
    if (S.historyLoading) return K.makeNode("div", "vk-section-note", "Loading run history…");
    const runs = S.history || [];
    if (!runs.length) return K.makeNode("div", "vk-section-note", "No runs yet");
    const list = K.makeNode("div", "vk-cron-history");
    runs.forEach(function (run) {
      const row = K.makeNode("div", "vk-cron-run");
      const status = String(run.status || "run");
      let kind = "plain";
      if (status === "ok" || status === "success" || status === "done") kind = "on";
      else if (status === "failed" || status === "error") kind = "err";
      else kind = "warn";
      row.appendChild(badge(status, kind));
      const main = K.makeNode("div", "vk-cron-run-main");
      const when = fmtTime(run.startedMs);
      const bits = [when];
      if (run.durationMs) bits.push(K.fmtDuration(run.durationMs));
      if (run.attempt && Number(run.attempt) > 1) bits.push("attempt " + run.attempt);
      main.appendChild(K.makeNode("div", "vk-cron-run-time", bits.join(" · ")));
      const text = String(run.output || run.error || "").trim();
      main.appendChild(K.makeNode("div", "vk-cron-run-text", text ? K.shortText(text, 400) : "No output recorded"));
      row.appendChild(main);
      list.appendChild(row);
    });
    return list;
  }

  function buildDetail(vk, job) {
    const detail = currentDetail(job);
    const busy = S.busyId === job.id;
    const name = detail && detail.name ? detail.name : String(job.name || job.id || "Job");
    const schedule = detail && detail.schedule ? detail.schedule : String(job.schedule || "");
    const explained = detail && detail.scheduleExplained ? detail.scheduleExplained : "";
    const prompt = detail && detail.prompt ? detail.prompt : String(job.promptPreview || "");
    const lastStatus = detail && detail.lastStatus ? String(detail.lastStatus) : "";

    const wrap = K.makeNode("div", "vk-cron-detail");
    const head = K.makeNode("div", "vk-cron-detail-head");
    const titles = K.makeNode("div", "vk-cron-detail-titles");
    titles.appendChild(K.makeNode("div", "vk-cron-detail-name", name));
    titles.appendChild(K.makeNode("div", "vk-cron-detail-sched", explained ? schedule + " · " + explained : schedule));
    head.appendChild(titles);
    const actions = K.makeNode("div", "vk-cron-actions");
    actions.appendChild(K.button(busy ? "Working…" : "Run now", { small: true, icon: "play", disabled: busy, onClick: function () { runNow(vk, job); } }));
    actions.appendChild(K.button(job.enabled ? "Pause" : "Resume", { small: true, disabled: busy, onClick: function () { toggleJob(vk, job); } }));
    actions.appendChild(K.button("Edit", { small: true, icon: "pencil", disabled: busy || S.detailLoading, onClick: function () { openEdit(vk); } }));
    actions.appendChild(K.button("Delete", { small: true, danger: true, disabled: busy, onClick: function () { deleteJob(vk, job); } }));
    head.appendChild(actions);
    wrap.appendChild(head);

    const badges = K.makeNode("div", "vk-detail-badges");
    badges.appendChild(badge(job.enabled ? "Enabled" : "Disabled", job.enabled ? "on" : "off"));
    if (lastStatus) {
      const kind = lastStatus === "ok" || lastStatus === "success" ? "on" : lastStatus === "failed" || lastStatus === "error" ? "err" : "warn";
      badges.appendChild(badge("Last run: " + lastStatus, kind));
    }
    wrap.appendChild(badges);

    if (S.detailLoading && !detail) {
      wrap.appendChild(K.makeNode("div", "vk-section-note", "Loading job…"));
    }

    wrap.appendChild(section("SCHEDULE", [
      metaRow("Schedule", schedule, true),
      explained ? metaRow("Meaning", explained) : null,
      metaRow("Last run", fmtTime(detail ? detail.lastRunMs : job.lastRunMs)),
      metaRow("Next run", fmtTime(detail ? detail.nextRunMs : job.nextRunMs)),
      detail && detail.mode ? metaRow("Mode", detail.mode, true) : null,
      detail && detail.target ? metaRow("Target", detail.target, true) : null
    ]));

    wrap.appendChild(section("PROMPT", [
      K.codeBlock(prompt || "No prompt recorded for this job.", { mono: true })
    ]));

    wrap.appendChild(section("RUN HISTORY", [buildHistory()]));
    return wrap;
  }

  function buildEmpty(vk) {
    const box = K.makeNode("div", "vk-cron-empty");
    const ic = K.icon("watch-smart", 26);
    ic.classList.add("vk-empty-icon");
    box.appendChild(ic);
    box.appendChild(K.makeNode("div", "vk-empty-title", "No scheduled jobs yet"));
    box.appendChild(K.makeNode("div", "vk-empty-desc", "Schedule a prompt to run on a cron expression. Vikram will run it and deliver results to the destination you pick."));
    const row = K.makeNode("div", "vk-empty-actions");
    row.appendChild(K.button("New cron", { small: true, primary: true, onClick: function () { openCreate(vk, null); } }));
    box.appendChild(row);
    return box;
  }

  function build(vk) {
    ensureStyle();
    const root = K.makeNode("div", "view-body vk-page vk-cron-root");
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

    const list = S.data || [];
    const panel = K.makeNode("div", "vk-cron-panel");

    const head = K.makeNode("div", "vk-cron-head");
    const headTitles = K.makeNode("div", "vk-cron-head-titles");
    headTitles.appendChild(K.makeNode("div", "vk-cron-title", "Scheduled jobs"));
    headTitles.appendChild(K.makeNode("div", "vk-cron-count", list.length + (list.length === 1 ? " job" : " jobs")));
    head.appendChild(headTitles);
    const headActions = K.makeNode("div", "vk-cron-head-actions");
    headActions.appendChild(K.button("New cron", { small: true, primary: true, icon: "plus", onClick: function () { openCreate(vk, null); } }));
    headActions.appendChild(iconButton("Refresh", "refresh-cw", function () { load(vk, true); }));
    head.appendChild(headActions);
    panel.appendChild(head);

    const cols = K.makeNode("div", "vk-cron-cols");
    const side = K.makeNode("div", "vk-cron-side");

    const sideTop = K.makeNode("div", "vk-cron-side-top");
    const searchWrap = K.makeNode("div", "vk-cron-search");
    searchWrap.appendChild(K.icon("search", 14));
    const searchInput = document.createElement("input");
    searchInput.className = "vk-cron-search-input";
    searchInput.type = "text";
    searchInput.placeholder = "Search cron jobs...";
    searchInput.value = S.query;
    searchInput.autocomplete = "off";
    searchInput.spellcheck = false;
    searchInput.addEventListener("input", function () {
      S.query = searchInput.value;
      paintSide();
    });
    searchWrap.appendChild(searchInput);
    sideTop.appendChild(searchWrap);

    const addBtn = K.makeNode("button", "vk-cron-add");
    addBtn.type = "button";
    addBtn.title = "New cron";
    addBtn.setAttribute("aria-label", "New cron");
    addBtn.appendChild(K.icon("plus", 14));
    addBtn.addEventListener("click", function () { openCreate(vk, null); });
    sideTop.appendChild(addBtn);
    side.appendChild(sideTop);

    const joblist = K.makeNode("div", "vk-cron-joblist");
    side.appendChild(joblist);

    const bpHead = K.makeNode("div", "vk-cron-bp-head", "BLUEPRINTS");
    side.appendChild(bpHead);
    const bpList = K.makeNode("div", "vk-cron-bplist");
    BLUEPRINTS.forEach(function (bp) {
      const isSelectedBp = S.mode === "create" && S.blueprintKey === bp.key;
      const btn = K.makeNode("button", "vk-cron-bp" + (isSelectedBp ? " is-active" : ""));
      btn.type = "button";
      btn.title = bp.description;
      const ic = K.icon("sparkles", 13);
      ic.classList.add("vk-cron-bp-icon");
      btn.appendChild(ic);
      btn.appendChild(K.makeNode("span", "vk-cron-bp-title", bp.title));
      btn.addEventListener("click", function () { openCreate(vk, bp); });
      bpList.appendChild(btn);
    });
    side.appendChild(bpList);
    cols.appendChild(side);

    const main = K.makeNode("div", "vk-cron-main");
    cols.appendChild(main);
    panel.appendChild(cols);
    root.appendChild(panel);

    function paintSide() {
      joblist.textContent = "";
      const q = String(S.query || "").trim().toLowerCase();
      const visible = list.filter(function (job) {
        if (!q) return true;
        const hay = String(job.name || "") + " " + String(job.schedule || "") + " " + String(job.promptPreview || "");
        return hay.toLowerCase().indexOf(q) !== -1;
      });

      if (!list.length) {
        const empty = K.makeNode("div", "vk-cron-side-empty");
        empty.appendChild(K.makeNode("div", "vk-cron-side-empty-text", "No scheduled jobs yet"));
        const add = K.makeNode("button", "vk-cron-add");
        add.type = "button";
        add.title = "New cron job";
        add.setAttribute("aria-label", "New cron job");
        add.appendChild(K.icon("plus", 15));
        add.addEventListener("click", function () { openCreate(vk, null); });
        empty.appendChild(add);
        joblist.appendChild(empty);
        return;
      }
      if (!visible.length) {
        joblist.appendChild(K.makeNode("div", "vk-cron-side-empty-text", "No matches"));
        return;
      }
      visible.forEach(function (job) {
        const selected = job.id === S.selectedId && S.mode === "detail";
        const btn = K.makeNode("button", "vk-cron-job" + (selected ? " is-selected" : ""));
        btn.type = "button";
        const dot = K.makeNode("span", "vk-cron-job-dot " + (job.enabled ? "is-on" : "is-off"));
        btn.appendChild(dot);
        const text = K.makeNode("span", "vk-cron-job-text");
        text.appendChild(K.makeNode("span", "vk-cron-job-name", String(job.name || job.id || "Job")));
        text.appendChild(K.makeNode("span", "vk-cron-job-sched", String(job.schedule || "")));
        btn.appendChild(text);
        btn.addEventListener("click", function () { selectJob(vk, job.id); });
        joblist.appendChild(btn);
      });
    }

    paintSide();

    if (S.mode === "create" || S.mode === "edit") {
      main.appendChild(buildForm(vk));
      return root;
    }
    if (!list.length) {
      main.appendChild(buildEmpty(vk));
      return root;
    }
    const job = findJob(S.selectedId) || list[0];
    if (job) main.appendChild(buildDetail(vk, job));
    return root;
  }

  function actions(vk) {
    return [
      K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } }),
      K.button("New cron", { small: true, primary: true, icon: "plus", onClick: function () { openCreate(vk, null); } })
    ];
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
