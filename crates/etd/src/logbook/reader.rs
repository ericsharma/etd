//! The Logbook's sources: for each AI agent CLI, which of its processes run
//! and the transcript that each writes (et-ios docs/PLAN-multi-agent.md
//! §4.3). What the lines of a transcript say is in jsonl.rs.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::antigravity::Antigravity;
use super::claude::Claude;
use super::codex::Codex;
use super::gemini::Gemini;
use super::grok::Grok;
use super::jsonl::{self, Kind, Said};
use super::pi::Pi;
use super::processes::{self, Process};
use crate::tmux::Env;

/// A running agent and its transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    /// The id of its profile (et-proto agents.rs).
    pub agent: &'static str,
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    /// `busy` or `idle`, or what the agent says.
    pub status: String,
    pub transcript: PathBuf,
    /// Pi: the entry it is at, when that is not its last line's (`/tree`
    /// with no new line). None for the others.
    pub leaf: Option<String>,
}

/// An agent whose transcripts the Logbook records.
pub trait Reader: Send {
    /// The name in `Live::agent`.
    fn agent(&self) -> &'static str;
    /// The running agents of this user that have a transcript.
    fn live(&mut self) -> Vec<Live>;
    /// The transcript that an agent started with these arguments goes on
    /// from, when that is another file (`claude --resume <id>`): its session
    /// id and file.
    fn resumed(&mut self, _args: &[String]) -> Option<(String, PathBuf)> {
        None
    }
}

/// A reader for each agent that has one. Empty: no home directory.
pub fn all(env: &Env) -> Vec<Box<dyn Reader>> {
    let mut readers: Vec<Box<dyn Reader>> = Vec::new();
    if let Some(claude) = Claude::from_env(env) {
        readers.push(Box::new(claude));
    }
    if let Ok(home) = crate::ops::home(env) {
        let dir = |variable: &str, folder: &str| match env.get(variable).filter(|d| !d.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => home.join(folder),
        };
        readers.push(Box::new(Codex::at(dir("CODEX_HOME", ".codex"))));
        readers.push(Box::new(Gemini::at(home.join(".gemini"))));
        readers.push(Box::new(Grok::at(dir("GROK_HOME", ".grok"))));
        readers.push(Box::new(Antigravity::at(home.join(".gemini/antigravity-cli"))));
    }
    // Only what etd's extension registered (pi.rs).
    if let Some(pi) = Pi::from_env(env) {
        readers.push(Box::new(pi));
    }
    readers
}

/// Where the state of the agent `id` comes from (`AgentOnMachine::state`);
/// None: it has no reader.
pub fn state_source(id: &str) -> Option<&'static str> {
    match id {
        "claude" | "grok" => Some("own"),
        "codex" | "gemini" | "antigravity" | "pi" => Some("transcript"),
        _ => None,
    }
}

pub(crate) fn alive(pid: u32) -> bool {
    // SAFETY: kill with signal 0 only checks that the process exists.
    pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

/// How much of a transcript's end `States` reads.
const TAIL: u64 = 256 * 1024;

/// `busy` or `idle` by the end of a transcript, for an agent that does not
/// say it itself. Read again only when the file has another size.
#[derive(Debug, Default)]
pub(crate) struct States(HashMap<PathBuf, (u64, &'static str)>);

impl States {
    pub(crate) fn of(&mut self, agent: &str, transcript: &Path) -> String {
        let size = std::fs::metadata(transcript).map_or(0, |m| m.len());
        if let Some((_, state)) = self.0.get(transcript).filter(|(read, _)| *read == size) {
            return (*state).into();
        }
        let Ok(lines) = jsonl::tail(transcript, TAIL) else { return "unknown".into() };
        let state = state(agent, &lines);
        self.0.insert(transcript.into(), (size, state));
        state.into()
    }
}

fn state(agent: &str, lines: &[u8]) -> &'static str {
    let mut state = "idle";
    for event in jsonl::events(agent, lines) {
        state = match event.kind {
            Kind::User if event.said == Said::Interrupt => "idle",
            Kind::Assistant if event.ended => "idle",
            Kind::End => "idle",
            Kind::User | Kind::Assistant => "busy",
            Kind::Compacted | Kind::Gap => state,
        };
    }
    state
}

/// How often the machine's processes are looked through for one program.
const LOOK_EVERY: Duration = Duration::from_secs(10);

/// The running processes of an agent that keeps no list of them itself.
#[derive(Debug)]
pub(super) struct Watch {
    program: &'static str,
    looked: Option<Instant>,
    found: Vec<Process>,
}

impl Watch {
    pub fn new(program: &'static str) -> Self {
        Self { program, looked: None, found: Vec::new() }
    }

    /// Those that run now; a new one within `LOOK_EVERY`. True: they were
    /// looked for just now.
    pub fn look(&mut self) -> (&[Process], bool) {
        let look = self.looked.is_none_or(|at| at.elapsed() >= LOOK_EVERY);
        if look {
            self.found = processes::running(self.program);
            self.looked = Some(Instant::now());
        }
        self.found.retain(|p| alive(p.pid));
        (&self.found, look)
    }
}

/// A transcript that could be a process's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub session_id: String,
    pub path: PathBuf,
    /// Unix seconds: when it was last written.
    pub written: u64,
}

/// The transcript of `process`, for an agent that does not keep the file
/// open: the last one written since the process started, of those in its
/// folder (`files`). None if another process of the agent runs in the same
/// folder: which of them wrote it, nobody can say, and a transcript must not
/// be recorded under another session's name ("do not record").
pub(super) fn by_folder(process: &Process, all: &[Process], files: impl IntoIterator<Item = Candidate>) -> Option<Candidate> {
    if all.iter().any(|other| other.pid != process.pid && other.cwd == process.cwd) {
        return None;
    }
    files.into_iter().filter(|file| file.written >= process.started).max_by_key(|file| file.written)
}

/// Unix seconds: when `path` was last written.
pub(crate) fn written(path: &Path) -> Option<u64> {
    let time = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
}

/// The first line of `path`, as JSON.
pub(super) fn first_line(path: &Path) -> Option<serde_json::Value> {
    use std::io::{BufRead, BufReader, Read};
    // Codex's has the agent's instructions in it: some 20 kB.
    let mut line = Vec::new();
    BufReader::new(std::fs::File::open(path).ok()?.take(4 << 20)).read_until(b'\n', &mut line).ok()?;
    serde_json::from_slice(&line).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_in_a_shared_folder_is_nobodys() {
        let process = |pid: u32, cwd: &str| Process { pid, parent: 1, started: 100, cwd: cwd.into() };
        let file = |id: &str, written: u64| Candidate { session_id: id.into(), path: id.into(), written };
        let one = process(1, "/a");
        let found = |all: &[Process], files: &[Candidate]| by_folder(&one, all, files.to_vec()).map(|c| c.session_id);
        // The one before it started is another's; after `/clear`, the new one.
        let files = [file("before", 99), file("cleared", 120), file("now", 130)];
        assert_eq!(found(&[one.clone(), process(2, "/b")], &files).as_deref(), Some("now"));
        assert_eq!(found(std::slice::from_ref(&one), &files[..1]), None);
        assert_eq!(found(&[one.clone(), process(2, "/a")], &files), None);
    }

    #[test]
    fn a_process_that_ended_is_not_found_again() {
        let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let mut watch = Watch::new("sleep");
        let started = Instant::now();
        let runs = |watch: &mut Watch, pid: u32| watch.look().0.iter().any(|p| p.pid == pid);
        while !runs(&mut watch, child.id()) {
            assert!(started.elapsed() < Duration::from_secs(20), "sleep is not found");
            std::thread::sleep(Duration::from_millis(20));
            watch.looked = None;
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!runs(&mut watch, child.id()));
    }

    #[test]
    fn readers_for_each_agent_with_a_profile() {
        let env: Env = [("HOME".to_string(), "/h".to_string())].into();
        let ids: Vec<&str> = all(&env).iter().map(|r| r.agent()).collect();
        let profiles = et_proto::agents::builtin();
        assert_eq!(ids, profiles.iter().map(|p| p.id.as_str()).collect::<Vec<_>>());
        assert!(ids.iter().all(|id| state_source(id).is_some()));
        assert_eq!(state_source("shell"), None);
    }
}
