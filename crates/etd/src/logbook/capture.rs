//! The Logbook's sending side (PLAN-logbook §4.1). Each tick: which agents
//! run inside this machine's manymux sessions, and the new whole lines of
//! their transcripts, to each archive.
//!
//! An agent belongs to the manymux session whose leader is its parent, or
//! its parent's parent, and so on. Not `MM_SESSION`: an agent whose session
//! ended keeps it (L0: orphans on mac-mini). An agent in no live session is
//! not recorded.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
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

use super::reader::{Live, Reader};
use super::store::Store;
use crate::config;
use crate::group::{run_with_group_timeout, GRACE};
use crate::local::Connections;
use crate::tmux::Env;

/// Most bytes in one `LogAppend`, unless one line is longer.
pub const BATCH: usize = 256 * 1024;
/// A line longer than this does not go (the frame limit is 16 MiB): the
/// archive writes a gap line in its place.
const LONGEST: usize = 15 * 1024 * 1024;
/// After an archive did not answer, leave it this long; after it did not
/// take one transcript, only that transcript.
const BACKOFF: Duration = Duration::from_secs(30);
/// How long the git facts of a directory hold: an agent changes its branch.
const GIT_FRESH: Duration = Duration::from_secs(60);
/// A `git` that takes longer (a network disk that is away) is stopped.
const GIT_LIMIT: Duration = Duration::from_secs(10);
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

    /// The sessions of this machine that it does not record, and since when
    /// this is known. This machine's own archive is asked each time.
    async fn paused(&self, me: &str) -> List {
        match self {
            Archive::Here { store, .. } => {
                let paused = store.lock().await.paused_for(me).into_iter().collect();
                List { paused, asked: Instant::now() }
            }
            Archive::There { paused, asked, .. } => List { paused: paused.clone(), asked: *asked },
        }
    }
}

/// This machine's manymux sessions that one of the archives does not record.
pub(super) async fn not_recorded(archives: &[Archive], me: &str) -> HashSet<String> {
    let mut all = HashSet::new();
    for archive in archives {
        all.extend(archive.paused(me).await.paused);
    }
    all
}

/// What an archive does not record (`Archive::paused`).
struct List {
    paused: HashSet<String>,
    asked: Instant,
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
        .stdin(Stdio::null())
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

/// Up to `BATCH` bytes of `path` from `from`, cut after the last newline:
/// `(start, bytes)`. A line longer than `BATCH` comes whole, one longer than
/// `LONGEST` not at all: `start` is after it. `bytes` empty: no whole line
/// after `start` yet.
pub fn whole_lines(path: &Path, from: u64) -> std::io::Result<(u64, Vec<u8>)> {
    lines_from(path, from, BATCH)
}

/// `whole_lines` with at most about `max` bytes (`max` < `LONGEST`).
pub fn lines_from(path: &Path, from: u64, max: usize) -> std::io::Result<(u64, Vec<u8>)> {
    let mut file = fs::File::open(path)?;
    let mut start = from;
    loop {
        file.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::new();
        (&mut file).take(max as u64).read_to_end(&mut buf)?;
        if let Some(end) = buf.iter().rposition(|&b| b == b'\n') {
            buf.truncate(end + 1);
            return Ok((start, buf));
        }
        if buf.len() < max {
            return Ok((start, Vec::new()));
        }
        // One long line: read on to its end.
        let mut rest = Vec::new();
        (&mut file).take(LONGEST.saturating_sub(max) as u64).read_to_end(&mut rest)?;
        if let Some(end) = rest.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&rest[..=end]);
            return Ok((start, buf));
        }
        let read = start + (buf.len() + rest.len()) as u64;
        match line_end(&mut file, read)? {
            Some(end) => start = end,
            None => return Ok((start, Vec::new())),
        }
    }
}

/// The offset after the next newline of `file`, which is at `at`.
pub fn line_end(file: &mut fs::File, mut at: u64) -> std::io::Result<Option<u64>> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(None);
        }
        if let Some(i) = buf[..n].iter().position(|&b| b == b'\n') {
            return Ok(Some(at + i as u64 + 1));
        }
        at += n as u64;
    }
}

/// What one archive has of one transcript.
#[derive(Debug, Default)]
struct Sent {
    /// None until the archive said where it is.
    offset: Option<u64>,
    meta: Option<LogMeta>,
    /// Pi's entry (`LogLeaf`); None until it was sent.
    leaf: Option<Option<String>>,
}

/// The archive answered that it does not take this transcript, or its file
/// cannot be read: only this transcript waits. Without it, an error means
/// that the archive cannot be reached.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// The keys of a transcript whose file was replaced (`Capture::rekey`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RekeyedFile")]
struct Rekeyed {
    /// `<id>-r2`, `-r3`…: what it goes to the archives as now.
    key: String,
    /// The keys before.
    retired: Vec<Retired>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Retired {
    key: String,
    /// The archives that heard that it ended.
    #[serde(default)]
    told: BTreeSet<String>,
}

/// Before etd 0.0.45, only the key was kept.
#[derive(Deserialize)]
#[serde(untagged)]
enum RekeyedFile {
    Key(String),
    Keys { key: String, retired: Vec<Retired> },
}

impl From<RekeyedFile> for Rekeyed {
    fn from(file: RekeyedFile) -> Self {
        match file {
            RekeyedFile::Key(key) => Self { key, retired: Vec::new() },
            RekeyedFile::Keys { key, retired } => Self { key, retired },
        }
    }
}

#[derive(Debug)]
struct Tracked {
    path: PathBuf,
    /// The session id the archives know this transcript by: the agent's,
    /// or `<id>-r2`, `-r3`… after the file was replaced by a shorter one.
    key: String,
    /// The file was replaced, and its id is too long for another key: nothing
    /// more of it goes out.
    given_up: bool,
    meta: LogMeta,
    /// `Live::leaf`.
    leaf: Option<String>,
    /// By archive name.
    sent: HashMap<String, Sent>,
    gone_since: Option<Instant>,
    /// Per archive: it was told the name with this index in `Names`, then.
    told: HashMap<String, (usize, Instant)>,
    /// Archives that did not take it, until when to leave them.
    resting: HashMap<String, Instant>,
}

impl Tracked {
    fn new(path: PathBuf, key: String, meta: LogMeta, gone_since: Option<Instant>) -> Self {
        let (sent, told, resting) = (HashMap::new(), HashMap::new(), HashMap::new());
        Self { path, key, given_up: false, meta, leaf: None, sent, gone_since, told, resting }
    }
}

/// The manymux sessions that one transcript ran in. Kept across restarts
/// (`Capture::names_file`): "do not record" stays with a conversation when
/// its session is renamed, and when it goes on in another session
/// (`claude --resume`), also while etd does not run (Board #164, #244).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Names {
    /// The transcript. Forgotten when the file is gone.
    path: PathBuf,
    /// Oldest first; the last is the present one.
    names: Vec<Name>,
    /// The leader's pid of the present session: a rename keeps it.
    leader: u32,
    /// By archive: the index of the first name that counts for it. It was
    /// told that name, and its list is newer.
    from: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Name {
    name: String,
    /// Another session than the one before, not that one renamed.
    other: bool,
}

impl Names {
    /// The transcript runs in this session now. True if anything changed.
    fn enter(&mut self, name: &str, leader: u32) -> bool {
        let same_leader = std::mem::replace(&mut self.leader, leader) == leader;
        if self.names.last().is_some_and(|last| last.name == name) {
            return !same_leader;
        }
        let other = !same_leader && !self.names.is_empty();
        self.names.push(Name { name: name.into(), other });
        true
    }

    /// The index of the name to give to `archive`, and whether it may not
    /// have the transcript's lines, because it does not record one of the
    /// names that count. An archive takes "do not record" along to the next
    /// name it hears. So it hears a new name of a paused session, but not the
    /// other session that a paused conversation went on in: that one is
    /// recorded.
    fn for_archive(&self, archive: &str, paused: &HashSet<String>) -> (usize, bool) {
        let last = self.names.len().saturating_sub(1);
        let from = self.from.get(archive).copied().unwrap_or(0);
        match (from..self.names.len()).find(|&i| paused.contains(&self.names[i].name)) {
            Some(i) => ((i..last).find(|&i| self.names[i + 1].other).unwrap_or(last), true),
            None => (last, false),
        }
    }

    /// `archive` was told the name with index `told`, and its list is newer:
    /// the list shows it if the pause went along. True if this is news.
    fn listed(&mut self, archive: &str, told: usize) -> bool {
        let from = self.from.entry(archive.into()).or_insert(0);
        let news = told > *from;
        *from = told.max(*from);
        news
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

/// The repository of a directory, and its branch.
type GitFacts = (Option<String>, Option<String>);

pub struct Capture {
    readers: Vec<Box<dyn Reader>>,
    env: Env,
    /// By session id.
    tracked: BTreeMap<String, Tracked>,
    /// The last transcript seen in each manymux session, for `previous`.
    last: HashMap<String, String>,
    /// `Self::withheld`.
    withheld: HashSet<String>,
    /// Agent pid → its session's leader pid, while both live.
    owners: HashMap<u32, u32>,
    /// Archives that did not answer, until when to leave them.
    resting: HashMap<String, Instant>,
    /// Git facts per directory, and when they were read.
    git: HashMap<String, (Instant, GitFacts)>,
    /// By session id, for transcripts that were replaced; kept in
    /// `rekeyed_file` across restarts.
    rekeyed: BTreeMap<String, Rekeyed>,
    rekeyed_file: Option<PathBuf>,
    /// By session id, of every transcript seen in a session here.
    names: BTreeMap<String, Names>,
    names_file: Option<PathBuf>,
    leave_out: Option<PathBuf>,
}

impl Capture {
    pub fn new(readers: Vec<Box<dyn Reader>>, env: Env) -> Self {
        Self {
            readers,
            env,
            tracked: BTreeMap::new(),
            last: HashMap::new(),
            withheld: HashSet::new(),
            owners: HashMap::new(),
            resting: HashMap::new(),
            git: HashMap::new(),
            rekeyed: BTreeMap::new(),
            rekeyed_file: None,
            names: BTreeMap::new(),
            names_file: None,
            leave_out: None,
        }
    }

    /// Agents that run in `dir` are not recorded: etd's own, which write the
    /// reports. Some keep a transcript, and `etd logbook report --refresh`
    /// can run in a manymux session.
    pub fn leave_out(mut self, dir: &Path) -> Self {
        self.leave_out = Some(dir.canonicalize().unwrap_or_else(|_| dir.into()));
        self
    }

    /// Keeps the keys of replaced transcripts in the file `rekeyed`, and the
    /// sessions of each transcript in `names` (and reads them now), so a
    /// restart sends on under the same key, and nothing that was paused.
    pub fn remember_in(mut self, rekeyed: PathBuf, names: PathBuf) -> Self {
        fn read<T: serde::de::DeserializeOwned + Default>(file: &Path) -> T {
            config::read_json(file)
                .unwrap_or_else(|e| {
                    warn!("logbook: {e:#}");
                    None
                })
                .unwrap_or_default()
        }
        self.rekeyed = read(&rekeyed);
        self.rekeyed_file = Some(rekeyed);
        self.names = read(&names);
        // A transcript that is gone is never sent again: its key goes too.
        let gone: Vec<&String> = self.names.iter().filter(|(_, n)| !n.path.exists()).map(|(id, _)| id).collect();
        let before = self.rekeyed.len();
        self.rekeyed.retain(|id, _| !gone.contains(&id));
        if self.rekeyed.len() < before {
            self.save_rekeyed();
        }
        self.names.retain(|_, n| n.path.exists() && !n.names.is_empty());
        self.names_file = Some(names);
        self
    }

    fn save_names(&self) {
        if let Some(file) = &self.names_file {
            if let Err(e) = config::write_json(file, &self.names) {
                warn!("logbook: {e:#}");
            }
        }
    }

    fn save_rekeyed(&self) {
        if let Some(file) = &self.rekeyed_file {
            if let Err(e) = config::write_json(file, &self.rekeyed) {
                warn!("logbook: {e:#}");
            }
        }
    }

    fn key_of(&self, id: &str) -> String {
        self.rekeyed.get(id).map_or_else(|| id.to_string(), |r| r.key.clone())
    }

    async fn git_facts(&mut self, cwd: &str) -> GitFacts {
        if let Some((_, known)) = self.git.get(cwd).filter(|(read, _)| read.elapsed() < GIT_FRESH) {
            return known.clone();
        }
        let mut found = git_facts(&self.env, cwd).await;
        // The directory is gone (a worktree at the end of its task), or git
        // is slow: what was known is still the best answer.
        if let Some((_, known)) = self.git.get(cwd).filter(|_| found.0.is_none()) {
            found = known.clone();
        }
        self.git.insert(cwd.into(), (Instant::now(), found.clone()));
        found
    }

    /// The manymux sessions in which a conversation runs, or ran, that an
    /// archive does not record, as the last round found them: also one of a
    /// paused session that goes on in another (Board #479).
    pub fn withheld(&self) -> &HashSet<String> {
        &self.withheld
    }

    /// One round. `sessions`: this machine's manymux sessions (name, leader
    /// pid).
    pub async fn tick(&mut self, sessions: &[(String, u32)], archives: &[Archive], net: &Net) -> Vec<TranscriptStatus> {
        let leaders: HashMap<u32, String> = sessions.iter().map(|(name, pid)| (*pid, name.clone())).collect();
        let mut live: Vec<Live> = self.readers.iter_mut().flat_map(|r| r.live()).collect();
        if let Some(dir) = &self.leave_out {
            live.retain(|agent| !Path::new(&agent.cwd).starts_with(dir));
        }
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
            self.track(agent, mm_session, leader).await;
        }
        for (id, tracked) in &mut self.tracked {
            if !current.contains(id) && tracked.gone_since.is_none() {
                tracked.meta.status = "gone".into();
                tracked.leaf = None;
                tracked.gone_since = Some(Instant::now());
            }
        }
        let mut lists = Vec::new();
        for archive in archives {
            lists.push((archive, archive.paused(&net.me).await));
        }
        let paused = |names: &Names| lists.iter().any(|(archive, list)| names.for_archive(archive.name(&net.me), &list.paused).1);
        let ran_in = |names: &Names| {
            let last = names.names.last()?;
            leaders.get(&names.leader).filter(|name| **name == last.name).cloned()
        };
        self.withheld = self.names.values().filter(|names| paused(names)).filter_map(ran_in).collect();
        let mut statuses = Vec::new();
        let ids: Vec<String> = self.tracked.keys().cloned().collect();
        for id in ids {
            let mut synced = true;
            for (archive, list) in &lists {
                synced &= self.sync(&id, archive, net, list).await;
            }
            let tracked = self.tracked.get_mut(&id).expect("a tracked id");
            let size = fs::metadata(&tracked.path).map(|m| m.len()).unwrap_or(0);
            let names = self.names.get(&id);
            let paused = lists.iter().any(|(archive, list)| match names {
                Some(names) => names.for_archive(archive.name(&net.me), &list.paused).1,
                None => !list.paused.is_empty(),
            });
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

    /// Notes the session that `agent` runs in now. A transcript not seen
    /// before that goes on from `earlier` starts with the sessions of that one.
    fn enter(&mut self, agent: &Live, mm_session: &str, leader: u32, earlier: Option<&str>) {
        let new = !self.names.contains_key(&agent.session_id);
        if new {
            let names = earlier.and_then(|id| self.names.get(id)).cloned().unwrap_or_default();
            self.names.insert(agent.session_id.clone(), Names { path: agent.transcript.clone(), ..names });
        }
        let names = self.names.get_mut(&agent.session_id).expect("just made");
        if names.enter(mm_session, leader) || new {
            self.save_names();
        }
    }

    /// Starts following a transcript, or updates what is known of it.
    async fn track(&mut self, agent: Live, mm_session: String, leader: u32) {
        if self.tracked.contains_key(&agent.session_id) {
            self.enter(&agent, &mm_session, leader, None);
        }
        let (repo, branch) = self.git_facts(&agent.cwd).await;
        if let Some(tracked) = self.tracked.get_mut(&agent.session_id) {
            tracked.meta.status = agent.status;
            tracked.meta.cwd = agent.cwd;
            tracked.leaf = agent.leaf;
            (tracked.meta.repo, tracked.meta.branch) = (repo, branch);
            tracked.gone_since = None;
            if tracked.meta.mm_session != mm_session {
                info!("logbook: {} in {mm_session}, not in {} any more", agent.session_id, tracked.meta.mm_session);
                let old = std::mem::replace(&mut tracked.meta.mm_session, mm_session.clone());
                if self.last.get(&old) == Some(&agent.session_id) {
                    self.last.remove(&old);
                }
                self.last.insert(mm_session, agent.session_id);
            }
            return;
        }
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
        // It belongs to the session it ran in, if that is known (`sync`).
        let resumed = self.resumed(&agent);
        self.enter(&agent, &meta.mm_session, leader, resumed.as_ref().map(|(id, _)| id.as_str()));
        if let Some((earlier, path)) = resumed {
            if !self.tracked.contains_key(&earlier) {
                info!("logbook: {} goes on from {earlier}: sending that too", agent.session_id);
                let ran_in = self.names.get(&earlier).and_then(|n| n.names.last()).map_or(&meta.mm_session, |n| &n.name);
                let meta = LogMeta { status: "gone".into(), mm_session: ran_in.clone(), ..meta.clone() };
                let key = self.key_of(&earlier);
                self.tracked.insert(earlier.clone(), Tracked::new(path, key, meta, Some(Instant::now())));
            }
            previous = Some(earlier);
        }
        let meta = LogMeta { previous, ..meta };
        let key = self.key_of(&agent.session_id);
        let tracked = Tracked { leaf: agent.leaf, ..Tracked::new(agent.transcript, key, meta, None) };
        self.tracked.insert(agent.session_id, tracked);
    }

    /// The transcript `agent` goes on from, from its command line.
    fn resumed(&mut self, agent: &Live) -> Option<(String, PathBuf)> {
        let args = args(agent.pid).unwrap_or_default();
        let reader = self.readers.iter_mut().find(|r| r.agent() == agent.agent)?;
        reader.resumed(&args).filter(|(id, _)| *id != agent.session_id)
    }

    /// Sends what `archive` does not have of transcript `id`. True when it
    /// has all of it.
    async fn sync(&mut self, id: &str, archive: &Archive, net: &Net, list: &List) -> bool {
        let name = archive.name(&net.me).to_string();
        if self.resting.get(&name).is_some_and(|until| Instant::now() < *until) {
            return false;
        }
        let tracked = self.tracked.get_mut(id).expect("a tracked id");
        if tracked.given_up {
            return true;
        }
        if tracked.resting.get(&name).is_some_and(|until| Instant::now() < *until) {
            return false;
        }
        let mut meta = tracked.meta.clone();
        if let Some((told, _)) = tracked.told.get(&name).copied().filter(|(_, at)| list.asked > *at) {
            tracked.told.remove(&name);
            if self.names.get_mut(id).is_some_and(|names| names.listed(&name, told)) {
                self.save_names();
            }
        }
        let (index, paused) = match self.names.get(id) {
            Some(names) => {
                let (index, paused) = names.for_archive(&name, &list.paused);
                meta.mm_session = names.names[index].name.clone();
                (index, paused)
            }
            // An earlier transcript that ran before this etd kept names: in
            // a session of ours that this archive does not record, maybe.
            None if !list.paused.is_empty() => {
                debug!("logbook: {id}: not known where it ran, and {name} does not record every session: not sent");
                return true;
            }
            None => (0, false),
        };
        let tracked = self.tracked.get_mut(id).expect("a tracked id");
        let mut none = Vec::new();
        let retired = self.rekeyed.get_mut(id).map_or(&mut none, |r| &mut r.retired);
        let untold = |retired: &[Retired]| retired.iter().filter(|r| !r.told.contains(&name)).count();
        let before = untold(retired);
        let result = sync_one(tracked, retired, &meta, &name, archive, net, paused).await;
        if untold(retired) != before {
            self.save_rekeyed();
        }
        let tracked = self.tracked.get_mut(id).expect("a tracked id");
        // Only if it heard the name: a file that is away sends nothing.
        let heard = tracked.sent.get(&name).and_then(|s| s.meta.as_ref()).is_some_and(|m| m.mm_session == meta.mm_session);
        if matches!(result, Ok(Some(_))) && heard && tracked.told.get(&name).is_none_or(|(told, _)| *told < index) {
            tracked.told.insert(name.clone(), (index, Instant::now()));
        }
        match result {
            Ok(Some(done)) => done,
            Ok(None) => {
                self.rekey(id);
                false
            }
            Err(e) if e.is::<Refused>() => {
                warn!("logbook: {name}: {id}: {e:#}; again in {BACKOFF:?}");
                tracked.resting.insert(name.clone(), Instant::now() + BACKOFF);
                tracked.sent.remove(&name);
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
            warn!("logbook: {id} was replaced by a shorter file, and {key} is too long for an id: nothing more of it is sent");
            tracked.given_up = true;
            return;
        }
        info!("logbook: {id} was replaced by a shorter file: sending it as {key}");
        let old = std::mem::replace(&mut tracked.key, key.clone());
        tracked.meta.previous = Some(old.clone());
        tracked.sent.clear();
        let entry = self.rekeyed.entry(id.to_string()).or_insert_with(|| Rekeyed { key: String::new(), retired: Vec::new() });
        entry.key = key;
        entry.retired.push(Retired { key: old, told: BTreeSet::new() });
        self.save_rekeyed();
    }
}

/// Sends what `archive` lacks of `tracked`, as `meta`. Some(true) when it has
/// all of it; None when the archive has more than the file (it was replaced).
/// `retired`: its keys before.
async fn sync_one(
    tracked: &mut Tracked,
    retired: &mut [Retired],
    meta: &LogMeta,
    name: &str,
    archive: &Archive,
    net: &Net,
    paused: bool,
) -> anyhow::Result<Option<bool>> {
    let size = match fs::metadata(&tracked.path) {
        Ok(m) => m.len(),
        // Deleted: nothing more to send.
        Err(_) => return Ok(Some(true)),
    };
    let id = tracked.key.as_str();
    let sent = tracked.sent.entry(name.to_string()).or_default();
    for old in retired.iter_mut().filter(|r| !r.told.contains(name)) {
        // Only the status: offset 0 is behind the archive, so nothing is
        // written; `previous: None` keeps the old one's link.
        let gone = LogMeta { status: "gone".into(), previous: None, ..meta.clone() };
        append(archive, net, &old.key, &gone, 0, Vec::new()).await?;
        old.told.insert(name.to_string());
    }
    let mut offset = match sent.offset {
        Some(offset) => offset,
        None => {
            let reached = append(archive, net, id, meta, 0, Vec::new()).await?;
            sent.meta = Some(meta.clone());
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
            offset = append(archive, net, id, meta, size, Vec::new()).await?;
            sent.meta = Some(meta.clone());
        }
    } else {
        while offset < size {
            let (start, bytes) = whole_lines(&tracked.path, offset).map_err(|e| Refused(format!("{}: {e}", tracked.path.display())))?;
            if bytes.is_empty() && start == offset {
                break;
            }
            if start > offset {
                warn!("logbook: {id}: a line of {} bytes is too long to send", start - offset);
            }
            let reached = append(archive, net, id, meta, start, bytes).await?;
            sent.meta = Some(meta.clone());
            if reached <= offset {
                bail!(Refused(format!("the archive did not take it at {offset}")));
            }
            offset = reached;
        }
    }
    if sent.meta.as_ref() != Some(meta) {
        offset = append(archive, net, id, meta, offset, Vec::new()).await?;
        sent.meta = Some(meta.clone());
    }
    // After the lines: the archive has the entry then.
    if meta.agent == "pi" && !paused && sent.leaf.as_ref() != Some(&tracked.leaf) {
        leaf(archive, net, id, tracked.leaf.clone()).await?;
        sent.leaf = Some(tracked.leaf.clone());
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

/// One `LogAppend`; the archive's offset. An answer that is no: `Refused`.
async fn append(archive: &Archive, net: &Net, id: &str, meta: &LogMeta, offset: u64, bytes: Vec<u8>) -> anyhow::Result<u64> {
    match archive {
        Archive::Here { store, appended } => {
            let taken = store.lock().await.append(&net.me, id, meta.clone(), offset, &bytes, config::now_secs());
            let reached = taken.map_err(|e| Refused(format!("{e:#}")))?;
            appended.notify_waiters();
            Ok(reached)
        }
        Archive::There { id: machine, .. } => {
            let request = Request::LogAppend { session_id: id.into(), meta: meta.clone(), offset, bytes };
            match ask(net, *machine, &request).await? {
                Response::LogAck { offset } => Ok(offset),
                Response::Error(e) => bail!(Refused(e)),
                other => bail!("unexpected answer: {other:?}"),
            }
        }
    }
}

/// One `LogLeaf`. An archive before 0.0.52 does not know it, and reads the
/// last line's branch.
async fn leaf(archive: &Archive, net: &Net, id: &str, leaf: Option<String>) -> anyhow::Result<()> {
    match archive {
        Archive::Here { store, .. } => {
            store.lock().await.set_leaf(&net.me, id, leaf, config::now_secs()).map_err(|e| Refused(format!("{e:#}")))?;
        }
        Archive::There { id: machine, .. } => match ask(net, *machine, &Request::LogLeaf { session_id: id.into(), leaf }).await? {
            Response::Pong => {}
            Response::Error(e) => debug!("logbook: {id}: the archive does not take Pi's entry: {e}"),
            other => bail!("unexpected answer: {other:?}"),
        },
    }
    Ok(())
}

/// `request` to the archive `machine`, and its answer.
async fn ask(net: &Net, machine: EndpointId, request: &Request) -> anyhow::Result<Response> {
    let asked = async {
        let conn = net.connections.to(&net.endpoint, machine).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(&mut send, request).await?;
        send.finish()?;
        read_frame::<Response>(&mut recv).await?.context("no answer")
    };
    tokio::time::timeout(Duration::from_secs(30), asked).await.context("timed out")?
}

/// What process `pid` was started with, each argument by itself. `ps` joins
/// them with spaces: then a prompt about `--resume <id>` looks like the flag.
#[cfg(not(target_os = "macos"))]
pub(crate) fn args(pid: u32) -> Option<Vec<String>> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(bytes.strip_suffix(b"\0")?.split(|&b| b == 0).map(|arg| String::from_utf8_lossy(arg).into_owned()).collect())
}

#[cfg(target_os = "macos")]
pub(crate) fn args(pid: u32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, libc::c_int::try_from(pid).ok()?];
    // macOS's limit for arguments and environment together (`ARG_MAX`).
    let mut buf = vec![0u8; 1024 * 1024];
    let mut size: libc::size_t = buf.len();
    // SAFETY: `mib` has three numbers, and the kernel writes at most `size`
    // bytes into `buf` and the length into `size`.
    let done = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    buf.truncate(size);
    (done == 0).then(|| parse_procargs(&buf)).flatten()
}

/// `KERN_PROCARGS2`: the number of arguments, the program's path, NULs up to
/// a word's end, then the arguments and the environment, each with a NUL.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs(buf: &[u8]) -> Option<Vec<String>> {
    let (count, rest) = buf.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let rest = &rest[rest.iter().position(|&b| b == 0)?..];
    let rest = &rest[rest.iter().position(|&b| b != 0)?..];
    Some(rest.split(|&b| b == 0).take(count).map(|arg| String::from_utf8_lossy(arg).into_owned()).collect())
}

/// The repository of `cwd` (its `origin` URL, else its root) and the branch.
async fn git_facts(env: &Env, cwd: &str) -> GitFacts {
    let git = |args: &'static [&'static str]| {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(cwd).args(args).env_clear().envs(env);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        async move {
            let out = run_with_group_timeout(&mut cmd, GIT_LIMIT, GRACE).await.ok().filter(|o| o.status.success())?;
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

    fn paused(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// Board #164.
    #[test]
    fn a_renamed_session_stays_paused_until_the_archive_lists_its_new_name() {
        let mut names = Names::default();
        assert!(names.enter("claude", 1) && !names.enter("claude", 1));
        assert_eq!(names.for_archive("trigkey", &paused(&["claude"])), (0, true));
        assert_eq!(names.for_archive("trigkey", &paused(&[])), (0, false));
        // Renamed: the list that the source has knows only the old name.
        assert!(names.enter("guide", 1));
        assert_eq!(names.for_archive("trigkey", &paused(&["claude"])), (1, true), "it hears the new name");
        // Told, and its next list decides: paused under the new name, or not any more.
        assert!(names.listed("trigkey", 1) && !names.listed("trigkey", 1));
        assert_eq!(names.for_archive("trigkey", &paused(&["claude", "guide"])), (1, true));
        assert_eq!(names.for_archive("trigkey", &paused(&["claude"])), (1, false), "the owner records it again");
        assert_eq!(names.for_archive("other", &paused(&["claude"])), (1, true), "each archive has its own list");
    }

    /// Board #244.
    #[test]
    fn a_paused_conversation_in_another_session_goes_by_the_paused_name() {
        let mut names = Names::default();
        names.enter("secret", 1);
        names.enter("hidden", 1);
        names.enter("work", 2);
        assert_eq!(names.for_archive("trigkey", &paused(&["secret"])), (1, true), "renamed, then resumed in work");
        assert_eq!(names.for_archive("trigkey", &paused(&["secret", "hidden"])), (1, true));
        assert_eq!(names.for_archive("trigkey", &paused(&["work"])), (2, true));
        assert_eq!(names.for_archive("trigkey", &paused(&["x"])), (2, false));
        // Heard of as `work`: what `secret` is later does not count.
        names.listed("trigkey", 2);
        assert_eq!(names.for_archive("trigkey", &paused(&["secret", "hidden"])), (2, false));
        // The same name again under a new leader is the same session to an archive.
        assert!(names.enter("work", 3));
        assert_eq!(names.names.len(), 3);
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
        assert_eq!(whole_lines(&path, 0).unwrap(), (0, b"one\ntwo\n".to_vec()));
        assert_eq!(whole_lines(&path, 4).unwrap(), (4, b"two\n".to_vec()));
        assert!(whole_lines(&path, 8).unwrap().1.is_empty(), "half a line waits");
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"ee\n").unwrap();
        assert_eq!(whole_lines(&path, 8).unwrap(), (8, b"three\n".to_vec()));
        // Many lines: one batch is at most BATCH bytes.
        let line = format!("{}\n", "x".repeat(999));
        fs::write(&path, line.repeat(600)).unwrap();
        let (_, first) = whole_lines(&path, 0).unwrap();
        assert!(first.len() <= BATCH && first.len().is_multiple_of(1000) && !first.is_empty());
        // One line longer than BATCH comes whole.
        let long = format!("{}\nnext\n", "y".repeat(BATCH + 10));
        fs::write(&path, &long).unwrap();
        assert_eq!(whole_lines(&path, 0).unwrap().1.len(), BATCH + 11);
        // One too long for a frame: skipped, once its end is there.
        let longer = "z".repeat(LONGEST);
        fs::write(&path, &longer).unwrap();
        assert_eq!(whole_lines(&path, 0).unwrap(), (0, Vec::new()));
        fs::write(&path, format!("{longer}\nnext\n")).unwrap();
        assert_eq!(whole_lines(&path, 0).unwrap(), (LONGEST as u64 + 1, b"next\n".to_vec()));
    }

    #[test]
    fn the_arguments_of_a_process_stay_apart() {
        let mut child = std::process::Command::new("sleep").args(["30"]).spawn().unwrap();
        // The child is there a moment before its arguments are. Until then it
        // has none, or those of this process.
        let own = args(std::process::id());
        let started = Instant::now();
        let found = loop {
            match args(child.id()) {
                found if (found.is_none() || found == own) && started.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                found => break found,
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(found.unwrap()[1..], ["30"]);
        assert_eq!(args(u32::MAX), None);
        // macOS.
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/claude\0\0\0\0claude\0fix --resume x\0-c\0HOME=/h\0");
        assert_eq!(parse_procargs(&buf).unwrap(), ["claude", "fix --resume x", "-c"]);
        assert_eq!(parse_procargs(b"abc"), None);
    }

    /// The branch changes while the agent runs; its directory can go away.
    #[tokio::test]
    async fn git_facts_are_read_again_after_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let cwd = repo.display().to_string();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
        fs::create_dir(&repo).unwrap();
        git(&["init", "-q", "-b", "one"]);
        git(&["remote", "add", "origin", "git@example.com:x/y"]);
        let mut capture = Capture::new(Vec::new(), std::env::vars().collect());
        let known = |branch: &str| (Some("git@example.com:x/y".to_string()), Some(branch.to_string()));
        assert_eq!(capture.git_facts(&cwd).await, known("one"));
        git(&["symbolic-ref", "HEAD", "refs/heads/two"]);
        assert_eq!(capture.git_facts(&cwd).await, known("one"), "not again at once");
        let later = |capture: &mut Capture| {
            let read = &mut capture.git.get_mut(&cwd).unwrap().0;
            *read = read.checked_sub(GIT_FRESH).unwrap();
        };
        later(&mut capture);
        assert_eq!(capture.git_facts(&cwd).await, known("two"));
        fs::remove_dir_all(&repo).unwrap();
        later(&mut capture);
        assert_eq!(capture.git_facts(&cwd).await, known("two"), "the last that was known");
    }

    #[test]
    fn the_key_of_a_transcript_that_is_gone_goes() {
        let dir = tempfile::tempdir().unwrap();
        let (rekeyed, names) = (dir.path().join("rekeyed.json"), dir.path().join("names.json"));
        let here = dir.path().join("here.jsonl");
        fs::write(&here, "").unwrap();
        // One that is here, one that is gone, and one whose file is not known.
        fs::write(&rekeyed, r#"{"here":"here-r2","gone":"gone-r2","unknown":"unknown-r2"}"#).unwrap();
        let ran = |path: &Path| Names { path: path.into(), names: vec![Name { name: "work".into(), other: false }], ..Default::default() };
        let known = BTreeMap::from([("here", ran(&here)), ("gone", ran(&dir.path().join("gone.jsonl")))]);
        config::write_json(&names, &known).unwrap();
        let capture = Capture::new(Vec::new(), Env::default()).remember_in(rekeyed.clone(), names);
        assert_eq!((capture.key_of("here"), capture.key_of("gone")), ("here-r2".into(), "gone".into()));
        let kept: BTreeMap<String, Rekeyed> = config::read_json(&rekeyed).unwrap().unwrap();
        assert_eq!(kept.into_keys().collect::<Vec<_>>(), ["here", "unknown"]);
    }

    #[test]
    fn keys_of_an_older_etd_are_read() {
        let old: BTreeMap<String, Rekeyed> = serde_json::from_str(r#"{"a":"a-r2"}"#).unwrap();
        assert_eq!(old["a"], Rekeyed { key: "a-r2".into(), retired: Vec::new() });
        let text = serde_json::to_string(&old).unwrap();
        assert_eq!(serde_json::from_str::<BTreeMap<String, Rekeyed>>(&text).unwrap(), old);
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
