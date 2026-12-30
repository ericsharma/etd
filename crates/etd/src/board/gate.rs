//! A request on the Board's machine: owner-only changes wait for the app's
//! Confirm, the others are made; then what they ask for outside the Board.
use et_proto::board::{Action, Ask, Board, Caller, Change, Op, Reply};
use iroh::Endpoint;
use tracing::warn;

use super::changes::changes;
use super::dispatch::{end, start, wake, Begun, By, Woke};
use super::git::merge;
use super::store::{push_all, send_live, store, Store};
use crate::config::{self, Paths};
use crate::local::Connections;

/// What `apply` needs to act outside the Board (T4).
pub(super) struct Here<'a> {
    pub(super) endpoint: &'a Endpoint,
    pub(super) paths: &'a Paths,
    pub(super) connections: &'a Connections,
    pub(super) own: &'a str,
}

/// Owner-only changes from a shell wait for the app (Board #41,
/// et-proto `confirm`): kept as pending and pushed with Confirm and Deny.
/// The app's Confirm makes the change; only the app answers.
pub(super) async fn gate(here: &Here<'_>, mut ask: Ask, machine: &str, app: bool) -> Reply {
    if let Err(e) = store(here.paths).ready().await {
        return Reply::Error { error: format!("{e:#}") };
    }
    // A delivery's pictures go into files here, never into the record or a
    // change that waits for Confirm (Board #449).
    if let Err(e) = super::shots::keep(here.paths, &mut ask) {
        return Reply::Error { error: format!("{e:#}") };
    }
    match ask.op {
        Op::Confirm { id, yes, what, text } if app => confirm(here, id, yes, what.as_deref(), text.as_deref()).await,
        _ => apply(here, ask, machine, app).await,
    }
}

/// The app's answer to pending change `id`, for which it showed `what` and
/// `text`: Confirm makes it now.
async fn confirm(here: &Here<'_>, id: u32, yes: bool, what: Option<&str>, text: Option<&str>) -> Reply {
    let store = store(here.paths);
    let now = config::now_secs();
    let held = {
        let mut board = store.board.lock().await;
        let saved = store.mutate(&mut board, |board| {
            let held = board.shown(id, what, text).and_then(|()| board.answer(id, yes, now));
            let answered = held.is_ok();
            (held, answered)
        });
        match saved {
            Ok(held) => held,
            // Not made: after a restart, a second Confirm would make it again.
            Err(e) => return Reply::Error { error: format!("{e:#}; nothing changed") },
        }
    };
    match held {
        Err(error) => Reply::Error { error },
        Ok(None) => Reply::Ok,
        Ok(Some((ask, machine))) => {
            let reply = apply(here, ask, &machine, true).await;
            let mut board = store.board.lock().await;
            // The change is made, saved here or not: the shell hears it.
            board.answered(id, reply.clone(), config::now_secs());
            if let Err(e) = store.write(&board) {
                warn!("board: not saved: {e:#}");
            }
            reply
        }
    }
}

/// Applies `ask` here, where the Board is kept, or holds it for the app's
/// Confirm, under one lock (Board #236); then does what it asks outside the
/// Board (start an agent, wake one). `app`: the owner in the app asks it.
async fn apply(here: &Here<'_>, ask: Ask, machine: &str, app: bool) -> Reply {
    let store = store(here.paths);
    let out = {
        let mut board = store.board.lock().await;
        let now = config::now_secs();
        match store.request(&mut board, ask, machine, app, now) {
            Ok((out, events, changed)) => {
                send_live(&store, events);
                if changed {
                    store.changed.notify_one(); // the dispatcher looks again
                }
                out
            }
            Err(e) => {
                warn!("board: {e:#}");
                return Reply::Error { error: format!("{e:#}") };
            }
        }
    };
    push_all(&store, out.pushes);
    match out.action {
        None => out.reply,
        Some(Action::Merge { id, machine, project, branch, at, tip }) => {
            merge(here, &store, id, (&machine, &project, &branch), at, &tip).await
        }
        Some(Action::Changes { known, commit, since }) => changes(here, &store, *known, &commit, &since).await,
        Some(Action::Shot { hash, kind }) => super::shots::read(here.paths, &hash, &kind),
        // Not now: the machine that reported a push does not wait for it.
        Some(Action::Sync { asks }) => {
            if let Some(tx) = store.syncs.get() {
                asks.into_iter().for_each(|ask| drop(tx.send(ask)));
            }
            out.reply
        }
        Some(action) => act(here, &store, action, out.reply).await,
    }
}

/// An owner's change made by etd itself (after a start or a merge). Not
/// saved: not made, and the answer is that error.
pub(super) async fn as_owner(here: &Here<'_>, store: &Store, id: u32, change: Change) -> et_proto::board::Outcome {
    as_owner_if(here, store, id, change, |_| true).await.expect("always")
}

/// `as_owner`, if the Board is still as `ok` wants it; else None.
pub(super) async fn as_owner_if(
    here: &Here<'_>,
    store: &Store,
    id: u32,
    change: Change,
    ok: impl Fn(&Board) -> bool,
) -> Option<et_proto::board::Outcome> {
    make_if(store, id, |board| by_owner(board, here.own, id, change), ok).await
}

/// What etd itself does to task `id` (`make`), saved, if the Board is still
/// as `ok` wants it; else None.
pub(super) async fn make_if(
    store: &Store,
    id: u32,
    make: impl FnOnce(&mut Board) -> et_proto::board::Outcome,
    ok: impl Fn(&Board) -> bool,
) -> Option<et_proto::board::Outcome> {
    let saved = {
        let mut board = store.board.lock().await;
        if !ok(&board) {
            return None;
        }
        store.mutate(&mut board, |board| {
            let out = make(board);
            let changed = out.changed;
            (out, changed)
        })
    };
    Some(match saved {
        Ok(out) => {
            store.changed.notify_one();
            push_all(store, out.pushes.clone());
            out
        }
        Err(e) => {
            warn!("board: #{id}: {e:#}");
            let reply = Reply::Error { error: format!("#{id}: {e:#}") };
            et_proto::board::Outcome { reply, pushes: vec![], changed: false, action: None }
        }
    })
}

pub(super) fn by_owner(board: &mut Board, own: &str, id: u32, change: Change) -> et_proto::board::Outcome {
    board.apply(Ask { by: Caller::You { project: String::new() }, op: Op::Change { id, change } }, own, config::now_secs())
}

/// Wake and Start: typed into an agent's session, or a new session.
pub(super) async fn act(here: &Here<'_>, store: &Store, action: Action, reply: Reply) -> Reply {
    match action {
        Action::Wake { machine, session } => {
            let (wake, woke) = wake(here, store, &machine, &session, config::now_secs()).await;
            match reply {
                Reply::Told { id, to, .. } => Reply::Told { id, to, wake },
                // A revision: the task says why its agent does not begin now.
                Reply::Changed { task } if woke != Woke::Typed => {
                    match as_owner(here, store, task.id, Change::Note { text: wake }).await.reply {
                        Reply::Changed { task } => Reply::Changed { task },
                        _ => Reply::Changed { task },
                    }
                }
                other => other,
            }
        }
        Action::Start { id, machine, session, resume } => match start(here, store, id, &machine, &session, &resume, By::Owner).await {
            Ok(Begun::Started) => reply,
            // `changed`, which every app and etd knows: the task says that it waits.
            Ok(Begun::Waits(task)) => Reply::Changed { task: *task },
            Err(e) => {
                let now = store.board.lock().await.tasks.iter().find(|t| t.id == id).map_or("gone", |t| t.status.word());
                let now = if now == "open" { "open again" } else { now };
                Reply::Error { error: format!("{e}; #{id} is {now}") }
            }
        },
        Action::End { machine, session } => {
            if let Err(e) = end(here, store, &machine, &session).await {
                warn!("board: {machine}/{session} was not ended: {e:#}");
            }
            reply
        }
        Action::Merge { .. } | Action::Sync { .. } | Action::Changes { .. } | Action::Shot { .. } => reply,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use et_proto::board::{NewTask, Status, Who};
    use et_proto::confirm::owner;
    use tokio::sync::mpsc;

    use super::super::dispatch::round;
    use super::super::store::{live_tick, load};
    use super::super::testing::board_file;
    use super::*;

    /// Board #236: a task delivered between the look (does it need Confirm?)
    /// and the change is not done without the review. The Board's lock goes
    /// to who waits longest, so the delivery gets every place between them.
    #[tokio::test]
    async fn gate_rechecks_needs_confirm_under_lock() {
        for turn in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let (paths, _) = board_file(dir.path());
            let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
            let connections = Connections::default();
            let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: "hub" };
            let store = store(&paths);
            let you = || Caller::You { project: String::new() };
            let worker = || Caller::Agent { session: "a".into(), claude_session: String::new(), project: "p".into(), cwd: "/p".into() };
            let change = |by, change| Ask { by, op: Op::Change { id: 1, change } };

            let mut board = store.board.lock().await;
            let task = NewTask {
                title: "Fix it".into(),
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
            board.apply(Ask { by: you(), op: Op::Add { task } }, "hub", 1);
            let shell = gate(&here, change(you(), Change::Done { note: String::new(), delivery: None }), "hub", false);
            let deliver = async {
                for _ in 0..turn {
                    drop(store.board.lock().await);
                }
                let mut board = store.board.lock().await;
                board.apply(change(worker(), Change::Claim), "hub", 2);
                board.apply(change(worker(), Change::Deliver { note: "abc1234".into(), tip: String::new(), delivery: None }), "hub", 2);
                board.tasks[0].status.word()
            };
            let (reply, delivered, ()) = tokio::join!(shell, deliver, async { drop(board) });
            let end = store.board.lock().await.tasks[0].status.word();
            // Done while it was open, or in review until the owner's Confirm.
            assert_eq!(end, delivered, "turn {turn}: {reply:?}");
            assert_eq!(end == "review", matches!(reply, Reply::Pending { .. }), "turn {turn}: {reply:?}");
        }
    }

    /// Board #255: what is not saved is not there, and asks for nothing: no
    /// push, no start. Once it can be saved, all of it happens.
    #[tokio::test]
    async fn failed_write_rolls_back_in_memory_state_in_apply_gate_and_autopilot() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, file) = board_file(dir.path());
        let store = store(&paths);
        let (tx, mut pushes) = mpsc::unbounded_channel();
        assert!(store.pushes.set(tx).is_ok());
        let (tx, mut activities) = mpsc::unbounded_channel();
        assert!(store.activities.set(tx).is_ok());
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        let connections = Connections::default();
        let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: "hub" };
        let now = config::now_secs();
        let worker = || Caller::Agent { session: "a".into(), claude_session: "u1".into(), project: String::new(), cwd: "/p".into() };
        let add = |title: &str, for_| {
            let title = title.into();
            Op::Add {
                task: NewTask {
                    title,
                    body: String::new(),
                    project: None,
                    for_: Some(for_),
                    after: vec![],
                    refs: vec![],
                    needs: vec![],
                    anyway: true,
                    choices: vec![],
                    questions: vec![],
                },
            }
        };
        // #1: for Autopilot, by an approval. #2: waits for the laptop.
        {
            let mut board = store.board.lock().await;
            let mut ask = |by, op| board.apply(Ask { by, op }, "hub", now);
            ask(owner(), add("one", Who::Anyone));
            ask(owner(), add("two", Who::You));
            ask(owner(), Op::AutopilotSet { on: true });
            ask(owner(), Op::Allow { project: "p".into(), for_: None, per_day: 1, until: None, on: vec![] });
            let window = |used| Some(et_proto::autopilot::Window { used, resets: None });
            let (error, projects) = (String::new(), vec!["p".to_string()]);
            ask(owner(), Op::Capacity { five_hour: window(1.0), weekly: window(1.0), error, limited_until: 0, projects, abilities: None });
            board.tasks[0].project = "p".into();
            board.tasks[1].status =
                Status::Waiting { machine: "laptop".into(), session: "task-2".into(), since: now, resume: String::new() };
            store.write(&board).unwrap();
        }
        store.back.lock().unwrap().insert("laptop".into());
        let before = store.board.lock().await.clone();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();

        // apply: an agent asks (it would be seen, and push); gate: a shell's start.
        // Not `working`: a typed prompt would keep Autopilot off this machine.
        let seen = || Op::Seen { state: "needs-you".into(), about: String::new(), messages: false };
        for (by, op) in
            [(worker(), add("for you", Who::You)), (worker(), seen()), (owner(), Op::Start { id: 1, on: "hub".into(), with: vec![] })]
        {
            let Reply::Error { error } = gate(&here, Ask { by, op }, "hub", false).await else { panic!("it was saved") };
            assert!(error.contains("not saved"), "{error}");
            assert_eq!(*store.board.lock().await, before);
        }
        // The dispatcher.
        assert!(round(&store, now).await.is_err());
        assert_eq!(*store.board.lock().await, before);
        assert_eq!(store.back.lock().unwrap().iter().collect::<Vec<_>>(), ["laptop"]);
        // etd's own changes.
        let out = as_owner(&here, &store, 2, Change::Done { note: String::new(), delivery: None }).await;
        assert!(matches!(out.reply, Reply::Error { .. }), "{:?}", out.reply);
        live_tick(&paths).await;
        assert_eq!(*store.board.lock().await, before);
        assert!(pushes.try_recv().is_err() && activities.try_recv().is_err(), "nothing was sent");

        std::fs::remove_dir(&file).unwrap();
        gate(&here, Ask { by: worker(), op: seen() }, "hub", false).await;
        assert_eq!(activities.try_recv().unwrap().event, "start");
        let round = round(&store, now).await.unwrap();
        assert_eq!((round.starts.len(), round.waited.len()), (1, 1));
        assert!(store.back.lock().unwrap().is_empty());
        let board = store.board.lock().await;
        assert_eq!(board.autopilot.approvals[0].starts.len(), 1, "one start of the day's one");
        assert_eq!(load(&file).unwrap(), *board, "the file has what is in memory");
    }

    /// A task's date came while the Board's machine was off (Board #450):
    /// its first round brings it back, saved, with one push; the next none.
    #[tokio::test]
    async fn a_date_that_came_while_the_boards_machine_was_off_brings_the_task_back_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("board.json");
        let store = Store::open(file.clone());
        let now = config::now_secs();
        {
            let mut board = store.board.lock().await;
            let task = NewTask { title: "Renew it".into(), for_: Some(Who::You), ..serde_json::from_str(r#"{"title":""}"#).unwrap() };
            board.apply(Ask { by: owner(), op: Op::Add { task } }, "hub", now - 3 * 86400);
            let later = Change::Later { why: String::new(), until: now - 86400 };
            let out = board.apply(Ask { by: owner(), op: Op::Change { id: 1, change: later } }, "hub", now - 2 * 86400);
            assert!(matches!(out.reply, Reply::Changed { .. }), "{:?}", out.reply);
            store.write(&board).unwrap();
        }
        let first = round(&store, now).await.unwrap();
        assert_eq!(first.pushes.iter().map(|p| p.body.as_str()).collect::<Vec<_>>(), ["#1 is back: Renew it"]);
        assert_eq!(load(&file).unwrap().tasks[0].status.word(), "open", "saved");
        assert!(round(&store, now + 120).await.unwrap().pushes.is_empty());
    }

    /// `etd lock run` and `etd agent wait` ask every few seconds.
    #[tokio::test]
    async fn a_poll_does_not_write_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("board.json");
        let store = Store::open(file.clone());
        let mut board = store.board.lock().await;
        let ask = |board: &mut Board, session: &str, now: u64| {
            let by = Caller::Agent { session: session.into(), claude_session: String::new(), project: String::new(), cwd: String::new() };
            let op = Op::Lock { name: "deploy".into(), token: session.into(), label: String::new(), keep: false };
            store.request(board, Ask { by, op }, "mac", false, now).unwrap();
        };
        ask(&mut board, "a", 100);
        ask(&mut board, "b", 100);
        // Its inode: each save is a new file.
        let inode = || std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&file).unwrap());
        let (saved, before) = (std::fs::read(&file).unwrap(), inode());
        for now in (103..160).step_by(3) {
            ask(&mut board, "b", now);
        }
        assert!(std::fs::read(&file).unwrap() == saved && inode() == before, "written again");
        // The polls count: it is still in line, long after it first asked.
        assert_eq!(board.lock_views(160)[0].waiting.len(), 1);
    }

    /// Board #253: the shell that asked hears the change's own answer, once
    /// it is made, and not `ok` while the agent still starts.
    #[tokio::test]
    async fn pending_stays_pending_while_confirmed_action_runs_then_returns_real_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, file) = board_file(dir.path());
        let store = store(&paths);
        // `mm new` waits for the test, then fails.
        let go = dir.path().join("go");
        let body = format!("[ \"$1\" = new ] || exit 1; echo x >> {0}.at; while [ ! -e {0} ]; do sleep 0.05; done; exit 1", go.display());
        crate::testing::script(dir.path(), "mm", &body);
        let mut env: crate::tmux::Env = std::env::vars().collect();
        env.insert("HOME".into(), dir.path().to_str().unwrap().into());
        env.insert("PATH".into(), format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap()));
        store.env.set(env).unwrap();
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal).bind().await.unwrap();
        let connections = Connections::default();
        let here = Here { endpoint: &endpoint, paths: &paths, connections: &connections, own: "hub" };
        let ask = |op, app| gate(&here, Ask { by: owner(), op }, "hub", app);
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
        ask(Op::Add { task }, false).await;
        let start = || Op::Start { id: 1, on: "hub".into(), with: vec![] };

        // Not saved: not made, and it still waits for the app.
        assert!(matches!(ask(start(), false).await, Reply::Pending { id: 1, .. }));
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let Reply::Error { error } = ask(Op::Confirm { id: 1, yes: true, what: None, text: None }, true).await else {
            panic!("it was made")
        };
        assert!(error.contains("not saved"), "{error}");
        std::fs::remove_dir(&file).unwrap();
        assert_eq!(store.board.lock().await.tasks[0].status, Status::Open);
        assert!(!go.with_extension("at").exists(), "no agent started");

        let polls = async {
            while !go.with_extension("at").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let reply = ask(Op::Pending { id: 1 }, false).await;
            assert!(matches!(reply, Reply::Pending { running: true, .. }), "it starts now: {reply:?}");
            let Reply::Error { error } = ask(Op::Confirm { id: 1, yes: true, what: None, text: None }, true).await else {
                panic!("made twice")
            };
            assert!(error.contains("no change 1 waits"), "{error}");
            std::fs::write(&go, "").unwrap();
        };
        let (made, ()) = tokio::join!(ask(Op::Confirm { id: 1, yes: true, what: None, text: None }, true), polls);
        assert!(matches!(&made, Reply::Error { error } if error.contains("start on hub failed")), "{made:?}");
        assert_eq!(ask(Op::Pending { id: 1 }, false).await, made);

        // `etd task done` writes the plan row from the task in the answer.
        store.board.lock().await.tasks[0].status =
            Status::Review { by: Who::Agent("hub/a".into()), at: 1, delivery: "abc".into(), tip: String::new() };
        let done = Op::Change { id: 1, change: Change::Done { note: String::new(), delivery: None } };
        assert!(matches!(ask(done, false).await, Reply::Pending { id: 2, running: false, .. }));
        ask(Op::Confirm { id: 2, yes: true, what: None, text: None }, true).await;
        assert!(matches!(ask(Op::Pending { id: 2 }, false).await, Reply::Changed { task } if task.status.word() == "done"));
    }
}
