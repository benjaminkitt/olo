//! PDF documents, rendered by hayro (pure Rust). The worker keeps the
//! document open and renders pages as the preview scrolls to them, so a
//! thousand-page PDF costs no more than the pages on screen.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use crate::Bitmap;
use hayro::{PixmapSettings, RenderCache, RenderSettings, hayro_interpret::InterpreterSettings, hayro_syntax::Pdf, vello_cpu::color::palette::css::WHITE};

use super::load::{Body, Send, Update, read_document};

/// Pages are rendered this tall, in pixels: sharp at 2× in a preview that
/// fills most of the screen.
const PAGE_PX: f32 = 1800.0;

pub fn load(path: &Path, cancel: &Arc<AtomicBool>, send: Send) {
    let data = match read_document(path, |_| {}, || cancel.load(Ordering::Relaxed)) {
        Err(_) if cancel.load(Ordering::Relaxed) => return,
        Ok((d, _)) => Arc::new(d),
        Err(e) => return send(Update::Failed(e)),
    };
    let pdf = match Pdf::new(data) {
        Ok(p) => p,
        Err(hayro::hayro_syntax::LoadPdfError::Decryption(_)) => {
            return send(Update::Failed("This PDF is protected by a password.".into()));
        }
        Err(_) => return send(Update::Failed(olo_kit_base::words::tr("This PDF can’t be read.").into())),
    };
    let pages = pdf.pages();
    let n = pages.len();
    if n == 0 {
        return send(Update::Failed("This PDF has no pages.".into()));
    }
    let page_size = pages[0].render_dimensions();
    let (want, wanted) = mpsc::channel::<usize>();
    let count = olo_kit_base::words::count(n as u64, "1 page", "{n} pages");
    let note = super::load::counted(olo_kit_base::words::tr_keyed("PDF Document", "PDF document"), &count);
    let px = Arc::new(std::sync::atomic::AtomicU64::new(0));
    send(Update::Body(Body::Pages { pages: vec![None; n], page_size, note, want, every: false, words: Vec::new(), px: px.clone() }));

    let cache = RenderCache::new();
    let settings = InterpreterSettings::default();
    let render = |i: usize, pixels: u64| {
        let page = &pages[i];
        let (w, h) = page.render_dimensions();
        let limit = super::load::MAX_ZOOMABLE as f32 / w.max(h).max(1.0);
        let k = if pixels == 0 { (PAGE_PX / h.max(1.0)).clamp(0.25, 6.0).min(limit) } else { (pixels as f32 / w.max(h).max(1.0)).min(limit) };
        let pix = hayro::render(page, &cache, &settings, &RenderSettings::default(), &PixmapSettings { x_scale: k, y_scale: k, bg_color: WHITE });
        let size = [pix.width() as usize, pix.height() as usize];
        Arc::new(Bitmap::from_rgba_premultiplied(size, pix.data_as_u8_slice().to_vec()))
    };
    // The first page right away; then whatever the preview asks for.
    send(Update::Page(0, render(0, 0)));
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        match wanted.recv_timeout(Duration::from_millis(200)) {
            Ok(i) if i < n => send(Update::Page(i, render(i, px.load(Ordering::Relaxed)))),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}
