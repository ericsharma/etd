# Development

```sh
nix develop
scripts/test.sh
```

The tests start their own etds, tmux servers and manymux nodes (`mm --socket <temp>`, with private config and log directories). They never touch your running sessions. `scripts/test.sh` removes `$TMUX` anyway: inside a tmux pane, a tmux command without `-S` goes to that pane's server. By hand, `env -u TMUX cargo …`.

It runs the tests with cargo-nextest, those of all binaries side by side, and then the doc tests with cargo. Each test has a process of its own, so a `static` lock holds up no other test: two that share something need a group in `.config/nextest.toml`. There, those that start real daemons, tmux servers and nodes are the group `live`, 4 at a time (a new test binary of that kind goes into it), and the longest tests start first. `cargo test` runs the same tests, one binary after another, in 3 to 5 times the time. The Nix build of etd (`nix build .#etd`) runs the unit tests of etd, et-proto and et-transcript with cargo-nextest too, in its profile `nix`: a test that runs for 10 minutes is ended (SIGTERM, SIGKILL 10 s later) and fails the build, which a nix-daemon build would otherwise wait for without end (Board #469).

Some tests need programs besides cargo, which `nix develop` has: `mm` (the manymux tests), `node` (the fake Pi of et-link's live tests: 16.6, and 22.18 for the extension's) and tmux. Without one, such a test passes and tests nothing. At its end `scripts/test.sh` lists each test that was skipped, with what it lacked (it records nothing: [Named checks](#named-checks)); `scripts/check-test-tools.sh` says at once what is missing. In CI (`CI` is set) and with `ETD_REQUIRE_TOOLS=1`, a missing program fails the test instead; `scripts/selftest-tools.sh` shows both, with a PATH that has no node and no mm. A new test that needs one asks `tools::mm()` or `tools::node(…)` (`crates/etd/tests/support/tools.rs`).

## Named checks

`scripts/check.sh <name>` runs a check and records it under that name with `etd check --name`: the exit code and the end of the output, on the tree of the checkout as it is at the start. Commit exactly that, and the owner's review on the Board has the check. Use it, not `etd check -- cargo test …`: the Board compares checks by name and command, and shows any other run as an extra one.

```sh
nix develop -c scripts/check.sh rust-tests
```

| Name | Scope | Needs | In CI |
|---|---|---|---|
| `rust-format` | The format of every crate | Rust with rustfmt | each push |
| `rust-clippy` | clippy on every crate and its tests, warnings are errors, for the system it runs on | Rust with clippy | each push |
| `rust-tests` | Every test of the workspace, doc tests too; none is skipped. The tests with a real Pi are `#[ignore]` and not in it | Rust, cargo-nextest, node, tmux, mm | each push (Linux), each night (macOS) |
| `protocol-contract` | Part of `rust-tests`: the unit tests of et-proto, et-transcript and et-link, and the fixtures shared with the apps (`contract.rs`, `transcripts.rs`). et-ios has a check of this name for the Swift side of the same files | Rust | in `rust-tests` |
| `live-integration` | Part of `rust-tests`: live and managed sessions with the fake Pi, the daemon with a real tmux, manymux with a real `mm` | Rust, cargo-nextest, node, tmux, mm | in `rust-tests` |
| `macos-check` | clippy for the workspace on macOS, the Swift package EtLink (built, linked for iOS) and its tests, but `testEndToEnd`, which needs a real etd (`ET_PAIR_URL`) and is skipped. No Rust test runs: that is `rust-tests` on a Mac | A Mac with Xcode, Rust, rustup | for a change that needs it (`macos.yml`) |
| `ios-check` | The workspace with its tests compiles for macOS, and et-link for iOS. Nothing is linked | Rust, rustup | each push |

Rust is the version of `ci.yml`, cargo-nextest at least that of `.config/nextest.toml`, node, `mm` and tmux those of `scripts/check-test-tools.sh`. `nix develop` has all but rustup.

- **A focused run is an extra.** Arguments make a run a part of its suite, with a name of its own: `scripts/check.sh rust-tests -p etd --test board` is recorded as `rust-tests (focused)`, and its last lines say what it was. It never stands for `rust-tests`. `protocol-contract` and `live-integration` are quick evidence for a change there; neither replaces `rust-tests`. `macos-check` and `ios-check` have no parts.
- **A failure stays.** Its exit code and output are recorded, also after a later run passes. The review shows the last run on the delivered commit.
- **Exit 3: it did not run.** Each thing that is missing is named, and the run is recorded as failed, not left out.
- **Exit 4: the checkout changed while it ran.** The result is for neither state: run it again.
- **Other checks keep one name each**: `etd check --name pins -- scripts/check-pins.sh`, `--name shellcheck` (with 0.9.0, CI's: it stops at more than a newer one; the command is in `.etd/checks.json`), `--name stress -- scripts/stress.sh`, `--name nix-module` for the Home Manager test. A diagnostic that nobody will repeat runs without `etd check`.

`crates/etd/tests/checks.rs` checks all this with stand-ins for cargo and the programs. Do not rename a suite: earlier commits have the old name. A change of a scope goes into this table and that test.

### Which checks a change needs

`.etd/checks.json` says it, by the files that change. etd reads it from origin's main: the owner's review shows those checks as required, with how each stands on the delivered commit, and every other run apart ([PROTOCOL.md](PROTOCOL.md), "What a delivery says and what etd finds"). `scripts/affected.sh` reads the same file. Before a commit, with an etd after 0.0.52:

```sh
etd check --expected
```

It lists the checks that your change since origin's main needs, committed or not, and how each stands on this exact state.

- `checks`: `name`; `run`, how to run it; `cmd`, the command that `etd check` records for the whole check (a run of another command under that name does not count; absent: any does); `paths`; and `code` (`paths` and `words`): a file of those paths whose text has one of the words before or after the change. In a path, `*` is any characters, `/` too.
- `releases`: the tags that are releases (absent: `v*`).
- A change of the file counts once it is on main: a branch cannot take out a check of its own.
- `protocol-contract` and `live-integration` are not in it: `rust-tests` has them. `ios-check` is not: CI runs it at each push.
- A check that ran on another machine has its record there, so the review shows it as missing here. Say it in the delivery: `--ran "macos-check=passed on mac-mini, tree 4c9b6d4"`. The review shows that as your word.
- `etd task deliver` by an agent looks first, in its own checkout: while a required check of the delivered commit failed, is missing or ran on another state, nothing is delivered, and it prints each such check with its `run` (Board #446). Run them on exactly that state, commit it and deliver again. One that cannot run on this machine: `--skipped "ios-build=this machine has no Xcode"`; one that ran on another: `--ran`. Your own delivery from a shell, one without a commit, a child agent's for its parent, and a project without this file are not held; neither is `etd task done`.
- A rebase keeps the results when it brings only others' commits, none of which changes a file of the work (Board #474). etd finds the commit from before it in the reflogs, those of the other worktrees too: `etd check --expected` says that the result counts, `etd task deliver` lets it through, and the review shows it as of that commit. After one more edit of the work, a commit of others to one of its files, or a failed run since, it does not count.

## More on the tests

`crates/et-proto/tests/pi_worker` is a trial and no part of etd: a Pi worker for the Board, with crashes ([PI-WORKER.md](PI-WORKER.md)). Its tests with the real Pi are ignored; `scripts/pi-worker-offline.sh` runs them in a box.

The relay tests (`crates/etd/tests/relays.rs`, `crates/et-link/tests/relays.rs`) run an iroh relay in the test process (plain HTTP on localhost) and give every endpoint a DNS resolver that records each name it is asked (`tests/support/relay.rs`). It answers nothing for n0's domain (`iroh.link`), so n0's lookup, still on with own relays, finds nobody and the tests stay offline. `failover_uses_the_fallback_while_ours_is_down` stops and restarts a relay to check `relays::Failover`.

The Home Manager module has its own test (`nix/module-test.nix`): what it refuses, and what it writes for systemd and launchd. CI does not run it; after a change to `flake.nix`:

```sh
nix build --no-link .#checks.x86_64-linux.module
```

## Crates

| Crate | What |
|---|---|
| `crates/et-proto` | The wire types, framing and the network document: [PROTOCOL.md](PROTOCOL.md) |
| `crates/et-transcript` | What the lines of the agents' transcripts say, for etd and the apps: [TRANSCRIPTS.md](TRANSCRIPTS.md) |
| `crates/etd` | The daemon and its CLI, `etd-ssh` (manymux's `MM_SSH`), and `etd-probe` (a test client) |
| `crates/et-link` | The app's side, for Swift through UniFFI |

A test waits for a thing to happen, not for a time to pass: `until` in `crates/etd/tests/support/wait.rs`. A fixed `sleep` is only for what must *not* happen, or for an order that a slow machine cannot break.

`crates/et-link/tests/fixtures/*.json` has an example of each JSON that etd sends to the app, with every field. `tests/contract.rs` there checks that etd's types read and write exactly that, and the Swift tests read the same files. A new field, or a new kind of Board reply, goes into them too. `fixtures/transcripts/` has the transcripts and their turns ([TRANSCRIPTS.md](TRANSCRIPTS.md#tests)).

## The app's library

`scripts/build-ios.sh`, on a Mac with Xcode and rustup, builds et-link for the iPhone, the simulator and macOS, writes the Swift API, and puts both into the Swift package `apple/EtLink` (neither is in git). The old library stays until the new one is built. Then it links the package for iOS and runs its tests on the Mac.

- **Rust 1.99.0**, the version in the flake's nixpkgs, in `ci.yml`, `macos.yml`, `build.yml` and `build-ios.sh`: change them together (`scripts/check-pins.sh` compares the last four). `RUST_TOOLCHAIN` chooses another one for `build-ios.sh`.
- A new version of a dependency can break the build for iOS only (libc 0.2.190 did, with iroh 1.4). On Linux, `scripts/check-apple.sh` finds one that does not compile (CI runs it); it does not link, so after an update run `build-ios.sh` too.

## Changes that can break the Mac, or a lifecycle

CI tests each push on Linux only. `scripts/affected.sh origin/main HEAD` says which targeted checks a change needs, one line for each file and why (the rules are those of `macos-check` and `stress` in [`.etd/checks.json`](#which-checks-a-change-needs)):

- `macos`: platform code (a `.rs` file with `cfg(target_os)` or `cfg(unix)`, before or after), processes, the Swift bridge, dependencies. On a Mac, `scripts/check.sh macos-check` (`check-apple.sh --etlink`): clippy for the workspace and its tests on macOS, then `build-ios.sh` (the Swift package EtLink, linked for iOS, and its tests). `scripts/check.sh ios-check` only compiles, also on Linux (CI runs that at each push), with `true` for the C compiler: a4e7492 broke `capture::args` on macOS, and that check finds such a break.
- `lifecycle`: what starts, ends or retries a daemon, a live session or a managed Pi. `scripts/stress.sh` runs those tests 10 rounds with a busy loop for each CPU beside them (`-n`, `-l`; a failed round's output stays in `target/stress/`). A round takes about 40 seconds on mac-mini.

`.github/workflows/macos.yml` runs both on each push to main that needs them (the stress check with 5 rounds), and nobody waits for it. Each push has its own run: a newer one stops none. By hand, both: `gh workflow run macos.yml`.

When no macOS runner takes the job (it ends after 15 minutes, "not acquired by Runner"), or before the push of such a change, run it on a Mac. On mac-mini, outside `nix develop` (its rustc has no iOS target):

```sh
RUSTUP_TOOLCHAIN=1.99.0-aarch64-apple-darwin scripts/check.sh macos-check
```

From another machine: `etd agent start "Run scripts/check.sh macos-check at <commit> and report the result" --project etd --on mac-mini`. The record stays on that machine: say its result in the delivery. A rerun is `gh run rerun <run id> --failed`.

A defect found after its delivery gets a test that fails without the fix, and every time: hold open the moment that load only sometimes hits. `a_command_to_a_session_that_is_over_is_gone_before_it_is_dropped` (`live/serve.rs`) keeps an ended session in the registry, where the race of #390 lasted 100 ms.

## Test client

`etd-probe pair <link>`, `etd-probe hello <id>`, `etd-probe machines <id>`, `etd-probe exec-on <id> <host> <script>`, `etd-probe bench <id> <session>`.

`cargo run --example agent_ls -- <id> [host]` lists a machine's manymux sessions through etd.

## CI

`.github/workflows/ci.yml` runs on Linux at each push to main and on pull requests: `rust-format`, `rust-clippy` and `rust-tests` (the [named checks](#named-checks), through the same script, with nothing recorded), and the job `pins, shellcheck, iOS`: every place names the same manymux commit and Rust version (`scripts/check-pins.sh`), the shell scripts, and `ios-check`. `scripts/check-test-tools.sh` runs before the tests: a missing `mm`, `node` or tmux stops the job there. The tests on macOS run every night and for each release, not at each push: GitHub is short of macOS runners. A change that can break the Mac gets its own check ([above](#changes-that-can-break-the-mac-or-a-lifecycle)).

- **Do not wait for CI after a normal commit.** Push and go on; a red run is the next thing to fix.
- A newer push stops the older run, so a commit can be without a result: use a later one.
- Before you bump etd in nixos-config, check that CI is green for that commit (Linux is enough): `gh run list --workflow ci.yml --commit <full hash>`. For a Mac, look at the macOS tests of a release's run (`gh run list --workflow release.yml`) or of last night's: a release does not wait for them.
- Bump etd in nixos-config only for a release, a fix needed live now, or a test on real machines; else leave a note on the task: "on main, goes with the next bump".

## Releases

1. Set `version` in `Cargo.toml`, run `cargo check` (it updates `Cargo.lock`), and commit.
2. Push the commit and its tag together, without waiting for CI:

```sh
git fetch origin && git rebase origin/main
git tag -a v0.0.45 -m "etd 0.0.45"
git push --atomic origin HEAD:main v0.0.45
```

`release.yml` makes the release at once, and adds each platform's file as soon as it is built and its [smoke test](#release-smoke-test) passed: Linux after about 4 minutes, Apple silicon 7, Intel Macs 13. It does not wait for the tests, and no platform waits for another. `install.sh` takes the newest release that has a file for its machine.

The tests of the tag run at the same time and only report: the job `report` says which platforms the release is installable for, and what the tests found. When they are red, the release stays: put the fix on the Board (`etd task add`), and it goes into the next version.

It makes no release when the tag is not the version in `Cargo.toml`, and adds no file that does not build, whose `etd --version` prints another version, or whose `etd version --json` names another commit than the tag's ([build identity](ARCHITECTURE.md#build-identity)).

### Release smoke test

`scripts/release-smoke/` holds a small gate for each platform's package, with its fixtures. `smoke.sh` checks, in a minute and offline: the checksum, that the package has etd and etd-ssh for its target, their version and the commit etd was built from, install.sh's install over an older etd (`ETD_FILES_ONLY=1`, files from `fixtures/curl`), the upgrade from the last release (its key and its paired device stay), etd's start in its own folders, pairing and hello with `etd-probe --local` (an et/1 client of the same commit, on 127.0.0.1), a ping and a command, and the stop. `gate.sh` runs it in build.yml with the last release as the older package: a package that fails is not uploaded, install.sh keeps that platform at the older release, and the other platforms go on. `report.sh` says afterwards which platforms the release is installable for, and the long tests' result, apart from the packages.

CI tests the gate at each push (`selftest.sh`): with broken packages, a missing target and the fallback to an older release, without a tag. The same here, on a machine with its tools in `/usr/bin` (not NixOS):

```sh
nix develop -c cargo build -p etd --bins
scripts/release-smoke/selftest.sh target/debug
```

With an older package for this machine (0.0.52 or later: `gh release download v0.0.52 --pattern 'etd-v0.0.52-aarch64-apple-darwin.tar.gz*'`) as a second argument it tests the upgrade too. `SMOKE_KEEP=1` keeps smoke.sh's folders and logs.

A release has `etd-<version>-<target>.tar.gz` (with `.sha256`) for aarch64 and x86_64, macOS and Linux. `install.sh` finds the newest release by itself, and `etd update` runs the `install.sh` it was built with: keep the names of the files, or an older etd cannot update. Each file has a signed statement that this workflow built it: `gh attestation verify <file> --repo ericsharma/etd`.

A macOS job that got no runner ends after 15 minutes ("not acquired by Runner"): `gh run rerun <run id> --failed`.
