//! `RemoteHost::inbox`, `fetch_inbox` and `done` against an in-process etd
//! that keeps files for this device.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use et_link::{Link, LinkError, SendProgress};
use et_proto::{Response, ALPN};
use etd::config::Paths;
use etd::{local, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

struct Quiet;

impl SendProgress for Quiet {
    fn on_progress(&self, _: u64, _: u64) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_takes_what_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().join("etd"));
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    etd::network::ensure(&paths, endpoint.id(), "hub").unwrap();
    let state = server::State::new(paths.clone(), Default::default());
    let _router = server::serve(endpoint.clone(), state.clone());
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    let book = MemoryLookup::new();
    book.add_endpoint_info(addr.clone());

    let phone = Endpoint::builder(presets::Minimal).address_lookup(book).bind().await.unwrap();
    let link = Link::from_endpoint(phone);
    link.set_store_dir(dir.path().join("stores").display().to_string());
    let url = pair::create(&paths, addr, "hub".into(), et_proto::network::Kind::Device).unwrap().to_url().unwrap();
    let paired = link.pair(url, "iPhone".into()).await.unwrap();
    let host = link.connect(paired.endpoint_id, None).await.unwrap();
    assert_eq!(host.inbox().await.unwrap(), []);

    // A folder and a file of some size.
    let out = dir.path().join("out");
    std::fs::create_dir_all(out.join("logs")).unwrap();
    std::fs::write(out.join("logs/run.txt"), "ok\n").unwrap();
    std::fs::write(out.join("notes.md"), "# notes\n").unwrap();
    let clip = dir.path().join("clip.mov");
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    std::fs::write(&clip, &data).unwrap();
    let sent = [out.clone(), clip.clone()];
    let answer = local::send_files(&endpoint, &paths, state.connections(), &sent, "iPhone", None, &mut tokio::io::sink()).await.unwrap();
    assert_eq!(answer, Response::Delivered { paths: vec![], typed: false });
    // The agent goes on with its work.
    std::fs::remove_dir_all(&out).unwrap();
    std::fs::write(&clip, "the next one").unwrap();

    let list = host.inbox().await.unwrap();
    let item = |name: &str| list.iter().find(|i| i.name == name).unwrap_or_else(|| panic!("no {name}: {list:?}")).clone();
    let (folder, file) = (item("out"), item("clip.mov"));
    assert_eq!((list.len(), folder.is_dir, folder.size, folder.machine.as_str()), (2, true, 11, "hub"));
    assert_eq!((file.is_dir, file.size, file.hash.len()), (false, 3_000_000, 64));
    assert!(file.sent > 1_700_000_000);

    let into = dir.path().join("in").display().to_string();
    let local = std::path::PathBuf::from(host.fetch_inbox(folder.clone(), into.clone(), Arc::new(Quiet)).await.unwrap());
    assert!(local.ends_with("out") && std::fs::read_to_string(local.join("logs/run.txt")).unwrap() == "ok\n");
    let local = host.fetch_inbox(file.clone(), into.clone(), Arc::new(Quiet)).await.unwrap();
    assert!(std::fs::read(local).unwrap() == data, "not as it was sent");

    host.done(folder.hash.clone()).await.unwrap();
    assert_eq!(host.inbox().await.unwrap(), std::slice::from_ref(&file));
    host.done(file.hash.clone()).await.unwrap();
    assert_eq!(host.inbox().await.unwrap(), []);
    // Gone there, and not here yet: an error that says so, not a wait.
    link.set_store_dir(dir.path().join("other").display().to_string());
    let elsewhere = dir.path().join("in2").display().to_string();
    let late = host.fetch_inbox(et_link::InboxItem { hash: "00".repeat(32), ..file }, elsewhere, Arc::new(Quiet)).await;
    assert!(late.is_err(), "{late:?}");
    assert!(matches!(host.done("no hash".into()).await, Err(LinkError::Invalid { .. })));
}
