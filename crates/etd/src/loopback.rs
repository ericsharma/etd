//! A port of this machine's loopback for one of the owner's devices (Board
//! #452): an agent says "running at http://localhost:5173", and the owner
//! opens that on the phone. `Connect` refuses loopback on purpose
//! (forward.rs): services bind to it so that nothing else reaches them. This
//! opens one port, for one device, while one manymux session runs, for at
//! most an hour: `LocalPort { session, port, open }`. Only a device asks,
//! never a machine or an agent there, and never for a range or a wildcard. A
//! device can open a shell on this machine already, so it gets no new right
//! (docs/SECURITY.md).
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use et_proto::board::session_ok;
use et_proto::network::Kind;
use et_proto::Response;
use iroh::EndpointId;

use crate::server::State;

/// How long a port stays open, at most.
pub const OPEN_FOR: u64 = 3600;
/// How often an open connection checks that its port is still open, and its
/// session still runs (each `SESSION_EVERY`).
const RECHECK: Duration = Duration::from_secs(1);
const SESSION_EVERY: u32 = 10;

/// One open port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub device: EndpointId,
    pub session: String,
    pub port: u16,
    /// Unix seconds.
    pub until: u64,
}

/// The ports open now, on this machine.
#[derive(Debug, Default)]
pub struct Grants(Mutex<Vec<Grant>>);

impl Grants {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Grant>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `LocalPort` from `kind` member `device`: until when (0: closed).
    /// `running`: whether `session` runs here now.
    pub fn ask(
        &self,
        (kind, device): (Kind, EndpointId),
        (session, port, open): (&str, u16, bool),
        running: bool,
        now: u64,
    ) -> Result<u64, String> {
        if kind != Kind::Device {
            return Err("only the owner's phone or tablet opens a port of this machine's loopback".into());
        }
        if port == 0 {
            return Err("port 0 is no port".into());
        }
        if !session_ok(session) {
            return Err(format!("{session:?}: not a session name"));
        }
        let mut grants = self.lock();
        grants.retain(|g| g.until > now && !(g.device == device && g.port == port));
        if !open {
            return Ok(0);
        }
        if !running {
            return Err(format!("{session} does not run on this machine (any more): its links open nothing"));
        }
        let until = now + OPEN_FOR;
        grants.push(Grant { device, session: session.to_string(), port, until });
        Ok(until)
    }

    /// The open port `port` of `device`, if it is.
    pub fn find(&self, device: EndpointId, port: u16, now: u64) -> Option<Grant> {
        self.lock().iter().find(|g| g.device == device && g.port == port && g.until > now).cloned()
    }

    /// No more: its session ended.
    fn end(&self, grant: &Grant) {
        self.lock().retain(|g| g != grant);
    }
}

/// The loopback addresses that `host` names, IPv4 first; None: it names no
/// loopback, and the LAN rules hold (forward.rs).
pub fn addresses(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    let (v4, v6) = (SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port), SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port));
    match host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase().as_str() {
        "localhost" => Some(vec![v4, v6]),
        "127.0.0.1" => Some(vec![v4]),
        "::1" => Some(vec![v6]),
        _ => None,
    }
}

/// Whether manymux session `session` runs on this machine now.
pub async fn running(state: &State, session: &str) -> bool {
    let et_proto::TmuxStatus::Found(tmux) = crate::tmux::find(state.env()).await else { return false };
    crate::tmux::list_sessions(state.env(), &tmux).await.is_ok_and(|sessions| sessions.iter().any(|s| s.name == session))
}

/// `LocalPort { session, port, open }` from member `peer` of `kind`.
pub async fn serve(state: &State, (kind, peer): (Kind, EndpointId), session: &str, port: u16, open: bool) -> Response {
    let running = open && kind == Kind::Device && running(state, session).await;
    match state.local_ports().ask((kind, peer), (session, port, open), running, crate::config::now_secs()) {
        Ok(until) => Response::LocalPort { until },
        Err(e) => Response::Error(e),
    }
}

/// Ends when `grant` does: its hour, a close, another `LocalPort` for its
/// port, or the end of its session.
pub async fn ended(state: &State, grant: &Grant) {
    let mut n = 0;
    loop {
        tokio::time::sleep(RECHECK).await;
        if state.local_ports().find(grant.device, grant.port, crate::config::now_secs()).as_ref() != Some(grant) {
            return;
        }
        n += 1;
        if n % SESSION_EVERY == 0 && !running(state, &grant.session).await {
            state.local_ports().end(grant);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn a_device_opens_one_port_of_a_running_session_for_an_hour() {
        let grants = Grants::default();
        let (phone, tablet) = (id(1), id(2));
        assert_eq!(grants.ask((Kind::Device, phone), ("task-7", 5173, true), true, 100), Ok(100 + OPEN_FOR));
        assert_eq!(grants.find(phone, 5173, 101).map(|g| g.session), Some("task-7".to_string()));
        // Another device, another port: not open.
        assert_eq!(grants.find(tablet, 5173, 101), None);
        assert_eq!(grants.find(phone, 5174, 101), None);
        // After its hour: not open.
        assert_eq!(grants.find(phone, 5173, 100 + OPEN_FOR), None);
        // Closed.
        grants.ask((Kind::Device, phone), ("task-7", 5173, true), true, 200).unwrap();
        assert_eq!(grants.ask((Kind::Device, phone), ("task-7", 5173, false), false, 201), Ok(0));
        assert_eq!(grants.find(phone, 5173, 202), None);
    }

    #[test]
    fn a_machine_a_session_that_ended_or_no_port_opens_nothing() {
        let grants = Grants::default();
        let machine = grants.ask((Kind::Machine, id(3)), ("task-7", 5173, true), true, 100).unwrap_err();
        assert!(machine.contains("only the owner's phone or tablet"), "{machine}");
        let ended = grants.ask((Kind::Device, id(1)), ("task-7", 5173, true), false, 100).unwrap_err();
        assert!(ended.contains("does not run on this machine"), "{ended}");
        assert!(grants.ask((Kind::Device, id(1)), ("task-7", 0, true), true, 100).is_err());
        assert!(grants.ask((Kind::Device, id(1)), ("../x", 5173, true), true, 100).is_err());
        assert_eq!(grants.find(id(1), 5173, 101), None);
    }

    #[test]
    fn localhost_is_both_loopbacks_and_other_names_none() {
        let v4: SocketAddr = "127.0.0.1:5173".parse().unwrap();
        let v6: SocketAddr = "[::1]:5173".parse().unwrap();
        assert_eq!(addresses("localhost", 5173), Some(vec![v4, v6]));
        assert_eq!(addresses("LOCALHOST", 5173), Some(vec![v4, v6]));
        assert_eq!(addresses("127.0.0.1", 5173), Some(vec![v4]));
        assert_eq!(addresses("[::1]", 5173), Some(vec![v6]));
        assert_eq!(addresses("nas.local", 5173), None);
        assert_eq!(addresses("127.0.0.2", 5173), None, "only what the link says");
    }
}
