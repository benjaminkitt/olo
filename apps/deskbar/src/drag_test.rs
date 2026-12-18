//! Applications dragged into another order, in a bar with no display.

use super::*;
use olo_kit::lint::{DRAWN_GUARD, Lint, drawn};

struct Bar {
    window: WindowHandle<BarView>,
    model: Model,
    _program: Lint,
}

impl Bar {
    /// Alpha, Beta and Gamma on the workspace showing, Delta on the next.
    fn open(spot: Spot) -> Bar {
        let program = Lint::new();
        let mut deskbar = Deskbar::new(Vec::new(), spot, glances::Glances::new(), home::Home::default(), sni::Host::none());
        // (Window ids no app_server has given, should a click get out.)
        let windows = [("alpha", 0), ("beta", 0), ("gamma", 0), ("delta", 1)].into_iter().zip(u64::MAX - 8..).map(|((app, workspace), id)| {
            serde_json::from_value(serde_json::json!({"id": id, "app_id": format!("test.{app}"), "title": app, "workspace": workspace, "minimized": false, "focused": false})).unwrap()
        });
        deskbar.set_windows(windows.collect());
        let model: Model = Arc::new(Mutex::new(deskbar));
        let window = open_bar(model.clone(), None);
        if spot.is_row() {
            // (The display's answer is on its way: asked again until it is
            // here.)
            let began = Instant::now();
            while !drawn(&window, |cx| {
                cx.resize_window(size(px(1280.0), px(BAR_ROW)));
                cx.viewport_size().width == px(1280.0)
            }) {
                assert!(began.elapsed() < DRAWN_GUARD, "the row never got its width");
                std::thread::sleep(Duration::from_millis(3));
            }
        }
        Bar { window, model, _program: program }
    }

    /// The applications as agents read them, in the order they show in.
    fn apps(&self) -> Vec<(String, Point<Pixels>)> {
        self.window.with(|cx| cx.refresh());
        let nodes = drawn(&self.window, |cx| agent::tree(cx).nodes);
        let mut apps: Vec<_> =
            nodes.into_iter().filter_map(|n| Some((n.name.filter(|n| ["Alpha", "Beta", "Gamma", "Delta"].contains(&n.as_str()))?, point(px(n.x + n.width / 2.0), px(n.y + n.height / 2.0))))).collect();
        apps.sort_by(|(_, a), (_, b)| f32::from(a.y).total_cmp(&f32::from(b.y)).then(f32::from(a.x).total_cmp(&f32::from(b.x))));
        apps
    }

    fn names(&self) -> Vec<String> {
        self.apps().into_iter().map(|(name, _)| name).collect()
    }

    fn at(&self, name: &str) -> Point<Pixels> {
        self.apps().into_iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("no {name}")).1
    }

    /// `app` pressed and taken to each of `to`.
    fn hold(&self, app: &str, to: &[Point<Pixels>]) {
        let from = self.at(app);
        let took = drawn(&self.window, move |cx| cx.headless_button(from, MouseButton::Left, true));
        took.recv_timeout(DRAWN_GUARD).unwrap();
        for &at in to {
            let took = drawn(&self.window, move |cx| cx.headless_move(at, Some(MouseButton::Left), Default::default()));
            took.recv_timeout(DRAWN_GUARD).unwrap();
        }
    }

    fn release(&self, at: Point<Pixels>) {
        let took = drawn(&self.window, move |cx| cx.headless_button(at, MouseButton::Left, false));
        took.recv_timeout(DRAWN_GUARD).unwrap();
    }
}

fn by(at: Point<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(at.x + px(x), at.y + px(y))
}

#[test]
fn an_application_dragged_along_its_list_takes_its_place_there() {
    let bar = Bar::open(Spot::TopRight);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma", "Delta"]);
    // Down past the middle of another: after it.
    let to = by(bar.at("Beta"), 0.0, 4.0);
    bar.hold("Alpha", &[to]);
    bar.release(to);
    assert_eq!(bar.names(), ["Beta", "Alpha", "Gamma", "Delta"]);
    // Over another workspace's applications: the end of its own.
    let to = by(bar.at("Delta"), 0.0, 4.0);
    bar.hold("Beta", &[to]);
    bar.release(to);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Beta", "Delta"]);
    // Put back with Escape, the button still down.
    let to = by(bar.at("Alpha"), 0.0, -4.0);
    bar.hold("Beta", &[to]);
    drawn(&bar.window, |cx| cx.headless_key("escape")).recv_timeout(DRAWN_GUARD).unwrap();
    bar.release(to);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Beta", "Delta"]);
    // Let go of away from the bar: it left its list.
    let away = by(bar.at("Alpha"), -400.0, 0.0);
    bar.hold("Beta", &[away]);
    bar.release(away);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Beta", "Delta"]);
    // Its application quit while it was held: nothing moves.
    let to = by(bar.at("Alpha"), 0.0, -4.0);
    bar.hold("Beta", &[to]);
    let mut left = bar.model.read().windows.clone();
    left.retain(|w| w.app_id != "test.beta");
    bar.model.read().set_windows(left);
    assert_eq!(bar.names(), ["Alpha", "Gamma", "Delta"]);
    bar.release(to);
    assert_eq!(bar.model.read().order, ["test.alpha", "test.gamma", "test.beta", "test.delta"]);
}

#[test]
fn an_application_dragged_along_a_row_takes_its_place_there() {
    let bar = Bar::open(Spot::Top);
    assert_eq!(bar.names(), ["Alpha", "Beta", "Gamma"]);
    let to = by(bar.at("Alpha"), -4.0, 0.0);
    bar.hold("Gamma", &[to]);
    bar.release(to);
    assert_eq!(bar.names(), ["Gamma", "Alpha", "Beta"]);
}

/// What an agent asks for through Deskbar's socket.
#[test]
fn place_app_moves_only_applications_that_are_listed() {
    let order = ["test.alpha", "pid:7", "test.beta"].map(str::to_owned).to_vec();
    let mut d = Deskbar::new(order, Spot::TopRight, glances::Glances::new(), home::Home::default(), sni::Host::none());
    d.run_command("place-app:test.beta:pid:7");
    assert_eq!(d.order, ["test.alpha", "test.beta", "pid:7"]);
    d.run_command("place-app:pid:7:test.alpha");
    assert_eq!(d.order, ["pid:7", "test.alpha", "test.beta"]);
    d.run_command("place-app:pid:7:");
    assert_eq!(d.order, ["test.alpha", "test.beta", "pid:7"]);
    assert!(d.offers("place-app:pid:7:") && !d.offers("place-app:test.gone:test.beta"));
}
