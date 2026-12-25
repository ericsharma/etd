//! The Board (et-ios docs/PLAN-board.md): the network's tasks, who does each
//! one, the messages between the agents and the owner, and the agents seen.
//! One machine keeps it (etd `board.rs`); this is the record and its rules,
//! with no I/O. It travels as JSON in `Request::Board` / `Response::Board`,
//! so a field can be added without a protocol change.
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::abilities::{self, Abilities};
use crate::autopilot::{ApprovalView, Autopilot, Budget, Capacity, MachineView, Summary, Window};
use crate::children::{review_push, ChildView, Parent};
use crate::confirm::{said_by, Confirm, ConfirmView};

pub const MAX_TITLE: usize = 200;
pub const MAX_TEXT: usize = 8000;
/// `Start`'s `with`: the most tasks one agent takes after its first.
pub const MAX_WITH: usize = 9;
/// Messages kept; the oldest go first.
const MAX_MESSAGES: usize = 2000;
/// Agents in the record; the ones that ended leave first.
const MAX_AGENTS: usize = 1000;
/// Standing approvals at one time.
const MAX_APPROVALS: usize = 100;
/// `after`, `refs`, `needs` and `on`, each.
const MAX_LIST: usize = 100;
/// One of `refs`, and an error that a machine reports.
const MAX_REF: usize = 1000;
/// Repositories of one machine.
pub(crate) const MAX_REPOS: usize = 1000;
/// A session, a project: as long as a file name can be.
pub(crate) const MAX_NAME: usize = 255;
/// A folder, as Linux has it.
pub(crate) const MAX_PATH: usize = 4096;
/// When an agent was last seen is saved once in this time, if it is the only
/// news: an agent sends a request at every tool call, and polls (Board #278).
const SEEN_SAVED: u64 = 3600;
/// An agent not seen for this long leaves the overview and cannot be named
/// by its machine alone.
pub const AGENT_FRESH: u64 = 24 * 3600;
/// The longest pause an agent's report of a usage limit makes on its machine.
pub const LIMIT_MAX: u64 = 24 * 3600;
/// The state of an agent whose session ended (`SessionEnd`): it leaves the
/// overview at once. Any later request from it brings it back.
pub const GONE: &str = "gone";
/// An agent not seen for this long leaves `board.json`; a gone one leaves
/// it `AGENT_FRESH` after it was last seen.
pub const AGENT_KEEP: u64 = 7 * 24 * 3600;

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
    fn rank(&self) -> u8 {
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
    /// The git worktree branch Autopilot gave it (D6); empty: main.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// The machines with a worktree of it (`~/<project>-task-<id>`), until
    /// etd removes that after the task is closed (Board #98).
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
}

/// A Claude session, on the machine that has its transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    pub machine: String,
    pub claude_session: String,
}

/// A task's git worktree on one machine.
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
    /// Who added it, in words.
    pub fn said_by(&self) -> String {
        said_by(&self.by, &self.shell)
    }

    /// The Claude session that a new agent on `machine` goes on with, or empty.
    pub(crate) fn resume_on(&self, machine: &str) -> String {
        match (&self.status, &self.resume) {
            (Status::Waiting { machine: on, resume, .. }, _) if on == machine => resume.clone(),
            (_, Some(resume)) if resume.machine == machine => resume.claude_session.clone(),
            _ => String::new(),
        }
    }

    /// An agent of this task starts on `machine`: with a branch, in a worktree.
    pub(crate) fn tree_on(&mut self, machine: &str) {
        if !self.branch.is_empty() && !self.trees.iter().any(|t| t.machine == machine) {
            self.trees.push(Tree { machine: machine.to_string(), tried: None, off: false });
        }
    }
}

/// A closed task's worktree and branch (`task-<id>`) to remove on `machine`.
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
    /// `working`, `needs-you`, `done`, `idle` (PLAN-multi-agent M3), `gone`
    /// (its session ended); empty: unknown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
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
    fn news(&self, before: &Agent) -> bool {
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
    fn check(&self) -> Result<(), String> {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Change {
    Claim,
    Done {
        #[serde(default)]
        note: String,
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
    Deliver {
        #[serde(default)]
        note: String,
    },
    /// The owner: the delivery is good: done, and its branch merged.
    Accept,
    /// The owner: back to the same agent with `text`.
    Revise {
        text: String,
    },
    /// The owner: Autopilot may start it.
    Auto {
        on: bool,
    },
    /// The owner: Autopilot starts it first.
    Priority {
        on: bool,
    },
}

impl Change {
    /// Takes a task out of the state it is in, other than by a claim or the
    /// review itself.
    pub fn moves(&self) -> bool {
        matches!(self, Change::Done { .. } | Change::Drop { .. } | Change::Block { .. } | Change::Reopen | Change::Give { .. })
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
        #[serde(default)]
        messages: bool,
    },
    /// Autopilot (PLAN-autopilot §4.1): its state, each machine, the
    /// standing approvals, the next task.
    Autopilot,
    /// The owner only: Autopilot on or off.
    AutopilotSet {
        on: bool,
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
    Confirm {
        id: u32,
        yes: bool,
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
        #[serde(default)]
        autopilot: Summary,
        /// Owner-only changes from a shell, waiting for the app (Board #41).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        confirms: Vec<ConfirmView>,
        /// Locks held or waited for (Board #143).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locks: Vec<crate::locks::LockView>,
    },
    Autopilot {
        on: bool,
        machines: Vec<MachineView>,
        approvals: Vec<ApprovalView>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<u32>,
        /// Why the next task (or one ahead of it) cannot start on any machine (Board #118).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        next_why: String,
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
    /// Accept of a task on a worktree branch: merge `branch` into origin's
    /// main from `~/<project>` on `machine`, then the task is done, if it is
    /// still in the review of the delivery at `at`. On a conflict it goes
    /// back to its agent to rebase.
    Merge { id: u32, machine: String, project: String, branch: String, at: u64 },
    /// End the manymux `session` on `machine`: an Autopilot start that never
    /// reported (it must not wake up later beside the task's next agent).
    End { machine: String, session: String },
    /// Origin moved: each `(machine, checkout)` fetches, and moves forward if
    /// it can.
    Sync { asks: Vec<(String, String)> },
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

/// A Live Activity on the owner's phones for one agent (T6, PLAN-board 6.1):
/// what was last sent for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    pub started: u64,
    pub state: String,
    /// `#<id> <title>` of the task it does, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
    /// When `state` began.
    pub since: u64,
}

/// One Live Activity push: etd runs `$ETD_ACTIVITY_COMMAND` with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    /// `start`, `update` or `end`.
    pub event: &'static str,
    /// `<machine>/<session>`.
    pub agent: String,
    pub project: String,
    pub state: String,
    pub task: String,
    pub since: u64,
}

impl ActivityEvent {
    /// `(machine, session)` of the agent.
    pub fn parts(&self) -> (&str, &str) {
        self.agent.split_once('/').unwrap_or(("", &self.agent))
    }
}

/// iOS ends a Live Activity after this long.
pub const LIVE_MAX: u64 = 8 * 3600;
/// A done or idle agent's Live Activity ends after this long.
pub const LIVE_DONE: u64 = 30 * 60;
/// The states that start a Live Activity.
const LIVE_STATES: [&str; 2] = ["working", "needs-you"];

/// The states in which an agent waits at its prompt, so typed text is a prompt.
pub const WAKEABLE: [&str; 2] = ["done", "idle"];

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

/// A task's project is the name of a folder in the home directory: never a
/// path that leaves it (etd trusts it in Claude Code, Board #165). Or none.
pub fn project_ok(name: &str) -> bool {
    !name.contains(['/', '\0']) && !matches!(name, "." | "..") && name.len() <= MAX_NAME
}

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
                    prompted: 0,
                };
                if let Some(known) = known {
                    agent.prompted = known.prompted;
                    if !gone {
                        agent.state = known.state;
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

    pub(crate) fn op(&mut self, me: &Who, caller: &Caller, machine: &str, op: Op, now: u64) -> Result<Outcome, String> {
        let read = |reply| Ok(Outcome { reply, pushes: vec![], changed: false, action: None });
        match op {
            Op::Overview => {
                let for_you: Vec<Task> = self.sorted(|t| t.for_ == Who::You && !t.status.closed(), me);
                let mine = if *me == Who::You { vec![] } else { self.default_list(me, caller.project(), false) };
                let agents = self
                    .agents
                    .values()
                    .filter(|a| a.live(now))
                    .map(|a| AgentView {
                        agent: a.clone(),
                        doing: self
                            .tasks
                            .iter()
                            .filter(|t| t.status.holder().is_some_and(|by| by.to_string() == a.name))
                            .map(|t| (t.id, t.title.clone()))
                            .collect(),
                    })
                    .collect();
                let open = self.tasks.iter().filter(|t| !t.status.closed()).count();
                let unread = self.messages.iter().filter(|m| m.to == *me && m.read.is_none()).count();
                let review = self.sorted(|t| matches!(t.status, Status::Review { .. }) && !t.parent_waits(), me);
                let autopilot = self.summary(now);
                let confirms = if *me == Who::You { self.confirm_views() } else { vec![] };
                let locks = self.lock_views(now);
                read(Reply::Overview { me: me.clone(), for_you, mine, agents, open, unread, review, autopilot, confirms, locks })
            }
            Op::List { all, for_, project } => {
                let tasks = match (for_, project) {
                    (None, None) => self.default_list(me, caller.project(), all),
                    (for_, project) => {
                        let for_ = for_.map(|w| self.resolve(w, me, now)).transpose()?;
                        self.sorted(
                            |t| {
                                (all || !t.status.closed())
                                    && for_.as_ref().is_none_or(|w| t.for_ == *w)
                                    && project.as_ref().is_none_or(|p| t.project == *p)
                            },
                            me,
                        )
                    }
                };
                read(Reply::Tasks { tasks })
            }
            Op::Show { id } => {
                let task = self.task(id)?.clone();
                let messages = self.messages.iter().filter(|m| m.task == Some(id)).cloned().collect();
                read(Reply::Task { task, messages, children: self.child_views(id) })
            }
            Op::Add { task: new } => {
                text_ok("the title", &new.title, MAX_TITLE)?;
                if let Some(project) = new.project.as_deref().filter(|p| !project_ok(p)) {
                    return Err(format!("{project}: a project is the name of a folder in the home directory, not a path"));
                }
                if new.body.chars().count() > MAX_TEXT {
                    return Err(format!("the body is longer than {MAX_TEXT} characters"));
                }
                list_ok("after", &new.after)?;
                list_ok("needs", &new.needs)?;
                list_ok("refs", &new.refs)?;
                if new.refs.iter().any(|r| r.chars().count() > MAX_REF) {
                    return Err(format!("a ref is longer than {MAX_REF} characters"));
                }
                let for_ = match new.for_ {
                    Some(w) => self.resolve(w, me, now)?,
                    None if *me == Who::You => Who::You,
                    None => Who::Anyone,
                };
                for id in &new.after {
                    self.task(*id)?;
                }
                if *me != Who::You && !new.anyway {
                    let alike = self.alike(&new.title, &new.body, now);
                    if !alike.is_empty() {
                        return Err(crate::alike::refusal(&alike));
                    }
                }
                let mut needs = Vec::new();
                for raw in &new.needs {
                    let norm = abilities::normalize_need(raw)?;
                    if !needs.contains(&norm) {
                        needs.push(norm);
                    }
                }
                self.next_task += 1;
                let id = self.next_task;
                let title = new.title.trim().to_string();
                let mut pushes = vec![];
                if for_ == Who::You && *me != Who::You {
                    pushes.push(Push::new(me, format!("#{id} for you: {title}"), Some(id)));
                }
                self.tasks.push(Task {
                    id,
                    title,
                    body: new.body.trim().to_string(),
                    project: new.project.unwrap_or_else(|| caller.project().to_string()),
                    for_,
                    status: Status::Open,
                    by: me.clone(),
                    created: now,
                    updated: now,
                    after: new.after,
                    refs: new.refs,
                    notes: vec![],
                    auto: false,
                    priority: false,
                    branch: String::new(),
                    trees: vec![],
                    budget: None,
                    needs,
                    parent: None,
                    shell: self.shell.clone(),
                    resume: None,
                });
                Ok(Outcome { reply: Reply::Added { id }, pushes, changed: true, action: None })
            }
            Op::Change { id, change } => self.change(me, id, change, now),
            Op::Tell { to, task, text, wake } => {
                text_ok("the message", &text, MAX_TEXT)?;
                if wake && *me != Who::You {
                    return Err("only the owner wakes an agent".into());
                }
                let to = self.resolve(to, me, now)?;
                if to == Who::Anyone {
                    return Err("a message is for you or one agent, not anyone (add a task for anyone)".into());
                }
                if to == *me {
                    return Err("that is you".into());
                }
                if let Some(id) = task {
                    self.task(id)?;
                }
                let mut pushes = vec![];
                if to == Who::You {
                    let about = task.map(|t| format!("#{t}: ")).unwrap_or_default();
                    pushes.push(Push::new(me, format!("{about}{}", text.trim()), task));
                }
                let text = text.trim().to_string();
                let id = self.message(Message {
                    id: 0,
                    from: me.clone(),
                    to: to.clone(),
                    task,
                    text,
                    at: now,
                    read: None,
                    shell: self.shell.clone(),
                });
                let (action, wake) = if wake { self.wake_plan(&to) } else { (None, String::new()) };
                Ok(Outcome { reply: Reply::Told { id, to, wake }, pushes, changed: true, action })
            }
            Op::Start { id, on, with } => {
                if *me != Who::You {
                    return Err("only the owner starts an agent".into());
                }
                let machine = if on.trim().is_empty() { machine.to_string() } else { on.trim().to_string() };
                if !session_ok(&machine) {
                    return Err(format!("{machine}: not a machine name"));
                }
                let session = format!("task-{id}");
                let agent = Who::Agent(format!("{machine}/{session}"));
                if with.len() > MAX_WITH {
                    return Err(format!("one agent takes at most {} tasks", MAX_WITH + 1));
                }
                if let Some(w) = with.iter().enumerate().find(|(i, w)| **w == id || with[..*i].contains(w)).map(|(_, w)| w) {
                    return Err(format!("#{w} is twice in the list"));
                }
                // A child agent answers its parent with one delivery, and its
                // session ends then: nothing comes after it.
                let children = |i: &u32| self.tasks.iter().any(|t| t.id == *i && t.parent.is_some());
                if let Some(child) = std::iter::once(&id).chain(&with).find(|i| !with.is_empty() && children(i)) {
                    return Err(format!("#{child} is a child agent's: start it alone"));
                }
                // All or none: a task of `with` that cannot be claimed puts
                // every task back as it was.
                let before = (!with.is_empty()).then(|| self.tasks.clone());
                // The new agent's claim, made now: a second start is refused.
                // One that waits for a machine starts here instead.
                let resume = self.task(id)?.resume_on(&machine);
                // Its prompt has only the revision, not the tasks after it.
                let resume = if with.is_empty() { resume } else { String::new() };
                let waited = match self.tasks.iter_mut().find(|t| t.id == id) {
                    Some(t) if matches!(t.status, Status::Waiting { .. }) => Some(std::mem::replace(&mut t.status, Status::Open)),
                    _ => None,
                };
                let claimed = self.change(&agent, id, Change::Claim, now);
                if let (Err(_), Some(status), Some(t)) = (&claimed, waited, self.tasks.iter_mut().find(|t| t.id == id)) {
                    t.status = status;
                }
                let mut out = claimed?;
                let order: Vec<u32> = std::iter::once(id).chain(with.iter().copied()).collect();
                for (i, w) in with.iter().enumerate() {
                    if let Err(e) = self.change_after(&agent, *w, Change::Claim, &order[..=i], now) {
                        self.tasks = before.expect("kept for a list");
                        return Err(e);
                    }
                    if let Some(task) = self.tasks.iter_mut().find(|t| t.id == *w) {
                        // Its first request makes them all `doing`.
                        task.status = Status::Starting { by: agent.clone(), since: now, with: vec![] };
                        task.notes.push(Note::new(Who::You, now, format!("started on {machine} ({session}), after #{id}")));
                    }
                }
                for task in &mut self.tasks {
                    if order.contains(&task.id) {
                        // The owner's start, not Autopilot's, which may have had
                        // the task before (Board #252). A child agent's budget
                        // only counts.
                        task.budget = task.budget.take().filter(|_| task.parent.is_some());
                    } else if matches!(&task.status, Status::Starting { by, .. } if by.agent_parts().is_some_and(|(_, s)| s == session)) {
                        // An earlier start of `id` had it, and its agent never
                        // reported: this one would not hear of it.
                        task.status = Status::Open;
                        task.notes.push(Note::new(Who::You, now, format!("open again: #{id} was started again without it")));
                        task.updated = now;
                    }
                }
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
                    task.status = Status::Starting { by: agent, since: now, with: with.clone() };
                    task.tree_on(&machine);
                    let also = if with.is_empty() { String::new() } else { format!(", then {}", ids_text(&with)) };
                    task.notes.push(Note::new(Who::You, now, format!("started on {machine} ({session}){also}")));
                }
                out.pushes.clear();
                out.reply = Reply::Started { id, machine: machine.clone(), session: session.clone(), with };
                out.action = Some(Action::Start { id, machine, session, resume });
                Ok(out)
            }
            Op::AgentStart { prompt, project, on } => self.start_child(me, caller, machine, (prompt, project, on), now),
            Op::AgentWait { id } => self.wait_child(me, id, now),
            Op::Inbox { peek } => {
                let mut messages = vec![];
                for m in self.messages.iter_mut().filter(|m| m.to == *me && m.read.is_none()) {
                    messages.push(m.clone());
                    if !peek {
                        m.read = Some(now);
                    }
                }
                let changed = !peek && !messages.is_empty();
                Ok(Outcome { reply: Reply::Inbox { messages }, pushes: vec![], changed, action: None })
            }
            Op::Seen { state, messages } => {
                let Who::Agent(name) = me else {
                    return Err("only an agent reports its state".into());
                };
                // At once: a wait it left behind must not take an answer.
                let over = state == GONE && self.parent_ended(|by| by == me, now);
                if state == GONE && self.tasks.iter().any(|t| matches!(&t.status, Status::Starting { by, .. } if by == me)) {
                    // An earlier session by this name ended; the new one starts.
                    return Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: over, action: None });
                }
                if let Some(agent) = self.agents.get_mut(name) {
                    // Working, and it takes its messages: `UserPromptSubmit`,
                    // a typed prompt. Without them: a stop that etd blocked.
                    if state == "working" && messages {
                        agent.prompted = now;
                    }
                    agent.state = state;
                }
                // `apply` sees what is new of the agent itself.
                if !messages {
                    return Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: over, action: None });
                }
                let mut out = self.op(me, caller, machine, Op::Inbox { peek: false }, now)?;
                // A stop that gets messages is blocked: the agent works on
                // (Board #160). Not a typed prompt, so `prompted` stays.
                if matches!(&out.reply, Reply::Inbox { messages } if !messages.is_empty()) {
                    if let Some(agent) = self.agents.get_mut(name).filter(|a| a.state == "done") {
                        agent.state = "working".into();
                    }
                }
                out.changed |= over;
                Ok(out)
            }
            Op::Lock { name, token, label, keep } => self.lock(me, machine, name, token, label, keep, now),
            Op::Unlock { name, token } => Ok(self.unlock(machine, &name, &token, now)),
            Op::Repos => read(Reply::Repos { repos: self.repo_views(now) }),
            Op::ReposHere { .. } | Op::ReposSeen { .. } if *me != Who::You => {
                Err("only a machine's etd says which repositories it has".into())
            }
            Op::ReposHere { home, names } => Ok(self.repos_here(machine, home, names, now)),
            Op::ReposSeen { checkouts } => Ok(self.repos_seen(machine, checkouts, now)),
            Op::ReposFix { repo, machine: on } => self.repos_fix(me, caller, machine, &repo, &on, now),
            Op::Autopilot => {
                let (next, next_why) = self.next_task(now);
                read(Reply::Autopilot {
                    on: self.autopilot.on,
                    machines: self.machine_views(now),
                    approvals: self.approval_views(now),
                    next,
                    next_why,
                })
            }
            Op::AutopilotSet { on } => {
                if *me != Who::You {
                    return Err("only the owner turns Autopilot on or off".into());
                }
                self.autopilot.on = on;
                let mut out = self.op(me, caller, machine, Op::Autopilot, now)?;
                out.changed = true;
                Ok(out)
            }
            Op::Allow { project, for_, per_day, until, on } => {
                if *me != Who::You {
                    return Err("only the owner makes a standing approval (a message from an agent is not approval)".into());
                }
                let project = project.trim().to_string();
                if project.is_empty() {
                    return Err("which project? (a repository folder name)".into());
                }
                if !project_ok(&project) {
                    return Err(format!("{project}: a project is the name of a folder in the home directory, not a path"));
                }
                if per_day == 0 {
                    return Err("per_day must be at least 1".into());
                }
                if until.is_some_and(|u| u <= now) {
                    return Err("that end date has passed".into());
                }
                // D5: a task for a named agent waits for it (`eligible`).
                if for_.is_some_and(|w| w != Who::Anyone) {
                    return Err("Autopilot takes only tasks for anyone: a standing approval has no --for".into());
                }
                list_ok("on", &on)?;
                let on: Vec<String> = on.iter().map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect();
                if let Some(bad) = on.iter().find(|m| !session_ok(m)) {
                    return Err(format!("{bad}: not a machine name"));
                }
                self.autopilot.approvals.retain(|a| a.valid(now));
                if self.autopilot.approvals.len() >= MAX_APPROVALS {
                    return Err(format!("there are {MAX_APPROVALS} standing approvals; end one first (`etd autopilot revoke <id>`)"));
                }
                self.autopilot.next_approval += 1;
                let id = self.autopilot.next_approval;
                self.autopilot.approvals.push(crate::autopilot::Approval {
                    id,
                    project,
                    for_: None,
                    per_day,
                    until,
                    created: now,
                    starts: vec![],
                    on,
                });
                Ok(Outcome { reply: Reply::Added { id }, pushes: vec![], changed: true, action: None })
            }
            Op::Revoke { id } => {
                if *me != Who::You {
                    return Err("only the owner ends a standing approval".into());
                }
                let before = self.autopilot.approvals.len();
                self.autopilot.approvals.retain(|a| a.id != id);
                if self.autopilot.approvals.len() == before {
                    return Err(format!("no standing approval {id}"));
                }
                Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: true, action: None })
            }
            Op::Capacity { five_hour, weekly, error, limited_until, projects, abilities } => {
                if *me != Who::You && limited_until <= now {
                    return Err("an agent reports only a usage limit it hit; etd reports the usage".into());
                }
                let cap = self.autopilot.machines.entry(machine.to_string()).or_default();
                let window = |w: Option<Window>| w.map(|w| Window { used: w.used.max(0.0), ..w });
                let (five_hour, weekly) = (window(five_hour), window(weekly));
                if limited_until > now {
                    // From an agent's session: only the limit, the usage and
                    // abilities stay. It ends no pause early, and makes none
                    // without an end (Board #236).
                    cap.limited_until = limited_until.max(cap.limited_until).min(now.saturating_add(LIMIT_MAX));
                } else {
                    let limited_until = if cap.limited_until > now { cap.limited_until } else { 0 };
                    let abilities = abilities.or_else(|| cap.abilities.clone());
                    let error = first_chars(error, MAX_REF);
                    let projects = projects.into_iter().filter(|p| p.len() <= MAX_NAME).take(MAX_REPOS).collect();
                    *cap = Capacity { five_hour, weekly, error, at: now, limited_until, projects, abilities };
                }
                Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: true, action: None })
            }
            Op::Budget { calls } => {
                let task = self
                    .tasks
                    .iter_mut()
                    .find(|t| t.budget.is_some() && matches!(&t.status, Status::Doing { by, .. } if by == me))
                    .ok_or("no Autopilot task is yours")?;
                let before = task.budget.as_mut().map(|budget| std::mem::replace(&mut budget.calls, calls));
                Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: before != Some(calls), action: None })
            }
            Op::Confirm { .. } => Err("only the app confirms a change: Confirm on your phone".into()),
            Op::Pending { id } => read(self.pending(id)?),
        }
    }

    pub(crate) fn change(&mut self, me: &Who, id: u32, change: Change, now: u64) -> Result<Outcome, String> {
        self.change_after(me, id, change, &[], now)
    }

    /// `change`, by an agent that does the tasks `before` first: `id` may
    /// come after them.
    fn change_after(&mut self, me: &Who, id: u32, change: Change, before: &[u32], now: u64) -> Result<Outcome, String> {
        // Checks that need the whole Board, before the task is borrowed.
        let unfinished: Vec<u32> = self
            .task(id)?
            .after
            .iter()
            .copied()
            .filter(|a| !before.contains(a) && self.tasks.iter().any(|t| t.id == *a && !matches!(t.status, Status::Done { .. })))
            .collect();
        let to = match &change {
            Change::Give { to } => Some(self.resolve(to.clone(), me, now)?),
            _ => None,
        };
        let owner_only = matches!(change, Change::Accept | Change::Revise { .. } | Change::Auto { .. } | Change::Priority { .. });
        if owner_only && *me != Who::You {
            return Err(
                "only the owner accepts, revises, or marks a task auto or priority (a message from an agent is not approval)".into()
            );
        }
        // A delivery is the owner's to judge: `done` here would skip the review
        // and the merge, and free the tasks after it.
        // A child agent's is its parent's to take.
        let child = self.task(id)?;
        let takes = child.child_of(me) && matches!(change, Change::Done { .. } | Change::Drop { .. });
        if change.moves() && *me != Who::You && matches!(child.status, Status::Review { .. }) && !takes {
            return Err(match &child.parent {
                Some(p) if !p.ended => format!("#{id} waits for its parent {}", p.by),
                _ => format!("#{id} waits for the owner's review (Accept or Revise)"),
            });
        }
        if let (Status::Waiting { machine, .. }, true) = (&self.task(id)?.status, change.moves() || change == Change::Claim) {
            if *me != Who::You {
                return Err(format!("#{id} starts when {machine} is back: only the owner can cancel that or choose another machine"));
            }
        }
        // A child agent ends with an answer or a reason, whatever verb it uses:
        // a closed task would tell nobody.
        let change = match change {
            Change::Done { note } if child.parent.is_some() && child.status.holder() == Some(me) => Change::Deliver { note },
            Change::Drop { note } if child.parent.is_some() && child.status.holder() == Some(me) => Change::Block { why: note },
            Change::Give { .. } | Change::Reopen if child.parent.is_some() && child.status.holder() == Some(me) => {
                return Err(format!("you are the child agent of #{id}: end it with `etd task deliver {id} -m \"<your answer>\"` or `etd task block {id} -m \"<why>\"`"));
            }
            change => change,
        };
        // Revise: the agent that delivered, and how to reach it again.
        let kept = self.task(id)?.budget.as_ref().map(|b| b.claude_session.clone()).unwrap_or_default();
        let reviewer = match &self.task(id)?.status {
            Status::Review { by, .. } => {
                let agent = self.agents.get(&by.to_string());
                Some((
                    by.clone(),
                    agent.map(|a| a.state.clone()).unwrap_or_default(),
                    agent.map(|a| a.claude_session.clone()).filter(|s| !s.is_empty()).unwrap_or(kept),
                ))
            }
            _ => None,
        };
        let my_session = self.agents.get(&me.to_string()).map(|a| a.claude_session.clone()).unwrap_or_default();
        // Another agent's claim lapses when its session ended, or when nobody
        // has seen it for a day (an agent just started by Start is unknown at
        // first: its claim counts from then). The owner's claim never does.
        let lapsed = match &self.task(id)?.status {
            // Not reported yet: an agent by that name is an earlier session.
            Status::Starting { by, since, .. } if by != me => now.saturating_sub(*since) >= AGENT_FRESH,
            Status::Doing { by: by @ Who::Agent(name), since } if by != me => match self.agents.get(name) {
                Some(a) => a.state == GONE || now.saturating_sub(a.seen) >= AGENT_FRESH,
                None => now.saturating_sub(*since) >= AGENT_FRESH,
            },
            _ => false,
        };
        // One agent at a time: while its claim holds, only that agent or the
        // owner takes the task from it (done, drop, block, reopen, give), or
        // the Board could start a second agent on it, or free the tasks after
        // it too early.
        let held = self.task(id)?.status.holder().filter(|by| *by != me && !lapsed && *me != Who::You).cloned();
        let refuse =
            |verb: &str, by: &Who| Err(format!("#{id} is being done by {by}: only it or the owner can {verb} it (`etd tell {by} \"…\"`)"));
        // Where a task started before `trees` was kept has its worktree.
        let session = format!("task-{id}");
        let by = match &self.task(id)?.status {
            Status::Review { by, .. } => Some(by),
            status => status.holder(),
        };
        let started_on: Vec<String> = self
            .agents
            .keys()
            .cloned()
            .chain(by.map(Who::to_string))
            .filter_map(|name| name.split_once('/').filter(|(_, s)| *s == session).map(|(m, _)| m.to_string()))
            .collect();
        let shell = self.shell.clone();
        let task = self.tasks.iter_mut().find(|t| t.id == id).expect("checked");
        let was_closed = task.status.closed();
        let mut pushes = vec![];
        let mut action = None;
        let mut message = None;
        let note = |task: &mut Task, text: &str| {
            if !text.trim().is_empty() {
                task.notes.push(Note { by: me.clone(), at: now, text: text.trim().to_string(), shell: shell.clone() });
            }
        };
        match change {
            Change::Claim => {
                if task.status.closed() {
                    return Err(format!("#{id} is {}; reopen it first", task.status.word()));
                }
                match &task.status {
                    Status::Starting { by, since, .. } if by != me && !lapsed => {
                        return Err(format!("#{id} is starting for {by} (since {since})"));
                    }
                    Status::Doing { by, since } if by != me && !lapsed => {
                        return Err(format!("#{id} is being done by {by} (since {since})"));
                    }
                    _ => {}
                }
                if matches!(task.status, Status::Review { .. }) && *me != Who::You {
                    return Err(format!("#{id} waits for the owner's review (Accept or Revise)"));
                }
                if matches!(task.for_, Who::Agent(_)) && task.for_ != *me && *me != Who::You {
                    return Err(format!("#{id} is for {}; ask them, or `give` it first", task.for_));
                }
                if !unfinished.is_empty() {
                    let list: Vec<String> = unfinished.iter().map(|a| format!("#{a}")).collect();
                    return Err(format!("#{id} comes after {}, not done yet", list.join(", ")));
                }
                if let (true, Some(by)) = (lapsed, task.status.holder()) {
                    let text = format!("taken over from {by} (its session ended, or it was not seen for a day)");
                    note(task, &text);
                }
                task.status = Status::Doing { by: me.clone(), since: now };
                task.resume = None;
            }
            Change::Done { note: text } => {
                short_ok("the note", &text)?;
                if matches!(task.status, Status::Done { .. }) {
                    return Err(format!("#{id} is already done"));
                }
                if let Some(by) = &held {
                    return refuse("finish", by);
                }
                note(task, &text);
                task.status = Status::Done { at: now };
                if (task.by == Who::You || task.for_ == Who::You) && *me != Who::You {
                    let tail = if text.trim().is_empty() { String::new() } else { format!(" ({})", text.trim()) };
                    pushes.push(Push::new(me, format!("Done #{id}: {}{tail}", task.title), Some(id)));
                }
            }
            Change::Block { why } => {
                text_ok("the reason", &why, MAX_TEXT)?;
                if let Some(by) = &held {
                    return refuse("block", by);
                }
                if task.status.closed() {
                    return Err(format!("#{id} is {}; reopen it first", task.status.word()));
                }
                note(task, &format!("blocked: {}", why.trim()));
                task.status = Status::Blocked { why: why.trim().to_string() };
            }
            Change::Reopen => {
                if task.status == Status::Open {
                    return Err(format!("#{id} is already open"));
                }
                if let Some(by) = &held {
                    return refuse("reopen", by);
                }
                task.status = Status::Open;
            }
            Change::Drop { note: text } => {
                short_ok("the note", &text)?;
                if matches!(task.status, Status::Dropped { .. }) {
                    return Err(format!("#{id} is already dropped"));
                }
                if let Some(by) = &held {
                    return refuse("drop", by);
                }
                note(task, &text);
                task.status = Status::Dropped { at: now };
            }
            Change::Give { .. } => {
                if let Some(by) = &held {
                    return refuse("give", by);
                }
                let to = to.expect("resolved above");
                note(task, &format!("given to {to}"));
                if task.status.holder().is_some() || matches!(task.status, Status::Waiting { .. }) {
                    task.status = Status::Open;
                }
                if to == Who::You && *me != Who::You {
                    pushes.push(Push::new(me, format!("#{id} for you: {}", task.title), Some(id)));
                }
                task.for_ = to;
            }
            Change::Note { text } => {
                text_ok("the note", &text, MAX_TEXT)?;
                note(task, &text);
                if task.for_ == Who::You && *me != Who::You {
                    pushes.push(Push::new(me, format!("#{id}: {}", text.trim()), Some(id)));
                }
            }
            Change::Deliver { note: text } => {
                text_ok("the delivery (what changed, the commit, how it was checked)", &text, MAX_TEXT)?;
                match &task.status {
                    Status::Doing { by, .. } if by == me || *me == Who::You => {}
                    Status::Doing { by, .. } => return Err(format!("#{id} is being done by {by}, not you")),
                    other => return Err(format!("#{id} is {}; claim it first", other.word())),
                }
                let text = text.trim().to_string();
                note(task, &format!("delivered: {text}"));
                // A child's goes to its parent (`Board::children`), else to the owner.
                if !task.parent_waits() {
                    pushes.push(review_push(id, me, &text));
                    if let Some(parent) = task.parent.as_mut() {
                        parent.told = true;
                    }
                }
                task.status = Status::Review { by: me.clone(), at: now, delivery: text };
                if let Some(budget) = task.budget.as_mut().filter(|_| !my_session.is_empty()) {
                    budget.claude_session = my_session;
                }
            }
            Change::Accept => {
                let Status::Review { by, at, .. } = &task.status else {
                    return Err(format!("#{id} is {}, not waiting for review", task.status.word()));
                };
                if task.branch.is_empty() {
                    note(task, "accepted");
                    task.status = Status::Done { at: now };
                } else {
                    // Done once the branch is merged (etd, Action::Merge).
                    let machine = by.agent_parts().map(|(m, _)| m.to_string()).ok_or("the delivery has no agent to merge from")?;
                    action = Some(Action::Merge { id, machine, project: task.project.clone(), branch: task.branch.clone(), at: *at });
                }
            }
            Change::Revise { text } => {
                text_ok("the revision", &text, MAX_TEXT)?;
                let Some((mut by, state, claude_session)) = reviewer else {
                    return Err(format!("#{id} is {}, not waiting for review", task.status.word()));
                };
                note(task, &format!("revise: {}", text.trim()));
                task.status = Status::Doing { by: by.clone(), since: now };
                if let Some(budget) = task.budget.as_mut() {
                    *budget = Budget { calls: 0, started: now, ..budget.clone() };
                }
                if let Some((machine, session)) = by.agent_parts().filter(|(m, s)| session_ok(m) && session_ok(s)) {
                    let outside = session == outside_name(&claude_session);
                    let (machine, session) = (machine.to_string(), if outside { format!("task-{id}") } else { session.to_string() });
                    action = match state.as_str() {
                        s if WAKEABLE.contains(&s) && !outside => Some(Action::Wake { machine, session }),
                        // Its session ended (Autopilot ends it after a delivery): again, with its context.
                        GONE | "" => {
                            let resume = if session_ok(&claude_session) { claude_session } else { String::new() };
                            by = Who::Agent(format!("{machine}/{session}"));
                            task.status = Status::Starting { by: by.clone(), since: now, with: vec![] };
                            Some(Action::Start { id, machine, session, resume })
                        }
                        // Working, at a prompt, or not in manymux: it reads the
                        // message at its next stop or prompt.
                        _ => None,
                    };
                }
                // The owner delivered it: the note says it, and no agent reads it.
                message = (by != Who::You).then(|| (by, text.trim().to_string()));
            }
            Change::Auto { on } => task.auto = on,
            Change::Priority { on } => task.priority = on,
        }
        if task.status.closed() && !was_closed {
            if task.trees.is_empty() {
                started_on.iter().for_each(|machine| task.tree_on(machine));
            }
            task.trees.iter_mut().for_each(|t| (t.tried, t.off) = (None, false));
            if task.trees.is_empty() && !task.branch.is_empty() {
                let text = format!("a worktree of {} may be left: etd does not know on which machine", task.branch);
                task.notes.push(Note::new(Who::You, now, text));
            }
        }
        if task.status.closed() && task.child_of(me) {
            if let Some(parent) = task.parent.as_mut() {
                parent.told = true;
            }
        }
        task.updated = now;
        let task = task.clone();
        if let Some((to, text)) = message {
            self.message(Message { id: 0, from: me.clone(), to, task: Some(task.id), text, at: now, read: None, shell });
        }
        Ok(Outcome { reply: Reply::Changed { task }, pushes, changed: true, action })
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
        let task = self.tasks.iter_mut().find(|t| t.id == cleanup.id && t.status.closed());
        let tree = task.and_then(|t| t.trees.iter_mut().find(|t| t.machine == cleanup.machine));
        tree.is_some_and(|tree| !std::mem::replace(&mut tree.off, true))
    }

    /// etd removed the worktree of `cleanup`, or there was none.
    pub fn cleaned(&mut self, cleanup: &Cleanup) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == cleanup.id && t.status.closed()) {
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
    /// it no longer has (iOS ends those within 8 h), and the standing
    /// approvals that ended. True if any went.
    fn prune(&mut self, now: u64) -> bool {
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
        agents != self.agents.len() || live != self.live.len() || approvals != self.autopilot.approvals.len()
    }

    /// The Live Activity pushes that bring the owner's phones in line with
    /// the agents' states (PLAN-board 6.1); `live` keeps what was sent. The
    /// Board's machine runs it after each request and once a minute.
    pub fn live_events(&mut self, now: u64) -> Vec<ActivityEvent> {
        let mut events = vec![];
        for (name, agent) in &self.agents {
            if self.live.get(name).is_some_and(|l| now.saturating_sub(l.started) >= LIVE_MAX) {
                self.live.remove(name); // iOS has ended it
            }
            let task = self
                .tasks
                .iter()
                .find(|t| matches!(&t.status, Status::Doing { by, .. } if by.to_string() == *name))
                .map(|t| format!("#{} {}", t.id, t.title))
                .unwrap_or_default();
            let state = agent.state.as_str();
            let event = |event, task: &str, since| ActivityEvent {
                event,
                agent: name.clone(),
                project: agent.project.clone(),
                state: state.to_string(),
                task: task.to_string(),
                since,
            };
            match self.live.get_mut(name) {
                None if LIVE_STATES.contains(&state) => {
                    self.live.insert(name.clone(), Live { started: now, state: state.into(), task: task.clone(), since: now });
                    events.push(event("start", &task, now));
                }
                None => {}
                Some(live) => {
                    let same = live.state == state;
                    let since = if same { live.since } else { now };
                    if state == GONE || (same && WAKEABLE.contains(&state) && now.saturating_sub(since) >= LIVE_DONE) {
                        events.push(event("end", &task, since));
                        self.live.remove(name);
                    } else if !state.is_empty() && (!same || live.task != task) {
                        *live = Live { started: live.started, state: state.into(), task: task.clone(), since };
                        events.push(event("update", &task, since));
                    }
                }
            }
        }
        events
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

    pub(crate) fn task(&self, id: u32) -> Result<&Task, String> {
        self.tasks.iter().find(|t| t.id == id).ok_or_else(|| format!("no task #{id}"))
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
    fn default_list(&self, me: &Who, project: &str, all: bool) -> Vec<Task> {
        self.sorted(
            |t| {
                (all || !t.status.closed())
                    && (*me == Who::You
                        || t.for_ == *me
                        || matches!(&t.status, Status::Doing { by, .. } if by == me)
                        || t.child_of(me)
                        || (t.for_ == Who::Anyone && (t.project.is_empty() || t.project == project)))
            },
            me,
        )
    }

    /// Those for `me` first, then by status, then oldest first.
    fn sorted(&self, keep: impl Fn(&Task) -> bool, me: &Who) -> Vec<Task> {
        let mut tasks: Vec<Task> = self.tasks.iter().filter(|t| keep(t)).cloned().collect();
        tasks.sort_by_key(|t| (t.for_ != *me, t.status.rank(), t.id));
        tasks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            json,
            r#"{"by":{"kind":"agent","session":"claude","project":"etd"},"op":{"op":"tell","to":"you","task":3,"text":"hi"}}"#
        );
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
        change(&mut board, agent("a", "etd"), "trigkey", 1, Change::Done { note: "b80b7a4".into() });
        let Reply::Error { error } = change(&mut board, agent("b", "etd"), "m1-mini", 1, Change::Claim) else { panic!() };
        assert!(error.contains("reopen"), "{error}");
        assert_eq!(board.tasks[0].notes[0].text, "b80b7a4");
    }

    #[test]
    fn only_the_agent_doing_a_task_finishes_or_drops_it() {
        let ends = || [Change::Done { note: String::new() }, Change::Drop { note: String::new() }];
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
            board.apply(Ask { by: agent(session, "etd"), op: Op::Seen { state: state.into(), messages: false } }, "trigkey", now);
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
        };
        board.apply(Ask { by: you(), op: Op::Add { task } }, "trigkey", 100);
        let Reply::Error { error } = change(&mut board, agent("a", ""), "trigkey", 2, Change::Claim) else { panic!() };
        assert!(error.contains("after #1"), "{error}");
        let out =
            board.apply(Ask { by: agent("a", ""), op: Op::Change { id: 1, change: Change::Done { note: String::new() } } }, "trigkey", 300);
        assert_eq!(out.pushes[0].body, "Done #1: Release");
        // Board #267: an agent's task for the owner, done by an agent.
        add(&mut board, agent("a", ""), "trigkey", "Log in to gh", Some("you"));
        let done = Op::Change { id: 3, change: Change::Done { note: "it was done".into() } };
        let out = board.apply(Ask { by: agent("a", ""), op: done }, "trigkey", 400);
        assert_eq!(out.pushes[0].body, "Done #3: Log in to gh (it was done)");
        // Between agents: no push.
        add(&mut board, agent("a", ""), "trigkey", "Tidy up", Some("anyone"));
        let done = Op::Change { id: 4, change: Change::Done { note: String::new() } };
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
            board.apply(Ask { by: outside(), op: Op::Seen { state: state.into(), messages: false } }, "trigkey", now);
        };
        seen(&mut board, "done", 100);
        let to = || "trigkey/claude-1234abcd".parse::<Who>().unwrap();
        let tell = Op::Tell { to: to(), task: None, text: "hi".into(), wake: true };
        let out = board.apply(Ask { by: you(), op: tell }, "trigkey", 110);
        let Reply::Told { wake, .. } = out.reply else { panic!() };
        assert!(out.action.is_none() && wake.contains("is not in manymux"), "{wake}");

        add(&mut board, you(), "trigkey", "Fix it", Some("anyone"));
        let act = |board: &mut Board, by: Caller, change: Change| {
            board.apply(Ask { by, op: Op::Change { id: 1, change } }, "trigkey", 200).action
        };
        act(&mut board, outside(), Change::Claim);
        act(&mut board, outside(), Change::Deliver { note: "abc".into() });
        let revise = || Change::Revise { text: "and the test".into() };
        // At its prompt: it reads the message at its next one.
        assert_eq!(act(&mut board, you(), revise()), None);
        assert_eq!(board.tasks[0].status, Status::Doing { by: to(), since: 200 });
        // Ended: its conversation goes on in the task's own session.
        act(&mut board, outside(), Change::Deliver { note: "def".into() });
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
        change(&mut board, you(), "trigkey", 1, Change::Deliver { note: "abc".into() });
        let Reply::Changed { task } = change(&mut board, you(), "trigkey", 1, Change::Revise { text: "more".into() }) else { panic!() };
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
        let Reply::Overview { unread, .. } = board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Overview }, "m1-mini", 120).reply
        else {
            panic!()
        };
        assert_eq!(unread, 1);
        let Reply::Inbox { messages } =
            board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Inbox { peek: false } }, "m1-mini", 130).reply
        else {
            panic!()
        };
        assert_eq!(messages[0].from, Who::Agent("trigkey/claude".into()));
        let Reply::Inbox { messages } =
            board.apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Inbox { peek: false } }, "m1-mini", 140).reply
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
            .apply(Ask { by: agent("et-ios", "et-ios"), op: Op::Seen { state: "working".into(), messages: true } }, "m1-mini", 142)
            .reply
        else {
            panic!()
        };
        assert_eq!(messages[0].text, "again");
        assert_eq!(board.agents["m1-mini/et-ios"].state, "working");
        // A machine with no agent seen, and a message to you.
        let Reply::Error { error } = board
            .apply(
                Ask { by: you(), op: Op::Tell { to: "gmktec".parse().unwrap(), task: None, text: "x".into(), wake: false } },
                "trigkey",
                150,
            )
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
        let seen = |state: &str| Op::Seen { state: state.into(), messages: false };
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
        let seen = |state: &str| Op::Seen { state: state.into(), messages: false };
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
        let seen = |state: &str| Op::Seen { state: state.into(), messages: false };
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
            board.apply(Ask { by: agent("a", "etd"), op: Op::Seen { state: "done".into(), messages: true } }, "trigkey", now);
            board.agents["trigkey/a"].clone()
        };
        assert_eq!(stop(&mut board, 100).state, "done");
        let tell = Op::Tell { to: "trigkey/a".parse().unwrap(), task: None, text: "one more".into(), wake: false };
        board.apply(Ask { by: you(), op: tell }, "trigkey", 200);
        let a = stop(&mut board, 300);
        assert_eq!((a.state.as_str(), a.prompted), ("working", 0), "blocked, and nobody typed");
        assert_eq!(stop(&mut board, 400).state, "done");
        // Blocked for another reason: the hook says so itself (Board #266).
        let works = |messages| Op::Seen { state: "working".into(), messages };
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
        assert!(!["/tmp/clone", "..", ".", "a/b", "../x"].iter().any(|p| project_ok(p)));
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
        };
        assert!(matches!(board.apply(Ask { by: you(), op: Op::Add { task } }, "trigkey", 1).reply, Reply::Error { .. }));
        assert!(board.tasks.is_empty());
    }

    #[test]
    fn wake_only_an_agent_at_its_prompt() {
        let mut board = Board::default();
        let report = |board: &mut Board, state: &str| {
            board.apply(Ask { by: agent("work", ""), op: Op::Seen { state: state.into(), messages: false } }, "mac-mini", 100);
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
        report(&mut board, GONE);
        let out = tell(&mut board, you());
        assert_eq!(out.action, None, "an ended session has no prompt to type into");
        let Reply::Told { wake, .. } = out.reply else { panic!() };
        assert!(wake.contains("session has ended"), "{wake}");
    }

    #[test]
    fn live_activities_follow_the_agents() {
        let mut board = Board::default();
        let report = |board: &mut Board, state: &str, now: u64| {
            board.apply(Ask { by: agent("task-21", "etd"), op: Op::Seen { state: state.into(), messages: false } }, "trigkey", now);
        };
        let events = |board: &mut Board, now: u64| {
            board.live_events(now).into_iter().map(|e| (e.event, e.state, e.task, e.since)).collect::<Vec<_>>()
        };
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
            board.apply(Ask { by: agent(session, ""), op: Op::Seen { state: state.into(), messages: false } }, "trigkey", now);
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
            board.apply(Ask { by: agent(session, ""), op: Op::Seen { state: state.into(), messages: false } }, "trigkey", 100);
        };
        report(&mut board, "claude-1234abcd", "idle");
        report(&mut board, "task-7", "working");
        assert_eq!(names(&mut board), ["trigkey/claude-1234abcd", "trigkey/task-7"]);
        report(&mut board, "claude-1234abcd", GONE);
        assert_eq!(names(&mut board), ["trigkey/task-7"], "SessionEnd hides it at once, not after a day");
        assert_eq!(board.resolve("trigkey".parse().unwrap(), &Who::You, 120), Ok("trigkey/task-7".parse().unwrap()));
        // A resumed session: any request brings it back, its state unknown
        // until its next hook.
        let by = Caller::Agent {
            session: "claude-1234abcd".into(),
            claude_session: String::new(),
            project: String::new(),
            cwd: "/home/e".into(),
        };
        board.apply(Ask { by, op: Op::Inbox { peek: true } }, "trigkey", 110);
        assert_eq!(board.agents["trigkey/claude-1234abcd"].state, "");
        assert_eq!(names(&mut board), ["trigkey/claude-1234abcd", "trigkey/task-7"]);
    }
    /// Agents list tasks and send hooks all day: only what they change is saved.
    #[test]
    fn an_agent_that_only_looks_changes_nothing() {
        let mut board = Board::default();
        let seen = |state: &str| Op::Seen { state: state.into(), messages: false };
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
        assert!(refused(&mut board, you(), Op::Change { id: 1, change: Change::Done { note: "x".repeat(MAX_TEXT + 1) } }));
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
            board.apply(Ask { by: agent(&format!("s{n}"), ""), op: Op::Seen { state: state.into(), messages: false } }, "trigkey", 100 + n);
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
}
