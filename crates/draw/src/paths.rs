//! Cubic segments use an outgoing handle on the first knot and an
//! incoming handle on the next. Straight edges keep both handles at the
//! knot. Object paths store unit coordinates so resizing stays exact.

use super::document::{Board, Frame, GRID, Ink, Kind, MAX_NODES, Object, Pt};
use i_overlay::{
    core::{fill_rule::FillRule, overlay_rule::OverlayRule},
    float::{simplify::SimplifyShape, single::SingleFloatOverlay},
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Knot {
    pub p: Pt,
    pub incoming: Pt,
    pub outgoing: Pt,
}

impl Knot {
    pub fn new(p: Pt) -> Self {
        Self { p, incoming: p, outgoing: p }
    }
    pub fn map(self, f: impl Fn(Pt) -> Pt) -> Self {
        Self { p: f(self.p), incoming: f(self.incoming), outgoing: f(self.outgoing) }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Contour {
    pub nodes: Vec<Knot>,
    pub closed: bool,
}

impl Contour {
    pub fn poly(points: impl IntoIterator<Item = Pt>, closed: bool) -> Self {
        Self { nodes: points.into_iter().map(Knot::new).collect(), closed }
    }
    pub fn map(&self, f: impl Fn(Pt) -> Pt) -> Self {
        Self { nodes: self.nodes.iter().map(|k| k.map(&f)).collect(), closed: self.closed }
    }
    pub fn valid(&self) -> bool {
        self.nodes.len() >= 2 && self.nodes.iter().all(|k| [k.p, k.incoming, k.outgoing].into_iter().all(|p| p.x.abs() <= 16. && p.y.abs() <= 16.))
    }
    pub fn edges(&self) -> impl Iterator<Item = (&Knot, &Knot)> {
        let n = self.nodes.len();
        self.nodes.iter().zip(self.nodes.iter().cycle().skip(1)).take(if self.closed { n } else { n.saturating_sub(1) })
    }
    pub fn flattened(&self, error: f32) -> Vec<Pt> {
        let mut result = Vec::new();
        if let Some(k) = self.nodes.first() {
            result.push(k.p);
        }
        for (a, b) in self.edges() {
            if a.outgoing == a.p && b.incoming == b.p {
                result.push(b.p);
            } else {
                flatten(&mut result, a.p, a.outgoing, b.incoming, b.p, error, 0);
            }
        }
        result
    }
    pub fn split(&mut self, i: usize, t: f32) {
        let j = (i + 1) % self.nodes.len();
        let (a, b) = (self.nodes[i], self.nodes[j]);
        let lerp = |p: Pt, q: Pt| p + (q - p) * t;
        let first = lerp(a.p, a.outgoing);
        let mid = lerp(a.outgoing, b.incoming);
        let last = lerp(b.incoming, b.p);
        let incoming = lerp(first, mid);
        let outgoing = lerp(mid, last);
        self.nodes[i].outgoing = first;
        self.nodes[j].incoming = last;
        self.nodes.insert(i + 1, Knot { p: lerp(incoming, outgoing), incoming, outgoing });
    }
}

fn flatten(out: &mut Vec<Pt>, a: Pt, b: Pt, c: Pt, d: Pt, error: f32, depth: u8) {
    if depth == 8 || (b.segment_distance(a, d) <= error && c.segment_distance(a, d) <= error) {
        out.push(d);
        return;
    }
    let ab = (a + b) * 0.5;
    let bc = (b + c) * 0.5;
    let cd = (c + d) * 0.5;
    let l = (ab + bc) * 0.5;
    let r = (bc + cd) * 0.5;
    let m = (l + r) * 0.5;
    flatten(out, a, ab, l, m, error, depth + 1);
    flatten(out, m, r, cd, d, error, depth + 1);
}

impl Object {
    pub fn contours(&self) -> Vec<Contour> {
        let frame = self.frame();
        let c = self.center();
        let r = self.radius();
        let pts = match self.kind {
            Kind::Path => return self.path.iter().map(|contour| contour.map(|p| self.rotate(frame.0 + p.scaled(frame.size())))).collect(),
            Kind::Diamond | Kind::Ellipse => [Pt::new(c.x, frame.0.y), Pt::new(frame.1.x, c.y), Pt::new(c.x, frame.1.y), Pt::new(frame.0.x, c.y)],
            _ => frame.corners(),
        };
        let mut contour = Contour::poly(pts, true);
        if self.kind == Kind::Ellipse {
            let x = Pt::new(r.x * 0.552_284_8, 0.);
            let y = Pt::new(0., r.y * 0.552_284_8);
            for (k, tangent) in contour.nodes.iter_mut().zip([x, y, x * -1., y * -1.]) {
                k.incoming = k.p - tangent;
                k.outgoing = k.p + tangent;
            }
        }
        vec![contour.map(|p| self.rotate(p))]
    }

    pub fn from_contours(ink: Ink, contours: Vec<Contour>) -> Option<Self> {
        if contours.iter().map(|p| p.nodes.len()).sum::<usize>() > MAX_NODES {
            return None;
        }
        let mut bounds = None::<Frame>;
        for contour in &contours {
            if contour.nodes.len() < 2 {
                return None;
            }
            let frame = Frame::enclosing(contour.flattened(0.1))?;
            bounds = Some(bounds.map_or(frame, |b| b.union(frame)));
        }
        let Frame(a, b) = bounds?;
        let size = b - a;
        let scale = Pt::new(size.x.max(0.01).recip(), size.y.max(0.01).recip());
        let mut obj = Object::new(Kind::Path, ink, a, b);
        obj.path = Arc::new(contours.into_iter().map(|c| c.map(|p| (p - a).scaled(scale))).collect());
        (obj.large_enough() && obj.path.iter().all(Contour::valid)).then_some(obj)
    }

    pub fn reshape(&mut self, contours: Vec<Contour>) -> bool {
        let Some(path) = Self::from_contours(self.ink, contours) else { return false };
        self.kind = Kind::Path;
        self.path = path.path;
        self.a = path.a;
        self.b = path.b;
        self.angle = 0.;
        true
    }

    /// Intersect a ray from the center with the outermost closed
    /// contour. Holes and decoration inside a symbol are not ports.
    pub fn path_boundary(&self, delta: Pt) -> Option<Pt> {
        let length = delta.length();
        if length < 0.001 {
            return None;
        }
        let ray = delta * length.recip();
        let size = self.frame().size();
        let error = 0.15 / size.x.max(size.y).max(1.);
        let local = |p: Pt| (p - Pt::new(0.5, 0.5)).scaled(size);
        let cross = |a: Pt, b: Pt| a.x * b.y - a.y * b.x;
        let mut furthest = 0.;
        for contour in self.path.iter().filter(|c| c.closed) {
            for w in contour.flattened(error).windows(2) {
                let a = local(w[0]);
                let edge = local(w[1]) - a;
                let determinant = cross(ray, edge);
                if determinant.abs() < 0.0001 {
                    continue;
                }
                let along = cross(a, ray) / determinant;
                let distance = cross(a, edge) / determinant;
                if (-0.0001..=1.0001).contains(&along) && distance > furthest {
                    furthest = distance;
                }
            }
        }
        (furthest > 0.).then(|| self.center() + ray * furthest)
    }

    pub fn hit_path(&self, p: Pt, tolerance: f32) -> bool {
        let mut winding = 0_i32;
        let mut cross = |a: Pt, b: Pt| {
            if (a.y > p.y) != (b.y > p.y) && p.x < (b.x - a.x) * (p.y - a.y) / (b.y - a.y) + a.x {
                winding += if b.y > a.y { 1 } else { -1 };
            }
        };
        for c in self.contours() {
            let points = c.flattened(0.75);
            for w in points.windows(2) {
                let (a, b) = (w[0], w[1]);
                if p.segment_distance(a, b) <= tolerance + f32::from(self.ink.width) * 0.5 {
                    return true;
                }
                if c.closed || self.ink.filled {
                    cross(a, b);
                }
            }
            // The fill closes an open subpath without adding a stroke.
            if !c.closed
                && self.ink.filled
                && let [a, .., b] = points.as_slice()
            {
                cross(*b, *a);
            }
        }
        if self.ink.nonzero { winding != 0 } else { winding % 2 != 0 }
    }

    pub fn can_convert(&self) -> bool {
        !self.kind.line() && !matches!(self.kind, Kind::Text | Kind::Image)
    }
    pub fn closed(&self) -> bool {
        self.can_convert() && self.path.iter().all(|c| c.closed)
    }
}

/// Fold in stacking order so subtracting uses the back object as its base.
pub fn combine(objects: Vec<Object>, op: &str, stop: &AtomicBool) -> io::Result<Object> {
    let rule = match op {
        "union" => OverlayRule::Union,
        "intersect" => OverlayRule::Intersect,
        _ => OverlayRule::Difference,
    };
    let invalid = || io::Error::other(olo_kit::tr!("The result is empty or too complex. The original shapes are unchanged."));
    let first = objects.first().ok_or_else(invalid)?;
    let fill = |o: &Object| if o.ink.nonzero { FillRule::NonZero } else { FillRule::EvenOdd };
    let mut result = Vec::<Vec<[f64; 2]>>::new();
    for (i, o) in objects.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut paths = Vec::new();
        let mut total = 0;
        for c in o.contours() {
            let points = c.flattened(0.15);
            total += points.len();
            if total > MAX_NODES {
                return Err(invalid());
            }
            paths.push(points.into_iter().map(|p| [p.x as f64, p.y as f64]).collect::<Vec<_>>());
        }
        // Overlay uses one rule for both inputs. Resolve a different rule
        // into outer contours and opposing holes only for this operation.
        if o.ink.nonzero != first.ink.nonzero {
            paths = paths.simplify_shape(fill(o)).into_iter().flatten().collect();
            if paths.iter().map(Vec::len).sum::<usize>() > MAX_NODES {
                return Err(invalid());
            }
        }
        result = if i == 0 { paths } else { result.overlay(&paths, rule, fill(first)).into_iter().flatten().collect() };
        if result.iter().map(Vec::len).sum::<usize>() > MAX_NODES {
            return Err(invalid());
        }
    }
    let contours = result.into_iter().map(|path| Contour::poly(path.into_iter().map(|[x, y]| Pt::new(x as f32, y as f32)), true)).collect();
    let mut merged = Object::from_contours(first.ink, contours).ok_or_else(invalid)?;
    merged.layer = first.layer;
    merged.label = first.label.clone();
    merged.text = first.text.clone();
    Ok(merged)
}

// Candidate elbows reuse the same four attachment points on a shape.
fn port(obj: &Object, toward: Pt, ports: &mut [Option<Pt>; 4]) -> Pt {
    let d = toward - obj.center();
    let index = if d.x.abs() > d.y.abs() { usize::from(d.x > 0.) } else { 2 + usize::from(d.y > 0.) };
    *ports[index].get_or_insert_with(|| obj.boundary(toward))
}

impl Board {
    /// Compare the direct doglegs with lanes beside intervening shapes.
    /// Place ports on the horizontal or vertical axis of each endpoint.
    pub fn route(&self, o: &Object) -> Vec<Pt> {
        if o.kind != Kind::Elbow {
            return self.ends(o).to_vec();
        }
        let [from, to] = o.links.map(|index| index.map(|i| &self.objects[i]));
        let a = from.map_or(o.a, Object::center);
        let b = to.map_or(o.b, Object::center);
        let obstacles: Vec<Frame> =
            self.objects.iter().enumerate().filter(|(i, other)| !other.kind.line() && !o.links.contains(&Some(*i)) && self.visible(*i)).map(|(_, obj)| obj.rotated_frame()).collect();
        if (a.x == b.x || a.y == b.y) && !obstacles.iter().any(|ob| ob.intersects(Frame::from(a, b))) {
            return self.ends(o).to_vec();
        }
        // A return branch should not cover another arrowhead at
        // either end of the route.
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        for (i, link) in self.objects.iter().enumerate() {
            if !link.kind.connector() || !self.visible(i) {
                continue;
            }
            if o.links[0].is_some() && link.links[1] == o.links[0] {
                let origin = link.links[0].map_or(link.a, |i| self.objects[i].center());
                incoming.push(origin - a);
            }
            if o.links[1].is_some() && link.links[0] == o.links[1] {
                let destination = link.links[1].map_or(link.b, |i| self.objects[i].center());
                outgoing.push(destination - b);
            }
        }
        let mut start_ports = [None; 4];
        let mut end_ports = [None; 4];
        let mut best = (f32::INFINITY, Vec::new());
        let mut consider = |mut route: Vec<Pt>| {
            route.dedup();
            if route.len() < 2 {
                return;
            }
            let last = route.len() - 1;
            if let Some(obj) = from {
                let port = port(obj, route[1], &mut start_ports);
                if last > 1 && (port - a).length() > (route[1] - a).length() {
                    return;
                }
                route[0] = port;
            }
            if let Some(obj) = to {
                let port = port(obj, route[last - 1], &mut end_ports);
                if last > 1 && (port - b).length() > (route[last - 1] - b).length() {
                    return;
                }
                route[last] = port;
            }
            route.dedup();
            if route.len() < 2 {
                return;
            }
            let mut cost = route.len() as f32 * 8.;
            let conflicts = |neighbors: &[Pt], direction: Pt| neighbors.iter().any(|v| (v.x * direction.x + v.y * direction.y) > 0.95 * v.length() * direction.length());
            if conflicts(&incoming, route[1] - a) {
                cost += self.width + self.height;
            }
            if conflicts(&outgoing, route[route.len() - 2] - b) {
                cost += self.width + self.height;
            }
            for seg in route.windows(2) {
                let frame = Frame::from(seg[0], seg[1]);
                cost += frame.size().length();
                for obstacle in &obstacles {
                    if frame.intersects(*obstacle) {
                        cost += 100000.;
                    }
                }
            }
            if cost < best.0 {
                best = (cost, route);
            }
        };
        let mid = (a + b) * 0.5;
        consider(vec![a, Pt::new(mid.x, a.y), Pt::new(mid.x, b.y), b]);
        consider(vec![a, Pt::new(a.x, mid.y), Pt::new(b.x, mid.y), b]);
        consider(vec![a, Pt::new(a.x, b.y), b]);
        consider(vec![a, Pt::new(b.x, a.y), b]);
        let span = Frame::from(a, b);
        // A branch can leave through a short stem and arrive on a
        // different side. This keeps the shared stem clear of labels.
        if let (Some(start), Some(end)) = (from, to)
            && a.x != b.x
            && a.y != b.y
        {
            for (shape, center, other) in [(start, a, b), (end, b, a)] {
                let radius = shape.rotated_frame().size() * 0.5;
                let x = center.x + (radius.x + 2. * GRID).copysign(other.x - center.x);
                let y = center.y + (radius.y + 2. * GRID).copysign(other.y - center.y);
                if x > span.0.x && x < span.1.x {
                    consider(vec![a, Pt::new(x, a.y), Pt::new(x, mid.y), Pt::new(b.x, mid.y), b]);
                }
                if y > span.0.y && y < span.1.y {
                    consider(vec![a, Pt::new(a.x, y), Pt::new(mid.x, y), Pt::new(mid.x, b.y), b]);
                }
            }
        }
        let endpoints = from.into_iter().chain(to).map(Object::rotated_frame).reduce(Frame::union);
        for bounds in obstacles.iter().copied().filter(|ob| ob.intersects(span)).take(12).chain(endpoints) {
            for x in [bounds.0.x - 12., bounds.1.x + 12.] {
                if x >= 0. && x <= self.width {
                    consider(vec![a, Pt::new(x, a.y), Pt::new(x, b.y), b]);
                }
            }
            for y in [bounds.0.y - 12., bounds.1.y + 12.] {
                if y >= 0. && y <= self.height {
                    consider(vec![a, Pt::new(a.x, y), Pt::new(b.x, y), b]);
                }
            }
        }
        if best.1.is_empty() { self.ends(o).to_vec() } else { best.1 }
    }
}

pub fn midpoint(path: &[Pt]) -> Pt {
    let mut left = path.windows(2).map(|w| (w[1] - w[0]).length()).sum::<f32>() * 0.5;
    for w in path.windows(2) {
        let d = w[1] - w[0];
        if left <= d.length() {
            return w[0] + d * (left / d.length().max(0.001));
        }
        left -= d.length();
    }
    path[0]
}
