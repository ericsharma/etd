//! `etd lock run` end to end (Board #143): two real `etd lock run` processes,
//! agents on two machines, one lock on the hub's Board. The second waits, and
//! gets the lock when the first holder's session ends (its `SessionEnd`
//! hook), while the first command still runs. Offline iroh endpoints on localhost.
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use et_proto::board::{Ask, Caller, Op, Reply, Who};
use et_proto::locks::LockView;
use et_proto::network::Kind;
use et_proto::{Request, Response, ALPN};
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
        .env("ETD_HOOK_PATIENCE", "20")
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
    let seen = async || locks(&hub_paths).await[0].waiting[0].seen;
    let first = seen().await;
    until("b asks again, twice", async || seen().await > first + 2).await;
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

/// One machine, `hub`, that keeps the Board.
async fn one_hub(home: &Path, paths: &Paths) -> iroh::protocol::Router {
    let hub = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    etd::network::ensure(paths, hub.id(), "hub").unwrap();
    archive_is_hub(paths);
    let env = [("HOME".to_string(), home.display().to_string())].into_iter().collect();
    let router = server::serve(hub.clone(), server::State::new(paths.clone(), env));
    socket(&hub, paths).await;
    router
}

/// Board #268: `xcode` on mac-mini is `mac-mini/xcode`, also for a script
/// that runs inside the run that holds it by its full name.
#[tokio::test(flavor = "multi_thread")]
async fn nested_short_name_inside_full_name_does_not_deadlock() {
    let (home, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let paths = Paths::at(files.path().into());
    let _router = one_hub(home.path(), &paths).await;
    let bin = env!("CARGO_BIN_EXE_etd");
    for (outer, inner) in [("hub/xcode", "xcode"), ("xcode", "hub/xcode"), ("xcode", "xcode")] {
        let script = format!("'{bin}' lock run {inner} -- echo ran");
        let run = etd(files.path(), "a", &["lock", "run", outer, "--", "sh", "-c", &script]).output();
        let out = tokio::time::timeout(Duration::from_secs(20), run).await;
        let out = out.unwrap_or_else(|_| panic!("{inner} inside {outer} waits for itself")).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n", "{inner} inside {outer}");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{inner} inside {outer}");
    }

    // Another machine's lock of that name is another lock.
    let script = format!("echo $ETD_LOCKS; '{bin}' lock run xcode -- sh -c 'echo $ETD_LOCKS'");
    let out = etd(files.path(), "a", &["lock", "run", "mac-mini/xcode", "--", "sh", "-c", &script]).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "mac-mini/xcode\nmac-mini/xcode xcode hub/xcode\n");
    assert!(locks(&paths).await.is_empty());
}

/// Board #268: the Board is every agent's to read, and a command line can
/// hold a token.
#[tokio::test(flavor = "multi_thread")]
async fn the_board_shows_the_program_not_its_arguments() {
    let (home, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let paths = Paths::at(files.path().into());
    let _router = one_hub(home.path(), &paths).await;
    let script = format!("'{}' lock list", env!("CARGO_BIN_EXE_etd"));
    let out = etd(files.path(), "a", &["lock", "run", "deploy", "--", "sh", "-c", &script, "--token=hunter2"]).output().await.unwrap();
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(list.contains("hub/deploy") && list.trim_end().ends_with("· sh"), "{list}");
    assert!(!list.contains("hunter2"), "{list}");
}

/// Board #268: a SIGTERM that comes while the Board gives the lock: the run
/// ends as a stopped command would, gives the lock back, and runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_signal_before_the_command_starts_gives_the_lock_back() {
    let files = tempfile::tempdir().unwrap();
    let paths = Paths::at(files.path().into());
    let etd_socket = local::socket_path(&paths);
    std::fs::create_dir_all(etd_socket.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&etd_socket).unwrap();
    let ran = files.path().join("ran");
    let script = format!("touch '{}'; exec sleep 60", ran.display());
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let run = etd(files.path(), "a", &["lock", "run", "trigkey/deploy", "--", "sh", "-c", &script]).spawn().unwrap();
        let pid = run.id().unwrap() as libc::pid_t;
        let ops = async {
            let mut ops = vec![];
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let Some(Request::Board { json }) = local::receive::<_, Request>(&mut stream).await.unwrap() else { panic!() };
                let op = serde_json::from_str::<Ask>(&json).unwrap().op;
                let done = matches!(op, Op::Unlock { .. });
                let reply = if done {
                    Reply::Ok
                } else {
                    unsafe { libc::kill(pid, signal) };
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Reply::Lock { held: true, lock: LockView { name: "trigkey/deploy".into(), held: None, waiting: vec![] } }
                };
                let answer = Response::Board { json: serde_json::to_string(&reply).unwrap() };
                local::send(&mut stream, &answer).await.unwrap();
                ops.push(op);
                if done {
                    return ops;
                }
            }
        };
        let ops = tokio::time::timeout(Duration::from_secs(15), ops).await.expect("the lock is given back");
        assert!(matches!(&ops[..], [Op::Lock { .. }, Op::Unlock { .. }]), "{ops:?}");
        let (code, said) = tokio::time::timeout(Duration::from_secs(15), stderr(run)).await.unwrap();
        assert_eq!((code, said.as_str()), (Some(128 + signal), ""));
        assert!(!ran.exists(), "the command never ran");
    }
}
