//! A followed transcript as turns (docs/TRANSCRIPTS.md): the lines of
//! `LogStream`, read as etd reads its archive (et-transcript). A turn has the
//! id that `logbook_send` and the signals name it by, and a text the one that
//! a question (`ask_id`) names.
use std::sync::{Arc, Mutex, MutexGuard};

use et_transcript::{time_ms, Agent, Content, Outcome, Turn, TurnPart, Turns};

use crate::{LogChunk, LogKey};

/// How a tool call went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum LogOutcome {
    Done,
    Failed,
    /// The owner did not allow it.
    Denied,
}

/// What a part of a turn is. The agent's private reasoning, a subagent's
/// lines and what its program puts in for it are in none.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum LogContent {
    /// The agent's words. A message that is written again has its last text.
    Text { text: String },
    /// `summary`: what the call does, on one line, at most 160 characters.
    /// `outcome` and `output`: None while it runs.
    Tool { name: String, summary: String, outcome: Option<LogOutcome>, output: Option<String> },
    /// The owner stopped the agent.
    Interrupted,
    /// The conversation goes on from a summary of it. `trigger`: "auto" or
    /// "manual", where the agent says so.
    Compacted { trigger: Option<String> },
    /// Lines are missing here: they were not recorded.
    Gap,
}

/// One thing that the agent said or did in a turn.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LogPart {
    /// Its own among the transcript's parts: a tool call's id, else `entry`
    /// (with the line's place after it where another part has that).
    pub id: String,
    /// The transcript's name of the line, as `ask_id` and a signal's `uuid`
    /// name it; empty when the line has none.
    pub entry: String,
    /// Unix milliseconds.
    pub time_ms: Option<u64>,
    pub content: LogContent,
}

/// A prompt, and what the agent said and did until the next one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LogTurn {
    /// `LogSelection::Turns` and a signal's `turn` name it. "leading": what
    /// comes before the first prompt that was read; it cannot be sent.
    pub id: String,
    /// The transcript's line that the prompt goes on from, if the agent
    /// writes that (Claude Code).
    pub parent: Option<String>,
    /// Empty in the turn "leading" only.
    pub prompt: String,
    /// Not the owner's prompt: a background task's note.
    pub note: bool,
    /// Unix milliseconds: when the prompt was sent.
    pub time_ms: Option<u64>,
    pub parts: Vec<LogPart>,
    /// The agent finished it, or was stopped.
    pub ended: bool,
    /// The model of its last reply and the tokens in the context then, as in
    /// `AgentProcess`; None: the agent does not write it, or not in the lines
    /// that were read.
    pub model: Option<String>,
    pub context: Option<u64>,
}

/// What a chunk changed: `turns` are there now instead of those from `first`
/// on.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LogChange {
    pub first: u32,
    pub turns: Vec<LogTurn>,
    /// The chunk did not go on where the one before ended: the turns before
    /// it are gone (`first` is 0), and it is read as the first one.
    pub reset: bool,
    /// As the chunk's: the stored lines are all read.
    pub live: bool,
}

/// Turns from the chunks of one transcript, in their order. Follow it from 0,
/// or from any byte for its end only: the first turn is then a part of one.
/// After a lost connection, follow from `next_offset` and go on with the same
/// reader. For more of the start, follow from an earlier byte with a new
/// reader: each turn and part that both have has the same id and text (only
/// "leading" becomes the end of the turn it belongs to).
#[derive(uniffi::Object)]
pub struct LogReader {
    key: LogKey,
    agent: Agent,
    state: Mutex<State>,
}

struct State {
    turns: Turns,
    /// Where the lines begin; None before the first one.
    start: Option<u64>,
    /// The byte after the last line.
    next: u64,
    /// The last chunk's `live`.
    live: bool,
}

impl State {
    fn new(agent: Agent) -> Self {
        Self { turns: Turns::new(agent), start: None, next: 0, live: false }
    }
}

/// A reader for the transcript `key` of the agent `agent` (a profile's id, as
/// the overview has it; empty: Claude Code, in an archive from before there
/// was another one). None: this version cannot read that agent's transcripts.
/// Say so: they are not Claude Code's.
#[uniffi::export]
pub fn log_reader(key: LogKey, agent: String) -> Option<Arc<LogReader>> {
    let agent = Agent::of(&agent)?;
    Some(Arc::new(LogReader { key, agent, state: Mutex::new(State::new(agent)) }))
}

#[uniffi::export]
impl LogReader {
    /// The transcript it reads: with the id of a turn or a part, its name
    /// everywhere.
    pub fn key(&self) -> LogKey {
        self.key.clone()
    }

    /// The agent's profile id.
    pub fn agent(&self) -> String {
        self.agent.id().into()
    }

    /// Takes in the next chunk.
    pub fn read(&self, chunk: LogChunk) -> LogChange {
        let mut state = self.state();
        let (mut at, goes_on) = place(&chunk, state.next);
        let reset = !goes_on && state.start.is_some();
        if reset {
            *state = State::new(self.agent);
        }
        for line in &chunk.lines {
            state.turns.line(at, line.as_bytes());
            state.start.get_or_insert(at);
            at += line.len() as u64 + 1;
        }
        (state.next, state.live) = (chunk.offset, chunk.live);
        let first = state.turns.changed();
        LogChange { first: first as u32, turns: state.turns.all()[first..].iter().map(LogTurn::from).collect(), reset, live: chunk.live }
    }

    /// Shows the branch that ends at the entry `leaf`: Pi is there now
    /// (`AgentProcess::leaf`), also after `/tree` with no new prompt. The
    /// change has the turns that are not the same as before. When `leaf` is
    /// not in the lines read, it has no turns: follow from an earlier byte
    /// with a new reader, and select it there. Other agents have no
    /// branches: nothing changes.
    pub fn select(&self, leaf: String) -> LogChange {
        let mut state = self.state();
        state.turns.select(&leaf);
        let first = state.turns.changed();
        let turns = state.turns.all()[first..].iter().map(LogTurn::from).collect();
        LogChange { first: first as u32, turns, reset: false, live: state.live }
    }

    /// All turns so far, the oldest first.
    pub fn turns(&self) -> Vec<LogTurn> {
        self.state().turns.all().iter().map(LogTurn::from).collect()
    }

    /// The byte where the lines begin (0: all of the transcript is read);
    /// None before the first line.
    pub fn start_offset(&self) -> Option<u64> {
        self.state().start
    }

    /// The byte to follow from to go on: the one after the last line.
    pub fn next_offset(&self) -> u64 {
        self.state().next
    }
}

impl LogReader {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Where `chunk` begins, and whether that is `next`. A chunk says only where
/// it ends. A byte that is no text is U+FFFD in its lines: there 3 bytes, but
/// 1 to 3 in the archive, so the start is then not known exactly.
fn place(chunk: &LogChunk, next: u64) -> (u64, bool) {
    if chunk.lines.is_empty() {
        // Nothing, or one empty line, which `lines` does not have.
        return (chunk.offset, chunk.offset == next || chunk.offset.checked_sub(1) == Some(next));
    }
    let size: usize = chunk.lines.iter().map(|line| line.len() + 1).sum();
    let broken: usize = chunk.lines.iter().map(|line| line.matches(char::REPLACEMENT_CHARACTER).count()).sum();
    let start = chunk.offset.saturating_sub(size as u64);
    (start, (start..=start + 2 * broken as u64).contains(&next))
}

impl From<&Turn> for LogTurn {
    fn from(turn: &Turn) -> Self {
        LogTurn {
            id: turn.id.clone(),
            parent: turn.parent.clone(),
            prompt: turn.prompt.clone(),
            note: turn.note,
            time_ms: turn.time.as_deref().and_then(time_ms),
            parts: turn.parts.iter().map(LogPart::from).collect(),
            ended: turn.ended,
            model: turn.usage.model.clone(),
            context: turn.usage.context,
        }
    }
}

impl From<&TurnPart> for LogPart {
    fn from(part: &TurnPart) -> Self {
        let content = match part.content.clone() {
            Content::Text(text) => LogContent::Text { text },
            Content::Tool { name, summary, result } => {
                let (outcome, output) = result.map(|(outcome, output)| (outcome.into(), output)).unzip();
                LogContent::Tool { name, summary, outcome, output }
            }
            Content::Interrupted => LogContent::Interrupted,
            Content::Compacted(trigger) => LogContent::Compacted { trigger },
            Content::Gap => LogContent::Gap,
        };
        LogPart { id: part.id.clone(), entry: part.entry.clone(), time_ms: part.time.as_deref().and_then(time_ms), content }
    }
}

impl From<Outcome> for LogOutcome {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Done => LogOutcome::Done,
            Outcome::Failed => LogOutcome::Failed,
            Outcome::Denied => LogOutcome::Denied,
        }
    }
}
