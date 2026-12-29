//! What the hooks keep on this machine from one run to the next, in etd's
//! state folder. A hook must never hurt the agent: a file that cannot be read
//! counts as not there, and what cannot be written is lost.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use et_proto::board::Task;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::{self, Paths};
use crate::retention;

pub(super) const STOP_BLOCKS: usize = 3;

fn read<S: DeserializeOwned + Default>(file: &Path) -> S {
    config::read_json(file).ok().flatten().unwrap_or_default()
}

/// Reads, changes and writes `file`, one hook at a time: claude runs several
/// tools at once, and each has its own `PostToolUse` process.
fn change<S: DeserializeOwned + Default + Serialize, T>(file: &Path, change: impl FnOnce(&mut S) -> T) -> T {
    let _one = config::FileLock::take(file);
    let mut state = read(file);
    let out = change(&mut state);
    let _ = config::write_status_json(file, &state);
    out
}

/// The mark `kind` on the Claude session `session_id`: a file by its name.
fn mark(paths: &Paths, kind: &str, session_id: &str) -> Option<PathBuf> {
    et_proto::board::session_ok(session_id).then(|| paths.state.join(kind).join(session_id))
}

fn is_marked(mark: Option<PathBuf>) -> bool {
    mark.is_some_and(|f| f.exists())
}

fn set(mark: Option<PathBuf>, on: bool) {
    let Some(file) = mark else { return };
    if on {
        let _ = file.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(file, b"");
    } else {
        let _ = std::fs::remove_file(file);
    }
}

const TOLD: &str = "told-shared";
const STALE: &str = "autopilot-stale";
const SPENT: &str = "autopilot";
const WANTS: &str = "hook-wants";

/// Removes the marks and the budgets of sessions that said nothing for a
/// long time: how many.
pub(super) fn clean(paths: &Paths, now: u64) -> std::io::Result<usize> {
    let mut removed = 0;
    for kind in [TOLD, STALE, SPENT, WANTS] {
        for (name, path) in retention::entries(&paths.state.join(kind)) {
            // A lock is as old as its file: it goes with that one.
            let held = name.ends_with(".lock") && path.with_extension("json").exists();
            if !held && retention::untouched(&path, retention::OLD, now) {
                removed += usize::from(retention::remove(&path)?);
                if name.ends_with(".json") {
                    retention::remove(&path.with_extension("lock"))?;
                }
            }
        }
    }
    Ok(removed)
}

/// It knows that another agent works in its folder.
fn told_file(paths: &Paths, session_id: &str) -> Option<PathBuf> {
    mark(paths, TOLD, session_id)
}

pub(super) fn was_told(paths: &Paths, session_id: &str) -> bool {
    is_marked(told_file(paths, session_id))
}

pub(super) fn note_told(paths: &Paths, session_id: &str, told: bool) {
    set(told_file(paths, session_id), told);
}

/// An Autopilot session that was not started for its task's current run.
pub(super) fn stale_file(paths: &Paths, session_id: &str) -> Option<PathBuf> {
    mark(paths, STALE, session_id)
}

pub(super) fn mark_stale(paths: &Paths, session_id: &str) {
    set(stale_file(paths, session_id), true);
}

pub(super) fn is_stale(paths: &Paths, session_id: &str) -> bool {
    is_marked(stale_file(paths, session_id))
}

/// What the permission prompt of a session wants, until its notice comes.
/// For the owner only: it can be a command.
pub(super) fn note_wants(paths: &Paths, session_id: &str, wants: &str) {
    let Some(file) = mark(paths, WANTS, session_id) else { return };
    let _ = file.parent().map(std::fs::create_dir_all);
    let _ = et_proto::private::write_unsynced(&file, wants.as_bytes());
}

pub(super) fn take_wants(paths: &Paths, session_id: &str) -> String {
    let Some(file) = mark(paths, WANTS, session_id) else { return String::new() };
    let wants = std::fs::read_to_string(&file).unwrap_or_default();
    let _ = std::fs::remove_file(file);
    wants
}

/// When each session's `Stop` was last blocked for messages.
type Stops = BTreeMap<String, Vec<u64>>;

fn stops_file(paths: &Paths) -> PathBuf {
    paths.state.join("hook-stops.json")
}

/// Only the last hour counts.
fn forget(all: &mut Stops, now: u64) {
    for times in all.values_mut() {
        times.retain(|t| now.saturating_sub(*t) < 3600);
    }
    all.retain(|_, times| !times.is_empty());
}

pub(super) fn stops(paths: &Paths) -> Stops {
    let mut all = read(&stops_file(paths));
    forget(&mut all, config::now_secs());
    all
}

pub(super) fn stop_allowed(paths: &Paths, session: &str) -> bool {
    stops(paths).get(session).map_or(0, Vec::len) < STOP_BLOCKS
}

pub(super) fn note_stop(paths: &Paths, session: &str) {
    let now = config::now_secs();
    change(&stops_file(paths), |all: &mut Stops| {
        forget(all, now);
        all.entry(session.to_string()).or_default().push(now);
    });
}

/// An Autopilot session's spending, kept on its machine (a Board round trip
/// per tool call would be too slow); the Board gets the count every 10 calls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Spent {
    pub(super) calls: u32,
    pub(super) started: u64,
    /// The half-budget cue was given.
    pub(super) cued: bool,
    /// The call count at the last "budget spent" notice.
    pub(super) spent_at: u32,
    /// The "finish" nudge at a stop was given.
    pub(super) nudged: bool,
    /// Which run of the task this counts: the Board's `Budget::started`,
    /// new when the owner starts or revises the task.
    pub(super) run: u64,
    /// Since when it waits at its prompt (0: it works).
    pub(super) waits: u64,
}

impl Spent {
    fn file(paths: &Paths, task: u32) -> PathBuf {
        paths.state.join(SPENT).join(format!("task-{task}.json"))
    }

    #[cfg(test)]
    pub(super) fn load(paths: &Paths, task: u32) -> Spent {
        read(&Self::file(paths, task))
    }

    pub(super) fn change<T>(paths: &Paths, task: u32, change: impl FnOnce(&mut Spent) -> T) -> T {
        self::change(&Self::file(paths, task), change)
    }

    /// Its agent is at a prompt or starts. A run of the task that is not
    /// counted yet (the owner started or revised it) gets a new budget. Each
    /// other prompt (an answer, a message, the end of a child agent) goes on
    /// with the old one, without the time it waited for that prompt.
    pub(super) fn begin(paths: &Paths, id: u32, task: Option<&Task>) {
        let run = task.and_then(|t| t.budget.as_ref()).map(|b| b.started);
        let now = config::now_secs();
        Self::change(paths, id, |spent| {
            if spent.started == 0 || run.is_some_and(|run| run != spent.run) {
                *spent = Spent { started: now, run: run.unwrap_or(0), ..Spent::default() };
            }
            spent.goes_on(now);
        });
    }

    /// It works again: the time it waited is not spent.
    pub(super) fn goes_on(&mut self, now: u64) {
        if self.waits > 0 {
            self.started = (self.started + now.saturating_sub(self.waits)).min(now);
            self.waits = 0;
        }
    }

    /// Its agent stopped, and waits.
    pub(super) fn waits(paths: &Paths, id: u32) {
        Self::change(paths, id, |spent| spent.waits = config::now_secs());
    }
}
