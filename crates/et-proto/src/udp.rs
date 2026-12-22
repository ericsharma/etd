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

/// Puts the parts of one flow's packets together. Holds one incomplete
/// packet: a part of another packet drops it (UDP may lose packets).
#[derive(Debug, Default)]
pub struct Join {
    seq: u16,
    parts: Vec<Option<Bytes>>,
}

impl Join {
    /// The whole packet, once its last missing part is here.
    pub fn push(&mut self, header: Header, payload: Bytes) -> Option<Bytes> {
        if header.count == 1 {
            return Some(payload);
        }
        if self.seq != header.seq || self.parts.len() != usize::from(header.count) {
            self.seq = header.seq;
            self.parts = vec![None; usize::from(header.count)];
        }
        *self.parts.get_mut(usize::from(header.index))? = Some(payload);
        if self.parts.iter().any(Option::is_none) {
            return None;
        }
        let mut packet = BytesMut::new();
        for part in std::mem::take(&mut self.parts).into_iter().flatten() {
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

    #[test]
    fn a_new_packet_drops_the_incomplete_one() {
        let (a, b) = (packet(150), vec![7; 150]);
        let first = split(1, 1, &a, 100).unwrap();
        let second = split(1, 2, &b, 100).unwrap();
        let mut state = Join::default();
        assert!(join(&mut state, &first[0]).is_none());
        assert!(join(&mut state, &second[0]).is_none());
        assert_eq!(join(&mut state, &second[1]).unwrap(), b);
        assert!(join(&mut state, &first[1]).is_none(), "its first part is gone");
        // The same part twice does not complete a packet.
        let third = split(1, 3, &a, 100).unwrap();
        assert!(join(&mut state, &third[0]).is_none());
        assert!(join(&mut state, &third[0]).is_none());
        // A whole packet between two parts does not disturb them.
        assert_eq!(join(&mut state, &split(1, 4, b"x", 100).unwrap()[0]).unwrap(), &b"x"[..]);
        assert_eq!(join(&mut state, &third[1]).unwrap(), a);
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
