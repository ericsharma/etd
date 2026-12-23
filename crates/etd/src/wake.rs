//! A computer that slept (a laptop with its lid closed).
//!
//! After a sleep, the connections to the other machines look fresh here:
//! tokio and QUIC read a clock that stands still while the computer sleeps.
//! The others kept waiting, and gave up on them. So the first request after
//! a sleep failed ("reset by peer"), at once or after 20 s (measured
//! 2026-12-23). iroh's own check for a sleep reads the same clock, so it
//! never sees one.
//!
//! The system has a second clock, which counts sleep: the difference between
//! the two is the time asleep.
use std::time::Duration;

/// A sleep this long: the other machines may have given up on a connection
/// (`local::IDLE_TIMEOUT` after the last keep-alive, which was sent up to
/// `KEEP_ALIVE` before the sleep).
pub const LONG: Duration = Duration::from_secs(10);

#[cfg(target_os = "macos")]
const CLOCKS: (libc::clockid_t, libc::clockid_t) = (libc::CLOCK_MONOTONIC_RAW, libc::CLOCK_UPTIME_RAW);
#[cfg(not(target_os = "macos"))]
const CLOCKS: (libc::clockid_t, libc::clockid_t) = (libc::CLOCK_BOOTTIME, libc::CLOCK_MONOTONIC);

/// How long this computer has slept, in all, since it started.
pub fn asleep() -> Duration {
    let (counts_sleep, stands_still) = CLOCKS;
    // The one that stands still first: what passes between the two reads
    // must not make the difference negative.
    let awake = read(stands_still);
    read(counts_sleep).saturating_sub(awake)
}

fn read(clock: libc::clockid_t) -> Duration {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec for the call to fill.
    if unsafe { libc::clock_gettime(clock, &mut t) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// The time asleep at the last look.
#[derive(Debug, Default)]
pub struct Look(Option<Duration>);

impl Look {
    /// Whether the computer slept [`LONG`] or more since the last look, with
    /// `asleep` from [`asleep`]. The first look only remembers.
    pub fn slept(&mut self, asleep: Duration) -> bool {
        self.0.replace(asleep).is_some_and(|before| asleep.saturating_sub(before) >= LONG)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_sleep_is_seen_once_and_a_short_one_not() {
        let s = Duration::from_secs;
        let mut look = Look::default();
        assert!(!look.slept(s(36_000)), "asleep before etd started");
        assert!(!look.slept(s(36_000)));
        assert!(!look.slept(s(36_009)), "9 s: the others still wait");
        assert!(!look.slept(s(36_018)), "another 9 s: each one counts alone");
        assert!(look.slept(s(36_028)));
        assert!(!look.slept(s(36_028)), "once");
    }

    #[test]
    fn the_two_clocks_agree_while_awake() {
        let before = asleep();
        std::thread::sleep(Duration::from_millis(50));
        let slept = asleep().saturating_sub(before);
        assert!(slept < Duration::from_millis(40), "{slept:?} asleep in a 50 ms wait");
    }
}
