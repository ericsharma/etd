use super::*;
use crate::board::{Action, Board, Cleanup, Status, Task, Who, GONE};
use crate::board::{Ask, Caller, Change, NewTask, Op, Outcome, Reply};

const NOW: u64 = 1_800_000_000;

fn agent(session: &str, project: &str) -> Caller {
    Caller::Agent { session: session.into(), claude_session: format!("{session}-uuid"), project: project.into(), cwd: String::new() }
}

fn you() -> Caller {
    Caller::You { project: String::new() }
}

fn ask(board: &mut Board, by: Caller, machine: &str, op: Op, now: u64) -> Outcome {
    board.apply(Ask { by, op }, machine, now)
}

fn add(board: &mut Board, title: &str, project: &str) -> u32 {
    add_needs(board, title, project, &[])
}

fn add_needs(board: &mut Board, title: &str, project: &str, needs: &[&str]) -> u32 {
    let task = NewTask {
        title: title.into(),
        body: String::new(),
        project: Some(project.into()),
        for_: Some(Who::Anyone),
        after: vec![],
        refs: vec![],
        needs: needs.iter().map(|s| s.to_string()).collect(),
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    let Reply::Added { id } = ask(board, you(), "trigkey", Op::Add { task }, NOW).reply else { panic!() };
    id
}

fn report(board: &mut Board, machine: &str, five: f64, week: f64, now: u64) {
    let op = Op::Capacity {
        five_hour: Some(Window { used: five, resets: Some(now + 4 * 3600) }),
        weekly: Some(Window { used: week, resets: Some(now + 5 * 86400) }),
        error: String::new(),
        limited_until: 0,
        projects: vec![],
        abilities: None,
    };
    assert_eq!(ask(board, you(), machine, op, now).reply, Reply::Ok);
}

/// An agent seen in `project` on `machine`: the repository is there.
/// As the hooks report it: a prompt (working) takes the messages too.
fn seen_in(board: &mut Board, machine: &str, session: &str, project: &str, state: &str, now: u64) {
    ask(board, agent(session, project), machine, Op::Seen { state: state.into(), about: String::new(), messages: state == "working" }, now);
}

fn change(board: &mut Board, by: Caller, machine: &str, id: u32, change: Change, now: u64) -> Outcome {
    ask(board, by, machine, Op::Change { id, change }, now)
}

#[test]
fn nothing_runs_without_the_owners_consent() {
    let mut board = Board::default();
    let id = add(&mut board, "Bump deps", "et-ios");
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    seen_in(&mut board, "trigkey", "claude-a", "et-ios", GONE, NOW - 7200);
    board.autopilot.on = true;
    assert_eq!(board.dispatch(NOW).0, vec![], "D1: not auto, no approval");
    // An agent can neither approve nor mark it auto.
    let out = ask(
        &mut board,
        agent("x", "et-ios"),
        "trigkey",
        Op::Allow { project: "et-ios".into(), for_: None, per_day: 5, until: None, on: vec![] },
        NOW,
    );
    assert!(matches!(out.reply, Reply::Error { .. }));
    let out = change(&mut board, agent("x", "et-ios"), "trigkey", id, Change::Auto { on: true }, NOW);
    assert!(matches!(out.reply, Reply::Error { .. }));
    let out = ask(&mut board, agent("x", "et-ios"), "trigkey", Op::AutopilotSet { on: false }, NOW);
    assert!(matches!(out.reply, Reply::Error { .. }));
    // The owner marks it auto: it starts, on the machine with the repository.
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    let (starts, changed) = board.dispatch(NOW);
    assert!(changed);
    assert_eq!(starts, vec![Action::Start { id, machine: "trigkey".into(), session: format!("task-{id}"), resume: String::new() }]);
    let task = &board.tasks[0];
    assert_eq!(task.status, Status::Starting { by: Who::Agent(format!("trigkey/task-{id}")), since: NOW, with: vec![] });
    assert_eq!(task.budget, Some(Budget::new(NOW)));
    assert_eq!(task.branch, format!("task-{id}"), "D6: the agent x is live in et-ios on trigkey");
    assert!(task.notes[0].text.contains("Autopilot started it on trigkey (marked auto; 5h: 10 % used"), "{}", task.notes[0].text);
    assert_eq!(board.dispatch(NOW + 60).0, vec![], "one slot (D3), in use");
}

/// Board #476: a task that came back from its date is first in its lists only
/// until something happens to it. A start by Autopilot is that, and an edit.
#[test]
fn a_task_back_from_its_date_is_not_first_any_more_once_it_starts() {
    let mut board = Board::default();
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    seen_in(&mut board, "trigkey", "claude-a", "et-ios", GONE, NOW - 7200);
    board.autopilot.on = true;
    for title in ["Bump deps", "Renew the key"] {
        let id = add(&mut board, title, "et-ios");
        change(&mut board, you(), "trigkey", id, Change::Later { why: String::new(), until: NOW + 100 }, NOW);
    }
    change(&mut board, you(), "trigkey", 1, Change::Auto { on: true }, NOW);
    board.come_back(NOW + 100);
    assert_eq!([board.tasks[0].back, board.tasks[1].back], [NOW + 100; 2]);
    assert_eq!(board.dispatch(NOW + 100).0.len(), 1);
    assert_eq!((board.tasks[0].status.word(), board.tasks[0].back), ("starting", 0));
    let edit = crate::board::TaskEdit { title: Some("Renew the signing key".into()), ..Default::default() };
    ask(&mut board, you(), "trigkey", Op::Edit { id: 2, edit }, NOW + 200);
    assert_eq!((board.tasks[1].status.word(), board.tasks[1].back), ("open", 0));
}

/// Board #287: the owner sets a machine's slots; the default is not kept.
#[test]
fn the_owner_sets_a_machines_slots() {
    let mut board = Board::default();
    let slots = |machine: &str, slots: u32| Op::Slots { machine: machine.into(), slots };
    let out = ask(&mut board, agent("x", "et-ios"), "trigkey", slots("trigkey", 2), NOW);
    assert!(matches!(out.reply, Reply::Error { .. }), "an agent cannot");
    let out = ask(&mut board, you(), "trigkey", slots("trigkey", 3), NOW);
    assert!(out.changed && matches!(out.reply, Reply::Autopilot { .. }), "{:?}", out.reply);
    assert_eq!(board.autopilot.slots.get("trigkey"), Some(&3));
    ask(&mut board, you(), "trigkey", slots("mac-mini", 0), NOW);
    assert_eq!(board.autopilot.slots.get("mac-mini"), Some(&0), "0: none there");
    ask(&mut board, you(), "trigkey", slots("trigkey", SLOTS), NOW);
    assert_eq!(board.autopilot.slots.get("trigkey"), None, "the default");
    for bad in [slots("trigkey", MAX_SLOTS + 1), slots("mac mini; rm", 2)] {
        assert!(matches!(ask(&mut board, you(), "trigkey", bad, NOW).reply, Reply::Error { .. }));
    }
}

/// Board #460: the owner sets where Autopilot stops on a machine; the
/// machine starts again below it, and D4's stay on the others.
#[test]
fn the_owner_sets_a_machines_usage_limits() {
    let mut board = Board::default();
    board.autopilot.on = true;
    let limits = |machine: &str, five_hour: u32, weekly: u32| Op::AutopilotLimits { machine: machine.into(), five_hour, weekly };
    let out = ask(&mut board, agent("x", "etd"), "trigkey", limits("trigkey", 95, 90), NOW);
    assert!(matches!(out.reply, Reply::Error { .. }), "an agent cannot");
    for bad in [limits("trigkey", 0, 70), limits("trigkey", 80, 101), limits("mac mini; rm", 80, 70)] {
        assert!(matches!(ask(&mut board, you(), "trigkey", bad, NOW).reply, Reply::Error { .. }));
    }
    assert!(board.autopilot.ceilings.is_empty());
    for m in ["trigkey", "gmktec"] {
        report(&mut board, m, 85.0, 75.0, NOW);
        seen_in(&mut board, m, "old", "etd", GONE, NOW - 7200);
    }
    let id = add(&mut board, "Task", "etd");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    assert_eq!(board.dispatch(NOW).0, vec![], "D4: both are above 80 and 70");
    let out = ask(&mut board, you(), "trigkey", limits("trigkey", 95, 90), NOW);
    let Reply::Autopilot { machines, .. } = out.reply else { panic!("{:?}", out.reply) };
    assert!(out.changed);
    let limits_of = |name: &str| machines.iter().find(|m| m.machine == name).map(|m| (m.five_hour_ceiling, m.weekly_ceiling));
    assert_eq!((limits_of("trigkey"), limits_of("gmktec")), (Some((95, 90)), Some((80, 70))));
    let starts = board.dispatch(NOW).0;
    assert!(matches!(&starts[..], [Action::Start { machine, .. }] if machine == "trigkey"), "{starts:?}");
    // Back to D4's: not kept.
    ask(&mut board, you(), "trigkey", limits("trigkey", 80, 70), NOW);
    assert!(board.autopilot.ceilings.is_empty());
}

/// Board #460: the owner chooses the model; a task records the one it
/// started with, and a later choice does not change it.
#[test]
fn the_owner_chooses_the_model_of_autopilots_agents() {
    let mut board = Board::default();
    board.autopilot.on = true;
    let model = |model: &str| Op::AutopilotModel { model: model.into() };
    assert!(matches!(ask(&mut board, agent("x", "etd"), "trigkey", model("opus"), NOW).reply, Reply::Error { .. }), "an agent cannot");
    for bad in ["opus; rm -rf ~", "a b", &"x".repeat(MAX_MODEL + 1)] {
        assert!(matches!(ask(&mut board, you(), "trigkey", model(bad), NOW).reply, Reply::Error { .. }), "{bad}");
    }
    let out = ask(&mut board, you(), "trigkey", model(" claude-opus-5-6[1m] "), NOW);
    assert!(out.changed && matches!(&out.reply, Reply::Autopilot { model, .. } if model == "claude-opus-5-6[1m]"), "{:?}", out.reply);
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    seen_in(&mut board, "trigkey", "old", "etd", GONE, NOW - 7200);
    let id = add(&mut board, "Task", "etd");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    assert_eq!(board.dispatch(NOW).0.len(), 1);
    let task = board.task(id).unwrap();
    assert_eq!(task.budget.as_ref().map(|b| b.model.as_str()), Some("claude-opus-5-6[1m]"));
    assert!(task.notes[0].text.contains("model claude-opus-5-6[1m]"), "{}", task.notes[0].text);
    // Empty: each machine's default; the running task keeps its own.
    ask(&mut board, you(), "trigkey", model(""), NOW);
    assert_eq!(board.autopilot.model, "");
    assert_eq!(board.task(id).unwrap().budget.as_ref().map(|b| b.model.as_str()), Some("claude-opus-5-6[1m]"));
}

#[test]
fn two_starts_in_one_round_do_not_share_a_checkout() {
    let mut board = Board::default();
    board.autopilot.on = true;
    board.autopilot.slots.insert("trigkey".into(), 2);
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    seen_in(&mut board, "trigkey", "old", "et-ios", GONE, NOW - 7200);
    let ids = [add(&mut board, "One", "et-ios"), add(&mut board, "Two", "et-ios")];
    for id in ids {
        change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    }
    assert_eq!(board.dispatch(NOW).0.len(), 2);
    assert_eq!(board.tasks[0].branch, "", "nobody else is there");
    assert_eq!(board.tasks[1].branch, format!("task-{}", ids[1]), "the first has not reported, but works there");
}

#[test]
fn approvals_count_per_day_and_end() {
    let mut board = Board::default();
    board.autopilot.on = true;
    for m in ["trigkey", "gmktec", "mac-mini"] {
        report(&mut board, m, 10.0, 10.0, NOW);
        seen_in(&mut board, m, "old", "et-ios", GONE, NOW - 7200);
    }
    let until = NOW + 86400 * 3;
    let Reply::Added { id: approval } = ask(
        &mut board,
        you(),
        "trigkey",
        Op::Allow { project: "et-ios".into(), for_: None, per_day: 2, until: Some(until), on: vec![] },
        NOW,
    )
    .reply
    else {
        panic!()
    };
    let a = add(&mut board, "One", "et-ios");
    let b = add(&mut board, "Two", "et-ios");
    let c = add(&mut board, "Three", "et-ios");
    let other = add(&mut board, "Elsewhere", "nixos-config");
    let (starts, _) = board.dispatch(NOW);
    let ids: Vec<u32> = starts.iter().map(|s| if let Action::Start { id, .. } = s { *id } else { 0 }).collect();
    assert_eq!(ids, vec![a, b], "2 a day, though 3 machines are free; {other} has no approval");
    let Reply::Autopilot { approvals, next, machines, on, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW).reply else {
        panic!()
    };
    assert!(on);
    assert_eq!(approvals[0].used_today, 2);
    assert_eq!(next, None, "{c} waits for tomorrow");
    assert_eq!(machines.iter().map(|m| m.running.len()).sum::<usize>(), 2);
    // Old agent records are pruned by now: the repositories come from the reports.
    for m in ["trigkey", "gmktec", "mac-mini"] {
        let op = Op::Capacity {
            five_hour: Some(Window { used: 10.0, resets: None }),
            weekly: Some(Window { used: 10.0, resets: None }),
            error: String::new(),
            limited_until: 0,
            projects: vec!["et-ios".into()],
            abilities: None,
        };
        ask(&mut board, you(), m, op, NOW + 86400 + 1);
    }
    let (actions, _) = board.dispatch(NOW + 86400 + 1);
    let starts: Vec<&Action> = actions.iter().filter(|a| matches!(a, Action::Start { .. })).collect();
    assert_eq!(starts.len(), 1, "a day later: {c}");
    assert_eq!(actions.len(), 3, "{a} and {b} never reported: blocked and ended");
    // Ended: nothing more, and gone from the list, as a revoked one is.
    let d = add(&mut board, "Four", "et-ios");
    for m in ["trigkey", "gmktec", "mac-mini"] {
        report(&mut board, m, 10.0, 10.0, until + 1);
    }
    let (actions, _) = board.dispatch(until + 1);
    assert!(!actions.iter().any(|a| matches!(a, Action::Start { .. })), "#{d}: the approval ended; {actions:?}");
    assert!(board.autopilot.approvals.is_empty());
    assert!(matches!(ask(&mut board, you(), "trigkey", Op::Revoke { id: approval }, until + 1).reply, Reply::Error { .. }));
    let allow = Op::Allow { project: "et-ios".into(), for_: None, per_day: 2, until: None, on: vec![] };
    let Reply::Added { id } = ask(&mut board, you(), "trigkey", allow, until + 1).reply else { panic!() };
    assert_eq!(ask(&mut board, you(), "trigkey", Op::Revoke { id }, until + 1).reply, Reply::Ok);
    assert!(board.autopilot.approvals.is_empty());
}

fn allow(board: &mut Board, project: &str, per_day: u32, on: &[&str]) -> Reply {
    let on = on.iter().map(|m| m.to_string()).collect();
    ask(board, you(), "trigkey", Op::Allow { project: project.into(), for_: None, per_day, until: None, on }, NOW).reply
}

/// Board #319: an approval for every project covers those that no approval
/// names, and none of the limits of those that one does.
#[test]
fn an_approval_for_every_project_leaves_the_named_ones_alone() {
    let mut board = Board::default();
    board.autopilot.on = true;
    for m in ["gmktec", "trigkey"] {
        let op = Op::Capacity {
            five_hour: Some(Window { used: 10.0, resets: None }),
            weekly: Some(Window { used: 10.0, resets: None }),
            error: String::new(),
            limited_until: 0,
            projects: ["etd", "et-ios", "blog"].map(String::from).to_vec(),
            abilities: None,
        };
        ask(&mut board, you(), m, op, NOW);
        ask(&mut board, you(), "trigkey", Op::Slots { machine: m.into(), slots: 8 }, NOW);
    }
    assert_eq!(allow(&mut board, "*", 2, &[]), Reply::Added { id: 1 });
    assert_eq!(allow(&mut board, "et-ios", 1, &["mac-mini"]), Reply::Added { id: 2 });
    let started = |board: &mut Board| -> Vec<u32> {
        let (actions, _) = board.dispatch(NOW);
        actions.iter().filter_map(|a| if let Action::Start { id, .. } = a { Some(*id) } else { None }).collect()
    };
    let mac = add(&mut board, "For the Mac", "et-ios");
    let nowhere = add(&mut board, "Of no project", "");
    assert!(started(&mut board).is_empty(), "#{mac} waits for the Mac that its approval names, and #{nowhere} has no project");
    let ids = [add(&mut board, "One", "etd"), add(&mut board, "Two", "blog"), add(&mut board, "Three", "etd")];
    assert_eq!(started(&mut board), ids[..2], "2 a day in all projects together");
    let approvals = board.approval_views(NOW);
    assert_eq!((approvals[0].project.as_str(), approvals[0].used_today, approvals[1].used_today), ("*", 2, 0));
    // The project's own approval is used up: that is its limit, not `*`'s.
    board.autopilot.approvals[0].starts.clear();
    board.autopilot.approvals[1] = Approval { starts: vec![NOW], on: vec![], ..board.autopilot.approvals[1].clone() };
    assert_eq!(started(&mut board), ids[2..], "#{mac} waits for tomorrow");
    // Without one it is a project like the others.
    ask(&mut board, you(), "trigkey", Op::Revoke { id: 2 }, NOW);
    assert_eq!(started(&mut board), [mac]);
    // An agent makes none.
    let op = Op::Allow { project: "*".into(), for_: None, per_day: 2, until: None, on: vec![] };
    assert!(matches!(ask(&mut board, agent("x", "etd"), "trigkey", op, NOW).reply, Reply::Error { .. }));
}

const NIGHT: u64 = 1_800_068_400; // 2027-01-16 03:00 UTC

fn routine(every: &str, title: &str, project: &str) -> Op {
    let routine = NewRoutine { every: every.into(), title: title.into(), project: project.into(), ..Default::default() };
    Op::RoutineAdd { routine }
}

/// The titles of the tasks that a round starts at `now`.
fn starts(board: &mut Board, now: u64) -> Vec<String> {
    let (actions, _) = board.dispatch(now);
    let started = actions.iter().filter_map(|a| if let Action::Start { id, .. } = a { Some(*id) } else { None });
    started.map(|id| board.task(id).unwrap().title.clone()).collect()
}

/// A machine with `etd` and a slot, and an approval of 9 starts a day.
fn night_board() -> Board {
    let mut board = Board::default();
    board.autopilot.on = true;
    here(&mut board, 10.0, NIGHT - 60);
    assert_eq!(allow(&mut board, "etd", 9, &[]), Reply::Added { id: 1 });
    board
}

/// trigkey reports `used` percent of its 5-hour window.
fn here(board: &mut Board, used: f64, now: u64) {
    let op = Op::Capacity {
        five_hour: Some(Window { used, resets: Some(now + 4 * 3600) }),
        weekly: Some(Window { used: 10.0, resets: None }),
        error: String::new(),
        limited_until: 0,
        projects: vec!["etd".into()],
        abilities: None,
    };
    ask(board, you(), "trigkey", op, now);
}

fn close(board: &mut Board, id: u32, now: u64) {
    assert!(matches!(change(board, you(), "trigkey", id, Change::Drop { note: String::new() }, now).reply, Reply::Changed { .. }));
}

/// Board #320: at its time, once, and the next time when that task is closed.
#[test]
fn a_routine_adds_its_task_at_its_time_one_at_a_time() {
    let mut board = night_board();
    assert_eq!(
        ask(&mut board, you(), "trigkey", routine(" 0  3 * * * ", "Sweep the tests", "etd"), NIGHT - 60).reply,
        Reply::Added { id: 1 }
    );
    let view = |board: &Board, now| board.routine_views(now).remove(0);
    assert_eq!((view(&board, NIGHT - 60).due, view(&board, NIGHT - 60).why.as_str()), (NIGHT, ""));
    assert!(starts(&mut board, NIGHT - 1).is_empty() && board.tasks.is_empty(), "not yet");
    assert_eq!(starts(&mut board, NIGHT), ["Sweep the tests"]);
    let task = board.tasks[0].clone();
    assert_eq!((task.id, task.by.clone(), task.for_.clone(), task.project.as_str()), (1, Who::You, Who::Anyone, "etd"));
    assert!(!task.auto && task.shell.is_empty() && task.budget.is_some(), "a task like any other");
    assert_eq!(task.notes[0].text, "added by routine 1 (0 3 * * * UTC)");
    assert!(task.notes[1].text.contains("standing approval 1"), "{}", task.notes[1].text);
    assert_eq!(board.approval_views(NIGHT)[0].used_today, 1, "it counts there");
    let seen = view(&board, NIGHT + 60);
    assert_eq!((seen.task, seen.last, seen.due), (Some(1), Some(NIGHT), NIGHT + 86400));
    assert_eq!(seen.why, "#1 is starting: no other until it is closed");

    // The next night it is not closed (here: blocked, it never reported): that time passes.
    here(&mut board, 10.0, NIGHT + 86400);
    assert!(starts(&mut board, NIGHT + 86400).is_empty());
    assert_eq!((board.tasks.len(), view(&board, NIGHT + 86400).due), (1, NIGHT + 2 * 86400));
    close(&mut board, 1, NIGHT + 86500);
    // What the approval is at the next time counts, not what it is now.
    board.autopilot.approvals[0].starts = vec![NIGHT + 86300; 9];
    assert_eq!(view(&board, NIGHT + 86500).why, "");
    board.autopilot.approvals[0].until = Some(NIGHT + 86500 + 60);
    assert_eq!(view(&board, NIGHT + 86500).why, "no standing approval lets a task of etd start then");
    (board.autopilot.approvals[0].until, board.autopilot.approvals[0].starts) = (None, vec![]);
    assert!(starts(&mut board, NIGHT + 86600).is_empty(), "not in the middle of the day");
    here(&mut board, 10.0, NIGHT + 2 * 86400);
    assert_eq!(starts(&mut board, NIGHT + 2 * 86400), ["Sweep the tests"]);
}

/// Board #320: it takes a slot that nobody else wants, of a login that has
/// room, under the approval of its project. Until then no task is added.
#[test]
fn a_routine_waits_for_an_idle_slot() {
    let mut board = night_board();
    ask(&mut board, you(), "trigkey", routine("0 3 * * *", "Sweep the tests", "etd"), NIGHT - 60);
    let why = |board: &Board, now| board.routine_views(now).remove(0).why;
    let task = add(&mut board, "Asked for", "etd");
    here(&mut board, 10.0, NIGHT);
    assert_eq!(starts(&mut board, NIGHT), ["Asked for"], "a task that somebody asked for is first");
    assert_eq!(why(&board, NIGHT), "due; waits for a machine with a free slot");
    close(&mut board, task, NIGHT + 60);
    here(&mut board, FIVE_HOUR_CEILING, NIGHT + 60);
    assert!(starts(&mut board, NIGHT + 60).is_empty(), "the login is busy");
    board.autopilot.on = false;
    here(&mut board, 10.0, NIGHT + 120);
    assert!(starts(&mut board, NIGHT + 120).is_empty());
    assert_eq!(why(&board, NIGHT + 120), "due; Autopilot is off");
    board.autopilot.on = true;
    // Two nights late it is one task, not two.
    here(&mut board, 10.0, NIGHT + 86400 + 60);
    assert_eq!(starts(&mut board, NIGHT + 86400 + 60), ["Sweep the tests"]);
    assert_eq!(board.routine_views(NIGHT + 86400 + 60)[0].due, NIGHT + 2 * 86400);

    // A routine is no approval, and its needs count.
    let mut board = night_board();
    board.autopilot.approvals.clear();
    ask(&mut board, you(), "trigkey", routine("0 3 * * *", "Sweep the tests", "etd"), NIGHT - 60);
    here(&mut board, 10.0, NIGHT);
    assert!(starts(&mut board, NIGHT).is_empty() && board.tasks.is_empty());
    assert_eq!(why(&board, NIGHT), "no standing approval lets a task of etd start now");
    allow(&mut board, "*", 1, &[]);
    board.autopilot.routines[0].needs = vec!["xcode".into()];
    assert!(starts(&mut board, NIGHT).is_empty());
    assert_eq!(why(&board, NIGHT), "no machine has xcode");
    board.autopilot.routines[0].needs.clear();
    assert_eq!(starts(&mut board, NIGHT), ["Sweep the tests"], "an approval for every project covers it");
}

/// Board #320: quota that is about to be lost opens a second slot, and a
/// routine takes it.
#[test]
fn a_routine_takes_the_slot_of_expiring_quota() {
    let mut board = night_board();
    ask(&mut board, you(), "trigkey", routine("0 3 * * *", "Sweep the tests", "etd"), NIGHT - 60);
    let task = add(&mut board, "Asked for", "etd");
    here(&mut board, 10.0, NIGHT);
    assert_eq!(starts(&mut board, NIGHT), ["Asked for"]);
    seen_in(&mut board, "trigkey", &format!("task-{task}"), "etd", "working", NIGHT + 60);
    let cap = board.autopilot.machines.get_mut("trigkey").unwrap();
    cap.five_hour = Some(Window { used: 10.0, resets: Some(NIGHT + 60 + LOSE_IT_SECS) });
    assert!(starts(&mut board, NIGHT + 60).is_empty());
    assert_eq!(starts(&mut board, NIGHT + 61), ["Sweep the tests"]);
    assert_eq!(board.tasks[1].branch, "task-2", "beside the other agent: a branch");
}

#[test]
fn only_the_owner_has_routines() {
    let mut board = night_board();
    let error = |board: &mut Board, by: Caller, op: Op| match ask(board, by, "trigkey", op, NIGHT).reply {
        Reply::Error { error } => error,
        other => panic!("{other:?}"),
    };
    let sweep = || routine("0 3 * * *", "Sweep the tests", "etd");
    for op in [sweep(), Op::RoutineSet { id: 1, on: false }, Op::RoutineRemove { id: 1 }] {
        assert!(op.owner_only(), "from a shell it waits for Confirm: {op:?}");
        assert!(error(&mut board, agent("x", "etd"), op).starts_with("only the owner"));
    }
    for (op, why) in [
        (routine("nightly", "x", "etd"), "not five fields"),
        (routine("0 3 * * *", " ", "etd"), "the title is empty"),
        (routine("0 3 * * *", "x", ""), "which project?"),
        (routine("0 3 * * *", "x", "*"), "not a path"),
        (Op::RoutineSet { id: 1, on: true }, "no routine 1"),
        (Op::RoutineRemove { id: 1 }, "no routine 1"),
    ] {
        let error = error(&mut board, you(), op);
        assert!(error.contains(why), "{error}");
    }
    ask(&mut board, you(), "trigkey", sweep(), NIGHT - 60);
    assert!(error(&mut board, you(), sweep()).contains("routine 1 does that already"));
    assert_eq!(board.what(&Op::RoutineRemove { id: 1 }, "trigkey"), "remove routine 1 (Sweep the tests)");

    // Off: its time passes. On again: from the next one.
    let Reply::Autopilot { routines, .. } = ask(&mut board, you(), "trigkey", Op::RoutineSet { id: 1, on: false }, NIGHT - 60).reply else {
        panic!()
    };
    assert!(!routines[0].on);
    here(&mut board, 10.0, NIGHT);
    assert!(starts(&mut board, NIGHT).is_empty());
    ask(&mut board, you(), "trigkey", Op::RoutineSet { id: 1, on: true }, NIGHT + 60);
    assert!(starts(&mut board, NIGHT + 60).is_empty());
    assert_eq!(board.routine_views(NIGHT + 60)[0].due, NIGHT + 86400);
    // What the Board keeps reads again; an older Board has none.
    let kept: Board = serde_json::from_str(&serde_json::to_string(&board).unwrap()).unwrap();
    assert_eq!(kept.autopilot, board.autopilot);
    assert!(serde_json::from_str::<Autopilot>("{}").unwrap().routines.is_empty());
    assert_eq!(ask(&mut board, you(), "trigkey", Op::RoutineRemove { id: 1 }, NIGHT + 60).reply, Reply::Ok);
    assert!(board.autopilot.routines.is_empty());
}

#[test]
fn capacity_decides_where_and_whether() {
    let mut board = Board::default();
    board.autopilot.on = true;
    let id = add(&mut board, "Task", "etd");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    seen_in(&mut board, "trigkey", "old", "etd", GONE, NOW - 7200);
    seen_in(&mut board, "gmktec", "old", "etd", GONE, NOW - 7200);
    // D4 ceilings.
    report(&mut board, "trigkey", 85.0, 10.0, NOW);
    report(&mut board, "gmktec", 30.0, 75.0, NOW);
    assert_eq!(board.dispatch(NOW).0, vec![]);
    let views = board.machine_views(NOW);
    assert_eq!(views[0].machine, "gmktec");
    assert_eq!(views[0].why, "weekly window 75 % used");
    assert_eq!(views[0].paused_until, Some(NOW + 5 * 86400));
    assert_eq!(views[1].why, "5-hour window 85 % used");
    // A login that does not work: the machine takes nothing and says why.
    let broken =
        Op::Capacity { five_hour: None, weekly: None, error: "login expired".into(), limited_until: 0, projects: vec![], abilities: None };
    assert_eq!(ask(&mut board, you(), "gmktec", broken, NOW).reply, Reply::Ok);
    assert_eq!(board.dispatch(NOW).0, vec![]);
    assert_eq!(board.machine_views(NOW)[0].why, "login expired");
    // The owner typing on the machine with headroom keeps it theirs.
    report(&mut board, "gmktec", 30.0, 20.0, NOW);
    report(&mut board, "trigkey", 50.0, 20.0, NOW);
    seen_in(&mut board, "gmktec", "claude-mine", "etd", "working", NOW);
    let (starts, _) = board.dispatch(NOW + 60);
    assert!(matches!(&starts[..], [Action::Start { machine, .. }] if machine == "trigkey"), "{starts:?}");
    assert_eq!(board.tasks[0].branch, "", "on trigkey no live agent is in etd");
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "etd", "idle", NOW + 70);
    assert_eq!(board.tasks[0].status.word(), "doing", "its first report");
    // A stale report says nothing.
    let id2 = add(&mut board, "Next", "etd");
    change(&mut board, you(), "trigkey", id2, Change::Auto { on: true }, NOW);
    assert_eq!(board.dispatch(NOW + REPORT_FRESH + 1).0, vec![]);
    // Quiet for 10 minutes and fresh: gmktec, in a worktree (the owner's agent is in etd there).
    report(&mut board, "gmktec", 30.0, 20.0, NOW + OWNER_QUIET);
    let (starts, _) = board.dispatch(NOW + OWNER_QUIET);
    assert!(matches!(&starts[..], [Action::Start { machine, .. }] if machine == "gmktec"), "{starts:?}");
    assert_eq!(board.tasks[1].branch, format!("task-{id2}"), "D6");
}

#[test]
fn a_machine_takes_only_tasks_of_repositories_it_has() {
    let mut board = Board::default();
    board.autopilot.on = true;
    let id = add(&mut board, "Task", "et-ios");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    report(&mut board, "gmktec", 5.0, 5.0, NOW);
    let op = Op::Capacity {
        five_hour: Some(Window { used: 50.0, resets: Some(NOW + 4 * 3600) }),
        weekly: Some(Window { used: 10.0, resets: None }),
        error: String::new(),
        limited_until: 0,
        projects: vec!["et-ios".into(), "etd".into()],
        abilities: None,
    };
    ask(&mut board, you(), "mac-mini", op, NOW);
    let (starts, _) = board.dispatch(NOW);
    assert!(
        matches!(&starts[..], [Action::Start { machine, .. }] if machine == "mac-mini"),
        "gmktec has more headroom, not the repository: {starts:?}"
    );
}

#[test]
fn an_approval_with_machines_runs_its_tasks_only_there() {
    let mut board = Board::default();
    board.autopilot.on = true;
    let op = |five| Op::Capacity {
        five_hour: Some(Window { used: five, resets: None }),
        weekly: Some(Window { used: 10.0, resets: None }),
        error: String::new(),
        limited_until: 0,
        projects: vec!["et-ios".into()],
        abilities: None,
    };
    ask(&mut board, you(), "gmktec", op(5.0), NOW);
    ask(&mut board, you(), "mac-mini", op(60.0), NOW);
    let allow = Op::Allow { project: "et-ios".into(), for_: None, per_day: 5, until: None, on: vec!["mac-mini".into()] };
    assert_eq!(ask(&mut board, you(), "trigkey", allow, NOW).reply, Reply::Added { id: 1 });
    let bad = Op::Allow { project: "et-ios".into(), for_: None, per_day: 5, until: None, on: vec!["x; rm".into()] };
    assert!(matches!(ask(&mut board, you(), "trigkey", bad, NOW).reply, Reply::Error { .. }));
    let a = add(&mut board, "Xcode work", "et-ios");
    let b = add(&mut board, "More Xcode work", "et-ios");
    change(&mut board, you(), "trigkey", b, Change::Auto { on: true }, NOW);
    let (starts, _) = board.dispatch(NOW);
    assert_eq!(
        starts,
        vec![Action::Start { id: a, machine: "mac-mini".into(), session: format!("task-{a}"), resume: String::new() }],
        "not gmktec, though it has more headroom"
    );
    assert_eq!(board.dispatch(NOW + 1).0, vec![], "#{b} (auto) needs the Mac too, and its slot is in use");
    let Reply::Autopilot { approvals, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW).reply else { panic!() };
    assert_eq!(approvals[0].on, vec!["mac-mini".to_string()]);
}

/// Board #267: each approval of the project counts, not only the first.
#[test]
fn an_approval_for_another_machine_is_used_when_the_first_ones_machine_is_off() {
    let mut board = Board::default();
    board.autopilot.on = true;
    let allow = |on: &str| Op::Allow { project: "etd".into(), for_: None, per_day: 5, until: None, on: vec![on.into()] };
    for on in ["mac-mini", "gmktec"] {
        ask(&mut board, you(), "trigkey", allow(on), NOW);
    }
    report(&mut board, "gmktec", 10.0, 10.0, NOW);
    seen_in(&mut board, "gmktec", "old", "etd", GONE, NOW - 7200);
    let id = add(&mut board, "Fix it", "etd");
    assert_eq!(board.next_task(NOW), (Some(id), String::new()));
    let start = Action::Start { id, machine: "gmktec".into(), session: format!("task-{id}"), resume: String::new() };
    assert_eq!(board.dispatch(NOW).0, [start]);
    let used: Vec<usize> = board.autopilot.approvals.iter().map(|a| a.starts.len()).collect();
    assert_eq!(used, [0, 1], "the approval for that machine");
}

/// Board #267: the machine's own list says which repositories it has, not
/// an agent that ended there; a task whose repository is nowhere says so.
#[test]
fn a_repository_that_is_gone_is_not_there() {
    let mut board = Board::default();
    board.autopilot.on = true;
    seen_in(&mut board, "trigkey", "old", "gone", GONE, NOW - 7200);
    let op = Op::Capacity {
        five_hour: Some(Window { used: 10.0, resets: None }),
        weekly: Some(Window { used: 10.0, resets: None }),
        error: String::new(),
        limited_until: 0,
        projects: vec!["etd".into()],
        abilities: None,
    };
    ask(&mut board, you(), "trigkey", op, NOW);
    let (gone, there) = (add(&mut board, "In no folder", "gone"), add(&mut board, "In etd", "etd"));
    for id in [gone, there] {
        change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    }
    assert_eq!(board.next_task(NOW), (Some(there), format!("#{gone} waits: there is no repository ~/gone on trigkey")));
    let start = Action::Start { id: there, machine: "trigkey".into(), session: format!("task-{there}"), resume: String::new() };
    assert_eq!(board.dispatch(NOW).0, [start]);
}

#[test]
fn use_it_or_lose_it_opens_a_second_slot() {
    let mut board = Board::default();
    board.autopilot.on = true;
    seen_in(&mut board, "trigkey", "old", "etd", GONE, NOW - 7200);
    for n in 0..3 {
        let id = add(&mut board, &format!("T{n}"), "etd");
        change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    }
    let op = Op::Capacity {
        five_hour: Some(Window { used: 30.0, resets: Some(NOW + 3600) }),
        weekly: Some(Window { used: 10.0, resets: Some(NOW + 86400) }),
        error: String::new(),
        limited_until: 0,
        projects: vec![],
        abilities: None,
    };
    ask(&mut board, you(), "trigkey", op, NOW);
    // The owner wants nothing there (Board #267).
    board.autopilot.slots.insert("trigkey".into(), 0);
    assert_eq!(board.dispatch(NOW).0, []);
    board.autopilot.slots.clear();
    assert_eq!(board.dispatch(NOW).0.len(), 2, "70 % left, resets in 1 h");
}

#[test]
fn priority_first_and_after_waits() {
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let first = add(&mut board, "Old", "");
    let urgent = add(&mut board, "Urgent", "");
    for id in [first, urgent] {
        change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    }
    change(&mut board, you(), "trigkey", urgent, Change::Priority { on: true }, NOW);
    let ids: Vec<u32> = board.eligible(NOW).iter().map(|t| t.id).collect();
    assert_eq!(ids, vec![urgent, first]);
    let task = NewTask {
        title: "Later".into(),
        body: String::new(),
        project: Some(String::new()),
        for_: Some(Who::Anyone),
        after: vec![first],
        refs: vec![],
        needs: vec![],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    let Reply::Added { id: later } = ask(&mut board, you(), "trigkey", Op::Add { task }, NOW).reply else { panic!() };
    change(&mut board, you(), "trigkey", later, Change::Auto { on: true }, NOW);
    assert!(!board.eligible(NOW).iter().any(|t| t.id == later), "after #{first}");
    // A task for a named agent waits for it (D5).
    let task = NewTask {
        title: "Mine".into(),
        body: String::new(),
        project: None,
        for_: Some("trigkey/claude".parse().unwrap()),
        after: vec![],
        refs: vec![],
        needs: vec![],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    let Reply::Added { id: named } = ask(&mut board, you(), "trigkey", Op::Add { task }, NOW).reply else { panic!() };
    change(&mut board, you(), "trigkey", named, Change::Auto { on: true }, NOW);
    assert!(!board.eligible(NOW).iter().any(|t| t.id == named));
}

#[test]
fn deliver_review_accept_and_revise() {
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    seen_in(&mut board, "trigkey", "old", "etd", GONE, NOW - 7200);
    let id = add(&mut board, "Fix the hook", "etd");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    board.dispatch(NOW);
    let me = agent(&format!("task-{id}"), "etd");
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "etd", "working", NOW + 5);
    // Another agent cannot deliver it; the one doing it can.
    let out = change(
        &mut board,
        agent("other", "etd"),
        "trigkey",
        id,
        Change::Deliver { note: "x".into(), tip: String::new(), delivery: None },
        NOW + 10,
    );
    assert!(matches!(out.reply, Reply::Error { .. }));
    assert_eq!(ask(&mut board, me.clone(), "trigkey", Op::Budget { calls: 40 }, NOW + 20).reply, Reply::Ok);
    let out = change(
        &mut board,
        me.clone(),
        "trigkey",
        id,
        Change::Deliver { note: "Fixed in abc123\nTests pass".into(), tip: String::new(), delivery: None },
        NOW + 30,
    );
    let push = &out.pushes[0];
    assert_eq!((push.body.as_str(), push.task, push.category), (format!("#{id} delivered: Fixed in abc123").as_str(), Some(id), "review"));
    let Reply::Changed { task } = out.reply else { panic!() };
    assert_eq!(task.status.word(), "review");
    assert_eq!(task.budget.as_ref().unwrap().calls, 40);
    let Reply::Overview { review, autopilot, .. } = ask(&mut board, you(), "trigkey", Op::Overview, NOW + 40).reply else { panic!() };
    assert_eq!(review.len(), 1);
    assert_eq!(autopilot, Summary { on: true, running: 0, free: 1 }, "a delivery frees the slot");
    // Only the owner accepts or revises.
    let out = change(&mut board, me.clone(), "trigkey", id, Change::Accept { tip: String::new() }, NOW + 50);
    assert!(matches!(out.reply, Reply::Error { .. }));
    // Revise while the agent is done at its prompt: wake it, with the text as a message.
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "etd", "done", NOW + 55);
    let out = change(&mut board, you(), "trigkey", id, Change::Revise { text: "Also the Stop hook".into(), tip: String::new() }, NOW + 60);
    assert_eq!(out.action, Some(Action::Wake { machine: "trigkey".into(), session: format!("task-{id}") }));
    let Reply::Changed { task } = out.reply else { panic!() };
    assert_eq!(task.status, Status::Doing { by: Who::Agent(format!("trigkey/task-{id}")), since: NOW + 60 });
    assert_eq!(task.budget.as_ref().unwrap().calls, 0, "a revision gets a new budget");
    let last = board.messages.last().unwrap();
    assert_eq!((last.text.as_str(), last.task, last.from.clone()), ("Also the Stop hook", Some(id), Who::You));
    // Delivered again; its session ended: Revise starts it again with its Claude session.
    change(
        &mut board,
        me.clone(),
        "trigkey",
        id,
        Change::Deliver { note: "Both fixed".into(), tip: String::new(), delivery: None },
        NOW + 70,
    );
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "etd", GONE, NOW + 75);
    let out = change(&mut board, you(), "trigkey", id, Change::Revise { text: "One more".into(), tip: String::new() }, NOW + 80);
    assert_eq!(
        out.action,
        Some(Action::Start { id, machine: "trigkey".into(), session: format!("task-{id}"), resume: format!("task-{id}-uuid") })
    );
    change(&mut board, me.clone(), "trigkey", id, Change::Deliver { note: "Done".into(), tip: String::new(), delivery: None }, NOW + 90);
    let out = change(&mut board, you(), "trigkey", id, Change::Accept { tip: String::new() }, NOW + 100);
    let Reply::Changed { task } = out.reply else { panic!() };
    assert_eq!(task.status, Status::Done { at: NOW + 100 }, "on main: done at once");
    assert_eq!(out.action, None);
}

#[test]
fn accept_of_a_branch_merges_first() {
    let mut board = Board::default();
    let id = add(&mut board, "Branch work", "etd");
    let me = agent("task-1", "etd");
    change(&mut board, me.clone(), "trigkey", id, Change::Claim, NOW);
    board.tasks[0].branch = "task-1".into();
    change(&mut board, me, "trigkey", id, Change::Deliver { note: "on task-1".into(), tip: String::new(), delivery: None }, NOW + 1);
    let out = change(&mut board, you(), "trigkey", id, Change::Accept { tip: String::new() }, NOW + 2);
    assert_eq!(
        out.action,
        Some(Action::Merge {
            id,
            machine: "trigkey".into(),
            project: "etd".into(),
            branch: "task-1".into(),
            at: NOW + 1,
            tip: String::new()
        })
    );
    assert_eq!(board.tasks[0].status.word(), "review", "done after the merge");
    assert_eq!(board.tasks[0].updated, NOW + 1, "unchanged until the merge ends");
}

/// et-ios PLAN-review §3.1, §3.2: the delivery keeps its branch's tip, a
/// revision what the owner looked at, and Accept merges only that commit.
#[test]
fn tips_of_a_delivery_a_revision_and_an_accept() {
    let (old, looked, new) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let mut board = Board::default();
    let id = add(&mut board, "Branch work", "etd");
    let me = agent("task-1", "etd");
    change(&mut board, me.clone(), "trigkey", id, Change::Claim, NOW);
    board.tasks[0].branch = "task-1".into();
    let deliver = |tip: &str| Change::Deliver { note: "on task-1".into(), tip: tip.into(), delivery: None };
    let bad = change(&mut board, me.clone(), "trigkey", id, deliver("abc; rm -rf ~"), NOW + 1).reply;
    assert!(matches!(&bad, Reply::Error { error } if error.contains("not a commit hash")), "{bad:?}");
    change(&mut board, me.clone(), "trigkey", id, deliver(&old), NOW + 1);
    assert!(matches!(&board.tasks[0].status, Status::Review { tip, .. } if *tip == old));
    assert_eq!(board.tasks[0].reviewed, "", "never revised");

    // Revised with no tip (`etd task revise`): what was delivered.
    change(&mut board, you(), "trigkey", id, Change::Revise { text: "more".into(), tip: String::new() }, NOW + 2);
    assert_eq!(board.tasks[0].reviewed, old);
    // With the one the owner looked at; then a delivery that knows none
    // (an older etd) leaves it as it was.
    change(&mut board, me.clone(), "trigkey", id, deliver(&new), NOW + 3);
    change(&mut board, you(), "trigkey", id, Change::Revise { text: "again".into(), tip: looked.clone() }, NOW + 4);
    assert_eq!(board.tasks[0].reviewed, looked);
    change(&mut board, me.clone(), "trigkey", id, deliver(""), NOW + 5);
    change(&mut board, you(), "trigkey", id, Change::Revise { text: "and again".into(), tip: String::new() }, NOW + 6);
    assert_eq!(board.tasks[0].reviewed, looked);

    change(&mut board, me, "trigkey", id, deliver(&new), NOW + 7);
    let out = change(&mut board, you(), "trigkey", id, Change::Accept { tip: new.clone() }, NOW + 8);
    let merge = Action::Merge { id, machine: "trigkey".into(), project: "etd".into(), branch: "task-1".into(), at: NOW + 7, tip: new };
    assert_eq!(out.action, Some(merge));

    // On the wire: an older app's Accept still reads, and a tip is only there when known.
    let accept: Change = serde_json::from_str(r#"{"do":"accept"}"#).unwrap();
    assert_eq!(accept, Change::Accept { tip: String::new() });
    assert_eq!(serde_json::to_string(&accept).unwrap(), r#"{"do":"accept"}"#);
    let accept: Change = serde_json::from_str(r#"{"do":"accept","tip":"abc1234"}"#).unwrap();
    assert_eq!(accept, Change::Accept { tip: "abc1234".into() });
    let revise: Change = serde_json::from_str(r#"{"do":"revise","text":"x"}"#).unwrap();
    assert_eq!(revise, Change::Revise { text: "x".into(), tip: String::new() });
}

/// Board #98: a closed task's worktree is tried once, and again when its
/// session ended after that.
#[test]
fn a_closed_task_has_its_worktree_removed() {
    let mut board = Board::default();
    let id = add(&mut board, "Branch work", "etd");
    let note = || String::new();
    // The branch of an older etd's start: no `trees`, the machine is known from its agent.
    change(&mut board, agent("task-1", "etd"), "gmktec", id, Change::Claim, NOW);
    board.tasks[0].branch = "task-1".into();
    assert_eq!(board.cleanups(NOW), [], "not closed");
    change(&mut board, you(), "trigkey", id, Change::Drop { note: note() }, NOW + 1);
    let cleanup = Cleanup { id, machine: "gmktec".into(), project: "etd".into() };
    assert_eq!(board.cleanups(NOW + 2), vec![cleanup.clone()]);
    assert_eq!(board.cleanups(NOW + 3), [], "once");
    seen_in(&mut board, "gmktec", "task-1", "etd", GONE, NOW + 10);
    assert_eq!(board.cleanups(NOW + 15), vec![cleanup.clone()], "its session ended");
    assert_eq!(board.cleanups(NOW + 20), []);
    // Reopened, it is not closed; done, it is tried again.
    change(&mut board, you(), "trigkey", id, Change::Reopen, NOW + 30);
    board.cleaned(&cleanup);
    assert_eq!((board.cleanups(NOW + 31), board.tasks[0].trees.len()), (vec![], 1));
    change(&mut board, you(), "trigkey", id, Change::Done { note: note(), delivery: None }, NOW + 40);
    assert_eq!(board.cleanups(NOW + 41), vec![cleanup.clone()]);
    // Its machine is off (Board #267): again when that is back, and not at
    // each of its requests if it still does not answer.
    assert!(board.cleanup_waits(&cleanup) && !board.cleanup_waits(&cleanup));
    assert!(!board.waits_for("gmktec", NOW + 42) && !board.waits_for("trigkey", NOW + 900));
    assert_eq!((board.back("gmktec", NOW + 42), board.cleanups(NOW + 42)), (vec![], vec![]), "it was tried just now");
    assert!(board.waits_for("gmktec", NOW + 900));
    board.back("gmktec", NOW + 900);
    assert_eq!(board.cleanups(NOW + 900), vec![cleanup.clone()]);
    assert!(!board.waits_for("gmktec", NOW + 9000), "it answered");
    board.cleaned(&cleanup);
    assert!(board.tasks[0].trees.is_empty());

    // Started on a machine whose agent is forgotten by now: `trees` has it.
    let id = add(&mut board, "More", "etd");
    board.tasks[1].branch = "task-2".into();
    ask(&mut board, you(), "trigkey", Op::Start { id, on: "mac-mini".into(), with: vec![] }, NOW);
    change(&mut board, you(), "trigkey", id, Change::Block { why: "waits".into() }, NOW + 1);
    assert!(!board.agents.contains_key("mac-mini/task-2"));
    change(&mut board, you(), "trigkey", id, Change::Drop { note: note() }, NOW + 2);
    assert_eq!(board.cleanups(NOW + 3), [Cleanup { id, machine: "mac-mini".into(), project: "etd".into() }]);

    // No machine is known: the note says so. No branch: nothing to do.
    let (lost, main) = (add(&mut board, "Lost", "etd"), add(&mut board, "On main", "etd"));
    board.tasks[2].branch = "task-3".into();
    for id in [lost, main] {
        change(&mut board, you(), "trigkey", id, Change::Drop { note: note() }, NOW);
    }
    assert_eq!(board.cleanups(NOW), []);
    assert!(board.tasks[2].notes.last().unwrap().text.contains("does not know on which machine"));
    assert!(board.tasks[3].notes.is_empty());
}

#[test]
fn an_agent_cannot_move_a_delivered_task() {
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let id = add(&mut board, "Branch work", "");
    let task = NewTask {
        title: "Later".into(),
        body: String::new(),
        project: Some(String::new()),
        for_: Some(Who::Anyone),
        after: vec![id],
        refs: vec![],
        needs: vec![],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    let Reply::Added { id: later } = ask(&mut board, you(), "trigkey", Op::Add { task }, NOW).reply else { panic!() };
    change(&mut board, you(), "trigkey", later, Change::Auto { on: true }, NOW);
    change(&mut board, agent("task-1", ""), "trigkey", id, Change::Claim, NOW);
    board.tasks[0].branch = "task-1".into();
    change(
        &mut board,
        agent("task-1", ""),
        "trigkey",
        id,
        Change::Deliver { note: "on task-1".into(), tip: String::new(), delivery: None },
        NOW,
    );
    let moves = [
        Change::Done { note: String::new(), delivery: None },
        Change::Drop { note: String::new() },
        Change::Block { why: "x".into() },
        Change::Reopen,
        Change::Give { to: Who::Anyone },
    ];
    for by in ["task-1", "other"] {
        for m in &moves {
            let Reply::Error { error } = change(&mut board, agent(by, ""), "trigkey", id, m.clone(), NOW).reply else {
                panic!("{by}: {m:?}")
            };
            assert!(error.contains("waits for the owner's review"), "{error}");
            assert_eq!(board.tasks[0].status.word(), "review", "{by}: {m:?}");
        }
    }
    assert!(!board.eligible(NOW).iter().any(|t| t.id == later), "not before the review");
    // The owner (and etd after the merge) still finishes it.
    change(&mut board, you(), "trigkey", id, Change::Done { note: String::new(), delivery: None }, NOW);
    assert_eq!(board.tasks[0].status.word(), "done");
    assert!(board.eligible(NOW).iter().any(|t| t.id == later));
}

#[test]
fn a_session_that_ends_without_delivering_is_blocked() {
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let a = add(&mut board, "Ends early", "");
    let b = add(&mut board, "Never starts", "");
    for id in [a, b] {
        change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    }
    board.autopilot.slots.insert("trigkey".into(), 2);
    assert_eq!(board.dispatch(NOW).0.len(), 2);
    seen_in(&mut board, "trigkey", &format!("task-{a}"), "", "working", NOW + 10);
    seen_in(&mut board, "trigkey", &format!("task-{a}"), "", GONE, NOW + 20);
    let (_, changed) = board.dispatch(NOW + 30);
    assert!(changed);
    assert!(matches!(&board.tasks[0].status, Status::Blocked { why } if why.contains("ended without delivering")));
    assert_eq!(board.tasks[1].status.word(), "starting", "still within the start grace");
    report(&mut board, "trigkey", 10.0, 10.0, NOW + START_GRACE);
    let (actions, _) = board.dispatch(NOW + START_GRACE);
    assert!(matches!(&board.tasks[1].status, Status::Blocked { why } if why.contains("did not start")));
    assert_eq!(actions, vec![Action::End { machine: "trigkey".into(), session: format!("task-{b}") }], "it must not wake up later");
}

/// Board #257: Autopilot takes only tasks for anyone (D5), so an approval
/// for one agent's tasks would never start any.
#[test]
fn allow_rejects_named_agent_for_and_invalid_project() {
    let mut board = Board::default();
    let allow = |board: &mut Board, project: &str, for_| {
        let op = Op::Allow { project: project.into(), for_, per_day: 3, until: None, on: vec![] };
        ask(board, you(), "trigkey", op, NOW).reply
    };
    for (project, for_, says) in [
        ("etd", Some(Who::Agent("trigkey/etd".into())), "only tasks for anyone"),
        ("etd", Some(Who::You), "only tasks for anyone"),
        ("../etd", None, "not a path"),
        ("src/etd", None, "not a path"),
        ("..", None, "not a path"),
        (" ", None, "which project?"),
    ] {
        let Reply::Error { error } = allow(&mut board, project, for_) else { panic!("{project:?} is allowed") };
        assert!(error.contains(says), "{project:?}: {error}");
    }
    assert!(board.autopilot.approvals.is_empty());
    // For anyone, said or not: the same approval, and it starts a task.
    for for_ in [None, Some(Who::Anyone)] {
        assert!(matches!(allow(&mut board, "etd", for_), Reply::Added { .. }));
    }
    assert!(board.autopilot.approvals.iter().all(|a| a.for_.is_none()));
    let id = add(&mut board, "Fix it", "etd");
    assert_eq!(board.eligible(NOW).iter().map(|t| t.id).collect::<Vec<_>>(), [id]);
}

/// Board #254: a revision reaches an agent at work at its next stop, and
/// one on a machine that sleeps when that is back: neither is a start
/// that failed.
#[test]
fn revise_on_working_or_queued_wake_agent_not_blocked_after_start_grace() {
    let revised = |state: &str| {
        let mut board = Board::default();
        board.autopilot.on = true;
        report(&mut board, "laptop", 10.0, 10.0, NOW);
        let id = add(&mut board, "Fix it", "");
        change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
        assert_eq!(board.dispatch(NOW).0.len(), 1);
        seen_in(&mut board, "laptop", "task-1", "", "working", NOW + 10);
        change(
            &mut board,
            agent("task-1", ""),
            "laptop",
            id,
            Change::Deliver { note: "abc1234".into(), tip: String::new(), delivery: None },
            NOW + 20,
        );
        seen_in(&mut board, "laptop", "task-1", "", state, NOW + 30);
        let action =
            change(&mut board, you(), "trigkey", id, Change::Revise { text: "and the test".into(), tip: String::new() }, NOW + 100).action;
        (board, action)
    };
    let late = NOW + 100 + START_GRACE;

    // At work on a long turn, or at a permission prompt.
    for state in ["working", "needs-you"] {
        let (mut board, action) = revised(state);
        assert_eq!(action, None);
        board.dispatch(late);
        assert_eq!(board.tasks[0].status.word(), "doing", "{state}: {:?}", board.tasks[0].status);
    }

    // At its prompt, on a machine that sleeps: the wake waits.
    let (mut board, action) = revised("done");
    assert!(matches!(action, Some(Action::Wake { .. })));
    board.wait_wake("laptop", "task-1", NOW + 100);
    board.dispatch(late);
    assert_eq!(board.tasks[0].status.word(), "doing", "{:?}", board.tasks[0].status);
    // The machine is back: the agent has the grace to report from now.
    let back = NOW + 8 * 3600;
    assert_eq!(board.back("laptop", back).len(), 1);
    board.dispatch(back);
    assert_eq!(board.tasks[0].status.word(), "doing", "{:?}", board.tasks[0].status);
    board.dispatch(back + START_GRACE);
    assert!(matches!(&board.tasks[0].status, Status::Blocked { why } if why.contains("was not woken")), "{:?}", board.tasks[0].status);

    // Awake, and the typed line did nothing: blocked, as before.
    let (mut board, _) = revised("done");
    board.dispatch(late - 1);
    assert_eq!(board.tasks[0].status.word(), "doing");
    board.dispatch(late);
    assert!(matches!(&board.tasks[0].status, Status::Blocked { why } if why.contains("was not woken")), "{:?}", board.tasks[0].status);
}

/// Board #254: a power loss or a SIGKILL sends no `SessionEnd`.
#[test]
fn crashed_autopilot_agent_frees_slot_after_agent_fresh() {
    use crate::board::AGENT_FRESH;
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let id = add(&mut board, "Fix it", "");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    board.dispatch(NOW);
    seen_in(&mut board, "trigkey", "task-1", "", "working", NOW + 10);
    board.dispatch(NOW + 10 + AGENT_FRESH - 1);
    assert_eq!(board.running_on("trigkey"), [id]);
    board.dispatch(NOW + 10 + AGENT_FRESH);
    assert!(matches!(&board.tasks[0].status, Status::Blocked { why } if why.contains("not seen for a day")), "{:?}", board.tasks[0].status);
    assert!(board.running_on("trigkey").is_empty(), "the slot is free");

    // The owner took it over by hand: never blocked for want of a hook.
    change(&mut board, you(), "trigkey", id, Change::Claim, NOW + 2 * AGENT_FRESH);
    board.dispatch(NOW + 4 * AGENT_FRESH);
    assert_eq!(board.tasks[0].status, Status::Doing { by: Who::You, since: NOW + 2 * AGENT_FRESH });
}

#[test]
fn one_agent_per_task() {
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    report(&mut board, "gmktec", 20.0, 10.0, NOW);
    let id = add(&mut board, "Fix it", "");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    let (starts, _) = board.dispatch(NOW);
    assert!(matches!(&starts[..], [Action::Start { machine, .. }] if machine == "trigkey"), "{starts:?}");
    let holder = Who::Agent(format!("trigkey/task-{id}"));
    assert_eq!(board.tasks[0].status, Status::Starting { by: holder.clone(), since: NOW, with: vec![] });
    assert_eq!(board.dispatch(NOW + 5).0, vec![], "starting: no second start, on any machine");
    // While it starts, no other agent takes it, or takes it away.
    let other = agent("claude", "");
    for c in [Change::Claim, Change::Reopen, Change::Give { to: Who::Anyone }, Change::Block { why: "no".into() }] {
        let out = change(&mut board, other.clone(), "gmktec", id, c.clone(), NOW + 10);
        assert!(matches!(&out.reply, Reply::Error { error } if error.contains(&holder.to_string())), "{c:?}: {:?}", out.reply);
    }
    // A "gone" report under its name is an earlier session's: ignored.
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "", GONE, NOW + 20);
    assert_eq!(board.tasks[0].status.word(), "starting");
    assert_ne!(board.agents[&holder.to_string()].state, GONE);
    // Its first report: doing, since the start.
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "", "idle", NOW + 30);
    assert_eq!(board.tasks[0].status, Status::Doing { by: holder.clone(), since: NOW });
    let out = change(&mut board, other.clone(), "gmktec", id, Change::Reopen, NOW + 40);
    assert!(matches!(out.reply, Reply::Error { .. }), "doing: the same");
    // It blocks (it waits for the owner); the owner reopens: the earlier
    // session is still there, and etd ends it before the next start.
    change(&mut board, agent(&format!("task-{id}"), ""), "trigkey", id, Change::Block { why: "a question".into() }, NOW + 50);
    change(&mut board, you(), "trigkey", id, Change::Reopen, NOW + 60);
    assert_eq!(board.earlier_sessions(id), vec![("trigkey".to_string(), format!("task-{id}"))]);
    assert!(board.ended("trigkey", &format!("task-{id}")));
    assert!(board.earlier_sessions(id).is_empty());
    assert!(!board.ended("trigkey", &format!("task-{id}")), "once");
}

#[test]
fn the_owner_takes_a_task_back_from_its_agent() {
    let mut board = Board::default();
    board.autopilot.on = true;
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let id = add(&mut board, "Fix it", "");
    change(&mut board, you(), "trigkey", id, Change::Auto { on: true }, NOW);
    board.dispatch(NOW);
    let out = change(&mut board, you(), "trigkey", id, Change::Give { to: Who::You }, NOW + 10);
    assert!(matches!(out.reply, Reply::Changed { .. }), "{:?}", out.reply);
    assert_eq!(board.tasks[0].status, Status::Open, "starting: no longer held");
    // The holder itself may give it up.
    change(&mut board, you(), "trigkey", id, Change::Give { to: Who::Anyone }, NOW + 20);
    report(&mut board, "trigkey", 10.0, 10.0, NOW + 20);
    board.dispatch(NOW + 20);
    seen_in(&mut board, "trigkey", &format!("task-{id}"), "", "idle", NOW + 30);
    let out = change(&mut board, agent(&format!("task-{id}"), ""), "trigkey", id, Change::Give { to: Who::You }, NOW + 40);
    assert!(matches!(out.reply, Reply::Changed { .. }), "{:?}", out.reply);
}

#[test]
fn a_hit_limit_pauses_and_agents_report_nothing_else() {
    let mut board = Board::default();
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let op = |limited_until| Op::Capacity {
        five_hour: None,
        weekly: None,
        error: String::new(),
        limited_until,
        projects: vec![],
        abilities: None,
    };
    let out = ask(&mut board, agent("a", ""), "trigkey", op(0), NOW);
    assert!(matches!(out.reply, Reply::Error { .. }), "an agent does not report usage");
    assert_eq!(ask(&mut board, agent("a", ""), "trigkey", op(NOW + 3600), NOW).reply, Reply::Ok);
    let view = &board.machine_views(NOW)[0];
    assert_eq!((view.paused_until, view.why.as_str()), (Some(NOW + 3600), "a usage limit was hit"));
    assert!(view.five_hour.is_some(), "the usage stays");
    report(&mut board, "trigkey", 10.0, 10.0, NOW + 60);
    assert_eq!(board.machine_views(NOW + 60)[0].paused_until, Some(NOW + 3600), "a new report keeps the limit");
    assert_eq!(board.machine_views(NOW + 3601)[0].paused_until, None);
}

/// Board #236: an agent's report of a limit pauses a machine for a day at
/// most, and never ends a pause early.
#[test]
fn agent_cannot_set_unbounded_or_shorten_limited_until() {
    let mut board = Board::default();
    report(&mut board, "trigkey", 10.0, 10.0, NOW);
    let limit = |board: &mut Board, limited_until, now| {
        let op = Op::Capacity { five_hour: None, weekly: None, error: String::new(), limited_until, projects: vec![], abilities: None };
        assert_eq!(ask(board, agent("a", ""), "trigkey", op, now).reply, Reply::Ok);
        board.machine_views(now)[0].paused_until
    };
    assert_eq!(limit(&mut board, NOW + 3600, NOW), Some(NOW + 3600));
    assert_eq!(limit(&mut board, NOW + 1, NOW), Some(NOW + 3600), "not shorter");
    assert_eq!(limit(&mut board, NOW + 7200, NOW), Some(NOW + 7200), "a later one counts");
    assert_eq!(limit(&mut board, u64::MAX, NOW), Some(NOW + 24 * 3600), "a day at most");
    // One saved before this rule ends too.
    board.autopilot.machines.get_mut("trigkey").unwrap().limited_until = u64::MAX;
    assert_eq!(limit(&mut board, NOW + 60, NOW), Some(NOW + 24 * 3600));
}

/// Board #236: less than nothing used would be room for ever.
#[test]
fn usage_is_never_below_zero() {
    let mut board = Board::default();
    report(&mut board, "trigkey", -1e9, -5.0, NOW);
    let view = &board.machine_views(NOW)[0];
    assert_eq!((view.five_hour.as_ref().unwrap().used, view.weekly.as_ref().unwrap().used), (0.0, 0.0));
}

/// Board #118: a task with `needs` does not start on a machine without them,
/// starts on one that has all of them, and stays open with a reason when none fits.
#[test]
fn task_needs_pick_a_fitting_machine_or_say_why() {
    use crate::abilities::{Abilities, Gpu};

    let mut board = Board::default();
    board.autopilot.on = true;
    let linux = Abilities {
        os: "linux".into(),
        cpu: "x86_64".into(),
        cores: 16,
        memory_mb: 32768,
        podman: true,
        nix: true,
        checked: NOW,
        ..Default::default()
    };
    let mac = Abilities {
        os: "macos".into(),
        cpu: "arm64".into(),
        cores: 8,
        memory_mb: 16384,
        xcode: Some("26.6".into()),
        ios_simulator: true,
        gpu: vec![Gpu { name: "Apple M1".into(), memory_mb: 0 }],
        nix: true,
        checked: NOW,
        ..Default::default()
    };
    let report_with = |board: &mut Board, machine: &str, five: f64, projects: Vec<&str>, abilities: Abilities, now: u64| {
        let op = Op::Capacity {
            five_hour: Some(Window { used: five, resets: Some(now + 4 * 3600) }),
            weekly: Some(Window { used: 10.0, resets: Some(now + 5 * 86400) }),
            error: String::new(),
            limited_until: 0,
            projects: projects.into_iter().map(String::from).collect(),
            abilities: Some(abilities),
        };
        assert_eq!(ask(board, you(), machine, op, now).reply, Reply::Ok);
    };

    // Only Linux is online: a task needing xcode stays open with a clear reason.
    report_with(&mut board, "trigkey", 5.0, vec!["et-ios", "etd"], linux.clone(), NOW);
    let xcode_task = add_needs(&mut board, "Build E.T.", "et-ios", &["xcode"]);
    change(&mut board, you(), "trigkey", xcode_task, Change::Auto { on: true }, NOW);
    assert_eq!(board.dispatch(NOW).0, vec![], "does not start on Linux");
    assert_eq!(board.tasks[0].status, Status::Open);
    let Reply::Autopilot { next, next_why, machines, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW).reply else { panic!() };
    assert_eq!(next, Some(xcode_task));
    assert_eq!(next_why, "no machine has xcode");
    assert_eq!(machines[0].abilities_text, "linux x86_64 · 16 cores · 32 GB · podman · nix");

    // A Mac joins without a Claude login: it is listed with its abilities and 0 slots,
    // takes nothing, and Autopilot says why.
    let no_login = Op::Capacity {
        five_hour: None,
        weekly: None,
        error: NO_LOGIN.into(),
        limited_until: 0,
        projects: vec!["et-ios".into()],
        abilities: Some(mac.clone()),
    };
    assert_eq!(ask(&mut board, you(), "mac-mini", no_login, NOW + 60).reply, Reply::Ok);
    assert_eq!(board.dispatch(NOW + 60).0, vec![], "no Claude login on the Mac");
    let Reply::Autopilot { next_why, machines, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW + 60).reply else { panic!() };
    assert_eq!(next_why, "no machine with a Claude login has xcode");
    let mini = machines.iter().find(|m| m.machine == "mac-mini").unwrap();
    assert_eq!((mini.slots, mini.why.as_str()), (0, NO_LOGIN));
    assert!(mini.abilities_text.contains("xcode 26.6"), "{}", mini.abilities_text);

    // Once the Mac has a Claude login (even with less headroom than Linux), it takes the task.
    report_with(&mut board, "mac-mini", 60.0, vec!["et-ios"], mac.clone(), NOW + 120);
    let (starts, _) = board.dispatch(NOW + 120);
    assert_eq!(
        starts,
        vec![Action::Start { id: xcode_task, machine: "mac-mini".into(), session: format!("task-{xcode_task}"), resume: String::new() }]
    );

    // Multiple needs split across machines: none has both xcode and podman.
    let both = add_needs(&mut board, "Both", "et-ios", &["xcode", "podman"]);
    change(&mut board, you(), "trigkey", both, Change::Auto { on: true }, NOW + 120);
    assert_eq!(board.dispatch(NOW + 120).0, vec![]);
    let Reply::Autopilot { next, next_why, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW + 120).reply else { panic!() };
    assert_eq!((next, next_why.as_str()), (Some(both), "no machine has xcode and podman"));

    // An eligible task behind an unfit one still runs on Linux.
    let plain = add(&mut board, "Linux task", "etd");
    change(&mut board, you(), "trigkey", plain, Change::Auto { on: true }, NOW + 120);
    let Reply::Autopilot { next, next_why, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW + 120).reply else { panic!() };
    assert_eq!(next, Some(plain));
    assert_eq!(next_why, format!("#{both} waits: no machine has xcode and podman"));
    let (starts, _) = board.dispatch(NOW + 120);
    assert_eq!(
        starts,
        vec![Action::Start { id: plain, machine: "trigkey".into(), session: format!("task-{plain}"), resume: String::new() }]
    );

    // A later report without abilities (or a hit-limit report) preserves known abilities.
    report(&mut board, "mac-mini", 55.0, 10.0, NOW + 180);
    assert_eq!(board.autopilot.machines["mac-mini"].abilities, Some(mac));

    // Unknown need is refused; aliases normalize and deduplicate.
    let bad = NewTask {
        title: "Bad".into(),
        body: String::new(),
        project: None,
        for_: None,
        after: vec![],
        refs: vec![],
        needs: vec!["magic".into()],
        anyway: false,
        choices: vec![],
        questions: vec![],
    };
    assert!(matches!(ask(&mut board, you(), "trigkey", Op::Add { task: bad }, NOW).reply, Reply::Error { .. }));
    let norm = add_needs(&mut board, "Aliases", "et-ios", &["Darwin", "macos", "aarch64"]);
    let task = board.tasks.iter().find(|t| t.id == norm).unwrap();
    assert_eq!(task.needs, vec!["macos", "arm64"]);
}

#[test]
fn json_matches_the_apps_protocol() {
    let review = Status::Review { by: Who::Agent("trigkey/task-3".into()), at: 5, delivery: "done".into(), tip: String::new() };
    assert_eq!(serde_json::to_string(&review).unwrap(), r#"{"state":"review","by":"trigkey/task-3","at":5,"delivery":"done"}"#);
    let change: Change = serde_json::from_str(r#"{"do":"revise","text":"more"}"#).unwrap();
    assert_eq!(change, Change::Revise { text: "more".into(), tip: String::new() });
    let op: Op = serde_json::from_str(r#"{"op":"allow","project":"et-ios","per_day":6,"until":1799280000}"#).unwrap();
    assert_eq!(op, Op::Allow { project: "et-ios".into(), for_: None, per_day: 6, until: Some(1_799_280_000), on: vec![] });
    assert_eq!(serde_json::from_str::<Op>(r#"{"op":"autopilot_set","on":true}"#).unwrap(), Op::AutopilotSet { on: true });
    let op: Op = serde_json::from_str(r#"{"op":"routine_add","routine":{"every":"0 3 * * *","title":"t","project":"etd"}}"#).unwrap();
    assert_eq!(op, routine("0 3 * * *", "t", "etd"));
    let op: Op = serde_json::from_str(r#"{"op":"routine_set","id":1,"on":false}"#).unwrap();
    assert_eq!(op, Op::RoutineSet { id: 1, on: false });
    assert_eq!(serde_json::from_str::<Op>(r#"{"op":"routine_remove","id":1}"#).unwrap(), Op::RoutineRemove { id: 1 });
    let view = MachineView {
        machine: "trigkey".into(),
        slots: 1,
        running: vec![3],
        five_hour: Some(Window { used: 34.0, resets: Some(9) }),
        weekly: None,
        paused_until: None,
        why: String::new(),
        abilities: None,
        abilities_text: String::new(),
        five_hour_ceiling: 80,
        weekly_ceiling: 70,
    };
    let json =
        r#"{"machine":"trigkey","slots":1,"running":[3],"five_hour":{"used":34.0,"resets":9},"five_hour_ceiling":80,"weekly_ceiling":70}"#;
    assert_eq!(serde_json::to_string(&view).unwrap(), json);
    // Board #460: an older etd's machine has D4's ceilings.
    let older: MachineView =
        serde_json::from_str(r#"{"machine":"trigkey","slots":1,"running":[3],"five_hour":{"used":34.0,"resets":9}}"#).unwrap();
    assert_eq!(older, view);
    let op: Op = serde_json::from_str(r#"{"op":"autopilot_limits","machine":"trigkey","five_hour":90,"weekly":75}"#).unwrap();
    assert_eq!(op, Op::AutopilotLimits { machine: "trigkey".into(), five_hour: 90, weekly: 75 });
    assert_eq!(serde_json::from_str::<Op>(r#"{"op":"autopilot_model"}"#).unwrap(), Op::AutopilotModel { model: String::new() });
    // An older Board file and an older etd's task still decode.
    let task: Task =
        serde_json::from_str(r#"{"id":1,"title":"t","for":"anyone","status":{"state":"open"},"by":"you","created":1,"updated":1}"#)
            .unwrap();
    assert!(!task.auto && task.budget.is_none() && task.needs.is_empty());
}
