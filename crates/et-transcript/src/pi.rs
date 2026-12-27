//! The lines of a Pi session file (session format 3, Pi 1.12.0):
//! `<agent dir>/sessions/--<cwd>--/<time>_<id>.jsonl`. The first line is the
//! header (`session`); each line after it is an entry of a tree, with `id`
//! and `parentId`.
//!
//! Pi appends an entry as a child of the selected one, which it then is.
//! `/tree` selects another without writing a line, and a file that Pi opens
//! is at its last entry (`SessionManager._buildIndex`). So a file has every
//! branch, and a reader shows one: the path from the selected entry back to
//! the root (`Tree`). Which entry is selected while Pi runs, only Pi knows:
//! etd's Pi extension tells it (`Turns::select`).
use serde::Deserialize;
use serde_json::Value;

use crate::event::{refused, renamed, str_at, text_of, text_part, Event, Kind, Outcome, Part};

/// What one line says, whatever branch it is on. The header, settings, labels
/// and Pi's own entries say nothing; nor do summaries of another branch
/// (`branch_summary`): what is said there is not said on this one.
pub fn events(line: &str) -> Vec<Event> {
    let Ok(entry) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let id = str_at(&entry, "/id").unwrap_or_default();
    let time = str_at(&entry, "/timestamp");
    let event = |kind: Kind, parts: Vec<Part>| {
        let mut event = Event::new(kind, id, time, parts);
        event.parent = str_at(&entry, "/parentId").map(String::from);
        event
    };
    match str_at(&entry, "/type") {
        Some("message") => {}
        Some("compaction") => return vec![event(Kind::Compacted, Vec::new())],
        _ => return Vec::new(),
    }
    let message = &entry["message"];
    let content = &message["content"];
    match str_at(message, "/role").unwrap_or_default() {
        "user" => {
            let parts = match content {
                Value::String(text) => text_part(text).into_iter().collect(),
                Value::Array(blocks) => blocks.iter().filter_map(part).filter(|part| matches!(part, Part::Text(_))).collect(),
                _ => Vec::new(),
            };
            vec![event(Kind::User, parts)]
        }
        "assistant" => {
            let mut parts: Vec<Part> = content.as_array().into_iter().flatten().filter_map(part).collect();
            let stop = str_at(message, "/stopReason").unwrap_or_default();
            if stop == "error" {
                parts.extend(str_at(message, "/errorMessage").and_then(text_part));
            }
            let mut reply = event(Kind::Assistant, parts);
            reply.ended = matches!(stop, "stop" | "length" | "error");
            let mut events = vec![reply];
            if stop == "aborted" {
                events.push(Event { parent: Some(id.into()), ..Event::interrupt(id, time) });
            }
            events
        }
        "toolResult" => {
            let text = text_of(content);
            let outcome = match message.get("isError").and_then(Value::as_bool) {
                Some(true) if refused(&text) => Outcome::Denied,
                Some(true) => Outcome::Failed,
                _ => Outcome::Done,
            };
            let call = str_at(message, "/toolCallId").unwrap_or_default();
            vec![event(Kind::User, vec![Part::Result { id: call.into(), outcome, text }])]
        }
        // The owner's own `!command`, an extension's message, Pi's
        // instructions: for the model, not a prompt.
        _ => Vec::new(),
    }
}

/// A block of a message. Thinking and images are left out.
fn part(block: &Value) -> Option<Part> {
    match str_at(block, "/type")? {
        "text" => text_part(str_at(block, "/text")?),
        "toolCall" => {
            // Pi's tools name a file `path`.
            let input = block.get("arguments").map_or(Value::Null, |input| renamed(input, &[("path", "file_path")]));
            let id = str_at(block, "/id").unwrap_or_default().into();
            Some(Part::Call { id, name: str_at(block, "/name").unwrap_or("tool").into(), input })
        }
        _ => None,
    }
}

/// What a line is to the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    /// Read it as it comes: an entry after the selected one, or lines that are
    /// missing (`etd-gap`).
    Read,
    /// An entry on another branch, which is selected now: read that branch
    /// again.
    Branch,
    /// Nothing for a reader: the header, a broken line, an entry read before.
    Skip,
}

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    #[serde(rename = "parentId")]
    parent: Option<String>,
}

/// The entries of a session file that were read, all branches.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    /// By id: the parent, and the entry's number in `lines`.
    entries: std::collections::HashMap<String, (Option<String>, usize)>,
    /// Each entry's line, in their order, with the byte where it starts.
    lines: Vec<(u64, Vec<u8>)>,
    /// The selected entry. None: none was read yet, or lines are missing
    /// before the next one.
    leaf: Option<String>,
}

impl Tree {
    /// Takes in one line, which starts at the byte `at`.
    pub fn add(&mut self, at: u64, line: &[u8]) -> Added {
        let Ok(head) = serde_json::from_slice::<Head>(line) else { return Added::Skip };
        if head.kind == "etd-gap" {
            // What comes after does not go on from before.
            self.leaf = None;
            return Added::Read;
        }
        let Some(id) = head.id.filter(|id| !id.is_empty() && head.kind != "session") else { return Added::Skip };
        if self.entries.contains_key(&id) {
            return Added::Skip;
        }
        // The first entry read goes on from one before it, if from any.
        let follows = match (&self.leaf, &head.parent) {
            (None, _) => true,
            (Some(leaf), Some(parent)) => parent == leaf && self.entries.contains_key(leaf),
            (Some(_), None) => false,
        };
        self.entries.insert(id.clone(), (head.parent, self.lines.len()));
        self.lines.push((at, line.to_vec()));
        self.leaf = Some(id);
        if follows {
            Added::Read
        } else {
            Added::Branch
        }
    }

    /// Selects `leaf`: Pi is there now. Returns whether it is in the lines
    /// read (if not, its branch is before them: read from farther back), and
    /// whether another one was selected before.
    pub fn select(&mut self, leaf: &str) -> (bool, bool) {
        let changed = self.leaf.as_deref() != Some(leaf);
        self.leaf = Some(leaf.into());
        (self.entries.contains_key(leaf), changed)
    }

    /// The selected entry.
    pub fn leaf(&self) -> Option<&str> {
        self.leaf.as_deref()
    }

    /// Whether `id` was read.
    pub fn has(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    /// The lines of the selected branch, in their order: the selected entry,
    /// and its ancestors that were read. Never another branch's.
    pub fn branch(&self) -> Vec<(u64, &[u8])> {
        let mut path = Vec::new();
        let mut next = self.leaf.as_deref();
        while let Some((parent, number)) = next.and_then(|id| self.entries.get(id)) {
            // Broken lines can make a loop.
            if path.len() == self.entries.len() {
                break;
            }
            path.push(*number);
            next = parent.as_deref();
        }
        path.sort_unstable();
        path.dedup();
        path.into_iter().map(|number| (self.lines[number].0, self.lines[number].1.as_slice())).collect()
    }
}

/// The events of the selected branch in whole lines: `leaf`'s, else the last
/// entry's, as Pi opens the file. Lines that are missing (`etd-gap`) are on
/// no branch.
pub fn branch_events(jsonl: &[u8], leaf: Option<&str>) -> Vec<Event> {
    let mut tree = Tree::default();
    for line in jsonl.split(|&b| b == b'\n') {
        tree.add(0, line);
    }
    if let Some(leaf) = leaf {
        tree.select(leaf);
    }
    tree.branch().into_iter().flat_map(|(_, line)| events(&String::from_utf8_lossy(line))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Said;

    /// A session: the owner asks, the agent answers, the owner goes back to
    /// the first prompt with `/tree` and asks something else.
    const SIBLINGS: &str = concat!(
        r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-12-25T10:00:00.000Z","cwd":"/w"}"#,
        "\n",
        r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-12-25T10:00:01.000Z","message":{"role":"user","content":"Fix the build","timestamp":1}}"#,
        "\n",
        r#"{"type":"model_change","id":"m1","parentId":"a1","timestamp":"2026-12-25T10:00:01.500Z","provider":"anthropic","modelId":"m"}"#,
        "\n",
        r#"{"type":"message","id":"b1","parentId":"m1","timestamp":"2026-12-25T10:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Secret sibling"}],"stopReason":"stop"}}"#,
        "\n",
        r#"{"type":"message","id":"b2","parentId":"a1","timestamp":"2026-12-25T10:00:03.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"no"},{"type":"text","text":"Other answer"}],"stopReason":"stop"}}"#,
        "\n",
    );

    fn texts(events: &[Event]) -> Vec<String> {
        events.iter().map(Event::text).collect()
    }

    #[test]
    fn only_the_selected_branch() {
        assert_eq!(texts(&branch_events(SIBLINGS.as_bytes(), None)), ["Fix the build", "Other answer"]);
        assert_eq!(texts(&branch_events(SIBLINGS.as_bytes(), Some("b1"))), ["Fix the build", "Secret sibling"]);
        // A model change is on the path, and says nothing.
        assert_eq!(texts(&branch_events(SIBLINGS.as_bytes(), Some("m1"))), ["Fix the build"]);
        assert!(branch_events(SIBLINGS.as_bytes(), Some("gone")).is_empty());
    }

    #[test]
    fn a_tree_says_when_the_branch_changes() {
        let mut tree = Tree::default();
        let added: Vec<Added> = SIBLINGS.lines().map(|line| tree.add(0, line.as_bytes())).collect();
        assert_eq!(added, [Added::Skip, Added::Read, Added::Read, Added::Read, Added::Branch]);
        assert_eq!(tree.add(0, SIBLINGS.lines().nth(1).unwrap().as_bytes()), Added::Skip, "read before");
        assert_eq!(tree.leaf(), Some("b2"));
        assert_eq!((tree.select("b1"), tree.select("b1")), ((true, true), (true, false)));
        assert_eq!(tree.select("before"), (false, true));
        assert!(tree.branch().is_empty());
    }

    #[test]
    fn a_tail_without_the_root_is_one_branch() {
        // The first two entries are before what is read.
        let tail: String = SIBLINGS.lines().skip(3).map(|line| format!("{line}\n")).collect();
        assert_eq!(texts(&branch_events(tail.as_bytes(), None)), ["Other answer"]);
        assert_eq!(texts(&branch_events(tail.as_bytes(), Some("b1"))), ["Secret sibling"]);
    }

    #[test]
    fn each_message_of_pi() {
        let line = |message: &str| {
            format!(r#"{{"type":"message","id":"e","parentId":"p","timestamp":"2026-12-25T10:00:01Z","message":{message}}}"#)
        };
        let one = |message: &str| events(&line(message));
        let user = one(r#"{"role":"user","content":[{"type":"text","text":" hi "},{"type":"image","data":"x","mimeType":"image/png"}]}"#);
        assert_eq!(
            (user[0].kind, user[0].said, user[0].parent.as_deref(), user[0].text()),
            (Kind::User, Said::Prompt, Some("p"), "hi".into())
        );
        let call = one(
            r#"{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read","arguments":{"path":"Makefile"}}],"stopReason":"toolUse"}"#,
        );
        assert_eq!(
            call[0].parts,
            [Part::Call { id: "c1".into(), name: "read".into(), input: serde_json::json!({"file_path": "Makefile"}) }]
        );
        assert!(!call[0].ended);
        let failed =
            one(r#"{"role":"toolResult","toolCallId":"c1","toolName":"read","content":[{"type":"text","text":"no file"}],"isError":true}"#);
        assert_eq!(failed[0].parts, [Part::Result { id: "c1".into(), outcome: Outcome::Failed, text: "no file".into() }]);
        let stopped = one(r#"{"role":"assistant","content":[],"stopReason":"aborted"}"#);
        assert_eq!((stopped.len(), stopped[1].said), (2, Said::Interrupt));
        let error = one(r#"{"role":"assistant","content":[],"stopReason":"error","errorMessage":"overloaded"}"#);
        assert_eq!((error[0].text(), error[0].ended), ("overloaded".into(), true));
        for quiet in [
            r#"{"role":"bashExecution","command":"ls","output":"x"}"#,
            r#"{"role":"custom","customType":"x","content":"y","display":true}"#,
        ] {
            assert!(one(quiet).is_empty(), "{quiet}");
        }
        let compaction = r#"{"type":"compaction","id":"k","parentId":"e","timestamp":"2026-12-25T10:00:01Z","summary":"all of it","firstKeptEntryId":"e","tokensBefore":9}"#;
        assert_eq!((events(compaction)[0].kind, events(compaction)[0].text()), (Kind::Compacted, String::new()));
        let summary = r#"{"type":"branch_summary","id":"s","parentId":"e","timestamp":"2026-12-25T10:00:01Z","fromId":"b1","summary":"Secret sibling"}"#;
        assert!(events(summary).is_empty(), "another branch's words");
        for broken in ["", "{", "[1]", r#"{"type":"message"}"#, r#"{"type":"message","message":{"role":7}}"#] {
            assert!(events(broken).is_empty(), "{broken}");
        }
    }
}
