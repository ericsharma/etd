//! Three etds in one process: join, sync, concurrent changes, revoke.
//! Offline endpoints that find each other through an in-memory address book.
//! No tmux, no manymux: only the network.
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use et_proto::network::{Kind, Network, Record, Rotation, Stamp, State};
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::{network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{presets, Connection};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};

struct Machine {
    name: &'static str,
    endpoint: Endpoint,
    paths: Paths,
    _dir: tempfile::TempDir,
    _router: iroh::protocol::Router,
    _watcher: Abort,
}

/// Stops the watch loop with the machine.
struct Abort(tokio::task::JoinHandle<()>);

impl Drop for Abort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Machine {
    async fn start(name: &'static str, book: &MemoryLookup) -> Self {
        Self::start_at(name, book, tempfile::tempdir().unwrap(), SecretKey::generate()).await
    }

    async fn start_at(name: &'static str, book: &MemoryLookup, dir: tempfile::TempDir, key: SecretKey) -> Self {
        let paths = Paths::at(dir.path().into());
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![ALPN.to_vec()])
            .address_lookup(book.clone())
            .bind()
            .await
            .unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        // As on a first start: every machine begins with its own network.
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let env = [("HOME".to_string(), dir.path().display().to_string())].into_iter().collect();
        let state = server::State::new(paths.clone(), env);
        let router = server::serve(endpoint.clone(), state.clone());
        let watcher = Abort(tokio::spawn(server::watch(endpoint.clone(), state, "test".into())));
        Self { name, endpoint, paths, _dir: dir, _router: router, _watcher: watcher }
    }

    fn network(&self) -> Network {
        network::load(&self.paths).unwrap().unwrap().network
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.network().members().map(|m| m.name.to_string()).collect();
        names.sort();
        names
    }

    fn invite(&self, kind: Kind) -> String {
        pair::invite_url(&self.paths, &local_addr(&self.endpoint), self.name, kind).unwrap()
    }
}

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

async fn phone(book: &MemoryLookup) -> Endpoint {
    let endpoint = Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&endpoint));
    endpoint
}

async fn call(conn: &Connection, request: Request) -> anyhow::Result<Response> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &request).await?;
    send.finish()?;
    read_frame(&mut recv).await?.ok_or_else(|| anyhow::anyhow!("no answer"))
}

/// Waits until `check` holds on every machine (the watch loop sends every 2 s).
async fn eventually(what: &str, machines: &[&Machine], check: impl Fn(&Machine) -> bool) {
    for _ in 0..100 {
        if machines.iter().all(|m| check(m)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let states: Vec<String> = machines.iter().map(|m| format!("{}: {:?}", m.name, m.names())).collect();
    panic!("not on every machine in time: {what}\n{}", states.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn three_machines_one_network() {
    let book = MemoryLookup::new();
    let a = Machine::start("trigkey", &book).await;
    let b = Machine::start("gmktec", &book).await;
    let c = Machine::start("mac-mini", &book).await;

    // b joins a's network; the invite works once.
    let url = a.invite(Kind::Machine);
    let joined = network::join(&b.endpoint, &b.paths, &url, "gmktec").await.unwrap();
    assert_eq!(joined.network.key, a.network().key);
    assert!(network::load_key(&b.paths).unwrap().is_some(), "a machine gets the network key");
    assert!(network::join(&c.endpoint, &c.paths, &url, "mac-mini").await.is_err(), "used invite");
    assert_eq!(a.names(), ["gmktec", "trigkey"]);

    // A device invite cannot make a machine.
    let device_url = a.invite(Kind::Device);
    let err = network::join(&c.endpoint, &c.paths, &device_url, "mac-mini").await.unwrap_err();
    assert!(format!("{err:#}").contains("for a phone or tablet, not a machine"), "{err:#}");

    // A phone joins on a; b learns of it.
    let phone_ep = phone(&book).await;
    let phone_id = phone_ep.id();
    let conn = phone_ep.connect(a.endpoint.id(), ALPN).await.unwrap();
    let secret = et_proto::Ticket::from_url(&a.invite(Kind::Device)).unwrap().secret;
    let reply = call(&conn, Request::Pair { secret, device_name: "iPhone".into() }).await.unwrap();
    assert!(matches!(reply, Response::Paired { .. }), "{reply:?}");
    eventually("the phone is a member", &[&a, &b], |m| m.network().member(&phone_id).is_some()).await;

    // c joins through b (b holds the network key too); a learns of it.
    network::join(&c.endpoint, &c.paths, &b.invite(Kind::Machine), "mac-mini").await.unwrap();
    eventually("three machines", &[&a, &b, &c], |m| m.network().machines().count() == 3).await;

    // The phone, admitted by a, may use b and c too.
    let to_c = phone_ep.connect(c.endpoint.id(), ALPN).await.unwrap();
    match call(&to_c, Request::Network).await.unwrap() {
        Response::NetworkDoc(signed) => assert!(signed.network.member(&phone_id).is_some()),
        other => panic!("{other:?}"),
    }
    // A device may not change the network.
    let doc = network::load(&a.paths).unwrap().unwrap();
    match call(&to_c, Request::NetworkUpdate { network: doc }).await.unwrap() {
        Response::Error(e) => assert!(e.contains("only machines"), "{e}"),
        other => panic!("{other:?}"),
    }
    // A device may invite (D1).
    match call(&to_c, Request::Invite { kind: Kind::Device }).await.unwrap() {
        Response::Invitation { url } => assert!(url.starts_with("et://pair?t=")),
        other => panic!("{other:?}"),
    }

    // Two machines change the network at the same moment: both changes stay,
    // and every machine ends with the same document.
    let d1 = SecretKey::generate().public();
    let d2 = SecretKey::generate().public();
    network::admit(&a.paths, a.endpoint.id(), d1, "iPad", Kind::Device).unwrap();
    network::admit(&b.paths, b.endpoint.id(), d2, "laptop", Kind::Device).unwrap();
    let both = |m: &Machine| m.network().member(&d1).is_some() && m.network().member(&d2).is_some();
    eventually("both concurrent changes", &[&a, &b, &c], both).await;
    eventually("the same document everywhere", &[&a, &b, &c], |m| m.network() == a.network()).await;

    // A revoke on c reaches a, and closes the phone's connection there.
    let removed: Vec<EndpointId> = network::revoke(&c.paths, c.endpoint.id(), "iPhone").unwrap().into_iter().map(|(id, _)| id).collect();
    assert_eq!(removed, [phone_id]);
    eventually("the phone is removed", &[&a, &b, &c], |m| m.network().member(&phone_id).is_none()).await;
    let why = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await.expect("closed after revoke");
    assert!(format!("{why}").contains("revoked"), "{why}");
    // And it cannot come back without a new invite.
    let again = phone_ep.connect(b.endpoint.id(), ALPN).await.unwrap();
    assert!(call(&again, Request::Network).await.is_err(), "not a member any more");

    // A machine already in a network with others cannot join another one.
    let other = Machine::start("stranger", &book).await;
    assert!(network::join(&a.endpoint, &a.paths, &other.invite(Kind::Machine), "trigkey").await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_a_machine_changes_the_network_key() {
    let book = MemoryLookup::new();
    let a = Machine::start("trigkey", &book).await;
    let b = Machine::start("gmktec", &book).await;
    let c = Machine::start("mac-mini", &book).await;
    let e = Machine::start("laptop", &book).await;
    network::join(&b.endpoint, &b.paths, &a.invite(Kind::Machine), "gmktec").await.unwrap();
    network::join(&c.endpoint, &c.paths, &a.invite(Kind::Machine), "mac-mini").await.unwrap();
    network::join(&e.endpoint, &e.paths, &a.invite(Kind::Machine), "laptop").await.unwrap();
    eventually("four machines", &[&a, &b, &c, &e], |m| m.network().machines().count() == 4).await;
    let old_key = a.network().key;
    let c_id = c.endpoint.id();
    // c keeps what a lost machine would keep: the old key and document.
    let c_key = network::load_key(&c.paths).unwrap().unwrap();
    let c_doc = network::load(&c.paths).unwrap().unwrap();

    // Revoking a device does not change the key.
    let d = SecretKey::generate().public();
    network::admit(&a.paths, a.endpoint.id(), d, "iPad", Kind::Device).unwrap();
    network::revoke(&a.paths, a.endpoint.id(), "iPad").unwrap();
    assert_eq!(a.network().key, old_key);

    // Revoking a machine does, and b follows. e is off meanwhile.
    let e_dir = e.paths.clone();
    let e_off = {
        let Machine { name, endpoint, _dir, _router, _watcher, .. } = e;
        drop((_router, _watcher));
        endpoint.close().await;
        (name, _dir, endpoint.secret_key().clone())
    };
    // Just before, c (about to be revoked) sent e a helper machine, and
    // itself again with a high counter. Only e got it.
    let helper = SecretKey::generate().public();
    let mut forged = c_doc.network.clone();
    forged.set(helper, State::Member { name: "helper".into(), kind: Kind::Machine }, c_id);
    let me_again =
        Record { state: State::Member { name: "mac-mini".into(), kind: Kind::Machine }, stamp: Stamp { counter: 1000, author: c_id } };
    forged.records.insert(c_id, me_again);
    let forged = forged.sign(&c_key).unwrap();
    assert!(network::apply(&e_dir, &forged).unwrap());

    network::revoke(&a.paths, a.endpoint.id(), "mac-mini").unwrap();
    let first_key = a.network().key;
    assert_ne!(first_key, old_key);
    eventually("b has the new key", &[&b], |m| m.network().key == first_key).await;
    assert!(b.network().member(&c_id).is_none());
    // A second key change while e is still off.
    let spare = SecretKey::generate().public();
    network::admit(&a.paths, a.endpoint.id(), spare, "spare", Kind::Machine).unwrap();
    network::revoke(&a.paths, a.endpoint.id(), "spare").unwrap();
    let new_key = a.network().key;
    assert_ne!(new_key, first_key);
    eventually("b has the second key", &[&b], |m| m.network().key == new_key).await;
    assert_eq!(network::load_key(&b.paths).unwrap().unwrap().public(), new_key);
    eventually("the same document", &[&a, &b], |m| m.network() == a.network()).await;

    // What c can still sign with the old key is worth nothing now.
    assert!(network::apply(&b.paths, &forged).is_err(), "a document under the old key");
    // Nor can c make its own key change from the old key.
    let mut moved = forged.network.clone();
    let k2 = SecretKey::generate();
    moved.key = k2.public();
    let moved = moved.sign(&k2).unwrap();
    let chain = [Rotation { old: forged, new: moved }];
    let err = network::apply_rotation(&b.paths, b.endpoint.id(), &chain, &k2.to_bytes()).unwrap_err();
    assert!(format!("{err:#}").contains("fork"), "{err:#}");
    // And c cannot reach the others any more.
    let conn = c.endpoint.connect(b.endpoint.id(), ALPN).await.unwrap();
    assert!(call(&conn, Request::Network).await.is_err(), "not a member any more");

    // e comes back: it asks the others at its start and gets both changes,
    // without c's helper and without c.
    let e = Machine::start_at(e_off.0, &book, e_off.1, e_off.2).await;
    assert_eq!(network::load(&e_dir).unwrap().unwrap().network.key, old_key);
    eventually("e has the new key", &[&e], |m| m.network().key == new_key).await;
    eventually("the same document", &[&a, &b, &e], |m| m.network() == a.network()).await;
    assert!(e.network().member(&helper).is_none() && e.network().member(&c_id).is_none(), "{:?}", e.names());

    // Machine names are one word: manymux and etd-ssh use them as such.
    let id = SecretKey::generate().public();
    assert!(network::admit(&a.paths, a.endpoint.id(), id, "mac/mini", Kind::Machine).is_err());
    assert!(network::admit(&a.paths, a.endpoint.id(), id, "two words", Kind::Machine).is_err());
    assert!(network::admit(&a.paths, a.endpoint.id(), id, "Eric's iPad", Kind::Device).is_ok());
}

/// plans/003: Dad's Mac and its app made managed. The others reach it; it
/// reaches none of them, and it holds no network key.
#[tokio::test(flavor = "multi_thread")]
async fn a_managed_machine_holds_no_key_and_reaches_only_managed_members() {
    let book = MemoryLookup::new();
    let a = Machine::start("trigkey", &book).await;
    let b = Machine::start("gmktec", &book).await;
    let c = Machine::start("dads-mac", &book).await;
    network::join(&b.endpoint, &b.paths, &a.invite(Kind::Machine), "gmktec").await.unwrap();
    network::join(&c.endpoint, &c.paths, &a.invite(Kind::Machine), "dads-mac").await.unwrap();
    eventually("three machines", &[&a, &b, &c], |m| m.network().machines().count() == 3).await;
    let (a_id, c_id) = (a.endpoint.id(), c.endpoint.id());
    let old_key = a.network().key;
    assert!(network::load_key(&c.paths).unwrap().is_some(), "a machine: it has the key");

    // The owner's phone, and the app on Dad's Mac.
    let phone_ep = phone(&book).await;
    let app_ep = phone(&book).await;
    network::admit(&a.paths, a_id, phone_ep.id(), "iPhone", Kind::Device).unwrap();
    network::admit(&a.paths, a_id, app_ep.id(), "dads-mac app", Kind::Device).unwrap();
    eventually("both devices", &[&a, &b, &c], |m| m.network().members().count() == 5).await;
    let hello = || Request::Hello { app: "test".into() };

    // A connection from Dad's Mac to trigkey, open from before.
    let before = c.endpoint.connect(a_id, ALPN).await.unwrap();
    assert!(matches!(call(&before, hello()).await.unwrap(), Response::HostInfo(_)));

    assert!(network::manage(&a.paths, a_id, &[]).is_err());
    assert!(network::manage(&a.paths, a_id, &["nobody"]).is_err());
    assert!(network::manage(&a.paths, a_id, &["trigkey"]).is_err(), "not this machine");
    let made = network::manage(&a.paths, a_id, &["dads-mac", "dads-mac app"]).unwrap();
    assert_eq!(made.len(), 2);
    assert!(network::manage(&a.paths, a_id, &["dads-mac"]).unwrap().is_empty(), "already managed");
    let new_key = a.network().key;
    assert_ne!(new_key, old_key, "Dad's Mac knew the key: a new one");

    // gmktec gets the new key; Dad's Mac gets the new document, not the key.
    eventually("the new key on gmktec", &[&b], |m| m.network().key == new_key).await;
    assert_eq!(network::load_key(&b.paths).unwrap().unwrap().public(), new_key);
    eventually("the new document on Dad's Mac", &[&c], |m| m.network().key == new_key).await;
    assert!(network::load_key(&c.paths).unwrap().is_none(), "the old key is deleted");
    assert!(c.network().member(&c_id).unwrap().managed);
    assert!(network::manage(&c.paths, c_id, &["gmktec"]).is_err(), "no key: it changes nothing");
    assert!(b.network().member(&app_ep.id()).unwrap().managed);

    // The open connection is closed; a new one gets only Ping and Network.
    let why = tokio::time::timeout(Duration::from_secs(10), before.closed()).await.expect("closed after manage");
    assert!(format!("{why}").contains("revoked"), "{why}");
    let from_c = c.endpoint.connect(a_id, ALPN).await.unwrap();
    match call(&from_c, hello()).await.unwrap() {
        Response::Error(e) => assert!(e.contains("managed"), "{e}"),
        other => panic!("{other:?}"),
    }
    let exec = Request::Exec { script: "echo hi".into() };
    assert!(matches!(call(&from_c, exec.clone()).await.unwrap(), Response::Error(_)));
    assert!(matches!(call(&from_c, Request::Ping).await.unwrap(), Response::Pong));
    assert!(matches!(call(&from_c, Request::Network).await.unwrap(), Response::NetworkDoc(_)));
    // This connection stays: trigkey looks at its document every 2 s, and
    // closes only what was open before.
    let looked = || etd::config::running_status(&a.paths).unwrap().map(|status| status.updated).unwrap();
    let first = looked();
    eventually("trigkey looked twice more", &[&a], |_| looked() > first + 3).await;
    assert!(from_c.close_reason().is_none(), "{:?}", from_c.close_reason());
    assert!(matches!(call(&from_c, Request::Ping).await.unwrap(), Response::Pong));
    // It cannot change the network, even with a document it made.
    let doc = network::load(&c.paths).unwrap().unwrap();
    assert!(matches!(call(&from_c, Request::NetworkUpdate { network: doc }).await.unwrap(), Response::Error(_)));

    // Dad's app: his Mac yes, the owner's machines no.
    let app_to_c = app_ep.connect(c_id, ALPN).await.unwrap();
    assert!(matches!(call(&app_to_c, hello()).await.unwrap(), Response::HostInfo(_)));
    let app_to_b = app_ep.connect(b.endpoint.id(), ALPN).await.unwrap();
    assert!(matches!(call(&app_to_b, hello()).await.unwrap(), Response::Error(_)));
    // Not even what an agent does there (live sessions), nor a word to it.
    let json = || r#"{"v":1,"instance":"i","generation":1,"id":"c","kind":"stop"}"#.to_string();
    for live in [Request::LiveSnapshot { json: json() }, Request::LiveFollow { json: json() }, Request::LiveCommand { json: json() }] {
        match call(&app_to_b, live).await.unwrap() {
            Response::Error(e) => assert!(e.contains("managed"), "{e}"),
            other => panic!("{other:?}"),
        }
    }
    assert!(matches!(call(&app_to_c, Request::LiveSnapshot { json: json() }).await.unwrap(), Response::LiveSnapshot { .. }));

    // The owner's machines and phone still reach Dad's Mac.
    let phone_to_c = phone_ep.connect(c_id, ALPN).await.unwrap();
    assert!(matches!(call(&phone_to_c, hello()).await.unwrap(), Response::HostInfo(_)));
    // It could admit nobody: the invite would be used up for nothing.
    for from in [&app_to_c, &phone_to_c] {
        match call(from, Request::Invite { kind: Kind::Device }).await.unwrap() {
            Response::Error(e) => assert!(e.contains("network key"), "{e}"),
            other => panic!("{other:?}"),
        }
    }
    let phone_to_a = phone_ep.connect(a_id, ALPN).await.unwrap();
    assert!(matches!(call(&phone_to_a, Request::Invite { kind: Kind::Device }).await.unwrap(), Response::Invitation { .. }));
    let a_to_c = a.endpoint.connect(c_id, ALPN).await.unwrap();
    match call(&a_to_c, exec).await.unwrap() {
        Response::ExecResult { output, .. } => assert_eq!(String::from_utf8_lossy(&output).trim(), "hi"),
        other => panic!("{other:?}"),
    }

    // A later change reaches Dad's Mac too (it pulls, or gets pushed).
    let spare = SecretKey::generate().public();
    network::admit(&b.paths, b.endpoint.id(), spare, "iPad", Kind::Device).unwrap();
    eventually("the iPad everywhere", &[&a, &b, &c], |m| m.network().member(&spare).is_some()).await;

    // Revoking the managed Mac changes no key: it held none.
    network::revoke(&a.paths, a_id, "dads-mac").unwrap();
    assert_eq!(a.network().key, new_key);
}

/// Peers that are not members cost little (Board #239): a frame larger than
/// a `Pair` is refused at its length, and only so many are connected at once.
#[tokio::test(flavor = "multi_thread")]
async fn strangers_are_bounded() {
    let book = MemoryLookup::new();
    let a = Machine::start("trigkey", &book).await;
    let member = phone(&book).await;
    network::admit(&a.paths, a.endpoint.id(), member.id(), "iPhone", Kind::Device).unwrap();
    let stranger = phone(&book).await;
    let connect = || {
        let (stranger, to) = (stranger.clone(), a.endpoint.id());
        async move { stranger.connect(to, ALPN).await.unwrap() }
    };
    // A silent one is closed after the time to pair (10 s). What is refused at
    // once closes before it: no time limit here, which a busy machine misses.
    let silent = connect().await;

    // The largest frame's length, and nothing after it.
    let conn = connect().await;
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    send.write_all(&(et_proto::MAX_FRAME as u32).to_be_bytes()).await.unwrap();
    tokio::select! {
        why = conn.closed() => assert!(format!("{why}").contains("not paired"), "{why}"),
        why = silent.closed() => panic!("the frame was not refused at its length ({why})"),
    }
    silent.close(0u32.into(), b"");

    // Seventeen silent ones: one is refused, whichever the server takes last.
    let mut silent = tokio::task::JoinSet::new();
    (0..17).for_each(|_| _ = silent.spawn(connect()));
    let silent = silent.join_all().await;
    let mut ends: tokio::task::JoinSet<_> = silent.iter().cloned().map(|conn| async move { conn.closed().await }).collect();
    let why = ends.join_next().await.unwrap().unwrap();
    assert!(format!("{why}").contains("busy"), "{why}");
    // A member is served meanwhile.
    let conn = member.connect(a.endpoint.id(), ALPN).await.unwrap();
    assert!(matches!(call(&conn, Request::Ping).await.unwrap(), Response::Pong));

    // They go: a phone can pair again.
    for conn in &silent {
        conn.close(0u32.into(), b"");
    }
    let secret = et_proto::Ticket::from_url(&a.invite(Kind::Device)).unwrap().secret;
    let mut paired = false;
    for _ in 0..50 {
        let conn = connect().await;
        // Closed as `busy` until the sixteen are gone.
        if let Ok(reply) = call(&conn, Request::Pair { secret, device_name: "iPad".into() }).await {
            assert!(matches!(reply, Response::Paired { .. }), "{reply:?}");
            paired = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(paired);
}

/// A machine that is off is tried again by itself: the machines that have
/// the document do not get it each time (Board #273).
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_is_off_brings_the_others_no_resends() {
    let book = MemoryLookup::new();
    let a = Machine::start("trigkey", &book).await;
    let up = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&up));
    // Counts the documents that come to `up`.
    let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (endpoint, seen) = (up.clone(), got.clone());
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let conn = incoming.await.unwrap();
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let reply = match read_frame::<Request>(&mut recv).await {
                        Ok(Some(Request::NetworkUpdate { network })) => {
                            seen.lock().unwrap().push(network);
                            Response::Pong
                        }
                        _ => Response::Error("not here".into()),
                    };
                    let _ = write_frame(&mut send, &reply).await;
                    let _ = send.finish();
                }
            });
        }
    });
    network::admit(&a.paths, a.endpoint.id(), up.id(), "gmktec", Kind::Machine).unwrap();
    // One that is there and lets nobody in, so that each try is seen.
    let off = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&off));
    network::admit(&a.paths, a.endpoint.id(), off.id(), "off", Kind::Machine).unwrap();
    let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (endpoint, counted) = (off.clone(), tries.clone());
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            incoming.refuse();
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    let doc = network::load(&a.paths).unwrap().unwrap();
    eventually("gmktec has the document", &[&a], |_| got.lock().unwrap().contains(&doc)).await;
    // The first retry to `off` is after 10 s.
    let before = tries.load(std::sync::atomic::Ordering::SeqCst);
    eventually("off is tried again", &[&a], |_| tries.load(std::sync::atomic::Ordering::SeqCst) > before.max(1)).await;
    assert_eq!(got.lock().unwrap().iter().filter(|d| **d == doc).count(), 1);
}
