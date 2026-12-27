//! The lines of a Claude Code transcript: a message each, in blocks.
use serde_json::Value;

use crate::event::{str_at, text_part, type_of, Event, Kind, Outcome, Part, Said};

/// What a refused tool call has as its result.
const REFUSED: &str = "The user doesn't want to proceed with this tool use";

/// One line of a transcript.
pub fn events(line: &str) -> Vec<Event> {
    let kind = match type_of(line).as_deref() {
        Some("user") => Kind::User,
        Some("assistant") => Kind::Assistant,
        Some("system") => Kind::Compacted,
        // Many and long; few are what the owner wrote.
        Some("attachment") if line.contains("queued_command") => Kind::User,
        _ => return Vec::new(),
    };
    let Ok(entry) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let queued = str_at(&entry, "/type") == Some("attachment");
    let content = match kind {
        // Of the system lines, only that one says something here.
        Kind::Compacted if str_at(&entry, "/subtype") != Some("compact_boundary") => return Vec::new(),
        Kind::Compacted => entry.pointer("/compactMetadata/trigger"),
        // The owner wrote it while the agent worked, and it is stored only
        // here. Without `humanTurn`: a background task's note, for example.
        _ if queued => match entry.get("attachment") {
            Some(queued) if str_at(queued, "/type") == Some("queued_command") && flag(queued, "humanTurn") => queued.get("prompt"),
            _ => return Vec::new(),
        },
        _ => entry.pointer("/message/content"),
    };
    let parts = match content {
        Some(Value::String(text)) => text_part(text).into_iter().collect(),
        Some(Value::Array(blocks)) => blocks.iter().filter_map(part).collect(),
        _ => Vec::new(),
    };
    let mut event = Event::new(kind, str_at(&entry, "/uuid").unwrap_or_default(), str_at(&entry, "/timestamp"), parts);
    event.parent = str_at(&entry, "/parentUuid").map(String::from);
    (event.sidechain, event.meta, event.summary) = (flag(&entry, "isSidechain"), flag(&entry, "isMeta"), flag(&entry, "isCompactSummary"));
    event.queued = queued;
    if kind == Kind::User {
        event.said = said(&event.text());
    }
    // `stop_sequence`: Claude Code's own words, such as an API error.
    event.ended = kind == Kind::Assistant && matches!(str_at(&entry, "/message/stop_reason"), Some("end_turn" | "stop_sequence"));
    vec![event]
}

fn flag(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool) == Some(true)
}

/// A block of a message.
fn part(block: &Value) -> Option<Part> {
    let field = |name: &str| block.get(name).and_then(Value::as_str);
    let id = |name: &str| field(name).unwrap_or_default().to_string();
    match field("type")? {
        "text" => text_part(field("text")?),
        "tool_use" => {
            let input = block.get("input").cloned().unwrap_or_default();
            Some(Part::Call { id: id("id"), name: field("name").unwrap_or("tool").into(), input })
        }
        "tool_result" => {
            let text = result(block.get("content").unwrap_or(&Value::Null));
            let outcome = match block.get("is_error").and_then(Value::as_bool) {
                // Not a file or a transcript that only has these words.
                Some(true) if text.contains(REFUSED) => Outcome::Denied,
                Some(true) => Outcome::Failed,
                _ => Outcome::Done,
            };
            Some(Part::Result { id: id("tool_use_id"), outcome, text })
        }
        _ => None,
    }
}

/// What a tool gave: a string, or blocks; one that is not a text is named,
/// `[image]`.
fn result(content: &Value) -> String {
    let block = |block: &Value| match str_at(block, "/type") {
        Some("text") => str_at(block, "/text").unwrap_or_default().to_string(),
        other => format!("[{}]", other.unwrap_or("item")),
    };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks.iter().map(block).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Who a user line's text is from: Claude Code's own words start like this.
fn said(text: &str) -> Said {
    let starts = |marks: &[&str]| marks.iter().any(|m| text.starts_with(m));
    match () {
        () if starts(&["<command-", "<local-command"]) => Said::Command,
        () if starts(&["[Request interrupted"]) => Said::Interrupt,
        () if starts(&["<task-notification>"]) => Said::Note,
        () if starts(&["Caveat:"]) => Said::Caveat,
        () => Said::Prompt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let line = serde_json::json!({"type": "user", "message": {"content": text}}).to_string();
            let event = events(&line).remove(0);
            assert_eq!(event.said, by, "{text}");
            assert_eq!(event.is_prompt(), by == Said::Prompt, "{text}");
            assert_eq!(event.starts_turn(), !matches!(by, Said::Command | Said::Interrupt), "{text}");
        }
    }
}
