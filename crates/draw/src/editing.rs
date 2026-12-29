//! An edit records one named step. The snapshots share untouched pages,
//! images and curves, including while the pointer is moving.

use super::document::{Board, Drawing, Frame, GRID, Ink, Kind, MAX_OBJECTS, Object, Pt};
use super::gestures::Drag;
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Default, Clone)]
pub struct Page {
    pub drawing: Arc<Drawing>,
    pub selection: Vec<usize>,
    pub layer: usize,
}

impl Page {
    pub fn new(drawing: Drawing) -> Self {
        let layer = drawing.layers.iter().rposition(|l| !l.locked && !l.hidden).unwrap_or_default();
        Self { drawing: Arc::new(drawing), selection: Vec::new(), layer }
    }
    pub fn primary(&self) -> Option<usize> {
        self.selection.last().copied()
    }
    pub fn selected(&self) -> Option<&Object> {
        self.primary().and_then(|i| self.drawing.objects.get(i))
    }
    pub fn single(&self) -> Option<&Object> {
        self.selected().filter(|_| self.selection.len() == 1)
    }
    pub fn sorted(&self) -> Vec<usize> {
        let mut result = self.selection.clone();
        result.sort_unstable();
        result.dedup();
        result
    }
    pub fn can_add(&self) -> bool {
        self.drawing.objects.len() < MAX_OBJECTS && self.drawing.layers.get(self.layer).is_some_and(|l| !l.hidden && !l.locked)
    }
    pub fn members(&self, i: usize) -> Vec<usize> {
        let o = &self.drawing.objects[i];
        if let Some(g) = o.groups.last() {
            self.drawing.objects.iter().enumerate().filter_map(|(j, other)| (other.groups.last() == Some(g) && self.drawing.editable(j)).then_some(j)).collect()
        } else {
            vec![i]
        }
    }
    pub fn pick(&mut self, i: usize, toggle: bool) {
        self.pick_object(i, toggle, false);
    }

    pub fn pick_object(&mut self, i: usize, toggle: bool, direct: bool) {
        if i >= self.drawing.objects.len() || !self.drawing.editable(i) {
            return;
        }
        if !toggle {
            self.selection.clear();
        }
        let group = if direct { vec![i] } else { self.members(i) };
        let remove = self.selection.contains(&i);
        self.selection.retain(|idx| !group.contains(idx));
        if !remove {
            self.selection.extend(group);
        }
        self.layer = self.drawing.objects[i].layer;
    }
    pub fn select_all(&mut self) {
        self.selection = (0..self.drawing.objects.len()).filter(|&i| self.drawing.editable(i)).collect();
    }
    pub fn bounds(&self, objects: &[usize]) -> Option<Frame> {
        objects.iter().map(|&i| self.drawing.object_frame(i)).reduce(Frame::union)
    }
    pub fn frame(&self) -> Option<Frame> {
        self.bounds(&self.selection)
    }
    pub fn property_frame(&self) -> Option<Frame> {
        self.single().filter(|o| !o.kind.line()).map(Object::frame).or_else(|| self.frame())
    }
    pub fn handles(&self) -> Vec<Pt> {
        if let Some(o) = self.single() {
            if o.kind.line() {
                return self.drawing.ports(self.selection[0]).to_vec();
            }
            return o.frame().corners().map(|p| o.rotate(p)).to_vec();
        }
        self.frame().map(|b| b.corners().to_vec()).unwrap_or_default()
    }
    pub fn angle(&self) -> f32 {
        let Some(o) = self.single() else { return 0. };
        if !o.kind.line() {
            return o.angle;
        }
        let [a, b] = self.drawing.ports(self.selection[0]);
        let delta = b - a;
        delta.y.atan2(delta.x).to_degrees()
    }
    pub fn rotation_handle(&self, gap: f32) -> Option<Pt> {
        if self.single().is_some_and(|o| o.kind.line()) {
            return None;
        }
        let frame = self.property_frame()?;
        let p = Pt::new(frame.center().x, frame.0.y - gap);
        Some(self.single().map_or(p, |o| o.rotate(p)))
    }
    pub fn revise(&mut self) -> &mut Drawing {
        Arc::make_mut(&mut self.drawing)
    }
    pub fn set_page(&mut self, index: usize) {
        if index < self.drawing.pages.len() {
            self.revise().active = index;
            self.selection.clear();
            self.layer = self.drawing.layers.iter().rposition(|l| !l.hidden && !l.locked).unwrap_or_default();
        }
    }
    pub fn append(&mut self, mut object: Object) {
        object.layer = self.layer;
        let index = self.drawing.objects.len();
        self.revise().objects.push(object);
        self.selection = vec![index];
        self.sort_layers();
    }
    pub fn apply_order(&mut self, order: &[usize]) {
        if order.len() == self.drawing.objects.len() && order.iter().copied().eq(0..order.len()) {
            return;
        }
        let map = self.revise().reorder(order);
        self.selection = self.selection.iter().filter_map(|&i| map[i]).collect();
    }
    pub fn sort_layers(&mut self) {
        let mut order: Vec<_> = (0..self.drawing.objects.len()).collect();
        order.sort_by_key(|&i| self.drawing.objects[i].layer);
        self.apply_order(&order);
    }
    pub fn remove_selected(&mut self) {
        let keep: Vec<_> = (0..self.drawing.objects.len()).filter(|i| !self.selection.contains(i)).collect();
        self.apply_order(&keep);
    }
    pub fn subset(&self) -> Board {
        let mut board = (**self.drawing).clone();
        board.reorder(&self.sorted());
        for o in &mut board.objects {
            o.layer = 0;
        }
        board.layers = vec![Default::default()];
        board.guides.clear();
        board
    }
    /// Copies get fresh group IDs and links relative to the insertion
    /// point. Links to objects that were not copied are already detached.
    pub fn insert(&mut self, mut source: Board, offset: Pt) {
        let n = self.drawing.objects.len();
        if source.objects.is_empty() || source.objects.len() + n > MAX_OBJECTS || !self.can_add() {
            return;
        }
        let mut next = self.next_group();
        let mut groups = BTreeMap::new();
        for o in &mut source.objects {
            o.translate(offset);
            o.layer = self.layer;
            o.links = o.links.map(|index| index.map(|i| i + n));
            for id in &mut o.groups {
                *id = *groups.entry(*id).or_insert_with(|| {
                    let g = next;
                    next += 1;
                    g
                });
            }
        }
        self.selection = (n..n + source.objects.len()).collect();
        self.revise().objects.extend(source.objects);
        self.sort_layers();
    }
    /// Leave the original label and the copy readable. Try the adjacent
    /// grid positions first, then the nearest clear row or column.
    pub fn open_position(&self, frame: Frame, fallback: Pt) -> Pt {
        let area = Frame(Pt::default(), self.drawing.size());
        let occupied: Vec<_> = self.drawing.objects.iter().enumerate().filter(|(i, o)| self.drawing.visible(*i) && !o.kind.line()).map(|(_, o)| o.rotated_frame()).collect();
        let free = |by: Pt| {
            let next = frame.shifted(by);
            area.encloses(next) && occupied.iter().all(|o| !o.intersects(next))
        };
        if free(fallback) {
            return fallback;
        }
        let size = frame.size() + Pt::new(GRID, GRID);
        for delta in [Pt::new(size.x, 0.), Pt::new(0., size.y), Pt::new(-size.x, 0.), Pt::new(0., -size.y)] {
            if free(delta) {
                return delta;
            }
        }
        let mut best = (f32::INFINITY, fallback);
        for o in &occupied {
            let x = o.1.x + GRID - frame.0.x;
            let y = o.1.y + GRID - frame.0.y;
            for delta in [Pt::new(x, 0.), Pt::new(0., y), Pt::new(x, y)] {
                let d = delta.length();
                if d < best.0 && free(delta) {
                    best = (d, delta);
                }
            }
        }
        best.1
    }

    fn next_group(&self) -> u32 {
        let mut ids = self.drawing.objects.iter().flat_map(|o| o.groups.iter().copied()).collect::<Vec<_>>();
        ids.sort_unstable();
        let mut start = 1;
        for id in ids {
            if id.saturating_sub(start) >= 16 * MAX_OBJECTS as u32 {
                break;
            }
            start = id + 1;
        }
        start
    }
    pub fn can_group(&self) -> bool {
        self.selection.len() > 1
            && self.selection.iter().all(|&i| self.drawing.objects[i].groups.len() < 16)
            && self.selected().and_then(|o| o.groups.last()).is_none_or(|id| self.selection.iter().any(|&i| self.drawing.objects[i].groups.last() != Some(id)))
    }
    pub fn arrange_units(&self) -> Vec<Vec<usize>> {
        let mut units: Vec<Vec<usize>> = Vec::new();
        let mut groups = BTreeMap::new();
        for &i in &self.selection {
            // Attached connectors follow their shapes. Counting one as a
            // separate object would also insert an extra distribution gap.
            if self.drawing.objects[i].links != [None; 2] {
                continue;
            }
            let g = self.drawing.objects[i].groups.last();
            let at = g.map_or(units.len(), |id| *groups.entry(id).or_insert(units.len()));
            if at == units.len() {
                units.push(Vec::new());
            }
            units[at].push(i);
        }
        units
    }

    pub fn transform(&mut self, from: &Page, indices: &[usize], f: impl Fn(&mut Object)) {
        let drawing = self.revise();
        for &i in indices {
            let mut object = from.drawing.objects[i].clone();
            if object.links.iter().flatten().any(|j| !indices.contains(j)) {
                let ends = from.drawing.ports(i);
                for (k, link) in object.links.iter_mut().enumerate() {
                    if link.is_some_and(|j| !indices.contains(&j)) {
                        *link = None;
                        if k == 0 {
                            object.a = ends[0];
                        } else {
                            object.b = ends[1];
                        }
                    }
                }
            }
            f(&mut object);
            drawing.objects[i] = object;
        }
    }
    pub fn rotate(&mut self, from: &Page, by: f32) {
        let Some(frame) = from.frame() else { return };
        let c = frame.center();
        self.transform(from, &from.selection, |o| {
            if o.kind.line() {
                o.a = o.a.turn(c, by);
                o.b = o.b.turn(c, by);
            } else {
                o.translate(o.center().turn(c, by) - o.center());
                o.angle = (o.angle + by).rem_euclid(360.);
            }
        });
    }
    pub fn resize(&mut self, from: &Page, old: Frame, new: Frame) {
        let ratio = |a: f32, b: f32| if a.abs() > 0.001 { b / a } else { 1. };
        let scale = Pt::new(ratio(old.size().x, new.size().x), ratio(old.size().y, new.size().y));
        let adjust = |p: Pt| new.0 + (p - old.0).scaled(scale);
        self.transform(from, &from.selection, |o| {
            o.a = adjust(o.a);
            o.b = adjust(o.b);
        });
    }
}

const MAX_STEPS: usize = 64;
const HISTORY_PICTURES: u64 = 128 << 20;

struct Step {
    before: Page,
    name: &'static str,
    removed_bytes: u64,
}

// Only charge the step that removed the last copy of each image.
// Moving, duplicating and regrouping a picture retain the same pixels.
fn removed_bytes(old: &Drawing, new: &Drawing) -> u64 {
    let mut images = old.pictures().peekable();
    if images.peek().is_none() {
        return 0;
    }
    let mut seen: HashSet<_> = new.pictures().map(Arc::as_ptr).collect();
    images.filter(|p| seen.insert(Arc::as_ptr(p))).map(|p| p.png.capacity() as u64 + p.pixels() * 4).sum()
}

#[derive(Default)]
pub struct Editor {
    pub page: Page,
    saved: Option<Arc<Drawing>>,
    modified: bool,
    back: VecDeque<Step>,
    forward: Vec<Step>,
    pub drag: Option<Drag>,
    pub revision: u64,
}

static REVISION: AtomicU64 = AtomicU64::new(1);

impl Editor {
    pub fn loaded(page: Page, dirty: bool) -> Self {
        Self { modified: dirty, saved: (!dirty).then(|| page.drawing.clone()), page, revision: REVISION.fetch_add(1, Ordering::Relaxed), ..Self::default() }
    }
    pub fn committed(&self) -> &Page {
        self.drag.as_ref().map_or(&self.page, |d| &d.before)
    }
    pub fn saved(&mut self) {
        self.saved = Some(self.page.drawing.clone());
        self.modified = false;
    }
    pub fn dirty(&self) -> bool {
        self.modified
    }
    fn changed(&mut self) {
        self.revision = REVISION.fetch_add(1, Ordering::Relaxed);
        let current = &self.page.drawing;
        self.modified = self.saved.as_ref().is_none_or(|saved| !Arc::ptr_eq(saved, current) && saved != current);
    }
    pub fn undo_name(&self) -> Option<&'static str> {
        self.back.back().map(|s| s.name)
    }
    pub fn redo_name(&self) -> Option<&'static str> {
        self.forward.last().map(|s| s.name)
    }
    pub fn history(&self) -> (usize, Vec<&'static str>) {
        (self.back.len(), self.back.iter().chain(self.forward.iter().rev()).map(|s| s.name).collect())
    }
    pub fn jump(&mut self, at: usize) {
        if at > self.back.len() + self.forward.len() {
            return;
        }
        while self.back.len() > at {
            self.undo();
        }
        while self.back.len() < at {
            self.redo();
        }
    }
    pub fn undo(&mut self) {
        if let Some(mut step) = self.back.pop_back() {
            std::mem::swap(&mut self.page, &mut step.before);
            self.forward.push(step);
            self.changed();
        }
    }
    pub fn redo(&mut self) {
        if let Some(mut step) = self.forward.pop() {
            std::mem::swap(&mut self.page, &mut step.before);
            self.back.push_back(step);
            self.changed();
        }
    }
    pub fn remember(&mut self, name: &'static str, before: Page) -> bool {
        if before.drawing == self.page.drawing {
            return false;
        }
        if !self.page.drawing.valid() {
            self.page = before;
            return false;
        }
        let removed_bytes = removed_bytes(&before.drawing, &self.page.drawing);
        self.forward.clear();
        let mut retained = removed_bytes + self.back.iter().map(|step| step.removed_bytes).sum::<u64>();
        // The latest edit is always reversible, even after deleting a
        // whole page of photographs in one step.
        while self.back.len() >= MAX_STEPS || retained > HISTORY_PICTURES {
            let Some(oldest) = self.back.pop_front() else { break };
            retained -= oldest.removed_bytes;
        }
        self.changed();
        self.back.push_back(Step { before, name, removed_bytes });
        true
    }
    pub fn edit(&mut self, name: &'static str, mutator: impl FnOnce(&mut Page)) -> bool {
        let before = self.page.clone();
        mutator(&mut self.page);
        self.remember(name, before)
    }
    pub fn change(&mut self, name: &'static str, edit: impl Fn(&mut Object)) {
        if self.page.selection.is_empty() {
            return;
        }
        self.edit(name, |page| {
            let ids = page.selection.clone();
            let drawing = page.revise();
            for i in ids {
                edit(&mut drawing.objects[i]);
            }
        });
    }
    pub fn add_text(&mut self, at: Pt, ink: Ink, label: String, width: f32) -> bool {
        if !self.page.can_add() {
            return false;
        }
        self.edit("Add Text", |page| {
            let size = page.drawing.size();
            let w = width.min(size.x).max(48.);
            let a = Pt::new((at.x - w * 0.5).clamp(0., size.x - w), (at.y - 18.).clamp(0., size.y - 36.));
            let mut obj = Object::new(Kind::Text, ink, a, a + Pt::new(w, 36.));
            obj.label = label;
            page.append(obj);
        })
    }
    pub fn nudge(&mut self, delta: Pt) {
        let Some(frame) = self.page.frame() else { return };
        let delta = frame.limit_move(delta, self.page.drawing.size());
        if delta == Pt::default() {
            return;
        }
        self.edit("Move", |page| {
            let from = page.clone();
            page.transform(&from, &from.selection, |o| o.translate(delta));
        });
    }
    pub fn duplicate(&mut self) {
        let Some(frame) = self.page.frame() else { return };
        let room = self.page.drawing.size();
        let offset = |p: f32, limit: f32| if p + GRID <= limit { GRID } else { -GRID };
        let by = frame.limit_move(Pt::new(offset(frame.1.x, room.x), offset(frame.1.y, room.y)), room);
        let by = self.page.open_position(frame, by);
        self.edit("Duplicate", |page| page.insert(page.subset(), by));
    }
    pub fn reorder(&mut self, target: Option<usize>) {
        if self.page.selection.is_empty() {
            return;
        }
        let name = match target {
            Some(0) => "Send to Back",
            Some(_) => "Bring to Front",
            None => "Delete",
        };
        self.edit(name, |page| {
            let Some(target) = target else {
                return page.remove_selected();
            };
            let mut order: Vec<_> = (0..page.drawing.objects.len()).collect();
            order.sort_by_key(|&i| (page.drawing.objects[i].layer, page.selection.contains(&i) == (target != 0)));
            page.apply_order(&order);
        });
    }
    pub fn group(&mut self, create: bool) {
        if create && !self.page.can_group() {
            return;
        }
        let id = self.page.next_group();
        self.change(if create { "Group" } else { "Ungroup" }, |o| {
            if create {
                o.groups.push(id);
            } else {
                o.groups.pop();
            }
        });
    }
    pub fn align(&mut self, vertical: bool, mark: usize) {
        let mut units: Vec<_> = self.page.arrange_units().into_iter().map(|ids| (self.page.bounds(&ids).unwrap(), ids)).collect();
        if units.len() < 2 || (mark == 3 && units.len() < 3) {
            return;
        }
        let Some(frame) = units.iter().map(|(bounds, _)| *bounds).reduce(Frame::union) else { return };
        units.sort_by(|a, b| a.0.0.axis(vertical).total_cmp(&b.0.0.axis(vertical)));
        let gap = (frame.size().axis(vertical) - units.iter().map(|(b, _)| b.size().axis(vertical)).sum::<f32>()) / (units.len() - 1) as f32;
        let mut next = frame.0.axis(vertical);
        self.edit(if mark == 3 { "Distribute" } else { "Align" }, |page| {
            let from = page.clone();
            for (unit, ids) in units {
                let offset = if mark == 3 {
                    let offset = next - unit.0.axis(vertical);
                    next += unit.size().axis(vertical) + gap;
                    offset
                } else {
                    frame.marks(vertical)[mark] - unit.marks(vertical)[mark]
                };
                let by = if vertical { Pt::new(0., offset) } else { Pt::new(offset, 0.) };
                page.transform(&from, &ids, |o| o.translate(by));
            }
        });
    }
    pub fn property(&mut self, field: &str, value: f32) -> bool {
        let Some(frame) = self.page.property_frame() else { return false };
        if !value.is_finite() {
            return false;
        }
        self.edit("Transform", |page| {
            let from = page.clone();
            match field {
                "x" | "y" => {
                    let by = if field == "x" { Pt::new(value - frame.0.x, 0.) } else { Pt::new(0., value - frame.0.y) };
                    page.transform(&from, &from.selection, |o| o.translate(by));
                }
                "width" | "height" if value > 0. => {
                    let mut size = frame.size();
                    if field == "width" {
                        size.x = value;
                    } else {
                        size.y = value;
                    }
                    page.resize(&from, frame, Frame(frame.0, frame.0 + size));
                }
                "angle" => {
                    let old = from.angle();
                    page.rotate(&from, value - old);
                }
                _ => {}
            }
        })
    }
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
    pub fn cancel(&mut self) {
        if let Some(drag) = self.drag.take() {
            self.page = drag.before;
        }
    }
}
