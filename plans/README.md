# Implementation Plans

Check the Board task, including its notes and prerequisites, before starting.
Respect release holds and update the corresponding row on completion. Plan
numbers are local to each repository. Board numbers are shared.

## Execution order & status

| Plan | Title | Priority | Effort | Depends on | Status |
|------|-------|----------|--------|------------|--------|
| 001 | [One missed answer does not make a machine lose the Board](001-keep-the-board-machine.md) | P1 | S | — | DONE |
| 002 | [Only the owner moves a delivered task out of review](002-review-is-the-owners.md) | P1 | S | — | DONE |
| 003 | [Managed machines: Dad's Mac reaches nothing of yours](003-managed-machines.md) | P1 | M | — | CODE DONE; rollout is the owner's (Board #107) |
| 004 | [Share transcript parsing between etd and EtLink](004-shared-agent-events.md) | P1 | L | #337 | DONE 2026-12-26 (Board #358) |
| 005 | [Discover Pi and archive its active conversation branch](005-pi-terminal.md) | P1 | L | #358 | DONE 2026-12-26 (Board #359; docs/PI.md) |
| 006 | [Stream agent state and route commands through the Pi extension](006-live-agent-controls.md) | P1 | L | #360 | DONE 2026-12-27 (Board #361; docs/PROTOCOL.md, docs/PI.md) |
| 007 | [Run optional Pi RPC sessions under etd](007-managed-pi.md) | P2 | L | #362 | DONE 2026-12-27 (Board #363; docs/PI.md "Managed sessions") |
| 008 | [Offer Pi as an opt-in writer for Logbook reports](008-pi-reports.md) | P2 | M | #359 | DONE 2026-12-27 (Board #365; docs/PI.md "Reports") |
| 009 | [Evaluate Pi for Board workers and crash recovery offline](009-pi-autopilot-evaluation.md) | P2 | M | #364 | DONE 2026-12-28 (Board #366; docs/PI-WORKER.md): RPC deferred, Durable rejected for now, nothing in etd |

Status values: TODO | IN PROGRESS | DONE | BLOCKED (with one-line reason) | REJECTED (with one-line reason)

## Pi and agent sessions

See the [et-ios plans](https://github.com/ericsharma/et-ios/blob/main/plans/README.md).
The Board enforces this order across projects.

| Board | Project and plan | Deliverable |
|---|---|---|
| #337 | etd and [et-ios 004 Phase B](https://github.com/ericsharma/et-ios/blob/main/plans/004-universal-agent-plumbing.md) | One inventory, login, process and quota API for the existing agents |
| #358 | [etd 004](004-shared-agent-events.md) | Share transcript parsing between etd and EtLink |
| #359 | [etd 005](005-pi-terminal.md) | Discover Pi and archive its active conversation branch |
| #360 | [et-ios 010](https://github.com/ericsharma/et-ios/blob/main/plans/010-pi-read.md) | Use shared turns and open Pi in Read on iPhone, iPad and Mac |
| #361 | [etd 006](006-live-agent-controls.md) | Stream agent state and route commands through the Pi extension |
| #362 | [et-ios 011](https://github.com/ericsharma/et-ios/blob/main/plans/011-live-agent-controls.md) | Add steering, follow-ups and native questions to Home and Read |
| #363 | [etd 007](007-managed-pi.md) | Run optional Pi RPC sessions under etd |
| #364 | [et-ios 012](https://github.com/ericsharma/et-ios/blob/main/plans/012-managed-pi.md) | Choose managed Pi, switch models and fork a conversation |
| #365 | [etd 008](008-pi-reports.md) | Offer Pi as an opt-in writer for Logbook reports |
| #366 | [etd 009](009-pi-autopilot-evaluation.md) | Evaluate Pi for Board workers and crash recovery offline |

The main sequence runs from #337 through #358–364. #365 can proceed
independently after #359. #366 follows #364 and ends with an offline
evaluation. Pi remains optional on the host. Existing terminal sessions,
recording preferences and Claude dispatch stay in place. No rollout,
standing approval or provider spending change is included.

## Earlier plans

- 001 and 002 shipped independently of the Pi work.

## Found, not planned yet

- `auto` on a task for a named agent does nothing and gives no warning
  (`crates/et-proto/src/autopilot.rs:302`).

## Findings considered and rejected

- "Agents add tasks for anyone, and Autopilot runs them": intended (et-ios
  docs/PLAN-autopilot.md).
- "Remove a connection after a timeout" as the fix for 001: `Hints::watch` keeps
  a copy of each connection, so removed ones would stay open.
