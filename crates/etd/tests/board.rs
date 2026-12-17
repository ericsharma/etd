//! The Board end to end (et-ios docs/PLAN-board.md): an agent on a laptop
//! adds a task for the owner through the laptop's etd; the request goes on to
//! the hub (the Logbook archive), which keeps it and pushes. A device's
//! request is the owner's whatever it says. Offline iroh endpoints on localhost.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use et_proto::board::{Ask, Caller, NewTask, Op, Reply, Who};
use et_proto::network::Kind;
use et_proto::{Response, ALPN};
use etd::board::{self, Source};
use etd::config::Paths;
use etd::local::Connections;
use etd::{local, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

/// What the Logbook capture writes: `hub` is the archive.
fn archive_is_hub(paths: &Paths) {
    let file = paths.logbook_status();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, r#"{"archives":["hub"]}"#).unwrap();
}

fn agent(session: &str) -> Caller {
    Caller::Agent { session: session.into(), claude_session: String::new(), project: "etd".into(), cwd: String::new() }
}

/// This machine's etd socket, as `etd task` uses it.
async fn socket(endpoint: &Endpoint, paths: &Paths) -> Arc<Connections> {
    let connections = Arc::new(Connections::default());
    connections.set_paths(paths.clone());
    local::spawn(endpoint.clone(), paths.clone(), connections.clone());
    let path = local::socket_path(paths);
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    connections
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_and_the_owner_share_one_board() {
    let book = MemoryLookup::new();
    let env = |home: &std::path::Path| [("HOME".to_string(), home.display().to_string())].into_iter().collect();

    let (hub_home, hub_files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let hub_paths = Paths::at(hub_files.path().into());
    let hub = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&hub));
    etd::network::ensure(&hub_paths, hub.id(), "hub").unwrap();
    archive_is_hub(&hub_paths);
    let _hub_router = server::serve(hub.clone(), server::State::new(hub_paths.clone(), env(hub_home.path())));
    let (tx, mut pushes) = tokio::sync::mpsc::unbounded_channel();
    board::set_pushes(&hub_paths, tx);
    socket(&hub, &hub_paths).await;

    let (laptop_home, laptop_files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let laptop_paths = Paths::at(laptop_files.path().into());
    let laptop = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&laptop));
    let invite = pair::invite_url(&hub_paths, &local_addr(&hub), "hub", Kind::Machine).unwrap();
    etd::network::join(&laptop, &laptop_paths, &invite, "laptop").await.unwrap();
    archive_is_hub(&laptop_paths);
    let _laptop_router = server::serve(laptop.clone(), server::State::new(laptop_paths.clone(), env(laptop_home.path())));
    let laptop_connections = socket(&laptop, &laptop_paths).await;

    // An agent on the laptop leaves a task for the owner: kept on the hub, pushed there.
    let task = NewTask {
        title: "Reconnect Spotify".into(),
        body: String::new(),
        project: None,
        for_: Some(Who::You),
        after: vec![],
        refs: vec![],
    };
    let added = board::ask_as(&laptop_paths, agent("work"), Op::Add { task }).await.unwrap();
    assert_eq!(added, Reply::Added { id: 1 });
    let note = tokio::time::timeout(Duration::from_secs(5), pushes.recv()).await.unwrap().unwrap();
    assert_eq!((note.kind.as_str(), note.machine.as_str(), note.session.as_str()), ("board", "laptop", "work"));
    assert_eq!(note.body, "#1 for you: Reconnect Spotify");
    assert!(hub_paths.board().exists(), "saved on the hub");
    assert!(!laptop_paths.board().exists(), "not on the laptop");

    // The owner on the hub sees it, made by laptop/work.
    let Reply::Tasks { tasks } =
        board::ask_as(&hub_paths, Caller::You { project: String::new() }, Op::List { all: false, for_: None, project: None })
            .await
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(tasks[0].by, Who::Agent("laptop/work".into()));

    // A device asks the laptop: the owner, whatever the request says.
    let ask = Ask { by: agent("pretend"), op: Op::Tell { to: "laptop".parse().unwrap(), task: Some(1), text: "done, thanks".into() } };
    let from = Source::Peer { name: "phone", kind: Kind::Device };
    let Response::Board { json } =
        board::handle(&laptop, &laptop_paths, &laptop_connections, from, &serde_json::to_string(&ask).unwrap()).await
    else {
        panic!()
    };
    assert_eq!(serde_json::from_str::<Reply>(&json).unwrap(), Reply::Told { id: 1, to: Who::Agent("laptop/work".into()) });
    let Reply::Inbox { messages } = board::ask_as(&laptop_paths, agent("work"), Op::Inbox { peek: false }).await.unwrap() else { panic!() };
    assert_eq!(messages[0].from, Who::You);

    // A machine that asks a machine without the Board: refused, not sent on again.
    let from = Source::Peer { name: "hub", kind: Kind::Machine };
    let Response::Board { json } =
        board::handle(&laptop, &laptop_paths, &laptop_connections, from, &serde_json::to_string(&ask).unwrap()).await
    else {
        panic!()
    };
    let Reply::Error { error } = serde_json::from_str::<Reply>(&json).unwrap() else { panic!() };
    assert!(error.contains("does not keep the Board"), "{error}");

    // Claude Code's hooks, as it runs them: the real binary, the laptop's etd.
    let hook = |event: serde_json::Value| {
        let home = laptop_files.path().to_path_buf();
        async move {
            let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_etd"))
                .args(["hook", "claude"])
                .env("ETD_HOME", home)
                .env("MM_SESSION", "work")
                .env_remove("ETD_SOCKET")
                .env_remove("ETD_BOARD")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            tokio::io::AsyncWriteExt::write_all(&mut stdin, event.to_string().as_bytes()).await.unwrap();
            drop(stdin);
            let out = child.wait_with_output().await.unwrap();
            assert!(out.status.success(), "a hook always exits 0");
            String::from_utf8(out.stdout).unwrap()
        }
    };
    let start = hook(serde_json::json!({ "hook_event_name": "SessionStart", "session_id": "0123456789", "cwd": "/" })).await;
    let start: serde_json::Value = serde_json::from_str(&start).unwrap();
    let text = start["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(text.contains("You are laptop/work") && text.contains("1 task(s) wait on the owner"), "{text}");

    // The owner's message reaches the agent at its next prompt, once.
    let tell = Op::Tell { to: "laptop/work".parse().unwrap(), task: None, text: "please rebase first".into() };
    board::ask_as(&hub_paths, Caller::You { project: String::new() }, tell).await.unwrap();
    let prompt = hook(serde_json::json!({ "hook_event_name": "UserPromptSubmit", "session_id": "0123456789", "cwd": "/" })).await;
    assert!(prompt.contains("please rebase first") && prompt.contains("not the owner's approval"), "{prompt}");
    let again = hook(serde_json::json!({ "hook_event_name": "UserPromptSubmit", "session_id": "0123456789", "cwd": "/" })).await;
    assert!(again.trim().is_empty(), "{again}");

    // At a stop: a new message keeps the agent going; with none it stops.
    let tell = Op::Tell { to: "laptop/work".parse().unwrap(), task: None, text: "and run the tests".into() };
    board::ask_as(&hub_paths, Caller::You { project: String::new() }, tell).await.unwrap();
    let stop =
        hook(serde_json::json!({ "hook_event_name": "Stop", "session_id": "0123456789", "cwd": "/", "stop_hook_active": false })).await;
    let stop: serde_json::Value = serde_json::from_str(&stop).unwrap();
    assert_eq!(stop["decision"], "block");
    assert!(stop["reason"].as_str().unwrap().contains("and run the tests"));
    let stop =
        hook(serde_json::json!({ "hook_event_name": "Stop", "session_id": "0123456789", "cwd": "/", "stop_hook_active": true })).await;
    assert!(stop.trim().is_empty(), "{stop}");
    let Reply::Overview { agents, .. } = board::ask_as(&hub_paths, Caller::You { project: String::new() }, Op::Overview).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(agents.iter().find(|a| a.agent.name == "laptop/work").unwrap().agent.state, "done");
}
