//! `LogUsage` (Board #451): the tokens that the archive's transcripts say
//! their replies spent, by project, model, agent and machine, for the app's
//! Usage page and a task's page.
//!
//! A table of each reply with its hour, `usage.db` beside the search index:
//! a copy of what the transcripts say, brought up to date at each ask from
//! where the last one ended (sqlite.rs). Each reply counts once (et-transcript
//! `Spending`): every line of a reply has its id, and so has a fork's copy;
//! the first transcript that has an id keeps it.
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use et_proto::logbook::{Tokens, UsageReport, UsageRow};
use et_proto::Response;
use et_transcript::{Agent, Spending};
use rusqlite::{params, Connection, Transaction};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use super::jsonl;
use super::on_an_archive;
use super::sqlite::{with_index, Schema};
use super::store::Entry;
use crate::server::State;

/// `read`: how far into the archive's copy; `spending`: et-transcript's
/// state there, as JSON. `last`: Unix seconds, its last lines.
const TABLES: &str = "
    BEGIN;
    CREATE TABLE transcripts (
        id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE, read INTEGER NOT NULL, spending TEXT NOT NULL,
        machine TEXT NOT NULL, agent TEXT NOT NULL, project TEXT NOT NULL, session TEXT NOT NULL, last INTEGER NOT NULL);
    CREATE TABLE replies (
        id TEXT PRIMARY KEY, transcript INTEGER NOT NULL, hour INTEGER NOT NULL, model TEXT NOT NULL,
        input INTEGER NOT NULL, cached INTEGER NOT NULL, output INTEGER NOT NULL);
    CREATE INDEX reply_hours ON replies (hour);
    CREATE INDEX reply_transcripts ON replies (transcript);
";

const SCHEMA: Schema = Schema { name: "logbook usage", tables: TABLES, version: 1 };

/// The table of this machine's archive, opened at the first ask.
#[derive(Debug, Default, Clone)]
pub(crate) struct Usage(Arc<Mutex<Option<Connection>>>);

impl Usage {
    /// Removes the transcripts that are not in `keys` (all on the archive).
    pub(super) fn forget(&self, logbook: &Path, keys: &BTreeSet<String>) -> anyhow::Result<usize> {
        let path = path(logbook);
        if !path.exists() {
            return Ok(0);
        }
        with_index(&mut self.0.blocking_lock(), &path, &SCHEMA, |index| forget(index, keys))
    }
}

fn path(logbook: &Path) -> PathBuf {
    logbook.join("usage.db")
}

/// `LogUsage { since, task }`: `LogUsage { json }`.
pub async fn serve(state: &State, since: u64, task: Option<u32>) -> Response {
    super::answer(report(state, since, task).await, |json| Response::LogUsage { json })
}

async fn report(state: &State, since: u64, task: Option<u32>) -> anyhow::Result<UsageReport> {
    on_an_archive(state.paths())?;
    let path = path(&state.paths().logbook());
    let keep_days = super::settings(state.paths()).keep.days.unwrap_or(0);
    let mut index = state.logbook().usage.0.clone().lock_owned().await;
    // After the wait: what was pruned meanwhile is not in it.
    let entries = super::transcripts(state, 0).await?;
    let now = crate::config::now_secs();
    tokio::task::spawn_blocking(move || {
        with_index(&mut index, &path, &SCHEMA, |index| {
            update(index, &entries)?;
            Ok(UsageReport { keep_days, ..tally(index, since, task, now)? })
        })
    })
    .await?
}

/// The project of a transcript: its repository's name, else its folder's.
fn project(e: &Entry) -> String {
    let name = |path: &str| {
        let last = path.trim_end_matches('/').rsplit(['/', ':']).next().unwrap_or_default();
        last.strip_suffix(".git").unwrap_or(last).to_string()
    };
    match e.meta.repo.as_deref().filter(|repo| !repo.is_empty()) {
        Some(repo) => name(repo),
        None => name(&e.meta.cwd),
    }
}

/// Brings the table to what the archive has now: `entries`, all of them.
fn update(index: &mut Connection, entries: &[(Entry, PathBuf)]) -> anyhow::Result<()> {
    forget(index, &entries.iter().map(|(e, _)| e.key()).collect())?;
    let read: HashMap<String, u64> = index
        .prepare("SELECT key, read FROM transcripts")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (e, file) in entries {
        let Some(agent) = Agent::of(&e.meta.agent) else { continue };
        let before = read.get(&e.key());
        if before == Some(&e.bytes) {
            continue;
        }
        // Gemini CLI writes an earlier message again, and Pi goes to another
        // branch. A copy that got shorter is not the one that was read.
        let whole = matches!(agent, Agent::Gemini | Agent::Pi) || before.is_some_and(|read| *read > e.bytes);
        let change = index.transaction()?;
        match read_replies(&change, agent, e, file, whole) {
            Ok(()) => change.commit()?,
            // One that cannot be read does not keep the others from being counted.
            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => warn!("logbook usage: {}: {e:#}", file.display()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads the replies of `e` into the table: from where the last read ended,
/// or all again (`whole`). An agent that writes no tokens has its
/// transcript there, and no reply.
fn read_replies(index: &Transaction, agent: Agent, e: &Entry, file: &Path, whole: bool) -> anyhow::Result<()> {
    index.execute(
        "INSERT INTO transcripts (key, read, spending, machine, agent, project, session, last) VALUES (?1, 0, '{}', ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (key) DO UPDATE SET machine = ?2, agent = ?3, project = ?4, session = ?5, last = ?6",
        params![e.key(), e.machine, agent.id(), project(e), e.meta.mm_session, e.last],
    )?;
    let (transcript, read, spending): (i64, u64, String) =
        index.query_row("SELECT id, read, spending FROM transcripts WHERE key = ?1", [e.key()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if !Spending::reported(agent) {
        index.execute("UPDATE transcripts SET read = ?2 WHERE id = ?1", params![transcript, e.bytes])?;
        return Ok(());
    }
    let (from, mut spending) = match whole {
        true => {
            index.execute("DELETE FROM replies WHERE transcript = ?1", [transcript])?;
            (0, Spending::default())
        }
        false => (read, serde_json::from_str(&spending).unwrap_or_default()),
    };
    let mut spent = vec![];
    let end = jsonl::read_on(file, from, e.bytes, |_, lines| {
        for line in lines.split(|&b| b == b'\n') {
            spent.extend(spending.line(agent, &String::from_utf8_lossy(line)));
        }
    })?;
    // Another line of a reply of this transcript: the larger counts. One that
    // another transcript has (a fork's copy): that one keeps it.
    let mut add = index.prepare(
        "INSERT INTO replies (id, transcript, hour, model, input, cached, output) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (id) DO UPDATE SET input = max(input, excluded.input), cached = max(cached, excluded.cached),
         output = max(output, excluded.output) WHERE transcript = excluded.transcript",
    )?;
    for s in spent {
        let at = if s.at == 0 { e.first } else { s.at };
        add.execute(params![s.id, transcript, at / 3600 * 3600, s.model, s.tokens.input, s.tokens.cached, s.tokens.output])?;
    }
    index.execute(
        "UPDATE transcripts SET read = ?2, spending = ?3 WHERE id = ?1",
        params![transcript, end, serde_json::to_string(&spending)?],
    )?;
    Ok(())
}

/// The tokens of the replies since `since` (its hour), of sessions
/// `task-<task>` only when there is one.
fn tally(index: &Connection, since: u64, task: Option<u32>, now: u64) -> anyhow::Result<UsageReport> {
    let since = since / 3600 * 3600;
    let session = task.map(|id| format!("task-{id}"));
    let rows = |column: &str| -> anyhow::Result<Vec<UsageRow>> {
        let mut by = index.prepare(&format!(
            "SELECT {column}, SUM(r.input), SUM(r.cached), SUM(r.output), COUNT(*), COUNT(DISTINCT r.transcript)
             FROM replies r JOIN transcripts t ON t.id = r.transcript
             WHERE r.hour >= ?1 AND (?2 IS NULL OR t.session = ?2)
             GROUP BY {column} ORDER BY SUM(r.input) + SUM(r.output) DESC, {column}"
        ))?;
        let rows = by.query_map(params![since, session], |row| {
            let tokens = Tokens { input: row.get(1)?, cached: row.get(2)?, output: row.get(3)? };
            Ok(UsageRow { name: row.get(0)?, tokens, replies: row.get(4)?, transcripts: row.get(5)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let models = rows("r.model")?;
    let mut total = Tokens::default();
    models.iter().for_each(|row| total.add(row.tokens));
    let unreported = index
        .prepare(
            "SELECT agent, COUNT(*) FROM transcripts t WHERE t.last >= ?1 AND (?2 IS NULL OR t.session = ?2)
             AND agent IN ('grok', 'antigravity') GROUP BY agent ORDER BY agent",
        )?
        .query_map(params![since, session], |row| Ok(UsageRow { name: row.get(0)?, transcripts: row.get(1)?, ..Default::default() }))?
        .collect::<Result<_, _>>()?;
    Ok(UsageReport {
        since,
        now,
        task: task.unwrap_or(0),
        total,
        replies: models.iter().map(|row| row.replies).sum(),
        projects: rows("t.project")?,
        agents: rows("t.agent")?,
        machines: rows("t.machine")?,
        models,
        unreported,
        keep_days: 0,
    })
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
        change.execute("DELETE FROM replies WHERE transcript = ?1", [id])?;
        change.execute("DELETE FROM transcripts WHERE id = ?1", [id])?;
    }
    change.commit()?;
    debug!("logbook usage: forgot {} transcript(s)", gone.len());
    Ok(gone.len())
}

#[cfg(test)]
mod tests {
    use et_proto::logbook::LogMeta;

    use super::super::store::{Keep, Store};
    use super::*;

    /// How many replies the table has.
    fn reply_count(index: &Connection) -> rusqlite::Result<i64> {
        index.query_row("SELECT COUNT(*) FROM replies", [], |row| row.get(0))
    }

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

        fn add(&mut self, (machine, session, agent): (&str, &str, &str), id: &str, lines: &str, now: u64) {
            let meta = LogMeta {
                agent: agent.into(),
                mm_session: session.into(),
                status: "idle".into(),
                cwd: "/home/eric/etd-slot-1".into(),
                repo: Some("https://github.com/ericsharma/etd.git".into()),
                ..Default::default()
            };
            let offset = self.store.entry(machine, id).map_or(0, |e| e.offset);
            self.store.append(machine, id, meta, offset, lines.as_bytes(), now).unwrap();
        }

        fn report(&mut self, since: u64, task: Option<u32>) -> UsageReport {
            let entries: Vec<_> = self.store.entries().map(|e| (e.clone(), self.store.path(&e.machine, &e.session_id))).collect();
            with_index(&mut self.index, &path(self.dir.path()), &SCHEMA, |index| {
                update(index, &entries)?;
                tally(index, since, task, 1)
            })
            .unwrap()
        }
    }

    /// 2026-12-30 10:00 UTC.
    const AT: u64 = 1_798_624_800;

    fn claude(id: &str, uuid: &str, model: &str, output: u64, minute: u32) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type":"assistant","uuid":uuid,"timestamp":format!("2026-12-30T10:{minute:02}:00Z"),
                "message":{"id":id,"model":model,"content":[{"type":"text","text":"x"}],
                "usage":{"input_tokens":10,"cache_creation_input_tokens":90,"cache_read_input_tokens":900,"output_tokens":output}}})
        )
    }

    fn codex_count(minute: u32, input: u64, cached: u64, output: u64) -> String {
        format!(
            "{}\n",
            serde_json::json!({"timestamp":format!("2026-12-30T11:{minute:02}:00Z"),"type":"event_msg",
                "payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":input,"cached_input_tokens":cached,"output_tokens":output}}}})
        )
    }

    /// One reply on several lines, a fork's copy of a reply, and a second
    /// machine: each reply once, by project, model, agent and machine.
    #[test]
    fn each_reply_counts_once_by_project_model_agent_and_machine() {
        let mut a = Archive::new();
        let parent = claude("msg_1", "u1", "claude-opus-4-5", 5, 0) + &claude("msg_1", "u2", "claude-opus-4-5", 50, 0);
        a.add(("mac-mini", "task-7", "claude"), "parent", &parent, AT);
        // The fork has the parent's reply again, and one of its own.
        let fork = claude("msg_1", "f1", "claude-opus-4-5", 50, 0) + &claude("msg_2", "f2", "claude-sonnet-4-5", 20, 5);
        a.add(("trigkey", "main", "claude"), "fork", &fork, AT + 300);
        let report = a.report(AT - 3600, None);
        assert_eq!((report.replies, report.total), (2, Tokens { input: 2000, cached: 1800, output: 70 }));
        let names = |rows: &[UsageRow]| rows.iter().map(|r| (r.name.clone(), r.tokens.output, r.transcripts)).collect::<Vec<_>>();
        assert_eq!(names(&report.models), [("claude-opus-4-5".into(), 50, 1), ("claude-sonnet-4-5".into(), 20, 1)]);
        assert_eq!(names(&report.machines), [("mac-mini".into(), 50, 1), ("trigkey".into(), 20, 1)]);
        assert_eq!(names(&report.projects), [("etd".into(), 70, 2)]);
        assert_eq!(names(&report.agents), [("claude".into(), 70, 2)]);
        // A task: the sessions task-<id>.
        let task = a.report(0, Some(7));
        assert_eq!((task.task, task.total.output, task.replies), (7, 50, 1));
        // Before its hour: none.
        assert_eq!(a.report(AT + 3600, None).replies, 0);
    }

    /// The file grows between two asks: Codex's state goes on, and the sum is
    /// what a read of all at once gives.
    #[test]
    fn a_growing_codex_transcript_counts_as_read_at_once() {
        let model = "{\"timestamp\":\"2026-12-30T11:00:00Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.2-codex\"}}\n";
        let lines = [model.to_string(), codex_count(1, 1000, 800, 50), codex_count(2, 2500, 2000, 90), codex_count(3, 300, 0, 20)];
        let mut parts = Archive::new();
        parts.add(("hub", "codex", "codex"), "c", &lines[..2].concat(), AT);
        assert_eq!(parts.report(0, None).total, Tokens { input: 1000, cached: 800, output: 50 });
        parts.add(("hub", "codex", "codex"), "c", &lines[2..].concat(), AT + 60);
        let mut whole = Archive::new();
        whole.add(("hub", "codex", "codex"), "c", &lines.concat(), AT);
        let (parts, whole) = (parts.report(0, None), whole.report(0, None));
        assert_eq!(parts.total, Tokens { input: 2800, cached: 2000, output: 110 });
        assert_eq!(parts.total, whole.total);
        assert_eq!(parts.models[0].name, "gpt-5.2-codex");
    }

    /// Grok Build and Antigravity CLI write no tokens: their transcripts are
    /// "not reported", and add no 0 anywhere.
    #[test]
    fn an_agent_that_writes_no_tokens_is_not_reported() {
        let mut a = Archive::new();
        a.add(("hub", "g", "grok"), "g", "{\"type\":\"user\",\"text\":\"hi\"}\n", AT);
        a.add(("hub", "w", "claude"), "w", &claude("msg_1", "u1", "claude-opus-4-5", 5, 0), AT);
        let report = a.report(0, None);
        assert_eq!(report.unreported, [UsageRow { name: "grok".into(), transcripts: 1, ..Default::default() }]);
        assert_eq!(report.agents.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["claude"]);
    }

    #[test]
    fn a_pruned_transcript_leaves_nothing() {
        let mut a = Archive::new();
        a.add(("hub", "w", "claude"), "old", &claude("msg_1", "u1", "claude-opus-4-5", 5, 0), 1);
        a.add(("hub", "w", "claude"), "new", &claude("msg_2", "u2", "claude-opus-4-5", 5, 1), 5_000_000);
        assert_eq!(a.report(0, None).replies, 2);
        a.store.prune(Keep { days: Some(1), gb: None }, 5_000_000).unwrap();
        let usage = Usage(Arc::new(Mutex::new(a.index.take())));
        assert_eq!(usage.forget(a.dir.path(), &a.store.keys()).unwrap(), 1);
        let left = with_index(&mut usage.0.blocking_lock(), &path(a.dir.path()), &SCHEMA, |index| Ok(reply_count(index)?)).unwrap();
        assert_eq!(left, 1);

        drop(usage);
        assert_eq!(a.report(0, None).replies, 1);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(Usage::default().forget(empty.path(), &BTreeSet::new()).unwrap(), 0);
        assert!(!path(empty.path()).exists());
    }
}
