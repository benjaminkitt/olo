//! A pair of Wayland windows for tools/dev/kit-invoke-menu-check.

use std::{cell::Cell, io::Write as _, path::PathBuf, rc::Rc};

use olo_kit::{Cx, Element, Menu, MenuBar, MenuItem, ParentElement as _, Styled as _, View, WindowOptions, div, point, px};

struct Document {
    id: &'static str,
    log: PathBuf,
    enabled: Rc<Cell<bool>>,
    busy: Rc<Cell<bool>>,
}

fn record(log: &PathBuf, id: &str, event: &str) {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
    file.write_all(format!("{id} {event}\n").as_bytes()).unwrap();
}

fn menus(enabled: bool) -> Vec<Menu> {
    vec![
        Menu::new("File")
            .item("Save", "save")
            .enabled(enabled)
            .item("First Copy", "copy")
            .enabled(false)
            .submenu(Menu::new("Options").open_with("Options", "options").item("Inspect", "inspect").enabled(false))
            .submenu(Menu::new("Unavailable").submenu(Menu::new("Nested").open_with("Nested", "nested").item("Hidden Action", "child")))
            .enabled(false),
        Menu::new("Edit").item("Second Copy", "copy"),
    ]
}

impl View for Document {
    type Message = ();

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let said = menus(self.enabled.get());
        let (id, log, enabled, busy) = (self.id, self.log.clone(), self.enabled.clone(), self.busy.clone());
        let current = move |_: &mut olo_kit::WindowCx| {
            record(&log, id, "refresh");
            (!busy.get()).then(|| menus(enabled.get()))
        };
        if self.id == "A" {
            let bar = MenuBar::asked(cx, said, current, olo_kit::menu::on_command, false);
            div().size_full().child(bar)
        } else {
            olo_kit::menu::offer_asked(cx, said, current);
            div().size_full()
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "toggle-save" => self.enabled.set(!self.enabled.get()),
            "toggle-refresh" => self.busy.set(!self.busy.get()),
            "protect" => olo_kit::agent::protect(cx, true),
            "show-disabled-root" => {
                let menu = Menu::new("Actions").submenu(Menu::new("Unavailable").item("Hidden Action", "hidden").keys("Ctrl+K").detail("Choose a document first")).enabled(false);
                let MenuItem::Submenu(root) = menu.items.into_iter().next().unwrap() else { unreachable!() };
                olo_kit::menu::context_menu(cx, root, point(px(42.0), px(46.0)), |_, _| {}).unwrap();
            }
            "web deferred" | "web unconfirmed" => {
                let reply: std::sync::mpsc::Sender<bool> = olo_kit::agent::defer_invocation(cx).unwrap();
                if command == "web deferred" {
                    std::thread::spawn(move || reply.send(true).unwrap());
                }
            }
            _ => record(&self.log, self.id, command),
        }
        true
    }
}

#[test]
#[ignore = "windows for the private Wayland commands-socket check"]
fn menu_windows() {
    let log = PathBuf::from(std::env::var_os("OLO_INVOKE_FIXTURE_LOG").unwrap());
    olo_kit::run("olo.test.invoke-menu", move |_| {
        for id in ["A", "B"] {
            let log = log.clone();
            olo_kit::open_window(WindowOptions::new(format!("Invoke menu {id}"), 360.0, 230.0), move |_| Document { id, log, enabled: Rc::new(Cell::new(id == "B")), busy: Rc::new(Cell::new(false)) });
        }
    });
}
