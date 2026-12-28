//! Live sessions end to end (etd 006): an in-process etd, a fake agent, two
//! of the owner's devices through et-link, and another machine.
//!
//! The agent is a process of its own called `pi` (this test binary again:
//! `fake_pi`), because etd asks the kernel who connects. The test speaks for
//! it, or etd's real extension does under `node` (`the_extension_…`). The
//! manymux node is a list. Nothing here is Pi itself, a model or a login.
use std::io::{BufRead, Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use et_link::{Link, LinkError, LiveCommand, LiveCommandState, LiveError, LiveFeed, LiveSession, LiveSnapshot, LiveUpdate, RemoteHost};
use et_proto::live::{Answer, Reply};
use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::server;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use serde_json::{json, Value};

#[path = "../../etd/tests/support/wait.rs"]
mod wait;
use wait::until;
#[path = "live/managed.rs"]
mod managed;

/// Nobody waits for it when the test passes.
const LONG: Duration = Duration::from_secs(60);
const SECRET: &str = "ghp_a1B2c3D4e5F6g7H8i9J0kLmNoPqRsTuVwXyZ";
const ID: &str = "01a2b58a-3c7f-76da-a73d-043ee4c1e37e";

/// Whether PATH has this version of `node` or a later one. If not, it says
/// that the test is skipped.
fn has_node(major: u32, minor: u32) -> bool {
    let version = Command::new("node").arg("--version").output().map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    let version = version.unwrap_or_default();
    let mut parts = version.trim().trim_start_matches('v').split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    let there = (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (major, minor);
    if !there {
        eprintln!("skipped: no node {major}.{minor} or later on PATH ({version:?})");
    }
    there
}

/// The agent's process: what the test says goes to etd's socket, and back.
#[test]
#[ignore = "the fake agent of the other tests"]
fn fake_pi() {
    let Some(path) = std::env::var_os("FAKE_PI_SOCKET") else { return };
    let mut socket = std::os::unix::net::UnixStream::connect(path).unwrap();
    let mut from_etd = socket.try_clone().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut out = std::io::stdout().lock();
        while let Ok(n @ 1..) = from_etd.read(&mut buf) {
            out.write_all(&buf[..n]).unwrap();
            out.flush().unwrap();
        }
        writeln!(out, "{{\"t\":\"closed\"}}").unwrap();
        out.flush().unwrap();
        // It lives on without etd, as Pi does.
        std::thread::park();
    });
    for line in std::io::stdin().lock().lines() {
        let _ = socket.write_all((line.unwrap() + "\n").as_bytes());
    }
    std::process::exit(0);
}

/// A process that speaks JSON lines. Killed when dropped.
struct Agent {
    child: Child,
    stdin: ChildStdin,
    said: Arc<Mutex<Vec<Value>>>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Agent {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let said: Arc<Mutex<Vec<Value>>> = Arc::default();
        let hear = said.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                // Not the test harness's own lines.
                hear.lock().unwrap().extend(serde_json::from_str::<Value>(&line).ok().filter(Value::is_object));
            }
        });
        Self { child, stdin, said }
    }

    /// Under the name `program`.
    fn fake(host: &Host, program: &str) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg0(program).args(["fake_pi", "--exact", "--ignored", "--nocapture"]).env("FAKE_PI_SOCKET", host.socket());
        Self::spawn(&mut command)
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn says(&mut self, line: Value) {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn hello(&self) -> Value {
        let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        json!({"t": "hello", "v": 1, "etd": 1, "mode": "tui", "can": ["prompt", "steer", "follow_up", "stop", "answer"], "pid": self.pid(),
            "started": started, "session_id": ID, "session_file": null, "leaf": "e1", "cwd": "/w"})
    }

    fn all(&self, kind: &str) -> Vec<Value> {
        self.said.lock().unwrap().iter().filter(|v| v["t"] == kind).cloned().collect()
    }

    /// The first line of `kind`.
    async fn hears(&self, kind: &str) -> Value {
        until(&format!("the agent hears {kind}"), async || !self.all(kind).is_empty()).await;
        self.all(kind).remove(0)
    }
}

/// The manymux sessions here: name, and leader's pid.
type Sessions = Arc<Mutex<Vec<(String, u32)>>>;

/// A manymux node that only lists.
fn node(path: &Path, sessions: Sessions) {
    use manymux::proto::{self as mp, tag, FrameReader};
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (read, mut write) = stream.into_split();
            let mut reader = FrameReader::new(read);
            let Ok(Some(request)) = reader.next().await else { continue };
            let Ok(mp::Request::List) = mp::decode::<mp::Request>(&request.body) else { continue };
            let info = |(name, pid): &(String, u32)| mp::SessionInfo {
                name: name.clone(),
                title: String::new(),
                command: String::new(),
                pid: *pid,
                size: mp::Size::new(80, 24),
                attached: 0,
                idle: 0,
                bells: 0,
                started: SystemTime::now(),
                node: String::new(),
            };
            let list = sessions.lock().unwrap().iter().map(info).collect();
            let _ = mp::write_msg(&mut write, tag::RESPONSE, &mp::Response::Sessions(list)).await;
        }
    });
}

/// A machine with etd, its extension for Pi, and manymux.
struct Host {
    endpoint: Endpoint,
    paths: Paths,
    env: etd::tmux::Env,
    sessions: Sessions,
    dir: Arc<tempfile::TempDir>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    state: Arc<server::State>,
    _router: iroh::protocol::Router,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|task| task.abort());
    }
}

impl Host {
    async fn start() -> Self {
        Self::start_as(false).await
    }

    /// `archive`: it keeps the Logbook.
    async fn start_as(archive: bool) -> Self {
        let dir = Arc::new(tempfile::tempdir().unwrap());
        let env: etd::tmux::Env = [
            ("HOME".to_string(), dir.path().display().to_string()),
            // `bin` is empty but for the tests of managed sessions.
            ("PATH".to_string(), format!("{}:{}", dir.path().join("bin").display(), std::env::var("PATH").unwrap())),
            ("ETD_MM_SOCKET".to_string(), dir.path().join("mm.sock").display().to_string()),
        ]
        .into();
        etd::logbook::pi::setup(Some("--write"), &env).unwrap();
        let sessions = Sessions::default();
        node(&dir.path().join("mm.sock"), sessions.clone());
        Self::etd("etd", dir, env, sessions, archive).await
    }

    /// etd stops, and another one starts in its place.
    async fn restart(&mut self) {
        self.tasks.iter().for_each(|task| task.abort());
        until("etd's side is gone", async || std::os::unix::net::UnixStream::connect(self.socket()).is_err()).await;
        *self = Self::etd("etd-again", self.dir.clone(), self.env.clone(), self.sessions.clone(), false).await;
    }

    async fn etd(state: &str, dir: Arc<tempfile::TempDir>, env: etd::tmux::Env, sessions: Sessions, archive: bool) -> Self {
        let paths = Paths::at(dir.path().join(state));
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        etd::network::ensure(&paths, endpoint.id(), "trigkey").unwrap();
        etd::logbook::save_settings(&paths, &etd::logbook::Settings { archive, ..Default::default() }).unwrap();
        let state = server::State::new(paths.clone(), env.clone());
        let router = server::serve(endpoint.clone(), state.clone());
        let watched = endpoint.clone();
        let watching = state.clone();
        let tasks = vec![
            tokio::spawn(etd::logbook::run(state.clone())),
            tokio::spawn(etd::live::run(state.clone())),
            tokio::spawn(async move {
                let _ = server::watch(watched, watching, "test".into()).await;
            }),
        ];
        let host = Self { endpoint, paths, env, sessions, dir, tasks, state, _router: router };
        until("etd listens for Pi", async || std::os::unix::net::UnixStream::connect(host.socket()).is_ok()).await;
        host
    }

    /// As etd does when it stops.
    async fn stop_managed(&self) {
        etd::live::stop_managed(&self.state).await;
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join(".pi/agent/etd/etd.sock")
    }

    fn addr(&self) -> EndpointAddr {
        let port = self.endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        EndpointAddr::new(self.endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
    }

    async fn device(&self, name: &str) -> Arc<RemoteHost> {
        let url = etd::pair::create(&self.paths, self.addr(), "trigkey".into(), Kind::Device).unwrap().to_url().unwrap();
        let link = Link::from_endpoint(Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).bind().await.unwrap());
        let paired = link.pair(url, name.into()).await.unwrap();
        link.connect(paired.endpoint_id, None).await.unwrap()
    }

    /// A connection of a member that is a machine.
    async fn machine(&self, name: &str) -> (Endpoint, iroh::endpoint::Connection) {
        let endpoint = Endpoint::builder(presets::Minimal).bind().await.unwrap();
        etd::network::admit(&self.paths, self.endpoint.id(), endpoint.id(), name, Kind::Machine).unwrap();
        let conn = endpoint.connect(self.addr(), ALPN).await.unwrap();
        (endpoint, conn)
    }

    /// An agent in the manymux session `name`, connected.
    async fn agent(&self, name: &str) -> Agent {
        let mut agent = Agent::fake(self, "pi");
        self.sessions.lock().unwrap().push((name.into(), agent.pid()));
        let hello = agent.hello();
        agent.says(hello);
        agent.hears("welcome").await;
        agent
    }
}

async fn ask(conn: &iroh::endpoint::Connection, request: Request) -> Response {
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &request).await.unwrap();
    send.finish().unwrap();
    read_frame(&mut recv).await.unwrap().unwrap()
}

fn reply(response: Response) -> Reply {
    let (Response::LiveSnapshot { json } | Response::LiveEvents { json } | Response::LiveCommand { json }) = response else {
        panic!("{response:?}")
    };
    serde_json::from_str::<Answer>(&json).unwrap().reply
}

async fn sessions(host: &RemoteHost) -> Vec<LiveSession> {
    host.live_sessions().await.unwrap().expect("this etd has it")
}

/// The feed's states until one is as wanted.
async fn when(feed: &LiveFeed, what: &str, mut wanted: impl FnMut(&LiveUpdate) -> bool) -> LiveSnapshot {
    let states = async {
        loop {
            let update = feed.next().await.unwrap().expect("not the end");
            if wanted(&update) {
                return update.snapshot;
            }
        }
    };
    tokio::time::timeout(LONG, states).await.unwrap_or_else(|_| panic!("not in the feed: {what}"))
}

fn text(update: &LiveUpdate) -> &str {
    update.snapshot.text.as_ref().map_or("", |t| &t.text)
}

fn prompt(text: &str) -> LiveCommand {
    LiveCommand::Prompt { text: text.into() }
}

fn stands(state: &LiveCommandState) -> (&str, Option<&str>) {
    (&state.state, state.why.as_deref())
}

/// A session as a device sees and drives it.
struct Seen<'a>(&'a RemoteHost, &'a LiveSession);

impl Seen<'_> {
    async fn send(&self, id: &str, command: LiveCommand) -> LiveCommandState {
        self.0.live_command(self.1.instance.clone(), self.1.generation, id.into(), command, false).await.unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_follow_an_agent_and_send_to_it() {
    let host = Host::start().await;
    let (phone, mac) = tokio::join!(host.device("phone"), host.device("mac"));
    assert_eq!(sessions(&phone).await, [], "a machine with no agent");
    let mut pi = host.agent("work").await;
    let session = sessions(&phone).await.remove(0);
    assert_eq!((session.agent.as_str(), session.mm_session.as_str(), session.state.as_str()), ("pi", "work", "idle"));
    assert_eq!((session.session_id.as_str(), session.can.len(), session.withheld), (ID, 5, false));
    let feed = phone.live_follow(session.instance.clone(), None).await.unwrap();
    assert!(feed.next().await.unwrap().unwrap().fresh);
    let (on_phone, on_mac) = (Seen(&phone, &session), Seen(&mac, &session));

    // The same prompt twice at once (a retry while the first is on its way),
    // and one of the other device at that time.
    let (a, b) = tokio::join!(on_phone.send("p1", prompt("look at it")), async {
        let told = pi.hears("do").await;
        let answers = tokio::join!(on_phone.send("p1", prompt("look at it")), on_mac.send("p1", prompt("other")), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            pi.says(json!({"t": "command", "id": told["id"], "is": "queued"}));
        });
        (told["id"].clone(), answers.0, answers.1)
    });
    let (p1, again, other) = b;
    assert_eq!((stands(&a), stands(&again)), (("queued", None), ("queued", None)));
    assert_eq!(stands(&other), ("refused", Some("busy")));
    assert_eq!(pi.all("do").len(), 1, "one delivery");

    // It starts, and writes. A retry now is no second prompt, and not done.
    pi.says(json!({"t": "run", "busy": true}));
    pi.says(json!({"t": "command", "id": p1, "is": "started"}));
    let half = SECRET.len() / 2;
    pi.says(json!({"t": "text", "id": 1, "add": format!("The token is {}", &SECRET[..half])}));
    let seen = when(&feed, "the first words", |u| text(u).contains("token")).await;
    assert_eq!(seen.text.unwrap().text, "The token is ", "half of a secret is not shown");
    assert_eq!(stands(&seen.commands[0]), ("started", None));
    assert_eq!(stands(&on_phone.send("p1", prompt("look at it")).await), ("started", None));
    pi.says(json!({"t": "text", "id": 1, "add": format!("{} so I", &SECRET[half..])}));
    pi.says(json!({"t": "tool", "id": "t1", "name": "bash", "title": format!("curl -H 'Authorization: Bearer {SECRET}' x"), "state": "running"}));
    let mut all = String::new();
    let seen = when(&feed, "the tool", |u| {
        all += &format!("{:?}", u.snapshot);
        !u.snapshot.tools.is_empty()
    })
    .await;
    assert!(!all.contains(&SECRET[..12]), "{all}");
    assert_eq!((seen.tools[0].state.as_str(), seen.session.state.as_str()), ("running", "busy"));

    // A device that comes later sees the same at once.
    let late = mac.live_follow(session.instance.clone(), None).await.unwrap();
    let first = late.next().await.unwrap().unwrap().snapshot;
    assert_eq!((first.text, first.tools, first.commands.len()), (seen.text, seen.tools, 1));

    // A steer, and the end: only then is anything done.
    let (steer, _) = tokio::join!(on_mac.send("s1", LiveCommand::Steer { text: "/quit".into() }), async {
        until("the steer", async || pi.all("do").len() == 2).await;
        let told = pi.all("do").remove(1);
        assert_eq!((&told["kind"], &told["text"]), (&json!("steer"), &json!("/quit")), "its text, no command");
        pi.says(json!({"t": "command", "id": told["id"], "is": "started"}));
    });
    assert_eq!(stands(&steer), ("started", None));
    pi.says(json!({"t": "text_end", "id": 1}));
    pi.says(json!({"t": "tool", "id": "t1", "name": "bash", "state": "done", "lines": 3}));
    // An adapter that says it too soon is not believed.
    pi.says(json!({"t": "command", "id": p1, "is": "done"}));
    let seen = when(&late, "the tool's end", |u| u.snapshot.tools.iter().any(|t| t.state == "done")).await;
    assert!(seen.commands.iter().all(|c| c.state == "started"), "{:?}", seen.commands);
    pi.says(json!({"t": "run", "busy": false}));
    pi.says(json!({"t": "command", "id": p1, "is": "done"}));
    let seen = when(&late, "done", |u| u.snapshot.commands.iter().any(|c| c.state == "done")).await;
    assert_eq!(seen.session.state, "idle");
    assert_eq!(seen.text.unwrap().text, "The token is [redacted: GitHub token] so I");
    assert_eq!(stands(&on_phone.send("p1", prompt("look at it")).await), ("done", None));
    assert_eq!(pi.all("do").len(), 2);

    // Closed: a `next` that waits ends.
    let waiting = tokio::spawn({
        let feed = feed.clone();
        async move { while feed.next().await.is_ok() {} }
    });
    feed.close();
    tokio::time::timeout(LONG, waiting).await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_feed_goes_on_after_a_break_and_ends_with_the_process() {
    let host = Host::start().await;
    let (phone, mac) = tokio::join!(host.device("phone"), host.device("mac"));
    let mut pi = host.agent("work").await;
    let session = sessions(&phone).await.remove(0);
    let feed = phone.live_follow(session.instance.clone(), None).await.unwrap();
    pi.says(json!({"t": "leaf", "leaf": "e2"}));
    let before = when(&feed, "e2", |u| u.snapshot.leaf.as_deref() == Some("e2")).await;
    feed.close();
    pi.says(json!({"t": "leaf", "leaf": "e3"}));
    until("e3 is there", async || mac.live_snapshot(session.instance.clone()).await.unwrap().leaf.as_deref() == Some("e3")).await;

    // On with the missed event only.
    let on = phone.live_follow(session.instance.clone(), Some(feed.clone())).await.unwrap();
    let update = on.next().await.unwrap().unwrap();
    assert!(!update.fresh);
    assert_eq!(update.snapshot, LiveSnapshot { leaf: Some("e3".into()), ..before });
    // Too far behind: a new start, and the state is right.
    for n in 0..700 {
        pi.says(json!({"t": "leaf", "leaf": format!("n{n}")}));
    }
    until("n699 is there", async || mac.live_snapshot(session.instance.clone()).await.unwrap().leaf.as_deref() == Some("n699")).await;
    let late = phone.live_follow(session.instance.clone(), Some(feed)).await.unwrap();
    let update = late.next().await.unwrap().unwrap();
    assert_eq!((update.fresh, update.snapshot.leaf.as_deref()), (true, Some("n699")));

    // A prompt on its way as the process dies: nobody knows, and the retry
    // sends nothing. Then a new Pi has the session's name.
    let sent = Seen(&phone, &session);
    let (state, _) = tokio::join!(sent.send("p", prompt("hi")), async {
        pi.hears("do").await;
        pi.child.kill().unwrap();
        pi.child.wait().unwrap();
    });
    assert_eq!(stands(&state), ("unknown", Some("sent")));
    let end = async {
        let mut last = String::new();
        while let Some(update) = late.next().await.unwrap() {
            last = update.snapshot.session.state;
        }
        last
    };
    assert_eq!(tokio::time::timeout(LONG, end).await.unwrap(), "ended");
    host.sessions.lock().unwrap().clear();
    let next = host.agent("work").await;
    let now = sessions(&phone).await;
    assert_eq!((now.len(), now[0].mm_session.as_str()), (1, "work"));
    assert_ne!(now[0].instance, session.instance);
    let gone = phone.live_follow(session.instance.clone(), Some(late)).await.unwrap().next().await;
    assert!(matches!(gone, Err(LiveError::Gone { .. })), "{gone:?}");
    let retry = |again| phone.live_command(session.instance.clone(), session.generation, "p".into(), prompt("hi"), again);
    assert_eq!(stands(&retry(true).await.unwrap()), ("unknown", Some("gone")));
    assert_eq!(stands(&retry(false).await.unwrap()), ("refused", Some("gone")));
    assert_eq!(next.all("do").len(), 0, "the new one gets nothing of it");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_has_one_answer_or_none() {
    let host = Host::start().await;
    let (phone, mac) = tokio::join!(host.device("phone"), host.device("mac"));
    let mut pi = host.agent("work").await;
    let session = sessions(&phone).await.remove(0);
    let feed = phone.live_follow(session.instance.clone(), None).await.unwrap();
    let asks = |id: &str, ms: u64| json!({"t": "ask", "id": id, "origin": "deploy", "title": "Ship it?", "text": null, "choices": ["yes", "no"], "expires_ms": ms});
    pi.says(asks("q1", 60_000));
    let seen = when(&feed, "the question", |u| !u.snapshot.questions.is_empty()).await;
    assert_eq!((seen.session.state.as_str(), seen.questions[0].choices.len()), ("waiting", 2));

    // Both at once: one of them has it.
    let answer = |question: &str, choice| LiveCommand::Answer { question: question.into(), choice };
    let (on_phone, on_mac) = (Seen(&phone, &session), Seen(&mac, &session));
    let (a, b, _) = tokio::join!(on_phone.send("a", answer("q1", 0)), on_mac.send("a", answer("q1", 1)), async {
        let told = pi.hears("answer").await;
        pi.says(json!({"t": "command", "id": told["id"], "is": "done"}));
        pi.says(json!({"t": "asked", "id": "q1", "how": "answered"}));
    });
    let mut both = [stands(&a), stands(&b)];
    both.sort();
    assert_eq!(both[0], ("done", None));
    assert!(both[1] == ("refused", Some("answered")) || both[1] == ("refused", Some("no_question")), "{both:?}");
    assert_eq!(pi.all("answer").len(), 1);

    // Nobody answers in time; and one that is open when Pi goes.
    pi.says(asks("q2", 300));
    let mut how = Vec::new();
    when(&feed, "it expires", |u| {
        how.extend(u.closed.iter().map(|c| (c.id.clone(), c.how.clone())));
        how.iter().any(|(id, _)| id == "q2")
    })
    .await;
    assert_eq!(how, [("q1".into(), "answered".into()), ("q2".into(), "expired".into())]);
    assert_eq!(stands(&on_phone.send("late", answer("q2", 0)).await), ("refused", Some("no_question")));
    pi.says(asks("q3", 60_000));
    when(&feed, "q3", |u| !u.snapshot.questions.is_empty()).await;
    let hello = pi.hello();
    pi.child.kill().unwrap();
    let mut how = String::new();
    when(&feed, "it closes", |u| {
        how.extend(u.closed.iter().map(|c| c.how.clone()));
        !how.is_empty()
    })
    .await;
    assert_eq!((how.as_str(), pi.all("answer").len()), ("disconnected", 1));
    drop(hello);
}

/// Who may look and send: any member may look, only a device sends, a
/// revoked one does neither. And what an older etd says.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_only_looks_and_nobody_asks_in_vain() {
    let host = Host::start().await;
    let phone = host.device("phone").await;
    let pi = host.agent("work").await;
    let session = sessions(&phone).await.remove(0);
    let (_endpoint, gmktec) = host.machine("gmktec").await;
    let instance = &session.instance;
    let Reply::Snapshot { snapshot } =
        reply(ask(&gmktec, Request::LiveSnapshot { json: json!({"v": 1, "instance": instance}).to_string() }).await)
    else {
        panic!()
    };
    assert_eq!((snapshot.can.len(), snapshot.machine.as_str(), snapshot.view.status.as_str()), (0, "trigkey", "idle"));
    let command = json!({"v": 1, "instance": instance, "generation": session.generation, "id": "x", "kind": "prompt", "text": "hi"});
    let Reply::Command { command: state, .. } = reply(ask(&gmktec, Request::LiveCommand { json: command.to_string() }).await) else {
        panic!()
    };
    assert_eq!((state.is.as_str(), state.why.as_deref()), ("refused", Some("read_only")));
    assert_eq!(pi.all("do").len(), 0);

    // Another version, an instance that is none, too many follows.
    let code = |r: Response| match reply(r) {
        Reply::Error { code, versions, .. } => (code, versions),
        other => panic!("{other:?}"),
    };
    let v2 = json!({"v": 2, "instance": instance}).to_string();
    assert_eq!(code(ask(&gmktec, Request::LiveSnapshot { json: v2.clone() }).await), ("version".into(), vec![1]));
    assert_eq!(code(ask(&gmktec, Request::LiveFollow { json: v2 }).await).0, "version");
    let forged = json!({"v": 1, "instance": "0".repeat(32)}).to_string();
    assert_eq!(code(ask(&gmktec, Request::LiveSnapshot { json: forged }).await).0, "gone");
    let mut open = Vec::new();
    for _ in 0..16 {
        let feed = phone.live_follow(instance.clone(), None).await.unwrap();
        feed.next().await.unwrap();
        open.push(feed);
    }
    let one_more = phone.live_follow(instance.clone(), None).await.unwrap().next().await;
    assert!(matches!(&one_more, Err(LiveError::Refused { code, .. }) if code == "busy"), "{one_more:?}");
    open.iter().for_each(|feed| feed.close());
    until("the places are free again", async || phone.live_follow(instance.clone(), None).await.unwrap().next().await.is_ok()).await;

    // Revoked while it follows: the feed breaks, and nothing more is sent.
    let feed = phone.live_follow(instance.clone(), None).await.unwrap();
    feed.next().await.unwrap();
    etd::network::revoke(&host.paths, host.endpoint.id(), "phone").unwrap();
    let end = async {
        loop {
            if let Err(e) = feed.next().await {
                return e;
            }
        }
    };
    let end = tokio::time::timeout(LONG, end).await.unwrap();
    assert!(matches!(end, LiveError::Link { error: LinkError::NotPaired { .. } }), "{end:?}");

    // An etd before 0.0.52.
    let old = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
    let port = old.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(old.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    tokio::spawn(async move {
        let conn = old.accept().await.unwrap().await.unwrap();
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let answer = match read_frame::<Request>(&mut recv).await.unwrap().unwrap() {
                Request::Agents => Response::Agents { json: r#"{"agents":[]}"#.into() },
                _ => Response::Error("etd 0.0.51 here does not know this request (decode frame); update etd on this machine".into()),
            };
            write_frame(&mut send, &answer).await.unwrap();
            send.finish().unwrap();
        }
    });
    let book = iroh::address_lookup::memory::MemoryLookup::new();
    book.add_endpoint_info(addr.clone());
    let link = Link::from_endpoint(Endpoint::builder(presets::Minimal).address_lookup(book).bind().await.unwrap());
    let old = link.connect(addr.id.to_string(), None).await.unwrap();
    assert_eq!(old.live_sessions().await.unwrap(), None);
    assert!(matches!(old.live_snapshot("i".into()).await, Err(LiveError::Unsupported { .. })));
    let follow = old.live_follow("i".into(), None).await.unwrap().next().await;
    assert!(matches!(follow, Err(LiveError::Unsupported { .. })), "{follow:?}");
    let sent = old.live_command("i".into(), 1, "c".into(), LiveCommand::Stop, false).await;
    assert!(matches!(sent, Err(LiveError::Unsupported { .. })), "{sent:?}");
}

/// Who is taken for an agent: the process that the kernel says it is, which
/// runs Pi in a manymux session.
#[tokio::test(flavor = "multi_thread")]
async fn only_pi_itself_is_taken_for_pi() {
    let host = Host::start().await;
    let phone = host.device("phone").await;
    let mut pi = host.agent("work").await;
    let session = sessions(&phone).await.remove(0);

    let refused = async |mut agent: Agent, change: Value| {
        let mut hello = agent.hello();
        hello.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        agent.says(hello);
        let no = agent.hears("no").await;
        agent.hears("closed").await;
        (no["why"].as_str().unwrap().to_string(), no["again"].as_bool().unwrap())
    };
    let other = |program| {
        let agent = Agent::fake(&host, program);
        host.sessions.lock().unwrap().push((format!("s{}", agent.pid()), agent.pid()));
        agent
    };
    // A program that Pi started, or any other, that says it is that Pi.
    assert_eq!(refused(other("sh"), json!({"pid": pi.pid()})).await, ("not_you".into(), false));
    assert_eq!(refused(other("pi"), json!({"pid": pi.pid()})).await.0, "not_you");
    assert_eq!(refused(other("pipeline"), json!({})).await.0, "not_pi");
    assert_eq!(refused(other("pi"), json!({"started": 1000})).await.0, "not_pi");
    assert_eq!(refused(other("pi"), json!({"mode": "print"})).await.0, "mode");
    assert_eq!(refused(other("pi"), json!({"session_id": "../x"})).await.0, "no_session_id");
    assert_eq!(refused(other("pi"), json!({"v": 2})).await.0, "version");
    assert_eq!(refused(Agent::fake(&host, "pi"), json!({})).await.0, "no_manymux_session");
    assert_eq!(sessions(&phone).await, std::slice::from_ref(&session), "the real one as before");

    // A line that is none ends the connection, not Pi and not etd.
    pi.says(json!({"t": "text", "id": "one"}));
    pi.hears("closed").await;
    until("detached", async || sessions(&phone).await[0].state == "detached").await;
    let state = Seen(&phone, &session).send("p", prompt("hi")).await;
    assert_eq!(stands(&state), ("refused", Some("detached")));
    assert!(pi.child.try_wait().unwrap().is_none());

    // The owner removes the extension: nobody listens any more.
    etd::logbook::pi::setup(Some("--undo"), &host.env).unwrap();
    until("the socket is gone", async || !host.socket().exists()).await;
}

/// "Do not record" holds for the live view too, and nothing of it is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_is_not_recorded_shows_only_that_it_works() {
    let host = Host::start_as(true).await;
    let phone = host.device("phone").await;
    let pause = async |paused| {
        phone.logbook_pause("trigkey".into(), "work".into(), paused).await.unwrap();
    };
    pause(true).await;
    let mut pi = host.agent("work").await;
    let withheld = async |want: bool| until("withheld", async || sessions(&phone).await[0].withheld == want).await;
    withheld(true).await;
    let session = sessions(&phone).await.remove(0);
    pi.says(json!({"t": "run", "busy": true}));
    pi.says(json!({"t": "text", "id": 1, "add": "a quiet word "}));
    pi.says(json!({"t": "tool", "id": "t", "name": "bash", "title": "cat quiet", "state": "running"}));
    pi.says(json!({"t": "about", "model": "m", "context": 7, "window": 9}));
    until("the numbers", async || phone.live_snapshot(session.instance.clone()).await.unwrap().context == Some(7)).await;
    let seen = phone.live_snapshot(session.instance.clone()).await.unwrap();
    assert_eq!((seen.session.state.as_str(), &seen.text, seen.tools.len()), ("busy", &None, 0));

    pause(false).await;
    withheld(false).await;
    pi.says(json!({"t": "text", "id": 2, "add": "an open word "}));
    until("the open word", async || {
        phone.live_snapshot(session.instance.clone()).await.unwrap().text.is_some_and(|t| t.text == "an open word ")
    })
    .await;
    pause(true).await;
    withheld(true).await;
    assert_eq!(phone.live_snapshot(session.instance.clone()).await.unwrap().text, None);

    // Live is not history: none of it is in a file.
    fn walk(dir: &Path, seen: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&entry.path(), seen);
            } else if kind.is_file() {
                seen.push(String::from_utf8_lossy(&std::fs::read(entry.path()).unwrap()).into_owned());
            }
        }
    }
    let mut files = Vec::new();
    walk(host.dir.path(), &mut files);
    assert!(files.len() > 2 && !files.iter().any(|f| f.contains("an open word") || f.contains("quiet")));
}

/// etd's real extension, under `node`, in a Pi of a few lines
/// (`support/pi.mjs`): what it gives to Pi, and what it says of it.
#[tokio::test(flavor = "multi_thread")]
async fn the_extension_drives_pi_and_never_holds_it_up() {
    // It reads TypeScript by itself since 22.18.
    if !has_node(22, 18) {
        return;
    }
    let mut host = Host::start().await;
    let phone = host.device("phone").await;
    let (dir, places) = (host.dir.clone(), host.sessions.clone());
    let start = || {
        let harness = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/pi.mjs");
        let mut command = Command::new("node");
        command.arg0("pi").arg(&harness).arg(dir.path().join(".pi/agent/extensions/etd.ts")).env("HOME", dir.path());
        command.env_remove("PI_CODING_AGENT_DIR").env("FAKE_SESSION", ID);
        let pi = Agent::spawn(&mut command);
        places.lock().unwrap().push(("work".into(), pi.pid()));
        pi
    };
    let mut pi = start();
    let on = |event: &str, data: Value| json!({"on": event, "event": data});
    pi.says(on("session_start", json!({"reason": "startup"})));
    until("Pi is live", async || !sessions(&phone).await.is_empty()).await;
    let session = sessions(&phone).await.remove(0);
    let feed = phone.live_follow(session.instance.clone(), None).await.unwrap();
    let on_phone = Seen(&phone, &session);

    // A prompt. It is said as text, and nothing says it is done before Pi is.
    let sent = on_phone.send("p1", prompt("/model x")).await;
    assert_eq!(stands(&sent), ("queued", None));
    assert_eq!(pi.all("sent"), [json!({"t": "sent", "text": "/model x", "options": null})]);
    pi.says(on("agent_start", json!({})));
    pi.says(json!({"set": {"idle": false}}));
    pi.says(on("message_start", json!({"message": {"role": "user", "content": [{"type": "text", "text": "/model x"}]}})));
    pi.says(on("message_start", json!({"message": {"role": "assistant", "content": []}})));
    let part = |kind: &str, delta: &str| json!({"assistantMessageEvent": {"type": kind, "contentIndex": 0, "delta": delta}});
    pi.says(on("message_update", part("thinking_delta", "a private thought ")));
    pi.says(on("message_update", part("text_delta", "Here it ")));
    pi.says(on("tool_execution_start", json!({"toolCallId": "t", "toolName": "read", "args": {"path": "src/a.rs"}})));
    let mut all = String::new();
    let seen = when(&feed, "the tool", |u| {
        all += &format!("{:?}", u.snapshot);
        !u.snapshot.tools.is_empty()
    })
    .await;
    assert_eq!((seen.text.unwrap().text.as_str(), seen.tools[0].title.as_deref()), ("Here it ", Some("src/a.rs")));
    assert_eq!(stands(&seen.commands[0]), ("started", None));

    // While it works: no prompt; a follow-up waits in Pi's queue.
    assert_eq!(stands(&on_phone.send("p2", prompt("more")).await), ("refused", Some("busy")));
    pi.says(json!({"set": {"pending": true}}));
    assert_eq!(stands(&on_phone.send("f1", LiveCommand::FollowUp { text: "more".into() }).await), ("queued", None));
    assert_eq!(pi.all("sent")[1], json!({"t": "sent", "text": "more", "options": {"deliverAs": "followUp"}}));
    let output = json!({"content": [{"type": "text", "text": "a line of output\nand one\n"}]});
    pi.says(on("tool_execution_end", json!({"toolCallId": "t", "toolName": "read", "result": output, "isError": false})));
    pi.says(on("message_update", part("text_delta", "is.")));
    let message = json!({"role": "assistant", "content": [], "usage": {"input": 5, "output": 6, "cacheRead": 7, "cacheWrite": 0}});
    pi.says(on("message_end", json!({"message": message})));
    pi.says(on("turn_end", json!({"message": message, "messageEntryId": "e7", "toolResults": []})));
    // `agent_end` is not the end.
    pi.says(on("agent_end", json!({})));
    let seen = when(&feed, "the entry", |u| u.snapshot.text.as_ref().is_some_and(|t| t.entry.is_some())).await;
    assert_eq!((seen.text.as_ref().unwrap().text.as_str(), seen.tools[0].lines, seen.input, seen.output), ("Here it is.", 2, 12, 6));
    assert_eq!((seen.session.state.as_str(), seen.pending, stands(&seen.commands[0])), ("busy", true, ("started", None)));
    all += &format!("{seen:?}");
    assert!(!all.contains("private") && !all.contains("a line of output"), "{all}");

    // A stop. Pi puts what was queued back in its editor: it was not said.
    assert_eq!(stands(&on_phone.send("x", LiveCommand::Stop).await), ("started", None));
    pi.hears("abort").await;
    pi.says(json!({"set": {"idle": true, "pending": false}}));
    pi.says(on("agent_settled", json!({"aborted": true})));
    let ends = |u: &LiveUpdate| u.snapshot.commands.iter().map(|c| (c.id.clone(), c.state.clone(), c.aborted)).collect::<Vec<_>>();
    let want = [("p1", "done", true), ("f1", "dropped", false), ("x", "done", true)].map(|(a, b, c)| (a.to_string(), b.to_string(), c));
    let seen = when(&feed, "all have ended", |u| ends(u) == want).await;
    assert_eq!((seen.session.state.as_str(), seen.aborted), ("idle", true));

    // A question of another extension: the app's answer closes the dialog in
    // the terminal, and the terminal's closes the app's.
    let question = |ms: u64| json!({"ask": {"origin": "deploy", "title": "Ship it?", "choices": ["yes", "no"], "timeout": ms}});
    pi.says(question(60_000));
    let asked = when(&feed, "the question", |u| !u.snapshot.questions.is_empty()).await.questions.remove(0);
    assert_eq!((asked.origin.as_str(), asked.title.as_str()), ("deploy", "Ship it?"));
    let sent = on_phone.send("a1", LiveCommand::Answer { question: asked.id.clone(), choice: 1 }).await;
    assert_eq!(stands(&sent), ("done", None));
    until("the answer", async || pi.all("answered").len() == 1).await;
    assert_eq!(pi.all("answered")[0]["result"], json!({"choice": 1, "how": "answered", "by": "app"}));
    pi.hears("dismissed").await;
    pi.says(question(60_000));
    when(&feed, "the second", |u| !u.snapshot.questions.is_empty()).await;
    pi.says(json!({"select": "yes"}));
    until("the terminal's answer", async || pi.all("answered").len() == 2).await;
    assert_eq!(pi.all("answered")[1]["result"], json!({"choice": 0, "how": "answered", "by": "terminal"}));
    pi.says(question(1000));
    until("no answer", async || pi.all("answered").len() == 3).await;
    assert_eq!(pi.all("answered")[2]["result"], json!({"choice": null, "how": "expired"}));

    // etd starts again in the middle of a reply: a new instance, with all of
    // the reply, and with nothing of the commands before.
    pi.says(on("agent_start", json!({})));
    pi.says(json!({"set": {"idle": false}}));
    pi.says(on("message_start", json!({"message": {"role": "assistant", "content": []}})));
    pi.says(on("message_update", part("text_delta", "One ")));
    when(&feed, "One", |u| text(u) == "One ").await;
    host.restart().await;
    pi.says(on("message_update", part("text_delta", "two ")));
    let phone = host.device("phone").await;
    until("Pi is live again", async || !sessions(&phone).await.is_empty()).await;
    let now = sessions(&phone).await.remove(0);
    assert_ne!(now.instance, session.instance);
    let feed = phone.live_follow(now.instance.clone(), None).await.unwrap();
    pi.says(on("message_update", part("text_delta", "three ")));
    let seen = when(&feed, "the whole reply", |u| text(u).contains("three")).await;
    assert_eq!((seen.text.unwrap().text.as_str(), seen.session.state.as_str(), seen.commands.len()), ("One two three ", "busy", 0));
    let old = phone.live_command(session.instance.clone(), session.generation, "p1".into(), prompt("/model x"), true).await.unwrap();
    assert_eq!(stands(&old), ("unknown", Some("gone")));
    assert_eq!(pi.all("sent").len(), 2, "nothing is sent again");

    // etd hangs: Pi goes on as if it was not there, whatever it writes.
    pi.says(on("session_shutdown", json!({"reason": "quit"})));
    until("detached", async || sessions(&phone).await.iter().all(|s| s.state == "detached")).await;
    host.tasks.iter().for_each(|task| task.abort());
    until("etd's side is gone", async || std::os::unix::net::UnixStream::connect(host.socket()).is_err()).await;
    std::fs::remove_file(host.socket()).unwrap();
    let hung = std::os::unix::net::UnixListener::bind(host.socket()).unwrap();
    let mut pi = start();
    pi.says(on("session_start", json!({"reason": "startup"})));
    let (mut silent, _) = tokio::task::spawn_blocking(move || hung.accept()).await.unwrap().unwrap();
    writeln!(silent, r#"{{"t":"welcome","v":1}}"#).unwrap();
    pi.says(on("message_start", json!({"message": {"role": "assistant", "content": []}})));
    pi.says(json!({"flood": part("text_delta", &"x".repeat(1000)), "times": 5000}));
    let took = pi.hears("flooded").await["ms"].as_f64().unwrap();
    assert!(took < 5000.0, "5 MB that nobody reads: {took} ms");
}

/// A program with a terminal of its own.
struct Terminal {
    child: Child,
    keys: std::fs::File,
    screen: Arc<Mutex<Vec<u8>>>,
}

impl Terminal {
    fn start(command: &mut Command) -> Self {
        use std::os::fd::FromRawFd;
        let (mut master, mut tty) = (0, 0);
        let mut size = libc::winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: the two numbers are ours; no name and no termios are given.
        // (Mutable pointers: macOS has them so.)
        let made = unsafe { libc::openpty(&mut master, &mut tty, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size) };
        assert_eq!(made, 0, "openpty");
        // SAFETY: both were just opened, and nothing else has them.
        let (keys, tty) = unsafe { (std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(tty)) };
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
        };
        let child = command.stdin(tty.try_clone().unwrap()).stdout(tty.try_clone().unwrap()).stderr(tty).spawn().unwrap();
        let screen: Arc<Mutex<Vec<u8>>> = Arc::default();
        let (mut out, shown) = (keys.try_clone().unwrap(), screen.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                shown.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Self { child, keys, screen }
    }

    async fn types(&mut self, text: &str) {
        self.keys.write_all(text.as_bytes()).unwrap();
        // As a person: Enter in the same moment is a paste.
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.keys.write_all(b"\r").unwrap();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("the terminal: {}", String::from_utf8_lossy(&self.screen.lock().unwrap()));
        }
    }
}

/// The real Pi, offline, with a model of a few lines (`support/model.ts`).
/// By hand, for a new version of Pi: its npm package, unpacked, and
/// `PI_CLI=<package>/dist/bundle/cli.js cargo test -p et-link --test live -- --ignored the_real_pi`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Pi: PI_CLI"]
async fn the_real_pi() {
    let Some(cli) = std::env::var_os("PI_CLI") else { return };
    let host = Host::start().await;
    let phone = host.device("phone").await;
    let work = host.dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let mut command = Command::new("node");
    command.arg(cli).args(["--etd-ask", "--offline", "--no-mcp", "--no-context-files", "--provider", "fake", "--model", "echo", "-e"]);
    command.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/model.ts")).current_dir(&work).env_clear();
    command.envs([
        ("HOME", host.dir.path().display().to_string()),
        ("TERM", "xterm-256color".into()),
        ("PATH", std::env::var("PATH").unwrap()),
    ]);
    let mut pi = Terminal::start(&mut command);
    host.sessions.lock().unwrap().push(("work".into(), pi.child.id()));
    until("Pi is live", async || !sessions(&phone).await.is_empty()).await;
    let session = sessions(&phone).await.remove(0);
    let feed = phone.live_follow(session.instance.clone(), None).await.unwrap();
    let on_phone = Seen(&phone, &session);
    let command = |s: &LiveSnapshot, id: &str| s.commands.iter().find(|c| c.id == id).map(|c| (c.state.clone(), c.aborted));
    let done = |u: &LiveUpdate, id: &str| command(&u.snapshot, id).is_some_and(|(state, _)| ["done", "dropped"].contains(&state.as_str()));

    // One prompt, twice at once: Pi says it once.
    let (a, b) = tokio::join!(on_phone.send("p1", prompt("/new day")), on_phone.send("p1", prompt("/new day")));
    eprintln!("prompt: {:?} {:?}", stands(&a), stands(&b));
    let seen = when(&feed, "p1 is done", |u| done(u, "p1")).await;
    let text = seen.text.clone().unwrap();
    assert_eq!((text.text.as_str(), text.done, seen.session.state.as_str()), ("You said: /new day ", true, "idle"));
    assert!(text.entry.is_some() && seen.output == 7 && seen.context.is_some() && seen.model.as_deref() == Some("fake/echo"), "{seen:?}");
    let transcript = std::fs::read_dir(host.dir.path().join(".pi/agent/sessions")).unwrap().flatten().next().unwrap().path();
    let transcript = std::fs::read_dir(transcript).unwrap().flatten().next().unwrap().path();
    let lines = std::fs::read_to_string(&transcript).unwrap();
    let has = |line: &str| {
        lines.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).filter(|l| l["message"]["role"] == line).collect::<Vec<_>>()
    };
    assert_eq!((has("user").len(), has("assistant").len()), (1, 1), "one delivery");
    assert_eq!(has("assistant")[0]["id"].as_str(), text.entry.as_deref(), "the live text is that entry");

    // A tool: its lines are counted, its output is not sent.
    on_phone.send("t", prompt("run it")).await;
    let seen = when(&feed, "the tool ran", |u| done(u, "t")).await;
    let tool = &seen.tools[0];
    assert_eq!(
        (tool.name.as_str(), tool.title.as_deref(), tool.state.as_str(), tool.lines),
        ("bash", Some("echo one; echo two"), "done", 2)
    );
    assert_eq!(seen.text.unwrap().text, "The command ran. ");

    // The model asks the owner (`--etd-ask`), and has the app's answer.
    on_phone.send("q", prompt("ask me")).await;
    let seen = when(&feed, "the question", |u| !u.snapshot.questions.is_empty()).await;
    let asked = &seen.questions[0];
    assert_eq!((asked.origin.as_str(), asked.title.as_str(), seen.session.state.as_str()), ("ask_owner", "Which one?", "waiting"));
    assert_eq!(seen.dialog, None, "it is a question, not another dialog");
    let answer = LiveCommand::Answer { question: asked.id.clone(), choice: 1 };
    assert_eq!(stands(&on_phone.send("q1", answer).await), ("done", None));
    let seen = when(&feed, "it goes on", |u| done(u, "q")).await;
    assert_eq!((seen.text.unwrap().text.as_str(), seen.questions.len()), ("The owner chose: that ", 0));

    // A steer goes in at the next step, and is done with the run.
    on_phone.send("s", prompt("be slow")).await;
    when(&feed, "it writes", |u| text_of(u).contains("word3 ")).await;
    let steer = on_phone.send("s1", LiveCommand::Steer { text: "now this".into() }).await;
    assert_eq!(stands(&steer), ("queued", None));
    assert_eq!(stands(&on_phone.send("s2", prompt("no")).await), ("refused", Some("busy")));
    let seen = when(&feed, "the steer is done", |u| done(u, "s1")).await;
    assert_eq!((command(&seen, "s"), command(&seen, "s1")), (Some(("done".into(), false)), Some(("done".into(), false))));
    assert_eq!(seen.text.unwrap().text, "You said: now this ");

    // A stop: the run ends, and what waited goes back to the editor.
    on_phone.send("x", prompt("be slow")).await;
    when(&feed, "it writes", |u| text_of(u).contains("word3 ")).await;
    let queued = on_phone.send("x1", LiveCommand::FollowUp { text: "and after".into() }).await;
    assert_eq!(stands(&queued), ("queued", None));
    assert_eq!(stands(&on_phone.send("x2", LiveCommand::Stop).await), ("started", None));
    let seen = when(&feed, "it stopped", |u| done(u, "x2")).await;
    let all = ["x", "x1", "x2"].map(|id| command(&seen, id).unwrap());
    assert_eq!(all, [("done".into(), true), ("dropped".into(), false), ("done".into(), true)]);
    assert!(seen.aborted && !seen.pending);

    // Another conversation in the same process, from its own terminal.
    pi.keys.write_all(b"\x15\x03").unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    pi.types("/new").await;
    let seen = when(&feed, "a new conversation", |u| u.fresh && u.snapshot.session.generation > session.generation).await;
    assert_ne!(seen.session.session_id, session.session_id);
    assert_eq!((seen.session.instance.as_str(), seen.text), (session.instance.as_str(), None));
    assert_eq!(stands(&on_phone.send("old", prompt("x")).await), ("refused", Some("stale")));
    pi.types("/quit").await;
    let end = async { while feed.next().await.unwrap().is_some() {} };
    tokio::time::timeout(LONG, end).await.unwrap();
    assert!(pi.child.wait().unwrap().success());
}

fn text_of(update: &LiveUpdate) -> String {
    text(update).to_string()
}
