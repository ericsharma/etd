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
    for mut reader in reader::all(env).into_iter().filter(|r| !["claude", "pi"].contains(&r.agent())) {
        found.extend(reader.live().into_iter().map(other));
    }
    found.extend(
        crate::logbook::pi::Pi::from_env(env).map(|pi| pi.registered().into_iter().map(pi_process).collect::<Vec<_>>()).unwrap_or_default(),
    );
    // A Pi without etd's extension: its terminal works, its transcript is
    // nobody's for sure.
    for process in processes::running("pi") {
        if !found.iter().any(|f| f.pid == process.pid) {
            let cwd = process.cwd.display().to_string();
            let missing = vec!["transcript".into(), "branch".into()];
            found.push(AgentProcess { agent: "pi".into(), pid: process.pid, ppid: process.parent, cwd, missing, ..Default::default() });
        }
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
            process.state = waiting(&process.state, "claude", &transcript, None);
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
    let state = if live.agent == "grok" && grok_asks(&live.transcript) {
        "waiting".into()
    } else {
        waiting(state, live.agent, &live.transcript, None)
    };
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

/// A Pi that etd's extension registered: the model and context of the last
/// reply on the branch that it is at.
fn pi_process(pi: crate::logbook::pi::Registered) -> AgentProcess {
    let leaf = pi.leaf_now().map(String::from);
    let mut process = AgentProcess { agent: "pi".into(), pid: pi.pid, session_id: pi.session_id, cwd: pi.cwd, ..Default::default() };
    if let Some(transcript) = &pi.transcript {
        let lines = match &leaf {
            Some(leaf) => crate::logbook::pi::branch_tail(transcript, leaf, TAIL),
            None => jsonl::tail(transcript, TAIL),
        };
        let last = jsonl::Usage::last("pi", &lines.unwrap_or_default());
        (process.model, process.context) = (last.model, last.context.unwrap_or(0));
        let state = reader::States::default().of("pi", transcript);
        process.state = waiting(if state == "unknown" { "" } else { &state }, "pi", transcript, leaf.as_deref());
        process.updated = reader::written(transcript);
    }
    (process.leaf, process.missing) = (leaf, pi.missing);
    process
}

/// An idle agent whose last reply ends with a question waits for the owner.
/// Pi's on the branch at `leaf`: idle, its extension has said where it is.
fn waiting(state: &str, agent: &str, transcript: &Path, leaf: Option<&str>) -> String {
    if state == "idle" && ask::waiting(agent, transcript, leaf).ok().flatten().is_some() {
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
/// context then: what the app has for the last turn (et-transcript).
fn last_reply(agent: &str, transcript: &Path) -> (Option<String>, u64) {
    let Ok(lines) = jsonl::tail(transcript, TAIL) else { return (None, 0) };
    let last = jsonl::Usage::last(agent, &lines);
    (last.model, last.context.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logbook::reader::Reader;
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
        // The Logbook records the same process under the same session id: the
        // one the app reads its turns by, with the machine's name.
        let live = crate::logbook::claude::Claude::at(dir.path().into()).live();
        assert_eq!(live.iter().map(|l| (l.pid, l.session_id.as_str(), l.cwd.as_str())).collect::<Vec<_>>(), [(me, session, "/x")]);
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

    /// While Pi writes a turn, its registration still names the last entry
    /// of the turn before: that one would hide the turn that runs.
    #[test]
    fn pis_leaf_only_while_its_registration_is_newer_than_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let reply = |id: &str, parent: &str, model: &str, input: u64| {
            json!({"type": "message", "id": id, "parentId": parent, "message": {"role": "assistant", "model": model,
                "content": [{"type": "text", "text": "x"}], "usage": {"input": input, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": input}}})
            .to_string()
        };
        fs::write(&path, [reply("a1", "", "one", 100), reply("b1", "a1", "two", 200)].join("\n") + "\n").unwrap();
        let written = fs::metadata(&path).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let at = |leaf: &str, updated: u64, transcript: Option<&Path>| {
            let process = pi_process(crate::logbook::pi::Registered {
                pid: 1,
                cwd: "/w".into(),
                session_id: "s".into(),
                leaf: Some(leaf.into()),
                updated,
                transcript: transcript.map(Path::to_path_buf),
                missing: Vec::new(),
            });
            (process.leaf, process.model, process.context)
        };
        let file = Some(path.as_path());
        assert_eq!(at("a1", written, file), (Some("a1".into()), Some("one".into()), 100), "/tree");
        assert_eq!(at("b1", written, file), (Some("b1".into()), Some("two".into()), 200), "/tree back to the last entry");
        assert_eq!(at("a1", written - 1, file), (None, Some("two".into()), 200), "Pi wrote b1 after it said a1");
        assert_eq!(at("a1", written, None), (None, None, 0), "no session file");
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
