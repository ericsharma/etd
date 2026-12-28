//! Antigravity CLI (`agy`) as a Logbook source. Its transcripts are
//! `<agy dir>/brain/<id>/.system_generated/logs/transcript.jsonl`. It has no
//! pid file; the process keeps `<agy dir>/presence/<id>.lock` open for the
//! conversation it is in. What its lines say is in et-transcript.
use std::path::{Path, PathBuf};

use et_proto::logbook::valid_session_id;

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
                leaf: None,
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
