//! Who may spend what: an owner's opt-in for one provider, apart from every
//! approval and quota that Autopilot has for Claude.
use std::collections::BTreeMap;

use et_proto::board::{Board, Who};
use serde::{Deserialize, Serialize};

/// A look at the machine's logins older than this says nothing.
pub const FRESH: u64 = 20 * 60;

/// Millionths of a US dollar for a million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    pub input: u64,
    pub output: u64,
}

impl Price {
    /// Rounded up, in millionths of a dollar.
    pub fn of(&self, input: u64, output: u64) -> u64 {
        (input * self.input + output * self.output).div_ceil(1_000_000)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ceilings {
    pub calls: u32,
    pub secs: u64,
    pub micro_usd: u64,
}

/// The owner lets one model of one provider work on one project's tasks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptIn {
    pub by: Who,
    /// As `Note::shell`: said by a shell, which an agent can be too.
    pub shell: String,
    pub provider: String,
    pub model: String,
    pub project: String,
    pub until: u64,
    pub most: Ceilings,
    /// None: nobody knows what it costs.
    pub price: Option<Price>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Login {
    Works,
    Expired,
}

/// What this machine's own look at Pi found.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Host {
    pub at: u64,
    pub logins: BTreeMap<String, Login>,
    pub running: u32,
    pub slots: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotStarted,
    NoOptIn,
    UnknownPrice,
    OldReport,
    NoLogin,
    Full,
}

/// Whether the worker of task `id`, which the Board has already given it, may
/// start with `provider` and `model`. It names no other model and no other
/// task: what is refused here stays with the owner.
pub fn admit(
    board: &Board,
    id: u32,
    me: &Who,
    (provider, model): (&str, &str),
    opt_ins: &[OptIn],
    host: &Host,
    now: u64,
) -> Result<(Ceilings, Price), Refusal> {
    let task = board.tasks.iter().find(|t| t.id == id && t.status.holder() == Some(me)).ok_or(Refusal::NotStarted)?;
    let fits = |o: &&OptIn| {
        o.by == Who::You
            && o.shell.is_empty()
            && now < o.until
            && (&*o.provider, &*o.model, &*o.project) == (provider, model, &*task.project)
    };
    let opt_in = opt_ins.iter().find(fits).ok_or(Refusal::NoOptIn)?;
    let price = opt_in.price.ok_or(Refusal::UnknownPrice)?;
    if now.saturating_sub(host.at) >= FRESH {
        return Err(Refusal::OldReport);
    }
    if host.logins.get(provider) != Some(&Login::Works) {
        return Err(Refusal::NoLogin);
    }
    if host.running >= host.slots {
        return Err(Refusal::Full);
    }
    // The Board's own budget holds too (0: it has no limit).
    let mut most = opt_in.most;
    if let Some(budget) = &task.budget {
        let least = |ours: u64, boards: u64| if boards == 0 { ours } else { ours.min(boards) };
        most.calls = least(most.calls.into(), budget.limit_calls.into()) as u32;
        most.secs = least(most.secs, budget.limit_secs);
    }
    Ok((most, price))
}
