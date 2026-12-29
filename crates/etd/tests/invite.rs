//! `etd invite` just after etd started: the link must have an address in it
//! (Board #99). The running etd is a `status.json` with this test's pid.
use std::process::Stdio;
use std::time::Duration;

use et_proto::network::Kind;
use et_proto::Ticket;
use etd::config::{self, Paths, Status};
use etd::{network, pair};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayUrl, SecretKey};
use tokio::io::{AsyncBufReadExt, BufReader};

fn write_status(paths: &Paths, addr: EndpointAddr) {
    let status = Status {
        pid: std::process::id(),
        version: "test".into(),
        revision: None,
        host_name: "a1".into(),
        addr,
        tmux: String::new(),
        connected: vec![],
        updated: 0,
        exe: None,
        relays: vec![],
        forward: vec![],
        exposed: vec![],
        proxy: None,
    };
    config::write_json(&paths.status(), &status).unwrap();
}

/// `etd invite --machine --url` as a program, with files in `dir` only.
fn invite(dir: &tempfile::TempDir) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_etd"))
        .args(["invite", "--machine", "--url"])
        .env("ETD_HOME", dir.path())
        .env("ETD_SOCKET", dir.path().join("etd.sock"))
        .env_remove("ETD_RELAYS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn id() -> EndpointAddr {
    EndpointAddr::new(SecretKey::generate().public())
}

fn relay() -> RelayUrl {
    "https://relay.example".parse().unwrap()
}

/// The first status has no address, the next one has the relay: the link
/// waits for it, and stdout is the link alone.
#[tokio::test]
async fn invite_waits_for_the_relay() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().into());
    let addr = id();
    write_status(&paths, addr.clone());
    let mut child = invite(&dir);
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut stderr = String::new();
    while !stderr.contains("waiting for etd") {
        stderr += &lines.next_line().await.unwrap().unwrap_or_else(|| panic!("it did not wait: {stderr}"));
    }
    write_status(&paths, addr.with_relay_url(relay()));
    let out = child.wait_with_output().await.unwrap();
    while let Some(line) = lines.next_line().await.unwrap() {
        stderr += &line;
    }
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let ticket = Ticket::from_url(stdout.trim()).unwrap();
    assert_eq!(ticket.addr.relay_urls().collect::<Vec<_>>(), vec![&relay()], "a link without an address");
}

/// A direct address alone does not end the wait early: the relay, which
/// works from anywhere, comes a moment later. With a relay there is no wait.
#[tokio::test]
async fn a_relay_is_preferred_and_needs_no_wait() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().into());
    let direct = id().with_ip_addr("192.0.2.1:4000".parse().unwrap());
    write_status(&paths, direct.clone());
    let writer = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        write_status(&paths, direct.clone().with_relay_url(relay()));
    };
    let (status, ()) = tokio::join!(pair::status_with_addr(&paths, pair::ADDR_WAIT), writer);
    assert_eq!(status.unwrap().addr.relay_urls().count(), 1);

    // Ready on the first poll: a timeout of zero does not hit.
    let now = tokio::time::timeout(Duration::ZERO, pair::status_with_addr(&paths, pair::ADDR_WAIT)).await;
    now.expect("a normal invite does not wait").unwrap();
}

/// Never an address: an error that says so, and no secret left behind.
#[tokio::test]
async fn no_address_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().into());
    write_status(&paths, id());
    let err = pair::status_with_addr(&paths, Duration::from_millis(300)).await.unwrap_err().to_string();
    assert!(err.contains("no relay and no direct address"), "{err}");
    pair::invite_url(&paths, &id(), "a1", Kind::Machine).unwrap_err();
    assert!(!paths.pending().exists());
}

/// No relay at all (a LAN without internet): the link has the direct
/// addresses, and another machine joins with it, with no address lookup.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_relay_the_direct_address_joins() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (paths_a, paths_b) = (Paths::at(dir_a.path().into()), Paths::at(dir_b.path().into()));
    let bind = || Endpoint::builder(presets::Minimal).alpns(vec![et_proto::ALPN.to_vec()]).bind();
    let (a, b) = (bind().await.unwrap(), bind().await.unwrap());
    network::ensure(&paths_a, a.id(), "a1").unwrap();
    let _router = etd::server::serve(a.clone(), etd::server::State::new(paths_a.clone(), Default::default()));
    let port = a.bound_sockets().iter().find(|s| s.is_ipv4()).unwrap().port();
    write_status(&paths_a, EndpointAddr::new(a.id()).with_ip_addr(([127, 0, 0, 1], port).into()));

    let status = pair::status_with_addr(&paths_a, Duration::from_millis(300)).await.unwrap();
    let url = pair::invite_url(&paths_a, &status.addr, "a1", Kind::Machine).unwrap();
    let signed = tokio::time::timeout(Duration::from_secs(20), network::join(&b, &paths_b, &url, "a2")).await.unwrap().unwrap();
    assert_eq!(signed.network.members().count(), 2);
}

/// release.yml and a person ask the program itself: no etd runs here.
#[test]
fn version_needs_no_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_etd")).arg("--version").env("ETD_HOME", dir.path()).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("etd {}\n", env!("CARGO_PKG_VERSION")));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "it wrote files");
}

/// `etd <args>` as a program, with files in `dir` only: its stdout.
fn etd(dir: &tempfile::TempDir, args: &[&str]) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_etd")).args(args).env("ETD_HOME", dir.path()).output().unwrap();
    assert!(out.status.success(), "etd {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// The bundled CLI says which build it is (Board #394); `--version` stays.
#[test]
fn version_json_names_the_build() {
    let dir = tempfile::tempdir().unwrap();
    let out: serde_json::Value = serde_json::from_str(&etd(&dir, &["version", "--json"])).unwrap();
    assert_eq!(out["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(out["revision"], serde_json::json!(etd::revision::this()), "null when unknown, not left out");
    assert!(out.as_object().unwrap().contains_key("revision"));
    let human = etd(&dir, &["version"]);
    assert!(human.starts_with(&format!("etd {}\nrevision ", env!("CARGO_PKG_VERSION"))), "{human}");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "it wrote files");

    // Built here from git (cargo test in a checkout, as CI): HEAD's commit.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if option_env!("ETD_REVISION").is_none() {
        if let Some(now) = etd::revision::find(&root, None) {
            let commit = |r: &str| r.trim_end_matches(etd::revision::DIRTY).to_string();
            assert_eq!(etd::revision::this().map(commit), Some(commit(&now)), "the commit of this checkout");
        }
    }
}

/// `status.json` as `etd 0.0.51` wrote it (`revision` None), or as this one
/// writes it.
fn write_status_of(dir: &tempfile::TempDir, version: &str, revision: Option<Option<&str>>) {
    let paths = Paths::at(dir.path().into());
    write_status(&paths, id());
    let mut file: serde_json::Value = serde_json::from_slice(&std::fs::read(paths.status()).unwrap()).unwrap();
    file["version"] = version.into();
    match revision {
        None => drop(file.as_object_mut().unwrap().remove("revision")),
        Some(r) => file["revision"] = serde_json::json!(r),
    }
    config::write_json(&paths.status(), &file).unwrap();
}

fn status_json(dir: &tempfile::TempDir) -> serde_json::Value {
    serde_json::from_str(&etd(dir, &["status", "--json"])).unwrap()
}

/// What E.T. for macOS reads: an older daemon has `"revision": null`, and
/// two builds of one version differ by it. Every key of 0.0.51 stays.
#[test]
fn status_json_says_the_daemons_revision() {
    let dir = tempfile::tempdir().unwrap();
    write_status_of(&dir, "0.0.51", None);
    let old = status_json(&dir);
    assert_eq!(old["running"], true);
    assert_eq!(old["version"], "0.0.51");
    assert!(old.as_object().unwrap().contains_key("revision"), "{old}");
    assert_eq!(old["revision"], serde_json::Value::Null);
    let keys = |v: &serde_json::Value| v.as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
    for key in ["running", "pid", "version", "id", "host", "exe", "manager", "connected"] {
        assert!(keys(&old).contains(key), "{key} in {old}");
    }
    assert!(etd(&dir, &["status"]).contains("\nrevision    unknown"), "etd status says it too");

    write_status_of(&dir, "0.0.51", Some(Some("880204c0a1b2c3d4e5f60718293a4b5c6d7e8f90")));
    let first = status_json(&dir);
    write_status_of(&dir, "0.0.51", Some(Some("4e5f61d0a1b2c3d4e5f60718293a4b5c6d7e8f90")));
    let second = status_json(&dir);
    assert_eq!(first["version"], second["version"]);
    assert_ne!(first["revision"], second["revision"]);
    assert_eq!(second["revision"], "4e5f61d0a1b2c3d4e5f60718293a4b5c6d7e8f90");
    assert!(etd(&dir, &["status"]).contains("\nrevision    4e5f61d0a1b2c3d4e5f60718293a4b5c6d7e8f90\n"));
    assert_eq!(keys(&first), keys(&old), "the same keys as with an older daemon");

    // Built without one: written as null, read as null.
    write_status_of(&dir, "0.0.51", Some(None));
    assert_eq!(status_json(&dir)["revision"], serde_json::Value::Null);
}

/// A daemon writes its revision, and a reader without the field skips it.
#[test]
fn status_file_keeps_what_older_readers_read() {
    let file = serde_json::to_value(Status {
        pid: 1,
        version: "0.0.51".into(),
        revision: Some("4e5f61d".into()),
        host_name: "a1".into(),
        addr: id(),
        tmux: String::new(),
        connected: vec![],
        updated: 0,
        exe: None,
        relays: vec![],
        forward: vec![],
        exposed: vec![],
        proxy: None,
    })
    .unwrap();
    assert_eq!(file["revision"], "4e5f61d");
    // 0.0.51's Status had no `deny_unknown_fields`, and neither has this one:
    // each side reads the other's file.
    let mut old = file.clone();
    old.as_object_mut().unwrap().remove("revision");
    let read: Status = serde_json::from_value(old).unwrap();
    assert_eq!((read.version.as_str(), read.revision), ("0.0.51", None));
}
