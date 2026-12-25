//! et-udp/1 (docs/PLAN-udp-forward.md §4.1): UDP through a machine of the
//! network. [`Handler`] is the host's side: a socket for each flow, to a
//! target that an `udp/` rule allows. [`Client`] is the side that asks:
//! [`listen`] carries the packets of a local UDP socket.
use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context};
use bytes::Bytes;
use et_proto::udp::{parse, split, Control, Join, MAX_CONTROL, UDP_ALPN};
use et_proto::{read_frame_max, write_frame};
use iroh::endpoint::{Connection, RecvStream, SendDatagramError, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info};

use crate::forward::{self, Proto};
use crate::server::State;

/// A flow with no packet in either direction for this long closes.
pub const IDLE: Duration = Duration::from_secs(120);
/// Flows of one connection; each is a socket on the host.
pub const MAX_FLOWS: usize = 256;
/// Packets that wait for one flow. More are dropped, as a full socket does.
const QUEUE: usize = 1024;
/// Control frames that wait to be written: a few for each flow. When the
/// other side does not read them, the connection closes.
const FRAMES: usize = 4 * MAX_FLOWS;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longer than the host's name lookup.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// After a refusal, packets from the same source are dropped this long
/// before the host is asked again.
const REFUSED_PAUSE: Duration = Duration::from_secs(5);
/// The largest UDP payload fits.
const PACKET: usize = 64 * 1024;

/// The control stream's writing end.
#[derive(Debug, Clone)]
struct Frames {
    waiting: mpsc::Sender<Control>,
    conn: Connection,
}

impl Frames {
    fn new(conn: &Connection) -> (Self, mpsc::Receiver<Control>) {
        let (waiting, frames) = mpsc::channel(FRAMES);
        (Self { waiting, conn: conn.clone() }, frames)
    }

    fn send(&self, frame: Control) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.waiting.try_send(frame) {
            self.conn.close(2u32.into(), b"the control stream is not read");
        }
    }
}

/// The open flows of one connection: where their datagrams go.
#[derive(Debug, Clone, Default)]
struct Flows(Arc<Mutex<HashMap<u32, Entry>>>);

#[derive(Debug)]
struct Entry {
    datagrams: mpsc::Sender<Bytes>,
    /// Client: who waits for `Opened` or `Refused`. Host: tells the flow's
    /// task, while it still opens the socket, that the flow was closed.
    answer: Option<oneshot::Sender<Result<(), String>>>,
}

impl Flows {
    /// `None`: the number is in use.
    fn add(&self, conn: &Connection, control: &Frames, id: u32, answer: oneshot::Sender<Result<(), String>>) -> Option<Flow> {
        let mut flows = self.0.lock().unwrap();
        if flows.contains_key(&id) {
            return None;
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        flows.insert(id, Entry { datagrams: tx, answer: Some(answer) });
        Some(Flow { id, conn: conn.clone(), control: control.clone(), flows: self.clone(), datagrams: rx, join: Join::default(), seq: 0 })
    }

    fn open(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// Its [`Flow::recv`] then ends.
    fn remove(&self, id: u32) -> bool {
        self.0.lock().unwrap().remove(&id).is_some()
    }

    fn answer(&self, id: u32, answer: Result<(), String>) {
        if let Some(tx) = self.0.lock().unwrap().get_mut(&id).and_then(|e| e.answer.take()) {
            let _ = tx.send(answer);
        }
    }

    /// Hands each datagram to its flow, until the connection closes.
    async fn route(&self, conn: &Connection) {
        while let Ok(datagram) = conn.read_datagram().await {
            let Some((header, _)) = parse(&datagram) else { continue };
            if let Some(entry) = self.0.lock().unwrap().get(&header.flow) {
                let _ = entry.datagrams.try_send(datagram);
            }
        }
    }
}

/// One end of a flow. Dropping it closes the flow on both sides.
#[derive(Debug)]
pub struct Flow {
    id: u32,
    conn: Connection,
    control: Frames,
    flows: Flows,
    datagrams: mpsc::Receiver<Bytes>,
    join: Join,
    seq: u16,
}

impl Flow {
    /// Sends one packet, in parts when it is large. A packet that does not
    /// fit is dropped; an error means the connection is gone.
    pub fn send(&mut self, packet: &[u8]) -> anyhow::Result<()> {
        let seq = self.seq;
        self.seq = seq.wrapping_add(1);
        // Twice: the path's limit can shrink between the question and the send.
        for _ in 0..2 {
            let max = self.conn.max_datagram_size().context("the other side takes no datagrams")?;
            let Some(parts) = split(self.id, seq, packet, max) else {
                debug!("udp: flow {}: dropped a packet of {} bytes (datagrams of {max})", self.id, packet.len());
                return Ok(());
            };
            match self.conn.send_many_datagrams(&parts) {
                Ok(_) => return Ok(()),
                Err(SendDatagramError::TooLarge) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// The next packet from the other side. `None`: the flow is closed.
    /// Safe to use in `select!`.
    pub async fn recv(&mut self) -> Option<Bytes> {
        loop {
            let datagram = self.datagrams.recv().await?;
            if let Some(packet) = parse(&datagram).and_then(|(header, payload)| self.join.push(header, payload)) {
                return Some(packet);
            }
        }
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        // Not when the other side closed it.
        if self.flows.remove(self.id) {
            self.control.send(Control::Close { flow: self.id });
        }
    }
}

/// Ends when nothing was marked for `IDLE`.
struct Idle {
    after: Duration,
    last: Instant,
}

impl Idle {
    fn new(after: Duration) -> Self {
        Self { after, last: Instant::now() }
    }

    fn mark(&mut self) {
        self.last = Instant::now();
    }

    async fn over(&self) {
        tokio::time::sleep_until(self.last + self.after).await;
    }
}

/// Writes the control frames in order.
async fn write_control(mut send: SendStream, mut frames: mpsc::Receiver<Control>) {
    while let Some(frame) = frames.recv().await {
        if write_frame(&mut send, &frame).await.is_err() {
            return;
        }
    }
}

// The host.

/// Accepts et-udp/1 from members of the network.
#[derive(Debug, Clone)]
pub struct Handler(pub(crate) Arc<State>);

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let state = &self.0;
        let id = conn.remote_id();
        let Some(peer) = state.peer(&id) else {
            info!("udp: refused {}: not paired", id.fmt_short());
            conn.close(1u32.into(), b"not paired");
            return Ok(());
        };
        // A managed member reaches only managed machines (plans/003, D3).
        if !peer.reaches {
            info!("udp: refused {}: a managed member", id.fmt_short());
            conn.close(1u32.into(), b"managed");
            return Ok(());
        }
        let name = peer.name;
        info!("{name} ({}) connected for UDP", id.fmt_short());
        // For revokes.
        state.add_live(id, &name, &conn, peer.reaches);
        if let Err(e) = host(state, &conn).await {
            debug!("udp: {name}: {e:#}");
        }
        conn.close(0u32.into(), b"done");
        state.remove_live(id, &conn);
        info!("{name} disconnected (UDP)");
        Ok(())
    }
}

async fn host(state: &Arc<State>, conn: &Connection) -> anyhow::Result<()> {
    let (send, recv) = conn.accept_bi().await?;
    let (control, frames) = Frames::new(conn);
    let flows = Flows::default();
    tokio::select! {
        r = host_control(state, conn, &flows, &control, recv) => r,
        _ = write_control(send, frames) => Ok(()),
        _ = flows.route(conn) => Ok(()),
    }
}

/// Opens and closes flows as the client asks. Its tasks end with it.
async fn host_control(state: &Arc<State>, conn: &Connection, flows: &Flows, control: &Frames, mut recv: RecvStream) -> anyhow::Result<()> {
    let mut tasks = JoinSet::new();
    while let Some(frame) = read_frame_max::<Control>(&mut recv, MAX_CONTROL).await? {
        match frame {
            Control::Open { flow: id, host, port } => {
                // The member may have been revoked, or made managed, since the
                // connection began.
                if !state.peer(&conn.remote_id()).is_some_and(|peer| peer.reaches) {
                    bail!("not a member that may forward any more");
                }
                let refuse = |message: String| control.send(Control::Refused { flow: id, message });
                if flows.open() >= MAX_FLOWS {
                    refuse(format!("too many UDP flows ({MAX_FLOWS})"));
                    continue;
                }
                // The tasks of flows that are closed end at once: not one
                // more than the flows, however fast they open and close.
                while tasks.try_join_next().is_some() {}
                while tasks.len() >= MAX_FLOWS {
                    tasks.join_next().await;
                }
                let (tx, closed) = oneshot::channel();
                let Some(flow) = flows.add(conn, control, id, tx) else {
                    refuse(format!("flow {id} is already open"));
                    continue;
                };
                tasks.spawn(host_flow(state.clone(), flow, closed, host, port));
            }
            Control::Close { flow } => {
                flows.remove(flow);
            }
            Control::Opened { .. } | Control::Refused { .. } => bail!("a client may not send {frame:?}"),
        }
    }
    Ok(())
}

async fn host_flow(state: Arc<State>, mut flow: Flow, closed: oneshot::Receiver<Result<(), String>>, host: String, port: u16) {
    let id = flow.id;
    let rules = state.forward();
    let opened = tokio::select! {
        opened = open(&rules, &host, port) => opened,
        _ = closed => return,
    };
    let opened = opened.and_then(|socket| {
        let addr = socket.peer_addr()?.ip();
        forward::still_allowed(&state, Proto::Udp, &host, port, addr)?;
        Ok((addr, socket))
    });
    let (addr, socket) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            debug!("udp {host}:{port}: {e:#}");
            // `Refused` closes the flow; no `Close` after it.
            if flow.flows.remove(id) {
                flow.control.send(Control::Refused { flow: id, message: format!("{e:#}") });
            }
            return;
        }
    };
    flow.control.send(Control::Opened { flow: id });
    debug!("udp: {host}:{port} opened (flow {id})");
    let mut idle = Idle::new(state.udp_idle());
    let withdrawn = forward::withdrawn(&state, Proto::Udp, &host, port, addr);
    tokio::pin!(withdrawn);
    let mut buf = vec![0u8; PACKET];
    let why = loop {
        tokio::select! {
            packet = flow.recv() => {
                let Some(packet) = packet else { break "closed" };
                idle.mark();
                // An error here can be the answer to an earlier packet
                // (nobody listened then), and this one was not sent.
                if socket.send(&packet).await.is_err() {
                    let _ = socket.send(&packet).await;
                }
            }
            got = socket.recv(&mut buf) => match got {
                Ok(n) => {
                    idle.mark();
                    if flow.send(&buf[..n]).is_err() {
                        break "connection lost";
                    }
                }
                // Nobody listens there yet; the client may try again.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                Err(e) => {
                    debug!("udp {host}:{port}: {e}");
                    break "socket failed";
                }
            },
            _ = idle.over() => break "idle",
            _ = &mut withdrawn => break "no longer allowed",
        }
    };
    debug!("udp: {host}:{port} {why} (flow {id})");
}

/// A socket to `host:port`, if a rule allows it.
async fn open(rules: &[forward::Rule], host: &str, port: u16) -> anyhow::Result<UdpSocket> {
    let mut last = None;
    for addr in forward::targets(rules, Proto::Udp, host, port).await? {
        let any: SocketAddr = if addr.is_ipv4() { (Ipv4Addr::UNSPECIFIED, 0).into() } else { (Ipv6Addr::UNSPECIFIED, 0).into() };
        let connected = async {
            let socket = UdpSocket::bind(any).await?;
            socket.connect(addr).await?;
            std::io::Result::Ok(socket)
        };
        match connected.await {
            Ok(socket) => return Ok(socket),
            Err(e) => last = Some(format!("{addr}: {e}")),
        }
    }
    bail!("udp {host}:{port}: {}", last.unwrap_or_default())
}

// The client.

/// One et-udp/1 connection to a machine. Dropping it closes every flow.
#[derive(Debug)]
pub struct Client {
    conn: Connection,
    control: Frames,
    flows: Flows,
    next: AtomicU32,
}

impl Client {
    pub async fn connect(endpoint: &Endpoint, addr: impl Into<EndpointAddr>) -> anyhow::Result<Self> {
        let conn = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(addr, UDP_ALPN))
            .await
            .context("reach the machine for UDP: timed out")?
            .context("reach the machine for UDP (an etd without UDP forwarding?)")?;
        let (send, recv) = conn.open_bi().await?;
        let (control, frames) = Frames::new(&conn);
        let flows = Flows::default();
        // Ends with the connection.
        tokio::spawn({
            let (conn, flows) = (conn.clone(), flows.clone());
            async move {
                tokio::select! {
                    _ = client_control(&flows, recv) => {}
                    _ = write_control(send, frames) => {}
                    _ = flows.route(&conn) => {}
                }
                // Keep the other side's reason, if it closed the connection.
                if conn.close_reason().is_none() {
                    conn.close(0u32.into(), b"done");
                }
                flows.0.lock().unwrap().clear();
            }
        });
        Ok(Self { conn, control, flows, next: AtomicU32::new(1) })
    }

    /// Opens a flow to `host:port`, as the other machine sees it. The error
    /// says why that machine refused.
    pub async fn open(&self, host: &str, port: u16) -> anyhow::Result<Flow> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        // Dropped on any error below: that closes it on the host too.
        let flow = self.flows.add(&self.conn, &self.control, id, tx).context("flow number in use")?;
        self.control.send(Control::Open { flow: id, host: host.to_string(), port });
        tokio::select! {
            answer = tokio::time::timeout(OPEN_TIMEOUT, rx) => match answer {
                Ok(Ok(Ok(()))) => Ok(flow),
                Ok(Ok(Err(message))) => bail!(message),
                Ok(Err(_)) => bail!("closed before it opened"),
                Err(_) => bail!("udp {host}:{port}: no answer"),
            },
            e = self.conn.closed() => bail!("connection lost: {e}"),
        }
    }

    /// Waits until the connection is gone, and says why.
    pub async fn closed(&self) -> String {
        self.conn.closed().await.to_string()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"done");
    }
}

async fn client_control(flows: &Flows, mut recv: RecvStream) {
    while let Ok(Some(frame)) = read_frame_max::<Control>(&mut recv, MAX_CONTROL).await {
        match frame {
            Control::Opened { flow } => flows.answer(flow, Ok(())),
            Control::Refused { flow, message } => {
                flows.answer(flow, Err(message));
                flows.remove(flow);
            }
            Control::Close { flow } => {
                flows.remove(flow);
            }
            Control::Open { .. } => return,
        }
    }
}

/// One source address of a local socket.
#[derive(Debug)]
struct Source {
    /// To its flow's task ([`client_flow`]); closed when that ends.
    packets: mpsc::Sender<Bytes>,
    /// Set before that, if the host refused: until then its packets are
    /// dropped.
    refused: Arc<OnceLock<Instant>>,
}

impl Source {
    /// It has a flow (or waits for one), or was refused a moment ago.
    fn holds(&self) -> bool {
        !self.packets.is_closed() || self.refused.get().is_some_and(|until| Instant::now() < *until)
    }
}

/// Carries the packets of `socket` to `host:port` on the other machine, one
/// flow for each source address, and the replies back to that address. Runs
/// until the connection or the socket fails; dropping it closes its flows.
pub async fn listen(client: Arc<Client>, socket: UdpSocket, host: String, port: u16, idle: Duration) -> anyhow::Result<()> {
    let socket = Arc::new(socket);
    let mut sources: HashMap<SocketAddr, Source> = HashMap::new();
    let mut tasks = JoinSet::new();
    let mut buf = vec![0u8; PACKET];
    loop {
        let (n, from) = tokio::select! {
            got = socket.recv_from(&mut buf) => got.context("local UDP socket")?,
            why = client.closed() => bail!("connection lost: {why}"),
        };
        let packet = Bytes::copy_from_slice(&buf[..n]);
        if let Some(source) = sources.get(&from).filter(|s| s.holds()) {
            let _ = source.packets.try_send(packet);
            continue;
        }
        while tasks.try_join_next().is_some() {}
        sources.retain(|_, s| s.holds());
        if sources.len() >= MAX_FLOWS {
            debug!("udp {host}:{port}: dropped a packet from {from}: too many sources");
            continue;
        }
        let (tx, rx) = mpsc::channel(QUEUE);
        let _ = tx.try_send(packet);
        let refused = Arc::default();
        sources.insert(from, Source { packets: tx, refused: Arc::clone(&refused) });
        tasks.spawn(client_flow(client.clone(), socket.clone(), from, rx, refused, host.clone(), port, idle));
    }
}

/// One source address. Its packets wait in `packets` until the flow is open.
#[allow(clippy::too_many_arguments)]
async fn client_flow(
    client: Arc<Client>,
    socket: Arc<UdpSocket>,
    from: SocketAddr,
    mut packets: mpsc::Receiver<Bytes>,
    refused: Arc<OnceLock<Instant>>,
    host: String,
    port: u16,
    idle: Duration,
) {
    let mut flow = match client.open(&host, port).await {
        Ok(flow) => flow,
        Err(e) => {
            tracing::warn!("udp {host}:{port}: {e:#}");
            // The packets that wait go now, not after the pause.
            let _ = refused.set(Instant::now() + REFUSED_PAUSE);
            return;
        }
    };
    let mut idle = Idle::new(idle);
    loop {
        tokio::select! {
            packet = packets.recv() => {
                let Some(packet) = packet else { return };
                idle.mark();
                if flow.send(&packet).is_err() {
                    return;
                }
            }
            packet = flow.recv() => {
                let Some(packet) = packet else { return };
                idle.mark();
                let _ = socket.send_to(&packet, from).await;
            }
            _ = idle.over() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packets of a refused source are let go at once, and the host is
    /// asked again only after the pause.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_source_holds_no_packets() {
        use iroh::endpoint::presets;
        let asked = Arc::new(AtomicU32::new(0));
        let host = Endpoint::builder(presets::Minimal).alpns(vec![UDP_ALPN.to_vec()]).bind().await.unwrap();
        let port = host.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        let addr = EndpointAddr::new(host.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        tokio::spawn({
            let asked = asked.clone();
            async move {
                let conn = host.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                while let Ok(Some(frame)) = read_frame_max::<Control>(&mut recv, MAX_CONTROL).await {
                    if let Control::Open { flow, .. } = frame {
                        asked.fetch_add(1, Ordering::SeqCst);
                        write_frame(&mut send, &Control::Refused { flow, message: "no".into() }).await.unwrap();
                    }
                }
            }
        });
        let endpoint = Endpoint::builder(presets::Minimal).bind().await.unwrap();
        let client = Arc::new(Client::connect(&endpoint, addr).await.unwrap());
        let local = || async { UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap() };

        let source = local().await;
        let from = source.local_addr().unwrap();
        let (tx, rx) = mpsc::channel(QUEUE);
        for _ in 0..QUEUE {
            tx.try_send(Bytes::from_static(b"on")).unwrap();
        }
        let refused = Arc::default();
        let flow = client_flow(client.clone(), Arc::new(local().await), from, rx, Arc::clone(&refused), "a".into(), 9, IDLE);
        tokio::time::timeout(REFUSED_PAUSE / 2, flow).await.expect("the queue stays for the whole pause");
        let held = Source { packets: tx, refused };
        assert!(held.packets.is_closed() && held.holds(), "a refused source is known without its queue");

        asked.store(0, Ordering::SeqCst);
        let listener = local().await;
        let at = listener.local_addr().unwrap();
        let running = tokio::spawn(listen(client, listener, "127.0.0.1".into(), 9, IDLE));
        let start = Instant::now();
        while asked.load(Ordering::SeqCst) < 2 && start.elapsed() < REFUSED_PAUSE * 3 {
            source.send_to(b"on", at).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() >= REFUSED_PAUSE, "asked again after {:?}", start.elapsed());
        running.abort();
    }
}
