//! Only the rows the list paints request an image. A single worker takes
//! the latest requests first, including after a scroll or a scale change.

use olo_kit::{Cx, pictures, style};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    sync::atomic::AtomicBool,
};

use crate::{Event, Message, Workspace, library::Font, preview::Picture, text};

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Key {
    identity: String,
    scale: u32,
    ink: [u8; 4],
}

impl Key {
    pub fn new(font: &Font, scale: f32, ink: [u8; 4]) -> Self {
        Self { identity: font.key.clone(), scale: scale.to_bits(), ink }
    }
}

pub struct Art {
    pub mark: Picture,
    pub name: Option<Picture>,
}

#[derive(Default)]
pub struct Samples {
    waiting: RefCell<Vec<(Key, Font)>>,
    active: Vec<Key>,
    recent: VecDeque<Key>,
    ready: HashMap<Key, Option<Art>>,
}

impl Samples {
    pub fn get(&self, key: &Key) -> Option<&Art> {
        self.ready.get(key).and_then(Option::as_ref)
    }

    pub fn need(&self, key: Key, font: &Font) -> bool {
        if self.ready.contains_key(&key) || self.active.contains(&key) {
            return false;
        }
        let mut pending = self.waiting.borrow_mut();
        if pending.iter().any(|(other, _)| other == &key) {
            return false;
        }
        if pending.len() >= 128 {
            pending.remove(0);
        }
        pending.push((key, font.clone()));
        self.active.is_empty() && pending.len() == 1
    }

    pub fn received(&mut self, images: Vec<(Key, Option<Art>)>) {
        self.active.clear();
        for (key, picture) in images {
            self.recent.push_back(key.clone());
            self.ready.insert(key, picture);
            if self.recent.len() > 256
                && let Some(expired) = self.recent.pop_front()
            {
                self.ready.remove(&expired);
            }
        }
    }

    pub fn load(&mut self, cx: &mut Cx<Workspace>) {
        if !self.active.is_empty() {
            return;
        }
        let waiting = self.waiting.get_mut();
        if waiting.is_empty() {
            return;
        }
        let job = waiting.split_off(waiting.len().saturating_sub(8));
        self.active = job.iter().map(|(key, _)| key.clone()).collect();
        cx.work(
            move || {
                job.into_iter()
                    .map(|(key, font)| {
                        let image = sample(&font, &key);
                        (key, image)
                    })
                    .collect()
            },
            |images| Message(Event::Samples(images)),
        );
    }
}

fn sample(font: &Font, key: &Key) -> Option<Art> {
    let scale = f32::from_bits(key.scale);
    let options = text::Options::default();
    let (_, bytes) = crate::library::read(&font.path, Some(font.stamp)).ok()?;
    // Some variable faces open at the thinnest available weight.
    let weight = if font.supports_weight(400) { 400 } else { font.weight };
    let stop = AtomicBool::new(false);
    let proof = |value: &str, size: f32, limit: f32| -> Option<Picture> {
        let paint = text::Paint { size, scale, ink: key.ink, weight, options: &options };
        let line = paint.shape(&bytes, font.index, value, &stop).ok()?;
        let layout = line.layout(f32::INFINITY);
        if layout.width > limit || layout.height > 32. || layout.positions.is_empty() {
            return None;
        }
        let mut bitmap = layout.strip(&line, 0., layout.height, scale).ok()?;
        for pixel in bitmap.rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let width = bitmap.width as f32 / scale;
        let height = bitmap.height as f32 / scale;
        let image = pictures::from_bgra(bitmap.width, bitmap.height, bitmap.rgba)?;
        Some(Picture { image, width, height, left: 0., top: 0. })
    };
    let letters = font.samples();
    let mark = proof(&letters, 18., 38.).or_else(|| proof(&letters, 15., 38.))?;
    // A symbol face can map every letter of its name to ornaments.
    // Keep its sample mark and let the list draw the name in the UI font.
    let name = if !font.symbolic && font.family.chars().all(|ch| ch.is_whitespace() || font.covers(ch)) { proof(&font.family, style::PLAIN_SIZE + 1., 320.) } else { None };
    Some(Art { mark, name })
}
