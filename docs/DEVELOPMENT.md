# Development

```sh
nix develop
env -u TMUX cargo test
```

The tests start their own etds, tmux servers and manymux nodes (`mm --socket <temp>`, with private config and log directories). They never touch your running sessions. Remove `$TMUX` anyway: inside a tmux pane, a tmux command without `-S` goes to that pane's server.

The tests of live Pi sessions (`crates/et-link/tests/live.rs`) run a fake Pi under `node`, which `nix develop` has. Without node on PATH they pass and test nothing: with `-- --nocapture` they say `skipped`.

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

- **Rust 1.99.0**, the version in the flake's nixpkgs, in `ci.yml`, `build.yml` and `build-ios.sh`: change them together (`scripts/check-pins.sh` compares the last three). `RUST_TOOLCHAIN` chooses another one for `build-ios.sh`.
- A new version of a dependency can break the build for iOS only (libc 0.2.190 did, with iroh 1.4). On Linux, `scripts/check-ios.sh` finds one that does not compile (CI runs it); it does not link, so after an update run `build-ios.sh` too.

## Test client

`etd-probe pair <link>`, `etd-probe hello <id>`, `etd-probe machines <id>`, `etd-probe exec-on <id> <host> <script>`, `etd-probe bench <id> <session>`.

`cargo run --example agent_ls -- <id> [host]` lists a machine's manymux sessions through etd.

## CI

`.github/workflows/ci.yml` runs on Linux at each push to main and on pull requests: `cargo fmt --check`, clippy (warnings are errors), all tests, and the job `pins, shellcheck, iOS`: every place names the same manymux commit and Rust version (`scripts/check-pins.sh`), the shell scripts, and et-link compiles for iOS (`scripts/check-ios.sh`). The tests on macOS run every night and for each release, not at each push: GitHub is short of macOS runners.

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

`release.yml` makes the release at once, and adds each platform's file as soon as it is built: Linux after about 4 minutes, Apple silicon 7, Intel Macs 13. It does not wait for the tests, and no platform waits for another. `install.sh` takes the newest release that has a file for its machine.

The tests of the tag run at the same time and only report. When they are red, the release stays: put the fix on the Board (`etd task add`), and it goes into the next version.

It makes no release when the tag is not the version in `Cargo.toml`, and adds no file that does not build or whose `etd --version` prints another version.

### Release smoke test

`scripts/release-smoke/` holds a small gate for each platform's package, with its fixtures. `smoke.sh` checks, in a minute and offline: the checksum, that the package has etd and etd-ssh for its target, their version, install.sh's install over an older etd (`ETD_FILES_ONLY=1`, files from `fixtures/curl`), the upgrade from the last release (its key and its paired device stay), etd's start in its own folders, pairing and hello with `etd-probe --local` (an et/1 client of the same commit, on 127.0.0.1), a ping and a command, and the stop. `gate.sh` runs it in build.yml with the last release as the older package: a package that fails is not uploaded, install.sh keeps that platform at the older release, and the other platforms go on. `report.sh` says afterwards which platforms the release is installable for, and the long tests' result, apart from the packages.

The workflows do not call them yet: the workflow change is `scripts/release-smoke/workflows.patch`, applied with Board #412 once agents may push workflow files (#409).

Test the gate with broken packages, a missing target and the fallback to an older release, without a tag:

```sh
nix develop -c cargo build -p etd --bins
scripts/release-smoke/selftest.sh target/debug
```

With an older package for this machine (`gh release download v0.0.51 --pattern 'etd-v0.0.51-aarch64-apple-darwin.tar.gz*'`) as a second argument it tests the upgrade too. `SMOKE_KEEP=1` keeps smoke.sh's folders and logs.

A release has `etd-<version>-<target>.tar.gz` (with `.sha256`) for aarch64 and x86_64, macOS and Linux. `install.sh` finds the newest release by itself. Each file has a signed statement that this workflow built it: `gh attestation verify <file> --repo ericsharma/etd`.

A macOS job that got no runner ends after 15 minutes ("not acquired by Runner"): `gh run rerun <run id> --failed`.
