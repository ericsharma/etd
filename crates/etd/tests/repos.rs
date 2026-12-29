//! One repository on two machines (etd `repos.rs`): a push on one is on the
//! other a moment later, without a fetch on a timer. Real git, the real etd
//! binary for the request between the machines, offline iroh endpoints.
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use et_proto::board::{Caller, Op, Reply, GONE};
use et_proto::network::Kind;
use et_proto::repos::{CheckoutView, State};
use et_proto::ALPN;
use etd::config::Paths;
use etd::local::Connections;
use etd::tmux::Env;
use etd::{board, local, network, pair, repos, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

struct Machine {
    endpoint: Endpoint,
    paths: Paths,
    home: PathBuf,
    env: Env,
    connections: Arc<Connections>,
    _router: iroh::protocol::Router,
}

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

impl Machine {
    /// `world/<name>` is its home folder. It joins `hub`'s network, or makes one.
    async fn start(world: &Path, name: &'static str, book: &MemoryLookup, hub: Option<&Machine>) -> Machine {
        let (home, files) = (world.join(name), world.join(format!("{name}-etd")));
        std::fs::create_dir_all(&home).unwrap();
        let home = home.canonicalize().unwrap();
        let config = format!(
            "[user]\n name = t\n email = t@t\n[init]\n defaultBranch = main\n[url \"{}/\"]\n insteadOf = https://example.test/\n",
            world.display()
        );
        std::fs::write(home.join(".gitconfig"), config).unwrap();
        let bin = Path::new(env!("CARGO_BIN_EXE_etd")).parent().unwrap().display().to_string();
        let mut env: Env = std::env::vars().filter(|(k, _)| !k.starts_with("GIT_") && !k.starts_with("ETD_")).collect();
        env.insert("PATH".into(), format!("{bin}:{}", std::env::var("PATH").unwrap()));
        env.insert("HOME".into(), home.display().to_string());
        env.insert("ETD_HOME".into(), files.display().to_string());
        env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
        env.remove("CLAUDECODE");

        let paths = Paths::at(files);
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        match hub {
            None => drop(network::ensure(&paths, endpoint.id(), name).unwrap()),
            Some(hub) => {
                network::ensure(&paths, endpoint.id(), name).unwrap();
                let invite = pair::invite_url(&hub.paths, &local_addr(&hub.endpoint), "hub", Kind::Machine).unwrap();
                network::join(&endpoint, &paths, &invite, name).await.unwrap();
            }
        }
        // The hub keeps the Board: it is the Logbook archive.
        let status = paths.logbook_status();
        std::fs::create_dir_all(status.parent().unwrap()).unwrap();
        std::fs::write(status, r#"{"archives":["hub"]}"#).unwrap();
        let router = server::serve(endpoint.clone(), server::State::new(paths.clone(), env.clone()));
        board::set_env(&paths, env.clone());
        let connections = Arc::new(Connections::default());
        connections.set_paths(paths.clone());
        local::spawn(endpoint.clone(), paths.clone(), connections.clone());
        while !local::socket_path(&paths).exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Machine { endpoint, paths, home, env, connections, _router: router }
    }

    /// A shell on it, in its `~/app` when there is one.
    async fn sh(&self, script: &str) -> String {
        let app = self.home.join("app");
        let dir = if app.exists() { app } else { self.home.clone() };
        let out =
            tokio::process::Command::new("sh").args(["-ec", script]).current_dir(dir).env_clear().envs(&self.env).output().await.unwrap();
        assert!(out.status.success(), "{script}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// What the Board says about this machine's `app`.
    async fn app(&self, name: &str) -> CheckoutView {
        let you = Caller::You { project: String::new() };
        let Reply::Repos { repos } = board::ask_as(&self.paths, you, Op::Repos).await.unwrap() else { panic!() };
        repos[0].checkouts.iter().find(|c| c.machine == name).unwrap().clone()
    }
}

async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..150 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not in 15 s: {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_on_one_machine_is_on_the_other_a_moment_later() {
    let world = tempfile::tempdir().unwrap();
    let book = MemoryLookup::new();
    let hub = Machine::start(world.path(), "hub", &book, None).await;
    let laptop = Machine::start(world.path(), "laptop", &book, Some(&hub)).await;
    tokio::spawn(board::syncs(hub.endpoint.clone(), hub.paths.clone(), hub.connections.clone()));
    hub.sh("git init -q --bare ../app.git; git clone -q https://example.test/app.git 2>&1").await;
    hub.sh("echo 1 > a; git add a; git commit -qm one; git push -q origin main").await;
    laptop.sh("git clone -q https://example.test/app.git").await;

    // The hub's etd runs, before another machine has said what it has. It
    // fetches only at its start here: all that follows comes from the pushes.
    tokio::spawn(repos::run(hub.paths.clone(), hub.env.clone(), hub.home.clone(), Duration::from_millis(100), Duration::from_secs(3600)));
    eventually("the hub's first round", async || hub.sh("etd repos sync app").await.contains("no other machine has this repository")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    laptop.sh("etd repos sync app").await;
    eventually("both are level", async || laptop.sh("etd repos").await == "app  level: hub, laptop").await;

    let head = "git rev-parse HEAD";
    hub.sh("echo 2 >> a; git commit -qam two; git push -q origin main").await;
    let two = hub.sh(head).await;
    eventually("the laptop has the hub's push", async || laptop.sh(head).await == two).await;

    // The other way round, from a worktree: the checkouts of both follow.
    laptop
        .sh("git worktree add -q --detach ../app-topic; cd ../app-topic; echo 3 >> a; git commit -qam three; git push -q origin HEAD:main")
        .await;
    let three = laptop.sh("cd ../app-topic; git rev-parse HEAD").await;
    assert!(laptop.sh("etd repos sync").await.contains("app: level with origin, moved forward by 1"));
    eventually("the hub has the laptop's push", async || hub.sh(head).await == three).await;

    // An agent at work in the laptop's folder: nothing moves under it, until
    // it asks itself.
    let agent = Caller::Agent {
        session: "work".into(),
        claude_session: String::new(),
        project: "app".into(),
        cwd: laptop.home.join("app").display().to_string(),
    };
    let state =
        |state: &str| board::ask_as(&laptop.paths, agent.clone(), Op::Seen { state: state.into(), about: String::new(), messages: false });
    state("working").await.unwrap();
    hub.sh("echo 4 >> a; git commit -qam four; git push -q origin main").await;
    eventually("the laptop fetched it", async || hub.app("laptop").await.state == State::Behind).await;
    let app = hub.app("laptop").await;
    assert_eq!((app.text.as_str(), app.agents, app.fix), ("1 commit behind", vec!["laptop/work".to_string()], false));
    assert_eq!(laptop.sh("etd repos sync app").await, "app: 1 commit behind; not moved: laptop/work at work there");
    assert_eq!(laptop.sh(head).await, three);
    assert_eq!(laptop.sh("CLAUDECODE=1 MM_SESSION=work etd repos sync app").await, "app: level with origin, moved forward by 1");
    assert_eq!(laptop.sh(head).await, hub.sh(head).await);

    // Its session ends, and leaves work there: it stays, the Board says so,
    // and the next agent hears it.
    state(GONE).await.unwrap();
    laptop.sh("echo mine > a").await;
    hub.sh("echo 5 > b; git add b; git commit -qm five; git push -q origin main").await;
    eventually("the Board shows it", async || hub.app("laptop").await.text == "1 commit behind, 1 file changed").await;
    assert!(hub.app("laptop").await.fix);
    assert!(hub.sh("etd repos").await.contains("laptop: 1 commit behind, 1 file changed\n"));
    let start = r#"{"hook_event_name":"SessionStart","source":"startup","session_id":"s","cwd":"'"$PWD"'"}"#;
    let told = laptop.sh(&format!("echo '{start}' | ETD_HOOK_PATIENCE=20 MM_SESSION=new etd hook claude")).await;
    assert!(told.contains("not level with origin: 1 commit behind, 1 file changed"), "{told}");
    assert_eq!(laptop.sh("cat a").await, "mine");
}
