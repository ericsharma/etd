//! `etd meta`, and a finding as Markdown for an agent.
use std::fmt::Write as _;

use anyhow::{bail, Context};
use et_proto::{Request, Response};

use super::{build, decisions, dir, fresh, latest, load, schedule, with_followup};
use crate::agentcfg::{self, Snapshot};
use crate::config::{self, Paths};
use crate::logbook::model::Model;
use crate::logbook::on_an_archive;
use crate::logbook::run::until_stopped;
use crate::logbook::store::Store;
use crate::tmux::Env;

/// `LogSend` of `Finding`, or of one `Proposal` of it (`only`: its id): the
/// file name and the Markdown, for an agent that makes the change.
pub fn finding(paths: &Paths, run_id: &str, finding_id: &str, only: Option<&str>) -> anyhow::Result<(String, String)> {
    let run = load(&paths.logbook(), run_id)?;
    let f = run.findings.iter().find(|f| f.id == finding_id).with_context(|| format!("no finding {finding_id} in run {run_id}"))?;
    if let Some(id) = only {
        f.proposals.iter().find(|p| p.id == id).with_context(|| format!("no proposal {id} in finding {finding_id} of run {run_id}"))?;
    }
    let mut doc = format!("# From the meta agent: {}\n\nRun {run_id}. {}\n\n## Evidence\n\n", f.title, f.why);
    for e in &f.evidence {
        let _ = writeln!(doc, "- {} ({}, turn {}): {}", e.key, e.kind, e.turn, e.excerpt);
    }
    doc.push_str(if only.is_some() { "\n## Proposed change\n" } else { "\n## Proposed changes\n" });
    for p in f.proposals.iter().filter(|p| only.is_none_or(|id| p.id == id)) {
        if p.route == "note" {
            let _ = write!(doc, "\n### Note (no file etd may change)\n\n{}\n\nWhy: {}\n", p.patch, p.why);
            continue;
        }
        let machines: Vec<&str> = p.targets.iter().map(|t| t.machine.as_str()).collect();
        let _ = write!(
            doc,
            "\n### {} on {}\n\nWhy: {}\nExpected: {}\n\n```diff\n{}```\n",
            p.file,
            machines.join(", "),
            p.why,
            p.expect,
            p.patch
        );
    }
    doc.push_str("\n## What to do\n\n");
    doc.push_str(if only.is_some() { "Make this change and no other." } else { "Make these changes." });
    doc.push_str(
        " A file in a git repository (the skills repo): commit and push it as your \
         instructions say. A file Home Manager makes (a link into the Nix store): change its source in ~/nixos-config. A \
         file on another machine: change it there (etd-ssh <machine>). Then tell the owner what you changed.\n",
    );
    let part = only.map(|id| format!("-{id}")).unwrap_or_default();
    Ok((format!("meta-{finding_id}{part}-{}.md", config::now_secs()), doc))
}

/// Every machine's instruction files, through this machine's etd.
async fn snapshots_from_daemon(paths: &Paths) -> anyhow::Result<Vec<Snapshot>> {
    let socket = crate::local::socket_path(paths);
    let mut stream =
        tokio::net::UnixStream::connect(&socket).await.with_context(|| format!("etd is not running here ({})", socket.display()))?;
    crate::local::send(&mut stream, &Request::AgentConfig).await?;
    match crate::local::receive::<_, Response>(&mut stream).await?.context("etd closed the connection")? {
        Response::AgentConfig { json } => Ok(serde_json::from_str::<agentcfg::Everywhere>(&json)?.machines),
        Response::Error(e) => bail!("{e}"),
        other => bail!("unexpected answer: {other:?}"),
    }
}

/// `etd meta run [--refresh]`.
pub async fn cli(paths: &Paths, refresh: bool) -> anyhow::Result<()> {
    on_an_archive(paths)?;
    let logbook = paths.logbook();
    let entries = Store::read_transcripts(&logbook)?;
    let run = if refresh {
        let env: Env = crate::tmux::login_env().await;
        let snapshots = snapshots_from_daemon(paths).await?;
        let model = Model::new(&env, &dir(&logbook).join("model"), &crate::logbook::settings(paths));
        let progress = |stage: &str, done: u32, total: u32| eprintln!("{stage} {done}/{total}");
        until_stopped(build(&logbook, &model, entries, snapshots, &progress)).await?
    } else {
        match latest(&logbook)? {
            Some(run) => {
                let run = fresh(run, &snapshots_from_daemon(paths).await?, &decisions(&logbook)?);
                with_followup(&logbook, entries, run).await?
            }
            None => {
                println!("No meta run yet: etd meta run --refresh");
                return Ok(());
            }
        }
    };
    println!("Run {} ({} finding(s), {} file(s) differ between machines)", run.id, run.findings.len(), run.drift.len());
    for f in &run.findings {
        println!("\n● {}  [{}; {} in {} session(s)]", f.title, f.id, f.count, f.sessions);
        println!("  {}", f.why);
        for p in &f.proposals {
            let machines: Vec<&str> = p.targets.iter().map(|t| t.machine.as_str()).collect();
            println!(
                "  {} {} {}{}",
                p.id,
                p.route,
                match (p.file.is_empty(), machines.is_empty()) {
                    (true, _) => String::new(),
                    (false, true) => format!("{}: nothing to write", p.file),
                    (false, false) => format!("{} to write on {}", p.file, machines.join(", ")),
                },
                if p.applied.is_empty() { String::new() } else { format!(" (has it: {})", p.applied.join(", ")) }
            );
            for line in p.patch.lines().filter(|l| l.starts_with(['+', '-']) && !l.starts_with("+++") && !l.starts_with("---")) {
                println!("      {line}");
            }
        }
    }
    if !run.followup.is_empty() {
        println!("\nApplied (signals of the finding's kinds, before → after, same length of time):");
        for f in &run.followup {
            let on = if f.machines.is_empty() { "all machines".to_string() } else { f.machines.join(", ") };
            let undone = if f.undone { " (undone)" } else { "" };
            if f.span < 86_400 {
                println!("  {}: too early to tell (applied {} h ago), on {on}{undone}", f.title, f.span / 3600);
            } else {
                println!("  {}: {} → {} in {:.1} days each, on {on}{undone}", f.title, f.before, f.after, f.span as f64 / 86_400.0);
            }
        }
    }
    if !run.dropped.is_empty() {
        println!("\nLeft out:");
        for d in &run.dropped {
            println!("  {d}");
        }
    }
    Ok(())
}

/// `etd meta schedule on|off` (A5).
pub async fn schedule_cli(paths: &Paths, on: bool) -> anyhow::Result<()> {
    schedule::cli(paths, on).await
}
