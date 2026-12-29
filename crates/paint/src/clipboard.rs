//! Copy offers a transparent PNG to other applications. Cut waits for
//! the display to accept the copy before it removes any pixels.

use std::sync::{Arc, atomic::AtomicBool};

use olo_kit::{ClipboardItem, Cx, clipboard};

use super::{
    Document, Job, Message, Outcome, Reply, Workspace,
    bitmap::{Area, CLEAR, Dot, Layer, TOO_LARGE, check},
    format,
};

const TYPES: &[&str] = &["image/png", "image/webp", "image/tiff", "image/jpeg", "image/bmp", "image/gif"];

impl Document {
    pub fn copy_png(&self, merged: bool, stop: &AtomicBool) -> Result<Vec<u8>, String> {
        let area = self.bounds();
        let (width, height) = (area.width(), area.height());
        let cols = self.cols();
        let mut pixels = Vec::with_capacity(width * height);
        for y in area.first.1..=area.last.1 {
            check(stop)?;
            for x in area.first.0..=area.last.0 {
                let dot = Dot(x, y);
                pixels.push(if !self.selected(dot) {
                    CLEAR
                } else if merged {
                    self.sample(dot)
                } else {
                    self.current().edit_pixel(cols, dot)
                });
            }
        }
        let source = Document { width, height, layers: vec![Layer::from_pixels(width, height, &pixels)], active: 0, selection: None, composite: Default::default() };
        format::png(&source, None, stop)
    }

    pub fn paste(&mut self, bytes: &[u8], stop: &AtomicBool) -> Result<(), String> {
        if !self.can_add() {
            return Err(TOO_LARGE.into());
        }
        if bytes.starts_with(b"OloPaint") {
            return Err("Copy a bitmap image first.".into());
        }
        let (source, _) = format::decode(bytes, stop)?;
        let (w, h) = (source.width, source.height);
        if w > self.width || h > self.height {
            let (w, h) = (self.width.max(w), self.height.max(h));
            if !Self::fits(w, h, self.layers.len() + 1) || w.div_ceil(super::bitmap::SIDE) * h.div_ceil(super::bitmap::SIDE) * (self.planes() + 1) > super::bitmap::MAX_TILES {
                return Err(TOO_LARGE.into());
            }
            self.transform(super::transform::Transform::Canvas(w, h), false, stop)?;
        }
        let Dot(left, top) = self.selection.as_ref().map_or(Dot((self.width - w) / 2, (self.height - h) / 2), |s| s.area.first);
        let (left, top) = (left.min(self.width - w), top.min(self.height - h));
        self.add(false);
        let cols = self.cols();
        for y in 0..h {
            check(stop)?;
            for x in 0..w {
                let pixel = source.current().pixel(source.cols(), Dot(x, y));
                self.layers[self.active].put(cols, Dot(left + x, top + y), pixel);
            }
        }
        self.selection = Some(Area::between(Dot(left, top), Dot(left + w - 1, top + h - 1)).into());
        Ok(())
    }
}

impl Workspace {
    pub(super) fn copy_image(&mut self, cut: bool, merged: bool, cx: &mut Cx<Self>) {
        let mut doc = self.doc.for_worker();
        self.work("Copying…", cx, move |stop| {
            let bytes = doc.copy_png(merged, stop)?;
            if cut {
                doc.clear(doc.bounds(), stop)?;
                doc.prepare_tiles(stop)?;
            }
            Ok(Outcome::Clipboard(bytes, cut.then_some(doc)))
        });
    }

    pub(super) fn offer_image(&mut self, bytes: Vec<u8>, cut: Option<Document>, cx: &mut Cx<Self>) {
        self.job = Some(Job { label: "Copying…", stop: Arc::new(AtomicBool::new(false)), closing: false });
        let reply = cx.messenger();
        clipboard::write_then(ClipboardItem::new_data("image/png", bytes), move |accepted| {
            let outcome = if accepted {
                Ok(match cut {
                    Some(doc) => Outcome::Edited(doc, "Cut"),
                    None => Outcome::Exported,
                })
            } else {
                Err("Paint couldn’t copy the image to the clipboard.".into())
            };
            reply.send(Message(Reply::Finished(outcome)));
        });
    }

    pub(super) fn paste_image(&mut self, cx: &mut Cx<Self>) {
        let mut doc = self.doc.for_worker();
        let stop = Arc::new(AtomicBool::new(false));
        self.job = Some(Job { label: "Pasting…", stop: stop.clone(), closing: false });
        let reply = cx.messenger();
        clipboard::paste_bounded_first(
            |available| TYPES.iter().filter(|mime| available.iter().any(|a| a == **mime)).map(|&mime| (mime, format::LIMIT)).collect(),
            |_, transfer| transfer.ok(),
            move |bytes| {
                let result = bytes.ok_or_else(|| "Copy a bitmap image first.".to_owned()).and_then(|bytes| {
                    doc.paste(&bytes, &stop)?;
                    doc.prepare_tiles(&stop)?;
                    Ok(Outcome::Edited(doc, "Paste"))
                });
                reply.send(Message(Reply::Finished(result)));
            },
        );
    }
}
