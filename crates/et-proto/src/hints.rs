//! The paths that worked to each member, kept across restarts (after
//! rayfish's endpoint hints: the design, not its code). Used by etd and by
//! the app (et-link `Link::use_saved_paths`). At start they seed an
//! in-memory address lookup, so the first dial after a restart (a deploy, a
//! reboot) already knows where to look, also while n0's lookup or our relays
//! are down.
//!
//! Bounded: 64 peers, 4 paths each, nothing older than 30 days. A path seen
//! again within an hour is not written again, so reconnects cost no disk write.
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use serde::{Deserialize, Serialize};
use tracing::warn;

const MAX_PEERS: usize = 64;
const MAX_PATHS: usize = 4;
const MAX_AGE: u64 = 30 * 86_400;
const REWRITE_AFTER: u64 = 3_600;
/// Direct paths need a few seconds after the handshake (hole punching).
const FIRST_LOOK: Duration = Duration::from_secs(10);
const LOOK_EVERY: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Addr {
    Ip(SocketAddr),
    Relay(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Seen {
    addr: Addr,
    /// Unix seconds.
    at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    peers: BTreeMap<String, Vec<Seen>>,
}

#[derive(Debug)]
pub struct Hints {
    file: PathBuf,
    lookup: MemoryLookup,
    peers: Mutex<BTreeMap<EndpointId, Vec<Seen>>>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()
}

fn addr_of(id: EndpointId, seen: &[Seen]) -> EndpointAddr {
    seen.iter().fold(EndpointAddr::new(id), |addr, s| match &s.addr {
        Addr::Ip(ip) => addr.with_ip_addr(*ip),
        Addr::Relay(url) => match url.parse::<RelayUrl>() {
            Ok(url) => addr.with_relay_url(url),
            Err(_) => addr,
        },
    })
}

/// Writes `value` as JSON to a temporary file beside `path`, then renames it
/// over `path`: a reader never sees half a file.
fn write_atomic<T: Serialize>(path: &std::path::Path, value: &T) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = std::fs::write(&tmp, serde_json::to_vec(value)?).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

impl Hints {
    /// The saved paths in `file`, those still young enough. A missing or
    /// unreadable file is an empty start.
    pub fn load(file: PathBuf) -> Arc<Self> {
        let saved: Saved = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let lookup = MemoryLookup::with_provenance("etd-hints");
        let at = now();
        let mut peers = BTreeMap::new();
        for (id, mut seen) in saved.peers {
            let Ok(id) = id.parse::<EndpointId>() else { continue };
            seen.retain(|s| at.saturating_sub(s.at) < MAX_AGE);
            seen.sort_by_key(|s| std::cmp::Reverse(s.at));
            seen.truncate(MAX_PATHS);
            if !seen.is_empty() {
                lookup.set_endpoint_info(addr_of(id, &seen));
                peers.insert(id, seen);
            }
        }
        Arc::new(Self { file, lookup, peers: Mutex::new(peers) })
    }

    /// For the endpoint builder (`address_lookup`).
    pub fn lookup(&self) -> MemoryLookup {
        self.lookup.clone()
    }

    /// The members with saved paths (`etd status`).
    pub fn count(&self) -> usize {
        self.peers.lock().map(|p| p.len()).unwrap_or_default()
    }

    /// Saves the open paths of `conn`.
    pub fn record(&self, conn: &Connection) {
        let found: Vec<Addr> = conn
            .paths()
            .iter()
            .filter_map(|p| match p.remote_addr() {
                TransportAddr::Ip(ip) => Some(Addr::Ip(*ip)),
                TransportAddr::Relay(url) => Some(Addr::Relay(url.to_string())),
                _ => None,
            })
            .collect();
        self.remember(conn.remote_id(), found, now());
    }

    /// Records `conn`'s paths once they have settled, then every half hour
    /// while it stays open.
    pub fn watch(self: &Arc<Self>, conn: Connection) {
        let hints = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(FIRST_LOOK).await;
            while conn.close_reason().is_none() {
                hints.record(&conn);
                tokio::time::sleep(LOOK_EVERY).await;
            }
        });
    }

    fn remember(&self, id: EndpointId, found: Vec<Addr>, at: u64) {
        if found.is_empty() {
            return;
        }
        let saved = {
            let Ok(mut peers) = self.peers.lock() else { return };
            let list = peers.entry(id).or_default();
            let mut changed = false;
            for addr in found {
                match list.iter_mut().find(|s| s.addr == addr) {
                    Some(s) if at.saturating_sub(s.at) >= REWRITE_AFTER => {
                        s.at = at;
                        changed = true;
                    }
                    Some(_) => {}
                    None => {
                        list.push(Seen { addr, at });
                        changed = true;
                    }
                }
            }
            list.sort_by_key(|s| std::cmp::Reverse(s.at));
            list.truncate(MAX_PATHS);
            self.lookup.set_endpoint_info(addr_of(id, list));
            while peers.len() > MAX_PEERS {
                let oldest = peers.iter().min_by_key(|(_, l)| l.first().map(|s| s.at).unwrap_or_default()).map(|(k, _)| *k);
                let Some(oldest) = oldest else { break };
                peers.remove(&oldest);
                self.lookup.remove_endpoint_info(oldest);
                changed = true;
            }
            changed.then(|| Saved { peers: peers.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() })
        };
        if let Some(saved) = saved {
            if let Err(e) = write_atomic(&self.file, &saved) {
                warn!("hints: {e:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn id(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    fn ip(s: &str) -> Addr {
        Addr::Ip(s.parse().unwrap())
    }

    #[test]
    fn remembers_reloads_and_ages_out() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hints.json");
        let hints = Hints::load(file.clone());
        let t = now();
        hints.remember(id(1), vec![ip("192.168.0.51:1234"), Addr::Relay("https://relay1.example./".into())], t);
        hints.remember(id(2), vec![ip("10.0.0.2:5")], t - MAX_AGE - 1);

        let again = Hints::load(file);
        assert_eq!(again.count(), 1, "the 31-day-old peer is gone");
        let info = again.lookup().get_endpoint_info(id(1)).unwrap();
        assert_eq!(info.ip_addrs().count(), 1);
        assert_eq!(info.relay_urls().count(), 1);
    }

    #[test]
    fn bounded_and_no_rewrite_within_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hints.json");
        let hints = Hints::load(file.clone());
        let t = now();
        let many: Vec<Addr> = (0..10).map(|i| ip(&format!("10.0.0.{i}:7"))).collect();
        hints.remember(id(1), many, t - 100);
        assert_eq!(hints.peers.lock().unwrap()[&id(1)].len(), MAX_PATHS);

        let written = std::fs::metadata(&file).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        hints.remember(id(1), vec![ip("10.0.0.0:7")], t - 40);
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), written, "seen again within the hour: no write");

        for n in 0..(MAX_PEERS as u8 + 5) {
            hints.remember(id(100 + n), vec![ip("10.1.0.1:1")], t + u64::from(n));
        }
        assert_eq!(hints.count(), MAX_PEERS);
        assert!(!hints.peers.lock().unwrap().contains_key(&id(1)), "the peer seen longest ago went first");
    }
}
