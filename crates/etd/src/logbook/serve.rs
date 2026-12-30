//! The Logbook's reading side, for the apps (PLAN-logbook §4.2): which
//! machines are archives, the list of transcripts, a transcript followed
//! live, "do not record", and sending a part of a transcript or of a report
//! into a session (reports: watcher/).
use std::time::Duration;

use et_proto::logbook::{LogListKind, LogPage, LogSelection};
use et_proto::{write_frame, Response};
use iroh::endpoint::{RecvStream, SendStream};
use tracing::{debug, info};

use super::capture::Net;
use super::{on_an_archive, overview, page, send, signals, store};
use crate::config;
use crate::secrets;
use crate::server::State;

/// Bytes in one `LogChunk` (a longer line comes whole).
const CHUNK: usize = 1024 * 1024;
/// A follower looks at the file at least this often, even if no append
/// woke it.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// `LogArchives`: from the capture's last look, else asked now.
pub async fn archive_names(state: &State) -> Response {
    if let Some(names) = state.logbook().fresh_names() {
        return Response::Machines(names);
    }
    let me = crate::network::load(state.paths())
        .ok()
        .flatten()
        .and_then(|s| s.network.member(&state.endpoint().id()).map(|m| m.name.to_string()))
        .unwrap_or_default();
    let net = Net { endpoint: state.endpoint().clone(), connections: state.connections().clone(), me };
    let (archives, _) = super::archives(state.paths(), state.logbook(), &net).await;
    let names: Vec<String> = archives.iter().map(|a| a.name(&net.me).to_string()).collect();
    state.logbook().set_names(names.clone());
    Response::Machines(names)
}

/// `LogSessions`.
pub async fn sessions(state: &State, since: u64) -> Response {
    let list = async {
        on_an_archive(state.paths())?;
        let list = state.logbook().get(state.paths()).await?.lock().await.list(since);
        page::newest(list, "transcripts", |e| e.last)
    };
    list.await.map(Response::LogList).unwrap_or_else(|e| Response::Error(format!("{e:#}")))
}

/// `LogPage`: a page of one of the lists.
pub async fn page(state: &State, list: LogListKind, since: u64, after: Option<String>, limit: u32) -> Response {
    let after = after.unwrap_or_default();
    let made = async {
        on_an_archive(state.paths())?;
        anyhow::Ok(match list {
            LogListKind::Sessions => {
                let list = state.logbook().get(state.paths()).await?.lock().await.list(since);
                let key = |e: &et_proto::logbook::LogEntry| store::key(&e.machine, &e.session_id);
                let (list, next) = page::first(list.into_iter().filter(|e| key(e) > after), limit, key)?;
                (LogPage::Sessions(list), next)
            }
            LogListKind::Overview => {
                let (overview, next) = overview::on_a_page(state, since, &after, limit).await?;
                (LogPage::Overview { json: serde_json::to_string(&overview)? }, next)
            }
            LogListKind::Signals => {
                let (signals, next) = signals::on_a_page(state, since, &after, limit).await?;
                (LogPage::Signals { json: serde_json::to_string(&signals)? }, next)
            }
        })
    };
    match made.await {
        Ok((page, next)) => Response::LogPage { page, next },
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// `LogPause`.
pub async fn pause(state: &State, machine: &str, mm_session: &str, paused: bool) -> Response {
    let set = async {
        on_an_archive(state.paths())?;
        state.logbook().get(state.paths()).await?.lock().await.set_paused(machine, mm_session, paused, config::now_secs())
    };
    match set.await {
        Ok(()) => {
            info!("logbook: {machine}/{mm_session} {}", if paused { "not recorded" } else { "recorded" });
            Response::Pong
        }
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

/// `LogRead`: `LogChunk` frames on `send` until the asker finishes `recv`.
pub async fn follow(
    state: &State,
    machine: &str,
    session_id: &str,
    from: u64,
    mut send: SendStream,
    mut recv: RecvStream,
) -> anyhow::Result<()> {
    let found = async {
        on_an_archive(state.paths())?;
        let store = state.logbook().get(state.paths()).await?;
        let store = store.lock().await;
        let entry = store.entry(machine, session_id).ok_or_else(|| anyhow::anyhow!("no transcript {machine}/{session_id} here"))?;
        anyhow::Ok((store.path(machine, session_id), entry.bytes))
    };
    let (path, stored) = match found.await {
        Ok(found) => found,
        Err(e) => {
            write_frame(&mut send, &Response::Error(format!("{e:#}"))).await?;
            return Ok(send.finish()?);
        }
    };
    let mut offset = from.min(stored);
    let mut sent_live = false;
    // Until the asker finishes its side (or the stream breaks).
    let left = async move {
        let mut buf = [0u8; 64];
        while let Ok(Some(_)) = recv.read(&mut buf).await {}
    };
    tokio::pin!(left);
    loop {
        // Made before the look, so an append in between still wakes us.
        let appended = state.logbook().appended.notified();
        let (start, bytes) = store::read_lines(&path, offset, CHUNK)?;
        offset = start + bytes.len() as u64;
        if !bytes.is_empty() || !sent_live {
            // An empty chunk only when the stored bytes ended at a chunk's
            // end: the asker then knows it has caught up.
            let live = bytes.is_empty() || offset >= stored;
            sent_live |= live;
            let chunk = Response::LogChunk { offset, bytes, live };
            tokio::select! {
                biased;
                // An asker that left reads no more: a write would wait for
                // it until the connection ends. The frame may be cut off, so
                // the stream does not end as if it were whole.
                _ = &mut left => {
                    let _ = send.reset(0u32.into());
                    break;
                }
                sent = write_frame(&mut send, &chunk) => {
                    if sent.is_err() {
                        break;
                    }
                }
            }
            continue;
        }
        tokio::select! {
            _ = appended => {}
            _ = tokio::time::sleep(LOOK_EVERY) => {}
            _ = &mut left => break,
        }
    }
    debug!("logbook: follow of {machine}/{session_id} ended at {offset}");
    let _ = send.finish();
    Ok(())
}

/// `LogSend`: the selection as a Markdown file, then where it goes.
pub async fn markdown(state: &State, selection: &LogSelection) -> anyhow::Result<(String, String)> {
    on_an_archive(state.paths())?;
    let redact = super::settings(state.paths()).redacts();
    // Made of what a model wrote about the transcripts.
    let clean = |(name, doc): (String, String)| (name, if redact { secrets::redact(&doc).into_owned() } else { doc });
    match selection {
        LogSelection::Turns { machine, session_id, turn_ids } => {
            let (path, entry) = {
                let store = state.logbook().get(state.paths()).await?;
                let store = store.lock().await;
                let entry = store
                    .entry(machine, session_id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("no transcript {machine}/{session_id} here"))?;
                (store.path(machine, session_id), entry)
            };
            let ids = turn_ids.clone();
            let doc = tokio::task::spawn_blocking(move || send::markdown(&entry, &path, &ids, redact)).await??;
            let short: String = session_id.chars().take(8).collect();
            Ok((format!("logbook-{machine}-{short}-{}.md", config::now_secs()), doc))
        }
        LogSelection::ReportSection { report_id, project_id } => {
            let entries: Vec<store::Entry> = state.logbook().get(state.paths()).await?.lock().await.entries().cloned().collect();
            super::watcher::section(&state.paths().logbook(), &entries, report_id, project_id).map(clean)
        }
        LogSelection::Finding { run_id, finding_id } => crate::meta::finding(state.paths(), run_id, finding_id, None).map(clean),
        LogSelection::Proposal { run_id, finding_id, proposal_id } => {
            crate::meta::finding(state.paths(), run_id, finding_id, Some(proposal_id)).map(clean)
        }
    }
}
