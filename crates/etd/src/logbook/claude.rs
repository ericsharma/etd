//! Claude Code as a Logbook source. Each running `claude` writes
//! `<claude dir>/sessions/<pid>.json` with its session id, working directory
//! and state; its transcript is `<claude dir>/projects/<dir>/<session id>.jsonl`.
//! The session id in the pid file changes while the process runs (`/clear`),
//! so it is read again each time (PLAN-logbook §5, L0). It is JSONL, one
//! line per message (`events`).
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use super::jsonl::{self, str_at, text_of, text_part, Event, Kind, Outcome, Part, Reading, Said};
use super::reader::alive;
pub use super::reader::{Live, Reader};
use crate::tmux::Env;

#[derive(Debug, Deserialize)]
struct PidFile {
    pid: u32,
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    status: Option<String>,
}

/// Claude Code's folder: `$CLAUDE_CONFIG_DIR`, else `~/.claude`, of `env`.
pub fn dir(env: &Env) -> Option<PathBuf> {
    match env.get("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(crate::ops::home(env).ok()?.join(".claude")),
    }
}

#[derive(Debug)]
pub struct Claude {
    dir: PathBuf,
    /// Transcript paths already found, by session id.
    found: HashMap<String, PathBuf>,
}

impl Claude {
    /// `$CLAUDE_CONFIG_DIR`, else `~/.claude`, of the login environment.
    pub fn from_env(env: &Env) -> Option<Self> {
        dir(env).map(Self::at)
    }

    pub fn at(dir: PathBuf) -> Self {
        Self { dir, found: HashMap::new() }
    }

    /// The transcript of `session_id`: the project folder is named after the
    /// directory Claude started in, so look in each.
    fn transcript(&mut self, session_id: &str) -> Option<PathBuf> {
        if let Some(path) = self.found.get(session_id).filter(|p| p.is_file()) {
            return Some(path.clone());
        }
        let name = format!("{session_id}.jsonl");
        let path = fs::read_dir(self.dir.join("projects")).ok()?.flatten().map(|d| d.path().join(&name)).find(|p| p.is_file())?;
        self.found.insert(session_id.into(), path.clone());
        Some(path)
    }
}

fn read_pid_file(path: &Path) -> Option<PidFile> {
    let file: PidFile = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    // The file is named after its process.
    (path.file_stem()?.to_str()? == file.pid.to_string()).then_some(file)
}

impl Reader for Claude {
    fn agent(&self) -> &'static str {
        "claude"
    }

    fn resumed(&mut self, args: &[String]) -> Option<(String, PathBuf)> {
        let id = resume_id(args)?;
        let path = self.transcript(&id)?;
        Some((id, path))
    }

    fn live(&mut self) -> Vec<Live> {
        let Ok(dir) = fs::read_dir(self.dir.join("sessions")) else {
            return Vec::new();
        };
        let mut live = Vec::new();
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            // A pid file outlives a process that was killed.
            let Some(file) = read_pid_file(&path).filter(|f| alive(f.pid)) else {
                continue;
            };
            if !valid_session_id(&file.session_id) {
                debug!("{}: not a session id", path.display());
                continue;
            }
            // No transcript until the first prompt.
            let Some(transcript) = self.transcript(&file.session_id) else {
                continue;
            };
            live.push(Live {
                agent: "claude",
                pid: file.pid,
                session_id: file.session_id,
                cwd: file.cwd,
                status: status(file.status.as_deref()),
                transcript,
            });
        }
        live.sort_by_key(|l| l.pid);
        live
    }
}

/// The session id after `--resume` (or `-r`) in the arguments of a `claude`.
/// After `--` is only the prompt.
fn resume_id(args: &[String]) -> Option<String> {
    let mut args = args.iter().map(String::as_str).take_while(|arg| *arg != "--");
    while let Some(arg) = args.next() {
        let id = match arg {
            "--resume" | "-r" => args.next(),
            _ => arg.strip_prefix("--resume="),
        };
        if let Some(id) = id.filter(|id| valid_session_id(id)) {
            return Some(id.to_string());
        }
    }
    None
}

/// The Logbook's status (`busy`, `idle`) for Claude's own: `shell` (a shell
/// command runs) is busy; `waiting` (a question to the owner) is idle.
fn status(claude: Option<&str>) -> String {
    match claude {
        Some("busy" | "shell") => "busy",
        Some("idle" | "waiting") => "idle",
        Some(other) => other,
        None => "unknown",
    }
    .into()
}

/// What a refused tool call has as its result.
const REFUSED: &str = "The user doesn't want to proceed with this tool use";

/// One line of a transcript (`Lines`).
pub(super) fn events(_: &mut Reading, line: &[u8]) -> Vec<Event> {
    let kind = match jsonl::type_of(line).as_deref() {
        Some("user") => Kind::User,
        Some("assistant") => Kind::Assistant,
        Some("system") => Kind::Compacted,
        _ => return Vec::new(),
    };
    let Ok(entry) = serde_json::from_slice::<Value>(line) else { return Vec::new() };
    let parts = match kind {
        // Of the system lines, only that one says something here.
        Kind::Compacted if str_at(&entry, "/subtype") != Some("compact_boundary") => return Vec::new(),
        Kind::Compacted => str_at(&entry, "/compactMetadata/trigger").and_then(text_part).into_iter().collect(),
        _ => match entry.pointer("/message/content") {
            Some(Value::String(text)) => text_part(text).into_iter().collect(),
            Some(Value::Array(blocks)) => blocks.iter().filter_map(part).collect(),
            _ => Vec::new(),
        },
    };
    let flag = |name: &str| entry.get(name).and_then(Value::as_bool) == Some(true);
    let mut event = Event::new(kind, str_at(&entry, "/uuid").unwrap_or_default(), str_at(&entry, "/timestamp"), parts);
    (event.sidechain, event.meta, event.summary) = (flag("isSidechain"), flag("isMeta"), flag("isCompactSummary"));
    if kind == Kind::User {
        event.said = said(&event.text());
    }
    event.ended = kind == Kind::Assistant && str_at(&entry, "/message/stop_reason") == Some("end_turn");
    vec![event]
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
            let text = text_of(block.get("content").unwrap_or(&Value::Null));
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
            let event = events(&mut Reading::default(), line.as_bytes()).remove(0);
            assert_eq!(event.said, by, "{text}");
            assert_eq!(event.is_prompt(), by == Said::Prompt, "{text}");
            assert_eq!(event.starts_turn(), !matches!(by, Said::Command | Said::Interrupt), "{text}");
        }
    }

    #[test]
    fn resumed_session_ids() {
        let id = "14bbbb56-d376-4aeb-868a-1e3b09abb04e";
        let resumes = |args: &[&str]| resume_id(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(resumes(&["claude", "--resume", id]).as_deref(), Some(id));
        assert_eq!(resumes(&["/nix/store/x/claude", "--model", "opus", "-r", id, "--verbose"]).as_deref(), Some(id));
        assert_eq!(resumes(&["claude", &format!("--resume={id}")]).as_deref(), Some(id));
        assert_eq!(resumes(&["claude", "--continue"]), None);
        assert_eq!(resumes(&["claude", "--resume"]), None);
        assert_eq!(resumes(&["claude", "--resume", "../x"]), None);
        // A prompt that only speaks of it.
        assert_eq!(resumes(&["claude", &format!("why does claude --resume {id} fail?")]), None);
        assert_eq!(resumes(&["claude", "--", "--resume", id]), None);
    }

    #[test]
    fn claude_statuses_become_busy_or_idle() {
        let got: Vec<String> = [Some("busy"), Some("shell"), Some("idle"), Some("waiting"), None].map(status).into();
        assert_eq!(got, ["busy", "busy", "idle", "idle", "unknown"]);
    }

    #[test]
    fn live_agents_with_transcripts_only() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path();
        fs::create_dir_all(claude.join("sessions")).unwrap();
        fs::create_dir_all(claude.join("projects/-home-eric")).unwrap();
        let me = std::process::id();
        let id = "23eba963-d720-4ef2-be81-4c77fa6c9f7b";
        // This process is alive; 2 000 000 000 is above every pid limit.
        let write = |pid: u32, sid: &str| {
            let text = format!(r#"{{"pid":{pid},"sessionId":"{sid}","cwd":"/home/eric","status":"busy","kind":"interactive"}}"#);
            fs::write(claude.join(format!("sessions/{pid}.json")), text).unwrap();
        };
        write(me, id);
        write(2_000_000_000, "dead-session");
        let mut reader = Claude::at(claude.into());
        assert!(reader.live().is_empty(), "no transcript yet");
        let transcript = claude.join(format!("projects/-home-eric/{id}.jsonl"));
        fs::write(&transcript, "{}\n").unwrap();
        let live = reader.live();
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!((live[0].pid, live[0].session_id.as_str(), live[0].status.as_str()), (me, id, "busy"));
        assert_eq!(live[0].transcript, transcript);
        // A pid file whose name is not its pid is ignored.
        fs::rename(claude.join(format!("sessions/{me}.json")), claude.join("sessions/12.json")).unwrap();
        assert!(reader.live().is_empty());
    }

    #[test]
    fn config_dir_from_the_environment() {
        let env: Env = [("HOME".to_string(), "/h".to_string())].into_iter().collect();
        assert_eq!(Claude::from_env(&env).unwrap().dir, Path::new("/h/.claude"));
        let env: Env = [("HOME".to_string(), "/h".to_string()), ("CLAUDE_CONFIG_DIR".to_string(), "/c".to_string())].into_iter().collect();
        assert_eq!(Claude::from_env(&env).unwrap().dir, Path::new("/c"));
    }
}
