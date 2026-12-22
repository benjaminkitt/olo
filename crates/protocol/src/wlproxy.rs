//! Socket path fields in version 4 of the Wayland proxy's line protocol.

use std::{
    ffi::OsStr,
    fs,
    io::{self, BufRead as _, BufReader, Read as _, Write as _},
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    time::Instant,
};

pub const BYTE_PATH_VERSION: u32 = 4;
pub const UNKNOWN_REQUEST: &str = "error: unknown request";

/// A byte path starts with `p`. The bare `-` token still names the proxy's own display.
pub fn encode_path(path: &Path) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let bytes = path.as_os_str().as_bytes();
    let mut field = String::with_capacity(1 + bytes.len() * 2);
    field.push('p');
    for &byte in bytes {
        field.push(HEX[usize::from(byte >> 4)] as char);
        field.push(HEX[usize::from(byte & 15)] as char);
    }
    field
}

pub fn decode_path(field: &str) -> Option<PathBuf> {
    let encoded = field.strip_prefix('p')?.as_bytes();
    let (pairs, remainder) = encoded.as_chunks::<2>();
    if encoded.is_empty() || !remainder.is_empty() {
        return None;
    }
    let digit = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let bytes = pairs.iter().map(|&[high, low]| Some(digit(high)? * 16 + digit(low)?)).collect::<Option<Vec<u8>>>()?;
    (!bytes.contains(&0)).then(|| PathBuf::from(OsStr::from_bytes(&bytes)))
}

/// A field that versions 1 through 3 can read without changing its path.
pub fn legacy_path(path: &Path) -> Option<&str> {
    let field = path.to_str()?;
    (!field.is_empty() && field != "-" && field.trim() == field && !field.bytes().any(|byte| byte.is_ascii_whitespace() || byte == 0)).then_some(field)
}

/// The old Launch form can carry internal spaces. Its line reader strips
/// trailing whitespace and requires UTF-8.
pub fn legacy_launch_path(path: &Path) -> Option<&str> {
    let field = path.to_str()?;
    (path.is_absolute() && field.trim_end() == field && !field.contains(['\0', '\n'])).then_some(field)
}

/// Exchange one complete control line within a deadline shared by the caller.
pub fn request_line_until(path: &Path, request: &str, deadline: Instant) -> io::Result<String> {
    const MAX_REPLY: u64 = 1024;
    let mut socket = crate::UnixDeadlineStream::connect_until(path, deadline)?;
    writeln!(socket, "{request}")?;
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.by_ref().take(MAX_REPLY).read_line(&mut line)?;
    reader.get_ref().check_deadline()?;
    if line.pop() != Some('\n') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete Wayland proxy reply"));
    }
    Ok(line)
}

/// Paths named by Wayland proxies in the runtime directory.
pub fn control_sockets(runtime: &Path) -> io::Result<impl Iterator<Item = PathBuf>> {
    Ok(fs::read_dir(runtime)?.flatten().filter_map(|entry| {
        let name = entry.file_name();
        name.to_str().is_some_and(|name| name.starts_with("olo-wlproxy-") && name.ends_with(".sock")).then(|| entry.path())
    }))
}

/// Find proxy sockets that have a connection for this program and where
/// each connection opens new windows. Divide the remaining wait among the
/// untried sockets, including their legacy queries.
pub fn program_locations(pid: u32, sockets: impl IntoIterator<Item = PathBuf>, deadline: Instant) -> impl Iterator<Item = (PathBuf, PathBuf)> {
    let mut sockets = sockets.into_iter().take_while(|_| Instant::now() < deadline).collect::<Vec<_>>().into_iter();
    let query = format!("where-v4 {pid}");
    let legacy_query = format!("where {pid}");
    std::iter::from_fn(move || {
        while let Some(socket) = sockets.next() {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let candidates = u32::try_from(sockets.len() + 1).unwrap_or(u32::MAX);
            let attempt_deadline = now + (deadline - now) / candidates;
            let Ok(reply) = request_line_until(&socket, &query, attempt_deadline) else { continue };
            let destination = if reply == UNKNOWN_REQUEST {
                let Ok(reply) = request_line_until(&socket, &legacy_query, attempt_deadline) else { continue };
                reply.strip_prefix("ok ").filter(|field| !field.is_empty()).map(PathBuf::from)
            } else {
                reply.strip_prefix("ok ").and_then(decode_path)
            };
            if let Some(destination) = destination {
                return Some((socket, destination));
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_paths_round_trip_without_changing_legacy_fields() {
        let path = Path::new(OsStr::from_bytes(b"/fixture/a b\n\xff"));
        assert_eq!(decode_path(&encode_path(path)).as_deref(), Some(path));
        assert_eq!(legacy_path(path), None);
        assert_eq!(legacy_launch_path(path), None);
        assert_eq!(legacy_path(Path::new("/fixture/wayland")), Some("/fixture/wayland"));
        assert_eq!(legacy_launch_path(Path::new("/fixture/a b\r/wayland")), Some("/fixture/a b\r/wayland"));
        assert_eq!(legacy_launch_path(Path::new("/fixture/a b\n/wayland")), None);
        assert_eq!(legacy_launch_path(Path::new("/fixture/trailing ")), None);
        for invalid in ["", "-", "p", "p0", "pzz", "p00"] {
            assert_eq!(decode_path(invalid), None, "accepted {invalid:?}");
        }
    }
}
