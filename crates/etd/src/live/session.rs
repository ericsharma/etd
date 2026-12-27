//! One live session instance: what its agent said (redacted, coalesced and
//! numbered), and the commands to it, each given to the agent at most once.
//! No sockets here: channel.rs feeds it, serve.rs reads it.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use et_proto::live::{
    Change, Command, CommandState, Cursor, Event, ForkPoint, Input, LiveSession, Model, Notice, Question, Reply, Snapshot, Source, Text,
    Tool, Total, View, What, MAX_CHOICES, MAX_FORKS, MAX_ID, MAX_INPUT, MAX_LEVELS, MAX_MODELS, MAX_QUESTIONS,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};

use super::text::{Edit, Writing};
use crate::{secrets, text};

/// The events kept for followers: a follower that is farther behind gets a
/// new snapshot.
const KEPT: usize = 512;
const KEPT_BYTES: usize = 512 * 1024;
/// The most events in one frame, in bytes.
const FRAME: usize = 128 * 1024;
/// The commands of one generation. Their ids are never forgotten while it
/// lasts (a retry would go out twice), so there is an end.
const COMMANDS: usize = 4096;
/// The generations whose commands are still known.
const BEFORE: usize = 4;
/// No word about a command for so long: `unknown`, until there is one.
const NO_WORD: Duration = Duration::from_secs(10);
/// The longest that a question waits.
const LONGEST_WAIT: Duration = Duration::from_secs(3600);
/// Commands on their way to the agent.
pub(super) const ON_THE_WAY: usize = 32;

/// The kinds that an agent can say it takes.
const KINDS: [&str; 5] = ["prompt", "steer", "follow_up", "stop", "answer"];
/// And those of a managed session only (managed.rs).
const MANAGED: [&str; 6] = ["answer_text", "dismiss", "set_model", "set_thinking", "fork", "close"];

/// A line from the agent's side (`crates/etd/pi/etd.ts`), after its hello.
/// Neutral, as the view: each agent's adapter makes these of its own events.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(super) enum Heard {
    /// `busy` false: idle for good, nothing goes on by itself.
    Run {
        busy: bool,
        #[serde(default)]
        aborted: bool,
        /// The error that it ended with.
        #[serde(default)]
        failed: Option<String>,
    },
    /// More of the reply `id`.
    Text {
        id: u64,
        add: String,
    },
    TextEnd {
        id: u64,
    },
    /// The reply `id` is in the transcript as `entry`.
    Entry {
        id: u64,
        entry: String,
    },
    Tool {
        id: String,
        name: String,
        title: Option<String>,
        state: String,
        #[serde(default)]
        lines: u64,
    },
    About {
        model: Option<String>,
        context: Option<u64>,
        window: Option<u64>,
        #[serde(default)]
        input: u64,
        #[serde(default)]
        output: u64,
    },
    Leaf {
        leaf: Option<String>,
    },
    Queue {
        pending: bool,
    },
    Dialog {
        dialog: Option<String>,
    },
    Ask {
        id: String,
        origin: String,
        title: String,
        text: Option<String>,
        choices: Vec<String>,
        #[serde(default)]
        input: Option<Input>,
        expires_ms: u64,
    },
    /// The question `id` is closed: see `Change::QuestionClosed`.
    Asked {
        id: String,
        how: String,
    },
    /// How a command stands: `CommandState::is`.
    Command {
        id: String,
        is: String,
        why: Option<String>,
        #[serde(default)]
        aborted: bool,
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
        level: String,
        text: String,
    },
    /// Of a later extension.
    #[serde(other)]
    Other,
}

/// A line to the agent's side.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(super) enum Told {
    Welcome {
        v: u32,
    },
    /// Not taken; `again`: it can come back later.
    No {
        why: String,
        again: bool,
    },
    Do {
        id: String,
        kind: &'static str,
        text: String,
    },
    Answer {
        id: String,
        question: String,
        choice: u32,
    },
    /// The next two only for a managed session.
    AnswerText {
        id: String,
        question: String,
        text: String,
    },
    Dismiss {
        id: String,
        question: String,
    },
}

/// Who asks, as the network knows it.
#[derive(Debug, Clone)]
pub(super) struct Asker {
    /// The endpoint id: a command's id is this one's own.
    pub id: String,
    pub name: String,
    /// The owner's device. A machine can only look.
    pub device: bool,
}

/// What an agent says of itself when it connects.
#[derive(Debug, Clone, Default)]
pub(super) struct Hello {
    pub session_id: String,
    pub cwd: String,
    pub mm_session: String,
    pub leaf: Option<String>,
    pub can: Vec<String>,
    pub busy: bool,
    /// Its text may be shown (`logbook::Local::shows`).
    pub open: bool,
    /// The name of a managed session: it has no `mm_session`.
    pub managed: Option<String>,
    pub source: Option<Source>,
}

/// What comes next for a follower.
#[derive(Debug)]
pub(super) enum Step {
    Frame(Reply, Cursor),
    Wait,
    Over,
}

#[derive(Debug)]
pub(super) struct Session {
    pub instance: String,
    pub agent: &'static str,
    pub pid: u32,
    /// Unix seconds: the process's start.
    pub started: u64,
    inner: Mutex<Inner>,
    /// Bumped at each change, for followers and for a command's answer.
    changed: watch::Sender<u64>,
}

#[derive(Debug, Default)]
struct Inner {
    generation: u64,
    hello: Hello,
    /// To the agent, while it is connected.
    link: Option<mpsc::Sender<Told>>,
    seq: u64,
    view: View,
    kept: VecDeque<(usize, Event)>,
    kept_bytes: usize,
    writing: Option<Writing>,
    /// A reply that began while the session was withheld: its start is not
    /// here, so nobody can say if a secret goes on in the rest of it.
    unseen: Option<u64>,
    /// Lines of output that no event has yet, by tool call.
    lines: BTreeMap<String, u64>,
    asked: HashMap<String, Asked>,
    /// The places to fork from: the view has them while its text is shown.
    forks: Vec<ForkPoint>,
    commands: HashMap<String, Sent>,
    /// Of earlier generations, the oldest first.
    before: VecDeque<(u64, HashMap<String, Sent>)>,
}

#[derive(Debug)]
struct Asked {
    question: Question,
    until: Instant,
    /// An answer is on its way to the agent: the first one wins.
    taken: bool,
}

#[derive(Debug)]
struct Sent {
    what: [u8; 32],
    since: Instant,
    /// The farthest that it was known to be (`rank`).
    reached: u8,
    state: CommandState,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// How far a command is: it never goes back.
fn rank(is: &str) -> u8 {
    match is {
        "queued" => 1,
        "started" => 2,
        "done" | "dropped" | "refused" => 3,
        _ => 0,
    }
}

impl Session {
    pub fn new(instance: String, agent: &'static str, pid: u32, started: u64) -> Self {
        Self { instance, agent, pid, started, inner: Mutex::default(), changed: watch::Sender::new(0) }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    /// `work` on the session, then wakes who waits for a change.
    fn change<T>(&self, work: impl FnOnce(&mut Inner) -> T) -> T {
        let (done, moved) = {
            let mut inner = self.lock();
            let before = (inner.generation, inner.seq);
            let done = work(&mut inner);
            (done, before != (inner.generation, inner.seq))
        };
        if moved {
            self.changed.send_modify(|n| *n += 1);
        }
        done
    }

    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// (manymux session or the managed one's name, conversation)
    pub fn place(&self) -> (String, String) {
        let inner = self.lock();
        (inner.hello.managed.clone().unwrap_or_else(|| inner.view.mm_session.clone()), inner.hello.session_id.clone())
    }

    /// A managed session's: its text may be shown.
    pub fn is_open(&self) -> bool {
        self.lock().hello.open
    }

    /// The agent connected: a new generation. What it did not confirm before
    /// stays unknown for good.
    pub fn attach(&self, hello: Hello, link: mpsc::Sender<Told>) -> u64 {
        self.change(|inner| {
            // Two at once from one process: the new one counts.
            if let Some(before) = &inner.link {
                let _ = before.try_send(Told::No { why: "replaced".into(), again: false });
            }
            inner.lose();
            let old = (inner.generation, std::mem::take(&mut inner.commands));
            if !old.1.is_empty() {
                inner.before.push_back(old);
                if inner.before.len() > BEFORE {
                    inner.before.pop_front();
                }
            }
            inner.generation += 1;
            (inner.seq, inner.kept_bytes) = (0, 0);
            inner.kept.clear();
            inner.view = View {
                status: if hello.busy { "busy" } else { "idle" }.into(),
                mm_session: hello.mm_session.clone(),
                leaf: hello.leaf.clone(),
                // What came of them is still news.
                commands: std::mem::take(&mut inner.view.commands),
                ..Default::default()
            };
            inner.forks.clear();
            let more = if hello.managed.is_some() { &MANAGED[..] } else { &[] };
            let can = KINDS.iter().chain(more).filter(|k| hello.can.iter().any(|c| c == *k)).map(|k| k.to_string()).collect();
            inner.hello = Hello { can, ..hello };
            inner.link = Some(link);
            inner.generation
        })
    }

    /// The agent of `generation` is not connected any more.
    pub fn detach(&self, generation: u64) {
        self.change(|inner| {
            if inner.generation == generation && inner.link.is_some() {
                inner.lose();
                inner.push(Change::Status { status: "detached".into() });
            }
        });
    }

    /// Its process is gone, or it stays silent: the instance is over.
    pub fn end(&self, generation: u64) {
        self.change(|inner| {
            if inner.generation == generation && inner.view.status != "ended" {
                inner.lose();
                inner.push(Change::Status { status: "ended".into() });
            }
        });
    }

    pub fn is_detached(&self) -> bool {
        self.lock().link.is_none()
    }

    pub fn is_over(&self) -> bool {
        self.lock().view.status == "ended"
    }

    /// A line of the agent of `generation`.
    pub fn heard(&self, generation: u64, heard: Heard, redact: bool) {
        self.change(|inner| {
            if inner.generation == generation && inner.link.is_some() {
                inner.heard(heard, redact);
            }
        });
    }

    /// Several times a second: what was coalesced, and what is too late.
    pub fn tick(&self, now: Instant, redact: bool) {
        self.change(|inner| {
            inner.flush(redact);
            let late: Vec<String> = inner.asked.iter().filter(|(_, a)| now >= a.until).map(|(id, _)| id.clone()).collect();
            for id in late {
                inner.close(&id, "expired");
            }
            let silent = |s: &&mut Sent| s.state.is == "sent" && now.duration_since(s.since) >= NO_WORD;
            let mut news = Vec::new();
            for sent in inner.commands.values_mut().filter(|s| silent(s)) {
                (sent.state.is, sent.state.why) = ("unknown".into(), Some("sent".into()));
                sent.state.at = now_ms();
                news.push(sent.state.clone());
            }
            for command in news {
                inner.push(Change::Command { command });
            }
        });
    }

    /// The manymux session that it runs in now, and whether its text may be
    /// shown.
    pub fn moved(&self, mm_session: &str, open: bool) {
        self.change(|inner| {
            if inner.view.mm_session != mm_session {
                inner.push(Change::Session { mm_session: mm_session.into() });
            }
            if inner.hello.open != open {
                inner.set_open(open);
            }
        });
    }

    pub fn info(&self, device: bool) -> LiveSession {
        let inner = self.lock();
        LiveSession {
            instance: self.instance.clone(),
            generation: inner.generation,
            agent: self.agent.into(),
            pid: self.pid,
            mm_session: inner.view.mm_session.clone(),
            session_id: inner.hello.session_id.clone(),
            state: inner.view.state().into(),
            can: inner.can(device),
            withheld: !inner.hello.open,
            managed: inner.hello.managed.clone(),
        }
    }

    pub fn snapshot(&self, machine: &str, device: bool) -> Snapshot {
        let inner = self.lock();
        Snapshot {
            machine: machine.into(),
            instance: self.instance.clone(),
            generation: inner.generation,
            seq: inner.seq,
            agent: self.agent.into(),
            pid: self.pid,
            session_id: inner.hello.session_id.clone(),
            cwd: inner.hello.cwd.clone(),
            can: inner.can(device),
            withheld: !inner.hello.open,
            managed: inner.hello.managed.clone(),
            source: inner.hello.source.clone(),
            view: inner.view.clone(),
        }
    }

    /// What a follower at `at` gets next: the events after it, or a snapshot
    /// when it has none, is too far behind, or is of another generation.
    pub fn after(&self, at: Option<Cursor>, machine: &str, device: bool) -> Step {
        {
            let inner = self.lock();
            if let Some(at) = at.filter(|at| at.generation == inner.generation && at.seq <= inner.seq) {
                if at.seq == inner.seq {
                    return if inner.view.status == "ended" { Step::Over } else { Step::Wait };
                }
                if inner.kept.front().is_some_and(|(_, first)| first.seq <= at.seq + 1) {
                    let mut size = 0;
                    let next = inner.kept.iter().filter(|(_, event)| event.seq > at.seq).take_while(|(bytes, _)| {
                        size += bytes;
                        size == *bytes || size <= FRAME
                    });
                    let events: Vec<Event> = next.map(|(_, event)| event.clone()).collect();
                    let cursor = Cursor { generation: inner.generation, seq: events.last().map_or(at.seq, |e| e.seq) };
                    let (machine, instance) = (machine.into(), self.instance.clone());
                    return Step::Frame(Reply::Events { machine, instance, generation: inner.generation, events }, cursor);
                }
            }
        }
        let snapshot = Box::new(self.snapshot(machine, device));
        let cursor = snapshot.cursor();
        Step::Frame(Reply::Snapshot { snapshot }, cursor)
    }

    /// Takes a command, once: the same one again is only looked up. The
    /// answer is how it stands now, with its generation.
    pub fn command(&self, asker: &Asker, command: &Command, now: Instant) -> (u64, CommandState) {
        self.change(|inner| (inner.generation, inner.command(asker, command, now)))
    }

    /// How a command of `generation` stands.
    pub fn command_state(&self, generation: u64, asker: &Asker, id: &str) -> Option<CommandState> {
        self.lock().known(generation, &key(asker, id)).map(|sent| sent.state.clone())
    }
}

/// A command's id between etd and the agent: another device's `id` is
/// another command.
fn key(asker: &Asker, id: &str) -> String {
    format!("{}/{id}", asker.id)
}

/// The answer to a command that was not given to the agent now. `lost`: nor
/// can anyone say if it was before.
pub(super) fn not_given(asker: &Asker, command: &Command, why: &str, lost: bool) -> CommandState {
    CommandState {
        id: text::cut(&command.id, MAX_ID),
        by: asker.name.clone(),
        kind: command.what.kind().into(),
        is: if lost && command.again { "unknown" } else { "refused" }.into(),
        why: Some(why.into()),
        aborted: false,
        at: now_ms(),
    }
}

/// `text` for the view: without secrets, one line, not longer than `most`.
fn line(text: &str, most: usize, redact: bool) -> String {
    if redact {
        text::cut(&secrets::redact(text), most)
    } else {
        text::cut(text, most)
    }
}

impl Inner {
    fn can(&self, device: bool) -> Vec<String> {
        let reachable = device && self.link.is_some() && self.has_place();
        self.hello.can.iter().filter(|_| reachable).cloned().collect()
    }

    fn has_place(&self) -> bool {
        self.hello.managed.is_some() || !self.view.mm_session.is_empty()
    }

    fn push(&mut self, change: Change) {
        self.view.apply(&change);
        self.seq += 1;
        let event = Event { seq: self.seq, at: now_ms(), change };
        let bytes = serde_json::to_vec(&event).map_or(0, |json| json.len());
        self.kept_bytes += bytes;
        self.kept.push_back((bytes, event));
        while self.kept.len() > KEPT || (self.kept_bytes > KEPT_BYTES && self.kept.len() > 1) {
            self.kept_bytes -= self.kept.pop_front().map_or(0, |(bytes, _)| bytes);
        }
    }

    /// The connection is lost: what is open has no answer, and nobody can say
    /// what comes of the commands (`why`: what was known last).
    fn lose(&mut self) {
        self.link = None;
        (self.writing, self.unseen, self.lines) = (None, None, BTreeMap::new());
        let open: Vec<String> = self.asked.keys().cloned().collect();
        for id in open {
            self.close(&id, "disconnected");
        }
        let mut news = Vec::new();
        for sent in self.commands.values_mut().filter(|s| !s.state.is_final() && s.state.is != "unknown") {
            sent.state.why = Some(std::mem::replace(&mut sent.state.is, "unknown".into()));
            sent.state.at = now_ms();
            news.push(sent.state.clone());
        }
        for command in news {
            self.push(Change::Command { command });
        }
    }

    /// The owner began to record the session, or stopped it: a new snapshot
    /// for all. What was shown goes, also from the events that are kept.
    fn set_open(&mut self, open: bool) {
        self.hello.open = open;
        self.unseen = self.writing.take().map(|w| w.id).or(self.unseen);
        self.lines.clear();
        (self.view.text, self.view.tools) = (None, Vec::new());
        (self.view.failed, self.view.notice) = (None, None);
        self.view.forks = if open { self.forks.clone() } else { Vec::new() };
        self.view.questions = match open {
            true => self.asked.values().map(|a| a.question.clone()).take(MAX_QUESTIONS).collect(),
            false => Vec::new(),
        };
        self.kept.clear();
        self.kept_bytes = 0;
        // No event has this number: every follower is behind.
        self.seq += 1;
    }

    fn close(&mut self, id: &str, how: &str) {
        if self.asked.remove(id).is_some() && self.hello.open {
            self.push(Change::QuestionClosed { id: id.into(), how: how.into() });
        }
    }

    /// The text and the lines of output that no event has yet.
    fn flush(&mut self, redact: bool) {
        if let Some(writing) = &mut self.writing {
            if let Some(Edit { cut, add }) = writing.edit(redact) {
                let id = writing.id;
                self.push(Change::Text { id, cut, add, done: false, entry: None });
            }
        }
        for (id, lines) in std::mem::take(&mut self.lines) {
            let tool = self.view.tools.iter().find(|t| t.id == id && t.state == "running" && t.lines != lines).cloned();
            if let Some(tool) = tool {
                self.push(Change::Tool { tool: Tool { lines, ..tool } });
            }
        }
    }

    fn heard(&mut self, heard: Heard, redact: bool) {
        // Progress waits for the next tick, all else goes after it.
        if !matches!(heard, Heard::Text { .. } | Heard::Tool { .. }) {
            self.flush(redact);
        }
        let open = self.hello.open;
        match heard {
            Heard::Run { busy: true, .. } => {
                if self.view.status != "busy" {
                    self.writing = None;
                    self.push(Change::Started);
                }
            }
            Heard::Run { busy: false, aborted, failed } => {
                self.end_text(redact);
                // An error can have a part of the conversation in it.
                let failed = failed.map(|e| if open { line(&e, 500, redact) } else { "error".into() });
                self.push(Change::Settled { aborted, failed });
            }
            Heard::Text { id, .. } if !open => self.unseen = Some(id),
            Heard::Text { id, .. } if self.unseen == Some(id) => {}
            Heard::Text { id, add } => {
                if self.writing.as_ref().is_none_or(|w| w.id != id) {
                    self.end_text(redact);
                    self.writing = Some(Writing::new(id));
                }
                self.writing.as_mut().expect("just made").add(&add);
            }
            Heard::TextEnd { id } => {
                if self.writing.as_ref().is_some_and(|w| w.id == id) {
                    self.end_text(redact);
                }
            }
            Heard::Entry { id, entry } => {
                if self.view.text.as_ref().is_some_and(|t: &Text| t.id == id) {
                    let entry = Some(text::cut(&entry, 100));
                    self.push(Change::Text { id, cut: 0, add: String::new(), done: true, entry });
                }
            }
            Heard::Tool { id, name, title, state, lines } if open => self.tool(text::cut(&id, 200), &name, title, &state, lines, redact),
            Heard::About { model, context, window, input, output } => {
                let model = model.map(|m| text::cut(&m, 100));
                let now = (&model, context, window, input, output);
                if now != (&self.view.model, self.view.context, self.view.window, self.view.input, self.view.output) {
                    self.push(Change::Usage { model, context, window, input, output });
                }
            }
            Heard::Leaf { leaf } => {
                let leaf = leaf.map(|l| text::cut(&l, 100));
                if leaf != self.view.leaf {
                    self.push(Change::Leaf { leaf });
                }
            }
            Heard::Queue { pending } => {
                if pending != self.view.pending {
                    self.push(Change::Pending { pending });
                }
            }
            Heard::Dialog { dialog } => {
                let dialog = dialog.map(|d| text::cut(&d, 40));
                if dialog != self.view.dialog {
                    self.push(Change::Dialog { dialog });
                }
            }
            Heard::Thinking { thinking, mut levels } => {
                levels.truncate(MAX_LEVELS);
                if (&thinking, &levels) != (&self.view.thinking, &self.view.levels) {
                    self.push(Change::Thinking { thinking, levels });
                }
            }
            Heard::Models { mut models } => {
                models.truncate(MAX_MODELS);
                if models != self.view.models {
                    self.push(Change::Models { models });
                }
            }
            Heard::Forks { mut forks } => {
                forks.drain(..forks.len().saturating_sub(MAX_FORKS));
                for fork in &mut forks {
                    fork.text = line(&fork.text, 200, redact);
                }
                if forks != self.forks {
                    self.forks = forks.clone();
                    if open {
                        self.push(Change::Forks { forks });
                    }
                }
            }
            Heard::Total { total } => {
                if total != self.view.total {
                    self.push(Change::Total { total });
                }
            }
            Heard::Notice { level, text } if open => {
                let level = ["warning", "error"].into_iter().find(|l| *l == level).unwrap_or("info").into();
                self.push(Change::Notice { notice: Notice { level, text: line(&text, 500, redact), at: now_ms() } });
            }
            Heard::Ask { id, origin, title, text, choices, input, expires_ms } => {
                let known = self.asked.contains_key(&id) || id.is_empty() || id.len() > MAX_ID;
                let good = choices.is_empty() == input.is_some() && choices.len() <= MAX_CHOICES && self.asked.len() < MAX_QUESTIONS;
                if known || !good {
                    return;
                }
                let wait = Duration::from_millis(expires_ms).min(LONGEST_WAIT);
                let question = Question {
                    id: id.clone(),
                    origin: line(&origin, 60, redact),
                    title: line(&title, 300, redact),
                    text: text.map(|t| line(&t, 2000, redact)),
                    choices: choices.iter().map(|c| line(c, 200, redact)).collect(),
                    // Its `prefill` comes back as the answer: rpc.rs lets
                    // only one through that can be shown as it is.
                    input,
                    expires: now_ms() + wait.as_millis() as u64,
                };
                self.asked.insert(id, Asked { question: question.clone(), until: Instant::now() + wait, taken: false });
                if open {
                    self.push(Change::Question { question });
                }
            }
            Heard::Asked { id, how } => {
                let how = ["answered", "expired", "cancelled", "disconnected"].into_iter().find(|h| *h == how).unwrap_or("cancelled");
                self.close(&id, how);
            }
            Heard::Command { id, is, why, aborted } => self.word(&id, &is, why, aborted),
            Heard::Tool { .. } | Heard::Notice { .. } | Heard::Other => {}
        }
    }

    /// The text is whole: its last word too.
    fn end_text(&mut self, redact: bool) {
        let Some(mut writing) = self.writing.take() else { return };
        writing.end();
        let Edit { cut, add } = writing.edit(redact).unwrap_or(Edit { cut: 0, add: String::new() });
        self.push(Change::Text { id: writing.id, cut, add, done: true, entry: None });
    }

    fn tool(&mut self, id: String, name: &str, title: Option<String>, state: &str, lines: u64, redact: bool) {
        let had = self.view.tools.iter().find(|t| t.id == id).cloned();
        match (had, state) {
            (Some(had), "running") if had.state == "running" => {
                self.lines.insert(id, lines);
            }
            // It ended: nothing goes on from there.
            (Some(had), "running") => drop(had),
            (had, state) => {
                self.flush(redact);
                let state = ["running", "done", "failed"].into_iter().find(|s| *s == state).unwrap_or("unknown");
                self.lines.remove(&id);
                let new = Tool {
                    id,
                    name: text::cut(name, 60),
                    title: title.map(|t| line(&t, 300, redact)),
                    started: now_ms(),
                    ..Default::default()
                };
                let had = had.unwrap_or(new);
                let ended = (state != "running").then(now_ms);
                let tool = Tool { state: state.into(), lines: lines.max(had.lines), ended, ..had };
                self.push(Change::Tool { tool });
            }
        }
    }

    /// The agent's word about a command.
    fn word(&mut self, id: &str, is: &str, why: Option<String>, aborted: bool) {
        let busy = self.view.status == "busy";
        let Some(sent) = self.commands.get_mut(id) else { return };
        // What goes into a run is done after it, whatever its adapter says;
        // an answer is done when it is taken.
        let in_a_run = ["prompt", "steer", "follow_up", "stop"].contains(&sent.state.kind.as_str());
        let is = if is == "done" && busy && in_a_run { "started" } else { is };
        let was_unknown = sent.state.is == "unknown";
        let news = match is {
            "unknown" => !was_unknown && !sent.state.is_final(),
            // The agent is sure again.
            _ if was_unknown => rank(is) > 0 && rank(is) >= sent.reached,
            _ => rank(is) > sent.reached,
        };
        if !news {
            return;
        }
        // Of an unknown one: what was known last.
        let why = why.or_else(|| (is == "unknown").then(|| sent.state.is.clone()));
        (sent.state.is, sent.state.aborted, sent.state.at) = (is.into(), aborted, now_ms());
        sent.state.why = why.map(|w| text::cut(&w, 60));
        sent.reached = sent.reached.max(rank(is));
        let command = sent.state.clone();
        self.push(Change::Command { command });
    }

    fn known(&self, generation: u64, key: &str) -> Option<&Sent> {
        if generation == self.generation {
            return self.commands.get(key);
        }
        self.before.iter().find(|(g, _)| *g == generation)?.1.get(key)
    }

    fn command(&mut self, asker: &Asker, command: &Command, now: Instant) -> CommandState {
        let refused = |why: &str| not_given(asker, command, why, false);
        if !asker.device {
            return refused("read_only");
        }
        if !et_proto::live::valid_id(&command.id) {
            return refused("bad_id");
        }
        let key = key(asker, &command.id);
        let what: [u8; 32] = Sha256::digest(serde_json::to_vec(&command.what).unwrap_or_default()).into();
        if let Some(sent) = self.known(command.generation, &key) {
            return if sent.what == what { sent.state.clone() } else { refused("id_reused") };
        }
        if command.generation != self.generation {
            // Of a generation whose ids are all known, it never came.
            let all_known = self.before.iter().any(|(g, _)| *g == command.generation);
            return not_given(asker, command, "stale", !all_known);
        }
        let Some(link) = self.link.clone() else { return refused("detached") };
        if !self.has_place() {
            return refused("no_session");
        }
        if !self.hello.can.iter().any(|can| can == command.what.kind()) {
            return refused("unsupported");
        }
        if let Err(why) = self.fits(&command.what, now) {
            return refused(why);
        }
        if self.commands.len() >= COMMANDS {
            return refused("full");
        }
        let told = match &command.what {
            What::Prompt { text } | What::Steer { text } | What::FollowUp { text } => {
                Told::Do { id: key.clone(), kind: command.what.kind(), text: text.clone() }
            }
            What::SetModel { model: text } | What::SetThinking { level: text } => {
                Told::Do { id: key.clone(), kind: command.what.kind(), text: text.clone() }
            }
            What::Fork { entry } => Told::Do { id: key.clone(), kind: "fork", text: entry.clone().unwrap_or_default() },
            What::Stop | What::Close => Told::Do { id: key.clone(), kind: command.what.kind(), text: String::new() },
            What::Answer { question, choice } => Told::Answer { id: key.clone(), question: question.clone(), choice: *choice },
            What::AnswerText { question, text } => Told::AnswerText { id: key.clone(), question: question.clone(), text: text.clone() },
            What::Dismiss { question } => Told::Dismiss { id: key.clone(), question: question.clone() },
        };
        // Under the lock: it is on its way and in the list, or neither.
        if link.try_send(told).is_err() {
            return refused("detached");
        }
        if let What::Answer { question, .. } | What::AnswerText { question, .. } | What::Dismiss { question } = &command.what {
            if let Some(asked) = self.asked.get_mut(question) {
                asked.taken = true;
            }
        }
        let state = CommandState { is: "sent".into(), why: None, ..refused("") };
        self.commands.insert(key, Sent { what, since: now, reached: 0, state: state.clone() });
        self.push(Change::Command { command: state.clone() });
        state
    }

    /// Whether the agent can take it now. The agent's side looks again.
    fn fits(&self, what: &What, now: Instant) -> Result<(), &'static str> {
        let text = |text: &str| match text.trim().is_empty() {
            true => Err("empty"),
            false if text.len() > MAX_INPUT => Err("too_long"),
            false => Ok(()),
        };
        let busy = self.view.status == "busy";
        // One that is on its way makes it busy in a moment, or changes what
        // the next one means.
        let begins = |s: &Sent| {
            ["prompt", "set_model", "set_thinking", "fork"].contains(&s.state.kind.as_str())
                && ["sent", "queued"].contains(&s.state.is.as_str())
        };
        let idle = || if busy || self.commands.values().any(begins) { Err("busy") } else { Ok(()) };
        // The question, if it can have an answer now.
        let asked = |question: &str| {
            let asked = self.asked.get(question).ok_or("no_question")?;
            if !self.hello.open {
                return Err("withheld");
            }
            if now >= asked.until {
                return Err("expired");
            }
            if asked.taken {
                return Err("answered");
            }
            Ok(&asked.question)
        };
        match what {
            What::Prompt { text: t } => {
                text(t)?;
                idle()?;
            }
            What::SetModel { model } => {
                idle()?;
                if !self.view.models.iter().any(|m| m.id == *model) {
                    return Err("no_model");
                }
            }
            What::SetThinking { level } => {
                idle()?;
                if !self.view.levels.contains(level) {
                    return Err("no_level");
                }
            }
            What::Fork { entry } => {
                idle()?;
                // A copy is a new conversation, which would be recorded when
                // only this one is not.
                if !self.hello.open {
                    return Err("withheld");
                }
                if entry.as_ref().is_some_and(|entry| !self.forks.iter().any(|f| f.entry == *entry)) {
                    return Err("no_entry");
                }
            }
            What::Close => {}
            What::Steer { text: t } | What::FollowUp { text: t } => {
                text(t)?;
                if !busy {
                    return Err("idle");
                }
            }
            What::Stop if !busy => return Err("idle"),
            What::Stop => {}
            What::Answer { question, choice } => {
                if *choice as usize >= asked(question)?.choices.len() {
                    return Err("bad_choice");
                }
            }
            What::AnswerText { question, text } => {
                if asked(question)?.input.is_none() {
                    return Err("bad_choice");
                }
                if text.len() > MAX_INPUT {
                    return Err("too_long");
                }
            }
            What::Dismiss { question } => {
                asked(question)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [&str; 5] = KINDS;

    struct Agent {
        session: Session,
        generation: u64,
        told: mpsc::Receiver<Told>,
    }

    fn hello(open: bool) -> Hello {
        let can = ALL.iter().map(|k| k.to_string()).chain(["set_model".to_string()]).collect();
        Hello { session_id: "s".into(), cwd: "/w".into(), mm_session: "work".into(), can, open, ..Default::default() }
    }

    fn agent(open: bool) -> Agent {
        let session = Session::new("i".into(), "pi", 1, 0);
        let (tx, told) = mpsc::channel(ON_THE_WAY);
        let generation = session.attach(hello(open), tx);
        Agent { session, generation, told }
    }

    impl Agent {
        fn says(&self, line: serde_json::Value) {
            self.session.heard(self.generation, serde_json::from_value(line).unwrap(), true);
        }

        fn view(&self) -> View {
            self.session.snapshot("m", true).view
        }

        fn sent(&self, by: &Asker, id: &str, what: What) -> CommandState {
            self.session.command(by, &self.command(id, what), Instant::now()).1
        }

        fn command(&self, id: &str, what: What) -> Command {
            Command { v: 1, instance: "i".into(), generation: self.generation, id: id.into(), again: false, what }
        }

        /// What was given to the agent since the last look.
        fn given(&mut self) -> Vec<Told> {
            std::iter::from_fn(|| self.told.try_recv().ok()).collect()
        }

        fn asks(&self, id: &str, ms: u64) {
            self.says(serde_json::json!({"t": "ask", "id": id, "origin": "deploy", "title": "Ship it?", "choices": ["yes", "no"],
                "expires_ms": ms}));
        }
    }

    fn device(name: &str) -> Asker {
        Asker { id: format!("id-{name}"), name: name.into(), device: true }
    }

    fn prompt(text: &str) -> What {
        What::Prompt { text: text.into() }
    }

    fn is(state: &CommandState) -> (&str, Option<&str>) {
        (&state.is, state.why.as_deref())
    }

    /// A follower's own copy, moved on by what it gets.
    fn catch_up(session: &Session, have: &mut Option<Snapshot>) -> usize {
        let mut snapshots = 0;
        loop {
            match session.after(have.as_ref().map(Snapshot::cursor), "m", true) {
                Step::Frame(Reply::Snapshot { snapshot }, at) => {
                    assert_eq!(snapshot.cursor(), at);
                    *have = Some(*snapshot);
                    snapshots += 1;
                }
                Step::Frame(Reply::Events { events, .. }, at) => {
                    let mine = have.as_mut().unwrap();
                    assert!(events.iter().all(|e| mine.apply(e)));
                    assert_eq!(mine.cursor(), at);
                }
                _ => return snapshots,
            }
        }
    }

    #[test]
    fn a_follower_has_the_same_view_by_events_as_by_a_snapshot() {
        let agent = agent(true);
        let mut have = None;
        assert_eq!(catch_up(&agent.session, &mut have), 1);
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        for word in ["Let ", "me ", "look ", "at it."] {
            agent.says(serde_json::json!({"t": "text", "id": 1, "add": word}));
        }
        agent.session.tick(Instant::now(), true);
        assert_eq!(catch_up(&agent.session, &mut have), 0);
        assert_eq!(have.as_ref().unwrap().view.text.as_ref().unwrap().text, "Let me look at ", "the last word waits");
        agent.says(serde_json::json!({"t": "tool", "id": "t1", "name": "bash", "title": "env GH_TOKEN=abcdefgh12345678 ls\n-l", "state": "running"}));
        for lines in 1..200 {
            agent.says(serde_json::json!({"t": "tool", "id": "t1", "name": "bash", "state": "running", "lines": lines}));
        }
        let before = have.as_ref().unwrap().seq;
        agent.session.tick(Instant::now(), true);
        assert_eq!(catch_up(&agent.session, &mut have), 0);
        assert!(have.as_ref().unwrap().seq - before <= 3, "progress is one event, not 200");
        agent.says(serde_json::json!({"t": "tool", "id": "t1", "name": "bash", "state": "failed", "lines": 200}));
        agent.says(serde_json::json!({"t": "text_end", "id": 1}));
        agent.says(serde_json::json!({"t": "entry", "id": 1, "entry": "e9"}));
        agent.says(serde_json::json!({"t": "about", "model": "m", "context": 10, "window": 100, "input": 1, "output": 2}));
        agent.says(serde_json::json!({"t": "queue", "pending": true}));
        agent.says(serde_json::json!({"t": "later", "x": 1}));
        assert_eq!(catch_up(&agent.session, &mut have), 0);
        let mine = have.as_ref().unwrap();
        assert_eq!(*mine, agent.session.snapshot("m", true));
        let tool = &mine.view.tools[0];
        assert_eq!(
            (tool.state.as_str(), tool.lines, tool.title.as_deref()),
            ("failed", 200, Some("env GH_TOKEN=[redacted: secret] ls -l"))
        );
        let text = mine.view.text.as_ref().unwrap();
        assert_eq!((text.text.as_str(), text.done, text.entry.as_deref()), ("Let me look at it.", true, Some("e9")));
        // The agent of a generation before says nothing any more.
        agent.session.heard(agent.generation - 1, Heard::Run { busy: false, aborted: false, failed: None }, true);
        assert_eq!(agent.view().status, "busy");
    }

    #[test]
    fn who_is_too_far_behind_or_elsewhere_gets_a_snapshot() {
        let agent = agent(true);
        let mut slow = None;
        catch_up(&agent.session, &mut slow);
        for n in 0..KEPT + 5 {
            agent.says(serde_json::json!({"t": "leaf", "leaf": n.to_string()}));
        }
        let old = slow.as_ref().unwrap().cursor();
        assert_eq!(catch_up(&agent.session, &mut slow), 1, "the events after it are gone");
        assert_eq!(slow, Some(agent.session.snapshot("m", true)));
        assert!(agent.session.lock().kept.len() <= KEPT);
        // One of the future, or of another generation: no events either.
        for at in [Cursor { seq: 1 << 40, ..old }, Cursor { generation: 9, seq: 1 }] {
            assert!(matches!(agent.session.after(Some(at), "m", true), Step::Frame(Reply::Snapshot { .. }, _)));
        }
        // Large events: the memory for them is bounded too.
        for n in 0..12 {
            let text = format!("{n} ").repeat(25_000);
            agent.says(serde_json::json!({"t": "text", "id": n, "add": text}));
            agent.says(serde_json::json!({"t": "text_end", "id": n}));
        }
        let inner = agent.session.lock();
        assert!(inner.kept_bytes <= KEPT_BYTES + 200_000, "{}", inner.kept_bytes);
        assert_eq!(inner.kept_bytes, inner.kept.iter().map(|(b, _)| b).sum::<usize>());
    }

    #[test]
    fn a_command_goes_to_the_agent_once() {
        let mut agent = agent(true);
        let (phone, mac) = (device("phone"), device("mac"));
        agent.given();
        assert_eq!(is(&agent.sent(&phone, "a", prompt("hi"))), ("sent", None));
        assert_eq!(is(&agent.sent(&phone, "a", prompt("hi"))), ("sent", None), "a retry");
        assert_eq!(agent.given(), [Told::Do { id: "id-phone/a".into(), kind: "prompt", text: "hi".into() }]);
        assert_eq!(is(&agent.sent(&phone, "a", prompt("other"))), ("refused", Some("id_reused")));
        // The same id from another device is another command; the agent
        // begins a run already.
        assert_eq!(is(&agent.sent(&mac, "a", prompt("hi"))), ("refused", Some("busy")));
        assert_eq!(agent.given(), []);

        let word = |is: &str| serde_json::json!({"t": "command", "id": "id-phone/a", "is": is});
        agent.says(word("queued"));
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        agent.says(word("started"));
        // Not done before the run is: a retry says how it stands.
        agent.says(word("done"));
        agent.says(word("queued"));
        assert_eq!(is(&agent.sent(&phone, "a", prompt("hi"))), ("started", None));
        assert_eq!(is(&agent.sent(&phone, "b", prompt("more"))), ("refused", Some("busy")));
        assert_eq!(is(&agent.sent(&phone, "c", What::FollowUp { text: "more".into() })), ("sent", None));
        agent.says(serde_json::json!({"t": "run", "busy": false}));
        agent.says(word("done"));
        assert_eq!(is(&agent.sent(&phone, "a", prompt("hi"))), ("done", None));
        assert_eq!(agent.given().len(), 1, "only c");
        assert_eq!(is(&agent.sent(&phone, "d", What::Stop)), ("refused", Some("idle")));
        let shown: Vec<_> = agent.view().commands.iter().map(|c| (c.id.clone(), c.by.clone(), c.is.clone())).collect();
        assert_eq!(shown, [("a".into(), "phone".into(), "done".into()), ("c".into(), "phone".into(), "sent".into())]);
    }

    #[test]
    fn only_a_device_and_only_what_the_agent_takes() {
        let mut agent = agent(true);
        agent.given();
        let machine = Asker { device: false, ..device("trigkey") };
        assert_eq!(is(&agent.sent(&machine, "a", prompt("hi"))), ("refused", Some("read_only")));
        assert!(agent.session.info(false).can.is_empty() && agent.session.snapshot("m", false).can.is_empty());
        assert_eq!(agent.session.info(true).can, ALL, "no kind that this etd does not know");
        let phone = device("phone");
        for (id, text, why) in
            [("", "x", "bad_id"), ("a/b", "x", "bad_id"), ("e", " \n", "empty"), ("l", &"x".repeat(MAX_INPUT + 1), "too_long")]
        {
            assert_eq!(is(&agent.sent(&phone, id, prompt(text))), ("refused", Some(why)));
        }
        assert_eq!(is(&agent.sent(&phone, "s", What::Steer { text: "x".into() })), ("refused", Some("idle")));
        let (tx, _told) = mpsc::channel(1);
        let hello = Hello { can: vec!["stop".into()], busy: true, ..hello(true) };
        agent.generation = agent.session.attach(hello, tx);
        assert_eq!(is(&agent.sent(&phone, "s", What::Steer { text: "x".into() })), ("refused", Some("unsupported")));
        // Its manymux session ended: nobody could see what comes of it.
        agent.session.moved("", false);
        assert_eq!(is(&agent.sent(&phone, "s", What::Stop)), ("refused", Some("no_session")));
        assert_eq!(agent.given(), [Told::No { why: "replaced".into(), again: false }], "the first connection is told");
    }

    #[test]
    fn after_the_connection_nobody_knows_and_nothing_goes_out_again() {
        let mut agent = agent(true);
        let phone = device("phone");
        agent.sent(&phone, "a", prompt("hi"));
        agent.session.tick(Instant::now() + NO_WORD, true);
        assert_eq!(is(&agent.view().commands[0]), ("unknown", Some("sent")), "no word");
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        agent.says(serde_json::json!({"t": "command", "id": "id-phone/a", "is": "started"}));
        assert_eq!(is(&agent.view().commands[0]), ("started", None), "a late word counts");
        for (word, now) in
            [("unknown", ("unknown", Some("started"))), ("queued", ("unknown", Some("started"))), ("started", ("started", None))]
        {
            agent.says(serde_json::json!({"t": "command", "id": "id-phone/a", "is": word}));
            assert_eq!(is(&agent.view().commands[0]), now);
        }
        agent.sent(&phone, "b", What::Steer { text: "x".into() });
        let old = agent.command("a", prompt("hi"));
        agent.session.detach(agent.generation);
        assert_eq!(agent.view().status, "detached");
        assert_eq!(is(&agent.sent(&phone, "c", prompt("hi"))), ("refused", Some("detached")));
        let (tx, mut told) = mpsc::channel(ON_THE_WAY);
        agent.generation = agent.session.attach(hello(true), tx);
        let now = Instant::now();
        // A retry for the generation before: how it stood, not once more.
        assert_eq!(is(&agent.session.command(&phone, &old, now).1), ("unknown", Some("started")));
        // One that never came, and one that the asker is not sure of.
        let lost = Command { id: "z".into(), ..old.clone() };
        assert_eq!(is(&agent.session.command(&phone, &Command { again: true, ..lost.clone() }, now).1), ("refused", Some("stale")));
        let long_ago = Command { generation: 77, again: true, ..lost };
        assert_eq!(is(&agent.session.command(&phone, &long_ago, now).1), ("unknown", Some("stale")));
        assert!(told.try_recv().is_err(), "nothing went out");
        let shown: Vec<_> = agent.view().commands.iter().map(|c| (c.id.clone(), c.why.clone().unwrap_or_default())).collect();
        assert_eq!(shown, [("a".into(), "started".into()), ("b".into(), "sent".into())]);
    }

    #[test]
    fn one_answer_wins_and_none_after_the_end() {
        let mut agent = agent(true);
        let (phone, mac) = (device("phone"), device("mac"));
        agent.given();
        agent.asks("q", 60_000);
        assert_eq!(agent.session.info(true).state, "waiting");
        let yes = |choice| What::Answer { question: "q".into(), choice };
        assert_eq!(is(&agent.sent(&phone, "a", yes(2))), ("refused", Some("bad_choice")));
        assert_eq!(is(&agent.sent(&phone, "b", yes(0))), ("sent", None));
        assert_eq!(is(&agent.sent(&mac, "b", yes(1))), ("refused", Some("answered")));
        assert_eq!(agent.given(), [Told::Answer { id: "id-phone/b".into(), question: "q".into(), choice: 0 }]);
        agent.says(serde_json::json!({"t": "command", "id": "id-phone/b", "is": "done"}));
        agent.says(serde_json::json!({"t": "asked", "id": "q", "how": "answered"}));
        assert!(agent.view().questions.is_empty());
        assert_eq!(is(&agent.sent(&mac, "c", yes(1))), ("refused", Some("no_question")));

        // It expires by etd's clock too; a closed one is no answer.
        agent.asks("r", 20);
        let late = agent.command("d", What::Answer { question: "r".into(), choice: 0 });
        let after = Instant::now() + Duration::from_millis(50);
        assert_eq!(is(&agent.session.command(&phone, &late, after).1), ("refused", Some("expired")));
        agent.session.tick(after, true);
        assert!(agent.view().questions.is_empty());
        agent.asks("s", 60_000);
        agent.session.detach(agent.generation);
        let closed: Vec<Change> = agent.session.lock().kept.iter().map(|(_, e)| e.change.clone()).collect();
        let how = |id: &str| closed.iter().find_map(|c| matches!(c, Change::QuestionClosed { id: i, .. } if i == id).then(|| c.clone()));
        assert_eq!(how("r"), Some(Change::QuestionClosed { id: "r".into(), how: "expired".into() }));
        assert_eq!(how("s"), Some(Change::QuestionClosed { id: "s".into(), how: "disconnected".into() }));
        assert_eq!(agent.given(), [], "no answer went out for them");
    }

    #[test]
    fn a_session_that_is_not_recorded_shows_no_text() {
        let mut agent = agent(false);
        let phone = device("phone");
        let mut have = None;
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        agent.says(serde_json::json!({"t": "text", "id": 1, "add": "half of a secret: ghp_a1B2c3"}));
        agent.says(serde_json::json!({"t": "tool", "id": "t", "name": "bash", "title": "cat plan", "state": "running"}));
        agent.asks("q", 60_000);
        catch_up(&agent.session, &mut have);
        let json = serde_json::to_string(&have).unwrap();
        assert!(have.as_ref().unwrap().withheld && !json.contains("secret") && !json.contains("plan") && !json.contains("Ship"), "{json}");
        assert_eq!(have.as_ref().unwrap().view.status, "busy");
        assert_eq!(is(&agent.sent(&phone, "a", What::Answer { question: "q".into(), choice: 0 })), ("refused", Some("withheld")));
        // The owner lets it be recorded: from the next reply on.
        agent.session.moved("work", true);
        agent.says(serde_json::json!({"t": "text", "id": 1, "add": "D4e5F6 and on"}));
        agent.says(serde_json::json!({"t": "text_end", "id": 1}));
        assert_eq!((agent.view().text, agent.view().questions.len()), (None, 1));
        agent.says(serde_json::json!({"t": "text", "id": 2, "add": "open words"}));
        agent.says(serde_json::json!({"t": "text_end", "id": 2}));
        assert_eq!(catch_up(&agent.session, &mut have), 1);
        assert_eq!(have.as_ref().unwrap().view.text.as_ref().unwrap().text, "open words");
        // And not any more: what was shown is in no event and no snapshot.
        agent.session.moved("work", false);
        assert!(agent.session.lock().kept.is_empty());
        assert_eq!(catch_up(&agent.session, &mut have), 1);
        assert!(!serde_json::to_string(&have).unwrap().contains("open words"));
        agent.given();
    }

    #[test]
    fn a_new_conversation_starts_empty() {
        let agent = agent(true);
        let mut have = None;
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        catch_up(&agent.session, &mut have);
        agent.session.detach(agent.generation);
        let (tx, _told) = mpsc::channel(ON_THE_WAY);
        agent.session.attach(Hello { session_id: "other".into(), ..hello(true) }, tx);
        assert_eq!(catch_up(&agent.session, &mut have), 1);
        let have = have.unwrap();
        assert_eq!((have.generation, have.session_id.as_str(), have.view.status.as_str()), (agent.generation + 1, "other", "idle"));
        agent.session.end(agent.generation);
        assert!(!agent.session.is_over(), "an end of the generation before");
        agent.session.end(have.generation);
        assert!(matches!(agent.session.after(Some(Cursor { seq: have.seq + 1, ..have.cursor() }), "m", true), Step::Over));
    }

    fn managed(open: bool) -> Agent {
        let agent = agent(open);
        let can = ALL.iter().chain(&MANAGED).map(|k| k.to_string()).collect();
        let (tx, told) = mpsc::channel(ON_THE_WAY);
        let hello = Hello { mm_session: String::new(), managed: Some("managed/1".into()), can, ..hello(open) };
        let generation = agent.session.attach(hello, tx);
        let agent = Agent { generation, told, ..agent };
        agent.says(serde_json::json!({"t": "models", "models": [{"id": "a/b", "name": "B", "provider": "a"}]}));
        agent.says(serde_json::json!({"t": "thinking", "thinking": "off", "levels": ["off", "high"]}));
        agent.says(serde_json::json!({"t": "forks", "forks": [{"entry": "e1", "text": "the first"}]}));
        agent
    }

    #[test]
    fn only_what_a_managed_session_has_can_be_chosen() {
        let mut agent = managed(true);
        let phone = device("phone");
        assert_eq!(agent.session.info(true).can.len(), 11);
        let no = [
            (What::SetModel { model: "a/c".into() }, "no_model"),
            (What::SetThinking { level: "max".into() }, "no_level"),
            (What::Fork { entry: Some("e2".into()) }, "no_entry"),
            (What::Dismiss { question: "q".into() }, "no_question"),
        ];
        for (n, (what, why)) in no.into_iter().enumerate() {
            assert_eq!(is(&agent.sent(&phone, &format!("n{n}"), what)), ("refused", Some(why)));
        }
        assert!(agent.given().is_empty());
        assert_eq!(agent.sent(&phone, "m", What::SetModel { model: "a/b".into() }).is, "sent");
        // What it is asked with is not settled yet.
        assert_eq!(is(&agent.sent(&phone, "p", prompt("hi"))), ("refused", Some("busy")));
        agent.says(serde_json::json!({"t": "command", "id": "id-phone/m", "is": "done"}));
        assert_eq!(agent.view().commands.iter().find(|c| c.id == "m").unwrap().is, "done");
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        assert_eq!(is(&agent.sent(&phone, "f", What::Fork { entry: None })), ("refused", Some("busy")));
        assert_eq!(agent.sent(&phone, "c", What::Close).is, "sent", "at any time");
        // A machine only looks.
        assert!(agent.session.info(false).can.is_empty());
    }

    #[test]
    fn a_session_that_is_not_recorded_is_not_forked() {
        let agent = managed(false);
        assert!(agent.view().forks.is_empty());
        let fork = What::Fork { entry: Some("e1".into()) };
        assert_eq!(is(&agent.sent(&device("phone"), "f", fork)), ("refused", Some("withheld")));
        agent.says(serde_json::json!({"t": "notice", "level": "info", "text": "secret plans"}));
        agent.says(serde_json::json!({"t": "run", "busy": true}));
        agent.says(serde_json::json!({"t": "run", "busy": false, "failed": "secret plans"}));
        assert_eq!((agent.view().notice, agent.view().failed.as_deref()), (None, Some("error")));
        agent.session.moved("", true);
        assert_eq!(agent.view().forks.len(), 1);
    }

    #[test]
    fn a_question_for_a_text_takes_a_text() {
        let mut agent = managed(true);
        let phone = device("phone");
        agent.says(serde_json::json!({"t": "ask", "id": "q", "origin": "x", "title": "Name?", "choices": [], "input": {"lines": false}, "expires_ms": 9000}));
        assert_eq!(agent.view().questions[0].input, Some(Input::default()));
        assert_eq!(is(&agent.sent(&phone, "a", What::Answer { question: "q".into(), choice: 0 })), ("refused", Some("bad_choice")));
        let text = What::AnswerText { question: "q".into(), text: "main".into() };
        assert_eq!(agent.sent(&phone, "b", text.clone()).is, "sent");
        assert_eq!(is(&agent.sent(&phone, "c", text)), ("refused", Some("answered")));
        assert_eq!(agent.given(), [Told::AnswerText { id: "id-phone/b".into(), question: "q".into(), text: "main".into() }]);
    }
}
