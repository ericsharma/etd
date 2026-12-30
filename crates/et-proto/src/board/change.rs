//! What each change does to a task (`Change`).
use super::types::*;
use super::{short_ok, text_ok, Board};
use crate::autopilot::Budget;
use crate::children::review_push;
use crate::evidence::{Accepted, Delivery};

impl Board {
    pub(crate) fn change(&mut self, me: &Who, id: u32, change: Change, now: u64) -> Result<Outcome, String> {
        self.change_after(me, id, change, &[], now)
    }

    /// `change`, by an agent that does the tasks `before` first: `id` may
    /// come after them.
    pub(super) fn change_after(&mut self, me: &Who, id: u32, change: Change, before: &[u32], now: u64) -> Result<Outcome, String> {
        let at = self.task_at(id)?;
        let task = &self.tasks[at];
        let to = match &change {
            Change::Give { to } => Some(self.resolve(to.clone(), me, now)?),
            _ => None,
        };
        may_change(task, me, &change)?;
        let change = as_a_child(task, me, change)?;
        let around = self.around(task, me, to, before, now);
        let started_on = self.started_on(task);
        let shell = self.shell.clone();

        let task = &mut self.tasks[at];
        let was_closed = task.status.closed();
        let mut making = Making { task, me, now, around, shell: &shell, pushes: vec![], action: None, message: None, wake: false };
        making.make(change)?;
        let Making { task, pushes, mut action, message, wake, .. } = making;
        if task.status.closed() {
            if !was_closed {
                closed(task, &started_on, now);
            }
            if task.child_of(me) {
                if let Some(parent) = task.parent.as_mut() {
                    parent.told = true;
                }
            }
        }
        // Accepted is what the owner did with this end of the task, no other.
        if !matches!(task.status, Status::Done { .. }) {
            task.accepted = None;
        }
        // An Accept of a branch changes the task only once the merge ends: a
        // branch that moved after the owner looked leaves it as it was.
        if !matches!(action, Some(Action::Merge { .. })) {
            task.updated = now;
        }
        // A date counts while the task is blocked for it; any change ends
        // its place on top (Board #450).
        if !matches!(task.status, Status::Blocked { .. }) {
            task.later = 0;
        }
        task.back = 0;
        let task = task.clone();
        if let Some((to, text)) = message {
            if wake && action.is_none() {
                action = self.wake_plan(&to).0;
            }
            self.message(Message { id: 0, from: me.clone(), to, task: Some(task.id), text, at: now, read: None, shell });
        }
        Ok(Outcome { reply: Reply::Changed { task }, pushes, changed: true, action })
    }

    /// The owner's Accept of a branch, once origin's main has it at `tip`:
    /// done, and on record as accepted (a `done` alone is not).
    pub fn accept_merged(&mut self, by: crate::board::Caller, machine: &str, id: u32, (note, tip): (String, String), now: u64) -> Outcome {
        let mut out = self.apply(Ask { by, op: Op::Change { id, change: Change::Done { note, delivery: None } } }, machine, now);
        if let (Reply::Changed { task: answer }, Ok(task)) = (&mut out.reply, self.task_mut(id)) {
            task.accepted = Some(Accepted { at: now, tip });
            *answer = task.clone();
        }
        out
    }

    fn around(&self, task: &Task, me: &Who, to: Option<Who>, before: &[u32], now: u64) -> Around {
        let open = |a: &u32| self.tasks.iter().any(|t| t.id == *a && !matches!(t.status, Status::Done { .. }));
        let unfinished = task.after.iter().copied().filter(|a| !before.contains(a) && open(a)).collect();
        let reviewer = match &task.status {
            Status::Review { by, .. } => {
                let agent = self.agents.get(&by.to_string());
                let session = agent.map(|a| a.claude_session.clone()).filter(|s| !s.is_empty());
                let kept = || task.budget.as_ref().map(|b| b.claude_session.clone()).unwrap_or_default();
                Some(Reviewer {
                    by: by.clone(),
                    state: agent.map(|a| a.state.clone()).unwrap_or_default(),
                    claude_session: session.unwrap_or_else(kept),
                })
            }
            _ => None,
        };
        // Another agent's claim lapses when its session ended, or when nobody
        // has seen it for a day (an agent just started by Start is unknown at
        // first: its claim counts from then). The owner's claim never does.
        let lapsed = match &task.status {
            // Not reported yet: an agent by that name is an earlier session.
            Status::Starting { by, since, .. } if by != me => now.saturating_sub(*since) >= AGENT_FRESH,
            Status::Doing { by: by @ Who::Agent(name), since } if by != me => match self.agents.get(name) {
                Some(a) => a.state == GONE || now.saturating_sub(a.seen) >= AGENT_FRESH,
                None => now.saturating_sub(*since) >= AGENT_FRESH,
            },
            _ => false,
        };
        let held = task.status.holder().filter(|by| *by != me && !lapsed && *me != Who::You).cloned();
        let my_session = self.agents.get(&me.to_string()).map(|a| a.claude_session.clone()).unwrap_or_default();
        Around { unfinished, to, reviewer, my_session, lapsed, held }
    }

    /// The machines where an agent of `task` ran: where a task started before
    /// `trees` was kept has its worktree.
    fn started_on(&self, task: &Task) -> Vec<String> {
        let session = format!("task-{}", task.id);
        let by = match &task.status {
            Status::Review { by, .. } => Some(by),
            status => status.holder(),
        };
        let agents = self.agents.keys().cloned().chain(by.map(Who::to_string));
        agents.filter_map(|name| name.split_once('/').filter(|(_, s)| *s == session).map(|(m, _)| m.to_string())).collect()
    }
}

/// Whether `me` may ask for `change` at all, in the state `task` is in.
fn may_change(task: &Task, me: &Who, change: &Change) -> Result<(), String> {
    if *me == Who::You {
        return Ok(());
    }
    let id = task.id;
    if matches!(change, Change::Accept { .. } | Change::Revise { .. } | Change::Auto { .. } | Change::Priority { .. }) {
        return Err("only the owner accepts, revises, or marks a task auto or priority (a message from an agent is not approval)".into());
    }
    match &task.status {
        // A delivery is the owner's to judge: `done` here would skip the review
        // and the merge, and free the tasks after it.
        // A child agent's is its parent's to take.
        Status::Review { .. } if change.moves() => {
            let takes = task.child_of(me) && matches!(change, Change::Done { .. } | Change::Drop { .. });
            match &task.parent {
                _ if takes => Ok(()),
                Some(p) if !p.ended => Err(format!("#{id} waits for its parent {}", p.by)),
                _ => Err(format!("#{id} waits for the owner's review (Accept or Revise)")),
            }
        }
        Status::Waiting { machine, .. } if change.moves() || *change == Change::Claim => {
            Err(format!("#{id} starts when {machine} is back: only the owner can cancel that or choose another machine"))
        }
        _ => Ok(()),
    }
}

/// A child agent ends with an answer or a reason, whatever verb it uses: a
/// closed task would tell nobody.
fn as_a_child(task: &Task, me: &Who, change: Change) -> Result<Change, String> {
    if task.parent.is_none() || task.status.holder() != Some(me) {
        return Ok(change);
    }
    let id = task.id;
    match change {
        Change::Done { note, delivery } => Ok(Change::Deliver { note, tip: String::new(), delivery }),
        Change::Drop { note } => Ok(Change::Block { why: note }),
        Change::Give { .. } | Change::Reopen => Err(format!("you are the child agent of #{id}: end it with `etd task deliver {id} -m \"<your answer>\"` or `etd task block {id} -m \"<why>\"`")),
        change => Ok(change),
    }
}

/// `task` was closed just now: its branch is to be removed.
fn closed(task: &mut Task, started_on: &[String], now: u64) {
    if task.trees.is_empty() {
        started_on.iter().for_each(|machine| task.tree_on(machine));
    }
    task.trees.iter_mut().for_each(|t| (t.tried, t.off) = (None, false));
    if task.trees.is_empty() && !task.branch.is_empty() {
        let text = format!("the branch {} may be left: etd does not know on which machine", task.branch);
        task.notes.push(Note::new(Who::You, now, text));
    }
}

/// What a change needs of the Board beside its task.
struct Around {
    /// The tasks it comes after that are not done.
    unfinished: Vec<u32>,
    /// `Give`: the full name.
    to: Option<Who>,
    reviewer: Option<Reviewer>,
    /// The asker's Claude session.
    my_session: String,
    /// Another agent has the task, and its claim holds no more.
    lapsed: bool,
    /// One agent at a time: while its claim holds, only that agent or the
    /// owner takes the task from it (done, drop, block, reopen, give), or
    /// the Board could start a second agent on it, or free the tasks after
    /// it too early.
    held: Option<Who>,
}

/// The agent that delivered the task, and how to reach it again (`Revise`).
struct Reviewer {
    by: Who,
    state: String,
    claude_session: String,
}

/// One change of `task` by `me`, and what it asks for besides.
struct Making<'a> {
    task: &'a mut Task,
    me: &'a Who,
    now: u64,
    around: Around,
    /// `Board::shell`.
    shell: &'a str,
    pushes: Vec<Push>,
    action: Option<Action>,
    /// For the agent that delivered, or that asked (Board #447).
    message: Option<(Who, String)>,
    /// The message wakes its agent, as the owner's Reply does.
    wake: bool,
}

impl Making<'_> {
    fn make(&mut self, change: Change) -> Result<(), String> {
        let id = self.task.id;
        match change {
            Change::Claim => self.claim()?,
            Change::Done { note, delivery } => {
                short_ok("the note", &note)?;
                delivery.as_ref().map_or(Ok(()), |d| d.check())?;
                // A question takes one answer, and none once its agent dropped it.
                match (&self.task.status, self.task.choices.is_empty()) {
                    (Status::Done { .. }, false) => return Err(format!("#{id} is answered already")),
                    (Status::Done { .. }, true) => return Err(format!("#{id} is already done")),
                    (Status::Dropped { .. }, false) => return Err(format!("#{id} was dropped: nobody waits for its answer")),
                    _ => {}
                }
                self.not_held("finish")?;
                self.note(&note);
                // The owner's answer goes to the agent that asked, as a Reply does.
                if let (Who::You, Some(agent)) = (self.me, self.task.asker()) {
                    if !note.trim().is_empty() {
                        (self.message, self.wake) = (Some((agent.clone(), note.trim().to_string())), true);
                    }
                }
                // The owner who closes a delivery keeps what its agent said of
                // it, and so does the parent that takes its child's (#475).
                let takes = *self.me == Who::You || matches!(self.task.status, Status::Review { .. });
                if delivery.is_some() || !takes {
                    self.says(delivery);
                }
                self.task.status = Status::Done { at: self.now };
                if self.task.by == Who::You || self.task.for_ == Who::You {
                    let tail = if note.trim().is_empty() { String::new() } else { format!(" ({})", note.trim()) };
                    self.push(format!("Done #{id}: {}{tail}", self.task.title));
                }
            }
            Change::Block { why } => {
                text_ok("the reason", &why, MAX_TEXT)?;
                self.not_held("block")?;
                self.not_closed()?;
                self.note(&format!("blocked: {}", why.trim()));
                self.task.status = Status::Blocked { why: why.trim().to_string() };
                self.task.later = 0;
            }
            Change::Later { why, until } => self.later(&why, until)?,
            Change::Reopen => {
                if self.task.status == Status::Open {
                    return Err(format!("#{id} is already open"));
                }
                self.not_held("reopen")?;
                self.task.status = Status::Open;
            }
            Change::Drop { note } => {
                short_ok("the note", &note)?;
                if matches!(self.task.status, Status::Dropped { .. }) {
                    return Err(format!("#{id} is already dropped"));
                }
                self.not_held("drop")?;
                self.note(&note);
                self.task.status = Status::Dropped { at: self.now };
            }
            Change::Give { .. } => {
                self.not_held("give")?;
                let to = self.around.to.take().expect("resolved before");
                self.note(&format!("given to {to}"));
                if self.task.status.holder().is_some() || matches!(self.task.status, Status::Waiting { .. }) {
                    self.task.status = Status::Open;
                }
                if to == Who::You {
                    self.push(format!("#{id} for you: {}", self.task.title));
                }
                self.task.for_ = to;
            }
            Change::Note { text } => {
                text_ok("the note", &text, MAX_TEXT)?;
                self.note(&text);
                if self.task.for_ == Who::You {
                    self.push(format!("#{id}: {}", text.trim()));
                }
            }
            Change::Deliver { note, tip, delivery } => self.deliver(&note, tip, delivery)?,
            Change::Accept { tip } => self.accept(tip)?,
            Change::Revise { text, tip } => self.revise(&text, tip)?,
            Change::Auto { on } => self.task.auto = on,
            Change::Priority { on } => self.task.priority = on,
        }
        Ok(())
    }

    fn note(&mut self, text: &str) {
        if !text.trim().is_empty() {
            let (by, text) = (self.me.clone(), text.trim().to_string());
            self.task.notes.push(Note { by, at: self.now, text, shell: self.shell.to_string() });
        }
    }

    /// What the asker says of the work, in place of what was said before: an
    /// earlier round's commit and checks are not this one's.
    fn says(&mut self, delivery: Option<Box<Delivery>>) {
        self.task.delivery = delivery.map(|d| Delivery { by: self.me.to_string(), at: self.now, ..d.kept() });
    }

    /// A push for the owner, unless it is the owner who asks.
    fn push(&mut self, body: String) {
        if *self.me != Who::You {
            self.pushes.push(Push::new(self.me, body, Some(self.task.id)));
        }
    }

    fn not_held(&self, verb: &str) -> Result<(), String> {
        let id = self.task.id;
        match &self.around.held {
            Some(by) => Err(format!("#{id} is being done by {by}: only it or the owner can {verb} it (`etd tell {by} \"…\"`)")),
            None => Ok(()),
        }
    }

    /// Blocked until `until`, then open again by itself (Board #450). An
    /// agent sets a date only on a task it holds: never on one the owner
    /// blocked, which only the owner reopens.
    fn later(&mut self, why: &str, until: u64) -> Result<(), String> {
        let id = self.task.id;
        short_ok("the reason", why)?;
        if until <= self.now {
            return Err(format!("{} is past: give a later time, or block #{id} without a date", crate::time::utc(until)));
        }
        if until > self.now + MAX_LATER {
            return Err(format!("{} is more than 5 years away", crate::time::date(until)));
        }
        if *self.me != Who::You && self.task.status.holder() != Some(self.me) {
            return Err(format!("an agent sets a date only on a task it holds: #{id} is {}", self.task.status.word()));
        }
        self.not_closed()?;
        // It would come back open, with no review: the work done again.
        if matches!(self.task.status, Status::Review { .. }) {
            return Err(format!("#{id} waits for your review: Accept or Revise it (a date would take it out of review)"));
        }
        let why = match why.trim() {
            "" => "later".to_string(),
            why => why.to_string(),
        };
        self.note(&format!("later, until {}: {why}", crate::time::utc(until)));
        self.task.status = Status::Blocked { why };
        self.task.later = until;
        Ok(())
    }

    fn not_closed(&self) -> Result<(), String> {
        match self.task.status.closed() {
            true => Err(format!("#{} is {}; reopen it first", self.task.id, self.task.status.word())),
            false => Ok(()),
        }
    }

    fn claim(&mut self) -> Result<(), String> {
        self.not_closed()?;
        let (id, me, lapsed) = (self.task.id, self.me, self.around.lapsed);
        match &self.task.status {
            Status::Starting { by, since, .. } if by != me && !lapsed => {
                return Err(format!("#{id} is starting for {by} (since {since})"));
            }
            Status::Doing { by, since } if by != me && !lapsed => {
                return Err(format!("#{id} is being done by {by} (since {since})"));
            }
            Status::Review { .. } if *me != Who::You => return Err(format!("#{id} waits for the owner's review (Accept or Revise)")),
            _ => {}
        }
        if matches!(self.task.for_, Who::Agent(_)) && self.task.for_ != *me && *me != Who::You {
            return Err(format!("#{id} is for {}; ask them, or `give` it first", self.task.for_));
        }
        if !self.around.unfinished.is_empty() {
            let list: Vec<String> = self.around.unfinished.iter().map(|a| format!("#{a}")).collect();
            return Err(format!("#{id} comes after {}, not done yet", list.join(", ")));
        }
        if let (true, Some(by)) = (lapsed, self.task.status.holder()) {
            let text = format!("taken over from {by} (its session ended, or it was not seen for a day)");
            self.note(&text);
        }
        self.task.status = Status::Doing { by: me.clone(), since: self.now };
        self.task.resume = None;
        Ok(())
    }

    fn deliver(&mut self, text: &str, tip: String, delivery: Option<Box<Delivery>>) -> Result<(), String> {
        let (id, me) = (self.task.id, self.me);
        text_ok("the delivery (what changed, the commit, how it was checked)", text, MAX_TEXT)?;
        tip_ok(&tip)?;
        delivery.as_ref().map_or(Ok(()), |d| d.check())?;
        match &self.task.status {
            Status::Doing { by, .. } if by == me || *me == Who::You => {}
            Status::Doing { by, .. } => return Err(format!("#{id} is being done by {by}, not you")),
            other => return Err(format!("#{id} is {}; claim it first", other.word())),
        }
        let text = text.trim().to_string();
        self.note(&format!("delivered: {text}"));
        self.says(delivery);
        // A child's goes to its parent (`Board::children`), else to the owner.
        if !self.task.parent_waits() {
            self.pushes.push(review_push(id, me, &text));
            if let Some(parent) = self.task.parent.as_mut() {
                parent.told = true;
            }
        }
        self.task.status = Status::Review { by: me.clone(), at: self.now, delivery: text, tip };
        let my_session = std::mem::take(&mut self.around.my_session);
        if let Some(budget) = self.task.budget.as_mut().filter(|_| !my_session.is_empty()) {
            budget.claude_session = my_session;
        }
        Ok(())
    }

    fn accept(&mut self, tip: String) -> Result<(), String> {
        let task = &*self.task;
        let id = task.id;
        let Status::Review { by, at, tip: delivered, .. } = &task.status else {
            return Err(format!("#{id} is {}, not waiting for review", task.status.word()));
        };
        tip_ok(&tip)?;
        if task.branch.is_empty() {
            let source = task.delivery.as_ref().map(|d| d.source.clone()).unwrap_or_default();
            let tip = [tip, delivered.clone(), source].into_iter().find(|t| !t.is_empty()).unwrap_or_default();
            self.note("accepted");
            self.task.status = Status::Done { at: self.now };
            self.task.accepted = Some(Accepted { at: self.now, tip });
        } else {
            // Done once the branch is merged (etd, Action::Merge).
            let machine = by.agent_parts().map(|(m, _)| m.to_string()).ok_or("the delivery has no agent to merge from")?;
            let (project, branch, at) = (task.project.clone(), task.branch.clone(), *at);
            self.action = Some(Action::Merge { id, machine, project, branch, at, tip });
        }
        Ok(())
    }

    fn revise(&mut self, text: &str, tip: String) -> Result<(), String> {
        let (id, now) = (self.task.id, self.now);
        text_ok("the revision", text, MAX_TEXT)?;
        tip_ok(&tip)?;
        let Some(Reviewer { mut by, state, claude_session }) = self.around.reviewer.take() else {
            return Err(format!("#{id} is {}, not waiting for review", self.task.status.word()));
        };
        self.note(&format!("revise: {}", text.trim()));
        // What the owner looked at, else what was delivered; neither known:
        // the earlier review stays the one to compare with.
        let delivered = match &self.task.status {
            Status::Review { tip, .. } => tip.clone(),
            _ => String::new(),
        };
        if let Some(tip) = [tip, delivered].into_iter().find(|t| !t.is_empty()) {
            self.task.reviewed = tip;
        }
        self.task.status = Status::Doing { by: by.clone(), since: now };
        if let Some(budget) = self.task.budget.as_mut() {
            *budget = Budget { calls: 0, started: now, ..budget.clone() };
        }
        if let Some((machine, session)) = by.agent_parts().filter(|(m, s)| session_ok(m) && session_ok(s)) {
            let outside = session == outside_name(&claude_session);
            let (machine, session) = (machine.to_string(), if outside { format!("task-{id}") } else { session.to_string() });
            self.action = match state.as_str() {
                s if WAKEABLE.contains(&s) && !outside => Some(Action::Wake { machine, session }),
                // Its session ended (Autopilot ends it after a delivery): again, with its context.
                GONE | "" => {
                    let resume = if session_ok(&claude_session) { claude_session } else { String::new() };
                    by = Who::Agent(format!("{machine}/{session}"));
                    self.task.status = Status::Starting { by: by.clone(), since: now, with: vec![] };
                    Some(Action::Start { id, machine, session, resume })
                }
                // Working, at a prompt, or not in manymux: it reads the
                // message at its next stop or prompt.
                _ => None,
            };
        }
        // The owner delivered it: the note says it, and no agent reads it.
        self.message = (by != Who::You).then(|| (by, text.trim().to_string()));
        Ok(())
    }
}
