//! `LogSearch` (Board #431): full-text search in what people and agents said,
//! for the app's Archive. It answers turns, each by the id that the app has
//! for it, with a short piece of its text.
//!
//! The index is a file of its own next to the others, `search.db` (SQLite's
//! FTS5): a copy of what the transcripts say, never a source. It is brought up
//! to date at each search, from where the last one ended. A broken one, or one
//! of another `VERSION`, is deleted and made again from the transcripts.
use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{ensure, Context};
use et_proto::time::parse_time;
use et_proto::Response;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use super::jsonl::{self, Agent, Content, Turn, Turns, LEADING};
use super::on_an_archive;
use super::store::Entry;
use crate::server::State;

/// Goes up when the tables change, or when the same lines give other rows:
/// the index is then made again.
const VERSION: i64 = 1;
/// Hits on a page: when the asker does not say, and at most.
const HITS: usize = 50;
const MOST: usize = 200;
/// The longest query in bytes, and the words of it that count.
const QUERY: usize = 1000;
const WORDS: usize = 16;
/// Characters of a snippet, and how many of them are before the first word
/// that was found.
const SNIPPET: usize = 300;
const BEFORE: usize = 100;
/// Around the words that were found, in SQLite's snippet only.
const FOUND: char = '\u{2}';
const FOUND_END: char = '\u{3}';

/// `start`: the byte of the archive's copy where the turn's prompt is.
const TABLES: &str = "
    BEGIN;
    CREATE TABLE transcripts (id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE, read INTEGER NOT NULL, leaf TEXT);
    CREATE TABLE turns (
        id INTEGER PRIMARY KEY, transcript INTEGER NOT NULL, seq INTEGER NOT NULL,
        turn TEXT NOT NULL, time INTEGER NOT NULL, start INTEGER NOT NULL,
        UNIQUE (transcript, seq));
    CREATE INDEX turn_ids ON turns (transcript, turn);
    CREATE VIRTUAL TABLE words USING fts5(prompt, said, tokenize = 'unicode61 remove_diacritics 2');
";

/// The `LogSearch` JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Found {
    /// The turns with every word of the query, the newest first.
    pub hits: Vec<Hit>,
    /// The `cursor` for the hits after these. None: there are no more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hit {
    /// `machine/session id`.
    pub key: String,
    /// The turn's id in et-transcript.
    pub turn: String,
    /// Unix seconds: when the turn began.
    pub time: u64,
    /// The text around the first word found, on one line.
    pub snippet: String,
}

/// The index of this machine's archive, opened at the first search.
#[derive(Debug, Default, Clone)]
pub(crate) struct Search(Arc<Mutex<Option<Connection>>>);

impl Search {
    /// Removes the transcripts that are not in `keys` (all on the archive).
    pub(super) fn forget(&self, logbook: &Path, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
        let path = path(logbook);
        if !path.exists() {
            return Ok(0);
        }
        with_index(&mut self.0.blocking_lock(), &path, |index| forget(index, keys))
    }
}

fn path(logbook: &Path) -> PathBuf {
    logbook.join("search.db")
}

/// `LogSearch { query, limit, cursor }`: `LogSearch { json }`.
pub async fn serve(state: &State, query: &str, limit: u32, cursor: Option<&str>) -> Response {
    super::answer(found(state, query, limit, cursor).await, |json| Response::LogSearch { json })
}

async fn found(state: &State, query: &str, limit: u32, cursor: Option<&str>) -> anyhow::Result<Found> {
    on_an_archive(state.paths())?;
    ensure!(query.len() <= QUERY, "the query is longer than {QUERY} bytes");
    let after = cursor.map(After::parse).transpose()?.unwrap_or_default();
    let Some(query) = fts(query) else { return Ok(Found::default()) };
    let path = path(&state.paths().logbook());
    // The lock goes into the thread: it is held to the end of the work, also
    // when the asker has left.
    let mut index = state.logbook().search.0.clone().lock_owned().await;
    // After the wait: what was pruned meanwhile is not in it.
    let entries = super::transcripts(state, 0).await?;
    tokio::task::spawn_blocking(move || {
        with_index(&mut index, &path, |index| {
            update(index, &entries)?;
            hits(index, &query, limit, &after)
        })
    })
    .await?
}

/// `work` with the index at `path`, which is made when there is none. A broken
/// one is made again, once.
fn with_index<T>(
    slot: &mut Option<Connection>,
    path: &Path,
    mut work: impl FnMut(&mut Connection) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut run = |slot: &mut Option<Connection>| {
        let index = match slot {
            Some(index) => index,
            None => slot.insert(open(path)?),
        };
        work(index)
    };
    match run(slot) {
        Err(e) if broken(&e) => {
            warn!("logbook search: {}: {e:#}; making it again", path.display());
            *slot = None;
            remove(path)?;
            run(slot)
        }
        done => done,
    }
}

fn broken(e: &anyhow::Error) -> bool {
    let code = e.chain().find_map(|e| e.downcast_ref::<rusqlite::Error>()?.sqlite_error_code());
    matches!(code, Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
}

fn remove(path: &Path) -> anyhow::Result<()> {
    for end in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(end);
        crate::retention::remove(Path::new(&file)).with_context(|| format!("remove {}", file.display()))?;
    }
    Ok(())
}

fn open(path: &Path) -> anyhow::Result<Connection> {
    let index = connect(path)?;
    let version: i64 = index.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == VERSION {
        return Ok(index);
    }
    drop(index);
    remove(path)?;
    let index = connect(path)?;
    index.execute_batch(&format!("{TABLES} PRAGMA user_version = {VERSION}; COMMIT;"))?;
    Ok(index)
}

fn connect(path: &Path) -> anyhow::Result<Connection> {
    // For this user only, as the transcripts; SQLite gives its other files
    // the same mode.
    std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path).with_context(|| format!("make {}", path.display()))?;
    let index = Connection::open(path)?;
    // A stop loses the last changes at most, and they are read again.
    // `secure_delete`: the text of a removed transcript is overwritten.
    index
        .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY; PRAGMA secure_delete = ON;")?;
    Ok(index)
}

/// Brings the index to what the archive has now: `entries`, all of them.
fn update(index: &mut Connection, entries: &[(Entry, PathBuf)]) -> anyhow::Result<()> {
    forget(index, &entries.iter().map(|(e, _)| e.key()).collect())?;
    let read: HashMap<String, (u64, Option<String>)> = index
        .prepare("SELECT key, read, leaf FROM transcripts")?
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<Result<_, _>>()?;
    for (e, file) in entries {
        let Some(agent) = Agent::of(&e.meta.agent) else { continue };
        let before = read.get(&e.key());
        if before.is_some_and(|(read, leaf)| *read == e.bytes && leaf.as_deref() == e.leaf()) {
            continue;
        }
        // Gemini CLI writes an earlier message again, and Pi goes to another
        // branch. A copy that got shorter is not the one that was read.
        let whole = matches!(agent, Agent::Gemini | Agent::Pi) || before.is_some_and(|(read, _)| *read > e.bytes);
        let change = index.transaction()?;
        match read_turns(&change, agent, e, file, whole) {
            Ok(()) => change.commit()?,
            // One that cannot be read does not keep the others from being found.
            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => warn!("logbook search: {}: {e:#}", file.display()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads the turns of `e` into the index: from its last one there, which can
/// have more in it now, or all again (`whole`).
fn read_turns(index: &Transaction, agent: Agent, e: &Entry, file: &Path, whole: bool) -> anyhow::Result<()> {
    index.execute("INSERT OR IGNORE INTO transcripts (key, read) VALUES (?1, 0)", [e.key()])?;
    let transcript: i64 = index.query_row("SELECT id FROM transcripts WHERE key = ?1", [e.key()], |row| row.get(0))?;
    let mut into = Rows { index, transcript, seq: 0, time: e.first, id: None };
    let mut from = 0;
    if whole {
        remove_turns(index, transcript, 0)?;
    } else {
        let last = index
            .query_row("SELECT seq, turn, start FROM turns WHERE transcript = ?1 ORDER BY seq DESC LIMIT 1", [transcript], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        if let Some((seq, id, start)) = last {
            remove_turns(index, transcript, seq)?;
            (into.seq, into.id, from) = (seq, Some(id), start);
        }
    }
    let mut turns = Turns::new(agent).without_output();
    // Pi's are known at the end only, and Gemini CLI's can change until then.
    // Both are read whole, so nothing goes on from their starts.
    let at_the_end = matches!(agent, Agent::Gemini | Agent::Pi);
    let mut start = from;
    let mut failed = None;
    let read = jsonl::read_on(file, from, e.bytes, |mut at, lines| {
        if failed.is_some() {
            return;
        }
        for line in lines.split_inclusive(|&b| b == b'\n') {
            turns.line(at, line.strip_suffix(b"\n").unwrap_or(line));
            if !at_the_end && turns.all().len() > 1 {
                failed = turns.take_finished().try_for_each(|turn| into.add(turn, start)).err();
                start = at;
            }
            at += line.len() as u64;
        }
    })
    .with_context(|| format!("read {}", file.display()))?;
    if let Some(e) = failed {
        return Err(e);
    }
    if let Some(leaf) = e.leaf().filter(|leaf| turns.has(leaf)) {
        turns.select(leaf);
    }
    turns.into_all().into_iter().try_for_each(|turn| into.add(turn, start))?;
    index.execute("UPDATE transcripts SET read = ?2, leaf = ?3 WHERE id = ?1", params![transcript, read, e.leaf()])?;
    Ok(())
}

/// Where the turns of one transcript go.
struct Rows<'a> {
    index: &'a Transaction<'a>,
    transcript: i64,
    seq: i64,
    /// The last turn's, for one that has none.
    time: u64,
    /// The id that the next turn had when it was read before: read from its
    /// own start, one that another turn has too would lose its `@place`.
    id: Option<String>,
}

impl Rows<'_> {
    /// `start`: where its prompt's line is.
    fn add(&mut self, turn: Turn, start: u64) -> anyhow::Result<()> {
        // No prompt started it, and the app has another one when it did not
        // read all (send.rs leaves it out too).
        if turn.id == LEADING {
            return Ok(());
        }
        let time = turn.time.as_deref().or_else(|| turn.parts.iter().find_map(|part| part.time.as_deref()));
        self.time = time.and_then(parse_time).unwrap_or(self.time);
        let mut id = self.id.take().unwrap_or(turn.id);
        // As et-transcript names it when it has read the one before too.
        if self.index.prepare("SELECT 1 FROM turns WHERE transcript = ?1 AND turn = ?2")?.exists(params![self.transcript, id])? {
            id = format!("{id}@{start}");
        }
        let texts = turn.parts.iter().filter_map(|part| match &part.content {
            Content::Text(text) => Some(text.as_str()),
            _ => None,
        });
        let said = texts.collect::<Vec<_>>().join("\n\n");
        self.index.prepare("INSERT INTO turns (transcript, seq, turn, time, start) VALUES (?1, ?2, ?3, ?4, ?5)")?.execute(params![
            self.transcript,
            self.seq,
            id,
            self.time,
            start
        ])?;
        self.index.prepare("INSERT INTO words (rowid, prompt, said) VALUES (?1, ?2, ?3)")?.execute(params![
            self.index.last_insert_rowid(),
            turn.prompt,
            said
        ])?;
        self.seq += 1;
        Ok(())
    }
}

/// Removes a transcript's turns from the number `seq` on.
fn remove_turns(index: &Connection, transcript: i64, seq: i64) -> rusqlite::Result<()> {
    let which = "SELECT id FROM turns WHERE transcript = ?1 AND seq >= ?2";
    index.execute(&format!("DELETE FROM words WHERE rowid IN ({which})"), [transcript, seq])?;
    index.execute("DELETE FROM turns WHERE transcript = ?1 AND seq >= ?2", [transcript, seq])?;
    Ok(())
}

/// Removes the transcripts that are not in `keys`: how many.
fn forget(index: &mut Connection, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
    let all: Vec<(i64, String)> =
        index.prepare("SELECT id, key FROM transcripts")?.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?;
    let gone: Vec<i64> = all.into_iter().filter(|(_, key)| !keys.contains(key)).map(|(id, _)| id).collect();
    if gone.is_empty() {
        return Ok(0);
    }
    let change = index.transaction()?;
    for id in &gone {
        remove_turns(&change, *id, 0)?;
        change.execute("DELETE FROM transcripts WHERE id = ?1", [id])?;
    }
    // FTS5 only marks words as deleted until it merges its parts.
    change.execute("INSERT INTO words (words) VALUES ('optimize')", [])?;
    change.commit()?;
    // Nor do they stay in the log of the changes.
    index.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    debug!("logbook search: forgot {} transcript(s)", gone.len());
    Ok(gone.len())
}

/// The query for FTS5: a turn has every word, or one that starts with it.
/// Nothing in it is FTS5's own syntax. None: it has no word.
fn fts(query: &str) -> Option<String> {
    let words = query.split(|c: char| c.is_whitespace() || c.is_control()).filter(|word| word.contains(char::is_alphanumeric));
    let words: Vec<String> = words.take(WORDS).map(|word| format!("\"{}\"*", word.replace('"', "\"\""))).collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// The last hit of a page, in the order of the hits: the newest first, then by
/// key, then the later turn. It holds also when the index was made again, and
/// a turn that is new meanwhile comes before it.
#[derive(Debug, PartialEq, Eq)]
struct After {
    time: i64,
    key: String,
    seq: i64,
}

impl Default for After {
    /// Before the first one.
    fn default() -> Self {
        Self { time: i64::MAX, key: String::new(), seq: 0 }
    }
}

impl After {
    fn parse(cursor: &str) -> anyhow::Result<Self> {
        let mut parts = cursor.splitn(3, ':');
        let mut next = || parts.next().context("not a cursor of LogSearch");
        Ok(Self {
            time: next()?.parse().context("not a cursor of LogSearch")?,
            seq: next()?.parse().context("not a cursor of LogSearch")?,
            key: next()?.into(),
        })
    }

    fn cursor(&self) -> String {
        format!("{}:{}:{}", self.time, self.seq, self.key)
    }
}

/// The page of hits after `after`.
fn hits(index: &Connection, query: &str, limit: u32, after: &After) -> anyhow::Result<Found> {
    let most = match limit {
        0 => HITS,
        n => (n as usize).min(MOST),
    };
    let mut find = index.prepare(
        "SELECT turns.id, time, key, seq, turn FROM words
         JOIN turns ON turns.id = words.rowid JOIN transcripts ON transcripts.id = transcript
         WHERE words MATCH ?1 AND (time < ?2 OR time = ?2 AND (key > ?3 OR key = ?3 AND seq < ?4))
         ORDER BY time DESC, key, seq DESC LIMIT ?5",
    )?;
    // One more, which says that there is another page.
    let mut rows: Vec<(i64, After, String)> = find
        .query_map(params![query, after.time, after.key, after.seq, most as i64 + 1], |row| {
            Ok((row.get(0)?, After { time: row.get(1)?, key: row.get(2)?, seq: row.get(3)? }, row.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    let more = rows.len() > most;
    rows.truncate(most);
    let next = rows.last().filter(|_| more).map(|(_, last, _)| last.cursor());
    // Only for the page: it reads the whole text of a turn.
    let mut snippet = index.prepare("SELECT snippet(words, -1, ?3, ?4, '…', 40) FROM words WHERE words MATCH ?1 AND rowid = ?2")?;
    let (found, end) = (FOUND.to_string(), FOUND_END.to_string());
    let hits = rows.into_iter().map(|(id, at, turn)| {
        let text: String = snippet.query_row(params![query, id, found, end], |row| row.get(0))?;
        Ok(Hit { key: at.key, turn, time: at.time as u64, snippet: one_line(&text) })
    });
    Ok(Found { hits: hits.collect::<rusqlite::Result<_>>()?, next })
}

/// SQLite's snippet on one line, without its marks. It counts words, and one
/// word can be a whole encoded file: at most `SNIPPET` characters, with the
/// first word that was found.
fn one_line(snippet: &str) -> String {
    let line = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    let found = line.chars().position(|c| c == FOUND).unwrap_or(0);
    let chars: Vec<char> = line.chars().filter(|&c| c != FOUND && c != FOUND_END).collect();
    if chars.len() <= SNIPPET {
        return chars.into_iter().collect();
    }
    let from = found.saturating_sub(BEFORE).min(chars.len() - SNIPPET);
    let to = from + SNIPPET;
    let mut cut: String = chars[from..to].iter().collect();
    if from > 0 {
        cut.insert(0, '…');
    }
    if to < chars.len() {
        cut.push('…');
    }
    cut
}

#[cfg(test)]
mod tests {
    use et_proto::logbook::LogMeta;

    use super::super::store::{Keep, Store};
    use super::*;

    const FIXTURES: [(&str, &str); 6] = [
        ("claude", include_str!("../../../et-link/tests/fixtures/transcripts/claude.jsonl")),
        ("codex", include_str!("../../../et-link/tests/fixtures/transcripts/codex.jsonl")),
        ("gemini", include_str!("../../../et-link/tests/fixtures/transcripts/gemini.jsonl")),
        ("grok", include_str!("../../../et-link/tests/fixtures/transcripts/grok.jsonl")),
        ("antigravity", include_str!("../../../et-link/tests/fixtures/transcripts/antigravity.jsonl")),
        ("pi", include_str!("../../../et-link/tests/fixtures/transcripts/pi.jsonl")),
    ];

    struct Archive {
        dir: tempfile::TempDir,
        store: Store,
        index: Option<Connection>,
    }

    impl Archive {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self { store: Store::open(dir.path()).unwrap(), dir, index: None }
        }

        fn add(&mut self, agent: &str, id: &str, lines: &str, now: u64) {
            let meta = LogMeta { agent: agent.into(), mm_session: "work".into(), status: "idle".into(), ..Default::default() };
            let offset = self.store.entry("hub", id).map_or(0, |e| e.offset);
            self.store.append("hub", id, meta, offset, lines.as_bytes(), now).unwrap();
        }

        fn with<T>(&mut self, mut work: impl FnMut(&mut Connection) -> anyhow::Result<T>) -> T {
            let entries: Vec<_> = self.store.entries().map(|e| (e.clone(), self.store.path(&e.machine, &e.session_id))).collect();
            with_index(&mut self.index, &path(self.dir.path()), |index| {
                update(index, &entries)?;
                work(index)
            })
            .unwrap()
        }

        fn page(&mut self, query: &str, limit: u32, cursor: Option<&str>) -> Found {
            let after = cursor.map(|c| After::parse(c).unwrap()).unwrap_or_default();
            let Some(query) = fts(query) else { return Found::default() };
            self.with(|index| hits(index, &query, limit, &after))
        }

        /// The turns that `query` finds.
        fn find(&mut self, query: &str) -> Vec<String> {
            self.page(query, 0, None).hits.into_iter().map(|hit| hit.turn).collect()
        }

        /// Every turn in the index: its transcript, id and texts.
        fn rows(&mut self) -> Vec<(String, String, String, String)> {
            self.with(|index| {
                let mut all = index.prepare(
                    "SELECT key, turn, prompt, said FROM turns JOIN words ON words.rowid = turns.id
                     JOIN transcripts ON transcripts.id = transcript ORDER BY key, seq",
                )?;
                let rows = all.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
        }
    }

    fn user(id: &str, second: u32, text: &str) -> String {
        let line =
            serde_json::json!({"type":"user","uuid":id,"timestamp":format!("2026-12-01T10:00:{second:02}Z"),"message":{"content":text}});
        format!("{line}\n")
    }

    fn says(text: &str) -> String {
        format!("{}\n", serde_json::json!({"type":"assistant","uuid":"a","message":{"content":[{"type":"text","text":text}]}}))
    }

    /// Read a line at a time, as they come, or all at once: the turns are
    /// those that the app has, with their last words.
    #[test]
    fn the_index_has_the_turns_of_each_agent() {
        for (agent, lines) in FIXTURES {
            let mut turns = Turns::new(Agent::of(agent).unwrap()).without_output();
            turns.read(0, lines.as_bytes());
            let want: Vec<_> = turns.all().iter().filter(|t| t.id != LEADING).map(|t| (t.id.clone(), t.prompt.clone())).collect();
            assert!(!want.is_empty(), "{agent}");

            let (mut whole, mut live) = (Archive::new(), Archive::new());
            whole.add(agent, "s", lines, 1);
            for line in lines.split_inclusive('\n') {
                live.add(agent, "s", line, 1);
                live.rows();
            }
            let rows = whole.rows();
            assert_eq!(rows.iter().map(|(_, id, prompt, _)| (id.clone(), prompt.clone())).collect::<Vec<_>>(), want, "{agent}");
            assert!(rows.iter().any(|(.., said)| !said.is_empty()), "{agent}");
            assert_eq!(live.rows(), rows, "{agent}");
        }
    }

    #[test]
    fn a_turn_has_every_word_or_one_that_starts_with_it() {
        let mut a = Archive::new();
        a.add(
            "claude",
            "s",
            &(user("u1", 1, "Fix the Café relay") + &says("The port was taken.") + &user("u2", 2, "relays: x\"y AND (z")),
            1,
        );
        assert_eq!(a.find("relay"), ["u2", "u1"], "the newest first");
        assert_eq!(a.find("cafe PORT"), ["u1"], "in the prompt and in the reply");
        assert_eq!(a.find("port missing"), [""; 0]);
        // Not the middle of a word.
        assert_eq!(a.find("elay"), [""; 0]);
        // Nothing is FTS5's syntax.
        for odd in ["x\"y", "AND (z", "relays:", "- relays *", "\0relays", "(z\" NOT\"", "prompt:nothing", "NEAR(", "\"", "* -", ""] {
            a.find(odd);
        }
        assert_eq!((a.find("x\"y AND (z"), a.find("- relays *")), (vec!["u2".to_string()], vec!["u2".to_string()]));
        assert!(fts(" - * \"").is_none());

        // A tool's output is not there, what the agent says later is.
        let result = r#"{"type":"user","uuid":"r","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"zebra"}]}}"#;
        a.add("claude", "s", &format!("{result}\n{}", says("A walrus.")), 2);
        assert_eq!((a.find("zebra"), a.find("walrus")), (vec![], vec!["u2".to_string()]));
    }

    /// Two turns with one id (Codex names lines by their time): each keeps its
    /// own, also when the second is read alone.
    #[test]
    fn an_id_that_is_there_twice_gets_its_place() {
        let (one, two, three) = (user("u", 1, "one") + &says("x"), user("u", 2, "two"), user("u", 3, "three"));
        let (at2, at3) = (one.len(), one.len() + two.len());
        let want = ["u".to_string(), format!("u@{at2}"), format!("u@{at3}")];
        let mut a = Archive::new();
        for lines in [one, two, three] {
            a.add("claude", "s", &lines, 1);
            a.rows();
        }
        assert_eq!(a.rows().into_iter().map(|(_, id, ..)| id).collect::<Vec<_>>(), want);
    }

    #[test]
    fn pages_go_on_to_the_end_while_new_turns_come() {
        let mut a = Archive::new();
        // Three transcripts with the same times.
        for id in ["s1", "s2", "s3"] {
            let lines: String = (0..4).map(|n| user(&format!("{id}-{n}"), n / 2, "again")).collect();
            a.add("claude", id, &lines, 1);
        }
        let all = a.find("again");
        assert_eq!((all.len(), &all[..3]), (12, &["s1-3", "s1-2", "s2-3"].map(String::from)[..]));
        let (mut seen, mut cursor) = (Vec::new(), None);
        loop {
            let page = a.page("again", 5, cursor.as_deref());
            assert!(!page.hits.is_empty());
            seen.extend(page.hits.into_iter().map(|hit| hit.turn));
            a.add("claude", "s2", &user("new", 59, "again"), 2);
            // The index is made again in between.
            (a.index, cursor) = (None, page.next);
            remove(&path(a.dir.path())).unwrap();
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, all);
        assert_eq!(a.page("again", u32::MAX, None).next, None);
        for bad in ["", "1", "1:2", "a:1:hub/s"] {
            assert!(After::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_pruned_transcript_leaves_nothing() {
        let mut a = Archive::new();
        a.add("claude", "old", &(user("u1", 1, "quokka") + &says("The quokka sleeps.")), 1);
        a.add("claude", "new", &user("u2", 2, "wombat"), 5_000_000);
        assert_eq!(a.find("quokka"), ["u1"]);
        let on_disk = |a: &Archive, word: &str| {
            ["", "-wal"].iter().any(|end| {
                let bytes = std::fs::read(format!("{}{end}", path(a.dir.path()).display())).unwrap_or_default();
                bytes.windows(word.len()).any(|w| w == word.as_bytes())
            })
        };
        assert!(on_disk(&a, "quokka"));

        a.store.prune(Keep { days: Some(1), gb: None }, 5_000_000).unwrap();
        let search = Search(Arc::new(Mutex::new(a.index.take())));
        assert_eq!(search.forget(a.dir.path(), &a.store.keys()).unwrap(), 1);
        assert!(!on_disk(&a, "quokka") && on_disk(&a, "wombat"));
        assert_eq!(search.forget(a.dir.path(), &a.store.keys()).unwrap(), 0);
        drop(search);
        assert_eq!((a.find("quokka"), a.find("wombat")), (vec![], vec!["u2".to_string()]));

        // A search before the clean-up does not find it either.
        a.store.prune(Keep { days: Some(1), gb: None }, 6_000_000).unwrap();
        assert!(a.find("wombat").is_empty());
        // And no index is made only to forget.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(Search::default().forget(empty.path(), &BTreeSet::new()).unwrap(), 0);
        assert!(!path(empty.path()).exists());
    }

    #[test]
    fn a_broken_index_is_made_again() {
        use std::os::unix::fs::PermissionsExt;
        let mut a = Archive::new();
        a.add("claude", "s", &user("u1", 1, "relay"), 1);
        let file = path(a.dir.path());
        std::fs::write(&file, "not a database, but long enough to look at".repeat(200)).unwrap();
        assert_eq!(a.find("relay"), ["u1"]);
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

        // Of another version, with other tables.
        a.index = None;
        remove(&file).unwrap();
        Connection::open(&file).unwrap().execute_batch("CREATE TABLE turns (x); PRAGMA user_version = 99").unwrap();
        assert_eq!(a.find("relay"), ["u1"]);

        // The archive's copy got shorter: read again from its start.
        a.add("claude", "s", &user("u2", 2, "relay two"), 2);
        assert_eq!(a.find("relay").len(), 2);
        let (mut entry, transcript) = (a.store.entry("hub", "s").unwrap().clone(), a.store.path("hub", "s"));
        entry.bytes = user("u1", 1, "relay").len() as u64;
        update(a.index.as_mut().unwrap(), &[(entry, transcript.clone())]).unwrap();
        let left = hits(a.index.as_ref().unwrap(), &fts("relay").unwrap(), 0, &After::default()).unwrap();
        assert_eq!(left.hits.len(), 1);

        // One that cannot be read does not hide the others.
        a.add("claude", "other", &user("o1", 3, "relay"), 2);
        a.add("claude", "s", &user("u3", 4, "relay three"), 3);
        std::fs::remove_file(transcript).unwrap();
        assert_eq!(a.find("relay"), ["o1", "u1"]);
    }

    #[test]
    fn a_snippet_is_short_and_has_the_word() {
        let mut a = Archive::new();
        let long = "é".repeat(5000);
        a.add("claude", "s", &user("u1", 1, &format!("{long} the\n\nneedle  is here {long}")), 1);
        let hit = a.page("needle", 0, None).hits.remove(0);
        assert!(hit.snippet.contains("the needle is here é"), "{}", hit.snippet);
        assert!(hit.snippet.starts_with('…') && hit.snippet.ends_with('…'));
        assert_eq!((hit.snippet.chars().count(), hit.key.as_str(), hit.time), (SNIPPET + 2, "hub/s", 1_796_119_201));
        assert_eq!(one_line("a \u{2}b\u{3}\n c"), "a b c");
        assert!(one_line(&format!("\u{2}b\u{3} {long}")).starts_with("b é"));
        assert!(one_line(&format!("{long} \u{2}b\u{3}")).ends_with("é b"));
    }
}
