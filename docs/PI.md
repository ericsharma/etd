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
| A Pi without a terminal, started from the app | no | where you turn it on, since 0.0.52 |
| The Logbook's reports and findings, written by Pi | where you choose it and its model, since 0.0.52 | the same |
| Autopilot | not Pi ([why](PI-WORKER.md)) | not Pi |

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

In a manymux session, the extension also connects to etd's socket, `<agent dir>/etd/etd.sock`, and the owner's devices see what Pi does as it happens and can send to it (plan 006, Board #361; the requests: [PROTOCOL.md](PROTOCOL.md#live-sessions-livesnapshot-livefollow-livecommand)). Only a Pi at a terminal does (`mode` `tui`), not `pi -p` or RPC (etd hears its [managed sessions](#managed-sessions) another way). With no etd, or an older one, it tries again every 30 s at most, and Pi runs as before.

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

`etd agents status` then shows each Pi with its `session_id` and an empty `missing`, and with its `leaf` while no turn runs.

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

## Managed sessions

A managed session is a Pi that etd starts on this machine because you asked for it in the app (plan 007, Board #363; the requests: [PROTOCOL.md](PROTOCOL.md#managed-sessions-livestart)). It has **no terminal**: `mm ls` does not show it and nobody can attach to it. In return the app can choose its model and thinking level, fork it and answer its dialogs. A Pi in a terminal stays as it is, and is never made into one.

It is off until you turn it on, on each machine by itself:

```sh
etd agents managed on
```

`etd agents managed` lists them, `etd agents managed off` ends those that run. It needs Pi 1.12 or a later 1.x and etd's extension (`etd agents setup pi --write`), which says which session file is whose; without that nothing would be recorded.

**What runs.** `pi --mode rpc --no-approve --session-dir <Pi's own folder for it>` in the folder you chose (one in your home folder), with your login environment, as you. Your own settings, extensions, skills and login of Pi hold, as in a terminal. The project's `.pi` settings and extensions are not loaded, unless you say so for that session (`trust_project`, `--approve`). Pi reads the project's `AGENTS.md` and `CLAUDE.md` either way. The logins stay on the machine: the app gets the names of models, never an address, a header or a key.

**Its life.**

- etd owns the process: its stdin and stdout, in a process group of its own. At most 8 run at once.
- It ends when you close it, when nothing happened for 24 hours, when you turn this off, and when etd stops, also for an update. etd closes stdin and sends SIGTERM, waits 10 s (4 s when etd itself stops), then kills what is left, with the tools it started. A manymux or tmux server that a tool started stays: other sessions can be in it.
- When etd is killed, Pi's stdin ends and Pi with it. The next etd looks for one that is still there, ends it, and writes `interrupted`.
- After a crash nothing starts again. **Resume** opens the same session file in a new process and sends nothing, so a command that was cut off is not run twice. It is refused while any Pi, also in a terminal, has that session. A conversation without a reply has no file yet and cannot be resumed.
- `managed-sessions.json` in the state directory has the last 50: ids, folders, the source of a fork, the selected entry. No text.

**What etd sends to Pi** is a fixed list: `prompt`, `steer`, `follow_up`, `clear_queue`, `abort`, `set_model`, `set_thinking_level`, `fork`, `clone`, questions about its state, and answers to dialogs. There is no way through it to Pi's `bash`, `export_html`, `switch_session` or the rest. A text that begins with `/` gets a space in front, so it is text and no command.

- **Stop** closes the open dialogs, empties Pi's queue, then aborts: Pi would go on with what waits.
- A **steer** that arrives when Pi has just finished is taken back and `dropped`. Pi would keep it silently for the next run.
- **Dialogs**: `select`, `confirm`, `input` and `editor` come to the app. etd ends one a little before Pi's own time limit, and after an hour if it has none; no answer is never a yes. A dialog of another kind, with more than 50 choices or with a secret in its text field is cancelled, and a notice says so. `notify` is a notice; `setStatus`, `setWidget`, `setTitle` and `set_editor_text` are for a terminal and are left out.
- **Retries**: Pi asks the same model again by its own setting, and a notice says so. etd never changes the model or the provider, and never sends a prompt again.
- **stderr** goes to etd's log only (`RUST_LOG=etd=debug`), its end, without known secrets. The app sees it only when Pi did not start.

**A fork** copies the conversation. Both work in the same folder, and the files stay as they are: it takes back no edit. For a folder of its own, start a new session in another checkout. A session marked "do not record" is not forked; a fork has its source's name, so the mark holds for it.

**The Logbook** records a managed session as one in a terminal, under its name `managed/…`: the same redaction, folders left out, "do not record".

## Reports

An archive's reports and the meta agent's findings can be written by Pi, with a model that you choose (plan 008, Board #365). Pi is never chosen by itself: with `etd logbook writer auto` the writer is the first installed of Claude Code, Codex, Gemini CLI and Grok Build, also where Pi is the only agent. **Parts of your transcripts go to the provider that you name.** etd copies no login: Pi uses its own, on the archive machine.

**Set up**, on the archive machine:

1. See the models that this Pi can use, by their exact names:

```sh
pi --list-models
```

2. Choose one: its provider and its model, as the first two columns show them (here `openai` and `gpt-x` as an example):

```sh
etd logbook writer pi openai gpt-x
```

etd asks Pi whether it can do that, without a prompt and without cost. If not, it says why and changes nothing. Else it shows the provider, the model and the command that brings the writer before back. The next report uses it; nothing has to be started again.

**Diagnose.** This asks Pi again and changes nothing:

```sh
etd logbook writer
```

| It says | What to do |
|---|---|
| `Pi is not installed here` | `pi` has to be on the PATH of your login shell on the archive machine |
| `Pi … cannot write the reports` | etd knows Pi 1.12 and later ones of 1. Update Pi, or choose another writer |
| `Pi has no model … of … that it can use here` | the exact names are in `pi --list-models`. An empty list: `pi auth login <provider>`. A new model: `pi update --models` |
| `no model is chosen for Pi` | `logbook.json` names Pi without a model: choose again |

A report that fails says Pi's own error, in the app and in `etd logbook report --refresh`. No other agent and no other model takes over.

**Go back** to an agent, or to the first one installed:

```sh
etd logbook writer claude
```

```sh
etd logbook writer auto
```

Both forget Pi's model. Do this before you go back to an etd before 0.0.52: that one does not know Pi as a writer and takes the first one installed.

**What runs** (`crates/etd/src/logbook/pi_writer.rs`): `pi --print --mode text` with the prompt on standard input, `--provider` and `--model`, and all else shut off:

| Option | Leaves out |
|---|---|
| `--no-tools`, `--no-mcp` | every tool, MCP servers |
| `--no-extensions`, `--no-skills`, `--no-prompt-templates`, `--no-themes` | what you installed in Pi |
| `--no-context-files`, `--no-approve` | `AGENTS.md`, `CLAUDE.md`, a project's `.pi` |
| `--system-prompt`, `--append-system-prompt` | your `SYSTEM.md` and `APPEND_SYSTEM.md`, which `--no-context-files` does not |
| `--no-session` | a session file |
| `--offline` | installing packages at its start, and refreshing the lists of models. Requests to the model go out |

- Before the first text of a run, etd asks this Pi for its version, for each of these options in `--help`, and for the exact model in `--list-models`. When one is missing, Pi gets nothing. This matters for the model: Pi takes the most similar name it knows, and sends an unknown one as it is.
- As for the other writers: known secrets are taken out, each text stands in a block it cannot end, one time limit for all (5 minutes for a digest, 10 for a report), at most 4 MiB of answer, the whole process group ends with it, and an answer that is not the JSON is asked for once more, then refused.
- Pi's `settings.json` and `models.json` still hold for the thinking level, retries, a proxy and your own providers.

## The Logbook

A Pi session file is a tree (session format 3): each entry has an `id` and a `parentId`, and the file has every branch. A reader shows one: the path from the selected entry to the root (`et-transcript`'s `Tree`). Siblings are never shown, and a `branch_summary` (another branch, summed up) is not shown either.

- **Which entry**: Pi appends an entry as a child of the selected one, which it then is, and opens a file at its last entry (`SessionManager._buildIndex`). A new line on another branch therefore selects that branch. `/tree` with no new line is only known from the extension: `AgentProcess::leaf`, which the apps give to `LogReader::select` (`Turns::select` underneath). etd reads the branch at it for a process's model and context, and for the question that waits.
- **While a turn runs**: the extension says where Pi is at the end of a turn and after `/tree`, and Pi writes entries in between. `AgentProcess::leaf` is therefore there only when the registration was written after the session file's last change. Otherwise it is empty, Pi is at its file's last entry, and etd reads the model, the context and the question there. An app then selects nothing: `LogReader` follows the new lines. An etd before 0.0.52 gives the entry of the turn before, which hides the turn that runs.
- **On the archive**: when Pi is at another entry than its file's last line, the machine that runs it tells the archive which one (`LogLeaf`, since 0.0.52). It does so by the same rule: only when the registration was written after the file's last change. While Pi runs, "Send to session" and the overview (the question, the last prompt and reply) read the branch at that entry. Once Pi ends they read the last line's branch again, where Pi opens the file. An archive before 0.0.52 reads the last line's branch.
- **Signals**: an entry that goes on from another one than the line before it is on another branch. A signal from it names the turn of its own branch, and the scan goes on as at the end of that branch (its last reply for `asked-needlessly`, its open tool calls). Signals of a branch that was left stay: they happened.
- **The end of a file only**: the selected branch in it is the entries that lead to the selected one. When that entry is before what was read, etd reads the file from farther back (`branch_tail`); the app follows from an earlier byte with a new reader.
- **Another branch**: the turns are read again from the branch's lines, and a change says from which turn on they differ (`LogChange::first`).
- **Shown**: prompts, the agent's text, tool calls and their results (also a result that comes after the next prompt), stops (`aborted`), API errors, compactions. Not shown: thinking, images, the owner's own `!command`, extensions' messages.
- **Model and context**: of the last reply on the branch, tokens only. Pi computes `cost` from its own list of prices: it is no bill and no subscription's limit, and is not read.

## Limits

- Reports by Pi: etd knows which model it asked for, not which one answered: a gateway (`openrouter/auto`) can pass a request on. A model id with a space in it cannot be chosen.
- A managed session: no images, `/tree`, compaction by hand, `!command` or Pi command; no push for a dialog that waits; no Board task, child agent or Autopilot runs in one. An update of etd ends those that run. After etd was killed on macOS, a tool that left Pi's process group can stay (macOS does not show whose it was; on Linux etd finds it by its environment). `do not record` has to be known before a fork: one that is not known yet is refused.
- `pi --no-session` has a live view too: it is no history, and nothing of it is kept.
- Live, in a terminal: images, a change of the model and `/tree` cannot be sent. If someone types the same words in the terminal at the same time, a command can be taken for them; both are said. An extension that changes a text before Pi says it leaves its command `unknown`.
- The archive learns of `/tree` with the next look of the machine that runs Pi (etd's capture, every 2 s); until then it reads the branch before.
- A gap in the archive (`etd-gap`) is shown where it is read in order; after a branch is read again it is not shown.
- Without the extension a Pi is not recorded at all, also when it is the only one in its folder.
