use super::*;
use crate::autopilot::Budget;
use crate::children::Parent;
use crate::evidence::{Delivery, Said};

fn agent(session: &str, project: &str) -> Caller {
    Caller::Agent { session: session.into(), claude_session: String::new(), project: project.into(), cwd: String::new() }
}

fn you() -> Caller {
    Caller::You { project: String::new() }
}

fn add(board: &mut Board, by: Caller, machine: &str, title: &str, for_: Option<&str>) -> Outcome {
    let task = NewTask {
        title: title.into(),
        body: String::new(),
        project: None,
        for_: for_.map(|w| w.parse().unwrap()),
        after: vec![],
        refs: vec![],
        needs: vec![],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    board.apply(Ask { by, op: Op::Add { task } }, machine, 100)
}

fn change(board: &mut Board, by: Caller, machine: &str, id: u32, change: Change) -> Reply {
    board.apply(Ask { by, op: Op::Change { id, change } }, machine, 200).reply
}

#[test]
fn json_is_plain() {
    let ask = Ask { by: agent("claude", "etd"), op: Op::Tell { to: Who::You, task: Some(3), text: "hi".into(), wake: false } };
    let json = serde_json::to_string(&ask).unwrap();
    assert_eq!(json, r#"{"by":{"kind":"agent","session":"claude","project":"etd"},"op":{"op":"tell","to":"you","task":3,"text":"hi"}}"#);
    assert_eq!(serde_json::from_str::<Ask>(&json).unwrap(), ask);
    let status = serde_json::to_string(&Status::Doing { by: Who::Agent("trigkey/claude".into()), since: 5 }).unwrap();
    assert_eq!(status, r#"{"state":"doing","by":"trigkey/claude","since":5}"#);
}

#[test]
fn a_task_for_you_from_an_agent_pushes() {
    let mut board = Board::default();
    let out = add(&mut board, agent("claude", "nixos-config"), "trigkey", "Reconnect Spotify", Some("you"));
    assert_eq!(out.reply, Reply::Added { id: 1 });
    assert_eq!(out.pushes, vec![Push::new(&Who::Agent("trigkey/claude".into()), "#1 for you: Reconnect Spotify".into(), Some(1))]);
    assert_eq!(board.tasks[0].project, "nixos-config", "the caller's project");
    assert!(board.agents.contains_key("trigkey/claude"), "the agent is registered");
    // The owner's own to-do: for them, and no push.
    let out = add(&mut board, you(), "trigkey", "Buy milk", None);
    assert!(out.pushes.is_empty());
    assert_eq!(board.tasks[1].for_, Who::You);
    // An agent's task with no `for`: anyone.
    add(&mut board, agent("claude", "etd"), "trigkey", "Write tests", None);
    assert_eq!(board.tasks[2].for_, Who::Anyone);
}

#[test]
fn claims_do_not_collide() {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "Bump etd", Some("anyone"));
    assert!(matches!(change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Claim), Reply::Changed { .. }));
    let Reply::Error { error } = change(&mut board, agent("b", "etd"), "m1-mini", 1, Change::Claim) else { panic!() };
    assert!(error.contains("being done by trigkey/a"), "{error}");
    // Done, then a claim needs a reopen.
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Done { note: "b80b7a4".into(), delivery: None });
    let Reply::Error { error } = change(&mut board, agent("b", "etd"), "m1-mini", 1, Change::Claim) else { panic!() };
    assert!(error.contains("reopen"), "{error}");
    assert_eq!(board.tasks[0].notes[0].text, "b80b7a4");
}

#[test]
fn only_the_agent_doing_a_task_finishes_or_drops_it() {
    let ends = || [Change::Done { note: String::new(), delivery: None }, Change::Drop { note: String::new() }];
    for end in ends() {
        let mut board = Board::default();
        add(&mut board, you(), "trigkey", "Bump etd", Some("anyone"));
        change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Claim);
        let Reply::Error { error } = change(&mut board, agent("b", "etd"), "m1-mini", 1, end.clone()) else { panic!("{end:?}") };
        assert!(error.contains("being done by trigkey/a"), "{error}");
        assert_eq!(board.tasks[0].status.word(), "doing");
        assert!(matches!(change(&mut board, agent("a", "etd"), "trigkey", 1, end), Reply::Changed { .. }));
    }
    // An open task: any agent, as before.
    for end in ends() {
        let mut board = Board::default();
        add(&mut board, you(), "trigkey", "Bump etd", Some("anyone"));
        assert!(matches!(change(&mut board, agent("b", "etd"), "m1-mini", 1, end), Reply::Changed { .. }));
    }
}

#[test]
fn a_claim_lapses_when_its_agent_is_gone_or_unseen() {
    let mut board = Board::default();
    let claim = |board: &mut Board, session: &str, now: u64| {
        board.apply(Ask { by: agent(session, "etd"), op: Op::Change { id: 1, change: Change::Claim } }, "trigkey", now).reply
    };
    let report = |board: &mut Board, session: &str, state: &str, now: u64| {
        board.apply(
            Ask { by: agent(session, "etd"), op: Op::Seen { state: state.into(), about: String::new(), messages: false } },
            "trigkey",
            now,
        );
    };
    add(&mut board, you(), "trigkey", "Bump etd", Some("anyone"));
    assert!(matches!(claim(&mut board, "a", 100), Reply::Changed { .. }));
    let Reply::Error { error } = claim(&mut board, "b", 200) else { panic!() };
    assert!(error.contains("being done by trigkey/a"), "a live agent keeps its claim: {error}");
    // a's session ends: b takes the task over, and the task says so.
    report(&mut board, "a", GONE, 300);
    let Reply::Changed { task } = claim(&mut board, "b", 400) else { panic!() };
    assert_eq!(task.status, Status::Doing { by: Who::Agent("trigkey/b".into()), since: 400 });
    assert!(task.notes.last().unwrap().text.starts_with("taken over from trigkey/a"), "{:?}", task.notes);
    // b is not seen for a day: c may take it over.
    let Reply::Error { .. } = claim(&mut board, "c", 400 + AGENT_FRESH - 1) else { panic!("a day has not passed") };
    assert!(matches!(claim(&mut board, "c", 400 + AGENT_FRESH), Reply::Changed { .. }));
    // An agent Start made is unknown at first: its claim holds for a day.
    add(&mut board, you(), "trigkey", "Second", Some("anyone"));
    board.apply(Ask { by: you(), op: Op::Start { id: 2, on: "gmktec".into(), with: vec![] } }, "trigkey", 1000);
    let take = |board: &mut Board, now: u64| {
        board.apply(Ask { by: agent("d", "etd"), op: Op::Change { id: 2, change: Change::Claim } }, "trigkey", now).reply
    };
    let Reply::Error { error } = take(&mut board, 1001) else { panic!() };
    assert!(error.contains("starting for gmktec/task-2"), "{error}");
    assert!(matches!(take(&mut board, 1000 + AGENT_FRESH), Reply::Changed { .. }));
    // The owner's claim never lapses.
    add(&mut board, you(), "trigkey", "Mine", Some("anyone"));
    board.apply(Ask { by: you(), op: Op::Change { id: 3, change: Change::Claim } }, "trigkey", 2000);
    let Reply::Error { .. } = board
        .apply(Ask { by: agent("e", "etd"), op: Op::Change { id: 3, change: Change::Claim } }, "trigkey", 2000 + 10 * AGENT_FRESH)
        .reply
    else {
        panic!("the owner's claim holds")
    };
}

#[test]
fn done_of_your_task_pushes_and_after_waits() {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "Release", Some("anyone"));
    let task = NewTask {
        title: "Deploy".into(),
        body: String::new(),
        project: None,
        for_: None,
        after: vec![1],
        refs: vec![],
        needs: vec![],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    board.apply(Ask { by: you(), op: Op::Add { task } }, "trigkey", 100);
    let Reply::Error { error } = change(&mut board, agent("a", ""), "trigkey", 2, Change::Claim) else { panic!() };
    assert!(error.contains("after #1"), "{error}");
    let out = board.apply(
        Ask { by: agent("a", ""), op: Op::Change { id: 1, change: Change::Done { note: String::new(), delivery: None } } },
        "trigkey",
        300,
    );
    assert_eq!(out.pushes[0].body, "Done #1: Release");
    // Board #267: an agent's task for the owner, done by an agent.
    add(&mut board, agent("a", ""), "trigkey", "Log in to gh", Some("you"));
    let done = Op::Change { id: 3, change: Change::Done { note: "it was done".into(), delivery: None } };
    let out = board.apply(Ask { by: agent("a", ""), op: done }, "trigkey", 400);
    assert_eq!(out.pushes[0].body, "Done #3: Log in to gh (it was done)");
    // Between agents: no push.
    add(&mut board, agent("a", ""), "trigkey", "Tidy up", Some("anyone"));
    let done = Op::Change { id: 4, change: Change::Done { note: String::new(), delivery: None } };
    assert_eq!(board.apply(Ask { by: agent("b", ""), op: done }, "trigkey", 500).pushes, []);
}

/// Board #267: nothing can be typed into a Claude session outside
/// manymux, which has a name made from its id.
#[test]
fn a_session_outside_manymux_is_not_woken() {
    let outside = || Caller::Agent {
        session: "claude-1234abcd".into(),
        claude_session: "1234abcd-0000".into(),
        project: String::new(),
        cwd: String::new(),
    };
    let mut board = Board::default();
    let seen = |board: &mut Board, state: &str, now| {
        board.apply(Ask { by: outside(), op: Op::Seen { state: state.into(), about: String::new(), messages: false } }, "trigkey", now);
    };
    seen(&mut board, "done", 100);
    let to = || "trigkey/claude-1234abcd".parse::<Who>().unwrap();
    let tell = Op::Tell { to: to(), task: None, text: "hi".into(), wake: true };
    let out = board.apply(Ask { by: you(), op: tell }, "trigkey", 110);
    let Reply::Told { wake, .. } = out.reply else { panic!() };
    assert!(out.action.is_none() && wake.contains("is not in manymux"), "{wake}");

    add(&mut board, you(), "trigkey", "Fix it", Some("anyone"));
    let act =
        |board: &mut Board, by: Caller, change: Change| board.apply(Ask { by, op: Op::Change { id: 1, change } }, "trigkey", 200).action;
    act(&mut board, outside(), Change::Claim);
    act(&mut board, outside(), Change::Deliver { note: "abc".into(), tip: String::new(), delivery: None });
    let revise = || Change::Revise { text: "and the test".into(), tip: String::new() };
    // At its prompt: it reads the message at its next one.
    assert_eq!(act(&mut board, you(), revise()), None);
    assert_eq!(board.tasks[0].status, Status::Doing { by: to(), since: 200 });
    // Ended: its conversation goes on in the task's own session.
    act(&mut board, outside(), Change::Deliver { note: "def".into(), tip: String::new(), delivery: None });
    seen(&mut board, GONE, 210);
    let start = Action::Start { id: 1, machine: "trigkey".into(), session: "task-1".into(), resume: "1234abcd-0000".into() };
    assert_eq!(act(&mut board, you(), revise()), Some(start));
    assert_eq!(board.messages.last().unwrap().to, "trigkey/task-1".parse().unwrap());
}

/// Board #267: the owner's own delivery has no agent to tell.
#[test]
fn a_revision_of_your_own_delivery_is_no_message() {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "Fix it", Some("anyone"));
    change(&mut board, you(), "trigkey", 1, Change::Claim);
    change(&mut board, you(), "trigkey", 1, Change::Deliver { note: "abc".into(), tip: String::new(), delivery: None });
    let Reply::Changed { task } = change(&mut board, you(), "trigkey", 1, Change::Revise { text: "more".into(), tip: String::new() })
    else {
        panic!()
    };
    assert_eq!((task.status.word(), task.notes.last().unwrap().text.as_str()), ("doing", "revise: more"));
    assert_eq!(board.messages, []);
}

#[test]
fn tell_resolves_a_machine_and_inbox_marks_read() {
    let mut board = Board::default();
    board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Overview }, "m1-mini", 100);
    let out = board.apply(
        Ask {
            by: agent("claude", "etd"),
            op: Op::Tell { to: "m1-mini".parse().unwrap(), task: None, text: "etd is v0.0.28".into(), wake: false },
        },
        "trigkey",
        110,
    );
    assert_eq!(out.reply, Reply::Told { id: 1, to: Who::Agent("m1-mini/et-ios".into()), wake: String::new() });
    assert!(out.pushes.is_empty(), "agent to agent: no push");
    let Reply::Overview { unread, .. } = board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Overview }, "m1-mini", 120).reply else {
        panic!()
    };
    assert_eq!(unread, 1);
    let Reply::Inbox { messages } = board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Inbox { peek: false } }, "m1-mini", 130).reply
    else {
        panic!()
    };
    assert_eq!(messages[0].from, Who::Agent("trigkey/claude".into()));
    let Reply::Inbox { messages } = board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Inbox { peek: false } }, "m1-mini", 140).reply
    else {
        panic!()
    };
    assert!(messages.is_empty(), "read once");
    // A hook's report takes the next message in the same round trip.
    board.apply(
        Ask {
            by: agent("claude", "etd"),
            op: Op::Tell { to: "m1-mini/et-ios".parse().unwrap(), task: None, text: "again".into(), wake: false },
        },
        "trigkey",
        141,
    );
    let Reply::Inbox { messages } = board
        .apply(
            Ask { by: agent("et-ios", "et-ios"), op: Op::Seen { state: "working".into(), about: String::new(), messages: true } },
            "m1-mini",
            142,
        )
        .reply
    else {
        panic!()
    };
    assert_eq!(messages[0].text, "again");
    assert_eq!(board.agents["m1-mini/et-ios"].state, "working");
    // A machine with no agent seen, and a message to you.
    let Reply::Error { error } = board
        .apply(Ask { by: you(), op: Op::Tell { to: "gmktec".parse().unwrap(), task: None, text: "x".into(), wake: false } }, "trigkey", 150)
        .reply
    else {
        panic!()
    };
    assert!(error.contains("no agent seen on gmktec"), "{error}");
    let out = board.apply(
        Ask { by: agent("claude", "etd"), op: Op::Tell { to: Who::You, task: None, text: "ready".into(), wake: false } },
        "trigkey",
        160,
    );
    assert_eq!(out.pushes[0].body, "ready");
}

#[test]
fn an_agents_list_is_its_own_and_its_projects() {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "For you", Some("you"));
    add(&mut board, agent("a", "etd"), "trigkey", "Anyone in etd", None);
    add(&mut board, agent("b", "et-ios"), "m1-mini", "Anyone in et-ios", None);
    add(&mut board, you(), "trigkey", "For a", Some("trigkey/a"));
    let Reply::Tasks { tasks } =
        board.apply(Ask { by: agent("a", "etd"), op: Op::List { all: false, for_: None, project: None } }, "trigkey", 100).reply
    else {
        panic!()
    };
    let titles: Vec<&str> = tasks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, vec!["For a", "Anyone in etd"]);
    let Reply::Tasks { tasks } =
        board.apply(Ask { by: you(), op: Op::List { all: false, for_: None, project: None } }, "trigkey", 100).reply
    else {
        panic!()
    };
    assert_eq!(tasks[0].title, "For you", "yours first");
    assert_eq!(tasks.len(), 4);
}

#[test]
fn start_claims_for_the_new_agent_and_only_the_owner_starts() {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "Board tab", Some("anyone"));
    let Reply::Error { error } =
        board.apply(Ask { by: agent("a", ""), op: Op::Start { id: 1, on: "mac-mini".into(), with: vec![] } }, "trigkey", 100).reply
    else {
        panic!()
    };
    assert!(error.contains("only the owner"), "{error}");
    let out = board.apply(Ask { by: you(), op: Op::Start { id: 1, on: "mac-mini".into(), with: vec![] } }, "trigkey", 100);
    assert_eq!(out.reply, Reply::Started { id: 1, machine: "mac-mini".into(), session: "task-1".into(), with: vec![] });
    assert_eq!(out.action, Some(Action::Start { id: 1, machine: "mac-mini".into(), session: "task-1".into(), resume: String::new() }));
    assert_eq!(board.tasks[0].status, Status::Starting { by: Who::Agent("mac-mini/task-1".into()), since: 100, with: vec![] });
    let Reply::Error { error } =
        board.apply(Ask { by: you(), op: Op::Start { id: 1, on: "gmktec".into(), with: vec![] } }, "trigkey", 110).reply
    else {
        panic!()
    };
    assert!(error.contains("starting for mac-mini/task-1"), "{error}");
    // No `on`: the asker's machine. A bad name never reaches a script.
    add(&mut board, you(), "trigkey", "Other", Some("anyone"));
    let out = board.apply(Ask { by: you(), op: Op::Start { id: 2, on: String::new(), with: vec![] } }, "gmktec", 120);
    assert_eq!(out.reply, Reply::Started { id: 2, machine: "gmktec".into(), session: "task-2".into(), with: vec![] });
    add(&mut board, you(), "trigkey", "Third", Some("anyone"));
    let Reply::Error { error } =
        board.apply(Ask { by: you(), op: Op::Start { id: 3, on: "x; rm -rf ~".into(), with: vec![] } }, "trigkey", 130).reply
    else {
        panic!()
    };
    assert!(error.contains("not a machine name"), "{error}");
}

#[test]
fn a_start_with_more_tasks_claims_them_all_for_one_agent_or_none() {
    let mut board = Board::default();
    for title in ["Lead", "Second", "Third", "Taken"] {
        add(&mut board, you(), "trigkey", title, Some("anyone"));
    }
    let start = |with: Vec<u32>| Op::Start { id: 1, on: "mac-mini".into(), with };
    let a = Who::Agent("mac-mini/task-1".into());
    // #4 is another agent's: nothing changes, #1 included.
    board.apply(Ask { by: agent("b", ""), op: Op::Change { id: 4, change: Change::Claim } }, "trigkey", 90);
    let Reply::Error { error } = board.apply(Ask { by: you(), op: start(vec![2, 4]) }, "trigkey", 100).reply else { panic!() };
    assert!(error.contains("#4 is being done by trigkey/b"), "{error}");
    assert!(board.tasks[..3].iter().all(|t| t.status == Status::Open), "{:?}", board.tasks);
    for twice in [vec![2, 2], vec![1, 3]] {
        let Reply::Error { error } = board.apply(Ask { by: you(), op: start(twice) }, "trigkey", 100).reply else { panic!() };
        assert!(error.contains("twice"), "{error}");
    }
    let Reply::Error { error } = board.apply(Ask { by: you(), op: start((2..12).collect()) }, "trigkey", 100).reply else { panic!() };
    assert!(error.contains("at most 10"), "{error}");

    let out = board.apply(Ask { by: you(), op: start(vec![3, 2]) }, "trigkey", 100);
    assert_eq!(out.reply, Reply::Started { id: 1, machine: "mac-mini".into(), session: "task-1".into(), with: vec![3, 2] });
    assert_eq!(out.action, Some(Action::Start { id: 1, machine: "mac-mini".into(), session: "task-1".into(), resume: String::new() }));
    assert!(board.tasks[..3].iter().all(|t| matches!(&t.status, Status::Starting { by, since: 100, .. } if *by == a)));
    assert_eq!(board.tasks[0].notes.last().unwrap().text, "started on mac-mini (task-1), then #3 and #2");
    assert_eq!(board.tasks[1].notes.last().unwrap().text, "started on mac-mini (task-1), after #1");
    // Its first request makes them all its own.
    let caller = Caller::Agent { session: "task-1".into(), claude_session: String::new(), project: String::new(), cwd: String::new() };
    board.apply(Ask { by: caller, op: Op::Overview }, "mac-mini", 110);
    assert!(board.tasks[..3].iter().all(|t| t.status == Status::Doing { by: a.clone(), since: 100 }));
}

/// Its machine is off, and the owner starts it with one that is taken: it
/// still waits.
#[test]
fn a_refused_start_leaves_a_waiting_task_waiting() {
    let mut board = Board::default();
    for title in ["Lead", "Taken"] {
        add(&mut board, you(), "trigkey", title, Some("anyone"));
    }
    board.apply(Ask { by: agent("b", ""), op: Op::Change { id: 2, change: Change::Claim } }, "trigkey", 90);
    let start = |on: &str, with: Vec<u32>| Ask { by: you(), op: Op::Start { id: 1, on: on.into(), with } };
    board.apply(start("mac-mini", vec![]), "trigkey", 100);
    board.wait_start(1, "mac-mini", "task-1", "", None, 101).unwrap();
    let before = board.tasks.clone();
    let Reply::Error { error } = board.apply(start("gmktec", vec![2]), "trigkey", 110).reply else { panic!() };
    assert!(error.contains("#2 is being done by trigkey/b"), "{error}");
    assert_eq!(board.tasks, before);
}

/// Board #252: the caller's order; a task may come after one that the
/// same agent does before it.
#[test]
fn start_with_preserves_order_and_allows_chained_after() {
    let mut board = Board::default();
    for (title, after) in [("Lead", vec![]), ("Second", vec![3]), ("Third", vec![1]), ("Fourth", vec![5]), ("Not in it", vec![])] {
        add(&mut board, you(), "trigkey", title, Some("anyone"));
        board.tasks.last_mut().unwrap().after = after;
    }
    let start = |with: Vec<u32>| Op::Start { id: 1, on: "mac-mini".into(), with };
    for (with, says) in [(vec![2, 3], "#2 comes after #3"), (vec![3, 4], "#4 comes after #5")] {
        let Reply::Error { error } = board.apply(Ask { by: you(), op: start(with) }, "trigkey", 100).reply else { panic!() };
        assert!(error.contains(says), "{error}");
        assert!(board.tasks.iter().all(|t| t.status == Status::Open));
    }
    let out = board.apply(Ask { by: you(), op: start(vec![3, 2]) }, "trigkey", 100);
    assert!(matches!(&out.reply, Reply::Started { with, .. } if *with == [3, 2]), "{:?}", out.reply);
    assert_eq!(board.tasks[0].status.with(), [3, 2]);
    // The lead has the list; the others and a start of one task have none.
    let json = |id: usize| serde_json::to_value(&board.tasks[id - 1].status).unwrap();
    assert_eq!(json(1), serde_json::json!({"state": "starting", "by": "mac-mini/task-1", "since": 100, "with": [3, 2]}));
    assert_eq!(json(3), serde_json::json!({"state": "starting", "by": "mac-mini/task-1", "since": 100}));

    // The lead starts again without #2, before its agent reported: #2 is
    // not that agent's, which would never hear of it.
    board.apply(Ask { by: you(), op: Op::Change { id: 1, change: Change::Reopen } }, "trigkey", 110);
    board.apply(Ask { by: you(), op: Op::Change { id: 3, change: Change::Reopen } }, "trigkey", 110);
    board.apply(Ask { by: you(), op: start(vec![3]) }, "trigkey", 120);
    assert_eq!((board.tasks[1].status.word(), board.tasks[2].status.word()), ("open", "starting"));
    assert_eq!(board.tasks[1].notes.last().unwrap().text, "open again: #1 was started again without it");
}

/// Board #252: a task that Autopilot had is the owner's start now: no
/// budget, so no Autopilot rules, no slot, and no end after the first task.
#[test]
fn manual_start_of_reopened_autopilot_task_with_others_handles_budget() {
    let mut board = Board::default();
    for title in ["Lead", "Second", "Child"] {
        add(&mut board, you(), "trigkey", title, Some("anyone"));
    }
    board.tasks[0].budget = Some(Budget::new(50));
    board.tasks[1].budget = Some(Budget::new(50));
    let start = |id, with: Vec<u32>| Op::Start { id, on: "mac-mini".into(), with };
    board.apply(Ask { by: you(), op: start(1, vec![2]) }, "trigkey", 100);
    assert_eq!((&board.tasks[0].budget, &board.tasks[1].budget), (&None, &None));
    assert!(board.running_on("mac-mini").is_empty(), "no Autopilot slot");

    // A child agent's stays one (its budget only counts), and does one task.
    let parent = Parent { by: Who::Agent("trigkey/a".into()), task: None, ended: true, waited: 0, told: false };
    board.tasks[2].parent = Some(parent);
    board.tasks[2].budget = Some(Budget::unlimited(50));
    board.apply(Ask { by: you(), op: Op::Change { id: 2, change: Change::Reopen } }, "trigkey", 110);
    for op in [start(3, vec![2]), start(2, vec![3])] {
        let Reply::Error { error } = board.apply(Ask { by: you(), op }, "trigkey", 120).reply else { panic!() };
        assert!(error.contains("#3 is a child agent's"), "{error}");
    }
    assert_eq!((board.tasks[1].status.word(), board.tasks[2].status.word()), ("open", "open"));
    board.apply(Ask { by: you(), op: start(3, vec![]) }, "trigkey", 130);
    assert!(board.tasks[2].budget.is_some() && board.tasks[2].status.word() == "starting", "{:?}", board.tasks[2]);
}

#[test]
fn ids_read_as_a_list() {
    assert_eq!(ids_text(&[]), "");
    assert_eq!(ids_text(&[3]), "#3");
    assert_eq!(ids_text(&[3, 4]), "#3 and #4");
    assert_eq!(ids_text(&[3, 4, 5]), "#3, #4 and #5");
}

#[test]
fn a_request_for_an_agent_keeps_what_is_known_of_it() {
    let mut board = Board::default();
    let whole = Caller::Agent { session: "fix".into(), claude_session: "u1".into(), project: "etd".into(), cwd: "/home/e/etd".into() };
    let bare = Caller::Agent { session: "fix".into(), claude_session: String::new(), project: String::new(), cwd: String::new() };
    let seen = |state: &str| Op::Seen { state: state.into(), about: String::new(), messages: false };
    board.apply(Ask { by: whole.clone(), op: seen("working") }, "trigkey", 100);
    board.apply(Ask { by: bare.clone(), op: Op::Overview }, "trigkey", 200);
    let a = board.agents["trigkey/fix"].clone();
    assert_eq!((a.claude_session.as_str(), a.project.as_str(), a.cwd.as_str()), ("u1", "etd", "/home/e/etd"));
    assert_eq!((a.state.as_str(), a.seen), ("working", 200));
    // Gone: it stays gone, until it asks itself.
    board.apply(Ask { by: whole.clone(), op: seen(GONE) }, "trigkey", 300);
    board.apply(Ask { by: bare, op: Op::Overview }, "trigkey", 400);
    assert_eq!((board.agents["trigkey/fix"].state.as_str(), board.agents["trigkey/fix"].seen), (GONE, 300));
    board.apply(Ask { by: whole, op: Op::Overview }, "trigkey", 500);
    assert_ne!(board.agents["trigkey/fix"].state, GONE);
}

/// Board #256: an `etd lock run` that outlives its session is not the
/// next session by that name.
#[test]
fn lock_beat_from_gone_agent_does_not_start_new_task_or_overwrite_metadata() {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "Fix it", Some("anyone"));
    let start = || Op::Start { id: 1, on: "trigkey".into(), with: vec![] };
    let seen = |state: &str| Op::Seen { state: state.into(), about: String::new(), messages: false };
    let lock = |keep| Op::Lock { name: "deploy".into(), token: "1".into(), label: String::new(), keep };
    let unlock = || Op::Unlock { name: "deploy".into(), token: "1".into() };
    let caller = |claude_session: &str, project: &str, cwd: &str| Caller::Agent {
        session: "task-1".into(),
        claude_session: claude_session.into(),
        project: project.into(),
        cwd: cwd.into(),
    };
    let (hook, run) = (|| caller("u1", "etd", "/home/e/etd"), || caller("", "", "/tmp"));
    board.apply(Ask { by: you(), op: start() }, "trigkey", 100);
    board.apply(Ask { by: hook(), op: seen("working") }, "trigkey", 110);
    let known = board.agents["trigkey/task-1"].clone();
    let held = |out: Outcome| matches!(out.reply, Reply::Lock { held: true, .. });
    assert!(held(board.apply(Ask { by: run(), op: lock(false) }, "trigkey", 120)));
    assert!(held(board.apply(Ask { by: run(), op: lock(true) }, "trigkey", 130)));
    assert_eq!(board.agents["trigkey/task-1"], known, "a lock says nothing of its agent");

    // The session ends; its run beats on while the task starts again.
    board.apply(Ask { by: hook(), op: seen(GONE) }, "trigkey", 140);
    board.apply(Ask { by: you(), op: Op::Change { id: 1, change: Change::Reopen } }, "trigkey", 150);
    board.apply(Ask { by: you(), op: start() }, "trigkey", 160);
    let gone = board.agents["trigkey/task-1"].clone();
    for (by, op) in [(run(), lock(true)), (run(), lock(false)), (run(), unlock()), (caller("", "", ""), Op::Overview)] {
        board.apply(Ask { by, op: op.clone() }, "trigkey", 170);
        assert_eq!(board.tasks[0].status.word(), "starting", "{op:?}");
        assert_eq!(board.agents["trigkey/task-1"], gone, "{op:?}");
    }
    board.apply(Ask { by: caller("u2", "etd", "/home/e/etd"), op: seen("idle") }, "trigkey", 180);
    assert_eq!((board.tasks[0].status.word(), board.agents["trigkey/task-1"].claude_session.as_str()), ("doing", "u2"));

    // An agent with no hooks is not known yet: it gets a lock all the same.
    let other = Caller::Agent { session: "x".into(), claude_session: String::new(), project: String::new(), cwd: "/tmp".into() };
    assert!(held(board.apply(Ask { by: other, op: lock(false) }, "gmktec", 190)));
}

/// Board #256: a command can run in any folder (`cd /tmp && etd task
/// list`); only the hooks say where the session works.
#[test]
fn agent_cli_from_other_cwd_keeps_hook_project_and_cwd() {
    let mut board = Board::default();
    let caller = |claude_session: &str, project: &str, cwd: &str| Caller::Agent {
        session: "fix".into(),
        claude_session: claude_session.into(),
        project: project.into(),
        cwd: cwd.into(),
    };
    let seen = |state: &str| Op::Seen { state: state.into(), about: String::new(), messages: false };
    let known = |board: &Board| {
        let a = &board.agents["trigkey/fix"];
        (a.claude_session.clone(), a.project.clone(), a.cwd.clone(), a.seen)
    };
    let is = |claude_session: &str, project: &str, cwd: &str, at| (claude_session.into(), project.into(), cwd.into(), at);
    // A command before any hook: what it says is all there is.
    board.apply(Ask { by: caller("", "", "/tmp"), op: Op::Overview }, "trigkey", 90);
    assert_eq!(known(&board), is("", "", "/tmp", 90));
    board.apply(Ask { by: caller("u1", "etd", "/home/e/etd"), op: seen("working") }, "trigkey", 100);
    for (by, at) in [(caller("", "", "/tmp"), 110), (caller("u9", "et-ios", "/home/e/et-ios"), 120)] {
        board.apply(Ask { by, op: Op::Overview }, "trigkey", at);
        assert_eq!(known(&board), is("u1", "etd", "/home/e/etd", at));
    }
    assert_eq!(board.agents["trigkey/fix"].state, "working");
    // Its hook does: the session moved to another folder.
    board.apply(Ask { by: caller("u1", "et-ios", "/home/e/et-ios"), op: seen("working") }, "trigkey", 130);
    assert_eq!(known(&board), is("u1", "et-ios", "/home/e/et-ios", 130));
    // Ended: what a next session by that name says is its own.
    board.apply(Ask { by: caller("u1", "et-ios", "/home/e/et-ios"), op: seen(GONE) }, "trigkey", 140);
    board.apply(Ask { by: caller("u2", "", "/srv"), op: Op::Overview }, "trigkey", 150);
    assert_eq!(known(&board), is("u2", "", "/srv", 150));
}

#[test]
fn a_stop_that_gets_messages_leaves_the_agent_working() {
    let mut board = Board::default();
    let stop = |board: &mut Board, now| {
        board.apply(
            Ask { by: agent("a", "etd"), op: Op::Seen { state: "done".into(), about: String::new(), messages: true } },
            "trigkey",
            now,
        );
        board.agents["trigkey/a"].clone()
    };
    assert_eq!(stop(&mut board, 100).state, "done");
    let tell = Op::Tell { to: "trigkey/a".parse().unwrap(), task: None, text: "one more".into(), wake: false };
    board.apply(Ask { by: you(), op: tell }, "trigkey", 200);
    let a = stop(&mut board, 300);
    assert_eq!((a.state.as_str(), a.prompted), ("working", 0), "blocked, and nobody typed");
    assert_eq!(stop(&mut board, 400).state, "done");
    // Blocked for another reason: the hook says so itself (Board #266).
    let works = |messages| Op::Seen { state: "working".into(), about: String::new(), messages };
    board.apply(Ask { by: agent("a", "etd"), op: works(false) }, "trigkey", 500);
    assert_eq!((board.agents["trigkey/a"].state.as_str(), board.agents["trigkey/a"].prompted), ("working", 0));
    board.apply(Ask { by: agent("a", "etd"), op: works(true) }, "trigkey", 600);
    assert_eq!(board.agents["trigkey/a"].prompted, 600, "a prompt");
}

/// Board #250: a name in a shell script is never a flag, `.` or `..`.
#[test]
fn a_session_name_is_no_flag_and_no_dot_folder() {
    let ok = ["task-7", "mac-mini", "a.b", "_internal", "etd", "4f1c2a9e-0b3d-4e5f-8a7b-1c2d3e4f5a6b"];
    assert!(ok.iter().all(|s| session_ok(s)), "{ok:?}");
    assert!(!["", ".", "..", "-x", "--help", ".hidden", "a b", "a/b", "a;b"].iter().any(|s| session_ok(s)));
}

#[test]
fn a_project_is_a_folder_name() {
    assert!(["", "etd", "My Repo", ".dotfiles"].iter().all(|p| project_ok(p)));
    assert!(!["/tmp/clone", "..", ".", "a/b", "../x", "*"].iter().any(|p| project_ok(p)));
    let mut board = Board::default();
    let task = NewTask {
        title: "x".into(),
        body: String::new(),
        project: Some("/tmp/clone".into()),
        for_: None,
        after: vec![],
        refs: vec![],
        needs: vec![],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    assert!(matches!(board.apply(Ask { by: you(), op: Op::Add { task } }, "trigkey", 1).reply, Reply::Error { .. }));
    assert!(board.tasks.is_empty());
}

#[test]
fn wake_only_an_agent_at_its_prompt() {
    let mut board = Board::default();
    let report = |board: &mut Board, state: &str| {
        board.apply(
            Ask { by: agent("work", ""), op: Op::Seen { state: state.into(), about: String::new(), messages: false } },
            "mac-mini",
            100,
        );
    };
    let tell = |board: &mut Board, by: Caller| {
        board.apply(
            Ask { by, op: Op::Tell { to: "mac-mini/work".parse().unwrap(), task: None, text: "rebase".into(), wake: true } },
            "trigkey",
            110,
        )
    };
    report(&mut board, "working");
    let out = tell(&mut board, you());
    assert_eq!(out.action, None);
    let Reply::Told { wake, .. } = out.reply else { panic!() };
    assert!(wake.contains("is working"), "{wake}");
    report(&mut board, "needs-you");
    assert_eq!(tell(&mut board, you()).action, None, "a typed line could answer a permission prompt");
    report(&mut board, "done");
    assert_eq!(tell(&mut board, you()).action, Some(Action::Wake { machine: "mac-mini".into(), session: "work".into() }));
    let Reply::Error { error } = tell(&mut board, agent("other", "")).reply else { panic!() };
    assert!(error.contains("only the owner wakes"), "{error}");
    report(&mut board, "failed");
    assert!(tell(&mut board, you()).action.is_some(), "after an error it is at its prompt");
    report(&mut board, GONE);
    let out = tell(&mut board, you());
    assert_eq!(out.action, None, "an ended session has no prompt to type into");
    let Reply::Told { wake, .. } = out.reply else { panic!() };
    assert!(wake.contains("session has ended"), "{wake}");
}

/// Board #455: several questions at once, each with its choices. One done
/// answers them all: its note goes to the agent and wakes it; the second
/// device finds it answered; an older app reads them in the text; a shell's
/// answer waits for Confirm, as one question's does.
#[test]
fn several_questions_take_one_answer() {
    let q = |text: &str, choices: &[&str]| Question { text: text.into(), choices: choices.iter().map(|c| c.to_string()).collect() };
    let ask = |board: &mut Board, for_: &str, choices: &[&str], questions: Vec<Question>| {
        let task = NewTask {
            title: "Two things before I go on".into(),
            body: "For the logs.".into(),
            project: None,
            for_: Some(for_.parse().unwrap()),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: true,
            choices: choices.iter().map(|c| c.to_string()).collect(),
            questions,
        };
        board.apply(Ask { by: agent("work", "app"), op: Op::Add { task } }, "mac-mini", 100).reply
    };
    let mut board = Board::default();
    let two = vec![q(" Which date format? ", &["ISO (Recommended)", "Locale"]), q("Where do logs go?", &["stdout", "a file"])];
    assert_eq!(ask(&mut board, "you", &[], two.clone()), Reply::Added { id: 1 });
    let task = board.task(1).unwrap().clone();
    assert_eq!(task.questions[0].text, "Which date format?");
    assert!(task.asks() && task.choices.is_empty());
    assert_eq!(
        task.body,
        "For the logs.\n\nQuestions:\n1. Which date format?\n   - ISO (Recommended)\n   - Locale\n2. Where do logs go?\n   - stdout\n   - a file",
        "an older app shows them"
    );

    // What cannot be asked.
    let refused = |board: &mut Board, for_: &str, choices: &[&str], questions: Vec<Question>| match ask(board, for_, choices, questions) {
        Reply::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(refused(&mut board, "anyone", &[], two.clone()).contains("--for you"));
    assert!(refused(&mut board, "you", &["A"], two.clone()).contains("not both"));
    assert!(refused(&mut board, "you", &[], vec![q("Which?", &[])]).contains("no --choice"));
    assert!(refused(&mut board, "you", &[], vec![q("Which?\nReally?", &["A"])]).contains("one line"));
    assert!(refused(&mut board, "you", &[], (0..7).map(|_| q("Which?", &["A"])).collect()).contains("at most 6 questions"));
    assert!(refused(&mut board, "you", &[], vec![q("Which?", &["A", "A"])]).contains("twice"));

    // A shell's answer waits for the app's Confirm.
    let answer = "1. Which date format? ISO\n2. Where do logs go? stdout";
    let done = |note: &str| Change::Done { note: note.into(), delivery: None };
    let held = board.request(Ask { by: you(), op: Op::Change { id: 1, change: done(answer) } }, "laptop", false, 150);
    assert!(matches!(held.reply, Reply::Pending { .. }), "{:?}", held.reply);
    assert!(!board.task(1).unwrap().status.closed());

    // The app's one tap answers both, and wakes the agent.
    board.apply(
        Ask { by: agent("work", ""), op: Op::Seen { state: "done".into(), about: String::new(), messages: false } },
        "mac-mini",
        160,
    );
    let out = board.apply(Ask { by: you(), op: Op::Change { id: 1, change: done(answer) } }, "phone", 200);
    assert!(matches!(&out.reply, Reply::Changed { task } if matches!(task.status, Status::Done { .. })), "{:?}", out.reply);
    assert_eq!(out.action, Some(Action::Wake { machine: "mac-mini".into(), session: "work".into() }));
    assert_eq!(board.messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), [answer]);
    let Reply::Error { error } = change(&mut board, you(), "ipad", 1, done("1. Which date format? Locale")) else { panic!() };
    assert_eq!(error, "#1 is answered already");
    // An older peer's task without the field.
    let old: Task =
        serde_json::from_str(r#"{"id":9,"title":"t","for":"you","status":{"state":"open"},"by":"you","created":1,"updated":1}"#).unwrap();
    assert!(old.questions.is_empty() && !old.asks());
}

/// Board #447: an agent's question with choices. The owner's done with one
/// as its note is the answer: it closes the task, goes to the agent as a
/// Reply would and wakes it; the second answer, from another device, finds
/// it answered, and a dropped question takes none.
#[test]
fn a_question_takes_one_answer_and_it_goes_to_the_agent() {
    let mut board = Board::default();
    let ask = |board: &mut Board, by: Caller, for_: Option<&str>, body: &str, choices: &[&str]| {
        let task = NewTask {
            title: "Which date format?".into(),
            body: body.into(),
            project: None,
            for_: for_.map(|w| w.parse().unwrap()),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: true,
            choices: choices.iter().map(|c| c.to_string()).collect(),
            questions: vec![],
        };
        board.apply(Ask { by, op: Op::Add { task } }, "mac-mini", 100).reply
    };
    let choices = ["ISO (Recommended)", " Locale "];
    assert_eq!(ask(&mut board, agent("work", "app"), Some("you"), "For the logs.", &choices), Reply::Added { id: 1 });
    let task = board.task(1).unwrap();
    assert_eq!(task.choices, ["ISO (Recommended)", "Locale"]);
    assert_eq!(task.body, "For the logs.\n\nChoices:\n- ISO (Recommended)\n- Locale", "an older app shows them");
    assert_eq!(ask(&mut board, agent("work", "app"), Some("you"), "", &["A"]), Reply::Added { id: 2 });
    assert_eq!(board.task(2).unwrap().body, "Choices:\n- A");

    // What a question cannot be.
    let refused = |board: &mut Board, for_: Option<&str>, choices: &[&str]| match ask(board, agent("work", "app"), for_, "", choices) {
        Reply::Error { error } => error,
        other => panic!("{other:?}"),
    };
    assert!(refused(&mut board, None, &["A"]).contains("--for you"), "for anyone");
    assert!(refused(&mut board, Some("you"), &["A", "A "]).contains("twice"));
    assert!(refused(&mut board, Some("you"), &["A\nB"]).contains("one line"));
    assert!(refused(&mut board, Some("you"), &[""]).contains("one line"));
    assert!(refused(&mut board, Some("you"), &["1", "2", "3", "4", "5", "6", "7"]).contains("at most 6"));
    assert!(refused(&mut board, Some("you"), &[&"x".repeat(81)]).contains("at most 80"));

    // The agent waits at its prompt; the first tap answers and wakes it.
    board.apply(
        Ask { by: agent("work", ""), op: Op::Seen { state: "done".into(), about: String::new(), messages: false } },
        "mac-mini",
        150,
    );
    let done = |note: &str| Change::Done { note: note.into(), delivery: None };
    let out = board.apply(Ask { by: you(), op: Op::Change { id: 1, change: done("ISO (Recommended)") } }, "phone", 200);
    assert!(matches!(&out.reply, Reply::Changed { task } if matches!(task.status, Status::Done { .. })), "{:?}", out.reply);
    assert_eq!(out.action, Some(Action::Wake { machine: "mac-mini".into(), session: "work".into() }));
    let to_agent: Vec<(&str, Option<u32>, &Who, &Who)> = board.messages.iter().map(|m| (m.text.as_str(), m.task, &m.from, &m.to)).collect();
    assert_eq!(to_agent, [("ISO (Recommended)", Some(1), &Who::You, &Who::Agent("mac-mini/work".into()))]);
    // The other device, a moment later.
    let Reply::Error { error } = change(&mut board, you(), "ipad", 1, done("Locale")) else { panic!() };
    assert_eq!(error, "#1 is answered already");
    assert_eq!(board.messages.len(), 1, "one answer");

    // Dropped by its agent: nobody waits for a tap.
    assert!(matches!(
        change(&mut board, agent("work", "app"), "mac-mini", 2, Change::Drop { note: "found it".into() }),
        Reply::Changed { .. }
    ));
    let Reply::Error { error } = change(&mut board, you(), "phone", 2, done("A")) else { panic!() };
    assert!(error.contains("dropped"), "{error}");

    // A done with no words, or the agent's own: no message.
    ask(&mut board, agent("work", "app"), Some("you"), "", &["A", "B"]);
    assert!(matches!(change(&mut board, you(), "phone", 3, done("")), Reply::Changed { .. }));
    ask(&mut board, agent("work", "app"), Some("you"), "", &["A", "B"]);
    assert!(matches!(change(&mut board, agent("work", "app"), "mac-mini", 4, done("B")), Reply::Changed { .. }));
    assert_eq!(board.messages.len(), 1);
    // A task without choices is done as ever, also twice by the owner's word.
    add(&mut board, agent("work", "app"), "mac-mini", "Log in", Some("you"));
    assert!(matches!(change(&mut board, you(), "phone", 5, done("ok")), Reply::Changed { .. }));
    let Reply::Error { error } = change(&mut board, you(), "phone", 5, done("ok")) else { panic!() };
    assert_eq!((error.as_str(), board.messages.len()), ("#5 is already done", 1));
}

#[test]
fn an_agent_says_what_it_asks_until_its_next_state() {
    let mut board = Board::default();
    let report = |board: &mut Board, state: &str, about: &str| {
        let op = Op::Seen { state: state.into(), about: about.into(), messages: false };
        board.apply(Ask { by: agent("work", ""), op }, "mac-mini", 100);
        board.agents["mac-mini/work"].about.clone()
    };
    assert_eq!(report(&mut board, "needs-you", "Bash: git push"), "Bash: git push");
    board.apply(Ask { by: agent("work", ""), op: Op::Overview }, "mac-mini", 101);
    assert_eq!(board.agents["mac-mini/work"].about, "Bash: git push", "a command of it changes nothing");
    assert_eq!(report(&mut board, "needs-you", ""), "", "another prompt, with no words");
    assert_eq!(report(&mut board, "failed", &"é".repeat(MAX_ABOUT + 5)).chars().count(), MAX_ABOUT);
    assert_eq!(report(&mut board, "working", ""), "");
    // An etd before this field.
    let old: Op = serde_json::from_str(r#"{"op":"seen","state":"needs-you"}"#).unwrap();
    assert_eq!(old, Op::Seen { state: "needs-you".into(), about: String::new(), messages: false });
}

#[test]
fn live_activities_follow_the_agents() {
    let mut board = Board::default();
    let report = |board: &mut Board, state: &str, now: u64| {
        board.apply(
            Ask { by: agent("task-21", "etd"), op: Op::Seen { state: state.into(), about: String::new(), messages: false } },
            "trigkey",
            now,
        );
    };
    let events =
        |board: &mut Board, now: u64| board.live_events(now).into_iter().map(|e| (e.event, e.state, e.task, e.since)).collect::<Vec<_>>();
    let ev = |event, state: &str, task: &str, since| (event, state.to_string(), task.to_string(), since);
    report(&mut board, "idle", 100);
    assert_eq!(events(&mut board, 100), [], "a new idle agent: no activity");
    report(&mut board, "working", 110);
    let started = board.live_events(110);
    assert_eq!(started.len(), 1);
    assert_eq!(
        (started[0].agent.as_str(), started[0].parts(), started[0].project.as_str()),
        ("trigkey/task-21", ("trigkey", "task-21"), "etd")
    );
    assert_eq!((started[0].event, started[0].state.as_str()), ("start", "working"));
    assert_eq!(events(&mut board, 120), [], "nothing changed");
    add(&mut board, you(), "trigkey", "Live Activities", None);
    change(&mut board, agent("task-21", "etd"), "trigkey", 1, Change::Claim);
    assert_eq!(events(&mut board, 200), [ev("update", "working", "#1 Live Activities", 110)], "a new task, the same state");
    report(&mut board, "done", 300);
    assert_eq!(events(&mut board, 300), [ev("update", "done", "#1 Live Activities", 300)]);
    assert_eq!(events(&mut board, 300 + LIVE_DONE - 1), [], "done for a while: it stays");
    report(&mut board, "working", 400);
    assert_eq!(events(&mut board, 400), [ev("update", "working", "#1 Live Activities", 400)], "the same activity");
    report(&mut board, "done", 500);
    events(&mut board, 500);
    assert_eq!(events(&mut board, 500 + LIVE_DONE), [ev("end", "done", "#1 Live Activities", 500)], "done for 30 minutes");
    assert!(board.live.is_empty());
    report(&mut board, "needs-you", 3000);
    assert_eq!(events(&mut board, 3000), [ev("start", "needs-you", "#1 Live Activities", 3000)]);
    assert_eq!(
        events(&mut board, 3000 + LIVE_MAX),
        [ev("start", "needs-you", "#1 Live Activities", 3000 + LIVE_MAX)],
        "iOS ended the old one after 8 h"
    );
    report(&mut board, GONE, 40000);
    assert_eq!(events(&mut board, 40000), [ev("end", GONE, "#1 Live Activities", 40000)], "SessionEnd ends it at once");
    assert_eq!(events(&mut board, 40001), []);
}

#[test]
fn old_and_gone_agents_leave_the_record() {
    let mut board = Board::default();
    let report = |board: &mut Board, session: &str, state: &str, now: u64| {
        board.apply(
            Ask { by: agent(session, ""), op: Op::Seen { state: state.into(), about: String::new(), messages: false } },
            "trigkey",
            now,
        );
    };
    report(&mut board, "old", "idle", 100);
    report(&mut board, "ended", "working", 100);
    board.live_events(100);
    report(&mut board, "ended", GONE, 200);
    board.live_events(200);
    report(&mut board, "busy", "working", 300);
    let names = |board: &Board| board.agents.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&board), ["trigkey/busy", "trigkey/ended", "trigkey/old"], "a gone agent stays a day: wake still says why");
    // The owner asks a day later: the gone agent leaves the record.
    board.apply(Ask { by: you(), op: Op::Overview }, "trigkey", 200 + AGENT_FRESH);
    assert_eq!(names(&board), ["trigkey/busy", "trigkey/old"]);
    // A week: the old one leaves; one with a Live Activity loses it too.
    board.live.insert("trigkey/busy".into(), Live { started: 300, state: "working".into(), task: String::new(), since: 300 });
    let out = board.apply(Ask { by: you(), op: Op::Overview }, "trigkey", 300 + AGENT_KEEP);
    assert!(out.changed, "pruned: save");
    assert!(board.agents.is_empty() && board.live.is_empty());
    assert!(
        !board.apply(Ask { by: you(), op: Op::Overview }, "trigkey", 300 + AGENT_KEEP).changed,
        "nothing to prune: a read stays a read"
    );
    // A pruned agent that comes back is new.
    report(&mut board, "old", "working", 400 + AGENT_KEEP);
    assert_eq!(names(&board), ["trigkey/old"]);
}

#[test]
fn a_gone_agent_leaves_the_overview_until_it_comes_back() {
    let mut board = Board::default();
    let names = |board: &mut Board| {
        let Reply::Overview { agents, .. } = board.apply(Ask { by: you(), op: Op::Overview }, "trigkey", 120).reply else { panic!() };
        agents.into_iter().map(|a| a.agent.name).collect::<Vec<_>>()
    };
    let report = |board: &mut Board, session: &str, state: &str| {
        board.apply(
            Ask { by: agent(session, ""), op: Op::Seen { state: state.into(), about: String::new(), messages: false } },
            "trigkey",
            100,
        );
    };
    report(&mut board, "claude-1234abcd", "idle");
    report(&mut board, "task-7", "working");
    assert_eq!(names(&mut board), ["trigkey/claude-1234abcd", "trigkey/task-7"]);
    report(&mut board, "claude-1234abcd", GONE);
    assert_eq!(names(&mut board), ["trigkey/task-7"], "SessionEnd hides it at once, not after a day");
    assert_eq!(board.resolve("trigkey".parse().unwrap(), &Who::You, 120), Ok("trigkey/task-7".parse().unwrap()));
    // A resumed session: any request brings it back, its state unknown
    // until its next hook.
    let by =
        Caller::Agent { session: "claude-1234abcd".into(), claude_session: String::new(), project: String::new(), cwd: "/home/e".into() };
    board.apply(Ask { by, op: Op::Inbox { peek: true } }, "trigkey", 110);
    assert_eq!(board.agents["trigkey/claude-1234abcd"].state, "");
    assert_eq!(names(&mut board), ["trigkey/claude-1234abcd", "trigkey/task-7"]);
}
/// Agents list tasks and send hooks all day: only what they change is saved.
#[test]
fn an_agent_that_only_looks_changes_nothing() {
    let mut board = Board::default();
    let seen = |state: &str| Op::Seen { state: state.into(), about: String::new(), messages: false };
    let ask = |board: &mut Board, op: Op, now: u64| board.apply(Ask { by: agent("a", "etd"), op }, "trigkey", now).changed;
    assert!(ask(&mut board, Op::Overview, 100), "a new agent");
    assert!(ask(&mut board, seen("working"), 101));
    for (now, op) in [(102, Op::Overview), (103, seen("working")), (104, Op::Inbox { peek: false }), (200, Op::Show { id: 9 })] {
        assert!(!ask(&mut board, op, now), "at {now}");
        assert_eq!(board.agents["trigkey/a"].seen, now, "but it was seen");
    }
    assert!(ask(&mut board, seen("done"), 201));
    assert!(ask(&mut board, seen(GONE), 202) && ask(&mut board, seen("idle"), 203), "it ended, and is back");
}

/// 2000 messages are kept. The oldest go first, but never one that waits
/// to be read while others are read already.
#[test]
fn a_full_board_forgets_the_messages_that_were_read() {
    let mut board = Board::default();
    let tell = |board: &mut Board, to: &str, text: &str, read: Option<u64>| {
        let to = Who::Agent(to.into());
        let from = Who::You;
        board.message(Message { id: 0, from, to, task: None, text: text.into(), at: 100, read, shell: String::new() })
    };
    board.apply(Ask { by: agent("a", "etd"), op: Op::Overview }, "trigkey", 100);
    tell(&mut board, "trigkey/a", "wait for me", None);
    tell(&mut board, "trigkey/none", "nobody reads this", None);
    for n in 0..MAX_MESSAGES + 100 {
        tell(&mut board, "trigkey/a", &n.to_string(), Some(100));
    }
    assert_eq!(board.messages.len(), MAX_MESSAGES);
    assert_eq!((board.messages[0].text.as_str(), board.messages[1].text.as_str()), ("wait for me", "nobody reads this"));
    assert_eq!(board.messages[2].text, "102", "the oldest that were read went");
    // None is read: first those for an agent that is not known any more.
    for n in 0..MAX_MESSAGES - 1 {
        tell(&mut board, "trigkey/a", &format!("new {n}"), None);
    }
    assert_eq!((board.messages.len(), board.messages[0].text.as_str()), (MAX_MESSAGES, "wait for me"));
    assert!(board.messages.iter().all(|m| m.text != "nobody reads this"));
    tell(&mut board, "trigkey/a", "the last", None);
    assert_eq!(board.messages[0].text, "new 0", "then the oldest");
    assert!(board.messages.windows(2).all(|m| m[0].id < m[1].id));
}

#[test]
fn what_a_request_brings_has_its_limits() {
    let mut board = Board::default();
    let refused = |board: &mut Board, by: Caller, op: Op| {
        let before = board.clone();
        let out = board.apply(Ask { by, op }, "trigkey", 100);
        matches!(out.reply, Reply::Error { .. }) && !out.changed && *board == before
    };
    let long = "x".repeat(5000);
    for by in [
        Caller::Agent { session: long.clone(), claude_session: String::new(), project: String::new(), cwd: String::new() },
        Caller::Agent { session: "a".into(), claude_session: long.clone(), project: String::new(), cwd: String::new() },
        Caller::Agent { session: "a".into(), claude_session: String::new(), project: long.clone(), cwd: String::new() },
        Caller::Agent { session: "a".into(), claude_session: String::new(), project: String::new(), cwd: long.clone() },
        Caller::Agent { session: "a\nb".into(), claude_session: String::new(), project: String::new(), cwd: String::new() },
    ] {
        assert!(refused(&mut board, by, Op::Overview));
    }
    let task = |refs: Vec<String>, after: Vec<u32>, needs: Vec<String>| NewTask {
        title: "T".into(),
        body: String::new(),
        project: None,
        for_: None,
        after,
        refs,
        needs,
        anyway: true,
        choices: vec![],
        questions: vec![],
    };
    assert!(matches!(
        board.apply(Ask { by: you(), op: Op::Add { task: task(vec![], vec![], vec![]) } }, "trigkey", 100).reply,
        Reply::Added { .. }
    ));
    for task in [
        task(vec!["r".into(); 101], vec![], vec![]),
        task(vec![long.clone()], vec![], vec![]),
        task(vec![], vec![1; 101], vec![]),
        task(vec![], vec![], vec!["xcode".into(); 101]),
    ] {
        assert!(refused(&mut board, you(), Op::Add { task }));
    }
    assert!(refused(&mut board, you(), Op::Change { id: 1, change: Change::Done { note: "x".repeat(MAX_TEXT + 1), delivery: None } }));
    assert!(refused(&mut board, you(), Op::Change { id: 1, change: Change::Drop { note: "x".repeat(MAX_TEXT + 1) } }));

    // etd's own reports: cut, so the rest of them still comes.
    let names = (0..3000).map(|n| (format!("r{n:04}"), "github.com/o/r".to_string())).chain([(long.clone(), "x".into())]).collect();
    board.apply(Ask { by: you(), op: Op::ReposHere { home: "/home/o".into(), names } }, "trigkey", 100);
    assert_eq!(board.repos["trigkey"].checkouts.len(), 1000);
    // Locks: many names, and a long line.
    let lock = |name: String, token: String| Op::Lock { name, token, label: String::new(), keep: false };
    for n in 0..500 {
        board.apply(Ask { by: you(), op: lock(format!("l{n}"), "t".into()) }, "trigkey", 100);
        board.apply(Ask { by: you(), op: lock("l0".into(), format!("t{n}")) }, "trigkey", 100);
    }
    assert_eq!((board.locks.len(), board.locks["trigkey/l0"].waiting.len()), (200, 100));
    // Agents: those that ended leave first.
    for n in 0..1500 {
        let state = if n < 600 { GONE } else { "working" };
        board.apply(
            Ask { by: agent(&format!("s{n}"), ""), op: Op::Seen { state: state.into(), about: String::new(), messages: false } },
            "trigkey",
            100 + n,
        );
    }
    assert!(board.agents.len() == 1000 && board.agents.contains_key("trigkey/s600"), "{}", board.agents.len());
}

#[test]
fn a_standing_approval_that_ended_leaves_the_record() {
    let mut board = Board::default();
    let allow = Op::Allow { project: "etd".into(), for_: None, per_day: 1, until: Some(200), on: vec![] };
    board.apply(Ask { by: you(), op: allow }, "trigkey", 100);
    assert!(!board.apply(Ask { by: you(), op: Op::Overview }, "trigkey", 199).changed);
    assert_eq!(board.autopilot.approvals.len(), 1);
    assert!(board.apply(Ask { by: you(), op: Op::Overview }, "trigkey", 200).changed);
    assert!(board.autopilot.approvals.is_empty());
}

/// What one device had on the screen is seen on all (Board #416).
#[test]
fn the_newest_opened_time_of_any_device_counts() {
    let mut board = Board::default();
    let you = || Caller::You { project: String::new() };
    let now = 1_000_000;
    let mut open = |json: &str, app: bool, by: Caller, now: u64| {
        // As the app writes it.
        let op: Op = serde_json::from_str(&format!(r#"{{"op":"opened","sessions":{json}}}"#)).unwrap();
        let out = board.request(Ask { by, op }, "hub", app, now);
        (out.reply, out.changed, board.opened.clone())
    };
    let times = |all: &[(&str, u64)]| all.iter().map(|(name, at)| (name.to_string(), *at)).collect::<BTreeMap<_, _>>();

    assert_eq!(
        open(r#"{"hub/a":999990,"mac/b":999980}"#, true, you(), now),
        (Reply::Ok, true, times(&[("hub/a", 999_990), ("mac/b", 999_980)]))
    );
    // Older or the same: nothing to save. A clock that is ahead: now.
    let (reply, changed, _) = open(r#"{"hub/a":999980,"mac/b":999980}"#, true, you(), now);
    assert_eq!((reply, changed), (Reply::Ok, false));
    let (_, changed, all) = open(r#"{"hub/a":2000000,"no name":999999,"hub/c d":999999,"hub/old":5}"#, true, you(), now + 1);
    assert_eq!((changed, all), (true, times(&[("hub/a", now + 1), ("mac/b", 999_980)])));

    // An agent does not hide its question, as itself or as a shell.
    for by in [agent("a", "etd"), you()] {
        let (reply, _, all) = open(r#"{"mac/b":1000001}"#, false, by, now + 1);
        assert!(matches!(reply, Reply::Error { .. }), "{reply:?}");
        assert_eq!(all["mac/b"], 999_980);
    }
    let many = (0..=MAX_LIST).map(|i| format!(r#""hub/s{i}":1000000"#)).collect::<Vec<_>>().join(",");
    assert!(matches!(open(&format!("{{{many}}}"), true, you(), now + 1).0, Reply::Error { .. }));

    let mut overview = |by, now| match board.request(Ask { by, op: Op::Overview }, "hub", true, now).reply {
        Reply::Overview { opened, .. } => opened,
        other => panic!("{other:?}"),
    };
    assert_eq!(overview(you(), now + 2), Some(times(&[("hub/a", now + 1), ("mac/b", 999_980)])));
    assert_eq!(overview(agent("a", "etd"), now + 2), None);
    // Old ones go, with the request after which they are old.
    overview(you(), now + 1 + OPENED_KEEP);
    assert_eq!(overview(you(), now + 1 + OPENED_KEEP), Some(times(&[])));
}

/// Where the owner read up to in a project is the same on every device
/// (Board #351).
#[test]
fn the_newest_read_position_of_any_device_counts() {
    let mut board = Board::default();
    let you = || Caller::You { project: String::new() };
    let now = 1_000_000;
    let mut read = |json: &str, app: bool, by: Caller, now: u64| {
        // As the app writes it.
        let op: Op = serde_json::from_str(&format!(r#"{{"op":"read","projects":{json}}}"#)).unwrap();
        let out = board.request(Ask { by, op }, "hub", app, now);
        (out.reply, out.changed, board.read.clone())
    };
    let times = |all: &[(&str, u64)]| all.iter().map(|(name, at)| (name.to_string(), *at)).collect::<BTreeMap<_, _>>();

    assert_eq!(read(r#"{"etd":999990,"":999980}"#, true, you(), now), (Reply::Ok, true, times(&[("etd", 999_990), ("", 999_980)])));
    // An older position from a device that was away moves nothing back.
    let (reply, changed, _) = read(r#"{"etd":999000,"":999980}"#, true, you(), now);
    assert_eq!((reply, changed), (Reply::Ok, false));
    // A clock that is ahead: now. A name no task could have is left out.
    let (_, changed, all) = read(r#"{"etd":2000000,"a/b":999999,"..":999999,"et-ios":999999}"#, true, you(), now + 1);
    assert_eq!((changed, all), (true, times(&[("etd", now + 1), ("", 999_980), ("et-ios", 999_999)])));

    // An agent does not mark its own work read, as itself or as a shell.
    for by in [agent("a", "etd"), you()] {
        let (reply, _, all) = read(r#"{"et-ios":1000001}"#, false, by, now + 1);
        assert!(matches!(reply, Reply::Error { .. }), "{reply:?}");
        assert_eq!(all["et-ios"], 999_999);
    }
    let many = (0..=MAX_LIST).map(|i| format!(r#""p{i}":1000000"#)).collect::<Vec<_>>().join(",");
    assert!(matches!(read(&format!("{{{many}}}"), true, you(), now + 1).0, Reply::Error { .. }));

    let mut overview = |by, now| match board.request(Ask { by, op: Op::Overview }, "hub", true, now).reply {
        Reply::Overview { read, .. } => read,
        other => panic!("{other:?}"),
    };
    assert_eq!(overview(you(), now + 2), Some(times(&[("etd", now + 1), ("", 999_980), ("et-ios", 999_999)])));
    assert_eq!(overview(agent("a", "etd"), now + 2), None);
    // A year later they go, with the request after which they are old.
    overview(you(), 999_980 + READ_KEEP);
    assert_eq!(overview(you(), 999_980 + READ_KEEP), Some(times(&[("etd", now + 1), ("et-ios", 999_999)])));
}

/// What an agent says of its work (Board #405).
fn said(source: &str) -> Option<Box<Delivery>> {
    let skipped = vec![Said { name: "iPad".into(), text: "no simulator".into() }];
    Some(Box::new(Delivery { source: source.into(), summary: "Faster.".into(), skipped, ..Default::default() }))
}

/// A task of `trigkey/a`, done with nothing on record yet.
fn doing() -> Board {
    let mut board = Board::default();
    add(&mut board, you(), "trigkey", "Make it faster", Some("anyone"));
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Claim);
    board
}

/// The delivery is on record when the task closes, with who and where from
/// the request and not from its text; an owner's Accept is on record too, and
/// a `done` is none, whoever says it.
#[test]
fn a_delivery_stays_on_record_and_only_accept_is_accepted() {
    let (one, two) = ("a".repeat(40), "b".repeat(40));
    let deliver = |delivery| Change::Deliver { note: "Faster.".into(), tip: String::new(), delivery };
    let mut board = doing();
    let mut claims = said(&one);
    if let Some(d) = claims.as_mut() {
        (d.by, d.machine, d.at) = ("you".into(), "elsewhere".into(), 1);
    }
    change(&mut board, agent("a", "etd"), "trigkey", 1, deliver(claims));
    let kept = board.tasks[0].delivery.clone().unwrap();
    assert_eq!((kept.by.as_str(), kept.machine.as_str(), kept.source.as_str()), ("trigkey/a", "trigkey", one.as_str()));
    assert!(kept.at > 1, "the Board's clock");
    assert_eq!(kept.skipped[0].name, "iPad");
    assert_eq!(board.tasks[0].accepted, None, "delivered is not accepted");

    // The owner closes it without Accept: not accepted, and what the agent said stays.
    let mut closed = board.clone();
    change(&mut closed, you(), "trigkey", 1, Change::Done { note: String::new(), delivery: None });
    assert_eq!((closed.tasks[0].status.word(), closed.tasks[0].accepted.is_none()), ("done", true));
    assert_eq!(closed.tasks[0].delivery.as_ref(), Some(&kept));

    // Accept: on record with the commit; opened again, it is no more.
    change(&mut board, you(), "trigkey", 1, Change::Accept { tip: String::new() });
    assert_eq!(board.tasks[0].accepted.as_ref().map(|a| a.tip.as_str()), Some(one.as_str()));
    change(&mut board, you(), "trigkey", 1, Change::Reopen);
    assert_eq!((board.tasks[0].accepted.is_none(), board.tasks[0].delivery.is_some()), (true, true));

    // The next round by an etd that sends only text: the old commit is not this round's.
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Claim);
    change(&mut board, agent("a", "etd"), "trigkey", 1, deliver(None));
    assert_eq!(board.tasks[0].delivery, None);
    assert!(matches!(&board.tasks[0].status, Status::Review { delivery, .. } if delivery == "Faster."));

    // An agent's own `done`: on record, not accepted.
    let mut board = doing();
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Done { note: "on main".into(), delivery: said(&two) });
    let task = &board.tasks[0];
    assert_eq!((task.status.word(), task.accepted.is_none()), ("done", true));
    assert_eq!(task.delivery.as_ref().unwrap().source, two);

    // What cannot be a commit goes nowhere, and changes nothing.
    let mut board = doing();
    let reply = change(&mut board, agent("a", "etd"), "trigkey", 1, deliver(said("HEAD; rm -rf ~")));
    assert!(matches!(&reply, Reply::Error { error } if error.contains("not a commit hash")), "{reply:?}");
    assert_eq!(board.tasks[0].status.word(), "doing");
}

/// Where `changes` looks: the branch while an agent has it, else the commit
/// accepted, else the one delivered; a text alone names none.
#[test]
fn changes_looks_at_the_branch_and_then_at_the_commit() {
    let (source, merged) = ("a".repeat(40), "b".repeat(40));
    let look = |board: &mut Board| board.apply(Ask { by: you(), op: Op::Changes { id: 1, since: String::new() } }, "hub", 300);
    let place = |out: Outcome| match out.action {
        Some(Action::Changes { known, commit, .. }) => (known.machine.clone(), known.delivered.clone(), commit),
        _ => panic!("{:?}", out.reply),
    };
    let error = |out: Outcome| match out.reply {
        Reply::Error { error } => error,
        other => panic!("{other:?}"),
    };
    let mut board = doing();
    board.tasks[0].branch = "task-1".into();
    let deliver = Change::Deliver { note: "x".into(), tip: source.clone(), delivery: said(&source) };
    change(&mut board, agent("a", "etd"), "trigkey", 1, deliver);
    assert_eq!(place(look(&mut board)), ("trigkey".into(), source.clone(), String::new()), "the branch, which can move");
    board.accept_merged(you(), "hub", 1, ("accepted".into(), merged.clone()), 250);
    let out = look(&mut board);
    let Some(Action::Changes { known, .. }) = &out.action else { panic!() };
    assert_eq!(known.stages.as_ref().unwrap().accepted.as_ref().map(|a| a.at), Some(250));
    assert_eq!(place(out), ("trigkey".into(), source.clone(), merged), "the branch is gone: what was merged");

    // On main.
    let mut board = doing();
    assert!(error(look(&mut board)).contains("no delivery names its commit"));
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Done { note: "x".into(), delivery: said(&source) });
    assert_eq!(place(look(&mut board)), ("trigkey".into(), source.clone(), source));
    let mut board = doing();
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Done { note: "x".into(), delivery: None });
    assert_eq!(error(look(&mut board)), "#1 has no branch: its work goes to main, and no delivery names its commit");
}

/// A delivery's pictures (Board #449): on record without their bytes, in its
/// text for an older app, each fetched by hash with `shot` until some days
/// after the task closed; a Revise's new delivery has only its own.
#[test]
fn a_deliverys_pictures_are_on_record_and_fetched_by_hash() {
    use crate::evidence::{Shot, SHOTS_KEPT};
    let shot = |name: &str, hash: char| Shot {
        name: name.into(),
        caption: "iPhone 17 Pro, dark".into(),
        kind: "png".into(),
        hash: hash.to_string().repeat(64),
        bytes: 10,
        data: "aGVsbG8=".into(),
        ..Default::default()
    };
    let with = |shots: Vec<Shot>| Some(Box::new(Delivery { summary: "New look.".into(), shots, ..Default::default() }));
    let deliver = |shots| Change::Deliver { note: "x".into(), tip: String::new(), delivery: with(shots) };
    let look = |board: &mut Board, hash: char, now: u64| {
        let out = board.apply(Ask { by: you(), op: Op::Shot { id: 1, hash: hash.to_string().repeat(64) } }, "hub", now);
        match (out.action, out.reply) {
            (Some(Action::Shot { hash, kind }), _) => Ok((hash, kind)),
            (_, Reply::Error { error }) => Err(error),
            (_, other) => panic!("{other:?}"),
        }
    };
    let mut board = doing();
    change(&mut board, agent("a", "etd"), "trigkey", 1, deliver(vec![shot("before.png", 'a'), shot("after.png", 'b')]));
    let kept = board.tasks[0].delivery.clone().unwrap();
    assert!(kept.shots.iter().all(|s| s.data.is_empty()), "never the bytes");
    assert!(kept.text().ends_with("Picture: before.png (iPhone 17 Pro, dark)\nPicture: after.png (iPhone 17 Pro, dark)"));
    assert_eq!(look(&mut board, 'b', 300), Ok(("b".repeat(64), "png".into())));
    assert_eq!(look(&mut board, 'c', 300), Err("#1's delivery has no such picture".into()));

    // Revised, then delivered with new pictures: only those.
    change(&mut board, you(), "trigkey", 1, Change::Revise { text: "Bigger.".into(), tip: String::new() });
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Claim);
    change(&mut board, agent("a", "etd"), "trigkey", 1, deliver(vec![shot("after.png", 'c')]));
    assert!(look(&mut board, 'a', 300).is_err());
    assert!(look(&mut board, 'c', 300).is_ok());

    // Closed: some days more.
    change(&mut board, you(), "trigkey", 1, Change::Accept { tip: String::new() });
    board.tasks[0].status = Status::Done { at: 300 };
    assert!(look(&mut board, 'c', 300 + SHOTS_KEPT).is_ok());
    assert!(look(&mut board, 'c', 301 + SHOTS_KEPT).unwrap_err().contains("deleted 14 days after"));

    // Too many, too large, or not a picture: nothing changes.
    let mut board = doing();
    for (shots, says) in [
        ((0..7).map(|_| shot("a.png", 'a')).collect::<Vec<_>>(), "at most 6 pictures"),
        (vec![Shot { bytes: 2 * 1024 * 1024, ..shot("a.png", 'a') }], "1 byte to 1 MB"),
        (vec![Shot { kind: "gif".into(), ..shot("a.gif", 'a') }], "a PNG or a JPEG"),
        (vec![Shot { hash: "../../board.json".into(), ..shot("a.png", 'a') }], "not a SHA-256 hash"),
    ] {
        let reply = change(&mut board, agent("a", "etd"), "trigkey", 1, deliver(shots));
        assert!(matches!(&reply, Reply::Error { error } if error.contains(says)), "{says}: {reply:?}");
        assert_eq!(board.tasks[0].status.word(), "doing");
    }
}

/// A task that waits for a date (Board #450): out of the lists and counts
/// until then, then open again on top with one push, also when the Board's
/// machine was off that day; an agent dates only a task it holds.
#[test]
fn a_later_task_comes_back_on_its_day_with_one_push() {
    const DAY: u64 = 86400;
    let at = |board: &mut Board, by: Caller, id: u32, change: Change, now: u64| {
        board.apply(Ask { by, op: Op::Change { id, change } }, "hub", now)
    };
    let later = |until: u64| Change::Later { why: "after the trip".into(), until };
    let overview = |board: &Board| match board.clone().apply(Ask { by: you(), op: Op::Overview }, "hub", 300).reply {
        Reply::Overview { for_you, open, later, .. } => {
            (for_you.iter().map(|t| t.id).collect::<Vec<_>>(), open, later.iter().map(|t| t.id).collect::<Vec<_>>())
        }
        other => panic!("{other:?}"),
    };
    let mut board = Board::default();
    add(&mut board, agent("a", "etd"), "trigkey", "Renew the certificate", Some("you"));
    add(&mut board, agent("a", "etd"), "trigkey", "Log in to the store", Some("you"));
    let until = 10 * DAY;
    let out = at(&mut board, you(), 1, later(until), 300);
    assert!(matches!(&out.reply, Reply::Changed { task } if task.waits_until() == Some(until)), "{:?}", out.reply);
    assert!(matches!(&board.tasks[0].status, Status::Blocked { why } if why == "after the trip"));
    assert_eq!(overview(&board), (vec![2], 1, vec![1]), "out of For you and the count, in later");
    let listed = |board: &Board, all| match board
        .clone()
        .apply(Ask { by: you(), op: Op::List { all, for_: None, project: None } }, "hub", 300)
        .reply
    {
        Reply::Tasks { tasks } => tasks.iter().map(|t| t.id).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!((listed(&board, false), listed(&board, true)), (vec![2], vec![2, 1]));

    // Not before its time; then once, on top, with one push.
    assert_eq!(board.come_back(until - 1), (vec![], false));
    // The Board's machine was off that day: the first round after.
    let (pushes, came) = board.come_back(until + 3 * DAY);
    assert!(came);
    assert_eq!(pushes, vec![Push::new(&Who::You, "#1 is back: Renew the certificate (after the trip)".into(), Some(1))]);
    assert_eq!((board.tasks[0].status.word(), board.tasks[0].later, board.tasks[0].back), ("open", 0, until + 3 * DAY));
    assert_eq!(board.come_back(until + 4 * DAY), (vec![], false), "one push, not one each round");
    assert_eq!(overview(&board), (vec![1, 2], 2, vec![]), "first in For you");
    at(&mut board, you(), 1, Change::Note { text: "seen".into() }, until + 4 * DAY);
    assert_eq!(board.tasks[0].back, 0, "its next change ends its place on top");

    // Now: the owner's reopen ends the wait.
    at(&mut board, you(), 2, later(until + 20 * DAY), until + 4 * DAY);
    at(&mut board, you(), 2, Change::Reopen, until + 4 * DAY);
    assert_eq!((board.tasks[1].status.word(), board.tasks[1].later), ("open", 0));
    // A block without a date replaces one with a date.
    at(&mut board, you(), 2, later(until + 20 * DAY), until + 4 * DAY);
    at(&mut board, you(), 2, Change::Block { why: "for good".into() }, until + 4 * DAY);
    assert_eq!(board.tasks[1].waits_until(), None);
    assert_eq!(board.come_back(until + 30 * DAY), (vec![], false));

    // A date that is past, or too far.
    for (until, says) in [(until, "is past"), (until + 4 * DAY + 6 * 366 * DAY, "more than 5 years")] {
        let out = at(&mut board, you(), 1, later(until), until.min(10 * DAY) + 4 * DAY);
        assert!(matches!(&out.reply, Reply::Error { error } if error.contains(says)), "{says}: {:?}", out.reply);
    }
}

/// An agent dates only the task it holds: never one that is open for
/// anyone, nor one that the owner blocked. A task for anyone comes back
/// with no push.
#[test]
fn an_agent_dates_only_a_task_it_holds() {
    let mut board = doing();
    add(&mut board, you(), "trigkey", "Ask the owner", Some("anyone"));
    let later = Change::Later { why: String::new(), until: 1000 };
    let reply = change(&mut board, agent("b", "etd"), "trigkey", 1, later.clone());
    assert!(matches!(&reply, Reply::Error { error } if error.contains("only on a task it holds")), "{reply:?}");
    let reply = change(&mut board, agent("a", "etd"), "trigkey", 2, later.clone());
    assert!(matches!(&reply, Reply::Error { error } if error.contains("only on a task it holds")), "{reply:?}");
    change(&mut board, you(), "trigkey", 2, Change::Block { why: "not now".into() });
    let reply = change(&mut board, agent("a", "etd"), "trigkey", 2, later.clone());
    assert!(matches!(&reply, Reply::Error { error } if error.contains("only on a task it holds")), "{reply:?}");
    let reply = change(&mut board, agent("a", "etd"), "trigkey", 1, later);
    assert!(matches!(&reply, Reply::Changed { task } if task.waits_until() == Some(1000) && task.status.word() == "blocked"), "{reply:?}");
    assert!(board.tasks[0].notes.last().unwrap().text.starts_with("later, until 1970-01-01 00:16 UTC: later"));
    let (pushes, came) = board.come_back(1000);
    assert!(came && pushes.is_empty(), "for anyone: no push");
}

/// Board #477: a date would take a delivery out of review, and bring it back
/// open: no Accept, and Autopilot would do the work again.
#[test]
fn a_delivery_that_waits_for_review_takes_no_date() {
    let mut board = doing();
    change(&mut board, you(), "trigkey", 1, Change::Auto { on: true });
    change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Deliver { note: "Faster.".into(), tip: String::new(), delivery: None });
    let before = board.tasks[0].clone();
    let reply = change(&mut board, you(), "trigkey", 1, Change::Later { why: "no time today".into(), until: 1000 });
    assert!(matches!(&reply, Reply::Error { error } if error.contains("waits for your review")), "{reply:?}");
    assert_eq!(board.tasks[0], before);
    assert_eq!(board.come_back(1000), (vec![], false));
    let reply = change(&mut board, you(), "trigkey", 1, Change::Accept { tip: String::new() });
    assert!(matches!(&reply, Reply::Changed { task } if task.status.word() == "done"), "{reply:?}");
}

/// Old peers (Board #405). An older Board or app reads what a new one sends,
/// and the text it shows has every gap; a new one reads what an old one sends.
#[test]
fn an_older_peer_gets_the_delivery_as_text() {
    /// `Change::Deliver` and `Task` as etd 0.0.52 has them.
    #[derive(serde::Deserialize)]
    #[serde(tag = "do", rename_all = "snake_case")]
    enum OldChange {
        Deliver { note: String },
    }
    #[derive(serde::Deserialize)]
    struct OldTask {
        id: u32,
        status: Status,
    }
    let delivery = said(&"a".repeat(40)).unwrap();
    let deliver = Change::Deliver { note: delivery.text(), tip: String::new(), delivery: Some(delivery) };
    let OldChange::Deliver { note } = serde_json::from_str(&serde_json::to_string(&deliver).unwrap()).unwrap();
    assert_eq!(note, "Faster.\nCommit: aaaaaaa\nSkipped: iPad: no simulator");
    let mut board = doing();
    change(&mut board, agent("a", "etd"), "trigkey", 1, deliver);
    let old: OldTask = serde_json::from_str(&serde_json::to_string(&board.tasks[0]).unwrap()).unwrap();
    assert!(matches!(old.status, Status::Review { delivery, .. } if old.id == 1 && delivery.contains("Skipped: iPad")));

    let change: Change = serde_json::from_str(r#"{"do":"deliver","note":"Done in abc1234."}"#).unwrap();
    assert_eq!(change, Change::Deliver { note: "Done in abc1234.".into(), tip: String::new(), delivery: None });
    assert_eq!(serde_json::to_string(&change).unwrap(), r#"{"do":"deliver","note":"Done in abc1234."}"#, "and the same out");
    let change: Change = serde_json::from_str(r#"{"do":"done"}"#).unwrap();
    assert_eq!(change, Change::Done { note: String::new(), delivery: None });
    // An answer of an older etd: no stages, so the app shows its checks as before.
    let changes: crate::review::Changes = serde_json::from_str(r#"{"id":1,"usual":["cargo test"]}"#).unwrap();
    assert!(changes.stages.is_none() && changes.results.is_empty() && changes.usual == ["cargo test"]);
}

fn edit(board: &mut Board, by: Caller, machine: &str, edit: TaskEdit) -> Result<Task, String> {
    match board.apply(Ask { by, op: Op::Edit { id: 1, edit } }, machine, 300).reply {
        Reply::Changed { task } => Ok(task),
        Reply::Error { error } => Err(error),
        other => panic!("{other:?}"),
    }
}

fn titled(title: &str) -> TaskEdit {
    TaskEdit { title: Some(title.into()), ..Default::default() }
}

/// Board #480: an edit of a question keeps its choices as the last lines of
/// the text, once, for an app that does not know them.
#[test]
fn an_edit_of_a_question_keeps_the_lines_of_its_choices() {
    let one = (vec!["A".to_string(), "B".to_string()], vec![], "Choices:\n- A\n- B");
    let q = Question { text: "Which?".into(), choices: vec!["A".into(), "B".into()] };
    let several = (vec![], vec![q], "Questions:\n1. Which?\n   - A\n   - B");
    for (choices, questions, lines) in [one, several] {
        let mut board = Board::default();
        let task = NewTask {
            title: "Ask".into(),
            body: "Why.".into(),
            project: None,
            for_: Some(Who::You),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
            choices,
            questions,
        };
        board.apply(Ask { by: agent("a", "etd"), op: Op::Add { task } }, "hub", 100);
        assert_eq!(board.tasks[0].body, format!("Why.\n\n{lines}"));
        let mut to = |body: &str| {
            let edit = TaskEdit { body: Some(body.into()), ..Default::default() };
            board.apply(Ask { by: agent("a", "etd"), op: Op::Edit { id: 1, edit } }, "hub", 300);
            (board.tasks[0].body.clone(), board.tasks[0].notes.len())
        };
        assert_eq!(to("Better."), (format!("Better.\n\n{lines}"), 1));
        assert_eq!(to("Better."), (format!("Better.\n\n{lines}"), 1), "the same again: no change");
        assert_eq!(to(&format!("Best.\n\n{lines}")), (format!("Best.\n\n{lines}"), 2), "with its lines: not twice");
        assert_eq!(to(""), (lines.to_string(), 3));
    }
}

/// Board #319: what is named changes, by the rules of a new task; the rest,
/// and what is empty on purpose, is as it was asked.
#[test]
fn an_edit_changes_what_it_names() {
    let op: Op = serde_json::from_str(r#"{"op":"edit","id":1,"edit":{"title":"Fix it well","needs":["Xcode"," xcode"]}}"#).unwrap();
    let some = TaskEdit { needs: Some(vec!["Xcode".into(), " xcode".into()]), ..titled("Fix it well") };
    assert_eq!(op, Op::Edit { id: 1, edit: some.clone() });
    assert_eq!(serde_json::to_string(&Op::Edit { id: 2, edit: titled("x") }).unwrap(), r#"{"op":"edit","id":2,"edit":{"title":"x"}}"#);

    let mut board = Board::default();
    add(&mut board, you(), "hub", "Fix it", Some("anyone"));
    let task = edit(&mut board, you(), "hub", some).unwrap();
    assert_eq!((task.title.as_str(), task.needs.as_slice(), task.updated), ("Fix it well", &["xcode".to_string()][..], 300));
    assert_eq!(task.notes.last().unwrap().text, "edited: title (was \"Fix it\"), needs");
    let more = TaskEdit { body: Some(" how\n".into()), project: Some("etd".into()), refs: Some(vec!["a.rs".into()]), ..Default::default() };
    let task = edit(&mut board, you(), "hub", more.clone()).unwrap();
    assert_eq!((task.title.as_str(), task.body.as_str(), task.project.as_str(), task.refs.len()), ("Fix it well", "how", "etd", 1));
    assert_eq!(task.notes.last().unwrap().text, "edited: project (was none), refs, body");
    // The same again: nothing new, and no note.
    let out = board.apply(Ask { by: you(), op: Op::Edit { id: 1, edit: more } }, "hub", 400);
    assert!(!out.changed && board.tasks[0].notes.len() == 2 && board.tasks[0].updated == 300);
    let none = TaskEdit { body: Some(String::new()), refs: Some(vec![]), needs: Some(vec![]), ..Default::default() };
    let task = edit(&mut board, you(), "hub", none).unwrap();
    assert!(task.body.is_empty() && task.refs.is_empty() && task.needs.is_empty());

    let before = board.tasks.clone();
    let project = |p: &str| TaskEdit { project: Some(p.into()), ..Default::default() };
    for (wrong, says) in [
        (TaskEdit::default(), "what to change"),
        (titled(" "), "the title is empty"),
        (titled(&"x".repeat(MAX_TITLE + 1)), "longer than 200"),
        (project("../x"), "not a path"),
        (project("*"), "not a path"),
        (TaskEdit { body: Some("x".repeat(MAX_TEXT + 1)), ..titled("ok") }, "longer than 8000"),
        (TaskEdit { needs: Some(vec!["a fast one".into()]), ..titled("ok") }, "a fast one"),
    ] {
        let error = edit(&mut board, you(), "hub", wrong).unwrap_err();
        assert!(error.contains(says), "{error}");
    }
    assert_eq!(board.tasks, before, "one wrong part: nothing of it is made");
}

/// Board #319: an agent edits only what it added, and only while nobody else
/// has it and the owner has not said yes to it as it is.
#[test]
fn an_agent_edits_only_its_own_task() {
    let mut board = Board::default();
    add(&mut board, agent("a", "etd"), "hub", "Mine", None);
    assert!(edit(&mut board, agent("b", "etd"), "hub", titled("Theirs")).unwrap_err().contains("added by hub/a"));
    assert!(edit(&mut board, agent("a", "etd"), "laptop", titled("Theirs")).is_err(), "another machine's `a`");
    assert_eq!(edit(&mut board, agent("a", "etd"), "hub", titled("Mine, better")).unwrap().title, "Mine, better");
    change(&mut board, you(), "hub", 1, Change::Auto { on: true });
    assert!(edit(&mut board, agent("a", "etd"), "hub", titled("Something else")).unwrap_err().contains("marked #1 auto"));
    change(&mut board, you(), "hub", 1, Change::Auto { on: false });
    // Doing it itself it can; another agent's work it leaves alone, a delivery too.
    change(&mut board, agent("a", "etd"), "hub", 1, Change::Claim);
    edit(&mut board, agent("a", "etd"), "hub", titled("Mine, now")).unwrap();
    change(&mut board, agent("a", "etd"), "hub", 1, Change::Reopen);
    change(&mut board, agent("b", "etd"), "hub", 1, Change::Claim);
    assert!(edit(&mut board, agent("a", "etd"), "hub", titled("x")).unwrap_err().contains("being done by hub/b"));
    change(&mut board, agent("b", "etd"), "hub", 1, Change::Deliver { note: "abc".into(), tip: String::new(), delivery: None });
    assert!(edit(&mut board, agent("a", "etd"), "hub", titled("x")).unwrap_err().contains("review"));
    change(&mut board, you(), "hub", 1, Change::Accept { tip: String::new() });
    assert!(edit(&mut board, you(), "hub", titled("x")).unwrap_err().contains("reopen it first"));
    // The owner's task is the owner's.
    let mut board = Board::default();
    add(&mut board, you(), "hub", "Yours", Some("anyone"));
    change(&mut board, agent("a", "etd"), "hub", 1, Change::Claim);
    assert!(edit(&mut board, agent("a", "etd"), "hub", titled("Easier")).unwrap_err().contains("added by you"));
}

/// Board #319: the agent at work hears of the owner's edit; the project of a
/// task that has a checkout somewhere stays.
#[test]
fn an_edit_of_a_task_at_work_tells_its_agent() {
    let mut board = Board::default();
    add(&mut board, you(), "hub", "Fix it", Some("anyone"));
    change(&mut board, agent("a", "etd"), "hub", 1, Change::Claim);
    edit(&mut board, you(), "hub", TaskEdit { body: Some("also the docs".into()), ..Default::default() }).unwrap();
    let message = board.messages.last().unwrap();
    assert_eq!((message.to.to_string().as_str(), message.task), ("hub/a", Some(1)));
    assert_eq!(message.text, "#1 was edited: body. `etd task show 1` has what it says now.");
    let project = || TaskEdit { project: Some("other".into()), ..Default::default() };
    assert!(edit(&mut board, you(), "hub", project()).unwrap_err().contains("its project stays"));
    change(&mut board, you(), "hub", 1, Change::Reopen);
    board.tasks[0].trees.push(Tree { machine: "hub".into(), tried: None, off: false });
    assert!(edit(&mut board, you(), "hub", project()).is_err(), "etd removes that checkout by the project's name");
    board.tasks[0].trees.clear();
    assert_eq!(edit(&mut board, you(), "hub", project()).unwrap().project, "other");
    assert_eq!(board.messages.len(), 1, "nobody is at work on it");
}
