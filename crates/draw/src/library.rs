//! Symbols are editable paths made from the same knots as the pen.
//! A template adds one page and leaves existing artwork intact.

use super::{
    Workspace,
    document::{Board, Ink, Kind, MAX_BOARDS, Object, Pt},
    paths::{Contour, Knot},
};
use olo_kit::{
    Cx, Element, ParentElement as _, PathBuilder, Styled as _, canvas, div, metrics as m, point, px, style,
    widgets::{Button, heading},
    words,
};
use std::sync::Arc;

pub const SYMBOLS: [&str; 15] =
    ["Start or End", "Process", "Decision", "Input or Output", "Document", "Cloud", "Router", "Switch", "Workstation", "Firewall", "Database", "Service", "Queue", "Component", "Package"];
pub const TEMPLATES: [&str; 5] = ["Approval Flow", "Office Network", "Web Application", "Mountain Lake", "Flower Study"];

fn points(coords: &[(f32, f32)], closed: bool) -> Contour {
    Contour::poly(coords.iter().map(|&(x, y)| Pt::new(x, y)), closed)
}

fn symbol(index: usize, ink: Ink, a: Pt, b: Pt) -> Object {
    let mut shapes = Vec::new();
    let rect = |x: f32, y: f32, w: f32, h: f32| points(&[(x, y), (x + w, y), (x + w, y + h), (x, y + h)], true);
    let line = |a, b| points(&[a, b], false);
    let mut outline = match index {
        0 => points(&[(25., 0.), (75., 0.), (75., 60.), (25., 60.)], true),
        1 => return Object::new(Kind::Rectangle, ink, a, b),
        2 => return Object::new(Kind::Diamond, ink, a, b),
        3 => points(&[(16., 0.), (100., 0.), (84., 60.), (0., 60.)], true),
        4 => points(&[(0., 0.), (100., 0.), (100., 52.), (0., 52.)], true),
        5 => points(&[(14., 55.), (16., 20.), (48., 8.), (85., 19.), (86., 55.)], true),
        6 => {
            shapes.extend([line((14., 29.), (86., 29.)), line((50., 9.), (50., 51.)), points(&[(22., 23.), (14., 29.), (22., 35.)], false), points(&[(78., 23.), (86., 29.), (78., 35.)], false)]);
            Object::new(Kind::Ellipse, ink, Pt::default(), Pt::new(100., 60.)).contours().remove(0)
        }
        7 => {
            for i in 0..6 {
                shapes.push(rect(7. + i as f32 * 15., 39., 10., 10.));
            }
            rect(0., 0., 100., 60.)
        }
        8 => {
            shapes.push(rect(6., 5., 88., 37.));
            points(&[(0., 0.), (100., 0.), (100., 48.), (57., 48.), (57., 55.), (74., 55.), (74., 60.), (26., 60.), (26., 55.), (43., 55.), (43., 48.), (0., 48.)], true)
        }
        9 => {
            for y in [15., 30., 45.] {
                shapes.push(line((0., y), (100., y)));
            }
            for i in 0..4 {
                let y = i as f32 * 15.;
                let x = if i % 2 == 0 { 33. } else { 16. };
                for x in [x, x + 34.] {
                    shapes.push(line((x, y), (x, y + 15.)));
                }
            }
            rect(0., 0., 100., 60.)
        }
        10 => {
            let mut rim = line((0., 10.), (100., 10.));
            rim.nodes[0].outgoing = Pt::new(0., 22.);
            rim.nodes[1].incoming = Pt::new(100., 22.);
            shapes.push(rim);
            points(&[(0., 10.), (100., 10.), (100., 50.), (0., 50.)], true)
        }
        11 => points(&[(18., 0.), (82., 0.), (100., 30.), (82., 60.), (18., 60.), (0., 30.)], true),
        12 => {
            for x in [25., 50., 75.] {
                shapes.push(line((x, 0.), (x, 60.)));
            }
            rect(0., 0., 100., 60.)
        }
        13 => {
            for y in [12., 36.] {
                shapes.push(rect(0., y, 22., 12.));
            }
            rect(11., 0., 89., 60.)
        }
        _ => points(&[(0., 0.), (36., 0.), (42., 10.), (100., 10.), (100., 60.), (0., 60.)], true),
    };
    let mut handles = |i: usize, out: (f32, f32), incoming: (f32, f32)| {
        let j = (i + 1) % outline.nodes.len();
        outline.nodes[i].outgoing = Pt::new(out.0, out.1);
        outline.nodes[j].incoming = Pt::new(incoming.0, incoming.1);
    };
    match index {
        0 => {
            handles(1, (108., 0.), (108., 60.));
            handles(3, (-8., 60.), (-8., 0.));
        }
        4 => handles(2, (55., 24.), (38., 82.)),
        5 => {
            handles(0, (-9., 52.), (-4., 18.));
            handles(1, (16., 6.), (33., -5.));
            handles(2, (69., -9.), (85., 6.));
            handles(3, (108., 20.), (105., 54.));
        }
        10 => {
            handles(0, (0., -3.), (100., -3.));
            handles(2, (100., 63.), (0., 63.));
        }
        _ => {}
    }
    shapes.insert(0, outline);
    let mut obj = Object::from_contours(ink, shapes).expect("built-in symbol has a path");
    obj.a = a;
    obj.b = b;
    obj
}

pub const COLLECTIONS: [&str; 3] = ["flowchart", "network", "architecture"];
pub const PRESETS: [&str; 5] = ["approval", "office", "web", "mountain", "flower"];

pub fn template(cx: &Cx<Workspace>, preset: &str, width: f32, available: bool) -> Option<Element> {
    let i = PRESETS.iter().position(|&key| key == preset)?;
    let add = Button::new(TEMPLATES[i]).enabled(available).max_width(width).on_click(cx.listener(move |v, _, cx| {
        v.action(&format!("template:{i}"), cx);
    }));
    Some(div().w_full().flex().flex_shrink_0().child(add))
}

pub fn symbols(cx: &Cx<Workspace>, collection: &str, width: f32, available: bool) -> Option<Element> {
    let group = COLLECTIONS.iter().position(|&key| key == collection)?;
    let title = ["Flowchart", "Network", "Architecture"][group];
    let mut area = div().w_full().flex().flex_col().gap(px(m::SPACING)).flex_shrink_0().child(heading(title));
    for (i, label) in SYMBOLS.iter().copied().enumerate().skip(group * 5).take(5) {
        let icon = canvas(move |g, b| {
            let obj = symbol(i, Ink::default(), Pt::default(), Pt::new(32., 20.));
            let map = |p: Pt| b.origin + point(px(p.x + 2.), px(p.y + 2.));
            for fill in [true, false] {
                let mut path = if fill { PathBuilder::fill() } else { PathBuilder::stroke(px(1.2)) };
                for c in obj.contours() {
                    path.move_to(map(c.nodes[0].p));
                    for (a, b) in c.edges() {
                        if a.p == a.outgoing && b.p == b.incoming {
                            path.line_to(map(b.p));
                        } else {
                            path.cubic_bezier_to(map(b.p), map(a.outgoing), map(b.incoming));
                        }
                    }
                    if c.closed {
                        path.close();
                    }
                }
                if let Ok(p) = path.build() {
                    let [r, gc, b] = if fill { obj.ink.fill().unwrap() } else { obj.ink.stroke() };
                    g.paint_path(p, style::c([r, gc, b, 255]));
                }
            }
        })
        .w(px(36.))
        .h(px(24.))
        .flex_shrink_0()
        .paint_key(i as u64);
        area = area.child(div().w_full().flex().items_center().gap(px(m::SPACING)).child(icon).child(Button::new(label).small().enabled(available).max_width((width - 44.).max(96.)).on_click(
            cx.listener(move |v, _, cx| {
                v.action(&format!("symbol:{i}"), cx);
            }),
        )));
    }
    Some(area)
}

fn sample(index: usize) -> Board {
    let mut page = Board { name: words::tr(TEMPLATES[index]).to_owned(), ..Board::default() };
    let color = |i| Ink { color: i, ..Ink::default() };
    if index < 3 {
        let nodes = match index {
            0 => vec![(0, 0, 120., 130., "Request"), (1, 1, 390., 130., "Review"), (2, 3, 660., 130., "Approved?"), (4, 2, 660., 370., "Publish"), (1, 4, 390., 370., "Revise")],
            1 => vec![(5, 0, 390., 52., "Internet"), (6, 1, 390., 235., ""), (8, 0, 100., 430., ""), (7, 5, 390., 430., "Switch"), (10, 3, 680., 430., "Backup")],
            _ => vec![(5, 0, 90., 125., "Browser"), (11, 1, 390., 125., "API"), (10, 5, 690., 125., "Database"), (14, 2, 90., 355., "Assets"), (12, 3, 390., 355., ""), (11, 0, 690., 355., "Worker")],
        };
        for (shape, c, x, y, label) in nodes {
            let mut o = symbol(shape, color(c), Pt::new(x, y), Pt::new(x + 180., y + 104.));
            o.label = words::tr(label).into();
            o.text.bold = true;
            page.objects.push(o);
        }
        let edges = match index {
            0 => vec![(0, 1, ""), (1, 2, ""), (2, 3, "Yes"), (2, 4, "No"), (4, 1, "")],
            1 => vec![(0, 1, ""), (1, 3, ""), (3, 2, ""), (3, 4, "")],
            _ => vec![(0, 1, ""), (1, 2, ""), (0, 3, ""), (1, 4, ""), (4, 5, ""), (5, 2, "")],
        };
        for (i, j, label) in edges {
            let mut edge = Object::new(Kind::Elbow, color(6), page.objects[i].center(), page.objects[j].center());
            edge.links = [Some(i), Some(j)];
            edge.label = words::tr(label).into();
            page.objects.push(edge);
        }
        let mut title = Object::new(Kind::Text, color(7), Pt::new(54., 26.), Pt::new(366., 76.));
        title.label.clone_from(&page.name);
        title.text.bold = true;
        title.text.size = 32;
        title.text.align = -1;
        page.objects.push(title);
    } else {
        let paint = |start, end| Ink { width: 0, fill_rgb: Some(start), gradient: Some(end), ..Ink::default() };
        if index == 3 {
            page.objects.push(Object::new(Kind::Rectangle, paint([96, 164, 213], [255, 231, 195]), Pt::default(), Pt::new(960., 600.)));
            page.objects.push(Object::new(Kind::Ellipse, paint([255, 248, 191], [255, 182, 111]), Pt::new(600., 88.), Pt::new(762., 250.)));
            for (coords, top, bottom) in [
                (vec![(0., 280.), (180., 138.), (324., 274.), (505., 104.), (690., 314.), (836., 171.), (960., 276.), (960., 446.), (0., 446.)], [97, 123, 165], [190, 188, 199]),
                (vec![(0., 216.), (212., 310.), (345., 226.), (566., 375.), (810., 286.), (960., 238.), (960., 442.), (0., 442.)], [40, 87, 104], [106, 156, 154]),
                (vec![(0., 380.), (250., 410.), (501., 419.), (750., 386.), (960., 370.), (960., 600.), (0., 600.)], [107, 191, 196], [28, 94, 127]),
            ] {
                page.objects.push(Object::from_contours(paint(top, bottom), vec![points(&coords, true)]).unwrap());
            }
        } else {
            let c = Pt::new(480., 300.);
            for i in 0..12 {
                let base = c - Pt::new(0., 21.);
                let top = Pt::new(480., 42.);
                let mut petal = Contour { closed: true, nodes: vec![Knot::new(base), Knot::new(top)] };
                petal.nodes[0].outgoing = Pt::new(306., 135.);
                petal.nodes[0].incoming = Pt::new(654., 135.);
                petal.nodes[1].incoming = Pt::new(405., 10.);
                petal.nodes[1].outgoing = Pt::new(555., 10.);
                let mut ink = paint(if i % 2 == 0 { [206, 53, 88] } else { [246, 123, 97] }, [255, 222, 126]);
                ink.opacity = 78;
                let petal = petal.map(|p| p.turn(c, i as f32 * 30.));
                page.objects.push(Object::from_contours(ink, vec![petal]).unwrap());
            }
            page.objects.push(Object::new(Kind::Ellipse, paint([250, 177, 48], [145, 70, 27]), c - Pt::new(57., 57.), c + Pt::new(57., 57.)));
        }
    }
    page
}

impl Workspace {
    pub fn add_symbol(&mut self, index: usize, cx: &mut Cx<Self>) {
        if index >= SYMBOLS.len() || !self.editor.page.can_add() {
            return;
        }
        let size = self.editor.page.drawing.size();
        let r = Pt::new(size.x.min(240.) * 0.36, size.y.min(150.) * 0.32);
        let c = size * 0.5 + Pt::new(1., 1.) * ((self.editor.page.drawing.objects.len() % 7) as f32 * 12.).min(size.x.min(size.y) * 0.12);
        let mut object = symbol(index, self.default_ink, c - r, c + r);
        let offset = self.editor.page.open_position(object.frame(), Pt::default());
        object.translate(offset);
        if !self.editor.edit("Add Shape", |p| p.append(object)) {
            Self::warn_page_limit(cx);
            return;
        }
        self.inspector.pane.show_rest();
        self.choose_mode("select", true, cx);
        self.focus.focus(cx);
    }

    pub fn add_template(&mut self, index: usize, cx: &mut Cx<Self>) {
        if index >= TEMPLATES.len() || self.editor.page.drawing.pages.len() >= MAX_BOARDS {
            return;
        }
        let template = Arc::new(sample(index));
        if !self.editor.edit("Add Template", |p| {
            let active = p.drawing.active;
            if p.drawing.objects.is_empty() && **p.drawing == Board::default() {
                p.revise().pages[active] = template;
                p.set_page(active);
            } else {
                p.revise().pages.insert(active + 1, template);
                p.set_page(active + 1);
            }
        }) {
            Self::warn_page_limit(cx);
            return;
        }
        self.inspector.show(0);
        self.inspector.pane.show_rest();
        self.choose_mode("select", true, cx);
        self.focus.focus(cx);
    }
}
