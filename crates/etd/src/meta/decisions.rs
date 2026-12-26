//! The owner's answers to findings and proposals (`MetaDecision`), kept in
//! `decisions.json`.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{bail, Context};
use et_proto::Response;
use serde::{Deserialize, Serialize};
use tracing::info;

use super::dir;
use crate::config;
use crate::logbook::on_an_archive;
use crate::logbook::results::valid_id;
use crate::server::State;
use crate::text::slug;

/// The owner's answers that are kept, and the characters of a note in one.
pub(super) const DECISIONS: usize = 2000;
pub(super) const NOTE: usize = 2000;

/// The owner's answer to a finding or one of its proposals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// `accept`, `reject`, `applied` or `undo`.
    pub decision: String,
    pub finding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The run it was made in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// Unix seconds; set by etd.
    #[serde(default)]
    pub at: u64,
}

pub(super) fn decisions_path(logbook: &Path) -> PathBuf {
    dir(logbook).join("decisions.json")
}

pub(super) fn decisions(logbook: &Path) -> anyhow::Result<Vec<Decision>> {
    Ok(config::read_json(&decisions_path(logbook))?.unwrap_or_default())
}

/// What the owner said about one proposal of a run, their last word on each
/// thing: `decided` is in the order they said it.
#[derive(Debug, Default)]
pub(super) struct Said {
    pub rejected: bool,
    /// Machine → applied there, or undone.
    pub machines: BTreeMap<String, bool>,
}

pub(super) fn said(decided: &[Decision], run: &str, finding: &str, proposal: &str) -> Said {
    let mut said = Said::default();
    for d in decided.iter().filter(|d| d.finding == finding) {
        if d.decision == "reject" {
            said.rejected = true;
        }
        if d.proposal.as_deref() != Some(proposal) || d.run.as_deref().is_some_and(|r| r != run) {
            continue;
        }
        match d.decision.as_str() {
            "accept" => said.rejected = false,
            "applied" => {
                said.rejected = false;
                said.machines.extend(d.machines.iter().map(|m| (m.clone(), true)));
            }
            "undo" => said.machines.extend(d.machines.iter().map(|m| (m.clone(), false))),
            _ => {}
        }
    }
    said
}

/// Checks the owner's answer, and keeps it. It comes from a paired app: what
/// it names is one short line each, and the file does not grow without end.
pub(super) fn record(logbook: &Path, json: &str, now: u64) -> anyhow::Result<Decision> {
    let mut d: Decision = serde_json::from_str(json).context("not a decision")?;
    if !["accept", "reject", "applied", "undo"].contains(&d.decision.as_str()) {
        bail!("decision must be accept, reject, applied or undo, not {:?}", d.decision);
    }
    let names = [&d.finding].into_iter().chain(&d.proposal).chain(&d.machines);
    if names.clone().any(|n| n.trim().is_empty() || n.chars().count() > 200 || n.contains(char::is_control)) || names.count() > 200 {
        bail!("a decision names its finding, proposal and machines in one short line each");
    }
    if d.note.as_ref().is_some_and(|n| n.chars().count() > NOTE) {
        bail!("the note is longer than {NOTE} characters");
    }
    if let Some(run) = d.run.as_ref().filter(|r| !valid_id(r)) {
        bail!("no meta run {run:?}");
    }
    d.finding = slug(&d.finding, "finding");
    d.at = now;
    static FILES: OnceLock<Mutex<()>> = OnceLock::new();
    let _one = FILES.get_or_init(Default::default).lock().unwrap();
    let mut all = decisions(logbook)?;
    all.push(d.clone());
    while all.len() > DECISIONS {
        // A rejected finding must not come back: the others go first.
        let oldest = all.iter().position(|d| d.decision != "reject").unwrap_or(0);
        all.remove(oldest);
    }
    config::write_json(&decisions_path(logbook), &all)?;
    Ok(d)
}

/// `MetaDecision`: `Pong`.
pub async fn decision(state: &State, json: &str) -> Response {
    let recorded = on_an_archive(state.paths()).and_then(|()| record(&state.paths().logbook(), json, config::now_secs()));
    match recorded {
        Ok(d) => {
            // Not the note: it is the owner's text.
            info!("meta: {} {} {} on {}", d.decision, d.finding, d.proposal.unwrap_or_default(), d.machines.join(", "));
            Response::Pong
        }
        Err(e) => Response::Error(format!("{e:#}")),
    }
}
