//! What goes on beside the requests: revokes, the network document, status.
use std::sync::Arc;
use std::time::Duration;

use et_proto::network::Signed;
use iroh::Endpoint;
use tracing::{debug, info, warn};

use super::State;
use crate::config::{self, Status};
use crate::{mm, network, tmux, wake};

/// How often revokes are applied and `status.json` is written.
const WATCH_EVERY: Duration = Duration::from_secs(2);

/// Every `WATCH_EVERY`: applies revokes, sends the network document to the
/// machines that lack it, writes `status.json`.
pub async fn watch(endpoint: Endpoint, state: Arc<State>, tmux: String) {
    let mut listed: Option<Signed> = None;
    // manymux's machine list follows the network only when asked: until a
    // user's machines are in the network, that list may hold ssh names.
    let manage_mm_hosts = std::env::var("ETD_MANYMUX_HOSTS").is_ok_and(|v| v == "1");
    // A machine that was offline catches up at once: ask the others. After
    // a sleep too: that also makes it reachable again, because the relay
    // dropped it and iroh would notice only at its next ping (up to 15 s).
    let catch_up = || {
        let (endpoint, state) = (endpoint.clone(), state.clone());
        tokio::spawn(async move { network::pull(&endpoint, &state.paths, &state.connections).await });
    };
    catch_up();
    let mut look = wake::Look::default();
    loop {
        if look.slept(wake::asleep()) {
            info!("awake again: new connections to the other machines");
            state.connections.close_slept().await;
            catch_up();
        }
        // This machine's record lists its relays (none on n0's): after a
        // join, and when ETD_RELAYS changed. The others and the devices
        // learn the new ones from the document; nobody pairs again.
        match network::set_own_relays(&state.paths, endpoint.id(), state.relays()) {
            Ok(true) => info!("network: this machine's relays are now {:?}", state.relays().iter().map(|u| u.as_str()).collect::<Vec<_>>()),
            Ok(false) => {}
            Err(e) => debug!("network: relays not recorded: {e:#}"),
        }
        match state.apply_revokes() {
            Ok(Some(signed)) => {
                if listed.as_ref() != Some(&signed) && manage_mm_hosts {
                    let me = endpoint.id();
                    // Only machines this one may reach: a managed machine
                    // watches none of the owner's (plans/003, D5).
                    let names: Vec<String> = signed.network.reachable_machines(me).map(|m| m.name.to_string()).collect();
                    match mm::hosts_file(&state.env).map(|path| mm::write_hosts(&path, &names)) {
                        Some(Ok(true)) => info!("manymux machines: {}", names.join(", ")),
                        Some(Err(e)) => warn!("manymux hosts.toml: {e:#}"),
                        _ => {}
                    }
                }
                network::send_due(&endpoint, &state.paths, &state.connections, &state.peers, &signed);
                listed = Some(signed);
            }
            Ok(None) => {}
            Err(e) => warn!("network: {e:#}"),
        }
        let status = Status {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            revision: crate::revision::this().map(Into::into),
            host_name: tmux::host_name(),
            addr: state.public_addr(&endpoint),
            relays: state.relays().to_vec(),
            forward: state.forward.get().map(|a| a.env().iter().map(|r| r.to_string()).collect()).unwrap_or_default(),
            exposed: state.forward.get().map(|a| a.file().iter().map(|r| r.to_string()).collect()).unwrap_or_default(),
            proxy: state.proxy.get().map(|p| p.describe(&state.paths)),
            tmux: tmux.clone(),
            connected: state.connected_names(),
            updated: config::now_secs(),
            exe: std::env::current_exe().ok().map(|p| p.display().to_string()),
        };
        if let Err(e) = config::write_status_json(&state.paths.status(), &status) {
            warn!("write status: {e:#}");
        }
        tokio::time::sleep(WATCH_EVERY).await;
    }
}
