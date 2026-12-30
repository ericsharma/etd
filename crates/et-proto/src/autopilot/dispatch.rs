//! The dispatcher's choice (§3.3).
use std::collections::BTreeMap;

use super::eligible::{pct, Room};
use super::types::*;
use crate::board::{session_ok, Action, Board, Note, Status, Task, Who, AGENT_FRESH, GONE, WAKEABLE};

impl Board {
    /// The dispatcher (§3.3): tidies up Autopilot tasks whose session is
    /// gone, then claims the next eligible tasks for free slots, best machine
    /// first, and then those of the routines that are due. Returns what etd
    /// must end and start, and whether the Board changed. Does nothing while
    /// Autopilot is off, except tidying up.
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
            let Some(machine) = self.place(self.task(id).expect("listed"), &free, now) else { continue };
            starts.push(self.begin(id, &machine, &mut free, now));
            changed = true;
        }
        // What is still free is idle: for the routines (§3.8), each task added
        // only when it can start.
        let (due, passed) = self.due_routines(now);
        changed |= passed;
        for routine in due {
            let Some(task) = self.routine_task(routine, now) else { continue };
            let Some(machine) = self.place(&task, &free, now) else { continue };
            let id = task.id;
            self.routine_adds(routine, task, now);
            starts.push(self.begin(id, &machine, &mut free, now));
            changed = true;
        }
        (starts, changed)
    }

    /// How much of the 5-hour window `machine` has used, in percent.
    fn used(&self, machine: &str) -> f64 {
        self.autopilot.machines.get(machine).and_then(|c| c.five_hour.as_ref()).map_or(100.0, |w| w.used)
    }

    /// The best of the `free` machines (with their slots) for `task`: allowed,
    /// has the repository and the required abilities, then the most headroom.
    fn place(&self, task: &Task, free: &BTreeMap<String, u32>, now: u64) -> Option<String> {
        let fits = |m: &str| {
            // An approval's count may have run out in this round.
            self.allowed_on(task, m, now).is_some() && self.has_project(m, &task.project) && self.has_needs(m, &task.needs)
        };
        let best = free.iter().filter(|(m, n)| **n > 0 && fits(m)).min_by(|(a, _), (b, _)| self.used(a).total_cmp(&self.used(b)));
        best.map(|(m, _)| m.clone())
    }

    /// Claims task `id` for its agent on `machine` (`place`), in a slot of
    /// `free`: what etd starts.
    fn begin(&mut self, id: u32, machine: &str, free: &mut BTreeMap<String, u32>, now: u64) -> Action {
        let task = self.task(id).expect("placed");
        let approval = self.allowed_on(task, machine, now).flatten();
        let resume = task.resume_on(machine);
        let branch = if self.shared_repo(machine, &task.project, now) { format!("task-{id}") } else { String::new() };
        let used = self.used(machine);
        let session = format!("task-{id}");
        let agent = Who::Agent(format!("{machine}/{session}"));
        let why = match approval {
            None => "marked auto".to_string(),
            Some(a) => format!("standing approval {a}"),
        };
        let model = self.autopilot.model.clone();
        let task = self.task_mut(id).expect("placed");
        // Claimed for that agent until it reports (its first hook): then doing.
        task.status = Status::Starting { by: agent, since: now, with: vec![] };
        task.budget = Some(Budget { model: model.clone(), ..Budget::new(now) });
        task.resume = None;
        task.back = 0;
        task.branch = branch.clone();
        task.tree_on(machine);
        let place = if branch.is_empty() { String::new() } else { format!(", worktree branch {branch}") };
        let model = if model.is_empty() { String::new() } else { format!(", model {model}") };
        let text = format!("Autopilot started it on {machine} ({why}; 5h: {} used{model}{place})", pct(used));
        task.notes.push(Note::new(Who::You, now, text));
        task.updated = now;
        if let Some(a) = approval.and_then(|a| self.autopilot.approvals.iter_mut().find(|x| x.id == a)) {
            a.starts.retain(|t| now.saturating_sub(*t) < DAY);
            a.starts.push(now);
        }
        *free.get_mut(machine).expect("free") -= 1;
        Action::Start { id, machine: machine.to_string(), session, resume }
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
            let task = self.task_mut(*id).expect("listed");
            task.notes.push(Note::new(Who::You, now, format!("blocked: {why}")));
            task.status = Status::Blocked { why: why.to_string() };
            task.updated = now;
        }
        (ends, !stuck.is_empty())
    }
}
