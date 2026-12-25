//! Where the app keeps the bytes of files that it sends and fetches: two blob
//! stores in one folder, opened at their first use.
use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use et_proto::files::{Files, GC_EVERY};
use tokio::sync::Mutex;

use crate::{fetch, LinkError};

/// The stores that are open, by folder. A store takes a lock on its files, so
/// two links in one app (after a new `Link::start`) share it; it stays open
/// as long as the app runs.
static OPEN: Mutex<BTreeMap<PathBuf, Arc<Files>>> = Mutex::const_new(BTreeMap::new());

#[derive(Debug, Default)]
pub struct Stores {
    /// `Link::set_store_dir`. None: `default_dir`.
    dir: std::sync::Mutex<Option<PathBuf>>,
}

impl Stores {
    pub fn set_dir(&self, dir: PathBuf) {
        *self.dir.lock().unwrap() = Some(dir);
    }

    fn dir(&self) -> anyhow::Result<PathBuf> {
        if let Some(dir) = self.dir.lock().unwrap().clone() {
            return Ok(dir);
        }
        let dir = default_dir();
        private_dir(&dir)?;
        Ok(dir)
    }

    /// For `send_files`: it holds only references to the files being sent.
    pub async fn sending(&self) -> Result<Arc<Files>, LinkError> {
        self.open("sending").await
    }

    /// For `fetch_file`, apart from the send store. That one holds references
    /// to files elsewhere; once such a file is moved or deleted (iOS deletes a
    /// picked photo's copy), its reference would stand in for the same bytes
    /// fetched back, and the copy out failed (`Error::Io`, or "local
    /// failure"). This store only ever holds bytes it owns.
    pub async fn fetched(&self) -> Result<Arc<Files>, LinkError> {
        self.open("fetched").await
    }

    async fn open(&self, name: &str) -> Result<Arc<Files>, LinkError> {
        let failed = |e: anyhow::Error| LinkError::Invalid { message: format!("file store: {e:#}") };
        let dir = self.dir().map_err(failed)?.join(name);
        let mut open = OPEN.lock().await;
        if let Some(files) = open.get(&dir) {
            return Ok(files.clone());
        }
        et_proto::private::make_dir(&dir).map_err(|e| failed(anyhow::anyhow!("create {}: {e}", dir.display())))?;
        let files = fetch::open(&dir, GC_EVERY).await.map_err(failed)?;
        open.insert(dir, files.clone());
        Ok(files)
    }
}

/// In the temporary folder, which on Linux all users share: a name with the
/// user's id. On iOS it is the app's own.
fn default_dir() -> PathBuf {
    std::env::temp_dir().join(format!("et-link-{}", uid()))
}

fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Makes `dir` for this user only. One that another user made, or a link that
/// leads elsewhere, is refused.
fn private_dir(dir: &Path) -> anyhow::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => anyhow::bail!("create {}: {e}", dir.display()),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid() || meta.permissions().mode() & 0o022 != 0 {
        anyhow::bail!("{} is not a folder that only this user can write to", dir.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_folder_is_this_users_only() {
        assert!(default_dir().ends_with(format!("et-link-{}", uid())));
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("et-link-1");
        private_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        private_dir(&dir).unwrap();

        // What another user can put there first in a shared /tmp.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(private_dir(&dir).is_err(), "others can write to it");
        let link = tmp.path().join("et-link-2");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        assert!(private_dir(&link).is_err(), "a link");
        let file = tmp.path().join("et-link-3");
        std::fs::write(&file, b"").unwrap();
        assert!(private_dir(&file).is_err(), "a file");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_links_share_an_open_store() {
        let tmp = tempfile::tempdir().unwrap();
        let (one, two) = (Stores::default(), Stores::default());
        one.set_dir(tmp.path().join("a"));
        two.set_dir(tmp.path().join("a"));
        let (a, b) = tokio::join!(one.sending(), two.sending());
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        let fetched = one.fetched().await.unwrap();
        assert_eq!(fetched.dir(), tmp.path().join("a/fetched"));
        // Also after a change; the first store stays open.
        two.set_dir(tmp.path().join("b"));
        assert_eq!(two.sending().await.unwrap().dir(), tmp.path().join("b/sending"));
        assert!(Arc::ptr_eq(&one.fetched().await.unwrap(), &fetched));
    }
}
