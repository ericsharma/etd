//! Agents whose manymux session is gone (Board #287). A session that ends
//! without its `SessionEnd` hook (SIGKILL, a reboot, a node that was killed)
//! left its agent on the Board for a day. Every few minutes etd compares the
//! Board's agents of this machine with the sessions of its node, and reports
//! each one whose session is not there as gone, as its hook would have.
//!
//! Only manymux sessions: a Claude session outside manymux (`outside_name`)
//! has nothing to look for. A machine without manymux has no sweep.
use std::sync::Arc;
use std::time::Duration;

use et_proto::board::{outside_name, session_ok, Agent, AgentView, Ask, Caller, Op, Reply, GONE};
use et_proto::Response;
use tracing::{debug, info};

use crate::config::now_secs;
use crate::mm;
use crate::server::State;

const EVERY: Duration = Duration::from_secs(5 * 60);

/// An agent seen this recently is left alone: its session may be starting
/// (a move asks the Board before its session runs).
const QUIET: u64 = 120;

pub async fn run(state: Arc<State>) {
    loop {
        tokio::time::sleep(EVERY).await;
        if let Err(e) = sweep(&state).await {
            debug!("sweep: {e:#}");
        }
    }
}

async fn sweep(state: &State) -> anyhow::Result<()> {
    let own = crate::board::own_name(state.paths(), state.endpoint().id())?;
    let Reply::Overview { agents, .. } = ask(state, Caller::You { project: String::new() }, Op::Overview).await? else {
        anyhow::bail!("not an overview");
    };
    // After its node ended, or before one started, this machine has no session.
    let env = state.env();
    let sessions = if mm::node_running(env).await { mm::sessions(env).await? } else { vec![] };
    let sessions: Vec<String> = sessions.into_iter().map(|(name, _)| name).collect();
    for (session, agent) in vanished(&agents, &own, &sessions, now_secs()) {
        info!("sweep: {}: its session is not in manymux any more; gone", agent.name);
        let by = Caller::Agent {
            session: session.to_string(),
            claude_session: agent.claude_session.clone(),
            project: agent.project.clone(),
            cwd: agent.cwd.clone(),
        };
        ask(state, by, Op::Seen { state: GONE.into(), about: String::new(), messages: false }).await?;
    }
    Ok(())
}

/// The agents of machine `own` whose manymux session is not in `sessions`,
/// with that session's name.
fn vanished<'a>(agents: &'a [AgentView], own: &str, sessions: &[String], now: u64) -> Vec<(&'a str, &'a Agent)> {
    agents
        .iter()
        .map(|a| &a.agent)
        .filter(|a| a.machine == own && a.state != GONE && now.saturating_sub(a.seen) >= QUIET)
        .filter_map(|a| Some((a.name.strip_prefix(own)?.strip_prefix('/')?, a)))
        .filter(|(session, a)| session_ok(session) && *session != outside_name(&a.claude_session))
        .filter(|(session, _)| !sessions.iter().any(|s| s == session))
        .collect()
}

async fn ask(state: &State, by: Caller, op: Op) -> anyhow::Result<Reply> {
    let json = serde_json::to_string(&Ask { by, op })?;
    let reply = crate::board::handle(state.endpoint(), state.paths(), state.connections(), crate::board::Source::Daemon, &json).await;
    let Response::Board { json } = reply else { anyhow::bail!("an unexpected answer") };
    match serde_json::from_str(&json)? {
        Reply::Error { error } => anyhow::bail!("{error}"),
        reply => Ok(reply),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str, claude_session: &str, state: &str, seen: u64) -> AgentView {
        let machine = name.split_once('/').unwrap().0;
        let agent = Agent {
            name: name.into(),
            machine: machine.into(),
            claude_session: claude_session.into(),
            project: String::new(),
            cwd: String::new(),
            seen,
            state: state.into(),
            about: String::new(),
            prompted: 0,
        };
        AgentView { agent, doing: vec![] }
    }

    #[test]
    fn only_this_machines_manymux_sessions_that_ended_are_gone() {
        let now = 10_000;
        let agents = [
            agent("mac-mini/task-1", "aaaa", "working", 100),
            agent("mac-mini/task-2", "bbbb", "done", 100),
            agent("mac-mini/claude-cccccccc", "cccccccc-1111", "done", 100),
            agent("mac-mini/task-3", "dddd", "working", now - 30),
            agent("mac-mini/task-4", "eeee", GONE, 100),
            agent("trigkey/task-5", "ffff", "working", 100),
        ];
        let sessions = ["task-2".to_string(), "zsh".to_string()];
        let gone: Vec<&str> = vanished(&agents, "mac-mini", &sessions, now).into_iter().map(|(s, _)| s).collect();
        // task-2 runs; claude-… is outside manymux; task-3 was just seen; task-4
        // is gone already; task-5 is another machine's.
        assert_eq!(gone, ["task-1"]);
        // No node: all of this machine's manymux sessions ended.
        let gone: Vec<&str> = vanished(&agents, "mac-mini", &[], now).into_iter().map(|(s, _)| s).collect();
        assert_eq!(gone, ["task-1", "task-2"]);
    }
}
