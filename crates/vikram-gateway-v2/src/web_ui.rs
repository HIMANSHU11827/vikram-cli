//! Embedded zero-dependency dark Web UI served at `GET /` and `GET /web`.

/// Self-contained single-page dark Web UI matching VIKRAM-OS's OpenCode-inspired theme.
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
  }
  .brand {
    font-family: var(--font-mono);
    font-weight: 700;
    letter-spacing: 0.12em;
    font-size: 14px;
    color: var(--text);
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
    min-width: 220px;
    max-width: 340px;
    font-family: var(--font-mono);
    font-size: 12px;
  }
  select:focus, .btn:hover, textarea:focus, input:focus {
    outline: none;
    border-color: var(--border-active);
  }
  .btn:hover { background: var(--bg-raised); }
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
    white-space: pre-wrap;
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
  .entity-empty {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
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
  }
</style>
</head>
<body>
<div class="app">
  <header class="topbar">
    <div class="brand-group">
      <span class="brand">VIKRAM-OS</span>
      <span id="conn-badge" class="conn-badge"><span class="conn-dot"></span><span id="conn-text">connecting</span></span>
    </div>
    <div class="session-controls">
      <select id="session-select" aria-label="Session"></select>
      <button id="new-session-btn" class="btn btn-primary" type="button">+ New Session</button>
      <button id="refresh-sessions-btn" class="btn" type="button" title="Refresh sessions">↻</button>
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

  <div class="workspace">
    <main class="main-pane">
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
    </main>

    <aside class="sidebar">
      <section class="side-section">
        <h3 class="side-heading">AGENTS</h3>
        <div id="agents-list" class="entity-list"><div class="entity-empty">No active agents</div></div>
      </section>

      <section class="side-section">
        <h3 class="side-heading">BOTS</h3>
        <div id="bots-list" class="entity-list"><div class="entity-empty">No bots</div></div>
      </section>

      <section class="side-section">
        <h3 class="side-heading">HIVES</h3>
        <div id="hives-list" class="entity-list"><div class="entity-empty">No hives</div></div>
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
    toolCards: new Map(),
    approvalQueue: [],
    askQueue: [],
    agents: new Map(),
    bots: new Map(),
    hives: new Map(),
    turnActive: false
  };

  const el = {
    connBadge: document.getElementById('conn-badge'),
    connText: document.getElementById('conn-text'),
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
    agentsList: document.getElementById('agents-list'),
    botsList: document.getElementById('bots-list'),
    hivesList: document.getElementById('hives-list'),
    viewportTitle: document.getElementById('viewport-title'),
    viewportMeta: document.getElementById('viewport-meta'),
    viewportCanvas: document.getElementById('viewport-canvas')
  };

  function randomId(len) {
    const chars = '0123456789abcdef';
    let out = '';
    for (let i = 0; i < len; i++) {
      out += chars[Math.floor(Math.random() * chars.length)];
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
    renderSpinnerList(el.agentsList, state.agents, 'No active agents', true);
    renderSpinnerList(el.botsList, state.bots, 'No bots', false);
    renderHivesList();
  }

  function renderSpinnerList(container, map, emptyLabel, excludeMain) {
    const rows = [];
    for (const item of map.values()) {
      if (excludeMain && isExcludedAgent(item.entity_id, item.display_name)) continue;
      rows.push(item);
    }
    if (rows.length === 0) {
      container.innerHTML = '';
      const empty = document.createElement('div');
      empty.className = 'entity-empty';
      empty.textContent = emptyLabel;
      container.appendChild(empty);
      return;
    }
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
      el.hivesList.innerHTML = '';
      const empty = document.createElement('div');
      empty.className = 'entity-empty';
      empty.textContent = 'No hives';
      el.hivesList.appendChild(empty);
      return;
    }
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

  function appendMessage(cls, text, meta) {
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
    body.textContent = text;
    div.appendChild(body);
    el.transcript.appendChild(div);
    scrollTranscript();
    return body;
  }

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
          state.currentAssistantEl = appendMessage('msg-assistant', '', 'VIKRAM');
        }
        state.currentAssistantEl.textContent += msg.text || '';
        scrollTranscript();
        break;
      }
      case 'tool_call_started': {
        clearEmptyState();
        state.currentAssistantEl = null;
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
        const outcomeName = (msg.outcome && msg.outcome.outcome) ? msg.outcome.outcome : 'completed';
        const usage = msg.usage || {};
        const tokInfo = (usage.input_tokens || usage.output_tokens)
          ? ` (${usage.input_tokens || 0} in / ${usage.output_tokens || 0} out)`
          : '';
        el.turnStatus.textContent = outcomeName + tokInfo;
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
      const resp = await fetch('/v2/sessions', { headers: authHeaders() });
      if (resp.status === 401) {
        setConnectionStatus('error', 'unauthorized');
        el.tokenPopover.classList.add('open');
        return;
      }
      if (!resp.ok) return;
      const data = await resp.json();
      state.sessions = Array.isArray(data.sessions) ? data.sessions : [];
      renderSessionSelect();
    } catch (_) {
      // Ignore transient refresh failure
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
    state.toolCards.clear();
    state.approvalQueue = [];
    state.askQueue = [];
    sessionStorage.setItem(SESSION_STORAGE_KEY, nextId);
    renderApprovalBar();
    renderAskBox();
    el.transcript.innerHTML = '<div class="empty-state"><h2>VIKRAM-OS</h2><p>Session: ' +
      nextId.replace(/[<>&"]/g, '') + '</p></div>';
    renderSessionSelect();
    connectSse();
  }

  el.sessionSelect.addEventListener('change', (e) => {
    if (e.target.value) switchSession(e.target.value);
  });

  el.newSessionBtn.addEventListener('click', () => {
    switchSession('ses-' + randomId(8));
  });

  el.refreshSessionsBtn.addEventListener('click', loadSessions);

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
    connectSse();
  });

  el.tokenClearBtn.addEventListener('click', () => {
    state.token = '';
    el.tokenInput.value = '';
    sessionStorage.removeItem(TOKEN_STORAGE_KEY);
    updateTokenButton();
    loadSessions();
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
  connectSse();
})();
</script>
</body>
</html>
"##;
