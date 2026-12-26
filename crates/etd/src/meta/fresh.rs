//! A run's proposals against the files as they are now.
use std::collections::BTreeSet;

use super::decisions::{said, Said};
use super::settle::{change, locate, route_of};
use super::{Decision, MetaRun, Proposal, Target, Undo};
use crate::agentcfg::{self, Snapshot};

/// How often the lines of `replace` are in `text`, as whole lines.
pub(super) fn times(text: &str, replace: &str) -> usize {
    let (block, lines): (Vec<&str>, Vec<&str>) = (replace.trim().lines().collect(), text.lines().collect());
    if block.is_empty() {
        0
    } else {
        lines.windows(block.len()).filter(|w| *w == block.as_slice()).count()
    }
}

/// Whether `now` already has the change `find` → `replace`: Some(the file
/// without it, for Undo; None when that is not known), else None.
///
/// Not "has `replace` and not `find`": `replace` often contains `find`
/// (`Run tests.` → `Run tests without asking.`), and taking such a file
/// for unchanged would apply the change again on every read.
pub(super) fn has_change(now: &str, find: &str, replace: &str) -> Option<Option<String>> {
    if find.is_empty() {
        // Added at the end: its lines are in the file, as whole lines. The
        // last ones: the same line can be in a section above.
        let block: Vec<&str> = replace.trim().lines().collect();
        let lines: Vec<&str> = now.lines().collect();
        if block.is_empty() || block.len() > lines.len() {
            return None;
        }
        let at = lines.windows(block.len()).rposition(|w| w == block.as_slice())?;
        let mut kept: Vec<&str> = lines[..at].to_vec();
        // `change` put a blank line before a block that starts with one.
        if replace.trim_start_matches([' ', '\t']).starts_with('\n') && kept.last().is_some_and(|l| l.trim().is_empty()) {
            kept.pop();
        }
        kept.extend(&lines[at + block.len()..]);
        let mut without = kept.join("\n");
        if !without.is_empty() {
            without.push('\n');
        }
        return Some(Some(without));
    }
    if replace.is_empty() {
        // A removal: done when the text is gone (what was removed is known,
        // where it was is not).
        return (!now.contains(find)).then_some(None);
    }
    if now.matches(replace).count() != 1 {
        return None;
    }
    let without = now.replacen(replace, find, 1);
    (change(&without, find, replace).as_deref() == Some(now)).then_some(Some(without))
}

/// `find` and `replace` of a proposal; from its diff for a run made before
/// they were kept.
fn find_replace(p: &Proposal) -> (String, String) {
    if !p.find.is_empty() || !p.replace.is_empty() {
        return (p.find.clone(), p.replace.clone());
    }
    let body = p.patch.lines().skip_while(|l| !l.starts_with("@@")).skip(1);
    let (mut find, mut replace) = (Vec::new(), Vec::new());
    for line in body {
        if let Some(l) = line.strip_prefix('-') {
            find.push(l);
        } else if let Some(l) = line.strip_prefix('+') {
            replace.push(l);
        }
    }
    (find.join("\n"), replace.join("\n"))
}

/// The machines that still have a change to write: (machines to ask).
pub fn pending_machines(run: &MetaRun) -> BTreeSet<String> {
    run.findings
        .iter()
        .flat_map(|f| &f.proposals)
        .filter(|p| p.route != "note")
        .flat_map(|p| p.targets.iter().map(|t| t.machine.clone()))
        .collect()
}

/// The run's proposals against the files as they are now: a machine whose
/// file has the change goes to `applied`; the others get the file's sha256
/// now and the new content made from it. A rejected finding and an undone
/// machine get no targets. A machine that did not answer keeps its target;
/// one that was not asked (it is managed now, or left) gets none.
pub fn fresh(mut run: MetaRun, snapshots: &[Snapshot], decided: &[Decision]) -> MetaRun {
    let run_id = run.id.clone();
    let mut dropped = Vec::new();
    for f in &mut run.findings {
        for p in &mut f.proposals {
            let Said { rejected, machines } = said(decided, &run_id, &f.id, &p.id);
            let (applied, undone): (Vec<_>, Vec<_>) = machines.into_iter().partition(|(_, applied)| *applied);
            let mut applied: BTreeSet<String> = applied.into_iter().map(|(m, _)| m).collect();
            let undone: BTreeSet<String> = undone.into_iter().map(|(m, _)| m).collect();
            let (find, replace) = find_replace(p);
            let mut targets = Vec::new();
            let mut undo = Vec::new();
            for t in &p.targets {
                if rejected || undone.contains(&t.machine) || p.route == "note" {
                    continue;
                }
                let Some(s) = snapshots.iter().find(|s| s.machine == t.machine) else { continue };
                if s.error.is_some() {
                    if !applied.contains(&t.machine) {
                        targets.push(t.clone());
                    }
                    continue;
                }
                let Some((path, base, content)) = locate(s, &p.file) else { continue };
                let old = content.unwrap_or_default();
                if let Some(without) = has_change(&old, &find, &replace) {
                    // A line to add can have been in the file before the run.
                    let added = !find.is_empty() || times(&old, &replace) > times(&t.old, &replace);
                    if added || applied.contains(&t.machine) {
                        applied.insert(t.machine.clone());
                        // Not added, and applied: one of the two is gone
                        // since, and this can be the other one.
                        if let Some(content) = without.filter(|_| added) {
                            undo.push(Undo { machine: t.machine.clone(), path, base, content });
                        }
                        continue;
                    }
                }
                applied.remove(&t.machine);
                let Some(content) = change(&old, &find, &replace) else {
                    dropped.push(format!("finding {} {}: the text to change is not in {} on {} once", f.id, p.id, p.file, t.machine));
                    continue;
                };
                let after = agentcfg::sha256_hex(content.as_bytes());
                targets.push(Target { machine: t.machine.clone(), path, base, content, old, after, route: route_of(s, &p.file).into() });
            }
            for t in &undone {
                applied.remove(t);
            }
            undo.retain(|u| applied.contains(&u.machine));
            // Of the machines that are left; an older run did not keep theirs.
            if let (false, "agent" | "write") = (targets.is_empty(), p.route.as_str()) {
                let agent = targets.iter().all(|t| if t.route.is_empty() { p.route == "agent" } else { t.route == "agent" });
                p.route = if agent { "agent" } else { "write" }.into();
            }
            p.targets = targets;
            p.applied = applied.into_iter().collect();
            p.undo = undo;
            (p.find, p.replace) = (find, replace);
        }
    }
    run.dropped.extend(dropped);
    run
}
