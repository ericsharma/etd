# et/1: the protocol between E.T. and etd, and between etds

The source of truth is `crates/et-proto/src/lib.rs` (requests) and `crates/et-proto/src/network.rs` (the network document). When this document and the code disagree, the code is right: correct this document.

## Transport

- iroh QUIC, ALPN `et/1`. Both ends are identified by their iroh keys (TLS 1.3).
- One connection per app session; machines also connect to each other. Each operation opens one bidirectional stream.
- Framing: a big-endian `u32` length, then a [postcard](https://docs.rs/postcard) body. Frames over 16 MiB are refused.
- The first frame on a stream is a `Request`. etd answers with one `Response` frame. Some requests then carry more data on the same stream (see below).

## Changes to the protocol

postcard is positional: an enum is a bare index, and a struct is its fields in order.

- A new request or response goes **at the end** of its enum. An older peer still decodes everything it knows, and it never sends what it does not know.
- The same holds for a new record state (`MemberAt`, 0.0.26): it is the last variant, and it is written only with own relays, so an older peer never sees one unless the owner turns them on.
- `Managed` (0.0.38) is after it, and is written only by `etd manage`. `etd manage` asks every other machine its etd version (`ExecOn` with `$ETD_VERSION`) and stops while one is older or does not answer (`--force` skips this). Apps are not asked: update them first.
- Any other change (reorder, remove, a new field in a struct) is a new ALPN.
- There are no users yet, so there is no compatibility code.

## The network

Each etd keeps one network: `network.json` (the signed document) in its config directory, and on machines `network.key` (the network key's secret half).

```
Network { key: PublicKey, name, records: { EndpointId → Record } }
Record  { state: Member { name, kind: Machine | Device }
               | Removed
               | MemberAt { name, kind, relays: [RelayUrl] },    // since 0.0.26, see Relays
               | Managed { name, kind, relays: [RelayUrl] },     // since 0.0.38, see Access
          stamp: Stamp }
Stamp   { counter: u64, author: EndpointId }        // compared counter first, then author
Signed  { network: Network, signature }              // signed by the network key
```

- **Signature.** A document counts only when the network key signed its postcard bytes. A machine applies only signed documents; the app checks the signature too.
- **Who changes it.** A machine gets the network key when it joins; a device does not. So only machines change the document: add a member (an invite redeemed there), or remove one (`etd revoke`).
- **Merge without clocks.** A change gives the record a stamp one higher than any in the document. Merging two documents keeps, for each id, the record with the higher stamp. Two machines that change the document at the same time both keep their changes, and every machine ends with the same result. A removal is a record (`Removed`), so it travels like any other change; a removed member comes back only with a newer record (a new invite).
- **Sync.** When a machine's document changes, it sends it to every other machine (`NetworkUpdate`). The receiver checks the signature, merges, signs the result with its copy of the key, and sends it on if it changed. A failed send is retried after 10 s, then with doubling waits; every machine also sends its document every 5 minutes.
- **The first start** makes a network with this machine as the only member (and moves devices paired before networks existed, from `clients.json`, into it).
- **New key after a machine is revoked.** A revoked machine still has the network key, so the machine that revokes it makes a new one. Each key change is a pair: `old` (the document with the machine removed, signed by the old key) and `new` (the same document with the new key, signed by it). Every machine keeps all key changes, oldest first, in `rotations.json`. Before each `NetworkUpdate`, a machine sends `NetworkRotate { chain, key }`: all key changes, and the secret half of the last new key. The receiver checks each step and that the steps follow each other. It moves to the last key if its own key is in the chain and it is still a member; a chain that ends at a key it already left changes nothing; a chain without its key is refused (a fork: two machines revoked at once with different results; fix by hand). Records changed only on the receiver under the old key stay, except records about a removed or managed member, and records written by an id that holds no key in the new document (a machine about to be revoked or made managed could have added a helper, or itself again with a high counter). A managed machine refuses `NetworkRotate`. A document signed by an old key is then refused as "another network".
- **Catching up.** At its start, a machine asks every other machine for the document (`Network`). A machine that is asked by a machine answers and also sends it its document and the last key change, so a machine that was off during a key change gets it. There is no pkarr record: a pkarr record is last-writer-wins, and a revoked machine has the old key, so it could replace the record.

## Relays

Each endpoint (etd, its commands, `etd-probe`, the app's `Link`) is built by `et_proto::relays::builder`:

- **No relays set** (the default): iroh's `presets::N0`. That is n0's public relays (`*.relay.n0.iroh.link`), a pkarr publisher and resolver at `https://dns.iroh.link/pkarr`, and DNS lookups of `_iroh.<id>.dns.iroh.link`. Members are dialed by id, and the lookup finds them.
- **Own relays** (`ETD_RELAYS`: URLs separated by commas or spaces; `services.etd.relays`; 0.0.27): `presets::N0` with `RelayMode::Custom` set to those relays. n0's address lookup stays on: the endpoint publishes its address (with its home relay, one of ours) to n0's pkarr server, and a member dialed by id is found on whatever relay it is, ours or n0's. iroh dials a relay URL that is not in its own relay map, so an endpoint on our relays and one on n0's reach each other. An n0 relay URL in `ETD_RELAYS` is refused. (0.0.26 used `presets::Minimal` with no lookup, so the first machine to switch reached nobody on n0's.)
- **Failover** (`et_proto::relays::Failover`, run by etd and by the app's `Link` with own relays): every 30 s it opens a relay connection (a throwaway key) to each of our relays. After two checks in a row with none answering, it adds n0's production relays to the endpoint's relay map; iroh moves the home relay there, and the lookup publishes it. Once one of ours answers, it removes n0's relays again and the home relay comes back to ours.

Every dial also carries the relay URLs it knows:

- **The ticket** carries the machine's relays (all of them, with own relays).
- **The network document:** a machine with own relays writes its record as `MemberAt { name, kind, relays }` (its `ETD_RELAYS`, in order). Its watch loop checks this every 2 s: after a join, and after the setting changed, it writes a new record (a higher stamp) and the document goes to the other machines as any change does. Back on n0's relays it writes `Member` again. Devices have no relays.
- **Machine to machine** (`NetworkUpdate`, `Network` at start, `Notify`, `Agent`/`ExecOn` forwarding, `etd-ssh`, `etd send`): dialed at the relays of the member's record. A record with none (a machine on n0's relays) is dialed by id. iroh dials a relay URL that is not in its relay map, so machines on different relays still reach each other, as long as each one's record lists where it is.
- **The app** (et-link): `Link::start(secret_key, relays)` takes the relays the app saved (`Link::relays()`); empty: n0 mode. `pair` with a ticket whose relays are not n0's moves the link to them once the machine answered `Paired` (a link that does not pair changes nothing; an expired one is not even dialled): it swaps the relay map (n0's out, ours in) with no new bind, keeps the address lookup, and starts a failover. `RemoteHost::network` records each member's relays (`NetworkMember.relay_urls`) and moves the link to the network's relays (every machine's, once each). `Link::connect(id, relay_url)` dials `relay_url` and the member's relays from the last document; a member with neither is found by the lookup. Back to n0 takes a new `Link::start` with no relays.

**Moving a machine to other relays.** Change `ETD_RELAYS` and restart it. Its record changes, the other machines get the document, and a paired phone learns the new relays from the next document it reads from any machine it can still reach, with no new pairing; until then the lookup finds it anyway. Machines can switch in any order. A document with `MemberAt` does not decode in etd 0.0.25 or older, or in an app built before it: update etd everywhere and the app before setting relays. With no relays set, no `MemberAt` is written, so the default stays readable by older peers.

## Access

etd reads the peer's `EndpointId` from the connection and looks it up in the network.

- Not a member: the first stream must be `Join` or `Pair` with a valid invite secret. Anything else closes the connection with the reason `not paired`. The frame may have at most 4 KiB. 5 tries per minute per peer, 60 for all peers together. At most 16 peers that are not members are connected at once; one more is closed with `busy; try again`.
- Removed (`etd revoke` on any machine): every machine closes its open connections, with the reason `revoked`, within seconds of getting the document.
- Managed (`etd manage <who>…` on a machine with the key; plans/003): the member reaches only managed members (`Network::may_reach`). A machine that is not managed answers a managed member's request with `Error`, except `Ping` and `Network`, and closes its UDP connections; its open connections close with the reason `revoked`. The others reach a managed member as before. A managed machine holds no network key: when the key changes, a machine with the key sends it `NetworkMoved { chain }` (the key changes, no secret) in place of `NetworkRotate`; it checks the chain from its own key, takes the last document, and deletes its old key. With no key it merges nothing: from a `NetworkUpdate` it keeps the newer document. It sends no document pushes, and its `hosts.toml` lists only managed machines. The owner's machines send it no notes, questions or Logbook transcripts, and ask it for no archive. Revoking a managed machine does not change the key. A managed device's app lists only the members it may reach.

## UDP forwards (`et-udp/1`)

The source of truth is `crates/et-proto/src/udp.rs`; the host and client sides are in `crates/etd/src/udp.rs`. UDP goes on its own connection (ALPN `et-udp/1`), not on `et/1`. Members only: anyone else is closed with `not paired`, and there is no pairing on this ALPN. A revoke closes it, as above.

- **Control stream.** The client opens one bidirectional stream. Both sides send `Control` frames on it (framing as in et/1): `Open { flow, host, port }` (client) → `Opened { flow }` or `Refused { flow, message }` (host); `Close { flow }` (either side). Answers can come in another order than the `Open`s: the host looks names up at the same time.
- **Flow.** One source address at the client, one connected UDP socket at the host. The client picks the number (`u32`), and sends packets after `Opened`. At most 256 flows for each connection. The target must match a `udp/` rule of the host (`ETD_FORWARD` or `etd expose`).
- **Datagram.** `flow: u32`, `seq: u16`, `frag: u8` (high 4 bits: index from 0; low 4 bits: count, 1 to 15), big-endian, then the payload. `seq` goes up by one for each packet of the flow in that direction.
- **Parts.** A packet that does not fit in one datagram is split into at most 15 parts with the same `seq`; a larger one is dropped. The receiver holds one incomplete packet for each flow: a part of another packet drops it.
- **Idle.** A flow with no packet in either direction for 120 s closes.

`etd forward <machine> <ports>` sends `Forward` on the local socket. The local etd binds each `ForwardPort` on `127.0.0.1` (`local`) and keeps the listeners while the stream stays open: a TCP connection becomes a `Connect` to `127.0.0.1:<port>` on that machine, UDP goes as flows of one `et-udp/1` connection to it. A port in use here, or a name that is not a machine, answers `Error`. At the start it opens one TCP and one UDP port once and sends a `ForwardLog` line if the machine refuses.

## Invite ticket

`et://pair?t=<BASE32>`: upper-case base32 (no padding) of the postcard `Ticket`:

| Field | Meaning |
|---|---|
| `addr` | The inviting etd's `EndpointAddr`: id and relay URLs only (direct addresses make the QR code too large). With own relays: all of them. With no relay (none reached in 10 s): the direct addresses |
| `secret` | 32 random bytes; the inviting machine stores only its SHA-256 and the kind it admits (machine or device); it works one time |
| `expires` | Unix seconds; 10 minutes after the invite |
| `host_name` | For the app's confirm sheet |

## Requests

| # | Request | Who may send it | Response | Then on the stream |
|---|---|---|---|---|
| 0 | `Hello { app }` | member | `HostInfo { host_name, os, etd_version, tmux }` | — |
| 1 | `ListSessions` | member | `Sessions([SessionInfo])` (tmux) | — |
| 2 | `Control { target }` | member | `ControlStarted` | `ControlFrame`s down, raw bytes up (tmux stdin) |
| 3 | `Ping` | member | `Pong` | — |
| 4 | `Pair { secret, device_name }` | anyone | `Paired { host_name }` or `Rejected(reason)` | — |
| 5 | `Exec { script }` | member | `ExecResult { output, exit_code, truncated }` | — |
| 6 | `Upload { path, len }` | member | `Uploaded { path }` | `len` raw bytes up, before the response |
| 7 | `Agent { host }` | member | `AgentStarted` | `ControlFrame`s down, raw bytes up (`mm agent` stdin) |
| 8 | `ExecOn { host, script }` | member | `ExecResult { … }` | — |
| 9 | `Machines` | member | `Machines([String])` | — |
| 10 | `Join { secret, name, kind }` | anyone | `Joined { network, network_key }` or `Rejected(reason)` | — |
| 11 | `Network` | member | `NetworkDoc(signed)` | — |
| 12 | `NetworkUpdate { network }` | machine | `Pong` | — |
| 13 | `Invite { kind }` | member | `Invitation { url }` | — |
| 14 | `Notify { note }` | machine | `Pong` | — |
| 15 | `Foreground { until }` | member | `Pong` | — |
| 16 | `NetworkRotate { chain, key }` | machine | `Pong` | — |
| 17 | `Deliver { hash, session }` | member | `Progress { done, total }` frames, then `Delivered { paths, typed }` | etd fetches the files over this connection first (see below) |
| 18 | `Send { paths, to, session }` | local socket only (`etd send`) | `Progress` frames, then the target's `Delivered` | — |
| 19 | `Shared` | member (local socket: every machine's) | `SharedList([SharedItem])` | — |
| 20 | `Offer { path }` | member | `Offered { hash, total }` | held open by the asker; the offer ends when it closes |
| 21 | `Blobs` | member | — | the rest of the stream is an iroh-blobs request (offered hashes only) |
| 22 | `Share { path, to, session }` | member | `Progress` frames, then `Delivered` | — |
| 23 | `Unshare { path }` | member | `Pong` | — |
| 24 | `LogInfo` | member | `LogInfo { archive, paused }` | — |
| 25 | `LogAppend { session_id, meta, offset, bytes }` | machine | `LogAck { offset }` | — |
| 26 | `LogArchives` | member | `Machines([name])` | — |
| 27 | `LogSessions { since }` | member (archive) | `LogList([LogEntry])` | — |
| 28 | `LogRead { machine, session_id, from }` | member (archive) | `LogChunk { offset, bytes, live }` frames | until the asker finishes its side |
| 29 | `LogPause { machine, mm_session, paused }` | member (archive) | `Pong` | — |
| 30 | `Report { refresh }` | member (archive) | `ReportProgress` frames, then `Report { json }` | — |
| 31 | `Grouping { change_json }` | member (archive) | `Pong` | — |
| 32 | `LogSend { selection, to, session }` | member (archive) | `Progress` frames, then `Delivered` | — |
| 33 | `Agents` | member | `Agents { json }` | — |
| 34 | `LogOverview { since }` | member (archive) | `Overview { json }` | — |
| 35 | `LogSignals { since }` | member (archive) | `Signals { json }` | — |
| 36 | `AgentConfig` | member (local socket: every machine's on this side) | `AgentConfig { json }` | — |
| 37 | `Meta { refresh }` | member (archive) | `ReportProgress` frames, then `Meta { json }` | — |
| 38 | `MetaDecision { json }` | member (archive) | `Pong` | — |
| 39 | `ConfigWrite { path, base, content }` | member | `ConfigWritten { backup }` | — |
| 40 | `Connect { host, port }` | member; target allowed by `ETD_FORWARD` or `etd expose` | `Connected`, then raw bytes both ways | — |
| 41 | `LanBookmarks` | member | `LanBookmarks([LanBookmark])` | — |
| 42 | `Board { json }` | member | `Board { json }` | — |
| 43 | `Forward { to, ports }` | local socket only (`etd forward`) | `Forwarding { ports }`, then `ForwardLog(line)` frames while the stream is open | — |
| 44 | `Answer { session, ask_id, text }` | device | `Answered { typed }` | — |
| 45 | `NotifyAsk { note, ask }` | machine | `Pong` | — |
| 46 | `NetworkMoved { chain }` | machine with the key, to a managed machine | `Pong` | — |

Any request can get `Error(message)` instead.

### Joining (`Join`, `Pair`)

`Join` redeems an invite secret for a member of `kind`. The invite's kind must match: a device invite cannot make a machine. A machine name must be unique in the network (manymux and `etd-ssh` address machines by name); a device with a taken name gets " 2", " 3"… A name has at most 64 characters: a device's longer name is cut, a machine's is refused. `Joined` carries the signed document and, for a machine only, the network key. `Pair` is the app's form of `Join` with `kind: Device`; it answers `Paired`. The connection continues as a member.

### tmux (`Control`)

`etd` runs `tmux -C attach-session -t =<name>` (or `new-session -A -s <name>`) with `TERM=et-ios` and no PTY. When the app finishes its side of the stream, tmux's stdin closes, tmux detaches, and the session keeps running. The app reads tmux control mode itself; etd only moves bytes.

`ControlFrame`: `Stdout(bytes)`, `Stderr(line)`, `Exit(code)` (the last frame; `None` = killed by a signal).

### Shell (`Exec`, `ExecOn`)

`/bin/sh -c <script>` in the home directory, with the user's login environment, stderr joined to stdout. Limits: 120 s and 8 MiB of output (`truncated`). `ExecOn` runs it on a machine reached by ssh (see `Agent`).

### Files (`Upload`)

`path` is absolute or starts with `~/`, and must be inside the home directory (also after symlinks). Parent directories are made. At most 32 MiB.

### Sending files (`Deliver`, `Send`)

The bytes move with [iroh-blobs](https://github.com/n0-computer/iroh-blobs) 0.103, inside the et/1 connection, so only members can send.

1. The sender imports its files and folders into its blob store as one iroh-blobs `Collection` (names relative to each path's parent: `notes.md`, `out/logs/run.txt`).
2. On a connection **it opened** to the target, the sender runs the iroh-blobs provider (`provider::handle_connection`), which serves that collection's root hash only (other gets and observes are refused). A phone can send although it accepts no connections.
3. The sender sends `Deliver { hash }`. The target etd asks for the sizes, checks that its disk keeps 2 GB free, then fetches over the same connection only the chunks its store does not have: a `Deliver` sent again after a cut resumes.
4. The target writes each top-level item to `~/etd-downloads/` (`$ETD_DOWNLOADS`); a taken name gets ` (2)`, ` (3)`… A name with a control character is refused (a typed path would press keys). It answers `Delivered` with the top-level paths. With `session`, etd then types the paths (shell-quoted when needed, a space after each, no Enter) into that manymux session on its machine, through `mm agent`: it attaches at the session's current size (a session takes the smallest size of its clients, so nothing resizes), types, and detaches. `typed` says whether that worked.

Blobs live only while a send or delivery runs; the store's garbage collection (every 10 minutes) removes the rest. The sender imports by reference, and the store never deletes a file it references, so the user's files are never removed.

`etd send <path>… <machine>[:<session>]` sends `Send` on the local socket; the local etd does steps 1–3 to that machine and prints the paths.

### Shared files (`Shared`, `Offer`, `Blobs`, `Share`, `Unshare`)

Each etd writes a line to `deliveries.jsonl` in its state directory for each delivery (top-level path, sender's member name, time, session). `Shared` lists those still on disk, newest first, a path once. On the local socket (`etd files`) the local etd asks every machine and merges.

- **Fetch to a device** (preview): the device sends `Offer { path }` (inside `~/etd-downloads/`) and keeps that stream open; etd imports it and answers `Offered`. On a second stream the device sends `Blobs` and then an iroh-blobs get for the hash; etd serves it from the offered collections only. The device first gets the names and sizes (the first two blobs, and the last chunk of each file) and refuses a collection that etd would refuse too; then, on another `Blobs` stream, only the files it does not have. The device closes the `Offer` stream when done.
- **`etd move`** has no request of its own: a worker on the source machine runs `etd move-in <step>` on the target with `ExecOn`, and sends one folder with `Send` (`crates/etd/src/moves.rs` says the steps). The target puts that folder (`move-<id>/` with a `work.json`) in `<state>/moves/`, mode 0700, and not in `~/etd-downloads/` or on the `Shared` list: it holds the conversation. An app starts one with `Exec` of `etd move --start <session> <machine>` on the source, and reads `etd move --status <session>`: both print JSON, `{session, to, state, lines, pid}` with `state` `running`, `done` or `failed`; the last line says how it ended.
- **`Share`**: `to` is this machine: type `path` into `session` here. Otherwise this etd sends `path` to the machine `to` as `etd send` does (typed into `session` there).
- **`Unshare`**: deletes the file or folder and its log lines.

### manymux (`Agent`, `Machines`)

`Agent { host: None }` runs `mm agent` on etd's machine. The app then speaks [manymux](https://github.com/rayfish/manymux)'s own protocol through the pipe; etd does not read it. A manymux node answers one request per stream, except `Attach` and `Events`, so the app opens many short `Agent` streams.

In a network, the app connects to each machine's etd and uses `Agent { host: None }` there. `Agent { host: Some(name) }` and `ExecOn` reach the machine of the network called `name` through this etd (as `etd-ssh` does); other names are refused. etd never runs ssh. `Machines` is the output of `mm hosts`.

### Pushes (`Notify`, `Foreground`)

Each etd follows its own manymux node. For a session that nobody is attached to, a bell, a notification request (OSC 9/777) or a non-zero exit becomes a `Note { kind, machine, session, title, body }` (`machine`: the network's name for the machine). etd runs its push command (`ETD_NOTIFY_COMMAND`) if it has one, and sends `Notify` to every other machine; a machine with a push command runs it. A machine that etd's node reaches by ssh but that is not in the network is pushed for locally.

The push command runs through `/bin/sh -c` with `ETD_KIND` (`bell`, `notify`, `exit`), `ETD_MACHINE`, `ETD_SESSION`, `ETD_TITLE` and `ETD_BODY`.

When the session's agent waits with a question, the note goes as `NotifyAsk` instead: `body` is the question (at most 160 characters), and the push command also gets `ETD_ASK` (`ask.id`) and `ETD_CATEGORY` (`ask-yes`: "Yes" answers it; `ask`: only a text does).

### Questions (`Answer`)

An agent asks when its last reply ended the turn (`stop_reason: end_turn`), one of that reply's last two lines has a question, and no line of a new turn follows. `Ask { id, text, yes }`: the message's `uuid`, the question (at most 300 characters), and if "Yes" answers it ("Want me to deploy?" yes; "A or B?" no). It is read from the transcript (`logbook/ask.rs`) for three users: the `Overview` JSON of a live session (`ask`, `ask_id`, `ask_yes`; absent when it asks nothing), `NotifyAsk`, and `Answer`.

`Answer` goes to the agent's own machine, from a device only. etd reads the transcript there again: if the agent still waits at the message `ask_id`, it types `text` (one line, control characters removed, at most 4000 characters) into the session, waits 300 ms and sends Enter. If the agent has moved on, or the same question was answered less than 60 s ago, nothing is typed and `typed` is false. A permission prompt or a menu is not a question: its transcript ends with a tool.

Live Activities (et-ios docs/PLAN-board.md 6.1): the Board's machine, if it has `ETD_ACTIVITY_COMMAND`, runs it for each Live Activity push of an agent, one at a time and in order, also while the app is open: `ETD_EVENT` (`start` when the agent begins `working` or `needs-you`, `update` when its state or task changes, `end` when it is `gone` or `done`/`idle` for 30 minutes), `ETD_AGENT` (`<machine>/<session>`), `ETD_MACHINE`, `ETD_SESSION`, `ETD_PROJECT`, `ETD_STATE`, `ETD_TASK` (`#<id> <title>` or empty) and `ETD_SINCE` (Unix seconds of the state). What was sent is kept in `board.json` (`live`).

Autopilot (et-ios docs/PLAN-autopilot.md §4.1), in the same Board JSON: a task has `auto`, `priority`, `branch`, `needs` (Board #118: required abilities such as `xcode`, `gpu`, `docker`, `podman`, `nix`, `macos`, `linux`, `arm64`, `x86_64`, `ios-simulator`) and, once Autopilot started it, `budget` (`calls`, `limit_calls`, `limit_secs`, `started`); a status `starting` (`by`, `since`: claimed for an agent that Autopilot or `start` started and that has not reported yet; its first request makes it `doing`; no report in 10 min: `blocked`, and the Board's machine ends that manymux session; an Autopilot task that is `doing` is `blocked` when its session ended without a delivery, was not seen for 24 h, or did not report within 10 min of the line typed for a revision) and a status `review` (`by`, `at`, `delivery`). One agent at a time: while an agent's claim holds (`starting` or `doing`), only it or the owner claims, reopens, gives or blocks the task, and before a task's next agent starts, etd ends every earlier `<machine>/task-<id>` session not known to have ended; changes `deliver` (`note`), `accept`, `revise` (`text`), `auto` and `priority` (`on`); ops `autopilot` (answer `autopilot`: `on`, `machines` with `machine`, `slots`, `running`, `five_hour`/`weekly` `{used, resets}`, `paused_until`, `why`, `abilities` `{os, cpu, cores, memory_mb, xcode, ios_simulator, gpu, docker, podman, nix, checked}`, `abilities_text`; `approvals` with `id`, `project`, `for`, `per_day`, `until`, `used_today`, `on`; `next`, `next_why`), `autopilot_set` (`on`; the same answer), `allow` (`project`, `for`: absent or `anyone`, as Autopilot takes no other tasks, `per_day`, `until`, `on`: the machines its tasks may run on, absent: any; answer `added`), `revoke` (`id`), `capacity` (a machine's etd every 5 min, including machines with no Claude login: `five_hour`, `weekly`, `error`, `projects`, `abilities` probed once an hour; an agent only `limited_until`: at most 24 h from now, and never earlier than the pause there is; `used` is never below 0; from the local socket a `capacity` as `you` is refused, only etd itself sends it) and `budget` (an Autopilot agent's hook: `calls`). The overview adds `review` (tasks in review) and `autopilot` (`on`, `running`, `free`). A Board push gives the push command `ETD_TASK` (its task number) and, for a delivery, `ETD_CATEGORY=review`.

Child agents (Board #119, et-proto `children`), in the same Board JSON. Op `agent_start` (`prompt`, `project`: absent the caller's, `on`: absent the caller's machine; an agent only; answer `started`) adds a task with `parent` and starts its agent there: `parent` has `by` (the agent that started it), `task` (the task it was doing then, if any), `ended` (true: that session ended first, and the child is the owner's), and etd's own `waited` and `told`. The task has a `branch` and a `budget` with `limit_calls` and `limit_secs` 0 (it counts, and never ends), and is for its own agent (`<machine>/task-<id>`), so nobody else takes it. No approval, number or usage ceiling holds, and a child can start its own. Refused, with no task added: a caller that is not an agent, a machine that reported no Claude login or no such repository. Op `agent_wait` (`id`; the parent only) answers `answer` (`id`, `state`, `text`, `by`, `branch`): `state` is `working`, `delivered`, `blocked`, `dropped` or `open`. A delivery or a reason to block is the parent's from then on: the task is `done` or `dropped`, and asking again gives the text again. Until then a delivered child is in `review` but not in the overview's `review`, unless `parent.ended`. A child's own `done` counts as `deliver`, and its `drop` as `block`. The Board's machine tells a parent that did not ask in the last 60 s with a message, and wakes it (`etd hook wake`) when it is `done` or `idle`. The answer to `show` adds `children` (`id`, `title`, `state`: the status in one word) of the tasks whose `parent.task` is this one. A child starts with `etd agent work <id>`; a machine whose etd does not know `etd agent` starts none (the task is `dropped`).

One agent for several tasks (Board #220): op `start` takes `with`, more task ids (at most 9, none twice, not `id`). The same agent (`<machine>/task-<id>`) does them after `id`, in one session: each is claimed for it at once and is `starting`, so its first request makes them all `doing`; if one cannot be claimed, the answer is that error and no task changes. A task may come `after` one that is before it in `[id, ..with]`; a child agent's task is started alone. The answer `started` repeats `with`; an etd older than this leaves it out and starts only `id`. The `starting` status of `id` has `with` too (absent when empty): `etd task work <id>` gives claude `id`, then those tasks in that order (title, body, refs; `(in ~/<project>)` for another project), in one prompt. An owner's `start` takes the `budget` of an earlier Autopilot run off each task: the agent works by the owner's rules and takes no Autopilot slot. Such a start never waits for its machine: when it fails, `id` and every task of `with` are `open` again, each with the reason as a note.

Start queue (Board #122, et-proto `waiting`), in the same Board JSON. When the machine of an owner's `start` (also through `repos_fix` or `revise`) cannot be reached, the task gets the status `waiting` (`machine`, `session`, `since`, and `resume`: the Claude session to continue, if any), and the answer is `changed` with that task, not `started`. Nobody but the owner claims, reopens, gives, finishes, drops or blocks it: the change `reopen` cancels it, op `start` with another `on` moves it. At the next request that the machine's etd sends (its `capacity` report is every 5 min, and within 10 s after a sleep), the Board's machine makes the task `starting` and starts it, so it starts once however many requests arrive. If the machine does not answer then, etd tries once more, then waits for its next request; `since` stays. After 24 h the task is `open` again, with one push. A `tell` with `wake` for an agent at its prompt on such a machine waits too (`board.json`: `wakes`): one typed line when the machine is back, if the agent is still at its prompt and has an unread message. Autopilot's own starts never wait: it chooses only machines that are on. A child agent's start never waits either: it fails at once, and its parent reads why. An etd older than this does not read a list that has a `waiting` task.

Locks (Board #143, et-proto `locks`), in the same Board JSON (`locks`: name to `held` and `waiting`). Op `lock` (`name`: up to 64 of `A-Za-z0-9-_./:`, `token`: the run's, `label`: the program, without its arguments, `keep`) answers `lock` (`held`: this run holds it now; `lock`: `name`, `held` `{by, machine, since, expiry, label}`, `waiting` `[{by, machine, since, seen}]`, without tokens). A free lock goes to the first run in line, else to the asker; a run that does not get it is put in line, unless `keep` (a renewal, which never waits). Each `lock` by the holder sets `expiry` to 180 s ahead; a waiter that has not asked for 30 s is out of the line. A hold lapses at its `expiry`, or when its holder is an agent whose session ended (`gone`); a `lock` or `unlock` from a gone agent leaves it gone. Op `unlock` (`name`, `token`) gives the lock back, or leaves its line. When the Board's etd starts, each hold gets 180 s from then. The overview adds `locks`, the same views.

Tasks that look the same (Board #142, et-proto `alike`), in the same Board JSON. An agent's `add` is compared with every task, in any project, that is not closed or was done in the last 24 h. Two titles look the same when they share two words or more, and what they share weighs 3 or more and at least 60% of the shorter title's words: a word weighs 1, a `#N` 2, a commit hash or a test name (`a::b`, by its last part, also from the bodies) 3; `install`, `upgrade`, `rebuild` and `switch` count as `update`, and on a Board of 20 tasks or more a word in a quarter of all titles does not count. On a match nothing is added, and the answer is an `error` that lists up to 5 of them, the closest first (`#N <status>: <title> (<project>)`), and the two ways on: `etd task note N` (the same work) or the same `add` with `anyway: true` (`--new`). The owner's `add`, `etd task import` and the task of an `agent_start` are never compared.

Repositories (et-proto `repos`), in the same Board JSON. A machine's etd sends op `repos_here` (`home`: its home folder; `names`: each repository in it, folder name to origin, such as `github.com/x/y`: no login, no `.git`, lower case), then `repos_seen` (`checkouts` of `name`, `branch`, `tip`, `ahead`, `behind`, `changed`, `why`) for those that another machine has too. Both are answered with `repos_seen`: `shared` (the origins that another machine has too) and `busy` (folder name to the agents at work there: `working`, `needs-you`, or seen in the last 10 minutes; also in a submodule, not in a worktree): etd moves none of these. `tip` is the commit of origin's branch as that machine last saw it. When a report has a new one, the Board's machine runs `etd repos sync <name>` (`Exec`) on each other machine that has the same branch at another `tip`, once for each `tip`; also on one that has not looked at the repository yet. Op `repos` (answer `repos`: `repos` of `name`, `origin` and `checkouts` of `machine`, `name`, `branch`, `state`, `text`, `why`, `seen`, `since`, `agents`, `task`, `fix`): `state` is `split`, `unpushed`, `changed`, `off_origin`, `behind` or `level`; `text` says it in words; `since` is 0 when level; `agents` are at work in it; `task` is the open task that brings it level; `fix`: op `repos_fix` (`repo`, `machine`; answer `started`) can start an agent for it. That agent's task has the ref `repos:<machine>/<name>` and is for `<machine>/task-<id>`, so that no other machine takes it.

Owner-only changes from a shell wait for the app (Board #41, et-proto `confirm`). A shell outside Claude Code speaks for the owner, but an agent can unset `CLAUDECODE` and agents run as the owner's user, so no file tells them apart. The owner-only changes are `autopilot_set`, `allow`, `revoke`, `start`, `repos_fix`, `tell` with `wake`, and the changes `accept`, `revise`, `auto` and `priority`, and `claim`, `done`, `drop`, `block`, `reopen` and `give` on a task that is `review`, `starting`, `doing` or `waiting` (Board #236). From the app (a device over iroh) they apply as before. From a shell (the local socket, or a machine's etd) the Board's machine keeps the change as pending and answers `{"reply":"pending","id":N,"what":"<what> (from a shell on <machine>)"}`; it pushes "Confirm: <what>?" with `ETD_CATEGORY=confirm` and `ETD_CONFIRM=N` (and `ETD_TASK` when the change is about a task). The look and the change are one step under the Board's lock. What a shell does without Confirm is marked: a message (`tell` without `wake`) or a note it leaves has `shell`, the machine of that shell, beside `from` or `by`, which stay `you`; the hooks and `etd` show `a shell on <machine>, not confirmed in the app`, so no agent takes it as the owner's approval. Absent: the owner in the app, an agent, or etd itself. The app answers with op `confirm` (`id`, `yes`): `yes: true` makes the change and answers with the change's own answer (`changed`, `started`, `told`, `autopilot`, `added`, `ok`); `yes: false` answers `ok` and nothing changes. Only a device sends `confirm`: from a shell it is an error. Unanswered for 10 minutes: expired, nothing changes. The shell asks again with op `pending` (`id`): `pending` while it waits, `pending` with `"running": true` from the app's Confirm until the change is made (an agent's start or a merge takes up to 2 minutes), else the change's answer, or an error (`denied on the phone: nothing changed …`, `not confirmed in 10 minutes: nothing changed …`). `etd` prints `pending: confirm it on your phone (<what>)` and asks every second for up to 60 s. `what` is one line (Board #237): the last day (UTC) of an `allow` or `with no end date`, the task that a `tell` is about, the note of a `done` or `drop`, and the first 80 characters of a text, then `… (+N more chars)`; a character that hides something (control, direction, invisible) shows as `<U+202E>`. The overview adds `confirms` (`id`, `what`, `text`, `asked`) for the owner: the changes waiting. `text` is the whole text with its lines, when `what` shows only a part of it; else absent.

A device's request through a machine that does not keep the Board (Board #235, et-proto `signed`). et-link signs each Board request with the device's key and adds `signed` beside `by` and `op`: `ask` (the request as JSON, byte for byte what is signed), `device` (its id), `at` (Unix seconds), `nonce` (a random u64) and `signature`, over the postcard of a fixed text, the id of the machine that the device asked, `at`, `nonce` and `ask`. That machine sends `signed` on as it is. The Board's machine takes a request from a machine as the app's only when the signature is right for the machine that the connection comes from, `device` is a device of the network that may reach it, `at` is within 120 s of its own clock, and the nonce is new (it keeps those of the last 120 s in `board.json`); it then does what `signed.ask` says, as the owner. A `signed` that fails any of these is an error, and nothing changes. Without `signed` the request is a shell's: an owner-only change waits for Confirm, and `confirm` is an error. So it is through a machine whose etd drops `signed` (0.0.42 and older), or from an app that does not sign yet; the app asks the Board's machine itself whenever it is connected to it, and there needs no signature. The `"app": true` that etd sent until 0.0.42 means nothing now, and the local socket is never the app.

`Foreground { until }` (Unix seconds, at most 2 minutes ahead): the app is open; this machine runs no push command until then. The app sends it every 20 s to every machine while it is in the foreground.

### Logbook (`LogInfo`, `LogAppend`, and the apps' requests 26–32)

Each etd sends the transcripts of the AI agents (Claude Code) that run in its manymux sessions to the archive machines of the network. A machine is an archive after `etd logbook archive on` (`logbook.json`). The other machines ask each machine with `LogInfo`, at start and every minute. With no archive, nothing is read or sent.

- An agent belongs to the manymux session whose leader process is its parent (or the parent of its parent, and so on). An agent in no live session is not sent.
- `LogAppend` carries whole JSONL lines of the transcript `session_id`, from `offset` in the file on the source machine. The archive keys it by the sender's member name and answers how far into that file it is (`LogAck`). Empty `bytes` asks only for that offset (and updates `meta`). An `offset` above the archive's skips bytes: the archive writes `{"type":"etd-gap","skipped":N}` in their place. An `offset` below writes nothing.
- `meta` (`LogMeta`): `agent`, `mm_session`, `cwd`, `repo` (the `origin` URL, else the repository root), `branch`, `status` (`busy`, `idle`, or `gone`), `previous` (the transcript before it in the same manymux session). The archive keeps a known `previous` when a later `meta` has none.
- A resumed agent (`claude --resume <id>`, from its command line) writes a new transcript without the old one: the source also sends transcript `<id>` whole, as `gone`, and the new one gets `previous = <id>`. If the source does not know the session `<id>` ran in, it sends it only to an archive whose `LogInfo.paused` is empty.
- `LogInfo.paused`: the asker's manymux sessions that the archive does not record. The source skips their new lines (a gap); the lines never leave the machine. This follows the conversation: the source keeps the sessions that each transcript ran in (`logbook-names.json`). A renamed session stays paused, and a conversation of a paused session that goes on in another one (`claude --resume`) is not sent, and keeps the paused session's name in `meta`, until the archive records that session again.
- An archive keeps `logbook/<machine>/<session id>.jsonl` (mode 0600) and `index.json` in etd's data directory.
- `LogArchives`: the archives this machine found (its own name first if it is one), from its last look (at most 90 s old), else asked now.
- `LogSessions { since }`: the transcripts that changed at or after `since` (lines, state, pause). `LogEntry`: `machine`, `session_id`, `meta`, `bytes` (the size of the archive's copy), `first`, `last`, `paused`, `title` (Claude's last `ai-title`).
- `LogRead`: offsets are in the archive's copy. A `from` inside a line starts at the next line. Whole lines, about 1 MB per chunk; `offset` is the byte after the chunk. `live` is true on the chunk that reaches the end of the bytes stored when the request came (or on an empty chunk, when they ended at a chunk's end), and on all later chunks. New lines come as they arrive. The asker ends the follow by finishing its side; if stored bytes are still on their way then, the archive resets the stream.
- `LogPause`: the archive drops new lines of that session at once (one gap line per batch); its source stops sending them within a minute (`LogInfo.paused`).
- `Report { refresh: false }`: the last report as JSON (`id`, `taken`, `projects`, `unassigned`, `proposals`), or `{"id":null,…}` before the first. `refresh: true` makes a new one (the watcher, below): `ReportProgress { stage, done, total }` frames (`Digests`, then `Report`; at least one every 10 s), then `Report { json }`. A second refresh while one runs joins it. The report goes on if the asker leaves.
- The watcher: `claude -p` with no tools, in `logbook/watcher/`, outside manymux (`ETD_WATCHER_COMMAND` replaces the `claude` program). First a digest of each transcript that grew (transcripts with lines in the last 7 days; at most 4 at a time; kept in `digests.json`), then one call that groups the sessions by goal. Reports are kept as `watcher/reports/<id>.json`; `id` is the time in Unix seconds.
- Since 0.0.25 (et-ios PLAN-logbook-v2 A6): each project also has `done` (what works now, at most 5 short lines) and `now` (where things stand, 1 or 2 sentences); `next` has at most 5 steps, the owner's start with "You:". The model writes `goal`, `done`, `now` and `next` in plain words, with no paths, ids, hashes or versions. An older report has neither field. An archive also makes a report itself every night: at 03:00 local time, or at its next look (every 5 minutes) when there is no report since the last 03:00 (a machine that was off); after a failure it waits an hour. `etd logbook schedule [on|off]` (`nightly` in `logbook.json`; on by default).
- `Grouping { change_json }`: the owner's choice, kept in `watcher/projects.json` for each next report and applied to the last report at once. `{"decision":"accept"|"reject","kind","detail","why"}` for a proposal (since 0.0.26 the same decision again changes nothing, so two open apps can both accept it); `{"decision":"edit","kind":"rename","project","name"}`; `{"decision":"edit","kind":"move","key":"machine/session id","to":"project id, or empty for none"}`.
- `LogSend`: `Turns { machine, session_id, turn_ids }` (the `uuid` of each prompt) becomes a Markdown file (each prompt and Claude's text replies; no tool output) in `~/etd-downloads/` of the machine `to`, typed into `session` there (empty: not typed). `ReportSection { report_id, project_id }`: that project of the report (goal, status, progress, sessions with their roles, next steps) as Markdown, sent the same way.

### Logbook v2 and the meta agent (34–39)

et-ios `docs/PLAN-logbook-v2.md`. All answers are JSON, so new fields do not break older peers. In etd 0.0.13 each request answers `Error("not built yet: … (PLAN-logbook-v2 <package>)")` until its package is in; this section grows with each.

- `LogOverview { since }` (A1, built in 0.0.14): `{"sessions":[…]}`, one per transcript that changed at or after `since`, newest first. `key` (`machine/session id`), `agent`, `machine`, `mm`, `state` (`busy`, `idle`, `gone`), `prompts` (the owner's prompts: not slash commands, interrupts or background-task notes), `trivial` (`gone` with fewer than 2 prompts), `friction` (signal kind → count, below; `{}` when none), `first`, `last`. When known: `headline` and `headline_from` (`digest`: the "Goal:" line of the watcher's digest; else `title`: the agent's own title; else `prompt`: the first prompt), `asked` (the first line of the last prompt), `said` (the first line of the agent's last text). Lines are one line, at most 200 characters (headlines 100), cut at a word with "…". The archive reads each transcript once and keeps what it found in `logbook/overview.json`; the next ask reads only new lines.
- `LogSignals { since }` (A2, built in 0.0.15): `{"signals":[…]}`, all signals of each transcript that changed at or after `since`, oldest first. A signal: `kind`, `key`, `turn` (the `uuid` of the owner prompt that starts its turn, as the app's `Transcript.parse` counts turns; `leading` before the first), `uuid` (its own line), `time` (Unix seconds; 0 if the line had none), `excerpt` (one line, at most 300 characters). Kinds: `interrupt` (`[Request interrupted by user…`), `denied` (a tool result "The user doesn't want to proceed with this tool use"), `tool-error` (`is_error`, not denied), `repeat-error` (the same tool with the same input failed 3 times in a row; once per streak), `correction` (a prompt after the agent wrote text that starts with no, don't, stop, wrong, I said, again, not what, …), `compact` (`compact_boundary`), `asked-needlessly` (the agent's last line was a question and the next prompt is only yes, ok, go, do it, …). Subagent (`isSidechain`) lines are not read. The archive reads each transcript once and keeps its scan in `logbook/signals.json`. The overview's `friction` counts these by kind.
- `AgentConfig` (A3, built in 0.0.16; links listed since 0.0.17; any machine): `{"files":[…]}`, the machine's allow-listed agent instruction files (PLAN-logbook-v2 D9): `~/.claude/CLAUDE.md` and the files it imports with `@` (5 levels; not inside code blocks), `~/.claude/projects/*/memory/*.md`, `~/.claude/skills/**/SKILL.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`. Never settings, hooks or other files; nothing outside the home directory. A file: `id` (the same file on every machine: the home directory's Claude project folder is `<home>`), `path` (`~/…`), `kind` (`instructions`, `import`, `memory`, `skill`), `agent`, `sha256`, `size`, `mtime`, `git` (inside a git repository), `link` (a link Home Manager makes, into the Nix store or the home directory: listed, never written), `content` (absent and `too_big: true` above 64 KB). Over the local socket (`etd meta drift`): `{"machines":[{"machine","files"} or {"machine","error"}]}`, this machine and the others on its side.
- `ConfigWrite { path, base, content }` (A3, built in 0.0.16; links listed since 0.0.17; any machine): `path` is `~/…` (or absolute in the home directory) and must be on the list above, or be a new memory file of a project or a missing agent instruction file. Refused: a file inside a git repository (an agent changes it and commits it, D8), a link, `..`, more than 256 KB, content with a secret-like string (`-----BEGIN`, `sk-ant-`, `ghp_`, …), an `@` import (outside code) of anything but an instruction file. In `CLAUDE.md` every `@word` is an import; in the other files a bare one (`@eric`, `@types/node`) is one only if there is such a file. Empty `content` removes the file (after the backup; since 0.0.22: the Undo of a new file). `base` must be the file's sha256 now (empty: it must not exist). The old file goes to `config-backups/<time>/<path from home>` in etd's data folder (mode 0600) first; the new file keeps the old file's mode. `ConfigWritten { backup }`: the copy's path, empty for a new file.
- `Meta { refresh }` (A4, built in 0.0.19): `refresh: false` answers the last run as JSON, or `{"id":null,…}` before the first. `refresh: true` makes a new one: `ReportProgress` frames (`Machines`, `Signals`, `Findings`; at least one every 10 s), then `Meta { json }`. A second refresh joins the running one; the run goes on if the asker leaves. A run: etd asks every machine on its side (`same_side_machines`: never a managed one from the owner's) for `AgentConfig`, scans the signals of the transcripts with lines in the last 30 days, and gives the model (the watcher's command, no tools, in `logbook/meta/model/`) the signals with the turns around them, the digests, and every machine's instruction files. The model answers findings with proposals (`find` / `replace` in a file id). etd keeps a finding only with evidence among the signals, and a proposal only if its text has no secret-like string and applies once on each machine; it computes each machine's new file. JSON: `id`, `taken`, `findings` (`id`, `title`, `kind`, `why`, `count`, `sessions`, `evidence` [`key`, `turn`, `kind`, `excerpt`], `proposals` [`id`, `route` (`write`: the app writes each target with `ConfigWrite`; `agent`: the file is in git or a link, send the finding to an agent; `note`: text only), `file`, `targets` (what is STILL to write: since 0.0.23 rebuilt at each `refresh: false` against the files as they are then, asking the machines that have targets, 5 s each; a machine whose file has the change moves to `applied`; a rejected finding or an undone machine has none) [`machine`, `path`, `base`, `content`: the whole new file, `old`: the file before (empty: new), `after`: the new sha256; Undo = `ConfigWrite { path, base: after, content: old }`; `route` (since 0.0.24): `write` or `agent` for this machine's copy (the proposal's `route` is `agent` only when every target is)], `patch` (a diff to show, or the note), `why`, `expect`, `find`, `replace` (the change itself), `applied` (machines whose file has it), `undo` (since 0.0.24: for each applied machine whose file is known, `machine`, `path`, `base`, `content`: Undo = `ConfigWrite { path, base, content }`)]), `drift` (`id`, `kind`, `machines` {name: sha256 or null}), `followup` (A5, built in 0.0.22: one row per applied proposal from `MetaDecision`s: `finding`, `proposal`, `title`, `applied`, `machines` (empty: all), `kinds` (its evidence kinds), `span` (seconds, at most 30 days), `before` and `after` (signals of those kinds on those machines in `span` before and after), `undone`; counted again at each `Meta { refresh: false }`), `dropped` (what etd left out, and why). Kept as `logbook/meta/runs/<id>.json`.
- `MetaDecision { json }` (A4): `{"decision":"accept"|"reject"|"applied"|"undo","finding","proposal"?,"machines"?,"note"?,"run"?}`, kept in `logbook/meta/decisions.json` with the time. A rejected finding id is not proposed again; the next runs see the applied ones.
- `LogSend` with `Finding { run_id, finding_id }` (A4): the finding as Markdown (evidence, each proposal's diff, what to do: commit a git file, change a Home Manager file's source in nixos-config), sent as the other selections are.
- `etd meta schedule on|off` (A5, 0.0.22): a nightly `etd meta run --refresh` at 05:00 on the archive (systemd user timer `etd-meta.timer`, or launchd `xyz.ericsharma.etd.meta`), through a login shell so it finds `etd` and `claude`. It only makes findings. Off by default.

### Agents (`Agents`)

- `Agents`: the AI agents of this machine (et-ios `docs/PLAN-multi-agent.md`), as JSON (`et_proto::agents::AgentsInfo`), so new fields do not break older peers. `agents`: one entry per built-in profile (`claude`, `codex`, `gemini`, `grok`, `antigravity`): `id`, `version` (null: not installed), `path`, `transcript` (the Logbook reads it), `state` (`own`, `hooks`, `transcript` or `none`: where its live state comes from), `alerts` ("needs you" reaches etd), `setup_hint`. The machine finds each launch command in its login `PATH` and runs it with `--version` (at most 5 s); the answer is kept for 60 s.

## The local socket (`etd-ssh`)

Not over iroh: a Unix socket in etd's state directory (`etd.sock`, mode 0600, or `$ETD_SOCKET`), with the same frames. etd changes the mode of no other directory: one that `$ETD_SOCKET` names must belong to the user with mode 0700, or not exist yet, else etd does not listen there. `etd-ssh` is an `ssh` stand-in for manymux (`MM_SSH=etd-ssh`):

- `etd-ssh [options] <machine> -- mm agent` sends `Agent { host: Some(machine) }`; the local etd connects to that machine's etd (it keeps the connection) and opens `Agent { host: None }` there. Then the stream is the pipe.
- Any other command sends `ExecOn { host: machine, script }`; the local etd runs it there as `Exec`. Output goes to stdout; the exit code becomes etd-ssh's.
- `<machine>` is a machine member's name. etd-ssh exits with 255 when it fails itself, as ssh does.
