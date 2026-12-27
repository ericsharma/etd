//! Pi's RPC mode (`pi --mode rpc`, Pi 1.12), for a managed session: Pi's
//! lines become the neutral `Heard` of session.rs, and what a device sends
//! becomes Pi's commands. No process here: managed.rs has it.
//!
//! What goes to Pi is only what `Adapter::told` writes: no line of a device
//! goes through as it is, and Pi's `bash`, `export_html`, `switch_session`
//! and settings are never asked for.
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use et_proto::live::{ForkPoint, Input, Model, Source, Total, MAX_CHOICES, MAX_FORKS, MAX_MODELS, MAX_QUESTIONS};
use serde::Deserialize;
use serde_json::{json, Value};

use super::session::{Heard, Told};
use crate::{secrets, text};

/// The longest line of Pi that is read. A longer one is left out (the output
/// of a tool, an image): nothing here needs one.
const LONGEST: usize = 16 * 1024 * 1024;
/// As much of one reply as etd follows.
const REPLY: usize = 256 * 1024;
/// Pi says what it has in this time, or it is taken for not there.
const PROBE: Duration = Duration::from_secs(20);
/// A dialog with no time of its own waits so long.
const DIALOG: Duration = Duration::from_secs(3600);
/// The most of an editor's text that is shown to change.
const PREFILL: usize = 16 * 1024;

/// What Pi can be told in any case.
const CAN: [&str; 8] = ["prompt", "steer", "follow_up", "stop", "answer", "answer_text", "dismiss", "close"];

/// Lines, split at LF alone: U+2028 is a character of a JSON string. The
/// bytes of half a character wait for the rest of their line.
#[derive(Debug, Default)]
pub(super) struct Frames {
    buf: Vec<u8>,
    /// In a line that is too long, until its end.
    skips: bool,
    /// Lines that were left out.
    pub skipped: usize,
}

impl Frames {
    /// The lines that `more` ends.
    pub fn feed(&mut self, mut more: &[u8]) -> Vec<Vec<u8>> {
        let mut lines = Vec::new();
        while let Some(at) = more.iter().position(|&b| b == b'\n') {
            self.take(&more[..at]);
            more = &more[at + 1..];
            let mut line = std::mem::take(&mut self.buf);
            if std::mem::take(&mut self.skips) {
                self.skipped += 1;
                continue;
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if !line.is_empty() {
                lines.push(line);
            }
        }
        self.take(more);
        lines
    }

    fn take(&mut self, part: &[u8]) {
        if self.skips || self.buf.len() + part.len() > LONGEST {
            (self.skips, self.buf) = (true, Vec::new());
        } else {
            self.buf.extend_from_slice(part);
        }
    }
}

/// What the adapter wants done, in this order.
#[derive(Debug)]
pub(super) enum Out {
    /// A line for Pi.
    Pi(Value),
    /// For the view.
    Say(Heard),
    /// Pi is in this conversation now: what comes after is about it.
    Here(Here),
    /// The owner ends the session.
    Close,
    /// Pi does not say which conversation it is in: nothing can go on.
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Here {
    pub session_id: String,
    /// Pi writes it with its first reply.
    pub file: Option<String>,
    pub source: Option<Source>,
    pub can: Vec<String>,
}

/// What a request to Pi was for: its answer is found by its id alone.
#[derive(Debug)]
enum Want {
    State,
    Models,
    Levels,
    Forks,
    Stats,
    /// The entries since the last ones, for the reply with this id.
    Entries {
        reply: u64,
    },
    /// A command of a device.
    Prompt(String),
    Queue(String),
    SetModel(String),
    SetThinking(String),
    Fork {
        id: String,
        source: Source,
    },
    Abort,
    /// These commands were in the queue. `settled`: Pi had no more to do.
    Clear {
        ids: Vec<String>,
        settled: bool,
    },
}

/// What waits for Pi's state to be read again.
#[derive(Debug)]
enum Then {
    Start,
    Command(String),
    Fork { id: String, source: Source },
}

/// A command that Pi has, until it is known what came of it.
#[derive(Debug)]
struct Given {
    id: String,
    kind: &'static str,
    text: String,
    is: &'static str,
    /// How many runs had ended when it was sent.
    after: u64,
}

#[derive(Debug)]
struct Dialog {
    /// As Pi has them: the view's are cut and have no secrets.
    options: Vec<String>,
    kind: DialogKind,
    until: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    Select,
    Confirm,
    Text,
}

#[derive(Debug, Default)]
struct Reply {
    id: u64,
    bytes: usize,
    block: Option<u64>,
}

#[derive(Debug, Default)]
pub(super) struct Adapter {
    next: u64,
    pending: HashMap<String, (Want, Instant)>,
    then: Option<Then>,
    session_id: String,
    file: Option<String>,
    source: Option<Source>,
    /// The last entry that is known. None: none yet.
    leaf: Option<String>,
    /// All entries up to `leaf` are known, so Pi can be asked for the next.
    follows: bool,
    model: Option<String>,
    window: Option<u64>,
    context: Option<u64>,
    thinking: Option<String>,
    levels: Option<Vec<String>>,
    models: Option<Vec<Model>>,
    forks: Option<Vec<ForkPoint>>,
    total: Option<Total>,
    busy: bool,
    compacting: bool,
    queued: bool,
    failed: Option<String>,
    /// So many dialogs more are closed for a stop: not without an end, for an
    /// extension that asks until it has an answer.
    unasked: u8,
    /// Runs that ended, and whether the last one was stopped.
    runs: u64,
    aborted: bool,
    used: (u64, u64),
    reply: Reply,
    tools: BTreeMap<String, (String, Option<String>, u64)>,
    given: Vec<Given>,
    dialogs: HashMap<String, Dialog>,
    unread: bool,
    out: Vec<Out>,
}

#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    data: Value,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    #[serde(rename = "assistantMessageEvent")]
    event: Delta,
}

#[derive(Deserialize)]
struct Delta {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "contentIndex")]
    block: Option<u64>,
    delta: Option<String>,
}

/// Texts of a message's or a tool result's content, never the thinking.
fn words(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts = parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str());
            texts.collect::<Vec<_>>().join("\n\n")
        }
        _ => String::new(),
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(String::from)
}

/// The command, the file or the like of a tool call.
fn title(args: &Value) -> Option<String> {
    let title = ["command", "path", "file_path", "pattern", "query", "url"].iter().find_map(|k| args[k].as_str())?;
    if title.len() <= 2000 {
        return Some(title.into());
    }
    // Cut between words, so that half of a secret is not taken for none.
    let head = &title[..et_proto::live::floor(title, 2000)];
    Some(head[..head.rfind(char::is_whitespace).unwrap_or(0)].into())
}

fn model_id(model: &Value) -> Option<String> {
    Some(format!("{}/{}", model["provider"].as_str()?, model["id"].as_str()?))
}

/// What Pi is told: text, never one of its commands, skills or templates,
/// which it knows by a "/" at the start.
fn plain(text: &str) -> String {
    if text.starts_with('/') {
        format!(" {text}")
    } else {
        text.into()
    }
}

impl Adapter {
    /// What Pi is asked first.
    pub fn start(&mut self, now: Instant) -> Vec<Out> {
        self.look(Then::Start, now);
        self.done()
    }

    /// Where a conversation is that Pi opened, as its extension says it.
    pub fn at(&mut self, leaf: Option<String>) {
        // With no entry at all, there is nothing before the next one.
        self.follows = leaf.is_some() || self.forks.as_ref().is_some_and(Vec::is_empty);
        self.leaf = leaf;
    }

    /// Nothing runs, nothing waits for the owner.
    pub fn is_quiet(&self) -> bool {
        !self.busy && self.then.is_none() && self.dialogs.is_empty()
    }

    fn done(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    fn say(&mut self, heard: Heard) {
        self.out.push(Out::Say(heard));
    }

    fn word(&mut self, id: &str, is: &str, why: Option<&str>, aborted: bool) {
        self.say(Heard::Command { id: id.into(), is: is.into(), why: why.map(String::from), aborted });
    }

    fn notice(&mut self, level: &str, text: String) {
        self.say(Heard::Notice { level: level.into(), text });
    }

    fn ask(&mut self, want: Want, mut line: Value, now: Instant) {
        self.next += 1;
        let id = format!("etd-{}", self.next);
        line["id"] = json!(id);
        self.pending.insert(id, (want, now));
        self.out.push(Out::Pi(line));
    }

    fn asks(&self, is: impl Fn(&Want) -> bool) -> bool {
        self.pending.values().any(|(want, _)| is(want))
    }

    /// Reads all that Pi has again, for `then`.
    fn look(&mut self, then: Then, now: Instant) {
        self.then = Some(then);
        self.ask(Want::State, json!({"type": "get_state"}), now);
        self.ask(Want::Models, json!({"type": "get_available_models"}), now);
        self.ask(Want::Levels, json!({"type": "get_available_thinking_levels"}), now);
        self.ask(Want::Forks, json!({"type": "get_fork_messages"}), now);
        self.ask(Want::Stats, json!({"type": "get_session_stats"}), now);
    }

    fn is_probe(want: &Want) -> bool {
        matches!(want, Want::State | Want::Models | Want::Levels | Want::Forks | Want::Stats)
    }

    /// All of `look` is there.
    fn looked(&mut self) {
        if self.asks(Self::is_probe) {
            return;
        }
        let Some(then) = self.then.take() else { return };
        if self.session_id.is_empty() {
            return self.out.push(Out::Lost);
        }
        match then {
            Then::Start => self.arrive(),
            Then::Command(id) => {
                self.about();
                self.word(&id, "done", None, false);
            }
            Then::Fork { id, source } => {
                self.source = Some(source);
                // Before the new generation: the command is of this one.
                self.word(&id, "done", None, false);
                self.arrive();
            }
        }
    }

    /// A conversation that the followers do not know yet.
    fn arrive(&mut self) {
        let mut can: Vec<String> = CAN.iter().map(|c| c.to_string()).collect();
        // Only what this Pi answered to.
        let more = [("set_model", self.models.is_some()), ("set_thinking", self.levels.is_some()), ("fork", self.forks.is_some())];
        can.extend(more.iter().filter(|(_, has)| *has).map(|(kind, _)| kind.to_string()));
        (self.used, self.reply.block, self.failed) = ((0, 0), None, None);
        self.tools.clear();
        let here = Here { session_id: self.session_id.clone(), file: self.file.clone(), source: self.source.clone(), can };
        self.out.push(Out::Here(here));
        self.about();
    }

    fn about(&mut self) {
        let (input, output) = self.used;
        self.say(Heard::About { model: self.model.clone(), context: self.context, window: self.window, input, output });
        let (thinking, levels) = (self.thinking.clone(), self.levels.clone().unwrap_or_default());
        self.say(Heard::Thinking { thinking, levels });
        if let Some(models) = self.models.clone() {
            self.say(Heard::Models { models });
        }
        if let Some(forks) = self.forks.clone() {
            self.say(Heard::Forks { forks });
        }
        self.say(Heard::Total { total: self.total.clone() });
    }

    /// Now and then: what Pi does not answer, and dialogs that are too late.
    pub fn tick(&mut self, now: Instant) -> Vec<Out> {
        // A command is not among them: Pi can still do it, however late.
        let quiet = |want: &Want| Self::is_probe(want) || matches!(want, Want::Entries { .. });
        let before = self.pending.len();
        self.pending.retain(|_, (want, since)| !quiet(want) || now.duration_since(*since) < PROBE);
        if self.pending.len() != before {
            self.follows = false;
            self.looked();
        }
        let late: Vec<String> = self.dialogs.iter().filter(|(_, d)| now >= d.until).map(|(id, _)| id.clone()).collect();
        for id in late {
            self.cancel(&id, "expired");
        }
        self.done()
    }

    fn cancel(&mut self, id: &str, how: &str) {
        self.dialogs.remove(id);
        self.out.push(Out::Pi(json!({"type": "extension_ui_response", "id": id, "cancelled": true})));
        self.say(Heard::Asked { id: id.into(), how: how.into() });
    }

    /// Lines that were too long to read.
    pub fn skipped(&mut self) -> Vec<Out> {
        self.follows = false;
        self.notice("warning", "Pi said something too long to follow live; the transcript has it".into());
        self.done()
    }

    /// A line of Pi.
    pub fn line(&mut self, line: &[u8], now: Instant) -> Vec<Out> {
        if self.read(line, now).is_err() && !std::mem::replace(&mut self.unread, true) {
            // Not the line, nor serde's words: they have the conversation.
            self.notice("warning", "Pi said something that this etd cannot read".into());
        }
        self.done()
    }

    fn read(&mut self, line: &[u8], now: Instant) -> serde_json::Result<()> {
        let head: Head = serde_json::from_slice(line)?;
        match head.kind.as_str() {
            "response" => {
                // An answer that nobody waits for, or to a line that is none.
                let Some((want, _)) = head.id.and_then(|id| self.pending.remove(&id)) else { return Ok(()) };
                self.answered(want, serde_json::from_slice(line)?, now);
            }
            // Many, so nothing else of it is read.
            "message_update" => {
                let Update { event } = serde_json::from_slice(line)?;
                if let ("text_delta", Some(delta)) = (event.kind.as_str(), event.delta.filter(|d| !d.is_empty())) {
                    let next = self.reply.block.is_some() && self.reply.block != event.block;
                    self.reply.block = Some(event.block.unwrap_or(0));
                    self.add(if next { format!("\n\n{delta}") } else { delta });
                }
            }
            "extension_ui_request" => self.dialog(&head.id.unwrap_or_default(), &serde_json::from_slice(line)?, now),
            // All messages of the run once more.
            "agent_end" => {}
            kind => self.event(kind, &serde_json::from_slice(line)?, now),
        }
        Ok(())
    }

    fn add(&mut self, add: String) {
        if self.reply.bytes < REPLY {
            self.reply.bytes += add.len();
            self.say(Heard::Text { id: self.reply.id, add });
        }
    }

    fn event(&mut self, kind: &str, event: &Value, now: Instant) {
        match kind {
            "agent_start" => {
                if !self.busy {
                    self.used = (0, 0);
                    self.tools.clear();
                }
                (self.busy, self.compacting, self.failed) = (true, false, None);
                self.say(Heard::Run { busy: true, aborted: false, failed: None });
            }
            // Not `agent_end`: Pi can go on after it.
            "agent_settled" => self.settled(event["aborted"] == true, now),
            "message_start" => self.message(&event["message"]),
            "message_end" if event["message"]["role"] == "assistant" => {
                let message = &event["message"];
                if self.reply.bytes == 0 {
                    let text = words(&message["content"]);
                    if !text.is_empty() {
                        self.add(text);
                    }
                }
                let used = |k: &str| message["usage"][k].as_u64().unwrap_or(0);
                self.used.0 += used("input") + used("cacheRead") + used("cacheWrite");
                self.used.1 += used("output");
                // The run goes on with another try, or this is how it ends.
                self.failed =
                    (message["stopReason"] == "error").then(|| string(&message["errorMessage"]).unwrap_or_else(|| "error".into()));
                self.say(Heard::TextEnd { id: self.reply.id });
            }
            "turn_end" => {
                self.stats(now);
                self.entries(now);
            }
            "tool_execution_start" => {
                let Some(id) = string(&event["toolCallId"]) else { return };
                let name = event["toolName"].as_str().unwrap_or("tool").to_string();
                self.tools.insert(id.clone(), (name, title(&event["args"]), 0));
                self.tool(&id, "running");
            }
            "tool_execution_update" | "tool_execution_end" => {
                let Some(id) = string(&event["toolCallId"]) else { return };
                let ends = kind == "tool_execution_end";
                let result = if ends { &event["result"] } else { &event["partialResult"] };
                let lines = words(&result["content"]).trim_end().lines().count() as u64;
                if let Some(tool) = self.tools.get_mut(&id) {
                    tool.2 = tool.2.max(lines);
                }
                self.tool(
                    &id,
                    if !ends {
                        "running"
                    } else if event["isError"] == true {
                        "failed"
                    } else {
                        "done"
                    },
                );
                if ends {
                    self.tools.remove(&id);
                }
            }
            "queue_update" => {
                let waits = |k: &str| event[k].as_array().is_some_and(|q| !q.is_empty());
                self.queued = waits("steering") || waits("followUp");
                self.say(Heard::Queue { pending: self.queued });
            }
            "thinking_level_changed" => {
                self.thinking = string(&event["level"]);
                let (thinking, levels) = (self.thinking.clone(), self.levels.clone().unwrap_or_default());
                self.say(Heard::Thinking { thinking, levels });
            }
            "compaction_start" => self.compacting = true,
            "compaction_end" => {
                self.compacting = false;
                if let Some(error) = event["errorMessage"].as_str() {
                    self.notice("warning", format!("Pi could not compact the conversation: {error}"));
                }
                if !self.busy {
                    self.stats(now);
                    self.entries(now);
                }
            }
            "auto_retry_start" => {
                let (n, of) = (event["attempt"].as_u64().unwrap_or(0), event["maxAttempts"].as_u64().unwrap_or(0));
                let error = event["errorMessage"].as_str().unwrap_or("error");
                self.notice("warning", format!("The provider failed; Pi asks the same model again ({n} of {of}): {error}"));
            }
            "extension_error" => {
                let error = event["error"].as_str().unwrap_or("error");
                self.notice("error", format!("An extension of Pi failed: {error}"));
            }
            _ => {}
        }
    }

    fn tool(&mut self, id: &str, state: &str) {
        if let Some((name, title, lines)) = self.tools.get(id).cloned() {
            self.say(Heard::Tool { id: id.into(), name, title, state: state.into(), lines });
        }
    }

    fn message(&mut self, message: &Value) {
        if message["role"] == "assistant" {
            self.reply = Reply { id: self.reply.id + 1, ..Default::default() };
        } else if message["role"] == "user" {
            let text = words(&message["content"]);
            let at = |is: &str| self.given.iter().position(|g| g.kind != "stop" && g.is == is && g.text == text);
            if let Some(at) = at("queued").or_else(|| at("sent")) {
                self.given[at].is = "started";
                let id = self.given[at].id.clone();
                self.word(&id, "started", None, false);
            }
        }
    }

    /// Pi has no more to do, and starts nothing by itself.
    fn settled(&mut self, aborted: bool, now: Instant) {
        (self.busy, self.compacting, self.aborted) = (false, false, aborted);
        self.runs += 1;
        let failed = self.failed.clone().filter(|_| !aborted);
        self.say(Heard::Run { busy: false, aborted, failed: failed.clone() });
        self.tools.clear();
        let (over, rest): (Vec<Given>, Vec<Given>) = std::mem::take(&mut self.given).into_iter().partition(|g| g.is == "started");
        self.given = rest;
        for given in over {
            self.word(&given.id, "done", failed.as_ref().map(|_| "failed"), aborted);
        }
        self.clear(true, now);
        self.stats(now);
        self.entries(now);
        if self.forks.is_some() && !self.asks(|w| matches!(w, Want::Forks)) {
            self.ask(Want::Forks, json!({"type": "get_fork_messages"}), now);
        }
    }

    /// Takes the devices' messages out of Pi's queue. When Pi has settled:
    /// one that came too late waits there for the next run, whatever that is.
    fn clear(&mut self, settled: bool, now: Instant) {
        let ids: Vec<String> = self.given.iter().filter(|g| g.is == "queued").map(|g| g.id.clone()).collect();
        if !settled || !ids.is_empty() {
            self.ask(Want::Clear { ids, settled }, json!({"type": "clear_queue"}), now);
        }
    }

    fn stats(&mut self, now: Instant) {
        if !self.asks(|w| matches!(w, Want::Stats)) {
            self.ask(Want::Stats, json!({"type": "get_session_stats"}), now);
        }
    }

    fn entries(&mut self, now: Instant) {
        if self.follows {
            let mut line = json!({"type": "get_entries"});
            if let Some(leaf) = &self.leaf {
                line["since"] = json!(leaf);
            }
            self.ask(Want::Entries { reply: self.reply.id }, line, now);
        }
    }

    fn answered(&mut self, want: Want, response: Response, now: Instant) {
        let Response { success: ok, data, error } = response;
        let error = error.unwrap_or_else(|| "error".into());
        match want {
            Want::State if ok => {
                (self.model, self.window) = (model_id(&data["model"]), data["model"]["contextWindow"].as_u64());
                self.thinking = string(&data["thinkingLevel"]);
                self.file = string(&data["sessionFile"]);
                self.compacting = data["isCompacting"] == true;
                self.session_id = string(&data["sessionId"]).unwrap_or_default();
            }
            Want::State => {}
            Want::Models => {
                let model = |m: &Value| {
                    let (id, provider) = (model_id(m)?, string(&m["provider"])?);
                    Some(Model {
                        name: string(&m["name"]).unwrap_or_else(|| id.clone()),
                        id,
                        provider,
                        window: m["contextWindow"].as_u64(),
                    })
                };
                let models = data["models"].as_array().filter(|_| ok);
                self.models = models.map(|all| all.iter().filter_map(model).take(MAX_MODELS).collect());
            }
            Want::Levels => {
                let levels = data["levels"].as_array().filter(|_| ok);
                self.levels = levels.map(|all| all.iter().filter_map(string).collect());
            }
            Want::Forks => {
                let point = |m: &Value| Some(ForkPoint { entry: string(&m["entryId"])?, text: text::cut(m["text"].as_str()?, 2000) });
                let all = data["messages"].as_array().filter(|_| ok);
                self.forks = all.map(|all| all[all.len().saturating_sub(MAX_FORKS)..].iter().filter_map(point).collect());
                if let (None, Some(forks)) = (&self.then, self.forks.clone()) {
                    self.say(Heard::Forks { forks });
                }
            }
            Want::Stats => {
                // Of the conversation before a fork: not this one's.
                if ok && (self.then.is_some() || data["sessionId"].as_str() == Some(&self.session_id)) {
                    let count = |k: &str| data["tokens"][k].as_u64();
                    self.total = count("input").map(|input| Total {
                        input,
                        output: count("output").unwrap_or(0),
                        cache_read: count("cacheRead").unwrap_or(0),
                        cache_write: count("cacheWrite").unwrap_or(0),
                    });
                    let context = &data["contextUsage"];
                    self.context = context["tokens"].as_u64();
                    self.window = context["contextWindow"].as_u64().or(self.window);
                    if self.then.is_none() {
                        let (input, output) = self.used;
                        self.say(Heard::About { model: self.model.clone(), context: self.context, window: self.window, input, output });
                        self.say(Heard::Total { total: self.total.clone() });
                    }
                }
            }
            Want::Entries { reply } => {
                let Some(entries) = data["entries"].as_array().filter(|_| ok) else {
                    self.follows = false;
                    return;
                };
                let said = |e: &&Value| e["message"]["role"] == "assistant" && !words(&e["message"]["content"]).is_empty();
                let entry = entries.iter().rev().find(said).and_then(|e| string(&e["id"]));
                if let Some(entry) = entry.filter(|_| reply == self.reply.id) {
                    self.say(Heard::Entry { id: reply, entry });
                }
                // In the file's order: `since` is a place in it. The branch
                // is where Pi says.
                self.leaf = string(&data["leafId"]);
                self.say(Heard::Leaf { leaf: self.leaf.clone() });
            }
            Want::Prompt(id) => {
                let Some(at) = self.given.iter().position(|g| g.id == id) else { return };
                if !ok {
                    self.given.remove(at);
                    self.word(&id, "refused", Some("error"), false);
                    self.notice("error", format!("Pi did not take the prompt: {error}"));
                } else if data["disposition"] == "handled" {
                    // No run comes of it, so nothing ends it later.
                    self.given.remove(at);
                    self.word(&id, "done", Some("handled"), false);
                } else if !self.busy && self.given[at].after < self.runs {
                    // Its run was over before this answer came.
                    self.given.remove(at);
                    let why = self.failed.as_ref().filter(|_| !self.aborted).map(|_| "failed");
                    self.word(&id, "done", why, self.aborted);
                } else if self.given[at].is == "sent" {
                    self.given[at].is = "started";
                    self.word(&id, "started", None, false);
                }
            }
            Want::Queue(id) => {
                let Some(at) = self.given.iter().position(|g| g.id == id) else { return };
                if !ok {
                    self.given.remove(at);
                    self.word(&id, "refused", Some("error"), false);
                    self.notice("error", format!("Pi did not take the message: {error}"));
                } else if data["disposition"] == "handled" {
                    self.given.remove(at);
                    self.word(&id, "done", Some("handled"), false);
                } else if self.given[at].is == "sent" {
                    self.given[at].is = "queued";
                    self.word(&id, "queued", None, false);
                    if !self.busy {
                        self.clear(true, now);
                    }
                }
            }
            Want::SetModel(id) | Want::SetThinking(id) => {
                if ok {
                    self.look(Then::Command(id), now);
                } else {
                    self.word(&id, "refused", Some("error"), false);
                    self.notice("error", format!("Pi did not change it: {error}"));
                }
            }
            Want::Fork { id, source } => {
                if !ok {
                    self.word(&id, "refused", Some("error"), false);
                    self.notice("error", format!("Pi did not fork: {error}"));
                } else if data["cancelled"] == true {
                    self.word(&id, "refused", Some("cancelled"), false);
                } else {
                    // Answers about the source are none about the fork.
                    self.pending.retain(|_, (want, _)| !Self::is_probe(want) && !matches!(want, Want::Entries { .. }));
                    self.session_id.clear();
                    self.look(Then::Fork { id, source }, now);
                }
            }
            // `agent_settled` came before it, when there was a run.
            Want::Abort => {
                if !self.busy {
                    let stops = self.given.extract_if(.., |g| g.kind == "stop").collect::<Vec<_>>();
                    for stop in stops {
                        self.word(&stop.id, "done", None, true);
                    }
                }
            }
            Want::Clear { ids, settled } => {
                let queue = |k: &str| data[k].as_array().into_iter().flatten().filter_map(string).collect::<Vec<_>>();
                let mut queues = [("steer", queue("steering")), ("follow_up", queue("followUp"))];
                for id in ids {
                    let Some(at) = self.given.iter().position(|g| g.id == id && g.is == "queued") else { continue };
                    let given = &self.given[at];
                    let same = queues.iter_mut().filter(|(kind, _)| *kind == given.kind);
                    let there = same.filter_map(|(_, q)| Some((q.iter().position(|t| *t == given.text)?, q))).next();
                    let is = match there {
                        Some((at, queue)) => {
                            queue.remove(at);
                            "dropped"
                        }
                        // An extension changed its text: nobody knows.
                        None if settled => "unknown",
                        None => continue,
                    };
                    self.given.remove(at);
                    self.word(&id, is, None, false);
                }
            }
        }
        self.looked();
    }

    /// What an extension of Pi asks or tells the person at it.
    fn dialog(&mut self, id: &str, asks: &Value, now: Instant) {
        let method = asks["method"].as_str().unwrap_or_default();
        let kind = match method {
            "select" => DialogKind::Select,
            "confirm" => DialogKind::Confirm,
            "input" | "editor" => DialogKind::Text,
            "notify" => {
                let level = asks["notifyType"].as_str().unwrap_or("info").to_string();
                return self.notice(&level, asks["message"].as_str().unwrap_or_default().into());
            }
            // Of a terminal alone, and nothing waits for them.
            "setStatus" | "setWidget" | "setTitle" | "set_editor_text" => return,
            _ => return self.cannot(id, method),
        };
        // The owner stopped it: what it asks on its way out has no answer, and
        // a run that waits for one would not end.
        if self.unasked > 0 && self.given.iter().any(|g| g.kind == "stop") {
            self.unasked -= 1;
            return self.out.push(Out::Pi(json!({"type": "extension_ui_response", "id": id, "cancelled": true})));
        }
        let options: Vec<String> = match kind {
            DialogKind::Confirm => vec!["Yes".into(), "No".into()],
            DialogKind::Select => asks["options"].as_array().into_iter().flatten().filter_map(|o| o.as_str().map(String::from)).collect(),
            DialogKind::Text => Vec::new(),
        };
        let prefill = string(&asks["prefill"]);
        // One that is shown with a part left out would come back without it.
        let whole = prefill.as_ref().is_none_or(|text| text.len() <= PREFILL && secrets::redact(text) == *text);
        let fits = kind == DialogKind::Text || (!options.is_empty() && options.len() <= MAX_CHOICES);
        if id.is_empty() || id.len() > et_proto::live::MAX_ID || !fits || !whole || self.dialogs.len() >= MAX_QUESTIONS {
            return self.cannot(id, method);
        }
        // Pi ends it by its own clock and does not say so: etd is a little
        // earlier, so that an answer that etd took is one that Pi took.
        let wait = asks["timeout"].as_u64().filter(|ms| *ms > 0).map(|ms| Duration::from_millis(ms - (ms / 10).min(500)));
        let wait = wait.unwrap_or(DIALOG).min(DIALOG);
        let input = (kind == DialogKind::Text).then(|| Input {
            placeholder: string(&asks["placeholder"]).map(|p| text::cut(&secrets::redact(&p), 200)),
            prefill,
            lines: method == "editor",
        });
        self.dialogs.insert(id.into(), Dialog { options: options.clone(), kind, until: now + wait });
        self.say(Heard::Ask {
            id: id.into(),
            origin: "extension".into(),
            title: asks["title"].as_str().unwrap_or_default().into(),
            text: string(&asks["message"]),
            choices: options,
            input,
            expires_ms: wait.as_millis() as u64,
        });
    }

    /// Pi must not wait for an answer that nobody can give.
    fn cannot(&mut self, id: &str, method: &str) {
        self.out.push(Out::Pi(json!({"type": "extension_ui_response", "id": id, "cancelled": true})));
        self.notice("warning", format!("An extension of Pi asked something that cannot be shown here ({method}); it got no answer"));
    }

    /// What a device sends.
    pub fn told(&mut self, told: Told, now: Instant) -> Vec<Out> {
        match told {
            Told::Do { id, kind, text } => {
                if let Err(why) = self.act(&id, kind, &text, now) {
                    self.word(&id, "refused", Some(why), false);
                }
            }
            Told::Answer { id, question, choice } => {
                let value = |d: &Dialog| match d.kind {
                    DialogKind::Select => d.options.get(choice as usize).map(|o| ("value", json!(o))),
                    DialogKind::Confirm if choice < 2 => Some(("confirmed", json!(choice == 0))),
                    _ => None,
                };
                self.answer(&id, &question, now, value);
            }
            Told::AnswerText { id, question, text } => {
                self.answer(&id, &question, now, |d| (d.kind == DialogKind::Text).then(|| ("value", json!(text))));
            }
            Told::Dismiss { id, question } => {
                if self.dialogs.contains_key(&question) {
                    self.cancel(&question, "cancelled");
                    self.word(&id, "done", None, false);
                } else {
                    self.word(&id, "refused", Some("no_question"), false);
                }
            }
            Told::Welcome { .. } | Told::No { .. } => {}
        }
        self.done()
    }

    fn answer(&mut self, id: &str, question: &str, now: Instant, value: impl Fn(&Dialog) -> Option<(&'static str, Value)>) {
        let value = match self.dialogs.get(question) {
            None => Err("no_question"),
            Some(dialog) if now >= dialog.until => Err("expired"),
            Some(dialog) => value(dialog).ok_or("bad_choice"),
        };
        match value {
            Err(why) => self.word(id, "refused", Some(why), false),
            Ok((key, value)) => {
                self.dialogs.remove(question);
                let mut line = json!({"type": "extension_ui_response", "id": question});
                line[key] = value;
                self.out.push(Out::Pi(line));
                self.say(Heard::Asked { id: question.into(), how: "answered".into() });
                self.word(id, "done", None, false);
            }
        }
    }

    fn act(&mut self, id: &str, kind: &'static str, words: &str, now: Instant) -> Result<(), &'static str> {
        match kind {
            "close" => {
                self.word(id, "started", None, false);
                self.out.push(Out::Close);
                return Ok(());
            }
            "stop" => {
                self.unasked = 20;
                if !self.busy {
                    return Err("idle");
                }
                self.given.push(Given { id: id.into(), kind, text: String::new(), is: "started", after: self.runs });
                self.word(id, "started", None, false);
                // A tool that waits for an answer would hold up the stop, and
                // Pi goes on after it with what is in its queue.
                let open: Vec<String> = self.dialogs.keys().cloned().collect();
                for dialog in open {
                    self.cancel(&dialog, "cancelled");
                }
                self.clear(false, now);
                self.ask(Want::Abort, json!({"type": "abort"}), now);
                return Ok(());
            }
            _ => {}
        }
        let changes = |w: &Want| matches!(w, Want::SetModel(_) | Want::SetThinking(_) | Want::Fork { .. });
        if self.compacting {
            return Err("compacting");
        }
        if ["steer", "follow_up"].contains(&kind) {
            if !self.busy {
                return Err("idle");
            }
            let text = plain(words);
            self.ask(Want::Queue(id.into()), json!({"type": kind, "message": text}), now);
            self.given.push(Given { id: id.into(), kind, text, is: "sent", after: self.runs });
            return Ok(());
        }
        if self.busy || self.then.is_some() || self.asks(changes) || self.given.iter().any(|g| g.kind == "prompt") {
            return Err("busy");
        }
        match kind {
            "prompt" => {
                let text = plain(words);
                // No `streamingBehavior`: Pi refuses it if it works after all.
                self.ask(Want::Prompt(id.into()), json!({"type": "prompt", "message": text}), now);
                self.given.push(Given { id: id.into(), kind, text, is: "sent", after: self.runs });
            }
            "set_model" => {
                let known = self.models.iter().flatten().find(|m| m.id == words).ok_or("no_model")?;
                let model = known.id[known.provider.len() + 1..].to_string();
                let line = json!({"type": "set_model", "provider": known.provider, "modelId": model});
                self.ask(Want::SetModel(id.into()), line, now);
            }
            "set_thinking" => {
                if !self.levels.iter().flatten().any(|l| l == words) {
                    return Err("no_level");
                }
                self.ask(Want::SetThinking(id.into()), json!({"type": "set_thinking_level", "level": words}), now);
            }
            "fork" => {
                let entry = Some(words).filter(|e| !e.is_empty()).map(String::from);
                let line = match &entry {
                    Some(entry) => json!({"type": "fork", "entryId": entry}),
                    None => json!({"type": "clone"}),
                };
                let source = Source { session_id: self.session_id.clone(), entry, leaf: self.leaf.clone() };
                self.ask(Want::Fork { id: id.into(), source }, line, now);
            }
            _ => return Err("unsupported"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pi, as the test speaks for it.
    struct Pi {
        adapter: Adapter,
        now: Instant,
        /// Commands that wait for an answer: id and line.
        asked: Vec<Value>,
        said: Vec<Value>,
        here: Vec<Here>,
        lost: bool,
    }

    /// `Heard`, as far as a test looks at it.
    fn seen(heard: &Heard) -> Option<Value> {
        Some(match heard {
            Heard::Command { id, is, why, aborted } => json!([id, is, why, aborted]),
            Heard::Run { busy, aborted, failed } => json!(["run", busy, aborted, failed]),
            Heard::Text { id, add } => json!(["text", id, add]),
            Heard::Entry { id, entry } => json!(["entry", id, entry]),
            Heard::Asked { id, how } => json!(["asked", id, how]),
            Heard::Ask { id, choices, input, expires_ms, .. } => json!(["ask", id, choices, input, expires_ms]),
            Heard::Notice { level, text } => json!(["notice", level, text]),
            Heard::Tool { id, state, lines, .. } => json!(["tool", id, state, lines]),
            Heard::About { model, .. } => json!(["model", model]),
            _ => return None,
        })
    }

    impl Pi {
        fn new() -> Self {
            let now = Instant::now();
            let mut pi = Self { adapter: Adapter::default(), now, asked: Vec::new(), said: Vec::new(), here: Vec::new(), lost: false };
            let outs = pi.adapter.start(now);
            pi.take(outs);
            pi
        }

        /// One that has said what it has.
        fn ready() -> Self {
            let mut pi = Self::new();
            pi.settle();
            pi.said.clear();
            pi.adapter.at(Some("e0".into()));
            pi
        }

        fn take(&mut self, outs: Vec<Out>) {
            for out in outs {
                match out {
                    Out::Pi(line) => self.asked.push(line),
                    Out::Say(heard) => self.said.extend(seen(&heard)),
                    Out::Here(here) => self.here.push(here),
                    Out::Lost => self.lost = true,
                    Out::Close => self.said.push(json!("close")),
                }
            }
        }

        fn says(&mut self, line: Value) {
            let outs = self.adapter.line(line.to_string().as_bytes(), self.now);
            self.take(outs);
        }

        fn told(&mut self, id: &str, kind: &'static str, text: &str) {
            let outs = self.adapter.told(Told::Do { id: id.into(), kind, text: text.into() }, self.now);
            self.take(outs);
        }

        /// The line of the command `kind`, which has no answer yet.
        fn asked(&mut self, kind: &str) -> Value {
            let at = self.asked.iter().position(|l| l["type"] == kind).unwrap_or_else(|| panic!("no {kind} in {:?}", self.asked));
            self.asked.remove(at)
        }

        fn answers(&mut self, kind: &str, data: Value) {
            let id = self.asked(kind)["id"].clone();
            self.says(json!({"type": "response", "id": id, "command": kind, "success": true, "data": data}));
        }

        /// Answers what the adapter wants to know, the last question first.
        fn settle(&mut self) {
            self.settle_as("s1");
        }

        fn settle_as(&mut self, session: &str) {
            let model =
                |id: &str| json!({"provider": "p", "id": id, "name": id, "contextWindow": 100, "headers": {"x-api-key": "hunter2"}});
            let probes = ["get_session_stats", "get_fork_messages", "get_available_thinking_levels", "get_available_models", "get_state"];
            for kind in probes {
                if !self.asked.iter().any(|l| l["type"] == kind) {
                    continue;
                }
                let data = match kind {
                    "get_state" => json!({"model": model("m/1"), "thinkingLevel": "off", "sessionId": session, "sessionFile": "/s/f"}),
                    "get_available_models" => json!({"models": [model("m/1"), model("m2")]}),
                    "get_available_thinking_levels" => json!({"levels": ["off", "high"]}),
                    "get_fork_messages" => json!({"messages": [{"entryId": "e0", "text": "hi"}]}),
                    _ => {
                        json!({"sessionId": session, "tokens": {"input": 5, "output": 6}, "contextUsage": {"tokens": 7, "contextWindow": 100}})
                    }
                };
                self.answers(kind, data);
            }
        }

        fn said(&mut self) -> Vec<Value> {
            std::mem::take(&mut self.said)
        }

        fn begins(&mut self, text: &str) {
            self.says(json!({"type": "agent_start"}));
            self.says(json!({"type": "message_start", "message": {"role": "user", "content": [{"type": "text", "text": text}]}}));
        }

        fn ends(&mut self, aborted: bool) {
            self.says(json!({"type": "agent_settled", "aborted": aborted}));
        }
    }

    #[test]
    fn lines_end_at_lf_alone_and_have_a_limit() {
        let mut frames = Frames::default();
        let text = "{\"a\":\"ä\u{2028}漢\"}\r\n\n{\"b\":1}\nhalf";
        // One byte at a time: characters are cut in the middle.
        let lines: Vec<Vec<u8>> = text.as_bytes().iter().flat_map(|b| frames.feed(&[*b])).collect();
        assert_eq!(lines, ["{\"a\":\"ä\u{2028}漢\"}".as_bytes(), b"{\"b\":1}"]);
        assert_eq!(frames.feed(b"\n"), [b"half"]);
        let part = vec![b'x'; LONGEST / 2 + 1];
        assert!(frames.feed(&part).is_empty() && frames.feed(&part).is_empty());
        assert!(frames.buf.is_empty(), "it is not kept");
        assert_eq!((frames.feed(b"rest\nnext\n"), frames.skipped), (vec![b"next".to_vec()], 1));
    }

    #[test]
    fn it_begins_when_all_answers_are_there_in_any_order() {
        let mut pi = Pi::new();
        assert_eq!(pi.asked.len(), 5);
        pi.settle();
        assert_eq!(pi.here.len(), 1);
        let here = &pi.here[0];
        assert_eq!((here.session_id.as_str(), here.file.as_deref(), &here.source), ("s1", Some("/s/f"), &None));
        for kind in ["prompt", "set_model", "set_thinking", "fork", "close"] {
            assert!(here.can.iter().any(|c| c == kind), "{kind}");
        }
        assert!(!format!("{:?}", pi.adapter).contains("hunter2"), "nothing else of a model is kept");

        // What Pi does not answer to is not offered.
        let mut pi = Pi::new();
        pi.asked.retain(|l| l["type"] != "get_available_models" && l["type"] != "get_fork_messages");
        pi.settle();
        assert!(pi.here.is_empty());
        let outs = pi.adapter.tick(pi.now + PROBE);
        pi.take(outs);
        let can = &pi.here[0].can;
        assert!(can.iter().any(|c| c == "set_thinking") && !can.iter().any(|c| c == "set_model" || c == "fork"), "{can:?}");

        let mut pi = Pi::new();
        let outs = pi.adapter.tick(pi.now + PROBE);
        pi.take(outs);
        assert!(pi.lost && pi.here.is_empty(), "no word of its conversation");
    }

    #[test]
    fn a_prompt_is_text_and_done_only_when_pi_has_settled() {
        let mut pi = Pi::ready();
        pi.told("p", "prompt", "/quit now");
        let line = pi.asked("prompt");
        assert_eq!((&line["message"], &line["streamingBehavior"]), (&json!(" /quit now"), &Value::Null), "no command of Pi's");
        pi.told("p2", "prompt", "me too");
        assert_eq!(pi.said(), [json!(["p2", "refused", "busy", false])]);
        // Its events come before its answer.
        pi.begins(" /quit now");
        pi.says(json!({"type": "response", "id": line["id"], "command": "prompt", "success": true, "data": {"disposition": "started"}}));
        assert_eq!(pi.said(), [json!(["run", true, false, null]), json!(["p", "started", null, false])]);
        pi.says(json!({"type": "message_start", "message": {"role": "assistant"}}));
        for (block, event) in [(0, "thinking_delta"), (1, "text_delta"), (3, "text_delta")] {
            pi.says(json!({"type": "message_update", "assistantMessageEvent": {"type": event, "contentIndex": block, "delta": format!("d{block}")}}));
        }
        assert_eq!(pi.said(), [json!(["text", 1, "d1"]), json!(["text", 1, "\n\nd3"])], "no thinking");
        pi.says(json!({"type": "agent_end", "messages": []}));
        assert!(pi.said().is_empty(), "it can go on after that");
        pi.ends(false);
        assert_eq!(pi.said(), [json!(["run", false, false, null]), json!(["p", "done", null, false])]);
        // The reply's place in the transcript.
        assert_eq!(pi.asked.iter().find(|l| l["type"] == "get_entries").unwrap()["since"], "e0");
        let entry = |id: &str, role: &str| json!({"id": id, "type": "message", "message": {"role": role, "content": [{"type": "text", "text": "x"}]}});
        pi.answers("get_entries", json!({"entries": [entry("e1", "user"), entry("e2", "assistant")], "leafId": "e2"}));
        assert_eq!(pi.said(), [json!(["entry", 1, "e2"])]);
    }

    #[test]
    fn an_answer_after_the_run_ends_the_prompt_too() {
        let mut pi = Pi::ready();
        pi.told("p", "prompt", "hi");
        let id = pi.asked("prompt")["id"].clone();
        // An extension changed the text, so no message is known as its own.
        pi.begins("hi, changed");
        pi.ends(false);
        pi.said();
        pi.says(json!({"type": "response", "id": id, "command": "prompt", "success": true, "data": {"disposition": "started"}}));
        assert_eq!(pi.said(), [json!(["p", "done", null, false])]);
        pi.settle();
        pi.told("h", "prompt", "hi");
        pi.answers("prompt", json!({"disposition": "handled"}));
        assert_eq!(pi.said().last(), Some(&json!(["h", "done", "handled", false])), "no run comes of it");
        pi.told("n", "prompt", "hi");
        let id = pi.asked("prompt")["id"].clone();
        pi.says(json!({"type": "response", "id": id, "command": "prompt", "success": false, "error": "No API key"}));
        assert_eq!(pi.said()[0], json!(["n", "refused", "error", false]));
        assert!(pi.adapter.given.is_empty());
    }

    #[test]
    fn a_provider_that_fails_after_the_prompt_was_taken_is_no_success() {
        let mut pi = Pi::ready();
        pi.told("p", "prompt", "hi");
        pi.answers("prompt", json!({"disposition": "started"}));
        pi.begins("hi");
        let fails =
            json!({"type": "message_end", "message": {"role": "assistant", "stopReason": "error", "errorMessage": "529 overloaded"}});
        // Pi tries again by itself, and this time it works.
        pi.says(fails.clone());
        pi.says(json!({"type": "auto_retry_start", "attempt": 1, "maxAttempts": 3, "errorMessage": "529 overloaded"}));
        assert!(pi.said().iter().any(|s| s[0] == "notice" && s[2].as_str().unwrap().contains("1 of 3")));
        pi.says(json!({"type": "message_end", "message": {"role": "assistant", "stopReason": "stop"}}));
        pi.ends(false);
        assert_eq!(pi.said()[0], json!(["run", false, false, null]));
        pi.told("p2", "prompt", "hi");
        pi.answers("prompt", json!({"disposition": "started"}));
        pi.begins("hi");
        pi.says(fails);
        pi.said();
        pi.ends(false);
        assert_eq!(pi.said(), [json!(["run", false, false, "529 overloaded"]), json!(["p2", "done", "failed", false])]);
        assert!(!pi.asked.iter().any(|l| l["type"] == "prompt" || l["type"] == "set_model"), "nothing is sent again, and no other model");
    }

    #[test]
    fn a_stop_empties_the_queue_first() {
        let mut pi = Pi::ready();
        pi.told("p", "prompt", "hi");
        pi.answers("prompt", json!({"disposition": "started"}));
        pi.begins("hi");
        for (id, kind, text) in [("s1", "steer", "same"), ("s2", "steer", "same"), ("f", "follow_up", "later")] {
            pi.told(id, kind, text);
        }
        // Answers in another order.
        let ids: Vec<Value> = ["steer", "steer", "follow_up"].map(|kind| pi.asked(kind)["id"].clone()).into();
        for id in ids.iter().rev() {
            pi.says(json!({"type": "response", "id": id, "success": true, "data": {"disposition": "queued"}}));
        }
        // The first steer is said, the rest waits.
        pi.says(json!({"type": "message_start", "message": {"role": "user", "content": "same"}}));
        pi.said();
        pi.says(json!({"type": "extension_ui_request", "id": "d", "method": "confirm", "title": "Sure?"}));
        pi.told("x", "stop", "");
        let order: Vec<&str> = pi.asked.iter().filter_map(|l| l["type"].as_str()).collect();
        assert_eq!(order, ["extension_ui_response", "clear_queue", "abort"]);
        pi.asked.remove(0);
        pi.said();
        // The next dialog of the same extension does not hold it up.
        pi.says(json!({"type": "extension_ui_request", "id": "d2", "method": "confirm", "title": "Really?"}));
        assert_eq!((pi.asked("extension_ui_response")["id"].clone(), pi.said().len()), (json!("d2"), 0));
        pi.answers("clear_queue", json!({"steering": ["same"], "followUp": ["later"]}));
        pi.ends(true);
        pi.answers("abort", Value::Null);
        let words: Vec<Value> = pi.said().into_iter().filter(|s| s.as_array().is_some_and(|a| a.len() == 4 && a[0] != "run")).collect();
        let mut dropped: Vec<&Value> = words.iter().filter(|w| w[1] == "dropped").map(|w| &w[0]).collect();
        dropped.sort_by_key(|v| v.to_string());
        assert_eq!(dropped, ["f", "s2"]);
        for id in ["p", "s1", "x"] {
            assert!(words.contains(&json!([id, "done", null, true])), "{id}: {words:?}");
        }
        assert!(pi.adapter.given.is_empty());
    }

    #[test]
    fn a_steer_that_comes_too_late_does_not_wait_for_the_next_run() {
        let mut pi = Pi::ready();
        pi.begins("hi");
        pi.told("s", "steer", "left");
        pi.ends(false);
        pi.answers("steer", json!({"disposition": "queued"}));
        pi.answers("clear_queue", json!({"steering": ["left"], "followUp": []}));
        assert_eq!(pi.said().last(), Some(&json!(["s", "dropped", null, false])));
        pi.told("s2", "steer", "x");
        assert_eq!(pi.said(), [json!(["s2", "refused", "idle", false])]);
    }

    #[test]
    fn a_model_changes_only_when_pi_says_so() {
        let mut pi = Pi::ready();
        pi.told("n", "set_model", "p/none");
        assert_eq!(pi.said(), [json!(["n", "refused", "no_model", false])]);
        pi.told("m", "set_model", "p/m/1");
        let line = pi.asked("set_model");
        assert_eq!((&line["provider"], &line["modelId"]), (&json!("p"), &json!("m/1")));
        pi.told("p", "prompt", "hi");
        assert_eq!(pi.said(), [json!(["p", "refused", "busy", false])], "not before it is settled");
        pi.says(json!({"type": "response", "id": line["id"], "success": false, "error": "No API key for p/m/1"}));
        assert_eq!(pi.said()[0], json!(["m", "refused", "error", false]));
        pi.told("m2", "set_model", "p/m/1");
        pi.answers("set_model", Value::Null);
        assert!(pi.said().is_empty());
        pi.settle();
        let said = pi.said();
        assert!(said.contains(&json!(["model", "p/m/1"])) && said.last() == Some(&json!(["m2", "done", null, false])), "{said:?}");
    }

    #[test]
    fn a_fork_is_another_conversation_with_its_source() {
        let mut pi = Pi::ready();
        pi.told("c", "fork", "e0");
        assert_eq!(pi.asked("fork")["entryId"], "e0");
        pi.asked.push(json!({"type": "fork", "id": format!("etd-{}", pi.adapter.next)}));
        pi.answers("fork", json!({"cancelled": true}));
        assert_eq!(pi.said(), [json!(["c", "refused", "cancelled", false])]);
        assert_eq!(pi.here.len(), 1, "still the same one");

        pi.told("f", "fork", "e0");
        pi.answers("fork", json!({"text": "hi", "cancelled": false}));
        pi.told("p", "prompt", "hi");
        assert_eq!(pi.said(), [json!(["p", "refused", "busy", false])]);
        pi.settle_as("s2");
        assert_eq!(pi.said()[0], json!(["f", "done", null, false]));
        let source = Source { session_id: "s1".into(), entry: Some("e0".into()), leaf: Some("e0".into()) };
        assert_eq!((pi.here[1].session_id.as_str(), pi.here[1].source.as_ref()), ("s2", Some(&source)));
        pi.adapter.at(None);
        pi.told("w", "fork", "");
        pi.asked("clone");
    }

    #[test]
    fn a_dialog_has_one_answer_or_none() {
        let mut pi = Pi::ready();
        let ask = |id: &str, method: &str, more: Value| {
            let mut line = json!({"type": "extension_ui_request", "id": id, "method": method, "title": "T"});
            line.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            line
        };
        pi.says(ask("s", "select", json!({"options": ["a", "b"], "timeout": 1000})));
        assert_eq!(pi.said(), [json!(["ask", "s", ["a", "b"], null, 900])], "a little before Pi's own time");
        let answer = |id: &str, q: &str, choice| Told::Answer { id: id.into(), question: q.into(), choice };
        let outs = pi.adapter.told(answer("1", "s", 1), pi.now);
        pi.take(outs);
        assert_eq!(pi.asked("extension_ui_response"), json!({"type": "extension_ui_response", "id": "s", "value": "b"}));
        let outs = pi.adapter.told(answer("2", "s", 0), pi.now);
        pi.take(outs);
        assert_eq!(pi.said().last(), Some(&json!(["2", "refused", "no_question", false])));

        pi.says(ask("c", "confirm", json!({"message": "really"})));
        let outs = pi.adapter.told(answer("3", "c", 0), pi.now);
        pi.take(outs);
        assert_eq!(pi.asked("extension_ui_response")["confirmed"], true);
        pi.says(ask("i", "input", json!({"placeholder": "name"})));
        let outs = pi.adapter.told(Told::AnswerText { id: "4".into(), question: "i".into(), text: "ä".into() }, pi.now);
        pi.take(outs);
        assert_eq!(pi.asked("extension_ui_response")["value"], "ä");
        pi.says(ask("e", "editor", json!({"prefill": "one\ntwo"})));
        assert_eq!(pi.said().last().unwrap()[3], json!({"placeholder": null, "prefill": "one\ntwo", "lines": true}));
        let outs = pi.adapter.told(Told::Dismiss { id: "5".into(), question: "e".into() }, pi.now);
        pi.take(outs);
        assert_eq!(pi.asked("extension_ui_response")["cancelled"], true);

        // Too late: Pi is told, and it is no yes.
        pi.says(ask("l", "confirm", json!({"timeout": 1000})));
        pi.said();
        let outs = pi.adapter.tick(pi.now + Duration::from_millis(900));
        pi.take(outs);
        assert_eq!(
            (pi.asked("extension_ui_response")["cancelled"].clone(), pi.said()),
            (json!(true), vec![json!(["asked", "l", "expired"])])
        );

        // What nobody can answer does not hold up Pi.
        let secret = "ghp_a1B2c3D4e5F6g7H8i9J0kLmNoPqRsTuVwXyZ";
        let many: Vec<String> = (0..=MAX_CHOICES).map(|n| n.to_string()).collect();
        for (method, more) in [("custom", json!({})), ("select", json!({"options": many})), ("editor", json!({"prefill": secret}))] {
            pi.says(ask("x", method, more));
            assert_eq!(pi.asked("extension_ui_response")["cancelled"], true, "{method}");
            assert_eq!(pi.said()[0][0], "notice");
        }
        pi.says(ask("t", "setTitle", json!({})));
        assert!(pi.asked.is_empty() && pi.said().is_empty());
    }

    #[test]
    fn nothing_but_these_lines_goes_to_pi() {
        let mut pi = Pi::ready();
        for kind in ["bash", "export_html", "switch_session", "set_auto_retry", "new_session", "compact"] {
            pi.told("x", kind, "rm -rf /");
            assert_eq!(pi.said(), [json!(["x", "refused", "unsupported", false])]);
        }
        assert!(pi.asked.is_empty());
        pi.says(json!({"type": "response", "command": "parse", "success": false, "error": "x"}));
        pi.says(json!({"type": "of_a_later_pi", "x": 1}));
        assert!(pi.said().is_empty());
        let outs = pi.adapter.line(b"not json", pi.now);
        pi.take(outs);
        assert_eq!(pi.said()[0][0], "notice");
    }
}
