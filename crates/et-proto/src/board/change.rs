//! What each change does to a task (`Change`).
use super::types::*;
use super::{short_ok, text_ok, Board};
use crate::autopilot::Budget;
use crate::children::review_push;

impl Board {
    pub(crate) fn change(&mut self, me: &Who, id: u32, change: Change, now: u64) -> Result<Outcome, String> {
        self.change_after(me, id, change, &[], now)
    }

    /// `change`, by an agent that does the tasks `before` first: `id` may
    /// come after them.
    pub(super) fn change_after(&mut self, me: &Who, id: u32, change: Change, before: &[u32], now: u64) -> Result<Outcome, String> {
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
}
