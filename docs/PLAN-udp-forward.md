# PLAN: TCP and UDP port forwarding over etd (Moonlight to any machine)

## 1. Goal

From a Mac or Linux machine of the network, anywhere, stream the screen of another machine of the network with Moonlight. The target is gmktec's Sunshine from outside home. Today it is LAN only (nixos-config `docs/services/sunshine.md`).

Not in this plan: remote help on the owner's father's Mac (`Dad-m6-16gb`). Sunshine on macOS is experimental (§2). The owner decided on 2026-12-21 to use RustDesk with a self-hosted relay for that Mac.

No VPN, no router change, no public port. etd carries the traffic over iroh, as it carries LAN web pages today (et-ios `docs/PLAN-lan.md`).

This changes a scope decision: et-ios `docs/PLAN-iroh.md` §2.2 and line 400 say that etd does not need to carry more than E.T.'s own traffic, and `docs/PLAN-lan.md` line 11 leaves UDP out. The owner decided on 2026-12-21 that etd must do what a VPN does. This plan is the first step: forwards of chosen ports. A full mesh VPN (TUN device, an address for each machine, as rayfish does) is a later step (§7).

## 2. Facts this plan depends on

| Fact | Source | Effect |
|---|---|---|
| Sunshine uses TCP 47984, 47989, 47990, 48010 and UDP 47998-48000, 48002, 48010 | nixos-config `docs/services/sunshine.md` line 10 | The `sunshine` preset (§4.3) |
| etd forwards TCP only: `Request::Connect`, rules in `ETD_FORWARD` | `crates/etd/src/forward.rs` | TCP ports use `Connect`; UDP needs new code |
| iroh connections carry QUIC datagrams: `send_datagram`, `read_datagram`, `max_datagram_size` | iroh 1.7 `src/endpoint/connection.rs` (the plan was made with 1.4) | UDP packets go as datagrams, not on streams (no head-of-line wait) |
| `max_datagram_size` can be smaller than a UDP packet. Moonlight can send video packets of about 1400 bytes when it thinks the host is on the LAN (`127.0.0.1` is) | QUIC path MTU; Moonlight's packet size for local hosts | etd splits a large packet into fragments (§4.2) |
| The E.T. app's etd gets its settings from a fixed plist: no way to set `ETD_FORWARD` there | et-ios `App/Mac/LaunchAgents/xyz.ericsharma.et.etd.plist` | Exposed ports also come from a file that a command writes (§4.3) |
| Sunshine on macOS is "experimental". Homebrew builds failed on recent macOS. macOS 26 ignored Screen Recording permission for command-line tools | LizardByte docs; LizardByte discussion #777; dev.to write-up (2026) | U0 checks Sunshine on the father's Mac (macOS 27) before the rest matters for him |

## 3. Decisions

- **D1: UDP goes on its own connection, ALPN `et-udp/1`.** One connection for each `etd forward` command. Its datagrams belong only to it, so the shared `et/1` connection and its users do not change. iroh shares the paths (direct or relay) between connections to the same machine.
- **D2: The client listens on `127.0.0.1`, with the host's port numbers.** Moonlight connects to `127.0.0.1`. A machine that runs Sunshine itself (gmktec) cannot be the client in v1.
- **D3: The host decides what can be reached.** Nothing is reachable until the host's owner exposes it. UDP rules are separate from TCP rules (`udp/` prefix). Loopback only by an exact rule, as today.
- **D4: iPhone and iPad are not in v1.** Moonlight on iOS needs the ports on the phone itself. That needs a Network Extension (et-ios `docs/PLAN-lan.md` line 11).

## 4. Design

### 4.1 UDP over iroh (`et-udp/1`)

- The client opens a connection with ALPN `et-udp/1` to the host machine. The host accepts members of the network only, as for `et/1` (no join, no pair on this ALPN).
- **Control stream.** The client opens one bi-stream. Frames, with the et/1 framing: `Open { flow: u32, host: String, port: u16 }` → `Opened { flow }` or `Refused { flow, message }` (it names the flow, so a slow name lookup does not hold up the others). `Close { flow }`, from either side, closes a flow.
- **Flows.** The client makes one flow for each source address that sends to one of its UDP listeners. The host makes one UDP socket for each flow, connected to the target. Replies from the target go back on that flow. The client sends them to the source address of that flow.
- **Datagrams.** Header: `flow: u32` (big-endian), `seq: u16`, `frag: u8` (high 4 bits: index, low 4 bits: count; count 1 = not split). Then the payload.
- **Idle.** A flow with no packet in either direction for 120 s closes on both sides. The connection closes when the command stops.

### 4.2 Fragments

- When `header + payload` is larger than `max_datagram_size`, the sender splits the payload into at most 15 parts with the same `seq`.
- The receiver keeps up to 8 incomplete packets for each flow (since Board #275; one before). One more drops the oldest. A complete packet goes to the UDP socket at once.
- A packet that needs more than 15 parts is dropped, with a debug log. UDP can lose packets; Moonlight has error correction.

### 4.3 Commands

- **Host: `etd expose <preset|rules>`, `etd expose off`, `etd expose`** (shows the rules). Writes `<state>/expose.json`. The daemon reads it again when it changes; no restart. The daemon allows the union of `ETD_FORWARD` and this file.
  - Rules: as `ETD_FORWARD` (`host:port`), plus port ranges (`47998-48000`), plus the `udp/` prefix for UDP.
  - Preset `sunshine`: `127.0.0.1:47984,127.0.0.1:47989,127.0.0.1:47990,127.0.0.1:48010,udp/127.0.0.1:47998-48000,udp/127.0.0.1:48002,udp/127.0.0.1:48010`.
- **Client: `etd forward <machine> <preset|ports>`.** Ports: `tcp:47984,47989 udp:47998-48000`, or a preset name (`sunshine`). A local socket request to the daemon. The daemon binds the listeners on `127.0.0.1` and keeps them while the command runs. Ctrl-C stops the forward. It prints one line for each port and the Moonlight host to add (`127.0.0.1`).
  - TCP listeners: each accepted connection is a `Connect` to `127.0.0.1:<port>` on the host (`forward::pump`, as `etd proxy`).
  - UDP listeners: flows on the `et-udp/1` connection (§4.1).

### 4.4 Security

- The host exposes nothing by default. Only exact loopback rules open loopback services (unchanged from `ETD_FORWARD`).
- Any member may use an exposed port, as with `Connect`. A revoked member loses its connections at once (unchanged).
- The client binds `127.0.0.1` only. Other users of the client machine can use the forward while it runs. Write this in the command's help.
- Sunshine asks for pairing with a PIN. That is a second lock behind etd.

## 5. Where in the code

- `et-proto`: `udp.rs`: `UDP_ALPN`, the control frames, the datagram header, split and join (pure functions, unit tests).
- `etd`: `forward.rs`: rules get a protocol and port ranges; `targets()` takes the protocol. `udp.rs`: the host handler (`ProtocolHandler` for `UDP_ALPN`; member check shared with `server::Handler`) and the client flows. `server.rs`: `Router::accept(UDP_ALPN, …)`; allowed rules = `ETD_FORWARD` ∪ `expose.json`. `config.rs`: `Paths::expose()`. `local.rs`: the `Forward` local request. `main.rs`: `etd expose`, `etd forward`.
- Tests: `crates/etd/tests/udp_forward.rs`: two endpoints on localhost (as `tests/forward.rs`), a UDP echo server on the host, packets of 100 and 3000 bytes (split) come back; refused without an `udp/` rule; refused for a TCP-only rule; flow idle close.
- Docs: `docs/PROTOCOL.md` (`et-udp/1`), `docs/SECURITY.md` (§4.4), README (`etd expose`, `etd forward`).

## 6. Phases

Who: A = an agent on etd, C = the owner.

| # | Work | Who | Time | Status |
|---|---|---|---|---|
| U0 | At the father's Mac: install Sunshine (LizardByte tap, `sunshine-beta` if the stable build fails), allow Screen Recording, set the web UI password. On the same Wi-Fi, connect Moonlight from your Air to his Mac's LAN address. Say yes/no: does it stream? | C | 30 min | DROPPED 2026-12-21: the father's Mac gets RustDesk with a self-hosted relay |
| U1 | etd: `et-udp/1` (§4.1, §4.2): control stream, flows, datagram header, fragments; `udp/` rules and port ranges in `forward.rs`; tests | A | 1 day | DONE 2026-12-21 (Board #72) |
| U2 | etd: `etd expose` and `expose.json`, read live; preset `sunshine`; docs | A | ½ day | DONE 2026-12-21 (Board #73) |
| U3 | etd: `etd forward <machine> <preset or ports>`: local request, TCP and UDP listeners on `127.0.0.1`; docs | A | ½ day | DONE 2026-12-21 (Board #77) |
| U4 | Release etd; deploy trigkey and gmktec (nixos-config pin); bump et-ios `Vendor/etd` (Board #69) | A | 1 h | DONE 2026-12-22 (Board #74); the `Vendor/etd` bump is open in #69 |
| U5 | Away from home: on gmktec `etd expose sunshine`; on the Air `etd forward gmktec sunshine`; Moonlight → `127.0.0.1`, pair, stream. Say yes/no and how it feels | C | 15 min | todo |
| U6 | The same for the father's Mac, after U0 and an E.T. for Mac build with U1-U3: on his Mac `etd expose sunshine`; on the Air `etd forward Dad-m6-16gb sunshine` | C | 15 min | DROPPED 2026-12-21: RustDesk instead (see U0) |

## 7. Later

- iPhone and iPad: a Network Extension in E.T. carries the forwards (D4).
- A full mesh VPN: an address for each machine (TUN on machines, Network Extension on Apple devices), as rayfish. The `et-udp/1` datagram path is a part of it.
- Forwards that start with the daemon (a list in a file), not only while a command runs.
