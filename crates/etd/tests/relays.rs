//! Own relays (`ETD_RELAYS`): machines reach each other through a relay in
//! this process (n0's address lookup stays on), and a failover adds a
//! fallback relay while the own one is down. With no relays set, etd is on
//! n0's relays and lookup, as before.
use std::time::Duration;

use et_proto::network::{Kind, State as Record};
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::{local, network, pair, server};
use iroh::endpoint::Connection;
use iroh::{Endpoint, RelayUrl, SecretKey};
use n0_future::task::AbortOnDropHandle;

#[path = "support/relay.rs"]
mod relay;
use relay::{builder, Dns, Relay};
#[path = "support/wait.rs"]
mod wait;
use wait::until;

struct Machine {
    name: &'static str,
    endpoint: Endpoint,
    state: std::sync::Arc<server::State>,
    paths: Paths,
    _router: iroh::protocol::Router,
    watcher: tokio::task::JoinHandle<()>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

impl Machine {
    /// As `etd` starts with `ETD_RELAYS` = `relays`.
    async fn start(name: &'static str, dir: &tempfile::TempDir, key: SecretKey, relays: &[RelayUrl], dns: &Dns) -> Self {
        let paths = Paths::at(dir.path().into());
        let endpoint = builder(relays, dns).secret_key(key).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let env = [("HOME".to_string(), dir.path().display().to_string())].into_iter().collect();
        let state = server::State::new(paths.clone(), env);
        state.set_relays(relays.to_vec());
        let router = server::serve(endpoint.clone(), state.clone());
        let watcher = tokio::spawn(server::watch(endpoint.clone(), state.clone(), "test".into()));
        Self { name, endpoint, state, paths, _router: router, watcher }
    }

    fn network(&self) -> et_proto::network::Network {
        network::load(&self.paths).unwrap().unwrap().network
    }

    /// An invite as `etd invite` makes it: the relays only, no direct address.
    fn invite(&self, kind: Kind) -> String {
        pair::invite_url(&self.paths, &self.state.public_addr(&self.endpoint), self.name, kind).unwrap()
    }
}

async fn call(conn: &Connection, request: Request) -> anyhow::Result<Response> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &request).await?;
    send.finish()?;
    read_frame(&mut recv).await?.ok_or_else(|| anyhow::anyhow!("no answer"))
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    for _ in 0..150 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("not in time: {what}");
}

/// Two machines and a phone on one relay: the
/// join, the network sync, and `ExecOn` (forwarded by the first machine to
/// the second) all dial with the relays from the ticket or the records.
#[tokio::test(flavor = "multi_thread")]
async fn machines_over_own_relay() {
    let relay = Relay::start().await;
    let relays = [relay.url.clone()];
    let dns = Dns::default();
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = Machine::start("trigkey", &dir_a, SecretKey::generate(), &relays, &dns).await;
    let b = Machine::start("gmktec", &dir_b, SecretKey::generate(), &relays, &dns).await;
    for m in [&a, &b] {
        assert!(!m.endpoint.address_lookup().unwrap().is_empty(), "own relays keep n0's address lookup");
    }

    // The invite carries the relay and no direct address.
    let url = a.invite(Kind::Machine);
    let ticket = et_proto::Ticket::from_url(&url).unwrap();
    assert_eq!(ticket.addr.relay_urls().collect::<Vec<_>>(), vec![&relay.url]);
    assert_eq!(ticket.addr.ip_addrs().count(), 0);
    network::join(&b.endpoint, &b.paths, &url, "gmktec").await.unwrap();

    // Each machine writes its relays into its own record; both documents
    // agree (sent between the machines by their records' relays).
    let (ia, ib) = (a.endpoint.id(), b.endpoint.id());
    let listed = |m: &Machine, id| m.network().member(&id).is_some_and(|x| x.relays == relays);
    eventually("both records list the relay, on both machines", || listed(&a, ia) && listed(&a, ib) && listed(&b, ia) && listed(&b, ib))
        .await;
    assert!(matches!(a.network().records[&ib].state, Record::MemberAt { .. }));

    // A phone pairs with a by the ticket alone, then asks a to run a
    // command on b: a dials b at the relay of b's record.
    let phone = builder(&relays, &dns).secret_key(SecretKey::generate()).bind().await.unwrap();
    let ticket = et_proto::Ticket::from_url(&a.invite(Kind::Device)).unwrap();
    let conn = phone.connect(ticket.addr.clone(), ALPN).await.unwrap();
    let reply = call(&conn, Request::Pair { secret: ticket.secret, device_name: "iPhone".into() }).await.unwrap();
    assert!(matches!(reply, Response::Paired { .. }), "{reply:?}");
    let reply = call(&conn, Request::ExecOn { host: "gmktec".into(), script: "echo from-b".into() }).await.unwrap();
    match reply {
        Response::ExecResult { output, exit_code, .. } => {
            assert_eq!(String::from_utf8_lossy(&output).trim(), "from-b");
            assert_eq!(exit_code, Some(0));
        }
        other => panic!("{other:?}"),
    }
    // And the phone reaches b directly, from b's record in the document.
    let doc = match call(&conn, Request::Network).await.unwrap() {
        Response::NetworkDoc(signed) => signed,
        other => panic!("{other:?}"),
    };
    let phone_id = phone.id();
    eventually("b knows the phone", || b.network().member(&phone_id).is_some()).await;
    let to_b = phone.connect(doc.network.addr(ib), ALPN).await.unwrap();
    assert!(matches!(call(&to_b, Request::Ping).await.unwrap(), Response::Pong));
}

/// `etd join` while etd runs, as on a new Mac: the running etd joins, over
/// the connection to the relay that it has. Here the relay takes no second one
/// of the same id. A real one does, and sends what is for the id only to the
/// newest: a join with an endpoint of its own then timed out instead of saying
/// why it was refused, when etd had reached the relay just after it (Board #426).
#[tokio::test(flavor = "multi_thread")]
async fn a_join_goes_through_the_running_etd() {
    let relay = Relay::start_one_each().await;
    let relays = [relay.url.clone()];
    let dns = Dns::default();
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let hub = Machine::start("trigkey", &dir_a, SecretKey::generate(), &relays, &dns).await;
    // `etd join` reads the key too.
    let key = etd::config::load_or_create_key(&Paths::at(dir_b.path().into()).key()).unwrap();
    let mac = Machine::start("mac", &dir_b, key, &relays, &dns).await;
    let _socket = AbortOnDropHandle::new(local::spawn(mac.endpoint.clone(), mac.paths.clone(), mac.state.connections().clone()));
    let socket = local::socket_path(&mac.paths);
    until("the mac's etd is at the relay, and its socket is there", async || {
        mac.endpoint.addr().relay_urls().next().is_some() && socket.exists()
    })
    .await;

    let join = async |link: String| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_etd"));
        command.args(["join", &link, "--name", "test-mac"]).stdin(std::process::Stdio::null());
        command.env("ETD_HOME", dir_b.path()).env("ETD_SOCKET", &socket).env("ETD_RELAYS", relay.url.as_str());
        let out = command.output().await.unwrap();
        (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    };
    let (ok, text) = join(hub.invite(Kind::Device)).await;
    assert!(!ok && text.contains("this link is for a phone or tablet"), "{text}");
    assert_eq!(mac.network().members().count(), 1, "still alone");

    let (ok, text) = join(hub.invite(Kind::Machine)).await;
    assert!(ok && text.contains("joined the network"), "{text}");
    let names: Vec<String> = mac.network().members().map(|m| m.name.to_string()).collect();
    assert!(names.contains(&"trigkey".into()) && names.contains(&"test-mac".into()), "{names:?}");
    assert_eq!(network::load_key(&mac.paths).unwrap().unwrap().public(), hub.network().key, "it has the network key");
}

/// A machine that moves to another relay: its record changes, the other
/// machine learns it from the document and reaches it there.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_moves_to_another_relay() {
    let (mut one, two) = (Relay::start().await, Relay::start().await);
    let dns = Dns::default();
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let key_b = SecretKey::generate();
    let a = Machine::start("trigkey", &dir_a, SecretKey::generate(), std::slice::from_ref(&one.url), &dns).await;
    let b = Machine::start("gmktec", &dir_b, key_b.clone(), std::slice::from_ref(&one.url), &dns).await;
    network::join(&b.endpoint, &b.paths, &a.invite(Kind::Machine), "gmktec").await.unwrap();
    let ib = b.endpoint.id();
    eventually("a has b's relay", || a.network().member(&ib).is_some_and(|m| m.relays == [one.url.clone()])).await;

    // b restarts on relay two (ETD_RELAYS changed); a hears of it.
    b.endpoint.close().await;
    drop(b);
    let _b = Machine::start("gmktec", &dir_b, key_b, std::slice::from_ref(&two.url), &dns).await;
    eventually("a has b's new relay", || a.network().member(&ib).is_some_and(|m| m.relays == [two.url.clone()])).await;

    // Relay one goes away; a still reaches b, at relay two only.
    one.stop().await;
    let addr = a.network().addr(ib);
    assert_eq!(addr.relay_urls().collect::<Vec<_>>(), vec![&two.url]);
    let conn = tokio::time::timeout(Duration::from_secs(20), a.endpoint.connect(addr, ALPN)).await.unwrap().unwrap();
    assert!(matches!(call(&conn, Request::Ping).await.unwrap(), Response::Pong));
}

/// Our relay goes down: the failover adds the fallback relay (n0's in
/// etd), the machine homes there and is reached there; our relay comes
/// back: the fallback is removed again.
#[tokio::test(flavor = "multi_thread")]
async fn failover_uses_the_fallback_while_ours_is_down() {
    let (mut ours, fallback) = (Relay::start().await, Relay::start().await);
    let dns = Dns::default();
    let dir = tempfile::tempdir().unwrap();
    let m = Machine::start("trigkey", &dir, SecretKey::generate(), std::slice::from_ref(&ours.url), &dns).await;
    let check = Duration::from_millis(300);
    let failover = et_proto::relays::Failover::spawn_with(m.endpoint.clone(), vec![ours.url.clone()], vec![fallback.url.clone()], check);
    tokio::time::sleep(check * 4).await;
    assert!(!failover.active(), "ours is up: no fallback");

    ours.stop().await;
    eventually("the fallback is added", || failover.active()).await;
    // Someone on the fallback relay only reaches the machine there (a
    // connection is enough: requests need pairing). iroh moves the
    // machine's home relay there within seconds; the first tries may time out.
    let other = builder(std::slice::from_ref(&fallback.url), &dns).secret_key(SecretKey::generate()).bind().await.unwrap();
    let at = iroh::EndpointAddr::new(m.endpoint.id()).with_relay_url(fallback.url.clone());
    let mut reached = false;
    for _ in 0..6 {
        if let Ok(Ok(_conn)) = tokio::time::timeout(Duration::from_secs(5), other.connect(at.clone(), ALPN)).await {
            reached = true;
            break;
        }
    }
    assert!(reached, "the machine is reachable at the fallback relay");

    ours.restart().await;
    eventually("the fallback is removed", || !failover.active()).await;
}

/// No relays set: n0's relays and n0's address lookup, as before; the
/// machine's record stays a plain `Member`, and `status.json` says so.
#[tokio::test(flavor = "multi_thread")]
async fn no_relays_set_is_n0_as_before() {
    assert!(et_proto::relays::parse("").unwrap().is_empty());
    let dns = Dns::default();
    let dir = tempfile::tempdir().unwrap();
    let m = Machine::start("trigkey", &dir, SecretKey::generate(), &[], &dns).await;
    assert!(!m.endpoint.address_lookup().unwrap().is_empty(), "n0's address lookup (pkarr, DNS)");
    let me = m.endpoint.id();
    // The watch loop runs (status.json), and leaves the record alone.
    eventually("status.json", || m.paths.status().exists()).await;
    let updated = || etd::config::running_status(&m.paths).unwrap().map(|status| status.updated);
    let first = updated();
    eventually("it went round once more", || updated() > first).await;
    assert!(matches!(m.network().records[&me].state, Record::Member { .. }));
    assert!(m.network().relays().is_empty());
    let status = etd::config::running_status(&m.paths).unwrap().unwrap();
    assert!(status.relays.is_empty());
    // It really is n0: the endpoint looks up n0's names (the lookups fail
    // here, which is what keeps this test offline). This is also the check
    // that the recorder sees n0 contact when there is some.
    eventually("an n0 name is looked up", || !dns.n0().is_empty()).await;
}
