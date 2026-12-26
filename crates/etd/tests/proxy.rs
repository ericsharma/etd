//! `etd proxy` end to end: a laptop's browser asks the laptop's etd proxy for
//! a LAN page; the proxy opens it through the hub's `Connect`. Offline iroh
//! endpoints on localhost; a tiny HTTP server stands in for Seerr.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use et_proto::ALPN;
use etd::config::Paths;
use etd::{forward, pair, proxy, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

/// Answers every request with the path it was asked for.
async fn web_server() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && tcp.read(&mut b).await.unwrap_or(0) == 1 {
                    head.push(b[0]);
                }
                let line = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string();
                let path = line.split(' ').nth(1).unwrap_or("?").to_string();
                let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{path}", path.len());
                let _ = tcp.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

/// Sends `request` to the proxy and reads until it closes.
async fn ask(proxy: SocketAddr, request: &str) -> String {
    let mut tcp = TcpStream::connect(proxy).await.unwrap();
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    tcp.read_to_end(&mut out).await.unwrap();
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_reaches_a_lan_page_through_the_proxy() {
    let web = web_server().await;
    let book = MemoryLookup::new();
    let env = |home: &std::path::Path| [("HOME".to_string(), home.display().to_string())].into_iter().collect();

    // The hub forwards to the web server (an exact rule: it is on loopback).
    let (hub_home, hub_files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let hub_paths = Paths::at(hub_files.path().into());
    let hub = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&hub));
    etd::network::ensure(&hub_paths, hub.id(), "hub").unwrap();
    let hub_state = server::State::new(hub_paths.clone(), env(hub_home.path()));
    hub_state.set_forward(forward::parse(&format!("127.0.0.1:{web}")).unwrap());
    let _hub_router = server::serve(hub.clone(), hub_state);

    // The laptop joins the hub's network and runs the proxy.
    let (laptop_home, laptop_files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let laptop_paths = Paths::at(laptop_files.path().into());
    let laptop = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&laptop));
    let invite = pair::invite_url(&hub_paths, &local_addr(&hub), "hub", et_proto::network::Kind::Machine).unwrap();
    etd::network::join(&laptop, &laptop_paths, &invite, "laptop").await.unwrap();
    let laptop_state = server::State::new(laptop_paths.clone(), env(laptop_home.path()));
    let _laptop_router = server::serve(laptop.clone(), laptop_state.clone());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let at = listener.local_addr().unwrap();
    // As another user of the laptop asks: with the password only.
    let p = proxy::Proxy::new(&at.to_string(), "hub", "", &laptop_paths).unwrap().own_user(|_, _| false);
    tokio::spawn(proxy::serve(Arc::new(p), laptop_state.clone(), listener));
    let password = std::fs::read_to_string(laptop_paths.proxy_password()).unwrap();
    let auth = format!("Proxy-Authorization: Basic {}\r\n", data_encoding::BASE64.encode(format!("etd:{}", password.trim()).as_bytes()));

    // The auto-config file needs no password.
    let pac = ask(at, "GET /proxy.pac HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(pac.contains("FindProxyForURL") && pac.contains(".local"), "{pac}");

    // No password: 407.
    let no = ask(at, &format!("GET http://127.0.0.1:{web}/a HTTP/1.1\r\nHost: x\r\n\r\n")).await;
    assert!(no.starts_with("HTTP/1.1 407"), "{no}");

    // Plain http: the request reaches the LAN server with its path only.
    let got = ask(at, &format!("GET http://127.0.0.1:{web}/hello?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}\r\n")).await;
    assert!(got.starts_with("HTTP/1.1 200") && got.ends_with("/hello?x=1"), "{got}");

    // A query without a path, and the scheme of the password in small letters.
    let small = auth.replace("Basic", "basic");
    let got = ask(at, &format!("GET http://127.0.0.1:{web}?x=1 HTTP/1.1\r\nHost: x\r\n{small}\r\n")).await;
    assert!(got.starts_with("HTTP/1.1 200") && got.ends_with("/?x=1"), "{got}");
    // A line hidden in the request, and a host behind another's name.
    for bad in [
        format!("GET http://127.0.0.1:{web}/a HTTP/1.1\r\nX: 1\nY: 2\r\n{auth}\r\n"),
        format!("GET http://seerr.local:80@127.0.0.1:{web}/ HTTP/1.1\r\n{auth}\r\n"),
    ] {
        let refused = ask(at, &bad).await;
        assert!(refused.starts_with("HTTP/1.1 400"), "{bad:?}: {refused}");
    }

    // CONNECT (what https uses): a tunnel, then anything through it.
    let mut tcp = TcpStream::connect(at).await.unwrap();
    tcp.write_all(format!("CONNECT 127.0.0.1:{web} HTTP/1.1\r\n{auth}\r\n").as_bytes()).await.unwrap();
    let mut ok = [0u8; 39];
    tcp.read_exact(&mut ok).await.unwrap();
    assert_eq!(&ok, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    tcp.write_all(b"GET /tunnel HTTP/1.1\r\n\r\n").await.unwrap();
    let mut out = Vec::new();
    tcp.read_to_end(&mut out).await.unwrap();
    assert!(String::from_utf8_lossy(&out).ends_with("/tunnel"));

    // A target the hub does not allow: 502 with its reason.
    let refused = ask(at, &format!("GET http://127.0.0.1:{}/ HTTP/1.1\r\nHost: x\r\n{auth}\r\n", web + 1)).await;
    assert!(refused.starts_with("HTTP/1.1 502") && refused.contains("not allowed"), "{refused}");

    // Away: a `.local` name this machine does not resolve goes through the
    // hub, so it needs the password.
    let away = ask(at, "GET http://etd-test-nowhere.local/ HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert!(away.starts_with("HTTP/1.1 407"), "{away}");

    // The laptop's own user (this test's) needs no password, also away.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mine = listener.local_addr().unwrap();
    let p = proxy::Proxy::new(&mine.to_string(), "hub", "", &laptop_paths).unwrap();
    tokio::spawn(proxy::serve(Arc::new(p), laptop_state.clone(), listener));
    let got = ask(mine, &format!("GET http://127.0.0.1:{web}/mine HTTP/1.1\r\nHost: x\r\n\r\n")).await;
    assert!(got.starts_with("HTTP/1.1 200") && got.ends_with("/mine"), "{got}");

    // At home: a LAN name this machine resolves itself opens directly, with
    // no password, even a server the hub would refuse (it allows only `web`).
    // `localhost` stands in for `.local`, which needs mDNS.
    let other = web_server().await;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let home = listener.local_addr().unwrap();
    let p = proxy::Proxy::new(&home.to_string(), "hub", "", &laptop_paths).unwrap().direct_suffix("localhost");
    tokio::spawn(proxy::serve(Arc::new(p), laptop_state, listener));
    let got = ask(home, &format!("GET http://localhost:{other}/home?x=1 HTTP/1.1\r\nHost: localhost\r\n\r\n")).await;
    assert!(got.starts_with("HTTP/1.1 200") && got.ends_with("/home?x=1"), "{got}");
    let mut tcp = TcpStream::connect(home).await.unwrap();
    tcp.write_all(format!("CONNECT localhost:{other} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
    tcp.read_exact(&mut ok).await.unwrap();
    assert_eq!(&ok, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    tcp.write_all(b"GET /home-tunnel HTTP/1.1\r\n\r\n").await.unwrap();
    let mut out = Vec::new();
    tcp.read_to_end(&mut out).await.unwrap();
    assert!(String::from_utf8_lossy(&out).ends_with("/home-tunnel"));
}
