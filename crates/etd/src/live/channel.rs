//! The agent's side of a live session. etd's Pi extension connects to
//! `<agent dir>/etd/etd.sock` and says JSON lines (`session::Heard`), etd
//! answers with `session::Told`. The folder is this user's alone, so nobody
//! else reaches the socket; and at each connection etd looks which process
//! it is: the kernel's word, not its own. A program that Pi started is
//! another process, so it cannot speak as Pi. This is no sandbox: what runs
//! inside Pi, or as this user with a debugger, can do as Pi does.
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use super::session::{Heard, Hello, Told, ON_THE_WAY};
use super::{place, Attached, Process, Registry};
use crate::logbook::{self, pi, processes};
use crate::server::State;

/// The version of these lines. The extension that etd installs says it too.
const VERSION: u32 = 1;
/// A process started this long before or after it says: still the one.
pub(super) const SLACK: u64 = 2;
/// The longest line of the agent.
const LONGEST: usize = 512 * 1024;
/// The first line has to come, and each line to it has to go, in this time.
const HELLO: Duration = Duration::from_secs(5);
const WRITE: Duration = Duration::from_secs(10);
/// Connections at once.
const MOST: usize = 64;
/// Whether the extension is still installed, and the socket still there.
const LOOK: Duration = Duration::from_secs(10);

/// The agent's first line.
#[derive(Debug, Deserialize)]
struct First {
    v: u32,
    mode: String,
    can: Vec<String>,
    #[serde(default)]
    busy: bool,
    #[serde(flatten)]
    registration: pi::Registration,
}

/// Why an agent is not taken, and whether it can come again later.
struct No(&'static str, bool);

/// Listens while etd's extension is installed for Pi.
pub(super) async fn listen(state: &Arc<State>) {
    let mut said = String::new();
    loop {
        if let Some(path) = pi::socket_file(state.env()).filter(|_| pi::installed(state.env())) {
            match bind(&path).await {
                Ok(Some((listener, inode))) => {
                    info!("live: listening for Pi on {}", path.display());
                    serve(state, &path, listener, inode).await;
                }
                // Another etd of this user has it (a test, say).
                Ok(None) => debug!("live: another etd listens on {}", path.display()),
                Err(e) => {
                    let e = format!("{e:#}");
                    if e != said {
                        warn!("live: {e}");
                        said = e;
                    }
                }
            }
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// None: an etd that runs answers there.
async fn bind(path: &Path) -> anyhow::Result<Option<(UnixListener, u64)>> {
    if UnixStream::connect(path).await.is_ok() {
        return Ok(None);
    }
    let listener = crate::local::listen_private(path)?;
    let inode = std::fs::symlink_metadata(path).with_context(|| format!("look at {}", path.display()))?.ino();
    Ok(Some((listener, inode)))
}

/// Until the extension is removed, or the socket is not this one any more.
/// Every connection ends with it: what the owner took away is off at once.
async fn serve(state: &Arc<State>, path: &Path, listener: UnixListener, inode: u64) {
    let mut talks = JoinSet::new();
    let mut look = tokio::time::interval(LOOK);
    loop {
        tokio::select! {
            (stream, _) = crate::local::accepted("live", || listener.accept()) => {
                if talks.len() < MOST {
                    let state = state.clone();
                    talks.spawn(async move {
                        if let Err(e) = talk(state, stream).await {
                            debug!("live: {e:#}");
                        }
                    });
                }
            }
            Some(_) = talks.join_next() => {}
            _ = look.tick() => {
                let here = std::fs::symlink_metadata(path).is_ok_and(|m| m.ino() == inode);
                let installed = pi::installed(state.env());
                if here && installed {
                    continue;
                }
                info!("live: not listening for Pi any more: {}", if installed { "the socket is gone" } else { "the extension is removed" });
                if here {
                    let _ = std::fs::remove_file(path);
                }
                return;
            }
        }
    }
}

async fn talk(state: Arc<State>, stream: UnixStream) -> anyhow::Result<()> {
    let peer = stream.peer_cred().context("who connects")?;
    let (read, mut write) = stream.into_split();
    let mut lines = Lines::new(read);
    let first = tokio::time::timeout(HELLO, lines.next()).await.context("no first line")??.context("no first line")?;
    let (told, mut to_say) = mpsc::channel(ON_THE_WAY);
    let _ = told.try_send(Told::Welcome { v: VERSION });
    let attached = match admit(&state, peer.uid(), peer.pid(), &first).await {
        Ok((process, hello)) => Registry::attach(&state, process, hello, told).map_err(|e| anyhow::anyhow!("a random id: {e}"))?,
        Err(No(why, again)) => {
            debug!("live: process {:?} not taken: {why}", peer.pid());
            return say(&mut write, &Told::No { why: why.into(), again }).await;
        }
    };
    let saying = async {
        while let Some(told) = to_say.recv().await {
            say(&mut write, &told).await?;
        }
        anyhow::Ok(())
    };
    let hearing = async {
        while let Some(line) = lines.next().await? {
            hear(&state, &attached, &line)?;
        }
        anyhow::Ok(())
    };
    tokio::select! {
        done = saying => done,
        done = hearing => done,
    }
}

fn hear(state: &State, attached: &Attached, line: &[u8]) -> anyhow::Result<()> {
    // Not the line: it has the conversation in it.
    let heard: Heard = serde_json::from_slice(line).map_err(|e| anyhow::anyhow!("a line that is none ({:?})", e.classify()))?;
    // The settings are a file: only where something is shown.
    let redact = matches!(heard, Heard::Text { .. }) || logbook::settings(state.paths()).redacts();
    attached.heard(heard, redact);
    Ok(())
}

async fn say(write: &mut (impl AsyncWriteExt + Unpin), told: &Told) -> anyhow::Result<()> {
    let mut line = serde_json::to_vec(told)?;
    line.push(b'\n');
    tokio::time::timeout(WRITE, write.write_all(&line)).await.context("it does not read")??;
    Ok(())
}

/// Who connects: the process by the kernel, checked as its registration is
/// (logbook/pi.rs).
async fn admit(state: &State, uid: u32, pid: Option<i32>, first: &[u8]) -> Result<(Process, Hello), No> {
    let first: First = serde_json::from_slice(first).map_err(|_| No("bad_hello", false))?;
    if first.v != VERSION {
        return Err(No("version", false));
    }
    let said = first.registration;
    // SAFETY: only reads a number.
    if uid != unsafe { libc::geteuid() } || pid.and_then(|pid| u32::try_from(pid).ok()) != Some(said.pid) {
        return Err(No("not_you", false));
    }
    // Only a Pi with a person at its terminal.
    if first.mode != "tui" {
        return Err(No("mode", false));
    }
    let id = said.session_id.clone().filter(|id| et_proto::logbook::valid_session_id(id)).ok_or(No("no_session_id", false))?;
    let pid = said.pid;
    let process = tokio::task::spawn_blocking(move || processes::one(pid, "pi")).await.ok().flatten();
    let process = process.filter(|p| p.started.abs_diff(said.started) <= SLACK).ok_or(No("not_pi", false))?;
    let (leader, mm_session) = match place(state, pid).await {
        Ok(Some(place)) => place,
        Ok(None) => return Err(No("no_manymux_session", false)),
        Err(e) => {
            debug!("live: {e:#}");
            return Err(No("no_manymux", true));
        }
    };
    let had_file = said.session_file.as_deref().is_some_and(|file| Path::new(file).exists());
    let open = state.logbook().shows(&mm_session, &id, had_file);
    let hello =
        Hello { session_id: id, cwd: said.cwd, mm_session, leaf: said.leaf, can: first.can, busy: first.busy, open, ..Default::default() };
    Ok((Process { agent: "pi", pid, started: process.started, leader, had_file, managed: false }, hello))
}

/// Lines, none longer than `LONGEST`.
struct Lines<R> {
    read: R,
    buf: Vec<u8>,
    /// No line ends before here.
    seen: usize,
}

impl<R: AsyncRead + Unpin> Lines<R> {
    fn new(read: R) -> Self {
        Self { read, buf: Vec::new(), seen: 0 }
    }

    /// None: the end. A last line without its end is not one.
    async fn next(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        loop {
            if let Some(at) = self.buf[self.seen..].iter().position(|&b| b == b'\n') {
                let line = self.buf.drain(..=self.seen + at).collect();
                self.seen = 0;
                return Ok(Some(line));
            }
            self.seen = self.buf.len();
            anyhow::ensure!(self.seen < LONGEST, "a line longer than {LONGEST} bytes");
            if self.read.read_buf(&mut self.buf).await? == 0 {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_have_a_limit() {
        let mut lines = Lines::new(&b"one\n\ntwo\nhalf"[..]);
        let mut all = Vec::new();
        while let Some(line) = lines.next().await.unwrap() {
            all.push(String::from_utf8(line).unwrap());
        }
        assert_eq!(all, ["one\n", "\n", "two\n"]);
        let long = vec![b'x'; LONGEST + 10];
        assert!(Lines::new(&long[..]).next().await.is_err());
    }

    /// `bind`, again while it is answered, as `listen` does. A program that
    /// another test starts has a copy of each descriptor here until its exec,
    /// so a listener that was dropped answers for some ms more (Board #459).
    async fn bind_in_time(path: &Path) -> anyhow::Result<UnixListener> {
        let bound = async {
            loop {
                if let Some((listener, _)) = bind(path).await? {
                    return Ok(listener);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), bound).await.expect("it still answers")
    }

    /// One socket, one etd; one that an etd left behind is taken over.
    #[tokio::test]
    async fn the_socket_is_this_users_alone_and_one_etds() {
        use std::os::fd::AsFd;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("etd/etd.sock");
        let (listener, _) = bind(&path).await.unwrap().expect("free");
        assert!(bind(&path).await.unwrap().is_none(), "it answers");
        let mode = |path: &Path| std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
        // The copy of a program that starts just now: it answers until the
        // last copy is closed, and is taken over then.
        let copy = listener.as_fd().try_clone_to_owned().unwrap();
        drop(listener);
        assert!(bind(&path).await.unwrap().is_none(), "the copy answers");
        let (taken, ()) = tokio::join!(bind_in_time(&path), async { drop(copy) });
        drop(taken.unwrap());
        // In a folder that others can write, no.
        std::fs::set_permissions(path.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let refused = bind_in_time(&path).await.unwrap_err();
        assert!(format!("{refused:#}").contains("not private"), "{refused:#}");
    }
}
