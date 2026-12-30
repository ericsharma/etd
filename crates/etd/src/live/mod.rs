//! Live sessions (etd 006, docs/PROTOCOL.md "Live sessions"): what an agent
//! in a manymux session does now, for the owner's app, and the app's
//! commands to it. The wire's types are `et_proto::live`.
//!
//! - channel.rs: the agent's side. Pi's extension connects to a socket that
//!   only this user reaches, and etd looks who it is each time.
//! - session.rs: the state of one session instance, its events and commands.
//! - text.rs: what of a reply that is still being written can be shown.
//! - serve.rs: the three requests of the members.
//!
//! - managed.rs: sessions that etd starts itself, with no terminal (etd 007),
//!   and rpc.rs: what Pi says and is told there.
//!
//! What an agent says is in memory: none of it is written to a file, and nothing
//! goes to the Logbook, which reads the agent's own transcript.
//!
//! A change here can break the Mac, or a race: before the push, run
//! `scripts/check.sh macos-check` on a Mac and `scripts/stress.sh`
//! (docs/DEVELOPMENT.md). macos.yml runs both after it.
mod channel;
mod managed;
mod rpc;
mod serve;
mod session;
mod text;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use et_proto::live::{LiveInfo, ManagedInfo, VERSIONS};
use iroh::EndpointId;
use tokio::sync::Notify;
use tracing::{debug, info};

use crate::logbook::{self, capture, processes};
use crate::mm;
use crate::server::State;
pub use managed::cli as managed_cli;
pub(crate) use managed::sessions as managed_sessions;
pub use managed::stop as stop_managed;
pub(crate) use serve::{command, follow, snapshot, start};
use session::{Asker, Hello, Session, Told};

/// The text and the progress of tools go out this often at most.
const COALESCE: Duration = Duration::from_millis(100);
/// What is too late is looked for this often.
const LOOK: Duration = Duration::from_millis(500);
/// Which manymux session each agent is in, and whether it is recorded.
const PLACES: Duration = Duration::from_secs(2);
/// A process that runs and stays silent for so long: over.
const SILENT: Duration = Duration::from_secs(600);

/// The live sessions of this machine, by instance id.
#[derive(Debug, Default)]
pub struct Registry {
    all: Mutex<BTreeMap<String, Entry>>,
    /// Open `LiveFollow` streams of each member.
    follows: Mutex<HashMap<EndpointId, usize>>,
    /// An agent said something.
    heard: Notify,
    managed: managed::Managed,
}

#[derive(Debug)]
struct Entry {
    session: Arc<Session>,
    /// The leader's pid of its manymux session: a rename keeps it.
    leader: u32,
    /// Its conversation had a file when it connected: the capture has to
    /// look at it before anything of it is shown.
    had_file: bool,
    detached: Option<Instant>,
    /// Its place is its own name, not a manymux session.
    managed: bool,
}

/// A process that connects, as channel.rs found it to be.
#[derive(Debug)]
struct Process {
    agent: &'static str,
    pid: u32,
    started: u64,
    leader: u32,
    had_file: bool,
    managed: bool,
}

/// While an agent is connected.
#[derive(Debug)]
struct Attached {
    state: Arc<State>,
    session: Arc<Session>,
    generation: u64,
}

impl Attached {
    fn heard(&self, heard: session::Heard, redact: bool) {
        self.session.heard(self.generation, heard, redact);
        self.state.agents_live().heard.notify_one();
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.session.detach(self.generation);
        debug!("live: {} {} disconnected", self.session.agent, self.session.pid);
    }
}

impl Registry {
    /// The instance of `process`: the one that it had, or a new one.
    fn attach(
        state: &Arc<State>,
        process: Process,
        hello: Hello,
        link: tokio::sync::mpsc::Sender<Told>,
    ) -> Result<Attached, getrandom::Error> {
        let mut all = state.agents_live().all.lock().unwrap();
        let same = |entry: &&mut Entry| {
            let s = &entry.session;
            !s.is_over() && (s.agent, s.pid) == (process.agent, process.pid) && s.started.abs_diff(process.started) <= channel::SLACK
        };
        let session = match all.values_mut().find(same) {
            Some(entry) => {
                (entry.leader, entry.had_file, entry.detached) = (process.leader, process.had_file, None);
                entry.session.clone()
            }
            None => {
                let mut id = [0u8; 16];
                getrandom::fill(&mut id)?;
                let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
                let session = Arc::new(Session::new(id.clone(), process.agent, process.pid, process.started));
                let entry = Entry {
                    session: session.clone(),
                    leader: process.leader,
                    had_file: process.had_file,
                    detached: None,
                    managed: process.managed,
                };
                all.insert(id, entry);
                session
            }
        };
        let place = hello.managed.as_ref().unwrap_or(&hello.mm_session);
        info!("live: {} {} in {place}: connected", process.agent, process.pid);
        let generation = session.attach(hello, link);
        state.agents_live().heard.notify_one();
        Ok(Attached { state: state.clone(), session, generation })
    }

    fn get(&self, instance: &str) -> Option<Arc<Session>> {
        self.all.lock().unwrap().get(instance).map(|entry| entry.session.clone())
    }

    fn sessions(&self) -> Vec<Arc<Session>> {
        self.all.lock().unwrap().values().map(|entry| entry.session.clone()).collect()
    }

    /// `AgentsInfo::live` for an asker.
    fn info(&self, device: bool, managed: ManagedInfo) -> LiveInfo {
        LiveInfo {
            versions: VERSIONS.to_vec(),
            managed: Some(managed),
            sessions: self.sessions().iter().filter(|s| !s.is_over()).map(|s| s.info(device)).collect(),
        }
    }

    /// Ends what is gone: a process that quit, or one that is silent.
    fn end_gone(&self) {
        self.all.lock().unwrap().retain(|_, entry| {
            let (session, generation) = (&entry.session, entry.session.generation());
            if !session.is_detached() {
                return true;
            }
            let since = *entry.detached.get_or_insert_with(Instant::now);
            let runs = processes::is(session.pid, session.agent);
            if runs && since.elapsed() < SILENT {
                return true;
            }
            session.end(generation);
            info!("live: {} {} ended", session.agent, session.pid);
            false
        });
    }
}

/// `AgentsInfo::live` for an asker. `pi`: the version that is installed.
pub(crate) fn info(state: &State, device: bool, pi: Option<&str>) -> LiveInfo {
    state.agents_live().info(device, managed::info(state, device, pi))
}

/// The live sessions, until etd stops.
pub async fn run(state: Arc<State>) {
    tokio::join!(channel::listen(&state), progress(&state), places(&state), managed::watch(&state));
}

/// What the agents said goes out, and what is too late ends.
async fn progress(state: &Arc<State>) {
    let live = state.agents_live();
    let mut sessions = live.sessions();
    loop {
        tokio::select! {
            _ = live.heard.notified() => tokio::time::sleep(COALESCE).await,
            _ = tokio::time::sleep(LOOK), if !sessions.is_empty() => {}
        }
        sessions = live.sessions();
        let redact = logbook::settings(state.paths()).redacts();
        for session in &sessions {
            session.tick(Instant::now(), redact);
        }
        live.end_gone();
    }
}

/// Follows the agents' manymux sessions, and what the owner lets be recorded.
async fn places(state: &Arc<State>) {
    loop {
        tokio::time::sleep(PLACES).await;
        let live = state.agents_live();
        if live.all.lock().unwrap().is_empty() {
            continue;
        }
        // With no word of manymux, all stays as it was.
        let sessions = mm::sessions(state.env()).await.ok();
        for entry in live.all.lock().unwrap().values() {
            if entry.managed {
                let (name, conversation) = entry.session.place();
                entry.session.moved("", state.logbook().shows(&name, &conversation, entry.had_file));
                continue;
            }
            let Some(sessions) = &sessions else { continue };
            let name = sessions.iter().find(|(_, leader)| *leader == entry.leader).map_or("", |(name, _)| name);
            let (_, conversation) = entry.session.place();
            let open = !name.is_empty() && state.logbook().shows(name, &conversation, entry.had_file);
            entry.session.moved(name, open);
        }
    }
}

/// The manymux session that `pid` runs in: its leader's pid, and its name.
async fn place(state: &State, pid: u32) -> anyhow::Result<Option<(u32, String)>> {
    let leaders: HashMap<u32, String> = mm::sessions(state.env()).await?.into_iter().map(|(name, pid)| (pid, name)).collect();
    let parents = capture::parents(state.env()).await?;
    Ok(capture::owner(pid, &leaders, &parents).map(|leader| (leader, leaders[&leader].clone())))
}
