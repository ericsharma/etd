//! Files that wait on this machine for one device (`etd send <path>
//! <device>`, et-ios docs/PLAN-files.md §4.6): a phone accepts no connections,
//! so it fetches them when its app opens.
//!
//! Each is a copy in the blob store (`Files::copy_in`), kept by a tag that
//! says all there is to know (`Waiting`). The device lists its own with
//! `Inbox`, fetches one with `Blobs`, and ends it with `Done`. What it never
//! fetches goes after `KEEP`. The device gets a push: `NotifyFile` to the
//! machine that sends them (events.rs).
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context};
use et_proto::files::Files;
use et_proto::network::{Kind, Network};
use et_proto::{InboxItem, Response};
use iroh::EndpointId;
use iroh_blobs::format::collection::Collection;
use iroh_blobs::{Hash, HashAndFormat};
use n0_future::StreamExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::{self, Paths};
use crate::files::{printable, FREE_MARGIN};
use crate::local::Connections;
use crate::retention::DAY;
use crate::server::State;
use crate::{events, network};

/// How long a file waits for its device, in seconds (PLAN-files D4).
pub const KEEP: u64 = 7 * DAY;

const PREFIX: &str = "inbox/";

/// Takes what waits for a device now, to tell the device.
pub(crate) type Tell = mpsc::UnboundedSender<(EndpointId, InboxItem)>;

/// The device that `etd send` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Device {
    id: EndpointId,
    pub(crate) name: String,
    /// The network's name for this machine.
    here: String,
}

/// The tag of a file that waits: `inbox/<device>/<sent>/<size>/<hash>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Waiting {
    device: EndpointId,
    /// Unix seconds.
    sent: u64,
    size: u64,
    hash: Hash,
}

impl Waiting {
    fn tag(&self) -> String {
        format!("{}{}/{}/{}", of(&self.device), self.sent, self.size, self.hash.to_hex())
    }

    fn parse(tag: &[u8]) -> Option<Self> {
        let mut parts = std::str::from_utf8(tag).ok()?.strip_prefix(PREFIX)?.split('/');
        let mut part = || parts.next();
        let waiting =
            Self { device: part()?.parse().ok()?, sent: part()?.parse().ok()?, size: part()?.parse().ok()?, hash: part()?.parse().ok()? };
        parts.next().is_none().then_some(waiting)
    }

    fn over(&self, now: u64) -> bool {
        now.saturating_sub(self.sent) >= KEEP
    }
}

/// What the tags of `device` start with.
fn of(device: &EndpointId) -> String {
    format!("{PREFIX}{device}/")
}

/// What waits here under `prefix`, newest first.
async fn waiting(files: &Files, prefix: &str) -> anyhow::Result<Vec<Waiting>> {
    let mut tags = files.store().tags().list_prefix(prefix).await?;
    let mut found = Vec::new();
    while let Some(tag) = tags.next().await {
        found.extend(Waiting::parse(tag?.name.as_ref()));
    }
    found.sort_by_key(|w| std::cmp::Reverse(w.sent));
    Ok(found)
}

/// The device called `name`, if it is one: exactly, by the start of its id
/// (as `etd revoke`), or in other capitals when only one is called so (`etd
/// send shot.png iphone`). A machine's name is its own. An error: a device
/// that may not fetch from this machine, or that this one may not send to.
pub(crate) fn device(paths: &Paths, me: EndpointId, name: &str) -> anyhow::Result<Option<Device>> {
    let signed = network::load(paths)?.context("no network yet")?;
    find(&signed.network, me, name)
}

fn find(network: &Network, me: EndpointId, name: &str) -> anyhow::Result<Option<Device>> {
    if network.machines().any(|m| m.name == name) {
        return Ok(None);
    }
    let devices = || network.members().filter(|m| m.kind == Kind::Device);
    let mut found: Vec<_> = network.find(name).into_iter().filter(|m| m.kind == Kind::Device).collect();
    if found.is_empty() {
        found = devices().filter(|m| m.name.to_lowercase() == name.to_lowercase()).collect();
    }
    let device = match &found[..] {
        [] => return Ok(None),
        [one] => one,
        more => bail!("{name} can be {}: write one name exactly", more.iter().map(|m| m.name).collect::<Vec<_>>().join(" or ")),
    };
    // plans/003: a managed member and the owner's do not mix.
    if !network.may_reach(&device.id, &me) || !network.may_reach(&me, &device.id) {
        bail!("{} takes no files from this machine: a managed member reaches only managed members", device.name);
    }
    let here = network.member(&me).map(|m| m.name.to_string()).unwrap_or_default();
    Ok(Some(Device { id: device.id, name: device.name.to_string(), here }))
}

/// Keeps a copy of each of `sent` (files or folders) for `device`, all or
/// none, and tells it. The answer has no paths: the device has none yet.
pub(crate) async fn put(connections: &Connections, paths: &Paths, device: &Device, sent: &[PathBuf]) -> anyhow::Result<Response> {
    let files = connections.files.get(paths).await?;
    let items = keep(&files, device, sent, config::now_secs()).await?;
    for item in items {
        info!("a file waits for {}: {} ({})", device.name, printable(&item.name), crate::text::size(item.size));
        if let Some(tell) = connections.waiting.get() {
            let _ = tell.send((device.id, item));
        }
    }
    Ok(Response::Delivered { paths: vec![], typed: false })
}

async fn keep(files: &Files, device: &Device, sent: &[PathBuf], now: u64) -> anyhow::Result<Vec<InboxItem>> {
    let mut copied = Vec::new();
    for path in sent {
        copied.push(files.copy_in(path, FREE_MARGIN).await?);
    }
    let tags = files.store().tags();
    let mut items = Vec::new();
    for (root, size) in &copied {
        let new = Waiting { device: device.id, sent: now, size: *size, hash: root.hash() };
        items.push(item(files, &new, &device.here).await?);
        tags.set(new.tag(), HashAndFormat::hash_seq(new.hash)).await?;
        // The same content again is one item, with the new time.
        for old in waiting(files, &of(&device.id)).await? {
            if old.hash == new.hash && old.sent < new.sent {
                tags.delete(old.tag()).await?;
            }
        }
    }
    Ok(items)
}

/// `waiting` as its device sees it. Its name is in the collection.
async fn item(files: &Files, waiting: &Waiting, here: &str) -> anyhow::Result<InboxItem> {
    let collection = Collection::load(waiting.hash, files.store().as_ref()).await?;
    let (first, _) = collection.iter().next().context("an empty collection")?;
    let (name, is_dir) = match first.split_once('/') {
        Some((folder, _)) => (folder, true),
        None => (first.as_str(), false),
    };
    let (hash, machine) = (*waiting.hash.as_bytes(), here.to_string());
    Ok(InboxItem { hash, machine, name: name.to_string(), size: waiting.size, is_dir, sent: waiting.sent })
}

/// `Inbox`: what waits here for `device`, newest first.
pub(crate) async fn list(state: &State, device: EndpointId, now: u64) -> anyhow::Result<Vec<InboxItem>> {
    let Some(files) = state.connections().files.there(state.paths()).await? else { return Ok(vec![]) };
    let here = crate::server::member_name(state, state.endpoint().id());
    let mut items = Vec::new();
    for waiting in waiting(&files, &of(&device)).await?.iter().filter(|w| !w.over(now)) {
        match item(&files, waiting, &here).await {
            Ok(item) => items.push(item),
            Err(e) => warn!("a file for {}: {e:#}", device.fmt_short()),
        }
    }
    Ok(items)
}

/// What `device` may fetch here besides the offered files.
pub(crate) async fn hashes(files: &Files, device: EndpointId, now: u64) -> anyhow::Result<HashSet<Hash>> {
    Ok(waiting(files, &of(&device)).await?.iter().filter(|w| !w.over(now)).map(|w| w.hash).collect())
}

/// `Done`: `device` has the file, or does not want it. Its blobs go with the
/// store's next garbage collection.
pub(crate) async fn done(state: &State, device: EndpointId, hash: Hash) -> anyhow::Result<()> {
    let Some(files) = state.connections().files.there(state.paths()).await? else { return Ok(()) };
    for w in waiting(&files, &of(&device)).await?.iter().filter(|w| w.hash == hash) {
        files.store().tags().delete(w.tag()).await?;
        info!("{} is done with a file ({})", crate::server::member_name(state, device), crate::text::size(w.size));
    }
    Ok(())
}

/// Removes what waited for `KEEP`, and what waits for a device that may not
/// fetch it any more (revoked, or managed): how many (retention.rs).
pub(crate) async fn clean(state: &State, now: u64) -> anyhow::Result<usize> {
    let Some(files) = state.connections().files.there(state.paths()).await? else { return Ok(0) };
    let Some(signed) = network::load(state.paths())? else { return Ok(0) };
    clean_in(&files, &signed.network, state.endpoint().id(), now).await
}

async fn clean_in(files: &Files, network: &Network, me: EndpointId, now: u64) -> anyhow::Result<usize> {
    let mut removed = 0;
    for w in waiting(files, PREFIX).await? {
        if w.over(now) || !network.may_reach(&w.device, &me) {
            files.store().tags().delete(w.tag()).await?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// From now on a device hears of what waits for it here (events.rs), one
/// after another: a command that hangs holds up only these.
pub fn tell(state: &Arc<State>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _ = state.connections().waiting.set(tx);
    let state = state.clone();
    tokio::spawn(async move {
        while let Some((to, item)) = rx.recv().await {
            events::file(&state, to, item).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use et_proto::files::GC_EVERY;
    use et_proto::network::State as Member;
    use iroh::SecretKey;

    use super::*;

    fn id(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    const ME: u8 = 1;
    const PHONE: u8 = 2;
    const TABLET: u8 = 3;

    fn network() -> Network {
        let key = SecretKey::from_bytes(&[9; 32]);
        let mut net = Network::new(&key, "home", id(ME), "gmktec");
        for (n, name, kind) in [
            (PHONE, "iPhone", Kind::Device),
            (TABLET, "iPad", Kind::Device),
            (4, "Eric’s Mac mini", Kind::Device),
            (5, "ipad", Kind::Device),
            (6, "trigkey", Kind::Machine),
        ] {
            net.set(id(n), Member::Member { name: name.into(), kind }, id(ME));
        }
        net
    }

    fn phone() -> Device {
        Device { id: id(PHONE), name: "iPhone".into(), here: "gmktec".into() }
    }

    #[test]
    fn a_tag_says_all_and_other_tags_are_none() {
        let w = Waiting { device: id(PHONE), sent: 1_800_000_000, size: 42, hash: Hash::new(b"x") };
        assert_eq!(Waiting::parse(w.tag().as_bytes()), Some(w));
        assert!(w.tag().starts_with(&of(&w.device)));
        for other in ["fetch/a", "inbox/x/1/2/y", &format!("{}/more", w.tag()), "inbox/"] {
            assert_eq!(Waiting::parse(other.as_bytes()), None, "{other}");
        }
        assert!(!w.over(w.sent + KEEP - 1) && w.over(w.sent + KEEP));
        assert!(!w.over(0), "the clock went back");
    }

    #[test]
    fn a_device_is_found_by_its_name() {
        let mut net = network();
        let name = |net: &Network, who: &str| find(net, id(ME), who).map(|d| d.map(|d| d.name));
        assert_eq!(name(&net, "iPhone").unwrap().as_deref(), Some("iPhone"));
        assert_eq!(name(&net, "iphone").unwrap().as_deref(), Some("iPhone"));
        assert_eq!(name(&net, &id(PHONE).to_string()[..10]).unwrap().as_deref(), Some("iPhone"));
        assert_eq!(name(&net, "iPad").unwrap().as_deref(), Some("iPad"), "exactly this one");
        let two = name(&net, "IPAD").unwrap_err().to_string();
        assert!(two.contains("iPad") && two.contains("ipad"), "{two}");
        assert_eq!(name(&net, "trigkey").unwrap(), None, "a machine");
        assert_eq!(name(&net, "laptop").unwrap(), None);
        // A relative's phone may not ask this machine for anything.
        net.manage(id(PHONE), id(ME)).unwrap();
        assert!(name(&net, "iPhone").unwrap_err().to_string().contains("managed"));
    }

    async fn names(files: &Files, device: u8) -> Vec<String> {
        let mut names = vec![];
        for w in waiting(files, &of(&id(device))).await.unwrap() {
            names.push(item(files, &w, "gmktec").await.unwrap().name);
        }
        names
    }

    /// Every byte that a file of `dir` has, as the device would read it.
    async fn read(files: &Files, hash: Hash) -> Vec<u8> {
        let collection = Collection::load(hash, files.store().as_ref()).await.unwrap();
        let (_, first) = collection.iter().next().unwrap();
        files.store().blobs().get_bytes(*first).await.unwrap().to_vec()
    }

    fn write(path: &Path, seed: u32) -> Vec<u8> {
        // Large enough that the store does not keep it in its database.
        let data: Vec<u8> = (0..300_000u32).map(|i| (i.wrapping_mul(seed) >> 24) as u8).collect();
        std::fs::write(path, &data).unwrap();
        data
    }

    /// What waits is a copy: the agent goes on to change or delete its file.
    /// Also when the store had only a reference to it, from `etd send` to a
    /// machine, and after etd starts again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_waits_as_it_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::open(&dir.path().join("blobs"), GC_EVERY).await.unwrap();
        let (shot, out) = (dir.path().join("shot.png"), dir.path().join("out"));
        let data = write(&shot, 2_654_435_761);
        std::fs::create_dir_all(out.join("logs")).unwrap();
        write(&out.join("logs/run.txt"), 40_503);
        let to_a_machine = files.import(std::slice::from_ref(&shot)).await.unwrap();

        let items = keep(&files, &phone(), &[shot.clone(), out.clone()], 100).await.unwrap();
        let seen: Vec<_> = items.iter().map(|i| (i.name.as_str(), i.is_dir, i.size, i.sent, i.machine.as_str())).collect();
        assert_eq!(seen, [("shot.png", false, 300_000, 100, "gmktec"), ("out", true, 300_000, 100, "gmktec")]);
        drop(to_a_machine);
        write(&shot, 7);
        std::fs::remove_dir_all(&out).unwrap();

        files.store().shutdown().await.unwrap();
        drop(files);
        let files = Files::open(&dir.path().join("blobs"), GC_EVERY).await.unwrap();
        assert!(read(&files, items[0].hash.into()).await == data, "it changed with the original");
        assert_eq!(read(&files, items[1].hash.into()).await.len(), 300_000);
        assert_eq!(names(&files, TABLET).await, [""; 0]);
    }

    /// Nothing of a send that fails waits, and the same content waits once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_send_is_whole_and_the_same_content_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::open(&dir.path().join("blobs"), GC_EVERY).await.unwrap();
        let shot = dir.path().join("shot.png");
        write(&shot, 3);
        assert!(keep(&files, &phone(), &[shot.clone(), dir.path().join("gone")], 100).await.is_err());
        assert_eq!(names(&files, PHONE).await, [""; 0]);
        for now in [100, 200] {
            keep(&files, &phone(), std::slice::from_ref(&shot), now).await.unwrap();
        }
        let there = waiting(&files, PREFIX).await.unwrap();
        assert_eq!(there.iter().map(|w| w.sent).collect::<Vec<_>>(), [200]);
    }

    /// After 7 days, or when its device is revoked, a file goes, and its
    /// bytes with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_never_fetched_goes() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::open(&dir.path().join("blobs"), Duration::from_millis(100)).await.unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        write(&old, 5);
        write(&new, 7);
        let start = 1_800_000_000;
        let gone = keep(&files, &phone(), &[old], start).await.unwrap()[0].hash;
        keep(&files, &phone(), std::slice::from_ref(&new), start + DAY).await.unwrap();
        keep(&files, &Device { id: id(TABLET), ..phone() }, &[new], start + DAY).await.unwrap();

        let mut net = network();
        assert_eq!(clean_in(&files, &net, id(ME), start + KEEP - 1).await.unwrap(), 0);
        assert_eq!(clean_in(&files, &net, id(ME), start + KEEP).await.unwrap(), 1);
        assert_eq!(names(&files, PHONE).await, ["new"]);
        net.set(id(PHONE), Member::Removed, id(ME));
        assert_eq!(clean_in(&files, &net, id(ME), start + KEEP).await.unwrap(), 1);
        assert_eq!((names(&files, PHONE).await, names(&files, TABLET).await), (vec![], vec!["new".to_string()]));
        // The collection runs by itself: look until it did.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while files.store().blobs().has(Hash::from_bytes(gone)).await.unwrap() {
            assert!(tokio::time::Instant::now() < deadline, "its bytes stay");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
