use super::*;
use std::sync::{Arc, Mutex};

const ITEMS: [&str; 10] = ["/open", "/mode", "/named", "/plain", "/foreign", "/two", "/private", "/edit", "/off", "/large"];

fn object(path: &'static str) -> Ref {
    (":1.42".into(), OwnedObjectPath::try_from(path).unwrap())
}

struct Item(&'static str);

#[zbus::interface(name = "org.a11y.atspi.Accessible")]
impl Item {
    fn get_state(&self) -> Vec<u32> {
        let mut state = if self.0 == "/hidden" { 0 } else { 1 << state::SHOWING };
        if self.0 == "/editable" {
            state |= 1 << state::EDITABLE;
        }
        vec![state, 0]
    }

    fn get_role_name(&self) -> &str {
        match self.0 {
            "/menu" => "menu",
            "/mode" => "menu item radio",
            "/plain" => "button",
            "/open_label" => "presentation",
            "/mode_label" | "/editable" | "/hidden" | "/long" => "label",
            "/password" => "password text",
            _ => "menu item",
        }
    }

    fn get_children(&self) -> Vec<Ref> {
        if self.0 == "/menu" {
            return ITEMS.map(object).to_vec();
        }
        Vec::new()
    }

    fn get_relation_set(&self) -> Vec<(u32, Vec<Ref>)> {
        let labels = match self.0 {
            "/mode" => vec![object("/mode_label")],
            "/private" => vec![object("/password")],
            "/edit" => vec![object("/editable")],
            "/off" => vec![object("/hidden")],
            "/large" => vec![object("/long")],
            "/two" => vec![object("/open_label"), object("/mode_label")],
            "/foreign" => vec![(":1.99".into(), object("/open_label").1)],
            _ => vec![object("/open_label")],
        };
        vec![(2, labels)]
    }

    #[zbus(property)]
    fn name(&self) -> &str {
        if self.0 == "/named" { "Keep this name" } else { "" }
    }
}

struct Bounds(&'static str);

#[zbus::interface(name = "org.a11y.atspi.Component")]
impl Bounds {
    fn get_extents(&self, _coordinates: u32) -> (i32, i32, i32, i32) {
        if self.0 == "/menu" { (40, 60, 180, 240) } else { (8, 8, 120, 22) }
    }
}

type Reads = Arc<Mutex<Vec<(&'static str, i32, i32)>>>;
struct Text(&'static str, Reads);

#[zbus::interface(name = "org.a11y.atspi.Text")]
impl Text {
    #[zbus(property)]
    fn character_count(&self) -> i32 {
        if self.0 == "/long" {
            4097
        } else if self.0 == "/mode_label" {
            5
        } else {
            10
        }
    }

    fn get_text(&self, start: i32, end: i32) -> &str {
        self.1.lock().unwrap().push((self.0, start, end));
        if self.0 == "/mode_label" { "Fixée" } else { "New Window" }
    }
}

#[test]
fn an_unnamed_menu_item_uses_only_its_own_visible_label() {
    use zbus::blocking::connection::Builder;
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let observed = reads.clone();
    let server = std::thread::spawn(move || {
        let mut builder = Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p();
        for path in ITEMS {
            builder = builder.serve_at(path, Item(path)).unwrap().serve_at(path, Bounds(path)).unwrap();
        }
        for path in ["/open_label", "/mode_label", "/password", "/editable", "/hidden", "/long"] {
            builder = builder.serve_at(path, Item(path)).unwrap().serve_at(path, Text(path, observed.clone())).unwrap();
        }
        builder.serve_at("/menu", Item("/menu")).unwrap().serve_at("/menu", Bounds("/menu")).unwrap().build().unwrap()
    });
    let c = Builder::async_io_unix_stream(b).p2p().method_timeout(CALL_TIMEOUT).build().unwrap();
    let _server = server.join().unwrap();
    let nodes = read_frame(&c, &object("/menu"), false).unwrap().nodes;
    // A separate menu already gives item coordinates relative to its popup.
    assert_eq!((nodes[1].x, nodes[1].y), (8., 8.));
    let names: Vec<_> = nodes.iter().skip(1).map(|node| node.name.as_deref()).collect();
    assert_eq!(names, [Some("New Window"), Some("Fixée"), Some("Keep this name"), None, None, None, None, None, None, None]);
    assert_eq!(&*reads.lock().unwrap(), &[("/open_label", 0, 10), ("/mode_label", 0, 5)]);
}
