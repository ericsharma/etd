# How etd works

```
iPhone ──iroh──▶ etd on each machine ──▶ tmux, or the manymux node there
mm (any machine) ──MM_SSH=etd-ssh──▶ local etd ──iroh──▶ another machine's etd ──▶ mm agent
```

- **iroh.** Each machine and device is known by its key, not by an IP address. Connections are direct when possible, with an encrypted relay when not: n0's public relays, or your own with n0's as a fallback (`ETD_RELAYS`; see [PROTOCOL.md](PROTOCOL.md#relays)).
- **The network** is one list of members (machines and devices), signed by a network key. Machines hold that key. Phones and tablets do not, so only a machine can change the list. Each machine keeps a copy and sends changes to the others.
- **tmux.** etd serves tmux on its machine in control mode: one native page per window in the app.
- **manymux.** Sessions live on their machine and survive a dropped connection. manymux reaches other machines with `ssh <host> mm agent`. etd sets `MM_SSH=etd-ssh`, which does the same through the local etd and iroh. etd keeps manymux's machine list (`hosts.toml`) equal to the network's machines, so there is no `mm add`. `mm ls` and `mm attach` on any machine reach the sessions of every machine.
- **Pushes.** Each etd follows its own manymux node. A bell, a notification request or a failed exit in a session that nobody is attached to goes to the machines that have `ETD_NOTIFY_COMMAND` set. They run it. Set it on one machine. While the app is open, it tells the machines so, and they send no push.
- **Live sessions.** An agent that can say what it does (Pi, with etd's extension) tells the etd on its machine over a socket there. etd keeps that state in memory, with the last events, and the app follows it and sends prompts, stops and answers ([PROTOCOL.md](PROTOCOL.md#live-sessions-livesnapshot-livefollow-livecommand)). The transcripts, and so the Logbook, are apart from it. Where the owner turned it on, etd also runs a Pi itself, without a terminal, and speaks its RPC mode (`crates/etd/src/live/managed.rs`, `rpc.rs`; [PI.md](PI.md#managed-sessions)).
- **Repositories.** Each etd tells the Board's machine how the git repositories in its home folder stand to origin. When one machine pushed, the Board's machine asks the others to fetch, and each moves its clean checkouts forward (`git merge --ff-only`). git and origin stay the only place where code is stored. See the [README](../README.md#one-repository-on-many-machines-etd-repos).

## What `etd install` changes

- Installs `mm` with manymux's own installer when it is missing (pinned by its commit and SHA-256, for the version etd is tested with).
- Adds two user services (systemd or launchd): etd, and the manymux node.
- Adds one marked `MM_SSH` line to your shell's startup file: `~/.zshenv`; `~/.bashrc` and bash's login file; or `~/.config/fish/conf.d/etd.fish`. `etd uninstall` removes it from all of them.

It never restarts a running manymux node, and `etd uninstall` never stops one. A manymux node that etd did not start stays as it is. `etd install --no-service` installs only manymux: E.T. for Mac runs etd itself. On a Mac where E.T. does, a plain `etd install` (and `install.sh`) also sets up only manymux, and removes an etd service that an older version put next to E.T.'s.

Keep `etd` and `etd-ssh` in the same directory.

**`etd update`** (`crates/etd/src/update.rs`) has two parts:

1. The files. It runs `install.sh`, which is built into etd, for the newest release that has this machine's files, prereleases too, and puts them where this etd is. It never goes back to an older version. A download that is broken or does not start here changes nothing.
2. The service, only where `etd install` set it up: `etd install` of the new program, in a session of its own and with its output in `update.log` in the state directory. So it goes on when the command came through the etd that it stops. When the files are new already but an older etd still runs, `etd update` does only this part.

It refuses an etd in the Nix store or in E.T.'s bundle, and says what updates that one.

## Files and environment

| What | Where |
|---|---|
| Keys and the network: `secret.key`, `network.json`, `network.key`, `rotations.json` (the key changes), `network.own.json` (the records this machine wrote) | the config directory: `~/.config/etd` |
| What runs now: `status.json`, `etd.sock`, `etd.lock`, `expose.json`, `hints.json`, `deliveries.jsonl`, `managed-sessions.json`, `proxy-password`, `moves/` | the state directory: `~/.local/state/etd` |
| What it keeps for you: `board.json` (the Board, on the machine that keeps it), `config-backups/`, `logbook/` | the data directory: `~/.local/share/etd` |
| All three | on macOS `~/Library/Application Support/etd`; with `ETD_HOME` that folder; on Linux also as `$XDG_CONFIG_HOME`, `$XDG_STATE_HOME` and `$XDG_DATA_HOME` say |
| Received files | `~/etd-downloads/`, or `$ETD_DOWNLOADS` |
| Files that wait for a device | `blobs/` in etd's state directory, for 7 days |
| The log | the journal (`journalctl --user -u etd`), `~/Library/Logs/etd.log` on macOS, or `$ETD_LOG_FILE` |
| Who manages etd | `etd status --json` → `manager`: `nix`, `cli`, `app` or `manual` |
| Which build runs | `etd status --json` → `version` and `revision`; this program: `etd version --json` ([Build identity](#build-identity)) |

**What goes by itself** (`retention.rs`; 5 minutes after the start, then every 6 hours; the log says what went):

- What is left of a move after 24 hours: `moves/out-<id>/`, `move-<id>/`, `in-<id>.json`. How far a move was: after 30 days. The worktree, branch and transcript of a move stay.
- Files that waited 7 days for a device, and those for a device that was revoked ([PROTOCOL.md](PROTOCOL.md#files-for-a-device-inbox-done-notifyfile)).
- Lines of `deliveries.jsonl` whose file is gone, and the files that a stopped etd was about to send (`logbook-send/`).
- After 90 days: `config-backups/` (the newest 20 stay), the backups that `etd hook install` and `etd agents setup` made of an agent's settings (the newest 5 of each stay), and the hooks' marks (`told-shared/`, `autopilot-stale/`, `autopilot/`).
- Checkout slots (`~/<repo>-slot-<n>`, `board/slots.rs`) that no agent used for 3 days, with what git ignores in them. Work in one goes to a `wip/` branch first. Who has a slot: `.git/worktrees/<name>/etd-slot.json` in the repository.
- On an archive: reports and meta runs but the newest 90 (a run with an applied finding stays), and what was found in transcripts that are gone, their text in the search index too.
- **Transcripts stay**, unless you set a limit on the archive: `etd logbook keep 180d 20GB` (either is enough to remove one; `all`: no limit). It says at once how many are past the limit.

**Why the Logbook's index is JSON, not SQLite** (Board #323, measured on trigkey on 2026-12-26 with 288 transcripts, 848 MB):

- `index.json` (168 KB), `overview.json` (159 KB) and `signals.json` (498 KB) are written whole. Each write with its fsync takes 1.3 to 2.2 ms. SQLite's commit of one row, also with fsync, takes 1.4 ms: most of the cost is the fsync, not the size.
- `index.json` cannot be made again from the transcripts, so a move to SQLite would need a migration. Look again when `signals.json` is over 5 MB (about 10 times as many transcripts).

**The SQLite files** are `logbook/search.db`, for the app's full-text search (`LogSearch`, Board #431, `logbook/search.rs`: FTS5, one row per turn with the prompt and the agent's text), and `logbook/usage.db`, for the tokens of each reply by hour (`LogUsage`, Board #451, `logbook/usage.rs`). Each is an index only, and the transcripts stay the source (`logbook/sqlite.rs`):

- Each ask first reads what is new, from where the last one ended. Nothing reads for them when nobody asks.
- A broken file, or one of another version (`SCHEMA` in its module), is deleted and made again. To do it by hand: stop etd, remove `search.db*` or `usage.db*`, start etd.
- A transcript that retention removed goes from it too, at the next clean-up or search, and its text is overwritten in the file.
- SQLite comes with etd (`rusqlite`, `bundled`), so each build compiles one C library more. et-link has none of it.

One etd runs per state directory: it holds a lock on `etd.lock` there, and a second etd with the same files stops at start. All variables: [PROTOCOL.md](PROTOCOL.md#environment).

## Build identity

The version names a release, and every build of main until the next release has it too: 880204c and 4e5f61d both say 0.0.51, and only the second has managed Pi. The **revision** names the build: the commit it was built from (Board #394, `crates/etd/src/revision.rs`).

| Who asks | What answers |
|---|---|
| E.T. for macOS, of the etd in its bundle | `etd version --json` → `{"revision": "4e5f61d…", "version": "0.0.51"}` |
| E.T. for macOS, of the running daemon | `etd status --json` → `version` and `revision`, next to `pid`, `manager` and the rest |
| A person | `etd version`, and the line `revision` of `etd status` |

`etd --version` still prints only `etd 0.0.51`: the release smoke test compares it with the tag.

**Where it comes from**, at build time, the first that has one:

1. `ETD_REVISION`, as it is. The flake sets it to `self.rev`, or `self.dirtyRev` for a checkout with changes: its source has no .git.
2. git, when the crate is in a checkout of etd, also a submodule (E.T.'s `Vendor/etd`, built by `scripts/build-etd-mac.sh` there): the full commit of `HEAD`, with `-dirty` when `Cargo.toml`, `Cargo.lock`, `crates/` or `install.sh` differ from it (a file nobody added does not count). A release is built in the tag's checkout, and the [release smoke test](DEVELOPMENT.md#release-smoke-test) in `build.yml` checks that each package says the tag's commit.
3. None: a source archive, or a folder inside another repository.

No time and no machine goes into it. One tree built twice says the same, and cargo builds nothing again when nothing changed.

**Reading it:**

- With `"running": true`, `etd status --json` always has `"revision"`: a string, or `null`. `null`: the daemon does not say. It is older (every release up to 0.0.51, and main before Board #394), or was built without one. An older CLI's `etd status --json` has no `revision` key: read that as `null`. An older CLI answers `etd version --json` with its usage text and exit code 1.
- The same build: both are strings and equal. Different strings, or `null` for the daemon only: another build. E.T. restarts only its own login item, as `restartIfOld` does today, and leaves an etd of Nix, `etd install` or a person alone. After the restart, wait for the bundled revision. If it does not come, log it and do not restart again.
- No revision in the bundle (E.T. built from a source archive): compare the versions, as before.
- `-dirty` is for development: two builds of one commit with other changes say the same.
- The revision says which build runs, not what it can do. Ask the daemon for each feature, as before: managed Pi is `Agents`' `live.managed` ([PROTOCOL.md](PROTOCOL.md#managed-sessions-livestart)), and an etd that does not know a request answers that it "does not know this request". Never derive a feature from the revision or the version.
