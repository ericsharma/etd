//! What the runs made (reports, findings): one JSON file each,
//! `<folder>/<id>.json`, where the id is the time it was made.
use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{bail, Context};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::config;

/// Reports, and runs, that an archive keeps: about three months of nights.
pub(crate) const KEPT: usize = 90;

pub(crate) struct Results {
    pub dir: PathBuf,
    /// What one is called: "report".
    pub what: &'static str,
}

/// Digits only: an id is also a file name.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit())
}

impl Results {
    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// The newest one first.
    pub fn ids(&self) -> anyhow::Result<Vec<u64>> {
        let mut ids: Vec<u64> = match std::fs::read_dir(&self.dir) {
            Ok(files) => files.filter_map(|f| f.ok()?.file_name().to_str()?.strip_suffix(".json")?.parse().ok()).collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("read the {}s", self.what)),
        };
        ids.sort_unstable_by(|a, b| b.cmp(a));
        Ok(ids)
    }

    pub fn latest<T: DeserializeOwned>(&self) -> anyhow::Result<Option<T>> {
        match self.ids()?.first() {
            Some(id) => config::read_json(&self.path(&id.to_string())),
            None => Ok(None),
        }
    }

    pub fn load<T: DeserializeOwned>(&self, id: &str) -> anyhow::Result<T> {
        let none = || format!("no {} {id}", self.what);
        if !valid_id(id) {
            bail!(none());
        }
        config::read_json(&self.path(id))?.with_context(none)
    }

    pub fn save(&self, id: &str, made: &impl Serialize) -> anyhow::Result<()> {
        config::write_json(&self.path(id), made)
    }

    /// Removes all but the newest `keep` and those in `used`: how many.
    pub fn prune(&self, keep: usize, used: &BTreeSet<u64>) -> anyhow::Result<usize> {
        let mut removed = 0;
        for id in self.ids()?.into_iter().skip(keep).filter(|id| !used.contains(id)) {
            std::fs::remove_file(self.path(&id.to_string())).with_context(|| format!("remove {} {id}", self.what))?;
            removed += 1;
        }
        Ok(removed)
    }

    /// The time of a new one: now, but later than all before it.
    pub fn time(&self) -> anyhow::Result<u64> {
        Ok(config::now_secs().max(self.ids()?.first().map_or(0, |last| last + 1)))
    }
}
