//! What a person's app tells the bridge it starts on a host (`olo-armadad bridge MODE`),
//! in the bridge's first line of input: who the person is, and the keys channel's writer.
//! Never on the bridge's command line, where every account on the host reads it (`ps`, or
//! `/proc/PID/cmdline`), nor in its environment, which every process of the account reads
//! (`/proc/PID/environ`). The bridge sets how the person is known (by their key's
//! fingerprint, or by the name they gave) exactly as from the flags of the bridges before
//! it (`quic-bridge`, `stdio-bridge`), which an older app still starts.

use serde::{Deserialize, Serialize};

/// The first word of the hello line.
pub const BRIDGE_HELLO: &str = "OLO-ARMADA-BRIDGE";
/// Persistent Unix-socket RPC framing header sent by a trusted local bridge (`bridge rpc`,
/// `bridge quic`) to avoid reconnecting per RPC while stamping the verified remote user.
pub const BRIDGE_RPC_HEADER: &str = "BRIDGE_RPC";
/// The most the hello line may be, its end of line with it.
pub const MAX_BRIDGE_HELLO: usize = 4096;
/// How long a bridge waits for the hello line before it ends, having served nothing.
pub const BRIDGE_HELLO_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What the app says of its person, as the flags of the bridges before this said it:
/// `--user`, `--email`, `--name`, `--key-fp` and `--writer`. Words it doesn't know are
/// passed over (an app newer than the host's daemon); nothing in it says how the person
/// is known, which is the bridge's to set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeHello {
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_fp: Option<String>,
    /// The keys channel's writer (`keys::writer_ok`), for `bridge keys`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer: Option<String>,
}

impl BridgeHello {
    /// The line the app writes first, its end of line with it.
    pub fn line(&self) -> String {
        format!("{BRIDGE_HELLO} {}\n", serde_json::to_string(self).unwrap_or_else(|_| "{}".into()))
    }

    /// The hello in `line` (its end of line or not), or why it isn't one.
    pub fn read(line: &[u8]) -> Result<BridgeHello, String> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let json = line.strip_prefix(BRIDGE_HELLO.as_bytes()).and_then(|rest| rest.strip_prefix(b" ")).ok_or_else(|| format!("its first line isn’t “{BRIDGE_HELLO} {{…}}”"))?;
        serde_json::from_slice(json).map_err(|e| format!("its first line isn’t a hello the bridge reads: {e}"))
    }
}

/// Whether a bridge started as `olo-armadad bridge …` was refused by a daemon older than
/// that command, which knows only the flags: exit 2 having said nothing on its output,
/// and its words for a command it doesn't know. Nothing else is: a daemon not there, a
/// timeout, a closed channel, other words.
pub fn refused_by_older(exit_code: Option<u32>, stdout: &str, stderr: &str) -> bool {
    exit_code == Some(2) && stdout.trim().is_empty() && stderr.contains("unknown command `bridge`")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app starts a bridge with the person in its flags only for a daemon that refuses
    /// `bridge` as one older than it does (v2026.12.08.2's words and code, as its `oa` says
    /// them): never for the new bridge's own refusal of a hello (exit 2 too), a daemon
    /// not there, a channel that closed with no status, another code, or a refusal after
    /// output. (Each of those, taken for an older daemon, would have put the person on a
    /// command line where nothing asked for it.)
    #[test]
    fn only_an_older_daemons_refusal_takes_the_flags() {
        let older = "error: unknown command `bridge` (run `oa --help`)\n";
        assert!(refused_by_older(Some(2), "", older));
        assert!(!refused_by_older(Some(2), "", "olo-armadad bridge: its input ended before a hello line: nothing served\n"));
        assert!(!refused_by_older(Some(127), "", "sh: line 1: exec: olo-armadad: not found\n"));
        assert!(!refused_by_older(None, "", older));
        assert!(!refused_by_older(Some(1), "", older));
        assert!(!refused_by_older(Some(2), "{\"id\":1,\"ok\":true}\n", older));
    }
}
