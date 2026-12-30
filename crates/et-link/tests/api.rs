//! What each call of the app asks a machine, and what the app gets of the
//! answer: every field, against a machine that this test plays.
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use et_link::{
    ControlEvent, ControlTarget, LanBookmark, LinkError, LogKey, LogSelection, MmEventKind, MmOutput, MmSize, NetworkInfo, NetworkMember,
    PathKind, ReportProgress, SendProgress,
};
use et_proto::logbook::{LogListKind, LogPage};
use et_proto::network::{Kind, Network};
use et_proto::{logbook, write_frame, ControlFrame, Request, Response, Target};
use iroh::SecretKey;
use manymux::proto::{self as mp, tag};
use serde_json::{json, Value};

#[path = "support/played.rs"]
mod played;
use played::{soon, Pair};

#[derive(Default)]
struct Seen(Mutex<Vec<(String, u64, u64)>>);

impl SendProgress for Seen {
    fn on_progress(&self, done: u64, total: u64) {
        self.0.lock().unwrap().push((String::new(), done, total));
    }
}

impl ReportProgress for Seen {
    fn on_progress(&self, stage: String, done: u32, total: u32) {
        self.0.lock().unwrap().push((stage, done.into(), total.into()));
    }
}

impl Seen {
    fn all(&self) -> Vec<(String, u64, u64)> {
        self.0.lock().unwrap().clone()
    }
}

fn json() -> String {
    r#"{"a":1}"#.into()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_and_its_sessions() {
    let pair = Pair::new().await;
    let host = &pair.host;
    let info =
        |tmux| Response::HostInfo(et_proto::HostInfo { host_name: "hub".into(), os: "linux".into(), etd_version: "1.2".into(), tmux });

    let found = et_proto::TmuxInstall { path: "/bin/tmux".into(), version: "3.5a".into(), tmpdir: Some("/run".into()) };
    let (asked, got) = pair.asked(host.hello("E.T.".into()), &[info(et_proto::TmuxStatus::Found(found))]).await;
    assert_eq!(asked, Request::Hello { app: "E.T.".into() });
    let got = got.unwrap();
    assert_eq!((got.host_name.as_str(), got.os.as_str(), got.etd_version.as_str()), ("hub", "linux", "1.2"));
    let tmux = got.tmux.unwrap();
    assert_eq!((tmux.path.as_str(), tmux.version.as_str(), tmux.tmpdir.as_deref()), ("/bin/tmux", "3.5a", Some("/run")));
    assert_eq!(got.tmux_error, None);
    let (_, got) = pair.asked(host.hello("E.T.".into()), &[info(et_proto::TmuxStatus::NotFound("not in PATH".into()))]).await;
    let got = got.unwrap();
    assert_eq!((got.tmux, got.tmux_error.as_deref()), (None, Some("not in PATH")));

    let list = vec![et_proto::SessionInfo { id: "$1".into(), name: "work".into(), windows: 2, attached: 1 }];
    let (asked, got) = pair.asked(host.list_sessions(), &[Response::Sessions(list)]).await;
    assert_eq!(asked, Request::ListSessions);
    let got = got.unwrap();
    assert_eq!((got[0].id.as_str(), got[0].name.as_str(), got[0].windows, got[0].attached), ("$1", "work", 2, 1));

    for (target, wanted) in [
        (ControlTarget::Attach { name: "a".into() }, Target::Attach("a".into())),
        (ControlTarget::AttachOrCreate { name: "b".into() }, Target::AttachOrCreate("b".into())),
    ] {
        let (asked, _) = pair.asked(host.open_control(target), &[Response::ControlStarted]).await;
        assert_eq!(asked, Request::Control { target: wanted });
    }
    let (control, mut down, mut up) = pair.control().await;
    for frame in [ControlFrame::Stdout(b"%begin".to_vec()), ControlFrame::Stderr("lost".into()), ControlFrame::Exit(None)] {
        write_frame(&mut down, &frame).await.unwrap();
    }
    assert_eq!(control.next().await.unwrap(), ControlEvent::Stdout { bytes: b"%begin".to_vec() });
    assert_eq!(control.next().await.unwrap(), ControlEvent::Stderr { line: "lost".into() });
    assert_eq!(control.next().await.unwrap(), ControlEvent::Exit { code: None });
    control.write(b"detach\n".to_vec()).await.unwrap();
    control.finish().await;
    assert_eq!(soon("what was typed", up.read_to_end(100)).await.unwrap(), b"detach\n");
    assert!(matches!(control.write(b"x".to_vec()).await, Err(LinkError::Closed { .. })));

    assert_eq!(host.path().kind, PathKind::Direct);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lan_page_a_question_and_the_board() {
    let pair = Pair::new().await;
    let host = &pair.host;

    let marks = vec![et_proto::LanBookmark { name: "NAS".into(), url: "http://nas.local".into() }];
    let (asked, got) = pair.asked(host.lan_bookmarks(), &[Response::LanBookmarks(marks)]).await;
    assert_eq!(asked, Request::LanBookmarks);
    assert_eq!(got.unwrap(), [LanBookmark { name: "NAS".into(), url: "http://nas.local".into() }]);

    let machine = async {
        let (asked, mut send, mut recv) = pair.stream().await;
        write_frame(&mut send, &Response::Connected).await.unwrap();
        send.write_all(b"200 OK").await.unwrap();
        send.finish().unwrap();
        (asked, recv.read_to_end(100).await.unwrap())
    };
    let app = async {
        let lan = host.connect_lan("nas.local".into(), 80).await.unwrap();
        lan.write(b"GET /".to_vec()).await.unwrap();
        lan.finish().await;
        assert!(matches!(lan.write(b"x".to_vec()).await, Err(LinkError::Closed { .. })));
        let mut page = Vec::new();
        loop {
            match lan.read().await.unwrap() {
                part if part.is_empty() => return page,
                part => page.extend(part),
            }
        }
    };
    let ((asked, sent), page) = soon("the page", async { tokio::join!(machine, app) }).await;
    assert_eq!(asked, Request::Connect { host: "nas.local".into(), port: 80 });
    assert_eq!((sent.as_slice(), page.as_slice()), (&b"GET /"[..], &b"200 OK"[..]));

    for typed in [true, false] {
        let answer = host.answer("work".into(), "id-1".into(), "Yes".into());
        let (asked, got) = pair.asked(answer, &[Response::Answered { typed }]).await;
        assert_eq!(asked, Request::Answer { session: "work".into(), ask_id: "id-1".into(), text: "Yes".into() });
        assert_eq!(got.unwrap(), typed);
    }

    // The Board's request is signed by this device, for this machine.
    let ask = r#"{"by":{"kind":"you"},"op":{"op":"overview"}}"#;
    let (asked, got) = pair.asked(host.board(ask.into()), &[Response::Board { json: json() }]).await;
    assert_eq!(got.unwrap(), json());
    let Request::Board { json } = asked else { panic!("{asked:?}") };
    let routed: et_proto::confirm::Routed = serde_json::from_str(&json).unwrap();
    let signed = serde_json::to_value(routed.signed.expect("signed")).unwrap();
    assert_eq!((signed["ask"].as_str(), signed["device"].as_str()), (Some(ask), Some(pair.link.endpoint_id().as_str())));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_and_their_files() {
    let profiles = et_link::agent_profiles();
    let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["claude", "codex", "gemini", "grok", "antigravity", "pi"]);
    assert!(profiles.iter().all(|p| !p.launch.is_empty() && !p.keys.is_empty() && p.mark.chars().count() == 1), "{profiles:?}");

    let pair = Pair::new().await;
    let host = &pair.host;
    let agents = r#"{"agents":[{"id":"claude","version":"2.1","path":"/bin/claude","transcript":true,"state":"own","alerts":true},
        {"id":"grok","transcript":false,"state":"none","alerts":false,"setup_hint":"install it"}]}"#;
    let (asked, got) = pair.asked(host.agents(), &[Response::Agents { json: agents.into() }]).await;
    assert_eq!(asked, Request::Agents);
    let got = got.unwrap();
    assert_eq!((got[0].version.as_deref(), got[0].path.as_deref()), (Some("2.1"), Some("/bin/claude")));
    assert!(got[0].transcript && got[0].alerts && got[0].state == "own" && got[0].setup_hint.is_none());
    assert_eq!((got[1].version.as_deref(), got[1].setup_hint.as_deref()), (None, Some("install it")));
    let (_, got) = pair.asked(host.agents(), &[Response::Agents { json: "[".into() }]).await;
    assert!(matches!(got, Err(LinkError::Protocol { .. })), "{got:?}");

    let status = r#"{"logins":[{"agent":"codex","email":"o@x","plan":"Plus","usage":"transcript","as_of":5,
        "limits":[{"name":"codex-5h","percent":7.5,"resets":9}]},{"agent":"gemini","usage":"none","error":"No usage report"}],
        "processes":[{"agent":"claude","pid":7,"ppid":1,"session_id":"s","mm_session":"m","state":"waiting","context":1000}]}"#;
    let skip = vec!["grok".to_string()];
    let (asked, got) = pair.asked(host.agent_status(skip.clone()), &[Response::AgentStatus { json: status.into() }]).await;
    assert_eq!(asked, Request::AgentStatus { skip_usage: skip });
    let got = got.unwrap();
    let codex = &got.logins[0];
    assert_eq!((codex.plan.as_deref(), codex.usage.as_str(), codex.as_of), (Some("Plus"), "transcript", Some(5)));
    assert_eq!((codex.limits[0].name.as_str(), codex.limits[0].percent, codex.limits[0].resets), ("codex-5h", 7.5, Some(9)));
    assert_eq!((got.logins[1].error.as_deref(), got.logins[1].limits.len()), (Some("No usage report"), 0));
    let claude = &got.processes[0];
    assert_eq!((claude.pid, claude.mm_session.as_str(), claude.state.as_str(), claude.context), (7, "m", "waiting", 1000));
    assert_eq!((claude.model.as_deref(), claude.cwd.as_str()), (None, ""));

    let (asked, got) = pair.asked(host.agent_config(), &[Response::AgentConfig { json: json() }]).await;
    assert_eq!((asked, got.unwrap()), (Request::AgentConfig, json()));
    let write = host.config_write("~/.claude/CLAUDE.md".into(), "sha".into(), "Be brief.".into());
    let (asked, got) = pair.asked(write, &[Response::ConfigWritten { backup: "/b/1".into() }]).await;
    let wanted = Request::ConfigWrite { path: "~/.claude/CLAUDE.md".into(), base: "sha".into(), content: "Be brief.".into() };
    assert_eq!((asked, got.unwrap().as_str()), (wanted, "/b/1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_logbook() {
    let pair = Pair::new().await;
    let host = &pair.host;
    let meta = logbook::LogMeta {
        agent: "claude".into(),
        mm_session: "work".into(),
        cwd: "/home/u/etd".into(),
        repo: Some("github.com/x/etd".into()),
        branch: Some("main".into()),
        status: "idle".into(),
        previous: Some("s0".into()),
    };
    let title = Some("Fix it".to_string());
    let entry =
        logbook::LogEntry { machine: "hub".into(), session_id: "s1".into(), meta, bytes: 30, first: 10, last: 20, paused: true, title };
    let page = Response::LogPage { page: LogPage::Sessions(vec![entry]), next: None };
    let (asked, got) = pair.asked(host.logbook_sessions(7), &[page]).await;
    assert_eq!(asked, Request::LogPage { list: LogListKind::Sessions, since: 7, after: None, limit: 0 });
    let key = LogKey { machine: "hub".into(), session_id: "s1".into() };
    let wanted = et_link::LogEntry {
        key: key.clone(),
        mm_session: "work".into(),
        cwd: "/home/u/etd".into(),
        repo: Some("github.com/x/etd".into()),
        branch: Some("main".into()),
        status: "idle".into(),
        first: 10,
        last: 20,
        bytes: 30,
        previous: Some("s0".into()),
        paused: true,
        title: Some("Fix it".into()),
    };
    assert_eq!(got.unwrap(), [wanted]);

    let (stream, request) = tokio::join!(host.logbook_follow(key.clone(), 12), pair.stream());
    let (stream, (asked, mut send, _recv)) = (stream.unwrap(), request);
    assert_eq!(asked, Request::LogRead { machine: "hub".into(), session_id: "s1".into(), from: 12 });
    for chunk in [
        Response::LogChunk { offset: 20, bytes: b"{\"a\":1}\n".to_vec(), live: false },
        Response::LogChunk { offset: 20, bytes: Vec::new(), live: true },
        Response::Error("no such transcript".into()),
    ] {
        write_frame(&mut send, &chunk).await.unwrap();
    }
    let chunk = soon("a chunk", stream.next()).await.unwrap();
    assert_eq!((chunk.offset, chunk.lines, chunk.live), (20, vec![r#"{"a":1}"#.to_string()], false));
    let chunk = soon("the live chunk", stream.next()).await.unwrap();
    assert!(chunk.lines.is_empty() && chunk.live);
    assert!(matches!(soon("the error", stream.next()).await, Err(LinkError::Remote { .. })));

    let (asked, got) = pair.asked(host.logbook_pause("hub".into(), "work".into(), true), &[Response::Pong]).await;
    assert_eq!(asked, Request::LogPause { machine: "hub".into(), mm_session: "work".into(), paused: true });
    got.unwrap();
    let (asked, got) = pair.asked(host.grouping(json()), &[Response::Pong]).await;
    assert_eq!(asked, Request::Grouping { change_json: json() });
    got.unwrap();
    let (asked, got) = pair.asked(host.meta_decision(json()), &[Response::Pong]).await;
    assert_eq!(asked, Request::MetaDecision { json: json() });
    got.unwrap();

    // The two that take minutes tell how far they are.
    let step = |stage: &str| Response::ReportProgress { stage: stage.into(), done: 1, total: 4 };
    let seen = Arc::new(Seen::default());
    let (asked, got) =
        pair.asked(host.report(true, seen.clone()), &[step("Digests"), step("Report"), Response::Report { json: json() }]).await;
    assert_eq!((asked, got.unwrap()), (Request::Report { refresh: true }, json()));
    let (asked, got) = pair.asked(host.meta(true, seen.clone()), &[step("Findings"), Response::Meta { json: json() }]).await;
    assert_eq!((asked, got.unwrap()), (Request::Meta { refresh: true }, json()));
    assert_eq!(seen.all(), ["Digests", "Report", "Findings"].map(|stage| (stage.to_string(), 1, 4)));

    let turn_ids = vec!["t1".to_string()];
    for (selection, wanted) in [
        (
            LogSelection::Turns { key, turn_ids: turn_ids.clone() },
            logbook::LogSelection::Turns { machine: "hub".into(), session_id: "s1".into(), turn_ids },
        ),
        (
            LogSelection::ReportSection { report_id: "9".into(), project_id: "etd".into() },
            logbook::LogSelection::ReportSection { report_id: "9".into(), project_id: "etd".into() },
        ),
        (
            LogSelection::Finding { run_id: "8".into(), finding_id: "f1".into(), proposal_id: None },
            logbook::LogSelection::Finding { run_id: "8".into(), finding_id: "f1".into() },
        ),
        (
            LogSelection::Finding { run_id: "8".into(), finding_id: "f1".into(), proposal_id: Some("p2".into()) },
            logbook::LogSelection::Proposal { run_id: "8".into(), finding_id: "f1".into(), proposal_id: "p2".into() },
        ),
    ] {
        let seen = Arc::new(Seen::default());
        let answers = [Response::Progress { done: 3, total: 9 }, Response::Delivered { paths: vec!["/d/a.md".into()], typed: true }];
        let (asked, got) = pair.asked(host.logbook_send(selection, "gmktec".into(), "work".into(), seen.clone()), &answers).await;
        assert_eq!(asked, Request::LogSend { selection: wanted, to: "gmktec".into(), session: "work".into() });
        let got = got.unwrap();
        assert_eq!((got.paths, got.typed), (vec!["/d/a.md".to_string()], true));
        assert_eq!(seen.all(), [(String::new(), 3, 9)]);
    }
}

/// `Error` is `Remote` with the machine's words, from every call.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_machine_refuses_is_remote() {
    let pair = Pair::new().await;
    let host = &pair.host;
    macro_rules! refused {
        ($($call:expr),* $(,)?) => {$(
            let (_, got) = pair.asked(async { $call.await.map(|_| ()) }, &[Response::Error("no: because".into())]).await;
            assert!(matches!(&got, Err(LinkError::Remote { message }) if message == "no: because"), "{}: {got:?}", stringify!($call));
        )*};
    }
    let quiet = || Arc::new(Seen::default());
    let key = || LogKey { machine: "hub".into(), session_id: "s".into() };
    refused!(
        host.hello(String::new()),
        host.list_sessions(),
        host.exec("true".into()),
        host.exec_on("hub".into(), "true".into()),
        host.machines(),
        host.open_control(ControlTarget::Attach { name: "a".into() }),
        host.connect_lan("nas".into(), 80),
        host.lan_bookmarks(),
        host.board(r#"{"by":{"kind":"you"},"op":{"op":"overview"}}"#.into()),
        host.answer("a".into(), "b".into(), "c".into()),
        host.folder_changes("a".into(), "/x".into(), true),
        host.local_port("task-7".into(), 5173, true),
        host.agents(),
        host.agent_config(),
        host.config_write("~/x".into(), String::new(), String::new()),
        host.network(),
        host.invite(false),
        host.foreground(20),
        host.shared_files(),
        host.unshare_file("x".into()),
        host.inbox(),
        host.done("00".repeat(32)),
        host.logbook_sessions(0),
        host.logbook_pause("hub".into(), "s".into(), true),
        host.logbook_overview(0),
        host.logbook_signals(0),
        host.logbook_search("a".into(), 0, None),
        host.logbook_usage(0, Some(7)),
        host.report(false, quiet()),
        host.meta(false, quiet()),
        host.meta_decision(json()),
        host.grouping(json()),
        host.logbook_send(LogSelection::Turns { key: key(), turn_ids: vec![] }, "hub".into(), String::new(), quiet()),
    );
}

/// The archive's lists come in pages, in the order of their keys; the app
/// gets one list, in the order it had before there were pages.
#[tokio::test(flavor = "multi_thread")]
async fn the_logbooks_lists_come_in_pages() {
    let pair = Pair::new().await;
    let host = &pair.host;
    // Answers each `LogPage` with the next of `pages`: the cursors asked for.
    let play = |pages: Vec<LogPage>| {
        let (pair, last) = (&pair, pages.len());
        async move {
            let mut asked = Vec::new();
            for (n, page) in pages.into_iter().enumerate() {
                let (request, mut send, _recv) = pair.stream().await;
                let Request::LogPage { after, .. } = request else { panic!("{request:?}") };
                asked.push(after);
                let next = (n + 1 < last).then(|| format!("c{}", n + 1));
                write_frame(&mut send, &Response::LogPage { page, next }).await.unwrap();
                send.finish().unwrap();
            }
            asked
        }
    };
    let cursors = [None, Some("c1".to_string())];
    let overview = |json: &str| LogPage::Overview { json: json.into() };
    let pages = vec![
        overview(r#"{"sessions":[{"key":"a/1","last":5},{"key":"a/2","last":9}]}"#),
        overview(r#"{"sessions":[{"key":"b/1","last":7},{"key":"b/2","last":9}]}"#),
    ];
    let (got, asked) = tokio::join!(host.logbook_overview(0), play(pages));
    let newest_first = r#"{"sessions":[{"key":"a/2","last":9},{"key":"b/2","last":9},{"key":"b/1","last":7},{"key":"a/1","last":5}]}"#;
    assert_eq!((got.unwrap().as_str(), asked), (newest_first, cursors.to_vec()));

    let signals = |json: &str| LogPage::Signals { json: json.into() };
    let pages = vec![
        signals(r#"{"signals":[{"key":"a/1","time":3,"uuid":"x"},{"key":"a/1","time":3,"uuid":"b"}]}"#),
        signals(r#"{"signals":[{"key":"a/1","time":8,"uuid":"c"},{"key":"b/1","time":1,"uuid":"d"}]}"#),
    ];
    let (got, asked) = tokio::join!(host.logbook_signals(0), play(pages));
    let got: serde_json::Value = serde_json::from_str(&got.unwrap()).unwrap();
    let order: Vec<&str> = got["signals"].as_array().unwrap().iter().map(|s| s["uuid"].as_str().unwrap()).collect();
    assert_eq!((order, asked), (vec!["d", "x", "b", "c"], cursors.to_vec()), "the oldest first");

    let (got, _) = tokio::join!(host.logbook_overview(0), play(vec![signals(r#"{"signals":[]}"#)]));
    assert!(matches!(got, Err(LinkError::Protocol { .. })), "{got:?}");
}

/// An etd before 0.0.46 does not know `LogPage`: the whole lists, and it is
/// asked for a page only once.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_archive_answers_whole_lists() {
    let pair = Pair::new().await;
    let host = &pair.host;
    let machine = async {
        let (request, mut send, _recv) = pair.stream().await;
        assert!(matches!(request, Request::LogPage { .. }), "{request:?}");
        let why = "etd 0.0.45 here does not know this request (postcard); update etd on this machine";
        write_frame(&mut send, &Response::Error(why.into())).await.unwrap();
        send.finish().unwrap();
        let (request, mut send, _recv) = pair.stream().await;
        write_frame(&mut send, &Response::LogList(vec![])).await.unwrap();
        send.finish().unwrap();
        request
    };
    let (got, asked) = tokio::join!(host.logbook_sessions(7), machine);
    assert_eq!((got.unwrap(), asked), (vec![], Request::LogSessions { since: 7 }));
    let (asked, got) = pair.asked(host.logbook_overview(5), &[Response::Overview { json: json() }]).await;
    assert_eq!((asked, got.unwrap()), (Request::LogOverview { since: 5 }, json()));
    let (asked, got) = pair.asked(host.logbook_signals(6), &[Response::Signals { json: json() }]).await;
    assert_eq!((asked, got.unwrap()), (Request::LogSignals { since: 6 }, json()));
}

/// Every field: a new one does not compile here until it is in the fixture too.
fn as_json(network: NetworkInfo) -> Value {
    let NetworkInfo { name, key, members, archive } = network;
    let members: Vec<Value> = members
        .into_iter()
        .map(|NetworkMember { endpoint_id, name, is_machine, managed, relay_urls }| {
            json!({ "endpoint_id": endpoint_id, "name": name, "is_machine": is_machine, "managed": managed, "relay_urls": relay_urls })
        })
        .collect();
    json!({ "name": name, "key": key, "members": members, "archive": archive })
}

/// The network document: the archives come with it, and a managed device
/// sees only the managed members (docs/SECURITY.md). What the app gets is
/// `fixtures/network-info.json`, which the apps' tests read too.
#[tokio::test(flavor = "multi_thread")]
async fn a_managed_device_sees_only_managed_members() {
    let [key, machine, app, dads_mac, gmktec] = [1, 2, 3, 4, 5].map(|n| SecretKey::from_bytes(&[n; 32]));
    let pair = Pair::with_keys(machine, app).await;
    let hub = pair.machine.id();
    let app = pair.link.endpoint_id().parse().unwrap();
    let mut network = Network::new(&key, "home", hub, "hub");
    network.set(app, et_proto::network::State::member("iPhone".into(), Kind::Device, vec![]), hub);
    for (id, name) in [(dads_mac.public(), "dads-mac"), (gmktec.public(), "gmktec")] {
        let relay = "https://relay.example/".parse().unwrap();
        network.set(id, et_proto::network::State::member(name.into(), Kind::Machine, vec![relay]), hub);
    }
    network.manage(dads_mac.public(), hub).unwrap();

    // `network()` asks for the document, then for the archives; a managed
    // device does not ask for those (no machine has any for it).
    let read = |network: Network, archives: bool| {
        let doc = network.sign(&key).unwrap();
        let pair = &pair;
        async move {
            let machine = async {
                let mut asked = Vec::new();
                for answer in [Response::NetworkDoc(doc), Response::Machines(vec!["hub".into()])].into_iter().take(1 + archives as usize) {
                    let (request, mut send, _recv) = pair.stream().await;
                    asked.push(request);
                    write_frame(&mut send, &answer).await.unwrap();
                    send.finish().unwrap();
                }
                asked
            };
            let (got, asked) = tokio::join!(soon("the network", pair.host.network()), machine);
            assert_eq!(asked[0], Request::Network);
            assert_eq!(asked.get(1), archives.then_some(&Request::LogArchives));
            // Nothing else was asked: the next stream is the next call's.
            let (next, _) = pair.asked(pair.host.ping(), &[Response::Pong]).await;
            assert_eq!(next, Request::Ping);
            got.unwrap()
        }
    };
    let all = as_json(read(network.clone(), true).await);
    let fixture: Value = serde_json::from_str(include_str!("fixtures/network-info.json")).unwrap();
    assert_eq!(all, fixture, "now: {all:#}");

    network.manage(app, hub).unwrap();
    let seen = read(network.clone(), false).await;
    let names: BTreeSet<_> = seen.members.iter().map(|m| (m.name.as_str(), m.is_machine, m.managed)).collect();
    assert_eq!(names, [("iPhone", false, true), ("dads-mac", true, true)].into());
    assert!(seen.archive.is_empty());

    // A document that the network key did not sign is not shown.
    let mut forged = network.sign(&key).unwrap();
    forged.network.name = "other".into();
    let (_, got) = pair.asked(pair.host.network(), &[Response::NetworkDoc(forged)]).await;
    assert!(matches!(got, Err(LinkError::Protocol { .. })), "{got:?}");
}

/// What the app asks of an attached session, and each thing that can come.
#[tokio::test(flavor = "multi_thread")]
async fn an_attached_session() {
    let pair = Pair::new().await;
    let (session, mut node) = pair.attach().await;
    assert_eq!((session.cols(), session.rows(), session.read_only()), (80, 24, false));
    assert_eq!(session.current_size(), MmSize { cols: 80, rows: 24 });

    session.resize(120, 40).await.unwrap();
    session.rename("new name".into()).await.unwrap();
    session.resync().await.unwrap();
    let frame = node.next().await;
    assert_eq!(frame.tag, tag::RESIZE);
    let size: mp::Size = mp::decode(&frame.body).unwrap();
    assert_eq!((size.cols, size.rows), (120, 40));
    let frame = node.next().await;
    assert_eq!((frame.tag, mp::decode::<String>(&frame.body).unwrap().as_str()), (tag::RENAME, "new name"));
    assert_eq!(node.next().await.tag, tag::RESYNC);

    let event = |kind| mp::HostedEvent {
        host: "hub".into(),
        event: mp::SessionEvent { session: "other".into(), title: "T".into(), kind, attached: 2, host_attached: 2 },
    };
    node.down(tag::HISTORY, b"old").await;
    node.down(tag::RESYNC, b"screen").await;
    node.down(tag::SIZE, &mp::encode(&mp::Size::new(100, 30)).unwrap()).await;
    node.down(tag::RENAME, &mp::encode(&mp::Renamed::Name("new-name".into())).unwrap()).await;
    node.down(tag::RENAME, &mp::encode(&mp::Renamed::Refused("taken".into())).unwrap()).await;
    // A tag from a newer node is skipped.
    node.down(0x7f, b"?").await;
    let kinds = [
        (mp::EventKind::Bell, MmEventKind::Bell),
        (mp::EventKind::Notify { title: "t".into(), body: "b".into() }, MmEventKind::Notify { title: "t".into(), body: "b".into() }),
        (mp::EventKind::TitleChanged("vim".into()), MmEventKind::TitleChanged { title: "vim".into() }),
        (mp::EventKind::Exited(3), MmEventKind::Exited { code: 3 }),
        (mp::EventKind::Started, MmEventKind::Started),
    ];
    for (kind, _) in &kinds {
        node.down(tag::EVENT, &mp::encode(&event(kind.clone())).unwrap()).await;
    }
    node.down(tag::EXIT, &mp::encode(&7i32).unwrap()).await;

    let mut got = Vec::new();
    while !matches!(got.last(), Some(MmOutput::Exit { .. })) {
        got.push(soon("the next output", session.next()).await.unwrap());
    }
    assert_eq!(
        got[..5],
        [
            MmOutput::History { bytes: b"old".to_vec() },
            MmOutput::Resync { bytes: b"screen".to_vec() },
            MmOutput::Size { cols: 100, rows: 30 },
            MmOutput::Renamed { name: Some("new-name".into()), refused: None },
            MmOutput::Renamed { name: None, refused: Some("taken".into()) },
        ]
    );
    let events: Vec<_> = got[5..10]
        .iter()
        .map(|o| match o {
            MmOutput::Event { event } => {
                assert_eq!(
                    (event.machine.as_str(), event.session.as_str(), event.title.as_str(), event.attached),
                    ("hub", "other", "T", 2)
                );
                event.kind.clone()
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(events, kinds.map(|(_, kind)| kind));
    assert_eq!(got[10..], [MmOutput::Exit { code: 7 }]);
    // The size the session took, not the one asked for.
    assert_eq!((session.current_size(), session.cols(), session.rows()), (MmSize { cols: 100, rows: 30 }, 100, 30));
}
