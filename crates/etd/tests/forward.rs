//! LAN forwarding end to end (et-ios docs/PLAN-lan.md): a paired device asks
//! the daemon for a TCP connection; offline iroh endpoints on localhost and a
//! TCP echo server stand in for the phone and the LAN service.
use std::net::{Ipv4Addr, SocketAddr};

use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::{forward, pair, server};
use iroh::endpoint::{presets, Connection};
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use tokio::net::TcpListener;

/// A daemon with `rules`, and a paired device connected to it. Keep the
/// router: dropping it stops the daemon.
async fn daemon_and_phone(rules: &str) -> (tempfile::TempDir, Router, Endpoint, Connection) {
    let files = tempfile::tempdir().unwrap();
    let paths = Paths::at(files.path().into());
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    etd::network::ensure(&paths, endpoint.id(), "hub").unwrap();
    let env = std::env::vars().filter(|(k, _)| k != "TMUX" && k != "TMUX_PANE").collect();
    let state = server::State::new(paths.clone(), env);
    state.set_forward(forward::parse(rules).unwrap());
    state.set_lan_bookmarks(forward::parse_bookmarks("Echo=http://127.0.0.1/"));
    let router = server::serve(endpoint.clone(), state);

    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    let secret = pair::create(&paths, addr.clone(), "test".into(), et_proto::network::Kind::Device).unwrap().secret;
    let phone = Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).bind().await.unwrap();
    let conn = phone.connect(addr, ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Pair { secret, device_name: "phone".into() }).await.unwrap();
    send.finish().unwrap();
    let reply: Response = read_frame(&mut recv).await.unwrap().unwrap();
    assert!(matches!(reply, Response::Paired { .. }), "{reply:?}");
    (files, router, phone, conn)
}

/// A TCP server on 127.0.0.1 that echoes each connection.
async fn echo_server() -> u16 {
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

#[tokio::test(flavor = "multi_thread")]
async fn connect_forwards_only_what_is_listed() {
    let echo = echo_server().await;
    let other = echo_server().await;
    // An exact rule: loopback is allowed only this way.
    let (_files, _daemon, _phone, conn) = daemon_and_phone(&format!("127.0.0.1:{echo}")).await;

    // Listed: Connected, then bytes both ways.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Connect { host: "127.0.0.1".into(), port: echo }).await.unwrap();
    let reply: Response = read_frame(&mut recv).await.unwrap().unwrap();
    assert!(matches!(reply, Response::Connected), "{reply:?}");
    send.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
    let mut got = [0u8; 18];
    recv.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"GET / HTTP/1.0\r\n\r\n");
    send.finish().unwrap();
    let rest = recv.read_to_end(1024).await.unwrap();
    assert!(rest.is_empty(), "the echo ends when we finish: {rest:?}");

    // Another port on the same address: not listed, refused.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Connect { host: "127.0.0.1".into(), port: other }).await.unwrap();
    send.finish().unwrap();
    match read_frame::<Response>(&mut recv).await.unwrap().unwrap() {
        Response::Error(e) => assert!(e.contains("not allowed"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn connect_refuses_loopback_by_wildcard_and_when_off() {
    let echo = echo_server().await;
    let (_files, _daemon, _phone, conn) = daemon_and_phone("*:*,0.0.0.0/0:*").await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Connect { host: "localhost".into(), port: echo }).await.unwrap();
    send.finish().unwrap();
    match read_frame::<Response>(&mut recv).await.unwrap().unwrap() {
        Response::Error(e) => assert!(e.contains("not allowed"), "{e}"),
        other => panic!("a wildcard must not open loopback: {other:?}"),
    }

    let (_files, _daemon, _phone, conn) = daemon_and_phone("").await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Connect { host: "127.0.0.1".into(), port: echo }).await.unwrap();
    send.finish().unwrap();
    match read_frame::<Response>(&mut recv).await.unwrap().unwrap() {
        Response::Error(e) => assert!(e.contains("off"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn lan_bookmarks_reach_the_app() {
    let (_files, _daemon, _phone, conn) = daemon_and_phone("").await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::LanBookmarks).await.unwrap();
    send.finish().unwrap();
    match read_frame::<Response>(&mut recv).await.unwrap().unwrap() {
        Response::LanBookmarks(marks) => {
            assert_eq!(marks, vec![et_proto::LanBookmark { name: "Echo".into(), url: "http://127.0.0.1/".into() }])
        }
        other => panic!("{other:?}"),
    }
}

async fn connect(conn: &Connection, port: u16) -> Response {
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Connect { host: "127.0.0.1".into(), port }).await.unwrap();
    send.finish().unwrap();
    read_frame(&mut recv).await.unwrap().unwrap()
}

/// `etd expose` opens a port while the daemon runs, and `etd expose off`
/// closes it again: no restart (docs/PLAN-udp-forward.md U2).
#[tokio::test(flavor = "multi_thread")]
async fn expose_opens_and_closes_without_a_restart() {
    let echo = echo_server().await;
    let (files, _daemon, _phone, conn) = daemon_and_phone("").await;
    let paths = Paths::at(files.path().into());
    match connect(&conn, echo).await {
        Response::Error(e) => assert!(e.contains("off"), "{e}"),
        other => panic!("nothing is exposed yet: {other:?}"),
    }

    etd::expose::cli(&paths, &[&format!("127.0.0.1:{echo}")]).unwrap();
    let reply = connect(&conn, echo).await;
    assert!(matches!(reply, Response::Connected), "{reply:?}");

    etd::expose::cli(&paths, &["off"]).unwrap();
    match connect(&conn, echo).await {
        Response::Error(e) => assert!(e.contains("etd expose"), "{e}"),
        other => panic!("closed again: {other:?}"),
    }
}

/// A connection that is already open closes when its rule goes, and one that
/// a rule still allows goes on (docs/SECURITY.md).
#[tokio::test(flavor = "multi_thread")]
async fn expose_off_closes_what_is_open() {
    let soon = std::time::Duration::from_secs(10);
    let (exposed, listed) = (echo_server().await, echo_server().await);
    let (files, _daemon, _phone, conn) = daemon_and_phone(&format!("127.0.0.1:{listed}")).await;
    let paths = Paths::at(files.path().into());
    etd::expose::cli(&paths, &[&format!("127.0.0.1:{exposed}")]).unwrap();

    let mut streams = Vec::new();
    for port in [exposed, listed] {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_frame(&mut send, &Request::Connect { host: "127.0.0.1".into(), port }).await.unwrap();
        let reply: Response = read_frame(&mut recv).await.unwrap().unwrap();
        assert!(matches!(reply, Response::Connected), "{reply:?}");
        streams.push((send, recv));
    }
    let mut got = [0u8; 2];
    // Past the first check, both still work.
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    for (send, recv) in &mut streams {
        send.write_all(b"on").await.unwrap();
        tokio::time::timeout(soon, recv.read_exact(&mut got)).await.unwrap().unwrap();
        assert_eq!(&got, b"on");
    }

    etd::expose::cli(&paths, &["off"]).unwrap();
    let (_send, recv) = &mut streams[0];
    let end = tokio::time::timeout(soon, recv.read(&mut got)).await.expect("the open connection must close");
    assert!(matches!(end, Ok(None) | Err(_)), "{end:?}");

    let (send, recv) = &mut streams[1];
    send.write_all(b"on").await.unwrap();
    tokio::time::timeout(soon, recv.read_exact(&mut got)).await.unwrap().unwrap();
    assert_eq!(&got, b"on", "ETD_FORWARD still lists it");
}
