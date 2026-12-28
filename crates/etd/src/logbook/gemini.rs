//! Gemini CLI as a Logbook source. Its transcripts are
//! `~/.gemini/tmp/<project>/chats/session-<time>-<id>.jsonl`; a project's
//! folder says in `.project_root` which one it is (older: its name is the
//! path's SHA-256). It has no pid file and does not keep the transcript open:
//! a session is found by its folder. The first line is about the session.
//! What the others say is in et-transcript.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;
use sha2::{Digest, Sha256};

use super::jsonl::str_at;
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
                leaf: None,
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
}
