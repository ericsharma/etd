//! Answering an agent from the app without its terminal (et-ios
//! docs/PLAN-focus.md §3.4): `Answer` types the owner's words into the
//! agent's session, but only while the agent still waits at the message the
//! owner saw. The transcript on this machine decides, not the archive's
//! copy, which is some seconds old.
use std::collections::HashMap;
use std::time::{Duration, Instant};

use et_proto::logbook::Ask;
use et_proto::Response;
use tracing::info;

use crate::logbook::claude::{Claude, Reader};
use crate::logbook::{ask, capture};
use crate::mm;
use crate::server::State;
use crate::tmux::Env;

/// Longest answer, in characters.
const LONGEST: usize = 4000;
/// The same question is not answered twice within this time: two devices
/// can have the same card, and the transcript needs a moment.
const AGAIN: Duration = Duration::from_secs(60);

/// Questions answered here, by `Ask::id`. Also makes one answer wait for
/// the one before.
pub type Answered = tokio::sync::Mutex<HashMap<String, Instant>>;

/// What the agent in this machine's manymux session `session` asks now.
/// With more than one agent there: the one that wrote last.
pub async fn waiting(env: &Env, session: &str) -> anyhow::Result<Option<Ask>> {
    let leaders: HashMap<u32, String> =
        mm::sessions(env).await?.into_iter().filter(|(name, _)| name == session).map(|(name, pid)| (pid, name)).collect();
    if leaders.is_empty() {
        anyhow::bail!("no session named {session} here");
    }
    let Some(mut claude) = Claude::from_env(env) else { return Ok(None) };
    let table = capture::parents(env).await?;
    let wrote = |path: &std::path::Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let agent =
        claude.live().into_iter().filter(|a| capture::owner(a.pid, &leaders, &table).is_some()).max_by_key(|a| wrote(&a.transcript));
    Ok(match agent {
        Some(agent) => ask::waiting(&agent.transcript)?,
        None => None,
    })
}

/// The question for a push, when `session` rang. The bell can come just
/// before the transcript's last line, so a miss looks once more.
pub async fn for_push(env: &Env, session: &str) -> Option<Ask> {
    for wait in [0, 1] {
        tokio::time::sleep(Duration::from_secs(wait)).await;
        if let Ok(Some(ask)) = waiting(env, session).await {
            return Some(ask);
        }
    }
    None
}

/// One line without control characters: an answer must not press keys.
fn clean(text: &str) -> Result<String, String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    match text.chars().count() {
        0 => Err("the answer is empty".into()),
        n if n > LONGEST => Err(format!("the answer has {n} characters; at most {LONGEST}")),
        // The agent's list of files or commands is open after these, and
        // Enter would take an item from it. A space closes it.
        _ if text.starts_with('/') || text.rsplit(' ').next().is_some_and(|w| w.starts_with('@')) => Ok(text + " "),
        _ => Ok(text),
    }
}

/// `Answer`: `Answered { typed: false }` when the agent has moved on.
pub async fn answer(state: &State, from: &str, session: &str, ask_id: &str, text: &str) -> Response {
    let text = match clean(text) {
        Ok(text) => text,
        Err(e) => return Response::Error(e),
    };
    let mut answered = state.answered().lock().await;
    answered.retain(|_, at| at.elapsed() < AGAIN);
    if answered.contains_key(ask_id) {
        return Response::Answered { typed: false };
    }
    match waiting(state.env(), session).await {
        Ok(Some(ask)) if ask.id == ask_id => {}
        Ok(_) => {
            info!("answer from {from} for {session} not typed: the agent has moved on");
            return Response::Answered { typed: false };
        }
        Err(e) => return Response::Error(format!("{e:#}")),
    }
    // Before the typing: a failure half way must not type it twice.
    answered.insert(ask_id.into(), Instant::now());
    match mm::submit(state.env(), session, &text).await {
        Ok(()) => {
            info!("answer from {from} typed into {session}");
            Response::Answered { typed: true }
        }
        Err(e) => Response::Error(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_one_plain_line() {
        assert_eq!(clean(" yes,\n do  it ").unwrap(), "yes, do it");
        assert_eq!(clean("a\u{1b}[31mb\u{3}\r").unwrap(), "a[31mb");
        assert_eq!(clean("look at @src/a.rs").unwrap(), "look at @src/a.rs ");
        assert_eq!(clean("/usage").unwrap(), "/usage ");
        assert!(clean(" \n\u{7}").is_err());
        assert!(clean(&"x".repeat(LONGEST + 1)).is_err());
    }
}
