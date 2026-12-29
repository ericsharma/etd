//! Sending files to a machine of the network, shared by etd (`etd send`) and
//! et-link (the apps). PROTOCOL.md "Sending files".
//!
//! The sender imports its files into an iroh-blobs store as one collection
//! and serves that collection on a connection IT opened to the receiver, so
//! a phone never has to accept connections. It then sends `Deliver { hash }`
//! on that connection; the receiving etd fetches the collection over the same
//! connection (only the chunks it does not have yet: a resend resumes).
//!
//! Blobs are kept only while a send or a delivery runs (tags); the store's
//! garbage collection removes the rest. The sender imports by reference, so
//! its files are not copied; the store never deletes a file it references.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{bail, Context};
use iroh::endpoint::Connection;
use iroh_blobs::api::blobs::{AddPathOptions, ImportMode};
use iroh_blobs::api::TempTag;
use iroh_blobs::format::collection::Collection;
use iroh_blobs::provider::events::{AbortReason, ConnectMode, EventMask, EventSender, ObserveMode, ProviderMessage, RequestMode};
use iroh_blobs::store::fs::options::Options;
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::store::GcConfig;
use iroh_blobs::{BlobFormat, Hash};

use crate::{read_frame, write_frame, Request, Response};

/// How often blobs that no send or delivery holds are removed.
pub const GC_EVERY: Duration = Duration::from_secs(10 * 60);
/// Tags that kept a delivery's blobs before etd 0.0.45. One that was cut left
/// its tag; now a tag ends with its delivery.
const RECV_TAG: &str = "recv/";
/// Most files in one send.
pub const MAX_ITEMS: usize = 100_000;
/// Progress is reported at most this often.
pub const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// A task that panicked with the lock leaves a set or a map that still holds.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// A blob store, and the collections offered from it.
pub struct Files {
    store: FsStore,
    dir: PathBuf,
    /// Root hashes being sent: the only ones served. Counted per send: two
    /// sends of the same bytes share one root, and the first to end must
    /// not stop serving it to the other.
    offered: Arc<Mutex<HashMap<Hash, usize>>>,
    /// Connections served on (stable ids).
    serving: Arc<Mutex<HashSet<usize>>>,
    reserved: Reserved,
}

impl std::fmt::Debug for Files {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Files").field("dir", &self.dir).field("offered", &lock(&self.offered).len()).finish()
    }
}

/// A collection being sent; while it lives, its blobs are kept and served.
pub struct Outgoing {
    files: Arc<Files>,
    root: TempTag,
    pub total: u64,
}

impl Outgoing {
    pub fn hash(&self) -> Hash {
        self.root.hash()
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        let hash = self.root.hash();
        let mut offered = lock(&self.files.offered);
        if let Some(n) = offered.get_mut(&hash) {
            *n -= 1;
            if *n == 0 {
                offered.remove(&hash);
            }
        }
    }
}

impl Files {
    pub async fn open(dir: &Path, gc: Duration) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let mut options = Options::new(dir);
        options.gc = Some(GcConfig { interval: gc, add_protected: None });
        let store = FsStore::load_with_opts(dir.join("blobs.db"), options).await.context("open the file store")?;
        // Deliveries cut by a restart: the sender sends again.
        store.tags().delete_prefix(RECV_TAG).await?;
        Ok(Arc::new(Self {
            store,
            dir: dir.to_path_buf(),
            offered: Arc::default(),
            serving: Arc::default(),
            reserved: Reserved::default(),
        }))
    }

    pub fn store(&self) -> &FsStore {
        &self.store
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Room for `total` bytes, once in the store and once under `out`, with
    /// `margin` to stay free. It is this delivery's until the end.
    pub fn reserve(&self, out: &Path, total: u64, margin: u64) -> anyhow::Result<Reservation> {
        self.reserved.take((&self.dir, total), (out, total), margin)
    }

    /// Serves the offered collections on `conn`, a connection this side
    /// opened; the other side fetches over it after `Deliver`.
    pub fn serve_on(&self, conn: &Connection) {
        let id = conn.stable_id();
        if !lock(&self.serving).insert(id) {
            return;
        }
        let (store, conn, events, serving) =
            ((*self.store).clone(), conn.clone(), only_offered(self.offered.clone(), HashSet::new()), self.serving.clone());
        tokio::spawn(async move {
            iroh_blobs::provider::handle_connection(conn, store, events).await;
            lock(&serving).remove(&id);
        });
    }

    /// Imports `paths` (files or folders) as one collection, by reference.
    /// Names are relative to each path's parent: `a.txt`, `out/x/y.bin`.
    pub async fn import(self: &Arc<Self>, paths: &[PathBuf]) -> anyhow::Result<Outgoing> {
        let (root, total) = self.collect(sources(paths)?, ImportMode::TryReference).await?;
        *lock(&self.offered).entry(root.hash()).or_insert(0) += 1;
        Ok(Outgoing { files: self.clone(), root, total })
    }

    /// Copies `path` (a file or folder) into the store as a collection: what
    /// becomes of the original does not matter from then on. `margin` stays
    /// free on the disk. The tag keeps it until a named one does; and its
    /// size.
    pub async fn copy_in(&self, path: &Path, margin: u64) -> anyhow::Result<(TempTag, u64)> {
        let sources = sources(&[path.to_path_buf()])?;
        // What the receiver would refuse, while someone is there to read why.
        check_names(&sources.keys().cloned().collect::<Vec<_>>())?;
        let mut total = 0u64;
        for file in sources.values() {
            total = total.saturating_add(std::fs::metadata(file)?.len());
        }
        // Held until the copy is on the disk.
        let _room = self.reserved.take((&self.dir, total), (&self.dir, 0), margin)?;
        self.collect(sources, ImportMode::Copy).await
    }

    /// The files `sources` (by their names) as a collection in the store, and
    /// their size. The tag keeps the items too.
    async fn collect(&self, sources: BTreeMap<String, PathBuf>, mode: ImportMode) -> anyhow::Result<(TempTag, u64)> {
        let mut items = Vec::new();
        let mut total = 0;
        for (name, path) in sources {
            total += std::fs::metadata(&path)?.len();
            let tag = self
                .store
                .add_path_with_opts(AddPathOptions { path: path.clone(), mode, format: BlobFormat::Raw })
                .temp_tag()
                .await
                .with_context(|| format!("read {}", path.display()))?;
            items.push((name, tag));
        }
        let collection: Collection = items.iter().map(|(name, tag)| (name.clone(), tag.hash())).collect();
        Ok((collection.store(&self.store).await?, total))
    }

    /// Sends an imported collection to the machine at the other end of
    /// `conn`, a connection this side opened. `progress(done, total)` for
    /// each `Progress` frame. Returns the machine's last answer (`Delivered`
    /// or `Error`).
    pub async fn send(
        &self,
        conn: &Connection,
        outgoing: &Outgoing,
        session: Option<String>,
        mut progress: impl FnMut(u64, u64),
    ) -> anyhow::Result<Response> {
        self.serve_on(conn);
        let (mut up, mut down) = conn.open_bi().await?;
        write_frame(&mut up, &Request::Deliver { hash: *outgoing.hash().as_bytes(), session }).await?;
        up.finish()?;
        loop {
            match read_frame::<Response>(&mut down).await?.context("the machine closed the stream")? {
                Response::Progress { done, total } => progress(done, total),
                last => return Ok(last),
            }
        }
    }
}

impl Files {
    /// Serves one iroh-blobs request that arrives inside an et/1 stream
    /// (after `Blobs`), from the offered collections and those in `own` (what
    /// waits for the asker) only.
    pub async fn serve_stream(
        &self,
        connection_id: u64,
        recv: iroh::endpoint::RecvStream,
        send: iroh::endpoint::SendStream,
        own: HashSet<Hash>,
    ) -> anyhow::Result<()> {
        let pair = iroh_blobs::provider::StreamPair::new(connection_id, recv, send, only_offered(self.offered.clone(), own));
        iroh_blobs::provider::handle_stream(pair, (*self.store).clone()).await.map_err(|e| anyhow::anyhow!("{e:#}"))
    }
}

/// Serves only offered roots, and those in `own` (whole collections, with
/// their children).
fn only_offered(offered: Arc<Mutex<HashMap<Hash, usize>>>, own: HashSet<Hash>) -> EventSender {
    let mask = EventMask {
        connected: ConnectMode::None,
        get: RequestMode::Intercept,
        get_many: RequestMode::Disabled,
        observe: ObserveMode::Intercept,
        ..EventMask::DEFAULT
    };
    let (tx, mut rx) = EventSender::channel(16, mask);
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let ProviderMessage::GetRequestReceived(msg) = msg {
                let ok = own.contains(&msg.request.hash) || lock(&offered).contains_key(&msg.request.hash);
                msg.tx.send(if ok { Ok(()) } else { Err(AbortReason::Permission) }).await.ok();
            } else if let ProviderMessage::ObserveRequestReceived(msg) = msg {
                msg.tx.send(Err(AbortReason::Permission)).await.ok();
            }
        }
    });
    tx
}

/// The files of `paths` (files or folders) by their names in a collection,
/// which are relative to each path's parent.
fn sources(paths: &[PathBuf]) -> anyhow::Result<BTreeMap<String, PathBuf>> {
    let mut sources = BTreeMap::new();
    for path in paths {
        let path = path.canonicalize().with_context(|| format!("{}", path.display()))?;
        let parent = path.parent().context("cannot send /")?.to_path_buf();
        for file in walk(&path)? {
            let name = name_of(file.strip_prefix(&parent)?)?;
            if sources.insert(name.clone(), file).is_some() {
                bail!("two files would be called {name}");
            }
        }
    }
    if sources.is_empty() {
        bail!("nothing to send (empty folders only)");
    }
    Ok(sources)
}

/// Every file under `path` (or `path` itself), skipping symlinks and macOS
/// folder icons (`Icon\r`: no content, and a name no machine takes), sorted.
pub fn walk(path: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut out = Vec::new();
    if meta.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries.iter().filter(|e| e.file_name() != "Icon\r") {
            out.extend(walk(&entry.path())?);
        }
    }
    Ok(out)
}

/// A relative path as a collection name: `a/b.txt`. The receiver refuses
/// control characters and `\` in it (`checked`), so they are refused here,
/// before anything is sent.
fn name_of(rel: &Path) -> anyhow::Result<String> {
    if let Some(name) = rel.to_str().filter(|n| n.chars().any(char::is_control)) {
        bail!("{name:?} has control characters in its name: rename it first");
    }
    if let Some(name) = rel.to_str().filter(|n| n.contains('\\')) {
        bail!("{name} has a \\ in its name: rename it first");
    }
    let parts: Vec<String> = rel
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str().map(str::to_string).with_context(|| format!("not UTF-8: {}", rel.display())),
            _ => bail!("bad path {}", rel.display()),
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(parts.join("/"))
}

/// The names of a sender's collection, split at `/`, if it can be written
/// out: not too many, each part a plain file name, no name twice, and none
/// that is both a file and a folder (`notes`, `notes/a.txt`), which would
/// fail half way through writing.
pub fn check_names(names: &[String]) -> anyhow::Result<Vec<Vec<&str>>> {
    if names.len() > MAX_ITEMS {
        bail!("the sender's collection has {} files, more than {MAX_ITEMS}", names.len());
    }
    let split = names.iter().map(|name| name.split('/').map(checked).collect()).collect::<anyhow::Result<_>>()?;
    let files: HashSet<&str> = names.iter().map(String::as_str).collect();
    if files.len() != names.len() {
        bail!("the sender's collection has a name twice");
    }
    for name in names {
        for (i, _) in name.match_indices('/') {
            if files.contains(&name[..i]) {
                bail!("the sender's collection has {:?} as a file and as a folder", &name[..i]);
            }
        }
    }
    Ok(split)
}

/// A name part from the sender: no `..`, no separators, not empty, and no
/// control characters (the path can be typed into a session, where `\r` is
/// Enter: Board #242).
fn checked(part: &str) -> anyhow::Result<&str> {
    if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\']) || part.chars().any(char::is_control) {
        bail!("bad file name from the sender: {part:?}");
    }
    Ok(part)
}

/// Refuses a transfer that would leave less than `margin` free. The bytes are
/// written twice, into the store and then copied out (until garbage
/// collection), so one disk that holds both needs room for both. Each side:
/// its directory, and the bytes to write there. A disk whose free space
/// cannot be read counts as full.
pub fn enough_space(store: (&Path, u64), out: (&Path, u64), margin: u64) -> anyhow::Result<()> {
    room(store, out, margin, &HashMap::new()).map(drop)
}

/// `enough_space`, where `reserved` (bytes by disk) is not free. The disk of
/// each side.
fn room(store: (&Path, u64), out: (&Path, u64), margin: u64, reserved: &HashMap<u64, u64>) -> anyhow::Result<[u64; 2]> {
    let look = |dir: &Path| -> anyhow::Result<(u64, u64)> {
        let (disk, free) = disk(dir).with_context(|| format!("free space on {}", dir.display()))?;
        Ok((disk, free.saturating_sub(reserved.get(&disk).copied().unwrap_or(0))))
    };
    let (store_disk, store_free) = look(store.0)?;
    let (out_disk, out_free) = look(out.0)?;
    let checks: &[(&Path, u64, u64)] = if store_disk == out_disk {
        &[(out.0, out_free, store.1.saturating_add(out.1))]
    } else {
        &[(store.0, store_free, store.1), (out.0, out_free, out.1)]
    };
    for &(dir, free, need) in checks {
        if free < need.saturating_add(margin) {
            bail!("not enough space on {}: {} free, {} needed + {} to stay free", dir.display(), mb(free), mb(need), mb(margin));
        }
    }
    Ok([store_disk, out_disk])
}

/// What the deliveries that run now will still write, by disk. Else each of
/// two at the same time would find room for itself alone.
#[derive(Debug, Default, Clone)]
struct Reserved(Arc<Mutex<HashMap<u64, u64>>>);

impl Reserved {
    fn take(&self, store: (&Path, u64), out: (&Path, u64), margin: u64) -> anyhow::Result<Reservation> {
        let mut reserved = lock(&self.0);
        let [store_disk, out_disk] = room(store, out, margin, &reserved)?;
        for (disk, bytes) in [(store_disk, store.1), (out_disk, out.1)] {
            let all = reserved.entry(disk).or_default();
            *all = all.saturating_add(bytes);
        }
        Ok(Reservation { of: self.clone(), store: (store_disk, store.1), out: (out_disk, out.1) })
    }
}

/// One delivery's part of `Reserved`, until it is dropped.
#[derive(Debug)]
pub struct Reservation {
    of: Reserved,
    /// Disk, and the bytes still to be written there.
    store: (u64, u64),
    out: (u64, u64),
}

impl Reservation {
    /// The store lacks only `bytes` now: the rest is on the disk, so it is
    /// not free any more.
    pub fn store_lacks(&mut self, bytes: u64) {
        self.of.shrink(&mut self.store, bytes);
    }

    /// Another `bytes` were copied out.
    pub fn copied(&mut self, bytes: u64) {
        let left = self.out.1.saturating_sub(bytes);
        self.of.shrink(&mut self.out, left);
    }
}

impl Reserved {
    fn shrink(&self, part: &mut (u64, u64), left: u64) {
        let written = part.1.saturating_sub(left);
        part.1 -= written;
        let mut reserved = lock(&self.0);
        let all = reserved.entry(part.0).or_default();
        *all = all.saturating_sub(written);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.of.shrink(&mut self.store, 0);
        self.of.shrink(&mut self.out, 0);
    }
}

/// The disk (device id) of `path` (or its nearest parent), and the bytes
/// free on it for this user.
pub fn disk(path: &Path) -> anyhow::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let mut p = path;
    while std::fs::symlink_metadata(p).is_err() {
        p = p.parent().context("no existing parent")?;
    }
    let dev = std::fs::metadata(p)?.dev();
    let c = std::ffi::CString::new(p.as_os_str().as_bytes())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and a statvfs to write into.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((dev, s.f_bavail as u64 * s.f_frsize as u64))
}

pub fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The receiver refuses names with control characters, so the sender says
    /// it first; a macOS folder icon (`Icon\r`) must not stop its folder.
    #[test]
    fn control_characters_are_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("Icon\r"), "").unwrap();
        std::fs::write(out.join("a.txt"), "a").unwrap();
        assert_eq!(walk(&out).unwrap(), [out.join("a.txt")]);
        assert_eq!(name_of(Path::new("out/a.txt")).unwrap(), "out/a.txt");
        assert!(name_of(Path::new("out/a\rid\r")).is_err());
        assert!(name_of(Path::new("a\x1b")).is_err());
        assert!(name_of(Path::new("out/a\\b")).is_err(), "no machine takes it");
    }

    #[test]
    fn too_many_names_are_refused() {
        let names: Vec<String> = (0..=MAX_ITEMS).map(|i| i.to_string()).collect();
        assert!(check_names(&names).is_err());
        assert_eq!(check_names(&names[1..]).unwrap().len(), MAX_ITEMS);
    }

    /// One disk holding the store and the copy needs room for both.
    #[test]
    fn space_counts_both_copies_on_one_disk() {
        const MARGIN: u64 = 2 * 1024 * 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let (store, out) = (dir.path().join("blobs"), dir.path().join("etd-downloads"));
        let check = |total| enough_space((&store, total), (&out, total), MARGIN);
        let (_, free) = disk(dir.path()).unwrap();
        assert!(check(1).is_ok() || free < MARGIN + 2);
        // Fits once, not twice (with room for the free space to move a little).
        if free > MARGIN + 300_000_000 {
            assert!(check((free - MARGIN) * 2 / 3).is_err());
        }
        assert!(check(u64::MAX / 2).is_err());
    }
    /// Two deliveries at once: the second has only what the first leaves.
    #[test]
    fn a_running_delivery_holds_its_room() {
        let dir = tempfile::tempdir().unwrap();
        let (_, free) = disk(dir.path()).unwrap();
        // Three quarters of the disk for one: far from what others write meanwhile.
        let (total, reserved) = (free / 8 * 3, Reserved::default());
        let take = || reserved.take((dir.path(), total), (dir.path(), total), 0);
        let mut first = take().unwrap();
        assert!(take().is_err(), "both would not fit");
        // Its bytes are on the disk (as far as the count goes): only the copy is left.
        first.store_lacks(0);
        first.copied(total / 2);
        assert_eq!(lock(&reserved.0).values().sum::<u64>(), total - total / 2);
        drop(first);
        assert_eq!(lock(&reserved.0).values().sum::<u64>(), 0);
        assert!(take().is_ok());
    }
}
