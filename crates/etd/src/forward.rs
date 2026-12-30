//! `Request::Connect`: a member of the network opens a TCP connection to a
//! LAN target through this machine, for LAN web pages in the app (et-ios
//! docs/PLAN-lan.md). Off unless `ETD_FORWARD` lists what may be reached.
//! The same rules say what UDP may reach (udp.rs).
//!
//! `ETD_FORWARD`: rules `host:port`, separated by commas or spaces. A rule is
//! for TCP; `udp/host:port` is for UDP. Neither opens the other.
//! - host: a name, with `*` for any run of characters (`*.local`, `*`), or
//!   an address or a network (`192.168.0.0/24`, `fd00::/8`);
//! - port: a number, a range (`47998-48000`) or `*`.
//!
//! Loopback, link-local, multicast and broadcast addresses are refused unless
//! a rule names the address itself (`127.0.0.1:5435`), or `localhost` for
//! loopback. Services bind to loopback on purpose; a wildcard such as `*:*` or
//! `*.local:*` must not open them, and neither must another name: who runs its
//! DNS chooses what it resolves to.
use std::net::{IpAddr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use et_proto::{read_frame, write_frame, Request, Response};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::EndpointId;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::debug;

use crate::server::State;

/// Name lookup, then each address: at most this long.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// No byte in either direction for this long closes the stream.
pub const IDLE: Duration = Duration::from_secs(600);
/// How often an open connection or flow checks that a rule still allows it.
const RECHECK: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    /// A name pattern, lower case; `*` matches any run of characters.
    Name(String),
    /// An address (prefix = its full length) or a network.
    Net(IpAddr, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    proto: Proto,
    host: Host,
    ports: RangeInclusive<u16>,
    text: String,
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Rule {
    pub fn proto(&self) -> Proto {
        self.proto
    }

    pub fn ports(&self) -> RangeInclusive<u16> {
        self.ports.clone()
    }

    fn covers(&self, proto: Proto, port: u16) -> bool {
        self.proto == proto && self.ports.contains(&port)
    }

    /// Opens `addr` though it is [`guarded`]: the rule is that one address, or
    /// `localhost` and `addr` is loopback. Another name can resolve to anything.
    fn opens_guarded(&self, addr: &IpAddr) -> bool {
        match &self.host {
            Host::Name(name) => name == "localhost" && addr.is_loopback(),
            Host::Net(ip, prefix) => ip == addr && u32::from(*prefix) == full_len(ip),
        }
    }
}

/// The rules in `text` (`ETD_FORWARD`). Empty: forwarding is off.
pub fn parse(text: &str) -> anyhow::Result<Vec<Rule>> {
    let mut rules = Vec::new();
    for word in text.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()) {
        let (proto, rest) = match word.strip_prefix("udp/") {
            Some(rest) => (Proto::Udp, rest),
            None => (Proto::Tcp, word),
        };
        let (host, port) = rest.rsplit_once(':').with_context(|| format!("{word}: expected host:port"))?;
        // `[fd00::]/8` and `[::1]`: the brackets only fence an IPv6 address.
        let host = host.replace(['[', ']'], "");
        let host = host.as_str();
        let number = |p: &str| p.parse::<u16>().with_context(|| format!("{word}: bad port"));
        let ports = match port.split_once('-') {
            _ if port == "*" => 0..=u16::MAX,
            Some((first, last)) => number(first)?..=number(last)?,
            None => number(port)?..=number(port)?,
        };
        if ports.is_empty() {
            bail!("{word}: the port range is backwards");
        }
        let host = match host.split_once('/') {
            Some((ip, prefix)) => {
                let ip: IpAddr = ip.parse().with_context(|| format!("{word}: bad address"))?;
                let prefix: u8 = prefix.parse().with_context(|| format!("{word}: bad prefix"))?;
                if u32::from(prefix) > full_len(&ip) {
                    bail!("{word}: prefix too long");
                }
                Host::Net(ip, prefix)
            }
            None => match host.parse::<IpAddr>() {
                Ok(ip) => Host::Net(ip, full_len(&ip) as u8),
                Err(_) if !host.is_empty() => Host::Name(host.to_ascii_lowercase()),
                Err(_) => bail!("{word}: empty host"),
            },
        };
        rules.push(Rule { proto, host, ports, text: word.to_string() });
    }
    Ok(rules)
}

/// `$ETD_FORWARD`. A rule that does not parse turns forwarding off (the
/// daemon still starts: it is the way in to this machine).
pub fn from_env() -> Vec<Rule> {
    let text = std::env::var("ETD_FORWARD").unwrap_or_default();
    match parse(&text) {
        Ok(rules) => rules,
        Err(e) => {
            tracing::error!("ETD_FORWARD: {e:#}; LAN forwarding is off");
            Vec::new()
        }
    }
}

/// The LAN web pages to offer (`ETD_LAN_BOOKMARKS`): `name=url` pairs,
/// separated by commas or new lines. An entry without `=` or with a URL that
/// is not http(s) is left out, with a warning.
pub fn parse_bookmarks(text: &str) -> Vec<et_proto::LanBookmark> {
    let mut out = Vec::new();
    for entry in text.split([',', '\n']).map(str::trim).filter(|e| !e.is_empty()) {
        match entry.split_once('=') {
            Some((name, url)) if url.trim().starts_with("http://") || url.trim().starts_with("https://") => {
                out.push(et_proto::LanBookmark { name: name.trim().into(), url: url.trim().into() });
            }
            _ => tracing::warn!("ETD_LAN_BOOKMARKS: left out {entry:?} (expected name=http(s)://…)"),
        }
    }
    out
}

fn full_len(ip: &IpAddr) -> u32 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

fn in_net(ip: &IpAddr, net: &IpAddr, prefix: u8) -> bool {
    let bits = |ip: &IpAddr| -> u128 {
        match ip {
            IpAddr::V4(v4) => u128::from(u32::from(*v4)) << 96,
            IpAddr::V6(v6) => u128::from(*v6),
        }
    };
    if ip.is_ipv4() != net.is_ipv4() || prefix == 0 {
        return ip.is_ipv4() == net.is_ipv4();
    }
    let mask = u128::MAX << (128 - u32::from(prefix));
    bits(ip) & mask == bits(net) & mask
}

/// `*` matches any run of characters (none too); case does not matter.
fn glob(pattern: &str, text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || !text[first.len()..].ends_with(last) || text.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(i) => rest = &rest[i + part.len()..],
            None => return false,
        }
    }
    true
}

/// Loopback, link-local, multicast, broadcast and the unspecified address:
/// only by a rule that [`Rule::opens_guarded`].
fn guarded(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || (v6.segments()[0] & 0xffc0) == 0xfe80
                // IPv4-mapped (::ffff:127.0.0.1) and the old IPv4-compatible
                // form (::127.0.0.1): as the IPv4 address.
                || v6.to_ipv4().is_some_and(|v4| guarded(&IpAddr::V4(v4)))
        }
    }
}

/// May `host:port` be reached at `addr`? `host` is what the member asked for.
fn allowed(rules: &[Rule], proto: Proto, host: &str, port: u16, addr: &IpAddr) -> bool {
    rules.iter().filter(|r| r.covers(proto, port)).any(|r| {
        let matches = match &r.host {
            Host::Name(pattern) => glob(pattern, host),
            Host::Net(net, prefix) => in_net(addr, net, *prefix),
        };
        matches && (!guarded(addr) || r.opens_guarded(addr))
    })
}

/// `host` without the brackets of an IPv6 address.
fn bare(host: &str) -> &str {
    host.trim_start_matches('[').trim_end_matches(']')
}

/// Asked again right before the answer: `etd expose off` can come while the
/// connection is being made.
pub(crate) fn still_allowed(state: &State, proto: Proto, host: &str, port: u16, addr: IpAddr) -> anyhow::Result<()> {
    if !allowed(&state.forward(), proto, bare(host), port, &addr) {
        bail!("{host}:{port} ({addr}) is not allowed any more");
    }
    Ok(())
}

/// Ends when no rule allows `host:port` at `addr` any more (`etd expose off`,
/// or another list): what is open there must close. TCP and UDP (udp.rs).
pub(crate) async fn withdrawn(state: &State, proto: Proto, host: &str, port: u16, addr: IpAddr) {
    while allowed(&state.forward_recent(), proto, bare(host), port, &addr) {
        tokio::time::sleep(RECHECK).await;
    }
}

/// The addresses of `host:port` this machine may connect to, best first.
pub async fn targets(rules: &[Rule], proto: Proto, host: &str, port: u16) -> anyhow::Result<Vec<SocketAddr>> {
    if rules.is_empty() {
        bail!("LAN forwarding is off on this machine (set ETD_FORWARD, or run `etd expose` there)");
    }
    let host = bare(host);
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((host, port)))
            .await
            .with_context(|| format!("look up {host}: timed out"))?
            .with_context(|| format!("look up {host}"))?
            .collect(),
    };
    let ok: Vec<SocketAddr> = addrs.iter().filter(|a| allowed(rules, proto, host, port, &a.ip())).copied().collect();
    if ok.is_empty() {
        let found: Vec<String> = addrs.iter().map(|a| a.ip().to_string()).collect();
        let udp = if proto == Proto::Udp { "udp/" } else { "" };
        bail!("{udp}{host}:{port} ({}) is not allowed by this machine's ETD_FORWARD or `etd expose`", found.join(", "));
    }
    Ok(ok)
}

async fn open(rules: &[Rule], host: &str, port: u16) -> anyhow::Result<TcpStream> {
    let mut last = None;
    for addr in targets(rules, Proto::Tcp, host, port).await? {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => last = Some(format!("{addr}: {e}")),
            Err(_) => last = Some(format!("{addr}: timed out")),
        }
    }
    bail!("connect {host}:{port}: {}", last.unwrap_or_default())
}

/// Asks the machine at the other end of `conn` for a TCP connection to
/// `host:port` (its `Connect`). Used by `etd proxy` and `etd forward`.
pub(crate) async fn open_on(conn: &Connection, host: &str, port: u16) -> anyhow::Result<(SendStream, RecvStream)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &Request::Connect { host: host.to_string(), port }).await?;
    match read_frame::<Response>(&mut recv).await? {
        Some(Response::Connected) => Ok((send, recv)),
        Some(Response::Error(e)) => bail!("{e}"),
        Some(other) => bail!("unexpected answer {other:?}"),
        None => bail!("no answer (its etd may be older than LAN forwarding)"),
    }
}

/// Serves one `Connect` from member `peer`: the answer, then bytes both ways
/// while a rule allows it. A port of this machine's loopback that the device
/// opened (loopback.rs) is its own way, while it is open.
pub(crate) async fn handle(
    state: &State,
    peer: EndpointId,
    host: String,
    port: u16,
    send: SendStream,
    recv: RecvStream,
) -> anyhow::Result<()> {
    if let Some(addrs) = crate::loopback::addresses(&host, port) {
        if let Some(grant) = state.local_ports().find(peer, port, crate::config::now_secs()) {
            return local(state, grant, &addrs, send, recv).await;
        }
    }
    lan(state, host, port, send, recv).await
}

/// `Connect` to `localhost:<port>` of a device that opened that port: IPv4,
/// then IPv6 (a server on ::1 only), until the port closes.
async fn local(
    state: &State,
    grant: crate::loopback::Grant,
    addrs: &[SocketAddr],
    mut send: SendStream,
    recv: RecvStream,
) -> anyhow::Result<()> {
    let port = grant.port;
    let mut tried = vec![];
    let mut tcp = None;
    for addr in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(open)) => {
                tcp = Some(open);
                break;
            }
            Ok(Err(e)) => tried.push(format!("{addr}: {e}")),
            Err(_) => tried.push(format!("{addr}: timed out")),
        }
    }
    let Some(tcp) = tcp else {
        let why = format!("nothing listens on localhost:{port} on this machine ({})", tried.join("; "));
        debug!("local: {why}");
        write_frame(&mut send, &Response::Error(why)).await?;
        send.finish()?;
        return Ok(());
    };
    write_frame(&mut send, &Response::Connected).await?;
    let label = format!("localhost:{port} of {}", grant.session);
    debug!("local: {label} opened");
    tokio::select! {
        _ = pump(tcp, send, recv, &label) => {}
        _ = crate::loopback::ended(state, &grant) => debug!("local: {label} closed: the port is not open any more"),
    }
    Ok(())
}

/// `Connect` by the LAN rules.
async fn lan(state: &State, host: String, port: u16, mut send: SendStream, recv: RecvStream) -> anyhow::Result<()> {
    let opened = open(&state.forward(), &host, port).await.and_then(|tcp| {
        let addr = tcp.peer_addr()?.ip();
        still_allowed(state, Proto::Tcp, &host, port, addr)?;
        Ok((addr, tcp))
    });
    let (addr, tcp) = match opened {
        Ok(opened) => opened,
        Err(e) => {
            debug!("connect {host}:{port}: {e:#}");
            write_frame(&mut send, &Response::Error(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    write_frame(&mut send, &Response::Connected).await?;
    let label = format!("{host}:{port}");
    debug!("lan: {label} opened");
    tokio::select! {
        _ = pump(tcp, send, recv, &label) => {}
        _ = withdrawn(state, Proto::Tcp, &host, port, addr) => debug!("lan: {label} no longer allowed, closed"),
    }
    Ok(())
}

/// Copies bytes both ways between `tcp` and an etd stream until either side
/// closes, or neither sends anything for `IDLE`. Used on both ends of a LAN
/// connection: here (to the LAN target) and by `etd proxy` (to the browser).
pub(crate) async fn pump(tcp: TcpStream, send: SendStream, recv: RecvStream, label: &str) {
    pump_until_idle(tcp, send, recv, label, IDLE).await
}

/// `pump` for any stream, with its own idle time (in whole seconds).
pub(crate) async fn pump_until_idle<W, R>(tcp: TcpStream, mut send: W, mut recv: R, label: &str, idle_time: Duration)
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    // Seconds since `start`: a change of the clock neither closes a connection
    // nor keeps it open.
    let start = Instant::now();
    let last = Arc::new(AtomicU64::new(0));
    let up = {
        let last = last.clone();
        async move {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n @ 1..) = recv.read(&mut buf).await {
                last.store(start.elapsed().as_secs(), Ordering::Relaxed);
                if tcp_write.write_all(&buf[..n]).await.is_err() {
                    return;
                }
            }
            let _ = tcp_write.shutdown().await;
        }
    };
    let down = {
        let last = last.clone();
        async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match tcp_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        last.store(start.elapsed().as_secs(), Ordering::Relaxed);
                        if send.write_all(&buf[..n]).await.is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = send.shutdown().await;
        }
    };
    let idle = async {
        loop {
            tokio::time::sleep(idle_time.min(Duration::from_secs(30))).await;
            if start.elapsed().as_secs().saturating_sub(last.load(Ordering::Relaxed)) >= idle_time.as_secs() {
                return;
            }
        }
    };
    tokio::select! {
        _ = async { tokio::join!(up, down) } => debug!("lan: {label} closed"),
        _ = idle => debug!("lan: {label} idle, closed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn parses_rules() {
        let rules = parse("*.local:*, 192.168.0.0/24:*  127.0.0.1:5435,[fd00::]/8:443").unwrap();
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].host, Host::Name("*.local".into()));
        assert_eq!(rules[0].ports, 0..=u16::MAX);
        assert!(rules.iter().all(|r| r.proto == Proto::Tcp));
        assert_eq!(rules[1].host, Host::Net(ip("192.168.0.0"), 24));
        assert_eq!(rules[2].host, Host::Net(ip("127.0.0.1"), 32));
        assert_eq!(rules[2].ports, 5435..=5435);
        assert_eq!(rules[3].host, Host::Net(ip("fd00::"), 8));
        assert!(parse("").unwrap().is_empty());
        for bad in
            ["nohost", "a.local:http", "10.0.0.0/33:*", ":80", "a:2-1", "a:1-", "a:-1", "a:1-2-3", "a:1-70000", "udp/:80", "udp/nohost"]
        {
            assert!(parse(bad).is_err(), "{bad} must not parse");
        }
    }

    #[test]
    fn udp_rules_and_port_ranges() {
        let rules = parse("127.0.0.1:47984,udp/127.0.0.1:47998-48000,udp/*.local:*,udp/[fd00::]/8:53").unwrap();
        assert_eq!(rules[1].proto, Proto::Udp);
        assert_eq!(rules[1].host, Host::Net(ip("127.0.0.1"), 32));
        assert_eq!(rules[1].ports, 47998..=48000);
        assert_eq!(rules[1].to_string(), "udp/127.0.0.1:47998-48000");
        assert_eq!(rules[3].host, Host::Net(ip("fd00::"), 8));
        let lo = ip("127.0.0.1");
        for (proto, port, ok) in [
            (Proto::Udp, 47997, false),
            (Proto::Udp, 47998, true),
            (Proto::Udp, 48000, true),
            (Proto::Udp, 48001, false),
            (Proto::Tcp, 47998, false),
            (Proto::Tcp, 47984, true),
            (Proto::Udp, 47984, false),
        ] {
            assert_eq!(allowed(&rules, proto, "127.0.0.1", port, &lo), ok, "{proto:?} {port}");
        }
        assert!(allowed(&rules, Proto::Udp, "tv.local", 9, &ip("192.168.0.9")));
        assert!(!allowed(&rules, Proto::Udp, "tv.local", 9, &lo), "a wildcard does not open loopback");
    }

    #[test]
    fn globs() {
        assert!(glob("*.local", "seerr.local"));
        assert!(glob("*.local", "SEERR.LOCAL"));
        assert!(!glob("*.local", "seerr.local.evil.com"));
        assert!(!glob("*.local", "local"));
        assert!(glob("*", "anything"));
        assert!(glob("a*b*c", "axxbyyc"));
        assert!(!glob("a*b*c", "axxc"));
        assert!(glob("exact.host", "exact.host"));
    }

    #[test]
    fn lan_by_wildcard_or_network() {
        let rules = parse("*.local:*,192.168.0.0/24:*").unwrap();
        assert!(allowed(&rules, Proto::Tcp, "seerr.local", 5055, &ip("192.168.0.51")));
        assert!(allowed(&rules, Proto::Tcp, "192.168.0.202", 3010, &ip("192.168.0.202")));
        assert!(!allowed(&rules, Proto::Tcp, "example.com", 443, &ip("93.184.215.14")));
        assert!(!allowed(&rules, Proto::Tcp, "10.0.0.5", 80, &ip("10.0.0.5")));
    }

    #[test]
    fn loopback_only_by_an_exact_rule() {
        let wild = parse("*:*,*.local:*,0.0.0.0/0:*").unwrap();
        for (host, addr) in [
            ("localhost", "127.0.0.1"),
            ("127.0.0.1", "127.0.0.1"),
            ("x.local", "127.0.0.1"),
            ("::1", "::1"),
            ("ll", "fe80::1"),
            ("ll4", "169.254.1.1"),
            ("m", "::ffff:127.0.0.1"),
            ("m-ll4", "::ffff:169.254.1.1"),
            ("0.0.0.0", "0.0.0.0"),
            ("::", "::"),
            ("::ffff:0.0.0.0", "::ffff:0.0.0.0"),
        ] {
            assert!(!allowed(&wild, Proto::Tcp, host, 80, &ip(addr)), "{host} {addr} must need an exact rule");
        }
        let exact = parse("127.0.0.1:5435,localhost:3000").unwrap();
        assert!(allowed(&exact, Proto::Tcp, "127.0.0.1", 5435, &ip("127.0.0.1")));
        assert!(!allowed(&exact, Proto::Tcp, "127.0.0.1", 5436, &ip("127.0.0.1")), "another port");
        assert!(allowed(&exact, Proto::Tcp, "localhost", 3000, &ip("127.0.0.1")));
    }

    /// A name's owner chooses what it resolves to (DNS rebinding).
    #[test]
    fn an_exact_name_does_not_open_guarded_addresses() {
        let rules = parse("rebind.example:80,udp/rebind.example:80,localhost:80").unwrap();
        for proto in [Proto::Tcp, Proto::Udp] {
            assert!(allowed(&rules, proto, "rebind.example", 80, &ip("192.168.0.9")));
            for addr in ["127.0.0.1", "169.254.169.254", "::1", "fe80::1", "::ffff:127.0.0.1", "0.0.0.0"] {
                assert!(!allowed(&rules, proto, "rebind.example", 80, &ip(addr)), "{proto:?} {addr}");
            }
        }
        assert!(allowed(&rules, Proto::Tcp, "localhost", 80, &ip("127.0.0.1")));
        assert!(allowed(&rules, Proto::Tcp, "localhost", 80, &ip("::1")));
        assert!(!allowed(&rules, Proto::Tcp, "localhost", 80, &ip("169.254.169.254")), "localhost is loopback only");
        let metadata = parse("169.254.169.254:80").unwrap();
        assert!(allowed(&metadata, Proto::Tcp, "169.254.169.254", 80, &ip("169.254.169.254")), "an address names itself");
    }

    #[test]
    fn a_wildcard_does_not_open_compatible_multicast_or_broadcast() {
        let wild = parse("*:80,0.0.0.0/0:80,[::]/0:80").unwrap();
        for addr in [
            "::127.0.0.1",
            "::169.254.169.254",
            "224.0.0.251",
            "255.255.255.255",
            "ff02::fb",
            "::ffff:224.0.0.251",
            "::ffff:255.255.255.255",
        ] {
            assert!(!allowed(&wild, Proto::Tcp, addr, 80, &ip(addr)), "{addr}");
        }
        assert!(allowed(&wild, Proto::Tcp, "::ffff:192.168.0.9", 80, &ip("::ffff:192.168.0.9")));
    }

    #[test]
    fn parses_bookmarks() {
        let marks = parse_bookmarks("Seerr=http://seerr.local, AdGuard Home = http://adguard.local\nbad, x=ftp://y");
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0], et_proto::LanBookmark { name: "Seerr".into(), url: "http://seerr.local".into() });
        assert_eq!(marks[1].name, "AdGuard Home");
    }

    #[tokio::test]
    async fn off_without_rules() {
        let err = targets(&[], Proto::Tcp, "seerr.local", 80).await.unwrap_err();
        assert!(format!("{err:#}").contains("off"), "{err:#}");
    }
}
