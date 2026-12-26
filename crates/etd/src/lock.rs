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
//! a command line can hold a token. `--label` says instead what the run is.
//! `--fail-closed` is for a command that must not run unlocked (a deploy): a
//! Board that cannot be reached ends the run, and the command does not start.
//! `--wait-timeout` gives up on the line after that long.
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

/// The exit code when the command does not run: `--fail-closed` without the
/// lock, or `--wait-timeout` over (sysexits' EX_TEMPFAIL: try again later).
const NOT_RUN: i32 = 75;

/// The longest label: what the Board keeps.
const LABEL_MAX: usize = 80;

pub const USAGE: &str = "\
  etd lock run [--label <text>] [--fail-closed] [--wait-timeout <time>] <name> -- <command> [args…]
                               waits for the lock <name> (one per shared resource, like
                               mac-mini/xcode or trigkey/deploy), runs the command, and gives the
                               lock back when it ends; exits with the command's status. The lock
                               lapses when the holder's session ends, or 3 min after its last
                               beat. A Board that does not answer: a warning, and the command runs.
                               --label: what the Board shows for the run (else the program's name;
                               never its arguments). --fail-closed: without the lock (no Board)
                               the command does not run, exit 75. --wait-timeout 10m (or 90s, 1h):
                               waits no longer for the lock; then exit 75, the command not run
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
        ["run", args @ ..] => {
            let words = Run::parse(args).map_err(|e| anyhow::anyhow!("{e}\nusage:\n{USAGE}"))?;
            let code = run(paths, &words).await?;
            std::process::exit(code)
        }
        _ => bail!("usage:\n{USAGE}"),
    }
}

/// `etd lock run`'s words.
#[derive(Debug, PartialEq)]
struct Run {
    name: String,
    /// For the Board; empty: the program's name.
    label: String,
    fail_closed: bool,
    wait: Option<Duration>,
    command: Vec<String>,
}

impl Run {
    fn parse(args: &[&str]) -> Result<Run, String> {
        let (mut label, mut fail_closed, mut wait) = (String::new(), false, None);
        let mut args = args.iter().copied();
        let name = loop {
            match args.next() {
                Some("--label") => label = args.next().ok_or("--label: no text")?.to_string(),
                Some("--fail-closed") => fail_closed = true,
                Some("--wait-timeout") => {
                    let text = args.next().ok_or("--wait-timeout: no time")?;
                    wait = Some(duration(text).ok_or_else(|| format!("--wait-timeout {text}: not a time like 90s, 10m or 1h"))?);
                }
                Some(flag) if flag.starts_with("--") => return Err(format!("{flag}: not an option of etd lock run")),
                Some(name) => break name,
                None => return Err("no lock name".into()),
            }
        };
        locks::name_ok(name)?;
        if label.chars().count() > LABEL_MAX || label.chars().any(char::is_control) {
            return Err(format!("--label: at most {LABEL_MAX} characters, on one line"));
        }
        let mut command: Vec<String> = args.map(String::from).collect();
        if command.first().is_some_and(|a| a == "--") {
            command.remove(0);
        }
        if command.is_empty() {
            return Err("no command".into());
        }
        Ok(Run { name: name.into(), label, fail_closed, wait, command })
    }

    /// What the Board shows.
    fn label(&self) -> &str {
        if self.label.is_empty() {
            &self.command[0]
        } else {
            &self.label
        }
    }
}

/// `90`, `90s`, `10m` or `1h`.
fn duration(text: &str) -> Option<Duration> {
    let (n, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => text.split_at(at),
        None => (text, "s"),
    };
    let n: u64 = n.parse().ok()?;
    let secs = match unit {
        "s" => n,
        "m" => n.checked_mul(60)?,
        "h" => n.checked_mul(3600)?,
        _ => return None,
    };
    Some(Duration::from_secs(secs))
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

/// Takes the lock, runs the command, gives the lock back: the command's exit code.
async fn run(paths: &Paths, run: &Run) -> anyhow::Result<i32> {
    let (name, command) = (run.name.as_str(), run.command.as_slice());
    // One for the whole run, before the lock is asked for: a signal at any
    // moment from then on is seen, and the lock given back.
    let mut stop = Stop::new();
    let held_above = std::env::var(HELD).unwrap_or_default();
    if held_above.split_whitespace().any(|n| n == name) {
        return exec(command, &held_above, &mut stop).await;
    }
    let by = caller();
    let token = token()?;
    let lock = match take(paths, &by, run, &token, &mut stop).await {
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
/// runs without it (the Board cannot be reached). An error: the command does
/// not run, and the run ends with this code (a signal came, `--fail-closed`
/// without the lock, `--wait-timeout` over).
async fn take(paths: &Paths, by: &Caller, run: &Run, token: &str, stop: &mut Stop) -> Result<Option<LockView>, i32> {
    let name = run.name.as_str();
    let (mut answered, mut said, mut away) = (false, false, None::<Instant>);
    let start = Instant::now();
    // Without the lock: the command runs, or with --fail-closed ends the run.
    let unlocked = |why: &str| {
        if run.fail_closed {
            eprintln!("etd lock: {why}; {name} is not locked, and with --fail-closed the command does not run");
            Err(NOT_RUN)
        } else {
            eprintln!("etd lock: warning: {why}; {name} is not locked, the command runs");
            Ok(None)
        }
    };
    loop {
        let op = Op::Lock { name: name.into(), token: token.into(), label: run.label().into(), keep: false };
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
            Ok(other) => return unlocked(&format!("the Board answered {other:?}")),
            Err(e) if !answered => {
                let e = format!("{e:#}");
                let e = if e.contains("unknown variant `lock`") { "the Board's etd is older than etd lock".into() } else { e };
                return unlocked(&e);
            }
            Err(e) => {
                let since = *away.get_or_insert_with(|| {
                    eprintln!("etd lock: the Board does not answer ({e:#}); waiting on, up to {} min", AWAY_MAX.as_secs() / 60);
                    Instant::now()
                });
                if since.elapsed() >= AWAY_MAX {
                    return unlocked(&format!("the Board has not answered for {} min", AWAY_MAX.as_secs() / 60));
                }
            }
        }
        let mut poll = Duration::from_secs(POLL);
        if let Some(wait) = run.wait {
            let left = wait.saturating_sub(start.elapsed());
            if left.is_zero() {
                eprintln!("etd lock: waited {} s for {name} (--wait-timeout); the command does not run", wait.as_secs());
                leave(paths, by, name, token).await;
                return Err(NOT_RUN);
            }
            poll = poll.min(left);
        }
        if let Some(code) = stop.within(poll).await {
            // Out of the line, then gone, as a stopped command would be.
            leave(paths, by, name, token).await;
            return Err(code);
        }
    }
}

/// Out of the line for `name`, or gives it back if the Board gave it meanwhile.
async fn leave(paths: &Paths, by: &Caller, name: &str, token: &str) {
    let leave = Op::Unlock { name: name.into(), token: token.into() };
    let _ = tokio::time::timeout(Duration::from_secs(5), ask_as(paths, by.clone(), leave)).await;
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

/// SIGTERM, SIGHUP and SIGINT to this process: caught, so it can clean up (give
/// the lock back) before it ends.
pub(crate) struct Stop {
    term: Option<tokio::signal::unix::Signal>,
    hup: Option<tokio::signal::unix::Signal>,
    int: Option<tokio::signal::unix::Signal>,
}

impl Stop {
    pub(crate) fn new() -> Stop {
        use tokio::signal::unix::{signal, SignalKind};
        Stop {
            term: signal(SignalKind::terminate()).ok(),
            hup: signal(SignalKind::hangup()).ok(),
            int: signal(SignalKind::interrupt()).ok(),
        }
    }

    /// The next signal to pass on to the command: SIGTERM or SIGHUP; None
    /// for Ctrl-C, which the command got from the terminal too.
    pub(crate) async fn next(&mut self) -> Option<i32> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &str) -> Result<Run, String> {
        Run::parse(&args.split(' ').collect::<Vec<_>>())
    }

    #[test]
    fn run_takes_a_label_fail_closed_and_a_wait() {
        let run = parse("--label deploy-web --fail-closed --wait-timeout 10m trigkey/deploy -- nixos-rebuild switch").unwrap();
        assert_eq!(
            run,
            Run {
                name: "trigkey/deploy".into(),
                label: "deploy-web".into(),
                fail_closed: true,
                wait: Some(Duration::from_secs(600)),
                command: vec!["nixos-rebuild".into(), "switch".into()],
            }
        );
        assert_eq!(run.label(), "deploy-web");
        // As before: no options, with or without `--`; the Board shows the program.
        let plain = parse("xcode xcodebuild -scheme App").unwrap();
        assert_eq!((plain.label(), plain.fail_closed, plain.wait), ("xcodebuild", false, None));
        assert_eq!(parse("xcode -- xcodebuild -scheme App").unwrap(), plain);
        // Only the first `--` is etd's.
        assert_eq!(parse("xcode -- -- x").unwrap().command, ["--", "x"]);
    }

    #[test]
    fn run_refuses_what_it_cannot_use() {
        assert!(parse("--label").is_err());
        assert!(parse("--wait-timeout soon xcode make").is_err());
        assert!(parse("--force xcode make").is_err());
        assert!(parse("xcode").is_err(), "no command");
        assert!(parse("xcode --").is_err(), "no command");
        assert!(parse("mac;mini make").is_err(), "not a lock name");
        assert!(Run::parse(&["--label", "two\nlines", "xcode", "make"]).is_err());
        assert!(Run::parse(&["--label", &"x".repeat(81), "xcode", "make"]).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(duration("90"), Some(Duration::from_secs(90)));
        assert_eq!(duration("90s"), Some(Duration::from_secs(90)));
        assert_eq!(duration("10m"), Some(Duration::from_secs(600)));
        assert_eq!(duration("1h"), Some(Duration::from_secs(3600)));
        for bad in ["", "m", "10d", "1.5h", "-1"] {
            assert_eq!(duration(bad), None, "{bad}");
        }
    }

    /// No etd here: the Board cannot be reached. The command runs, unless
    /// `--fail-closed` says it must not.
    #[tokio::test]
    async fn fail_closed_does_not_run_without_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().to_path_buf());
        let by = Caller::You { project: String::new() };
        let mut stop = Stop::new();
        let open = parse("deploy true").unwrap();
        assert_eq!(take(&paths, &by, &open, "t", &mut stop).await.map(|l| l.is_some()), Ok(false), "runs unlocked");
        let closed = parse("--fail-closed deploy true").unwrap();
        assert_eq!(take(&paths, &by, &closed, "t", &mut stop).await.map(|l| l.is_some()), Err(NOT_RUN));
    }
}
