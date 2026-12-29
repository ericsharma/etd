//! Autopilot (et-ios docs/PLAN-autopilot.md): idle machines take Board tasks
//! on their own, inside limits the owner set once. This is the record and its
//! rules, with no I/O: each machine's capacity (its Claude login's usage, its
//! slots, the owner's own activity), the owner's standing approvals, which
//! tasks may run, and the dispatcher's choice. etd (`board::dispatch`) runs
//! the dispatcher on the Board's machine and starts what it picks.
//!
//! `types` has what the Board keeps of it and the answers, `eligible` which
//! tasks may run and where, `dispatch` the choice, `routines` the tasks that
//! come again, `views` what is shown.
mod dispatch;
mod eligible;
mod routines;
#[cfg(test)]
mod tests;
mod types;
mod views;

pub use routines::{NewRoutine, Routine, RoutineView};
pub use types::*;
