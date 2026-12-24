//! `etd lock run` end to end (Board #143): two real `etd lock run` processes,
//! agents on two machines, one lock on the hub's Board. The second waits, and
//! gets the lock when the first holder's session ends (its `SessionEnd`
//! hook), while the first command still runs. Offline iroh endpoints on localhost.
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use et_proto::board::{Caller, Op, Reply, Who};
use et_proto::network::Kind;
use et_proto::ALPN;
use etd::config::Paths;
use etd::local::Connections;
use etd::{board, local, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};
use tokio::process::{Child, Command};

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

fn archive_is_hub(paths: &Paths) {
    let file = paths.logbook_status();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, r#"{"archives":["hub"]}"#).unwrap();
}

async fn socket(endpoint: &Endpoint, paths: &Paths) {
    let connections = std::sync::Arc::new(Connections::default());
    connections.set_paths(paths.clone());
    local::spawn(endpoint.clone(), paths.clone(), connections);
    let path = local::socket_path(paths);
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The real binary, as an agent in manymux session `session` of the machine
/// whose etd files are `home`.
fn etd(home: &Path, session: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_etd"));
    command
        .args(args)
        .env("ETD_HOME", home)
        .env("CLAUDECODE", "1")
        .env("MM_SESSION", session)
        .env_remove("ETD_SOCKET")
        .env_remove("ETD_BOARD")
        .env_remove("ETD_LOCKS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("not within 15 s: {what}");
}

async fn locks(hub: &Paths) -> Vec<et_proto::locks::LockView> {
    let Reply::Overview { locks, .. } = board::ask_as(hub, Caller::You { project: String::new() }, Op::Overview).await.unwrap() else {
        panic!()
    };
    locks
}

async fn stderr(child: Child) -> (Option<i32>, String) {
    let out = child.wait_with_output().await.unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_second_run_waits_and_gets_the_lock_when_the_first_session_ends() {
    let book = MemoryLookup::new();
    let env = |home: &Path| [("HOME".to_string(), home.display().to_string())].into_iter().collect();
    let (hub_home, hub_files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let hub_paths = Paths::at(hub_files.path().into());
    let hub = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&hub));
    etd::network::ensure(&hub_paths, hub.id(), "hub").unwrap();
    archive_is_hub(&hub_paths);
    let _hub_router = server::serve(hub.clone(), server::State::new(hub_paths.clone(), env(hub_home.path())));
    socket(&hub, &hub_paths).await;

    let (laptop_home, laptop_files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let laptop_paths = Paths::at(laptop_files.path().into());
    let laptop = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&laptop));
    let invite = pair::invite_url(&hub_paths, &local_addr(&hub), "hub", Kind::Machine).unwrap();
    etd::network::join(&laptop, &laptop_paths, &invite, "laptop").await.unwrap();
    archive_is_hub(&laptop_paths);
    let _laptop_router = server::serve(laptop.clone(), server::State::new(laptop_paths.clone(), env(laptop_home.path())));
    socket(&laptop, &laptop_paths).await;

    let work = tempfile::tempdir().unwrap();
    let (a_ran, b_ran) = (work.path().join("a-ran"), work.path().join("b-ran"));

    // laptop/a takes mac-mini/xcode, and its command runs on.
    let a_script = format!("echo \"$ETD_LOCKS\" > '{}'; exec sleep 120", a_ran.display());
    let a = etd(laptop_files.path(), "a", &["lock", "run", "mac-mini/xcode", "--", "sh", "-c", &a_script]).spawn().unwrap();
    until("a runs its command", async || a_ran.exists()).await;
    assert_eq!(std::fs::read_to_string(&a_ran).unwrap().trim(), "mac-mini/xcode", "its command knows it holds the lock");
    let held = locks(&hub_paths).await;
    assert_eq!(held[0].held.as_ref().map(|h| (&h.by, h.machine.as_str())), Some((&Who::Agent("laptop/a".into()), "laptop")));

    // hub/b waits in line.
    let b_script = format!("touch '{}'", b_ran.display());
    let mut b = etd(hub_files.path(), "b", &["lock", "run", "mac-mini/xcode", "--", "sh", "-c", &b_script]).spawn().unwrap();
    until("b is in line", async || locks(&hub_paths).await[0].waiting.iter().any(|w| w.by == Who::Agent("hub/b".into()))).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!b_ran.exists() && b.try_wait().unwrap().is_none(), "b waits while a holds the lock");
    let overview = etd(hub_files.path(), "b", &["board"]).output().await.unwrap();
    let overview = String::from_utf8_lossy(&overview.stdout);
    assert!(overview.contains("mac-mini/xcode") && overview.contains("held by laptop/a") && overview.contains("1. hub/b"), "{overview}");

    // a's session ends (Claude Code's SessionEnd hook, the real binary): b gets the lock and runs.
    let mut hook = etd(laptop_files.path(), "a", &["hook", "claude"]).stdin(Stdio::piped()).spawn().unwrap();
    let event = serde_json::json!({ "hook_event_name": "SessionEnd", "session_id": "0123456789", "cwd": "/" }).to_string();
    tokio::io::AsyncWriteExt::write_all(&mut hook.stdin.take().unwrap(), event.as_bytes()).await.unwrap();
    assert!(hook.wait().await.unwrap().success());
    until("b runs its command", async || b_ran.exists()).await;
    let (code, said) = tokio::time::timeout(Duration::from_secs(15), stderr(b)).await.unwrap();
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("waiting for mac-mini/xcode") && said.contains("is yours now"), "{said}");
    assert!(locks(&hub_paths).await.is_empty(), "b gave it back; a's ended session holds nothing");

    // a's command never died with its lock.
    let mut a = a;
    assert!(a.try_wait().unwrap().is_none());
    a.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_never_stops_the_command() {
    // No etd here: a warning, the command runs, its exit code is the run's.
    let nowhere = tempfile::tempdir().unwrap();
    let run = etd(nowhere.path(), "a", &["lock", "run", "trigkey/deploy", "--", "sh", "-c", "exit 3"]).spawn().unwrap();
    let (code, said) = stderr(run).await;
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("warning") && said.contains("trigkey/deploy is not locked, the command runs"), "{said}");

    // A nested run of a lock this run holds runs at once.
    let mut nested = etd(nowhere.path(), "a", &["lock", "run", "trigkey/deploy", "--", "true"]);
    nested.env("ETD_LOCKS", "mac-mini/xcode trigkey/deploy");
    let (code, said) = stderr(nested.spawn().unwrap()).await;
    assert_eq!((code, said.as_str()), (Some(0), ""));

    // A name a shell would split: refused before anything runs.
    let (code, said) = stderr(etd(nowhere.path(), "a", &["lock", "run", "a b", "--", "true"]).spawn().unwrap()).await;
    assert_ne!(code, Some(0));
    assert!(said.contains("a lock name"), "{said}");
}
