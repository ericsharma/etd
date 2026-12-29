//! What an agent asks its owner, or why it failed, in a few words for the
//! Board (`Agent::about`), so that a card says more than "needs you".
//!
//! The words are of the session: a command, a question. Secrets are taken out
//! by their form, and nothing goes to the Board from a session that is not
//! surely recorded: "Do not record" keeps its words on this machine
//! (docs/SECURITY.md).
use serde_json::Value;

use crate::config::{self, Paths};
use crate::text::cut;

/// Longest text of one line, in characters.
const LINE: usize = 200;
/// Most options of a question.
const OPTIONS: usize = 6;

/// The tool with which Claude Code asks the owner a question.
pub(super) const QUESTION: &str = "AskUserQuestion";

/// `text` on one line, without secrets and control characters.
fn line(text: &str) -> String {
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    cut(&crate::secrets::redact(&text), LINE)
}

/// What a call of `tool` wants to do: the question and its choices, else the
/// tool with its command, file or address.
pub(super) fn call(tool: &str, input: &Value) -> String {
    if tool == QUESTION {
        return question(input);
    }
    let said = |key: &str| input[key].as_str().map(line).filter(|text| !text.is_empty());
    let what = ["command", "file_path", "notebook_path", "url", "description"].into_iter().find_map(said);
    match (line(tool), what) {
        (tool, None) => tool,
        (tool, Some(what)) if tool.is_empty() => what,
        (tool, Some(what)) => format!("{tool}: {what}"),
    }
}

/// The first question of several, and its options with their numbers.
fn question(input: &Value) -> String {
    let all = input["questions"].as_array().map(Vec::as_slice).unwrap_or_default();
    let Some(first) = all.first() else { return String::new() };
    let mut lines = vec![line(first["question"].as_str().or(first["header"].as_str()).unwrap_or_default())];
    let options = first["options"].as_array().into_iter().flatten().filter_map(|option| option["label"].as_str());
    lines.extend(options.take(OPTIONS).enumerate().map(|(n, label)| format!("{}. {}", n + 1, cut(&line(label), 60))));
    if all.len() > 1 {
        lines.push(format!("and {} more", all.len() - 1));
    }
    lines.retain(|line| !line.is_empty());
    lines.join("\n")
}

/// Why a turn failed: the agent's words for the owner, else the error's name.
pub(super) fn failure(said: &str, error: &str) -> String {
    [said, error].into_iter().map(line).find(|text| !text.is_empty()).unwrap_or_default()
}

/// `text`, if the words of this conversation may leave this machine: no
/// archive (nothing is recorded or paused then), or etd says that this one is
/// not paused. One that etd does not know yet can be of a paused session.
pub(super) fn allowed(paths: &Paths, session_id: &str, text: String) -> String {
    let status: Option<crate::logbook::Status> = config::read_json(&paths.logbook_status()).ok().flatten();
    let may = status
        .is_some_and(|status| status.archives.is_empty() || status.transcripts.iter().any(|t| t.session_id == session_id && !t.paused));
    if may {
        text
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_call_says_what_it_wants() {
        assert_eq!(call("Bash", &json!({"command": "git push\n  origin main", "description": "Push it"})), "Bash: git push origin main");
        assert_eq!(call("Write", &json!({"file_path": "/w/a.rs", "content": "secret words"})), "Write: /w/a.rs");
        assert_eq!(call("mcp__mail__send", &json!({"body": "secret words"})), "mcp__mail__send");
        assert_eq!(call("", &Value::Null), "");
        let token = format!("ghp_{}", "a1B2".repeat(9));
        let text = call("Bash", &json!({"command": format!("curl -H 'Authorization: Bearer {token}' x")}));
        assert!(text.contains("[redacted") && !text.contains(&token), "{text}");
        assert!(call("Bash", &json!({"command": "x ".repeat(5000)})).chars().count() < LINE + 10);
    }

    #[test]
    fn a_question_has_its_choices() {
        let options = json!([{"label": "Staging", "description": "safe"}, {"label": "Production"}]);
        let one = json!({"questions": [{"question": "Where to?", "header": "Target", "options": options}]});
        assert_eq!(call(QUESTION, &one), "Where to?\n1. Staging\n2. Production");
        let two = json!({"questions": [{"question": "Where to?"}, {"question": "When?"}]});
        assert_eq!(call(QUESTION, &two), "Where to?\nand 1 more");
        assert_eq!(call(QUESTION, &json!({"questions": "?"})), "");
    }

    #[test]
    fn a_failure_has_the_agents_words_first() {
        assert_eq!(failure("API Error: 529 overloaded", "overloaded"), "API Error: 529 overloaded");
        assert_eq!(failure(" ", "rate_limit"), "rate_limit");
        assert_eq!(failure("", ""), "");
    }

    #[test]
    fn words_of_a_paused_or_unknown_session_stay_here() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let words = |id: &str| allowed(&paths, id, "words".into());
        assert_eq!(words("a"), "", "etd has said nothing yet");
        let file = paths.logbook_status();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let write = |archives: Value, transcripts: Value| {
            let status = json!({"archives": archives, "transcripts": transcripts, "note": null, "updated": 1});
            std::fs::write(&file, status.to_string()).unwrap();
        };
        write(json!([]), json!([]));
        assert_eq!(words("a"), "words", "no archive");
        let transcript = |id: &str, paused: bool| json!({"session_id": id, "mm_session": "w", "status": "busy", "size": 1, "sent": {}, "paused": paused});
        write(json!(["hub"]), json!([transcript("a", false), transcript("b", true)]));
        assert_eq!((words("a"), words("b"), words("c")), ("words".into(), String::new(), String::new()));
    }
}
