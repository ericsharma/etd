//! The Board's machine (et-ios docs/PLAN-board.md; the record and its rules
//! are et-proto `board`). One machine keeps it: `$ETD_BOARD`, else the
//! network's first Logbook archive (trigkey). The other machines send Board
//! requests on to it over iroh, so `etd task` and the app can ask any machine.
//!
//! Who asks: the app is the owner; on a machine, a shell inside Claude Code
//! (`CLAUDECODE`) is the agent `<machine>/<MM_SESSION>`, any other shell the
//! owner, but its owner-only changes wait for the app's Confirm (`gate`,
//! Board #41). The app through another machine is the app only by its
//! device's signature (et-proto `signed`, Board #235). The Board's machine
//! takes an agent's machine from the connection.
//!
//! Here: which machine keeps the Board, and the way of a request there. Then
//! `store` (the record, its file and its pushes), `gate` (Confirm, and what
//! an answer asks for), `dispatch` (starts, wakes and Autopilot's rounds),
//! `git` (merges, branches of closed tasks), `changes` (a branch for the
//! review), `shots` (a delivery's pictures), `slots` (the checkouts agents
//! work in), `exec` (a script on any machine), `work` (the agent of a task)
//! and `cli` (the commands).
mod changes;
mod cli;
mod delivery;
mod dispatch;
mod exec;
mod gate;
mod git;
mod shots;
pub(crate) mod slots;
mod store;
#[cfg(test)]
mod testing;
mod work;

use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::board::{Ask, Board, Caller, Change, Op, Reply};
use et_proto::confirm::{owner, Routed};
use et_proto::network::Kind;
use et_proto::signed::SignedAsk;
use et_proto::{read_frame, write_frame, Request, Response};
use iroh::{Endpoint, EndpointId};

use crate::config::{self, Paths};
use crate::local::Connections;
use crate::network;

pub(crate) use changes::{cut, numstat};
pub(crate) use cli::{ago, caller_from, wait_for_app};
pub use cli::{ask_as, caller, cli, USAGE};
pub(crate) use dispatch::end_script;
pub use dispatch::{autopilot, syncs, BURST};
pub(crate) use git::{checkout_of, lands_on, project_of, trunks, TRUNKS};
pub use slots::cli as slot_cli;
pub use store::{live_tick, set_activities, set_env, set_pushes, BoardPush};
pub(crate) use work::{claude_config, trust};

use dispatch::came_back;
use gate::{gate, Here};
use store::store;

const FORWARD_TIMEOUT: Duration = Duration::from_secs(20);

/// The Board's machine answers a start when it is made, or failed.
const FORWARD_START_TIMEOUT: Duration = Duration::from_secs(120);

/// The machine that keeps the Board: `$ETD_BOARD`, else the first Logbook
/// archive by name (`logbook-status.json`, which the capture keeps fresh).
pub fn hub(paths: &Paths) -> Option<String> {
    if let Some(name) = config::env_word("ETD_BOARD") {
        return Some(name);
    }
    let status: serde_json::Value = serde_json::from_slice(&std::fs::read(paths.logbook_status()).ok()?).ok()?;
    let mut names: Vec<String> = status.get("archives")?.as_array()?.iter().filter_map(|v| v.as_str().map(String::from)).collect();
    names.sort();
    names.into_iter().next()
}

pub(crate) fn own_name(paths: &Paths, me: EndpointId) -> anyhow::Result<String> {
    let signed = network::load(paths)?.context("no network yet")?;
    Ok(signed.network.member(&me).context("this machine is not in its network")?.name.to_string())
}

/// Where a Board request came from.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// The local socket: `etd task` on this machine.
    Socket,
    /// This machine's etd itself: its usage report (`capacity.rs`).
    Daemon,
    /// A member over iroh, by the connection's id and its network name.
    Peer { id: EndpointId, name: &'a str, kind: Kind },
}

/// Answers a Board request here, or sends it on to the Board's machine.
pub async fn handle(endpoint: &Endpoint, paths: &Paths, connections: &Connections, from: Source<'_>, json: &str) -> Response {
    match route(endpoint, paths, connections, from, json).await {
        Ok(json) => Response::Board { json },
        Err(e) => {
            let reply = Reply::Error { error: format!("{e:#}") };
            Response::Board { json: serde_json::to_string(&reply).unwrap_or_default() }
        }
    }
}

async fn route(endpoint: &Endpoint, paths: &Paths, connections: &Connections, from: Source<'_>, json: &str) -> anyhow::Result<String> {
    let Routed { mut ask, signed } = serde_json::from_str(json).context("not a Board request")?;
    let own = own_name(paths, endpoint.id())?;
    // Usage, repositories and abilities decide what Autopilot starts and where:
    // etd reports them, never a shell (Board #236). An agent's own op is only
    // the limit it hit; the Board refuses the rest.
    if matches!((from, &ask.by, &ask.op), (Source::Socket, Caller::You { .. }, Op::Capacity { .. })) {
        bail!("only etd itself reports this machine's usage and abilities");
    }
    let hub = hub(paths).context(
        "no machine keeps the Board: there is no Logbook archive in the network (`etd logbook archive on` on one) and ETD_BOARD is not set",
    )?;
    if hub == own {
        // The agent's machine: this one for the socket, the asker for a
        // machine. A device is the owner, whatever it says, and the app
        // (Board #41). The socket never is the app, whatever it says: an
        // agent can unset CLAUDECODE. Nor is a machine, which an agent there
        // can speak for: only the device's signature on what it sent through
        // that machine says that the app asks (Board #235).
        let (machine, app) = match from {
            Source::Socket | Source::Daemon => (own.as_str(), false),
            Source::Peer { kind: Kind::Device, .. } => {
                ask.by = owner();
                (own.as_str(), true)
            }
            Source::Peer { id, name, kind: Kind::Machine } => {
                if let Some(signed) = &signed {
                    ask = from_device(endpoint, paths, signed, id).await?;
                }
                (name, signed.is_some())
            }
        };
        let here = Here { endpoint, paths, connections, own: &own };
        let reply = gate(&here, ask, machine, app).await;
        if let Source::Peer { name, kind: Kind::Machine, .. } = from {
            came_back(&store(paths), name).await;
        }
        return Ok(serde_json::to_string(&reply)?);
    }
    let signed = match from {
        Source::Socket | Source::Daemon => None,
        Source::Peer { kind: Kind::Device, .. } => {
            ask.by = owner();
            signed
        }
        // One hop only: a machine sends here what it thinks is the Board's machine.
        Source::Peer { kind: Kind::Machine, .. } => bail!("{own} does not keep the Board; {hub} does"),
    };
    let wait = match &ask.op {
        op if starts(op) => FORWARD_START_TIMEOUT,
        Op::Changes { .. } => FORWARD_TIMEOUT + changes::CHANGES_TIMEOUT,
        // Pictures, up to a few MB each way (Board #449).
        Op::Shot { .. } | Op::Change { change: Change::Deliver { delivery: Some(_), .. } | Change::Done { delivery: Some(_), .. }, .. } => {
            FORWARD_START_TIMEOUT
        }
        _ => FORWARD_TIMEOUT,
    };
    // The Board's machine takes the agent's machine (this one) from the connection.
    forward(endpoint, paths, connections, &hub, &serde_json::to_string(&Routed { ask, signed })?, wait).await
}

/// What a device asked through machine `through`, by its signature, once.
async fn from_device(endpoint: &Endpoint, paths: &Paths, signed: &SignedAsk, through: EndpointId) -> anyhow::Result<Ask> {
    let doc = network::load(paths)?.context("no network yet")?;
    let now = config::now_secs();
    let ask = signed.open(&doc.network, &endpoint.id(), &through, now).map_err(anyhow::Error::msg)?;
    let store = store(paths);
    store.ready().await?;
    let mut board = store.board.lock().await;
    // Whatever the app's word decides, now or once the task is in review:
    // saved first, so a copy sent after a restart is refused too.
    let saved = ask.op.owner_only() || matches!(ask.op, Op::Confirm { .. } | Op::Change { .. } | Op::Tell { .. });
    let first = |board: &mut Board| {
        let first = board.first_use(signed, now);
        (first, first)
    };
    if !(if saved { store.mutate(&mut board, first)? } else { first(&mut board).0 }) {
        bail!("this request was here before: nothing changed");
    }
    Ok(ask)
}

/// An op that starts an agent or merges, before the Board's machine answers.
fn starts(op: &Op) -> bool {
    match op {
        Op::Start { .. } | Op::AgentStart { .. } | Op::ReposFix { .. } | Op::Confirm { .. } => true,
        Op::Change { change, .. } => matches!(change, Change::Accept { .. } | Change::Revise { .. }),
        _ => false,
    }
}

async fn forward(
    endpoint: &Endpoint,
    paths: &Paths,
    connections: &Connections,
    hub: &str,
    json: &str,
    wait: Duration,
) -> anyhow::Result<String> {
    let id = crate::local::machine(paths, endpoint.id(), hub)?;
    let asked = async {
        let conn = connections.to(endpoint, id).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(&mut send, &Request::Board { json: json.to_string() }).await?;
        send.finish()?;
        match read_frame::<Response>(&mut recv).await? {
            Some(Response::Board { json }) => Ok(json),
            Some(Response::Error(e)) => bail!("{hub}: {e}"),
            Some(other) => bail!("{hub}: unexpected answer {other:?}"),
            None => bail!("{hub}: no answer (its etd may be older than the Board)"),
        }
    };
    tokio::time::timeout(wait, asked).await.with_context(|| format!("{hub} did not answer in {} s", wait.as_secs()))?
}
