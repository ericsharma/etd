# Plan 003: Managed machines (Dad's Mac reaches nothing of yours)

Status: CODE DONE on main (Board #107); the rollout (§5) is the owner's. Owner asked 2026-12-22: "write a plan for
item one and then do it" (item one of a study of rayfish, the mesh VPN by
manymux's author).

## 1. Goal

A member can be **managed**. A managed machine runs etd like any machine:
your machines and devices reach it (shell, manymux, files), and it shows in
`mm ls`. But it holds no network key, and it cannot open anything on your
machines. A managed device (the E.T. for Mac app on that machine) reaches only
managed machines. Your own machines and devices work exactly as now: no UI or
UX change.

First use: `Dad-m6-16gb` and `Dad-m6-16gb app`. Today they are a machine and
a device: the Mac holds the network key (it may add and revoke members), and
both can run commands on trigkey, gmktec and the Pangolin nodes.

## 2. Facts this plan depends on

- rayfish: only coordinators hold the network key; a controller manages a
  machine, and its grants apply on that machine only (`tests/e2e/manage`,
  `src/daemon/mesh/admin.rs`). Each machine enforces its own rules.
- The network document is postcard (positional). A new `State` variant at the
  end decodes on new readers; an old reader fails on a document that holds
  one. `MemberAt` (0.0.26) was added the same way (`network.rs` test
  `relays_in_records`).
- `Kind::Machine` means two things today: "runs etd, dialed by name" and
  "holds the network key". A managed machine is the first only.
- Every request goes through `serve_stream` (`crates/etd/src/server.rs`), which
  already reads the peer's record again for each stream (revokes). UDP has its
  own handler (`crates/etd/src/udp.rs`).
- A revoke of a machine changes the network key (`network::revoke`), and
  `NetworkRotate` sends the chain and the new secret to each machine.
- The apps decode the document with et-proto from `Vendor/etd` (et-ios
  submodule, `scripts/build-link.sh`).

## 3. Decisions

- D1. Encoding: `State::Managed { name, kind, relays }`, the last variant.
  `Member` gets `managed: bool`. No other wire change to the document.
- D2. Rule (one function, `Network::may_reach(from, to)`): a managed member
  reaches only managed members; any other member reaches all. Machines of a
  network reach each other only as members, so this covers relayed requests
  too (`ExecOn`, `Agent { host }` arrive as the relaying machine).
- D3. A managed peer that asks a machine it may not reach gets
  `Response::Error` for every request except `Ping` and `Network` (it pulls
  the document at start). UDP: the connection is closed.
- D4. Key: a managed machine never gets the key. `etd manage` changes the key
  (the machine knew the old one). A key change goes to a managed machine as
  the new request `NetworkMoved { chain }` (no secret), last in `Request`.
- D5. Same scope only, for what a machine sends on its own: notes and
  questions (pushes), Logbook transcripts and archive lookups, manymux's
  `hosts.toml`, document pushes. A managed machine sends none of these to
  your machines, and yours send none of the owner's to it. Its `hosts.toml`
  lists only managed machines it may reach.
- D6. Only `etd manage <who>…` (CLI, on a machine with the key) makes a
  member managed. No managed invite yet: a new managed Mac joins as a machine,
  then you run `etd manage`. To undo: `etd revoke`, then invite again.
- D7. Safety: `etd manage` asks every machine its etd version (`Hello`) and
  refuses while one is older than this release or does not answer
  (`--force` skips this). It prints that every app must be updated first.
- D8. Known limit: two managed machines of different people could reach each
  other. There is only one now. Later fix: a group field.

## 4. Steps

1. et-proto `network.rs`: `State::Managed`, `Member.managed`,
   `holds_key()`, `may_reach()`, `Network::manage()`. Tests: variant index,
   old documents decode, the rule table, merge keeps it.
2. et-proto `lib.rs`: `Request::NetworkMoved { chain }` at the end; the
   variant-number test and PROTOCOL.md.
3. etd `network.rs`: `manage()` (mark + key change), `apply_moved()` (verify
   the chain, adopt the new document, delete any old key on disk),
   `push_one` sends `NetworkMoved` to a managed machine, `key_for` refuses
   managed, `push` does nothing on a managed machine, a revoke changes the key
   only when a removed member held it.
4. etd `server.rs`: the refusal (D3) after the revoke check, with the
   peer's full record compared (a member made managed loses open streams);
   `NetworkMoved` handler; `NetworkUpdate`/`NetworkRotate`/`Notify`/
   `NotifyAsk`/`LogAppend` need a key holder or a non-managed machine as
   today (the D3 refusal already covers a managed sender); `hosts.toml` by
   D5. `udp.rs`: D3.
5. etd `events.rs`, `logbook/mod.rs`: same scope (D5).
6. etd `main.rs`: `etd manage <who>… [--force]` with D7 (each machine
   answers `$ETD_VERSION` through `ExecOn`); `etd members` shows
   `machine, managed`; `--json` gets `"managed": true`. et-link: a managed
   device lists only the members it may reach; for any other device the
   list is as before.
7. Tests: `crates/etd/tests/network.rs`: three etds; manage the third; the
   key changes on the others; the managed one has no key file and the new
   document; its `Hello` to the first is refused, the first's `Hello` to it
   answers; a later document change reaches it.
8. Docs: SECURITY.md, PROTOCOL.md (Access, the document, request 46),
   README.md (`etd manage`).

Tests: et-proto `a_managed_member_reaches_only_managed_members`,
`managed_is_the_last_variant`, `logbook_v2_request_numbers` (46); etd
`tests/network.rs` `a_managed_machine_holds_no_key_and_reaches_only_managed_members`.

## 5. Rollout (the owner's steps, after the code is on main)

1. A release of etd, then nixos-config `nix flake update etd` and a deploy of
   every NixOS host; m1-mini.
2. The apps: et-ios `Vendor/etd` to that release, a build of iOS, iPadOS and
   E.T. for Mac, installed on every device of yours and on Dad's Mac.
3. Then, on trigkey: `etd manage Dad-m6-16gb "Dad-m6-16gb app"`.

STOP: do not run step 3 on the real network before 1 and 2. An old etd or
app cannot read a document with a managed member.

## 6. Out of scope

Managed invites (`etd invite --managed`), groups (D8), per-member grants by
request type, the app showing "managed".
