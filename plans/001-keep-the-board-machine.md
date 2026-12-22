# Plan 001: One missed answer does not make a machine lose the Board

> **Executor instructions**: Follow this plan step by step. Run every
> verification command and confirm the expected result before you go to the
> next step. If something in "STOP conditions" occurs, stop and report. Do not
> improvise. When done, update the row of this plan in `plans/README.md`.
>
> **Drift check (run first)**: `git diff --stat 195bc87..HEAD -- crates/etd/src/logbook/mod.rs crates/etd/src/logbook/serve.rs crates/etd/src/board.rs crates/etd/tests/logbook.rs`
> If one of these files changed, compare the "Current state" excerpts with the
> live code. On a mismatch, STOP.

## Status

- **Priority**: P1
- **Effort**: S
- **Risk**: LOW
- **Depends on**: none
- **Category**: bug
- **Planned at**: commit `195bc87`, 2026-12-22

## Why this matters

Each machine finds the machine that keeps the Board by asking all machines,
once a minute, "are you a Logbook archive?". A machine that does not answer in
10 s is left out. If that is the only archive, this machine has no Board for
the next minute or more: `etd task`, `etd board` and the Claude Code hooks fail
with "no machine keeps the Board", and the Logbook stops sending. On mac-mini
this happened about 100 times a day from 2026-12-18 to 2026-12-22, for 87 s on
average, which was about 10 % of the last two days. mac-mini does not sleep, and
it had no packet loss when checked. The reason for the missed answers is not
known, so this plan also logs it.

## Current state

- `crates/etd/src/logbook/mod.rs:134-177`, `archives()`. "No answer" and "I am
  not an archive" have the same result, `None`:

  ```rust
  match tokio::time::timeout(Duration::from_secs(10), asked).await {
      Ok(Ok(Response::LogInfo { archive: true, paused })) => {
          Some(Archive::There { id, name, paused: paused.into_iter().collect() })
      }
      Ok(Ok(_)) => None,
      other => {
          debug!("logbook: no LogInfo from {name}: {other:?}");
          None
      }
  }
  ```

  It returns `(Vec<Archive>, HashSet<String>)`: the archives, and the sessions
  that this machine's own archive does not record.
- `mod.rs:188-236`, `run()`, the capture. Every `DISCOVER_EVERY` (30) ticks of
  2 s it calls `archives()`, sets `names`, logs `logbook: archives: …` on a
  change, and writes `status.archives = names.clone()` to
  `logbook-status.json` on each tick. `names` starts empty when etd starts.
- `crates/etd/src/board.rs:33-43`, `hub()`: the Board's machine is
  `$ETD_BOARD`, else the first name in `logbook-status.json`'s `archives`.
- `crates/etd/src/logbook/serve.rs:38` is the only other caller of `archives()`
  in `src`. `crates/etd/tests/logbook.rs` calls it at lines 87, 90, 231, 400.
- Recorded decision, et-ios `docs/PLAN-board.md` D1: "One Board on the hub (the
  first Logbook archive, trigkey); no copies". Keep that rule.
- Conventions: comments are short and say why. Lines are at most 140 wide
  (`rustfmt.toml`). Errors use `anyhow`. The `match` on answers above is the
  style to follow.

## Commands you will need

`cargo` is not on the PATH of the NixOS machines. Run these in the repository:

| Purpose | Command | Expected |
|---|---|---|
| Unit tests | `nix develop -c env -u TMUX cargo test -p etd -p et-proto --lib` | all pass (171 at `195bc87`; checked) |
| Logbook tests | `nix develop -c env -u TMUX cargo test -p etd --test logbook` | all pass (3 tests at `195bc87`; checked) |
| Board tests | `nix develop -c env -u TMUX cargo test -p etd --test board` | all pass |
| Lint | `nix develop -c cargo clippy -p etd --all-targets` | no new warning |
| Format | `nix develop -c cargo fmt --check` | exit 0 |

The advisor tried this plan's code on a copy at `195bc87`: the unit tests and
all 4 Logbook tests pass. The new test takes about 10 s. If you send the output
of the Logbook tests through a pipe, the command can end up to 60 s after the
result, because a `sleep 60` that a test started still holds the pipe. That is
not a hang.

## Scope

**In scope**: `crates/etd/src/logbook/mod.rs`, `crates/etd/src/logbook/serve.rs`
(only the line that takes the result apart), `crates/etd/tests/logbook.rs`,
`plans/README.md`.

**Out of scope**:
- `crates/etd/src/local.rs`. Do **not** remove a slow connection from
  `Connections`. `Hints::watch` (`crates/et-proto/src/hints.rs:131`) holds a
  copy until the connection closes, so each removal would leave one more open.
  Do not close it either: `etd-ssh` sessions and file sends share it.
- `hub()`'s rule (the first archive by name), and `ETD_BOARD`.
- The capture. While an archive does not answer, it must **not** send: the list
  of sessions that must not be recorded comes with that answer. It sends the
  rest later, so nothing is lost.

## Git workflow

Commit on `main` and push after the commit, as the owner wants. If your session
gave you a task branch, use that. Message style:
`fix: a missed answer no longer makes a machine lose the Board`.

## Steps

### Step 1: `archives()` says who did not answer

Give `archives()` a third result, `Vec<String>`: the names of the machines that
gave no answer. Each spawned question returns `Ok(Some(archive))`, `Ok(None)`
(an answer, not an archive) or `Err(name)` (no answer). An answer
`Response::Error(_)` counts as no answer: `info()` in the same file sends it
when an archive cannot open its store. Update the doc comment.

In the error case, keep the reason: replace the `debug!` with
`info!("logbook: no answer from {name}: {why}")` **only** for a machine that was
an archive before. The simplest way is to return the reason with the name
(`Err((name, why))`, third result `Vec<(String, String)>`) and to log in
`run()`, where `names` is known. For all other machines keep `debug!`: laptops
are asleep most of the time.

Correct the callers: `serve.rs:38` and the four calls in `tests/logbook.rs`
ignore the third value with `_`.

**Verify**: the unit tests and the Logbook tests pass.

### Step 2: Known archives stay

Add this function in `mod.rs`:

```rust
/// The archives to show, and to find the Board by: those that answered, and
/// those known before that gave no answer now. One that says it is no
/// archive is gone, and so is one that left the network (nobody asks it).
fn keep_silent(mut answered: Vec<String>, silent: &[String], before: &[String]) -> Vec<String> {
    for name in before {
        if silent.contains(name) && !answered.contains(name) {
            answered.push(name.clone());
        }
    }
    answered
}
```

In `run()`:
1. Before the loop, start `names` from the last run:
   `config::read_json::<Status>(&state.paths().logbook_status())`, its
   `archives`, or empty on an error or a missing file. Without this, a restart
   while trigkey is slow loses the Board again.
2. Build the new names with `keep_silent`, then keep the code that compares,
   logs and calls `set_names`.
3. `archives.is_empty()` now has two meanings. If `names` is empty, keep the
   note "no archive in the network (etd logbook archive on)". Else write
   `format!("no answer from {}; sending waits", names.join(", "))`.

**Verify**: the unit tests pass.

### Step 3: Tests

In a new `#[cfg(test)] mod tests` in `mod.rs`, test `keep_silent`:
1. known and silent → stays;
2. known, answered "not an archive" (not in `silent`) → gone;
3. silent but not known before → not added;
4. known and answered → there once.

In `tests/logbook.rs`, add
`#[tokio::test(flavor = "multi_thread")] async fn an_archive_that_does_not_answer_is_named()`.
Copy the start of `transcripts_go_to_the_archive` (two machines, join,
`save_settings` with `archive: true`). Check that `archives()` finds `trigkey`
and that the third value is empty. Then close it with
`trigkey.endpoint.close().await` and call `archives()` again: no archive, and
the third value names `trigkey`. This can take 10 s (the time limit).

**Verify**: `nix develop -c env -u TMUX cargo test -p etd --test logbook` → 4 tests pass.
The Board tests, clippy and the format check pass.

### Step 4: Commit and push

Do not tag a release and do not deploy: the owner decides that.

## Done criteria

- [ ] All commands in the table give the expected result
- [ ] 4 new unit cases and 1 new end-to-end test exist and pass
- [ ] `git status` shows no changed file outside the scope
- [ ] The row in `plans/README.md` is updated

## STOP conditions

- The code does not match the excerpts.
- The fix seems to need a change in `local.rs` or in the capture.
- A test passes only with a longer time limit.

## Maintenance notes

- After the release, on mac-mini:
  `grep -c 'archives: none' ~/Library/Logs/etd.log` must stop growing (348 on
  2026-12-22). The new `no answer from trigkey: …` lines show the reason. If
  they say "timed out" while `etd board` works at the same time, look at the
  shared connection next.
- New effect: while trigkey really is off, a Board request waits for the
  connection (20 s in the CLI, 3 s in a hook) and then names trigkey. Before,
  it failed at once with the wrong reason.
- An archive that is gone for good stays the Board's machine until
  `etd revoke` removes it, or until `ETD_BOARD` names another one.
