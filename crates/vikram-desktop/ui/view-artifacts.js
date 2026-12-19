(function () {
  "use strict";

  window.VK_MODULES = window.VK_MODULES || {};
  const K = window.VKKit;
  const S = { data: null, loading: false, error: "" };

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

  async function load(vk, force) {
    if (S.loading) return;
    S.loading = true;
    if (force) S.error = "";
    if (isActive(vk)) vk.refreshView();
    try {
      const list = await vk.invoke("list_artifacts");
      S.data = Array.isArray(list) ? list : [];
      S.error = "";
    } catch (e) {
      S.error = vk.errorText(e);
      vk.showError("Artifacts unavailable", e);
    }
    S.loading = false;
    if (isActive(vk)) vk.refreshView();
  }

  function iconFor(name) {
    const lower = String(name || "").toLowerCase();
    if (/\.(png|jpe?g|gif|webp|bmp|svg|ico)$/.test(lower)) return "image";
    if (/\.(json|jsonl)$/.test(lower)) return "file-json";
    if (/\.(md|txt|log)$/.test(lower)) return "file-text";
    return "file";
  }

  function buildRow(item) {
    const fullPath = item.path === undefined || item.path === null ? "" : String(item.path);
    const name = item.name === undefined || item.name === null || !String(item.name)
      ? K.splitPath(fullPath).name
      : String(item.name);
    const row = K.makeNode("div", "list-row");
    const ic = K.icon(iconFor(name), 15);
    ic.classList.add("row-icon");
    row.appendChild(ic);
    const main = K.makeNode("div", "row-main");
    main.appendChild(K.makeNode("span", "row-label", name || "File"));
    const desc = K.makeNode("span", "row-desc", fullPath);
    desc.title = fullPath;
    main.appendChild(desc);
    row.appendChild(main);
    row.appendChild(K.makeNode("span", "row-value", K.fmtBytes(item.sizeBytes)));
    const date = K.makeNode("span", "row-meta", fmtTime(item.modifiedMs));
    date.title = fullPath;
    row.appendChild(date);
    row.title = fullPath;
    return row;
  }

  function build(vk) {
    const root = K.makeNode("div", "view-body");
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
    if (!list.length) {
      root.appendChild(K.emptyState("files", "No artifacts in the workspace yet.", "Files created in the workspace will appear here."));
      return root;
    }
    const rows = list.map(function (item) { return buildRow(item); });
    root.appendChild(K.sectionBlock("Artifacts (" + list.length + ")", rows));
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
