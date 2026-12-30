//! A picture opened from Agent Pins or Activity. The parent owns the
//! saved paths and serializes requests for the same file across windows.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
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
    activity_tab::{SavedKey as Key, SavedProbe, SavedReceipt},
    pin_pictures::{self, Decoded},
    saving,
};

pub(crate) fn picture_is_file(path: &Path) -> bool {
    let exists = path.is_file();
    #[cfg(test)]
    saved_io_test::reach(path);
    exists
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
    SaveChecked(Arc<Picture>, Option<u64>, SavedProbe, bool, Messenger<PictureMsg>),
    Observed(SavedProbe, bool),
    Written(Key, Result<SavedReceipt, String>, Messenger<PictureMsg>),
}

#[derive(Default)]
pub(crate) struct Windows {
    open: Vec<(Key, bool, Messenger<PictureMsg>)>,
    checking_pins: HashSet<Key>,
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
        let saved = self.activity.saved.get(&key.host, &key.tree, &key.item).cloned();
        let source_busy = if activity { self.activity_save_busy_on(&key.host) } else { self.checking_activity_picture(key) || self.pictures.writing.contains(key) };
        let busy = self.pictures.checking_pins.contains(key) || source_busy;
        State { saved, busy, revision: self.activity.saved.revision(key), missing: self.activity.saved.missing(key) }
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
                let activity = matches!(picture.source, Source::Activity(_));
                let state = self.picture_state(key, activity);
                if state.busy {
                    reply.send(PictureMsg::State(state));
                } else if let Some(path) = state.saved {
                    let reserved = if activity {
                        if key.host != self.host_key() {
                            self.picture_save_failed(&key.host, reply, olo_kit::tr!("The connection to this host ended.").into(), cx);
                            return;
                        }
                        let Some(id) = self.reserve_activity_save(Some(key.clone()), cx) else {
                            self.picture_save_failed(&key.host, reply, olo_kit::tr!("The connection to this host ended.").into(), cx);
                            return;
                        };
                        Some(id)
                    } else {
                        self.pictures.checking_pins.insert(key.clone());
                        self.update_picture_windows();
                        None
                    };
                    let probe = SavedProbe::new(key.clone(), path, state.revision);
                    cx.work(
                        move || {
                            let exists = probe.check();
                            (probe, exists)
                        },
                        move |(probe, exists)| Msg::Picture(Request::SaveChecked(picture, reserved, probe, exists, reply)),
                    );
                } else {
                    self.start_picture_save(picture, reply, state, cx);
                }
            }
            Request::SaveChecked(picture, reserved, probe, exists, reply) => {
                let activity = matches!(picture.source, Source::Activity(_));
                if let Some(id) = reserved {
                    if !self.take_activity_save_check(id, cx) {
                        // A host change cancels the reservation even if another connection is live now.
                        self.picture_save_failed(&picture.key.host, reply, olo_kit::tr!("The connection to this host ended.").into(), cx);
                        return;
                    }
                } else if !self.pictures.checking_pins.remove(&picture.key) {
                    return;
                }
                let state = self.picture_state(&picture.key, activity);
                if state.revision != probe.revision {
                    self.picture_message(Request::Save(picture, reply), cx);
                } else {
                    if self.activity.saved.observe(probe, exists, true) {
                        cx.invalidate();
                    }
                    let state = self.picture_state(&picture.key, activity);
                    if state.missing {
                        self.start_picture_save(picture, reply, state, cx);
                    } else {
                        self.update_picture_windows();
                        reply.send(PictureMsg::AlreadySaved(state));
                    }
                }
            }
            Request::Observed(probe, exists) => {
                if self.activity.saved.observe(probe, exists, true) {
                    cx.invalidate();
                }
                self.update_picture_windows();
            }
            Request::Written(key, result, reply) => {
                self.pictures.writing.remove(&key);
                match result {
                    Ok(receipt) => self.activity.saved.recorded(receipt),
                    Err(why) => self.picture_save_failed(&key.host, reply, why, cx),
                }
                self.update_picture_windows();
            }
        }
    }

    pub(crate) fn picture_save_failed(&mut self, host: &str, reply: Messenger<PictureMsg>, why: String, cx: &mut Cx<Self>) {
        // Closing the picture leaves the save running. Tell the same host's
        // main window if the picture can no longer show the error.
        if !reply.send(PictureMsg::Failed(why.clone())) && !self.leaving_host() && host == self.host_key() {
            self.say(why, true, cx);
        }
    }

    fn start_picture_save(&mut self, picture: Arc<Picture>, reply: Messenger<PictureMsg>, state: State, cx: &mut Cx<Self>) {
        if state.busy {
            self.update_picture_windows();
            reply.send(PictureMsg::State(state));
            return;
        }
        let key = &picture.key;
        match &picture.source {
            Source::Activity(file) => {
                // The selection may have changed since the picture opened.
                if self.conn.is_none() || self.leaving_host() || key.host != self.host_key() {
                    self.update_picture_windows();
                    self.picture_save_failed(&key.host, reply, olo_kit::tr!("The connection to this host ended.").into(), cx);
                    return;
                }
                self.activity_save(vec![file.as_ref().clone()], cx);
                if let Some(saving) = self.activity.saving.iter_mut().find(|saving| saving.host == key.host) {
                    saving.picture = Some(reply);
                } else {
                    self.update_picture_windows();
                    reply.send(PictureMsg::State(state));
                }
            }
            Source::Pin(pic, bytes, label) => {
                self.pictures.writing.insert(key.clone());
                self.update_picture_windows();
                let (key, saved_key, pic, bytes, label) = (key.clone(), key.clone(), pic.clone(), bytes.clone(), label.clone());
                let writer = self.activity.saved.writer();
                cx.work(
                    move || {
                        let path = saving::write_checked(&pic.name, pic.size, &pic.sha256, &mut bytes.as_slice(), &saving::save_folder(&label), &AtomicBool::new(false), &mut |_| {})?;
                        Ok(writer.record(saved_key, path))
                    },
                    move |result| Msg::Picture(Request::Written(key, result, reply)),
                );
            }
        }
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct State {
    saved: Option<PathBuf>,
    busy: bool,
    revision: u64,
    missing: bool,
}

#[derive(Clone)]
pub(crate) enum PictureMsg {
    Command(&'static str),
    State(State),
    AlreadySaved(State),
    Checked(u64, bool),
    ShownInFolder(Result<(), String>),
    Failed(String),
}

struct PictureWindow {
    image: Child<ImageView>,
    picture: Arc<Picture>,
    parent: Messenger<Request>,
    state: State,
    present: bool,
    check_id: u64,
    checking: Option<FileCheck>,
    file_menu: Option<olo_kit::LocalWindow<menu::MenuPopup>>,
}

struct FileCheck {
    show: bool,
    again: bool,
    probe: SavedProbe,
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
            let present = state.saved.is_some() && !state.missing;
            let mut window = Self { image, picture, state, parent, present, check_id: 0, checking: None, file_menu: None };
            window.check_file(false, cx);
            window
        })
    }

    fn file_item(&self, menu: Menu) -> Menu {
        if self.saved_path().is_some() { menu.item("Show in Folder", "show-in-folder") } else { menu.item("Save", "save").key("s").enabled(!self.state.busy) }
    }

    fn saved_path(&self) -> Option<&Path> {
        self.state.saved.as_deref().filter(|_| self.present)
    }

    fn check_file(&mut self, show: bool, cx: &mut Cx<Self>) {
        if let Some(pending) = &mut self.checking {
            pending.show |= show;
            pending.again = true;
        } else if let Some(path) = self.state.saved.clone() {
            self.check_id += 1;
            let probe = SavedProbe::new(self.picture.key.clone(), path, self.state.revision);
            self.checking = Some(FileCheck { show, again: false, probe: probe.clone() });
            let id = self.check_id;
            cx.work(move || probe.check(), move |exists| PictureMsg::Checked(id, exists));
        }
    }

    fn set_present(&mut self, exists: bool) {
        self.check_id += 1;
        self.checking = None;
        self.present = exists;
    }

    fn set_state(&mut self, state: State, confirmed: bool, cx: &mut Cx<Self>) {
        let present = state.saved.is_some() && !state.missing;
        if state.revision < self.state.revision || (self.state == state && !confirmed && self.present == present) {
            return;
        }
        if confirmed || self.state.saved != state.saved || self.state.revision != state.revision {
            self.set_present(present);
        } else if self.checking.is_none() {
            self.present = present;
        }
        self.state = state;
        cx.invalidate();
    }
}

impl View for PictureWindow {
    type Message = PictureMsg;

    fn window_activated(&mut self, active: bool, cx: &mut Cx<Self>) {
        if active {
            self.check_file(false, cx);
        }
    }

    fn message(&mut self, msg: PictureMsg, cx: &mut Cx<Self>) {
        let showed_folder = self.saved_path().is_some();
        match msg {
            PictureMsg::Command(command) => {
                self.command(command, cx);
            }
            PictureMsg::State(state) => self.set_state(state, false, cx),
            PictureMsg::AlreadySaved(state) => self.set_state(state, true, cx),
            PictureMsg::Checked(id, exists) if id == self.check_id => {
                let Some(check) = self.checking.take() else { return };
                if check.again {
                    self.check_file(check.show, cx);
                    return;
                }
                if self.present != exists {
                    self.present = exists;
                    cx.invalidate();
                }
                self.parent.send(Request::Observed(check.probe, exists));
                if check.show
                    && let Some(path) = self.saved_path().map(Path::to_owned)
                {
                    cx.work(move || saving::show_in_folder(&path), PictureMsg::ShownInFolder);
                }
            }
            PictureMsg::ShownInFolder(Err(why)) => {
                olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &why, &["OK"], |_, _| {});
            }
            PictureMsg::Checked(..) | PictureMsg::ShownInFolder(..) => {}
            PictureMsg::Failed(why) => {
                self.state.busy = false;
                let message = format!("{}\n\n{why}", olo_kit::tr!("The picture couldn’t be saved."));
                olo_kit::widgets::open_alert(cx, "Olo Agent Armada", "warning", &message, &["OK"], |_, _| {});
                cx.invalidate();
            }
        }
        // The picture menu keeps the file action it opened with. Another
        // menu may have taken its place while the file check was running.
        if showed_folder != self.saved_path().is_some()
            && let Some(popup) = self.file_menu.take()
        {
            popup.update(cx, |menu, cx| menu.close(cx));
        }
    }

    fn command(&mut self, command: &str, cx: &mut Cx<Self>) -> bool {
        match command {
            "save" if !self.state.busy => {
                self.state.busy = self.parent.send(Request::Save(self.picture.clone(), cx.messenger()));
                if !self.state.busy {
                    cx.send(PictureMsg::Failed(olo_kit::tr!("The connection to this host ended.").into()));
                }
                cx.invalidate();
            }
            "show-in-folder" => {
                if self.saved_path().is_none() {
                    return false;
                }
                self.check_file(true, cx);
            }
            _ => return self.image.update(cx, |v, cx| v.zoom_command(command, cx)),
        }
        true
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        menu::offer(self, cx, |v, cx| vec![v.file_item(Menu::new("File")), v.image.read(cx).zoom_menu()]);
        let save = match self.saved_path() {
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
                v.check_file(false, cx);
                let mut menu = v.file_item(v.image.read(cx).zoom_menu().separator());
                menu::resolve(std::slice::from_mut(&mut menu), true);
                v.file_menu = menu::context_menu(cx, menu, e.position, menu::on_command);
            }),
        );
        div().size_full().flex().flex_col().child(image).child(buttons).into_element()
    }
}

#[cfg(test)]
pub(crate) mod saved_io_test {
    use super::{Path, PathBuf};
    use crate::projects::test_host::WAIT;
    use std::{
        collections::HashMap,
        sync::{Mutex, mpsc},
        thread::{self, ThreadId},
    };

    struct Gate {
        entered: mpsc::Sender<ThreadId>,
        release: mpsc::Receiver<()>,
    }

    static GATES: std::sync::LazyLock<Mutex<HashMap<PathBuf, Gate>>> = std::sync::LazyLock::new(Mutex::default);
    static WATCHES: std::sync::LazyLock<Mutex<HashMap<PathBuf, mpsc::Sender<ThreadId>>>> = std::sync::LazyLock::new(Mutex::default);

    pub(crate) fn watch(path: PathBuf) -> mpsc::Receiver<ThreadId> {
        let (sent, received) = mpsc::channel();
        assert!(WATCHES.lock().unwrap().insert(path, sent).is_none());
        received
    }

    pub(crate) fn unwatch(path: &Path) {
        WATCHES.lock().unwrap().remove(path);
    }

    pub(crate) fn hold(path: PathBuf) -> (mpsc::Receiver<ThreadId>, mpsc::Sender<()>) {
        let (entered, probe) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        assert!(GATES.lock().unwrap().insert(path, Gate { entered, release }).is_none());
        (probe, resume)
    }

    pub(crate) fn unhold(path: &Path) {
        GATES.lock().unwrap().remove(path);
    }

    pub(crate) fn reach(path: &Path) {
        if let Some(sent) = WATCHES.lock().unwrap().get(path) {
            let _ = sent.send(thread::current().id());
        }
        let gate = GATES.lock().unwrap().remove(path);
        if let Some(Gate { entered, release }) = gate {
            let _ = entered.send(thread::current().id());
            assert_ne!(release.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Timeout), "saved picture I/O test did not release its gate");
        }
    }
}

#[cfg(test)]
fn pin_fixture(item: &str) -> (Arc<Picture>, Arc<Decoded>) {
    use sha2::Digest as _;

    let mut png = Vec::new();
    image::RgbaImage::new(2, 2).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
    let decoded = Arc::new(pin_pictures::decode(&png).unwrap());
    let pic = PinPicture {
        key: "plot".into(),
        item_id: item.into(),
        name: format!("{item}.png"),
        size: png.len() as u64,
        sha256: sha2::Sha256::digest(&png).iter().map(|b| format!("{b:02x}")).collect(),
        width: 2,
        height: 2,
    };
    let key = Key { host: "h".into(), tree: "t".into(), item: pic.item_id.clone() };
    (Arc::new(Picture { key, source: Source::Pin(Arc::new(pic), Arc::new(png), "Studio".into()), title: "A caption".into() }), decoded)
}

#[cfg(test)]
#[test]
fn activating_a_saved_picture_checks_the_file_off_the_picture_looper() {
    use crate::projects::test_host::{WAIT, ask};

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("picture-activate");
    let path = dir.join("saved.png");
    std::fs::write(&path, b"saved").unwrap();
    let (picture, decoded) = pin_fixture("activation");
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let window = PictureWindow::open(decoded, picture, State::default(), app.messenger().map(Msg::Picture));
    let state = State { saved: Some(path.clone()), revision: 1, ..State::default() };
    let looper = ask(&window, move |v, cx| {
        v.message(PictureMsg::State(state), cx);
        std::thread::current().id()
    });

    let (probe, release) = saved_io_test::hold(path);
    window.update(|v, cx| v.window_activated(true, cx));
    let checked_on = probe.recv_timeout(WAIT).unwrap();
    release.send(()).unwrap();
    assert_ne!(checked_on, looper, "activation checked the saved path on the picture looper");
    window.close();
    app.close();
}

#[cfg(test)]
#[test]
fn a_removed_picture_retires_only_its_stale_show_in_folder_menu() {
    use crate::projects::test_host::{WAIT, ask, comes_to_show};

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("picture-menu");
    let path = dir.join("saved.png");
    std::fs::write(&path, b"saved").unwrap();
    let (picture, decoded) = pin_fixture("picture-menu");
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let (sent, observed) = std::sync::mpsc::channel();
    let parent = Messenger::new(app.looper().clone(), move |_, request| {
        if let Request::Observed(_, exists) = request {
            let _ = sent.send(exists);
        }
    });
    let window = PictureWindow::open(decoded, picture, State::default(), parent);
    let state = State { saved: Some(path.clone()), revision: 1, ..State::default() };
    ask(&window, move |v, cx| v.message(PictureMsg::State(state), cx));
    let at = olo_kit::point(px(48.), px(48.));
    let menu = || ask(&window, |_, cx| menu::shown(cx));
    let open = || {
        let (entered, release) = saved_io_test::hold(path.clone());
        ask(&window, move |_, cx| cx.headless_move(at, None, Default::default())).recv_timeout(WAIT).unwrap();
        for down in [true, false] {
            ask(&window, move |_, cx| cx.headless_button(at, MouseButton::Right, down)).recv_timeout(WAIT).unwrap();
        }
        entered.recv_timeout(WAIT).unwrap();
        release
    };
    std::fs::remove_file(&path).unwrap();
    let release = open();
    assert!(menu().unwrap().find_action("show-in-folder").is_some_and(|a| a.enabled));
    release.send(()).unwrap();
    assert!(!observed.recv_timeout(WAIT).unwrap());
    assert!(comes_to_show(&window, olo_kit::words::tr("Save")));
    assert!(menu().is_none(), "Show in Folder stayed open after the saved file disappeared");

    let release = open();
    release.send(()).unwrap();
    assert!(!observed.recv_timeout(WAIT).unwrap());
    assert!(menu().unwrap().find_action("save").is_some_and(|a| a.enabled), "an unchanged check closed Save");
    ask(&window, |_, cx| menu::put_away(cx));

    std::fs::write(&path, b"restored").unwrap();
    let release = open();
    ask(&window, move |v, cx| {
        menu::put_away(cx);
        let zoom = v.image.read(cx).zoom_menu();
        menu::context_menu(cx, zoom, at, menu::on_command).expect("a newer menu opens");
    });
    release.send(()).unwrap();
    assert!(observed.recv_timeout(WAIT).unwrap());
    assert!(comes_to_show(&window, olo_kit::words::tr("Show in Folder")));
    let newer = menu().expect("the old check dismissed the newer menu");
    assert!(newer.find_action("zoom-fit").is_some() && newer.find_action("save").is_none());
    ask(&window, |_, cx| menu::put_away(cx));
    window.close();
    app.close();
}

#[cfg(test)]
#[test]
fn a_held_picture_check_cannot_replace_a_new_save_or_keep_a_closed_window() {
    use crate::projects::test_host::{WAIT, ask};
    use std::{fs, sync::mpsc};

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("picture-replaced");
    let path = dir.join("saved.png");
    let (picture, decoded) = pin_fixture("replaced");
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let window = PictureWindow::open(decoded, picture, State::default(), app.messenger().map(Msg::Picture));
    let state = |revision| State { saved: Some(path.clone()), revision, ..State::default() };
    let old = state(1);
    ask(&window, move |v, cx| v.message(PictureMsg::State(old), cx));

    let (probe, release) = saved_io_test::hold(path.clone());
    let stale = ask(&window, |v, cx| {
        v.window_activated(true, cx);
        v.check_id
    });
    probe.recv_timeout(WAIT).unwrap();
    fs::write(&path, b"replacement").unwrap();
    let current = state(2);
    let shown = ask(&window, move |v, cx| {
        v.message(PictureMsg::State(current), cx);
        v.message(PictureMsg::Checked(stale, false), cx);
        v.saved_path().map(Path::to_owned)
    });
    release.send(()).unwrap();
    assert_eq!(shown.as_ref(), Some(&path));

    fs::remove_file(&path).unwrap();
    let (probe, release) = saved_io_test::hold(path.clone());
    window.update(|v, cx| v.window_activated(true, cx));
    probe.recv_timeout(WAIT).unwrap();
    fs::write(&path, b"restored").unwrap();
    ask(&window, |v, cx| v.window_activated(true, cx));
    let (last_probe, last_release) = saved_io_test::hold(path.clone());
    release.send(()).unwrap();
    last_probe.recv_timeout(WAIT).unwrap();
    assert_eq!(ask(&window, |v, _| v.saved_path().map(Path::to_owned)), Some(path));
    let (closed, closing) = mpsc::channel();
    window.update(move |_, cx| {
        closed.send(cx.close_window_seen()).unwrap();
    });
    assert_ne!(closing.recv_timeout(WAIT).unwrap().recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Timeout));
    last_release.send(()).unwrap();
    app.close();
}

#[cfg(test)]
#[test]
fn saving_pictures_records_both_paths_off_the_armada_looper() {
    use crate::projects::test_host::{WAIT, ask};
    use std::sync::mpsc;

    let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("picture_window::saving_pictures_records_both_paths_off_the_armada_looper") else { return };
    let _lint = olo_kit::lint::Lint::new();
    let path = crate::activity_tab::Saved::file_in(&olo_kit::state_dir());
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let parent = app.messenger().map(Msg::Picture);
    let looper = ask(&app, |_, _| std::thread::current().id());
    let (first, _) = pin_fixture("first");
    let (second, _) = pin_fixture("second");
    let (report, replies) = mpsc::channel();
    let watcher = Messenger::new(app.looper().clone(), move |_, msg: PictureMsg| {
        if let PictureMsg::State(State { saved: Some(path), busy: false, .. }) = msg {
            let _ = report.send(path);
        }
    });
    let observer = watcher.clone();
    let keys = [first.key.clone(), second.key.clone()];
    ask(&app, move |app, _| app.pictures.open.extend(keys.into_iter().map(|key| (key, false, observer.clone()))));

    let (probe, release) = saved_io_test::hold(path.clone());
    assert!(parent.send(Request::Save(first, watcher.clone())));
    let written_on = probe.recv_timeout(WAIT).unwrap();
    if written_on != looper {
        assert_eq!(ask(&app, |_, _| std::thread::current().id()), looper);
        let (second_probe, second_release) = saved_io_test::hold(home.join("Downloads/Olo Agent Armada/Studio/second.png"));
        assert!(parent.send(Request::Save(second, watcher)));
        assert_ne!(second_probe.recv_timeout(WAIT).unwrap(), looper);
        second_release.send(()).unwrap();
    }
    release.send(()).unwrap();
    assert_ne!(written_on, looper, "saving a picture wrote the index on Armada's looper");

    let mut files = HashSet::new();
    while files.len() < 2 {
        files.insert(replies.recv_timeout(WAIT).unwrap());
    }
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let paths: HashSet<_> = ["first", "second"].into_iter().map(|item| PathBuf::from(saved["hosts"]["h"]["t"][item].as_str().unwrap())).collect();
    assert_eq!(paths, files);
    app.close();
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
    let window = PictureWindow::open(decoded, picture.clone(), State::default(), parent.clone());
    // Watch the parent’s replies and deliver them to the picture window.
    let (tx, rx) = mpsc::channel();
    let to = window.messenger();
    let reply = Messenger::new(to.looper().clone(), move |_, msg: PictureMsg| {
        to.send(msg.clone());
        let _ = tx.send(msg);
    });
    let observer = reply.clone();
    ask(&app, move |v, _| v.pictures.open.push((key, false, observer)));
    let save = |by_button, already_saved| {
        if by_button {
            assert!(ask(&window, |v, cx| v.command("save", cx)));
        } else {
            assert!(parent.send(Request::Save(picture.clone(), reply.clone())));
        }
        loop {
            match rx.recv_timeout(WAIT).unwrap() {
                PictureMsg::State(state) if !already_saved && !state.busy => return Ok(state.saved.unwrap()),
                PictureMsg::AlreadySaved(state) if already_saved => return Ok(state.saved.unwrap()),
                PictureMsg::Failed(why) => return Err(why),
                _ => continue,
            }
        }
    };
    let folder = home.join("Downloads/Olo Agent Armada/Studio");
    fs::create_dir_all(&folder).unwrap();
    let original = folder.join("plot.png");
    fs::write(&original, b"mine").unwrap();
    let saved = save(true, false).unwrap();
    assert_eq!(saved, folder.join("plot 2.png"));
    assert_eq!(save(false, true).unwrap(), saved);
    assert_eq!(fs::read(&saved).unwrap(), png);
    assert_eq!(fs::read(&original).unwrap(), b"mine");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);

    fs::remove_file(saved).unwrap();
    fs::remove_file(original).unwrap();
    fs::remove_dir(&folder).unwrap();
    fs::write(&folder, b"blocked").unwrap();
    assert!(!save(false, false).unwrap_err().is_empty());
    let nodes = olo_kit::lint::drawn(&window, |cx| olo_kit::agent::tree(cx).nodes);
    assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(olo_kit::tr!("Save")) && n.enabled));
    window.close();
    app.close();
}

#[cfg(test)]
#[test]
fn a_picture_that_closed_before_save_failed_reports_the_error_in_armada() {
    use crate::{
        activity_tab::tests::file_control_conn,
        projects::test_host::{WAIT, ask},
    };
    use std::{fs, sync::mpsc};

    let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("picture_window::a_picture_that_closed_before_save_failed_reports_the_error_in_armada") else { return };
    let _lint = olo_kit::lint::Lint::new();
    fs::create_dir_all(home.join("Downloads")).unwrap();
    fs::write(home.join("Downloads/Olo Agent Armada"), b"blocked").unwrap();
    let conn = file_control_conn(home.join("absent.sock"));
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), move |cx| {
        let mut app = ArmadaApp::with_config(None, Default::default(), cx);
        app.conn = Some(conn);
        app
    });

    let mut results = Vec::new();
    for activity in [false, true] {
        let (mut picture, decoded) = pin_fixture("plot");
        let source = Arc::get_mut(&mut picture).unwrap();
        source.key.host.clear();
        if activity {
            let file = serde_json::from_value(serde_json::json!({
                "kind": "file", "tree_id": "t", "item_id": "plot", "from_handle": "docs",
                "at_ms": 0, "name": "plot.png", "size": 1, "sha256": ""
            }))
            .unwrap();
            source.source = Source::Activity(Arc::new(file));
        }
        let key = source.key.clone();
        let window = PictureWindow::open(decoded, picture, State::default(), app.messenger().map(Msg::Picture));
        let (entered, release) = saved_io_test::hold(home.join("config/user-dirs.dirs"));
        assert!(ask(&window, |v, cx| v.command("save", cx)));
        entered.recv_timeout(WAIT).unwrap();
        let (ended, closed) = mpsc::channel();
        window.looper().on_end(move || {
            let _ = ended.send(());
        });
        window.close();
        closed.recv_timeout(WAIT).unwrap();

        let (sent, finished) = mpsc::channel();
        let watcher = Messenger::new(app.looper().clone(), move |_, msg| {
            if matches!(msg, PictureMsg::State(State { busy: false, .. })) {
                let _ = sent.send(());
            }
        });
        ask(&app, move |app, _| app.pictures.open.push((key, activity, watcher)));
        release.send(()).unwrap();
        finished.recv_timeout(WAIT).unwrap();
        results.push(ask(&app, |app, _| app.toast.take().is_some_and(|(why, failed)| failed && !why.is_empty())));
    }
    app.close();
    assert_eq!(results, [true, true], "errors from Pin and Activity pictures");
}

#[cfg(test)]
#[test]
fn checking_an_activity_picture_reserves_its_save_until_the_file_is_written() {
    use crate::{
        activity_tab::ActivityMsg,
        projects::test_host::{WAIT, ask},
        transport::ArmadaConn,
    };
    use olo_armada_proto::files::{FILES_HEADER, FileAsk, FileHeader};
    use sha2::Digest as _;
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        os::unix::net::UnixListener,
        sync::mpsc,
    };

    let Some(home) = crate::pins::pin_files::tests::in_a_home_of_its_own("picture_window::checking_an_activity_picture_reserves_its_save_until_the_file_is_written") else { return };
    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("activity-picture-check");
    let socket = dir.join("files.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let user = olo_armada_proto::UserIdentity { handle: "person".into(), email: String::new(), display_name: "Person".into(), auth_level: olo_armada_proto::AuthLevel::LocalPeer { uid: 0 } };
    let conn = Arc::new(ArmadaConn::LocalUnix { sock_path: socket, user, next_id: Default::default(), wait: WAIT });
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), move |cx| {
        let mut app = ArmadaApp::with_config(None, Default::default(), cx);
        app.conn = Some(conn);
        app.active_tree = Some("t".into());
        app.activity.tree_id = Some("t".into());
        app
    });
    let contents = b"saved picture";
    let digest: String = sha2::Sha256::digest(contents).iter().map(|byte| format!("{byte:02x}")).collect();
    let picture = |item| {
        let file: Delivery = serde_json::from_value(serde_json::json!({
            "kind": "file", "tree_id": "t", "item_id": item, "from_handle": "docs",
            "at_ms": 0, "name": format!("{item}.png"), "size": contents.len(), "sha256": digest
        }))
        .unwrap();
        let key = Key { host: String::new(), tree: file.tree_id.clone(), item: file.item_id.clone() };
        Arc::new(Picture { key, title: file.name.clone(), source: Source::Activity(Arc::new(file)) })
    };
    let (first, second) = (picture("first"), picture("second"));
    let Source::Activity(file) = &second.source else { unreachable!() };
    let row = serde_json::from_value(serde_json::json!({
        "kind": "file", "seq": 1, "seqs": [1], "at_ms": 0, "since_ms": 0,
        "line": "docs sent second.png", "target": {"to": "file", "item_id": "second"}, "file": file.as_ref()
    }))
    .unwrap();
    let missing = home.join("missing.png");
    let writer = ask(&app, |app, _| app.activity.saved.writer());
    let recorded = writer.record(first.key.clone(), missing.clone());
    let save_menu = |app: &ArmadaApp| {
        app.activity_item_menu(Menu::new("Item"), crate::activity_tab::ItemPlace::Bar)
            .entries("olo.armada")
            .entries
            .into_iter()
            .filter(|row| matches!(row.command.as_str(), "activity.save" | "activity.save_all"))
            .map(|row| row.enabled)
            .collect::<Vec<_>>()
    };
    ask(&app, move |app, _| {
        app.activity.items.push(row);
        app.activity.selected.insert(1);
        app.activity.saved.recorded(recorded);
    });
    assert_eq!(ask(&app, move |app, _| save_menu(app)), [true, true]);

    let (requested, request) = mpsc::channel();
    let host = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            stream.set_write_timeout(Some(WAIT)).unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let Some(header) = line.strip_prefix(FILES_HEADER) else { continue };
            let header: FileHeader = serde_json::from_str(header.trim_start()).unwrap();
            requested.send(header.ask).unwrap();
            writeln!(stream, "{}", serde_json::json!({"ok": true, "size": contents.len(), "sha256": digest})).unwrap();
            stream.write_all(contents).unwrap();
            break;
        }
    });
    let (probe, release) = saved_io_test::hold(missing.clone());
    let parent = app.messenger().map(Msg::Picture);
    let reply = Messenger::new(app.looper().clone(), |_, _: PictureMsg| {});
    let first_key = first.key.clone();
    assert!(parent.send(Request::Save(first, reply.clone())));
    probe.recv_timeout(WAIT).unwrap();
    let during = ask(&app, move |app, cx| {
        let state = (app.picture_state(&second.key, true).busy, save_menu(app));
        app.picture_message(Request::Save(second, reply), cx);
        app.activity_message(ActivityMsg::SaveAll, cx);
        state
    });
    let kept = ask(&app, |app, cx| {
        app.set_active_tree(Some("other".into()), cx);
        app.activity_save_busy()
    });
    release.send(()).unwrap();
    assert!(kept, "switching projects dropped the picture's accepted Save");
    let asked = request.recv_timeout(WAIT).unwrap();
    host.join().unwrap();
    assert_eq!(asked, FileAsk::Get { tree_id: "t".into(), item_id: "first".into() }, "the checked picture's accepted Save must reach the host");
    assert_eq!(during, (true, vec![false, false]));
    let saved_key = first_key.clone();
    olo_kit::lint::until_drawn(&app, "the Activity picture to finish saving", move |app, _| {
        let state = app.picture_state(&saved_key, true);
        !state.busy && state.saved.as_ref().is_some_and(|path| path != &missing)
    });
    let saved = ask(&app, move |app, _| {
        assert_eq!(app.activity.tree_id.as_deref(), Some("other"));
        app.picture_state(&first_key, true).saved.unwrap()
    });
    assert_eq!(std::fs::read(saved).unwrap(), contents);
    app.close();
}

#[cfg(test)]
#[test]
fn activity_keeps_drawing_while_a_picture_checks_its_saved_file() {
    use crate::{
        activity_tab::{ActivityMsg, Saved},
        projects::test_host::{WAIT, ask},
        transport::test_rpc,
    };

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("activity-picture-redraw");
    let path = dir.join("saved.png");
    let (pin, decoded) = pin_fixture("redraw");
    let Source::Pin(pin, png, _) = &pin.source else { unreachable!() };
    std::fs::write(&path, png.as_slice()).unwrap();
    let file: Delivery = serde_json::from_value(serde_json::json!({
        "kind": "file", "tree_id": "t", "item_id": "redraw", "from_handle": "docs",
        "at_ms": 0, "name": "saved.png", "size": png.len(), "sha256": pin.sha256
    }))
    .unwrap();
    let row = serde_json::from_value(serde_json::json!({
        "kind": "file", "seq": 1, "seqs": [1], "at_ms": 0, "since_ms": 0,
        "line": "docs sent saved.png", "target": {"to": "file", "item_id": "redraw"}, "file": file
    }))
    .unwrap();
    let key = Key { host: String::new(), tree: file.tree_id.clone(), item: file.item_id.clone() };
    let picture = Arc::new(Picture { key: key.clone(), title: file.name.clone(), source: Source::Activity(Arc::new(file)) });
    let conn = test_rpc::local_conn(&dir, test_rpc::MockRpcController::new());
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 740.), move |cx| {
        let mut app = ArmadaApp::with_config(None, Default::default(), cx);
        app.conn = Some(conn);
        app.active_tree = Some("t".into());
        app.activity.tree_id = Some("t".into());
        app.activity.items.push(row);
        app.activity.selected.insert(1);
        app.activity.listed = true;
        app
    });
    let indexed = path.clone();
    let writer = Saved::default().writer();
    let receipt = writer.record(key.clone(), indexed);
    let looper = ask(&app, move |app, cx| {
        app.activity.saved.recorded(receipt);
        app.tab = crate::MainTab::Activity;
        app.activity_sync_rows();
        cx.invalidate();
        std::thread::current().id()
    });
    let has_preview = |nodes: &[olo_kit_base::commands::UiNode]| nodes.iter().any(|node| node.role == "Image" && node.name.as_deref() == Some("saved.png") && node.clickable).then_some(());
    crate::projects::test_host::drawn_until(&app, has_preview).expect("Activity drew the saved picture preview");

    let parent = app.messenger().map(Msg::Picture);
    let window = PictureWindow::open(decoded, picture.clone(), State::default(), parent.clone());
    let stats = saved_io_test::watch(path.clone());
    let (entered, release) = saved_io_test::hold(path.clone());
    let reply = window.messenger();
    ask(&app, move |app, cx| app.picture_message(Request::Save(picture, reply), cx));
    let checked_on = entered.recv_timeout(WAIT).unwrap();
    let (busy, previewed) = olo_kit::lint::drawn(&app, move |cx| {
        let busy = cx.update_main_view(|app: &mut ArmadaApp, _| app.activity_save_busy()).unwrap();
        (busy, has_preview(&olo_kit::agent::tree(cx).nodes).is_some())
    });
    saved_io_test::unwatch(&path);
    release.send(()).unwrap();
    assert!(busy && previewed, "Activity drew the preview while the save check was held");
    assert_ne!(checked_on, looper);
    assert!(!stats.try_iter().any(|checked_on| checked_on == looper), "Activity redraw probed the saved path on Armada's looper");

    olo_kit::lint::until_drawn(&app, "the picture's save check to settle", |app, _| !app.activity_save_busy());
    let held_probe = |key: Key| {
        let saved_key = key.clone();
        let revision = ask(&app, move |app, _| app.activity.saved.revision(&saved_key));
        let probe = SavedProbe::new(key, path.clone(), revision);
        let (entered, release) = saved_io_test::hold(path.clone());
        let worker = std::thread::spawn(move || {
            let exists = probe.check();
            (probe, exists)
        });
        entered.recv_timeout(WAIT).unwrap();
        (worker, release)
    };
    let (old, release) = held_probe(key.clone());
    std::fs::remove_file(&path).unwrap();
    let state_key = key.clone();
    let state = ask(&app, move |app, _| app.picture_state(&state_key, true));
    ask(&window, move |v, cx| {
        v.message(PictureMsg::State(state), cx);
        v.window_activated(true, cx);
    });
    olo_kit::lint::until_drawn(&app, "the picture's confirmed missing file", |app, _| app.activity_saved_path("redraw").is_none());
    release.send(()).unwrap();
    let old = old.join().unwrap();
    assert!(old.1);
    ask(&app, move |app, cx| {
        app.activity_message(ActivityMsg::PathsChecked(vec![old]), cx);
        assert_eq!(app.activity_saved_path("redraw"), None, "a positive refresh predating the picture check resurrected the missing file");
    });

    let (old, release) = held_probe(key.clone());
    std::fs::write(&path, png.as_slice()).unwrap();
    let receipt = writer.record(key.clone(), path.clone());
    ask(&app, move |app, cx| app.activity_message(ActivityMsg::Saved(receipt), cx));
    release.send(()).unwrap();
    let old = old.join().unwrap();
    assert!(!old.1);
    let saved = path.clone();
    ask(&app, move |app, cx| {
        app.activity_message(ActivityMsg::PathsChecked(vec![old]), cx);
        assert_eq!(app.activity_saved_path("redraw"), Some(saved), "a stale miss hid the new save at the same path");
    });

    std::fs::remove_file(&path).unwrap();
    let (direct, release_direct) = held_probe(key.clone());
    std::fs::write(&path, png.as_slice()).unwrap();
    let (passive, release_passive) = held_probe(key);
    release_passive.send(()).unwrap();
    let passive = passive.join().unwrap();
    assert!(passive.1);
    ask(&app, move |app, cx| app.activity_message(ActivityMsg::PathsChecked(vec![passive]), cx));
    release_direct.send(()).unwrap();
    let (probe, exists) = direct.join().unwrap();
    assert!(!exists);
    let saved = path.clone();
    ask(&app, move |app, cx| {
        app.picture_message(Request::Observed(probe, exists), cx);
        assert_eq!(app.activity_saved_path("redraw"), Some(saved), "an older direct miss hid the file after a newer refresh found it");
    });

    let (entered, release) = saved_io_test::hold(path);
    ask(&app, |app, cx| app.activity_message(ActivityMsg::SaveAll, cx));
    entered.recv_timeout(WAIT).unwrap();
    ask(&app, |app, cx| {
        assert!(app.activity_save_busy());
        app.connection_gone(4, None, cx);
        assert!(!app.activity_save_busy(), "disconnect releases the Activity save check before its worker returns");
    });
    release.send(()).unwrap();
    window.close();
    app.close();
}

#[cfg(test)]
#[test]
fn disconnect_reports_a_failed_activity_picture_save_while_its_file_check_is_held() {
    use crate::{
        activity_tab::Saved,
        projects::test_host::{WAIT, ask},
        transport::test_rpc,
    };

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("activity-picture-disconnect");
    let path = dir.join("missing.png");
    let file: Delivery = serde_json::from_value(serde_json::json!({
        "kind": "file", "tree_id": "t", "item_id": "picture", "from_handle": "docs",
        "at_ms": 0, "name": "picture.png", "size": 1, "sha256": ""
    }))
    .unwrap();
    let key = Key { host: String::new(), tree: file.tree_id.clone(), item: file.item_id.clone() };
    let receipt = Saved::default().writer().record(key.clone(), path.clone());
    let picture = Arc::new(Picture { key, title: file.name.clone(), source: Source::Activity(Arc::new(file)) });
    let conn = test_rpc::local_conn(&dir, test_rpc::MockRpcController::new());
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), move |cx| {
        let mut app = ArmadaApp::with_config(None, Default::default(), cx);
        app.conn = Some(conn);
        app.activity.saved.recorded(receipt);
        app
    });
    let (reported, report) = std::sync::mpsc::channel();
    let reply = Messenger::new(app.looper().clone(), move |_, message| {
        let _ = reported.send(message);
    });
    let (entered, release) = saved_io_test::hold(path);
    ask(&app, move |app, cx| app.picture_message(Request::Save(picture, reply), cx));
    entered.recv_timeout(WAIT).unwrap();
    ask(&app, |app, cx| {
        app.connection_gone(4, None, cx);
        assert!(!app.activity_save_busy());
    });
    release.send(()).unwrap();
    assert!(
        matches!(report.recv_timeout(WAIT).unwrap(), PictureMsg::Failed(why) if why == olo_kit::tr!("The connection to this host ended.")),
        "the picture should report the connection that ended during its Save"
    );
    app.close();
}

#[cfg(test)]
#[test]
fn a_passive_miss_keeps_a_pending_picture_reveal() {
    use crate::projects::test_host::{WAIT, ask};

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("picture-reveal-check");
    let path = dir.join("saved.png");
    std::fs::write(&path, b"saved").unwrap();
    let (picture, decoded) = pin_fixture("reveal-check");
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let (sent, observed) = std::sync::mpsc::channel();
    let parent = Messenger::new(app.looper().clone(), move |_, request| {
        if let Request::Observed(_, exists) = request {
            let _ = sent.send(exists);
        }
    });
    let window = PictureWindow::open(decoded, picture, State::default(), parent);
    let state = State { saved: Some(path.clone()), revision: 1, ..State::default() };
    let showed = saving::test_open::watch(path.clone());
    let (entered, release) = saved_io_test::hold(path);
    let first = state.clone();
    ask(&window, move |v, cx| {
        v.message(PictureMsg::State(first), cx);
        assert!(v.command("show-in-folder", cx));
    });
    entered.recv_timeout(WAIT).unwrap();
    let kept = ask(&window, move |v, cx| {
        v.message(PictureMsg::State(State { missing: true, busy: true, ..state }), cx);
        v.saved_path().is_some() && v.state.busy
    });
    release.send(()).unwrap();
    assert!(kept, "the passive miss changed the button while the reveal check was pending");
    assert!(observed.recv_timeout(WAIT).unwrap());
    assert!(showed.recv_timeout(WAIT).unwrap());
    window.close();
    app.close();
}

#[cfg(test)]
#[test]
fn an_activation_check_keeps_a_show_in_folder_warning() {
    use crate::projects::test_host::{WAIT, ask};

    let _lint = olo_kit::lint::Lint::new();
    let dir = crate::test_dir::TestDir::new("picture-folder-error");
    let path = dir.join("saved.png");
    std::fs::write(&path, b"saved").unwrap();
    let (picture, decoded) = pin_fixture("folder-warning");
    let app = olo_kit::open_window(WindowOptions::new("Armada", 1060., 680.), |cx| ArmadaApp::with_config(None, Default::default(), cx));
    let window = PictureWindow::open(decoded, picture, State::default(), app.messenger().map(Msg::Picture));
    let state = State { saved: Some(path.clone()), revision: 1, ..State::default() };
    ask(&window, move |v, cx| v.message(PictureMsg::State(state), cx));
    let (probe, release) = saved_io_test::hold(path);
    window.update(|v, cx| v.window_activated(true, cx));
    probe.recv_timeout(WAIT).unwrap();
    let warning = "Tracker could not show this saved picture.";
    ask(&window, move |v, cx| v.message(PictureMsg::ShownInFolder(Err(warning.into())), cx));
    let shown = olo_kit::ask_windows_with(WAIT, move |cx, reply| {
        cx.flush_then(move |cx| {
            if olo_kit::agent::tree(cx).nodes.iter().any(|node| node.name.as_deref() == Some(warning)) {
                let _ = reply.send(());
                cx.close_window();
            }
        });
    });
    release.send(()).unwrap();
    assert_eq!(shown.len(), 1, "the folder-opening warning still opens during a presence check");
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
    }))
    .unwrap();
    assert_eq!(file.kind, DeliveryKind::Other);
    let (tx, rx) = std::sync::mpsc::channel();
    let reply = Messenger::new(app.looper().clone(), move |_, msg| {
        let _ = tx.send(msg);
    });
    app.update(move |v, cx| {
        let key = Key { host: v.host_key(), tree: file.tree_id.clone(), item: file.item_id.clone() };
        let picture = Picture { key, title: file.name.clone(), source: Source::Activity(Arc::new(file)) };
        v.picture_message(Request::Save(Arc::new(picture), reply), cx);
    });
    assert!(matches!(rx.recv_timeout(WAIT), Ok(PictureMsg::State(State { busy: false, saved: None, .. }))));
    app.close();
}
