//! The app's Board requests through a machine that does not keep the Board
//! (Board #235): et-link signs them, so the Board's machine knows the owner's
//! app from an agent on the machine between. Offline endpoints on localhost.
use std::net::{Ipv4Addr, SocketAddr};

use et_link::Link;
use et_proto::board::{Board, Reply};
use et_proto::network::Kind;
use et_proto::ALPN;
use etd::config::Paths;
use etd::{network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, SecretKey};

struct Machine {
    endpoint: Endpoint,
    paths: Paths,
    addr: EndpointAddr,
    _files: tempfile::TempDir,
    _router: Router,
}

/// A machine with its etd; the hub is the archive, so it keeps the Board.
async fn machine(name: &str, book: &MemoryLookup) -> Machine {
    let files = tempfile::tempdir().unwrap();
    let paths = Paths::at(files.path().into());
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    book.add_endpoint_info(addr.clone());
    network::ensure(&paths, endpoint.id(), name).unwrap();
    let status = paths.logbook_status();
    std::fs::create_dir_all(status.parent().unwrap()).unwrap();
    std::fs::write(status, r#"{"archives":["hub"]}"#).unwrap();
    let env = [("HOME".to_string(), files.path().display().to_string())].into_iter().collect();
    let router = server::serve(endpoint.clone(), server::State::new(paths.clone(), env));
    Machine { endpoint, paths, addr, _files: files, _router: router }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_is_the_owner_through_any_machine() {
    let book = MemoryLookup::new();
    let (hub, laptop) = (machine("hub", &book).await, machine("laptop", &book).await);
    // The phone first, so the laptop's network document has it too.
    let phone = SecretKey::generate();
    network::admit(&hub.paths, hub.endpoint.id(), phone.public(), "phone", Kind::Device).unwrap();
    let invite = pair::invite_url(&hub.paths, &hub.addr, "hub", Kind::Machine).unwrap();
    network::join(&laptop.endpoint, &laptop.paths, &invite, "laptop").await.unwrap();

    let link = Link::from_endpoint(Endpoint::builder(presets::Minimal).secret_key(phone).address_lookup(book).bind().await.unwrap());
    for (machine, on) in [(&laptop, true), (&hub, false)] {
        let host = link.connect(machine.endpoint.id().to_string(), None).await.unwrap();
        let set = format!(r#"{{"by":{{"kind":"you"}},"op":{{"op":"autopilot_set","on":{on}}}}}"#);
        let reply = host.board(set).await.unwrap();
        assert!(matches!(serde_json::from_str(&reply), Ok(Reply::Autopilot { on: now, .. }) if now == on), "{reply}");
        let board: Board = serde_json::from_slice(&std::fs::read(hub.paths.board()).unwrap()).unwrap();
        assert!(board.confirms.is_empty() && board.autopilot.on == on, "made at once, no Confirm");
    }
    assert!(!laptop.paths.board().exists());
}
