//! The Logbook's watcher (PLAN-logbook §4.4): on demand, a headless agent
//! (Claude Code, or another: model.rs) reads the archive and writes the network's progress report.
//!
//! Two stages, so a refresh costs only what changed:
//! 1. A digest per transcript that grew since its last digest: the last
//!    digest and the new exchanges in, a short summary out (`digests.json`;
//!    digest.rs).
//! 2. The report: all digests, the hard facts of each session (machine,
//!    repo, branch …) and the owner's grouping choices (`projects.json`;
//!    grouping.rs) in, the sessions grouped by goal out (`reports/<id>.json`;
//!    report.rs).
//!
//! It runs with no tools (model.rs), in `logbook/watcher/`, outside
//! manymux, so the capture never records it. `ETD_WATCHER_COMMAND` replaces
//! the `claude` program.
mod digest;
mod grouping;
mod nightly;
mod report;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::logbook::NO_REPORT;
use et_proto::{write_frame, Response};
use iroh::endpoint::SendStream;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::info;

use super::model::Model;
use super::results::{Results, KEPT};
use super::run::{self, going_on, join_or_start, Progress, Run};
use super::store::{Entry, Store};
use super::{on_an_archive, settings};
use crate::config::{self, Paths};
use crate::server::State;
use crate::tmux::Env;

use digest::digests;
use grouping::{choices_path, lock_choices};
pub use grouping::{grouping, Choices, Decided};
pub use nightly::{nightly, schedule_cli};
pub use report::section;
use report::{report_prompt, settle};

/// Transcripts with lines in this time go into a report.
const WINDOW: u64 = 7 * 24 * 3600;

const REPORT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// A report (et-ios `LogbookReport`): §4.4 plus `id` and `taken`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    pub id: String,
    /// Unix seconds.
    pub taken: u64,
    #[serde(default)]
    pub projects: Vec<Project>,
    /// Keys (`machine/session id`) in no project.
    #[serde(default)]
    pub unassigned: Vec<String>,
    #[serde(default)]
    pub proposals: Vec<Proposal>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub goal: String,
    /// `active`, `blocked` or `done`.
    pub status: String,
    pub sessions: Vec<Member>,
    pub progress: String,
    pub next: Vec<String>,
    /// What works now, 2 to 5 short lines (A6).
    pub done: Vec<String>,
    /// Where things stand, 1 or 2 sentences (A6).
    pub now: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Member {
    pub key: String,
    pub role: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Proposal {
    /// `merge`, `split`, `move` or `rename`.
    pub kind: String,
    pub detail: String,
    pub why: String,
}

/// The archive's watcher: at most one report runs; a second Refresh joins it.
#[derive(Debug, Default)]
pub struct Watcher {
    running: std::sync::Mutex<Option<watch::Receiver<Run>>>,
}

fn dir(logbook: &Path) -> PathBuf {
    logbook.join("watcher")
}

fn reports(logbook: &Path) -> Results {
    Results { dir: dir(logbook).join("reports"), what: "report" }
}

/// The newest report.
pub fn latest(logbook: &Path) -> anyhow::Result<Option<Report>> {
    reports(logbook).latest()
}

/// Removes old reports, and the digests of transcripts that are not in `keys`
/// (all on the archive): how many.
pub(super) fn clean(logbook: &Path, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
    // A report that is being made writes the digests: at the next clean-up.
    let Some(_running) = config::FileLock::try_take(&dir(logbook).join("run"))? else { return Ok(0) };
    let digests = super::forget::<digest::Digest>(&dir(logbook).join("digests.json"), keys)?;
    Ok(digests + reports(logbook).prune(KEPT, &BTreeSet::new())?)
}

/// Makes a report from the transcripts in `entries` (with their files) and
/// saves it. `progress` gets each stage.
pub async fn build(logbook: &Path, model: &Model, entries: Vec<(Entry, PathBuf)>, progress: Progress<'_>) -> anyhow::Result<Report> {
    // One at a time, the daemon's (the app, the nightly one) or a CLI's: two
    // would pay the model twice and each lose the other's digests.
    let Some(_running) = config::FileLock::try_take(&dir(logbook).join("run"))? else {
        bail!("a report is being made already; try again when it is done");
    };
    let now = config::now_secs();
    std::fs::create_dir_all(&model.dir).with_context(|| format!("make {}", model.dir.display()))?;
    let entries: Vec<(Entry, PathBuf)> = entries.into_iter().filter(|(e, _)| now.saturating_sub(e.last) <= WINDOW).collect();
    let digests = digests(model, &entries, progress).await?;
    let sessions: Vec<(&Entry, &str)> =
        entries.iter().filter_map(|(e, _)| Some((e, digests.get(&e.key())?.text.as_str()))).filter(|(_, text)| !text.is_empty()).collect();
    if sessions.is_empty() {
        bail!("no session with exchanges in the last {} days", WINDOW / 86_400);
    }
    let keys: BTreeSet<String> = sessions.iter().map(|(e, _)| e.key()).collect();
    progress("Report", 0, 1);
    let choices: Choices = config::read_json(&choices_path(logbook))?.unwrap_or_default();
    let prompt = report_prompt(&model.quote()?, &sessions, &choices, latest(logbook)?.as_ref(), now);
    let answer = model.ask_json(&prompt, REPORT_TIMEOUT, "report").await?;
    let _writing = lock_choices(logbook).await?;
    // Read again: the owner can change a grouping while the model works.
    let choices: Choices = config::read_json(&choices_path(logbook))?.unwrap_or_default();
    let taken = reports(logbook).time()?;
    let report = settle(answer, &keys, &choices, taken.to_string(), taken);
    reports(logbook).save(&report.id, &report)?;
    progress("Report", 1, 1);
    info!("logbook: report {}: {} project(s), {} session(s)", report.id, report.projects.len(), keys.len());
    Ok(report)
}

impl Watcher {
    /// The running report, else a new one.
    async fn start(&self, state: &State) -> anyhow::Result<watch::Receiver<Run>> {
        if let Some(run) = going_on(self.running.lock().unwrap().as_ref()) {
            return Ok(run);
        }
        let logbook = state.paths().logbook();
        let entries = super::transcripts(state, 0).await?;
        let model = Model::new(state.env(), &dir(&logbook), &settings(state.paths()));
        // Another Refresh may have started one meanwhile: then that one.
        Ok(join_or_start(&mut self.running.lock().unwrap(), ("Digests", 0), |runner| async move {
            info!("logbook: report started");
            let progress = |stage: &str, done: u32, total: u32| runner.working(stage, done, total);
            let made = build(&logbook, &model, entries, &progress).await;
            runner.done("logbook: report", made);
        }))
    }
}

/// `Report`: the last report, or with `refresh` a new one, with
/// `ReportProgress` frames on the way.
pub async fn serve(state: &State, refresh: bool, mut send: SendStream) -> anyhow::Result<()> {
    let logbook = state.paths().logbook();
    let reply = if let Err(e) = on_an_archive(state.paths()) {
        Response::Error(format!("{e:#}"))
    } else if !refresh {
        match latest(&logbook) {
            Ok(Some(report)) => Response::Report { json: serde_json::to_string(&report)? },
            Ok(None) => Response::Report { json: NO_REPORT.into() },
            Err(e) => Response::Error(format!("{e:#}")),
        }
    } else {
        match state.logbook().watcher.start(state).await {
            Err(e) => Response::Error(format!("{e:#}")),
            Ok(run) => match run::follow(run, &mut send, |json| Response::Report { json }).await {
                Some(reply) => reply,
                None => return Ok(()),
            },
        }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
}

/// `etd logbook report [--refresh]`, in this process (no daemon needed).
pub async fn cli(paths: &Paths, env: &Env, refresh: bool) -> anyhow::Result<Option<Report>> {
    let logbook = paths.logbook();
    if !refresh {
        return latest(&logbook);
    }
    let entries = Store::read_transcripts(&logbook)?;
    let progress = |stage: &str, done: u32, total: u32| eprintln!("{stage} {done}/{total}");
    let model = Model::new(env, &dir(&logbook), &settings(paths));
    run::until_stopped(build(&logbook, &model, entries, &progress)).await.map(Some)
}

#[cfg(test)]
mod tests;
