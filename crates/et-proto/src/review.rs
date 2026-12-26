//! The review of a delivery (et-ios docs/PLAN-review.md): the checks that
//! `etd check` records on the tree it checked. A commit has a check when its
//! tree is a tree with that note, so a check run before `git commit` counts
//! for the commit when it has exactly what was checked.
use serde::{Deserialize, Serialize};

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
