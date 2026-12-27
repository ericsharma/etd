// etd's Pi extension (etd 005, docs/PI.md). It tells etd which Pi process
// writes which session file, and which entry of it Pi is at: the branch that
// the Logbook shows. It writes one small file of its own,
// <agent dir>/etd/live/<pid>.json, while Pi runs, and removes it when Pi
// quits. It sends nothing anywhere, installs nothing, and changes nothing of
// Pi's: not its settings, its session files or what a project is trusted
// with. `etd agents setup pi` shows it, `--write` installs it in
// <agent dir>/extensions, `--undo` removes it again.
import { mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

/** What etd reads. A new field is fine; another meaning is a new number. */
const FORMAT = 1;

export default function etd(pi: any) {
  const agentDir = process.env.PI_CODING_AGENT_DIR || join(homedir(), ".pi", "agent");
  const dir = join(agentDir, "etd", "live");
  const file = join(dir, `${process.pid}.json`);
  // etd compares it with the process's own start: a pid that another
  // process has now is not this one.
  const started = Math.round(Date.now() / 1000 - process.uptime());

  const write = (ctx: any, reason: string) => {
    try {
      const session = ctx.sessionManager;
      const registration = {
        etd: FORMAT,
        pid: process.pid,
        started,
        session_id: session.getSessionId() ?? null,
        // None: `--no-session`, which keeps no history.
        session_file: session.getSessionFile() ?? null,
        leaf: session.getLeafId() ?? null,
        cwd: ctx.cwd ?? process.cwd(),
        mode: ctx.mode ?? null,
        reason,
        updated: Date.now(),
      };
      mkdirSync(dir, { recursive: true, mode: 0o700 });
      const part = `${file}.part`;
      writeFileSync(part, JSON.stringify(registration) + "\n", { mode: 0o600 });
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
}
