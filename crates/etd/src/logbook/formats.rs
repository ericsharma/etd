//! What etd makes of each agent's lines. The lines, and the story they tell,
//! are in et-transcript (formats.rs).
use super::ask::Asking;
use super::jsonl::events;
use super::send;

const ALL: [(&str, &str); 4] = [
    ("codex", include_str!("../../../et-link/tests/fixtures/transcripts/codex.jsonl")),
    ("gemini", include_str!("../../../et-link/tests/fixtures/transcripts/gemini.jsonl")),
    ("grok", include_str!("../../../et-link/tests/fixtures/transcripts/grok.jsonl")),
    ("antigravity", include_str!("../../../et-link/tests/fixtures/transcripts/antigravity.jsonl")),
];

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
