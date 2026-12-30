//! Which tasks may run, and where: approvals, usage, slots, repositories.
use super::types::*;
use crate::board::{Board, Status, Task, Who};

/// Why a machine starts nothing now, or how many it may start.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Room {
    Free(u32),
    Full,
    Paused { until: u64, why: String },
    No(String),
}

pub(super) fn pct(used: f64) -> String {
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

    pub(super) fn slots(&self, machine: &str) -> u32 {
        self.autopilot.slots.get(machine).copied().unwrap_or(SLOTS)
    }

    pub(super) fn ceilings(&self, machine: &str) -> Ceilings {
        self.autopilot.ceilings.get(machine).copied().unwrap_or_default()
    }

    /// The owner typed a prompt on `machine` in the last `OWNER_QUIET`.
    fn owner_typing(&self, machine: &str, now: u64) -> bool {
        self.agents.values().any(|a| {
            a.machine == machine && a.prompted > 0 && now.saturating_sub(a.prompted) < OWNER_QUIET && self.autopilot_task(&a.name).is_none()
        })
    }

    pub(super) fn room(&self, machine: &str, now: u64) -> Room {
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
        let ceilings = self.ceilings(machine);
        if live(week) && week.used >= f64::from(ceilings.weekly) {
            return Room::Paused { until: week.resets.unwrap_or(0), why: format!("weekly window {} used", pct(week.used)) };
        }
        if live(five) && five.used >= f64::from(ceilings.five_hour) {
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
    pub(super) fn allowed(&self, task: &Task, now: u64) -> Vec<Option<u32>> {
        if task.auto {
            return vec![None];
        }
        let approvals = &self.autopilot.approvals;
        let named = approvals.iter().any(|a| a.names(task, now));
        approvals.iter().filter(|a| a.matches(task, named, now)).map(|a| Some(a.id)).collect()
    }

    /// The first of them that lets `task` run on `machine`.
    pub(super) fn allowed_on(&self, task: &Task, machine: &str, now: u64) -> Option<Option<u32>> {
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
    pub(super) fn has_project(&self, machine: &str, project: &str) -> bool {
        project.is_empty()
            || match self.autopilot.machines.get(machine).map(|c| &c.projects) {
                Some(projects) if !projects.is_empty() => projects.iter().any(|p| p == project),
                _ => self.agents.values().any(|a| a.machine == machine && a.project == project),
            }
    }

    /// `machine` has every ability `needs` asks for. Empty `needs`: any machine
    /// (including older etds that have not sent abilities).
    pub(super) fn has_needs(&self, machine: &str, needs: &[String]) -> bool {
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
    /// a slot). One just started has not reported yet: its task counts.
    pub(super) fn shared_repo(&self, machine: &str, project: &str, now: u64) -> bool {
        let there = |t: &Task| {
            let holder = t.status.holder().filter(|_| t.project == project);
            holder.and_then(Who::agent_parts).is_some_and(|(m, _)| m == machine)
                && holder.is_some_and(|by| self.agents.get(&by.to_string()).is_none_or(|a| a.live(now)) || t.status.word() == "starting")
        };
        !project.is_empty()
            && (self.agents.values().any(|a| a.machine == machine && a.project == project && a.live(now)) || self.tasks.iter().any(there))
    }
}
