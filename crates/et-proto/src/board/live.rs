//! The Live Activities on the owner's phones (T6, PLAN-board 6.1).
use serde::{Deserialize, Serialize};

use super::{Board, Status, GONE, WAKEABLE};

/// A Live Activity on the owner's phones for one agent (T6, PLAN-board 6.1):
/// what was last sent for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Live {
    pub started: u64,
    pub state: String,
    /// `#<id> <title>` of the task it does, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
    /// When `state` began.
    pub since: u64,
}

/// One Live Activity push: etd runs `$ETD_ACTIVITY_COMMAND` with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    /// `start`, `update` or `end`.
    pub event: &'static str,
    /// `<machine>/<session>`.
    pub agent: String,
    pub project: String,
    pub state: String,
    pub task: String,
    pub since: u64,
}

impl ActivityEvent {
    /// `(machine, session)` of the agent.
    pub fn parts(&self) -> (&str, &str) {
        self.agent.split_once('/').unwrap_or(("", &self.agent))
    }
}

/// iOS ends a Live Activity after this long.
pub const LIVE_MAX: u64 = 8 * 3600;
/// A done or idle agent's Live Activity ends after this long.
pub const LIVE_DONE: u64 = 30 * 60;
/// The states that start a Live Activity.
const LIVE_STATES: [&str; 2] = ["working", "needs-you"];

impl Board {
    /// The Live Activity pushes that bring the owner's phones in line with
    /// the agents' states (PLAN-board 6.1); `live` keeps what was sent. The
    /// Board's machine runs it after each request and once a minute.
    pub fn live_events(&mut self, now: u64) -> Vec<ActivityEvent> {
        let mut events = vec![];
        for (name, agent) in &self.agents {
            if self.live.get(name).is_some_and(|l| now.saturating_sub(l.started) >= LIVE_MAX) {
                self.live.remove(name); // iOS has ended it
            }
            let task = self
                .tasks
                .iter()
                .find(|t| matches!(&t.status, Status::Doing { by, .. } if by.to_string() == *name))
                .map(|t| format!("#{} {}", t.id, t.title))
                .unwrap_or_default();
            let state = agent.state.as_str();
            let event = |event, task: &str, since| ActivityEvent {
                event,
                agent: name.clone(),
                project: agent.project.clone(),
                state: state.to_string(),
                task: task.to_string(),
                since,
            };
            match self.live.get_mut(name) {
                None if LIVE_STATES.contains(&state) => {
                    self.live.insert(name.clone(), Live { started: now, state: state.into(), task: task.clone(), since: now });
                    events.push(event("start", &task, now));
                }
                None => {}
                Some(live) => {
                    let same = live.state == state;
                    let since = if same { live.since } else { now };
                    if state == GONE || (same && WAKEABLE.contains(&state) && now.saturating_sub(since) >= LIVE_DONE) {
                        events.push(event("end", &task, since));
                        self.live.remove(name);
                    } else if !state.is_empty() && (!same || live.task != task) {
                        *live = Live { started: live.started, state: state.into(), task: task.clone(), since };
                        events.push(event("update", &task, since));
                    }
                }
            }
        }
        events
    }
}
