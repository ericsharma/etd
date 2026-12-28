// A worker on Pi Durable: its conversation, calls and waits are in SQLite, and
// it goes on with them by itself. Run by `real.rs`.
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { BACKGROUND_CONTEXT as context } from "@earendil-works/chord/context";
import { createModels, fauxAssistantMessage, fauxProvider, fauxText, fauxToolCall } from "@earendil-works/pi-ai";
import { createRegistry, defineExtension, defineSignal, defineTool, Harness } from "@earendil-works/pi-durable";
import { openNodeSqliteStorage } from "@earendil-works/pi-durable/storage/sqlite/node";
import { desk, dies, model, schema, tools, world } from "./steps.mjs";

const Answered = defineSignal({ name: "board.answered", version: 1, schema: schema({}) });
const text = (answer) => [{ type: "text", text: JSON.stringify(answer) }];

const board = Object.entries(tools).map(([name, properties]) =>
  defineTool({
    name,
    description: name,
    parameters: schema(properties),
    ...(process.env.PI_REPLAY ? { replay: "safe" } : {}),
    execute: async (args, api) => {
      const answer = await desk({ is: "tool", call: String(api.taskId), tool: name, ...args });
      if (answer.is === "parked") {
        writeFileSync(world("parked.json"), JSON.stringify(api.taskId));
        return { kind: "sleep", signals: [Answered.key("answer")] };
      }
      return { output: text(answer), isError: answer.is !== "ok", control: answer.is === "stop" ? { terminate: true } : undefined };
    },
  }),
);

const faux = fauxProvider();
const results = (messages) => messages.filter((m) => m.role === "toolResult").map((m) => m.content.map((c) => c.text ?? "").join(""));
const answer = async ({ messages }) => {
  faux.appendResponses([answer]);
  const said = await model(results(messages));
  if (said.refused) return fauxAssistantMessage([], { stopReason: "error", errorMessage: said.refused });
  return said.tool ? fauxAssistantMessage([fauxToolCall(said.tool, said.args)], { stopReason: "toolUse" }) : fauxAssistantMessage([fauxText(said.words)]);
};
faux.setResponses([answer]);
const models = createModels();
models.setProvider(faux.provider);
const registry = createRegistry();
registry.install(defineExtension({ name: "board", tools: board }));

const storage = await openNodeSqliteStorage(world("durable.sqlite"));
const settings = { retry: { maxRetries: 2, baseDelayMs: 10 }, toolExecution: "sequential" };
const harness = await Harness.open(storage, { models, registry, settings }, context);
const { provider, id: modelId } = faux.getModel();
const root = await harness.root(context, { agent: { model: { provider, modelId } } });
// The same after a restart: one submission for one run of the task.
const submission = await root.submit({ type: "input", content: "Do your task.", requestId: "task-1" }, context);
// `real.rs` starts it with a parked question only once that is answered.
if (existsSync(world("parked.json"))) {
  const task = JSON.parse(readFileSync(world("parked.json"), "utf8"));
  dies("signal", "before");
  appendFileSync(world("signals.jsonl"), JSON.stringify(await harness.signal(task, Answered, "answer", {}, context)) + "\n");
  dies("signal", "after");
}
harness.resume();
let over = false;
submission.wait(context).then((end) => {
  over = true;
  writeFileSync(world("end.json"), JSON.stringify(end));
});
// Until it is done, or everything waits for the owner.
while (!over && (harness.wake().active || harness.wake().at !== undefined)) await new Promise((resolve) => setTimeout(resolve, 10));
writeFileSync(world("usage.json"), JSON.stringify({ rss: process.memoryUsage().rss, model: await harness.usage(context) }));
await harness.close(context);
process.exit(0);
