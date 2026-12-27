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

## Files and environment

| What | Where |
|---|---|
| Keys and the network: `secret.key`, `network.json`, `network.key`, `rotations.json` (the key changes), `network.own.json` (the records this machine wrote) | the config directory: `~/.config/etd` |
| What runs now: `status.json`, `etd.sock`, `etd.lock`, `expose.json`, `hints.json`, `deliveries.jsonl`, `managed-sessions.json`, `proxy-password`, `moves/` | the state directory: `~/.local/state/etd` |
| What it keeps for you: `board.json` (the Board, on the machine that keeps it), `config-backups/`, `logbook/` | the data directory: `~/.local/share/etd` |
| All three | on macOS `~/Library/Application Support/etd`; with `ETD_HOME` that folder; on Linux also as `$XDG_CONFIG_HOME`, `$XDG_STATE_HOME` and `$XDG_DATA_HOME` say |
| Received files | `~/etd-downloads/`, or `$ETD_DOWNLOADS` |
| The log | the journal (`journalctl --user -u etd`), `~/Library/Logs/etd.log` on macOS, or `$ETD_LOG_FILE` |
| Who manages etd | `etd status --json` → `manager`: `nix`, `cli`, `app` or `manual` |

**What goes by itself** (`retention.rs`; 5 minutes after the start, then every 6 hours; the log says what went):

- What is left of a move after 24 hours: `moves/out-<id>/`, `move-<id>/`, `in-<id>.json`. How far a move was: after 30 days. The worktree, branch and transcript of a move stay.
- Lines of `deliveries.jsonl` whose file is gone, and the files that a stopped etd was about to send (`logbook-send/`).
- After 90 days: `config-backups/` (the newest 20 stay), the backups that `etd hook install` and `etd agents setup` made of an agent's settings (the newest 5 of each stay), and the hooks' marks (`told-shared/`, `autopilot-stale/`, `autopilot/`).
- Checkout slots (`~/<repo>-slot-<n>`, `board/slots.rs`) that no agent used for 3 days, with what git ignores in them. Work in one goes to a `wip/` branch first. Who has a slot: `.git/worktrees/<name>/etd-slot.json` in the repository.
- On an archive: reports and meta runs but the newest 90 (a run with an applied finding stays), and what was found in transcripts that are gone.
- **Transcripts stay**, unless you set a limit on the archive: `etd logbook keep 180d 20GB` (either is enough to remove one; `all`: no limit). It says at once how many are past the limit.

**Why the Logbook's index is JSON, not SQLite** (Board #323, measured on trigkey on 2026-12-26 with 288 transcripts, 848 MB):

- `index.json` (168 KB), `overview.json` (159 KB) and `signals.json` (498 KB) are written whole. Each write with its fsync takes 1.3 to 2.2 ms. SQLite's commit of one row, also with fsync, takes 1.4 ms: most of the cost is the fsync, not the size.
- SQLite would add a C library to each build (Linux, macOS, Nix) and a migration of `index.json`, the one of the three that cannot be made again from the transcripts.
- Look again when `signals.json` is over 5 MB (about 10 times as many transcripts), or when an app needs search in the full text. For search, only a new file next to the others: an FTS5 index of what people and agents said (28 MB of text) took 3.4 s to make, is 46 MB, and answers in under 1 ms. The transcripts stay the source, so it can be deleted and made again.

One etd runs per state directory: it holds a lock on `etd.lock` there, and a second etd with the same files stops at start. All variables: [PROTOCOL.md](PROTOCOL.md#environment).
