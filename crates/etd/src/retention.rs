//! What etd keeps does not grow without end: a few minutes after the start,
//! and then every few hours, each part removes what nobody needs any more.
//! Each knows its own files:
//!
//! - an archive's transcripts, only with `etd logbook keep`; what was found
//!   in them, and old reports and meta runs (logbook/mod.rs);
//! - folders and records of moves that never came to their end (moves.rs);
//! - files that wait for a device, after 7 days (inbox.rs);
//! - log lines of delivered files that are gone, and files that a stopped
//!   etd was about to send (files.rs);
//! - old backups of the agents' instruction files (agentcfg.rs) and of
//!   Claude Code's settings, and the hooks' marks (hook/);
//! - checkout slots that no agent used for days (board/slots.rs).
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use tracing::{info, warn};

use crate::config::{self, Paths};
use crate::server::State;

/// In seconds.
pub const DAY: u64 = 24 * 3600;
/// Backups and marks older than this go.
pub(crate) const OLD: u64 = 90 * DAY;

/// Not at once: the start has enough to do.
const FIRST: Duration = Duration::from_secs(5 * 60);
pub(crate) const EVERY: Duration = Duration::from_secs(6 * 3600);

/// The clean-up, until etd stops.
pub async fn run(state: Arc<State>) {
    tokio::time::sleep(FIRST).await;
    loop {
        let now = config::now_secs();
        if let Err(e) = crate::logbook::clean(state.paths(), state.logbook(), now).await {
            warn!("clean-up: the Logbook: {e:#}");
        }
        match crate::inbox::clean(&state, now).await {
            Ok(0) => {}
            Ok(n) => info!("clean-up: files for devices: removed {n}"),
            Err(e) => warn!("clean-up: files for devices: {e:#}"),
        }
        let paths = state.paths().clone();
        if let Err(e) = tokio::task::spawn_blocking(move || clean(&paths, now)).await {
            warn!("clean-up: {e}");
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// A part's clean-up, given the time now: how many it removed.
type Clean = fn(&Paths, u64) -> anyhow::Result<usize>;

fn clean(paths: &Paths, now: u64) {
    let parts: [(&str, Clean); 5] = [
        ("moves", crate::moves::clean),
        ("deliveries", crate::files::clean),
        ("backups of instruction files", crate::agentcfg::clean),
        ("the hooks' files", crate::hook::clean),
        ("checkout slots", crate::board::slots::clean),
    ];
    for (what, clean) in parts {
        match clean(paths, now) {
            Ok(0) => {}
            Ok(n) => info!("clean-up: {what}: removed {n}"),
            Err(e) => warn!("clean-up: {what}: {e:#}"),
        }
    }
}

/// The files and folders in `dir`, by name; none if there is no such folder.
pub(crate) fn entries(dir: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
    all.filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
}

/// Nothing changed `path` (of a folder: the names in it) for `age` seconds.
/// Not one that is gone meanwhile.
pub(crate) fn untouched(path: &Path, age: u64, now: u64) -> bool {
    let changed = std::fs::symlink_metadata(path).and_then(|m| m.modified());
    changed.is_ok_and(|at| at.duration_since(UNIX_EPOCH).is_ok_and(|at| now.saturating_sub(at.as_secs()) > age))
}

/// Removes a file, a link or a folder with all in it. True: it was there.
pub(crate) fn remove(path: &Path) -> std::io::Result<bool> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match removed {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Of backups (Unix seconds, path): all but the newest `keep` and those of
/// the last `OLD` seconds.
pub(crate) fn old_backups(mut all: Vec<(u64, PathBuf)>, keep: usize, now: u64) -> impl Iterator<Item = PathBuf> {
    all.sort_unstable_by(|a, b| b.cmp(a));
    all.into_iter().skip(keep).filter(move |(at, _)| now.saturating_sub(*at) > OLD).map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_backups_stay_and_all_recent_ones() {
        let backup = |day: u64| (day * DAY, PathBuf::from(day.to_string()));
        let gone = |days: &[u64], keep| -> Vec<String> {
            old_backups(days.iter().map(|d| backup(*d)).collect(), keep, 200 * DAY).map(|p| p.display().to_string()).collect()
        };
        assert_eq!(gone(&[3, 1, 199, 2], 2), ["2", "1"]);
        assert!(gone(&[1, 2], 2).is_empty(), "old, but the newest there are");
        assert!(gone(&[195, 196, 197], 1).is_empty(), "recent");
    }

    #[test]
    fn a_link_goes_and_not_what_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let (folder, link) = (dir.path().join("folder"), dir.path().join("link"));
        std::fs::create_dir(&folder).unwrap();
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        assert!(remove(&link).unwrap() && folder.exists());
        assert!(remove(&folder).unwrap() && !remove(&folder).unwrap());
    }
}
