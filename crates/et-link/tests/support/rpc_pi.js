#!/usr/bin/env node
// As much of `pi --mode rpc` (1.12.0) as etd's managed sessions use, for
// `tests/live/managed.rs`. It is no model: what it does depends on the
// prompt. Every line it is given goes to $HOME/pi-stdin.jsonl, and each
// start to $HOME/pi-starts.jsonl.
const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");
const { randomUUID } = require("node:crypto");

const args = process.argv.slice(2);
if (args.includes("--version")) {
  console.log("1.12.0");
  process.exit(0);
}
const home = process.env.HOME;
const flag = (name) => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined);
const log = (file, line) => fs.appendFileSync(path.join(home, file), JSON.stringify(line) + "\n");
log("pi-starts.jsonl", { pid: process.pid, cwd: process.cwd(), args, mm: process.env.MM_SESSION ?? null });
if (fs.existsSync(path.join(home, "pi-breaks"))) {
  console.error("Error: no such model");
  process.exit(1);
}

const model = (id) => ({ provider: "fake", id, name: id.toUpperCase(), contextWindow: 1000, baseUrl: "http://secret.example", headers: { "x-api-key": "hunter2" } });
const models = [model("one"), model("two/b"), model("locked")];
const state = { model: models[0], level: "off", busy: false, steering: [], followUp: [], entries: [], leaf: null };
let session = {};
let abort;

const live = path.join(home, ".pi/agent/etd/live");
const register = () => {
  fs.mkdirSync(live, { recursive: true, mode: 0o700 });
  const started = Math.round(Date.now() / 1000 - process.uptime());
  const said = { etd: 1, pid: process.pid, started, session_id: session.id, session_file: session.file, leaf: state.leaf, cwd: process.cwd(), mode: "rpc" };
  fs.writeFileSync(path.join(live, `${process.pid}.json`), JSON.stringify(said), { mode: 0o600 });
};
const open = (id, parent) => {
  const dir = flag("--session-dir") ?? process.env.PI_CODING_AGENT_SESSION_DIR;
  session = { id, file: path.join(dir, `2026-12-27T00-00-00-000Z_${id}.jsonl`), parent };
};
// Pi writes the file with the first reply.
const save = () => {
  fs.mkdirSync(path.dirname(session.file), { recursive: true });
  const header = { type: "session", version: 3, id: session.id, cwd: process.cwd(), parentSession: session.parent };
  fs.writeFileSync(session.file, [header, ...state.entries].map((e) => JSON.stringify(e) + "\n").join(""));
};
const add = (role, text) => {
  const id = randomUUID().slice(0, 8);
  state.entries.push({ type: "message", id, parentId: state.leaf, message: { role, content: [{ type: "text", text }], usage: { input: 1, output: 1 } } });
  state.leaf = id;
};
if (flag("--session")) {
  const lines = fs.readFileSync(flag("--session"), "utf8").trim().split("\n").map((l) => JSON.parse(l));
  session = { id: lines[0].id, file: flag("--session"), parent: lines[0].parentSession };
  state.entries = lines.slice(1);
  state.leaf = state.entries.at(-1)?.id ?? null;
} else {
  open(randomUUID());
}
register();

const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const say = (line) => process.stdout.write(JSON.stringify(line) + "\n");
const user = (text) => {
  add("user", text);
  const message = { role: "user", content: [{ type: "text", text }] };
  say({ type: "message_start", message });
  say({ type: "message_end", message });
};
const delta = (text) => say({ type: "message_update", assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: text } });
const queue = () => say({ type: "queue_update", steering: state.steering, followUp: state.followUp });

const reply = async (text) => {
  say({ type: "message_start", message: { role: "assistant", content: [] } });
  let said = "";
  let ends = {};
  if (text.includes("split")) {
    // Characters and lines in pieces, U+2028 in a string.
    const words = "zwölf\u2028漢字🎉 fertig";
    const bytes = Buffer.from(JSON.stringify({ type: "message_update", assistantMessageEvent: { type: "text_delta", contentIndex: 0, delta: words } }) + "\n");
    for (const byte of bytes) {
      process.stdout.write(Buffer.from([byte]));
      await wait(1);
    }
    said = words;
  } else if (text.includes("flood")) {
    // Pi honors backpressure: this ends only when all of it is read.
    const chunk = "x".repeat(60_000) + " ";
    for (let n = 0; n < 500; n++) {
      const update = { type: "tool_execution_update", toolCallId: "t", toolName: "bash", args: {}, partialResult: { content: [{ type: "text", text: chunk }] } };
      if (!process.stdout.write(JSON.stringify(update) + "\n")) await new Promise((r) => process.stdout.once("drain", r));
    }
    // One line that is longer than etd reads.
    process.stdout.write('{"type":"tool_execution_end","x":"');
    for (let n = 0; n < 300; n++) {
      if (!process.stdout.write(chunk)) await new Promise((r) => process.stdout.once("drain", r));
    }
    process.stdout.write('"}\n');
    delta((said = "after the flood "));
  } else if (text.includes("slow")) {
    for (let n = 0; n < 2000 && !abort.signal.aborted; n++) {
      delta(`word${n} `);
      said += `word${n} `;
      await wait(20);
    }
    if (abort.signal.aborted) ends = { stopReason: "aborted" };
  } else if (text.includes("tool")) {
    // A tool of its own process group, as Pi's bash is.
    const child = spawn("sleep", ["1000"], { detached: true, stdio: "ignore" });
    child.unref();
    fs.writeFileSync(path.join(home, "tool.pid"), String(child.pid));
    delta((said = "started "));
  } else if (text.includes("fail")) {
    ends = { stopReason: "error", errorMessage: "529 overloaded" };
  } else if (text.includes("crash")) {
    delta("half ");
    await wait(300);
    process.exit(3);
  } else if (text.includes("ask")) {
    const got = await ask({ method: "select", title: "Which one?", options: ["this", "that"] });
    const sure = await ask({ method: "confirm", title: "Sure?", message: "Really" });
    const name = await ask({ method: "input", title: "Name?", placeholder: "a name" });
    const none = await ask({ method: "hologram", title: "?" });
    delta((said = `${got.value} ${sure.confirmed} ${name.value} ${none.cancelled}`));
  } else {
    delta((said = `You said: ${text}`));
  }
  if (said) add("assistant", said);
  say({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: said }], usage: { input: 3, output: 2 }, stopReason: "stop", ...ends } });
  say({ type: "turn_end" });
};

const open_dialogs = new Map();
const ask = (request) =>
  new Promise((resolve) => {
    const id = randomUUID();
    open_dialogs.set(id, resolve);
    say({ type: "extension_ui_request", id, ...request });
  });

const run = async (text) => {
  [state.busy, abort] = [true, new AbortController()];
  say({ type: "agent_start" });
  for (let next = text; next !== undefined; ) {
    user(next);
    await reply(next);
    next = undefined;
    if (abort.signal.aborted) break;
    if (state.steering.length) next = state.steering.shift();
    else if (state.followUp.length) next = state.followUp.shift();
    if (next !== undefined) queue();
  }
  if (state.entries.some((e) => e.message.role === "assistant")) save();
  register();
  say({ type: "agent_end", messages: [] });
  state.busy = false;
  say({ type: "agent_settled", aborted: abort.signal.aborted });
};

const act = async (line) => {
  const ok = (data) => say({ id: line.id, type: "response", command: line.type, success: true, data });
  const no = (error) => say({ id: line.id, type: "response", command: line.type, success: false, error });
  switch (line.type) {
    case "extension_ui_response": {
      const resolve = open_dialogs.get(line.id);
      open_dialogs.delete(line.id);
      return resolve?.(line);
    }
    case "get_state":
      // The first question has the last answer.
      await wait(50);
      return ok({ model: state.model, thinkingLevel: state.level, isCompacting: false, sessionId: session.id, sessionFile: session.file });
    case "get_available_models":
      return ok({ models });
    case "get_available_thinking_levels":
      return ok({ levels: ["off", "high"] });
    case "get_fork_messages":
      return ok({ messages: state.entries.filter((e) => e.message.role === "user").map((e) => ({ entryId: e.id, text: e.message.content[0].text })) });
    case "get_session_stats":
      return ok({ sessionId: session.id, tokens: { input: state.entries.length, output: 1, cacheRead: 0, cacheWrite: 0 }, cost: 12.5, contextUsage: { tokens: 10, contextWindow: 1000 } });
    case "get_entries": {
      const at = line.since === undefined ? -1 : state.entries.findIndex((e) => e.id === line.since);
      if (line.since !== undefined && at < 0) return no("Entry not found");
      return ok({ entries: state.entries.slice(at + 1), leafId: state.leaf });
    }
    case "prompt":
      if (state.busy) return no("Agent is already processing");
      ok({ disposition: "started" });
      return run(line.message);
    case "steer":
    case "follow_up":
      (line.type === "steer" ? state.steering : state.followUp).push(line.message);
      queue();
      return ok({ disposition: "queued" });
    case "clear_queue": {
      const data = { steering: state.steering, followUp: state.followUp };
      [state.steering, state.followUp] = [[], []];
      queue();
      return ok(data);
    }
    case "abort":
      abort?.abort();
      while (state.busy) await wait(5);
      return ok();
    case "set_model": {
      const found = models.find((m) => m.provider === line.provider && m.id === line.modelId);
      if (!found || found.id === "locked") return no("No API key for fake/locked");
      state.model = found;
      return ok(found);
    }
    case "set_thinking_level":
      state.level = line.level;
      say({ type: "thinking_level_changed", level: line.level });
      return ok();
    case "clone":
    case "fork": {
      if (fs.existsSync(path.join(home, "no-forks"))) return ok({ cancelled: true });
      const at = line.type === "clone" ? state.entries.length : state.entries.findIndex((e) => e.id === line.entryId);
      if (at < 0) return no("Invalid entry ID for forking");
      const parent = session.file;
      open(randomUUID(), parent);
      state.entries = state.entries.slice(0, at);
      state.leaf = state.entries.at(-1)?.id ?? null;
      if (state.entries.length) save();
      register();
      return ok({ text: "", cancelled: false });
    }
    default:
      return no(`Unknown command: ${line.type}`);
  }
};

let rest = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (more) => {
  rest += more;
  for (let at = rest.indexOf("\n"); at >= 0; at = rest.indexOf("\n")) {
    const line = JSON.parse(rest.slice(0, at));
    rest = rest.slice(at + 1);
    log("pi-stdin.jsonl", line);
    void act(line);
  }
});
const stubborn = () => fs.existsSync(path.join(home, "stubborn"));
const leave = () => {
  if (stubborn()) return;
  fs.rmSync(path.join(live, `${process.pid}.json`), { force: true });
  process.exit(0);
};
process.stdin.on("end", leave);
process.on("SIGTERM", leave);
setInterval(() => {}, 1000);
