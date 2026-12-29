//! `etd send <path> <device>` end to end: the file waits on the machine that
//! sent it, the device alone gets a push (from the machine that has the push
//! command), and the device alone sees, fetches and ends it.
use std::net::{Ipv4Addr, SocketAddr};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, InboxItem, Request, Response, ALPN};
use etd::config::{now_secs, Paths};
use etd::{inbox, local, network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{presets, Connection};
use iroh::{Endpoint, EndpointAddr};

#[path = "support/wait.rs"]
mod wait;
use wait::until;

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

struct Machine {
    endpoint: Endpoint,
    paths: Paths,
    state: Arc<server::State>,
    dir: tempfile::TempDir,
    _router: iroh::protocol::Router,
}

impl Machine {
    async fn start(name: &str, book: &MemoryLookup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let mut env: etd::tmux::Env = std::env::vars().filter(|(k, _)| k == "PATH").collect();
        env.insert("HOME".into(), dir.path().display().to_string());
        let state = server::State::new(paths.clone(), env);
        let router = server::serve(endpoint.clone(), state.clone());
        Self { endpoint, paths, state, dir, _router: router }
    }

    /// `etd send <args>` on this machine.
    async fn send(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_etd"));
        command.arg("send").args(args).env("ETD_HOME", self.dir.path()).env("ETD_SOCKET", local::socket_path(&self.paths));
        tokio::task::spawn_blocking(move || command.stdin(Stdio::null()).output().unwrap()).await.unwrap()
    }
}

async fn device(book: &MemoryLookup) -> Endpoint {
    Endpoint::builder(presets::Minimal).address_lookup(book.clone()).bind().await.unwrap()
}

async fn ask(conn: &Connection, request: Request) -> Response {
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &request).await.unwrap();
    send.finish().unwrap();
    read_frame(&mut recv).await.unwrap().unwrap()
}

async fn inbox_of(conn: &Connection) -> Vec<InboxItem> {
    match ask(conn, Request::Inbox).await {
        Response::InboxList(list) => list,
        other => panic!("{other:?}"),
    }
}

/// Whether `conn`'s device gets the first bytes of collection `hash`.
async fn can_fetch(conn: &Connection, hash: [u8; 32]) -> bool {
    use iroh_blobs::protocol::{ChunkRanges, ChunkRangesSeq, GetRequest};
    use n0_future::StreamExt;
    let (mut up, down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::Blobs).await.unwrap();
    let store = iroh_blobs::store::mem::MemStore::new();
    let pair = iroh_blobs::get::StreamPair::new(0, down, up);
    let request = GetRequest::new(hash.into(), ChunkRangesSeq::from_ranges([ChunkRanges::all()]));
    let mut fetch = store.remote().execute_get(pair, request).stream();
    while let Some(item) = fetch.next().await {
        match item {
            iroh_blobs::api::remote::GetProgressItem::Done(_) => return true,
            iroh_blobs::api::remote::GetProgressItem::Error(_) => return false,
            _ => {}
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_for_a_device_is_the_devices_alone() {
    let book = MemoryLookup::new();
    // trigkey has the push command; the agent works on gmktec.
    let hub = Machine::start("trigkey", &book).await;
    let gmktec = Machine::start("gmktec", &book).await;
    let notes = hub.dir.path().join("notes");
    let line = "$ETD_KIND|$ETD_MACHINE|$ETD_TARGET|$ETD_FILE|$ETD_TITLE|$ETD_BODY";
    hub.state.set_notify_command(format!("echo \"{line}\" >> '{}'", notes.display()));
    let url = pair::invite_url(&hub.paths, &local_addr(&hub.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    let (phone, tablet) = (device(&book).await, device(&book).await);
    for paths in [&hub.paths, &gmktec.paths] {
        network::admit(paths, hub.endpoint.id(), phone.id(), "iPhone", Kind::Device).unwrap();
        network::admit(paths, hub.endpoint.id(), tablet.id(), "iPad", Kind::Device).unwrap();
    }
    inbox::tell(&gmktec.state);
    let _local = local::spawn(gmktec.endpoint.clone(), gmktec.paths.clone(), gmktec.state.connections().clone());
    until("gmktec's socket", async || local::socket_path(&gmktec.paths).exists()).await;
    let from_phone = phone.connect(gmktec.endpoint.id(), ALPN).await.unwrap();
    let from_tablet = tablet.connect(gmktec.endpoint.id(), ALPN).await.unwrap();

    // Nothing was ever sent: no store is made to say so.
    assert_eq!(inbox_of(&from_phone).await, []);
    assert!(!gmktec.paths.state.join("blobs").exists());

    // The iPad's app is open: that is no reason to say nothing to the iPhone.
    let on_hub = tablet.connect(hub.endpoint.id(), ALPN).await.unwrap();
    assert_eq!(ask(&on_hub, Request::Foreground { until: now_secs() + 60 }).await, Response::Pong);
    let shot = gmktec.dir.path().join("shot.png");
    std::fs::write(&shot, b"png").unwrap();
    let shot = shot.display().to_string();
    let sent = gmktec.send(&[&shot, "iphone"]).await;
    assert!(sent.status.success(), "{}", String::from_utf8_lossy(&sent.stderr));
    assert_eq!(String::from_utf8_lossy(&sent.stdout), "ready for iphone: it can fetch this from here for 7 days\n");

    let list = inbox_of(&from_phone).await;
    let item = list[0].clone();
    assert_eq!((list.len(), item.name.as_str(), item.size, item.is_dir, item.machine.as_str()), (1, "shot.png", 3, false, "gmktec"));
    let hash = iroh_blobs::Hash::from_bytes(item.hash).to_hex();
    let pushed = format!("file|gmktec|{}|{hash}|shot.png|shot.png (3 B)\n", phone.id());
    until("the push", async || std::fs::read_to_string(&notes).unwrap_or_default() == pushed).await;

    // The iPad knows the hash, and still gets nothing and ends nothing.
    assert_eq!(inbox_of(&from_tablet).await, []);
    assert!(!can_fetch(&from_tablet, item.hash).await, "another device fetched it");
    assert_eq!(ask(&from_tablet, Request::Done { hash: item.hash }).await, Response::Pong);
    assert!(can_fetch(&from_phone, item.hash).await);

    // Done, twice (its answer can be lost); then it is nobody's.
    for _ in 0..2 {
        assert_eq!(ask(&from_phone, Request::Done { hash: item.hash }).await, Response::Pong);
        assert_eq!(inbox_of(&from_phone).await, []);
    }
    assert!(!can_fetch(&from_phone, item.hash).await);

    // For the iPad, which has its app open: it waits, without a push. The
    // next push says that this one did not come.
    assert!(gmktec.send(&[&shot, "iPad"]).await.status.success());
    assert_eq!(inbox_of(&from_tablet).await.len(), 1);
    std::fs::write(&shot, b"another").unwrap();
    assert!(gmktec.send(&[&shot, "iPhone"]).await.status.success());
    until("the next push", async || std::fs::read_to_string(&notes).unwrap_or_default().lines().count() == 2).await;
    assert!(!std::fs::read_to_string(&notes).unwrap().contains(&tablet.id().to_string()));

    // A device has no sessions, only a machine sends a note, and a name that
    // nobody has is an error as before.
    let typed = gmktec.send(&[&shot, "iPhone:claude"]).await;
    assert!(String::from_utf8_lossy(&typed.stderr).contains("no session"), "{typed:?}");
    let forged = ask(&on_hub, Request::NotifyFile { to: phone.id(), item }).await;
    assert!(matches!(&forged, Response::Error(e) if e.contains("only machines")), "{forged:?}");
    let nobody = gmktec.send(&[&shot, "laptop"]).await;
    assert!(String::from_utf8_lossy(&nobody.stderr).contains("not a machine"), "{nobody:?}");
}
