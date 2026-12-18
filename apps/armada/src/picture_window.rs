//! A picture opened from Agent Pins or Activity. The parent owns the
//! saved paths and serializes requests for the same file across windows.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use olo_armada_proto::{PinPicture, files::Delivery};
use olo_kit::{
    Child, Cx, Element, FontWeight, InteractiveElement as _, IntoElement as _, Menu, Messenger, MouseButton, MouseDownEvent, ParentElement as _, Styled as _, View, WindowOptions, div, menu,
    metrics as m, px, style,
    widgets::{Button, ImageView, StringView, button_width, image_view},
};

use crate::{
    ArmadaApp, Msg,
    pin_pictures::{self, Decoded},
    saving,
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    host: String,
    tree: String,
    item: String,
}

enum Source {
    Pin(Arc<PinPicture>, Arc<Vec<u8>>, String),
    Activity(Arc<Delivery>),
}

pub(crate) struct Picture {
    key: Key,
    source: Source,
    title: String,
}

#[derive(Clone)]
pub(crate) enum Request {
    Open(Arc<Picture>, Result<Arc<Decoded>, String>),
    Save(Arc<Picture>, Messenger<PictureMsg>),
    Written(Key, Result<PathBuf, String>, Messenger<PictureMsg>),
}

#[derive(Default)]
pub(crate) struct Windows {
    open: Vec<(Key, bool, Messenger<PictureMsg>)>,
    writing: HashSet<Key>,
}

impl ArmadaApp {
    pub(crate) fn open_pin_picture(&self, pic: Arc<PinPicture>, tree: String, title: String, bytes: Arc<Vec<u8>>, cx: &mut Cx<Self>) {
        let key = Key { host: self.host_key(), tree, item: pic.item_id.clone() };
        let picture = Arc::new(Picture { key, source: Source::Pin(pic, bytes.clone(), self.saves_under()), title });
        cx.work(move || pin_pictures::decode(&bytes).map(Arc::new), move |decoded| Msg::Picture(Request::Open(picture, decoded)));
    }

    pub(crate) fn open_activity_picture(&self, file: Arc<Delivery>, decode: impl FnOnce() -> Result<Decoded, String> + Send + 'static, cx: &mut Cx<Self>) {
        let key = Key { host: self.activity.host.clone(), tree: file.tree_id.clone(), item: file.item_id.clone() };
        let picture = Arc::new(Picture { key, title: file.name.clone(), source: Source::Activity(file) });
        cx.work(move || decode().map(Arc::new), move |decoded| Msg::Picture(Request::Open(picture, decoded)));
    }

    fn picture_state(&self, key: &Key, activity: bool) -> State {
        let saved = self.activity.saved.get(&key.host, &key.tree, &key.item).filter(|p| p.is_file()).cloned();
        let busy = if activity { self.activity.saving.is_some() } else { self.pictures.writing.contains(key) };
        State { saved, busy }
    }

    pub(crate) fn update_picture_windows(&mut self) {
        self.pictures.open.retain(|(_, _, to)| to.is_valid());
        for (key, activity, to) in &self.pictures.open {
            to.send(PictureMsg::State(self.picture_state(key, *activity)));
        }
    }

    pub(crate) fn picture_message(&mut self, msg: Request, cx: &mut Cx<Self>) {
        match msg {
            Request::Open(picture, Ok(decoded)) => {
                let key = picture.key.clone();
                let activity = matches!(picture.source, Source::Activity(_));
                let state = self.picture_state(&key, activity);
                let to = PictureWindow::open(decoded, picture, state, cx.messenger().map(Msg::Picture)).messenger();
                self.pictures.open.retain(|(_, _, w)| w.is_valid());
                self.pictures.open.push((key, activity, to));
            }
            Request::Open(_, Err(why)) => self.say(olo_kit::tr!("This picture can’t be shown: {}.", why), true, cx),
            Request::Save(picture, reply) => {
                let key = &picture.key;
                let state = self.picture_state(key, matches!(picture.source, Source::Activity(_)));
                if state.saved.is_some() || state.busy {
                    reply.send(PictureMsg::State(state));
                    return;
                }
                match &picture.source {
                    Source::Activity(file) => {
                        // The selection may have changed since the picture opened.
                        if self.conn.is_none() || key.host != self.host_key() {
                            reply.send(PictureMsg::Failed(olo_kit::tr!("The connection to this host ended.").into()));
                            return;
                        }
                        self.activity_save(vec![file.as_ref().clone()], cx);
                        if let Some(saving) = &mut self.activity.saving {
                            saving.picture = Some(reply);
                        } else {
                            reply.send(PictureMsg::State(state));
                        }
                    }
                    Source::Pin(pic, bytes, label) => {
                        self.pictures.writing.insert(key.clone());
                        self.update_picture_windows();
                        let (key, pic, bytes, label) = (key.clone(), pic.clone(), bytes.clone(), label.clone());
                        cx.work(
                            move || saving::write_checked(&pic.name, pic.size, &pic.sha256, &mut bytes.as_slice(), &saving::save_folder(&label), &AtomicBool::new(false), &mut |_| {}),
                            move |result| Msg::Picture(Request::Written(key, result, reply)),
                        );
                    }
                }
            }
            Request::Written(key, result, reply) => {
                self.pictures.writing.remove(&key);
                match result {
                    Ok(path) => self.activity.saved.put(&key.host, &key.tree, &key.item, path),
                    Err(why) => {
                        reply.send(PictureMsg::Failed(why));
                    }
                }
                self.update_picture_windows();
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct State {
    saved: Option<PathBuf>,
    busy: bool,
}

#[derive(Clone)]
pub(crate) enum PictureMsg {
    Command(&'static str),
    State(State),
    Failed(String),
}

struct PictureWindow {
    image: Child<ImageView>,
    picture: Arc<Picture>,
    parent: Messenger<Request>,
    state: State,
}

fn percent_width() -> f32 {
    f32::from(style::text_width("1600%", style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL))).ceil()
}

fn tip(label: &str, command: &str) -> String {
    let text = olo_kit::words::of_text(label);
    match olo_kit_base::keys::known(command, true).and_then(|k| k.keys) {
        Some((_, key)) => format!("{text} ({key})"),
        None => text.to_string(),
    }
}

impl PictureWindow {
    fn open(decoded: Arc<Decoded>, picture: Arc<Picture>, state: State, parent: Messenger<Request>) -> olo_kit::WindowHandle<Self> {
        let [w, h] = decoded.size;
        let bar = m::CONTROL_HEIGHT + 2.0 * m::WINDOW_INSET;
        let save = button_width("Save", false).max(button_width("Show in Folder", false));
        let least = (2.0 * m::WINDOW_INSET + save + 3.0 * m::SPACING + percent_width() + button_width("Zoom to Fit", false) + button_width("Actual Size", false)).max(320.0);
        let k = (960.0 / w as f32).min((640.0 - bar) / h as f32).min(1.0);
        let (ww, wh) = ((w as f32 * k).max(least), (h as f32 * k).max(200.0) + bar);
        let opts = WindowOptions::new(picture.title.clone(), ww.round(), wh.round()).min_size(least, 200.0 + bar).child();
        olo_kit::open_window(opts, move |cx| {
            let image = image_view(cx, true);
            image.update(cx, |v, cx| {
                v.set_name(picture.title.clone());
                v.set_picture(decoded, [w as f32, h as f32], cx);
            });
            cx.subscribe(&image, |_: &mut Self, _: &image_view::ZoomChanged, cx| cx.invalidate());
            Self { image, picture, state, parent }
        })
    }

    fn file_item(&self, menu: Menu) -> Menu {
        if self.state.saved.is_some() { menu.item("Show in Folder", "show-in-folder") } else { menu.item("Save", "save").key("s").enabled(!self.state.busy) }
    }

    fn check_file(&mut self, cx: &mut Cx<Self>) {
        if self.state.saved.as_ref().is_some_and(|p| !p.is_file()) {
            self.state.saved = None;
            cx.invalidate();
        }
    }
}

impl View for PictureWindow {
    type Message = PictureMsg;

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active {
            self.check_file(cx);
        }
    }

    fn message(&mut self, msg: PictureMsg, cx: &mut Cx<Self>) {
        match msg {
            PictureMsg::Command(command) => {
                self.command(command, cx);
            }
            PictureMsg::State(state) if self.state != state => {
                self.state = state;
                cx.invalidate();
            }
            PictureMsg::State(_) => {}
            PictureMsg::Failed(why) => {
                self.state.busy = false;
                let message = format!("{}\n\n{why}", olo_kit::tr!("The picture couldn’t be saved."));
                olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &message, &["OK"], |_, _| {});
                cx.invalidate();
            }
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        if matches!(command, "save" | "show-in-folder") {
            self.check_file(cx);
        }
        match command {
            "save" if !self.state.busy && self.state.saved.is_none() => {
                self.state.busy = self.parent.send(Request::Save(self.picture.clone(), cx.messenger()));
                if !self.state.busy {
                    cx.send(PictureMsg::Failed(olo_kit::tr!("The connection to this host ended.").into()));
                }
                cx.invalidate();
            }
            "show-in-folder" => {
                let Some(path) = &self.state.saved else { return false };
                if let Err(why) = saving::show_in_folder(path) {
                    olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &why, &["OK"], |_, _| {});
                }
            }
            _ => return self.image.update(cx, |v, cx| v.zoom_command(command, cx)),
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        menu::offer(self, cx, |v, cx| vec![v.file_item(Menu::new("File")), v.image.read(cx).zoom_menu()]);
        let save = match &self.state.saved {
            Some(path) => {
                let path = path.display().to_string();
                Button::new("Show in Folder").tip(path.clone()).agent_value(path).on_click(cx.msg(PictureMsg::Command("show-in-folder")))
            }
            None => Button::new("Save").tip(tip("Save", "save")).enabled(!self.state.busy).on_click(cx.msg(PictureMsg::Command("save"))),
        };
        let view = self.image.read(cx);
        let percent = if view.fitted() { String::new() } else { view.percent() };
        let buttons = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .flex_shrink_0()
            .child(save)
            .child(div().flex_1().min_w(px(percent_width())).child(StringView::new(percent).small(true).beside(style::PLAIN_SIZE).dim(true).cut(true).right(true)))
            .child(Button::new("Zoom to Fit").pushed(view.fitted()).tip(tip("Zoom to Fit", "zoom-fit")).on_click(cx.msg(PictureMsg::Command("zoom-fit"))))
            .child(Button::new("Actual Size").pushed(view.actual_size()).tip(tip("Actual Size", "zoom-100")).on_click(cx.msg(PictureMsg::Command("zoom-100"))));
        let image = div().flex_1().min_h_0().w_full().child(&self.image).on_mouse_down(
            MouseButton::Right,
            cx.listener(|v: &mut Self, e: &MouseDownEvent, cx| {
                v.check_file(cx);
                let mut menu = v.file_item(v.image.read(cx).zoom_menu().separator());
                menu::resolve(std::slice::from_mut(&mut menu), true);
                menu::context_menu(cx, menu, e.position, menu::on_command);
            }),
        );
        div().size_full().flex().flex_col().child(image).child(buttons).into_element()
    }
}

#[cfg(test)]
#[test]
fn saving_a_pin_picture_twice_returns_one_file_and_a_failed_write_allows_a_retry() {
    use crate::projects::test_host::{WAIT, ask};
    use sha2::Digest as _;
    use std::{fs, sync::mpsc};

    let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("picture_window::saving_a_pin_picture_twice_returns_one_file_and_a_failed_write_allows_a_retry") else { return };
    let _lint = olo_kit::lint::Lint::new();
    let mut png = Vec::new();
    image::RgbaImage::new(2, 2).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    let pic = PinPicture {
        key: "plot".into(),
        item_id: "p1".into(),
        name: "plot.png".into(),
        size: png.len() as u64,
        sha256: sha2::Sha256::digest(&png).iter().map(|b| format!("{b:02x}")).collect(),
        width: 2,
        height: 2,
    };
    let key = Key { host: "h".into(), tree: "t".into(), item: pic.item_id.clone() };
    let picture = Arc::new(Picture { key: key.clone(), source: Source::Pin(Arc::new(pic), Arc::new(png.clone()), "Studio".into()), title: "A caption".into() });
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let parent = app.messenger().map(Msg::Picture);
    let decoded = Arc::new(pin_pictures::decode(&png).unwrap());
    let window = PictureWindow::open(decoded, picture.clone(), State { saved: None, busy: false }, parent.clone());
    // Watch the parent’s replies and deliver them to the picture window.
    let (tx, rx) = mpsc::channel();
    let to = window.messenger();
    let reply = Messenger::new(to.looper().clone(), move |_, msg: PictureMsg| {
        to.send(msg.clone());
        let _ = tx.send(msg);
    });
    let observer = reply.clone();
    ask(&app, move |v, _| v.pictures.open.push((key, false, observer)));
    let save = |by_button| {
        if by_button {
            assert!(ask(&window, |v, cx| v.command("save", cx)));
        } else {
            assert!(parent.send(Request::Save(picture.clone(), reply.clone())));
        }
        loop {
            match rx.recv_timeout(WAIT).unwrap() {
                PictureMsg::State(state) if state.busy => continue,
                PictureMsg::State(state) => return Ok(state.saved.unwrap()),
                PictureMsg::Failed(why) => return Err(why),
                PictureMsg::Command(_) => unreachable!(),
            }
        }
    };
    let folder = home.join("Downloads/Olo Agent Armada/Studio");
    fs::create_dir_all(&folder).unwrap();
    let original = folder.join("plot.png");
    fs::write(&original, b"mine").unwrap();
    let saved = save(true).unwrap();
    assert_eq!(saved, folder.join("plot 2.png"));
    assert_eq!(save(false).unwrap(), saved);
    assert_eq!(fs::read(&saved).unwrap(), png);
    assert_eq!(fs::read(&original).unwrap(), b"mine");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);

    fs::remove_file(saved).unwrap();
    fs::remove_file(original).unwrap();
    fs::remove_dir(&folder).unwrap();
    fs::write(&folder, b"blocked").unwrap();
    assert!(!save(false).unwrap_err().is_empty());
    let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::tr!("Save")) && n.enabled));
    window.close();
    app.close();
}

#[cfg(test)]
#[test]
fn activity_answers_save_when_a_newer_host_sent_an_unknown_kind() {
    use crate::{projects::test_host::WAIT, transport::test_rpc};
    use olo_armada_proto::files::DeliveryKind;

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("picture-kind");
    let conn = test_rpc::local_conn(&dir, test_rpc::MockRpcController::new());
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), move |cx| {
        let mut app = ArmadaApp::with_config(None, Default::default(), cx);
        app.conn = Some(conn);
        app
    });
    let file: Delivery = serde_json::from_value(serde_json::json!({
        "kind":"future", "tree_id":"t", "item_id":"i", "from_handle":"docs",
        "at_ms":0, "name":"plot.png", "size":1, "sha256":""
    })).unwrap();
    assert_eq!(file.kind, DeliveryKind::Other);
    let (tx, rx) = std::sync::mpsc::channel();
    let reply = Messenger::new(app.looper().clone(), move |_, msg| { let _ = tx.send(msg); });
    app.update(move |v, cx| {
        let key = Key { host: v.host_key(), tree: file.tree_id.clone(), item: file.item_id.clone() };
        let picture = Picture { key, title: file.name.clone(), source: Source::Activity(Arc::new(file)) };
        v.picture_message(Request::Save(Arc::new(picture), reply), cx);
    });
    assert!(matches!(rx.recv_timeout(WAIT), Ok(PictureMsg::State(State { busy: false, saved: None }))));
    app.close();
}
