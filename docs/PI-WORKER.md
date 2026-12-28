# A Pi worker for the Board: the decision

Plan 009, Board #366, 2026-12-28. Tried with Pi 1.12.0 (`@earendil-works/pi-coding-agent`) and Pi Durable 1.12.0 (`@earendil-works/pi-durable`), on etd `4e5f61d`. **Nothing of this is in etd.** Autopilot starts Claude Code as before, and a managed Pi takes no Board task.

## Decision

| Option | Decision | Why |
|---|---|---|
| Pi in RPC mode as a worker | **Defer.** The first choice if a Pi worker is wanted | It works behind the desk (below), and etd has most of it: `live/managed.rs`, the Logbook, the live view. It needs the four things under [Before it could be built](#before-it-could-be-built) |
| A worker on Pi Durable | **Reject for now.** Look again when its API is stable | It saves 1 or 2 model requests in a crash and goes on by itself. It does not make an effect safe: that is the desk, which RPC needs just as much. "The API changes without notice between releases" (its README) |
| The desk: typed tools, a ledger, money taken before a request | **Adopt as the condition** for either one. Not as code in etd now | Without it, each of the three real setups made the same effect twice after a crash |
| Tools that Durable may run again (`replay: "safe"`) for a shell or anything outside the desk | **Reject** | It runs them again |
| Pi's extensions as the wall around a worker | **Reject** | They run inside Pi with its rights. The wall is the system's |
| Autopilot choosing Pi by itself, or a second scheduler | **Reject** | Autopilot's approvals and quota are for Claude. Routines are #320's |

## The way of a task

What each step is today, and what a Pi worker would have there. The Board keeps the ownership, the locks, the review and the merge in all of them.

| Step | Today | A Pi worker |
|---|---|---|
| Choice | `Board::dispatch` (`et-proto/src/autopilot`): an approval or `auto`, the machine's Claude windows, slots, repository, abilities | None. It gets a task that the Board has given it already. A machine that reports no Claude windows is started nothing on, whatever Pi could do there |
| Claim | `Status::Starting`, then `doing` with its first request. `board/dispatch.rs` ends an earlier session first | The same |
| Leave to spend | The Claude login's windows | `policy::admit`: the owner's opt-in for one provider, model and project, with an end, a price and limits |
| Checkout | `board/work.rs`: the repository, or a slot (`slots.rs`) | A clone of its own ([The wall](#the-wall)) |
| Budget | `hook/mod.rs` counts calls and time and tells the agent to stop. It cannot make it stop | The desk refuses each tool but `deliver` and `block`, and blocks the task at the sixth refusal |
| Question | A Board task for the owner, and `block` | The same, as the tool `ask`. The process ends meanwhile |
| Delivery | `etd task deliver`: `Status::Review` | The same, once for each revision, and only of a commit that origin has |
| Revision | A new budget; the same session, or `claude --resume` | Calls and time begin again. The money does not |
| Merge | The owner's Accept: `Action::Merge` | The same. It has no tool for it |

The dashboard stays #312's, a task's edits and the `*` approval #319's, and scheduled tasks #320's. A `*` approval opts no project into a provider: the opt-in names its project.

## The desk

A worker has six typed tools and nothing else: `task_read` (its own task, with no number to give), `run`, `push`, `ask`, `deliver`, `block`. There is no tool for what only the owner does, and the Board refuses those from an agent anyway.

- **Written down first.** Each effect goes into a ledger, synced to the disk, before it is made. Its name is the task, the revision and what it is, not the id of the tool call: a model that is asked again after a crash makes a new call.
- **After a crash** an effect with no result is looked up where it would be: a push at origin, a delivery and a question on the Board. There: taken as made. Not there: made now. No way to tell: the task is blocked with the reason, and the owner looks.
- **`run`** can do what nobody can look up. When the command is in a box without logins and network, it can only have changed its checkout, and the worker is told to look. Else a crash in it blocks the task.
- **One process speaks.** Each start gets a higher number, and the desk refuses an older one. Durable has no lock of its own between processes.
- **Before a start** the desk is asked whether there is something to do. While the owner has not answered, no process starts and no model is asked.

**Money.** The most that a request can cost is taken before it is sent, and what it did cost is set after it. After a crash nobody knows the cost, so all of it stays taken. No price: no start. No opt-in, an old report, no login, an expired one, no free slot: no start, and no other model or provider instead.

## What came of the crashes

A crash is a SIGKILL of the worker and the desk at one point: *before* the effect, *after* it, or after it is written down but before the worker hears of it (*reply*). Then both start again with what is on the disk.

| Case | Pi in RPC mode | Pi Durable | Durable, `replay: "safe"` |
|---|---|---|---|
| Crash at a push, a question, a delivery; 3 points each | made once, 9 of 9 | 9 of 9 | 9 of 9 |
| Model requests for the task then (5 without a crash in Durable, 6 in RPC) | 6 or 7 | 5 or 6 | 5 |
| A command that cannot be looked up, **without** the ledger | made **twice** | **twice** | **twice** |
| The same with the ledger | once, blocked for the owner | the same | the same |
| Crash in a model request | asked again; the first stays paid | the same | the same |
| 3 days of waiting with 3 starts, then the answer | no request meanwhile, delivered once | the same | the same |
| Crash before or after the answer is stored | it asks the desk again | `delivered`, then `duplicate` | the same |
| Durable's storage from before the push and the question (a power loss) | – | made once: the desk knew | – |
| Resident memory, idle at the end of the task | 158 MB | 88 MB | 88 MB |
| Kept on the disk for the task | 8 KB, a session file | 127 KB, SQLite | the same |

- **Pi in RPC mode** does nothing by itself after a crash. In the trial, `rpc.mjs` opens the same session file and says "Go on with your task". etd does not: its managed sessions wait for the owner's Resume, and say nothing to Pi.
- **Durable** writes a call down before it runs it. After a crash the model hears `interrupted`, and here it asked for the same step again, as a real one may. With `replay: "safe"` Durable runs the tool again itself. In both, only the ledger keeps the effect single.
- A phone that loses its connection is none of this. Pi runs on, the app reads the state again, and a command has an id that counts once ([PROTOCOL.md](PROTOCOL.md#live-sessions-livesnapshot-livefollow-livecommand)).

## The wall

What a command could do as it is, and in a box of bubblewrap with the checkout alone:

| | As it is | In the box |
|---|---|---|
| Read a login in the home folder | yes | no |
| Write outside the checkout | yes | no |
| Reach the network | yes | no |
| Commit in a clone of its own | yes | yes |
| Commit in a slot of etd | yes | no: a slot is a worktree, and its commits go into the owner's `.git` |

With the owner's `.git` in the box a slot works, but then a command can change that repository's hooks and settings, which run outside the box later. So a boxed worker needs a clone of its own. The push is the desk's, outside the box, so the box needs no login.

The box was around single commands, not around Pi with a real provider: that one needs a way to its model and nowhere else. macOS has no bubblewrap.

## Billing

- Nobody was paid, and no account was used. The price in the trial is an example.
- A Claude approval, quota or login says nothing of another provider.
- What Pi calls `cost` is computed from its list of models. A subscription has no price for a request, and a gateway can pass a request on to another model. Such a one has no known price, so it is refused.
- Pi and Durable ask a model without a tool call too: retries, compactions. So a limit has to stand at the request, as here in the trial's provider, and not at the tools. With a real provider that is a proxy of etd's or a provider extension. It is not built.
- Durable counts its spend but has no limit on it.

## Before it could be built

Only if the owner wants a Pi worker. None of it is on the Board.

1. **A session with its agent on the Board.** The Board keeps one session id for a task and etd gives it to `claude --resume` (`board/work.rs`). A revision of a Pi worker's delivery would start Claude with Pi's id (`a_revision_would_give_pis_session_to_claude`).
2. **The desk in etd**, on a socket, for an agent that etd has started. Also a way for the owner to say "I looked, go on" after a block: in the trial, a command that was cut off blocks each new start.
3. **The limit at the request**, with an opt-in that the owner confirms in the app.
4. **A clone of its own and a box** for what the worker runs, also on macOS.

## Going back

There is nothing to undo on a machine: no setting, file format, wire type or default changed. To take the trial out, remove `crates/et-proto/tests/pi_worker/`, `scripts/pi-worker-offline.sh` and this page.

If a worker is ever built: no opt-in, no worker. The ledger, the session file and Durable's storage are the worker's own, and the Board's file stays readable for an older etd.

## Do it again

The stand-in worker, with real processes and real SIGKILLs. It is a part of `cargo test`:

```sh
nix develop -c env -u TMUX cargo test -p et-proto --test pi_worker
```

| What | Test |
|---|---|
| The whole way of a task | `a_task_from_its_claim_to_the_owners_accept` |
| Duplicate delivery | `a_delivery_is_made_once` |
| Budget: calls, time, money | `a_spent_budget_leaves_only_the_end`, `no_request_can_cost_more_than_is_left` |
| Rejected approval, no answer, a shell's yes | `only_the_owners_yes_is_a_yes` |
| A crash with an ambiguous effect | `a_crash_in_a_command_is_not_run_again`, `a_push_that_origin_cannot_explain_waits_for_the_owner` |
| Crashes at each effect | `a_crash_around_an_effect_that_can_be_looked_up` |
| A long wait and restarts | `a_long_wait_holds_no_process_and_no_time` |
| Cancelled; an older process | `a_task_that_was_taken_back_changes_nothing_more`, `an_older_process_of_the_run_is_shut_out` |
| Opt-in, price, login, capacity | `no_claude_approval_or_quota_lets_another_provider_be_paid` |

With the real Pi and Pi Durable, in a folder of their own (198 MB; nothing is installed, and the download is the only thing that needs the network):

```sh
mkdir -p /tmp/pi-trial && cd /tmp/pi-trial && npm install --ignore-scripts @earendil-works/pi-coding-agent@1.12.0 @earendil-works/pi-durable@1.12.0 @earendil-works/pi-ai@1.12.0 @earendil-works/chord@1.12.0
```

All of it in a box with no network, an empty home folder and a read-only disk, so it can reach no Board, provider or checkout (Linux). From the repository:

```sh
export BWRAP=$(nix build --no-link --print-out-paths nixpkgs#bubblewrap)/bin/bwrap
PI_PACKAGES=/tmp/pi-trial/node_modules nix develop -c scripts/pi-worker-offline.sh
```

[The wall](#the-wall) by itself, because it makes boxes of its own:

```sh
nix develop -c env -u TMUX cargo test -p et-proto --test pi_worker -- --ignored --nocapture real_box
```

## What was not tried

- A real provider, a real login and a real price.
- A real model. The trial's is a list of steps that asks again for what was cut off; a real one may do something else, which the desk then takes as something new.
- A real machine restart and a real power loss. All processes were killed, and Durable's storage was put back to an earlier state.
- Crashes in a compaction, two tools at a time, subagents.
- The real workers on macOS.
