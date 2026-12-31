//! Read the keyboard focus without fetching every label, value and
//! rectangle in an application. Keep each frame for window matching.
use super::*;

const COLLECTION: &str = "org.a11y.atspi.Collection";

pub(super) fn read(c: &Connection, frame: &Ref, states: &[u32], nodes: &mut Vec<UiNode>) {
    let Some(mut root) = read_node(c, frame, None, true, states) else { return };
    root.id = 1;
    nodes.push(root);
    if has(states, state::FOCUSED) {
        return;
    }
    // Qt can report focus on an anonymous layout ancestor as well
    // as its editor. Choose the first control the full tree would keep.
    let focused = match matches(c, frame) {
        Some(found) => found.iter().take(MAX_NODES).filter(|r| r.0 == frame.0 && *r != frame).find_map(|r| {
            // The application may have moved focus during the search.
            let states = call::<Vec<u32>>(c, r, ACCESSIBLE, "GetState", &())?;
            if !has(&states, state::FOCUSED) || !has(&states, state::SHOWING) {
                return None;
            }
            read_node(c, r, None, false, &states)
        }),
        None => {
            let mut left = MAX_NODES;
            by_state(c, frame, 0, &mut left)
        }
    };
    if let Some(mut node) = focused {
        node.id = 2;
        node.parent = Some(1);
        nodes.push(node);
    }
}

/// Collection.GetMatches uses signed state words. Require both states
/// and keep the application's traversal order.
fn matches(c: &Connection, frame: &Ref) -> Option<Vec<Ref>> {
    let flags = (1i32 << state::FOCUSED) | (1i32 << state::SHOWING);
    let rule = (vec![flags, 0], 1i32, HashMap::<String, String>::new(), 0i32, vec![0i32; 4], 0i32, Vec::<String>::new(), 0i32, false);
    call(c, frame, COLLECTION, "GetMatches", &(rule, 1u32, MAX_NODES as i32, true))
}

/// Some GTK and Qt versions have no Collection interface. Ask only
/// for states and child references until a focused control is found.
fn by_state(c: &Connection, current: &Ref, depth: usize, left: &mut usize) -> Option<UiNode> {
    if depth >= MAX_DEPTH || *left == 0 {
        return None;
    }
    for child in children(c, current) {
        if *left == 0 {
            break;
        }
        *left -= 1;
        if child.0 != current.0 {
            continue;
        }
        let Some(states) = call::<Vec<u32>>(c, &child, ACCESSIBLE, "GetState", &()) else { continue };
        if !has(&states, state::SHOWING) {
            continue;
        }
        if has(&states, state::FOCUSED)
            && let Some(node) = read_node(c, &child, None, false, &states)
        {
            return Some(node);
        }
        if let Some(found) = by_state(c, &child, depth + 1, left) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn object(path: &'static str) -> Ref {
        (":1.42".into(), OwnedObjectPath::try_from(path).unwrap())
    }

    struct Control(&'static str, Arc<AtomicUsize>);

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl Control {
        fn get_state(&self) -> Vec<u32> {
            // Qt can mark both an unnamed layout container and its editor.
            let focused = if matches!(self.0, "filler" | "password text") { 1 << state::FOCUSED } else { 0 };
            vec![1 << state::SHOWING | focused, 0]
        }

        fn get_children(&self) -> Vec<Ref> {
            match self.0 {
                "frame" => vec![object("/first"), object("/layout")],
                "filler" => vec![object("/entry")],
                _ => Vec::new(),
            }
        }

        fn get_role_name(&self) -> &str {
            self.0
        }

        #[zbus(property)]
        fn name(&self) -> &str {
            if self.0 == "button" {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
            if self.0 == "filler" { "" } else { self.0 }
        }
    }

    struct Bounds((i32, i32, i32, i32));

    #[zbus::interface(name = "org.a11y.atspi.Component")]
    impl Bounds {
        fn get_extents(&self, _coordinates: u32) -> (i32, i32, i32, i32) {
            self.0
        }
    }

    struct Text;

    #[zbus::interface(name = "org.a11y.atspi.Text")]
    impl Text {
        #[zbus(property)]
        fn character_count(&self) -> i32 {
            3
        }
    }

    struct Collection;

    #[zbus::interface(name = "org.a11y.atspi.Collection")]
    impl Collection {
        fn get_matches(&self, rule: (Vec<i32>, i32, HashMap<String, String>, i32, Vec<i32>, i32, Vec<String>, i32, bool), _order: u32, limit: i32, _traverse: bool) -> Vec<Ref> {
            if rule.0[0] == (1 << state::FOCUSED | 1 << state::SHOWING) && rule.1 == 1 {
                let mut matched = vec![object("/layout"), object("/entry")];
                if limit > 0 {
                    matched.truncate(limit as usize);
                }
                matched
            } else {
                Vec::new()
            }
        }
    }

    #[test]
    fn a_focus_answer_keeps_the_password_mask_without_reading_an_unrelated_button() {
        use zbus::blocking::connection::Builder;
        // The server can include its own shadow in WINDOW coordinates,
        // or report an unknown origin while its controls have usable bounds.
        for (collection, origin, entry) in [(true, (24, 21), (34, 61)), (false, (24, 21), (34, 61)), (true, (i32::MIN, i32::MIN), (10, 40))] {
            let reads = Arc::new(AtomicUsize::new(0));
            let count = reads.clone();
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                let mut builder = Builder::async_io_unix_stream(a).server(zbus::Guid::generate()).unwrap().p2p();
                for (path, role) in [("/frame", "frame"), ("/first", "button"), ("/layout", "filler"), ("/entry", "password text")] {
                    let rect = if path == "/frame" { (origin.0, origin.1, 800, 647) } else { (entry.0, entry.1, 120, 22) };
                    builder = builder.serve_at(path, Control(role, count.clone())).unwrap().serve_at(path, Bounds(rect)).unwrap();
                }
                if collection {
                    builder = builder.serve_at("/frame", Collection).unwrap();
                }
                builder.serve_at("/entry", Text).unwrap().build().unwrap()
            });
            let c = Builder::async_io_unix_stream(b).p2p().method_timeout(CALL_TIMEOUT).build().unwrap();
            let _server = server.join().unwrap();
            let frame = object("/frame");
            for focus_only in [true, false] {
                let tree = read_frame(&c, &frame, focus_only).unwrap();
                assert_eq!(reads.load(Ordering::Relaxed), usize::from(!focus_only));
                assert_eq!((tree.width, tree.height), (800, 647));
                let node = tree.nodes.iter().find(|n| n.focused).unwrap();
                assert_eq!((node.role.as_str(), node.value.as_deref()), ("PasswordInput", Some("•••")));
                assert_eq!((node.x, node.y, node.width, node.height), (10., 40., 120., 22.));
            }
        }
    }
}
