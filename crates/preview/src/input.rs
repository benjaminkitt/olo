//! Where a media file's bytes come from: a file on disk, or anything else
//! that can be read and seeked.
//! Each decoder (pictures, sound) opens its own reader, of one file.

use std::{
    fs::File,
    io::{self, Read, Seek},
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

pub trait ReadSeek: Read + Seek + Send + Sync {}
impl<T: Read + Seek + Send + Sync> ReadSeek for T {}

type Opener = dyn Fn() -> io::Result<(Box<dyn ReadSeek>, u64)> + Send + Sync;

#[derive(Clone)]
pub struct Input {
    open: Arc<Opener>,
    /// The file at the time the preview worker opened it for the player.
    pub(crate) identity: Option<olo_kit_base::files::Identity>,
    /// The format, as a file extension ("mp4", "webm", "mp3"…), a hint.
    pub ext: String,
    /// What to call it in warnings.
    pub name: String,
}

impl Input {
    /// `path`'s bytes. Each reader is of the file that the first open
    /// found there, which is held from then on. A film's header, the
    /// probes after it, its pictures and its sound all read that file,
    /// even if another file takes its name meanwhile.
    pub fn file(path: &Path) -> Input {
        Input::of_entry(path, None)
    }

    /// `path`'s bytes, of `entry`, the file at `path` that
    /// `load::regular_entry` found and is held: the one a film's facts
    /// and poster were read from.
    pub(crate) fn held(path: &Path, entry: File, metadata: &std::fs::Metadata) -> Input {
        Input::of_entry(path, Some((entry, olo_kit_base::files::Identity::of(metadata))))
    }

    fn of_entry(path: &Path, entry: Option<(File, olo_kit_base::files::Identity)>) -> Input {
        let p = path.to_owned();
        let (entry, identity) = entry.unzip();
        let held: Mutex<Option<File>> = Mutex::new(entry);
        Input {
            identity,
            open: Arc::new(move || {
                let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
                let entry = match held.as_ref() {
                    Some(entry) => entry,
                    None => &*held.insert(crate::load::regular_entry(&p)?.0),
                };
                let file = crate::load::reopen_regular_file(entry)?;
                // (Its length now: a recording still being written grows.)
                let size = file.metadata()?.len();
                Ok((Box::new(file) as Box<dyn ReadSeek>, size))
            }),
            ext: path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default(),
            name: path.display().to_string(),
        }
    }

    /// `open` gives a fresh reader at the start, and the size in bytes.
    pub fn new(ext: &str, name: &str, open: impl Fn() -> io::Result<(Box<dyn ReadSeek>, u64)> + Send + Sync + 'static) -> Input {
        Input { open: Arc::new(open), identity: None, ext: ext.to_lowercase(), name: name.into() }
    }

    pub fn open(&self) -> Result<(Box<dyn ReadSeek>, u64), String> {
        (self.open)().map_err(|e| e.to_string())
    }

    /// Matroska or WebM rather than MPEG-4.
    pub fn matroska(&self) -> bool {
        matches!(self.ext.as_str(), "mkv" | "webm" | "mka")
    }
}

/// A reader as symphonia takes it.
pub struct Source {
    pub reader: Box<dyn ReadSeek>,
    pub size: u64,
}

impl Read for Source {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Seek for Source {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.reader.seek(pos)
    }
}

impl symphonia::core::io::MediaSource for Source {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every reader of a file's input reads the file its first open
    /// found: the probes after a film's header, its pictures and its
    /// sound all read one film, though another file took its name
    /// meanwhile.
    #[test]
    fn every_reader_is_of_the_file_first_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("film.mp4");
        std::fs::write(&path, b"first").unwrap();
        let read = |input: &Input| {
            let (mut reader, size) = input.open().unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            (String::from_utf8(bytes).unwrap(), size)
        };
        let input = Input::file(&path);
        assert_eq!(read(&input), ("first".to_owned(), 5));
        let other = dir.path().join("other.mp4");
        std::fs::write(&other, b"another film").unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert_eq!(read(&input), ("first".to_owned(), 5));
        assert_eq!(read(&input.clone()), ("first".to_owned(), 5));
        // (A new input of the name is of the file there now.)
        assert_eq!(read(&Input::file(&path)), ("another film".to_owned(), 12));
    }
}
