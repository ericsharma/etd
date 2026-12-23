//! Router port mapping for `ETD_PORT` (UPnP, NAT-PMP, PCP).
//!
//! iroh 1.7 carries a portmapper, but nothing in iroh runs its router probe,
//! and without a probe the portmapper only ever tries UPnP: a router that
//! speaks NAT-PMP or PCP alone (trigkey's) is never asked. So etd leaves
//! iroh's off (`et_proto::relays::builder`) and runs the portmapper crate
//! itself: a probe, then the mapping. It probes again every [`PROBE_EVERY`],
//! inside the crate's 10-minute trust window, so renewals keep using the
//! protocol the router answered.

use std::num::NonZeroU16;
use std::time::Duration;

use tracing::{debug, info};

/// How often the router is probed again (the crate trusts a probe 10 min).
const PROBE_EVERY: Duration = Duration::from_secs(5 * 60);

/// Keeps a router mapping for UDP `port`, for as long as the daemon runs.
pub async fn run(port: NonZeroU16) {
    let client = portmapper::Client::new(portmapper::Config::default());
    let mut external = client.watch_external_address();
    let mut started = false;
    let mut probe = tokio::time::interval(PROBE_EVERY);
    loop {
        tokio::select! {
            _ = probe.tick() => {
                match client.probe().await {
                    Ok(Ok(found)) => debug!("portmap: {found}"),
                    Ok(Err(e)) => debug!("portmap: probe failed: {e}"),
                    Err(_) => return,
                }
                // The first time sets the port; after that, map again only
                // if the mapping is gone (a no-op while it holds).
                if started {
                    client.procure_mapping();
                } else {
                    client.update_local_port(port);
                    started = true;
                }
            }
            changed = external.changed() => {
                if changed.is_err() {
                    return;
                }
                match *external.borrow() {
                    Some(addr) => info!("portmap: router forwards {addr} to UDP {port}"),
                    None => info!("portmap: no router mapping for UDP {port}"),
                }
            }
        }
    }
}
