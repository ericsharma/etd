//! The lines of a Grok Build transcript (`updates.jsonl`), the messages of
//! the Agent Client Protocol:
//! `{timestamp, params: {update: {sessionUpdate, …}, _meta: {eventId, …}}}`.
use et_proto::time;
use serde_json::Value;

use crate::event::{refused, renamed, str_at, text_part, Event, Kind, Outcome, Part, Reading};

/// One line of a transcript.
pub fn events(reading: &mut Reading, line: &str) -> Vec<Event> {
    let Ok(entry) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let Some(update) = entry.pointer("/params/update") else { return Vec::new() };
    let id = str_at(&entry, "/params/_meta/eventId").unwrap_or_default();
    let ms = entry.pointer("/params/_meta/agentTimestampMs").and_then(Value::as_u64);
    let time = ms.map(|ms| ms / 1000).or_else(|| entry.get("timestamp")?.as_u64()).map(time::iso);
    let event = |kind: Kind, parts: Vec<Part>| vec![Event::new(kind, id, time.as_deref(), parts)];
    let text = || str_at(update, "/content/text").and_then(text_part);
    let call = str_at(update, "/toolCallId").unwrap_or_default();
    match str_at(update, "/sessionUpdate").unwrap_or_default() {
        "user_message_chunk" => text().map_or_else(Vec::new, |part| event(Kind::User, vec![part])),
        "agent_message_chunk" => text().map_or_else(Vec::new, |part| event(Kind::Assistant, vec![part])),
        "tool_call" => {
            let input = update.get("rawInput").unwrap_or(&Value::Null);
            let input = renamed(input, &[("target_file", "file_path"), ("target_directory", "path")]);
            // Open calls only: an update can say twice that one is over.
            reading.calls.push(call.into());
            event(Kind::Assistant, vec![Part::Call { id: call.into(), name: str_at(update, "/title").unwrap_or("tool").into(), input }])
        }
        "tool_call_update" => {
            let failed = match str_at(update, "/status") {
                Some("completed") => false,
                Some("failed") => true,
                _ => return Vec::new(),
            };
            let Some(open) = reading.calls.iter().position(|open| open == call) else { return Vec::new() };
            reading.calls.remove(open);
            let blocks = update.get("content").and_then(Value::as_array).into_iter().flatten();
            let text = blocks.filter_map(|block| str_at(block, "/content/text")).collect::<Vec<_>>().join("\n");
            let outcome = match failed {
                true if refused(&text) => Outcome::Denied,
                true => Outcome::Failed,
                false => Outcome::Done,
            };
            event(Kind::User, vec![Part::Result { id: call.into(), outcome, text }])
        }
        "turn_completed" => {
            reading.calls.clear();
            match str_at(update, "/stop_reason") {
                Some("cancelled") => vec![Event::interrupt(id, time.as_deref())],
                _ => event(Kind::End, Vec::new()),
            }
        }
        "auto_compact_completed" => event(Kind::Compacted, vec![Part::Text("auto".into())]),
        _ => Vec::new(),
    }
}
