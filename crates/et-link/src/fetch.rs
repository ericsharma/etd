//! `RemoteHost::fetch_file`: a shared file or folder of a machine, copied
//! into a local directory.
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use et_proto::files::{check_names, enough_space, Files, GC_EVERY, PROGRESS_EVERY};
use et_proto::{write_frame, Request};
use iroh_blobs::api::blobs::{ExportMode, ExportOptions};
use iroh_blobs::api::remote::GetProgressItem;
use iroh_blobs::format::collection::Collection;
use iroh_blobs::protocol::{ChunkRanges, ChunkRangesExt, ChunkRangesSeq, GetRequest};
use iroh_blobs::{Hash, HashAndFormat};
use n0_future::StreamExt;

use crate::{closed, eof, invalid, stream_error, LinkError, SendProgress};

/// A fetch must leave this much free on the disk. Less than etd's: a phone is
/// often nearly full, and iOS frees more when it has to.
const FREE_MARGIN: u64 = 50_000_000;

/// The hidden name a fetched file is written under, then renamed from: a
/// write that stops half way never leaves a cut-off file under the real name.
/// It is in a folder beside the fetched ones, so no name in a collection can
/// be the same, and used once: a cancelled export can still write for a moment.
struct Part(PathBuf);

impl Part {
    const DIR: &str = ".et-parts";
    const SUFFIX: &str = ".et-part";

    fn prefix() -> String {
        format!(".{}-", std::process::id())
    }

    fn new(parts: &Path) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(parts.join(format!("{}{n}{}", Self::prefix(), Self::SUFFIX)))
    }

    /// Removes what an app that was ended left in `dir`, but not `keep`.
    fn sweep(dir: &Path, keep: &HashSet<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let left = name.starts_with('.') && name.ends_with(Self::SUFFIX) && !name.starts_with(&Self::prefix());
            if left && !keep.contains(&entry.path()) {
                let _ = std::fs::remove_file(entry.path());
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

/// One file of the collection.
struct Item {
    hash: Hash,
    size: u64,
    target: PathBuf,
}

fn protocol(e: impl std::fmt::Display) -> LinkError {
    LinkError::Protocol { message: format!("{e:#}") }
}

/// File system calls, off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, LinkError> + Send + 'static) -> Result<T, LinkError> {
    tokio::task::spawn_blocking(work).await.map_err(protocol)?
}

/// Fetches what `request` asks and the store does not have, over `conn`
/// (inside an et/1 `Blobs` stream). `progress` gets the bytes fetched so far.
async fn get(
    files: &Files,
    conn: &iroh::endpoint::Connection,
    request: GetRequest,
    mut progress: impl FnMut(u64),
) -> Result<(), LinkError> {
    let remote = files.store().remote();
    let local = remote.local_for_request(request).await.map_err(protocol)?;
    if local.is_complete() {
        return Ok(());
    }
    let (mut up, down) = conn.open_bi().await.map_err(|e| closed(&e))?;
    write_frame(&mut up, &Request::Blobs).await.map_err(stream_error)?;
    let pair = iroh_blobs::get::StreamPair::new(conn.stable_id() as u64, down, up);
    let mut fetch = remote.execute_get(pair, local.missing()).stream();
    loop {
        match fetch.next().await {
            Some(GetProgressItem::Progress(done)) => progress(done),
            Some(GetProgressItem::Done(_)) => return Ok(()),
            Some(GetProgressItem::Error(e)) => return Err(eof(conn, LinkError::Closed { message: format!("fetch: {e}") })),
            None => return Err(eof(conn, LinkError::Closed { message: "fetch ended".into() })),
        }
    }
}

/// Fetches collection `hash` over `conn` and writes it under `dir`, a folder
/// for this content only. Returns the top-level item's path. A file that is
/// there already is not fetched again. `progress` gets `total` once, when
/// all is written.
pub async fn fetch_into(
    files: &Files,
    conn: &iroh::endpoint::Connection,
    hash: Hash,
    dir: &Path,
    total: u64,
    progress: &dyn SendProgress,
) -> Result<String, LinkError> {
    let store = files.store();
    // Keeps the blobs from garbage collection. Each call has its own, and it
    // ends with the call, also when the app cancels it (drops this future).
    let _keep = store.tags().temp_tag(HashAndFormat::hash_seq(hash)).await.map_err(protocol)?;

    // First the names, and the end of each file, which proves its size.
    let about = ChunkRangesSeq::from_ranges_infinite([ChunkRanges::all(), ChunkRanges::all(), ChunkRanges::last_chunk()]);
    get(files, conn, GetRequest::new(hash, about), |_| {}).await?;
    let collection = Collection::load(hash, store.as_ref()).await.map_err(protocol)?;
    let names: Vec<String> = collection.iter().map(|(name, _)| name.clone()).collect();
    let split = check_names(&names).map_err(protocol)?;
    let top = dir.join(split.first().ok_or_else(|| protocol("empty"))?[0]);
    let mut items = Vec::with_capacity(names.len());
    for ((name, hash), parts) in collection.iter().zip(&split) {
        let have = store.blobs().observe(*hash).await.map_err(protocol)?;
        let size = have.validated_size().ok_or_else(|| protocol(format!("the size of {name:?} did not come")))?;
        items.push(Item { hash: *hash, size, target: parts.iter().fold(dir.to_path_buf(), |p, part| p.join(part)) });
    }

    // What is not there yet. An app from before `Part` could leave a cut-off
    // file: only one of the full size counts as there.
    let parts = dir.parent().unwrap_or(dir).join(Part::DIR);
    let (items, there) = blocking({
        let (dir, parts) = (dir.to_path_buf(), parts.clone());
        move || {
            Part::sweep(&parts, &HashSet::new());
            // Where apps before `.et-parts` put them.
            Part::sweep(&dir, &items.iter().map(|i| i.target.clone()).collect());
            let there: Vec<bool> =
                items.iter().map(|i| std::fs::metadata(&i.target).is_ok_and(|m| m.is_file() && m.len() == i.size)).collect();
            Ok((items, there))
        }
    })
    .await?;

    // One request for the rest; the same content under two names once.
    let mut request = GetRequest::builder();
    let mut asked = HashSet::new();
    let mut missing = 0u64;
    for (n, item) in items.iter().enumerate().filter(|(n, _)| !there[*n]) {
        if asked.insert(item.hash) {
            // Child 0 is the names.
            request = request.child(n as u64 + 1, ChunkRanges::all());
            let have = store.blobs().observe(item.hash).await.map_err(protocol)?;
            missing = missing.saturating_add(item.size.saturating_sub(have.total_bytes()));
        }
    }
    let todo: Vec<Item> = items.into_iter().zip(there).filter(|(_, there)| !there).map(|(item, _)| item).collect();
    if !todo.is_empty() {
        let written = todo.iter().fold(0u64, |sum, i| sum.saturating_add(i.size));
        // iOS clones the file out of the store: no second copy on the disk.
        let written = if cfg!(target_os = "ios") { 0 } else { written };
        let (from, dir, parts) = (files.dir().to_path_buf(), dir.to_path_buf(), parts.clone());
        let folders: HashSet<PathBuf> = todo.iter().filter_map(|i| i.target.parent().map(Path::to_path_buf)).collect();
        blocking(move || {
            enough_space((&from, missing), (&dir, written), FREE_MARGIN).map_err(|e| invalid(format!("{e:#}")))?;
            folders.iter().chain([&parts]).try_for_each(std::fs::create_dir_all).map_err(invalid)
        })
        .await?;

        let mut last: Option<Instant> = None;
        get(files, conn, request.build(hash), |done| {
            if last.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY) {
                last = Some(Instant::now());
                // 100% is for when the files are written.
                let done = total.saturating_sub(missing).saturating_add(done);
                progress.on_progress(done.min(total.saturating_sub(1)), total);
            }
        })
        .await?;
    }
    for item in todo {
        let part = Part::new(&parts);
        let failed = |target: &Path, e: &dyn std::fmt::Display| protocol(format!("write {}: {e}", target.display()));
        store
            .export_with_opts(ExportOptions { hash: item.hash, target: part.0.clone(), mode: ExportMode::Copy })
            .await
            .map_err(|e| failed(&item.target, &e))?;
        blocking(move || std::fs::rename(&part.0, &item.target).map_err(|e| failed(&item.target, &e))).await?;
    }
    progress.on_progress(total, total);
    Ok(top.display().to_string())
}

/// The store `fetch_file` writes into, apart from the send store. That one
/// holds references to files elsewhere; once such a file is moved or deleted
/// (iOS deletes a picked photo's copy), its reference would stand in for the
/// same bytes fetched back, and the copy out failed (`Error::Io`, or "local
/// failure"). This store only ever holds bytes it owns.
static FETCHED: tokio::sync::OnceCell<Arc<Files>> = tokio::sync::OnceCell::const_new();

pub async fn fetched() -> Result<Arc<Files>, LinkError> {
    FETCHED
        .get_or_try_init(|| async { open(&std::env::temp_dir().join("et-link-fetched"), GC_EVERY).await })
        .await
        .cloned()
        .map_err(|e| LinkError::Invalid { message: format!("fetch store: {e:#}") })
}

async fn open(dir: &Path, gc: Duration) -> anyhow::Result<Arc<Files>> {
    let files = Files::open(dir, gc).await?;
    // Apps before Board #258 named a tag here, and a cancelled fetch left it.
    files.store().tags().delete_prefix("fetch/").await?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex;

    use et_proto::read_frame;
    use iroh::endpoint::{presets, Connection};
    use iroh::Endpoint;
    use iroh_blobs::provider::events::{EventMask, EventSender, ProviderMessage, ThrottleMode};
    use iroh_blobs::store::mem::MemStore;

    use super::*;

    const GC: Duration = Duration::from_millis(100);

    /// The machine's side of `Blobs`, which can stall or refuse.
    #[derive(Default)]
    struct Machine {
        store: MemStore,
        /// Bytes sent, in all requests.
        sent: AtomicU64,
        /// Send no more than this until it is raised.
        limit: AtomicU64,
        stalled: AtomicBool,
        /// Drop new requests.
        refuse: AtomicBool,
    }

    impl Machine {
        async fn start() -> (Arc<Self>, Connection, [Endpoint; 2]) {
            let machine = Arc::new(Self { limit: AtomicU64::new(u64::MAX), ..Default::default() });
            let phone = Endpoint::builder(presets::Minimal).bind().await.unwrap();
            let server = Endpoint::builder(presets::Minimal).alpns(vec![b"t".to_vec()]).bind().await.unwrap();
            let port = server.bound_sockets().iter().find(|s| s.is_ipv4()).unwrap().port();
            let addr = iroh::EndpointAddr::new(server.id()).with_ip_addr(([127, 0, 0, 1], port).into());
            let (this, accepting) = (machine.clone(), server.clone());
            tokio::spawn(async move {
                let conn = accepting.accept().await.unwrap().await.unwrap();
                while let Ok((send, recv)) = conn.accept_bi().await {
                    tokio::spawn(this.clone().serve(send, recv));
                }
            });
            let conn = phone.connect(addr, b"t").await.unwrap();
            (machine, conn, [phone, server])
        }

        async fn serve(self: Arc<Self>, send: iroh::endpoint::SendStream, mut recv: iroh::endpoint::RecvStream) {
            assert!(matches!(read_frame::<Request>(&mut recv).await, Ok(Some(Request::Blobs))));
            if self.refuse.load(Ordering::SeqCst) {
                return;
            }
            let (events, mut asked) = EventSender::channel(16, EventMask { throttle: ThrottleMode::Intercept, ..EventMask::DEFAULT });
            let this = self.clone();
            tokio::spawn(async move {
                while let Some(message) = asked.recv().await {
                    let ProviderMessage::Throttle(message) = message else { continue };
                    let sent = this.sent.fetch_add(message.size, Ordering::SeqCst);
                    while sent > this.limit.load(Ordering::SeqCst) {
                        this.stalled.store(true, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    message.tx.send(Ok(())).await.ok();
                }
            });
            let pair = iroh_blobs::provider::StreamPair::new(0, recv, send, events);
            let _ = iroh_blobs::provider::handle_stream(pair, (*self.store).clone()).await;
        }

        async fn offer(&self, items: &[(&str, &[u8])]) -> Hash {
            let mut hashes = Vec::new();
            for (name, bytes) in items {
                hashes.push((name.to_string(), self.store.add_slice(bytes).await.unwrap().hash));
            }
            let root = hashes.into_iter().collect::<Collection>().store(&self.store).await.unwrap();
            let hash = root.hash();
            std::mem::forget(root);
            hash
        }
    }

    #[derive(Default)]
    struct Seen {
        /// The file that must be whole when 100% is reported.
        file: Option<(PathBuf, u64)>,
        calls: Mutex<Vec<(u64, u64)>>,
    }

    impl SendProgress for Seen {
        fn on_progress(&self, done: u64, total: u64) {
            if let (true, Some((file, size))) = (done == total, &self.file) {
                assert_eq!(std::fs::metadata(file).map(|m| m.len()).ok(), Some(*size), "100% before the file was there");
            }
            self.calls.lock().unwrap().push((done, total));
        }
    }

    fn bytes(len: u32) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect()
    }

    async fn until(what: &str, mut ok: impl AsyncFnMut() -> bool) {
        let started = Instant::now();
        while !ok().await {
            assert!(started.elapsed() < Duration::from_secs(15), "{what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn tags(files: &Files) -> usize {
        let named = files.store().tags().list().await.unwrap().count().await;
        named + files.store().tags().list_temp_tags().await.unwrap().count().await
    }

    fn entries(dir: &Path) -> usize {
        et_proto::files::walk(dir).map(|f| f.len()).unwrap_or(0)
    }

    /// Two fetches of the same content: the end of one must not let garbage
    /// collection take what the other has so far.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_fetch_leaves_the_blobs_of_another() {
        let tmp = tempfile::tempdir().unwrap();
        let files = open(&tmp.path().join("store"), GC).await.unwrap();
        let (machine, conn, _ends) = Machine::start().await;
        let data = bytes(3_000_000);
        let hash = machine.offer(&[("clip.mov", &data)]).await;
        let total = data.len() as u64;
        machine.limit.store(1_000_000, Ordering::SeqCst);
        let first = tokio::spawn({
            let (files, conn, dir) = (files.clone(), conn.clone(), tmp.path().join("in/a"));
            async move { fetch_into(&files, &conn, hash, &dir, total, &Seen::default()).await }
        });
        until("the first fetch did not start", async || machine.stalled.load(Ordering::SeqCst)).await;
        machine.refuse.store(true, Ordering::SeqCst);
        let second = fetch_into(&files, &conn, hash, &tmp.path().join("in/b"), total, &Seen::default()).await;
        assert!(second.is_err(), "{second:?}");
        tokio::time::sleep(GC * 8).await;
        machine.refuse.store(false, Ordering::SeqCst);
        machine.limit.store(u64::MAX, Ordering::SeqCst);
        let path = first.await.unwrap().unwrap();
        assert!(std::fs::read(path).unwrap() == data);
    }

    /// The app drops the future: nothing keeps the blobs, now or after a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_fetch_leaves_no_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        let files = open(&store, GC).await.unwrap();
        let (machine, conn, _ends) = Machine::start().await;
        let data = bytes(3_000_000);
        let hash = machine.offer(&[("clip.mov", &data)]).await;
        machine.limit.store(1_000_000, Ordering::SeqCst);
        let fetch = tokio::spawn({
            let (files, conn, dir) = (files.clone(), conn.clone(), tmp.path().join("in/a"));
            async move { fetch_into(&files, &conn, hash, &dir, 3_000_000, &Seen::default()).await }
        });
        until("the fetch did not start", async || machine.stalled.load(Ordering::SeqCst)).await;
        assert_eq!(tags(&files).await, 1);
        fetch.abort();
        until("a cancelled fetch left its tag", async || tags(&files).await == 0).await;

        // Left by an app from before this check.
        files.store().tags().set("fetch/old", iroh_blobs::HashAndFormat::hash_seq(hash)).await.unwrap();
        files.store().shutdown().await.unwrap();
        drop(files);
        let files = open(&store, GC).await.unwrap();
        assert_eq!(tags(&files).await, 0, "an old tag was kept");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bad_collections_are_refused_and_nothing_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let files = open(&tmp.path().join("store"), GC).await.unwrap();
        let (machine, conn, _ends) = Machine::start().await;
        for (i, names) in [
            &["a", "a"][..],
            &["notes", "notes/a.txt"],
            &["x/notes/a.txt", "x/notes", "first.txt"],
            &["ok", "nul\0"],
            &["ok", "../out"],
            &["ok", "a//b"],
            &[],
        ]
        .into_iter()
        .enumerate()
        {
            let items: Vec<(&str, &[u8])> = names.iter().map(|n| (*n, b"x".as_slice())).collect();
            let hash = machine.offer(&items).await;
            let dir = tmp.path().join(format!("in/{i}"));
            let result = fetch_into(&files, &conn, hash, &dir, items.len() as u64, &Seen::default()).await;
            assert!(matches!(result, Err(LinkError::Protocol { .. })), "{names:?}: {result:?}");
            assert_eq!(entries(&tmp.path().join("in")), 0, "{names:?} wrote something");
        }
    }

    /// Garbage collection took the blobs, but the file is still there: only
    /// what is missing is fetched. 100% comes last, when the file is whole.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_is_there_is_not_fetched_again() {
        let tmp = tempfile::tempdir().unwrap();
        let files = open(&tmp.path().join("store"), GC).await.unwrap();
        let (machine, conn, _ends) = Machine::start().await;
        let (big, small) = (bytes(20_000_000), bytes(300_000));
        let hash = machine.offer(&[("d/big", &big), ("d/copy", &small), ("d/small", &small), ("d/empty", b"")]).await;
        let total = (big.len() + 2 * small.len()) as u64;
        let dir = tmp.path().join("in/a");
        let seen = Seen { file: Some((dir.join("d/small"), small.len() as u64)), ..Default::default() };
        let started = Instant::now();
        let top = fetch_into(&files, &conn, hash, &dir, total, &seen).await.unwrap();
        let most = started.elapsed().as_millis() as usize / 250 + 2;
        assert_eq!(top, dir.join("d").display().to_string());
        assert!(std::fs::read(dir.join("d/big")).unwrap() == big && std::fs::read(dir.join("d/empty")).unwrap().is_empty());
        let calls = std::mem::take(&mut *seen.calls.lock().unwrap());
        assert_eq!(calls.last(), Some(&(total, total)));
        assert_eq!(calls.iter().filter(|(done, _)| *done == total).count(), 1, "{calls:?}");
        assert!(calls.len() <= most, "{} calls, at most {most} expected", calls.len());

        for gone in [false, true] {
            until("the blobs were not collected", async || files.store().blobs().list().hashes().await.unwrap().len() <= 1).await;
            if gone {
                std::fs::remove_file(dir.join("d/small")).unwrap();
            }
            machine.sent.store(0, Ordering::SeqCst);
            fetch_into(&files, &conn, hash, &dir, total, &seen).await.unwrap();
            let sent = machine.sent.load(Ordering::SeqCst);
            assert!(sent < if gone { 500_000 } else { 100_000 }, "fetched {sent} bytes again");
            assert!(std::fs::read(dir.join("d/small")).unwrap() == small);
        }
    }
}
