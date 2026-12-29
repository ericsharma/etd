//! `LiveSnapshot`, `LiveFollow` and `LiveCommand`. Who may ask at all is
//! looked at for each request before this (server/dispatch.rs): a revoked
//! member, or a managed one on the owner's side, gets nothing.
use std::sync::Arc;
use std::time::{Duration, Instant};

use et_proto::live::{Answer, Ask, Command, Reply, Start, MAX_ASK, VERSION, VERSIONS};
use et_proto::{write_frame, Response};
use iroh::endpoint::{RecvStream, SendStream};
use iroh::EndpointId;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use tracing::{debug, info};

use super::session::{not_given, Step};
use super::{Asker, Registry};
use crate::server::State;

/// Open follows, of one member and of all.
const FOLLOWS: usize = 16;
const FOLLOWS_OF_ALL: usize = 128;
/// At least this long between two frames of a follow.
const GAP: Duration = Duration::from_millis(50);
/// A follower that reads nothing for so long is let go.
const STUCK: Duration = Duration::from_secs(30);
/// A command's answer waits so long for the agent's word.
const WORD: Duration = Duration::from_secs(5);

/// The answer's JSON. Its types always make some.
fn json(reply: Reply) -> String {
    serde_json::to_string(&Answer::from(reply)).unwrap_or_default()
}

pub(super) fn error(code: &str, message: impl Into<String>) -> Reply {
    let versions = if code == "version" { VERSIONS.to_vec() } else { Vec::new() };
    Reply::Error { code: code.into(), message: message.into(), versions }
}

/// The request of a known version.
fn read<T: DeserializeOwned>(json: &str) -> Result<T, Box<Reply>> {
    #[derive(Deserialize)]
    struct Versioned {
        #[serde(default)]
        v: u32,
    }
    if json.len() > MAX_ASK {
        return Err(Box::new(error("bad_request", format!("longer than {MAX_ASK} bytes"))));
    }
    // Not serde's words: they can have a part of the text.
    let bad =
        |e: serde_json::Error| Box::new(error("bad_request", format!("not such a request (line {}, column {})", e.line(), e.column())));
    let Versioned { v } = serde_json::from_str(json).map_err(bad)?;
    if v != VERSION {
        return Err(Box::new(error("version", format!("etd {} speaks live version {VERSION}, not {v}", env!("CARGO_PKG_VERSION")))));
    }
    serde_json::from_str(json).map_err(bad)
}

fn gone() -> Reply {
    error("gone", "no such session now: it ended, or etd started again; ask Agents for the ones that live")
}

/// The network's name for this machine.
fn machine(state: &State) -> String {
    crate::server::member_name(state, state.endpoint().id())
}

/// `LiveSnapshot`.
pub(crate) fn snapshot(state: &State, device: bool, ask: &str) -> Response {
    let reply = match read::<Ask>(ask) {
        Ok(ask) => match state.agents_live().get(&ask.instance) {
            Some(session) => Reply::Snapshot { snapshot: Box::new(session.snapshot(&machine(state), device)) },
            None => gone(),
        },
        Err(e) => *e,
    };
    Response::LiveSnapshot { json: json(reply) }
}

/// One open follow of a member.
struct Follow<'a>(&'a Registry, EndpointId);

impl<'a> Follow<'a> {
    fn open(live: &'a Registry, peer: EndpointId) -> Option<Self> {
        let mut follows = live.follows.lock().unwrap();
        let free = follows.values().sum::<usize>() < FOLLOWS_OF_ALL && follows.get(&peer).is_none_or(|n| *n < FOLLOWS);
        free.then(|| {
            *follows.entry(peer).or_default() += 1;
            Self(live, peer)
        })
    }
}

impl Drop for Follow<'_> {
    fn drop(&mut self) {
        let mut follows = self.0.follows.lock().unwrap();
        if let Some(n) = follows.get_mut(&self.1) {
            *n -= 1;
        }
        follows.retain(|_, n| *n > 0);
    }
}

/// `LiveFollow`: `LiveEvents` frames until the asker finishes `recv`, or the
/// session ends. A slow asker holds up nobody: it reads from the events that
/// are kept, and gets a snapshot when it is too far behind.
pub(crate) async fn follow(
    state: &State,
    peer: EndpointId,
    device: bool,
    ask: &str,
    mut send: SendStream,
    mut recv: RecvStream,
) -> anyhow::Result<()> {
    let live = state.agents_live();
    let opened = read::<Ask>(ask).and_then(|ask| {
        let session = live.get(&ask.instance).ok_or_else(|| Box::new(gone()))?;
        let slot = Follow::open(live, peer).ok_or_else(|| Box::new(error("busy", "too many follow live sessions already")))?;
        Ok((session, slot, ask.cursor))
    });
    let (session, _slot, mut cursor) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            write_frame(&mut send, &Response::LiveEvents { json: json(*e) }).await?;
            return Ok(send.finish()?);
        }
    };
    let machine = machine(state);
    let left = async move {
        let mut buf = [0u8; 64];
        while let Ok(Some(_)) = recv.read(&mut buf).await {}
    };
    tokio::pin!(left);
    let mut changes = session.changes();
    loop {
        // Before the look: a change in between still wakes us.
        changes.mark_unchanged();
        let (reply, over) = match session.after(cursor, &machine, device) {
            Step::Frame(reply, at) => {
                cursor = Some(at);
                (reply, false)
            }
            Step::Over => (Reply::End, true),
            Step::Wait => {
                tokio::select! {
                    _ = &mut left => return Ok(send.finish()?),
                    _ = changes.changed() => continue,
                }
            }
        };
        let frame = Response::LiveEvents { json: json(reply) };
        tokio::select! {
            biased;
            // As in `LogRead`: a frame that is cut off is no end.
            _ = &mut left => return Ok(send.reset(0u32.into())?),
            sent = tokio::time::timeout(STUCK, write_frame(&mut send, &frame)) => match sent {
                Ok(sent) => sent?,
                Err(_) => {
                    debug!("live: {} reads nothing: let go", peer.fmt_short());
                    return Ok(send.reset(1u32.into())?);
                }
            }
        }
        if over {
            return Ok(send.finish()?);
        }
        tokio::select! {
            _ = &mut left => return Ok(send.finish()?),
            _ = tokio::time::sleep(GAP) => {}
        }
    }
}

/// `LiveCommand`: once, however often it is asked. The answer waits a little
/// for the agent's word; what comes later is in the follow.
pub(crate) async fn command(state: &State, peer: EndpointId, device: bool, ask: &str) -> Response {
    let asker = Asker { id: peer.to_string(), name: crate::server::member_name(state, peer), device };
    let reply = match read::<Command>(ask) {
        Err(e) => *e,
        // One that is over is gone, as Agents says, also before `end_gone`
        // drops it: a retry gets no answer of before.
        Ok(command) => match state.agents_live().get(&command.instance).filter(|s| !s.is_over()) {
            None if !device => Reply::Command { generation: command.generation, command: not_given(&asker, &command, "read_only", false) },
            None => Reply::Command { generation: command.generation, command: not_given(&asker, &command, "gone", true) },
            Some(session) => {
                let mut changes = session.changes();
                let (generation, mut now) = session.command(&asker, &command, Instant::now());
                info!("live: {} from {} to {} {}: {}", now.kind, asker.name, session.agent, session.pid, now.is);
                let word = async {
                    while now.is == "sent" {
                        if changes.changed().await.is_err() {
                            break;
                        }
                        now = session.command_state(command.generation, &asker, &command.id).unwrap_or(now);
                    }
                    now
                };
                let command = match tokio::time::timeout(WORD, word).await {
                    Ok(now) => now,
                    // No word yet.
                    Err(_) => session
                        .command_state(command.generation, &asker, &command.id)
                        .unwrap_or_else(|| not_given(&asker, &command, "gone", true)),
                };
                Reply::Command { generation, command }
            }
        },
    };
    Response::LiveCommand { json: json(reply) }
}

/// `LiveStart` (managed.rs).
pub(crate) async fn start(state: &Arc<State>, peer: EndpointId, device: bool, ask: &str) -> Response {
    let asker = Asker { id: peer.to_string(), name: crate::server::member_name(state, peer), device };
    let reply = match read::<Start>(ask) {
        Ok(start) => super::managed::start(state, &asker, start).await,
        Err(e) => *e,
    };
    Response::LiveStart { json: json(reply) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_of_another_version_is_told_which_there_are() {
        let why = |json: &str| match read::<Ask>(json).map_err(|e| *e) {
            Err(Reply::Error { code, versions, .. }) => (code, versions),
            other => panic!("{other:?}"),
        };
        assert_eq!(why(r#"{"v":2,"instance":7}"#), ("version".into(), vec![1]), "a later one can look another way");
        assert_eq!(why(r#"{"instance":"a"}"#).0, "version");
        assert_eq!(why(r#"{"v":1,"instance":7}"#).0, "bad_request");
        assert_eq!(why(&format!(r#"{{"v":1,"instance":"{}"}}"#, "x".repeat(MAX_ASK))).0, "bad_request");
        // The error has no part of the text in it.
        let secret = r#"{"v":1,"instance":"a","generation":1,"id":"c","kind":"hunter2-secret"}"#;
        let Err(e) = read::<Command>(secret) else { panic!("a kind that is none") };
        assert!(!json(*e).contains("hunter2"));
    }

    /// A crashed session is over at once, and `end_gone` drops it a moment
    /// later. A retry in between is `gone`, not the answer of before (Board
    /// #390). The managed test met that moment only under load; here it lasts.
    #[tokio::test]
    async fn a_command_to_a_session_that_is_over_is_gone_before_it_is_dropped() {
        use super::super::{session::Session, Entry};
        let dir = tempfile::tempdir().unwrap();
        let state = State::new(crate::config::Paths::at(dir.path().into()), Default::default());
        let session = Arc::new(Session::new("i".into(), "pi", 1, 0));
        let peer = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let ask = |again: bool| {
            let generation = session.generation();
            format!(r#"{{"v":1,"instance":"i","generation":{generation},"id":"c","again":{again},"kind":"prompt","text":"crash"}}"#)
        };
        let asker = Asker { id: peer.to_string(), name: "phone".into(), device: true };
        session.command(&asker, &read::<Command>(&ask(false)).unwrap(), Instant::now());
        session.end(session.generation());
        let entry = Entry { session: session.clone(), leader: 0, had_file: false, detached: None, managed: true };
        state.agents_live().all.lock().unwrap().insert("i".into(), entry);
        let Response::LiveCommand { json } = command(&state, peer, true, &ask(true)).await else { panic!("not a LiveCommand") };
        let Ok(Reply::Command { command, .. }) = serde_json::from_str(&json) else { panic!("{json}") };
        assert_eq!((command.is.as_str(), command.why.as_deref()), ("unknown", Some("gone")), "{json}");
    }
}
