//! Files: the endpoint key, paired devices, pending pairings, and status.
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use iroh::{EndpointAddr, EndpointId, RelayUrl, SecretKey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

/// Where etd keeps its files.
#[derive(Debug, Clone)]
pub struct Paths {
    /// `secret.key`, `clients.json`.
    pub config: PathBuf,
    /// `pending/`, `status.json`.
    pub state: PathBuf,
    /// `logbook/` (an archive's transcripts).
    pub data: PathBuf,
}

impl Paths {
    /// `$ETD_HOME` for all, else the platform directories + `etd`
    /// (Linux: `~/.config/etd`, `~/.local/state/etd`, `~/.local/share/etd`;
    /// macOS: all in `~/Library/Application Support/etd`).
    pub fn from_env() -> anyhow::Result<Self> {
        if let Some(dir) = std::env::var_os("ETD_HOME") {
            return Ok(Self::at(PathBuf::from(dir)));
        }
        let config = dirs::config_dir().context("no config directory")?.join("etd");
        let state = dirs::state_dir().map(|d| d.join("etd")).unwrap_or_else(|| config.clone());
        let data = dirs::data_dir().map(|d| d.join("etd")).unwrap_or_else(|| config.clone());
        Ok(Self { config, state, data })
    }

    pub fn at(dir: PathBuf) -> Self {
        Self { config: dir.clone(), state: dir.clone(), data: dir }
    }

    /// Logbook settings of this machine (`etd logbook archive on`).
    pub fn logbook_settings(&self) -> PathBuf {
        self.config.join("logbook.json")
    }

    /// The Board, on the machine that keeps it (`crate::board`).
    pub fn board(&self) -> PathBuf {
        self.data.join("board.json")
    }

    /// What the Logbook capture sends, for `etd logbook`.
    pub fn logbook_status(&self) -> PathBuf {
        self.state.join("logbook-status.json")
    }

    /// Transcripts replaced under the Logbook capture, and the session id
    /// each now goes to the archives as (`<id>-r2`, …).
    pub fn logbook_rekeyed(&self) -> PathBuf {
        self.state.join("logbook-rekeyed.json")
    }

    /// An archive's transcripts, one folder per machine, and `index.json`.
    pub fn logbook(&self) -> PathBuf {
        self.data.join("logbook")
    }

    pub fn key(&self) -> PathBuf {
        self.config.join("secret.key")
    }

    /// Paired devices before the network existed; moved into it once.
    pub fn clients(&self) -> PathBuf {
        self.config.join("clients.json")
    }

    /// The signed network document.
    pub fn network(&self) -> PathBuf {
        self.config.join("network.json")
    }

    /// The network key's secret half (machines only).
    pub fn network_key(&self) -> PathBuf {
        self.config.join("network.key")
    }

    /// The network's key changes, oldest first, to send to machines that
    /// missed one.
    pub fn rotations(&self) -> PathBuf {
        self.config.join("rotations.json")
    }

    /// Held while the network document is read, changed and written.
    pub fn network_lock(&self) -> PathBuf {
        self.config.join("network.lock")
    }

    pub fn pending(&self) -> PathBuf {
        self.state.join("pending")
    }

    pub fn status(&self) -> PathBuf {
        self.state.join("status.json")
    }

    /// `etd proxy`'s password (`crate::proxy`), mode 0600.
    pub fn proxy_password(&self) -> PathBuf {
        self.state.join("proxy-password")
    }

    /// What `etd expose` opens to members (`crate::expose`).
    pub fn expose(&self) -> PathBuf {
        self.state.join("expose.json")
    }

    /// The paths that worked to each member (`crate::hints`).
    pub fn hints(&self) -> PathBuf {
        self.state.join("hints.json")
    }

    /// One JSON line per delivery of files to this machine (`Shared`).
    pub fn deliveries(&self) -> PathBuf {
        self.state.join("deliveries.jsonl")
    }

    /// Held by the running daemon, so a second etd with these files stops.
    pub fn daemon_lock(&self) -> PathBuf {
        self.state.join("etd.lock")
    }
}

/// The running daemon's hold on its files. Released when the process ends,
/// however it ends.
pub struct DaemonLock {
    _file: fs::File,
}

impl DaemonLock {
    /// Fails if another etd runs with the same files (the same iroh key).
    pub fn take(paths: &Paths) -> anyhow::Result<Self> {
        use std::os::fd::AsRawFd;
        fs::create_dir_all(&paths.state)?;
        let path = paths.daemon_lock();
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&path)?;
        // SAFETY: flock on a file descriptor we own; it is released on close.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let other = running_status(paths).ok().flatten();
            let who = other.map(|s| format!(" (pid {}, {})", s.pid, s.exe.as_deref().unwrap_or("?"))).unwrap_or_default();
            bail!("another etd already runs with {}{who}; stop it first", paths.state.display());
        }
        Ok(Self { _file: file })
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Loads the 32-byte key at `path`, or makes one (mode 0600).
pub fn load_or_create_key(path: &Path) -> anyhow::Result<SecretKey> {
    match fs::read(path) {
        Ok(bytes) => {
            let bytes: [u8; 32] = bytes.try_into().ok().with_context(|| format!("{}: not a 32-byte key", path.display()))?;
            if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
                bail!("{}: key is readable by others; run chmod 600", path.display());
            }
            Ok(SecretKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let key = SecretKey::generate();
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
            file.write_all(&key.to_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Reads JSON. A missing file is `None`.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Writes through a temporary file, so a reader never sees half a file.
/// The temporary name is this write's own: two writers (the daemon and a
/// CLI run) never share one.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{}-{n}.tmp", std::process::id()));
    let written = fs::write(&tmp, serde_json::to_vec_pretty(value)?).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// An exclusive `flock` on `<path>.lock`, held until dropped: for files
/// that the daemon and a CLI command both read, change and write.
#[derive(Debug)]
pub struct FileLock {
    _file: fs::File,
}

impl FileLock {
    /// Waits for the lock.
    pub fn take(path: &Path) -> anyhow::Result<Self> {
        Self::flock(path, libc::LOCK_EX)?.context("flock")
    }

    /// The lock, or None if someone holds it.
    pub fn try_take(path: &Path) -> anyhow::Result<Option<Self>> {
        Self::flock(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    fn flock(path: &Path, how: libc::c_int) -> anyhow::Result<Option<Self>> {
        use std::os::unix::io::AsRawFd;
        let lock = path.with_extension("lock");
        if let Some(dir) = lock.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock)?;
        // SAFETY: flock on a descriptor we own; released when it closes.
        if unsafe { libc::flock(file.as_raw_fd(), how) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(e).with_context(|| format!("lock {}", lock.display()));
        }
        Ok(Some(Self { _file: file }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Client {
    pub id: EndpointId,
    pub name: String,
    /// Unix seconds.
    #[serde(default)]
    pub paired: u64,
}

/// Paired devices. A missing file is an empty list.
pub fn load_clients(paths: &Paths) -> anyhow::Result<Vec<Client>> {
    Ok(read_json(&paths.clients())?.unwrap_or_default())
}

pub fn save_clients(paths: &Paths, clients: &[Client]) -> anyhow::Result<()> {
    write_json(&paths.clients(), &clients)
}

/// Adds or renames a device.
pub fn add_client(paths: &Paths, id: EndpointId, name: &str) -> anyhow::Result<()> {
    let mut clients = load_clients(paths)?;
    clients.retain(|c| c.id != id);
    clients.push(Client { id, name: name.into(), paired: now_secs() });
    save_clients(paths, &clients)
}

/// Removes devices whose name or id (or id prefix of 8+ characters) is
/// `who`. Returns the removed ones.
pub fn remove_clients(paths: &Paths, who: &str) -> anyhow::Result<Vec<Client>> {
    let clients = load_clients(paths)?;
    let matches = |c: &Client| c.name == who || (who.len() >= 8 && c.id.to_string().starts_with(who));
    let (removed, kept): (Vec<_>, Vec<_>) = clients.into_iter().partition(matches);
    if !removed.is_empty() {
        save_clients(paths, &kept)?;
    }
    Ok(removed)
}

/// What the running daemon writes for `etd status` and `etd pair`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub version: String,
    pub host_name: String,
    pub addr: EndpointAddr,
    pub tmux: String,
    /// Names of connected devices.
    pub connected: Vec<String>,
    /// Unix seconds.
    pub updated: u64,
    /// The running program, to tell who manages it (`etd status --json`).
    #[serde(default)]
    pub exe: Option<String>,
    /// The daemon's own relays (`$ETD_RELAYS`); empty: n0's.
    #[serde(default)]
    pub relays: Vec<RelayUrl>,
    /// LAN forwarding rules (`$ETD_FORWARD`); empty: off.
    #[serde(default)]
    pub forward: Vec<String>,
    /// The rules of `etd expose` (`expose.json`); allowed too.
    #[serde(default)]
    pub exposed: Vec<String>,
    /// `etd proxy` (`$ETD_PROXY`), described; None: off.
    #[serde(default)]
    pub proxy: Option<String>,
}

/// This machine's own relays, from `$ETD_RELAYS` (URLs separated by commas
/// or spaces). Unset or empty: n0's relays and n0's address lookup.
pub fn relays_from_env() -> anyhow::Result<Vec<RelayUrl>> {
    et_proto::relays::parse(&std::env::var("ETD_RELAYS").unwrap_or_default()).context("ETD_RELAYS")
}

/// A fixed UDP port for the daemon (`$ETD_PORT`); None: a random one. With a
/// port, etd also asks the router to forward it (UPnP, NAT-PMP, PCP), so
/// members outside the LAN reach this machine directly, not through a relay.
pub fn port_from_env() -> anyhow::Result<Option<u16>> {
    parse_port(&std::env::var("ETD_PORT").unwrap_or_default()).context("ETD_PORT")
}

fn parse_port(value: &str) -> anyhow::Result<Option<u16>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    match value.parse::<u16>() {
        Ok(0) | Err(_) => anyhow::bail!("not a port (1 to 65535): {value:?}"),
        Ok(port) => Ok(Some(port)),
    }
}

#[cfg(test)]
mod port_tests {
    use super::parse_port;

    #[test]
    fn port() {
        assert_eq!(parse_port("").unwrap(), None);
        assert_eq!(parse_port(" 44256 ").unwrap(), Some(44256));
        assert!(parse_port("0").is_err());
        assert!(parse_port("70000").is_err());
        assert!(parse_port("x").is_err());
    }
}

/// The relays for a command that binds its own endpoint (`etd join`):
/// `$ETD_RELAYS` if it is set, else those of the running daemon (a service
/// may have the setting when the shell does not).
pub fn relays_for_command(paths: &Paths) -> anyhow::Result<Vec<RelayUrl>> {
    if std::env::var_os("ETD_RELAYS").is_some() {
        return relays_from_env();
    }
    Ok(running_status(paths)?.map(|s| s.relays).unwrap_or_default())
}

/// The status of a running daemon. `None`: no daemon runs for these paths.
pub fn running_status(paths: &Paths) -> anyhow::Result<Option<Status>> {
    let Some(status) = read_json::<Status>(&paths.status())? else {
        return Ok(None);
    };
    // SAFETY: kill with signal 0 only checks that the process exists.
    let alive = unsafe { libc::kill(status.pid as libc::pid_t, 0) } == 0;
    Ok(alive.then_some(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_daemon_with_the_same_files_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let first = DaemonLock::take(&paths).unwrap();
        let err = DaemonLock::take(&paths).err().expect("second lock");
        assert!(format!("{err:#}").contains("another etd already runs"), "{err:#}");
        drop(first);
        // Other tests start processes in parallel threads. A child forked while `first` was
        // open holds a copy of its descriptor, and so the flock, until it execs (close-on-exec).
        // Allow it that moment: CI failed here once, 2026-11-15.
        let again = (0..50).find_map(|_| {
            DaemonLock::take(&paths).ok().or_else(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                None
            })
        });
        again.expect("free again after the first one ends");
        let other = tempfile::tempdir().unwrap();
        DaemonLock::take(&Paths::at(other.path().into())).expect("other files, other lock");
    }
}
