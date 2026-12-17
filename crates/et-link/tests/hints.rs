//! `Link::use_saved_paths`: after a relaunch, a connect by id alone reaches a
//! machine at the path saved before, with no other address lookup.
use std::net::Ipv4Addr;
use std::time::Duration;

use et_link::Link;
use et_proto::ALPN;
use iroh::endpoint::presets;
use iroh::Endpoint;

#[tokio::test(flavor = "multi_thread")]
async fn a_relaunched_app_finds_a_machine_by_its_saved_path() {
    let machine = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    let serving = machine.clone();
    tokio::spawn(async move {
        while let Some(incoming) = serving.accept().await {
            if let Ok(conn) = incoming.await {
                tokio::spawn(async move { conn.closed().await });
            }
        }
    });
    let port = machine.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();

    // What an earlier launch saved.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hints.json");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let saved = serde_json::json!({ "peers": { machine.id().to_string(): [
        { "addr": { "ip": format!("{}:{port}", Ipv4Addr::LOCALHOST) }, "at": now }
    ] } });
    std::fs::write(&file, serde_json::to_vec(&saved).unwrap()).unwrap();

    let app = Endpoint::builder(presets::Minimal).bind().await.unwrap();
    let link = Link::from_endpoint(app);
    link.use_saved_paths(file.display().to_string()).unwrap();
    let host = tokio::time::timeout(Duration::from_secs(10), link.connect(machine.id().to_string(), None))
        .await
        .expect("connect timed out")
        .expect("connect by id with the saved path");
    host.close();

    // Without saved paths the same connect has nowhere to go.
    let blind = Link::from_endpoint(Endpoint::builder(presets::Minimal).bind().await.unwrap());
    let failed = tokio::time::timeout(Duration::from_secs(10), blind.connect(machine.id().to_string(), None)).await;
    assert!(!matches!(failed, Ok(Ok(_))), "a connect by id alone must not reach the machine without saved paths");
}
