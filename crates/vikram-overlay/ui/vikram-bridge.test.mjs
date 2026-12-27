import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

function loadBridge() {
  const hostMessages = [];
  const sandbox = {
    console,
    performance: { now: () => 1_000 },
    setTimeout,
    setInterval,
    clearInterval,
    clearTimeout,
    fetch: async () => { throw new Error("offline"); },
    AbortController,
    TextDecoder,
    URL,
    localStorage: { getItem: () => null, setItem: () => {} },
  };
  sandbox.window = sandbox;
  sandbox.__VIKRAM_BOOT__ = {
    gateway_v2: "http://127.0.0.1:1/v2/events",
    session_id: "companion",
    trace: false,
  };
  sandbox.__roamieHost = (m) => hostMessages.push(m);
  sandbox.addEventListener = () => {};
  sandbox.__vikramPost = () => {};
  vm.createContext(sandbox);
  const src = fs.readFileSync(new URL("./vikram-bridge.js", import.meta.url), "utf8");
  vm.runInContext(src, sandbox);
  return { bridge: sandbox.VikramBridge, hostMessages };
}

const eq = (actual, expected) => assert.equal(JSON.stringify(actual), JSON.stringify(expected));

test("toolAnim maps vikram tools onto roamies animations", () => {
  const { bridge } = loadBridge();
  const { toolAnim } = bridge.internals;
  eq(toolAnim("fs.read", { path: "/notes/todo.md" }), {
    tool: "read", variant: "file", label: "reading", detail: "todo.md",
  });
  eq(toolAnim("web.search", { query: "vikram" }), {
    tool: "web", variant: "search", label: "searching", detail: "the web",
  });
  eq(toolAnim("shell.run", { command: "npm test" }), {
    tool: "run", variant: "progress", label: "running", detail: "npm test",
  });
  eq(toolAnim("fs.write", { path: "/a/app.rs" }), {
    tool: "write", variant: "edit", label: "editing", detail: "app.rs",
  });
  assert.equal(toolAnim("draw", {}), null);
});

test("approval decisions and outcomes normalize", () => {
  const { bridge } = loadBridge();
  const { approvalDecision, normalizeOutcome } = bridge.internals;
  assert.equal(approvalDecision("yes"), "allow_once");
  assert.equal(approvalDecision("always"), "allow_always");
  assert.equal(approvalDecision(null), "deny");
  eq(normalizeOutcome({ outcome: { outcome: "failed", error: "boom" } }), {
    kind: "failed",
    reason: "boom",
  });
  eq(normalizeOutcome({ outcome: "completed" }), {
    kind: "completed",
    reason: "",
  });
});

test("draw payload becomes roamies ink beats and marks", () => {
  const { bridge, hostMessages } = loadBridge();
  const ok = bridge.internals.emitDraw("d1", {
    label: "look here",
    beats: [{ say: "Here it is", points: [[10, 20], [30, 40]], ring: { cx: 50, cy: 60, r: 12 } }],
  });
  assert.equal(ok, true);
  assert.equal(hostMessages.length, 1);
  const msg = hostMessages[0];
  assert.equal(msg.kind, "agent");
  assert.equal(msg.e.type, "draw");
  assert.equal(msg.e.last, true);
  assert.equal(msg.e.beats.length, 1);
  assert.equal(msg.e.beats[0].caption, "Here it is");
  eq(msg.e.beats[0].marks.map((m) => m.kind), ["ring", "line"]);
  eq(msg.e.beats[0].marks[0].at.rect, [38, 48, 24, 24]);
});

test("draw cards, bars and flow map to roamies card kinds", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.internals.emitDraw("d2", {
    beats: [
      { card: { title: "Summary", items: ["one", "two"] } },
      { title: "Counts", bars: [{ label: "a", value: 2 }] },
      { nodes: [{ id: "a", label: "Start" }, { id: "b", label: "End" }], links: [{ from: "a", to: "b" }] },
    ],
  });
  const marks = hostMessages[0].e.beats.flatMap((b) => b.marks);
  eq(marks.map((m) => m.kind), ["card", "bars", "flow"]);
  eq(marks[2].lay.layers, [["a"], ["b"]]);
});

test("plan_steps becomes a roamies trail card", () => {
  const { bridge, hostMessages } = loadBridge();
  const ok = bridge.internals.emitPlanSteps("p1", {
    steps: [
      { title: "One", status: "done" },
      { title: "Two", status: "in_progress" },
      { title: "Three", status: "pending" },
    ],
  });
  assert.equal(ok, true);
  const e = hostMessages[0].e;
  assert.equal(e.type, "trail");
  assert.equal(e.final, false);
  eq(e.steps.map((s) => s.state), ["ok", "now", "todo"]);
});

test("leading emote tag is emitted separately and stripped from text", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.handleEvent({ session_id: "companion", msg: { kind: "text_delta", text: "[hy" } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "text_delta", text: "pe] Hello there" } });
  eq(hostMessages.map((m) => m.e.type), ["start", "emote", "text"]);
  assert.equal(hostMessages[1].e.action, "hype");
  assert.equal(hostMessages[2].e.text, "Hello there");
});

test("reminders payload becomes a roamies reminder list card", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.internals.emitRemindersList({
    reminders: [{ id: "rem-1", text: "Send draft", done: false, when: "Tue 15:00" }],
  });
  eq(hostMessages[0], {
    kind: "list",
    today: [{ id: "rem-1", text: "Send draft", done: false, overdue: false, when: "Tue 15:00" }],
    later: [],
    seconds: 25,
    toggle: false,
  });
});

test("entity activity maps to agent home launch and done", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.handleEvent({ session_id: "companion", msg: { kind: "entity_activity", entity_id: "agent-1", display_name: "Researcher", entity_type: "agent", activity: "searching", task: "Find news", timestamp_ms: 1 } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "entity_activity", entity_id: "agent-1", display_name: "Researcher", entity_type: "agent", activity: "completed", task: "3 stories", timestamp_ms: 2 } });
  eq(hostMessages.map((m) => m.e.type), ["launch", "done"]);
  assert.equal(hostMessages[0].e.agent.state, "working");
  assert.equal(hostMessages[1].e.agent.result.outcome, "3 stories");
});

test("main companion entity activity is ignored by agent home", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.handleEvent({ session_id: "companion", msg: { kind: "entity_activity", entity_id: "companion", display_name: "vikram", entity_type: "agent", activity: "failed", task: null, timestamp_ms: 1 } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "entity_activity", entity_id: "vikram", display_name: "vikram", entity_type: "agent", activity: "thinking", task: null, timestamp_ms: 1 } });
  assert.equal(hostMessages.length, 0);
});

test("provider errors are humanized for the UI", () => {
  const { bridge } = loadBridge();
  assert.equal(
    bridge.internals.humanizeError("provider error: provider stream error: HTTP 503 Service Unavailable: content safety screening is temporarily unavailable"),
    "The AI provider is temporarily unavailable. Please try again."
  );
  assert.equal(bridge.internals.humanizeError("provider error: bad request"), "bad request");
});

test("startup turn provider errors do not show a failure card", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.handleEvent({ session_id: "companion", msg: { kind: "user_prompt", text: "[Companion startup] Greet the user." } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "turn_started" } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "error", message: "provider error: provider stream error: HTTP 503 Service Unavailable" } });
  assert.equal(hostMessages.some((m) => m.e && m.e.type === "error"), false);
  assert.equal(hostMessages.at(-1).e.type, "done");
});

test("voice partial, state and live events forward to the host", () => {
  const { bridge, hostMessages } = loadBridge();
  bridge.handleEvent({ session_id: "companion", msg: { kind: "voice", type: "partial", text: "hel" } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "voice", type: "state", state: "listening", mode: "handsfree" } });
  bridge.handleEvent({ session_id: "companion", msg: { kind: "live", on: true, spoken: true } });
  eq(hostMessages, [
    { kind: "voice", type: "partial", text: "hel" },
    { kind: "voice", type: "state", state: "listening", mode: "handsfree" },
    { kind: "live", on: true, spoken: true },
  ]);
});
