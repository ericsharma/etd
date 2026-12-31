//! et-link: the E.T. app's side of et/1, for Swift through UniFFI.
//!
//! - [`Link`]: the phone's one iroh endpoint. Start it once at app launch
//!   (it takes seconds on iOS) and share it for all machines.
//! - [`RemoteHost`]: one connection to one machine's etd. It maps to the app's
//!   `SSHConnection` calls: hello (findTmux), sessions, exec (run), upload,
//!   open_control (openControlChannel).
//! - [`ControlStream`]: `tmux -C` bytes; it backs the app's `ControlChannel`.
//! - [`LogReader`]: a transcript of the Logbook as turns.
//! - [`LiveFeed`]: what an agent does now, and [`LiveCommand`]s to it.
//! - [`RemoteHost::send_files`]: files to a machine's `~/etd-downloads/`;
//!   [`RemoteHost::inbox`]: the files that wait on a machine for this device.
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use et_proto::relays;
use et_proto::{read_frame, write_frame, ControlFrame, Request, Response, Ticket, ALPN, MAX_UPLOAD};
use iroh::endpoint::{Connection, ConnectionError, QuicTransportConfig, RecvStream, SendStream, WriteError};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayUrl, SecretKey};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{watch, Mutex};

mod agentcfg;
mod agents;
mod fetch;
mod live;
mod logbook;
mod mm;
mod stores;
mod transcript;
pub use agents::*;
pub use live::*;
pub use logbook::*;
pub use mm::*;
pub use transcript::*;

uniffi::setup_scaffolding!();

const KEEP_ALIVE: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Seconds after its end in which an invite is still tried: this device's
/// clock may be ahead, and the machine decides by its own.
const CLOCK_SKEW: u64 = 60;
/// What an upload reads at a time, of a file or of the app's bytes.
const UPLOAD_CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, uniffi::Error)]
pub enum LinkError {
    /// This device is not paired with the machine (or was revoked).
    NotPaired { message: String },
    /// The machine refused a pairing code: wrong, used, expired, or too many tries.
    PairingRefused { message: String },
    /// The machine could not be reached.
    Unreachable { message: String },
    /// The connection closed.
    Closed { message: String },
    /// etd answered with an error (for example "tmux not found").
    Remote { message: String },
    /// Bad input from the app (a bad link or id).
    Invalid { message: String },
    /// An unexpected answer: probably different etd and app versions.
    Protocol { message: String },
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, message) = match self {
            Self::NotPaired { message } => ("not paired", message),
            Self::PairingRefused { message } => ("pairing refused", message),
            Self::Unreachable { message } => ("unreachable", message),
            Self::Closed { message } => ("closed", message),
            Self::Remote { message } => ("etd", message),
            Self::Invalid { message } => ("invalid", message),
            Self::Protocol { message } => ("protocol", message),
        };
        write!(f, "{kind}: {message}")
    }
}

impl std::error::Error for LinkError {}

fn invalid(e: impl std::fmt::Display) -> LinkError {
    LinkError::Invalid { message: e.to_string() }
}

/// Maps a lost connection to a typed error, by etd's close reasons.
fn closed(e: &ConnectionError) -> LinkError {
    if let ConnectionError::ApplicationClosed(close) = e {
        let reason = String::from_utf8_lossy(&close.reason).into_owned();
        if reason == "not paired" || reason == "revoked" {
            return LinkError::NotPaired { message: reason };
        }
        return LinkError::Closed { message: reason };
    }
    LinkError::Closed { message: e.to_string() }
}

/// A stream ended before its answer: why the connection closed, if it did
/// (etd closes the connection of a device it does not know), else `or`.
fn eof(conn: &Connection, or: LinkError) -> LinkError {
    conn.close_reason().map(|e| closed(&e)).unwrap_or(or)
}

/// What a stream's own error says, if `e` is one. The connection's end is the
/// reason etd gave. A stream that broke alone (reset, stopped, or cut off
/// inside a frame) is `Closed` too: the same request may work again.
fn stream_end(e: &(dyn std::error::Error + 'static)) -> Option<LinkError> {
    use iroh::endpoint::{ReadError, ReadExactError, WriteError};
    if let Some(e) = e.downcast_ref::<ConnectionError>() {
        return Some(closed(e));
    }
    if let Some(e) = e.downcast_ref::<std::io::Error>() {
        let cut_off = e.kind() == std::io::ErrorKind::UnexpectedEof;
        // What an `io::Error` holds is not in its chain.
        let inner = e.get_ref().and_then(|e| stream_end(e));
        return inner.or(cut_off.then(|| LinkError::Closed { message: "the stream was cut off".into() }));
    }
    let read = match e.downcast_ref() {
        Some(ReadExactError::ReadError(e)) => Some(e),
        Some(e @ ReadExactError::FinishedEarly(_)) => return Some(LinkError::Closed { message: e.to_string() }),
        None => e.downcast_ref(),
    };
    match (read, e.downcast_ref()) {
        (Some(ReadError::ConnectionLost(e)), _) | (_, Some(WriteError::ConnectionLost(e))) => Some(closed(e)),
        (Some(e), _) => Some(LinkError::Closed { message: e.to_string() }),
        (_, Some(e)) => Some(LinkError::Closed { message: e.to_string() }),
        (None, None) => None,
    }
}

/// An anyhow error from et-proto framing: what the stream said, else a frame
/// that cannot be read.
fn stream_error(e: anyhow::Error) -> LinkError {
    e.chain().find_map(stream_end).unwrap_or_else(|| LinkError::Protocol { message: format!("{e:#}") })
}

/// Unix seconds.
fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A new 32-byte device key. Keep it in the Keychain (this device only).
#[uniffi::export]
pub fn generate_secret_key() -> Vec<u8> {
    SecretKey::generate().to_bytes().to_vec()
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TicketInfo {
    pub host_name: String,
    pub endpoint_id: String,
    pub relay_url: Option<String>,
    /// Unix seconds.
    pub expires: u64,
}

/// Reads an `et://pair?t=…` link, for the confirm sheet. No network.
#[uniffi::export]
pub fn parse_ticket(url: String) -> Result<TicketInfo, LinkError> {
    let t = Ticket::from_url(&url).map_err(invalid)?;
    let relay_url = t.addr.relay_urls().next().map(|u| u.to_string());
    Ok(TicketInfo { host_name: t.host_name, endpoint_id: t.addr.id.to_string(), relay_url, expires: t.expires })
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Paired {
    pub host_name: String,
    /// Save these two with the server; `Link::connect` takes them.
    pub endpoint_id: String,
    pub relay_url: Option<String>,
}

/// The phone's iroh endpoint, shared by all machines.
#[derive(uniffi::Object)]
pub struct Link {
    endpoint: Endpoint,
    shared: Arc<Shared>,
    /// Set by `use_saved_paths`: each dial's working paths are saved there.
    hints: std::sync::OnceLock<Arc<et_proto::hints::Hints>>,
}

/// What the link learned of the network's relays. A `RemoteHost` holds it
/// too, so a network document it reads updates the link.
#[derive(Debug)]
struct Shared {
    endpoint: Endpoint,
    /// The relays the endpoint uses. Empty: n0's. n0's address lookup is
    /// on either way.
    relays: tokio::sync::Mutex<Vec<RelayUrl>>,
    /// With own relays: adds n0's while none of them answers.
    failover: std::sync::Mutex<Option<relays::Failover>>,
    /// Each member's relays, from the last network document.
    members: std::sync::Mutex<HashMap<EndpointId, Vec<RelayUrl>>>,
    stores: stores::Stores,
}

impl Shared {
    fn new(endpoint: Endpoint, relays: Vec<RelayUrl>) -> Arc<Self> {
        let failover = (!relays.is_empty()).then(|| relays::Failover::spawn(endpoint.clone(), relays.clone()));
        Arc::new(Self {
            endpoint,
            relays: tokio::sync::Mutex::new(relays),
            failover: std::sync::Mutex::new(failover),
            members: Default::default(),
            stores: Default::default(),
        })
    }

    /// Moves the endpoint to `wanted`, the relays of the paired network (a
    /// ticket's, or a network document's). n0's relays leave the relay map
    /// (a failover puts them back while none of ours answers); n0's address
    /// lookup stays, so members still on n0's are found by id. Back to n0's:
    /// `reset`.
    ///
    /// Only relays that `start` takes: the app saves these.
    async fn adopt(&self, wanted: impl IntoIterator<Item = RelayUrl>) {
        let mut list = Vec::new();
        for url in wanted {
            if relays::is_own(&url) && !list.contains(&url) {
                list.push(url);
            }
        }
        let wanted = list;
        if wanted.is_empty() {
            return;
        }
        let mut current = self.relays.lock().await;
        if *current == wanted {
            return;
        }
        // The old check stops; n0's relays go whether they were the
        // starting set or a failover's.
        drop(self.failover.lock().unwrap().take());
        let n0 = [iroh::defaults::prod::default_relay_map(), iroh::defaults::staging::default_relay_map()];
        for url in n0.iter().flat_map(|m| m.urls::<Vec<RelayUrl>>()) {
            self.endpoint.remove_relay(&url).await;
        }
        for url in &wanted {
            if !current.contains(url) {
                self.endpoint.insert_relay(url.clone(), Arc::new(RelayConfig::from(url.clone()))).await;
            }
        }
        for url in current.iter().filter(|u| !wanted.contains(u)) {
            self.endpoint.remove_relay(url).await;
        }
        *self.failover.lock().unwrap() = Some(relays::Failover::spawn(self.endpoint.clone(), wanted.clone()));
        *current = wanted;
    }

    /// Back to n0's relays, as a `Link::start` with no relays: ours leave the
    /// relay map, and their failover check stops.
    async fn reset(&self) {
        let mut current = self.relays.lock().await;
        if current.is_empty() {
            return;
        }
        drop(self.failover.lock().unwrap().take());
        for url in current.iter() {
            self.endpoint.remove_relay(url).await;
        }
        for url in relays::n0_relays() {
            self.endpoint.insert_relay(url.clone(), Arc::new(RelayConfig::from(url))).await;
        }
        current.clear();
    }

    /// True if this device is a managed member of `network` (plans/003): it
    /// may reach only the managed members.
    fn managed(&self, network: &et_proto::network::Network) -> bool {
        network.member(&self.endpoint.id()).is_some_and(|m| m.managed)
    }

    /// Learns the relays of every member this device may reach, and the
    /// network's.
    async fn learn(&self, network: &et_proto::network::Network) {
        let (me, managed) = (self.endpoint.id(), self.managed(network));
        let members = network
            .members()
            .filter(|m| !m.relays.is_empty() && (!managed || network.may_reach(&me, &m.id)))
            .map(|m| (m.id, m.relays.to_vec()))
            .collect();
        *self.members.lock().unwrap() = members;
        self.adopt(network.relays()).await;
    }

    /// The address to dial `id` at: `given` (the app's saved relays) and the
    /// relays the network lists for it. Without either, the lookup finds it.
    async fn addr(&self, id: EndpointId, given: Vec<RelayUrl>) -> EndpointAddr {
        let listed = self.members.lock().unwrap().get(&id).cloned().unwrap_or_default();
        let mut addr = EndpointAddr::new(id);
        for url in listed.into_iter().chain(given) {
            if !addr.relay_urls().any(|u| *u == url) {
                addr = addr.with_relay_url(url);
            }
        }
        addr
    }
}

fn parse_relays(relays: Vec<String>) -> Result<Vec<RelayUrl>, LinkError> {
    relays::parse(&relays.join(",")).map_err(invalid)
}

#[uniffi::export(async_runtime = "tokio")]
impl Link {
    /// Binds the endpoint with the device key from `generate_secret_key`.
    /// `relays`: what `relays()` said last time (saved by the app); empty
    /// on the first start, or for a network on n0's relays. With relays,
    /// the link uses those (n0's only while none of them answers), and
    /// n0's address lookup finds members that are still on n0's.
    #[uniffi::constructor]
    pub async fn start(secret_key: Vec<u8>, relays: Vec<String>) -> Result<Arc<Self>, LinkError> {
        let relays = parse_relays(relays)?;
        Self::start_with(relays::builder(&relays), secret_key, relays).await
    }

    /// The relays the link uses now; empty: n0's. They follow the paired
    /// network (a ticket's relays, then each network document's). Save them
    /// after `pair` and `RemoteHost::network`, and pass them to `start`.
    pub async fn relays(&self) -> Vec<String> {
        self.shared.relays.lock().await.iter().map(|u| u.to_string()).collect()
    }

    /// This device's id, as etd lists it in `etd clients`.
    pub fn endpoint_id(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// Pairs with the machine in an `et://pair` link. The returned host can
    /// be used at once. A link that does not pair (expired, used, a machine
    /// that is not there) changes nothing here.
    pub async fn pair(&self, url: String, device_name: String) -> Result<Paired, LinkError> {
        let ticket = Ticket::from_url(&url).map_err(invalid)?;
        let relay_url = ticket.addr.relay_urls().next().map(|u| u.to_string());
        if ticket.expires.saturating_add(CLOCK_SKEW) < now() {
            return Err(LinkError::PairingRefused { message: "this invite has expired; run `etd invite` again".into() });
        }
        // The machine's own relay is dialled also while it is not in the
        // endpoint's relay map.
        let host = self.dial(ticket.addr.clone()).await?;
        match host.call(Request::Pair { secret: ticket.secret, device_name }).await? {
            Response::Paired { host_name } => {
                // A machine on its own relays: use them, and stop using n0's.
                self.shared.adopt(ticket.addr.relay_urls().cloned()).await;
                Ok(Paired { host_name, endpoint_id: ticket.addr.id.to_string(), relay_url })
            }
            Response::Rejected(message) => Err(LinkError::PairingRefused { message }),
            other => Err(unexpected(other)),
        }
    }

    /// Connects to a paired machine. `relay_url`: from `Paired`, or the
    /// first of `NetworkMember::relay_urls`. The relays of the last network
    /// document are added, so a saved URL that changed still works. On n0's
    /// relays an id alone is looked up.
    pub async fn connect(&self, endpoint_id: String, relay_url: Option<String>) -> Result<Arc<RemoteHost>, LinkError> {
        self.connect_via(endpoint_id, relay_url.into_iter().collect(), None).await
    }

    /// `connect` with all of the machine's relays (`NetworkMember::relay_urls`),
    /// and at most `timeout_ms` to reach it: then `Unreachable`. None: as long
    /// as iroh tries.
    pub async fn connect_via(
        &self,
        endpoint_id: String,
        relay_urls: Vec<String>,
        timeout_ms: Option<u32>,
    ) -> Result<Arc<RemoteHost>, LinkError> {
        let id: EndpointId = endpoint_id.parse().map_err(invalid)?;
        let given = relay_urls.iter().map(|u| u.parse::<RelayUrl>()).collect::<Result<_, _>>().map_err(invalid)?;
        let addr = self.shared.addr(id, given).await;
        let host = match timeout_ms {
            Some(ms) => tokio::time::timeout(Duration::from_millis(ms.into()), self.dial(addr))
                .await
                .map_err(|_| LinkError::Unreachable { message: format!("no answer in {ms} ms") })??,
            None => self.dial(addr).await?,
        };
        Ok(Arc::new(host))
    }

    /// The device's network changed (Wi-Fi to cellular, say: iOS's
    /// `NWPathMonitor`). The link looks for paths to each machine now, not
    /// when the old ones time out.
    pub async fn network_changed(&self) {
        self.endpoint.network_change().await;
    }

    /// Back to n0's relays without a new `start`: for a device whose network
    /// left its own relays. `relays()` is empty after; save that. A ticket or
    /// network document with relays of its own moves the link to them again.
    pub async fn use_n0_relays(&self) {
        self.shared.reset().await;
    }

    /// Remember the paths that worked to each machine in the file at `path`
    /// (the app's Application Support, not a temporary directory), and try
    /// them first from now on: after a relaunch the first connect already
    /// knows where to look, also while n0's lookup or the relays are down.
    /// Call once, after `start`. A second call changes nothing.
    pub fn use_saved_paths(&self, path: String) -> Result<(), LinkError> {
        if self.hints.get().is_some() {
            return Ok(());
        }
        let hints = et_proto::hints::Hints::load(path.into());
        self.endpoint.address_lookup().map_err(|e| LinkError::Invalid { message: format!("{e:#}") })?.add(hints.lookup());
        let _ = self.hints.set(hints);
        Ok(())
    }

    /// The folder for the bytes of files that `send_files` and `fetch_file`
    /// work on: a cut transfer goes on from there, and they are removed some
    /// minutes after. A folder for this alone, in the app's Caches, say. Call
    /// it before the first of them; without it, one in the temporary folder
    /// that only this user can read.
    pub fn set_store_dir(&self, path: String) {
        self.shared.stores.set_dir(path.into());
    }

    /// Closes all connections.
    pub async fn shutdown(&self) {
        self.endpoint.close().await;
    }
}

impl Link {
    async fn dial(&self, addr: EndpointAddr) -> Result<RemoteHost, LinkError> {
        let conn = self.endpoint.connect(addr, ALPN).await.map_err(|e| LinkError::Unreachable { message: format!("{e:#}") })?;
        if let Some(hints) = self.hints.get() {
            hints.watch(conn.clone());
        }
        Ok(RemoteHost { conn, shared: self.shared.clone(), no_pages: AtomicBool::new(false) })
    }

    /// `start`, on an endpoint that the caller has set up for `relays`: the
    /// tests use their own DNS, and nothing outside.
    #[doc(hidden)]
    pub async fn start_with(builder: iroh::endpoint::Builder, secret_key: Vec<u8>, relays: Vec<RelayUrl>) -> Result<Arc<Self>, LinkError> {
        let bytes: [u8; 32] = secret_key.try_into().map_err(|_| invalid("the device key must be 32 bytes"))?;
        let transport = QuicTransportConfig::builder()
            .keep_alive_interval(KEEP_ALIVE)
            .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().map_err(invalid)?))
            .build();
        let endpoint = builder
            .secret_key(SecretKey::from_bytes(&bytes))
            .transport_config(transport)
            .bind()
            .await
            .map_err(|e| LinkError::Unreachable { message: format!("start iroh: {e:#}") })?;
        Ok(Arc::new(Self { shared: Shared::new(endpoint.clone(), relays), endpoint, hints: Default::default() }))
    }

    /// For tests: a link on an endpoint made by the caller (n0 mode until
    /// a ticket or document says otherwise).
    #[doc(hidden)]
    pub fn from_endpoint(endpoint: Endpoint) -> Arc<Self> {
        Arc::new(Self { shared: Shared::new(endpoint.clone(), Vec::new()), endpoint, hints: Default::default() })
    }

    /// For tests: a link on an endpoint the caller built for `relays`.
    #[doc(hidden)]
    pub fn from_endpoint_with(endpoint: Endpoint, relays: Vec<RelayUrl>) -> Arc<Self> {
        Arc::new(Self { shared: Shared::new(endpoint.clone(), relays), endpoint, hints: Default::default() })
    }
}

/// The stream ended with no answer. From a member, most often: its etd is
/// older than this app and does not know the request.
fn no_answer() -> LinkError {
    LinkError::Protocol { message: "no answer (the etd there may be too old for this request: update etd on that machine)".into() }
}

fn unexpected(response: Response) -> LinkError {
    match response {
        Response::Error(message) => LinkError::Remote { message },
        other => LinkError::Protocol { message: format!("unexpected answer: {other:?}") },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TmuxInstall {
    pub path: String,
    pub version: String,
    /// The `TMUX_TMPDIR` tmux runs with. None: tmux's default.
    pub tmpdir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HostInfo {
    pub host_name: String,
    pub os: String,
    pub etd_version: String,
    /// None: tmux was not found; `tmux_error` says what was tried.
    pub tmux: Option<TmuxInstall>,
    pub tmux_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
    pub windows: u32,
    pub attached: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ExecResult {
    pub output: Vec<u8>,
    /// None: killed (by a signal or the 120 s limit).
    pub exit_code: Option<i32>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NetworkMember {
    /// Connect to a machine with `Link::connect(endpoint_id, relay_urls.first)`.
    pub endpoint_id: String,
    pub name: String,
    /// A machine runs etd (and has sessions); otherwise a phone or tablet.
    pub is_machine: bool,
    /// Made managed with `etd manage`: a machine or device of someone you
    /// help. It is never the hub's stand-in: it reaches no machine of the
    /// owner, and gets none of their notes or transcripts (docs/SECURITY.md).
    pub managed: bool,
    /// The machine's own relays. Empty: it is on n0's (found by its id).
    pub relay_urls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NetworkInfo {
    pub name: String,
    /// The network key (the network's id).
    pub key: String,
    pub members: Vec<NetworkMember>,
    /// The Logbook archives (machine names), the one to use first. Empty:
    /// none, or the machine did not say.
    pub archive: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ControlTarget {
    Attach { name: String },
    AttachOrCreate { name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PathKind {
    Direct,
    Relay,
    None,
}

#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct PathInfo {
    pub kind: PathKind,
    pub rtt_ms: f64,
}

/// Progress of `send_files`: payload bytes the machine has, of `total`.
#[uniffi::export(with_foreign)]
pub trait SendProgress: Send + Sync {
    fn on_progress(&self, done: u64, total: u64);
}

/// What `send_files` delivered.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Delivered {
    /// The top-level paths on the machine, one per file or folder sent.
    pub paths: Vec<String>,
    /// etd typed them into the session.
    pub typed: bool,
}

/// A file or folder sent to a machine (`shared_files`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SharedFile {
    /// The network's name for the machine it is on.
    pub machine: String,
    /// Its path there (use it with `fetch_file`, `share_file`, `unshare_file`).
    pub path: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    /// Who sent it (member name).
    pub from: String,
    /// Unix seconds.
    pub received: u64,
    /// The session it was typed into, if any.
    pub session: Option<String>,
}

/// A file or folder that waits on a machine for this device (`inbox`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxItem {
    /// Names it (hex): for `done`, and what a push has as `file`.
    pub hash: String,
    /// The network's name for the machine it waits on.
    pub machine: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    /// Unix seconds. It waits 7 days.
    pub sent: u64,
}

/// One connection to one machine's etd.
#[derive(uniffi::Object)]
pub struct RemoteHost {
    conn: Connection,
    shared: Arc<Shared>,
    /// Its etd does not know `LogPage` (before 0.0.46).
    no_pages: AtomicBool,
}

#[uniffi::export(async_runtime = "tokio")]
impl RemoteHost {
    /// Host and tmux facts. Replaces `findTmux`.
    pub async fn hello(&self, app: String) -> Result<HostInfo, LinkError> {
        match self.call(Request::Hello { app }).await? {
            Response::HostInfo(info) => {
                let (tmux, tmux_error) = match info.tmux {
                    et_proto::TmuxStatus::Found(t) => (Some(TmuxInstall { path: t.path, version: t.version, tmpdir: t.tmpdir }), None),
                    et_proto::TmuxStatus::NotFound(why) => (None, Some(why)),
                };
                Ok(HostInfo { host_name: info.host_name, os: info.os, etd_version: info.etd_version, tmux, tmux_error })
            }
            other => Err(unexpected(other)),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>, LinkError> {
        match self.call(Request::ListSessions).await? {
            Response::Sessions(list) => {
                Ok(list.into_iter().map(|s| SessionInfo { id: s.id, name: s.name, windows: s.windows, attached: s.attached }).collect())
            }
            other => Err(unexpected(other)),
        }
    }

    /// `/bin/sh -c` on the machine; stderr joined to stdout. Replaces `run`.
    pub async fn exec(&self, script: String) -> Result<ExecResult, LinkError> {
        match self.call(Request::Exec { script }).await? {
            Response::ExecResult { output, exit_code, truncated } => Ok(ExecResult { output, exit_code, truncated }),
            other => Err(unexpected(other)),
        }
    }

    /// Writes `data` to `path` (absolute or `~/…`, inside home). Returns the
    /// absolute path written. More than 32 MiB is `Invalid`, and not sent.
    pub async fn upload(&self, path: String, data: Vec<u8>) -> Result<String, LinkError> {
        self.upload_from(path, data.len() as u64, data.as_slice(), None).await
    }

    /// `upload` of the local file `path` to `remote_path`, read as it goes:
    /// the app does not hold it in memory. `progress`: bytes sent of its size.
    pub async fn upload_file(&self, path: String, remote_path: String, progress: Arc<dyn SendProgress>) -> Result<String, LinkError> {
        let local = |e: std::io::Error| invalid(format!("{path}: {e}"));
        let file = tokio::fs::File::open(&path).await.map_err(local)?;
        let meta = file.metadata().await.map_err(local)?;
        if !meta.is_file() {
            return Err(invalid(format!("{path}: not a file")));
        }
        self.upload_from(remote_path, meta.len(), file, Some(progress.as_ref())).await
    }

    /// Starts `tmux -C`. Replaces `openControlChannel`.
    pub async fn open_control(&self, target: ControlTarget) -> Result<Arc<ControlStream>, LinkError> {
        let target = match target {
            ControlTarget::Attach { name } => et_proto::Target::Attach(name),
            ControlTarget::AttachOrCreate { name } => et_proto::Target::AttachOrCreate(name),
        };
        let (send, mut recv) = self.open(&Request::Control { target }).await?;
        match self.next_answer(&mut recv).await? {
            Response::ControlStarted => Ok(Arc::new(ControlStream {
                conn: self.conn.clone(),
                send: Mutex::new(Some(send)),
                recv: Mutex::new(recv),
                abort: Abort::default(),
            })),
            other => Err(unexpected(other)),
        }
    }

    /// A TCP connection to `host:port` on this machine's LAN, for the Browser
    /// screen (etd `Connect`, et-ios docs/PLAN-lan.md). An error names why:
    /// forwarding is off there, or `ETD_FORWARD` does not allow the target,
    /// or the connection failed. An etd older than 0.0.28 drops the stream.
    pub async fn connect_lan(&self, host: String, port: u16) -> Result<Arc<LanStream>, LinkError> {
        let (send, mut recv) = self.open(&Request::Connect { host, port }).await?;
        match self.next_answer(&mut recv).await? {
            Response::Connected => {
                Ok(Arc::new(LanStream { send: Mutex::new(Some(send)), recv: Mutex::new(recv), abort: Abort::default() }))
            }
            other => Err(unexpected(other)),
        }
    }

    /// The LAN web pages this machine offers (`ETD_LAN_BOOKMARKS`). Empty:
    /// none set; the address bar still works if forwarding is on.
    pub async fn lan_bookmarks(&self) -> Result<Vec<LanBookmark>, LinkError> {
        match self.call(Request::LanBookmarks).await? {
            Response::LanBookmarks(marks) => Ok(marks.into_iter().map(|m| LanBookmark { name: m.name, url: m.url }).collect()),
            other => Err(unexpected(other)),
        }
    }

    /// Opens `port` of this machine's loopback for this device while
    /// manymux session `session` runs, for an hour at most (`open`), or
    /// closes it (Board #452): until when (Unix seconds; 0: closed). Then
    /// `connect_lan("localhost", port)` reaches it. Only a device may; an
    /// etd up to 0.0.52 does not know it: `Remote`.
    pub async fn local_port(&self, session: String, port: u16, open: bool) -> Result<u64, LinkError> {
        match self.call(Request::LocalPort { session, port, open }).await? {
            Response::LocalPort { until } => Ok(until),
            other => Err(unexpected(other)),
        }
    }

    /// One Board request (et-ios docs/PLAN-board.md): `board::Ask` as JSON
    /// in, `board::Reply` as JSON out. Any machine answers; one that does not
    /// keep the Board sends it on to the one that does. The app's own
    /// `Codable` types read the reply, so a new field needs no binding change.
    /// Signed with the device key: that machine cannot ask for the owner on
    /// its own word (Board #235).
    pub async fn board(&self, json: String) -> Result<String, LinkError> {
        let json = et_proto::signed::sign(&json, self.shared.endpoint.secret_key(), &self.conn.remote_id(), now())
            .map_err(|e| invalid(format!("{e:#}")))?;
        match self.call(Request::Board { json }).await? {
            Response::Board { json } => Ok(json),
            other => Err(unexpected(other)),
        }
    }

    /// What `folder`, where a process of this machine's manymux session
    /// `session` works, has changed (Board #448): not committed yet, or with
    /// `since_start` since the session began. JSON: et-proto
    /// `review::FolderChanges`. Read-only there. An etd up to 0.0.52 does not
    /// know it: `Remote`.
    pub async fn folder_changes(&self, session: String, folder: String, since_start: bool) -> Result<String, LinkError> {
        match self.call(Request::FolderChanges { session, folder, since_start }).await? {
            Response::FolderChanges { json } => Ok(json),
            other => Err(unexpected(other)),
        }
    }

    /// Watch for this (et-ios Board #353): an et-proto `watch::Op` as JSON
    /// in, a `watch::Reply` as JSON out. This machine tells the devices once
    /// when the text appears in the future output of its manymux session.
    /// Only a device may; an etd up to 0.0.53 does not know it: `Remote`.
    pub async fn watch(&self, json: String) -> Result<String, LinkError> {
        match self.call(Request::Watch { json }).await? {
            Response::Watch { json } => Ok(json),
            other => Err(unexpected(other)),
        }
    }

    /// Answers the question `ask_id` (the overview's or the push's) of the
    /// agent in this machine's manymux session `session`. False: the agent
    /// has moved on, and nothing was typed (et-ios docs/PLAN-focus.md §3.4).
    pub async fn answer(&self, session: String, ask_id: String, text: String) -> Result<bool, LinkError> {
        match self.call(Request::Answer { session, ask_id, text }).await? {
            Response::Answered { typed } => Ok(typed),
            other => Err(unexpected(other)),
        }
    }

    /// One request round trip, in milliseconds.
    pub async fn ping(&self) -> Result<f64, LinkError> {
        let start = Instant::now();
        match self.call(Request::Ping).await? {
            Response::Pong => Ok(start.elapsed().as_secs_f64() * 1000.0),
            other => Err(unexpected(other)),
        }
    }

    /// The path in use now: direct or relay, and its round-trip time.
    pub fn path(&self) -> PathInfo {
        let paths = self.conn.paths();
        match paths.iter().find(|p| p.is_selected()) {
            Some(p) => {
                PathInfo { kind: if p.is_relay() { PathKind::Relay } else { PathKind::Direct }, rtt_ms: p.rtt().as_secs_f64() * 1000.0 }
            }
            None => PathInfo { kind: PathKind::None, rtt_ms: 0.0 },
        }
    }

    /// The network this machine belongs to: every machine and device. The
    /// network key's signature is checked here, so a machine cannot show a
    /// member list the network did not sign.
    pub async fn network(&self) -> Result<NetworkInfo, LinkError> {
        match self.call(Request::Network).await? {
            Response::NetworkDoc(signed) => {
                signed.verify().map_err(|e| LinkError::Protocol { message: format!("{e:#}") })?;
                // Machines that moved to other relays are reached there now.
                self.shared.learn(&signed.network).await;
                // A managed device (plans/003) sees only what it may reach:
                // the owner's machines refuse it. Any other: every member.
                let me = self.shared.endpoint.id();
                let managed = self.shared.managed(&signed.network);
                let members = signed
                    .network
                    .members()
                    .filter(|m| !managed || signed.network.may_reach(&me, &m.id))
                    .map(|m| NetworkMember {
                        endpoint_id: m.id.to_string(),
                        name: m.name.to_string(),
                        is_machine: m.kind == et_proto::network::Kind::Machine,
                        managed: m.managed,
                        relay_urls: m.relays.iter().map(|u| u.to_string()).collect(),
                    })
                    .collect();
                // A managed device has no archive: the owner's machines refuse
                // it, and a managed machine is never one (docs/SECURITY.md).
                // Not asked, so not waited for.
                let archive = if managed { Vec::new() } else { self.archive_names().await };
                Ok(NetworkInfo { name: signed.network.name.clone(), key: signed.network.key.to_string(), members, archive })
            }
            other => Err(unexpected(other)),
        }
    }

    /// An invite link (`et://pair?t=…`) for a new device, or with `machine`
    /// for a new machine (`etd join <link>` there). Valid 10 minutes, once.
    pub async fn invite(&self, machine: bool) -> Result<String, LinkError> {
        let kind = if machine { et_proto::network::Kind::Machine } else { et_proto::network::Kind::Device };
        match self.call(Request::Invite { kind }).await? {
            Response::Invitation { url } => Ok(url),
            other => Err(unexpected(other)),
        }
    }

    /// "The app is open" for the next `seconds` (at most 120): this machine
    /// sends no pushes until then. Send it every 20 s while open, to every
    /// machine.
    pub async fn foreground(&self, seconds: u32) -> Result<(), LinkError> {
        match self.call(Request::Foreground { until: now() + u64::from(seconds) }).await? {
            Response::Pong => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Sends files and folders (local paths) to `~/etd-downloads/` on this
    /// machine (PLAN-files). `session`: also type the paths into that
    /// manymux session. Keep access to the files (security-scoped URLs)
    /// until it returns. Cancel the task to stop; sending again resumes.
    pub async fn send_files(
        &self,
        paths: Vec<String>,
        session: Option<String>,
        progress: Arc<dyn SendProgress>,
    ) -> Result<Delivered, LinkError> {
        let files = self.shared.stores.sending().await?;
        let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
        let outgoing = files.import(&paths).await.map_err(|e| invalid(format!("{e:#}")))?;
        progress.on_progress(0, outgoing.total);
        let answer = files.send(&self.conn, &outgoing, session, |done, total| progress.on_progress(done, total)).await;
        match answer.map_err(|e| eof(&self.conn, stream_error(e)))? {
            Response::Delivered { paths, typed } => Ok(Delivered { paths, typed }),
            other => Err(unexpected(other)),
        }
    }

    /// The files sent to this machine that are still there, newest first.
    pub async fn shared_files(&self) -> Result<Vec<SharedFile>, LinkError> {
        match self.call(Request::Shared).await? {
            Response::SharedList(list) => Ok(list
                .into_iter()
                .map(|i| SharedFile {
                    machine: i.machine,
                    path: i.path,
                    name: i.name,
                    size: i.size,
                    is_dir: i.is_dir,
                    from: i.from,
                    received: i.received,
                    session: i.session,
                })
                .collect()),
            other => Err(unexpected(other)),
        }
    }

    /// Copies a shared file or folder from this machine into the local
    /// directory `into` (for a preview), and returns its local path. The same
    /// content fetched again is not fetched twice.
    pub async fn fetch_file(&self, path: String, into: String, progress: Arc<dyn SendProgress>) -> Result<String, LinkError> {
        // The machine offers it while this stream stays open.
        let (mut offer_up, mut offer_down) = self.open(&Request::Offer { path }).await?;
        let (hash, total) = match self.next_answer(&mut offer_down).await? {
            Response::Offered { hash, total } => (iroh_blobs::Hash::from_bytes(hash), total),
            other => return Err(unexpected(other)),
        };
        progress.on_progress(0, total);
        let fetched = self.fetch(hash, total, into, progress.as_ref()).await;
        let _ = offer_up.finish();
        fetched
    }

    /// Uses a shared file again: types it into `session` on its machine (`to`
    /// is this machine), or sends it from here to the machine `to` and types
    /// it there. No bytes go through the app.
    pub async fn share_file(
        &self,
        path: String,
        to: String,
        session: Option<String>,
        progress: Arc<dyn SendProgress>,
    ) -> Result<Delivered, LinkError> {
        let mut down = self.ask(&Request::Share { path, to, session }).await?;
        loop {
            match self.next_answer(&mut down).await? {
                Response::Progress { done, total } => progress.on_progress(done, total),
                Response::Delivered { paths, typed } => return Ok(Delivered { paths, typed }),
                other => return Err(unexpected(other)),
            }
        }
    }

    /// Deletes a shared file or folder on this machine.
    pub async fn unshare_file(&self, path: String) -> Result<(), LinkError> {
        match self.call(Request::Unshare { path }).await? {
            Response::Pong => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// The files that wait on this machine for this device, newest first
    /// (`etd send <path> <device>` there; et-ios docs/PLAN-files.md §4.6). An
    /// etd before 0.0.53 answers `Remote`.
    pub async fn inbox(&self) -> Result<Vec<InboxItem>, LinkError> {
        match self.call(Request::Inbox).await? {
            Response::InboxList(list) => Ok(list
                .into_iter()
                .map(|i| InboxItem {
                    hash: iroh_blobs::Hash::from_bytes(i.hash).to_hex().to_string(),
                    machine: i.machine,
                    name: i.name,
                    size: i.size,
                    is_dir: i.is_dir,
                    sent: i.sent,
                })
                .collect()),
            other => Err(unexpected(other)),
        }
    }

    /// Copies an item of `inbox` into the local directory `into`, and returns
    /// its local path, as `fetch_file`. It waits on the machine until `done`.
    pub async fn fetch_inbox(&self, item: InboxItem, into: String, progress: Arc<dyn SendProgress>) -> Result<String, LinkError> {
        let hash = item.hash.parse::<iroh_blobs::Hash>().map_err(invalid)?;
        progress.on_progress(0, item.size);
        self.fetch(hash, item.size, into, progress.as_ref()).await
    }

    /// This device has the file `hash` (`InboxItem.hash`), or does not want
    /// it: the machine forgets it. Also when it is gone there already.
    pub async fn done(&self, hash: String) -> Result<(), LinkError> {
        let hash = hash.parse::<iroh_blobs::Hash>().map_err(invalid)?;
        match self.call(Request::Done { hash: *hash.as_bytes() }).await? {
            Response::Pong => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Waits until the connection closes, and says why.
    pub async fn closed(&self) -> LinkError {
        closed(&self.conn.closed().await)
    }

    pub fn close(&self) {
        self.conn.close(0u32.into(), b"bye");
    }
}

impl RemoteHost {
    /// A collection of this machine, copied into a folder of its own in `into`.
    async fn fetch(&self, hash: iroh_blobs::Hash, total: u64, into: String, progress: &dyn SendProgress) -> Result<String, LinkError> {
        let dir = std::path::PathBuf::from(into).join(&hash.to_hex()[..16]);
        fetch::fetch_into(self.shared.stores.fetched().await?.as_ref(), &self.conn, hash, &dir, total, progress).await
    }

    /// `Upload` of the first `len` bytes of `data` to `path`.
    async fn upload_from(
        &self,
        path: String,
        len: u64,
        mut data: impl AsyncRead + Unpin,
        progress: Option<&dyn SendProgress>,
    ) -> Result<String, LinkError> {
        if len > MAX_UPLOAD {
            return Err(invalid(format!("{len} bytes; the limit is {MAX_UPLOAD}")));
        }
        let (mut send, mut recv) = self.open(&Request::Upload { path, len }).await?;
        let mut buf = vec![0u8; UPLOAD_CHUNK];
        let tell = |done| {
            if let Some(progress) = progress {
                progress.on_progress(done, len);
            }
        };
        let mut done = 0;
        tell(0);
        while done < len {
            let want = buf.len().min((len - done) as usize);
            let n = match data.read(&mut buf[..want]).await {
                Ok(n) if n > 0 => n,
                // The machine keeps nothing of a reset upload.
                read => {
                    let _ = send.reset(0u32.into());
                    let why = read.err().map_or("it got shorter while it was sent".into(), |e| e.to_string());
                    return Err(invalid(format!("read the file: {why}")));
                }
            };
            match send.write_all(&buf[..n]).await {
                Ok(()) => {}
                // Refused before its end (outside home, say): the answer
                // says why.
                Err(WriteError::Stopped(_)) => break,
                Err(e) => return Err(stream_error(e.into())),
            }
            done += n as u64;
            tell(done);
        }
        let _ = send.finish();
        match self.next_answer(&mut recv).await? {
            Response::Uploaded { path } => Ok(path),
            other => Err(unexpected(other)),
        }
    }

    /// A new stream with `request` on it.
    async fn open(&self, request: &Request) -> Result<(SendStream, RecvStream), LinkError> {
        let (mut send, recv) = self.conn.open_bi().await.map_err(|e| closed(&e))?;
        write_frame(&mut send, request).await.map_err(stream_error)?;
        Ok((send, recv))
    }

    /// `open`, with nothing more to send.
    async fn ask(&self, request: &Request) -> Result<RecvStream, LinkError> {
        let (mut send, recv) = self.open(request).await?;
        let _ = send.finish();
        Ok(recv)
    }

    /// The next answer on a stream. Its end with none says why.
    async fn next_answer(&self, recv: &mut RecvStream) -> Result<Response, LinkError> {
        read_frame(recv).await.map_err(stream_error)?.ok_or_else(|| eof(&self.conn, no_answer()))
    }

    async fn call(&self, request: Request) -> Result<Response, LinkError> {
        let mut recv = self.ask(&request).await?;
        self.next_answer(&mut recv).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ControlEvent {
    /// tmux -C output bytes. A line can be split across events.
    Stdout {
        bytes: Vec<u8>,
    },
    Stderr {
        line: String,
    },
    /// tmux exited (None: killed by a signal). No more events follow.
    Exit {
        code: Option<i32>,
    },
}

/// `abort` of a stream: what waits on it ends at once.
#[derive(Debug)]
struct Abort(watch::Sender<bool>);

impl Default for Abort {
    fn default() -> Self {
        Self(watch::Sender::new(false))
    }
}

impl Abort {
    fn set(&self) {
        self.0.send_replace(true);
    }

    /// `work`, unless the stream is aborted first (or was).
    async fn unless<T>(&self, work: impl std::future::Future<Output = Result<T, LinkError>>) -> Result<T, LinkError> {
        let mut aborted = self.0.subscribe();
        tokio::select! {
            biased;
            _ = aborted.wait_for(|a| *a) => Err(LinkError::Closed { message: "aborted".into() }),
            done = work => done,
        }
    }

    /// Resets `send` and stops `recv`: both ends know at once, without a
    /// clean end.
    async fn end(&self, send: &Mutex<Option<SendStream>>, recv: &Mutex<RecvStream>) {
        self.set();
        if let Some(mut send) = send.lock().await.take() {
            let _ = send.reset(0u32.into());
        }
        let _ = recv.lock().await.stop(0u32.into());
    }
}

/// A running `tmux -C`. Read with `next`, write with `write`.
#[derive(uniffi::Object)]
pub struct ControlStream {
    conn: Connection,
    send: Mutex<Option<SendStream>>,
    recv: Mutex<RecvStream>,
    abort: Abort,
}

#[uniffi::export(async_runtime = "tokio")]
impl ControlStream {
    /// The next event. After `Exit`, or when the stream ends, an error.
    pub async fn next(&self) -> Result<ControlEvent, LinkError> {
        self.abort
            .unless(async {
                let mut recv = self.recv.lock().await;
                match read_frame::<ControlFrame>(&mut recv).await.map_err(stream_error)? {
                    Some(ControlFrame::Stdout(bytes)) => Ok(ControlEvent::Stdout { bytes }),
                    Some(ControlFrame::Stderr(line)) => Ok(ControlEvent::Stderr { line }),
                    Some(ControlFrame::Exit(code)) => Ok(ControlEvent::Exit { code }),
                    None => Err(eof(&self.conn, LinkError::Closed { message: "control stream ended".into() })),
                }
            })
            .await
    }

    /// Bytes for tmux's stdin (commands, each ending in a newline).
    pub async fn write(&self, bytes: Vec<u8>) -> Result<(), LinkError> {
        self.abort
            .unless(async {
                let mut send = self.send.lock().await;
                let send = send.as_mut().ok_or_else(|| LinkError::Closed { message: "control stream finished".into() })?;
                send.write_all(&bytes).await.map_err(|e| stream_error(e.into()))
            })
            .await
    }

    /// Closes tmux's stdin: tmux detaches, the session keeps running. Read
    /// `next` until `Exit` to see it end.
    pub async fn finish(&self) {
        if let Some(mut send) = self.send.lock().await.take() {
            let _ = send.finish();
        }
    }

    /// Ends the stream now: a `next` or `write` that waits returns `Closed`,
    /// and so does each one after. tmux detaches as after `finish`; no `Exit`
    /// comes. For a screen that is gone, or a machine that does not answer.
    pub async fn abort(&self) {
        self.abort.end(&self.send, &self.recv).await;
    }
}

/// A LAN web page a machine offers (`RemoteHost::lan_bookmarks`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LanBookmark {
    pub name: String,
    pub url: String,
}

/// A TCP connection through etd (`RemoteHost::connect_lan`): raw bytes both
/// ways. The in-app proxy pumps a web view's connection through it.
#[derive(uniffi::Object)]
pub struct LanStream {
    send: Mutex<Option<SendStream>>,
    recv: Mutex<RecvStream>,
    abort: Abort,
}

#[uniffi::export(async_runtime = "tokio")]
impl LanStream {
    /// Up to 64 KiB from the LAN side. Empty: that side closed.
    pub async fn read(&self) -> Result<Vec<u8>, LinkError> {
        self.abort
            .unless(async {
                let mut recv = self.recv.lock().await;
                let mut buf = vec![0u8; 64 * 1024];
                match recv.read(&mut buf).await {
                    Ok(Some(n)) => {
                        buf.truncate(n);
                        Ok(buf)
                    }
                    Ok(None) => Ok(Vec::new()),
                    Err(e) => Err(stream_error(e.into())),
                }
            })
            .await
    }

    /// Bytes to the LAN side.
    pub async fn write(&self, bytes: Vec<u8>) -> Result<(), LinkError> {
        self.abort
            .unless(async {
                let mut send = self.send.lock().await;
                let send = send.as_mut().ok_or_else(|| LinkError::Closed { message: "LAN stream finished".into() })?;
                send.write_all(&bytes).await.map_err(|e| stream_error(e.into()))
            })
            .await
    }

    /// No more bytes from the app. `read` still returns what the LAN side
    /// sends until it closes too.
    pub async fn finish(&self) {
        if let Some(mut send) = self.send.lock().await.take() {
            let _ = send.finish();
        }
    }

    /// Ends the connection now, both ways: a `read` or `write` that waits
    /// returns `Closed`, and so does each one after. For a web view whose
    /// request was cancelled.
    pub async fn abort(&self) {
        self.abort.end(&self.send, &self.recv).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_parses_for_the_confirm_sheet() {
        let id = SecretKey::from_bytes(&[3; 32]).public();
        let ticket = Ticket {
            addr: EndpointAddr::new(id).with_relay_url("https://relay.example./".parse().unwrap()),
            secret: [1; 32],
            expires: 42,
            host_name: "box".into(),
        };
        let info = parse_ticket(ticket.to_url().unwrap()).unwrap();
        assert_eq!(info.host_name, "box");
        assert_eq!(info.endpoint_id, id.to_string());
        assert_eq!(info.relay_url.as_deref(), Some("https://relay.example./"));
        assert!(matches!(parse_ticket("https://example.com".into()), Err(LinkError::Invalid { .. })));
    }

    #[test]
    fn device_keys_are_32_bytes() {
        assert_eq!(generate_secret_key().len(), 32);
    }

    /// What the app sees of a stream that ended: `Closed` (or the reason the
    /// connection closed), and `Protocol` only for what cannot be read.
    #[test]
    fn stream_errors_are_classified() {
        use iroh::endpoint::{ApplicationClose, ReadError, ReadExactError, WriteError};
        let gone = |reason: &'static str| {
            ConnectionError::ApplicationClosed(ApplicationClose { error_code: 2u32.into(), reason: reason.as_bytes().into() })
        };
        let io = |e: WriteError| std::io::Error::from(e);
        let errors: Vec<(&str, anyhow::Error)> = vec![
            ("Closed", ReadError::Reset(1u32.into()).into()),
            ("Closed", ReadError::ClosedStream.into()),
            ("Closed", ReadExactError::FinishedEarly(3).into()),
            ("Closed", ReadExactError::ReadError(ReadError::Reset(1u32.into())).into()),
            ("Closed", WriteError::Stopped(1u32.into()).into()),
            ("Closed", io(WriteError::Stopped(1u32.into())).into()),
            ("Closed", ConnectionError::TimedOut.into()),
            ("Closed", ReadError::ConnectionLost(gone("bye")).into()),
            ("NotPaired", ReadExactError::ReadError(ReadError::ConnectionLost(gone("revoked"))).into()),
            ("NotPaired", WriteError::ConnectionLost(gone("not paired")).into()),
            ("NotPaired", io(WriteError::ConnectionLost(gone("revoked"))).into()),
            ("Protocol", anyhow::anyhow!("frame too large: 99999999 bytes")),
        ];
        for (kind, error) in errors {
            let text = format!("{error:?}");
            let got = stream_error(error.context("read frame body"));
            assert!(format!("{got:?}").starts_with(kind), "{text}: {got:?}, not {kind}");
        }
    }

    /// `relays()` is saved by the app and given to `Link::start`: only what
    /// that takes gets in, from a ticket or a network document.
    #[tokio::test]
    async fn only_usable_relays_are_adopted() {
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        let link = Link::from_endpoint(endpoint);
        // n0's relays as a fallback: only next to relays of our own.
        let watched = || link.shared.failover.lock().unwrap().is_some();
        assert!(!watched());
        let urls = |list: &[&str]| list.iter().map(|u| u.parse().unwrap()).collect::<Vec<RelayUrl>>();
        let n0 = relays::n0_relays()[0].to_string();
        link.shared.adopt(urls(&["ftp://relay.example", "file:///etc", &n0])).await;
        assert!(link.relays().await.is_empty());
        link.shared.adopt(urls(&["ftp://relay.example", "https://relay.example", &n0, "https://relay.example"])).await;
        assert_eq!(link.relays().await, ["https://relay.example/"]);
        assert!(watched());
        parse_relays(link.relays().await).unwrap();

        // Back to n0's, without a new start.
        link.use_n0_relays().await;
        assert!(link.relays().await.is_empty());
        assert!(!watched(), "no failover on n0's own relays");
        link.shared.adopt(urls(&["https://relay.example"])).await;
        assert_eq!(link.relays().await, ["https://relay.example/"], "a network on its own relays again");
    }

    /// The relays dialled: all that the app gives, then the ones the network
    /// lists. A managed device learns only those of members it may reach.
    #[tokio::test]
    async fn relays_to_dial() {
        use et_proto::network::{Kind, Network, State};
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        let link = Link::from_endpoint(endpoint);
        let url = |u: &str| u.parse::<RelayUrl>().unwrap();
        let (key, hub, mac) = (SecretKey::generate(), SecretKey::generate().public(), SecretKey::generate().public());
        let me = link.endpoint.id();
        let mut network = Network::new(&key, "home", hub, "hub");
        network.set(hub, State::member("hub".into(), Kind::Machine, vec![url("https://hub.example")]), hub);
        network.set(mac, State::member("dads-mac".into(), Kind::Machine, vec![url("https://mac.example")]), hub);
        network.set(me, State::member("iPhone".into(), Kind::Device, vec![]), hub);
        network.manage(mac, hub).unwrap();

        let dialled = |addr: EndpointAddr| addr.relay_urls().map(|u| u.to_string()).collect::<Vec<_>>();
        link.shared.learn(&network).await;
        let given = vec![url("https://one.example"), url("https://two.example"), url("https://hub.example")];
        assert_eq!(dialled(link.shared.addr(hub, given).await), ["https://hub.example/", "https://one.example/", "https://two.example/"]);
        assert_eq!(dialled(link.shared.addr(mac, vec![]).await), ["https://mac.example/"]);

        network.manage(me, hub).unwrap();
        link.shared.learn(&network).await;
        assert!(dialled(link.shared.addr(hub, vec![]).await).is_empty(), "the owner's machines refuse it");
        assert_eq!(dialled(link.shared.addr(mac, vec![]).await), ["https://mac.example/"]);
    }
}
