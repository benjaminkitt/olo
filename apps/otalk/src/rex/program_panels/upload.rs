//! Transfer a panel with large screenshots over a smaller Rex frame.
//! Nothing is compiled until the originating pane commits all the bytes.
use super::*;

#[derive(Default)]
pub(super) struct Uploads(Arc<Mutex<HashMap<String, Transfer>>>);

struct Transfer {
    owner: Origin,
    bytes: Bytes,
}

struct Bytes {
    size: usize,
    body: Vec<u8>,
}

impl Bytes {
    fn append(&mut self, index: usize, chunk: &[u8]) -> Result<()> {
        let missing = self.size - self.body.len();
        ensure!(missing > 0 && index.checked_mul(request::CHUNK_BYTES) == Some(self.body.len()) && chunk.len() == missing.min(request::CHUNK_BYTES), "Missing, repeated or incomplete panel data.");
        self.body.extend_from_slice(chunk);
        Ok(())
    }

    fn finish(self) -> Result<String> {
        ensure!(self.body.len() == self.size, "The panel transfer is incomplete.");
        String::from_utf8(self.body).map_err(|_| anyhow!("Expected UTF-8 panel data."))
    }
}

impl Uploads {
    pub(super) fn begin(&self, origin: Origin, size: usize) -> Result<Value> {
        ensure!((1..=request::MAX_PAYLOAD).contains(&size), "Invalid panel transfer size.");
        let id = key()?;
        {
            let mut uploads = self.0.lock().unwrap();
            ensure!(uploads.len() < 8 && uploads.values().filter(|x| x.owner.same(&origin)).count() < 2, "Finish a panel transfer before starting another.");
            ensure!(!uploads.contains_key(&id), "Could not assign an upload ID.");
            uploads.insert(id.clone(), Transfer { owner: origin.clone(), bytes: Bytes { size, body: Vec::new() } });
        }
        let response = json!({"ok":true,"upload":id});
        let uploads = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(60), origin.ended()).await;
            if let Some(table) = uploads.upgrade() {
                table.lock().unwrap().remove(&id);
            }
        });
        Ok(response)
    }

    pub(super) fn chunk(&self, origin: &Origin, id: &str, index: usize, data: &[u8]) -> Result<Value> {
        let mut table = self.0.lock().unwrap();
        let upload = table.get_mut(id).filter(|t| t.owner.same(origin)).ok_or_else(|| anyhow!(EXPIRED))?;
        if let Err(e) = upload.bytes.append(index, data) {
            table.remove(id);
            return Err(e);
        }
        Ok(json!({"ok":true}))
    }

    pub(super) fn finish(&self, origin: &Origin, id: &str) -> Result<String> {
        let upload = {
            let mut table = self.0.lock().unwrap();
            ensure!(table.get(id).is_some_and(|t| t.owner.same(origin)), "{EXPIRED}");
            table.remove(id).unwrap()
        };
        ensure!(upload.owner.current(), "{EXPIRED}");
        upload.bytes.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transfer_accepts_each_complete_chunk_once_and_checks_the_last_byte() -> Result<()> {
        let chunk = vec![b'a'; request::CHUNK_BYTES];
        let new = || Bytes { size: chunk.len() + 1, body: Vec::new() };
        assert!(new().finish().is_err());
        let mut b = new();
        assert!(b.append(1, &chunk).is_err());
        assert!(b.append(0, &[b'a']).is_err());
        b.append(0, &chunk)?;
        assert!(b.append(0, &chunk).is_err());
        assert!(b.append(1, b"bc").is_err());
        b.append(1, b"b")?;
        assert!(b.append(2, b"").is_err());
        let text = b.finish()?;
        assert!(text.ends_with("ab") && text.len() == chunk.len() + 1);
        Ok(())
    }
}
