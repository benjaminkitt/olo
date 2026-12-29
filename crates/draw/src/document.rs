//! Geometry lives in page coordinates. The canvas, hit tests and SVG export
//! all use the same crossings of a connector and the outlines it joins.

use serde::{Deserialize, Serialize};

pub const WIDTH: f32 = 960.;
pub const HEIGHT: f32 = 600.;
pub const GRID: f32 = 12.;
pub const MAX_OBJECTS: usize = 768;
pub const MAX_TEXT: usize = 128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pt {
    pub x: f32,
    pub y: f32,
}

impl Pt {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn on_page(self) -> Self {
        Self::new(self.x.clamp(0., WIDTH), self.y.clamp(0., HEIGHT))
    }

    pub fn rounded(self, grid: bool) -> Self {
        let step = if grid { GRID } else { 1. };
        Self::new((self.x / step).round() * step, (self.y / step).round() * step)
    }

    pub fn length(self) -> f32 {
        self.x.hypot(self.y)
    }
}

impl std::ops::Add for Pt {
    type Output = Self;

    fn add(self, p: Pt) -> Self {
        Self::new(self.x + p.x, self.y + p.y)
    }
}

impl std::ops::Sub for Pt {
    type Output = Self;

    fn sub(self, p: Pt) -> Self {
        Self::new(self.x - p.x, self.y - p.y)
    }
}

impl std::ops::Mul<f32> for Pt {
    type Output = Self;

    fn mul(self, n: f32) -> Self {
        Self::new(self.x * n, self.y * n)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Rectangle,
    Ellipse,
    Diamond,
    Line,
    Arrow,
    Text,
}

impl Kind {
    pub fn tool(name: &str) -> Option<Self> {
        Some(match name {
            "rectangle" => Self::Rectangle,
            "ellipse" => Self::Ellipse,
            "diamond" => Self::Diamond,
            "line" => Self::Line,
            "arrow" => Self::Arrow,
            "text" => Self::Text,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Rectangle => olo_kit::words::tr("Rectangle"),
            Self::Ellipse => olo_kit::words::tr("Ellipse"),
            Self::Diamond => olo_kit::words::tr("Diamond"),
            Self::Line => olo_kit::words::tr_keyed("Draw Line", "Line"),
            Self::Arrow => olo_kit::words::tr("Arrow"),
            Self::Text => olo_kit::words::tr("Text"),
        }
    }

    pub fn line(self) -> bool {
        matches!(self, Self::Line | Self::Arrow)
    }
}

// These are document colours. A drawing keeps them when the desktop's
// theme changes and in the exported SVG.
pub const COLORS: [(&str, [u8; 3]); 8] = [
    ("Blue", [35, 93, 161]),
    ("Teal", [9, 116, 117]),
    ("Green", [54, 121, 54]),
    ("Orange", [184, 93, 19]),
    ("Red", [183, 58, 58]),
    ("Purple", [115, 70, 162]),
    ("Slate", [71, 88, 113]),
    ("Black", [18, 22, 27]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ink {
    pub color: usize,
    pub width: u8,
    pub filled: bool,
}

impl Default for Ink {
    fn default() -> Self {
        Self { color: 0, width: 3, filled: true }
    }
}

impl Ink {
    pub fn valid(self) -> bool {
        self.color < COLORS.len() && matches!(self.width, 1 | 2 | 3 | 5 | 8)
    }

    pub fn stroke(self) -> [u8; 3] {
        COLORS[self.color].1
    }

    pub fn fill(self) -> Option<[u8; 3]> {
        self.filled.then(|| self.stroke().map(|c| 255 - (255 - c) / 7))
    }

    pub fn text(self, kind: Kind) -> [u8; 3] {
        if kind == Kind::Text { self.stroke() } else { self.stroke().map(|c| c / 2) }
    }
}

/// Each end of an arrow can point to another object on the page. When
/// attached, the saved coordinate is only a fallback for its direction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Object {
    pub kind: Kind,
    pub ink: Ink,
    pub a: Pt,
    pub b: Pt,
    pub label: String,
    pub links: [Option<usize>; 2],
}

impl Object {
    pub fn new(kind: Kind, ink: Ink, a: Pt, b: Pt) -> Self {
        Self { kind, ink, a, b, label: String::new(), links: [None; 2] }
    }

    pub fn bounds(&self) -> [Pt; 2] {
        [Pt::new(self.a.x.min(self.b.x), self.a.y.min(self.b.y)), Pt::new(self.a.x.max(self.b.x), self.a.y.max(self.b.y))]
    }

    pub fn center(&self) -> Pt {
        (self.a + self.b) * 0.5
    }

    pub fn radius(&self) -> Pt {
        let [a, b] = self.bounds();
        (b - a) * 0.5
    }

    pub fn corners(&self) -> [Pt; 4] {
        let [a, b] = self.bounds();
        [a, Pt::new(b.x, a.y), b, Pt::new(a.x, b.y)]
    }

    pub fn outline(&self) -> [Pt; 4] {
        if self.kind != Kind::Diamond {
            return self.corners();
        }
        let [a, b] = self.bounds();
        let p = self.center();
        [Pt::new(p.x, a.y), Pt::new(b.x, p.y), Pt::new(p.x, b.y), Pt::new(a.x, p.y)]
    }

    pub fn label_size(&self) -> f32 {
        use olo_kit::{FontWeight, style};

        if self.label.is_empty() {
            return 0.;
        }
        let room = self.radius();
        let width = room.x
            * match self.kind {
                Kind::Diamond => 1.3,
                Kind::Ellipse => 1.65,
                _ => 1.9,
            };
        let nominal = if self.kind == Kind::Text { 22. } else { 18. };
        let measured = f32::from(style::text_width(self.label.clone(), nominal, style::ui_font(FontWeight::NORMAL)));
        (nominal * (width / measured.max(1.)).min(1.)).min(room.y * 1.25)
    }

    pub fn translate(&mut self, by: Pt) {
        let [min, max] = self.bounds();
        let delta = Pt::new(by.x.clamp(-min.x, WIDTH - max.x), by.y.clamp(-min.y, HEIGHT - max.y));
        self.a = self.a + delta;
        self.b = self.b + delta;
    }

    fn distance_ratio(&self, delta: Pt, tolerance: f32) -> f32 {
        let half = self.radius();
        let x = delta.x.abs() / (half.x + tolerance).max(0.001);
        let y = delta.y.abs() / (half.y + tolerance).max(0.001);
        match self.kind {
            Kind::Ellipse => x.hypot(y),
            Kind::Diamond => x + y,
            _ => x.max(y),
        }
    }

    fn boundary(&self, toward: Pt) -> Pt {
        let center = self.center();
        let delta = toward - center;
        let ratio = self.distance_ratio(delta, 0.);
        if ratio == 0. { center } else { center + delta * ratio.recip() }
    }

    pub fn large_enough(&self) -> bool {
        if self.kind.line() {
            (self.a - self.b).length() >= 3.
        } else {
            let r = self.radius();
            r.x >= 3. && r.y >= 3.
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drawing {
    version: u8,
    pub objects: Vec<Object>,
}

impl Default for Drawing {
    fn default() -> Self {
        Self { version: 1, objects: Vec::new() }
    }
}

pub fn valid_label(s: &str) -> bool {
    s.chars().count() <= MAX_TEXT && !s.chars().any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}'))
}

impl Drawing {
    pub fn valid(&self) -> bool {
        self.version == 1
            && self.objects.len() <= MAX_OBJECTS
            && self.objects.iter().all(|o| {
                o.ink.valid()
                    && o.a == o.a.on_page()
                    && o.b == o.b.on_page()
                    && o.large_enough()
                    && valid_label(&o.label)
                    && (!o.kind.line() || o.label.is_empty())
                    && (o.kind != Kind::Text || !o.label.trim().is_empty())
                    && o.links.iter().flatten().all(|&i| o.kind == Kind::Arrow && self.objects.get(i).is_some_and(|target| !target.kind.line()))
                    && (o.links[0].is_none() || o.links[0] != o.links[1])
            })
    }

    pub fn ends(&self, o: &Object) -> [Pt; 2] {
        let [a, b] = o.links.map(|index| index.map(|i| &self.objects[i]));
        let start = a.map_or(o.a, Object::center);
        let end = b.map_or(o.b, Object::center);
        [a.map_or(start, |obj| obj.boundary(end)), b.map_or(end, |obj| obj.boundary(start))]
    }

    pub fn hit(&self, at: Pt, tolerance: f32, nodes_only: bool) -> Option<usize> {
        self.objects.iter().rposition(|o| {
            if !o.kind.line() {
                return o.distance_ratio(at - o.center(), tolerance) <= 1.;
            }
            if nodes_only {
                return false;
            }
            let [a, b] = self.ends(o);
            let v = b - a;
            let r = at - a;
            let t = ((v.x * r.x + v.y * r.y) / (v.x * v.x + v.y * v.y).max(0.001)).clamp(0., 1.);
            (r - v * t).length() <= tolerance + f32::from(o.ink.width) * 0.5
        })
    }

    /// Keep attached arrows pointing to the same objects across a change
    /// in drawing order. Deleting a node removes its attached arrows too.
    pub fn reorder(&mut self, i: usize, to: Option<usize>) {
        let mut order: Vec<usize> = (0..self.objects.len()).collect();
        order.remove(i);
        match to {
            Some(target) => order.insert(target, i),
            None => order.retain(|&j| !self.objects[j].links.contains(&Some(i))),
        }
        let mut indices = vec![0; self.objects.len()];
        for (new, &old) in order.iter().enumerate() {
            indices[old] = new;
        }
        self.objects = order
            .into_iter()
            .map(|j| {
                let mut object = self.objects[j].clone();
                object.links = object.links.map(|old| old.map(|k| indices[k]));
                object
            })
            .collect();
    }
}

pub fn arrowhead(a: Pt, b: Pt, width: u8) -> [Pt; 3] {
    let length = (b - a).length();
    let v = (b - a) * ((9. + 1.7 * f32::from(width)) / length.max(0.001)).min(0.6);
    let wing = Pt::new(v.y, -v.x) * 0.43;
    [b, b - v + wing, b - v - wing]
}
