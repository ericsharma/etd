# Pi

[Pi](https://docs.earendil.com/pi/latest/cli) is an optional sixth terminal agent (plan 005, Board #359). A machine without Pi works as before. Checked with Pi 1.12.0 (`pi --version` prints `1.12.0`).

| What | Without etd's extension | With it |
|---|---|---|
| Pi in a terminal: keys, paste, `pi "<prompt>"` | yes | yes |
| `Agents`: installed, version, path | yes | yes |
| `AgentStatus` process | `pid`, `cwd`, `missing: ["transcript", "branch"]` | session id, `leaf`, state, model, context |
| `AgentStatus` login | Pi's providers, no plan, no limits (`usage: none`) | the same |
| Logbook: archive, overview, Read | nothing is recorded | the session file, under the capture rules |
| Reports, Autopilot | not Pi | not Pi |

## Why an extension

Pi keeps no list of what runs. Two Pi processes in one folder write two files that nobody can tell apart, and `/tree` selects another branch of a session without writing a line. Only Pi knows which file is whose, and which entry it is at. So etd ships a small extension, `crates/etd/pi/etd.ts`, that writes one file while Pi runs:

```
<agent dir>/etd/live/<pid>.json
{"etd":1,"pid":10308,"started":1798342065,"session_id":"01a2b58a-…","session_file":"<agent dir>/sessions/--w--/…_01a2b58a-….jsonl","leaf":"74f8c827","cwd":"/w","mode":"tui","reason":"startup","updated":1798342065317}
```

`<agent dir>` is `$PI_CODING_AGENT_DIR`, else `~/.pi/agent`. The extension writes it on each start of a session (Pi's own, `/reload`, `/new`, `/resume`, `/fork`), on `/tree`, after a compaction, after each turn and when Pi is idle, and removes it when Pi quits. It sends nothing, installs nothing, and changes nothing of Pi's: not its settings, packages or session files, and not which projects it trusts. It goes in Pi's global extensions folder, which needs no trust.

etd believes a registration only when all of these hold (`crates/etd/src/logbook/pi.rs`):

- The file is this user's, not a link, nobody else can write it, and it is named after its `pid`. `etd` is `1`.
- The process `pid` runs Pi (its name is `pi`, or its script is in `@earendil-works/pi-coding-agent`; "pipeline" or "copilot" never is) and started within 2 s of `started`.
- `session_file` is in Pi's sessions folder (`$PI_CODING_AGENT_SESSION_DIR`, else `<agent dir>/sessions`), is named `…_<session_id>.jsonl`, and its header has that id.

A file whose process is gone, or whose pid another process has now, is removed. The manymux session is the one whose leader the process descends from, as for every agent.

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

It removes only etd's own file. A running Pi keeps the extension until it quits or `/reload`. What the archive has stays, under its retention.

## Troubleshooting

- **`missing: ["transcript", "branch"]`, no session id**: no registration. Check that `<agent dir>/extensions/etd.ts` is there (`etd agents setup pi` names the file), that Pi was started or reloaded after the install, and that Pi and etd see the same `PI_CODING_AGENT_DIR` (etd reads the login environment's). `pi --agent-dir` is not followed: the extension writes into `$PI_CODING_AGENT_DIR`.
- **`missing: ["transcript"]` with a session id**: Pi writes its session file only with its first reply; before that there is nothing to record. `pi --no-session` keeps no file at all, and etd creates no history for it. A `--session-dir` outside Pi's sessions folder is not believed: set `PI_CODING_AGENT_SESSION_DIR` for both.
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

- Interactive commands, live state from the extension, managed RPC sessions and reports by Pi are etd 006–008.
- The signals and the overview's questions read new lines as they come; after `/tree` they can still name a turn of the branch that was left.
- "Send to session" reads the archive's copy, whose selected branch is the last line's: after `/tree` with no new line it sends the branch that was left.
- A gap in the archive (`etd-gap`) is shown where it is read in order; after a branch is read again it is not shown.
- Without the extension a Pi is not recorded at all, also when it is the only one in its folder.
