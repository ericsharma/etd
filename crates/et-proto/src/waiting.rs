//! The start queue (Board #122): a start, or a message with `--wake`, for a
//! machine that is off waits on the Board until that machine is back. The
//! Board's machine tries it at the machine's next request (`back`), once:
//! what `back` returns waits no longer. After `WAIT_MAX` the task is open
//! again, and the owner gets one push (`expire_waits`).
use serde::{Deserialize, Serialize};

use crate::board::{Action, Board, Note, Push, Resume, Status, Task, Tree, Who, WAKEABLE};

/// How long a start or a wake waits for its machine.
pub const WAIT_MAX: u64 = 24 * 3600;

/// How long after a cleanup that found its machine off the next one may be
/// tried: a machine can ask and still not answer.
const CLEAN_AGAIN: u64 = 5 * 60;

/// A wake for an agent on a machine that is off. Its message is on the Board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingWake {
    pub machine: String,
    pub session: String,
    pub since: u64,
}

impl WaitingWake {
    fn agent(&self) -> String {
        format!("{}/{}", self.machine, self.session)
    }
}

/// What waited for a machine that is back: etd does `action` now. If the
/// machine is off again, it waits on, from the same `since`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    pub action: Action,
    pub since: u64,
}

fn fresh(since: u64, now: u64) -> bool {
    now.saturating_sub(since) < WAIT_MAX
}

/// The cleanup of `tree` waits for `machine`, and may be tried now.
fn clean_again(tree: &Tree, machine: &str, now: u64) -> bool {
    tree.off && tree.machine == machine && tree.tried.is_none_or(|at| now.saturating_sub(at) >= CLEAN_AGAIN)
}

impl Board {
    /// Task `id`, starting in `session` on `machine`, waits: that machine is
    /// off. `since`: when it began to wait, None: now. None if the task is no
    /// longer starting there (the owner took it back meanwhile).
    pub fn wait_start(&mut self, id: u32, machine: &str, session: &str, resume: &str, since: Option<u64>, now: u64) -> Option<Task> {
        let agent = Who::Agent(format!("{machine}/{session}"));
        let task = self.tasks.iter_mut().find(|t| t.id == id && matches!(&t.status, Status::Starting { by, .. } if *by == agent))?;
        if since.is_none() {
            let text = format!("{machine} is off or asleep: the agent starts when it is back (for 24 h)");
            task.notes.push(Note::new(Who::You, now, text));
        }
        task.status =
            Status::Waiting { machine: machine.into(), session: session.into(), since: since.unwrap_or(now), resume: resume.into() };
        task.updated = now;
        Some(task.clone())
    }

    /// The agent `<machine>/<session>` gets its wake when `machine` is back:
    /// one, also for several messages.
    pub fn wait_wake(&mut self, machine: &str, session: &str, since: u64) {
        match self.wakes.iter_mut().find(|w| w.machine == machine && w.session == session) {
            Some(wake) => wake.since = wake.since.max(since),
            None => self.wakes.push(WaitingWake { machine: machine.into(), session: session.into(), since }),
        }
    }

    /// A wake waits for the machine of `agent`.
    pub(crate) fn wake_waits(&self, agent: &str) -> bool {
        self.wakes.iter().any(|w| w.agent() == agent)
    }

    /// Something waits for `machine`.
    pub fn waits_for(&self, machine: &str, now: u64) -> bool {
        self.wakes.iter().any(|w| w.machine == machine)
            || self.tasks.iter().any(|t| match &t.status {
                Status::Waiting { machine: m, .. } => m == machine,
                status => status.closed() && t.trees.iter().any(|tree| clean_again(tree, machine, now)),
            })
    }

    /// `machine` is back: what waited for it, to do now. Its tasks are
    /// starting, so a second report at the same time finds nothing. A wake
    /// goes only to an agent still at its prompt with an unread message.
    /// Worktrees to remove there are in the next `cleanups`.
    pub fn back(&mut self, machine: &str, now: u64) -> Vec<Waited> {
        let mut out = vec![];
        for tree in self.tasks.iter_mut().flat_map(|t| &mut t.trees).filter(|t| clean_again(t, machine, now)) {
            (tree.tried, tree.off) = (None, false);
        }
        for task in &mut self.tasks {
            let Status::Waiting { machine: on, session, since, resume } = &task.status else { continue };
            if on != machine || !fresh(*since, now) {
                continue;
            }
            let action = Action::Start { id: task.id, machine: on.clone(), session: session.clone(), resume: resume.clone() };
            out.push(Waited { action, since: *since });
            task.status = Status::Starting { by: Who::Agent(format!("{on}/{session}")), since: now, with: vec![] };
            task.updated = now;
        }
        let (due, rest) = std::mem::take(&mut self.wakes).into_iter().partition(|w| w.machine == machine && fresh(w.since, now));
        self.wakes = rest;
        for wake in due {
            let agent = wake.agent();
            let at_prompt = self.agents.get(&agent).is_some_and(|a| WAKEABLE.contains(&a.state.as_str()));
            if at_prompt && self.unread(&agent) {
                // It has `START_GRACE` to report from now, not from the
                // revision that this wake is about (Board #254).
                for task in self.tasks.iter_mut().filter(|t| t.budget.is_some()) {
                    match &mut task.status {
                        Status::Doing { by, since } if by.to_string() == agent => *since = now,
                        _ => {}
                    }
                }
                out.push(Waited { action: Action::Wake { machine: wake.machine, session: wake.session }, since: wake.since });
            }
        }
        out
    }

    /// Ends what waited for `WAIT_MAX`: a task is open again (a revision keeps
    /// its Claude session for the next start there), a message stays unread. One push for each. The Board changed if there is a push, or
    /// if `wakes` got shorter.
    pub fn expire_waits(&mut self, now: u64) -> (Vec<Push>, bool) {
        let mut pushes = vec![];
        for task in &mut self.tasks {
            let Status::Waiting { machine, since, resume, .. } = &task.status else { continue };
            if fresh(*since, now) {
                continue;
            }
            task.resume = (!resume.is_empty()).then(|| Resume { machine: machine.clone(), claude_session: resume.clone() });
            let text = format!("{machine} was off for 24 h: not started, open again");
            pushes.push(Push::new(&Who::You, format!("#{} {}: {text}", task.id, task.title), Some(task.id)));
            task.notes.push(Note::new(Who::You, now, text));
            task.status = Status::Open;
            task.updated = now;
        }
        let (kept, over): (Vec<_>, Vec<_>) = std::mem::take(&mut self.wakes).into_iter().partition(|w| fresh(w.since, now));
        self.wakes = kept;
        let changed = !pushes.is_empty() || !over.is_empty();
        for wake in over {
            let agent = wake.agent();
            if self.unread(&agent) {
                let text = format!("{} was off for 24 h: {agent} was not woken; its message stays unread", wake.machine);
                pushes.push(Push::new(&Who::You, text, None));
            }
        }
        (pushes, changed)
    }

    fn unread(&self, agent: &str) -> bool {
        self.messages.iter().any(|m| m.read.is_none() && m.to.to_string() == agent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Ask, Caller, Change, NewTask, Op, Outcome, Reply};

    const NOW: u64 = 1_800_000_000;

    fn you() -> Caller {
        Caller::You { project: String::new() }
    }

    fn agent(session: &str) -> Caller {
        Caller::Agent { session: session.into(), claude_session: String::new(), project: String::new(), cwd: String::new() }
    }

    fn ask(board: &mut Board, by: Caller, machine: &str, op: Op, now: u64) -> Outcome {
        board.apply(Ask { by, op }, machine, now)
    }

    fn change(board: &mut Board, by: Caller, change: Change, now: u64) -> Reply {
        ask(board, by, "trigkey", Op::Change { id: 1, change }, now).reply
    }

    fn start(board: &mut Board, on: &str, now: u64) -> Option<Action> {
        ask(board, you(), "trigkey", Op::Start { id: 1, on: on.into(), with: vec![] }, now).action
    }

    /// Task #1, started on the laptop at `NOW`, which is off.
    fn waiting() -> Board {
        let mut board = Board::default();
        let task = NewTask {
            title: "Board tab".into(),
            body: String::new(),
            project: None,
            for_: Some(Who::Anyone),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
            choices: vec![],
            questions: vec![],
        };
        ask(&mut board, you(), "trigkey", Op::Add { task }, NOW);
        assert!(start(&mut board, "laptop", NOW).is_some());
        board.wait_start(1, "laptop", "task-1", "", None, NOW).unwrap();
        board
    }

    fn start_on(machine: &str) -> Action {
        Action::Start { id: 1, machine: machine.into(), session: "task-1".into(), resume: String::new() }
    }

    #[test]
    fn a_start_waits_for_its_machine_and_starts_once() {
        let mut board = waiting();
        let json = serde_json::to_value(&board.tasks[0].status).unwrap();
        assert_eq!(json, serde_json::json!({"state": "waiting", "machine": "laptop", "session": "task-1", "since": NOW}));
        assert!(board.waits_for("laptop", NOW) && !board.waits_for("trigkey", NOW));
        assert_eq!(board.back("trigkey", NOW + 50), [], "another machine's report");
        // Two reports together: the second finds nothing.
        assert_eq!(board.back("laptop", NOW + 60), [Waited { action: start_on("laptop"), since: NOW }]);
        assert_eq!(board.back("laptop", NOW + 60), []);
        assert_eq!(board.tasks[0].status, Status::Starting { by: Who::Agent("laptop/task-1".into()), since: NOW + 60, with: vec![] });
        // Off again before it started: it waits on, from the first time, with no second note.
        let notes = board.tasks[0].notes.len();
        board.wait_start(1, "laptop", "task-1", "", Some(NOW), NOW + 80).unwrap();
        assert_eq!(board.tasks[0].notes.len(), notes);
        assert_eq!(board.back("laptop", NOW + 90), [Waited { action: start_on("laptop"), since: NOW }]);
        ask(&mut board, agent("task-1"), "laptop", Op::Seen { state: "idle".into(), about: String::new(), messages: false }, NOW + 95);
        assert_eq!(board.tasks[0].status.word(), "doing");
        assert_eq!(board.wait_start(1, "laptop", "task-1", "", Some(NOW), NOW + 99), None, "it runs: it does not wait");
    }

    #[test]
    fn only_the_owner_cancels_or_moves_it() {
        let mut board = waiting();
        for take in [
            Change::Claim,
            Change::Reopen,
            Change::Done { note: String::new(), delivery: None },
            Change::Drop { note: String::new() },
            Change::Block { why: "x".into() },
            Change::Give { to: Who::You },
        ] {
            let Reply::Error { error } = change(&mut board, agent("other"), take, NOW + 1) else { panic!() };
            assert!(error.contains("starts when laptop is back"), "{error}");
        }
        // Another machine: it no longer waits for the laptop.
        assert_eq!(start(&mut board, "gmktec", NOW + 10), Some(start_on("gmktec")));
        assert_eq!(board.back("laptop", NOW + 20), []);
        // A start that is refused leaves the queue as it was.
        let mut board = waiting();
        assert_eq!(start(&mut board, "x; rm", NOW + 10), None);
        assert!(board.waits_for("laptop", NOW + 10));
        // Cancel.
        assert!(matches!(change(&mut board, you(), Change::Reopen, NOW + 20), Reply::Changed { .. }));
        assert_eq!((board.tasks[0].status.clone(), board.back("laptop", NOW + 30)), (Status::Open, vec![]));
        // Given to someone else: it waits no longer either.
        let mut board = waiting();
        change(&mut board, you(), Change::Give { to: Who::You }, NOW + 20);
        assert_eq!(board.tasks[0].status, Status::Open);
    }

    #[test]
    fn after_a_day_it_is_open_again_with_one_push() {
        let mut board = waiting();
        assert_eq!(board.expire_waits(NOW + WAIT_MAX - 1), (vec![], false));
        assert_eq!(board.back("laptop", NOW + WAIT_MAX), [], "too late to start");
        let (pushes, changed) = board.expire_waits(NOW + WAIT_MAX);
        assert_eq!((pushes.len(), pushes[0].task, changed), (1, Some(1), true));
        assert_eq!(pushes[0].body, "#1 Board tab: laptop was off for 24 h: not started, open again");
        assert_eq!(board.tasks[0].status, Status::Open);
        assert_eq!(board.expire_waits(NOW + WAIT_MAX + 1), (vec![], false));
    }

    /// Board #267: a revision that waited too long still knows its Claude
    /// session, on the machine that has the transcript.
    #[test]
    fn waiting_expiry_preserves_resume() {
        let revised = || {
            let mut board = waiting();
            let Status::Waiting { resume, .. } = &mut board.tasks[0].status else { panic!() };
            *resume = "abc-123".into();
            board
        };
        let resumed = |action: Option<Action>| match action {
            Some(Action::Start { resume, .. }) => resume,
            other => panic!("{other:?}"),
        };
        // Started there again by the owner, before the day is over.
        assert_eq!(resumed(start(&mut revised(), "laptop", NOW + 5)), "abc-123");
        let mut board = revised();
        board.expire_waits(NOW + WAIT_MAX);
        assert_eq!(board.tasks[0].status, Status::Open);
        assert_eq!(resumed(start(&mut board.clone(), "gmktec", NOW + WAIT_MAX + 1)), "", "gmktec has no transcript");
        assert_eq!(resumed(start(&mut board, "laptop", NOW + WAIT_MAX + 1)), "abc-123");
        // Used once: not for a start after someone else's work.
        change(&mut board, you(), Change::Reopen, NOW + WAIT_MAX + 2);
        assert_eq!(resumed(start(&mut board, "laptop", NOW + WAIT_MAX + 3)), "");
    }

    #[test]
    fn a_wake_waits_too() {
        let seen = |board: &mut Board, state: &str, now| {
            ask(board, agent("work"), "laptop", Op::Seen { state: state.into(), about: String::new(), messages: false }, now);
        };
        let tell = |board: &mut Board, now| {
            let op = Op::Tell { to: "laptop/work".parse().unwrap(), task: None, text: "rebase".into(), wake: true };
            assert!(matches!(ask(board, you(), "trigkey", op, now).action, Some(Action::Wake { .. })));
            board.wait_wake("laptop", "work", now);
        };
        let wake = Action::Wake { machine: "laptop".into(), session: "work".into() };
        let mut board = Board::default();
        seen(&mut board, "done", NOW);
        // Two messages: one line typed.
        tell(&mut board, NOW + 10);
        tell(&mut board, NOW + 20);
        assert_eq!(board.back("laptop", NOW + 60), [Waited { action: wake, since: NOW + 20 }]);
        assert_eq!(board.back("laptop", NOW + 60), []);
        // It works again when the laptop is back: it reads the message when it stops.
        tell(&mut board, NOW + 100);
        seen(&mut board, "working", NOW + 200);
        assert_eq!(board.back("laptop", NOW + 200), []);
        assert!(board.wakes.is_empty());
        // Off for a day: one push, the message stays unread.
        seen(&mut board, "done", NOW + 300);
        tell(&mut board, NOW + 300);
        let (pushes, changed) = board.expire_waits(NOW + 300 + WAIT_MAX);
        assert_eq!((pushes.len(), changed), (1, true));
        assert!(pushes[0].body.contains("laptop/work was not woken"), "{}", pushes[0].body);
        assert_eq!(board.expire_waits(NOW + 301 + WAIT_MAX), (vec![], false));
    }
}
