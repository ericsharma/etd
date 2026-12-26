//! The lines of each agent, in `fixtures/`: made up, in the shapes that the
//! agents wrote on 2026-12-25 (Codex 0.166.0, Gemini CLI 0.66.0, Grok Build
//! 1.0.70, Antigravity CLI 1.4.10). All four tell one story: the owner asks
//! to fix the build, a command fails, an edit is refused, the agent asks
//! whether to push, the owner says yes and stops it.
use serde_json::{json, Value};

use super::ask::Asking;
use super::jsonl::{self, events, Event, Kind, Outcome, Part, Reading, Said};
use super::send;

const ALL: [(&str, &str); 4] = [
    ("codex", include_str!("fixtures/codex.jsonl")),
    ("gemini", include_str!("fixtures/gemini.jsonl")),
    ("grok", include_str!("fixtures/grok.jsonl")),
    ("antigravity", include_str!("fixtures/antigravity.jsonl")),
];

/// One line for each thing that is said.
fn story(events: &[Event]) -> Vec<String> {
    let mut story = Vec::new();
    for event in events.iter().filter(|e| !e.aside()) {
        match event.kind {
            Kind::Compacted => story.push("compacted".into()),
            Kind::Gap => story.push("gap".into()),
            Kind::User | Kind::Assistant | Kind::End => {}
        }
        for part in &event.parts {
            story.push(match part {
                Part::Text(_) if event.kind == Kind::Compacted => continue,
                Part::Text(_) if event.said == Said::Interrupt => "stopped".into(),
                Part::Text(_) if event.said == Said::Command => "command".into(),
                Part::Text(text) if event.kind == Kind::User => format!("owner: {text}"),
                Part::Text(text) => format!("agent: {text}"),
                Part::Call { input, .. } => format!("call: {}", jsonl::telling(input, &["command", "file_path"])),
                Part::Result { outcome, text, .. } => match outcome {
                    Outcome::Failed => format!("failed: {}", text.trim().rsplit(": ").next().unwrap()),
                    other => format!("{other:?}").to_lowercase(),
                },
            });
        }
    }
    story
}

#[test]
fn each_agent_tells_the_same_story() {
    for (agent, lines) in ALL {
        let mut expected = vec!["owner: Fix the build", "agent: On it."];
        // Antigravity and Gemini CLI: two calls in one message.
        expected.extend(match agent {
            "antigravity" => ["call: make", "call: Makefile", "failed: no rule", "denied"],
            _ => ["call: make", "failed: no rule", "call: Makefile", "denied"],
        });
        expected.push("agent: Fixed. Should I push it?");
        expected.push(if agent == "gemini" { "command" } else { "compacted" });
        expected.extend(["owner: yes", "call: git push"]);
        // Nothing is known of what Antigravity writes for a stop.
        expected.extend((agent != "antigravity").then_some("stopped"));
        assert_eq!(story(&events(agent, lines.as_bytes())), expected, "{agent}");
        let spaced = jsonl::testing::spaced(lines);
        assert_eq!(events(agent, spaced.as_bytes()), events(agent, lines.as_bytes()), "{agent}: JSON with spaces");
    }
}

/// As the archive reads it: some lines, and later the ones after them.
#[test]
fn a_transcript_in_two_parts_reads_the_same() {
    for (agent, lines) in ALL {
        let all = events(agent, lines.as_bytes());
        for (cut, _) in lines.match_indices('\n') {
            let mut reading = Reading::default();
            let mut seen: Vec<Event> = reading.events(agent, &lines.as_bytes()[..=cut]).collect();
            // Kept in a file in between.
            let kept = serde_json::to_string(&reading).unwrap();
            let mut reading: Reading = serde_json::from_str(&kept).unwrap();
            seen.extend(reading.events(agent, &lines.as_bytes()[cut + 1..]));
            assert_eq!(seen, all, "{agent}, cut at {cut}");
        }
    }
}

#[test]
fn each_line_has_a_name_and_a_time() {
    for (agent, lines) in ALL {
        let all = events(agent, lines.as_bytes());
        assert!(all.iter().all(|e| !e.id.is_empty()), "{agent}");
        let first = all.iter().find(|e| e.is_prompt() && !e.aside()).unwrap();
        let time = first.time.as_deref().and_then(et_proto::time::parse_time);
        assert_eq!(time, Some(1_798_192_801), "{agent}");
        let calls = |id: &str| all.iter().flat_map(|e| &e.parts).filter(|p| matches!(p, Part::Call { id: of, .. } if of == id)).count();
        for part in all.iter().flat_map(|e| &e.parts) {
            if let Part::Result { id, .. } = part {
                assert_eq!(calls(id), 1, "{agent}: the call of {id}");
            }
        }
    }
}

#[test]
fn the_question_waits_until_the_answer() {
    for (agent, lines) in ALL {
        let mut asking = Asking::default();
        let mut asked: Vec<Option<String>> = Vec::new();
        for event in events(agent, lines.as_bytes()) {
            asking.follow(&event);
            asked.push(asking.ask.as_ref().map(|ask| ask.text.clone()));
        }
        asked.dedup();
        assert_eq!(asked, [None, Some("Should I push it?".into()), None], "{agent}");
    }
}

#[test]
fn exchanges_to_send() {
    for (agent, lines) in ALL {
        let turns = send::turns(agent, lines.as_bytes());
        let said: Vec<_> = turns.iter().map(|t| (t.prompt.as_str(), t.reply.as_str())).collect();
        assert_eq!(said, [("Fix the build", "On it.\n\nFixed. Should I push it?"), ("yes", "")], "{agent}");
    }
}

#[test]
fn only_gemini_names_its_sessions() {
    for (agent, lines) in ALL {
        let title = jsonl::title(agent, lines.as_bytes());
        assert_eq!(title.as_deref(), (agent == "gemini").then_some("Fix the build"), "{agent}");
    }
}

#[test]
fn a_gap_and_broken_lines_in_each() {
    for (agent, lines) in ALL {
        let first: String = lines.split_inclusive('\n').take(6).collect();
        let odd: Vec<Value> = vec![json!({"type": "etd-gap", "skipped": 9}), json!(null), json!([1]), json!({"type": 7}), json!("x")];
        let odd: String = odd.iter().map(|line| format!("{line}\n")).collect();
        let mut expected = events(agent, first.as_bytes());
        expected.push(Event::new(Kind::Gap, "", None, Vec::new()));
        assert_eq!(events(agent, format!("{first}{odd}{{\"type\":\n").as_bytes()), expected, "{agent}");
    }
}
