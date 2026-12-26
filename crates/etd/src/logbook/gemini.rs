//! Gemini CLI as a Logbook source. Its transcripts are
//! `~/.gemini/tmp/<project>/chats/session-<time>-<id>.jsonl`; a project's
//! folder says in `.project_root` which one it is (older: its name is the
//! path's SHA-256). It has no pid file and does not keep the transcript open:
//! a session is found by its folder. The first line is about the session; a
//! message is `{id, timestamp, type, content, toolCalls}`, and is written
//! again, with the same id, when its tools have run.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::jsonl::{refused, renamed, str_at, text_of, text_part, trimmed, Event, Kind, Outcome, Part, Reading, Said};
use super::processes::Process;
use super::reader::{by_folder, first_line, written, Candidate, Live, Reader, States, Watch};

#[derive(Debug)]
pub struct Gemini {
    dir: PathBuf,
    watch: Watch,
    states: States,
    /// By process.
    found: HashMap<u32, Candidate>,
}

impl Gemini {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir, watch: Watch::new("gemini"), states: States::default(), found: HashMap::new() }
    }

    /// The transcripts of the project at `cwd` written since `since`.
    fn in_folder(&self, cwd: &Path, since: u64) -> Vec<Candidate> {
        let mut found = Vec::new();
        let hash = data_encoding::HEXLOWER.encode(&Sha256::digest(cwd.as_os_str().as_encoded_bytes()));
        for project in std::fs::read_dir(self.dir.join("tmp")).into_iter().flatten().flatten() {
            let root = std::fs::read_to_string(project.path().join(".project_root")).ok();
            if root.is_none_or(|root| Path::new(root.trim()) != cwd) && *project.file_name() != *hash {
                continue;
            }
            for file in std::fs::read_dir(project.path().join("chats")).into_iter().flatten().flatten() {
                let path = file.path();
                let name = file.file_name();
                let Some(written) = written(&path).filter(|at| *at >= since) else { continue };
                if !name.to_string_lossy().starts_with("session-") || path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                let Some(about) = first_line(&path).filter(|about| str_at(about, "/kind") != Some("subagent")) else { continue };
                if let Some(id) = str_at(&about, "/sessionId").filter(|id| valid_session_id(id)) {
                    found.push(Candidate { session_id: id.into(), path, written });
                }
            }
        }
        found
    }

    fn match_up(&mut self, processes: &[Process], looked: bool) -> Vec<Live> {
        self.found.retain(|pid, _| processes.iter().any(|p| p.pid == *pid));
        for process in processes.iter().filter(|_| looked) {
            match by_folder(process, processes, self.in_folder(&process.cwd, process.started)) {
                Some(file) => self.found.insert(process.pid, file),
                None => self.found.remove(&process.pid),
            };
        }
        let live = processes.iter().filter_map(|process| {
            let Candidate { session_id, path, .. } = self.found.get(&process.pid)?.clone();
            Some(Live {
                agent: "gemini",
                pid: process.pid,
                session_id,
                cwd: process.cwd.to_string_lossy().into(),
                status: self.states.of("gemini", &path),
                transcript: path,
            })
        });
        live.collect()
    }
}

impl Reader for Gemini {
    fn agent(&self) -> &'static str {
        "gemini"
    }

    fn live(&mut self) -> Vec<Live> {
        let (processes, looked) = self.watch.look();
        let processes = processes.to_vec();
        self.match_up(&processes, looked)
    }
}

/// Its title for the session: a line that sets `summary`.
pub(super) fn title(jsonl: &[u8]) -> Option<String> {
    let lines = jsonl.split(|&b| b == b'\n').rev().filter_map(|line| serde_json::from_slice::<Value>(line).ok());
    lines.filter(|line| line.get("type").is_none()).find_map(|line| trimmed(str_at(&line, "/$set/summary").or(str_at(&line, "/summary"))))
}

/// One line of a transcript (`Lines`).
pub(super) fn events(reading: &mut Reading, line: &[u8]) -> Vec<Event> {
    let Ok(entry) = serde_json::from_slice::<Value>(line) else { return Vec::new() };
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
    if reading.text != text {
        said.extend(text_part(text));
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
    fn a_session_by_its_projects_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |project: &str, name: &str, id: &str, kind: &str| {
            let chats = tmp.path().join("tmp").join(project).join("chats");
            std::fs::create_dir_all(&chats).unwrap();
            let about = serde_json::json!({"sessionId": id, "projectHash": "x", "kind": kind});
            std::fs::write(chats.join(name), format!("{about}\n")).unwrap();
        };
        write("work", "session-2026-12-25T10-00-aaaa.jsonl", "aaaa", "main");
        write("work", "session-2026-12-25T10-01-bbbb.jsonl", "bbbb", "subagent");
        write("work", "logs.jsonl", "cccc", "main");
        std::fs::write(tmp.path().join("tmp/work/.project_root"), "/work").unwrap();
        // The path's SHA-256.
        write(&data_encoding::HEXLOWER.encode(&Sha256::digest(b"/old")), "session-1-dddd.jsonl", "dddd", "main");
        let process = |pid, cwd: &str| Process { pid, parent: 1, started: 100, cwd: cwd.into() };
        let mut gemini = Gemini::at(tmp.path().into());
        let all = [process(1, "/work"), process(2, "/old"), process(3, "/none")];
        let ids = |live: Vec<Live>| live.into_iter().map(|l| (l.pid, l.session_id)).collect::<Vec<_>>();
        assert!(gemini.match_up(&all, false).is_empty());
        let two = [(1, "aaaa".to_string()), (2, "dddd".to_string())];
        assert_eq!(ids(gemini.match_up(&all, true)), two);
        assert_eq!(ids(gemini.match_up(&all, false)), two);
        assert!(gemini.match_up(&[process(1, "/work"), process(4, "/work")], true).is_empty(), "whose is it?");
    }

    #[test]
    fn commands_are_not_paths() {
        assert!(is_command("/chat save x") && is_command("/compress"));
        assert!(!is_command("/home/x is full") && !is_command("/ is full") && !is_command("no /chat"));
    }
}
