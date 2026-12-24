//! Owner-only Board changes from a shell wait for the app (Board #41,
//! et-ios docs/PLAN-autopilot.md §4.1). A shell outside Claude Code is the
//! owner, but an agent can unset `CLAUDECODE` and be that shell too, and
//! agents run as the owner's user, so no file can tell them apart. So an
//! owner-only change from a shell (the local socket, or another machine) is
//! kept as pending and pushed to the phone with Confirm and Deny; only the
//! app (a device over iroh) answers. Deny, or no answer in 10 minutes:
//! nothing happens.
use serde::{Deserialize, Serialize};

use crate::board::{Ask, Board, Caller, Change, Op, Outcome, Push, Reply, Status, Who};

/// How long a pending change waits for the app's answer.
pub const CONFIRM_WAIT: u64 = 10 * 60;
/// An answered (or expired) one stays this long, for the shell that asked
/// (`Op::Pending`).
pub const CONFIRM_KEEP: u64 = 10 * 60;
/// The push category: the app shows Confirm and Deny.
pub const CONFIRM_CATEGORY: &str = "confirm";

/// A shell's owner-only change, waiting for the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Confirm {
    pub id: u32,
    /// What it does, for the push: `Confirm: <what>?`.
    pub what: String,
    pub ask: Ask,
    /// The machine it came from (the asker's machine for `start`).
    pub machine: String,
    pub asked: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Answer>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
pub enum Answer {
    /// Confirmed: the change was made; `reply` is its answer.
    Done {
        reply: Box<Reply>,
        at: u64,
    },
    Denied {
        at: u64,
    },
    /// No answer in `CONFIRM_WAIT`.
    Expired {
        at: u64,
    },
}

/// A pending change in the overview, for the app (a push can be missed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmView {
    pub id: u32,
    pub what: String,
    pub asked: u64,
}

/// What etd sends on to the Board's machine: the ask, and `app` when the
/// owner asked from the app (a device) through a machine that does not keep
/// the Board. Only a machine's etd sets it; the Board's machine trusts it
/// from a machine, never from the local socket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Routed {
    #[serde(flatten)]
    pub ask: Ask,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app: bool,
}

impl Op {
    /// Changes only the owner makes; from a shell they wait for the app.
    pub fn owner_only(&self) -> bool {
        match self {
            Op::AutopilotSet { .. } | Op::Allow { .. } | Op::Revoke { .. } | Op::Start { .. } | Op::ReposFix { .. } => true,
            Op::Tell { wake, .. } => *wake,
            Op::Change { change, .. } => {
                matches!(change, Change::Accept | Change::Revise { .. } | Change::Auto { .. } | Change::Priority { .. })
            }
            _ => false,
        }
    }

    /// The task it is about.
    fn task(&self) -> Option<u32> {
        match self {
            Op::Start { id, .. } | Op::Change { id, .. } => Some(*id),
            Op::Tell { task, .. } => *task,
            _ => None,
        }
    }
}

pub(crate) fn short(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

impl Board {
    /// `#<id> <title>`, or `#<id>` for a task not on the Board.
    fn named(&self, id: u32) -> String {
        match self.tasks.iter().find(|t| t.id == id) {
            Some(t) => format!("#{id} {}", short(&t.title, 60)),
            None => format!("#{id}"),
        }
    }

    /// Waits for the owner's Confirm when it comes from a shell: an owner-only
    /// change, or one that takes a delivered task out of review. A claim does
    /// too: after it, `done` would skip the review (Board #147).
    pub fn needs_confirm(&self, op: &Op) -> bool {
        op.owner_only()
            || matches!(op, Op::Change { id, change }
                if (change.moves() || *change == Change::Claim) && self.tasks.iter().any(|t| t.id == *id && matches!(t.status, Status::Review { .. })))
    }

    /// What an op that waits for Confirm does, in words.
    pub fn what(&self, op: &Op, machine: &str) -> String {
        let on_off = |on: bool| if on { "on" } else { "off" };
        match op {
            Op::AutopilotSet { on } => format!("Autopilot {}", on_off(*on)),
            Op::Allow { project, for_, per_day, until, on } => {
                let mut s = format!("let Autopilot run {project} tasks, {per_day} a day");
                if let Some(who) = for_ {
                    s += &format!(", for {who}");
                }
                if until.is_some() {
                    s += ", until a set day";
                }
                if !on.is_empty() {
                    s += &format!(", on {}", on.join(", "));
                }
                s
            }
            Op::Revoke { id } => match self.autopilot.approvals.iter().find(|a| a.id == *id) {
                Some(a) => format!("end standing approval {id} ({})", a.project),
                None => format!("end standing approval {id}"),
            },
            Op::Start { id, on, with } => {
                let on = if on.trim().is_empty() { machine } else { on.trim() };
                let then = if with.is_empty() { String::new() } else { format!(", then {}", crate::board::ids_text(with)) };
                format!("start an agent on {}{then} on {on}", self.named(*id))
            }
            Op::ReposFix { repo, machine } => format!("start an agent on {machine} that brings {repo} there level with origin"),
            Op::Tell { to, text, .. } => format!("wake {to} with: {}", short(text, 80)),
            Op::Change { id, change } => match change {
                Change::Accept => format!("accept {} (merges its branch)", self.named(*id)),
                Change::Revise { text } => format!("revise {}: {}", self.named(*id), short(text, 80)),
                Change::Auto { on } => format!("Auto {} for {}", on_off(*on), self.named(*id)),
                Change::Priority { on } => format!("priority {} for {}", on_off(*on), self.named(*id)),
                Change::Done { .. } => format!("mark {} done without your review", self.named(*id)),
                Change::Drop { .. } => format!("drop {} without your review", self.named(*id)),
                Change::Block { why } => format!("block {}: {}", self.named(*id), short(why, 80)),
                Change::Reopen => format!("reopen {} without your review", self.named(*id)),
                Change::Give { to } => format!("give {} to {to}", self.named(*id)),
                Change::Claim => format!("claim {} for you without your review", self.named(*id)),
                other => format!("{other:?} {}", self.named(*id)),
            },
            other => format!("{other:?}"),
        }
    }

    /// A shell's owner-only change: kept as pending, pushed to the phone.
    pub fn hold(&mut self, ask: Ask, machine: &str, now: u64) -> Outcome {
        self.prune_confirms(now);
        self.next_confirm += 1;
        let id = self.next_confirm;
        let what = format!("{} (from a shell on {machine})", self.what(&ask.op, machine));
        let push =
            Push { from: Who::You, body: format!("Confirm: {what}?"), task: ask.op.task(), category: CONFIRM_CATEGORY, confirm: Some(id) };
        self.confirms.push(Confirm { id, what: what.clone(), ask, machine: machine.to_string(), asked: now, answer: None });
        Outcome { reply: Reply::Pending { id, what }, pushes: vec![push], changed: true, action: None }
    }

    /// The app's answer to pending change `id`. Confirm: the ask to make
    /// now, and its machine (then `answered`). Deny: none.
    pub fn answer(&mut self, id: u32, yes: bool, now: u64) -> Result<Option<(Ask, String)>, String> {
        self.prune_confirms(now);
        let Some(c) = self.confirms.iter_mut().find(|c| c.id == id && c.answer.is_none()) else {
            return Err(format!("no change {id} waits for confirmation (answered already, or older than 10 minutes)"));
        };
        if !yes {
            c.answer = Some(Answer::Denied { at: now });
            return Ok(None);
        }
        // Done at once, so a second Confirm cannot make it twice.
        c.answer = Some(Answer::Done { reply: Box::new(Reply::Ok), at: now });
        Ok(Some((c.ask.clone(), c.machine.clone())))
    }

    /// The answer of a confirmed change, for the shell that waits.
    pub fn answered(&mut self, id: u32, reply: Reply, now: u64) {
        if let Some(c) = self.confirms.iter_mut().find(|c| c.id == id) {
            c.answer = Some(Answer::Done { reply: Box::new(reply), at: now });
        }
    }

    /// `Op::Pending`: still waiting, or what came of it.
    pub(crate) fn pending(&self, id: u32) -> Result<Reply, String> {
        let c = self.confirms.iter().find(|c| c.id == id).ok_or_else(|| format!("no pending change {id}"))?;
        match &c.answer {
            None => Ok(Reply::Pending { id, what: c.what.clone() }),
            Some(Answer::Done { reply, .. }) => Ok((**reply).clone()),
            Some(Answer::Denied { .. }) => Err(format!("denied on the phone: nothing changed ({})", c.what)),
            Some(Answer::Expired { .. }) => Err(format!("not confirmed in 10 minutes: nothing changed ({})", c.what)),
        }
    }

    pub(crate) fn confirm_views(&self) -> Vec<ConfirmView> {
        self.confirms
            .iter()
            .filter(|c| c.answer.is_none())
            .map(|c| ConfirmView { id: c.id, what: c.what.clone(), asked: c.asked })
            .collect()
    }

    /// Unanswered after `CONFIRM_WAIT`: expired. Answered: gone after
    /// `CONFIRM_KEEP`. True if anything changed.
    pub(crate) fn prune_confirms(&mut self, now: u64) -> bool {
        let before = self.confirms.clone();
        for c in self.confirms.iter_mut().filter(|c| c.answer.is_none() && now >= c.asked + CONFIRM_WAIT) {
            c.answer = Some(Answer::Expired { at: now });
        }
        self.confirms.retain(|c| match &c.answer {
            Some(Answer::Done { at, .. } | Answer::Denied { at } | Answer::Expired { at }) => now < at + CONFIRM_KEEP,
            None => true,
        });
        self.confirms != before
    }
}

pub(crate) fn none_yet(n: &u32) -> bool {
    *n == 0
}

/// The owner, as etd itself and a device ask.
pub fn owner() -> Caller {
    Caller::You { project: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::NewTask;

    fn board_with_task() -> Board {
        let mut board = Board::default();
        let task = NewTask {
            title: "Fix it".into(),
            body: String::new(),
            project: None,
            for_: None,
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
        };
        board.apply(Ask { by: owner(), op: Op::Add { task } }, "trigkey", 100);
        board
    }

    #[test]
    fn owner_only_ops() {
        assert!(Op::AutopilotSet { on: true }.owner_only());
        assert!(Op::Change { id: 1, change: Change::Accept }.owner_only());
        assert!(Op::Tell { to: Who::Anyone, task: None, text: "x".into(), wake: true }.owner_only());
        assert!(!Op::Tell { to: Who::Anyone, task: None, text: "x".into(), wake: false }.owner_only());
        assert!(!Op::Change { id: 1, change: Change::Claim }.owner_only());
        assert!(!Op::Overview.owner_only());
    }

    #[test]
    fn moving_a_delivered_task_needs_confirm() {
        let mut board = board_with_task();
        let done = Op::Change { id: 1, change: Change::Done { note: String::new() } };
        assert!(!board.needs_confirm(&done), "an open task");
        assert!(!board.needs_confirm(&Op::Change { id: 1, change: Change::Claim }), "an open task");
        for change in [Change::Claim, Change::Deliver { note: "abc1234".into() }] {
            board.apply(Ask { by: owner(), op: Op::Change { id: 1, change } }, "trigkey", 200);
        }
        assert_eq!(board.tasks[0].status.word(), "review");
        assert!(board.needs_confirm(&done));
        let claim = Op::Change { id: 1, change: Change::Claim };
        assert!(board.needs_confirm(&claim), "claim, then done, would skip the review");
        assert_eq!(board.what(&claim, "gmktec"), "claim #1 Fix it for you without your review");
        assert!(board.needs_confirm(&Op::Change { id: 1, change: Change::Accept }));
        assert!(!board.needs_confirm(&Op::Change { id: 1, change: Change::Note { text: "x".into() } }));
        assert_eq!(board.what(&done, "gmktec"), "mark #1 Fix it done without your review");
    }

    #[test]
    fn held_then_confirmed_denied_or_expired() {
        let mut board = board_with_task();
        let accept = Ask { by: owner(), op: Op::Change { id: 1, change: Change::Auto { on: true } } };
        let out = board.hold(accept.clone(), "gmktec", 1000);
        let Reply::Pending { id, what } = &out.reply else { panic!("{:?}", out.reply) };
        assert_eq!(what, "Auto on for #1 Fix it (from a shell on gmktec)");
        assert_eq!(out.pushes[0].body, format!("Confirm: {what}?"));
        assert_eq!((out.pushes[0].category, out.pushes[0].confirm, out.pushes[0].task), ("confirm", Some(*id), Some(1)));
        assert!(!board.tasks[0].auto, "nothing changes yet");
        assert_eq!(board.confirm_views().len(), 1);
        let poll = |board: &mut Board, now| board.apply(Ask { by: owner(), op: Op::Pending { id: 1 } }, "gmktec", now).reply;
        assert!(matches!(poll(&mut board, 1010), Reply::Pending { .. }));

        // Confirm: the ask to make, once.
        assert_eq!(board.answer(1, true, 1020).unwrap(), Some((accept.clone(), "gmktec".into())));
        assert!(board.answer(1, true, 1021).is_err(), "not twice");
        board.answered(1, Reply::Ok, 1022);
        assert_eq!(poll(&mut board, 1030), Reply::Ok);
        assert!(board.confirm_views().is_empty());

        // Deny: nothing.
        board.hold(accept.clone(), "gmktec", 2000);
        assert_eq!(board.answer(2, false, 2010).unwrap(), None);
        let Reply::Error { error } = poll2(&mut board, 2, 2020) else { panic!() };
        assert!(error.contains("denied"), "{error}");

        // No answer in 10 minutes: expired; a late Confirm does nothing.
        board.hold(accept, "gmktec", 3000);
        let Reply::Error { error } = poll2(&mut board, 3, 3000 + CONFIRM_WAIT) else { panic!() };
        assert!(error.contains("not confirmed in 10 minutes"), "{error}");
        assert!(board.answer(3, true, 3000 + CONFIRM_WAIT + 1).is_err());
        assert!(!board.tasks[0].auto);

        // Gone later.
        board.apply(Ask { by: owner(), op: Op::Overview }, "gmktec", 10_000);
        assert!(board.confirms.is_empty());
    }

    fn poll2(board: &mut Board, id: u32, now: u64) -> Reply {
        board.apply(Ask { by: owner(), op: Op::Pending { id } }, "gmktec", now).reply
    }

    #[test]
    fn only_the_app_confirms() {
        let mut board = board_with_task();
        board.hold(Ask { by: owner(), op: Op::AutopilotSet { on: true } }, "gmktec", 100);
        let Reply::Error { error } = board.apply(Ask { by: owner(), op: Op::Confirm { id: 1, yes: true } }, "gmktec", 110).reply else {
            panic!()
        };
        assert!(error.contains("only the app"), "{error}");
        assert!(!board.autopilot.on);
    }

    #[test]
    fn routed_carries_app() {
        let routed = Routed { ask: Ask { by: owner(), op: Op::Overview }, app: true };
        let json = serde_json::to_string(&routed).unwrap();
        assert_eq!(serde_json::from_str::<Routed>(&json).unwrap(), routed);
        let plain: Routed = serde_json::from_str(&serde_json::to_string(&routed.ask).unwrap()).unwrap();
        assert!(!plain.app, "an Ask alone is not from the app");
    }
}
