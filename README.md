# etd

<a name="why-it-is-cool"></a>

`etd` connects [E.T.](https://github.com/ericsharma/et-ios) on your iPhone, iPad or Mac to terminal sessions on your Linux and macOS machines. If your connection drops, the session keeps running.

Install the daemon on each computer and pair your device once. You can open tmux and [manymux](https://github.com/rayfish/manymux) sessions, send files and coordinate coding agents across machines without a VPN, SSH keys or manual port forwarding.

[Get started](#get-started) · [Commands](#commands) · [Networking](#networking) · [Agents and the Logbook](#agents-and-the-logbook) · [The Board](#the-board) · [Repository sync](#repository-sync) · [Security](#security)

> **Experimental.** The protocol can change between releases.

## Get started

**Only invite devices you trust.** By default, a member can run commands and write files as your user on every machine in the network. See [Security](#security) before adding someone else's computer.

### Install on the first machine

On macOS, [download E.T. for Mac](https://github.com/ericsharma/et-ios/releases/latest) and move it to Applications. Open the app and choose **Make this Mac a machine** → **Start a new network**. The app runs etd for you.

For a command-line install on Linux or macOS, run the installer as your regular user.

```sh
curl -fsSL https://raw.githubusercontent.com/ericsharma/etd/main/install.sh | sh
```

The script installs the newest available build for your platform, including prereleases. It puts `etd` and `etd-ssh` in `~/.local/bin` and runs `etd install` to set up systemd or launchd user services and install manymux (`mm`) if needed.

- Prebuilt binaries support x86-64 and ARM64 on macOS and glibc-based Linux. See [Other installs](#other-installs) for Nix and source builds.
- If your shell can't find `etd`, add `~/.local/bin` to your `PATH` or use the full path printed by the installer.
- On Linux, run `loginctl enable-linger "$USER"` if you want the services to keep running after you log out.

### Update etd

Run this on each machine that you installed with the command-line installer.

```sh
etd update
```

It installs the newest release for your platform, including prereleases, and restarts etd with the same settings. Your manymux sessions keep running. [Managed Pi sessions](docs/PI.md#managed-sessions) end, and your devices reconnect.

If Nix or E.T. for Mac runs etd, the command changes nothing and tells you what to update instead. A machine with etd 0.0.53 or older doesn't have the command yet: run the installer again.

### Pair your phone or tablet

1. [Build and install E.T.](https://github.com/ericsharma/et-ios#build) on your iPhone or iPad. There is no public TestFlight link yet.
2. Run `etd invite` on the computer or use the QR code in E.T. for Mac.
3. Scan the code with your device. Each invitation works once and expires after 10 minutes.
4. On the computer, run `mm new -n hello`. Open **hello** in E.T. to see the same session.

## Add a machine

1. Install etd on the new machine.
2. On a machine already in your network, run `etd invite --machine`.
3. Run the printed `etd join <link>` command on the new machine. In E.T. for Mac, you can choose **Join a network** and paste the link.
4. Run `etd members` to check the list. Devices already paired with the network learn about the new machine automatically.

Open a new terminal and run `mm ls` to list sessions across machines. For example, `mm attach laptop/hello` opens the `hello` session on `laptop`.

The installer sets `MM_SSH` to use `etd-ssh`. If you already maintain a manymux host list or run your own node, follow the installer's instructions to connect it to etd.

## Commands

Run `etd help` for the commands in your installed version. Some commands have their own help, including `etd move help`, `etd task help` and `etd lock help`.

| Command | What it does |
| --- | --- |
| `etd status` | Show this machine's ID, addresses, connections and forwarding rules. |
| `etd version` | Show this program's version and the commit it was built from. `etd status` shows the running daemon's ([build identity](docs/ARCHITECTURE.md#build-identity)). |
| `etd members` | List the machines and devices in your network. |
| `etd invite` | Show a device QR code. Add `--machine` to invite a computer or `--url` to print just the link. |
| `etd join <link>` | Join an existing network. |
| `etd revoke <name>` | Remove a lost or unwanted member from the network. |
| `etd manage <name>…` | Restrict which machines a member can reach. Read [Security](#security) first. |
| `etd send report.pdf laptop` | Send a file to `~/etd-downloads/` on `laptop`. You can specify multiple files and folders. |
| `etd send shot.png iPhone` | Keep a copy for your phone or tablet, for 7 days. Only that device can fetch it, from this machine. |
| `etd files` | List files received across the network. Use `etd files rm <path>` to delete a local download. |
| `etd move` | [Continue a Claude Code session on another machine](#move-a-claude-code-session). |
| `etd expose`, `etd forward` | [Share a service](#share-a-service-with-etd-expose) or [use it locally](#use-a-remote-service-with-etd-forward). |
| `etd agents`, `etd logbook`, `etd meta` | [Inspect coding agents, transcripts and reports](#agents-and-the-logbook). |
| `etd board`, `etd task`, `etd tell`, `etd inbox` | [Manage tasks and messages](#the-board). |
| `etd hook install` | [Connect Claude Code to the Board](#get-alerts-when-an-agent-needs-you). |
| `etd autopilot`, `etd machines`, `etd agent` | [Schedule approved work](#autopilot), inspect capabilities or [delegate to a child agent](#child-agents). |
| `etd lock`, `etd slot` | [Coordinate shared resources](#locks) and [reserve separate checkouts](#checkout-slots). |
| `etd check` | [Record a check for review](#review-a-delivery). |
| `etd repos` | [Check which repositories are up to date](#repository-sync). |
| `etd install`, `etd uninstall` | Set up or remove the user services. Reinstalling preserves service settings. |
| `etd update` | [Update etd to the newest release](#update-etd). |

### Send files to a session

Run `etd send report.pdf laptop:hello` to send the file to `laptop` and type its path into the `hello` session. Use a colon for `etd send` and a slash for `mm attach`.

### Move a Claude Code session

Use `etd move [<machine>/]<session> <destination>` to continue work on another computer. First, preview the move from `laptop` to `desktop`.

```sh
etd move --dry-run laptop/hello desktop
```

The preview checks both machines and lists the destination worktree, account, transfer size, Claude options and any blockers. It leaves the running session alone.

- The destination needs a checkout with the same Git origin. etd looks in `~/<repo>` and one level deeper, such as `~/work/<repo>`. Use `--repo <folder>` to specify the checkout.
- Commit submodule changes in the submodule and then in the parent repository. Otherwise the move stops before interrupting the session.

When you're ready, run `etd move laptop/hello desktop`. After the current turn, Claude continues in a new worktree with the conversation, branch, uncommitted changes and new files. If the destination uses a different Claude account, it gets a copy of the conversation. The original files stay on the source machine.

## Networking

[iroh](https://iroh.computer) identifies each machine by its key, so you can switch networks without reconfiguring etd. Devices connect directly when possible. Otherwise, a relay carries the encrypted traffic.

All settings below are optional. Pass environment variables to `etd install` to save them in the service. Pass an empty value to clear one, as in `ETD_PORT= etd install`. If you run the daemon directly, set the variables in its environment. See the [environment reference](docs/PROTOCOL.md#environment).

### Your own relays

By default, etd uses [n0](https://n0.computer)'s public iroh relays and publishes machine addresses to n0's DNS for discovery by key. To carry relay traffic yourself, run [iroh relays](https://github.com/n0-computer/iroh/tree/main/iroh-relay) and configure each machine.

**Update the app and all machines first.** Older versions can't read a network document that includes relays. Once updated, you can switch machines in any order without pairing again.

| Installation | Example |
| --- | --- |
| Home Manager | `services.etd.relays = [ "https://relay.example.org" ];` |
| CLI | `ETD_RELAYS=https://relay.example.org etd install` |

Separate relay URLs with commas or spaces. The app reads the relay list from the network document. Discovery still uses n0's DNS. After two failed checks about 30 seconds apart, etd and the app add n0's relays until one of yours responds.

Run `etd status` to see the active relays. Clear `ETD_RELAYS` to return to the defaults.

### Direct connections from outside the LAN

If traffic often goes through a relay, a fixed UDP port can help devices connect directly. With a fixed port, etd requests a mapping from the router using UPnP, NAT-PMP or PCP. By default, etd picks a random port and makes no mapping request.

| Installation | Example |
| --- | --- |
| Home Manager | `services.etd.port = 44256;` |
| CLI | `ETD_PORT=44256 etd install` |

Allow inbound UDP on that port in the host firewall. On NixOS, use `networking.firewall.allowedUDPPorts = [ 44256 ];`. Choose a different port for each machine behind the same router. If the router disallows automatic mappings, forward the port manually. The port carries encrypted QUIC traffic for etd.

### LAN web pages from the app

To open a page such as `http://seerr.local` in E.T. while away from home, choose a machine on your home LAN and allow it to connect to that service. Forwarding is off by default.

| Installation | Example |
| --- | --- |
| Home Manager | `services.etd.forward = [ "seerr.local:80" ];` |
| CLI | `ETD_FORWARD=seerr.local:80 etd install` |

Use `etd status` to check the rules. All members with access to this machine can use the services you allow. Idle TCP connections close after 10 minutes.

#### Forwarding rules

- Separate `host:port` rules with commas or spaces. Quote the value in a shell if it includes spaces or wildcards.
- A host can be a name such as `*.local`, an IP address or a network such as `192.168.0.0/24` or `[fd00::]/8`. The forwarding machine resolves names, including `.local` names if it supports mDNS.
- A port can be a number, a range such as `47998-48000` or `*`. Rules allow TCP by default. Use a separate rule with the `udp/` prefix for UDP, such as `udp/127.0.0.1:47998-48000`.
- Loopback, link-local, multicast and broadcast addresses require an explicit address rule. For loopback, `localhost` also works. Even `*:*` excludes these addresses.

#### Browser bookmarks

To add bookmarks to the app's Browser, set `ETD_LAN_BOOKMARKS='Seerr=http://seerr.local,AdGuard=http://adguard.local'` when running `etd install`. With Home Manager, use `services.etd.lanBookmarks = { Seerr = "http://seerr.local"; };`.

Separate entries with commas or newlines. The first `=` separates the name from its HTTP or HTTPS URL. etd skips malformed entries and logs a warning. Each destination still needs a forwarding rule.

<a name="ports-open-while-you-want-them-etd-expose"></a>

### Share a service with etd expose

Use `etd expose` to change forwarding rules on a running machine, including a Mac where E.T. manages the daemon. For example, to share a local web server with your network, run these commands on the host.

```sh
etd expose 127.0.0.1:8096
etd expose
```

The first command **replaces the previous list**. The second shows the current list. The [same rules](#forwarding-rules) apply as for `ETD_FORWARD`. etd saves the list in `expose.json` in its state directory, so it survives restarts.

Run `etd expose off` to clear the list. Any rules in `ETD_FORWARD` still apply. Connections that lose access close within about two seconds.

<a name="ports-of-another-machine-here-etd-forward"></a>

### Use a remote service with etd forward

On a second machine, run `etd forward desktop tcp:8096` to reach the web server above if its host is named `desktop`. Open `http://127.0.0.1:8096` locally. Press Ctrl-C to stop forwarding.

**Every user of the local machine can use the forwarded ports while the command runs.** The listeners bind to `127.0.0.1` and connect to loopback on the remote host.

- Ports keep their numbers by default. Use `tcp:8080=80` to map local port 8080 to remote port 80.
- Supply lists and ranges such as `tcp:80,8000-8001` or `udp:47998-48000`. UDP uses QUIC datagrams over a separate iroh connection (`et-udp/1`). Large packets are split across datagrams.

#### Stream from Sunshine to Moonlight

1. On the gaming PC, run `etd expose sunshine`.
2. On the laptop, run `etd forward desktop sunshine`, replacing `desktop` with the PC's network name.
3. Add `127.0.0.1` as a host in Moonlight and pair with Sunshine's PIN.

The preset uses TCP ports 47984, 47989, 47990 and 48010. It also uses UDP ports 47998–48000, 48002 and 48010. These ports must be free on the laptop.

<a name="lan-web-pages-on-a-computer-etd-proxy"></a>

### Open LAN pages in a desktop browser

Enable the HTTP proxy on your computer and choose a machine on your home LAN to handle requests. The example uses `desktop` as the home machine. Configure its [forwarding rules](#forwarding-rules) first.

| Installation | Example on your computer |
| --- | --- |
| Home Manager | `services.etd.proxy = { listen = "127.0.0.1:8080"; via = "desktop"; };` |
| CLI | `ETD_PROXY=127.0.0.1:8080 ETD_PROXY_VIA=desktop etd install` |

Set your browser or system proxy configuration URL to `http://127.0.0.1:8080/proxy.pac`. On macOS, open **System Settings → Network → your network → Details → Proxies → Automatic proxy configuration**.

The configuration sends `*.local` through the proxy and connects directly to other destinations. Add an IPv4 network with `ETD_PROXY_ROUTE=192.168.0.0/24` if needed. Check for overlapping addresses on networks you visit.

- **On the LAN**, the proxy tries to reach `.local` hosts directly. If a lookup gets no answer, it can reuse the last working address for up to an hour, provided the computer's own address hasn't changed and it hasn't slept.
- **Through the home machine**, the proxy checks which user opened the connection. On Linux and macOS, browsers running as the same user as etd can connect without a password. Other users need the username `etd` and the password in the state directory's `proxy-password` file. Run `etd status` to find it.

The proxy listens only on loopback. It tunnels HTTPS with CONNECT and forwards one plain HTTP request per connection.

## Agents and the Logbook

Run `etd agents` to see which coding agents are installed and what E.T. supports for each one. Use `etd agents status` for JSON with account information, usage limits and running processes.

### Get alerts when an agent needs you

For Claude Code, run `etd hook install` or set `services.etd.claudeHooks = true;` in Home Manager. The installer adds hooks to `~/.claude/settings.json` and preserves existing hooks. Use `etd hook uninstall` to remove them.

Each new session gets the Board rules, its tasks and a list of agents working on the same project. The hooks flag stale or unfinished work and suggest a [checkout slot](#checkout-slots) if another agent is using the directory.

Messages arrive at the next prompt or just before the agent stops. To prevent two agents from keeping each other active, hooks deliver messages at stop up to three times an hour. Hook failures are silent and return exit code 0.

For Codex, Gemini CLI and Grok Build, preview the changes with `etd agents setup codex`, substituting `gemini` or `grok` as needed. Add `--write` to back up the file and install the hooks alongside existing ones. Use `--undo` to remove them.

| Agent | Hook file | When alerts work |
| --- | --- | --- |
| Codex | `~/.codex/hooks.json` | Trust the hooks at the next start. Use `/hooks` to inspect them. |
| Gemini CLI | `~/.gemini/settings.json` | Install the hooks with `--write`. |
| Grok Build | `~/.grok/hooks/etd.json` | Grok also runs Claude Code's hooks in trusted folders, so one installation is enough. |

The Board shows `needs-you` when an agent asks for permission or, in Claude Code, asks you a question. For Claude Code and Codex it also says what the agent wants: the command, the file, or the question with its choices. Sessions marked **Do not record** keep those words on their machine. The status can persist until the turn ends or you send another prompt. When an error such as a usage limit ends a turn of Claude Code or Grok Build, the Board shows `failed` and the reason. Run `etd hook install` again after an update to add new hooks. Antigravity CLI has no permission hook.

For Pi, run `etd agents setup pi` to inspect the optional extension. See the [Pi guide](docs/PI.md) for installation, live controls, sessions without a terminal and version requirements.

### Archive transcripts and generate reports

Run `etd logbook` to see what this machine sends and stores. Transcript collection starts when you designate an archive with `etd logbook archive on`.

**An archive receives full transcripts, including tool output that may contain secrets.** Sessions marked **Do not record** stay on their host.

Nightly reports are on by default. Reports and the meta agent send excerpts to the selected provider using the archive machine's account. Review [how etd handles transcripts and secrets](docs/SECURITY.md) before enabling an archive.

| Command | Effect on the archive |
| --- | --- |
| `etd logbook keep 180d` | Delete transcripts older than 180 days. By default, the archive keeps everything. |
| `etd logbook redact archive` | Remove recognized secrets from newly archived lines. Existing lines stay unchanged. |
| `etd logbook overview` | Show each conversation's headline, last prompt and last reply. |
| `etd logbook report` | Read the latest report. Add `--refresh` to generate one. |
| `etd logbook schedule off` | Turn off nightly reports. |
| `etd meta run` | Read suggested improvements to agent instructions. Add `--refresh` to rerun the analysis. |

<a name="the-board-tasks-and-messages-for-you-and-your-agents"></a>

## The Board

The Board shares tasks and messages across your network. By default, the first Logbook archive in alphabetical order hosts the Board. To choose a different host or use the Board without archiving transcripts, set `ETD_BOARD` to the same machine name on every computer. For example, run `ETD_BOARD=desktop etd install` on each one.

Run `etd board` to see your tasks, pending confirmations, agents and locks. Use `etd task help` for the full command list.

### Tasks and messages

Replace the sample task numbers, machine names and sessions with your own.

| Command | Action |
| --- | --- |
| `etd task add "Reconnect Spotify" --for you` | Add a personal task. Use `--for anyone` for shared work or name an agent with `--for <machine>/<session>`. |
| `etd task show 7` | Read the task, its prerequisites and notes. |
| `etd task claim 7` | Take responsibility for the task. |
| `etd task done 7 -m "Fixed in b80b7a4"` | Mark it complete with a note. |
| `etd task start 5 --on mac-mini` | Start Claude Code on the Mac in session `task-5`. |
| `etd tell mac-mini/task-5 "Please check the widget"` | Send a message. Add `--wake` to prompt an idle agent to read it. |
| `etd inbox` | Read your messages. Use `--peek` to leave them unread. |

#### Duplicate tasks

To correct a task, name only what changes: `etd task edit 7 --title "…" -m "…" --project etd --needs xcode`. Each `--ref` or `--needs` list replaces the old one, and `''` clears a field. An agent can edit only a task it added, until another agent takes it or you mark it auto. The agent at work on a task gets a message about your edit.

When an agent runs `etd task add`, etd checks all projects for similar open tasks and tasks completed in the past 24 hours. If it finds a match, add a note with `etd task note 7 -m "…"` or retry with `--new` for distinct work.

#### Import a Markdown plan

Run `etd task import` in a repository. It scans `docs/*.md` and `plans/*.md` for tables with a Status column and imports each `todo` row once. A `C` in the Who column assigns the task to you. Other rows are open to anyone.

`etd task done` updates the row with the date and Board number. Commit that edit with the work. When you accept a branch, etd updates the task's row in a separate commit if it still says `todo`.

#### Offline machines

Starting a task reserves it before the session opens. A failed start reopens the task. If the machine is asleep, the Board waits up to 24 hours for it to return. After that, it reopens the task and sends a notification. Use `etd task reopen 5` to cancel the wait or `etd task start 5 --on desktop` to redirect it.

A wake request can also wait for a machine. It types a fixed reminder only when hooks report the agent is idle or done. It never types your message into a permission prompt.

### Owner confirmations

Inside Claude Code, `CLAUDECODE` identifies the caller as the agent in the current manymux session. An agent can unset that variable, so a shell command alone can't prove you approved a change.

Only you can start tasks, wake agents, answer their questions on the Board, accept or revise deliveries, change Autopilot settings, set task automation or priority, and run `etd repos fix`. Once a task is starting, running, waiting or in review, the Board also restricts who can claim, complete, drop, block, reopen or reassign it. Editing a task that you wrote or marked auto, or that an agent has, needs you too.

When you request one of these changes from a shell, **confirm it in E.T.** The CLI waits up to 60 seconds for your decision. The request remains valid for 10 minutes, even if the CLI stops waiting. Denying it or letting it expire leaves the Board unchanged.

Notifications can truncate long messages. Read the full request with `etd board` before confirming. Agents see the source of shell-created tasks, messages and notes. To give approval, write in the app or confirm an `etd tell --wake` request.

<a name="locks-one-agent-at-a-time-on-a-shared-resource"></a>

### Locks

Give each shared resource one lock name. For example, have every agent building E.T. on `mac-mini` run this command from the directory containing `ET.xcodeproj`.

```sh
etd lock run --fail-closed --wait-timeout 10m mac-mini/xcode -- xcodebuild -scheme ET build
```

`etd lock run` waits for the lock, runs the command, releases the lock and returns the command's exit status. Run `etd lock` to see holders and waiters. The Board displays the program name without arguments unless you supply `--label <text>`.

- **By default, the command can run unlocked** if the Board is unreachable. etd prints a warning. If the Board stops responding while you're already queued, etd waits up to five minutes first.
- Use `--fail-closed` to require a lock before starting. If the Board is unavailable with this option, or if the wait exceeds `--wait-timeout`, etd exits with code 75 without running the command.
- Locks renew every 30 seconds and expire when the holder's session ends or three minutes after the last renewal. The Board saves locks across restarts. Restarting etd leaves the command running.
- Nested scripts inherit held locks through `ETD_LOCKS`, so they can reuse a lock without waiting on themselves.

<a name="autopilot-idle-machines-take-approved-tasks"></a>

### Autopilot

Autopilot starts approved Claude Code tasks on machines with available capacity. Run `etd machines` to see their capabilities and `etd autopilot` to see usage, approvals and the next eligible task.

To queue work that requires Xcode, create a shared task. **If Autopilot is on and a standing approval covers the task, it can start immediately.**

```sh
etd task add "Build E.T." --project et-ios --for anyone --needs xcode
```

You can approve a single task or grant standing approval for a project.

- To approve task 14, run `etd task auto 14`. Use `etd task priority 14` to put it ahead of ordinary tasks.
- To allow up to six starts per 24 hours for `et-ios` on `mac-mini`, run `etd autopilot allow et-ios --per-day 6 --until YYYY-MM-DD --on mac-mini` with your chosen end date. Use `etd autopilot revoke <id>` to remove the approval.
- To cover every project that has no approval of its own, name `'*'` in quotes: `etd autopilot allow '*' --per-day 3`. The number counts all of those projects together. A project with its own approval keeps that one's machines and number, also when it is used up for the day.

Run `etd autopilot on` to enable dispatch or `etd autopilot off` to stop new automatic starts. See [Child agents](#child-agents) for work that can still start independently.

#### Routines

A routine adds the same task again and again, at the times of a cron line in UTC. It needs a standing approval of its project, and each start counts there.

```sh
etd autopilot every "0 3 * * *" "Run every test and fix what fails" --project etd -m "Report what you skipped."
etd autopilot every "0 4 * * 1" "Compare the docs with the code and fix what drifted" --project etd
etd autopilot every "30 4 * * 6" "Repository hygiene: old branches, dead code, stale dependencies" --project etd
```

- When the time comes, the routine waits for a machine with a free slot that no other task takes. That is an idle login, or quota that expires soon.
- It has one task at a time. If you have not accepted or closed the last one, that time passes. Missed times count once.
- `etd autopilot` lists the routines, when each is next, and what it waits for. `etd autopilot routine <id> off`, `on` or `remove` changes one. You confirm each change in E.T.

#### How Autopilot chooses work

Every two minutes and after each Board change, Autopilot looks for approved tasks marked `--for anyone`. It skips tasks with unfinished `--after` prerequisites, then takes priority tasks first and the oldest within each group. The machine must have the project, the required capabilities and a free slot.

- Machines report Claude usage every five minutes and capabilities hourly. A machine without a valid Claude login can report its capabilities but can't take automatic work.
- Autopilot pauses new starts at 80% of the five-hour usage limit or 70% of the weekly limit, and for 10 minutes after you type a prompt on that machine.
- Each machine has one slot by default. Use `etd autopilot slots <machine> <count>` to change it. A machine with at least one slot gets an extra slot when the five-hour window resets in under 90 minutes and more than 40% remains.

The agent runs in session `task-<id>`. When agents share a repository, etd gives the task a [checkout slot](#checkout-slots) and branch `task-<id>` based on the default branch on `origin`.

The agent has a budget of 150 tool calls and two hours. Hooks remind it at the halfway point and prompt it to hand off at the limit. Its instructions restrict it to the assigned task and forbid deploying, deleting, publishing or spending money.

#### Review a delivery

An agent records checks with commands such as `etd check --name rust-tests -- cargo test`. Results belong to the exact Git tree checked. The agent submits its work with `etd task deliver 14 -m "…"`. It can name what it skipped, the risks and what to look at first (`etd task help`); etd shows that as the agent's word, apart from what it finds itself.

A project can say in `.etd/checks.json` [which checks a change needs](docs/DEVELOPMENT.md#which-checks-a-change-needs). The review then lists those as required and says for each whether it passed on exactly this commit, only on an earlier one, or not at all. `etd check --expected` shows an agent the same list before it commits, and `etd task deliver` sends the work back to the agent while one of them failed or is missing, unless it says why with `--skipped`.

For a task with a branch, inspect the commits, diff and checks in E.T. or run `etd task changes 14`. That also says whether the work is accepted, merged and in a release tag, each on its own evidence, and still answers after the task is done. Whether a machine runs it, it does not say. Choose **Accept** or **Revise** in the app, or use the CLI.

- `etd task accept 14` merges the task branch into the default branch on `origin`, creating a merge commit if needed. etd checks the remote again before marking the task done. A conflict sends the task back for a rebase. A failed push leaves it in review with Git's error.
- `etd task revise 14 -m "Please test the widget too"` sends your feedback to the same agent, reopening its session if needed. A revision during a merge keeps the task with the agent.

After completion or cancellation, etd removes a local task branch only when the session has ended, the checkout is clean and the remote default branch contains all its commits. If the machine is offline, cleanup waits. If the branch must stay, a task note explains why.

<a name="child-agents-an-agent-gives-a-part-of-its-work-to-another-one"></a>

### Child agents

**Child agents can start even when Autopilot is off.** They need no standing approval or tap from you. Autopilot budgets and usage ceilings don't apply. Children can start more children, and all of them consume Claude usage.

An agent can delegate work to another machine with a Claude login, the repository and a compatible version of etd. For example, the parent can ask a Mac to run UI tests.

```sh
etd agent start "Run the UI tests on a Mac and report any failures" --project et-ios --on mac-mini
```

The parent can then run `etd agent wait 21`, replacing `21` with the returned task number.

The child runs in its own session, checkout slot and branch under the destination machine's permission settings. Its instructions explain that the request comes from an agent and grants no approval to delete, deploy, publish or pay.

The child pushes its branch and delivers the result to the parent for merging. A parent that isn't waiting gets a message when the child finishes and a reminder at its next idle prompt.

If the parent's session ends, including through `/clear`, or the Board loses contact for a day, you take over review of deliveries and receive blocked tasks.

Use `etd board` to see running agents and `mm kill <machine>/task-<id>` to stop one.

<a name="checkout-slots-a-folder-for-each-agent-at-work"></a>

### Checkout slots

A slot is a reusable Git worktree such as `~/etd-slot-1`. It gives each concurrent agent a separate checkout while keeping build caches available for the next task.

| Command | Action |
| --- | --- |
| `etd slot` | List the repository's slots and their holders. |
| `etd slot take` | Reserve a checkout at the remote default branch and print its path. |
| `etd slot free ~/etd-slot-1` | Release a slot when you're finished. |

Task starts, Autopilot and child agents reserve slots as needed. A revision can resume the same branch in another slot. The slot becomes available when its holder's process exits, including after a crash.

Before reusing a slot, etd saves uncommitted work and detached commits on a local `wip/<session>-<time>` branch. It leaves the slot alone if it can't preserve the work, for example when a submodule has unpushed changes. Ignored files such as `target/` normally stay. etd clears them before reusing a slot larger than 20 GB and removes slots unused for three days.

<a name="one-repository-on-many-machines-etd-repos"></a>

## Repository sync

With the [Board](#the-board) available, etd keeps Git repositories directly under your home directory in sync with `origin` when at least two machines have the same repository.

| Command | Action |
| --- | --- |
| `etd repos` | Compare checkouts across machines with `origin`. |
| `etd repos sync et-ios` | Fetch and fast-forward eligible local checkouts. Omit the name to check all shared repositories. |
| `etd repos fix et-ios mac-mini` | Ask a Claude Code agent on the Mac to resolve a checkout that needs attention. Only the owner can request this. |

A push typically reaches other machines within about 10 seconds. Each machine also fetches every five minutes and after waking.

Automatic sync uses `git merge --ff-only` and updates initialized submodules. It requires a clean checkout on a branch that exists on `origin`, with no local commits ahead of the remote and no Claude Code agent active there in the last 10 minutes. It never rebases, stashes, pushes or overwrites untracked files.

If a checkout can't advance, `etd repos` and E.T. show why and for how long. **Fix with an agent** can commit changes, save work on a `wip/` branch, rebase, test and push.

etd skips hidden folders, slots and linked worktrees. Run `git config etd.sync false` in a checkout to exclude it, or `git config --global etd.sync false` to disable sync for your user on that machine.

## Security

A regular member has shell access as your user on every machine. Keep invitation links private. If you lose a device, run `etd revoke <name>` promptly from a trusted machine. Offline machines receive the change when they reconnect.

If you help someone with their computer, use `etd manage <name>…` to restrict both the machine and its paired app. Your devices can still reach that computer. Managed members can reach other managed machines, including those belonging to other people. They can't open sessions on your personal machines.

Read the [security guide](docs/SECURITY.md) for the trust model, revocation, credential storage and transcript handling.

## Other installs

### Nix with Home Manager

Add the flake input.

```nix
etd.url = "github:ericsharma/etd";
```

In your Home Manager configuration, import the module and enable the service.

```nix
imports = [ inputs.etd.homeManagerModules.default ];
services.etd.enable = true;
```

### From source

From the root of this repository, run the following with Cargo installed.

```sh
cargo install --locked --path crates/etd
etd install
```

### macOS browser downloads

Gatekeeper may block the standalone binaries downloaded through a browser because they lack a Developer ID signature. Use the [command-line installer](#install-on-the-first-machine) or [E.T. for Mac](https://github.com/ericsharma/et-ios/releases/latest). See [Security](docs/SECURITY.md) for instructions on verifying release artifacts.

## More

- [Architecture and file locations](docs/ARCHITECTURE.md)
- [Security and privacy](docs/SECURITY.md)
- [Protocol and environment settings](docs/PROTOCOL.md)
- [Development and testing](docs/DEVELOPMENT.md)
- [Contributing: before a change, where it goes, checks and delivery](AGENTS.md)

## License

Choose either the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE).
