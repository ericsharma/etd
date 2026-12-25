//! `etd lock run <name> -- <command>` (Board #143; the rules are et-proto
//! `locks`): one agent at a time on a shared machine resource, like Xcode on
//! mac-mini or a deploy target. Waits in line for the lock on the Board,
//! runs the command, renews the lock while it runs and always gives it back.
//!
//! A lock never stops the command: a Board that cannot be reached is a
//! warning, and the command runs. The command is this process's child, not
//! etd's: a deploy that restarts etd (also the Board's) does not end it, and
//! a beat that fails then is tried again at the next one. A nested run of the
//! same lock (a script that calls another) holds it already (`ETD_LOCKS`), by
//! its short name too: `xcode` inside `mac-mini/xcode` on mac-mini.
//!
//! The Board shows the program, not its arguments: every agent reads it, and
//! a command line can hold a token.
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::board::{Caller, Op, Reply};
use et_proto::locks::{self, LockView, BEAT, POLL};

use crate::board::{ago, ask_as, caller};
use crate::config::Paths;

/// The locks this process and its parents hold, by name, space-separated.
const HELD: &str = "ETD_LOCKS";

/// How long a run that waits goes on waiting while the Board does not
/// answer (a deploy restarts the Board's etd), before the command runs anyway.
const AWAY_MAX: Duration = Duration::from_secs(300);

/// How long the lock is offered back while the Board does not answer; then
/// it lapses at its expiry.
const GIVE_BACK: Duration = Duration::from_secs(30);

pub const USAGE: &str = "\
  etd lock run <name> -- <command> [args…]
                               waits for the lock <name> (one per shared resource, like
                               mac-mini/xcode or trigkey/deploy), runs the command, and gives the
                               lock back when it ends; exits with the command's status. The lock
                               lapses when the holder's session ends, or 3 min after its last
                               beat. A Board that does not answer: a warning, and the command runs
  etd lock [list]              the locks held, and who waits";

pub async fn cli(paths: &Paths, rest: &[&str]) -> anyhow::Result<()> {
    match rest {
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        [] | ["list"] => {
            let Reply::Overview { locks, .. } = ask_as(paths, caller(), Op::Overview).await? else { bail!("not an overview") };
            if locks.is_empty() {
                println!("no locks");
            }
            for line in lines(&locks) {
                println!("{line}");
            }
            Ok(())
        }
        ["run", name, "--", command @ ..] | ["run", name, command @ ..] if !command.is_empty() => {
            locks::name_ok(name).map_err(anyhow::Error::msg)?;
            let command: Vec<String> = command.iter().map(|s| s.to_string()).collect();
            let code = run(paths, name, &command).await?;
            std::process::exit(code)
        }
        _ => bail!("usage:\n{USAGE}"),
    }
}

/// One line for each lock, and one for each run in its line.
pub fn lines(locks: &[LockView]) -> Vec<String> {
    let mut out = vec![];
    for lock in locks {
        match &lock.held {
            Some(h) => {
                let label = if h.label.is_empty() { String::new() } else { format!(" · {}", h.label) };
                out.push(format!("  {:<22} held by {} on {} · {}{label}", lock.name, h.by, h.machine, ago(h.since)));
            }
            None => out.push(format!("  {:<22} free, given to the first in line", lock.name)),
        }
        for (n, w) in lock.waiting.iter().enumerate() {
            out.push(format!("  {:<22} {}. {} on {} waits · since {}", "", n + 1, w.by, w.machine, ago(w.since)));
        }
    }
    out
}

/// Takes the lock, runs `command`, gives the lock back: the command's exit code.
async fn run(paths: &Paths, name: &str, command: &[String]) -> anyhow::Result<i32> {
    // One for the whole run, before the lock is asked for: a signal at any
    // moment from then on is seen, and the lock given back.
    let mut stop = Stop::new();
    let held_above = std::env::var(HELD).unwrap_or_default();
    if held_above.split_whitespace().any(|n| n == name) {
        return exec(command, &held_above, &mut stop).await;
    }
    let by = caller();
    let token = token()?;
    let lock = match take(paths, &by, name, &token, &command[0], &mut stop).await {
        Ok(lock) => lock,
        Err(code) => return Ok(code),
    };
    let mut held: Vec<String> = held_above.split_whitespace().map(String::from).collect();
    held.extend(names(name, lock.as_ref()));
    let beats = lock.is_some().then(|| tokio::spawn(beat(paths.clone(), by.clone(), name.to_string(), token.clone())));
    // A signal that came while the Board gave the lock: nothing runs.
    let code = match stop.within(Duration::from_millis(1)).await {
        Some(code) => Ok(code),
        None => exec(command, &held.join(" "), &mut stop).await,
    };
    if let Some(beats) = beats {
        beats.abort();
        give_back(paths, &by, name, &token).await;
    }
    code
}

/// The names a nested run may ask for the lock `name` by: that one, the full
/// one, and the short one when it is a lock of this machine (`mac-mini/xcode`
/// is `xcode` on mac-mini). The Board's answer says which machine this is.
fn names(name: &str, lock: Option<&LockView>) -> Vec<String> {
    let mut names = vec![name.to_string()];
    let Some(lock) = lock else { return names };
    let here = lock.held.as_ref().map(|h| h.machine.as_str());
    let short = lock.name.split_once('/').filter(|(machine, short)| Some(*machine) == here && !short.contains('/'));
    for other in short.map(|(_, short)| short).into_iter().chain([lock.name.as_str()]) {
        if other != name {
            names.push(other.to_string());
        }
    }
    names
}

/// Waits for the lock: the lock once this run holds it, None when the command
/// runs without it (the Board cannot be reached). An error: a signal came, and
/// the run ends with this code.
async fn take(paths: &Paths, by: &Caller, name: &str, token: &str, label: &str, stop: &mut Stop) -> Result<Option<LockView>, i32> {
    let (mut answered, mut said, mut away) = (false, false, None::<Instant>);
    loop {
        let op = Op::Lock { name: name.into(), token: token.into(), label: label.into(), keep: false };
        match ask_as(paths, by.clone(), op).await {
            Ok(Reply::Lock { held: true, lock }) => {
                if said {
                    eprintln!("etd lock: {} is yours now", lock.name);
                }
                return Ok(Some(lock));
            }
            Ok(Reply::Lock { held: false, lock }) => {
                answered = true;
                away = None;
                if !said {
                    eprintln!("etd lock: waiting for {name}:");
                    for line in lines(std::slice::from_ref(&lock)) {
                        eprintln!("{line}");
                    }
                    said = true;
                }
            }
            Ok(other) => {
                eprintln!("etd lock: warning: the Board answered {other:?}; {name} is not locked, the command runs");
                return Ok(None);
            }
            Err(e) if !answered => {
                let e = format!("{e:#}");
                let e = if e.contains("unknown variant `lock`") { "the Board's etd is older than etd lock".into() } else { e };
                eprintln!("etd lock: warning: {e}; {name} is not locked, the command runs");
                return Ok(None);
            }
            Err(e) => {
                let since = *away.get_or_insert_with(|| {
                    eprintln!("etd lock: the Board does not answer ({e:#}); waiting on, up to {} min", AWAY_MAX.as_secs() / 60);
                    Instant::now()
                });
                if since.elapsed() >= AWAY_MAX {
                    eprintln!(
                        "etd lock: warning: the Board has not answered for {} min; {name} is not locked, the command runs",
                        AWAY_MAX.as_secs() / 60
                    );
                    return Ok(None);
                }
            }
        }
        if let Some(code) = stop.within(Duration::from_secs(POLL)).await {
            // Out of the line, then gone, as a stopped command would be.
            let leave = Op::Unlock { name: name.into(), token: token.into() };
            let _ = tokio::time::timeout(Duration::from_secs(5), ask_as(paths, by.clone(), leave)).await;
            return Err(code);
        }
    }
}

/// Renews the lock every `BEAT` while the command runs. A beat that fails
/// (etd restarts) is tried again at the next; a lock that lapsed is said once.
async fn beat(paths: Paths, by: Caller, name: String, token: String) {
    loop {
        tokio::time::sleep(Duration::from_secs(BEAT)).await;
        let op = Op::Lock { name: name.clone(), token: token.clone(), label: String::new(), keep: true };
        if let Ok(Reply::Lock { held: false, lock }) = ask_as(&paths, by.clone(), op).await {
            let now = match &lock.held {
                Some(h) => format!("{} holds it now", h.by),
                None => "it is free".into(),
            };
            eprintln!("etd lock: warning: {name} lapsed ({now}); the command goes on");
            return;
        }
    }
}

async fn give_back(paths: &Paths, by: &Caller, name: &str, token: &str) {
    let start = Instant::now();
    let mut said = false;
    loop {
        let op = Op::Unlock { name: name.into(), token: token.into() };
        if ask_as(paths, by.clone(), op).await.is_ok() {
            return;
        }
        if start.elapsed() >= GIVE_BACK {
            eprintln!("etd lock: warning: the Board does not answer; {name} lapses within 3 min");
            return;
        }
        if !said {
            eprintln!("etd lock: giving {name} back once the Board answers (up to {} s)…", GIVE_BACK.as_secs());
            said = true;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Runs `command` with `ETD_LOCKS=held`: its exit code (128 + the signal
/// that ended it). SIGTERM and SIGHUP to this process go on to the command,
/// which ends it as it chooses; Ctrl-C reaches it from the terminal.
async fn exec(command: &[String], held: &str, stop: &mut Stop) -> anyhow::Result<i32> {
    let spawned = tokio::process::Command::new(&command[0]).args(&command[1..]).env(HELD, held).spawn();
    let mut child = spawned.with_context(|| format!("{}: cannot run it", command[0]))?;
    let pid = child.id();
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            signal = stop.next() => {
                if let (Some(pid), Some(signal)) = (pid, signal) {
                    unsafe { libc::kill(pid as libc::pid_t, signal) };
                }
            }
        }
    };
    use std::os::unix::process::ExitStatusExt;
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// SIGTERM, SIGHUP and SIGINT to this process: caught, so the lock is given back.
struct Stop {
    term: Option<tokio::signal::unix::Signal>,
    hup: Option<tokio::signal::unix::Signal>,
    int: Option<tokio::signal::unix::Signal>,
}

impl Stop {
    fn new() -> Stop {
        use tokio::signal::unix::{signal, SignalKind};
        Stop {
            term: signal(SignalKind::terminate()).ok(),
            hup: signal(SignalKind::hangup()).ok(),
            int: signal(SignalKind::interrupt()).ok(),
        }
    }

    /// The next signal to pass on to the command: SIGTERM or SIGHUP; None
    /// for Ctrl-C, which the command got from the terminal too.
    async fn next(&mut self) -> Option<i32> {
        async fn recv(s: &mut Option<tokio::signal::unix::Signal>) {
            match s {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = recv(&mut self.term) => Some(libc::SIGTERM),
            () = recv(&mut self.hup) => Some(libc::SIGHUP),
            () = recv(&mut self.int) => None,
        }
    }

    /// Waits `wait`; a signal first: the exit code it stands for.
    async fn within(&mut self, wait: Duration) -> Option<i32> {
        tokio::select! {
            biased;
            signal = self.next() => Some(128 + signal.unwrap_or(libc::SIGINT)),
            () = tokio::time::sleep(wait) => None,
        }
    }
}

/// A run's token: random, so a run gives back only what it holds.
fn token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
