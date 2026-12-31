//! Copy Reference, `olo agent tell` and its reply use the same address.

/// A bare `block:ID` stays on the sender's Rex server. In a qualified
/// reference even `local` names a host on the connected desktop.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentReference {
    pub host: Option<String>,
    pub block: String,
    pub name: Option<String>,
}

impl AgentReference {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.starts_with("block:") {
            return Some(Self { host: None, block: block_id(text)?, name: None });
        }
        let (authority, path) = text.strip_prefix("rex-agent://")?.split_once('/')?;
        let host = decode(authority)?;
        if host.trim().is_empty() || host == "id:" {
            return None;
        }
        let (pane, name) = match path.split_once('?') {
            None => (path, None),
            Some((pane, query)) => (pane, Some(decode(query.strip_prefix("name=")?)?).filter(|n| !n.is_empty())),
        };
        Some(Self { host: Some(host), block: block_id(&decode(pane)?)?, name })
    }
}

fn block_id(value: &str) -> Option<String> {
    let id = value.strip_prefix("block:")?;
    (!id.is_empty() && id.bytes().all(unreserved)).then(|| value.to_owned())
}

fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

impl std::fmt::Display for AgentReference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let part = |s: &str, host: bool| s.bytes().map(|b| if unreserved(b) || (!host && b == b':') { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
        let Some(host) = &self.host else { return write!(f, "{}", part(&self.block, false)) };
        write!(f, "rex-agent://{}/{}", part(host, true), part(&self.block, false))?;
        if let Some(name) = &self.name {
            write!(f, "?name={}", part(name, false))?;
        }
        Ok(())
    }
}

// Decode each component only once. A malformed escape or UTF-8 sequence
// must never select a different host, even one labelled with U+FFFD.
fn decode(s: &str) -> Option<String> {
    let mut bytes = s.bytes();
    let mut out = Vec::with_capacity(s.len());
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let hi = (bytes.next()? as char).to_digit(16)?;
                let lo = (bytes.next()? as char).to_digit(16)?;
                (hi * 16 + lo) as u8
            }
            b if unreserved(b) || b == b':' => b,
            _ => return None,
        });
    }
    String::from_utf8(out).ok().filter(|s| !s.contains(char::is_control))
}

impl TryFrom<String> for AgentReference {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or("invalid agent reference")
    }
}

impl From<AgentReference> for String {
    fn from(value: AgentReference) -> String {
        value.to_string()
    }
}

/// Only the command on the sending host reads a file. The desktop and
/// the receiving service accept one message with no paths or shell flags.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTell {
    pub target: AgentReference,
    pub text: String,
    pub wait: u64,
    pub json: bool,
}

impl AgentTell {
    pub const LIMIT: usize = 128 * 1024;
    pub const USAGE: &'static str = "usage: olo agent tell REFERENCE (TEXT… | --file PATH) [--wait SECS] [--json]\n  Use Copy Reference on the agent’s pane in Olo Rex Client, or use block:ID on this server.\n  Shells and commands cannot receive messages.";

    pub fn parse(args: &[String]) -> Result<Self, &'static str> {
        let mut it = args.iter().map(String::as_str);
        let (mut wait, mut json, mut text, mut words) = (20, false, None, Vec::new());
        while let Some(a) = it.next() {
            match a {
                "--" => {
                    words.extend(it);
                    break;
                }
                "--json" => json = true,
                "--wait" => wait = it.next().and_then(|v| v.parse::<u64>().ok()).ok_or("--wait takes a number of seconds")?.min(100),
                "--text" if text.is_none() => text = Some(it.next().ok_or(Self::USAGE)?),
                flag if flag.starts_with("--") => return Err(Self::USAGE),
                _ => words.push(a),
            }
        }
        let (reference, rest) = words.split_first().ok_or(Self::USAGE)?;
        let target = AgentReference::parse(reference).ok_or(Self::USAGE)?;
        let text = match text {
            Some(value) if rest.is_empty() => value.to_owned(),
            Some(_) => return Err(Self::USAGE),
            None => rest.join(" "),
        };
        Self { target, text, wait, json }.checked()
    }

    pub fn from_wire(value: &serde_json::Value) -> Result<Self, &'static str> {
        let message: Self = serde_json::from_value(value.clone()).map_err(|_| Self::USAGE)?;
        if message.target.host.is_none() || message.wait > 100 {
            return Err(Self::USAGE);
        }
        message.checked()
    }

    fn checked(mut self) -> Result<Self, &'static str> {
        if self.text.len() > Self::LIMIT {
            return Err("a message can hold up to 128 KiB");
        }
        self.text = super::sanitize_paste_text(self.text.trim());
        if self.text.trim().is_empty() {
            return Err("nothing to say");
        }
        Ok(self)
    }
}
