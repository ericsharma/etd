//! Routines (PLAN-autopilot §3.8, Board #320): tasks that come again, such as
//! a nightly test sweep. A routine only adds its task; there is no second
//! scheduler. `Board::dispatch` looks at the routines last, when a machine
//! has a free slot that no other task takes: the slot of an idle login, or
//! the one more that opens when quota is about to be lost (`LOSE_IT_SECS`).
//! The task is then like any other: it needs a standing approval of its
//! project, and counts there; a routine is none.
use serde::{Deserialize, Serialize};

use crate::board::{plain, project_ok, Board, Note, Outcome, Reply, Task, TaskEdit, Who, MAX_APPROVALS};
use crate::cron::Cron;

/// What the owner asks for (`Op::RoutineAdd`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRoutine {
    /// When, as cron has it, in UTC (`cron.rs`).
    pub every: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
}

impl NewRoutine {
    fn said(self) -> TaskEdit {
        TaskEdit { title: Some(self.title), body: Some(self.body), project: Some(self.project), needs: Some(self.needs), refs: None }
    }

    /// All that the agents of its tasks will read, for the owner's Confirm.
    pub(crate) fn text(&self) -> String {
        let body = Some(self.body.clone()).filter(|body| !body.trim().is_empty());
        let needs = Some(self.needs.clone()).filter(|needs| !needs.is_empty());
        TaskEdit { title: Some(self.title.clone()), body, needs, ..Default::default() }.text()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Routine {
    pub id: u32,
    pub every: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    /// The owner turned it off: it adds nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub off: bool,
    pub created: u64,
    /// Its next time. One that has passed: it waits for a free slot.
    pub due: u64,
    /// The last task it added, and when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<u64>,
}

/// A routine in `Reply::Autopilot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineView {
    pub id: u32,
    pub every: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    pub on: bool,
    /// Its next time (Unix seconds); one that has passed: it is due, and `why`
    /// says what it waits for.
    pub due: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<u64>,
    /// Why it adds nothing now, or at its next time; or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// The next time of `every` after `now`; never, if it cannot be read (a newer
/// etd wrote it).
fn next(every: &str, now: u64) -> u64 {
    every.parse::<Cron>().ok().and_then(|cron| cron.next(now)).unwrap_or(u64::MAX)
}

impl Routine {
    /// The task it adds, under number `id`: the owner's word, who confirmed
    /// the routine.
    fn task(&self, id: u32, now: u64) -> Task {
        Task {
            body: self.body.clone(),
            project: self.project.clone(),
            needs: self.needs.clone(),
            notes: vec![Note::new(Who::You, now, format!("added by routine {} ({} UTC)", self.id, self.every))],
            ..Task::new(id, self.title.clone(), Who::Anyone, Who::You, now)
        }
    }
}

impl Board {
    pub(crate) fn routine_add(&mut self, new: NewRoutine, now: u64) -> Result<Outcome, String> {
        let every = new.every.split_whitespace().collect::<Vec<_>>().join(" ");
        let due = every.parse::<Cron>()?.next(now).ok_or("that day never comes")?;
        let said = new.said().checked()?;
        let (title, project) = (said.title.unwrap_or_default(), said.project.unwrap_or_default().trim().to_string());
        // A standing approval has a project, so its task needs one.
        if project.is_empty() || !project_ok(&project) {
            return Err("which project? (--project <repository folder name>)".into());
        }
        let routines = &mut self.autopilot.routines;
        if let Some(same) = routines.iter().find(|r| r.title == title && r.project == project) {
            return Err(format!("routine {} does that already ({})", same.id, same.every));
        }
        if routines.len() >= MAX_APPROVALS {
            return Err(format!("there are {MAX_APPROVALS} routines; remove one first (`etd autopilot routine <id> remove`)"));
        }
        self.autopilot.next_routine += 1;
        let id = self.autopilot.next_routine;
        let (body, needs) = (said.body.unwrap_or_default(), said.needs.unwrap_or_default());
        routines.push(Routine { id, every, title, body, project, needs, off: false, created: now, due, task: None, last: None });
        Ok(plain(Reply::Added { id }, true))
    }

    /// On again: from its next time, not for those it missed.
    pub(crate) fn routine_set(&mut self, id: u32, on: bool, now: u64) -> Result<(), String> {
        let routine = self.autopilot.routines.iter_mut().find(|r| r.id == id).ok_or_else(|| format!("no routine {id}"))?;
        if on && routine.off {
            routine.due = next(&routine.every, now);
        }
        routine.off = !on;
        Ok(())
    }

    /// The task it added last stays.
    pub(crate) fn routine_remove(&mut self, id: u32) -> Result<Outcome, String> {
        let before = self.autopilot.routines.len();
        self.autopilot.routines.retain(|r| r.id != id);
        match self.autopilot.routines.len() == before {
            true => Err(format!("no routine {id}")),
            false => Ok(plain(Reply::Ok, true)),
        }
    }

    /// Its last task, while that is not closed: one at a time.
    fn pending_task(&self, routine: &Routine) -> Option<&Task> {
        self.tasks.iter().find(|t| Some(t.id) == routine.task && !t.status.closed())
    }

    /// The routines whose time has come, the one that waits longest first. One
    /// whose last task is not closed lets this time pass. True if any did.
    pub(super) fn due_routines(&mut self, now: u64) -> (Vec<u32>, bool) {
        let mut passed = false;
        let mut due = vec![];
        for at in 0..self.autopilot.routines.len() {
            let routine = &self.autopilot.routines[at];
            if routine.off || routine.due > now {
                continue;
            }
            if self.pending_task(routine).is_some() {
                self.autopilot.routines[at].due = next(&self.autopilot.routines[at].every, now);
                passed = true;
            } else {
                due.push((routine.due, routine.id));
            }
        }
        due.sort();
        (due.into_iter().map(|(_, id)| id).collect(), passed)
    }

    /// The task that routine `id` would add now.
    pub(super) fn routine_task(&self, id: u32, now: u64) -> Option<Task> {
        self.autopilot.routines.iter().find(|r| r.id == id).map(|r| r.task(self.next_task + 1, now))
    }

    /// Adds it, and sets the routine to its next time: the times it missed
    /// while it waited are this one.
    pub(super) fn routine_adds(&mut self, id: u32, task: Task, now: u64) {
        if let Some(routine) = self.autopilot.routines.iter_mut().find(|r| r.id == id) {
            (routine.task, routine.last, routine.due) = (Some(task.id), Some(now), next(&routine.every, now));
        }
        self.next_task = task.id;
        self.tasks.push(task);
    }

    pub fn routine_views(&self, now: u64) -> Vec<RoutineView> {
        let view = |r: &Routine| RoutineView {
            id: r.id,
            every: r.every.clone(),
            title: r.title.clone(),
            body: r.body.clone(),
            project: r.project.clone(),
            needs: r.needs.clone(),
            on: !r.off,
            due: r.due,
            task: r.task,
            last: r.last,
            why: if r.off { String::new() } else { self.routine_waits(r, now) },
        };
        self.autopilot.routines.iter().map(view).collect()
    }

    fn routine_waits(&self, routine: &Routine, now: u64) -> String {
        if let Some(task) = self.pending_task(routine) {
            return format!("#{} is {}: no other until it is closed", task.id, task.status.word());
        }
        // An approval can end before its next time, or have starts again then.
        let (at, when) = if routine.due > now { (routine.due, "then") } else { (now, "now") };
        let task = routine.task(self.next_task + 1, at);
        if self.allowed(&task, at).is_empty() {
            return format!("no standing approval lets a task of {} start {when}", routine.project);
        }
        if let Some(why) = self.unfit_reason(&task, at) {
            return why;
        }
        match routine.due > now {
            true => String::new(),
            false if !self.autopilot.on => "due; Autopilot is off".into(),
            false => "due; waits for a machine with a free slot".into(),
        }
    }
}
