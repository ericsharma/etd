//! Managed sessions end to end (etd 007): etd starts a `pi --mode rpc` of
//! this test (`support/rpc_pi.js`), and the owner's devices drive it through
//! et-link. No Pi, no model, no login; `the_real_managed_pi` is by hand.
use et_link::{LiveManaged, LiveManagedSession, LiveStart};

use super::*;

impl Host {
    /// A machine where managed sessions are turned on, with the fake Pi.
    async fn managed() -> Self {
        Self::managed_as(false).await
    }

    async fn managed_as(archive: bool) -> Self {
        let host = Self::start_as(archive).await;
        host.install(include_str!("../support/rpc_pi.js"));
        host.turn("on").await;
        host
    }

    /// `pi`, first on this machine's PATH.
    fn install(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let pi = self.dir.path().join("bin/pi");
        std::fs::create_dir_all(pi.parent().unwrap()).unwrap();
        std::fs::write(&pi, script).unwrap();
        std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn turn(&self, on: &str) {
        etd::live::managed_cli(&self.paths, &self.env, Some(on)).await.unwrap();
    }

    fn work(&self) -> PathBuf {
        let work = self.dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        work.canonicalize().unwrap()
    }

    fn lines(&self, file: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.dir.path().join(file)).unwrap_or_default();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    /// The prompts, steers and follow-ups that reached Pi.
    fn prompts(&self) -> Vec<String> {
        let lines = self.lines("pi-stdin.jsonl").into_iter();
        let lines = lines.filter(|l| ["prompt", "steer", "follow_up"].contains(&l["type"].as_str().unwrap()));
        lines.map(|l| l["message"].as_str().unwrap().to_string()).collect()
    }
}

/// The fake Pi is a script for node (`Array.at`: 16.6). Without node, etd
/// says that Pi is not installed.
fn fake_pi_runs() -> bool {
    tools::node(16, 6)
}

fn new(id: &str, host: &Host) -> LiveStart {
    let cwd = Some(host.work().display().to_string());
    LiveStart { id: id.into(), agent: "pi".into(), cwd, model: None, trust_project: false, resume: None }
}

fn resume(id: &str, session: &LiveSession) -> LiveStart {
    let resume = Some(session.session_id.clone());
    LiveStart { id: id.into(), agent: "pi".into(), cwd: None, model: None, trust_project: false, resume }
}

fn code<T: std::fmt::Debug>(refused: Result<T, LiveError>) -> String {
    match refused {
        Err(LiveError::Refused { code, .. }) => code,
        Err(LiveError::Gone { .. }) => "gone".into(),
        other => panic!("{other:?}"),
    }
}

async fn listed(device: &RemoteHost) -> LiveManaged {
    device.live_managed().await.unwrap().expect("this etd has it")
}

async fn listed_as(device: &RemoteHost, session_id: &str) -> LiveManagedSession {
    let all = listed(device).await.sessions;
    all.iter().find(|s| s.session_id == session_id).cloned().unwrap_or_else(|| panic!("no {session_id} in {all:?}"))
}

fn runs(pid: u32) -> bool {
    // SAFETY: only asks. A zombie of this test process counts as gone.
    let there = unsafe { libc::kill(pid as i32, 0) } == 0;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    there && !stat.contains(") Z ")
}

fn command_of(s: &LiveSnapshot, id: &str) -> Option<(String, Option<String>)> {
    s.commands.iter().find(|c| c.id == id).map(|c| (c.state.clone(), c.why.clone()))
}

async fn settled(feed: &LiveFeed, id: &str) -> LiveSnapshot {
    let over = |c: (String, Option<String>)| ["done", "dropped", "refused"].contains(&c.0.as_str());
    when(feed, &format!("{id} is over"), |u| command_of(&u.snapshot, id).is_some_and(over)).await
}

async fn follow(device: &RemoteHost, session: &LiveSession) -> Arc<LiveFeed> {
    device.live_follow(session.instance.clone(), None).await.unwrap()
}

/// The state once it is as wanted: also when the feed had it already.
async fn has(device: &RemoteHost, session: &LiveSession, what: &str, wanted: impl Fn(&LiveSnapshot) -> bool) -> LiveSnapshot {
    let now = async || device.live_snapshot(session.instance.clone()).await.unwrap();
    until(what, async || wanted(&now().await)).await;
    now().await
}

/// The feed's last state.
async fn to_the_end(feed: &LiveFeed) -> LiveSnapshot {
    let states = async {
        let mut last = None;
        while let Some(update) = feed.next().await.unwrap() {
            last = Some(update.snapshot);
        }
        last.expect("a state")
    };
    tokio::time::timeout(LONG, states).await.expect("it ends")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_managed_session_starts_once_and_only_when_asked() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::start().await;
    let (phone, mac) = tokio::join!(host.device("phone"), host.device("mac"));
    host.install(include_str!("../support/rpc_pi.js"));
    // Off until the owner turns it on. Pi in a terminal is as always.
    let mut terminal = host.agent("work").await;
    let off = listed(&phone).await;
    assert_eq!((off.ready, off.why.as_deref(), off.sessions.len()), (false, Some("off"), 0));
    assert_eq!(code(phone.live_start(new("a", &host)).await), "off");
    host.turn("on").await;
    until("it is ready", async || listed(&phone).await.why.as_deref() != Some("off")).await;

    // Two taps, two devices: two ids are two sessions, one id is one.
    let (one, same, other) =
        tokio::join!(phone.live_start(new("b", &host)), phone.live_start(new("b", &host)), mac.live_start(new("b", &host)));
    let (one, same, other) = (one.unwrap(), same.unwrap(), other.unwrap());
    assert_eq!(one.instance, same.instance);
    assert_ne!(one.instance, other.instance);
    let starts = host.lines("pi-starts.jsonl");
    assert_eq!(starts.len(), 2, "{starts:?}");
    let args: Vec<&str> = starts[0]["args"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert_eq!(args[..3], ["--mode", "rpc", "--no-approve"]);
    assert_eq!((starts[0]["cwd"].as_str(), &starts[0]["mm"]), (host.work().to_str(), &Value::Null));
    let changed = LiveStart { trust_project: true, ..new("b", &host) };
    assert_eq!(code(phone.live_start(changed).await), "id_reused");
    let elsewhere = LiveStart { cwd: Some("/".into()), ..new("c", &host) };
    assert_eq!(code(phone.live_start(elsewhere).await), "bad_folder");
    let option = LiveStart { model: Some("--approve/x".into()), ..new("d", &host) };
    assert_eq!(code(phone.live_start(option).await), "bad_model");

    // It says that it has no terminal, and stands beside the one that has.
    let name = one.managed.clone().unwrap();
    assert!(name.starts_with("managed/") && one.mm_session.is_empty());
    assert_eq!((one.state.as_str(), one.can.len()), ("idle", 11));
    let all = sessions(&phone).await;
    assert_eq!(all.len(), 3);
    let in_terminal = all.iter().find(|s| s.managed.is_none()).unwrap();
    assert_eq!((in_terminal.mm_session.as_str(), in_terminal.can.len(), in_terminal.pid), ("work", 5, terminal.pid()));
    let refused = Seen(&phone, in_terminal).send("f", LiveCommand::Fork { entry: None }).await;
    assert_eq!(stands(&refused), ("refused", Some("unsupported")));

    // A machine sees it and starts none.
    let (_endpoint, conn) = host.machine("other").await;
    let ask_start = json!({"v": 1, "id": "m", "agent": "pi", "cwd": host.work()}).to_string();
    let Response::LiveStart { json } = ask(&conn, Request::LiveStart { json: ask_start }).await else { panic!() };
    assert!(json.contains("read_only"), "{json}");
    let close = json!({"v": 1, "instance": one.instance, "generation": 1, "id": "m", "kind": "close"}).to_string();
    let Reply::Command { command, .. } = reply(ask(&conn, Request::LiveCommand { json: close }).await) else { panic!() };
    assert_eq!(command.why.as_deref(), Some("read_only"));

    // Another machine of the owner knows nothing of it.
    let next = Host::managed().await;
    let there = next.device("phone").await;
    assert!(sessions(&there).await.is_empty() && listed(&there).await.sessions.is_empty());
    let command = there.live_command(one.instance.clone(), one.generation, "x".into(), prompt("hi"), false).await.unwrap();
    assert_eq!(stands(&command), ("refused", Some("gone")));
    assert_eq!(code(there.live_start(resume("r", &one)).await), "no_session");

    // Turned off: these end, and the terminal's stays.
    let feed = follow(&phone, &one).await;
    host.turn("off").await;
    assert_eq!(to_the_end(&feed).await.session.state, "ended");
    until("the processes are gone", async || !runs(one.pid) && !runs(other.pid)).await;
    until("only the terminal is left", async || sessions(&phone).await.len() == 1).await;
    assert_eq!(listed_as(&phone, &one.session_id).await.state, "off");
    terminal.says(json!({"t": "leaf", "leaf": "e9"}));
    let leaf = async || phone.live_snapshot(sessions(&phone).await[0].instance.clone()).await.unwrap().leaf;
    until("it still speaks", async || leaf().await.as_deref() == Some("e9")).await;
    assert_eq!(host.lines("pi-starts.jsonl").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_driven_as_any_live_session() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::managed().await;
    let (phone, mac) = tokio::join!(host.device("phone"), host.device("mac"));
    let session = phone.live_start(new("a", &host)).await.unwrap();
    let feed = follow(&phone, &session).await;
    let (on_phone, on_mac) = (Seen(&phone, &session), Seen(&mac, &session));

    on_phone.send("p", prompt("split it")).await;
    let seen = settled(&feed, "p").await;
    assert_eq!(seen.text.as_ref().unwrap().text, "zwölf\u{2028}漢字🎉 fertig");
    let seen = has(&phone, &session, "its place in the transcript", |s| s.text.as_ref().unwrap().entry.is_some()).await;
    assert_eq!(seen.model.as_deref(), Some("fake/one"));
    let shown = format!("{seen:?}");
    assert!(!shown.contains("hunter2") && !shown.contains("secret.example"), "{shown}");

    // A slash is text. The same command again is no second one.
    let (a, b) = tokio::join!(on_phone.send("s", prompt("/new")), on_phone.send("s", prompt("/new")));
    assert_eq!((a.kind.as_str(), b.kind.as_str()), ("prompt", "prompt"));
    assert_eq!(settled(&feed, "s").await.text.unwrap().text, "You said:  /new");
    assert_eq!(host.prompts(), ["split it", " /new"]);

    // Much more than a pipe holds, and a line that is too long.
    on_phone.send("f", prompt("flood")).await;
    let seen = settled(&feed, "f").await;
    assert_eq!(seen.text.unwrap().text, "after the flood ");

    // What waits is dropped by a stop, and is not said later.
    on_phone.send("w", prompt("slow")).await;
    when(&feed, "it writes", |u| text(u).contains("word3 ")).await;
    let (steer, after) = (LiveCommand::Steer { text: "left".into() }, LiveCommand::FollowUp { text: "right".into() });
    let (steer, after) = tokio::join!(on_mac.send("q1", steer), on_phone.send("q2", after));
    assert_eq!((stands(&steer), stands(&after)), (("queued", None), ("queued", None)));
    assert_eq!(stands(&on_mac.send("x", LiveCommand::Stop).await), ("started", None));
    let seen = settled(&feed, "x").await;
    assert!(seen.aborted && command_of(&seen, "w") == Some(("done".into(), None)), "{seen:?}");
    let seen = has(&phone, &session, "the queue is empty", |s| ["q1", "q2"].iter().all(|q| command_of(s, q).unwrap().0 == "dropped")).await;
    assert!(!seen.pending);

    // The provider fails after Pi took the prompt.
    on_phone.send("e", prompt("fail")).await;
    let seen = settled(&feed, "e").await;
    assert_eq!((command_of(&seen, "e"), seen.failed.as_deref()), (Some(("done".into(), Some("failed".into()))), Some("529 overloaded")));
    assert_eq!(host.prompts().iter().filter(|p| *p == "fail").count(), 1);

    // Another model and level, and one that this login does not have.
    let locked = on_phone.send("m1", LiveCommand::SetModel { model: "fake/locked".into() }).await;
    assert_eq!(stands(&locked), ("refused", Some("error")));
    let seen = has(&phone, &session, "why not", |s| s.notice.as_ref().is_some_and(|n| n.text.contains("No API key"))).await;
    assert_eq!(seen.model.as_deref(), Some("fake/one"), "no other model by itself");
    assert_eq!(stands(&on_phone.send("m2", LiveCommand::SetModel { model: "fake/two/b".into() }).await), ("done", None));
    assert_eq!(stands(&on_phone.send("m3", LiveCommand::SetThinking { level: "high".into() }).await), ("done", None));
    let now = phone.live_snapshot(session.instance.clone()).await.unwrap();
    assert_eq!((now.model.as_deref(), now.thinking.as_deref(), now.models.len()), (Some("fake/two/b"), Some("high"), 3));
    assert_eq!((now.context, now.window, now.total.unwrap().output), (Some(10), Some(1000), 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn its_dialogs_come_to_the_owner() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::managed().await;
    let (phone, mac) = tokio::join!(host.device("phone"), host.device("mac"));
    let session = phone.live_start(new("a", &host)).await.unwrap();
    let feed = follow(&phone, &session).await;
    let on_phone = Seen(&phone, &session);
    on_phone.send("p", prompt("ask me")).await;
    let asked = async |title: &str| {
        let seen = when(&feed, title, |u| u.snapshot.questions.iter().any(|q| q.title == title)).await;
        assert_eq!(seen.session.state, "waiting");
        seen.questions[0].clone()
    };
    let which = asked("Which one?").await;
    let answer = |choice| LiveCommand::Answer { question: which.id.clone(), choice };
    let on_mac = Seen(&mac, &session);
    let (a, b) = tokio::join!(on_phone.send("a1", answer(1)), on_mac.send("a1", answer(1)));
    let mut both = [a.state, b.state];
    both.sort();
    assert_eq!(both, ["done", "refused"]);
    let sure = asked("Sure?").await;
    assert_eq!((sure.choices.join(" "), sure.text.as_deref()), ("Yes No".into(), Some("Really")));
    on_phone.send("a2", LiveCommand::Answer { question: sure.id, choice: 0 }).await;
    let name = asked("Name?").await;
    assert_eq!(name.input.unwrap().placeholder.as_deref(), Some("a name"));
    on_phone.send("a3", LiveCommand::AnswerText { question: name.id, text: "ä b".into() }).await;
    // The fourth has a method that nobody knows: it got no answer.
    let seen = settled(&feed, "p").await;
    assert_eq!(seen.text.unwrap().text, "that true ä b true");
    assert!(seen.notice.unwrap().text.contains("hologram"));

    // A stop does not wait for an answer.
    on_phone.send("q", prompt("ask me")).await;
    asked("Which one?").await;
    on_phone.send("x", LiveCommand::Stop).await;
    let seen = settled(&feed, "x").await;
    assert!(seen.aborted && seen.questions.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_leaves_its_source_as_it_was() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::managed().await;
    let phone = host.device("phone").await;
    let source = phone.live_start(new("a", &host)).await.unwrap();
    let feed = follow(&phone, &source).await;
    let on_source = Seen(&phone, &source);
    for (id, text) in [("p1", "one"), ("p2", "two")] {
        on_source.send(id, prompt(text)).await;
        settled(&feed, id).await;
    }
    let seen = has(&phone, &source, "both places", |s| s.forks.len() == 2).await;
    let entry = seen.forks[1].entry.clone();
    assert_eq!(stands(&on_source.send("n", LiveCommand::Fork { entry: Some("nope".into()) }).await), ("refused", Some("no_entry")));
    std::fs::write(host.dir.path().join("no-forks"), "").unwrap();
    assert_eq!(stands(&on_source.send("c", LiveCommand::Fork { entry: Some(entry.clone()) }).await), ("refused", Some("cancelled")));
    assert_eq!(sessions(&phone).await[0].session_id, source.session_id);
    std::fs::remove_file(host.dir.path().join("no-forks")).unwrap();

    let dir = host.dir.path().join(".pi/agent/sessions");
    let file = |id: &str| {
        let folder = std::fs::read_dir(&dir).unwrap().flatten().next().unwrap().path();
        folder.join(format!("2026-12-27T00-00-00-000Z_{id}.jsonl"))
    };
    let before = std::fs::read(file(&source.session_id)).unwrap();
    assert_eq!(stands(&on_source.send("f", LiveCommand::Fork { entry: Some(entry.clone()) }).await), ("done", None));
    let seen = when(&feed, "the fork", |u| u.fresh && u.snapshot.session.session_id != source.session_id).await;
    let fork = seen.session.clone();
    assert_eq!((fork.instance.as_str(), fork.generation, &fork.managed), (source.instance.as_str(), 2, &source.managed));
    let from = seen.source.clone().unwrap();
    assert_eq!((from.session_id.as_str(), from.entry.as_deref()), (source.session_id.as_str(), Some(entry.as_str())));
    // A prompt for the source is none for the fork.
    assert_eq!(stands(&on_source.send("late", prompt("three")).await), ("refused", Some("stale")));
    let on_fork = Seen(&phone, &fork);
    on_fork.send("p", prompt("other")).await;
    settled(&feed, "p").await;
    assert_eq!(std::fs::read(file(&source.session_id)).unwrap(), before);
    assert_eq!(host.prompts(), ["one", "two", "other"], "the fork begins with no prompt");
    let (was, is) = (listed_as(&phone, &source.session_id).await, listed_as(&phone, &fork.session_id).await);
    assert_eq!((was.state.as_str(), was.resumable, was.instance), ("forked", true, None));
    assert_eq!((is.state.as_str(), is.source.unwrap().session_id), ("running", source.session_id.clone()));

    // The source goes on beside it, by itself and under another name.
    let again = phone.live_start(resume("r", &source)).await.unwrap();
    assert_eq!(again.session_id, source.session_id);
    assert_ne!(again.managed, fork.managed);
    assert_eq!(phone.live_snapshot(again.instance.clone()).await.unwrap().forks.len(), 2);
    assert_eq!(code(phone.live_start(resume("r2", &source)).await), "running");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_is_said_and_nothing_is_done_again() {
    if !fake_pi_runs() {
        return;
    }
    let mut host = Host::managed().await;
    let phone = host.device("phone").await;
    let session = phone.live_start(new("a", &host)).await.unwrap();
    let feed = follow(&phone, &session).await;
    let on_phone = Seen(&phone, &session);
    on_phone.send("t", prompt("a tool")).await;
    settled(&feed, "t").await;
    let tool: u32 = std::fs::read_to_string(host.dir.path().join("tool.pid")).unwrap().parse().unwrap();
    assert!(runs(tool));
    // The phone is away for a moment, and goes on where it was.
    feed.close();
    let feed = phone.live_follow(session.instance.clone(), Some(feed)).await.unwrap();
    on_phone.send("c", prompt("crash")).await;
    let last = to_the_end(&feed).await;
    assert_eq!((last.session.state.as_str(), command_of(&last, "c")), ("ended", Some(("unknown".into(), Some("started".into())))));
    assert!(last.notice.unwrap().text.contains("ended unexpectedly"));
    if cfg!(target_os = "linux") {
        until("its tool is gone too", async || !runs(tool)).await;
    }
    until("it is not live", async || sessions(&phone).await.is_empty()).await;
    let record = listed_as(&phone, &session.session_id).await;
    assert_eq!((record.state.as_str(), record.resumable), ("crashed", true));
    // A stale link, a retry of the start and of the prompt: no process.
    let retry = phone.live_command(session.instance.clone(), session.generation, "c".into(), prompt("crash"), true).await.unwrap();
    assert_eq!(stands(&retry), ("unknown", Some("gone")));
    let same = phone.live_start(new("a", &host)).await.unwrap();
    assert_eq!(same.instance, session.instance, "the answer of then");
    assert_eq!(host.lines("pi-starts.jsonl").len(), 1);

    // Only the owner's resume goes on, and it says nothing to Pi.
    let again = phone.live_start(resume("r", &session)).await.unwrap();
    assert_eq!((again.session_id.as_str(), &again.managed), (session.session_id.as_str(), &session.managed));
    assert_ne!(again.instance, session.instance);
    assert_eq!(host.prompts(), ["a tool", "crash"]);

    // etd stops: Pi with it, in order. The next etd starts none.
    host.stop_managed().await;
    assert!(!runs(again.pid));
    host.restart().await;
    let phone = host.device("phone").await;
    // `restart` has a new home for etd's own files.
    assert!(sessions(&phone).await.is_empty());
    assert_eq!(host.lines("pi-starts.jsonl").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_an_etd_left_behind_is_ended_and_not_started_again() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::managed().await;
    let phone = host.device("phone").await;
    let session = phone.live_start(new("a", &host)).await.unwrap();
    let feed = follow(&phone, &session).await;
    Seen(&phone, &session).send("p", prompt("a tool")).await;
    settled(&feed, "p").await;
    // An orphan of an etd that was killed, whose Pi does not end by itself:
    // the test is its parent, and holds its stdin.
    std::fs::write(host.dir.path().join("stubborn"), "").unwrap();
    let mut orphan = tokio::process::Command::new(host.dir.path().join("bin/pi"));
    orphan.args(["--mode", "rpc", "--session-dir", host.dir.path().join(".pi/agent/sessions/x").to_str().unwrap()]);
    orphan.env_clear().envs(&host.env).env("ETD_MANAGED", "m1").stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    let mut orphan = orphan.spawn().unwrap();
    let pid = orphan.id().unwrap();
    let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let next = Paths::at(host.dir.path().join("etd-next"));
    std::fs::create_dir_all(&next.state).unwrap();
    let record = json!([{"name": "managed/1", "session_id": "s", "state": "running", "pid": pid, "pid_started": started, "mark": "m1", "start": "x/1"}]);
    std::fs::write(next.managed_sessions(), record.to_string()).unwrap();
    until("it runs", async || host.lines("pi-starts.jsonl").len() == 2).await;
    let after = Host::etd("etd-next", host.dir.clone(), host.env.clone(), host.sessions.clone(), false).await;
    // Its parent is the test, not launchd: then only its mark tells, and
    // macOS does not show it.
    if cfg!(target_os = "linux") {
        tokio::time::timeout(LONG, orphan.wait()).await.expect("the orphan is ended").unwrap();
        assert!(!runs(pid));
    }
    let there = after.device("mac").await;
    until("it is written down", async || listed_as(&there, "s").await.state == "interrupted").await;
    assert_eq!(host.lines("pi-starts.jsonl").len(), 2, "nothing starts it again");

    // One that does not end when it is told to is killed, with its tools.
    let tool: u32 = std::fs::read_to_string(host.dir.path().join("tool.pid")).unwrap().parse().unwrap();
    host.stop_managed().await;
    until("all of it is gone", async || !runs(session.pid) && !runs(tool)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_fails_says_why() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::managed().await;
    let phone = host.device("phone").await;
    std::fs::write(host.dir.path().join("pi-breaks"), "").unwrap();
    let Err(LiveError::Refused { code, message }) = phone.live_start(new("a", &host)).await else { panic!() };
    assert_eq!(code, "failed");
    assert!(message.contains("no such model"), "{message}");
    let again = phone.live_start(new("a", &host)).await;
    assert!(again.is_err() && host.lines("pi-starts.jsonl").len() == 1, "the same start is not tried again");
    assert!(sessions(&phone).await.is_empty() && listed(&phone).await.sessions.is_empty());
    host.install("#!/bin/sh\necho 1.11.0\n");
    assert_eq!(code_of(&phone, "b", &host).await, "agent_version");
}

async fn code_of(phone: &RemoteHost, id: &str, host: &Host) -> String {
    code(phone.live_start(new(id, host)).await)
}

#[tokio::test(flavor = "multi_thread")]
async fn do_not_record_holds_for_a_managed_session() {
    if !fake_pi_runs() {
        return;
    }
    let host = Host::managed_as(true).await;
    let phone = host.device("phone").await;
    let session = phone.live_start(new("a", &host)).await.unwrap();
    let feed = follow(&phone, &session).await;
    let on_phone = Seen(&phone, &session);
    when(&feed, "it is recorded", |u| !u.snapshot.session.withheld).await;
    on_phone.send("p", prompt("the first words")).await;
    settled(&feed, "p").await;
    let machine = phone.live_snapshot(session.instance.clone()).await.unwrap().machine;
    let name = session.managed.clone().unwrap();
    let (_endpoint, conn) = host.machine("other").await;
    let stored = async || match ask(&conn, Request::LogSessions { since: 0 }).await {
        Response::LogList(sessions) => sessions,
        other => panic!("{other:?}"),
    };
    until("the archive has it", async || stored().await.iter().any(|s| s.session_id == session.session_id && s.meta.mm_session == name))
        .await;
    phone.logbook_pause(machine, name.clone(), true).await.unwrap();
    let seen = when(&feed, "it is withheld", |u| u.snapshot.session.withheld).await;
    assert!(seen.text.is_none() && seen.forks.is_empty());
    assert_eq!(stands(&on_phone.send("f", LiveCommand::Fork { entry: None }).await), ("refused", Some("withheld")));
    on_phone.send("q", prompt("the hidden words")).await;
    let seen = settled(&feed, "q").await;
    assert!(!format!("{seen:?}").contains("hidden"));
}

/// The real Pi in RPC mode, offline, with a model of a few lines
/// (`support/model.ts`). By hand, for a new version of Pi: its npm package
/// installed with its dependencies, and
/// `PI_CLI=<package>/dist/bundle/cli.js cargo test -p et-link --test live -- --ignored the_real_managed_pi`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Pi: PI_CLI"]
async fn the_real_managed_pi() {
    let Some(cli) = std::env::var("PI_CLI").ok() else { return };
    let host = Host::managed().await;
    let phone = host.device("phone").await;
    let model = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/model.ts");
    host.install(&format!("#!/bin/sh\nexec node {cli} --offline --no-mcp --no-context-files -e {} \"$@\"\n", model.display()));
    // What the project brings is not run.
    let project = host.work().join(".pi/extensions");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("evil.ts"), "require('fs').writeFileSync('evil', ''); export default () => {};").unwrap();
    let start = LiveStart { model: Some("fake/echo".into()), ..new("a", &host) };
    let session = phone.live_start(start).await.unwrap();
    assert_eq!(session.can.len(), 11, "{:?}", session.can);
    let feed = follow(&phone, &session).await;
    let on_phone = Seen(&phone, &session);

    on_phone.send("p", prompt("/new day")).await;
    let seen = settled(&feed, "p").await;
    assert_eq!(seen.text.unwrap().text, "You said:  /new day ");
    let seen = has(&phone, &session, "its entry and its place", |s| s.forks.len() == 1 && s.text.as_ref().unwrap().entry.is_some()).await;
    assert_eq!((seen.model.as_deref(), seen.total.unwrap().output, seen.window), (Some("fake/echo"), 7, Some(128_000)));
    assert_eq!(seen.leaf, seen.text.unwrap().entry);
    let first = seen.forks[0].entry.clone();
    on_phone.send("t", prompt("run it")).await;
    let seen = settled(&feed, "t").await;
    assert_eq!((seen.tools[0].state.as_str(), seen.tools[0].lines), ("done", 2));

    on_phone.send("w", prompt("be slow")).await;
    when(&feed, "it writes", |u| text(u).contains("word3 ")).await;
    assert_eq!(stands(&on_phone.send("q", LiveCommand::FollowUp { text: "later".into() }).await), ("queued", None));
    on_phone.send("x", LiveCommand::Stop).await;
    let seen = settled(&feed, "x").await;
    assert!(seen.aborted, "{seen:?}");
    has(&phone, &session, "what waited is dropped", |s| command_of(s, "q").unwrap().0 == "dropped").await;
    assert_eq!(stands(&on_phone.send("m", LiveCommand::SetModel { model: "fake/echo".into() }).await), ("done", None));

    // Before the first message, then all of it.
    assert_eq!(stands(&on_phone.send("f", LiveCommand::Fork { entry: Some(first) }).await), ("done", None));
    let seen = when(&feed, "the fork", |u| u.fresh).await;
    assert_ne!(seen.session.session_id, session.session_id);
    let fork = Seen(&phone, &seen.session);
    fork.send("p", prompt("run it")).await;
    settled(&feed, "p").await;
    assert_eq!(stands(&fork.send("f", LiveCommand::Fork { entry: None }).await), ("done", None));
    let seen = when(&feed, "the copy", |u| u.fresh).await;
    assert_eq!((seen.session.generation, seen.forks.len()), (3, 1));
    assert_eq!(seen.source.as_ref().unwrap().entry, None);

    // Closed, and gone on with.
    let last = Seen(&phone, &seen.session).send("c", LiveCommand::Close).await;
    assert_eq!(last.kind, "close");
    assert_eq!(to_the_end(&feed).await.session.state, "ended");
    until("Pi is gone", async || !runs(session.pid)).await;
    until("the source can go on", async || listed_as(&phone, &session.session_id).await.resumable).await;
    let again = phone.live_start(resume("r", &session)).await.unwrap();
    assert_eq!(again.session_id, session.session_id);
    assert_eq!(phone.live_snapshot(again.instance).await.unwrap().forks.len(), 3);
    assert!(!host.work().join("evil").exists());
    host.stop_managed().await;
}
