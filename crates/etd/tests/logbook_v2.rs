//! et-ios docs/PLAN-logbook-v2.md: the requests 34–39 over et/1 (the Logbook
//! ones need an archive; AgentConfig and ConfigWrite work on any machine).
use std::net::{Ipv4Addr, SocketAddr};

use et_proto::network::Kind;
use et_proto::{read_frame, write_frame, Request, Response, ALPN};
use etd::config::Paths;
use etd::{network, pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr};

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

#[tokio::test(flavor = "multi_thread")]
async fn new_requests_on_the_wire() {
    let book = MemoryLookup::new();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::at(dir.path().into());
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&endpoint));
    network::ensure(&paths, endpoint.id(), "trigkey").unwrap();
    let env = [("HOME".to_string(), dir.path().display().to_string())].into_iter().collect();
    let _router = server::serve(endpoint.clone(), server::State::new(paths.clone(), env));

    let other_dir = tempfile::tempdir().unwrap();
    let other_paths = Paths::at(other_dir.path().into());
    let other = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    let url = pair::invite_url(&paths, &local_addr(&endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&other, &other_paths, &url, "gmktec").await.unwrap();
    let conn = other.connect(local_addr(&endpoint), ALPN).await.unwrap();

    let requests = [(Request::Meta { refresh: false }, "A4"), (Request::MetaDecision { json: "{}".into() }, "A4")];
    for (request, package) in requests {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_frame(&mut send, &request).await.unwrap();
        send.finish().unwrap();
        let answer: Option<Response> = read_frame(&mut recv).await.unwrap();
        let Some(Response::Error(message)) = answer else { panic!("{request:?}: an error, got {answer:?}") };
        assert!(message.contains("not a Logbook archive"), "{request:?} ({package}): {message}");
    }

    // A3: read and write the agent instruction files.
    let ask = |request: Request| {
        let conn = conn.clone();
        async move {
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_frame(&mut send, &request).await.unwrap();
            send.finish().unwrap();
            read_frame::<Response>(&mut recv).await.unwrap().unwrap()
        }
    };
    let files = |r: Response| {
        let Response::AgentConfig { json } = r else { panic!("an AgentConfig answer, got {r:?}") };
        serde_json::from_str::<serde_json::Value>(&json).unwrap()["files"].as_array().unwrap().clone()
    };
    assert!(files(ask(Request::AgentConfig).await).is_empty());
    let write = |base: String, content: &str| Request::ConfigWrite { path: "~/.claude/CLAUDE.md".into(), base, content: content.into() };
    assert_eq!(ask(write(String::new(), "Be brief.\n")).await, Response::ConfigWritten { backup: String::new() });
    let listed = files(ask(Request::AgentConfig).await);
    assert_eq!(
        (listed.len(), listed[0]["path"].as_str(), listed[0]["content"].as_str()),
        (1, Some("~/.claude/CLAUDE.md"), Some("Be brief.\n"))
    );
    let sha = listed[0]["sha256"].as_str().unwrap().to_string();
    let Response::ConfigWritten { backup } = ask(write(sha.clone(), "Be very brief.\n")).await else { panic!("written") };
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), "Be brief.\n");
    assert!(backup.starts_with(&dir.path().display().to_string()), "backups go to etd's data folder");
    let Response::Error(e) = ask(write(sha, "again")).await else { panic!("the old base is refused") };
    assert!(e.contains("changed since"), "{e}");
    let settings = Request::ConfigWrite { path: "~/.claude/settings.json".into(), base: String::new(), content: "{}".into() };
    let Response::Error(e) = ask(settings).await else { panic!("settings are refused") };
    assert!(e.contains("not an agent instruction file"), "{e}");
}

/// The three lists in pages (`LogPage`), and what is cleaned up is gone from
/// them.
#[tokio::test(flavor = "multi_thread")]
async fn the_lists_come_in_pages() {
    use et_proto::logbook::{LogListKind, LogMeta, LogPage};

    let book = MemoryLookup::new();
    let (dir, other_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (paths, other_paths) = (Paths::at(dir.path().into()), Paths::at(other_dir.path().into()));
    let bind = || Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind();
    let (endpoint, other) = (bind().await.unwrap(), bind().await.unwrap());
    book.add_endpoint_info(local_addr(&endpoint));
    network::ensure(&paths, endpoint.id(), "trigkey").unwrap();
    let settings = etd::logbook::Settings { archive: true, ..Default::default() };
    etd::logbook::save_settings(&paths, &settings).unwrap();
    let _router = server::serve(endpoint.clone(), server::State::new(paths.clone(), Default::default()));
    let url = pair::invite_url(&paths, &local_addr(&endpoint), "trigkey", Kind::Machine).unwrap();
    network::join(&other, &other_paths, &url, "gmktec").await.unwrap();
    let conn = other.connect(local_addr(&endpoint), ALPN).await.unwrap();
    let ask = |request: Request| {
        let conn = conn.clone();
        async move {
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            write_frame(&mut send, &request).await.unwrap();
            send.finish().unwrap();
            read_frame::<Response>(&mut recv).await.unwrap().unwrap()
        }
    };

    // Three transcripts, two interrupts in each.
    let line = |uuid: &str, text: &str| {
        let line = serde_json::json!({"type": "user", "uuid": uuid, "timestamp": "2026-10-28T18:35:26.783Z", "message": {"content": text}});
        format!("{line}\n")
    };
    for id in ["s1", "s2", "s3"] {
        let bytes = [line("p", "go"), line("a", "[Request interrupted by user]"), line("b", "[Request interrupted by user]")].concat();
        let meta = LogMeta { agent: "claude".into(), mm_session: "work".into(), status: "gone".into(), ..Default::default() };
        let append = Request::LogAppend { session_id: id.into(), meta, offset: 0, bytes: bytes.into_bytes() };
        assert!(matches!(ask(append).await, Response::LogAck { .. }));
    }
    // All pages of a list, `limit` at a time: what each has.
    let pages = |list: LogListKind, limit: u32| {
        let ask = &ask;
        async move {
            let (mut all, mut after) = (Vec::new(), None);
            loop {
                let Response::LogPage { page, next } = ask(Request::LogPage { list, since: 0, after, limit }).await else {
                    panic!("a page")
                };
                let of = |json: String, field: &str, what: fn(&serde_json::Value) -> String| -> Vec<String> {
                    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
                    json[field].as_array().unwrap().iter().map(what).collect()
                };
                all.push(match page {
                    LogPage::Sessions(list) => list.iter().map(|e| format!("{}/{}", e.machine, e.session_id)).collect(),
                    LogPage::Overview { json } => of(json, "sessions", |s| s["key"].as_str().unwrap().into()),
                    LogPage::Signals { json } => {
                        of(json, "signals", |s| format!("{} {}", s["key"].as_str().unwrap(), s["uuid"].as_str().unwrap()))
                    }
                });
                match next {
                    Some(next) => after = Some(next),
                    None => return all,
                }
            }
        }
    };
    for list in [LogListKind::Sessions, LogListKind::Overview] {
        assert_eq!(pages(list, 2).await, [vec!["gmktec/s1", "gmktec/s2"], vec!["gmktec/s3"]], "{list:?}");
        assert_eq!(pages(list, 0).await.len(), 1, "{list:?}");
    }
    let signals = [vec!["gmktec/s1 a", "gmktec/s1 b", "gmktec/s2 a"], vec!["gmktec/s2 b", "gmktec/s3 a", "gmktec/s3 b"]];
    assert_eq!(pages(LogListKind::Signals, 3).await, signals);
    let bad = ask(Request::LogPage { list: LogListKind::Signals, since: 0, after: Some("x".into()), limit: 0 }).await;
    assert!(matches!(&bad, Response::Error(e) if e.contains("not a page")), "{bad:?}");
    // An app that asks for the whole list gets it.
    let Response::Signals { json } = ask(Request::LogSignals { since: 0 }).await else { panic!("signals") };
    assert_eq!(json.matches("\"interrupt\"").count(), 6);
}
