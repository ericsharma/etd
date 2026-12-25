//! Pushes from manymux (PLAN-network §4.6). Each etd follows its own
//! machine's node. For its own session that wants someone while nobody is
//! attached, it runs the push command here, if this machine has one, and
//! sends `Notify` to the other machines of the network (a machine with a push
//! command runs it, the others ignore it). Events of other machines (a node
//! also reports the machines it watches) are skipped: their own etd reports
//! them.
//!
//! The push command (`$ETD_NOTIFY_COMMAND`) runs through `/bin/sh -c` with the
//! login environment and `ETD_KIND` (`bell`, `notify`, `exit`), `ETD_MACHINE`
//! (the network's name for the machine), `ETD_SESSION`, `ETD_TITLE`,
//! `ETD_BODY`. It does not run while the app says it is open (`Foreground`).
//!
//! A session whose agent asks something (logbook/ask.rs): the body is the
//! question, `ETD_ASK` its id and `ETD_CATEGORY` `ask-yes` (Yes and Reply on
//! the notification) or `ask` (Reply), et-ios docs/PLAN-focus.md §3.4.
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::logbook::Ask;
use et_proto::network::Network;
use et_proto::{read_frame, write_frame, Note, Request, Response, ALPN};
use iroh::EndpointId;
use manymux::proto::{self as mp, tag, FrameReader};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::server::State;
use crate::tmux::Env;
use crate::{group, mm, network};

/// Longest question in a push: it goes through Apple's servers.
const PUSHED: usize = 160;

/// Longest run of a push command.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

/// What a notification says, or None when an event is not worth one.
/// `machine` is the event's host as the node names it.
pub fn note(event: &mp::HostedEvent) -> Option<Note> {
    let e = &event.event;
    // Somebody is looking at it: they saw it.
    if e.attached > 0 {
        return None;
    }
    let (kind, body) = match &e.kind {
        mp::EventKind::Bell => ("bell", e.title.clone()),
        mp::EventKind::Notify { title, body } => ("notify", if body.is_empty() { title.clone() } else { body.clone() }),
        // A clean exit is not worth an interruption; a failure is.
        mp::EventKind::Exited(code) if *code != 0 => ("exit", format!("ended with code {code}")),
        _ => return None,
    };
    Some(Note { kind: kind.into(), machine: event.host.clone(), session: e.session.clone(), title: e.title.clone(), body })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// This machine's session: push here and tell the other machines.
    Own(Note),
    Skip,
}

/// Where one event goes. The node names its own machine by its host name.
pub fn route(event: &mp::HostedEvent, host_name: &str, network: Option<&Network>, me: EndpointId) -> Route {
    let Some(mut note) = note(event) else {
        return Route::Skip;
    };
    if event.host == host_name {
        if let Some(name) = network.and_then(|n| n.member(&me)).map(|m| m.name.to_string()) {
            note.machine = name;
        }
        return Route::Own(note);
    }
    Route::Skip
}

/// Runs the push command for `note`, unless there is none or the app is open.
pub async fn deliver(state: &State, note: &Note) {
    deliver_with(state, note, &[]).await
}

/// `deliver`, with more variables for the push command: a Board push sets
/// `ETD_TASK` (its task number) and `ETD_CATEGORY` (`review`: Accept and
/// Revise on the notification, PLAN-autopilot §4.1; `confirm`: Confirm and
/// Deny, with `ETD_CONFIRM`, the pending change, Board #41).
pub async fn deliver_with(state: &State, note: &Note, extra: &[(&str, String)]) {
    let Some(command) = state.notify_command() else {
        return;
    };
    if state.app_open() {
        info!("no push for {}/{}: E.T. is open", note.machine, note.session);
        return;
    }
    run(state.env(), command, note, extra).await;
}

/// `deliver` for an agent that asks something.
pub async fn deliver_ask(state: &State, note: &Note, ask: &Ask) {
    let category = if ask.yes { "ask-yes" } else { "ask" };
    deliver_with(state, note, &[("ETD_ASK", ask.id.clone()), ("ETD_CATEGORY", category.into())]).await
}

/// `cmd`'s output. After `limit` it is stopped with all it started: the
/// pushes run one after another, and one that hangs must not hold the next
/// (Board #156).
async fn output(cmd: &mut Command, limit: Duration) -> std::io::Result<std::process::Output> {
    group::run_with_group_timeout(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()), limit, group::GRACE).await
}

/// Runs `command` for one note. Its output goes to the log.
pub async fn run(env: &Env, command: &str, note: &Note, extra: &[(&str, String)]) {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .env_clear()
        .envs(env)
        .envs(extra.iter().map(|(k, v)| (*k, v.as_str())))
        .env("ETD_KIND", &note.kind)
        .env("ETD_MACHINE", &note.machine)
        .env("ETD_SESSION", &note.session)
        .env("ETD_TITLE", &note.title)
        .env("ETD_BODY", &note.body)
        .stdin(Stdio::null());
    match output(&mut cmd, COMMAND_LIMIT).await {
        Ok(out) if out.status.success() => {
            info!("notified: {} {}/{}", note.kind, note.machine, note.session)
        }
        Ok(out) => warn!("notify command: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()),
        Err(e) => warn!("notify command: {e}"),
    }
}

/// Runs `$ETD_ACTIVITY_COMMAND` for one Live Activity push (the Board's
/// machine, PLAN-board 6.1): `ETD_EVENT` (`start`, `update`, `end`),
/// `ETD_AGENT`, `ETD_MACHINE`, `ETD_SESSION`, `ETD_PROJECT`, `ETD_STATE`,
/// `ETD_TASK`, `ETD_SINCE`. Also while the app is open: a Live Activity is
/// not an interruption.
pub async fn activity(env: &Env, command: &str, event: &et_proto::board::ActivityEvent) {
    let (machine, session) = event.parts();
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .env_clear()
        .envs(env)
        .env("ETD_EVENT", event.event)
        .env("ETD_AGENT", &event.agent)
        .env("ETD_MACHINE", machine)
        .env("ETD_SESSION", session)
        .env("ETD_PROJECT", &event.project)
        .env("ETD_STATE", &event.state)
        .env("ETD_TASK", &event.task)
        .env("ETD_SINCE", event.since.to_string())
        .stdin(Stdio::null());
    match output(&mut cmd, COMMAND_LIMIT).await {
        Ok(out) if out.status.success() => info!("live activity: {} {} {}", event.event, event.agent, event.state),
        Ok(out) => warn!("activity command: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()),
        Err(e) => warn!("activity command: {e}"),
    }
}

/// Sends `request` (a note) to every other machine of the network.
async fn forward(state: &State, request: &Request) {
    let endpoint = state.endpoint().clone();
    let me = endpoint.id();
    let Ok(Some(signed)) = network::load(state.paths()) else {
        return;
    };
    let mut tasks = tokio::task::JoinSet::new();
    // The owner's notes never go to a managed machine (plans/003, D5).
    for addr in signed.network.same_side_machines(me).map(|m| m.addr()) {
        let (endpoint, request, id) = (endpoint.clone(), request.clone(), addr.id);
        tasks.spawn(async move {
            let sent = async {
                let conn = tokio::time::timeout(Duration::from_secs(15), endpoint.connect(addr, ALPN)).await.context("timed out")??;
                let (mut send, mut recv) = conn.open_bi().await?;
                write_frame(&mut send, &request).await?;
                send.finish()?;
                let reply = read_frame::<Response>(&mut recv).await?;
                conn.close(0u32.into(), b"sent");
                match reply {
                    Some(Response::Pong) => anyhow::Ok(()),
                    other => bail!("{other:?}"),
                }
            };
            if let Err(e) = sent.await {
                warn!("note not sent to {}: {e:#}", id.fmt_short());
            }
        });
    }
    tasks.join_all().await;
}

/// This machine's session wants someone: pushes here and tells the others.
async fn own(state: Arc<State>, mut note: Note) {
    let ask = if note.kind == "exit" { None } else { crate::answer::for_push(state.env(), &note.session).await };
    let request = match ask {
        Some(ask) => {
            note.body = crate::logbook::ask::cut(&ask.text, PUSHED);
            deliver_ask(&state, &note, &ask).await;
            Request::NotifyAsk { note, ask }
        }
        None => {
            deliver(&state, &note).await;
            Request::Notify { note }
        }
    };
    forward(&state, &request).await;
}

/// Follows this machine's node until the feed ends. Errors say why.
async fn follow_once(state: &Arc<State>) -> anyhow::Result<()> {
    // `mm agent` starts a node when none answers. That node is not the user's
    // service, which then finds its socket taken and restarts forever (seen
    // after `etd install`, which starts etd first). Wait for the node instead.
    if !mm::node_running(state.env()).await {
        bail!("no manymux node yet");
    }
    let mut child = mm::agent_local(state.env())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start `mm agent`")?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let mut reader = FrameReader::new(child.stdout.take().context("stdout")?);
    mp::write_msg(&mut stdin, tag::REQUEST, &mp::Request::Events).await?;
    match reader.next().await?.context("mm agent ended")? {
        frame if frame.tag == tag::RESPONSE => match mp::decode::<mp::Response>(&frame.body)? {
            mp::Response::Ok => {}
            other => bail!("events refused: {other:?}"),
        },
        frame => bail!("unexpected frame {:#x}", frame.tag),
    }
    info!("following manymux events");
    // As the node names it: `mac`, where gethostname can say `mac.local`.
    let host_name = manymux::hosts::this_machine();
    let me = state.endpoint().id();
    // stdin stays open: closing it would end the feed.
    while let Some(frame) = reader.next().await? {
        if frame.tag != tag::EVENT {
            continue;
        }
        let event: mp::HostedEvent = mp::decode(&frame.body)?;
        debug!("event: {} {}: {:?}", event.host, event.event.session, event.event.kind);
        let signed = network::load(state.paths()).ok().flatten();
        match route(&event, host_name, signed.as_ref().map(|s| &s.network), me) {
            Route::Own(note) => {
                // In the background: a machine that is off must not hold up
                // the next events.
                let state = state.clone();
                tokio::spawn(own(state, note));
            }
            Route::Skip => {}
        }
    }
    Ok(())
}

/// Follows forever, starting again after an error or a node restart.
pub async fn follow(state: Arc<State>) {
    let mut delay = Duration::from_secs(2);
    loop {
        match follow_once(&state).await {
            Ok(()) => {
                info!("manymux event feed ended; following again");
                delay = Duration::from_secs(2);
            }
            Err(e) => {
                warn!("manymux events: {e:#}; again in {delay:?}");
                delay = (delay * 2).min(Duration::from_secs(60));
            }
        }
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use et_proto::network::{Kind, State as Member};

    fn event(host: &str, kind: mp::EventKind, attached: usize) -> mp::HostedEvent {
        mp::HostedEvent {
            host: host.into(),
            event: mp::SessionEvent { session: "claude".into(), title: "fix the build".into(), kind, attached, host_attached: 0 },
        }
    }

    #[tokio::test]
    async fn a_push_command_that_hangs_is_killed() {
        let sh = |script: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(script).stdin(Stdio::null());
            cmd
        };
        let out = output(&mut sh("echo sent; exit 3"), Duration::from_secs(20)).await.unwrap();
        assert_eq!((out.status.code(), out.stdout.as_slice()), (Some(3), &b"sent\n"[..]));
        // Its own child holds the output open too.
        let begun = std::time::Instant::now();
        let e = output(&mut sh("sleep 60 & sleep 60"), Duration::from_millis(200)).await.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert!(begun.elapsed() < Duration::from_secs(20));
    }

    /// Dropped before its end (its caller gave up), it stops all it started.
    #[tokio::test]
    async fn a_push_command_given_up_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!("sleep 60 & echo $! > {}; wait", pidfile.display())).stdin(Stdio::null());
        let mut ran = Box::pin(output(&mut cmd, Duration::from_secs(60)));
        let pid = tokio::select! {
            _ = &mut ran => panic!("ended"),
            pid = crate::group::testing::pid_in(&pidfile) => pid,
        };
        drop(ran);
        assert!(crate::group::testing::ends(pid).await, "sleep {pid} still runs");
    }

    #[test]
    fn only_unseen_events_worth_a_push() {
        let bell = note(&event("gmktec", mp::EventKind::Bell, 0)).unwrap();
        assert_eq!(
            (bell.kind.as_str(), bell.machine.as_str(), bell.session.as_str(), bell.body.as_str()),
            ("bell", "gmktec", "claude", "fix the build")
        );
        assert!(note(&event("gmktec", mp::EventKind::Bell, 1)).is_none(), "someone is attached");
        let n = note(&event("gmktec", mp::EventKind::Notify { title: "t".into(), body: "b".into() }, 0)).unwrap();
        assert_eq!((n.kind.as_str(), n.body.as_str()), ("notify", "b"));
        assert_eq!(note(&event("gmktec", mp::EventKind::Exited(3), 0)).unwrap().body, "ended with code 3");
        assert!(note(&event("gmktec", mp::EventKind::Exited(0), 0)).is_none());
        assert!(note(&event("gmktec", mp::EventKind::TitleChanged("x".into()), 0)).is_none());
        assert!(note(&event("gmktec", mp::EventKind::Started, 0)).is_none());
    }

    #[test]
    fn routes_own_and_skips_other_machines() {
        let key = iroh::SecretKey::generate();
        let me = iroh::SecretKey::generate().public();
        let gmktec = iroh::SecretKey::generate().public();
        let mut net = Network::new(&key, "home", me, "mac-mini");
        // Own events carry the host name; the note uses the network's name.
        match route(&event("m1-mini", mp::EventKind::Bell, 0), "m1-mini", Some(&net), me) {
            Route::Own(n) => assert_eq!(n.machine, "mac-mini"),
            other => panic!("{other:?}"),
        }
        // Another machine's event: its own etd reports it.
        net.set(gmktec, Member::Member { name: "gmktec".into(), kind: Kind::Machine }, me);
        assert_eq!(route(&event("gmktec", mp::EventKind::Bell, 0), "m1-mini", Some(&net), me), Route::Skip);
        assert_eq!(route(&event("m1-mini", mp::EventKind::Bell, 1), "m1-mini", Some(&net), me), Route::Skip);
    }
}
