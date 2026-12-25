//! The Logbook (et-ios docs/PLAN-logbook.md): the transcripts of the AI
//! agents in this machine's manymux sessions go to the archive machines of
//! the network (capture.rs); an archive keeps them (store.rs).
//!
//! A machine is an archive after `etd logbook archive on` there
//! (`logbook.json`). The other machines ask each machine with `LogInfo`, at
//! start and every minute. With no archive in the network, nothing is read
//! and nothing is sent.
pub mod ask;
pub mod capture;
pub mod claude;
pub mod overview;
pub mod send;
pub mod serve;
pub mod signals;
pub mod store;
pub mod watcher;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use et_proto::logbook::LogMeta;
use et_proto::{read_frame, write_frame, Request, Response};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, OnceCell};
use tracing::{debug, info, warn};

use crate::config::{self, Paths};
use crate::server::State;
use crate::{mm, network};
use capture::{Archive, Capture, Net, TranscriptStatus};
use store::Store;

/// How often the capture looks for new lines.
const TICK: Duration = Duration::from_secs(2);
/// Ask the machines which are archives every this many ticks (1 minute).
const DISCOVER_EVERY: u32 = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Settings {
    /// This machine keeps the transcripts of the network.
    #[serde(default)]
    pub archive: bool,
    /// An archive makes a report every night (watcher.rs; on unless
    /// `etd logbook schedule off`).
    #[serde(default = "on")]
    pub nightly: bool,
}

fn on() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self { archive: false, nightly: true }
    }
}

pub fn settings(paths: &Paths) -> Settings {
    config::read_json(&paths.logbook_settings())
        .unwrap_or_else(|e| {
            warn!("logbook: {e:#}");
            None
        })
        .unwrap_or_default()
}

pub fn save_settings(paths: &Paths, settings: &Settings) -> anyhow::Result<()> {
    config::write_json(&paths.logbook_settings(), settings)
}

/// This machine's archive, opened at first use, and what the capture last
/// found out about the network's archives.
#[derive(Debug, Default)]
pub struct Local {
    store: OnceCell<Arc<Mutex<Store>>>,
    /// Woken at each append, for `LogRead` followers.
    appended: Arc<Notify>,
    /// The archives' names, and when they were found.
    names: std::sync::Mutex<Option<(Instant, Vec<String>)>>,
    /// Reports (watcher.rs).
    pub(crate) watcher: Arc<watcher::Watcher>,
}

/// `LogArchives` answers from the capture's last look if it is this fresh.
const NAMES_FRESH: Duration = Duration::from_secs(90);

impl Local {
    pub async fn get(&self, paths: &Paths) -> anyhow::Result<Arc<Mutex<Store>>> {
        let dir = paths.logbook();
        self.store.get_or_try_init(|| async move { Ok(Arc::new(Mutex::new(Store::open(&dir)?))) }).await.cloned()
    }

    fn set_names(&self, names: Vec<String>) {
        *self.names.lock().unwrap() = Some((Instant::now(), names));
    }

    fn fresh_names(&self) -> Option<Vec<String>> {
        self.names.lock().unwrap().as_ref().filter(|(when, _)| when.elapsed() < NAMES_FRESH).map(|(_, names)| names.clone())
    }
}

/// `LogInfo` from the member called `asker`.
pub async fn info(paths: &Paths, local: &Local, asker: &str) -> Response {
    if !settings(paths).archive {
        return Response::LogInfo { archive: false, paused: Vec::new() };
    }
    match local.get(paths).await {
        Ok(store) => Response::LogInfo { archive: true, paused: store.lock().await.paused_for(asker) },
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// `LogAppend` from the machine called `from`.
pub async fn append(paths: &Paths, local: &Local, from: &str, session_id: &str, meta: LogMeta, offset: u64, bytes: &[u8]) -> Response {
    if !settings(paths).archive {
        return Response::Error("not a Logbook archive (etd logbook archive on)".into());
    }
    let appended = async { local.get(paths).await?.lock().await.append(from, session_id, meta, offset, bytes, config::now_secs()) };
    match appended.await {
        Ok(offset) => {
            local.appended.notify_waiters();
            Response::LogAck { offset }
        }
        Err(e) => {
            warn!("logbook: {from}/{session_id}: {e:#}");
            Response::Error(format!("{e:#}"))
        }
    }
}

/// The archives of the network now, the sessions this machine's own archive
/// does not record, and the machines that gave no answer, each with the
/// reason: such a machine can still be an archive.
pub async fn archives(paths: &Paths, local: &Local, net: &Net) -> (Vec<Archive>, HashSet<String>, Vec<(String, String)>) {
    let me = net.endpoint.id();
    let mut found = Vec::new();
    let mut here_paused = HashSet::new();
    let mut silent = Vec::new();
    if settings(paths).archive {
        match local.get(paths).await {
            Ok(store) => {
                here_paused = store.lock().await.paused_for(&net.me).into_iter().collect();
                found.push(Archive::Here { store, appended: local.appended.clone() });
            }
            Err(e) => warn!("logbook: this machine's archive: {e:#}"),
        }
    }
    let Ok(Some(signed)) = network::load(paths) else {
        return (found, here_paused, silent);
    };
    let mut asks = tokio::task::JoinSet::new();
    // Transcripts never go to an archive on the other side (plans/003, D5).
    for m in signed.network.same_side_machines(me) {
        let (id, name, net) = (m.id, m.name.to_string(), net.clone());
        asks.spawn(async move {
            let at = std::time::Instant::now();
            let asked = async {
                let conn = net.connections.to(&net.endpoint, id).await?;
                let (mut send, mut recv) = conn.open_bi().await?;
                write_frame(&mut send, &Request::LogInfo).await?;
                send.finish()?;
                read_frame::<Response>(&mut recv).await?.context("no answer")
            };
            match tokio::time::timeout(Duration::from_secs(10), asked).await {
                Ok(Ok(Response::LogInfo { archive: true, paused })) => {
                    Ok(Some(Archive::There { id, name, paused: paused.into_iter().collect(), asked: at }))
                }
                // An archive that cannot open its store (`info`).
                Ok(Ok(Response::Error(e))) => Err((name, e)),
                Ok(Ok(_)) => Ok(None),
                Ok(Err(e)) => Err((name, format!("{e:#}"))),
                Err(_) => Err((name, "timed out".to_string())),
            }
        });
    }
    for asked in asks.join_all().await {
        match asked {
            Ok(archive) => found.extend(archive),
            Err(no_answer) => silent.push(no_answer),
        }
    }
    (found, here_paused, silent)
}

/// The archives to show, and to find the Board by: those that answered, and
/// those known before that gave no answer now. One that says it is no
/// archive is gone, and so is one that left the network (nobody asks it).
fn keep_silent(mut answered: Vec<String>, silent: &[String], before: &[String]) -> Vec<String> {
    for name in before {
        if silent.contains(name) && !answered.contains(name) {
            answered.push(name.clone());
        }
    }
    answered
}

/// What `etd logbook` shows (`logbook-status.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub archives: Vec<String>,
    pub transcripts: Vec<TranscriptStatus>,
    /// Why nothing is sent, if so.
    pub note: Option<String>,
    pub updated: u64,
}

/// The capture, until etd stops.
pub async fn run(state: Arc<State>) {
    // On an archive: the nightly report (watcher.rs).
    tokio::spawn(watcher::nightly(state.clone()));
    let Some(claude) = claude::Claude::from_env(state.env()) else {
        info!("logbook: no home directory; no capture");
        return;
    };
    let mut capture = Capture::new(vec![Box::new(claude)], state.env().clone()).remember_in(state.paths().logbook_rekeyed());
    let (mut archives, mut here_paused) = (Vec::new(), HashSet::new());
    // From the last run: a restart while the archive is slow keeps the Board.
    let mut names = config::read_json::<Status>(&state.paths().logbook_status()).ok().flatten().unwrap_or_default().archives;
    let mut ticks = 0u32;
    loop {
        let me =
            network::load(state.paths()).ok().flatten().and_then(|s| s.network.member(&state.endpoint().id()).map(|m| m.name.to_string()));
        let mut status = Status { updated: config::now_secs(), ..Default::default() };
        match me {
            None => status.note = Some("this machine is not in a network".into()),
            Some(me) => {
                let net = Net { endpoint: state.endpoint().clone(), connections: state.connections().clone(), me };
                if ticks.is_multiple_of(DISCOVER_EVERY) {
                    let no_answer;
                    (archives, here_paused, no_answer) = self::archives(state.paths(), state.logbook(), &net).await;
                    let mut silent = Vec::new();
                    for (name, why) in no_answer {
                        // Laptops are asleep most of the time: only an archive is news.
                        if names.contains(&name) {
                            info!("logbook: no answer from {name}: {why}");
                        } else {
                            debug!("logbook: no answer from {name}: {why}");
                        }
                        silent.push(name);
                    }
                    let answered = archives.iter().map(|a| a.name(&net.me).to_string()).collect();
                    let now = keep_silent(answered, &silent, &names);
                    if now != names {
                        info!("logbook: archives: {}", if now.is_empty() { "none".into() } else { now.join(", ") });
                        names = now;
                    }
                    state.logbook().set_names(names.clone());
                }
                ticks = ticks.wrapping_add(1);
                status.archives = names.clone();
                if archives.is_empty() {
                    status.note = Some(if names.is_empty() {
                        "no archive in the network (etd logbook archive on)".into()
                    } else {
                        format!("no answer from {}; sending waits", names.join(", "))
                    });
                } else {
                    match mm::sessions(state.env()).await {
                        Ok(sessions) => status.transcripts = capture.tick(&sessions, &archives, &net, &here_paused).await,
                        Err(e) => status.note = Some(format!("{e:#}")),
                    }
                }
            }
        }
        if let Err(e) = config::write_status_json(&state.paths().logbook_status(), &status) {
            warn!("logbook status: {e:#}");
        }
        tokio::time::sleep(TICK).await;
    }
}

#[cfg(test)]
mod tests {
    use super::keep_silent;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_known_archive_that_gives_no_answer_stays() {
        assert_eq!(keep_silent(names(&[]), &names(&["trigkey"]), &names(&["trigkey"])), ["trigkey"]);
    }

    #[test]
    fn a_known_archive_that_says_it_is_none_is_gone() {
        assert!(keep_silent(names(&[]), &names(&["air"]), &names(&["trigkey"])).is_empty());
    }

    #[test]
    fn a_silent_machine_not_known_as_an_archive_is_not_added() {
        assert_eq!(keep_silent(names(&["trigkey"]), &names(&["air"]), &names(&["trigkey"])), ["trigkey"]);
    }

    #[test]
    fn a_known_archive_that_answers_is_there_once() {
        assert_eq!(keep_silent(names(&["trigkey"]), &names(&[]), &names(&["trigkey"])), ["trigkey"]);
    }
}
