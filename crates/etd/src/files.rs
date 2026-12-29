//! The receiving side of sending files (`Deliver`), and the store for
//! `etd send` (et_proto::files has the sending side, shared with the apps).
//! Files land in `~/etd-downloads/`.
use std::collections::BTreeMap;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::files::{check_names, mb, Files, Reservation, GC_EVERY, MAX_ITEMS, PROGRESS_EVERY};
use et_proto::{Response, SharedItem};
use iroh::endpoint::Connection;
use iroh_blobs::api::blobs::{ExportMode, ExportOptions};
use iroh_blobs::api::remote::GetProgressItem;
use iroh_blobs::format::collection::Collection;
use iroh_blobs::{Hash, HashAndFormat};
use n0_future::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWrite;
use tokio::sync::OnceCell;
use tracing::{debug, info};

use crate::config::Paths;
use crate::local;
use crate::ops;
use crate::retention;
use crate::tmux::Env;

/// A delivery, a move and the Logbook's archive must leave this much free on
/// the disk.
pub(crate) const FREE_MARGIN: u64 = 2 * 1024 * 1024 * 1024;
/// A sender from which nothing comes for this long is gone, though its
/// connection is open.
const IDLE: Duration = Duration::from_secs(60);

/// The store, opened at first use (most etds never send a file).
#[derive(Debug, Default)]
pub struct Lazy(OnceCell<Arc<Files>>);

impl Lazy {
    pub async fn get(&self, paths: &Paths) -> anyhow::Result<Arc<Files>> {
        let dir = paths.state.join("blobs");
        self.0.get_or_try_init(|| async move { Files::open(&dir, GC_EVERY).await }).await.cloned()
    }

    /// The store, if this machine has one: to look into it is no reason to
    /// make it.
    pub async fn there(&self, paths: &Paths) -> anyhow::Result<Option<Arc<Files>>> {
        if self.0.initialized() || paths.state.join("blobs").is_dir() {
            return Ok(Some(self.get(paths).await?));
        }
        Ok(None)
    }
}

/// `Deliver`: fetches collection `hash` over `conn` (from the member at its
/// other end), writes it under `downloads`, and returns the top-level paths.
/// A session that moves here (`is_move`) goes under `moves` instead, for this
/// user only. `Progress` frames go to `out`.
pub async fn deliver<W: AsyncWrite + Unpin>(
    files: &Files,
    conn: &Connection,
    hash: Hash,
    downloads: &Path,
    moves: &Path,
    out: &mut W,
) -> anyhow::Result<Vec<PathBuf>> {
    deliver_within(files, conn, hash, downloads, moves, out, IDLE).await
}

async fn deliver_within<W: AsyncWrite + Unpin>(
    files: &Files,
    conn: &Connection,
    hash: Hash,
    downloads: &Path,
    moves: &Path,
    out: &mut W,
    idle: Duration,
) -> anyhow::Result<Vec<PathBuf>> {
    let content = HashAndFormat::hash_seq(hash);
    let sizes = iroh_blobs::get::request::get_hash_seq_and_sizes(conn, &hash, 32 * (MAX_ITEMS as u64 + 1), None);
    // They come without a sign of progress, a little of each file, so this
    // waits longer.
    let (_, sizes) =
        tokio::time::timeout(idle * 5, sizes).await.context("the sender did not answer")?.context("ask the sender for the sizes")?;
    let total = total(&sizes)?;
    let mut room = files.reserve(downloads, total, FREE_MARGIN)?;
    // Keeps the blobs from garbage collection. Each delivery has its own, so
    // the end of one does not take them from another of the same content.
    let _keep = files.store().tags().temp_tag(content).await?;
    fetch(files, conn, content, total, &mut room, out, idle).await?;
    write_out(files, content, downloads, moves, &mut room).await
}

fn total(sizes: &[u64]) -> anyhow::Result<u64> {
    sizes.iter().try_fold(0u64, |sum, size| sum.checked_add(*size)).context("the sender's sizes are too large")
}

/// Gets what the store lacks of `content`. An error if nothing comes for `idle`.
async fn fetch<W: AsyncWrite + Unpin>(
    files: &Files,
    conn: &Connection,
    content: HashAndFormat,
    total: u64,
    room: &mut Reservation,
    out: &mut W,
    idle: Duration,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let mut last = Instant::now() - PROGRESS_EVERY;
    let mut fetch = files.store().remote().fetch(conn.clone(), content).stream();
    let stalled = || format!("nothing came from the sender for {idle:?}");
    let stats = loop {
        match tokio::time::timeout(idle, fetch.next()).await.with_context(stalled)?.context("the fetch ended")? {
            GetProgressItem::Progress(done) => {
                room.store_lacks(total.saturating_sub(done));
                if last.elapsed() >= PROGRESS_EVERY {
                    last = Instant::now();
                    tokio::time::timeout(idle, local::send(out, &Response::Progress { done, total })).await.with_context(stalled)??;
                }
            }
            GetProgressItem::Done(stats) => break stats,
            GetProgressItem::Error(e) => bail!("fetch: {e}"),
        }
    };
    room.store_lacks(0);
    local::send(out, &Response::Progress { done: total, total }).await?;
    info!("fetched {} of {} in {:?}", mb(stats.payload_bytes_read), mb(total), started.elapsed());
    Ok(())
}

/// Copies the collection `content` out of the store. The top-level paths.
async fn write_out(
    files: &Files,
    content: HashAndFormat,
    downloads: &Path,
    moves: &Path,
    room: &mut Reservation,
) -> anyhow::Result<Vec<PathBuf>> {
    let store = files.store();
    let collection = Collection::load(content.hash, store.as_ref()).await?;
    let names: Vec<String> = collection.iter().map(|(name, _)| name.clone()).collect();
    let moved = is_move(&names);
    if moved {
        et_proto::private::make_dir(moves)?;
    }
    let dir = if moved { moves } else { downloads };
    let (targets, tops) = plan(&names, dir)?;
    let written = async {
        if moved {
            // Before the conversation is in it.
            for top in &tops {
                std::fs::set_permissions(&top.path, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        // A file at the top level: under a hidden name first, then renamed
        // over the empty file that holds its name.
        let mut parts: Vec<(Part, PathBuf)> = Vec::new();
        if tops.iter().any(|top| top.is_file) {
            Part::sweep(dir);
        }
        for ((name, hash), Target { path, is_top }) in collection.iter().zip(targets) {
            let target = if is_top {
                let part = Part::new(dir)?;
                let target = part.0.clone();
                parts.push((part, path));
                target
            } else {
                new_file(&path, name)?;
                path
            };
            // Copy, never reference: the user may change or delete the file.
            store
                .export_with_opts(ExportOptions { hash: *hash, target: target.clone(), mode: ExportMode::Copy })
                .await
                .with_context(|| format!("write {}", target.display()))?;
            room.copied(std::fs::symlink_metadata(&target).map(|m| m.len()).unwrap_or(0));
            debug!("wrote {}", target.display());
        }
        for (part, path) in parts {
            std::fs::rename(&part.0, &path).with_context(|| format!("write {}", path.display()))?;
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = written {
        tops.iter().for_each(Top::release);
        return Err(e);
    }
    Ok(tops.into_iter().map(|t| t.path).collect())
}

/// Makes the folders of `path`, a file `name` of this delivery in a folder
/// that is new. If it is there already, the disk takes two names of the
/// delivery for one (macOS: `Notes.txt` and `notes.txt`), and one of the
/// files would be lost.
fn new_file(path: &Path, name: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(path.parent().context("no parent")?).with_context(|| format!("make the folder of {name}"))?;
    if std::fs::symlink_metadata(path).is_ok() {
        bail!("{name}: another file of the same folder has this name on this disk (small and capital letters are the same here)");
    }
    Ok(())
}

/// The hidden name of a file that is being written: a write that stops half
/// way never leaves a cut-off file under the real name. In a folder of its
/// own, so it is no name that a delivery can have, and short.
struct Part(PathBuf);

impl Part {
    const DIR: &str = ".etd-parts";

    fn new(dir: &Path) -> anyhow::Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let parts = dir.join(Self::DIR);
        et_proto::private::make_dir(&parts).with_context(|| format!("make {}", parts.display()))?;
        let part = Self(parts.join(format!("{}-{n}", std::process::id())));
        // Of an earlier etd that had this process's number.
        let _ = std::fs::remove_file(&part.0);
        Ok(part)
    }

    /// Removes what an etd that was stopped left in `dir`: its parts, and
    /// those of an etd before 0.0.45 (`.<name>.etd-part`, beside the empty
    /// file `<name>`).
    fn sweep(dir: &Path) {
        let runs = |pid: &str| pid.parse().is_ok_and(crate::logbook::reader::alive);
        for entry in std::fs::read_dir(dir.join(Self::DIR)).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().split_once('-').is_some_and(|(pid, _)| runs(pid)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(of) = name.to_str().and_then(|n| n.strip_prefix('.')?.strip_suffix(".etd-part")) else { continue };
            let holder = dir.join(of);
            if std::fs::symlink_metadata(&holder).is_ok_and(|m| m.is_file() && m.len() == 0) {
                let _ = std::fs::remove_file(entry.path());
                let _ = std::fs::remove_file(holder);
            }
        }
    }
}

impl Drop for Part {
    /// After the rename there is nothing to remove.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The folder that `etd move` sends (moves.rs): `move-<id>/`, with its
/// `work.json`. It holds a conversation, and is no file for the user.
fn is_move(names: &[String]) -> bool {
    let top = names.first().and_then(|n| n.split('/').next()).unwrap_or_default();
    let id = top.strip_prefix("move-").unwrap_or_default();
    id.len() == 16
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && names.iter().all(|n| n.strip_prefix(top).is_some_and(|rest| rest.starts_with('/')))
        && names.iter().any(|n| n[top.len()..] == *"/work.json")
}

/// Held while `deliveries.jsonl` is appended to or rewritten (one etd
/// process writes it, from tasks that run at the same time).
static DELIVERIES: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One line of `deliveries.jsonl`.
#[derive(Debug, Serialize, Deserialize)]
struct Logged {
    path: String,
    from: String,
    received: u64,
    session: Option<String>,
}

/// Notes a delivery for `Shared`.
pub fn log_delivery(paths: &Paths, tops: &[PathBuf], from: &str, session: Option<&str>) -> anyhow::Result<()> {
    let mut lines = String::new();
    for top in tops {
        let line = Logged {
            path: top.display().to_string(),
            from: from.to_string(),
            received: crate::config::now_secs(),
            session: session.map(str::to_string),
        };
        lines.push_str(&serde_json::to_string(&line)?);
        lines.push('\n');
    }
    let _log = DELIVERIES.lock().unwrap_or_else(|e| e.into_inner());
    let mut file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(paths.deliveries())?;
    // Made by an older etd, open to others.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    std::io::Write::write_all(&mut file, lines.as_bytes())?;
    Ok(())
}

fn logged(paths: &Paths) -> Vec<Logged> {
    let text = std::fs::read_to_string(paths.deliveries()).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// The deliveries still on disk, newest first; a path delivered twice
/// counts once (the latest). It walks every folder: not on an async thread.
pub fn shared(paths: &Paths, machine: &str) -> Vec<SharedItem> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for l in logged(paths).into_iter().rev() {
        let path = PathBuf::from(&l.path);
        if !seen.insert(l.path.clone()) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        out.push(SharedItem {
            machine: machine.to_string(),
            name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            size: if meta.is_dir() {
                et_proto::files::walk(&path).unwrap_or_default().iter().filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum()
            } else {
                meta.len()
            },
            is_dir: meta.is_dir(),
            path: l.path,
            from: l.from,
            received: l.received,
            session: l.session,
        });
    }
    out
}

/// `path` if it is inside `downloads` (after symlinks), not `downloads` itself.
pub fn inside(downloads: &Path, path: &str) -> anyhow::Result<PathBuf> {
    let full = Path::new(path).canonicalize().with_context(|| path.to_string())?;
    let base = downloads.canonicalize().with_context(|| downloads.display().to_string())?;
    if full == base || !full.starts_with(&base) {
        bail!("{path} is not in {}", downloads.display());
    }
    Ok(full)
}

/// Deletes a shared file or folder, and its log lines. Only one that is
/// directly in `downloads`, as a delivery is; of a symlink, only the link.
pub fn unshare(paths: &Paths, downloads: &Path, path: &str) -> anyhow::Result<()> {
    let base = downloads.canonicalize().with_context(|| downloads.display().to_string())?;
    let (parent, name) = Path::new(path).parent().zip(Path::new(path).file_name()).with_context(|| format!("{path} is no file"))?;
    if parent.canonicalize().with_context(|| path.to_string())? != base {
        bail!("{path} is not in {}", downloads.display());
    }
    let full = base.join(name);
    if std::fs::symlink_metadata(&full).with_context(|| path.to_string())?.is_dir() {
        std::fs::remove_dir_all(&full)?;
    } else {
        std::fs::remove_file(&full)?;
    }
    // Its lines by the folder after symlinks: a line may name it as
    // /var/folders/… and the command as /private/var/folders/… (macOS).
    let same = |logged: &Path| {
        logged.file_name() == Some(name) && logged.parent().and_then(|dir| dir.canonicalize().ok()).is_some_and(|dir| dir == base)
    };
    keep_logged(paths, |l| l.path != path && !same(Path::new(&l.path))).map(drop)
}

/// Removes the log lines that `keep` is not true for: how many.
fn keep_logged(paths: &Paths, mut keep: impl FnMut(&Logged) -> bool) -> anyhow::Result<usize> {
    // Held across the read and the rename, so no delivery logged meanwhile is lost.
    let _log = DELIVERIES.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = logged(paths);
    let before = all.len();
    all.retain(|l| keep(l));
    if all.len() < before {
        let mut text = String::new();
        for l in &all {
            text.push_str(&serde_json::to_string(l)?);
            text.push('\n');
        }
        et_proto::private::write(&paths.deliveries(), text.as_bytes())?;
    }
    Ok(before - all.len())
}

/// Removes the log lines of deliveries that are gone, and what a stopped etd
/// was about to send (`Staged`): how many (retention.rs).
pub fn clean(paths: &Paths, _now: u64) -> anyhow::Result<usize> {
    let gone = |path: &Path| {
        // With its folder gone too it can be on a disk that is not there now.
        let folder = path.parent().is_some_and(|dir| dir.is_dir());
        folder && std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let mut removed = keep_logged(paths, |l| !gone(Path::new(&l.path)))?;
    for (name, path) in retention::entries(&staging(paths)) {
        let pid = name.split_once('-').and_then(|(pid, _)| pid.parse().ok());
        if pid.is_some_and(|pid| !crate::logbook::reader::alive(pid)) {
            removed += usize::from(retention::remove(&path)?);
        }
    }
    Ok(removed)
}

/// Where a `Staged` file is, in a folder `<pid>-<n>`.
fn staging(paths: &Paths) -> PathBuf {
    paths.state.join("logbook-send")
}

/// Writes `bytes` as `name` in `downloads`, mode 0600, under the first free
/// name, as a delivery from another machine would.
pub fn place(downloads: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    let (_, tops) = plan(&[name.to_string()], downloads)?;
    let top = match &tops[..] {
        [top] if top.is_file => top,
        _ => {
            tops.iter().for_each(Top::release);
            bail!("{name:?} is not a file name");
        }
    };
    // Over the empty file that holds the name.
    if let Err(e) = et_proto::private::write(&top.path, bytes) {
        top.release();
        return Err(e).with_context(|| format!("write {}", top.path.display()));
    }
    Ok(top.path.clone())
}

/// A file to send, in a folder of its own: two sends at once never share it,
/// and the receiver sees its real name. Dropping it removes both.
#[derive(Debug)]
pub struct Staged {
    dir: PathBuf,
    pub path: PathBuf,
}

impl Staged {
    pub fn new(paths: &Paths, name: &str, bytes: &[u8]) -> anyhow::Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = staging(paths);
        et_proto::private::make_dir(&root)?;
        // Made by an older etd, maybe open to others.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let dir = root.join(format!("{}-{n}", std::process::id()));
        let staged = Self { path: dir.join(name), dir };
        et_proto::private::write(&staged.path, bytes)?;
        Ok(staged)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `$ETD_DOWNLOADS` (a leading `~/` is the home directory), else
/// `~/etd-downloads`.
pub fn downloads(env: &Env) -> anyhow::Result<PathBuf> {
    let home = ops::home(env)?;
    let set = std::env::var("ETD_DOWNLOADS").ok().or_else(|| env.get("ETD_DOWNLOADS").cloned()).filter(|s| !s.is_empty());
    Ok(match set {
        Some(dir) => match dir.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(dir),
        },
        None => home.join("etd-downloads"),
    })
}

/// `text` for a terminal: a control character is shown as its escape (`\r`,
/// `\u{1b}`), so a file's name cannot move the cursor or press a key.
pub fn printable(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { c.escape_default().to_string() } else { c.to_string() }).collect()
}

/// A top-level path a delivery has claimed under the downloads folder.
#[derive(Debug, PartialEq)]
struct Top {
    path: PathBuf,
    /// An empty file that holds the name, until the real one is renamed over
    /// it (`Part`). Else a folder.
    is_file: bool,
}

impl Top {
    /// Removes what the delivery claimed (after a failure).
    fn release(&self) {
        let _ = if self.is_file { std::fs::remove_file(&self.path) } else { std::fs::remove_dir_all(&self.path) };
    }
}

/// Where one file of a delivery goes.
#[derive(Debug, PartialEq)]
struct Target {
    path: PathBuf,
    /// It is a `Top` itself, not in a folder.
    is_top: bool,
}

/// Where each item is written under `dir`, and the top-level paths. A
/// top-level name that is taken gets ` (2)`, ` (3)`… (`a (2).txt`, `out
/// (2)`). Each top-level path is claimed on disk here (a new folder, or an
/// empty file), so two deliveries at the same time never pick the same one.
/// Names are checked before anything is created.
fn plan(names: &[String], dir: &Path) -> anyhow::Result<(Vec<Target>, Vec<Top>)> {
    let split = check_names(names)?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut claimed: BTreeMap<&str, usize> = BTreeMap::new();
    let mut tops: Vec<Top> = Vec::new();
    let mut targets = Vec::new();
    for parts in &split {
        let index = match claimed.get(parts[0]) {
            Some(&i) => i,
            None => match claim(dir, parts[0], parts.len() == 1) {
                Ok(top) => {
                    tops.push(top);
                    claimed.insert(parts[0], tops.len() - 1);
                    tops.len() - 1
                }
                Err(e) => {
                    tops.iter().for_each(Top::release);
                    return Err(e);
                }
            },
        };
        let top = &tops[index];
        targets.push(Target { path: parts[1..].iter().fold(top.path.clone(), |p, part| p.join(part)), is_top: top.is_file });
    }
    Ok((targets, tops))
}

/// The longest file name, in bytes (macOS counts 255 UTF-16 units: never less).
const MAX_FILE_NAME: usize = 255;

/// Claims the first free name of `name`, `name (2)`… in `dir`: creates the
/// folder or an empty file, which fails if another delivery (or anything
/// else) made it first; then the next name is tried.
fn claim(dir: &Path, name: &str, is_file: bool) -> anyhow::Result<Top> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if is_file && !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    // A long name loses the end of its stem to the number.
    let numbered = |n: u32| {
        let end = format!(" ({n}){ext}");
        let room = MAX_FILE_NAME.saturating_sub(end.len());
        let cut = (0..=stem.len().min(room)).rev().find(|&at| stem.is_char_boundary(at)).unwrap_or(0);
        format!("{}{end}", &stem[..cut])
    };
    let candidates = std::iter::once(name.to_string()).chain((2..).map(numbered));
    for candidate in candidates.take(10_000) {
        let path = dir.join(&candidate);
        let made = if is_file {
            std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map(drop)
        } else {
            std::fs::create_dir(&path)
        };
        match made {
            Ok(()) => return Ok(Top { path, is_file }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
        }
    }
    bail!("no free name for {name} in {}", dir.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_keeps_trees_and_renames_taken_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x").unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        let names = ["a.txt", "out/x/y.bin", "out/z", "Makefile"].map(String::from);
        let (targets, tops) = plan(&names, dir.path()).unwrap();
        let d = dir.path();
        let wanted = [("a (2).txt", true), ("out (2)/x/y.bin", false), ("out (2)/z", false), ("Makefile", true)];
        assert_eq!(targets, wanted.map(|(path, is_top)| Target { path: d.join(path), is_top }));
        let paths: Vec<_> = tops.iter().map(|t| t.path.clone()).collect();
        assert_eq!(paths, [d.join("a (2).txt"), d.join("out (2)"), d.join("Makefile")]);
        // Claimed on disk: a second delivery at the same time picks other names.
        assert!(d.join("a (2).txt").is_file() && d.join("out (2)").is_dir() && d.join("Makefile").is_file());
        let (_, again) = plan(&names, dir.path()).unwrap();
        let paths: Vec<_> = again.iter().map(|t| t.path.clone()).collect();
        assert_eq!(paths, [d.join("a (3).txt"), d.join("out (3)"), d.join("Makefile (2)")]);
        again.iter().for_each(Top::release);
        assert!(!d.join("out (3)").exists() && !d.join("Makefile (2)").exists());
    }

    /// Bad names, and a name that is both a file and a folder, are refused
    /// before anything is created.
    #[test]
    fn plan_refuses_bad_collections_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // Control characters: a delivered path is typed into a session, where
        // they would be keys (Enter, Escape, Ctrl-C).
        for bad in ["../x", "a//b", "/abs", "a/./b", "a\\b", "a'\rid\r", "a\nb", "a\x1b[Ab", "a\x03", "dir/a\rb", "a\u{9b}b"] {
            assert!(plan(&["ok.txt".to_string(), bad.to_string()], d).is_err(), "{bad:?} was allowed");
        }
        for names in [&["notes", "notes/a.txt"][..], &["x/notes/a.txt", "x/notes", "first.txt"], &["a", "a"]] {
            let names: Vec<String> = names.iter().map(|s| s.to_string()).collect();
            assert!(plan(&names, d).is_err(), "{names:?} was allowed");
        }
        assert_eq!(std::fs::read_dir(d).unwrap().count(), 0, "something was created");
    }

    #[test]
    fn placed_and_staged_files_are_private_and_never_share_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let first = place(dir.path(), "log.md", b"one").unwrap();
        let second = place(dir.path(), "log.md", b"two").unwrap();
        assert_eq!(second, dir.path().join("log (2).md"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one", "not written over");
        assert_eq!((mode(&first), mode(&second)), (0o600, 0o600));
        assert!(place(dir.path(), "../out.md", b"x").is_err());
        assert!(place(dir.path(), "a/b.md", b"x").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "nothing else was made");

        let paths = Paths::at(dir.path().join("etd"));
        let root = paths.state.join("logbook-send");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (a, b) = (Staged::new(&paths, "log.md", b"a").unwrap(), Staged::new(&paths, "log.md", b"b").unwrap());
        assert_eq!((std::fs::read(&a.path).unwrap(), std::fs::read(&b.path).unwrap()), (b"a".to_vec(), b"b".to_vec()));
        assert_eq!((mode(&a.path), mode(&root)), (0o600, 0o700));
        drop((a, b));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    /// Only what was delivered goes, and never what a link points to.
    #[test]
    fn unshare_removes_one_top_level_item_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, d) = (Paths::at(dir.path().join("etd")), dir.path().join("in"));
        std::fs::create_dir_all(&paths.state).unwrap();
        std::fs::create_dir_all(d.join("out/sub")).unwrap();
        std::fs::write(d.join("out/sub/a.txt"), "a").unwrap();
        std::fs::write(dir.path().join("mine.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(d.join("out"), d.join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("mine.txt"), d.join("away")).unwrap();
        // As an older etd left it.
        std::fs::write(paths.deliveries(), "").unwrap();
        std::fs::set_permissions(paths.deliveries(), std::fs::Permissions::from_mode(0o644)).unwrap();
        log_delivery(&paths, &[d.join("out"), d.join("link")], "trigkey", None).unwrap();
        assert_eq!(std::fs::metadata(paths.deliveries()).unwrap().permissions().mode() & 0o777, 0o600);

        let gone = |p: &Path| unshare(&paths, &d, &p.display().to_string());
        for bad in [d.join("out/sub"), d.join("out/sub/a.txt"), d.clone(), d.join(".."), d.join("out/.."), dir.path().join("mine.txt")] {
            assert!(gone(&bad).is_err(), "{}", bad.display());
        }
        gone(&d.join("link")).unwrap();
        gone(&d.join("away")).unwrap();
        assert!(d.join("out/sub/a.txt").exists() && dir.path().join("mine.txt").exists(), "a link's target went");
        assert_eq!(shared(&paths, "gmktec").len(), 1);
        gone(&d.join("out")).unwrap();
        assert!(!d.join("out").exists() && shared(&paths, "gmktec").is_empty());
    }

    #[test]
    fn the_log_forgets_what_is_gone_and_a_stopped_etds_file_goes() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, d) = (Paths::at(dir.path().join("etd")), dir.path().join("in"));
        std::fs::create_dir_all(&paths.state).unwrap();
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("here.txt"), "a").unwrap();
        let away = dir.path().join("disk/away.txt");
        log_delivery(&paths, &[d.join("here.txt"), d.join("gone.txt"), away], "trigkey", None).unwrap();
        // A process that has ended, and this one.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let left = staging(&paths).join(format!("{}-0", child.id()));
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("logbook.md"), "text").unwrap();
        let staged = Staged::new(&paths, "now.md", b"text").unwrap();

        assert_eq!(clean(&paths, 0).unwrap(), 2);
        let names = |l: &Logged| Path::new(&l.path).file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(logged(&paths).iter().map(names).collect::<Vec<_>>(), ["here.txt", "away.txt"], "its disk may come back");
        assert!(!left.exists() && staged.path.exists());
        assert_eq!(clean(&paths, 0).unwrap(), 0);
    }

    #[test]
    fn a_move_is_told_from_the_users_files() {
        let is = |names: &[&str]| is_move(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        let id = "move-00112233aabbccdd";
        assert!(is(&[&format!("{id}/transcript.jsonl"), &format!("{id}/work.json")]));
        assert!(!is(&[&format!("{id}/work.json"), "a.txt"]), "something else too");
        assert!(!is(&[&format!("{id}/work.json"), &format!("{id}x/a.txt")]));
        assert!(!is(&[&format!("{id}/a.txt")]) && !is(&["move-house/work.json"]) && !is(&["work.json"]) && !is(&[]));
    }

    #[test]
    fn printable_shows_control_characters_as_text() {
        assert_eq!(printable("/h/é (2).md"), "/h/é (2).md");
        assert_eq!(printable("a\r\n\x1b[2Jb\x03"), "a\\r\\n\\u{1b}[2Jb\\u{3}");
    }

    /// Two connected endpoints: `(the sender's, the receiver's)`.
    async fn connected() -> (Connection, Connection, [iroh::Endpoint; 2]) {
        use iroh::endpoint::presets;
        let a = iroh::Endpoint::builder(presets::Minimal).bind().await.unwrap();
        let b = iroh::Endpoint::builder(presets::Minimal).alpns(vec![b"t".to_vec()]).bind().await.unwrap();
        let port = b.bound_sockets().iter().find(|s| s.is_ipv4()).unwrap().port();
        let addr = iroh::EndpointAddr::new(b.id()).with_ip_addr(([127, 0, 0, 1], port).into());
        let accepting = tokio::spawn({
            let b = b.clone();
            async move { b.accept().await.unwrap().await.unwrap() }
        });
        let conn = a.connect(addr, b"t").await.unwrap();
        (conn, accepting.await.unwrap(), [a, b])
    }

    /// Names as long as a disk takes, also when they are taken, and a file
    /// that is called as an unfinished one is.
    #[tokio::test(flavor = "multi_thread")]
    async fn long_and_odd_names_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let long = format!("{}.txt", "x".repeat(251));
        let names = [long.as_str(), "notes.txt", ".notes.txt.etd-part"];
        for name in names {
            std::fs::write(src.join(name), name).unwrap();
        }
        let sender = Files::open(&dir.path().join("a"), GC_EVERY).await.unwrap();
        let receiver = Files::open(&dir.path().join("b"), GC_EVERY).await.unwrap();
        let (conn, incoming, _ends) = connected().await;
        let outgoing = sender.import(&names.map(|n| src.join(n))).await.unwrap();
        sender.serve_on(&conn);
        let (downloads, moves) = (dir.path().join("in"), dir.path().join("moves"));
        for nth in 0..2 {
            let paths = deliver(&receiver, &incoming, outgoing.hash(), &downloads, &moves, &mut tokio::io::sink()).await.unwrap();
            let mut got: Vec<String> = paths.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect();
            got.sort();
            let mut want = names.map(String::from);
            want.sort();
            assert_eq!(got, want, "delivery {nth}");
        }
        assert_eq!(std::fs::read_dir(downloads.join(Part::DIR)).unwrap().count(), 0);
    }

    #[test]
    fn sizes_that_are_no_real_sizes_are_refused() {
        assert_eq!(total(&[1, 2, 3]).unwrap(), 6);
        // The sum would be 1.
        assert!(total(&[u64::MAX, 2]).is_err());
    }

    /// The sender keeps its connection open and sends no more: the delivery
    /// ends, holds nothing, and another one of the same content goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sender_that_stalls_ends_its_delivery_only() {
        use iroh_blobs::provider::events::{EventMask, EventSender, ProviderMessage, ThrottleMode};
        use std::sync::atomic::{AtomicU64, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        let file = dir.path().join("clip.mov");
        std::fs::write(&file, &data).unwrap();
        let gc = Duration::from_millis(100);
        let sender = Files::open(&dir.path().join("a"), GC_EVERY).await.unwrap();
        let receiver = Files::open(&dir.path().join("b"), gc).await.unwrap();
        let outgoing = sender.import(&[file]).await.unwrap();
        // Serves on a connection, up to `limit` bytes.
        let serve = |conn: Connection, limit: Arc<AtomicU64>| {
            let (events, mut asked) = EventSender::channel(16, EventMask { throttle: ThrottleMode::Intercept, ..EventMask::DEFAULT });
            tokio::spawn(iroh_blobs::provider::handle_connection(conn, (**sender.store()).clone(), events));
            tokio::spawn(async move {
                let mut sent = 0;
                while let Some(message) = asked.recv().await {
                    let ProviderMessage::Throttle(message) = message else { continue };
                    sent += message.size;
                    while sent > limit.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    message.tx.send(Ok(())).await.ok();
                }
            });
        };
        let ((stuck, from_stuck, _e1), (slow, from_slow, _e2)) = (connected().await, connected().await);
        let raise = Arc::new(AtomicU64::new(1_000_000));
        serve(stuck, Arc::new(AtomicU64::new(1_000_000)));
        serve(slow, raise.clone());
        let (downloads, moves, hash) = (dir.path().join("in"), dir.path().join("moves"), outgoing.hash());
        let start = |conn: Connection, idle: Duration| {
            let (receiver, downloads, moves) = (receiver.clone(), downloads.clone(), moves.clone());
            tokio::spawn(async move { deliver_within(&receiver, &conn, hash, &downloads, &moves, &mut tokio::io::sink(), idle).await })
        };
        let (first, second) = (start(from_stuck, Duration::from_secs(2)), start(from_slow, IDLE));
        let err = tokio::time::timeout(Duration::from_secs(30), first).await.expect("it stalls for ever").unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("nothing came"), "{err:#}");
        // Some collections run: what the second has so far stays.
        tokio::time::sleep(gc * 8).await;
        raise.store(u64::MAX, Ordering::SeqCst);
        let paths = second.await.unwrap().unwrap();
        assert!(std::fs::read(&paths[0]).unwrap() == data);
        assert_eq!(receiver.store().tags().list_temp_tags().await.unwrap().count().await, 0);
    }

    /// What an etd that was stopped left, and nothing else.
    #[test]
    fn sweeps_the_parts_of_an_etd_that_was_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir(d.join(Part::DIR)).unwrap();
        let write = |name: &str, text: &str| std::fs::write(d.join(name), text).unwrap();
        write(".etd-parts/2000000000-0", "half");
        write(&format!(".etd-parts/{}-7", std::process::id()), "being written");
        // An older etd's: the part, and the empty file that holds the name.
        write(".report.pdf.etd-part", "half");
        write("report.pdf", "");
        // The user's.
        write(".notes.etd-part", "mine");
        write("notes", "mine");
        write(".alone.etd-part", "mine");
        write("empty", "");
        Part::sweep(d);
        let mut left: Vec<String> =
            et_proto::files::walk(d).unwrap().iter().map(|p| p.strip_prefix(d).unwrap().display().to_string()).collect();
        left.sort();
        let running = format!(".etd-parts/{}-7", std::process::id());
        assert_eq!(left, [".alone.etd-part", &running, ".notes.etd-part", "empty", "notes"]);
    }

    /// macOS takes `Notes.txt` and `notes.txt` for one file.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_names_that_are_one_on_this_disk_lose_no_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "").unwrap();
        let folds = dir.path().join("A").exists();
        let sender = Files::open(&dir.path().join("s"), GC_EVERY).await.unwrap();
        let receiver = Files::open(&dir.path().join("r"), GC_EVERY).await.unwrap();
        // As a machine with another kind of disk sends it.
        let mut items = Vec::new();
        for name in ["d/Notes.txt", "d/notes.txt", "e.txt", "E.txt"] {
            items.push((name.to_string(), sender.store().blobs().add_slice(name).await.unwrap().hash));
        }
        let nested = items[..2].iter().cloned().collect::<Collection>().store(sender.store()).await.unwrap();
        let tops = items[2..].iter().cloned().collect::<Collection>().store(sender.store()).await.unwrap();
        let (conn, incoming, _ends) = connected().await;
        tokio::spawn(iroh_blobs::provider::handle_connection(conn, (**sender.store()).clone(), Default::default()));
        let (downloads, moves) = (dir.path().join("in"), dir.path().join("moves"));
        let got = deliver(&receiver, &incoming, nested.hash(), &downloads, &moves, &mut tokio::io::sink()).await;
        if folds {
            assert!(format!("{:#}", got.unwrap_err()).contains("small and capital"));
            assert!(!downloads.join("d").exists(), "nothing half written stays");
        } else {
            assert_eq!(std::fs::read_to_string(got.unwrap()[0].join("Notes.txt")).unwrap(), "d/Notes.txt");
        }
        // At the top level, the second gets a number.
        let got = deliver(&receiver, &incoming, tops.hash(), &downloads, &moves, &mut tokio::io::sink()).await.unwrap();
        assert_eq!(got.iter().map(|p| std::fs::read_to_string(p).unwrap()).collect::<Vec<_>>(), ["e.txt", "E.txt"]);
        // The check itself, on every disk.
        assert!(new_file(&got[0], "e.txt").is_err() && new_file(&downloads.join("n/x"), "n/x").is_ok());
    }

    /// Deliver between two stores, then let both collect garbage: the
    /// sender's original (imported by reference) and the delivered copy stay.
    #[tokio::test(flavor = "multi_thread")]
    async fn garbage_collection_keeps_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("src/report.bin");
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        std::fs::write(&original, &data).unwrap();

        let gc = Duration::from_millis(300);
        let sender = Files::open(&dir.path().join("a"), gc).await.unwrap();
        let receiver = Files::open(&dir.path().join("b"), gc).await.unwrap();
        let (conn, incoming, _ends) = connected().await;

        let outgoing = sender.import(std::slice::from_ref(&original)).await.unwrap();
        // The receiver keeps its copy until this tag goes: a collection may
        // run at any moment, also between a delivery and the look at the store.
        receiver.store().tags().set("test", HashAndFormat::hash_seq(outgoing.hash())).await.unwrap();
        sender.serve_on(&conn);
        let (downloads, moves) = (dir.path().join("etd-downloads"), dir.path().join("moves"));
        let paths = deliver(&receiver, &incoming, outgoing.hash(), &downloads, &moves, &mut tokio::io::sink()).await.unwrap();
        assert_eq!(paths, [downloads.join("report.bin")]);

        // A second send of the same bytes is still served after the first ends.
        let hash = outgoing.hash();
        let again = sender.import(std::slice::from_ref(&original)).await.unwrap();
        assert_eq!(again.hash(), hash);
        drop(outgoing);
        let paths = deliver(&receiver, &incoming, hash, &downloads, &moves, &mut tokio::io::sink()).await.unwrap();
        assert_eq!(paths, [downloads.join("report (2).bin")]);

        // Not offered any more: a later fetch is refused.
        drop(again);
        let other = tempfile::tempdir().unwrap();
        assert!(deliver(&receiver, &incoming, hash, other.path(), &moves, &mut tokio::io::sink()).await.is_err());

        // An error: a file went away during the look.
        let big_in_store = |store: &str| -> anyhow::Result<usize> {
            let mut big = 0;
            for path in et_proto::files::walk(&dir.path().join(store))? {
                big += usize::from(std::fs::metadata(path)?.len() >= 3_000_000);
            }
            Ok(big)
        };
        assert_eq!(big_in_store("b").unwrap(), 1, "the receiver's store holds its copy");
        receiver.store().tags().delete("test").await.unwrap();
        // Look until a collection ran: a busy machine (the whole suite at
        // once) can take much longer than a few intervals.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !matches!(big_in_store("b"), Ok(0)) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(gc).await;
        }
        assert_eq!(big_in_store("b").unwrap(), 0, "garbage collection did not run in 30 s");
        assert_eq!(std::fs::read(&original).unwrap(), data, "the sender's original changed");
        assert_eq!(std::fs::read(downloads.join("report.bin")).unwrap(), data, "the delivered copy changed");
    }

    #[test]
    fn downloads_default_and_override() {
        let env: Env = [("HOME".to_string(), "/home/u".to_string())].into_iter().collect();
        if std::env::var_os("ETD_DOWNLOADS").is_none() {
            assert_eq!(downloads(&env).unwrap(), Path::new("/home/u/etd-downloads"));
        }
        let mut env2 = env.clone();
        env2.insert("ETD_DOWNLOADS".into(), "~/in".into());
        if std::env::var_os("ETD_DOWNLOADS").is_none() {
            assert_eq!(downloads(&env2).unwrap(), Path::new("/home/u/in"));
        }
    }
}
