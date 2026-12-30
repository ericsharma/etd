//! The limits, what the Board keeps of Autopilot, and what it answers.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::Routine;
use crate::abilities::Abilities;
use crate::board::{Task, Who};

/// Error string sent by a machine that has no Claude login (it still sends its
/// abilities and repositories, and takes no Autopilot tasks; Board #118).
pub const NO_LOGIN: &str = "no Claude login";

/// D4: start nothing at or above this much of the 5-hour window, in percent,
/// on a machine where the owner set no other (`Ceilings`, Board #460).
pub const FIVE_HOUR_CEILING: f64 = 80.0;
/// D4: the same for the weekly window.
pub const WEEKLY_CEILING: f64 = 70.0;
/// The longest model name `Op::AutopilotModel` takes.
pub const MAX_MODEL: usize = 100;
/// §3.1: a machine where the owner typed a prompt this recently is theirs.
pub const OWNER_QUIET: u64 = 10 * 60;
/// D2: tool calls per Autopilot task, then the handoff.
pub const BUDGET_CALLS: u32 = 150;
/// D2: wall time per Autopilot task.
pub const BUDGET_SECS: u64 = 2 * 3600;
/// D3: Autopilot agents at a time per machine.
pub const SLOTS: u32 = 1;
/// The most the owner can give a machine (`Op::Slots`).
pub const MAX_SLOTS: u32 = 8;
/// "Use it or lose it" (§3.1): a second slot when the 5-hour window resets in
/// less than this with more than `LOSE_IT_LEFT` percent left.
pub const LOSE_IT_SECS: u64 = 90 * 60;
pub const LOSE_IT_LEFT: f64 = 40.0;
/// A capacity report older than this says nothing: that machine starts nothing.
pub const REPORT_FRESH: u64 = 20 * 60;
/// An Autopilot session that no hook reported this long after its start, or
/// after it was woken for a revision, did not start.
pub const START_GRACE: u64 = 10 * 60;
/// An approval's `project` for every project that no approval names.
pub const EVERY_PROJECT: &str = "*";
/// A standing approval's `per_day` counts starts in this window.
pub(super) const DAY: u64 = 24 * 3600;

/// One usage window of a Claude login, as the usage API gives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// Percent used.
    pub used: f64,
    /// When it resets, seconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets: Option<u64>,
}

/// What a machine's etd reports about its Claude login (`Op::Capacity`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Capacity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly: Option<Window>,
    /// Why there is no usage (not logged in, the usage API failed), or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// When the report came.
    #[serde(default)]
    pub at: u64,
    /// A usage limit an agent hit (its session said so): nothing starts here
    /// until then.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub limited_until: u64,
    /// The git repositories in its home folder (`~/<name>/.git`), by folder name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    /// What this machine can do (Board #118).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abilities: Option<Abilities>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_none(n: &u32) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Where Autopilot starts nothing on one machine (Board #460): at or above
/// this much of each window, in percent, 1 to 100. Without one: D4's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ceilings {
    pub five_hour: u32,
    pub weekly: u32,
}

impl Default for Ceilings {
    fn default() -> Ceilings {
        Ceilings { five_hour: FIVE_HOUR_CEILING as u32, weekly: WEEKLY_CEILING as u32 }
    }
}

impl Ceilings {
    pub fn valid(&self) -> bool {
        (1..=100).contains(&self.five_hour) && (1..=100).contains(&self.weekly)
    }
}

/// A model for `claude --model` (Board #460): empty (the machine's
/// default), or an alias or id of letters, digits and `-._:/[]`.
pub fn model_ok(model: &str) -> bool {
    model.len() <= MAX_MODEL && model.chars().all(|c| c.is_ascii_alphanumeric() || "-._:/[]".contains(c))
}

fn five_hour_ceiling() -> u32 {
    Ceilings::default().five_hour
}

fn weekly_ceiling() -> u32 {
    Ceilings::default().weekly
}

/// A standing approval (§3.2, D1): tasks of `project` may run on their own,
/// `per_day` a day, until `until`. Only the owner makes one. One for
/// `EVERY_PROJECT` counts its starts in all of them together, and says nothing
/// of a project that has an approval of its own: that one's machines and
/// number stay the limit there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub id: u32,
    pub project: String,
    /// None: tasks for anyone. Only one made before Board #257 has a name
    /// here, and it matches no task.
    #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
    pub for_: Option<Who>,
    pub per_day: u32,
    /// Seconds since 1970; None: no end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    pub created: u64,
    /// When it started tasks, the last day's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starts: Vec<u64>,
    /// The machines its tasks may run on; empty: any. A project that needs
    /// a Mac (Xcode) gets `["mac-mini"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<String>,
}

impl Approval {
    pub fn used_today(&self, now: u64) -> u32 {
        self.starts.iter().filter(|t| now.saturating_sub(**t) < DAY).count() as u32
    }

    pub(crate) fn valid(&self, now: u64) -> bool {
        self.until.is_none_or(|u| now < u)
    }

    /// It is for `task`'s project by name, used up today or not.
    pub(super) fn names(&self, task: &Task, now: u64) -> bool {
        self.project == task.project && self.takes(task, now)
    }

    fn takes(&self, task: &Task, now: u64) -> bool {
        self.valid(now) && self.for_.as_ref().is_none_or(|w| *w == task.for_)
    }

    /// It lets `task` run. `named`: some approval `names` its project.
    pub(super) fn matches(&self, task: &Task, named: bool, now: u64) -> bool {
        let project = if named { self.project == task.project } else { self.project == EVERY_PROJECT && !task.project.is_empty() };
        project && self.takes(task, now) && self.used_today(now) < self.per_day
    }
}

/// The Board's Autopilot state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Autopilot {
    #[serde(default, skip_serializing_if = "is_false")]
    pub on: bool,
    #[serde(default)]
    pub next_approval: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<Approval>,
    #[serde(default, skip_serializing_if = "is_none")]
    pub next_routine: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routines: Vec<Routine>,
    /// Each machine's last report, by its network name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, Capacity>,
    /// Slots per machine where not `SLOTS`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slots: BTreeMap<String, u32>,
    /// Usage ceilings per machine where not D4's (Board #460).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ceilings: BTreeMap<String, Ceilings>,
    /// The model its agents start with (`claude --model`); empty: each
    /// machine's default (Board #460).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
}

impl Autopilot {
    pub fn is_default(&self) -> bool {
        *self == Autopilot::default()
    }
}

/// The budget of an Autopilot task (D2), while and after it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    /// Tool calls so far (the agent's hook reports them).
    #[serde(default)]
    pub calls: u32,
    /// 0: no limit (a child agent, Board #119).
    pub limit_calls: u32,
    #[serde(default)]
    pub limit_secs: u64,
    /// When the agent started (again, after a revision).
    pub started: u64,
    /// The Claude session of its delivery, for a revision after its
    /// session ended (the agent's record may be gone by then).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claude_session: String,
    /// The model its agent starts with (`Autopilot::model` at its start);
    /// empty: the machine's default (Board #460).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
}

impl Budget {
    pub fn new(now: u64) -> Budget {
        Budget {
            calls: 0,
            limit_calls: BUDGET_CALLS,
            limit_secs: BUDGET_SECS,
            started: now,
            claude_session: String::new(),
            model: String::new(),
        }
    }

    /// Counts, and never ends: a child agent's.
    pub fn unlimited(now: u64) -> Budget {
        Budget { limit_calls: 0, limit_secs: 0, ..Budget::new(now) }
    }
}

/// A machine in `Reply::Autopilot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineView {
    pub machine: String,
    pub slots: u32,
    /// The Autopilot tasks running there.
    pub running: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly: Option<Window>,
    /// Nothing starts there until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_until: Option<u64>,
    /// Why nothing starts there now (paused, the owner is typing, no report),
    /// or empty: a free slot or all slots in use.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// What this machine can do (Board #118).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abilities: Option<Abilities>,
    /// One-line summary of `abilities` (same words as `etd machines`), for the app.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub abilities_text: String,
    /// Its `Ceilings` (Board #460); from an etd before them, D4's.
    #[serde(default = "five_hour_ceiling")]
    pub five_hour_ceiling: u32,
    #[serde(default = "weekly_ceiling")]
    pub weekly_ceiling: u32,
}

/// A standing approval in `Reply::Autopilot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalView {
    pub id: u32,
    pub project: String,
    #[serde(default, rename = "for", skip_serializing_if = "Option::is_none")]
    pub for_: Option<Who>,
    pub per_day: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    pub used_today: u32,
    /// The machines its tasks may run on; absent: any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<String>,
}

/// The overview's short Autopilot line, for the widget and the Board's header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub on: bool,
    pub running: usize,
    pub free: usize,
}
