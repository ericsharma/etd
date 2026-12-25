//! Files and folders that only their owner reads: keys, the network
//! document, the Board, transcripts and what is made from them.
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Makes `dir` and the folders above it that are missing, mode 0700. One that
/// exists keeps its mode.
pub fn make_dir(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Writes `path`, mode 0600, through a temporary file beside it that is
/// renamed over it: a reader never sees half a file, and after a power loss
/// the file is the old one or the new one. The temporary name is this
/// write's own, so two writers (the daemon and a CLI run) never share one.
pub fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_with(path, bytes, true)
}

/// [`write`] for a file that is written every few seconds and worth nothing
/// after a restart: it does not wait for the disk.
pub fn write_unsynced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_with(path, bytes, false)
}

fn write_with(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        make_dir(dir)?;
    }
    let tmp = path.with_extension(format!("{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    // One left by an earlier process with this number.
    let _ = fs::remove_file(&tmp);
    let written = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
        if sync {
            file.sync_all()?;
        }
        fs::rename(&tmp, path)
    })();
    match &written {
        Err(_) => drop(fs::remove_file(&tmp)),
        // The new name too, else a power loss brings the old file back. The
        // file is the new one by now, so a failure here is not the write's.
        Ok(()) if sync => {
            if let Some(dir) = path.parent() {
                let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
            }
        }
        Ok(()) => {}
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn writes_are_private_and_never_share_a_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a/b.json");
        std::thread::scope(|s| {
            for n in 0..8u8 {
                let file = &file;
                s.spawn(move || (0..20).for_each(|_| write(file, &[n; 4096]).unwrap()));
            }
        });
        let bytes = fs::read(&file).unwrap();
        assert!(bytes.len() == 4096 && bytes.iter().all(|b| *b == bytes[0]), "one whole write");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(file.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "no temporary file stays");
    }
}
