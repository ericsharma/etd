# Pi

[Pi](https://docs.earendil.com/pi/latest/cli) is an optional sixth terminal agent (plan 005, Board #359). A machine without Pi works as before. Checked with Pi 1.12.0 (`pi --version` prints `1.12.0`).

| What | Without etd's extension | With it |
|---|---|---|
| Pi in a terminal: keys, paste, `pi "<prompt>"` | yes | yes |
| `Agents`: installed, version, path | yes | yes |
| `AgentStatus` process | `pid`, `cwd`, `missing: ["transcript", "branch"]` | session id, `leaf`, state, model, context |
| `AgentStatus` login | Pi's providers, no plan, no limits (`usage: none`) | the same |
| Logbook: archive, overview, Read | nothing is recorded | the session file, under the capture rules |
| Live view in the app, and prompts, stops and answers from it | no | in a manymux session, since 0.0.52 |
| Reports, Autopilot | not Pi | not Pi |

## Why an extension

Pi keeps no list of what runs. Two Pi processes in one folder write two files that nobody can tell apart, and `/tree` selects another branch of a session without writing a line. Only Pi knows which file is whose, and which entry it is at. So etd ships a small extension, `crates/etd/pi/etd.ts`, that writes one file while Pi runs:

```
<agent dir>/etd/live/<pid>.json
{"etd":1,"pid":10308,"started":1798342065,"session_id":"01a2b58a-…","session_file":"<agent dir>/sessions/--w--/…_01a2b58a-….jsonl","leaf":"74f8c827","cwd":"/w","mode":"tui","reason":"startup","updated":1798342065317}
```

`<agent dir>` is `$PI_CODING_AGENT_DIR`, else `~/.pi/agent`. The extension writes it on each start of a session (Pi's own, `/reload`, `/new`, `/resume`, `/fork`), on `/tree`, after a compaction, after each turn and when Pi is idle, and removes it when Pi quits. It installs nothing, and changes nothing of Pi's: not its settings, packages or session files, and not which projects it trusts. Since 0.0.52 it also talks to etd on this machine ([the live view](#the-live-view)), and to nothing else. It goes in Pi's global extensions folder, which needs no trust.

etd believes a registration only when all of these hold (`crates/etd/src/logbook/pi.rs`):

- The file is this user's, not a link, nobody else can write it, and it is named after its `pid`. `etd` is `1`.
- The process `pid` runs Pi (its name is `pi`, or its script is in `@earendil-works/pi-coding-agent`; "pipeline" or "copilot" never is) and started within 2 s of `started`.
- `session_file` is in Pi's sessions folder (`$PI_CODING_AGENT_SESSION_DIR`, else `<agent dir>/sessions`), is named `…_<session_id>.jsonl`, and its header has that id.

A file whose process is gone, or whose pid another process has now, is removed. The manymux session is the one whose leader the process descends from, as for every agent.

## The live view

In a manymux session, the extension also connects to etd's socket, `<agent dir>/etd/etd.sock`, and the owner's devices see what Pi does as it happens and can send to it (plan 006, Board #361; the requests: [PROTOCOL.md](PROTOCOL.md#live-sessions-livesnapshot-livefollow-livecommand)). Only a Pi at a terminal does (`mode` `tui`), not `pi -p` or RPC. With no etd, or an older one, it tries again every 30 s at most, and Pi runs as before.

| Pi's event | What the app sees |
|---|---|
| `agent_start`, `agent_settled` | busy, idle. Not `agent_end`: Pi can go on after it (a retry, a compaction, a follow-up) |
| `message_update`, only `text_delta` | the reply as it comes. Thinking never leaves Pi |
| `message_end`, `turn_end` | the reply is whole; its entry in the session file; tokens |
| `tool_execution_start`, `_update`, `_end` | the tool, its command or file, how many lines, how it ended. Not its output |
| `hasPendingMessages()` | messages wait in Pi's queue |
| `ui_prompt_start`, `ui_prompt_end` | a dialog of another extension waits in the terminal |
| `session_start`, `session_shutdown` | another conversation: `/new`, `/resume`, `/fork`, `/reload` |

What a device sends:

| Command | In Pi | Its word for it |
|---|---|---|
| prompt | `sendUserMessage(text)`, only while `isIdle()` | `input`: queued; its user message: started; `agent_settled`: done |
| steer, follow-up | `sendUserMessage(text, { deliverAs })`, only while it is not idle | the same |
| stop | `abort()` | started; `agent_settled`: done, and `aborted` as Pi says |
| answer | closes the question | done |

- `sendUserMessage` returns nothing, and an error in it goes where an extension cannot see it. So the extension says only what Pi's events show. A prompt that Pi took and that begins nothing in 10 s (no model, no login) is `unknown`, not done.
- Pi expands no command or template in this text: `/new` from the app is the words "/new".
- A stop puts what waited in Pi's queue back into the editor of the terminal: such a steer or follow-up is `dropped`. It is there for whoever sits at the terminal, who can still send it.
- During a compaction Pi takes no message: `refused`, `compacting` or `busy`.
- Pi never waits for etd: with more than 1 MiB unsent, the extension drops the connection and starts again.

**Questions.** Another extension can ask the owner, in the terminal and in the app at once:

```ts
pi.events.emit("etd:ask", {
  origin: "deploy",
  title: "Ship it?",
  choices: ["yes", "no"],
  timeout: 60_000,
  answered: (got) => { /* { choice: 0, how: "answered", by: "app" } or { choice: null, how: "expired" } */ },
});
```

`choice` is null when nobody answered (`expired`, `cancelled`, `disconnected`): never take that for a yes. The time is 5 minutes, at most 10. `pi --etd-ask` gives the model a tool for it, `ask_owner`; without the flag there is no such tool.

**This is no sandbox.** An extension runs inside Pi with your rights. etd makes sure that the process at the other end is that Pi, so a program that Pi started cannot speak as Pi or answer its questions through the socket. It cannot make sure of what other extensions in Pi do, or of a program that debugs Pi as you.

## Set up

1. See what would be installed, and where:

```sh
etd agents setup pi
```

2. Install it:

```sh
etd agents setup pi --write
```

3. Start Pi again, or type `/reload` in a running one.

`etd agents status` then shows each Pi with its `session_id` and `leaf`, and an empty `missing`.

## Remove it

```sh
etd agents setup pi --undo
```

It removes only etd's own file. A running Pi keeps the extension until it quits or `/reload`; etd stops listening to it within 10 s. What the archive has stays, under its retention.

## Troubleshooting

- **`missing: ["transcript", "branch"]`, no session id**: no registration. Check that `<agent dir>/extensions/etd.ts` is there (`etd agents setup pi` names the file), that Pi was started or reloaded after the install, and that Pi and etd see the same `PI_CODING_AGENT_DIR` (etd reads the login environment's). `pi --agent-dir` is not followed: the extension writes into `$PI_CODING_AGENT_DIR`.
- **`missing: ["transcript"]` with a session id**: Pi writes its session file only with its first reply; before that there is nothing to record. `pi --no-session` keeps no file at all, and etd creates no history for it. A `--session-dir` outside Pi's sessions folder is not believed: set `PI_CODING_AGENT_SESSION_DIR` for both.
- **No live view**: the extension of an etd before 0.0.52 has none: `etd agents setup pi --write`, then `/reload`. Pi has to run in a manymux session. With `RUST_LOG=etd=debug`, etd's log says why it did not take one (`live: … not taken: …`).
- **A live view with no text**: `withheld`: the session is not recorded, or an archive gives no answer, so that is not known.
- **A file in `etd/live` stays after Pi was killed**: etd removes it on its next look (within 10 s) once the process is gone.
- **Nothing is recorded**: the capture rules apply as for any agent: a paused manymux session, the archive's retention, a folder left out, and redaction before anything is stored or sent.

## The Logbook

A Pi session file is a tree (session format 3): each entry has an `id` and a `parentId`, and the file has every branch. A reader shows one: the path from the selected entry to the root (`et-transcript`'s `Tree`). Siblings are never shown, and a `branch_summary` (another branch, summed up) is not shown either.

- **Which entry**: Pi appends an entry as a child of the selected one, which it then is, and opens a file at its last entry (`SessionManager._buildIndex`). A new line on another branch therefore selects that branch. `/tree` with no new line is only known from the extension: `AgentProcess::leaf`, which the apps give to `LogReader::select` (`Turns::select` underneath). etd reads the branch at it for a process's model and context.
- **The end of a file only**: the selected branch in it is the entries that lead to the selected one. When that entry is before what was read, etd reads the file from farther back (`branch_tail`); the app follows from an earlier byte with a new reader.
- **Another branch**: the turns are read again from the branch's lines, and a change says from which turn on they differ (`LogChange::first`).
- **Shown**: prompts, the agent's text, tool calls and their results (also a result that comes after the next prompt), stops (`aborted`), API errors, compactions. Not shown: thinking, images, the owner's own `!command`, extensions' messages.
- **Model and context**: of the last reply on the branch, tokens only. Pi's `cost` is what a provider billed, not a subscription's limit, and is not read.

## Limits

- Managed RPC sessions and reports by Pi are etd 007 and 008.
- `pi --no-session` has a live view too: it is no history, and nothing of it is kept.
- Live: images, a change of the model and `/tree` cannot be sent. If someone types the same words in the terminal at the same time, a command can be taken for them; both are said. An extension that changes a text before Pi says it leaves its command `unknown`.
- The signals and the overview's questions read new lines as they come; after `/tree` they can still name a turn of the branch that was left.
- "Send to session" reads the archive's copy, whose selected branch is the last line's: after `/tree` with no new line it sends the branch that was left.
- A gap in the archive (`etd-gap`) is shown where it is read in order; after a branch is read again it is not shown.
- Without the extension a Pi is not recorded at all, also when it is the only one in its folder.
