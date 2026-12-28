//! Cast Streaming's packets: a frame (a picture as it was encoded, ten
//! milliseconds of sound) enciphered whole, then cut into packets that
//! each fit the network's, over UDP. Each has RTP's header and Cast's
//! after it: which frame it's of, which packet of how many, and which
//! frame that one is decoded from.

use aes::cipher::{KeyIvInit as _, StreamCipher as _};

/// The largest packet sent: what fits an IPv6 one on Ethernet (1500
/// bytes less the headers), so none is ever cut up on its way.
pub(crate) const LARGEST: usize = 1452;
/// RTP's header (12) and Cast's (7).
pub(crate) const HEADER: usize = 19;
const PIECE: usize = LARGEST - HEADER;

const LAST: u8 = 0x80;
const KEY: u8 = 0x80;
const FROM: u8 = 0x40;

/// A stream's key, and the mask its counters begin from (both of this
/// sender's making, told in the offer).
#[derive(Clone)]
pub(crate) struct Keys {
    pub key: [u8; 16],
    pub mask: [u8; 16],
}

impl Keys {
    /// Frame `id`'s bytes enciphered, or deciphered (AES-128 in counter
    /// mode: the same act both ways), the counter from the frame's
    /// number.
    pub fn apply(&self, id: u32, data: &mut [u8]) {
        let mut from = [0u8; 16];
        from[8..12].copy_from_slice(&id.to_be_bytes());
        for (f, m) in from.iter_mut().zip(self.mask) {
            *f ^= m;
        }
        ctr::Ctr128BE::<aes::Aes128>::new(&self.key.into(), &from.into()).apply_keystream(data);
    }
}

/// A frame enciphered, to be sent in packets.
pub(crate) struct Frame {
    pub id: u32,
    /// Decoded from nothing before it; else from the frame before.
    pub key: bool,
    /// When it's of, on its stream's clock.
    pub time: u32,
    data: Vec<u8>,
}

impl Frame {
    /// None: longer than a frame may be (its packets are counted in 16
    /// bits: 90 MB).
    pub fn new(id: u32, key: bool, time: u32, mut data: Vec<u8>, keys: &Keys) -> Option<Frame> {
        if data.len() > PIECE * usize::from(u16::MAX - 1) {
            return None;
        }
        keys.apply(id, &mut data);
        Some(Frame { id, key, time, data })
    }

    /// How many packets it takes (one at least, for a frame of nothing).
    pub fn packets(&self) -> u16 {
        self.data.len().div_ceil(PIECE).max(1) as u16
    }

    /// Packet `n` of it, written into `out`: the `number`th of the
    /// stream from `source`, whose payload is of `kind`.
    pub fn packet(&self, n: u16, number: u16, source: u32, kind: u8, out: &mut Vec<u8>) {
        let last = self.packets() - 1;
        let from = usize::from(n) * PIECE;
        let piece = &self.data[from.min(self.data.len())..(from + PIECE).min(self.data.len())];
        out.clear();
        out.extend([0x80, kind | if n == last { LAST } else { 0 }]);
        out.extend(number.to_be_bytes());
        out.extend(self.time.to_be_bytes());
        out.extend(source.to_be_bytes());
        out.extend([FROM | if self.key { KEY } else { 0 }, self.id as u8]);
        out.extend(n.to_be_bytes());
        out.extend(last.to_be_bytes());
        out.push(if self.key { self.id } else { self.id.wrapping_sub(1) } as u8);
        out.extend(piece);
    }
}

/// A packet as a receiver reads it (a test's).
#[derive(Debug, PartialEq)]
pub(crate) struct Packet<'a> {
    pub kind: u8,
    pub number: u16,
    pub time: u32,
    pub source: u32,
    pub key: bool,
    /// The low eight bits of its frame's number, and of the one that's
    /// decoded from.
    pub frame: u8,
    pub from: u8,
    pub n: u16,
    pub last: u16,
    pub piece: &'a [u8],
}

pub(crate) fn read(bytes: &[u8]) -> Option<Packet<'_>> {
    let two = |at: usize| Some(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]));
    let four = |at: usize| Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?));
    let (first, second, flags) = (*bytes.first()?, *bytes.get(1)?, *bytes.get(12)?);
    // (No extension is ever sent here.)
    if first != 0x80 || flags & 0x3f != 0 || flags & FROM == 0 {
        return None;
    }
    let p = Packet {
        kind: second & 0x7f,
        number: two(2)?,
        time: four(4)?,
        source: four(8)?,
        key: flags & KEY != 0,
        frame: *bytes.get(13)?,
        n: two(14)?,
        last: two(16)?,
        from: *bytes.get(18)?,
        piece: &bytes[HEADER..],
    };
    (p.n <= p.last && (second & LAST != 0) == (p.n == p.last)).then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        Keys { key: *b"0123456789abcdef", mask: [0xa5; 16] }
    }

    /// A frame in packets and put together again, whatever its length,
    /// and what each packet says of itself.
    #[test]
    fn a_frame_in_packets_and_back() {
        for len in [0, 1, PIECE, PIECE + 1, 5 * PIECE - 3] {
            let data: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
            let f = Frame::new(0x1_02, false, 0xdead_beef, data.clone(), &keys()).unwrap();
            let (mut out, mut back) = (Vec::new(), Vec::new());
            for n in 0..f.packets() {
                f.packet(n, 65_535u16.wrapping_add(n), 7, 101, &mut out);
                assert!(out.len() <= LARGEST);
                let p = read(&out).unwrap();
                assert_eq!((p.kind, p.number, p.time, p.source, p.key), (101, 65_535u16.wrapping_add(n), 0xdead_beef, 7, false));
                assert_eq!((p.frame, p.from, p.n, p.last), (2, 1, n, f.packets() - 1));
                back.extend(p.piece);
            }
            keys().apply(0x102, &mut back);
            assert_eq!(back, data);
        }
        // A key frame is decoded from itself; the frame a longer one can't
        // be counted in is refused.
        let mut out = Vec::new();
        Frame::new(9, true, 0, vec![1], &keys()).unwrap().packet(0, 0, 0, 96, &mut out);
        let p = read(&out).unwrap();
        assert_eq!((p.key, p.frame, p.from), (true, 9, 9));
        assert!(read(&out[..10]).is_none() && read(b"").is_none());
    }

    /// The packet's bytes as Google's own packetizer lays them out (its
    /// `rtp_packetizer.cc`), and the counter's as its `frame_crypto.cc`.
    #[test]
    fn a_packets_bytes() {
        let keys = Keys { key: [0; 16], mask: [0; 16] };
        let f = Frame::new(0, true, 0x0102_0304, vec![0; 2], &keys).unwrap();
        let mut out = Vec::new();
        f.packet(0, 0x0506, 0x0708_090a, 101, &mut out);
        // (All zero key and counter: AES's own first test vector.)
        assert_eq!(out, [0x80, 0x80 | 101, 5, 6, 1, 2, 3, 4, 7, 8, 9, 0x0a, 0xc0, 0, 0, 0, 0, 0, 0, 0x66, 0xe9]);
    }

    /// A frame's bytes as OpenSSL enciphers them, its counter begun as
    /// Google's `frame_crypto.cc` begins it: the frame's number in bytes
    /// 8 to 11, all of it with the mask. (A receiver here uses the same
    /// `apply`, and would follow a wrong one.)
    #[test]
    fn a_frames_cipher() {
        let count = |from: u8| std::array::from_fn(|i| from + i as u8);
        let mut data = b"A frame of a picture, enciphered.".to_vec();
        Keys { key: count(0), mask: count(0xa0) }.apply(0x0102_0304, &mut data);
        assert_eq!(data.iter().map(|b| format!("{b:02x}")).collect::<String>(), "1384c904e5cb487a856d173a9075c3b804001dbf7a2b6b86a5a2f9e0c1c23a4043");
    }
}
