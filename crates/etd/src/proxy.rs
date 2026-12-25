//! `etd proxy`: an HTTP proxy on this machine that reaches the LAN of another
//! member through its `Connect` (et-ios docs/PLAN-lan.md). The computers' way
//! in to LAN web pages; the phone's is the app's Browser. Off unless
//! `ETD_PROXY` is a listen address (`127.0.0.1:8080`) and `ETD_PROXY_VIA`
//! names the machine that forwards (`trigkey`).
//!
//! - `CONNECT host:port`: a tunnel (https).
//! - `GET http://host/…`: the request goes on with its path only, and with
//!   `Connection: close`: one request per connection, so the browser's next
//!   request may go to another host.
//! - `GET /proxy.pac`: the proxy auto-config file. `*.local` names, and the
//!   networks in `ETD_PROXY_ROUTE`, go through etd; everything else DIRECT.
//!   Not 192.168.0.x by default: a café's Wi-Fi often uses it too.
//!
//! At home, a `.local` name this machine resolves itself (mDNS answers on its
//! own network) is opened directly, with no password: then the proxy gives
//! nothing the LAN does not already give. The PAC file stays the same on
//! every network; the proxy decides per request. One lost mDNS answer does
//! not ask for the password: the name's last good address is tried (`Good`).
//!
//! The way through the via machine needs `Proxy-Authorization: Basic` for
//! user `etd` and the password in `<state>/proxy-password` (made at the first
//! start, mode 0600): every user of the machine can reach a loopback port.
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV6};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context};
use iroh::endpoint::{RecvStream, SendStream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};

use crate::config::{self, Paths};
use crate::server::State;

const MAX_HEAD: usize = 16 * 1024;
/// mDNS answers on the home network in milliseconds (asked for one address
/// family, see `lookup`). Away, macOS waits seconds before it gives up on a
/// `.local` name; the proxy does not.
const LOOKUP: Duration = Duration::from_millis(800);
const CONNECT: Duration = Duration::from_secs(1);
/// After a name did not resolve here, do not look it up again for this long
/// (or until a late answer comes): a page's many requests pay the wait once.
const MISS: Duration = Duration::from_secs(15);
/// How long after the resolver last gave it a name's address is still tried
/// when a lookup gets no answer.
const GOOD: Duration = Duration::from_secs(60 * 60);

/// The system's resolver, for one address family. Blocks. Tests use their own.
type Resolve = fn(&str, u16, libc::c_int) -> anyhow::Result<Vec<SocketAddr>>;

/// Where a name was last reached. Another network can have a stranger's
/// machine at the same address, and a browser would send it the name's
/// cookies. So it counts for `GOOD` only, and only while this machine still
/// has the address it had then.
#[derive(Debug, Clone, Copy)]
struct Good {
    /// Its port is that of the request then; only the address counts.
    at: SocketAddr,
    /// This machine's own address on that connection.
    from: IpAddr,
    /// When the resolver gave it. The wall clock: `Instant` stands still
    /// while a laptop sleeps, on its way to another network.
    seen: SystemTime,
}

/// Listen address, forwarding machine, extra PAC networks.
type Settings = (SocketAddr, String, Vec<(Ipv4Addr, u8)>);
pub const USER: &str = "etd";

#[derive(Debug)]
pub struct Proxy {
    pub listen: SocketAddr,
    /// The machine whose etd opens the LAN connections.
    pub via: String,
    /// Extra IPv4 networks for the PAC file, besides `*.local`.
    pub routes: Vec<(Ipv4Addr, u8)>,
    password: String,
    /// Names opened directly when this machine resolves them: `.local`.
    direct_suffix: String,
    /// Names that did not resolve here, and when.
    misses: Arc<Mutex<HashMap<String, Instant>>>,
    /// Names opened directly, and where.
    good: Mutex<HashMap<String, Good>>,
    resolve: Resolve,
}

impl Proxy {
    /// `ETD_PROXY`, `ETD_PROXY_VIA`, `ETD_PROXY_ROUTE`. None: off (or a
    /// setting is wrong, which is logged).
    pub fn from_env(paths: &Paths) -> Option<Self> {
        let listen = std::env::var("ETD_PROXY").ok().filter(|v| !v.trim().is_empty())?;
        let via = std::env::var("ETD_PROXY_VIA").unwrap_or_default();
        let routes = std::env::var("ETD_PROXY_ROUTE").unwrap_or_default();
        match Self::new(&listen, &via, &routes, paths) {
            Ok(proxy) => Some(proxy),
            Err(e) => {
                warn!("proxy: {e:#}; the proxy is off");
                None
            }
        }
    }

    /// A proxy from its settings; makes the password file at the first call.
    pub fn new(listen: &str, via: &str, routes: &str, paths: &Paths) -> anyhow::Result<Self> {
        let (listen, via, routes) = Self::parse(listen, via, routes)?;
        let password = password(paths).context("password")?;
        Ok(Self::with(listen, via, routes, password))
    }

    fn with(listen: SocketAddr, via: String, routes: Vec<(Ipv4Addr, u8)>, password: String) -> Self {
        Self {
            listen,
            via,
            routes,
            password,
            direct_suffix: ".local".into(),
            misses: Arc::default(),
            good: Mutex::default(),
            resolve: lookup_blocking,
        }
    }

    /// Open names that end in `suffix` directly when they resolve here, in
    /// place of `.local`. For tests: `localhost` resolves without mDNS.
    pub fn direct_suffix(mut self, suffix: &str) -> Self {
        self.direct_suffix = suffix.to_ascii_lowercase();
        self
    }

    /// A LAN connection made by this machine itself, when `host` is a
    /// `.local` name it resolves and reaches (at home). None: go through the
    /// via machine.
    async fn direct(&self, host: &str, port: u16) -> Option<TcpStream> {
        let name = host.trim_end_matches('.').to_ascii_lowercase();
        if !name.ends_with(&self.direct_suffix) {
            return None;
        }
        let missed = {
            let mut misses = self.misses.lock().unwrap();
            misses.retain(|_, at| at.elapsed() < MISS);
            misses.contains_key(&name)
        };
        let addrs = if missed { Vec::new() } else { self.lookup(&name, port).await };
        for addr in &addrs {
            match connect(&name, *addr).await {
                Ok(tcp) => {
                    debug!("proxy: {name}:{port} directly at {addr}");
                    if let Ok(from) = tcp.local_addr() {
                        self.good.lock().unwrap().insert(name, Good { at: *addr, from: from.ip(), seen: SystemTime::now() });
                    }
                    return Some(tcp);
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => self.miss(&name),
                // Refused, for example: that costs no wait, and the name did
                // resolve, so the next request (or port) tries again.
                Err(_) => {}
            }
        }
        self.last_good(&name, port, &addrs).await
    }

    fn miss(&self, name: &str) {
        self.misses.lock().unwrap().insert(name.to_string(), Instant::now());
    }

    /// The addresses of `name`: IPv4 first, IPv6 only if it has none. No
    /// answer: a miss is kept, and a late answer ends it.
    async fn lookup(&self, name: &str, port: u16) -> Vec<SocketAddr> {
        for family in [libc::AF_INET, libc::AF_INET6] {
            let (resolve, asked) = (self.resolve, name.to_string());
            let mut answer = tokio::task::spawn_blocking(move || resolve(&asked, port, family));
            match tokio::time::timeout(LOOKUP, &mut answer).await {
                Ok(Ok(Ok(addrs))) if !addrs.is_empty() => return addrs,
                Ok(Ok(Ok(_))) => debug!("proxy: look up {name} (family {family}): no address"),
                Ok(Ok(Err(e))) => debug!("proxy: look up {name} (family {family}): {e}"),
                Ok(Err(e)) => debug!("proxy: look up {name} (family {family}): {e}"),
                // The other family would only add to the wait.
                Err(_) => {
                    debug!("proxy: look up {name} (family {family}): no answer in {LOOKUP:?}");
                    self.miss(name);
                    let (misses, name) = (self.misses.clone(), name.to_string());
                    tokio::spawn(async move {
                        if matches!(answer.await, Ok(Ok(addrs)) if !addrs.is_empty()) {
                            debug!("proxy: look up {name}: a late answer; look it up again");
                            misses.lock().unwrap().remove(&name);
                        }
                    });
                    return Vec::new();
                }
            }
        }
        self.miss(name);
        Vec::new()
    }

    /// A connection to the address where `name` was last reached, when the
    /// lookup gave none that answers (`tried`). See `Good` for its limits.
    async fn last_good(&self, name: &str, port: u16, tried: &[SocketAddr]) -> Option<TcpStream> {
        let good = {
            let mut good = self.good.lock().unwrap();
            // A clock set back gives no age: too old.
            good.retain(|_, g| g.seen.elapsed().is_ok_and(|age| age < GOOD));
            *good.get(name)?
        };
        let mut addr = good.at;
        addr.set_port(port);
        if tried.contains(&addr) {
            return None;
        }
        match connect(name, addr).await {
            Ok(tcp) if tcp.local_addr().is_ok_and(|a| a.ip() == good.from) => {
                debug!("proxy: {name}:{port} directly at its last good address {addr}");
                return Some(tcp);
            }
            Ok(_) => debug!("proxy: {name}: this machine's address is no longer {}: another network", good.from),
            // Refused, for example: fast, and another port may still answer.
            Err(e) if e.kind() != std::io::ErrorKind::TimedOut => return None,
            Err(_) => {}
        }
        // Not kept: the next request must not wait for it again.
        self.good.lock().unwrap().remove(name);
        None
    }

    fn parse(listen: &str, via: &str, routes: &str) -> anyhow::Result<Settings> {
        let listen: SocketAddr = listen.trim().parse().context("ETD_PROXY: expected an address like 127.0.0.1:8080")?;
        let via = via.trim();
        if via.is_empty() {
            bail!("ETD_PROXY_VIA: name the machine that forwards (e.g. trigkey)");
        }
        let mut nets = Vec::new();
        for net in routes.split([',', ' ']).filter(|n| !n.is_empty()) {
            let (ip, prefix) = net.split_once('/').with_context(|| format!("ETD_PROXY_ROUTE: {net}: expected a.b.c.d/n"))?;
            let prefix: u8 = prefix.parse().ok().filter(|p| *p <= 32).with_context(|| format!("ETD_PROXY_ROUTE: {net}: bad prefix"))?;
            nets.push((ip.parse().with_context(|| format!("ETD_PROXY_ROUTE: {net}: bad address"))?, prefix));
        }
        Ok((listen, via.to_string(), nets))
    }

    /// The proxy auto-config file browsers and macOS read.
    pub fn pac(&self) -> String {
        let proxy = format!("PROXY {}", self.listen);
        let mut lines = vec![format!("  if (dnsDomainIs(host, \".local\")) return \"{proxy}\";")];
        for (ip, prefix) in &self.routes {
            let mask = if *prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(*prefix)) };
            lines.push(format!("  if (isInNet(host, \"{ip}\", \"{}\")) return \"{proxy}\";", Ipv4Addr::from(mask)));
        }
        format!("function FindProxyForURL(url, host) {{\n{}\n  return \"DIRECT\";\n}}\n", lines.join("\n"))
    }

    /// One line for `etd status`.
    pub fn describe(&self, paths: &Paths) -> String {
        format!(
            "{} via {} (auto-config http://{}/proxy.pac; user {USER}, password in {})",
            self.listen,
            self.via,
            self.listen,
            paths.proxy_password().display()
        )
    }

    fn authorized(&self, header: Option<&str>) -> bool {
        let Some(value) = header.and_then(|h| h.strip_prefix("Basic ")) else { return false };
        let Ok(decoded) = data_encoding::BASE64.decode(value.trim().as_bytes()) else { return false };
        let want = format!("{USER}:{}", self.password);
        // Compare every byte: the time taken does not tell how much matched.
        decoded.len() == want.len() && decoded.iter().zip(want.as_bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }
}

/// Connects to `addr`, `name`'s address, within `CONNECT`.
async fn connect(name: &str, addr: SocketAddr) -> std::io::Result<TcpStream> {
    let out = match tokio::time::timeout(CONNECT, TcpStream::connect(addr)).await {
        Ok(out) => out,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("no answer in {CONNECT:?}"))),
    };
    if let Err(e) = &out {
        debug!("proxy: connect {name} at {addr}: {e}");
    }
    out
}

/// The addresses of `name` in one family (`AF_INET`, `AF_INET6`), from the
/// system's resolver. Not `lookup_host`, which asks for
/// both at once: macOS then holds a `.local` name's IPv4 address back for
/// about 5 s while it waits for an IPv6 one that most LAN hosts do not have.
fn lookup_blocking(name: &str, port: u16, family: libc::c_int) -> anyhow::Result<Vec<SocketAddr>> {
    let name = std::ffi::CString::new(name)?;
    // SAFETY: all zeros is a valid `addrinfo`: no flags, null pointers.
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = family;
    hints.ai_socktype = libc::SOCK_STREAM;
    let mut list: *mut libc::addrinfo = std::ptr::null_mut();
    // SAFETY: `name` ends in NUL, and `hints` and `list` outlive the call.
    let code = unsafe { libc::getaddrinfo(name.as_ptr(), std::ptr::null(), &hints, &mut list) };
    if code != 0 {
        // SAFETY: `gai_strerror` returns a static string for every code.
        bail!("{}", unsafe { std::ffi::CStr::from_ptr(libc::gai_strerror(code)) }.to_string_lossy());
    }
    let mut addrs = Vec::new();
    let mut at = list;
    while !at.is_null() {
        // SAFETY: `at` is an entry of the list, which is freed only below.
        // `ai_addr` has the type its `ai_family` names; it is read unaligned.
        unsafe {
            let info = &*at;
            if !info.ai_addr.is_null() {
                match info.ai_family {
                    libc::AF_INET => {
                        let sa = info.ai_addr.cast::<libc::sockaddr_in>().read_unaligned();
                        let ip = Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                        addrs.push(SocketAddr::from((ip, port)));
                    }
                    libc::AF_INET6 => {
                        let sa = info.ai_addr.cast::<libc::sockaddr_in6>().read_unaligned();
                        // The scope: a link-local address needs its interface.
                        addrs.push(SocketAddrV6::new(sa.sin6_addr.s6_addr.into(), port, 0, sa.sin6_scope_id).into());
                    }
                    _ => {}
                }
            }
            at = info.ai_next;
        }
    }
    // SAFETY: `list` came from a successful `getaddrinfo`; nothing uses it now.
    unsafe { libc::freeaddrinfo(list) };
    Ok(addrs)
}

/// The proxy password, made at the first start (`<state>/proxy-password`, 0600).
fn password(paths: &Paths) -> anyhow::Result<String> {
    let file = paths.proxy_password();
    if let Some(bytes) = config::read_secret(&file)? {
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        if !text.is_empty() {
            return Ok(text);
        }
    }
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    let password = data_encoding::HEXLOWER.encode(&bytes);
    et_proto::private::write(&file, password.as_bytes())?;
    Ok(password)
}

/// Serves the proxy until the daemon stops.
pub async fn run(proxy: Arc<Proxy>, state: Arc<State>) {
    match TcpListener::bind(proxy.listen).await {
        Ok(listener) => {
            info!("proxy: {}", proxy.describe(state.paths()));
            serve(proxy, state, listener).await
        }
        Err(e) => warn!("proxy: listen on {}: {e}; the proxy is off", proxy.listen),
    }
}

/// Serves the proxy on `listener` (tests bind their own port).
pub async fn serve(proxy: Arc<Proxy>, state: Arc<State>, listener: TcpListener) {
    loop {
        let (tcp, _) = crate::local::accepted("proxy", || listener.accept()).await;
        let (proxy, state) = (proxy.clone(), state.clone());
        tokio::spawn(async move {
            if let Err(e) = client(&proxy, &state, tcp).await {
                debug!("proxy: {e:#}");
            }
        });
    }
}

/// A request head: the request line, the headers as they came, and any
/// bytes read after the blank line.
struct Head {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
    rest: Vec<u8>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

async fn read_head(tcp: &mut TcpStream) -> anyhow::Result<Head> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let end = loop {
        let n = tcp.read(&mut chunk).await?;
        if n == 0 {
            bail!("closed before the request head ended");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            bail!("request head over {MAX_HEAD} bytes");
        }
    };
    let text = std::str::from_utf8(&buf[..end]).context("request head is not UTF-8")?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, target, version) = match (first.next(), first.next(), first.next()) {
        (Some(m), Some(t), Some(v)) => (m.to_string(), t.to_string(), v.to_string()),
        _ => bail!("bad request line"),
    };
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Ok(Head { method, target, version, headers, rest: buf[end + 4..].to_vec() })
}

async fn reply(tcp: &mut TcpStream, status: &str, extra: &str, body: &str) -> anyhow::Result<()> {
    let text = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    tcp.write_all(text.as_bytes()).await?;
    Ok(())
}

/// `host:port` of a CONNECT target or of an absolute `http://` URL, and the
/// path to send on (None for CONNECT).
fn target(head: &Head) -> anyhow::Result<(String, u16, Option<String>)> {
    let split = |authority: &str, default: u16| -> anyhow::Result<(String, u16)> {
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => {
                Ok((host.trim_start_matches('[').trim_end_matches(']').to_string(), port.parse().context("bad port")?))
            }
            _ => Ok((authority.trim_start_matches('[').trim_end_matches(']').to_string(), default)),
        }
    };
    if head.method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split(&head.target, 443)?;
        return Ok((host, port, None));
    }
    let Some(rest) = head.target.strip_prefix("http://") else {
        bail!("only http:// URLs and CONNECT (for https) go through the proxy");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = split(authority, 80)?;
    Ok((host, port, Some(path)))
}

/// Opens a LAN connection through the forwarding machine (its `Connect`).
async fn open(state: &State, via: &str, host: &str, port: u16) -> anyhow::Result<(SendStream, RecvStream)> {
    let endpoint = state.endpoint();
    let id = crate::local::machine(state.paths(), endpoint.id(), via)?;
    let conn = state.connections().to(endpoint, id).await?;
    crate::forward::open_on(&conn, host, port).await.map_err(|e| anyhow::anyhow!("{via}: {e:#}"))
}

async fn client(proxy: &Proxy, state: &State, mut tcp: TcpStream) -> anyhow::Result<()> {
    let head = read_head(&mut tcp).await?;
    if head.target.starts_with('/') {
        return if head.method == "GET" && head.target.split('?').next() == Some("/proxy.pac") {
            reply(&mut tcp, "200 OK", "Content-Type: application/x-ns-proxy-autoconfig\r\n", &proxy.pac()).await
        } else {
            reply(&mut tcp, "404 Not Found", "", "etd proxy: only /proxy.pac is served here\n").await
        };
    }
    let (host, port, path) = match target(&head) {
        Ok(t) => t,
        Err(e) => return reply(&mut tcp, "400 Bad Request", "", &format!("etd proxy: {e:#}\n")).await,
    };
    // At home: this machine reaches the name itself, so no password.
    if let Some(mut lan) = proxy.direct(&host, port).await {
        match &path {
            None => tcp.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?,
            Some(path) => lan.write_all(request_head(&head, path).as_bytes()).await?,
        }
        if !head.rest.is_empty() {
            lan.write_all(&head.rest).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut lan).await;
        return Ok(());
    }
    if !proxy.authorized(head.header("Proxy-Authorization")) {
        return reply(&mut tcp, "407 Proxy Authentication Required", "Proxy-Authenticate: Basic realm=\"etd\"\r\n", "").await;
    }
    let (mut send, recv) = match open(state, &proxy.via, &host, port).await {
        Ok(streams) => streams,
        Err(e) => return reply(&mut tcp, "502 Bad Gateway", "", &format!("etd proxy: {e:#}\n")).await,
    };
    match path {
        None => tcp.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?,
        Some(path) => send.write_all(request_head(&head, &path).as_bytes()).await?,
    }
    if !head.rest.is_empty() {
        send.write_all(&head.rest).await?;
    }
    crate::forward::pump(tcp, send, recv, &format!("proxy {host}:{port}")).await;
    Ok(())
}

/// A plain http request as the LAN server gets it: the path only, no
/// `Proxy-*` headers, one request per connection.
fn request_head(head: &Head, path: &str) -> String {
    let mut out = format!("{} {path} {}\r\n", head.method, head.version);
    for (k, v) in &head.headers {
        let k_low = k.to_ascii_lowercase();
        if k_low.starts_with("proxy-") || k_low == "connection" || k_low == "keep-alive" {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxy(routes: &str) -> Proxy {
        let (listen, via, routes) = Proxy::parse("127.0.0.1:8080", "trigkey", routes).unwrap();
        Proxy::with(listen, via, routes, "secret".into())
    }

    async fn listener() -> TcpListener {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
    }

    /// A port that refuses while the sockets are kept: that of the client end
    /// of a connection. It never listens, and no other socket gets it.
    /// A dropped listener is not enough: a program that another test starts
    /// at that moment has a copy of it until its exec, and the port still
    /// answers. A bound socket that never listens is not either: macOS drops
    /// the SYN, so the connect waits and counts as a miss.
    fn refusing() -> ((std::net::TcpStream, std::net::TcpStream), u16) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let port = client.local_addr().unwrap().port();
        ((client, server), port)
    }

    #[tokio::test]
    async fn opens_only_local_names_directly() {
        let listener = listener().await;
        let port = listener.local_addr().unwrap().port();
        let p = proxy("").direct_suffix("localhost");
        assert!(p.direct("localhost", port).await.is_some(), "resolves and answers here");
        assert!(p.direct("127.0.0.1", port).await.is_none(), "an address is not a LAN name");
        assert!(proxy("").direct("localhost", port).await.is_none(), "not .local");
        let (_closed, closed_port) = refusing();
        assert!(p.direct("LocalHost.", closed_port).await.is_none(), "nothing listens there");
        assert!(!p.misses.lock().unwrap().contains_key("localhost"), "refused, but the name did resolve");
    }

    fn answers(_: &str, port: u16, _: libc::c_int) -> anyhow::Result<Vec<SocketAddr>> {
        Ok(vec![(Ipv4Addr::LOCALHOST, port).into()])
    }

    fn no_answer(_: &str, _: u16, _: libc::c_int) -> anyhow::Result<Vec<SocketAddr>> {
        std::thread::sleep(LOOKUP * 2);
        bail!("no answer")
    }

    fn late(name: &str, port: u16, family: libc::c_int) -> anyhow::Result<Vec<SocketAddr>> {
        std::thread::sleep(LOOKUP + Duration::from_millis(300));
        answers(name, port, family)
    }

    #[tokio::test]
    async fn a_lost_answer_opens_the_last_good_address() {
        let (web, other) = (listener().await, listener().await);
        let (port, other_port) = (web.local_addr().unwrap().port(), other.local_addr().unwrap().port());
        let mut p = proxy("");
        p.resolve = answers;
        assert!(p.direct("seerr.local", port).await.is_some());

        p.resolve = no_answer;
        assert!(p.direct("seerr.local", port).await.is_some(), "its last good address");
        assert!(p.misses.lock().unwrap().contains_key("seerr.local"), "the miss is kept");
        assert!(p.direct("adguard.local", port).await.is_none(), "never reached: no address to try");

        // While the miss is kept: at once (no lookup), and on any port.
        let start = Instant::now();
        assert!(p.direct("Seerr.local.", other_port).await.is_some());
        let (_closed, closed_port) = refusing();
        assert!(p.direct("seerr.local", closed_port).await.is_none(), "refused");
        assert!(p.direct("seerr.local", port).await.is_some(), "another port still opens");
        assert!(start.elapsed() < LOOKUP, "{:?}", start.elapsed());
    }

    #[tokio::test]
    async fn a_last_good_address_ends_with_time_and_network() {
        let web = listener().await;
        let port = web.local_addr().unwrap().port();
        let mut p = proxy("");
        p.resolve = no_answer;
        let good = Good { at: web.local_addr().unwrap(), from: Ipv4Addr::LOCALHOST.into(), seen: SystemTime::now() };
        let open = async |good: Good| {
            p.miss("seerr.local");
            p.good.lock().unwrap().insert("seerr.local".into(), good);
            let opened = p.direct("seerr.local", port).await.is_some();
            (opened, p.good.lock().unwrap().contains_key("seerr.local"))
        };
        assert_eq!(open(good).await, (true, true));
        assert_eq!(open(Good { seen: SystemTime::now() - GOOD, ..good }).await, (false, false), "too old");
        assert_eq!(open(Good { seen: SystemTime::now() + GOOD, ..good }).await, (false, false), "the clock was set back");
        let elsewhere = Good { from: "192.168.0.23".parse().unwrap(), ..good };
        assert_eq!(open(elsewhere).await, (false, false), "another network");
    }

    #[tokio::test]
    async fn a_late_answer_ends_the_miss() {
        let web = listener().await;
        let port = web.local_addr().unwrap().port();
        let mut p = proxy("");
        p.resolve = late;
        assert!(p.direct("seerr.local", port).await.is_none(), "nothing in time, no last good address");
        assert!(p.misses.lock().unwrap().contains_key("seerr.local"));
        tokio::time::sleep(Duration::from_millis(800)).await;
        p.resolve = answers;
        assert!(p.direct("seerr.local", port).await.is_some(), "looked up again, before MISS is over");
    }

    #[test]
    fn looks_up_one_family() {
        let v4 = lookup_blocking("localhost", 80, libc::AF_INET).unwrap();
        assert!(v4.contains(&"127.0.0.1:80".parse().unwrap()), "{v4:?}");
        assert!(v4.iter().all(SocketAddr::is_ipv4), "{v4:?}");
        assert_eq!(lookup_blocking("::1", 80, libc::AF_INET6).unwrap(), vec!["[::1]:80".parse().unwrap()]);
        assert!(lookup_blocking("::1", 80, libc::AF_INET).is_err(), "no IPv4 address");
        assert!(lookup_blocking("a\0b", 80, libc::AF_INET).is_err());
    }

    #[test]
    fn parses_settings() {
        assert!(Proxy::parse("127.0.0.1:8080", "", "").is_err(), "needs a machine");
        assert!(Proxy::parse("localhost", "trigkey", "").is_err(), "needs an address");
        assert!(Proxy::parse("127.0.0.1:8080", "trigkey", "10.0.0.0/33").is_err());
        assert_eq!(proxy("192.168.0.0/24").routes, vec![("192.168.0.0".parse().unwrap(), 24)]);
    }

    #[test]
    fn pac_routes_local_names_and_listed_networks_only() {
        let pac = proxy("192.168.0.0/24").pac();
        assert!(pac.contains("dnsDomainIs(host, \".local\")) return \"PROXY 127.0.0.1:8080\""), "{pac}");
        assert!(pac.contains("isInNet(host, \"192.168.0.0\", \"255.255.255.0\")"), "{pac}");
        assert!(pac.trim_end().ends_with("return \"DIRECT\";\n}"), "{pac}");
        assert!(!proxy("").pac().contains("isInNet"), "no network unless listed");
    }

    #[test]
    fn a_password_that_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path().into());
        let made = password(&paths).unwrap();
        assert_eq!(password(&paths).unwrap(), made);
        let file = paths.proxy_password();
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = password(&paths).unwrap_err();
        assert!(format!("{err:#}").contains("chmod 600"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), made, "not replaced");
    }

    #[test]
    fn checks_the_password() {
        let p = proxy("");
        let good = format!("Basic {}", data_encoding::BASE64.encode(b"etd:secret"));
        let bad = format!("Basic {}", data_encoding::BASE64.encode(b"etd:wrong!"));
        assert!(p.authorized(Some(&good)));
        assert!(!p.authorized(Some(&bad)));
        assert!(!p.authorized(None));
        assert!(!p.authorized(Some("Bearer x")));
    }

    #[test]
    fn targets() {
        let head = |method: &str, target: &str| Head {
            method: method.into(),
            target: target.into(),
            version: "HTTP/1.1".into(),
            headers: vec![],
            rest: vec![],
        };
        assert_eq!(target(&head("CONNECT", "seerr.local:443")).unwrap(), ("seerr.local".into(), 443, None));
        assert_eq!(target(&head("GET", "http://seerr.local/x?y=1")).unwrap(), ("seerr.local".into(), 80, Some("/x?y=1".into())));
        assert_eq!(target(&head("GET", "http://seerr.local:5055")).unwrap(), ("seerr.local".into(), 5055, Some("/".into())));
        assert_eq!(target(&head("CONNECT", "[fd00::1]:443")).unwrap(), ("fd00::1".into(), 443, None));
        assert!(target(&head("GET", "https://x/")).is_err(), "https only through CONNECT");
    }
}
