//! Who gets in: members at once, others by an invite.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use et_proto::network::Kind;
use et_proto::{read_frame_max, write_frame, Request, Response};
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::EndpointId;
use tracing::{debug, info};

use super::dispatch::serve_stream;
use super::State;
use crate::{network, pair, tmux};

/// Time for an unpaired device to send its `Pair` request.
const PAIR_TIMEOUT: Duration = Duration::from_secs(10);
/// Time for a peer to take the answer to it.
const PAIR_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest `Pair` or `Join` frame: a secret and a name.
const PAIR_FRAME: usize = 4 * 1024;
/// Peers that are not members, connected at once; more are closed.
pub(super) const PAIR_AT_ONCE: usize = 16;
/// `Pair`/`Join` tries within `PAIR_WINDOW`: of one peer, and of all (a peer
/// makes itself a new id for nothing).
const PAIR_TRIES: usize = 5;
const PAIR_TRIES_ALL: usize = 60;
const PAIR_WINDOW: Duration = Duration::from_secs(60);

/// The `Pair`/`Join` tries of the last `PAIR_WINDOW`, oldest first: at most
/// `PAIR_TRIES_ALL`, from however many ids.
#[derive(Debug, Default)]
pub(super) struct Tries(VecDeque<(Instant, EndpointId)>);

impl Tries {
    /// Whether `id` may try now; if so, the try counts.
    fn may(&mut self, id: EndpointId, now: Instant) -> bool {
        while self.0.front().is_some_and(|(at, _)| now.duration_since(*at) >= PAIR_WINDOW) {
            self.0.pop_front();
        }
        if self.0.len() >= PAIR_TRIES_ALL || self.0.iter().filter(|(_, by)| *by == id).count() >= PAIR_TRIES {
            return false;
        }
        self.0.push_back((now, id));
        true
    }
}

#[derive(Debug, Clone)]
pub(super) struct Handler(pub(super) Arc<State>);

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let state = &self.0;
        let id = conn.remote_id();
        let (name, kind, managed, reaches) = match state.peer(&id) {
            Some(p) => (p.name, p.kind, p.managed, p.reaches),
            None => match admission(state, &conn).await {
                Some((name, kind)) => (name, kind, false, true),
                None => return Ok(()),
            },
        };
        info!("{name} ({}) connected{}", id.fmt_short(), if managed { " (managed)" } else { "" });
        state.add_live(id, &name, &conn, reaches);
        if let Some(hints) = state.hints.get() {
            hints.watch(conn.clone());
        }
        loop {
            let (send, recv) = match conn.accept_bi().await {
                Ok(streams) => streams,
                Err(e) => {
                    info!("{name} disconnected: {e}");
                    break;
                }
            };
            let (state, conn) = (state.clone(), conn.clone());
            tokio::spawn(async move {
                if let Err(e) = serve_stream(&state, &conn, id, (kind, managed), send, recv).await {
                    debug!("stream ended: {e:#}");
                }
            });
        }
        state.remove_live(id, &conn);
        Ok(())
    }
}

pub(super) fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Machine => "machine",
        Kind::Device => "device",
    }
}

/// Not a member: the first stream must be `Join` (or `Pair`, a device's join)
/// with a valid invite secret. Returns the new member's name and kind;
/// otherwise the connection is closed. Anyone can get this far, so all of it
/// is bounded: how many at once, the frame's size, the time, and the tries.
async fn admission(state: &State, conn: &Connection) -> Option<(String, Kind)> {
    let id = conn.remote_id();
    let Ok(_permit) = state.strangers.try_acquire() else {
        debug!("refused {}: {PAIR_AT_ONCE} unpaired peers are connected", id.fmt_short());
        conn.close(1u32.into(), b"busy; try again");
        return None;
    };
    let first = tokio::time::timeout(PAIR_TIMEOUT, async {
        let (send, mut recv) = conn.accept_bi().await.ok()?;
        let request = read_frame_max::<Request>(&mut recv, PAIR_FRAME).await.ok()??;
        Some((send, request))
    })
    .await;
    let Ok(Some((mut send, request))) = first else {
        conn.close(1u32.into(), b"not paired");
        return None;
    };
    // `Pair` (the app's) answers `Paired`; `Join` answers `Joined`.
    let (secret, name, wanted, is_pair) = match request {
        Request::Pair { secret, device_name } => (secret, device_name, Kind::Device, true),
        Request::Join { secret, name, kind } => (secret, name, kind, false),
        _ => {
            info!("refused {}: not paired", id.fmt_short());
            conn.close(1u32.into(), b"not paired");
            return None;
        }
    };
    let me = state.endpoint().id();
    let reply = if !state.tries.lock().unwrap().may(id, Instant::now()) {
        Err("too many tries; wait a minute".to_string())
    } else {
        match pair::redeem(&state.paths, &secret) {
            None => Err("this invite is wrong, used, or expired; run `etd invite` again".to_string()),
            Some(Kind::Device) if wanted == Kind::Machine => {
                Err("this link is for a phone or tablet, not a machine; make one with `etd invite --machine`".to_string())
            }
            Some(kind) if kind != wanted => Err(format!("this invite is for a {}, not a {}", kind_word(kind), kind_word(wanted))),
            Some(kind) => {
                let name = if name.trim().is_empty() { id.fmt_short().to_string() } else { name };
                match network::admit(&state.paths, me, id, &name, kind) {
                    Ok(signed) => {
                        let name = signed.network.member(&id).map(|m| m.name.to_string()).unwrap_or(name);
                        Ok((name, kind, signed))
                    }
                    Err(e) => Err(format!("{e:#}")),
                }
            }
        }
    };
    match reply {
        Ok((name, kind, signed)) => {
            info!("{name} ({}) joined as a {}", id.fmt_short(), kind_word(kind));
            let response = if is_pair {
                Response::Paired { host_name: tmux::host_name() }
            } else {
                // A machine gets the network key: it may change the network.
                let network_key = match kind {
                    Kind::Machine => network::load_key(&state.paths).ok().flatten().map(|k| k.to_bytes()),
                    Kind::Device => None,
                };
                Response::Joined { network: signed, network_key }
            };
            // A peer that does not read must not keep its permit.
            let _ = tokio::time::timeout(PAIR_REPLY_TIMEOUT, write_frame(&mut send, &response)).await;
            let _ = send.finish();
            Some((name, kind))
        }
        Err(why) => {
            info!("pairing refused for {}: {why}", id.fmt_short());
            // Give the reply time to arrive before the close.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                write_frame(&mut send, &Response::Rejected(why)).await?;
                send.finish()?;
                send.stopped().await?;
                anyhow::Ok(())
            })
            .await;
            conn.close(1u32.into(), b"pairing refused");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    /// A new id costs a stranger nothing: neither the memory nor the tries
    /// of all together grow with the number of ids.
    #[test]
    fn pairing_tries_are_bounded() {
        let id = |n: u32| {
            let mut seed = [1; 32];
            seed[..4].copy_from_slice(&n.to_le_bytes());
            SecretKey::from_bytes(&seed).public()
        };
        let start = Instant::now();
        let mut tries = Tries::default();
        for _ in 0..PAIR_TRIES {
            assert!(tries.may(id(0), start));
        }
        assert!(!tries.may(id(0), start), "one peer");
        let allowed = (1..=1500).filter(|n| tries.may(id(*n), start)).count();
        assert_eq!(allowed, PAIR_TRIES_ALL - PAIR_TRIES, "all peers");
        assert_eq!(tries.0.len(), PAIR_TRIES_ALL);
        // The window passes: the old ones are gone, and the first peer may try.
        assert!(tries.may(id(0), start + PAIR_WINDOW));
        assert_eq!(tries.0.len(), 1);
    }
}
