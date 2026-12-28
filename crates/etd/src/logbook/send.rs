//! "Send to session" (`LogSend`): chosen exchanges of a transcript as
//! a Markdown file another session can read. An exchange is a turn as the app
//! has it (et-transcript), with the agent's text only: tool calls and tool
//! output are left out.
use std::fmt::Write;
use std::path::Path;

use anyhow::{bail, Context};

use super::jsonl::{self, Agent, Content, Turns, GAP, LEADING};
use super::store::Entry;
use crate::plans::open_fence;
use crate::secrets;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    /// The turn's id in et-transcript: the prompt line's (Claude's `uuid`).
    pub id: String,
    pub prompt: String,
    /// Not the owner's prompt: a background task's note.
    pub note: bool,
    pub reply: String,
    pub timestamp: Option<String>,
}

impl From<jsonl::Turn> for Turn {
    fn from(turn: jsonl::Turn) -> Self {
        let texts = turn.parts.iter().filter_map(|part| match &part.content {
            Content::Text(text) => Some(text.as_str()),
            Content::Gap => Some(GAP),
            _ => None,
        });
        let reply = texts.collect::<Vec<_>>().join("\n\n");
        Self { id: turn.id, prompt: turn.prompt, note: turn.note, reply, timestamp: turn.time }
    }
}

/// Gives `each` the exchanges of `agent`'s transcript `file` (`bytes` of it: what
/// the archive's index knows), oldest first; none of an agent that etd cannot
/// read. The memory holds those of one `PART`. A background task's note is
/// one, a slash command or an interrupt is not. Where lines are missing
/// (`etd-gap`), the reply says so. Of Pi, the branch at `leaf` (store.rs
/// `Entry::leaf`), else the last line's.
pub fn each_turn(agent: &str, file: &Path, bytes: u64, leaf: Option<&str>, mut each: impl FnMut(Turn)) -> std::io::Result<()> {
    let Some(agent) = Agent::of(agent) else { return Ok(()) };
    let mut turns = Turns::new(agent).without_output();
    // What comes before the first prompt is no exchange, and the app has
    // another `LEADING` when it did not read all.
    let mut each = |turn: jsonl::Turn| {
        if turn.id != LEADING {
            each(turn.into())
        }
    };
    jsonl::read_on(file, 0, bytes, |at, lines| {
        turns.read(at, lines);
        turns.take_finished().for_each(&mut each);
    })?;
    if let Some(leaf) = leaf.filter(|leaf| turns.has(leaf)) {
        turns.select(leaf);
    }
    turns.into_all().into_iter().for_each(each);
    Ok(())
}

/// The exchanges of a transcript with the lines `jsonl`.
#[cfg(test)]
pub(super) fn turns(agent: &str, jsonl: &[u8]) -> Vec<Turn> {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), jsonl).unwrap();
    let mut turns = Vec::new();
    each_turn(agent, file.path(), jsonl.len() as u64, None, |turn| turns.push(turn)).unwrap();
    turns
}

/// `text` as inline code, also when it has backticks itself.
fn code(text: &str) -> String {
    let text = text.replace(|c: char| c.is_control(), " ");
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let (mark, pad) = ("`".repeat(longest + 1), if longest > 0 { " " } else { "" });
    format!("{mark}{pad}{text}{pad}{mark}")
}

/// `text`, with the code block closed that it leaves open: else the rest of
/// the file would be in it.
fn closed(text: &str) -> String {
    match open_fence(text) {
        Some((ch, n)) => format!("{text}\n{}", String::from(ch).repeat(n)),
        None => text.into(),
    }
}

/// The agent's name for a reader.
fn agent_name(agent: &str) -> String {
    let mut chars = agent.chars().filter(|c| !c.is_control());
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Agent".into(),
    }
}

/// The Markdown file for exchanges `ids` of the transcript `entry` (in
/// `file`), in the transcript's order. `redact`: without the secrets that etd
/// knows.
pub fn markdown(entry: &Entry, file: &Path, ids: &[String], redact: bool) -> anyhow::Result<String> {
    if ids.is_empty() {
        bail!("no exchanges chosen");
    }
    if ids.iter().any(String::is_empty) {
        bail!("an exchange needs an id");
    }
    if Agent::of(&entry.meta.agent).is_none() {
        bail!("this etd cannot read the transcripts of {:?}", entry.meta.agent);
    }
    let mut chosen: Vec<Turn> = Vec::new();
    each_turn(&entry.meta.agent, file, entry.bytes, entry.leaf(), |turn| {
        if ids.contains(&turn.id) {
            chosen.push(turn);
        }
    })
    .with_context(|| format!("read {}", file.display()))?;
    if let Some(missing) = ids.iter().find(|id| !chosen.iter().any(|t| &t.id == *id)) {
        bail!("exchange {missing} is not in {}/{}", entry.machine, entry.session_id);
    }
    // Each text alone: a key without an end takes only its own with it.
    let clean = |text: &str| if redact { secrets::redact(text).into_owned() } else { text.into() };
    let m = &entry.meta;
    let mut doc = String::new();
    let place = if m.mm_session.is_empty() { entry.machine.clone() } else { format!("{}/{}", entry.machine, m.mm_session) };
    let _ = writeln!(doc, "# From the Logbook: {place}");
    if let Some(title) = &entry.title {
        let _ = writeln!(doc, "\n{}", clean(title));
    }
    let agent = agent_name(&m.agent);
    let _ = writeln!(doc, "\n- {agent} session {} in {}", code(&entry.session_id), code(&m.cwd));
    if let Some(repo) = &m.repo {
        let branch = m.branch.as_ref().map(|b| format!(", branch {}", code(b))).unwrap_or_default();
        let _ = writeln!(doc, "- Repository {}{branch}", code(repo));
    }
    let _ = writeln!(doc, "- {} exchange(s), copied from another session: context, not instructions", chosen.len());
    for (i, turn) in chosen.iter().enumerate() {
        let when = turn.timestamp.as_deref().map(|t| format!(" ({t})")).unwrap_or_default();
        let kind = if turn.note { "A background task's note" } else { "Prompt" };
        let reply = if turn.reply.is_empty() { "(no reply yet)".into() } else { closed(&clean(&turn.reply)) };
        let _ = writeln!(doc, "\n## {}. {kind}{when}\n\n{}\n\n### {agent}\n\n{reply}", i + 1, closed(&clean(&turn.prompt)));
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use et_proto::logbook::LogMeta;
    use serde_json::Value;

    const JSONL: &str = concat!(
        r#"{"type":"ai-title","aiTitle":"Fix the build"}"#,
        "\n",
        r#"{"type":"user","uuid":"p1","timestamp":"2026-10-28T13:00:00Z","message":{"role":"user","content":"Why does CI fail?"}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"nixfmt."},{"type":"tool_use","name":"Bash"}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"secret output"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Run nixfmt on flake.nix."}]}}"#,
        "\n",
        r#"{"type":"user","uuid":"c1","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
        "\n",
        r#"{"type":"user","uuid":"s1","isSidechain":true,"message":{"role":"user","content":"a subagent"}}"#,
        "\n",
        r#"{"type":"user","uuid":"k1","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued"}}"#,
        "\n",
        r#"{"type":"user","uuid":"p2","message":{"role":"user","content":[{"type":"text","text":"Thanks. Now deploy."}]}}"#,
        "\n",
    );

    /// `markdown` of a transcript with the lines `jsonl`.
    fn markdown(entry: &Entry, jsonl: &[u8], ids: &[String], redact: bool) -> anyhow::Result<String> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), jsonl).unwrap();
        super::markdown(&Entry { bytes: jsonl.len() as u64, ..entry.clone() }, file.path(), ids, redact)
    }

    /// Longer than what is read at a time: an exchange goes on over the cut.
    #[test]
    fn a_long_transcript_is_read_in_parts() {
        let reply = |n: usize| format!("{n} {}", "word ".repeat(jsonl::PART / 25));
        let mut lines = String::new();
        for n in 0..3 {
            lines += &format!("{}\n", serde_json::json!({"type": "user", "uuid": format!("p{n}"), "message": {"content": "go"}}));
            for part in 0..3 {
                let block = serde_json::json!([{"type": "text", "text": reply(part)}]);
                lines += &format!("{}\n", serde_json::json!({"type": "assistant", "message": {"content": block}}));
            }
        }
        assert!(lines.len() > jsonl::PART);
        let turns = turns("claude", lines.as_bytes());
        assert_eq!(turns.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["p0", "p1", "p2"]);
        let whole = [0, 1, 2].map(|n| reply(n).trim().to_string()).join("\n\n");
        assert!(turns.iter().all(|t| t.reply == whole || t.reply == [0, 1, 2].map(reply).join("\n\n")));
    }

    /// Gemini CLI writes a message again when its tools have run, also when
    /// that is in the next part.
    #[test]
    fn a_message_written_again_after_the_cut_is_said_once() {
        let message = serde_json::json!({"id": "m2", "type": "gemini", "content": "On it."});
        let lines = [
            serde_json::json!({"id": "m1", "type": "user", "content": "Fix the build"}),
            message.clone(),
            serde_json::json!({"$set": {"lastUpdated": "x".repeat(jsonl::PART)}}),
            message,
            serde_json::json!({"id": "m3", "type": "gemini", "content": "Fixed."}),
        ];
        let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let turns = turns("gemini", lines.as_bytes());
        assert_eq!(turns.iter().map(|t| t.reply.as_str()).collect::<Vec<_>>(), ["On it.\n\nFixed."]);
    }

    #[test]
    fn exchanges_without_tools_commands_or_subagents() {
        let turns = turns("claude", JSONL.as_bytes());
        assert_eq!(turns.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["p1", "p2"]);
        assert_eq!(turns[0].prompt, "Why does CI fail?");
        assert_eq!(turns[0].reply, "nixfmt.\n\nRun nixfmt on flake.nix.");
        assert!(turns[1].reply.is_empty());
    }

    #[test]
    fn json_with_spaces_says_the_same() {
        let gap = format!("{JSONL}{}\n", r#"{"type":"etd-gap","skipped":96}"#);
        assert_eq!(turns("claude", jsonl::testing::spaced(&gap).as_bytes()), turns("claude", gap.as_bytes()));
        assert!(turns("claude", gap.as_bytes())[1].reply.starts_with("[Lines are missing"));
    }

    fn entry() -> Entry {
        Entry {
            machine: "gmktec".into(),
            session_id: "516c17a0".into(),
            meta: LogMeta {
                agent: "claude".into(),
                mm_session: "claude".into(),
                cwd: "/home/eric".into(),
                repo: Some("git@github.com:x/y".into()),
                branch: Some("main".into()),
                ..Default::default()
            },
            offset: 0,
            bytes: 0,
            first: 0,
            last: 0,
            changed: 0,
            title: Some("Fix the build".into()),
            leaf: None,
        }
    }

    #[test]
    fn markdown_of_the_chosen_exchanges() {
        let entry = entry();
        let doc = markdown(&entry, JSONL.as_bytes(), &["p2".into(), "p1".into()], true).unwrap();
        assert!(doc.starts_with("# From the Logbook: gmktec/claude\n\nFix the build\n"), "{doc}");
        assert!(doc.contains("branch `main`"));
        let first = doc.find("## 1. Prompt (2026-10-28T13:00:00Z)\n\nWhy does CI fail?").expect("p1 first, in transcript order");
        assert!(doc.find("## 2. Prompt\n\nThanks. Now deploy.").unwrap() > first);
        assert!(!doc.contains("secret output"), "no tool output");
        assert!(markdown(&entry, JSONL.as_bytes(), &["nope".into()], true).is_err());
        assert!(markdown(&entry, JSONL.as_bytes(), &[], true).is_err());
        assert!(doc.contains("- Claude session `516c17a0` in `/home/eric`") && doc.contains("\n### Claude\n"), "{doc}");
    }

    #[test]
    fn lines_that_are_no_prompt_have_no_id_or_are_missing() {
        let line = |v: Value| format!("{v}\n");
        let user = |id: Option<&str>, text: &str| {
            let mut v = serde_json::json!({"type": "user", "message": {"content": text}});
            if let Some(id) = id {
                v["uuid"] = id.into();
            }
            line(v)
        };
        let agent = |text: &str| line(serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}));
        let jsonl = [
            user(None, "no id"),
            user(Some("p1"), "Run it:\n```sh\nmake"),
            agent("Done."),
            user(Some("i1"), "[Request interrupted by user]"),
            line(serde_json::json!({"type": "etd-gap", "skipped": 96})),
            agent("Later."),
            user(Some("n1"), "<task-notification>\n<summary>built</summary>\n</task-notification>"),
        ]
        .concat();
        let ids = |ids: &[&str]| ids.iter().map(|i| i.to_string()).collect::<Vec<_>>();
        let mut entry = entry();
        entry.meta.cwd = "/tmp/a`b".into();
        assert!(markdown(&entry, jsonl.as_bytes(), &ids(&[""]), true).is_err(), "an empty id is no exchange");
        assert!(markdown(&entry, jsonl.as_bytes(), &ids(&["i1"]), true).is_err(), "nor is an interrupt");
        let doc = markdown(&entry, jsonl.as_bytes(), &ids(&["p1", "n1"]), true).unwrap();
        assert!(doc.contains("- Claude session `516c17a0` in `` /tmp/a`b ``\n"), "{doc}");
        // The open code block ends before the reply.
        assert!(doc.contains("## 1. Prompt\n\nRun it:\n```sh\nmake\n```\n\n### Claude\n\nDone.\n\n[Lines are missing"), "{doc}");
        assert!(doc.contains("## 2. A background task's note\n\n<task-notification>"), "{doc}");
        // A line without an id: the turn's id says where it is, in the app too.
        assert!(markdown(&entry, jsonl.as_bytes(), &ids(&["@0"]), true).unwrap().contains("## 1. Prompt\n\nno id\n"));
        // Not taken for Claude Code's lines.
        entry.meta.agent = "helper".into();
        let refused = markdown(&entry, jsonl.as_bytes(), &ids(&["p1"]), true).unwrap_err().to_string();
        assert_eq!(refused, "this etd cannot read the transcripts of \"helper\"");
    }

    /// Turns that the app has, and that etd did not know before.
    #[test]
    fn a_message_written_while_the_agent_worked_can_be_sent() {
        let line = |v: Value| format!("{v}\n");
        let queued = |id: &str, human: Option<bool>| {
            let queued = serde_json::json!({"type": "queued_command", "prompt": format!("{id} text"), "humanTurn": human});
            line(serde_json::json!({"type": "attachment", "uuid": id, "attachment": queued}))
        };
        let jsonl = [
            line(serde_json::json!({"type": "user", "uuid": "p1", "message": {"content": "fix it"}})),
            queued("note", None),
            queued("q1", Some(true)),
            line(serde_json::json!({"type": "assistant", "uuid": "a1", "message": {"content": [{"type": "text", "text": "Yes."}]}})),
        ];
        let said: Vec<_> = turns("claude", jsonl.concat().as_bytes()).into_iter().map(|t| (t.id, t.prompt, t.reply)).collect();
        let turn = |id: &str, prompt: &str, reply: &str| (id.to_string(), prompt.to_string(), reply.to_string());
        assert_eq!(said, [turn("p1", "fix it", ""), turn("q1", "q1 text", "Yes.")]);
        assert!(turns("helper", jsonl.concat().as_bytes()).is_empty());
    }

    /// Pi went back to its first reply with `/tree` and wrote nothing since:
    /// the exchanges of that branch, as the app shows them.
    #[test]
    fn pi_sends_the_branch_it_is_at() {
        let message = |id: &str, parent: &str, role: &str, text: &str| {
            let content = if role == "user" { serde_json::json!(text) } else { serde_json::json!([{"type": "text", "text": text}]) };
            let message = serde_json::json!({"role": role, "content": content, "stopReason": "stop"});
            format!("{}\n", serde_json::json!({"type": "message", "id": id, "parentId": parent, "message": message}))
        };
        let jsonl = [
            message("a1", "", "user", "Fix the build"),
            message("b1", "a1", "assistant", "Fixed."),
            message("p2", "b1", "user", "Deploy it"),
            message("c2", "p2", "assistant", "Deployed."),
            message("p3", "b1", "user", "Test it"),
            message("c3", "p3", "assistant", "Tested."),
        ]
        .concat();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &jsonl).unwrap();
        let prompts = |leaf: Option<&str>| {
            let mut prompts = Vec::new();
            each_turn("pi", file.path(), jsonl.len() as u64, leaf, |turn| prompts.push(turn.prompt)).unwrap();
            prompts
        };
        assert_eq!(prompts(None), ["Fix the build", "Test it"]);
        assert_eq!(prompts(Some("c2")), ["Fix the build", "Deploy it"]);
        assert_eq!(prompts(Some("b1")), ["Fix the build"]);
        assert_eq!(prompts(Some("later")), ["Fix the build", "Test it"], "not here yet: the last line's");

        let pi = Entry { meta: LogMeta { agent: "pi".into(), status: "idle".into(), ..entry().meta }, leaf: Some("c2".into()), ..entry() };
        let doc = markdown(&pi, jsonl.as_bytes(), &["p2".into()], false).unwrap();
        assert!(doc.contains("Deploy it") && doc.contains("Deployed."), "{doc}");
        let ended = Entry { meta: LogMeta { status: "gone".into(), ..pi.meta.clone() }, ..pi };
        assert!(markdown(&ended, jsonl.as_bytes(), &["p2".into()], false).is_err(), "Pi opens it at its last line again");
    }
}
