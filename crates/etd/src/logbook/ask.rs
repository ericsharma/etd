//! What an agent asks its owner (et-ios docs/PLAN-focus.md §3.4, §4): the
//! question its last reply ends with, while nobody answered it.
//!
//! One reading of a transcript for all users of it: the overview (Home in
//! the apps), the push, and the check before an answer is typed.
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use et_proto::logbook::Ask;
use serde_json::Value;

/// Longest `Ask::text`.
const LONGEST: usize = 300;
/// How much of a transcript's end `waiting` reads.
const TAIL: u64 = 1024 * 1024;

/// Takes in one transcript line. A turn ends with an assistant text whose
/// `stop_reason` is `end_turn`; any line of a turn after it (the owner's
/// prompt, a background task's note, a tool) means the agent has moved on.
pub fn follow(ask: &mut Option<Ask>, entry: &Value) {
    let flag = |name: &str| entry.get(name).and_then(Value::as_bool) == Some(true);
    if flag("isSidechain") {
        return;
    }
    let text = || super::send::text_of(entry.pointer("/message/content").unwrap_or(&Value::Null));
    match entry.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            let ended = entry.pointer("/message/stop_reason").and_then(Value::as_str) == Some("end_turn");
            let id = entry.get("uuid").and_then(Value::as_str).filter(|_| ended);
            *ask = id.and_then(|id| question(&text()).map(|(text, yes)| Ask { id: id.into(), text, yes }));
        }
        // A slash command and its output do not answer anything.
        Some("user") if !flag("isMeta") && !["<command-", "<local-command"].iter().any(|p| text().starts_with(p)) => *ask = None,
        // Lines are missing here (the session was not recorded).
        Some("etd-gap") => *ask = None,
        _ => {}
    }
}

/// The question that waits at the end of a transcript, now.
pub fn waiting(transcript: &Path) -> std::io::Result<Option<Ask>> {
    let mut file = File::open(transcript)?;
    let from = file.metadata()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut ask = None;
    // Not at the start of the file: the first line is only a part.
    for line in bytes.split(|&b| b == b'\n').skip(usize::from(from > 0)) {
        if let Ok(entry) = serde_json::from_slice::<Value>(line) {
            follow(&mut ask, &entry);
        }
    }
    Ok(ask)
}

/// The question a reply ends with, and whether "Yes" answers it. It is in
/// one of the last two lines: "My pick is yes." or "Next: …" can follow it.
pub fn question(reply: &str) -> Option<(String, bool)> {
    let lines = prose(reply);
    let tail: Vec<Vec<String>> = lines[lines.len().saturating_sub(2)..].iter().map(|l| sentences(l)).collect();
    let all: Vec<&String> = tail.iter().flatten().collect();
    let asked: Vec<&str> = all
        .iter()
        .enumerate()
        // With more text after it, only one that speaks to the owner:
        // "Why did it fail? The disk was full." asks nothing.
        .filter(|&(i, s)| is_question(s) && (all[i..].iter().all(|s| is_question(s)) || to_the_owner(s) || wants_a_reply(&all[i + 1..])))
        .map(|(_, s)| s.as_str())
        .collect();
    let yes = matches!(asked[..], [one] if yes_answers(one));
    (!asked.is_empty()).then(|| (cut(&asked.join(" "), LONGEST), yes))
}

/// The reply's lines without code, quotes, tables and Markdown's marks.
fn prose(text: &str) -> Vec<String> {
    let mut code = false;
    let mut lines = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with("```") || line.starts_with("~~~") {
            code = !code;
        } else if !code && !line.is_empty() && !line.starts_with(['>', '|']) {
            let line = line.trim_start_matches(['#', '-', '*', '•', ' ']);
            let line = plain_links(&line.replace("**", "").replace('`', ""));
            if !line.is_empty() {
                lines.push(line);
            }
        }
    }
    lines
}

/// `[text](url)` → `text`.
fn plain_links(line: &str) -> String {
    let (mut out, mut rest) = (String::new(), line);
    while let Some(middle) = rest.find("](") {
        let url = &rest[middle + 2..];
        let (Some(open), Some(close)) = (rest[..middle].rfind('['), link_end(url)) else { break };
        out.push_str(&rest[..open]);
        out.push_str(&rest[open + 1..middle]);
        rest = &url[close + 1..];
    }
    out + rest
}

/// Where the `)` of a link is: its URL can have pairs of its own
/// (`…/wiki/Rust_(language)`).
fn link_end(url: &str) -> Option<usize> {
    let mut open = 0;
    for (i, c) in url.char_indices() {
        match c {
            '(' => open += 1,
            ')' if open == 0 => return Some(i),
            ')' => open -= 1,
            // Not a pair: the first `)` was the end.
            c if c.is_whitespace() && open > 0 => break,
            _ => {}
        }
    }
    url.find(')')
}

/// Closing marks after a sentence's end.
const CLOSERS: [char; 6] = [')', '"', '\'', '”', '’', '_'];

fn sentences(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let (mut out, mut from) = (Vec::new(), 0);
    for i in 0..chars.len() {
        if !matches!(chars[i], '.' | '?' | '!') {
            continue;
        }
        let mut end = i + 1;
        while end < chars.len() && CLOSERS.contains(&chars[end]) {
            end += 1;
        }
        // "0.0.37", "a.rs", a link's "?x=1": not an end. Nor "e.g. this".
        let next = chars[end..].iter().find(|c| !c.is_whitespace());
        let ends = match next {
            None => true,
            Some(next) => chars[end].is_whitespace() && (chars[i] != '.' || !next.is_lowercase()),
        };
        if ends && end > from {
            out.push(chars[from..end].iter().collect::<String>().trim().to_string());
            from = end;
        }
    }
    let rest = chars[from..].iter().collect::<String>().trim().to_string();
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

fn is_question(sentence: &str) -> bool {
    sentence.trim_end_matches(CLOSERS).ends_with('?')
}

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).map(str::to_lowercase)
}

fn to_the_owner(sentence: &str) -> bool {
    words(sentence).any(|w| matches!(w.as_str(), "i" | "me" | "my" | "you" | "your" | "we" | "us"))
}

/// "Is it on? If not, tell me."
fn wants_a_reply(after: &[&String]) -> bool {
    after.iter().any(|s| s.to_lowercase().contains("tell me"))
}

/// "Want me to deploy?" yes; "A or B?", "Which one?", "Can you paste it?" no.
fn yes_answers(question: &str) -> bool {
    if asks_more(question) {
        return false;
    }
    match question.rsplit_once(": ") {
        // "Separately: want me to …?" and "Want me to delete these: a, b?"
        Some((_, last)) => offers(last) || offers(question),
        None => offers(question),
    }
}

/// A word that asks for more than yes; also "what's".
fn is_open(word: &str) -> bool {
    const OPEN: [&str; 9] = ["which", "what", "where", "when", "how", "who", "whose", "why", "whom"];
    OPEN.contains(&word.split('\'').next().unwrap_or_default())
}

/// A later part of the question asks for more than yes: "Is this a bug, and
/// which file?". Not each open word does: "Want me to find out why it fails?"
fn asks_more(question: &str) -> bool {
    const BEFORE: [&str; 11] = ["on", "in", "at", "to", "for", "from", "with", "by", "of", "under", "about"];
    let question = question.replace('’', "'").replace(" and ", ", ").replace(" but ", ", ");
    question.split([',', ';', ':', '(', '–', '—']).skip(1).any(|part| {
        // "and which file", "and in which file".
        let mut words = words(part).skip_while(|w| w == "and" || w == "but").take(2);
        let (first, second) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        is_open(&first) || (BEFORE.contains(&first.as_str()) && is_open(&second))
    })
}

fn offers(question: &str) -> bool {
    let words: Vec<String> = words(question).collect();
    if words.iter().any(|w| w == "or") {
        return false;
    }
    const OFFERS: [&[&str]; 14] = [
        &["want", "me", "to"],
        &["do", "you", "want"],
        &["would", "you", "like"],
        &["should", "i"],
        &["shall", "i"],
        &["should", "we"],
        &["shall", "we"],
        &["may", "i"],
        &["can", "i"],
        &["could", "i"],
        &["ok", "to"],
        &["okay", "to"],
        &["ok", "if"],
        &["ready", "for"],
    ];
    let offer =
        (0..words.len()).find(|&i| OFFERS.iter().any(|o| words[i..].iter().map(String::as_str).take(o.len()).eq(o.iter().copied())));
    match offer {
        // "Which one should I render?"
        Some(at) => !words[..at].iter().any(|w| is_open(w)),
        // "Do you know which file it is?"
        None if ["know", "remember"].iter().any(|w| words.starts_with(&["do", "you", w].map(String::from))) => {
            !words.iter().any(|w| is_open(w))
        }
        None => {
            // "Start with option 1?" is an offer too.
            const ASKS: [&str; 18] = [
                "is", "are", "was", "were", "do", "does", "did", "has", "have", "may", "should", "shall", "will", "am", "start", "go",
                "proceed", "continue",
            ];
            words.first().is_some_and(|w| ASKS.contains(&w.as_str())) && words.get(1).is_none_or(|w| w != "you" || words[0] != "will")
        }
    }
}

/// At most `max` characters, cut at a word with "…".
pub fn cut(text: &str, max: usize) -> String {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        return text;
    }
    let head: String = text.chars().take(max - 1).collect();
    let head = match head.rfind(' ') {
        Some(at) if head[..at].chars().count() > max / 2 => &head[..at],
        _ => &head,
    };
    format!("{}…", head.trim_end_matches([',', ';', ':', '.', ' ']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asks(reply: &str) -> Option<(String, bool)> {
        question(reply)
    }

    #[test]
    fn yes_only_where_yes_is_an_answer() {
        for reply in [
            "Step 1 is done.\n\nWant me to update etd to 0.0.36 on mac-mini, and then on the Air if that works?",
            "Separately: the installer ends its own session. Want me to fix that next (a warning plus a restart)?",
            "The question from my last message still stands: should I start the update now?",
            "Should I release etd 0.0.35 with this fix? My pick is yes, so the next Mac works.\nNext: run step 1 on the M6.",
            "**May the old container be deleted after 2026-12-25?**",
            "Do you want me to run `deploy` on trigkey now?\n```sh\ndeploy\n```",
            "Is `etd` in that list?",
            "Is `etd` in that list? If not, tell me, because then the fix is in etd.",
            "Start with option 1?",
            "Want me to delete the three old items on mac-mini: ~/.cache/uv, ~/etd/target and ~/x/target?",
            "Want me to find out why CI fails, and fix it?",
            "Is that what you want?",
            "Should I tell you when it's done?",
        ] {
            let (_, yes) = asks(reply).unwrap_or_else(|| panic!("no question in {reply:?}"));
            assert!(yes, "{reply}");
        }
        for reply in [
            "Should I leave task #55 with gmktec, or stop it there?",
            "Which number should I render? My pick is 1.",
            "Where should I get the current etd?",
            "Can you paste the first failing line?",
            "Does this look right? Should I deploy it?",
            "What next?",
            "Want me to do one of these: the icons, the tests, or the docs?",
            "Is the plan clear: which step should I do first?",
            "Is this a bug, and which file?",
            "Is this a bug and in which file is it?",
            "Want me to fix it, and what's the branch?",
            "Should I deploy it now — and where?",
            "Do you know which file it is?",
        ] {
            let (_, yes) = asks(reply).unwrap_or_else(|| panic!("no question in {reply:?}"));
            assert!(!yes, "{reply}");
        }
    }

    #[test]
    fn no_question() {
        for reply in [
            "",
            "All 12 tests pass.",
            "Why did it fail? The disk was full.",
            "- [A page](https://example.com/thread?id=2)\n- https://example.com/a?b=c",
            "Should I go on?\n\nYou said yes, so I did.\n\nIt works.",
            "The mail I drafted:\n> Could you call me?",
            "```sh\n# ready?\n```",
            "| Question | Should I? |",
        ] {
            assert_eq!(asks(reply), None, "{reply}");
        }
    }

    #[test]
    fn the_text_is_the_question_alone() {
        let text = |reply: &str| asks(reply).unwrap().0;
        assert_eq!(
            text("etd 0.0.37 is out. Want me to put `etd` 0.0.37 (e.g. from [the release](https://x.y/z?a=b)) on the Air?"),
            "Want me to put etd 0.0.37 (e.g. from the release) on the Air?"
        );
        assert_eq!(
            text("Should I link [Rust](https://en.wikipedia.org/wiki/Rust_(language)) (the [Go](https://x.y/Go_(game)) page too)?"),
            "Should I link Rust (the Go page too)?"
        );
        assert_eq!(text("Should I read [a](https://x.y/a(b) first (today)?"), "Should I read a first (today)?");
        assert_eq!(text("Does it look right? Should I deploy it?"), "Does it look right? Should I deploy it?");
        assert!(text(&format!("Want me to {}?", "go on and ".repeat(60))).chars().count() <= LONGEST);
    }

    fn line(kind: &str, stop: Option<&str>, content: Value) -> Value {
        json!({"type": kind, "uuid": "u1", "message": {"stop_reason": stop, "content": content}})
    }

    #[test]
    fn a_question_waits_until_the_next_turn() {
        let asks = line("assistant", Some("end_turn"), json!([{"type": "text", "text": "Done. Should I push?"}]));
        let mut ask = None;
        follow(&mut ask, &asks);
        assert_eq!(ask, Some(Ask { id: "u1".into(), text: "Should I push?".into(), yes: true }));
        // These do not answer it.
        let mut side = line("user", None, json!("a subagent"));
        side["isSidechain"] = true.into();
        let mut meta = line("user", None, json!("Caveat: …"));
        meta["isMeta"] = true.into();
        for entry in [side, meta, line("user", None, json!("<command-name>/usage</command-name>")), json!({"type": "system"})] {
            follow(&mut ask, &entry);
            assert!(ask.is_some(), "{entry}");
        }
        // These do: the agent works again.
        for entry in [
            json!({"type": "etd-gap", "skipped": 96}),
            line("user", None, json!("yes")),
            line("user", None, json!("<task-notification>done</task-notification>")),
            line("user", None, json!([{"type": "tool_result", "content": "ok"}])),
            line("assistant", Some("tool_use"), json!([{"type": "text", "text": "Should I look first?"}])),
            line("assistant", Some("end_turn"), json!([{"type": "text", "text": "Pushed."}])),
        ] {
            follow(&mut ask, &asks);
            follow(&mut ask, &entry);
            assert_eq!(ask, None, "{entry}");
        }
    }

    #[test]
    fn waiting_reads_the_end_of_a_long_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let filler = line("user", None, json!("x".repeat(3000))).to_string() + "\n";
        let asks = line("assistant", Some("end_turn"), json!([{"type": "text", "text": "Shall I go on?"}])).to_string() + "\n";
        std::fs::write(&path, filler.repeat(500) + &asks).unwrap();
        assert_eq!(waiting(&path).unwrap().unwrap().text, "Shall I go on?");
        // Half a line (being written) changes nothing.
        std::fs::write(&path, format!("{asks}{{\"type\":\"us")).unwrap();
        assert!(waiting(&path).unwrap().is_some());
        std::fs::write(&path, format!("{asks}{filler}")).unwrap();
        assert!(waiting(&path).unwrap().is_none());
    }
}
