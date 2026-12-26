//! The owner's word on the grouping (`Grouping`): kept for each next report,
//! and shown in the last one at once.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use et_proto::Response;
use serde::{Deserialize, Serialize};

use super::report::{move_session, same};
use super::{dir, latest, reports};
use crate::config;
use crate::logbook::on_an_archive;
use crate::server::State;

/// The owner's grouping choices (`projects.json`): fixed input for each
/// next report (D4).
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Choices {
    /// Project id → the owner's name for it.
    pub renames: BTreeMap<String, String>,
    /// Key → project id; empty: in no project.
    pub moves: BTreeMap<String, String>,
    /// Proposals the owner accepted or rejected.
    pub decided: Vec<Decided>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Decided {
    pub accepted: bool,
    pub kind: String,
    pub detail: String,
    pub why: String,
    pub at: u64,
}

/// A `Grouping` change, as the apps send it (et-ios `Logbook.sendGrouping`).
#[derive(Debug, Deserialize)]
struct Change {
    /// `accept`, `reject` or `edit`.
    decision: String,
    kind: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    why: String,
    /// `rename`: the project and its new name.
    project: Option<String>,
    name: Option<String>,
    /// `move`: the session and its project ("" = none).
    key: Option<String>,
    to: Option<String>,
}

pub(super) fn choices_path(logbook: &Path) -> PathBuf {
    dir(logbook).join("projects.json")
}

/// One writer of `projects.json` and the reports at a time, also between the
/// daemon and `etd logbook report --refresh`. Held for a moment only.
pub(super) async fn lock_choices(logbook: &Path) -> anyhow::Result<config::FileLock> {
    let path = choices_path(logbook);
    tokio::task::spawn_blocking(move || config::FileLock::take(&path)).await?
}

/// `Grouping`: the owner accepted, rejected or edited a grouping. Kept for
/// each next report, and shown in the last one at once.
pub async fn grouping(state: &State, change_json: &str) -> Response {
    let changed = async {
        on_an_archive(state.paths())?;
        change(&state.paths().logbook(), change_json, config::now_secs()).await
    };
    match changed.await {
        Ok(()) => Response::Pong,
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// The kinds of a grouping proposal.
pub(super) const KINDS: [&str; 4] = ["merge", "split", "move", "rename"];
/// Characters of a proposal's text, and of a name or an id.
pub(super) const DETAIL: usize = 2000;
const NAME: usize = 200;
/// Proposals the owner decided that are kept (the newest), and sessions or
/// projects they changed.
pub(super) const DECIDED: usize = 1000;
pub(super) const EDITED: usize = 5000;

/// What a paired app sends stays short: each next report has it in its prompt.
fn check_change(change: &Change) -> anyhow::Result<()> {
    let longer = |text: &str, max: usize| text.chars().count() > max;
    if longer(&change.detail, DETAIL) || longer(&change.why, DETAIL) {
        bail!("a proposal's text has at most {DETAIL} characters");
    }
    let names = [&change.project, &change.name, &change.key, &change.to];
    if names.into_iter().flatten().any(|n| longer(n, NAME) || n.contains(char::is_control)) {
        bail!("a name or an id is one line of at most {NAME} characters");
    }
    Ok(())
}

pub(super) async fn change(logbook: &Path, change_json: &str, now: u64) -> anyhow::Result<()> {
    let change: Change = serde_json::from_str(change_json).context("not a grouping change")?;
    check_change(&change)?;
    let _writing = lock_choices(logbook).await?;
    let mut choices: Choices = config::read_json(&choices_path(logbook))?.unwrap_or_default();
    let mut last = latest(logbook)?;
    match (change.decision.as_str(), change.kind.as_str()) {
        (decision @ ("accept" | "reject"), kind) if KINDS.contains(&kind) => {
            if change.detail.trim().is_empty() {
                bail!("a proposal needs its detail");
            }
            let accepted = decision == "accept";
            // Two open apps each accept every proposal of a report: the
            // same decision again changes nothing (PLAN-logbook-v2, Owner
            // change).
            if choices.decided.iter().any(|d| d.accepted == accepted && d.kind == kind && d.detail == change.detail) {
                return Ok(());
            }
            choices.decided.retain(|d| !(d.kind == kind && d.detail == change.detail));
            choices.decided.push(Decided { accepted, kind: kind.into(), detail: change.detail.clone(), why: change.why, at: now });
            let old = choices.decided.len().saturating_sub(DECIDED);
            choices.decided.drain(..old);
            if let Some(r) = &mut last {
                r.proposals.retain(|p| !same(p, kind, &change.detail));
            }
        }
        ("edit", "rename") => {
            let (Some(project), Some(name)) = (change.project, change.name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())) else {
                bail!("rename needs project and name");
            };
            if let Some(p) = last.as_mut().and_then(|r| r.projects.iter_mut().find(|p| p.id == project)) {
                p.name = name.clone();
            }
            choices.renames.insert(project, name);
        }
        ("edit", "move") => {
            let Some(key) = change.key.filter(|k| k.contains('/')) else { bail!("move needs key (machine/session id)") };
            let to = change.to.unwrap_or_default();
            if let Some(r) = &mut last {
                move_session(r, &key, &to);
                r.projects.retain(|p| !p.sessions.is_empty());
            }
            choices.moves.insert(key, to);
        }
        (decision, kind) => bail!("unknown grouping change {decision} {kind}"),
    }
    if choices.moves.len().max(choices.renames.len()) > EDITED {
        bail!("more than {EDITED} changed sessions or projects");
    }
    config::write_json(&choices_path(logbook), &choices)?;
    if let Some(r) = last {
        reports(logbook).save(&r.id, &r)?;
    }
    Ok(())
}
