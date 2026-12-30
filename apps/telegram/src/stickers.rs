//! Animated stickers played: Lottie ones (`olo_images::lottie`) and video
//! ones (WebM, VP9 with alpha: `olo_images::webm`), told apart by their
//! files' first bytes. The whole file is fetched when the sticker is
//! first drawn, read once on the worker, and drawn there a frame at a
//! time: a Lottie one at the very size the bubble shows it
//! (`snap_centred`'s device pixels: one to one, nothing resampled), a
//! video one decoded at its own size (512 pixels; the bubble scales it, as
//! it does photos and videos), its decoders kept on the worker while it's
//! in view. Each frame is drawn into the conversation as it comes, and
//! the next is asked for when it's due, by a timer: nothing is polled,
//! and the conversation is drawn once a frame, no more.
//!
//! A sticker plays once as it comes into view, and again for as long as
//! the pointer is over it; then it rests on its first frame (drawn at its
//! size too, sharper than Telegram's thumbnail). Out of view it stops and
//! lets its frames go (and plays again when it's back); frames replaced
//! go from the window's atlas when the conversation next paints.

use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use olo_images::{
    lottie::{self, Lottie, Painter},
    webm::{self, Webm},
};
use olo_kit::{Proxy, RenderImage};
use olo_tg::{ChatId, MsgId};
use olo_xdg::file;

#[cfg(test)]
#[path = "../../../tools/dev/test_dir.rs"]
mod test_dir;

pub type Key = (ChatId, MsgId, Option<olo_tg::AttachmentId>);

/// A sticker's animation, read.
#[derive(Clone)]
pub enum Anim {
    Lottie(Arc<Lottie>),
    Video(Arc<Webm>),
}

impl Anim {
    /// From a file's bytes: a WebM (EBML's magic), else Lottie.
    fn read(path: &std::path::Path) -> Result<Anim, String> {
        let mut file = file::open_regular(path).map_err(|e| e.to_string())?;
        let mut header = [0; 4];
        file.read_exact(&mut header).map_err(|e| e.to_string())?;

        let video = header == [0x1a, 0x45, 0xdf, 0xa3];
        let limit = if video {
            webm::MOST_BYTES as u64
        } else if header.starts_with(&[0x1f, 0x8b]) {
            // Leave room for gzip's overhead. The Lottie decoder bounds the unpacked JSON.
            lottie::MOST_BYTES + (1 << 20)
        } else {
            lottie::MOST_BYTES
        };
        let bytes = file::read_bounded(file, limit).map_err(|e| e.to_string())?;
        if video { Webm::read(&bytes).map(|v| Anim::Video(Arc::new(v))) } else { Lottie::read(&bytes).map(|l| Anim::Lottie(Arc::new(l))) }
    }

    fn duration(&self) -> Duration {
        match self {
            Anim::Lottie(l) => l.duration(),
            Anim::Video(v) => Duration::from_secs_f64(v.duration),
        }
    }

    /// Its first frame.
    fn first(&self) -> f64 {
        match self {
            Anim::Lottie(l) => l.frames().start,
            Anim::Video(_) => 0.0,
        }
    }

    /// The frame showing `t` in (looping): a Lottie frame's number, a
    /// video's frame's index.
    fn frame_at(&self, t: Duration) -> f64 {
        match self {
            Anim::Lottie(l) => l.frame_at(t),
            Anim::Video(v) => v.frame_at(t.as_secs_f64()) as f64,
        }
    }

    /// From `elapsed` playing, how long till the next frame's time.
    fn next_in(&self, elapsed: Duration) -> Duration {
        match self {
            Anim::Lottie(l) => {
                let at = elapsed.as_secs_f64() * l.frame_rate();
                Duration::from_secs_f64((at.floor() + 1.0 - at) / l.frame_rate())
            }
            Anim::Video(v) => {
                let d = v.duration.max(1e-3);
                let t = elapsed.as_secs_f64();
                let into = t.rem_euclid(d);
                let i = v.frame_at(t);
                let next = if i + 1 < v.len() { v.time_of(i + 1) } else { d };
                Duration::from_secs_f64((next - into).max(0.001))
            }
        }
    }

    /// The size its frames are drawn at, for one shown `size` device
    /// pixels: a Lottie one's that size, a video's its own.
    fn drawn_size(&self, size: (u16, u16)) -> (u16, u16) {
        match self {
            Anim::Lottie(_) => size,
            Anim::Video(v) => (v.width.clamp(1, 4096) as u16, v.height.clamp(1, 4096) as u16),
        }
    }
}

/// From the worker.
pub enum Msg {
    Read(Key, Result<Anim, String>),
    Frame { key: Key, generation: u64, frame: f64, size: (u16, u16), image: Arc<RenderImage> },
}

enum Job {
    Read(Key, PathBuf),
    Paint {
        key: Key,
        generation: u64,
        anim: Anim,
        frame: f64,
        size: (u16, u16),
    },
    /// Out of view: a video's decoders go.
    Forget(Key),
}

#[derive(Default)]
struct Sticker {
    anim: Option<Anim>,
    reading: bool,
    failed: bool,
    /// Playing since (None: resting on its first frame).
    since: Option<Instant>,
    /// Come into view before it was read: it plays once it is.
    to_play: bool,
    hovered: bool,
    /// The device size it's shown at.
    size: (u16, u16),
    /// The frame shown: its number, size, picture.
    shown: Option<(f64, (u16, u16), Arc<RenderImage>)>,
    /// A frame asked of the worker and not come yet.
    asked: Option<(f64, (u16, u16))>,
    /// Frames asked before it last stopped are no use.
    generation: u64,
}

pub struct Stickers {
    stickers: HashMap<Key, Sticker>,
    /// Drawn in the conversation's last paint.
    visible: HashSet<Key>,
    work: mpsc::Sender<Job>,
    /// Pictures replaced, to drop from the window's atlas.
    pub dropped: Vec<Arc<RenderImage>>,
    /// Playing stickers whose frame due was already shown (as a play
    /// begins on the first frame it rests on): when to ask again. The
    /// caller sets the timers (`take_due`).
    due: Vec<(Key, Duration)>,
}

/// Animations kept read (not drawn) for chats left.
const KEPT: usize = 32;

impl Stickers {
    pub fn new(proxy: Proxy) -> Stickers {
        let (work, jobs) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new().name("telegram-stickers".into()).spawn(move || {
            // A painter for the size last asked (a sticker's, at the
            // window's scale): its buffers kept. Each video in view: its
            // decoders, where they've got to.
            let mut painter: Option<Painter> = None;
            let mut players: HashMap<Key, webm::Player> = HashMap::new();
            while let Ok(job) = jobs.recv() {
                match job {
                    Job::Read(key, path) => proxy.send(Msg::Read(key, Anim::read(&path))),
                    Job::Forget(key) => _ = players.remove(&key),
                    Job::Paint { key, generation, anim, frame, size } => {
                        let bgra = match &anim {
                            Anim::Lottie(lottie) => {
                                let p = match &mut painter {
                                    Some(p) if p.size() == size => p,
                                    p => p.insert(Painter::new(size.0, size.1)),
                                };
                                let Ok(px) = p.paint(lottie, frame) else { continue };
                                let mut bgra = px.to_vec();
                                lottie::to_straight_bgra(&mut bgra);
                                bgra
                            }
                            Anim::Video(v) => {
                                let Ok(mut px) = players.entry(key).or_default().frame(v, frame as usize) else { continue };
                                for p in px.as_chunks_mut::<4>().0 {
                                    p.swap(0, 2);
                                }
                                px
                            }
                        };
                        let Some(buf) = image::RgbaImage::from_raw(u32::from(size.0), u32::from(size.1), bgra) else { continue };
                        let image = Arc::new(RenderImage::new([image::Frame::new(buf)]));
                        proxy.send(Msg::Frame { key, generation, frame, size, image });
                    }
                }
            }
        });
        Stickers { stickers: HashMap::new(), visible: HashSet::new(), work, dropped: Vec::new(), due: Vec::new() }
    }

    /// Whether `key` is an animated sticker being shown (for the pointer
    /// coming over it or leaving).
    pub fn is_shown(&self, key: (ChatId, MsgId)) -> bool {
        self.visible.iter().any(|&(chat, id, _)| (chat, id) == key)
    }

    /// An animated sticker drawn now, `size` device pixels, its whole
    /// file at `file` once it's here, the pointer over it or not: the
    /// picture to draw (None: its thumbnail, till a frame comes). Asks
    /// for the frame due.
    pub fn shown(&mut self, key: Key, file: Option<&std::path::Path>, size: (u16, u16), hovered: bool, now: Instant) -> Option<Arc<RenderImage>> {
        let new_in_view = self.visible.insert(key);
        let s = self.stickers.entry(key).or_default();
        s.size = size;
        s.to_play |= new_in_view;
        if s.anim.is_none() {
            if let Some(path) = file
                && !s.reading
                && !s.failed
            {
                s.reading = true;
                let _ = self.work.send(Job::Read(key, path.to_owned()));
            }
            return None;
        }
        // Into view, or the pointer onto it: it plays.
        if (std::mem::take(&mut s.to_play) || hovered && !s.hovered) && s.since.is_none() {
            s.since = Some(now);
            s.generation += 1;
        }
        s.hovered = hovered;
        let image = s.shown.as_ref().map(|f| f.2.clone());
        self.ask(key, now);
        image
    }

    /// The conversation painted: those not drawn this time are out of view.
    pub fn painted(&mut self, drawn: &HashSet<Key>) {
        let gone: Vec<Key> = self.visible.iter().filter(|k| !drawn.contains(k)).copied().collect();
        for key in gone {
            self.visible.remove(&key);
            if let Some(s) = self.stickers.get_mut(&key) {
                s.since = None;
                s.to_play = false;
                s.hovered = false;
                s.asked = None;
                s.generation += 1;
                if let Some((_, _, img)) = s.shown.take() {
                    self.dropped.push(img);
                }
                if matches!(s.anim, Some(Anim::Video(_))) {
                    let _ = self.work.send(Job::Forget(key));
                }
            }
        }
        // Read ones not in view: a few kept, for coming back.
        if self.stickers.len() > KEPT {
            let visible = &self.visible;
            let mut idle: Vec<Key> = self.stickers.keys().filter(|k| !visible.contains(k)).copied().collect();
            idle.truncate(self.stickers.len() - KEPT);
            for k in idle {
                self.stickers.remove(&k);
            }
        }
    }

    /// The frame due now for `key`, asked of the worker unless it's shown
    /// or asked already. Past its one time through (and not hovered), it
    /// stops, and its first frame is asked for to rest on.
    pub fn ask(&mut self, key: Key, now: Instant) {
        if !self.visible.contains(&key) {
            return;
        }
        let Some(s) = self.stickers.get_mut(&key) else { return };
        let Some(anim) = s.anim.clone() else { return };
        let mut frame = anim.first();
        if let Some(since) = s.since {
            let t = now.saturating_duration_since(since);
            if t >= anim.duration() && !s.hovered {
                s.since = None;
                s.generation += 1;
            } else {
                frame = anim.frame_at(t);
            }
        }
        let size = anim.drawn_size(s.size);
        let want = (frame, size);
        if s.asked.is_some() {
            return;
        }
        if s.shown.as_ref().is_some_and(|f| (f.0, f.1) == want) {
            // Shown already: playing, the next one when it's due.
            if let Some(wait) = next_frame(s) {
                self.due.push((key, wait));
            }
            return;
        }
        s.asked = Some(want);
        let _ = self.work.send(Job::Paint { key, generation: s.generation, anim, frame, size });
    }

    /// Timers to set: after each, [`Stickers::ask`] for that sticker.
    pub fn take_due(&mut self) -> Vec<(Key, Duration)> {
        std::mem::take(&mut self.due)
    }

    /// From the worker. True if the conversation should be drawn again;
    /// with when the next frame is due, if it's playing.
    pub fn message(&mut self, msg: Msg) -> (bool, Option<(Key, Duration)>) {
        match msg {
            Msg::Read(key, r) => {
                let Some(s) = self.stickers.get_mut(&key) else { return (false, None) };
                s.reading = false;
                match r {
                    Ok(a) => s.anim = Some(a),
                    Err(e) => {
                        tracing::debug!("telegram: an animated sticker couldn’t be read: {e}");
                        s.failed = true;
                    }
                }
                (true, None)
            }
            Msg::Frame { key, generation, frame, size, image } => {
                let Some(s) = self.stickers.get_mut(&key).filter(|_| self.visible.contains(&key)) else {
                    self.dropped.push(image);
                    return (false, None);
                };
                s.asked = None;
                if generation != s.generation {
                    // Asked before it began again (or stopped): what's due
                    // now is asked instead.
                    self.dropped.push(image);
                    self.ask(key, Instant::now());
                    return (false, None);
                }
                if let Some((_, _, old)) = s.shown.replace((frame, size, image)) {
                    self.dropped.push(old);
                }
                // Playing: the next frame at the next frame's time.
                (true, next_frame(s).map(|wait| (key, wait)))
            }
        }
    }
}

/// Playing: how long till its next frame's time.
fn next_frame(s: &Sticker) -> Option<Duration> {
    Some(s.anim.as_ref()?.next_in(s.since?.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::CString, fs, process::Command, thread};

    #[test]
    fn opening_a_sticker_does_not_wait_for_a_fifo_writer() {
        const PIPE: &str = "OLO_TEST_STICKER_PIPE";
        if let Some(path) = std::env::var_os(PIPE) {
            assert!(Anim::read(std::path::Path::new(&path)).is_err());
            return;
        }
        let dir = test_dir::new("sticker-pipe-");
        let path = dir.path().join("sticker");
        let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: The name is NUL-terminated and inside the fixture directory.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "stickers::tests::opening_a_sticker_does_not_wait_for_a_fifo_writer"])
            .env_clear()
            .env(PIPE, &path)
            .env("TMPDIR", dir.path())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("opening the sticker pipe did not return");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn reading_a_plain_lottie_sticker_checks_its_byte_limit() {
        let dir = test_dir::new("sticker-size-");
        let path = dir.path().join("sticker");
        let mut json = lottie::HEART.as_bytes().to_vec();
        json.resize(lottie::MOST_BYTES as usize, b' ');
        fs::write(&path, &json).unwrap();
        assert!(matches!(Anim::read(&path), Ok(Anim::Lottie(l)) if l.size() == (512, 512)));
        json.push(b' ');
        fs::write(&path, &json).unwrap();
        assert!(Anim::read(&path).is_err());
    }

    #[test]
    fn reading_a_gzip_lottie_sticker_checks_its_packed_limit() {
        let dir = test_dir::new("sticker-gzip-size-");
        let path = dir.path().join("sticker");
        fs::write(&path, lottie::heart_tgs()).unwrap();
        assert!(matches!(Anim::read(&path), Ok(Anim::Lottie(l)) if l.size() == (512, 512)));
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_len(lottie::MOST_BYTES + (1 << 20) + 1).unwrap();
        assert!(Anim::read(&path).is_err());
    }

    #[test]
    fn the_webm_signature_selects_the_video_reader() {
        fn element(id: &[u8], data: &[u8]) -> Vec<u8> {
            let size = (0x1000_0000 | data.len() as u32).to_be_bytes();
            [id, &size, data].concat()
        }

        // Wrap the first VP9 frame from the video tests in a one-track WebM.
        let ivf = include_bytes!("../../../crates/vaapi/tests/data/vp9-25fps.ivf");
        let frame_size = u32::from_le_bytes(ivf[32..36].try_into().unwrap()) as usize;
        let frame = &ivf[44..44 + frame_size];
        let block = element(b"\xa3", &[b"\x81\0\0\x80".as_slice(), frame].concat());
        let cluster = element(b"\x1f\x43\xb6\x75", &[b"\xe7\x81\0".as_slice(), &block].concat());
        let info = element(b"\x15\x49\xa9\x66", b"\x4d\x80\x83Olo\x57\x41\x83Olo");
        let video = element(b"\xe0", b"\xb0\x82\x01\x40\xba\x81\xf0");
        let track = element(b"\xae", &[b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\x86\x85V_VP9".as_slice(), &video].concat());
        let tracks = element(b"\x16\x54\xae\x6b", &track);
        let segment = element(b"\x18\x53\x80\x67", &[info, tracks, cluster].concat());
        let header = element(b"\x1a\x45\xdf\xa3", b"\x42\x82\x84webm\x42\x87\x81\x04\x42\x85\x81\x02");

        let dir = test_dir::new("sticker-webm-");
        let path = dir.path().join("sticker");
        fs::write(&path, [header, segment].concat()).unwrap();
        match Anim::read(&path) {
            Ok(Anim::Video(video)) => assert_eq!((video.width, video.height, video.len()), (320, 240, 1)),
            Ok(Anim::Lottie(_)) => panic!("the WebM was read as Lottie"),
            Err(e) => panic!("{e}"),
        }
        fs::File::options().write(true).open(&path).unwrap().set_len(webm::MOST_BYTES as u64 + 1).unwrap();
        assert!(Anim::read(&path).is_err());
    }
}
