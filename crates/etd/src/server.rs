//! The iroh side: pair devices, accept paired devices, serve et/1 streams.
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context;
use et_proto::network::{Kind, Signed};
use et_proto::udp::UDP_ALPN;
use et_proto::{read_frame, read_frame_max, write_frame, ControlFrame, HostInfo, Request, Response, Target, TmuxStatus, ALPN};
use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey};
use n0_future::task::AbortOnDropHandle;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Semaphore};
use tracing::{debug, info, warn};

use crate::config::{self, Paths, Status};
use crate::tmux::{self, Env};
use crate::{events, files, local, logbook, mm, network, ops, pair, wake};

pub(crate) const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(15);
const READ_CHUNK: usize = 64 * 1024;
/// How often revokes are applied and `status.json` is written.
const WATCH_EVERY: Duration = Duration::from_secs(2);
/// Time for an unpaired device to send its `Pair` request.
const PAIR_TIMEOUT: Duration = Duration::from_secs(10);
/// Time for a peer to take the answer to it.
const PAIR_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest `Pair` or `Join` frame: a secret and a name.
const PAIR_FRAME: usize = 4 * 1024;
/// Peers that are not members, connected at once; more are closed.
const PAIR_AT_ONCE: usize = 16;
/// `Pair`/`Join` tries within `PAIR_WINDOW`: of one peer, and of all (a peer
/// makes itself a new id for nothing).
const PAIR_TRIES: usize = 5;
const PAIR_TRIES_ALL: usize = 60;
const PAIR_WINDOW: Duration = Duration::from_secs(60);
/// Connections of one member; the oldest one closes for a new one. An app or
/// an etd has one or two, and some more from before its network changed.
const CONNECTIONS_OF_ONE: usize = 64;
/// Requests of one connection that are answered at the same time (its open
/// streams; each forwarded TCP connection is one).
const STREAMS_OF_ONE: u32 = 100;
/// `Offer`s at one time: each holds its files in the store, and one task,
/// for up to `OFFER_TIMEOUT`.
const OFFERS: usize = 32;
const OFFER_TIMEOUT: Duration = Duration::from_secs(3600);
/// The longest line of a program's stderr in one frame.
const STDERR_LINE: usize = 16 * 1024;
/// A program whose peer is gone gets this long to end by itself.
const PIPE_END: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct State {
    paths: Paths,
    env: Env,
    /// Set by `serve`: for invites (our address) and for sending the network.
    endpoint: OnceLock<Endpoint>,
    /// Open connections of members, for revokes and `etd status`.
    live: Mutex<HashMap<EndpointId, (String, Vec<Open>)>>,
    /// Recent `Pair`/`Join` tries.
    tries: Mutex<Tries>,
    /// One permit for each connected peer that is not a member (yet).
    strangers: Semaphore,
    /// One permit for each `Offer`.
    offers: Semaphore,
    /// The push command (`$ETD_NOTIFY_COMMAND`), if this machine sends pushes.
    notify: OnceLock<String>,
    /// Until when (Unix seconds) each device said the app is open.
    foreground: Mutex<HashMap<EndpointId, u64>>,
    /// Connections to the other machines, for requests sent on to them
    /// (`etd-ssh`, and `Agent`/`ExecOn` for another machine).
    connections: Arc<local::Connections>,
    /// What each other machine has of the network document.
    peers: Arc<network::Peers>,
    /// This machine's Logbook archive, if it is one.
    logbook: logbook::Local,
    /// This machine's own relays (`$ETD_RELAYS`). Unset or empty: n0's.
    relays: OnceLock<Vec<RelayUrl>>,
    /// What a member may reach through this machine: `$ETD_FORWARD` and
    /// `etd expose`. Empty: LAN forwarding is off.
    forward: OnceLock<crate::expose::Allowed>,
    /// When a UDP flow with no packets closes. Unset: `udp::IDLE`.
    udp_idle: OnceLock<Duration>,
    /// LAN web pages for the app (`$ETD_LAN_BOOKMARKS`).
    lan_bookmarks: OnceLock<Vec<et_proto::LanBookmark>>,
    /// The paths that worked to each member, saved across restarts.
    hints: OnceLock<Arc<crate::hints::Hints>>,
    /// `etd proxy`, when it is on.
    proxy: OnceLock<Arc<crate::proxy::Proxy>>,
    /// Agents' questions answered from the app.
    answered: crate::answer::Answered,
    /// The event feed of this machine's manymux node is open (events.rs).
    follows: AtomicBool,
}

/// A member's open connection.
#[derive(Debug)]
struct Open {
    conn: Connection,
    /// The member could make requests here when it opened (`Peer::reaches`).
    reached: bool,
}

/// While it lives, `State::follows` is true.
pub(crate) struct Following<'a>(&'a AtomicBool);

impl Drop for Following<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// The `Pair`/`Join` tries of the last `PAIR_WINDOW`, oldest first: at most
/// `PAIR_TRIES_ALL`, from however many ids.
#[derive(Debug, Default)]
struct Tries(VecDeque<(Instant, EndpointId)>);

impl Tries {
    /// Whether `id` may try now; if so, the try counts.
    fn may(&mut self, id: EndpointId, now: Instant) -> bool {
        while self.0.front().is_some_and(|(at, _)| now.duration_since(*at) >= PAIR_WINDOW) {
            self.0.pop_front();
        }
        if self.0.len() >= PAIR_TRIES_ALL || self.0.iter().filter(|(_, by)| *by == id).count() >= PAIR_TRIES {
            return false;
        }
        self.0.push_back((now, id));
        true
    }
}

/// The longest a single `Foreground` holds pushes back.
const FOREGROUND_MAX: u64 = 120;

impl State {
    pub fn new(paths: Paths, env: Env) -> Arc<Self> {
        let connections = Arc::new(local::Connections::default());
        connections.set_paths(paths.clone());
        Arc::new(Self {
            paths,
            env,
            endpoint: OnceLock::new(),
            live: Mutex::default(),
            tries: Mutex::default(),
            strangers: Semaphore::new(PAIR_AT_ONCE),
            offers: Semaphore::new(OFFERS),
            notify: OnceLock::new(),
            foreground: Mutex::default(),
            connections,
            peers: Arc::default(),
            logbook: logbook::Local::default(),
            relays: OnceLock::new(),
            forward: OnceLock::new(),
            udp_idle: OnceLock::new(),
            lan_bookmarks: OnceLock::new(),
            hints: OnceLock::new(),
            proxy: OnceLock::new(),
            answered: Default::default(),
            follows: AtomicBool::new(false),
        })
    }

    /// This machine uses its own relays (the endpoint is built with
    /// `et_proto::relays::builder(&relays)`). Its record in the network
    /// lists them, so the others reach it without an address lookup.
    pub fn set_relays(&self, relays: Vec<RelayUrl>) {
        let _ = self.relays.set(relays);
    }

    /// LAN forwarding rules from `$ETD_FORWARD` (`crate::forward`); set
    /// once, at the start. `etd expose` adds rules while etd runs.
    pub fn set_forward(&self, rules: Vec<crate::forward::Rule>) {
        let _ = self.forward.set(crate::expose::Allowed::new(rules, self.paths.expose()));
    }

    /// `$ETD_FORWARD` ∪ `etd expose`, as they are now. Empty: LAN forwarding is off.
    pub fn forward(&self) -> Arc<Vec<crate::forward::Rule>> {
        self.forward.get().map(|a| a.all()).unwrap_or_default()
    }

    /// The same, at most `expose::RECENT` old: for the checks that each open
    /// connection repeats.
    pub(crate) fn forward_recent(&self) -> Arc<Vec<crate::forward::Rule>> {
        self.forward.get().map(|a| a.recent()).unwrap_or_default()
    }

    /// For tests: a shorter idle time for UDP flows.
    pub fn set_udp_idle(&self, idle: Duration) {
        let _ = self.udp_idle.set(idle);
    }

    pub(crate) fn udp_idle(&self) -> Duration {
        self.udp_idle.get().copied().unwrap_or(crate::udp::IDLE)
    }

    /// Saves each member connection's working paths (in and out); set once.
    pub fn set_hints(&self, hints: Arc<crate::hints::Hints>) {
        self.connections.set_hints(hints.clone());
        let _ = self.hints.set(hints);
    }

    /// LAN web pages for the app; set once, at the start.
    pub fn set_lan_bookmarks(&self, marks: Vec<et_proto::LanBookmark>) {
        let _ = self.lan_bookmarks.set(marks);
    }

    pub fn lan_bookmarks(&self) -> &[et_proto::LanBookmark] {
        self.lan_bookmarks.get().map(Vec::as_slice).unwrap_or_default()
    }

    /// Empty: n0's relays.
    pub fn relays(&self) -> &[RelayUrl] {
        self.relays.get().map(Vec::as_slice).unwrap_or_default()
    }

    /// This machine's address for invites and `status.json`: the
    /// endpoint's, plus every relay of its own (a relay that is down when
    /// the invite is made may be up when it is used).
    pub fn public_addr(&self, endpoint: &Endpoint) -> EndpointAddr {
        let mut addr = endpoint.addr();
        for url in self.relays() {
            if !addr.relay_urls().any(|u| u == url) {
                addr = addr.with_relay_url(url.clone());
            }
        }
        addr
    }

    /// For as long as the event feed is open.
    pub(crate) fn following(&self) -> Following<'_> {
        self.follows.store(true, Ordering::Relaxed);
        Following(&self.follows)
    }

    /// Whether etd hears this machine's manymux sessions now.
    pub fn follows(&self) -> bool {
        self.follows.load(Ordering::Relaxed)
    }

    /// This machine sends pushes with `command`.
    pub fn set_notify_command(&self, command: String) {
        let _ = self.notify.set(command);
    }

    pub(crate) fn answered(&self) -> &crate::answer::Answered {
        &self.answered
    }

    pub(crate) fn notify_command(&self) -> Option<&str> {
        self.notify.get().map(String::as_str)
    }

    /// A device said the app is open, and that time has not passed.
    pub(crate) fn app_open(&self) -> bool {
        let now = config::now_secs();
        self.foreground.lock().unwrap().values().any(|until| *until > now)
    }

    pub(crate) fn paths(&self) -> &Paths {
        &self.paths
    }

    pub(crate) fn env(&self) -> &Env {
        &self.env
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        self.endpoint.get().expect("set by serve")
    }

    pub fn connections(&self) -> &Arc<local::Connections> {
        &self.connections
    }

    pub(crate) fn logbook(&self) -> &logbook::Local {
        &self.logbook
    }

    /// The member's record as this machine serves it: name, kind, managed,
    /// and whether it may make requests here (`Network::may_reach`). Read on
    /// each connection, so joins, revokes and `etd manage` apply at once.
    pub(crate) fn peer(&self, id: &EndpointId) -> Option<Peer> {
        let network = network::load(&self.paths).unwrap_or_else(|e| {
            warn!("{e:#}");
            None
        });
        let network = &network.as_ref()?.network;
        let m = network.member(id)?;
        let reaches = network.may_reach(id, &self.endpoint().id());
        Some(Peer { name: m.name.to_string(), kind: m.kind, managed: m.managed, reaches })
    }

    /// `reached`: the member may make requests here (`Peer::reaches`).
    pub(crate) fn add_live(&self, id: EndpointId, name: &str, conn: &Connection, reached: bool) {
        let mut live = self.live.lock().unwrap();
        let entry = live.entry(id).or_insert_with(|| (name.to_string(), Vec::new()));
        entry.1.push(Open { conn: conn.clone(), reached });
        while entry.1.len() > CONNECTIONS_OF_ONE {
            entry.1.remove(0).conn.close(4u32.into(), b"too many connections");
        }
    }

    pub(crate) fn remove_live(&self, id: EndpointId, conn: &Connection) {
        let mut live = self.live.lock().unwrap();
        if let Some((_, conns)) = live.get_mut(&id) {
            conns.retain(|open| open.conn.stable_id() != conn.stable_id());
            if conns.is_empty() {
                live.remove(&id);
            }
        }
    }

    /// Closes the connections of members that are no longer in the network,
    /// and those that were open when a member lost its right to make requests
    /// here (made managed). One that a managed member opens after that stays:
    /// `serve_stream` answers it `Ping` and `Network`, and nothing else.
    /// Returns the document it went by.
    fn apply_revokes(&self) -> anyhow::Result<Option<Signed>> {
        let me = self.endpoint().id();
        // The list first, then the document: so it is not older than any
        // connection in the list, and knows a member that joined just now.
        let mut live = self.live.lock().unwrap();
        let signed = network::load(&self.paths)?;
        let Some(network) = signed.as_ref().map(|s| &s.network) else { return Ok(None) };
        live.retain(|id, (name, conns)| {
            let (member, reaches) = (network.member(id).is_some(), network.may_reach(id, &me));
            conns.retain(|open| {
                let keep = member && (reaches || !open.reached);
                if !keep {
                    info!("{name} ({}) revoked or managed: closing a connection", id.fmt_short());
                    open.conn.close(2u32.into(), b"revoked");
                }
                keep
            });
            !conns.is_empty()
        });
        Ok(signed)
    }

    fn connected_names(&self) -> Vec<String> {
        self.live.lock().unwrap().values().map(|(name, _)| name.clone()).collect()
    }
}

/// Binds the endpoint and serves until SIGINT or SIGTERM.
/// `show_pairing`: print a pairing QR code once online (a first run by hand).
pub async fn run(paths: Paths, key: SecretKey, show_pairing: bool) -> anyhow::Result<()> {
    // One etd per key: a second one (Nix and the app, say) would fight over it.
    let _lock = config::DaemonLock::take(&paths)?;
    let env = tmux::login_env().await;
    let tmux_text = match tmux::find(&env).await {
        TmuxStatus::Found(t) => format!("{} ({}), TMUX_TMPDIR={}", t.path, t.version, t.tmpdir.as_deref().unwrap_or("default")),
        TmuxStatus::NotFound(why) => format!("not found yet: {why}"),
    };
    info!("tmux: {tmux_text}");
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(KEEP_ALIVE)
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into()?))
        .max_concurrent_bidi_streams(STREAMS_OF_ONE.into())
        .build();
    let relays = config::relays_from_env()?;
    // Where each member was last reached: the first dial after a restart
    // tries these, also while n0's lookup or our relays are down.
    let hints = crate::hints::Hints::load(paths.hints());
    info!("hints: last paths to {} member(s)", hints.count());
    let mut builder = et_proto::relays::builder(&relays)
        .address_lookup(hints.lookup())
        .secret_key(key)
        .alpns(vec![ALPN.to_vec(), UDP_ALPN.to_vec()])
        .transport_config(transport);
    // A fixed port, forwarded by the router: direct paths from outside the LAN.
    let port = config::port_from_env()?;
    if let Some(port) = port {
        builder = builder.bind_addr(std::net::SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, port)).context("ETD_PORT")?;
    }
    let endpoint = builder.bind().await.with_context(|| match port {
        Some(port) => format!("bind UDP port {port} (ETD_PORT)"),
        None => "bind".to_string(),
    })?;
    if let Some(port) = port.and_then(std::num::NonZeroU16::new) {
        info!("port: UDP {port} (ETD_PORT), router port mapping on");
        tokio::spawn(crate::portmap::run(port));
    }
    info!("endpoint id: {}", endpoint.id());
    if relays.is_empty() {
        info!("relays: n0's (set ETD_RELAYS to use your own)");
    } else {
        let list: Vec<String> = relays.iter().map(|u| u.to_string()).collect();
        info!("relays: {} (n0's address lookup; n0's relays only while none of these answers)", list.join(", "));
    }
    // Lives as long as the daemon: n0's relays while ours are all down.
    let _failover = (!relays.is_empty()).then(|| et_proto::relays::Failover::spawn(endpoint.clone(), relays.clone()));
    // The first start makes the network (and moves paired devices into it).
    let signed = network::ensure(&paths, endpoint.id(), &network::machine_name())?;
    info!("network {}: {} member(s)", signed.network.name, signed.network.members().count());
    let state_paths = paths.clone();
    let has_mm = mm::available(&env);
    let state = State::new(paths, env);
    state.set_relays(relays);
    state.set_hints(hints);
    let forward = crate::forward::from_env();
    if forward.is_empty() {
        info!("lan forwarding: off (set ETD_FORWARD, or `etd expose`, to turn it on)");
    } else {
        info!("lan forwarding: {}", forward.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(", "));
    }
    state.set_forward(forward);
    state.set_lan_bookmarks(crate::forward::parse_bookmarks(&std::env::var("ETD_LAN_BOOKMARKS").unwrap_or_default()));
    if let Some(command) = std::env::var("ETD_NOTIFY_COMMAND").ok().filter(|c| !c.trim().is_empty()) {
        state.set_notify_command(command);
    }
    let router = serve(endpoint.clone(), state.clone());
    // The Board's pushes, where it is kept (board.rs): this machine's push command.
    {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::board::set_pushes(&state.paths, tx);
        crate::board::set_env(&state.paths, state.env().clone());
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(push) = rx.recv().await {
                events::deliver_with(&state, &push.note, &push.extra()).await;
            }
        });
    }
    // Autopilot (et-ios PLAN-autopilot): this machine's Claude usage to the
    // Board; the dispatcher, which acts only on the Board's machine.
    tokio::spawn(crate::capacity::run(state.clone()));
    tokio::spawn(crate::board::autopilot(state.endpoint().clone(), state.paths.clone(), state.connections().clone()));
    // The checkouts of one repository on several machines stay level
    // (repos.rs); a push on one asks the others, on the Board's machine only.
    tokio::spawn(crate::repos::daemon(state.clone()));
    tokio::spawn(crate::board::syncs(state.endpoint().clone(), state.paths.clone(), state.connections().clone()));
    // Live Activities for working agents (PLAN-board 6.1), set on the
    // Board's machine only: one command at a time, in order.
    if let Some(command) = std::env::var("ETD_ACTIVITY_COMMAND").ok().filter(|c| !c.trim().is_empty()) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        crate::board::set_activities(&state.paths, tx);
        let env = state.env().clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                events::activity(&env, &command, &event).await;
            }
        });
        let paths = state.paths.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tick.tick().await;
                crate::board::live_tick(&paths).await;
            }
        });
        info!("live activities: on (ETD_ACTIVITY_COMMAND)");
    }
    // LAN web pages of another member for this machine's browser (proxy.rs).
    if let Some(proxy) = crate::proxy::Proxy::from_env(&state.paths) {
        let proxy = Arc::new(proxy);
        let _ = state.proxy.set(proxy.clone());
        tokio::spawn(crate::proxy::run(proxy, state.clone()));
    }
    // Pushes for manymux sessions (events.rs): follow this machine's node.
    if has_mm {
        tokio::spawn(events::follow(state.clone()));
        // The Logbook: agents' transcripts to the archives (logbook/).
        tokio::spawn(logbook::run(state.clone()));
    } else {
        info!("no manymux (mm) here: no pushes for manymux sessions from this machine");
    }
    let status_path = state.paths.status();
    let connections = state.connections.clone();
    let state_for_pairing = state.clone();
    let watcher = tokio::spawn(watch(endpoint.clone(), state, tmux_text));
    // etd-ssh (manymux's MM_SSH) reaches the other machines through this.
    let local = local::spawn(endpoint.clone(), state_paths.clone(), connections);
    if tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online()).await.is_err() {
        warn!("no relay after {ONLINE_TIMEOUT:?}; direct connections only until it comes up");
    }
    info!("online; run `etd invite` to add a device, `etd invite --machine` to add a machine");
    if show_pairing {
        if let Err(e) = pair::print(&state_paths, &state_for_pairing.public_addr(&endpoint), &tmux::host_name(), Kind::Device, false) {
            warn!("pairing code: {e:#}");
        }
    }

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    info!("stopping");
    watcher.abort();
    local.abort();
    local::remove(&state_paths);
    let _ = std::fs::remove_file(status_path);
    router.shutdown().await?;
    Ok(())
}

/// Accepts et/1 and et-udp/1 on `endpoint`. Revokes, status and network sync run in [`watch`].
pub fn serve(endpoint: Endpoint, state: Arc<State>) -> Router {
    let _ = state.endpoint.set(endpoint.clone());
    Router::builder(endpoint).accept(ALPN, Handler(state.clone())).accept(UDP_ALPN, crate::udp::Handler(state)).spawn()
}

/// Every `WATCH_EVERY`: applies revokes, sends the network document to the
/// machines that lack it, writes `status.json`.
pub async fn watch(endpoint: Endpoint, state: Arc<State>, tmux: String) {
    let mut listed: Option<Signed> = None;
    // manymux's machine list follows the network only when asked: until a
    // user's machines are in the network, that list may hold ssh names.
    let manage_mm_hosts = std::env::var("ETD_MANYMUX_HOSTS").is_ok_and(|v| v == "1");
    // A machine that was offline catches up at once: ask the others. After
    // a sleep too: that also makes it reachable again, because the relay
    // dropped it and iroh would notice only at its next ping (up to 15 s).
    let catch_up = || {
        let (endpoint, state) = (endpoint.clone(), state.clone());
        tokio::spawn(async move { network::pull(&endpoint, &state.paths, &state.connections).await });
    };
    catch_up();
    let mut look = wake::Look::default();
    loop {
        if look.slept(wake::asleep()) {
            info!("awake again: new connections to the other machines");
            state.connections.close_slept().await;
            catch_up();
        }
        // This machine's record lists its relays (none on n0's): after a
        // join, and when ETD_RELAYS changed. The others and the devices
        // learn the new ones from the document; nobody pairs again.
        match network::set_own_relays(&state.paths, endpoint.id(), state.relays()) {
            Ok(true) => info!("network: this machine's relays are now {:?}", state.relays().iter().map(|u| u.as_str()).collect::<Vec<_>>()),
            Ok(false) => {}
            Err(e) => debug!("network: relays not recorded: {e:#}"),
        }
        match state.apply_revokes() {
            Ok(Some(signed)) => {
                if listed.as_ref() != Some(&signed) && manage_mm_hosts {
                    let me = endpoint.id();
                    // Only machines this one may reach: a managed machine
                    // watches none of the owner's (plans/003, D5).
                    let names: Vec<String> = signed.network.reachable_machines(me).map(|m| m.name.to_string()).collect();
                    match mm::hosts_file(&state.env).map(|path| mm::write_hosts(&path, &names)) {
                        Some(Ok(true)) => info!("manymux machines: {}", names.join(", ")),
                        Some(Err(e)) => warn!("manymux hosts.toml: {e:#}"),
                        _ => {}
                    }
                }
                network::send_due(&endpoint, &state.paths, &state.connections, &state.peers, &signed);
                listed = Some(signed);
            }
            Ok(None) => {}
            Err(e) => warn!("network: {e:#}"),
        }
        let status = Status {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            host_name: tmux::host_name(),
            addr: state.public_addr(&endpoint),
            relays: state.relays().to_vec(),
            forward: state.forward.get().map(|a| a.env().iter().map(|r| r.to_string()).collect()).unwrap_or_default(),
            exposed: state.forward.get().map(|a| a.file().iter().map(|r| r.to_string()).collect()).unwrap_or_default(),
            proxy: state.proxy.get().map(|p| p.describe(&state.paths)),
            tmux: tmux.clone(),
            connected: state.connected_names(),
            updated: config::now_secs(),
            exe: std::env::current_exe().ok().map(|p| p.display().to_string()),
        };
        if let Err(e) = config::write_status_json(&state.paths.status(), &status) {
            warn!("write status: {e:#}");
        }
        tokio::time::sleep(WATCH_EVERY).await;
    }
}

/// A member as this machine serves it (`State::peer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub name: String,
    pub kind: Kind,
    /// `State::Managed`: no network key; reaches only managed members.
    pub managed: bool,
    /// May make requests of this machine (plans/003: a managed member may
    /// not of the owner's machines; it gets only `Ping` and `Network`).
    pub reaches: bool,
}

#[derive(Debug, Clone)]
struct Handler(Arc<State>);

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let state = &self.0;
        let id = conn.remote_id();
        let (name, kind, managed, reaches) = match state.peer(&id) {
            Some(p) => (p.name, p.kind, p.managed, p.reaches),
            None => match admission(state, &conn).await {
                Some((name, kind)) => (name, kind, false, true),
                None => return Ok(()),
            },
        };
        info!("{name} ({}) connected{}", id.fmt_short(), if managed { " (managed)" } else { "" });
        state.add_live(id, &name, &conn, reaches);
        if let Some(hints) = state.hints.get() {
            hints.watch(conn.clone());
        }
        loop {
            let (send, recv) = match conn.accept_bi().await {
                Ok(streams) => streams,
                Err(e) => {
                    info!("{name} disconnected: {e}");
                    break;
                }
            };
            let (state, conn) = (state.clone(), conn.clone());
            tokio::spawn(async move {
                if let Err(e) = serve_stream(&state, &conn, id, (kind, managed), send, recv).await {
                    debug!("stream ended: {e:#}");
                }
            });
        }
        state.remove_live(id, &conn);
        Ok(())
    }
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Machine => "machine",
        Kind::Device => "device",
    }
}

/// Not a member: the first stream must be `Join` (or `Pair`, a device's join)
/// with a valid invite secret. Returns the new member's name and kind;
/// otherwise the connection is closed. Anyone can get this far, so all of it
/// is bounded: how many at once, the frame's size, the time, and the tries.
async fn admission(state: &State, conn: &Connection) -> Option<(String, Kind)> {
    let id = conn.remote_id();
    let Ok(_permit) = state.strangers.try_acquire() else {
        debug!("refused {}: {PAIR_AT_ONCE} unpaired peers are connected", id.fmt_short());
        conn.close(1u32.into(), b"busy; try again");
        return None;
    };
    let first = tokio::time::timeout(PAIR_TIMEOUT, async {
        let (send, mut recv) = conn.accept_bi().await.ok()?;
        let request = read_frame_max::<Request>(&mut recv, PAIR_FRAME).await.ok()??;
        Some((send, request))
    })
    .await;
    let Ok(Some((mut send, request))) = first else {
        conn.close(1u32.into(), b"not paired");
        return None;
    };
    // `Pair` (the app's) answers `Paired`; `Join` answers `Joined`.
    let (secret, name, wanted, is_pair) = match request {
        Request::Pair { secret, device_name } => (secret, device_name, Kind::Device, true),
        Request::Join { secret, name, kind } => (secret, name, kind, false),
        _ => {
            info!("refused {}: not paired", id.fmt_short());
            conn.close(1u32.into(), b"not paired");
            return None;
        }
    };
    let me = state.endpoint().id();
    let reply = if !state.tries.lock().unwrap().may(id, Instant::now()) {
        Err("too many tries; wait a minute".to_string())
    } else {
        match pair::redeem(&state.paths, &secret) {
            None => Err("this invite is wrong, used, or expired; run `etd invite` again".to_string()),
            Some(Kind::Device) if wanted == Kind::Machine => {
                Err("this link is for a phone or tablet, not a machine; make one with `etd invite --machine`".to_string())
            }
            Some(kind) if kind != wanted => Err(format!("this invite is for a {}, not a {}", kind_word(kind), kind_word(wanted))),
            Some(kind) => {
                let name = if name.trim().is_empty() { id.fmt_short().to_string() } else { name };
                match network::admit(&state.paths, me, id, &name, kind) {
                    Ok(signed) => {
                        let name = signed.network.member(&id).map(|m| m.name.to_string()).unwrap_or(name);
                        Ok((name, kind, signed))
                    }
                    Err(e) => Err(format!("{e:#}")),
                }
            }
        }
    };
    match reply {
        Ok((name, kind, signed)) => {
            info!("{name} ({}) joined as a {}", id.fmt_short(), kind_word(kind));
            let response = if is_pair {
                Response::Paired { host_name: tmux::host_name() }
            } else {
                // A machine gets the network key: it may change the network.
                let network_key = match kind {
                    Kind::Machine => network::load_key(&state.paths).ok().flatten().map(|k| k.to_bytes()),
                    Kind::Device => None,
                };
                Response::Joined { network: signed, network_key }
            };
            // A peer that does not read must not keep its permit.
            let _ = tokio::time::timeout(PAIR_REPLY_TIMEOUT, write_frame(&mut send, &response)).await;
            let _ = send.finish();
            Some((name, kind))
        }
        Err(why) => {
            info!("pairing refused for {}: {why}", id.fmt_short());
            // Give the reply time to arrive before the close.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                write_frame(&mut send, &Response::Rejected(why)).await?;
                send.finish()?;
                send.stopped().await?;
                anyhow::Ok(())
            })
            .await;
            conn.close(1u32.into(), b"pairing refused");
            None
        }
    }
}

async fn serve_stream(
    state: &State,
    conn: &Connection,
    peer: EndpointId,
    (kind, managed): (Kind, bool),
    mut send: SendStream,
    mut recv: RecvStream,
) -> anyhow::Result<()> {
    let request = match read_frame::<Request>(&mut recv).await {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        // Most often a request from a newer app or etd: say so.
        Err(e) => {
            let why = format!("etd {} here does not know this request ({e:#}); update etd on this machine", env!("CARGO_PKG_VERSION"));
            let _ = write_frame(&mut send, &Response::Error(why)).await;
            let _ = send.finish();
            return Ok(());
        }
    };
    // A revoke between the connection's start and this stream: `kind` was
    // read at the start. Read the network again so a revoked member (or a
    // machine made a device, or a member made managed) gets nothing, not
    // even a stream already open.
    let me = state.endpoint().id();
    let (now, reaches) = match network::load(&state.paths) {
        Ok(Some(signed)) => (signed.network.member(&peer).map(|m| (m.kind, m.managed)), signed.network.may_reach(&peer, &me)),
        Ok(None) => (None, false),
        Err(e) => {
            warn!("{e:#}");
            let _ = write_frame(&mut send, &Response::Error("this machine cannot read its network document".into())).await;
            let _ = send.finish();
            return Ok(());
        }
    };
    if now != Some((kind, managed)) {
        info!("{} is no longer a {} of the network: closing", peer.fmt_short(), kind_word(kind));
        conn.close(2u32.into(), b"revoked");
        return Ok(());
    }
    // A managed member reaches only managed machines (plans/003, D3). It
    // still pulls the document at its start, and may ping.
    if !reaches && !matches!(request, Request::Ping | Request::Network) {
        info!("refused a request from managed member {}", peer.fmt_short());
        let why = "this machine does not take requests from a managed member".to_string();
        write_frame(&mut send, &Response::Error(why)).await?;
        send.finish()?;
        return Ok(());
    }
    debug!("request: {}", request_summary(&request));
    let reply = match request {
        Request::Hello { .. } => Response::HostInfo(HostInfo {
            host_name: tmux::host_name(),
            os: std::env::consts::OS.into(),
            etd_version: env!("CARGO_PKG_VERSION").into(),
            // Found again each time: tmux may have started after etd.
            tmux: tmux::find(&state.env).await,
        }),
        Request::ListSessions => match tmux::find(&state.env).await {
            TmuxStatus::Found(t) => match tmux::list_sessions(&state.env, &t).await {
                Ok(sessions) => Response::Sessions(sessions),
                Err(e) => Response::Error(format!("{e:#}")),
            },
            TmuxStatus::NotFound(why) => Response::Error(format!("tmux not found: {why}")),
        },
        Request::Control { target } => return control(state, conn, target, send, recv).await,
        Request::Connect { host, port } => return crate::forward::handle(state, host, port, send, recv).await,
        Request::LanBookmarks => Response::LanBookmarks(state.lan_bookmarks().to_vec()),
        Request::Board { json } => {
            let name = member_name(state, peer);
            let from = crate::board::Source::Peer { id: peer, name: &name, kind };
            crate::board::handle(state.endpoint(), &state.paths, state.connections(), from, &json).await
        }
        Request::Ping => Response::Pong,
        // Already paired.
        Request::Pair { .. } => Response::Paired { host_name: tmux::host_name() },
        Request::Exec { script } => ops::exec(&state.env, &script).await,
        Request::Upload { path, len } => ops::upload(&state.env, &path, len, &mut recv).await,
        Request::Agent { host: None } => match mm::wait_for_service(&state.env).await {
            Ok(()) => {
                let agent = mm::agent_local(&state.env);
                return pipe(state, conn, agent, Response::AgentStarted, "mm agent on this machine", send, recv).await;
            }
            Err(e) => Response::Error(format!("{e:#}")),
        },
        // Another machine of the network: sent on over iroh.
        request @ (Request::Agent { host: Some(_) } | Request::ExecOn { .. }) => {
            return local::forward(request, recv, send, state.endpoint(), &state.paths, &state.connections).await
        }
        Request::Join { .. } => Response::Error("already a member of this network".into()),
        Request::Network => match network::load(&state.paths) {
            Ok(Some(signed)) => {
                // A machine asks at its start. If it missed a key change, the
                // document alone is no use to it: `watch` sends it the change.
                if kind == Kind::Machine {
                    state.peers.asked(peer, managed);
                }
                Response::NetworkDoc(signed)
            }
            Ok(None) => Response::Error("no network yet".into()),
            Err(e) => Response::Error(format!("{e:#}")),
        },
        // Only machines change the network (D1).
        Request::NetworkUpdate { .. } if kind != Kind::Machine || managed => {
            Response::Error("only machines with the network key send network updates".into())
        }
        Request::NetworkUpdate { network } => match network::apply(&state.paths, &network) {
            Ok(changed) => {
                if changed {
                    info!("network updated by {}", peer.fmt_short());
                }
                Response::Pong
            }
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::NetworkRotate { .. } | Request::NetworkMoved { .. } if kind != Kind::Machine || managed => {
            Response::Error("only machines with the network key change the network key".into())
        }
        Request::NetworkMoved { chain } => match network::apply_moved(&state.paths, me, &chain) {
            Ok(changed) => {
                if changed {
                    info!("network key changed by {} (managed: no key here)", peer.fmt_short());
                }
                Response::Pong
            }
            Err(e) => {
                warn!("network key change from {} refused: {e:#}", peer.fmt_short());
                Response::Error(format!("{e:#}"))
            }
        },
        Request::NetworkRotate { chain, key } => match network::apply_rotation(&state.paths, state.endpoint().id(), &chain, &key) {
            Ok(changed) => {
                if changed {
                    info!("network key changed by {}", peer.fmt_short());
                }
                Response::Pong
            }
            Err(e) => {
                warn!("network key change from {} refused: {e:#}", peer.fmt_short());
                Response::Error(format!("{e:#}"))
            }
        },
        Request::Notify { .. } if kind != Kind::Machine => Response::Error("only machines send notes".into()),
        Request::Notify { note } => {
            debug!("note from {}: {} {}/{}", peer.fmt_short(), note.kind, note.machine, note.session);
            events::deliver(state, &note).await;
            Response::Pong
        }
        Request::NotifyAsk { .. } if kind != Kind::Machine => Response::Error("only machines send notes".into()),
        Request::NotifyAsk { note, ask } => {
            debug!("question from {}: {}/{}", peer.fmt_short(), note.machine, note.session);
            events::deliver_ask(state, &note, &ask).await;
            Response::Pong
        }
        // The words of the owner: an agent's machine must not send them.
        Request::Answer { .. } if kind != Kind::Device => Response::Error("only the owner's devices answer an agent".into()),
        Request::Answer { session, ask_id, text } => {
            crate::answer::answer(state, &member_name(state, peer), &session, &ask_id, &text).await
        }
        Request::Foreground { until } => {
            let until = until.min(config::now_secs() + FOREGROUND_MAX);
            state.foreground.lock().unwrap().insert(peer, until);
            Response::Pong
        }
        // Only a machine with the network key can let the new member in.
        Request::Invite { .. } if !holds_key(state) => {
            Response::Error("this machine holds no network key, so it cannot invite: ask one of the owner's machines".into())
        }
        Request::Invite { kind } => match pair::invite_url(&state.paths, &state.public_addr(state.endpoint()), &tmux::host_name(), kind) {
            Ok(url) => Response::Invitation { url },
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::Machines => match mm::machines(&state.env).await {
            Ok(list) => Response::Machines(list),
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::Deliver { hash, session } => return deliver(state, conn, peer, hash, session, send).await,
        Request::Send { .. } => Response::Error("Send is for the local socket (`etd send`)".into()),
        Request::Forward { .. } => Response::Error("Forward is for the local socket (`etd forward`)".into()),
        Request::Shared => {
            let (paths, me) = (state.paths.clone(), member_name(state, state.endpoint().id()));
            Response::SharedList(tokio::task::spawn_blocking(move || files::shared(&paths, &me)).await?)
        }
        Request::Offer { path } => return offer(state, &path, send, recv).await,
        Request::Blobs => {
            let files = state.connections.files.get(&state.paths).await?;
            return files.serve_stream(conn.stable_id() as u64, recv, send).await;
        }
        Request::Share { path, to, session } => return share(state, &path, &to, session, send).await,
        Request::Unshare { path } => match files::downloads(&state.env).and_then(|d| files::unshare(&state.paths, &d, &path)) {
            Ok(()) => {
                info!("{} deleted {path}", member_name(state, peer));
                Response::Pong
            }
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::LogInfo => logbook::info(&state.paths, &state.logbook, &member_name(state, peer)).await,
        Request::LogAppend { .. } if kind != Kind::Machine => Response::Error("only machines send transcripts".into()),
        Request::LogAppend { session_id, meta, offset, bytes } => {
            logbook::append(&state.paths, &state.logbook, &member_name(state, peer), &session_id, meta, offset, &bytes).await
        }
        Request::LogArchives => logbook::serve::archive_names(state).await,
        Request::LogSessions { since } => logbook::serve::sessions(state, since).await,
        Request::LogRead { machine, session_id, from } => {
            return logbook::serve::follow(state, &machine, &session_id, from, send, recv).await
        }
        Request::LogPause { machine, mm_session, paused } => logbook::serve::pause(state, &machine, &mm_session, paused).await,
        Request::Report { refresh } => return logbook::watcher::serve(state, refresh, send).await,
        Request::Grouping { change_json } => logbook::watcher::grouping(state, &change_json).await,
        Request::LogSend { selection, to, session } => return log_send(state, selection, &to, session, send).await,
        Request::Agents => match serde_json::to_string(&crate::agents::info(state.env()).await) {
            Ok(json) => Response::Agents { json },
            Err(e) => Response::Error(format!("{e:#}")),
        },
        Request::LogOverview { since } => logbook::overview::serve(state, since).await,
        Request::LogSignals { since } => logbook::signals::serve(state, since).await,
        Request::AgentConfig => crate::agentcfg::info(state.env()).await,
        Request::Meta { refresh } => return crate::meta::serve(state, refresh, send).await,
        Request::MetaDecision { json } => crate::meta::decision(state, &json).await,
        Request::ConfigWrite { path, base, content } => {
            info!("{} writes {path}", member_name(state, peer));
            crate::agentcfg::write(state.env(), &state.paths, &path, &base, &content).await
        }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// Fetches a collection from the member at the other end of `conn` into
/// `~/etd-downloads/` (files.rs): `Progress` frames, then `Delivered`.
async fn deliver(
    state: &State,
    conn: &Connection,
    peer: EndpointId,
    hash: [u8; 32],
    session: Option<String>,
    mut send: SendStream,
) -> anyhow::Result<()> {
    let hash = iroh_blobs::Hash::from_bytes(hash);
    let moves = crate::moves::dir(&state.paths);
    let delivered = async {
        let files = state.connections.files.get(&state.paths).await?;
        let downloads = files::downloads(&state.env)?;
        files::deliver(&files, conn, hash, &downloads, &moves, &mut send).await
    }
    .await;
    let reply = match delivered {
        Ok(tops) => {
            let paths: Vec<String> = tops.iter().map(|p| p.display().to_string()).collect();
            let from = member_name(state, peer);
            info!("files from {from}: {}", paths.join(", "));
            // A session that moves here is not one of the user's files.
            if !tops.iter().all(|t| t.starts_with(&moves)) {
                if let Err(e) = files::log_delivery(&state.paths, &tops, &from, session.as_deref()) {
                    warn!("delivery log: {e:#}");
                }
            }
            let mut typed = false;
            if let Some(session) = session {
                match mm::type_into(&state.env, &session, &mm::typed_paths(&paths)).await {
                    Ok(()) => typed = true,
                    Err(e) => warn!("paths not typed into {session}: {e:#}"),
                }
            }
            Response::Delivered { paths, typed }
        }
        Err(e) => {
            warn!("files from {}: {e:#}", peer.fmt_short());
            Response::Error(format!("{e:#}"))
        }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// The network's name for a member, else its short id.
fn member_name(state: &State, id: EndpointId) -> String {
    network::load(&state.paths)
        .ok()
        .flatten()
        .and_then(|s| s.network.member(&id).map(|m| m.name.to_string()))
        .unwrap_or_else(|| id.fmt_short().to_string())
}

/// `Offer`: offers a shared file or folder for `Blobs` until the asker
/// closes this stream.
async fn offer(state: &State, path: &str, mut send: SendStream, mut recv: RecvStream) -> anyhow::Result<()> {
    let permit = state.offers.try_acquire();
    let offered = async {
        if permit.is_err() {
            anyhow::bail!("{OFFERS} files are offered already; try again when one is copied");
        }
        let full = files::inside(&files::downloads(&state.env)?, path)?;
        let files = state.connections.files.get(&state.paths).await?;
        files.import(&[full]).await
    }
    .await;
    let outgoing = match offered {
        Ok(outgoing) => outgoing,
        Err(e) => {
            write_frame(&mut send, &Response::Error(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    write_frame(&mut send, &Response::Offered { hash: *outgoing.hash().as_bytes(), total: outgoing.total }).await?;
    // Held until the asker finishes or drops the stream.
    let _ = tokio::time::timeout(OFFER_TIMEOUT, recv.read_to_end(1024)).await;
    drop(outgoing);
    let _ = send.finish();
    Ok(())
}

/// `Share`: type a shared path into a session here, or send it to another
/// machine (typed into `session` there).
async fn share(state: &State, path: &str, to: &str, session: Option<String>, mut send: SendStream) -> anyhow::Result<()> {
    let me = member_name(state, state.endpoint().id());
    let shared = async {
        let full = files::inside(&files::downloads(&state.env)?, path)?;
        if to == me {
            let session = session.context("say which session to type into")?;
            let paths = vec![full.display().to_string()];
            mm::type_into(&state.env, &session, &mm::typed_paths(&paths)).await?;
            return Ok(Response::Delivered { paths, typed: true });
        }
        local::send_files(state.endpoint(), &state.paths, &state.connections, &[full], to, session, &mut send).await
    }
    .await;
    let reply = shared.unwrap_or_else(|e| Response::Error(format!("{e:#}")));
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// Whether the network document gives this machine the network key.
fn holds_key(state: &State) -> bool {
    let me = state.endpoint().id();
    network::load(&state.paths).ok().flatten().and_then(|s| s.network.member(&me).map(|m| m.holds_key())).unwrap_or(false)
}

/// `request` for the log. Never what a person or an agent wrote, and never a
/// secret: only names, sizes and kinds. Every variant is listed, so a new one
/// has to be decided here.
fn request_summary(request: &Request) -> String {
    match request {
        Request::Upload { path, len } => format!("Upload {path} ({len} bytes)"),
        Request::LogAppend { session_id, offset, bytes, .. } => format!("LogAppend {session_id} at {offset} ({} bytes)", bytes.len()),
        Request::Pair { device_name, .. } => format!("Pair from {device_name}"),
        Request::Join { name, kind, .. } => format!("Join from {name} ({})", kind_word(*kind)),
        Request::NetworkUpdate { network } => format!("NetworkUpdate ({} records)", network.network.records.len()),
        Request::NetworkRotate { chain, .. } => format!("NetworkRotate ({} key change(s))", chain.len()),
        Request::NetworkMoved { chain } => format!("NetworkMoved ({} key change(s))", chain.len()),
        Request::ConfigWrite { path, content, .. } => format!("ConfigWrite {path} ({} bytes)", content.len()),
        // Scripts often hold tokens.
        Request::Exec { script } => format!("Exec ({} bytes)", script.len()),
        Request::ExecOn { host, script } => format!("ExecOn {host} ({} bytes)", script.len()),
        Request::Notify { note } => format!("Notify {} from {}/{}", note.kind, note.machine, note.session),
        Request::NotifyAsk { note, .. } => format!("NotifyAsk {} from {}/{}", note.kind, note.machine, note.session),
        Request::Answer { session, ask_id, text } => format!("Answer to {ask_id} in {session} ({} bytes)", text.len()),
        Request::Board { json } => format!("Board ({} bytes)", json.len()),
        Request::Grouping { change_json } => format!("Grouping ({} bytes)", change_json.len()),
        Request::MetaDecision { json } => format!("MetaDecision ({} bytes)", json.len()),
        // The hash is all it takes to ask for the files.
        Request::Deliver { session, .. } => format!("Deliver (session {session:?})"),
        Request::Hello { .. }
        | Request::ListSessions
        | Request::Control { .. }
        | Request::Ping
        | Request::Agent { .. }
        | Request::Machines
        | Request::Network
        | Request::Invite { .. }
        | Request::Foreground { .. }
        | Request::Send { .. }
        | Request::Shared
        | Request::Offer { .. }
        | Request::Blobs
        | Request::Share { .. }
        | Request::Unshare { .. }
        | Request::LogInfo
        | Request::LogArchives
        | Request::LogSessions { .. }
        | Request::LogRead { .. }
        | Request::LogPause { .. }
        | Request::Report { .. }
        | Request::LogSend { .. }
        | Request::Agents
        | Request::LogOverview { .. }
        | Request::LogSignals { .. }
        | Request::AgentConfig
        | Request::Meta { .. }
        | Request::Connect { .. }
        | Request::LanBookmarks
        | Request::Forward { .. } => {
            format!("{request:?}")
        }
    }
}

/// `LogSend`: a part of a transcript as a Markdown file on the machine `to`,
/// typed into `session` there (empty: not typed). As `Share`.
async fn log_send(
    state: &State,
    selection: et_proto::logbook::LogSelection,
    to: &str,
    session: String,
    mut send: SendStream,
) -> anyhow::Result<()> {
    let me = member_name(state, state.endpoint().id());
    let session = Some(session).filter(|s| !s.is_empty());
    let sent = async {
        let (name, doc) = logbook::serve::markdown(state, &selection).await?;
        if to == me {
            let dir = files::downloads(&state.env)?;
            let path = files::place(&dir, &name, doc.as_bytes())?;
            let paths = vec![path.display().to_string()];
            let typed = match session {
                Some(session) => {
                    mm::type_into(&state.env, &session, &mm::typed_paths(&paths)).await?;
                    true
                }
                None => false,
            };
            return Ok(Response::Delivered { paths, typed });
        }
        // Sent from a temporary copy: the target keeps the file.
        let staged = files::Staged::new(&state.paths, &name, doc.as_bytes())?;
        let sent = std::slice::from_ref(&staged.path);
        local::send_files(state.endpoint(), &state.paths, &state.connections, sent, to, session, &mut send).await
    }
    .await;
    let reply = sent.unwrap_or_else(|e| Response::Error(format!("{e:#}")));
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// `tmux -C` without a PTY (et-ios SPEC.md §2.1 step 4). When the phone closes
/// its side, tmux's stdin closes and tmux detaches; the session keeps running.
async fn control(state: &State, conn: &Connection, target: Target, mut send: SendStream, recv: RecvStream) -> anyhow::Result<()> {
    let tmux = match tmux::find(&state.env).await {
        TmuxStatus::Found(t) => t,
        TmuxStatus::NotFound(why) => {
            write_frame(&mut send, &Response::Error(format!("tmux not found: {why}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    let mut cmd = tmux::command(&state.env, &tmux);
    match &target {
        Target::Attach(name) => cmd.args(["-C", "attach-session", "-t", &format!("={name}")]),
        Target::AttachOrCreate(name) => cmd.args(["-C", "new-session", "-A", "-s", name]),
    };
    // TERM=et-ios marks E.T.'s control clients (#{client_termname}).
    cmd.env("TERM", "et-ios");
    pipe(state, conn, cmd, Response::ControlStarted, &format!("tmux -C {target:?}"), send, recv).await
}

/// Runs `cmd` with its stdin fed from the phone, and its stdout and stderr
/// sent down as `ControlFrame`s, then `Exit`. When the phone closes its side,
/// stdin closes: tmux detaches, `mm agent` ends; the sessions keep running.
/// When its connection is gone, a program that does not end then is killed.
async fn pipe(
    state: &State,
    conn: &Connection,
    mut cmd: Command,
    started: Response,
    label: &str,
    mut send: SendStream,
    mut recv: RecvStream,
) -> anyhow::Result<()> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Ok(home) = ops::home(&state.env) {
        cmd.current_dir(home);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            write_frame(&mut send, &Response::Error(format!("start {label}: {e}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    write_frame(&mut send, &started).await?;
    info!("{label} started");

    let mut stdin = child.stdin.take().context("stdin")?;
    let mut stdout = child.stdout.take().context("stdout")?;
    let stderr = child.stderr.take().context("stderr")?;
    let (frames, mut frames_rx) = mpsc::channel::<ControlFrame>(64);

    // Phone → process. Ends when the phone finishes or drops the stream.
    let up = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = vec![0u8; READ_CHUNK];
        while let Ok(Some(n)) = recv.read(&mut buf).await {
            if stdin.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        // Dropping stdin sends EOF: tmux detaches, mm agent ends.
    }));
    let out_frames = frames.clone();
    let out = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = vec![0u8; READ_CHUNK];
        while let Ok(n) = stdout.read(&mut buf).await {
            if n == 0 || out_frames.send(ControlFrame::Stdout(buf[..n].to_vec())).await.is_err() {
                break;
            }
        }
    }));
    let err_frames = frames.clone();
    let err = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut stderr = BufReader::new(stderr);
        while let Ok(Some(line)) = next_line(&mut stderr, STDERR_LINE).await {
            if err_frames.send(ControlFrame::Stderr(line)).await.is_err() {
                break;
            }
        }
    }));
    drop(frames);
    let writer = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(frame) = frames_rx.recv().await {
            if write_frame(&mut send, &frame).await.is_err() {
                return None;
            }
        }
        Some(send)
    }));

    let ended = async {
        let _ = out.await;
        let _ = err.await;
        child.wait().await
    };
    let status = tokio::select! {
        status = ended => status?,
        _ = conn.closed() => {
            drop(up);
            match tokio::time::timeout(PIPE_END, child.wait()).await {
                Ok(status) => info!("{label}: its peer is gone; it exited: {}", status?),
                Err(_) => {
                    warn!("{label}: its peer is gone, and it runs on: killed");
                    child.kill().await?;
                }
            }
            return Ok(());
        }
    };
    drop(up);
    info!("{label} exited: {status}");
    if let Ok(Some(mut send)) = writer.await {
        write_frame(&mut send, &ControlFrame::Exit(status.code())).await?;
        send.finish()?;
    }
    Ok(())
}

/// The next line of `r`, without its end. A longer one than `most` bytes
/// comes in parts, and bytes that are not UTF-8 as `\u{fffd}`.
async fn next_line<R: AsyncBufRead + Unpin>(r: &mut R, most: usize) -> std::io::Result<Option<String>> {
    let mut line = Vec::new();
    if r.take(most as u64).read_until(b'\n', &mut line).await? == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        line.pop_if(|end| *end == b'\r');
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use et_proto::{logbook, Note};

    #[tokio::test]
    async fn a_line_without_an_end_comes_in_parts() {
        let text = [b"one\r\n\ntwo\xff\n".as_slice(), &[b'x'; 10], b"\nend"].concat();
        let mut from = BufReader::new(text.as_slice());
        let mut lines = vec![];
        while let Some(line) = next_line(&mut from, 8).await.unwrap() {
            lines.push(line);
        }
        assert_eq!(lines, ["one", "", "two\u{fffd}", "xxxxxxxx", "xx", "end"]);
    }

    #[test]
    fn a_request_in_the_log_shows_no_text_and_no_secret() {
        const S: &str = "SENTINEL";
        let note = Note { kind: "notify".into(), machine: "m".into(), session: "s".into(), title: S.into(), body: S.into() };
        let ask: logbook::Ask = logbook::Ask { id: "a".into(), text: S.into(), yes: false };
        let key = [0xAB; 32];
        let requests = [
            Request::Answer { session: "s".into(), ask_id: "a".into(), text: S.into() },
            Request::Board { json: S.into() },
            Request::Notify { note: note.clone() },
            Request::NotifyAsk { note, ask },
            Request::Grouping { change_json: S.into() },
            Request::MetaDecision { json: S.into() },
            Request::Exec { script: S.into() },
            Request::ExecOn { host: "m".into(), script: S.into() },
            Request::ConfigWrite { path: "p".into(), base: String::new(), content: S.into() },
            Request::NetworkRotate { chain: vec![], key },
            Request::Pair { secret: key, device_name: "d".into() },
            Request::Join { secret: key, name: "n".into(), kind: Kind::Device },
            Request::Deliver { hash: key, session: None },
        ];
        for request in requests {
            let text = request_summary(&request);
            // 0xAB is 171 in `Debug`.
            assert!(!text.contains(S) && !text.contains("171") && !text.is_empty(), "{text}");
        }
        assert_eq!(request_summary(&Request::Ping), "Ping");
    }

    /// A new id costs a stranger nothing: neither the memory nor the tries
    /// of all together grow with the number of ids.
    #[test]
    fn pairing_tries_are_bounded() {
        let id = |n: u32| {
            let mut seed = [1; 32];
            seed[..4].copy_from_slice(&n.to_le_bytes());
            SecretKey::from_bytes(&seed).public()
        };
        let start = Instant::now();
        let mut tries = Tries::default();
        for _ in 0..PAIR_TRIES {
            assert!(tries.may(id(0), start));
        }
        assert!(!tries.may(id(0), start), "one peer");
        let allowed = (1..=1500).filter(|n| tries.may(id(*n), start)).count();
        assert_eq!(allowed, PAIR_TRIES_ALL - PAIR_TRIES, "all peers");
        assert_eq!(tries.0.len(), PAIR_TRIES_ALL);
        // The window passes: the old ones are gone, and the first peer may try.
        assert!(tries.may(id(0), start + PAIR_WINDOW));
        assert_eq!(tries.0.len(), 1);
    }
}
