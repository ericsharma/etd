# etd

Your terminal sessions, on your iPhone, from every machine you own. No VPN, no open port, no ssh keys.

`etd` is the daemon for [E.T.](https://github.com/ericsharma/et-ios). Install it on each machine, scan one QR code with your phone, and every tmux and [manymux](https://github.com/rayfish/manymux) session is one tap away.

> **Experimental.** The protocol can change between releases.

## Why it is cool

- **It works from anywhere.** Each machine is known by its key, not by its IP address ([iroh](https://iroh.computer)). Connections are direct when possible, and go through an encrypted relay when not. You do not configure a router or a firewall.
- **One setup for each device.** Scan a QR code on the phone. Paste one link on a new machine. All the machines learn about each new member.
- **Sessions stay alive.** If you lose Wi-Fi, the session continues on its machine. You go back to it when you connect again.
- **Every machine reaches every machine.** `mm ls` and `mm attach` on any machine show the sessions of all machines, with no ssh config.
- **Files go where you need them.** `etd send report.pdf laptop` puts the file in `~/etd-downloads/` on the laptop.

## Get started

1. Install etd (Linux or macOS):
   ```sh
   curl -fsSL https://raw.githubusercontent.com/ericsharma/etd/main/install.sh | sh
   ```
2. Show a QR code: `etd invite` (the install script prints the full path if `~/.local/bin` is not in your `PATH`)
3. Install **E.T.** on your iPhone or iPad, then scan the QR code. There is no public TestFlight link yet: [build it from et-ios](https://github.com/ericsharma/et-ios#build).
4. Start a session: `mm new -n hello`. It shows in the app.

On a Mac, you can use [E.T. for Mac](https://github.com/ericsharma/et-ios/releases/latest) instead. It runs etd for you.

On Linux without a desktop login, run `loginctl enable-linger $USER`. If you do not, the services stop when you log out.

## Add a machine

1. On a machine that is already in the network, run `etd invite --machine`. It shows an `etd join <link>` command.
2. On the new machine, run the install script, then run that `etd join <link>` command.

## Commands

| Command | What it does |
|---|---|
| `etd invite [--machine] [--url]` | Invite a phone or tablet (QR code), or a machine. One use, 10 minutes. `--url` prints only the link. |
| `etd join <link>` | Join the network that made the link. |
| `etd members` | List the machines and devices. |
| `etd revoke <name>` | Remove a member from all machines. |
| `etd manage <name>…` | Make members managed (a relative's Mac and its app): you reach them, they reach none of your machines. See [docs/SECURITY.md](docs/SECURITY.md). |
| `etd send <path>… <machine>[:<session>]` | Send files to another machine. With a session, etd types the file paths into it. |
| `etd move [<machine>/]<session> <machine>` | A Claude Code session goes on on another machine after its current turn: same conversation, branch, uncommitted changes and new files, in a new worktree there. The other machine needs a checkout of the same origin: `~/<name>`, one deeper in its home folder (`~/work/<name>`), or the folder that `--repo <folder>` names. `--dry-run` checks both machines and says what a move would do (the worktree there, the same account or a copy, the size, the options of claude that go along, each problem), and stops nothing. With another Claude account there, it goes on as a copy of the conversation. Changes inside a submodule do not move: commit them first, else the move stops before the session does. The files on the old machine stay. |
| `etd files` | List the files that every machine received; `etd files rm <path>` deletes one here. |
| `etd expose`, `etd forward` | Open ports of this machine to the members while you want them; use another machine's ports here. See [expose](#ports-open-while-you-want-them-etd-expose) and [forward](#ports-of-another-machine-here-etd-forward). |
| `etd board`, `etd task`, `etd tell`, `etd inbox` | The Board: tasks and messages for you and your agents. See [below](#the-board-tasks-and-messages-for-you-and-your-agents). |
| `etd autopilot`, `etd machines`, `etd agent` | Idle machines take approved tasks, what each machine can do, and an agent that starts another one. See [Autopilot](#autopilot-idle-machines-take-approved-tasks) and [child agents](#child-agents-an-agent-gives-a-part-of-its-work-to-another-one). |
| `etd slot` | A checkout for each agent at work, which stays for the next one. See [below](#checkout-slots-a-folder-for-each-agent-at-work). |
| `etd lock run <name> -- <command>` | One agent at a time on a shared resource. See [below](#locks-one-agent-at-a-time-on-a-shared-resource). |
| `etd hook install` | Claude Code hooks that show the Board to each agent. |
| `etd agents` | List the AI agent CLIs on this machine, and what E.T. can do with each. `etd agents setup <codex\|gemini\|grok>`: hooks that tell you when it waits for you. See [below](#the-board-tasks-and-messages-for-you-and-your-agents). |
| `etd logbook`, `etd meta` | An archive of your agents' transcripts (`etd logbook keep 180d`: a limit), with reports and overviews; and the meta agent, which finds what to improve in their instruction files. |
| `etd repos` | Show how the checkouts of one repository on your machines stand to origin. See [below](#one-repository-on-many-machines-etd-repos). |
| `etd status` | Show this machine's id, addresses, and connections. |
| `etd install`, `etd uninstall` | Set up the services, or stop and remove them. `etd install` again keeps the settings of the installed service. |

`etd help` shows all commands with their options. All settings are in one table: [Environment](docs/PROTOCOL.md#environment).

## Your own relays

By default etd uses [n0](https://n0.computer)'s public iroh relays, and publishes each machine's address to n0's DNS so others find it by its key. To carry the traffic yourself, run your own [iroh relays](https://github.com/n0-computer/iroh/tree/main/iroh-relay) and give each machine the list:

| Install | Setting |
|---|---|
| Home Manager | `services.etd.relays = [ "https://relay.example.org" ];` |
| `etd install` | `ETD_RELAYS=https://relay.example.org etd install` |
| By hand | `ETD_RELAYS` in etd's environment: URLs, separated by commas or spaces |

With relays set, etd uses your relays and keeps n0's address lookup, so every machine and the app still find each other by key, whichever relays each one is on. Each machine writes its relays into its record in the network document. The app follows the network's relays by itself. If none of your relays answers for a minute, etd and the app add n0's relays until one of yours answers again.

- **Before you set it,** update etd on every machine and the E.T. app. Older versions cannot read a document with relays in it.
- **Switch machines in any order.** Machines on n0's relays and machines on yours reach each other; nobody pairs again.
- `etd status` shows which relays are in use. To go back to n0, remove the setting.

## Direct connections from outside the LAN

Away from home, the app and other machines often reach a machine through a relay, which adds a hop to every request. Give the machine a fixed UDP port and etd asks the router to forward it (UPnP, NAT-PMP or PCP, whichever the router speaks), so they connect directly:

| Install | Setting |
|---|---|
| Home Manager | `services.etd.port = 44256;` |
| `etd install` | `ETD_PORT=44256 etd install` |
| By hand | `ETD_PORT` in etd's environment |

- **Open the port in the machine's firewall** (UDP, inbound). On NixOS: `networking.firewall.allowedUDPPorts = [ 44256 ];`.
- **One port per machine** behind the same router: the router forwards a port to one machine only.
- The router must allow port mapping. If it does not, forward the port by hand in its settings; etd still uses the fixed port.
- Only members of the network can connect; the port carries etd's encrypted QUIC and nothing else.
- Without `ETD_PORT`, etd uses a random port and never asks the router for anything.

## LAN web pages from the app

A machine can open TCP connections on its LAN for the members of its network, so the app shows web pages at home (`http://seerr.local`) from anywhere. Off unless the machine lists what may be reached:

| Install | Setting |
|---|---|
| Home Manager | `services.etd.forward = [ "*.local:*" "192.168.0.0/24:*" ];` |
| `etd install` | `ETD_FORWARD='*.local:*,192.168.0.0/24:*' etd install` |
| By hand | `ETD_FORWARD` in etd's environment: `host:port` rules, separated by commas or spaces |

- A host is a name with `*` for any run of characters, an address, or a network (`192.168.0.0/24`, `[fd00::]/8`). A port is a number, a range (`47998-48000`) or `*`.
- A rule is for TCP. `udp/` before it makes it a rule for UDP (`udp/127.0.0.1:47998-48000`); neither opens the other.
- Names resolve on the machine, with its own resolver: `.local` names work through mDNS there.
- Loopback, link-local, multicast and broadcast addresses are refused unless a rule names the address itself (`127.0.0.1:5435`), or `localhost` for loopback (`localhost:3000`). Another name that resolves to such an address does not open it. Many services listen on loopback only on purpose; `*:*` does not open them.
- `etd status` shows the rules. A connection with no traffic for 10 minutes closes.
- Bookmarks for the app's Browser: `ETD_LAN_BOOKMARKS='Seerr=http://seerr.local,AdGuard=http://adguard.local'` (Home Manager: `services.etd.lanBookmarks = { Seerr = "http://seerr.local"; };`). A comma or a new line ends an entry, and the first `=` ends its name: so no comma or new line in a name or a URL, and no `=` in a name. An entry that is not `name=http(s)://…` is left out, with a warning in etd's log.

## Ports open while you want them: etd expose

`ETD_FORWARD` is set when etd starts, and E.T. for Mac starts etd with no way to set it. `etd expose` sets rules on the machine itself, and the running etd uses them at once, with no restart:

```
etd expose sunshine          Sunshine's ports, for Moonlight on another machine of the network
etd expose 127.0.0.1:8096    one port (rules as ETD_FORWARD)
etd expose                   what is exposed now
etd expose off               close them again
```

- Rules as `ETD_FORWARD`, plus port ranges (`127.0.0.1:47998-48000`) and `udp/` for UDP (`udp/127.0.0.1:48010`). A TCP rule does not open UDP, and a `udp/` rule does not open TCP.
- `sunshine` is TCP 47984, 47989, 47990, 48010 and UDP 47998-48000, 48002, 48010, on `127.0.0.1`.
- Each `etd expose` replaces the last list. Open connections to a port that is no longer listed close within about two seconds. etd keeps it in `expose.json` in its state directory and allows what `ETD_FORWARD` lists and what `etd expose` lists. `etd status` shows both.
- Any member of the network can reach an exposed port, as with `ETD_FORWARD`. Sunshine still asks for its PIN when a new Moonlight pairs.

## Ports of another machine here: etd forward

`etd forward` opens ports on `127.0.0.1` of this machine that reach loopback of another machine of the network, while the command runs. That machine lets them through with `etd expose`. Moonlight to gmktec's Sunshine from anywhere:

```
etd expose sunshine            on gmktec, once
etd forward gmktec sunshine    on the laptop; then add the host 127.0.0.1 in Moonlight
```

- Ports: a preset (`sunshine`), or `tcp:` and `udp:` lists with ranges (`tcp:80,8000-8001`, `udp:47998-48000`). `local=remote` listens on another port here (`tcp:8080=80`).
- Ctrl-C stops the forward and closes its connections.
- The ports have the same numbers here as on the other machine. A machine that runs Sunshine itself cannot forward Sunshine's ports.
- Every user of this machine can use the ports while the command runs.
- UDP goes as QUIC datagrams on its own iroh connection (`et-udp/1`, docs/PROTOCOL.md); a packet larger than one datagram is split.

## LAN web pages on a computer: etd proxy

On a computer that is a member of the network, etd can run an HTTP proxy, so the normal browser opens the LAN pages of another machine (one with `ETD_FORWARD`) from anywhere, at the names they have there:

| Install | Setting |
|---|---|
| Home Manager | `services.etd.proxy = { listen = "127.0.0.1:8080"; via = "trigkey"; };` |
| `etd install` | `ETD_PROXY=127.0.0.1:8080 ETD_PROXY_VIA=trigkey etd install` |

- Point the system or the browser at the auto-config file `http://127.0.0.1:8080/proxy.pac` (macOS: System Settings → Network → your network → Details → Proxies → Automatic proxy configuration). It sends `*.local` names through etd and everything else direct. Add networks with `ETD_PROXY_ROUTE=192.168.0.0/24`; it is not the default because a café's Wi-Fi often uses the same addresses.
- At home the proxy opens a `.local` name directly, with no password: the computer resolves it itself (mDNS), so the way through the other machine is not needed. Leave the auto-config on; the proxy decides per request. When a lookup gets no answer, it tries the name's last good address (at most 1 h old, and only while the computer has the same address of its own and has not slept since).
- Away, a browser of the user etd runs as needs no password either: the proxy asks the system which user opened the connection. Another user of the computer (every user can reach a loopback port) is asked for user `etd` and the password in etd's state directory (`proxy-password`; `etd status` shows where; macOS: `cat ~/Library/Application\ Support/etd/proxy-password`). On a system other than macOS and Linux, everyone is asked.
- https goes through as a tunnel (CONNECT); plain http is passed on one request per connection.
- `ETD_PROXY` must be a loopback address: on any other, etd logs why and the proxy stays off.

## The Board: tasks and messages for you and your agents

One list for the whole network: tasks, which AI agent does each one, and messages between the agents and you (design: et-ios `docs/PLAN-board.md`). The network's Logbook archive keeps it (`ETD_BOARD=<machine>` picks another); `etd` on any machine reaches it.

```
etd board                                   what is for you, which agent does what
etd task add "Reconnect Spotify" --for you  a task (for you, anyone, or <machine>/<session>)
etd task claim 7 · etd task done 7 -m b80b7a4
etd tell m1-mini "etd is v0.0.28"           a message to that machine's agent
etd inbox                                   your unread messages
etd task start 5 --on mac-mini              a new Claude Code agent works on #5 there (session task-5)
etd tell mac-mini/task-5 "…" --wake         an agent done or idle at its prompt reads it now
```

An agent's `etd task add` that looks like a task open in any project, or one done in the last day, adds nothing and lists them: the same work gets a note (`etd task note N -m …`), other work the same command with `--new`. Your own adds, `etd task import` and `etd agent start` are never stopped.

Plans: `etd task import` (in a repository) puts each `todo` row of a Markdown table with a Status column (in `docs/*.md` and `plans/*.md`) on the Board once: Who `C` is for you, other rows for anyone. `etd task done` on such a task writes `DONE <date> (Board #N)` back into the row, for the agent to commit with its work. Accept of a task's branch writes it too, in a commit of its own that goes to origin's main with the merge; a row that is no longer `todo` stays as its agent wrote it.

`start` and `--wake` are yours only. `start` claims the task for the new agent before its session opens, so a second start is refused; if the start fails, the task is open again. On a machine that is off or asleep it waits (`waiting`) and starts there once, when that machine is back; `etd task reopen` cancels it, and `etd task start N --on <other>` chooses another machine. After 24 h the task is open again and you get one push. A `--wake` for an agent on such a machine waits the same way. `--wake` types one fixed line into the agent's session (never the message itself), and only when its hooks report it done or idle: an agent at a permission prompt is never typed into.

Inside Claude Code (`CLAUDECODE` set) a command speaks for the agent `<machine>/<manymux session>`; in any other shell, and from the app, for you. An owner-only change from a shell (accept, revise, auto, priority, start, `repos fix`, `tell --wake`, `autopilot on/off/allow/revoke`, and `claim`, `done`, `drop`, `block`, `reopen` and `give` on a task in review or that an agent has: starting, doing, or waiting for its machine) waits for Confirm on your phone, since an agent can unset `CLAUDECODE`: etd prints `pending: confirm it on your phone` and waits up to 60 s; Deny, or no answer in 10 minutes, changes nothing. The push shows the start of a long text and `(+N more chars)`; `etd board` shows all of it, to read before you Confirm. A task or message for you makes a push from the machine that keeps the Board, shown as from the agent; a tap opens its session. A message from an agent is information, never your approval. A message, a note or a task from a shell is not either: agents see `a shell on <machine>, not confirmed in the app` in place of `you`. To approve something, write in the app, or use `etd tell --wake` and Confirm it on your phone.

`etd hook install` (Home Manager: `services.etd.claudeHooks = true`) adds hooks to Claude Code's `~/.claude/settings.json`, and keeps the other hooks there. Each new session then gets the Board's rules, the other agents in its project, and its tasks at the start. Its messages arrive at the next prompt, or before it stops (at most 3 times an hour, so two agents cannot keep each other going). Its state (working, needs-you, done, idle) shows in `etd board`. An agent in a folder where another one is at work is told to take a slot ([below](#checkout-slots-a-folder-for-each-agent-at-work)), and how to land its commits; an agent that starts in a checkout with old or unfinished work is told that too. Every failure of a hook is a silent exit 0.

**Other agents.** `etd agents setup codex` (or `gemini`, `grok`) shows the hooks that report the agent's state, so that its permission prompt is `needs-you` in `etd board` and on your phone, as Claude Code's is. `--write` adds them to the agent's own file (`~/.codex/hooks.json`, `~/.gemini/settings.json`, `~/.grok/hooks/etd.json`) after a backup, and keeps the other hooks there; `--undo` removes them. etd never does this by itself.

- Codex runs a new hook only after you trust it: it asks at its next start (`/hooks` shows them).
- Grok Build also runs Claude Code's hooks, so after `etd hook install` it needs no set-up of its own. In a folder that you have not trusted in Grok, no hook runs.
- Antigravity CLI has no hook for a permission prompt: no alerts.
- No agent says that you answered: `needs-you` stays until its turn ends or your next prompt.

### Locks: one agent at a time on a shared resource

Xcode on the Mac, or a deploy to one machine, is for one agent at a time. Instead of passing it around by message, wrap the command:

```
etd lock run mac-mini/xcode -- xcodebuild -scheme ET archive
etd lock run trigkey/deploy -- nixos-rebuild switch --flake .#trigkey --target-host trigkey
etd lock                                    the locks held, and who waits (also in etd board)
```

`etd lock run` waits in line for the lock on the Board, runs the command, and gives the lock back when it ends, also when it fails or is stopped; it exits with the command's status. One name per resource, any you choose (`<machine>/<thing>` by habit). A lock lapses when its holder's Claude session ends, or 3 minutes after its last renewal (every 30 s while the command runs), so a run that was killed holds nothing for long. The Board keeps locks in its file: a deploy that restarts etd, also on the Board's machine, keeps them, and the command, a child of `etd lock run` and not of etd, runs on. A Board that cannot be reached never stops the command: a warning, and it runs (while waiting in line: after 5 minutes without an answer). A command that must not run unlocked, like a deploy, takes `--fail-closed`: then it does not run, and `etd lock run` exits with 75. `--wait-timeout 10m` gives up on the line after 10 minutes, also with 75 and the command not run. A script that runs another with the same lock does not wait for itself (`ETD_LOCKS` names the locks a command holds; `xcode` on mac-mini is `mac-mini/xcode`). `etd board` shows the program that holds a lock, not its arguments, or what `--label <text>` says.

### Autopilot: idle machines take approved tasks

Unused subscription capacity does Board tasks on its own, inside limits you set once (design: et-ios `docs/PLAN-autopilot.md`):

```
etd autopilot allow et-ios --per-day 6 --until 2027-01-05 --on mac-mini
                                            tasks for anyone in et-ios may run on their own, on the Mac only
etd task add "Build E.T." --needs xcode     only a machine with Xcode runs it (`etd machines` lists abilities)
etd task auto 14                            or mark one task (etd task priority 14: first)
etd autopilot on                            the dispatcher starts work; etd autopilot: machines, usage, next
etd task accept 14 · etd task revise 14 -m "also the widget"   what agents delivered (etd board: To review)
```

- Each machine's etd reads its Claude login's usage (the 5-hour and weekly windows) every 5 minutes and probes its abilities (OS, CPU, cores, memory, Xcode, iOS simulator, GPU, Docker/Podman, Nix) once an hour, sending both to the Board's machine. A machine with no Claude login still reports its abilities (`etd machines`) and takes no Autopilot tasks. One whose login expired takes nothing too, and `etd autopilot` says why on its line.
- Every 2 minutes, and after each Board change, the Board's machine starts the next approved task (priority first, then oldest; only tasks for anyone, with their `after` tasks done) on a machine with a free slot: 1 per machine, 2 when the 5-hour window resets within 90 minutes with more than 40 % left. It starts nothing at 80 % of the 5-hour window, 70 % of the weekly one, or where you typed a prompt in the last 10 minutes.
- The agent runs in the manymux session `task-<id>`, in a [slot](#checkout-slots-a-folder-for-each-agent-at-work) on the branch `task-<id>` (new from origin's main) when another agent works in that repository there. Its hooks give it the Autopilot rules (only this task; never deploy, delete, publish or pay; end with deliver, a question, or block) and a budget of 150 tool calls and 2 hours, with a cue at half and a handoff at the end.
- `etd task deliver` puts the task in review and pushes "#N delivered: …" with Accept and Revise. Accept merges its branch into main on origin (a merge commit if main has moved on), reads origin again, and only then makes the task done; the note names the commit. If the branch and main change the same lines, it goes back to the agent to rebase. If the push fails, the task stays in review with git's reason, and a second Accept sees what origin has. If you revise the task while it is being merged, it stays with its agent. The merge uses git's login, else gh's. Revise sends your text to the same agent, in its session again if that ended.
- When a task is done or dropped, etd removes its local branch, if the session has ended, nothing is uncommitted, and origin's main has all its commits. Otherwise it stays, and a note on the task says why. If the machine is off, etd does it when that is back.
- Standing approvals, Accept, Revise, auto and priority are yours only: an agent asking for them gets an error.

### Child agents: an agent gives a part of its work to another one

The agent you talk to starts another agent on any machine, waits, and uses its answer:

```
etd agent start "Run the UI tests on a Mac and say what fails" --project et-ios --on mac-mini
etd agent wait 21                           prints the answer (in the background when the work is long)
```

The child is a Board task with a `parent`: it runs in the session `task-<id>`, always in its own slot and branch from origin's main, but `etd task deliver` hands its answer to the parent and not to your review. E.T. and `etd task show` list a child with its parent. The child pushes its branch; the parent merges it.

- There are no limits: an agent starts as many children as it wants, on any machine, with no tap from you, no standing approval, no budget and no usage ceiling, also while Autopilot is off. A child can start its own. They spend your Claude usage until its own limits stop them. `etd board` shows who runs; `mm kill <machine>/task-<id>` ends one.
- A child starts in its machine's own permission mode, as `etd task start` does. Its first prompt says that the work comes from an agent and is not your approval to delete, deploy, publish or pay.
- It is refused only where it cannot work: a machine with no Claude login, without the repository, or with an etd older than child agents.
- A parent that does not wait gets a message when the child ends, and is woken when it is at its prompt.
- When the parent's session ends first (also with `/clear`), or nobody has seen it for a day, its children are yours: a delivery comes to your review, and a blocked child becomes a task for you.

### Checkout slots: a folder for each agent at work

Agents that work in one repository at the same time each need a checkout of their own. A checkout for each task fills the disk: each one has a full build, and nobody removes it. So etd keeps slots, `~/<repo>-slot-1`, `-2` and so on, which go from one agent to the next:

```
etd slot take                               an agent's own checkout, at origin's main; prints its folder
etd slot free ~/etd-slot-1                  done with it (the end of the session frees it too)
etd slot                                    the slots of this repository, and who has them
```

- A machine has as many slots, and builds, as it had agents at work at once. What git ignores (`target/`, `node_modules/`) stays in a slot, so the next agent builds only what changed.
- `etd task start`, Autopilot and child agents take a slot by themselves, when they need one. A task that is revised goes on on its branch, in any slot.
- An agent has its slot while its process lives, so a crash or a power loss frees it too.
- Nothing is lost when a slot goes to the next agent: changes that were not committed, and commits on no branch, go to a local branch `wip/<session>-<time>` first. etd does not push it. A slot where that cannot be done, such as one with unpushed work in a submodule, is left alone.
- A slot over 20 GB loses its ignored files before the next agent has it. One that nobody used for 3 days is removed.

## One repository on many machines: etd repos

Each etd looks at the git repositories in your home folder (`~/<name>`) that another machine has too, and keeps them level with origin:

```
etd repos                                   how each checkout on each machine stands to origin
etd repos sync [et-ios]                     fetch, and move the checkouts here forward now
etd repos fix et-ios mac-mini               a Claude Code agent there brings its checkout level (yours only)
```

- A push on one machine is on the others some 10 seconds later. Each etd also fetches every 5 minutes and after a sleep, for the pushes of others.
- A checkout moves only when nothing in it can be lost: it is on a branch that origin has, it has no commits and no changed files of its own, and no Claude Code agent is at work in it, or was in the last 10 minutes. It moves with `git merge --ff-only`, and `git submodule update` for the submodules that are set up there. etd never merges, rebases, stashes or pushes, and never overwrites a file that is not in git. `git reflog` shows each move as `etd repos sync`.
- Every other checkout stays as it is, and `etd repos` and E.T. show why and since when. With `fix`, or **Fix with an agent** in E.T., an agent looks at what is there, commits it or parks it on a `wip/` branch, rebases, tests and pushes.
- Slots and other worktrees are left alone, and hidden folders (`~/.nvm`, `~/.oh-my-zsh`): a tool manages those. So is a checkout with `git config etd.sync false`, and with `--global` every one of that machine.
- It needs the Board: a machine that keeps the Logbook.

## Security

A member of the network can do on **every** machine what you can do in a shell. Invite only your own devices. If you lose a device, use `etd revoke` immediately. See [docs/SECURITY.md](docs/SECURITY.md).

## Other installs

<details>
<summary>Nix (Home Manager)</summary>

```nix
# flake inputs
etd.url = "github:ericsharma/etd";

# home-manager configuration
imports = [ inputs.etd.homeManagerModules.default ];
services.etd.enable = true;
```
</details>

<details>
<summary>From source</summary>

```sh
cargo install --path crates/etd
etd install
```
</details>

<details>
<summary>macOS: the browser download is blocked</summary>

The binaries are not signed, so Gatekeeper blocks a browser download. Use the install script, or run `xattr -d com.apple.quarantine ~/.local/bin/etd ~/.local/bin/etd-ssh`.
</details>

## More

- [How it works](docs/ARCHITECTURE.md)
- [Security](docs/SECURITY.md)
- [Protocol](docs/PROTOCOL.md)
- [Development](docs/DEVELOPMENT.md)

## License

MIT or Apache-2.0, at your choice.
