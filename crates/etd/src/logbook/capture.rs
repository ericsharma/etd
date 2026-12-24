//! The Logbook's sending side (PLAN-logbook §4.1). Each tick: which agents
//! run inside this machine's manymux sessions, and the new whole lines of
//! their transcripts, to each archive.
//!
//! An agent belongs to the manymux session whose leader is its parent, or
//! its parent's parent, and so on. Not `MM_SESSION`: an agent whose session
//! ended keeps it (L0: orphans on mac-mini). An agent in no live session is
//! not recorded.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::logbook::LogMeta;
use et_proto::{read_frame, write_frame, Request, Response};
use iroh::{Endpoint, EndpointId};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tracing::{debug, info, warn};

use super::claude::{Live, Reader};
use super::store::Store;
use crate::config;
use crate::local::Connections;
use crate::tmux::Env;

/// Most bytes in one `LogAppend`, unless one line is longer.
pub const BATCH: usize = 256 * 1024;
/// A line longer than this goes in pieces (the frame limit is 16 MiB).
const LONGEST: usize = 15 * 1024 * 1024;
/// After an archive did not answer, leave it this long.
const BACKOFF: Duration = Duration::from_secs(30);
/// A transcript that ended is dropped after this, even if an archive never
/// got all of it (that archive has the rest when the source comes back:
/// only live transcripts are sent).
const KEEP_GONE: Duration = Duration::from_secs(3600);
/// Deepest parent chain walked from an agent to its session's leader.
const MAX_DEPTH: usize = 64;

/// Where transcripts go.
#[derive(Debug, Clone)]
pub enum Archive {
    /// This machine is an archive. `appended` wakes its `LogRead` followers.
    Here { store: Arc<Mutex<Store>>, appended: Arc<Notify> },
    /// Another machine of the network. `paused`: this machine's manymux
    /// sessions it does not record, as it said when it was asked at `asked`.
    There { id: EndpointId, name: String, paused: HashSet<String>, asked: Instant },
}

impl Archive {
    pub fn name<'a>(&'a self, me: &'a str) -> &'a str {
        match self {
            Archive::Here { .. } => me,
            Archive::There { name, .. } => name,
        }
    }

    fn paused(&self, session: &str, here: &HashSet<String>) -> bool {
        match self {
            Archive::Here { .. } => here.contains(session),
            Archive::There { paused, .. } => paused.contains(session),
        }
    }
}

/// How a source reaches the archives on other machines.
#[derive(Debug, Clone)]
pub struct Net {
    pub endpoint: Endpoint,
    pub connections: Arc<Connections>,
    /// The network's name for this machine.
    pub me: String,
}

/// `ps -A -o pid= -o ppid=`: each process's parent. Linux and macOS.
pub async fn parents(env: &Env) -> anyhow::Result<HashMap<u32, u32>> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("run ps")?;
    if !out.status.success() {
        bail!("ps: {}", out.status);
    }
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

pub fn parse_ps(text: &str) -> HashMap<u32, u32> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some((words.next()?.parse().ok()?, words.next()?.parse().ok()?))
        })
        .collect()
}

/// The manymux session (by leader pid) that `pid` runs in, if any.
pub fn owner(pid: u32, leaders: &HashMap<u32, String>, parents: &HashMap<u32, u32>) -> Option<u32> {
    let mut at = pid;
    for _ in 0..MAX_DEPTH {
        if leaders.contains_key(&at) {
            return Some(at);
        }
        at = *parents.get(&at)?;
        if at <= 1 {
            return None;
        }
    }
    None
}

/// Up to `BATCH` bytes of `path` from `from`, cut after the last newline.
/// A line longer than `BATCH` comes whole (up to `LONGEST`). Empty: no
/// whole line yet.
pub fn whole_lines(path: &Path, from: u64) -> std::io::Result<Vec<u8>> {
    lines_from(path, from, BATCH)
}

/// `whole_lines` with at most about `max` bytes (`max` < `LONGEST`).
pub fn lines_from(path: &Path, from: u64, max: usize) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    (&mut file).take(max as u64).read_to_end(&mut buf)?;
    if let Some(end) = buf.iter().rposition(|&b| b == b'\n') {
        buf.truncate(end + 1);
        return Ok(buf);
    }
    if buf.len() < max {
        return Ok(Vec::new());
    }
    // One long line: read on to its end.
    let mut rest = Vec::new();
    (&mut file).take(LONGEST.saturating_sub(max) as u64).read_to_end(&mut rest)?;
    match rest.iter().position(|&b| b == b'\n') {
        Some(end) => buf.extend_from_slice(&rest[..=end]),
        None if buf.len() + rest.len() >= LONGEST => buf.extend_from_slice(&rest),
        None => return Ok(Vec::new()),
    }
    Ok(buf)
}

/// What one archive has of one transcript.
#[derive(Debug, Default)]
struct Sent {
    /// None until the archive said where it is.
    offset: Option<u64>,
    meta: Option<LogMeta>,
    /// The archive was told the key before a replacement (`Tracked::retired`) ended.
    retired: bool,
}

#[derive(Debug)]
struct Tracked {
    path: PathBuf,
    /// The session id the archives know this transcript by: the agent's,
    /// or `<id>-r2`, `-r3`… after the file was replaced by a shorter one.
    key: String,
    /// The key before the last replacement: each archive hears once that
    /// it ended.
    retired: Option<String>,
    meta: LogMeta,
    /// By archive name.
    sent: HashMap<String, Sent>,
    gone_since: Option<Instant>,
    /// The names its manymux session had before a rename, oldest first.
    before: Vec<String>,
    /// Per archive on another machine: what it knows of `before`.
    told: HashMap<String, Told>,
}

/// An archive learns a new name with the first append under it, and takes
/// "do not record" along to it; its list says so from the next `LogInfo` on.
#[derive(Debug, Default)]
struct Told {
    /// Its list is newer than the change of this many names.
    done: usize,
    /// It was told the name after so many changes, at this time.
    sent: Option<(usize, Instant)>,
}

impl Tracked {
    fn new(path: PathBuf, key: String, meta: LogMeta, gone_since: Option<Instant>) -> Self {
        Self { path, key, retired: None, meta, sent: HashMap::new(), gone_since, before: Vec::new(), told: HashMap::new() }
    }

    /// `archive` does not record this session, or did not under a name whose
    /// change its list does not show yet: until then nothing may leave this
    /// machine (Board #164).
    fn paused(&mut self, archive: &Archive, here: &HashSet<String>) -> bool {
        if archive.paused(&self.meta.mm_session, here) {
            return true;
        }
        let Archive::There { name, paused, asked, .. } = archive else { return false };
        if self.before.is_empty() {
            return false;
        }
        let told = self.told.entry(name.clone()).or_default();
        if let Some((names, at)) = told.sent {
            if *asked > at {
                *told = Told { done: names, sent: None };
            }
        }
        self.before[told.done..].iter().any(|old| paused.contains(old))
    }

    /// `archive` has the present name.
    fn told(&mut self, archive: &str) {
        let names = self.before.len();
        let told = self.told.entry(archive.to_string()).or_default();
        if names > told.done && told.sent.is_none_or(|(n, _)| n < names) {
            told.sent = Some((names, Instant::now()));
        }
    }
}

/// For `etd logbook` (`logbook-status.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptStatus {
    pub session_id: String,
    pub mm_session: String,
    pub status: String,
    pub size: u64,
    /// Bytes each archive has, by archive name.
    pub sent: BTreeMap<String, u64>,
    pub paused: bool,
}

pub struct Capture {
    readers: Vec<Box<dyn Reader>>,
    env: Env,
    /// By session id.
    tracked: BTreeMap<String, Tracked>,
    /// The last transcript seen in each manymux session, for `previous`.
    last: HashMap<String, String>,
    /// Agent pid → its session's leader pid, while both live.
    owners: HashMap<u32, u32>,
    /// Archives that did not answer, until when to leave them.
    resting: HashMap<String, Instant>,
    /// Git facts per directory: (repo, branch).
    git: HashMap<String, (Option<String>, Option<String>)>,
    /// Session id → the key it goes to the archives as, for transcripts
    /// that were replaced; kept in `rekeyed_file` across restarts.
    rekeyed: BTreeMap<String, String>,
    rekeyed_file: Option<PathBuf>,
}

impl Capture {
    pub fn new(readers: Vec<Box<dyn Reader>>, env: Env) -> Self {
        Self {
            readers,
            env,
            tracked: BTreeMap::new(),
            last: HashMap::new(),
            owners: HashMap::new(),
            resting: HashMap::new(),
            git: HashMap::new(),
            rekeyed: BTreeMap::new(),
            rekeyed_file: None,
        }
    }

    /// Keeps the keys of replaced transcripts in `file` (and reads them
    /// now), so a restart sends on under the same key.
    pub fn remember_in(mut self, file: PathBuf) -> Self {
        self.rekeyed = config::read_json(&file)
            .unwrap_or_else(|e| {
                warn!("logbook: {e:#}");
                None
            })
            .unwrap_or_default();
        self.rekeyed_file = Some(file);
        self
    }

    fn key_of(&self, id: &str) -> String {
        self.rekeyed.get(id).cloned().unwrap_or_else(|| id.to_string())
    }

    /// One round. `sessions`: this machine's manymux sessions (name, leader
    /// pid). `here_paused`: sessions this machine's own archive does not
    /// record.
    pub async fn tick(
        &mut self,
        sessions: &[(String, u32)],
        archives: &[Archive],
        net: &Net,
        here_paused: &HashSet<String>,
    ) -> Vec<TranscriptStatus> {
        let leaders: HashMap<u32, String> = sessions.iter().map(|(name, pid)| (*pid, name.clone())).collect();
        let live: Vec<Live> = self.readers.iter_mut().flat_map(|r| r.live()).collect();
        self.owners.retain(|agent, leader| leaders.contains_key(leader) && live.iter().any(|l| l.pid == *agent));
        let mut table = None;
        let mut current = HashSet::new();
        for agent in live {
            let leader = match self.owners.get(&agent.pid) {
                Some(leader) => *leader,
                None => {
                    if table.is_none() {
                        table = Some(parents(&self.env).await.unwrap_or_else(|e| {
                            warn!("logbook: {e:#}");
                            HashMap::new()
                        }));
                    }
                    let Some(leader) = owner(agent.pid, &leaders, table.as_ref().expect("just set")) else {
                        continue;
                    };
                    self.owners.insert(agent.pid, leader);
                    leader
                }
            };
            let mm_session = leaders[&leader].clone();
            current.insert(agent.session_id.clone());
            self.track(agent, mm_session).await;
        }
        for (id, tracked) in &mut self.tracked {
            if !current.contains(id) && tracked.gone_since.is_none() {
                tracked.meta.status = "gone".into();
                tracked.gone_since = Some(Instant::now());
            }
        }
        let mut statuses = Vec::new();
        let ids: Vec<String> = self.tracked.keys().cloned().collect();
        for id in ids {
            let mut synced = true;
            for archive in archives {
                synced &= self.sync(&id, archive, net, here_paused).await;
            }
            let tracked = self.tracked.get_mut(&id).expect("a tracked id");
            let size = fs::metadata(&tracked.path).map(|m| m.len()).unwrap_or(0);
            let paused = archives.iter().any(|a| tracked.paused(a, here_paused));
            statuses.push(TranscriptStatus {
                session_id: id.clone(),
                mm_session: tracked.meta.mm_session.clone(),
                status: tracked.meta.status.clone(),
                size,
                sent: tracked.sent.iter().filter_map(|(name, s)| Some((name.clone(), s.offset?))).collect(),
                paused,
            });
            if let Some(since) = tracked.gone_since {
                if synced || since.elapsed() > KEEP_GONE {
                    debug!("logbook: {id} done");
                    self.tracked.remove(&id);
                }
            }
        }
        statuses
    }

    /// Starts following a transcript, or updates what is known of it.
    async fn track(&mut self, agent: Live, mm_session: String) {
        if let Some(tracked) = self.tracked.get_mut(&agent.session_id) {
            tracked.meta.status = agent.status;
            tracked.meta.cwd = agent.cwd;
            tracked.gone_since = None;
            if tracked.meta.mm_session != mm_session {
                info!("logbook: {} in {mm_session}, not in {} any more", agent.session_id, tracked.meta.mm_session);
                let old = std::mem::replace(&mut tracked.meta.mm_session, mm_session.clone());
                if self.last.get(&old) == Some(&agent.session_id) {
                    self.last.remove(&old);
                }
                tracked.before.push(old);
                self.last.insert(mm_session, agent.session_id);
            }
            return;
        }
        let (repo, branch) = match self.git.get(&agent.cwd) {
            Some(known) => known.clone(),
            None => {
                let found = git_facts(&self.env, &agent.cwd).await;
                self.git.insert(agent.cwd.clone(), found.clone());
                found
            }
        };
        let mut previous = self.last.insert(mm_session.clone(), agent.session_id.clone()).filter(|p| *p != agent.session_id);
        info!("logbook: {} in {mm_session}: {}", agent.agent, agent.session_id);
        let meta = LogMeta {
            agent: agent.agent.into(),
            mm_session,
            cwd: agent.cwd.clone(),
            repo,
            branch,
            status: agent.status.clone(),
            previous: None,
        };
        // Back-fill: a resumed agent writes a new transcript, without the
        // one it goes on from. Send that one too, as ended.
        if let Some((earlier, path)) = self.resumed(&agent).await {
            if !self.tracked.contains_key(&earlier) {
                info!("logbook: {} goes on from {earlier}: sending that too", agent.session_id);
                let meta = LogMeta { status: "gone".into(), ..meta.clone() };
                let key = self.key_of(&earlier);
                self.tracked.insert(earlier.clone(), Tracked::new(path, key, meta, Some(Instant::now())));
            }
            previous = Some(earlier);
        }
        let meta = LogMeta { previous, ..meta };
        let key = self.key_of(&agent.session_id);
        self.tracked.insert(agent.session_id, Tracked::new(agent.transcript, key, meta, None));
    }

    /// The transcript `agent` goes on from, from its command line.
    async fn resumed(&mut self, agent: &Live) -> Option<(String, PathBuf)> {
        let out = Command::new("ps")
            .args(["-o", "args=", "-p", &agent.pid.to_string()])
            .env_clear()
            .envs(&self.env)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .ok()?;
        let command_line = String::from_utf8_lossy(&out.stdout);
        let reader = self.readers.iter_mut().find(|r| r.agent() == agent.agent)?;
        reader.resumed(command_line.trim()).filter(|(id, _)| *id != agent.session_id)
    }

    /// Sends what `archive` does not have of transcript `id`. True when it
    /// has all of it.
    async fn sync(&mut self, id: &str, archive: &Archive, net: &Net, here_paused: &HashSet<String>) -> bool {
        let name = archive.name(&net.me).to_string();
        if self.resting.get(&name).is_some_and(|until| Instant::now() < *until) {
            return false;
        }
        let tracked = self.tracked.get_mut(id).expect("a tracked id");
        let paused = tracked.paused(archive, here_paused);
        let result = sync_one(tracked, &name, archive, net, paused).await;
        if matches!(result, Ok(Some(_))) {
            tracked.told(&name);
        }
        match result {
            Ok(Some(done)) => done,
            Ok(None) => {
                self.rekey(id);
                false
            }
            Err(e) => {
                warn!("logbook: {name}: {e:#}; again in {BACKOFF:?}");
                self.resting.insert(name.clone(), Instant::now() + BACKOFF);
                // Not sure what arrived: ask again next time.
                for tracked in self.tracked.values_mut() {
                    tracked.sent.remove(&name);
                }
                false
            }
        }
    }

    /// Transcript `id` is shorter than what an archive has of it: the file
    /// was replaced (or cut). The archive only appends, so the new file goes
    /// to every archive as a new transcript, `<id>-r2` (then `-r3`…), from
    /// its first byte, linked to the old one by `previous`. Sending it on at
    /// the old offset would lose its start and glue its end onto the old one.
    fn rekey(&mut self, id: &str) {
        let tracked = self.tracked.get_mut(id).expect("a tracked id");
        let n = tracked.key.strip_prefix(id).and_then(|r| r.strip_prefix("-r")).and_then(|n| n.parse::<u32>().ok()).unwrap_or(1);
        let key = format!("{id}-r{}", n + 1);
        if !et_proto::logbook::valid_session_id(&key) {
            debug!("logbook: {id} was replaced, and {key} is not a session id: not sent again");
            return;
        }
        info!("logbook: {id} was replaced by a shorter file: sending it as {key}");
        let old = std::mem::replace(&mut tracked.key, key.clone());
        tracked.meta.previous = Some(old.clone());
        tracked.retired = Some(old);
        tracked.sent.clear();
        self.rekeyed.insert(id.to_string(), key);
        if let Some(file) = &self.rekeyed_file {
            if let Err(e) = config::write_json(file, &self.rekeyed) {
                warn!("logbook: {e:#}");
            }
        }
    }
}

/// Sends what `archive` lacks of `tracked`. Some(true) when it has all of
/// it; None when the archive has more than the file (it was replaced).
async fn sync_one(tracked: &mut Tracked, name: &str, archive: &Archive, net: &Net, paused: bool) -> anyhow::Result<Option<bool>> {
    let size = match fs::metadata(&tracked.path) {
        Ok(m) => m.len(),
        // Deleted: nothing more to send.
        Err(_) => return Ok(Some(true)),
    };
    let id = tracked.key.as_str();
    let sent = tracked.sent.entry(name.to_string()).or_default();
    if let Some(old) = tracked.retired.as_deref().filter(|_| !sent.retired) {
        // Only the status: offset 0 is behind the archive, so nothing is
        // written; `previous: None` keeps the old one's link.
        let gone = LogMeta { status: "gone".into(), previous: None, ..tracked.meta.clone() };
        append(archive, net, old, &gone, 0, Vec::new()).await?;
        sent.retired = true;
    }
    let mut offset = match sent.offset {
        Some(offset) => offset,
        None => {
            let reached = append(archive, net, id, &tracked.meta, 0, Vec::new()).await?;
            sent.meta = Some(tracked.meta.clone());
            reached
        }
    };
    if offset > size {
        debug!("logbook: {id}: archive {name} has {offset} bytes, the file {size}");
        return Ok(None);
    }
    if paused {
        // Skip to the end of the last whole line: those bytes never leave.
        if offset < size && ends_with_newline(&tracked.path, size) {
            offset = append(archive, net, id, &tracked.meta, size, Vec::new()).await?;
            sent.meta = Some(tracked.meta.clone());
        }
    } else {
        while offset < size {
            let bytes = whole_lines(&tracked.path, offset)?;
            if bytes.is_empty() {
                break;
            }
            let reached = append(archive, net, id, &tracked.meta, offset, bytes).await?;
            sent.meta = Some(tracked.meta.clone());
            if reached <= offset {
                bail!("the archive did not take {id} at {offset}");
            }
            offset = reached;
        }
    }
    if sent.meta.as_ref() != Some(&tracked.meta) {
        offset = append(archive, net, id, &tracked.meta, offset, Vec::new()).await?;
        sent.meta = Some(tracked.meta.clone());
    }
    sent.offset = Some(offset);
    Ok(Some(offset >= size))
}

fn ends_with_newline(path: &Path, size: u64) -> bool {
    let read = || -> std::io::Result<bool> {
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::Start(size.saturating_sub(1)))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        Ok(last[0] == b'\n')
    };
    size > 0 && read().unwrap_or(false)
}

/// One `LogAppend`; the archive's offset.
async fn append(archive: &Archive, net: &Net, id: &str, meta: &LogMeta, offset: u64, bytes: Vec<u8>) -> anyhow::Result<u64> {
    match archive {
        Archive::Here { store, appended } => {
            let reached = store.lock().await.append(&net.me, id, meta.clone(), offset, &bytes, config::now_secs())?;
            appended.notify_waiters();
            Ok(reached)
        }
        Archive::There { id: machine, .. } => {
            let request = Request::LogAppend { session_id: id.into(), meta: meta.clone(), offset, bytes };
            let asked = async {
                let conn = net.connections.to(&net.endpoint, *machine).await?;
                let (mut send, mut recv) = conn.open_bi().await?;
                write_frame(&mut send, &request).await?;
                send.finish()?;
                read_frame::<Response>(&mut recv).await?.context("no answer")
            };
            match tokio::time::timeout(Duration::from_secs(30), asked).await.context("timed out")?? {
                Response::LogAck { offset } => Ok(offset),
                Response::Error(e) => bail!("{e}"),
                other => bail!("unexpected answer: {other:?}"),
            }
        }
    }
}

/// The repository of `cwd` (its `origin` URL, else its root) and the branch.
async fn git_facts(env: &Env, cwd: &str) -> (Option<String>, Option<String>) {
    let git = |args: &'static [&'static str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(cwd).args(args).env_clear().envs(env).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        async move {
            let out = cmd.output().await.ok().filter(|o| o.status.success())?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
        }
    };
    let repo = match git(&["config", "--get", "remote.origin.url"]).await {
        Some(url) => Some(url),
        None => git(&["rev-parse", "--show-toplevel"]).await,
    };
    let branch = if repo.is_some() { git(&["branch", "--show-current"]).await } else { None };
    (repo, branch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Board #164.
    #[test]
    fn a_renamed_session_stays_paused_until_the_archive_lists_its_new_name() {
        let meta = LogMeta { mm_session: "claude".into(), ..Default::default() };
        let mut tracked = Tracked::new("t".into(), "id".into(), meta, None);
        let start = Instant::now();
        let list = |names: &[&str], asked: Instant| Archive::There {
            id: iroh::SecretKey::from_bytes(&[1; 32]).public(),
            name: "trigkey".into(),
            paused: names.iter().map(|n| n.to_string()).collect(),
            asked,
        };
        let here = HashSet::new();
        let old = list(&["claude"], start);
        assert!(tracked.paused(&old, &here));
        assert!(!tracked.paused(&list(&[], start), &here));
        // Renamed: the list that the source has knows only the old name.
        tracked.before.push(std::mem::replace(&mut tracked.meta.mm_session, "guide".into()));
        assert!(tracked.paused(&old, &here), "not told yet");
        tracked.told("trigkey");
        assert!(tracked.paused(&old, &here), "told, but this list is older");
        // The next list decides: paused under the new name, or not any more.
        let later = Instant::now() + Duration::from_secs(60);
        assert!(tracked.paused(&list(&["claude", "guide"], later), &here));
        assert!(!tracked.paused(&list(&["claude"], later), &here), "the owner records it again");
        tracked.told("trigkey");
        assert!(!tracked.paused(&list(&["claude"], later), &here), "and it stays so");
    }

    #[test]
    fn ps_output_and_owners() {
        // trigkey: claude under the node; mac-mini: claude under `sh -mc`
        // under the node; an orphan whose parent is launchd.
        let table = parse_ps("    1     0\n  100     1\n  200   100\n  300   100\n  301   300\n  400     1\n garbage\n");
        assert_eq!(table.len(), 6);
        let leaders: HashMap<u32, String> = [(200, "claude".to_string()), (300, "claude2".to_string())].into_iter().collect();
        assert_eq!(owner(200, &leaders, &table), Some(200), "the agent is the leader");
        assert_eq!(owner(301, &leaders, &table), Some(300), "one level down");
        assert_eq!(owner(400, &leaders, &table), None, "an orphan");
        assert_eq!(owner(999, &leaders, &table), None, "unknown");
    }

    #[test]
    fn batches_end_at_a_line_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        fs::write(&path, "one\ntwo\nthr").unwrap();
        assert_eq!(whole_lines(&path, 0).unwrap(), b"one\ntwo\n");
        assert_eq!(whole_lines(&path, 4).unwrap(), b"two\n");
        assert!(whole_lines(&path, 8).unwrap().is_empty(), "half a line waits");
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"ee\n").unwrap();
        assert_eq!(whole_lines(&path, 8).unwrap(), b"three\n");
        // Many lines: one batch is at most BATCH bytes.
        let line = format!("{}\n", "x".repeat(999));
        fs::write(&path, line.repeat(600)).unwrap();
        let first = whole_lines(&path, 0).unwrap();
        assert!(first.len() <= BATCH && first.len().is_multiple_of(1000) && !first.is_empty());
        // One line longer than BATCH comes whole.
        let long = format!("{}\nnext\n", "y".repeat(BATCH + 10));
        fs::write(&path, &long).unwrap();
        assert_eq!(whole_lines(&path, 0).unwrap().len(), BATCH + 11);
    }

    #[test]
    fn newline_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t");
        fs::write(&path, "a\n").unwrap();
        assert!(ends_with_newline(&path, 2));
        fs::write(&path, "a\nb").unwrap();
        assert!(!ends_with_newline(&path, 3));
        assert!(!ends_with_newline(&path, 0));
    }
}
