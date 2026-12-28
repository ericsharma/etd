//! An archive's copy of the transcripts (PLAN-logbook §4.3):
//! `logbook/<machine>/<session id>.jsonl`, and `index.json` with what is
//! known about each. The folders are for this user only (0700), the
//! transcripts too (0600): they hold all a session's tool output.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use et_proto::files::enough_space;
use et_proto::logbook::{valid_machine_name, valid_session_id, LogEntry, LogMeta};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::jsonl;
use super::options::{settings, Redact};
use crate::config::{self, Paths};
use crate::files::FREE_MARGIN;
use crate::retention::DAY;
use crate::secrets;

/// One transcript on the archive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    /// The network's name for the source machine.
    pub machine: String,
    pub session_id: String,
    pub meta: LogMeta,
    /// How far into the source's file the archive is, skipped bytes
    /// included. The source sends from here.
    pub offset: u64,
    /// The size of the file here.
    pub bytes: u64,
    /// Unix seconds: when the archive first heard of it, and when it last
    /// got lines of it.
    pub first: u64,
    pub last: u64,
    /// Unix seconds: the last change of any kind (lines, state, pause), for
    /// `LogSessions { since }`.
    #[serde(default)]
    pub changed: u64,
    /// The agent's own title (Claude's last `ai-title` line).
    #[serde(default)]
    pub title: Option<String>,
    /// The entry that Pi is at, when that is not the last line's (`LogLeaf`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
}

impl Entry {
    /// `machine/session id`: its name in the reports, the overview and the
    /// signals.
    pub fn key(&self) -> String {
        key(&self.machine, &self.session_id)
    }

    /// The entry that the agent is at while it runs, when that is not the
    /// last line's. Pi opens a file at its last line again.
    pub fn leaf(&self) -> Option<&str> {
        self.leaf.as_deref().filter(|_| self.meta.status != "gone")
    }
}

pub(super) fn key(machine: &str, session_id: &str) -> String {
    format!("{machine}/{session_id}")
}

/// How much an archive keeps (`etd logbook keep`). None: no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keep {
    /// Transcripts with lines in this many days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<u32>,
    /// The newest transcripts, up to this many GB together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gb: Option<u32>,
}

impl Keep {
    /// The transcripts past the limits, the newest first. One with lines in
    /// the last day never goes for its size: its session may still run.
    pub fn expired<'a>(&self, entries: impl IntoIterator<Item = &'a Entry>, now: u64) -> Vec<&'a Entry> {
        let mut all: Vec<&Entry> = entries.into_iter().collect();
        all.sort_by_key(|e| std::cmp::Reverse(e.last));
        let oldest = self.days.map(|days| now.saturating_sub(u64::from(days) * DAY));
        let most = self.gb.map(|gb| u64::from(gb) * 1_000_000_000);
        let mut size = 0u64;
        all.retain(|e| {
            size = size.saturating_add(e.bytes);
            let too_much = most.is_some_and(|most| size > most) && now.saturating_sub(e.last) > DAY;
            too_much || oldest.is_some_and(|oldest| e.last < oldest)
        });
        all
    }
}

/// Whole lines of `path` from `from`, at most about `max` bytes (a longer
/// line comes whole, one too long for a frame not at all): `(start, bytes)`.
/// `from` inside a line: from the next line start; past the end (the file was
/// cut): from the end. `bytes` empty: nothing whole after `start` yet.
pub fn read_lines(path: &Path, from: u64, max: usize) -> std::io::Result<(u64, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut start = from;
    if from > 0 {
        let mut file = fs::File::open(path)?;
        let len = file.metadata()?.len();
        if from > len {
            return Ok((len, Vec::new()));
        }
        file.seek(SeekFrom::Start(from - 1))?;
        let mut before = [0u8; 1];
        file.read_exact(&mut before)?;
        if before[0] != b'\n' {
            match super::capture::line_end(&mut file, from)? {
                Some(end) => start = end,
                None => return Ok((len, Vec::new())),
            }
        }
    }
    super::capture::lines_from(path, start, max)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Index {
    /// By `<machine>/<session id>`.
    entries: BTreeMap<String, Entry>,
    /// `<machine>/<manymux session>` not to record.
    #[serde(default)]
    paused: BTreeSet<String>,
    /// In `paused` only because the session had another name when it was
    /// paused: its name → the one before.
    #[serde(default)]
    renamed: BTreeMap<String, String>,
    /// Transcripts that `prune` removed: how far each was read in its
    /// source's file. The source still has the file: without this it would
    /// send all of it again, with what was not recorded.
    #[serde(default)]
    pruned: BTreeMap<String, u64>,
}

impl Index {
    /// The paused session `old` is called `new` now: still not recorded. The
    /// old name stays paused, for the conversations that ended under it.
    fn carry_pause(&mut self, old: &str, new: &str) {
        if old == new || !self.paused.contains(old) {
            return;
        }
        self.paused.insert(new.into());
        // Its old name again: the present one is what counts.
        if self.renamed.get(old).is_some_and(|before| before == new) {
            self.renamed.remove(old);
        }
        self.renamed.insert(new.into(), old.into());
    }

    /// The owner's word on `<machine>/<session>`. Recorded again: so are the
    /// names it had before, unless the owner paused one of those itself since.
    /// True if anything changed.
    fn set_paused(&mut self, session: String, paused: bool) -> bool {
        if paused {
            self.renamed.remove(&session);
            self.renamed.retain(|_, before| *before != session);
            return self.paused.insert(session);
        }
        let mut lifted = false;
        let mut name = Some(session);
        while let Some(session) = name {
            lifted |= self.paused.remove(&session);
            name = self.renamed.remove(&session);
        }
        lifted
    }
}

#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    index: Index,
    /// Where the settings are, read at each append (`Redact::Archive`).
    settings: Option<Paths>,
    /// New lines must leave this much free on the disk.
    margin: u64,
}

/// Written in place of the bytes a source skipped (a session that must not
/// be recorded, or a line too long to send), or that this archive lost:
/// readers see that something is missing, and how much.
fn gap_line(skipped: u64) -> String {
    format!("{{\"type\":\"etd-gap\",\"skipped\":{skipped}}}\n")
}

fn make_dir(dir: &Path) -> anyhow::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).with_context(|| format!("make {}", dir.display()))
}

/// How much of the file `path`, shorter than the index says, is whole lines.
fn whole_part(path: &Path) -> std::io::Result<u64> {
    let bytes = fs::read(path)?;
    Ok(bytes.iter().rposition(|&b| b == b'\n').map_or(0, |end| end as u64 + 1))
}

impl Store {
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        make_dir(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let index = config::read_json(&Self::index_path(dir))?.unwrap_or_default();
        Ok(Self { dir: dir.into(), index, settings: None, margin: FREE_MARGIN })
    }

    pub fn with_settings(self, paths: Paths) -> Self {
        Self { settings: Some(paths), ..self }
    }

    fn index_path(dir: &Path) -> PathBuf {
        dir.join("index.json")
    }

    /// The entries of the archive at `dir`, without opening it for writing
    /// (`etd logbook`).
    pub fn read_entries(dir: &Path) -> anyhow::Result<Vec<Entry>> {
        let index: Index = config::read_json(&Self::index_path(dir))?.unwrap_or_default();
        Ok(index.entries.into_values().collect())
    }

    /// The same, each with its file.
    pub fn read_transcripts(dir: &Path) -> anyhow::Result<Vec<(Entry, PathBuf)>> {
        let with_file = |e: Entry| {
            let file = Self::entry_path(dir, &e.machine, &e.session_id);
            (e, file)
        };
        Ok(Self::read_entries(dir)?.into_iter().map(with_file).collect())
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.index.entries.values()
    }

    /// Where the archive at `dir` keeps a transcript.
    pub fn entry_path(dir: &Path, machine: &str, session_id: &str) -> PathBuf {
        dir.join(machine).join(format!("{session_id}.jsonl"))
    }

    pub fn path(&self, machine: &str, session_id: &str) -> PathBuf {
        Self::entry_path(&self.dir, machine, session_id)
    }

    /// `LogAppend` from `machine`. Returns the source offset the archive has
    /// reached for that transcript.
    pub fn append(&mut self, machine: &str, session_id: &str, meta: LogMeta, offset: u64, bytes: &[u8], now: u64) -> anyhow::Result<u64> {
        if !valid_session_id(session_id) {
            bail!("not a session id: {session_id:?}");
        }
        if !valid_machine_name(machine) {
            bail!("not a machine name: {machine:?}");
        }
        let Some(end) = offset.checked_add(bytes.len() as u64) else {
            bail!("no transcript is that long: {} bytes at {offset}", bytes.len());
        };
        let redact = self.settings.as_ref().is_some_and(|paths| settings(paths).redact == Redact::Archive);
        let path = self.path(machine, session_id);
        let key = key(machine, session_id);
        if let Some(&reached) = self.index.pruned.get(&key) {
            // It comes back only with new lines that are recorded.
            let paused = self.index.paused.contains(&format!("{machine}/{}", meta.mm_session));
            if offset < reached {
                return Ok(reached);
            }
            if paused || bytes.is_empty() {
                if end > reached {
                    self.index.pruned.insert(key, end);
                    self.save()?;
                }
                return Ok(end);
            }
        }
        // The source keeps what does not fit here, and sends it again later.
        if !bytes.is_empty() {
            enough_space((&self.dir, bytes.len() as u64), (&self.dir, 0), self.margin)?;
        }
        let pruned = self.index.pruned.remove(&key).unwrap_or(0);
        let entry = self.index.entries.entry(key.clone()).or_insert_with(|| Entry {
            machine: machine.into(),
            session_id: session_id.into(),
            meta: meta.clone(),
            offset: pruned,
            bytes: 0,
            first: now,
            last: now,
            changed: now,
            title: None,
            leaf: None,
        });
        // Not recorded, and it has another name now: still not recorded.
        let session = format!("{machine}/{}", meta.mm_session);
        let before = format!("{machine}/{}", entry.meta.mm_session);
        self.index.carry_pause(&before, &session);
        let entry = self.index.entries.get_mut(&key).expect("just made");
        // A session paused here: its source learns it within a minute
        // (`LogInfo`); until then the archive drops the lines itself.
        let paused = self.index.paused.contains(&session);
        // A link once known stays: a back-filled transcript (capture.rs)
        // comes with none.
        let mut meta = meta;
        if meta.previous.is_none() {
            meta.previous = entry.meta.previous.clone();
        }
        let clean = |bytes| if redact { secrets::redact_lines(bytes) } else { Cow::Borrowed(bytes) };
        let mut changed = entry.meta != meta;
        entry.meta = meta;
        // Behind the archive: the source resends what it is not sure of.
        if offset >= entry.offset {
            // The source counts its own bytes (`offset`), not these.
            let (skipped, kept) = match paused {
                true => (end - entry.offset, Cow::Borrowed(&[][..])),
                false => (offset - entry.offset, clean(bytes)),
            };
            if skipped > 0 || !kept.is_empty() {
                make_dir(path.parent().expect("a machine folder"))?;
                let mut file = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path)?;
                let mut text = Vec::with_capacity(kept.len() + 96);
                let len = file.metadata()?.len();
                let mut size = entry.bytes;
                if len > size {
                    // Bytes written before a crash, but not in the index: the
                    // source sends them again, so drop them here.
                    file.set_len(size)?;
                } else if len < size {
                    // Lines were lost here. Not asked for again: some of
                    // them may be of a time when the session was paused.
                    let whole = whole_part(&path)?;
                    warn!("logbook: {} has {len} bytes, not {size}: the rest is lost", path.display());
                    file.set_len(whole)?;
                    text.extend_from_slice(gap_line(size - whole).as_bytes());
                    size = whole;
                }
                // The lines before these were pruned here.
                if entry.bytes == 0 && entry.offset > 0 {
                    text.extend_from_slice(gap_line(entry.offset).as_bytes());
                }
                if skipped > 0 {
                    text.extend_from_slice(gap_line(skipped).as_bytes());
                }
                text.extend_from_slice(&kept);
                file.write_all(&text)?;
                file.sync_data()?;
                entry.offset = end;
                entry.bytes = size + text.len() as u64;
                entry.last = now;
                if let Some(title) = jsonl::title(&entry.meta.agent, &kept) {
                    entry.title = Some(title);
                }
                changed = true;
            }
        }
        if changed {
            entry.changed = now;
        }
        let reached = entry.offset;
        if changed {
            self.save()?;
        }
        Ok(reached)
    }

    fn save(&self) -> anyhow::Result<()> {
        config::write_json(&Self::index_path(&self.dir), &self.index)
    }

    /// Removes the transcripts past `keep`: how many, and their bytes.
    pub fn prune(&mut self, keep: Keep, now: u64) -> anyhow::Result<(usize, u64)> {
        let expired: Vec<(String, u64, u64)> =
            keep.expired(self.entries(), now).into_iter().map(|e| (e.key(), e.offset, e.bytes)).collect();
        if !expired.is_empty() {
            let before = self.index.clone();
            for (key, offset, _) in &expired {
                self.index.entries.remove(key);
                self.index.pruned.insert(key.clone(), *offset);
            }
            if let Err(e) = self.save() {
                self.index = before;
                return Err(e);
            }
        }
        // After the index: a stop in between leaves a file, not an entry
        // without one. So also those of an earlier run.
        for (machine, session_id) in self.index.pruned.keys().filter_map(|key| key.split_once('/')) {
            let path = self.path(machine, session_id);
            match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => warn!("logbook: remove {}: {e}", path.display()),
                Err(_) => {}
                // Only an empty folder goes.
                Ok(()) => drop(fs::remove_dir(self.dir.join(machine))),
            }
        }
        Ok((expired.len(), expired.iter().map(|(_, _, bytes)| bytes).sum()))
    }

    /// The keys of the transcripts here.
    pub fn keys(&self) -> BTreeSet<String> {
        self.index.entries.keys().cloned().collect()
    }

    /// The manymux sessions of `machine` that are not recorded.
    pub fn paused_for(&self, machine: &str) -> Vec<String> {
        self.index.paused.iter().filter_map(|p| p.strip_prefix(machine)?.strip_prefix('/')).map(String::from).collect()
    }

    pub fn set_paused(&mut self, machine: &str, session: &str, paused: bool, now: u64) -> anyhow::Result<()> {
        if !valid_machine_name(machine) {
            bail!("not a machine name: {machine:?}");
        }
        if session.is_empty() || session.chars().any(char::is_control) {
            bail!("not a session name: {session:?}");
        }
        let before = self.index.paused.clone();
        let changed = self.index.set_paused(format!("{machine}/{session}"), paused);
        let Index { entries, paused: now_paused, .. } = &mut self.index;
        for entry in entries.values_mut() {
            let name = format!("{}/{}", entry.machine, entry.meta.mm_session);
            if before.contains(&name) != now_paused.contains(&name) {
                entry.changed = now;
            }
        }
        if changed || paused {
            self.save()?;
        }
        Ok(())
    }

    /// `LogLeaf` from `machine`: for a transcript that is here only.
    pub fn set_leaf(&mut self, machine: &str, session_id: &str, leaf: Option<String>, now: u64) -> anyhow::Result<()> {
        if leaf.as_ref().is_some_and(|leaf| leaf.is_empty() || leaf.len() > 64 || leaf.chars().any(char::is_control)) {
            bail!("not an entry: {leaf:?}");
        }
        let Some(entry) = self.index.entries.get_mut(&key(machine, session_id)) else { return Ok(()) };
        if entry.leaf != leaf {
            (entry.leaf, entry.changed) = (leaf, now);
            self.save()?;
        }
        Ok(())
    }

    pub fn entry(&self, machine: &str, session_id: &str) -> Option<&Entry> {
        self.index.entries.get(&key(machine, session_id))
    }

    /// `LogSessions`: the transcripts that changed at or after `since`.
    pub fn list(&self, since: u64) -> Vec<LogEntry> {
        self.entries()
            .filter(|e| e.changed.max(e.last) >= since)
            .map(|e| LogEntry {
                machine: e.machine.clone(),
                session_id: e.session_id.clone(),
                meta: e.meta.clone(),
                bytes: e.bytes,
                first: e.first,
                last: e.last,
                paused: self.index.paused.contains(&format!("{}/{}", e.machine, e.meta.mm_session)),
                title: e.title.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(status: &str) -> LogMeta {
        LogMeta { agent: "claude".into(), mm_session: "claude".into(), status: status.into(), ..Default::default() }
    }

    const ID: &str = "23eba963-d720-4ef2-be81-4c77fa6c9f7b";

    #[test]
    fn a_known_link_stays() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let linked = LogMeta { previous: Some("a1".into()), ..meta("busy") };
        store.append("gmktec", ID, linked, 0, b"", 1).unwrap();
        // Back-filled later, with no link.
        store.append("gmktec", ID, meta("gone"), 0, b"", 2).unwrap();
        let entry = store.entry("gmktec", ID).unwrap();
        assert_eq!((entry.meta.status.as_str(), entry.meta.previous.as_deref()), ("gone", Some("a1")));
    }

    /// Pi's entry holds while it runs: a file that it opens again is at its
    /// last line.
    #[test]
    fn pis_entry_while_it_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.set_leaf("gmktec", ID, Some("b1".into()), 1).unwrap();
        assert!(store.entry("gmktec", ID).is_none(), "only for a transcript that is here");
        store.append("gmktec", ID, meta("idle"), 0, b"{}\n", 1).unwrap();
        store.set_leaf("gmktec", ID, Some("b1".into()), 5).unwrap();
        assert!(store.set_leaf("gmktec", ID, Some(String::new()), 6).is_err());
        let store = Store::open(dir.path()).unwrap();
        let entry = store.entry("gmktec", ID).unwrap();
        assert_eq!((entry.leaf(), entry.changed), (Some("b1"), 5), "kept, and a change for `since`");
        let gone = Entry { meta: meta("gone"), ..entry.clone() };
        assert_eq!(gone.leaf(), None);
    }

    #[test]
    fn appends_in_order_and_acks_the_offset() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        // A new source asks where to start.
        assert_eq!(store.append("gmktec", ID, meta("busy"), 0, b"", 10).unwrap(), 0);
        assert_eq!(store.append("gmktec", ID, meta("busy"), 0, b"{\"a\":1}\n", 11).unwrap(), 8);
        // Sent again after a lost answer: nothing written twice.
        assert_eq!(store.append("gmktec", ID, meta("busy"), 0, b"{\"a\":1}\n", 12).unwrap(), 8);
        assert_eq!(store.append("gmktec", ID, meta("idle"), 8, b"{\"b\":2}\n", 13).unwrap(), 16);
        let path = store.path("gmktec", ID);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"a\":1}\n{\"b\":2}\n");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
        // The index survives a restart.
        let again = Store::open(dir.path()).unwrap();
        let entry = again.entries().next().unwrap();
        assert_eq!((entry.offset, entry.bytes, entry.first, entry.last), (16, 16, 10, 13));
        assert_eq!(entry.meta.status, "idle");
    }

    #[test]
    fn secrets_stay_out_of_the_archive_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let mut store = Store::open(&dir.path().join("logbook")).unwrap().with_settings(paths.clone());
        let token = format!("ghp_{}", "a1B2c3D4e5F6".repeat(3));
        let line = format!("{{\"text\":\"use {token}\"}}\n");
        let len = line.len() as u64;
        // The default: the archive has the lines as they are.
        assert_eq!(store.append("gmktec", ID, meta("busy"), 0, line.as_bytes(), 1).unwrap(), len);
        let path = store.path("gmktec", ID);
        assert_eq!(fs::read_to_string(&path).unwrap(), line);

        // Set while etd runs: for the lines from now on.
        let archive = super::super::options::Settings { redact: Redact::Archive, ..Default::default() };
        super::super::options::save_settings(&paths, &archive).unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), len, line.as_bytes(), 2).unwrap(), 2 * len, "the source's bytes");
        assert_eq!(store.append("gmktec", ID, meta("busy"), 2 * len, b"{\"a\":1}\n", 3).unwrap(), 2 * len + 8);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches(&token).count(), 1);
        assert!(text[line.len()..].starts_with("{\"text\":\"use [redacted: ") && text.ends_with("{\"a\":1}\n"), "{text}");
        assert_eq!(store.entry("gmktec", ID).unwrap().bytes, text.len() as u64);
    }

    #[test]
    fn skipped_bytes_leave_a_gap_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("busy"), 0, b"one\n", 1).unwrap();
        // Paused from 4 to 100, then recorded again.
        assert_eq!(store.append("gmktec", ID, meta("busy"), 100, b"", 2).unwrap(), 100);
        assert_eq!(store.append("gmktec", ID, meta("busy"), 100, b"two\n", 3).unwrap(), 104);
        let text = fs::read_to_string(store.path("gmktec", ID)).unwrap();
        assert_eq!(text, "one\n{\"type\":\"etd-gap\",\"skipped\":96}\ntwo\n");
        assert_eq!(store.entries().next().unwrap().bytes, text.len() as u64);
    }

    #[test]
    fn bytes_not_in_the_index_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("busy"), 0, b"one\n", 1).unwrap();
        // A crash after the write, before the index: the file is longer.
        fs::OpenOptions::new().append(true).open(store.path("gmktec", ID)).unwrap().write_all(b"two\n").unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), 4, b"two\n", 2).unwrap(), 8);
        assert_eq!(fs::read_to_string(store.path("gmktec", ID)).unwrap(), "one\ntwo\n");
    }

    /// The file lost its end (a disk fault, a restored backup): no null
    /// bytes in its place, and no resend, which would bring lines back that
    /// were not recorded.
    #[test]
    fn a_file_shorter_than_the_index_gets_a_gap_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("busy"), 0, b"one\ntwo\nthree\n", 1).unwrap();
        let path = store.path("gmktec", ID);
        fs::write(&path, "one\ntw").unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), 14, b"four\n", 2).unwrap(), 19);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "one\n{\"type\":\"etd-gap\",\"skipped\":10}\nfour\n");
        assert_eq!(store.entry("gmktec", ID).unwrap().bytes, text.len() as u64);
        // The whole file is away.
        fs::remove_file(&path).unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), 19, b"five\n", 3).unwrap(), 24);
        let again = fs::read_to_string(&path).unwrap();
        assert_eq!(again, format!("{{\"type\":\"etd-gap\",\"skipped\":{}}}\nfive\n", text.len()));
        assert_eq!(store.append("gmktec", ID, meta("busy"), 24, b"six\n", 4).unwrap(), 28);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{again}six\n"));
    }

    #[test]
    fn an_offset_beyond_all_files_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        assert!(store.append("gmktec", ID, meta("busy"), u64::MAX, b"x\n", 1).is_err());
        assert_eq!(store.append("gmktec", ID, meta("busy"), 0, b"x\n", 2).unwrap(), 2);
    }

    #[test]
    fn a_pause_needs_a_machine_and_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        for (machine, session) in [("a/b", "c"), ("", "c"), ("..", "c"), ("a", ""), ("a", "c\nd")] {
            assert!(store.set_paused(machine, session, true, 1).is_err(), "{machine:?} {session:?}");
        }
        assert!(store.paused_for("a").is_empty());
    }

    /// Renamed while paused, then recorded again: its old name does not stay
    /// behind, for the next session that gets it.
    #[test]
    fn recording_a_renamed_session_again_ends_the_pause_of_its_old_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let named = |name: &str| LogMeta { mm_session: name.into(), ..meta("busy") };
        store.append("gmktec", ID, named("claude"), 0, b"one\n", 1).unwrap();
        store.set_paused("gmktec", "claude", true, 2).unwrap();
        store.append("gmktec", ID, named("guide"), 4, b"", 3).unwrap();
        store.append("gmktec", ID, named("help"), 4, b"", 3).unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        assert_eq!(store.paused_for("gmktec"), ["claude", "guide", "help"]);
        store.set_paused("gmktec", "help", false, 4).unwrap();
        assert!(store.paused_for("gmktec").is_empty(), "{:?}", store.paused_for("gmktec"));
        // There and back again: the present name is the one that counts.
        store.set_paused("gmktec", "help", true, 5).unwrap();
        store.append("gmktec", ID, named("x"), 4, b"", 6).unwrap();
        store.append("gmktec", ID, named("help"), 4, b"", 7).unwrap();
        store.set_paused("gmktec", "x", false, 8).unwrap();
        assert_eq!(store.paused_for("gmktec"), ["help"]);
        // The owner pauses the old name itself, for another session.
        store.append("gmktec", ID, named("y"), 4, b"", 9).unwrap();
        store.set_paused("gmktec", "help", true, 10).unwrap();
        store.set_paused("gmktec", "y", false, 11).unwrap();
        assert_eq!(store.paused_for("gmktec"), ["help"]);
    }

    #[test]
    fn refuses_names_that_leave_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        assert!(store.append("gmktec", "../../x", meta("busy"), 0, b"x\n", 1).is_err());
        assert!(store.append("..", ID, meta("busy"), 0, b"x\n", 1).is_err());
        assert!(store.append("a/b", ID, meta("busy"), 0, b"x\n", 1).is_err());
    }

    #[test]
    fn paused_sessions_per_machine() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.set_paused("gmktec", "secret", true, 1).unwrap();
        store.set_paused("gmktec-2", "other", true, 1).unwrap();
        assert_eq!(store.paused_for("gmktec"), ["secret"]);
        let mut again = Store::open(dir.path()).unwrap();
        assert_eq!(again.paused_for("gmktec"), ["secret"]);
        again.set_paused("gmktec", "secret", false, 2).unwrap();
        assert!(again.paused_for("gmktec").is_empty());
    }

    #[test]
    fn the_archive_drops_lines_of_a_paused_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("busy"), 0, b"one\n", 1).unwrap();
        // Paused before the source heard of it: it still sends.
        store.set_paused("gmktec", "claude", true, 2).unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), 4, b"secret\n", 3).unwrap(), 11);
        store.set_paused("gmktec", "claude", false, 4).unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), 11, b"two\n", 5).unwrap(), 15);
        let text = fs::read_to_string(store.path("gmktec", ID)).unwrap();
        assert_eq!(text, "one\n{\"type\":\"etd-gap\",\"skipped\":7}\ntwo\n");
    }

    #[test]
    fn a_paused_session_with_a_new_name_stays_paused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("busy"), 0, b"one\n", 1).unwrap();
        store.set_paused("gmktec", "claude", true, 2).unwrap();
        let renamed = LogMeta { mm_session: "guide".into(), ..meta("busy") };
        assert_eq!(store.append("gmktec", ID, renamed, 4, b"secret\n", 3).unwrap(), 11);
        assert!(!fs::read_to_string(store.path("gmktec", ID)).unwrap().contains("secret"));
        assert_eq!(Store::open(dir.path()).unwrap().paused_for("gmktec"), ["claude", "guide"]);
    }

    #[test]
    fn titles_and_changes_since() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let lines = "{\"type\":\"user\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"First\",\"sessionId\":\"x\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"Logbook read API\",\"sessionId\":\"x\"}\n";
        store.append("gmktec", ID, meta("busy"), 0, lines.as_bytes(), 10).unwrap();
        store.append("trigkey", ID, meta("busy"), 0, b"{}\n", 20).unwrap();
        let all = store.list(0);
        assert_eq!(all.len(), 2);
        let gmktec = all.iter().find(|e| e.machine == "gmktec").unwrap();
        assert_eq!(gmktec.title.as_deref(), Some("Logbook read API"));
        assert_eq!(gmktec.bytes, lines.len() as u64);
        assert_eq!(store.list(15).len(), 1, "only trigkey changed since 15");
        // A new state is a change; so is a pause.
        store.append("gmktec", ID, meta("idle"), lines.len() as u64, b"", 30).unwrap();
        assert_eq!(store.list(25).len(), 1);
        store.set_paused("trigkey", "claude", true, 40).unwrap();
        let since = store.list(35);
        assert_eq!((since.len(), since[0].paused), (1, true));
    }

    const OTHER: &str = "516c17a0-0000-4ef2-be81-4c77fa6c9f7b";

    #[test]
    fn old_transcripts_go_and_recent_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("gone"), 0, b"old\n", DAY).unwrap();
        store.append("trigkey", OTHER, meta("busy"), 0, b"new\n", 40 * DAY).unwrap();
        let now = 41 * DAY;
        assert_eq!(store.prune(Keep::default(), now).unwrap(), (0, 0), "no limit: all stays");
        assert_eq!(store.prune(Keep { days: Some(41), gb: None }, now).unwrap(), (0, 0));
        assert_eq!(store.prune(Keep { days: Some(30), gb: None }, now).unwrap(), (1, 4));
        assert!(!dir.path().join("gmktec").exists(), "the file and its empty folder");
        assert_eq!(fs::read_to_string(store.path("trigkey", OTHER)).unwrap(), "new\n");
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.list(0).iter().map(|e| e.machine.as_str()).collect::<Vec<_>>(), ["trigkey"]);
        assert_eq!(store.keys().into_iter().collect::<Vec<_>>(), [format!("trigkey/{OTHER}")]);
    }

    #[test]
    fn too_many_bytes_the_oldest_go_first_but_not_todays() {
        let entry = |id: &str, gb: u64, last: u64| Entry {
            machine: "m".into(),
            session_id: id.into(),
            meta: meta("gone"),
            offset: 0,
            bytes: gb * 1_000_000_000,
            first: 0,
            last,
            changed: last,
            title: None,
            leaf: None,
        };
        let all = [entry("a", 1, DAY), entry("b", 2, 10 * DAY), entry("c", 2, 20 * DAY), entry("d", 9, 30 * DAY)];
        let expired = |days, gb, all: &[Entry]| -> Vec<String> {
            Keep { days, gb }.expired(all, 30 * DAY).iter().map(|e| e.session_id.clone()).collect()
        };
        assert_eq!(expired(None, Some(13), &all), ["a"]);
        assert_eq!(expired(None, Some(5), &all), ["c", "b", "a"], "today's stays, whatever its size");
        assert_eq!(expired(Some(15), Some(100), &all), ["b", "a"], "either limit is enough");
        assert!(expired(None, None, &all).is_empty());
    }

    /// The source still has the file: it does not come back by itself, and
    /// what was not recorded never does.
    #[test]
    fn a_pruned_transcript_goes_on_after_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.append("gmktec", ID, meta("idle"), 0, b"one\n", 1).unwrap();
        store.prune(Keep { days: Some(1), gb: None }, 9 * DAY).unwrap();
        // etd on the source starts again, and asks how far the archive is.
        let mut store = Store::open(dir.path()).unwrap();
        assert_eq!(store.append("gmktec", ID, meta("idle"), 0, b"", 9 * DAY).unwrap(), 4);
        assert_eq!(store.append("gmktec", ID, meta("idle"), 0, b"one\n", 9 * DAY).unwrap(), 4);
        assert!(store.list(0).is_empty(), "nothing new: it stays away");
        store.set_paused("gmktec", "claude", true, 9 * DAY).unwrap();
        assert_eq!(store.append("gmktec", ID, meta("busy"), 4, b"secret\n", 9 * DAY).unwrap(), 11);
        store.set_paused("gmktec", "claude", false, 9 * DAY).unwrap();
        assert!(store.list(0).is_empty());
        assert_eq!(store.append("gmktec", ID, meta("busy"), 11, b"two\n", 9 * DAY).unwrap(), 15);
        let text = fs::read_to_string(store.path("gmktec", ID)).unwrap();
        assert_eq!(text, "{\"type\":\"etd-gap\",\"skipped\":11}\ntwo\n");
        assert_eq!(store.entry("gmktec", ID).unwrap().bytes, text.len() as u64);
        // Pruned no more: the next clean-up leaves it.
        assert_eq!(store.prune(Keep { days: Some(1), gb: None }, 9 * DAY).unwrap(), (0, 0));
        assert_eq!(store.append("gmktec", ID, meta("busy"), 15, b"three\n", 9 * DAY).unwrap(), 21);
        assert_eq!(fs::read_to_string(store.path("gmktec", ID)).unwrap(), format!("{text}three\n"));
    }

    #[test]
    fn a_full_disk_takes_no_lines_but_the_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.margin = u64::MAX / 2;
        let err = store.append("gmktec", ID, meta("busy"), 0, b"one\n", 1).unwrap_err();
        assert!(err.to_string().contains("not enough space"), "{err:#}");
        assert!(store.list(0).is_empty());
        assert_eq!(store.append("gmktec", ID, meta("busy"), 0, b"", 1).unwrap(), 0, "the source sends from here later");
    }

    #[test]
    fn reading_from_inside_a_line_starts_at_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        fs::write(&path, "aaaa\nbbbb\ncc").unwrap();
        assert_eq!(read_lines(&path, 0, 1024).unwrap(), (0, b"aaaa\nbbbb\n".to_vec()));
        assert_eq!(read_lines(&path, 5, 1024).unwrap(), (5, b"bbbb\n".to_vec()));
        assert_eq!(read_lines(&path, 2, 1024).unwrap(), (5, b"bbbb\n".to_vec()), "from inside a line");
        assert_eq!(read_lines(&path, 7, 1024).unwrap(), (10, Vec::new()), "only half a line after");
        assert_eq!(read_lines(&path, 11, 1024).unwrap(), (12, Vec::new()), "inside the last, unfinished line: the end");
        assert_eq!(read_lines(&path, 40, 1024).unwrap(), (12, Vec::new()), "past the end: the end");
    }
}
