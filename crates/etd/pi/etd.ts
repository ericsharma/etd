// etd's Pi extension (etd 005, docs/PI.md). It tells etd which Pi process
// writes which session file, and which entry of it Pi is at: the branch that
// the Logbook shows. It writes one small file of its own,
// <agent dir>/etd/live/<pid>.json, while Pi runs, and removes it when Pi
// quits.
//
// For the live view (etd 006, docs/PROTOCOL.md "Live sessions") a Pi in a
// terminal also connects to etd's socket, <agent dir>/etd/etd.sock, which
// only this user reaches. It says there what Pi does now: the reply as it
// comes, tool calls without their output, tokens, questions. Never the
// thinking. And it gives Pi what the owner sends from a device of theirs: a
// prompt, a steer, a follow-up, a stop, an answer to a question. Nothing
// else goes in: no command, no setting, no key. With no etd there, or one
// that does not take it, Pi runs as it does without this.
//
// It sends nothing to any other place, installs nothing, and changes nothing
// of Pi's: not its settings, its session files or what a project is trusted
// with. `etd agents setup pi` shows it, `--write` installs it in
// <agent dir>/extensions, `--undo` removes it again.
import { randomUUID } from "node:crypto";
import { mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { connect } from "node:net";
import { homedir } from "node:os";
import { join } from "node:path";

/** What etd reads. A new field is fine; another meaning is a new number. */
const FORMAT = 1;
/** The version of the lines on the socket. */
const LIVE = 1;

export default function etd(pi: any) {
  const agentDir = process.env.PI_CODING_AGENT_DIR || join(homedir(), ".pi", "agent");
  const dir = join(agentDir, "etd", "live");
  const file = join(dir, `${process.pid}.json`);
  // etd compares it with the process's own start: a pid that another
  // process has now is not this one.
  const started = Math.round(Date.now() / 1000 - process.uptime());

  const registration = (ctx: any) => {
    const session = ctx.sessionManager;
    return {
      etd: FORMAT,
      pid: process.pid,
      started,
      session_id: session.getSessionId() ?? null,
      // None: `--no-session`, which keeps no history.
      session_file: session.getSessionFile() ?? null,
      leaf: session.getLeafId() ?? null,
      cwd: ctx.cwd ?? process.cwd(),
      mode: ctx.mode ?? null,
    };
  };
  const write = (ctx: any, reason: string) => {
    try {
      mkdirSync(dir, { recursive: true, mode: 0o700 });
      const part = `${file}.part`;
      writeFileSync(part, JSON.stringify({ ...registration(ctx), reason, updated: Date.now() }) + "\n", { mode: 0o600 });
      renameSync(part, file);
    } catch {
      // etd then says what it cannot do for this Pi; Pi goes on.
    }
  };
  const clear = () => {
    try {
      rmSync(file, { force: true });
    } catch {
      // etd removes it once the process is gone.
    }
  };

  // Each start: Pi's own, `/reload`, `/new`, `/resume` and `/fork`.
  pi.on("session_start", async (event: any, ctx: any) => write(ctx, event?.reason ?? "startup"));
  // Another entry selected, with no new line in the file.
  pi.on("session_tree", async (_event: any, ctx: any) => write(ctx, "tree"));
  pi.on("session_compact", async (_event: any, ctx: any) => write(ctx, "compact"));
  pi.on("turn_end", async (_event: any, ctx: any) => write(ctx, "turn"));
  pi.on("agent_settled", async (_event: any, ctx: any) => write(ctx, "settled"));
  // The others start a session again right after.
  pi.on("session_shutdown", async (event: any) => {
    if (event?.reason === "quit") clear();
  });
  process.once("exit", clear);

  live(pi, join(agentDir, "etd", "etd.sock"), registration);
}

/** A command that etd gave, until Pi has said what came of it. */
interface Given {
  id: string;
  kind: string;
  text: string;
  /** `sent`: Pi has not shown it anywhere yet. */
  is: "sent" | "queued" | "started";
}

interface Question {
  origin: string;
  title: string;
  text?: string;
  choices: string[];
  /** Milliseconds; 5 minutes, at most 10. */
  timeout?: number;
}

/** `choice` null: no answer. It is never a yes. */
type Answered = { choice: number; how: "answered"; by: "terminal" | "app" } | { choice: null; how: string };

interface Open extends Question {
  id: string;
  expires: number;
  close: (how: string, choice?: number, by?: "terminal" | "app") => boolean;
}

const CAN = ["prompt", "steer", "follow_up", "stop", "answer"];
/** Unsent bytes at which the connection is given up: Pi never waits for etd. */
const FULL = 1 << 20;
/** As much of one reply as etd follows. */
const REPLY = 256 * 1024;
/** Between two tries to reach etd, in milliseconds. */
const SOON = 1000;
const LATE = 30_000;
/** After Pi took a prompt and began nothing for so long, nobody knows. */
const NOTHING = 10_000;

function live(pi: any, path: string, registration: (ctx: any) => any) {
  let ctx: any;
  let socket: any;
  let welcome = false;
  let over = true;
  let asks = false;
  let wait = SOON;
  let timer: any;
  let poll: any;

  let busy = false;
  let compacting = false;
  let dialog: string | null = null;
  let pending = false;
  const usage = { input: 0, output: 0 };
  const reply = { id: 0, text: "", block: -1, writing: false };
  const tools = new Map<string, { name: string; title: string | null; lines: number; said: number }>();
  let given: Given[] = [];
  const seen = new Set<string>();
  const questions = new Map<string, Open>();

  const say = (line: any) => {
    if (!welcome || !socket) return;
    if (socket.writableLength > FULL) {
      // It connects again, and etd starts from what is so then.
      socket.destroy();
      return;
    }
    socket.write(JSON.stringify(line) + "\n");
  };
  const word = (id: string, is: string, more: any = {}) => say({ t: "command", id, is, ...more });

  const about = () => {
    const model = ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : null;
    const context = ctx.getContextUsage?.();
    say({ t: "about", model, context: context?.tokens ?? null, window: context?.contextWindow ?? null, ...usage });
  };
  const queue = () => {
    const now = !!ctx.hasPendingMessages();
    if (now !== pending) say({ t: "queue", pending: now });
    pending = now;
  };
  const leaf = () => say({ t: "leaf", leaf: ctx.sessionManager.getLeafId() ?? null });
  const tool = (id: string, state: string) => {
    const t = tools.get(id);
    if (t) say({ t: "tool", id, name: t.name, title: t.title, state, lines: t.lines });
  };
  const announce = (q: Open) =>
    say({ t: "ask", id: q.id, origin: q.origin, title: q.title, text: q.text ?? null, choices: q.choices, expires_ms: q.expires - Date.now() });

  /** All that is so now, for an etd that knows nothing yet. */
  const catchUp = () => {
    about();
    say({ t: "queue", pending: (pending = !!ctx.hasPendingMessages()) });
    if (dialog) say({ t: "dialog", dialog });
    if (reply.writing && reply.text) say({ t: "text", id: reply.id, add: reply.text });
    for (const id of tools.keys()) tool(id, "running");
    for (const q of questions.values()) announce(q);
  };

  const dial = () => {
    if (over || socket) return;
    const s: any = connect(path);
    socket = s;
    s.unref();
    s.setEncoding("utf8");
    let buffer = "";
    let stay = true;
    s.on("connect", () => {
      s.write(JSON.stringify({ t: "hello", v: LIVE, can: CAN, busy, ...registration(ctx) }) + "\n");
    });
    s.on("data", (chunk: string) => {
      buffer += chunk;
      for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 1);
        try {
          const told = JSON.parse(line);
          if (told.t === "welcome") {
            [welcome, wait] = [true, SOON];
            catchUp();
          } else if (told.t === "no") {
            stay = !!told.again;
            s.destroy();
          } else if (welcome) {
            act(told);
          }
        } catch {
          // A line that is none, or Pi has no such session any more.
        }
      }
      if (buffer.length > FULL) s.destroy();
    });
    s.on("error", () => {});
    s.on("close", () => {
      if (socket !== s) return;
      [socket, welcome] = [undefined, false];
      // The ids were that connection's; etd says `unknown` for them.
      given = [];
      seen.clear();
      if (over || !stay) return;
      timer = setTimeout(dial, wait);
      timer.unref?.();
      wait = Math.min(wait * 2, LATE);
    });
  };

  const act = (told: any) => {
    // Never twice, whatever etd does.
    if (typeof told.id !== "string" || seen.has(told.id)) return;
    seen.add(told.id);
    const no = (why: string) => word(told.id, "refused", { why });
    if (told.t === "answer") {
      const q = questions.get(told.question);
      if (!q) return no("no_question");
      if (Date.now() >= q.expires) return no("expired");
      if (!Number.isInteger(told.choice) || !(told.choice in q.choices)) return no("bad_choice");
      q.close("answered", told.choice, "app");
      return word(told.id, "done");
    }
    if (told.t !== "do") return no("unsupported");
    const idle = ctx.isIdle();
    if (told.kind === "stop") {
      if (idle) return no("idle");
      given.push({ id: told.id, kind: "stop", text: "", is: "started" });
      word(told.id, "started");
      ctx.abort();
      return;
    }
    const how = { prompt: undefined, steer: "steer", follow_up: "followUp" } as any;
    if (!(told.kind in how) || typeof told.text !== "string") return no("unsupported");
    if (compacting) return no("compacting");
    // A prompt while it works, or a steer with nothing to steer, would be
    // another thing than the owner meant.
    if (told.kind === "prompt" ? !idle : idle) return no(idle ? "idle" : "busy");
    const command: Given = { id: told.id, kind: told.kind, text: told.text, is: "sent" };
    given.push(command);
    try {
      // Plain text: `expandPromptTemplates` stays off, so a "/" is no command.
      pi.sendUserMessage(told.text, how[told.kind] ? { deliverAs: how[told.kind] } : undefined);
    } catch {
      given = given.filter((g) => g !== command);
      no("error");
    }
  };

  const ask = (question: Question): Promise<Answered> =>
    new Promise((resolve) => {
      const choices = question.choices;
      const good = Array.isArray(choices) && choices.length > 0 && choices.length <= 10 && new Set(choices).size === choices.length;
      if (!asks || !ctx?.hasUI || !good || questions.size >= 4 || !choices.every((c) => typeof c === "string")) {
        return resolve({ choice: null, how: "cancelled" });
      }
      const ms = Math.min(Math.max(question.timeout ?? 300_000, 1000), 600_000);
      const shut = new AbortController();
      const open: Open = {
        ...question,
        origin: String(question.origin || "extension"),
        title: String(question.title || "").slice(0, 2000),
        id: randomUUID(),
        expires: Date.now() + ms,
        // The first one counts: the terminal, a device, or the time.
        close: (how, choice, by) => {
          if (!questions.delete(open.id)) return false;
          clearTimeout(late);
          shut.abort();
          say({ t: "asked", id: open.id, how });
          resolve(how === "answered" ? { choice: choice!, how, by: by! } : { choice: null, how });
          return true;
        },
      };
      const late = setTimeout(() => open.close("expired"), ms);
      late.unref?.();
      questions.set(open.id, open);
      announce(open);
      const title = open.text ? `${open.title}\n${open.text}` : open.title;
      Promise.resolve(ctx.ui.select(title, choices, { signal: shut.signal, timeout: ms })).then(
        (chosen: string | undefined) => {
          const at = chosen === undefined ? -1 : choices.indexOf(chosen);
          if (at >= 0) open.close("answered", at, "terminal");
          else open.close(Date.now() >= open.expires - 100 ? "expired" : "cancelled");
        },
        () => open.close("cancelled"),
      );
    });
  // For another extension: `pi.events.emit("etd:ask", { origin, title,
  // choices, timeout, answered: (result) => … })`.
  pi.events?.on?.("etd:ask", (question: any) => {
    if (typeof question?.answered === "function") ask(question).then(question.answered);
  });
  pi.registerFlag?.("etd-ask", {
    description: "Give the model a tool, ask_owner, that asks you a question here and in the E.T. app",
    type: "boolean",
    default: false,
  });
  const giveTool = () =>
    pi.registerTool({
      name: "ask_owner",
      label: "Ask the owner",
      description:
        "Ask the owner of this machine to choose one of a few answers, in the terminal and on their phone. " +
        "It can end with no answer. No answer is never a permission.",
      parameters: {
        type: "object",
        properties: {
          question: { type: "string", description: "One question, at most 300 characters" },
          choices: { type: "array", items: { type: "string" }, minItems: 2, maxItems: 10, description: "The answers to choose from" },
        },
        required: ["question", "choices"],
      },
      execute: async (_id: string, params: any) => {
        const got = await ask({ origin: "ask_owner", title: params.question, choices: params.choices });
        const text =
          got.choice === null
            ? `No answer (${got.how}). This is not a permission: do nothing that needed one.`
            : `The owner chose: ${params.choices[got.choice]}`;
        return { content: [{ type: "text", text }], details: got };
      },
    });

  const textOf = (content: any): string => {
    if (typeof content === "string") return content;
    if (!Array.isArray(content)) return "";
    return content.flatMap((c: any) => (c?.type === "text" ? [c.text ?? ""] : [])).join("\n\n");
  };
  const linesOf = (result: any) => {
    const text = textOf(result?.content);
    return text ? text.trimEnd().split("\n").length : 0;
  };
  const add = (text: string) => {
    if (reply.text.length < REPLY) reply.text += text;
    say({ t: "text", id: reply.id, add: text });
  };
  const waits = (text: string, is: string) => given.find((g) => g.kind !== "stop" && g.is === is && g.text === text);

  // Pi waits for a handler: none of these waits for anything, and an error in
  // one is not Pi's.
  const on = (event: string, handle: (event: any) => void) =>
    pi.on(event, (event: any, now: any) => {
      ctx = now;
      try {
        handle(event);
      } catch {
        // The view misses something; Pi goes on.
      }
    });

  on("session_start", () => {
    // One that etd started itself (etd 007) has no terminal: etd shows its
    // dialogs, and hears the rest from Pi's own RPC mode.
    asks = ctx.mode === "tui" || ctx.mode === "rpc";
    if (!asks) return;
    if (pi.getFlag?.("etd-ask")) giveTool();
    if (ctx.mode === "rpc") return;
    [over, busy] = [false, !ctx.isIdle()];
    poll = setInterval(() => {
      try {
        if (busy) queue();
      } catch {
        // Pi has another session now.
      }
    }, 1000);
    poll.unref?.();
    dial();
  });
  on("session_shutdown", () => {
    [over, asks] = [true, false];
    clearTimeout(timer);
    clearInterval(poll);
    for (const q of [...questions.values()]) q.close("disconnected");
    socket?.end();
  });

  on("agent_start", () => {
    if (!busy) {
      [usage.input, usage.output] = [0, 0];
      tools.clear();
    }
    [busy, compacting] = [true, false];
    say({ t: "run", busy: true });
  });
  // Not `agent_end`: Pi can go on after it (a retry, a compaction, a
  // follow-up).
  on("agent_settled", (event) => {
    [busy, compacting] = [false, false];
    const aborted = !!event?.aborted;
    [reply.writing, reply.text] = [false, ""];
    tools.clear();
    queue();
    leaf();
    about();
    say({ t: "run", busy: false, aborted });
    given = given.filter((g) => {
      if (g.is === "started") word(g.id, "done", { aborted });
      // On its way still, or in Pi's queue: it starts another run.
      else if (g.is === "sent" || pending) return true;
      // An abort puts what was queued back in the editor. Else another
      // extension took it, or changed its text: nobody knows.
      else word(g.id, aborted ? "dropped" : "unknown");
      return false;
    });
  });
  on("input", (event) => {
    if (event.source !== "extension") return;
    const command = waits(event.text, "sent");
    if (!command) return;
    command.is = "queued";
    word(command.id, "queued");
    const nothing = setTimeout(() => {
      try {
        // No model, no login: Pi took it and began nothing.
        if (command.is === "queued" && given.includes(command) && ctx.isIdle() && !ctx.hasPendingMessages()) word(command.id, "unknown");
      } catch {
        // Pi has another session now.
      }
    }, NOTHING);
    nothing.unref?.();
  });

  on("message_start", (event) => {
    compacting = false;
    if (event.message?.role === "assistant") {
      [reply.id, reply.text, reply.block, reply.writing] = [reply.id + 1, "", -1, true];
    } else if (event.message?.role === "user") {
      const text = textOf(event.message.content);
      const command = waits(text, "queued") ?? waits(text, "sent");
      if (command) {
        command.is = "started";
        word(command.id, "started");
      }
      queue();
    }
  });
  on("message_update", (event) => {
    const update = event.assistantMessageEvent;
    // Only this: what it thinks stays in Pi.
    if (update?.type !== "text_delta" || !update.delta) return;
    const next = reply.block >= 0 && update.contentIndex !== reply.block;
    reply.block = update.contentIndex ?? 0;
    add(next ? `\n\n${update.delta}` : update.delta);
  });
  on("message_end", (event) => {
    if (event.message?.role !== "assistant") return;
    if (!reply.text) {
      const text = textOf(event.message.content);
      if (text) add(text);
    }
    reply.writing = false;
    const used = event.message.usage;
    usage.input += (used?.input ?? 0) + (used?.cacheRead ?? 0) + (used?.cacheWrite ?? 0);
    usage.output += used?.output ?? 0;
    say({ t: "text_end", id: reply.id });
  });
  on("turn_end", (event) => {
    if (event.messageEntryId && reply.text) say({ t: "entry", id: reply.id, entry: event.messageEntryId });
    queue();
    leaf();
    about();
  });

  on("tool_execution_start", (event) => {
    const args = event.args ?? {};
    const title = [args.command, args.path, args.file_path, args.pattern, args.query, args.url].find((a) => typeof a === "string") ?? null;
    // Cut between words, so that half of a secret is not taken for none.
    const short = title && title.length > 2000 ? title.slice(0, 2000).replace(/\S*$/, "") : title;
    tools.set(event.toolCallId, { name: event.toolName, title: short, lines: 0, said: Date.now() });
    tool(event.toolCallId, "running");
  });
  on("tool_execution_update", (event) => {
    const t = tools.get(event.toolCallId);
    if (!t || Date.now() - t.said < 250) return;
    [t.lines, t.said] = [linesOf(event.partialResult), Date.now()];
    tool(event.toolCallId, "running");
  });
  on("tool_execution_end", (event) => {
    const t = tools.get(event.toolCallId);
    if (!t) return;
    t.lines = linesOf(event.result) || t.lines;
    tool(event.toolCallId, event.isError ? "failed" : "done");
    tools.delete(event.toolCallId);
  });

  on("session_before_compact", () => void (compacting = true));
  on("session_compact", () => {
    compacting = false;
    leaf();
    about();
  });
  on("session_compact_failed", () => void (compacting = false));
  on("session_tree", leaf);
  on("model_select", about);
  // A dialog of another extension. Our own is a question.
  on("ui_prompt_start", (event) => {
    if ([...questions.values()].some((q) => (event.title ?? "").startsWith(q.title))) return;
    say({ t: "dialog", dialog: (dialog = event.kind ?? "custom") });
  });
  on("ui_prompt_end", () => {
    if (dialog) say({ t: "dialog", dialog: (dialog = null) });
  });
}
