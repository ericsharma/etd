//! What each request does (`Op`).
use std::collections::BTreeMap;

use super::types::*;
use super::{first_chars, list_ok, text_ok, Board};
use crate::autopilot::{Approval, Capacity, Window, EVERY_PROJECT};
use crate::evidence::Stages;

/// `reply`, with nothing for the owner's phones or for etd to do.
pub(crate) fn plain(reply: Reply, changed: bool) -> Outcome {
    Outcome { reply, pushes: vec![], changed, action: None }
}

/// A question's choices (Board #447), trimmed: each on one line, none twice.
fn choices_ok(choices: &[String]) -> Result<Vec<String>, String> {
    if choices.len() > MAX_CHOICES {
        return Err(format!("a question has at most {MAX_CHOICES} choices"));
    }
    let mut ok: Vec<String> = vec![];
    for choice in choices.iter().map(|c| c.trim()) {
        if choice.is_empty() || choice.contains('\n') || choice.chars().count() > MAX_CHOICE {
            return Err(format!("a choice is one line of at most {MAX_CHOICE} characters: \"{}\"", first_chars(choice.into(), 40)));
        }
        if ok.iter().any(|c| c == choice) {
            return Err(format!("the choice \"{choice}\" is there twice"));
        }
        ok.push(choice.to_string());
    }
    Ok(ok)
}

/// Several questions (Board #455), trimmed: each one line, with 1 to
/// `MAX_CHOICES` choices.
fn questions_ok(questions: &[Question]) -> Result<Vec<Question>, String> {
    if questions.len() > MAX_QUESTIONS {
        return Err(format!("a task asks at most {MAX_QUESTIONS} questions"));
    }
    let mut ok = vec![];
    for q in questions {
        let text = q.text.trim();
        if text.is_empty() || text.contains('\n') || text.chars().count() > MAX_QUESTION {
            return Err(format!("a question is one line of at most {MAX_QUESTION} characters: \"{}\"", first_chars(text.into(), 40)));
        }
        let choices = choices_ok(&q.choices)?;
        if choices.is_empty() {
            return Err(format!("\"{}\" has no --choice after it", first_chars(text.into(), 40)));
        }
        ok.push(Question { text: text.to_string(), choices });
    }
    Ok(ok)
}

/// `body` with the questions as its last lines, for an app that does not
/// know them (et-ios `BoardQuestion.text` takes them out again).
fn with_questions(body: &str, questions: &[Question]) -> String {
    if questions.is_empty() {
        return body.to_string();
    }
    let mut lines = vec!["Questions:".to_string()];
    for (n, q) in questions.iter().enumerate() {
        lines.push(format!("{}. {}", n + 1, q.text));
        lines.extend(q.choices.iter().map(|c| format!("   - {c}")));
    }
    match body.trim() {
        "" => lines.join("\n"),
        body => format!("{body}\n\n{}", lines.join("\n")),
    }
}

/// `body` with the choices or the questions of its task as its last lines:
/// once, when it has them already.
pub(super) fn with_answers(body: &str, choices: &[String], questions: &[Question]) -> String {
    let with = |body: &str| with_questions(&with_choices(body, choices), questions);
    let (body, lines) = (body.trim(), with(""));
    with(body.strip_suffix(&lines).unwrap_or(body).trim_end())
}

/// `body` with the choices as its last lines, for an app that does not know
/// them (et-ios `BoardQuestion.text` takes them out again).
fn with_choices(body: &str, choices: &[String]) -> String {
    if choices.is_empty() {
        return body.to_string();
    }
    let lines: Vec<String> = std::iter::once("Choices:".to_string()).chain(choices.iter().map(|c| format!("- {c}"))).collect();
    match body.trim() {
        "" => lines.join("\n"),
        body => format!("{body}\n\n{}", lines.join("\n")),
    }
}

fn owner_only(me: &Who, does: &str) -> Result<(), String> {
    match *me == Who::You {
        true => Ok(()),
        false => Err(format!("only the owner {does}")),
    }
}

impl Board {
    pub(crate) fn op(&mut self, me: &Who, caller: &Caller, machine: &str, op: Op, now: u64) -> Result<Outcome, String> {
        let read = |reply| Ok(plain(reply, false));
        match op {
            Op::Overview => read(self.overview(me, caller, now)),
            Op::List { all, for_, project } => read(Reply::Tasks { tasks: self.list(me, caller, all, (for_, project), now)? }),
            Op::Show { id } => {
                let task = self.task(id)?.clone();
                let messages = self.messages.iter().filter(|m| m.task == Some(id)).cloned().collect();
                read(Reply::Task { task, messages, children: self.child_views(id) })
            }
            Op::Add { task } => self.add(me, caller, task, now),
            Op::Change { id, mut change } => {
                // Where the commit is: the machine that sent it, whatever it says.
                if let Change::Deliver { delivery: Some(d), .. } | Change::Done { delivery: Some(d), .. } = &mut change {
                    d.machine = machine.to_string();
                }
                self.change(me, id, change, now)
            }
            Op::Edit { id, edit } => self.edit(me, id, edit, now),
            Op::Tell { to, task, text, wake } => self.tell(me, (to, task, text, wake), now),
            Op::Start { id, on, with } => self.start(me, machine, (id, on, with), now),
            Op::AgentStart { prompt, project, on } => self.start_child(me, caller, machine, (prompt, project, on), now),
            Op::AgentWait { id } => self.wait_child(me, id, now),
            Op::Inbox { peek } => Ok(self.inbox(me, peek, now)),
            Op::Seen { state, about, messages } => self.seen(me, state, about, messages, now),
            Op::Opened { sessions } => {
                owner_only(me, "says what they have opened")?;
                self.opened(sessions, now)
            }
            Op::Read { projects } => {
                owner_only(me, "says what they have read")?;
                self.read(projects, now)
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
                    routines: self.routine_views(now),
                    next,
                    next_why,
                    model: self.autopilot.model.clone(),
                })
            }
            Op::AutopilotLimits { machine: name, five_hour, weekly } => {
                owner_only(me, "sets a machine's Autopilot usage limits")?;
                if !session_ok(&name) {
                    return Err(format!("{name}: not a machine name"));
                }
                let ceilings = crate::autopilot::Ceilings { five_hour, weekly };
                if !ceilings.valid() {
                    return Err("a usage limit is 1 to 100 percent".into());
                }
                if ceilings == crate::autopilot::Ceilings::default() {
                    self.autopilot.ceilings.remove(&name);
                } else {
                    self.autopilot.ceilings.insert(name, ceilings);
                }
                let mut out = self.op(me, caller, machine, Op::Autopilot, now)?;
                out.changed = true;
                Ok(out)
            }
            Op::AutopilotModel { model } => {
                owner_only(me, "chooses the model of Autopilot's agents")?;
                let model = model.trim();
                if !crate::autopilot::model_ok(model) {
                    let max = crate::autopilot::MAX_MODEL;
                    return Err(format!("{model:?}: not a model (letters, digits and -._:/[], at most {max})"));
                }
                self.autopilot.model = model.to_string();
                let mut out = self.op(me, caller, machine, Op::Autopilot, now)?;
                out.changed = true;
                Ok(out)
            }
            Op::AutopilotSet { on } => {
                owner_only(me, "turns Autopilot on or off")?;
                self.autopilot.on = on;
                let mut out = self.op(me, caller, machine, Op::Autopilot, now)?;
                out.changed = true;
                Ok(out)
            }
            Op::Slots { machine: name, slots } => {
                owner_only(me, "sets a machine's Autopilot slots")?;
                if !session_ok(&name) {
                    return Err(format!("{name}: not a machine name"));
                }
                if slots > crate::autopilot::MAX_SLOTS {
                    return Err(format!("at most {} slots on a machine", crate::autopilot::MAX_SLOTS));
                }
                if slots == crate::autopilot::SLOTS {
                    self.autopilot.slots.remove(&name);
                } else {
                    self.autopilot.slots.insert(name, slots);
                }
                let mut out = self.op(me, caller, machine, Op::Autopilot, now)?;
                out.changed = true;
                Ok(out)
            }
            Op::Allow { project, for_, per_day, until, on } => self.allow(me, (project, for_, per_day, until, on), now),
            Op::Revoke { id } => self.revoke(me, id),
            Op::RoutineAdd { routine } => {
                owner_only(me, "adds a routine (a message from an agent is not approval)")?;
                self.routine_add(routine, now)
            }
            Op::RoutineSet { id, on } => {
                owner_only(me, "turns a routine on or off")?;
                self.routine_set(id, on, now)?;
                let mut out = self.op(me, caller, machine, Op::Autopilot, now)?;
                out.changed = true;
                Ok(out)
            }
            Op::RoutineRemove { id } => {
                owner_only(me, "removes a routine")?;
                self.routine_remove(id)
            }
            Op::Capacity { five_hour, weekly, error, limited_until, projects, abilities } => {
                if *me != Who::You && limited_until <= now {
                    return Err("an agent reports only a usage limit it hit; etd reports the usage".into());
                }
                self.capacity(machine, Capacity { five_hour, weekly, error, at: now, limited_until, projects, abilities });
                Ok(plain(Reply::Ok, true))
            }
            Op::Budget { calls } => self.budget(me, calls),
            Op::Confirm { .. } => Err("only the app confirms a change: Confirm on your phone".into()),
            Op::Pending { id } => read(self.pending(id)?),
            Op::Changes { id, since } => self.changes(id, since),
            Op::Shot { id, hash } => self.shot(id, &hash, now),
        }
    }

    /// `shot` (Board #449): which of task `id`'s pictures etd reads from the
    /// Board's files. Kept until `SHOTS_KEPT` after the task closed.
    fn shot(&self, id: u32, hash: &str, now: u64) -> Result<Outcome, String> {
        let task = self.task(id)?;
        let shot = task.delivery.iter().flat_map(|d| &d.shots).find(|s| s.hash == hash);
        let shot = shot.ok_or_else(|| format!("#{id}'s delivery has no such picture"))?;
        if let Status::Done { at } | Status::Dropped { at } = task.status {
            if now.saturating_sub(at) > crate::evidence::SHOTS_KEPT {
                return Err(format!("the pictures of #{id} were deleted {} days after it closed", crate::evidence::SHOTS_KEPT / 86400));
            }
        }
        let action = Action::Shot { hash: shot.hash.clone(), kind: shot.kind.clone() };
        Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: false, action: Some(action) })
    }

    /// `changes` (et-ios PLAN-review §3.3): where task `id`'s branch is, for
    /// etd to look there. An agent has it only until the task closes: then,
    /// and for work that went to main, the commit accepted or delivered.
    fn changes(&self, id: u32, since: String) -> Result<Outcome, String> {
        let task = self.task(id)?;
        tip_ok(&since)?;
        let (by, delivered) = match &task.status {
            Status::Review { by, tip, .. } => (Some(by), tip.clone()),
            status => (status.holder(), String::new()),
        };
        let with_branch = by.and_then(Who::agent_parts).filter(|_| !task.branch.is_empty());
        let said = task.delivery.as_ref();
        let accepted = task.accepted.as_ref().map(|a| a.tip.clone()).filter(|t| !t.is_empty());
        let commit = accepted.or(said.map(|d| d.source.clone())).unwrap_or_default();
        let (machine, commit, delivered) = match (with_branch, said) {
            (Some((machine, _)), _) => (machine, String::new(), delivered),
            (None, Some(said)) if !commit.is_empty() && !said.machine.is_empty() => (said.machine.as_str(), commit, said.source.clone()),
            _ if task.branch.is_empty() => {
                return Err(format!("#{id} has no branch: its work goes to main, and no delivery names its commit"));
            }
            _ => return Err(format!("#{id} is {}: no agent has its branch now", task.status.word())),
        };
        let known = crate::review::Changes {
            id,
            machine: machine.to_string(),
            project: task.project.clone(),
            branch: task.branch.clone(),
            delivered,
            reviewed: task.reviewed.clone(),
            delivery: task.delivery.clone(),
            stages: Some(Stages { accepted: task.accepted.clone(), ..Default::default() }),
            ..Default::default()
        };
        let action = Action::Changes { known: Box::new(known), commit, since };
        Ok(Outcome { reply: Reply::Ok, pushes: vec![], changed: false, action: Some(action) })
    }

    /// The whole Board at a glance, for `me`.
    fn overview(&self, me: &Who, caller: &Caller, now: u64) -> Reply {
        let for_you: Vec<Task> = self.sorted(|t| t.for_ == Who::You && !t.status.closed() && t.waits_until().is_none(), me);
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
        let open = self.tasks.iter().filter(|t| !t.status.closed() && t.waits_until().is_none()).count();
        let mut later: Vec<Task> = self.tasks.iter().filter(|t| t.waits_until().is_some()).cloned().collect();
        later.sort_by_key(|t| (t.later, t.id));
        let unread = self.messages.iter().filter(|m| m.to == *me && m.read.is_none()).count();
        let review = self.sorted(|t| matches!(t.status, Status::Review { .. }) && !t.parent_waits(), me);
        let autopilot = self.summary(now);
        let confirms = if *me == Who::You { self.confirm_views() } else { vec![] };
        let locks = self.lock_views(now);
        let opened = (*me == Who::You).then(|| self.opened.clone());
        let read = (*me == Who::You).then(|| self.read.clone());
        Reply::Overview { me: me.clone(), for_you, mine, agents, open, unread, review, later, autopilot, confirms, locks, opened, read }
    }

    /// The newest time of any device counts. One ahead of this clock is now:
    /// words that come later are new. A name that is none is left out, and
    /// does not stop the others.
    fn opened(&mut self, sessions: BTreeMap<String, u64>, now: u64) -> Result<Outcome, String> {
        if sessions.len() > MAX_LIST {
            return Err(format!("sessions has {} entries; {MAX_LIST} is the most", sessions.len()));
        }
        let mut changed = false;
        for (name, at) in sessions {
            let at = at.min(now);
            let known = name.split_once('/').is_some_and(|(machine, session)| session_ok(machine) && session_ok(session));
            if known && now - at < super::OPENED_KEEP && self.opened.get(&name).is_none_or(|before| *before < at) {
                self.opened.insert(name, at);
                changed = true;
            }
        }
        Ok(plain(Reply::Ok, changed))
    }

    /// As `opened`, by project (Board #351): the newest time of any device
    /// counts, and one ahead of the Board's clock is its now. A name that no
    /// task could have is left out, and does not stop the others.
    fn read(&mut self, projects: BTreeMap<String, u64>, now: u64) -> Result<Outcome, String> {
        if projects.len() > MAX_LIST {
            return Err(format!("projects has {} entries; {MAX_LIST} is the most", projects.len()));
        }
        let mut changed = false;
        for (project, at) in projects {
            let at = at.min(now);
            if project_ok(&project) && now - at < super::READ_KEEP && self.read.get(&project).is_none_or(|before| *before < at) {
                self.read.insert(project, at);
                changed = true;
            }
        }
        Ok(plain(Reply::Ok, changed))
    }

    /// The tasks for `for_` or of `project`; neither: those that matter to `me`.
    fn list(
        &self,
        me: &Who,
        caller: &Caller,
        all: bool,
        (for_, project): (Option<Who>, Option<String>),
        now: u64,
    ) -> Result<Vec<Task>, String> {
        if for_.is_none() && project.is_none() {
            return Ok(self.default_list(me, caller.project(), all));
        }
        let for_ = for_.map(|w| self.resolve(w, me, now)).transpose()?;
        let keep = |t: &Task| {
            (all || (!t.status.closed() && t.waits_until().is_none()))
                && for_.as_ref().is_none_or(|w| t.for_ == *w)
                && project.as_ref().is_none_or(|p| t.project == *p)
        };
        Ok(self.sorted(keep, me))
    }

    fn add(&mut self, me: &Who, caller: &Caller, new: NewTask, now: u64) -> Result<Outcome, String> {
        list_ok("after", &new.after)?;
        let choices = choices_ok(&new.choices)?;
        let questions = questions_ok(&new.questions)?;
        if !choices.is_empty() && !questions.is_empty() {
            return Err("a task has choices or questions, not both: put the choices under a --question".into());
        }
        let NewTask { title, body, project, refs, needs, .. } = new;
        let body = with_answers(&body, &choices, &questions);
        let said = TaskEdit { title: Some(title), body: Some(body), project, refs: Some(refs), needs: Some(needs) }.checked()?;
        let (title, body) = (said.title.unwrap_or_default(), said.body.unwrap_or_default());
        let for_ = match new.for_ {
            Some(w) => self.resolve(w, me, now)?,
            None if *me == Who::You => Who::You,
            None => Who::Anyone,
        };
        if (!choices.is_empty() || !questions.is_empty()) && for_ != Who::You {
            return Err("choices are for a question to the owner: add it --for you".into());
        }
        for id in &new.after {
            self.task(*id)?;
        }
        if *me != Who::You && !new.anyway {
            let alike = self.alike(&title, &body, now);
            if !alike.is_empty() {
                return Err(crate::alike::refusal(&alike));
            }
        }
        self.next_task += 1;
        let id = self.next_task;
        let mut pushes = vec![];
        if for_ == Who::You && *me != Who::You {
            pushes.push(Push::new(me, format!("#{id} for you: {title}"), Some(id)));
        }
        self.tasks.push(Task {
            body,
            project: said.project.unwrap_or_else(|| caller.project().to_string()),
            after: new.after,
            refs: said.refs.unwrap_or_default(),
            needs: said.needs.unwrap_or_default(),
            shell: self.shell.clone(),
            choices,
            questions,
            ..Task::new(id, title, for_, me.clone(), now)
        });
        Ok(Outcome { reply: Reply::Added { id }, pushes, changed: true, action: None })
    }

    fn tell(&mut self, me: &Who, (to, task, text, wake): (Who, Option<u32>, String, bool), now: u64) -> Result<Outcome, String> {
        text_ok("the message", &text, MAX_TEXT)?;
        if wake {
            owner_only(me, "wakes an agent")?;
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
        let id =
            self.message(Message { id: 0, from: me.clone(), to: to.clone(), task, text, at: now, read: None, shell: self.shell.clone() });
        let (action, wake) = if wake { self.wake_plan(&to) } else { (None, String::new()) };
        Ok(Outcome { reply: Reply::Told { id, to, wake }, pushes, changed: true, action })
    }

    /// The owner starts an agent for task `id`, which does `with` after it.
    fn start(&mut self, me: &Who, machine: &str, (id, on, with): (u32, String, Vec<u32>), now: u64) -> Result<Outcome, String> {
        owner_only(me, "starts an agent")?;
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
        let lead = self.task_mut(id)?;
        // Its prompt has only the revision, not the tasks after it.
        let resume = if with.is_empty() { lead.resume_on(&machine) } else { String::new() };
        let waited = matches!(lead.status, Status::Waiting { .. }).then(|| std::mem::replace(&mut lead.status, Status::Open));
        let claimed = self.change(&agent, id, Change::Claim, now);
        if let (Err(_), Some(status)) = (&claimed, waited) {
            self.task_mut(id)?.status = status;
        }
        let mut out = claimed?;
        let order: Vec<u32> = std::iter::once(id).chain(with.iter().copied()).collect();
        if let Err(e) = self.claim_after(&agent, &order, now) {
            self.tasks = before.expect("kept for a list");
            return Err(e);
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
        let lead = self.task_mut(id)?;
        lead.status = Status::Starting { by: agent, since: now, with: with.clone() };
        lead.tree_on(&machine);
        let also = if with.is_empty() { String::new() } else { format!(", then {}", ids_text(&with)) };
        lead.notes.push(Note::new(Who::You, now, format!("started on {machine} ({session}){also}")));
        out.pushes.clear();
        out.reply = Reply::Started { id, machine: machine.clone(), session: session.clone(), with };
        out.action = Some(Action::Start { id, machine, session, resume });
        Ok(out)
    }

    /// Claims the tasks of `order` after the first for `agent`, which does
    /// them in that order. On an error some can be claimed already.
    fn claim_after(&mut self, agent: &Who, order: &[u32], now: u64) -> Result<(), String> {
        let place = agent.agent_parts().map(|(machine, session)| format!("{machine} ({session})")).unwrap_or_default();
        for (i, id) in order.iter().enumerate().skip(1) {
            self.change_after(agent, *id, Change::Claim, &order[..i], now)?;
            let task = self.task_mut(*id)?;
            // Its first request makes them all `doing`.
            task.status = Status::Starting { by: agent.clone(), since: now, with: vec![] };
            task.notes.push(Note::new(Who::You, now, format!("started on {place}, after #{}", order[0])));
        }
        Ok(())
    }

    /// The unread messages for `me`, read now unless `peek`.
    fn inbox(&mut self, me: &Who, peek: bool, now: u64) -> Outcome {
        let mut messages = vec![];
        for m in self.messages.iter_mut().filter(|m| m.to == *me && m.read.is_none()) {
            messages.push(m.clone());
            if !peek {
                m.read = Some(now);
            }
        }
        let changed = !peek && !messages.is_empty();
        plain(Reply::Inbox { messages }, changed)
    }

    /// A hook reports the state of its agent, and takes its messages if it can show them.
    fn seen(&mut self, me: &Who, state: String, about: String, messages: bool, now: u64) -> Result<Outcome, String> {
        let Who::Agent(name) = me else {
            return Err("only an agent reports its state".into());
        };
        // At once: a wait it left behind must not take an answer.
        let over = state == GONE && self.parent_ended(|by| by == me, now);
        if state == GONE && self.tasks.iter().any(|t| matches!(&t.status, Status::Starting { by, .. } if by == me)) {
            // An earlier session by this name ended; the new one starts.
            return Ok(plain(Reply::Ok, over));
        }
        if let Some(agent) = self.agents.get_mut(name) {
            // Working, and it takes its messages: `UserPromptSubmit`,
            // a typed prompt. Without them: a stop that etd blocked.
            if state == "working" && messages {
                agent.prompted = now;
            }
            (agent.state, agent.about) = (state, first_chars(about, MAX_ABOUT));
        }
        // `apply` sees what is new of the agent itself.
        if !messages {
            return Ok(plain(Reply::Ok, over));
        }
        let mut out = self.inbox(me, false, now);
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

    /// A standing approval.
    fn allow(
        &mut self,
        me: &Who,
        (project, for_, per_day, until, on): (String, Option<Who>, u32, Option<u64>, Vec<String>),
        now: u64,
    ) -> Result<Outcome, String> {
        owner_only(me, "makes a standing approval (a message from an agent is not approval)")?;
        let project = project.trim().to_string();
        if project.is_empty() {
            return Err("which project? (a repository folder name, or * for every project)".into());
        }
        if project != EVERY_PROJECT && !project_ok(&project) {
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
        self.autopilot.approvals.push(Approval { id, project, for_: None, per_day, until, created: now, starts: vec![], on });
        Ok(plain(Reply::Added { id }, true))
    }

    fn revoke(&mut self, me: &Who, id: u32) -> Result<Outcome, String> {
        owner_only(me, "ends a standing approval")?;
        let before = self.autopilot.approvals.len();
        self.autopilot.approvals.retain(|a| a.id != id);
        if self.autopilot.approvals.len() == before {
            return Err(format!("no standing approval {id}"));
        }
        Ok(plain(Reply::Ok, true))
    }

    /// How many tool calls the agent `me` has made for its Autopilot task.
    fn budget(&mut self, me: &Who, calls: u32) -> Result<Outcome, String> {
        let task = self
            .tasks
            .iter_mut()
            .find(|t| t.budget.is_some() && matches!(&t.status, Status::Doing { by, .. } if by == me))
            .ok_or("no Autopilot task is yours")?;
        let before = task.budget.as_mut().map(|budget| std::mem::replace(&mut budget.calls, calls));
        Ok(plain(Reply::Ok, before != Some(calls)))
    }

    /// What `machine` reports: its usage, repositories and abilities; or the
    /// usage limit that an agent hit there.
    fn capacity(&mut self, machine: &str, report: Capacity) {
        let now = report.at;
        let cap = self.autopilot.machines.entry(machine.to_string()).or_default();
        if report.limited_until > now {
            // From an agent's session: only the limit, the usage and
            // abilities stay. It ends no pause early, and makes none
            // without an end (Board #236).
            cap.limited_until = report.limited_until.max(cap.limited_until).min(now.saturating_add(LIMIT_MAX));
            return;
        }
        let window = |w: Option<Window>| w.map(|w| Window { used: w.used.max(0.0), ..w });
        *cap = Capacity {
            five_hour: window(report.five_hour),
            weekly: window(report.weekly),
            error: first_chars(report.error, MAX_REF),
            at: now,
            limited_until: if cap.limited_until > now { cap.limited_until } else { 0 },
            projects: report.projects.into_iter().filter(|p| p.len() <= MAX_NAME).take(MAX_REPOS).collect(),
            abilities: report.abilities.or_else(|| cap.abilities.take()),
        };
    }
}
