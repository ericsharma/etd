//! The Logbook for the apps (et-ios docs/PLAN-logbook.md §4.5): the
//! transcripts on an archive machine, followed live, "do not record", the
//! report, and "Send to session". Call these on a `RemoteHost` connected to
//! an archive (`NetworkInfo.archive`, first name).
use std::sync::atomic::Ordering;
use std::sync::Arc;

use et_proto::logbook::{LogListKind, LogPage};
use et_proto::{read_frame, Request, Response};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde_json::Value;
use tokio::sync::{watch, Mutex};

use crate::{eof, stream_error, unexpected, Delivered, LinkError, RemoteHost, SendProgress};

/// A transcript: its machine and the agent's session id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LogKey {
    pub machine: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LogEntry {
    pub key: LogKey,
    /// The manymux session name on that machine.
    pub mm_session: String,
    pub cwd: String,
    /// The git remote URL, else the repo root path.
    pub repo: Option<String>,
    pub branch: Option<String>,
    /// "busy" | "idle" | "gone"
    pub status: String,
    /// Unix seconds.
    pub first: u64,
    pub last: u64,
    /// The size of the archive's copy; `logbook_follow` offsets are in it.
    pub bytes: u64,
    /// The session id before /clear or --resume.
    pub previous: Option<String>,
    /// Do not record.
    pub paused: bool,
    /// Claude's own title for the session (its ai-title lines).
    pub title: Option<String>,
}

/// Whole JSONL lines only. `offset`: the byte offset after the last line
/// (the first chunk's start is `offset` minus its bytes: a follow from
/// inside a line starts at the next one). `live`: the stored bytes are all
/// sent (true on the chunk that reaches their end, or on an empty chunk).
#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Record)]
pub struct LogChunk {
    pub offset: u64,
    pub lines: Vec<String>,
    pub live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum LogSelection {
    /// Claude entry uuids of the prompts.
    Turns {
        key: LogKey,
        turn_ids: Vec<String>,
    },
    ReportSection {
        report_id: String,
        project_id: String,
    },
    /// One finding of a meta agent run (PLAN-logbook-v2 A4), with all its
    /// proposals, or only the one with `proposal_id` (its `id`; an archive
    /// up to 0.0.52 answers that with "does not know this request").
    Finding {
        run_id: String,
        finding_id: String,
        proposal_id: Option<String>,
    },
}

/// Progress of `report(refresh: true)`.
#[uniffi::export(with_foreign)]
pub trait ReportProgress: Send + Sync {
    fn on_progress(&self, stage: String, done: u32, total: u32);
}

impl From<et_proto::logbook::LogEntry> for LogEntry {
    fn from(e: et_proto::logbook::LogEntry) -> Self {
        LogEntry {
            key: LogKey { machine: e.machine, session_id: e.session_id },
            mm_session: e.meta.mm_session,
            cwd: e.meta.cwd,
            repo: e.meta.repo,
            branch: e.meta.branch,
            status: e.meta.status,
            first: e.first,
            last: e.last,
            bytes: e.bytes,
            previous: e.meta.previous,
            paused: e.paused,
            title: e.title,
        }
    }
}

/// The lines of a chunk's bytes (each ends in a newline).
fn lines(bytes: &[u8]) -> Vec<String> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes.split(|&b| b == b'\n').map(|l| String::from_utf8_lossy(l).into_owned()).collect()
}

/// A followed transcript: the stored bytes first, then live.
#[derive(uniffi::Object)]
pub struct LogStream {
    conn: Connection,
    send: std::sync::Mutex<Option<SendStream>>,
    recv: Mutex<RecvStream>,
    /// Set by `close`; it wakes a `next` that waits.
    closed: watch::Sender<bool>,
}

#[uniffi::export(async_runtime = "tokio")]
impl LogStream {
    /// The next chunk. Waits for new lines once the stored ones are sent.
    /// After `close`, also one that waits now: `Closed`.
    pub async fn next(&self) -> Result<LogChunk, LinkError> {
        let mut closed = self.closed.subscribe();
        tokio::select! {
            biased;
            _ = async { closed.wait_for(|closed| *closed).await.is_ok() } => {
                // This `next` had the stream while `close` ran.
                let _ = self.recv.lock().await.stop(0u32.into());
                Err(LinkError::Closed { message: "log stream closed".into() })
            }
            chunk = self.chunk() => chunk,
        }
    }

    /// Stops the follow: the machine ends the stream; `next` then fails.
    pub fn close(&self) {
        self.closed.send_replace(true);
        if let Ok(mut recv) = self.recv.try_lock() {
            let _ = recv.stop(0u32.into());
        }
        if let Some(mut send) = self.send.lock().unwrap().take() {
            let _ = send.finish();
        }
    }
}

impl LogStream {
    async fn chunk(&self) -> Result<LogChunk, LinkError> {
        let mut recv = self.recv.lock().await;
        match read_frame::<Response>(&mut recv).await.map_err(stream_error)? {
            Some(Response::LogChunk { offset, bytes, live }) => Ok(LogChunk { offset, lines: lines(&bytes), live }),
            Some(Response::Error(message)) => Err(LinkError::Remote { message }),
            Some(other) => Err(unexpected(other)),
            None => Err(eof(&self.conn, LinkError::Closed { message: "log stream ended".into() })),
        }
    }
}

impl RemoteHost {
    /// All pages of `list`. None: the etd there is older than 0.0.46, and
    /// answers a whole list only.
    async fn log_pages(&self, list: LogListKind, since: u64) -> Result<Option<Vec<LogPage>>, LinkError> {
        if self.no_pages.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut pages = Vec::new();
        let mut after = None;
        loop {
            match self.call(Request::LogPage { list, since, after: after.clone(), limit: 0 }).await? {
                Response::LogPage { page, next } => {
                    pages.push(page);
                    if next.is_none() {
                        return Ok(Some(pages));
                    }
                    if next == after {
                        return Err(LinkError::Protocol { message: format!("the same page of the Logbook again: {next:?}") });
                    }
                    after = next;
                }
                // What etd says to a request that it cannot read.
                Response::Error(why) if pages.is_empty() && why.contains("does not know this request") => {
                    self.no_pages.store(true, Ordering::Relaxed);
                    return Ok(None);
                }
                other => return Err(unexpected(other)),
            }
        }
    }
}

/// The JSON pages as one: `{"<field>":[…]}`, sorted by `order`, then by key.
fn joined<K: Ord>(pages: Vec<LogPage>, field: &str, order: impl Fn(&Value) -> K) -> Result<String, LinkError> {
    let mut all: Vec<Value> = Vec::new();
    for page in pages {
        let (LogPage::Overview { json } | LogPage::Signals { json }) = page else {
            return Err(unexpected(Response::LogPage { page, next: None }));
        };
        let bad = |e: String| LinkError::Protocol { message: format!("a page of the Logbook: {e}") };
        match serde_json::from_str::<Value>(&json).map_err(|e| bad(e.to_string()))?[field].take() {
            Value::Array(items) => all.extend(items),
            _ => return Err(bad(format!("no {field}"))),
        }
    }
    let key = |item: &Value| item["key"].as_str().unwrap_or_default().to_string();
    all.sort_by_cached_key(|item| (order(item), key(item)));
    Ok(serde_json::json!({ field: all }).to_string())
}

#[uniffi::export(async_runtime = "tokio")]
impl RemoteHost {
    /// The transcripts that changed at or after `since` (Unix seconds; 0 = all).
    pub async fn logbook_sessions(&self, since: u64) -> Result<Vec<LogEntry>, LinkError> {
        if let Some(pages) = self.log_pages(LogListKind::Sessions, since).await? {
            let mut all = Vec::new();
            for page in pages {
                match page {
                    LogPage::Sessions(list) => all.extend(list.into_iter().map(LogEntry::from)),
                    other => return Err(unexpected(Response::LogPage { page: other, next: None })),
                }
            }
            return Ok(all);
        }
        match self.call(Request::LogSessions { since }).await? {
            Response::LogList(list) => Ok(list.into_iter().map(LogEntry::from).collect()),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// Follows a transcript from byte `from` of the archive's copy.
    pub async fn logbook_follow(&self, key: LogKey, from: u64) -> Result<Arc<LogStream>, LinkError> {
        let (send, recv) = self.open(&Request::LogRead { machine: key.machine, session_id: key.session_id, from }).await?;
        Ok(Arc::new(LogStream {
            conn: self.conn.clone(),
            send: std::sync::Mutex::new(Some(send)),
            recv: Mutex::new(recv),
            closed: watch::Sender::new(false),
        }))
    }

    /// Records a manymux session of `machine`, or not ("do not record").
    pub async fn logbook_pause(&self, machine: String, mm_session: String, paused: bool) -> Result<(), LinkError> {
        match self.call(Request::LogPause { machine, mm_session, paused }).await? {
            Response::Pong => Ok(()),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// The §4.4 JSON plus "id" and "taken": the last report, or with
    /// `refresh` a new one ("id": null before the first).
    pub async fn report(&self, refresh: bool, progress: Arc<dyn ReportProgress>) -> Result<String, LinkError> {
        let mut recv = self.ask(&Request::Report { refresh }).await?;
        loop {
            match self.next_answer(&mut recv).await? {
                Response::ReportProgress { stage, done, total } => progress.on_progress(stage, done, total),
                Response::Report { json } => return Ok(json),
                Response::Error(message) => return Err(LinkError::Remote { message }),
                other => return Err(unexpected(other)),
            }
        }
    }

    /// PLAN-logbook-v2 §4.5: one headline, last prompt and last reply per
    /// transcript that changed at or after `since` (JSON).
    pub async fn logbook_overview(&self, since: u64) -> Result<String, LinkError> {
        if let Some(pages) = self.log_pages(LogListKind::Overview, since).await? {
            // The newest first.
            return joined(pages, "sessions", |s| std::cmp::Reverse(s["last"].as_u64()));
        }
        match self.call(Request::LogOverview { since }).await? {
            Response::Overview { json } => Ok(json),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// PLAN-logbook-v2 §4.3: the friction signals at or after `since` (JSON).
    pub async fn logbook_signals(&self, since: u64) -> Result<String, LinkError> {
        if let Some(pages) = self.log_pages(LogListKind::Signals, since).await? {
            // The oldest first.
            return joined(pages, "signals", |s| s["time"].as_u64());
        }
        match self.call(Request::LogSignals { since }).await? {
            Response::Signals { json } => Ok(json),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// Full-text search in what people and agents said, newest first (JSON:
    /// `hits` with `key`, `turn`, `time` and `snippet`, and `next`). `limit`:
    /// 0 for the archive's own. `cursor`: the last page's `next`. An archive
    /// older than 0.0.53 does not know it: `Remote`.
    pub async fn logbook_search(&self, query: String, limit: u32, cursor: Option<String>) -> Result<String, LinkError> {
        match self.call(Request::LogSearch { query, limit, cursor }).await? {
            Response::LogSearch { json } => Ok(json),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// The tokens of the archive's transcripts since `since` (Unix seconds),
    /// by project, model, agent and machine; with `task`, only those of the
    /// manymux sessions `task-<task>` (Board #451; JSON: et-proto
    /// `logbook::UsageReport`). An archive up to 0.0.52 does not know it:
    /// `Remote`.
    pub async fn logbook_usage(&self, since: u64, task: Option<u32>) -> Result<String, LinkError> {
        match self.call(Request::LogUsage { since, task }).await? {
            Response::LogUsage { json } => Ok(json),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// PLAN-logbook-v2 §4.3: the meta agent's last findings, or with
    /// `refresh` a new run (JSON).
    pub async fn meta(&self, refresh: bool, progress: Arc<dyn ReportProgress>) -> Result<String, LinkError> {
        let mut recv = self.ask(&Request::Meta { refresh }).await?;
        loop {
            match self.next_answer(&mut recv).await? {
                Response::ReportProgress { stage, done, total } => progress.on_progress(stage, done, total),
                Response::Meta { json } => return Ok(json),
                Response::Error(message) => return Err(LinkError::Remote { message }),
                other => return Err(unexpected(other)),
            }
        }
    }

    /// The owner's decision on a finding's proposal (JSON).
    pub async fn meta_decision(&self, decision_json: String) -> Result<(), LinkError> {
        match self.call(Request::MetaDecision { json: decision_json }).await? {
            Response::Pong => Ok(()),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// One §4.4 proposal, accepted or edited (JSON).
    pub async fn grouping(&self, change_json: String) -> Result<(), LinkError> {
        match self.call(Request::Grouping { change_json }).await? {
            Response::Pong => Ok(()),
            Response::Error(message) => Err(LinkError::Remote { message }),
            other => Err(unexpected(other)),
        }
    }

    /// The selection as a Markdown file in `~/etd-downloads/` on the machine
    /// `to`, its path typed into `session` there (empty: not typed).
    pub async fn logbook_send(
        &self,
        selection: LogSelection,
        to: String,
        session: String,
        progress: Arc<dyn SendProgress>,
    ) -> Result<Delivered, LinkError> {
        let selection = match selection {
            LogSelection::Turns { key, turn_ids } => {
                et_proto::logbook::LogSelection::Turns { machine: key.machine, session_id: key.session_id, turn_ids }
            }
            LogSelection::ReportSection { report_id, project_id } => {
                et_proto::logbook::LogSelection::ReportSection { report_id, project_id }
            }
            LogSelection::Finding { run_id, finding_id, proposal_id: None } => {
                et_proto::logbook::LogSelection::Finding { run_id, finding_id }
            }
            LogSelection::Finding { run_id, finding_id, proposal_id: Some(proposal_id) } => {
                et_proto::logbook::LogSelection::Proposal { run_id, finding_id, proposal_id }
            }
        };
        let mut down = self.ask(&Request::LogSend { selection, to, session }).await?;
        loop {
            match self.next_answer(&mut down).await? {
                Response::Progress { done, total } => progress.on_progress(done, total),
                Response::Delivered { paths, typed } => return Ok(Delivered { paths, typed }),
                Response::Error(message) => return Err(LinkError::Remote { message }),
                other => return Err(unexpected(other)),
            }
        }
    }
}

impl RemoteHost {
    /// The archives this machine knows of; empty when it does not answer
    /// soon (an older etd, say).
    pub(crate) async fn archive_names(&self) -> Vec<String> {
        let asked = tokio::time::timeout(std::time::Duration::from_secs(3), self.call(Request::LogArchives)).await;
        match asked {
            Ok(Ok(Response::Machines(names))) => names,
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_bytes_to_lines() {
        assert_eq!(lines(b"{\"a\":1}\n{\"b\":2}\n"), ["{\"a\":1}", "{\"b\":2}"]);
        assert!(lines(b"").is_empty());
        assert!(lines(b"\n").is_empty(), "a blank line carries nothing");
    }
}
