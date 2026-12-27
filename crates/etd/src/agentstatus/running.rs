//! The running agent processes of this user: Claude Code's from its pid
//! files, the others' from the Logbook's readers, and any process of an
//! agent that has no transcript yet. For each: the manymux session it runs
//! in, its state, and the model and context of its last reply.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use et_proto::agents::AgentProcess;
use serde_json::Value;

use crate::logbook::reader::{self, alive, Live};
use crate::logbook::{ask, capture, jsonl, processes};
use crate::tmux::Env;

/// How much of a transcript's end is read for the last reply.
const TAIL: u64 = 512 * 1024;

pub(super) async fn all(env: &Env) -> Vec<AgentProcess> {
    let parents = capture::parents(env).await.unwrap_or_default();
    let leaders: HashMap<u32, String> =
        crate::mm::sessions(env).await.unwrap_or_default().into_iter().map(|(name, pid)| (pid, name)).collect();
    let env = env.clone();
    let mut found = tokio::task::spawn_blocking(move || look(&env)).await.unwrap_or_default();
    for process in &mut found {
        if let Some(parent) = parents.get(&process.pid) {
            process.ppid = *parent;
        }
        let leader = capture::owner(process.pid, &leaders, &parents);
        process.mm_session = leader.and_then(|pid| leaders.get(&pid).cloned()).unwrap_or_default();
    }
    found
}

/// Newest change first.
fn look(env: &Env) -> Vec<AgentProcess> {
    let mut found = crate::logbook::claude::dir(env).map(|dir| claude(&dir)).unwrap_or_default();
    for mut reader in reader::all(env).into_iter().filter(|r| r.agent() != "claude") {
        found.extend(reader.live().into_iter().map(other));
    }
    // Those with no transcript of their own yet.
    for (agent, program) in [("codex", "codex"), ("gemini", "gemini"), ("grok", "grok"), ("antigravity", "agy")] {
        for process in processes::running(program) {
            if !found.iter().any(|f| f.pid == process.pid) {
                let cwd = process.cwd.display().to_string();
                found.push(AgentProcess { agent: agent.into(), pid: process.pid, ppid: process.parent, cwd, ..Default::default() });
            }
        }
    }
    found.sort_by(|a, b| b.updated.cmp(&a.updated).then(a.pid.cmp(&b.pid)));
    found
}

/// Each running `claude`, by its pid file `<dir>/sessions/<pid>.json`.
fn claude(dir: &Path) -> Vec<AgentProcess> {
    let files = std::fs::read_dir(dir.join("sessions")).into_iter().flatten().flatten().map(|e| e.path());
    let files = files.filter(|path| path.extension().is_some_and(|e| e == "json"));
    let mut found = Vec::new();
    for path in files {
        let Some(file) = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else { continue };
        let Some(pid) = file.get("pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()) else { continue };
        // The file is named after its process, and outlives one that was killed.
        if path.file_stem().and_then(|s| s.to_str()) != Some(&pid.to_string()) || !alive(pid) {
            continue;
        }
        let text = |name: &str| file.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
        let session_id = text("sessionId");
        let mut process = AgentProcess {
            agent: "claude".into(),
            pid,
            cwd: text("cwd"),
            state: claude_state(&text("status")).into(),
            version: Some(text("version")).filter(|v| !v.is_empty()),
            updated: file.get("updatedAt").and_then(Value::as_u64).map(|ms| ms / 1000),
            ..Default::default()
        };
        // No transcript until the first prompt.
        if let Some(transcript) = claude_transcript(dir, &session_id) {
            (process.model, process.context) = last_reply("claude", &transcript);
            process.state = waiting(&process.state, "claude", &transcript);
        }
        process.session_id = session_id;
        found.push(process);
    }
    found
}

/// Claude's own word: `shell` (a command runs) is busy, `waiting` (for the
/// owner) stays waiting.
fn claude_state(status: &str) -> &'static str {
    match status {
        "busy" | "shell" => "busy",
        "waiting" => "waiting",
        "idle" => "idle",
        _ => "",
    }
}

fn claude_transcript(dir: &Path, session_id: &str) -> Option<PathBuf> {
    if !et_proto::logbook::valid_session_id(session_id) {
        return None;
    }
    let name = format!("{session_id}.jsonl");
    let projects = std::fs::read_dir(dir.join("projects")).ok()?.flatten();
    projects.map(|project| project.path().join(&name)).find(|path| path.is_file())
}

/// A process of another agent, from its Logbook reader.
fn other(live: Live) -> AgentProcess {
    let state = match live.status.as_str() {
        "busy" | "working" => "busy",
        "idle" => "idle",
        _ => "",
    };
    let state =
        if live.agent == "grok" && grok_asks(&live.transcript) { "waiting".into() } else { waiting(state, live.agent, &live.transcript) };
    let (model, context) = last_reply(live.agent, &live.transcript);
    AgentProcess {
        agent: live.agent.into(),
        pid: live.pid,
        session_id: live.session_id,
        cwd: live.cwd,
        model,
        context,
        state,
        updated: reader::written(&live.transcript),
        ..Default::default()
    }
}

/// An idle agent whose last reply ends with a question waits for the owner.
fn waiting(state: &str, agent: &str, transcript: &Path) -> String {
    if state == "idle" && ask::waiting(agent, transcript).ok().flatten().is_some() {
        return "waiting".into();
    }
    state.into()
}

/// Grok Build shows a permission prompt (its `events.jsonl`, next to the
/// transcript): the last phase it entered, with no turn ended since.
fn grok_asks(transcript: &Path) -> bool {
    let lines = jsonl::tail(&transcript.with_file_name("events.jsonl"), 64 * 1024).unwrap_or_default();
    let events = lines.split(|&b| b == b'\n').rev().filter_map(|line| serde_json::from_slice::<Value>(line).ok());
    let last = events
        .filter_map(|event| {
            Some((event.get("type")?.as_str()?.to_string(), event.get("phase").and_then(Value::as_str).map(str::to_string)))
        })
        .find(|(kind, _)| ["turn_started", "phase_changed", "turn_ended"].contains(&kind.as_str()));
    matches!(last, Some((kind, Some(phase))) if kind == "phase_changed" && phase == "permission_prompt")
}

/// The model of the last reply in a transcript, and the tokens of its
/// context then (what went in: the cached part too).
fn last_reply(agent: &str, transcript: &Path) -> (Option<String>, u64) {
    let Ok(lines) = jsonl::tail(transcript, TAIL) else { return (None, 0) };
    let lines: Vec<Value> = lines.split(|&b| b == b'\n').rev().filter_map(|line| serde_json::from_slice(line).ok()).collect();
    let number = |value: &Value, pointer: &str| value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    let model = |value: &Value, pointer: &str| value.pointer(pointer).and_then(Value::as_str).map(str::to_string);
    match agent {
        "claude" => lines
            .iter()
            .filter(|line| line.get("type").and_then(Value::as_str) == Some("assistant"))
            .find(|line| line.pointer("/message/model").and_then(Value::as_str).is_some_and(|m| m != "<synthetic>"))
            .map(|line| {
                let tokens = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"];
                (model(line, "/message/model"), tokens.iter().map(|t| number(line, &format!("/message/usage/{t}"))).sum())
            })
            .unwrap_or_default(),
        "codex" => {
            let is = |line: &&Value, kind: &str| line.get("type").and_then(Value::as_str) == Some(kind);
            let turn = lines.iter().find(|line| is(line, "turn_context"));
            let count =
                lines.iter().filter(|line| is(line, "event_msg")).find(|line| line.pointer("/payload/info/last_token_usage").is_some());
            (turn.and_then(|t| model(t, "/payload/model")), count.map_or(0, |c| number(c, "/payload/info/last_token_usage/input_tokens")))
        }
        "gemini" => lines
            .iter()
            .find(|line| line.get("type").and_then(Value::as_str) == Some("gemini") && line.get("model").is_some())
            .map(|line| (model(line, "/model"), number(line, "/tokens/input")))
            .unwrap_or_default(),
        _ => (None, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn claudes_processes_with_their_state_model_and_context() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let session = "0b7c3a52-46b1-4a35-8f2c-6f0b6d7a3b11";
        fs::create_dir_all(dir.path().join("sessions")).unwrap();
        fs::create_dir_all(dir.path().join("projects/-x")).unwrap();
        let pid_file = json!({"pid": me, "sessionId": session, "cwd": "/x", "status": "waiting", "version": "2.1.4", "updatedAt": 1_798_000_000_123u64});
        fs::write(dir.path().join(format!("sessions/{me}.json")), pid_file.to_string()).unwrap();
        // A process that ended, and a file not named after its process.
        fs::write(dir.path().join("sessions/999999.json"), json!({"pid": 999_999, "sessionId": session}).to_string()).unwrap();
        fs::write(dir.path().join("sessions/1.json"), json!({"pid": me, "sessionId": session}).to_string()).unwrap();
        let reply = |model: &str, input: u64| {
            json!({"type": "assistant", "message": {"model": model, "usage": {"input_tokens": input, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 10}}}).to_string()
        };
        let transcript = [reply("claude-opus-5-5", 5), reply("<synthetic>", 0)].join("\n") + "\n";
        fs::write(dir.path().join(format!("projects/-x/{session}.jsonl")), transcript).unwrap();

        let found = claude(dir.path());
        assert_eq!(found.len(), 1);
        let process = &found[0];
        assert_eq!((process.pid, process.session_id.as_str(), process.cwd.as_str()), (me, session, "/x"));
        assert_eq!((process.state.as_str(), process.version.as_deref(), process.updated), ("waiting", Some("2.1.4"), Some(1_798_000_000)));
        assert_eq!((process.model.as_deref(), process.context), (Some("claude-opus-5-5"), 1015));
    }

    #[test]
    fn claudes_states() {
        let states: Vec<&str> = ["busy", "shell", "waiting", "idle", "new"].iter().map(|s| claude_state(s)).collect();
        assert_eq!(states, ["busy", "busy", "waiting", "idle", ""]);
    }

    #[test]
    fn the_last_reply_of_codex_and_gemini() {
        let dir = tempfile::tempdir().unwrap();
        let codex = dir.path().join("codex.jsonl");
        let lines = [
            json!({"type": "turn_context", "payload": {"model": "gpt-5-codex"}}),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 52_000, "output_tokens": 300}}}}),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": null}}),
        ];
        fs::write(&codex, lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
        assert_eq!(last_reply("codex", &codex), (Some("gpt-5-codex".into()), 52_000));

        let gemini = dir.path().join("gemini.jsonl");
        let lines = [json!({"type": "gemini", "model": "gemini-3-pro", "tokens": {"input": 9000, "total": 9100}}), json!({"type": "user"})];
        fs::write(&gemini, lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
        assert_eq!(last_reply("gemini", &gemini), (Some("gemini-3-pro".into()), 9000));
        assert_eq!(last_reply("antigravity", &gemini), (None, 0));
    }

    #[test]
    fn grok_waits_at_a_permission_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("updates.jsonl");
        let events = |lines: &[Value]| {
            fs::write(dir.path().join("events.jsonl"), lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap()
        };
        events(&[
            json!({"type": "turn_started"}),
            json!({"type": "phase_changed", "phase": "permission_prompt"}),
            json!({"type": "other"}),
        ]);
        assert!(grok_asks(&transcript));
        events(&[json!({"type": "phase_changed", "phase": "permission_prompt"}), json!({"type": "turn_ended"})]);
        assert!(!grok_asks(&transcript));
    }
}
