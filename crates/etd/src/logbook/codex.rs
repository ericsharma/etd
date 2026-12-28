//! Codex as a Logbook source. Its transcripts are
//! `<codex dir>/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`. It has no pid
//! file; the process that writes a transcript keeps it open. What its lines
//! say is in et-transcript.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;

use super::jsonl::str_at;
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
                leaf: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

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
}
