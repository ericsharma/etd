//! Managed sessions (etd 007, docs/PI.md "Managed sessions"): Pi processes in
//! RPC mode that etd starts, owns and ends, with no terminal. They exist only
//! where the owner turned them on (`etd agents managed on`), and only because
//! a device asked for one (`LiveStart`): nothing else starts one, and nothing
//! starts one again.
//!
//! - The process: in a group of its own, its stdin and stdout are etd's
//!   alone. When etd goes, also by a kill, its stdin ends, and Pi with it.
//! - Its view and its commands are session.rs's, as for a Pi in a terminal;
//!   rpc.rs speaks Pi's lines.
//! - Its conversation is recorded as any other (logbook/): the name of the
//!   managed session is where a manymux session has its name.
//! - `managed-sessions.json` says which there were: ids and folders, no text.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use et_proto::live::{valid_id, LiveSession, ManagedInfo, ManagedSession, Reply, Source, Start};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use super::rpc::{Adapter, Frames, Here, Out};
use super::session::{Asker, Heard, Hello, Told, ON_THE_WAY};
use super::{Attached, Process, Registry};
use crate::group::Group;
use crate::logbook::{self, capture, pi, processes};
use crate::server::State;
use crate::tmux::Env;
use crate::{agents, config, secrets, text};

/// Managed sessions at once.
const MOST: usize = 8;
/// The conversations that are remembered.
const REMEMBERED: usize = 50;
/// Pi has to say which conversation it has in this time.
const STARTS: Duration = Duration::from_secs(60);
/// With nothing to do and nobody who sends anything for so long, it ends.
const IDLE: Duration = Duration::from_secs(24 * 3600);
/// Pi writes its last words and ends in this time, else it is killed.
const ENDS: Duration = Duration::from_secs(10);
/// The same while etd itself stops.
const ENDS_SOON: Duration = Duration::from_secs(4);
const TICK: Duration = Duration::from_millis(500);
/// Lines on their way to Pi's stdin. One that reads nothing is no Pi.
const TO_PI: usize = 128;
/// Whether it is still turned on here.
const LOOK: Duration = Duration::from_secs(5);
/// The versions of Pi whose RPC mode is known: 1.12 and later ones of 1.
const VERSION: (u32, u32) = (1, 12);
/// In the environment of a managed Pi, and so of all that it starts.
const MARK: &str = "ETD_MANAGED";

/// `managed.json`: whether the owner lets devices start one here.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    on: bool,
}

/// One conversation (`managed-sessions.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    name: String,
    session_id: String,
    file: Option<PathBuf>,
    cwd: PathBuf,
    source: Option<Source>,
    leaf: Option<String>,
    trust_project: bool,
    /// `ManagedSession::state`.
    state: String,
    started: u64,
    ended: Option<u64>,
    /// Which `LiveStart` it came from.
    start: String,
    /// The process, to find what an etd left behind.
    pid: u32,
    pid_started: u64,
    mark: String,
}

/// What came of a start: every ask with its id gets the same.
type Outcome = Option<Result<LiveSession, Refused>>;

#[derive(Debug, Clone)]
struct Refused {
    code: &'static str,
    message: String,
}

fn refused(code: &'static str, message: impl Into<String>) -> Refused {
    Refused { code, message: message.into() }
}

#[derive(Debug, Default)]
pub(super) struct Managed {
    starts: Mutex<HashMap<String, (Start, watch::Receiver<Outcome>)>>,
    running: Mutex<HashMap<String, Running>>,
    /// What an earlier etd left is seen to. Nothing starts before that.
    ready: watch::Sender<bool>,
}

/// A process that is there, by the name of its session.
#[derive(Debug)]
struct Running {
    pid: u32,
    instance: Option<String>,
    /// How it is to end (`ManagedSession::state`). It is over when the task
    /// drops the other end.
    end: mpsc::Sender<(&'static str, Duration)>,
}

fn settings(state: &State) -> bool {
    config::read_json::<Settings>(&state.paths().managed()).ok().flatten().unwrap_or_default().on
}

fn records(state: &State) -> Vec<Record> {
    config::read_json(&state.paths().managed_sessions()).ok().flatten().unwrap_or_default()
}

/// Changes the records, under one lock.
fn record(state: &State, change: impl FnOnce(&mut Vec<Record>)) {
    let mut running = state.agents_live().managed.running.lock().unwrap();
    record_locked(state, &mut running, change);
}

fn record_locked(state: &State, _: &mut HashMap<String, Running>, change: impl FnOnce(&mut Vec<Record>)) {
    let mut all = records(state);
    change(&mut all);
    while all.len() > REMEMBERED {
        let oldest = all.iter().position(|r| r.state != "running").unwrap_or(0);
        all.remove(oldest);
    }
    if let Err(e) = config::write_json(&state.paths().managed_sessions(), &all) {
        warn!("managed: {e:#}");
    }
}

/// Why no session can start here now, by what is installed.
fn missing(env: &Env, version: Option<&str>) -> Option<&'static str> {
    let Some(version) = version else { return Some("not_installed") };
    let mut parts = version.split(['.', '-']).map(|n| n.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    if major != VERSION.0 || minor < VERSION.1 {
        return Some("agent_version");
    }
    (!pi::installed(env)).then_some("no_extension")
}

/// `LiveInfo::managed`. `version`: of the installed Pi.
pub(crate) fn info(state: &State, device: bool, version: Option<&str>) -> ManagedInfo {
    let why = match settings(state) {
        false => Some("off"),
        true if !device => Some("read_only"),
        true => missing(state.env(), version),
    };
    let running = state.agents_live().managed.running.lock().unwrap();
    let session = |r: Record| {
        let runs = r.state == "running";
        ManagedSession {
            instance: running.get(&r.name).filter(|_| runs).and_then(|r| r.instance.clone()),
            resumable: !runs && r.file.as_deref().is_some_and(Path::is_file),
            name: r.name,
            session_id: r.session_id,
            cwd: r.cwd.display().to_string(),
            source: r.source,
            leaf: r.leaf,
            state: r.state,
            trust_project: r.trust_project,
            started: r.started,
            ended: r.ended,
        }
    };
    let sessions = records(state).into_iter().rev().map(session).collect();
    ManagedInfo { agent: "pi".into(), ready: why.is_none(), why: why.map(String::from), sessions }
}

/// The managed sessions that run, as `mm::sessions` lists the manymux ones:
/// name and pid. For the capture (logbook/).
pub(crate) fn sessions(state: &State) -> Vec<(String, u32)> {
    state.agents_live().managed.running.lock().unwrap().iter().map(|(name, r)| (name.clone(), r.pid)).collect()
}

fn random<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    // No random bytes: the system is broken, and a name that is taken is
    // refused below.
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `LiveStart`. The start goes on when the asker is gone; the same id then
/// finds it.
pub(crate) async fn start(state: &Arc<State>, asker: &Asker, start: Start) -> Reply {
    let no = |r: Refused| super::serve::error(r.code, r.message);
    if !asker.device {
        return no(refused("read_only", "only the owner's devices start an agent"));
    }
    if !valid_id(&start.id) {
        return no(refused("bad_request", "no such id"));
    }
    let key = format!("{}/{}", asker.id, start.id);
    let mut outcome = {
        let mut starts = state.agents_live().managed.starts.lock().unwrap();
        match starts.get(&key) {
            Some((same, outcome)) if *same == start => outcome.clone(),
            Some(_) => return no(refused("id_reused", "another start had this id")),
            None => {
                // One that an etd before this one had: it is not done again.
                if records(state).iter().any(|r| r.start == key) {
                    return no(refused("gone", "this session was started before, and has ended; it can be resumed"));
                }
                // Only the ones that are settled can be forgotten.
                if starts.len() >= 256 {
                    starts.retain(|_, (_, outcome)| outcome.borrow().is_none());
                }
                let (tell, outcome) = watch::channel(None);
                starts.insert(key.clone(), (start.clone(), outcome.clone()));
                let (state, by) = (state.clone(), asker.name.clone());
                tokio::spawn(async move {
                    if let Err(r) = run(&state, &by, key, start, &tell).await {
                        info!("managed: no session for {by}: {}", r.message);
                        let _ = tell.send(Some(Err(r)));
                    }
                });
                outcome
            }
        }
    };
    let outcome = outcome.wait_for(Option::is_some).await.map(|o| o.clone());
    match outcome {
        Ok(Some(Ok(session))) => Reply::Started { session: Box::new(session) },
        Ok(Some(Err(r))) => no(r),
        _ => no(refused("failed", "it did not start")),
    }
}

/// The folder that a device named: a real one, in the user's home.
fn folder(env: &Env, cwd: Option<&str>) -> Result<PathBuf, Refused> {
    let bad = |why: &str| refused("bad_folder", why);
    let home = crate::ops::home(env).ok().and_then(|home| home.canonicalize().ok()).ok_or_else(|| bad("no home folder"))?;
    let cwd = Path::new(cwd.ok_or_else(|| bad("no folder"))?);
    if !cwd.is_absolute() {
        return Err(bad("not an absolute path"));
    }
    let cwd = cwd.canonicalize().map_err(|_| bad("no such folder"))?;
    if !cwd.is_dir() || !cwd.starts_with(&home) {
        return Err(bad("not a folder in the home folder"));
    }
    Ok(cwd)
}

/// Where Pi keeps the sessions of `cwd`, said to it: else it takes the
/// folder that the project's own settings name, before it asks if the
/// project is trusted. None: `PI_CODING_AGENT_SESSION_DIR` decides.
fn session_dir(env: &Env, cwd: &Path) -> Option<PathBuf> {
    if env.get("PI_CODING_AGENT_SESSION_DIR").is_some_and(|dir| !dir.is_empty()) {
        return None;
    }
    let name = cwd.to_str()?.trim_start_matches('/').replace(['/', '\\', ':'], "-");
    Some(pi::agent_dir(env)?.join("sessions").join(format!("--{name}--")))
}

/// All of one managed session, from its start to its end.
async fn run(state: &Arc<State>, by: &str, key: String, start: Start, tell: &watch::Sender<Outcome>) -> Result<(), Refused> {
    let env = state.env();
    let _ = state.agents_live().managed.ready.subscribe().wait_for(|ready| *ready).await;
    if !settings(state) {
        return Err(refused("off", "managed sessions are off on this machine: etd agents managed on"));
    }
    if start.agent != "pi" {
        return Err(refused("bad_request", "no such managed agent"));
    }
    let version = agents::installed_version("pi", env).await;
    if let Some(why) = missing(env, version.as_deref()) {
        return Err(refused(why, format!("Pi here: {}", version.as_deref().unwrap_or("not installed"))));
    }
    let program = agents::find("pi", env).ok_or_else(|| refused("not_installed", "no pi here"))?;
    let model = |m: &String| m.contains('/') && !m.starts_with('-') && m.len() <= 200 && !m.chars().any(char::is_control);
    if start.model.as_ref().is_some_and(|m| !model(m)) {
        return Err(refused("bad_model", "not <provider>/<model>"));
    }
    let resumes = match &start.resume {
        None => None,
        Some(id) => Some(resumed(state, id).await?),
    };
    let cwd = match &resumes {
        Some(before) => before.cwd.canonicalize().map_err(|_| refused("bad_folder", "its folder is gone"))?,
        None => folder(env, start.cwd.as_deref())?,
    };

    let mut mark = random::<16>();
    let mut command = Command::new(program);
    command.args(["--mode", "rpc", if start.trust_project { "--approve" } else { "--no-approve" }]);
    if let Some(dir) = session_dir(env, &cwd) {
        command.arg("--session-dir").arg(dir);
    }
    if let Some(file) = resumes.as_ref().and_then(|r| r.file.as_ref()) {
        command.arg("--session").arg(file);
    }
    if let Some(model) = &start.model {
        command.args(["--model", model]);
    }
    command.env_clear().envs(env).env_remove("MM_SESSION").env(MARK, &mark).current_dir(&cwd);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());

    // Under one lock: how many run, the name, the process and its record.
    let (end, ends) = mpsc::channel(4);
    let (group, record) = {
        let mut running = state.agents_live().managed.running.lock().unwrap();
        if running.len() >= MOST {
            return Err(refused("full", format!("{MOST} managed sessions run already")));
        }
        let before = resumes.as_ref();
        if before.is_some_and(|r| records(state).iter().any(|now| now.session_id == r.session_id && now.state == "running")) {
            return Err(refused("running", "it runs already"));
        }
        // The name goes on with the conversation, and "do not record" with
        // the name. A fork can have it now.
        let name = before.map(|r| r.name.clone()).filter(|name| !running.contains_key(name));
        let name = name.unwrap_or_else(|| format!("managed/{}", random::<4>()));
        let group = Group::spawn(&mut command).map_err(|e| refused("failed", format!("start pi: {e}")))?;
        let pid = group.id().ok_or_else(|| refused("failed", "pi ended at once"))?;
        running.insert(name.clone(), Running { pid, instance: None, end });
        let record = Record {
            name,
            cwd,
            session_id: before.map(|r| r.session_id.clone()).unwrap_or_default(),
            file: before.and_then(|r| r.file.clone()),
            source: before.and_then(|r| r.source.clone()),
            leaf: before.and_then(|r| r.leaf.clone()),
            trust_project: start.trust_project,
            state: "running".into(),
            started: config::now_secs(),
            ended: None,
            start: key,
            pid,
            pid_started: config::now_secs(),
            mark: std::mem::take(&mut mark),
        };
        if before.is_some() {
            record_locked(state, &mut running, |all| put(all, record.clone()));
        }
        (group, record)
    };
    info!("managed: {} for {by} in {}: pid {}", record.name, record.cwd.display(), record.pid);
    let had_file = resumes.is_some();
    let session = Managing {
        state: state.clone(),
        adapter: Adapter::default(),
        attached: None,
        told: None,
        stdin: None,
        used: Instant::now(),
        had_file,
        ending: None,
        record,
        tell,
    };
    session.manage(group, ends).await
}

/// The record of a conversation that can go on.
async fn resumed(state: &State, session_id: &str) -> Result<Record, Refused> {
    let record = records(state).into_iter().find(|r| r.session_id == session_id);
    let record = record.ok_or_else(|| refused("no_session", "no managed session had this conversation"))?;
    let Some(pi) = pi::Pi::from_env(state.env()) else { return Err(refused("no_session", "no home folder")) };
    let (id, file) = (session_id.to_string(), record.file.clone());
    // Also a Pi in a terminal: two of them would write one file.
    let looked = tokio::task::spawn_blocking(move || {
        let runs = pi.registered().iter().any(|r| r.session_id == id);
        (runs, file.and_then(|file| pi.session_file(&file, &id)))
    });
    match looked.await {
        Ok((true, _)) => Err(refused("running", "it runs already, here or in a terminal")),
        Ok((_, Some(file))) => Ok(Record { file: Some(file), ..record }),
        _ => Err(refused("no_session", "Pi has no file of it (it writes one with its first reply)")),
    }
}

/// The record in the place of the one of the same conversation, else new.
fn put(all: &mut Vec<Record>, record: Record) {
    all.retain(|r| r.session_id != record.session_id);
    all.push(record);
}

/// One managed session while its process is there.
struct Managing<'a> {
    state: Arc<State>,
    record: Record,
    adapter: Adapter,
    attached: Option<Attached>,
    /// What the devices send, of this generation.
    told: Option<mpsc::Receiver<Told>>,
    stdin: Option<mpsc::Sender<Vec<u8>>>,
    used: Instant,
    had_file: bool,
    ending: Option<&'static str>,
    tell: &'a watch::Sender<Outcome>,
}

impl Managing<'_> {
    async fn manage(mut self, mut group: Group, mut ends: mpsc::Receiver<(&'static str, Duration)>) -> Result<(), Refused> {
        let child = group.child();
        let (Some(stdin), Some(mut stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            self.over(group, "crashed", Duration::ZERO, None).await;
            return Err(refused("failed", "no pipes"));
        };
        let (to_pi, lines) = mpsc::channel(TO_PI);
        self.stdin = Some(to_pi);
        tokio::spawn(write(stdin, lines));
        let errors = tokio::spawn(last_words(stderr));

        let begun = Instant::now();
        let outs = self.adapter.start(begun);
        self.act(outs);
        let mut frames = Frames::default();
        let mut buf = vec![0u8; 64 * 1024];
        let mut tick = tokio::time::interval(TICK);
        let mut grace = ENDS;
        // Nothing here waits for a follower or for Pi's stdin, so Pi's
        // stdout is always read.
        while self.ending.is_none() {
            tokio::select! {
                read = stdout.read(&mut buf) => match read {
                    Ok(n @ 1..) => self.hear(&mut frames, &buf[..n]),
                    _ => break,
                },
                Some(told) = next(&mut self.told) => {
                    self.used = Instant::now();
                    let outs = self.adapter.told(told, Instant::now());
                    self.act(outs);
                }
                Some((how, within)) = ends.recv() => (self.ending, grace) = (Some(how), within),
                _ = tick.tick() => {
                    let outs = self.adapter.tick(Instant::now());
                    self.act(outs);
                    if !self.adapter.is_quiet() {
                        self.used = Instant::now();
                    }
                    if self.attached.is_none() && begun.elapsed() >= STARTS {
                        break;
                    }
                    if self.used.elapsed() >= IDLE {
                        self.ending = Some("idle");
                    }
                }
            }
        }
        let how = self.ending.unwrap_or("crashed");
        let started = self.attached.is_some();
        self.over(group, how, grace, Some(stdout)).await;
        let said = errors.await.unwrap_or_default();
        if !said.is_empty() {
            debug!("managed: stderr: {said}");
        }
        if started {
            return Ok(());
        }
        let why = if said.is_empty() { "Pi did not start".to_string() } else { format!("Pi did not start: {said}") };
        Err(refused("failed", why))
    }

    fn hear(&mut self, frames: &mut Frames, bytes: &[u8]) {
        let skipped = frames.skipped;
        for line in frames.feed(bytes) {
            let outs = self.adapter.line(&line, Instant::now());
            self.act(outs);
        }
        if frames.skipped > skipped {
            let outs = self.adapter.skipped();
            self.act(outs);
        }
    }

    fn act(&mut self, outs: Vec<Out>) {
        for out in outs {
            match out {
                Out::Pi(line) => {
                    let mut line = line.to_string().into_bytes();
                    line.push(b'\n');
                    if self.stdin.as_ref().is_some_and(|stdin| stdin.try_send(line).is_err()) {
                        self.lost("reads nothing any more");
                    }
                }
                Out::Say(heard) => {
                    if let Heard::Leaf { leaf } = &heard {
                        self.record.leaf = leaf.clone();
                        self.save();
                    }
                    self.say(heard);
                }
                Out::Here(here) => {
                    if let Err(e) = self.here(here) {
                        self.lost(&format!("{e:#}"));
                    }
                }
                Out::Close => self.ending = Some("closed"),
                Out::Lost => self.lost("does not say which conversation it has"),
            }
        }
    }

    fn lost(&mut self, why: &str) {
        if self.ending.is_none() {
            warn!("managed: {}: Pi {why}", self.record.name);
            self.ending = Some("crashed");
        }
    }

    fn say(&self, heard: Heard) {
        if let Some(attached) = &self.attached {
            let redact = matches!(heard, Heard::Text { .. }) || logbook::settings(self.state.paths()).redacts();
            attached.heard(heard, redact);
        }
    }

    fn save(&self) {
        record(&self.state, |all| match all.iter_mut().find(|r| r.session_id == self.record.session_id) {
            Some(r) => *r = self.record.clone(),
            None => all.push(self.record.clone()),
        });
    }

    /// Pi is in this conversation: the first one, or a fork.
    fn here(&mut self, here: Here) -> anyhow::Result<()> {
        let env = self.state.env();
        anyhow::ensure!(et_proto::logbook::valid_session_id(&here.session_id), "has no session id");
        let first = self.attached.is_none();
        let resumed = first && !self.record.session_id.is_empty();
        anyhow::ensure!(!resumed || self.record.session_id == here.session_id, "opened another conversation");
        // The capture believes only a file there, so nothing else is run.
        let sessions = pi::Pi::from_env(env).map(|pi| pi.sessions().to_path_buf());
        // A resumed one is named by its real path (macOS: /var, /private/var).
        let real = sessions.as_ref().and_then(|dir| dir.canonicalize().ok());
        let ours = |file: &PathBuf| sessions.iter().chain(&real).any(|dir| file.starts_with(dir));
        let file = here.file.map(PathBuf::from).filter(ours);
        anyhow::ensure!(file.is_some(), "keeps its session outside of its sessions folder");
        let now = config::now_secs();
        if !first {
            // The source stays as it is, and can go on by itself later.
            (self.record.state, self.record.ended) = ("forked".into(), Some(now));
            self.save();
            (self.record.state, self.record.ended, self.record.started) = ("running".into(), None, now);
        }
        if !resumed {
            self.record.source = here.source;
        }
        (self.record.session_id, self.record.file) = (here.session_id.clone(), file);
        let leaf = pi::leaf_of(env, &here.session_id);
        self.adapter.at(leaf.clone());
        self.record.leaf = leaf.clone();
        self.save();

        let name = self.record.name.clone();
        // A fork is as open as its source: what is not recorded is not forked.
        let open = match &self.attached {
            Some(source) => source.session.is_open(),
            None => self.state.logbook().shows(&name, &here.session_id, self.had_file),
        };
        let hello = Hello {
            session_id: here.session_id,
            cwd: self.record.cwd.display().to_string(),
            leaf,
            can: here.can,
            open,
            managed: Some(name.clone()),
            source: self.record.source.clone(),
            ..Default::default()
        };
        let (pid, started) = (self.record.pid, self.record.pid_started);
        let process = Process { agent: "pi", pid, started, leader: pid, had_file: first && self.had_file, managed: true };
        let (link, told) = mpsc::channel(ON_THE_WAY);
        let attached = Registry::attach(&self.state, process, hello, link).map_err(|e| anyhow::anyhow!("a random id: {e}"))?;
        self.told = Some(told);
        if let Some(running) = self.state.agents_live().managed.running.lock().unwrap().get_mut(&name) {
            running.instance = Some(attached.session.instance.clone());
        }
        if first {
            let _ = self.tell.send(Some(Ok(attached.session.info(true))));
        }
        self.attached = Some(attached);
        Ok(())
    }

    /// Ends the process and all that it started, then says so.
    async fn over(&mut self, mut group: Group, how: &'static str, grace: Duration, stdout: Option<tokio::process::ChildStdout>) {
        // Its own end of stdin, and SIGTERM with it, is how Pi ends in order.
        self.stdin = None;
        let started = descendants(self.state.env(), self.record.pid).await;
        let drain = async {
            // Pi waits until its last words are read.
            if let Some(mut stdout) = stdout {
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(1..) = stdout.read(&mut buf).await {}
            }
            std::future::pending::<()>().await
        };
        tokio::select! {
            () = group.stop(grace) => {}
            () = drain => {}
        }
        kill(&started, &self.record.mark, self.state.env()).await;
        info!("managed: {}: {how}", self.record.name);
        if let Some(attached) = self.attached.take() {
            if how == "crashed" {
                attached.heard(Heard::Notice { level: "error".into(), text: "Pi ended unexpectedly. Nothing is sent again.".into() }, true);
            }
            attached.session.end(attached.generation);
            self.state.agents_live().heard.notify_one();
        }
        let mut running = self.state.agents_live().managed.running.lock().unwrap();
        (self.record.state, self.record.ended) = (how.into(), Some(config::now_secs()));
        if !self.record.session_id.is_empty() {
            record_locked(&self.state, &mut running, |all| put(all, self.record.clone()));
        }
        running.remove(&self.record.name);
    }
}

/// The next of a channel that is there only sometimes.
async fn next(told: &mut Option<mpsc::Receiver<Told>>) -> Option<Told> {
    match told {
        Some(told) => told.recv().await,
        None => std::future::pending().await,
    }
}

/// Pi's stdin, at Pi's own pace. Ends it when nobody has more to say.
async fn write(mut stdin: tokio::process::ChildStdin, mut lines: mpsc::Receiver<Vec<u8>>) {
    while let Some(line) = lines.recv().await {
        if stdin.write_all(&line).await.is_err() {
            return;
        }
    }
}

/// The end of what Pi says on stderr, all of it read: for etd's log, and for
/// a start that failed. Never a part of the view.
async fn last_words(mut stderr: tokio::process::ChildStderr) -> String {
    let (mut all, mut buf) = (Vec::new(), [0u8; 4096]);
    while let Ok(n @ 1..) = stderr.read(&mut buf).await {
        all.extend_from_slice(&buf[..n]);
        if all.len() > 64 * 1024 {
            all.drain(..32 * 1024);
        }
    }
    text::cut(&secrets::redact(&String::from_utf8_lossy(&all)), 600)
}

/// The processes that `pid` started, and those that they started.
async fn descendants(env: &Env, pid: u32) -> Vec<u32> {
    let parents = capture::parents(env).await.unwrap_or_default();
    let mut found = vec![pid];
    loop {
        let more: Vec<u32> = parents.iter().filter(|(p, of)| found.contains(of) && !found.contains(p)).map(|(p, _)| *p).collect();
        if more.is_empty() {
            found.remove(0);
            return found;
        }
        found.extend(more);
    }
}

/// Servers that a tool can have started for others too: a tmux server has
/// every session of the user.
const SHARED: [&str; 4] = ["tmux", "mm", "screen", "etd"];

/// Kills what a managed Pi left: its tools run in groups of their own.
/// `started`: what was below it before it ended.
async fn kill(started: &[u32], mark: &str, env: &Env) {
    let parents = capture::parents(env).await.unwrap_or_default();
    // Still there, and either lost its parent or still has one of them.
    let left = started.iter().filter(|pid| parents.get(pid).is_some_and(|p| *p == 1 || started.contains(p)));
    let mut left: Vec<u32> = left.copied().collect();
    left.extend(marked(mark));
    left.sort();
    left.dedup();
    // One that this etd runs in itself is not what a tool started.
    let ours = above(std::process::id(), &parents);
    let shared = |pid| {
        if ours.contains(&pid) {
            return false;
        }
        let args = capture::args(pid).unwrap_or_default();
        let name = args.first().and_then(|program| Path::new(program).file_name()).map(|n| n.to_string_lossy().into_owned());
        name.is_some_and(|n| SHARED.iter().any(|s| n.split([':', ' ']).next() == Some(s)))
    };
    // The shells in a tmux server have the server's environment, and so the
    // mark, but are not Pi's.
    for pid in left.into_iter().filter(|pid| !above(*pid, &parents).into_iter().any(shared)) {
        // SAFETY: a plain system call.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
}

/// `pid` and those that it descends from.
fn above(pid: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let up = |pid: &u32| parents.get(pid).copied().filter(|pid| *pid > 1);
    // With an end: pids are used again while `ps` lists them.
    std::iter::successors(Some(pid), up).take(64).collect()
}

/// This user's processes with the mark of one managed session, also after
/// their parents are gone. Linux only: macOS does not show the environment
/// of its own programs.
fn marked(mark: &str) -> Vec<u32> {
    let wanted = format!("{MARK}={mark}");
    if mark.is_empty() {
        return Vec::new();
    }
    let pids = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    let pids = pids.filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok());
    let has =
        |pid: &u32| std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|env| env.split(|&b| b == 0).any(|v| v == wanted.as_bytes()));
    pids.filter(has).collect()
}

/// While etd runs: first what an etd before left, then what the owner turned
/// off.
pub(super) async fn watch(state: &Arc<State>) {
    let env = state.env();
    for old in records(state).into_iter().filter(|r| r.state == "running") {
        let pid = old.pid;
        let process = tokio::task::spawn_blocking(move || processes::one(pid, "pi")).await.ok().flatten();
        let same = process.is_some_and(|p| p.started.abs_diff(old.pid_started) <= super::channel::SLACK);
        let mut below = Vec::new();
        if same {
            // Its stdin ended with that etd: it is on its way out.
            below = descendants(env, pid).await;
            let gone = async {
                while processes::is(pid, "pi") {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            if tokio::time::timeout(ENDS, gone).await.is_err() {
                below.push(pid);
            }
        }
        kill(&below, &old.mark, env).await;
        info!("managed: {} was interrupted when etd stopped", old.name);
        record(state, |all| {
            for r in all.iter_mut().filter(|r| r.session_id == old.session_id) {
                (r.state, r.ended) = ("interrupted".into(), Some(config::now_secs()));
            }
        });
    }
    state.agents_live().managed.ready.send_replace(true);
    loop {
        tokio::time::sleep(LOOK).await;
        if !sessions(state).is_empty() && !(settings(state) && pi::installed(env)) {
            end_all(state, "off", ENDS).await;
        }
    }
}

async fn end_all(state: &State, how: &'static str, grace: Duration) {
    let ends: Vec<_> = state.agents_live().managed.running.lock().unwrap().values().map(|r| r.end.clone()).collect();
    for end in &ends {
        let _ = end.try_send((how, grace));
    }
    // Longer than the grace: then the groups are killed as etd ends.
    let over = futures_closed(ends);
    let _ = tokio::time::timeout(grace + Duration::from_secs(3), over).await;
}

async fn futures_closed(ends: Vec<mpsc::Sender<(&'static str, Duration)>>) {
    for end in ends {
        end.closed().await;
    }
}

/// etd stops: its sessions end in order.
pub async fn stop(state: &State) {
    if !sessions(state).is_empty() {
        info!("managed: ending the sessions");
        end_all(state, "interrupted", ENDS_SOON).await;
    }
}

/// `etd agents managed [on|off]`.
pub async fn cli(paths: &config::Paths, env: &Env, how: Option<&str>) -> anyhow::Result<()> {
    match how {
        None => {}
        Some(on @ ("on" | "off")) => config::write_json(&paths.managed(), &Settings { on: on == "on" })?,
        Some(other) => anyhow::bail!("etd agents managed [on|off], not {other}"),
    }
    let on = config::read_json::<Settings>(&paths.managed())?.unwrap_or_default().on;
    let version = agents::installed_version("pi", env).await;
    println!("managed Pi sessions: {}", if on { "on" } else { "off (etd agents managed on)" });
    match missing(env, version.as_deref()) {
        None => println!("Pi {}: ready", version.unwrap_or_default()),
        Some("not_installed") => println!("Pi is not installed here"),
        Some("agent_version") => println!("Pi {}: its RPC mode is known from {}.{} on", version.unwrap_or_default(), VERSION.0, VERSION.1),
        Some(_) => println!("etd's extension is missing: etd agents setup pi --write"),
    }
    for r in config::read_json::<Vec<Record>>(&paths.managed_sessions())?.unwrap_or_default() {
        println!("  {:<17} {:<12} {}  {}", r.name, r.state, r.session_id, r.cwd.display());
    }
    if on && how.is_some() {
        println!("Your devices can now start a Pi here that has no terminal. Pi in a terminal stays as it is.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_in_the_home_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (home, other) = (dir.path().join("home"), dir.path().join("other"));
        std::fs::create_dir_all(home.join("app")).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, home.join("link")).unwrap();
        std::fs::write(home.join("file"), "x").unwrap();
        let env: Env = [("HOME".to_string(), home.display().to_string())].into();
        let at = |p: &Path| folder(&env, p.to_str());
        assert_eq!(at(&home.join("app")).unwrap(), home.join("app").canonicalize().unwrap());
        for bad in [other.clone(), home.join("link"), home.join("file"), home.join("none"), home.join("app/../../other"), "app".into()] {
            assert_eq!(at(&bad).unwrap_err().code, "bad_folder", "{}", bad.display());
        }
        assert_eq!(folder(&env, None).unwrap_err().code, "bad_folder");
    }

    #[test]
    fn a_pi_that_is_not_known_is_not_started() {
        let home = tempfile::tempdir().unwrap();
        let env: Env = [("HOME".to_string(), home.path().display().to_string())].into();
        assert_eq!(missing(&env, None), Some("not_installed"));
        for old in ["1.11.9", "0.74.2", "2.0.0", ""] {
            assert_eq!(missing(&env, Some(old)), Some("agent_version"), "{old}");
        }
        assert_eq!(missing(&env, Some("1.12.0")), Some("no_extension"));
        pi::setup(Some("--write"), &env).unwrap();
        assert_eq!((missing(&env, Some("1.12.0")), missing(&env, Some("1.20.3-rc"))), (None, None));
    }

    #[test]
    fn the_ones_above_end_at_the_first_process() {
        let parents: HashMap<u32, u32> = [(10, 1), (11, 10), (12, 11), (30, 31), (31, 30)].into();
        assert_eq!([above(12, &parents), above(10, &parents), above(99, &parents)], [vec![12, 11, 10], vec![10], vec![99]]);
        assert_eq!(above(30, &parents).len(), 64);
    }

    /// A shell in a tmux server that a tool of Pi's started has Pi's mark.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_shared_server_and_what_is_in_it_stays() {
        let dir = tempfile::tempdir().unwrap();
        let env: Env = std::env::vars().collect();
        let bash = agents::find("bash", &env).unwrap();
        let mark = random::<8>();
        // Named by its first argument, as `ps` and etd see it.
        let run = |name: &str, script: &str| {
            let mut command = std::process::Command::new(&bash);
            std::os::unix::process::CommandExt::arg0(&mut command, name);
            command.args(["-c", script]).env(MARK, &mark).current_dir(dir.path()).spawn().unwrap()
        };
        let mut server = run("tmux", "sleep 1000 & echo $! > shell; wait");
        let mut tool = run("bash", "sleep 1000; :");
        let written = async {
            while !std::fs::read_to_string(dir.path().join("shell")).is_ok_and(|pid| pid.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), written).await.expect("the shell is there");
        let shell: i32 = std::fs::read_to_string(dir.path().join("shell")).unwrap().trim().parse().unwrap();
        kill(&[], &mark, &env).await;
        tool.wait().unwrap();
        let there = server.try_wait().unwrap().is_none() && processes_there(shell);
        // SAFETY: plain system calls, on what this test started.
        unsafe { libc::kill(shell, libc::SIGKILL) };
        server.wait().unwrap();
        assert!(there, "the server and its shell stay");
    }

    #[cfg(target_os = "linux")]
    fn processes_there(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
    }

    #[test]
    fn the_sessions_folder_is_pis_own_for_that_folder() {
        let env: Env = [("HOME".to_string(), "/home/me".to_string())].into();
        let dir = session_dir(&env, Path::new("/home/me/a:b/app")).unwrap();
        assert_eq!(dir, Path::new("/home/me/.pi/agent/sessions/--home-me-a-b-app--"));
        let own: Env = [("HOME", "/home/me"), ("PI_CODING_AGENT_SESSION_DIR", "/x")].map(|(k, v)| (k.to_string(), v.to_string())).into();
        assert_eq!(session_dir(&own, Path::new("/home/me")), None);
    }
}
