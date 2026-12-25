//! `RemoteHost::send_files` against an in-process etd: a folder and a file
//! land in the machine's `~/etd-downloads/`; a send cancelled half way
//! succeeds when sent again; a missing file is `Invalid`.
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use et_link::{Link, LinkError, SendProgress};
use et_proto::ALPN;
use etd::config::Paths;
use etd::{pair, server};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, SecretKey};

#[path = "../../etd/tests/support/wait.rs"]
mod wait;
use wait::until;

#[derive(Default)]
struct Seen {
    done: AtomicU64,
    total: AtomicU64,
}

impl SendProgress for Seen {
    fn on_progress(&self, done: u64, total: u64) {
        self.done.store(done, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn send_files_to_a_machine() {
    let home = tempfile::tempdir().unwrap();
    let state_dir = tempfile::tempdir().unwrap();
    let env = [("HOME".to_string(), home.path().display().to_string())].into_iter().collect();
    let paths = Paths::at(state_dir.path().into());
    let book = MemoryLookup::new();
    let endpoint = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&endpoint));
    etd::network::ensure(&paths, endpoint.id(), "hub").unwrap();
    let _router = server::serve(endpoint.clone(), server::State::new(paths.clone(), env));
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    let addr = EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    let url = pair::create(&paths, addr, "hub".into(), et_proto::network::Kind::Device).unwrap().to_url().unwrap();

    let phone = Endpoint::builder(presets::Minimal).secret_key(SecretKey::generate()).bind().await.unwrap();
    let link = Link::from_endpoint(phone);
    let stores = tempfile::tempdir().unwrap();
    link.set_store_dir(stores.path().display().to_string());
    let paired = link.pair(url, "test phone".into()).await.unwrap();
    let host = link.connect(paired.endpoint_id, None).await.unwrap();

    let src = tempfile::tempdir().unwrap();
    let shots = src.path().join("shots");
    std::fs::create_dir_all(&shots).unwrap();
    std::fs::write(shots.join("a.png"), b"png").unwrap();
    let big: Vec<u8> = (0..120_000_000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let video = src.path().join("clip.mov");
    std::fs::write(&video, &big).unwrap();
    let sent = vec![shots.display().to_string(), video.display().to_string()];
    let d = home.path().join("etd-downloads");

    // Cancel half way (the app drops the task), then send again.
    let seen = Arc::new(Seen::default());
    let mut first = Box::pin(host.send_files(sent.clone(), None, seen.clone()));
    loop {
        tokio::select! {
            result = &mut first => panic!("finished before the cancel: {result:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {
                if seen.done.load(Ordering::Relaxed) > 40_000_000 { break; }
            }
        }
    }
    drop(first);

    let seen = Arc::new(Seen::default());
    let delivered = host.send_files(sent, None, seen.clone()).await.unwrap();
    assert_eq!(delivered.paths, [d.join("clip.mov").display().to_string(), d.join("shots").display().to_string()]);
    assert!(!delivered.typed);
    assert_eq!(seen.done.load(Ordering::Relaxed), seen.total.load(Ordering::Relaxed));
    assert_eq!(std::fs::read(d.join("clip.mov")).unwrap(), big);
    assert_eq!(std::fs::read(d.join("shots/a.png")).unwrap(), b"png");
    // etd noticed the cancel before it wrote: nothing is there twice.
    let mut there: Vec<_> = std::fs::read_dir(&d).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    there.retain(|name| !name.starts_with('.'));
    there.sort();
    assert_eq!(there, ["clip.mov", "shots"], "a cancelled send wrote files");

    let missing = host.send_files(vec!["/no/such/file".into()], None, Arc::new(Seen::default())).await;
    assert!(matches!(missing, Err(LinkError::Invalid { .. })), "{missing:?}");

    // The Shared Files screen: list, preview, send on, delete.
    let list = host.shared_files().await.unwrap();
    let names: Vec<(&str, &str, bool)> = list.iter().map(|f| (f.name.as_str(), f.from.as_str(), f.is_dir)).collect();
    assert!(names.contains(&("clip.mov", "test phone", false)) && names.contains(&("shots", "test phone", true)), "{names:?}");
    let clip = list.iter().find(|f| f.name == "clip.mov").unwrap();
    assert_eq!((clip.machine.as_str(), clip.size), ("hub", big.len() as u64));

    let cache = tempfile::tempdir().unwrap();
    let seen = Arc::new(Seen::default());
    let local = host.fetch_file(clip.path.clone(), cache.path().display().to_string(), seen.clone()).await.unwrap();
    assert_eq!(std::fs::read(&local).unwrap(), big);
    assert_eq!(seen.done.load(Ordering::Relaxed), big.len() as u64);

    // The same file twice at once, into one directory: both get all of it.
    let twice = tempfile::tempdir().unwrap();
    let fetch = || host.fetch_file(clip.path.clone(), twice.path().display().to_string(), Arc::new(Seen::default()));
    let (one, two) = tokio::join!(fetch(), fetch());
    let (one, two) = (one.unwrap(), two.unwrap());
    assert_eq!(one, two);
    assert!(std::fs::read(&one).unwrap() == big);
    assert_eq!(files_under(twice.path()), [(one.into(), big.len() as u64)], "a temporary file was left");

    // Stopped while it is written out (iOS ends the app, a full disk): the
    // next fetch must not take the cut-off file for the whole one. Where the
    // disk clones files (APFS, btrfs) the write cannot be caught half way.
    let cut = tempfile::tempdir().unwrap();
    let cut_dir = cut.path().display().to_string();
    let mut first = Box::pin(host.fetch_file(clip.path.clone(), cut_dir.clone(), Arc::new(Seen::default())));
    loop {
        tokio::select! {
            result = &mut first => { result.unwrap(); break; }
            _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {
                if files_under(cut.path()).iter().any(|(_, len)| *len > 0) { break; }
            }
        }
    }
    drop(first);
    let local = host.fetch_file(clip.path.clone(), cut_dir.clone(), Arc::new(Seen::default())).await.unwrap();
    assert!(std::fs::read(&local).unwrap() == big, "a cut-off file came back as the whole one");
    // One left cut off by an app from before this check, and a hidden file
    // left by an app that was ended.
    std::fs::OpenOptions::new().write(true).open(&local).unwrap().set_len(1_000_000).unwrap();
    let left = std::path::Path::new(&local).with_file_name(".0-0.et-part");
    std::fs::write(&left, b"left").unwrap();
    std::fs::write(cut.path().join(".et-parts/.0-1.et-part"), b"left").unwrap();
    let local = host.fetch_file(clip.path.clone(), cut_dir, Arc::new(Seen::default())).await.unwrap();
    assert!(std::fs::read(&local).unwrap() == big, "a cut-off file was not replaced");
    // The cancelled one can still write for a moment.
    let whole = [(local.into(), big.len() as u64)];
    until("no temporary file is left", async || files_under(cut.path()) == whole).await;
    assert!(stores.path().join("sending").is_dir() && stores.path().join("fetched").is_dir(), "the app chose the folder");

    let shots = list.iter().find(|f| f.name == "shots").unwrap();
    let local = host.fetch_file(shots.path.clone(), cache.path().display().to_string(), Arc::new(Seen::default())).await.unwrap();
    assert_eq!(std::fs::read(std::path::Path::new(&local).join("a.png")).unwrap(), b"png");
    let outside = host
        .fetch_file(home.path().join(".bashrc").display().to_string(), cache.path().display().to_string(), Arc::new(Seen::default()))
        .await;
    assert!(matches!(outside, Err(LinkError::Remote { .. })), "{outside:?}");

    // A file whose original is gone fetches back. Sending keeps only a
    // reference to it in the app's store; that reference must not stand in
    // for the bytes (Error::Io on the copy out, 2026-12-17). Big enough to be
    // stored by reference, not inline.
    let gone = tempfile::tempdir().unwrap();
    let note: Vec<u8> = (0..2_000_000u32).map(|i| (i.wrapping_mul(40_503) >> 7) as u8).collect();
    std::fs::write(gone.path().join("note.bin"), &note).unwrap();
    let delivered =
        host.send_files(vec![gone.path().join("note.bin").display().to_string()], None, Arc::new(Seen::default())).await.unwrap();
    drop(gone);
    let local = host.fetch_file(delivered.paths[0].clone(), cache.path().display().to_string(), Arc::new(Seen::default())).await.unwrap();
    assert_eq!(std::fs::read(&local).unwrap(), note);

    // Send on to a second machine: machine to machine, nothing through here.
    let other_home = tempfile::tempdir().unwrap();
    let other_state = tempfile::tempdir().unwrap();
    let other_paths = Paths::at(other_state.path().into());
    let other = Endpoint::builder(presets::Minimal).alpns(vec![ALPN.to_vec()]).address_lookup(book.clone()).bind().await.unwrap();
    book.add_endpoint_info(local_addr(&other));
    let other_env = [("HOME".to_string(), other_home.path().display().to_string())].into_iter().collect();
    etd::network::ensure(&other_paths, other.id(), "box").unwrap();
    let _other_router = server::serve(other.clone(), server::State::new(other_paths.clone(), other_env));
    let invite = pair::invite_url(&paths, &local_addr(&endpoint), "hub", et_proto::network::Kind::Machine).unwrap();
    etd::network::join(&other, &other_paths, &invite, "box").await.unwrap();
    let sent_on = host.share_file(clip.path.clone(), "box".into(), None, Arc::new(Seen::default())).await.unwrap();
    assert_eq!(sent_on.paths, [other_home.path().join("etd-downloads/clip.mov").display().to_string()]);
    assert_eq!(std::fs::read(other_home.path().join("etd-downloads/clip.mov")).unwrap(), big);
    let no_session = host.share_file(clip.path.clone(), "hub".into(), None, Arc::new(Seen::default())).await;
    assert!(matches!(no_session, Err(LinkError::Remote { .. })), "{no_session:?}");

    host.unshare_file(shots.path.clone()).await.unwrap();
    assert!(!d.join("shots").exists());
    assert!(host.shared_files().await.unwrap().iter().all(|f| f.name != "shots"));
}

/// Every file under `dir`, with its length.
fn files_under(dir: &std::path::Path) -> Vec<(std::path::PathBuf, u64)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.metadata() {
            Ok(m) if m.is_dir() => found.extend(files_under(&entry.path())),
            Ok(m) => found.push((entry.path(), m.len())),
            Err(_) => {}
        }
    }
    found
}

fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    let port = endpoint.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
    EndpointAddr::new(endpoint.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}
