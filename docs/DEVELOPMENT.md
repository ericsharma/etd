# Development

```sh
nix develop
env -u TMUX cargo test
```

The tests start their own etds, tmux servers and manymux nodes (`mm --socket <temp>`, with private config and log directories). They never touch your running sessions. Remove `$TMUX` anyway: inside a tmux pane, a tmux command without `-S` goes to that pane's server.

The relay tests (`crates/etd/tests/relays.rs`, `crates/et-link/tests/relays.rs`) run an iroh relay in the test process (plain HTTP on localhost) and give every endpoint a DNS resolver that records each name it is asked (`tests/support/relay.rs`). It answers nothing for n0's domain (`iroh.link`), so n0's lookup, still on with own relays, finds nobody and the tests stay offline. `failover_uses_the_fallback_while_ours_is_down` stops and restarts a relay to check `relays::Failover`.

## Crates

| Crate | What |
|---|---|
| `crates/et-proto` | The wire types, framing and the network document: [PROTOCOL.md](PROTOCOL.md) |
| `crates/etd` | The daemon and its CLI, `etd-ssh` (manymux's `MM_SSH`), and `etd-probe` (a test client) |
| `crates/et-link` | The app's side, for Swift through UniFFI. `scripts/build-ios.sh` makes the xcframework, `apple/EtLink` is the Swift package |

## Test client

`etd-probe pair <link>`, `etd-probe hello <id>`, `etd-probe machines <id>`, `etd-probe exec-on <id> <host> <script>`, `etd-probe bench <id> <session>`.

`cargo run --example agent_ls -- <id> [host]` lists a machine's manymux sessions through etd.

## CI

`.github/workflows/ci.yml` runs `cargo fmt --check`, clippy (warnings are errors) and all tests on Linux and macOS, at each push to main and on pull requests. Its job `pins, shellcheck, iOS` checks that every place names the same manymux commit and Rust version (`scripts/check-pins.sh`), the shell scripts, and that et-link compiles for iOS (`scripts/check-ios.sh`, on Linux too). A newer push stops the older run, so a commit can be without a result: use a later one.

- Before you bump etd in nixos-config, check that CI is green for that commit on both platforms: `gh run list --workflow ci.yml --commit <full hash>`.
- Bump etd in nixos-config only for a release, a fix needed live now, or a test on real machines; else leave a note on the task: "on main, goes with the next bump".

## Releases

1. Set `version` in `Cargo.toml`, run `cargo check` (it updates `Cargo.lock`), and commit.
2. Push the commit and its tag together, without waiting for CI:

```sh
git fetch origin && git rebase origin/main
git tag -a v0.0.45 -m "etd 0.0.45"
git push --atomic origin HEAD:main v0.0.45
```

`release.yml` builds while `ci.yml` tests the commit on main, and publishes when both are green: about as long as CI alone. When main has no green run of the commit, it runs the checks itself. It publishes nothing when a check fails, when the tag is not the version in `Cargo.toml`, or when the built `etd --version` prints another version. Then fix it on main and release the next version.

A release has `etd-<version>-<target>.tar.gz` (with `.sha256`) for aarch64 and x86_64, macOS and Linux. `install.sh` finds the newest release by itself. Each file has a signed statement that this workflow built it: `gh attestation verify <file> --repo ericsharma/etd`.

GitHub often has no free macOS runner. A job that got none ends after 15 minutes ("not acquired by Runner"): `gh run rerun <run id> --failed`.
