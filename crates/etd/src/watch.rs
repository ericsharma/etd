//! Watch for this (et-ios Board #353, `et_proto::watch`): a device asks this
//! machine to tell it once when literal text appears in the future output of
//! one of its manymux sessions. etd follows that session read-only through
//! the node, as a terminal that looks on: the screen it gets first (what was
//! there before) does not count, the text is matched across output chunks
//! without styling, and the one push opens that session. A watch ends with
//! its session (also when another session takes its name), at its time, when
//! cancelled, or when etd stops: watches are in memory only. etd's own
//! followers are nobody looking: events.rs still pushes for the session.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::bail;
use et_proto::board::session_ok;
use et_proto::network::Kind;
use et_proto::watch::{self, Op, Reply, State as Standing, Watch};
use et_proto::Response;
use manymux::proto::{self as mp, tag};
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::server::State;
use crate::{config, events, mm};

/// How long the follower waits before it attaches again, after its
/// connection to the node broke, and how many failures in a row end it.
const AGAIN: Duration = Duration::from_secs(2);
const TRIES: u32 = 30;

// MARK: - Matching

/// Finds a watch's text in a terminal's output, chunk after chunk. Escape
/// sequences (colors, the cursor, titles) are no text; a cursor move to the
/// right is a space; a new line, or a jump of the cursor, starts the line
/// again; spaces count as one, as in the text.
pub struct Matcher {
    text: String,
    /// The current line so far, at most `keep` characters.
    line: String,
    keep: usize,
    /// The first bytes of a character that the next chunk completes.
    partial: Vec<u8>,
    escape: Escape,
}

#[derive(Debug, Clone, PartialEq)]
enum Escape {
    None,
    Started,
    /// Its parameters so far.
    Csi(usize),
    /// A string up to BEL or ESC \ (OSC, DCS, APC, PM, SOS).
    Text,
    TextEnd,
    /// One more character: a character set.
    Charset,
}

/// What one character did.
enum Step {
    Nothing,
    /// The line ends with the text now.
    Matched,
    /// A new line, or the cursor jumped: the line starts again.
    Break,
}

impl Matcher {
    pub fn new(text: &str) -> Matcher {
        let text = watch::text_ok(text).unwrap_or_default();
        let keep = (text.chars().count() * 2).max(watch::MAX_LINE);
        Matcher { text, line: String::new(), keep, partial: vec![], escape: Escape::None }
    }

    /// The output starts again (another attach): nothing before counts.
    pub fn restart(&mut self) {
        self.line.clear();
        self.partial.clear();
        self.escape = Escape::None;
    }

    /// The line the text appeared in, to its end or to the end of this
    /// chunk, when this chunk completes the text.
    pub fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        if self.text.is_empty() {
            return None;
        }
        let mut data = std::mem::take(&mut self.partial);
        data.extend_from_slice(bytes);
        let text = match std::str::from_utf8(&data) {
            Ok(text) => text.to_string(),
            // A character cut at the end of the chunk: the next one has the rest.
            Err(e) if e.error_len().is_none() => {
                self.partial = data[e.valid_up_to()..].to_vec();
                String::from_utf8_lossy(&data[..e.valid_up_to()]).into_owned()
            }
            Err(_) => String::from_utf8_lossy(&data).into_owned(),
        };
        // Found, and its line still goes on.
        let (mut found, mut open) = (None, false);
        for c in text.chars() {
            match self.char(c) {
                Step::Matched => open |= found.is_none(),
                Step::Break => {
                    if open {
                        (found, open) = (Some(self.shown()), false);
                    }
                    self.line.clear();
                }
                Step::Nothing => {}
            }
        }
        if open {
            found = Some(self.shown());
        }
        found
    }

    fn char(&mut self, c: char) -> Step {
        match std::mem::replace(&mut self.escape, Escape::None) {
            Escape::None => match c {
                '\u{1b}' => self.escape = Escape::Started,
                '\r' | '\n' | '\u{b}' | '\u{c}' => return Step::Break,
                '\t' => return self.push(' '),
                c if c.is_control() => {}
                c => return self.push(c),
            },
            Escape::Started => {
                self.escape = match c {
                    '[' => Escape::Csi(0),
                    ']' | 'P' | '_' | '^' | 'X' => Escape::Text,
                    '(' | ')' | '*' | '+' | '#' | '%' => Escape::Charset,
                    _ => Escape::None,
                }
            }
            Escape::Csi(n) => match c {
                '\u{40}'..='\u{7e}' => match c {
                    'C' => return self.push(' '),
                    'A' | 'B' | 'E' | 'F' | 'H' | 'f' | 'd' | 'J' => return Step::Break,
                    _ => {}
                },
                _ => self.escape = Escape::Csi(n + 1),
            },
            Escape::Text => {
                self.escape = match c {
                    '\u{7}' => Escape::None,
                    '\u{1b}' => Escape::TextEnd,
                    _ => Escape::Text,
                }
            }
            Escape::TextEnd => self.escape = if c == '\\' { Escape::None } else { Escape::Text },
            Escape::Charset => {}
        }
        Step::Nothing
    }

    fn push(&mut self, c: char) -> Step {
        let c = if c.is_whitespace() { ' ' } else { c };
        if c == ' ' && (self.line.is_empty() || self.line.ends_with(' ')) {
            return Step::Nothing;
        }
        self.line.push(c);
        let count = self.line.chars().count();
        if count > self.keep * 2 {
            let cut = self.line.char_indices().nth(count - self.keep).map_or(0, |(i, _)| i);
            self.line.drain(..cut);
        }
        if self.line.ends_with(&self.text) {
            Step::Matched
        } else {
            Step::Nothing
        }
    }

    /// The line as far as it came, at most `MAX_LINE` characters of its end.
    fn shown(&self) -> String {
        let line = self.line.trim();
        let count = line.chars().count();
        line.chars().skip(count.saturating_sub(watch::MAX_LINE)).collect()
    }
}

// MARK: - The watches

#[derive(Debug)]
struct Entry {
    watch: Watch,
    /// Wakes the follower when the watch is cancelled.
    stop: Arc<Notify>,
}

#[derive(Debug, Default)]
struct Inner {
    next: u64,
    entries: Vec<Entry>,
}

impl Inner {
    /// Ended ones go `KEEP_ENDED` after they ended.
    fn prune(&mut self, now: u64) {
        self.entries.retain(|e| e.watch.at.is_none_or(|at| now.saturating_sub(at) < watch::KEEP_ENDED));
    }

    fn watching(&mut self, id: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.watch.id == id && e.watch.state == Standing::Watching)
    }
}

/// The watches of this machine.
#[derive(Debug, Default)]
pub struct Watches(Mutex<Inner>);

impl Watches {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `add` from `kind` member `device`. `running`: when the session of that
    /// name here started, if one runs.
    pub fn add(
        &self,
        kind: Kind,
        (session, started, text, until): (&str, u64, &str, Option<u64>),
        running: Option<u64>,
        now: u64,
    ) -> Result<Watch, String> {
        if kind != Kind::Device {
            return Err("only the owner's devices watch a session".into());
        }
        if !session_ok(session) {
            return Err(format!("{session:?}: not a session name"));
        }
        let Some(text) = watch::text_ok(text) else {
            return Err(format!("nothing to watch for, or more than {} characters", watch::MAX_TEXT));
        };
        match running {
            None => return Err(format!("{session} does not run on this machine (any more)")),
            // The app reads the start as etd does (et-link's whole seconds).
            Some(at) if at != started => {
                return Err(format!("another session runs under the name {session} now: watch it from its own terminal"))
            }
            Some(_) => {}
        }
        match until {
            Some(until) if until <= now => return Err("that time has passed".into()),
            Some(until) if until > now + watch::MAX_FOR => return Err("a watch waits a day at most".into()),
            _ => {}
        }
        let mut inner = self.lock();
        inner.prune(now);
        if inner.entries.iter().filter(|e| e.watch.state == Standing::Watching).count() >= watch::MAX_WATCHING {
            return Err(format!("{} watches at a time on one machine", watch::MAX_WATCHING));
        }
        inner.next += 1;
        let watch = Watch {
            id: inner.next,
            session: session.into(),
            started,
            text,
            created: now,
            until,
            state: Standing::Watching,
            at: None,
            why: String::new(),
        };
        inner.entries.push(Entry { watch: watch.clone(), stop: Arc::new(Notify::new()) });
        Ok(watch)
    }

    /// Those that watch, and those that ended in the last `KEEP_ENDED`, the
    /// newest first.
    pub fn list(&self, now: u64) -> Vec<Watch> {
        let mut inner = self.lock();
        inner.prune(now);
        inner.entries.iter().rev().map(|e| e.watch.clone()).collect()
    }

    pub fn cancel(&self, id: u64, now: u64) -> Result<(), String> {
        let mut inner = self.lock();
        let entry = inner.watching(id).ok_or_else(|| format!("no watch {id} that still watches"))?;
        (entry.watch.state, entry.watch.at) = (Standing::Cancelled, Some(now));
        entry.stop.notify_one();
        Ok(())
    }

    /// The text appeared: true the first time only, when the push goes.
    pub fn matched(&self, id: u64, line: &str, now: u64) -> bool {
        let mut inner = self.lock();
        let Some(entry) = inner.watching(id) else { return false };
        (entry.watch.state, entry.watch.at, entry.watch.why) = (Standing::Matched, Some(now), line.into());
        true
    }

    /// No more, without a match.
    pub fn ended(&self, id: u64, state: Standing, why: &str, now: u64) {
        if let Some(entry) = self.lock().watching(id) {
            (entry.watch.state, entry.watch.at, entry.watch.why) = (state, Some(now), why.into());
        }
    }

    fn stop(&self, id: u64) -> Option<Arc<Notify>> {
        self.lock().entries.iter().find(|e| e.watch.id == id).map(|e| e.stop.clone())
    }

    /// etd's own followers of `session` now: nobody who looks at it.
    pub fn followers(&self, session: &str) -> usize {
        self.lock().entries.iter().filter(|e| e.watch.state == Standing::Watching && e.watch.session == session).count()
    }
}

// MARK: - Requests

/// `Watch { json }` from a member of `kind`.
pub async fn serve(state: &Arc<State>, kind: Kind, json: &str) -> Response {
    let now = config::now_secs();
    let reply = match serde_json::from_str::<Op>(json) {
        Err(e) => Reply::Error { error: format!("not a watch request: {e}") },
        Ok(_) if kind != Kind::Device => Reply::Error { error: "only the owner's devices watch a session".into() },
        Ok(Op::Add { session, started, text, until }) => {
            let running = started_of(state, &session).await.ok().flatten();
            match state.watches().add(kind, (&session, started, &text, until), running, now) {
                Ok(watch) => {
                    info!("watching {} for {:?} (watch {})", watch.session, watch.text, watch.id);
                    tokio::spawn(follow(state.clone(), watch.clone()));
                    Reply::Added { watch }
                }
                Err(error) => Reply::Error { error },
            }
        }
        Ok(Op::List) => Reply::Watches { watches: state.watches().list(now) },
        Ok(Op::Cancel { id }) => match state.watches().cancel(id, now) {
            Ok(()) => Reply::Watches { watches: state.watches().list(now) },
            Err(error) => Reply::Error { error },
        },
    };
    Response::Watch { json: serde_json::to_string(&reply).unwrap_or_default() }
}

/// When session `session` of this node started (Unix seconds); None: none
/// runs.
pub async fn started_of(state: &State, session: &str) -> anyhow::Result<Option<u64>> {
    let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Ok(mm::list(state.env()).await?.into_iter().find(|s| s.name == session).map(|s| secs(s.started)))
}

// MARK: - Following

#[derive(Debug, PartialEq)]
enum Outcome {
    Matched(String),
    Ended(Standing, String),
}

/// Follows the watch's session until the text appears, the session ends,
/// its time comes, or it is cancelled; then the one push, or how it ended.
async fn follow(state: Arc<State>, watch: Watch) {
    let Some(stop) = state.watches().stop(watch.id) else { return };
    let left = watch.until.map(|until| Duration::from_secs(until.saturating_sub(config::now_secs())));
    let outcome = tokio::select! {
        outcome = attached(&state, &watch) => outcome,
        // Cancelled: marked so already.
        _ = stop.notified() => return,
        _ = async { match left { Some(left) => tokio::time::sleep(left).await, None => std::future::pending().await } } => {
            Outcome::Ended(Standing::Expired, "its time came".into())
        }
    };
    let now = config::now_secs();
    match outcome {
        Outcome::Matched(line) => {
            if state.watches().matched(watch.id, &line, now) {
                info!("watch {}: {:?} appeared in {}", watch.id, watch.text, watch.session);
                events::push_own(&state, &watch.session, &format!("{}: {}", watch.session, watch.text), &line).await;
            }
        }
        Outcome::Ended(standing, why) => state.watches().ended(watch.id, standing, &why, now),
    }
}

/// Attaches read-only, and again after the connection broke, while the same
/// session runs.
async fn attached(state: &State, watch: &Watch) -> Outcome {
    let mut matcher = Matcher::new(&watch.text);
    let mut failures = 0;
    loop {
        let found = match started_of(state, &watch.session).await {
            Ok(None) => return Outcome::Ended(Standing::Ended, "the session ended".into()),
            Ok(Some(at)) if at != watch.started => return Outcome::Ended(Standing::Ended, "another session has its name now".into()),
            Ok(Some(_)) => once(state, watch, &mut matcher).await,
            Err(e) => Err(e),
        };
        match found {
            Ok(Some(outcome)) => return outcome,
            Ok(None) => failures = 0,
            Err(e) => {
                failures += 1;
                warn!("watch {}: {e:#}", watch.id);
                if failures >= TRIES {
                    return Outcome::Ended(Standing::Failed, format!("{e:#}"));
                }
            }
        }
        tokio::time::sleep(AGAIN).await;
    }
}

/// One attach: the screen it starts with is what was there, not new.
async fn once(state: &State, watch: &Watch, matcher: &mut Matcher) -> anyhow::Result<Option<Outcome>> {
    // The writing end stays open while it follows: closing it detaches.
    let (mut reader, mut write) = mm::node(state.env()).await?;
    let attach = mp::Request::Attach { name: watch.session.clone(), size: mp::Size::new(80, 24), history: 0, read_only: true };
    mp::write_msg(&mut write, tag::REQUEST, &attach).await?;
    match mm::answer(&mut reader).await? {
        mp::Response::Attached { .. } => {}
        other => bail!("the node did not attach: {other:?}"),
    }
    matcher.restart();
    let mut painted = false;
    while let Some(frame) = reader.next().await? {
        match frame.tag {
            tag::DATA if !painted => painted = true,
            tag::DATA => {
                if let Some(line) = matcher.feed(&frame.body) {
                    return Ok(Some(Outcome::Matched(line)));
                }
            }
            tag::EXIT => return Ok(Some(Outcome::Ended(Standing::Ended, "the session ended".into()))),
            _ => {}
        }
    }
    drop(write);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(matcher: &mut Matcher, chunks: &[&[u8]]) -> Vec<Option<String>> {
        chunks.iter().map(|c| matcher.feed(c)).collect()
    }

    #[test]
    fn across_chunks_and_without_styling() {
        let mut m = Matcher::new("Listening on");
        // Split in a word, colored, the cursor moved for the space.
        let seen = feed(&mut m, &[b"\x1b[32mListe", b"ning\x1b[0m\x1b[1Con http://[::]:5173\r\nmore"]);
        assert_eq!(seen, vec![None, Some("Listening on http://[::]:5173".into())]);
        // A title, a charset and a long CSI are no text.
        let mut m = Matcher::new("Upload complete");
        assert_eq!(m.feed(b"\x1b]0;Upload complete\x07\x1b(BUpload \x1b[38;2;10;20;30mcomplete"), Some("Upload complete".into()));
    }

    #[test]
    fn a_character_cut_between_chunks() {
        let mut m = Matcher::new("Fertig ✓");
        let check = "✓".as_bytes();
        assert_eq!(feed(&mut m, &[b"Fertig ", &check[..1], &check[1..]]), vec![None, None, Some("Fertig ✓".into())]);
    }

    #[test]
    fn a_new_line_or_a_jump_starts_again() {
        let mut m = Matcher::new("Listening on");
        assert_eq!(m.feed(b"Listening\r\non"), None);
        assert_eq!(m.feed(b"Listening\x1b[5;1Hon"), None);
        assert_eq!(m.feed(b"\nListening    on"), Some("Listening on".into()));
    }

    #[test]
    fn what_was_there_before_does_not_count() {
        let mut m = Matcher::new("ready");
        assert_eq!(m.feed(b"almost rea"), None);
        // Another attach: its first screen is skipped by `once`, and what came
        // before the break is no half of a match.
        m.restart();
        assert_eq!(m.feed(b"dy"), None);
        assert_eq!(m.feed(b" ready to go"), Some("dy ready to go".into()));
    }

    #[test]
    fn nothing_to_watch_for_matches_nothing() {
        assert_eq!(Matcher::new("  ").feed(b"anything"), None);
    }

    #[test]
    fn a_long_line_keeps_its_end() {
        let mut m = Matcher::new("done");
        let line = format!("{} done", "x".repeat(1000));
        let shown = m.feed(line.as_bytes()).unwrap();
        assert!(shown.ends_with("x done") && shown.chars().count() == watch::MAX_LINE, "{shown}");
    }

    const NOW: u64 = 1_766_650_000;

    fn add(watches: &Watches, session: &str, until: Option<u64>) -> Result<Watch, String> {
        watches.add(Kind::Device, (session, NOW - 60, "Listening on", until), Some(NOW - 60), NOW)
    }

    #[test]
    fn one_push_for_one_watch() {
        let watches = Watches::default();
        let watch = add(&watches, "build", None).unwrap();
        assert_eq!(watches.followers("build"), 1);
        // A second match (another follower, a reconnect) pushes nothing.
        assert!(watches.matched(watch.id, "Listening on :5173", NOW + 5));
        assert!(!watches.matched(watch.id, "Listening on :5173", NOW + 6));
        let listed = watches.list(NOW + 7);
        assert_eq!((listed[0].state, listed[0].at, listed[0].why.as_str()), (Standing::Matched, Some(NOW + 5), "Listening on :5173"));
        assert_eq!(watches.followers("build"), 0);
        // Nor does a cancel or an end after it.
        assert!(watches.cancel(watch.id, NOW + 8).is_err());
        watches.ended(watch.id, Standing::Ended, "the session ended", NOW + 9);
        assert_eq!(watches.list(NOW + 10)[0].state, Standing::Matched);
        // An hour later it is gone from the list.
        assert!(watches.list(NOW + 5 + watch::KEEP_ENDED).is_empty());
    }

    #[test]
    fn only_that_session_now_and_only_a_device() {
        let watches = Watches::default();
        let text = (Kind::Device, ("build", NOW - 60, "Listening on", None::<u64>));
        // The name runs, but it is another session: started at another time.
        let err = watches.add(text.0, text.1, Some(NOW - 5), NOW).unwrap_err();
        assert!(err.contains("another session"), "{err}");
        assert!(watches.add(text.0, text.1, None, NOW).unwrap_err().contains("does not run"));
        assert!(watches.add(Kind::Machine, text.1, Some(NOW - 60), NOW).is_err());
        assert!(watches.add(Kind::Device, ("../x", NOW - 60, "a", None), Some(NOW - 60), NOW).is_err());
        assert!(watches.add(Kind::Device, ("build", NOW - 60, " ", None), Some(NOW - 60), NOW).is_err());
        assert!(add(&watches, "build", Some(NOW)).is_err());
        assert!(add(&watches, "build", Some(NOW + watch::MAX_FOR + 1)).is_err());
        // A second later is another session; the same start is this one.
        assert!(watches.add(text.0, text.1, Some(NOW - 59), NOW).is_err());
        assert!(watches.add(text.0, text.1, Some(NOW - 60), NOW).is_ok());
    }

    #[test]
    fn cancelled_and_ended_watches_say_how() {
        let watches = Watches::default();
        let (a, b) = (add(&watches, "a", None).unwrap(), add(&watches, "b", Some(NOW + 60)).unwrap());
        watches.cancel(a.id, NOW + 1).unwrap();
        watches.ended(b.id, Standing::Expired, "its time came", NOW + 60);
        let listed = watches.list(NOW + 61);
        assert_eq!(
            listed.iter().map(|w| (w.id, w.state)).collect::<Vec<_>>(),
            vec![(b.id, Standing::Expired), (a.id, Standing::Cancelled)]
        );
        assert!(!watches.matched(a.id, "late", NOW + 62));
    }

    #[test]
    fn at_most_fifty_at_a_time() {
        let watches = Watches::default();
        for i in 0..watch::MAX_WATCHING {
            add(&watches, &format!("s{i}"), None).unwrap();
        }
        assert!(add(&watches, "one-more", None).unwrap_err().contains("at a time"));
    }
}
