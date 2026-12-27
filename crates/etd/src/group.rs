//! Children in their own process group, stopped with all they started.
//!
//! A command etd runs can start others: `/bin/sh -c` a git, git an ssh, a
//! login profile a daemon. Killing only the first one leaves the rest
//! running, holding `.git/index.lock` or finishing a copy after a rollback
//! (Board #263). So each runs in a process group of its own and is stopped as
//! one: on its time limit SIGTERM, then SIGKILL after a grace; dropped before
//! its end (its caller gave up), SIGKILL at once.
use std::future::Future;
use std::io;
use std::process::{ExitStatus, Output};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use crate::lock::Stop;

/// How long a stopped group usually has between SIGTERM and SIGKILL.
pub const GRACE: Duration = Duration::from_secs(2);

/// A child that leads its own process group. Until it ends on its own
/// (`wait`) or is stopped (`stop`), dropping it kills the whole group.
pub struct Group {
    child: Child,
    /// The group's id (the child's pid) while the child is not reaped: until
    /// then no other process can have it.
    id: Option<libc::pid_t>,
}

impl Group {
    pub fn spawn(cmd: &mut Command) -> io::Result<Group> {
        let child = cmd.process_group(0).kill_on_drop(true).spawn()?;
        let id = child.id().map(|pid| pid as libc::pid_t);
        Ok(Group { child, id })
    }

    /// The child's pid, until it is known to have ended.
    pub fn id(&self) -> Option<u32> {
        self.id.map(|id| id as u32)
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Waits for the child to end. What it started and left running stays:
    /// it ended on its own.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.id = None;
        Ok(status)
    }

    /// Gives it `input`, and waits for its end: its output, of the pipes it
    /// has, and whether it took the input. More than `most` bytes on one pipe
    /// is an error, and then it still runs: `stop` or drop it.
    pub async fn output(&mut self, input: &[u8], most: u64) -> io::Result<(Output, io::Result<()>)> {
        let (stdin, stdout, stderr) = (self.child.stdin.take(), self.child.stdout.take(), self.child.stderr.take());
        let write = async {
            let Some(mut stdin) = stdin else { return Ok(Ok(())) };
            Ok(stdin.write_all(input).await)
        };
        // The pipes first: until they close, the child is not reaped and the
        // group id stays its own.
        let (took, stdout, stderr) = tokio::try_join!(write, read_all(stdout, most), read_all(stderr, most))?;
        Ok((Output { status: self.wait().await?, stdout, stderr }, took))
    }

    /// SIGTERM to the group, and SIGKILL to what is left of it after `grace`.
    pub async fn stop(&mut self, grace: Duration) {
        let Some(id) = self.id else {
            return;
        };
        signal(id, libc::SIGTERM);
        let ended = async {
            let _ = self.child.wait().await;
            // The group outlives its leader while what it started runs.
            while signal(id, 0) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if tokio::time::timeout(grace, ended).await.is_err() {
            signal(id, libc::SIGKILL);
            // Reaped here, else by tokio once dropped.
            let _ = tokio::time::timeout(Duration::from_secs(1), self.child.wait()).await;
        }
        self.id = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            signal(id, libc::SIGKILL);
        }
    }
}

/// Sends `sig` to the group `id`; true when the group has a process.
fn signal(id: libc::pid_t, sig: libc::c_int) -> bool {
    // SAFETY: a plain system call.
    unsafe { libc::killpg(id, sig) == 0 }
}

/// `cmd`'s output, of the pipes it sets. After `limit` the group is stopped
/// (`Group::stop`) and the error is `TimedOut`.
pub async fn run_with_group_timeout(cmd: &mut Command, limit: Duration, grace: Duration) -> io::Result<Output> {
    let output = run_until(cmd, tokio::time::sleep(limit), grace).await?;
    output.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, format!("no end in {limit:?}: stopped")))
}

/// `cmd`'s output, of the pipes it sets. None: `stop` ended first, and the
/// group was stopped (`Group::stop`).
pub async fn run_until(cmd: &mut Command, stop: impl Future<Output = ()>, grace: Duration) -> io::Result<Option<Output>> {
    let mut group = Group::spawn(cmd)?;
    let ran = tokio::select! {
        ran = group.output(&[], u64::MAX) => Some(ran.map(|(output, _)| output)),
        () = stop => None,
    };
    if ran.is_none() {
        group.stop(grace).await;
    }
    ran.transpose()
}

/// `run`, the work of a command in a terminal. What the terminal sends (Ctrl-C,
/// SIGHUP when it closes) does not reach the groups that `run` waits for. So on
/// that, and on SIGTERM, `run` is dropped, which kills them, and this process
/// ends with the signal's exit code.
pub async fn unless_ended<T>(run: impl Future<Output = T>) -> T {
    let mut stop = Stop::new();
    let signal = tokio::select! {
        done = run => return done,
        signal = stop.next() => signal,
    };
    std::process::exit(128 + signal.unwrap_or(libc::SIGINT))
}

async fn read_all(pipe: Option<impl AsyncRead + Unpin>, most: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(most.saturating_add(1)).read_to_end(&mut bytes).await?;
    }
    if bytes.len() as u64 > most {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, format!("it wrote more than {most} bytes")));
    }
    Ok(bytes)
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;
    use std::time::Duration;

    /// A limit that ends a new test script after it began: macOS can take over
    /// a second to start one.
    pub const STARTED: Duration = Duration::from_secs(3);

    /// The process id a test script wrote to `path` (`echo $! > path`).
    pub async fn pid_in(path: &Path) -> i32 {
        for _ in 0..2000 {
            if let Some(pid) = std::fs::read_to_string(path).ok().filter(|s| s.ends_with('\n')).and_then(|s| s.trim().parse().ok()) {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no process id in {}: its script did not get so far", path.display());
    }

    /// `pid` ends within 5 s. Killed, an orphan is a zombie until init or
    /// launchd reaps it.
    pub async fn ends(pid: i32) -> bool {
        for _ in 0..100 {
            // SAFETY: signal 0 only asks whether the process is there.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::time::Instant;

    use super::testing::{ends, pid_in};
    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd
    }

    #[tokio::test]
    async fn output_of_a_command_that_ends() {
        let out = run_with_group_timeout(&mut sh("echo out; echo err >&2; exit 3"), Duration::from_secs(20), GRACE).await.unwrap();
        assert_eq!((out.status.code(), &out.stdout[..], &out.stderr[..]), (Some(3), &b"out\n"[..], &b"err\n"[..]));
    }

    /// One that ignores SIGTERM gets SIGKILL after the grace, and so does
    /// what it started.
    #[tokio::test]
    async fn sigkill_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("trap '' TERM; sleep 60 & echo $! > {}; wait", pidfile.display());
        let begun = Instant::now();
        let e = run_with_group_timeout(&mut sh(&script), Duration::from_millis(300), Duration::from_millis(300)).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(begun.elapsed() < Duration::from_secs(10));
        let pid = pid_in(&pidfile).await;
        assert!(ends(pid).await, "sleep {pid} still runs");
    }

    /// One that ends on its own may leave something running on purpose (a
    /// daemon it started): that stays.
    #[tokio::test]
    async fn what_an_ended_command_left_running_stays() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("sleep 60 >/dev/null 2>&1 & echo $! > {}", pidfile.display());
        run_with_group_timeout(&mut sh(&script), Duration::from_secs(20), GRACE).await.unwrap();
        let pid = pid_in(&pidfile).await;
        // SAFETY: signal 0 only asks whether the process is there.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "sleep {pid} was stopped");
        // SAFETY: a plain system call, to the process this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}
