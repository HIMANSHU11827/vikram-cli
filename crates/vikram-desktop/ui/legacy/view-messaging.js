(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

  const SPECS = {
    telegram: { required: ["TELEGRAM_BOT_TOKEN"] },
    discord: { required: ["DISCORD_BOT_TOKEN"] },
    signal: { required: ["SIGNAL_HTTP_URL", "SIGNAL_ACCOUNT"] },
    ntfy: { required: ["NTFY_TOPIC"] },
    weixin: { required: ["WEIXIN_ACCOUNT_ID", "WEIXIN_TOKEN"] },
    simplex: { required: ["SIMPLEX_WS_URL"] },
    irc: { required: ["IRC_SERVER", "IRC_NICKNAME"] },
    matrix: { required: ["MATRIX_HOMESERVER", "MATRIX_ACCESS_TOKEN"] },
    mattermost: { required: ["MATTERMOST_URL", "MATTERMOST_TOKEN", "MATTERMOST_CHANNEL_ID"] },
    whatsapp: { required: ["WHATSAPP_BRIDGE_URL"] },
    wecom: { required: ["WECOM_BOT_ID", "WECOM_SECRET"] },
    email: { required: ["EMAIL_FROM", "EMAIL_SMTP_HOST", "EMAIL_IMAP_HOST"] },
    yuanbao: { required: ["YUANBAO_APP_ID", "YUANBAO_APP_SECRET"] },
    buzz: { required: ["BUZZ_RELAY_URL", "BUZZ_PRIVATE_KEY"] },
    dingtalk: { required: ["DINGTALK_CLIENT_ID", "DINGTALK_CLIENT_SECRET"] },
    dingtalk_robot: { required: ["DINGTALK_ACCESS_TOKEN"] },
    photon: { required: ["PHOTON_SIDECAR_URL", "PHOTON_SIDECAR_TOKEN"] },
    bluebubbles: { required: ["BLUEBUBBLES_SERVER_URL", "BLUEBUBBLES_PASSWORD"] },
    whatsapp_cloud: { required: ["WHATSAPP_CLOUD_ACCESS_TOKEN", "WHATSAPP_CLOUD_PHONE_NUMBER_ID", "WHATSAPP_CLOUD_APP_SECRET", "WHATSAPP_CLOUD_VERIFY_TOKEN"] },
    sms: { required: ["TWILIO_ACCOUNT_SID", "TWILIO_AUTH_TOKEN", "TWILIO_FROM_NUMBER", "TWILIO_WEBHOOK_URL"] },
    feishu: { required: ["FEISHU_APP_ID", "FEISHU_APP_SECRET"] },
    line: { required: ["LINE_CHANNEL_ACCESS_TOKEN", "LINE_CHANNEL_SECRET"] },
    slack: { required: ["SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET"] },
    qqbot: { required: ["QQ_BOT_APP_ID", "QQ_BOT_SECRET"] },
    raft: { required: ["RAFT_BRIDGE_TOKEN"] },
    google_chat: { required: ["GOOGLE_CHAT_WEBHOOK_URL", "GOOGLE_CHAT_PROJECT_NUMBER"] },
    teams: { required: ["TEAMS_TENANT_ID", "TEAMS_CLIENT_ID", "TEAMS_CLIENT_SECRET"] },
    a2a: { required: [] }
  };

  const INTROS = {
    telegram: "In Telegram, talk to @BotFather, run /newbot, and copy the token it gives you. Then grab your numeric user ID from @userinfobot.",
    discord: "Open the Discord Developer Portal, create an application, add a Bot, then copy its token. Invite the bot to your server with the right scopes.",
    slack: "Create a Slack app, enable Socket Mode, install it to your workspace, then copy the bot token and signing secret.",
    mattermost: "On your Mattermost server, create a bot account or personal access token, then paste the server URL, token, and channel ID here.",
    matrix: "Sign in to your homeserver with the bot account, then copy the access token and the homeserver URL.",
    signal: "Run a signal-cli REST bridge somewhere reachable, then point Vikram at the URL and the registered phone number.",
    whatsapp: "Start the WhatsApp bridge that ships with Vikram, scan the QR code on first run, then enable the platform.",
    bluebubbles: "Run BlueBubbles Server on a Mac with iMessage, expose its API, then point Vikram at the URL with the server password.",
    email: "Use a dedicated mailbox. For Gmail or Google Workspace, create an app password and use imap.gmail.com / smtp.gmail.com.",
    sms: "Get your Twilio Account SID and Auth Token from the Twilio console, plus a phone number that can send SMS.",
    dingtalk: "Create a DingTalk app in the developer console, then copy the Client ID and Client Secret here.",
    feishu: "Create a Feishu or Lark app, configure the bot capability, and copy the App ID and App secret.",
    wecom: "Add a group robot in WeCom and copy its webhook key as WECOM_BOT_ID.",
    weixin: "Run the gateway setup for Weixin, then scan and confirm the QR code with a personal WeChat account.",
    qqbot: "Register an app on the QQ Open Platform (q.qq.com) and copy the App ID and Client Secret."
  };

  const ICONS = {
    telegram: "send",
    discord: "message-circle",
    slack: "hash",
    matrix: "hash",
    mattermost: "messages-square",
    signal: "message-circle",
    whatsapp: "message-circle",
    email: "mail",
    sms: "message-square",
    webhook: "webhook",
    api_server: "server",
    irc: "hash",
    teams: "messages-square",
    google_chat: "message-square",
    bluebubbles: "message-circle"
  };

  const ACRONYMS = {
    id: "ID", url: "URL", api: "API", sms: "SMS", tls: "TLS", smtp: "SMTP", imap: "IMAP",
    ws: "WS", http: "HTTP", sid: "SID", irc: "IRC", qq: "QQ", json: "JSON", html: "HTML", a2a: "A2A", otp: "OTP"
  };

  const S = {
    data: null,
    loading: false,
    error: "",
    query: "",
    selected: "",
    busy: "",
    saving: false,
    drafts: {}
  };

  function ensureStyles() {
    if (document.getElementById("vk-msg-styles")) return;
    const style = document.createElement("style");
    style.id = "vk-msg-styles";
    style.textContent = [
      ".vk-msg-root { display: flex; flex-direction: column; gap: 12px; max-width: 1120px; height: 100%; min-height: 0; }",
      ".vk-msg-searchbar { display: flex; align-items: center; gap: 10px; padding: 7px 11px; border: 1px solid var(--surface-border, #34384e); border-radius: 9px; background: var(--bg-composer, #1a1a20); color: var(--text-primary, #a1a8cb); }",
      ".vk-msg-searchbar:focus-within { border-color: var(--accent, #7aa2f7); }",
      ".vk-msg-search-input { flex: 1; border: 0; outline: 0; background: transparent; color: inherit; font: inherit; font-size: 12.5px; }",
      ".vk-msg-search-input::placeholder { color: var(--muted, #686e87); }",
      ".vk-msg-searchbar-right { display: flex; align-items: center; gap: 10px; }",
      ".vk-msg-searchbar-note { font-size: 11px; color: var(--muted, #686e87); white-space: nowrap; }",
      ".vk-msg-iconbtn { display: inline-flex; align-items: center; justify-content: center; width: 28px; height: 28px; border-radius: 7px; border: 1px solid var(--surface-border, #34384e); background: #171b28; color: var(--text-row, #858ba9); cursor: pointer; }",
      ".vk-msg-iconbtn:hover { color: var(--text-primary, #a1a8cb); background: #1e2334; }",
      ".vk-msg-master { display: grid; grid-template-columns: 240px 1fr; gap: 14px; flex: 1; min-height: 420px; align-items: start; }",
      "@media (max-width: 760px) { .vk-msg-master { grid-template-columns: 1fr; } }",
      ".vk-msg-list { display: flex; flex-direction: column; gap: 4px; max-height: calc(100vh - 200px); overflow-y: auto; padding: 6px; border: 1px solid var(--surface-border, #34384e); border-radius: 11px; background: #121520; }",
      ".vk-msg-row { display: flex; align-items: center; gap: 9px; width: 100%; padding: 8px 10px; border: 1px solid transparent; border-radius: 8px; background: transparent; color: var(--text-row, #858ba9); text-align: left; cursor: pointer; transition: background 0.12s ease, border-color 0.12s ease; }",
      ".vk-msg-row:hover { background: #191d2b; color: var(--text-primary, #a1a8cb); }",
      ".vk-msg-row.is-selected { background: #1d2234; border-color: var(--accent, #7aa2f7); color: var(--text-primary, #a1a8cb); }",
      ".vk-msg-tile { width: 26px; height: 26px; border-radius: 7px; display: inline-flex; align-items: center; justify-content: center; background: #1b2030; color: var(--accent, #7aa2f7); flex-shrink: 0; }",
      ".vk-msg-tile-lg { width: 38px; height: 38px; border-radius: 10px; }",
      ".vk-msg-row-name { flex: 1; min-width: 0; font-size: 12.5px; font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }",
      ".vk-msg-dot { width: 8px; height: 8px; border-radius: 50%; flex-shrink: 0; }",
      ".vk-msg-dot.is-on { background: #34d399; box-shadow: 0 0 0 3px rgba(52, 211, 153, 0.16); }",
      ".vk-msg-dot.is-warn { background: #fbbf24; box-shadow: 0 0 0 3px rgba(251, 191, 36, 0.16); }",
      ".vk-msg-dot.is-off { background: #5a6078; }",
      ".vk-msg-detail { border: 1px solid var(--surface-border, #34384e); border-radius: 12px; background: #131621; padding: 18px; display: flex; flex-direction: column; gap: 16px; }",
      ".vk-msg-detail-head { display: flex; align-items: center; gap: 12px; padding-bottom: 12px; border-bottom: 1px solid #24283b; }",
      ".vk-msg-detail-title { font-size: 16px; font-weight: 600; color: var(--text-primary, #a1a8cb); display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }",
      ".vk-msg-detail-status { font-size: 12px; font-weight: 500; color: var(--muted, #686e87); }",
      ".vk-msg-detail-status.is-on { color: #34d399; }",
      ".vk-msg-section { display: flex; flex-direction: column; gap: 10px; }",
      ".vk-msg-section-title { font-size: 10.5px; font-weight: 700; letter-spacing: 0.07em; text-transform: uppercase; color: var(--muted, #686e87); }",
      ".vk-msg-creds-box { padding: 12px 14px; border-radius: 9px; background: #171b28; border: 1px solid #262b3e; font-size: 12.5px; line-height: 1.5; color: var(--text-row, #858ba9); }",
      ".vk-msg-field { display: flex; flex-direction: column; gap: 5px; }",
      ".vk-msg-field-label { font-size: 12px; font-weight: 500; color: var(--text-primary, #a1a8cb); }",
      ".vk-msg-input { width: 100%; padding: 8px 10px; border-radius: 8px; border: 1px solid var(--surface-border, #34384e); background: #0f121b; color: var(--text-primary, #a1a8cb); font: inherit; font-size: 12.5px; outline: 0; }",
      ".vk-msg-input:focus { border-color: var(--accent, #7aa2f7); }",
      ".vk-msg-field-help { font-size: 11px; color: var(--muted, #686e87); font-family: 'JetBrains Mono', monospace; }",
      ".vk-msg-foot { display: flex; align-items: center; justify-content: space-between; gap: 12px; padding-top: 12px; border-top: 1px solid #24283b; }",
      ".vk-msg-switch { position: relative; display: inline-flex; align-items: center; gap: 10px; cursor: pointer; }",
      ".vk-msg-switch-input { position: absolute; opacity: 0; width: 0; height: 0; }",
      ".vk-msg-switch-track { width: 34px; height: 19px; border-radius: 999px; background: #2b3044; border: 1px solid #3c435e; position: relative; transition: background 0.16s ease, border-color 0.16s ease; }",
      ".vk-msg-switch-track::after { content: ''; position: absolute; top: 2px; left: 2px; width: 13px; height: 13px; border-radius: 50%; background: #a1a8cb; transition: transform 0.16s ease; }",
      ".vk-msg-switch-input:checked + .vk-msg-switch-track { background: rgba(52, 211, 153, 0.25); border-color: #34d399; }",
      ".vk-msg-switch-input:checked + .vk-msg-switch-track::after { transform: translateX(15px); background: #34d399; }",
      ".vk-msg-switch-label { font-size: 12.5px; font-weight: 500; color: var(--text-primary, #a1a8cb); }",
      ".vk-msg-note { font-size: 11.5px; color: var(--muted, #686e87); }"
    ].join("\n");
    document.head.appendChild(style);
  }

  function isActive(vk) {
    return vk.state.view === "messaging";
  }

  function platformId(platform) {
    return String(platform.platform || platform.name || "").toLowerCase();
  }

  function platformName(platform) {
    const raw = String(platform.name || platform.platform || "Platform");
    return raw.charAt(0).toUpperCase() + raw.slice(1).replace(/_/g, " ");
  }

  function iconFor(id) {
    return ICONS[id] || "message-square";
  }

  function introFor(id, platform) {
    if (INTROS[id]) return INTROS[id];
    return platform.description ? String(platform.description) : "Enter the credential and configuration fields below, then enable the platform to connect it.";
  }

  function getFields(platform) {
    if (Array.isArray(platform.fields)) return platform.fields.map(String).filter(Boolean);
    const raw = platform.detail === null || platform.detail === undefined ? "" : String(platform.detail);
    return raw.split(",").map(function (part) { return part.trim(); }).filter(Boolean);
  }

  function fieldLabel(field, platform) {
    let rest = String(field || "");
    const upper = rest.toUpperCase();
    const idPrefix = platform.toUpperCase().replace(/[^A-Z0-9]/g, "_");
    let stripped = false;
    if (idPrefix && upper.indexOf(idPrefix + "_") === 0) {
      rest = rest.slice(idPrefix.length + 1);
      stripped = true;
    }
    if (!stripped) {
      const idx = rest.indexOf("_");
      if (idx > 0) {
        const head = rest.slice(0, idx).toUpperCase();
        if (["TELEGRAM", "DISCORD", "SLACK", "MATTERMOST", "MATRIX", "SIGNAL", "WHATSAPP", "EMAIL", "TWILIO", "FEISHU", "WECOM", "DINGTALK", "QQ", "QQBOT", "LINE", "TEAMS", "BUZZ", "NTFY", "PHOTON", "RAFT", "YUANBAO", "WEIXIN", "SIMPLEX", "IRC", "GATEWAY"].indexOf(head) !== -1) {
          rest = rest.slice(idx + 1);
        }
      }
    }
    const words = rest.toLowerCase().split("_").filter(Boolean).map(function (word) {
      if (ACRONYMS[word]) return ACRONYMS[word];
      return word.charAt(0).toUpperCase() + word.slice(1);
    });
    return words.length ? words.join(" ") : String(field || "");
  }

  function isSecret(field) {
    return /(TOKEN|SECRET|PASSWORD|KEY|AUTH|PRIVATE)/i.test(String(field || ""));
  }

  function dotState(platform) {
    if (!platform.enabled) return { cls: "is-off", title: "Disabled" };
    if (platform.configured) return { cls: "is-on", title: "Enabled & configured" };
    return { cls: "is-warn", title: "Needs setup" };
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
      const list = await vk.invoke("gateway_platforms");
      S.data = Array.isArray(list) ? list : [];
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      if (!S.data) vk.showError("Messaging unavailable", e);
    }
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  async function toggle(vk, platform, next) {
    const id = platformId(platform);
    if (!id || S.busy) return;
    S.busy = id;
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("gateway_set_enabled", { platform: id, enabled: !!next });
      S.busy = "";
      K.toast(platformName(platform) + (next ? " enabled" : " disabled"), { kind: "ok" });
      await load(vk, true);
    } catch (e) {
      S.busy = "";
      vk.showError("Platform update failed", e);
      if (isActive(vk)) vk.refreshView();
    }
  }

  async function saveCredentials(vk, platform, fields) {
    const id = platformId(platform);
    if (!id || S.busy) return;
    const drafts = S.drafts[id] || {};
    const pending = fields.filter(function (field) {
      return String(drafts[field] === undefined ? "" : drafts[field]).trim() !== "";
    });
    if (!pending.length) {
      K.toast("No changes to save");
      return;
    }
    S.busy = id;
    S.saving = true;
    if (isActive(vk)) vk.refreshView();
    let failure = null;
    for (let i = 0; i < pending.length; i += 1) {
      const field = pending[i];
      try {
        await vk.invoke("gateway_set_credential", { platform: id, field: field, value: String(drafts[field]).trim() });
        delete drafts[field];
      } catch (e) {
        if (!failure) failure = vk.errorText(e);
      }
    }
    S.drafts[id] = drafts;
    S.busy = "";
    S.saving = false;
    if (failure) {
      vk.showError(platformName(platform) + " setup failed", failure);
      if (isActive(vk)) vk.refreshView();
      return;
    }
    K.toast(platformName(platform) + " changes saved", { kind: "ok" });
    await load(vk, true);
  }

  function credentialField(id, field, busy) {
    const drafts = S.drafts[id] || {};
    const label = fieldLabel(field, id);
    const wrap = K.makeNode("div", "vk-msg-field");
    wrap.appendChild(K.makeNode("span", "vk-msg-field-label", label));
    const input = document.createElement("input");
    input.className = "vk-msg-input";
    input.type = isSecret(field) ? "password" : "text";
    input.placeholder = (isSecret(field) ? "Paste " : "Enter ") + label.toLowerCase();
    input.value = drafts[field] === undefined ? "" : String(drafts[field]);
    input.autocomplete = "off";
    input.spellcheck = false;
    input.disabled = !!busy;
    input.addEventListener("input", function () {
      S.drafts[id] = S.drafts[id] || {};
      S.drafts[id][field] = input.value;
    });
    wrap.appendChild(input);
    wrap.appendChild(K.makeNode("div", "vk-msg-field-help", field + (isSecret(field) ? " · stored values are masked" : "")));
    return wrap;
  }

  function section(title, content) {
    const box = K.makeNode("div", "vk-msg-section");
    box.appendChild(K.makeNode("div", "vk-msg-section-title", title));
    if (Array.isArray(content)) {
      content.forEach(function (node) { if (node) box.appendChild(node); });
    } else if (content) {
      box.appendChild(content);
    }
    return box;
  }

  function buildDetail(vk, platform) {
    const id = platformId(platform);
    const name = platformName(platform);
    const enabled = !!platform.enabled;
    const configured = !!platform.configured;
    const busy = S.busy === id;
    const fields = getFields(platform);
    const spec = SPECS[id];
    const required = [];
    const configFields = [];
    fields.forEach(function (field) {
      if (!spec || spec.required.indexOf(field) !== -1) required.push(field);
      else configFields.push(field);
    });

    const wrap = K.makeNode("div", "vk-msg-detail");
    const head = K.makeNode("div", "vk-msg-detail-head");
    const tile = K.makeNode("span", "vk-msg-tile vk-msg-tile-lg");
    tile.appendChild(K.icon(iconFor(id), 18));
    head.appendChild(tile);

    const titleLine = K.makeNode("div", "vk-msg-detail-title");
    titleLine.appendChild(K.makeNode("span", "", name));
    titleLine.appendChild(K.makeNode("span", "vk-msg-detail-status" + (enabled ? " is-on" : ""), "• " + (enabled ? "Enabled" : "Disabled")));
    if (enabled && !configured) {
      titleLine.appendChild(K.makeNode("span", "vk-msg-detail-status", "(Needs setup)"));
    }
    head.appendChild(titleLine);
    wrap.appendChild(head);

    wrap.appendChild(section("GET YOUR CREDENTIALS", K.makeNode("div", "vk-msg-creds-box", introFor(id, platform))));

    if (required.length) {
      wrap.appendChild(section("REQUIRED", required.map(function (field) { return credentialField(id, field, busy); })));
    }
    if (configFields.length) {
      wrap.appendChild(section("CONFIG", configFields.map(function (field) { return credentialField(id, field, busy); })));
    }
    if (!fields.length) {
      wrap.appendChild(K.makeNode("div", "vk-msg-note", "This platform does not require credentials here. Toggle Enabled below to connect it."));
    }

    const foot = K.makeNode("div", "vk-msg-foot");
    const switchLabel = K.makeNode("label", "vk-msg-switch");
    const toggleUi = document.createElement("input");
    toggleUi.type = "checkbox";
    toggleUi.className = "vk-msg-switch-input";
    toggleUi.checked = enabled;
    toggleUi.disabled = busy;
    toggleUi.setAttribute("aria-label", "Enable " + name);
    toggleUi.addEventListener("change", function () { toggle(vk, platform, toggleUi.checked); });
    const track = K.makeNode("span", "vk-msg-switch-track");
    switchLabel.appendChild(toggleUi);
    switchLabel.appendChild(track);
    switchLabel.appendChild(K.makeNode("span", "vk-msg-switch-label", "Enabled"));
    foot.appendChild(switchLabel);

    foot.appendChild(K.button(S.saving && busy ? "Saving…" : "Save changes", {
      small: true,
      primary: true,
      icon: "save",
      disabled: busy || !fields.length,
      onClick: function () { saveCredentials(vk, platform, fields); }
    }));
    wrap.appendChild(foot);
    wrap.appendChild(K.makeNode("div", "vk-msg-note", "Credentials are written to the gateway .env file. Existing stored values are never returned by the backend."));
    return wrap;
  }

  function build(vk) {
    ensureStyles();
    const root = K.makeNode("div", "view-body vk-msg-root");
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

    const searchbar = K.makeNode("div", "vk-msg-searchbar");
    searchbar.appendChild(K.icon("search", 14));
    const input = document.createElement("input");
    input.className = "vk-msg-search-input";
    input.type = "text";
    input.placeholder = 'Try "matrix"';
    input.value = S.query;
    input.autocomplete = "off";
    input.spellcheck = false;
    searchbar.appendChild(input);
    const right = K.makeNode("div", "vk-msg-searchbar-right");
    const summary = K.makeNode("span", "vk-msg-searchbar-note", "");
    right.appendChild(summary);
    const refBtn = K.makeNode("button", "vk-msg-iconbtn");
    refBtn.type = "button";
    refBtn.title = "Refresh";
    refBtn.appendChild(K.icon("refresh-cw", 14));
    refBtn.addEventListener("click", function () { load(vk, true); });
    right.appendChild(refBtn);
    searchbar.appendChild(right);
    root.appendChild(searchbar);

    if (!list.length) {
      root.appendChild(K.emptyState("message-square", "No gateway platforms configured", "Platforms reported by the desktop runtime will appear here."));
      return root;
    }

    const master = K.makeNode("div", "vk-msg-master");
    const col = K.makeNode("div", "vk-msg-list");
    const detail = K.makeNode("div");
    master.appendChild(col);
    master.appendChild(detail);
    root.appendChild(master);

    function paint() {
      const q = String(S.query || "").trim().toLowerCase();
      const visible = list.filter(function (platform) {
        if (!q) return true;
        const fieldsText = getFields(platform).join(" ");
        const hay = platformName(platform) + " " + platformId(platform) + " " + fieldsText;
        return hay.toLowerCase().indexOf(q) !== -1;
      });
      let selected = S.selected;
      if (!visible.some(function (platform) { return platformId(platform) === selected; })) {
        selected = visible.length ? platformId(visible[0]) : "";
        S.selected = selected;
      }
      const enabledCount = list.filter(function (platform) { return platform.enabled; }).length;
      summary.textContent = enabledCount + " of " + list.length + " enabled";

      col.textContent = "";
      if (!visible.length) {
        col.appendChild(K.emptyState("message-square", "No platforms match", "Try a broader search."));
      } else {
        visible.forEach(function (platform) {
          const id = platformId(platform);
          const row = K.makeNode("button", "vk-msg-row" + (id === selected ? " is-selected" : ""));
          row.type = "button";
          const tile = K.makeNode("span", "vk-msg-tile");
          tile.appendChild(K.icon(iconFor(id), 14));
          row.appendChild(tile);
          row.appendChild(K.makeNode("span", "vk-msg-row-name", platformName(platform)));
          const ds = dotState(platform);
          const dot = K.makeNode("span", "vk-msg-dot " + ds.cls);
          dot.title = ds.title;
          row.appendChild(dot);
          row.addEventListener("click", function () {
            if (S.selected === id) return;
            S.selected = id;
            paint();
          });
          col.appendChild(row);
        });
      }

      detail.textContent = "";
      const active = visible.filter(function (platform) { return platformId(platform) === selected; })[0];
      if (active) detail.appendChild(buildDetail(vk, active));
      else detail.appendChild(K.makeNode("div", "vk-msg-note", "Select a platform to set it up."));
    }

    input.addEventListener("input", function () {
      S.query = input.value;
      paint();
    });

    paint();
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
