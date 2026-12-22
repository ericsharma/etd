//! `etd forward` end to end (docs/PLAN-udp-forward.md U3): the local
//! socket's `Forward` opens listeners on 127.0.0.1 that reach a TCP and a
//! UDP echo server on loopback of another machine of the network.
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use et_proto::network::Kind;
use et_proto::{ForwardPort, Request, Response, ALPN};
use etd::config::Paths;
use etd::{forward, local, network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket, UnixStream};

const SOON: Duration = Duration::from_secs(10);

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

struct Machine {
    endpoint: Endpoint,
    paths: Paths,
    _dir: tempfile::TempDir,
    _router: iroh::protocol::Router,
}

impl Machine {
    async fn start(name: &str, book: &MemoryLookup, rules: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let mut env: etd::tmux::Env = std::env::vars().filter(|(k, _)| k != "TMUX" && k != "TMUX_PANE").collect();
        env.insert("HOME".into(), dir.path().display().to_string());
        let state = server::State::new(paths.clone(), env);
        state.set_forward(forward::parse(rules).unwrap());
        let router = server::serve(endpoint.clone(), state);
        Self { endpoint, paths, _dir: dir, _router: router }
    }
}

/// A port nothing listens on now.
async fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap().local_addr().unwrap().port()
}

async fn tcp_echo() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = tcp.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    port
}

async fn udp_echo() -> u16 {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let _ = socket.send_to(&buf[..n], from).await;
        }
    });
    port
}

/// `etd forward` without the CLI: the request, then the first answer.
async fn forward(socket: &std::path::Path, to: &str, ports: Vec<ForwardPort>) -> (UnixStream, Response) {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    local::send(&mut stream, &Request::Forward { to: to.into(), ports }).await.unwrap();
    let reply = tokio::time::timeout(SOON, local::receive::<_, Response>(&mut stream)).await.unwrap().unwrap().unwrap();
    (stream, reply)
}

async fn next_log(stream: &mut UnixStream) -> String {
    match tokio::time::timeout(SOON, local::receive::<_, Response>(stream)).await.unwrap().unwrap() {
        Some(Response::ForwardLog(line)) => line,
        other => panic!("expected a log line, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn forward_reaches_tcp_and_udp_on_another_machine() {
    let (tcp_port, udp_port) = (tcp_echo().await, udp_echo().await);
    let rules = format!("127.0.0.1:{tcp_port},udp/127.0.0.1:{udp_port}");
    let book = MemoryLookup::new();
    let hub = Machine::start("hub", &book, "").await;
    let remote = Machine::start("test-remote", &book, &rules).await;
    let url = pair::invite_url(&hub.paths, &local_addr(&hub.endpoint), "hub", Kind::Machine).unwrap();
    network::join(&remote.endpoint, &remote.paths, &url, "test-remote").await.unwrap();

    let socket = local::socket_path(&hub.paths);
    let _local = local::spawn(hub.endpoint.clone(), hub.paths.clone(), Default::default());
    for _ in 0..50 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Other port numbers here: the echo servers have theirs on this host.
    let (tcp_here, udp_here) = (free_port().await, free_port().await);
    let ports =
        vec![ForwardPort { udp: false, local: tcp_here, port: tcp_port }, ForwardPort { udp: true, local: udp_here, port: udp_port }];
    let (stream, reply) = forward(&socket, "test-remote", ports.clone()).await;
    assert_eq!(reply, Response::Forwarding { ports });

    let mut tcp = tokio::time::timeout(SOON, TcpStream::connect((Ipv4Addr::LOCALHOST, tcp_here))).await.unwrap().unwrap();
    tcp.write_all(b"over etd").await.unwrap();
    let mut buf = [0u8; 8];
    tokio::time::timeout(SOON, tcp.read_exact(&mut buf)).await.unwrap().unwrap();
    assert_eq!(&buf, b"over etd");

    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    udp.connect((Ipv4Addr::LOCALHOST, udp_here)).await.unwrap();
    for len in [100, 3000] {
        let packet: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut got = vec![0u8; 4096];
        // The first packet waits for the flow to open; resend if it was lost.
        let n = loop {
            udp.send(&packet).await.unwrap();
            if let Ok(n) = tokio::time::timeout(Duration::from_secs(2), udp.recv(&mut got)).await {
                break n.unwrap();
            }
        };
        assert_eq!(&got[..n], &packet[..], "{len} bytes");
    }

    // The command stops: the listeners close.
    drop(stream);
    tokio::time::timeout(SOON, async {
        while TcpListener::bind((Ipv4Addr::LOCALHOST, tcp_here)).await.is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the TCP listener must close with the command");

    // A port the other machine does not let through: said at once.
    let closed = free_port().await;
    let ports = vec![ForwardPort { udp: false, local: free_port().await, port: closed }];
    let (mut stream, reply) = forward(&socket, "test-remote", ports).await;
    assert!(matches!(reply, Response::Forwarding { .. }), "{reply:?}");
    let line = next_log(&mut stream).await;
    assert!(line.contains("not allowed") && line.contains("etd expose"), "{line}");

    // A port in use here, and a name that is not a machine: errors.
    let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let ports = vec![ForwardPort { udp: false, local: busy.local_addr().unwrap().port(), port: tcp_port }];
    let (_, reply) = forward(&socket, "test-remote", ports).await;
    assert!(matches!(&reply, Response::Error(e) if e.contains("in use")), "{reply:?}");
    let (_, reply) = forward(&socket, "laptop", vec![ForwardPort { udp: false, local: free_port().await, port: 1 }]).await;
    assert!(matches!(&reply, Response::Error(e) if e.contains("not a machine")), "{reply:?}");
}
