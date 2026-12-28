// For Pi in RPC mode: the desk's tools, and a provider on this machine alone.
import { createServer } from "node:http";
import { desk, model, schema, tools } from "./steps.mjs";

export default async function (pi) {
  for (const [name, properties] of Object.entries(tools)) {
    pi.registerTool({
      name,
      label: name,
      description: name,
      parameters: schema(properties),
      execute: async (call, args) => ({ content: [{ type: "text", text: JSON.stringify(await desk({ is: "tool", call, tool: name, ...args })) }], details: {} }),
    });
  }
  const text = (content) => (typeof content === "string" ? content : (content ?? []).map((c) => c.text ?? "").join(""));
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    const { messages } = JSON.parse(body);
    const results = messages.filter((m) => m.role === "tool").map((m) => text(m.content));
    const said = messages.at(-1).role === "tool" && results.at(-1).includes('"parked"') ? { words: "The owner has it." } : await model(results);
    if (said.refused) {
      response.writeHead(400, { "content-type": "application/json" });
      return response.end(JSON.stringify({ error: { message: said.refused } }));
    }
    response.writeHead(200, { "content-type": "text/event-stream" });
    const send = (choices, more) => response.write(`data: ${JSON.stringify({ id: "x", object: "chat.completion.chunk", model: "steps", choices, ...more })}\n\n`);
    if (said.tool) {
      const call = { index: 0, id: `call_${Date.now()}`, type: "function", function: { name: said.tool, arguments: JSON.stringify(said.args) } };
      send([{ index: 0, delta: { role: "assistant", tool_calls: [call] }, finish_reason: null }]);
    } else {
      send([{ index: 0, delta: { role: "assistant", content: said.words }, finish_reason: null }]);
    }
    send([{ index: 0, delta: {}, finish_reason: said.tool ? "tool_calls" : "stop" }]);
    send([], { usage: { prompt_tokens: 1000, completion_tokens: 100, total_tokens: 1100 } });
    response.end("data: [DONE]\n\n");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  server.unref();
  pi.registerProvider("fake", {
    name: "Fake",
    baseUrl: `http://127.0.0.1:${server.address().port}/v1`,
    apiKey: "none",
    api: "openai-completions",
    models: [
      {
        type: "chat",
        id: "steps",
        name: "Steps",
        reasoning: false,
        input: ["text"],
        cost: { input: 1, output: 5, cacheRead: 0, cacheWrite: 0 },
        contextWindow: 128000,
        maxTokens: 1000,
      },
    ],
  });
}
