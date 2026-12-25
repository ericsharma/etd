//! Autopilot (et-ios docs/PLAN-autopilot.md): idle machines take Board tasks
//! on their own, inside limits the owner set once. This is the record and its
//! rules, with no I/O: each machine's capacity (its Claude login's usage, its
//! slots, the owner's own activity), the owner's standing approvals, which
//! tasks may run, and the dispatcher's choice. etd (`board.rs`) runs the
//! dispatcher on the Board's machine and starts what it picks.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::abilities::Abilities;
use crate::board::{session_ok, Action, Board, Note, Status, Task, Who, AGENT_FRESH, GONE, WAKEABLE};

/// Error string sent by a machine that has no Claude login (it still sends its
/// abilities and repositories, and takes no Autopilot tasks; Board #118).
pub const NO_LOGIN: &str = "no Claude login";

/// D4: start nothing at or above this much of the 5-hour window, in percent.
pub const FIVE_HOUR_CEILING: f64 = 80.0;
/// D4: the same for the weekly window.
pub const WEEKLY_CEILING: f64 = 70.0;
/// §3.1: a machine where the owner typed a prompt this recently is theirs.
pub const OWNER_QUIET: u64 = 10 * 60;
/// D2: tool calls per Autopilot task, then the handoff.
pub const BUDGET_CALLS: u32 = 150;
/// D2: wall time per Autopilot task.
pub const BUDGET_SECS: u64 = 2 * 3600;
/// D3: Autopilot agents at a time per machine.
pub const SLOTS: u32 = 1;
/// "Use it or lose it" (§3.1): a second slot when the 5-hour window resets in
/// less than this with more than `LOSE_IT_LEFT` percent left.
pub const LOSE_IT_SECS: u64 = 90 * 60;
pub const LOSE_IT_LEFT: f64 = 40.0;
/// A capacity report older than this says nothing: that machine starts nothing.
pub const REPORT_FRESH: u64 = 20 * 60;
/// An Autopilot session that no hook reported this long after its start, or
/// after it was woken for a revision, did not start.
pub const START_GRACE: u64 = 10 * 60;
/// A standing approval's `per_day` counts starts in this window.
const DAY: u64 = 24 * 3600;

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

fn is_false(b: &bool) -> bool {
    !*b
}

/// A standing approval (§3.2, D1): tasks of `project` may run on their own,
/// `per_day` a day, until `until`. Only the owner makes one.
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

    fn matches(&self, task: &Task, now: u64) -> bool {
        self.valid(now)
            && self.project == task.project
            && self.for_.as_ref().is_none_or(|w| *w == task.for_)
            && self.used_today(now) < self.per_day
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
    /// Each machine's last report, by its network name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, Capacity>,
    /// Slots per machine where not `SLOTS`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub slots: BTreeMap<String, u32>,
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
}

impl Budget {
    pub fn new(now: u64) -> Budget {
        Budget { calls: 0, limit_calls: BUDGET_CALLS, limit_secs: BUDGET_SECS, started: now, claude_session: String::new() }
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

/// Why a machine starts nothing now, or how many it may start.
#[derive(Debug, Clone, PartialEq)]
enum Room {
    Free(u32),
    Full,
    Paused { until: u64, why: String },
    No(String),
}

fn pct(used: f64) -> String {
    format!("{} %", used.round() as i64)
}

impl Board {
    /// `machine/task-<id>` runs an Autopilot task: the task it does has a budget.
    fn autopilot_task(&self, agent: &str) -> Option<&Task> {
        let (_, session) = agent.split_once('/')?;
        let id: u32 = session.strip_prefix("task-")?.parse().ok()?;
        self.tasks.iter().find(|t| t.id == id && t.budget.is_some())
    }

    /// Autopilot tasks now starting or running on `machine`.
    pub fn running_on(&self, machine: &str) -> Vec<u32> {
        self.tasks
            .iter()
            .filter(|t| t.budget.is_some())
            .filter(|t| t.status.holder().and_then(Who::agent_parts).is_some_and(|(m, _)| m == machine))
            .map(|t| t.id)
            .collect()
    }

    fn slots(&self, machine: &str) -> u32 {
        self.autopilot.slots.get(machine).copied().unwrap_or(SLOTS)
    }

    /// The owner typed a prompt on `machine` in the last `OWNER_QUIET`.
    fn owner_typing(&self, machine: &str, now: u64) -> bool {
        self.agents.values().any(|a| {
            a.machine == machine && a.prompted > 0 && now.saturating_sub(a.prompted) < OWNER_QUIET && self.autopilot_task(&a.name).is_none()
        })
    }

    fn room(&self, machine: &str, now: u64) -> Room {
        let Some(cap) = self.autopilot.machines.get(machine) else { return Room::No("no usage report".into()) };
        if cap.limited_until > now {
            return Room::Paused { until: cap.limited_until, why: "a usage limit was hit".into() };
        }
        if now.saturating_sub(cap.at) >= REPORT_FRESH {
            return Room::No("no usage report in the last 20 min".into());
        }
        if !cap.error.is_empty() {
            return Room::No(cap.error.clone());
        }
        let (Some(five), Some(week)) = (&cap.five_hour, &cap.weekly) else {
            return Room::No("no usage windows in the report".into());
        };
        // A reset time in the past: the window has started again.
        let live = |w: &Window| w.resets.is_none_or(|r| r > now);
        if live(week) && week.used >= WEEKLY_CEILING {
            return Room::Paused { until: week.resets.unwrap_or(0), why: format!("weekly window {} used", pct(week.used)) };
        }
        if live(five) && five.used >= FIVE_HOUR_CEILING {
            return Room::Paused { until: five.resets.unwrap_or(0), why: format!("5-hour window {} used", pct(five.used)) };
        }
        if self.owner_typing(machine, now) {
            return Room::No("you typed there in the last 10 min".into());
        }
        let mut slots = self.slots(machine);
        let lose_it = live(five) && five.resets.is_some_and(|r| r.saturating_sub(now) < LOSE_IT_SECS) && 100.0 - five.used > LOSE_IT_LEFT;
        // 0 slots: the owner wants nothing there.
        if lose_it && slots > 0 {
            slots += 1;
        }
        let running = self.running_on(machine).len() as u32;
        if running >= slots {
            Room::Full
        } else {
            Room::Free(slots - running)
        }
    }

    /// What lets `task` run: marked auto (`None`), or each approval that
    /// matches it, oldest first (they can be for other machines). Empty: nothing.
    fn allowed(&self, task: &Task, now: u64) -> Vec<Option<u32>> {
        if task.auto {
            return vec![None];
        }
        self.autopilot.approvals.iter().filter(|a| a.matches(task, now)).map(|a| Some(a.id)).collect()
    }

    /// The first of them that lets `task` run on `machine`.
    fn allowed_on(&self, task: &Task, machine: &str, now: u64) -> Option<Option<u32>> {
        let on = |approval: &Option<u32>| self.machines_for(task, *approval, now).is_none_or(|on| on.iter().any(|m| m == machine));
        self.allowed(task, now).into_iter().find(on)
    }

    /// Tasks Autopilot may start now, in order (D5): open, for anyone (a task
    /// for a named agent waits for it), its `after` tasks done, marked auto or
    /// approved; priority first, then oldest.
    pub fn eligible(&self, now: u64) -> Vec<&Task> {
        let mut tasks: Vec<&Task> = self
            .tasks
            .iter()
            .filter(|t| t.status == Status::Open && t.for_ == Who::Anyone)
            .filter(|t| t.after.iter().all(|a| self.tasks.iter().any(|d| d.id == *a && matches!(d.status, Status::Done { .. }))))
            .filter(|t| !self.allowed(t, now).is_empty())
            .collect();
        tasks.sort_by_key(|t| (!t.priority, t.id));
        tasks
    }

    /// The machines `task` may run on (None: any). Through an approval: its
    /// `on`. Marked auto: the `on` of the project's approvals that have one
    /// (a project that needs a Mac needs it however it was allowed).
    fn machines_for(&self, task: &Task, approval: Option<u32>, now: u64) -> Option<Vec<String>> {
        let on: Vec<String> = match approval {
            Some(id) => self.autopilot.approvals.iter().filter(|a| a.id == id).flat_map(|a| a.on.clone()).collect(),
            None => {
                self.autopilot.approvals.iter().filter(|a| a.valid(now) && a.project == task.project).flat_map(|a| a.on.clone()).collect()
            }
        };
        (!on.is_empty()).then_some(on)
    }

    /// `project` is checked out on `machine`: its etd lists it. An older etd
    /// sends no list: then an agent worked in it there. That is no proof where
    /// there is a list: the agent ended, and the folder can be gone.
    fn has_project(&self, machine: &str, project: &str) -> bool {
        project.is_empty()
            || match self.autopilot.machines.get(machine).map(|c| &c.projects) {
                Some(projects) if !projects.is_empty() => projects.iter().any(|p| p == project),
                _ => self.agents.values().any(|a| a.machine == machine && a.project == project),
            }
    }

    /// `machine` has every ability `needs` asks for. Empty `needs`: any machine
    /// (including older etds that have not sent abilities).
    fn has_needs(&self, machine: &str, needs: &[String]) -> bool {
        needs.is_empty() || self.autopilot.machines.get(machine).and_then(|c| c.abilities.as_ref()).is_some_and(|a| a.has_all(needs))
    }

    /// Why no machine can run `task` (its `needs`, or its repository), or None
    /// if at least one allowed machine with a Claude login has all of them.
    pub fn unfit_reason(&self, task: &Task, now: u64) -> Option<String> {
        let allowed = |m: &str| self.allowed_on(task, m, now).is_some();
        let has_login = |c: &Capacity| !(c.error == NO_LOGIN && c.five_hour.is_none() && c.weekly.is_none());
        let machines = self.autopilot.machines.iter();
        let fit: Vec<&str> =
            machines.filter(|(m, c)| has_login(c) && allowed(m) && self.has_needs(m, &task.needs)).map(|(m, _)| m.as_str()).collect();
        if !fit.is_empty() {
            let there = fit.iter().any(|m| self.has_project(m, &task.project));
            return (!there).then(|| format!("there is no repository ~/{} on {}", task.project, fit.join(", ")));
        }
        if task.needs.is_empty() {
            return None;
        }
        let missing: Vec<&str> = task
            .needs
            .iter()
            .filter(|need| !self.autopilot.machines.values().any(|c| c.abilities.as_ref().is_some_and(|a| a.has(need))))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Some(format!("no machine has {}", missing.join(", ")));
        }
        let any_has_all = self.autopilot.machines.values().any(|c| c.abilities.as_ref().is_some_and(|a| a.has_all(&task.needs)));
        if !any_has_all {
            return Some(format!("no machine has {}", task.needs.join(" and ")));
        }
        let allowed_has_all = self.autopilot.machines.keys().any(|m| allowed(m) && self.has_needs(m, &task.needs));
        if allowed_has_all {
            Some(format!("no machine with a Claude login has {}", task.needs.join(", ")))
        } else {
            Some(format!("no allowed machine has {}", task.needs.join(", ")))
        }
    }

    /// The next eligible task, and why a task waits if no machine can run it.
    pub fn next_task(&self, now: u64) -> (Option<u32>, String) {
        let eligible = self.eligible(now);
        let Some(first) = eligible.first() else {
            return (None, String::new());
        };
        if let Some(runnable) = eligible.iter().find(|t| self.unfit_reason(t, now).is_none()) {
            let why = if runnable.id != first.id {
                self.unfit_reason(first, now).map(|w| format!("#{} waits: {w}", first.id)).unwrap_or_default()
            } else {
                String::new()
            };
            return (Some(runnable.id), why);
        }
        (Some(first.id), self.unfit_reason(first, now).unwrap_or_default())
    }

    /// Why no agent can work in `project` on `machine`, as far as its last
    /// report says: a child agent (Board #119) has no other bounds.
    pub(crate) fn cannot_work(&self, project: &str, machine: &str) -> Option<String> {
        let cap = self.autopilot.machines.get(machine)?;
        if cap.error == NO_LOGIN {
            return Some(format!("{machine} has no Claude login"));
        }
        (!cap.projects.iter().any(|p| p == project)).then(|| format!("there is no repository ~/{project} on {machine}"))
    }

    /// Another agent works in `project` on `machine`, or is about to (D6: then
    /// a worktree). One just started has not reported yet: its task counts.
    fn shared_repo(&self, machine: &str, project: &str, now: u64) -> bool {
        let there = |t: &Task| {
            let holder = t.status.holder().filter(|_| t.project == project);
            holder.and_then(Who::agent_parts).is_some_and(|(m, _)| m == machine)
                && holder.is_some_and(|by| self.agents.get(&by.to_string()).is_none_or(|a| a.live(now)) || t.status.word() == "starting")
        };
        !project.is_empty()
            && (self.agents.values().any(|a| a.machine == machine && a.project == project && a.live(now)) || self.tasks.iter().any(there))
    }

    /// The dispatcher (§3.3): tidies up Autopilot tasks whose session is
    /// gone, then claims the next eligible tasks for free slots, best
    /// machine first. Returns what etd must end and start, and whether the
    /// Board changed. Does nothing while Autopilot is off, except tidying up.
    pub fn dispatch(&mut self, now: u64) -> (Vec<Action>, bool) {
        let (mut starts, mut changed) = self.tidy(now);
        if !self.autopilot.on {
            return (starts, changed);
        }
        let mut free: BTreeMap<String, u32> = self
            .autopilot
            .machines
            .keys()
            .filter_map(|m| match self.room(m, now) {
                Room::Free(n) if session_ok(m) => Some((m.clone(), n)),
                _ => None,
            })
            .collect();
        let ids: Vec<u32> = self.eligible(now).iter().map(|t| t.id).collect();
        for id in ids {
            if free.values().all(|n| *n == 0) {
                break;
            }
            let task = self.tasks.iter().find(|t| t.id == id).expect("listed");
            let headroom = |m: &str| self.autopilot.machines.get(m).and_then(|c| c.five_hour.as_ref()).map_or(100.0, |w| w.used);
            // Best machine: allowed, has the repository and required abilities, then the most headroom.
            let Some(machine) = free
                .iter()
                .filter(|(m, n)| {
                    // An approval's count may have run out in this round.
                    **n > 0
                        && self.allowed_on(task, m, now).is_some()
                        && self.has_project(m, &task.project)
                        && self.has_needs(m, &task.needs)
                })
                .min_by(|(a, _), (b, _)| headroom(a).total_cmp(&headroom(b)))
                .map(|(m, _)| m.clone())
            else {
                continue;
            };
            let approval = self.allowed_on(task, &machine, now).flatten();
            let resume = task.resume_on(&machine);
            let branch = if self.shared_repo(&machine, &task.project, now) { format!("task-{id}") } else { String::new() };
            let used = headroom(&machine);
            let session = format!("task-{id}");
            let agent = Who::Agent(format!("{machine}/{session}"));
            let why = match approval {
                None => "marked auto".to_string(),
                Some(a) => format!("standing approval {a}"),
            };
            let task = self.tasks.iter_mut().find(|t| t.id == id).expect("listed");
            // Claimed for that agent until it reports (its first hook): then doing.
            task.status = Status::Starting { by: agent, since: now, with: vec![] };
            task.budget = Some(Budget::new(now));
            task.resume = None;
            task.branch = branch.clone();
            task.tree_on(&machine);
            let place = if branch.is_empty() { String::new() } else { format!(", worktree branch {branch}") };
            let text = format!("Autopilot started it on {machine} ({why}; 5h: {} used{place})", pct(used));
            task.notes.push(Note::new(Who::You, now, text));
            task.updated = now;
            if let Some(a) = approval.and_then(|a| self.autopilot.approvals.iter_mut().find(|x| x.id == a)) {
                a.starts.retain(|t| now.saturating_sub(*t) < DAY);
                a.starts.push(now);
            }
            *free.get_mut(&machine).expect("free") -= 1;
            starts.push(Action::Start { id, machine, session, resume });
            changed = true;
        }
        (starts, changed)
    }

    /// Started agents that never reported (in `START_GRACE`), and running
    /// Autopilot tasks whose session ended without delivering, or was not
    /// seen for a day (no `SessionEnd` comes after a power loss): blocked, so
    /// the slot frees and the owner sees it. A start that never reported is
    /// also ended (`Action::End`): a session stuck at a prompt must not wake
    /// up later beside the task's next agent.
    fn tidy(&mut self, now: u64) -> (Vec<Action>, bool) {
        let mut stuck = vec![];
        let mut ends = vec![];
        for t in &self.tasks {
            let why = match &t.status {
                Status::Starting { by, since, .. } if now.saturating_sub(*since) >= START_GRACE => {
                    let end = by
                        .agent_parts()
                        .filter(|(m, s)| session_ok(m) && session_ok(s))
                        .map(|(m, s)| Action::End { machine: m.to_string(), session: s.to_string() });
                    // Once for the tasks of one start (`Start`'s `with`).
                    if let Some(end) = end.filter(|e| !ends.contains(e)) {
                        ends.push(end);
                    }
                    "the session did not start (no hook reported it in 10 min); etd ended it"
                }
                Status::Doing { by: Who::Agent(name), since } if t.budget.is_some() => {
                    let graced = now.saturating_sub(*since) >= START_GRACE;
                    match self.agents.get(name) {
                        Some(a) if a.state == GONE && a.seen >= *since => {
                            "the Autopilot session ended without delivering (its transcript has the work)"
                        }
                        // As a claim lapses (`Board::change`).
                        Some(a) if now.saturating_sub(a.seen.max(*since)) >= AGENT_FRESH => {
                            "the Autopilot session was not seen for a day: it died, or its machine is off (its transcript has the work)"
                        }
                        Some(a) if a.seen >= *since => continue,
                        // Revised since it was last seen (Board #254). At
                        // work, it reads that at its next stop; one on a
                        // machine that is off is woken when that is back.
                        Some(a) if a.state != GONE && !a.state.is_empty() && !WAKEABLE.contains(&a.state.as_str()) => continue,
                        Some(_) if self.wake_waits(name) => continue,
                        Some(_) if graced => "the Autopilot session was not woken for the revision (no hook reported it in 10 min)",
                        None if graced => "the Autopilot session did not start (no hook reported it in 10 min)",
                        _ => continue,
                    }
                }
                _ => continue,
            };
            stuck.push((t.id, why));
        }
        for (id, why) in &stuck {
            let task = self.tasks.iter_mut().find(|t| t.id == *id).expect("listed");
            task.notes.push(Note::new(Who::You, now, format!("blocked: {why}")));
            task.status = Status::Blocked { why: why.to_string() };
            task.updated = now;
        }
        (ends, !stuck.is_empty())
    }

    pub fn machine_views(&self, now: u64) -> Vec<MachineView> {
        self.autopilot
            .machines
            .iter()
            .map(|(machine, cap)| {
                let (paused_until, why) = match self.room(machine, now) {
                    Room::Paused { until, why } => (Some(until).filter(|u| *u > 0), why),
                    Room::No(why) => (None, why),
                    Room::Free(_) | Room::Full => (None, String::new()),
                };
                let no_login = cap.error == NO_LOGIN && cap.five_hour.is_none() && cap.weekly.is_none();
                let abilities_text = cap.abilities.as_ref().map(Abilities::line).unwrap_or_default();
                MachineView {
                    machine: machine.clone(),
                    slots: if no_login { 0 } else { self.slots(machine) },
                    running: self.running_on(machine),
                    five_hour: cap.five_hour.clone(),
                    weekly: cap.weekly.clone(),
                    paused_until,
                    why,
                    abilities: cap.abilities.clone(),
                    abilities_text,
                }
            })
            .collect()
    }

    pub fn approval_views(&self, now: u64) -> Vec<ApprovalView> {
        self.autopilot
            .approvals
            .iter()
            .filter(|a| a.valid(now))
            .map(|a| ApprovalView {
                id: a.id,
                project: a.project.clone(),
                for_: a.for_.clone(),
                per_day: a.per_day,
                until: a.until,
                used_today: a.used_today(now),
                on: a.on.clone(),
            })
            .collect()
    }

    pub fn summary(&self, now: u64) -> Summary {
        let running = self.tasks.iter().filter(|t| t.budget.is_some() && t.status.holder().is_some()).count();
        let free = if self.autopilot.on {
            self.autopilot
                .machines
                .keys()
                .map(|m| match self.room(m, now) {
                    Room::Free(n) => n as usize,
                    _ => 0,
                })
                .sum()
        } else {
            0
        };
        Summary { on: self.autopilot.on, running, free }
    }
}

/// `2026-12-18T22:00:00.512+00:00` (or `Z`) to seconds since 1970.
pub fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' '])?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time_end = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (time, zone) = rest.split_at(time_end);
    let mut t = time.splitn(3, ':');
    let (h, min) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let sec = t.next().map(|s| s.split('.').next().unwrap_or("0").parse::<i64>().ok()).unwrap_or(Some(0))?;
    let offset = match zone.chars().next() {
        None | Some('Z' | 'z') => 0,
        Some(sign) => {
            let digits: String = zone[1..].chars().filter(|c| c.is_ascii_digit()).collect();
            let (oh, om) = (digits.get(..2)?.parse::<i64>().ok()?, digits.get(2..4).unwrap_or("00").parse::<i64>().ok()?);
            let o = oh * 3600 + om * 60;
            if sign == '-' {
                -o
            } else {
                o
            }
        }
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + min * 60 + sec - offset).ok()
}

/// `2027-01-05`: the end of that day (UTC), for an approval's `until`.
pub fn end_of_day(date: &str) -> Option<u64> {
    parse_time(&format!("{}T00:00:00Z", date.trim())).map(|t| t + DAY)
}

/// The UTC day of `secs`: `2027-01-05`.
pub fn date(secs: u64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    format!("{:04}-{month:02}-{day:02}", yoe + era * 400 + i64::from(month <= 2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Cleanup;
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
        ask(board, agent(session, project), machine, Op::Seen { state: state.into(), messages: state == "working" }, now);
    }

    fn change(board: &mut Board, by: Caller, machine: &str, id: u32, change: Change, now: u64) -> Outcome {
        ask(board, by, machine, Op::Change { id, change }, now)
    }

    #[test]
    fn times_parse() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-18T22:00:00.512345+00:00"), Some(1_797_631_200));
        assert_eq!(parse_time("2026-12-18T17:00:00-05:00"), Some(1_797_631_200));
        assert_eq!(parse_time("2026-12-19T03:30:00+05:30"), Some(1_797_631_200));
        assert_eq!(parse_time("soon"), None);
        assert_eq!(end_of_day("2027-01-05"), Some(1_799_107_200 + 86400));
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
        let broken = Op::Capacity {
            five_hour: None,
            weekly: None,
            error: "login expired".into(),
            limited_until: 0,
            projects: vec![],
            abilities: None,
        };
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
        let out = change(&mut board, agent("other", "etd"), "trigkey", id, Change::Deliver { note: "x".into() }, NOW + 10);
        assert!(matches!(out.reply, Reply::Error { .. }));
        assert_eq!(ask(&mut board, me.clone(), "trigkey", Op::Budget { calls: 40 }, NOW + 20).reply, Reply::Ok);
        let out = change(&mut board, me.clone(), "trigkey", id, Change::Deliver { note: "Fixed in abc123\nTests pass".into() }, NOW + 30);
        let push = &out.pushes[0];
        assert_eq!(
            (push.body.as_str(), push.task, push.category),
            (format!("#{id} delivered: Fixed in abc123").as_str(), Some(id), "review")
        );
        let Reply::Changed { task } = out.reply else { panic!() };
        assert_eq!(task.status.word(), "review");
        assert_eq!(task.budget.as_ref().unwrap().calls, 40);
        let Reply::Overview { review, autopilot, .. } = ask(&mut board, you(), "trigkey", Op::Overview, NOW + 40).reply else { panic!() };
        assert_eq!(review.len(), 1);
        assert_eq!(autopilot, Summary { on: true, running: 0, free: 1 }, "a delivery frees the slot");
        // Only the owner accepts or revises.
        let out = change(&mut board, me.clone(), "trigkey", id, Change::Accept, NOW + 50);
        assert!(matches!(out.reply, Reply::Error { .. }));
        // Revise while the agent is done at its prompt: wake it, with the text as a message.
        seen_in(&mut board, "trigkey", &format!("task-{id}"), "etd", "done", NOW + 55);
        let out = change(&mut board, you(), "trigkey", id, Change::Revise { text: "Also the Stop hook".into() }, NOW + 60);
        assert_eq!(out.action, Some(Action::Wake { machine: "trigkey".into(), session: format!("task-{id}") }));
        let Reply::Changed { task } = out.reply else { panic!() };
        assert_eq!(task.status, Status::Doing { by: Who::Agent(format!("trigkey/task-{id}")), since: NOW + 60 });
        assert_eq!(task.budget.as_ref().unwrap().calls, 0, "a revision gets a new budget");
        let last = board.messages.last().unwrap();
        assert_eq!((last.text.as_str(), last.task, last.from.clone()), ("Also the Stop hook", Some(id), Who::You));
        // Delivered again; its session ended: Revise starts it again with its Claude session.
        change(&mut board, me.clone(), "trigkey", id, Change::Deliver { note: "Both fixed".into() }, NOW + 70);
        seen_in(&mut board, "trigkey", &format!("task-{id}"), "etd", GONE, NOW + 75);
        let out = change(&mut board, you(), "trigkey", id, Change::Revise { text: "One more".into() }, NOW + 80);
        assert_eq!(
            out.action,
            Some(Action::Start { id, machine: "trigkey".into(), session: format!("task-{id}"), resume: format!("task-{id}-uuid") })
        );
        change(&mut board, me.clone(), "trigkey", id, Change::Deliver { note: "Done".into() }, NOW + 90);
        let out = change(&mut board, you(), "trigkey", id, Change::Accept, NOW + 100);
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
        change(&mut board, me, "trigkey", id, Change::Deliver { note: "on task-1".into() }, NOW + 1);
        let out = change(&mut board, you(), "trigkey", id, Change::Accept, NOW + 2);
        assert_eq!(
            out.action,
            Some(Action::Merge { id, machine: "trigkey".into(), project: "etd".into(), branch: "task-1".into(), at: NOW + 1 })
        );
        assert_eq!(board.tasks[0].status.word(), "review", "done after the merge");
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
        change(&mut board, you(), "trigkey", id, Change::Done { note: note() }, NOW + 40);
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
        };
        let Reply::Added { id: later } = ask(&mut board, you(), "trigkey", Op::Add { task }, NOW).reply else { panic!() };
        change(&mut board, you(), "trigkey", later, Change::Auto { on: true }, NOW);
        change(&mut board, agent("task-1", ""), "trigkey", id, Change::Claim, NOW);
        board.tasks[0].branch = "task-1".into();
        change(&mut board, agent("task-1", ""), "trigkey", id, Change::Deliver { note: "on task-1".into() }, NOW);
        let moves = [
            Change::Done { note: String::new() },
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
        change(&mut board, you(), "trigkey", id, Change::Done { note: String::new() }, NOW);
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
            change(&mut board, agent("task-1", ""), "laptop", id, Change::Deliver { note: "abc1234".into() }, NOW + 20);
            seen_in(&mut board, "laptop", "task-1", "", state, NOW + 30);
            let action = change(&mut board, you(), "trigkey", id, Change::Revise { text: "and the test".into() }, NOW + 100).action;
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
        assert!(
            matches!(&board.tasks[0].status, Status::Blocked { why } if why.contains("not seen for a day")),
            "{:?}",
            board.tasks[0].status
        );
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
        let Reply::Autopilot { next, next_why, machines, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW).reply else {
            panic!()
        };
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
        let Reply::Autopilot { next_why, machines, .. } = ask(&mut board, you(), "trigkey", Op::Autopilot, NOW + 60).reply else {
            panic!()
        };
        assert_eq!(next_why, "no machine with a Claude login has xcode");
        let mini = machines.iter().find(|m| m.machine == "mac-mini").unwrap();
        assert_eq!((mini.slots, mini.why.as_str()), (0, NO_LOGIN));
        assert!(mini.abilities_text.contains("xcode 26.6"), "{}", mini.abilities_text);

        // Once the Mac has a Claude login (even with less headroom than Linux), it takes the task.
        report_with(&mut board, "mac-mini", 60.0, vec!["et-ios"], mac.clone(), NOW + 120);
        let (starts, _) = board.dispatch(NOW + 120);
        assert_eq!(
            starts,
            vec![Action::Start {
                id: xcode_task,
                machine: "mac-mini".into(),
                session: format!("task-{xcode_task}"),
                resume: String::new()
            }]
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
        };
        assert!(matches!(ask(&mut board, you(), "trigkey", Op::Add { task: bad }, NOW).reply, Reply::Error { .. }));
        let norm = add_needs(&mut board, "Aliases", "et-ios", &["Darwin", "macos", "aarch64"]);
        let task = board.tasks.iter().find(|t| t.id == norm).unwrap();
        assert_eq!(task.needs, vec!["macos", "arm64"]);
    }

    #[test]
    fn json_matches_the_apps_protocol() {
        let review = Status::Review { by: Who::Agent("trigkey/task-3".into()), at: 5, delivery: "done".into() };
        assert_eq!(serde_json::to_string(&review).unwrap(), r#"{"state":"review","by":"trigkey/task-3","at":5,"delivery":"done"}"#);
        let change: Change = serde_json::from_str(r#"{"do":"revise","text":"more"}"#).unwrap();
        assert_eq!(change, Change::Revise { text: "more".into() });
        let op: Op = serde_json::from_str(r#"{"op":"allow","project":"et-ios","per_day":6,"until":1799280000}"#).unwrap();
        assert_eq!(op, Op::Allow { project: "et-ios".into(), for_: None, per_day: 6, until: Some(1_799_280_000), on: vec![] });
        assert_eq!(serde_json::from_str::<Op>(r#"{"op":"autopilot_set","on":true}"#).unwrap(), Op::AutopilotSet { on: true });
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
        };
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            r#"{"machine":"trigkey","slots":1,"running":[3],"five_hour":{"used":34.0,"resets":9}}"#
        );
        // An older Board file and an older etd's task still decode.
        let task: Task =
            serde_json::from_str(r#"{"id":1,"title":"t","for":"anyone","status":{"state":"open"},"by":"you","created":1,"updated":1}"#)
                .unwrap();
        assert!(!task.auto && task.budget.is_none() && task.needs.is_empty());
    }
}
