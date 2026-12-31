//! et/1: the protocol between E.T. and `etd`, over iroh.
//!
//! - One iroh connection per E.T. session. Each operation opens one bi-stream.
//! - The first frame on a stream is a [`Request`]; `etd` answers with one
//!   [`Response`] frame. `Control` then carries [`ControlFrame`]s down and raw
//!   bytes up (tmux stdin). `Upload` sends its raw bytes after the request.
//!   `Deliver` answers `Progress` frames, then `Delivered`.
//! - A frame is a big-endian `u32` length, then a postcard body.
//! - postcard is positional. New variants go at the end of an enum, so an
//!   older peer still decodes what it knows. Any other change (reorder,
//!   remove, a new field) is a new ALPN. No users yet: no compatibility code.
//! - A device that is not paired may send only `Pair`.
use anyhow::{bail, Context};
use iroh::endpoint::{RecvStream, SendStream};
use iroh::{EndpointAddr, EndpointId};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

pub mod abilities;
pub mod agents;
pub mod alike;
pub mod autopilot;
pub mod board;
pub mod children;
pub mod confirm;
mod cron;
pub mod evidence;
pub mod files;
pub mod hints;
pub mod live;
pub mod locks;
pub mod logbook;
pub mod network;
pub mod private;
/// Own relays (`ETD_RELAYS`) or n0's: the endpoint builder for both.
pub mod relays;
pub mod repos;
pub mod review;
/// et-udp/1: UDP port forwards, on their own connection.
pub mod signed;
pub mod time;
pub mod udp;
pub mod waiting;
pub mod watch;

pub const ALPN: &[u8] = b"et/1";

/// Frames larger than this are refused.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Largest `Upload`.
pub const MAX_UPLOAD: u64 = 32 * 1024 * 1024;

/// `Exec` output beyond this is cut off.
pub const MAX_EXEC_OUTPUT: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Request {
    Hello {
        app: String,
    },
    ListSessions,
    Control {
        target: Target,
    },
    Ping,
    /// The secret from a pairing [`Ticket`].
    Pair {
        secret: [u8; 32],
        device_name: String,
    },
    /// `/bin/sh -c` with the user's login environment; stderr joined to stdout.
    Exec {
        script: String,
    },
    /// `len` raw bytes follow. `path` is absolute or starts with `~/`, and must
    /// be inside the user's home directory. Parent directories are made.
    Upload {
        path: String,
        len: u64,
    },
    /// A pipe to `mm agent` (manymux): on this machine (`None`), or on the
    /// machine of the network called `host`, through this one. After
    /// `AgentStarted` the stream carries `ControlFrame`s down and raw bytes
    /// up, as `Control`.
    Agent {
        host: Option<String>,
    },
    /// `Exec` on the machine of the network called `host`, through this one.
    ExecOn {
        host: String,
        script: String,
    },
    /// The machines this machine's manymux node watches (`mm hosts`).
    Machines,
    /// Join this machine's network with an invite's secret. A device that is
    /// not a member may send this (as `Pair`). `Pair` is `Join` with
    /// `kind: Device`.
    Join {
        secret: [u8; 32],
        name: String,
        kind: network::Kind,
    },
    /// The network document (any member).
    Network,
    /// A newer document from another machine of the network (machines only).
    NetworkUpdate {
        network: network::Signed,
    },
    /// An invite link for a new member of `kind` (any member).
    Invite {
        kind: network::Kind,
    },
    /// A session on the sending machine wants someone (machines only). A
    /// machine with a push command runs it; others ignore it.
    Notify {
        note: Note,
    },
    /// The app is open until `until` (Unix seconds): no pushes until then
    /// (any member; the app sends it every 20 s while open).
    Foreground {
        until: u64,
    },
    /// The network key changed because a machine was revoked (machines
    /// only). `chain`: every key change of the network, oldest first; `key`:
    /// the secret half of the last one's new key.
    NetworkRotate {
        chain: Vec<network::Rotation>,
        key: [u8; 32],
    },
    /// Take the files of iroh-blobs collection `hash` from the sender: this
    /// etd fetches it over this same connection (the sender serves it there),
    /// then writes it to `~/etd-downloads/`. `Progress` frames, then
    /// `Delivered`. `session`: also type the paths into that manymux session.
    Deliver {
        hash: [u8; 32],
        session: Option<String>,
    },
    /// Local socket only (`etd send`): send `paths` (files or folders) to the
    /// machine of the network called `to`, with `Deliver`. `Progress` frames,
    /// then the machine's `Delivered`. Since 0.0.53 `to` can be a device: the
    /// files wait here for it (`Inbox`).
    Send {
        paths: Vec<String>,
        to: String,
        session: Option<String>,
    },
    /// The files delivered to this machine that are still on disk, newest
    /// first. On the local socket (`etd files`): those of every machine.
    Shared,
    /// Offer `path` (inside `~/etd-downloads/`) for a `Blobs` fetch, while
    /// this stream stays open.
    Offer {
        path: String,
    },
    /// The rest of this stream is an iroh-blobs request, served from the
    /// offered collections only.
    Blobs,
    /// Use a shared file again: type `path` into `session` here (`to` is
    /// this machine), or send it to the machine `to` and type it there.
    /// `Progress` frames, then `Delivered`.
    Share {
        path: String,
        to: String,
        session: Option<String>,
    },
    /// Delete a shared file or folder (inside `~/etd-downloads/`).
    Unshare {
        path: String,
    },
    /// Is this machine a Logbook archive, and which manymux sessions of the
    /// asking machine must it not record (any member).
    LogInfo,
    /// Logbook (machines only, to an archive): `bytes` of the transcript
    /// `session_id` of the sending machine, from `offset` in its file. Whole
    /// lines only. Empty `bytes`: only `meta`, and the archive's offset.
    /// `offset` above the archive's: the bytes between are skipped (not
    /// recorded). Below: nothing is written. `LogAck` either way.
    LogAppend {
        session_id: String,
        meta: logbook::LogMeta,
        offset: u64,
        bytes: Vec<u8>,
    },
    /// The Logbook archives of the network, as this machine sees them (any
    /// member): `Machines([name])`, the one to use first.
    LogArchives,
    /// Logbook, to an archive (any member): the transcripts that changed at
    /// or after `since` (Unix seconds; 0: all). `LogList`.
    LogSessions {
        since: u64,
    },
    /// Logbook, to an archive (any member): the archive's copy of a
    /// transcript from byte `from` (from the next line start, if `from` is
    /// inside a line), as `LogChunk` frames, then new lines as they come,
    /// until the asker finishes its side.
    LogRead {
        machine: String,
        session_id: String,
        from: u64,
    },
    /// Logbook, to an archive (any member): record a manymux session of a
    /// machine, or not. `Pong`.
    LogPause {
        machine: String,
        mm_session: String,
        paused: bool,
    },
    /// Logbook, to an archive (any member): the last report (`refresh`
    /// false), or a new one (`ReportProgress` frames first). `Report`.
    Report {
        refresh: bool,
    },
    /// Logbook, to an archive (any member): the owner accepts or edits a
    /// report's proposal (JSON). `Pong`.
    Grouping {
        change_json: String,
    },
    /// Logbook, to an archive (any member): the selection as a Markdown
    /// file to the machine `to`, typed into `session` there (empty: not
    /// typed). `Progress` frames, then `Delivered`.
    LogSend {
        selection: logbook::LogSelection,
        to: String,
        session: String,
    },
    /// Any member: the AI agents of this machine (et-ios PLAN-multi-agent
    /// §4.1). `Agents`.
    Agents,
    /// Logbook, to an archive (any member): one short line set per
    /// transcript that changed at or after `since` (et-ios
    /// PLAN-logbook-v2 §4.5). `Overview`.
    LogOverview {
        since: u64,
    },
    /// Logbook, to an archive (any member): the friction signals found in
    /// the transcripts at or after `since` (PLAN-logbook-v2 §4.3). `Signals`.
    LogSignals {
        since: u64,
    },
    /// Any member: this machine's agent instruction files (the allow-list
    /// of PLAN-logbook-v2 D9). `AgentConfig`.
    AgentConfig,
    /// Logbook, to an archive (any member): the meta agent's last findings
    /// (`refresh` false), or a new run (`ReportProgress` frames first).
    /// `Meta`.
    Meta {
        refresh: bool,
    },
    /// Logbook, to an archive (any member): the owner accepts, rejects or
    /// edits a finding's proposal (JSON). `Pong`.
    MetaDecision {
        json: String,
    },
    /// Any member: replace an allow-listed agent instruction file with
    /// `content`, if its sha256 is still `base` (empty: the file must not
    /// exist). The old file goes to a backup first. `ConfigWritten`.
    ConfigWrite {
        path: String,
        base: String,
        content: String,
    },
    /// Any member: a TCP connection to `host:port` through this machine, for
    /// LAN web pages in the app (et-ios docs/PLAN-lan.md). `Connected`, then
    /// raw bytes both ways; `Error` unless `ETD_FORWARD` allows the target.
    /// Last in the enum: older peers keep decoding the variants before it.
    Connect {
        host: String,
        port: u16,
    },
    /// Any member: the LAN web pages this machine offers
    /// (`ETD_LAN_BOOKMARKS`). `LanBookmarks`.
    LanBookmarks,
    /// Any member: one Board request (`board::Ask` as JSON; et-ios
    /// docs/PLAN-board.md). The Board's machine answers; another machine
    /// sends it on there. `Board`.
    Board {
        json: String,
    },
    /// Local socket only (`etd forward`): listen on `127.0.0.1` here for
    /// `ports`, and carry each to loopback of the machine `to` (TCP with
    /// `Connect`, UDP with et-udp/1). `Forwarding`, then `ForwardLog` lines,
    /// while the stream stays open (docs/PLAN-udp-forward.md §4.3).
    Forward {
        to: String,
        ports: Vec<ForwardPort>,
    },
    /// The owner's answer to the question `ask_id` (`logbook::Ask::id`) of
    /// the agent in this machine's manymux session `session` (devices only;
    /// et-ios docs/PLAN-focus.md §3.4). Typed only while the agent still
    /// waits at that message. `Answered`.
    Answer {
        session: String,
        ask_id: String,
        text: String,
    },
    /// `Notify` for an agent that asks something: `note.body` is the
    /// question (machines only).
    NotifyAsk {
        note: Note,
        ask: logbook::Ask,
    },
    /// `NetworkRotate` for a managed machine (since 0.0.38): the key changes
    /// without the new key's secret, which a managed machine never holds.
    /// It moves to the last key's document. `Pong`.
    NetworkMoved {
        chain: Vec<network::Rotation>,
    },
    /// Logbook, to an archive (any member; since 0.0.46): what
    /// `LogSessions`, `LogOverview` or `LogSignals` answers for `since`, one
    /// page at a time, so that it never grows past a frame. `after`: the
    /// last page's `next` (None: the first page). `limit`: at most this many
    /// (0: as many as the archive puts on a page). `LogPage`.
    LogPage {
        list: logbook::LogListKind,
        since: u64,
        after: Option<String>,
        limit: u32,
    },
    /// Any member (since 0.0.49): each agent's login, limits and running
    /// processes on this machine (et-ios plans/004 Phase B). The usage APIs
    /// of the agents in `skip_usage` (profile ids) are not asked: another
    /// machine asks for that login, or it waits out a rate limit.
    /// `AgentStatus`.
    AgentStatus {
        skip_usage: Vec<String>,
    },
    /// Any member (since 0.0.52, as the next two): a live session instance
    /// as it is now. `json`: `live::Ask`. `LiveSnapshot`. Which there are:
    /// `Agents`, `live`. Not `Agent`, which is only manymux.
    LiveSnapshot {
        json: String,
    },
    /// Any member: what a live session instance does, from `live::Ask`'s
    /// cursor on, as `LiveEvents` frames until the asker finishes its side
    /// or the instance ends.
    LiveFollow {
        json: String,
    },
    /// Devices only: a prompt, a steer, a follow-up, a stop, or the answer to
    /// a question, for a live session instance. `json`: `live::Command`.
    /// `LiveCommand`.
    LiveCommand {
        json: String,
    },
    /// Devices only (since 0.0.52): starts a managed session, or goes on with
    /// one that ended. `json`: `live::Start`. `LiveStart`.
    LiveStart {
        json: String,
    },
    /// Logbook (machines only, to an archive; since 0.0.52): the entry that
    /// Pi is at in the transcript `session_id`, when that is not its last
    /// line's (`/tree` with no new line). None: the last line's again.
    /// `Pong`.
    LogLeaf {
        session_id: String,
        leaf: Option<String>,
    },
    /// Any member (since 0.0.53, as the next two): the files that wait on
    /// this machine for the asker (`etd send <path> <device>`), newest first.
    /// Only its own: the id is the connection's. `InboxList`. It fetches one
    /// with `Blobs`.
    Inbox,
    /// Any member: the asker has the file `hash` (`InboxItem::hash`), or does
    /// not want it: this machine keeps it no longer. `Pong`, also when it is
    /// gone already.
    Done {
        hash: [u8; 32],
    },
    /// `Notify` for a file that waits on the sending machine (machines only):
    /// a push to the device `to` alone. `Pong`.
    NotifyFile {
        to: EndpointId,
        item: InboxItem,
    },
    /// Local socket only (`etd join`, since 0.0.53): this etd joins the
    /// network of the machine that made the invite `url`, as the machine
    /// `name`. `Joined`, without the network key.
    JoinNetwork {
        url: String,
        name: String,
    },
    /// Logbook, to an archive (any member; since 0.0.53): the turns in which
    /// people or agents said every word of `query`, or words that start with
    /// them, newest first. `limit`: at most this many (0: 50, at most 200).
    /// `cursor`: the last answer's `next` (None: the first page). `LogSearch`.
    LogSearch {
        query: String,
        limit: u32,
        cursor: Option<String>,
    },
    /// To the machine of manymux session `session` (any member; after
    /// 0.0.52, Board #448): what `folder`, where a process of that session
    /// works, has changed: not committed yet, or with `since_start` since the
    /// session began. Read-only. `FolderChanges`.
    FolderChanges {
        session: String,
        folder: String,
        since_start: bool,
    },
    /// Logbook, to an archive (any member; after 0.0.52, Board #451): the
    /// tokens of its transcripts since `since` (Unix seconds), by project,
    /// model, agent and machine; with `task`, only those of manymux sessions
    /// `task-<task>`. `LogUsage`.
    LogUsage {
        since: u64,
        task: Option<u32>,
    },
    /// A device only (after 0.0.52, Board #452): `port` of this machine's
    /// loopback for that device, while manymux session `session` runs here
    /// and for an hour at most (`open`), or no more (`!open`). Meanwhile its
    /// `Connect` to `localhost:<port>` (or `127.0.0.1`, `[::1]`) reaches
    /// that port. `LocalPort`.
    LocalPort {
        session: String,
        port: u16,
        open: bool,
    },
    /// A device only (after 0.0.53, et-ios Board #353): a `watch::Op` as
    /// JSON: tell the devices once when text appears in the future output of
    /// one of this machine's manymux sessions. `Watch`.
    Watch {
        json: String,
    },
}

/// One port of `etd forward`: `local` on `127.0.0.1` here carries to `port`
/// on loopback of the other machine.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForwardPort {
    pub udp: bool,
    pub local: u16,
    pub port: u16,
}

/// A file or folder delivered to a machine (`Shared`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedItem {
    /// The network's name for the machine it is on.
    pub machine: String,
    /// Its top-level path there.
    pub path: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    /// The sender's member name.
    pub from: String,
    /// Unix seconds.
    pub received: u64,
    pub session: Option<String>,
}

/// A file or folder that waits on a machine for one device (`Inbox`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxItem {
    /// The root hash of its collection, for `Blobs` and `Done`.
    pub hash: [u8; 32],
    /// The network's name for the machine it waits on, which sent it.
    pub machine: String,
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
    /// Unix seconds.
    pub sent: u64,
}

/// What a push says. `machine` is the network's name for the machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Note {
    /// `bell`, `notify` or `exit`.
    pub kind: String,
    pub machine: String,
    pub session: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Target {
    /// Attach to an existing session by exact name.
    Attach(String),
    /// Attach, or create the session if it does not exist.
    AttachOrCreate(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Response {
    HostInfo(HostInfo),
    Sessions(Vec<SessionInfo>),
    /// `tmux -C` started; `ControlFrame`s follow.
    ControlStarted,
    Pong,
    Error(String),
    Paired {
        host_name: String,
    },
    /// Wrong or used secret, or too many tries. The connection closes after it.
    Rejected(String),
    /// `exit_code` None: killed by a signal or by the time limit.
    ExecResult {
        output: Vec<u8>,
        exit_code: Option<i32>,
        truncated: bool,
    },
    /// The absolute path written.
    Uploaded {
        path: String,
    },
    /// `mm agent` started; `ControlFrame`s follow.
    AgentStarted,
    Machines(Vec<String>),
    /// The network after the join. `network_key`: the network key's secret
    /// half, for a machine only.
    Joined {
        network: network::Signed,
        network_key: Option<[u8; 32]>,
    },
    NetworkDoc(network::Signed),
    Invitation {
        url: String,
    },
    /// Payload bytes of a `Deliver` so far.
    Progress {
        done: u64,
        total: u64,
    },
    /// The top-level paths written (one per file or folder sent); none when
    /// they wait for a device (`Inbox`). `typed`: they were typed into the
    /// session.
    Delivered {
        paths: Vec<String>,
        typed: bool,
    },
    SharedList(Vec<SharedItem>),
    /// The offered collection's root hash and its size in bytes.
    Offered {
        hash: [u8; 32],
        total: u64,
    },
    /// `paused`: the asker's manymux sessions that this archive does not
    /// record. Empty when `archive` is false.
    LogInfo {
        archive: bool,
        paused: Vec<String>,
    },
    /// The source offset the archive has for that transcript: send from here.
    LogAck {
        offset: u64,
    },
    LogList(Vec<logbook::LogEntry>),
    /// Whole lines of a transcript; `offset`: the byte after them. `live`:
    /// the bytes the archive had when `LogRead` came are all sent (true on
    /// the chunk that reaches their end, or on an empty chunk).
    LogChunk {
        offset: u64,
        bytes: Vec<u8>,
        live: bool,
    },
    ReportProgress {
        stage: String,
        done: u32,
        total: u32,
    },
    /// The report as JSON (PLAN-logbook §4.4, with "id" and "taken").
    Report {
        json: String,
    },
    /// `agents::AgentsInfo` as JSON.
    Agents {
        json: String,
    },
    /// The overview of the transcripts as JSON (PLAN-logbook-v2 §4.5).
    Overview {
        json: String,
    },
    /// The friction signals as JSON (PLAN-logbook-v2 §4.3).
    Signals {
        json: String,
    },
    /// The machine's agent instruction files as JSON (PLAN-logbook-v2 A3).
    AgentConfig {
        json: String,
    },
    /// The meta agent's findings as JSON (PLAN-logbook-v2 §4.3).
    Meta {
        json: String,
    },
    /// `ConfigWrite` is done; `backup`: where the old file is (empty: there
    /// was none).
    ConfigWritten {
        backup: String,
    },
    /// `Connect` worked: raw bytes follow, both ways, until either side
    /// closes or the stream is idle for 10 minutes.
    Connected,
    LanBookmarks(Vec<LanBookmark>),
    /// `board::Reply` as JSON.
    Board {
        json: String,
    },
    /// `Forward`: the listeners are open.
    Forwarding {
        ports: Vec<ForwardPort>,
    },
    /// `Forward`: a line for the person who runs `etd forward`.
    ForwardLog(String),
    /// `Answer`: typed and sent, or not typed because the agent has moved on.
    Answered {
        typed: bool,
    },
    /// `next`: ask for the page after this one with it (None: this is the
    /// last page).
    LogPage {
        page: logbook::LogPage,
        next: Option<String>,
    },
    /// `agents::AgentStatus` as JSON.
    AgentStatus {
        json: String,
    },
    /// `live::Answer` as JSON: `snapshot` or `error`.
    LiveSnapshot {
        json: String,
    },
    /// `live::Answer` as JSON: `snapshot`, `events`, `end` or `error`.
    LiveEvents {
        json: String,
    },
    /// `live::Answer` as JSON: `command` or `error`.
    LiveCommand {
        json: String,
    },
    /// `live::Answer` as JSON: `started` or `error`.
    LiveStart {
        json: String,
    },
    InboxList(Vec<InboxItem>),
    /// The turns found, as JSON: `{"hits":[…],"next":…}`.
    LogSearch {
        json: String,
    },
    /// `review::FolderChanges`, as JSON.
    FolderChanges {
        json: String,
    },
    /// `logbook::UsageReport`, as JSON.
    LogUsage {
        json: String,
    },
    /// Until when the port is open (Unix seconds); 0: closed.
    LocalPort {
        until: u64,
    },
    /// `watch::Reply`, as JSON.
    Watch {
        json: String,
    },
}

/// A LAN web page a machine offers to the app (`ETD_LAN_BOOKMARKS`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanBookmark {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostInfo {
    pub host_name: String,
    pub os: String,
    pub etd_version: String,
    pub tmux: TmuxStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TmuxStatus {
    Found(TmuxInstall),
    /// What the search tried, for the "tmux not found" screen.
    NotFound(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TmuxInstall {
    pub path: String,
    pub version: String,
    /// The `TMUX_TMPDIR` that tmux runs with. None: tmux's default.
    pub tmpdir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    /// tmux's `$n` id.
    pub id: String,
    pub name: String,
    pub windows: u32,
    pub attached: u32,
}

/// Down a `Control` or `Agent` stream, after `ControlStarted` or `AgentStarted`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ControlFrame {
    Stdout(Vec<u8>),
    Stderr(String),
    /// The process (tmux, or `mm agent`) exited. None: killed by a signal.
    Exit(Option<i32>),
}

/// What the pairing QR code carries, as `et://pair?t=<BASE32>`. Upper case
/// lets the QR code use its compact alphanumeric mode for the payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ticket {
    pub addr: EndpointAddr,
    pub secret: [u8; 32],
    /// Unix seconds.
    pub expires: u64,
    pub host_name: String,
}

const TICKET_PREFIX: &str = "et://pair?t=";

impl Ticket {
    pub fn to_url(&self) -> anyhow::Result<String> {
        let bytes = postcard::to_stdvec(self)?;
        Ok(format!("{TICKET_PREFIX}{}", data_encoding::BASE32_NOPAD.encode(&bytes)))
    }

    pub fn from_url(url: &str) -> anyhow::Result<Self> {
        let body = url.trim().strip_prefix(TICKET_PREFIX).context("not an et://pair link")?;
        let bytes = data_encoding::BASE32_NOPAD.decode(body.to_ascii_uppercase().as_bytes()).context("bad ticket")?;
        postcard::from_bytes(&bytes).context("bad ticket")
    }
}

pub fn encode<T: Serialize>(value: &T) -> anyhow::Result<Vec<u8>> {
    let body = postcard::to_stdvec(value)?;
    if body.len() > MAX_FRAME {
        bail!("frame too large: {} bytes", body.len());
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Takes the first whole frame out of `buf`, which has what arrived so far.
/// None: more has to come. For a reader that can be cancelled at any time.
pub fn take_frame<T: DeserializeOwned>(buf: &mut Vec<u8>) -> anyhow::Result<Option<T>> {
    let Some((len, rest)) = buf.split_first_chunk::<4>() else { return Ok(None) };
    let len = u32::from_be_bytes(*len) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len} bytes");
    }
    let Some(body) = rest.get(..len) else { return Ok(None) };
    let frame = postcard::from_bytes(body).context("decode frame")?;
    buf.drain(..4 + len);
    Ok(Some(frame))
}

pub async fn write_frame<T: Serialize>(send: &mut SendStream, value: &T) -> anyhow::Result<()> {
    send.write_all(&encode(value)?).await.context("write frame")?;
    Ok(())
}

/// Reads one frame. `Ok(None)`: the stream finished cleanly before a frame.
pub async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream) -> anyhow::Result<Option<T>> {
    read_frame_max(recv, MAX_FRAME).await
}

/// `read_frame` with a lower limit than `MAX_FRAME`: for a peer that is not
/// known yet. A longer frame is refused at its length, before its body.
pub async fn read_frame_max<T: DeserializeOwned>(recv: &mut RecvStream, max: usize) -> anyhow::Result<Option<T>> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e).context("read frame length"),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > max.min(MAX_FRAME) {
        bail!("frame too large: {len} bytes");
    }
    let body = read_body(recv, len).await.context("read frame body")?;
    Ok(Some(postcard::from_bytes(&body).context("decode frame")?))
}

/// The first allocation for a frame's body.
const BODY_START: usize = 64 * 1024;

/// Reads `len` bytes. The buffer grows with what has arrived (at most twice
/// that, from `BODY_START`): a peer that sends only a large length costs no
/// large allocation.
pub async fn read_body<R: AsyncRead + Unpin>(recv: &mut R, len: usize) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    while body.len() < len {
        let have = body.len();
        let next = len.min((2 * have).max(BODY_START));
        body.reserve_exact(next - have);
        body.resize(next, 0);
        recv.read_exact(&mut body[have..]).await?;
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip() {
        let frame = ControlFrame::Stdout(b"%begin 1 2 1\n".to_vec());
        let bytes = encode(&frame).unwrap();
        assert_eq!(u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize, bytes.len() - 4);
        let back: ControlFrame = postcard::from_bytes(&bytes[4..]).unwrap();
        assert_eq!(back, frame);
        // The same in pieces, with the next one behind it.
        let mut buf = Vec::new();
        for byte in &bytes {
            assert!(take_frame::<ControlFrame>(&mut buf).unwrap().is_none());
            buf.push(*byte);
        }
        buf.extend_from_slice(&bytes);
        assert_eq!(take_frame(&mut buf).unwrap(), Some(frame.clone()));
        assert_eq!((take_frame(&mut buf).unwrap(), buf.len()), (Some(frame), 0));
        assert!(take_frame::<ControlFrame>(&mut vec![0xff; 5]).is_err());
    }

    /// Gives out `sent` bytes and records the largest buffer it was asked to fill.
    struct Peer {
        sent: usize,
        asked: usize,
    }

    impl AsyncRead for Peer {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.asked = self.asked.max(buf.remaining());
            // Small pieces, as from the network; at `sent` the stream ends.
            let n = self.sent.min(buf.remaining()).min(1200);
            buf.put_slice(&[7; 1200][..n]);
            self.sent -= n;
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A large length alone costs one small buffer, not `len` bytes.
    #[tokio::test]
    async fn a_body_is_allocated_as_it_arrives() {
        let mut stalls = Peer { sent: 0, asked: 0 };
        read_body(&mut stalls, MAX_FRAME).await.unwrap_err();
        assert_eq!(stalls.asked, BODY_START);
        let mut stops = Peer { sent: BODY_START + 1, asked: 0 };
        read_body(&mut stops, MAX_FRAME).await.unwrap_err();
        assert_eq!(stops.asked, BODY_START, "twice what arrived");
        for len in [0, 1, BODY_START, BODY_START + 1, 1_000_000] {
            let body = read_body(&mut Peer { sent: len, asked: 0 }, len).await.unwrap();
            assert_eq!((body.len(), body.capacity()), (len, len));
            assert!(body.iter().all(|b| *b == 7));
        }
    }

    #[test]
    fn ticket_round_trip() {
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let ticket = Ticket {
            addr: EndpointAddr::new(id)
                .with_relay_url("https://relay.example./".parse().unwrap())
                .with_ip_addr("192.168.0.2:4000".parse().unwrap()),
            secret: [9; 32],
            expires: 1_800_000_000,
            host_name: "box".into(),
        };
        let url = ticket.to_url().unwrap();
        assert!(url.starts_with("et://pair?t="));
        assert_eq!(Ticket::from_url(&url).unwrap(), ticket);
        assert!(Ticket::from_url("et://pair?t=zz1").is_err());
    }

    /// postcard writes the variant index first: the numbers in PROTOCOL.md
    /// (and in et-ios PLAN-logbook-v2 §4.4) must not move.
    #[test]
    fn logbook_v2_request_numbers() {
        let index = |r: &Request| postcard::to_allocvec(r).unwrap()[0];
        assert_eq!(index(&Request::Agents), 33);
        assert_eq!(index(&Request::LogOverview { since: 0 }), 34);
        assert_eq!(index(&Request::LogSignals { since: 0 }), 35);
        assert_eq!(index(&Request::AgentConfig), 36);
        assert_eq!(index(&Request::Meta { refresh: false }), 37);
        assert_eq!(index(&Request::MetaDecision { json: String::new() }), 38);
        assert_eq!(index(&Request::ConfigWrite { path: String::new(), base: String::new(), content: String::new() }), 39);
        let (session, ask_id, text) = (String::new(), String::new(), String::new());
        assert_eq!(index(&Request::Answer { session, ask_id, text }), 44);
        assert_eq!(index(&Request::NetworkMoved { chain: Vec::new() }), 46);
        assert_eq!(index(&Request::LogPage { list: logbook::LogListKind::Sessions, since: 0, after: None, limit: 0 }), 47);
        assert_eq!(index(&Request::AgentStatus { skip_usage: Vec::new() }), 48);
        assert_eq!(index(&Request::LiveSnapshot { json: String::new() }), 49);
        assert_eq!(index(&Request::LiveFollow { json: String::new() }), 50);
        assert_eq!(index(&Request::LiveCommand { json: String::new() }), 51);
        assert_eq!(index(&Request::LiveStart { json: String::new() }), 52);
        assert_eq!(index(&Request::LogLeaf { session_id: String::new(), leaf: None }), 53);
        assert_eq!(index(&Request::Inbox), 54);
        assert_eq!(index(&Request::Done { hash: [0; 32] }), 55);
        let item = InboxItem { hash: [0; 32], machine: String::new(), name: String::new(), size: 0, is_dir: false, sent: 0 };
        let to = iroh::SecretKey::from_bytes(&[7; 32]).public();
        assert_eq!(index(&Request::NotifyFile { to, item }), 56);
        assert_eq!(index(&Request::JoinNetwork { url: String::new(), name: String::new() }), 57);
        assert_eq!(index(&Request::LogSearch { query: String::new(), limit: 0, cursor: None }), 58);
        assert_eq!(index(&Request::FolderChanges { session: String::new(), folder: String::new(), since_start: false }), 59);
        assert_eq!(index(&Request::LogUsage { since: 0, task: None }), 60);
        assert_eq!(index(&Request::LocalPort { session: String::new(), port: 0, open: false }), 61);
        assert_eq!(index(&Request::Watch { json: String::new() }), 62);
        let finding = logbook::LogSelection::Finding { run_id: String::new(), finding_id: String::new() };
        assert_eq!(postcard::to_allocvec(&finding).unwrap()[0], 2);
        let (run_id, finding_id, proposal_id) = (String::new(), String::new(), String::new());
        assert_eq!(postcard::to_allocvec(&logbook::LogSelection::Proposal { run_id, finding_id, proposal_id }).unwrap()[0], 3);
    }

    /// A whole finding has the bytes it had before `Proposal` (0.0.52), so
    /// older apps and archives still understand each other. One proposal is
    /// a request that an older archive refuses: it never sends the whole
    /// finding instead.
    #[test]
    fn one_proposal_does_not_change_a_findings_bytes() {
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        enum Before {
            Turns { machine: String, session_id: String, turn_ids: Vec<String> },
            ReportSection { report_id: String, project_id: String },
            Finding { run_id: String, finding_id: String },
        }
        let send = |selection| Request::LogSend { selection, to: "hub".into(), session: "s".into() };
        let whole = send(logbook::LogSelection::Finding { run_id: "8".into(), finding_id: "f1".into() });
        let bytes = b"\x20\x02\x018\x02f1\x03hub\x01s";
        assert_eq!(postcard::to_allocvec(&whole).unwrap(), bytes);
        assert_eq!(postcard::from_bytes::<Request>(bytes).unwrap(), whole);

        let one = logbook::LogSelection::Proposal { run_id: "8".into(), finding_id: "f1".into(), proposal_id: "p2".into() };
        assert!(postcard::from_bytes::<Before>(&postcard::to_allocvec(&one).unwrap()).is_err());
        let one = send(one);
        assert_eq!(postcard::from_bytes::<Request>(&postcard::to_allocvec(&one).unwrap()).unwrap(), one);
    }

    #[test]
    fn response_numbers() {
        let index = |r: &Response| postcard::to_allocvec(r).unwrap()[0];
        let json = String::new;
        assert_eq!(index(&Response::Pong), 3);
        assert_eq!(index(&Response::Error(json())), 4);
        assert_eq!(index(&Response::Agents { json: json() }), 24);
        assert_eq!(index(&Response::Answered { typed: true }), 35);
        assert_eq!(index(&Response::AgentStatus { json: json() }), 37);
        assert_eq!(index(&Response::LiveSnapshot { json: json() }), 38);
        assert_eq!(index(&Response::LiveEvents { json: json() }), 39);
        assert_eq!(index(&Response::LiveCommand { json: json() }), 40);
        assert_eq!(index(&Response::LiveStart { json: json() }), 41);
        assert_eq!(index(&Response::InboxList(Vec::new())), 42);
        assert_eq!(index(&Response::LogSearch { json: json() }), 43);
        assert_eq!(index(&Response::FolderChanges { json: json() }), 44);
        assert_eq!(index(&Response::LogUsage { json: json() }), 45);
        assert_eq!(index(&Response::LocalPort { until: 0 }), 46);
        assert_eq!(index(&Response::Watch { json: json() }), 47);
    }
}
