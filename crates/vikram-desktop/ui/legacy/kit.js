(function () {
  "use strict";

  const ICON_SET = window.ICONS || {};

  function icon(name, size) {
    const wrap = document.createElement("span");
    wrap.className = "ic";
    const svg = ICON_SET[name];
    if (svg) wrap.innerHTML = svg;
    else {
      const fallback = ICON_SET["dot-grid"] || ICON_SET["activity"] || "";
      if (fallback) wrap.innerHTML = fallback;
      wrap.classList.add("ic-missing");
      wrap.title = "missing icon: " + String(name || "");
    }
    const el = wrap.firstElementChild;
    if (el) {
      const px = String(size || 16);
      el.setAttribute("width", px);
      el.setAttribute("height", px);
    }
    return wrap;
  }

  function hydrateIcons(root) {
    const hosts = (root || document).querySelectorAll("[data-icon]");
    Array.prototype.forEach.call(hosts, function (host) {
      const name = host.getAttribute("data-icon");
      const size = parseInt(host.getAttribute("data-icon-size"), 10) || 16;
      host.removeAttribute("data-icon");
      host.removeAttribute("data-icon-size");
      host.classList.add("ic-host");
      host.textContent = "";
      host.appendChild(icon(name, size));
    });
  }

  function makeNode(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function h(tag, props, children) {
    const node = document.createElement(tag);
    props = props || {};
    Object.keys(props).forEach(function (key) {
      const value = props[key];
      if (key === "className" || key === "class") node.className = value;
      else if (key === "text") node.textContent = String(value == null ? "" : value);
      else if (key === "html") node.innerHTML = String(value == null ? "" : value);
      else if (key === "hidden") node.hidden = !!value;
      else if (key === "title") node.title = String(value);
      else if (key === "type" || key === "value" || key === "placeholder" || key === "id" || key === "name" || key === "role" || key === "tabindex") node.setAttribute(key, String(value));
      else if (key === "dataset" && value && typeof value === "object") {
        Object.keys(value).forEach(function (dk) { node.dataset[dk] = String(value[dk]); });
      }
      else if (key === "attrs" && value && typeof value === "object") {
        Object.keys(value).forEach(function (ak) { node.setAttribute(ak, String(value[ak])); });
      }
      else if (key.indexOf("on") === 0 && typeof value === "function") {
        node.addEventListener(key.slice(2).toLowerCase(), value);
      }
      else if (key === "style" && value && typeof value === "object") {
        Object.keys(value).forEach(function (sk) { node.style[sk] = value[sk]; });
      }
      else if (value !== false && value !== null && value !== undefined) {
        node.setAttribute(key, value === true ? "" : String(value));
      }
    });
    appendChildren(node, children);
    return node;
  }

  function appendChildren(node, children) {
    if (children === null || children === undefined) return;
    const list = Array.isArray(children) ? children : [children];
    list.forEach(function (child) {
      if (child === null || child === undefined || child === false) return;
      if (Array.isArray(child)) { appendChildren(node, child); return; }
      if (typeof child === "string" || typeof child === "number") {
        node.appendChild(document.createTextNode(String(child)));
        return;
      }
      node.appendChild(child);
    });
  }

  function clear(node) {
    if (!node) return;
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function fmtTime(ms) {
    if (!ms || typeof ms !== "number") return "—";
    try { return new Date(ms).toLocaleString(); } catch (e) { return String(ms); }
  }

  function fmtRelative(ms) {
    if (!ms || typeof ms !== "number") return "—";
    const diff = Date.now() - ms;
    const abs = Math.abs(diff);
    const sec = Math.round(abs / 1000);
    const min = Math.round(sec / 60);
    const hr = Math.round(min / 60);
    const day = Math.round(hr / 24);
    let label;
    if (sec < 45) label = "just now";
    else if (min < 60) label = min + "m " + (diff >= 0 ? "ago" : "from now");
    else if (hr < 36) label = hr + "h " + (diff >= 0 ? "ago" : "from now");
    else label = day + "d " + (diff >= 0 ? "ago" : "from now");
    return label;
  }

  function fmtBytes(bytes) {
    const n = Number(bytes);
    if (!Number.isFinite(n) || n < 0) return "—";
    if (n < 1024) return n + " B";
    const units = ["KB", "MB", "GB", "TB"];
    let v = n / 1024;
    let i = 0;
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i += 1; }
    return (v >= 10 ? v.toFixed(0) : v.toFixed(1)) + " " + units[i];
  }

  function fmtNumber(n) {
    if (n === null || n === undefined || n === "") return "—";
    const num = Number(n);
    if (!Number.isFinite(num)) return String(n);
    return num.toLocaleString();
  }

  function fmtDuration(ms) {
    const n = Number(ms);
    if (!Number.isFinite(n) || n < 0) return "—";
    if (n < 1000) return Math.round(n) + "ms";
    if (n < 60000) return (n / 1000).toFixed(1) + "s";
    const m = Math.floor(n / 60000);
    const s = Math.round((n % 60000) / 1000);
    return m + "m " + s + "s";
  }

  function shortText(text, max) {
    const s = String(text || "").trim().replace(/\s+/g, " ");
    if (!max || s.length <= max) return s;
    return s.slice(0, Math.max(0, max - 1)) + "…";
  }

  function approvalPreviewText(preview) {
    if (preview === null || preview === undefined || preview === "") return "";
    if (typeof preview === "string") return preview;
    if (typeof preview !== "object") return String(preview);
    let kind = "";
    let data = preview;
    if (typeof preview.kind === "string") kind = preview.kind;
    else if (typeof preview.type === "string") kind = preview.type;
    else {
      const keys = Object.keys(preview);
      if (keys.length === 1) {
        const only = keys[0];
        if (["Diff", "diff", "Command", "command", "Body", "body"].indexOf(only) !== -1) {
          kind = only;
          if (preview[only] && typeof preview[only] === "object") data = preview[only];
        }
      }
    }
    const lower = String(kind || "").toLowerCase();
    const pick = function (key) {
      if (data && data[key] !== undefined && data[key] !== null) return data[key];
      if (preview[key] !== undefined && preview[key] !== null) return preview[key];
      return undefined;
    };
    if (lower === "diff") {
      const path = pick("path");
      const before = pick("before");
      const after = pick("after");
      const lines = [];
      if (path !== undefined) lines.push(String(path));
      lines.push("--- before");
      lines.push(before === undefined ? "" : String(before));
      lines.push("+++ after");
      lines.push(after === undefined ? "" : String(after));
      return lines.join("\n");
    }
    if (lower === "command") {
      const program = pick("program");
      const args = pick("args");
      const cwd = pick("cwd");
      const parts = [];
      if (cwd !== undefined && String(cwd)) parts.push(String(cwd));
      const call = [program === undefined ? "" : String(program)].concat(Array.isArray(args) ? args.map(String) : []).join(" ").trim();
      parts.push("$ " + call);
      return parts.join("\n");
    }
    if (lower === "body") {
      const title = pick("title");
      const text = pick("text");
      const parts = [];
      if (title !== undefined && String(title)) {
        parts.push(String(title));
        parts.push("");
      }
      parts.push(text === undefined ? "" : String(text));
      return parts.join("\n");
    }
    try {
      return JSON.stringify(preview, null, 2);
    } catch (err) {
      return String(preview);
    }
  }

  function capText(text, max) {
    const s = String(text === null || text === undefined ? "" : text);
    if (!max || s.length <= max) return s;
    return s.slice(0, max) + "…";
  }

  function escPre(text) {
    return String(text == null ? "" : text);
  }

  function ensureRoot(id, className) {
    let node = document.getElementById(id);
    if (node) return node;
    node = document.createElement("div");
    node.id = id;
    if (className) node.className = className;
    document.body.appendChild(node);
    return node;
  }

  function toast(message, opts) {
    opts = opts || {};
    const root = ensureRoot("toast-root", "toast-root");
    const item = makeNode("div", "toast " + (opts.kind ? "is-" + opts.kind : ""));
    item.textContent = String(message || "");
    root.appendChild(item);
    const ms = typeof opts.ms === "number" ? opts.ms : 2600;
    setTimeout(function () { item.classList.add("is-leaving"); }, Math.max(0, ms - 180));
    setTimeout(function () { if (item.parentNode) item.parentNode.removeChild(item); }, ms);
  }

  let activeModalKeyHandler = null;
  function closeModal() {
    const root = document.getElementById("modal-root");
    if (activeModalKeyHandler) {
      document.removeEventListener("keydown", activeModalKeyHandler);
      activeModalKeyHandler = null;
    }
    if (!root) return;
    root.textContent = "";
    root.classList.remove("is-open");
  }

  function openModal(opts) {
    opts = opts || {};
    const root = ensureRoot("modal-root", "modal-root");
    root.textContent = "";
    root.classList.add("is-open");
    const backdrop = makeNode("div", "modal-backdrop");
    const modal = makeNode("div", "modal " + (opts.wide ? "modal-wide" : ""));
    const head = makeNode("div", "modal-head");
    const headText = makeNode("div", "modal-head-text");
    headText.appendChild(makeNode("div", "modal-title", opts.title || ""));
    if (opts.sub) headText.appendChild(makeNode("div", "modal-sub", opts.sub));
    head.appendChild(headText);
    const closeBtn = makeNode("button", "modal-close");
    closeBtn.type = "button";
    closeBtn.title = "Close";
    closeBtn.appendChild(icon("x", 14));
    head.appendChild(closeBtn);
    modal.appendChild(head);
    const body = makeNode("div", "modal-body");
    modal.appendChild(body);

    let closed = false;
    function onKey(ev) { if (ev.key === "Escape") doClose(); }
    function doClose() {
      if (closed) return;
      closed = true;
      if (activeModalKeyHandler === onKey) {
        document.removeEventListener("keydown", onKey);
        activeModalKeyHandler = null;
      } else {
        document.removeEventListener("keydown", onKey);
      }
      closeModal();
    }

    closeBtn.addEventListener("click", doClose);
    backdrop.addEventListener("click", function (e) { if (e.target === backdrop) doClose(); });

    if (typeof opts.render === "function") opts.render(body, doClose);
    else if (opts.content) body.appendChild(opts.content);
    else if (opts.text) body.appendChild(makeNode("div", "modal-text", opts.text));

    if (Array.isArray(opts.actions) && opts.actions.length) {
      const foot = makeNode("div", "modal-foot");
      opts.actions.forEach(function (action) {
        const btn = makeNode("button", "btn " + (action.primary ? "btn-primary" : "btn-secondary"));
        btn.type = "button";
        btn.textContent = action.label || "OK";
        if (action.danger) btn.classList.add("btn-danger");
        btn.addEventListener("click", function () {
          if (typeof action.onClick === "function") action.onClick(doClose);
          else doClose();
        });
        foot.appendChild(btn);
      });
      modal.appendChild(foot);
    }

    backdrop.appendChild(modal);
    root.appendChild(backdrop);
    if (activeModalKeyHandler) document.removeEventListener("keydown", activeModalKeyHandler);
    activeModalKeyHandler = onKey;
    document.addEventListener("keydown", onKey);
    return { close: doClose, body: body };
  }

  function confirmDialog(opts) {
    opts = opts || {};
    return new Promise(function (resolve) {
      openModal({
        title: opts.title || "Confirm",
        sub: opts.sub || "",
        text: opts.text || "",
        actions: [
          { label: opts.cancelLabel || "Cancel", onClick: function (close) { close(); resolve(false); } },
          { label: opts.confirmLabel || "Confirm", primary: true, danger: !!opts.danger, onClick: function (close) { close(); resolve(true); } }
        ]
      });
    });
  }

  async function copyText(text) {
    const value = String(text == null ? "" : text);
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(value);
        toast("Copied", { kind: "ok" });
        return true;
      }
    } catch (e) { /* fallback */ }
    try {
      const ta = document.createElement("textarea");
      ta.value = value;
      ta.setAttribute("readonly", "readonly");
      ta.style.position = "fixed";
      ta.style.left = "-9999px";
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      document.body.removeChild(ta);
      toast("Copied", { kind: "ok" });
      return true;
    } catch (e) {
      toast("Copy failed", { kind: "error" });
      return false;
    }
  }

  function viewHead(iconName, title, sub) {
    const frag = document.createDocumentFragment();
    const head = makeNode("div", "view-head");
    const ic = icon(iconName, 18);
    ic.classList.add("view-icon");
    head.appendChild(ic);
    head.appendChild(makeNode("h1", "view-title", title));
    frag.appendChild(head);
    if (sub) frag.appendChild(makeNode("p", "view-sub", sub));
    return frag;
  }

  function sectionBlock(title, content) {
    const frag = document.createDocumentFragment();
    frag.appendChild(makeNode("h2", "view-section-title", title));
    if (Array.isArray(content)) {
      if (!content.length) frag.appendChild(makeNode("p", "view-section-empty", "None."));
      else {
        const list = makeNode("div", "list-rows");
        content.forEach(function (row) { list.appendChild(row); });
        frag.appendChild(list);
      }
    } else if (content instanceof Node) {
      frag.appendChild(content);
    } else if (content !== null && content !== undefined) {
      frag.appendChild(makeNode("p", "view-section-empty", String(content)));
    }
    return frag;
  }

  function listRow(opts) {
    opts = opts || {};
    const row = makeNode(opts.onClick ? "button" : "div", "list-row" + (opts.onClick ? " list-row-click" : ""));
    if (opts.onClick) row.type = "button";
    if (opts.icon) {
      const ic = icon(opts.icon, 15);
      ic.classList.add("row-icon");
      row.appendChild(ic);
    }
    const main = makeNode("div", "row-main");
    main.appendChild(makeNode("span", "row-label", opts.label || ""));
    if (opts.desc) main.appendChild(makeNode("span", "row-desc", opts.desc));
    row.appendChild(main);
    if (opts.value !== undefined && opts.value !== null && opts.value !== "") {
      row.appendChild(makeNode("span", "row-value", String(opts.value)));
    }
    if (opts.pill) {
      row.appendChild(makeNode("span", "pill" + (opts.pillOn ? " is-on" : "") + (opts.pillKind ? " pill-" + opts.pillKind : ""), opts.pill));
    }
    if (opts.action) row.appendChild(opts.action);
    if (opts.title) row.title = opts.title;
    if (opts.onClick) row.addEventListener("click", opts.onClick);
    return row;
  }

  function emptyState(iconName, title, desc) {
    const box = makeNode("div", "empty-state");
    const ic = icon(iconName, 22);
    ic.classList.add("empty-icon");
    box.appendChild(ic);
    box.appendChild(makeNode("div", "empty-title", title));
    if (desc) box.appendChild(makeNode("div", "empty-desc", desc));
    return box;
  }

  function loadingState(text) {
    return makeNode("div", "view-loading", text || "Loading…");
  }

  function errorState(text) {
    return makeNode("p", "view-error", text || "Something went wrong.");
  }

  function button(label, opts) {
    opts = opts || {};
    const btn = makeNode("button", "btn " + (opts.primary ? "btn-primary" : "btn-secondary") + (opts.small ? " btn-small" : "") + (opts.danger ? " btn-danger" : ""));
    btn.type = opts.type || "button";
    if (opts.icon) { btn.appendChild(icon(opts.icon, opts.small ? 12 : 14)); }
    btn.appendChild(makeNode("span", null, label));
    if (opts.onClick) btn.addEventListener("click", opts.onClick);
    if (opts.disabled) btn.disabled = true;
    if (opts.title) btn.title = opts.title;
    return btn;
  }

  function field(opts) {
    opts = opts || {};
    const wrap = makeNode("label", "field");
    if (opts.label) wrap.appendChild(makeNode("span", "field-label", opts.label));
    let input;
    if (opts.kind === "textarea") {
      input = document.createElement("textarea");
      input.className = "input textarea";
      if (opts.rows) input.rows = opts.rows;
    } else if (opts.kind === "select") {
      input = document.createElement("select");
      input.className = "input select";
      (opts.options || []).forEach(function (opt) {
        const o = document.createElement("option");
        o.value = opt.value;
        o.textContent = opt.label;
        if (opt.value === opts.value) o.selected = true;
        input.appendChild(o);
      });
    } else {
      input = document.createElement("input");
      input.className = "input";
      input.type = opts.type || "text";
    }
    if (opts.placeholder) input.placeholder = opts.placeholder;
    if (opts.value !== undefined && opts.kind !== "select") input.value = String(opts.value == null ? "" : opts.value);
    if (opts.disabled) input.disabled = true;
    if (opts.name) input.name = opts.name;
    if (opts.mono) input.classList.add("mono");
    if (opts.onInput) input.addEventListener("input", function (e) { opts.onInput(e.target.value, e); });
    if (opts.onChange) input.addEventListener("change", function (e) { opts.onChange(e.target.value, e); });
    wrap.appendChild(input);
    if (opts.hint) wrap.appendChild(makeNode("span", "field-hint", opts.hint));
    return { wrap: wrap, input: input, get value() { return input.value; }, set value(v) { input.value = v; } };
  }

  function toggle(opts) {
    opts = opts || {};
    const wrap = makeNode("label", "toggle-row");
    const left = makeNode("div", "toggle-copy");
    left.appendChild(makeNode("span", "toggle-label", opts.label || ""));
    if (opts.desc) left.appendChild(makeNode("span", "toggle-desc", opts.desc));
    const input = document.createElement("input");
    input.type = "checkbox";
    input.className = "toggle-input";
    input.checked = !!opts.checked;
    if (opts.disabled) input.disabled = true;
    input.addEventListener("change", function () { if (opts.onChange) opts.onChange(input.checked); });
    const ui = makeNode("span", "toggle-ui");
    wrap.appendChild(left);
    wrap.appendChild(input);
    wrap.appendChild(ui);
    return { wrap: wrap, input: input, get checked() { return input.checked; }, set checked(v) { input.checked = !!v; } };
  }

  function tabs(items, active, onSelect) {
    const nav = makeNode("div", "tabs");
    items.forEach(function (item) {
      const btn = makeNode("button", "tab" + (item.id === active ? " is-active" : ""));
      btn.type = "button";
      btn.textContent = item.label;
      if (item.icon) { btn.textContent = ""; btn.appendChild(icon(item.icon, 13)); btn.appendChild(makeNode("span", null, item.label)); }
      btn.addEventListener("click", function () { onSelect(item.id); });
      nav.appendChild(btn);
    });
    return nav;
  }

  function pill(text, kind) {
    return makeNode("span", "pill " + (kind === "on" ? "is-on" : kind ? "pill-" + kind : ""), text);
  }

  function toolbar(children) {
    const bar = makeNode("div", "view-toolbar");
    appendChildren(bar, children);
    return bar;
  }

  function card(title, bodyContent, opts) {
    opts = opts || {};
    const c = makeNode("div", "card");
    if (title) c.appendChild(makeNode("div", "card-title", title));
    if (opts.sub) c.appendChild(makeNode("div", "card-sub", opts.sub));
    const body = makeNode("div", "card-body");
    if (typeof bodyContent === "string") body.textContent = bodyContent;
    else appendChildren(body, bodyContent);
    c.appendChild(body);
    return c;
  }

  function codeBlock(text, opts) {
    opts = opts || {};
    const pre = makeNode("pre", "code-block" + (opts.mono ? " mono" : ""));
    pre.textContent = String(text == null ? "" : text);
    return pre;
  }

  function kvRow(key, value, opts) {
    opts = opts || {};
    const row = makeNode("div", "kv-row");
    row.appendChild(makeNode("span", "kv-key", key));
    const val = makeNode("span", "kv-val", value == null || value === "" ? "—" : String(value));
    if (opts.mono) val.classList.add("mono");
    row.appendChild(val);
    return row;
  }

  function splitPath(path) {
    const s = String(path || "");
    const idx = Math.max(s.lastIndexOf("/"), s.lastIndexOf("\\"));
    if (idx < 0) return { name: s, dir: "" };
    return { name: s.slice(idx + 1) || s, dir: s.slice(0, idx) };
  }

  function badge(text, kind) {
    return makeNode("span", "badge " + (kind ? "badge-" + kind : ""), text);
  }

  function banner(kind, title, text) {
    const box = makeNode("div", "banner banner-" + (kind || "info"));
    if (title) box.appendChild(makeNode("div", "banner-title", title));
    if (text) box.appendChild(makeNode("div", "banner-text", text));
    return box;
  }

  window.VKKit = {
    ICON_SET: ICON_SET,
    icon: icon,
    hydrateIcons: hydrateIcons,
    makeNode: makeNode,
    h: h,
    clear: clear,
    fmtTime: fmtTime,
    fmtRelative: fmtRelative,
    fmtBytes: fmtBytes,
    fmtNumber: fmtNumber,
    fmtDuration: fmtDuration,
    shortText: shortText,
    approvalPreviewText: approvalPreviewText,
    capText: capText,
    toast: toast,
    openModal: openModal,
    closeModal: closeModal,
    confirmDialog: confirmDialog,
    copyText: copyText,
    viewHead: viewHead,
    sectionBlock: sectionBlock,
    listRow: listRow,
    emptyState: emptyState,
    loadingState: loadingState,
    errorState: errorState,
    button: button,
    field: field,
    toggle: toggle,
    tabs: tabs,
    pill: pill,
    toolbar: toolbar,
    card: card,
    codeBlock: codeBlock,
    kvRow: kvRow,
    splitPath: splitPath,
    badge: badge,
    banner: banner
  };
})();
