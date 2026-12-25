//! Which relays an endpoint uses, and n0's part in it.
//!
//! - No relays set: `presets::N0`, as before: n0's public relays, and the
//!   endpoint's address published to and looked up in n0's DNS (pkarr).
//! - Relays set (`ETD_RELAYS`, or the relays of a ticket or network): those
//!   relays, and still n0's address lookup. A peer is found by its id alone,
//!   on whatever relay it is: ours, or n0's for a peer still on them. So
//!   machines and the app move to own relays one at a time, in any order.
//! - [`Failover`]: when none of our relays answers, n0's relays join the
//!   relay map until one of ours answers again.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use iroh::endpoint::{presets, Builder, PortmapperConfig};
use iroh::{Endpoint, RelayConfig, RelayMode, RelayUrl, SecretKey};
use iroh_relay::client::ClientBuilder;
use iroh_relay::tls::{default_provider, CaTlsConfig};

/// The domain of every n0 service iroh 1.7 knows: the relays
/// (`*.relay.n0.iroh.link`, `*.staging-relay.n0.iroh.link`) and the DNS and
/// pkarr server (`dns.iroh.link`, `staging-dns.iroh.link`).
pub const N0_DOMAIN: &str = "iroh.link";

/// True for a host name in n0's domain.
pub fn is_n0_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == N0_DOMAIN || host.ends_with(&format!(".{N0_DOMAIN}"))
}

/// True for one of n0's relays.
pub fn is_n0(url: &RelayUrl) -> bool {
    url.host_str().is_some_and(is_n0_host)
}

/// True for a relay this program can use as an own one: over HTTP(S) (plain
/// HTTP for a test relay), and not n0's.
pub fn is_own(url: &RelayUrl) -> bool {
    matches!(url.scheme(), "http" | "https") && !is_n0(url)
}

/// Relay URLs from a setting: separated by commas or white space. Empty:
/// none (n0's). A URL of n0's own is refused: with it, n0 would be used
/// without its address lookup, which is neither mode.
pub fn parse(text: &str) -> anyhow::Result<Vec<RelayUrl>> {
    let mut relays: Vec<RelayUrl> = Vec::new();
    for word in text.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()) {
        let url: RelayUrl = word.parse().with_context(|| format!("not a relay URL: {word}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("a relay URL starts with https:// (or http:// for a test relay): {word}");
        }
        if is_n0(&url) {
            bail!("{word} is one of n0's relays; leave the relay setting empty to use n0's");
        }
        if !relays.contains(&url) {
            relays.push(url);
        }
    }
    Ok(relays)
}

/// The endpoint builder for `relays`: `presets::N0` when empty, else those
/// relays with n0's address lookup kept (pkarr publishing, DNS lookups of
/// endpoint ids). Run a [`Failover`] next to an endpoint with own relays.
/// iroh's router port mapping is off: its gateway probing can raise firewall
/// prompts on Apple devices, and without a probe it tries UPnP only. etd maps
/// `ETD_PORT` itself (etd's portmap.rs).
pub fn builder(relays: &[RelayUrl]) -> Builder {
    let builder = Endpoint::builder(presets::N0).portmapper_config(PortmapperConfig::Disabled);
    if relays.is_empty() {
        return builder;
    }
    // A relay's QUIC address discovery (port 7842) is tried and may fail (a
    // relay behind an HTTP proxy); nothing needs it.
    builder.relay_mode(RelayMode::Custom(relays.iter().cloned().collect()))
}

/// n0's public relays: the fallback when none of ours answers.
pub fn n0_relays() -> Vec<RelayUrl> {
    iroh::defaults::prod::default_relay_map().urls()
}

/// How often [`Failover`] checks our relays.
pub const CHECK_EVERY: Duration = Duration::from_secs(30);
/// A relay that does not finish its handshake in this time is down.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// Checks in a row with no relay of ours up before n0's are added.
const DOWN_AFTER: u32 = 2;

/// Keeps an endpoint reachable when all of our relays are down: checks them
/// every [`CHECK_EVERY`] with a relay handshake (a throwaway key, so the
/// endpoint's own relay connection is left alone). After [`DOWN_AFTER`]
/// failed checks it adds n0's relays to the endpoint; once one of ours
/// answers, it removes them, and the endpoint goes home to ours again.
/// Dropping it stops the checks (n0's relays stay if they were added).
#[derive(Debug)]
pub struct Failover {
    active: Arc<AtomicBool>,
    task: tokio::task::AbortHandle,
}

impl Drop for Failover {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Failover {
    /// Starts checking `ours` for `endpoint`; n0's relays are the fallback.
    pub fn spawn(endpoint: Endpoint, ours: Vec<RelayUrl>) -> Self {
        Self::spawn_with(endpoint, ours, n0_relays(), CHECK_EVERY)
    }

    /// For tests: another fallback, another interval.
    #[doc(hidden)]
    pub fn spawn_with(endpoint: Endpoint, ours: Vec<RelayUrl>, fallback: Vec<RelayUrl>, every: Duration) -> Self {
        let active = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run(endpoint, ours, fallback, every, active.clone())).abort_handle();
        Self { active, task }
    }

    /// True while the fallback relays are in the endpoint's relay map.
    pub fn active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }
}

async fn run(endpoint: Endpoint, ours: Vec<RelayUrl>, fallback: Vec<RelayUrl>, every: Duration, active: Arc<AtomicBool>) {
    let Ok(dns) = endpoint.dns_resolver().cloned() else { return };
    let mut misses = 0;
    loop {
        let mut any_up = false;
        for url in &ours {
            if answers(url, &dns).await {
                any_up = true;
                break;
            }
        }
        if any_up {
            misses = 0;
            if active.load(Ordering::Relaxed) {
                for url in &fallback {
                    endpoint.remove_relay(url).await;
                }
                active.store(false, Ordering::Relaxed);
                tracing::info!("relays: ours answer again; n0's relays removed");
            }
        } else {
            misses += 1;
            if misses >= DOWN_AFTER && !active.load(Ordering::Relaxed) {
                for url in &fallback {
                    endpoint.insert_relay(url.clone(), Arc::new(RelayConfig::from(url.clone()))).await;
                }
                active.store(true, Ordering::Relaxed);
                tracing::warn!("relays: none of ours answers; using n0's until one does");
            }
        }
        tokio::select! {
            _ = endpoint.closed() => return,
            _ = tokio::time::sleep(every) => {}
        }
    }
}

/// True if `url` completes a relay handshake in time.
async fn answers(url: &RelayUrl, dns: &iroh::dns::DnsResolver) -> bool {
    let Ok(tls) = CaTlsConfig::default().client_config(default_provider()) else { return false };
    let client = ClientBuilder::new(url.clone(), SecretKey::generate(), dns.clone()).tls_client_config(tls);
    matches!(tokio::time::timeout(CHECK_TIMEOUT, client.connect()).await, Ok(Ok(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_n0() {
        assert!(parse("").unwrap().is_empty());
        assert!(parse("  ,\n").unwrap().is_empty());
        let r = parse("https://relay.one.example, https://relay.two.example/\nhttps://relay.one.example").unwrap();
        assert_eq!(r.len(), 2);
        assert!(parse("https://use1-1.relay.n0.iroh.link./").is_err(), "n0's relays are not a custom setting");
        assert!(parse("ftp://x.example").is_err());
        assert!(parse("not a url").is_err());
        assert!(is_n0_host("dns.iroh.link"));
        assert!(is_n0_host("euc1-1.relay.n0.iroh.link."));
        assert!(!is_n0_host("iroh.link.example"));
        assert!(!is_n0_host("notiroh.link"));
        for url in iroh::defaults::prod::default_relay_map().urls::<Vec<_>>() {
            assert!(is_n0(&url), "{url}");
        }
    }
}
