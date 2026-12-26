//! What the applied proposals changed (PLAN-logbook-v2 A5): the signals of
//! their kinds before and after.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{decisions, load, runs, Decision, Finding, Followup, MetaRun, WINDOW};
use crate::config;
use crate::logbook::signals::{self, Signal};
use crate::logbook::store::Entry;

/// The finding a decision is about: in its run, else the newest run that
/// has it.
fn finding_of(logbook: &Path, run: Option<&str>, id: &str) -> Option<Finding> {
    found(logbook, run, id).map(|(_, finding)| finding)
}

/// The id of that run.
pub(super) fn run_of(logbook: &Path, run: Option<&str>, id: &str) -> Option<u64> {
    found(logbook, run, id)?.0.parse().ok()
}

fn found(logbook: &Path, run: Option<&str>, id: &str) -> Option<(String, Finding)> {
    let in_run = |run: String| {
        let made = load(logbook, &run).ok()?;
        Some((run, made.findings.into_iter().find(|f| f.id == id)?))
    };
    let newest = || runs(logbook).ids().ok()?.into_iter().find_map(|run| in_run(run.to_string()));
    run.and_then(|run| in_run(run.into())).or_else(newest)
}

/// Each applied proposal: its finding's signal kinds on its machines, in
/// the same time before and after it was applied there.
pub fn followup(logbook: &Path, decided: &[Decision], signals: &[Signal], now: u64) -> Vec<Followup> {
    /// Machine (empty: all) → when it got the change, and if that was undone.
    type Machines = BTreeMap<String, (u64, bool)>;
    let mut rows: Vec<(Followup, Machines)> = Vec::new();
    for d in decided.iter().filter(|d| d.decision == "applied" || d.decision == "undo") {
        // An older app's decision has no run.
        let same_run = |run: &Option<String>| run.is_none() || d.run.is_none() || *run == d.run;
        let row = rows.iter_mut().find(|(f, _)| f.finding == d.finding && f.proposal == d.proposal && same_run(&f.run));
        if d.decision == "undo" {
            let on = |m: &String| m.is_empty() || d.machines.is_empty() || d.machines.contains(m);
            for (_, (_, undone)) in row.into_iter().flat_map(|(_, machines)| machines.iter_mut().filter(|(m, _)| on(m))) {
                *undone = true;
            }
            continue;
        }
        let machines = match row {
            // Applied on more machines later: one row.
            Some((_, machines)) => machines,
            None => {
                let Some(finding) = finding_of(logbook, d.run.as_deref(), &d.finding) else { continue };
                let kinds: BTreeSet<String> = finding.evidence.iter().map(|e| e.kind.clone()).collect();
                let row = Followup {
                    run: d.run.clone(),
                    finding: d.finding.clone(),
                    proposal: d.proposal.clone(),
                    title: finding.title,
                    applied: d.at,
                    machines: Vec::new(),
                    kinds: kinds.into_iter().collect(),
                    span: 0,
                    before: 0,
                    after: 0,
                    undone: false,
                };
                rows.push((row, Machines::new()));
                &mut rows.last_mut().expect("pushed").1
            }
        };
        let all = [String::new()];
        for m in if d.machines.is_empty() { &all[..] } else { &d.machines } {
            // The first time counts, until an undo.
            let got = machines.entry(m.clone()).or_insert((d.at, false));
            if got.1 {
                *got = (d.at, false);
            }
        }
    }
    let count = |(mut f, machines): (Followup, Machines)| {
        let span = |applied: u64| now.saturating_sub(applied).min(WINDOW);
        f.applied = machines.values().map(|(at, _)| *at).min().unwrap_or(f.applied);
        f.span = span(f.applied);
        f.undone = machines.values().any(|(_, undone)| *undone);
        for s in signals.iter().filter(|s| s.time > 0 && f.kinds.contains(&s.kind)) {
            let machine = s.key.split('/').next().unwrap_or_default();
            let Some(&(applied, _)) = machines.get(machine).or_else(|| machines.get("")) else { continue };
            if s.time < applied && s.time >= applied.saturating_sub(span(applied)) {
                f.before += 1;
            } else if s.time >= applied && s.time < applied + span(applied).max(1) {
                f.after += 1;
            }
        }
        if !machines.contains_key("") {
            f.machines = machines.into_keys().collect();
        }
        f
    };
    rows.into_iter().map(count).collect()
}

/// The run with its follow-up counted now.
pub(super) async fn with_followup(logbook: &Path, entries: Vec<(Entry, PathBuf)>, mut run: MetaRun) -> anyhow::Result<MetaRun> {
    let decided = decisions(logbook)?;
    if !decided.iter().any(|d| d.decision == "applied") {
        return Ok(run);
    }
    let dir = logbook.to_path_buf();
    run.followup = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Followup>> {
        let signals: Vec<Signal> = signals::scan(&dir, &entries)?.into_values().flatten().collect();
        Ok(followup(&dir, &decided, &signals, config::now_secs()))
    })
    .await??;
    Ok(run)
}
