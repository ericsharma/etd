//! Antigravity CLI (`agy`) as a Logbook source. Its transcripts are
//! `<agy dir>/brain/<id>/.system_generated/logs/transcript.jsonl`. It has no
//! pid file; the process keeps `<agy dir>/presence/<id>.lock` open for the
//! conversation it is in. A line is a step: `{step_index, type, status,
//! created_at, content, tool_calls}`. The results of a step's calls are the
//! steps after it, in the order of the calls.
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;
use serde_json::Value;

use super::jsonl::{self, refused, renamed, str_at, text_part, Event, Kind, Outcome, Part, Reading};
use super::processes::{open_files, Process};
use super::reader::{Live, Reader, States, Watch};

#[derive(Debug)]
pub struct Antigravity {
    dir: PathBuf,
    watch: Watch,
    states: States,
}

impl Antigravity {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir, watch: Watch::new("agy"), states: States::default() }
    }

    /// `open`: the files a process has open.
    fn match_up(&mut self, processes: &[Process], open: impl Fn(u32) -> Vec<PathBuf>) -> Vec<Live> {
        let presence = self.dir.join("presence");
        let presence = presence.canonicalize().unwrap_or(presence);
        let id_of = |file: &Path| {
            let id = file.strip_prefix(&presence).ok()?.to_str()?.strip_suffix(".lock")?;
            valid_session_id(id).then(|| id.to_string())
        };
        let live = processes.iter().filter_map(|process| {
            let mut ids: Vec<String> = open(process.pid).iter().filter_map(|file| id_of(file)).collect();
            ids.dedup();
            // More than one: which of them it is in, nobody can say.
            let [id] = &ids[..] else { return None };
            let transcript = self.dir.join("brain").join(id).join(".system_generated/logs/transcript.jsonl");
            transcript.is_file().then(|| Live {
                agent: "antigravity",
                pid: process.pid,
                session_id: id.clone(),
                cwd: process.cwd.to_string_lossy().into(),
                status: self.states.of("antigravity", &transcript),
                transcript,
            })
        });
        live.collect::<Vec<_>>()
    }
}

impl Reader for Antigravity {
    fn agent(&self) -> &'static str {
        "antigravity"
    }

    fn live(&mut self) -> Vec<Live> {
        let processes = self.watch.look().0.to_vec();
        self.match_up(&processes, open_files)
    }
}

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

/// One line of a transcript (`Lines`).
pub(super) fn events(_: &mut Reading, line: &[u8]) -> Vec<Event> {
    let kind = match jsonl::type_of(line).as_deref() {
        Some("USER_INPUT") => Kind::User,
        Some("PLANNER_RESPONSE") => Kind::Assistant,
        Some("GENERIC") => Kind::End,
        Some("CHECKPOINT") => Kind::Compacted,
        _ => return Vec::new(),
    };
    let Ok(entry) = serde_json::from_slice::<Value>(line) else { return Vec::new() };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_conversation_whose_lock_is_open() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        for id in ["one", "two"] {
            let logs = dir.join("brain").join(id).join(".system_generated/logs");
            std::fs::create_dir_all(&logs).unwrap();
            std::fs::write(logs.join("transcript.jsonl"), "{\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n").unwrap();
        }
        let lock = |id: &str| dir.join("presence").join(format!("{id}.lock"));
        let process = |pid| Process { pid, parent: 1, started: 0, cwd: "/work".into() };
        let mut agy = Antigravity::at(dir.clone());
        // 1 and 2 share a folder; 3 has a conversation without a transcript.
        let live = agy.match_up(&[process(1), process(2), process(3), process(4)], |pid| match pid {
            1 => vec!["/dev/null".into(), lock("one")],
            2 => vec![lock("two")],
            3 => vec![lock("three")],
            _ => vec![lock("one"), lock("two")],
        });
        let seen: Vec<_> = live.iter().map(|l| (l.pid, l.session_id.as_str(), l.status.as_str())).collect();
        assert_eq!(seen, [(1, "one", "busy"), (2, "two", "busy")]);
    }
}
