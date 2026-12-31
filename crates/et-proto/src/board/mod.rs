//! The Board (et-ios docs/PLAN-board.md): the network's tasks, who does each
//! one, the messages between the agents and the owner, and the agents seen.
//! One machine keeps it (etd `board`); this is the record and its rules,
//! with no I/O. It travels as JSON in `Request::Board` / `Response::Board`,
//! so a field can be added without a protocol change.
//!
//! Here: the record, and what a request does to it whatever it asks. Then
//! `types` (what it holds, and requests and answers), `ops` (each request),
//! `change` (a task's changes), `edit` (what it says) and `live` (the Live
//! Activities).
mod change;
mod edit;
mod live;
mod ops;
#[cfg(test)]
mod tests;
mod types;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::autopilot::Autopilot;
use crate::confirm::Confirm;

pub use live::{ActivityEvent, Live, LIVE_DONE, LIVE_MAX};
pub(crate) use ops::plain;
pub use types::*;

/// Messages kept; the oldest go first.
const MAX_MESSAGES: usize = 2000;
/// Agents in the record; the ones that ended leave first.
const MAX_AGENTS: usize = 1000;
/// Sessions with an opened time; the oldest go first.
const MAX_OPENED: usize = 1000;
/// Opened times are kept this long: in the app a session is quiet after a
/// day anyway.
const OPENED_KEEP: u64 = 2 * 24 * 3600;
/// Projects with a read position; the oldest go first.
const MAX_READ: usize = 1000;
/// A read position is kept this long: a project quiet for a year starts
/// again from the app's window.
const READ_KEEP: u64 = 366 * 24 * 3600;

/// An agent not seen for this long leaves `board.json`; a gone one leaves
/// it `AGENT_FRESH` after it was last seen.
pub const AGENT_KEEP: u64 = 7 * 24 * 3600;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Board {
    #[serde(default)]
    pub next_task: u32,
    #[serde(default)]
    pub next_message: u32,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub agents: BTreeMap<String, Agent>,
    /// The Live Activities on the owner's phones, by agent name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub live: BTreeMap<String, Live>,
    /// PLAN-autopilot.
    #[serde(default, skip_serializing_if = "Autopilot::is_default")]
    pub autopilot: Autopilot,
    /// Owner-only changes from a shell, waiting for the app (`confirm.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirms: Vec<Confirm>,
    #[serde(default, skip_serializing_if = "crate::confirm::none_yet")]
    pub next_confirm: u32,
    /// Wakes for agents on machines that are off (`waiting.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wakes: Vec<crate::waiting::WaitingWake>,
    /// Each machine's checkouts (`repos.rs`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, crate::repos::Machine>,
    /// Locks on shared machine resources, by name (`locks.rs`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locks: BTreeMap<String, crate::locks::Lock>,
    /// When the owner last had a session on the screen, on any device, by
    /// `<machine>/<session>` (Board #416).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub opened: BTreeMap<String, u64>,
    /// The owner's read position in each project, on any device, by project
    /// (`""`: no project; Board #351): Unix seconds of the Board's clock.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub read: BTreeMap<String, u64>,
    /// The devices' signed requests of the last minutes, `(nonce, at)`: each
    /// counts once (`signed.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signed: Vec<(u64, u64)>,
    /// While a shell's request is applied (`Board::request`): its machine,
    /// for the messages and notes it leaves. Else empty.
    #[serde(skip)]
    pub shell: String,
}

pub(crate) fn err(error: impl Into<String>) -> Outcome {
    Outcome { reply: Reply::Error { error: error.into() }, pushes: vec![], changed: false, action: None }
}

pub(crate) fn text_ok(what: &str, text: &str, max: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{what} is empty"));
    }
    if text.chars().count() > max {
        return Err(format!("{what} is longer than {max} characters"));
    }
    Ok(())
}

/// A text that may be empty.
fn short_ok(what: &str, text: &str) -> Result<(), String> {
    match text.trim().is_empty() {
        true => Ok(()),
        false => text_ok(what, text, MAX_TEXT),
    }
}

/// `items` are at most `MAX_LIST`.
fn list_ok<T>(what: &str, items: &[T]) -> Result<(), String> {
    match items.len() <= MAX_LIST {
        true => Ok(()),
        false => Err(format!("{what} has {} entries; {MAX_LIST} is the most", items.len())),
    }
}

/// The first `max` characters.
pub(crate) fn first_chars(text: String, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => text[..end].to_string(),
        None => text,
    }
}

impl Board {
    /// Applies one request. `machine`: the network's name for the machine
    /// it came from (the agent's machine). `Outcome::changed` is false for a
    /// request that only moved a time on (a poll, a beat): the caller keeps
    /// this Board, and does not save it for that.
    pub fn apply(&mut self, ask: Ask, machine: &str, now: u64) -> Outcome {
        if let Err(e) = ask.by.check() {
            return err(e);
        }
        let me = match &ask.by {
            Caller::You { .. } => Who::You,
            Caller::Agent { session, .. } => Who::Agent(format!("{machine}/{session}")),
        };
        let (mut seen, mut began) = (false, false);
        let before = self.agents.get(&me.to_string()).cloned();
        if let Caller::Agent { claude_session, project, cwd, .. } = &ask.by {
            let name = me.to_string();
            let known = before.clone();
            // A request from a gone agent: it is back (a resumed session), in
            // a state its next hook reports.
            let gone = known.as_ref().is_some_and(|a| a.state == GONE);
            let hook = matches!(ask.op, Op::Seen { .. });
            // Asked for it by etd itself (`etd move`), which knows only its
            // name: what is known stays, and one that is gone stays gone
            // (Board #159). A hook and a command always know their folder.
            let for_it = claude_session.is_empty() && project.is_empty() && cwd.is_empty() && !hook;
            // `etd lock run` can outlive its session, also into a next one by
            // that name (Board #143, #256): it says nothing of an agent that
            // is known, and is never the agent a task was started for.
            let beat = matches!(&ask.op, Op::Lock { .. } | Op::Unlock { .. });
            if !(for_it && gone || beat && known.is_some()) {
                let mut agent = Agent {
                    name: name.clone(),
                    machine: machine.to_string(),
                    claude_session: claude_session.clone(),
                    project: project.clone(),
                    cwd: cwd.clone(),
                    seen: now,
                    state: String::new(),
                    about: String::new(),
                    prompted: 0,
                };
                if let Some(known) = known {
                    agent.prompted = known.prompted;
                    if !gone {
                        (agent.state, agent.about) = (known.state, known.about);
                    }
                    // A command runs in any folder (`cd /tmp && etd task
                    // list`): only a hook says where the session works.
                    if !gone && !hook {
                        if !known.claude_session.is_empty() {
                            agent.claude_session = known.claude_session;
                        }
                        if !known.project.is_empty() || !known.cwd.is_empty() {
                            (agent.project, agent.cwd) = (known.project, known.cwd);
                        }
                    }
                }
                self.agents.insert(name, agent);
                seen = true;
            }
            // Its first request: the agent a task was started for runs. A
            // "gone" report is never that: it comes from an earlier session
            // by the same name, ended for this start (`Op::Seen` drops it).
            // Nor is what etd asks for an agent that is gone.
            let ended = matches!(&ask.op, Op::Seen { state, .. } if state == GONE);
            for task in self.tasks.iter_mut().filter(|_| seen && !ended && !beat) {
                if let Status::Starting { by, since, .. } = &task.status {
                    if *by == me {
                        task.status = Status::Doing { by: me.clone(), since: *since };
                        task.updated = now;
                        began = true;
                    }
                }
            }
        }
        let expired = self.prune_confirms(now);
        let mut out = match self.op(&me, &ask.by, machine, ask.op, now) {
            Ok(out) => out,
            Err(e) => err(e),
        };
        let news = match (&before, self.agents.get(&me.to_string())) {
            (Some(before), Some(agent)) => agent.news(before),
            (None, agent) => agent.is_some(),
            (Some(_), None) => true,
        };
        out.changed |= news | began | expired;
        out.changed |= self.prune(now);
        out
    }

    /// Keeps `message` under the next number. Over `MAX_MESSAGES` the oldest
    /// that was read goes; if none was, the oldest for an agent that is not
    /// known any more, and only then one that somebody can still read.
    pub(crate) fn message(&mut self, message: Message) -> u32 {
        self.next_message += 1;
        self.messages.push(Message { id: self.next_message, ..message });
        while self.messages.len() > MAX_MESSAGES {
            let earlier = &self.messages[..self.messages.len() - 1];
            let nobody = |m: &Message| matches!(&m.to, Who::Agent(name) if !self.agents.contains_key(name));
            let out = earlier.iter().position(|m| m.read.is_some()).or_else(|| earlier.iter().position(nobody));
            self.messages.remove(out.unwrap_or(0));
        }
        self.next_message
    }

    /// Sessions an earlier agent of task `id` may still run in
    /// (`<machine>/task-<id>`, not known to have ended): etd ends them before
    /// the task's next agent starts, so the task never has two.
    pub fn earlier_sessions(&self, id: u32) -> Vec<(String, String)> {
        let session = format!("task-{id}");
        self.agents
            .values()
            .filter(|a| a.state != GONE)
            .filter_map(|a| a.name.split_once('/').filter(|(_, s)| *s == session))
            .map(|(m, s)| (m.to_string(), s.to_string()))
            .collect()
    }

    /// The worktrees of closed tasks to remove now: once after the task is
    /// closed, and again when its agent's session ended after that (a running
    /// one keeps its worktree). A child agent's stays until its parent ended:
    /// the parent merges its branch. Marks them as tried.
    pub fn cleanups(&mut self, now: u64) -> Vec<Cleanup> {
        let mut out = vec![];
        for task in self.tasks.iter_mut().filter(|t| t.status.closed() && !t.parent_waits()) {
            for tree in &mut task.trees {
                let agent = self.agents.get(&format!("{}/task-{}", tree.machine, task.id));
                let due = tree.tried.is_none_or(|at| agent.is_some_and(|a| a.state == GONE && a.seen >= at));
                if due && session_ok(&tree.machine) && session_ok(&task.project) {
                    tree.tried = Some(now);
                    out.push(Cleanup { id: task.id, machine: tree.machine.clone(), project: task.project.clone() });
                }
            }
        }
        out
    }

    /// The machine of `cleanup` is off: etd tries again when it is back
    /// (`Board::back`). True the first time.
    pub fn cleanup_waits(&mut self, cleanup: &Cleanup) -> bool {
        let task = self.task_mut(cleanup.id).ok().filter(|t| t.status.closed());
        let tree = task.and_then(|t| t.trees.iter_mut().find(|t| t.machine == cleanup.machine));
        tree.is_some_and(|tree| !std::mem::replace(&mut tree.off, true))
    }

    /// etd removed the worktree of `cleanup`, or there was none.
    pub fn cleaned(&mut self, cleanup: &Cleanup) {
        if let Some(task) = self.task_mut(cleanup.id).ok().filter(|t| t.status.closed()) {
            task.trees.retain(|t| t.machine != cleanup.machine);
        }
    }

    /// etd ended `<machine>/<session>`: its agent is gone. True if the Board changed.
    pub fn ended(&mut self, machine: &str, session: &str) -> bool {
        match self.agents.get_mut(&format!("{machine}/{session}")) {
            Some(a) if a.state != GONE => {
                a.state = GONE.to_string();
                let (name, seen) = (Who::Agent(a.name.clone()), a.seen);
                self.parent_ended(|by| *by == name, seen);
                true
            }
            _ => false,
        }
    }

    /// Drops old agents from the record, the Live Activity records of agents
    /// it no longer has (iOS ends those within 8 h), old opened times and read
    /// positions, and the standing approvals that ended. True if any went.
    fn prune(&mut self, now: u64) -> bool {
        let (opened, read) = (self.opened.len(), self.read.len());
        self.opened.retain(|_, at| now.saturating_sub(*at) < OPENED_KEEP);
        while self.opened.len() > MAX_OPENED {
            let oldest = self.opened.iter().min_by_key(|(_, at)| **at).map(|(name, _)| name.clone());
            oldest.and_then(|name| self.opened.remove(&name));
        }
        self.read.retain(|_, at| now.saturating_sub(*at) < READ_KEEP);
        while self.read.len() > MAX_READ {
            let oldest = self.read.iter().min_by_key(|(_, at)| **at).map(|(project, _)| project.clone());
            oldest.and_then(|project| self.read.remove(&project));
        }
        let (agents, live, approvals) = (self.agents.len(), self.live.len(), self.autopilot.approvals.len());
        self.autopilot.approvals.retain(|a| a.valid(now));
        self.agents.retain(|_, a| {
            let age = now.saturating_sub(a.seen);
            age < AGENT_KEEP && !(a.state == GONE && age >= AGENT_FRESH)
        });
        while self.agents.len() > MAX_AGENTS {
            let oldest = self.agents.iter().min_by_key(|(_, a)| (a.state != GONE, a.seen)).map(|(name, _)| name.clone());
            oldest.and_then(|name| self.agents.remove(&name));
        }
        let kept = &self.agents;
        self.live.retain(|name, _| kept.contains_key(name));
        opened != self.opened.len()
            || read != self.read.len()
            || agents != self.agents.len()
            || live != self.live.len()
            || approvals != self.autopilot.approvals.len()
    }

    /// Whether to type the wake line for `to`, and what to tell the owner.
    pub(crate) fn wake_plan(&self, to: &Who) -> (Option<Action>, String) {
        let Some((machine, session)) = to.agent_parts() else {
            return (None, "only an agent can be woken".into());
        };
        let agent = self.agents.get(&to.to_string());
        let state = agent.map(|a| a.state.as_str()).unwrap_or("");
        if !session_ok(session) {
            return (None, format!("not woken: {session} is not a manymux session name"));
        }
        match state {
            s if WAKEABLE.contains(&s) && agent.is_some_and(|a| session == outside_name(&a.claude_session)) => {
                (None, format!("not woken: {to} is not in manymux; it reads the message at its next prompt"))
            }
            s if WAKEABLE.contains(&s) => {
                (Some(Action::Wake { machine: machine.to_string(), session: session.to_string() }), String::new())
            }
            "working" => (None, format!("not woken: {to} is working; it reads the message when it stops")),
            "needs-you" => (None, format!("not woken: {to} waits on you in its session (a typed line could answer that prompt)")),
            "" => (None, format!("not woken: no hook has reported {to}'s state")),
            GONE => (None, format!("not woken: {to}'s session has ended; it reads the message if it comes back")),
            other => (None, format!("not woken: {to} is {other}")),
        }
    }

    /// Where task `id` is in `tasks`.
    fn task_at(&self, id: u32) -> Result<usize, String> {
        self.tasks.iter().position(|t| t.id == id).ok_or_else(|| format!("no task #{id}"))
    }

    pub(crate) fn task(&self, id: u32) -> Result<&Task, String> {
        self.task_at(id).map(|at| &self.tasks[at])
    }

    pub(crate) fn task_mut(&mut self, id: u32) -> Result<&mut Task, String> {
        self.task_at(id).map(|at| &mut self.tasks[at])
    }

    /// `me`, and a machine alone (its one live agent), to
    /// full names. An unknown `<machine>/<session>` stays: it may come later.
    pub fn resolve(&self, who: Who, me: &Who, now: u64) -> Result<Who, String> {
        let Who::Agent(name) = &who else { return Ok(who) };
        if name == "me" {
            return Ok(me.clone());
        }
        if name.contains('/') {
            return Ok(who);
        }
        let found: Vec<&Agent> = self.agents.values().filter(|a| a.machine == *name && a.live(now)).collect();
        match found.as_slice() {
            [one] => Ok(Who::Agent(one.name.clone())),
            [] => Err(format!("no agent seen on {name} in the last day; name one as <machine>/<session>")),
            many => {
                let names: Vec<&str> = many.iter().map(|a| a.name.as_str()).collect();
                Err(format!("{name} has more than one agent: {}", names.join(", ")))
            }
        }
    }

    /// An agent's: for it, doing by it, and for anyone in its project (or in
    /// none). The owner's: everything.
    pub(super) fn default_list(&self, me: &Who, project: &str, all: bool) -> Vec<Task> {
        self.sorted(
            |t| {
                (all || (!t.status.closed() && t.waits_until().is_none()))
                    && (*me == Who::You
                        || t.for_ == *me
                        || matches!(&t.status, Status::Doing { by, .. } if by == me)
                        || t.child_of(me)
                        || (t.for_ == Who::Anyone && (t.project.is_empty() || t.project == project)))
            },
            me,
        )
    }

    /// Those for `me` first, then one that came back from a date (Board
    /// #450), then by status, then oldest first.
    pub(super) fn sorted(&self, keep: impl Fn(&Task) -> bool, me: &Who) -> Vec<Task> {
        let mut tasks: Vec<Task> = self.tasks.iter().filter(|t| keep(t)).cloned().collect();
        tasks.sort_by_key(|t| (t.for_ != *me, t.back == 0, t.status.rank(), t.id));
        tasks
    }

    /// Each task whose date came (Board #450): open again, first in its
    /// lists, with one push when it is for the owner. Also late: when the
    /// Board's machine was off on that day, at its first round after.
    pub fn come_back(&mut self, now: u64) -> (Vec<Push>, bool) {
        let (mut pushes, mut came) = (vec![], false);
        for task in self.tasks.iter_mut().filter(|t| t.waits_until().is_some_and(|at| at <= now)) {
            let why = match &task.status {
                Status::Blocked { why } => why.clone(),
                _ => String::new(),
            };
            task.notes.push(Note::new(Who::You, now, format!("back: its date came ({})", crate::time::utc(task.later))));
            (task.status, task.later, task.back, task.updated) = (Status::Open, 0, now, now);
            came = true;
            if task.for_ == Who::You {
                let why = if why.is_empty() || why == "later" { String::new() } else { format!(" ({why})") };
                pushes.push(Push::new(&Who::You, format!("#{} is back: {}{why}", task.id, task.title), Some(task.id)));
            }
        }
        (pushes, came)
    }
}
