//! The record on its machine: the file, its lock, and what the Board pushes.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use anyhow::{bail, Context};
use et_proto::board::{ActivityEvent, Ask, Board, Push, Reply};
use et_proto::Note;
use tokio::sync::{mpsc, Mutex};
use tracing::warn;

use crate::config::{self, Paths};

/// A Board push for this machine's push command: `ETD_TASK`, `ETD_CONFIRM` and
/// `ETD_CATEGORY` besides the note (events::deliver_with).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardPush {
    pub note: Note,
    pub task: Option<u32>,
    pub category: &'static str,
    /// The pending change a `confirm` push asks about (Board #41).
    pub confirm: Option<u32>,
}

impl BoardPush {
    pub fn extra(&self) -> Vec<(&'static str, String)> {
        let mut extra = vec![];
        if let Some(task) = self.task {
            extra.push(("ETD_TASK", task.to_string()));
        }
        if !self.category.is_empty() {
            extra.push(("ETD_CATEGORY", self.category.to_string()));
        }
        if let Some(id) = self.confirm {
            extra.push(("ETD_CONFIRM", id.to_string()));
        }
        extra
    }
}

/// The Board of this machine, loaded at first use.
pub(super) struct Store {
    file: PathBuf,
    pub(super) board: Mutex<Board>,
    /// Why the saved Board could not be read, or whose it is: `board` is
    /// empty then, and is not saved over the file (Board #149, #255).
    unread: StdMutex<Option<String>>,
    /// Held while this etd has the Board: another one with the same data
    /// folder would write over its changes.
    lock: StdMutex<Option<config::FileLock>>,
    pub(super) pushes: OnceLock<mpsc::UnboundedSender<BoardPush>>,
    /// Live Activity pushes (T6): only with `$ETD_ACTIVITY_COMMAND`.
    pub(super) activities: OnceLock<mpsc::UnboundedSender<ActivityEvent>>,
    /// The daemon's login environment, for Start and wake on this machine.
    pub(super) env: OnceLock<crate::tmux::Env>,
    /// A Board change: the Autopilot dispatcher looks again (PLAN-autopilot §3.3).
    pub(super) changed: tokio::sync::Notify,
    /// `Action::Sync`: `(machine, checkout)` that must fetch (`syncs`).
    pub(super) syncs: OnceLock<mpsc::UnboundedSender<(String, String)>>,
    /// Machines that sent a request while something waits for them (Board
    /// #122): the dispatcher starts it.
    pub(super) back: StdMutex<BTreeSet<String>>,
    /// The tasks whose branch is being merged (`Merging`).
    merging: StdMutex<BTreeSet<u32>>,
    /// One for each task: held while its worktree is removed, and while its
    /// agent starts, which can be in that worktree.
    trees: StdMutex<HashMap<u32, Arc<Mutex<()>>>>,
}

/// A merge of task `id`'s branch that runs: one at a time (Board #267).
pub(super) struct Merging<'a> {
    store: &'a Store,
    id: u32,
}

impl Drop for Merging<'_> {
    fn drop(&mut self) {
        self.store.merging.lock().unwrap().remove(&self.id);
    }
}

pub(super) fn store(paths: &Paths) -> Arc<Store> {
    // Keyed by file: tests run several machines in one process.
    static STORES: OnceLock<StdMutex<HashMap<PathBuf, Arc<Store>>>> = OnceLock::new();
    let file = paths.board();
    let mut stores = STORES.get_or_init(Default::default).lock().unwrap();
    stores.entry(file.clone()).or_insert_with(|| Arc::new(Store::open(file))).clone()
}

impl Store {
    pub(super) fn open(file: PathBuf) -> Store {
        let store = Store {
            file,
            board: Mutex::default(),
            unread: StdMutex::default(),
            lock: StdMutex::default(),
            pushes: OnceLock::new(),
            activities: OnceLock::new(),
            env: OnceLock::new(),
            changed: tokio::sync::Notify::new(),
            syncs: OnceLock::new(),
            back: StdMutex::default(),
            merging: StdMutex::default(),
            trees: StdMutex::default(),
        };
        match store.read() {
            Ok(board) => Store { board: Mutex::new(board), ..store },
            Err(e) => {
                warn!("board: {e:#}; nothing is saved until it can be read");
                Store { unread: StdMutex::new(Some(format!("{e:#}"))), ..store }
            }
        }
    }

    /// The saved Board, once this etd has the lock on it.
    fn read(&self) -> anyhow::Result<Board> {
        let mut lock = self.lock.lock().unwrap();
        if lock.is_none() {
            let taken = config::FileLock::try_take(&self.file)?;
            *lock = Some(taken.with_context(|| format!("another etd has the Board ({})", self.file.display()))?);
        }
        load(&self.file)
    }

    /// `ask` on the Board, its Live Activity pushes, and whether it is saved.
    /// One that only moved a time on (a poll, a beat) is not, and nobody is
    /// woken for it: the time counts all the same, in memory (Board #278).
    pub(super) fn request(
        &self,
        board: &mut Board,
        ask: Ask,
        machine: &str,
        app: bool,
        now: u64,
    ) -> anyhow::Result<(et_proto::board::Outcome, Vec<ActivityEvent>, bool)> {
        let mut next = board.clone();
        let out = next.request(ask, machine, app, now);
        let events = live(self, &mut next, now);
        let changed = out.changed || !events.is_empty();
        if changed {
            self.write(&next).context("the Board was not saved")?;
        }
        // What an error left half done is dropped.
        if changed || !matches!(out.reply, Reply::Error { .. }) {
            *board = next;
        }
        Ok((out, events, changed))
    }

    /// Changes the Board and saves it, or does neither (Board #255): `change`
    /// works on a copy, which takes the Board's place once it is in the file.
    /// It returns its answer, and whether it changed the Board; if not,
    /// nothing is saved. What it asks for outside the Board (a push, a start)
    /// is done after this is `Ok`, and never on an error.
    pub(super) fn mutate<T>(&self, board: &mut Board, change: impl FnOnce(&mut Board) -> (T, bool)) -> anyhow::Result<T> {
        let mut next = board.clone();
        let (out, changed) = change(&mut next);
        if changed {
            self.write(&next).context("the Board was not saved")?;
            *board = next;
        }
        Ok(out)
    }

    /// `mutate` for a change that nobody waits for: a failure goes to the
    /// log. The dispatcher is not woken.
    pub(super) async fn mutate_quietly(&self, change: impl FnOnce(&mut Board) -> bool) {
        let mut board = self.board.lock().await;
        if let Err(e) = self.mutate(&mut board, |board| ((), change(board))) {
            warn!("board: {e:#}");
        }
    }

    /// None: a merge of that task runs already.
    pub(super) fn merging(&self, id: u32) -> Option<Merging<'_>> {
        // Not `then_some`: it makes the guard first, and its drop would lock
        // `merging` again, and end the merge that runs.
        let free = self.merging.lock().unwrap().insert(id);
        free.then(|| Merging { store: self, id })
    }

    /// Task `id`'s lock in `trees`.
    pub(super) async fn tree(&self, id: u32) -> tokio::sync::OwnedMutexGuard<()> {
        let tree = self.trees.lock().unwrap().entry(id).or_default().clone();
        tree.lock_owned().await
    }

    /// Saves `board`, unless the file holds one that was never read.
    pub(super) fn write(&self, board: &Board) -> anyhow::Result<()> {
        if let Some(why) = &*self.unread.lock().unwrap() {
            bail!("{why}");
        }
        write_atomic(&self.file, board)
    }

    /// Reads the file again if that failed before.
    pub(super) async fn ready(&self) -> anyhow::Result<()> {
        let mut board = self.board.lock().await;
        if self.unread.lock().unwrap().is_none() {
            return Ok(());
        }
        *board = self.read()?;
        *self.unread.lock().unwrap() = None;
        warn!("board: {} is read now", self.file.display());
        Ok(())
    }
}

/// The saved Board; empty when there is no file. A file that does not parse
/// is moved aside, not lost at the next save. Each held lock gets a new
/// expiry: its holder could not renew it while this etd was away (#143).
pub(super) fn load(file: &Path) -> anyhow::Result<Board> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Board::default()),
        Err(e) => return Err(e).with_context(|| format!("the Board cannot be read ({})", file.display())),
    };
    Ok(match serde_json::from_slice::<Board>(&bytes) {
        Ok(mut board) => {
            board.restarted(config::now_secs());
            board
        }
        Err(e) => {
            let aside = aside(file);
            // Not moved: it is still the only copy, so nothing is saved over it.
            std::fs::rename(file, &aside).with_context(|| {
                format!("the Board does not parse ({e}), and {} cannot be moved to {}", file.display(), aside.display())
            })?;
            warn!("board: {} does not parse ({e}); moved to {}", file.display(), aside.display());
            Board::default()
        }
    })
}

/// Where a Board that does not parse goes: each to its own name.
fn aside(file: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    file.with_extension(format!("json.bad-{}-{}-{}", config::now_secs(), std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

fn write_atomic(path: &Path, board: &Board) -> anyhow::Result<()> {
    Ok(et_proto::private::write(path, &serde_json::to_vec(board)?)?)
}

/// The daemon delivers the Board's pushes (`events::deliver_with`).
pub fn set_pushes(paths: &Paths, tx: mpsc::UnboundedSender<BoardPush>) {
    let _ = store(paths).pushes.set(tx);
}

/// The daemon delivers the Live Activity pushes (`events::activity`).
pub fn set_activities(paths: &Paths, tx: mpsc::UnboundedSender<ActivityEvent>) {
    let _ = store(paths).activities.set(tx);
}

/// The Live Activity pushes the Board now asks for: `send_live` sends them
/// once the Board is saved. If there are any, the Board changed.
fn live(store: &Store, board: &mut Board, now: u64) -> Vec<ActivityEvent> {
    if store.activities.get().is_some() {
        board.live_events(now)
    } else {
        vec![]
    }
}

/// In order: the caller still holds the Board's lock.
pub(super) fn send_live(store: &Store, events: Vec<ActivityEvent>) {
    if let Some(tx) = store.activities.get() {
        for event in events {
            let _ = tx.send(event);
        }
    }
}

/// Once a minute: ends the Live Activities of agents done for a while.
pub async fn live_tick(paths: &Paths) {
    let store = store(paths);
    let mut board = store.board.lock().await;
    let saved = store.mutate(&mut board, |board| {
        let events = live(&store, board, config::now_secs());
        let changed = !events.is_empty();
        (events, changed)
    });
    match saved {
        Ok(events) => send_live(&store, events),
        Err(e) => warn!("board: {e:#}"),
    }
}

/// The environment Start and wake run in on this machine (the daemon's login one).
pub fn set_env(paths: &Paths, env: crate::tmux::Env) {
    let _ = store(paths).env.set(env);
}

/// From an agent: et-notify's manymux mode shows it as that agent, and a tap
/// opens its session.
fn note(push: Push) -> BoardPush {
    let (machine, session) = push.from.agent_parts().map(|(m, s)| (m.to_string(), s.to_string())).unwrap_or_default();
    BoardPush {
        note: Note { kind: "board".into(), machine, session, title: "Board".into(), body: push.body },
        task: push.task,
        category: push.category,
        confirm: push.confirm,
    }
}

pub(super) fn push_all(store: &Store, pushes: Vec<Push>) {
    if let Some(tx) = store.pushes.get() {
        for push in pushes {
            let _ = tx.send(note(push));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use et_proto::board::Who;

    use super::super::testing::board_file;
    use super::*;

    /// Board #143: a lock outlasts a restart of the Board's etd, however
    /// long it was away; its holder has a new expiry to renew it in.
    #[test]
    fn a_held_lock_outlasts_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (_, file) = board_file(dir.path());
        let mut board = Board::default();
        let hold = et_proto::locks::Hold {
            by: Who::Agent("gmktec/a".into()),
            machine: "gmktec".into(),
            token: "1".into(),
            since: 1,
            expiry: 2,
            label: String::new(),
        };
        board.locks.insert("trigkey/deploy".into(), et_proto::locks::Lock { held: Some(hold), waiting: vec![] });
        write_atomic(&file, &board).unwrap();
        let expiry = load(&file).unwrap().locks["trigkey/deploy"].held.as_ref().unwrap().expiry;
        assert!(expiry >= config::now_secs() + et_proto::locks::LOCK_TTL - 5, "{expiry}");
    }

    /// Board #149: a file that is there and cannot be read stays as it is.
    #[tokio::test]
    async fn a_board_that_cannot_be_read_is_not_saved_over() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, file) = board_file(dir.path());
        assert_eq!(load(&file).unwrap(), Board::default(), "no file: a new Board");
        // A folder: a read error that root gets too.
        std::fs::create_dir(&file).unwrap();
        let store = store(&paths);
        assert!(store.ready().await.is_err());
        assert!(store.write(&Board::default()).is_err());
        assert!(file.is_dir(), "nothing took its place");
        // It can be read again: that Board, not the empty one.
        std::fs::remove_dir(&file).unwrap();
        write_atomic(&file, &Board { next_task: 7, ..Board::default() }).unwrap();
        store.ready().await.unwrap();
        assert_eq!(store.board.lock().await.next_task, 7);
        store.write(&Board { next_task: 8, ..Board::default() }).unwrap();
        assert_eq!(load(&file).unwrap().next_task, 8);
    }

    /// Board #255: a second etd with the same data folder saves nothing; when
    /// the first one ends, it has the Board as that left it.
    #[tokio::test]
    async fn one_etd_at_a_time_has_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let (_, file) = board_file(dir.path());
        let (first, second) = (Store::open(file.clone()), Store::open(file.clone()));
        first.mutate(&mut *first.board.lock().await, |board| (board.next_task = 7, true)).unwrap();
        let error = format!("{:#}", second.ready().await.unwrap_err());
        assert!(error.contains("another etd has the Board"), "{error}");
        assert!(second.write(&Board::default()).is_err());
        drop(first);
        // A process that another test forks holds the lock until it execs.
        for _ in 0..50 {
            if second.ready().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(second.board.lock().await.next_task, 7);
        second.write(&Board::default()).unwrap();
    }

    /// Board #255: files that do not parse are all kept, also two in one second.
    #[test]
    fn each_board_that_does_not_parse_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (_, file) = board_file(dir.path());
        for text in ["{one", "{two"] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(load(&file).unwrap(), Board::default());
        }
        let kept = |e: std::io::Result<std::fs::DirEntry>| std::fs::read_to_string(e.unwrap().path()).unwrap();
        let mut kept: Vec<String> = std::fs::read_dir(file.parent().unwrap()).unwrap().map(kept).collect();
        kept.sort();
        assert_eq!(kept, ["{one", "{two"]);
    }
}
