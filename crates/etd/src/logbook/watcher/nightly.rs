//! The nightly report (PLAN-logbook-v2 A6): made by etd itself on an archive.
use std::sync::Arc;
use std::time::Duration;

use et_proto::time::utc;
use tracing::{info, warn};

use super::latest;
use crate::config::{self, Paths};
use crate::logbook::{run, save_settings, settings};
use crate::server::State;
use crate::text;

/// The nightly report: local hour, how often to look, and the wait after a
/// failed one.
const NIGHTLY_HOUR: i64 = 3;
const NIGHTLY_LOOK: Duration = Duration::from_secs(5 * 60);
const NIGHTLY_RETRY: u64 = 3600;

/// The local time zone's offset from UTC at `now`, in seconds.
fn utc_offset(now: u64) -> i64 {
    let t = now as libc::time_t;
    // SAFETY: an all-zero `tm` is valid; localtime_r only writes into it.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

/// The last nightly time (03:00 local) at or before `now`, in Unix seconds.
pub(super) fn last_nightly(now: u64, offset: i64) -> u64 {
    let local = now as i64 + offset;
    let mut at = local.div_euclid(86_400) * 86_400 + NIGHTLY_HOUR * 3600;
    if at > local {
        at -= 86_400;
    }
    (at - offset).max(0) as u64
}

/// No report since the last nightly time: one is due (also after a night
/// the machine was off).
pub(super) fn nightly_due(last_taken: Option<u64>, now: u64, offset: i64) -> bool {
    last_taken.is_none_or(|t| t < last_nightly(now, offset))
}

/// On an archive: the nightly report, as Refresh makes it, unless
/// `etd logbook schedule off`. Runs as long as etd runs.
pub async fn nightly(state: Arc<State>) {
    let mut failed_at = 0;
    loop {
        tokio::time::sleep(NIGHTLY_LOOK).await;
        let s = settings(state.paths());
        let now = config::now_secs();
        if !s.archive || !s.nightly || now < failed_at + NIGHTLY_RETRY {
            continue;
        }
        let taken = latest(&state.paths().logbook()).ok().flatten().map(|r| r.taken);
        if !nightly_due(taken, now, utc_offset(now)) {
            continue;
        }
        info!("logbook: nightly report");
        let run = match state.logbook().watcher.start(&state).await {
            Ok(run) => run,
            Err(e) => {
                warn!("logbook: nightly report: {e:#}");
                failed_at = now;
                continue;
            }
        };
        if !run::ended(run).await {
            failed_at = now;
        }
    }
}

/// `etd logbook schedule [on|off]`.
pub fn schedule_cli(paths: &Paths, on: Option<bool>) -> anyhow::Result<()> {
    let mut s = settings(paths);
    if let Some(on) = on {
        s.nightly = on;
        save_settings(paths, &s)?;
    }
    if !s.archive {
        println!("Nightly report: {} (this machine is not an archive: etd logbook archive on)", if s.nightly { "on" } else { "off" });
        return Ok(());
    }
    if !s.nightly {
        println!("Nightly report: off (etd logbook schedule on)");
        return Ok(());
    }
    let now = config::now_secs();
    let next = last_nightly(now, utc_offset(now)) + 86_400;
    let last = latest(&paths.logbook())?.map(|r| r.taken);
    println!("Nightly report: on, at {NIGHTLY_HOUR:02}:00 local time, made by etd itself (etd logbook schedule off)");
    if nightly_due(last, now, utc_offset(now)) {
        println!("Next: within 5 minutes (none since the last {NIGHTLY_HOUR:02}:00)");
    } else {
        println!("Next: in {}", text::span(next - now));
    }
    match last {
        Some(t) => println!("Last report: {} ({} ago)", utc(t), text::span(now.saturating_sub(t))),
        None => println!("Last report: none yet"),
    }
    Ok(())
}
