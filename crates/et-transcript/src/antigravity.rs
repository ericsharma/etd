//! The lines of an Antigravity CLI transcript. Each is a step: `{step_index,
//! type, status, created_at, content, tool_calls}`. The results of a step's
//! calls are the steps after it, in the order of the calls.
use serde_json::Value;

use crate::event::{refused, renamed, str_at, text_part, type_of, Event, Kind, Outcome, Part};

/// Its names for what Claude Code has in its tools' input.
const NAMES: [(&str, &str); 7] = [
    ("CommandLine", "command"),
    ("AbsolutePath", "file_path"),
    ("TargetFile", "file_path"),
    ("Path", "path"),
    ("DirectoryPath", "path"),
    ("Query", "query"),
    ("Prompt", "prompt"),
];

/// One line of a transcript.
pub fn events(line: &str) -> Vec<Event> {
    let kind = match type_of(line).as_deref() {
        Some("USER_INPUT") => Kind::User,
        Some("PLANNER_RESPONSE") => Kind::Assistant,
        Some("GENERIC") => Kind::End,
        Some("CHECKPOINT") => Kind::Compacted,
        _ => return Vec::new(),
    };
    let Ok(entry) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let time = str_at(&entry, "/created_at");
    let step = entry.get("step_index").and_then(Value::as_u64).unwrap_or(0);
    // The number alone is in every session.
    let id = format!("{step}@{}", time.unwrap_or_default());
    let event = |kind: Kind, parts: Vec<Part>| Event::new(kind, &id, time, parts);
    let content = str_at(&entry, "/content").unwrap_or_default();
    match kind {
        Kind::User => text_part(request(content)).map(|part| event(Kind::User, vec![part])).into_iter().collect(),
        Kind::Assistant => {
            let calls = entry.get("tool_calls").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
            let mut parts: Vec<Part> = text_part(content).into_iter().collect();
            parts.extend(calls.iter().zip(step + 1..).map(|(call, result)| Part::Call {
                id: result.to_string(),
                name: str_at(call, "/name").unwrap_or("tool").into(),
                input: renamed(&decoded(call.get("args").unwrap_or(&Value::Null)), &NAMES),
            }));
            let mut event = event(Kind::Assistant, parts);
            event.ended = calls.is_empty();
            vec![event]
        }
        Kind::Compacted => vec![event(Kind::Compacted, Vec::new())],
        // `GENERIC`: a tool's result.
        _ => {
            let text = str_at(&entry, "/error").filter(|error| !error.is_empty()).unwrap_or(content);
            let outcome = match str_at(&entry, "/status") {
                _ if refused(text) => Outcome::Denied,
                Some("ERROR") => Outcome::Failed,
                _ if text.starts_with("Encountered error in step execution") => Outcome::Failed,
                _ => Outcome::Done,
            };
            vec![event(Kind::User, vec![Part::Result { id: step.to_string(), outcome, text: text.into() }])]
        }
    }
}

/// The owner's words; `agy` adds the time and its settings after them.
fn request(content: &str) -> &str {
    let inner = content.split_once("<USER_REQUEST>").map(|(_, rest)| rest);
    inner.map_or(content, |rest| rest.split_once("</USER_REQUEST>").map_or(rest, |(request, _)| request))
}

/// `args`: each value is JSON in a string, `"CommandLine": "\"pwd\""`.
fn decoded(args: &Value) -> Value {
    let Value::Object(fields) = args else { return args.clone() };
    let decode = |value: &Value| value.as_str().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_else(|| value.clone());
    fields.iter().map(|(name, value)| (name.clone(), decode(value))).collect::<serde_json::Map<_, _>>().into()
}
