//! A Rex terminal can start with a snapshot, plain output, or both in one frame.

use anyhow::{Result, ensure};
use olo_rex_client::{DemuxItem, InlineApc, InlineApcDemuxer, TerminalDataStream, TerminalStreamFrame};
use olo_rex_vt::{GhosttyTerminal, MAX_SNAPSHOT_BYTES, SnapshotDecoder, SnapshotFramer};
use std::sync::{Arc, Mutex};
use tokio::net::UnixStream;

pub(super) type Data = TerminalDataStream<UnixStream>;
pub(in crate::agent) type Terminal = Arc<Mutex<GhosttyTerminal>>;

#[derive(Default)]
struct Prefix {
    bytes: Vec<u8>,
    framer: SnapshotFramer,
}

impl Prefix {
    async fn push(&mut self, chunk: &[u8]) -> Result<Option<(GhosttyTerminal, Vec<u8>)>> {
        const MAGIC: &[u8] = b"GHOSTSNP";
        let previous = self.bytes.len();
        let take = chunk.len().min(MAX_SNAPSHOT_BYTES - previous);
        if previous + take > self.bytes.capacity() {
            let capacity = (previous + take).max(self.bytes.capacity().saturating_mul(2)).min(MAX_SNAPSHOT_BYTES);
            self.bytes.try_reserve_exact(capacity - previous)?;
        }
        self.bytes.extend_from_slice(&chunk[..take]);
        let prefix = self.bytes.len().min(MAGIC.len());
        if self.bytes[..prefix] != MAGIC[..prefix] {
            self.bytes.extend_from_slice(&chunk[take..]);
            return Ok(Some((GhosttyTerminal::new(80, 24)?, std::mem::take(&mut self.bytes))));
        }
        let Some(end) = self.framer.advance(&self.bytes)? else {
            ensure!(self.bytes.len() < MAX_SNAPSHOT_BYTES, "The terminal snapshot is too large.");
            return Ok(None);
        };
        self.bytes.truncate(end);
        let mut decoder = SnapshotDecoder::new(std::mem::take(&mut self.bytes), true, None)?;
        let terminal = decoder.ready()?;
        // Closing a pane can interrupt a long scrollback restoration.
        while decoder.next()?.is_some() {
            tokio::task::yield_now().await;
        }
        ensure!(decoder.source_offset()? == end, "The terminal snapshot ended early.");
        Ok(Some((terminal, chunk[end - previous..].to_vec())))
    }
}

pub(super) async fn next(data: &mut Data) -> Result<Vec<u8>> {
    match data.next_frame().await {
        Ok(TerminalStreamFrame::Bytes(bytes)) => Ok(bytes),
        Ok(TerminalStreamFrame::Closed { .. }) | Err(_) => anyhow::bail!(super::disconnected()),
    }
}

pub(super) struct Display {
    pub terminal: Terminal,
    /// The status of a program that has ended.
    pub exit: Option<i32>,
    demux: InlineApcDemuxer,
}

impl Display {
    pub async fn first(data: &mut Data) -> Result<Self> {
        let mut prefix = Prefix::default();
        loop {
            let bytes = next(data).await?;
            if let Some((term, tail)) = prefix.push(&bytes).await? {
                let mut display = Self { terminal: Arc::new(Mutex::new(term)), exit: None, demux: InlineApcDemuxer::new(data.welcome.channel_nonce) };
                display.write(&tail)?;
                return Ok(display);
            }
        }
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        // Keep each lock short. The kit paints the same terminal on its looper.
        for part in bytes.chunks(16 * 1024) {
            for item in self.demux.push(part) {
                match item {
                    DemuxItem::Vt(text) => self.terminal.lock().unwrap_or_else(|e| e.into_inner()).vt_write(&text),
                    DemuxItem::Apc(InlineApc::Resize { cols, rows, cell_width_px, cell_height_px, .. }) => {
                        self.terminal.lock().unwrap_or_else(|e| e.into_inner()).resize(cols, rows, cell_width_px, cell_height_px)?;
                    }
                    DemuxItem::Apc(InlineApc::ChildExited { exit_code }) => self.exit = Some(exit_code),
                    // The local renderer applies the desktop's current theme.
                    DemuxItem::Apc(_) => {}
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_fragmented_snapshot_keeps_its_trailing_output() {
        let mut terminal = GhosttyTerminal::new(36, 12).unwrap();
        terminal.vt_write(b"otalk");
        let mut bytes = terminal.encode_snapshot().unwrap();
        let end = bytes.pop().unwrap();
        let mut prefix = Prefix::default();
        for chunk in bytes.chunks(11) {
            assert!(prefix.push(chunk).await.unwrap().is_none());
        }
        let (mut restored, tail) = prefix.push(&[end, b'!']).await.unwrap().unwrap();
        restored.vt_write(&tail);
        assert_eq!(restored.active_row_text(0).trim(), "otalk!");
    }

    #[tokio::test]
    async fn plain_output_keeps_its_first_bytes_and_invalid_snapshots_fail() {
        let mut prefix = Prefix::default();
        assert!(prefix.push(b"GHO").await.unwrap().is_none());
        assert_eq!(prefix.push(b"ST story").await.unwrap().unwrap().1, b"GHOST story");
        assert!(Prefix::default().push(b"GHOSTSNPxx").await.is_err());
    }
}
