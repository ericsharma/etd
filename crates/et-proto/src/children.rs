//! Child agents (Board #119): an agent gives a part of its work to a new
//! agent on any machine, waits, and uses its answer. A child is a Board task
//! with a `parent`; it runs as an Autopilot task does (its own worktree, the
//! budget, the hooks), but its delivery goes to the parent and not to the
//! owner's review.
//!
//! An agent starts one without the owner's tap, so these limits hold:
//! - only while Autopilot is on, in a project with a standing approval, on a
//!   machine that approval names, and each child counts in its `per_day`;
//! - at most `MAX_CHILDREN` at a time for one parent, and a child starts none;
//! - the child gets the parent's permission mode, never a wider one.
//!
//! No child is lost: when the parent ends first, the child is the owner's
//! (`Parent::ended`): its delivery waits in the owner's review, and a blocked
//! one is a task for the owner.
use serde::{Deserialize, Serialize};

use crate::autopilot::Budget;
use crate::board::{
    session_ok, text_ok, Action, Board, Caller, Change, Message, NewTask, Note, Op, Outcome, Push, Reply, Status, Task, Who, MAX_TEXT,
};
use crate::confirm::short;

/// Children of one parent at a time. One whose answer the parent has not
/// taken yet counts too.
pub const MAX_CHILDREN: usize = 2;
/// The parent's `etd agent wait` asked this recently: it gets the answer, so
/// it needs no message and no wake.
const WAITING: u64 = 60;
/// How the message about a child's end begins.
const NOTICE: &str = "Your child agent #";
/// Claude Code's permission modes, as its hooks report them and its
/// `--permission-mode` takes them. A parent whose mode is not known counts as
/// `default`, which asks before each change.
const MODES: [&str; 6] = ["default", "acceptEdits", "auto", "dontAsk", "bypassPermissions", "plan"];

/// Who started a child agent, on the child's task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parent {
    /// The agent that gets the answer.
    pub by: Who,
    /// The task that agent was doing then: the app shows the child below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<u32>,
    /// The parent's session ended first: the child is the owner's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    /// The parent's permission mode: the child's claude gets the same.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    /// When `etd agent wait` last asked.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waited: u64,
    /// The end of the child was told, to the parent or to the owner.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub told: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A child in the answer to `show` of its parent's task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildView {
    pub id: u32,
    pub title: String,
    /// The status in one word.
    pub state: String,
}

/// What `Board::children` asks of etd.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ends {
    pub pushes: Vec<Push>,
    /// `Action::Wake` of parents at their prompt.
    pub wakes: Vec<Action>,
    pub changed: bool,
}

impl Task {
    /// A child whose parent is still there: its answer is the parent's.
    pub fn parent_waits(&self) -> bool {
        self.parent.as_ref().is_some_and(|p| !p.ended)
    }

    /// A child of `who`, which is still there.
    pub(crate) fn child_of(&self, who: &Who) -> bool {
        self.parent.as_ref().is_some_and(|p| !p.ended && p.by == *who)
    }

    /// How a child stands, and its answer or the reason why there is none.
    fn answer(&self) -> (&'static str, String) {
        let last = || self.notes.last().map(|n| n.text.clone()).unwrap_or_default();
        let noted = |prefix: &str| self.notes.iter().rev().find_map(|n| n.text.strip_prefix(prefix)).map(String::from);
        match &self.status {
            Status::Starting { .. } | Status::Doing { .. } => ("working", String::new()),
            Status::Review { delivery, .. } => ("delivered", delivery.clone()),
            Status::Done { .. } => ("delivered", noted("delivered: ").unwrap_or_else(last)),
            Status::Blocked { why } => ("blocked", why.clone()),
            Status::Dropped { .. } => ("dropped", noted("blocked: ").unwrap_or_else(last)),
            Status::Open => ("open", "the owner took it back: no agent works on it now".into()),
        }
    }
}

/// The push for a delivery that waits for the owner's review.
pub(crate) fn review_push(id: u32, by: &Who, delivery: &str) -> Push {
    let first: String = delivery.lines().next().unwrap_or_default().chars().take(160).collect();
    Push { category: "review", ..Push::new(by, format!("#{id} delivered: {first}"), Some(id)) }
}

impl Board {
    /// The child task that `who` works on or was started for, whatever became
    /// of its parent.
    fn as_child(&self, who: &Who) -> Option<u32> {
        let own = who.agent_parts().and_then(|(_, session)| session.strip_prefix("task-")?.parse::<u32>().ok());
        self.tasks.iter().find(|t| t.parent.is_some() && (Some(t.id) == own || t.status.holder() == Some(who))).map(|t| t.id)
    }

    /// `Op::AgentStart`: a task with a parent, claimed for a new agent on
    /// machine `on` (empty: the parent's).
    pub(crate) fn start_child(
        &mut self,
        me: &Who,
        caller: &Caller,
        machine: &str,
        (prompt, project, on): (String, Option<String>, String),
        now: u64,
    ) -> Result<Outcome, String> {
        if me.agent_parts().is_none() {
            return Err("only an agent starts a child agent; you start one with `etd task add` and `etd task start N`".into());
        }
        if let Some(id) = self.as_child(me) {
            return Err(format!("you are a child agent (#{id}), and a child starts no child: say in your answer what is left to do"));
        }
        text_ok("the prompt", &prompt, MAX_TEXT)?;
        let project = project.unwrap_or_else(|| caller.project().to_string()).trim().to_string();
        if project.is_empty() {
            return Err("which project? (--project <repository folder name>)".into());
        }
        let on = if on.trim().is_empty() { machine.to_string() } else { on.trim().to_string() };
        if !session_ok(&project) || !session_ok(&on) {
            return Err(format!("~/{project} on {on}: a name that etd puts in no command"));
        }
        let open: Vec<String> = self.tasks.iter().filter(|t| t.child_of(me) && !t.status.closed()).map(|t| format!("#{}", t.id)).collect();
        if open.len() >= MAX_CHILDREN {
            return Err(format!(
                "you have {} child agents already ({}), the most at a time: take an answer first (`etd agent wait N`)",
                open.len(),
                open.join(", ")
            ));
        }
        let mode = self.agents.get(&me.to_string()).map(|a| a.mode.as_str()).unwrap_or_default();
        let mode = MODES.into_iter().find(|m| *m == mode).unwrap_or("default").to_string();
        if mode == "plan" {
            return Err("you are in plan mode, and a child gets your permission mode: it could not work or answer".into());
        }
        let approval = self.child_approval(&project, &on, now)?;
        self.child_machine(&project, &on, now)?;
        // The task that the parent took last.
        let task = self.tasks.iter().filter_map(|t| match &t.status {
            Status::Doing { by, since } if by == me => Some((*since, t.id)),
            _ => None,
        });
        let parent = Parent { by: me.clone(), task: task.max().map(|(_, id)| id), ended: false, mode, waited: 0, told: false };

        let first = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
        let new = NewTask {
            title: short(first, 100),
            body: prompt.clone(),
            project: Some(project),
            for_: Some(Who::Anyone),
            after: vec![],
            refs: vec![],
            needs: vec![],
        };
        let Reply::Added { id } = self.op(me, caller, machine, Op::Add { task: new }, now)?.reply else {
            return Err("the task was not added".into());
        };
        let session = format!("task-{id}");
        let agent = Who::Agent(format!("{on}/{session}"));
        self.count_start(approval, now);
        let task = self.tasks.iter_mut().find(|t| t.id == id).expect("added");
        // For its own agent: nobody else takes it, also when it is open again.
        task.for_ = agent.clone();
        task.status = Status::Starting { by: agent, since: now };
        task.budget = Some(Budget::new(now));
        task.branch = session.clone();
        task.tree_on(&on);
        task.parent = Some(parent);
        task.notes.push(Note {
            by: me.clone(),
            at: now,
            text: format!("child agent of {me}, started on {on} (standing approval {approval}, worktree branch {session})"),
        });
        Ok(Outcome {
            reply: Reply::Started { id, machine: on.clone(), session: session.clone() },
            pushes: vec![],
            changed: true,
            action: Some(Action::Start { id, machine: on, session, resume: String::new() }),
        })
    }

    /// `Op::AgentWait`: how child `id` of `me` stands. Its end (delivered or
    /// blocked) is the parent's from then on: the task is closed, and the
    /// answer stays in its notes, so asking again gives it again.
    pub(crate) fn wait_child(&mut self, me: &Who, id: u32, now: u64) -> Result<Outcome, String> {
        let task = self.task(id)?;
        let Some(parent) = task.parent.as_ref().filter(|p| p.by == *me) else {
            return Err(format!("#{id} is not your child agent (`etd task show {id}`)"));
        };
        if parent.ended && !task.status.closed() {
            return Err(format!("#{id} is the owner's now: your session had ended before its answer came"));
        }
        let (state, text) = task.answer();
        let agent = task.for_.clone();
        let reply = Reply::Answer { id, state: state.to_string(), text, by: agent.clone(), branch: task.branch.clone() };
        let taken = match state {
            "working" => {
                if let Some(parent) = self.tasks.iter_mut().find(|t| t.id == id).and_then(|t| t.parent.as_mut()) {
                    parent.waited = now;
                }
                None
            }
            "delivered" if !task.status.closed() => Some(Change::Done { note: format!("{me} took the answer") }),
            "blocked" => Some(Change::Drop { note: format!("{me} took the reason") }),
            _ => None,
        };
        if let Some(change) = taken {
            self.change(me, id, change, now)?;
        }
        if state != "working" {
            // The message about it says nothing new.
            for m in
                self.messages.iter_mut().filter(|m| m.to == *me && m.task == Some(id) && m.text.starts_with(NOTICE) && m.read.is_none())
            {
                m.read = Some(now);
            }
        }
        Ok(Outcome { reply, pushes: vec![], changed: true, action: None })
    }

    /// The parent of child `id` knows its end: it took it, or its start failed.
    pub fn child_told(&mut self, id: u32) {
        if let Some(parent) = self.tasks.iter_mut().find(|t| t.id == id).and_then(|t| t.parent.as_mut()) {
            parent.told = true;
        }
    }

    /// The children of task `id`, for `show`.
    pub(crate) fn child_views(&self, id: u32) -> Vec<ChildView> {
        let of = |t: &&Task| t.parent.as_ref().is_some_and(|p| p.task == Some(id));
        let view = |t: &Task| ChildView { id: t.id, title: t.title.clone(), state: t.status.word().into() };
        self.tasks.iter().filter(of).map(view).collect()
    }

    /// The session of each parent `ended` picks is over: its children are the
    /// owner's. True if there were any.
    pub(crate) fn parent_ended(&mut self, ended: impl Fn(&Who) -> bool, now: u64) -> bool {
        let mut changed = false;
        for task in &mut self.tasks {
            let Some(parent) = task.parent.as_mut().filter(|p| !p.ended && ended(&p.by)) else { continue };
            parent.ended = true;
            parent.told = false;
            changed = true;
            if !task.status.closed() {
                let text = format!("its parent {} ended first: it comes to the owner", parent.by);
                task.notes.push(Note { by: Who::You, at: now, text });
                task.updated = now;
            }
        }
        changed
    }

    /// The Board's machine runs it soon after each change, and every 2
    /// minutes. A child that delivered or is blocked: its parent gets a
    /// message, and is woken when it is at its prompt (it asked for this
    /// answer, so it needs no tap). A child whose parent ended first: the
    /// owner gets the push.
    pub fn children(&mut self, now: u64) -> Ends {
        let live: Vec<Who> = self.agents.values().filter(|a| a.live(now)).map(|a| Who::Agent(a.name.clone())).collect();
        let mut out = Ends { changed: self.parent_ended(|by| !live.contains(by), now), ..Ends::default() };
        for i in 0..self.tasks.len() {
            let task = &mut self.tasks[i];
            let Some(parent) = task.parent.as_mut() else { continue };
            if task.status.holder().is_some() {
                // At work (again): its next end is news.
                out.changed |= std::mem::take(&mut parent.told);
                continue;
            }
            let (id, agent) = (task.id, task.for_.clone());
            let text = match &task.status {
                _ if parent.told => continue,
                Status::Review { by, delivery, .. } if parent.ended => {
                    out.pushes.push(review_push(id, by, delivery));
                    None
                }
                Status::Blocked { why } if parent.ended => {
                    out.pushes.push(Push::new(&agent, format!("#{id} for you: {} (blocked: {why})", task.title), Some(id)));
                    task.for_ = Who::You;
                    None
                }
                _ if parent.ended || now.saturating_sub(parent.waited) < WAITING => continue,
                Status::Review { .. } => Some(format!("{NOTICE}{id} delivered. `etd agent wait {id}` gives you its answer.")),
                Status::Blocked { .. } => Some(format!("{NOTICE}{id} is blocked. `etd agent wait {id}` says why.")),
                // By the owner: the parent closes one only when it took the end.
                Status::Done { .. } | Status::Dropped { .. } => {
                    Some(format!("{NOTICE}{id} was closed by the owner. `etd agent wait {id}` says what there is."))
                }
                Status::Open => Some(format!("{NOTICE}{id} is open again: the owner took it back, and no agent works on it now.")),
                Status::Starting { .. } | Status::Doing { .. } => continue,
            };
            parent.told = true;
            task.updated = now;
            out.changed = true;
            let Some(text) = text else { continue };
            let to = parent.by.clone();
            out.wakes.extend(self.wake_plan(&to).0);
            self.message(Message { id: 0, from: agent, to, task: Some(id), text, at: now, read: None });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autopilot::Window;
    use crate::board::{Ask, GONE};

    const NOW: u64 = 1_800_000_000;

    fn agent(session: &str) -> Caller {
        Caller::Agent { session: session.into(), claude_session: String::new(), project: "etd".into(), cwd: String::new() }
    }

    fn you() -> Caller {
        Caller::You { project: String::new() }
    }

    fn ask(board: &mut Board, by: Caller, machine: &str, op: Op, now: u64) -> Outcome {
        board.apply(Ask { by, op }, machine, now)
    }

    fn report(board: &mut Board, machine: &str, five: f64, now: u64) {
        let window = |used| Some(Window { used, resets: Some(now + 7200) });
        let op = Op::Capacity {
            five_hour: window(five),
            weekly: window(10.0),
            error: String::new(),
            limited_until: 0,
            projects: vec!["etd".into(), "et-ios".into()],
            abilities: None,
        };
        ask(board, you(), machine, op, now);
    }

    fn seen(board: &mut Board, session: &str, state: &str, mode: &str, now: u64) {
        ask(board, agent(session), "trigkey", Op::Seen { state: state.into(), messages: false, mode: mode.into() }, now);
    }

    /// Autopilot on, etd approved (`per_day`), two machines, and the agent
    /// trigkey/work at work in mode auto.
    fn board(per_day: u32) -> Board {
        let mut board = Board::default();
        ask(&mut board, you(), "trigkey", Op::AutopilotSet { on: true }, NOW);
        let allow = Op::Allow { project: "etd".into(), for_: None, per_day, until: None, on: vec![] };
        ask(&mut board, you(), "trigkey", allow, NOW);
        report(&mut board, "trigkey", 10.0, NOW);
        report(&mut board, "gmktec", 10.0, NOW);
        seen(&mut board, "work", "working", "auto", NOW);
        board
    }

    fn start(board: &mut Board, by: &str, machine: &str, on: &str, now: u64) -> Result<u32, String> {
        let op = Op::AgentStart { prompt: "Count the tests\nin crates/etd".into(), project: None, on: on.into() };
        match ask(board, agent(by), machine, op, now).reply {
            Reply::Started { id, .. } => Ok(id),
            Reply::Error { error } => Err(error),
            other => panic!("{other:?}"),
        }
    }

    /// Child `id` on gmktec reports, then ends with `change`.
    fn ends(board: &mut Board, id: u32, change: Change, now: u64) -> Outcome {
        let child = agent(&format!("task-{id}"));
        ask(board, child.clone(), "gmktec", Op::Seen { state: "working".into(), messages: false, mode: "auto".into() }, now);
        ask(board, child, "gmktec", Op::Change { id, change }, now)
    }

    fn wait(board: &mut Board, by: &str, id: u32, now: u64) -> Result<(String, String), String> {
        match ask(board, agent(by), "trigkey", Op::AgentWait { id }, now).reply {
            Reply::Answer { state, text, .. } => Ok((state, text)),
            Reply::Error { error } => Err(error),
            other => panic!("{other:?}"),
        }
    }

    fn task(board: &Board, id: u32) -> &Task {
        board.tasks.iter().find(|t| t.id == id).unwrap()
    }

    #[test]
    fn a_child_starts_like_a_task_and_its_answer_is_the_parents() {
        let mut board = board(6);
        // The parent does a task: the child is below it.
        let new =
            NewTask { title: "Big".into(), body: String::new(), project: None, for_: None, after: vec![], refs: vec![], needs: vec![] };
        ask(&mut board, agent("work"), "trigkey", Op::Add { task: new }, NOW);
        ask(&mut board, agent("work"), "trigkey", Op::Change { id: 1, change: Change::Claim }, NOW);
        let op = Op::AgentStart { prompt: "Count the tests\nin crates/etd".into(), project: None, on: "gmktec".into() };
        let out = ask(&mut board, agent("work"), "trigkey", op, NOW);
        let session = "task-2".to_string();
        assert_eq!(out.reply, Reply::Started { id: 2, machine: "gmktec".into(), session: session.clone() });
        assert_eq!(out.action, Some(Action::Start { id: 2, machine: "gmktec".into(), session, resume: String::new() }));
        let child = task(&board, 2);
        assert_eq!((child.title.as_str(), child.project.as_str(), child.branch.as_str()), ("Count the tests", "etd", "task-2"));
        assert_eq!((child.status.word(), child.budget.is_some(), child.trees.len()), ("starting", true, 1));
        let parent = child.parent.clone().unwrap();
        assert_eq!((parent.by.to_string(), parent.task, parent.mode.as_str()), ("trigkey/work".into(), Some(1), "auto"));
        assert_eq!(board.autopilot.approvals[0].used_today(NOW), 1, "it counts in the approval's number");
        let Reply::Task { children, .. } = ask(&mut board, you(), "trigkey", Op::Show { id: 1 }, NOW).reply else { panic!() };
        assert_eq!(children, vec![ChildView { id: 2, title: "Count the tests".into(), state: "starting".into() }]);

        assert_eq!(wait(&mut board, "work", 2, NOW + 5).unwrap(), ("working".into(), String::new()));
        // Its `done` is a delivery too. No push, and nothing for the owner to review.
        let out = ends(&mut board, 2, Change::Done { note: "150 tests".into() }, NOW + 10);
        assert!(out.pushes.is_empty(), "{:?}", out.pushes);
        let Reply::Overview { review, .. } = ask(&mut board, you(), "trigkey", Op::Overview, NOW + 10).reply else { panic!() };
        assert!(review.is_empty());
        let refused = ask(&mut board, agent("other"), "trigkey", Op::Change { id: 2, change: Change::Reopen }, NOW + 10).reply;
        assert!(matches!(&refused, Reply::Error { error } if error.contains("waits for its parent trigkey/work")), "{refused:?}");
        assert!(wait(&mut board, "other", 2, NOW + 10).unwrap_err().contains("not your child"));
        assert!(!board.children(NOW + 12).changed, "the parent waits: no message, no wake");
        for _ in 0..2 {
            assert_eq!(wait(&mut board, "work", 2, NOW + 15).unwrap(), ("delivered".into(), "150 tests".into()), "again, too");
        }
        assert_eq!(task(&board, 2).status.word(), "done");
        assert!(board.messages.is_empty());
        // Its worktree stays while the parent may merge the branch.
        assert!(board.cleanups(NOW + 20).is_empty());
        seen(&mut board, "work", GONE, "", NOW + 30);
        assert_eq!(board.cleanups(NOW + 31).len(), 1);
    }

    #[test]
    fn a_child_keeps_to_its_limits() {
        let mut board = board(3);
        let first = start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap();
        // A child starts no child: by its session, before and after it ended.
        let refused = start(&mut board, &format!("task-{first}"), "gmktec", "trigkey", NOW).unwrap_err();
        assert!(refused.contains("a child starts no child"), "{refused}");
        // A third one at a time is refused, until the parent took an answer.
        start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap();
        ends(&mut board, first, Change::Deliver { note: "42".into() }, NOW);
        let refused = start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap_err();
        assert!(refused.contains("2 child agents already (#1, #2)"), "{refused}");
        wait(&mut board, "work", first, NOW).unwrap();
        start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap();
        // The approval's number for the day holds for children too.
        let refused = start(&mut board, "other", "trigkey", "gmktec", NOW).unwrap_err();
        assert!(refused.contains("used up: 3"), "{refused}");
        let refused = start(&mut board, &format!("task-{first}"), "gmktec", "trigkey", NOW).unwrap_err();
        assert!(refused.contains("a child starts no child"), "{refused}");
    }

    #[test]
    fn a_child_needs_the_owners_approval_and_a_fit_machine() {
        let mut board = board(9);
        let refused = |board: &mut Board, project: &str, on: &str, now: u64| {
            let op = Op::AgentStart { prompt: "x".into(), project: Some(project.into()), on: on.into() };
            match ask(board, agent("work"), "trigkey", op, now).reply {
                Reply::Error { error } => error,
                other => panic!("{project} on {on}: {other:?}"),
            }
        };
        assert!(refused(&mut board, "et-ios", "gmktec", NOW).contains("no standing approval for et-ios"));
        assert!(refused(&mut board, "etd; rm", "gmktec", NOW).contains("puts in no command"));
        assert!(refused(&mut board, "etd", "m1-mini", NOW).contains("has not reported"));
        assert!(refused(&mut board, "etd", "gmktec", NOW + 3600).contains("off or asleep"));
        report(&mut board, "gmktec", 95.0, NOW);
        assert!(refused(&mut board, "etd", "gmktec", NOW).contains("5-hour window 95 % used"));
        board.autopilot.machines.get_mut("gmktec").unwrap().error = "Rate limited".into();
        assert!(refused(&mut board, "etd", "gmktec", NOW).contains("cannot read its Claude usage (Rate limited)"));
        board.autopilot.machines.get_mut("trigkey").unwrap().projects.clear();
        assert!(refused(&mut board, "etd", "", NOW).contains("no repository ~/etd on trigkey"), "default: the parent's machine");
        report(&mut board, "gmktec", 10.0, NOW);
        // An approval for one machine, or for a named agent, covers no other child.
        board.autopilot.approvals[0].on = vec!["mac-mini".into()];
        assert!(refused(&mut board, "etd", "gmktec", NOW).contains("is for mac-mini, not gmktec"));
        board.autopilot.approvals[0] =
            crate::autopilot::Approval { on: vec![], for_: Some(Who::Agent("mac-mini/x".into())), ..board.autopilot.approvals[0].clone() };
        assert!(refused(&mut board, "etd", "gmktec", NOW).contains("no standing approval"));
        board.autopilot.approvals[0].for_ = None;
        board.autopilot.on = false;
        assert!(refused(&mut board, "etd", "gmktec", NOW).contains("Autopilot is off"));
        board.autopilot.on = true;
        seen(&mut board, "work", "working", "plan", NOW);
        assert!(refused(&mut board, "etd", "gmktec", NOW).contains("plan mode"));
        assert!(board.tasks.is_empty(), "nothing was added: {:?}", board.tasks);
        // The owner starts tasks, not children; a parent with no known mode has the one that asks.
        let op = Op::AgentStart { prompt: "x".into(), project: Some("etd".into()), on: "gmktec".into() };
        assert!(matches!(ask(&mut board, you(), "trigkey", op, NOW).reply, Reply::Error { error } if error.contains("only an agent")));
        let id = start(&mut board, "unknown", "trigkey", "gmktec", NOW).unwrap();
        assert_eq!(task(&board, id).parent.as_ref().unwrap().mode, "default");
    }

    #[test]
    fn a_parent_that_does_not_wait_is_told_and_woken() {
        let mut board = board(6);
        let id = start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap();
        ends(&mut board, id, Change::Block { why: "there is no crates/etd".into() }, NOW + 100);
        seen(&mut board, "work", "done", "", NOW + 101);
        let ends = board.children(NOW + 102);
        assert_eq!(ends.wakes, vec![Action::Wake { machine: "trigkey".into(), session: "work".into() }]);
        assert!(ends.pushes.is_empty());
        let m = &board.messages[0];
        assert_eq!((m.from.to_string(), m.to.to_string(), m.task), (format!("gmktec/task-{id}"), "trigkey/work".into(), Some(id)));
        assert!(!board.children(NOW + 110).changed, "once");
        assert_eq!(wait(&mut board, "work", id, NOW + 120).unwrap(), ("blocked".into(), "there is no crates/etd".into()));
        assert_eq!(task(&board, id).status.word(), "dropped");
        assert!(board.messages[0].read.is_some(), "the answer is there: the message says nothing new");
        assert_eq!(wait(&mut board, "work", id, NOW + 130).unwrap(), ("dropped".into(), "there is no crates/etd".into()));
        // The owner closed one: the parent hears of that too.
        let id = start(&mut board, "work", "trigkey", "gmktec", NOW + 140).unwrap();
        ask(&mut board, you(), "trigkey", Op::Change { id, change: Change::Drop { note: "not needed".into() } }, NOW + 150);
        assert_eq!(board.children(NOW + 151).wakes.len(), 1);
        assert!(board.messages[1].text.contains("closed by the owner") && !board.children(NOW + 152).changed);
        // One that never reported is blocked by the dispatcher: its parent hears of it too.
        let id = start(&mut board, "work", "trigkey", "gmktec", NOW + 200).unwrap();
        board.dispatch(NOW + 200 + crate::autopilot::START_GRACE);
        assert_eq!(board.children(NOW + 200 + crate::autopilot::START_GRACE).wakes.len(), 1);
        assert_eq!(task(&board, id).status.word(), "blocked");
    }

    #[test]
    fn children_of_an_ended_parent_come_to_the_owner() {
        let mut board = board(6);
        let delivered = start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap();
        let running = start(&mut board, "work", "trigkey", "gmktec", NOW).unwrap();
        ends(&mut board, delivered, Change::Deliver { note: "42\nand more".into() }, NOW + 100);
        seen(&mut board, "work", GONE, "", NOW + 101);
        // At once: a wait that outlived the session takes nothing.
        assert!(wait(&mut board, "work", delivered, NOW + 102).unwrap_err().contains("is the owner's now"));
        let out = board.children(NOW + 103);
        assert_eq!(out.pushes.len(), 1, "{out:?}");
        assert_eq!((out.pushes[0].body.as_str(), out.pushes[0].category), ("#1 delivered: 42", "review"));
        assert!(!board.children(NOW + 104).changed, "once");
        let push = &ends(&mut board, running, Change::Deliver { note: "43".into() }, NOW + 110).pushes[0];
        assert_eq!((push.body.as_str(), push.category), ("#2 delivered: 43", "review"));
        assert!(!board.children(NOW + 111).changed, "pushed already");
        let Reply::Overview { review, .. } = ask(&mut board, you(), "trigkey", Op::Overview, NOW + 112).reply else { panic!() };
        assert_eq!(review.iter().map(|t| t.id).collect::<Vec<_>>(), vec![delivered, running]);

        // Not seen for a day (its machine went off, no hook): ended too. A
        // blocked child is then a task for the owner.
        seen(&mut board, "late", "working", "auto", NOW + 200);
        let blocked = start(&mut board, "late", "trigkey", "gmktec", NOW + 200).unwrap();
        ends(&mut board, blocked, Change::Block { why: "a login".into() }, NOW + 300);
        assert!(board.children(NOW + 300).pushes.is_empty(), "the parent hears of it first");
        let out = board.children(NOW + 200 + crate::board::AGENT_FRESH);
        assert_eq!(out.pushes[0].body, "#3 for you: Count the tests (blocked: a login)");
        assert_eq!(task(&board, blocked).for_, Who::You);
    }

    #[test]
    fn an_old_board_has_no_parents() {
        let json = r#"{"id":1,"title":"t","for":"anyone","status":{"state":"open"},"by":"you","created":1,"updated":1}"#;
        let task: Task = serde_json::from_str(json).unwrap();
        assert!(task.parent.is_none() && !serde_json::to_string(&task).unwrap().contains("parent"));
    }
}
