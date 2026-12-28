//! The turns of a transcript: a prompt, and what the agent said and did until
//! the next one. The archive's "Send to session" and the app read them here,
//! so a turn has the same id and the same text in both.
//!
//! Lines come in their order, from the start of a transcript or from the
//! middle (its last bytes): what comes before the first prompt is then the
//! turn `LEADING`. Each line comes with its place, the byte of the archive's
//! copy where it starts. Read from there or from farther back, a line gives
//! the same ids.
use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::event::{telling, Event, Kind, Outcome, Part, Reading, Said};
use crate::pi::{Added, Tree};
use crate::{Agent, Usage};

/// The id of the turn whose prompt is before the first line.
pub const LEADING: &str = "leading";

/// A prompt, and what came after it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Turn {
    /// The prompt's entry: "Send to session" and the signals name the turn by
    /// it. `LEADING`: the prompt is not in these lines.
    pub id: String,
    /// The entry that the prompt goes on from (`Event::parent`).
    pub parent: Option<String>,
    /// Empty in `LEADING` only.
    pub prompt: String,
    /// Not the owner's prompt: a background task's note.
    pub note: bool,
    /// RFC 3339: the prompt's.
    pub time: Option<String>,
    /// In their order.
    pub parts: Vec<TurnPart>,
    /// The agent finished it, or was stopped; in `LEADING`, only if these lines
    /// say so.
    pub ended: bool,
    /// The model of its last reply, and the tokens that went into that.
    pub usage: Usage,
}

/// One thing in a turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnPart {
    /// No other part has it. A tool's: its call's id. Else `entry`, unless a
    /// part before has that already.
    pub id: String,
    /// The transcript's name of the line (`Event::id`), as a question
    /// (`Ask::id`) and a signal name it; empty when the line has none.
    pub entry: String,
    /// RFC 3339.
    pub time: Option<String>,
    pub content: Content,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    /// The agent's words.
    Text(String),
    /// `summary`: what the call does, on one line. `result`: how it went and
    /// what it gave; None: it runs, or its result is not in these lines.
    Tool { name: String, summary: String, result: Option<(Outcome, String)> },
    /// The owner stopped the agent.
    Interrupted,
    /// The conversation goes on from a summary of it: `auto` or `manual`,
    /// where the agent says so.
    Compacted(Option<String>),
    /// Lines are missing here: they were not recorded (`etd-gap`).
    Gap,
}

/// Reads turns from lines, a part of them at a time.
#[derive(Debug)]
pub struct Turns {
    agent: Agent,
    /// Without what the tools gave.
    no_output: bool,
    reading: Reading,
    turns: Vec<Turn>,
    /// How many turns `take_finished` gave away: `turns` begins after them.
    taken: usize,
    /// The first turn that changed since `changed`.
    changed: usize,
    /// Prompts, by their entry: the turn's number.
    prompts: HashMap<String, usize>,
    /// Gemini CLI's messages, by their entry: the turn's number.
    messages: HashMap<String, usize>,
    /// Tool calls, by the agent's id: the turn's number, and the part's id.
    calls: HashMap<String, (usize, String)>,
    /// The ids of all turns and of all parts.
    turn_ids: HashSet<String>,
    part_ids: HashSet<String>,
    /// The model that replies now.
    model: Option<String>,
    /// Pi's entries, all branches: the turns are those of the selected one.
    tree: Option<Tree>,
}

impl Turns {
    pub fn new(agent: Agent) -> Self {
        Self {
            agent,
            no_output: false,
            reading: Reading::default(),
            turns: Vec::new(),
            taken: 0,
            changed: 0,
            prompts: HashMap::new(),
            messages: HashMap::new(),
            calls: HashMap::new(),
            turn_ids: HashSet::new(),
            part_ids: HashSet::new(),
            model: None,
            tree: (agent == Agent::Pi).then(Tree::default),
        }
    }

    /// Leaves out what the tools gave: most of a transcript's bytes.
    pub fn without_output(mut self) -> Self {
        self.no_output = true;
        self
    }

    /// Takes in whole lines, the first of them from the byte `at`.
    pub fn read(&mut self, mut at: u64, jsonl: &[u8]) {
        for line in jsonl.split_inclusive(|&b| b == b'\n') {
            self.line(at, line.strip_suffix(b"\n").unwrap_or(line));
            at += line.len() as u64;
        }
    }

    /// Takes in one line, which starts at the byte `at`.
    pub fn line(&mut self, at: u64, line: &[u8]) {
        if let Some(tree) = &mut self.tree {
            match tree.add(at, line) {
                Added::Read => {}
                Added::Branch => return self.rebuild(),
                Added::Skip => return,
            }
        }
        self.take(at, line);
    }

    /// Selects the entry that Pi is at now (its extension says so, etd's
    /// `AgentProcess::leaf`): the turns are its branch from then on, also
    /// after `/tree` with no new prompt. Returns whether it is in the lines
    /// read; if not, read from farther back. Other agents have no branches.
    pub fn select(&mut self, leaf: &str) -> bool {
        let Some(tree) = &mut self.tree else { return false };
        let (known, changed) = tree.select(leaf);
        if changed {
            self.rebuild();
        }
        known
    }

    /// Whether Pi's entry `id` is in the lines read.
    pub fn has(&self, id: &str) -> bool {
        self.tree.as_ref().is_some_and(|tree| tree.has(id))
    }

    /// Reads the selected branch again: the turns of another one go, and
    /// those that both have stay as they were (`changed`).
    fn rebuild(&mut self) {
        let Some(tree) = self.tree.take() else { return };
        let before = std::mem::take(&mut self.turns);
        let changed = self.changed;
        *self = Self { no_output: self.no_output, tree: None, ..Self::new(self.agent) };
        for (at, line) in tree.branch() {
            self.take(at, line);
        }
        self.tree = Some(tree);
        let same = before.iter().zip(&self.turns).take_while(|(old, new)| old == new).count();
        self.changed = changed.min(same);
    }

    fn take(&mut self, at: u64, line: &[u8]) {
        if self.agent == Agent::Gemini {
            // All that a message says, each time it is written.
            self.reading = Reading::default();
        }
        let usage = Usage::of(self.agent, &String::from_utf8_lossy(line)).unwrap_or_default();
        // Codex says it once, before the turn; the others in each reply.
        self.model = usage.model.or(self.model.take().filter(|_| self.agent == Agent::Codex));
        for event in self.reading.line(self.agent, line) {
            if !event.aside() {
                self.event(at, event);
            }
        }
        if usage.context.is_some() && !self.turns.is_empty() {
            let last = self.last();
            self.change(last).expect("the last turn").usage.context = usage.context;
        }
    }

    /// The turns, the oldest first.
    pub fn all(&self) -> &[Turn] {
        &self.turns
    }

    /// The first turn in `all` that is new or not the same since the last
    /// ask; as many as there are: none is.
    pub fn changed(&mut self) -> usize {
        let end = self.taken + self.turns.len();
        std::mem::replace(&mut self.changed, end).clamp(self.taken, end) - self.taken
    }

    /// Gives away the turns that have one after them. Of Pi, none: a later
    /// line can select another branch.
    pub fn take_finished(&mut self) -> std::vec::Drain<'_, Turn> {
        let finished = if self.tree.is_some() { 0 } else { self.turns.len().saturating_sub(1) };
        self.taken += finished;
        self.turns.drain(..finished)
    }

    /// The turns that are still here.
    pub fn into_all(self) -> Vec<Turn> {
        self.turns
    }

    /// The number of the last turn; there is one.
    fn last(&self) -> usize {
        self.taken + self.turns.len() - 1
    }

    fn touch(&mut self, number: usize) {
        self.changed = self.changed.min(number);
    }

    /// The turn `number`, to change it; None: it was given away.
    fn change(&mut self, number: usize) -> Option<&mut Turn> {
        self.touch(number);
        self.turns.get_mut(number.checked_sub(self.taken)?)
    }

    fn event(&mut self, at: u64, event: Event) {
        match event.kind {
            Kind::Gap => self.put(at, &event, Content::Gap),
            Kind::Compacted => self.put(at, &event, Content::Compacted(Some(event.text()).filter(|trigger| !trigger.is_empty()))),
            Kind::End => self.end(true),
            Kind::Assistant => self.reply(at, event),
            Kind::User => self.user(at, event),
        }
    }

    fn end(&mut self, ended: bool) {
        if self.turns.last().is_some_and(|turn| turn.ended != ended) {
            let last = self.last();
            self.change(last).expect("the last turn").ended = ended;
        }
    }

    fn user(&mut self, at: u64, event: Event) {
        let text = event.text();
        for part in &event.parts {
            if let Part::Result { id, outcome, text } = part {
                self.result(id, *outcome, text);
            }
        }
        if event.said == Said::Interrupt {
            self.put(at, &event, Content::Interrupted);
        }
        if text.is_empty() {
            // A result changes nothing: its call said that the agent goes on.
            // Else the owner sent something that is no text, an image.
            if event.parts.is_empty() {
                self.end(false);
            }
            return;
        }
        if !event.starts_turn() {
            // After a slash command or a stop the agent does not go on.
            return self.end(true);
        }
        if let Some(&number) = self.prompts.get(&event.id).filter(|_| self.agent == Agent::Gemini) {
            if let Some(turn) = self.change(number) {
                turn.prompt = text;
            }
            return;
        }
        let id = own(&mut self.turn_ids, &event.id, at);
        let turn = Turn { id, parent: event.parent, prompt: text, note: event.said == Said::Note, time: event.time, ..Default::default() };
        self.turns.push(turn);
        let number = self.last();
        self.touch(number);
        self.prompts.insert(event.id, number);
    }

    /// What the agent says and calls in one message.
    fn reply(&mut self, at: u64, event: Event) {
        // Written again: what it says now goes where it was.
        let before = self.messages.get(&event.id).copied().filter(|_| self.agent == Agent::Gemini);
        let mut place = None;
        // Nothing came after it: it says whether the agent goes on.
        let mut newest = true;
        if let Some(number) = before {
            let Some(turn) = self.change(number) else { return };
            place = turn.parts.iter().position(|part| part.entry == event.id);
            let (old, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut turn.parts).into_iter().partition(|part| part.entry == event.id);
            newest = place.is_none_or(|place| place == kept.len());
            turn.parts = kept;
            for part in old {
                self.part_ids.remove(&part.id);
            }
        }
        let mut contents: Vec<(Option<String>, Content)> = Vec::new();
        for part in event.parts {
            match (part, contents.last_mut()) {
                (Part::Text(text), Some((None, Content::Text(before)))) => {
                    before.push_str("\n\n");
                    before.push_str(&text);
                }
                (Part::Text(text), _) => contents.push((None, Content::Text(text))),
                (Part::Call { id, name, input }, _) => {
                    contents.push((Some(id), Content::Tool { name, summary: summary(&input), result: None }));
                }
                (Part::Result { .. }, _) => {}
            }
        }
        if !contents.is_empty() {
            self.start(at);
            let number = before.unwrap_or(self.last());
            let mut parts = Vec::with_capacity(contents.len());
            for (call, content) in contents {
                let id = own(&mut self.part_ids, call.as_deref().unwrap_or(&event.id), at);
                if let Some(call) = call {
                    self.calls.insert(call, (number, id.clone()));
                }
                parts.push(TurnPart { id, entry: event.id.clone(), time: event.time.clone(), content });
            }
            let model = self.model.clone();
            if let Some(turn) = self.change(number) {
                let place = place.unwrap_or(turn.parts.len());
                turn.parts.splice(place..place, parts);
                turn.usage.model = model.or(turn.usage.model.take());
            }
            if self.agent == Agent::Gemini && !event.id.is_empty() {
                self.messages.insert(event.id, number);
            }
        }
        if newest && before.is_none_or(|number| number == self.last()) {
            self.end(event.ended);
        }
    }

    /// Adds a part of one line to the last turn.
    fn put(&mut self, at: u64, event: &Event, content: Content) {
        self.start(at);
        let part = TurnPart { id: own(&mut self.part_ids, &event.id, at), entry: event.id.clone(), time: event.time.clone(), content };
        let last = self.last();
        self.change(last).expect("the last turn").parts.push(part);
    }

    /// There is a turn now for what comes at `at`.
    fn start(&mut self, at: u64) {
        if self.turns.is_empty() {
            self.turns.push(Turn { id: own(&mut self.turn_ids, LEADING, at), ..Default::default() });
            self.touch(self.last());
        }
    }

    /// The result of a call: often a line after the next prompt.
    fn result(&mut self, call: &str, outcome: Outcome, output: &str) {
        let output = if self.no_output { String::new() } else { output.into() };
        // The call is before these lines.
        let Some((number, id)) = self.calls.get(call).cloned() else { return };
        let part = self.change(number).and_then(|turn| turn.parts.iter_mut().rfind(|part| part.id == id));
        if let Some(TurnPart { content: Content::Tool { result, .. }, .. }) = part {
            *result = Some((outcome, output));
        }
    }
}

/// `id`, if nothing has it yet. Else with the line's place after it: Codex
/// names most lines by their time, and can write two in one millisecond.
/// `@<place>` for a line without an id.
fn own(used: &mut HashSet<String>, id: &str, at: u64) -> String {
    let mut own = if id.is_empty() { format!("@{at}") } else { id.to_string() };
    let mut more = 1;
    while !used.insert(own.clone()) {
        own = if more == 1 { format!("{id}@{at}") } else { format!("{id}@{at}.{more}") };
        more += 1;
    }
    own
}

/// Longest `summary`.
const SUMMARY: usize = 160;

/// A tool's input on one line: the field that says what it does, else its
/// first text.
pub fn summary(input: &Value) -> String {
    const FIELDS: [&str; 9] = ["command", "file_path", "path", "pattern", "url", "query", "description", "prompt", "skill"];
    let Value::Object(fields) = input else { return String::new() };
    let what = if FIELDS.iter().any(|field| fields.get(*field).is_some_and(Value::is_string)) {
        telling(input, &FIELDS)
    } else {
        let mut names: Vec<&String> = fields.keys().collect();
        names.sort_unstable();
        names.into_iter().find_map(|name| fields[name].as_str()).unwrap_or_default()
    };
    let ends = |c: char| matches!(c, '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}');
    let line = what.split(ends).find(|line| !line.is_empty()).unwrap_or_default().trim();
    if line.chars().count() <= SUMMARY {
        return line.into();
    }
    line.chars().take(SUMMARY - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const ALL: [(Agent, &str); 6] = [
        (Agent::Claude, include_str!("../../et-link/tests/fixtures/transcripts/claude.jsonl")),
        (Agent::Codex, include_str!("../../et-link/tests/fixtures/transcripts/codex.jsonl")),
        (Agent::Gemini, include_str!("../../et-link/tests/fixtures/transcripts/gemini.jsonl")),
        (Agent::Grok, include_str!("../../et-link/tests/fixtures/transcripts/grok.jsonl")),
        (Agent::Antigravity, include_str!("../../et-link/tests/fixtures/transcripts/antigravity.jsonl")),
        (Agent::Pi, include_str!("../../et-link/tests/fixtures/transcripts/pi.jsonl")),
    ];

    fn turns(agent: Agent, at: u64, jsonl: &str) -> Vec<Turn> {
        let mut turns = Turns::new(agent);
        turns.read(at, jsonl.as_bytes());
        turns.into_all()
    }

    fn lines(lines: &[Value]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn user(id: &str, text: &str) -> Value {
        json!({"type": "user", "uuid": id, "message": {"content": text}})
    }

    fn agent(id: &str, block: Value) -> Value {
        json!({"type": "assistant", "uuid": id, "message": {"content": [block]}})
    }

    fn text(text: &str) -> Value {
        json!({"type": "text", "text": text})
    }

    /// What is shown of a turn, one line for each part.
    fn shown(turn: &Turn) -> Vec<String> {
        let part = |part: &TurnPart| match &part.content {
            Content::Text(text) => format!("{}: {text}", part.id),
            Content::Tool { summary, result, .. } => format!("{}: ({summary}) {:?}", part.id, result.as_ref().map(|r| r.0)),
            other => format!("{}: {other:?}", part.id),
        };
        turn.parts.iter().map(part).collect()
    }

    /// From each line on: the turns after the first prompt are the same, and
    /// the first is the end of the one it belongs to.
    #[test]
    fn the_end_of_a_transcript_has_the_same_turns() {
        for (agent, lines) in ALL {
            let all = turns(agent, 0, lines);
            for (cut, _) in lines.match_indices('\n') {
                let mut tail = turns(agent, cut as u64 + 1, &lines[cut + 1..]);
                if tail.first().is_some_and(|turn| turn.id == LEADING) {
                    let part = tail.remove(0);
                    let whole = all.iter().rev().nth(tail.len()).unwrap();
                    // Its end can be before these lines, with only a stop or a
                    // compaction after it.
                    let replied = part.parts.iter().any(|part| matches!(part.content, Content::Text(_) | Content::Tool { .. }));
                    assert!(part.prompt.is_empty() && (part.ended == whole.ended || !replied && whole.ended), "{agent:?} at {cut}");
                    assert!(shown(whole).ends_with(&shown(&part)), "{agent:?} at {cut}: {:?} {:?}", shown(whole), shown(&part));
                }
                assert_eq!(tail, all[all.len() - tail.len()..], "{agent:?} at {cut}");
            }
        }
    }

    #[test]
    fn a_turn_that_ended_stays_so() {
        let mut end = agent("a1", text("Done."));
        end["message"]["stop_reason"] = "end_turn".into();
        let tool = |id: &str| agent(id, json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}));
        let result = json!({"type": "user", "uuid": "r1", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1"}]}});
        let ended = |more: &[Value]| {
            let all = turns(Agent::Claude, 0, &lines(&[&[user("p1", "a"), end.clone()], more].concat()));
            all.iter().map(|turn| turn.ended).collect::<Vec<_>>()
        };
        assert_eq!(ended(&[]), [true]);
        assert_eq!(ended(&[user("p2", "b")]), [true, false]);
        assert_eq!(ended(&[tool("a2")]), [false]);
        assert_eq!(ended(&[tool("a2"), result.clone()]), [false]);
        let stop = user("i1", "[Request interrupted by user]");
        assert_eq!(ended(&[tool("a2"), result.clone(), stop.clone()]), [true]);
        assert_eq!(ended(&[tool("a2"), stop, result]), [true]);
        assert_eq!(ended(&[json!({"type": "user", "message": {"content": [{"type": "image"}]}})]), [false]);
        assert_eq!(ended(&[json!({"type": "system", "subtype": "compact_boundary"})]), [true]);
    }

    /// The owner writes while a tool runs: its result comes a turn later.
    #[test]
    fn a_result_finds_its_call_in_the_turn_before() {
        let mut turns = Turns::new(Agent::Claude);
        let queued = json!({"type": "queued_command", "prompt": "also b", "humanTurn": true});
        let jsonl = lines(&[
            user("p1", "a"),
            agent("a1", json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}})),
            json!({"type": "attachment", "uuid": "q1", "parentUuid": "a1", "attachment": queued}),
        ]);
        turns.read(0, jsonl.as_bytes());
        assert_eq!((turns.changed(), turns.changed()), (0, 2));
        let result = json!({"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "no"});
        turns.line(jsonl.len() as u64, json!({"type": "user", "uuid": "r1", "message": {"content": [result]}}).to_string().as_bytes());
        assert_eq!(turns.changed(), 0, "the first turn has something new");
        assert_eq!(shown(&turns.all()[0]), ["t1: (ls) Some(Failed)"]);
        assert_eq!((turns.all()[1].prompt.as_str(), turns.all()[1].parent.as_deref()), ("also b", Some("a1")));
        // One that was given away is not touched any more.
        assert_eq!(turns.take_finished().map(|turn| turn.id).collect::<Vec<_>>(), ["p1"]);
        turns.line(
            0,
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1"}]}}).to_string().as_bytes(),
        );
        turns.line(0, agent("a2", text("Yes.")).to_string().as_bytes());
        assert_eq!((turns.changed(), shown(&turns.all()[0])), (0, vec!["a2: Yes.".to_string()]));
    }

    #[test]
    fn a_message_written_again_is_there_once() {
        let message = |id: &str, text: &str, calls: &[(&str, &str)]| {
            let calls = calls.iter().map(|(id, status)| json!({"id": id, "name": "x", "args": {"command": id}, "status": status}));
            json!({"id": id, "type": "gemini", "content": text, "toolCalls": calls.collect::<Vec<_>>()})
        };
        let prompt = |id: &str, text: &str| json!({"id": id, "type": "user", "content": text});
        let jsonl = lines(&[
            prompt("p1", "a"),
            message("m1", "", &[("c1", "executing")]),
            message("m1", "Look", &[("c1", "success"), ("c2", "executing")]),
            message("m2", "Next.", &[]),
            // Not the last one any more: the turn stays over.
            message("m1", "Looks", &[("c1", "success"), ("c2", "executing")]),
            prompt("p2", "b"),
            // And a turn back.
            message("m1", "Looking.", &[("c1", "success"), ("c2", "error")]),
            prompt("p2", "b, please"),
            message("m3", "Yes.", &[]),
        ]);
        let all = turns(Agent::Gemini, 0, &jsonl);
        assert_eq!(all.iter().map(|turn| turn.prompt.as_str()).collect::<Vec<_>>(), ["a", "b, please"]);
        assert_eq!(shown(&all[0]), ["m1: Looking.", "c1: (c1) Some(Done)", "c2: (c2) Some(Failed)", "m2: Next."]);
        assert!(all[0].ended);
        assert_eq!(shown(&all[1]), ["m3: Yes."]);
    }

    /// Codex names most lines by their time.
    #[test]
    fn each_part_has_an_id_of_its_own() {
        let said = |text: &str| {
            let payload = json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]});
            json!({"timestamp": "T", "type": "response_item", "payload": payload})
        };
        let jsonl = lines(&[said("a"), said("b"), json!({"type": "etd-gap", "skipped": 9})]);
        let seconds = said("a").to_string().len() + 1;
        let gap = jsonl.len() - 31;
        let part = |id: &str, entry: &str| (id.to_string(), entry.to_string());
        let ids = |at: u64, jsonl: &str| -> Vec<(String, String)> {
            turns(Agent::Codex, at, jsonl)[0].parts.iter().map(|part| (part.id.clone(), part.entry.clone())).collect()
        };
        let all = ids(0, &jsonl);
        assert_eq!(all, [part("T", "T"), part(&format!("T@{seconds}"), "T"), part(&format!("@{gap}"), "")]);
        // The place is the byte in the archive, wherever the reading starts.
        assert_eq!(ids(gap as u64, &jsonl[gap..]), all[2..]);
        // A message with a tool between two texts.
        let blocks = [text("a"), text("b"), json!({"type": "tool_use", "id": "t1", "name": "x"}), text("c")];
        let all = turns(Agent::Claude, 5, &lines(&[json!({"type": "assistant", "uuid": "a1", "message": {"content": blocks}})]));
        assert_eq!(shown(&all[0]), ["a1: a\n\nb", "t1: () None", "a1@5: c"]);
    }

    #[test]
    fn what_a_call_does_on_one_line() {
        assert_eq!(summary(&json!({"description": "Build", "command": "\n make \nls"})), "make");
        assert_eq!(summary(&json!({"b": "two", "a": 1, "c": "three"})), "two");
        assert_eq!(summary(&json!({"a": 1})) + &summary(&json!(null)) + &summary(&json!("x")), "");
        assert_eq!(summary(&json!({"path": "ä".repeat(160)})), "ä".repeat(160));
        assert_eq!(summary(&json!({"path": "ä".repeat(161)})), "ä".repeat(159) + "…");
    }

    #[test]
    fn the_model_and_the_context_of_the_last_reply() {
        let reply = |model: &str, input: u64| json!({"type": "assistant", "message": {"model": model, "content": [text("x")], "usage": {"input_tokens": input, "cache_read_input_tokens": 9}}});
        let mut subagent = reply("small", 1);
        subagent["isSidechain"] = true.into();
        let claude = lines(&[user("p1", "a"), reply("big", 1), user("p2", "b"), reply("big", 2), reply("<synthetic>", 0), subagent]);
        let event = |payload: Value| json!({"timestamp": "T", "type": "event_msg", "payload": payload});
        let codex = lines(&[
            json!({"type": "turn_context", "payload": {"model": "gpt"}}),
            event(json!({"type": "user_message", "message": "a"})),
            json!({"timestamp": "U", "type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [text("x")]}}),
            event(json!({"type": "token_count", "info": {"last_token_usage": {"input_tokens": 7}}})),
            event(json!({"type": "token_count", "info": null})),
        ]);
        for (agent, lines, model, context) in [(Agent::Claude, claude, "big", 11), (Agent::Codex, codex, "gpt", 7)] {
            let last = Usage { model: Some(model.into()), context: Some(context) };
            assert_eq!(turns(agent, 0, &lines).last().unwrap().usage, last);
            // As a running process has it.
            assert_eq!(Usage::last(agent.id(), lines.as_bytes()), last);
        }
    }
}
