# Working on etd

For everyone who changes this repository, people and agents. Building, tests, CI and releases: [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md). How etd works: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md). Its app is [et-ios](https://github.com/ericsharma/et-ios), which builds etd from its submodule `Vendor/etd`; its guide is [et-ios's AGENTS.md](https://github.com/ericsharma/et-ios/blob/main/AGENTS.md).

The plan and the state of the work are on the Board (`etd board`, [README](README.md#the-board)). Without a Board, an issue or a pull request does the same.

## Before a substantial change

Substantial: more than one file of behavior, the protocol, a fixture, a process's life, or anything the app sees.

1. **Read the open tasks of both projects**, with their notes, what they wait for and what is held for a release ("blocked: Held until …"):

   ```sh
   etd task list --project etd
   etd task list --project et-ios
   ```

2. **Look for the same work on another branch**, and for the files you will touch:

   ```sh
   git fetch origin && git branch -r --no-merged origin/main
   git diff --stat origin/main...origin/task-N
   ```

   A branch that is not pushed is named in its task's line. For a delivered or running task, `etd task changes N` shows its diff.
3. **Look for what is there already**: the request in [PROTOCOL.md](docs/PROTOCOL.md#requests), the fixture in `crates/et-link/tests/fixtures`, the function in the crate that owns it (below).
4. **Claim the task and write down the plan** (`etd task claim N`, `etd task note N -m "…"`): what exists and is reused, the files, what older peers and apps see, the [checks](docs/DEVELOPMENT.md#named-checks) you will run.
5. **Another agent works in this folder?** `etd slot take` gives you a checkout of your own.

**One fix, one branch.** When your work needs a fix that another task has, wait for it or take over its commit, and say so on both tasks. For #387, one line for macOS was fixed twice, in `b6c063a` and in `6d92abb` on the branch of #390, and the second delivery had to explain the first.

## Where a change goes

| What | Owner | Not there |
|---|---|---|
| What a transcript's lines say: turns, tools, ids | `crates/et-transcript` | Files, processes, logins |
| What goes over the wire: requests, framing, the network document, the Board's types and rules | `crates/et-proto` | Anything that runs |
| Processes, files, sessions, the CLI | `crates/etd` | A second decoder of transcripts |
| The bridge to Swift (UniFFI): connect, call, convert | `crates/et-link` | Rules of its own: they belong to one of the three above |
| Interaction rules and views | et-ios (`ETCore`, `App`) | Transcripts and the protocol |

**No second implementation.** The app's Swift types of etd's JSON are the one copy that stays: the shared fixtures hold both sides to it. Any other duplicate is temporary. Say in the code and on the task why it is there, what replaces it, and which task removes it. In et-ios, `ee99eca` added 461 lines of parsers in Swift, and `aa1b176` removed 444 of them a day later, when `et-transcript` had them.

## Compatibility

- Machines and apps update at different times. A new request goes at the end of its enum, a new JSON field has a default: [Changes to the protocol](docs/PROTOCOL.md#changes-to-the-protocol).
- A new field or reply goes into the fixtures in the same commit. `contract.rs` and et-ios's tests read the same files. After `UPDATE_FIXTURES=1`, read the diff.
- For the app: does the etd that it bundles (`git ls-tree HEAD Vendor/etd` in et-ios) have what it calls? What does it show with an older one?

## Commits

One Board task is one outcome. Keep it together, and split a large one into commits that each build and have their tests: for example the types with their fixtures, then the process, then the bridge. The app's part is a commit in et-ios, after the etd commit that it pins. The subject says what is different now and names the task: `etd: a TERM while etd starts stops it with cleanup (Board #411)`.

## Tests

- **A race in a lifecycle** (start, stop, crash, retry, reconnect): write the test that holds the moment open, not one that sleeps and hopes. Think of the command that comes while a session ends, the second device, the answer that comes late.
- **A defect found after its delivery** gets a test that fails without the fix, every time. You have seen it fail.
- `scripts/affected.sh origin/main HEAD` says whether the change also needs the Mac check or `scripts/stress.sh` ([why](docs/DEVELOPMENT.md#changes-that-can-break-the-mac-or-a-lifecycle)).

## Checks

Run the [named checks](docs/DEVELOPMENT.md#named-checks) on the final state, then commit exactly that. A result belongs to a tree: after one more edit of yours, run them again. A rebase that brings only others' commits, none of which changes a file that you changed, keeps your results: push, and say in the delivery which tree they ran on and onto which commit you rebased (the review shows them as of an earlier commit; CI checks the two together on main). One that changes a file of yours too: run them again.

```sh
nix develop -c scripts/check.sh rust-format
nix develop -c scripts/check.sh rust-clippy
nix develop -c scripts/check.sh rust-tests
```

Which ones your change needs, and how each stands on this state: `etd check --expected` ([the rules](docs/DEVELOPMENT.md#which-checks-a-change-needs)). While you work, a part is enough (`scripts/check.sh rust-tests -p et-proto`). It is recorded as `rust-tests (focused)` and does not stand for the suite. Is the commit what was checked?

```sh
git notes --ref etd-checks show 'HEAD^{tree}'
```

## The delivery

On main: push, then `etd task done N -m "…" --commit HEAD` (more than one commit: `--base <the commit before the first>`). On a branch `task-N`: `etd task deliver N -m "…"`, and the owner reviews it. Implemented, checked, accepted, merged and released are five things: say only the ones that are true. A release or a deploy is the owner's decision.

Say the parts that the owner must not miss in options, not only in the text: `--skipped`, `--ran` (a check on another machine), `--compat`, `--risk`, `--focus`, `--depends` (`etd task help`). The review shows them beside what etd finds itself: the checks of that tree, the Accept, the merge, the release tag. An etd up to 0.0.52 has no such options: write them in the text.

```sh
etd task done 397 --commit f080001 \
  -m "scripts/check.sh gives seven checks one name each and records them with etd check. ci.yml runs the same script." \
  --ran "macos-check=passed on mac-mini, tree 4c9b6d4 (#420)" \
  --skipped "11 ignored tests=10 need a real Pi, 1 is a helper" --skipped "rust-tests on macOS" \
  --compat "No change of the protocol, a fixture or the daemon." \
  --focus "The exit codes 3 and 4 in scripts/check.sh"
```

The same as text, by example (#397):

```text
f080001 on main (tree 4c9b6d4). etd only; et-ios still pins afacc6a and needs no change.
What: scripts/check.sh gives seven checks one name each and records them with
etd check. ci.yml runs the same script. check-ios.sh is gone.
Depends on: etd check as in 0.0.52. The patches of #412 and #414 are made anew for it.
Checks on that tree: rust-format, rust-clippy, rust-tests (869 passed),
protocol-contract, live-integration, ios-check on trigkey; macos-check and
ios-check on mac-mini (#420); CI green.
Skipped: 11 ignored tests (10 need a real Pi, 1 is a helper); EtLink's
testEndToEnd (needs ET_PAIR_URL). rust-tests did not run on macOS.
Compatibility: no change of the protocol, a fixture or the daemon.
Risk: whoever types `etd check --name rust-tests` by hand still gets that name.
Look at: the exit codes 3 and 4 in scripts/check.sh, and the scopes in
docs/DEVELOPMENT.md, Named checks.
```

Write what you did not check as plainly as what you did. A check that is missing is found at review; one that is claimed is found after the release.
