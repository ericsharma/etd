// What the two workers share: the model, which is a list of steps, and the
// way to the desk (`desk.rs`).
import { execFile } from "node:child_process";
import { appendFileSync, existsSync, readFileSync, rmSync } from "node:fs";
import { join } from "node:path";

const { PI_WORLD, PI_DESK, PI_STEPS, PI_EPOCH } = process.env;
export const world = (name) => join(PI_WORLD, name);
const steps = JSON.parse(PI_STEPS);
let asked = 0;

// The desk is a child of this process: a crash there ends this one too.
export const desk = (request) =>
  new Promise((resolve, reject) => {
    const out = world(`answer-${process.pid}-${asked++}.json`);
    const env = { ...process.env, PI_EPOCH, PI_CALL: JSON.stringify(request), PI_OUT: out };
    execFile(PI_DESK, ["--exact", "desk_process"], { env }, (error) => {
      if (error) return reject(error);
      const answer = JSON.parse(readFileSync(out, "utf8"));
      rmSync(out);
      resolve(answer);
    });
  });

// The next step after `results` (the texts of all tool results), else words.
// One that was cut off or parked is asked for again, as a new call.
const parse = (text) => {
  try {
    return JSON.parse(text).is;
  } catch {
    return "cut off";
  }
};
const next = (results) => {
  const said = results.map(parse);
  return said.includes("stop") ? undefined : steps[said.filter((is) => is === "ok" || is === "refused").length];
};

// One request to the model, paid through the desk.
export const model = async (results) => {
  const taken = await desk({ is: "reserve", input: 1000, output: 1000 });
  if (taken.is !== "ok") return { refused: taken.why };
  dies("model", "after");
  await desk({ is: "settle", id: Number(taken.text), input: 1000, output: 100 });
  const step = next(results);
  if (!step) return { words: "That is all." };
  const { tool, ...args } = step;
  return { tool, args };
};

export const tools = {
  task_read: {},
  run: { command: { type: "string" } },
  push: {},
  ask: { question: { type: "string" } },
  deliver: { note: { type: "string" } },
  block: { why: { type: "string" } },
};
export const schema = (properties) => ({ type: "object", properties, required: Object.keys(properties), additionalProperties: false });

export const dies = (what, at) => {
  const file = world("crash.json");
  if (!existsSync(file)) return;
  const [tool, point] = JSON.parse(readFileSync(file, "utf8"));
  if (tool !== what || point !== at) return;
  rmSync(file);
  appendFileSync(world("crashes.jsonl"), JSON.stringify(at) + "\n");
  process.kill(process.pid, "SIGKILL");
};
