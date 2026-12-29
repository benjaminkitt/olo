//! Geometry during a drag is measured from the press, never from the
//! previous frame. Reversing a move or resizing back loses no precision.

use super::{
    document::{Frame, Guide, Ink, Kind, Object, Pt},
    editing::{Editor, Page},
    paths::{Contour, Knot},
};

#[derive(Clone, Copy)]
pub struct Snap {
    pub grid: bool,
    pub smart: bool,
    pub direct: bool,
    pub tolerance: f32,
}

#[derive(Clone, Copy)]
pub enum Mark {
    Alignment(Guide),
    Gap { a: Pt, b: Pt },
}

impl Page {
    pub fn snap(&self, moving: Frame, skip: &[usize], threshold: f32) -> (Pt, Vec<Mark>) {
        let board = &self.drawing;
        let others: Vec<_> = board.objects.iter().enumerate().filter_map(|(i, o)| (!skip.contains(&i) && board.visible(i) && !o.kind.line()).then(|| o.rotated_frame())).collect();
        let mut marks = Vec::new();
        let mut adjust = |vertical: bool| {
            let anchors = moving.marks(vertical);
            let mut best = threshold + 0.001;
            let mut at = 0.;
            let mut offer = |candidate: f32| {
                for x in anchors {
                    let diff = candidate - x;
                    if diff.abs() < best.abs() {
                        best = diff;
                        at = candidate;
                    }
                }
            };
            for guide in &board.guides {
                if guide.horizontal == vertical {
                    offer(guide.at);
                }
            }
            for x in Frame(Pt::default(), board.size()).marks(vertical) {
                offer(x);
            }
            for other in &others {
                for x in other.marks(vertical) {
                    offer(x);
                }
            }
            let mut lo = None::<f32>;
            let mut hi = None::<f32>;
            let [l, center, r] = anchors;
            for other in &others {
                if other.1.axis(!vertical) < moving.0.axis(!vertical) || other.0.axis(!vertical) > moving.1.axis(!vertical) {
                    continue;
                }
                let [a, _, b] = other.marks(vertical);
                if b <= l {
                    lo = Some(lo.map_or(b, |v| v.max(b)));
                }
                if a >= r {
                    hi = Some(hi.map_or(a, |v| v.min(a)));
                }
            }
            if let (Some(a), Some(b)) = (lo, hi) {
                let d = (a + b) * 0.5 - center;
                if d.abs() < best.abs() && (b - a) > r - l {
                    let at = |x| if vertical { Pt::new(moving.center().x, x) } else { Pt::new(x, moving.center().y) };
                    marks.push(Mark::Gap { a: at(a), b: at(l + d) });
                    marks.push(Mark::Gap { a: at(r + d), b: at(b) });
                    return d;
                }
            }
            if best.abs() <= threshold {
                marks.push(Mark::Alignment(Guide { horizontal: vertical, at }));
                best
            } else {
                0.
            }
        };
        (Pt::new(adjust(false), adjust(true)), marks)
    }
    fn snap_point(&self, at: Pt, skip: &[usize], snap: Snap) -> (Pt, Vec<Mark>) {
        let p = self.drawing.clamp(at.rounded(snap.grid));
        if snap.smart {
            let (d, marks) = self.snap(Frame(p, p), skip, snap.tolerance);
            (self.drawing.clamp(p + d), marks)
        } else {
            (p, Vec::new())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Node {
    pub contour: usize,
    pub index: usize,
}

#[derive(Clone, Copy)]
enum Motion {
    Create,
    Marquee(bool),
    Move,
    Resize(usize),
    Rotate,
    Guide(usize),
    Knot(Node, i8),
}

pub struct Drag {
    pub before: Page,
    first: Pt,
    action: Motion,
    pub marks: Vec<Mark>,
    pub marquee: Option<Frame>,
}

impl Drag {
    fn new(before: Page, first: Pt, action: Motion) -> Self {
        Self { before, first, action, marks: Vec::new(), marquee: None }
    }
}

impl Editor {
    pub fn start(&mut self, tool: Option<Kind>, ink: Ink, at: Pt, snap: Snap, shift: bool) {
        self.cancel();
        let mut before = self.page.clone();
        let near = |p: Pt| (p - at).length() <= snap.tolerance;
        let action = if let Some(kind) = tool {
            if !self.page.can_add() {
                return;
            }
            let start = self.page.snap_point(at, &[], snap).0;
            let mut o = Object::new(kind, ink, start, start);
            if kind.connector() {
                o.links[0] = self.page.drawing.hit(at, snap.tolerance, true);
            }
            self.page.append(o);
            Motion::Create
        } else if !shift && self.page.rotation_handle(snap.tolerance * 4.).is_some_and(near) {
            Motion::Rotate
        } else if !shift && let Some(i) = self.page.handles().into_iter().position(near) {
            Motion::Resize(i)
        } else if let Some(index) = self.page.drawing.hit(at, snap.tolerance, false) {
            if shift || snap.direct || !self.page.selection.contains(&index) {
                self.page.pick_object(index, shift, snap.direct);
            }
            if !self.page.selection.contains(&index) {
                return;
            }
            before.selection.clone_from(&self.page.selection);
            before.layer = self.page.layer;
            Motion::Move
        } else {
            if !shift {
                self.page.selection.clear();
            }
            Motion::Marquee(shift)
        };
        self.drag = Some(Drag::new(before, at, action));
    }

    pub fn start_guide(&mut self, at: Pt, horizontal: bool, tolerance: f32, delete: bool) {
        self.cancel();
        let before = self.page.clone();
        let guides = &mut self.page.revise().guides;
        let i = if let Some(i) = guides.iter().position(|g| (at.axis(g.horizontal) - g.at).abs() <= tolerance) {
            if delete {
                guides.remove(i);
                self.remember("Remove Guide", before);
                return;
            }
            i
        } else if !delete && guides.len() < 256 {
            guides.push(Guide { horizontal, at: at.axis(horizontal) });
            guides.len() - 1
        } else {
            return;
        };
        self.drag = Some(Drag::new(before, at, Motion::Guide(i)));
    }

    pub fn start_node(&mut self, at: Pt, tolerance: f32, double: bool) -> Option<Node> {
        self.cancel();
        if let Some(o) = self.page.single().filter(|o| o.can_convert()) {
            let paths = o.contours();
            for (contour, c) in paths.iter().enumerate() {
                for (index, k) in c.nodes.iter().enumerate() {
                    let node = Node { contour, index };
                    for (handle, p) in [(0, k.p), (-1, k.incoming), (1, k.outgoing)] {
                        if (p - at).length() <= tolerance {
                            if double {
                                self.toggle_smooth(node);
                            } else {
                                self.drag = Some(Drag::new(self.page.clone(), at, Motion::Knot(node, handle)));
                            }
                            return Some(node);
                        }
                    }
                }
            }
            if double {
                for (contour, c) in paths.iter().enumerate() {
                    for (i, (a, b)) in c.edges().enumerate() {
                        let mut prev = a.p;
                        for n in 1..=64 {
                            let t = n as f32 / 64.;
                            let s = 1. - t;
                            let next = a.p * (s * s * s) + a.outgoing * (3. * s * s * t) + b.incoming * (3. * s * t * t) + b.p * (t * t * t);
                            if at.segment_distance(prev, next) <= tolerance {
                                self.change("Insert Node", |o| {
                                    let mut paths = o.contours();
                                    paths[contour].split(i, t - 1. / 128.);
                                    o.reshape(paths);
                                });
                                return Some(Node { contour, index: i + 1 });
                            }
                            prev = next;
                        }
                    }
                }
            }
        }
        self.page.selection = self.page.drawing.hit(at, tolerance, true).filter(|&i| self.page.drawing.objects[i].can_convert()).into_iter().collect();
        None
    }

    pub fn toggle_smooth(&mut self, node: Node) {
        self.change("Change Handles", |o| {
            let mut paths = o.contours();
            let Some(c) = paths.get_mut(node.contour) else { return };
            let n = c.nodes.len();
            if node.index >= n {
                return;
            }
            let old = c.nodes[node.index];
            let prev = c.nodes[(node.index + n - 1) % n].p;
            let next = c.nodes[(node.index + 1) % n].p;
            let delta = if n == 2 { (next - old.p) * 0.33 } else { (next - prev) * (1. / 6.) };
            c.nodes[node.index] = if old.incoming == old.p && old.outgoing == old.p { Knot { p: old.p, incoming: old.p - delta, outgoing: old.p + delta } } else { Knot::new(old.p) };
            o.reshape(paths);
        });
    }

    pub fn remove_node(&mut self, node: Node) {
        self.change("Delete Node", |o| {
            let mut paths = o.contours();
            let Some(c) = paths.get_mut(node.contour) else { return };
            if node.index >= c.nodes.len() {
                return;
            }
            if c.nodes.len() > 2 {
                c.nodes.remove(node.index);
            } else if paths.len() > 1 {
                paths.remove(node.contour);
            }
            o.reshape(paths);
        });
    }

    pub fn drag_to(&mut self, at: Pt, snap: Snap, constrain: bool) {
        let Some(drag) = self.drag.as_mut() else { return };
        let from = &drag.before;
        let at = from.drawing.clamp(at);
        let delta = (at - drag.first).rounded(snap.grid);
        let page = &mut self.page;
        match drag.action {
            Motion::Marquee(extend) => {
                let frame = Frame::from(drag.first, at);
                page.selection = if extend { from.selection.clone() } else { Vec::new() };
                if frame.size().length() < 1. {
                    return;
                }
                drag.marquee = Some(frame);
                for i in 0..from.drawing.objects.len() {
                    if !from.drawing.editable(i) || page.selection.contains(&i) {
                        continue;
                    }
                    let bounds = from.drawing.object_frame(i);
                    let crossing = at.x < drag.first.x;
                    if (crossing && frame.intersects(bounds)) || (!crossing && frame.encloses(bounds)) {
                        page.pick_object(i, true, snap.direct);
                    }
                }
                return;
            }
            Motion::Guide(i) => {
                let p = from.drawing.clamp(at.rounded(snap.grid));
                let guide = &mut page.revise().guides[i];
                guide.at = p.axis(guide.horizontal);
                return;
            }
            Motion::Move => {
                let Some(frame) = from.frame() else { return };
                if delta == Pt::default() {
                    page.drawing = from.drawing.clone();
                    drag.marks.clear();
                    return;
                }
                let mut by = delta;
                if snap.smart {
                    let (adjust, marks) = from.snap(frame.shifted(delta), &from.selection, snap.tolerance);
                    by = by + adjust;
                    drag.marks = marks;
                }
                if constrain {
                    if by.x.abs() >= by.y.abs() {
                        by.y = 0.;
                    } else {
                        by.x = 0.;
                    }
                }
                by = frame.limit_move(by, from.drawing.size());
                page.transform(from, &from.selection, |o| o.translate(by));
                return;
            }
            Motion::Rotate => {
                let Some(frame) = from.frame() else { return };
                let angle = |p: Pt| {
                    let d = p - frame.center();
                    d.y.atan2(d.x).to_degrees()
                };
                let degrees = angle(at) - angle(drag.first);
                page.rotate(from, if constrain { (degrees / 15.).round() * 15. } else { degrees });
                return;
            }
            _ => {}
        }
        let Some(i) = page.primary() else { return };
        let skip = if matches!(drag.action, Motion::Create) { &[][..] } else { &from.selection[..] };
        let (dest, marks) = from.snap_point(at, skip, snap);
        drag.marks = marks;
        if !matches!(drag.action, Motion::Create) && (at - drag.first).length() < 0.1 {
            page.drawing = from.drawing.clone();
            return;
        }
        let mut o = if matches!(drag.action, Motion::Create) { page.drawing.objects[i].clone() } else { from.drawing.objects[i].clone() };
        match drag.action {
            Motion::Knot(node, handle) => {
                let mut contours = o.contours();
                let k = &mut contours[node.contour].nodes[node.index];
                if handle == 0 {
                    *k = k.map(|p| p + (dest - k.p));
                } else if handle < 0 {
                    k.incoming = dest;
                    if !constrain {
                        k.outgoing = k.p * 2. - dest;
                    }
                } else {
                    k.outgoing = dest;
                    if !constrain {
                        k.incoming = k.p * 2. - dest;
                    }
                }
                if !o.reshape(contours) {
                    return;
                }
            }
            Motion::Resize(n) if page.selection.len() > 1 || !o.kind.line() => {
                let old = from.property_frame().unwrap();
                let anchor = old.corners()[(n + 2) % 4];
                let angle = if page.selection.len() == 1 { o.angle } else { 0. };
                let fixed = anchor.turn(old.center(), angle);
                let mut diff = dest.turn(fixed, -angle) - fixed;
                if constrain && old.size().x > 0. && old.size().y > 0. {
                    let ratio = (diff.x.abs() / old.size().x).max(diff.y.abs() / old.size().y);
                    diff = old.size().scaled(Pt::new(diff.x.signum(), diff.y.signum())) * ratio;
                }
                let mid = (fixed + diff * 0.5).turn(fixed, angle);
                let size = Pt::new(diff.x.abs(), diff.y.abs());
                page.resize(from, old, Frame(mid - size * 0.5, mid + size * 0.5));
                return;
            }
            Motion::Create if !o.kind.line() => {
                let d = dest - o.a;
                o.b = if constrain {
                    let room = from.drawing.size();
                    let dx = if d.x < 0. { o.a.x } else { room.x - o.a.x };
                    let dy = if d.y < 0. { o.a.y } else { room.y - o.a.y };
                    o.a + Pt::new(d.x.signum(), d.y.signum()) * d.x.abs().max(d.y.abs()).min(dx).min(dy)
                } else {
                    dest
                };
            }
            Motion::Create | Motion::Resize(_) => {
                let start = matches!(drag.action, Motion::Resize(0));
                let fixed = if start { o.b } else { o.a };
                let mut p = dest;
                if constrain {
                    let d = dest - fixed;
                    if d.x.abs() > d.y.abs() {
                        p.y = fixed.y;
                    } else {
                        p.x = fixed.x;
                    }
                }
                if start {
                    o.a = p;
                } else {
                    o.b = p;
                }
                if o.kind.connector() {
                    let end = usize::from(!start);
                    let other = o.links[1 - end];
                    o.links[end] = page.drawing.hit(at, snap.tolerance, true).filter(|&j| Some(j) != other);
                }
            }
            _ => return,
        }
        page.revise().objects[i] = o;
    }

    pub fn finish(&mut self, constrain: bool) {
        let Some(drag) = self.drag.take() else { return };
        let name = match drag.action {
            Motion::Create => {
                let i = self.page.primary().unwrap();
                let limits = self.page.drawing.size();
                let o = &mut self.page.revise().objects[i];
                if !o.kind.line() && o.a == o.b {
                    let side = 96_f32.min(limits.x).min(limits.y);
                    let size = if constrain { Pt::new(side, side) } else { Pt::new(144_f32.min(limits.x), 96_f32.min(limits.y)) };
                    o.a = Pt::new((o.a.x - size.x / 2.).clamp(0., limits.x - size.x), (o.a.y - size.y / 2.).clamp(0., limits.y - size.y));
                    o.b = o.a + size;
                }
                if o.kind.line() && (o.a - o.b).length() < 1. {
                    self.page = drag.before;
                    return;
                }
                "Draw Shape"
            }
            Motion::Resize(_) => "Resize",
            Motion::Move => "Move",
            Motion::Rotate => "Rotate",
            Motion::Knot(..) => "Edit Path",
            Motion::Guide(_) => "Place Guide",
            Motion::Marquee(_) => return,
        };
        self.remember(name, drag.before);
    }

    pub fn commit_path(&mut self, mut c: Contour, mut ink: Ink, closed: bool) -> bool {
        if !self.page.can_add() {
            return false;
        }
        c.closed = closed;
        ink.filled &= closed;
        let Some(o) = Object::from_contours(ink, vec![c]) else { return false };
        self.edit("Draw Path", |page| page.append(o))
    }
}
