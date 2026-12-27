// As much of Pi's extension API (1.12.0) as etd's extension uses, for
// `tests/live.rs`: the test raises the events, and this says what the
// extension did. Lines of JSON on stdin and stdout.
import { createInterface } from "node:readline";

const say = (line) => process.stdout.write(JSON.stringify(line) + "\n");
const handlers = new Map();
const bus = new Map();
const state = { idle: true, pending: false };
let choose;

const ctx = {
  mode: "tui",
  hasUI: true,
  cwd: "/w",
  model: { provider: "fake", id: "model" },
  sessionManager: { getSessionId: () => process.env.FAKE_SESSION, getSessionFile: () => undefined, getLeafId: () => "e1" },
  isIdle: () => state.idle,
  hasPendingMessages: () => state.pending,
  getContextUsage: () => ({ tokens: 10, contextWindow: 100, percent: 10 }),
  abort: () => say({ t: "abort" }),
  ui: {
    select: (title, choices, { signal }) =>
      new Promise((resolve) => {
        choose = resolve;
        signal.addEventListener("abort", () => {
          say({ t: "dismissed", title });
          resolve(undefined);
        });
      }),
  },
};

const fire = (event, data) => {
  for (const handler of handlers.get(event) ?? []) handler({ type: event, ...data }, ctx);
};

const pi = {
  on: (event, handler) => handlers.set(event, [...(handlers.get(event) ?? []), handler]),
  events: { on: (event, handler) => bus.set(event, handler) },
  registerFlag: () => {},
  getFlag: () => false,
  // Pi raises `input` a little later, and never says an error here.
  sendUserMessage: (text, options) => {
    say({ t: "sent", text, options: options ?? null });
    setImmediate(() => fire("input", { text, source: "extension" }));
  },
};

(await import(process.argv[2])).default(pi);

for await (const line of createInterface({ input: process.stdin })) {
  const told = JSON.parse(line);
  if (told.on) fire(told.on, told.event);
  if (told.set) Object.assign(state, told.set);
  if (told.ask) bus.get("etd:ask")({ ...told.ask, answered: (result) => say({ t: "answered", result }) });
  if (told.select) choose(told.select);
  if (told.flood) {
    const start = performance.now();
    for (let n = 0; n < told.times; n++) fire("message_update", told.flood);
    say({ t: "flooded", ms: performance.now() - start });
  }
}
process.exit(0);
