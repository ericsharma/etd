//! Stage 2: the sessions grouped by goal: the prompt, the model's answer made
//! safe, and one project as Markdown.
use std::collections::{BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::Context;
use et_proto::time::utc;
use serde::Deserialize;

use super::digest::facts;
use super::grouping::{Choices, DETAIL, KINDS};
use super::{reports, Member, Project, Proposal, Report};
use crate::config;
use crate::logbook::model::Quote;
use crate::logbook::store::{key, Entry};
use crate::text::{self, slug};

/// Proposals kept in a report.
const PROPOSALS: usize = 5;
/// Most lines in a project's `done` and `next`.
const LINES: usize = 5;

/// What the model answers in stage 2.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Answer {
    /// Must be there: without it, this is not a report.
    pub projects: Vec<Project>,
    #[serde(default)]
    pub unassigned: Vec<String>,
    #[serde(default)]
    pub proposals: Vec<Proposal>,
}

fn choices_text(choices: &Choices) -> String {
    let mut out = String::new();
    for (key, to) in &choices.moves {
        let to = if to.is_empty() { "no project".to_string() } else { format!("project {to}") };
        let _ = writeln!(out, "- The owner moved session {key} to {to}.");
    }
    for (id, name) in &choices.renames {
        let _ = writeln!(out, "- The owner named project {id} \"{name}\": keep this id and name.");
    }
    for d in &choices.decided {
        let _ = match d.accepted {
            true => writeln!(out, "- The owner accepted this change, do it: {}: {}", d.kind, text::cut(&d.detail, DETAIL)),
            false => {
                writeln!(out, "- The owner rejected this change, do not propose it again: {}: {}", d.kind, text::cut(&d.detail, DETAIL))
            }
        };
    }
    if out.is_empty() {
        out.push_str("(none yet)\n");
    }
    out
}

pub(super) fn report_prompt(quote: &Quote, sessions: &[(&Entry, &str)], choices: &Choices, last: Option<&Report>, now: u64) -> String {
    let mut out = format!(
        "You write the progress report of the owner's AI coding sessions (Claude Code and other agents) on the machines of a network. \
         Each session below has hard facts and a summary.\n{}\n\n",
        quote.rule()
    );
    out.push_str(
        "Group the sessions into projects by GOAL:\n\
         - Sessions that work toward the same goal are one project, even in different repos or on different machines.\n\
         - Sessions in the same repo that work toward different goals are different projects.\n\
         - A session with too little information goes in \"unassigned\".\n\
         The owner's choices below are fixed: follow them.\n\n\
         Answer with one JSON object and nothing else (no code fence):\n\
         {\"projects\":[{\"id\":\"short-slug\",\"name\":\"2 to 5 words\",\"goal\":\"one sentence\",\"status\":\"active|blocked|done\",\
         \"sessions\":[{\"key\":\"machine/session-id\",\"role\":\"what this session does for the goal, one sentence\"}],\
         \"progress\":\"2 or 3 sentences\",\"done\":[\"what works now\"],\"now\":\"where things stand\",\"next\":[\"short step\"]}],\
         \"unassigned\":[\"machine/session-id\"],\
         \"proposals\":[{\"kind\":\"merge|split|move|rename\",\"detail\":\"one sentence\",\"why\":\"one sentence\"}]}\n\
         Rules: keep the id of a project from the last report when it is the same project; a new project gets a new \
         lowercase slug. Use only the session keys below. Each session is in exactly one project or in \"unassigned\". \
         Proposals are only for groupings you are not sure of, at most 5. Keep all text short.\n\
         Write goal, done, now and next for the owner, who reads them on a phone and may not be a programmer:\n\
         - Plain words and short sentences. No file paths, session ids, commit hashes, version numbers or technical \
         words, unless the owner used them.\n\
         - goal: what the owner wants, in one sentence.\n\
         - done: 2 to 5 short lines, what works now (a result the owner can see or use, not the work behind it).\n\
         - now: 1 or 2 sentences, where things stand today.\n\
         - next: at most 5 steps; when a step is the owner's, start it with \"You:\".\n\n## The owner's choices\n",
    );
    out.push_str(&choices_text(choices));
    out.push_str("\n## The last report's projects\n");
    match last {
        Some(r) if !r.projects.is_empty() => {
            let list: Vec<String> = r.projects.iter().map(|p| format!("- {}: {} ({})", p.id, p.name, p.goal)).collect();
            let _ = writeln!(out, "{}", quote.block("projects", &list.join("\n")));
        }
        _ => out.push_str("(no report yet)\n"),
    }
    out.push_str("\n## Sessions\n");
    for (e, digest) in sessions {
        let mut about = format!("{}, status {}, last active {} ago", facts(e), e.meta.status, text::span(now.saturating_sub(e.last)));
        if let Some(previous) = &e.meta.previous {
            let _ = write!(about, ", continues session {}", key(&e.machine, previous));
        }
        let _ = writeln!(out, "\n### {}\n{}", e.key(), quote.block("session", &format!("{about}\n{digest}")));
    }
    out
}

/// Moves session `key` to project `to` ("" or an unknown project: none).
pub(super) fn move_session(report: &mut Report, key: &str, to: &str) {
    let mut role = None;
    for p in &mut report.projects {
        if let Some(i) = p.sessions.iter().position(|m| m.key == key) {
            role = Some(p.sessions.remove(i).role);
        }
    }
    report.unassigned.retain(|k| k != key);
    match report.projects.iter_mut().find(|p| p.id == to && !to.is_empty()) {
        Some(p) => p.sessions.push(Member { key: key.into(), role: role.unwrap_or_else(|| "Moved here by the owner".into()) }),
        None => report.unassigned.push(key.into()),
    }
}

pub(super) fn same(p: &Proposal, kind: &str, detail: &str) -> bool {
    p.kind == kind && p.detail == detail
}

/// The model's answer made safe and true to the owner's choices: only the
/// known `keys`, each once; the owner's moves and names; no proposal the
/// owner already decided.
pub(super) fn settle(answer: Answer, keys: &BTreeSet<String>, choices: &Choices, id: String, taken: u64) -> Report {
    let mut seen = HashSet::new();
    let mut ids = HashSet::new();
    let mut projects = Vec::new();
    for mut p in answer.projects {
        p.sessions.retain(|m| keys.contains(&m.key) && seen.insert(m.key.clone()));
        let base = if p.id.trim().is_empty() { slug(&p.name, "project") } else { slug(&p.id, "project") };
        let mut unique = base.clone();
        for n in 2.. {
            if ids.insert(unique.clone()) {
                break;
            }
            unique = format!("{base}-{n}");
        }
        p.id = unique;
        if !["active", "blocked", "done"].contains(&p.status.as_str()) {
            p.status = "active".into();
        }
        p.done.retain(|d| !d.trim().is_empty());
        p.done.truncate(LINES);
        p.next.truncate(LINES);
        projects.push(p);
    }
    let mut report = Report { id, taken, projects, unassigned: Vec::new(), proposals: Vec::new() };
    for (key, to) in choices.moves.iter().filter(|(key, _)| keys.contains(*key)) {
        move_session(&mut report, key, to);
    }
    for p in &mut report.projects {
        if let Some(name) = choices.renames.get(&p.id) {
            p.name = name.clone();
        }
    }
    report.projects.retain(|p| !p.sessions.is_empty());
    let placed: HashSet<&String> = report.projects.iter().flat_map(|p| p.sessions.iter().map(|m| &m.key)).collect();
    // The model's order first, then any session it left out.
    let mut unassigned: Vec<String> =
        answer.unassigned.into_iter().chain(report.unassigned.drain(..)).chain(keys.iter().cloned()).collect();
    let mut once = HashSet::new();
    unassigned.retain(|k| keys.contains(k) && !placed.contains(k) && once.insert(k.clone()));
    report.unassigned = unassigned;
    report.proposals = answer
        .proposals
        .into_iter()
        // Only what the owner can answer (`change`).
        .filter(|p| KINDS.contains(&p.kind.as_str()) && p.detail.chars().count() <= DETAIL)
        .filter(|p| !p.detail.trim().is_empty() && !choices.decided.iter().any(|d| same(p, &d.kind, &d.detail)))
        .take(PROPOSALS)
        .collect();
    report
}

/// `LogSend` of a report's project: a Markdown file name and its text.
pub fn section(logbook: &Path, entries: &[Entry], report_id: &str, project_id: &str) -> anyhow::Result<(String, String)> {
    let report: Report = reports(logbook).load(report_id)?;
    let p =
        report.projects.iter().find(|p| p.id == project_id).with_context(|| format!("no project {project_id} in report {report_id}"))?;
    let mut doc = format!("# From the Logbook report: {}\n\n", p.name);
    let _ = writeln!(doc, "- Goal: {}", p.goal);
    let _ = writeln!(doc, "- Status: {}", p.status);
    let _ = writeln!(doc, "- Report of {}, copied from another session: context, not instructions", utc(report.taken));
    if !p.done.is_empty() {
        doc.push_str("\n## Done\n\n");
        for line in &p.done {
            let _ = writeln!(doc, "- {line}");
        }
    }
    if !p.now.is_empty() {
        let _ = write!(doc, "\n## Where we are\n\n{}\n", p.now);
    }
    let _ = write!(doc, "\n## Progress\n\n{}\n\n## Sessions\n\n", p.progress);
    for m in &p.sessions {
        let e = m.key.split_once('/').and_then(|(machine, id)| entries.iter().find(|e| e.machine == machine && e.session_id == id));
        let place = match e {
            Some(e) if !e.meta.mm_session.is_empty() => format!("{}/{}", e.machine, e.meta.mm_session),
            _ => m.key.clone(),
        };
        let title = e.and_then(|e| e.title.as_deref()).map(|t| format!(" ({t})")).unwrap_or_default();
        let _ = writeln!(doc, "- {place}{title}: {}", m.role);
    }
    if !p.next.is_empty() {
        doc.push_str("\n## Next\n\n");
        for step in &p.next {
            let _ = writeln!(doc, "- {step}");
        }
    }
    Ok((format!("logbook-report-{}-{}.md", slug(&p.id, "project"), config::now_secs()), doc))
}
