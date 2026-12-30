//! Agents: starting, waking and ending them, what waits for a machine that is
//! off, and the Autopilot dispatcher.
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use et_proto::board::{Action, Board, Change, Cleanup, Push, Status, Task, Who, MAX_TEXT};
use et_proto::waiting::Waited;
use iroh::Endpoint;
use tokio::sync::mpsc;
use tracing::warn;

use super::exec::{exec_on, is_off, output_on, run_on};
use super::gate::{as_owner, by_owner, Here};
use super::git::clean;
use super::store::{push_all, store, Store};
use super::{hub, own_name};
use crate::config::{self, Paths};
use crate::local::Connections;

/// A script that ends a session (up to 10 s, `end_script`) or starts one,
/// after a dial of up to 15 s.
const START_TIMEOUT: Duration = Duration::from_secs(45);

/// How long a machine may take to fetch one repository.
const SYNC_TIMEOUT: Duration = Duration::from_secs(90);

/// On the Board's machine: a machine saw origin move (someone pushed), so the
/// others with that repository fetch it now (`etd repos sync`). Each on its
/// own: a machine that is off holds up no other, and catches up when it is back.
pub async fn syncs(endpoint: Endpoint, paths: Paths, connections: Arc<Connections>) {
    let store = store(&paths);
    let (tx, mut rx) = mpsc::unbounded_channel();
    if store.syncs.set(tx).is_err() {
        return;
    }
    while let Some((machine, name)) = rx.recv().await {
        if !et_proto::board::session_ok(&machine) || !et_proto::board::session_ok(&name) {
            continue;
        }
        let (endpoint, paths, connections, store) = (endpoint.clone(), paths.clone(), connections.clone(), store.clone());
        tokio::spawn(async move {
            let Ok(own) = own_name(&paths, endpoint.id()) else { return };
            let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: &own };
            let said = exec_on(&here, &store, &machine, &format!("etd repos sync '{name}'"), SYNC_TIMEOUT).await;
            tracing::debug!("repos: asked {machine} to fetch {name}: {said:?}");
        });
    }
}

/// A shell script that ends this machine's manymux `session` (SIGHUP to
/// its processes) and waits until it is gone. No such session: done.
pub(crate) fn end_script(session: &str) -> String {
    format!(
        "if mm kill -- {session} >/dev/null 2>&1; then\n\
         i=0\n\
         while {}; do\n\
         i=$((i + 1)); [ $i -ge 20 ] && {{ echo '{session} still runs 10 s after SIGHUP'; exit 1; }}\n\
         sleep 0.5\n\
         done\n\
         fi",
        runs_script(session)
    )
}

/// A shell test: this machine's manymux has `session` (the name as it is,
/// not a pattern).
pub(super) fn runs_script(session: &str) -> String {
    format!("mm ls local 2>/dev/null | awk 'NR > 1 {{ print $1 }}' | grep -Fqx -- {session}")
}

/// Ends `session` on `machine`; its agent is gone on the Board.
pub(super) async fn end(here: &Here<'_>, store: &Store, machine: &str, session: &str) -> anyhow::Result<()> {
    if !et_proto::board::session_ok(machine) || !et_proto::board::session_ok(session) {
        bail!("{machine}/{session}: not a safe machine or session name");
    }
    output_on(here, store, machine, &end_script(session), START_TIMEOUT).await?;
    let mut board = store.board.lock().await;
    store.mutate(&mut board, |board| ((), board.ended(machine, session)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Woke {
    Typed,
    /// The machine is off: when it is back.
    Waits,
    No,
}

/// Types the wake line into `session` on `machine`; if that machine is off,
/// the wake waits until it is back, from `since`. What it did, also in words.
pub(super) async fn wake(here: &Here<'_>, store: &Store, machine: &str, session: &str, since: u64) -> (String, Woke) {
    if !et_proto::board::session_ok(machine) || !et_proto::board::session_ok(session) {
        return (format!("not woken: {machine}/{session}: not a safe machine or session name"), Woke::No);
    }
    match run_on(here, store, machine, &format!("etd hook wake {session}")).await {
        Ok(()) => (format!("woken: typed a line into {machine}/{session}"), Woke::Typed),
        Err(e) if is_off(&e) => {
            let mut board = store.board.lock().await;
            match store.mutate(&mut board, |board| (board.wait_wake(machine, session, since), true)) {
                Ok(()) => (format!("{machine} is off or asleep: {machine}/{session} is woken when it is back (for 24 h)"), Woke::Waits),
                Err(e) => (format!("not woken: {machine} is off or asleep, and {e:#}"), Woke::No),
            }
        }
        Err(e) => (format!("not woken: {e:#}"), Woke::No),
    }
}

/// Who asked for a start: what happens when it fails.
#[derive(Clone, Copy)]
pub(super) enum By {
    /// The owner, now. Machine off: the start waits.
    Owner,
    /// Autopilot chooses its machine itself: it never waits, and a failure
    /// blocks the task (else the dispatcher would try again and again).
    Autopilot,
    /// The owner, `since`: it waited for the machine.
    Queue { since: u64 },
}

pub(super) enum Begun {
    Started,
    /// The machine is off: the task waits for it (Board #122).
    Waits(Box<Task>),
}

/// Starts the agent of task `id` (claimed for it already) in a new manymux
/// session on `machine`. One agent at a time: an earlier session of the task
/// (on any machine, and a leftover `session` there) ends first; one that
/// cannot be ended stops the start. If `machine` is off, the start waits for
/// it. On another failure the task is open again, or blocked (`By`).
/// A child agent's (Board #119) never waits, because its parent waits for the
/// answer: it is dropped, and its parent reads why now; blocked when it starts
/// again for a revision: then its parent is told.
pub(super) async fn start(
    here: &Here<'_>,
    store: &Store,
    id: u32,
    machine: &str,
    session: &str,
    resume: &str,
    by: By,
) -> Result<Begun, String> {
    // Not in a worktree that is being removed (`clean`).
    let _tree = store.tree(id).await;
    let agent = Who::Agent(format!("{machine}/{session}"));
    let claim = claimed(&*store.board.lock().await, id, &agent);
    if claim.is_none() {
        return Err(format!("#{id} changed before its agent started"));
    }
    let Err(failed) = start_once(here, store, id, machine, session, resume).await else { return Ok(Begun::Started) };
    let since = match by {
        By::Queue { since } => Some(since),
        _ => None,
    };
    let mut board = store.board.lock().await;
    if claimed(&board, id, &agent) != claim {
        // It moved on during the dial (reopened, started elsewhere, done):
        // not this start's any more (Board #150).
        return Err(failed.why);
    }
    let child = board.tasks.iter().any(|t| t.id == id && t.parent.is_some());
    // The tasks it was to do after `id` (Board #220) never wait: they are
    // open again with `id`'s reason.
    let with = with_of(&board, id, &agent);
    if failed.off && !child && !matches!(by, By::Autopilot) && with.is_empty() {
        let waits = store.mutate(&mut board, |board| {
            let task = board.wait_start(id, machine, session, resume, since, config::now_secs());
            let changed = task.is_some();
            (task, changed)
        });
        if let Some(task) = waits.map_err(|e| format!("{}; {e:#}", failed.why))? {
            return Ok(Begun::Waits(Box::new(task)));
        }
    }
    // What the machine printed can be longer than a note may be.
    let why: String = failed.why.chars().take(MAX_TEXT / 2).collect();
    let changes = if child && resume.is_empty() {
        vec![Change::Drop { note: why.clone() }]
    } else if child || matches!(by, By::Autopilot) {
        vec![Change::Block { why: why.clone() }]
    } else {
        vec![Change::Note { text: why.clone() }, Change::Reopen]
    };
    // Under the same lock as the look above.
    let saved = store.mutate(&mut board, |board| {
        let mut pushes = vec![];
        for change in changes {
            pushes.extend(by_owner(board, here.own, id, change).pushes);
        }
        for w in with {
            for change in [Change::Note { text: why.clone() }, Change::Reopen] {
                pushes.extend(by_owner(board, here.own, w, change).pushes);
            }
        }
        if child && resume.is_empty() {
            board.child_told(id);
        }
        (pushes, true)
    });
    drop(board);
    // Not saved: it is still starting, and `tidy` blocks it in `START_GRACE`.
    let mut pushes = saved.map_err(|e| format!("{why}; {e:#}"))?;
    store.changed.notify_one();
    if since.is_some() {
        // Nobody looks at the answer of a start asked for hours ago.
        pushes.push(Push::new(&Who::You, format!("#{id} is open again: {why}"), Some(id)));
    }
    push_all(store, pushes);
    Err(why)
}

/// Since when task `id` is `agent`'s, starting or doing: one start's claim.
fn claimed(board: &Board, id: u32, agent: &Who) -> Option<u64> {
    match &board.tasks.iter().find(|t| t.id == id)?.status {
        Status::Starting { by, since, .. } | Status::Doing { by, since } if by == agent => Some(*since),
        _ => None,
    }
}

/// The other tasks that the start of `id` claimed for `agent` and that it
/// has not begun (`Start`'s `with`, Board #220).
fn with_of(board: &Board, id: u32, agent: &Who) -> Vec<u32> {
    let Some(lead) = board.tasks.iter().find(|t| t.id == id) else { return vec![] };
    let starting = |t: &Task| matches!(&t.status, Status::Starting { by, .. } if by == agent);
    lead.status.with().iter().copied().filter(|w| board.tasks.iter().any(|t| t.id == *w && starting(t))).collect()
}

/// Task `id` is a child agent's (Board #119).
async fn is_child(store: &Store, id: u32) -> bool {
    store.board.lock().await.tasks.iter().any(|t| t.id == id && t.parent.is_some())
}

/// Before a child agent starts: the hooks of an etd that does not know child
/// agents would leave it waiting at its prompt, with no answer to its parent.
const CHILD_CHECK: &str = "etd agent help >/dev/null 2>&1 || { echo 'its etd is older than child agents: update it'; exit 1; }\n";

struct NotStarted {
    why: String,
    /// `machine` is off or asleep.
    off: bool,
}

async fn start_once(here: &Here<'_>, store: &Store, id: u32, machine: &str, session: &str, resume: &str) -> Result<(), NotStarted> {
    // They go into the script below (Board #250).
    let safe = |name: &str| et_proto::board::session_ok(name);
    if !safe(machine) || !safe(session) || !(resume.is_empty() || safe(resume)) {
        let why = format!("{machine}/{session}: not a safe machine or session name, or Claude session id {resume:?}");
        return Err(NotStarted { why, off: false });
    }
    let earlier = store.board.lock().await.earlier_sessions(id);
    for (m, s) in earlier.iter().filter(|(m, _)| m != machine) {
        let why = |e| format!("an earlier session of #{id}, {m}/{s}, was not ended: {e:#}");
        end(here, store, m, s).await.map_err(|e| NotStarted { why: why(e), off: false })?;
    }
    // Gone before the new session can report under the same name.
    let agent = format!("{machine}/{session}");
    let before = {
        let mut board = store.board.lock().await;
        let before = board.agents.get(&agent).map(|a| a.state.clone());
        store
            .mutate(&mut board, |board| ((), earlier.iter().any(|(m, s)| m == machine && board.ended(m, s))))
            .map_err(|e| NotStarted { why: format!("not started: {e:#}"), off: false })?;
        before
    };
    // A login shell finds etd and claude; `local`: this machine's node.
    let resume = if resume.is_empty() { String::new() } else { format!(" --resume {resume}") };
    let (check, command) = if is_child(store, id).await { (CHILD_CHECK, "agent") } else { ("", "task") };
    let script = format!("{check}{}\nmm new -d -n {session} local \"$SHELL\" -lc 'etd {command} work {id}{resume}'", end_script(session));
    let Err(e) = output_on(here, store, machine, &script, START_TIMEOUT).await else { return Ok(()) };
    // No answer in time, but the script went on there: does the agent run?
    if e.downcast_ref::<tokio::time::error::Elapsed>().is_some() && run_on(here, store, machine, &runs_script(session)).await.is_ok() {
        return Ok(());
    }
    let off = is_off(&e);
    if let (true, Some(state)) = (off, before) {
        // Nothing ended there: a start on another machine must still see it.
        let restore = |board: &mut Board| board.agents.get_mut(&agent).map(|a| a.state = state).is_some();
        store.mutate_quietly(restore).await;
    }
    Err(NotStarted { why: format!("start on {machine} failed: {e:#}"), off })
}

/// `machine` sent a request, so it is on: the dispatcher looks at what waits
/// for it (Board #122).
pub(super) async fn came_back(store: &Store, machine: &str) {
    if store.board.lock().await.waits_for(machine, config::now_secs()) {
        store.back.lock().unwrap().insert(machine.to_string());
        store.changed.notify_one();
    }
}

/// Starts and wakes what waited for the machines that are back. Returns
/// those that could not be reached all the same: their work waits on.
async fn start_waited(here: &Here<'_>, store: &Store, waited: Vec<Waited>) -> BTreeSet<String> {
    let mut off = BTreeSet::new();
    for Waited { action, since } in waited {
        match action {
            Action::Start { id, machine, session, resume } => {
                if off.contains(&machine) {
                    // Not another 15 s for a machine that just did not answer.
                    let now = config::now_secs();
                    let waits = |board: &mut Board| board.wait_start(id, &machine, &session, &resume, Some(since), now).is_some();
                    store.mutate_quietly(waits).await;
                    continue;
                }
                match start(here, store, id, &machine, &session, &resume, By::Queue { since }).await {
                    Ok(Begun::Started) => {
                        tracing::info!("board: #{id} started on {machine}, which is back");
                        let text = format!("{machine} is back: started there ({session})");
                        as_owner(here, store, id, Change::Note { text }).await;
                    }
                    Ok(Begun::Waits(_)) => {
                        tracing::info!("board: #{id} waits on: {machine} did not answer");
                        off.insert(machine);
                    }
                    Err(e) => warn!("board: #{id}: {e}"),
                }
            }
            Action::Wake { machine, session } => {
                if off.contains(&machine) {
                    let waits = |board: &mut Board| {
                        board.wait_wake(&machine, &session, since);
                        true
                    };
                    store.mutate_quietly(waits).await;
                    continue;
                }
                let (said, woke) = wake(here, store, &machine, &session, since).await;
                tracing::info!("board: {said}");
                if woke == Woke::Waits {
                    off.insert(machine);
                }
            }
            _ => {}
        }
    }
    off
}

/// What one round of the dispatcher does outside the Board.
pub(super) struct Round {
    pub(super) pushes: Vec<Push>,
    pub(super) waited: Vec<Waited>,
    pub(super) starts: Vec<Action>,
    pub(super) ends: et_proto::children::Ends,
    pub(super) cleanups: Vec<Cleanup>,
}

/// Decides one round of the dispatcher, and saves the Board. Not saved:
/// nothing changed, and the next round decides all of it again.
pub(super) async fn round(store: &Store, now: u64) -> anyhow::Result<Round> {
    let mut board = store.board.lock().await;
    let back = store.back.lock().unwrap().clone();
    let round = store.mutate(&mut board, |board| {
        let (mut pushes, expired) = board.expire_waits(now);
        // Tasks whose date came (Board #450).
        let (returned, came) = board.come_back(now);
        pushes.extend(returned);
        let waited: Vec<Waited> = back.iter().flat_map(|machine| board.back(machine, now)).collect();
        let (starts, changed) = board.dispatch(now);
        // Child agents that ended, or whose parent did (Board #119).
        let ends = board.children(now);
        let cleanups = board.cleanups(now);
        let changed = changed || ends.changed || expired || came || !back.is_empty() || !cleanups.is_empty();
        (Round { pushes, waited, starts, ends, cleanups }, changed)
    })?;
    store.back.lock().unwrap().retain(|machine| !back.contains(machine));
    Ok(round)
}

/// How long after a Board change the dispatcher looks.
pub const BURST: Duration = Duration::from_secs(5);

/// The Autopilot dispatcher (PLAN-autopilot §3.3), on the Board's machine:
/// every 2 minutes and soon after each Board change.
pub async fn autopilot(endpoint: Endpoint, paths: Paths, connections: Arc<Connections>) {
    let store = store(&paths);
    let mut tried = BTreeSet::new();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(120)) => {}
            _ = store.changed.notified() => {
                // Changes come in bursts (a hook, then a claim): one look after.
                tokio::time::sleep(BURST).await;
            }
        }
        let Ok(own) = own_name(&paths, endpoint.id()) else { continue };
        if hub(&paths).as_deref() != Some(own.as_str()) {
            continue;
        }
        let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: &own };
        // It could not be read at the start: again, also when nobody asks.
        if store.ready().await.is_err() {
            continue;
        }
        let Round { pushes, waited, starts, ends, cleanups } = match round(&store, config::now_secs()).await {
            Ok(round) => round,
            Err(e) => {
                warn!("autopilot: {e:#}");
                continue;
            }
        };
        push_all(&store, pushes);
        push_all(&store, ends.pushes);
        // One more try soon for a machine that sent a request but did not
        // answer (a dead connection from before its sleep); then it waits for
        // the next request.
        let off = start_waited(&here, &store, waited).await;
        let again: BTreeSet<String> = off.difference(&tried).cloned().collect();
        if !again.is_empty() {
            store.back.lock().unwrap().extend(again.iter().cloned());
            store.changed.notify_one();
        }
        tried = again;
        carry_out(&here, &store, ends.wakes.into_iter().chain(starts)).await;
        for cleanup in &cleanups {
            clean(&here, &store, cleanup).await;
        }
        super::shots::sweep(&paths, &*store.board.lock().await, config::now_secs());
    }
}

/// The wakes, ends and starts that one round decided.
async fn carry_out(here: &Here<'_>, store: &Store, actions: impl IntoIterator<Item = Action>) {
    for action in actions {
        match action {
            // A parent whose child agent ended. Not woken: it reads the
            // message at its next prompt, or when its machine is back.
            Action::Wake { machine, session } => {
                let (said, _) = wake(here, store, &machine, &session, config::now_secs()).await;
                tracing::info!("child agents: the parent {machine}/{session}: {said}");
            }
            Action::End { machine, session } => match end(here, store, &machine, &session).await {
                Ok(()) => tracing::info!("autopilot: ended {machine}/{session} (it never reported)"),
                Err(e) => warn!("autopilot: {machine}/{session} was not ended: {e:#}"),
            },
            Action::Start { id, machine, session, resume } => {
                match start(here, store, id, &machine, &session, &resume, By::Autopilot).await {
                    Ok(_) => tracing::info!("autopilot: #{id} started on {machine} ({session})"),
                    Err(e) => warn!("autopilot: #{id}: {e}"),
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use et_proto::board::{Ask, Caller, NewTask, Op, Reply};

    use super::super::testing::{board_file, Hub};
    use super::*;

    /// Board #150: a start that fails after its task moved on leaves it alone.
    #[tokio::test]
    async fn a_late_failure_does_not_touch_a_task_that_moved_on() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _) = board_file(dir.path());
        let store = store(&paths);
        // `mm new` waits for the test, then fails.
        let go = dir.path().join("go");
        let body = format!("[ \"$1\" = new ] || exit 1; echo x >> {0}.at; while [ ! -e {0} ]; do sleep 0.05; done; exit 1", go.display());
        crate::testing::script(dir.path(), "mm", &body);
        let mut env: crate::tmux::Env = std::env::vars().collect();
        // A home that exists: a Nix build has none, and `mm new` would never run.
        env.insert("HOME".into(), dir.path().to_str().unwrap().into());
        env.insert("PATH".into(), format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap()));
        store.env.set(env).unwrap();
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        let connections = Connections::default();
        let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: "hub" };
        let agent = |m: &str| Who::Agent(format!("{m}/task-1"));
        let task = NewTask {
            title: "x".into(),
            body: String::new(),
            project: None,
            for_: Some(Who::Anyone),
            after: vec![],
            refs: vec![],
            needs: vec![],
            anyway: false,
            choices: vec![],
            questions: vec![],
        };
        let set = async |status: Status| store.board.lock().await.tasks[0].status = status;
        let status = async || store.board.lock().await.tasks[0].status.clone();
        store.board.lock().await.apply(Ask { by: Caller::You { project: String::new() }, op: Op::Add { task } }, "hub", 1);

        set(Status::Starting { by: agent("hub"), since: 1, with: vec![] }).await;
        let elsewhere = Status::Doing { by: agent("mac"), since: 2 };
        let moves = async {
            while !go.with_extension("at").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            set(elsewhere.clone()).await;
            std::fs::write(&go, "").unwrap();
        };
        let (failed, ()) = tokio::join!(start(&here, &store, 1, "hub", "task-1", "", By::Owner), moves);
        assert!(failed.is_err());
        assert_eq!(status().await, elsewhere, "the other agent keeps it");

        // Still this start's: open again.
        set(Status::Starting { by: agent("hub"), since: 3, with: vec![] }).await;
        assert!(start(&here, &store, 1, "hub", "task-1", "", By::Owner).await.is_err());
        assert_eq!(status().await, Status::Open);
    }

    /// Board #267: what an agent on a machine that is off should read wakes
    /// it when that machine is back: its child's end, and a revision, whose
    /// answer says so.
    #[tokio::test]
    async fn child_wake_queues_when_parent_machine_is_off() {
        let hub = Hub::new().await;
        hub.delivered("hub").await;
        let parent = || Caller::Agent { session: "work".into(), claude_session: "p-1".into(), project: "etd".into(), cwd: String::new() };
        let now = config::now_secs();
        {
            let mut board = hub.store.board.lock().await;
            board.apply(Ask { by: parent(), op: Op::Seen { state: "done".into(), about: String::new(), messages: false } }, "laptop", now);
            let by = Who::Agent("laptop/work".into());
            let parent = et_proto::children::Parent { by, task: None, ended: false, waited: 0, told: false };
            board.tasks[0].parent = Some(parent);
        }
        let ends = round(&hub.store, now).await.unwrap().ends;
        assert_eq!(ends.wakes.len(), 1);
        carry_out(&hub.here(), &hub.store, ends.wakes).await;
        let wake = Action::Wake { machine: "laptop".into(), session: "work".into() };
        let back = hub.store.board.lock().await.back("laptop", now + 60);
        assert_eq!(back.into_iter().map(|w| w.action).collect::<Vec<_>>(), [wake]);

        let hub = Hub::new().await;
        hub.delivered("laptop").await;
        hub.store.board.lock().await.agents.get_mut("laptop/task-1").unwrap().state = "done".into();
        let Reply::Changed { task } = hub.change(1, Change::Revise { text: "and the docs".into(), tip: String::new() }).await else {
            panic!()
        };
        assert!(task.notes.last().unwrap().text.contains("laptop/task-1 is woken when it is back"), "{:?}", task.notes);
    }

    /// Board #220: a failed start opens the tasks it was to do after its own.
    #[tokio::test]
    async fn a_failed_start_opens_its_other_tasks_too() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, _) = board_file(dir.path());
        let store = store(&paths);
        crate::testing::script(dir.path(), "mm", "exit 1");
        let mut env: crate::tmux::Env = std::env::vars().collect();
        env.insert("HOME".into(), dir.path().to_str().unwrap().into());
        env.insert("PATH".into(), format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap()));
        store.env.set(env).unwrap();
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        let connections = Connections::default();
        let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: "hub" };
        let you = || Caller::You { project: String::new() };
        for title in ["one", "two", "three"] {
            let task = NewTask {
                title: title.into(),
                body: String::new(),
                project: None,
                for_: Some(Who::Anyone),
                after: vec![],
                refs: vec![],
                needs: vec![],
                anyway: false,
                choices: vec![],
                questions: vec![],
            };
            store.board.lock().await.apply(Ask { by: you(), op: Op::Add { task } }, "hub", 1);
        }
        let out = store.board.lock().await.apply(Ask { by: you(), op: Op::Start { id: 1, on: "hub".into(), with: vec![2] } }, "hub", 2);
        assert!(matches!(out.reply, Reply::Started { .. }), "{:?}", out.reply);
        let Err(err) = start(&here, &store, 1, "hub", "task-1", "", By::Owner).await else { panic!("it started") };
        let board = store.board.lock().await;
        assert_eq!([&board.tasks[0].status, &board.tasks[1].status], [&Status::Open, &Status::Open]);
        assert_eq!(board.tasks[1].notes.last().map(|n| n.text.as_str()), Some(err.trim()));
        assert_eq!(board.tasks[2].status, Status::Open);
    }

    /// Board #151: the look after a timeout.
    #[test]
    fn runs_script_finds_only_that_session() {
        let dir = tempfile::tempdir().unwrap();
        crate::testing::script(dir.path(), "mm", "printf 'NAME STATE\\ntask-7 busy\\n'");
        let runs = |session: &str| {
            let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
            std::process::Command::new("/bin/sh").args(["-c", &runs_script(session)]).env("PATH", path).status().unwrap().success()
        };
        assert!(runs("task-7"));
        assert!(!runs("task-70") && !runs("task"));
    }

    /// Board #250: `.` in a name is a dot, not any character, and the name
    /// comes after `--`.
    #[test]
    fn end_script_ends_only_that_session() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("kill");
        let mm = format!("case $1 in kill) echo \"$*\" > {}; exit 0;; ls) printf 'TARGET TITLE\\naxb x\\n';; esac", log.display());
        crate::testing::script(dir.path(), "mm", &mm);
        let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
        let started = std::time::Instant::now();
        let out = std::process::Command::new("/bin/sh").args(["-c", &end_script("a.b")]).env("PATH", path).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        assert!(started.elapsed() < Duration::from_secs(5), "it waited for axb");
        assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), "kill -- a.b");
    }
}
