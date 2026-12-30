//! One repository on many machines (etd `repos.rs`, `etd repos`). Each
//! machine names its repositories to the Board's machine, which knows those
//! that two or more machines have, and then says how these stand to origin.
//! The Board's machine shows that, tells the others when a machine saw origin
//! move (someone pushed), and starts an agent for a checkout that cannot move
//! forward by itself.
//!
//! etd only ever moves a clean checkout forward to what origin has. A
//! checkout with changes or commits of its own stays as it is.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::board::{
    first_chars, session_ok, Action, Agent, Board, Caller, NewTask, Op, Outcome, Reply, Task, Who, MAX_NAME, MAX_PATH, MAX_REPOS,
};

/// A machine that said nothing for this long is not shown.
const FORGET: u64 = 14 * 86_400;
/// An agent that ended its turn may have a build that still runs, or get its
/// next prompt: it counts as at work for this long.
const QUIET: u64 = 10 * 60;
/// A machine tells the Board every 5 minutes how its checkouts stand. One
/// that was silent for this long is off or asleep: its rows are old, and no
/// agent can start there.
pub const AWAY: u64 = 15 * 60;

/// How a repository's folder `~/<name>` stands to its origin.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkout {
    pub name: String,
    /// The branch it is on; empty: none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// The commit of origin's branch, as this machine last saw it. Empty:
    /// origin has no such branch.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tip: String,
    /// Origin's default branch, if this checkout is on no branch of origin's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trunk: String,
    /// Commits that only this checkout has, and that only origin has.
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    /// Tracked files with changes.
    #[serde(default)]
    pub changed: u32,
    /// The machine could not ask origin (no login there, for example), so the
    /// rest is what it last knew. Without a branch: git failed in the folder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blind: bool,
    /// Why git did not move it forward, or why it is blind; or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// How a checkout differs from origin, the worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// It has commits that origin does not have, and the other way round.
    Split,
    /// It has commits that origin does not have.
    Unpushed,
    /// It has changed files.
    Changed,
    /// It is on no branch, or on one that origin does not have.
    OffOrigin,
    /// Level with what the machine last knew of origin, which it cannot ask.
    Blind,
    Behind,
    Level,
}

fn count(n: u32, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

impl Checkout {
    pub fn state(&self) -> State {
        match (self.ahead > 0, self.behind > 0) {
            (true, true) => State::Split,
            (true, false) => State::Unpushed,
            _ if self.changed > 0 => State::Changed,
            _ if self.blind && self.branch.is_empty() => State::Blind,
            _ if self.tip.is_empty() => State::OffOrigin,
            (false, true) => State::Behind,
            (false, false) if self.blind => State::Blind,
            (false, false) => State::Level,
        }
    }

    /// In words: `split: 1 commit here, 2 on origin; 3 files changed`.
    pub fn text(&self) -> String {
        let mut parts = vec![];
        match (self.ahead, self.behind) {
            _ if self.blind && self.branch.is_empty() => parts.push("git cannot read it".to_string()),
            _ if self.branch.is_empty() => parts.push("on no branch".to_string()),
            _ if self.tip.is_empty() => parts.push(format!("branch {} is not on origin", self.branch)),
            (0, 0) => {}
            (0, b) => parts.push(format!("{} behind", count(b, "commit"))),
            (a, 0) => parts.push(format!("{} not pushed", count(a, "commit"))),
            (a, b) => parts.push(format!("split: {} here, {b} on origin", count(a, "commit"))),
        }
        if self.changed > 0 {
            parts.push(format!("{} changed", count(self.changed, "file")));
        }
        if self.blind && !self.branch.is_empty() {
            parts.push("cannot fetch from origin".into());
        }
        if parts.is_empty() {
            return "level with origin".into();
        }
        parts.join(", ")
    }

    /// etd may move it to origin's commit: nothing in it can be lost.
    pub fn may_move(&self) -> bool {
        self.state() == State::Behind
    }
}

/// The repository behind an address, the same for each way to write it:
/// `github.com/ericsharma/etd`. No login or token of the address stays. None:
/// a folder or a file on one machine, which another machine does not share.
pub fn origin_id(address: &str) -> Option<String> {
    let address = address.trim();
    // `file:/x` too, which git does not know: never another machine's.
    if address.get(..5).is_some_and(|start| start.eq_ignore_ascii_case("file:")) {
        return None;
    }
    let rest = match address.split_once("://") {
        // `ext::ssh://…`: a program of this machine makes the connection.
        Some((scheme, _)) if scheme.contains(':') => return None,
        Some((scheme, rest)) => match scheme.to_ascii_lowercase().as_str() {
            "http" | "https" => rest.split(['?', '#']).next()?.to_string(),
            _ => rest.to_string(),
        },
        // `git@host:path`; a path has no colon before its first slash. An
        // IPv6 host is in brackets, and only there are its colons.
        None => {
            let at = address.find(']').unwrap_or(0);
            let colon = at + address[at..].find(':')?;
            let (host, path) = (&address[..colon], &address[colon + 1..]);
            if host.is_empty() || host.contains('/') || path.starts_with(':') {
                return None;
            }
            format!("{host}/{}", path.trim_start_matches('/'))
        }
    };
    let (host, path) = rest.split_once('/')?;
    let host = host.rsplit('@').next()?;
    // Without the port.
    let host = match host.starts_with('[') {
        true => &host[..=host.find(']')?],
        false => host.split(':').next()?,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("{host}/{path}").to_lowercase())
}

/// A machine's repositories, as the Board keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub seen: u64,
    /// Its home folder: a checkout is `<home>/<name>`.
    pub home: String,
    /// By folder name.
    pub checkouts: BTreeMap<String, Kept>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    /// `origin_id` of the address it comes from.
    pub origin: String,
    /// None: the machine did not look at it yet, or no other machine has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<Checkout>,
    /// Since when it is not level with origin; 0: it is.
    #[serde(default)]
    pub since: u64,
    /// The commit of origin's that this machine was last asked to fetch.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub asked: String,
}

/// One repository for `etd repos` and E.T.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoView {
    pub name: String,
    pub origin: String,
    pub checkouts: Vec<CheckoutView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutView {
    pub machine: String,
    pub name: String,
    pub branch: String,
    pub state: State,
    /// `Checkout::text`.
    pub text: String,
    /// Why git did not move it forward, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// When the machine last reported.
    pub seen: u64,
    /// Since when it is not level with origin; 0: it is.
    pub since: u64,
    /// The agents at work in it: etd moves nothing under them, and they bring
    /// it level themselves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// The open task that brings it level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<u32>,
    /// `Op::ReposFix` can start an agent for it: it does not move forward by
    /// itself, and nobody is at it.
    pub fix: bool,
}

/// The ref of a task that brings a checkout level.
fn fix_ref(machine: &str, name: &str) -> String {
    format!("repos:{machine}/{name}")
}

/// `task` brings a checkout level (`Op::ReposFix`): its agent works in that
/// checkout itself.
pub fn is_fix(task: &Task) -> bool {
    task.refs.iter().any(|r| r.starts_with("repos:"))
}

/// `agent` is at work in the checkout `dir`: also in a submodule there, but
/// not in a worktree, which has its own files.
fn works_in(agent: &Agent, dir: &Path, now: u64) -> bool {
    let cwd = Path::new(&agent.cwd);
    let here = cwd.starts_with(dir) && !cwd.starts_with(dir.join(".claude/worktrees"));
    let at_work = matches!(agent.state.as_str(), "working" | "needs-you") || now.saturating_sub(agent.seen) < QUIET;
    here && at_work && agent.live(now)
}

impl Board {
    /// The origins that two or more machines have.
    fn shared_origins(&self) -> Vec<String> {
        let mut seen: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (machine, m) in &self.repos {
            for kept in m.checkouts.values() {
                seen.entry(&kept.origin).or_default().insert(machine);
            }
        }
        seen.into_iter().filter(|(_, on)| on.len() > 1).map(|(origin, _)| origin.to_string()).collect()
    }

    /// The names of the agents at work in `machine`'s checkout `name`.
    fn agents_in(&self, machine: &str, home: &str, name: &str, now: u64) -> Vec<String> {
        let dir = Path::new(home).join(name);
        self.agents.values().filter(|a| a.machine == machine && works_in(a, &dir, now)).map(|a| a.name.clone()).collect()
    }

    /// To a machine's report: what it shares with others, and who is at work
    /// in its checkouts.
    fn repos_answer(&self, machine: &str, asks: Vec<(String, String)>, now: u64) -> Outcome {
        let mut busy = BTreeMap::new();
        if let Some(m) = self.repos.get(machine) {
            busy = m.checkouts.keys().map(|name| (name.clone(), self.agents_in(machine, &m.home, name, now))).collect();
            busy.retain(|_, agents| !agents.is_empty());
        }
        Outcome {
            reply: Reply::ReposSeen { shared: self.shared_origins(), busy },
            pushes: vec![],
            changed: true,
            action: (!asks.is_empty()).then_some(Action::Sync { asks }),
        }
    }

    /// `Op::ReposHere`: all the repositories of `machine`, by folder name.
    pub(crate) fn repos_here(&mut self, machine: &str, home: String, names: BTreeMap<String, String>, now: u64) -> Outcome {
        self.repos.retain(|_, m| now.saturating_sub(m.seen) < FORGET);
        let mut before = self.repos.remove(machine).unwrap_or_default().checkouts;
        let mut keep = |name: &String, origin: String| match before.remove(name) {
            Some(kept) if kept.origin == origin => kept,
            _ => Kept { origin, ..Kept::default() },
        };
        let short = |(name, origin): &(String, String)| name.len() <= MAX_NAME && origin.len() <= MAX_PATH;
        let names = names.into_iter().filter(short).take(MAX_REPOS);
        let checkouts = names.map(|(name, origin)| (name.clone(), keep(&name, origin))).collect();
        let home = first_chars(home, MAX_PATH);
        self.repos.insert(machine.to_string(), Machine { seen: now, home, checkouts });
        self.repos_answer(machine, vec![], now)
    }

    /// `Op::ReposSeen`: how some of them stand to origin. When `machine` saw
    /// origin move, the others on the same branch are asked to fetch, once;
    /// so is one that did not look yet (this machine is the second that has
    /// the repository).
    pub(crate) fn repos_seen(&mut self, machine: &str, checkouts: Vec<Checkout>, now: u64) -> Outcome {
        let mut asks = vec![];
        for c in checkouts {
            let Some(kept) = self.repos.get_mut(machine).and_then(|m| {
                m.seen = now;
                m.checkouts.get_mut(&c.name)
            }) else {
                continue;
            };
            kept.since = match (c.state(), kept.since) {
                (State::Level, _) => 0,
                (_, 0) => now,
                (_, since) => since,
            };
            kept.asked = c.tip.clone();
            let moved = kept.checkout.as_ref().is_some_and(|old| old.branch == c.branch && !old.tip.is_empty() && old.tip != c.tip);
            let origin = kept.origin.clone();
            kept.checkout = Some(c.clone());
            if c.tip.is_empty() {
                continue;
            }
            for (other, m) in self.repos.iter_mut().filter(|(other, _)| *other != machine) {
                for (name, kept) in m.checkouts.iter_mut().filter(|(_, k)| k.origin == origin && k.asked != c.tip) {
                    let old = kept.checkout.as_ref().is_none_or(|theirs| moved && theirs.branch == c.branch && theirs.tip != c.tip);
                    if old {
                        kept.asked = c.tip.clone();
                        asks.push((other.clone(), name.clone()));
                    }
                }
            }
        }
        self.repos_answer(machine, asks, now)
    }

    /// The repositories that two or more machines have, those with a
    /// checkout that is not level first.
    pub fn repo_views(&self, now: u64) -> Vec<RepoView> {
        let mut views: Vec<RepoView> = self
            .shared_origins()
            .into_iter()
            .map(|origin| {
                let mut checkouts = vec![];
                for (machine, m) in &self.repos {
                    for kept in m.checkouts.values().filter(|k| k.origin == origin) {
                        checkouts.extend(self.checkout_view(machine, m, kept, now));
                    }
                }
                RepoView { name: checkouts.first().map(|c| c.name.clone()).unwrap_or_default(), origin, checkouts }
            })
            .filter(|r| r.checkouts.len() > 1)
            .collect();
        views.sort_by_key(|r| (r.checkouts.iter().all(|c| c.state == State::Level), r.name.to_lowercase()));
        views
    }

    /// None: the machine did not look at it yet.
    fn checkout_view(&self, machine: &str, m: &Machine, kept: &Kept, now: u64) -> Option<CheckoutView> {
        let c = kept.checkout.as_ref()?;
        let agents = self.agents_in(machine, &m.home, &c.name, now);
        let reference = fix_ref(machine, &c.name);
        let task = self.tasks.iter().find(|t| !t.status.closed() && t.refs.contains(&reference)).map(|t| t.id);
        let state = c.state();
        let stuck = match state {
            State::Level | State::Blind => false,
            // It moves at the machine's next look, unless git refused.
            State::Behind => !c.why.is_empty(),
            _ => true,
        };
        Some(CheckoutView {
            machine: machine.to_string(),
            name: c.name.clone(),
            branch: c.branch.clone(),
            state,
            text: c.text(),
            why: c.why.clone(),
            seen: m.seen,
            since: kept.since,
            // Without origin the agent could not push either.
            fix: stuck && !c.blind && agents.is_empty() && task.is_none() && session_ok(&c.name) && now.saturating_sub(m.seen) < AWAY,
            agents,
            task,
        })
    }

    /// `Op::ReposFix`: a new agent on `on` brings `~/<name>` there level with
    /// origin. The task is that agent's own, so that no other machine takes it.
    pub(crate) fn repos_fix(
        &mut self,
        me: &Who,
        caller: &Caller,
        machine: &str,
        name: &str,
        on: &str,
        now: u64,
    ) -> Result<Outcome, String> {
        if *me != Who::You {
            return Err("only the owner starts an agent".into());
        }
        if !session_ok(name) || !session_ok(on) {
            return Err(format!("~/{name} on {on}: a name that etd puts in no command"));
        }
        let found = self.repos.get(on).and_then(|m| {
            let kept = m.checkouts.get(name)?;
            Some((self.checkout_view(on, m, kept, now)?, kept.checkout.clone()?))
        });
        let (view, checkout) = found.ok_or_else(|| format!("{on} has no checkout {name} (`etd repos`)"))?;
        if view.state == State::Level {
            return Err(format!("{name} on {on} is level with origin"));
        }
        if now.saturating_sub(view.seen) >= AWAY {
            return Err(format!("{on} is off or asleep: no agent can start there now"));
        }
        if checkout.blind {
            return Err(format!("{name} on {on}: {} ({}); an agent could not push", checkout.text(), checkout.why));
        }
        if let Some(agent) = view.agents.first() {
            return Err(format!("{agent} is at work in ~/{name} on {on}: tell it (`etd tell {agent} \"…\"`)"));
        }
        if let Some(id) = view.task {
            return Err(format!("#{id} does that already"));
        }
        let task = NewTask {
            title: format!("Bring {name} on {on} level with origin"),
            body: fix_text(&checkout, on),
            project: Some(name.to_string()),
            for_: Some(Who::Anyone),
            after: vec![],
            refs: vec![fix_ref(on, name)],
            needs: vec![],
            anyway: false,
            choices: vec![],
            questions: vec![],
        };
        let Reply::Added { id } = self.op(me, caller, machine, Op::Add { task }, now)?.reply else {
            return Err("the task was not added".into());
        };
        if let Some(task) = self.tasks.last_mut() {
            task.for_ = Who::Agent(format!("{on}/task-{id}"));
        }
        let started = self.op(me, caller, machine, Op::Start { id, on: on.to_string(), with: vec![] }, now);
        if started.is_err() {
            // Else it would block each later fix, and nobody would do it.
            self.tasks.pop();
        }
        started
    }
}

/// What the agent of `Op::ReposFix` has to do.
fn fix_text(c: &Checkout, machine: &str) -> String {
    let Checkout { name, branch, .. } = c;
    let base = match (branch.is_empty() || c.tip.is_empty(), c.trunk.as_str()) {
        (false, _) => branch,
        (true, "") => "main",
        (true, trunk) => trunk,
    };
    let git = if c.why.is_empty() { String::new() } else { format!(" git said: {}.", c.why) };
    format!(
        "`~/{name}` on {machine} does not move forward by itself: {}.{git} Bring it level with origin's {base}, and lose nothing. \
         The work is in that folder itself, so work there and not in a worktree.\n\
         1. Look first: `git status`, `git log --oneline origin/{base}..HEAD`, `git diff HEAD`, `git stash list`, and who made the work (`etd board`, the commits).\n\
         2. Work that is complete: commit it as this repository's rules say.\n\
         3. Work that is not complete, or that you do not understand: commit it on a branch `wip/{machine}-<topic>` and push that branch. Then go back to {base}.\n\
         4. `git fetch origin && git rebase origin/{base}`. In a conflict, keep what both sides want: read the other commits first. Run the checks (build, tests), then `git push origin HEAD:{base}`.\n\
         5. `etd repos sync {name}`: it must say that the checkout is level.\n\
         Never force a push, never `git reset --hard` or `git clean`, never drop a stash, and delete no file that you did not make. \
         If you do not know what the owner wants with some work, put it on the `wip/` branch and say so when you finish.",
        c.text()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::Status;

    fn you() -> Caller {
        Caller::You { project: String::new() }
    }

    fn checkout(name: &str, tip: &str) -> Checkout {
        Checkout { name: name.into(), branch: "main".into(), tip: tip.into(), ..Checkout::default() }
    }

    /// A round of `machine`'s etd: it names its repositories, then says how
    /// those that are shared stand. The answer to the second.
    fn report(board: &mut Board, machine: &str, checkouts: Vec<Checkout>, now: u64) -> Outcome {
        let origin = |c: &Checkout| format!("github.com/o/{}", c.name);
        let names = checkouts.iter().map(|c| (c.name.clone(), origin(c))).collect();
        let out = board.apply(crate::board::Ask { by: you(), op: Op::ReposHere { home: "/home/o".into(), names } }, machine, now);
        let Reply::ReposSeen { shared, .. } = out.reply else { panic!("{:?}", out.reply) };
        let checkouts = checkouts.into_iter().filter(|c| shared.contains(&origin(c))).collect();
        board.apply(crate::board::Ask { by: you(), op: Op::ReposSeen { checkouts } }, machine, now)
    }

    fn asks(out: &Outcome) -> Vec<(String, String)> {
        match &out.action {
            Some(Action::Sync { asks }) => asks.clone(),
            _ => vec![],
        }
    }

    #[test]
    fn one_repository_has_one_id() {
        for address in [
            "git@github.com:o/App.git",
            "ssh://git@github.com:22/o/app.git",
            "https://github.com/o/app",
            "https://github.com/o/app.git/",
            "https://user:secret@github.com/o/app.git",
            "HTTPS://github.com/o/app.git?ref=main#readme",
        ] {
            assert_eq!(origin_id(address).as_deref(), Some("github.com/o/app"), "{address}");
        }
        for address in ["ssh://git@[fd00::7]:2222/o/app.git", "git@[fd00::7]:o/app.git", "[fd00::7]:/o/app", "http://[FD00::7]/o/app"] {
            assert_eq!(origin_id(address).as_deref(), Some("[fd00::7]/o/app"), "{address}");
        }
        let local = ["/srv/git/app.git", "../app", "file:///srv/git/app.git", "FILE:///srv/git/app.git", "file:/srv/git/app.git"];
        for address in local.into_iter().chain(["", "https://github.com", "ext::sh -c x/y", "ext::ssh://host/o/app", "[fd00::7/o/app"]) {
            assert_eq!(origin_id(address), None, "{address}");
        }
    }

    #[test]
    fn the_agent_brings_it_level_with_origins_own_main_branch() {
        let told = |c: Checkout| fix_text(&c, "mac");
        assert!(told(checkout("app", "a1")).contains("rebase origin/main`"));
        assert!(told(Checkout { branch: "side".into(), ..checkout("app", "a1") }).contains("rebase origin/side`"));
        let off = Checkout { branch: "side".into(), trunk: "master".into(), ..checkout("app", "") };
        for c in [off.clone(), Checkout { branch: String::new(), ..off }] {
            let text = told(c);
            assert!(text.contains("rebase origin/master`") && text.contains("HEAD:master`") && !text.contains("origin/main"), "{text}");
        }
    }

    #[test]
    fn a_checkout_says_how_it_differs() {
        let c = |ahead, behind, changed| Checkout { ahead, behind, changed, ..checkout("app", "a1") };
        let said = |c: Checkout| (c.state(), c.text(), c.may_move());
        assert_eq!(said(c(0, 0, 0)), (State::Level, "level with origin".into(), false));
        assert_eq!(said(c(0, 1, 0)), (State::Behind, "1 commit behind".into(), true));
        assert_eq!(said(c(0, 23, 1)), (State::Changed, "23 commits behind, 1 file changed".into(), false));
        assert_eq!(said(c(2, 0, 0)), (State::Unpushed, "2 commits not pushed".into(), false));
        assert_eq!(said(c(1, 2, 3)), (State::Split, "split: 1 commit here, 2 on origin, 3 files changed".into(), false));
        assert_eq!(said(Checkout { tip: String::new(), ..c(0, 0, 0) }).1, "branch main is not on origin");
        assert_eq!(said(Checkout { tip: String::new(), branch: String::new(), ..c(0, 0, 0) }).1, "on no branch");
        // A machine that cannot ask origin is not level with it.
        let blind = |c: Checkout| said(Checkout { blind: true, ..c });
        assert_eq!(blind(c(0, 0, 0)), (State::Blind, "cannot fetch from origin".into(), false));
        assert_eq!(blind(c(1, 0, 0)), (State::Unpushed, "1 commit not pushed, cannot fetch from origin".into(), false));
        assert_eq!(blind(Checkout::default()), (State::Blind, "git cannot read it".into(), false));
    }

    #[test]
    fn a_push_on_one_machine_asks_the_others_to_fetch_once() {
        let mut board = Board::default();
        let trigkey = |tip: &str| vec![checkout("app", tip), checkout("lone", "x")];
        let first = report(&mut board, "trigkey", trigkey("a1"), 100);
        assert_eq!(first.reply, Reply::ReposSeen { shared: vec![], busy: BTreeMap::new() }, "nobody else has them yet");
        // A second machine has it now: the first one must look at it. Until
        // then nobody knows how it stands there, and nothing is shown.
        let second = report(&mut board, "mac", vec![checkout("app", "a1")], 100);
        assert_eq!(second.reply, Reply::ReposSeen { shared: vec!["github.com/o/app".into()], busy: BTreeMap::new() });
        assert_eq!(asks(&second), [("trigkey".to_string(), "app".to_string())]);
        assert!(board.repo_views(100).is_empty());
        assert!(asks(&report(&mut board, "trigkey", trigkey("a1"), 100)).is_empty());
        assert_eq!(board.repo_views(100)[0].checkouts.len(), 2);
        assert!(asks(&report(&mut board, "gmktec", vec![checkout("app", "a1")], 100)).is_empty(), "a first look is no push");

        let pushed = report(&mut board, "trigkey", trigkey("a2"), 200);
        assert_eq!(asks(&pushed), [("gmktec".to_string(), "app".to_string()), ("mac".into(), "app".into())]);
        // The first of them has it: the other one is asked already.
        assert!(asks(&report(&mut board, "mac", vec![checkout("app", "a2")], 210)).is_empty());
        assert!(asks(&report(&mut board, "trigkey", trigkey("a2"), 220)).is_empty());
        // Another branch is another line of work.
        let side = Checkout { branch: "side".into(), ..checkout("app", "s1") };
        report(&mut board, "gmktec", vec![side], 230);
        assert_eq!(asks(&report(&mut board, "mac", vec![checkout("app", "a3")], 240)), [("trigkey".to_string(), "app".to_string())]);
        // Saved and read again.
        let json = serde_json::to_string(&board).unwrap();
        assert_eq!(serde_json::from_str::<Board>(&json).unwrap(), board);
    }

    #[test]
    fn the_view_shows_who_is_at_it_and_since_when() {
        let mut board = Board::default();
        let split = Checkout { ahead: 1, behind: 2, ..checkout("app", "a2") };
        for now in [100, 500] {
            report(&mut board, "trigkey", vec![checkout("app", "a2"), checkout("web", "w1")], now);
            report(&mut board, "gmktec", vec![checkout("web", "w1")], now);
            report(&mut board, "mac", vec![split.clone()], now);
        }
        let views = board.repo_views(500);
        assert_eq!(views.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["app", "web"], "not level first");
        let mac = &views[0].checkouts[0];
        assert_eq!((mac.machine.as_str(), mac.state, mac.since, mac.fix), ("mac", State::Split, 100, true));
        assert!(views[1].checkouts.iter().all(|c| c.state == State::Level && c.since == 0 && !c.fix));

        // An agent at work in the folder brings it level itself; one in a
        // worktree does not count, one in a submodule does.
        let agent = |session: &str, cwd: &str| Caller::Agent {
            session: session.into(),
            claude_session: String::new(),
            project: "app".into(),
            cwd: cwd.into(),
        };
        let says = |by, state: &str| crate::board::Ask { by, op: Op::Seen { state: state.into(), about: String::new(), messages: false } };
        board.apply(says(agent("side", "/home/o/app-topic"), "working"), "mac", 510);
        board.apply(says(agent("own", "/home/o/app/.claude/worktrees/topic"), "working"), "mac", 510);
        board.apply(says(agent("other", "/home/o/app"), "working"), "trigkey", 510);
        assert!(board.repo_views(520)[0].checkouts[0].fix);
        let deep = agent("claude", "/home/o/app/vendor/lib");
        board.apply(says(deep.clone(), "working"), "mac", 510);
        let mac = board.repo_views(520)[0].checkouts[0].clone();
        assert_eq!((mac.agents, mac.fix), (vec!["mac/claude".to_string()], false));
        // Its turn ended: a build may still run there, for a while.
        board.apply(says(deep.clone(), "done"), "mac", 520);
        assert!(!board.repo_views(519 + QUIET)[0].checkouts[0].fix && board.repo_views(520 + QUIET)[0].checkouts[0].fix);
        let out = report(&mut board, "mac", vec![checkout("app", "a2")], 530);
        let Reply::ReposSeen { busy, .. } = out.reply else { panic!() };
        assert_eq!(busy, BTreeMap::from([("app".to_string(), vec!["mac/claude".to_string()])]));
        board.apply(says(deep, "gone"), "mac", 530);
        let out = report(&mut board, "mac", vec![checkout("app", "a2")], 530);
        assert!(matches!(out.reply, Reply::ReposSeen { busy, .. } if busy.is_empty()));
        assert_eq!(board.repo_views(530)[0].checkouts[0].since, 0, "level again");
        // A machine that is gone for two weeks is not compared any more.
        report(&mut board, "trigkey", vec![checkout("app", "a2")], 600 + FORGET);
        assert!(board.repo_views(600 + FORGET).is_empty() && board.repos.len() == 1);
    }

    /// A machine's etd reports as its owner (`tell` in etd's repos.rs). An
    /// agent's session must not: it could wipe its machine's checkouts, or
    /// make others fetch.
    #[test]
    fn an_agent_may_not_report() {
        let mut board = Board::default();
        report(&mut board, "trigkey", vec![checkout("app", "a1")], 100);
        report(&mut board, "mac", vec![checkout("app", "a1")], 100);
        let before = board.repos.clone();
        let agent =
            Caller::Agent { session: "claude".into(), claude_session: String::new(), project: "app".into(), cwd: "/home/o/app".into() };
        for op in [Op::ReposHere { home: "/".into(), names: BTreeMap::new() }, Op::ReposSeen { checkouts: vec![checkout("app", "forged")] }]
        {
            let out = board.apply(crate::board::Ask { by: agent.clone(), op }, "mac", 110);
            assert!(matches!(out.reply, Reply::Error { .. }), "{:?}", out.reply);
            assert!(out.action.is_none());
        }
        assert_eq!(board.repos, before);
    }

    /// E.T. sends and reads this (et-ios `App/Shared/BoardTypes.swift`).
    #[test]
    fn the_app_gets_plain_json() {
        let mut board = Board::default();
        for _ in 0..2 {
            report(&mut board, "trigkey", vec![checkout("app", "a2")], 100);
            report(&mut board, "mac", vec![Checkout { ahead: 1, behind: 2, ..checkout("app", "a2") }], 100);
        }
        let mut ask = |op: &str| {
            let ask = serde_json::from_str(&format!(r#"{{"by":{{"kind":"you"}},"op":{op}}}"#)).unwrap();
            serde_json::to_string(&board.apply(ask, "trigkey", 200).reply).unwrap()
        };
        assert_eq!(
            ask(r#"{"op":"repos"}"#),
            concat!(
                r#"{"reply":"repos","repos":[{"name":"app","origin":"github.com/o/app","checkouts":["#,
                r#"{"machine":"mac","name":"app","branch":"main","state":"split","text":"split: 1 commit here, 2 on origin","seen":100,"since":100,"fix":true},"#,
                r#"{"machine":"trigkey","name":"app","branch":"main","state":"level","text":"level with origin","seen":100,"since":0,"fix":false}]}]}"#
            )
        );
        assert_eq!(
            ask(r#"{"op":"repos_fix","repo":"app","machine":"mac"}"#),
            r#"{"reply":"started","id":1,"machine":"mac","session":"task-1"}"#
        );
    }

    /// Nothing says that a new task can always be started. When it cannot, it
    /// would stay open, and block each later fix of that checkout.
    #[test]
    fn a_fix_that_does_not_start_leaves_no_task() {
        let mut board = Board::default();
        for _ in 0..2 {
            report(&mut board, "trigkey", vec![checkout("app", "a2")], 100);
            report(&mut board, "mac", vec![Checkout { ahead: 1, ..checkout("app", "a2") }], 100);
        }
        let task = |title: &str| NewTask {
            title: title.into(),
            body: String::new(),
            project: None,
            for_: None,
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
            choices: vec![],
            questions: vec![],
        };
        board.apply(crate::board::Ask { by: you(), op: Op::Add { task: task("Old") } }, "trigkey", 100);
        board.tasks[0].status = Status::Done { at: 100 };
        // A board whose count is wrong: the new task's number is the old one's.
        board.next_task = 0;
        let before = board.tasks.clone();
        let out =
            board.apply(crate::board::Ask { by: you(), op: Op::ReposFix { repo: "app".into(), machine: "mac".into() } }, "trigkey", 200);
        assert!(matches!(out.reply, Reply::Error { .. }), "{:?}", out.reply);
        assert_eq!(board.tasks, before);
    }

    #[test]
    fn fix_starts_one_agent_on_that_machine() {
        let mut board = Board::default();
        let changed = Checkout { behind: 23, changed: 1, ..checkout("app", "a2") };
        for _ in 0..2 {
            report(&mut board, "trigkey", vec![checkout("app", "a2")], 100);
            report(&mut board, "mac", vec![changed.clone()], 100);
        }
        let fix = |board: &mut Board, by: Caller, on: &str| {
            board.apply(crate::board::Ask { by, op: Op::ReposFix { repo: "app".into(), machine: on.into() } }, "trigkey", 200)
        };
        let error = |out: Outcome| match out.reply {
            Reply::Error { error } => error,
            other => panic!("{other:?}"),
        };
        let agent = Caller::Agent { session: "x".into(), claude_session: String::new(), project: "app".into(), cwd: String::new() };
        assert!(error(fix(&mut board, agent, "mac")).contains("only the owner"));
        assert!(error(fix(&mut board, you(), "trigkey")).contains("is level"));
        assert!(error(fix(&mut board, you(), "nowhere")).contains("no checkout"));
        let late = crate::board::Ask { by: you(), op: Op::ReposFix { repo: "app".into(), machine: "mac".into() } };
        assert!(error(board.apply(late, "trigkey", 100 + AWAY)).contains("off or asleep"));
        assert!(!board.repo_views(100 + AWAY)[0].checkouts[0].fix && board.repo_views(99 + AWAY)[0].checkouts[0].fix);
        report(&mut board, "mac", vec![Checkout { blind: true, why: "no login".into(), ..changed.clone() }], 100);
        assert!(error(fix(&mut board, you(), "mac")).contains("cannot fetch from origin (no login)"));
        assert!(!board.repo_views(100)[0].checkouts[0].fix);
        report(&mut board, "mac", vec![changed.clone()], 100);
        assert!(board.tasks.is_empty());

        let out = fix(&mut board, you(), "mac");
        assert_eq!(out.reply, Reply::Started { id: 1, machine: "mac".into(), session: "task-1".into(), with: vec![] });
        assert!(matches!(&out.action, Some(Action::Start { machine, .. }) if machine == "mac"), "{:?}", out.action);
        let task = &board.tasks[0];
        assert!(task.body.contains("23 commits behind, 1 file changed") && task.body.contains("wip/mac-<topic>"), "{}", task.body);
        assert_eq!((task.project.as_str(), task.for_.to_string()), ("app", "mac/task-1".to_string()), "no other machine takes it");
        assert!(matches!(task.status, Status::Starting { .. }));
        assert!(error(fix(&mut board, you(), "mac")).contains("#1 does that already"));
        let view = &board.repo_views(210)[0].checkouts[0];
        assert_eq!((view.task, view.fix), (Some(1), false));
    }
}
