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
//!
//! A file that waits for a device (inbox.rs): `ETD_KIND` is `file`, and the
//! push is for the device `ETD_TARGET` (its endpoint id) alone. `ETD_MACHINE`
//! has the file, `ETD_FILE` is its hash, `ETD_TITLE` its name.
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context};
use et_proto::logbook::Ask;
use et_proto::network::{Kind, Network};
use et_proto::{read_frame, write_frame, InboxItem, Note, Request, Response};
use iroh::EndpointId;
use manymux::proto::{self as mp, tag};
use tokio::process::Command;
use tracing::{debug, info, warn};

use crate::server::State;
use crate::tmux::Env;
use crate::{group, mm, network};

/// Longest question in a push: it goes through Apple's servers.
const PUSHED: usize = 160;

/// Longest run of a push command.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);

/// Longest note to another machine: it answers after its push command.
const FORWARD_LIMIT: Duration = Duration::from_secs(60);
/// A session's pushes of one kind come at least this far apart. A program can
/// ring many times a second.
const GAP: Duration = Duration::from_secs(5);
/// Longest text of one variable of the push command, in characters.
const LONGEST: usize = 4000;
/// Longest wait before etd looks again for the node.
const RETRY_MOST: Duration = Duration::from_secs(10);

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
    // An older etd that gets it has no `var` of its own.
    Some(Note { kind: kind.into(), machine: event.host.clone(), session: e.session.clone(), title: var(&e.title), body: var(&body) })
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

/// A file waits for the device `to`: pushes here and tells the others.
pub(crate) async fn file(state: &Arc<State>, to: EndpointId, item: InboxItem) {
    let request = Request::NotifyFile { to, item: item.clone() };
    tokio::join!(deliver_file(state, to, &item), forward(state, request));
}

/// `deliver` for a file that waits for the device `to`. Only its own app
/// holds the push back: another device that is open shows nothing of it.
pub async fn deliver_file(state: &State, to: EndpointId, item: &InboxItem) {
    let Some(command) = state.notify_command() else {
        return;
    };
    if !state.peer(&to).is_some_and(|p| p.kind == Kind::Device) {
        warn!("no push for a file on {}: {} is not a device of the network", item.machine, to.fmt_short());
        return;
    }
    if state.app_open_on(&to) {
        info!("no push for a file on {}: E.T. is open on {}", item.machine, to.fmt_short());
        return;
    }
    let body = format!("{} ({})", item.name, crate::text::size(item.size));
    let note = Note { kind: "file".into(), machine: item.machine.clone(), session: String::new(), title: item.name.clone(), body };
    let hash = iroh_blobs::Hash::from_bytes(item.hash).to_hex().to_string();
    run(state.env(), command, &note, &[("ETD_TARGET", to.to_string()), ("ETD_FILE", hash)]).await;
}

/// `cmd`'s output. After `limit` it is stopped with all it started: the
/// pushes run one after another, and one that hangs must not hold the next
/// (Board #156).
async fn output(cmd: &mut Command, limit: Duration) -> std::io::Result<std::process::Output> {
    group::run_with_group_timeout(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()), limit, group::GRACE).await
}

/// `text` for a variable of a command. A null byte in it, and the command
/// would not start; the text can come from any program in a terminal.
fn var(text: &str) -> String {
    text.chars().filter(|c| *c != '\0').take(LONGEST).collect()
}

/// Runs `command` for one note. Its output goes to the log.
pub async fn run(env: &Env, command: &str, note: &Note, extra: &[(&str, String)]) {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .env_clear()
        .envs(env)
        .envs(extra.iter().map(|(k, v)| (*k, var(v))))
        .env("ETD_KIND", var(&note.kind))
        .env("ETD_MACHINE", var(&note.machine))
        .env("ETD_SESSION", var(&note.session))
        .env("ETD_TITLE", var(&note.title))
        .env("ETD_BODY", var(&note.body))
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
        .env("ETD_AGENT", var(&event.agent))
        .env("ETD_MACHINE", var(machine))
        .env("ETD_SESSION", var(session))
        .env("ETD_PROJECT", var(&event.project))
        .env("ETD_STATE", var(&event.state))
        .env("ETD_TASK", var(&event.task))
        .env("ETD_SINCE", event.since.to_string())
        .stdin(Stdio::null());
    match output(&mut cmd, COMMAND_LIMIT).await {
        Ok(out) if out.status.success() => info!("live activity: {} {} {}", event.event, event.agent, event.state),
        Ok(out) => warn!("activity command: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()),
        Err(e) => warn!("activity command: {e}"),
    }
}

/// A push for this machine's session `session` that etd itself sends (a
/// watch's match, watch.rs): here, and to the other machines, as for an
/// event of the node. It opens that session.
pub(crate) async fn push_own(state: &Arc<State>, session: &str, title: &str, body: &str) {
    let me = state.endpoint().id();
    let machine = network::load(state.paths())
        .ok()
        .flatten()
        .and_then(|signed| signed.network.member(&me).map(|m| m.name.to_string()))
        .unwrap_or_else(|| manymux::hosts::this_machine().to_string());
    let note = Note { kind: "notify".into(), machine, session: session.into(), title: var(title), body: var(body) };
    tokio::join!(deliver(state, &note), forward(state, Request::Notify { note: note.clone() }));
}

/// Sends `request` (a note) to every other machine of the network.
async fn forward(state: &Arc<State>, request: Request) {
    let me = state.endpoint().id();
    let Ok(Some(signed)) = network::load(state.paths()) else {
        return;
    };
    let request = Arc::new(request);
    let mut tasks = tokio::task::JoinSet::new();
    // The owner's notes never go to a managed machine (plans/003, D5).
    for id in signed.network.same_side_machines(me).map(|m| m.id) {
        let (state, request) = (state.clone(), request.clone());
        tasks.spawn(async move {
            let sent = tokio::time::timeout(FORWARD_LIMIT, send(&state, id, &request)).await;
            if let Err(e) = sent.context("no answer").and_then(|sent| sent) {
                warn!("note not sent to {}: {e:#}", id.fmt_short());
            }
        });
    }
    tasks.join_all().await;
}

/// Sends a note to the machine `id`, on the connection that is open already,
/// if there is one. It can be a dead one, of a machine that started again:
/// then once more, on a new one.
async fn send(state: &State, id: EndpointId, request: &Request) -> anyhow::Result<()> {
    let mut again = true;
    loop {
        let conn = state.connections().to(state.endpoint(), id).await?;
        let sent = async {
            let (mut send, mut recv) = conn.open_bi().await?;
            write_frame(&mut send, request).await?;
            send.finish()?;
            match read_frame::<Response>(&mut recv).await? {
                Some(Response::Pong) => anyhow::Ok(()),
                other => bail!("{other:?}"),
            }
        };
        match sent.await {
            Err(_) if again && conn.close_reason().is_some() => again = false,
            sent => return sent,
        }
    }
}

/// This machine's session wants someone: pushes here and tells the others, at
/// the same time. The phone may hang on another machine's command, and must
/// not wait for this one's.
async fn own(state: Arc<State>, mut note: Note) {
    let ask = if note.kind == "exit" { None } else { crate::answer::for_push(state.env(), &note.session).await };
    match ask {
        Some(ask) => {
            note.body = crate::text::cut(&ask.text, PUSHED);
            let request = Request::NotifyAsk { note: note.clone(), ask: ask.clone() };
            tokio::join!(deliver_ask(&state, &note, &ask), forward(&state, request));
        }
        None => {
            let request = Request::Notify { note: note.clone() };
            tokio::join!(deliver(&state, &note), forward(&state, request));
        }
    }
}

/// By session and kind, those with a push in the last `GAP`: the latest note
/// since, which goes when that is over. Those between are not pushed.
#[derive(Debug, Clone, Default)]
struct Pushes(Arc<Mutex<HashMap<Key, Option<Note>>>>);

/// Session and kind.
type Key = (String, String);

impl Pushes {
    /// Calls `push` (which must not block) with `note`: now, or at the end of
    /// the `gap` if no later note takes its place.
    fn add(&self, note: Note, gap: Duration, push: impl Fn(Note) + Send + 'static) {
        let key = (note.session.clone(), note.kind.clone());
        {
            let mut waiting = self.0.lock().unwrap();
            if let Some(next) = waiting.get_mut(&key) {
                *next = Some(note);
                return;
            }
            waiting.insert(key.clone(), None);
        }
        push(note);
        let waiting = self.0.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(gap).await;
                let next = {
                    let mut waiting = waiting.lock().unwrap();
                    let next = waiting.get_mut(&key).and_then(Option::take);
                    if next.is_none() {
                        waiting.remove(&key);
                    }
                    next
                };
                match next {
                    Some(note) => push(note),
                    None => return,
                }
            }
        });
    }
}

/// Follows this machine's node until the feed ends. Errors say why. It speaks
/// to the node's socket: `mm agent` would start a node when none answers,
/// which is not the user's service's. That one then finds its socket taken and
/// restarts forever (seen after `etd install`, which starts etd first).
async fn follow_once(state: &Arc<State>, pushes: &Pushes) -> anyhow::Result<()> {
    // The writing end stays open: closing it would end the feed.
    let (mut reader, mut write) = mm::node(state.env()).await?;
    mp::write_msg(&mut write, tag::REQUEST, &mp::Request::Events).await?;
    match mm::answer(&mut reader).await? {
        mp::Response::Ok => {}
        other => bail!("events refused: {other:?}"),
    }
    info!("following manymux events");
    let _following = state.following();
    // As the node names it: `mac`, where gethostname can say `mac.local`.
    let host_name = manymux::hosts::this_machine();
    let me = state.endpoint().id();
    while let Some(frame) = reader.next().await? {
        if frame.tag != tag::EVENT {
            continue;
        }
        let mut event: mp::HostedEvent = mp::decode(&frame.body)?;
        // etd's own followers of a session (watch.rs) are nobody looking.
        if event.host == host_name {
            event.event.attached = event.event.attached.saturating_sub(state.watches().followers(&event.event.session));
        }
        debug!("event: {} {}: {:?}", event.host, event.event.session, event.event.kind);
        // Most events (each new title) are worth nothing: no file is read for
        // them. The network only gives the note its machine's name.
        if route(&event, host_name, None, me) == Route::Skip {
            continue;
        }
        let signed = network::load(state.paths()).ok().flatten();
        if let Route::Own(note) = route(&event, host_name, signed.as_ref().map(|s| &s.network), me) {
            let state = state.clone();
            // In the background: a machine that is off must not hold up the
            // next events.
            pushes.add(note, GAP, move |note| {
                tokio::spawn(own(state.clone(), note));
            });
        }
    }
    Ok(())
}

/// Follows forever, starting again after an error or a node restart.
pub async fn follow(state: Arc<State>) {
    let first = Duration::from_secs(2);
    let (mut delay, mut said) = (first, String::new());
    let pushes = Pushes::default();
    loop {
        match follow_once(&state, &pushes).await {
            Ok(()) => {
                info!("manymux event feed ended; following again");
                (delay, said) = (first, String::new());
            }
            Err(e) => {
                // Once for each reason: a machine can have no node for days.
                let why = format!("{e:#}");
                if why != said {
                    warn!("manymux events: {why}; etd looks again every {} s", RETRY_MOST.as_secs());
                    said = why;
                }
                delay = (delay * 2).min(RETRY_MOST);
            }
        }
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use et_proto::network::State as Member;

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

    /// No environment variable can hold a null byte: the command would not
    /// start at all.
    #[tokio::test]
    async fn a_null_byte_in_a_title_loses_no_push() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("notes");
        let command = format!("echo \"$ETD_TITLE|$ETD_BODY|$ETD_X\" >> '{}'", to.display());
        let of = |s: &str| s.to_string();
        let note = Note { kind: of("bell"), machine: of("m"), session: of("s"), title: of("a\0b"), body: of("\0c") };
        let env: Env = std::env::vars().collect();
        run(&env, &command, &note, &[("ETD_X", of("d\0"))]).await;
        assert_eq!(std::fs::read_to_string(&to).unwrap_or_default(), "ab|c|d\n");
    }

    /// The first at once, then the latest after each gap; each session and
    /// kind by itself.
    #[tokio::test]
    async fn notes_that_come_fast_are_one() {
        let (pushes, gap) = (Pushes::default(), Duration::from_millis(300));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let add = |session: &str, kind: &str, body: &str| {
            let of = |s: &str| s.to_string();
            let note = Note { kind: of(kind), machine: of("m"), session: of(session), title: String::new(), body: of(body) };
            let tx = tx.clone();
            pushes.add(note, gap, move |note| drop(tx.send(format!("{} {} {}", note.session, note.kind, note.body))));
        };
        for n in 1..=20 {
            add("a", "bell", &n.to_string());
        }
        add("b", "bell", "1");
        add("a", "exit", "1");
        let mut now = vec![];
        while let Ok(got) = rx.try_recv() {
            now.push(got);
        }
        assert_eq!(now, ["a bell 1", "b bell 1", "a exit 1"]);
        assert_eq!(tokio::time::timeout(gap * 20, rx.recv()).await.unwrap().unwrap(), "a bell 20");
        assert!(tokio::time::timeout(gap * 3, rx.recv()).await.is_err(), "nothing else waits");
        assert!(pushes.0.lock().unwrap().is_empty());
        add("a", "bell", "21");
        assert_eq!(rx.try_recv().unwrap(), "a bell 21");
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
