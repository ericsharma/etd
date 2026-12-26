//! One reading of a transcript's lines, for all that look into them: the
//! overview, the signals, "send to session", the questions (ask.rs) and the
//! reports. Each agent has its own lines (claude.rs, codex.rs, gemini.rs,
//! grok.rs, antigravity.rs, and etd's own `etd-gap`); here they are all the
//! same `Event`s. JSON is read as JSON: spaces and the order of the keys do
//! not matter.
use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::store::read_lines;
use super::{antigravity, claude, codex, gemini, grok};

/// Bytes read at a time: the memory does not grow with the transcript.
pub(super) const PART: usize = 4 << 20;

/// For a reader, where lines are missing (`etd-gap`).
pub(super) const GAP: &str = "[Lines are missing here: they were not recorded.]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// The owner, a tool's result, or what the agent's program says in their
    /// place.
    User,
    Assistant,
    /// The conversation goes on from a summary of it. Its text: `auto` or
    /// `manual`, if that is known.
    Compacted,
    /// The agent's turn is over, where a line of its own says so (else
    /// `Event::ended`).
    End,
    /// Lines are missing here: the session was not recorded, or a line was
    /// too long (store.rs). What comes after does not go on from before.
    Gap,
}

/// How a tool call went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Done,
    Failed,
    /// The owner did not allow it.
    Denied,
}

/// What a message is made of, in its order. Thinking is left out.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Part {
    /// Trimmed, never empty.
    Text(String),
    /// `input`: with the names Claude Code uses (`command`, `file_path`, …)
    /// where the agent has others for the same (`renamed`).
    Call { id: String, name: String, input: Value },
    /// `id`: its call's.
    Result { id: String, outcome: Outcome, text: String },
}

/// What a line of a transcript says, the same for each agent.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Event {
    pub kind: Kind,
    /// Its name in the transcript, the same at each reading; empty when the
    /// line has none.
    pub id: String,
    /// RFC 3339.
    pub time: Option<String>,
    pub parts: Vec<Part>,
    /// Who a user line's text is from.
    pub said: Said,
    /// Of a subagent, not of this conversation.
    pub sidechain: bool,
    /// Put in for the agent to read.
    pub meta: bool,
    /// The summary a compacted session goes on from.
    pub summary: bool,
    /// The agent's turn ends with this message.
    pub ended: bool,
}

impl Event {
    pub fn new(kind: Kind, id: &str, time: Option<&str>, parts: Vec<Part>) -> Self {
        Self {
            kind,
            id: id.into(),
            time: time.map(String::from),
            parts,
            said: Said::Prompt,
            sidechain: false,
            meta: false,
            summary: false,
            ended: false,
        }
    }

    /// The owner stopped the agent: for a reader, and for the signals.
    pub fn interrupt(id: &str, time: Option<&str>) -> Self {
        let text = Part::Text("[Request interrupted by user]".into());
        Self { said: Said::Interrupt, ..Self::new(Kind::User, id, time, vec![text]) }
    }

    /// Not said in this conversation: a subagent's line, one for the agent
    /// only, or a summary.
    pub fn aside(&self) -> bool {
        self.sidechain || self.meta || self.summary
    }

    /// Its text parts; empty when it has none.
    pub fn text(&self) -> String {
        let texts = self.parts.iter().filter_map(|part| match part {
            Part::Text(text) => Some(text.as_str()),
            _ => None,
        });
        texts.collect::<Vec<_>>().join("\n\n")
    }

    /// The owner's own words to the agent.
    pub fn is_prompt(&self) -> bool {
        self.kind == Kind::User && self.said == Said::Prompt && self.parts.iter().any(|part| matches!(part, Part::Text(_)))
    }

    /// Starts a turn of its own in the app (`Transcript.parse`): a background
    /// task's note does too, a slash command or an interrupt does not.
    pub fn starts_turn(&self) -> bool {
        !matches!(self.said, Said::Command | Said::Interrupt)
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

/// Where the reading of a transcript is, between two parts of it: what the
/// next line can say again. Kept with the offset it goes on from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Reading {
    /// The last message's id. Gemini CLI writes a message again when there is
    /// more in it.
    pub last: String,
    /// What was read of it already: its text, and the ids of its calls.
    pub text: String,
    pub calls: Vec<String>,
}

impl Reading {
    /// The events in whole lines of `agent`'s transcript, in their order. A
    /// line of another kind, or one that is not JSON, is left out.
    pub fn events<'a>(&'a mut self, agent: &'a str, jsonl: &'a [u8]) -> impl Iterator<Item = Event> + 'a {
        let read = lines_of(agent);
        jsonl.split(|&b| b == b'\n').filter(|line| !line.is_empty()).flat_map(move |line| {
            if type_of(line).is_some_and(|kind| kind == "etd-gap") {
                *self = Self::default();
                return vec![Event::new(Kind::Gap, "", None, Vec::new())];
            }
            read(self, line)
        })
    }
}

/// The events of a whole transcript, or of a part that nothing goes before.
pub(super) fn events(agent: &str, jsonl: &[u8]) -> Vec<Event> {
    Reading::default().events(agent, jsonl).collect()
}

/// Reads one line; most say one thing or nothing.
type Lines = fn(&mut Reading, &[u8]) -> Vec<Event>;

/// `LogMeta::agent`; an archive from before there was another one than Claude
/// Code can have none.
fn lines_of(agent: &str) -> Lines {
    match agent {
        "codex" => codex::events,
        "gemini" => gemini::events,
        "grok" => grok::events,
        "antigravity" => antigravity::events,
        _ => claude::events,
    }
}

/// A line's `type`, without the rest: most of the bytes are in lines that
/// nobody here reads.
pub(super) fn type_of(line: &[u8]) -> Option<Cow<'_, str>> {
    #[derive(Deserialize)]
    struct Head<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
    }
    serde_json::from_slice::<Head>(line).ok().map(|head| head.kind)
}

/// A string field, by its JSON pointer.
pub(super) fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

/// A text part, unless there is nothing in it.
pub(super) fn text_part(text: &str) -> Option<Part> {
    let text = text.trim();
    (!text.is_empty()).then(|| Part::Text(text.into()))
}

/// The text of a tool's result: a string, or blocks with a `text`.
pub(super) fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// A tool's input with Claude Code's names for its fields (`names`: theirs,
/// Claude's).
pub(super) fn renamed(input: &Value, names: &[(&str, &str)]) -> Value {
    let Value::Object(fields) = input else { return input.clone() };
    let name = |field: &str| names.iter().find(|(theirs, _)| *theirs == field).map_or(field, |(_, ours)| *ours).to_string();
    fields.iter().map(|(field, value)| (name(field), value.clone())).collect::<serde_json::Map<_, _>>().into()
}

/// Whether a tool's result says that the owner did not allow the call: the
/// words of Codex, Gemini CLI, Grok Build and Antigravity for it.
pub(super) fn refused(result: &str) -> bool {
    let start: String = result.chars().take(200).collect::<String>().to_lowercase();
    ["rejected by user", "user rejected", "user denied", "user declined", "user cancelled tool"].iter().any(|words| start.contains(words))
}

/// What a tool call does, in its most telling field: the first of `fields`
/// that it has.
pub(super) fn telling<'a>(input: &'a Value, fields: &[&str]) -> &'a str {
    fields.iter().find_map(|field| input.get(field).and_then(Value::as_str)).unwrap_or_default()
}

/// The lines of the type `kind`, the last one first.
pub(crate) fn from_the_end<'a>(jsonl: &'a [u8], kind: &'a str) -> impl Iterator<Item = Value> + 'a {
    let lines = jsonl.split(|&b| b == b'\n').rev();
    lines.filter(move |line| type_of(line).is_some_and(|k| k == kind)).filter_map(|line| serde_json::from_slice(line).ok())
}

/// The agent's own title for the session: the last one in the lines. Grok
/// Build, Codex and Antigravity have none in theirs.
pub(super) fn title(agent: &str, jsonl: &[u8]) -> Option<String> {
    let title = match agent {
        "gemini" => gemini::title(jsonl),
        "codex" | "grok" | "antigravity" => None,
        _ => from_the_end(jsonl, "ai-title").find_map(|entry| trimmed(str_at(&entry, "/aiTitle"))),
    };
    title.filter(|title| !title.is_empty())
}

pub(super) fn trimmed(text: Option<&str>) -> Option<String> {
    text.map(str::trim).filter(|text| !text.is_empty()).map(String::from)
}

/// The whole lines in the last `max` bytes of `path`.
pub(super) fn tail(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let from = file.metadata()?.len().saturating_sub(max);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    // Not at the start of the file: the first line is only a part.
    if from > 0 {
        let whole = bytes.iter().position(|&b| b == b'\n').unwrap_or(bytes.len());
        bytes.drain(..whole);
    }
    Ok(bytes)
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
            let seen: Vec<_> = events("claude", broken.as_bytes()).iter().map(|e| (e.kind, e.id.clone(), e.text())).collect();
            let event = |kind, uuid: &str, text: &str| (kind, uuid.to_string(), text.to_string());
            assert_eq!(seen, [event(Kind::User, "u1", "hi"), event(Kind::Gap, "", ""), event(Kind::Assistant, "", "a\n\nb")], "{lines}");
            assert_eq!(title("claude", broken.as_bytes()).as_deref(), Some("Fix the build"));
            assert_eq!(from_the_end(broken.as_bytes(), "etd-gap").next().unwrap()["skipped"], 96);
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
