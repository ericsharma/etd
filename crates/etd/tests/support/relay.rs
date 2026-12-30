//! Test support: a relay in this process, and a DNS resolver that records
//! every name looked up (to prove that nothing contacts n0).
//!
//! The relay serves plain HTTP on localhost (iroh speaks `ws://` to an
//! `http://` relay URL): no certificates, no QUIC address discovery.
#![allow(dead_code)]
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use iroh::dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData};
use iroh::endpoint::Builder;
use iroh::{EndpointId, RelayUrl};
use iroh_relay::server::{
    Access, AccessControl, AllowAll, ClientRequest, ConnectionId, DynAccessControl, RelayConfig, Server, ServerConfig,
};
use n0_future::boxed::BoxFuture;
use tokio::net::TcpSocket;

/// A relay on localhost, until dropped.
pub struct Relay {
    pub url: RelayUrl,
    /// Bound to the relay's port and never listening: while the relay is
    /// stopped, a connection is refused, and no other program gets the port.
    port: TcpSocket,
    access: Arc<dyn DynAccessControl>,
    server: Option<Server>,
}

/// Refuses an id a second connection while it has one. A relay takes both and
/// sends what is for the id only to the newest: with this, the one that was
/// there first is always the one that gets it.
#[derive(Debug, Default)]
struct OneEach(Mutex<HashSet<EndpointId>>);

impl AccessControl for OneEach {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        match self.0.lock().unwrap().insert(request.endpoint_id()) {
            true => Access::Allow,
            false => Access::Deny { reason: Some("this id is connected".into()) },
        }
    }

    fn on_disconnect(&self, id: EndpointId, _: ConnectionId) {
        self.0.lock().unwrap().remove(&id);
    }
}

fn bound(addr: SocketAddr) -> TcpSocket {
    let socket = TcpSocket::new_v4().unwrap();
    // The relay and `Relay::port` share the port.
    socket.set_reuseport(true).unwrap();
    socket.bind(addr).unwrap();
    socket
}

async fn spawn(addr: SocketAddr, access: Arc<dyn DynAccessControl>) -> Server {
    let listener = bound(addr).listen(1024).unwrap().into_std().unwrap();
    let mut config = ServerConfig::default();
    let mut relay = RelayConfig::from_http_listener(listener).unwrap();
    relay.access = access;
    config.relay = Some(relay);
    Server::spawn(config).await.unwrap()
}

impl Relay {
    pub async fn start() -> Self {
        Self::start_with(Arc::new(AllowAll)).await
    }

    /// One that has at most one connection for each id.
    pub async fn start_one_each() -> Self {
        Self::start_with(Arc::<OneEach>::default()).await
    }

    async fn start_with(access: Arc<dyn DynAccessControl>) -> Self {
        let port = bound((Ipv4Addr::LOCALHOST, 0).into());
        let addr = port.local_addr().unwrap();
        let url = format!("http://{addr}").parse().unwrap();
        let server = Some(spawn(addr, access.clone()).await);
        Self { url, port, access, server }
    }

    /// Starts it again at the same URL after `stop`.
    pub async fn restart(&mut self) {
        if self.server.is_none() {
            self.server = Some(spawn(self.port.local_addr().unwrap(), self.access.clone()).await);
        }
    }

    /// Stops it: nobody is reached through it after this.
    pub async fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown().await.unwrap();
        }
    }
}

/// Answers localhost and IP literals; records every name it is asked.
#[derive(Debug, Clone, Default)]
pub struct Dns {
    seen: Arc<Mutex<Vec<String>>>,
}

impl Dns {
    pub fn resolver(&self) -> DnsResolver {
        DnsResolver::custom(self.clone())
    }

    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// Names in n0's domain that were looked up.
    pub fn n0(&self) -> Vec<String> {
        self.seen().into_iter().filter(|h| et_proto::relays::is_n0_host(h)).collect()
    }

    fn ip(&self, host: &str) -> Option<IpAddr> {
        self.seen.lock().unwrap().push(host.to_string());
        if host.trim_end_matches('.') == "localhost" {
            return Some(Ipv4Addr::LOCALHOST.into());
        }
        host.trim_matches(|c| c == '[' || c == ']').parse().ok()
    }
}

impl Resolver for Dns {
    fn lookup_ipv4(&self, host: String) -> BoxFuture<Result<BoxIter<Ipv4Addr>, DnsError>> {
        let found: Vec<Ipv4Addr> = match self.ip(&host) {
            Some(IpAddr::V4(ip)) => vec![ip],
            _ => vec![],
        };
        Box::pin(async move { Ok(Box::new(found.into_iter()) as BoxIter<Ipv4Addr>) })
    }

    fn lookup_ipv6(&self, host: String) -> BoxFuture<Result<BoxIter<Ipv6Addr>, DnsError>> {
        let found: Vec<Ipv6Addr> = match self.ip(&host) {
            Some(IpAddr::V6(ip)) => vec![ip],
            _ => vec![],
        };
        Box::pin(async move { Ok(Box::new(found.into_iter()) as BoxIter<Ipv6Addr>) })
    }

    fn lookup_txt(&self, host: String) -> BoxFuture<Result<BoxIter<TxtRecordData>, DnsError>> {
        self.seen.lock().unwrap().push(host);
        Box::pin(async move { Ok(Box::new(std::iter::empty()) as BoxIter<TxtRecordData>) })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(self.clone())
    }
}

/// etd's endpoint builder for `relays` (as `etd` and `Link::start` make
/// it), with every DNS lookup going to `dns`.
pub fn builder(relays: &[RelayUrl], dns: &Dns) -> Builder {
    et_proto::relays::builder(relays).dns_resolver(dns.resolver())
}
