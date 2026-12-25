//! Answering an agent from the app without its terminal (et-ios
//! docs/PLAN-focus.md §3.4): `Answer` types the owner's words into the
//! agent's session, but only while the agent still waits at the message the
//! owner saw. The transcript on this machine decides, not the archive's
//! copy, which is some seconds old.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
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

/// The answers typed here.
#[derive(Debug, Default)]
pub struct Answered {
    /// When, by `Ask::id`.
    typed: Mutex<HashMap<String, Instant>>,
    /// By session: one answer waits for the one before it there.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Answered {
    async fn turn(&self, session: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.turns.lock().unwrap();
            // Nobody has or waits for the others.
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            turns.entry(session.to_string()).or_default().clone()
        };
        turn.lock_owned().await
    }

    fn has(&self, ask_id: &str) -> bool {
        let mut typed = self.typed.lock().unwrap();
        typed.retain(|_, at| at.elapsed() < AGAIN);
        typed.contains_key(ask_id)
    }

    fn add(&self, ask_id: &str) {
        self.typed.lock().unwrap().insert(ask_id.into(), Instant::now());
    }
}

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
    let answered = state.answered();
    let _turn = answered.turn(session).await;
    if answered.has(ask_id) {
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
    match type_answer(state, session, ask_id, &text).await {
        Ok(()) => {
            info!("answer from {from} typed into {session}");
            Response::Answered { typed: true }
        }
        Err(e) => {
            info!("answer from {from} for {session}: {e:#}");
            Response::Error(format!("{e:#}"))
        }
    }
}

/// As `mm::submit`, but Enter only while the agent still asks the same: it
/// could confirm another dialog.
async fn type_answer(state: &State, session: &str, ask_id: &str, text: &str) -> anyhow::Result<()> {
    let mut typing = mm::Typing::start(state.env(), session).await?;
    typing.keys(text).await?;
    // From here on, a second try would type it twice.
    state.answered().add(ask_id);
    let (there, asks) = tokio::join!(typing.wait(mm::BEFORE_ENTER), waiting(state.env(), session));
    there?;
    let same = asks?.is_some_and(|ask| ask.id == ask_id);
    if same {
        typing.keys("\r").await?;
    }
    typing.end().await;
    anyhow::ensure!(same, "{session} went on while the answer was typed: it is in the input box there, not sent");
    Ok(())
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
    /// A manymux node with sessions whose "agents" (a `sleep`) wait with a
    /// question each: its id is `<session>1`.
    struct Fake {
        dir: tempfile::TempDir,
        agents: Vec<(String, std::process::Child)>,
        /// Attaches that are refused, from now.
        refuse: Mutex<u32>,
        /// What was typed, by session.
        typed: Mutex<HashMap<String, String>>,
    }

    impl Fake {
        fn transcript(&self, session: &str) -> std::path::PathBuf {
            self.dir.path().join(format!(".claude/projects/x/{session}.jsonl"))
        }

        fn typed(&self, session: &str) -> String {
            self.typed.lock().unwrap().get(session).cloned().unwrap_or_default()
        }

        /// In the session `slow` an attach is never answered; in `quick` the
        /// owner answers in the terminal as soon as something is typed.
        async fn serve(self: Arc<Self>, node: tokio::net::UnixStream) -> anyhow::Result<()> {
            use manymux::proto::{self as mp, tag, FrameReader};
            let (read, mut write) = node.into_split();
            let mut reader = FrameReader::new(read);
            let Some(request) = reader.next().await? else { return Ok(()) };
            let size = mp::Size::new(80, 24);
            let session = match mp::decode::<mp::Request>(&request.body)? {
                mp::Request::List => {
                    let info = |(name, agent): &(String, std::process::Child)| mp::SessionInfo {
                        name: name.clone(),
                        title: String::new(),
                        command: String::new(),
                        pid: agent.id(),
                        size,
                        attached: 0,
                        idle: 0,
                        bells: 0,
                        started: std::time::SystemTime::now(),
                        node: String::new(),
                    };
                    let list = self.agents.iter().map(info).collect();
                    return mp::write_msg(&mut write, tag::RESPONSE, &mp::Response::Sessions(list)).await;
                }
                mp::Request::Attach { name, .. } => name,
                other => panic!("{other:?}"),
            };
            if session == "slow" {
                std::future::pending::<()>().await;
            }
            let refused = {
                let mut refuse = self.refuse.lock().unwrap();
                let some = *refuse > 0;
                *refuse -= u32::from(some);
                some
            };
            if refused {
                return mp::write_msg(&mut write, tag::RESPONSE, &mp::Response::Error("busy".into())).await;
            }
            let attached =
                mp::Response::Attached { size, paste: false, scroll: false, rename: false, events: false, read_only: false, reuse: false };
            mp::write_msg(&mut write, tag::RESPONSE, &attached).await?;
            while let Some(frame) = reader.next().await?.filter(|f| f.tag == tag::DATA) {
                self.typed.lock().unwrap().entry(session.clone()).or_default().push_str(std::str::from_utf8(&frame.body)?);
                if session == "quick" {
                    let line = serde_json::json!({"type": "user", "uuid": "p", "message": {"content": "no"}});
                    std::fs::write(self.transcript(&session), std::fs::read_to_string(self.transcript(&session))? + &format!("{line}\n"))?;
                }
            }
            Ok(())
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            for (_, agent) in &mut self.agents {
                let _ = agent.kill();
                let _ = agent.wait();
            }
        }
    }

    fn fake(sessions: &[&str]) -> (Arc<Fake>, Arc<State>) {
        let dir = tempfile::tempdir().unwrap();
        let sleep = || std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let agents = sessions.iter().map(|name| (name.to_string(), sleep())).collect();
        let fake = Arc::new(Fake { dir, agents, refuse: Mutex::default(), typed: Mutex::default() });
        let home = fake.dir.path();
        std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        std::fs::create_dir_all(home.join(".claude/projects/x")).unwrap();
        for (name, agent) in &fake.agents {
            let pid = agent.id();
            let file = serde_json::json!({"pid": pid, "sessionId": name, "cwd": "/", "status": "idle"}).to_string();
            std::fs::write(home.join(format!(".claude/sessions/{pid}.json")), file).unwrap();
            let content = serde_json::json!([{"type": "text", "text": "Shall I push it?"}]);
            let message = serde_json::json!({"stop_reason": "end_turn", "content": content});
            let line = serde_json::json!({"type": "assistant", "uuid": format!("{name}1"), "message": message});
            std::fs::write(fake.transcript(name), format!("{line}\n")).unwrap();
        }
        let socket = home.join("mm.sock");
        let mut env: Env = std::env::vars().filter(|(k, _)| k != "CLAUDE_CONFIG_DIR").collect();
        env.insert("HOME".into(), home.display().to_string());
        env.insert("ETD_MM_SOCKET".into(), socket.display().to_string());
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let node = Arc::downgrade(&fake);
        tokio::spawn(async move {
            while let (Ok((stream, _)), Some(fake)) = (listener.accept().await, node.upgrade()) {
                tokio::spawn(fake.serve(stream));
            }
        });
        let state = State::new(crate::config::Paths::at(home.join("etd")), env);
        (fake, state)
    }

    /// Nothing was typed: the owner taps again, and it goes in.
    #[tokio::test]
    async fn an_answer_that_was_not_typed_can_be_sent_again() {
        let (fake, state) = fake(&["a"]);
        *fake.refuse.lock().unwrap() = 1;
        let send = || answer(&state, "phone", "a", "a1", "yes");
        assert!(matches!(send().await, Response::Error(e) if e.contains("busy")));
        assert_eq!(send().await, Response::Answered { typed: true });
        assert_eq!(fake.typed("a"), "yes\r");
        assert_eq!(send().await, Response::Answered { typed: false }, "but not twice");
        assert_eq!(fake.typed("a"), "yes\r");
    }

    #[tokio::test]
    async fn an_answer_does_not_wait_for_another_sessions() {
        let (fake, state) = fake(&["slow", "b"]);
        let stuck = tokio::spawn({
            let state = state.clone();
            async move { answer(&state, "phone", "slow", "slow1", "yes").await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let quick = tokio::time::timeout(Duration::from_secs(5), answer(&state, "phone", "b", "b1", "yes"));
        assert_eq!(quick.await.expect("it waits for the other session"), Response::Answered { typed: true });
        assert_eq!(fake.typed("b"), "yes\r");
        assert!(!stuck.is_finished());
        stuck.abort();
    }

    /// The owner answered in the terminal at the same moment: Enter would
    /// confirm whatever is there now.
    #[tokio::test]
    async fn enter_is_not_pressed_when_the_agent_went_on() {
        let (fake, state) = fake(&["quick"]);
        let got = answer(&state, "phone", "quick", "quick1", "yes").await;
        assert!(matches!(&got, Response::Error(e) if e.contains("not sent")), "{got:?}");
        assert_eq!(fake.typed("quick"), "yes");
    }
}
