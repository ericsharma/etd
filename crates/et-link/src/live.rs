//! Live sessions for the apps (etd docs/PROTOCOL.md "Live sessions"): what
//! an agent in a manymux session does now, and the owner's commands to it.
//!
//! `RemoteHost::live_sessions` says which there are. `live_follow` gives the
//! state of one and then each newer state: et-link applies the events itself.
//! `live_command` sends a prompt, a steer, a follow-up, a stop or an answer.
use std::sync::Arc;

use et_proto::live::{self, Answer, Ask, Reply, VERSION};
use et_proto::{Request, Response};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use tokio::sync::Mutex;

use crate::{eof, no_answer, unexpected, Abort, LinkError, RemoteHost};

/// Why a live request has no answer.
#[derive(Debug, Clone, uniffi::Error)]
pub enum LiveError {
    /// The etd there is older than 0.0.52, or speaks no version that this
    /// app speaks.
    Unsupported { message: String },
    /// No such session instance now: it ended, or etd started again. Ask
    /// `live_sessions` again.
    Gone { message: String },
    /// etd does not do it: "busy" (too many follow), "bad_request".
    Refused { code: String, message: String },
    /// No answer, as for every request. After a command: it may have arrived.
    Link { error: LinkError },
}

impl std::fmt::Display for LiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported { message } => write!(f, "no live sessions there: {message}"),
            Self::Gone { message } => write!(f, "gone: {message}"),
            Self::Refused { code, message } => write!(f, "refused ({code}): {message}"),
            Self::Link { error } => error.fmt(f),
        }
    }
}

impl std::error::Error for LiveError {}

impl From<LinkError> for LiveError {
    fn from(error: LinkError) -> Self {
        LiveError::Link { error }
    }
}

/// A running agent that reports what it does, in short.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LiveSession {
    /// This process, as this etd knows it: another one after a restart of
    /// either, also in a manymux session of the same name.
    pub instance: String,
    /// Goes up when the agent goes on with another conversation.
    pub generation: u64,
    /// The profile id: "pi".
    pub agent: String,
    pub pid: u32,
    /// The manymux session it runs in now.
    pub mm_session: String,
    /// The conversation, as the Logbook names it.
    pub session_id: String,
    /// "idle", "busy", "waiting" (for the owner) or "detached" (its process
    /// runs, but etd hears nothing of it).
    pub state: String,
    /// What this device can send: "prompt", "steer", "follow_up", "stop",
    /// "answer". Empty: it can only look.
    pub can: Vec<String>,
    /// The session is not recorded: none of its text is sent.
    pub withheld: bool,
}

/// The reply that the agent writes now, or wrote last in this run.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveText {
    pub id: u64,
    pub text: String,
    /// Bytes before `text` that are left out.
    pub skipped: u64,
    pub done: bool,
    /// The transcript's entry with this message, once there is one.
    pub entry: Option<String>,
}

/// A tool call of this run, without its output.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveTool {
    pub id: String,
    pub name: String,
    /// The command or the file.
    pub title: Option<String>,
    /// "running", "done", "failed" or "unknown".
    pub state: String,
    /// Lines of output so far.
    pub lines: u64,
    /// Unix milliseconds, by the machine's clock.
    pub started: u64,
    pub ended: Option<u64>,
}

/// A question that waits for the owner: answer it with
/// `LiveCommand.answer`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveQuestion {
    pub id: String,
    /// Who asks: "ask_owner" (the model), or an extension's name.
    pub origin: String,
    pub title: String,
    pub text: Option<String>,
    pub choices: Vec<String>,
    /// Unix milliseconds, by the machine's clock. No answer after it.
    pub expires: u64,
}

/// How a command stands. `state`:
/// - "refused": nothing was given to the agent; `why` says why.
/// - "sent": given to it; no word yet.
/// - "queued": the agent has it, and says it later.
/// - "started": it is in the conversation (a stop: under way). Not done.
/// - "done": its run ended for good. `aborted`: it was stopped.
/// - "dropped": the agent took it out of its queue; it was not said.
/// - "unknown": nobody can say; `why` is what was known last. It is never
///   sent again by itself.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveCommandState {
    pub id: String,
    /// The device that sent it.
    pub by: String,
    /// "prompt", "steer", "follow_up", "stop" or "answer".
    pub kind: String,
    pub state: String,
    pub why: Option<String>,
    pub aborted: bool,
    /// Unix milliseconds: its last change.
    pub at: u64,
}

/// All that is known of a live session now.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveSnapshot {
    pub machine: String,
    pub session: LiveSession,
    pub cwd: String,
    /// The last run was stopped.
    pub aborted: bool,
    /// The entry it is at, where the conversation is a tree (Pi).
    pub leaf: Option<String>,
    pub model: Option<String>,
    /// Tokens in its context, and how many go in.
    pub context: Option<u64>,
    pub window: Option<u64>,
    /// Tokens of this run so far.
    pub input: u64,
    pub output: u64,
    /// Messages wait in the agent's own queue.
    pub pending: bool,
    /// A dialog waits in the terminal, which only the terminal can answer.
    pub dialog: Option<String>,
    pub text: Option<LiveText>,
    pub tools: Vec<LiveTool>,
    pub questions: Vec<LiveQuestion>,
    /// The last commands of every device, without their text.
    pub commands: Vec<LiveCommandState>,
}

/// A question that is not open any more.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveClosed {
    pub id: String,
    /// "answered", or no answer: "expired", "cancelled", "disconnected".
    pub how: String,
}

/// The state after one step of a feed.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LiveUpdate {
    pub snapshot: LiveSnapshot,
    /// The questions that closed in this step. Not all, after a gap: one that
    /// `snapshot` does not have is closed.
    pub closed: Vec<LiveClosed>,
    /// A new start (the first one, a gap, another conversation), not a step
    /// from the state before.
    pub fresh: bool,
}

/// What to send.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum LiveCommand {
    /// Starts a run. Only while the agent is idle.
    Prompt { text: String },
    /// Goes to the agent at its next step. Only while it is busy.
    Steer { text: String },
    /// Goes to the agent when it is done. Only while it is busy.
    FollowUp { text: String },
    /// Ends the run.
    Stop,
    /// `choice`: the place in the question's choices, from 0.
    Answer { question: String, choice: u32 },
}

impl From<LiveCommand> for live::What {
    fn from(command: LiveCommand) -> Self {
        match command {
            LiveCommand::Prompt { text } => live::What::Prompt { text },
            LiveCommand::Steer { text } => live::What::Steer { text },
            LiveCommand::FollowUp { text } => live::What::FollowUp { text },
            LiveCommand::Stop => live::What::Stop,
            LiveCommand::Answer { question, choice } => live::What::Answer { question, choice },
        }
    }
}

impl From<live::LiveSession> for LiveSession {
    fn from(s: live::LiveSession) -> Self {
        LiveSession {
            instance: s.instance,
            generation: s.generation,
            agent: s.agent,
            pid: s.pid,
            mm_session: s.mm_session,
            session_id: s.session_id,
            state: s.state,
            can: s.can,
            withheld: s.withheld,
        }
    }
}

impl From<live::CommandState> for LiveCommandState {
    fn from(c: live::CommandState) -> Self {
        LiveCommandState { id: c.id, by: c.by, kind: c.kind, state: c.is, why: c.why, aborted: c.aborted, at: c.at }
    }
}

impl From<live::Snapshot> for LiveSnapshot {
    fn from(s: live::Snapshot) -> Self {
        let v = s.view;
        let tool = |t: live::Tool| LiveTool {
            id: t.id,
            name: t.name,
            title: t.title,
            state: t.state,
            lines: t.lines,
            started: t.started,
            ended: t.ended,
        };
        let question = |q: live::Question| LiveQuestion {
            id: q.id,
            origin: q.origin,
            title: q.title,
            text: q.text,
            choices: q.choices,
            expires: q.expires,
        };
        LiveSnapshot {
            session: LiveSession {
                state: v.state().into(),
                instance: s.instance,
                generation: s.generation,
                agent: s.agent,
                pid: s.pid,
                mm_session: v.mm_session,
                session_id: s.session_id,
                can: s.can,
                withheld: s.withheld,
            },
            machine: s.machine,
            cwd: s.cwd,
            aborted: v.aborted,
            leaf: v.leaf,
            model: v.model,
            context: v.context,
            window: v.window,
            input: v.input,
            output: v.output,
            pending: v.pending,
            dialog: v.dialog,
            text: v.text.map(|t| LiveText { id: t.id, text: t.text, skipped: t.skipped, done: t.done, entry: t.entry }),
            tools: v.tools.into_iter().map(tool).collect(),
            questions: v.questions.into_iter().map(question).collect(),
            commands: v.commands.into_iter().map(Into::into).collect(),
        }
    }
}

/// What etd says to a request that it cannot read.
fn live_unexpected(response: Response) -> LiveError {
    match response {
        Response::Error(message) if message.contains("does not know this request") => LiveError::Unsupported { message },
        other => unexpected(other).into(),
    }
}

fn answer(json: &str) -> Result<Reply, LiveError> {
    #[derive(serde::Deserialize)]
    struct Versioned {
        v: u32,
    }
    let bad = |e: serde_json::Error| LinkError::Protocol { message: format!("live: {e}") };
    let Versioned { v } = serde_json::from_str(json).map_err(bad)?;
    if v != VERSION {
        return Err(LiveError::Unsupported { message: format!("it answers in live version {v}, not {VERSION}") });
    }
    match serde_json::from_str::<Answer>(json).map_err(bad)?.reply {
        Reply::Error { code, message, .. } => Err(match code.as_str() {
            "version" => LiveError::Unsupported { message },
            "gone" => LiveError::Gone { message },
            _ => LiveError::Refused { code, message },
        }),
        reply => Ok(reply),
    }
}

fn wrong(reply: Reply) -> LiveError {
    LinkError::Protocol { message: format!("not the live answer that was asked for: {}", kind(&reply)) }.into()
}

fn kind(reply: &Reply) -> &'static str {
    match reply {
        Reply::Snapshot { .. } => "snapshot",
        Reply::Events { .. } => "events",
        Reply::End => "end",
        Reply::Command { .. } => "command",
        Reply::Error { .. } => "error",
    }
}

fn json(ask: &impl serde::Serialize) -> Result<String, LiveError> {
    serde_json::to_string(ask).map_err(|e| LinkError::Invalid { message: e.to_string() }.into())
}

#[uniffi::export(async_runtime = "tokio")]
impl RemoteHost {
    /// The agents on this machine that report what they do now. None: the etd
    /// there is too old for it, or speaks another version. An agent that is
    /// missing here (Pi without etd's extension, say) works in its terminal
    /// as before.
    pub async fn live_sessions(&self) -> Result<Option<Vec<LiveSession>>, LinkError> {
        match self.call(Request::Agents).await? {
            Response::Agents { json } => {
                let info: et_proto::agents::AgentsInfo =
                    serde_json::from_str(&json).map_err(|e| LinkError::Protocol { message: format!("agents: {e}") })?;
                let live = info.live.filter(|live| live.versions.contains(&VERSION));
                Ok(live.map(|live| live.sessions.into_iter().map(Into::into).collect()))
            }
            other => Err(unexpected(other)),
        }
    }

    /// One session as it is now.
    pub async fn live_snapshot(&self, instance: String) -> Result<LiveSnapshot, LiveError> {
        let ask = json(&Ask { v: VERSION, instance, cursor: None })?;
        match self.call(Request::LiveSnapshot { json: ask }).await? {
            Response::LiveSnapshot { json } => match answer(&json)? {
                Reply::Snapshot { snapshot } => Ok((*snapshot).into()),
                other => Err(wrong(other)),
            },
            other => Err(live_unexpected(other)),
        }
    }

    /// Follows a session: its state first, then each change. `after`: a feed
    /// of the same instance that broke (on another `RemoteHost`, say): this
    /// one goes on where that one was, or starts new when too much happened.
    /// What etd has against it, the first `next` says.
    pub async fn live_follow(&self, instance: String, after: Option<Arc<LiveFeed>>) -> Result<Arc<LiveFeed>, LiveError> {
        let had = match &after {
            Some(feed) => feed.state.lock().await.have.clone().filter(|s| s.instance == instance),
            None => None,
        };
        let ask = Ask { v: VERSION, instance, cursor: had.as_ref().map(live::Snapshot::cursor) };
        let (send, recv) = self.open(&Request::LiveFollow { json: json(&ask)? }).await?;
        Ok(Arc::new(LiveFeed {
            conn: self.conn.clone(),
            send: std::sync::Mutex::new(Some(send)),
            state: Mutex::new(State { recv, buf: Vec::new(), have: had }),
            abort: Abort::default(),
        }))
    }

    /// Sends `command` to a session. `id`: new for each command (a UUID).
    ///
    /// The answer says how it stands after a few seconds at most; what
    /// comes later is in the feed (`LiveSnapshot.commands`). When there is no
    /// answer (`LiveError.link`), ask again with the same `id` and `again`:
    /// the agent gets it once at most, and the answer says how it stands,
    /// "unknown" if nobody can say. Never send it with a new id by itself.
    pub async fn live_command(
        &self,
        instance: String,
        generation: u64,
        id: String,
        command: LiveCommand,
        again: bool,
    ) -> Result<LiveCommandState, LiveError> {
        let ask = json(&live::Command { v: VERSION, instance, generation, id, again, what: command.into() })?;
        match self.call(Request::LiveCommand { json: ask }).await? {
            Response::LiveCommand { json } => match answer(&json)? {
                Reply::Command { command, .. } => Ok(command.into()),
                other => Err(wrong(other)),
            },
            other => Err(live_unexpected(other)),
        }
    }
}

/// A followed session. A `next` that is cancelled loses nothing.
#[derive(uniffi::Object)]
pub struct LiveFeed {
    conn: Connection,
    send: std::sync::Mutex<Option<SendStream>>,
    state: Mutex<State>,
    abort: Abort,
}

struct State {
    recv: RecvStream,
    /// What arrived of the frames that nobody read yet.
    buf: Vec<u8>,
    have: Option<live::Snapshot>,
}

#[uniffi::export(async_runtime = "tokio")]
impl LiveFeed {
    /// The next state. Waits for a change. None: the session has ended.
    /// After `close`, also for one that waits now: `Closed`.
    pub async fn next(&self) -> Result<Option<LiveUpdate>, LiveError> {
        let step = async { Ok(self.state.lock().await.step(&self.conn).await) };
        self.abort.unless(step).await?
    }

    /// Stops the follow, at once, on both sides.
    pub fn close(&self) {
        self.abort.set();
        if let Some(mut send) = self.send.lock().unwrap().take() {
            let _ = send.finish();
        }
    }
}

impl State {
    async fn step(&mut self, conn: &Connection) -> Result<Option<LiveUpdate>, LiveError> {
        let json = match self.frame(conn).await? {
            Response::LiveEvents { json } => json,
            other => return Err(live_unexpected(other)),
        };
        let mut closed = Vec::new();
        let fresh = match answer(&json)? {
            Reply::End => return Ok(None),
            Reply::Snapshot { snapshot } => {
                self.have = Some(*snapshot);
                true
            }
            Reply::Events { generation, events, .. } => {
                let have = self.have.as_mut().filter(|have| have.generation == generation);
                let gap = || LiveError::from(LinkError::Protocol { message: "live events that follow nothing".into() });
                let have = have.ok_or_else(gap)?;
                for event in events {
                    if !have.apply(&event) {
                        return Err(gap());
                    }
                    if let live::Change::QuestionClosed { id, how } = event.change {
                        closed.push(LiveClosed { id, how });
                    }
                }
                false
            }
            other => return Err(wrong(other)),
        };
        Ok(self.have.clone().map(|have| LiveUpdate { snapshot: have.into(), closed, fresh }))
    }

    /// The next whole frame. What arrived of it stays in `buf` when this is
    /// cancelled.
    async fn frame(&mut self, conn: &Connection) -> Result<Response, LinkError> {
        loop {
            let frame = et_proto::take_frame(&mut self.buf);
            if let Some(frame) = frame.map_err(|e| LinkError::Protocol { message: format!("{e:#}") })? {
                return Ok(frame);
            }
            let mut more = [0u8; 16 * 1024];
            match self.recv.read(&mut more).await {
                Ok(Some(n)) => self.buf.extend_from_slice(&more[..n]),
                Ok(None) if self.buf.is_empty() => return Err(eof(conn, no_answer())),
                Ok(None) => return Err(LinkError::Closed { message: "the stream was cut off".into() }),
                Err(e) => return Err(crate::stream_error(e.into())),
            }
        }
    }
}
