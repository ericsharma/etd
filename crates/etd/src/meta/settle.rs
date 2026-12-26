//! From the model's answer to a run: only what has evidence, and applies.
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use super::types::Answer;
use super::{Decision, Evidence, Finding, MetaRun, Proposal, Target};
use crate::agentcfg::{self, Snapshot, SECRETS};
use crate::logbook::signals::Signal;
use crate::text::slug;

pub(super) const FINDINGS: usize = 8;
pub(super) const PROPOSALS: usize = 3;

/// A diff of `find` → `replace`, for the owner to read.
fn patch(file: &str, find: &str, replace: &str) -> String {
    let mut out = format!("--- {file}\n+++ {file}\n");
    out.push_str(if find.is_empty() { "@@ end of the file @@\n" } else { "@@ change @@\n" });
    for line in find.lines() {
        let _ = writeln!(out, "-{line}");
    }
    for line in replace.lines() {
        let _ = writeln!(out, "+{line}");
    }
    out
}

fn has_secret(text: &str) -> Option<&'static str> {
    SECRETS.iter().copied().find(|s| text.contains(s))
}

/// `agent` when this machine's copy of `id` is in git or a link (changed
/// through an agent), else `write`.
pub(super) fn route_of(snapshot: &Snapshot, id: &str) -> &'static str {
    match snapshot.files.iter().find(|f| f.id == id) {
        Some(f) if f.git || f.link.is_some() => "agent",
        _ => "write",
    }
}

/// The machine's path for a file id, its sha256 and content; for a new
/// memory file, the path and no content.
pub(super) fn locate(snapshot: &Snapshot, id: &str) -> Option<(String, String, Option<String>)> {
    if let Some(f) = snapshot.files.iter().find(|f| f.id == id) {
        if f.too_big {
            return None;
        }
        return Some((f.path.clone(), f.sha256.clone(), f.content.clone()));
    }
    // A new memory file of the home folder's project: its folder from a
    // file the machine has there.
    let rest = id.strip_prefix("~/.claude/projects/<home>/memory/")?;
    if rest.contains('/') || !rest.ends_with(".md") {
        return None;
    }
    let home = snapshot.files.iter().find(|f| f.id.starts_with("~/.claude/projects/<home>/memory/"))?;
    let folder = home.path.rsplit_once('/')?.0;
    Some((format!("{folder}/{rest}"), String::new(), None))
}

/// Checks the model's answer and makes the run: evidence must be signals,
/// a change must apply on each machine, no secrets, no rejected finding.
pub(super) fn settle(answer: Answer, signals: &[Signal], snapshots: &[Snapshot], decided: &[Decision], id: String, taken: u64) -> MetaRun {
    // A turn can have more than one: a tool that failed, then an interrupt.
    let mut by_turn: HashMap<(&str, &str), Vec<&Signal>> = HashMap::new();
    for s in signals {
        by_turn.entry((&s.key, &s.turn)).or_default().push(s);
    }
    let rejected: BTreeSet<&str> = decided.iter().filter(|d| d.decision == "reject").map(|d| d.finding.as_str()).collect();
    let answered: Vec<&Snapshot> = snapshots.iter().filter(|s| s.error.is_none()).collect();
    let mut dropped: Vec<String> =
        snapshots.iter().filter_map(|s| Some(format!("{}: no instruction files ({})", s.machine, s.error.as_ref()?))).collect();
    let mut findings = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let secret_in = |texts: &[&String]| texts.iter().find_map(|t| has_secret(t));
    for f in answer.findings.into_iter().take(FINDINGS) {
        if let Some(secret) = secret_in(&[&f.id, &f.title, &f.kind, &f.why]) {
            dropped.push(format!("a finding: secret-like text ({secret}…)"));
            continue;
        }
        let fid = slug(&f.id, "finding");
        if rejected.contains(fid.as_str()) || !seen_ids.insert(fid.clone()) {
            dropped.push(format!("finding {fid}: rejected before, or twice"));
            continue;
        }
        let mut evidence = Vec::new();
        let mut used = BTreeSet::new();
        for e in &f.evidence {
            if let Some(all) = by_turn.get(&(e.key.as_str(), e.turn.as_str())) {
                let s = all.iter().find(|s| s.kind == f.kind).unwrap_or(&all[0]);
                if used.insert((&e.key, &e.turn)) {
                    evidence.push(Evidence { key: s.key.clone(), turn: s.turn.clone(), kind: s.kind.clone(), excerpt: s.excerpt.clone() });
                }
            }
        }
        if evidence.is_empty() {
            dropped.push(format!("finding {fid}: no evidence among the signals"));
            continue;
        }
        let mut proposals = Vec::new();
        for (n, p) in f.proposals.into_iter().take(PROPOSALS).enumerate() {
            let pid = format!("p{}", n + 1);
            let label = format!("finding {fid} {pid}");
            if let Some(secret) = secret_in(&[&p.replace, &p.find, &p.file, &p.why, &p.expect]) {
                dropped.push(format!("{label}: secret-like text ({secret}…)"));
                continue;
            }
            if p.replace.trim().is_empty() {
                dropped.push(format!("{label}: no new text"));
                continue;
            }
            if p.route == "note" || p.file.is_empty() {
                proposals.push(Proposal {
                    id: pid,
                    route: "note".into(),
                    file: String::new(),
                    targets: Vec::new(),
                    patch: p.replace.trim().to_string(),
                    why: p.why,
                    expect: p.expect,
                    find: String::new(),
                    replace: String::new(),
                    applied: Vec::new(),
                    undo: Vec::new(),
                });
                continue;
            }
            let all = p.machines.is_empty() || p.machines.iter().any(|m| m == "all");
            let mut targets = Vec::new();
            let mut agent = true;
            for s in answered.iter().filter(|s| all || p.machines.contains(&s.machine)) {
                let Some((path, base, content)) = locate(s, &p.file) else {
                    dropped.push(format!("{label}: {} has no {}", s.machine, p.file));
                    continue;
                };
                let old = content.unwrap_or_default();
                let Some(new) = change(&old, &p.find, &p.replace) else {
                    dropped.push(format!("{label}: the text to change is not in {} on {} once", p.file, s.machine));
                    continue;
                };
                if new == old {
                    continue;
                }
                // `ConfigWrite` refuses it, and an agent that is sent the
                // finding must not do it either.
                if let Some(bad) = agentcfg::new_bad_import(&path, &old, &new) {
                    dropped.push(format!("{label}: imports {bad}, which is not an agent instruction file"));
                    continue;
                }
                let route = route_of(s, &p.file);
                agent &= route == "agent";
                let after = agentcfg::sha256_hex(new.as_bytes());
                targets.push(Target { machine: s.machine.clone(), path, base, content: new, old, after, route: route.into() });
            }
            if targets.is_empty() {
                dropped.push(format!("{label}: applies on no machine"));
                continue;
            }
            proposals.push(Proposal {
                id: pid,
                route: if agent { "agent" } else { "write" }.into(),
                patch: patch(&p.file, &p.find, &p.replace),
                file: p.file,
                targets,
                why: p.why,
                expect: p.expect,
                find: p.find,
                replace: p.replace,
                applied: Vec::new(),
                undo: Vec::new(),
            });
        }
        if proposals.is_empty() {
            dropped.push(format!("finding {fid}: no proposal left"));
            continue;
        }
        let sessions = evidence.iter().map(|e| &e.key).collect::<BTreeSet<_>>().len() as u32;
        findings.push(Finding {
            id: fid,
            title: f.title,
            kind: if f.kind.is_empty() { "other".into() } else { f.kind },
            why: f.why,
            count: evidence.len() as u32,
            sessions,
            evidence,
            proposals,
        });
    }
    MetaRun { id, taken, findings, drift: agentcfg::drift(snapshots), followup: Vec::new(), dropped }
}

/// `old` with `find` (exactly once) replaced, or with `replace` added at
/// the end when `find` is empty.
pub(super) fn change(old: &str, find: &str, replace: &str) -> Option<String> {
    if find.is_empty() {
        let mut new = old.to_string();
        if !new.is_empty() && !new.ends_with('\n') {
            new.push('\n');
        }
        new.push_str(replace.trim_end());
        new.push('\n');
        Some(new)
    } else if old.matches(find).count() == 1 {
        Some(old.replacen(find, replace, 1))
    } else {
        None
    }
}
