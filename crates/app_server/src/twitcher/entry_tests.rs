//! Twitcher and a group's tab with real windows, entries and icons on
//! disk, and the worker that looks them up.

use std::path::PathBuf;

use olo_protocol::{Reply, Request, SyntheticEvent};
use tiny_skia::IntRect;

use super::*;
use crate::{
    input_handler::touch_input_tests::Window,
    test_panels::{Rig, isolated},
};

const COMMAND: u32 = 125;
const TAB: u32 = 15;
/// An OTalk app's window id, a hash as `olo-otalk` makes it.
const HOURS: &str = "olo.otalk.0123456789abcdef01234567";

/// The entry for that window, as `apps/otalk/src/launcher/window.rs`
/// writes it.
fn write_entry(name: &str, icon: &str) {
    let folder = desktop_entry::otalk_windows_dir();
    std::fs::create_dir_all(&folder).unwrap();
    let saving = folder.join(".hours.saving");
    let text = format!("[Desktop Entry]\nType=Application\nName={name}\nIcon={icon}\nNoDisplay=true\nStartupWMClass={HOURS}\nX-Olo-Otalk={HOURS}\nX-Olo-Otalk-Folder=file:///home/ada/otalk/hours\n");
    std::fs::write(&saving, text).unwrap();
    std::fs::rename(saving, folder.join(format!("{HOURS}-window.desktop"))).unwrap();
}

fn turn_on_otalk(rig: &mut Rig) {
    let (conn, _peer) = crate::ipc::Conn::test_pair();
    let mut settings = rig.state.told_settings();
    settings.otalk_enabled = Some(true);
    assert!(matches!(rig.state.handle_ipc(Request::SetSettings { settings }, &conn), Some(Reply::Ok)));
    crate::test_panels::settled();
}

/// ⌘Tab held, with a window of the app and one of Terminal's.
fn switcher(rig: &mut Rig) -> [Window; 2] {
    let mut windows = [Window::framed(rig, 0), Window::framed(rig, 2)];
    windows[0].app_id(rig, HOURS);
    windows[1].app_id(rig, "olo.terminal");
    for (key, pressed) in [(COMMAND, true), (TAB, true), (TAB, false)] {
        assert!(rig.state.synthetic_input(SyntheticEvent::Key { key, pressed }));
    }
    windows
}

/// What the switcher at `scale` calls the app when it is chosen, and the
/// app's icon when it isn't, since a chosen one has a plate behind it. It
/// is asked what it shows each time, as for every frame of a display.
fn seen(rig: &Rig, scale: f64) -> (String, Pixmap) {
    let shown = rig.state.twitcher_entries().expect("the switcher did not open");
    // (A keyboard hint covers a corner of its cell's icon.)
    let shown = Shown { letters: false, ..shown };
    let lay = layout(&shown, 1280);
    let places = cell_places(&shown, &lay);
    let at = places.iter().position(|&((r, i), _)| shown.rows[r].entries[i].app_id == HOURS).expect("the app has no cell");
    let (chosen, (x, y)) = places[at];
    let (other, _) = places[(at + 1) % places.len()];
    let choose = |(row, index)| Shown { row, index, ..shown.clone() };
    let device = |l: i32| ((l + (CELL - ICON) / 2) as f64 * scale).round() as i32;
    let icon = IntRect::from_xywh(device(x), device(y), icon_px(scale), icon_px(scale)).unwrap();
    (label(&choose(chosen)).unwrap(), draw(&theme::palette(), &choose(other), &lay, None, scale).clone_rect(icon).unwrap())
}

/// Icon `name` at `scale` with each of its pixels on one of the display's.
fn exact(name: &str, scale: f64) -> Pixmap {
    let px = icon_px(scale);
    let icon = olo_xdg::load_icon(name, px).unwrap();
    assert_eq!((icon.width, icon.height), (px, px));
    let mut cell = Pixmap::new(px, px).unwrap();
    fill(&mut cell, 0, 0, px as i32, px as i32, theme::palette().panel_background);
    cell.draw_pixmap(0, 0, to_pixmap(icon).unwrap().as_ref(), &PixmapPaint::default(), SkTransform::identity(), None);
    cell
}

/// An app from O ▸ OTalk Apps opens its window about when its entry is
/// written, and the first of them before there is a folder for it. The
/// switcher that is up takes the name and icon as soon as they are there,
/// and again when the app gets others.
#[test]
fn an_app_gets_its_name_and_icon_from_an_entry_written_after_its_window_opened() {
    isolated("twitcher::entry_tests::an_app_gets_its_name_and_icon_from_an_entry_written_after_its_window_opened", || {
        let mut rig = Rig::start();
        turn_on_otalk(&mut rig);
        let _windows = switcher(&mut rig);
        let generic = exact(GENERIC, 1.0);
        rig.until("an app with no entry was left without an icon", |rig| {
            rig.state.tick();
            seen(rig, 1.0).1 == generic
        });
        assert!(!desktop_entry::otalk_windows_dir().exists());
        for (name, icon) in [("Hours", "otalk-hours"), ("Clatter", "otalk-clatter")] {
            let wanted = (name.to_owned(), exact(icon, 1.0));
            rig.state.backend_data.woken.clear();
            write_entry(name, icon);
            rig.until("the displays never drew the new name and icon", |rig| rig.state.backend_data.woken.len() == 2 && seen(rig, 1.0) == wanted);
        }
    });
}

/// The entry of an app that was open before app_server started counts
/// once OTalk is on. Its icon is drawn pixel for pixel at each scale its
/// display changes to, and only the pictures for that scale are kept.
#[test]
fn an_otalk_icon_is_drawn_for_the_displays_own_scale() {
    isolated("twitcher::entry_tests::an_otalk_icon_is_drawn_for_the_displays_own_scale", || {
        write_entry("Hours", "otalk-hours");
        let mut rig = Rig::start();
        let mut windows = switcher(&mut rig);
        // With no entry to name it, the app is called what its window is.
        windows[0].title(&mut rig, "This week");
        let unknown = ("This week".to_owned(), exact(GENERIC, 1.0));
        rig.until("an OTalk entry counted with OTalk off", |rig| {
            rig.state.tick();
            seen(rig, 1.0) == unknown
        });
        windows[0].title(&mut rig, "");
        assert_eq!(seen(&rig, 1.0).0, "OTalk");
        turn_on_otalk(&mut rig);
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for panel in &rig.panels {
                rig.state.set_output_scale(panel, scale, None);
            }
            let wanted = ("Hours".to_owned(), exact("otalk-hours", scale));
            rig.until(&format!("the icon was never drawn pixel for pixel at {scale}"), |rig| {
                rig.state.tick();
                seen(rig, scale) == wanted
            });
        }
        let known = known().lock().unwrap();
        assert!(known.pictures.values().all(|made| made.keys().eq([&icon_px(2.0)])), "the pictures for scales no longer in use were kept");
    });
}

/// A group's list and tab draw an icon only at exactly the size they have
/// room for, so an app that ships one larger picture had none in either.
#[test]
fn a_group_shows_the_icon_of_an_app_that_ships_one_size() {
    isolated("twitcher::entry_tests::a_group_shows_the_icon_of_an_app_that_ships_one_size", || {
        const NOTES: &str = "org.example.notes";
        const INK: [u8; 4] = [253, 7, 81, 255];
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let (apps, icons) = (data.join("applications"), data.join("icons/hicolor/64x64/apps"));
        for folder in [&apps, &icons] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(apps.join(format!("{NOTES}.desktop")), format!("[Desktop Entry]\nType=Application\nName=Notes\nExec=notes\nIcon={NOTES}\n")).unwrap();
        image::RgbaImage::from_pixel(64, 64, image::Rgba(INK)).save(icons.join(format!("{NOTES}.png"))).unwrap();

        let mut rig = Rig::start();
        let mut clients = [Window::framed(&mut rig, 0), Window::framed(&mut rig, 2)];
        for client in &mut clients {
            client.app_id(&mut rig, NOTES);
        }
        let windows: Vec<_> = rig.state.space.elements().cloned().collect();
        let [first, second] = &windows[..] else { panic!("expected two test windows") };
        for w in &windows {
            w.meta().placed.set(true);
        }
        assert!(rig.state.put_in_group(second, first, None));
        rig.state.sync_groups();
        let ids = rig.state.bundle_frame(second).unwrap().candidates(None).unwrap();
        rig.state.bundle_tabs(second, &ids).unwrap();
        let front = rig.state.focused_bundle().unwrap();
        let face = || front.decoration().bundle.as_ref().unwrap().face.clone();
        rig.until("the group was never drawn", |_| face().ready());

        let inked = |picture: Option<Picture>| {
            let (mut buffer, _) = picture.unwrap();
            let mut count = 0;
            let read = buffer.render().draw(|bytes| {
                count = bytes.as_chunks::<4>().0.iter().filter(|p| p.iter().zip(INK).all(|(a, b)| a.abs_diff(b) <= 2)).count();
                Ok::<_, std::convert::Infallible>(Vec::new())
            });
            read.unwrap();
            count
        };
        assert_eq!(inked(face().body()), 2 * 16 * 16, "each window's row has its app's icon");
        assert_eq!(inked(face().tab(true)), 16 * 16, "the tab has the app's icon");
    });
}
