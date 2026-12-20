//! Embedded zero-dependency dark Web UI served at `GET /` and `GET /web`.

/// Self-contained single-page dark V3 Web App matching VIKRAM-OS's OpenCode-inspired theme.
pub const INDEX_HTML: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>VIKRAM-OS</title>
<style>
  :root {
    --bg-base: #080808;
    --bg-panel: #141414;
    --bg-element: #202020;
    --bg-raised: #303030;
    --border: #484848;
    --border-active: #606060;
    --primary: #7699fe;
    --secondary: #a383e2;
    --accent: #9ee77a;
    --warning: #f5a742;
    --error: #ef6c6c;
    --text: #ffffff;
    --text-muted: #808080;
    --focused-bg: #23344b;
    --plasma-bg: #181518;
    --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace;
    --font-sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  }
  * { box-sizing: border-box; }
  html, body {
    margin: 0;
    padding: 0;
    height: 100%;
    background: var(--bg-base);
    color: var(--text);
    font-family: var(--font-sans);
    font-size: 14px;
    line-height: 1.5;
  }
  button, input, select, textarea {
    font: inherit;
    color: var(--text);
  }
  .app {
    display: flex;
    flex-direction: column;
    height: 100vh;
    overflow: hidden;
  }
  .topbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 16px;
    background: var(--bg-panel);
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }
  .brand-group {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
  }
  .brand {
    font-family: var(--font-mono);
    font-weight: 700;
    letter-spacing: 0.12em;
    font-size: 14px;
    color: var(--text);
    white-space: nowrap;
  }
  .conn-badge {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--bg-element);
    border: 1px solid var(--border);
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    white-space: nowrap;
  }
  .conn-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--text-muted);
  }
  .conn-badge.live .conn-dot { background: var(--accent); }
  .conn-badge.live { color: var(--accent); }
  .conn-badge.error .conn-dot { background: var(--error); }
  .conn-badge.error { color: var(--error); }
  .conn-badge.warn .conn-dot { background: var(--warning); }
  .conn-badge.warn { color: var(--warning); }

  .status-pill {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 3px 8px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .session-controls, .auth-controls {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  select, .btn {
    background: var(--bg-element);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 6px 10px;
    font-size: 13px;
    cursor: pointer;
    transition: border-color 0.15s, background 0.15s;
  }
  select {
    min-width: 200px;
    max-width: 320px;
    font-family: var(--font-mono);
    font-size: 12px;
  }
  select:focus, .btn:hover, textarea:focus, input:focus {
    outline: none;
    border-color: var(--border-active);
  }
  .btn:hover { background: var(--bg-raised); }
  .btn-sm {
    padding: 3px 8px;
    font-size: 11px;
    font-family: var(--font-mono);
  }
  .btn-primary {
    background: var(--focused-bg);
    border-color: var(--primary);
    color: var(--primary);
  }
  .btn-primary:hover { background: #2c4363; }
  .btn-accent {
    border-color: var(--accent);
    color: var(--accent);
  }
  .btn-warn {
    border-color: var(--warning);
    color: var(--warning);
  }
  .btn-danger {
    border-color: var(--error);
    color: var(--error);
  }

  .token-popover {
    display: none;
    align-items: center;
    gap: 8px;
    padding: 8px 16px;
    background: var(--bg-panel);
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }
  .token-popover.open { display: flex; }
  .token-popover input {
    flex: 1;
    max-width: 360px;
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 6px 10px;
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .token-hint {
    font-size: 12px;
    color: var(--text-muted);
  }

  .nav-tabs {
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 6px 16px;
    background: var(--bg-panel);
    border-bottom: 1px solid var(--border);
    overflow-x: auto;
    flex-shrink: 0;
  }
  .nav-tab {
    background: transparent;
    border: 1px solid transparent;
    border-radius: 6px;
    padding: 5px 11px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--text-muted);
    cursor: pointer;
    white-space: nowrap;
    transition: background 0.15s, color 0.15s, border-color 0.15s;
  }
  .nav-tab:hover {
    background: var(--bg-element);
    color: var(--text);
  }
  .nav-tab.active {
    background: var(--focused-bg);
    border-color: var(--primary);
    color: var(--primary);
  }

  .workspace {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 300px;
    flex: 1;
    min-height: 0;
  }
  .main-pane {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    border-right: 1px solid var(--border);
  }
  .tab-view {
    display: none;
    flex-direction: column;
    flex: 1;
    min-height: 0;
  }
  .tab-view.active {
    display: flex;
  }

  .transcript {
    flex: 1;
    overflow-y: auto;
    padding: 18px 22px;
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .empty-state {
    margin: auto;
    max-width: 480px;
    text-align: center;
    padding: 24px;
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-radius: 10px;
  }
  .empty-state h2 {
    margin: 0 0 6px;
    font-family: var(--font-mono);
    letter-spacing: 0.1em;
    font-size: 16px;
  }
  .empty-state p {
    margin: 0;
    color: var(--text-muted);
    font-size: 13px;
  }

  .msg-user {
    align-self: flex-end;
    max-width: 80%;
    background: var(--focused-bg);
    border: 1px solid var(--primary);
    border-radius: 8px;
    padding: 10px 14px;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .msg-assistant {
    background: var(--bg-panel);
    border-left: 3px solid var(--primary);
    border-radius: 0 8px 8px 0;
    padding: 10px 14px;
    word-break: break-word;
  }
  .msg-meta {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    margin-bottom: 4px;
  }
  .msg-error {
    background: #271515;
    border: 1px solid var(--error);
    border-radius: 8px;
    padding: 10px 14px;
    color: var(--error);
    font-family: var(--font-mono);
    font-size: 12px;
    white-space: pre-wrap;
  }
  .msg-notice {
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 6px 10px;
    color: var(--text-muted);
    font-family: var(--font-mono);
    font-size: 11px;
  }

  /* Markdown rendering in chat */
  .md-body > *:first-child { margin-top: 0; }
  .md-body > *:last-child { margin-bottom: 0; }
  .md-body p { margin: 0 0 8px; }
  .md-body h1, .md-body h2, .md-body h3, .md-body h4 {
    margin: 12px 0 6px;
    font-family: var(--font-mono);
    color: var(--text);
    line-height: 1.3;
  }
  .md-body h1 { font-size: 17px; border-bottom: 1px solid var(--border); padding-bottom: 4px; }
  .md-body h2 { font-size: 15px; }
  .md-body h3 { font-size: 14px; color: var(--primary); }
  .md-body h4 { font-size: 13px; color: var(--secondary); }
  .md-body ul, .md-body ol {
    margin: 4px 0 8px;
    padding-left: 22px;
  }
  .md-body li { margin: 2px 0; }
  .md-body blockquote {
    margin: 6px 0;
    padding: 4px 10px;
    border-left: 3px solid var(--secondary);
    background: var(--bg-element);
    color: var(--text-muted);
    border-radius: 0 4px 4px 0;
  }
  .md-body hr {
    border: none;
    border-top: 1px solid var(--border);
    margin: 10px 0;
  }
  .md-body a {
    color: var(--primary);
    text-decoration: underline;
  }
  .md-inline-code {
    font-family: var(--font-mono);
    font-size: 12px;
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 1px 5px;
    color: var(--accent);
  }
  .md-code-wrap {
    margin: 8px 0;
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    overflow: hidden;
  }
  .md-code-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 4px 10px;
    background: var(--bg-element);
    border-bottom: 1px solid var(--border);
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
  }
  .md-code {
    margin: 0;
    padding: 10px 12px;
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 1.45;
    overflow-x: auto;
    white-space: pre;
    color: var(--text);
  }
  .md-table {
    border-collapse: collapse;
    margin: 8px 0;
    font-size: 12px;
    width: 100%;
  }
  .md-table th, .md-table td {
    border: 1px solid var(--border);
    padding: 5px 8px;
    text-align: left;
  }
  .md-table th {
    background: var(--bg-element);
    font-family: var(--font-mono);
  }

  details.thinking-block {
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-left: 3px solid var(--secondary);
    border-radius: 6px;
    padding: 6px 10px;
  }
  details.thinking-block summary {
    cursor: pointer;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--secondary);
    user-select: none;
  }
  .thinking-body {
    margin-top: 8px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--text-muted);
    white-space: pre-wrap;
    word-break: break-word;
  }

  .tool-card {
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 8px 12px;
  }
  .tool-card.running { border-left: 3px solid var(--warning); }
  .tool-card.ok { border-left: 3px solid var(--accent); }
  .tool-card.failed { border-left: 3px solid var(--error); }
  .tool-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .tool-title {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .tool-label { font-weight: 600; color: var(--text); }
  .tool-name { color: var(--text-muted); }
  .tool-summary {
    color: var(--primary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .tool-status {
    font-size: 11px;
    color: var(--text-muted);
    flex-shrink: 0;
  }
  .tool-details summary {
    margin-top: 6px;
    cursor: pointer;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    user-select: none;
  }
  .tool-pre {
    margin: 6px 0 0;
    padding: 8px;
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text);
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 240px;
    overflow-y: auto;
  }

  .interactive-bar {
    display: none;
    flex-direction: column;
    gap: 8px;
    margin: 0 16px 10px;
    padding: 12px 14px;
    background: var(--bg-panel);
    border: 1px solid var(--warning);
    border-radius: 8px;
  }
  .interactive-bar.open { display: flex; }
  .interactive-bar.ask-box { border-color: var(--primary); }
  .interactive-title {
    font-family: var(--font-mono);
    font-size: 12px;
    font-weight: 600;
    color: var(--warning);
  }
  .ask-box .interactive-title { color: var(--primary); }
  .interactive-preview {
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--text);
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 8px;
    white-space: pre-wrap;
    max-height: 140px;
    overflow-y: auto;
  }
  .interactive-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    align-items: center;
  }
  .ask-input-row {
    display: flex;
    gap: 8px;
  }
  .ask-input-row input {
    flex: 1;
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 6px 10px;
    font-size: 13px;
  }

  .composer {
    padding: 12px 16px;
    background: var(--bg-panel);
    border-top: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .composer-row {
    display: flex;
    gap: 8px;
    align-items: flex-end;
  }
  .composer textarea {
    flex: 1;
    min-height: 46px;
    max-height: 180px;
    resize: vertical;
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 10px 12px;
    line-height: 1.45;
  }
  .composer-footer {
    display: flex;
    justify-content: space-between;
    align-items: center;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
  }

  /* Dashboard / V3 Tab Views */
  .panel-scroll {
    flex: 1;
    overflow-y: auto;
    padding: 18px 22px;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }
  .panel-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }
  .panel-title {
    margin: 0;
    font-family: var(--font-mono);
    font-size: 15px;
    letter-spacing: 0.06em;
  }
  .panel-controls {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .search-input {
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 5px 10px;
    font-family: var(--font-mono);
    font-size: 12px;
    min-width: 200px;
  }
  .section-block {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .section-title {
    margin: 0;
    font-family: var(--font-mono);
    font-size: 12px;
    font-weight: 700;
    letter-spacing: 0.08em;
    color: var(--text-muted);
    text-transform: uppercase;
  }
  .card-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(280px, 1fr));
    gap: 10px;
  }
  .data-card {
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 12px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .data-card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .data-card-title {
    font-family: var(--font-mono);
    font-weight: 600;
    font-size: 13px;
    color: var(--text);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .badge {
    font-family: var(--font-mono);
    font-size: 10px;
    padding: 2px 6px;
    border-radius: 4px;
    border: 1px solid var(--border);
    background: var(--bg-element);
    color: var(--text-muted);
    flex-shrink: 0;
  }
  .badge.ok { border-color: var(--accent); color: var(--accent); }
  .badge.warn { border-color: var(--warning); color: var(--warning); }
  .badge.err { border-color: var(--error); color: var(--error); }
  .badge.primary { border-color: var(--primary); color: var(--primary); }
  .data-card-meta {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    word-break: break-word;
  }
  .data-card-body {
    font-size: 12px;
    color: var(--text);
    white-space: pre-wrap;
    word-break: break-word;
  }
  .stat-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(170px, 1fr));
    gap: 10px;
  }
  .stat-card {
    background: var(--bg-panel);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 12px 14px;
  }
  .stat-label {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    text-transform: uppercase;
  }
  .stat-value {
    font-family: var(--font-mono);
    font-size: 22px;
    font-weight: 700;
    color: var(--primary);
    margin-top: 4px;
  }
  .progress-track {
    width: 100%;
    height: 10px;
    background: var(--bg-element);
    border: 1px solid var(--border);
    border-radius: 999px;
    overflow: hidden;
  }
  .progress-fill {
    height: 100%;
    background: linear-gradient(90deg, var(--primary), var(--accent));
    transition: width 0.25s ease;
  }
  .panel-empty {
    background: var(--bg-panel);
    border: 1px dashed var(--border);
    border-radius: 8px;
    padding: 16px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--text-muted);
  }
  .panel-error {
    background: #271515;
    border: 1px solid var(--error);
    border-radius: 8px;
    padding: 12px 14px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--error);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }

  /* Right-side live activity sidebar */
  .sidebar {
    background: var(--bg-panel);
    display: flex;
    flex-direction: column;
    gap: 14px;
    padding: 14px;
    overflow-y: auto;
    min-height: 0;
  }
  .side-section {
    background: var(--bg-base);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 10px 12px;
  }
  .side-section.hidden {
    display: none;
  }
  .side-heading {
    font-family: var(--font-mono);
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.1em;
    color: var(--text-muted);
    margin: 0 0 8px;
  }
  .entity-list {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .entity-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-family: var(--font-mono);
    font-size: 12px;
    padding: 4px 6px;
    border-radius: 5px;
    background: var(--bg-panel);
  }
  .entity-name-wrap {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .entity-spinner {
    display: inline-block;
    width: 12px;
    text-align: center;
    color: var(--warning);
    flex-shrink: 0;
  }
  .entity-name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .entity-task {
    font-size: 11px;
    color: var(--text-muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    max-width: 110px;
  }
  .plasma-bar {
    display: inline-flex;
    align-items: center;
    gap: 1px;
    padding: 2px 3px;
    background: var(--plasma-bg);
    border-radius: 3px;
    flex-shrink: 0;
  }
  .plasma-cell {
    width: 5px;
    height: 10px;
    border-radius: 1px;
    display: inline-block;
  }

  .viewport-box {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .viewport-meta {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
    word-break: break-word;
  }
  .viewport-title {
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--text);
    font-weight: 600;
  }
  #viewport-canvas {
    display: none;
    width: 100%;
    height: auto;
    border-radius: 6px;
    border: 1px solid var(--border);
    background: #000000;
    image-rendering: pixelated;
  }

  @media (max-width: 900px) {
    .workspace {
      grid-template-columns: 1fr;
    }
    .sidebar {
      border-top: 1px solid var(--border);
      max-height: 260px;
    }
    .topbar {
      flex-wrap: wrap;
    }
    .status-pill {
      display: none;
    }
  }
</style>
</head>
<body>
<div class="app">
  <header class="topbar">
    <div class="brand-group">
      <span class="brand">VIKRAM-OS</span>
      <span id="conn-badge" class="conn-badge"><span class="conn-dot"></span><span id="conn-text">connecting</span></span>
      <span id="status-pill" class="status-pill">status: -</span>
    </div>
    <div class="session-controls">
      <select id="session-select" aria-label="Session"></select>
      <button id="new-session-btn" class="btn btn-primary" type="button">+ New Session</button>
      <button id="refresh-sessions-btn" class="btn" type="button" title="Refresh sessions">&#x21bb;</button>
    </div>
    <div class="auth-controls">
      <button id="token-toggle-btn" class="btn" type="button">Bearer Token</button>
    </div>
  </header>

  <div id="token-popover" class="token-popover">
    <input id="token-input" type="password" placeholder="Optional Bearer token (stored in sessionStorage)" autocomplete="off">
    <button id="token-save-btn" class="btn btn-primary" type="button">Save Token</button>
    <button id="token-clear-btn" class="btn" type="button">Clear</button>
    <span class="token-hint">Sent via Authorization header only (never URL query).</span>
  </div>

  <nav class="nav-tabs" aria-label="Primary navigation">
    <button class="nav-tab active" type="button" data-tab="chat">Chat</button>
    <button class="nav-tab" type="button" data-tab="agents-bots">Agents &amp; Bots</button>
    <button class="nav-tab" type="button" data-tab="hives">Hives</button>
    <button class="nav-tab" type="button" data-tab="cron">Cron</button>
    <button class="nav-tab" type="button" data-tab="memory-tasks">Memory &amp; Tasks</button>
    <button class="nav-tab" type="button" data-tab="dreamer">Dreamer</button>
    <button class="nav-tab" type="button" data-tab="skills-tools">Skills &amp; Tools</button>
    <button class="nav-tab" type="button" data-tab="mcp-pool">MCP Pool</button>
  </nav>

  <div class="workspace">
    <main class="main-pane">
      <!-- Chat View -->
      <section id="view-chat" class="tab-view active">
        <div id="transcript" class="transcript">
          <div class="empty-state">
            <h2>VIKRAM-OS</h2>
            <p>Select a session or send a prompt below to stream live kernel events.</p>
          </div>
        </div>

        <div id="approval-bar" class="interactive-bar" role="region" aria-label="Approval requested">
          <div class="interactive-title" id="approval-title">Tool Approval Requested</div>
          <div class="interactive-preview" id="approval-preview"></div>
          <div class="interactive-actions">
            <button class="btn btn-accent" type="button" data-decision="allow_once">Allow once</button>
            <button class="btn btn-primary" type="button" data-decision="allow_session">Allow session</button>
            <button class="btn btn-warn" type="button" data-decision="allow_always">Always allow</button>
            <button class="btn btn-danger" type="button" data-decision="deny">Deny</button>
          </div>
        </div>

        <div id="ask-user-box" class="interactive-bar ask-box" role="region" aria-label="Question from agent">
          <div class="interactive-title" id="ask-question">Input Requested</div>
          <div class="interactive-actions" id="ask-choices"></div>
          <div class="ask-input-row">
            <input id="ask-answer-input" type="text" placeholder="Type an answer...">
            <button id="ask-send-btn" class="btn btn-primary" type="button">Send Answer</button>
          </div>
        </div>

        <div class="composer">
          <div class="composer-row">
            <textarea id="prompt-input" placeholder="Ask VIKRAM-OS... (Enter to send, Shift+Enter for newline)"></textarea>
            <button id="send-btn" class="btn btn-primary" type="button">Send</button>
            <button id="stop-btn" class="btn btn-danger" type="button">Stop</button>
          </div>
          <div class="composer-footer">
            <span id="session-label">session: -</span>
            <span id="turn-status">idle</span>
          </div>
        </div>
      </section>

      <!-- Agents & Bots View -->
      <section id="view-agents-bots" class="tab-view">
        <div id="agents-bots-content" class="panel-scroll"></div>
      </section>

      <!-- Hives View -->
      <section id="view-hives" class="tab-view">
        <div id="hives-content" class="panel-scroll"></div>
      </section>

      <!-- Cron View -->
      <section id="view-cron" class="tab-view">
        <div id="cron-content" class="panel-scroll"></div>
      </section>

      <!-- Memory & Tasks View -->
      <section id="view-memory-tasks" class="tab-view">
        <div id="memory-tasks-content" class="panel-scroll"></div>
      </section>

      <!-- Dreamer View -->
      <section id="view-dreamer" class="tab-view">
        <div id="dreamer-content" class="panel-scroll"></div>
      </section>

      <!-- Skills & Tools View -->
      <section id="view-skills-tools" class="tab-view">
        <div id="skills-tools-content" class="panel-scroll"></div>
      </section>

      <!-- MCP Pool View -->
      <section id="view-mcp-pool" class="tab-view">
        <div id="mcp-pool-content" class="panel-scroll"></div>
      </section>
    </main>

    <aside class="sidebar">
      <section id="agents-section" class="side-section hidden">
        <h3 class="side-heading">AGENTS</h3>
        <div id="agents-list" class="entity-list"></div>
      </section>

      <section id="bots-section" class="side-section hidden">
        <h3 class="side-heading">BOTS</h3>
        <div id="bots-list" class="entity-list"></div>
      </section>

      <section id="hives-section" class="side-section hidden">
        <h3 class="side-heading">HIVES</h3>
        <div id="hives-list" class="entity-list"></div>
      </section>

      <section class="side-section">
        <h3 class="side-heading">LIVE VIEWPORT</h3>
        <div id="viewport-box" class="viewport-box">
          <div id="viewport-title" class="viewport-title">No active viewport</div>
          <div id="viewport-meta" class="viewport-meta">Waiting for LiveViewportUpdated...</div>
          <canvas id="viewport-canvas"></canvas>
        </div>
      </section>
    </aside>
  </div>
</div>

<script>
(() => {
  const SPINNER_FRAMES = ['\u00b7', '\u2722', '\u2733', '\u2736', '\u273b', '\u273d'];
  const PLASMA_COLORS = ['#602a0c', '#a84a12', '#e87e1c', '#ffb240', '#ffd066'];
  const PLASMA_WAVE = [0, 1, 2, 3, 4, 4, 3, 2, 1, 0];
  const ACTIVE_STATES = new Set([
    'thinking', 'planning', 'searching', 'reading', 'analyzing',
    'coding', 'working', 'executing', 'delegating', 'deploying'
  ]);
  const TOKEN_STORAGE_KEY = 'vikram_bearer_token';
  const SESSION_STORAGE_KEY = 'vikram_active_session_id';

  const TOOL_LABELS = {
    'fs.list': ['Listing', 'Listed', 'List failed', 'List aborted'],
    'fs.read': ['Reading', 'Read', 'Read failed', 'Read aborted'],
    'fs.write': ['Writing', 'Wrote', 'Write failed', 'Write aborted'],
    'fs.edit': ['Editing', 'Edited', 'Edit failed', 'Edit aborted'],
    'fs.patch': ['Patching', 'Patched', 'Patch failed', 'Patch aborted'],
    'fs.apply_patch': ['Patching', 'Patched', 'Patch failed', 'Patch aborted'],
    'fs.delete': ['Deleting', 'Deleted', 'Delete failed', 'Delete aborted'],
    'fs.move': ['Moving', 'Moved', 'Move failed', 'Move aborted'],
    'search.glob': ['Finding files', 'Found files', 'Glob failed', 'Glob aborted'],
    'search.grep': ['Searching', 'Searched', 'Search failed', 'Search aborted'],
    'shell.run': ['Running', 'Ran', 'Command failed', 'Command aborted'],
    'shell.exec': ['Running', 'Ran', 'Command failed', 'Command aborted'],
    'git.status': ['Checking git', 'Checked git', 'Git status failed', 'Git status aborted'],
    'git.diff': ['Diffing', 'Diffed', 'Git diff failed', 'Git diff aborted'],
    'git.log': ['Reading git log', 'Read git log', 'Git log failed', 'Git log aborted'],
    'tools.search': ['Discovering tools', 'Discovered tools', 'Tool search failed', 'Tool search aborted'],
    'lcm.expand': ['Expanding context', 'Expanded context', 'Expand failed', 'Expand aborted'],
    'output.read': ['Reading output', 'Read output', 'Read output failed', 'Read output aborted'],
    'plan.update': ['Updating plan', 'Updated plan', 'Plan update failed', 'Plan update aborted'],
    'code.execute': ['Executing code', 'Executed code', 'Execution failed', 'Execution aborted'],
    'memory.search': ['Recalling memory', 'Recalled memory', 'Memory search failed', 'Memory search aborted'],
    'memory.assert': ['Remembering', 'Remembered', 'Memory assert failed', 'Memory assert aborted'],
    'subagent.spawn': ['Spawning agent', 'Spawned agent', 'Agent failed', 'Agent aborted'],
    'bot.list': ['Listing bots', 'Listed bots', 'Bot list failed', 'Bot list aborted'],
    'bot.run': ['Running bot', 'Ran bot', 'Bot failed', 'Bot aborted'],
    'hive.status': ['Checking hive', 'Checked hive', 'Hive check failed', 'Hive check aborted'],
    'hive.message': ['Messaging hive', 'Messaged hive', 'Hive message failed', 'Hive message aborted'],
    'web.fetch': ['Fetching', 'Fetched', 'Fetch failed', 'Fetch aborted'],
    'web.search': ['Searching web', 'Searched web', 'Web search failed', 'Web search aborted'],
    'browser.navigate': ['Navigating browser', 'Navigated browser', 'Browser navigate failed', 'Browser navigate aborted'],
    'browser.click': ['Clicking page', 'Clicked page', 'Page click failed', 'Page click aborted'],
    'browser.type': ['Typing in page', 'Typed in page', 'Page type failed', 'Page type aborted'],
    'browser.screenshot': ['Capturing page', 'Captured page', 'Page capture failed', 'Page capture aborted']
  };

  const state = {
    activeTab: 'chat',
    sessionId: sessionStorage.getItem(SESSION_STORAGE_KEY) || ('ses-' + randomId(8)),
    epoch: 0,
    sessions: [],
    token: sessionStorage.getItem(TOKEN_STORAGE_KEY) || '',
    sseAbort: null,
    reconnectTimer: null,
    spinnerFrame: 0,
    plasmaTick: 0,
    currentThinkingEl: null,
    currentAssistantEl: null,
    currentAssistantRaw: '',
    toolCards: new Map(),
    approvalQueue: [],
    askQueue: [],
    agents: new Map(),
    bots: new Map(),
    hives: new Map(),
    skillsToolsFilter: '',
    turnActive: false
  };

  const el = {
    connBadge: document.getElementById('conn-badge'),
    connText: document.getElementById('conn-text'),
    statusPill: document.getElementById('status-pill'),
    sessionSelect: document.getElementById('session-select'),
    newSessionBtn: document.getElementById('new-session-btn'),
    refreshSessionsBtn: document.getElementById('refresh-sessions-btn'),
    tokenToggleBtn: document.getElementById('token-toggle-btn'),
    tokenPopover: document.getElementById('token-popover'),
    tokenInput: document.getElementById('token-input'),
    tokenSaveBtn: document.getElementById('token-save-btn'),
    tokenClearBtn: document.getElementById('token-clear-btn'),
    transcript: document.getElementById('transcript'),
    approvalBar: document.getElementById('approval-bar'),
    approvalTitle: document.getElementById('approval-title'),
    approvalPreview: document.getElementById('approval-preview'),
    askUserBox: document.getElementById('ask-user-box'),
    askQuestion: document.getElementById('ask-question'),
    askChoices: document.getElementById('ask-choices'),
    askAnswerInput: document.getElementById('ask-answer-input'),
    askSendBtn: document.getElementById('ask-send-btn'),
    promptInput: document.getElementById('prompt-input'),
    sendBtn: document.getElementById('send-btn'),
    stopBtn: document.getElementById('stop-btn'),
    sessionLabel: document.getElementById('session-label'),
    turnStatus: document.getElementById('turn-status'),
    agentsSection: document.getElementById('agents-section'),
    botsSection: document.getElementById('bots-section'),
    hivesSection: document.getElementById('hives-section'),
    agentsList: document.getElementById('agents-list'),
    botsList: document.getElementById('bots-list'),
    hivesList: document.getElementById('hives-list'),
    viewportTitle: document.getElementById('viewport-title'),
    viewportMeta: document.getElementById('viewport-meta'),
    viewportCanvas: document.getElementById('viewport-canvas'),
    agentsBotsContent: document.getElementById('agents-bots-content'),
    hivesContent: document.getElementById('hives-content'),
    cronContent: document.getElementById('cron-content'),
    memoryTasksContent: document.getElementById('memory-tasks-content'),
    dreamerContent: document.getElementById('dreamer-content'),
    skillsToolsContent: document.getElementById('skills-tools-content'),
    mcpPoolContent: document.getElementById('mcp-pool-content')
  };

  function randomId(len) {
    const chars = '0123456789abcdef';
    let out = '';
    for (let i = 0; i < len; i++) {
      out += chars[Math.floor(Math.random() * chars.length)];
    }
    return out;
  }

  function escapeHtml(str) {
    return String(str == null ? '' : str)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function sanitizeUrl(url) {
    const trimmed = String(url || '').trim();
    if (/^(https?:\/\/|\/)/i.test(trimmed)) return trimmed;
    return null;
  }

  function renderInlineMarkdown(text) {
    const codeSpans = [];
    let safe = String(text || '').replace(/`([^`\n]+)`/g, (_, code) => {
      const idx = codeSpans.length;
      codeSpans.push('<code class="md-inline-code">' + escapeHtml(code) + '</code>');
      return '\x00CODE' + idx + '\x00';
    });

    safe = escapeHtml(safe);

    safe = safe.replace(/\[([^\]]+)\]\(([^)]+)\)/g, (_, label, rawUrl) => {
      const href = sanitizeUrl(rawUrl.replace(/&amp;/g, '&'));
      if (!href) return label;
      return '<a href="' + escapeHtml(href) + '" target="_blank" rel="noopener noreferrer">' + label + '</a>';
    });

    safe = safe.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
    safe = safe.replace(/__([^_]+)__/g, '<strong>$1</strong>');
    safe = safe.replace(/(^|[^*])\*([^*\n]+)\*(?!\*)/g, '$1<em>$2</em>');
    safe = safe.replace(/~~([^~]+)~~/g, '<del>$1</del>');

    safe = safe.replace(/\x00CODE(\d+)\x00/g, (_, idx) => codeSpans[Number(idx)] || '');
    return safe;
  }

  function renderMarkdownBlocks(text) {
    const lines = String(text || '').replace(/\r\n/g, '\n').split('\n');
    let html = '';
    let i = 0;

    while (i < lines.length) {
      const line = lines[i];

      if (/^\s*$/.test(line)) {
        i++;
        continue;
      }

      if (/^\s*(?:---+|===+|\*\*\*+)\s*$/.test(line)) {
        html += '<hr>';
        i++;
        continue;
      }

      const heading = line.match(/^(#{1,4})\s+(.*)$/);
      if (heading) {
        const lvl = heading[1].length;
        html += '<h' + lvl + '>' + renderInlineMarkdown(heading[2]) + '</h' + lvl + '>';
        i++;
        continue;
      }

      if (line.startsWith('>')) {
        const quoteLines = [];
        while (i < lines.length && lines[i].startsWith('>')) {
          quoteLines.push(lines[i].replace(/^>\s?/, ''));
          i++;
        }
        html += '<blockquote>' + quoteLines.map(renderInlineMarkdown).join('<br>') + '</blockquote>';
        continue;
      }

      if (/^\s*[-*+]\s+/.test(line)) {
        html += '<ul>';
        while (i < lines.length && /^\s*[-*+]\s+/.test(lines[i])) {
          html += '<li>' + renderInlineMarkdown(lines[i].replace(/^\s*[-*+]\s+/, '')) + '</li>';
          i++;
        }
        html += '</ul>';
        continue;
      }

      if (/^\s*\d+\.\s+/.test(line)) {
        html += '<ol>';
        while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
          html += '<li>' + renderInlineMarkdown(lines[i].replace(/^\s*\d+\.\s+/, '')) + '</li>';
          i++;
        }
        html += '</ol>';
        continue;
      }

      if (line.includes('|') && i + 1 < lines.length && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1])) {
        const parseRow = (r) => r.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
        const headers = parseRow(line);
        i += 2;
        html += '<table class="md-table"><thead><tr>';
        for (const h of headers) html += '<th>' + renderInlineMarkdown(h) + '</th>';
        html += '</tr></thead><tbody>';
        while (i < lines.length && lines[i].includes('|') && !/^\s*$/.test(lines[i])) {
          const cells = parseRow(lines[i]);
          html += '<tr>';
          for (let c = 0; c < headers.length; c++) {
            html += '<td>' + renderInlineMarkdown(cells[c] || '') + '</td>';
          }
          html += '</tr>';
          i++;
        }
        html += '</tbody></table>';
        continue;
      }

      const para = [];
      while (
        i < lines.length &&
        !/^\s*$/.test(lines[i]) &&
        !/^(#{1,4})\s+/.test(lines[i]) &&
        !lines[i].startsWith('>') &&
        !/^\s*[-*+]\s+/.test(lines[i]) &&
        !/^\s*\d+\.\s+/.test(lines[i]) &&
        !/^\s*(?:---+|===+|\*\*\*+)\s*$/.test(lines[i])
      ) {
        para.push(lines[i]);
        i++;
      }
      html += '<p>' + para.map(renderInlineMarkdown).join('<br>') + '</p>';
    }

    return html;
  }

  function renderMarkdown(rawText) {
    const src = String(rawText || '').replace(/\r\n/g, '\n');
    const lines = src.split('\n');
    let out = '';
    let textBuf = [];
    let inFence = false;
    let fenceLang = '';
    let fenceBuf = [];

    const flushText = () => {
      if (textBuf.length > 0) {
        out += renderMarkdownBlocks(textBuf.join('\n'));
        textBuf = [];
      }
    };

    const flushFence = () => {
      const langLabel = fenceLang ? escapeHtml(fenceLang) : 'code';
      const codeEsc = escapeHtml(fenceBuf.join('\n'));
      out += '<div class="md-code-wrap">' +
        '<div class="md-code-header"><span>' + langLabel + '</span>' +
        '<button type="button" class="btn btn-sm md-copy-btn">Copy</button></div>' +
        '<pre class="md-code"><code>' + codeEsc + '</code></pre></div>';
      fenceBuf = [];
      fenceLang = '';
    };

    for (const line of lines) {
      const fenceMatch = line.match(/^```(.*)$/);
      if (fenceMatch) {
        if (!inFence) {
          flushText();
          inFence = true;
          fenceLang = (fenceMatch[1] || '').trim();
        } else {
          flushFence();
          inFence = false;
        }
      } else if (inFence) {
        fenceBuf.push(line);
      } else {
        textBuf.push(line);
      }
    }

    if (inFence) {
      flushFence();
    } else {
      flushText();
    }
    return out;
  }

  function authHeaders(extra = {}) {
    const headers = Object.assign({}, extra);
    if (state.token) {
      headers['Authorization'] = 'Bearer ' + state.token;
    }
    return headers;
  }

  async function apiGet(path) {
    const resp = await fetch(path, { headers: authHeaders() });
    if (resp.status === 401) {
      setConnectionStatus('error', 'unauthorized');
      el.tokenPopover.classList.add('open');
      const err = new Error('Unauthorized: Bearer token required');
      err.status = 401;
      throw err;
    }
    if (!resp.ok) {
      const txt = await resp.text();
      throw new Error(txt || ('HTTP ' + resp.status));
    }
    return resp.json();
  }

  function setConnectionStatus(kind, label) {
    el.connBadge.className = 'conn-badge' + (kind ? ' ' + kind : '');
    el.connText.textContent = label;
  }

  function updateTokenButton() {
    el.tokenToggleBtn.textContent = state.token ? 'Token Set' : 'Bearer Token';
    el.tokenToggleBtn.className = state.token ? 'btn btn-accent' : 'btn';
  }

  function clearEmptyState() {
    const empty = el.transcript.querySelector('.empty-state');
    if (empty) empty.remove();
  }

  function scrollTranscript() {
    el.transcript.scrollTop = el.transcript.scrollHeight;
  }

  function formatToolLabel(tool, status) {
    const idx = status === 'running' ? 0 : status === 'ok' ? 1 : status === 'aborted' ? 3 : 2;
    if (TOOL_LABELS[tool]) return TOOL_LABELS[tool][idx];
    const base = tool || 'tool';
    if (status === 'running') return 'Running ' + base;
    if (status === 'ok') return 'Ran ' + base;
    if (status === 'aborted') return base + ' aborted';
    return base + ' failed';
  }

  function isExcludedAgent(entityId, displayName) {
    const id = entityId || '';
    const name = (displayName || '').toLowerCase();
    return name === 'vikram'
      || id === 'vikram'
      || id.startsWith('tui-')
      || id.startsWith('ses-')
      || id.startsWith('run-');
  }

  function hashOffset(id) {
    let h = 2166136261;
    for (let i = 0; i < id.length; i++) {
      h ^= id.charCodeAt(i);
      h = Math.imul(h, 16777619) >>> 0;
    }
    return h % PLASMA_WAVE.length;
  }

  function renderSidebar() {
    renderSpinnerList(el.agentsSection, el.agentsList, state.agents, true);
    renderSpinnerList(el.botsSection, el.botsList, state.bots, false);
    renderHivesList();
  }

  function renderSpinnerList(sectionEl, container, map, excludeMain) {
    const rows = [];
    for (const item of map.values()) {
      if (excludeMain && isExcludedAgent(item.entity_id, item.display_name)) continue;
      rows.push(item);
    }
    if (rows.length === 0) {
      sectionEl.classList.add('hidden');
      container.innerHTML = '';
      return;
    }
    sectionEl.classList.remove('hidden');
    container.innerHTML = '';
    for (const item of rows) {
      const row = document.createElement('div');
      row.className = 'entity-row';

      const left = document.createElement('div');
      left.className = 'entity-name-wrap';

      if (item.active) {
        const sp = document.createElement('span');
        sp.className = 'entity-spinner';
        sp.textContent = SPINNER_FRAMES[state.spinnerFrame % SPINNER_FRAMES.length];
        left.appendChild(sp);
      }

      const nameEl = document.createElement('span');
      nameEl.className = 'entity-name';
      nameEl.textContent = item.display_name || item.entity_id;
      left.appendChild(nameEl);
      row.appendChild(left);

      if (item.active && item.task) {
        const taskEl = document.createElement('span');
        taskEl.className = 'entity-task';
        taskEl.textContent = item.task;
        taskEl.title = item.task;
        row.appendChild(taskEl);
      }
      container.appendChild(row);
    }
  }

  function renderHivesList() {
    const rows = Array.from(state.hives.values());
    if (rows.length === 0) {
      el.hivesSection.classList.add('hidden');
      el.hivesList.innerHTML = '';
      return;
    }
    el.hivesSection.classList.remove('hidden');
    el.hivesList.innerHTML = '';
    for (const hive of rows) {
      const row = document.createElement('div');
      row.className = 'entity-row';

      const nameEl = document.createElement('span');
      nameEl.className = 'entity-name';
      nameEl.textContent = hive.display_name || hive.entity_id;
      row.appendChild(nameEl);

      if (hive.active) {
        const bar = document.createElement('span');
        bar.className = 'plasma-bar';
        const phase = Math.floor(state.plasmaTick / 3) + hashOffset(hive.entity_id);
        for (let i = 0; i < 6; i++) {
          const cell = document.createElement('span');
          cell.className = 'plasma-cell';
          const idx = PLASMA_WAVE[(i + phase) % PLASMA_WAVE.length];
          cell.style.background = PLASMA_COLORS[idx];
          bar.appendChild(cell);
        }
        row.appendChild(bar);
      }
      el.hivesList.appendChild(row);
    }
  }

  function renderApprovalBar() {
    if (state.approvalQueue.length === 0) {
      el.approvalBar.classList.remove('open');
      return;
    }
    const current = state.approvalQueue[0];
    el.approvalTitle.textContent = 'Approval Requested: ' + (current.tool || 'tool');
    el.approvalPreview.textContent = current.preview || '';
    el.approvalBar.classList.add('open');
  }

  function renderAskBox() {
    if (state.askQueue.length === 0) {
      el.askUserBox.classList.remove('open');
      return;
    }
    const current = state.askQueue[0];
    el.askQuestion.textContent = current.question || 'Input requested';
    el.askChoices.innerHTML = '';
    const choices = Array.isArray(current.choices) ? current.choices : [];
    for (const choice of choices) {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'btn';
      btn.textContent = choice;
      btn.addEventListener('click', () => submitAskAnswer(choice));
      el.askChoices.appendChild(btn);
    }
    el.askAnswerInput.value = '';
    el.askUserBox.classList.add('open');
  }

  function appendMessage(cls, text, meta, asMarkdown = false) {
    clearEmptyState();
    const div = document.createElement('div');
    div.className = cls;
    if (meta) {
      const m = document.createElement('div');
      m.className = 'msg-meta';
      m.textContent = meta;
      div.appendChild(m);
    }
    const body = document.createElement('div');
    if (asMarkdown) {
      body.className = 'md-body';
      body.innerHTML = renderMarkdown(text);
    } else {
      body.textContent = text;
    }
    div.appendChild(body);
    el.transcript.appendChild(div);
    scrollTranscript();
    return body;
  }

  el.transcript.addEventListener('click', (e) => {
    const btn = e.target.closest('.md-copy-btn');
    if (!btn) return;
    const wrap = btn.closest('.md-code-wrap');
    const code = wrap ? wrap.querySelector('code') : null;
    if (!code) return;
    const text = code.textContent || '';
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(() => {
        btn.textContent = 'Copied';
        setTimeout(() => { btn.textContent = 'Copy'; }, 1200);
      }).catch(() => {});
    }
  });

  function handleEvent(evt) {
    if (!evt || !evt.msg) return;
    if (typeof evt.epoch === 'number' && evt.epoch > state.epoch) {
      state.epoch = evt.epoch;
    }
    const msg = evt.msg;
    switch (msg.kind) {
      case 'turn_started': {
        state.turnActive = true;
        state.currentThinkingEl = null;
        state.currentAssistantEl = null;
        state.currentAssistantRaw = '';
        el.turnStatus.textContent = 'running';
        break;
      }
      case 'step_started': {
        el.turnStatus.textContent = 'step ' + msg.step;
        break;
      }
      case 'thinking_delta': {
        clearEmptyState();
        if (!state.currentThinkingEl) {
          const details = document.createElement('details');
          details.className = 'thinking-block';
          const summary = document.createElement('summary');
          summary.textContent = 'Thinking';
          const body = document.createElement('div');
          body.className = 'thinking-body';
          details.appendChild(summary);
          details.appendChild(body);
          el.transcript.appendChild(details);
          state.currentThinkingEl = body;
        }
        state.currentThinkingEl.textContent += msg.text || '';
        scrollTranscript();
        break;
      }
      case 'text_delta': {
        clearEmptyState();
        if (!state.currentAssistantEl) {
          state.currentAssistantRaw = '';
          state.currentAssistantEl = appendMessage('msg-assistant', '', 'VIKRAM', true);
        }
        state.currentAssistantRaw += msg.text || '';
        state.currentAssistantEl.innerHTML = renderMarkdown(state.currentAssistantRaw);
        scrollTranscript();
        break;
      }
      case 'tool_call_started': {
        clearEmptyState();
        state.currentAssistantEl = null;
        state.currentAssistantRaw = '';
        const card = document.createElement('div');
        card.className = 'tool-card running';

        const header = document.createElement('div');
        header.className = 'tool-header';
        const title = document.createElement('div');
        title.className = 'tool-title';

        const labelEl = document.createElement('span');
        labelEl.className = 'tool-label';
        labelEl.textContent = formatToolLabel(msg.tool, 'running');
        const nameEl = document.createElement('span');
        nameEl.className = 'tool-name';
        nameEl.textContent = msg.tool || '';
        title.appendChild(labelEl);
        title.appendChild(nameEl);

        if (msg.summary) {
          const sumEl = document.createElement('span');
          sumEl.className = 'tool-summary';
          sumEl.textContent = msg.summary;
          title.appendChild(sumEl);
        }

        const statusEl = document.createElement('span');
        statusEl.className = 'tool-status';
        statusEl.textContent = msg.effect_class ? msg.effect_class + ' · running' : 'running';

        header.appendChild(title);
        header.appendChild(statusEl);
        card.appendChild(header);

        const details = document.createElement('details');
        details.className = 'tool-details';
        const sum = document.createElement('summary');
        sum.textContent = 'Args / Output';
        const pre = document.createElement('pre');
        pre.className = 'tool-pre';
        pre.textContent = msg.input_preview ? 'Input:\n' + msg.input_preview : '(no args preview)';
        details.appendChild(sum);
        details.appendChild(pre);
        card.appendChild(details);

        el.transcript.appendChild(card);
        state.toolCards.set(msg.call_id, { card, labelEl, statusEl, pre, tool: msg.tool });
        scrollTranscript();
        break;
      }
      case 'tool_call_completed': {
        const entry = state.toolCards.get(msg.call_id);
        if (entry) {
          entry.card.className = 'tool-card ' + (msg.ok ? 'ok' : 'failed');
          entry.labelEl.textContent = formatToolLabel(msg.tool || entry.tool, msg.ok ? 'ok' : 'failed');
          entry.statusEl.textContent = (msg.ok ? 'ok' : 'error') + ' · ' + msg.duration_ms + 'ms';
          const outParts = [];
          if (entry.pre.textContent && entry.pre.textContent !== '(no args preview)') {
            outParts.push(entry.pre.textContent);
          }
          if (msg.output_preview) {
            outParts.push('Output:\n' + msg.output_preview);
          }
          if (msg.artifact_uri) {
            outParts.push('Artifact: ' + msg.artifact_uri);
          }
          if (outParts.length > 0) {
            entry.pre.textContent = outParts.join('\n\n');
          }
        }
        break;
      }
      case 'tool_call_aborted': {
        const entry = state.toolCards.get(msg.call_id);
        if (entry) {
          entry.card.className = 'tool-card failed';
          entry.labelEl.textContent = formatToolLabel(msg.tool || entry.tool, 'aborted');
          entry.statusEl.textContent = 'aborted';
          entry.pre.textContent += '\n\nAborted: ' + (msg.reason || 'unknown');
        }
        break;
      }
      case 'approval_requested': {
        state.approvalQueue.push(msg);
        renderApprovalBar();
        break;
      }
      case 'ask_user_requested': {
        state.askQueue.push(msg);
        renderAskBox();
        break;
      }
      case 'turn_finished': {
        state.turnActive = false;
        state.currentThinkingEl = null;
        state.currentAssistantEl = null;
        state.currentAssistantRaw = '';
        const outcomeName = (msg.outcome && msg.outcome.outcome) ? msg.outcome.outcome : 'completed';
        const usage = msg.usage || {};
        const tokInfo = (usage.input_tokens || usage.output_tokens)
          ? ` (${usage.input_tokens || 0} in / ${usage.output_tokens || 0} out)`
          : '';
        el.turnStatus.textContent = outcomeName + tokInfo;
        loadStatus();
        break;
      }
      case 'entity_activity': {
        const active = ACTIVE_STATES.has(msg.activity);
        const target = msg.entity_type === 'bot' ? state.bots : msg.entity_type === 'hive' ? state.hives : state.agents;
        target.set(msg.entity_id, {
          entity_id: msg.entity_id,
          display_name: msg.display_name || msg.entity_id,
          active,
          task: msg.task || ''
        });
        renderSidebar();
        break;
      }
      case 'registry_changed': {
        const target = msg.entity_type === 'bot' ? state.bots : msg.entity_type === 'hive' ? state.hives : state.agents;
        if (msg.change === 'removed') {
          target.delete(msg.entity_id);
        } else {
          const prev = target.get(msg.entity_id) || { active: false, task: '' };
          target.set(msg.entity_id, {
            entity_id: msg.entity_id,
            display_name: msg.name || prev.display_name || msg.entity_id,
            active: prev.active,
            task: prev.task
          });
        }
        renderSidebar();
        break;
      }
      case 'live_viewport_updated': {
        el.viewportTitle.textContent = msg.title || 'Live Viewport';
        const parts = [msg.viewport_kind || 'viewport', msg.action || 'update', `${msg.width || 0}x${msg.height || 0}`];
        if (msg.image_path) parts.push(msg.image_path);
        el.viewportMeta.textContent = parts.join(' · ');
        const w = Number(msg.width) || 0;
        const h = Number(msg.height) || 0;
        if (w > 0 && h > 0 && Array.isArray(msg.rgb) && msg.rgb.length >= w * h * 3) {
          el.viewportCanvas.width = w;
          el.viewportCanvas.height = h;
          const ctx = el.viewportCanvas.getContext('2d');
          const img = ctx.createImageData(w, h);
          for (let i = 0, p = 0; i < w * h * 4; i += 4, p += 3) {
            img.data[i] = msg.rgb[p];
            img.data[i + 1] = msg.rgb[p + 1];
            img.data[i + 2] = msg.rgb[p + 2];
            img.data[i + 3] = 255;
          }
          ctx.putImageData(img, 0, 0);
          el.viewportCanvas.style.display = 'block';
        }
        break;
      }
      case 'live_viewport_closed': {
        el.viewportTitle.textContent = 'Viewport closed';
        el.viewportMeta.textContent = 'Idle';
        el.viewportCanvas.style.display = 'none';
        break;
      }
      case 'stop_vetoed': {
        appendMessage('msg-notice', `Stop vetoed (${msg.gate}): ${msg.reason}`, 'GATE');
        break;
      }
      case 'context_compacted': {
        appendMessage('msg-notice', `Context compacted (${msg.folded_messages} messages, saved ${msg.saved_chars} chars)`, 'LCM');
        break;
      }
      case 'error': {
        appendMessage('msg-error', msg.message || 'Unknown kernel error', 'ERROR');
        break;
      }
      default:
        break;
    }
  }

  async function submitOp(op) {
    const payload = {
      id: 'sub-' + randomId(12),
      session_id: state.sessionId,
      epoch: state.epoch,
      op
    };
    const resp = await fetch('/v2/submit', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json' }),
      body: JSON.stringify(payload)
    });
    if (resp.status === 401) {
      setConnectionStatus('error', 'unauthorized');
      el.tokenPopover.classList.add('open');
      throw new Error('Unauthorized: Bearer token required');
    }
    if (!resp.ok) {
      const txt = await resp.text();
      throw new Error(txt || ('HTTP ' + resp.status));
    }
    return resp.json();
  }

  async function sendPrompt() {
    const text = el.promptInput.value.trim();
    if (!text) return;
    el.promptInput.value = '';
    appendMessage('msg-user', text, 'YOU');
    try {
      await submitOp({ op: 'user_prompt', text, delivery: 'queue' });
    } catch (err) {
      appendMessage('msg-error', String(err.message || err), 'SUBMIT ERROR');
    }
  }

  async function stopTurn() {
    try {
      await submitOp({ op: 'interrupt' });
    } catch (err) {
      appendMessage('msg-error', String(err.message || err), 'INTERRUPT ERROR');
    }
  }

  async function submitOwnerOp(op) {
    const payload = {
      id: 'sub-' + randomId(12),
      session_id: state.sessionId,
      epoch: state.epoch,
      op
    };
    const resp = await fetch('/v2/approvals/resolve', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json' }),
      body: JSON.stringify(payload)
    });
    if (!resp.ok) {
      const txt = await resp.text();
      throw new Error(txt || ('HTTP ' + resp.status));
    }
    return resp.json();
  }

  async function sendApproval(decisionKey) {
    if (state.approvalQueue.length === 0) return;
    const current = state.approvalQueue.shift();
    renderApprovalBar();
    const decision = decisionKey === 'deny'
      ? { decision: 'deny', reason: null }
      : { decision: decisionKey };
    try {
      await submitOwnerOp({ op: 'approve', request_id: current.request_id, decision });
    } catch (err) {
      appendMessage('msg-error', String(err.message || err), 'APPROVAL ERROR');
    }
  }

  async function submitAskAnswer(answer) {
    if (state.askQueue.length === 0) return;
    const current = state.askQueue.shift();
    renderAskBox();
    try {
      await submitOwnerOp({ op: 'answer_ask_user', request_id: current.request_id, answer: String(answer) });
    } catch (err) {
      appendMessage('msg-error', String(err.message || err), 'ASK ERROR');
    }
  }

  function renderSessionSelect() {
    el.sessionSelect.innerHTML = '';
    const seen = new Set();
    const all = [{ session_id: state.sessionId, preview: 'active session' }].concat(state.sessions);
    for (const s of all) {
      if (!s || !s.session_id || seen.has(s.session_id)) continue;
      seen.add(s.session_id);
      const opt = document.createElement('option');
      opt.value = s.session_id;
      const preview = s.preview ? ' — ' + s.preview.slice(0, 32) : '';
      opt.textContent = s.session_id + preview;
      if (s.session_id === state.sessionId) opt.selected = true;
      el.sessionSelect.appendChild(opt);
    }
    el.sessionLabel.textContent = 'session: ' + state.sessionId;
  }

  async function loadSessions() {
    try {
      const data = await apiGet('/v2/sessions');
      state.sessions = Array.isArray(data.sessions) ? data.sessions : [];
      renderSessionSelect();
    } catch (_) {}
  }

  async function loadStatus() {
    try {
      const st = await apiGet('/v2/status');
      const parts = [
        'v' + (st.version || '?'),
        'belief v' + (st.belief_version != null ? st.belief_version : '?'),
        (st.active_session_count || 0) + ' sessions',
        (st.bot_count || 0) + ' bots',
        (st.hive_count || 0) + ' hives'
      ];
      el.statusPill.textContent = parts.join(' · ');
    } catch (_) {
      el.statusPill.textContent = 'status: unavailable';
    }
  }

  function renderPanelError(container, err, retryFn) {
    container.innerHTML = '';
    const box = document.createElement('div');
    box.className = 'panel-error';
    const msg = document.createElement('span');
    msg.textContent = String(err && err.message ? err.message : err || 'Request failed');
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'btn btn-sm';
    btn.textContent = 'Retry';
    btn.addEventListener('click', retryFn);
    box.appendChild(msg);
    box.appendChild(btn);
    container.appendChild(box);
  }

  function makeCard(title, badgeText, badgeCls, metaLines, bodyText, extraObj) {
    const card = document.createElement('div');
    card.className = 'data-card';

    const head = document.createElement('div');
    head.className = 'data-card-head';
    const titleEl = document.createElement('div');
    titleEl.className = 'data-card-title';
    titleEl.textContent = title || '(unnamed)';
    titleEl.title = title || '';
    head.appendChild(titleEl);

    if (badgeText) {
      const b = document.createElement('span');
      b.className = 'badge' + (badgeCls ? ' ' + badgeCls : '');
      b.textContent = badgeText;
      head.appendChild(b);
    }
    card.appendChild(head);

    for (const m of metaLines) {
      if (!m) continue;
      const metaEl = document.createElement('div');
      metaEl.className = 'data-card-meta';
      metaEl.textContent = m;
      card.appendChild(metaEl);
    }

    if (bodyText) {
      const bodyEl = document.createElement('div');
      bodyEl.className = 'data-card-body';
      bodyEl.textContent = bodyText;
      card.appendChild(bodyEl);
    }

    if (extraObj) {
      const details = document.createElement('details');
      details.className = 'tool-details';
      const sum = document.createElement('summary');
      sum.textContent = 'Payload';
      const pre = document.createElement('pre');
      pre.className = 'tool-pre';
      pre.textContent = JSON.stringify(extraObj, null, 2);
      details.appendChild(sum);
      details.appendChild(pre);
      card.appendChild(details);
    }
    return card;
  }

  function makePanelHeader(titleText, onRefresh, extraControl) {
    const header = document.createElement('div');
    header.className = 'panel-header';
    const h = document.createElement('h2');
    h.className = 'panel-title';
    h.textContent = titleText;
    header.appendChild(h);

    const ctrls = document.createElement('div');
    ctrls.className = 'panel-controls';
    if (extraControl) ctrls.appendChild(extraControl);
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'btn btn-sm';
    btn.textContent = 'Refresh';
    btn.addEventListener('click', onRefresh);
    ctrls.appendChild(btn);
    header.appendChild(ctrls);
    return header;
  }

  function badgeClassForStatus(status) {
    const s = String(status || '').toLowerCase();
    if (s === 'active' || s === 'running' || s === 'online' || s === 'ok' || s === 'completed' || s === 'done' || s === 'enabled' || s === 'connected') return 'ok';
    if (s === 'pending' || s === 'in_progress' || s === 'queued' || s === 'degraded') return 'warn';
    if (s === 'error' || s === 'failed' || s === 'disabled' || s === 'disconnected') return 'err';
    return 'primary';
  }

  async function loadAgentsBotsView() {
    const c = el.agentsBotsContent;
    c.innerHTML = '<div class="panel-empty">Loading agents and bots...</div>';
    try {
      const [agentsRes, botsRes] = await Promise.all([apiGet('/v2/agents'), apiGet('/v2/bots')]);
      const agents = Array.isArray(agentsRes.agents) ? agentsRes.agents : [];
      const bots = Array.isArray(botsRes.bots) ? botsRes.bots : [];

      for (const b of bots) {
        const id = b.id || b.bot_id || b.name;
        if (id && !state.bots.has(id)) {
          state.bots.set(id, {
            entity_id: id,
            display_name: b.name || id,
            active: ACTIVE_STATES.has(b.activity || b.status),
            task: b.task || ''
          });
        }
      }
      renderSidebar();

      c.innerHTML = '';
      c.appendChild(makePanelHeader('AGENTS & BOTS', loadAgentsBotsView));

      const agentsSec = document.createElement('div');
      agentsSec.className = 'section-block';
      agentsSec.innerHTML = '<h3 class="section-title">Agents (' + agents.length + ')</h3>';
      if (agents.length === 0) {
        agentsSec.innerHTML += '<div class="panel-empty">No registered or subagent sessions found.</div>';
      } else {
        const grid = document.createElement('div');
        grid.className = 'card-grid';
        for (const a of agents) {
          const title = a.name || a.display_name || a.id || a.session_id || 'agent';
          const status = a.status || a.activity || (a.event_count != null ? a.event_count + ' events' : 'registered');
          const meta = [
            a.session_id ? 'session: ' + a.session_id : (a.id ? 'id: ' + a.id : ''),
            a.role ? 'role: ' + a.role : '',
            a.model ? 'model: ' + a.model : ''
          ];
          grid.appendChild(makeCard(title, status, badgeClassForStatus(a.status || a.activity), meta, a.preview || a.task || '', a));
        }
        agentsSec.appendChild(grid);
      }
      c.appendChild(agentsSec);

      const botsSec = document.createElement('div');
      botsSec.className = 'section-block';
      botsSec.innerHTML = '<h3 class="section-title">Bots (' + bots.length + ')</h3>';
      if (bots.length === 0) {
        botsSec.innerHTML += '<div class="panel-empty">No bots registered.</div>';
      } else {
        const grid = document.createElement('div');
        grid.className = 'card-grid';
        for (const b of bots) {
          const title = b.name || b.id || b.bot_id || 'bot';
          const status = b.status || b.activity || (b.enabled === false ? 'disabled' : 'ready');
          const meta = [
            b.id ? 'id: ' + b.id : '',
            b.schedule ? 'schedule: ' + b.schedule : '',
            b.channel ? 'channel: ' + b.channel : ''
          ];
          grid.appendChild(makeCard(title, status, badgeClassForStatus(status), meta, b.description || b.task || '', b));
        }
        botsSec.appendChild(grid);
      }
      c.appendChild(botsSec);
    } catch (err) {
      renderPanelError(c, err, loadAgentsBotsView);
    }
  }

  async function loadHivesView() {
    const c = el.hivesContent;
    c.innerHTML = '<div class="panel-empty">Loading hives...</div>';
    try {
      const data = await apiGet('/v2/hives');
      const hives = Array.isArray(data.hives) ? data.hives : [];

      for (const h of hives) {
        const id = h.id || h.hive_id || h.name;
        if (id && !state.hives.has(id)) {
          state.hives.set(id, {
            entity_id: id,
            display_name: h.name || id,
            active: ACTIVE_STATES.has(h.activity || h.status) || h.active === true,
            task: ''
          });
        }
      }
      renderSidebar();

      c.innerHTML = '';
      c.appendChild(makePanelHeader('HIVES (' + hives.length + ')', loadHivesView));
      if (hives.length === 0) {
        const empty = document.createElement('div');
        empty.className = 'panel-empty';
        empty.textContent = 'No hives active or registered.';
        c.appendChild(empty);
        return;
      }
      const grid = document.createElement('div');
      grid.className = 'card-grid';
      for (const h of hives) {
        const title = h.name || h.id || h.hive_id || 'hive';
        const status = h.status || h.activity || (h.active ? 'active' : 'idle');
        const members = Array.isArray(h.members) ? 'members: ' + h.members.length : (h.member_count != null ? 'members: ' + h.member_count : '');
        const meta = [h.id ? 'id: ' + h.id : '', members, h.topology ? 'topology: ' + h.topology : ''];
        grid.appendChild(makeCard(title, status, badgeClassForStatus(status), meta, h.description || h.goal || '', h));
      }
      c.appendChild(grid);
    } catch (err) {
      renderPanelError(c, err, loadHivesView);
    }
  }

  async function loadCronView() {
    const c = el.cronContent;
    c.innerHTML = '<div class="panel-empty">Loading cron jobs...</div>';
    try {
      const data = await apiGet('/v2/cron');
      const jobs = Array.isArray(data.jobs) ? data.jobs : [];
      c.innerHTML = '';
      c.appendChild(makePanelHeader('CRON JOBS (' + jobs.length + ')', loadCronView));
      if (jobs.length === 0) {
        const empty = document.createElement('div');
        empty.className = 'panel-empty';
        empty.textContent = 'No cron jobs scheduled.';
        c.appendChild(empty);
        return;
      }
      const grid = document.createElement('div');
      grid.className = 'card-grid';
      for (const j of jobs) {
        const title = j.name || j.id || j.job_id || 'cron-job';
        const enabled = j.enabled === false ? 'disabled' : (j.status || 'enabled');
        const meta = [
          j.schedule || j.cron ? 'schedule: ' + (j.schedule || j.cron) : '',
          j.next_run_ms ? 'next: ' + new Date(j.next_run_ms).toISOString() : '',
          j.last_run_ms ? 'last: ' + new Date(j.last_run_ms).toISOString() : ''
        ];
        grid.appendChild(makeCard(title, enabled, badgeClassForStatus(enabled), meta, j.prompt || j.command || j.description || '', j));
      }
      c.appendChild(grid);
    } catch (err) {
      renderPanelError(c, err, loadCronView);
    }
  }

  async function loadMemoryTasksView() {
    const c = el.memoryTasksContent;
    c.innerHTML = '<div class="panel-empty">Loading memory and tasks...</div>';
    try {
      const [memRes, tasksRes] = await Promise.all([apiGet('/v2/memory'), apiGet('/v2/tasks')]);
      const memory = Array.isArray(memRes.memory) ? memRes.memory : [];
      const tasks = Array.isArray(tasksRes.tasks) ? tasksRes.tasks : [];

      c.innerHTML = '';
      c.appendChild(makePanelHeader('MEMORY & TASKS', loadMemoryTasksView));

      const tasksSec = document.createElement('div');
      tasksSec.className = 'section-block';
      tasksSec.innerHTML = '<h3 class="section-title">Tasks (' + tasks.length + ')</h3>';
      if (tasks.length === 0) {
        tasksSec.innerHTML += '<div class="panel-empty">No tasks recorded.</div>';
      } else {
        const grid = document.createElement('div');
        grid.className = 'card-grid';
        for (const t of tasks) {
          const title = t.title || t.name || t.id || 'task';
          const status = t.status || 'pending';
          const meta = [
            t.id ? 'id: ' + t.id : '',
            t.priority ? 'priority: ' + t.priority : '',
            t.assignee ? 'assignee: ' + t.assignee : ''
          ];
          grid.appendChild(makeCard(title, status, badgeClassForStatus(status), meta, t.description || t.notes || '', t));
        }
        tasksSec.appendChild(grid);
      }
      c.appendChild(tasksSec);

      const memSec = document.createElement('div');
      memSec.className = 'section-block';
      memSec.innerHTML = '<h3 class="section-title">Memory (' + memory.length + ')</h3>';
      if (memory.length === 0) {
        memSec.innerHTML += '<div class="panel-empty">No memory entries found.</div>';
      } else {
        const grid = document.createElement('div');
        grid.className = 'card-grid';
        for (const m of memory) {
          const title = m.key || m.topic || m.title || m.id || 'memory';
          const kind = m.kind || m.scope || 'fact';
          const meta = [
            m.source ? 'source: ' + m.source : '',
            m.ts_ms ? 'ts: ' + new Date(m.ts_ms).toISOString() : ''
          ];
          grid.appendChild(makeCard(title, kind, 'primary', meta, m.content || m.value || m.summary || '', m));
        }
        memSec.appendChild(grid);
      }
      c.appendChild(memSec);
    } catch (err) {
      renderPanelError(c, err, loadMemoryTasksView);
    }
  }

  async function loadDreamerView() {
    const c = el.dreamerContent;
    c.innerHTML = '<div class="panel-empty">Loading dreamer status...</div>';
    try {
      const d = await apiGet('/v2/dreamer');
      const total = Number(d.total_episodes) || 0;
      const pending = Number(d.pending_count) || 0;
      const consolidated = Number(d.consolidated_count) || 0;
      const compiled = Number(d.compiled_skills) || 0;
      const pct = total > 0 ? Math.min(100, Math.round((consolidated / total) * 100)) : 0;

      c.innerHTML = '';
      c.appendChild(makePanelHeader('DREAMER CONSOLIDATION', loadDreamerView));

      const stats = document.createElement('div');
      stats.className = 'stat-grid';
      const items = [
        ['Total Episodes', total],
        ['Pending', pending],
        ['Consolidated', consolidated],
        ['Compiled Skills', compiled]
      ];
      for (const [label, val] of items) {
        const card = document.createElement('div');
        card.className = 'stat-card';
        card.innerHTML = '<div class="stat-label">' + escapeHtml(label) + '</div>' +
          '<div class="stat-value">' + escapeHtml(val) + '</div>';
        stats.appendChild(card);
      }
      c.appendChild(stats);

      const progCard = document.createElement('div');
      progCard.className = 'data-card';
      progCard.innerHTML =
        '<div class="data-card-head"><div class="data-card-title">Episode Consolidation Progress</div>' +
        '<span class="badge ok">' + pct + '%</span></div>' +
        '<div class="progress-track"><div class="progress-fill" style="width:' + pct + '%"></div></div>' +
        '<div class="data-card-meta">' + consolidated + ' of ' + total + ' episodes consolidated</div>';
      c.appendChild(progCard);
    } catch (err) {
      renderPanelError(c, err, loadDreamerView);
    }
  }

  async function loadSkillsToolsView() {
    const c = el.skillsToolsContent;
    c.innerHTML = '<div class="panel-empty">Loading skills and tools...</div>';
    try {
      const [skillsRes, toolsRes] = await Promise.all([apiGet('/v2/skills'), apiGet('/v2/tools')]);
      const allSkills = Array.isArray(skillsRes.skills) ? skillsRes.skills : [];
      const allTools = Array.isArray(toolsRes.tools) ? toolsRes.tools : [];

      const renderFiltered = () => {
        const q = state.skillsToolsFilter.trim().toLowerCase();
        const match = (item) => !q || JSON.stringify(item).toLowerCase().includes(q);
        const skills = allSkills.filter(match);
        const tools = allTools.filter(match);

        const filterInput = document.createElement('input');
        filterInput.type = 'text';
        filterInput.className = 'search-input';
        filterInput.placeholder = 'Filter skills & tools...';
        filterInput.value = state.skillsToolsFilter;
        filterInput.addEventListener('input', (e) => {
          state.skillsToolsFilter = e.target.value;
          renderFiltered();
        });

        c.innerHTML = '';
        c.appendChild(makePanelHeader('SKILLS & TOOLS', loadSkillsToolsView, filterInput));

        const skillsSec = document.createElement('div');
        skillsSec.className = 'section-block';
        skillsSec.innerHTML = '<h3 class="section-title">Skills (' + skills.length + ')</h3>';
        if (skills.length === 0) {
          skillsSec.innerHTML += '<div class="panel-empty">No matching skills.</div>';
        } else {
          const grid = document.createElement('div');
          grid.className = 'card-grid';
          for (const s of skills) {
            const title = s.name || s.id || 'skill';
            const badge = s.source || s.scope || 'skill';
            grid.appendChild(makeCard(title, badge, 'primary', [s.path ? 'path: ' + s.path : ''], s.description || s.summary || '', s));
          }
          skillsSec.appendChild(grid);
        }
        c.appendChild(skillsSec);

        const toolsSec = document.createElement('div');
        toolsSec.className = 'section-block';
        toolsSec.innerHTML = '<h3 class="section-title">Tools (' + tools.length + ')</h3>';
        if (tools.length === 0) {
          toolsSec.innerHTML += '<div class="panel-empty">No matching tools.</div>';
        } else {
          const grid = document.createElement('div');
          grid.className = 'card-grid';
          for (const t of tools) {
            const title = t.name || t.tool || t.id || 'tool';
            const badge = t.effect_class || t.category || 'tool';
            grid.appendChild(makeCard(title, badge, 'ok', [t.server ? 'server: ' + t.server : ''], t.description || '', t));
          }
          toolsSec.appendChild(grid);
        }
        c.appendChild(toolsSec);

        const activeFilter = c.querySelector('.search-input');
        if (activeFilter && document.activeElement !== activeFilter && state.skillsToolsFilter) {
          activeFilter.focus();
          activeFilter.setSelectionRange(activeFilter.value.length, activeFilter.value.length);
        }
      };

      renderFiltered();
    } catch (err) {
      renderPanelError(c, err, loadSkillsToolsView);
    }
  }

  async function loadMcpPoolView() {
    const c = el.mcpPoolContent;
    c.innerHTML = '<div class="panel-empty">Loading MCP pool...</div>';
    try {
      const data = await apiGet('/v2/mcp/pool');
      const servers = Array.isArray(data.servers) ? data.servers : [];
      c.innerHTML = '';
      c.appendChild(makePanelHeader('MCP POOL (' + servers.length + ')', loadMcpPoolView));
      if (servers.length === 0) {
        const empty = document.createElement('div');
        empty.className = 'panel-empty';
        empty.textContent = 'No MCP servers configured in pool.';
        c.appendChild(empty);
        return;
      }
      const grid = document.createElement('div');
      grid.className = 'card-grid';
      for (const s of servers) {
        const title = s.name || s.id || s.server_id || 'mcp-server';
        const status = s.status || (s.connected ? 'connected' : 'configured');
        const meta = [
          s.transport ? 'transport: ' + s.transport : '',
          s.command ? 'cmd: ' + s.command : '',
          s.url ? 'url: ' + s.url : '',
          Array.isArray(s.tools) ? 'tools: ' + s.tools.length : ''
        ];
        grid.appendChild(makeCard(title, status, badgeClassForStatus(status), meta, s.description || '', s));
      }
      c.appendChild(grid);
    } catch (err) {
      renderPanelError(c, err, loadMcpPoolView);
    }
  }

  function refreshActiveTab() {
    loadStatus();
    switch (state.activeTab) {
      case 'agents-bots': loadAgentsBotsView(); break;
      case 'hives': loadHivesView(); break;
      case 'cron': loadCronView(); break;
      case 'memory-tasks': loadMemoryTasksView(); break;
      case 'dreamer': loadDreamerView(); break;
      case 'skills-tools': loadSkillsToolsView(); break;
      case 'mcp-pool': loadMcpPoolView(); break;
      default: break;
    }
  }

  function switchTab(tabName) {
    state.activeTab = tabName;
    document.querySelectorAll('.nav-tab').forEach((btn) => {
      btn.classList.toggle('active', btn.getAttribute('data-tab') === tabName);
    });
    document.querySelectorAll('.tab-view').forEach((view) => {
      view.classList.toggle('active', view.id === 'view-' + tabName);
    });
    if (tabName !== 'chat') {
      refreshActiveTab();
    }
  }

  function disconnectSse() {
    if (state.reconnectTimer) {
      clearTimeout(state.reconnectTimer);
      state.reconnectTimer = null;
    }
    if (state.sseAbort) {
      state.sseAbort.abort();
      state.sseAbort = null;
    }
  }

  async function connectSse() {
    disconnectSse();
    const ctrl = new AbortController();
    state.sseAbort = ctrl;
    setConnectionStatus('warn', 'connecting');

    const url = state.sessionId
      ? '/v2/events?session_id=' + encodeURIComponent(state.sessionId)
      : '/v2/events';

    try {
      const resp = await fetch(url, {
        headers: authHeaders({ 'Accept': 'text/event-stream' }),
        signal: ctrl.signal
      });
      if (resp.status === 401) {
        setConnectionStatus('error', 'unauthorized');
        el.tokenPopover.classList.add('open');
        return;
      }
      if (!resp.ok || !resp.body) {
        throw new Error('SSE HTTP ' + resp.status);
      }

      setConnectionStatus('live', 'live');
      const reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';

      while (true) {
        const { value, done } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true }).replace(/\r\n/g, '\n');
        let sep;
        while ((sep = buffer.indexOf('\n\n')) !== -1) {
          const frame = buffer.slice(0, sep);
          buffer = buffer.slice(sep + 2);
          for (const line of frame.split('\n')) {
            if (line.startsWith('data: ')) {
              const raw = line.slice(6);
              try {
                handleEvent(JSON.parse(raw));
              } catch (_) {}
            }
          }
        }
      }
      if (!ctrl.signal.aborted) {
        setConnectionStatus('warn', 'reconnecting');
        state.reconnectTimer = setTimeout(connectSse, 1500);
      }
    } catch (err) {
      if (ctrl.signal.aborted) return;
      setConnectionStatus('warn', 'reconnecting');
      state.reconnectTimer = setTimeout(connectSse, 2000);
    }
  }

  function switchSession(nextId) {
    state.sessionId = nextId;
    state.epoch = 0;
    state.currentThinkingEl = null;
    state.currentAssistantEl = null;
    state.currentAssistantRaw = '';
    state.toolCards.clear();
    state.approvalQueue = [];
    state.askQueue = [];
    sessionStorage.setItem(SESSION_STORAGE_KEY, nextId);
    renderApprovalBar();
    renderAskBox();
    el.transcript.innerHTML = '<div class="empty-state"><h2>VIKRAM-OS</h2><p>Session: ' +
      escapeHtml(nextId) + '</p></div>';
    renderSessionSelect();
    connectSse();
  }

  document.querySelectorAll('.nav-tab').forEach((btn) => {
    btn.addEventListener('click', () => {
      const tab = btn.getAttribute('data-tab');
      if (tab) switchTab(tab);
    });
  });

  el.sessionSelect.addEventListener('change', (e) => {
    if (e.target.value) switchSession(e.target.value);
  });

  el.newSessionBtn.addEventListener('click', () => {
    switchSession('ses-' + randomId(8));
  });

  el.refreshSessionsBtn.addEventListener('click', () => {
    loadSessions();
    loadStatus();
  });

  el.tokenToggleBtn.addEventListener('click', () => {
    el.tokenInput.value = state.token;
    el.tokenPopover.classList.toggle('open');
  });

  el.tokenSaveBtn.addEventListener('click', () => {
    state.token = el.tokenInput.value.trim();
    if (state.token) {
      sessionStorage.setItem(TOKEN_STORAGE_KEY, state.token);
    } else {
      sessionStorage.removeItem(TOKEN_STORAGE_KEY);
    }
    updateTokenButton();
    el.tokenPopover.classList.remove('open');
    loadSessions();
    loadStatus();
    refreshActiveTab();
    connectSse();
  });

  el.tokenClearBtn.addEventListener('click', () => {
    state.token = '';
    el.tokenInput.value = '';
    sessionStorage.removeItem(TOKEN_STORAGE_KEY);
    updateTokenButton();
    loadSessions();
    loadStatus();
    refreshActiveTab();
    connectSse();
  });

  el.sendBtn.addEventListener('click', sendPrompt);
  el.stopBtn.addEventListener('click', stopTurn);

  el.promptInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      sendPrompt();
    }
  });

  el.approvalBar.querySelectorAll('button[data-decision]').forEach((btn) => {
    btn.addEventListener('click', () => sendApproval(btn.getAttribute('data-decision')));
  });

  el.askSendBtn.addEventListener('click', () => {
    const val = el.askAnswerInput.value.trim();
    if (val) submitAskAnswer(val);
  });

  el.askAnswerInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      e.preventDefault();
      const val = el.askAnswerInput.value.trim();
      if (val) submitAskAnswer(val);
    }
  });

  setInterval(() => {
    state.spinnerFrame = (state.spinnerFrame + 1) % SPINNER_FRAMES.length;
    state.plasmaTick = (state.plasmaTick + 1) % 10000;
    const anyActive = Array.from(state.agents.values()).some((a) => a.active && !isExcludedAgent(a.entity_id, a.display_name))
      || Array.from(state.bots.values()).some((b) => b.active)
      || Array.from(state.hives.values()).some((h) => h.active);
    if (anyActive) renderSidebar();
  }, 120);

  updateTokenButton();
  renderSessionSelect();
  renderSidebar();
  loadSessions();
  loadStatus();
  connectSse();
})();
</script>
</body>
</html>
"##;
