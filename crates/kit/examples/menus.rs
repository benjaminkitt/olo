//! The kit's menus, for looking at them closely (`tsession` at every
//! scale and look): a bar of every kind of item (keys of every symbol,
//! checks, a submenu, separators, items that can't be chosen, a note, a
//! minimized window's mark) and a button that opens a menu.
//!
//! `menus [file|edit|view|new|walk]` opens that menu by itself shortly after
//! the window shows, as its bar or its button would, for a picture of it.

use olo_kit::{
    Corner, Cx, Element, Menu, ParentElement as _, Styled as _, View, WindowOptions, div,
    menu::{self, MenuBar},
    metrics as m, point, px, size,
    widgets::{Button, StringView},
};

struct Menus {
    said: String,
    icons: bool,
    sidebar: bool,
    walk: bool,
}

#[derive(Clone)]
enum Msg {
    Open(String),
}

fn file() -> Menu {
    Menu::new("File")
        .app_items(Some("sound"))
        .item("New", "new")
        .key("n")
        .item("Open…", "open")
        .key("o")
        .submenu(Menu::new("Open Recent").item("Notes.txt", "recent:1").item("Plan for the Week.md", "recent:2").separator().item("Clear Menu", "clear-recent"))
        .close_quit()
}

fn edit() -> Menu {
    Menu::new("Edit")
        .item("Undo", "undo")
        .key("z")
        .item("Redo", "redo")
        .shift_key("z")
        .separator()
        .item("Cut", "cut")
        .key("x")
        .item("Copy", "copy")
        .key("c")
        .item("Paste", "paste")
        .key("v")
        .item("Select All", "select-all")
        .key("a")
        .separator()
        .find_items(false)
}

fn view(icons: bool, sidebar: bool) -> Menu {
    Menu::new("View")
        .item("As Icons", "as-icons")
        .checked(icons)
        .item("As List", "as-list")
        .checked(!icons)
        .separator()
        .item("Show Sidebar", "sidebar")
        .checked(sidebar)
        .keys("⌥⌘S")
        .separator()
        .item("Zoom In", "zoom-in")
        .keys("⌘=")
        .item("Zoom Out", "zoom-out")
        .keys("⌘-")
        .item("Actual Size", "actual-size")
        .keys("⌘0")
        .separator()
        .item("Previous Tab", "tab-prev")
        .keys("⌃⌥←")
        .item("Next Tab", "tab-next")
        .keys("⌃⌥→")
        .item("Move Up", "up")
        .keys("⇧⌘↑")
        .item("Move Down", "down")
        .keys("⇧⌘↓")
        .item("Every Modifier", "all")
        .keys("⌃⌥⇧⌘F")
        .separator()
        .item("Kache", "window:1")
        .minimized(true)
        .note("2 windows open")
        .item("Can’t Be Chosen", "never")
        .enabled(false)
}

fn new_menu() -> Menu {
    Menu::new("New Key").item("Ed25519", "key:0").separator().item("ECDSA", "key:1").item("RSA", "key:2")
}

impl View for Menus {
    type Message = Msg;

    fn message(&mut self, message: Msg, cx: &mut Cx<Self>) {
        let Msg::Open(which) = message;
        // (The bar's own menu, opened as a click on its title opens it:
        // hung from the title, which is lit. Opened at a place of the
        // example's own, the View menu hung under File, its title unlit:
        // Opus's and Neon's looks, 2026-11-28.)
        let title = match which.as_str() {
            "walk" => {
                menu::focus_menu_bar(cx);
                return;
            }
            "file" => "File",
            "edit" => "Edit",
            "view" => "View",
            "new" => {
                let at = olo_kit::Bounds { origin: point(px(m::WINDOW_INSET), px(menu::BAR_HEIGHT + m::WINDOW_INSET)), size: size(px(80.0), px(m::CONTROL_HEIGHT)) };
                menu::popup(cx, new_menu(), at, Corner::BottomLeft, |_, _| {});
                return;
            }
            _ => return,
        };
        // (By its title as the bar shows it, in the language chosen.)
        menu::open_bar_menu_titled(cx, olo_kit::words::tr(title));
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "as-icons" => self.icons = true,
            "as-list" => self.icons = false,
            "sidebar" => self.sidebar = !self.sidebar,
            _ => {}
        }
        self.said = format!("Chose “{command}”.");
        cx.invalidate();
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let bar = MenuBar::of(self, cx, |v: &mut Menus, _| {
            let mut menus = vec![file(), edit(), view(v.icons, v.sidebar)];
            if v.walk {
                menus.push(Menu::new("Window").item("Minimize", "minimize"));
                menus.push(Menu::new("Help").item("User’s Guide", "help"));
            }
            menus
        });
        div().size_full().flex().flex_col().child(bar).child(
            div()
                .flex()
                .flex_col()
                .gap(px(m::SPACING))
                .p(px(m::WINDOW_INSET))
                .child(Button::new("New").menu().on_click(|_, cx| {
                    let at = cx.listener_bounds();
                    menu::popup(cx, new_menu(), at, Corner::BottomLeft, |_, _| {});
                }))
                .child(StringView::new(self.said.clone())),
        )
    }
}

fn main() {
    let open = std::env::args().nth(1);
    olo_kit::run("olo.menus-example", move |_| {
        let walk = open.as_deref() == Some("walk");
        olo_kit::open_window(WindowOptions::new("Menus", if walk { 194.0 } else { 420.0 }, 460.0), move |cx| {
            // (Once the window is up and has the keyboard.)
            if let Some(which) = open.clone() {
                cx.after(std::time::Duration::from_millis(500), Msg::Open(which));
            }
            Menus { said: "Nothing chosen yet.".into(), icons: true, sidebar: true, walk }
        });
    });
}
