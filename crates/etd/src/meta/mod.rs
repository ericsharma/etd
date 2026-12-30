//! The meta agent (et-ios docs/PLAN-logbook-v2.md §4.3, package A4): on the
//! archive, a headless agent with no tools reads the friction signals (with
//! the turns around them), the digests and every machine's agent
//! instruction files (prompt.rs), and proposes changes to those files. etd
//! checks each proposal and turns it into the new content for each machine
//! (settle.rs; fresh.rs: against the files as they are later); the owner
//! decides each one (`MetaDecision`, decisions.rs) and the app writes it
//! (`ConfigWrite`) or sends it to an agent (`LogSend` of a `Finding` or a `Proposal`).
//! followup.rs counts what it changed.
//!
//! Files in `logbook/meta/`: `runs/<id>.json` (`id` = the time), and
//! `decisions.json` (the owner's answers; a rejected finding is not
//! proposed again).
mod cli;
mod decisions;
mod followup;
mod fresh;
mod prompt;
mod schedule;
mod settle;
mod types;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::{write_frame, Response};
use iroh::endpoint::SendStream;
use tokio::sync::watch;
use tracing::info;

use crate::agentcfg::{self, Snapshot};
use crate::config;
use crate::logbook::model::Model;
use crate::logbook::results::{Results, KEPT};
use crate::logbook::run::{self, going_on, join_or_start, Progress, Run};
use crate::logbook::signals::{self, Signal};
use crate::logbook::store::Entry;
use crate::logbook::{self, on_an_archive};
use crate::server::State;

pub use cli::{cli, finding, schedule_cli};
use decisions::decisions;
pub use decisions::{decision, Decision};
pub use followup::followup;
use followup::with_followup;
pub use fresh::{fresh, pending_machines};
use prompt::{contexts, prompt, wanted};
use settle::settle;
pub use types::{Evidence, Finding, Followup, MetaRun, Proposal, Target, Undo};

/// Transcripts with lines in this window are read.
const WINDOW: u64 = 30 * 24 * 3600;
const RUN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Time limit for each machine when the app reads the last run.
const FRESH_LIMIT: Duration = Duration::from_secs(5);

/// The answer before the first run.
const NO_RUN: &str = r#"{"id":null,"taken":0,"findings":[],"drift":[],"followup":[],"dropped":[]}"#;

fn dir(logbook: &Path) -> PathBuf {
    logbook.join("meta")
}

fn runs(logbook: &Path) -> Results {
    Results { dir: dir(logbook).join("runs"), what: "meta run" }
}

/// The newest run.
pub fn latest(logbook: &Path) -> anyhow::Result<Option<MetaRun>> {
    runs(logbook).latest()
}

fn load(logbook: &Path, id: &str) -> anyhow::Result<MetaRun> {
    runs(logbook).load(id)
}

/// Removes old runs, but none with a finding that was applied (`followup`
/// says what became of it): how many.
pub(crate) fn clean(logbook: &Path) -> anyhow::Result<usize> {
    let decided = decisions(logbook)?;
    let applied = decided.iter().filter(|d| d.decision == "applied");
    let used: BTreeSet<u64> = applied.filter_map(|d| followup::run_of(logbook, d.run.as_deref(), &d.finding)).collect();
    runs(logbook).prune(KEPT, &used)
}

/// The digests' text, by key (the watcher's stage 1).
fn digests(logbook: &Path) -> BTreeMap<String, String> {
    let all: BTreeMap<String, serde_json::Value> =
        config::read_json(&logbook.join("watcher").join("digests.json")).ok().flatten().unwrap_or_default();
    all.into_iter().filter_map(|(k, v)| Some((k, v.get("text")?.as_str()?.to_string()))).collect()
}

/// One run: signals, the machines' files, the model, the checks.
pub async fn build(
    logbook: &Path,
    model: &Model,
    entries: Vec<(Entry, PathBuf)>,
    snapshots: Vec<Snapshot>,
    progress: Progress<'_>,
) -> anyhow::Result<MetaRun> {
    // One run at a time, the daemon's (the app, the nightly timer) or a
    // CLI's: two would pay the model twice and race for the run's id.
    let Some(_running) = config::FileLock::try_take(&runs(logbook).dir.join("run"))? else {
        bail!("a meta run is going on already; try again when it is done");
    };
    let now = config::now_secs();
    std::fs::create_dir_all(&model.dir).with_context(|| format!("make {}", model.dir.display()))?;
    progress("Signals", 0, 1);
    let entries: Vec<(Entry, PathBuf)> = entries.into_iter().filter(|(e, _)| now.saturating_sub(e.last) <= WINDOW).collect();
    let (logbook_dir, scan_entries) = (logbook.to_path_buf(), entries.clone());
    let found = tokio::task::spawn_blocking(move || signals::scan(&logbook_dir, &scan_entries)).await??;
    let mut all: Vec<Signal> = found.into_values().flatten().collect();
    all.sort_by_key(|s| s.time);
    if all.is_empty() {
        bail!("no signals in the last {} days: nothing to learn from", WINDOW / 86_400);
    }
    let wanted = wanted(&all);
    let contexts = tokio::task::spawn_blocking(move || contexts(&entries, &wanted)).await?;
    progress("Signals", 1, 1);
    let decided = decisions(logbook)?;
    let prompt = prompt(&model.quote()?, &all, &contexts, &digests(logbook), &snapshots, &decided, now);
    progress("Findings", 0, 1);
    info!("meta: asking the model ({} signals, {} characters)", all.len(), prompt.len());
    let answer = model.ask_json(&prompt, RUN_TIMEOUT, "findings").await?;
    let decided = decisions(logbook)?;
    let taken = runs(logbook).time()?;
    let mut run = settle(answer, &all, &snapshots, &decided, taken.to_string(), taken);
    run.followup = followup(logbook, &decided, &all, config::now_secs());
    runs(logbook).save(&run.id, &run)?;
    progress("Findings", 1, 1);
    info!("meta: run {}: {} finding(s), {} left out", run.id, run.findings.len(), run.dropped.len());
    Ok(run)
}

/// The running run of each archive (by its logbook folder): a second
/// Refresh joins it.
fn running() -> &'static Mutex<HashMap<PathBuf, Option<watch::Receiver<Run>>>> {
    static RUNNING: OnceLock<Mutex<HashMap<PathBuf, Option<watch::Receiver<Run>>>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

async fn start(state: &State) -> anyhow::Result<watch::Receiver<Run>> {
    let logbook = state.paths().logbook();
    if let Some(run) = running().lock().unwrap().get(&logbook).and_then(|run| going_on(run.as_ref())) {
        return Ok(run);
    }
    let entries = logbook::transcripts(state, 0).await?;
    let (endpoint, paths, connections) = (state.endpoint().clone(), state.paths().clone(), state.connections().clone());
    let model = Model::new(state.env(), &dir(&logbook).join("model"), &logbook::settings(state.paths()));
    let mut all = running().lock().unwrap();
    // Another Refresh may have started one meanwhile: then that one.
    Ok(join_or_start(all.entry(logbook.clone()).or_default(), ("Machines", 1), |runner| async move {
        info!("meta: run started");
        let progress = |stage: &str, done: u32, total: u32| runner.working(stage, done, total);
        let snapshots = agentcfg::everywhere(&endpoint, &paths, &connections).await;
        progress("Machines", 1, 1);
        let made = build(&logbook, &model, entries, snapshots, &progress).await;
        runner.done("meta", made);
    }))
}

/// `Meta { refresh }`: the last findings, or a new run with
/// `ReportProgress` frames on the way, then `Meta { json }`.
pub async fn serve(state: &State, refresh: bool, mut send: SendStream) -> anyhow::Result<()> {
    let logbook = state.paths().logbook();
    let reply = if let Err(e) = on_an_archive(state.paths()) {
        Response::Error(format!("{e:#}"))
    } else if !refresh {
        match latest(&logbook) {
            Ok(Some(run)) => {
                let entries = logbook::transcripts(state, 0).await?;
                // Against the files as they are now (the app reads this
                // every minute and writes what is still to write).
                let pending = pending_machines(&run);
                let snapshots = if pending.is_empty() {
                    Vec::new()
                } else {
                    agentcfg::everywhere_of(state.endpoint(), state.paths(), state.connections(), Some(&pending), FRESH_LIMIT).await
                };
                let run = decisions(&logbook).map(|decided| fresh(run, &snapshots, &decided));
                match async { with_followup(&logbook, entries, run?).await }.await {
                    Ok(run) => Response::Meta { json: serde_json::to_string(&run)? },
                    Err(e) => Response::Error(format!("{e:#}")),
                }
            }
            Ok(None) => Response::Meta { json: NO_RUN.into() },
            Err(e) => Response::Error(format!("{e:#}")),
        }
    } else {
        match start(state).await {
            Err(e) => Response::Error(format!("{e:#}")),
            Ok(run) => match run::follow(run, &mut send, |json| Response::Meta { json }).await {
                Some(reply) => reply,
                None => return Ok(()),
            },
        }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests;
