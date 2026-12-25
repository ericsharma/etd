//! UDP forwarding end to end (docs/PLAN-udp-forward.md): two iroh endpoints
//! on localhost, and a UDP echo server on the host's side.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::udp::{self, Client};
use etd::{forward, network, pair, server};
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr};
use tokio::net::UdpSocket;

const SOON: Duration = Duration::from_secs(10);

struct Host {
    _files: tempfile::TempDir,
    paths: Paths,
    state: Arc<server::State>,
    router: Router,
    addr: EndpointAddr,
}

/// A daemon that allows `rules`; its flows close after `idle`.
async fn host(rules: &str, idle: Duration) -> Host {
    let files = tempfile::tempdir().unwrap();
    let paths = Paths::at(files.path().into());
    let endpoint = Endpoint::builder(presets::Minimal).bind().await.unwrap();
    network::ensure(&paths, endpoint.id(), "hub").unwrap();
    let env = std::env::vars().filter(|(k, _)| k != "TMUX" && k != "TMUX_PANE").collect();
    let state = server::State::new(paths.clone(), env);
    state.set_forward(forward::parse(rules).unwrap());
    state.set_udp_idle(idle);
    let router = server::serve(endpoint.clone(), state.clone());
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    Host { _files: files, paths, state, router, addr }
}

/// An endpoint that is a member of the host's network.
async fn member(host: &Host) -> Endpoint {
    member_with(host, Endpoint::builder(presets::Minimal)).await
}

async fn member_with(host: &Host, endpoint: iroh::endpoint::Builder) -> Endpoint {
    let endpoint = endpoint.bind().await.unwrap();
    let secret = pair::create(&host.paths, host.addr.clone(), "test".into(), et_proto::network::Kind::Device).unwrap().secret;
    let conn = endpoint.connect(host.addr.clone(), ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Pair { secret, device_name: "laptop".into() }).await.unwrap();
    let reply: Response = read_frame(&mut recv).await.unwrap().unwrap();
    assert!(matches!(reply, Response::Paired { .. }), "{reply:?}");
    endpoint
}

async fn local_socket() -> UdpSocket {
    UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}

/// A UDP server on 127.0.0.1 that sends each packet back.
async fn echo_server() -> u16 {
    let socket = local_socket().await;
    let port = socket.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            let _ = socket.send_to(&buf[..n], from).await;
        }
    });
    port
}

fn packet(len: usize, salt: usize) -> Vec<u8> {
    (0..len).map(|i| ((i + salt) % 251) as u8).collect()
}

async fn refusal(client: &Client, port: u16) -> String {
    let flow = tokio::time::timeout(SOON, client.open("127.0.0.1", port)).await.unwrap();
    format!("{:#}", flow.expect_err("must be refused"))
}

#[tokio::test(flavor = "multi_thread")]
async fn packets_come_back_whole() {
    let echo = echo_server().await;
    let host = host(&format!("udp/127.0.0.1:{echo}"), udp::IDLE).await;
    let endpoint = member(&host).await;
    let client = Client::connect(&endpoint, host.addr.clone()).await.unwrap();
    let mut flow = client.open("127.0.0.1", echo).await.unwrap();
    // 3000: split into parts; 0: UDP allows an empty packet.
    for len in [100, 3000, 0, 1400, 9000] {
        let sent = packet(len, len);
        flow.send(&sent).unwrap();
        let got = tokio::time::timeout(SOON, flow.recv()).await.unwrap().unwrap();
        assert!(got == sent, "{len} bytes went out, {} came back", got.len());
    }
    // More than 15 parts: dropped, and the flow goes on.
    flow.send(&packet(60_000, 0)).unwrap();
    flow.send(b"after").unwrap();
    assert_eq!(tokio::time::timeout(SOON, flow.recv()).await.unwrap().unwrap(), &b"after"[..]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_socket_serves_each_source() {
    let echo = echo_server().await;
    let host = host(&format!("udp/127.0.0.1:{echo}"), udp::IDLE).await;
    let endpoint = member(&host).await;
    let client = Arc::new(Client::connect(&endpoint, host.addr.clone()).await.unwrap());
    let listener = local_socket().await;
    let at = listener.local_addr().unwrap();
    let running = tokio::spawn(udp::listen(client, listener, "127.0.0.1".into(), echo, udp::IDLE));

    let (a, b) = (local_socket().await, local_socket().await);
    let mut buf = vec![0u8; 64 * 1024];
    for round in 0..3 {
        // Both are on their way before either answer is read.
        a.send_to(&packet(100, round), at).await.unwrap();
        b.send_to(&packet(3000, round), at).await.unwrap();
        for (socket, sent) in [(&a, packet(100, round)), (&b, packet(3000, round))] {
            let (n, from) = tokio::time::timeout(SOON, socket.recv_from(&mut buf)).await.unwrap().unwrap();
            assert_eq!(from, at);
            assert!(buf[..n] == sent, "each source gets its own replies");
        }
    }

    // The host stops: the listener ends too.
    host.router.shutdown().await.unwrap();
    let ended = tokio::time::timeout(SOON, running).await.unwrap().unwrap();
    assert!(format!("{:#}", ended.unwrap_err()).contains("connection lost"));
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_without_a_udp_rule() {
    let echo = echo_server().await;
    // A TCP rule for the same port, and a wildcard, open nothing on loopback.
    for (rules, why) in [(String::new(), "off"), (format!("127.0.0.1:{echo}"), "not allowed"), ("udp/*:*".into(), "not allowed")] {
        let host = host(&rules, udp::IDLE).await;
        let endpoint = member(&host).await;
        let client = Client::connect(&endpoint, host.addr.clone()).await.unwrap();
        let e = refusal(&client, echo).await;
        assert!(e.contains(why), "{rules:?}: {e}");
        // `etd expose` opens it on the same connection.
        etd::expose::cli(&host.paths, &[&format!("udp/127.0.0.1:{echo}")]).unwrap();
        client.open("127.0.0.1", echo).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_flow_closes() {
    let echo = echo_server().await;
    let idle = Duration::from_secs(1);
    let host = host(&format!("udp/127.0.0.1:{echo}"), idle).await;
    let endpoint = member(&host).await;
    let client = Client::connect(&endpoint, host.addr.clone()).await.unwrap();
    let mut flow = client.open("127.0.0.1", echo).await.unwrap();
    // Packets keep it open past the idle time.
    let start = Instant::now();
    while start.elapsed() < idle * 2 {
        flow.send(b"on").unwrap();
        assert_eq!(tokio::time::timeout(SOON, flow.recv()).await.unwrap().unwrap(), &b"on"[..]);
        tokio::time::sleep(idle / 5).await;
    }
    // Then nothing: the host closes it and says so.
    assert!(tokio::time::timeout(SOON, flow.recv()).await.unwrap().is_none());
    // The connection still takes new flows.
    client.open("127.0.0.1", echo).await.unwrap();
}

/// `etd expose off` closes an open flow, also a busy one; a flow that
/// `ETD_FORWARD` allows goes on.
#[tokio::test(flavor = "multi_thread")]
async fn expose_off_closes_an_open_flow() {
    let (exposed, listed) = (echo_server().await, echo_server().await);
    let host = host(&format!("udp/127.0.0.1:{listed}"), udp::IDLE).await;
    etd::expose::cli(&host.paths, &[&format!("udp/127.0.0.1:{exposed}")]).unwrap();
    let endpoint = member(&host).await;
    let client = Client::connect(&endpoint, host.addr.clone()).await.unwrap();
    let mut flow = client.open("127.0.0.1", exposed).await.unwrap();
    let mut other = client.open("127.0.0.1", listed).await.unwrap();
    // Past the first check, both still work.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for flow in [&mut flow, &mut other] {
        flow.send(b"on").unwrap();
        assert_eq!(tokio::time::timeout(SOON, flow.recv()).await.unwrap().unwrap(), &b"on"[..]);
    }

    etd::expose::cli(&host.paths, &["off"]).unwrap();
    // Its packets go round until the host closes it.
    flow.send(b"on").unwrap();
    let closed = async {
        while flow.recv().await.is_some() {
            flow.send(b"on").unwrap();
        }
    };
    let goes_on = async {
        other.send(b"on").unwrap();
        assert_eq!(other.recv().await.unwrap(), &b"on"[..]);
    };
    tokio::time::timeout(SOON, async { tokio::join!(closed, goes_on) }).await.expect("the open flow must close");
    other.send(b"still").unwrap();
    assert_eq!(tokio::time::timeout(SOON, other.recv()).await.unwrap().unwrap(), &b"still"[..]);
    assert!(refusal(&client, exposed).await.contains("not allowed"));
}

#[tokio::test(flavor = "multi_thread")]
async fn members_only_and_a_revoke_closes_it() {
    let echo = echo_server().await;
    let host = host(&format!("udp/127.0.0.1:{echo}"), udp::IDLE).await;
    let stranger = Endpoint::builder(presets::Minimal).bind().await.unwrap();
    // The refusal comes after the handshake.
    if let Ok(client) = Client::connect(&stranger, host.addr.clone()).await {
        let e = refusal(&client, echo).await;
        assert!(e.contains("not paired") || e.contains("closed"), "{e}");
    }

    let endpoint = member(&host).await;
    let client = Client::connect(&endpoint, host.addr.clone()).await.unwrap();
    let mut flow = client.open("127.0.0.1", echo).await.unwrap();
    let watcher = tokio::spawn(server::watch(host.router.endpoint().clone(), host.state.clone(), String::new()));
    network::revoke(&host.paths, host.addr.id, "laptop").unwrap();
    assert!(tokio::time::timeout(SOON, flow.recv()).await.unwrap().is_none());
    let why = tokio::time::timeout(SOON, client.closed()).await.unwrap();
    assert!(why.contains("revoked"), "{why}");
    watcher.abort();
}

/// A member that asks for flows and never reads the answers does not fill
/// the host's memory: its connection closes.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_that_reads_no_answers_is_closed() {
    use et_proto::udp::{Control, UDP_ALPN};
    let host = host("", udp::IDLE).await;
    // The stream itself holds little.
    let config = iroh::endpoint::QuicTransportConfig::builder().stream_receive_window(16_384u32.into()).build();
    let endpoint = member_with(&host, Endpoint::builder(presets::Minimal).transport_config(config)).await;
    let conn = endpoint.connect(host.addr.clone(), UDP_ALPN).await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    let many = async {
        let mut frames = Vec::new();
        for flow in 0..100 {
            frames.extend(et_proto::encode(&Control::Open { flow, host: "127.0.0.1".into(), port: 1 }).unwrap());
        }
        for _ in 0..200 {
            if send.write_all(&frames).await.is_err() {
                break;
            }
        }
        conn.closed().await
    };
    let why = tokio::time::timeout(Duration::from_secs(30), many).await.expect("the host keeps all its answers");
    assert!(format!("{why}").contains("not read"), "{why}");
}

/// The flows that were just closed do not count.
#[tokio::test(flavor = "multi_thread")]
async fn a_flow_opens_right_after_the_most_were_closed() {
    let echo = echo_server().await;
    let host = host(&format!("udp/127.0.0.1:{echo}"), udp::IDLE).await;
    let endpoint = member(&host).await;
    let client = Client::connect(&endpoint, host.addr.clone()).await.unwrap();
    for round in 0..2 {
        let mut flows = Vec::new();
        for _ in 0..udp::MAX_FLOWS {
            flows.push(client.open("127.0.0.1", echo).await.unwrap());
        }
        assert!(refusal(&client, echo).await.contains("too many"));
        drop(flows);
        if let Err(e) = client.open("127.0.0.1", echo).await {
            panic!("round {round}: {e:#}");
        }
    }
}
