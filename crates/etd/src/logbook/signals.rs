//! Friction signals (et-ios docs/PLAN-logbook-v2.md §4.3, package A2): the
//! places in each transcript where the owner interrupted, denied a tool or
//! corrected the agent, and where tools failed. Found with no model.
//!
//! Each signal names its turn as the app has it (et-transcript: the `uuid` of
//! the last owner prompt before it, `leading` before the first), so the app
//! can jump to it. Each transcript is read once:
//! `signals.json` keeps how far it is read, the scan's state, and what was
//! found.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use et_proto::time::parse_time;
use et_proto::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use super::jsonl::{self, Event, Kind, Outcome, Part, Reading, Said, LEADING};
use super::store::{Entry, Store};
use super::{on_an_archive, page};
use crate::config::{self, Paths};
use crate::server::State;
use crate::text::cut;

/// Longest excerpt.
const EXCERPT: usize = 300;
/// Failures of one tool call in a row that make a `repeat-error`.
const REPEATS: u32 = 3;
/// Goes up when `Scan` reads the same lines in another way: each transcript
/// is then read again (1: Board #265; 2: `Event::queued`; 3: Pi's branches).
const READS: u32 = 3;
/// How much of a Pi session's end is read for the branch that a line goes
/// on from.
const BRANCH: u64 = 16 << 20;

/// One signal (B's JSON in PLAN-logbook-v2 §8, B5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    /// `interrupt`, `denied`, `tool-error`, `repeat-error`, `correction`,
    /// `compact` or `asked-needlessly`.
    pub kind: String,
    /// `machine/session id`.
    pub key: String,
    /// The `uuid` of the prompt that starts the turn, or `leading`.
    pub turn: String,
    /// The `uuid` of the line with the signal.
    pub uuid: String,
    /// Unix seconds (0: the line had no time).
    pub time: u64,
    pub excerpt: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Signals {
    pub signals: Vec<Signal>,
}

/// One transcript's scan, as far as it is read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Scan {
    /// Read up to here in the archive's copy.
    offset: u64,
    /// The turn the next line belongs to (empty: `leading`).
    turn: String,
    /// The agent wrote text in this turn.
    replied: bool,
    /// The last line of the agent's last text in this turn.
    last_line: Option<String>,
    /// Tool calls with no result yet: id → (name, input in one line).
    pending: BTreeMap<String, (String, String)>,
    /// The last failed call and how many times in a row it failed.
    streak: Option<(String, String, u32)>,
    found: Vec<Signal>,
    #[serde(default)]
    reading: Reading,
    /// `READS` when these lines were read.
    #[serde(default)]
    reads: u32,
    /// Pi: the entry of the last line read. None at the start, and after
    /// lines that are missing.
    #[serde(default)]
    entry: Option<String>,
}

fn cache_path(logbook: &Path) -> PathBuf {
    logbook.join("signals.json")
}

/// A tool input in one line: the field that says what it does (as the
/// app's `Transcript.summary`).
fn tool_summary(input: &Value) -> String {
    let what = jsonl::telling(input, &["command", "file_path", "path", "pattern", "url", "query", "description", "prompt", "skill"]);
    cut(what.lines().next().unwrap_or_default(), 200)
}

/// An owner prompt that pushes back on what the agent did.
fn is_correction(prompt: &str) -> bool {
    let p = prompt.trim().to_lowercase().replace('’', "'");
    [
        "no",
        "nope",
        "don't",
        "dont",
        "do not",
        "stop",
        "wrong",
        "that's wrong",
        "thats wrong",
        "that's not",
        "thats not",
        "not what",
        "i said",
        "again",
        "you didn't",
        "you did not",
        "why did you",
    ]
    .iter()
    .any(|start| p.strip_prefix(start).is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric())))
}

/// An owner prompt that only says "go on".
fn is_go_ahead(prompt: &str) -> bool {
    let p = prompt.trim().to_lowercase();
    let p = p.trim_end_matches(['.', '!', ' ']);
    [
        "y",
        "yes",
        "yep",
        "yeah",
        "yes please",
        "ok",
        "okay",
        "k",
        "sure",
        "go",
        "go ahead",
        "do it",
        "proceed",
        "continue",
        "please",
        "yes do it",
        "ok do it",
    ]
    .contains(&p)
}

impl Scan {
    fn add(&mut self, kind: &str, key: &str, event: &Event, excerpt_text: &str) {
        self.found.push(Signal {
            kind: kind.into(),
            key: key.into(),
            turn: if self.turn.is_empty() { LEADING.into() } else { self.turn.clone() },
            uuid: event.id.clone(),
            time: event.time.as_deref().and_then(parse_time).unwrap_or(0),
            excerpt: cut(excerpt_text, EXCERPT),
        });
    }

    /// Takes in whole lines of `agent`'s transcript `file`.
    fn read(&mut self, agent: &str, key: &str, file: &Path, jsonl: &[u8]) {
        let mut reading = std::mem::take(&mut self.reading);
        if agent == "pi" {
            for line in jsonl.split_inclusive(|&b| b == b'\n') {
                self.branch(key, file, line);
                reading.events(agent, line).for_each(|event| self.event(key, event));
            }
        } else {
            reading.events(agent, jsonl).for_each(|event| self.event(key, event));
        }
        self.reading = reading;
    }

    fn event(&mut self, key: &str, event: Event) {
        if event.sidechain {
            return;
        }
        match event.kind {
            Kind::Compacted => {
                let trigger = Some(event.text()).filter(|t| !t.is_empty()).map(|t| format!(" ({t})")).unwrap_or_default();
                self.add("compact", key, &event, &format!("Conversation compacted{trigger}"));
            }
            Kind::Gap => {
                self.pending.clear();
                (self.streak, self.replied, self.last_line) = (None, false, None);
            }
            Kind::Assistant if !event.aside() => self.assistant(event),
            Kind::User if !event.aside() => self.user(key, &event),
            _ => {}
        }
    }

    /// Pi: an entry that goes on from another one than the last line's is
    /// on another branch (`/tree`). The scan goes on as at the end of that
    /// branch: in its turn, after its last reply.
    fn branch(&mut self, key: &str, file: &Path, line: &[u8]) {
        #[derive(Deserialize)]
        struct Head {
            #[serde(rename = "type")]
            kind: String,
            id: Option<String>,
            #[serde(rename = "parentId")]
            parent: Option<String>,
        }
        let Ok(head) = serde_json::from_slice::<Head>(line) else { return };
        if head.kind == "etd-gap" {
            self.entry = None;
            return;
        }
        let Some(id) = head.id.filter(|id| !id.is_empty() && head.kind != "session") else { return };
        if self.entry.is_some() && head.parent != self.entry {
            let mut there = Scan::default();
            let lines = head.parent.as_deref().map(|parent| super::pi::branch_tail(file, parent, BRANCH).unwrap_or_default());
            for event in jsonl::events("pi", &lines.unwrap_or_default()) {
                there.event(key, event);
            }
            (self.turn, self.replied, self.last_line) = (there.turn, there.replied, there.last_line);
            (self.pending, self.streak) = (there.pending, there.streak);
        }
        self.entry = Some(id);
    }

    fn assistant(&mut self, event: Event) {
        for part in event.parts {
            match part {
                Part::Text(text) => {
                    if let Some(last) = text.lines().map(str::trim).rfind(|l| !l.is_empty()) {
                        self.replied = true;
                        self.last_line = Some(cut(last, 200));
                    }
                }
                Part::Call { id, name, input } => {
                    self.pending.insert(id, (name, tool_summary(&input)));
                }
                Part::Result { .. } => {}
            }
        }
    }

    fn user(&mut self, key: &str, event: &Event) {
        for part in &event.parts {
            let Part::Result { id, outcome, text } = part else { continue };
            let (name, input) = self.pending.remove(id).unwrap_or_else(|| ("tool".into(), String::new()));
            match outcome {
                Outcome::Done => self.streak = None,
                Outcome::Denied => {
                    self.add("denied", key, event, &format!("{name}: {input}"));
                    self.streak = None;
                }
                Outcome::Failed => {
                    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
                    self.add("tool-error", key, event, &format!("{name}: {input} → {first}"));
                    let count = match &self.streak {
                        Some((n, i, count)) if *n == name && *i == input => count + 1,
                        _ => 1,
                    };
                    if count == REPEATS {
                        self.add("repeat-error", key, event, &format!("{name} failed {REPEATS} times in a row: {input}"));
                    }
                    self.streak = Some((name, input, count));
                }
            }
        }
        let text = event.text();
        if text.is_empty() {
            return;
        }
        if event.said == Said::Interrupt {
            self.add("interrupt", key, event, &text);
        }
        if !event.starts_turn() {
            return;
        }
        self.turn = event.id.clone();
        // A background task's note is a turn in the app too, so signals name
        // it; but nobody answered, and the agent's calls go on.
        if !event.is_prompt() {
            return;
        }
        // A new turn: the signals about how the owner answered go in it.
        let (replied, question) = (self.replied, self.last_line.take());
        self.replied = false;
        if !event.queued {
            self.pending.clear();
        }
        if replied && is_correction(&text) {
            self.add("correction", key, event, &text);
        }
        if let Some(question) = question.filter(|q| q.ends_with('?')) {
            if is_go_ahead(&text) {
                self.add("asked-needlessly", key, event, &format!("{question} → {}", text.trim()));
            }
        }
    }
}

/// Reads what is new in each transcript: its signals, by key.
pub(crate) fn scan(logbook: &Path, entries: &[(Entry, PathBuf)]) -> anyhow::Result<BTreeMap<String, Vec<Signal>>> {
    static BUSY: OnceLock<Mutex<()>> = OnceLock::new();
    let _one = BUSY.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(|e| e.into_inner());
    let path = cache_path(logbook);
    // `etd meta run` (a CLI process) scans too.
    let _file = config::FileLock::take(&path)?;
    let mut cache: BTreeMap<String, Scan> = config::read_json(&path)
        .unwrap_or_else(|e| {
            warn!("logbook signals: {e:#}; reading all transcripts again");
            None
        })
        .unwrap_or_default();
    let mut changed = false;
    let mut out = BTreeMap::new();
    for (e, file) in entries {
        let key = e.key();
        let scan = cache.entry(key.clone()).or_default();
        if scan.offset > e.bytes || scan.reads < READS {
            *scan = Scan { reads: READS, ..Default::default() };
        }
        let before = scan.offset;
        scan.offset = jsonl::read_on(file, before, e.bytes, |_, lines| scan.read(&e.meta.agent, &key, file, lines))?;
        changed |= scan.offset != before;
        out.insert(key, scan.found.clone());
    }
    if changed {
        config::write_json(&path, &cache)?;
    }
    Ok(out)
}

/// The signal counts by kind, for the overview's `friction`.
pub(crate) fn counts(signals: &[Signal]) -> BTreeMap<String, u32> {
    let mut counts = BTreeMap::new();
    for s in signals {
        *counts.entry(s.kind.clone()).or_insert(0) += 1;
    }
    counts
}

fn flat(found: BTreeMap<String, Vec<Signal>>) -> Signals {
    let mut signals: Vec<Signal> = found.into_values().flatten().collect();
    signals.sort_by(|a, b| a.time.cmp(&b.time).then_with(|| a.key.cmp(&b.key)));
    Signals { signals }
}

/// `LogSignals { since }`: `Signals { json }`, all signals of each
/// transcript that changed at or after `since`, oldest first.
pub async fn serve(state: &State, since: u64) -> Response {
    let made = async {
        on_an_archive(state.paths())?;
        let (logbook, entries) = (state.paths().logbook(), super::transcripts(state, since).await?);
        let all = flat(tokio::task::spawn_blocking(move || scan(&logbook, &entries)).await??);
        anyhow::Ok(Signals { signals: page::newest(all.signals, "signals", |s| s.time)? })
    };
    super::answer(made.await, |json| Response::Signals { json })
}

/// A page of them (`LogPage`), by key and then as they were found: a
/// transcript's signals only grow at their end. The cursor: `<key>#<index>`.
pub(super) async fn on_a_page(state: &State, since: u64, after: &str, limit: u32) -> anyhow::Result<(Signals, Option<String>)> {
    let (key, index) = match after {
        "" => ("", None),
        _ => {
            let (key, index) = after.rsplit_once('#').with_context(|| format!("not a page of the signals: {after:?}"))?;
            (key, Some(index.parse::<usize>().with_context(|| format!("not a page of the signals: {after:?}"))?))
        }
    };
    let (logbook, mut entries) = (state.paths().logbook(), super::transcripts(state, since).await?);
    entries.retain(|(e, _)| e.key().as_str() >= key);
    let found = tokio::task::spawn_blocking(move || scan(&logbook, &entries)).await??;
    let rest = found.into_iter().flat_map(|(of, signals)| {
        let from = index.filter(|_| of == key).map_or(0, |last| last + 1);
        signals.into_iter().enumerate().skip(from)
    });
    let (signals, next) = page::first(rest, limit, |(index, s)| format!("{}#{index}", s.key))?;
    Ok((Signals { signals: signals.into_iter().map(|(_, s)| s).collect() }, next))
}

/// Forgets the transcripts that are not in `keys` (all on the archive).
pub(super) fn forget(logbook: &Path, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
    super::forget::<Scan>(&cache_path(logbook), keys)
}

/// `etd meta signals`: counts by kind, then the last signals.
pub async fn cli(paths: &Paths) -> anyhow::Result<()> {
    on_an_archive(paths)?;
    let logbook = paths.logbook();
    let entries = Store::read_transcripts(&logbook)?;
    let signals = flat(tokio::task::spawn_blocking(move || scan(&logbook, &entries)).await??).signals;
    let counts = counts(&signals);
    let total: u32 = counts.values().sum();
    println!("{total} signal(s): {}", counts.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", "));
    for s in signals.iter().rev().take(20) {
        let short: String = s.key.chars().take(s.key.find('/').map_or(0, |i| i + 9)).collect();
        println!("  {:<17} {:<17} {}", s.kind, short, cut(&s.excerpt, 90));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn prompt(uuid: &str, text: &str) -> Value {
        json!({"type":"user","uuid":uuid,"timestamp":"2026-10-28T18:35:26.783Z","message":{"role":"user","content":text}})
    }

    fn says(text: &str) -> Value {
        json!({"type":"assistant","uuid":"a","message":{"role":"assistant","content":[{"type":"text","text":text}]}})
    }

    fn call(id: &str, command: &str) -> Value {
        json!({"type":"assistant","uuid":"c","message":{"role":"assistant","content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}})
    }

    fn result(uuid: &str, id: &str, text: &str, error: bool) -> Value {
        json!({"type":"user","uuid":uuid,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":text,"is_error":error}]}})
    }

    fn scan_of(lines: &[Value]) -> Vec<Signal> {
        let jsonl: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let read = |jsonl: &str| {
            let mut scan = Scan::default();
            scan.read("claude", "gmktec/s", Path::new(""), jsonl.as_bytes());
            scan.found
        };
        let found = read(&jsonl);
        assert_eq!(read(&jsonl::testing::spaced(&jsonl)), found, "JSON with spaces says the same");
        found
    }

    fn kinds(found: &[Signal]) -> Vec<(&str, &str)> {
        found.iter().map(|s| (s.kind.as_str(), s.turn.as_str())).collect()
    }

    #[test]
    fn each_kind_in_its_turn() {
        let found = scan_of(&[
            call("t0", "ls"),
            result("r0", "t0", "boom", true),
            prompt("p1", "fix the build"),
            says("On it."),
            call("t1", "rm -rf build"),
            result("r1", "t1", "The user doesn't want to proceed with this tool use. The tool use was rejected", true),
            prompt("i1", "[Request interrupted by user for tool use]"),
            prompt("p2", "no, don't delete it"),
            says("Understood.\nShall I run the tests?"),
            prompt("p3", "yes"),
            json!({"type":"system","subtype":"compact_boundary","uuid":"cb","compactMetadata":{"trigger":"auto"}}),
            prompt("p4", "<command-name>/clear</command-name>"),
            json!({"type":"user","uuid":"m","isMeta":true,"message":{"content":"[Request interrupted by user]"}}),
        ]);
        assert_eq!(
            kinds(&found),
            [
                ("tool-error", "leading"),
                ("denied", "p1"),
                ("interrupt", "p1"),
                ("correction", "p2"),
                ("asked-needlessly", "p3"),
                ("compact", "p3"),
            ]
        );
        assert_eq!(found[0].excerpt, "Bash: ls → boom");
        assert_eq!(found[1].excerpt, "Bash: rm -rf build");
        assert_eq!(found[4].excerpt, "Shall I run the tests? → yes");
        assert_eq!((found[2].uuid.as_str(), found[2].time), ("i1", 1_793_212_526));
    }

    #[test]
    fn three_failures_of_one_call_in_a_row() {
        let mut lines = vec![prompt("p1", "deploy")];
        for i in 0..4 {
            lines.push(call(&format!("t{i}"), "nixos-rebuild switch"));
            lines.push(result(&format!("r{i}"), &format!("t{i}"), "error: lacks a signature", true));
        }
        let found = scan_of(&lines);
        let repeats: Vec<_> = found.iter().filter(|s| s.kind == "repeat-error").collect();
        assert_eq!(repeats.len(), 1, "one per streak");
        assert_eq!(repeats[0].uuid, "r2");
        assert_eq!(found.iter().filter(|s| s.kind == "tool-error").count(), 4);

        // A success in between ends the streak.
        let found = scan_of(&[
            call("a", "make"),
            result("ra", "a", "x", true),
            call("b", "make"),
            result("rb", "b", "x", true),
            call("c", "make"),
            result("rc", "c", "ok", false),
            call("d", "make"),
            result("rd", "d", "x", true),
        ]);
        assert!(!found.iter().any(|s| s.kind == "repeat-error"));
    }

    #[test]
    fn quoted_words_are_not_signals() {
        const REFUSED: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected";
        let mut quotes = call("t2", "cat other.jsonl");
        quotes["message"]["content"][0]["input"] = json!({"type": "system", "subtype": "compact_boundary"});
        let found = scan_of(&[
            prompt("p1", "read that transcript"),
            call("t1", "grep refused other.jsonl"),
            result("r1", "t1", REFUSED, false),
            quotes,
            result("r2", "t2", REFUSED, true),
        ]);
        assert_eq!(kinds(&found), [("denied", "p1")], "only the real one");
        assert_eq!(found[0].uuid, "r2");
        // A line that has the subtype and is not Claude Code's own.
        let mut line = says("x");
        line["subtype"] = "compact_boundary".into();
        assert!(scan_of(&[line]).is_empty());
    }

    #[test]
    fn a_compact_summary_or_a_tasks_note_answers_nothing() {
        let mut summary = prompt("s1", "No conversation before this one: it is a summary.");
        summary["isCompactSummary"] = true.into();
        let caveat = prompt("c1", "Caveat: the messages below were made by the user while running local commands.");
        for (line, turn) in [(summary, "p1"), (prompt("n1", "<task-notification>done</task-notification>"), "n1"), (caveat, "c1")] {
            // Three calls go on over it, each another one.
            let found = scan_of(&[
                prompt("p1", "start"),
                call("t1", "a"),
                call("t2", "b"),
                call("t3", "c"),
                line.clone(),
                result("r1", "t1", "x", true),
                result("r2", "t2", "x", true),
                result("r3", "t3", "x", true),
            ]);
            assert_eq!(kinds(&found), [("tool-error", turn); 3], "{line}");
            assert_eq!(found[2].excerpt, "Bash: c → x");
            // And the owner's answer after it is still one.
            let found = scan_of(&[prompt("p1", "start"), says("Shall I run it?"), line.clone(), prompt("p2", "yes")]);
            assert_eq!(kinds(&found), [("asked-needlessly", "p2")], "{line}");
        }
    }

    /// A message written while the agent worked starts a turn, and the calls
    /// before it still get their results.
    #[test]
    fn a_queued_prompt_is_a_turn_and_ends_no_call() {
        let mut queued = json!({"type":"attachment","uuid":"q1","attachment":{"type":"queued_command","prompt":"no, not that one"}});
        let lines = |queued: &Value| {
            let (call, result) = (call("t1", "make"), result("r1", "t1", "x", true));
            [prompt("p1", "start"), says("On it."), call, queued.clone(), result, prompt("p2", "go on")]
        };
        // Without the owner's mark it is the program's.
        assert_eq!(kinds(&scan_of(&lines(&queued))), [("tool-error", "p1")]);
        queued["attachment"]["humanTurn"] = true.into();
        let found = scan_of(&lines(&queued));
        assert_eq!(kinds(&found), [("correction", "q1"), ("tool-error", "q1")]);
        assert_eq!(found[1].excerpt, "Bash: make → x");
    }

    #[test]
    fn nothing_goes_on_over_a_gap() {
        let gap = || json!({"type": "etd-gap", "skipped": 96});
        let fails = |i: u32| [call(&format!("t{i}"), "make"), result(&format!("r{i}"), &format!("t{i}"), "x", true)];
        let lines: Vec<Value> = fails(0).into_iter().chain(fails(1)).chain([gap()]).chain(fails(2)).collect();
        assert_eq!(scan_of(&lines).iter().filter(|s| s.kind == "repeat-error").count(), 0);
        // The question and the answer are not of one another.
        assert!(scan_of(&[says("Shall I run it?"), gap(), prompt("p2", "yes")]).is_empty());
        assert!(scan_of(&[says("Done."), gap(), prompt("p2", "no, not that")]).is_empty());
        // A result whose call is before the gap: no name from there.
        let found = scan_of(&[call("t1", "make"), gap(), result("r1", "t1", "x", true)]);
        assert_eq!(found[0].excerpt, "tool: → x");
    }

    #[test]
    fn a_first_prompt_or_a_new_question_is_not_a_correction() {
        assert!(is_correction("No. Use the other branch"));
        assert!(is_correction("don't push yet"));
        assert!(!is_correction("nothing changed?"), "a word that starts with no");
        assert!(!is_correction("stopwatch feature"));
        assert!(is_go_ahead("Yes."));
        assert!(!is_go_ahead("yes but use pnpm"));
        // "no" with no reply before it: the first prompt.
        assert!(scan_of(&[prompt("p1", "no idea why CI fails, look")]).is_empty());
        // A question answered with more than "go on" is fine.
        assert!(scan_of(&[prompt("p1", "x"), says("Which file?"), prompt("p2", "the README")]).is_empty());
    }

    #[test]
    fn iso_times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2000-03-01T00:00:00.000Z"), Some(951_868_800));
        assert_eq!(parse_time("garbage"), None);
    }

    #[test]
    fn scan_keeps_its_state_across_reads() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        let write = |lines: &[Value]| {
            std::fs::write(&file, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        };
        let entry = |bytes: u64| Entry {
            machine: "gmktec".into(),
            session_id: "s".into(),
            meta: Default::default(),
            offset: bytes,
            bytes,
            first: 0,
            last: 0,
            changed: 0,
            title: None,
            leaf: None,
        };
        let mut lines = vec![prompt("p1", "build it"), says("Should I deploy too?")];
        write(&lines);
        let size = || std::fs::metadata(&file).unwrap().len();
        assert!(scan(dir.path(), &[(entry(size()), file.clone())]).unwrap()["gmktec/s"].is_empty());
        // The answer comes in a later read: the question was kept.
        lines.push(prompt("p2", "go ahead"));
        write(&lines);
        let found = scan(dir.path(), &[(entry(size()), file.clone())]).unwrap();
        assert_eq!(kinds(&found["gmktec/s"]), [("asked-needlessly", "p2")]);
        assert_eq!(counts(&found["gmktec/s"]), BTreeMap::from([("asked-needlessly".to_string(), 1)]));

        // What an older etd found is found again, in the way of this one.
        let mut cache: BTreeMap<String, Value> = config::read_json(&cache_path(dir.path())).unwrap().unwrap();
        let old = cache.get_mut("gmktec/s").unwrap().as_object_mut().unwrap();
        old.remove("reads");
        old["found"][0]["kind"] = "denied".into();
        config::write_json(&cache_path(dir.path()), &cache).unwrap();
        let again = scan(dir.path(), &[(entry(size()), file.clone())]).unwrap();
        assert_eq!(kinds(&again["gmktec/s"]), [("asked-needlessly", "p2")]);
    }

    /// Pi: after `/tree`, a line goes on from the branch it is on, also in
    /// a later read.
    #[test]
    fn a_pi_line_is_in_the_turn_of_its_own_branch() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pi.jsonl");
        let message = |id: &str, parent: &str, role: &str, text: &str| {
            let content = if role == "user" { json!(text) } else { json!([{"type": "text", "text": text}]) };
            json!({"type": "message", "id": id, "parentId": parent, "message": {"role": role, "content": content, "stopReason": "stop"}})
        };
        let compaction = json!({"type": "compaction", "id": "k1", "parentId": "c2", "summary": "s", "tokensBefore": 9});
        let lines = [
            message("a1", "", "user", "Fix the build"),
            message("b1", "a1", "assistant", "Fixed. Shall I deploy it?"),
            message("p2", "b1", "user", "Explain it"),
            message("c2", "p2", "assistant", "It was the cache."),
            // Back to the question, and a yes to it.
            message("p3", "b1", "user", "yes"),
            // Back to the explanation, and a compaction there.
            compaction,
        ];
        let jsonl: Vec<String> = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&file, jsonl.concat()).unwrap();
        let mut scan = Scan::default();
        let cut = jsonl[..5].concat().len();
        let all = jsonl.concat();
        scan.read("pi", "m/s", &file, &all.as_bytes()[..cut]);
        let mut scan: Scan = serde_json::from_value(serde_json::to_value(&scan).unwrap()).unwrap();
        scan.read("pi", "m/s", &file, &all.as_bytes()[cut..]);
        let found: Vec<(&str, &str)> = scan.found.iter().map(|s| (s.kind.as_str(), s.turn.as_str())).collect();
        assert_eq!(found, [("asked-needlessly", "p3"), ("compact", "p2")]);
    }
}
