//! The live view of a running agent (etd 006, docs/PROTOCOL.md "Live
//! sessions"): what it does now, and commands to it. Neutral: it names no
//! agent's own events. The first one that has it is Pi, through etd's
//! extension (docs/PI.md).
//!
//! All of it is JSON with a version `v` inside `LiveSnapshot`, `LiveFollow`
//! and `LiveCommand`, so a field added later breaks no older peer.
//!
//! - A **session instance** is one running agent process, as this etd knows
//!   it. Its id is random: a new process, also in a manymux session of the
//!   same name, is another one, and so is the same process after etd started
//!   again.
//! - Its **generation** goes up each time the agent connects: at its start,
//!   and when it goes on with another conversation. The ids of commands hold
//!   in one generation.
//! - A **managed** session (etd 007) is one that etd started itself and owns,
//!   with no terminal: Pi in its RPC mode. It is asked for with [`Start`],
//!   and is a session instance as the others.
//! - Each [`Event`] has the next **seq** of its generation. [`Snapshot`] with
//!   the events after its `seq` applied is the snapshot of the last of them:
//!   etd and the app make it with the same [`Snapshot::apply`].
use serde::{Deserialize, Serialize};

/// The version of the JSON here.
pub const VERSION: u32 = 1;
/// The versions that this build speaks.
pub const VERSIONS: [u32; 1] = [VERSION];

/// The longest JSON of one request, in bytes.
pub const MAX_ASK: usize = 64 * 1024;
/// The longest text of one command, in bytes.
pub const MAX_INPUT: usize = 32 * 1024;
/// The longest id of a command, or of a question.
pub const MAX_ID: usize = 64;
/// How much of the reply that is being written a view keeps: its end.
pub const MAX_TEXT: usize = 64 * 1024;
/// The most tools, questions, choices of one question, and commands in a view.
pub const MAX_TOOLS: usize = 32;
pub const MAX_QUESTIONS: usize = 4;
pub const MAX_CHOICES: usize = 50;
pub const MAX_COMMANDS: usize = 16;
/// The most models, thinking levels and places to fork from in a view: the
/// first models, the last places.
pub const MAX_MODELS: usize = 300;
pub const MAX_LEVELS: usize = 16;
pub const MAX_FORKS: usize = 50;

/// `AgentsInfo::live`: what this etd can show live. Absent: an etd before
/// 0.0.52, which knows none of the three requests.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LiveInfo {
    pub versions: Vec<u32>,
    pub sessions: Vec<LiveSession>,
    /// The sessions that etd starts itself. None: an etd before 0.0.52.
    pub managed: Option<ManagedInfo>,
}

/// Managed sessions on this machine: whether one can start, and those that
/// were started.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ManagedInfo {
    /// The profile id: `pi`.
    pub agent: String,
    /// The asker can start one now.
    pub ready: bool,
    /// Why not: `off` (the owner has not turned it on here), `read_only`,
    /// `not_installed`, `agent_version` (the agent is too old, or too new to be
    /// known), `no_extension` (etd's extension is not installed).
    pub why: Option<String>,
    /// The newest first. Also the ones that ended, which can be resumed.
    pub sessions: Vec<ManagedSession>,
}

/// One conversation that a managed session had, or has.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ManagedSession {
    /// `managed/<8 hex>`: where a manymux session has its name, in the
    /// Logbook and for "do not record". There is no such manymux session.
    pub name: String,
    /// The agent's own id of the conversation: the Logbook's.
    pub session_id: String,
    pub cwd: String,
    pub source: Option<Source>,
    /// The entry it was at last.
    pub leaf: Option<String>,
    /// `running`, or how it ended: `closed` (by the owner), `idle` (nobody
    /// used it for a day), `off` (turned off here), `forked` (the process
    /// went on with a fork of it), `interrupted` (etd stopped) or `crashed`.
    pub state: String,
    /// While it runs.
    pub instance: Option<String>,
    /// It has a transcript, and does not run: `Start::resume` takes it.
    pub resumable: bool,
    /// The project's own agent settings and extensions were loaded.
    pub trust_project: bool,
    /// Unix seconds.
    pub started: u64,
    pub ended: Option<u64>,
}

/// Where a forked conversation comes from. A fork copies the conversation
/// only. It works in the same folder as its source, and takes back no change
/// of a file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Source {
    pub session_id: String,
    /// The user's message before which it left the source. None: it has the
    /// whole branch, up to `leaf`.
    pub entry: Option<String>,
    /// The entry of the source's branch that was selected then.
    pub leaf: Option<String>,
}

/// `LiveStart`: starts a managed session. Never changes one that runs, in a
/// terminal or not.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Start {
    pub v: u32,
    /// The asker's own, new for each start (`valid_id`). The same id again is
    /// the same start: never a second process.
    pub id: String,
    /// The profile id: `pi`.
    pub agent: String,
    /// The folder it works in, in the user's home folder. Not with `resume`,
    /// which goes on where the session was.
    pub cwd: Option<String>,
    /// `<provider>/<model>`. None: the agent's own default.
    pub model: Option<String>,
    /// Load the project's own agent settings and extensions, which run as
    /// programs. False: they are left out, whatever was decided before.
    pub trust_project: bool,
    /// The `session_id` of a managed session that ended. Nothing is sent to
    /// it: what was interrupted stays so.
    pub resume: Option<String>,
}

/// A live session instance, in short.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LiveSession {
    pub instance: String,
    pub generation: u64,
    /// The profile id.
    pub agent: String,
    pub pid: u32,
    /// The manymux session it runs in now.
    pub mm_session: String,
    /// The agent's own id of the conversation: the Logbook's.
    pub session_id: String,
    /// `idle`, `busy`, `waiting` (for the owner) or `detached`.
    pub state: String,
    /// The commands that the asker can send ([`What`]'s kinds). Empty: it
    /// can only look.
    pub can: Vec<String>,
    /// The owner does not record this session: no text of it is sent.
    pub withheld: bool,
    /// etd's own session, with no terminal: its name (`ManagedSession`), and
    /// `mm_session` is empty.
    pub managed: Option<String>,
}

/// Where a follower is.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cursor {
    pub generation: u64,
    pub seq: u64,
}

/// `LiveSnapshot` and `LiveFollow`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Ask {
    pub v: u32,
    pub instance: String,
    /// `LiveFollow`: the last event the asker has. None: a snapshot first.
    pub cursor: Option<Cursor>,
}

/// `LiveCommand`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Command {
    #[serde(default)]
    pub v: u32,
    pub instance: String,
    pub generation: u64,
    /// The asker's own, new for each command (`valid_id`: a UUID, say). The
    /// same id again is the same command: etd answers how it stands, and
    /// gives the agent nothing.
    pub id: String,
    /// The asker sent this id before and does not know what came of it. etd
    /// then says `unknown`, not `refused`, when it cannot know either.
    #[serde(default)]
    pub again: bool,
    #[serde(flatten)]
    pub what: What,
}

/// A command's id: ASCII letters, digits, `-` and `_`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum What {
    /// Starts a run. Only while the agent is idle.
    Prompt { text: String },
    /// Goes to the agent at its next step. Only while it is busy.
    Steer { text: String },
    /// Goes to the agent when it is done. Only while it is busy.
    FollowUp { text: String },
    /// Ends the run.
    Stop,
    /// Answers a question of the view: `choice` is the place in its choices.
    Answer { question: String, choice: u32 },
    /// Answers a question that asks for a text (`Question::input`).
    AnswerText { question: String, text: String },
    /// Closes a question with no answer.
    Dismiss { question: String },
    /// Goes on with a model of `View::models`, `<provider>/<model>`. For this
    /// session only. Only while the agent is idle, as the next two.
    SetModel { model: String },
    /// A level of `View::levels`.
    SetThinking { level: String },
    /// Goes on with a copy of the conversation, which is another one: a new
    /// generation. `entry`: before that message of `View::forks`. None: all
    /// of the selected branch.
    Fork {
        #[serde(default)]
        entry: Option<String>,
    },
    /// Ends a managed session, and what it does now.
    Close,
}

impl What {
    pub fn kind(&self) -> &'static str {
        match self {
            What::Prompt { .. } => "prompt",
            What::Steer { .. } => "steer",
            What::FollowUp { .. } => "follow_up",
            What::Stop => "stop",
            What::Answer { .. } => "answer",
            What::AnswerText { .. } => "answer_text",
            What::Dismiss { .. } => "dismiss",
            What::SetModel { .. } => "set_model",
            What::SetThinking { .. } => "set_thinking",
            What::Fork { .. } => "fork",
            What::Close => "close",
        }
    }
}

/// How a command stands. `is`:
/// - `refused`: nothing was given to the agent; `why` is a code.
/// - `sent`: given to the agent; it has not confirmed it yet.
/// - `queued`: the agent has it in its queue.
/// - `started`: it is in the conversation. Not done.
/// - `done`: the run that it was in has ended for good (an answer: taken; a
///   model, a level or a fork: so it is now). `aborted`: the run was stopped.
///   `why`: `failed` (the run ended with an error, `View::failed`), or
///   `handled` (an extension of the agent took it, and no run began).
/// - `dropped`: the agent took it out of its queue again; it was not said.
/// - `unknown`: nobody can say if it arrived. It is never sent again by
///   itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CommandState {
    pub id: String,
    /// The member that sent it.
    pub by: String,
    pub kind: String,
    pub is: String,
    pub why: Option<String>,
    pub aborted: bool,
    /// Unix milliseconds: its last change.
    pub at: u64,
}

impl CommandState {
    /// Nothing more comes for it.
    pub fn is_final(&self) -> bool {
        ["refused", "done", "dropped"].contains(&self.is.as_str())
    }
}

/// The reply that the agent writes now, or wrote last in this run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Text {
    /// Counts the messages of a generation.
    pub id: u64,
    pub text: String,
    /// Bytes before `text` that are left out (`MAX_TEXT`).
    pub skipped: u64,
    /// The message is whole.
    pub done: bool,
    /// Its id in the transcript, once it is there: Read has it then.
    pub entry: Option<String>,
}

/// A tool call of this run. Its output is never here: the transcript has it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Tool {
    pub id: String,
    pub name: String,
    /// The command or the file, on one line. None: not known, or withheld.
    pub title: Option<String>,
    /// `running`, `done`, `failed`, or `unknown` (the run ended without it).
    pub state: String,
    /// Lines of output so far.
    pub lines: u64,
    /// Unix milliseconds.
    pub started: u64,
    pub ended: Option<u64>,
}

/// A question that waits for the owner. It is the agent side's own, with an
/// id: not one that is read from the end of a reply (`Answer`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Question {
    pub id: String,
    /// Who asks, as the asker says: `ask_owner`, or an extension's name.
    pub origin: String,
    pub title: String,
    pub text: Option<String>,
    pub choices: Vec<String>,
    /// It asks for a text, and has no choices.
    pub input: Option<Input>,
    /// Unix milliseconds, by the machine's clock. No answer after it.
    pub expires: u64,
}

/// The text that a question asks for.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Input {
    pub placeholder: Option<String>,
    /// What is in the field at first.
    pub prefill: Option<String>,
    /// More than one line.
    pub lines: bool,
}

/// A model that the agent can use now, with the logins it has.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Model {
    /// `<provider>/<model>`: what `What::SetModel` takes, and `View::model`.
    pub id: String,
    pub name: String,
    pub provider: String,
    /// Tokens that go into its context.
    pub window: Option<u64>,
}

/// A message of the user before which a fork can begin.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ForkPoint {
    pub entry: String,
    /// Its start, on one line.
    pub text: String,
}

/// Tokens of the whole conversation, as the agent counts them. It is no
/// limit of an account: `AgentLogin::limits` has those.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Total {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// Something that the agent's side says, and that asks for nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Notice {
    /// `info`, `warning` or `error`.
    pub level: String,
    pub text: String,
    /// Unix milliseconds.
    pub at: u64,
}

/// What the agent does now.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct View {
    /// `idle`, `busy`, `detached` (its process runs, but does not talk to
    /// etd), or `ended`.
    pub status: String,
    /// The last run was stopped.
    pub aborted: bool,
    /// The last run ended with this error of the agent or its provider.
    pub failed: Option<String>,
    pub mm_session: String,
    /// The entry it is at, where the conversation is a tree.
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
    /// A dialog waits in the terminal (`select`, `confirm`, …).
    pub dialog: Option<String>,
    pub text: Option<Text>,
    pub tools: Vec<Tool>,
    pub questions: Vec<Question>,
    /// The last ones, of every device, without their text.
    pub commands: Vec<CommandState>,
    /// The next ones only where the agent's side can tell (a managed session).
    pub thinking: Option<String>,
    /// What `thinking` can be with this model.
    pub levels: Vec<String>,
    pub models: Vec<Model>,
    pub forks: Vec<ForkPoint>,
    pub total: Option<Total>,
    /// The last one.
    pub notice: Option<Notice>,
}

/// One change of a [`View`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    /// A run begins: the text and the tools of the last one go.
    Started,
    /// The agent is idle for good: nothing goes on by itself.
    Settled {
        #[serde(default)]
        aborted: bool,
        #[serde(default)]
        failed: Option<String>,
    },
    Status {
        status: String,
    },
    Session {
        mm_session: String,
    },
    Leaf {
        leaf: Option<String>,
    },
    Usage {
        model: Option<String>,
        context: Option<u64>,
        window: Option<u64>,
        #[serde(default)]
        input: u64,
        #[serde(default)]
        output: u64,
    },
    Pending {
        pending: bool,
    },
    Dialog {
        dialog: Option<String>,
    },
    /// Message `id`: takes `cut` bytes off the end of its text, then adds
    /// `add`. Another `id` than the view's: a new text.
    Text {
        id: u64,
        #[serde(default)]
        cut: u64,
        #[serde(default)]
        add: String,
        #[serde(default)]
        done: bool,
        #[serde(default)]
        entry: Option<String>,
    },
    /// A new tool call, or the one with that id as it is now.
    Tool {
        tool: Tool,
    },
    Question {
        question: Question,
    },
    /// `how`: `answered`, `expired`, `cancelled` or `disconnected`. Only
    /// `answered` is an answer.
    QuestionClosed {
        id: String,
        how: String,
    },
    /// A new command, or the one with that id and `by` as it is now.
    Command {
        command: CommandState,
    },
    Thinking {
        thinking: Option<String>,
        levels: Vec<String>,
    },
    Models {
        models: Vec<Model>,
    },
    Forks {
        forks: Vec<ForkPoint>,
    },
    Total {
        total: Option<Total>,
    },
    Notice {
        notice: Notice,
    },
    /// Of a later etd.
    #[serde(other)]
    Other,
}

/// One numbered change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    /// Unix milliseconds.
    #[serde(default)]
    pub at: u64,
    #[serde(flatten)]
    pub change: Change,
}

/// All that is known of a live session instance at `seq`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Snapshot {
    /// The network's name for the machine.
    pub machine: String,
    pub instance: String,
    pub generation: u64,
    pub seq: u64,
    pub agent: String,
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    /// As in [`LiveSession`].
    pub can: Vec<String>,
    pub withheld: bool,
    /// As in [`LiveSession`].
    pub managed: Option<String>,
    /// The conversation is a fork.
    pub source: Option<Source>,
    pub view: View,
}

/// The JSON of `LiveSnapshot`, `LiveEvents`, `LiveCommand` and `LiveStart`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Answer {
    pub v: u32,
    #[serde(flatten)]
    pub reply: Reply,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    /// Takes the place of all that the asker had of this instance.
    Snapshot {
        snapshot: Box<Snapshot>,
    },
    /// The next events, in order, with none left out.
    Events {
        machine: String,
        instance: String,
        generation: u64,
        events: Vec<Event>,
    },
    /// The last frame of a follow: the instance has ended.
    End,
    Command {
        generation: u64,
        command: CommandState,
    },
    /// `LiveStart`: it runs.
    Started {
        session: Box<LiveSession>,
    },
    /// `code`: `version` (`versions`: the ones that this etd speaks),
    /// `bad_request`, `gone` (no such instance now: it ended, or etd started
    /// again), `busy` (too many follow already). Of a start: `ManagedInfo::why`,
    /// `bad_folder`, `bad_model`, `no_session` (none to resume), `running` (it
    /// runs, here or in a terminal), `full` (too many managed sessions),
    /// `id_reused`, `failed` (the agent did not start).
    Error {
        code: String,
        message: String,
        #[serde(default)]
        versions: Vec<u32>,
    },
}

impl From<Reply> for Answer {
    fn from(reply: Reply) -> Self {
        Answer { v: VERSION, reply }
    }
}

impl View {
    /// `LiveSession::state`: the status, or `waiting` for the owner.
    pub fn state(&self) -> &str {
        let waits = self.dialog.is_some() || !self.questions.is_empty();
        match self.status.as_str() {
            "idle" | "busy" if waits => "waiting",
            status => status,
        }
    }

    pub fn apply(&mut self, change: &Change) {
        match change.clone() {
            Change::Started => {
                (self.status, self.aborted, self.failed) = ("busy".into(), false, None);
                (self.text, self.tools) = (None, Vec::new());
                (self.input, self.output) = (0, 0);
            }
            Change::Settled { aborted, failed } => {
                (self.status, self.aborted, self.failed) = ("idle".into(), aborted, failed);
                if let Some(text) = &mut self.text {
                    text.done = true;
                }
                for tool in self.tools.iter_mut().filter(|t| t.state == "running") {
                    tool.state = "unknown".into();
                }
            }
            Change::Status { status } => self.status = status,
            Change::Session { mm_session } => self.mm_session = mm_session,
            Change::Leaf { leaf } => self.leaf = leaf,
            Change::Usage { model, context, window, input, output } => {
                (self.model, self.context, self.window) = (model, context, window);
                (self.input, self.output) = (input, output);
            }
            Change::Pending { pending } => self.pending = pending,
            Change::Dialog { dialog } => self.dialog = dialog,
            Change::Text { id, cut, add, done, entry } => {
                if self.text.as_ref().is_none_or(|text| text.id != id) {
                    self.text = Some(Text { id, ..Default::default() });
                }
                let text = self.text.as_mut().expect("just made");
                text.edit(cut, &add);
                text.done |= done;
                text.entry = entry.or(text.entry.take());
            }
            Change::Tool { tool } => {
                put(&mut self.tools, tool, |a, b| a.id == b.id, MAX_TOOLS, |t| t.state != "running");
            }
            Change::Question { question } => {
                put(&mut self.questions, question, |a, b| a.id == b.id, MAX_QUESTIONS, |_| false);
            }
            Change::QuestionClosed { id, .. } => self.questions.retain(|q| q.id != id),
            Change::Command { command } => {
                put(&mut self.commands, command, |a, b| (&a.id, &a.by) == (&b.id, &b.by), MAX_COMMANDS, CommandState::is_final);
            }
            Change::Thinking { thinking, levels } => (self.thinking, self.levels) = (thinking, levels),
            Change::Models { models } => self.models = models,
            Change::Forks { forks } => self.forks = forks,
            Change::Total { total } => self.total = total,
            Change::Notice { notice } => self.notice = Some(notice),
            Change::Other => {}
        }
    }
}

/// `item` in the place of the one that is the `same`, else at the end. Over
/// `most`, the oldest one that is `over` goes, else the oldest.
fn put<T>(all: &mut Vec<T>, item: T, same: impl Fn(&T, &T) -> bool, most: usize, over: impl Fn(&T) -> bool) {
    match all.iter_mut().find(|had| same(had, &item)) {
        Some(had) => *had = item,
        None => all.push(item),
    }
    if all.len() > most {
        all.remove(all.iter().position(over).unwrap_or(0));
    }
}

impl Text {
    fn edit(&mut self, cut: u64, add: &str) {
        let keep = self.text.len().saturating_sub(usize::try_from(cut).unwrap_or(usize::MAX));
        self.text.truncate(floor(&self.text, keep));
        self.text.push_str(add);
        if self.text.len() > MAX_TEXT {
            let mut from = self.text.len() - MAX_TEXT;
            while !self.text.is_char_boundary(from) {
                from += 1;
            }
            self.text.drain(..from);
            self.skipped += from as u64;
        }
    }
}

/// The last place at or before `at` where a character starts.
pub fn floor(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

impl Snapshot {
    pub fn cursor(&self) -> Cursor {
        Cursor { generation: self.generation, seq: self.seq }
    }

    /// The next event. One that it has already changes nothing. False: some
    /// are missing between, and nothing changed: a new snapshot is needed.
    pub fn apply(&mut self, event: &Event) -> bool {
        if event.seq > self.seq + 1 {
            return false;
        }
        if event.seq == self.seq + 1 {
            self.view.apply(&event.change);
            self.seq = event.seq;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(id: u64, cut: u64, add: &str) -> Change {
        Change::Text { id, cut, add: add.into(), done: false, entry: None }
    }

    #[test]
    fn events_go_on_from_a_snapshot_once_each_and_in_order() {
        let mut snapshot = Snapshot { seq: 4, ..Default::default() };
        let event = |seq, change| Event { seq, at: 0, change };
        assert!(snapshot.apply(&event(5, Change::Started)));
        assert!(snapshot.apply(&event(6, text(1, 0, "one"))));
        assert!(snapshot.apply(&event(6, text(1, 0, "one"))), "again: nothing");
        assert!(!snapshot.apply(&event(8, text(1, 0, "three"))), "7 is missing");
        assert_eq!((snapshot.seq, snapshot.view.text.as_ref().unwrap().text.as_str()), (6, "one"));
        // One that this build does not know still counts.
        let later: Event = serde_json::from_str(r#"{"seq":7,"at":1,"kind":"weather","sun":true}"#).unwrap();
        assert_eq!(later.change, Change::Other);
        assert!(snapshot.apply(&later) && snapshot.seq == 7);
    }

    #[test]
    fn a_text_is_cut_and_goes_on_and_keeps_its_end() {
        let mut view = View::default();
        view.apply(&text(1, 0, "the key is gh"));
        view.apply(&text(1, 2, "[redacted]"));
        assert_eq!(view.text.as_ref().unwrap().text, "the key is [redacted]");
        view.apply(&text(1, 1000, "ä"));
        assert_eq!(view.text.as_ref().unwrap().text, "ä");
        // Never half a character.
        view.apply(&text(1, 1, "b"));
        assert_eq!(view.text.as_ref().unwrap().text, "b");
        view.apply(&text(2, 0, &"ä".repeat(MAX_TEXT)));
        let last = view.text.as_ref().unwrap();
        assert_eq!((last.id, last.text.len(), last.skipped), (2, MAX_TEXT, MAX_TEXT as u64));
        view.apply(&Change::Text { id: 2, cut: 0, add: String::new(), done: true, entry: Some("e1".into()) });
        view.apply(&text(2, 0, "x"));
        let last = view.text.as_ref().unwrap();
        assert_eq!((last.done, last.entry.as_deref(), last.text.len()), (true, Some("e1"), MAX_TEXT - 1), "it starts at a character");
    }

    #[test]
    fn a_view_is_bounded_and_keeps_what_still_runs() {
        let mut view = View::default();
        let tool = |n: usize, state: &str| Change::Tool { tool: Tool { id: n.to_string(), state: state.into(), ..Default::default() } };
        view.apply(&tool(0, "running"));
        for n in 1..=MAX_TOOLS {
            view.apply(&tool(n, "done"));
        }
        let ids: Vec<&str> = view.tools.iter().map(|t| t.id.as_str()).collect();
        assert_eq!((ids.len(), ids[0], ids[1]), (MAX_TOOLS, "0", "2"));
        view.apply(&Change::Settled { aborted: true, failed: None });
        assert_eq!((view.tools[0].state.as_str(), view.state(), view.aborted), ("unknown", "idle", true));
        for n in 0..MAX_COMMANDS + 3 {
            let command = CommandState { id: n.to_string(), is: if n == 0 { "queued" } else { "done" }.into(), ..Default::default() };
            view.apply(&Change::Command { command });
        }
        assert_eq!((view.commands.len(), view.commands[0].id.as_str(), view.commands[1].id.as_str()), (MAX_COMMANDS, "0", "4"));
        view.apply(&Change::Started);
        assert!(view.tools.is_empty() && view.text.is_none() && !view.aborted);
    }

    #[test]
    fn it_waits_while_a_question_or_a_dialog_is_open() {
        let mut view = View { status: "busy".into(), ..Default::default() };
        view.apply(&Change::Question { question: Question { id: "q".into(), ..Default::default() } });
        assert_eq!(view.state(), "waiting");
        view.apply(&Change::QuestionClosed { id: "q".into(), how: "expired".into() });
        assert_eq!(view.state(), "busy");
        view.apply(&Change::Dialog { dialog: Some("confirm".into()) });
        assert_eq!(view.state(), "waiting");
        view.apply(&Change::Status { status: "detached".into() });
        assert_eq!(view.state(), "detached");
    }

    #[test]
    fn a_command_reads_as_its_json() {
        let json = r#"{"v":1,"instance":"a","generation":2,"id":"c","kind":"follow_up","text":"and then"}"#;
        let command: Command = serde_json::from_str(json).unwrap();
        assert_eq!((command.what.kind(), command.again), ("follow_up", false));
        assert_eq!(command.what, What::FollowUp { text: "and then".into() });
        // No other command goes through: not a name that an agent knows.
        assert!(serde_json::from_str::<Command>(&json.replace("follow_up", "bash")).is_err());
    }
}
