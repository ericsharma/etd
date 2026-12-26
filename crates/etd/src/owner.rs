//! Whose process opened a TCP connection on this machine, from the kernel's
//! table of sockets. The proxy asks no password of its own user's browser
//! (`proxy.rs`): that user can read the password file anyway.
//!
//! - macOS: `sysctl net.inet.tcp.pcblist64`, what `netstat` reads; no root.
//! - Linux: `/proc/net/tcp` and `/proc/net/tcp6`.
//! - Elsewhere, or when the socket is gone: not known, so not this user's.
use std::net::{IpAddr, SocketAddr};

/// Whether the TCP connection from `client` to `server`, both ends on this
/// machine, was opened by a process of this user (etd's own).
pub fn same_user(client: SocketAddr, server: SocketAddr) -> bool {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    owner(client, server) == Some(unsafe { libc::geteuid() })
}

/// The uid of the socket whose local end is `client` and whose other end is
/// `server`.
#[cfg(target_os = "macos")]
fn owner(client: SocketAddr, server: SocketAddr) -> Option<u32> {
    let table = pcblist().ok()?;
    pcblist_owner(&table, client, server)
}

#[cfg(target_os = "linux")]
fn owner(client: SocketAddr, server: SocketAddr) -> Option<u32> {
    let file = if client.is_ipv4() { "/proc/net/tcp" } else { "/proc/net/tcp6" };
    proc_net_owner(&std::fs::read_to_string(file).ok()?, client, server)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn owner(_client: SocketAddr, _server: SocketAddr) -> Option<u32> {
    None
}

/// Where the fields are in a `struct xtcpcb64` (<netinet/tcp_var.h>, which
/// starts with its length and then a `struct xinpcb64`), all `pack(4)`;
/// measured with `offsetof` against the macOS SDK. Ports and addresses are
/// in network order.
#[cfg(target_os = "macos")]
mod xtcpcb64 {
    pub const FPORT: usize = 20;
    pub const LPORT: usize = 22;
    pub const VFLAG: usize = 96;
    /// 16 bytes each: an IPv6 address, or an IPv4 one in the last 4.
    pub const FADDR: usize = 100;
    pub const LADDR: usize = 116;
    /// `xi_socket.so_uid`.
    pub const UID: usize = 252;
    pub const MIN: usize = UID + 4;
    pub const INP_IPV4: u8 = 1;
    pub const INP_IPV6: u8 = 2;
    /// `sizeof(struct xinpgen)`: the list's head and its end.
    pub const XINPGEN: usize = 24;
}

/// The table: a `struct xinpgen`, a `struct xtcpcb64` for each TCP socket,
/// and another `xinpgen`. Each starts with its length.
#[cfg(target_os = "macos")]
fn pcblist() -> std::io::Result<Vec<u8>> {
    let name = c"net.inet.tcp.pcblist64";
    // Sockets made between the two calls make it longer: ask again.
    for _ in 0..3 {
        let mut len = 0usize;
        // SAFETY: a null buffer asks for the size only, into `len`.
        if unsafe { libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut table = vec![0u8; len + len / 4 + 4096];
        let mut got = table.len();
        // SAFETY: `table` has room for `got` bytes; the kernel writes at most that.
        if unsafe { libc::sysctlbyname(name.as_ptr(), table.as_mut_ptr().cast(), &mut got, std::ptr::null_mut(), 0) } == 0 {
            table.truncate(got);
            return Ok(table);
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOMEM) {
            return Err(e);
        }
    }
    Err(std::io::Error::from_raw_os_error(libc::ENOMEM))
}

#[cfg(target_os = "macos")]
fn pcblist_owner(table: &[u8], client: SocketAddr, server: SocketAddr) -> Option<u32> {
    use xtcpcb64::*;
    let u32_at = |at: usize| Some(u32::from_ne_bytes(table.get(at..at + 4)?.try_into().ok()?));
    let mut at = u32_at(0)? as usize;
    loop {
        let len = u32_at(at)? as usize;
        if len <= XINPGEN || len < MIN {
            return None;
        }
        let pcb = table.get(at..at + len)?;
        let port = |i: usize| u16::from_be_bytes([pcb[i], pcb[i + 1]]);
        let addr = |i: usize, want: IpAddr| match want {
            IpAddr::V4(ip) => pcb[VFLAG] & INP_IPV4 != 0 && pcb[i + 12..i + 16] == ip.octets(),
            IpAddr::V6(ip) => pcb[VFLAG] & INP_IPV6 != 0 && pcb[i..i + 16] == ip.octets(),
        };
        if port(LPORT) == client.port() && port(FPORT) == server.port() && addr(LADDR, client.ip()) && addr(FADDR, server.ip()) {
            return Some(u32::from_ne_bytes(pcb[UID..UID + 4].try_into().ok()?));
        }
        at += len;
    }
}

/// The uid column of the line for that socket in `/proc/net/tcp{,6}`.
#[cfg(any(target_os = "linux", test))]
fn proc_net_owner(table: &str, client: SocketAddr, server: SocketAddr) -> Option<u32> {
    let same = |a: Option<SocketAddr>, b: SocketAddr| a.is_some_and(|a| a.ip() == b.ip() && a.port() == b.port());
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() > 7 && same(proc_net_addr(fields[1]), client) && same(proc_net_addr(fields[2]), server) {
            fields[7].parse().ok()
        } else {
            None
        }
    })
}

/// `0100007F:1F90`: the address as the kernel prints it, each 32-bit word
/// as this machine holds it in memory, then the port.
#[cfg(any(target_os = "linux", test))]
fn proc_net_addr(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let mut bytes = Vec::with_capacity(16);
    for word in ip.as_bytes().chunks(8) {
        bytes.extend_from_slice(&u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok()?.to_ne_bytes());
    }
    let ip = match bytes.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
        16 => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
        _ => return None,
    };
    Some(SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener, TcpStream};

    #[test]
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn a_connection_from_this_user_is_its_own() {
        for ip in [IpAddr::from(Ipv4Addr::LOCALHOST), Ipv6Addr::LOCALHOST.into()] {
            let Ok(listener) = TcpListener::bind((ip, 0)) else { continue };
            let server = listener.local_addr().unwrap();
            let tcp = TcpStream::connect(server).unwrap();
            let _accepted = listener.accept().unwrap();
            let client = tcp.local_addr().unwrap();
            assert!(same_user(client, server), "{client} → {server}");
            // Only that socket: no connection from `client` to another port.
            assert!(!same_user(client, SocketAddr::new(ip, server.port().wrapping_add(1))));
        }
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn reads_the_uid_from_proc_net_tcp() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 31337 1 0 100 0 0 10 0
   1: 0100007F:D431 0100007F:1F90 01 00000000:00000000 00:00000000 00000000  1001        0 31338 1 0 20 4 30 10 -1
   2: 0100007F:1F90 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 31339 1 0 20 4 30 10 -1";
        let (client, server) = ("127.0.0.1:54321".parse().unwrap(), "127.0.0.1:8080".parse().unwrap());
        assert_eq!(proc_net_owner(tcp, client, server), Some(1001), "the client's socket, not the proxy's");
        assert_eq!(proc_net_owner(tcp, server, "127.0.0.1:1".parse().unwrap()), None);
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:D431 00000000000000000000000001000000:1F90 01 00000000:00000000 00:00000000 00000000   501        0 4 1 0 20 4 30 10 -1";
        assert_eq!(proc_net_owner(tcp6, "[::1]:54321".parse().unwrap(), "[::1]:8080".parse().unwrap()), Some(501));
        assert_eq!(proc_net_addr("0100007F:zz"), None);
    }
}
