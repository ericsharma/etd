//! The iroh side: pair devices, accept paired devices, serve et/1 streams.
//!
//! Here: what the daemon has (`State`), and its start. Then `admission` (who
//! gets in), `dispatch` (one request), `transfer` (files), `pipe` (a program
//! on a stream) and `sync` (what goes on beside the requests).
mod admission;
mod dispatch;
mod pipe;
mod sync;
mod transfer;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use et_proto::network::{Kind, Signed};
use et_proto::udp::UDP_ALPN;
use et_proto::{TmuxStatus, ALPN};
use iroh::endpoint::{Connection, QuicTransportConfig};
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::config::{self, Paths};
use crate::tmux::{self, Env};
use crate::{events, local, logbook, mm, network, pair};

use admission::{Handler, Tries, PAIR_AT_ONCE};
pub use sync::watch;
use transfer::OFFERS;

pub(crate) const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const ONLINE_TIMEOUT: Duration = Duration::from_secs(15);

/// Connections of one member; the oldest one closes for a new one. An app or
/// an etd has one or two, and some more from before its network changed.
const CONNECTIONS_OF_ONE: usize = 64;
/// Requests of one connection that are answered at the same time (its open
/// streams; each forwarded TCP connection is one).
const STREAMS_OF_ONE: u32 = 100;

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
    /// The agents that report what they do now (live/).
    agents_live: crate::live::Registry,
    /// The event feed of this machine's manymux node is open (events.rs).
    follows: AtomicBool,
    /// Ports of this machine's loopback that a device opened (loopback.rs).
    local_ports: crate::loopback::Grants,
    /// Text that devices wait for in this machine's sessions (watch.rs).
    watches: crate::watch::Watches,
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
            agents_live: Default::default(),
            follows: AtomicBool::new(false),
            local_ports: Default::default(),
            watches: Default::default(),
        })
    }

    /// Text that devices wait for in this machine's sessions (Board #353).
    pub fn watches(&self) -> &crate::watch::Watches {
        &self.watches
    }

    /// Ports of this machine's loopback that a device opened (Board #452).
    pub fn local_ports(&self) -> &crate::loopback::Grants {
        &self.local_ports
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

    pub(crate) fn agents_live(&self) -> &crate::live::Registry {
        &self.agents_live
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

    /// The device `id` said its app is open, and that time has not passed.
    pub(crate) fn app_open_on(&self, id: &EndpointId) -> bool {
        self.foreground.lock().unwrap().get(id).is_some_and(|until| *until > config::now_secs())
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
    // First: a TERM while etd starts (Board #411) is kept for the stop below,
    // not the default action that ends etd before it takes its files away.
    let stop = stop_signal()?;
    tokio::pin!(stop);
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
    // The Board's pushes, where it is kept (`board`): this machine's push command.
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
    // Files that wait here for a device: a push to it (inbox.rs).
    crate::inbox::tell(&state);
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
    // Old transcripts, backups and what stopped half way (retention.rs).
    tokio::spawn(crate::retention::run(state.clone()));
    // Pushes for manymux sessions (events.rs): follow this machine's node.
    if has_mm {
        tokio::spawn(events::follow(state.clone()));
        // The Logbook: agents' transcripts to the archives (logbook/).
        tokio::spawn(logbook::run(state.clone()));
        // The agents' state as it changes, and the app's commands (live/).
        tokio::spawn(crate::live::run(state.clone()));
        // Agents whose session ended without its hook: gone on the Board (sweep.rs).
        tokio::spawn(crate::sweep::run(state.clone()));
    } else {
        info!("no manymux (mm) here: no pushes for manymux sessions from this machine");
    }
    let status_path = state.paths.status();
    let connections = state.connections.clone();
    let state_for_pairing = state.clone();
    let managing = state.clone();
    let watcher = tokio::spawn(watch(endpoint.clone(), state, tmux_text));
    // etd-ssh (manymux's MM_SSH) reaches the other machines through this.
    let local = local::spawn(endpoint.clone(), state_paths.clone(), connections);
    let online = async {
        if tokio::time::timeout(ONLINE_TIMEOUT, endpoint.online()).await.is_err() {
            warn!("no relay after {ONLINE_TIMEOUT:?}; direct connections only until it comes up");
        }
        info!("online; run `etd invite` to add a device, `etd invite --machine` to add a machine");
        if show_pairing {
            if let Err(e) = pair::print(&state_paths, &state_for_pairing.public_addr(&endpoint), &tmux::host_name(), Kind::Device, false) {
                warn!("pairing code: {e:#}");
            }
        }
    };
    // A stop during the online wait (up to ONLINE_TIMEOUT) stops at once.
    tokio::select! {
        _ = &mut stop => {}
        _ = online => stop.await,
    }
    info!("stopping");
    // Ended, not only told to end: a status or socket written after the
    // removal below would stay.
    watcher.abort();
    local.abort();
    let _ = watcher.await;
    let _ = local.await;
    local::remove(&state_paths);
    crate::live::stop_managed(&managing).await;
    let _ = std::fs::remove_file(status_path);
    router.shutdown().await?;
    Ok(())
}

/// SIGINT or SIGTERM. Both are taken when this is made: one that comes
/// before the future is awaited ends it at once when it is.
fn stop_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = term.recv() => {}
        }
    })
}

/// Accepts et/1 and et-udp/1 on `endpoint`. Revokes, status and network sync run in [`watch`].
pub fn serve(endpoint: Endpoint, state: Arc<State>) -> Router {
    let _ = state.endpoint.set(endpoint.clone());
    Router::builder(endpoint).accept(ALPN, Handler(state.clone())).accept(UDP_ALPN, crate::udp::Handler(state)).spawn()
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

/// The network's name for a member, else its short id.
pub(crate) fn member_name(state: &State, id: EndpointId) -> String {
    network::load(&state.paths)
        .ok()
        .flatten()
        .and_then(|s| s.network.member(&id).map(|m| m.name.to_string()))
        .unwrap_or_else(|| id.fmt_short().to_string())
}
