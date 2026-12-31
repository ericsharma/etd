//! Pushes across the network (N4): a bell on one machine runs the push
//! command on another, and "the app is open" holds pushes back.
//!
//! Isolation: the manymux node has its own socket, config and log
//! directories; endpoints are offline and find each other in memory.
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::{now_secs, Paths};
use etd::{events, network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, SecretKey};

#[path = "../src/testing.rs"]
mod testing;
#[path = "support/tools.rs"]
mod tools;
#[path = "support/wait.rs"]
mod wait;
use wait::until;

/// A manymux node on its own socket, with `bin/mm` always passing it.
struct Node {
    dir: tempfile::TempDir,
    child: Child,
}

impl Node {
    fn start(real: &Path) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mm.sock");
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let mm = dir.path().join("bin/mm");
        testing::script(&dir.path().join("bin"), "mm", &format!("exec '{}' --socket '{}' \"$@\"", real.display(), socket.display()));
        let child = Command::new(&mm)
            .args(["daemon", "--no-notify"])
            .envs(Self::env_of(dir.path()))
            .env_remove("TMUX")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(socket.exists(), "test node did not start");
        Self { dir, child }
    }

    fn env_of(dir: &Path) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap())),
            ("MM_CONFIG_DIR".into(), dir.join("config").display().to_string()),
            ("XDG_STATE_HOME".into(), dir.join("state").display().to_string()),
            ("ETD_MM_SOCKET".into(), dir.join("mm.sock").display().to_string()),
        ]
    }

    fn ring(&self, name: &str) {
        self.run(name, "sleep 1; printf '\\a'; sleep 3");
    }

    /// `ring(name)` is over: its session ended, 3 s after the bell.
    fn rang(&self, name: &str) -> bool {
        let out = Command::new(self.dir.path().join("bin/mm"))
            .arg("ls")
            .envs(Self::env_of(self.dir.path()))
            .env("MM_SSH", "false")
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "mm ls: {}", String::from_utf8_lossy(&out.stderr));
        !String::from_utf8_lossy(&out.stdout).contains(name)
    }

    fn run(&self, name: &str, script: &str) {
        let out = Command::new(self.dir.path().join("bin/mm"))
            .args(["new", "-d", "-n", name, "sh", "-c", script])
            .envs(Self::env_of(self.dir.path()))
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "mm new: {}", String::from_utf8_lossy(&out.stderr));
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

struct Machine {
    endpoint: Endpoint,
    paths: Paths,
    state: Arc<server::State>,
    _dir: tempfile::TempDir,
    _router: iroh::protocol::Router,
}

impl Machine {
    async fn start(name: &str, book: &MemoryLookup, env: Vec<(String, String)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let mut full: etd::tmux::Env = std::env::vars().filter(|(k, _)| k != "TMUX" && k != "TMUX_PANE").collect();
        full.extend(env);
        full.insert("HOME".into(), dir.path().display().to_string());
        let state = server::State::new(paths.clone(), full);
        let router = server::serve(endpoint.clone(), state.clone());
        Self { endpoint, paths, state, _dir: dir, _router: router }
    }
}

async fn wait_for(path: &Path, text: &str) -> String {
    let mut seen = String::new();
    for _ in 0..100 {
        seen = std::fs::read_to_string(path).unwrap_or_default();
        if seen.contains(text) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    seen
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bell_on_one_machine_is_pushed_by_another() {
    let Some(real) = tools::mm() else {
        return;
    };
    let node = Node::start(&real);
    let book = MemoryLookup::new();
    // trigkey sends pushes (it has the command); gmktec has the sessions.
    let hub = Machine::start("trigkey", &book, vec![]).await;
    let notes = hub._dir.path().join("notes");
    hub.state.set_notify_command(format!("echo \"$ETD_KIND|$ETD_MACHINE|$ETD_SESSION\" >> '{}'", notes.display()));
    let gmktec = Machine::start("gmktec", &book, Node::env_of(node.dir.path())).await;
    let url = pair::invite_url(&hub.paths, &local_addr(&hub.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    let follower = tokio::spawn(events::follow(gmktec.state.clone()));
    until("gmktec follows its node", async || gmktec.state.follows()).await;

    // gmktec's bell reaches trigkey's push command, under the network name.
    node.ring("first");
    let seen = wait_for(&notes, "bell|gmktec|first").await;
    assert!(seen.contains("bell|gmktec|first"), "notes: {seen:?}");

    // A phone says the app is open: no push for the next bell.
    let phone = Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).address_lookup(book.clone()).bind().await.unwrap();
    network::admit(&hub.paths, hub.endpoint.id(), phone.id(), "iPhone", Kind::Device).unwrap();
    let conn = phone.connect(hub.endpoint.id(), ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Foreground { until: now_secs() + 60 }).await.unwrap();
    send.finish().unwrap();
    assert_eq!(read_frame::<Response>(&mut recv).await.unwrap(), Some(Response::Pong));
    node.ring("second");
    // Its bell is over when the one after it is pushed: the app is closed then.
    until("the second bell rang", async || node.rang("second")).await;
    let conn = phone.connect(hub.endpoint.id(), ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::Foreground { until: 0 }).await.unwrap();
    send.finish().unwrap();
    assert_eq!(read_frame::<Response>(&mut recv).await.unwrap(), Some(Response::Pong));
    node.ring("third");
    let after = wait_for(&notes, "bell|gmktec|third").await;
    assert!(after.contains("third"), "notes: {after:?}");
    assert!(!after.contains("second"), "pushed while the app was open: {after:?}");

    follower.abort();
}

/// A program that rings all the time is one push now and then, not one each
/// time; and a push command that hangs here does not hold up the other
/// machine's, which is the one that reaches the phone.
#[tokio::test(flavor = "multi_thread")]
async fn a_storm_of_bells_is_few_pushes_and_a_slow_command_holds_up_nobody() {
    let Some(real) = tools::mm() else {
        return;
    };
    let node = Node::start(&real);
    let book = MemoryLookup::new();
    let hub = Machine::start("trigkey", &book, vec![]).await;
    let notes = hub._dir.path().join("notes");
    hub.state.set_notify_command(format!("echo \"$ETD_KIND|$ETD_SESSION|$ETD_BODY\" >> '{}'", notes.display()));
    let gmktec = Machine::start("gmktec", &book, Node::env_of(node.dir.path())).await;
    gmktec.state.set_notify_command("sleep 25".into());
    let url = pair::invite_url(&hub.paths, &local_addr(&hub.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    let follower = tokio::spawn(events::follow(gmktec.state.clone()));
    until("gmktec follows its node", async || gmktec.state.follows()).await;

    // 30 notes in some 3 s, each with its number.
    node.run("storm", "sleep 1; for i in $(seq 1 30); do printf '\\033]9;note %s\\007' $i; sleep 0.1; done; sleep 20");
    let seen = wait_for(&notes, "|storm|").await;
    assert!(seen.contains("|storm|"), "the other machine waits for the command here: {seen:?}");
    // The last one says how it stands now.
    let seen = wait_for(&notes, "note 30").await;
    assert!(seen.contains("note 30"), "{seen:?}");
    let count = seen.lines().filter(|l| l.starts_with("notify|storm|")).count();
    assert!((2..=3).contains(&count), "{count} pushes: {seen}");
    follower.abort();
}

/// Watch for this (et-ios Board #353): text that comes in a session's output
/// after the watch is one push that names the session, from the machine
/// with the push command; the same text on its screen before is none. A
/// watch ends with its session, and a new session of the same name gets
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_watch_is_one_push_for_new_output_of_one_session() {
    use et_proto::watch::{Reply, State as Standing};
    let Some(real) = tools::mm() else {
        return;
    };
    let node = Node::start(&real);
    let book = MemoryLookup::new();
    let hub = Machine::start("trigkey", &book, vec![]).await;
    let notes = hub._dir.path().join("notes");
    hub.state.set_notify_command(format!("echo \"$ETD_KIND|$ETD_MACHINE|$ETD_SESSION|$ETD_BODY\" >> '{}'", notes.display()));
    let gmktec = Machine::start("gmktec", &book, Node::env_of(node.dir.path())).await;
    let url = pair::invite_url(&hub.paths, &local_addr(&hub.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    let ask = async |json: String| match etd::watch::serve(&gmktec.state, Kind::Device, &json).await {
        Response::Watch { json } => serde_json::from_str::<Reply>(&json).unwrap(),
        other => panic!("{other:?}"),
    };
    let list = async || match ask(r#"{"op":"list"}"#.into()).await {
        Reply::Watches { watches } => watches,
        other => panic!("{other:?}"),
    };
    let flag = node.dir.path().join("go");
    node.run("server", &format!("echo 'Listening on before'; while [ ! -f '{}' ]; do sleep 0.1; done; printf '\\033[32mListening\\033[0m on :5173\\n'; sleep 30", flag.display()));
    until("the server's first line is on its screen", async || {
        etd::watch::started_of(&gmktec.state, "server").await.ok().flatten().is_some()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = etd::watch::started_of(&gmktec.state, "server").await.unwrap().unwrap();
    let add = format!(r#"{{"op":"add","session":"server","started":{started},"text":"Listening on"}}"#);
    let Reply::Added { watch } = ask(add).await else { panic!("not added") };
    // On its screen before: nothing yet.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(list().await[0].state, Standing::Watching);
    std::fs::write(&flag, "").unwrap();
    let seen = wait_for(&notes, "notify|gmktec|server|").await;
    assert!(seen.contains("notify|gmktec|server|Listening on :5173"), "notes: {seen:?}");
    until("the watch matched", async || list().await.iter().any(|w| w.id == watch.id && w.state == Standing::Matched)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(std::fs::read_to_string(&notes).unwrap().lines().count(), 1, "one push");

    // A watch ends with its session; a new one of that name has no watch.
    let done = node.dir.path().join("done");
    node.run("again", &format!("while [ ! -f '{}' ]; do sleep 0.1; done", done.display()));
    until("again runs", async || etd::watch::started_of(&gmktec.state, "again").await.ok().flatten().is_some()).await;
    let first = etd::watch::started_of(&gmktec.state, "again").await.unwrap().unwrap();
    let add = format!(r#"{{"op":"add","session":"again","started":{first},"text":"never seen"}}"#);
    let Reply::Added { watch: again } = ask(add.clone()).await else { panic!("not added") };
    std::fs::write(&done, "").unwrap();
    until("the watch ended with its session", async || list().await.iter().any(|w| w.id == again.id && w.state == Standing::Ended)).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    node.run("again", "echo 'never seen'; sleep 5");
    until("the new again runs", async || etd::watch::started_of(&gmktec.state, "again").await.ok().flatten().is_some()).await;
    let second = etd::watch::started_of(&gmktec.state, "again").await.unwrap().unwrap();
    assert_ne!(second, first, "the new session started at another time");
    assert!(matches!(ask(add).await, Reply::Error { .. }), "the old session's watch is not the new one's");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!std::fs::read_to_string(&notes).unwrap().contains("again"), "pushed for the new session");
}
