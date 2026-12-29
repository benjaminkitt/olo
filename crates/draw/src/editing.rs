//! A drag is one undo step. The page before the press stays available
//! for Escape, and movement is measured from that page on every event.

use std::{collections::VecDeque, sync::Arc};

use super::document::{Drawing, GRID, HEIGHT, Ink, Kind, MAX_OBJECTS, Object, Pt, WIDTH};

#[derive(Default, Clone)]
pub struct Page {
    pub drawing: Arc<Drawing>,
    pub selection: Option<usize>,
}

impl Page {
    pub fn selected(&self) -> Option<&Object> {
        self.selection.and_then(|i| self.drawing.objects.get(i))
    }

    fn detached(&self, mut object: Object) -> Object {
        if object.links != [None; 2] {
            let [a, b] = self.drawing.ends(&object);
            if (a - b).length() >= 3. {
                object.a = a.on_page();
                object.b = b.on_page();
            }
            object.links = [None; 2];
        }
        object
    }

    pub fn handles(&self) -> Vec<Pt> {
        let Some(o) = self.selected() else { return Vec::new() };
        if o.kind.line() { self.drawing.ends(o).to_vec() } else { o.corners().to_vec() }
    }

    fn revise(&mut self) -> &mut Drawing {
        Arc::make_mut(&mut self.drawing)
    }
}

#[derive(Clone, Copy)]
enum Motion {
    Create,
    Move,
    Resize(usize),
}

struct Drag {
    before: Page,
    first: Pt,
    action: Motion,
}

#[derive(Default)]
pub struct Editor {
    pub page: Page,
    saved: Option<Arc<Drawing>>,
    back: VecDeque<Page>,
    forward: Vec<Page>,
    drag: Option<Drag>,
}

impl Editor {
    pub fn loaded(page: Page, dirty: bool) -> Self {
        Self { saved: (!dirty).then(|| page.drawing.clone()), page, ..Self::default() }
    }

    pub fn committed(&self) -> &Page {
        self.drag.as_ref().map_or(&self.page, |d| &d.before)
    }

    pub fn saved(&mut self) {
        self.saved = Some(self.page.drawing.clone());
    }

    pub fn dirty(&self) -> bool {
        let drawing = &self.committed().drawing;
        self.saved.as_ref().is_none_or(|saved| !Arc::ptr_eq(saved, drawing) && saved != drawing)
    }

    pub fn can_undo(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn undo(&mut self) {
        if let Some(previous) = self.back.pop_back() {
            self.forward.push(std::mem::replace(&mut self.page, previous));
        }
    }

    pub fn redo(&mut self) {
        if let Some(next) = self.forward.pop() {
            self.back.push_back(std::mem::replace(&mut self.page, next));
        }
    }

    fn remember(&mut self, before: Page) {
        if before.drawing == self.page.drawing {
            self.page.drawing = before.drawing;
            return;
        }
        if self.back.len() >= 64 {
            self.back.pop_front();
        }
        self.back.push_back(before);
        self.forward.clear();
    }

    pub fn change(&mut self, edit: impl FnOnce(&mut Object)) {
        if let Some(i) = self.page.selection {
            let before = self.page.clone();
            edit(&mut self.page.revise().objects[i]);
            self.remember(before);
        }
    }

    fn append(&mut self, obj: Object) {
        let index = self.page.drawing.objects.len();
        self.page.revise().objects.push(obj);
        self.page.selection = Some(index);
    }

    pub fn add_text(&mut self, at: Pt, ink: Ink, label: String, width: f32) {
        let before = self.page.clone();
        let w = width.clamp(72., WIDTH);
        let a = Pt::new((at.x - w * 0.5).clamp(0., WIDTH - w), (at.y - 18.).clamp(0., HEIGHT - 36.));
        let mut obj = Object::new(Kind::Text, ink, a, a + Pt::new(w, 36.));
        obj.label = label;
        self.append(obj);
        self.remember(before);
    }

    pub fn nudge(&mut self, delta: Pt) {
        if let Some(obj) = self.page.selected() {
            let mut next = self.page.detached(obj.clone());
            next.translate(delta);
            self.change(|o| *o = next);
        }
    }

    pub fn duplicate(&mut self) {
        if let Some(obj) = self.page.selected() {
            let before = self.page.clone();
            let mut copy = self.page.detached(obj.clone());
            let offset = |p: f32, limit: f32| if p + GRID <= limit { GRID } else { -GRID };
            let max = copy.bounds()[1];
            copy.translate(Pt::new(offset(max.x, WIDTH), offset(max.y, HEIGHT)));
            self.append(copy);
            self.remember(before);
        }
    }

    pub fn reorder(&mut self, target: Option<usize>) {
        if let Some(i) = self.page.selection {
            let before = self.page.clone();
            self.page.revise().reorder(i, target);
            self.page.selection = target;
            self.remember(before);
        }
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn cancel(&mut self) {
        if let Some(drag) = self.drag.take() {
            self.page = drag.before;
        }
    }

    /// A click with a shape tool creates a standard size. Dragging sets
    /// the opposite corner instead. Line tools always need two ends.
    pub fn start(&mut self, tool: Option<Kind>, ink: Ink, at: Pt, grid: bool, tolerance: f32) {
        self.cancel();
        let mut before = self.page.clone();
        let action = if let Some(kind) = tool {
            if self.page.drawing.objects.len() >= MAX_OBJECTS {
                return;
            }
            let start = at.rounded(grid);
            let mut o = Object::new(kind, ink, start, start);
            if kind == Kind::Arrow {
                o.links[0] = self.page.drawing.hit(at, tolerance, true);
            }
            self.append(o);
            Motion::Create
        } else if let Some(i) = self.page.handles().iter().position(|&p| (p - at).length() <= tolerance) {
            Motion::Resize(i)
        } else {
            self.page.selection = self.page.drawing.hit(at, tolerance, false);
            if self.page.selection.is_none() {
                return;
            }
            before.selection = self.page.selection;
            Motion::Move
        };
        self.drag = Some(Drag { before, first: at, action });
    }

    pub fn drag_to(&mut self, at: Pt, grid: bool, constrain: bool, tolerance: f32) {
        let (Some(drag), Some(i)) = (&self.drag, self.page.selection) else { return };
        let mut o = match drag.action {
            Motion::Create => self.page.drawing.objects[i].clone(),
            _ => drag.before.drawing.objects[i].clone(),
        };
        let at = at.on_page();
        let dest = at.rounded(grid);
        match drag.action {
            Motion::Resize(_) if at == drag.first => {}
            Motion::Move => {
                let delta = (at - drag.first).rounded(grid);
                if delta != Pt::default() {
                    o = drag.before.detached(o);
                    o.translate(delta);
                }
            }
            Motion::Resize(n) if !o.kind.line() => {
                o.a = o.corners()[(n + 2) % 4];
                o.b = corner(o.a, dest, constrain);
            }
            Motion::Create if !o.kind.line() => {
                o.b = corner(o.a, dest, constrain);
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
                if o.kind == Kind::Arrow {
                    let end = usize::from(!start);
                    let other = o.links[1 - end];
                    o.links[end] = drag.before.drawing.hit(at, tolerance, true).filter(|&j| Some(j) != other);
                }
            }
        }
        self.page.revise().objects[i] = o;
    }

    pub fn finish(&mut self) {
        let (Some(drag), Some(i)) = (self.drag.take(), self.page.selection) else { return };
        let obj = &mut self.page.revise().objects[i];
        if matches!(drag.action, Motion::Create) && !obj.kind.line() && obj.a == obj.b {
            let size = Pt::new(144., 96.);
            obj.a = Pt::new((obj.a.x - size.x / 2.).clamp(0., WIDTH - size.x), (obj.a.y - size.y / 2.).clamp(0., HEIGHT - size.y));
            obj.b = obj.a + size;
        }
        if obj.large_enough() {
            self.remember(drag.before);
        } else {
            self.page = drag.before;
        }
    }
}

fn corner(start: Pt, end: Pt, constrain: bool) -> Pt {
    if !constrain {
        return end;
    }
    let d = end - start;
    let room = Pt::new(if d.x < 0. { start.x } else { WIDTH - start.x }, if d.y < 0. { start.y } else { HEIGHT - start.y });
    let side = d.x.abs().max(d.y.abs()).min(room.x).min(room.y);
    start + Pt::new(side * d.x.signum(), side * d.y.signum())
}
