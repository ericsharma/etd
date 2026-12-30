//! What the owner sees of Autopilot.
use super::eligible::Room;
use super::types::*;
use crate::abilities::Abilities;
use crate::board::Board;

impl Board {
    pub fn machine_views(&self, now: u64) -> Vec<MachineView> {
        self.autopilot
            .machines
            .iter()
            .map(|(machine, cap)| {
                let (paused_until, why) = match self.room(machine, now) {
                    Room::Paused { until, why } => (Some(until).filter(|u| *u > 0), why),
                    Room::No(why) => (None, why),
                    Room::Free(_) | Room::Full => (None, String::new()),
                };
                let no_login = cap.error == NO_LOGIN && cap.five_hour.is_none() && cap.weekly.is_none();
                let abilities_text = cap.abilities.as_ref().map(Abilities::line).unwrap_or_default();
                let ceilings = self.ceilings(machine);
                MachineView {
                    machine: machine.clone(),
                    slots: if no_login { 0 } else { self.slots(machine) },
                    running: self.running_on(machine),
                    five_hour: cap.five_hour.clone(),
                    weekly: cap.weekly.clone(),
                    paused_until,
                    why,
                    abilities: cap.abilities.clone(),
                    abilities_text,
                    five_hour_ceiling: ceilings.five_hour,
                    weekly_ceiling: ceilings.weekly,
                }
            })
            .collect()
    }

    pub fn approval_views(&self, now: u64) -> Vec<ApprovalView> {
        self.autopilot
            .approvals
            .iter()
            .filter(|a| a.valid(now))
            .map(|a| ApprovalView {
                id: a.id,
                project: a.project.clone(),
                for_: a.for_.clone(),
                per_day: a.per_day,
                until: a.until,
                used_today: a.used_today(now),
                on: a.on.clone(),
            })
            .collect()
    }

    pub fn summary(&self, now: u64) -> Summary {
        let running = self.tasks.iter().filter(|t| t.budget.is_some() && t.status.holder().is_some()).count();
        let free = if self.autopilot.on {
            self.autopilot
                .machines
                .keys()
                .map(|m| match self.room(m, now) {
                    Room::Free(n) => n as usize,
                    _ => 0,
                })
                .sum()
        } else {
            0
        };
        Summary { on: self.autopilot.on, running, free }
    }
}
