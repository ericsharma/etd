# Plan 002: Only the owner moves a delivered task out of review

> **Executor instructions**: Follow this plan step by step. Run every
> verification command and confirm the expected result before you go to the
> next step. If something in "STOP conditions" occurs, stop and report. Do not
> improvise. When done, update the row of this plan in `plans/README.md`.
>
> **Drift check (run first)**: `git diff --stat 195bc87..HEAD -- crates/et-proto/src/board.rs crates/et-proto/src/confirm.rs crates/et-proto/src/autopilot.rs crates/etd/src/board.rs`
> If one of these files changed, compare the "Current state" excerpts with the
> live code. On a mismatch, STOP.

## Status

- **Priority**: P1
- **Effort**: S
- **Risk**: LOW
- **Depends on**: none (independent of 001)
- **Category**: bug
- **Planned at**: commit `195bc87`, 2026-12-22

## Why this matters

An agent delivers a task, and the owner accepts or revises it. That review is
the gate for work that ran with nobody watching: et-ios
`docs/PLAN-autopilot.md` says "nothing reaches main in a shared repo without
Accept". But any agent can still use `done`, `drop`, `block`, `reopen` or `give`
on a task in review. `done` skips the review, never merges the branch, and
frees the tasks that come `after` it, so Autopilot can start them on work that
is not on main. An agent can also use `done` or `drop` on a task that another
agent is doing. This has not happened yet; it takes one wrong task number.

## Current state

- `crates/et-proto/src/board.rs:1007`, `Board::change()`. Before the `match` it
  computes `held`, the agent that holds the task (starting or doing), if that is
  not the caller, its claim has not lapsed, and the caller is not the owner:

  ```rust
  // One agent at a time: while its claim holds, only that agent or the
  // owner takes the task from it (reopen, give, block), or the Board
  // could start a second agent on it.
  let held = self.task(id)?.status.holder().filter(|by| *by != me && !lapsed && *me != Who::You).cloned();
  let refuse =
      |verb: &str, by: &Who| Err(format!("#{id} is being done by {by}: only it or the owner can {verb} it (`etd tell {by} \"…\"`)"));
  ```

  `Block`, `Reopen` and `Give` test it: `if let Some(by) = &held { return refuse("block", by); }`.
  `Done` (line 1097) and `Drop` (line 1128) do not. `holder()` is `None` for
  `Status::Review`, so no change except `Claim` protects a task in review.
- The text that `Claim` uses for a task in review (line 1081):
  `"#{id} waits for the owner's review (Accept or Revise)"`.
- `crates/et-proto/src/confirm.rs:74`, `Op::owner_only()`: the changes that wait
  for Confirm on the phone when they come from a shell, because an agent can
  unset `CLAUDECODE` and speak as the owner. It has `Accept`, `Revise`, `Auto`
  and `Priority`, and it cannot see the task's status.
- `crates/etd/src/board.rs:204`, `gate()`, is its only user:

  ```rust
  match ask.op {
      Op::Confirm { id, yes } if app => confirm(here, id, yes).await,
      ref op if !app && op.owner_only() && matches!(ask.by, Caller::You { .. }) => {
          let store = store(here.paths);
          let out = {
              let mut board = store.board.lock().await;
              let out = board.hold(ask, machine, config::now_secs());
  ```

- `confirm.rs:139`, `Board::what()`, makes the text for the phone. For a change
  it does not know it prints the Rust form (`other => format!("{other:?} …")`).
- **etd itself uses `Done` on a task in review**: after Accept it merges the
  branch, then calls `as_owner(here, store, id, Change::Done { note })`
  (`crates/etd/src/board.rs:467`). That runs as `Who::You` and does not go
  through `gate()`, so it must still work.
- Conventions: refusals are full sentences that say what to do. Tests are in the
  same file, one behaviour each. Lines are at most 140 wide.

## Commands you will need

| Purpose | Command | Expected |
|---|---|---|
| Unit tests | `nix develop -c env -u TMUX cargo test -p et-proto -p etd --lib` | all pass (171 at `195bc87`; checked) |
| Board tests | `nix develop -c env -u TMUX cargo test -p etd --test board` | all pass |
| Lint | `nix develop -c cargo clippy -p et-proto -p etd --all-targets` | no new warning |
| Format | `nix develop -c cargo fmt --check` | exit 0 |

The advisor tried the code of steps 1 and 2 on a copy at `195bc87`: the unit
tests and the Board tests pass, and no old test expects the old behaviour.

## Scope

**In scope**: `crates/et-proto/src/board.rs`, `crates/et-proto/src/confirm.rs`,
`crates/et-proto/src/autopilot.rs` (tests only), `crates/etd/src/board.rs`
(`gate` only), `README.md` and `docs/PROTOCOL.md` (one sentence each),
`plans/README.md`.

**Out of scope**: a new `Status`, `Change` or wire field (old apps read the same
JSON); `Accept` and `Revise`; `Note` (agents may always add a note); the app; a
task that is open: any agent may still finish or drop it, as now.

## Git workflow

Commit on `main` and push after the commit, as the owner wants. If your session
gave you a task branch, use that. Message style:
`fix: only the owner moves a delivered task out of review`.

## Steps

### Step 1: The rule for agents

In `et-proto/src/board.rs`, add to `impl Change`:

```rust
/// Takes a task out of the state it is in, other than by a claim or the
/// review itself.
pub fn moves(&self) -> bool {
    matches!(self, Change::Done { .. } | Change::Drop { .. } | Change::Block { .. } | Change::Reopen | Change::Give { .. })
}
```

In `change()`, directly after the `owner_only && *me != Who::You` test, add:

```rust
// A delivery is the owner's to judge: `done` here would skip the review
// and the merge, and free the tasks after it.
if change.moves() && *me != Who::You && matches!(self.task(id)?.status, Status::Review { .. }) {
    return Err(format!("#{id} waits for the owner's review (Accept or Revise)"));
}
```

In the `Done` and `Drop` arms, after the "already" test, add
`if let Some(by) = &held { return refuse("finish", by); }` and the same with
`"drop"`. Correct the comment above `held` (it lists reopen, give, block).

**Verify**: the unit tests pass. If an old test fails, read it: see STOP.

### Step 2: The same from a shell

In `confirm.rs`, add `Status` to the `use crate::board::{…}` line, and add to
`impl Board`:

```rust
/// Waits for the owner's Confirm when it comes from a shell: an owner-only
/// change, or one that takes a delivered task out of review.
pub fn needs_confirm(&self, op: &Op) -> bool {
    op.owner_only()
        || matches!(op, Op::Change { id, change }
            if change.moves() && self.tasks.iter().any(|t| t.id == *id && matches!(t.status, Status::Review { .. })))
}
```

In `Board::what()`, add plain text for the five changes, for example
`Change::Done { .. } => format!("mark {} done without your review", self.named(*id))`,
and `drop …`, `block …`, `reopen …`, `give … to …`.

In `gate()` (`crates/etd/src/board.rs`), use it in place of `op.owner_only()`.
The guard needs the Board's lock, so find the answer first, and drop the lock
before the `match` (`apply` and `confirm` take it again):

```rust
let waits = !app && matches!(ask.by, Caller::You { .. }) && store(here.paths).board.lock().await.needs_confirm(&ask.op);
```

**Verify**: the unit tests and the Board tests pass.
`autopilot_starts_delivers_and_merges` proves that Accept still merges and
closes a task.

### Step 3: Tests

1. `et-proto/src/autopilot.rs`, a new test
   `an_agent_cannot_move_a_delivered_task`, after the pattern of
   `accept_of_a_branch_merges_first`: claim, set `branch`, deliver. For `Done`,
   `Drop`, `Block`, `Reopen` and `Give`, from the agent that delivered and from
   another agent: `Reply::Error`, and the status word stays `review`. A task
   with `after: vec![id]` is not in `board.eligible(NOW)`. `Done` from the
   owner still works.
2. `et-proto/src/board.rs`, in `claims_do_not_collide` or a new test: `Done` and
   `Drop` by agent b on a task that agent a is doing are errors with "being done
   by"; by agent a they work; by agent b on an open task they work.
3. `et-proto/src/confirm.rs`: `needs_confirm` is false for `Done` on an open
   task, true for `Done` on a task in review, and true for `Accept`.
4. `crates/etd/tests/board.rs`, in
   `owner_only_changes_from_a_shell_wait_for_the_app`: with a task in review,
   `etd task done N` from the shell is pending, and the task stays in review.

**Verify**: all four commands of the table give the expected result.

### Step 4: Docs

- `README.md`, the paragraph that starts "Inside Claude Code (`CLAUDECODE` set)":
  add to the list of owner-only changes: "and `done`, `drop`, `block`, `reopen`
  and `give` on a task in review".
- `docs/PROTOCOL.md`, the paragraph "Owner-only changes from a shell wait for the
  app": the same.

**Verify**: `grep -c 'task in review' README.md docs/PROTOCOL.md` → 1 or more in each file

### Step 5: Commit and push

Do not tag a release and do not deploy. The rule runs on the machine that keeps
the Board (trigkey), so only trigkey needs the new version.

## Done criteria

- [ ] All commands in the table give the expected result
- [ ] The new tests of step 3 exist and pass
- [ ] `grep -n 'owner_only()' crates/etd/src/board.rs` has no match
- [ ] `git status` shows no changed file outside the scope
- [ ] The row in `plans/README.md` is updated

## STOP conditions

- The code does not match the excerpts.
- An existing test expects an agent to finish or drop a task that is in review
  or that another agent is doing: then it is wanted somewhere. Report the test.
- Accept no longer closes a task with a branch.

## Maintenance notes

- A new `Change` that alters a task's status must be added to `moves()`.
- Review point: `gate()` must not hold the Board's lock when it calls `apply`,
  or every Board request stops.
- The phone app needs no change: its requests do not wait for Confirm.
