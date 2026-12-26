//! manymux through etd: sessions on every machine, for Swift.
//!
//! Each call opens an etd `Agent` stream, which is `mm agent` on that etd's
//! machine, or on another machine of the network through it. A manymux node answers one request per
//! stream, except `Attach` (a live session) and `Events` (a feed).
//!
//! On the way down, etd wraps the agent's bytes in `ControlFrame`s; a task
//! unwraps them into a pipe that manymux's own frame reader reads, and keeps
//! why the stream ended. On the way up, one task writes the manymux frames
//! onto the iroh stream (`write_up`).
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use et_proto::{read_frame, ControlFrame, Request, Response};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use manymux::proto::{self as mp, tag, FrameReader};
use serde::Serialize;
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio::task::AbortHandle;

use crate::{closed, stream_error, unexpected, ExecResult, LinkError, RemoteHost};

/// Bytes kept in the pipe between the iroh stream and the frame reader.
const PIPE: usize = 256 * 1024;
/// Lines kept of the agent's stderr.
const STDERR_LINES: usize = 20;
/// `detach` waits this long for an uplink that stalls. The end of the stream
/// leaves the session too.
const DETACH_WAIT: Duration = Duration::from_secs(1);
/// What a node takes (its `paste.rs`); it saves anything else as `.bin`.
const PASTE_KINDS: [&str; 4] = ["png", "jpg", "gif", "webp"];

fn protocol(e: anyhow::Error) -> LinkError {
    LinkError::Protocol { message: format!("{e:#}") }
}

fn decode<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, LinkError> {
    mp::decode(body).map_err(protocol)
}

fn detached() -> LinkError {
    LinkError::Closed { message: "already detached".into() }
}

/// What the app sends up an `Agent` stream.
enum Up {
    /// One encoded frame.
    Frame(Vec<u8>),
    Paste {
        kind: String,
        bytes: Vec<u8>,
    },
}

/// Told when it is on the stream, or why not.
type Done = oneshot::Sender<Result<(), LinkError>>;

/// One `Agent` stream, as manymux frames. Dropping it ends both ways.
struct Agent {
    /// To `write_up`. None: finished.
    up: std::sync::Mutex<Option<mpsc::UnboundedSender<(Up, Done)>>>,
    /// Asks `write_up` for a PONG.
    pong: Arc<Notify>,
    reader: Mutex<FrameReader<DuplexStream>>,
    /// Why the stream ended, once the reader has read it all. None: cleanly.
    end: Arc<std::sync::Mutex<Option<LinkError>>>,
    reading: AbortHandle,
    writing: AbortHandle,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.reading.abort();
        self.writing.abort();
    }
}

/// Unwraps the agent's stdout into `pipe` until the stream ends, and says why
/// it did (`None`: the agent ended well).
async fn read_down(conn: &Connection, mut recv: RecvStream, pipe: &mut DuplexStream) -> Option<LinkError> {
    let mut stderr = VecDeque::new();
    let said = |stderr: VecDeque<String>| Some(Vec::from(stderr).join("\n")).filter(|s| !s.trim().is_empty());
    loop {
        match read_frame::<ControlFrame>(&mut recv).await {
            Ok(Some(ControlFrame::Stdout(bytes))) => {
                if pipe.write_all(&bytes).await.is_err() {
                    return None; // nobody reads it any more
                }
            }
            Ok(Some(ControlFrame::Stderr(line))) => {
                stderr.push_back(line);
                if stderr.len() > STDERR_LINES {
                    stderr.pop_front();
                }
            }
            Ok(Some(ControlFrame::Exit(code))) => {
                return match (said(stderr), code) {
                    (Some(message), _) => Some(LinkError::Remote { message }),
                    (None, Some(0)) => None,
                    (None, Some(code)) => Some(LinkError::Remote { message: format!("mm agent ended with exit code {code}") }),
                    (None, None) => Some(LinkError::Closed { message: "mm agent was killed".into() }),
                };
            }
            Ok(None) => {
                let message = said(stderr);
                return conn.close_reason().map(|e| closed(&e)).or(message.map(|message| LinkError::Remote { message }));
            }
            Err(e) => return Some(stream_error(e)),
        }
    }
}

/// Writes what the app sends, one whole frame at a time, until `up` closes.
/// A PONG goes first (the node detaches a client that stops answering), then
/// frames in their order, then the chunks of a paste: a slow uplink with a
/// large image still takes keystrokes. One paste goes after the other, as the
/// node joins the chunks before a `PASTE_END` into one file. For the same
/// reason a paste goes on when its caller stops waiting.
async fn write_up(mut send: SendStream, mut up: mpsc::UnboundedReceiver<(Up, Done)>, pong: Arc<Notify>) {
    // Each: its kind, its bytes, and how many of those are sent.
    let mut pastes: VecDeque<(String, Vec<u8>, usize, Done)> = VecDeque::new();
    loop {
        tokio::select! {
            biased;
            // The reader learns of a stream that broke.
            _ = pong.notified() => {
                let _ = put(&mut send, tag::PONG, &[]).await;
            }
            next = up.recv() => match next {
                Some((Up::Frame(bytes), done)) => {
                    let _ = done.send(send.write_all(&bytes).await.map_err(|e| stream_error(e.into())));
                }
                Some((Up::Paste { kind, bytes }, done)) => pastes.push_back((kind, bytes, 0, done)),
                // Finished. A paste half way is dropped by the node.
                None => break,
            },
            _ = std::future::ready(()), if !pastes.is_empty() => {
                let (kind, bytes, sent, _) = &mut pastes[0];
                let chunk = &bytes[*sent..bytes.len().min(*sent + mp::PASTE_CHUNK)];
                *sent += chunk.len();
                let mut result = put(&mut send, tag::PASTE, chunk).await;
                if result.is_ok() {
                    if *sent < bytes.len() {
                        continue;
                    }
                    let info = mp::encode(&mp::PasteInfo { kind: std::mem::take(kind) }).map_err(protocol);
                    result = match info {
                        Ok(info) => put(&mut send, tag::PASTE_END, &info).await,
                        Err(e) => Err(e),
                    };
                }
                if let Some((.., done)) = pastes.pop_front() {
                    let _ = done.send(result);
                }
            }
        }
    }
    let _ = send.finish();
}

async fn encode_frame(tag: u8, body: &[u8]) -> Result<Vec<u8>, LinkError> {
    let mut bytes = Vec::with_capacity(body.len() + 5);
    mp::write_frame(&mut bytes, tag, body).await.map_err(protocol)?;
    Ok(bytes)
}

async fn put(send: &mut SendStream, tag: u8, body: &[u8]) -> Result<(), LinkError> {
    send.write_all(&encode_frame(tag, body).await?).await.map_err(|e| stream_error(e.into()))
}

impl Agent {
    async fn open(host: &RemoteHost, machine: Option<String>) -> Result<Self, LinkError> {
        let (send, mut recv) = host.open(&Request::Agent { host: machine }).await?;
        match host.next_answer(&mut recv).await? {
            Response::AgentStarted => {}
            other => return Err(unexpected(other)),
        }
        let (mut pipe, reader) = tokio::io::duplex(PIPE);
        let end = Arc::new(std::sync::Mutex::new(None));
        let (conn, ended) = (host.conn.clone(), end.clone());
        let reading = tokio::spawn(async move {
            let why = read_down(&conn, recv, &mut pipe).await;
            *ended.lock().unwrap() = why;
            // The end of input for the frame reader, which then looks at `end`.
            drop(pipe);
        });
        let (up, frames) = mpsc::unbounded_channel();
        let pong = Arc::new(Notify::new());
        let writing = tokio::spawn(write_up(send, frames, pong.clone()));
        Ok(Self {
            up: std::sync::Mutex::new(Some(up)),
            pong,
            reader: Mutex::new(FrameReader::new(reader)),
            end,
            reading: reading.abort_handle(),
            writing: writing.abort_handle(),
        })
    }

    /// Sends `what`, and waits until it is on the stream.
    async fn send(&self, what: Up) -> Result<(), LinkError> {
        let (done, sent) = oneshot::channel();
        self.up.lock().unwrap().as_ref().ok_or_else(detached)?.send((what, done)).map_err(|_| detached())?;
        sent.await.unwrap_or_else(|_| Err(detached()))
    }

    async fn frame(&self, tag: u8, body: &[u8]) -> Result<(), LinkError> {
        self.send(Up::Frame(encode_frame(tag, body).await?)).await
    }

    async fn msg<T: Serialize>(&self, tag: u8, msg: &T) -> Result<(), LinkError> {
        self.frame(tag, &mp::encode(msg).map_err(protocol)?).await
    }

    /// The next frame. `None`: the agent ended cleanly.
    async fn next(&self) -> Result<Option<mp::Frame>, LinkError> {
        let next = self.reader.lock().await.next().await;
        if let Ok(Some(frame)) = next {
            return Ok(Some(frame));
        }
        // Why the stream ended comes before what that did to a frame.
        match self.end.lock().unwrap().clone() {
            Some(why) => Err(why),
            None => next.map_err(protocol),
        }
    }

    /// No more from the app: what is queued still goes, except a paste.
    fn finish(&self) {
        self.up.lock().unwrap().take();
    }

    /// Sends `request` and returns the one answer (`Error` as `Remote`).
    async fn request(&self, request: &mp::Request) -> Result<mp::Response, LinkError> {
        self.msg(tag::REQUEST, request).await?;
        loop {
            match self.next().await? {
                Some(frame) if frame.tag == tag::RESPONSE => {
                    return match mp::decode(&frame.body).map_err(protocol)? {
                        mp::Response::Error(message) => Err(LinkError::Remote { message }),
                        response => Ok(response),
                    };
                }
                Some(_) => continue,
                None => return Err(LinkError::Closed { message: "mm agent ended without an answer".into() }),
            }
        }
    }
}

/// One request on its own stream, as the node expects.
async fn one(host: &RemoteHost, machine: Option<String>, request: mp::Request) -> Result<mp::Response, LinkError> {
    Agent::open(host, machine).await?.request(&request).await
}

fn wrong(response: mp::Response) -> LinkError {
    LinkError::Protocol { message: format!("unexpected manymux answer: {response:?}") }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MmSession {
    /// The name in `machine/name`; the user can change it.
    pub name: String,
    /// What the program says it is doing (its terminal title).
    pub title: String,
    pub command: String,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    pub attached: u32,
    /// Seconds since the last output.
    pub idle_secs: u64,
    /// Bells since somebody last looked.
    pub bells: u64,
    /// Unix seconds.
    pub started: u64,
}

impl From<mp::SessionInfo> for MmSession {
    fn from(s: mp::SessionInfo) -> Self {
        Self {
            name: s.name,
            title: s.title,
            command: s.command,
            pid: s.pid,
            cols: s.size.cols,
            rows: s.size.rows,
            attached: s.attached as u32,
            idle_secs: s.idle,
            bells: s.bells,
            started: s.started.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MmSpawn {
    /// None: named after the command.
    pub name: Option<String>,
    /// Empty: the user's login shell.
    pub command: Vec<String>,
    /// None: the home directory.
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MmPeek {
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    /// Terminal bytes that paint the screen; feed them to a terminal of
    /// `cols` x `rows`.
    pub screen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MmEventKind {
    Bell,
    Notify { title: String, body: String },
    TitleChanged { title: String },
    Exited { code: i32 },
    Started,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MmEvent {
    /// The machine, as the hub's node names it (its host name for itself).
    pub machine: String,
    pub session: String,
    pub title: String,
    pub kind: MmEventKind,
    /// Clients attached to that session when it happened; 0 = nobody saw it.
    pub attached: u32,
}

impl From<mp::HostedEvent> for MmEvent {
    fn from(e: mp::HostedEvent) -> Self {
        let kind = match e.event.kind {
            mp::EventKind::Bell => MmEventKind::Bell,
            mp::EventKind::Notify { title, body } => MmEventKind::Notify { title, body },
            mp::EventKind::TitleChanged(title) => MmEventKind::TitleChanged { title },
            mp::EventKind::Exited(code) => MmEventKind::Exited { code },
            mp::EventKind::Started => MmEventKind::Started,
        };
        Self { machine: e.host, session: e.event.session, title: e.event.title, kind, attached: e.event.attached as u32 }
    }
}

/// `machine`: None is the machine this etd runs on, else the name of another
/// machine of the network (reached through this etd).
#[uniffi::export(async_runtime = "tokio")]
impl RemoteHost {
    /// The machines the hub's manymux node watches (not the hub itself).
    pub async fn machines(&self) -> Result<Vec<String>, LinkError> {
        match self.call(Request::Machines).await? {
            Response::Machines(list) => Ok(list),
            other => Err(unexpected(other)),
        }
    }

    /// `exec` on another machine of the network, through this etd.
    pub async fn exec_on(&self, machine: String, script: String) -> Result<ExecResult, LinkError> {
        match self.call(Request::ExecOn { host: machine, script }).await? {
            Response::ExecResult { output, exit_code, truncated } => Ok(ExecResult { output, exit_code, truncated }),
            other => Err(unexpected(other)),
        }
    }

    pub async fn mm_list(&self, machine: Option<String>) -> Result<Vec<MmSession>, LinkError> {
        match one(self, machine, mp::Request::List).await? {
            mp::Response::Sessions(list) => Ok(list.into_iter().map(MmSession::from).collect()),
            other => Err(wrong(other)),
        }
    }

    /// Starts a session. Returns the name it got.
    pub async fn mm_spawn(&self, machine: Option<String>, spec: MmSpawn) -> Result<String, LinkError> {
        let spec = mp::SpawnSpec {
            name: spec.name,
            command: spec.command,
            cwd: spec.cwd,
            size: mp::Size::new(spec.cols, spec.rows).sane(),
            label: None,
        };
        match one(self, machine, mp::Request::Spawn(spec)).await? {
            mp::Response::Spawned { name } => Ok(name),
            other => Err(wrong(other)),
        }
    }

    /// Ends a session (SIGHUP to its process group).
    pub async fn mm_kill(&self, machine: Option<String>, name: String) -> Result<(), LinkError> {
        match one(self, machine, mp::Request::Kill { name }).await? {
            mp::Response::Ok => Ok(()),
            other => Err(wrong(other)),
        }
    }

    /// Renames a session. The node cleans the name (letters, digits, `-_.`);
    /// list again to see what it became.
    pub async fn mm_rename(&self, machine: Option<String>, name: String, to: String) -> Result<(), LinkError> {
        match one(self, machine, mp::Request::Rename { name, to }).await? {
            mp::Response::Ok => Ok(()),
            other => Err(wrong(other)),
        }
    }

    /// Screens without attaching (thumbnails). Empty `names`: every session.
    pub async fn mm_peek(&self, machine: Option<String>, names: Vec<String>) -> Result<Vec<MmPeek>, LinkError> {
        match one(self, machine, mp::Request::Peek { names }).await? {
            mp::Response::Peeked(list) => {
                Ok(list.into_iter().map(|p| MmPeek { name: p.name, cols: p.size.cols, rows: p.size.rows, screen: p.screen }).collect())
            }
            other => Err(wrong(other)),
        }
    }

    /// Attaches to a session. `history`: lines of scrollback to send first.
    /// `read_only`: watch without typing and without changing the size.
    pub async fn mm_attach(
        &self,
        machine: Option<String>,
        name: String,
        cols: u16,
        rows: u16,
        history: u32,
        read_only: bool,
    ) -> Result<Arc<MmAttachment>, LinkError> {
        let agent = Agent::open(self, machine).await?;
        let request = mp::Request::Attach { name, size: mp::Size::new(cols, rows).sane(), history, read_only };
        match agent.request(&request).await? {
            mp::Response::Attached { size, read_only: honoured, .. } => {
                if read_only && !honoured {
                    return Err(LinkError::Remote { message: "this machine's manymux cannot attach read-only".into() });
                }
                let size = MmSize { cols: size.cols, rows: size.rows };
                Ok(Arc::new(MmAttachment { agent, size: std::sync::Mutex::new(size), read_only }))
            }
            other => Err(wrong(other)),
        }
    }

    /// Bells, notifications, titles, starts and exits on the hub and every
    /// machine its node watches, as one feed.
    pub async fn mm_events(&self) -> Result<Arc<MmEvents>, LinkError> {
        let agent = Agent::open(self, None).await?;
        match agent.request(&mp::Request::Events).await? {
            mp::Response::Ok => Ok(Arc::new(MmEvents { agent })),
            other => Err(wrong(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MmOutput {
    /// Terminal output. The first one after attaching repaints the screen.
    Data { bytes: Vec<u8> },
    /// Scrollback lines, before the first `Data` (when `history` > 0).
    History { bytes: Vec<u8> },
    /// The whole screen again, after `resync()`.
    Resync { bytes: Vec<u8> },
    /// The size the session took (the smallest of all attached clients).
    Size { cols: u16, rows: u16 },
    /// Something in another session on the same machine.
    Event { event: MmEvent },
    /// The answer to `rename()`: the new name, or why not.
    Renamed { name: Option<String>, refused: Option<String> },
    /// The session's process ended. Nothing follows.
    Exit { code: i32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MmSize {
    pub cols: u16,
    pub rows: u16,
}

/// A live session. Read with `next`; type with `write`.
#[derive(uniffi::Object)]
pub struct MmAttachment {
    agent: Agent,
    /// The attach answer's, then each `Size` that `next` returned.
    size: std::sync::Mutex<MmSize>,
    read_only: bool,
}

#[uniffi::export(async_runtime = "tokio")]
impl MmAttachment {
    /// The size the session has now: the attach answer's, then the last
    /// `Size` that `next` returned.
    pub fn current_size(&self) -> MmSize {
        *self.size.lock().unwrap()
    }

    /// `current_size().cols`.
    pub fn cols(&self) -> u16 {
        self.current_size().cols
    }

    /// `current_size().rows`.
    pub fn rows(&self) -> u16 {
        self.current_size().rows
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// The next output. Liveness pings are answered here. After `Exit`, or a
    /// detach, an error: `NotPaired` after a revoke, `Closed` when the stream
    /// ended (attach again), `Remote` when `mm agent` failed.
    pub async fn next(&self) -> Result<MmOutput, LinkError> {
        loop {
            let Some(frame) = self.agent.next().await? else {
                return Err(LinkError::Closed { message: "session stream ended".into() });
            };
            return Ok(match frame.tag {
                tag::DATA => MmOutput::Data { bytes: frame.body },
                tag::HISTORY => MmOutput::History { bytes: frame.body },
                tag::RESYNC => MmOutput::Resync { bytes: frame.body },
                tag::SIZE => {
                    let size: mp::Size = decode(&frame.body)?;
                    *self.size.lock().unwrap() = MmSize { cols: size.cols, rows: size.rows };
                    MmOutput::Size { cols: size.cols, rows: size.rows }
                }
                tag::EVENT => MmOutput::Event { event: decode::<mp::HostedEvent>(&frame.body)?.into() },
                tag::RENAME => match decode::<mp::Renamed>(&frame.body)? {
                    mp::Renamed::Name(name) => MmOutput::Renamed { name: Some(name), refused: None },
                    mp::Renamed::Refused(why) => MmOutput::Renamed { name: None, refused: Some(why) },
                },
                tag::EXIT => MmOutput::Exit { code: decode(&frame.body)? },
                tag::PING => {
                    // Answering once means answering always: the node then
                    // detaches a client silent for 45 s (a suspended app).
                    // Not waited for: the next output comes at once, also
                    // while the uplink is busy.
                    self.agent.pong.notify_one();
                    continue;
                }
                // PARK and anything newer than this build.
                _ => continue,
            });
        }
    }

    /// Keystrokes (and pastes of text).
    pub async fn write(&self, bytes: Vec<u8>) -> Result<(), LinkError> {
        self.agent.frame(tag::DATA, &bytes).await
    }

    /// Asks for a size; `Size` in `next` says what the session took.
    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), LinkError> {
        self.agent.msg(tag::RESIZE, &mp::Size::new(cols, rows).sane()).await
    }

    /// Asks for a new name; the answer is `Renamed` in `next`.
    pub async fn rename(&self, to: String) -> Result<(), LinkError> {
        self.agent.msg(tag::RENAME, &to).await
    }

    /// Asks for the whole screen again; it comes as `Resync`.
    pub async fn resync(&self) -> Result<(), LinkError> {
        self.agent.frame(tag::RESYNC, &[]).await
    }

    /// Sends an image file. The machine saves it and types its path into the
    /// session. `kind`: the file extension (`png`, `jpg`, `gif`, `webp`).
    /// Keystrokes written meanwhile go before the rest of it; a second paste
    /// waits for the first.
    pub async fn paste(&self, kind: String, bytes: Vec<u8>) -> Result<(), LinkError> {
        let kind = match kind.trim().to_ascii_lowercase().as_str() {
            "jpeg" => "jpg".to_string(),
            known if PASTE_KINDS.contains(&known) => known.to_string(),
            _ => return Err(LinkError::Invalid { message: format!("cannot paste {kind:?}, only {}", PASTE_KINDS.join(", ")) }),
        };
        if bytes.is_empty() {
            return Err(LinkError::Invalid { message: "the image is empty".into() });
        }
        if bytes.len() > mp::MAX_PASTE {
            return Err(LinkError::Invalid { message: format!("{} bytes; the limit is {}", bytes.len(), mp::MAX_PASTE) });
        }
        self.agent.send(Up::Paste { kind, bytes }).await
    }

    /// Leaves the session running and closes this stream. A paste still on
    /// its way is dropped.
    pub async fn detach(&self) {
        if tokio::time::timeout(DETACH_WAIT, self.agent.frame(tag::DETACH, &[])).await.is_err() {
            self.agent.writing.abort();
        }
        self.agent.finish();
    }
}

/// The event feed from `mm_events`.
#[derive(uniffi::Object)]
pub struct MmEvents {
    agent: Agent,
}

#[uniffi::export(async_runtime = "tokio")]
impl MmEvents {
    pub async fn next(&self) -> Result<MmEvent, LinkError> {
        loop {
            let Some(frame) = self.agent.next().await? else {
                return Err(LinkError::Closed { message: "event feed ended".into() });
            };
            // A node sends nothing else here, and no PING (manymux
            // `pump_events`). It must get no answer either: the node ends the
            // feed at the first frame from the app.
            if frame.tag == tag::EVENT {
                return Ok(decode::<mp::HostedEvent>(&frame.body)?.into());
            }
        }
    }

    pub async fn close(&self) {
        self.agent.finish();
    }
}
