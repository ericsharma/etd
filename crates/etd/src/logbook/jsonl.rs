//! One reading of a transcript's lines (Claude Code's JSONL, and etd's own
//! `etd-gap`), for all that look into them: the overview, the signals, "send
//! to session", the questions (ask.rs) and the reports. JSON is read as
//! JSON: spaces and the order of the keys do not matter.
use std::borrow::Cow;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::store::read_lines;

/// Bytes read at a time: the memory does not grow with the transcript.
pub(super) const PART: usize = 4 << 20;

/// For a reader, where lines are missing (`etd-gap`).
pub(super) const GAP: &str = "[Lines are missing here: they were not recorded.]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// The owner, a tool's result, or what Claude Code says in their place.
    User,
    Assistant,
    System,
    /// Lines are missing here: the session was not recorded, or a line was
    /// too long (store.rs). What comes after does not go on from before.
    Gap,
}

/// One line of a transcript.
#[derive(Debug, Clone)]
pub(super) struct Event {
    pub kind: Kind,
    entry: Value,
}

/// A line's `type`, without the rest: most of the bytes are in lines that
/// nobody here reads.
fn type_of(line: &[u8]) -> Option<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct Head<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
    }
    serde_json::from_slice::<Head>(line).ok().map(|head| head.kind)
}

/// The events in whole lines, in their order. A line of another kind, or one
/// that is not JSON, is left out.
pub(super) fn events(jsonl: &[u8]) -> impl Iterator<Item = Event> + '_ {
    jsonl.split(|&b| b == b'\n').filter_map(|line| {
        let kind = match &*type_of(line)? {
            "user" => Kind::User,
            "assistant" => Kind::Assistant,
            "system" => Kind::System,
            "etd-gap" => Kind::Gap,
            _ => return None,
        };
        Some(Event { kind, entry: serde_json::from_slice(line).ok()? })
    })
}

/// The lines of the type `kind`, the last one first.
pub(crate) fn from_the_end<'a>(jsonl: &'a [u8], kind: &'a str) -> impl Iterator<Item = Value> + 'a {
    let lines = jsonl.split(|&b| b == b'\n').rev();
    lines.filter(move |line| type_of(line).is_some_and(|k| k == kind)).filter_map(|line| serde_json::from_slice(line).ok())
}

/// The agent's own title for the session: the last one in the lines.
pub(super) fn title(jsonl: &[u8]) -> Option<String> {
    from_the_end(jsonl, "ai-title")
        .find_map(|entry| Some(entry.get("aiTitle")?.as_str()?.trim().to_string()).filter(|title| !title.is_empty()))
}

/// Gives `each` the whole lines of the transcript `path` from `from` to `to`
/// (what the archive's index knows; lines after it can be dropped again,
/// store.rs), a `PART` at a time. Returns how far that is.
pub(super) fn read_on(path: &Path, from: u64, to: u64, mut each: impl FnMut(&[u8])) -> std::io::Result<u64> {
    let mut at = from;
    while at < to {
        let (start, mut bytes) = read_lines(path, at, PART.min((to - at) as usize))?;
        bytes.truncate(to.saturating_sub(start) as usize);
        if bytes.is_empty() {
            break;
        }
        each(&bytes);
        at = start + bytes.len() as u64;
    }
    Ok(at)
}

impl Event {
    /// A field of the line; `Null` when there is none.
    pub fn at(&self, pointer: &str) -> &Value {
        self.entry.pointer(pointer).unwrap_or(&Value::Null)
    }

    fn flag(&self, name: &str) -> bool {
        self.entry.get(name).and_then(Value::as_bool) == Some(true)
    }

    /// Of a subagent, not of this conversation.
    pub fn sidechain(&self) -> bool {
        self.flag("isSidechain")
    }

    /// Put in by Claude Code for the agent to read.
    pub fn meta(&self) -> bool {
        self.flag("isMeta")
    }

    /// Not said in this conversation: a subagent's line, one for the agent
    /// only, or the summary a compacted session goes on from.
    pub fn aside(&self) -> bool {
        self.sidechain() || self.meta() || self.flag("isCompactSummary")
    }

    /// The message: a string, or its blocks.
    pub fn content(&self) -> &Value {
        self.at("/message/content")
    }

    pub fn blocks(&self) -> impl Iterator<Item = &Value> {
        self.content().as_array().into_iter().flatten()
    }

    /// The message's text blocks; empty when it has none.
    pub fn text(&self) -> String {
        text_of(self.content())
    }

    /// Empty when the line has none.
    pub fn uuid(&self) -> &str {
        self.at("/uuid").as_str().unwrap_or_default()
    }

    pub fn timestamp(&self) -> Option<&str> {
        self.at("/timestamp").as_str()
    }
}

/// The text blocks of a message's content.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// Who a user line's text is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Said {
    /// The owner, to the agent.
    Prompt,
    /// A background task's note to the agent.
    Note,
    /// The owner stopped the agent.
    Interrupt,
    /// A slash command or its output.
    Command,
    /// Claude Code's word on such commands.
    Caveat,
}

pub(super) fn said(text: &str) -> Said {
    let starts = |marks: &[&str]| marks.iter().any(|m| text.starts_with(m));
    match () {
        () if starts(&["<command-", "<local-command"]) => Said::Command,
        () if starts(&["[Request interrupted"]) => Said::Interrupt,
        () if starts(&["<task-notification>"]) => Said::Note,
        () if starts(&["Caveat:"]) => Said::Caveat,
        () => Said::Prompt,
    }
}

/// The owner's own words to the agent.
pub(super) fn is_owner_prompt(text: &str) -> bool {
    said(text) == Said::Prompt
}

/// Starts a turn of its own in the app (`Transcript.parse`): a background
/// task's note does too, a slash command or an interrupt does not.
pub(super) fn starts_turn(text: &str) -> bool {
    !matches!(said(text), Said::Command | Said::Interrupt)
}

#[cfg(test)]
pub(super) mod testing {
    use serde_json::Value;

    /// The same lines as another program could write them: spaces, and the
    /// keys in another order (`type` last).
    pub fn spaced(jsonl: &str) -> String {
        fn write(value: &Value) -> String {
            match value {
                Value::Object(fields) => {
                    let mut fields: Vec<_> = fields.iter().collect();
                    fields.sort_by_key(|(name, _)| (*name == "type", *name));
                    let fields: Vec<_> =
                        fields.iter().map(|(name, value)| format!("{} : {}", Value::from(name.as_str()), write(value))).collect();
                    format!("{{ {} }}", fields.join(" , "))
                }
                Value::Array(items) => format!("[ {} ]", items.iter().map(write).collect::<Vec<_>>().join(" , ")),
                other => other.to_string(),
            }
        }
        jsonl.lines().map(|line| format!("  {} \r\n", write(&serde_json::from_str(line).expect("JSON")))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_in_any_json_and_no_others() {
        let lines = concat!(
            r#"{"type":"user","uuid":"u1","message":{"content":"hi"}}"#,
            "\n",
            // Not the line's own type.
            r#"{"type":"attachment","message":{"type":"user","content":"no"}}"#,
            "\n",
            r#"{"type":"etd-gap","skipped":96}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":" a "},{"type":"thinking"},{"type":"text","text":"b"}]}}"#,
            "\n",
            r#"{"type":"ai-title","aiTitle":"Fix the build"}"#,
            "\n",
            r#"{"type":"ai-title","aiTitle":" "}"#,
            "\n",
        );
        for lines in [lines.to_string(), testing::spaced(lines)] {
            let broken = format!("{lines}{{\"type\":\"user\",\nnot json\n\n{{\"type\":7}}\n");
            let seen: Vec<_> = events(broken.as_bytes()).map(|e| (e.kind, e.uuid().to_string(), e.text())).collect();
            let event = |kind, uuid: &str, text: &str| (kind, uuid.to_string(), text.to_string());
            assert_eq!(seen, [event(Kind::User, "u1", "hi"), event(Kind::Gap, "", ""), event(Kind::Assistant, "", "a\n\nb")], "{lines}");
            assert_eq!(title(broken.as_bytes()).as_deref(), Some("Fix the build"));
            assert_eq!(from_the_end(broken.as_bytes(), "etd-gap").next().unwrap()["skipped"], 96);
        }
    }

    #[test]
    fn who_said_it() {
        for (text, by) in [
            ("fix the login", Said::Prompt),
            ("Why <command-name> here?", Said::Prompt),
            ("<command-name>/clear</command-name>", Said::Command),
            ("<local-command-stdout>ok</local-command-stdout>", Said::Command),
            ("[Request interrupted by user for tool use]", Said::Interrupt),
            ("<task-notification>\n<status>completed</status>", Said::Note),
            ("Caveat: The messages below", Said::Caveat),
        ] {
            assert_eq!(said(text), by, "{text}");
            assert_eq!(is_owner_prompt(text), by == Said::Prompt, "{text}");
            assert_eq!(starts_turn(text), !matches!(by, Said::Command | Said::Interrupt), "{text}");
        }
    }

    #[test]
    fn a_transcript_is_read_only_as_far_as_the_index_goes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("t");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let read = |from, to| {
            let mut lines = String::new();
            let end = read_on(&file, from, to, |part| lines.push_str(std::str::from_utf8(part).unwrap())).unwrap();
            (end, lines)
        };
        assert_eq!(read(0, 8), (8, "one\ntwo\n".into()));
        assert_eq!(read(4, 14), (14, "two\nthree\n".into()));
        assert_eq!(read(14, 14), (14, String::new()));
    }
}
