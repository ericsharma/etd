//! Watch for this (et-ios Board #353): a device asks the machine of a
//! manymux session to tell it once when literal text appears in that
//! session's future output ("Listening on", "Upload complete"). One session
//! instance: its name and when it started. `Request::Watch { json }` carries
//! an `Op`, `Response::Watch { json }` a `Reply`. The machine keeps watches in
//! memory: they end with their session, at their time, when cancelled, or
//! when etd stops.
use serde::{Deserialize, Serialize};

/// The longest text to watch for, in characters.
pub const MAX_TEXT: usize = 200;
/// The longest a watch waits, in seconds.
pub const MAX_FOR: u64 = 24 * 3600;
/// Watches on one machine at a time.
pub const MAX_WATCHING: usize = 50;
/// A watch that ended stays in the list this long, so the devices see how.
pub const KEEP_ENDED: u64 = 3600;
/// The longest line a match reports.
pub const MAX_LINE: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Watch the future output of session `session`, which started at
    /// `started` (Unix seconds, as the session list says), for `text`, until
    /// `until` (Unix seconds; none: until it appears or the session ends).
    Add {
        session: String,
        started: u64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
    /// The watches of this machine: those that watch, and those that ended
    /// in the last `KEEP_ENDED`.
    List,
    Cancel {
        id: u64,
    },
}

/// How a watch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Watching,
    /// The text appeared: the one push went.
    Matched,
    /// Its session ended, or another session has its name now.
    Ended,
    /// Its time came first.
    Expired,
    Cancelled,
    /// The machine could not follow the session (its node did not answer).
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    pub id: u64,
    pub session: String,
    pub started: u64,
    pub text: String,
    /// Unix seconds.
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    pub state: State,
    /// When it left `watching`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// `matched`: the line it was seen in, without styling; else why it ended.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    /// To `add`.
    Added {
        watch: Watch,
    },
    /// To `list` and `cancel`.
    Watches {
        watches: Vec<Watch>,
    },
    Error {
        error: String,
    },
}

/// The text a watch looks for: one line, its spaces as one, trimmed. None:
/// nothing to look for, or longer than `MAX_TEXT`.
pub fn text_ok(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let text = words.join(" ");
    (!text.is_empty() && text.chars().count() <= MAX_TEXT && !text.chars().any(char::is_control)).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_is_one_line_of_words() {
        assert_eq!(text_ok("  Listening   on\n"), Some("Listening on".into()));
        assert_eq!(text_ok("Upload\tcomplete"), Some("Upload complete".into()));
        assert_eq!(text_ok(" \n "), None);
        assert_eq!(text_ok(&"a".repeat(MAX_TEXT + 1)), None);
        assert_eq!(text_ok("bell\u{7}"), None);
    }

    #[test]
    fn ops_as_the_app_writes_them() {
        let add: Op = serde_json::from_str(r#"{"op":"add","session":"build","started":1766650000,"text":"Listening on"}"#).unwrap();
        assert_eq!(add, Op::Add { session: "build".into(), started: 1_766_650_000, text: "Listening on".into(), until: None });
        assert_eq!(serde_json::from_str::<Op>(r#"{"op":"cancel","id":3}"#).unwrap(), Op::Cancel { id: 3 });
        assert_eq!(serde_json::from_str::<Op>(r#"{"op":"list"}"#).unwrap(), Op::List);
    }
}
