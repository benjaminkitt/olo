//! Geometry lives in page coordinates. Connectors keep object references
//! when an edit changes the drawing order or moves a group to a new layer.

use super::{formats::Picture, paths::Contour};
use serde::{Deserialize, Serialize};
use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, OnceLock},
};

pub const WIDTH: f32 = 960.;
pub const HEIGHT: f32 = 600.;
pub const GRID: f32 = 12.;
pub const MAX_OBJECTS: usize = 768;
pub const MAX_TEXT: usize = 128;
pub const MAX_BOARDS: usize = 64;
pub const MAX_LAYERS: usize = 64;
pub const MAX_NODES: usize = 32768;
pub const LIMIT: f32 = 16384.;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pt {
    pub x: f32,
    pub y: f32,
}

impl Pt {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
    pub fn rounded(self, grid: bool) -> Self {
        let step = if grid { GRID } else { 1. };
        Self::new((self.x / step).round() * step, (self.y / step).round() * step)
    }
    pub fn length(self) -> f32 {
        self.x.hypot(self.y)
    }
    pub fn turn(self, center: Self, degrees: f32) -> Self {
        if degrees == 0. {
            return self;
        }
        let (s, c) = degrees.to_radians().sin_cos();
        let d = self - center;
        center + Self::new(c * d.x - s * d.y, s * d.x + c * d.y)
    }
    pub fn scaled(self, by: Self) -> Self {
        Self::new(self.x * by.x, self.y * by.y)
    }
    pub fn axis(self, vertical: bool) -> f32 {
        if vertical { self.y } else { self.x }
    }
    pub fn finite(self) -> bool {
        self.x.abs() <= LIMIT * 8. && self.y.abs() <= LIMIT * 8.
    }
    pub fn segment_distance(self, a: Pt, b: Pt) -> f32 {
        let v = b - a;
        let r = self - a;
        let t = ((v.x * r.x + v.y * r.y) / (v.x * v.x + v.y * v.y).max(0.001)).clamp(0., 1.);
        (r - v * t).length()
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame(pub Pt, pub Pt);

impl Frame {
    pub fn from(a: Pt, b: Pt) -> Self {
        Self(Pt::new(a.x.min(b.x), a.y.min(b.y)), Pt::new(a.x.max(b.x), a.y.max(b.y)))
    }
    pub fn enclosing(pts: impl IntoIterator<Item = Pt>) -> Option<Self> {
        let mut pts = pts.into_iter();
        let first = pts.next()?;
        Some(pts.fold(Self(first, first), |bounds, p| bounds.union(Self(p, p))))
    }
    pub fn union(self, other: Self) -> Self {
        Self(Self::from(self.0, other.0).0, Self::from(self.1, other.1).1)
    }
    pub fn encloses(self, other: Self) -> bool {
        self.0.x <= other.0.x && self.0.y <= other.0.y && self.1.x >= other.1.x && self.1.y >= other.1.y
    }
    pub fn intersects(self, other: Self) -> bool {
        self.0.x <= other.1.x && self.0.y <= other.1.y && self.1.x >= other.0.x && self.1.y >= other.0.y
    }
    pub fn center(self) -> Pt {
        (self.0 + self.1) * 0.5
    }
    pub fn size(self) -> Pt {
        self.1 - self.0
    }
    pub fn corners(self) -> [Pt; 4] {
        let Self(a, b) = self;
        [a, Pt::new(b.x, a.y), b, Pt::new(a.x, b.y)]
    }
    pub fn marks(self, vertical: bool) -> [f32; 3] {
        [self.0.axis(vertical), self.center().axis(vertical), self.1.axis(vertical)]
    }
    pub fn shifted(self, by: Pt) -> Self {
        Self(self.0 + by, self.1 + by)
    }
    pub fn limit_move(self, by: Pt, size: Pt) -> Pt {
        let axis = |lo: f32, hi: f32, d: f32, limit: f32| d.clamp((-lo).min(0.), (limit - hi).max(0.));
        Pt::new(axis(self.0.x, self.1.x, by.x, size.x), axis(self.0.y, self.1.y, by.y, size.y))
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
    Path,
    Elbow,
    Image,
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
            "elbow" => Self::Elbow,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        use olo_kit::words::{tr, tr_keyed};
        match self {
            Self::Rectangle => tr("Rectangle"),
            Self::Ellipse => tr("Ellipse"),
            Self::Diamond => tr("Diamond"),
            Self::Line => tr_keyed("Draw Line", "Line"),
            Self::Arrow => tr("Arrow"),
            Self::Text => tr("Text"),
            Self::Elbow => tr("Connector"),
            Self::Path => tr("Path"),
            Self::Image => tr("Image"),
        }
    }
    pub fn connector(self) -> bool {
        matches!(self, Self::Arrow | Self::Elbow)
    }
    pub fn line(self) -> bool {
        self == Self::Line || self.connector()
    }
}

// These colours belong to the drawing. They stay the same across desktop themes.
pub const COLORS: [(&str, [u8; 3]); 9] = [
    ("Blue", [35, 93, 161]),
    ("Teal", [9, 116, 117]),
    ("Green", [54, 121, 54]),
    ("Orange", [184, 93, 19]),
    ("Red", [183, 58, 58]),
    ("Purple", [115, 70, 162]),
    ("Slate", [71, 88, 113]),
    ("Black", [18, 22, 27]),
    ("White", [255, 255, 255]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ink {
    pub color: usize,
    pub width: u8,
    pub filled: bool,
    // SVG defaults to nonzero winding. Earlier Draw files use even-odd.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nonzero: bool,
    pub stroke_rgb: Option<[u8; 3]>,
    pub fill_rgb: Option<[u8; 3]>,
    pub gradient: Option<[u8; 3]>,
    pub opacity: u8,
    pub dashed: bool,
    pub shadow: bool,
}

impl Default for Ink {
    fn default() -> Self {
        Self { color: 0, width: 3, filled: true, nonzero: false, stroke_rgb: None, fill_rgb: None, gradient: None, opacity: 100, dashed: false, shadow: false }
    }
}

impl Ink {
    pub fn valid(self) -> bool {
        self.color < COLORS.len() && self.width <= 128 && self.opacity <= 100
    }
    pub fn stroke(self) -> [u8; 3] {
        self.stroke_rgb.unwrap_or(COLORS[self.color].1)
    }
    pub fn fill(self) -> Option<[u8; 3]> {
        self.filled.then(|| self.fill_rgb.unwrap_or_else(|| self.stroke().map(|c| 255 - (255 - c) / 7)))
    }
    pub fn text(self, kind: Kind) -> [u8; 3] {
        if kind == Kind::Text {
            return self.stroke();
        }
        if let Some([r, g, b]) = self.fill()
            && 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) < 145000
        {
            return [255; 3];
        }
        self.stroke().map(|c| c / 2)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TypeStyle {
    pub size: u16,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    pub align: i8,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub family: String,
    #[serde(skip_serializing_if = "default_weight")]
    pub weight: u16,
}

fn default_weight(weight: &u16) -> bool {
    *weight == 0
}

impl TypeStyle {
    pub fn family(&self) -> &str {
        if !self.family.is_empty() {
            &self.family
        } else if self.mono {
            olo_kit::style::MONO_FONT
        } else {
            olo_kit::style::UI_FONT
        }
    }

    // Older labels store only the Bold checkbox. Preserve the ordinary
    // face until a specific weight or a custom family has been requested.
    pub fn weight(&self) -> u16 {
        if self.weight != 0 {
            self.weight
        } else if self.bold {
            700
        } else {
            400
        }
    }

    pub fn set_weight(&mut self, weight: u16) {
        self.bold = weight >= 600;
        self.weight = if self.family.is_empty() && matches!(weight, 400 | 700) { 0 } else { weight };
    }

    pub fn valid(&self) -> bool {
        self.size <= 1024
            && (-1..=1).contains(&self.align)
            && valid_label(&self.family)
            && self.family.trim() == self.family
            && self.weight <= 1000
            && (self.weight == 0 || (self.weight >= 600) == self.bold)
    }

    pub fn font(&self) -> olo_kit::Font {
        use olo_kit::{FontStyle, FontWeight, style};
        let w = FontWeight(f32::from(self.weight()));
        let mut f = if self.mono { style::mono_font(w) } else { style::ui_font(w) };
        if !self.family.is_empty() {
            f.family = self.family.clone().into();
        }
        if self.italic {
            f.style = FontStyle::Italic;
        }
        f
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Object {
    pub kind: Kind,
    pub ink: Ink,
    pub a: Pt,
    pub b: Pt,
    pub label: String,
    pub links: [Option<usize>; 2],
    #[serde(default)]
    pub angle: f32,
    #[serde(default)]
    pub text: TypeStyle,
    #[serde(default)]
    pub layer: usize,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub groups: Vec<u32>,
    #[serde(default)]
    pub path: Arc<Vec<Contour>>,
    #[serde(default)]
    pub image: Option<Arc<Picture>>,
}

impl Object {
    pub fn new(kind: Kind, ink: Ink, a: Pt, b: Pt) -> Self {
        Self {
            kind,
            ink,
            a,
            b,
            label: String::new(),
            links: [None; 2],
            angle: 0.,
            text: TypeStyle::default(),
            layer: 0,
            locked: false,
            hidden: false,
            groups: Vec::new(),
            path: Arc::default(),
            image: None,
        }
    }
    pub fn frame(&self) -> Frame {
        Frame::from(self.a, self.b)
    }
    pub fn center(&self) -> Pt {
        (self.a + self.b) * 0.5
    }
    pub fn radius(&self) -> Pt {
        self.frame().size() * 0.5
    }
    pub fn rotate(&self, p: Pt) -> Pt {
        p.turn(self.center(), self.angle)
    }
    pub fn rotated_frame(&self) -> Frame {
        if self.angle == 0. {
            return self.frame();
        }
        Frame::enclosing(self.frame().corners().map(|p| self.rotate(p))).unwrap()
    }
    pub fn nominal(&self) -> f32 {
        if self.text.size > 0 {
            f32::from(self.text.size)
        } else if self.kind == Kind::Text {
            22.
        } else {
            18.
        }
    }
    pub fn label_room(&self) -> Pt {
        if self.kind.line() {
            return Pt::new(360., 96.);
        }
        let r = self.radius();
        Pt::new(
            r.x * match self.kind {
                Kind::Diamond => 1.3,
                Kind::Ellipse => 1.65,
                _ => 1.9,
            },
            r.y * 1.25,
        )
    }
    pub fn label_size(&self) -> f32 {
        if self.label.is_empty() {
            return 0.;
        }
        let room = self.label_room();
        let nominal = self.nominal();
        let width = f32::from(olo_kit::style::text_width(self.label.clone(), nominal, self.text.font()));
        (nominal * (room.x / width.max(1.)).min(1.)).min(room.y)
    }
    pub fn caption(&self, center: Pt, scale: f32) -> Frame {
        let size = self.label_size() * scale;
        let width = f32::from(olo_kit::style::text_width(self.label.clone(), size, self.text.font()));
        if !self.kind.line() {
            let room = self.label_room();
            let width = (width / scale).min(room.x);
            let offset = f32::from(self.text.align) * (room.x - width) * 0.5;
            let center = center + Pt::new(offset, 0.);
            // A label's editing frame includes extra space for handles.
            // Use the text itself as the target beside another label.
            let half = Pt::new(width * 0.5, size * 0.6 / scale);
            return Frame(center - half, center + half);
        }
        let half = Pt::new(width * 0.5 + olo_kit::metrics::TIGHT, size * 0.5 + olo_kit::metrics::TIGHT) * scale.recip();
        Frame(center - half, center + half)
    }
    pub fn translate(&mut self, by: Pt) {
        self.a = self.a + by;
        self.b = self.b + by;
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
    pub fn boundary(&self, toward: Pt) -> Pt {
        let c = self.center();
        let d = toward.turn(c, -self.angle) - c;
        if self.kind == Kind::Path
            && let Some(point) = self.path_boundary(d)
        {
            return self.rotate(point);
        }
        let ratio = self.distance_ratio(d, 0.);
        if ratio == 0. { c } else { self.rotate(c + d * ratio.recip()) }
    }
    pub fn large_enough(&self) -> bool {
        if self.kind.line() {
            (self.a - self.b).length() >= 1. || self.links != [None; 2]
        } else if self.kind == Kind::Path {
            self.frame().size().length() > 0.001
        } else {
            let r = self.radius();
            r.x >= 0.5 && r.y >= 0.5
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Layer {
    pub name: String,
    pub locked: bool,
    pub hidden: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guide {
    pub horizontal: bool,
    pub at: f32,
}

// Readers share the checks and routes for immutable pages. Editing a
// page clears its cache in DerefMut. A copy also starts with no entries.
#[derive(Debug)]
struct PageSummary {
    valid: bool,
    encoded: usize,
    pictures: Vec<Arc<Picture>>,
}

#[derive(Debug, Default)]
pub struct BoardCache {
    summary: OnceLock<PageSummary>,
    lines: OnceLock<Vec<OnceLock<Vec<Pt>>>>,
    overlap: OnceLock<Vec<bool>>,
}
impl Clone for BoardCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}
impl PartialEq for BoardCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Board {
    #[serde(skip)]
    pub cache: BoardCache,
    pub name: String,
    pub width: f32,
    pub height: f32,
    pub objects: Vec<Object>,
    pub layers: Vec<Layer>,
    pub guides: Vec<Guide>,
}

impl Default for Board {
    fn default() -> Self {
        Self { cache: BoardCache::default(), name: String::new(), width: WIDTH, height: HEIGHT, objects: Vec::new(), layers: vec![Layer::default()], guides: Vec::new() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "Stored")]
pub struct Drawing {
    version: u8,
    pub pages: Vec<Arc<Board>>,
    #[serde(skip)]
    pub active: usize,
}

// Selecting another page changes the view without changing the file.
impl PartialEq for Drawing {
    fn eq(&self, other: &Self) -> bool {
        self.pages.len() == other.pages.len() && self.pages.iter().zip(&other.pages).all(|(a, b)| Arc::ptr_eq(a, b) || a == b)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    objects: Option<Vec<Object>>,
    pages: Option<Vec<Arc<Board>>>,
}

impl TryFrom<Stored> for Drawing {
    type Error = &'static str;
    fn try_from(wire: Stored) -> Result<Self, Self::Error> {
        let pages = match (wire.version, wire.objects, wire.pages) {
            (1, Some(objects), None) => vec![Arc::new(Board { objects, ..Board::default() })],
            (2, None, Some(pages)) if !pages.is_empty() && pages.len() <= MAX_BOARDS => pages,
            _ => return Err("Invalid drawing version or page count"),
        };
        Ok(Self { version: 2, pages, active: 0 })
    }
}

impl Default for Drawing {
    fn default() -> Self {
        Self { version: 2, pages: vec![Arc::default()], active: 0 }
    }
}

impl Deref for Drawing {
    type Target = Board;
    fn deref(&self) -> &Board {
        &self.pages[self.active]
    }
}
impl DerefMut for Drawing {
    fn deref_mut(&mut self) -> &mut Board {
        let page = Arc::make_mut(&mut self.pages[self.active]);
        page.cache = BoardCache::default();
        page
    }
}

pub fn valid_label(s: &str) -> bool {
    s.chars().count() <= MAX_TEXT && !s.chars().any(|c| c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}'))
}

impl Drawing {
    pub fn pictures(&self) -> impl Iterator<Item = &Arc<Picture>> {
        self.pages.iter().flat_map(|page| &page.summary().pictures)
    }

    pub fn valid(&self) -> bool {
        self.pages.len() <= MAX_BOARDS
            && self.active < self.pages.len()
            && self.pages.iter().all(|page| page.summary().valid)
            && self.pages.iter().map(|page| page.summary().encoded).sum::<usize>() <= 24 << 20
            && self.pictures().map(|p| p.pixels()).sum::<u64>() <= super::formats::PIXELS * 2
    }
}

impl Board {
    fn summary(&self) -> &PageSummary {
        self.cache.summary.get_or_init(|| PageSummary {
            valid: self.valid(),
            encoded: self.data_size(),
            // A restored bitmap can finish decoding after validation.
            // Keep its handle so the next check sees the new pixel count.
            pictures: self.objects.iter().filter_map(|o| o.image.clone()).collect(),
        })
    }
    pub fn size(&self) -> Pt {
        Pt::new(self.width, self.height)
    }
    pub fn clamp(&self, p: Pt) -> Pt {
        Pt::new(p.x.clamp(0., self.width), p.y.clamp(0., self.height))
    }
    pub fn visible(&self, i: usize) -> bool {
        let o = &self.objects[i];
        !o.hidden && !self.layers[o.layer].hidden
    }
    pub fn editable(&self, i: usize) -> bool {
        let o = &self.objects[i];
        self.visible(i) && !o.locked && !self.layers[o.layer].locked
    }
    pub fn pixels(&self) -> u64 {
        self.objects.iter().filter_map(|o| o.image.as_ref()).map(|pic| pic.pixels()).sum()
    }
    pub fn data_size(&self) -> usize {
        self.objects.iter().map(|o| o.image.as_ref().map_or(0, |im| im.png.len()) + o.path.iter().map(|p| p.nodes.len() * 144).sum::<usize>() + 640 + o.label.len() + o.text.family.len()).sum()
    }
    pub fn valid(&self) -> bool {
        (48. ..=LIMIT).contains(&self.width)
            && (48. ..=LIMIT).contains(&self.height)
            && valid_label(&self.name)
            && (1..=MAX_LAYERS).contains(&self.layers.len())
            && self.layers.iter().all(|l| valid_label(&l.name))
            && self.guides.len() <= 256
            && self.guides.iter().all(|g| (0. ..=self.size().axis(g.horizontal)).contains(&g.at))
            && self.objects.len() <= MAX_OBJECTS
            && self.objects.windows(2).all(|w| w[0].layer <= w[1].layer)
            && self.objects.iter().all(|o| {
                o.ink.valid()
                    && o.a.finite()
                    && o.b.finite()
                    && o.angle.abs() <= 360.
                    && o.large_enough()
                    && valid_label(&o.label)
                    && o.layer < self.layers.len()
                    && o.groups.len() <= 16
                    && o.groups.iter().all(|&g| g != 0)
                    && o.text.valid()
                    && (o.kind != Kind::Text || !o.label.trim().is_empty())
                    && (o.kind == Kind::Path) == !o.path.is_empty()
                    && o.path.iter().all(Contour::valid)
                    && (o.kind == Kind::Image) == o.image.is_some()
                    && o.links.iter().flatten().all(|&i| o.kind.connector() && self.objects.get(i).is_some_and(|target| !target.kind.line()))
                    && (o.links[0].is_none() || o.links[0] != o.links[1])
            })
            && self.objects.iter().flat_map(|o| o.path.iter()).map(|p| p.nodes.len()).sum::<usize>() <= MAX_NODES
    }
    pub fn ends(&self, o: &Object) -> [Pt; 2] {
        let [a, b] = o.links.map(|index| index.map(|i| &self.objects[i]));
        let start = a.map_or(o.a, Object::center);
        let end = b.map_or(o.b, Object::center);
        [a.map_or(start, |obj| obj.boundary(end)), b.map_or(end, |obj| obj.boundary(start))]
    }
    /// A shape's rectangular bounds are an honest click target until
    /// another object occupies part of them. The horizontal sweep only
    /// compares shapes which share some of the same columns.
    pub fn overlaps(&self, i: usize) -> bool {
        self.cache.overlap.get_or_init(|| {
            let mut frames: Vec<_> = self.objects.iter().enumerate().filter(|(i, o)| self.editable(*i) && !o.kind.line()).map(|(i, o)| (i, o.rotated_frame())).collect();
            frames.sort_by(|a, b| a.1.0.x.total_cmp(&b.1.0.x));
            let mut flags = vec![false; self.objects.len()];
            for (pos, &(j, a)) in frames.iter().enumerate() {
                for &(k, b) in &frames[pos + 1..] {
                    if b.0.x >= a.1.x {
                        break;
                    }
                    if a.0.y < b.1.y && a.1.y > b.0.y {
                        flags[j] = true;
                        flags[k] = true;
                    }
                }
            }
            flags
        })[i]
    }
    pub fn route_at(&self, i: usize) -> &[Pt] {
        let slots = self.cache.lines.get_or_init(|| (0..self.objects.len()).map(|_| OnceLock::new()).collect());
        slots[i].get_or_init(|| self.route(&self.objects[i]))
    }
    /// The visible ends of an elbow can be on different sides of a
    /// shape from the points where a straight line would touch it.
    pub fn ports(&self, i: usize) -> [Pt; 2] {
        let route = self.route_at(i);
        [route[0], route[route.len() - 1]]
    }
    pub fn object_frame(&self, i: usize) -> Frame {
        let o = &self.objects[i];
        if o.kind.line() { Frame::enclosing(self.route_at(i).iter().copied()).unwrap() } else { o.rotated_frame() }
    }
    pub fn hit(&self, at: Pt, tolerance: f32, nodes_only: bool) -> Option<usize> {
        (0..self.objects.len()).rev().find(|&i| {
            if !self.editable(i) {
                return false;
            }
            let o = &self.objects[i];
            if o.kind.line() {
                if nodes_only {
                    return false;
                }
                let route = self.route_at(i);
                if !o.label.is_empty() && o.caption(super::paths::midpoint(route), 1.).encloses(Frame(at, at)) {
                    return true;
                }
                return route.windows(2).any(|w| at.segment_distance(w[0], w[1]) <= tolerance + f32::from(o.ink.width) * 0.5);
            }
            let p = at.turn(o.center(), -o.angle);
            if o.distance_ratio(p - o.center(), tolerance) > 1. {
                return false;
            }
            if o.kind == Kind::Path {
                return o.hit_path(at, tolerance);
            }
            true
        })
    }

    /// The caller supplies old indices in the new stacking order. Any
    /// connector left behind by a deletion keeps its last visible ends.
    pub fn reorder(&mut self, order: &[usize]) -> Vec<Option<usize>> {
        self.cache = BoardCache::default();
        let mut map = vec![None; self.objects.len()];
        for (new, &old) in order.iter().enumerate() {
            map[old] = Some(new);
        }
        self.objects = order
            .iter()
            .map(|&i| {
                let mut o = self.objects[i].clone();
                if o.links != [None; 2] {
                    let links = o.links.map(|index| index.and_then(|j| map[j]));
                    if o.links[0].is_some() && links[0].is_none() {
                        o.a = self.ports(i)[0];
                    }
                    if o.links[1].is_some() && links[1].is_none() {
                        o.b = self.ports(i)[1];
                    }
                    o.links = links;
                }
                o
            })
            .collect();
        self.cache = BoardCache::default();
        map
    }
}

pub fn arrowhead(a: Pt, b: Pt, width: u8) -> [Pt; 3] {
    let length = (b - a).length();
    let v = (b - a) * ((9. + 1.7 * f32::from(width)) / length.max(0.001)).min(0.6);
    let wing = Pt::new(v.y, -v.x) * 0.43;
    [b, b - v + wing, b - v - wing]
}
