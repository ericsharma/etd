//! et-udp/1: UDP packets of a port forward, over iroh datagrams
//! (docs/PLAN-udp-forward.md §4.1, §4.2). Members only; no pairing here.
//!
//! - The client opens the connection and one bi-stream, the control stream.
//!   It carries [`Control`] frames both ways, framed as in et/1.
//! - A flow is one UDP "conversation": one source address at the client, one
//!   socket at the host. The client picks its number.
//! - Each QUIC datagram is a [`Header`], then a packet or a part of one.
use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};

pub const UDP_ALPN: &[u8] = b"et-udp/1";

/// `flow: u32`, `seq: u16`, `frag: u8`, big-endian.
pub const HEADER_LEN: usize = 7;

/// A packet goes in at most this many parts (4 bits in the header).
pub const MAX_PARTS: usize = 15;

/// postcard is positional: new variants go at the end.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Control {
    /// Client: open `flow` to `host:port` (UDP), as the host sees it.
    Open { flow: u32, host: String, port: u16 },
    /// Host: `flow` is open; datagrams may come.
    Opened { flow: u32 },
    /// Host: `flow` was not opened, and why.
    Refused { flow: u32, message: String },
    /// Either side: `flow` is closed (done, idle, or its socket failed).
    Close { flow: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub flow: u32,
    /// One higher for each packet of the flow in this direction; wraps.
    pub seq: u16,
    /// This part's place, from 0.
    pub index: u8,
    /// Parts in the packet, 1 to [`MAX_PARTS`].
    pub count: u8,
}

/// Splits one packet into datagrams of at most `max` bytes. `None`: it needs
/// more than [`MAX_PARTS`]. An empty packet is one datagram.
pub fn split(flow: u32, seq: u16, packet: &[u8], max: usize) -> Option<Vec<Bytes>> {
    let room = max.checked_sub(HEADER_LEN).filter(|r| *r > 0)?;
    let count = packet.len().div_ceil(room).max(1);
    if count > MAX_PARTS {
        return None;
    }
    let part = |index: usize| {
        let payload = &packet[index * room..packet.len().min((index + 1) * room)];
        let mut out = BytesMut::with_capacity(HEADER_LEN + payload.len());
        out.put_u32(flow);
        out.put_u16(seq);
        out.put_u8((index as u8) << 4 | count as u8);
        out.put_slice(payload);
        out.freeze()
    };
    Some((0..count).map(part).collect())
}

/// The header and the payload of a datagram. `None`: not a valid one.
pub fn parse(datagram: &Bytes) -> Option<(Header, Bytes)> {
    let head = datagram.get(..HEADER_LEN)?;
    let header = Header {
        flow: u32::from_be_bytes([head[0], head[1], head[2], head[3]]),
        seq: u16::from_be_bytes([head[4], head[5]]),
        index: head[6] >> 4,
        count: head[6] & 0x0f,
    };
    (header.index < header.count).then(|| (header, datagram.slice(HEADER_LEN..)))
}

/// Longest [`Control`] frame: a host name, or why a flow was refused.
pub const MAX_CONTROL: usize = 16 * 1024;

/// Incomplete packets that [`Join`] holds at most.
const SLOTS: usize = 8;
/// A packet this many numbers behind the newest does not become whole any
/// more. One further behind has a new number after a gap (or after 65535).
const LATE: u16 = 1024;

/// Puts the parts of one flow's packets together. Parts of several packets
/// can mix (often so over a relay); when too many are incomplete, the oldest
/// is dropped (UDP may lose packets).
#[derive(Debug, Default)]
pub struct Join {
    newest: u16,
    waiting: Vec<Waiting>,
}

#[derive(Debug)]
struct Waiting {
    seq: u16,
    parts: Vec<Option<Bytes>>,
}

impl Join {
    /// The whole packet, once its last missing part is here.
    pub fn push(&mut self, header: Header, payload: Bytes) -> Option<Bytes> {
        // Numbers wrap: an age is how far one is behind the newest.
        if self.newest.wrapping_sub(header.seq) >= LATE {
            self.newest = header.seq;
            self.waiting.retain(|w| header.seq.wrapping_sub(w.seq) < LATE);
        }
        if header.count == 1 {
            return Some(payload);
        }
        let count = usize::from(header.count);
        let at = match self.waiting.iter().position(|w| w.seq == header.seq) {
            Some(at) => at,
            None => {
                if self.waiting.len() == SLOTS {
                    let age = |seq: u16| self.newest.wrapping_sub(seq);
                    let oldest = (0..SLOTS).max_by_key(|&i| age(self.waiting[i].seq))?;
                    if age(header.seq) > age(self.waiting[oldest].seq) {
                        return None;
                    }
                    self.waiting.swap_remove(oldest);
                }
                self.waiting.push(Waiting { seq: header.seq, parts: vec![None; count] });
                self.waiting.len() - 1
            }
        };
        let parts = &mut self.waiting[at].parts;
        if parts.len() != count {
            *parts = vec![None; count];
        }
        *parts.get_mut(usize::from(header.index))? = Some(payload);
        if parts.iter().any(Option::is_none) {
            return None;
        }
        let mut packet = BytesMut::new();
        for part in self.waiting.swap_remove(at).parts.into_iter().flatten() {
            packet.put_slice(&part);
        }
        Some(packet.freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn join(join: &mut Join, datagram: &Bytes) -> Option<Bytes> {
        let (header, payload) = parse(datagram).unwrap();
        join.push(header, payload)
    }

    #[test]
    fn header_layout() {
        let parts = split(0x01020304, 0x0506, &[9; 30], HEADER_LEN + 20).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(&parts[0][..HEADER_LEN], [1, 2, 3, 4, 5, 6, 0x02]);
        assert_eq!(&parts[1][..HEADER_LEN], [1, 2, 3, 4, 5, 6, 0x12]);
        let (header, payload) = parse(&parts[1]).unwrap();
        assert_eq!(header, Header { flow: 0x01020304, seq: 0x0506, index: 1, count: 2 });
        assert_eq!(payload.len(), 10);
    }

    #[test]
    fn split_and_join_at_the_edges() {
        let max = 100;
        let room = max - HEADER_LEN;
        for (len, count) in [(0, 1), (1, 1), (room, 1), (room + 1, 2), (2 * room, 2), (MAX_PARTS * room, MAX_PARTS)] {
            let whole = packet(len);
            let mut parts = split(1, 7, &whole, max).unwrap();
            assert_eq!(parts.len(), count, "{len} bytes");
            assert!(parts.iter().all(|p| p.len() <= max));
            // Any order.
            parts.reverse();
            let mut state = Join::default();
            let (last, first) = parts.split_last().unwrap();
            assert!(first.iter().all(|p| join(&mut state, p).is_none()));
            assert_eq!(join(&mut state, last).unwrap(), whole, "{len} bytes");
        }
        assert!(split(1, 7, &packet(MAX_PARTS * room + 1), max).is_none(), "too many parts");
        assert!(split(1, 7, &[1], HEADER_LEN).is_none(), "no room");
    }

    /// Over a relay the parts of packets that follow each other mix.
    #[test]
    fn packets_whose_parts_mix_are_all_whole() {
        let packets: Vec<Vec<u8>> = (0..4u8).map(|salt| vec![salt; 150]).collect();
        // Over the end of the numbers too.
        for start in [1, u16::MAX - 1] {
            let parts: Vec<Vec<Bytes>> = (0u16..).zip(&packets).map(|(i, p)| split(1, start.wrapping_add(i), p, 100).unwrap()).collect();
            let mut state = Join::default();
            for part in &parts {
                assert!(join(&mut state, &part[0]).is_none());
            }
            // A whole packet between them changes nothing.
            assert_eq!(join(&mut state, &split(1, start.wrapping_add(4), b"x", 100).unwrap()[0]).unwrap(), &b"x"[..]);
            for (part, whole) in parts.iter().zip(&packets) {
                assert_eq!(join(&mut state, &part[1]).unwrap(), whole);
            }
        }
        // The same part twice does not complete a packet.
        let mut state = Join::default();
        let part = &split(1, 3, &packets[0], 100).unwrap();
        assert!(join(&mut state, &part[0]).is_none() && join(&mut state, &part[0]).is_none());
        assert_eq!(join(&mut state, &part[1]).unwrap(), packets[0]);
    }

    /// A late part of a packet that nothing completes takes no place from the
    /// newer ones, and never becomes part of a packet with its number later.
    #[test]
    fn late_and_old_parts_do_no_harm() {
        let whole = vec![7u8; 150];
        let parts = |seq: u16| split(1, seq, &whole, 100).unwrap();
        let mut state = Join::default();
        for seq in 10..10 + SLOTS as u16 {
            assert!(join(&mut state, &parts(seq)[0]).is_none());
        }
        assert!(join(&mut state, &parts(9)[1]).is_none(), "older than all that wait");
        for seq in 10..10 + SLOTS as u16 {
            assert_eq!(join(&mut state, &parts(seq)[1]).unwrap(), whole, "{seq}");
        }
        // Half a packet, then the numbers go round once.
        let old = split(1, 5, &[1u8; 150], 100).unwrap();
        assert!(join(&mut state, &old[0]).is_none());
        for seq in (6..=u16::MAX).chain(0..5) {
            assert!(join(&mut state, &split(1, seq, b"x", 100).unwrap()[0]).is_some());
        }
        assert!(join(&mut state, &parts(5)[1]).is_none(), "not with the old half");
        assert_eq!(join(&mut state, &parts(5)[0]).unwrap(), whole);
        // More than half of the numbers were lost: it goes on.
        assert!(join(&mut state, &parts(40_000)[0]).is_none());
        assert_eq!(join(&mut state, &parts(40_000)[1]).unwrap(), whole);
    }

    #[test]
    fn bad_datagrams() {
        assert!(parse(&Bytes::from_static(&[0; HEADER_LEN - 1])).is_none(), "short");
        assert!(parse(&Bytes::from_static(&[0, 0, 0, 1, 0, 0, 0x00])).is_none(), "no parts");
        assert!(parse(&Bytes::from_static(&[0, 0, 0, 1, 0, 0, 0x22])).is_none(), "part 2 of 0..2");
    }

    #[test]
    fn control_numbers() {
        let index = |c: &Control| postcard::to_allocvec(c).unwrap()[0];
        assert_eq!(index(&Control::Open { flow: 1, host: String::new(), port: 1 }), 0);
        assert_eq!(index(&Control::Opened { flow: 1 }), 1);
        assert_eq!(index(&Control::Refused { flow: 1, message: String::new() }), 2);
        assert_eq!(index(&Control::Close { flow: 1 }), 3);
    }
}
