//! The app's calls against a real etd in this process (api.rs has each field,
//! against a machine that the test plays): the two agree on what goes over the
//! wire. Offline endpoints on localhost, all files in temporary folders.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use et_link::{log_reader, Link, LinkError, LogContent, LogKey, LogSelection, RemoteHost, ReportProgress, SendProgress};
use et_proto::logbook::LogMeta;
use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::{forward, logbook, network, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Quiet;

impl SendProgress for Quiet {
    fn on_progress(&self, _: u64, _: u64) {}
}

impl ReportProgress for Quiet {
    fn on_progress(&self, _: String, _: u32, _: u32) {}
}

struct Machine {
    home: tempfile::TempDir,
    paths: Paths,
    endpoint: Endpoint,
    state: Arc<server::State>,
    _router: Router,
}

/// The machine "hub", a Logbook archive, and the app connected to it.
async fn hub_and_app() -> (Machine, MemoryLookup, Arc<RemoteHost>, Arc<Link>) {
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::at(home.path().join("etd"));
    let book = MemoryLookup::new();
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    book.add_endpoint_info(EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
    network::ensure(&paths, endpoint.id(), "hub").unwrap();
    logbook::save_settings(&paths, &logbook::Settings { archive: true, nightly: false, ..Default::default() }).unwrap();
    let env =
        [("HOME".to_string(), home.path().display().to_string()), ("PATH".to_string(), "/usr/bin:/bin".to_string())].into_iter().collect();
    let state = server::State::new(paths.clone(), env);
    let _router = server::serve(endpoint.clone(), state.clone());

    let phone = SecretKey::generate();
    network::admit(&paths, endpoint.id(), phone.public(), "phone", Kind::Device).unwrap();
    let app = Endpoint::builder(presets::Minimal).secret_key(phone).address_lookup(book.clone()).bind().await.unwrap();
    let link = Link::from_endpoint(app);
    let host = link.connect(endpoint.id().to_string(), None).await.unwrap();
    (Machine { home, paths, endpoint, state, _router }, book, host, link)
}

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_its_lan_and_its_agents() {
    let (hub, _book, host, _link) = hub_and_app().await;
    let info = host.hello("test".into()).await.unwrap();
    assert_eq!((info.host_name, info.etd_version.as_str()), (etd::tmux::host_name(), env!("CARGO_PKG_VERSION")));
    // With tmux or without: `hello` and `list_sessions` say the same.
    assert_ne!(info.tmux.is_some(), info.tmux_error.is_some());
    if info.tmux.is_none() {
        assert!(matches!(host.list_sessions().await, Err(LinkError::Remote { message }) if message.contains("tmux")));
    }

    let lan = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = lan.local_addr().unwrap().port();
    let refused = host.connect_lan("127.0.0.1".into(), port).await;
    assert!(matches!(refused, Err(LinkError::Remote { .. })), "off until a rule lists it");
    hub.state.set_forward(forward::parse(&format!("127.0.0.1:{port}")).unwrap());
    hub.state.set_lan_bookmarks(forward::parse_bookmarks("NAS=http://nas.local"));
    let marks = host.lan_bookmarks().await.unwrap();
    assert_eq!((marks[0].name.as_str(), marks[0].url.as_str()), ("NAS", "http://nas.local"));
    let page = async {
        let (mut tcp, _) = lan.accept().await.unwrap();
        let mut asked = Vec::new();
        tcp.read_to_end(&mut asked).await.unwrap();
        tcp.write_all(b"page for ").await.unwrap();
        tcp.write_all(&asked).await.unwrap();
    };
    let app = async {
        let stream = host.connect_lan("127.0.0.1".into(), port).await.unwrap();
        stream.write(b"me".to_vec()).await.unwrap();
        stream.finish().await;
        let mut got = Vec::new();
        loop {
            match stream.read().await.unwrap() {
                part if part.is_empty() => return got,
                part => got.extend(part),
            }
        }
    };
    assert_eq!(tokio::join!(page, app).1, b"page for me");

    let agents = host.agents().await.unwrap();
    let profiles: Vec<String> = et_link::agent_profiles().into_iter().map(|p| p.id).collect();
    assert_eq!(agents.iter().map(|a| a.id.clone()).collect::<Vec<_>>(), profiles, "one for each profile");

    // The instruction files: write one, change it, undo.
    let file = "~/.claude/CLAUDE.md".to_string();
    assert_eq!(host.config_write(file.clone(), String::new(), "Be brief.\n".into()).await.unwrap(), "", "no old file");
    let listed = async || json(&host.agent_config().await.unwrap())["files"][0].clone();
    let first = listed().await;
    assert_eq!((first["path"].as_str(), first["content"].as_str()), (Some(file.as_str()), Some("Be brief.\n")));
    let base = first["sha256"].as_str().unwrap().to_string();
    let backup = host.config_write(file.clone(), base.clone(), "Be kind.\n".into()).await.unwrap();
    assert_eq!(std::fs::read_to_string(backup).unwrap(), "Be brief.\n");
    let stale = host.config_write(file, base, "x".into()).await;
    assert!(matches!(stale, Err(LinkError::Remote { .. })), "{stale:?}");
    assert_eq!(std::fs::read_to_string(hub.home.path().join(".claude/CLAUDE.md")).unwrap(), "Be kind.\n");

    // No agent waits with a question here: said, not typed.
    let answer = host.answer("none".into(), "id".into(), "Yes".into()).await;
    assert!(!matches!(answer, Ok(true)), "{answer:?}");

    // What a session's folder changed (Board #448): only a session's name.
    let changes = host.folder_changes("../x".into(), "/w".into(), false).await;
    assert!(matches!(&changes, Err(LinkError::Remote { message }) if message.contains("not a session's name")), "{changes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_logbook_of_an_archive() {
    let (hub, book, host, _link) = hub_and_app().await;
    assert_eq!(host.network().await.unwrap().archive, ["hub"]);
    assert!(host.logbook_sessions(0).await.unwrap().is_empty());
    assert!(json(&host.report(false, Arc::new(Quiet)).await.unwrap())["id"].is_null(), "no report yet");
    assert!(json(&host.meta(false, Arc::new(Quiet)).await.unwrap())["id"].is_null(), "no run yet");

    // Another machine of the network sends a transcript.
    let laptop = SecretKey::generate();
    network::admit(&hub.paths, hub.endpoint.id(), laptop.public(), "laptop", Kind::Machine).unwrap();
    let laptop = Endpoint::builder(presets::Minimal).secret_key(laptop).address_lookup(book).bind().await.unwrap();
    let conn = laptop.connect(hub.endpoint.id(), ALPN).await.unwrap();
    let lines = [
        r#"{"type":"user","uuid":"u1","timestamp":"2026-12-01T10:00:00Z","message":{"role":"user","content":"Fix the build"}}"#,
        r#"{"type":"assistant","uuid":"a1","timestamp":"2026-12-01T10:00:05Z","message":{"role":"assistant","content":[{"type":"text","text":"Fixed."}]}}"#,
        r#"{"type":"user","uuid":"u2","timestamp":"2026-12-01T10:01:00Z","message":{"role":"user","content":"No, that is wrong"}}"#,
    ];
    let bytes = (lines.join("\n") + "\n").into_bytes();
    let meta = LogMeta { agent: "claude".into(), mm_session: "work".into(), cwd: "/w".into(), status: "idle".into(), ..Default::default() };
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &Request::LogAppend { session_id: "s-1".into(), meta, offset: 0, bytes: bytes.clone() }).await.unwrap();
    send.finish().unwrap();
    assert_eq!(read_frame(&mut recv).await.unwrap(), Some(Response::LogAck { offset: bytes.len() as u64 }));

    let list = host.logbook_sessions(0).await.unwrap();
    let key = LogKey { machine: "laptop".into(), session_id: "s-1".into() };
    assert_eq!((list.len(), &list[0].key, list[0].mm_session.as_str(), list[0].bytes), (1, &key, "work", bytes.len() as u64));
    let stream = host.logbook_follow(key.clone(), 0).await.unwrap();
    let chunk = stream.next().await.unwrap();
    assert_eq!((chunk.lines.as_slice(), chunk.offset, chunk.live), (&lines.map(String::from)[..], bytes.len() as u64, true));
    stream.close();

    let overview = json(&host.logbook_overview(0).await.unwrap());
    let session = &overview["sessions"][0];
    assert_eq!((session["key"].as_str(), session["said"].as_str()), (Some("laptop/s-1"), Some("Fixed.")), "{overview}");
    let signals = json(&host.logbook_signals(0).await.unwrap());
    assert_eq!(
        (signals["signals"][0]["kind"].as_str(), signals["signals"][0]["uuid"].as_str()),
        (Some("correction"), Some("u2")),
        "{signals}"
    );

    // Full-text search: the turn, by the id that the app has, in pages.
    let found = json(&host.logbook_search("fix".into(), 0, None).await.unwrap());
    let hit = &found["hits"][0];
    assert_eq!(
        (hit["key"].as_str(), hit["turn"].as_str(), hit["snippet"].as_str()),
        (Some("laptop/s-1"), Some("u1"), Some("Fix the build"))
    );
    assert_eq!((hit["time"].as_u64(), found["hits"].as_array().unwrap().len()), (Some(1_796_119_200), 1), "{found}");
    assert!(found["next"].is_null(), "{found}");
    let page = json(&host.logbook_search("i".into(), 1, None).await.unwrap());
    assert_eq!(page["hits"][0]["turn"], "u2", "the newest first: {page}");
    assert!(json(&host.logbook_search(" * ".into(), 0, None).await.unwrap())["hits"].as_array().unwrap().is_empty());
    let bad = host.logbook_search("fix".into(), 0, Some("x".into())).await;
    assert!(matches!(bad, Err(LinkError::Remote { .. })), "{bad:?}");

    host.logbook_pause("laptop".into(), "work".into(), true).await.unwrap();
    assert!(host.logbook_sessions(0).await.unwrap()[0].paused);
    host.logbook_pause("laptop".into(), "work".into(), false).await.unwrap();
    assert!(!host.logbook_sessions(0).await.unwrap()[0].paused);

    host.grouping(r#"{"decision":"edit","kind":"rename","project":"etd","name":"The daemon"}"#.into()).await.unwrap();
    assert!(matches!(host.grouping("{}".into()).await, Err(LinkError::Remote { .. })));
    host.meta_decision(r#"{"decision":"reject","finding":"f1"}"#.into()).await.unwrap();
    assert!(matches!(host.meta_decision("{}".into()).await, Err(LinkError::Remote { .. })));

    // To a machine that is off: refused with a reason, not a hang.
    let turns = LogSelection::Turns { key, turn_ids: vec!["u1".into()] };
    let sent = host.logbook_send(turns, "nobody".into(), String::new(), Arc::new(Quiet)).await;
    assert!(matches!(sent, Err(LinkError::Remote { .. })), "{sent:?}");
}

/// What the archive says about a transcript, and the turns that the app reads
/// of it (et-transcript): the same prompt and reply, the same question, and
/// each signal and each "Send to session" names a turn that the app has.
#[tokio::test(flavor = "multi_thread")]
async fn the_archive_and_the_app_have_the_same_turns() {
    let (hub, book, host, _link) = hub_and_app().await;
    let laptop = SecretKey::generate();
    network::admit(&hub.paths, hub.endpoint.id(), laptop.public(), "laptop", Kind::Machine).unwrap();
    let laptop = Endpoint::builder(presets::Minimal).secret_key(laptop).address_lookup(book).bind().await.unwrap();
    let conn = laptop.connect(hub.endpoint.id(), ALPN).await.unwrap();
    let append = async |agent: &str, offset: usize, bytes: &str| {
        let meta = LogMeta { agent: agent.into(), mm_session: agent.into(), cwd: "/w".into(), status: "idle".into(), ..Default::default() };
        let request =
            Request::LogAppend { session_id: format!("s-{agent}"), meta, offset: offset as u64, bytes: bytes.as_bytes().to_vec() };
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_frame(&mut send, &request).await.unwrap();
        send.finish().unwrap();
        let end = (offset + bytes.len()) as u64;
        assert_eq!(read_frame(&mut recv).await.unwrap(), Some(Response::LogAck { offset: end }));
    };
    let key = |agent: &str| LogKey { machine: "laptop".into(), session_id: format!("s-{agent}") };
    let session = async |agent: &str| {
        let overview = json(&host.logbook_overview(0).await.unwrap());
        let sessions = overview["sessions"].as_array().unwrap();
        sessions.iter().find(|s| s["key"] == format!("laptop/s-{agent}")).unwrap().clone()
    };
    let text = |part: &et_link::LogPart| match &part.content {
        LogContent::Text { text } => Some(text.clone()),
        _ => None,
    };

    let queued = r#"{"type":"attachment","uuid":"q1","attachment":{"type":"queued_command","humanTurn":true,"prompt":"And push it, yes"}}"#;
    let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/transcripts");
    for agent in ["claude", "codex", "gemini", "grok", "antigravity"] {
        let mut lines = std::fs::read_to_string(fixtures.join(format!("{agent}.jsonl"))).unwrap();
        if agent == "claude" {
            lines.push_str(&format!("{queued}\n"));
        }
        // Up to the question that ends the first turn, if there is one.
        let answer = lines.split_inclusive('\n').take_while(|line| !line.contains("yes")).map(str::len).sum::<usize>();
        append(agent, 0, &lines[..answer]).await;
        let stream = host.logbook_follow(key(agent), 0).await.unwrap();
        let reader = log_reader(key(agent), agent.into()).unwrap();
        while !reader.read(stream.next().await.unwrap()).live {}
        let first = reader.turns();
        let ask = session(agent).await;
        if agent != "claude" {
            let asked = first[0].parts.iter().find(|part| Some(part.entry.as_str()) == ask["ask_id"].as_str());
            let asked = asked.and_then(text).unwrap_or_else(|| panic!("{agent}: {ask}"));
            assert!(asked.ends_with(ask["ask"].as_str().unwrap()), "{agent}: {asked}");
        }

        // The rest, live.
        append(agent, answer, &lines[answer..]).await;
        while reader.next_offset() < lines.len() as u64 {
            assert!(!reader.read(stream.next().await.unwrap()).reset);
        }
        stream.close();
        let turns = reader.turns();
        assert_eq!(turns[0].id, first[0].id, "{agent}");
        let seen = session(agent).await;
        assert_eq!(seen["prompts"], turns.len(), "{agent}: {seen}");
        assert_eq!(seen["asked"], turns.last().unwrap().prompt, "{agent}");
        let said = turns.iter().flat_map(|turn| &turn.parts).filter_map(text).next_back().unwrap();
        assert_eq!(seen["said"], said, "{agent}");
        assert!(seen["ask"].is_null(), "{agent}: it is answered");

        let signals = json(&host.logbook_signals(0).await.unwrap());
        let signals = signals["signals"].as_array().unwrap().iter().filter(|s| s["key"] == seen["key"]);
        let signals: Vec<_> = signals.collect();
        assert!(!signals.is_empty(), "{agent}");
        for signal in signals {
            let turn = turns.iter().find(|turn| signal["turn"] == turn.id).unwrap_or_else(|| panic!("{agent}: {signal}"));
            if ["interrupt", "compact"].contains(&signal["kind"].as_str().unwrap()) {
                assert!(turn.parts.iter().any(|part| signal["uuid"] == part.entry), "{agent}: {signal}");
            }
        }

        let selection = LogSelection::Turns { key: key(agent), turn_ids: turns.iter().map(|turn| turn.id.clone()).collect() };
        let sent = host.logbook_send(selection, "hub".into(), String::new(), Arc::new(Quiet)).await.unwrap();
        let doc = std::fs::read_to_string(&sent.paths[0]).unwrap();
        for turn in &turns {
            assert!(doc.contains(&format!("\n\n{}\n\n### ", turn.prompt)), "{agent}: {doc}");
            assert!(turn.parts.iter().filter_map(text).all(|text| doc.contains(&text)), "{agent}: {doc}");
        }
    }

    // An agent of a later version: recorded, and not taken for Claude Code.
    append("later", 0, "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"Fix it\"}}\n").await;
    let seen = session("later").await;
    assert_eq!((seen["agent"].as_str(), seen["prompts"].as_u64(), seen["asked"].as_str()), (Some("later"), Some(0), None));
    assert!(log_reader(key("later"), "later".into()).is_none());
    let turns = LogSelection::Turns { key: key("later"), turn_ids: vec!["u1".into()] };
    match host.logbook_send(turns, "hub".into(), String::new(), Arc::new(Quiet)).await {
        Err(LinkError::Remote { message }) => assert!(message.contains("cannot read the transcripts of \"later\""), "{message}"),
        other => panic!("{other:?}"),
    }
}
