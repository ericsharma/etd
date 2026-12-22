//! Answering an agent from the app (et-ios docs/PLAN-focus.md §3.4): its
//! question is in the push, and an answer is typed only while it waits.
//!
//! The manymux node has its own socket, config and log directories. The
//! "agent" is a `cat` in one of its sessions, with a Claude pid file and a
//! transcript in a temporary home.
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::logbook::capture;
use etd::{events, mm, network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::{presets, Connection};
use iroh::{Endpoint, EndpointAddr};

/// A manymux node on its own socket, with `bin/mm` always passing it.
struct Node {
    dir: tempfile::TempDir,
    child: Child,
}

impl Node {
    /// None: no `mm` on this machine.
    fn start() -> Option<Self> {
        let real = std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join("mm")).find(|p| p.is_file())?;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mm.sock");
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        let mm = dir.path().join("bin/mm");
        std::fs::write(&mm, format!("#!/bin/sh\nexec '{}' --socket '{}' \"$@\"\n", real.display(), socket.display())).unwrap();
        std::fs::set_permissions(&mm, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut node = Command::new(&mm);
        node.args(["daemon", "--no-notify"]).envs(Self::env(dir.path())).env_remove("TMUX").stdout(Stdio::null()).stderr(Stdio::null());
        let node = Self { child: node.spawn().unwrap(), dir };
        for _ in 0..100 {
            if socket.exists() {
                return Some(node);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("test node did not start");
    }

    fn env(dir: &Path) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap())),
            ("MM_CONFIG_DIR".into(), dir.join("config").display().to_string()),
            ("XDG_STATE_HOME".into(), dir.join("state").display().to_string()),
            ("ETD_MM_SOCKET".into(), dir.join("mm.sock").display().to_string()),
        ]
    }

    fn session(&self, name: &str, script: &str) {
        let mut new = Command::new(self.dir.path().join("bin/mm"));
        new.args(["new", "-d", "-n", name, "sh", "-c", script]).envs(Self::env(self.dir.path())).env_remove("TMUX").stdin(Stdio::null());
        let out = new.output().unwrap();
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

struct Member {
    endpoint: Endpoint,
    paths: Paths,
    env: etd::tmux::Env,
    state: Arc<server::State>,
    dir: tempfile::TempDir,
    _router: iroh::protocol::Router,
}

impl Member {
    async fn start(name: &str, book: &MemoryLookup, extra: Vec<(String, String)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        network::ensure(&paths, endpoint.id(), name).unwrap();
        let skip = ["TMUX", "TMUX_PANE", "CLAUDE_CONFIG_DIR"];
        let mut env: etd::tmux::Env = std::env::vars().filter(|(k, _)| !skip.contains(&k.as_str())).collect();
        env.extend(extra);
        env.insert("HOME".into(), dir.path().display().to_string());
        let state = server::State::new(paths.clone(), env.clone());
        let router = server::serve(endpoint.clone(), state.clone());
        Self { endpoint, paths, env, state, dir, _router: router }
    }
}

async fn ask(conn: &Connection, request: Request) -> Response {
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &request).await.unwrap();
    send.finish().unwrap();
    read_frame(&mut recv).await.unwrap().unwrap()
}

async fn wait_for(path: &Path, text: &str) -> String {
    let mut seen = String::new();
    for _ in 0..80 {
        seen = std::fs::read_to_string(path).unwrap_or_default();
        if seen.contains(text) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    seen
}

fn says(id: &str, text: &str) -> String {
    let content = serde_json::json!([{"type": "text", "text": text}]);
    serde_json::json!({"type": "assistant", "uuid": id, "message": {"stop_reason": "end_turn", "content": content}}).to_string() + "\n"
}

fn prompt(text: &str) -> String {
    serde_json::json!({"type": "user", "uuid": "p", "message": {"content": text}}).to_string() + "\n"
}

fn append(path: &Path, text: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_question_is_pushed_and_answered_once() {
    let Some(node) = Node::start() else {
        eprintln!("skipped: no `mm` on PATH");
        return;
    };
    let book = MemoryLookup::new();
    // trigkey sends pushes; gmktec has the agent.
    let trigkey = Member::start("trigkey", &book, vec![]).await;
    let notes = trigkey.dir.path().join("notes");
    let command = format!("echo \"$ETD_KIND|$ETD_MACHINE|$ETD_SESSION|$ETD_CATEGORY|$ETD_ASK|$ETD_BODY\" >> '{}'", notes.display());
    trigkey.state.set_notify_command(command);
    let gmktec = Member::start("gmktec", &book, Node::env(node.dir.path())).await;
    let url = pair::invite_url(&trigkey.paths, &local_addr(&trigkey.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    let phone = Member::start("phone", &book, vec![]).await;
    network::admit(&gmktec.paths, gmktec.endpoint.id(), phone.endpoint.id(), "phone", Kind::Device).unwrap();
    let follower = tokio::spawn(events::follow(gmktec.state.clone()));
    tokio::time::sleep(Duration::from_millis(800)).await;

    // The agent: `cat` keeps what is typed. The bell rings after 2 s.
    let typed = gmktec.dir.path().join("typed");
    node.session("claude", &format!("(sleep 2; printf '\\a') & cat > '{}'; true", typed.display()));
    let leader = mm::sessions(&gmktec.env).await.unwrap()[0].1;
    let mut cat = None;
    for _ in 0..50 {
        cat = Command::new("ps").args(["-A", "-o", "pid=,ppid=,comm="]).output().ok().and_then(|out| {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.lines().find_map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                (w[1] == leader.to_string() && w[2].ends_with("cat")).then(|| w[0].parse::<u32>().unwrap())
            })
        });
        if cat.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let cat = cat.expect("cat under sh");
    assert_eq!(capture::parents(&gmktec.env).await.unwrap()[&cat], leader);
    let home = gmktec.dir.path().join(".claude");
    let id = "23eba963-d720-4ef2-be81-4c77fa6c9f7b";
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    std::fs::create_dir_all(home.join("projects/x")).unwrap();
    let transcript: PathBuf = home.join(format!("projects/x/{id}.jsonl"));
    append(&transcript, &(prompt("fix it") + &says("u1", "Fixed, all tests pass.\n\nWant me to push it?")));
    let pid_file = format!(r#"{{"pid":{cat},"sessionId":"{id}","cwd":"/","status":"idle"}}"#);
    std::fs::write(home.join(format!("sessions/{cat}.json")), pid_file).unwrap();

    let seen = wait_for(&notes, "u1").await;
    assert_eq!(seen.trim(), "bell|gmktec|claude|ask-yes|u1|Want me to push it?");

    let conn = phone.endpoint.connect(local_addr(&gmktec.endpoint), ALPN).await.unwrap();
    let answer = |ask_id: &str, text: &str| Request::Answer { session: "claude".into(), ask_id: ask_id.into(), text: text.into() };
    // An old card: nothing is typed.
    assert_eq!(ask(&conn, answer("u0", "Yes")).await, Response::Answered { typed: false });
    // An agent's machine does not speak for the owner.
    let machine = trigkey.endpoint.connect(local_addr(&gmktec.endpoint), ALPN).await.unwrap();
    assert!(matches!(ask(&machine, answer("u1", "Yes")).await, Response::Error(_)));
    // Two devices at the same moment: one answer.
    let (one, two) = tokio::join!(ask(&conn, answer("u1", "Yes, to\nmain")), ask(&conn, answer("u1", "Yes")));
    let (yes, no) = (Response::Answered { typed: true }, Response::Answered { typed: false });
    let line = if one == yes { "Yes, to main\n" } else { "Yes\n" };
    assert!((one == yes && two == no) || (one == no && two == yes), "{one:?} {two:?}");
    assert_eq!(wait_for(&typed, "\n").await, line);

    // A new question, answered in the terminal first.
    append(&transcript, &(prompt("Yes, to main") + &says("u2", "Pushed. Should I deploy it?") + &prompt("no")));
    assert_eq!(ask(&conn, answer("u2", "Yes")).await, Response::Answered { typed: false });
    assert_eq!(std::fs::read_to_string(&typed).unwrap(), line);
    let none = Request::Answer { session: "gone".into(), ask_id: "u2".into(), text: "Yes".into() };
    assert!(matches!(ask(&conn, none).await, Response::Error(e) if e.contains("no session named gone")));
    follower.abort();
}
