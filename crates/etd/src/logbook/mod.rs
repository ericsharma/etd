//! The Logbook (et-ios docs/PLAN-logbook.md): the transcripts of the AI
//! agents in this machine's manymux sessions go to the archive machines of
//! the network (capture.rs); an archive keeps them (store.rs).
//!
//! A machine is an archive after `etd logbook archive on` there
//! (`logbook.json`). The other machines ask each machine with `LogInfo`, at
//! start and every minute. With no archive in the network, nothing is read
//! and nothing is sent.
mod antigravity;
pub mod ask;
pub mod capture;
pub mod claude;
mod codex;
#[cfg(test)]
mod formats;
mod gemini;
mod grok;
pub(crate) mod jsonl;
pub(crate) mod model;
pub mod options;
pub mod overview;
mod page;
pub mod pi;
pub(crate) mod pi_writer;
pub(crate) mod processes;
pub mod reader;
pub(crate) mod results;
pub(crate) mod run;
pub mod search;
pub mod send;
pub mod serve;
pub mod signals;
mod sqlite;
pub mod store;
pub mod usage;
pub mod watcher;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context};
use et_proto::logbook::LogMeta;
use et_proto::{read_frame, write_frame, Request, Response};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, OnceCell};
use tracing::{debug, info, warn};

use crate::config::{self, Paths};
use crate::server::State;
use crate::{mm, network};
use capture::{Archive, Capture, Net, TranscriptStatus};
pub use options::{save_settings, settings, Redact, Settings};
pub use store::Keep;
use store::{Entry, Store};

/// How often the capture looks for new lines.
const TICK: Duration = Duration::from_secs(2);
/// Ask the machines which are archives every this many ticks (1 minute).
const DISCOVER_EVERY: u32 = 30;

/// An error unless this machine is an archive.
pub fn on_an_archive(paths: &Paths) -> anyhow::Result<()> {
    ensure!(settings(paths).archive, "not a Logbook archive (etd logbook archive on)");
    Ok(())
}

/// An answer as JSON, or why there is none.
pub(crate) fn answer(made: anyhow::Result<impl Serialize>, put: impl FnOnce(String) -> Response) -> Response {
    match made.and_then(|made| Ok(serde_json::to_string(&made)?)) {
        Ok(json) => put(json),
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// The archive's transcripts that changed at or after `since`, with their
/// files.
pub(crate) async fn transcripts(state: &State, since: u64) -> anyhow::Result<Vec<(Entry, PathBuf)>> {
    let store = state.logbook().get(state.paths()).await?;
    let store = store.lock().await;
    let entries = store.entries().filter(|e| e.changed.max(e.last) >= since);
    Ok(entries.map(|e| (e.clone(), store.path(&e.machine, &e.session_id))).collect())
}

/// Forgets in the cache `file` (transcript key → what was found in it) the
/// transcripts that are not in `keys`: how many.
fn forget<T: Serialize + serde::de::DeserializeOwned>(file: &Path, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
    if !file.exists() {
        return Ok(0);
    }
    let _file = config::FileLock::take(file)?;
    let mut all: BTreeMap<String, T> = config::read_json(file)?.unwrap_or_default();
    let before = all.len();
    all.retain(|key, _| keys.contains(key));
    if all.len() < before {
        config::write_json(file, &all)?;
    }
    Ok(before - all.len())
}

/// Removes from this machine's archive what is past its settings
/// (retention.rs): transcripts, what was found in them, and old reports.
pub(crate) async fn clean(paths: &Paths, local: &Local, now: u64) -> anyhow::Result<()> {
    let settings = settings(paths);
    if !settings.archive {
        return Ok(());
    }
    let (store, logbook, search, usage) = (local.get(paths).await?, paths.logbook(), local.search.clone(), local.usage.clone());
    tokio::task::spawn_blocking(move || {
        let (pruned, bytes, keys) = {
            let mut store = store.blocking_lock();
            let (pruned, bytes) = store.prune(settings.keep, now)?;
            (pruned, bytes, store.keys())
        };
        if pruned > 0 {
            info!("logbook: removed {pruned} transcript(s), {} (etd logbook keep)", et_proto::files::mb(bytes));
        }
        let forgot = [
            ("overview", overview::forget(&logbook, &keys)),
            ("signals", signals::forget(&logbook, &keys)),
            ("search index", search.forget(&logbook, &keys)),
            ("tokens", usage.forget(&logbook, &keys)),
            ("digests and reports", watcher::clean(&logbook, &keys)),
            ("meta runs", crate::meta::clean(&logbook)),
        ];
        for (what, forgot) in forgot {
            match forgot {
                Ok(0) => {}
                Ok(n) => debug!("logbook: cleaned up {n} of the {what}"),
                Err(e) => warn!("logbook: clean up the {what}: {e:#}"),
            }
        }
        Ok(())
    })
    .await?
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
    /// None: the capture has not asked the archives yet, or one gives no
    /// answer.
    recorded: std::sync::Mutex<Option<Recorded>>,
    /// Reports (watcher/).
    pub(crate) watcher: Arc<watcher::Watcher>,
    search: search::Search,
    usage: usage::Usage,
}

/// What the owner lets be recorded, as the capture last found it.
#[derive(Debug, Default)]
struct Recorded {
    /// No archive: nothing is recorded, and nobody said "do not record".
    archives: bool,
    /// This machine's manymux sessions that an archive does not record.
    not: HashSet<String>,
    /// Each transcript that the capture follows: whether it is recorded.
    transcripts: HashMap<String, bool>,
    /// `Capture::withheld`.
    withheld: HashSet<String>,
}

/// `LogArchives` answers from the capture's last look if it is this fresh.
const NAMES_FRESH: Duration = Duration::from_secs(90);

impl Local {
    pub async fn get(&self, paths: &Paths) -> anyhow::Result<Arc<Mutex<Store>>> {
        let dir = paths.logbook();
        self.store
            .get_or_try_init(|| async move { Ok(Arc::new(Mutex::new(Store::open(&dir)?.with_settings(paths.clone())))) })
            .await
            .cloned()
    }

    /// Whether what `mm_session` shows may go to the owner's app as it comes
    /// (live/): not if one archive does not record it, and not while that is
    /// not known. `had_file`: the conversation is an earlier one, so the
    /// capture has to say first if it was not recorded in another session.
    pub(crate) fn shows(&self, mm_session: &str, session_id: &str, had_file: bool) -> bool {
        let recorded = self.recorded.lock().unwrap();
        let Some(recorded) = recorded.as_ref() else { return false };
        if !recorded.archives {
            return true;
        }
        !recorded.not.contains(mm_session) && recorded.transcripts.get(session_id).copied().unwrap_or(!had_file)
    }

    /// Whether what `mm_session` changed in its folder may go to the owner's
    /// app (folder.rs): the files say nothing of which conversation wrote
    /// them, so not if any that ran in it is not recorded.
    pub(crate) fn shows_folder(&self, mm_session: &str) -> bool {
        self.shows(mm_session, "", false)
            && !self.recorded.lock().unwrap().as_ref().is_some_and(|recorded| recorded.withheld.contains(mm_session))
    }

    fn set_recorded(&self, recorded: Option<Recorded>) {
        *self.recorded.lock().unwrap() = recorded;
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
    let appended = async {
        on_an_archive(paths)?;
        local.get(paths).await?.lock().await.append(from, session_id, meta, offset, bytes, config::now_secs())
    };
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

/// `LogLeaf` from `from`.
pub async fn leaf(paths: &Paths, local: &Local, from: &str, session_id: &str, leaf: Option<String>) -> Response {
    let set = async {
        on_an_archive(paths)?;
        local.get(paths).await?.lock().await.set_leaf(from, session_id, leaf, config::now_secs())
    };
    match set.await {
        Ok(()) => Response::Pong,
        Err(e) => {
            warn!("logbook: {from}/{session_id}: {e:#}");
            Response::Error(format!("{e:#}"))
        }
    }
}

/// The archives of the network now, and the machines that gave no answer,
/// each with the reason: such a machine can still be an archive.
pub async fn archives(paths: &Paths, local: &Local, net: &Net) -> (Vec<Archive>, Vec<(String, String)>) {
    let me = net.endpoint.id();
    let mut found = Vec::new();
    let mut silent = Vec::new();
    if settings(paths).archive {
        match local.get(paths).await {
            Ok(store) => found.push(Archive::Here { store, appended: local.appended.clone() }),
            Err(e) => warn!("logbook: this machine's archive: {e:#}"),
        }
    }
    let Ok(Some(signed)) = network::load(paths) else {
        return (found, silent);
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
    (found, silent)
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
    // On an archive: the nightly report (watcher/nightly.rs).
    tokio::spawn(watcher::nightly(state.clone()));
    let readers = reader::all(state.env());
    if readers.is_empty() {
        info!("logbook: no home directory; no capture");
        return;
    }
    let mut capture = Capture::new(readers, state.env().clone())
        .remember_in(state.paths().logbook_rekeyed(), state.paths().logbook_names())
        .leave_out(&state.paths().logbook());
    let mut archives = Vec::new();
    // From the last run: a restart while the archive is slow keeps the Board.
    let mut names = config::read_json::<Status>(&state.paths().logbook_status()).ok().flatten().unwrap_or_default().archives;
    let mut ticks = 0u32;
    loop {
        let me =
            network::load(state.paths()).ok().flatten().and_then(|s| s.network.member(&state.endpoint().id()).map(|m| m.name.to_string()));
        let mut status = Status { updated: config::now_secs(), ..Default::default() };
        match me {
            None => {
                status.note = Some("this machine is not in a network".into());
                state.logbook().set_recorded(None);
            }
            Some(me) => {
                let net = Net { endpoint: state.endpoint().clone(), connections: state.connections().clone(), me };
                if ticks.is_multiple_of(DISCOVER_EVERY) {
                    let no_answer;
                    (archives, no_answer) = self::archives(state.paths(), state.logbook(), &net).await;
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
                // One that is silent can have its own "do not record".
                let all = names.iter().all(|name| archives.iter().any(|a| a.name(&net.me) == name));
                if archives.is_empty() {
                    state.logbook().set_recorded(all.then(Recorded::default));
                    status.note = Some(if names.is_empty() {
                        "no archive in the network (etd logbook archive on)".into()
                    } else {
                        format!("no answer from {}; sending waits", names.join(", "))
                    });
                } else {
                    match mm::sessions(state.env()).await {
                        Ok(mut sessions) => {
                            // etd's own, which have no terminal (live/managed.rs).
                            sessions.extend(crate::live::managed_sessions(&state));
                            status.transcripts = capture.tick(&sessions, &archives, &net).await;
                            let transcripts = status.transcripts.iter().map(|t| (t.session_id.clone(), !t.paused)).collect();
                            let not = capture::not_recorded(&archives, &net.me).await;
                            state.logbook().set_recorded(all.then_some(Recorded {
                                archives: true,
                                not,
                                transcripts,
                                withheld: capture.withheld().clone(),
                            }));
                        }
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
    use super::{keep_silent, Local, Recorded};

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// Board #479: conversation c1 of the paused session `secret` goes on in
    /// `work`: neither its text nor what it changed leaves this machine.
    #[test]
    fn a_session_with_a_conversation_that_is_not_recorded_shows_no_folder() {
        let local = Local::default();
        assert!(!local.shows_folder("work"), "not known yet");
        local.set_recorded(Some(Recorded {
            archives: true,
            not: ["secret".to_string()].into(),
            transcripts: [("c1".to_string(), false)].into(),
            withheld: ["work".to_string()].into(),
        }));
        assert!(!local.shows("work", "c1", true));
        assert_eq!(["secret", "work", "other"].map(|s| local.shows_folder(s)), [false, false, true]);
        local.set_recorded(Some(Recorded::default()));
        assert!(local.shows_folder("work"), "no archive: nothing is recorded");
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
