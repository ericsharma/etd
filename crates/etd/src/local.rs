//! Requests for another machine of the network, sent on through this
//! machine's etd, which keeps its iroh connections open ([`forward`]):
//! - `Agent { host: Some(name) }`: a pipe to `mm agent` on the machine
//!   `name`. After `AgentStarted`, `ControlFrame`s come back and raw bytes go.
//! - `ExecOn { host: name, script }`: `Exec` on that machine.
//! - `Send { paths, to, session }` (`etd send`, socket only): files to that
//!   machine (files.rs), or kept here for a device (inbox.rs).
//! - `JoinNetwork { url, name }` (`etd join`, socket only): [`join`].
//!
//! They come from the local socket (`etd-ssh`, manymux's `MM_SSH`), with the
//! same et/1 frames as over iroh, or from a member over iroh. The socket is
//! mode 0600 in a directory that is mode 0700 (etd's state directory, unless
//! `$ETD_SOCKET` names another), so only this user can use it.
use std::collections::HashMap;
use std::future::Future;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::network::{Kind, Signed};
use et_proto::{read_frame, write_frame, ControlFrame, Request, Response, ALPN, MAX_FRAME};
use iroh::endpoint::{ConnectOptions, Connection, QuicTransportConfig};
use iroh::{Endpoint, EndpointId};
use n0_future::task::AbortOnDropHandle;
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{watch, Mutex};
use tracing::{debug, warn};

use crate::config::Paths;
use crate::{files, network, wake};

/// `$ETD_SOCKET` (in a directory private to this user), else `etd.sock` in
/// etd's state directory.
pub fn socket_path(paths: &Paths) -> PathBuf {
    std::env::var_os("ETD_SOCKET").map(PathBuf::from).unwrap_or_else(|| paths.state.join("etd.sock"))
}

/// A frame (as `et_proto::encode`) to any writer.
pub async fn send<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, value: &T) -> anyhow::Result<()> {
    w.write_all(&et_proto::encode(value)?).await?;
    Ok(())
}

/// A frame from any reader. `Ok(None)`: the stream ended cleanly first.
pub async fn receive<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> anyhow::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len} bytes");
    }
    let body = et_proto::read_body(r, len).await?;
    Ok(Some(postcard::from_bytes(&body)?))
}

/// Open iroh connections to other machines, reused across requests, and
/// the file store that sends over them.
#[derive(Debug, Default)]
pub struct Connections {
    open: Arc<Mutex<Open>>,
    /// The machines that are being dialed: who asks for one waits for its
    /// result, and does not dial again (Board #278).
    dials: Arc<std::sync::Mutex<HashMap<EndpointId, watch::Receiver<Option<Dialed>>>>>,
    pub files: files::Lazy,
    /// The daemon tells a device what waits for it (`inbox::tell`).
    pub(crate) waiting: std::sync::OnceLock<crate::inbox::Tell>,
    paths: std::sync::OnceLock<Paths>,
    /// Set by the daemon: each connection's working paths are saved here.
    hints: std::sync::OnceLock<std::sync::Arc<crate::hints::Hints>>,
}

/// How a dial ended.
type Dialed = Result<Connection, String>;

/// A machine that is off must not hold `etd-ssh` up for long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// After a failed accept.
const ACCEPT_PAUSE: Duration = Duration::from_millis(500);
/// Nor one that goes to sleep while a request to it waits: with nothing from
/// it for this long (it sends a keep-alive every 5 s), the connection is
/// dead. Phones get longer (`server::IDLE_TIMEOUT`): their network changes.
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Default)]
struct Open {
    by_id: HashMap<EndpointId, Connection>,
    look: wake::Look,
}

impl Open {
    /// Closes the connections from before a long sleep (`asleep`:
    /// `wake::asleep()` now).
    fn close_slept(&mut self, asleep: Duration) {
        if self.look.slept(asleep) {
            for (_, conn) in self.by_id.drain() {
                conn.close(3u32.into(), b"slept");
            }
        }
    }
}

impl Connections {
    /// Set by `server::State`: where the network document is, for each
    /// machine's relays. Unset: dial by id (an address lookup).
    pub fn set_hints(&self, hints: std::sync::Arc<crate::hints::Hints>) {
        let _ = self.hints.set(hints);
    }

    pub fn set_paths(&self, paths: Paths) {
        let _ = self.paths.set(paths);
    }

    fn addr_of(&self, id: EndpointId) -> iroh::EndpointAddr {
        match self.paths.get() {
            Some(paths) => network::addr_of(paths, id),
            None => iroh::EndpointAddr::new(id),
        }
    }

    /// After a long sleep of this computer: closes what the other machines
    /// gave up on. What still waits on one (an attached terminal, say) ends
    /// now and connects again. Before each use, and often (`server::watch`).
    pub(crate) async fn close_slept(&self) {
        self.open.lock().await.close_slept(wake::asleep());
    }

    pub(crate) async fn to(&self, endpoint: &Endpoint, id: EndpointId) -> anyhow::Result<Connection> {
        {
            let mut open = self.open.lock().await;
            open.close_slept(wake::asleep());
            if let Some(conn) = open.by_id.get(&id).filter(|c| c.close_reason().is_none()) {
                return Ok(conn.clone());
            }
        }
        let (tx, new) = watch::channel(None);
        let running = {
            let mut dials = self.dials.lock().unwrap();
            let running = dials.get(&id).cloned();
            if running.is_none() {
                dials.insert(id, new.clone());
            }
            running
        };
        let mut dial = match running {
            Some(dial) => dial,
            None => {
                // Not under the lock: when etd stops, tokio drops a new task
                // at once, and `Dialing` takes the lock then.
                self.dial(endpoint, id, tx, Dialing { dials: self.dials.clone(), id })?;
                new
            }
        };
        // An error: its task ended without a result.
        let ended = dial.wait_for(Option::is_some).await.map(|dialed| dialed.clone());
        match ended {
            Ok(Some(Ok(conn))) => Ok(conn),
            Ok(Some(Err(why))) => bail!("{why}"),
            _ => bail!("reach the machine: the dial stopped"),
        }
    }

    /// Dials `id` in a task of its own: a caller that gives up does not end
    /// it for the others. Nor under a lock: a machine that is off would hold
    /// up the others.
    fn dial(&self, endpoint: &Endpoint, id: EndpointId, tx: watch::Sender<Option<Dialed>>, dialing: Dialing) -> anyhow::Result<()> {
        let transport = QuicTransportConfig::builder()
            .keep_alive_interval(crate::server::KEEP_ALIVE)
            .max_idle_timeout(Some(IDLE_TIMEOUT.try_into()?))
            .build();
        let options = ConnectOptions::new().with_transport_config(transport);
        let (endpoint, addr, hints) = (endpoint.clone(), self.addr_of(id), self.hints.get().cloned());
        let open = self.open.clone();
        tokio::spawn(async move {
            // One that ended just before this one began.
            let there = open.lock().await.by_id.get(&id).filter(|c| c.close_reason().is_none()).cloned();
            if let Some(conn) = there {
                drop(dialing);
                let _ = tx.send(Some(Ok(conn)));
                return;
            }
            let dial = async { anyhow::Ok(endpoint.connect_with_opts(addr, ALPN, options).await?.await?) };
            let dialed = match tokio::time::timeout(CONNECT_TIMEOUT, dial).await {
                Ok(dialed) => dialed.context("reach the machine").map_err(|e| format!("{e:#}")),
                Err(_) => Err("reach the machine: timed out".to_string()),
            };
            if let Ok(conn) = &dialed {
                if let Some(hints) = hints {
                    hints.watch(conn.clone());
                }
                let mut open = open.lock().await;
                open.close_slept(wake::asleep());
                open.by_id.insert(id, conn.clone());
            }
            // From here on, who asks gets the open connection, or dials.
            drop(dialing);
            let _ = tx.send(Some(dialed));
        });
        Ok(())
    }
}

/// `id` is in `dials` for as long as this lives. Its end takes the lock on
/// `dials`: nobody holds that where a task with it can end.
struct Dialing {
    dials: Arc<std::sync::Mutex<HashMap<EndpointId, watch::Receiver<Option<Dialed>>>>>,
    id: EndpointId,
}

impl Drop for Dialing {
    fn drop(&mut self) {
        self.dials.lock().unwrap().remove(&self.id);
    }
}

/// The next connection. A failed accept (no free file descriptor, say) passes:
/// it is logged and tried again after a pause, and never ends the listener
/// (Board #155).
pub(crate) async fn accepted<T, F: Future<Output = std::io::Result<T>>>(what: &str, mut accept: impl FnMut() -> F) -> T {
    loop {
        match accept().await {
            Ok(got) => return got,
            Err(e) => {
                warn!("{what}: accept: {e}; again in {ACCEPT_PAUSE:?}");
                tokio::time::sleep(ACCEPT_PAUSE).await;
            }
        }
    }
}

/// Removes the socket at `path`, if there is one; never another file.
fn remove_socket(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => Ok(std::fs::remove_file(path)?),
        Ok(_) => bail!("{} exists and is not a socket", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("look at {}", path.display())),
    }
}

/// Listens on `path`, which only this user can open: its directory is mode
/// 0700, so nobody else reaches the socket, not even before its own mode is
/// set. etd makes only its state directory so. Any other directory
/// (`$ETD_SOCKET`) may be `/tmp` or `$HOME`: it must be private already, or
/// not exist yet.
fn listen(path: &Path, state: &Path) -> anyhow::Result<UnixListener> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    et_proto::private::make_dir(dir).with_context(|| format!("make {}", dir.display()))?;
    if dir == state {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    listen_private(path).context("ETD_SOCKET")
}

/// Listens on `path` in a directory that is this user's alone already, or
/// does not exist yet.
pub(crate) fn listen_private(path: &Path) -> anyhow::Result<UnixListener> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    et_proto::private::make_dir(dir).with_context(|| format!("make {}", dir.display()))?;
    let meta = std::fs::metadata(dir)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        bail!(
            "{} is not private to this user (mode {:o}); put the socket in a directory of its own with mode 700",
            dir.display(),
            meta.mode() & 0o7777
        );
    }
    // One that an etd which stopped left behind.
    remove_socket(path)?;
    let listener = UnixListener::bind(path).with_context(|| format!("listen on {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Serves the local socket until the task is dropped.
pub async fn serve(endpoint: Endpoint, paths: Paths, connections: Arc<Connections>) -> anyhow::Result<()> {
    let listener = listen(&socket_path(&paths), &paths.state)?;
    loop {
        let (stream, _) = accepted("local socket", || listener.accept()).await;
        let (endpoint, paths, connections) = (endpoint.clone(), paths.clone(), connections.clone());
        tokio::spawn(async move {
            if let Err(e) = handle(stream, &endpoint, &paths, &connections).await {
                debug!("local request: {e:#}");
            }
        });
    }
}

/// The machine member called `name`, if this machine may make requests of it.
pub(crate) fn machine(paths: &Paths, me: EndpointId, name: &str) -> anyhow::Result<EndpointId> {
    let signed = network::load(paths)?.context("no network yet")?;
    let found = signed.network.machines().find(|m| m.name == name).with_context(|| {
        let names: Vec<String> = signed.network.reachable_machines(me).map(|m| m.name.to_string()).collect();
        format!("{name} is not a machine of the network (machines: {})", names.join(", "))
    })?;
    if found.id == me {
        bail!("{name} is this machine");
    }
    if !signed.network.may_reach(&me, &found.id) {
        bail!("{name} takes no requests from this machine: a managed machine reaches only managed machines");
    }
    debug_assert_eq!(found.kind, Kind::Machine);
    Ok(found.id)
}

async fn handle(mut stream: UnixStream, endpoint: &Endpoint, paths: &Paths, connections: &Arc<Connections>) -> anyhow::Result<()> {
    let Some(request) = receive::<_, Request>(&mut stream).await? else {
        return Ok(());
    };
    if let Request::Forward { to, ports } = request {
        return crate::listen::serve(stream, endpoint, paths, connections, &to, ports).await;
    }
    if let Request::Send { paths: sent, to, session } = request {
        let sent: Vec<PathBuf> = sent.iter().map(PathBuf::from).collect();
        let reply = match send_files(endpoint, paths, connections, &sent, &to, session, &mut stream).await {
            Ok(reply) => reply,
            Err(e) => Response::Error(format!("{e:#}")),
        };
        send(&mut stream, &reply).await?;
        return Ok(stream.shutdown().await?);
    }
    if let Request::Shared = request {
        let reply = Response::SharedList(shared_everywhere(endpoint, paths, connections, SHARED_TIMEOUT).await);
        send(&mut stream, &reply).await?;
        return Ok(stream.shutdown().await?);
    }
    // `etd files rm`: here only.
    if let Request::Unshare { path } = request {
        let env = crate::tmux::login_env().await;
        let own = paths.clone();
        let removed = tokio::task::spawn_blocking(move || crate::files::unshare(&own, &crate::files::downloads(&env)?, &path)).await?;
        let reply = removed.map_or_else(|e| Response::Error(format!("{e:#}")), |()| Response::Pong);
        send(&mut stream, &reply).await?;
        return Ok(stream.shutdown().await?);
    }
    // `etd task` and the rest: here, or on to the Board's machine.
    if let Request::Board { json } = request {
        let reply = crate::board::handle(endpoint, paths, connections, crate::board::Source::Socket, &json).await;
        send(&mut stream, &reply).await?;
        return Ok(stream.shutdown().await?);
    }
    if let Request::JoinNetwork { url, name } = request {
        let joined = tokio::select! {
            joined = network::join(endpoint, paths, &url, &name) => joined,
            // `etd join` was stopped: nobody waits for this.
            _ = stream.read_u8() => return Ok(()),
        };
        let reply = match joined {
            Ok(network) => Response::Joined { network, network_key: None },
            Err(e) => Response::Error(format!("{e:#}")),
        };
        send(&mut stream, &reply).await?;
        return Ok(stream.shutdown().await?);
    }
    // Every machine's agent instruction files (`etd meta drift`).
    if let Request::AgentConfig = request {
        let machines = crate::agentcfg::everywhere(endpoint, paths, connections).await;
        let reply = match serde_json::to_string(&crate::agentcfg::Everywhere { machines }) {
            Ok(json) => Response::AgentConfig { json },
            Err(e) => Response::Error(format!("{e:#}")),
        };
        send(&mut stream, &reply).await?;
        return Ok(stream.shutdown().await?);
    }
    let (rx, tx) = stream.into_split();
    forward(request, rx, tx, endpoint, paths, connections).await
}

/// `etd join`: the etd that listens on `socket` joins the network of the
/// machine that made `url`, over the endpoint it has. A second endpoint with
/// its key would have the same id, and a relay sends what is for an id only to
/// the newest connection of it: a join got no answer when the running etd
/// reached its relay just after it, as it does some 3 s after its start
/// (Board #426). None: no etd runs there, or one before 0.0.53, which closes
/// the connection at a request it does not know.
pub async fn join(socket: &Path, url: &str, name: &str) -> anyhow::Result<Option<Signed>> {
    let Ok(mut stream) = UnixStream::connect(socket).await else { return Ok(None) };
    send(&mut stream, &Request::JoinNetwork { url: url.into(), name: name.into() }).await?;
    match receive::<_, Response>(&mut stream).await? {
        None => Ok(None),
        Some(Response::Joined { network, .. }) => Ok(Some(network)),
        Some(Response::Error(why)) => bail!("{why}"),
        Some(other) => bail!("unexpected answer: {other:?}"),
    }
}

/// For each machine's `Shared` list.
const SHARED_TIMEOUT: Duration = Duration::from_secs(10);

/// The `Shared` lists of this machine and every other machine of the network,
/// all asked at once (a machine that does not answer in `wait` is left out).
async fn shared_everywhere(endpoint: &Endpoint, paths: &Paths, connections: &Connections, wait: Duration) -> Vec<et_proto::SharedItem> {
    let me = endpoint.id();
    let Ok(Some(signed)) = network::load(paths) else { return Vec::new() };
    let mine = signed.network.member(&me).map(|m| m.name.to_string()).unwrap_or_default();
    let own = paths.clone();
    let mut all = tokio::task::spawn_blocking(move || crate::files::shared(&own, &mine)).await.unwrap_or_default();
    let lists = signed.network.reachable_machines(me).map(|m| async move {
        let asked = async {
            let conn = connections.to(endpoint, m.id).await?;
            let (mut up, mut down) = conn.open_bi().await?;
            write_frame(&mut up, &Request::Shared).await?;
            up.finish()?;
            read_frame::<Response>(&mut down).await?.context("no answer")
        };
        match tokio::time::timeout(wait, asked).await {
            Ok(Ok(Response::SharedList(list))) => list,
            other => {
                debug!("no shared list from {}: {other:?}", m.name);
                vec![]
            }
        }
    });
    all.extend(n0_future::join_all(lists).await.into_iter().flatten());
    all.sort_by_key(|i| std::cmp::Reverse(i.received));
    all
}

/// `etd send` (and `Share` to another machine): `Progress` frames to `out`;
/// returns the machine's answer. To a device: kept here for it (inbox.rs).
pub async fn send_files<W: AsyncWrite + Unpin>(
    endpoint: &Endpoint,
    paths: &Paths,
    connections: &Connections,
    sent: &[PathBuf],
    to: &str,
    session: Option<String>,
    out: &mut W,
) -> anyhow::Result<Response> {
    if let Some(device) = crate::inbox::device(paths, endpoint.id(), to)? {
        if session.is_some() {
            bail!("{} is a device: it has no session to type into", device.name);
        }
        return crate::inbox::put(connections, paths, &device, sent).await;
    }
    let id = machine(paths, endpoint.id(), to)?;
    let files = connections.files.get(paths).await?;
    let conn = connections.to(endpoint, id).await.with_context(|| to.to_string())?;
    let outgoing = files.import(sent).await?;
    let (progress, mut updates) = tokio::sync::mpsc::unbounded_channel();
    let sending = files.send(&conn, &outgoing, session, move |done, total| {
        let _ = progress.send((done, total));
    });
    tokio::pin!(sending);
    loop {
        tokio::select! {
            result = &mut sending => return result,
            Some((done, total)) = updates.recv() => send(out, &Response::Progress { done, total }).await?,
        }
    }
}

/// Sends `request` (`Agent { host: Some }` or `ExecOn`) on to that machine,
/// and its answer back on `tx`; for an agent, then the pipe: frames down,
/// raw bytes from `rx` up.
pub async fn forward<R, W>(
    request: Request,
    mut rx: R,
    mut tx: W,
    endpoint: &Endpoint,
    paths: &Paths,
    connections: &Connections,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    let (host, remote) = match request {
        Request::Agent { host: Some(host) } => (host, Request::Agent { host: None }),
        Request::ExecOn { host, script } => (host, Request::Exec { script }),
        other => {
            send(&mut tx, &Response::Error(format!("not a request for another machine: {other:?}"))).await?;
            return Ok(tx.shutdown().await?);
        }
    };
    let id = match machine(paths, endpoint.id(), &host) {
        Ok(id) => id,
        Err(e) => {
            send(&mut tx, &Response::Error(format!("{e:#}"))).await?;
            return Ok(tx.shutdown().await?);
        }
    };
    let is_agent = matches!(remote, Request::Agent { .. });
    let opened = async {
        let conn = connections.to(endpoint, id).await?;
        let (mut up, mut down) = conn.open_bi().await?;
        write_frame(&mut up, &remote).await?;
        if !is_agent {
            up.finish()?;
        }
        let reply = read_frame::<Response>(&mut down).await?.context("no answer")?;
        anyhow::Ok((up, down, reply))
    }
    .await;
    let (mut up, mut down, reply) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            send(&mut tx, &Response::Error(format!("{host}: {e:#}"))).await?;
            return Ok(tx.shutdown().await?);
        }
    };
    let started = matches!(reply, Response::AgentStarted);
    send(&mut tx, &reply).await?;
    if !started {
        return Ok(tx.shutdown().await?);
    }
    // The pipe: frames down as they come, raw bytes up.
    let _pump = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match rx.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if up.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = up.finish();
    }));
    while let Some(frame) = read_frame::<ControlFrame>(&mut down).await? {
        let last = matches!(frame, ControlFrame::Exit(_));
        if send(&mut tx, &frame).await.is_err() {
            break;
        }
        if last {
            break;
        }
    }
    let _ = tx.shutdown().await;
    Ok(())
}

/// Starts the socket server next to the daemon; errors are logged.
pub fn spawn(endpoint: Endpoint, paths: Paths, connections: Arc<Connections>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(e) = serve(endpoint, paths, connections).await {
            warn!("local socket: {e:#}");
        }
    })
}

/// Removes the socket file (at stop).
pub fn remove(paths: &Paths) {
    let _ = remove_socket(&socket_path(paths));
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::address_lookup::memory::MemoryLookup;
    use iroh::endpoint::presets;
    use std::net::{Ipv4Addr, SocketAddr};

    /// A managed machine would only be refused by the owner's: not dialled.
    #[test]
    fn a_managed_machine_finds_only_managed_machines() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let [me, other, dad, mum] = [(); 4].map(|()| iroh::SecretKey::generate().public());
        network::ensure(&paths, me, "trigkey").unwrap();
        for (id, name) in [(other, "gmktec"), (dad, "dads-mac"), (mum, "mums-mac")] {
            network::admit(&paths, me, id, name, Kind::Machine).unwrap();
        }
        network::manage(&paths, me, &["dads-mac", "mums-mac"]).unwrap();
        assert_eq!(machine(&paths, me, "gmktec").unwrap(), other);
        assert_eq!(machine(&paths, me, "dads-mac").unwrap(), dad);
        assert_eq!(machine(&paths, dad, "mums-mac").unwrap(), mum);
        let err = format!("{:#}", machine(&paths, dad, "gmktec").unwrap_err());
        assert!(err.contains("managed"), "{err}");
        let err = format!("{:#}", machine(&paths, dad, "nobody").unwrap_err());
        assert!(err.contains("machines: mums-mac)"), "only those it reaches: {err}");
    }

    /// Then `etd join` makes an endpoint itself.
    #[tokio::test]
    async fn no_etd_or_an_older_one_does_not_join() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("etd.sock");
        assert!(join(&socket, "et://pair?t=x", "mac").await.unwrap().is_none(), "none runs");
        let listener = UnixListener::bind(&socket).unwrap();
        let older = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            // It reads the frame, cannot decode it, and closes.
            let len = stream.read_u32().await.unwrap();
            et_proto::read_body(&mut stream, len as usize).await.unwrap();
        };
        let (joined, ()) = tokio::join!(join(&socket, "et://pair?t=x", "mac"), older);
        assert!(joined.unwrap().is_none(), "an older one");
    }

    /// Board #155.
    #[tokio::test]
    async fn a_failed_accept_is_tried_again() {
        let mut tries = 0;
        let got = accepted("test", || {
            tries += 1;
            let got = if tries < 3 { Err(std::io::Error::from_raw_os_error(libc::EMFILE)) } else { Ok(tries) };
            std::future::ready(got)
        })
        .await;
        assert_eq!(got, 3);
    }

    /// `$ETD_SOCKET` may name any directory: etd changes only its own.
    #[tokio::test]
    async fn a_socket_elsewhere_leaves_its_directory_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let make = |name: &str, mode: u32| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let state = make("state", 0o755);
        // As $HOME often is, a shared one, and /tmp.
        for shared in [0o755, 0o770, 0o1777] {
            let other = make(&format!("{shared:o}"), shared);
            let err = listen(&other.join("etd.sock"), &state).unwrap_err();
            assert!(format!("{err:#}").contains("ETD_SOCKET"), "{err:#}");
            assert_eq!(mode(&other), shared);
            assert!(!other.join("etd.sock").exists());
        }
        // A private directory is good, and a new one is made private.
        let private = make("private", 0o700);
        for path in [private.join("etd.sock"), dir.path().join("new/etd.sock"), state.join("etd.sock")] {
            for _ in 0..2 {
                // Also over the socket that an etd which stopped left behind.
                let _listener = listen(&path, &state).unwrap();
                assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700), "{}", path.display());
            }
        }
        // Only a socket is replaced.
        let file = private.join("notes");
        std::fs::write(&file, "mine").unwrap();
        assert!(listen(&file, &state).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
    }

    #[tokio::test]
    async fn after_a_long_sleep_a_request_gets_a_new_connection() {
        let other = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let id = other.id();
        let port = other.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        let book = MemoryLookup::new();
        book.add_endpoint_info(iroh::EndpointAddr::new(id).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(incoming) = other.accept().await {
                held.push(incoming.await);
            }
        });
        let me = Endpoint::builder(presets::Minimal).address_lookup(book).bind().await.unwrap();
        let connections = Connections::default();
        let sleep = |seconds| {
            let connections = &connections;
            async move { connections.open.lock().await.close_slept(wake::asleep() + Duration::from_secs(seconds)) }
        };

        let first = connections.to(&me, id).await.unwrap();
        sleep(9).await;
        assert_eq!(connections.to(&me, id).await.unwrap().stable_id(), first.stable_id(), "a nap: the same one");
        sleep(60).await;
        assert!(first.close_reason().is_some(), "what waits on it ends");
        let second = connections.to(&me, id).await.unwrap();
        assert_ne!(second.stable_id(), first.stable_id());
        assert_eq!(connections.to(&me, id).await.unwrap().stable_id(), second.stable_id(), "the new one stays");
    }
    /// An app that opens, say, asks for everything at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn requests_at_the_same_time_share_one_new_connection() {
        let other = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let id = other.id();
        let port = other.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        let book = MemoryLookup::new();
        book.add_endpoint_info(iroh::EndpointAddr::new(id).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
        let dialed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        tokio::spawn({
            let dialed = dialed.clone();
            async move {
                let mut held = Vec::new();
                while let Some(incoming) = other.accept().await {
                    dialed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    held.push(incoming.await);
                }
            }
        });
        let me = Endpoint::builder(presets::Minimal).address_lookup(book).bind().await.unwrap();
        let connections = Connections::default();
        // The first gives up at once: the others do not wait for its end.
        let given_up = tokio::time::timeout(Duration::from_micros(1), connections.to(&me, id)).await;
        let all = n0_future::join_all((0..8).map(|_| connections.to(&me, id))).await;
        let ids: std::collections::BTreeSet<usize> = all.into_iter().map(|c| c.unwrap().stable_id()).collect();
        assert_eq!(ids.len(), 1);
        assert!(dialed.load(std::sync::atomic::Ordering::SeqCst) <= 1 + usize::from(given_up.is_err()), "{dialed:?} dials");
        // A failure is for those who waited for it, not for the next one.
        let nobody = iroh::SecretKey::generate().public();
        let (a, b) = tokio::join!(connections.to(&me, nobody), connections.to(&me, nobody));
        assert!(a.is_err() && b.is_err());
        assert!(connections.dials.lock().unwrap().is_empty());
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn machines_that_are_off_hold_the_shared_list_up_together_not_one_after_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let me = Endpoint::builder(presets::Minimal).bind().await.unwrap();
        network::ensure(&paths, me.id(), "here").unwrap();
        // They take no connection: what is sent to them goes nowhere.
        let book = MemoryLookup::new();
        let sockets: Vec<_> = (0..5).map(|_| std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()).collect();
        for (n, socket) in sockets.iter().enumerate() {
            let id = iroh::SecretKey::generate().public();
            network::admit(&paths, me.id(), id, &format!("off{n}"), Kind::Machine).unwrap();
            book.add_endpoint_info(iroh::EndpointAddr::new(id).with_ip_addr(socket.local_addr().unwrap()));
        }
        me.address_lookup().unwrap().add(book);
        let start = std::time::Instant::now();
        let wait = Duration::from_millis(500);
        assert!(shared_everywhere(&me, &paths, &Connections::default(), wait).await.is_empty());
        let took = start.elapsed();
        assert!(took >= wait && took < wait * 3, "{took:?}");
    }
    /// etd stops while a request comes in: tokio drops a task that starts then
    /// at once, on the thread that starts it.
    #[test]
    fn a_dial_while_etd_stops_ends_and_holds_nothing_up() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let me = runtime.block_on(async { Endpoint::builder(presets::Minimal).bind().await.unwrap() });
        let (started, starts) = std::sync::mpsc::channel();
        let (dialed, ended) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            started.send(()).unwrap();
            // No await: this task runs on while the runtime stops.
            std::thread::sleep(Duration::from_millis(300));
            let connections = Connections::default();
            let result = connections.to(&me, iroh::SecretKey::generate().public()).await;
            let _ = dialed.send((result.is_err(), connections.dials.lock().unwrap().is_empty()));
        });
        starts.recv().unwrap();
        runtime.shutdown_background();
        assert_eq!(ended.recv_timeout(Duration::from_secs(5)), Ok((true, true)));
    }
}
