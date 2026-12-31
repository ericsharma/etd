//! `tests/fixtures/*.json`: the JSON that etd sends to the app, one example of
//! each kind with every field in it. The Rust types read and write exactly
//! that here, and the apps' own types read the same files in their tests
//! (`apple/EtLink/Tests`, and et-ios through its `Vendor/etd`). A field that
//! is renamed or removed here fails here, not on a phone.
use std::path::Path;

use et_proto::agents::AgentsInfo;
use et_proto::board::Reply;
use et_proto::review::FolderChanges;
use etd::agentcfg::Snapshot;
use etd::logbook::{overview::Overview, search::Found, signals::Signals, watcher::Report};
use etd::meta::MetaRun;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

fn file(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

/// Reads the file as a `T`, and checks that nothing is lost or added when it
/// is written again.
fn same<T: DeserializeOwned + Serialize>(name: &str) -> T {
    let text = file(name);
    let value: T = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
    let (written, read) = (serde_json::to_value(&value).unwrap(), serde_json::from_str::<Value>(&text).unwrap());
    assert_eq!(written, read, "{name}");
    value
}

#[test]
fn etds_types_read_and_write_the_fixtures() {
    same::<AgentsInfo>("agents.json");
    same::<Snapshot>("agent-config.json");
    same::<Overview>("logbook-overview.json");
    same::<Signals>("logbook-signals.json");
    same::<Found>("logbook-search.json");
    same::<et_proto::logbook::UsageReport>("logbook-usage.json");

    same::<Report>("report.json");
    same::<MetaRun>("meta.json");
    same::<FolderChanges>("folder-changes.json");
}

/// The live view: each reply, and each kind of change in the events.
#[test]
fn every_live_reply_is_in_the_fixture() {
    use et_proto::live::{Answer, Change, Reply, What};
    let answers: Vec<Answer> = same("live.json");
    // A new one does not compile here: add it to the file too.
    let place = |answer: &Answer| match &answer.reply {
        Reply::Snapshot { .. } => 0,
        Reply::Events { .. } => 1,
        Reply::End => 2,
        Reply::Command { .. } => 3,
        Reply::Started { .. } => 4,
        Reply::Error { .. } => 5,
    };
    assert_eq!(answers.iter().map(place).collect::<Vec<_>>(), (0..6).collect::<Vec<_>>());
    let place = |change: &Change| match change {
        Change::Started => 0,
        Change::Settled { .. } => 1,
        Change::Status { .. } => 2,
        Change::Session { .. } => 3,
        Change::Leaf { .. } => 4,
        Change::Usage { .. } => 5,
        Change::Pending { .. } => 6,
        Change::Dialog { .. } => 7,
        Change::Text { .. } => 8,
        Change::Tool { .. } => 9,
        Change::Question { .. } => 10,
        Change::QuestionClosed { .. } => 11,
        Change::Command { .. } => 12,
        Change::Thinking { .. } => 13,
        Change::Models { .. } => 14,
        Change::Forks { .. } => 15,
        Change::Total { .. } => 16,
        Change::Notice { .. } => 17,
        Change::Other => panic!("not in etd's own"),
    };
    let (Reply::Snapshot { snapshot }, Reply::Events { events, .. }) = (&answers[0].reply, &answers[1].reply) else { panic!() };
    assert_eq!(events.iter().map(|e| place(&e.change)).collect::<Vec<_>>(), (0..18).collect::<Vec<_>>());
    // The events go on from the snapshot.
    let mut now = snapshot.clone();
    assert!(events.iter().all(|event| now.apply(event)));
    assert_eq!((now.seq, now.view.state(), now.view.questions.len()), (59, "detached", 1));

    // And each request, as the app writes it.
    let commands = [
        (r#"{"kind":"prompt","text":"a"}"#, What::Prompt { text: "a".into() }),
        (r#"{"kind":"steer","text":"a"}"#, What::Steer { text: "a".into() }),
        (r#"{"kind":"follow_up","text":"a"}"#, What::FollowUp { text: "a".into() }),
        (r#"{"kind":"stop"}"#, What::Stop),
        (r#"{"kind":"answer","question":"q","choice":1}"#, What::Answer { question: "q".into(), choice: 1 }),
        (r#"{"kind":"answer_text","question":"q","text":"a"}"#, What::AnswerText { question: "q".into(), text: "a".into() }),
        (r#"{"kind":"dismiss","question":"q"}"#, What::Dismiss { question: "q".into() }),
        (r#"{"kind":"set_model","model":"a/b"}"#, What::SetModel { model: "a/b".into() }),
        (r#"{"kind":"set_thinking","level":"high"}"#, What::SetThinking { level: "high".into() }),
        (r#"{"kind":"fork","entry":"e"}"#, What::Fork { entry: Some("e".into()) }),
        (r#"{"kind":"fork"}"#, What::Fork { entry: None }),
        (r#"{"kind":"close"}"#, What::Close),
    ];
    for (json, what) in commands {
        assert_eq!(serde_json::from_str::<What>(json).unwrap(), what);
    }
}

#[test]
fn every_board_reply_is_in_the_fixture() {
    let replies: Vec<Reply> = same("board.json");
    // A new kind of reply does not compile here: add it to the file too.
    let place = |reply: &Reply| match reply {
        Reply::Overview { .. } => 0,
        Reply::Autopilot { .. } => 1,
        Reply::Tasks { .. } => 2,
        Reply::Task { .. } => 3,
        Reply::Answer { .. } => 4,
        Reply::Added { .. } => 5,
        Reply::Changed { .. } => 6,
        Reply::Told { .. } => 7,
        Reply::Started { .. } => 8,
        Reply::Inbox { .. } => 9,
        Reply::Repos { .. } => 10,
        Reply::ReposSeen { .. } => 11,
        Reply::Pending { .. } => 12,
        Reply::Lock { .. } => 13,
        Reply::Ok => 14,
        Reply::Error { .. } => 15,
        Reply::Changes { .. } => 16,
        Reply::Shot { .. } => 17,
    };
    assert_eq!(replies.iter().map(place).collect::<Vec<_>>(), (0..18).collect::<Vec<_>>());
}

/// Watch for this (et-ios Board #353): each reply, and each state of a watch.
#[test]
fn every_watch_reply_and_state_is_in_the_fixture() {
    use et_proto::watch::{Reply, State};
    let replies: Vec<Reply> = same("watch.json");
    // A new one does not compile here: add it to the file too.
    let place = |reply: &Reply| match reply {
        Reply::Added { .. } => 0,
        Reply::Watches { .. } => 1,
        Reply::Error { .. } => 2,
    };
    assert_eq!(replies.iter().map(place).collect::<Vec<_>>(), (0..3).collect::<Vec<_>>());
    let Reply::Watches { watches } = &replies[1] else { panic!("{:?}", replies[1]) };
    let state = |state: State| match state {
        State::Watching => 0,
        State::Matched => 1,
        State::Ended => 2,
        State::Expired => 3,
        State::Cancelled => 4,
        State::Failed => 5,
    };
    assert_eq!(watches.iter().map(|w| state(w.state)).collect::<Vec<_>>(), (0..6).collect::<Vec<_>>());
}

/// The built-in profiles, as the app gets them from the library.
#[test]
fn the_agent_profiles_are_the_fixture() {
    let builtin = serde_json::to_value(et_proto::agents::builtin()).unwrap();
    assert_eq!(builtin, serde_json::from_str::<Value>(&file("agent-profiles.json")).unwrap(), "now: {builtin:#}");
}

/// A pairing link, and what the app shows of it.
#[test]
fn the_ticket_reads_as_the_fixture_says() {
    let ticket: Value = serde_json::from_str(&file("ticket.json")).unwrap();
    let info = et_link::parse_ticket(ticket["url"].as_str().unwrap().into()).unwrap();
    assert_eq!(Some(info.host_name.as_str()), ticket["host_name"].as_str());
    assert_eq!(Some(info.endpoint_id.as_str()), ticket["endpoint_id"].as_str());
    assert_eq!(info.relay_url.as_deref(), ticket["relay_url"].as_str());
    assert_eq!(Some(info.expires), ticket["expires"].as_u64());
}

/// The review's rows and stages (Board #405): each word of them is in the
/// fixture, so an app that reads the file has seen them all.
#[test]
fn every_word_of_the_review_is_in_the_fixture() {
    use et_proto::evidence::{Class, State, Verified};
    let replies: Vec<Reply> = same("board.json");
    let changes = replies.iter().find_map(|r| if let Reply::Changes { changes } = r { Some(changes) } else { None }).unwrap();
    // A new one does not compile here: add it to the file too.
    let state = |state: State| match state {
        State::Passed => 0,
        State::Failed => 1,
        State::NotRun => 2,
        State::Changed => 3,
        State::OtherCommand => 4,
        State::Older => 5,
        State::Missing => 6,
        State::Unknown => panic!("not in etd's own"),
    };
    let class = |class: Class| match class {
        Class::Required => 0,
        Class::Usual => 1,
        Class::Extra => 2,
        Class::Unknown => panic!("not in etd's own"),
    };
    let seen: std::collections::BTreeSet<_> = changes.results.iter().map(|r| state(r.state)).collect();
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), (0..7).collect::<Vec<_>>());
    let seen: std::collections::BTreeSet<_> = changes.results.iter().map(|r| class(r.class)).collect();
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), (0..3).collect::<Vec<_>>());
    // The stage is what the rows say, whatever the agent says of one.
    let stages = changes.stages.as_ref().unwrap();
    assert_eq!(stages.verified, Verified::of(&changes.results, true));
    assert!(changes.results.iter().any(|r| r.state == State::Missing && !r.said.is_empty()));
}
