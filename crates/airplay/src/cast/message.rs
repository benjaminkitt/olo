//! What goes over a Cast connection: a message is four bytes of length,
//! then a `CastMessage` (Google's `cast_channel.proto`, a protocol
//! buffer) with who it's from, who it's to, a namespace (what kind of
//! talk it is) and its text, JSON in every namespace used here. Written
//! and read by hand: seven fields, none nested.

/// The longest message taken (a receiver's own limit is 64 KiB).
pub(crate) const LONGEST: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Message {
    pub from: String,
    pub to: String,
    pub namespace: String,
    /// Its text; nothing for one whose payload is bytes.
    pub text: String,
}

fn number(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// A number, and what's after it.
fn read_number(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let mut n = 0u64;
    for (i, b) in bytes.iter().enumerate().take(10) {
        n |= u64::from(b & 0x7f).checked_shl(7 * i as u32)?;
        if b & 0x80 == 0 {
            return Some((n, &bytes[i + 1..]));
        }
    }
    None
}

impl Message {
    /// As it's sent, its length before it.
    pub fn write(&self) -> Vec<u8> {
        // Field 1, the protocol's version: 0 (CASTV2_1_0).
        let mut body = vec![1 << 3, 0];
        let text = |body: &mut Vec<u8>, field: u8, s: &str| {
            body.push(field << 3 | 2);
            number(body, s.len() as u64);
            body.extend(s.as_bytes());
        };
        text(&mut body, 2, &self.from);
        text(&mut body, 3, &self.to);
        text(&mut body, 4, &self.namespace);
        // Field 5, what the payload is: 0, text (field 6).
        body.extend([5 << 3, 0]);
        text(&mut body, 6, &self.text);
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend(body);
        out
    }

    /// A message's body read; None if it isn't one. (Fields it doesn't
    /// know are passed over, as protocol buffers ask.)
    pub fn read(mut bytes: &[u8]) -> Option<Message> {
        let mut m = Message::default();
        while !bytes.is_empty() {
            let (tag, rest) = read_number(bytes)?;
            bytes = match tag & 7 {
                0 => read_number(rest)?.1,
                1 => rest.get(8..)?,
                5 => rest.get(4..)?,
                2 => {
                    let (len, rest) = read_number(rest)?;
                    let len = usize::try_from(len).ok()?;
                    let said = || String::from_utf8(rest.get(..len)?.to_vec()).ok();
                    match tag >> 3 {
                        2 => m.from = said()?,
                        3 => m.to = said()?,
                        4 => m.namespace = said()?,
                        6 => m.text = said()?,
                        _ => {}
                    }
                    rest.get(len..)?
                }
                _ => return None,
            };
        }
        Some(m)
    }

    /// The first whole message in `came`, taken out of it (None: not all
    /// there yet). An error: what came isn't messages.
    pub fn next(came: &mut Vec<u8>) -> Result<Option<Message>, &'static str> {
        let Some(len) = came.first_chunk::<4>().map(|b| u32::from_be_bytes(*b) as usize) else { return Ok(None) };
        if len > LONGEST {
            return Err("a message longer than any");
        }
        if came.len() < 4 + len {
            return Ok(None);
        }
        let m = Message::read(&came[4..4 + len]).ok_or("a message that can't be read")?;
        came.drain(..4 + len);
        Ok(Some(m))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PING as Chrome sends one, byte for byte.
    #[test]
    fn written_as_googles_sender_writes_it() {
        let ping = Message { from: "sender-0".into(), to: "receiver-0".into(), namespace: "urn:x-cast:com.google.cast.tp.heartbeat".into(), text: r#"{"type":"PING"}"#.into() };
        let mut wire = b"\0\0\0\x54\x08\x00\x12\x08sender-0\x1a\x0areceiver-0\x22\x27urn:x-cast:com.google.cast.tp.heartbeat\x28\x00\x32\x0f{\"type\":\"PING\"}".to_vec();
        assert_eq!(ping.write(), wire);
        // Read back, once all of it is there, with the next after it.
        wire.extend(b"\0\0");
        let mut came = wire[..20].to_vec();
        assert_eq!(Message::next(&mut came), Ok(None));
        came.extend(&wire[20..]);
        assert_eq!(Message::next(&mut came), Ok(Some(ping)));
        assert_eq!((came.as_slice(), Message::next(&mut came.clone())), (&b"\0\0"[..], Ok(None)));
    }

    #[test]
    fn what_isnt_a_message_isnt_taken_for_one() {
        // Fields not known, passed over: a number, bytes, four and eight.
        let known = Message { text: "{}".into(), ..Message::default() };
        let mut odd = known.write()[4..].to_vec();
        odd.extend([0x48, 0x96, 0x01, 0x3a, 2, 0xff, 0xfe, 0x55, 1, 2, 3, 4, 0x51, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(Message::read(&odd), Some(known));
        for bad in [&[0x32u8, 5, b'a'][..], &[0x32, 0xff], &[0x33], &[0x08], &[0x32, 1, 0xff], &[0xff; 12]] {
            assert_eq!(Message::read(bad), None, "{bad:?}");
        }
        assert!(Message::next(&mut b"HTTP/1.1 400 Bad Request".to_vec()).is_err());
    }
}
