// Runs Pi in RPC mode as etd's managed sessions do: it starts it, says one
// thing and waits until Pi has settled. After a crash the next one opens the
// same session file and has to say something again: Pi goes on with nothing by
// itself. Run by `real.rs`.
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, writeFileSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { world } from "./steps.mjs";

const sessions = world("sessions");
mkdirSync(sessions, { recursive: true });
const file = readdirSync(sessions, { recursive: true }).find((f) => f.endsWith(".jsonl"));
const args = [process.env.PI_CLI, "--mode", "rpc", "--no-approve", "--offline", "--no-mcp", "--no-context-files", "--no-skills", "--no-builtin-tools"];
args.push("-e", world("extension.mjs"), "--provider", "fake", "--model", "steps", "--session-dir", sessions);
if (file) args.push("--session", join(sessions, file));
const pi = spawn(process.execPath, args, { stdio: ["pipe", "pipe", "inherit"], cwd: world("checkout") });
const say = (line) => pi.stdin.write(JSON.stringify(line) + "\n");
pi.on("exit", (code, signal) => process.exit(signal ? 9 : code));

let rest = "";
pi.stdout.setEncoding("utf8").on("data", (more) => {
  const lines = (rest + more).split("\n");
  rest = lines.pop();
  for (const line of lines) {
    const { type, success, error } = JSON.parse(line);
    if (type === "response" && !success) throw new Error(error);
    if (type !== "agent_settled") continue;
    if (existsSync(`/proc/${pi.pid}/status`)) {
      const rss = Number(/VmRSS:\s+(\d+)/.exec(readFileSync(`/proc/${pi.pid}/status`, "utf8"))[1]) * 1024;
      writeFileSync(world("usage.json"), JSON.stringify({ rss }));
    }
    pi.stdin.end();
  }
});
say({ id: "p", type: "prompt", message: file ? "Go on with your task." : "Do your task." });
