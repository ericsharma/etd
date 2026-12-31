//! What the Board holds, its limits, and the requests and answers.
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::abilities::Abilities;
use crate::autopilot::{ApprovalView, Budget, MachineView, NewRoutine, RoutineView, Summary, Window, EVERY_PROJECT};
use crate::children::{ChildView, Parent};
use crate::confirm::{said_by, ConfirmView};
use crate::evidence::{Accepted, Delivery};

pub const MAX_TITLE: usize = 200;
pub const MAX_TEXT: usize = 8000;
/// `Start`'s `with`: the most tasks one agent takes after its first.
pub const MAX_WITH: usize = 9;

/// Standing approvals at one time, and routines.
pub(crate) const MAX_APPROVALS: usize = 100;
/// `after`, `refs`, `needs` and `on`, each.
pub(super) const MAX_LIST: usize = 100;
/// One of `refs`, and an error that a machine reports.
pub(super) const MAX_REF: usize = 1000;
/// The latest date a task waits for (`Change::Later`, Board #450).
pub const MAX_LATER: u64 = 5 * 366 * 24 * 3600;
/// Questions asked at once (Board #455): the most, and the longest one.
pub(super) const MAX_QUESTIONS: usize = 6;
pub(super) const MAX_QUESTION: usize = 300;
/// A question's choices (Board #447): the most, and the longest one.
pub(super) const MAX_CHOICES: usize = 6;
pub(super) const MAX_CHOICE: usize = 80;
/// Repositories of one machine.
pub(crate) const MAX_REPOS: usize = 1000;
/// A session, a project: as long as a file name can be.
pub(crate) const MAX_NAME: usize = 255;
/// A folder, as Linux has it.
pub(crate) const MAX_PATH: usize = 4096;
/// When an agent was last seen is saved once in this time, if it is the only
/// news: an agent sends a request at every tool call, and polls (Board #278).
pub(super) const SEEN_SAVED: u64 = 3600;
/// An agent not seen for this long leaves the overview and cannot be named
/// by its machine alone.
pub const AGENT_FRESH: u64 = 24 * 3600;
/// The longest pause an agent's report of a usage limit makes on its machine.
pub const LIMIT_MAX: u64 = 24 * 3600;
/// The state of an agent whose session ended (`SessionEnd`): it leaves the
/// overview at once. Any later request from it brings it back.
pub const GONE: &str = "gone";

/// Who did something, or whom a task or message is for. In JSON a string:
/// `you`, `anyone`, or an agent `<machine>/<session>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Who {
    /// The owner: the app, or a shell outside any agent.
    You,
    /// Any agent may take it (tasks only).
    Anyone,
    /// `<machine>/<session>`. In a request also `me`, or a machine alone
    /// (its one agent); the Board resolves both.
    Agent(String),
}

impl fmt::Display for Who {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Who::You => f.write_str("you"),
            Who::Anyone => f.write_str("anyone"),
            Who::Agent(name) => f.write_str(name),
        }
    }
}

impl FromStr for Who {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim() {
            "" => Err("an empty name".into()),
            "you" => Ok(Who::You),
            "anyone" => Ok(Who::Anyone),
            name => Ok(Who::Agent(name.to_string())),
        }
    }
}

impl From<Who> for String {
    fn from(who: Who) -> String {
        who.to_string()
    }
}

impl TryFrom<String> for Who {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl Who {
    /// `(machine, session)` of an agent.
    pub fn agent_parts(&self) -> Option<(&str, &str)> {
        match self {
            Who::Agent(name) => name.split_once('/'),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Status {
    Open,
    /// Claimed for an agent that Autopilot or `etd task start` started and
    /// that has not reported yet: its first Board request makes it doing.
    /// Nobody else takes it meanwhile. No report in `START_GRACE`: blocked,
    /// and etd ends that session, so it cannot wake up later as a second
    /// agent on the task.
    Starting {
        by: Who,
        since: u64,
        /// `Start`'s `with`: what the same agent does after this task, in
        /// order. Only on the task its session is named after.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        with: Vec<u32>,
    },
    /// The owner started it on a machine that is off: its agent starts there
    /// when that machine is back (`waiting.rs`, Board #122). Nobody else
    /// takes it meanwhile; the owner cancels it (reopen) or starts it on
    /// another machine.
    Waiting {
        machine: String,
        session: String,
        since: u64,
        /// The Claude session to continue (a revision), or empty.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        resume: String,
    },
    Doing {
        by: Who,
        since: u64,
    },
    /// Delivered for the owner's review (PLAN-autopilot §3.6): Accept makes
    /// it done, Revise gives it back to the same agent.
    Review {
        by: Who,
        at: u64,
        delivery: String,
        /// The branch's tip at the delivery (et-ios PLAN-review §3.1), full
        /// hash; empty: no branch there, or an older etd delivered it.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tip: String,
    },
    Blocked {
        why: String,
    },
    Done {
        at: u64,
    },
    Dropped {
        at: u64,
    },
}

impl Status {
    pub fn word(&self) -> &'static str {
        match self {
            Status::Open => "open",
            Status::Starting { .. } => "starting",
            Status::Waiting { .. } => "waiting",
            Status::Doing { .. } => "doing",
            Status::Review { .. } => "review",
            Status::Blocked { .. } => "blocked",
            Status::Done { .. } => "done",
            Status::Dropped { .. } => "dropped",
        }
    }

    /// Done or dropped.
    pub fn closed(&self) -> bool {
        matches!(self, Status::Done { .. } | Status::Dropped { .. })
    }

    /// The one agent (or the owner) the task is claimed for: starting or doing.
    pub fn holder(&self) -> Option<&Who> {
        match self {
            Status::Starting { by, .. } | Status::Doing { by, .. } => Some(by),
            _ => None,
        }
    }

    /// The tasks that the agent now starting does after this one, in order.
    pub fn with(&self) -> &[u32] {
        match self {
            Status::Starting { with, .. } => with,
            _ => &[],
        }
    }

    /// For sorting: what moves first.
    pub(super) fn rank(&self) -> u8 {
        match self {
            Status::Review { .. } => 0,
            Status::Starting { .. } | Status::Waiting { .. } | Status::Doing { .. } => 1,
            Status::Open => 2,
            Status::Blocked { .. } => 3,
            Status::Done { .. } => 4,
            Status::Dropped { .. } => 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub by: Who,
    pub at: u64,
    pub text: String,
    /// By `you`, but from a shell on this machine without the app's Confirm:
    /// an agent can do that too, so it is no approval (Board #236).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub shell: String,
}

impl Note {
    pub fn new(by: Who, at: u64, text: String) -> Note {
        Note { by, at, text, shell: String::new() }
    }

    /// Who wrote it, in words.
    pub fn said_by(&self) -> String {
        said_by(&self.by, &self.shell)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// The repository's folder name (`etd`, `et-ios`, `nixos-config`), or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    #[serde(rename = "for")]
    pub for_: Who,
    pub status: Status,
    pub by: Who,
    pub created: u64,
    pub updated: u64,
    /// Tasks that must be done first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<u32>,
    /// Files, commits, URLs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Note>,
    /// Autopilot may start it (PLAN-autopilot D1; the owner sets it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto: bool,
    /// Autopilot starts it first (D5).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub priority: bool,
    /// The branch etd gave it (`task-<id>`, D6), in a checkout slot; empty: main.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// The machines with its branch, until etd removes that after the task is
    /// closed (Board #98).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trees: Vec<Tree>,
    /// Set when Autopilot started it (D2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<Budget>,
    /// Machine abilities required to run it (e.g. `xcode`, `gpu`; Board #118).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// Set on a child agent's task: the agent that started it (Board #119).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Parent>,
    /// As `Note::shell`: a shell added it (Board #300).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub shell: String,
    /// A revision whose start waited too long for its machine (`waiting.rs`):
    /// the next start there goes on with that Claude session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<Resume>,
    /// The tip the owner last revised (et-ios PLAN-review §3.1): the app shows
    /// the changes since. Empty: never revised.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reviewed: String,
    /// What the agent said of its work with the last `deliver` or `done`
    /// (Board #405); it stays when the task closes. None: only text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    /// The owner's Accept, while the task is done by it. A `done` is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<Accepted>,
    /// A question to the owner: the answers to tap (Board #447), also in
    /// `body` as lines for an app that does not know them. The owner's
    /// `done` with one as its note is the answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Several questions to the owner at once, each with its answers to tap
    /// (Board #455), also in `body` as lines for an app that does not know
    /// them. The owner's `done` with a note that answers each is the answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
    /// While it is blocked: when it comes back by itself (`Change::Later`,
    /// Board #450), Unix seconds; 0: never. It leaves the lists and counts
    /// until then.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub later: u64,
    /// When it came back from `later`, until its next change: it is first
    /// in its lists.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub back: u64,
}

/// One of several questions to the owner (Board #455).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub text: String,
    /// The answers to tap; the recommended one marked "(Recommended)".
    pub choices: Vec<String>,
}

/// A Claude session, on the machine that has its transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    pub machine: String,
    pub claude_session: String,
}

/// A task's branch on one machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub machine: String,
    /// When etd last tried to remove it, since the task was closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tried: Option<u64>,
    /// The machine was off then: again when it is back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub off: bool,
}

impl Task {
    /// An open one, with nothing but this.
    pub(crate) fn new(id: u32, title: String, for_: Who, by: Who, now: u64) -> Task {
        Task {
            id,
            title,
            body: String::new(),
            project: String::new(),
            for_,
            status: Status::Open,
            by,
            created: now,
            updated: now,
            after: vec![],
            refs: vec![],
            notes: vec![],
            auto: false,
            priority: false,
            branch: String::new(),
            trees: vec![],
            budget: None,
            needs: vec![],
            parent: None,
            shell: String::new(),
            resume: None,
            reviewed: String::new(),
            delivery: None,
            accepted: None,
            choices: vec![],
            questions: vec![],
            later: 0,
            back: 0,
        }
    }

    /// A question to the owner: with `choices`, or several `questions`.
    pub fn asks(&self) -> bool {
        !self.choices.is_empty() || !self.questions.is_empty()
    }

    /// When it comes back, while it waits for a date (Board #450).
    pub fn waits_until(&self) -> Option<u64> {
        (matches!(self.status, Status::Blocked { .. }) && self.later > 0).then_some(self.later)
    }

    /// Who added it, in words.
    pub fn said_by(&self) -> String {
        said_by(&self.by, &self.shell)
    }

    /// The agent that asked the owner this question (`choices`, or several
    /// `questions`): the owner's `done` with a note is the answer, which
    /// goes to it and wakes it.
    pub(crate) fn asker(&self) -> Option<&Who> {
        (self.asks() && matches!(self.by, Who::Agent(_))).then_some(&self.by)
    }

    /// The Claude session that a new agent on `machine` goes on with, or empty.
    pub(crate) fn resume_on(&self, machine: &str) -> String {
        match (&self.status, &self.resume) {
            (Status::Waiting { machine: on, resume, .. }, _) if on == machine => resume.clone(),
            (_, Some(resume)) if resume.machine == machine => resume.claude_session.clone(),
            _ => String::new(),
        }
    }

    /// An agent of this task starts on `machine`: with a branch, in a slot.
    pub(crate) fn tree_on(&mut self, machine: &str) {
        if !self.branch.is_empty() && !self.trees.iter().any(|t| t.machine == machine) {
            self.trees.push(Tree { machine: machine.to_string(), tried: None, off: false });
        }
    }
}

/// A closed task's branch (`task-<id>`) to remove on `machine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleanup {
    pub id: u32,
    pub machine: String,
    pub project: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: u32,
    pub from: Who,
    pub to: Who,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<u32>,
    pub text: String,
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<u64>,
    /// As `Note::shell`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub shell: String,
}

impl Message {
    /// Who sent it, in words.
    pub fn said_by(&self) -> String {
        said_by(&self.from, &self.shell)
    }
}

/// An agent the Board has seen: each request from one updates it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// `<machine>/<session>`.
    pub name: String,
    pub machine: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claude_session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    pub seen: u64,
    /// `working`, `needs-you`, `done`, `idle` (PLAN-multi-agent M3), `failed`
    /// (an error ended its turn), `gone` (its session ended); empty: unknown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
    /// In `needs-you`: what it asks. In `failed`: the error. Empty: not known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub about: String,
    /// When a prompt was last typed into it (`UserPromptSubmit`): the owner
    /// is at that machine (PLAN-autopilot §3.1).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub prompted: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Agent {
    /// In the overview and nameable by its machine alone: seen in the last
    /// day, and its session has not ended.
    pub fn live(&self, now: u64) -> bool {
        self.state != GONE && now.saturating_sub(self.seen) < AGENT_FRESH
    }

    /// Worth a save after `before`: more than a later `seen`.
    pub(super) fn news(&self, before: &Agent) -> bool {
        self.seen / SEEN_SAVED != before.seen / SEEN_SAVED || *self != Agent { seen: self.seen, ..before.clone() }
    }
}

/// Who asks. The Board makes the agent's full name from the machine the
/// request came from (etd knows it from the connection).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Caller {
    You {
        /// The repository of the shell, for a new task's project.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        project: String,
    },
    Agent {
        /// The manymux session, or `claude-<8 characters of the session id>`.
        session: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        claude_session: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        project: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        cwd: String,
    },
}

impl Caller {
    pub fn project(&self) -> &str {
        match self {
            Caller::You { project } | Caller::Agent { project, .. } => project,
        }
    }

    /// What it says of itself goes into the Board, so it has limits.
    pub(super) fn check(&self) -> Result<(), String> {
        let (session, claude_session, cwd) = match self {
            Caller::You { .. } => ("", "", ""),
            Caller::Agent { session, claude_session, cwd, .. } => (session.as_str(), claude_session.as_str(), cwd.as_str()),
        };
        for (what, name) in [("session", session), ("Claude session", claude_session), ("project", self.project())] {
            if name.len() > MAX_NAME || name.contains(char::is_control) {
                return Err(format!("the asker's {what} is not a name: longer than {MAX_NAME} characters, or not on one line"));
            }
        }
        if cwd.len() > MAX_PATH {
            return Err(format!("the asker's folder is longer than {MAX_PATH} characters"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewTask {
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// None: the caller's project.
    #[serde(default)]
    pub project: Option<String>,
    /// None: `you` when the owner adds it, `anyone` when an agent does.
    #[serde(default, rename = "for")]
    pub for_: Option<Who>,
    #[serde(default)]
    pub after: Vec<u32>,
    #[serde(default)]
    pub refs: Vec<String>,
    /// Machine abilities required to run it (`--needs xcode`; Board #118).
    #[serde(default)]
    pub needs: Vec<String>,
    /// Add it even if tasks look the same (`--new`; `alike.rs`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anyway: bool,
    /// A question to the owner: the answers to tap, the recommended one
    /// marked "(Recommended)" (`--choice`; Board #447). Only `for` you.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Several questions at once, each with its choices (`--question` then
    /// its `--choice`s; Board #455). Only `for` you, and not with `choices`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
}

/// What `Op::Edit` changes of a task. None: that stays as it is; an empty
/// text or list takes it away.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Change {
    Claim,
    /// `delivery`: what was done, for the record (`etd task done --commit`).
    Done {
        #[serde(default)]
        note: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<Box<Delivery>>,
    },
    Block {
        why: String,
    },
    Reopen,
    Drop {
        #[serde(default)]
        note: String,
    },
    Give {
        to: Who,
    },
    Note {
        text: String,
    },
    /// The agent doing it hands in its work for review (PLAN-autopilot §3.6).
    /// `tip`: its branch's tip (`etd task deliver` fills it). `delivery`: the
    /// same in fields; `note` has all of it as text, for who does not know them.
    Deliver {
        #[serde(default)]
        note: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tip: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<Box<Delivery>>,
    },
    /// The owner: the delivery is good: done, and its branch merged. `tip`:
    /// the commit the owner looked at; the branch must still be there.
    Accept {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tip: String,
    },
    /// The owner: back to the same agent with `text`. `tip`: the commit the
    /// owner looked at (`Task::reviewed`).
    Revise {
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tip: String,
    },
    /// The owner: Autopilot may start it.
    Auto {
        on: bool,
    },
    /// The owner: Autopilot starts it first.
    Priority {
        on: bool,
    },
    /// Blocked until `until` (Unix seconds, in the future), then open again
    /// by itself (Board #450). An agent only on a task it holds. A Board up
    /// to etd 0.0.52 does not know it, and changes nothing.
    Later {
        #[serde(default)]
        why: String,
        until: u64,
    },
}

impl Change {
    /// Takes a task out of the state it is in, other than by a claim or the
    /// review itself.
    pub fn moves(&self) -> bool {
        matches!(
            self,
            Change::Done { .. } | Change::Drop { .. } | Change::Block { .. } | Change::Later { .. } | Change::Reopen | Change::Give { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Who does what, what is for you, unread messages (`etd board`).
    Overview,
    List {
        #[serde(default)]
        all: bool,
        #[serde(default, rename = "for")]
        for_: Option<Who>,
        #[serde(default)]
        project: Option<String>,
    },
    Show {
        id: u32,
    },
    Add {
        task: NewTask,
    },
    Change {
        id: u32,
        change: Change,
    },
    /// What task `id` says (Board #319, `edit.rs`): the owner, or the agent
    /// that added it. Answer: `Changed`.
    Edit {
        id: u32,
        edit: TaskEdit,
    },
    Tell {
        to: Who,
        #[serde(default)]
        task: Option<u32>,
        text: String,
        /// The owner only: if the agent is done or idle, type a line into
        /// its session so it reads the message now (T4).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wake: bool,
    },
    /// The owner only: a new agent on machine `on` (empty: the asker's)
    /// works on task `id`, in a manymux session `task-<id>` (T4).
    Start {
        id: u32,
        #[serde(default)]
        on: String,
        /// More tasks for the same agent, after `id`: one session does them
        /// all (Board #220). Each is claimed for it now.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        with: Vec<u32>,
    },
    /// An agent only: a new child agent works on `prompt` in `project`
    /// (None: the caller's) on machine `on` (empty: the caller's; Board #119,
    /// `children.rs`). Answer: `Started`.
    AgentStart {
        prompt: String,
        #[serde(default)]
        project: Option<String>,
        #[serde(default)]
        on: String,
    },
    /// The parent only: how its child `id` stands. Answer: `Answer`.
    AgentWait {
        id: u32,
    },
    /// Unread messages for the caller; marked read unless `peek`.
    Inbox {
        #[serde(default)]
        peek: bool,
    },
    /// An agent's state from its hooks (T2); with `messages`, its unread
    /// messages too (marked read): one round trip per hook. `working` with
    /// `messages` is a typed prompt, and Autopilot leaves the machine to the
    /// owner for a while (`OWNER_QUIET`).
    Seen {
        #[serde(default)]
        state: String,
        /// `Agent::about`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        about: String,
        #[serde(default)]
        messages: bool,
    },
    /// The app only: when the owner last had these sessions
    /// (`<machine>/<session>`) on the screen, in Unix seconds (Board #416).
    Opened {
        sessions: BTreeMap<String, u64>,
    },
    /// Autopilot (PLAN-autopilot §4.1): its state, each machine, the
    /// standing approvals, the next task.
    Autopilot,
    /// The owner only: Autopilot on or off.
    AutopilotSet {
        on: bool,
    },
    /// The owner only: how many Autopilot agents `machine` runs at a time
    /// (Board #287); `SLOTS` is the default, 0 keeps Autopilot off it.
    Slots {
        machine: String,
        slots: u32,
    },
    /// The owner only: a standing approval (§3.2).
    Allow {
        project: String,
        /// None or `anyone`: Autopilot takes no other tasks (Board #257).
        #[serde(default, rename = "for")]
        for_: Option<Who>,
        per_day: u32,
        #[serde(default)]
        until: Option<u64>,
        /// The machines its tasks may run on; empty: any.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on: Vec<String>,
    },
    /// The owner only: ends a standing approval.
    Revoke {
        id: u32,
    },
    /// The owner only: a task that comes again (Board #320,
    /// `autopilot/routines.rs`). Answer: `Added`, with the routine's number.
    RoutineAdd {
        routine: NewRoutine,
    },
    /// The owner only: a routine on or off. Answer: `Autopilot`.
    RoutineSet {
        id: u32,
        on: bool,
    },
    /// The owner only: takes a routine away; its tasks stay.
    RoutineRemove {
        id: u32,
    },
    /// A machine's etd: its Claude login's usage (§3.1) and abilities (Board #118).
    /// `limited_until`: an agent there hit a usage limit.
    Capacity {
        #[serde(default)]
        five_hour: Option<Window>,
        #[serde(default)]
        weekly: Option<Window>,
        #[serde(default)]
        error: String,
        #[serde(default)]
        limited_until: u64,
        /// Its git repositories (`~/<name>/.git`).
        #[serde(default)]
        projects: Vec<String>,
        /// What this machine can do (Board #118).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        abilities: Option<Abilities>,
    },
    /// An Autopilot agent's hook: tool calls so far (D2).
    Budget {
        calls: u32,
    },
    /// The repositories that two or more machines have, and how far each
    /// checkout is from origin (`repos.rs`).
    Repos,
    /// A machine's etd: the repositories in its home folder, all of them:
    /// folder name to `origin_id`.
    ReposHere {
        home: String,
        names: BTreeMap<String, String>,
    },
    /// Then: how those that another machine has too stand to origin.
    ReposSeen {
        checkouts: Vec<crate::repos::Checkout>,
    },
    /// The owner only: a new agent on `machine` brings its checkout `repo`
    /// level with origin.
    ReposFix {
        repo: String,
        machine: String,
    },
    /// The app only: the answer to a shell's owner-only change (Board #41,
    /// `confirm.rs`). Confirm makes it; its answer is the change's.
    /// `what` and `text`: what the app showed for it (`ConfirmView`), which
    /// the device signs with the rest. The machine that told the app can be
    /// one between (Board #297), so other words than the Board's are an
    /// error. None: the app did not show it, or is older.
    Confirm {
        id: u32,
        yes: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        what: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// The shell that asked: is pending change `id` answered? `pending`
    /// while it waits, else the change's answer, or an error (denied, expired).
    Pending {
        id: u32,
    },
    /// `etd lock run` (Board #143, `locks.rs`): the run `token` takes lock
    /// `name` (without `/`: the machine's own) or gets in line; `keep`: only
    /// renews it (a beat). Answer: `Lock`.
    Lock {
        name: String,
        token: String,
        /// The command, for `etd board`.
        #[serde(default)]
        label: String,
        #[serde(default)]
        keep: bool,
    },
    /// The run `token` gives lock `name` back, or leaves its line.
    Unlock {
        name: String,
        token: String,
    },
    /// The changes of task `id`'s branch and their recorded checks, for the
    /// review (et-ios PLAN-review §3.3); any caller. `since`: the commit to
    /// start from when the branch still has it (empty: where it left main).
    /// Answer: `Changes`.
    Changes {
        id: u32,
        #[serde(default)]
        since: String,
    },
    /// The owner only: Autopilot starts nothing on `machine` at or above
    /// `five_hour` percent of its 5-hour window or `weekly` percent of its
    /// weekly one (Board #460), each 1 to 100; 80 and 70 by default.
    /// Answer: `Autopilot`.
    AutopilotLimits {
        machine: String,
        five_hour: u32,
        weekly: u32,
    },
    /// The owner only: the model Autopilot's agents start with (`claude
    /// --model`, Board #460): an alias such as `opus`, or a model id; empty:
    /// each machine's default. Answer: `Autopilot`.
    AutopilotModel {
        #[serde(default)]
        model: String,
    },
    /// One picture of task `id`'s delivery, by its hash (Board #449); any
    /// caller. Answer: `Shot`. A Board up to etd 0.0.52 does not know it.
    Shot {
        id: u32,
        hash: String,
    },
    /// The app only: the owner's read position in these projects (Board
    /// #351), Unix seconds of the Board's clock: what happened there up to
    /// then is read, on every device. `""` is the tasks of no project.
    /// Answer: `Ok`. A Board up to etd 0.0.53 does not know it.
    Read {
        projects: BTreeMap<String, u64>,
    },
}

/// One request: `Request::Board { json }` carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    pub by: Caller,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentView {
    #[serde(flatten)]
    pub agent: Agent,
    /// The tasks it is doing: `(id, title)`.
    pub doing: Vec<(u32, String)>,
}

/// The answer: `Response::Board { json }` carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Overview {
        me: Who,
        /// Not closed, for the owner.
        for_you: Vec<Task>,
        /// An agent's own list (empty for the owner: `for_you` is theirs).
        mine: Vec<Task>,
        agents: Vec<AgentView>,
        open: usize,
        unread: usize,
        /// Delivered, waiting on the owner (PLAN-autopilot §3.6).
        #[serde(default)]
        review: Vec<Task>,
        /// Tasks that wait for a date, soonest first (Board #450): not in
        /// `for_you`, `mine` or `open`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        later: Vec<Task>,
        #[serde(default)]
        autopilot: Summary,
        /// Owner-only changes from a shell, waiting for the app (Board #41).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        confirms: Vec<ConfirmView>,
        /// Locks held or waited for (Board #143).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locks: Vec<crate::locks::LockView>,
        /// For the owner: `Board::opened`. None: for an agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened: Option<BTreeMap<String, u64>>,
        /// For the owner: `Board::read` (Board #351). None: for an agent, or
        /// a Board up to etd 0.0.53.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read: Option<BTreeMap<String, u64>>,
    },
    Autopilot {
        on: bool,
        machines: Vec<MachineView>,
        approvals: Vec<ApprovalView>,
        /// The tasks that come again (Board #320).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        routines: Vec<RoutineView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<u32>,
        /// Why the next task (or one ahead of it) cannot start on any machine (Board #118).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        next_why: String,
        /// `Autopilot::model`: empty, each machine's default (Board #460).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        model: String,
    },
    Tasks {
        tasks: Vec<Task>,
    },
    Task {
        task: Task,
        messages: Vec<Message>,
        /// The child agents that this task's agent started (Board #119).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        children: Vec<ChildView>,
    },
    /// How a child agent stands: `state` is `working`, `delivered`, `blocked`,
    /// `dropped` or `open`; `text`: its answer, or why there is none.
    Answer {
        id: u32,
        state: String,
        #[serde(default)]
        text: String,
        by: Who,
        #[serde(default)]
        branch: String,
    },
    Added {
        id: u32,
    },
    Changed {
        task: Task,
    },
    Told {
        id: u32,
        to: Who,
        /// What waking did: empty when not asked.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        wake: String,
    },
    Started {
        id: u32,
        machine: String,
        session: String,
        /// `Start`'s `with`: the tasks the same agent does after `id`. An
        /// etd older than Board #220 leaves it out and starts only `id`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        with: Vec<u32>,
    },
    Inbox {
        messages: Vec<Message>,
    },
    Repos {
        repos: Vec<crate::repos::RepoView>,
    },
    /// To a machine's report: the origins that another machine has too, and
    /// the agents at work in its checkouts, by folder name.
    ReposSeen {
        shared: Vec<String>,
        busy: BTreeMap<String, Vec<String>>,
    },
    /// An owner-only change from a shell: kept until the app confirms it
    /// (`Op::Pending` asks again).
    Pending {
        id: u32,
        what: String,
        /// The app confirmed it, and it is being made now.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        running: bool,
    },
    /// `held`: the run holds the lock now; else it is in line.
    Lock {
        held: bool,
        lock: crate::locks::LockView,
    },
    Changes {
        changes: crate::review::Changes,
    },
    /// A picture of a delivery (`Op::Shot`): `png` or `jpeg`, its bytes in base64.
    Shot {
        kind: String,
        data: String,
    },
    Ok,
    Error {
        error: String,
    },
}

/// A push to the owner's phone, from an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Push {
    pub from: Who,
    pub body: String,
    /// The task it is about.
    pub task: Option<u32>,
    /// The notification category: `review` shows Accept and Revise
    /// (PLAN-autopilot §4.1), `confirm` Confirm and Deny; empty: none.
    pub category: &'static str,
    /// The pending change a `confirm` push asks about.
    pub confirm: Option<u32>,
}

impl Push {
    pub fn new(from: &Who, body: String, task: Option<u32>) -> Push {
        Push { from: from.clone(), body, task, category: "", confirm: None }
    }
}

/// Work outside the Board that a request asks for; etd does it on the
/// Board's machine (T4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Type the wake line into `session` on `machine`.
    Wake { machine: String, session: String },
    /// Start an agent for task `id` in `session` on `machine`; the task is
    /// already claimed for it. On failure etd reopens it. `resume`: the
    /// Claude session to continue (a revision of a delivery), or empty.
    Start { id: u32, machine: String, session: String, resume: String },
    /// Accept of a task on a branch: merge `branch` into origin's
    /// main from `~/<project>` on `machine`, then the task is done, if it is
    /// still in the review of the delivery at `at`. On a conflict it goes
    /// back to its agent to rebase. `tip`: the commit the owner looked at;
    /// a branch that is not there any more is not merged. Empty: any.
    Merge { id: u32, machine: String, project: String, branch: String, at: u64, tip: String },
    /// End the manymux `session` on `machine`: an Autopilot start that never
    /// reported (it must not wake up later beside the task's next agent).
    End { machine: String, session: String },
    /// Origin moved: each `(machine, checkout)` fetches, and moves forward if
    /// it can.
    Sync { asks: Vec<(String, String)> },
    /// `changes`: a read-only script in `~/<project>` on `machine`, the
    /// agent's, which has the branch, from `since`; its answer is
    /// `Reply::Changes`. `known`: what the Board knows of it (id, machine,
    /// project, branch, delivered, reviewed, delivery, and in `stages` the
    /// owner's Accept). `commit`: look at this commit, not at the branch,
    /// which is gone or never was. Empty: the branch.
    Changes { known: Box<crate::review::Changes>, commit: String, since: String },
    /// `shot`: the picture with this hash and kind, from the Board's own
    /// files; its answer is `Reply::Shot`.
    Shot { hash: String, kind: String },
}

/// What a request did.
#[derive(Debug)]
pub struct Outcome {
    pub reply: Reply,
    pub pushes: Vec<Push>,
    /// The Board changed: save it.
    pub changed: bool,
    pub action: Option<Action>,
}

/// The states in which an agent waits at its prompt, so typed text is a prompt.
pub const WAKEABLE: [&str; 3] = ["done", "idle", "failed"];

/// Longest `Agent::about`, in characters.
pub const MAX_ABOUT: usize = 600;

/// What `Action::Wake` types (then Enter). Fixed: never a message's text.
pub const WAKE_LINE: &str =
    "A new Board message is for you (in the context of this prompt, or run `etd inbox`). Act on it if it needs action.";

/// A safe manymux session name: it goes into a shell script, and into paths.
/// It starts with a letter, a digit or `_`: never a flag, `.` or `..` (Board #250).
pub fn session_ok(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The session name of a Claude session that is not in manymux: nothing can
/// be typed into it, and no `mm` command finds it.
pub fn outside_name(claude_session: &str) -> String {
    match claude_session.get(..8) {
        Some(short) => format!("claude-{short}"),
        None => "claude".into(),
    }
}

/// "#3, #4 and #5".
pub fn ids_text(ids: &[u32]) -> String {
    let ids: Vec<String> = ids.iter().map(|i| format!("#{i}")).collect();
    match ids.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => ids.join(""),
    }
}

/// A commit as the app or an agent names it: hex, at most a full SHA-256
/// hash, or empty. It goes into a script (Accept's merge, `changes`).
pub fn tip_ok(tip: &str) -> Result<(), String> {
    match tip.len() <= 64 && tip.chars().all(|c| c.is_ascii_hexdigit()) {
        true => Ok(()),
        false => Err(format!("{}: not a commit hash", first_line(tip))),
    }
}

/// The first line of `text`, at most 80 characters: for an error.
fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().chars().take(80).collect()
}

/// A task's project is the name of a folder in the home directory: never a
/// path that leaves it (etd trusts it in Claude Code, Board #165). Or none.
pub fn project_ok(name: &str) -> bool {
    !name.contains(['/', '\0']) && !matches!(name, "." | ".." | EVERY_PROJECT) && name.len() <= MAX_NAME
}
