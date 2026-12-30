//! The review of a delivery (et-ios docs/PLAN-review.md): the checks that
//! `etd check` records on the tree it checked, and the changes of a task's
//! branch that op `changes` answers. A commit has a check when its tree is a
//! tree with that note, so a check run before `git commit` counts for the
//! commit when it has exactly what was checked.
use serde::{Deserialize, Serialize};

use crate::evidence::{CheckResult, Delivery, Stages};

/// Where `etd check` keeps its notes, one per tree. They stay on the machine.
pub const NOTES_REF: &str = "refs/notes/etd-checks";

/// `Check::name`: the longest.
pub const MAX_NAME: usize = 80;
/// `Check::cmd`: the longest.
pub const MAX_CMD: usize = 500;
/// `Check::tail`: the last lines of the output, and at most this many characters.
pub const TAIL_LINES: usize = 20;
pub const TAIL_CHARS: usize = 2000;

/// One run of a check: one JSON line of a tree's note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// `--name`, else the command line.
    pub name: String,
    #[serde(default)]
    pub cmd: String,
    /// The exit code; 128 + the signal when it was killed.
    pub code: i32,
    /// When it started.
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub secs: u64,
    /// The agent (`<machine>/<session>`), or `you`.
    #[serde(default)]
    pub by: String,
    /// The last lines of stdout and stderr.
    #[serde(default)]
    pub tail: String,
}

/// `changes` (§3.3): a task's branch as it is now, from `from` to `tip`; with
/// no branch any more (closed), or a task on main, the commits of its
/// delivery. Every field is always there, but `delivery` and `stages`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Changes {
    pub id: u32,
    /// Where the branch is: `~/<project>` there.
    pub machine: String,
    pub project: String,
    pub branch: String,
    /// Origin's main branch there.
    pub main: String,
    /// Where the branch left origin's main.
    pub fork: String,
    /// Where the diff starts: `since` when the branch still has it, else `fork`.
    pub from: String,
    /// The branch now.
    pub tip: String,
    /// The review's `tip`, and the task's `reviewed`.
    pub delivered: String,
    pub reviewed: String,
    /// Why `since` was not used; empty when it was, or none was asked.
    pub since_why: String,
    /// `from..tip`, newest first, at most `MAX_COMMITS`.
    pub commits: Vec<Commit>,
    /// Every file of the diff.
    pub files: Vec<ChangedFile>,
    /// At most `MAX_DIFF` bytes, cut at the start of a file (`cut`).
    pub diff: String,
    pub cut: bool,
    /// The checks recorded on each commit of `fork..tip`.
    pub checks: Vec<CheckRun>,
    /// The names of the checks that this project runs. With rules
    /// (`evidence::RULES_FILE`): the required ones, so that an app that reads
    /// only this shows no old names. Else those recorded on origin's main's
    /// last 100 commits.
    pub usual: Vec<String>,
    /// Each check of `tip` once: required, usual or extra, and how it stands
    /// on that exact tree (Board #405).
    pub results: Vec<CheckResult>,
    /// What the agent says of the work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    /// What there is evidence for. None: an etd before #405.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stages: Option<Stages>,
}

/// `Changes::commits`: the most.
pub const MAX_COMMITS: usize = 100;
/// `Changes::diff`: the most bytes.
pub const MAX_DIFF: usize = 512 * 1024;

/// `FolderChanges` (Board #448): what the folder of a running session has
/// changed before any delivery: not committed yet (from `HEAD`), or since the
/// session began (from the last commit before then). From the session's
/// machine; every field is always there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderChanges {
    /// The folder asked about.
    pub folder: String,
    /// Why nothing more is said: not a repository, or Do not record.
    pub why: String,
    /// Its checkout's top folder, branch (empty: detached) and `HEAD`
    /// (empty: no commit yet).
    pub top: String,
    pub branch: String,
    pub head: String,
    /// When the session began (Unix seconds; 0: not known).
    pub began: u64,
    pub since_start: bool,
    /// Where the diff starts: `HEAD`, or the last commit before `began`
    /// (git's empty tree when there is none).
    pub from: String,
    /// Since the session began: `from..HEAD`, newest first, at most
    /// `MAX_COMMITS`.
    pub commits: Vec<Commit>,
    /// Every file of the diff, untracked ones too.
    pub files: Vec<ChangedFile>,
    /// At most `MAX_DIFF` bytes, cut at the start of a file: then `cut`.
    pub diff: String,
    pub cut: bool,
    /// How many files each scope has, whichever was asked.
    pub uncommitted: usize,
    pub since_began: usize,
    /// The machine's other sessions whose folder is in the same checkout:
    /// their edits are in the diff too.
    pub others: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Commit {
    pub id: String,
    pub at: u64,
    pub subject: String,
}

/// One file of the diff. `added` and `removed` are null for a binary file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    /// The path it had: only for a rename.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    #[serde(default)]
    pub added: Option<u64>,
    #[serde(default)]
    pub removed: Option<u64>,
}

/// A recorded check of one commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckRun {
    pub commit: String,
    pub name: String,
    /// `Check::cmd`; empty from an etd before #405.
    pub cmd: String,
    pub code: i32,
    pub at: u64,
    pub secs: u64,
    pub by: String,
    pub tail: String,
}

impl CheckRun {
    pub fn new(commit: &str, check: Check) -> CheckRun {
        let Check { name, cmd, code, at, secs, by, tail } = check;
        CheckRun { commit: commit.to_string(), name, cmd, code, at, secs, by, tail }
    }
}

/// The first `max` characters of `text`.
pub fn first(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The last `max` characters of `text`.
pub fn last(text: &str, max: usize) -> String {
    let skip = text.chars().count().saturating_sub(max);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_one_line_of_json() {
        let check = Check {
            name: "cargo test".into(),
            cmd: "cargo test -p etd".into(),
            code: 0,
            at: 1766650000,
            secs: 42,
            by: "hub/task-7".into(),
            tail: "test result: ok.\n12 passed".into(),
        };
        let line = serde_json::to_string(&check).unwrap();
        let want = concat!(
            r#"{"name":"cargo test","cmd":"cargo test -p etd","code":0,"at":1766650000,"#,
            r#""secs":42,"by":"hub/task-7","tail":"test result: ok.\n12 passed"}"#
        );
        assert_eq!(line, want);
        assert_eq!(serde_json::from_str::<Check>(&line).unwrap(), check);
        assert_eq!((first("añb", 2), last("añb", 2)), ("añ".to_string(), "ñb".to_string()));
    }
}
