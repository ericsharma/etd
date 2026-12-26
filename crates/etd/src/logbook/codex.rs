//! Codex as a Logbook source. Its transcripts are
//! `<codex dir>/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`. It has no pid
//! file; the process that writes a transcript keeps it open. Lines:
//! `{timestamp, type, payload}`. The owner's prompts are taken from the
//! `event_msg` lines (among the `response_item`s of the user are also the
//! texts that Codex puts in), replies and tool calls from `response_item`.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;
use serde_json::{json, Value};

use super::jsonl::{self, refused, renamed, str_at, text_of, text_part, Event, Kind, Outcome, Part, Reading};
use super::processes::{open_files, Process};
use super::reader::{by_folder, first_line, written, Candidate, Live, Reader, States, Watch};

#[derive(Debug)]
pub struct Codex {
    dir: PathBuf,
    watch: Watch,
    states: States,
    /// By process.
    found: HashMap<u32, PathBuf>,
    /// The first line of transcripts already looked at.
    about: HashMap<PathBuf, About>,
}

/// What the first line of a transcript says.
#[derive(Debug, Clone)]
struct About {
    cwd: PathBuf,
    subagent: bool,
}

impl Codex {
    pub fn at(dir: PathBuf) -> Self {
        Self { dir, watch: Watch::new("codex"), states: States::default(), found: HashMap::new(), about: HashMap::new() }
    }

    /// Only of a session of its own, not of a subagent in the same process.
    fn about(&mut self, path: &Path) -> Option<About> {
        if !self.about.contains_key(path) {
            let first = first_line(path)?;
            let meta = first.get("payload").filter(|_| str_at(&first, "/type") == Some("session_meta"))?;
            let about = About { cwd: str_at(meta, "/cwd")?.into(), subagent: meta.pointer("/source/subagent").is_some() };
            self.about.insert(path.into(), about);
        }
        self.about.get(path).filter(|about| !about.subagent).cloned()
    }

    /// The transcripts written since `since` by a session in `cwd`.
    fn in_folder(&mut self, cwd: &Path, since: u64) -> Vec<Candidate> {
        let mut files = Vec::new();
        rollouts(&self.dir.join("sessions"), 3, &mut files);
        let new = files.into_iter().filter_map(|path| {
            let written = written(&path).filter(|at| *at >= since)?;
            Some(Candidate { session_id: session_id(&path)?, path, written })
        });
        new.filter(|file| self.about(&file.path).is_some_and(|about| about.cwd == cwd)).collect()
    }

    /// `open`: the files a process has open.
    fn match_up(&mut self, processes: &[Process], looked: bool, open: impl Fn(u32) -> Vec<PathBuf>) -> Vec<Live> {
        let sessions = self.dir.join("sessions");
        let sessions = sessions.canonicalize().unwrap_or(sessions);
        self.found.retain(|pid, _| processes.iter().any(|p| p.pid == *pid));
        for process in processes {
            let own = open(process.pid).into_iter().filter(|f| f.starts_with(&sessions) && session_id(f).is_some());
            let own = own.filter(|file| self.about(file).is_some()).max_by_key(|file| written(file));
            if let Some(path) = own {
                self.found.insert(process.pid, path);
            } else if looked {
                let files = self.in_folder(&process.cwd, process.started);
                match by_folder(process, processes, files) {
                    Some(file) => self.found.insert(process.pid, file.path),
                    None => self.found.remove(&process.pid),
                };
            }
        }
        let live = processes.iter().filter_map(|process| {
            let transcript = self.found.get(&process.pid)?.clone();
            Some(Live {
                agent: "codex",
                pid: process.pid,
                session_id: session_id(&transcript)?,
                cwd: process.cwd.to_string_lossy().into(),
                status: self.states.of("codex", &transcript),
                transcript,
            })
        });
        live.collect()
    }
}

impl Reader for Codex {
    fn agent(&self) -> &'static str {
        "codex"
    }

    fn live(&mut self) -> Vec<Live> {
        let (processes, looked) = self.watch.look();
        let processes = processes.to_vec();
        self.match_up(&processes, looked, open_files)
    }
}

/// The transcripts in `dir`, `deep` folders down.
fn rollouts(dir: &Path, deep: u32, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if deep > 0 && path.is_dir() {
            rollouts(&path, deep - 1, found);
        } else if deep == 0 && session_id(&path).is_some() {
            found.push(path);
        }
    }
}

/// The id at the end of a transcript's name. After "revert", Codex goes on in
/// `rollout-<time>-<id>_<new id>.jsonl`: another file, so another session here.
fn session_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = name.get(name.len().checked_sub(36)?..)?;
    (valid_session_id(id) && id.matches('-').count() == 4).then(|| id.into())
}

/// One line of a transcript (`Lines`).
pub(super) fn events(_: &mut Reading, line: &[u8]) -> Vec<Event> {
    if !matches!(jsonl::type_of(line).as_deref(), Some("response_item" | "event_msg" | "compacted")) {
        return Vec::new();
    }
    let Ok(entry) = serde_json::from_slice::<Value>(line) else { return Vec::new() };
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

    const ID: &str = "01a19294-8c38-71f3-a30c-2bef926bba78";
    const OTHER: &str = "01a19294-8c38-71f3-a30c-2bd512c7833a";

    #[test]
    fn a_transcript_by_the_open_file_else_by_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let day = home.join("sessions/2026/12/25");
        std::fs::create_dir_all(&day).unwrap();
        let write = |id: &str, cwd: &str, source: Value| {
            let path = day.join(format!("rollout-2026-12-25T10-00-00-{id}.jsonl"));
            let meta = json!({"timestamp": "t", "type": "session_meta", "payload": {"id": id, "cwd": cwd, "source": source}});
            std::fs::write(&path, format!("{meta}\n")).unwrap();
            path
        };
        let main = write(ID, "/work", "cli".into());
        let sub = write(OTHER, "/work", json!({"subagent": "review"}));
        let process = |pid, cwd: &str| Process { pid, parent: 1, started: 100, cwd: cwd.into() };
        let ids = |live: Vec<Live>| live.into_iter().map(|l| (l.pid, l.session_id)).collect::<Vec<_>>();
        let mut codex = Codex::at(home.clone());

        // Two in one folder: only the open file says whose it is.
        let two = [process(1, "/work"), process(2, "/work")];
        let open = |pid| if pid == 2 { vec![PathBuf::from("/dev/null"), sub.clone(), main.clone()] } else { vec![] };
        assert_eq!(ids(codex.match_up(&two, true, open)), [(2, ID.to_string())]);
        // Closed since, and not looked for again yet.
        assert_eq!(ids(codex.match_up(&two, false, |_| vec![])), [(2, ID.to_string())]);
        assert!(codex.match_up(&two, true, |_| vec![]).is_empty());
        // Alone in its folder.
        let live = codex.match_up(&two[..1], true, |_| vec![]);
        assert_eq!((live[0].transcript.as_path(), live[0].status.as_str(), live[0].cwd.as_str()), (main.as_path(), "idle", "/work"));
        assert!(codex.match_up(&[process(1, "/other")], true, |_| vec![]).is_empty());
    }

    #[test]
    fn ids_in_file_names() {
        let id = |name: &str| session_id(Path::new(name));
        assert_eq!(id(&format!("rollout-2026-12-25T10-00-00-{ID}.jsonl")).as_deref(), Some(ID));
        assert_eq!(id(&format!("rollout-2026-12-25T10-00-00-{OTHER}_{ID}.jsonl")).as_deref(), Some(ID));
        assert!(id("rollout-x.jsonl").is_none() && id(&format!("{ID}.jsonl")).is_none());
    }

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
