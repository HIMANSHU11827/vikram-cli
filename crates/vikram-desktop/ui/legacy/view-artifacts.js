(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;

  const STYLE_ID = "vk-artifacts-style";
  const CSS = [
    ".vk-art-page { max-width: 1120px; display: flex; flex-direction: column; gap: 14px; }",
    ".vk-art-bar { display: flex; align-items: center; justify-content: space-between; gap: 10px; flex-wrap: wrap; }",
    ".vk-art-search { flex: 1 1 240px; min-width: 180px; max-width: 360px; display: flex; align-items: center; gap: 8px; padding: 7px 10px; border: 1px solid var(--surface-border, #34384e); border-radius: 8px; background: #12131c; color: var(--muted, #686e87); }",
    ".vk-art-search:focus-within { border-color: var(--accent, #7aa2f7); color: var(--text-primary, #a1a8cb); }",
    ".vk-art-search-input { width: 100%; min-width: 0; background: transparent; border: none; outline: none; color: var(--text-primary, #a1a8cb); font-size: 12px; }",
    ".vk-art-search-input::placeholder { color: var(--muted, #686e87); }",
    ".vk-art-controls { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }",
    ".vk-art-tabs { display: inline-flex; align-items: center; gap: 4px; padding: 3px; border-radius: 9px; border: 1px solid var(--border-side, #242636); background: rgba(20, 22, 32, 0.75); }",
    ".vk-art-tab { display: inline-flex; align-items: center; gap: 6px; padding: 5px 10px; border-radius: 6px; font-size: 11.5px; color: var(--muted, #686e87); cursor: pointer; border: 1px solid transparent; }",
    ".vk-art-tab:hover { color: var(--text-primary, #a1a8cb); background: rgba(255, 255, 255, 0.04); }",
    ".vk-art-tab.is-active { color: var(--text-primary, #a1a8cb); background: rgba(122, 162, 247, 0.14); border-color: rgba(122, 162, 247, 0.3); }",
    ".vk-art-tab-count { font-size: 10.5px; color: var(--muted, #686e87); }",
    ".vk-art-tab.is-active .vk-art-tab-count { color: var(--accent, #7aa2f7); }",
    ".vk-art-iconbtn { width: 30px; height: 30px; border-radius: 8px; border: 1px solid var(--surface-border, #34384e); background: #171926; color: var(--text-row, #858ba9); display: inline-flex; align-items: center; justify-content: center; cursor: pointer; }",
    ".vk-art-iconbtn:hover { color: var(--text-primary, #a1a8cb); border-color: var(--accent, #7aa2f7); }",
    ".vk-art-section-label { font-size: 10.5px; font-weight: 600; letter-spacing: 0.08em; text-transform: uppercase; color: var(--muted, #686e87); margin: 2px 0 -4px; }",
    ".vk-art-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(185px, 1fr)); gap: 12px; }",
    ".vk-art-card { display: flex; flex-direction: column; text-align: left; border: 1px solid var(--border-side, #242636); background: rgba(22, 24, 34, 0.85); border-radius: 10px; overflow: hidden; cursor: pointer; transition: border-color 0.14s ease, background 0.14s ease; }",
    ".vk-art-card:hover { border-color: var(--accent, #7aa2f7); background: rgba(28, 31, 45, 0.95); }",
    ".vk-art-thumb { height: 108px; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 6px; background: linear-gradient(145deg, rgba(122, 162, 247, 0.08), rgba(20, 22, 32, 0.95)); border-bottom: 1px solid var(--border-side, #242636); color: var(--accent, #7aa2f7); position: relative; }",
    ".vk-art-ext { font-size: 10px; font-weight: 600; letter-spacing: 0.06em; padding: 2px 7px; border-radius: 999px; border: 1px solid rgba(122, 162, 247, 0.3); background: rgba(122, 162, 247, 0.1); color: var(--text-primary, #a1a8cb); text-transform: uppercase; }",
    ".vk-art-card-body { padding: 9px 11px; display: flex; flex-direction: column; gap: 3px; min-width: 0; }",
    ".vk-art-card-name { font-size: 12px; font-weight: 500; color: var(--text-primary, #a1a8cb); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
    ".vk-art-card-meta { font-size: 11px; color: var(--muted, #686e87); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
    ".vk-art-table-wrap { border: 1px solid var(--border-side, #242636); border-radius: 10px; overflow: hidden; background: rgba(18, 20, 30, 0.72); }",
    ".vk-art-table { width: 100%; border-collapse: collapse; font-size: 12px; }",
    ".vk-art-table th { text-align: left; font-size: 10px; font-weight: 600; letter-spacing: 0.08em; text-transform: uppercase; color: var(--muted, #686e87); padding: 10px 14px; border-bottom: 1px solid var(--border-side, #242636); background: rgba(29, 30, 42, 0.55); }",
    ".vk-art-table td { padding: 9px 14px; border-bottom: 1px solid rgba(255, 255, 255, 0.04); vertical-align: middle; }",
    ".vk-art-row { cursor: pointer; }",
    ".vk-art-row:hover td { background: rgba(122, 162, 247, 0.07); }",
    ".vk-art-row:last-child td { border-bottom: none; }",
    ".vk-art-name-cell { display: flex; align-items: center; gap: 9px; min-width: 0; }",
    ".vk-art-name-ic { color: var(--muted, #686e87); flex: 0 0 auto; }",
    ".vk-art-name-text { display: flex; flex-direction: column; min-width: 0; gap: 1px; }",
    ".vk-art-name-main { color: var(--text-primary, #a1a8cb); font-weight: 500; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }",
    ".vk-art-name-sub { font-size: 10.5px; color: var(--muted, #686e87); }",
    ".vk-art-loc { font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace; font-size: 11px; color: var(--text-row, #858ba9); word-break: break-all; }",
    ".vk-art-session { display: inline-flex; align-items: center; padding: 2px 8px; border-radius: 999px; font-size: 10.5px; border: 1px solid var(--surface-border, #34384e); color: var(--text-row, #858ba9); background: rgba(255, 255, 255, 0.03); white-space: nowrap; }",
    ".vk-art-preview-actions { display: flex; justify-content: flex-end; margin-bottom: 8px; }",
    ".vk-art-preview-note { font-size: 12px; color: var(--muted, #686e87); padding: 12px; border: 1px dashed var(--surface-border, #34384e); border-radius: 8px; }"
  ].join("\n");

  const S = {
    data: null,
    loading: false,
    error: "",
    query: "",
    filter: "all"
  };

  function ensureStyle() {
    if (document.getElementById(STYLE_ID)) return;
    const style = document.createElement("style");
    style.id = STYLE_ID;
    style.textContent = CSS;
    document.head.appendChild(style);
  }

  function isActive(vk) {
    return vk.state.view === "artifacts";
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

  function extOf(name) {
    const idx = name.lastIndexOf(".");
    if (idx <= 0 || idx === name.length - 1) return "FILE";
    return name.slice(idx + 1).toUpperCase();
  }

  function inferSession(item, path) {
    if (item.session) return String(item.session);
    if (item.sessionId) return String(item.sessionId);
    const parts = path.split("/").filter(Boolean);
    if (parts.length >= 2 && (parts[0] === "sessions" || parts[0] === ".sessions")) {
      return parts[1];
    }
    return "Workspace";
  }

  function normalizeItem(raw) {
    const item = raw || {};
    const path = item.path === undefined || item.path === null ? "" : String(item.path);
    const split = K.splitPath(path);
    const name = item.name ? String(item.name) : (split.name || path || "File");
    const lower = name.toLowerCase();
    const isImage = Boolean(item.isImage) || /\.(png|jpe?g|gif|webp|bmp|svg|ico)$/.test(lower);
    const isLink = Boolean(item.url || item.kind === "link") || /\.(url|webloc|desktop|lnk)$/.test(lower);
    const kind = isImage ? "images" : (isLink ? "links" : "files");
    return {
      raw: item,
      path: path,
      name: name,
      location: split.dir || ".",
      session: inferSession(item, path),
      isImage: isImage,
      isLink: isLink,
      kind: kind,
      sizeBytes: item.sizeBytes,
      modifiedMs: item.modifiedMs
    };
  }

  function iconFor(item) {
    if (item.isImage) return "image";
    if (item.isLink) return "link";
    const lower = item.name.toLowerCase();
    if (/\.(json|jsonl)$/.test(lower)) return "file-json";
    if (/\.(md|txt|log)$/.test(lower)) return "file-text";
    return "file";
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
      const list = await vk.invoke("artifacts_list");
      S.data = Array.isArray(list) ? list.map(normalizeItem) : [];
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      vk.showError("Artifacts unavailable", e);
    }
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function openPreview(vk, item) {
    K.openModal({
      title: item.name,
      sub: item.path + " · " + K.fmtBytes(item.sizeBytes) + " · " + fmtTime(item.modifiedMs),
      wide: true,
      render: function (body) {
        body.appendChild(K.loadingState("Reading artifact…"));
        vk.invoke("artifact_read", { path: item.path }).then(function (preview) {
          K.clear(body);
          const text = preview && typeof preview.text === "string" ? preview.text : "";
          const bar = K.makeNode("div", "vk-art-preview-actions");
          bar.appendChild(K.button("Copy", {
            small: true,
            icon: "copy",
            onClick: function () { K.copyText(text); }
          }));
          body.appendChild(bar);
          body.appendChild(K.codeBlock(text || "(empty file)", { mono: true }));
        }, function (err) {
          K.clear(body);
          body.appendChild(K.makeNode("div", "vk-art-preview-note", vk.errorText(err)));
        });
      }
    });
  }

  function buildImageCard(vk, item) {
    const card = K.makeNode("button", "vk-art-card");
    card.type = "button";
    card.title = item.path;
    const thumb = K.makeNode("div", "vk-art-thumb");
    thumb.appendChild(K.icon("image", 24));
    thumb.appendChild(K.makeNode("span", "vk-art-ext", extOf(item.name)));
    card.appendChild(thumb);

    const body = K.makeNode("div", "vk-art-card-body");
    body.appendChild(K.makeNode("div", "vk-art-card-name", item.name));
    body.appendChild(K.makeNode("div", "vk-art-card-meta", K.fmtBytes(item.sizeBytes) + " · " + K.fmtRelative(item.modifiedMs)));
    card.appendChild(body);
    card.addEventListener("click", function () { openPreview(vk, item); });
    return card;
  }

  function buildTable(vk, items) {
    const wrap = K.makeNode("div", "vk-art-table-wrap");
    const table = document.createElement("table");
    table.className = "vk-art-table";

    const thead = document.createElement("thead");
    const headRow = document.createElement("tr");
    ["TITLE / NAME", "LOCATION", "SESSION"].forEach(function (label) {
      headRow.appendChild(K.makeNode("th", null, label));
    });
    thead.appendChild(headRow);
    table.appendChild(thead);

    const tbody = document.createElement("tbody");
    items.forEach(function (item) {
      const tr = K.makeNode("tr", "vk-art-row");
      tr.title = item.path;

      const tdName = document.createElement("td");
      const nameCell = K.makeNode("div", "vk-art-name-cell");
      const ic = K.icon(iconFor(item), 15);
      ic.classList.add("vk-art-name-ic");
      nameCell.appendChild(ic);
      const nameText = K.makeNode("div", "vk-art-name-text");
      nameText.appendChild(K.makeNode("span", "vk-art-name-main", item.name));
      nameText.appendChild(K.makeNode("span", "vk-art-name-sub", K.fmtBytes(item.sizeBytes) + " · " + fmtTime(item.modifiedMs)));
      nameCell.appendChild(nameText);
      tdName.appendChild(nameCell);
      tr.appendChild(tdName);

      const tdLoc = document.createElement("td");
      tdLoc.appendChild(K.makeNode("span", "vk-art-loc", item.location));
      tr.appendChild(tdLoc);

      const tdSess = document.createElement("td");
      tdSess.appendChild(K.makeNode("span", "vk-art-session", item.session));
      tr.appendChild(tdSess);

      tr.addEventListener("click", function () { openPreview(vk, item); });
      tbody.appendChild(tr);
    });
    table.appendChild(tbody);
    wrap.appendChild(table);
    return wrap;
  }

  function build(vk) {
    ensureStyle();
    const root = K.makeNode("div", "view-body vk-art-page");
    if (S.loading && !S.data) {
      root.appendChild(K.loadingState("Loading artifacts…"));
      return root;
    }
    if (S.error && !S.data) {
      root.appendChild(K.errorState(S.error));
      root.appendChild(K.button("Retry", { small: true, onClick: function () { load(vk, true); } }));
      return root;
    }
    if (S.error) root.appendChild(K.banner("warn", "Could not refresh artifacts", S.error));

    const list = S.data || [];
    const counts = {
      all: list.length,
      images: list.filter(function (i) { return i.kind === "images"; }).length,
      files: list.filter(function (i) { return i.kind === "files"; }).length,
      links: list.filter(function (i) { return i.kind === "links"; }).length
    };

    const bar = K.makeNode("div", "vk-art-bar");
    const searchWrap = K.makeNode("div", "vk-art-search");
    searchWrap.appendChild(K.icon("search", 14));
    const searchInput = document.createElement("input");
    searchInput.className = "vk-art-search-input";
    searchInput.type = "text";
    searchInput.placeholder = "Search artifacts...";
    searchInput.value = S.query;
    searchInput.autocomplete = "off";
    searchInput.spellcheck = false;
    searchWrap.appendChild(searchInput);
    bar.appendChild(searchWrap);

    const controls = K.makeNode("div", "vk-art-controls");
    const tabs = K.makeNode("div", "vk-art-tabs");
    const tabDefs = [
      { id: "all", label: "All", count: counts.all },
      { id: "images", label: "Images", count: counts.images },
      { id: "files", label: "Files", count: counts.files },
      { id: "links", label: "Links", count: counts.links }
    ];
    tabDefs.forEach(function (def) {
      const btn = K.makeNode("button", "vk-art-tab" + (S.filter === def.id ? " is-active" : ""));
      btn.type = "button";
      btn.appendChild(K.makeNode("span", null, def.label));
      btn.appendChild(K.makeNode("span", "vk-art-tab-count", String(def.count)));
      btn.addEventListener("click", function () {
        if (S.filter === def.id) return;
        S.filter = def.id;
        vk.refreshView();
      });
      tabs.appendChild(btn);
    });
    controls.appendChild(tabs);

    const refreshBtn = K.makeNode("button", "vk-art-iconbtn");
    refreshBtn.type = "button";
    refreshBtn.title = "Refresh";
    refreshBtn.setAttribute("aria-label", "Refresh");
    refreshBtn.appendChild(K.icon("refresh-cw", 14));
    refreshBtn.addEventListener("click", function () { load(vk, true); });
    controls.appendChild(refreshBtn);
    bar.appendChild(controls);
    root.appendChild(bar);

    const content = K.makeNode("div", "vk-art-page");
    root.appendChild(content);

    function paintContent() {
      K.clear(content);
      if (!list.length) {
        content.appendChild(K.emptyState("files", "No artifacts in the workspace yet.", "Files created in the workspace will appear here."));
        return;
      }

      const q = String(S.query || "").trim().toLowerCase();
      const filtered = list.filter(function (item) {
        if (S.filter !== "all" && item.kind !== S.filter) return false;
        if (!q) return true;
        const hay = (item.name + " " + item.path + " " + item.session).toLowerCase();
        return hay.indexOf(q) !== -1;
      });

      if (!filtered.length) {
        content.appendChild(K.emptyState("search", "No matching artifacts", "Try clearing your search or switching tabs."));
        return;
      }

      const images = (S.filter === "all" || S.filter === "images")
        ? filtered.filter(function (item) { return item.isImage; })
        : [];
      if (images.length) {
        content.appendChild(K.makeNode("div", "vk-art-section-label", "Images (" + images.length + ")"));
        const grid = K.makeNode("div", "vk-art-grid");
        images.forEach(function (item) { grid.appendChild(buildImageCard(vk, item)); });
        content.appendChild(grid);
      }

      content.appendChild(K.makeNode("div", "vk-art-section-label", "All items (" + filtered.length + ")"));
      content.appendChild(buildTable(vk, filtered));
    }

    searchInput.addEventListener("input", function () {
      S.query = searchInput.value;
      paintContent();
    });

    paintContent();
    return root;
  }

  function actions(vk) {
    return [K.button("Refresh", { small: true, icon: "refresh-cw", onClick: function () { load(vk, true); } })];
  }

  window.VK_MODULES.artifacts = {
    icon: "files",
    title: "Artifacts",
    sub: "Files in the active workspace, newest first.",
    actions: actions,
    build: build,
    enter: function (vk) { load(vk, false); }
  };
})();
