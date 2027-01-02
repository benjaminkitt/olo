//! A direct connection to one local Rex terminal. A window holds its tab.
//! The tab then has the size of that window, and the window’s keys go
//! there. A follower only watches. Either one reads the screen for its
//! engine.

mod attach;
mod worker;

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Result, ensure};
use olo_kit::tr;
use olo_rex_client::KeyEvent;
use olo_rex_term::themes;
use olo_rex_vt::TerminalTheme;
use tokio::sync::{
    Notify,
    mpsc::{self, error::TrySendError},
};

pub(super) use self::{
    attach::Terminal,
    worker::{Closed, Event, Job, follow},
};

pub(super) const INPUT_LIMIT: usize = 64 * 1024;

fn disconnected() -> &'static str {
    tr!("The terminal disconnected.")
}

/// Columns, rows and the size of a cell in pixels.
pub(super) type Size = (u16, u16, u32, u32);

/// How the window shows its terminal. The program in the tab is told, so it
/// draws for this size and can ask for these colors.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Look {
    pub size: Option<Size>,
    pub colors: Option<Arc<Colors>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Colors {
    pub foreground: String,
    pub background: String,
    pub cursor: Option<String>,
    pub palette: Vec<String>,
    pub scheme: &'static str,
}

impl Colors {
    pub fn of(theme: &TerminalTheme) -> Arc<Self> {
        let (foreground, background, cursor, palette, scheme) = themes::to_rex_theme_args(theme);
        Arc::new(Self { foreground, background, cursor, palette, scheme })
    }
}

enum Input {
    Text(String),
    Key(KeyEvent),
}

#[derive(Default)]
struct Shared {
    /// The window has yet to draw what came.
    paint: AtomicBool,
    changed: Notify,
}

/// The window’s side of a connection.
pub(super) struct Link {
    shared: Arc<Shared>,
    input: mpsc::Sender<Input>,
}

impl Link {
    fn new() -> (Self, Arc<Shared>, mpsc::Receiver<Input>) {
        let shared = Arc::new(Shared::default());
        let (input, keys) = mpsc::channel(128);
        (Self { shared: shared.clone(), input }, shared, keys)
    }

    pub fn painted(&self) {
        self.shared.paint.store(false, Ordering::Release);
    }

    fn send(&self, input: Input) -> Result<()> {
        self.input.try_send(input).map_err(|error| match error {
            TrySendError::Full(_) => anyhow::anyhow!(catching_up()),
            TrySendError::Closed(_) => anyhow::anyhow!(disconnected()),
        })
    }

    pub fn input(&self, bytes: Vec<u8>) -> Result<()> {
        ensure!(bytes.len() <= INPUT_LIMIT, too_long());
        self.send(Input::Text(String::from_utf8(bytes)?))
    }

    pub fn key(&self, key: KeyEvent) -> Result<()> {
        ensure!(key.text.len() <= INPUT_LIMIT, too_long());
        self.send(Input::Key(key))
    }

    pub fn paste(&self, text: &str) -> Result<()> {
        ensure!(text.len() <= INPUT_LIMIT, too_long());
        self.send(Input::Text(bracketed(&text.replace("\r\n", "\n"))?))
    }
}

pub(super) fn catching_up() -> &'static str {
    tr!("The terminal is catching up. Wait a moment before you type again.")
}

pub(super) fn too_long() -> &'static str {
    tr!("The terminal takes up to 64 KiB of text at once.")
}

/// Text that a program reads as pasted, so a line break in it sends nothing.
fn bracketed(text: &str) -> Result<String> {
    ensure!(!text.is_empty() && text.chars().all(|c| matches!(c, '\n' | '\t') || !c.is_control()), tr!("The text has a control character. The terminal doesn’t take it."));
    let encoded = String::from_utf8(olo_rex_vt::input::encode_paste(text, true)?)?;
    ensure!(encoded.strip_prefix("\x1b[200~").and_then(|s| s.strip_suffix("\x1b[201~")) == Some(text), tr!("The terminal can’t take this text as it is."));
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_never_submits_or_escapes_the_editor() {
        let text = "Make a weekly total.\n\n\tThen show it under the table.";
        assert_eq!(bracketed(text).unwrap(), format!("\x1b[200~{text}\x1b[201~"));
        for bad in ["", "a\r", "\u{9b}201~", "a\x1b[201~", "\x03"] {
            assert!(bracketed(bad).is_err());
        }
    }
}
