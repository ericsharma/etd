//! Saved paths (`etd::hints`) end to end: after a restart, a dial by id alone
//! reaches a peer with no address lookup but the saved file. That is what the
//! first dial after a deploy relies on while n0's lookup and the relays are down.
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use etd::hints::Hints;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

const ALPN: &[u8] = b"etd-hints-test";

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_paths_find_a_peer_by_id_alone() {
    let peer = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    let serving = peer.clone();
    tokio::spawn(async move {
        while let Some(incoming) = serving.accept().await {
            if let Ok(conn) = incoming.await {
                tokio::spawn(async move { conn.closed().await });
            }
        }
    });

    // Before the restart: a connection with the peer's address, recorded.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hints.json");
    let hints = Hints::load(file.clone());
    let before = Endpoint::builder(presets::Minimal).bind().await.unwrap();
    let conn = before.connect(local_addr(&peer), ALPN).await.unwrap();
    hints.record(&conn);
    conn.close(0u32.into(), b"restart");
    before.close().await;

    // After it: only the saved file knows where the peer is.
    let hints = Hints::load(file);
    assert_eq!(hints.count(), 1);
    let after = Endpoint::builder(presets::Minimal).address_lookup(hints.lookup()).bind().await.unwrap();
    let conn = tokio::time::timeout(Duration::from_secs(10), after.connect(EndpointAddr::new(peer.id()), ALPN))
        .await
        .expect("dial timed out")
        .expect("dial by id with saved paths");
    assert_eq!(conn.remote_id(), peer.id());

    // Without the file the same dial has nowhere to go.
    let blind = Endpoint::builder(presets::Minimal).bind().await.unwrap();
    let failed = tokio::time::timeout(Duration::from_secs(10), blind.connect(EndpointAddr::new(peer.id()), ALPN)).await;
    assert!(!matches!(failed, Ok(Ok(_))), "a dial by id alone must not reach the peer without saved paths");
}
