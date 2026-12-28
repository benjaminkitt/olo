//! What is said about a stream beside it, on the same UDP port: this
//! side's *sender reports* (this moment on the stream's clock and on
//! this computer's, so the receiver can put the sound under the
//! picture), and the receiver's *feedback*: how far it has every frame,
//! which packets it misses, that it wants a picture it can start from.

/// Cast's feedback: its name in the packet, and its second part's.
const CAST: &[u8] = b"CAST";
const CST2: &[u8] = b"CST2";
const SENDER: u8 = 200;
const RECEIVER: u8 = 201;
const ABOUT_PAYLOAD: u8 = 206;
const EXTENDED: u8 = 207;
/// An extended report's block that has the receiver's own time.
const THEIR_TIME: u8 = 4;
const LOST_PICTURE: u8 = 1;
const FEEDBACK: u8 = 15;

/// The packet that stands for every packet of a frame.
pub(crate) const WHOLE: u16 = 0xffff;

/// This side's report of the stream `source`: `ntp` (32.32 bits from
/// 1900) is `time` on the stream's clock; what was sent so far.
pub(crate) fn report(source: u32, ntp: u64, time: u32, packets: u32, bytes: u32) -> [u8; 28] {
    let mut out = [0u8; 28];
    out[..4].copy_from_slice(&[0x80, SENDER, 0, 6]);
    out[4..8].copy_from_slice(&source.to_be_bytes());
    out[8..16].copy_from_slice(&ntp.to_be_bytes());
    out[16..20].copy_from_slice(&time.to_be_bytes());
    out[20..24].copy_from_slice(&packets.to_be_bytes());
    out[24..28].copy_from_slice(&bytes.to_be_bytes());
    out
}

/// What a receiver says of one stream. Frames by the low eight bits of
/// their numbers, as they come.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Said {
    /// It has had a report of ours.
    Heard,
    /// It has every frame up to `through`. `missing`: packets it misses
    /// (or [`WHOLE`]) of later ones. `has`: how many frames after
    /// `through` each other frame it has is.
    Has { through: u8, missing: Vec<(u8, u16)>, has: Vec<u32> },
    /// It can't go on without a picture that needs none before it.
    LostPicture,
}

/// Whether a packet on a stream's port is one of these (RTP's own
/// payload types are below them).
pub(crate) fn is(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|b| b >> 6 == 2) && bytes.get(1).is_some_and(|k| (192..=223).contains(k))
}

/// The parts of a packet, each its kind, its sub-kind and its body; one
/// cut short is left out.
fn parts(mut bytes: &[u8]) -> impl Iterator<Item = (u8, u8, &[u8])> {
    std::iter::from_fn(move || {
        let (head, rest) = bytes.split_first_chunk::<4>()?;
        let (body, after) = rest.split_at_checked(usize::from(u16::from_be_bytes([head[2], head[3]])) * 4)?;
        bytes = after;
        Some((head[1], head[0] & 0x1f, body))
    })
}

/// When the receiver said it, on its own clock (32.32 bits of seconds):
/// what tells a packet that comes late from the newest one.
pub(crate) fn when(bytes: &[u8]) -> Option<u64> {
    let (.., body) = parts(bytes).find(|(kind, ..)| *kind == EXTENDED)?;
    // (After its own source, blocks: a kind, a byte, a length in words.)
    let mut blocks = body.get(4..)?;
    loop {
        let (head, rest) = blocks.split_first_chunk::<4>()?;
        if head[0] == THEIR_TIME {
            return rest.first_chunk().map(|t| u64::from_be_bytes(*t));
        }
        blocks = rest.get(usize::from(u16::from_be_bytes([head[2], head[3]])) * 4..)?;
    }
}

/// Everything one of the receiver's packets says, each with the stream
/// (its source, ours) it's about. What it says that isn't known here
/// (its logs) is passed over; a packet cut short is read as far as it
/// goes.
pub(crate) fn read(bytes: &[u8]) -> Vec<(u32, Said)> {
    let mut all = Vec::new();
    for (kind, sub, body) in parts(bytes) {
        let four = |at: usize| body.get(at..).and_then(|b| b.first_chunk::<4>()).map(|b| u32::from_be_bytes(*b));
        match (kind, sub) {
            (RECEIVER, blocks) => {
                // (After its own source, a block of 24 for each stream.)
                for at in (0..usize::from(blocks)).map(|n| 4 + 24 * n) {
                    // (Which one it says, by the middle of its `ntp`: 0,
                    // none yet.)
                    if let (Some(about), Some(1..)) = (four(at), four(at + 16)) {
                        all.push((about, Said::Heard));
                    }
                }
            }
            (ABOUT_PAYLOAD, LOST_PICTURE) => all.extend(four(4).map(|about| (about, Said::LostPicture))),
            (ABOUT_PAYLOAD, FEEDBACK) if body.get(8..12) == Some(CAST) => {
                if let (Some(about), Some(said)) = (four(4), body.get(12..).and_then(feedback)) {
                    all.push((about, said));
                }
            }
            _ => {}
        }
    }
    all
}

/// Cast's feedback, after its name.
fn feedback(b: &[u8]) -> Option<Said> {
    let (through, losses) = (*b.first()?, usize::from(*b.get(1)?));
    let mut missing = Vec::new();
    // (After the delay it plays at, two bytes.)
    let fields = b.get(4..4 + losses * 4)?;
    for f in fields.as_chunks::<4>().0 {
        let first = u16::from_be_bytes([f[1], f[2]]);
        missing.push((f[0], first));
        // (Eight more after that one, a bit each.)
        if first != WHOLE {
            missing.extend((0..8u16).filter(|bit| f[3] >> bit & 1 == 1).map(|bit| (f[0], first.wrapping_add(bit + 1))));
        }
    }
    let mut has = Vec::new();
    if let Some(more) = b.get(4 + losses * 4..).filter(|m| m.starts_with(CST2)) {
        let bits = more.get(6..6 + usize::from(*more.get(5)?)).unwrap_or_default();
        // (From the second after `through`: the first is missing, or it
        // would be in `through`.)
        has.extend(bits.iter().enumerate().flat_map(|(at, byte)| (0..8u32).filter(move |bit| byte >> bit & 1 == 1).map(move |bit| at as u32 * 8 + bit + 2)));
    }
    Some(Said::Has { through, missing, has })
}

/// The receiver's side, for a test's receiver: that it heard our report,
/// its own time (`when`), how far it has the stream `about`, what it
/// misses, and (`lost`) that it wants a picture to start from.
pub(crate) fn said(theirs: u32, about: u32, heard: Option<(u32, u32)>, when: u64, through: u8, missing: &[(u8, u16)], lost: bool) -> Vec<u8> {
    let packet = |kind: u8, sub: u8, body: &[u8]| -> Vec<u8> {
        let mut p = vec![0x80 | sub, kind];
        p.extend((body.len() as u16 / 4).to_be_bytes());
        p.extend(body);
        p
    };
    let mut body = theirs.to_be_bytes().to_vec();
    if let Some((report, ago)) = heard {
        body.extend(about.to_be_bytes());
        body.extend([0; 12]);
        body.extend(report.to_be_bytes());
        body.extend(ago.to_be_bytes());
    }
    let mut out = packet(RECEIVER, u8::from(heard.is_some()), &body);
    out.extend(packet(EXTENDED, 0, &[&theirs.to_be_bytes()[..], &[THEIR_TIME, 0, 0, 2], &when.to_be_bytes()].concat()));
    if lost {
        out.extend(packet(ABOUT_PAYLOAD, LOST_PICTURE, &[theirs.to_be_bytes(), about.to_be_bytes()].concat()));
    }
    let mut body = [theirs.to_be_bytes(), about.to_be_bytes(), *b"CAST"].concat();
    body.extend([through, missing.len() as u8, 1, 0x90]);
    for (frame, packet) in missing {
        body.push(*frame);
        body.extend(packet.to_be_bytes());
        body.push(0);
    }
    out.extend(packet(ABOUT_PAYLOAD, FEEDBACK, &body));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A receiver's packet as Google's builds one (the bytes laid out as
    /// its `compound_rtcp_builder` has them): that it heard a report, its
    /// clock, its feedback, and more frames it has.
    #[test]
    fn what_a_receiver_says() {
        let mut p = vec![0x81, 201, 0, 7, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x22, 0x33, 0x44, 0, 1, 0, 0];
        p.extend([0x80, 207, 0, 4, 0, 0, 0, 2, 4, 0, 0, 2, 1, 2, 3, 4, 5, 6, 7, 8]);
        p.extend([0x8f, 206, 0, 8, 0, 0, 0, 2, 0, 0, 0, 1]);
        p.extend(b"CAST");
        // Through frame 0xfe; two losses: packets 3, 4 and 11 of 0xff,
        // and the whole of 0.
        p.extend([0xfe, 2, 1, 0x90, 0xff, 0, 3, 0b1000_0001, 0, 0xff, 0xff, 0]);
        p.extend(b"CST2");
        p.extend([9, 2, 0b0000_0100, 0b0000_0001]);
        p.extend([0x81, 206, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1]);
        assert!(is(&p) && !is(&[0x80, 101]) && !is(&[]));
        let has = Said::Has { through: 0xfe, missing: vec![(0xff, 3), (0xff, 4), (0xff, 11), (0, WHOLE)], has: vec![4, 10] };
        assert_eq!(read(&p), [(1, Said::Heard), (1, has), (1, Said::LostPicture)]);
        assert_eq!((when(&p), when(&p[..40]), when(&p[52..])), (Some(0x0102_0304_0506_0708), None, None));
        // Cut short anywhere, it's read as far as it goes and no further.
        for n in 0..p.len() {
            assert!(read(&p[..n]).len() <= 3);
        }
        // The test receiver's own reads the same.
        let ours = said(2, 1, Some((5, 6)), 77, 7, &[(8, 9)], true);
        assert_eq!(when(&ours), Some(77));
        assert_eq!(read(&ours), [(1, Said::Heard), (1, Said::LostPicture), (1, Said::Has { through: 7, missing: vec![(8, 9)], has: vec![] })]);
    }

    #[test]
    fn a_report_of_ours() {
        assert_eq!(
            report(0x0102_0304, 0x1112_1314_2122_2324, 0x3132_3334, 5, 6),
            [0x80, 200, 0, 6, 1, 2, 3, 4, 0x11, 0x12, 0x13, 0x14, 0x21, 0x22, 0x23, 0x24, 0x31, 0x32, 0x33, 0x34, 0, 0, 0, 5, 0, 0, 0, 6]
        );
    }
}
