//! What each request does (`Op`).
use super::types::*;
use super::{first_chars, list_ok, text_ok, Board};
use crate::abilities;
use crate::autopilot::{Capacity, Window};

impl Board {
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
}
