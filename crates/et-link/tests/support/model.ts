// A model provider on this machine alone, for `the_real_pi` in
// `tests/live.rs`: Pi asks it as it asks any OpenAI-compatible one. What it
// answers depends on the last thing that was said.
import { createServer } from "node:http";

const answer = (messages: any[]) => {
  const last = messages[messages.length - 1];
  const said = typeof last.content === "string" ? last.content : (last.content ?? []).map((c: any) => c.text ?? "").join("");
  if (last.role === "tool") return { words: said.startsWith("The owner") ? [said] : ["The", "command", "ran."], wait: 1 };
  if (said.includes("run it")) return { call: ["bash", { command: "echo one; echo two" }], words: [], wait: 1 };
  if (said.includes("ask me")) return { call: ["ask_owner", { question: "Which one?", choices: ["this", "that"] }], words: [], wait: 1 };
  if (said.includes("slow")) return { words: Array.from({ length: 60 }, (_, n) => `word${n}`), wait: 50 };
  return { words: ["You", "said:", said], wait: 1 };
};

export default async function (pi: any) {
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    const { words, wait, call } = answer(JSON.parse(body).messages) as any;
    response.writeHead(200, { "content-type": "text/event-stream" });
    const send = (delta: any, finish_reason: string | null = null) =>
      response.write(`data: ${JSON.stringify({ id: "x", object: "chat.completion.chunk", model: "echo", choices: [{ index: 0, delta, finish_reason }] })}\n\n`);
    send({ role: "assistant", content: "" });
    for (const word of words) {
      if (response.destroyed) return;
      send({ content: `${word} ` });
      await new Promise((resolve) => setTimeout(resolve, wait));
    }
    if (call) {
      const [name, args] = call;
      send({ tool_calls: [{ index: 0, id: "call1", type: "function", function: { name, arguments: JSON.stringify(args) } }] });
    }
    send({}, call ? "tool_calls" : "stop");
    response.write(`data: ${JSON.stringify({ id: "x", object: "chat.completion.chunk", model: "echo", choices: [], usage: { prompt_tokens: 11, completion_tokens: 7, total_tokens: 18 } })}\n\n`);
    response.end("data: [DONE]\n\n");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  server.unref();
  pi.registerProvider("fake", {
    name: "Fake",
    baseUrl: `http://127.0.0.1:${(server.address() as any).port}/v1`,
    apiKey: "none",
    api: "openai-completions",
    models: [
      {
        type: "chat",
        id: "echo",
        name: "Echo",
        reasoning: false,
        input: ["text"],
        cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
        contextWindow: 128000,
        maxTokens: 8192,
      },
    ],
  });
}
