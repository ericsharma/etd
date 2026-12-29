//! Locks on a shared machine resource (Board #143): `mac-mini/xcode`,
//! `trigkey/deploy`; a name without `/` is the asker's machine's (`xcode` on
//! mac-mini is `mac-mini/xcode`). `etd lock run <name> -- <command>` takes one, renews it
//! every `BEAT` while the command runs, and gives it back. A lock lapses at
//! its expiry (no beat for `LOCK_TTL`), or when its holder's session ends, as
//! a claim does (#34). Who waits stands in line: the first one gets it next.
//! The Board keeps locks in its file, so they outlast a restart of the
//! Board's etd; `restarted` gives each a new `LOCK_TTL` then.
use serde::{Deserialize, Serialize};

use crate::board::{Board, Outcome, Reply, Who, GONE};

/// A held lock lapses this long after its last beat.
pub const LOCK_TTL: u64 = 180;
/// How often `etd lock run` renews the lock it holds.
pub const BEAT: u64 = 30;
/// How often a waiter asks again.
pub const POLL: u64 = 3;
/// A waiter that has not asked for this long is out of the line.
pub const IN_LINE: u64 = 30;
/// Locks that are held or waited for at one time, and the line of one.
const MAX_LOCKS: usize = 200;
const MAX_LINE: usize = 100;

/// Who holds a lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub by: Who,
    /// The machine the command runs on.
    pub machine: String,
    /// The run that holds it (random, from `etd lock run`); empty in a view.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    pub since: u64,
    pub expiry: u64,
    /// The program, shortened. Not its arguments, which can hold a secret.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

/// A run that waits for a lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiter {
    pub by: Who,
    pub machine: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    pub since: u64,
    /// When it last asked.
    pub seen: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lock {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<Hold>,
    /// First in line first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Waiter>,
}

/// A lock as `etd board` shows it: without tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockView {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<Hold>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<Waiter>,
}

/// The full name of lock `name` asked for from `machine`.
pub fn full_name(name: &str, machine: &str) -> String {
    if name.contains('/') {
        name.to_string()
    } else {
        format!("{machine}/{name}")
    }
}

/// A lock name: `<machine>/<thing>`, or `<thing>` on this machine, as a
/// shell script writes it.
pub fn name_ok(name: &str) -> Result<(), String> {
    let ok =
        !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'));
    if ok {
        Ok(())
    } else {
        Err(format!("{name:?}: a lock name is up to 64 letters, digits and - _ . / : (like mac-mini/xcode)"))
    }
}

impl Board {
    /// The agent's session has ended: what it held lapses, and it takes nothing.
    fn ended_session(&self, who: &Who) -> bool {
        match who {
            Who::Agent(name) => self.agents.get(name).is_none_or(|a| a.state == GONE),
            _ => false,
        }
    }

    fn holds(&self, hold: &Hold, now: u64) -> bool {
        now < hold.expiry && !self.ended_session(&hold.by)
    }

    fn waits(&self, waiter: &Waiter, now: u64) -> bool {
        now.saturating_sub(waiter.seen) < IN_LINE && !self.ended_session(&waiter.by)
    }

    /// Who holds and who waits, without the times: a poll or a beat that only
    /// renews one is not worth a save (Board #278). `restarted` makes up for
    /// the older times in the file.
    fn lines(&self) -> Vec<(String, Vec<String>)> {
        let line = |l: &Lock| {
            let held = l.held.as_ref().map_or(String::new(), |h| h.token.clone());
            std::iter::once(held).chain(l.waiting.iter().map(|w| w.token.clone())).collect()
        };
        self.locks.iter().map(|(name, lock)| (name.clone(), line(lock))).collect()
    }

    /// Drops lapsed holds and stale waiters, and locks with neither.
    fn tidy_locks(&mut self, now: u64) {
        let mut locks = std::mem::take(&mut self.locks);
        for lock in locks.values_mut() {
            if lock.held.as_ref().is_some_and(|h| !self.holds(h, now)) {
                lock.held = None;
            }
            lock.waiting.retain(|w| self.waits(w, now));
        }
        locks.retain(|_, l| l.held.is_some() || !l.waiting.is_empty());
        self.locks = locks;
    }

    /// The locks held or waited for, as `etd board` shows them.
    pub fn lock_views(&self, now: u64) -> Vec<LockView> {
        let views = self.locks.iter().map(|(name, lock)| LockView {
            name: name.clone(),
            held: lock.held.clone().filter(|h| self.holds(h, now)).map(|h| Hold { token: String::new(), ..h }),
            waiting: lock.waiting.iter().filter(|w| self.waits(w, now)).map(|w| Waiter { token: String::new(), ..w.clone() }).collect(),
        });
        views.filter(|v| v.held.is_some() || !v.waiting.is_empty()).collect()
    }

    /// `Op::Lock`: the run `token` of `me` on `machine` takes lock `name`, or
    /// renews it. A free lock goes to the first in line; a run that is not
    /// gets in line, unless it only `keep`s (a beat never waits). A line that
    /// is full takes it when there is room: it asks again.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn lock(
        &mut self,
        me: &Who,
        machine: &str,
        name: String,
        token: String,
        label: String,
        keep: bool,
        now: u64,
    ) -> Result<Outcome, String> {
        name_ok(&name)?;
        let name = full_name(&name, machine);
        if token.is_empty() || token.len() > 64 {
            return Err("a lock run has a token of 1 to 64 characters".into());
        }
        let before = self.lines();
        self.tidy_locks(now);
        if self.locks.len() >= MAX_LOCKS && !self.locks.contains_key(&name) {
            return Err(format!("{MAX_LOCKS} locks are in use"));
        }
        let ended = self.ended_session(me);
        let lock = self.locks.entry(name.clone()).or_default();
        let held = match &mut lock.held {
            Some(hold) if hold.token == token => {
                hold.expiry = now + LOCK_TTL;
                true
            }
            Some(_) => false,
            None if ended => false,
            None => {
                let first = lock.waiting.first().is_none_or(|w| w.token == token);
                if first {
                    lock.waiting.retain(|w| w.token != token);
                    let label = label.chars().take(80).collect();
                    let by = me.clone();
                    lock.held = Some(Hold { by, machine: machine.into(), token: token.clone(), since: now, expiry: now + LOCK_TTL, label });
                }
                first
            }
        };
        let full = lock.waiting.len() >= MAX_LINE;
        if !held && !keep && !ended {
            match lock.waiting.iter_mut().find(|w| w.token == token) {
                Some(w) => w.seen = now,
                None if full => {}
                None => lock.waiting.push(Waiter { by: me.clone(), machine: machine.into(), token, since: now, seen: now }),
            }
        }
        if lock.held.is_none() && lock.waiting.is_empty() {
            self.locks.remove(&name);
        }
        let view = self.lock_views(now).into_iter().find(|v| v.name == name);
        let view = view.unwrap_or(LockView { name, held: None, waiting: vec![] });
        let changed = self.lines() != before;
        Ok(Outcome { reply: Reply::Lock { held, lock: view }, pushes: vec![], changed, action: None })
    }

    /// `Op::Unlock`: the run `token` gives lock `name` back, or leaves its line.
    pub(crate) fn unlock(&mut self, machine: &str, name: &str, token: &str, now: u64) -> Outcome {
        let before = self.lines();
        if let Some(lock) = self.locks.get_mut(&full_name(name, machine)) {
            if lock.held.as_ref().is_some_and(|h| h.token == token) {
                lock.held = None;
            }
            lock.waiting.retain(|w| w.token != token);
        }
        self.tidy_locks(now);
        Outcome { reply: Reply::Ok, pushes: vec![], changed: self.lines() != before, action: None }
    }

    /// The Board's etd started: each held lock gets a new `LOCK_TTL`, as its
    /// holder could not renew it while the Board was away (a deploy restarts
    /// etd, also on the Board's machine), and each waiter keeps its place for
    /// `IN_LINE`. A confirmed change that it was making is answered
    /// (`confirms_restarted`).
    pub fn restarted(&mut self, now: u64) {
        for lock in self.locks.values_mut() {
            if let Some(hold) = &mut lock.held {
                hold.expiry = hold.expiry.max(now + LOCK_TTL);
            }
            lock.waiting.iter_mut().for_each(|w| w.seen = w.seen.max(now));
        }
        self.waits_restarted(now);
        self.confirms_restarted(now);
    }
}

#[cfg(test)]
mod tests {
    use crate::board::{Ask, Board, Caller, Op, Reply, Who};
    use crate::locks::{IN_LINE, LOCK_TTL};

    fn agent(session: &str) -> Caller {
        Caller::Agent { session: session.into(), claude_session: String::new(), project: "etd".into(), cwd: String::new() }
    }

    fn lock(board: &mut Board, by: Caller, token: &str, keep: bool, now: u64) -> (bool, Option<Who>, Vec<Who>) {
        let op = Op::Lock { name: "mac-mini/xcode".into(), token: token.into(), label: "xcodebuild".into(), keep };
        match board.apply(Ask { by, op }, "gmktec", now).reply {
            Reply::Lock { held, lock } => (held, lock.held.map(|h| h.by), lock.waiting.into_iter().map(|w| w.by).collect()),
            other => panic!("{other:?}"),
        }
    }

    fn a() -> Who {
        Who::Agent("gmktec/a".into())
    }

    fn b() -> Who {
        Who::Agent("gmktec/b".into())
    }

    #[test]
    fn one_holder_the_rest_wait_in_line() {
        let mut board = Board::default();
        assert_eq!(lock(&mut board, agent("a"), "1", false, 100), (true, Some(a()), vec![]));
        assert_eq!(lock(&mut board, agent("b"), "2", false, 101), (false, Some(a()), vec![b()]));
        assert_eq!(lock(&mut board, Caller::You { project: String::new() }, "3", false, 102), (false, Some(a()), vec![b(), Who::You]));
        // A beat renews it; a beat of a run that does not hold it never gets in line.
        assert_eq!(lock(&mut board, agent("a"), "1", true, 110), (true, Some(a()), vec![b(), Who::You]));
        assert_eq!(board.locks["mac-mini/xcode"].held.as_ref().unwrap().expiry, 110 + LOCK_TTL);
        assert!(!lock(&mut board, agent("c"), "4", true, 111).0);
        assert_eq!(board.locks["mac-mini/xcode"].waiting.len(), 2);

        // Given back: the owner asks first, but b is first in line.
        let unlock = Op::Unlock { name: "mac-mini/xcode".into(), token: "1".into() };
        board.apply(Ask { by: agent("a"), op: unlock }, "gmktec", 112);
        assert_eq!(lock(&mut board, Caller::You { project: String::new() }, "3", false, 113), (false, None, vec![b(), Who::You]));
        assert_eq!(lock(&mut board, agent("b"), "2", false, 113), (true, Some(b()), vec![Who::You]));

        // A waiter that stopped asking is out of the line.
        let unlock = Op::Unlock { name: "mac-mini/xcode".into(), token: "2".into() };
        board.apply(Ask { by: agent("b"), op: unlock }, "gmktec", 114);
        assert_eq!(lock(&mut board, agent("c"), "4", false, 113 + IN_LINE), (true, Some(Who::Agent("gmktec/c".into())), vec![]));
    }

    #[test]
    fn a_lock_lapses_when_its_holders_session_ends_or_at_its_expiry() {
        let mut board = Board::default();
        lock(&mut board, agent("a"), "1", false, 100);
        assert!(!lock(&mut board, agent("b"), "2", false, 101).0);
        let gone = Op::Seen { state: "gone".into(), about: String::new(), messages: false };
        board.apply(Ask { by: agent("a"), op: gone }, "gmktec", 102);
        assert_eq!(lock(&mut board, agent("b"), "2", false, 103), (true, Some(b()), vec![]));
        // The ended session's run beats on: it does not come back, and holds nothing.
        assert_eq!(lock(&mut board, agent("a"), "1", true, 104), (false, Some(b()), vec![]));
        assert_eq!(board.agents["gmktec/a"].state, "gone");

        // No beat for LOCK_TTL: the next run takes it.
        assert!(!lock(&mut board, agent("c"), "3", false, 103 + LOCK_TTL - 1).0);
        assert!(lock(&mut board, agent("c"), "3", false, 103 + LOCK_TTL).0);

        // The Board's etd restarts after a long time away: the holder gets LOCK_TTL to beat again.
        board.restarted(10_000);
        assert_eq!(
            lock(&mut board, agent("d"), "4", false, 10_001),
            (false, Some(Who::Agent("gmktec/c".into())), vec![Who::Agent("gmktec/d".into())])
        );
    }

    /// Each waiter asks every 3 s, and each holder beats: the Board is saved
    /// only when the line changes. Who asked last is known all the same.
    #[test]
    fn a_poll_changes_nothing_that_is_saved() {
        let mut board = Board::default();
        let ask = |board: &mut Board, session: &str, token: &str, keep: bool, now: u64| {
            let op = Op::Lock { name: "deploy".into(), token: token.into(), label: String::new(), keep };
            board.apply(Ask { by: agent(session), op }, "gmktec", now).changed
        };
        assert!(ask(&mut board, "a", "1", false, 100), "held");
        assert!(ask(&mut board, "b", "2", false, 100), "in line");
        for now in (103..100 + 3 * LOCK_TTL).step_by(3) {
            assert!(!ask(&mut board, "b", "2", false, now), "a poll at {now}");
            assert!(!ask(&mut board, "a", "1", true, now), "a beat at {now}");
        }
        let now = 100 + 3 * LOCK_TTL;
        let lock = &board.locks["gmktec/deploy"];
        assert!(lock.held.as_ref().unwrap().token == "1" && lock.waiting.len() == 1, "{lock:?}");
        // The Board's etd starts again: the one in line keeps its place.
        board.restarted(now + 5 * IN_LINE);
        assert!(!ask(&mut board, "b", "2", false, now + 5 * IN_LINE + 1));

        let unlock = |board: &mut Board, token: &str, now: u64| {
            let op = Op::Unlock { name: "deploy".into(), token: token.into() };
            board.apply(Ask { by: agent("a"), op }, "gmktec", now).changed
        };
        let now = now + 5 * IN_LINE + 2;
        assert!(unlock(&mut board, "1", now) && !unlock(&mut board, "1", now), "given back once");
        assert!(ask(&mut board, "b", "2", false, now), "its turn");
        // Nobody renews it: the end of a lock is a change too.
        assert!(unlock(&mut board, "9", now + LOCK_TTL) && board.locks.is_empty());
    }

    #[test]
    fn a_name_without_a_machine_is_the_askers_machines() {
        let mut board = Board::default();
        let op = |token: &str| Op::Lock { name: "xcode".into(), token: token.into(), label: String::new(), keep: false };
        let Reply::Lock { held: true, lock } = board.apply(Ask { by: agent("a"), op: op("1") }, "mac-mini", 100).reply else { panic!() };
        assert_eq!(lock.name, "mac-mini/xcode");
        let full = Op::Lock { name: "mac-mini/xcode".into(), token: "2".into(), label: String::new(), keep: false };
        assert!(matches!(board.apply(Ask { by: agent("b"), op: full }, "gmktec", 101).reply, Reply::Lock { held: false, .. }));
        assert!(matches!(board.apply(Ask { by: agent("c"), op: op("3") }, "gmktec", 101).reply, Reply::Lock { held: true, .. }));
        let unlock = Op::Unlock { name: "xcode".into(), token: "1".into() };
        board.apply(Ask { by: agent("a"), op: unlock }, "mac-mini", 102);
        assert!(board.locks["mac-mini/xcode"].held.is_none(), "given back by its short name");
    }

    #[test]
    fn views_have_no_tokens_and_names_are_checked() {
        let mut board = Board::default();
        lock(&mut board, agent("a"), "secret", false, 100);
        lock(&mut board, agent("b"), "other", false, 100);
        let views = board.lock_views(101);
        assert_eq!(views[0].held.as_ref().unwrap().token, "");
        assert_eq!(views[0].waiting[0].token, "");
        assert!(board.lock_views(100 + LOCK_TTL).iter().all(|v| v.held.is_none()));
        let op = Op::Lock { name: "mac mini; rm".into(), token: "1".into(), label: String::new(), keep: false };
        assert!(matches!(board.apply(Ask { by: agent("a"), op }, "gmktec", 102).reply, Reply::Error { .. }));
    }
}
