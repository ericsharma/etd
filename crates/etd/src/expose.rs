//! `etd expose`: what members may reach through this machine, set by a
//! command instead of `ETD_FORWARD`. For a daemon whose environment is
//! fixed (E.T. for Mac starts etd from a plist) and for ports that are open
//! only while you want them (Sunshine for Moonlight, docs/PLAN-udp-forward.md).
//!
//! `etd expose <preset|rule>…` writes `<state>/expose.json`; `etd expose off`
//! empties it. The daemon allows `ETD_FORWARD` ∪ the file, and reads the file
//! again when it changes: no restart.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::{self, Paths};
use crate::forward::{self, Rule};

/// How old [`Allowed::recent`] may be.
pub const RECENT: Duration = Duration::from_millis(500);

/// Named rule sets for `etd expose <name>`.
pub const PRESETS: &[(&str, &str)] = &[(
    // Sunshine's ports (nixos-config docs/services/sunshine.md), on loopback.
    "sunshine",
    "127.0.0.1:47984,127.0.0.1:47989,127.0.0.1:47990,127.0.0.1:48010,\
     udp/127.0.0.1:47998-48000,udp/127.0.0.1:48002,udp/127.0.0.1:48010",
)];

/// `<state>/expose.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exposed {
    /// Rules as `ETD_FORWARD` writes them, presets already expanded: a later
    /// etd with a changed preset does not change what this machine opens.
    #[serde(default)]
    pub rules: Vec<String>,
    /// Unix seconds.
    #[serde(default)]
    pub updated: u64,
}

/// The rules for `etd expose`'s words: each a preset name or a rule.
pub fn expand(words: &[&str]) -> anyhow::Result<Vec<String>> {
    let mut rules: Vec<String> = Vec::new();
    for word in words {
        let parsed = match PRESETS.iter().find(|(name, _)| name == word) {
            Some((_, text)) => forward::parse(text).with_context(|| format!("preset {word}: this etd cannot read its rules")),
            None => forward::parse(word).with_context(|| format!("{word}: not a preset ({}) or a rule", preset_names())),
        };
        for rule in parsed? {
            let rule = rule.to_string();
            if !rules.contains(&rule) {
                rules.push(rule);
            }
        }
    }
    if rules.is_empty() {
        bail!("nothing to expose");
    }
    Ok(rules)
}

fn preset_names() -> String {
    PRESETS.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ")
}

/// The preset whose rules are exactly `rules`, for `etd expose`.
fn preset_of(rules: &[String]) -> Option<&'static str> {
    PRESETS.iter().find(|(_, text)| expand(&[text]).is_ok_and(|r| r == rules)).map(|(name, _)| *name)
}

/// The file's rules. A missing file: none.
pub fn load(path: &Path) -> anyhow::Result<Vec<Rule>> {
    let exposed: Exposed = config::read_json(path)?.unwrap_or_default();
    forward::parse(&exposed.rules.join(","))
}

/// What members may reach: `ETD_FORWARD` and `expose.json`. The file is read
/// again when it changes (another inode, size or time: `config::write_json`
/// renames a new file into place).
#[derive(Debug)]
pub struct Allowed {
    env: Vec<Rule>,
    path: PathBuf,
    cache: Mutex<Cache>,
}

#[derive(Debug, Default)]
struct Cache {
    stamp: Option<Stamp>,
    /// When the file was last looked at.
    checked: Option<Instant>,
    file: Vec<Rule>,
    all: Arc<Vec<Rule>>,
}

type Stamp = (u64, u64, std::time::SystemTime);

fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.ino(), meta.len(), meta.modified().ok()?))
}

impl Allowed {
    pub fn new(env: Vec<Rule>, path: PathBuf) -> Self {
        let cache = Cache { all: Arc::new(env.clone()), ..Cache::default() };
        let allowed = Self { env, path, cache: Mutex::new(cache) };
        allowed.all();
        allowed
    }

    /// `ETD_FORWARD` only (the daemon's environment).
    pub fn env(&self) -> &[Rule] {
        &self.env
    }

    /// `ETD_FORWARD` ∪ `expose.json`, as it is now.
    pub fn all(&self) -> Arc<Vec<Rule>> {
        self.refresh().all.clone()
    }

    /// As [`Allowed::all`], at most [`RECENT`] old: hundreds of open flows
    /// that ask together look at the file once.
    pub fn recent(&self) -> Arc<Vec<Rule>> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.checked.is_some_and(|at| at.elapsed() < RECENT) {
            return cache.all.clone();
        }
        drop(cache);
        self.all()
    }

    /// `expose.json`'s rules, as it is now.
    pub fn file(&self) -> Vec<Rule> {
        self.refresh().file.clone()
    }

    fn refresh(&self) -> std::sync::MutexGuard<'_, Cache> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.checked = Some(Instant::now());
        let now = stamp(&self.path);
        if now == cache.stamp {
            return cache;
        }
        cache.stamp = now;
        cache.file = match load(&self.path) {
            Ok(rules) => {
                let text: Vec<String> = rules.iter().map(Rule::to_string).collect();
                info!("expose: {}", if text.is_empty() { "off".into() } else { text.join(", ") });
                rules
            }
            // Closed, not the last good rules: what the file says is what is open.
            Err(e) => {
                warn!("expose: {}: {e:#}; nothing from it is exposed", self.path.display());
                Vec::new()
            }
        };
        let mut all = self.env.clone();
        all.extend(cache.file.iter().filter(|r| !self.env.contains(r)).cloned());
        cache.all = Arc::new(all);
        cache
    }
}

/// `etd expose …`.
pub fn cli(paths: &Paths, args: &[&str]) -> anyhow::Result<()> {
    let path = paths.expose();
    match args {
        [] => {}
        ["off"] => {
            config::write_json(&path, &Exposed { rules: Vec::new(), updated: config::now_secs() })?;
        }
        words => {
            let rules = expand(words)?;
            config::write_json(&path, &Exposed { rules, updated: config::now_secs() })?;
        }
    }
    let rules: Vec<String> = load(&path)?.iter().map(Rule::to_string).collect();
    if rules.is_empty() {
        println!("exposed     nothing (etd expose <preset|host:port>…; presets: {})", preset_names());
    } else {
        let preset = preset_of(&rules).map(|p| format!(" (preset {p})")).unwrap_or_default();
        println!("exposed     {}{preset}", rules.join(", "));
        println!("            any member of the network can reach these through this machine; `etd expose off` closes them");
    }
    if let Some(status) = config::running_status(paths)? {
        if !status.forward.is_empty() {
            println!("ETD_FORWARD {} (also allowed)", status.forward.join(", "));
        }
    } else if !rules.is_empty() {
        println!("            etd is not running here: it reads this when it starts");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(rules: &[Rule]) -> Vec<String> {
        rules.iter().map(Rule::to_string).collect()
    }

    #[test]
    fn expands_presets_and_rules() {
        assert_eq!(expand(&["127.0.0.1:5435", "*.local:*", "127.0.0.1:5435"]).unwrap(), ["127.0.0.1:5435", "*.local:*"]);
        let err = expand(&["sunshin"]).unwrap_err();
        assert!(format!("{err:#}").contains("not a preset (sunshine)"), "{err:#}");
        assert!(expand(&[]).is_err());
    }

    #[test]
    fn sunshine_is_loopback_tcp_and_udp() {
        let (_, text) = PRESETS.iter().find(|(name, _)| *name == "sunshine").unwrap();
        let tcp = ["127.0.0.1:47984", "127.0.0.1:47989", "127.0.0.1:47990", "127.0.0.1:48010"];
        let udp = ["udp/127.0.0.1:47998-48000", "udp/127.0.0.1:48002", "udp/127.0.0.1:48010"];
        assert_eq!(text.split(',').collect::<Vec<_>>(), [&tcp[..], &udp[..]].concat());
    }

    #[test]
    fn sunshine_expands() {
        let rules = expand(&["sunshine"]).unwrap();
        assert_eq!(rules.len(), 7);
        assert!(rules.contains(&"127.0.0.1:47984".to_string()));
        assert!(rules.contains(&"udp/127.0.0.1:47998-48000".to_string()));
        assert_eq!(preset_of(&rules), Some("sunshine"));
        assert_eq!(preset_of(&rules[1..]), None);
    }

    #[test]
    fn recent_is_never_older_than_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("expose.json");
        let allowed = Allowed::new(Vec::new(), path.clone());
        config::write_json(&path, &Exposed { rules: vec!["127.0.0.1:5435".into()], updated: 1 }).unwrap();
        std::thread::sleep(RECENT);
        assert_eq!(texts(&allowed.recent()), ["127.0.0.1:5435"]);
        config::write_json(&path, &Exposed::default()).unwrap();
        assert!(allowed.all().is_empty(), "a new connection asks the file");
        assert!(allowed.recent().is_empty());
    }

    #[test]
    fn reads_the_file_again_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("expose.json");
        let allowed = Allowed::new(forward::parse("*.local:*").unwrap(), path.clone());
        assert_eq!(texts(&allowed.all()), ["*.local:*"]);
        assert!(allowed.file().is_empty());

        config::write_json(&path, &Exposed { rules: vec!["127.0.0.1:5435".into(), "*.local:*".into()], updated: 1 }).unwrap();
        assert_eq!(texts(&allowed.all()), ["*.local:*", "127.0.0.1:5435"], "the union, once each");
        assert_eq!(texts(allowed.env()), ["*.local:*"]);

        config::write_json(&path, &Exposed { rules: vec![], updated: 2 }).unwrap();
        assert_eq!(texts(&allowed.all()), ["*.local:*"], "off");

        config::write_json(&path, &Exposed { rules: vec!["127.0.0.1:3000".into()], updated: 3 }).unwrap();
        assert_eq!(texts(&allowed.file()), ["127.0.0.1:3000"]);
        std::fs::write(&path, r#"{"rules": ["no port"]}"#).unwrap();
        assert_eq!(texts(&allowed.all()), ["*.local:*"], "a bad file exposes nothing");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(texts(&allowed.all()), ["*.local:*"]);
    }
}
