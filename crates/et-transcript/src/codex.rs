//! The lines of a Codex transcript: `{timestamp, type, payload}`. The
//! owner's prompts are taken from the `event_msg` lines (among the
//! `response_item`s of the user are also the texts that Codex puts in),
//! replies and tool calls from `response_item`.
use serde_json::{json, Value};

use crate::event::{refused, renamed, str_at, text_of, text_part, type_of, Event, Kind, Outcome, Part};

/// One line of a transcript.
pub fn events(line: &str) -> Vec<Event> {
    if !matches!(type_of(line).as_deref(), Some("response_item" | "event_msg" | "compacted")) {
        return Vec::new();
    }
    let Ok(entry) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let time = str_at(&entry, "/timestamp");
    let payload = entry.get("payload").unwrap_or(&Value::Null);
    let field = |name: &str| payload.get(name).and_then(Value::as_str);
    // Few lines have an id of their own; the time is to the millisecond.
    let id = field("id").or(str_at(payload, "/item/id")).or(time).unwrap_or_default();
    let event = |kind: Kind, parts: Vec<Part>| vec![Event::new(kind, id, time, parts)];
    let call = |name: &str, input: Value| {
        let id = field("call_id").or(field("id")).unwrap_or_default().to_string();
        event(Kind::Assistant, vec![Part::Call { id, name: name.into(), input }])
    };
    if str_at(&entry, "/type") == Some("compacted") {
        return event(Kind::Compacted, Vec::new());
    }
    match field("type").unwrap_or_default() {
        // An older and a newer way to write the owner's prompt: never both.
        "user_message" => text_part(field("message").unwrap_or_default()).map_or_else(Vec::new, |part| event(Kind::User, vec![part])),
        "item_completed" if str_at(payload, "/item/type") == Some("UserMessage") => {
            let text = text_of(payload.pointer("/item/content").unwrap_or(&Value::Null));
            text_part(&text).map_or_else(Vec::new, |part| event(Kind::User, vec![part]))
        }
        "task_complete" | "turn_complete" => event(Kind::End, Vec::new()),
        "turn_aborted" if field("reason") == Some("interrupted") => vec![Event::interrupt(id, time)],
        "turn_aborted" => event(Kind::End, Vec::new()),
        "message" if field("role") == Some("assistant") => {
            let text = text_part(&text_of(payload.get("content").unwrap_or(&Value::Null)));
            text.map_or_else(Vec::new, |part| event(Kind::Assistant, vec![part]))
        }
        "function_call" => {
            let input = serde_json::from_str(field("arguments").unwrap_or_default()).unwrap_or_default();
            call(field("name").unwrap_or("tool"), arguments(&input))
        }
        "custom_tool_call" => {
            let (name, input) = (field("name").unwrap_or("tool"), field("input").unwrap_or_default());
            call(name, patched(input).map_or_else(|| json!({"command": input}), |file| json!({"file_path": file})))
        }
        "local_shell_call" => call("shell", arguments(payload.get("action").unwrap_or(&Value::Null))),
        "web_search_call" => call("web_search", payload.get("action").cloned().unwrap_or_default()),
        "function_call_output" | "custom_tool_call_output" => {
            let (outcome, text) = output(payload.get("output").unwrap_or(&Value::Null));
            event(Kind::User, vec![Part::Result { id: field("call_id").unwrap_or_default().into(), outcome, text }])
        }
        _ => Vec::new(),
    }
}

/// A tool's arguments: a command can be a list, `["bash", "-lc", "ls"]`.
fn arguments(input: &Value) -> Value {
    let mut input = renamed(input, &[("cmd", "command")]);
    let words = input.get("command").and_then(Value::as_array);
    let words: Option<Vec<&str>> = words.and_then(|words| words.iter().map(Value::as_str).collect());
    let command = words.map(|words| match words[..] {
        [_, flags, script] if flags.starts_with('-') && flags.ends_with('c') => script.to_string(),
        _ => words.join(" "),
    });
    if let Some(command) = command {
        input["command"] = command.into();
    }
    input
}

/// The first file that an `apply_patch` changes.
fn patched(patch: &str) -> Option<&str> {
    let mark = |line: &'_ str| ["*** Update File: ", "*** Add File: ", "*** Delete File: "].iter().any(|m| line.starts_with(m));
    patch.lines().find(|line| mark(line)).and_then(|line| line.split_once(": ")).map(|(_, file)| file.trim())
}

/// How a call went, and what it gave: some lines about it, `Output:`, and the
/// program's own text.
fn output(output: &Value) -> (Outcome, String) {
    let mut text = text_of(output.get("content").unwrap_or(output));
    // As older versions wrote it: JSON in the string.
    let older = serde_json::from_str::<Value>(&text).ok();
    let older = older.as_ref().and_then(|o| Some((str_at(o, "/output")?, o.pointer("/metadata/exit_code")?.as_i64()?)));
    if let Some((said, code)) = older {
        text = format!("Exit code: {code}\nOutput:\n{said}");
    }
    if refused(&text) {
        return (Outcome::Denied, text);
    }
    let about = text.lines().take(8).take_while(|line| *line != "Output:");
    let code = about.filter_map(|line| line.strip_prefix("Exit code: ").or(line.strip_prefix("Process exited with code ")));
    let failed = code.map(str::trim).any(|code| code != "0");
    let said = text.split_once("Output:\n").map(|(_, said)| said).filter(|said| !said.trim().is_empty());
    (if failed { Outcome::Failed } else { Outcome::Done }, said.unwrap_or(&text).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn how_a_call_went() {
        let of = |text: &str| output(&text.into());
        assert_eq!(of("Exit code: 0\nWall time: 0.1 seconds\nOutput:\nok"), (Outcome::Done, "ok".into()));
        assert_eq!(of("Exit code: 101\nWall time: 3 seconds\nOutput:\nerror: x"), (Outcome::Failed, "error: x".into()));
        assert_eq!(of("Wall time: 1\nProcess exited with code 2\nOutput:\n").0, Outcome::Failed);
        // The program's own words are not Codex's.
        assert_eq!(of("Exit code: 0\nOutput:\nExit code: 1").0, Outcome::Done);
        assert_eq!(of("exec command rejected by user").0, Outcome::Denied);
        assert_eq!(of(r#"{"output":"boom","metadata":{"exit_code":1}}"#), (Outcome::Failed, "boom".into()));
        assert_eq!(output(&json!([{"type": "input_text", "text": "seen"}])), (Outcome::Done, "seen".into()));
    }
}
