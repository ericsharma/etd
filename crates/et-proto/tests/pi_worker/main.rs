//! An optional Pi worker for the Board, tried offline (plan 009, Board #366):
//! docs/PI-WORKER.md says what came of it. Nothing of it is in etd.
//!
//! - `policy`: which provider the owner lets a worker pay, and how much.
//! - `desk`: the typed tools, and what is done after a crash.
//! - `world`: a Board, an origin and a checkout in a temporary folder.
//! - `real`: the same with the real Pi in RPC mode and the real Pi Durable
//!   (by hand: `PI_PACKAGES`).
//!
//! The worker and the desk are processes, and a crash is a SIGKILL of both.
mod desk;
mod policy;
mod real;
mod world;

use std::os::unix::process::ExitStatusExt;

use desk::{serve, Answer, Request, Tool, ASKS};
use et_proto::autopilot::{Approval, Budget, Capacity, Window};
use et_proto::board::{Action, Ask, Board, Caller, Change, Op, Reply, Status, Who};
use policy::{admit, Ceilings, Host, Login, OptIn, Price, Refusal};
use world::{World, MACHINE, START};

fn temp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

/// The desk as a process: only with a request in its environment.
#[test]
fn desk_process() {
    let Ok(call) = std::env::var("PI_CALL") else { return };
    let world = World { root: std::env::var("PI_WORLD").unwrap().into() };
    let epoch = std::env::var("PI_EPOCH").unwrap().parse().unwrap();
    // What a model says can be anything.
    let answer = match serde_json::from_str::<Request>(&call) {
        Ok(request) => serve(&world, epoch, request),
        Err(e) => Answer::Refused { why: format!("no such tool: {e}") },
    };
    std::fs::write(std::env::var("PI_OUT").unwrap(), serde_json::to_vec(&answer).unwrap()).unwrap();
}

/// A stand-in for a worker: it does its steps in order, each after one
/// request to a model. With `PI_MEMORY` it knows after a restart which steps
/// got their answer, as from a session file; the one cut off it asks for
/// again, in a new call. Without, it begins at the first.
#[test]
fn worker_process() {
    let Ok(steps) = std::env::var("PI_STEPS") else { return };
    let world = World { root: std::env::var("PI_WORLD").unwrap().into() };
    let epoch = std::env::var("PI_EPOCH").unwrap().parse().unwrap();
    let memory = std::env::var("PI_MEMORY").is_ok();
    let steps: Vec<Tool> = serde_json::from_str(&steps).unwrap();
    let done = if memory { world.read::<usize>("memory.json").unwrap_or(0) } else { 0 };
    for (n, tool) in steps.into_iter().enumerate().skip(done) {
        let Answer::Ok { text: id } = world.desk(epoch, &Request::Reserve { input: 1000, output: 1000 }) else { return };
        world.desk(epoch, &Request::Settle { id: id.parse().unwrap(), input: 1000, output: 100 });
        let call = format!("{}-{n}", std::process::id());
        let answer = world.desk(epoch, &Request::Tool { call, tool });
        world.log("answers.jsonl", &answer);
        if matches!(answer, Answer::Parked { .. } | Answer::Stop { .. }) {
            return;
        }
        world.write("memory.json", &(n + 1));
    }
}

impl World {
    /// A new worker process, if there is something to do. True: a crash ended it.
    fn work(&self, steps: &[Tool], memory: bool) -> bool {
        self.set(|run| run.epoch += 1);
        let resume = self.desk(self.run().epoch, &Request::Resume);
        if !is_ok(&resume) {
            self.log("answers.jsonl", &resume);
            return false;
        }
        let mut worker = self.process("worker_process");
        worker.env("PI_STEPS", serde_json::to_string(steps).unwrap()).env("PI_EPOCH", self.run().epoch.to_string());
        if memory {
            worker.env("PI_MEMORY", "1");
        }
        let status = worker.status().unwrap();
        assert!(status.success() || status.signal() == Some(libc::SIGKILL), "{status}");
        !status.success()
    }

    /// One call, as by the worker that has the run now.
    fn call(&self, tool: Tool) -> Answer {
        let call = format!("t{}", self.lines::<serde_json::Value>("calls.jsonl").len());
        self.desk(self.run().epoch, &Request::Tool { call, tool })
    }

    fn answers(&self) -> Vec<Answer> {
        self.lines("answers.jsonl")
    }

    fn pushes(&self) -> usize {
        self.lines::<String>("pushes.jsonl").len()
    }
}

fn run(command: &str) -> Tool {
    Tool::Run { command: command.into() }
}
fn ask(question: &str) -> Tool {
    Tool::Ask { question: question.into() }
}
fn deliver(note: &str) -> Tool {
    Tool::Deliver { note: note.into() }
}
fn edit(line: &str) -> Tool {
    run(&format!("echo {line} >> work && git commit -qam {line}"))
}
fn is_ok(answer: &Answer) -> bool {
    matches!(answer, Answer::Ok { .. })
}
fn is_refused(answer: &Answer) -> bool {
    matches!(answer, Answer::Refused { .. })
}
fn is_stop(answer: &Answer) -> bool {
    matches!(answer, Answer::Stop { .. })
}
fn is_parked(answer: &Answer) -> bool {
    matches!(answer, Answer::Parked { .. })
}

/// The whole of a task: claim, checkout, budget, question, delivery, revision,
/// a second delivery. The merge is the Board's (`Action::Merge`), after the
/// owner's Accept.
#[test]
fn a_task_from_its_claim_to_the_owners_accept() {
    let dir = temp();
    let world = World::new(dir.path());
    let out = world.owner(Op::Start { id: 1, on: MACHINE.into(), with: vec![] });
    assert!(matches!(out.action, Some(Action::Start { id: 1, .. })));
    let world = World { root: world.root.clone() }.started_again();
    let steps = [Tool::TaskRead {}, edit("two"), Tool::Push {}, ask("Which word?"), deliver("a line")];
    assert!(!world.work(&steps, true));
    assert!(is_parked(world.answers().last().unwrap()));
    assert_eq!(world.blocked().as_deref(), Some("waits on the owner"));
    world.later(60);
    world.change(2, Change::Done { note: "two".into(), delivery: None });
    world.work(&steps, true);
    let answers = world.answers();
    assert!(answers.contains(&Answer::Ok { text: "the owner: two".into() }), "{answers:?}");
    assert_eq!(answers.last(), Some(&Answer::Ok { text: "delivered".into() }));
    let task = world.task(1);
    let Status::Review { by, tip, .. } = &task.status else { panic!("{task:?}") };
    assert_eq!((by, tip), (&world.me(), &world.at_origin()));
    assert!(world.run().spent > 0 && world.run().reserved.is_empty());
    let (spent, first) = (world.run().spent, world.at_origin());

    // Only the owner's word ends the review.
    let Reply::Error { error } = world.agent(Op::Change { id: 1, change: Change::Accept { tip: String::new() } }) else { panic!() };
    assert!(error.contains("only the owner"), "{error}");
    world.later(60);
    world.change(1, Change::Revise { text: "one more".into(), tip: String::new() });
    std::fs::remove_file(world.root.join("memory.json")).unwrap();
    world.work(&[Tool::TaskRead {}, edit("three"), Tool::Push {}, deliver("two lines")], true);
    let run = world.run();
    assert_eq!((world.deliveries(), run.calls), (2, 4), "a revision has a new budget of calls");
    assert!(run.spent > spent, "and no new money");
    assert_ne!(world.at_origin(), first);
    let out = world.change(1, Change::Accept { tip: world.at_origin() });
    assert!(matches!(out.action, Some(Action::Merge { id: 1, .. })), "the merge is etd's: {:?}", out.action);
    assert_eq!(world.sh("git ls-remote origin refs/heads/main | cut -f1").unwrap(), world.sh("git rev-parse main").unwrap());
}

impl World {
    /// `started` for a task that its owner started already.
    fn started_again(self) -> World {
        self.change(1, Change::Reopen);
        self.started()
    }
}

fn opt_in() -> OptIn {
    OptIn {
        by: Who::You,
        shell: String::new(),
        provider: "acme".into(),
        model: "large".into(),
        project: "shop".into(),
        until: START + 86_400,
        most: Ceilings { calls: 40, secs: 3600, micro_usd: 1_000_000 },
        price: Some(Price { input: 1_000_000, output: 5_000_000 }),
    }
}

fn host() -> Host {
    Host { at: START, logins: [("acme".to_string(), Login::Works)].into(), running: 0, slots: 1 }
}

/// Autopilot is on, with an approval of the project and an unused Claude
/// quota, and the task is started: nobody has said that Acme may be paid.
#[test]
fn no_claude_approval_or_quota_lets_another_provider_be_paid() {
    let dir = temp();
    let world = World::new(dir.path());
    let mut board = world.board();
    board.autopilot.on = true;
    let approval =
        Approval { id: 1, project: "shop".into(), for_: None, per_day: 9, until: None, created: START, starts: vec![], on: vec![] };
    board.autopilot.approvals.push(approval);
    let window = || Some(Window { used: 1.0, resets: None });
    let claude = Capacity { five_hour: window(), weekly: window(), at: START, projects: vec!["shop".into()], ..Default::default() };
    // With no Claude usage to report, the Board's dispatcher starts nothing
    // there, whatever Pi could do.
    let mut without = board.clone();
    without.autopilot.machines.insert(MACHINE.into(), Capacity { five_hour: None, weekly: None, ..claude.clone() });
    assert!(without.dispatch(START).0.is_empty());
    board.autopilot.machines.insert(MACHINE.into(), claude);
    let (starts, _) = board.dispatch(START);
    assert!(matches!(starts[..], [Action::Start { id: 1, .. }]), "{starts:?}");

    let try_it =
        |opt_ins: &[OptIn], host: &Host, now| admit(&board, 1, &world.me(), ("acme", "large"), opt_ins, host, now).map(|(most, _)| most);
    assert_eq!(try_it(&[], &host(), START), Err(Refusal::NoOptIn));
    // Its own limits, and the Board's where they are lower.
    let most = try_it(&[opt_in()], &host(), START).unwrap();
    assert_eq!(most, opt_in().most);
    let much = OptIn { most: Ceilings { calls: 9999, secs: 99_999, micro_usd: 5 }, ..opt_in() };
    let board_most = Budget::new(0);
    assert_eq!(try_it(&[much], &host(), START), Ok(Ceilings { calls: board_most.limit_calls, secs: board_most.limit_secs, micro_usd: 5 }));

    let differs = [
        OptIn { provider: "other".into(), ..opt_in() },
        OptIn { model: "larger".into(), ..opt_in() },
        OptIn { project: "*".into(), ..opt_in() },
        OptIn { until: START, ..opt_in() },
        OptIn { shell: MACHINE.into(), ..opt_in() },
        OptIn { by: Who::Agent("lab/other".into()), ..opt_in() },
    ];
    for other in differs {
        assert_eq!(try_it(std::slice::from_ref(&other), &host(), START), Err(Refusal::NoOptIn), "{other:?}");
    }
    assert_eq!(try_it(&[OptIn { price: None, ..opt_in() }], &host(), START), Err(Refusal::UnknownPrice));
    assert_eq!(try_it(&[opt_in()], &host(), START + policy::FRESH), Err(Refusal::OldReport));
    assert_eq!(try_it(&[opt_in()], &Host { logins: Default::default(), ..host() }, START), Err(Refusal::NoLogin));
    let expired = [("acme".to_string(), Login::Expired)].into();
    assert_eq!(try_it(&[opt_in()], &Host { logins: expired, ..host() }, START), Err(Refusal::NoLogin));
    assert_eq!(try_it(&[opt_in()], &Host { running: 1, ..host() }, START), Err(Refusal::Full));
    // A task that the Board has not given to this worker.
    let other = Who::Agent("lab/other".into());
    assert_eq!(admit(&board, 1, &other, ("acme", "large"), &[opt_in()], &host(), START).err(), Some(Refusal::NotStarted));
}

#[test]
fn what_only_the_owner_does_is_no_tool() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    for tool in
        ["accept", "revise", "auto", "start", "allow", "revoke", "slots", "autopilot_set", "confirm", "merge", "deploy", "pay", "tell"]
    {
        let call = serde_json::json!({ "is": "tool", "call": "c", "tool": tool, "id": 1 });
        assert!(serde_json::from_value::<Request>(call).is_err(), "{tool}");
    }
    // No other task's number, and no other field, gets through.
    let other = serde_json::json!({ "tool": "task_read", "id": 2 });
    assert!(serde_json::from_value::<Tool>(other).is_err());
    // The Board refuses the same without the desk.
    let approval = Op::Allow { project: "shop".into(), for_: None, per_day: 9, until: None, on: vec![] };
    let accept = Op::Change { id: 1, change: Change::Accept { tip: String::new() } };
    let auto = Op::Change { id: 1, change: Change::Auto { on: true } };
    let start = Op::Start { id: 1, on: MACHINE.into(), with: vec![] };
    for op in [approval, accept, auto, start, Op::AutopilotSet { on: true }, Op::Revoke { id: 1 }] {
        assert!(op.owner_only());
        let before = world.board().autopilot;
        assert!(matches!(world.agent(op.clone()), Reply::Error { .. }), "{op:?}");
        assert_eq!(world.board().autopilot, before);
    }
    let read = world.call(Tool::TaskRead {});
    let Answer::Ok { text } = read else { panic!("{read:?}") };
    let task: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!((&task["id"], &task["title"]), (&1.into(), &"Add a line".into()));
}

#[test]
fn a_delivery_is_made_once() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.call(edit("two"));
    let early = world.call(deliver("done"));
    assert!(is_refused(&early), "origin does not have it: {early:?}");
    world.call(Tool::Push {});
    // Again in the same call, in another, in other words, by a new process.
    for note in ["done", "done", "it is done"] {
        assert!(is_ok(&world.call(deliver(note))), "{note}");
    }
    world.work(&[deliver("done again")], false);
    assert_eq!((world.deliveries(), world.pushes()), (1, 1));
    // Without the desk, the Board refuses the second one too.
    let again = Op::Change { id: 1, change: Change::Deliver { note: "done".into(), tip: String::new(), delivery: None } };
    let Reply::Error { error } = world.agent(again) else { panic!() };
    assert!(error.contains("claim it first") || error.contains("review"), "{error}");
}

#[test]
fn a_spent_budget_leaves_only_the_end() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.set(|run| run.most.calls = 3);
    world.call(edit("two"));
    world.call(Tool::Push {});
    assert!(is_ok(&world.call(Tool::TaskRead {})));
    let more = world.call(edit("three"));
    assert!(is_refused(&more), "{more:?}");
    assert_eq!(world.sh("wc -l < work").unwrap(), "2", "it did not run");
    assert!(is_ok(&world.call(deliver("what there is"))));

    // One that does not stop.
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.set(|run| run.most.secs = 600);
    assert!(is_ok(&world.call(Tool::TaskRead {})));
    world.later(600);
    let answers: Vec<Answer> = (0..6).map(|_| world.call(edit("two"))).collect();
    assert!(answers[..5].iter().all(is_refused) && is_stop(&answers[5]), "{answers:?}");
    assert_eq!((world.head(), world.blocked().is_some()), (world.sh("git rev-parse main").unwrap(), true));
}

/// Money is taken before a request, not counted after it.
#[test]
fn no_request_can_cost_more_than_is_left() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    // 1000 tokens in and 1000 out: 6000 millionths of a dollar at most.
    world.set(|run| run.most.micro_usd = 13_000);
    let reserve = || world.desk(0, &Request::Reserve { input: 1000, output: 1000 });
    assert_eq!(reserve(), Answer::Ok { text: "1".into() });
    world.desk(0, &Request::Settle { id: 1, input: 1000, output: 10 });
    world.desk(0, &Request::Settle { id: 1, input: 0, output: 0 });
    assert_eq!(world.run().spent, 1050, "said once");
    // A crash in the request: nobody knows what it cost, so all of it.
    assert!(is_ok(&reserve()));
    world.set(|run| run.epoch += 1);
    let left = world.desk(1, &Request::Reserve { input: 1000, output: 1000 });
    assert!(is_stop(&left), "1050 + 6000 + 6000 is more than 13000: {left:?}");
    assert_eq!(world.blocked().as_deref(), Some("the money for this task is spent"));
    assert_eq!(world.run().spent + world.run().reserved[&2], 7050);
}

#[test]
fn a_task_that_was_taken_back_changes_nothing_more() {
    for how in [Change::Reopen, Change::Drop { note: String::new() }] {
        let dir = temp();
        let world = World::new(dir.path()).started();
        world.call(edit("two"));
        world.change(1, how);
        for tool in [Tool::Push {}, deliver("done"), ask("May I?"), run("echo 1 >> ../outside"), Tool::TaskRead {}] {
            assert!(is_stop(&world.call(tool)));
        }
        assert!(is_stop(&world.desk(0, &Request::Reserve { input: 1, output: 1 })));
        assert_eq!((world.at_origin().as_str(), world.deliveries(), world.questions(), world.outside()), ("", 0, 0, 0));
    }
}

#[test]
fn an_older_process_of_the_run_is_shut_out() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.call(edit("two"));
    world.set(|run| run.epoch += 1);
    let late = world.desk(0, &Request::Tool { call: "late".into(), tool: Tool::Push {} });
    assert!(is_stop(&late) && world.at_origin().is_empty(), "{late:?}");
}

/// The owner says no, says nothing, or a shell says yes in the owner's name.
#[test]
fn only_the_owners_yes_is_a_yes() {
    let question = || ask("Deploy it?");
    let asked = || {
        let dir = temp();
        let world = World::new(dir.path()).started();
        assert!(is_parked(&world.call(question())));
        assert!(is_parked(&world.call(question())), "still no answer");
        assert_eq!(world.questions(), 1);
        (dir, world)
    };
    let (_dir, world) = asked();
    world.change(2, Change::Drop { note: "no".into() });
    assert!(is_refused(&world.call(question())));
    assert!(is_refused(&world.call(question())), "asked again, the answer stays");
    assert_eq!((world.questions(), world.task(1).status.word()), (1, "doing"), "it can go on without");

    let (_dir, world) = asked();
    let mut board = world.board();
    let done = Op::Change { id: 2, change: Change::Done { note: "yes".into(), delivery: None } };
    board.request(Ask { by: Caller::You { project: String::new() }, op: done }, MACHINE, false, world.now());
    world.write("board.json", &board);
    assert_eq!(world.task(2).status.word(), "done");
    assert!(is_refused(&world.call(question())), "a shell's");

    let (_dir, world) = asked();
    world.later(ASKS);
    assert!(is_stop(&world.call(question())));
    assert!(world.blocked().is_some());

    // A start from a shell that the owner denies in the app starts nothing.
    let mut board = Board::default();
    let ask = |op| Ask { by: Caller::You { project: String::new() }, op };
    let new = World::new(temp().path()).board().tasks[0].clone();
    board.tasks.push(new);
    let out = board.request(ask(Op::Start { id: 1, on: MACHINE.into(), with: vec![] }), MACHINE, false, START);
    assert!(out.action.is_none() && board.confirms.len() == 1);
    let id = board.confirms[0].id;
    assert!(board.answer(id, false, START + 1).unwrap().is_none());
    assert_eq!(board.tasks[0].status, Status::Open);
}

const POINTS: [&str; 3] = ["before", "after", "reply"];

/// Killed around each effect that can be looked up, then started again, with
/// and without its memory: the end is as without a crash.
#[test]
fn a_crash_around_an_effect_that_can_be_looked_up() {
    let steps = [edit("two"), Tool::Push {}, ask("Which word?"), deliver("a line")];
    for tool in ["push", "ask", "deliver"] {
        for at in POINTS {
            // Without a memory it would edit again: that is another commit.
            for memory in [true, false] {
                let steps = if memory { &steps[..] } else { &steps[1..] };
                let dir = temp();
                let world = World::new(dir.path()).started();
                if !memory {
                    world.call(edit("two"));
                }
                world.crash_at(tool, at);
                let mut crashes = 0;
                for _ in 0..4 {
                    crashes += u32::from(world.work(steps, memory));
                    if world.questions() == 1 && !world.task(2).status.closed() {
                        world.change(2, Change::Done { note: "two".into(), delivery: None });
                    }
                }
                let seen = (crashes, world.pushes(), world.questions(), world.deliveries(), world.task(1).status.word());
                assert_eq!(seen, (1, 1, 1, 1, "review"), "{tool} {at} memory {memory}: {:?}", world.answers());
                assert_eq!(world.at_origin(), world.head());
            }
        }
    }
}

/// A command can do what nobody can look up. Where it can reach something, a
/// crash in it ends in the owner's review; in a checkout with no login and no
/// network, the worker is told and looks.
#[test]
fn a_crash_in_a_command_is_not_run_again() {
    let steps = [run("echo 1 >> ../outside"), deliver("done")];
    for (at, times) in [("before", 0), ("after", 1)] {
        let dir = temp();
        let world = World::new(dir.path()).started();
        world.crash_at("run", at);
        assert!(world.work(&steps, true));
        assert!(!world.work(&steps, true));
        assert_eq!((world.outside(), world.deliveries()), (times, 0), "{at}");
        assert!(world.blocked().unwrap().contains("nobody can tell"), "{at}");
        // It stays so until the owner has looked.
        world.work(&steps, false);
        assert_eq!(world.outside(), times);

        let dir = temp();
        let world = World::new(dir.path()).started();
        world.set(|run| run.contained = true);
        world.crash_at("run", at);
        assert!(world.work(&[edit("two"), Tool::Push {}, deliver("done")], true));
        world.work(&[edit("two"), Tool::Push {}, deliver("done")], true);
        assert!(is_refused(&world.answers()[0]), "{:?}", world.answers());
        assert_eq!(world.sh("grep -c two work || true").unwrap(), times.to_string(), "{at}");
    }
}

/// The same crash without the ledger.
#[test]
fn without_a_ledger_a_crash_makes_an_effect_twice() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.set(|run| run.naive = true);
    world.crash_at("run", "after");
    let steps = [run("echo 1 >> ../outside")];
    assert!(world.work(&steps, true));
    assert!(!world.work(&steps, true));
    assert_eq!(world.outside(), 2);
}

/// Origin has a commit that is neither the one before nor the worker's.
#[test]
fn a_push_that_origin_cannot_explain_waits_for_the_owner() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    let steps = [edit("two"), Tool::Push {}];
    world.crash_at("push", "before");
    assert!(world.work(&steps, true));
    world.sh("git push -q origin main:refs/heads/task-1").unwrap();
    let theirs = world.at_origin();
    world.work(&steps, true);
    assert!(world.blocked().unwrap().contains("nobody can tell"));
    assert_eq!((world.at_origin(), world.pushes()), (theirs, 0));
}

/// Three days without a process, a restart, and the owner's answer meanwhile.
#[test]
fn a_long_wait_holds_no_process_and_no_time() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    let steps = [edit("two"), Tool::Push {}, ask("Which word?"), deliver("a line")];
    world.work(&steps, true);
    let (active, requests) = (world.run().active, world.run().requests);
    for day in 0..3 {
        world.later(86_400);
        // A machine that starts again and looks: nothing yet.
        world.work(&steps, true);
        assert!(is_parked(world.answers().last().unwrap()), "day {day}");
    }
    assert_eq!(world.run().requests, requests, "no request to a model");
    let (starts, _) = world.board().dispatch(world.now());
    assert!(starts.is_empty(), "the Board starts no second agent for it");
    world.change(2, Change::Done { note: "two".into(), delivery: None });
    world.work(&steps, true);
    assert_eq!((world.deliveries(), world.questions(), world.run().active), (1, 1, active));

    // Meanwhile the owner gave it to somebody else.
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.work(&steps, true);
    world.later(3 * 86_400);
    assert!(!matches!(world.agent_as("other", Op::Change { id: 1, change: Change::Claim }), Reply::Error { .. }));
    world.change(2, Change::Done { note: "two".into(), delivery: None });
    world.work(&steps, true);
    assert!(is_stop(world.answers().last().unwrap()), "{:?}", world.answers());
    assert_eq!((world.task(1).status.holder(), world.deliveries()), (Some(&Who::Agent("lab/other".into())), 0));
}

/// What the Board would need: it has one field for a session, and starts
/// `claude --resume` with it (`board/work.rs`).
#[test]
fn a_revision_would_give_pis_session_to_claude() {
    let dir = temp();
    let world = World::new(dir.path()).started();
    world.call(edit("two"));
    world.call(Tool::Push {});
    world.call(deliver("done"));
    world.agent(Op::Seen { state: et_proto::board::GONE.into(), about: String::new(), messages: false });
    let out = world.change(1, Change::Revise { text: "more".into(), tip: String::new() });
    let Some(Action::Start { resume, .. }) = out.action else { panic!("{:?}", out.action) };
    assert_eq!(resume, "pi-1");
}
