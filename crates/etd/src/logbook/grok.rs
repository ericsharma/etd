//! Grok Build as a Logbook source. `<grok dir>/active_sessions.json` lists
//! what runs; a session is the folder `<grok dir>/sessions/<directory>/<id>`,
//! with the transcript (`updates.jsonl`) and the state (`events.jsonl`). The
//! transcript's lines are the messages of the Agent Client Protocol:
//! `{timestamp, params: {update: {sessionUpdate, …}, _meta: {eventId, …}}}`.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;
use et_proto::time;
use serde::Deserialize;
use serde_json::Value;

use super::jsonl::{self, refused, renamed, str_at, text_part, Event, Kind, Outcome, Part, Reading};
use super::processes;
use super::reader::{alive, Live, Reader};

#[derive(Debug, Clone, Deserialize)]
struct Row {
    session_id: String,
    pid: u32,
    #[serde(default)]
    cwd: String,
    /// RFC 3339, or seconds.
    #[serde(default)]
    opened_at: Value,
}

#[derive(Debug)]
pub struct Grok {
    dir: PathBuf,
    /// Transcript paths already found, by session id.
    found: HashMap<String, PathBuf>,
}

impl Grok {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir, found: HashMap::new() }
    }

    /// The folder in `sessions` is named after the directory it runs in.
    fn transcript(&mut self, session_id: &str) -> Option<PathBuf> {
        if let Some(path) = self.found.get(session_id).filter(|p| p.is_file()) {
            return Some(path.clone());
        }
        let name = Path::new(session_id).join("updates.jsonl");
        let path = fs::read_dir(self.dir.join("sessions")).ok()?.flatten().map(|d| d.path().join(&name)).find(|p| p.is_file())?;
        self.found.insert(session_id.into(), path.clone());
        Some(path)
    }

    /// `runs`: whether a process is a Grok that runs now.
    fn listed(&mut self, runs: impl Fn(u32) -> bool) -> Vec<Live> {
        let rows = fs::read(self.dir.join("active_sessions.json")).ok();
        let rows: Vec<Row> = rows.and_then(|rows| serde_json::from_slice(&rows).ok()).unwrap_or_default();
        // After `/clear` a process has a second row: the newest is where it is.
        let mut newest: HashMap<u32, Row> = HashMap::new();
        for row in rows.into_iter().filter(|row| valid_session_id(&row.session_id) && runs(row.pid)) {
            match newest.get(&row.pid) {
                Some(other) if opened(other) > opened(&row) => {}
                _ => drop(newest.insert(row.pid, row)),
            }
        }
        let mut live: Vec<Live> = newest
            .into_values()
            .filter_map(|row| {
                let transcript = self.transcript(&row.session_id)?;
                let status = state(&transcript.with_file_name("events.jsonl"));
                Some(Live { agent: "grok", pid: row.pid, session_id: row.session_id, cwd: row.cwd, status, transcript })
            })
            .collect();
        live.sort_by_key(|l| l.pid);
        live
    }
}

impl Reader for Grok {
    fn agent(&self) -> &'static str {
        "grok"
    }

    fn live(&mut self) -> Vec<Live> {
        // A row outlives a process that was killed, and its pid can be
        // another program's by now.
        self.listed(|pid| alive(pid) && processes::is(pid, "grok"))
    }
}

fn opened(row: &Row) -> (u64, String) {
    let text = row.opened_at.as_str().unwrap_or_default();
    (row.opened_at.as_u64().or_else(|| time::parse_time(text)).unwrap_or(0), text.into())
}

/// Grok's own word: a turn runs, or it is over or waits for the owner.
fn state(events: &Path) -> String {
    let lines = jsonl::tail(events, 64 * 1024).unwrap_or_default();
    let last = lines.split(|&b| b == b'\n').rev().filter_map(|line| serde_json::from_slice::<Value>(line).ok()).find_map(|event| {
        match str_at(&event, "/type")? {
            "turn_started" => Some("busy"),
            "phase_changed" if str_at(&event, "/phase") == Some("permission_prompt") => Some("idle"),
            "phase_changed" => Some("busy"),
            "turn_ended" => Some("idle"),
            _ => None,
        }
    });
    last.unwrap_or("idle").into()
}

/// One line of a transcript (`Lines`).
pub(super) fn events(reading: &mut Reading, line: &[u8]) -> Vec<Event> {
    let Ok(entry) = serde_json::from_slice::<Value>(line) else { return Vec::new() };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_row_of_a_process_that_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let session = |id: &str, events: &str| {
            let dir = tmp.path().join("sessions/%2Fwork").join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("updates.jsonl"), "").unwrap();
            fs::write(dir.join("events.jsonl"), events).unwrap();
        };
        session("old", "");
        session("new", "{\"type\":\"turn_started\"}\n{\"type\":\"phase_changed\",\"phase\":\"streaming_text\"}\n{\"type\":\"other\"}\n");
        session("dead", "");
        session("asks", "{\"type\":\"turn_started\"}\n{\"type\":\"phase_changed\",\"phase\":\"permission_prompt\"}\n");
        let row = |id: &str, pid: u32, at: &str| serde_json::json!({"session_id": id, "pid": pid, "cwd": "/work", "opened_at": at});
        let rows = serde_json::json!([
            row("new", 7, "2026-12-25T10:05:00Z"),
            row("old", 7, "2026-12-25T10:00:00Z"),
            row("dead", 8, "2026-12-25T10:00:00Z"),
            row("asks", 9, "2026-12-25T10:00:00Z"),
            row("nofile", 10, "2026-12-25T10:00:00Z"),
            row("../x", 11, "2026-12-25T10:00:00Z"),
        ]);
        fs::write(tmp.path().join("active_sessions.json"), rows.to_string()).unwrap();
        let mut grok = Grok::at(tmp.path().into());
        let live = grok.listed(|pid| pid != 8);
        let seen: Vec<_> = live.iter().map(|l| (l.pid, l.session_id.as_str(), l.status.as_str())).collect();
        assert_eq!(seen, [(7, "new", "busy"), (9, "asks", "idle")]);
        assert_eq!(live[0].cwd, "/work");
        fs::write(tmp.path().join("active_sessions.json"), "{").unwrap();
        assert!(grok.listed(|_| true).is_empty());
    }
}
