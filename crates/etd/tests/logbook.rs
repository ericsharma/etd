//! The Logbook end to end: a Claude transcript in a "manymux session" of
//! gmktec goes to the archive trigkey, line by line, through restarts,
//! pauses and the end of the agent. The session leader is a real `sh`
//! process, the agent a real `sleep` under it, so the parent walk runs on
//! the real process table.
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::Duration;

use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::logbook::capture::{self, Archive, Capture, Net};
use etd::logbook::claude::{Claude, Live, Reader};
use etd::logbook::store::Store;
use etd::logbook::{self, Settings};
use etd::{network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

#[path = "../src/testing.rs"]
mod testing;

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

struct Machine {
    endpoint: Endpoint,
    paths: Paths,
    _dir: tempfile::TempDir,
    _router: iroh::protocol::Router,
}

impl Machine {
    async fn start(name: &str, book: &MemoryLookup) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        network::ensure(&paths, endpoint.id(), name).unwrap();
        // The watcher's `claude -p` is a script (`fake_claude`).
        let env = [
            ("HOME".to_string(), dir.path().display().to_string()),
            ("PATH".to_string(), std::env::var("PATH").unwrap_or_default()),
            ("ETD_WATCHER_COMMAND".to_string(), dir.path().join("claude").display().to_string()),
        ]
        .into_iter()
        .collect();
        let router = server::serve(endpoint.clone(), server::State::new(paths.clone(), env));
        Self { endpoint, paths, _dir: dir, _router: router }
    }
}

/// Killed when dropped.
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn append(path: &Path, text: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new().append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
}

fn archived(trigkey: &Machine, id: &str) -> String {
    std::fs::read_to_string(trigkey.paths.logbook().join("gmktec").join(format!("{id}.jsonl"))).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn transcripts_go_to_the_archive() {
    let book = MemoryLookup::new();
    let trigkey = Machine::start("trigkey", &book).await;
    let gmktec = Machine::start("gmktec", &book).await;
    let url = pair::invite_url(&trigkey.paths, &local_addr(&trigkey.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    let env: etd::tmux::Env = std::env::vars().collect();
    let net = Net { endpoint: gmktec.endpoint.clone(), connections: Arc::default(), me: "gmktec".into() };

    // No archive yet: nothing to send to.
    let (none, _) = logbook::archives(&gmktec.paths, &Default::default(), &net).await;
    assert!(none.is_empty());
    logbook::save_settings(&trigkey.paths, &Settings { archive: true, ..Default::default() }).unwrap();
    let (archives, _) = logbook::archives(&gmktec.paths, &Default::default(), &net).await;
    assert_eq!(archives.iter().map(|a| a.name("gmktec")).collect::<Vec<_>>(), ["trigkey"]);

    // The session: `sh` (the leader) with the agent under it. `; true`
    // keeps sh from replacing itself with sleep.
    let leader = Proc(Command::new("sh").args(["-c", "sleep 60; true"]).spawn().unwrap());
    let leader_pid = leader.0.id();
    let mut agent_pid = None;
    for _ in 0..50 {
        let table = capture::parents(&env).await.unwrap();
        agent_pid = table.iter().find(|(_, parent)| **parent == leader_pid).map(|(pid, _)| *pid);
        if agent_pid.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let agent_pid = agent_pid.expect("sleep under sh");
    // An orphan: an agent in no session (its parent is this test).
    let orphan = Proc(Command::new("sleep").arg("60").spawn().unwrap());

    let claude = tempfile::tempdir().unwrap();
    let id = "23eba963-d720-4ef2-be81-4c77fa6c9f7b";
    let orphan_id = "0cbe0b81-5b3b-4e27-a8d5-f8d6155c86f3";
    std::fs::create_dir_all(claude.path().join("sessions")).unwrap();
    std::fs::create_dir_all(claude.path().join("projects/-home-eric")).unwrap();
    let cwd = claude.path().display().to_string();
    for (pid, sid) in [(agent_pid, id), (orphan.0.id(), orphan_id)] {
        let text = format!(r#"{{"pid":{pid},"sessionId":"{sid}","cwd":"{cwd}","status":"busy"}}"#);
        std::fs::write(claude.path().join(format!("sessions/{pid}.json")), text).unwrap();
    }
    let transcript: PathBuf = claude.path().join(format!("projects/-home-eric/{id}.jsonl"));
    std::fs::write(&transcript, "{\"type\":\"user\",\"n\":1}\n{\"type\":\"assistant\",\"n\":2}\n").unwrap();
    std::fs::write(claude.path().join(format!("projects/-home-eric/{orphan_id}.jsonl")), "{\"orphan\":true}\n").unwrap();

    let sessions = vec![("claude".to_string(), leader_pid)];
    let mut capture = Capture::new(vec![Box::new(Claude::at(claude.path().into()))], env.clone());
    let statuses = capture.tick(&sessions, &archives, &net).await;
    assert_eq!(statuses.len(), 1, "the orphan is not recorded: {statuses:?}");
    assert_eq!((statuses[0].mm_session.as_str(), statuses[0].session_id.as_str()), ("claude", id));
    assert_eq!(archived(&trigkey, id), std::fs::read_to_string(&transcript).unwrap());
    assert!(!trigkey.paths.logbook().join(format!("gmktec/{orphan_id}.jsonl")).exists());

    // Half a line waits for its end.
    append(&transcript, "{\"type\":\"user\",");
    capture.tick(&sessions, &archives, &net).await;
    assert_eq!(archived(&trigkey, id).lines().count(), 2);
    append(&transcript, "\"n\":3}\n");
    capture.tick(&sessions, &archives, &net).await;
    assert_eq!(archived(&trigkey, id), std::fs::read_to_string(&transcript).unwrap());

    // The session gets another name, and the archive knows it by that.
    let named = || Store::read_entries(&trigkey.paths.logbook()).unwrap()[0].meta.mm_session.clone();
    capture.tick(&[("guide".to_string(), leader_pid)], &archives, &net).await;
    assert_eq!(named(), "guide");
    capture.tick(&sessions, &archives, &net).await;
    assert_eq!(named(), "claude");

    // etd restarts on gmktec: it asks where the archive is, sends nothing twice.
    let mut capture = Capture::new(vec![Box::new(Claude::at(claude.path().into()))], env.clone());
    append(&transcript, "{\"n\":4}\n");
    capture.tick(&sessions, &archives, &net).await;
    assert_eq!(archived(&trigkey, id), std::fs::read_to_string(&transcript).unwrap());

    // "Do not record" this session: the lines stay on gmktec; a gap line
    // says how much is missing; recording goes on after it.
    let Archive::There { id: trigkey_id, name, .. } = &archives[0] else { panic!("an archive on another machine") };
    let paused = vec![Archive::There {
        id: *trigkey_id,
        name: name.clone(),
        paused: ["claude".to_string()].into(),
        asked: std::time::Instant::now(),
    }];
    append(&transcript, "{\"secret\":\"hunter2\"}\n");
    capture.tick(&sessions, &paused, &net).await;
    let text = archived(&trigkey, id);
    assert!(!text.contains("hunter2"), "{text}");
    assert!(text.ends_with("{\"type\":\"etd-gap\",\"skipped\":21}\n"), "{text}");
    append(&transcript, "{\"n\":5}\n");
    capture.tick(&sessions, &archives, &net).await;
    assert!(archived(&trigkey, id).ends_with("\"skipped\":21}\n{\"n\":5}\n"));

    // The file is replaced by a shorter one: it goes as a new transcript
    // `<id>-r2` from its first byte, linked to the old one, which is kept
    // as it was and marked ended. A restart sends on under the new key.
    let state = tempfile::tempdir().unwrap();
    let (rekeyed, names) = (state.path().join("logbook-rekeyed.json"), state.path().join("logbook-names.json"));
    let mut capture =
        Capture::new(vec![Box::new(Claude::at(claude.path().into()))], env.clone()).remember_in(rekeyed.clone(), names.clone());
    let before = archived(&trigkey, id);
    std::fs::write(&transcript, "{\"new\":1}\n").unwrap();
    let r2 = format!("{id}-r2");
    for _ in 0..3 {
        capture.tick(&sessions, &archives, &net).await;
    }
    assert_eq!(archived(&trigkey, id), before, "the old transcript is kept");
    assert_eq!(archived(&trigkey, &r2), "{\"new\":1}\n", "the new file, from its start");
    let entries = Store::read_entries(&trigkey.paths.logbook()).unwrap();
    let get = |key: &str| entries.iter().find(|e| e.session_id == key).unwrap().clone();
    assert_eq!(get(&r2).meta.previous.as_deref(), Some(id));
    assert_eq!(get(id).meta.status, "gone");
    let mut capture = Capture::new(vec![Box::new(Claude::at(claude.path().into()))], env.clone()).remember_in(rekeyed, names);
    append(&transcript, "{\"new\":2}\n");
    capture.tick(&sessions, &archives, &net).await;
    assert_eq!(archived(&trigkey, &r2), "{\"new\":1}\n{\"new\":2}\n");
    assert_eq!(archived(&trigkey, id), before);

    // The agent ends: the archive hears "gone", gmktec stops following it.
    assert!(Command::new("kill").arg(agent_pid.to_string()).status().unwrap().success());
    let mut statuses = Vec::new();
    for _ in 0..50 {
        statuses = capture.tick(&sessions, &archives, &net).await;
        if statuses.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(statuses.is_empty(), "{statuses:?}");
    let entries = Store::read_entries(&trigkey.paths.logbook()).unwrap();
    assert_eq!(entries.len(), 2, "the replaced transcript and the new one");
    let entry = entries.iter().find(|e| e.session_id == r2).unwrap();
    assert_eq!((entry.machine.as_str(), entry.meta.status.as_str(), entry.meta.agent.as_str()), ("gmktec", "gone", "claude"));
    assert_eq!(entry.meta.cwd, cwd);
    assert_eq!(entry.offset, std::fs::metadata(&transcript).unwrap().len());
}

/// The next frame of a stream, within 10 s.
async fn next(down: &mut iroh::endpoint::RecvStream) -> Option<et_proto::Response> {
    tokio::time::timeout(Duration::from_secs(10), et_proto::read_frame(down)).await.expect("a frame in time").unwrap()
}

/// One et/1 request and its first answer.
async fn ask(conn: &iroh::endpoint::Connection, request: et_proto::Request) -> et_proto::Response {
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    et_proto::write_frame(&mut send, &request).await.unwrap();
    send.finish().unwrap();
    et_proto::read_frame(&mut recv).await.unwrap().expect("an answer")
}

/// What the apps do (PLAN-logbook §4.5): find the archive, list, follow a
/// transcript live, pause, and send exchanges into another machine.
#[tokio::test(flavor = "multi_thread")]
async fn the_apps_read_the_archive() {
    use et_proto::logbook::LogSelection;

    let book = MemoryLookup::new();
    let trigkey = Machine::start("trigkey", &book).await;
    let gmktec = Machine::start("gmktec", &book).await;
    let url = pair::invite_url(&trigkey.paths, &local_addr(&trigkey.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    logbook::save_settings(&trigkey.paths, &Settings { archive: true, ..Default::default() }).unwrap();
    let env: etd::tmux::Env = std::env::vars().collect();
    let net = Net { endpoint: gmktec.endpoint.clone(), connections: Arc::default(), me: "gmktec".into() };
    let (archives, _) = logbook::archives(&gmktec.paths, &Default::default(), &net).await;

    // The agent is the session's leader here (as `ws` starts claude).
    let agent = Proc(Command::new("sleep").arg("60").spawn().unwrap());
    let sessions = vec![("claude".to_string(), agent.0.id())];
    let claude = tempfile::tempdir().unwrap();
    let id = "23eba963-d720-4ef2-be81-4c77fa6c9f7b";
    std::fs::create_dir_all(claude.path().join("sessions")).unwrap();
    std::fs::create_dir_all(claude.path().join("projects/-home-eric")).unwrap();
    let pid = agent.0.id();
    std::fs::write(
        claude.path().join(format!("sessions/{pid}.json")),
        format!(r#"{{"pid":{pid},"sessionId":"{id}","cwd":"/tmp","status":"busy"}}"#),
    )
    .unwrap();
    let transcript = claude.path().join(format!("projects/-home-eric/{id}.jsonl"));
    let first = r#"{"type":"user","uuid":"p1","message":{"role":"user","content":"Why does CI fail?"}}"#;
    let reply = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"nixfmt."}]}}"#;
    let title = r#"{"type":"ai-title","aiTitle":"Fix the build"}"#;
    std::fs::write(&transcript, format!("{first}\n{reply}\n{title}\n")).unwrap();
    let mut capture = Capture::new(vec![Box::new(Claude::at(claude.path().into()))], env);
    capture.tick(&sessions, &archives, &net).await;

    // A device would do the same; gmktec's endpoint is a member too.
    let conn = gmktec.endpoint.connect(local_addr(&trigkey.endpoint), ALPN).await.unwrap();
    assert_eq!(ask(&conn, Request::LogArchives).await, Response::Machines(vec!["trigkey".into()]));
    let Response::LogList(list) = ask(&conn, Request::LogSessions { since: 0 }).await else { panic!("a list") };
    assert_eq!(list.len(), 1);
    assert_eq!(
        (list[0].machine.as_str(), list[0].meta.mm_session.as_str(), list[0].title.as_deref()),
        ("gmktec", "claude", Some("Fix the build"))
    );
    let stored = list[0].bytes;
    // PLAN-logbook-v2 A1: the overview says what the session does.
    let Response::Overview { json } = ask(&conn, Request::LogOverview { since: 0 }).await else { panic!("an overview") };
    let overview: serde_json::Value = serde_json::from_str(&json).unwrap();
    let s = &overview["sessions"][0];
    assert_eq!(
        (s["key"].as_str(), s["headline"].as_str(), s["headline_from"].as_str()),
        (Some(&*format!("gmktec/{id}")), Some("Fix the build"), Some("title"))
    );
    assert_eq!(
        (s["asked"].as_str(), s["said"].as_str(), s["prompts"].as_u64(), s["state"].as_str()),
        (Some("Why does CI fail?"), Some("nixfmt."), Some(1), Some("busy"))
    );
    // A2: no friction in this transcript.
    assert_eq!(ask(&conn, Request::LogSignals { since: 0 }).await, Response::Signals { json: r#"{"signals":[]}"#.into() });
    assert_eq!(ask(&conn, Request::Report { refresh: false }).await, Response::Report { json: et_proto::logbook::NO_REPORT.into() });

    // Follow from inside the first line: it starts at the second; the
    // stored bytes come in one chunk, which says "live".
    let (mut up, mut down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::LogRead { machine: "gmktec".into(), session_id: id.into(), from: 5 }).await.unwrap();
    let Some(Response::LogChunk { offset, bytes, live }) = next(&mut down).await else { panic!("a chunk") };
    assert_eq!(String::from_utf8(bytes.clone()).unwrap(), format!("{reply}\n{title}\n"));
    assert_eq!((offset, offset - bytes.len() as u64, live), (stored, first.len() as u64 + 1, true));
    // A new line on gmktec arrives at once (the append wakes the follower).
    let later = r#"{"type":"user","uuid":"p2","message":{"role":"user","content":"Deploy it."}}"#;
    append(&transcript, &format!("{later}\n"));
    capture.tick(&sessions, &archives, &net).await;
    let Some(Response::LogChunk { bytes, live, .. }) = next(&mut down).await else { panic!("a live chunk") };
    assert_eq!((String::from_utf8(bytes).unwrap(), live), (format!("{later}\n"), true));
    // The app closes its side: the archive ends the stream.
    up.finish().unwrap();
    assert_eq!(next(&mut down).await, None);

    // Do not record: the archive drops the lines even before gmktec knows.
    assert_eq!(ask(&conn, Request::LogPause { machine: "gmktec".into(), mm_session: "claude".into(), paused: true }).await, Response::Pong);
    append(&transcript, "{\"secret\":\"hunter2\"}\n");
    capture.tick(&sessions, &archives, &net).await;
    assert!(!archived(&trigkey, id).contains("hunter2"));
    let Response::LogList(list) = ask(&conn, Request::LogSessions { since: 0 }).await else { panic!("a list") };
    assert!(list[0].paused);

    // Send the first exchange into gmktec (not typed: no session given).
    let selection = LogSelection::Turns { machine: "gmktec".into(), session_id: id.into(), turn_ids: vec!["p1".into()] };
    let (mut up, mut down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::LogSend { selection: selection.clone(), to: "gmktec".into(), session: String::new() }).await.unwrap();
    up.finish().unwrap();
    let paths = loop {
        match read_frame::<Response>(&mut down).await.unwrap() {
            Some(Response::Progress { .. }) => continue,
            Some(Response::Delivered { paths, typed }) => {
                assert!(!typed);
                break paths;
            }
            other => panic!("{other:?}"),
        }
    };
    assert!(paths[0].starts_with(&gmktec._dir.path().join("etd-downloads").display().to_string()), "{paths:?}");
    let doc = std::fs::read_to_string(&paths[0]).unwrap();
    assert!(doc.contains("# From the Logbook: gmktec/claude") && doc.contains("Why does CI fail?") && doc.contains("nixfmt."), "{doc}");
    assert!(!doc.contains("Deploy it."), "only the chosen exchange");
    // To the archive itself.
    let (mut up, mut down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::LogSend { selection, to: "trigkey".into(), session: String::new() }).await.unwrap();
    up.finish().unwrap();
    let Some(Response::Delivered { paths, .. }) = read_frame::<Response>(&mut down).await.unwrap() else { panic!("delivered") };
    assert!(std::fs::read_to_string(&paths[0]).unwrap().contains("Why does CI fail?"));

    // Refresh the report: progress, then the report.
    fake_claude(trigkey._dir.path(), &format!("gmktec/{id}"));
    let (mut up, mut down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::Report { refresh: true }).await.unwrap();
    up.finish().unwrap();
    let mut stages = Vec::new();
    let json = loop {
        match next(&mut down).await {
            Some(Response::ReportProgress { stage, done, total }) => stages.push(format!("{stage} {done}/{total}")),
            Some(Response::Report { json }) => break json,
            other => panic!("{other:?}"),
        }
    };
    assert!(stages.contains(&"Report 0/1".to_string()), "{stages:?}");
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(report["projects"][0]["sessions"][0]["key"], format!("gmktec/{id}"));
    let report_id = report["id"].as_str().unwrap().to_string();

    // The owner renames the project; the last report shows it at once.
    let rename = r#"{"decision":"edit","kind":"rename","name":"Green CI","project":"ci"}"#;
    assert_eq!(ask(&conn, Request::Grouping { change_json: rename.into() }).await, Response::Pong);
    assert!(matches!(ask(&conn, Request::Grouping { change_json: "{}".into() }).await, Response::Error(_)));
    let Response::Report { json } = ask(&conn, Request::Report { refresh: false }).await else { panic!("a report") };
    assert!(json.contains(r#""name":"Green CI""#), "{json}");

    // Send the project's card into gmktec.
    let selection = LogSelection::ReportSection { report_id, project_id: "ci".into() };
    let (mut up, mut down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::LogSend { selection, to: "gmktec".into(), session: String::new() }).await.unwrap();
    up.finish().unwrap();
    let paths = loop {
        match read_frame::<Response>(&mut down).await.unwrap() {
            Some(Response::Progress { .. }) => continue,
            Some(Response::Delivered { paths, .. }) => break paths,
            other => panic!("{other:?}"),
        }
    };
    let doc = std::fs::read_to_string(&paths[0]).unwrap();
    assert!(doc.starts_with("# From the Logbook report: Green CI") && doc.contains("gmktec/claude (Fix the build): works"), "{doc}");
}

/// An asker that leaves while the stored bytes go out: the archive stops at
/// once, also when the asker reads no more of them (a write would wait for it
/// until the connection ends).
#[tokio::test(flavor = "multi_thread")]
async fn a_follow_ends_when_the_asker_leaves_in_the_catch_up() {
    let book = MemoryLookup::new();
    let trigkey = Machine::start("trigkey", &book).await;
    let gmktec = Machine::start("gmktec", &book).await;
    let url = pair::invite_url(&trigkey.paths, &local_addr(&trigkey.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    logbook::save_settings(&trigkey.paths, &Settings { archive: true, ..Default::default() }).unwrap();
    let meta = et_proto::logbook::LogMeta {
        agent: "claude".into(),
        mm_session: "claude".into(),
        cwd: "/tmp".into(),
        repo: None,
        branch: None,
        status: "busy".into(),
        previous: None,
    };
    // More than a stream takes with nobody reading it.
    let line = format!("{{\"text\":\"{}\"}}\n", "x".repeat(1000));
    let mut store = Store::open(&trigkey.paths.logbook()).unwrap();
    store.append("gmktec", X, meta, 0, line.repeat(8 * 1024).as_bytes(), 1).unwrap();
    drop(store);

    let conn = gmktec.endpoint.connect(local_addr(&trigkey.endpoint), ALPN).await.unwrap();
    let (mut up, mut down) = conn.open_bi().await.unwrap();
    write_frame(&mut up, &Request::LogRead { machine: "gmktec".into(), session_id: X.into(), from: 0 }).await.unwrap();
    let Some(Response::LogChunk { live, .. }) = next(&mut down).await else { panic!("a chunk") };
    assert!(!live, "more to come");
    up.finish().unwrap();
    // Nothing is read here: only the archive's own look at `up` ends it.
    let ended = tokio::time::timeout(Duration::from_secs(5), down.received_reset()).await.expect("the archive stops");
    assert!(matches!(ended, Ok(Some(_))), "{ended:?}");
}

/// A stand-in for `claude -p` (the archive's `ETD_WATCHER_COMMAND`): a
/// digest, or a report with one project that holds `key`.
fn fake_claude(dir: &Path, key: &str) {
    let report = format!(
        r#"{{\"projects\":[{{\"id\":\"ci\",\"name\":\"CI\",\"goal\":\"green CI\",\"status\":\"active\",\"sessions\":[{{\"key\":\"{key}\",\"role\":\"works\"}}],\"progress\":\"ok\",\"next\":[]}}]}}"#
    );
    let script = format!(
        "case \"$(cat)\" in\n  *\"progress report of the owner\"*) printf '%s' '{{\"type\":\"result\",\"is_error\":false,\"result\":\"{report}\"}}' ;;\n  *) printf '%s' '{{\"type\":\"result\",\"is_error\":false,\"result\":\"Goal: green CI\"}}' ;;\nesac"
    );
    testing::script(dir, "claude", &script);
}

/// `claude --resume <id>` writes a new transcript without the old one: the
/// capture sends the old one too, as ended, and links the new one to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_session_brings_its_earlier_transcript() {
    let book = MemoryLookup::new();
    let trigkey = Machine::start("trigkey", &book).await;
    let gmktec = Machine::start("gmktec", &book).await;
    let url = pair::invite_url(&trigkey.paths, &local_addr(&trigkey.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    logbook::save_settings(&trigkey.paths, &Settings { archive: true, ..Default::default() }).unwrap();
    let env: etd::tmux::Env = std::env::vars().collect();
    let net = Net { endpoint: gmktec.endpoint.clone(), connections: Arc::default(), me: "gmktec".into() };
    let (archives, _) = logbook::archives(&gmktec.paths, &Default::default(), &net).await;

    let old = "14bbbb56-d376-4aeb-868a-1e3b09abb04e";
    let new = "fcca3b1b-6946-4e74-98f0-44205e969389";
    // The agent (and session leader): its command line says `--resume <old>`.
    let agent = Proc(Command::new("sh").args(["-c", "sleep 60; true", "claude", "--resume", old]).spawn().unwrap());
    let pid = agent.0.id();
    let sessions = vec![("claude2".to_string(), pid)];
    let claude = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(claude.path().join("sessions")).unwrap();
    std::fs::create_dir_all(claude.path().join("projects/-Users-x")).unwrap();
    std::fs::write(
        claude.path().join(format!("sessions/{pid}.json")),
        format!(r#"{{"pid":{pid},"sessionId":"{new}","cwd":"/tmp","status":"busy"}}"#),
    )
    .unwrap();
    let earlier = "{\"type\":\"user\",\"uuid\":\"p0\",\"message\":{\"role\":\"user\",\"content\":\"Plan the Logbook\"}}\n";
    std::fs::write(claude.path().join(format!("projects/-Users-x/{old}.jsonl")), earlier).unwrap();
    std::fs::write(claude.path().join(format!("projects/-Users-x/{new}.jsonl")), "{\"a\":1}\n").unwrap();

    let mut capture = Capture::new(vec![Box::new(Claude::at(claude.path().into()))], env);
    capture.tick(&sessions, &archives, &net).await;
    assert_eq!(archived(&trigkey, old), earlier, "the earlier transcript, whole");
    assert_eq!(archived(&trigkey, new), "{\"a\":1}\n");
    let entries = Store::read_entries(&trigkey.paths.logbook()).unwrap();
    let get = |id: &str| entries.iter().find(|e| e.session_id == id).unwrap().clone();
    assert_eq!((get(old).meta.status.as_str(), get(old).meta.mm_session.as_str()), ("gone", "claude2"));
    assert_eq!(get(new).meta.previous.as_deref(), Some(old));

    // A restart of etd: nothing twice, and the link stays.
    let mut again = Capture::new(vec![Box::new(Claude::at(claude.path().into()))], std::env::vars().collect());
    again.tick(&sessions, &archives, &net).await;
    assert_eq!(archived(&trigkey, old), earlier);
    let entries = Store::read_entries(&trigkey.paths.logbook()).unwrap();
    assert_eq!(entries.iter().find(|e| e.session_id == new).unwrap().meta.previous.as_deref(), Some(old));
}

/// "No answer" is not "I am no archive": the machine is named, so that the
/// one that keeps the Board is not forgotten.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_that_does_not_answer_is_named() {
    let book = MemoryLookup::new();
    let trigkey = Machine::start("trigkey", &book).await;
    let gmktec = Machine::start("gmktec", &book).await;
    let url = pair::invite_url(&trigkey.paths, &local_addr(&trigkey.endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&gmktec.endpoint, &gmktec.paths, &url, "gmktec").await.unwrap();
    logbook::save_settings(&trigkey.paths, &Settings { archive: true, ..Default::default() }).unwrap();
    let net = Net { endpoint: gmktec.endpoint.clone(), connections: Arc::default(), me: "gmktec".into() };

    let (archives, silent) = logbook::archives(&gmktec.paths, &Default::default(), &net).await;
    assert_eq!(archives.iter().map(|a| a.name("gmktec")).collect::<Vec<_>>(), ["trigkey"]);
    assert!(silent.is_empty(), "{silent:?}");

    trigkey.endpoint.close().await;
    let (archives, silent) = logbook::archives(&gmktec.paths, &Default::default(), &net).await;
    assert!(archives.is_empty());
    assert_eq!(silent.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["trigkey"], "{silent:?}");
}

// ---- "do not record" (Board #244) ----

type Transcript = (String, PathBuf);

/// The agents on gmktec, as a test says: those that run, and the transcript
/// the next new one goes on from.
#[derive(Clone, Default)]
struct Agents(Arc<std::sync::Mutex<(Vec<Live>, Option<Transcript>)>>);

impl Agents {
    /// Process `pid` is agent `id` and the leader of its manymux session
    /// (`in_session`); no other agent runs.
    fn run(&self, pid: u32, id: &str, transcript: &Path, from: Option<(&str, &Path)>) {
        let live = Live {
            agent: "claude",
            pid,
            session_id: id.into(),
            cwd: "/".into(),
            status: "busy".into(),
            transcript: transcript.into(),
            leaf: None,
        };
        *self.0.lock().unwrap() = (vec![live], from.map(|(id, path)| (id.into(), path.into())));
    }

    fn end(&self) {
        self.0.lock().unwrap().0.clear();
    }

    fn capture(&self, state: &Path) -> Capture {
        Capture::new(vec![Box::new(self.clone())], std::env::vars().collect())
            .remember_in(state.join("rekeyed.json"), state.join("names.json"))
    }
}

impl Reader for Agents {
    fn agent(&self) -> &'static str {
        "claude"
    }

    fn live(&mut self) -> Vec<Live> {
        self.0.lock().unwrap().0.clone()
    }

    fn resumed(&mut self, _: &[String]) -> Option<Transcript> {
        self.0.lock().unwrap().1.clone()
    }
}

/// Grok Build and Gemini CLI keep a transcript of a prompt without a UI too:
/// the one that writes etd's reports is no session of the owner's.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_that_writes_the_reports_is_not_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let logbook = tmp.path().join("logbook");
    std::fs::create_dir_all(logbook.join("watcher")).unwrap();
    let transcript = tmp.path().join("t.jsonl");
    std::fs::write(&transcript, "{}\n").unwrap();
    let here = Machine::start("here", &MemoryLookup::new()).await;
    let net = Net { endpoint: here.endpoint.clone(), connections: Arc::default(), me: "here".into() };
    let agents = Agents::default();
    let mut capture = agents.capture(tmp.path()).leave_out(&logbook);
    let pid = std::process::id();
    for (folder, recorded) in [(logbook.join("watcher").canonicalize().unwrap(), 0), (tmp.path().into(), 1)] {
        agents.run(pid, "s1", &transcript, None);
        agents.0.lock().unwrap().0[0].cwd = folder.display().to_string();
        let sent = capture.tick(&[("work".into(), pid)], &[], &net).await;
        assert_eq!(sent.len(), recorded, "{}", folder.display());
    }
}

/// Transcript, manymux session, bytes.
type Sent = (String, String, Vec<u8>);
/// Transcript, Pi's entry.
type Leaf = (String, Option<String>);

/// Stands in for the archive trigkey and keeps all that comes over the wire.
#[derive(Clone)]
struct Wire {
    endpoint: Endpoint,
    seen: Arc<std::sync::Mutex<Vec<Sent>>>,
    /// Pi's entries (`LogLeaf`), by transcript.
    leaves: Arc<std::sync::Mutex<Vec<Leaf>>>,
    /// It takes no lines of this transcript.
    refused: Arc<std::sync::Mutex<String>>,
}

impl Wire {
    async fn start(book: &MemoryLookup) -> Self {
        let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
        book.add_endpoint_info(local_addr(&endpoint));
        let wire = Self { endpoint, seen: Arc::default(), leaves: Arc::default(), refused: Arc::default() };
        tokio::spawn({
            let wire = wire.clone();
            async move {
                let mut reached: std::collections::HashMap<String, u64> = Default::default();
                let conn = wire.endpoint.accept().await.unwrap().await.unwrap();
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let (session_id, meta, offset, bytes) = match read_frame(&mut recv).await {
                        Ok(Some(Request::LogAppend { session_id, meta, offset, bytes })) => (session_id, meta, offset, bytes),
                        Ok(Some(Request::LogLeaf { session_id, leaf })) => {
                            wire.leaves.lock().unwrap().push((session_id, leaf));
                            write_frame(&mut send, &Response::Pong).await.unwrap();
                            send.finish().unwrap();
                            continue;
                        }
                        other => panic!("LogAppend or LogLeaf: {other:?}"),
                    };
                    let answer = if *wire.refused.lock().unwrap() == session_id {
                        Response::Error("a disk fault".into())
                    } else {
                        let at = reached.entry(session_id.clone()).or_default();
                        *at = (*at).max(offset + bytes.len() as u64);
                        Response::LogAck { offset: *at }
                    };
                    // Before the answer: the test looks as soon as it has that.
                    wire.seen.lock().unwrap().push((session_id, meta.mm_session, bytes));
                    write_frame(&mut send, &answer).await.unwrap();
                    send.finish().unwrap();
                }
            }
        });
        wire
    }

    /// What it answers `LogInfo` with, now.
    fn list(&self, paused: &[&str]) -> Vec<Archive> {
        vec![Archive::There {
            id: self.endpoint.id(),
            name: "trigkey".into(),
            paused: paused.iter().map(|p| p.to_string()).collect(),
            asked: std::time::Instant::now(),
        }]
    }

    fn text(&self) -> String {
        self.seen.lock().unwrap().iter().map(|(_, _, bytes)| String::from_utf8_lossy(bytes).into_owned()).collect()
    }

    /// The manymux sessions it heard of.
    fn sessions(&self) -> Vec<String> {
        let names: std::collections::BTreeSet<String> = self.seen.lock().unwrap().iter().map(|(_, name, _)| name.clone()).collect();
        names.into_iter().collect()
    }
}

async fn gmktec(book: &MemoryLookup) -> Net {
    let endpoint = Endpoint::builder(presets::Minimal).address_lookup(book.clone()).bind().await.unwrap();
    Net { endpoint, connections: Arc::default(), me: "gmktec".into() }
}

const SECRET: &str = "{\"secret\":\"hunter2\"}\n";
const X: &str = "14bbbb56-d376-4aeb-868a-1e3b09abb04e";
const Y: &str = "fcca3b1b-6946-4e74-98f0-44205e969389";

/// This machine's manymux sessions: one.
fn in_session(name: &str, leader: u32) -> Vec<(String, u32)> {
    vec![(name.to_string(), leader)]
}

/// A conversation of a paused session goes on in another session: with a new
/// transcript or the same one, nothing of it leaves this machine, and the
/// other session is not paused with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_conversation_that_goes_on_in_another_session_is_not_sent() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    let dir = tempfile::tempdir().unwrap();
    let (x, y) = (dir.path().join("x.jsonl"), dir.path().join("y.jsonl"));
    std::fs::write(&x, SECRET).unwrap();
    let agents = Agents::default();
    let mut capture = agents.capture(dir.path());

    agents.run(1, X, &x, None);
    capture.tick(&in_session("secret", 1), &wire.list(&["secret"]), &net).await;
    agents.end();
    capture.tick(&[], &wire.list(&["secret"]), &net).await;
    assert!(capture.tick(&[], &wire.list(&["secret"]), &net).await.is_empty(), "it is over");

    // `claude --resume X` in `work`: a new transcript, with X's lines.
    std::fs::write(&y, SECRET).unwrap();
    agents.run(2, Y, &y, Some((X, &x)));
    let withheld = |capture: &Capture| capture.withheld().iter().cloned().collect::<Vec<_>>();
    let mut sessions = in_session("work", 2);
    sessions.push(("other".into(), 3));
    let statuses = capture.tick(&sessions, &wire.list(&["secret"]), &net).await;
    assert!(statuses.iter().all(|s| s.paused), "{statuses:?}");
    assert_eq!((wire.text().as_str(), wire.sessions()), ("", vec!["secret".to_string()]));
    // Nor what it changes in its folder (Board #479), also once it ended there.
    assert_eq!(withheld(&capture), ["work"]);
    agents.end();
    capture.tick(&sessions, &wire.list(&["secret"]), &net).await;
    assert_eq!(withheld(&capture), ["work"]);

    // The same transcript goes on, and etd restarts.
    for mut capture in [capture, agents.capture(dir.path())] {
        agents.run(2, X, &x, None);
        append(&x, SECRET);
        capture.tick(&in_session("work", 2), &wire.list(&["secret"]), &net).await;
        assert_eq!((wire.text().as_str(), wire.sessions()), ("", vec!["secret".to_string()]));
    }

    // The owner records `secret` again: the new lines go, as `work`'s.
    append(&x, "{\"open\":1}\n");
    let mut capture = agents.capture(dir.path());
    capture.tick(&in_session("work", 2), &wire.list(&[]), &net).await;
    assert_eq!(wire.text(), "{\"open\":1}\n");
    assert!(withheld(&capture).is_empty());
    assert!(wire.sessions().contains(&"work".to_string()));
}

/// Nobody here knows where the earlier transcript ran (it is older than this
/// etd): it goes only to an archive that records every session of ours.
#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_transcript_from_an_unknown_session_is_not_sent_while_one_is_paused() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    let dir = tempfile::tempdir().unwrap();
    let (x, y) = (dir.path().join("x.jsonl"), dir.path().join("y.jsonl"));
    std::fs::write(&x, SECRET).unwrap();
    std::fs::write(&y, "{\"n\":1}\n").unwrap();
    let agents = Agents::default();
    agents.run(1, Y, &y, Some((X, &x)));
    agents.capture(dir.path()).tick(&in_session("work", 1), &wire.list(&["secret"]), &net).await;
    assert_eq!(wire.text(), "{\"n\":1}\n");
    assert!(wire.seen.lock().unwrap().iter().all(|(id, ..)| id == Y), "nothing about X");
}

/// The rename and a restart of etd come before the archive's next list.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_session_renamed_before_a_restart_stays_paused() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    let dir = tempfile::tempdir().unwrap();
    let x = dir.path().join("x.jsonl");
    std::fs::write(&x, SECRET).unwrap();
    let agents = Agents::default();
    agents.run(1, X, &x, None);
    agents.capture(dir.path()).tick(&in_session("secret", 1), &wire.list(&["secret"]), &net).await;

    append(&x, SECRET);
    let mut capture = agents.capture(dir.path());
    let old_list = wire.list(&["secret"]);
    capture.tick(&in_session("guide", 1), &old_list, &net).await;
    append(&x, SECRET);
    let statuses = capture.tick(&in_session("guide", 1), &old_list, &net).await;
    assert_eq!((wire.text().as_str(), statuses[0].paused), ("", true));
    assert!(wire.sessions().contains(&"guide".to_string()), "the archive hears the new name, and pauses it");
}

/// The transcript is away at the tick after the rename: the archive heard
/// nothing, so a newer list without the new name says nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_that_was_not_told_a_new_name_does_not_end_the_pause() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    let dir = tempfile::tempdir().unwrap();
    let x = dir.path().join("x.jsonl");
    std::fs::write(&x, SECRET).unwrap();
    let agents = Agents::default();
    agents.run(1, X, &x, None);
    let mut capture = agents.capture(dir.path());
    capture.tick(&in_session("secret", 1), &wire.list(&["secret"]), &net).await;
    std::fs::rename(&x, dir.path().join("away")).unwrap();
    capture.tick(&in_session("guide", 1), &wire.list(&["secret"]), &net).await;
    std::fs::rename(dir.path().join("away"), &x).unwrap();
    append(&x, SECRET);
    capture.tick(&in_session("guide", 1), &wire.list(&["secret"]), &net).await;
    assert_eq!(wire.text(), "");
}

/// On the archive itself, a pause and a rename count at once.
#[tokio::test(flavor = "multi_thread")]
async fn the_archives_own_paused_sessions_count_at_once() {
    let book = MemoryLookup::new();
    let net = gmktec(&book).await;
    let dir = tempfile::tempdir().unwrap();
    let x = dir.path().join("x.jsonl");
    std::fs::write(&x, "{\"n\":1}\n").unwrap();
    let store = Arc::new(tokio::sync::Mutex::new(Store::open(&dir.path().join("logbook")).unwrap()));
    let archives = [Archive::Here { store: store.clone(), appended: Arc::default() }];
    let agents = Agents::default();
    agents.run(1, X, &x, None);
    let mut capture = agents.capture(dir.path());
    assert!(!capture.tick(&in_session("claude", 1), &archives, &net).await[0].paused);

    // `LogPause`, then a rename.
    store.lock().await.set_paused("gmktec", "claude", true, 2).unwrap();
    append(&x, SECRET);
    for name in ["claude", "guide", "guide"] {
        assert!(capture.tick(&in_session(name, 1), &archives, &net).await[0].paused, "{name}");
        append(&x, SECRET);
    }
    assert_eq!(store.lock().await.paused_for("gmktec"), ["claude", "guide"]);
    let text = std::fs::read_to_string(dir.path().join(format!("logbook/gmktec/{X}.jsonl"))).unwrap();
    assert!(text.starts_with("{\"n\":1}\n") && !text.contains("hunter2"), "{text}");
}

// ---- One transcript in trouble (Board #272) ----

/// Its id leaves no room for `-r2`: the archive is not asked every tick for
/// what it cannot get.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_transcript_with_a_long_id_is_given_up() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    let dir = tempfile::tempdir().unwrap();
    let (x, id) = (dir.path().join("x.jsonl"), "x".repeat(63));
    std::fs::write(&x, "{\"n\":1}\n{\"n\":2}\n").unwrap();
    let agents = Agents::default();
    agents.run(1, &id, &x, None);
    let mut capture = agents.capture(dir.path());
    capture.tick(&in_session("claude", 1), &wire.list(&[]), &net).await;
    std::fs::write(&x, "{\"n\":3}\n").unwrap();
    capture.tick(&in_session("claude", 1), &wire.list(&[]), &net).await;
    let asked = wire.seen.lock().unwrap().len();
    for _ in 0..3 {
        capture.tick(&in_session("claude", 1), &wire.list(&[]), &net).await;
    }
    assert_eq!(wire.seen.lock().unwrap().len(), asked, "not asked again");
    agents.end();
    capture.tick(&[], &wire.list(&[]), &net).await;
    assert!(capture.tick(&[], &wire.list(&[]), &net).await.is_empty(), "dropped when it ends");
}

/// The archive answers that it cannot take one transcript: the others go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_transcript_the_archive_refuses_does_not_stop_the_others() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    *wire.refused.lock().unwrap() = X.into();
    let dir = tempfile::tempdir().unwrap();
    let (x, y) = (dir.path().join("x.jsonl"), dir.path().join("y.jsonl"));
    std::fs::write(&x, "{\"x\":1}\n").unwrap();
    std::fs::write(&y, "{\"y\":1}\n").unwrap();
    let agents = Agents::default();
    agents.run(1, Y, &y, Some((X, &x)));
    let mut capture = agents.capture(dir.path());
    capture.tick(&in_session("claude", 1), &wire.list(&[]), &net).await;
    append(&y, "{\"y\":2}\n");
    capture.tick(&in_session("claude", 1), &wire.list(&[]), &net).await;
    assert_eq!(wire.text(), "{\"y\":1}\n{\"y\":2}\n");
    assert_eq!(wire.seen.lock().unwrap().iter().filter(|(id, ..)| id == X).count(), 1, "X rests");
}

/// Replaced twice while an archive was away, with a restart of etd between:
/// it hears of each earlier transcript that it ended, once.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_that_was_away_hears_that_each_replaced_transcript_ended() {
    let book = MemoryLookup::new();
    let net = gmktec(&book).await;
    let dir = tempfile::tempdir().unwrap();
    let x = dir.path().join("x.jsonl");
    let archive = |name: &str| {
        let store = Arc::new(tokio::sync::Mutex::new(Store::open(&dir.path().join(name)).unwrap()));
        (store.clone(), Archive::Here { store, appended: Arc::default() })
    };
    let (first, here) = archive("first");
    let agents = Agents::default();
    agents.run(1, X, &x, None);
    for text in ["{\"n\":111}\n", "{\"n\":22}\n", "{\"n\":3}\n"] {
        std::fs::write(&x, text).unwrap();
        let mut capture = agents.capture(dir.path());
        for _ in 0..3 {
            capture.tick(&in_session("claude", 1), std::slice::from_ref(&here), &net).await;
        }
    }
    let states = |store: &Store| store.entries().map(|e| (e.session_id.replace(X, "x"), e.meta.status.clone())).collect::<Vec<_>>();
    let ended = |id: &str| (id.to_string(), "gone".to_string());
    let all = [ended("x"), ended("x-r2"), ("x-r3".to_string(), "busy".to_string())];
    assert_eq!(states(&*first.lock().await), all);

    // `Here` is by name, and the name is this machine's: another name is another archive.
    let (second, there) = archive("second");
    let other = Net { me: "other".into(), ..net.clone() };
    let mut capture = agents.capture(dir.path());
    capture.tick(&in_session("claude", 1), std::slice::from_ref(&there), &other).await;
    assert_eq!(states(&*second.lock().await), all);
}

/// A line too long for one frame: the archive notes that it is missing.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_too_long_to_send_leaves_a_gap_line() {
    let book = MemoryLookup::new();
    let net = gmktec(&book).await;
    let dir = tempfile::tempdir().unwrap();
    let x = dir.path().join("x.jsonl");
    // Two bytes per letter: a cut anywhere could be inside one.
    let long = format!("{{\"long\":\"{}\"}}\n", "é".repeat(8 * 1024 * 1024));
    std::fs::write(&x, format!("{{\"n\":1}}\n{long}{{\"n\":2}}\n")).unwrap();
    let store = Arc::new(tokio::sync::Mutex::new(Store::open(&dir.path().join("logbook")).unwrap()));
    let agents = Agents::default();
    agents.run(1, X, &x, None);
    agents.capture(dir.path()).tick(&in_session("claude", 1), &[Archive::Here { store, appended: Arc::default() }], &net).await;
    let text = std::fs::read_to_string(dir.path().join(format!("logbook/gmktec/{X}.jsonl"))).unwrap();
    assert_eq!(text, format!("{{\"n\":1}}\n{{\"type\":\"etd-gap\",\"skipped\":{}}}\n{{\"n\":2}}\n", long.len()));
}

/// claude has a process group of its own, so Ctrl-C reaches only etd.
#[tokio::test]
async fn ctrl_c_on_a_report_ends_claude_too() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().into());
    logbook::save_settings(&paths, &Settings { archive: true, ..Default::default() }).unwrap();
    let line = b"{\"type\":\"user\",\"message\":{\"content\":\"hello\"}}\n";
    let meta = et_proto::logbook::LogMeta::default();
    let id = "516c17a0-d720-4ef2-be81-4c77fa6c9f7b";
    Store::open(&paths.logbook()).unwrap().append("gmktec", id, meta, 0, line, etd::config::now_secs()).unwrap();
    let at = dir.path().display();
    testing::script(dir.path(), "claude", &format!("echo $$ > {at}/new && mv {at}/new {at}/pid && exec sleep 60"));
    let mut etd = tokio::process::Command::new(env!("CARGO_BIN_EXE_etd"))
        .args(["logbook", "report", "--refresh"])
        .env("ETD_HOME", dir.path())
        .env("HOME", dir.path())
        .env("ETD_WATCHER_COMMAND", dir.path().join("claude"))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // SAFETY: plain system calls, to processes this test started.
    let kill = |pid: i32, signal| unsafe { libc::kill(pid, signal) };
    let ended = tokio::time::timeout(Duration::from_secs(30), async {
        let claude: i32 = loop {
            match std::fs::read_to_string(dir.path().join("pid")) {
                Ok(pid) => break pid.trim().parse().unwrap(),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        kill(etd.id().unwrap() as i32, libc::SIGINT);
        assert!(!etd.wait().await.unwrap().success());
        while kill(claude, 0) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    ended.await.expect("etd and claude end");
}

/// A Pi that etd's extension registered (a `bash` named `pi`, as Pi
/// names its process: see run_pi in src/logbook/pi.rs), in the manymux session of this test's process.
/// It is registered once it says that it runs, as the extension writes from
/// inside Pi: `spawn` returns while the new process has no arguments in
/// `/proc` yet, and etd sees no Pi there (Board #484).
fn pi_with_extension(home: &Path, session_id: &str, file: Option<&Path>) -> Child {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let mut pi = Command::new("bash");
    pi.arg0("pi").args(["-c", "echo; read _"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
    let mut child = pi.spawn().unwrap();
    child.stdout.take().unwrap().read_exact(&mut [0]).unwrap();
    let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let live = home.join(".pi/agent/etd/live");
    std::fs::create_dir_all(&live).unwrap();
    let path = live.join(format!("{}.json", child.id()));
    let json = serde_json::json!({"etd": 1, "pid": child.id(), "started": started, "session_id": session_id,
        "session_file": file, "leaf": null, "cwd": "/w"});
    std::fs::write(&path, json.to_string()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    child
}

/// Pi under the capture rules: nothing of a paused session leaves the
/// machine, and `pi --no-session` makes no history at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_pi_session_is_recorded_only_as_the_owner_allows() {
    let book = MemoryLookup::new();
    let (wire, net) = (Wire::start(&book).await, gmktec(&book).await);
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join(".pi/agent/sessions/--w--");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("2026-12-27T03-27-45-279Z_{X}.jsonl"));
    std::fs::write(&file, format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{X}\",\"cwd\":\"/w\"}}\n{SECRET}")).unwrap();
    let env: etd::tmux::Env = [("HOME".to_string(), home.path().display().to_string())].into();
    let reader = || etd::logbook::pi::Pi::from_env(&env).unwrap();
    let me = in_session("secret", std::process::id());

    let mut ephemeral = pi_with_extension(home.path(), Y, None);
    let mut capture = Capture::new(vec![Box::new(reader())], std::env::vars().collect());
    assert!(capture.tick(&me, &wire.list(&[]), &net).await.is_empty(), "--no-session: nothing to record");
    ephemeral.kill().unwrap();
    ephemeral.wait().unwrap();

    let mut pi = pi_with_extension(home.path(), X, Some(&file));
    let mut capture = Capture::new(vec![Box::new(reader())], std::env::vars().collect());
    let statuses = capture.tick(&me, &wire.list(&["secret"]), &net).await;
    assert_eq!(statuses.iter().map(|s| (s.session_id.as_str(), s.paused)).collect::<Vec<_>>(), [(X, true)]);
    assert_eq!(wire.text(), "", "paused: nothing leaves");

    // Recorded again: only what Pi writes from then on.
    capture.tick(&me, &wire.list(&[]), &net).await;
    append(&file, "{\"open\":1}\n");
    capture.tick(&me, &wire.list(&[]), &net).await;
    assert_eq!(wire.text(), "{\"open\":1}\n");
    assert!(wire.seen.lock().unwrap().iter().all(|(id, _, _)| id == X), "only the registered session");

    // `/tree` back to the first entry, with no new line: the archive learns
    // where Pi is. A new line: at the last line's again.
    let entry = |id: &str, parent: &str| format!("{{\"type\":\"message\",\"id\":\"{id}\",\"parentId\":\"{parent}\"}}\n");
    append(&file, &(entry("e1", "") + &entry("e2", "e1")));
    std::thread::sleep(Duration::from_millis(50));
    let registration = home.path().join(format!(".pi/agent/etd/live/{}.json", pi.id()));
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&registration).unwrap()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    (json["leaf"], json["updated"]) = ("e1".into(), now.into());
    std::fs::write(&registration, json.to_string()).unwrap();
    capture.tick(&me, &wire.list(&[]), &net).await;
    std::thread::sleep(Duration::from_millis(50));
    append(&file, &entry("e3", "e1"));
    capture.tick(&me, &wire.list(&[]), &net).await;
    let leaves = wire.leaves.lock().unwrap().clone();
    assert_eq!(leaves, [(X.to_string(), None), (X.into(), Some("e1".into())), (X.into(), None)]);
    pi.kill().unwrap();
    pi.wait().unwrap();
}
