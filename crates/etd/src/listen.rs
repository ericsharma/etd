//! `etd forward <machine> <preset|ports>…` (docs/PLAN-udp-forward.md §4.3):
//! listeners on `127.0.0.1` here, while the command runs, that carry each
//! port to loopback of another machine. TCP goes as `Connect` on the shared
//! connection; UDP as flows of one et-udp/1 connection. The other machine
//! allows the ports with `etd expose`.
//!
//! Every user of this machine can reach a loopback port: while the command
//! runs, they can use the forward too.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{bail, Context};
use et_proto::{ForwardPort, Response};
use iroh::endpoint::{RecvStream, SendStream};
use iroh::{Endpoint, EndpointId};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream, UdpSocket, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::config::Paths;
use crate::forward::{self, Proto};
use crate::local::{self, Connections};
use crate::{network, udp};

/// The other machine's side: its loopback, as `etd expose`'s presets name it.
const TARGET: &str = "127.0.0.1";

/// More would be a range typed by mistake (`tcp:1-65535`).
const MAX_PORTS: usize = 64;

/// The ports for `etd forward`'s words: a preset of `etd expose`, or
/// `tcp:<ports>` / `udp:<ports>`. Ports separated by commas; a range
/// `a-b`; `local=remote` listens on another port here (`tcp:8080=80`).
pub fn ports(words: &[&str]) -> anyhow::Result<Vec<ForwardPort>> {
    let mut out = Vec::new();
    for word in words {
        if let Some((_, text)) = crate::expose::PRESETS.iter().find(|(name, _)| name == word) {
            for rule in forward::parse(text)? {
                let range = rule.ports();
                add(&mut out, rule.proto() == Proto::Udp, *range.start(), *range.start(), *range.end())?;
            }
            continue;
        }
        let (udp, list) = match word.split_once(':') {
            Some(("tcp", list)) => (false, list),
            Some(("udp", list)) => (true, list),
            _ => bail!("{word}: expected a preset ({}), tcp:<ports> or udp:<ports>", preset_names()),
        };
        for item in list.split(',').filter(|i| !i.is_empty()) {
            let (local, remote) = item.split_once('=').unwrap_or(("", item));
            let (from, to) = remote.split_once('-').unwrap_or((remote, remote));
            let number = |text: &str| text.parse::<u16>().ok().filter(|p| *p != 0).with_context(|| format!("{word}: bad port {item}"));
            let (from, to) = (number(from)?, number(to)?);
            let local = if local.is_empty() { from } else { number(local)? };
            if to < from || u32::from(local) + u32::from(to - from) > u32::from(u16::MAX) {
                bail!("{word}: bad range {item}");
            }
            add(&mut out, udp, local, from, to)?;
        }
    }
    if out.is_empty() {
        bail!("no ports to forward");
    }
    Ok(out)
}

/// `remote_from..=remote_to`, listened for from `local` on.
fn add(out: &mut Vec<ForwardPort>, udp: bool, local: u16, remote_from: u16, remote_to: u16) -> anyhow::Result<()> {
    for (i, port) in (remote_from..=remote_to).enumerate() {
        let local = local + i as u16;
        if out.iter().any(|p| p.udp == udp && p.local == local) {
            continue;
        }
        if out.len() == MAX_PORTS {
            bail!("more than {MAX_PORTS} ports");
        }
        out.push(ForwardPort { udp, local, port });
    }
    Ok(())
}

fn preset_names() -> String {
    crate::expose::PRESETS.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ")
}

/// `tcp 47984, 47989; udp 47998-48000`, with `local=remote` where they differ.
pub fn describe(ports: &[ForwardPort]) -> String {
    let mut parts = Vec::new();
    for (udp, word) in [(false, "tcp"), (true, "udp")] {
        let mut list: Vec<ForwardPort> = ports.iter().filter(|p| p.udp == udp).copied().collect();
        list.sort_by_key(|p| p.local);
        let mut runs: Vec<(ForwardPort, ForwardPort)> = Vec::new();
        for p in list {
            match runs.last_mut() {
                Some((_, last)) if p.local == last.local + 1 && p.port == last.port + 1 => *last = p,
                _ => runs.push((p, p)),
            }
        }
        let one = |p: ForwardPort| if p.local == p.port { p.port.to_string() } else { format!("{}={}", p.local, p.port) };
        let runs: Vec<String> = runs.into_iter().map(|(a, b)| if a == b { one(a) } else { format!("{}-{}", one(a), one(b)) }).collect();
        if !runs.is_empty() {
            parts.push(format!("{word} {}", runs.join(", ")));
        }
    }
    parts.join("; ")
}

type Listeners = (Vec<(ForwardPort, TcpListener)>, Vec<(ForwardPort, UdpSocket)>);

/// Serves one `Forward` on the local socket: until the command stops (its
/// side of the stream closes) or the other machine's connection is gone.
pub async fn serve(
    mut stream: UnixStream,
    endpoint: &Endpoint,
    paths: &Paths,
    connections: &Arc<Connections>,
    to: &str,
    ports: Vec<ForwardPort>,
) -> anyhow::Result<()> {
    let opened = async {
        let id = local::machine(paths, endpoint.id(), to)?;
        let (tcp, udps) = bind(&ports).await?;
        let client = match udps.is_empty() {
            true => None,
            false => Some(Arc::new(udp::Client::connect(endpoint, network::addr_of(paths, id)).await.with_context(|| to.to_string())?)),
        };
        anyhow::Ok((id, tcp, udps, client))
    };
    let (id, tcp, udps, client) = match opened.await {
        Ok(opened) => opened,
        Err(e) => return local::send(&mut stream, &Response::Error(format!("{e:#}"))).await,
    };
    local::send(&mut stream, &Response::Forwarding { ports: ports.clone() }).await?;

    let (log, mut lines) = mpsc::unbounded_channel::<String>();
    let mut listeners = JoinSet::new();
    for (p, listener) in tcp {
        let (endpoint, connections, to, log) = (endpoint.clone(), connections.clone(), to.to_string(), log.clone());
        listeners.spawn(accept(listener, p, endpoint, connections, id, to, log));
    }
    if let Some(client) = &client {
        for (p, socket) in udps {
            listeners.spawn(udp::listen(client.clone(), socket, TARGET.into(), p.port, udp::IDLE));
        }
    }
    let check = tokio::spawn(check(endpoint.clone(), connections.clone(), client.clone(), id, to.to_string(), ports, log));

    let (mut rx, mut tx) = stream.into_split();
    let mut buf = [0u8; 64];
    loop {
        tokio::select! {
            // The command sends nothing after its request: this is its end.
            n = rx.read(&mut buf) => if matches!(n, Ok(0) | Err(_)) { break },
            Some(line) = lines.recv() => if local::send(&mut tx, &Response::ForwardLog(line)).await.is_err() { break },
            Some(ended) = listeners.join_next() => {
                let why = match ended {
                    Ok(Err(e)) => format!("{e:#}"),
                    Ok(Ok(())) => "a listener stopped".into(),
                    Err(e) => e.to_string(),
                };
                let _ = local::send(&mut tx, &Response::Error(format!("{to}: {why}"))).await;
                break;
            }
        }
    }
    check.abort();
    listeners.abort_all();
    Ok(())
}

/// The listeners on `127.0.0.1`. A port in use fails the whole forward.
async fn bind(ports: &[ForwardPort]) -> anyhow::Result<Listeners> {
    let (mut tcp, mut udps) = (Vec::new(), Vec::new());
    for p in ports {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, p.local));
        let in_use = || {
            format!(
                "{} port {} on 127.0.0.1 here (in use? a Sunshine on this machine has the same ports)",
                if p.udp { "udp" } else { "tcp" },
                p.local
            )
        };
        match p.udp {
            true => udps.push((*p, UdpSocket::bind(addr).await.with_context(in_use)?)),
            false => tcp.push((*p, TcpListener::bind(addr).await.with_context(in_use)?)),
        }
    }
    Ok((tcp, udps))
}

/// Connections to one port that are open at one time. The next one waits in
/// the listener's queue until one of them closes.
const MOST: usize = 256;

/// Returns when fewer than `most` of `open` still run.
async fn room(open: &mut JoinSet<()>, most: usize) {
    while open.try_join_next().is_some() {}
    while open.len() >= most {
        open.join_next().await;
    }
}

/// Each connection to `listener` becomes a `Connect` on the other machine.
/// Aborting this closes them all.
async fn accept(
    listener: TcpListener,
    p: ForwardPort,
    endpoint: Endpoint,
    connections: Arc<Connections>,
    id: EndpointId,
    to: String,
    log: mpsc::UnboundedSender<String>,
) -> anyhow::Result<()> {
    let mut open = JoinSet::new();
    loop {
        room(&mut open, MOST).await;
        let (tcp, _) = local::accepted("forward", || listener.accept()).await;
        let (endpoint, connections, to, log) = (endpoint.clone(), connections.clone(), to.clone(), log.clone());
        open.spawn(async move { carry(tcp, p, &endpoint, &connections, id, &to, &log).await });
    }
}

async fn carry(
    tcp: TcpStream,
    p: ForwardPort,
    endpoint: &Endpoint,
    connections: &Connections,
    id: EndpointId,
    to: &str,
    log: &mpsc::UnboundedSender<String>,
) {
    match connect(endpoint, connections, id, p.port).await {
        Ok((send, recv)) => forward::pump(tcp, send, recv, &format!("{to} tcp {}", p.port)).await,
        Err(e) => {
            let _ = log.send(format!("tcp {}: {to}: {e:#}", p.port));
        }
    }
}

async fn connect(endpoint: &Endpoint, connections: &Connections, id: EndpointId, port: u16) -> anyhow::Result<(SendStream, RecvStream)> {
    let conn = connections.to(endpoint, id).await?;
    forward::open_on(&conn, TARGET, port).await
}

/// Says at the start whether the other machine lets the ports through: one
/// TCP and one UDP port, opened and closed again.
async fn check(
    endpoint: Endpoint,
    connections: Arc<Connections>,
    client: Option<Arc<udp::Client>>,
    id: EndpointId,
    to: String,
    ports: Vec<ForwardPort>,
    log: mpsc::UnboundedSender<String>,
) {
    let hint = format!("(on {to}: `etd expose` shows what it lets through)");
    if let Some(p) = ports.iter().find(|p| !p.udp) {
        if let Err(e) = connect(&endpoint, &connections, id, p.port).await {
            let _ = log.send(format!("tcp {}: {to}: {e:#} {hint}", p.port));
        }
    }
    if let (Some(client), Some(p)) = (client, ports.iter().find(|p| p.udp)) {
        if let Err(e) = client.open(TARGET, p.port).await {
            let _ = log.send(format!("udp {}: {to}: {e:#} {hint}", p.port));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn port(udp: bool, local: u16, port: u16) -> ForwardPort {
        ForwardPort { udp, local, port }
    }

    #[tokio::test]
    async fn a_port_with_many_connections_waits_for_one_to_close() {
        let mut open = JoinSet::new();
        let (close, closed) = tokio::sync::oneshot::channel::<()>();
        open.spawn(async move { drop(closed.await) });
        open.spawn(std::future::pending());
        room(&mut open, 3).await;
        assert!(tokio::time::timeout(Duration::from_millis(50), room(&mut open, 2)).await.is_err(), "full");
        close.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), room(&mut open, 2)).await.expect("one closed");
        assert_eq!(open.len(), 1);
    }

    #[test]
    fn sunshine_preset_ports() {
        let ports = ports(&["sunshine"]).unwrap();
        assert_eq!(describe(&ports), "tcp 47984, 47989-47990, 48010; udp 47998-48000, 48002, 48010");
        assert!(ports.iter().all(|p| p.local == p.port));
        assert_eq!(ports.len(), 9);
    }

    #[test]
    fn ports_ranges_and_local_numbers() {
        let ports = ports(&["tcp:80,8000-8001", "udp:9", "tcp:8080=80", "udp:5000=60-61"]).unwrap();
        assert_eq!(
            ports,
            vec![
                port(false, 80, 80),
                port(false, 8000, 8000),
                port(false, 8001, 8001),
                port(true, 9, 9),
                port(false, 8080, 80),
                port(true, 5000, 60),
                port(true, 5001, 61)
            ]
        );
        assert_eq!(describe(&ports), "tcp 80, 8000-8001, 8080=80; udp 9, 5000=60-5001=61");
    }

    #[test]
    fn bad_words() {
        for bad in ["nope", "tcp:", "tcp:0", "tcp:9-8", "tcp:x", "udp:65535=1-2", "tcp:1-100", "http:80"] {
            assert!(ports(&[bad]).is_err(), "{bad} must fail");
        }
        assert!(ports(&["tcp:80", "tcp:80"]).unwrap().len() == 1, "the same port once");
    }
}
