//! What a task says, after it was added (`Op::Edit`, Board #319): its title,
//! body, project, refs and needs. What the owner said stays the owner's: an
//! agent edits only a task it added itself, and a shell waits for the app's
//! Confirm (`Board::needs_confirm`).
use super::ops::with_answers;
use super::types::*;
use super::{list_ok, text_ok, Board};
use crate::abilities;

impl TaskEdit {
    /// The rules of a new task and of an edit: each text and list that is
    /// there, trimmed, with the needs as Autopilot knows them.
    pub(crate) fn checked(mut self) -> Result<TaskEdit, String> {
        if let Some(title) = &mut self.title {
            text_ok("the title", title, MAX_TITLE)?;
            *title = title.trim().to_string();
        }
        if let Some(project) = self.project.as_deref().filter(|p| !project_ok(p)) {
            return Err(format!("{project}: a project is the name of a folder in the home directory, not a path"));
        }
        if let Some(body) = &mut self.body {
            if body.chars().count() > MAX_TEXT {
                return Err(format!("the body is longer than {MAX_TEXT} characters"));
            }
            *body = body.trim().to_string();
        }
        if let Some(refs) = &self.refs {
            list_ok("refs", refs)?;
            if refs.iter().any(|r| r.chars().count() > MAX_REF) {
                return Err(format!("a ref is longer than {MAX_REF} characters"));
            }
        }
        if let Some(needs) = &mut self.needs {
            list_ok("needs", needs)?;
            let mut known = vec![];
            for need in needs.iter() {
                let need = abilities::normalize_need(need)?;
                if !known.contains(&need) {
                    known.push(need);
                }
            }
            *needs = known;
        }
        Ok(self)
    }

    /// What it sets, a line each: for the owner's Confirm.
    pub(crate) fn text(&self) -> String {
        let or_none = |text: String| if text.trim().is_empty() { "none".to_string() } else { text };
        let list = |list: &Vec<String>| or_none(list.join(", "));
        let lines = [
            ("title", self.title.clone()),
            ("project", self.project.clone().map(or_none)),
            ("needs", self.needs.as_ref().map(list)),
            ("refs", self.refs.as_ref().map(list)),
            ("body", self.body.clone().map(or_none)),
        ];
        let lines: Vec<String> = lines.into_iter().filter_map(|(name, text)| Some(format!("{name}: {}", text?))).collect();
        lines.join("\n")
    }

    /// Makes it of `task`: what changed, in words, with the title and the
    /// project it had.
    fn make(self, task: &mut Task) -> Vec<String> {
        let mut made = vec![];
        if let Some(title) = self.title.filter(|t| *t != task.title) {
            made.push(format!("title (was \"{}\")", std::mem::replace(&mut task.title, title)));
        }
        if let Some(project) = self.project.filter(|p| *p != task.project) {
            let was = std::mem::replace(&mut task.project, project);
            made.push(format!("project (was {})", if was.is_empty() { "none" } else { &was }));
        }
        let mut set = |name: &str, changed: bool| made.extend(changed.then(|| name.to_string()));
        if let Some(needs) = self.needs {
            set("needs", needs != task.needs);
            task.needs = needs;
        }
        if let Some(refs) = self.refs {
            set("refs", refs != task.refs);
            task.refs = refs;
        }
        if let Some(body) = self.body {
            set("body", body != task.body);
            task.body = body;
        }
        made
    }
}

impl Board {
    pub(super) fn edit(&mut self, me: &Who, id: u32, edit: TaskEdit, now: u64) -> Result<Outcome, String> {
        let task = self.task(id)?;
        may_edit(task, me, &edit)?;
        // The answers of a question stay in its text (Board #480).
        let body = edit.body.map(|body| with_answers(&body, &task.choices, &task.questions));
        let edit = TaskEdit { body, ..edit }.checked()?;
        let shell = self.shell.clone();
        let task = self.task_mut(id)?;
        let made = edit.make(task);
        if made.is_empty() {
            return Ok(Outcome { reply: Reply::Changed { task: task.clone() }, pushes: vec![], changed: false, action: None });
        }
        let made = made.join(", ");
        task.notes.push(Note { by: me.clone(), at: now, text: format!("edited: {made}"), shell: shell.clone() });
        task.updated = now;
        task.back = 0;
        let task = task.clone();
        // The agent at work on it has read what it said before.
        if let Some(to) = task.status.holder().filter(|by| *by != me && **by != Who::You).cloned() {
            let text = format!("#{id} was edited: {made}. `etd task show {id}` has what it says now.");
            self.message(Message { id: 0, from: me.clone(), to, task: Some(id), text, at: now, read: None, shell });
        }
        Ok(Outcome { reply: Reply::Changed { task }, pushes: vec![], changed: true, action: None })
    }
}

/// Whether `me` may edit `task` as it stands.
fn may_edit(task: &Task, me: &Who, edit: &TaskEdit) -> Result<(), String> {
    let id = task.id;
    if *edit == TaskEdit::default() {
        return Err(format!("what to change of #{id}? (title, body, project, refs or needs)"));
    }
    if task.status.closed() {
        return Err(format!("#{id} is {}; reopen it first", task.status.word()));
    }
    // Its branch and its checkouts are in the repository of that name.
    let there = !task.branch.is_empty() || !task.trees.is_empty() || !matches!(task.status, Status::Open | Status::Blocked { .. });
    if there && edit.project.as_ref().is_some_and(|p| *p != task.project) {
        return Err(format!("#{id} was started in ~/{}: its project stays (drop it, and add one for the other project)", task.project));
    }
    if *me == Who::You {
        return Ok(());
    }
    if task.by != *me {
        return Err(format!("#{id} was added by {}: only they or the owner edit it (`etd task note {id} -m \"…\"` adds to it)", task.by));
    }
    // The owner's yes was for what it said then.
    if task.auto {
        return Err(format!("the owner marked #{id} auto as it is: only the owner edits it now"));
    }
    match &task.status {
        Status::Review { .. } => Err(format!("#{id} waits for the owner's review (Accept or Revise)")),
        Status::Waiting { machine, .. } => Err(format!("#{id} starts when {machine} is back: only the owner edits it now")),
        status => match status.holder() {
            Some(by) if by != me => Err(format!("#{id} is being done by {by}: only the owner edits it now (`etd tell {by} \"…\"`)")),
            _ => Ok(()),
        },
    }
}
