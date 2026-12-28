//! `LogOverview` (et-ios docs/PLAN-logbook-v2.md §4.5, package A1): for each
//! transcript on the archive, a headline, the last prompt, the first line of
//! the last reply, and counts, so the apps show what a session does without
//! a model.
//!
//! Each transcript is read once: `overview.json` keeps how far it is read
//! and what was found, and the next ask reads only the new lines.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use et_proto::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::warn;

use super::ask::Asking;
use super::jsonl::{self, Kind, Reading};
use super::store::{Entry, Store};
use super::{on_an_archive, page};
use crate::config::{self, Paths};
use crate::server::State;
use crate::text::{cut, span};

/// Longest `asked` / `said`.
const LINE: usize = 200;
/// Longest headline made from a prompt or a digest.
const HEADLINE: usize = 100;

/// What one transcript's lines say, as far as they are read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    /// Read up to here in the archive's copy.
    offset: u64,
    first_prompt: Option<String>,
    asked: Option<String>,
    said: Option<String>,
    prompts: u32,
    /// The question it waits with.
    #[serde(default)]
    asking: Asking,
    #[serde(default)]
    reading: Reading,
    /// `READS` when these lines were read.
    #[serde(default)]
    reads: u32,
}

/// Goes up when `Seen` finds more in the same lines: live transcripts are
/// then read again (1: `ask`; 2: Board #265; 3: `asking`; 4: `Event::queued`).
const READS: u32 = 4;

/// One transcript in the `Overview` JSON (§4.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// `machine/session id`.
    pub key: String,
    pub agent: String,
    pub machine: String,
    /// The manymux session; empty if not known.
    pub mm: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
    /// `digest`, `title` or `prompt`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline_from: Option<String>,
    /// The first line of the last prompt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<String>,
    /// The first line of the agent's last text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    /// The question the agent waits with, and the id of that message, for
    /// `Answer` (ask.rs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    /// "Yes" answers it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_yes: bool,
    /// `busy`, `idle` or `gone`.
    pub state: String,
    pub prompts: u32,
    /// Ended with fewer than 2 prompts: the apps hide it.
    pub trivial: bool,
    /// Signal kind → count (signals.rs); `{}` when there is none.
    pub friction: BTreeMap<String, u32>,
    pub first: u64,
    pub last: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Overview {
    pub sessions: Vec<Session>,
}

fn cache_path(logbook: &Path) -> PathBuf {
    logbook.join("overview.json")
}

/// The first line of `text` that says something (not only an XML-like tag,
/// as a paste's wrapper), on one line, at most `max` characters.
fn one_line(text: &str, max: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty() && !(l.starts_with('<') && l.ends_with('>')))?;
    Some(cut(line, max))
}

impl Seen {
    /// Takes in whole lines of `agent`'s transcript.
    fn read(&mut self, agent: &str, jsonl: &[u8]) {
        let mut reading = std::mem::take(&mut self.reading);
        for event in reading.events(agent, jsonl) {
            self.asking.follow(&event);
            if event.aside() {
                continue;
            }
            let text = event.text();
            match event.kind {
                Kind::User if event.is_prompt() => {
                    self.prompts += 1;
                    self.asked = one_line(&text, LINE);
                    if self.first_prompt.is_none() {
                        self.first_prompt = one_line(&text, HEADLINE);
                    }
                }
                Kind::Assistant => {
                    if let Some(said) = one_line(&text, LINE) {
                        self.said = Some(said);
                    }
                }
                _ => {}
            }
        }
        self.reading = reading;
    }
}

/// What the end of the branch at `leaf` of `agent`'s transcript `file` says;
/// None when `leaf` is not in it.
fn on_branch(agent: &str, file: &Path, leaf: &str) -> Option<Seen> {
    let lines = super::pi::branch_tail(file, leaf, super::ask::TAIL).ok().filter(|lines| !lines.is_empty())?;
    let mut seen = Seen::default();
    seen.read(agent, &lines);
    Some(seen)
}

/// The digest's "Goal:" line (watcher stage 1), if the report made one.
fn goals(logbook: &Path) -> BTreeMap<String, String> {
    let path = logbook.join("watcher").join("digests.json");
    let all: BTreeMap<String, Value> = config::read_json(&path).ok().flatten().unwrap_or_default();
    all.into_iter()
        .filter_map(|(key, digest)| {
            let text = digest.get("text")?.as_str()?;
            let goal = text.lines().find_map(|l| l.trim().strip_prefix("Goal:"))?.trim();
            Some((key, cut(goal, HEADLINE))).filter(|(_, g)| !g.is_empty())
        })
        .collect()
}

/// Reads what is new in each transcript, then makes the overview.
fn build(logbook: &Path, entries: &[(Entry, PathBuf)]) -> anyhow::Result<Overview> {
    let path = cache_path(logbook);
    // The cache is also read and written by `etd` CLI commands.
    let _file = config::FileLock::take(&path)?;
    let mut cache: BTreeMap<String, Seen> = config::read_json(&path)
        .unwrap_or_else(|e| {
            warn!("logbook overview: {e:#}; reading all transcripts again");
            None
        })
        .unwrap_or_default();
    let goals = goals(logbook);
    let signals = super::signals::scan(logbook, entries)?;
    let mut changed = false;
    let mut sessions = Vec::with_capacity(entries.len());
    for (e, file) in entries {
        let key = e.key();
        let seen = cache.entry(key.clone()).or_default();
        let live = e.meta.status != "gone";
        // The archive's copy is new (not the one read before), or read by
        // an etd that did not look for all of this.
        if seen.offset > e.bytes || (live && seen.reads < READS) {
            *seen = Seen { reads: READS, ..Default::default() };
        }
        let before = seen.offset;
        seen.offset = jsonl::read_on(file, before, e.bytes, |_, lines| seen.read(&e.meta.agent, lines))?;
        changed |= seen.offset != before;
        // Pi is at another entry than its last line's (`/tree`): what that
        // branch asks and says.
        let branch = e.leaf().and_then(|leaf| on_branch(&e.meta.agent, file, leaf));
        let at = branch.as_ref().unwrap_or(seen);
        let (headline, from) = match (goals.get(&key), &e.title, &seen.first_prompt) {
            (Some(goal), _, _) => (Some(goal.clone()), Some("digest")),
            (None, Some(title), _) => (Some(title.clone()), Some("title")),
            (None, None, Some(prompt)) => (Some(prompt.clone()), Some("prompt")),
            _ => (None, None),
        };
        let ask = at.asking.ask.clone().filter(|_| live);
        let friction = signals.get(&key).map(|s| super::signals::counts(s)).unwrap_or_default();
        sessions.push(Session {
            key,
            agent: if e.meta.agent.is_empty() { "claude".into() } else { e.meta.agent.clone() },
            machine: e.machine.clone(),
            mm: e.meta.mm_session.clone(),
            headline,
            headline_from: from.map(String::from),
            asked: at.asked.clone(),
            said: at.said.clone(),
            ask: ask.as_ref().map(|a| a.text.clone()),
            ask_id: ask.as_ref().map(|a| a.id.clone()),
            ask_yes: ask.is_some_and(|a| a.yes),
            state: e.meta.status.clone(),
            prompts: seen.prompts,
            trivial: e.meta.status == "gone" && seen.prompts < 2,
            friction,
            first: e.first,
            last: e.last,
        });
    }
    if changed {
        config::write_json(&path, &cache)?;
    }
    sessions.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.key.cmp(&b.key)));
    Ok(Overview { sessions })
}

/// One build at a time: they share `overview.json`.
async fn overview(logbook: PathBuf, entries: Vec<(Entry, PathBuf)>) -> anyhow::Result<Overview> {
    static BUSY: OnceLock<Mutex<()>> = OnceLock::new();
    let _one = BUSY.get_or_init(|| Mutex::new(())).lock().await;
    tokio::task::spawn_blocking(move || build(&logbook, &entries)).await?
}

/// `LogOverview { since }`: `Overview { json }`.
pub async fn serve(state: &State, since: u64) -> Response {
    let made = async {
        on_an_archive(state.paths())?;
        let all = overview(state.paths().logbook(), super::transcripts(state, since).await?).await?;
        anyhow::Ok(Overview { sessions: page::newest(all.sessions, "sessions", |s| s.last)? })
    };
    super::answer(made.await, |json| Response::Overview { json })
}

/// A page of it (`LogPage`), by key. Only the page's transcripts are read.
pub(super) async fn on_a_page(state: &State, since: u64, after: &str, limit: u32) -> anyhow::Result<(Overview, Option<String>)> {
    let mut entries = super::transcripts(state, since).await?;
    entries.retain(|(e, _)| e.key().as_str() > after);
    // One more, which says that there is another page.
    entries.truncate(page::most(limit) + 1);
    let mut sessions = overview(state.paths().logbook(), entries).await?.sessions;
    sessions.sort_by(|a, b| a.key.cmp(&b.key));
    let (sessions, next) = page::first(sessions, limit, |s| s.key.clone())?;
    Ok((Overview { sessions }, next))
}

/// Forgets the transcripts that are not in `keys` (all on the archive).
pub(super) fn forget(logbook: &Path, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
    super::forget::<Seen>(&cache_path(logbook), keys)
}

/// `etd logbook overview [--json]`.
pub async fn cli(paths: &Paths, json: bool) -> anyhow::Result<()> {
    on_an_archive(paths)?;
    let logbook = paths.logbook();
    let entries = Store::read_transcripts(&logbook)?;
    let overview = overview(logbook, entries).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&overview)?);
        return Ok(());
    }
    let now = config::now_secs();
    let mut hidden = 0;
    for s in &overview.sessions {
        if s.trivial {
            hidden += 1;
            continue;
        }
        let dot = match s.state.as_str() {
            "busy" => "●",
            "idle" => "○",
            _ => " ",
        };
        let mut out =
            format!("{dot} {}  {} · {}", s.headline.as_deref().unwrap_or("(no prompt yet)"), s.machine, span(now.saturating_sub(s.last)));
        if let Some(asked) = &s.asked {
            let _ = write!(out, "\n    You: {}", cut(asked, 100));
        }
        if let Some(said) = &s.said {
            let _ = write!(out, "\n    {}: {}", s.agent, cut(said, 100));
        }
        println!("{out}");
    }
    if hidden > 0 {
        println!("({hidden} ended with fewer than 2 prompts; --json shows them)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> String {
        serde_json::json!({"type":"user","uuid":"u","message":{"role":"user","content":text}}).to_string()
    }

    fn assistant(text: &str) -> String {
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":text}]}}).to_string()
    }

    fn tool_result() -> String {
        serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}})
            .to_string()
    }

    fn jsonl(lines: &[String]) -> Vec<u8> {
        lines.iter().flat_map(|l| format!("{l}\n").into_bytes()).collect()
    }

    #[test]
    fn prompts_and_replies_not_commands_or_notes() {
        let mut seen = Seen::default();
        seen.read(
            "claude",
            &jsonl(&[
                user("<command-name>/clear</command-name>"),
                user("fix the login\nmore detail"),
                assistant("Looking.\nSecond line."),
                tool_result(),
                user("[Request interrupted by user]"),
                user("<task-notification>\n<status>completed</status>"),
                user("<pasted_content id=\"ab\">\nrun the tests\n</pasted_content id=\"ab\">"),
                assistant("All 12 tests pass."),
                serde_json::json!({"type":"user","isMeta":true,"message":{"content":"meta"}}).to_string(),
            ]),
        );
        assert_eq!(seen.prompts, 2);
        // Written while the agent worked; and the same line for a task's note.
        let queued = |attachment: Value| serde_json::json!({"type": "attachment", "uuid": "q", "attachment": attachment}).to_string();
        let mut more = seen.clone();
        more.read(
            "claude",
            &jsonl(&[
                queued(serde_json::json!({"type": "queued_command", "humanTurn": true, "prompt": "and lint"})),
                queued(serde_json::json!({"type": "queued_command", "prompt": "<task-notification>done</task-notification>"})),
            ]),
        );
        assert_eq!((more.prompts, more.asked.as_deref()), (3, Some("and lint")));
        assert_eq!(seen.first_prompt.as_deref(), Some("fix the login"));
        assert_eq!(seen.asked.as_deref(), Some("run the tests"));
        assert_eq!(seen.said.as_deref(), Some("All 12 tests pass."));
    }

    #[test]
    fn json_with_spaces_says_the_same() {
        let mut asks: Value = serde_json::from_str(&assistant("Should I push?")).unwrap();
        asks["uuid"] = "a1".into();
        asks["message"]["stop_reason"] = "end_turn".into();
        let lines = [user("fix it"), user("<command-name>/clear</command-name>"), tool_result(), asks.to_string()].join("\n");
        let read = |lines: &str| {
            let mut seen = Seen::default();
            seen.read("claude", lines.as_bytes());
            seen
        };
        let seen = read(&lines);
        assert_eq!((seen.prompts, seen.asking.ask.is_some()), (1, true));
        assert_eq!(read(&jsonl::testing::spaced(&lines)), seen);
    }

    #[test]
    fn a_question_before_a_gap_does_not_wait() {
        let mut asks: Value = serde_json::from_str(&assistant("Should I push?")).unwrap();
        asks["uuid"] = "a1".into();
        asks["message"]["stop_reason"] = "end_turn".into();
        let mut seen = Seen::default();
        seen.read("claude", &jsonl(&[user("fix it"), asks.to_string()]));
        assert_eq!(seen.asking.ask.as_ref().map(|a| a.text.as_str()), Some("Should I push?"));
        // Paused, then recorded again: nobody knows what was said between.
        seen.read("claude", &jsonl(&[r#"{"type":"etd-gap","skipped":96}"#.to_string()]));
        assert_eq!(seen.asking.ask, None);
        assert_eq!(seen.prompts, 1);
    }

    fn entry(session_id: &str, status: &str, bytes: u64, title: Option<&str>) -> Entry {
        Entry {
            machine: "gmktec".into(),
            session_id: session_id.into(),
            meta: et_proto::logbook::LogMeta {
                agent: "claude".into(),
                mm_session: "claude".into(),
                status: status.into(),
                ..Default::default()
            },
            offset: bytes,
            bytes,
            first: 100,
            last: 200,
            changed: 200,
            title: title.map(String::from),
            leaf: None,
        }
    }

    #[test]
    fn headline_from_digest_then_title_then_prompt_and_reads_only_new_lines() {
        let dir = tempfile::tempdir().unwrap();
        let logbook = dir.path();
        let file = logbook.join("a.jsonl");
        let mut lines = vec![user("first prompt"), assistant("ok")];
        std::fs::write(&file, jsonl(&lines)).unwrap();
        let size = |f: &Path| std::fs::metadata(f).unwrap().len();

        let one = build(logbook, &[(entry("a", "busy", size(&file), None), file.clone())]).unwrap();
        let s = &one.sessions[0];
        assert_eq!((s.headline.as_deref(), s.headline_from.as_deref()), (Some("first prompt"), Some("prompt")));
        assert_eq!((s.prompts, s.trivial), (1, false), "a live session is never trivial");
        assert_eq!(s.key, "gmktec/a");

        // More lines: only they are read (the cache has the first prompt).
        lines.push(user("second prompt"));
        lines.push(assistant("done"));
        std::fs::write(&file, jsonl(&lines)).unwrap();
        let cached: BTreeMap<String, Seen> = config::read_json(&cache_path(logbook)).unwrap().unwrap();
        assert_eq!(cached["gmktec/a"].prompts, 1);
        let two = build(logbook, &[(entry("a", "gone", size(&file), Some("Login fix")), file.clone())]).unwrap();
        let s = &two.sessions[0];
        assert_eq!((s.headline.as_deref(), s.headline_from.as_deref()), (Some("Login fix"), Some("title")));
        assert_eq!((s.prompts, s.asked.as_deref(), s.said.as_deref()), (2, Some("second prompt"), Some("done")));

        std::fs::create_dir_all(logbook.join("watcher")).unwrap();
        let digests = serde_json::json!({"gmktec/a": {"offset": 1, "at": 1, "text": "Goal: Fix the login page.\nDone: x\nOpen: y\nBlocked: nothing"}});
        std::fs::write(logbook.join("watcher/digests.json"), digests.to_string()).unwrap();
        let three = build(logbook, &[(entry("a", "gone", size(&file), Some("Login fix")), file.clone())]).unwrap();
        assert_eq!(three.sessions[0].headline.as_deref(), Some("Fix the login page."));
        assert_eq!(three.sessions[0].headline_from.as_deref(), Some("digest"));
    }

    #[test]
    fn an_ended_session_with_one_prompt_is_trivial() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("b.jsonl");
        std::fs::write(&file, jsonl(&[user("status?"), assistant("all good")])).unwrap();
        let bytes = std::fs::metadata(&file).unwrap().len();
        let o = build(dir.path(), &[(entry("b", "gone", bytes, None), file)]).unwrap();
        assert!(o.sessions[0].trivial);
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["sessions"][0]["friction"], serde_json::json!({}), "no signals: an empty object");
    }

    /// Pi went back to a reply that asks, with `/tree`, and wrote nothing
    /// since: that question waits.
    #[test]
    fn pis_question_on_the_branch_it_is_at() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pi.jsonl");
        let message = |id: &str, parent: &str, role: &str, text: &str| {
            let content = if role == "user" { serde_json::json!(text) } else { serde_json::json!([{"type": "text", "text": text}]) };
            let message = serde_json::json!({"role": role, "content": content, "stopReason": "stop"});
            format!("{}\n", serde_json::json!({"type": "message", "id": id, "parentId": parent, "message": message}))
        };
        let lines = [
            message("a1", "", "user", "Fix the build"),
            message("b1", "a1", "assistant", "Fixed. Shall I deploy it?"),
            message("p2", "b1", "user", "Test it first"),
            message("c2", "p2", "assistant", "Tested."),
        ];
        std::fs::write(&file, lines.concat()).unwrap();
        let pi = |status: &str, leaf: Option<&str>| {
            let mut e = entry("p", status, lines.concat().len() as u64, None);
            (e.meta.agent, e.leaf) = ("pi".into(), leaf.map(String::from));
            let o = build(dir.path(), &[(e, file.clone())]).unwrap();
            let s = o.sessions[0].clone();
            (s.asked, s.said, s.ask_id)
        };
        let last = (Some("Test it first".to_string()), Some("Tested.".to_string()), None);
        assert_eq!(pi("idle", None), last);
        assert_eq!(pi("idle", Some("b1")), (Some("Fix the build".into()), Some("Fixed. Shall I deploy it?".into()), Some("b1".into())));
        assert_eq!(pi("idle", Some("later")), last, "not here yet: the last line's");
    }
}
