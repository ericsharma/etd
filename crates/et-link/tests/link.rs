//! et-link against an in-process etd, on offline localhost endpoints.
//! No tmux here: only pairing, exec, upload, and connection errors.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use et_link::{Link, LinkError, SendProgress};
use et_proto::ALPN;
use etd::config::Paths;
use etd::{pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, SecretKey};

#[derive(Default)]
struct Seen(Mutex<Vec<(u64, u64)>>);

impl SendProgress for Seen {
    fn on_progress(&self, done: u64, total: u64) {
        self.0.lock().unwrap().push((done, total));
    }
}

async fn phone() -> std::sync::Arc<Link> {
    let endpoint = Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).bind().await.unwrap();
    Link::from_endpoint(endpoint)
}

#[tokio::test(flavor = "multi_thread")]
async fn link_end_to_end() {
    let home = tempfile::tempdir().unwrap();
    let files = tempfile::tempdir().unwrap();
    let env = [
        ("HOME".to_string(), home.path().display().to_string()),
        ("PATH".to_string(), "/run/current-system/sw/bin:/usr/bin:/bin".to_string()),
    ]
    .into_iter()
    .collect();
    let paths = Paths::at(files.path().into());
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    etd::network::ensure(&paths, endpoint.id(), "hub").unwrap();
    let state = server::State::new(paths.clone(), env);
    let _router = server::serve(endpoint.clone(), state.clone());
    let watcher = tokio::spawn(server::watch(endpoint.clone(), state, "test".into()));
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    let url = pair::create(&paths, addr, "testhost".into(), et_proto::network::Kind::Device).unwrap().to_url().unwrap();

    // Pair, then use the same connection's machine by id.
    let link = phone().await;
    let paired = link.pair(url.clone(), "test phone".into()).await.unwrap();
    assert_eq!(paired.host_name, etd::tmux::host_name());
    assert_eq!(paired.endpoint_id, endpoint.id().to_string());
    let host = link.connect(paired.endpoint_id.clone(), None).await.unwrap();

    let result = host.exec("echo hi; exit 2".into()).await.unwrap();
    assert_eq!(result.output, b"hi\n");
    assert_eq!(result.exit_code, Some(2));
    let written = host.upload("~/up/a.txt".into(), b"data".to_vec()).await.unwrap();
    assert_eq!(std::fs::read(written).unwrap(), b"data");
    assert!(matches!(host.upload("/etc/x".into(), b"x".to_vec()).await, Err(LinkError::Remote { .. })));
    assert!(host.ping().await.unwrap() >= 0.0);

    // A file, read as it goes: several chunks, each one told.
    let local = tempfile::tempdir().unwrap();
    let file = local.path().join("clip.mov");
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&file, &big).unwrap();
    let seen = Arc::new(Seen::default());
    let written = host.upload_file(file.display().to_string(), "~/up/clip.mov".into(), seen.clone()).await.unwrap();
    assert_eq!(written, home.path().join("up/clip.mov").display().to_string());
    assert!(std::fs::read(written).unwrap() == big);
    let told = seen.0.lock().unwrap().clone();
    let len = big.len() as u64;
    assert_eq!((told.first(), told.last()), (Some(&(0, len)), Some(&(len, len))));
    assert!(told.len() > 2 && told.windows(2).all(|w| w[0].0 < w[1].0), "{told:?}");
    let refused = host.upload_file(file.display().to_string(), "/etc/x".into(), seen.clone()).await;
    assert!(matches!(refused, Err(LinkError::Remote { .. })), "{refused:?}");
    for path in ["/no/such/file".into(), local.path().display().to_string()] {
        let end = host.upload_file(path, "~/up/x".into(), seen.clone()).await;
        assert!(matches!(end, Err(LinkError::Invalid { .. })), "{end:?}");
    }

    // Wi-Fi to cellular: the paths are looked for again, the connection stays.
    link.network_changed().await;
    assert!(host.ping().await.unwrap() >= 0.0);

    // The network: checked on the phone, with this phone in it.
    let net = host.network().await.unwrap();
    let mut names: Vec<(String, bool)> = net.members.iter().map(|m| (m.name.clone(), m.is_machine)).collect();
    names.sort();
    assert_eq!(names, [("hub".to_string(), true), ("test phone".to_string(), false)]);
    assert!(host.invite(false).await.unwrap().starts_with("et://pair?t="));
    assert!(host.invite(true).await.unwrap().starts_with("et://pair?t="));
    host.foreground(60).await.unwrap();

    // The link works once only.
    let other = phone().await;
    assert!(matches!(other.pair(url, "other".into()).await, Err(LinkError::PairingRefused { .. })));

    // A revoke closes the open connection with NotPaired.
    etd::network::revoke(&paths, endpoint.id(), "test phone").unwrap();
    let why = tokio::time::timeout(Duration::from_secs(5), host.closed()).await.expect("closed after revoke");
    assert!(matches!(why, LinkError::NotPaired { .. }), "{why:?}");

    watcher.abort();
}

/// `connect_via` gives up at its timeout on a machine that does not answer,
/// and takes only relay URLs.
#[tokio::test(flavor = "multi_thread")]
async fn a_connect_gives_up_at_its_timeout() {
    let silent = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let id = SecretKey::generate().public();
    let book = MemoryLookup::new();
    book.add_endpoint_info(EndpointAddr::new(id).with_ip_addr(silent.local_addr().unwrap()));
    let link = Link::from_endpoint(Endpoint::builder(presets::Minimal).address_lookup(book).bind().await.unwrap());
    let start = Instant::now();
    let end = link.connect_via(id.to_string(), vec![], Some(300)).await.map(|_| ());
    assert!(matches!(&end, Err(LinkError::Unreachable { message }) if message.contains("300 ms")), "{end:?}");
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    let relays = vec!["https://relay.example".into(), "not a url".into()];
    let end = link.connect_via(id.to_string(), relays, None).await.map(|_| ());
    assert!(matches!(end, Err(LinkError::Invalid { .. })), "{end:?}");
}
