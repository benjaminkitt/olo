//! The broker accepts bytes, never an arbitrary path to read or write.
//! Unlinked files hold incomplete transfers until cancellation or exit.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    LazyLock, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use olo_kit::files::{
    Identity,
    entry::{Entry, System},
};
use otalk_store::{Archive, Store, Who};

use crate::{Request, Response};

// The broker also wraps these bytes in a JSON array. Each byte occupies
// at most four characters, with room for the envelope below 1 MiB.
const CHUNK: usize = 192 * 1024;
const MAX: u64 = 256 * 1024 * 1024;

struct Transfer {
    profile: PathBuf,
    file: File,
    upload: bool,
    last: Instant,
}

static ACTIVE: LazyLock<Mutex<HashMap<String, Transfer>>> = LazyLock::new(Mutex::default);

pub(crate) fn handle(op: Request, store: &Store) -> Result<Response> {
    let active = || {
        let mut transfers = ACTIVE.lock().unwrap();
        transfers.retain(|_, item| item.last.elapsed() < Duration::from_secs(600));
        transfers
    };
    if matches!(op, Request::Download | Request::Upload) {
        ensure!(active().len() < 8, "Close an unfinished transfer before starting another.");
        let upload = matches!(op, Request::Upload);
        let mut file = tempfile::tempfile_in(store.folder())?;
        if !upload {
            let catalog = store.inspect(jiff::Timestamp::now().as_millisecond())?;
            let kinds = catalog.iter().filter(|k| !k.private).map(|k| k.name.as_str()).collect::<Vec<_>>();
            let archive = store.export(&kinds)?;
            let mut writer = std::io::BufWriter::new(&mut file);
            serde_json::to_writer(&mut writer, &archive)?;
            writer.flush()?;
        }
        let size = file.metadata()?.len();
        ensure!(size <= MAX, "This export exceeds the 256 MiB transfer limit.");
        let token = otalk_store::db::new_id();
        let mut transfers = active();
        ensure!(transfers.len() < 8, "Close an unfinished transfer before starting another.");
        transfers.insert(token.clone(), Transfer { profile: store.folder().to_owned(), file, upload, last: Instant::now() });
        return Ok(Response::Transfer { token, size });
    }
    let token = match &op {
        Request::Read { token, .. } | Request::Write { token, .. } | Request::Restore(token) | Request::Cancel(token) => token.clone(),
        _ => bail!("Unknown transfer request."),
    };
    let mut transfers = active();
    let item = transfers.get_mut(&token).filter(|t| t.profile == store.folder()).context("The transfer expired. Start again.")?;
    item.last = Instant::now();
    match op {
        Request::Read { offset, .. } => {
            ensure!(!item.upload && offset <= item.file.metadata()?.len(), "Invalid export offset.");
            item.file.seek(SeekFrom::Start(offset))?;
            let mut bytes = vec![0; CHUNK];
            let n = item.file.read(&mut bytes)?;
            bytes.truncate(n);
            Ok(Response::Bytes(bytes))
        }
        Request::Write { offset, bytes, .. } => {
            ensure!(item.upload && bytes.len() <= CHUNK && item.file.metadata()?.len() == offset && offset.saturating_add(bytes.len() as u64) <= MAX, "Invalid import chunk.");
            item.file.write_all(&bytes)?;
            Ok(Response::Transfer { token: token.clone(), size: item.file.metadata()?.len() })
        }
        Request::Restore(_) => {
            ensure!(item.upload, "Choose a record export to restore.");
            let mut file = transfers.remove(&token).unwrap().file;
            drop(transfers);
            file.rewind()?;
            let archive: Archive = serde_json::from_reader(BufReader::new(file)).context("Choose a readable otalk record export.")?;
            let who = Who { app: "inspector".into(), at: jiff::Timestamp::now().as_millisecond(), why: "Restore export".into(), ..Who::default() };
            let count = store.import(&archive, &who)?;
            Ok(Response::Restored(count))
        }
        Request::Cancel(_) => {
            transfers.remove(&token);
            Ok(Response::Done("Closed".into()))
        }
        _ => unreachable!(),
    }
}

pub(crate) fn copy(broker: &dyn Fn(Request) -> Result<Response>, path: &Path, replacing: Option<Identity>, upload: bool, stop: &AtomicBool, progress: impl Fn(u64, u64)) -> Result<Response> {
    let entry = Entry::open(path)?.context("The selected path no longer exists.")?;
    let check = || {
        ensure!(!stop.load(Ordering::Relaxed), "Transfer cancelled.");
        Ok::<_, anyhow::Error>(())
    };
    check()?;
    let Response::Transfer { token, size } = broker(if upload { Request::Upload } else { Request::Download })? else { bail!("The transfer could not start.") };
    let result = (|| {
        let mut offset = 0;
        if upload {
            let mut file = entry.read_file()?;
            let total = file.metadata()?.len();
            ensure!(total <= MAX, "This import exceeds the 256 MiB transfer limit.");
            let mut buf = vec![0; CHUNK];
            loop {
                check()?;
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                broker(Request::Write { token: token.clone(), offset, bytes: buf[..n].to_vec() })?;
                offset += n as u64;
                progress(offset, total);
            }
            ensure!(offset == total, "The file changed while reading it.");
            check()?;
            broker(Request::Restore(token.clone()))
        } else {
            let mut draft = entry.draft(0o600)?;
            while offset < size {
                check()?;
                let Response::Bytes(bytes) = broker(Request::Read { token: token.clone(), offset })? else { bail!("The export was interrupted.") };
                ensure!(!bytes.is_empty() && bytes.len() <= CHUNK && offset + bytes.len() as u64 <= size, "The export was incomplete.");
                draft.write(&bytes)?;
                offset += bytes.len() as u64;
                progress(offset, size);
            }
            draft.seal(None)?;
            check()?;
            match replacing {
                Some(id) => entry.replace(draft, &id, &System),
                None => entry.put_new(draft, &System),
            }
            .map_err(|_| anyhow::anyhow!("The export could not replace this file safely. Choose another name."))?;
            Ok(Response::Done("Exported shared records".into()))
        }
    })();
    if !upload || result.is_err() {
        let _ = broker(Request::Cancel(token));
    }
    result
}
