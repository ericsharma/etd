//! A delivery's pictures (Board #449, et-proto `evidence::Shot`). On the
//! agent's machine `etd task deliver --shot` reads each file, shrinks a large
//! one, and sends its bytes with the delivery; the Board's machine keeps them
//! in files of its own by hash, so the review has them after the checkout
//! slot is reused or while the agent's machine sleeps, and deletes them
//! `SHOTS_KEPT` after the task closed. The app fetches one with op `shot`.
//!
//! etd does not look into a picture: what is on the screen goes to the review.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use et_proto::board::{Ask, Board, Change, Op, Reply, Status};
use et_proto::evidence::{hash_ok, Shot, MAX_SHOTS, MAX_SHOT_BYTES, SHOTS_KEPT};
use sha2::{Digest, Sha256};
use tracing::warn;

use super::git::git;
use crate::config::Paths;

/// The largest file `--shot` reads.
const MAX_FILE: u64 = 50 * 1024 * 1024;
/// A longer side is shrunk, if a program here can.
const MAX_SIDE: u32 = 2400;
/// The sizes and JPEG qualities tried in turn.
const SHRINK: [(u32, u32); 3] = [(2000, 80), (1600, 70), (1200, 60)];
/// Programs that shrink a picture: macOS has sips; ImageMagick elsewhere.
pub(super) const TOOLS: [&str; 3] = ["sips", "magick", "convert"];
/// A file the Board has no task for yet (a delivery waiting for Confirm)
/// stays this long.
const UNCLAIMED: Duration = Duration::from_secs(24 * 3600);

/// The folder of the Board's pictures, beside its file.
fn folder(paths: &Paths) -> PathBuf {
    paths.board().with_file_name("board-shots")
}

fn file(paths: &Paths, hash: &str, extension: &str) -> PathBuf {
    folder(paths).join(format!("{hash}.{extension}"))
}

/// `png` or `jpeg`, by the first bytes.
fn kind(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpeg"),
        _ => None,
    }
}

/// Width and height in pixels, from a PNG's header or a JPEG's frame.
fn size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
    match kind(bytes)? {
        "png" => {
            let be32 = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
            (bytes.get(12..16)? == b"IHDR").then_some(())?;
            Some((be32(16)?, be32(20)?))
        }
        _ => {
            let mut at = 2;
            while *bytes.get(at)? == 0xff {
                let marker = *bytes.get(at + 1)?;
                match marker {
                    0xff => at += 1,
                    0x01 | 0xd0..=0xd9 => at += 2,
                    0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => return Some((be16(at + 7)?, be16(at + 5)?)),
                    _ => at += 2 + be16(at + 2)? as usize,
                }
            }
            None
        }
    }
}

/// `<file>[: <caption>]` in `dir`: the file, and what it shows.
fn spec(dir: &Path, word: &str) -> (PathBuf, String) {
    match word.split_once(": ") {
        Some((path, caption)) if !dir.join(word).exists() => (dir.join(path.trim()), caption.trim().to_string()),
        _ => (dir.join(word.trim()), String::new()),
    }
}

/// The commit of `dir` checked out when a file of time `at` was made: the
/// newest of `source`'s history older than it. One made after the commit
/// before `source` shows what `source` committed: an agent tries its change,
/// then commits it.
fn made_on(dir: &Path, source: &str, at: u64) -> String {
    let rev = if source.is_empty() { "HEAD" } else { source };
    let line = |args: &[&str]| git(dir, args).ok().flatten().unwrap_or_default();
    let older = line(&["log", "-1", "--format=%H", &format!("--before=@{at}"), rev]);
    match older.is_empty() || older != line(&["rev-parse", "-q", "--verify", &format!("{rev}^")]) {
        true => older,
        false => line(&["rev-parse", rev]),
    }
}

/// A program of `TOOLS` on PATH.
fn tool(names: &[&str]) -> Option<(String, PathBuf)> {
    let path = std::env::var_os("PATH")?;
    names
        .iter()
        .find_map(|name| std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file()).map(|p| (name.to_string(), p)))
}

/// `from` as a JPEG of at most `side` pixels on its longer side.
fn shrink(tool: &(String, PathBuf), from: &Path, longer: u32, (side, quality): (u32, u32)) -> anyhow::Result<Vec<u8>> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out = std::env::temp_dir().join(format!("etd-shot-{}-{n}.jpg", std::process::id()));
    let mut command = std::process::Command::new(&tool.1);
    if tool.0 == "sips" {
        command.args(["-s", "format", "jpeg", "-s", "formatOptions", &quality.to_string()]);
        if longer > side {
            command.args(["-Z", &side.to_string()]);
        }
        command.arg(from).arg("--out").arg(&out);
    } else {
        command.arg(from).args(["-resize", &format!("{side}x{side}>"), "-quality", &quality.to_string()]).arg(&out);
    }
    let ran = command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped()).output();
    let read = ran.context("could not run it").and_then(|ran| match ran.status.success() {
        true => std::fs::read(&out).context("it wrote nothing"),
        false => bail!("{}", String::from_utf8_lossy(&ran.stderr).trim()),
    });
    let _ = std::fs::remove_file(&out);
    read.with_context(|| format!("{} {}", tool.0, from.display()))
}

/// `--shot <word>` in `dir`, whose delivered commit is `source` (empty:
/// HEAD): the picture with its bytes, shrunk to the Board's limits with one
/// of `tools` when it is larger.
pub(super) fn picture(dir: &Path, word: &str, source: &str, tools: &[&str]) -> anyhow::Result<Shot> {
    let (path, caption) = spec(dir, word);
    let shown = path.display();
    let meta = std::fs::metadata(&path).with_context(|| format!("--shot {shown}: no such file"))?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        bail!("--shot {shown}: not a picture file of at most {} MB", MAX_FILE / (1024 * 1024));
    }
    let mut bytes = std::fs::read(&path).with_context(|| format!("--shot {shown}"))?;
    let Some(mut kind) = kind(&bytes) else { bail!("--shot {shown}: not a PNG or a JPEG") };
    let mut pixels = size(&bytes).unwrap_or_default();
    let longer = pixels.0.max(pixels.1);
    if bytes.len() as u64 > MAX_SHOT_BYTES || longer > MAX_SIDE {
        match tool(tools) {
            Some(tool) => {
                for step in SHRINK {
                    bytes = shrink(&tool, &path, longer, step)?;
                    if bytes.len() as u64 <= MAX_SHOT_BYTES {
                        break;
                    }
                }
                kind = self::kind(&bytes).context("the shrunk picture is not a JPEG")?;
                pixels = size(&bytes).unwrap_or_default();
            }
            None if bytes.len() as u64 <= MAX_SHOT_BYTES => {}
            None => bail!(
                "--shot {shown}: {} KB, and the Board keeps at most {} KB: shrink it first (etd uses sips or ImageMagick, and neither is here)",
                bytes.len() / 1024,
                MAX_SHOT_BYTES / 1024
            ),
        }
        if bytes.len() as u64 > MAX_SHOT_BYTES {
            bail!("--shot {shown}: {} KB even shrunk; the Board keeps at most {} KB", bytes.len() / 1024, MAX_SHOT_BYTES / 1024);
        }
    }
    let at = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    Ok(Shot {
        name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        caption,
        commit: made_on(dir, source, at),
        at,
        kind: kind.into(),
        hash: data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)),
        bytes: bytes.len() as u64,
        width: pixels.0,
        height: pixels.1,
        data: data_encoding::BASE64.encode(&bytes),
    })
}

/// The pictures of `--shot`, in order: at most `MAX_SHOTS`.
pub(super) fn pictures(dir: &Path, words: &[String], source: &str) -> anyhow::Result<Vec<Shot>> {
    if words.len() > MAX_SHOTS {
        bail!("--shot: at most {MAX_SHOTS} pictures");
    }
    words.iter().map(|w| picture(dir, w, source, &TOOLS)).collect()
}

/// The pictures of a delivery that `ask` brings: each one's bytes into the
/// Board's folder, out of the request. One without bytes must be there
/// already (a Confirm of the owner's own delivery).
pub(super) fn keep(paths: &Paths, ask: &mut Ask) -> anyhow::Result<()> {
    let Op::Change { change: Change::Deliver { delivery: Some(d), .. } | Change::Done { delivery: Some(d), .. }, .. } = &mut ask.op else {
        return Ok(());
    };
    for shot in &mut d.shots {
        if !hash_ok(&shot.hash) {
            bail!("{}: not a picture's hash", shot.name);
        }
        let to = file(paths, &shot.hash, shot.extension());
        if shot.data.is_empty() {
            if !to.is_file() {
                bail!("{}: the picture did not come with the delivery", shot.name);
            }
            continue;
        }
        let bytes = data_encoding::BASE64.decode(shot.data.as_bytes()).with_context(|| format!("{}: not base64", shot.name))?;
        if bytes.len() as u64 > MAX_SHOT_BYTES || bytes.len() as u64 != shot.bytes {
            bail!("{}: {} bytes, not the {} it says (at most {MAX_SHOT_BYTES})", shot.name, bytes.len(), shot.bytes);
        }
        if data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)) != shot.hash {
            bail!("{}: the bytes are not those of its hash", shot.name);
        }
        if kind(&bytes) != Some(shot.kind.as_str()) {
            bail!("{}: not a {}", shot.name, shot.kind);
        }
        std::fs::create_dir_all(folder(paths))?;
        let part = to.with_extension("part");
        std::fs::write(&part, &bytes).and_then(|()| std::fs::rename(&part, &to)).with_context(|| format!("save {}", to.display()))?;
        shot.data.clear();
    }
    Ok(())
}

/// `Action::Shot`: the picture's bytes from the Board's folder.
pub(super) fn read(paths: &Paths, hash: &str, kind: &str) -> Reply {
    let extension = if kind == "jpeg" { "jpg" } else { "png" };
    match std::fs::read(file(paths, hash, extension)) {
        Ok(bytes) => Reply::Shot { kind: kind.into(), data: data_encoding::BASE64.encode(&bytes) },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Reply::Error { error: "the Board does not have this picture any more".into() }
        }
        Err(e) => Reply::Error { error: format!("the picture could not be read: {e}") },
    }
}

/// Deletes each picture that no delivery needs: of a task closed more than
/// `SHOTS_KEPT` ago, replaced by a newer delivery, or never claimed.
pub(super) fn sweep(paths: &Paths, board: &Board, now: u64) {
    let Ok(entries) = std::fs::read_dir(folder(paths)) else { return };
    let kept: BTreeSet<&str> = board
        .tasks
        .iter()
        .filter(|t| match t.status {
            Status::Done { at } | Status::Dropped { at } => now.saturating_sub(at) <= SHOTS_KEPT,
            _ => true,
        })
        .flat_map(|t| t.delivery.iter().flat_map(|d| &d.shots))
        .map(|s| s.hash.as_str())
        .collect();
    let fresh = |path: &Path| {
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        SystemTime::now().duration_since(modified).unwrap_or_default() < UNCLAIMED
    };
    for path in entries.flatten().map(|e| e.path()) {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if !kept.contains(stem) && !fresh(&path) {
            if let Err(e) = std::fs::remove_file(&path) {
                warn!("board: {}: {e}", path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use et_proto::board::{Caller, Task};
    use et_proto::evidence::Delivery;

    use super::*;

    fn crc(bytes: &[u8]) -> u32 {
        let mut c = !0u32;
        for b in bytes {
            c ^= *b as u32;
            for _ in 0..8 {
                c = if c & 1 == 1 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(data);
        out.extend(crc(&[kind, data].concat()).to_be_bytes());
    }

    /// A PNG's signature and header for `width` × `height`.
    fn header(width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let ihdr = [width.to_be_bytes(), height.to_be_bytes()].concat();
        chunk(&mut out, b"IHDR", &[ihdr.as_slice(), &[8, 2, 0, 0, 0]].concat());
        out
    }

    /// A PNG's header and `filler` bytes of text, as large as needed: no
    /// picture a viewer opens, but its kind and size are a PNG's.
    fn png(width: u32, height: u32, filler: usize) -> Vec<u8> {
        let mut out = header(width, height);
        chunk(&mut out, b"tEXt", &(0..filler).map(|i| (i * 7919 % 251) as u8).collect::<Vec<_>>());
        chunk(&mut out, b"IEND", &[]);
        out
    }

    /// A PNG with pixels that sips and ImageMagick read: its image data in
    /// stored (uncompressed) deflate blocks.
    fn real_png(width: u32, height: u32) -> Vec<u8> {
        let mut raw = vec![];
        for y in 0..height as usize {
            raw.push(0);
            raw.extend((0..width as usize * 3).map(|x| ((x * 31 + y * 17) % 256) as u8));
        }
        let mut z = vec![0x78, 0x01];
        let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
        for (i, block) in blocks.iter().enumerate() {
            z.push((i + 1 == blocks.len()) as u8);
            z.extend((block.len() as u16).to_le_bytes());
            z.extend((!(block.len() as u16)).to_le_bytes());
            z.extend(*block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for byte in &raw {
            a = (a + *byte as u32) % 65521;
            b = (b + a) % 65521;
        }
        z.extend(((b << 16) | a).to_be_bytes());
        let mut out = header(width, height);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    /// A commit of `dir` made at `at`; its hash.
    fn commit(dir: &Path, at: u64) -> String {
        let at = format!("@{at}");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "c"])
            .env("GIT_COMMITTER_DATE", &at)
            .env("GIT_AUTHOR_DATE", &at)
            .status()
            .unwrap();
        assert!(status.success());
        git(dir, &["rev-parse", "HEAD"]).unwrap().unwrap()
    }

    /// A repository with one commit, a minute ago.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(dir.path()).args(["init", "-q"]).status().unwrap().success());
        commit(dir.path(), now() - 60);
        dir
    }

    fn touch(path: &Path, at: u64) {
        let at = UNIX_EPOCH + Duration::from_secs(at);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(at).unwrap();
    }

    #[test]
    fn a_picture_says_its_size_kind_hash_and_the_commit_it_was_made_on() {
        let dir = repo();
        std::fs::write(dir.path().join("after.png"), png(1206, 2622, 1000)).unwrap();
        let shot = picture(dir.path(), "after.png: iPhone 17 Pro, dark", "", &[]).unwrap();
        assert_eq!((shot.name.as_str(), shot.caption.as_str(), shot.kind.as_str()), ("after.png", "iPhone 17 Pro, dark", "png"));
        assert_eq!((shot.width, shot.height), (1206, 2622));
        let head = git(dir.path(), &["rev-parse", "HEAD"]).unwrap().unwrap();
        assert_eq!(shot.commit, head);
        assert!(hash_ok(&shot.hash) && shot.bytes > 1000);
        assert_eq!(data_encoding::BASE64.decode(shot.data.as_bytes()).unwrap().len() as u64, shot.bytes);
        // A file whose name has ": " is that file.
        std::fs::write(dir.path().join("a: b.png"), png(10, 10, 0)).unwrap();
        assert_eq!(picture(dir.path(), "a: b.png", "", &[]).unwrap().caption, "");
    }

    #[test]
    fn a_picture_names_the_commit_it_was_made_on_by_its_time() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").arg("-C").arg(dir.path()).args(["init", "-q"]).status().unwrap().success());
        let t = now() - 1000;
        let first = commit(dir.path(), t);
        let second = commit(dir.path(), t + 200);
        let third = commit(dir.path(), t + 400);
        let path = dir.path().join("shot.png");
        std::fs::write(&path, png(10, 10, 0)).unwrap();
        let made = |at: u64, source: &str| {
            touch(&path, at);
            picture(dir.path(), "shot.png", source, &[]).unwrap().commit
        };
        // After the last commit, or tried before it was committed: that one.
        assert_eq!(made(t + 500, ""), third);
        assert_eq!(made(t + 300, ""), third);
        // Before the commit before it: the commit it was made on.
        assert_eq!(made(t + 100, ""), first);
        // Of the commit delivered, not of a later HEAD.
        assert_eq!(made(t + 100, &second), second);
        // Older than every commit: not known.
        assert_eq!(made(t - 100, ""), "");
    }

    #[test]
    fn what_is_no_picture_or_too_large_without_a_program_is_refused() {
        let dir = repo();
        std::fs::write(dir.path().join("notes.txt"), "hello").unwrap();
        let err = picture(dir.path(), "notes.txt", "", &[]).unwrap_err().to_string();
        assert!(err.contains("not a PNG or a JPEG"), "{err}");
        assert!(picture(dir.path(), "gone.png", "", &[]).unwrap_err().to_string().contains("no such file"));
        std::fs::write(dir.path().join("big.png"), png(4000, 3000, MAX_SHOT_BYTES as usize + 10)).unwrap();
        let err = picture(dir.path(), "big.png", "", &[]).unwrap_err().to_string();
        assert!(err.contains("shrink it first"), "{err}");
        // Large in pixels but small in bytes: kept as it is.
        std::fs::write(dir.path().join("wide.png"), png(5000, 2000, 10)).unwrap();
        assert_eq!(picture(dir.path(), "wide.png", "", &[]).unwrap().width, 5000);
        let seven: Vec<String> = (0..MAX_SHOTS + 1).map(|_| "wide.png".to_string()).collect();
        assert!(pictures(dir.path(), &seven, "").unwrap_err().to_string().contains("at most"));
    }

    #[test]
    fn a_jpeg_frame_gives_its_size() {
        // SOI, an APP0 of 4 bytes, SOF0 with height 300 and width 200.
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x01, 0x2c, 0x00, 0xc8, 0x03];
        assert_eq!(kind(&jpeg), Some("jpeg"));
        assert_eq!(size(&jpeg), Some((200, 300)));
    }

    /// On a Mac: sips makes a large picture a JPEG within the limit.
    #[test]
    fn a_large_picture_is_shrunk_where_a_program_can() {
        let Some(found) = tool(&TOOLS) else { return };
        let dir = repo();
        let raw = dir.path().join("raw.png");
        std::fs::write(&raw, real_png(2800, 1400)).unwrap();
        let shot = picture(dir.path(), "raw.png: Mac, light", "", &TOOLS).unwrap_or_else(|e| panic!("{}: {e:#}", found.0));
        assert_eq!(shot.kind, "jpeg");
        assert!(shot.bytes <= MAX_SHOT_BYTES, "{}", shot.bytes);
        assert!(shot.width.max(shot.height) <= 2000, "{}x{}", shot.width, shot.height);
    }

    fn delivering(shots: Vec<Shot>) -> Ask {
        let delivery = Delivery { shots, ..Default::default() };
        Ask {
            by: Caller::Agent { session: "a".into(), claude_session: String::new(), project: String::new(), cwd: String::new() },
            op: Op::Change { id: 1, change: Change::Deliver { note: "x".into(), tip: String::new(), delivery: Some(Box::new(delivery)) } },
        }
    }

    #[test]
    fn the_boards_machine_keeps_the_bytes_in_a_file_and_not_in_the_request() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path().to_path_buf());
        let dir = repo();
        std::fs::write(dir.path().join("after.png"), png(100, 200, 50)).unwrap();
        let shot = picture(dir.path(), "after.png", "", &[]).unwrap();
        let mut ask = delivering(vec![shot.clone()]);
        keep(&paths, &mut ask).unwrap();
        let Op::Change { change: Change::Deliver { delivery: Some(d), .. }, .. } = &ask.op else { panic!() };
        assert!(d.shots[0].data.is_empty());
        let Reply::Shot { kind, data } = read(&paths, &shot.hash, "png") else { panic!() };
        assert_eq!((kind.as_str(), data), ("png", shot.data.clone()));
        // Without bytes: only one that is there already.
        keep(&paths, &mut delivering(vec![shot.kept()])).unwrap();
        let other = Shot { hash: "a".repeat(64), ..shot.kept() };
        assert!(keep(&paths, &mut delivering(vec![other])).unwrap_err().to_string().contains("did not come"));
        // Bytes that are not those of the hash.
        let forged = Shot { hash: "b".repeat(64), ..shot.clone() };
        assert!(keep(&paths, &mut delivering(vec![forged])).unwrap_err().to_string().contains("not those of its hash"));
        assert!(keep(&paths, &mut delivering(vec![Shot { hash: "../x".into(), ..shot }])).is_err());
    }

    #[test]
    fn pictures_go_some_days_after_their_task_closed_or_when_no_delivery_has_them() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::at(home.path().to_path_buf());
        let dir = repo();
        let mut shots = vec![];
        for (n, name) in ["open.png", "closed.png", "old.png", "replaced.png"].iter().enumerate() {
            std::fs::write(dir.path().join(name), png(10, 10 + n as u32, n)).unwrap();
            let shot = picture(dir.path(), name, "", &[]).unwrap();
            keep(&paths, &mut delivering(vec![shot.clone()])).unwrap();
            shots.push(shot.kept());
        }
        let now = 100 * 86400;
        let task = |id: u32, status: Status, shot: &Shot| {
            let open = serde_json::json!({"id": id, "title": "t", "for": "anyone", "status": {"state": "open"}, "by": "you", "created": 1, "updated": 1});
            let task: Task = serde_json::from_value(open).unwrap();
            Task { status, delivery: Some(Delivery { shots: vec![shot.clone()], ..Default::default() }), ..task }
        };
        let mut board = Board::default();
        board.tasks.push(task(1, Status::Open, &shots[0]));
        board.tasks.push(task(2, Status::Done { at: now - 86400 }, &shots[1]));
        board.tasks.push(task(3, Status::Done { at: now - SHOTS_KEPT - 1 }, &shots[2]));
        // Every file is older than a day.
        let old = SystemTime::now() - UNCLAIMED - Duration::from_secs(60);
        for entry in std::fs::read_dir(folder(&paths)).unwrap() {
            std::fs::File::options().write(true).open(entry.unwrap().path()).unwrap().set_modified(old).unwrap();
        }
        sweep(&paths, &board, now);
        let left = |shot: &Shot| file(&paths, &shot.hash, "png").is_file();
        assert_eq!(shots.iter().map(left).collect::<Vec<_>>(), [true, true, false, false]);
    }
}
