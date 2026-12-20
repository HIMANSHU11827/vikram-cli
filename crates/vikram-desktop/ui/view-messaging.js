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
    slack: "Create a Slack app, enable Socket Mode, install it to your workspace, then copy the bot token and app-level token.",
    mattermost: "On your Mattermost server, create a bot account or personal access token, then paste the server URL and token here.",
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
    id: "ID",
    url: "URL",
    api: "API",
    sms: "SMS",
    tls: "TLS",
    smtp: "SMTP",
    imap: "IMAP",
    ws: "WS",
    http: "HTTP",
    sid: "SID",
    irc: "IRC",
    qq: "QQ",
    json: "JSON",
    html: "HTML",
    a2a: "A2A",
    otp: "OTP"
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

  function isActive(vk) {
    return vk.state.view === "messaging";
  }

  function platformId(platform) {
    return String(platform.platform || platform.name || "").toLowerCase();
  }

  function platformName(platform) {
    return String(platform.name || platform.platform || "Platform");
  }

  function iconFor(id) {
    return ICONS[id] || "message-square";
  }

  function introFor(id, platform) {
    if (INTROS[id]) return INTROS[id];
    return platform.description ? String(platform.description) : "Enter the credential fields below, then enable the platform to connect it.";
  }

  function parseFields(platform) {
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

  function iconButton(title, iconName, onClick) {
    const btn = K.makeNode("button", "vk-iconbtn");
    btn.type = "button";
    btn.title = title;
    btn.setAttribute("aria-label", title);
    btn.appendChild(K.icon(iconName, 15));
    btn.addEventListener("click", onClick);
    return btn;
  }

  function badge(text, kind) {
    return K.makeNode("span", "vk-badge" + (kind ? " is-" + kind : ""), text);
  }

  function emptyBlock(iconName, title, desc) {
    const box = K.makeNode("div", "vk-empty");
    const ic = K.icon(iconName, 22);
    ic.classList.add("vk-empty-icon");
    box.appendChild(ic);
    box.appendChild(K.makeNode("div", "vk-empty-title", title));
    if (desc) box.appendChild(K.makeNode("div", "vk-empty-desc", desc));
    return box;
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

  async function toggle(vk, platform, next) {
    const id = platformId(platform);
    if (!id || S.busy) return;
    S.busy = id;
    if (isActive(vk)) vk.refreshView();
    try {
      await vk.invoke("set_platform_enabled", { platform: id, enabled: !!next });
      S.busy = "";
      K.toast(platformName(platform) + (next ? " enabled" : " disabled"), { kind: "ok" });
      await load(vk, true);
    } catch (e) {
      S.busy = "";
      vk.showError("Platform update failed", e);
      K.toast("Platform update failed: " + vk.errorText(e), { kind: "error" });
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
        await vk.invoke("set_platform_credential", { platform: id, field: field, value: String(drafts[field]).trim() });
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
      K.toast("Failed to save " + platformName(platform), { kind: "error" });
      if (isActive(vk)) vk.refreshView();
      return;
    }
    K.toast(platformName(platform) + " setup saved", { kind: "ok" });
    await load(vk, true);
  }

  function credentialField(vk, id, field, busy) {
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
    wrap.appendChild(K.makeNode("div", "vk-msg-field-help", field + (isSecret(field) ? " · stored values are never shown" : "")));
    return wrap;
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

  function buildDetail(vk, platform) {
    const id = platformId(platform);
    const name = platformName(platform);
    const enabled = !!platform.enabled;
    const configured = !!platform.configured;
    const busy = S.busy === id;
    const fields = parseFields(platform);
    const spec = SPECS[id];
    const required = [];
    const optional = [];
    fields.forEach(function (field) {
      if (!spec || spec.required.indexOf(field) !== -1) required.push(field);
      else optional.push(field);
    });

    const wrap = K.makeNode("div", "vk-detail");
    const head = K.makeNode("div", "vk-detail-head");
    const tile = K.makeNode("span", "vk-tile vk-tile-lg");
    tile.appendChild(K.icon(iconFor(id), 18));
    head.appendChild(tile);
    const titles = K.makeNode("div", "vk-detail-titles");
    titles.appendChild(K.makeNode("div", "vk-detail-title", name));
    const badges = K.makeNode("div", "vk-detail-badges");
    badges.appendChild(badge(enabled ? "Enabled" : "Disabled", enabled ? "on" : "off"));
    badges.appendChild(badge(configured ? "Configured" : "Needs setup", configured ? "on" : "warn"));
    titles.appendChild(badges);
    head.appendChild(titles);
    wrap.appendChild(head);

    wrap.appendChild(K.makeNode("div", "vk-detail-sub", introFor(id, platform)));

    if (required.length) {
      wrap.appendChild(section("REQUIRED", required.map(function (field) { return credentialField(vk, id, field, busy); })));
    }
    if (optional.length) {
      wrap.appendChild(section("RECOMMENDED", optional.map(function (field) { return credentialField(vk, id, field, busy); })));
    }
    if (!fields.length) {
      wrap.appendChild(K.makeNode("div", "vk-section-note", "This platform does not need a credential here. Enable it below to connect it."));
    }

    const foot = K.makeNode("div", "vk-msg-foot");
    const switchRow = K.makeNode("div", "vk-msg-switch");
    switchRow.appendChild(K.makeNode("div", "vk-msg-switch-label", enabled ? "Enabled" : "Disabled"));
    const toggleUi = document.createElement("input");
    toggleUi.type = "checkbox";
    toggleUi.className = "vk-switch-input";
    toggleUi.checked = enabled;
    toggleUi.disabled = busy;
    toggleUi.setAttribute("aria-label", "Enable " + name);
    toggleUi.addEventListener("change", function () { toggle(vk, platform, toggleUi.checked); });
    const track = K.makeNode("span", "vk-switch");
    switchRow.appendChild(toggleUi);
    switchRow.appendChild(track);
    foot.appendChild(switchRow);
    foot.appendChild(K.button(S.saving && busy ? "Saving…" : "Save changes", {
      small: true,
      primary: true,
      icon: "save",
      disabled: busy,
      onClick: function () { saveCredentials(vk, platform, fields); }
    }));
    wrap.appendChild(foot);
    wrap.appendChild(K.makeNode("div", "vk-section-note", "Credentials are written to the gateway .env file. Existing stored values are never returned by the backend."));
    return wrap;
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body vk-page");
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

    const searchbar = K.makeNode("div", "vk-searchbar");
    searchbar.appendChild(K.icon("search", 14));
    const input = document.createElement("input");
    input.className = "vk-search-input";
    input.type = "text";
    input.placeholder = "Search messaging...";
    input.value = S.query;
    input.autocomplete = "off";
    input.spellcheck = false;
    input.addEventListener("input", function () {
      S.query = input.value;
      paint();
    });
    searchbar.appendChild(input);
    const right = K.makeNode("div", "vk-searchbar-right");
    const summary = K.makeNode("span", "vk-searchbar-note", "");
    right.appendChild(summary);
    right.appendChild(iconButton("Refresh", "refresh-cw", function () { load(vk, true); }));
    searchbar.appendChild(right);
    root.appendChild(searchbar);

    if (!list.length) {
      root.appendChild(emptyBlock("message-square", "No gateway platforms configured", "Platforms reported by the desktop runtime will appear here."));
      return root;
    }

    const master = K.makeNode("div", "vk-master vk-master-wide-list");
    const col = K.makeNode("div", "vk-master-list vk-msg-list");
    const detail = K.makeNode("div", "vk-master-detail");
    master.appendChild(col);
    master.appendChild(detail);
    root.appendChild(master);

    function paint() {
      const q = String(S.query || "").trim().toLowerCase();
      const visible = list.filter(function (platform) {
        if (!q) return true;
        const hay = platformName(platform) + " " + platformId(platform) + " " + (platform.detail || "");
        return hay.toLowerCase().indexOf(q) !== -1;
      });
      let selected = S.selected;
      let found = false;
      visible.forEach(function (platform) { if (platformId(platform) === selected) found = true; });
      if (!found) {
        selected = visible.length ? platformId(visible[0]) : "";
        S.selected = selected;
      }
      const enabledCount = list.filter(function (platform) { return platform.enabled; }).length;
      summary.textContent = enabledCount + " of " + list.length + " enabled";

      col.textContent = "";
      if (!visible.length) {
        col.appendChild(emptyBlock("message-square", "No platforms match", "Try a broader search."));
      } else {
        visible.forEach(function (platform) {
          const id = platformId(platform);
          const row = K.makeNode("button", "vk-msg-row" + (id === selected ? " is-selected" : ""));
          row.type = "button";
          const tile = K.makeNode("span", "vk-tile");
          tile.appendChild(K.icon(iconFor(id), 15));
          row.appendChild(tile);
          row.appendChild(K.makeNode("span", "vk-msg-row-name", platformName(platform)));
          const dot = K.makeNode("span", "vk-msg-dot " + (platform.enabled && platform.configured ? "is-on" : platform.configured ? "is-warn" : "is-off"));
          dot.title = platform.enabled ? (platform.configured ? "Enabled and configured" : "Enabled, needs setup") : "Disabled";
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
      else detail.appendChild(K.makeNode("div", "vk-detail-hint", "Select a platform to set it up."));
    }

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
