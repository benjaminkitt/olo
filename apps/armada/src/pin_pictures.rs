//! A pin's pictures as this app shows them (`picture` and `pictures` blocks). Each is
//! fetched from the host by its item as it is first drawn (`FileAsk::Get`, on a thread of
//! its own: never on the window's looper), and its bytes checked against the SHA-256 its
//! pin names. Those bytes are what is kept, by that hash (8 MB at most; a screenshot is
//! under one), so a picture shown again, or in two places (a builder's shot on its pin and
//! on its lead's), is fetched once. From them it is made, on a worker, at the very device
//! pixels each place draws it at, a texel a pixel: decoded there as a PNG or a JPEG and
//! nothing else ([`olo_kit::pictures::decode_only`]: the format read from its first bytes
//! before a decoder is made), resampled, and the decoded picture let go. Each size it is
//! drawn at is kept by itself, by the hash and that size.
//!
//! Until it is first made a box of its own shape stands in its place, so nothing moves
//! when it comes; one that can't be shown is that box saying why. Once shown it never goes
//! back to its box: at a size not made yet (the window or its column resized, the scale
//! changed) the size made nearest it stands, at its own pixels, cut to the box, until the
//! new size has rested [`RESIZE_REST`] (each size by itself), and is made then, if it is
//! still drawn. A drag makes one a place when it rests, never one a step. A size no place
//! drew at the last drawing is let go once another of the picture is made. A click opens it
//! whole in a window of its own ([`crate::picture_window`]), decoded for it on a worker.
//!
//! What the app holds: the bytes of the pictures the shown tree's pins name (the daemon
//! keeps a project's to 256 MB, twelve a pin), one made picture for each size drawn (a
//! pin's width at most, [`TALLEST`] high at most, four bytes a device pixel), and the whole
//! of the one each open window shows. [`MAKING_AT_ONCE`] are made at once, each decoded
//! whole first (160 MB at the limits): twelve shown at once never hold twelve decoded.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead as _, BufReader, Read as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use olo_armada_proto::files::{FileAnswer, FileAsk, MAX_FILES_HEADER};
use olo_kit::{RenderImage, SharedString, widgets::image_view::Rgba};
use sha2::Digest as _;

use crate::transport::ArmadaConn;

/// The most a pin's picture takes decoded, as straight RGBA: its pixels' limit.
const DECODED_MOST: u64 = olo_armada_proto::PIN_PICTURE_MAX_PIXELS * 4;

/// How long a picture's new size waits, still drawn, before it is made: a drag of the
/// window's edge makes none until it rests.
pub(crate) const RESIZE_REST: Duration = Duration::from_millis(200);

/// A size to make: its picture's hash, the size in device pixels, and the picture's bytes.
pub(crate) type ToMake = (String, (u32, u32), Arc<Vec<u8>>);

/// How many pictures are made at once: each is decoded whole first, so at most this many
/// decoded pictures are held at a time.
pub(crate) const MAKING_AT_ONCE: usize = 2;

/// A picture decoded: premultiplied RGBA, as the kit shows it.
pub(crate) struct Decoded {
    pub size: [usize; 2],
    pub rgba: Vec<u8>,
}

impl Rgba for Decoded {
    fn size(&self) -> [usize; 2] {
        self.size
    }
    fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// Why a picture can't be shown, in words; and whether it is the connection's trouble
/// (tried again), not the picture's (kept until its item changes or the link is new).
#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub why: String,
    pub link: bool,
}

/// Where a picture's bytes are.
#[derive(Clone)]
enum Got {
    Fetching,
    Bytes(Arc<Vec<u8>>),
    Failed(Failure),
}

/// Where a size of a picture is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Making {
    /// Drawn at, waiting to rest.
    Resting,
    /// Rested (or the first of it): waiting for a worker.
    Queued,
    /// On a worker.
    Working,
    Made,
}

/// A picture at one size it is drawn at.
#[derive(Clone)]
struct Size {
    img: Option<Arc<RenderImage>>,
    making: Making,
    /// The drawing it was last drawn in.
    drawn: u64,
}

/// A picture of the pins: its item, its bytes, and the sizes it is drawn at.
#[derive(Clone)]
struct Picture {
    item_id: String,
    got: Got,
    sizes: HashMap<(u32, u32), Size>,
}

impl Picture {
    /// Its made sizes no place drew at drawing `latest` let go, where one that is drawn is
    /// made (so a place never goes back to its box), and `keep`.
    fn let_go(&mut self, latest: u64, keep: Option<(u32, u32)>) {
        if self.sizes.iter().any(|(at, s)| s.img.is_some() && (s.drawn == latest || Some(*at) == keep)) {
            self.sizes.retain(|at, s| s.img.is_none() || s.drawn == latest || Some(*at) == keep);
        }
    }
}

/// What a picture block draws now.
pub(crate) enum Shown {
    /// Its box, until it comes.
    Waiting,
    /// Made `size` device pixels: the size it is drawn at, or the nearest made while that
    /// one rests or is made.
    Ready(Arc<RenderImage>, (u32, u32)),
    Failed(String),
}

/// What is to be started for a picture as it is drawn.
pub(crate) enum Start {
    Nothing,
    /// Its bytes fetched.
    Fetch,
    /// Its size, new, waits to rest: [`PinPictures::rested`] once [`PinPictures::rest`]
    /// is over.
    Rest,
}

/// Dropping a preview stops only its own reads. The tab may still be
/// using the same host and project.
struct Preview {
    scale: f32,
    stop: Arc<AtomicBool>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The pins' pictures, by their hash.
pub(crate) struct PinPictures {
    pictures: HashMap<String, Picture>,
    preview: Option<Preview>,
    /// The drawings of the pins so far: each size says the last it was drawn in.
    drawing: u64,
    /// Sizes to make, in turn, [`MAKING_AT_ONCE`] at once.
    queue: VecDeque<(String, (u32, u32))>,
    working: usize,
    /// The connection the failures were met on (the app's count of its connections).
    link: u64,
    /// How many were made: what showing them costs, said and tested.
    pub(crate) made_count: u64,
    /// How long a new size rests before it is made ([`RESIZE_REST`]; a test holds it).
    pub(crate) rest: Duration,
}

impl Default for PinPictures {
    fn default() -> Self {
        PinPictures { pictures: HashMap::new(), preview: None, drawing: 0, queue: VecDeque::new(), working: 0, link: 0, made_count: 0, rest: RESIZE_REST }
    }
}

impl PinPictures {
    pub(crate) fn prepare(&mut self, scale: f32) {
        self.preview = Some(Preview { scale, stop: Arc::default() });
    }

    pub(crate) fn scale(&self) -> f32 {
        self.preview.as_ref().map_or_else(olo_kit::scale_factor, |p| p.scale)
    }

    pub(crate) fn preview_stop(&self) -> Option<Arc<AtomicBool>> {
        self.preview.as_ref().map(|p| p.stop.clone())
    }

    pub(crate) fn fetching(&self) -> bool {
        self.pictures.values().any(|p| matches!(p.got, Got::Fetching))
    }

    /// A preview has a fixed width. Drop sizes used only at the previous
    /// width before starting another decode.
    pub(crate) fn keep_drawn_sizes(&mut self) {
        for picture in self.pictures.values_mut() {
            picture.sizes.retain(|_, size| size.drawn == self.drawing);
        }
    }

    /// The offscreen view shares the bytes and finished images by Arc.
    /// No worker or cancellation state crosses between windows.
    pub(crate) fn prepared(&self) -> Self {
        debug_assert!(!self.waiting());
        Self { pictures: self.pictures.clone(), ..Self::default() }
    }

    /// The pins are drawn again: what each place asks for from now on is of this drawing.
    pub(crate) fn begin_drawing(&mut self) {
        self.drawing += 1;
    }

    /// Picture `sha256` (item `item_id`), drawn `device` pixels: what to draw, and what to
    /// start for it. (Its making is started once the drawing is done: [`Self::next_make`].)
    pub(crate) fn shown(&mut self, sha256: &str, item_id: &str, device: (u32, u32)) -> (Shown, Start) {
        let drawing = self.drawing;
        // (Fetched as it is first drawn, once.)
        let picture = match self.pictures.entry(sha256.to_owned()) {
            std::collections::hash_map::Entry::Vacant(at) => {
                at.insert(Picture { item_id: item_id.to_owned(), got: Got::Fetching, sizes: HashMap::new() });
                return (Shown::Waiting, Start::Fetch);
            }
            std::collections::hash_map::Entry::Occupied(at) => at.into_mut(),
        };
        match &picture.got {
            Got::Failed(failure) => return (Shown::Failed(failure.why.clone()), Start::Nothing),
            Got::Fetching => return (Shown::Waiting, Start::Nothing),
            Got::Bytes(_) => {}
        }
        // (The first of it made at once, each place's; another size of one shown when it
        // has rested.)
        let none_made = !picture.sizes.values().any(|s| s.img.is_some());
        let start = match picture.sizes.entry(device) {
            std::collections::hash_map::Entry::Occupied(at) => {
                at.into_mut().drawn = drawing;
                Start::Nothing
            }
            std::collections::hash_map::Entry::Vacant(at) if none_made || self.preview.is_some() => {
                at.insert(Size { img: None, making: Making::Queued, drawn: drawing });
                self.queue.push_back((sha256.to_owned(), device));
                Start::Nothing
            }
            std::collections::hash_map::Entry::Vacant(at) => {
                at.insert(Size { img: None, making: Making::Resting, drawn: drawing });
                Start::Rest
            }
        };
        let own = picture.sizes.get(&device).and_then(|s| s.img.clone());
        let shown = match own {
            Some(img) => Shown::Ready(img, device),
            // (Until then the size made nearest it, at its own pixels.)
            None => picture
                .sizes
                .iter()
                .filter_map(|(at, s)| s.img.clone().map(|img| (*at, img)))
                .min_by_key(|(at, _)| (at.0.abs_diff(device.0), at.1.abs_diff(device.1)))
                .map_or(Shown::Waiting, |(at, img)| Shown::Ready(img, at)),
        };
        (shown, start)
    }

    /// Picture `sha256`'s size `device` has rested: to be made if a place drew it at the
    /// last drawing, else let go.
    pub(crate) fn rested(&mut self, sha256: &str, device: (u32, u32)) {
        let latest = self.drawing;
        let Some(picture) = self.pictures.get_mut(sha256) else { return };
        let Some(size) = picture.sizes.get_mut(&device) else { return };
        if size.making != Making::Resting {
            return;
        }
        if size.drawn == latest {
            size.making = Making::Queued;
            self.queue.push_back((sha256.to_owned(), device));
        } else {
            picture.sizes.remove(&device);
        }
    }

    /// The next size to make, with its picture's bytes, while fewer than
    /// [`MAKING_AT_ONCE`] are being made: each still drawn at the last drawing (one that
    /// isn't is let go). Asked between drawings, never during one.
    pub(crate) fn next_make(&mut self) -> Option<ToMake> {
        while self.working < MAKING_AT_ONCE {
            let (sha256, device) = self.queue.pop_front()?;
            let Some(picture) = self.pictures.get_mut(&sha256) else { continue };
            let Got::Bytes(bytes) = &picture.got else { continue };
            let bytes = bytes.clone();
            let Some(size) = picture.sizes.get_mut(&device) else { continue };
            if size.making != Making::Queued {
                continue;
            }
            if size.drawn != self.drawing {
                picture.sizes.remove(&device);
                continue;
            }
            size.making = Making::Working;
            self.working += 1;
            self.made_count += 1;
            return Some((sha256, device, bytes));
        }
        None
    }

    /// Picture `sha256`'s bytes, where they came.
    pub(crate) fn bytes(&self, sha256: &str) -> Option<Arc<Vec<u8>>> {
        match self.pictures.get(sha256).map(|p| &p.got) {
            Some(Got::Bytes(bytes)) => Some(bytes.clone()),
            _ => None,
        }
    }

    /// Picture `sha256` (item `item_id`)'s bytes, fetched already (the Pins tab's, for a
    /// pin drawn for its agent): not fetched again.
    pub(crate) fn seed(&mut self, sha256: &str, item_id: &str, bytes: Arc<Vec<u8>>) {
        self.pictures.entry(sha256.to_owned()).or_insert_with(|| Picture { item_id: item_id.to_owned(), got: Got::Bytes(bytes), sizes: HashMap::new() });
    }

    /// Whether a picture drawn is still on its way: its bytes, or a size of it being made.
    pub(crate) fn waiting(&self) -> bool {
        self.working > 0 || !self.queue.is_empty() || self.pictures.values().any(|p| matches!(p.got, Got::Fetching) || p.sizes.values().any(|s| s.making != Making::Made && s.img.is_none()))
    }

    pub(crate) fn fetched(&mut self, sha256: &str, got: Result<Arc<Vec<u8>>, Failure>) {
        if let Some(picture) = self.pictures.get_mut(sha256) {
            picture.got = got.map_or_else(Got::Failed, Got::Bytes);
        }
    }

    /// Picture `sha256` made `device` pixels, or why it couldn't be: kept where that size
    /// is still asked for; what it stood in for, drawn no more, let go.
    pub(crate) fn made(&mut self, sha256: &str, device: (u32, u32), img: Result<Arc<RenderImage>, String>) {
        self.working = self.working.saturating_sub(1);
        let latest = self.drawing;
        let Some(picture) = self.pictures.get_mut(sha256) else { return };
        match img {
            Err(why) => {
                picture.got = Got::Failed(Failure { why, link: false });
                picture.sizes.clear();
            }
            Ok(img) => {
                let Some(size) = picture.sizes.get_mut(&device).filter(|s| s.making == Making::Working) else { return };
                (size.img, size.making) = (Some(img), Making::Made);
                picture.let_go(latest, Some(device));
            }
        }
    }

    /// The pins now name `named` (each picture's hash and item), over connection `link`:
    /// the others let go, and sizes no place drew at the last drawing. A failure is kept
    /// until its picture's item changes or the connection is another; one of the
    /// connection's is tried again now.
    pub(crate) fn keep(&mut self, named: &[(&str, &str)], link: u64) {
        let new_link = std::mem::replace(&mut self.link, link) != link;
        let latest = self.drawing;
        self.pictures.retain(|sha, picture| {
            let Some((_, item_id)) = named.iter().find(|(s, _)| s == sha) else { return false };
            match &picture.got {
                Got::Failed(failure) => !failure.link && !new_link && picture.item_id == *item_id,
                _ => true,
            }
        });
        for picture in self.pictures.values_mut() {
            picture.let_go(latest, None);
        }
    }

    /// The sizes resting now, as their rests would end them (a test's).
    #[cfg(test)]
    pub(crate) fn resting(&self) -> Vec<(String, (u32, u32))> {
        self.pictures.iter().flat_map(|(sha, p)| p.sizes.iter().filter(|(_, s)| s.making == Making::Resting).map(move |(at, _)| (sha.clone(), *at))).collect()
    }

    /// The drawings of the pins so far (a test's).
    #[cfg(test)]
    pub(crate) fn drawings(&self) -> u64 {
        self.drawing
    }

    /// The sizes picture `sha256` is made at (a test's).
    #[cfg(test)]
    pub(crate) fn made_sizes(&self, sha256: &str) -> Vec<(u32, u32)> {
        let mut sizes: Vec<(u32, u32)> = self.pictures.get(sha256).map(|p| p.sizes.iter().filter(|(_, s)| s.img.is_some()).map(|(at, _)| *at).collect()).unwrap_or_default();
        sizes.sort_unstable();
        sizes
    }
}

/// Bounds concurrent SSH stdio picture downloads per underlying SSH connection
/// to at most 2 channels so a burst of pin screenshots never exhausts OpenSSH
/// `MaxSessions` on one host while never starving unrelated SSH hosts.
struct SshPictureGuard(Arc<crate::transport::SshPictureGate>);

impl SshPictureGuard {
    fn acquire(gate: Arc<crate::transport::SshPictureGate>, stop: Option<&AtomicBool>) -> Option<Self> {
        const MAX_SSH_PICTURE_FETCHES: usize = 2;
        gate.acquire_slot(MAX_SSH_PICTURE_FETCHES, stop).then(|| Self(gate))
    }
}

impl Drop for SshPictureGuard {
    fn drop(&mut self) {
        self.0.release_slot();
    }
}

/// Check for a closed preview between reads, including while a host
/// owes the header. The tab keeps its ordinary read timeout.
struct PictureStream<'a> {
    stream: std::os::unix::net::UnixStream,
    stop: Option<&'a AtomicBool>,
}

impl std::io::Read for PictureStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                return Err(std::io::Error::other("the preview ended"));
            }
            match self.stream.read(buf) {
                Err(e) if self.stop.is_some() && matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                result => return result,
            }
        }
    }
}

/// Item `item_id` of tree `tree_id`, fetched over `conn`: its bytes, checked against
/// `sha256`; or why not, in words.
pub(crate) fn fetch(conn: &ArmadaConn, tree_id: &str, item_id: &str, sha256: &str, stop: Option<&AtomicBool>) -> Result<Vec<u8>, Failure> {
    let link = |why: String| Failure { why, link: true };
    let refused = |why: String| Failure { why, link: false };
    let _ssh_guard = match conn.ssh_picture_gate() {
        Some(gate) => Some(SshPictureGuard::acquire(gate, stop).ok_or_else(|| link("the preview ended".into()))?),
        None => None,
    };
    let ask = FileAsk::Get { tree_id: tree_id.to_owned(), item_id: item_id.to_owned() };
    let (stream, quic_cancel) = conn.open_files_until(ask, stop.map(crate::transfers::Cancel::user)).map_err(link)?;
    let mut reader = BufReader::with_capacity(64 * 1024, PictureStream { stream, stop });
    // Declared AFTER `reader` so early returns drop `quic_guard` first and reset the QUIC
    // stream before closing the local socketpair signals EOF.
    let mut quic_guard = crate::transport::CancelOnDrop::arm(quic_cancel);
    let timeout = if stop.is_some() { crate::transfers::STOP_HEARD } else { Duration::from_secs(60) };
    reader.get_ref().stream.set_read_timeout(Some(timeout)).map_err(|e| link(e.to_string()))?;
    let mut line = String::new();
    reader.by_ref().take(MAX_FILES_HEADER as u64).read_line(&mut line).map_err(|e| link(e.to_string()))?;
    if line.is_empty() {
        return Err(link(olo_kit::tr!("the host ended the connection").to_owned()));
    }
    let first: FileAnswer = serde_json::from_str(&line).map_err(|_| refused(olo_kit::tr!("the host’s answer wasn’t understood").to_owned()))?;
    if !first.ok {
        return Err(refused(first.why()));
    }
    if first.size > olo_armada_proto::PIN_PICTURE_MAX_BYTES {
        return Err(refused(olo_kit::tr!("it is bigger than a pin’s picture can be").to_owned()));
    }
    let mut bytes = Vec::with_capacity(first.size as usize);
    reader.take(first.size).read_to_end(&mut bytes).map_err(|e| link(e.to_string()))?;
    if bytes.len() as u64 != first.size {
        return Err(link(olo_kit::tr!("it ended before all of it came").to_owned()));
    }
    let digest: String = sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if digest != sha256 {
        return Err(refused(olo_kit::tr!("its bytes aren’t the ones its pin names").to_owned()));
    }
    quic_guard.disarm();
    Ok(bytes)
}

/// `bytes` decoded whole, premultiplied: a PNG or a JPEG and nothing else; or why not.
/// One decoded picture a decode: an RGBA one is taken over, not copied (a copy held two,
/// 33 MB for a 2560 × 1600 shot, and two making at once could hold four).
pub(crate) fn decode(bytes: &[u8]) -> Result<Decoded, String> {
    let img = olo_kit::pictures::decode_only(bytes, DECODED_MOST).ok_or_else(|| olo_kit::tr!("it can’t be read as a PNG or a JPEG").to_owned())?.into_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let mut rgba = img.into_raw();
    olo_kit::pictures::premultiply(&mut rgba);
    Ok(Decoded { size, rgba })
}

/// `bytes` made `device` pixels (decoded, resampled, the decoded picture let go); or why
/// not. On a worker.
pub(crate) fn make(bytes: &[u8], device: (u32, u32)) -> Result<Arc<RenderImage>, String> {
    let made = {
        let decoded = decode(bytes)?;
        let from = (decoded.size[0] as u32, decoded.size[1] as u32);
        olo_kit::pictures::resampled(&decoded.rgba, from, device).ok_or_else(|| olo_kit::tr!("it couldn’t be drawn at this size").to_owned())
    };
    // (The decoded picture, 16 MB for a 2560 × 1600 shot, goes back to the system: the
    // allocator kept what twelve shots' making freed, 48 MB more at rest, measured.)
    #[cfg(target_env = "gnu")]
    // SAFETY: glibc's own call, with no arguments of ours to get wrong.
    unsafe {
        libc::malloc_trim(0);
    }
    made
}

/// What a picture block shows of picture `size` pixels `width` points across at most, and
/// [`TALLEST`] high: never more than its pixels at `scale` (it is never enlarged), its own
/// shape. Its size in points, and in device pixels.
pub(crate) fn fitted(size: (u32, u32), width: f32, scale: f32) -> ((f32, f32), (u32, u32)) {
    let (nw, nh) = (size.0.max(1) as f32 / scale, size.1.max(1) as f32 / scale);
    let k = (width / nw).min(TALLEST / nh).min(1.0);
    let (w, h) = ((nw * k).max(1.0), (nh * k).max(1.0));
    ((w, h), (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1)))
}

/// The tallest a picture is drawn in a pin, in points (a tall one is fitted to it).
pub(crate) const TALLEST: f32 = 480.0;

/// (A word for its tip, for agents.)
pub(crate) fn said_of(name: &str, width: u32, height: u32, size: u64, sha256: &str) -> SharedString {
    SharedString::from(format!("{name} · {width} × {height} · {} · SHA-256 {sha256}", olo_armada_proto::files::size_said(size)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_picture_fetch_gate_is_scoped_per_ssh_connection() {
        use crate::transport::test_rpc::{MockRpcController, ssh_conn};
        use std::sync::atomic::Ordering::SeqCst;
        const HANG: Duration = Duration::from_secs(10);

        let ctrl_a = MockRpcController::new();
        ctrl_a.set_keep_commands_open(true);
        let conn_a = ssh_conn(ctrl_a.clone());

        let payload = b"ping";
        let sha: String = sha2::Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
        let ctrl_b = MockRpcController::new();
        ctrl_b.set_stdout(vec![format!("{{\"ok\":true,\"size\":{}}}\n", payload.len()).into_bytes(), payload.to_vec()]);
        let conn_b = ssh_conn(ctrl_b.clone());

        // Start 2 stalled SSH picture downloads on host A, saturating host A's 2 permits.
        let mut stalled_a = Vec::new();
        for i in 0..2 {
            let ca = conn_a.clone();
            let sha_a = sha.clone();
            stalled_a.push(std::thread::spawn(move || fetch(&ca, "site", &format!("item-{i}"), &sha_a, None)));
        }
        ctrl_a.wait_until("two SSH picture fetches active on host A", HANG, |c| c.streams_opened.load(SeqCst) == 2);

        // A 3rd fetch on a clone of host A must block deterministically on host A's 2-permit gate.
        let gate_a = conn_a.ssh_picture_gate().expect("SSH connection has picture gate");
        let ca_third = conn_a.clone();
        let sha_third = sha.clone();
        let third_a = std::thread::spawn(move || fetch(&ca_third, "site", "item-2", &sha_third, None));
        assert!(gate_a.wait_for_waiters(1, HANG), "3rd fetch on host A must reach the 2-permit wait");
        assert_eq!(ctrl_a.streams_opened.load(SeqCst), 2, "3rd fetch on same SSH connection must wait on its 2-permit gate");

        // A preview queued behind the tab can end without opening a
        // third channel or interrupting either of the tab's reads.
        let (done, ended) = std::sync::mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (preview, ca, wanted) = (stop.clone(), conn_a.clone(), sha.clone());
        let worker = std::thread::spawn(move || {
            let _ = done.send(fetch(&ca, "site", "preview", &wanted, Some(&preview)));
        });
        assert!(gate_a.wait_for_waiters(2, HANG), "the preview did not reach the SSH gate");
        stop.store(true, SeqCst);
        assert!(ended.recv_timeout(HANG).expect("the cancelled preview is still waiting behind the tab").is_err());
        worker.join().unwrap();

        // An unrelated SSH host B must progress and finish while host A stays full at 2.
        let (b_tx, b_rx) = std::sync::mpsc::channel();
        let cb = conn_b.clone();
        let sha_b = sha.clone();
        let b_thread = std::thread::spawn(move || {
            let _ = b_tx.send(fetch(&cb, "site", "b-item", &sha_b, None));
        });
        let b_res = b_rx.recv_timeout(HANG);
        assert_eq!(ctrl_a.streams_opened.load(SeqCst), 2, "host A must still hold the 3rd fetch while both A permits are active");

        // Release ONE stalled session on host A and confirm the 3rd fetch immediately takes the freed permit.
        let sessions = ctrl_a.sessions.lock().unwrap().clone();
        let rt_close = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt_close.block_on(async {
            if let Some(first) = sessions.first() {
                let _ = first.handle.eof(first.id).await;
                let _ = first.handle.close(first.id).await;
            }
        });
        ctrl_a.wait_until("3rd fetch opened on host A after one permit freed", HANG, |c| c.streams_opened.load(SeqCst) == 3);

        // Close remaining host A sessions so cleanup threads exit promptly.
        let sessions_rest = ctrl_a.sessions.lock().unwrap().clone();
        rt_close.block_on(async {
            for s in sessions_rest {
                let _ = s.handle.eof(s.id).await;
                let _ = s.handle.close(s.id).await;
            }
        });
        for h in stalled_a {
            let _ = h.join();
        }
        let _ = third_a.join();
        let _ = b_thread.join();

        assert_eq!(b_res.expect("host B must not be blocked by host A's SSH picture gate").unwrap(), payload);
    }
}
