//! The lines of a Gemini CLI transcript. The first is about the session; a
//! message is `{id, timestamp, type, content, toolCalls}`, and is written
//! again, with the same id, when its tools have run.
use serde_json::Value;

use crate::event::{refused, renamed, str_at, text_of, text_part, trimmed, Event, Kind, Outcome, Part, Reading, Said};

/// Its title for the session: a line that sets `summary`.
pub fn title(jsonl: &[u8]) -> Option<String> {
    let lines = jsonl.split(|&b| b == b'\n').rev().filter_map(|line| serde_json::from_slice::<Value>(line).ok());
    lines.filter(|line| line.get("type").is_none()).find_map(|line| trimmed(str_at(&line, "/$set/summary").or(str_at(&line, "/summary"))))
}

/// One line of a transcript.
pub fn events(reading: &mut Reading, line: &str) -> Vec<Event> {
    let Ok(entry) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let (id, time) = (str_at(&entry, "/id").unwrap_or_default(), str_at(&entry, "/timestamp"));
    let content = entry.get("content").unwrap_or(&Value::Null);
    // One part alone is not in a list.
    let text = str_at(content, "/text").map_or_else(|| text_of(content), String::from);
    match str_at(&entry, "/type") {
        Some("user") => {
            // Without a text: the results of tools, which are in `toolCalls`.
            let Some(part) = text_part(&text) else { return Vec::new() };
            let mut event = Event::new(Kind::User, id, time, vec![part]);
            event.meta = ["<session_context>", "<hook_context>"].iter().any(|mark| text.trim_start().starts_with(mark));
            if is_command(text.trim()) {
                event.said = Said::Command;
            }
            vec![event]
        }
        Some("info") if text.starts_with("Request cancelled") => vec![Event::interrupt(id, time)],
        Some("gemini") => message(reading, id, time, &text, entry.get("toolCalls").and_then(Value::as_array)),
        _ => Vec::new(),
    }
}

/// What is new in a message since it was written the last time.
fn message(reading: &mut Reading, id: &str, time: Option<&str>, text: &str, calls: Option<&Vec<Value>>) -> Vec<Event> {
    if id.is_empty() || reading.last != id {
        *reading = Reading { last: id.into(), ..Reading::default() };
    }
    let (mut said, mut results) = (Vec::new(), Vec::new());
    let mut rewritten = false;
    if reading.text != text {
        said.extend(text_part(text));
        rewritten = !reading.text.trim().is_empty();
        reading.text = text.into();
    }
    let mut new = |mark: String| {
        let new = !reading.calls.contains(&mark);
        if new {
            reading.calls.push(mark);
        }
        new
    };
    for call in calls.into_iter().flatten() {
        let call_id = str_at(call, "/id").unwrap_or_default().to_string();
        if new(call_id.clone()) {
            let input = renamed(call.get("args").unwrap_or(&Value::Null), &[("dir_path", "path"), ("absolute_path", "file_path")]);
            said.push(Part::Call { id: call_id.clone(), name: str_at(call, "/name").unwrap_or("tool").into(), input });
        }
        let text = result_text(call);
        let outcome = match str_at(call, "/status") {
            Some("success") => Outcome::Done,
            Some("cancelled") => Outcome::Denied,
            Some("error") if refused(&text) => Outcome::Denied,
            Some("error") => Outcome::Failed,
            // It runs, or waits for the owner.
            _ => continue,
        };
        if new(format!("{call_id} ended")) {
            results.push(Part::Result { id: call_id, outcome, text });
        }
    }
    let mut events = Vec::new();
    if !said.is_empty() {
        let mut event = Event::new(Kind::Assistant, id, time, said);
        // No line says that a turn is over. A message with a text and a tool
        // looks like the last one too, until the tool has run.
        event.ended = calls.is_none_or(|calls| calls.is_empty());
        event.rewritten = rewritten;
        events.push(event);
    }
    if !results.is_empty() {
        events.push(Event::new(Kind::User, id, time, results));
    }
    events
}

/// `result`: a list of `{functionResponse: {response: {output | error}}}`.
fn result_text(call: &Value) -> String {
    let results = call.get("result").and_then(Value::as_array).into_iter().flatten();
    let texts = results.filter_map(|part| {
        let response = part.pointer("/functionResponse/response");
        response.and_then(|r| str_at(r, "/error").or(str_at(r, "/output"))).or(str_at(part, "/text"))
    });
    texts.collect::<Vec<_>>().join("\n")
}

/// `/compress`, not a prompt that starts with a path.
fn is_command(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or_default();
    word.strip_prefix('/').is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_not_paths() {
        assert!(is_command("/chat save x") && is_command("/compress"));
        assert!(!is_command("/home/x is full") && !is_command("/ is full") && !is_command("no /chat"));
    }
}
