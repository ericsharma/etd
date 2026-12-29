# What a transcript says

`crates/et-transcript` reads the lines that the AI agents write: Claude Code, Codex, Gemini CLI, Grok Build, Antigravity CLI and Pi. etd reads its archive with it (the overview, the questions, the signals, the reports, "Send to session"), and the apps read what they follow with it, through `LogReader` in et-link. So a turn has the same id and the same text on both sides.

Only lines go in. Files, processes and logins stay in etd: `crates/etd/src/logbook/<agent>.rs` finds an agent's transcript, `crates/etd/src/agentstatus` its login and limits. Nothing here changes `et/1` or what the archive keeps: the agents' own bytes, at the same offsets.

## For the apps: `LogReader`

```swift
guard let reader = logReader(key: key, agent: agent) else { /* this version cannot read this agent: say so */ }
let stream = try await host.logbookFollow(key: key, from: from)
let change = reader.read(chunk: try await stream.next())
turns.replaceSubrange(Int(change.first)..., with: change.turns)
```

- **`agent`** is the `agent` of the overview's session: a profile's id. Empty is Claude Code (an archive from before there was another one). Any other id gives nil. Its lines are not taken for Claude Code's.
- **A change** has the turns from `first` on. A tool's result can come after the next prompt, so `first` can be before the last turn.
- **After a lost connection**: follow from `reader.nextOffset()` and go on with the same reader.
- **The end of a transcript only**: follow from any byte. The archive begins at the next whole line. What comes before the first prompt is the turn `leading`, with an empty prompt. When the last line is longer than what was asked for, no line comes, and `startOffset()` is nil: ask from farther back.
- **Load earlier**: follow from an earlier byte with a new reader, and show its turns once a change is `live`. What both readers have is the same; only `leading` becomes the end of the turn that it belongs to. There is nothing before `startOffset()` 0.
- **Pi**: its file is a tree, and the turns are one branch of it. Give `AgentProcess.leaf` to `reader.select(leaf:)` when it is there and changes (it is empty while Pi writes a turn: select nothing, the reader follows the new lines); the change has the turns from `first` on. A leaf before what was read gives no turns: load earlier. See [Pi](PI.md).
- **A missing chunk**: a chunk that does not go on where the last one ended starts the reader again, from that chunk. The change then has `reset`, and `startOffset()` says from where. The same happens when the archive's copy became shorter.

The older calls (`logbookFollow` and its `LogChunk`, `logbookSend`) are as they were.

## Names

| What | Id |
|---|---|
| Source and session | `LogKey`: the machine's name in the network, and the agent's session id, as `AgentProcess.sessionId` has it. With the id of a turn it names that turn everywhere |
| Turn | the entry of its prompt. `LogSelection.turns` and a signal's `turn` name it. `leading`: not a name outside the reader; etd does not send it |
| Entry (`LogPart.entry`) | the agent's name for a line: Claude Code's `uuid`; Codex's item id, else the line's time; Gemini CLI's message id; Grok Build's `eventId`; Antigravity's `<step_index>@<created_at>`; Pi's entry `id`. `ask_id` and a signal's `uuid` name it |
| Parent (`LogTurn.parent`) | the entry that the prompt goes on from: Claude Code's `parentUuid`, Pi's `parentId`. The other agents write none |
| Tool call | the agent's id for the call. Antigravity: the number of the step with its result |
| Part (`LogPart.id`) | a tool call's id, else the entry |

Two parts never have the same id. When a line's id was there already (two Codex lines in one millisecond), its place follows it: `<id>@<byte>`, the byte of the archive's copy where the line starts. A line without an id is `@<byte>`. Both are the same at each reading, with one exception: when the reading starts between two such lines, the second one has the short id.

## A turn

A turn starts with the owner's prompt, also one written while the agent worked (Claude Code keeps it only as a `queued_command`), or with a background task's note (`note`). A slash command or its output starts none.

`parts`, in their order:

- `text`: the agent's words. Gemini CLI writes a message again when there is more in it: its parts are replaced where they are.
- `tool`: the tool's name, what the call does on one line (`summary`), and once it is over `outcome` (`done`, `failed`, `denied`: the owner did not allow it) and `output`.
- `interrupted`: the owner stopped the agent.
- `compacted`: the conversation goes on from a summary of it. The summary itself is not said.
- `gap`: lines were not recorded (`etd-gap`).

`ended`: the agent finished the turn, or was stopped. `model` and `context` (tokens) are of its last reply, as `AgentProcess` has them. Both are optional: Grok Build and Antigravity CLI write neither, and they can be before the lines that were read. They say nothing about a login's limits.

Left out: private reasoning, a subagent's lines, what the agent's program puts in for it, broken lines, and lines of a kind that nobody here knows.

## Other than the app's Swift parser

Compared on 2026-12-26 with et-ios 6f7269f (`ETCore/Sources/ETCore/{Transcript,AgentTranscripts}.swift`, and the page's `foldCompactSummaries`): the fixtures, and 297 transcripts of an archive (294 of Claude Code, 3 of Codex), whole and from their middle, 2,648 turns. Ids, prompts, replies, tools, outputs and times are the same. Different on purpose:

| Here | The Swift parser |
|---|---|
| A finished turn of Claude Code stays `ended` | The next prompt, or a compaction, takes it back |
| What comes before the first prompt is in `leading`, always | At the start of the file it is dropped (a session that begins with a slash command) |
| A reading that starts at Claude Code's summary has the replies after it, in `leading` | They are dropped |
| Stops, compactions and gaps are parts | Not said |
| `denied` is an outcome | An error |
| Gemini CLI's message is replaced also when it is not the last one | It is there twice |
| `<id>@<byte>` for a second text with the same id; `@<byte>` for a line without one | `<turn>-<number>`, which changes with where the reading starts; a new random id for a prompt |
| An unknown agent is not read | Read as Claude Code's |
| Text blocks of one line are paragraphs (an empty line between them) | Claude Code's: lines |
| A time without fractions of a second is read | Claude Code's: no time |

The Swift parser can also guess the agent from the lines. `logReader` cannot: the overview always says whose they are.

## Limits

- A prompt with only an image starts no turn.
- After Claude Code's rewind, both branches are in the turns, in the order of the file. `parent` says where each goes on. Pi's are not: one branch only.
- In a chunk with a broken byte (no UTF-8), the places of the lines before it are up to 2 bytes off for each. This matters only for ids with `@<byte>`.
- Gemini CLI, Grok Build and Antigravity CLI: checked with made-up lines in their shapes, not with an archive. Pi: made-up lines in the shapes of its documentation (session format 3) and of Pi 1.12.0's own code; no reply of a model was recorded.

## Tests

`crates/et-link/tests/fixtures/transcripts/` is for the Rust and the Swift tests:

- `<agent>.jsonl`: a whole transcript, made up. `turns.json`: its turns.
- `cases.json`: what can go wrong, in chunks, with the turns after the last one, which chunks started the reader again (`resets`), and `swift`: what the app's own parser says instead.

`UPDATE_FIXTURES=1 cargo test -p et-link --test transcripts` writes the turns anew: look at the diff before you commit it.

A new agent: its lines in a module of `et-transcript`, `Agent`, its fixture, and a reader in `crates/etd/src/logbook`. The compiler finds the other places.
