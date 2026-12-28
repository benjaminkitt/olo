//! One bounded request and reply per connection. Neither peer waits on a kit looper.

use anyhow::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const VERSION: u32 = 1;
const MAX: usize = 1024 * 1024;

pub fn configure(stream: &UnixStream) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(8)))?;
    stream.set_write_timeout(Some(Duration::from_secs(8)))?;
    Ok(())
}

pub fn send<T: Serialize>(mut stream: &UnixStream, payload: &T) -> Result<()> {
    write_packet(&mut stream, payload)
}

pub fn write_packet<T: Serialize>(stream: &mut impl Write, payload: &T) -> Result<()> {
    let bytes = serde_json::to_vec(payload)?;
    ensure!(bytes.len() <= MAX, "Message exceeds the 1 MiB limit.");
    stream.write_all(&VERSION.to_be_bytes())?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

pub fn receive<T: DeserializeOwned>(mut stream: &UnixStream) -> Result<T> {
    read_packet(&mut stream)
}

pub fn read_packet<T: DeserializeOwned>(stream: &mut impl Read) -> Result<T> {
    let mut word = [0; 4];
    stream.read_exact(&mut word)?;
    ensure!(u32::from_be_bytes(word) == VERSION, "Incompatible otalk host. Close the older host and retry.");
    stream.read_exact(&mut word)?;
    let len = u32::from_be_bytes(word) as usize;
    ensure!(len <= MAX, "Message exceeds the 1 MiB limit.");
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_packet_arrives_before_the_writer_is_dropped() -> Result<()> {
        let (a, b) = UnixStream::pair()?;
        b.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut writer = std::io::BufWriter::new(a);
        write_packet(&mut writer, &serde_json::Value::Null)?;
        assert_eq!(receive::<serde_json::Value>(&b)?, serde_json::Value::Null);
        Ok(())
    }

    #[test]
    fn rejects_newer_protocol_and_long_read_before_allocating() -> Result<()> {
        for (v, n) in [(2_u32, 0_u32), (VERSION, u32::MAX)] {
            let (mut a, b) = UnixStream::pair()?;
            a.write_all(&v.to_be_bytes())?;
            a.write_all(&n.to_be_bytes())?;
            assert!(receive::<String>(&b).is_err());
        }
        let (a, b) = UnixStream::pair()?;
        send(&a, &"Hours")?;
        assert_eq!(receive::<String>(&b)?, "Hours");
        assert!(send(&a, &"x".repeat(MAX)).is_err());
        Ok(())
    }
}
