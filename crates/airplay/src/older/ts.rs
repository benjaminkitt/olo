//! Pictures and sound put together as every older receiver reads them:
//! an MPEG transport stream (ISO 13818-1), H.264 and AAC in it, in
//! packets of 188 bytes. Each segment of a live screen begins with the
//! tables, so it can be read by itself.

/// Ticks a second of its stamps.
pub(crate) const TICKS: u64 = 90_000;
/// How far ahead of the clock in it a stamp is: the decoder's to fill
/// itself in.
const AHEAD: u64 = TICKS / 2;
/// The stamps' beginning (none is before the clock's).
const BEGINNING: u64 = TICKS;

/// A PES length includes eight bytes of header and timestamp. Only
/// video may leave the length unspecified.
pub(super) const AUDIO_MAX: usize = u16::MAX as usize - 8;
pub(super) const SEGMENT_MAX: usize = 8 * 1024 * 1024;
const PACKET: usize = 188;
const TABLES: u16 = 0x1000;
const PICTURES: u16 = 0x100;
const SOUND: u16 = 0x101;
const H264: u8 = 0x1b;
const AAC: u8 = 0x0f;

/// The rates AAC's headers have numbers for.
const RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];

/// An AAC-LC frame with a header of its own (ADTS), as a transport
/// stream carries it.
pub(crate) fn adts(frame: &[u8], rate: u32, channels: u8) -> Result<Vec<u8>, String> {
    let rate = RATES.iter().position(|r| *r == rate).expect("a rate AAC has") as u8;
    if frame.len() > 0x1fff - 7 {
        return Err("the AAC frame is too long for its ADTS header".into());
    }
    let long = frame.len() + 7;
    let mut out = Vec::with_capacity(long);
    // (No CRC, low complexity, a frame of its own, its buffer unsaid.)
    out.extend([0xff, 0xf1, 1 << 6 | rate << 2 | channels >> 2, channels << 6 | (long >> 11) as u8, (long >> 3) as u8, (long as u8) << 5 | 0x1f, 0xfc]);
    out.extend(frame);
    Ok(out)
}

/// CRC-32 as the tables have it (MPEG-2's: from the top bit, not
/// turned round at the end).
fn crc(bytes: &[u8]) -> u32 {
    bytes.iter().fold(u32::MAX, |crc, b| (0..8).fold(crc ^ u32::from(*b) << 24, |c, _| if c >> 31 == 1 { c << 1 ^ 0x04c1_1db7 } else { c << 1 }))
}

/// A stream being written; what's written is taken a segment at a time.
pub(crate) struct Stream {
    sound: bool,
    /// The number of each stream's next packet (the tables', pictures',
    /// sound's).
    counts: [(u16, u8); 4],
    out: Vec<u8>,
}

impl Stream {
    pub fn new(sound: bool) -> Stream {
        Stream { sound, counts: [(0, 0), (TABLES, 0), (PICTURES, 0), (SOUND, 0)], out: Vec::new() }
    }

    /// What has been written since the last was taken.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// What's in the stream: a program with its pictures and its sound.
    pub fn tables(&mut self) {
        self.table(0, 0, &[&1u16.to_be_bytes()[..], &(0xe000 | TABLES).to_be_bytes()].concat());
        let mut program = (0xe000 | PICTURES).to_be_bytes().to_vec();
        program.extend([0xf0, 0]);
        for (kind, pid) in [(H264, PICTURES), (AAC, SOUND)].into_iter().take(1 + usize::from(self.sound)) {
            program.push(kind);
            program.extend((0xe000 | pid).to_be_bytes());
            program.extend([0xf0, 0]);
        }
        self.table(TABLES, 2, &program);
    }

    fn table(&mut self, pid: u16, id: u8, said: &[u8]) {
        // (A pointer to the table's start; its length counts what follows
        // it, the CRC too; number 1, version 0, in force, the only one.)
        let mut table = vec![0, id];
        table.extend((0xb000 | (said.len() + 9) as u16).to_be_bytes());
        table.extend([0, 1, 0xc1, 0, 0]);
        table.extend(said);
        let crc = crc(&table[1..]);
        table.extend(crc.to_be_bytes());
        table.resize(PACKET - 4, 0xff);
        self.packets(pid, None, false, &table);
    }

    /// A picture: whole NAL units with their start codes, its delimiter
    /// first. `at`: when it's shown, in ticks.
    pub fn picture(&mut self, units: &[u8], key: bool, at: u64) -> Result<(), String> {
        self.room(units.len())?;
        let packet = pes(0xe0, at, units);
        self.packets(PICTURES, Some(at), key, &packet);
        Ok(())
    }

    /// Allow 14 bytes for the PES header and up to eight for the clock
    /// in the first transport packet.
    fn room(&mut self, bytes: usize) -> Result<(), String> {
        let packets = bytes.saturating_add(22).div_ceil(PACKET - 4);
        if packets > (SEGMENT_MAX - self.out.len()) / PACKET {
            return Err("the live segment reached its storage limit".into());
        }
        // Reserve once for the whole PES. Cap the usual doubling on
        // the last allocation so the buffer stays within its budget.
        let needed = self.out.len() + packets * PACKET;
        if needed > self.out.capacity() {
            let capacity = needed.max(self.out.capacity() * 2).min(SEGMENT_MAX);
            self.out.reserve_exact(capacity - self.out.len());
        }
        Ok(())
    }

    /// Sound: whole ADTS frames, the first heard `at`.
    pub fn sound(&mut self, frames: &[u8], at: u64) -> Result<(), String> {
        if frames.len() > AUDIO_MAX {
            return Err("the audio packet is too long for its PES header".into());
        }
        self.room(frames.len())?;
        let packet = pes(0xc0, at, frames);
        self.packets(SOUND, None, true, &packet);
        Ok(())
    }

    /// `data` in packets of `pid`; the first has the clock (`clock`: the
    /// stamp it's ahead of), and says whether decoding can begin there.
    fn packets(&mut self, pid: u16, clock: Option<u64>, begins: bool, data: &[u8]) {
        let table = pid == 0 || pid == TABLES;
        let mut rest = data;
        let mut first = true;
        while !rest.is_empty() {
            let mut field = Vec::new();
            if first && !table && (clock.is_some() || begins) {
                field.push(u8::from(begins) << 6 | u8::from(clock.is_some()) << 4);
                if let Some(at) = clock {
                    let base = (at + BEGINNING - AHEAD) & 0x1_ffff_ffff;
                    field.extend(&(base << 15 | 0x7e00).to_be_bytes()[2..]);
                }
            }
            // (The field's own length is a byte; what's left short is
            // filled there.)
            let head = if field.is_empty() { 0 } else { 1 + field.len() };
            let take = rest.len().min(PACKET - 4 - head);
            let short = PACKET - 4 - head - take;
            let mut adaptation = Vec::with_capacity(head + short);
            if head + short > 0 {
                adaptation.push((head + short - 1) as u8);
                if field.is_empty() && head + short > 1 {
                    field.push(0);
                }
                adaptation.extend(&field);
                adaptation.resize(head + short, 0xff);
            }
            let count = &mut self.counts.iter_mut().find(|(p, _)| *p == pid).expect("a stream of ours").1;
            let [high, low] = (pid | u16::from(first) << 14).to_be_bytes();
            self.out.extend([0x47, high, low, (if adaptation.is_empty() { 0x10 } else { 0x30 }) | *count]);
            *count = (*count + 1) & 15;
            self.out.extend(adaptation);
            self.out.extend(&rest[..take]);
            rest = &rest[take..];
            first = false;
        }
    }
}

/// A packet of a stream's own: whose it is, when it's shown, and it.
fn pes(whose: u8, at: u64, data: &[u8]) -> Vec<u8> {
    let at = (at + BEGINNING) & 0x1_ffff_ffff;
    // (A picture may be longer than its length can say: 0, till the next.)
    let long = if whose == 0xe0 { 0 } else { u16::try_from(data.len() + 8).expect("bounded audio packet") };
    let mut out = Vec::with_capacity(data.len() + 14);
    out.extend([0, 0, 1, whose]);
    out.extend(long.to_be_bytes());
    out.extend([0x84, 0x80, 5]);
    out.extend([0x21 | (at >> 29) as u8 & 0x0e, (at >> 22) as u8, (at >> 14) as u8 | 1, (at >> 7) as u8, (at << 1) as u8 | 1]);
    out.extend(data);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adts_lengths_fit_thirteen_bits_including_the_header() {
        let frame = adts(&vec![0; 8184], 48_000, 2).unwrap();
        assert_eq!(frame.len(), 8191);
        assert_eq!((u16::from_be_bytes([frame[3], frame[4]]) << 3 | u16::from(frame[5] >> 5)) & 0x1fff, 8191);
        assert!(adts(&vec![0; 8185], 48_000, 2).is_err());
    }

    #[test]
    fn a_segment_stops_at_the_last_whole_packet_that_fits() {
        let mut out = Stream::new(false);
        let size = SEGMENT_MAX / PACKET * (PACKET - 4) - 22;
        let data = vec![0; size];
        assert!(out.picture(&data, true, 0).is_ok());
        assert!(out.picture(&[1], false, 1).is_err());
        let packets = out.take();
        assert_eq!(packets.len(), SEGMENT_MAX / PACKET * PACKET);
        assert!(packets.capacity() <= SEGMENT_MAX);
    }

    #[test]
    fn audio_packet_lengths_include_the_timestamp() {
        let mut out = Stream::new(true);
        out.sound(&vec![0; 65_527], 0).unwrap();
        let packets = out.take();
        let start = 5 + usize::from(packets[4]);
        assert_eq!(&packets[start + 4..start + 6], &[255, 255]);
        assert!(out.sound(&vec![0; 65_528], 0).is_err());
        assert!(out.take().is_empty());
    }

    #[test]
    fn a_table_as_another_writes_it() {
        // The one FFmpeg writes for a program of these numbers.
        let mut s = Stream::new(true);
        s.tables();
        let out = s.take();
        assert_eq!(out.len(), 2 * PACKET);
        assert_eq!(&out[..21], [0x47, 0x40, 0, 0x10, 0, 0, 0xb0, 0x0d, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0, 0x2a, 0xb1, 0x04, 0xb2]);
        assert_eq!(&out[PACKET..PACKET + 8], [0x47, 0x50, 0, 0x10, 0, 2, 0xb0, 0x17]);
    }

    /// A picture's first packet has the clock, half a second before it's
    /// shown, and says whether decoding can begin there.
    #[test]
    fn the_clock() {
        let mut s = Stream::new(false);
        for (key, at) in [(true, 0), (false, 0x1_0000_0001u64)] {
            s.picture(&[7; 500], key, at).unwrap();
            let out = s.take();
            assert_eq!((out[1] & 0x40, out[3] & 0x30, out[4]), (0x40, 0x30, 7));
            assert_eq!(out[5], if key { 0x50 } else { 0x10 });
            let clock = u64::from(u32::from_be_bytes(out[6..10].try_into().unwrap())) << 1 | u64::from(out[10] >> 7);
            assert_eq!((clock, out[10] & 0x7f, out[11]), (at + BEGINNING - AHEAD, 0x7e, 0));
            assert_eq!(out[PACKET + 1] & 0x40, 0);
        }
    }

    /// Any length of a picture fills its packets exactly, each numbered
    /// after the last.
    #[test]
    fn packets_are_whole() {
        let mut s = Stream::new(false);
        let mut count = 0;
        for long in 1..600usize {
            for key in [true, false] {
                let data = vec![0xab; long];
                s.picture(&data, key, 12_345).unwrap();
                let out = s.take();
                assert!(out.len().is_multiple_of(PACKET));
                let mut got: Vec<u8> = Vec::new();
                for p in out.chunks(PACKET) {
                    assert_eq!((p[0], p[3] & 15), (0x47, count));
                    count = (count + 1) & 15;
                    let from = if p[3] & 0x20 == 0 { 4 } else { 5 + usize::from(p[4]) };
                    got.extend(&p[from..]);
                }
                assert_eq!(&got[14..], data, "{long}");
            }
        }
    }
}
