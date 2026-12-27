//! `LogReader` on `fixtures/transcripts/` (docs/TRANSCRIPTS.md): a whole
//! transcript of each agent (`<agent>.jsonl`) with its turns (`turns.json`),
//! and what can go wrong, chunk by chunk (`cases.json`). The apps' tests read
//! the same files. `UPDATE_FIXTURES=1 cargo test -p et-link --test
//! transcripts` writes the turns anew: look at the diff.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use et_link::{log_reader, LogChunk, LogContent, LogKey, LogOutcome, LogPart, LogReader, LogTurn};
use etd::logbook::store::read_lines;
use serde_json::{json, Value};

const AGENTS: [&str; 6] = ["claude", "codex", "gemini", "grok", "antigravity", "pi"];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/transcripts").join(name)
}

fn reader(agent: &str) -> Arc<LogReader> {
    log_reader(LogKey { machine: "hub".into(), session_id: "s1".into() }, agent.into()).expect("an agent that is read here")
}

fn part(part: &LogPart) -> Value {
    let content = match &part.content {
        LogContent::Text { text } => json!({"text": text}),
        LogContent::Tool { name, summary, outcome, output } => {
            let outcome = outcome.map(|outcome| match outcome {
                LogOutcome::Done => "done",
                LogOutcome::Failed => "failed",
                LogOutcome::Denied => "denied",
            });
            json!({"tool": {"name": name, "summary": summary, "outcome": outcome, "output": output}})
        }
        LogContent::Interrupted => json!("interrupted"),
        LogContent::Compacted { trigger } => json!({"compacted": {"trigger": trigger}}),
        LogContent::Gap => json!("gap"),
    };
    json!({"id": part.id, "entry": part.entry, "time_ms": part.time_ms, "content": content})
}

fn turns(turns: &[LogTurn]) -> Value {
    let turn = |turn: &LogTurn| {
        json!({
            "id": turn.id, "parent": turn.parent, "prompt": turn.prompt, "note": turn.note, "time_ms": turn.time_ms,
            "parts": turn.parts.iter().map(part).collect::<Vec<_>>(), "ended": turn.ended, "model": turn.model, "context": turn.context,
        })
    };
    turns.iter().map(turn).collect()
}

/// The turns of the reader, kept as an app keeps them: by its changes only.
#[derive(Default)]
struct App(Vec<LogTurn>);

impl App {
    fn read(&mut self, reader: &LogReader, chunk: LogChunk) -> bool {
        let live = chunk.live;
        let change = reader.read(chunk);
        assert_eq!(change.live, live);
        assert!(!change.reset || change.first == 0);
        self.0.truncate(change.first as usize);
        self.0.extend(change.turns);
        assert_eq!(self.0, reader.turns());
        change.reset
    }
}

/// What the archive sends for the transcript `file` from the byte `from`:
/// chunks of about `size` bytes.
fn follow(file: &Path, from: u64, size: usize) -> Vec<LogChunk> {
    let mut chunks = Vec::new();
    let mut offset = from;
    loop {
        let (start, bytes) = read_lines(file, offset, size).unwrap();
        offset = start + bytes.len() as u64;
        let live = offset == std::fs::metadata(file).unwrap().len();
        let lines = String::from_utf8_lossy(&bytes).lines().map(String::from).collect();
        chunks.push(LogChunk { offset, lines, live });
        if live {
            return chunks;
        }
    }
}

fn read(agent: &str, chunks: Vec<LogChunk>) -> (Arc<LogReader>, Vec<LogTurn>) {
    let (reader, mut app) = (reader(agent), App::default());
    for chunk in chunks {
        assert!(!app.read(&reader, chunk), "{agent}: these chunks go on from each other");
    }
    (reader, app.0)
}

/// Compares with the fixture, or writes it.
fn same(name: &str, made: Value) {
    if std::env::var_os("UPDATE_FIXTURES").is_some() {
        std::fs::write(fixture(name), format!("{made:#}\n")).unwrap();
    }
    let wanted: Value = serde_json::from_str(&std::fs::read_to_string(fixture(name)).unwrap()).unwrap();
    assert_eq!(made, wanted, "{name}, now: {made:#}");
}

#[test]
fn the_turns_of_each_agent() {
    let all = AGENTS.map(|agent| (agent.to_string(), turns(&read(agent, follow(&fixture(&format!("{agent}.jsonl")), 0, 1 << 20)).1)));
    same("turns.json", all.into_iter().collect::<serde_json::Map<_, _>>().into());
}

#[test]
fn what_can_go_wrong() {
    let mut cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(fixture("cases.json")).unwrap()).unwrap();
    for case in &mut cases {
        let key = LogKey { machine: "hub".into(), session_id: "s1".into() };
        let Some(reader) = log_reader(key.clone(), case["agent"].as_str().unwrap().into()) else {
            case["turns"] = Value::Null;
            continue;
        };
        assert_eq!((reader.key(), reader.agent().as_str()), (key, case["agent"].as_str().unwrap()));
        let mut app = App::default();
        let mut resets = Vec::new();
        for chunk in case["chunks"].as_array().unwrap() {
            let lines = chunk["lines"].as_array().unwrap().iter().map(|line| line.as_str().unwrap().to_string()).collect();
            let chunk = LogChunk { offset: chunk["offset"].as_u64().unwrap(), lines, live: chunk["live"] == true };
            resets.push(app.read(&reader, chunk));
        }
        case["resets"] = resets.into();
        case["start_offset"] = reader.start_offset().into();
        case["next_offset"] = reader.next_offset().into();
        case["turns"] = turns(&app.0);
    }
    same("cases.json", cases.into());
}

/// A lost connection after any line, and a chunk for each line.
#[test]
fn a_transcript_read_in_parts_has_the_same_turns() {
    for agent in AGENTS {
        let file = fixture(&format!("{agent}.jsonl"));
        let (whole, all) = read(agent, follow(&file, 0, 1 << 20));
        assert_eq!((whole.start_offset(), whole.next_offset()), (Some(0), std::fs::metadata(&file).unwrap().len()));
        assert_eq!(read(agent, follow(&file, 0, 1)).1, all, "{agent}: line by line");
        let lines = follow(&file, 0, 1);
        for cut in 1..lines.len() {
            let (reader, seen) = read(agent, lines[..cut].to_vec());
            let mut app = App(seen);
            for chunk in follow(&file, reader.next_offset(), 1 << 20) {
                assert!(!app.read(&reader, chunk), "{agent}: went on at {cut}");
            }
            assert_eq!(app.0, all, "{agent}: went on at {cut}");
        }
    }
}

/// "Load earlier": from any byte, also inside a line, the turns that both
/// readings have are the same, and the first one is the end of its turn.
#[test]
fn a_larger_part_of_the_end_has_the_same_turns() {
    for agent in AGENTS {
        let file = fixture(&format!("{agent}.jsonl"));
        let all = read(agent, follow(&file, 0, 1 << 20)).1;
        let size = std::fs::metadata(&file).unwrap().len();
        for from in (1..size).step_by(23) {
            let (reader, mut tail) = read(agent, follow(&file, from, 1 << 20));
            assert!(reader.start_offset().is_none_or(|start| start >= from), "{agent} from {from}");
            if tail.first().is_some_and(|turn| turn.id == "leading") {
                let leading = tail.remove(0);
                let whole = &all[all.len() - tail.len() - 1];
                assert!(whole.parts.ends_with(&leading.parts), "{agent} from {from}: {leading:?}");
            }
            assert_eq!(tail, all[all.len() - tail.len()..], "{agent} from {from}");
        }
    }
}

/// The last line is longer than what is asked for first: nothing whole comes
/// until it is asked for from farther back, or until the next line.
#[test]
fn a_line_larger_than_the_first_window() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("t.jsonl");
    let line = |value: Value| format!("{value}\n");
    let long = "long ".repeat(4000);
    let first = line(json!({"type": "user", "uuid": "p1", "message": {"content": "Print it"}}))
        + &line(json!({"type": "assistant", "uuid": "a1", "message": {"content": [{"type": "text", "text": long}]}}));
    std::fs::write(&file, &first).unwrap();
    let (tail, seen) = read("claude", follow(&file, first.len() as u64 - 1000, 1 << 20));
    assert_eq!((seen.len(), tail.start_offset(), tail.next_offset()), (0, None, first.len() as u64));

    let more = line(json!({"type": "assistant", "uuid": "a2", "message": {"content": [{"type": "text", "text": "Done."}]}}));
    std::fs::write(&file, format!("{first}{more}")).unwrap();
    let mut app = App::default();
    for chunk in follow(&file, tail.next_offset(), 1 << 20) {
        assert!(!app.read(&tail, chunk));
    }
    assert_eq!(app.0.iter().map(|t| (t.id.as_str(), t.parts.len())).collect::<Vec<_>>(), [("leading", 1)]);
    assert_eq!(tail.start_offset(), Some(first.len() as u64));

    let (_, earlier) = read("claude", follow(&file, 10, 1 << 20));
    assert_eq!((earlier[0].id.as_str(), earlier[0].parts.len()), ("leading", 2));
    assert_eq!(earlier[0].parts[1], app.0[0].parts[0]);
    let (_, all) = read("claude", follow(&file, 0, 1 << 20));
    assert_eq!((all[0].id.as_str(), &all[0].parts), ("p1", &earlier[0].parts));
}

/// Chunks that do not go on from the one before, or cannot say exactly.
#[test]
fn only_a_missing_part_starts_the_reader_again() {
    let prompt = |id: &str, text: &str| json!({"type": "user", "uuid": id, "message": {"content": text}}).to_string();
    let chunk = |offset: usize, lines: &[&str]| LogChunk {
        offset: offset as u64,
        lines: lines.iter().map(|l| l.to_string()).collect(),
        live: true,
    };
    let ids = |app: &App| app.0.iter().map(|turn| turn.id.clone()).collect::<Vec<_>>();
    let (one, two) = (prompt("p1", "a"), prompt("p2", "b"));
    let end = one.len() + 1;
    let (reader, mut app) = (reader("claude"), App::default());
    assert!(!app.read(&reader, chunk(end, &[&one])));
    assert!(!app.read(&reader, chunk(end, &[])), "caught up");
    // An empty line: a byte, but no line in the chunk.
    assert!(!app.read(&reader, chunk(end + 1, &[])));
    // A byte that is no text: 1 in the archive, 3 as U+FFFD here.
    let broken = prompt("p2", "b\u{fffd}");
    assert!(!app.read(&reader, chunk(end + 1 + broken.len() - 2 + 1, &[&broken])));
    assert_eq!(ids(&app), ["p1", "p2"]);
    // The same line again is not a part after it.
    let next = reader.next_offset() as usize;
    assert!(app.read(&reader, chunk(next, &[&two])));
    assert_eq!((ids(&app), reader.start_offset()), (vec!["p2".to_string()], Some((next - two.len() - 1) as u64)));
    // The archive's copy is shorter now.
    assert!(app.read(&reader, chunk(10, &[])));
    assert_eq!((ids(&app).len(), reader.start_offset(), reader.next_offset()), (0, None, 10));
}

/// Pi's `/tree` selects another entry and writes no line: the app shows the
/// branch that `AgentProcess::leaf` names, and never two of them.
#[test]
fn a_pi_branch_that_was_selected_without_a_new_prompt() {
    let (reader, _) = read("pi", follow(&fixture("pi.jsonl"), 0, 1 << 20));
    let prompts = |turns: &[LogTurn]| turns.iter().map(|turn| turn.prompt.clone()).collect::<Vec<_>>();
    let said = |turns: &[LogTurn]| -> Vec<String> {
        let texts = turns.iter().flat_map(|turn| &turn.parts).filter_map(|part| match &part.content {
            LogContent::Text { text } => Some(text.clone()),
            _ => None,
        });
        texts.collect()
    };
    let last = reader.turns();
    assert_eq!(prompts(&last), ["Fix the build", "yes"]);
    assert!(said(&last).iter().all(|text| !text.contains("Sibling")));

    let other = reader.select("a0000004".into());
    assert_eq!((other.first, other.reset), (0, false));
    assert_eq!(prompts(&reader.turns()), ["Fix the build", "Try the other way"]);
    assert_eq!(said(&reader.turns()).last().map(String::as_str), Some("Sibling words, not on the page."));
    assert!(said(&reader.turns()).iter().all(|text| text != "yes"));

    // The same entry again changes nothing.
    assert_eq!(reader.select("a0000004".into()).turns, []);
    let back = reader.select("a0000006".into());
    assert_eq!(reader.turns(), last);
    assert_eq!(back.turns, last);
    // An entry before the lines read: no turns; read from farther back.
    assert!(reader.select("earlier".into()).turns.is_empty() && reader.turns().is_empty());

    // Other agents have no branches.
    let (claude, _) = read("claude", follow(&fixture("claude.jsonl"), 0, 1 << 20));
    let before = claude.turns();
    assert!(claude.select("a1".into()).turns.is_empty());
    assert_eq!(claude.turns(), before);
}
