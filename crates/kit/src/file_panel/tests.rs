use super::*;

#[test]
fn names_in_reading_order() {
    let mut names = vec!["file10", "File2", "file1", "a", "B", "file2b"];
    names.sort_by(|a, b| natural(a, b));
    assert_eq!(names, ["a", "B", "file1", "File2", "file2b", "file10"]);
}

#[test]
fn open_lists_automatic_backups_with_older_localized_endings() {
    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-backups-");
    let backups = ["a.olo-backup", "b.tabula-backup", "c 14.30.12。olo-backup", "d 14.30.12।OLO-BACKUP"].map(|n| dir.path().join(n));
    let files: Vec<_> = backups.iter().cloned().chain([dir.path().join("other。txt"), dir.path().join("copy.olo-backup.zip")]).collect();
    for file in &files {
        std::fs::write(file, "backup").unwrap();
    }
    let panel = FilePanel::open(dir.path()).types(&["olo-backup", "tabula-backup", "txt"]).multiple().preselect(files);
    let rows = read(dir.path(), &[]).unwrap();
    let (_, answer) = driven(&mut lint, panel, move |v, cx| {
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
        v.message(PanelMsg::Ok, cx);
        Vec::new()
    });
    assert_eq!(answer.unwrap().result, PanelResult::Several(backups.to_vec()));
}

#[test]
fn going_to_another_file_in_the_same_folder_clears_the_old_choice() {
    let home = crate::test_dir::new("panel-places-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-go-to-");
        for name in ["A.png", "B.txt", "C.png"] {
            std::fs::write(dir.path().join(name), "file").unwrap();
        }
        for target in ["B.txt", "C.png"] {
            let panel = FilePanel::open(dir.path()).types(&["png"]).preselect([dir.path().join("A.png")]);
            let (send, choice) = std::sync::mpsc::channel();
            let window = crate::open_window(window_options("Open"), move |cx| {
                PanelView::new(
                    panel,
                    Box::new(move |a| {
                        let _ = send.send(a.result);
                    }),
                    cx,
                )
            });
            crate::lint::until_drawn(&window, "the original selection", |v, _| v.resting());
            assert_eq!(drawn_panel(&window, |v, _| v.selected_files()), [dir.path().join("A.png")]);
            let path = dir.path().join(target);
            assert!(drawn_panel(&window, move |v, cx| {
                v.message(PanelMsg::GoTo(path), cx);
                v.selected_files().is_empty()
            }));
            crate::lint::until_drawn(&window, "the new selection", |v, _| v.resting());
            drawn_panel(&window, |v, cx| v.message(PanelMsg::Ok, cx));
            let expected = (target == "C.png").then(|| PanelResult::Chosen(dir.path().join(target)));
            assert_eq!(choice.try_recv().ok(), expected, "Go To {target}");
            window.close();
        }
    });
}

#[test]
fn a_listing_reaches_the_panel_while_folder_changes_keep_arriving() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-watch-burst-");
    for name in ["first.txt", "second.txt", "last.txt"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    let rows = read(dir.path(), &[]).unwrap();
    let (seen, answer) = driven(&mut lint, FilePanel::open(dir.path()), move |v, cx| {
        let dir = v.panel.dir.clone();
        v.go(dir.clone(), false, cx);
        let rested = Arc::new(AtomicBool::new(false));
        let tell = rested.clone();
        v.at_rest(Box::new(move || tell.store(true, Ordering::Relaxed)));
        let mut seen = Vec::new();
        for name in ["first.txt", "second.txt", "last.txt"] {
            let visit = v.visit;
            if name != "last.txt" {
                for _ in 0..3 {
                    v.message(PanelMsg::Changed, cx);
                }
            }
            let row = rows.iter().find(|it| it.name == name).unwrap().clone();
            v.message(PanelMsg::Listed(visit, dir.clone(), Ok(vec![row])), cx);
            seen.push(v.items.len() == 1 && v.items[0].name == name);
            seen.push(rested.load(Ordering::Relaxed) == (name == "last.txt"));
        }
        v.message(PanelMsg::Open(0), cx);
        seen
    });
    assert_eq!(seen, [true; 6], "each result should show before the next read, with the rest callback after the last one");
    assert_eq!(answer.unwrap().result, PanelResult::Chosen(dir.path().join("last.txt")));
}

fn drawn_panel<R: Send + 'static>(window: &WindowHandle<PanelView>, f: impl FnOnce(&mut PanelView, &mut Cx<PanelView>) -> R + Send + 'static) -> R {
    crate::lint::drawn(window, move |cx| cx.update_main_view(f).unwrap())
}

#[test]
fn a_path_typed_in_one_burst_goes_to_the_folder_and_leaves_the_save_name_alone() {
    let home = crate::test_dir::new("panel-fast-go-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let panel = FilePanel::save(super::home(), "Notes.txt");
        let target = super::home().join("Target");
        std::fs::create_dir(&target).unwrap();
        let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
        crate::lint::until_drawn(&window, "the initial folder", |v, _| !v.loading);
        let path = target.to_str().unwrap().to_owned();
        drawn_panel(&window, move |_, cx| {
            for c in path.chars() {
                let keystroke = olo_interface::Keystroke { key: c.to_string(), key_char: Some(c.to_string()), ..Default::default() };
                cx.headless_key_event(KeyDownEvent { keystroke, is_held: false }).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            }
        });
        assert_eq!(drawn_panel(&window, |v, cx| named(v, cx).0), "Notes.txt");
        drawn_panel(&window, |_, cx| cx.headless_key("enter")).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        crate::lint::until_drawn(&window, "the typed folder", move |v, _| v.panel.dir == target && !v.loading);
        window.close();
    });
}

#[test]
fn a_slow_places_file_does_not_hold_up_opening_or_cancelling_the_panel() {
    use std::os::unix::ffi::OsStrExt as _;

    let home = crate::test_dir::new("panel-slow-places-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let path = olo_xdg::config_dir().join("places.json");
        assert!(path.starts_with(super::home()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pipe = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the filename stays alive throughout the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let held = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let (send, reply) = std::sync::mpsc::channel();
        let window = crate::open_window(window_options("Open"), move |cx| {
            PanelView::new(
                FilePanel::open(super::home()),
                Box::new(move |a| {
                    let _ = send.send(a.result);
                }),
                cx,
            )
        });
        window.update(|v, cx| {
            v.message(PanelMsg::PathMenu(Bounds::default()), cx);
            v.message(PanelMsg::Cancel, cx);
        });
        let answer = reply.recv_timeout(std::time::Duration::from_secs(5));
        std::fs::remove_file(path).unwrap();
        drop(held);
        assert_eq!(answer, Ok(PanelResult::Cancelled));
    });
}

#[test]
fn select_waits_until_the_folder_can_be_listed() {
    crate::test_language::in_language("de", || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-unavailable-");
        let disk = dir.path().join("Disk");
        let away = dir.path().join("Away");
        std::fs::create_dir(&disk).unwrap();
        let missing = disk.join("Archive");
        let panel = FilePanel::folder(dir.path());
        let (send, chosen) = std::sync::mpsc::channel();
        let window = crate::open_window(window_options("Select"), move |cx| PanelView::new(panel.clone(), Box::new(move |a| send.send(a.result).unwrap()), cx));
        crate::lint::until_drawn(&window, "the first folder", |v, _| !v.loading);
        let to = missing.clone();
        window.update(move |v, cx| v.go(to, false, cx));
        crate::lint::until_drawn(&window, "the missing folder", |v, _| !v.loading);
        let nodes = crate::lint::drawn(&window, |cx| crate::agent::tree(cx).nodes);
        assert!(nodes.iter().any(|n| n.name.as_deref() == Some(crate::words::tr("The folder no longer exists."))), "{nodes:?}");
        assert!(nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some(crate::words::tr("Select")) && !n.enabled));
        drawn_panel(&window, |v, cx| v.message(PanelMsg::Ok, cx));
        assert!(chosen.try_recv().is_err());
        std::fs::create_dir(&missing).unwrap();
        crate::lint::until_drawn(&window, "the restored folder", |v, _| v.error.is_none() && !v.listing);
        std::fs::rename(&disk, &away).unwrap();
        crate::lint::until_drawn(&window, "the folder's parent to move", |v, _| v.error.is_some() && !v.listing);
        drawn_panel(&window, |v, cx| v.message(PanelMsg::Ok, cx));
        assert!(chosen.try_recv().is_err(), "Select returned a path whose parent moved");
        std::fs::rename(away, disk).unwrap();
        crate::lint::until_drawn(&window, "the parent to return", |v, _| v.error.is_none() && !v.listing);
        window.update(|v, cx| v.message(PanelMsg::Ok, cx));
        assert_eq!(chosen.recv_timeout(crate::lint::DRAWN_GUARD).unwrap(), PanelResult::Chosen(missing));
    });
}

#[test]
fn choosing_home_in_the_location_menu_keeps_its_raw_path() {
    use std::os::unix::ffi::OsStrExt as _;

    let root = crate::test_dir::new("panel-raw-home-");
    let home = root.path().join(OsStr::from_bytes(b"Home-\xff"));
    std::fs::create_dir(&home).unwrap();
    in_home(&home, || {
        let home = super::home();
        let from = home.with_file_name("Initially");
        std::fs::create_dir(&from).unwrap();
        std::fs::create_dir(home.with_file_name("Home-\u{fffd}")).unwrap();
        let _lint = crate::lint::Lint::new();
        let panel = FilePanel::folder(&from);
        let window = crate::open_window(window_options("Open"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
        crate::lint::until_drawn(&window, "the initial folder", |v, _| !v.loading);
        drawn_panel(&window, |v, cx| {
            let at = Bounds::from_corners(point(px(10.0), px(10.0)), point(px(130.0), px(30.0)));
            v.message(PanelMsg::PathMenu(at), cx);
        });
        crate::lint::until_drawn(&window, "the location menu", |_, cx| menu::shown(cx).is_some());
        assert!(crate::lint::drawn(&window, |cx| {
            let popup = menu::shown(cx).unwrap();
            let command = popup
                .items
                .iter()
                .find_map(|item| match item {
                    menu::MenuItem::Action(action) if action.label == "Home" => Some(&action.command),
                    _ => None,
                })
                .unwrap();
            menu::choose_shown(cx, command)
        }));
        assert_eq!(drawn_panel(&window, |v, _| v.panel.dir.clone()), home);
        window.close();
    });
}

#[test]
fn return_on_a_stale_folder_row_cannot_save_in_the_current_folder() {
    use olo_interface::MouseButton;

    let home = crate::test_dir::new("panel-places-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-return-key-");
        let sub = dir.path().join("Subfolder");
        std::fs::create_dir(&sub).unwrap();
        let rows = read(dir.path(), &[]).unwrap();
        let panel = FilePanel::save(dir.path(), "fresh.txt");
        let (seen, results) = std::sync::mpsc::channel();
        let answered = seen.clone();
        let window = crate::open_window(window_options("Save As"), move |cx| {
            let answered = answered.clone();
            PanelView::new(
                panel.clone(),
                Box::new(move |a| {
                    let _ = answered.send(Some(a.result));
                }),
                cx,
            )
        });
        let wait = crate::lint::DRAWN_GUARD;
        crate::lint::until_drawn(&window, "the Save listing", |v, _| !v.loading);
        window.update(|v, cx| {
            v.list.state_mut().select(0);
            v.list.focus(cx);
            cx.invalidate();
        });
        drawn_panel(&window, |v, cx| assert!(v.list.is_focused(cx)));
        let stale_key = |key, rows| {
            let (sent, queued) = std::sync::mpsc::channel();
            window.update(move |v, cx| {
                v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
                cx.headless_key(key).recv_timeout(wait).unwrap();
                // A targeted input after the key keeps the old tree until
                // the looper has dispatched the key too.
                cx.headless_button(point(px(-1.0), px(-1.0)), MouseButton::Left, false).recv_timeout(wait).unwrap();
                sent.send(()).unwrap();
            });
            queued.recv_timeout(wait).unwrap();
        };
        stale_key("enter", rows);
        window.update(move |_, _| {
            let _ = seen.send(None);
        });
        assert_eq!(results.recv_timeout(wait).unwrap(), None, "stale Return must not reach the default Save button");
        drawn_panel(&window, |_, cx| cx.headless_key("enter")).recv_timeout(wait).unwrap();
        crate::lint::until_drawn(&window, "Return to enter the subfolder", move |v, _| v.panel.dir == sub && !v.loading);
        stale_key("escape", Vec::new());
        assert_eq!(results.recv_timeout(wait).unwrap(), Some(PanelResult::Cancelled));
    });
}

/// New Folder by its keys: made and named in place, Save then shows it and Folder
/// selects it, and the panel still hears the keyboard. Another row chosen, or Home,
/// while the name is edited takes the name and leaves the person where they went.
/// (Faults: Save's panel heard no key once the name was given; choosing another row
/// went into the new folder; the edit outlived the folder it was in.)
#[test]
fn a_new_folder_is_named_in_place_and_the_panel_keeps_the_keyboard() {
    let home = crate::test_dir::new("panel-new-folder-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-new-folder-");
        std::fs::write(dir.path().join("old.txt"), "old").unwrap();
        let opened = |panel: FilePanel| {
            let (answered, answer) = std::sync::mpsc::channel();
            let window = crate::open_window(window_options("Save As"), move |cx| {
                let answered = answered.clone();
                PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
            });
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
            (window, answer)
        };
        let key = |window: &WindowHandle<PanelView>, key: &'static str| drawn_panel(window, move |_, cx| cx.headless_key(key)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        let edited = |window: &WindowHandle<PanelView>| {
            key(window, "ctrl-shift-n");
            crate::lint::until_drawn(window, "a new folder’s name to edit", |v, cx| v.naming.as_ref().is_some_and(|n| n.field.is_focused(cx)));
        };

        let (window, answer) = opened(FilePanel::save(dir.path(), "fresh.txt"));
        edited(&window);
        key(&window, "~->~");
        key(&window, "/->/");
        // At 1.5×, rounding a one-point top inset and the field height separately put the name one pixel below Kind.
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            crate::lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
            crate::lint::until_drawn(&window, "the scaled folder name", move |_, cx| cx.scale_factor() == scale);
            let lines = crate::lint::drawn(&window, crate::review::drawn_lines);
            let baseline = |text: &str| (lines.iter().find(|(label, ..)| label == text).unwrap().1 * scale).round();
            assert_eq!(baseline("~/"), baseline("Folder"), "folder name and kind at {scale}×");
        }
        assert_eq!(
            drawn_panel(&window, |v, cx| {
                let field = &v.naming.as_ref().unwrap().field;
                let text = field.read(cx).text().to_owned();
                field.update(cx, |field, cx| field.select_all_text(cx));
                (text, v.go_to.is_none())
            }),
            ("~/".to_owned(), true)
        );
        key(&window, "m->m");
        key(&window, "enter");
        let made = dir.path().join("m");
        let shown = made.clone();
        crate::lint::until_drawn(&window, "Save to show the new folder", move |v, _| v.panel.dir == shown && !v.loading);
        // (Return in “Save as:” is Save's: a name still open is taken first, nothing saved.)
        edited(&window);
        key(&window, "n->n");
        window.update(|v, cx| v.name.as_ref().unwrap().focus(cx));
        key(&window, "enter");
        let within = made.join("n");
        crate::lint::until_drawn(&window, "Return in “Save as:” to show the new folder", move |v, _| v.panel.dir == within && !v.loading);
        assert!(answer.try_recv().is_err(), "it saved before the folder was named");
        edited(&window);
        key(&window, "x->x");
        window.update(|v, cx| v.message(PanelMsg::Home, cx));
        crate::lint::until_drawn(&window, "Home", |v, _| v.panel.dir == super::home() && !v.loading && v.naming.is_none());
        key(&window, "escape");
        assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD).unwrap(), PanelResult::Cancelled);

        let (window, _answer) = opened(FilePanel::save(dir.path(), "fresh.txt"));
        edited(&window);
        key(&window, "y->y");
        window.update(|v, cx| {
            let old = v.items.iter().position(|it| it.name == "old.txt").unwrap();
            v.list.state_mut().select(old);
            v.message(PanelMsg::Selected, cx);
        });
        let stays = dir.path().to_owned();
        crate::lint::until_drawn(&window, "the name given and the other row still chosen", move |v, cx| {
            let chosen = v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "old.txt");
            v.items.iter().any(|it| it.name == "y") && chosen && v.panel.dir == stays && v.name.as_ref().unwrap().read(cx).text() == "old.txt"
        });
        window.close();

        let (window, answer) = opened(FilePanel::folder(dir.path()));
        // (The folder's watch had a listing under way as this one was made: it comes
        // without the folder, whose name was then never edited, nor the folder chosen.)
        crate::lint::until_drawn(&window, "no listing but the test's own", |v, cx| {
            if v.listing {
                return false;
            }
            let before = v.all.clone();
            v.listing = true;
            let late = v.panel.dir.join("late");
            std::fs::create_dir(&late).unwrap();
            v.message(PanelMsg::FolderMade(v.visit, Ok(MadeFolder::at(&v.panel.dir, "late".into()).unwrap())), cx);
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(before)), cx);
            true
        });
        crate::lint::until_drawn(&window, "the name of a folder made during a listing", |v, cx| v.naming.as_ref().is_some_and(|n| n.folder.raw == "late" && n.field.is_focused(cx)));
        key(&window, "escape");
        crate::lint::until_drawn(&window, "it selected", |v, _| !v.being_named() && v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "late"));

        edited(&window);
        key(&window, "z->z");
        key(&window, "enter");
        crate::lint::until_drawn(&window, "the new folder selected", |v, _| v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "z"));
        window.update(|v, cx| v.message(PanelMsg::Ok, cx));
        assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD).unwrap(), PanelResult::Chosen(dir.path().join("z")));
    });
}

/// A new folder given a name that is taken: the panel says so, and the name is there to
/// edit again, all of it selected, so the next key types over it. Another row chosen
/// instead keeps that row, with only the reason said. (Fault: what was typed was gone,
/// and New Folder had to be found and renamed.)
#[test]
fn a_new_folders_name_that_is_taken_is_there_to_edit_again() {
    let home = crate::test_dir::new("panel-taken-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-taken-");
        std::fs::create_dir(dir.path().join("t")).unwrap();
        std::fs::write(dir.path().join("old.txt"), "old").unwrap();
        let panel = FilePanel::save(dir.path(), "fresh.txt");
        let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
        crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
        let key = |key: &'static str| drawn_panel(&window, move |_, cx| cx.headless_key(key)).recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
        // (A name to edit, with why the last one was refused where it was.)
        let edited = |text: &'static str, refused: bool| {
            crate::lint::until_drawn(&window, "the name to edit", move |v, cx| {
                v.refused.is_some() == refused && v.naming.as_ref().is_some_and(|n| n.field.is_focused(cx) && n.field.read(cx).text() == text)
            })
        };
        const TAKEN: &str = "There’s already an item named “t” in this folder.";
        key("ctrl-shift-n");
        edited("New Folder", false);
        key("t->t");
        key("enter");
        edited("t", true);
        assert!(drawn_panel(&window, |v, _| v.refused.as_ref().is_some_and(|why| why.as_ref() == TAKEN)), "why wasn't said");
        window.update(|v, cx| {
            let old = v.items.iter().position(|it| it.name == "old.txt").unwrap();
            v.list.state_mut().select(old);
            v.message(PanelMsg::Selected, cx);
        });
        crate::lint::until_drawn(&window, "why, with the row chosen kept", |v, _| {
            v.refused.as_ref().is_some_and(|why| why.as_ref() == TAKEN) && v.naming.is_none() && v.list.state().single().and_then(|i| v.items.get(i)).is_some_and(|it| it.name == "old.txt")
        });
        key("ctrl-shift-n");
        edited("New Folder 2", false);
        key("t->t");
        key("enter");
        edited("t", true);
        key("u->u");
        key("enter");
        let made = dir.path().join("u");
        crate::lint::until_drawn(&window, "the folder by the name typed over it", move |v, _| v.panel.dir == made && v.refused.is_none());
        window.close();
    });
}

/// A folder gone to while a new one elsewhere is still being given its name is chosen, and
/// takes a new folder, at once. The new one itself, gone into, is chosen by the name it
/// comes to have, also where the disk refuses the one typed. (Faults: Select waited for the
/// answer about the other, and was forgotten where that was a refusal; New Folder did
/// nothing till it came.)
#[test]
fn a_new_folders_name_holds_up_no_other_folder() {
    let home = crate::test_dir::new("panel-elsewhere-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        // (Each done before the answer about the name can be heard: the window's own thread
        // is in this till all are.)
        let named_and_gone = |typed: &'static str, to: &'static str, then: fn(&mut PanelView, &mut Cx<PanelView>)| {
            let dir = crate::test_dir::new("panel-elsewhere-");
            std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
            let (panel, (answered, answer)) = (FilePanel::folder(dir.path()), std::sync::mpsc::channel());
            let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                let answered = answered.clone();
                PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
            });
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
            window.update(|v, cx| v.message(PanelMsg::NewFolder, cx));
            crate::lint::until_drawn(&window, "a new folder’s name to edit", |v, _| v.naming.is_some());
            let to = dir.path().join(to);
            window.update(move |v, cx| {
                v.naming.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(typed.to_owned(), cx));
                v.message(PanelMsg::NameDone, cx);
                v.go(to, false, cx);
                then(v, cx);
            });
            (dir, window, answer)
        };
        let select = |v: &mut PanelView, cx: &mut Cx<PanelView>| v.message(PanelMsg::Ok, cx);
        for (typed, to, chosen) in [("a/b", "elsewhere", "elsewhere"), ("a/b", "New Folder", "New Folder"), ("trip", "New Folder", "trip")] {
            let (dir, _window, answer) = named_and_gone(typed, to, select);
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(dir.path().join(chosen))), "{typed:?} typed, then Select in {to:?}");
        }
        // A listing of the old path can fail after the rename on disk.
        // Deliver that error before the worker reports the new name.
        let (dir, _window, answer) = named_and_gone("holiday", "New Folder", |v, cx| {
            v.message(PanelMsg::Ok, cx);
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Err("The folder no longer exists.".into())), cx);
        });
        assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(dir.path().join("holiday"))));
        let (dir, window, _answer) = named_and_gone("a/b", "elsewhere", |v, cx| v.message(PanelMsg::NewFolder, cx));
        crate::lint::until_drawn(&window, "the name of one made in the other folder", |v, _| v.naming.is_some());
        window.close();
        assert!(dir.path().join("elsewhere/New Folder").is_dir());
    });
}

/// The folder New Folder made is the one chosen, by the name it was given: with Select
/// pressed as it is being named, and where the list leaves its name out (it starts with a
/// dot). Another folder that has had its first name since is neither renamed nor chosen,
/// and a folder gone away from and back to while it was made or named is left as the
/// person finds it. New Folder and Select pressed again before it is there make no second
/// one, and take no other. (Faults: Select answered with the name it no longer had; it took
/// the folder shown, for a moment too where the list hadn't the new one yet, or it wasn't
/// made yet; whatever had the name was renamed, or chosen where the name was kept; Save
/// went into the new folder after the person had gone elsewhere and back; the row of
/// another by its first name was given the new one's, and Select answered with that; New
/// Folder pressed again before the list had the first made a second.)
#[test]
fn a_new_folder_is_chosen_by_the_name_it_was_given() {
    let home = crate::test_dir::new("panel-chosen-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-chosen-");
        let opened = || {
            let panel = FilePanel::folder(dir.path());
            let (answered, answer) = std::sync::mpsc::channel();
            let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                let answered = answered.clone();
                PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
            });
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
            window.update(|v, cx| v.message(PanelMsg::NewFolder, cx));
            crate::lint::until_drawn(&window, "a new folder’s name to edit", |v, _| v.naming.is_some());
            (window, answer)
        };
        // (Return, then Select before the disk has answered, unless `waits`.)
        let named = |window: &WindowHandle<PanelView>, name: &'static str, waits: bool| {
            window.update(move |v, cx| {
                v.naming.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(name.to_owned(), cx));
                v.message(PanelMsg::NameDone, cx);
                if !waits {
                    v.message(PanelMsg::Ok, cx);
                }
            });
        };
        let chosen = |answer: std::sync::mpsc::Receiver<PanelResult>| answer.recv_timeout(crate::lint::DRAWN_GUARD).unwrap();

        let (window, answer) = opened();
        named(&window, "trip", false);
        assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join("trip")));

        let (window, answer) = opened();
        named(&window, ".private", true);
        let hidden = dir.path().join(".private");
        crate::lint::until_drawn(&window, "the hidden folder", move |v, _| v.panel.dir == hidden && !v.loading);
        window.update(|v, cx| v.message(PanelMsg::Ok, cx));
        assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join(".private")));

        // (Named, or the name it was made with kept.)
        for (name, moved) in [("mine", "elsewhere"), ("New Folder", "elsewhere 2")] {
            let (window, _answer) = opened();
            std::fs::rename(dir.path().join("New Folder"), dir.path().join(moved)).unwrap();
            std::fs::create_dir(dir.path().join("New Folder")).unwrap();
            named(&window, name, true);
            crate::lint::until_drawn(&window, "why it isn’t the one", |v, _| {
                let another = v.selected_row().is_some_and(|it| it.name == "New Folder");
                v.refused.as_ref().is_some_and(|why| why.as_ref() == "It isn’t there any more.") && v.naming.is_none() && !another
            });
            window.close();
            assert!(dir.path().join("New Folder").is_dir() && !dir.path().join("mine").exists(), "another folder was renamed");
            std::fs::remove_dir(dir.path().join("New Folder")).unwrap();
        }

        // (Select pressed with the folder not in the list: a listing begun before it had its
        // name, or before it was made, comes after.)
        let (window, answer) = opened();
        let shown = dir.path().to_owned();
        crate::lint::until_drawn(&window, "no listing but the test's own", move |v, cx| {
            if v.listing {
                return false;
            }
            let (before, visit, folder) = (v.all.clone(), v.visit, v.naming.take().unwrap().folder);
            std::fs::rename(shown.join("New Folder"), shown.join("named")).unwrap();
            v.listing = true;
            v.message(PanelMsg::FolderNamed(Named { dir: shown.clone(), visit, folder, typed: "named".into(), choose: true, refused: None, taken: false }), cx);
            v.message(PanelMsg::Listed(visit, shown.clone(), Ok(before)), cx);
            v.message(PanelMsg::Ok, cx);
            true
        });
        assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join("named")));

        let (panel, (answered, answer)) = (FilePanel::folder(dir.path()), std::sync::mpsc::channel());
        let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
            let answered = answered.clone();
            PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
        });
        let shown = dir.path().to_owned();
        crate::lint::until_drawn(&window, "the folder, and no listing but the test's own", move |v, cx| {
            if v.loading || v.listing {
                return false;
            }
            let before = v.all.clone();
            std::fs::create_dir(shown.join("made")).unwrap();
            v.listing = true;
            v.message(PanelMsg::FolderMade(v.visit, MadeFolder::at(&shown, "made".into()).map_err(|e| e.to_string())), cx);
            v.message(PanelMsg::Listed(v.visit, shown.clone(), Ok(before)), cx);
            v.message(PanelMsg::Ok, cx);
            true
        });
        crate::lint::until_drawn(&window, "the name it was made with to be taken", |v, _| !v.being_named());
        window.update(|v, cx| v.message(PanelMsg::Ok, cx));
        assert_eq!(chosen(answer), PanelResult::Chosen(dir.path().join("made")));

        // (All pressed before the disk has answered the first.)
        let folder = |at: &Path| {
            let (panel, (answered, answer)) = (FilePanel::folder(at), std::sync::mpsc::channel());
            let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                let answered = answered.clone();
                PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
            });
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
            (window, answer)
        };
        let empty = crate::test_dir::new("panel-chosen-empty-");
        let (window, answer) = folder(empty.path());
        window.update(|v, cx| {
            for pressed in [PanelMsg::NewFolder, PanelMsg::NewFolder, PanelMsg::Ok] {
                v.message(pressed, cx);
            }
        });
        crate::lint::until_drawn(&window, "the new folder", |v, _| !v.being_named());
        window.update(|v, cx| v.message(PanelMsg::Ok, cx));
        assert_eq!(chosen(answer), PanelResult::Chosen(empty.path().join("New Folder")));
        let made: Vec<_> = std::fs::read_dir(empty.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(made, ["New Folder"], "a second folder was made");

        // (Pressed again once it is made, with a listing begun before that still to come.)
        let once = crate::test_dir::new("panel-chosen-once-");
        let (window, answer) = folder(once.path());
        let shown = once.path().to_owned();
        crate::lint::until_drawn(&window, "no listing but the test's own", move |v, cx| {
            if v.listing {
                return false;
            }
            std::fs::create_dir(shown.join("first")).unwrap();
            v.listing = true;
            v.message(PanelMsg::FolderMade(v.visit, MadeFolder::at(&shown, "first".into()).map_err(|e| e.to_string())), cx);
            v.message(PanelMsg::NewFolder, cx);
            v.message(PanelMsg::Ok, cx);
            v.message(PanelMsg::Listed(v.visit, shown.clone(), Ok(Vec::new())), cx);
            true
        });
        crate::lint::until_drawn(&window, "the name it was made with to be taken", |v, _| !v.being_named());
        window.update(|v, cx| v.message(PanelMsg::Ok, cx));
        assert_eq!(chosen(answer), PanelResult::Chosen(once.path().join("first")));
        let made: Vec<_> = std::fs::read_dir(once.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(made, ["first"], "a second folder was made");

        // (What the workers answer of a visit that is over, told after the return: another
        // has the first name now, and is the one selected.)
        let (window, answer) = folder(empty.path());
        let (shown, away) = (empty.path().to_owned(), dir.path().to_owned());
        let old = MadeFolder::at(&shown, "New Folder".into()).unwrap();
        window.update(move |v, cx| {
            v.go(away, false, cx);
            v.go(shown, false, cx);
        });
        crate::lint::until_drawn(&window, "the folder gone back to", |v, _| !v.loading && !v.listing && v.items.len() == 1);
        let shown = empty.path().to_owned();
        window.update(move |v, cx| {
            v.list.state_mut().select(0);
            let named = Named { dir: shown, visit: v.visit - 2, folder: old, typed: "trip".into(), choose: true, refused: None, taken: true };
            v.message(PanelMsg::FolderNamed(named), cx);
            v.message(PanelMsg::Ok, cx);
        });
        assert_eq!(chosen(answer), PanelResult::Chosen(empty.path().join("New Folder")), "another folder’s row was given the new name");
        let panel = FilePanel::save(dir.path(), "fresh.txt");
        let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
        crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
        let shown = dir.path().to_owned();
        window.update(move |v, cx| {
            let (visit, away) = (v.visit, shown.join("trip"));
            let made = MadeFolder::at(&shown, "trip".into()).unwrap();
            let named = Named { dir: shown.clone(), visit, folder: made.clone(), typed: "trip".into(), choose: true, refused: None, taken: false };
            v.go(away, false, cx);
            v.go(shown, false, cx);
            v.message(PanelMsg::FolderMade(visit, Ok(made)), cx);
            assert!(v.new_folder.is_none(), "its name is to be edited");
            v.message(PanelMsg::FolderNamed(named), cx);
        });
        let stays = dir.path().to_owned();
        crate::lint::until_drawn(&window, "the folder gone back to", move |v, _| {
            assert!(v.panel.dir == stays && v.naming.is_none(), "it went to the new folder");
            !v.loading && v.selected_row().is_none()
        });
        window.close();
    });
}

#[test]
fn select_survives_a_listing_at_the_old_folder_name() {
    let home = crate::test_dir::new("panel-rename-home-");
    in_home(home.path(), || {
        let mut lint = crate::lint::Lint::new();
        // The initial read can fail. A refresh can also return an empty list if the
        // directory moved between reading the names and looking up the entries.
        for (row, empty) in [(false, false), (true, false), (true, true)] {
            let dir = crate::test_dir::new("panel-rename-");
            let shown = dir.path().to_owned();
            let first = shown.join("New Folder");
            let trip = shown.join("trip");
            std::fs::create_dir_all(first.join("in")).unwrap();
            let folder = MadeFolder::at(&shown, "New Folder".into()).unwrap();
            let (_, answer) = driven(&mut lint, FilePanel::folder(dir.path()), move |v, cx| {
                let visit = v.visit;
                v.renaming.push(Renaming { visit, from: first.clone() });
                v.go(first.clone(), false, cx);
                if row {
                    v.message(PanelMsg::Listed(v.visit, first.clone(), read(&first, &[])), cx);
                    v.list.state_mut().select(0);
                }
                v.message(PanelMsg::Ok, cx);
                std::fs::rename(&first, &trip).unwrap();
                let old = if empty { Ok(Vec::new()) } else { read(&first, &[]) };
                v.message(PanelMsg::Listed(v.visit, first, old), cx);
                let named = Named { dir: shown, visit, folder, typed: "trip".into(), choose: false, refused: None, taken: false };
                v.message(PanelMsg::FolderNamed(named), cx);
                v.message(PanelMsg::Listed(v.visit, trip.clone(), read(&trip, &[])), cx);
                Vec::new()
            });
            let expected = dir.path().join(if row { "trip/in" } else { "trip" });
            assert_eq!(answer.map(|a| a.result), Some(PanelResult::Chosen(expected)), "row={row}, empty={empty}");
        }
    });
}

/// Select pressed in a new folder that is still being given its name takes that folder, or
/// the row chosen in it, where it is once that is done; and nothing where another folder is
/// at its old path by then, which is said. (Faults: the other was taken for it, also where the
/// new one had gone, or was refused its name; the folder was taken instead of the row in it;
/// the press did nothing, and nothing said why.)
#[test]
fn select_in_a_folder_being_named_never_takes_another() {
    let home = crate::test_dir::new("panel-named-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let gone = Some(("It isn’t there any more.", false));
        // (`refused`: why it hasn't the name typed. `taken`: another has its first name since.)
        for (refused, taken, row) in [(gone, true, false), (Some(("Another name.", true)), true, false), (None, true, false), (None, false, false), (None, false, true)] {
            let dir = crate::test_dir::new("panel-named-");
            let first = dir.path().join("first");
            std::fs::create_dir_all(first.join("in")).unwrap();
            let made = MadeFolder::at(dir.path(), "first".into()).unwrap();
            let (panel, (answered, answer)) = (FilePanel::folder(dir.path()), std::sync::mpsc::channel());
            let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
                let answered = answered.clone();
                PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
            });
            crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && !v.listing);
            let into = first.clone();
            window.update(move |v, cx| {
                v.renaming.push(Renaming { visit: v.visit, from: into.clone() });
                v.go(into, false, cx);
            });
            crate::lint::until_drawn(&window, "the folder gone into", |v, _| !v.loading && !v.listing && v.items.len() == 1);
            std::fs::rename(&first, dir.path().join("trip")).unwrap();
            if taken {
                std::fs::create_dir(&first).unwrap();
            }
            let (shown, (heard, hears)) = (dir.path().to_owned(), std::sync::mpsc::channel());
            window.update(move |v, cx| {
                if row {
                    v.list.state_mut().select(0);
                }
                v.message(PanelMsg::Ok, cx);
                let refused = refused.map(|(why, again): (&str, _)| (why.to_owned(), again));
                let named = Named { dir: shown, visit: v.visit - 1, folder: made, typed: "trip".into(), choose: false, refused, taken };
                v.message(PanelMsg::FolderNamed(named), cx);
                let _ = heard.send(());
            });
            hears.recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            if taken {
                assert_eq!(answer.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "{refused:?}");
                crate::lint::until_drawn(&window, "the folder there now", |v, _| !v.loading && !v.listing && v.items.is_empty());
                assert_eq!(answer.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty), "{refused:?}");
                assert!(window_says(&window, "It isn’t there any more."), "{refused:?}");
                window.close();
            } else {
                let trip = dir.path().join("trip");
                assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(if row { trip.join("in") } else { trip })));
            }
        }
    });
}

/// What happens in a folder, once, as a new one in it is given its name: right before that is
/// `looked for`, or once it was `renamed`, or the name taken or refused (`answered`).
type Meanwhile = Option<(PathBuf, &'static str, Box<dyn FnOnce() + Send>)>;
static MEANWHILE: std::sync::Mutex<Meanwhile> = std::sync::Mutex::new(None);

fn at(dir: &Path, point: &'static str, act: impl FnOnce() + Send + 'static) {
    *MEANWHILE.lock().unwrap() = Some((dir.to_owned(), point, Box::new(act)));
}

pub(super) fn meanwhile(dir: &Path, point: &str) {
    let act = MEANWHILE.lock().unwrap().take_if(|(of, at, _)| of == dir && *at == point);
    if let Some((.., act)) = act {
        act();
    }
}

/// A folder panel at `dir`, in which a new folder is `typed` a name, gone into at once where
/// `within`, and Select pressed before the disk has answered of that: what the panel answers,
/// too.
fn select_in_one_being_named(dir: &Path, typed: &'static str, within: bool) -> (WindowHandle<PanelView>, std::sync::mpsc::Receiver<PanelResult>) {
    let (panel, (answered, answer)) = (FilePanel::folder(dir), std::sync::mpsc::channel());
    let window = crate::open_window(window_options("Choose a Folder"), move |cx| {
        let answered = answered.clone();
        PanelView::new(panel.clone(), Box::new(move |a| drop(answered.send(a.result))), cx)
    });
    crate::lint::until_drawn(&window, "the folder", |v, _| !v.loading && v.writable);
    window.update(|v, cx| v.message(PanelMsg::NewFolder, cx));
    crate::lint::until_drawn(&window, "a new folder’s name to edit", |v, _| v.naming.is_some());
    let into = dir.join("New Folder");
    window.update(move |v, cx| {
        v.naming.as_ref().unwrap().field.update(cx, |f, cx| f.set_text(typed.to_owned(), cx));
        v.message(PanelMsg::NameDone, cx);
        if within {
            v.go(into, false, cx);
        }
        v.message(PanelMsg::Ok, cx);
    });
    (window, answer)
}

/// Select pressed in a new folder that keeps the name it was made with, or was refused
/// another, takes that folder. (Fault: a name that was kept was taken for another folder's
/// that has it by now, and the press did nothing.)
#[test]
fn select_in_a_folder_that_keeps_its_name_takes_it() {
    let home = crate::test_dir::new("panel-kept-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        for typed in ["New Folder", "taken"] {
            let dir = crate::test_dir::new("panel-kept-");
            std::fs::create_dir(dir.path().join("taken")).unwrap();
            let (_window, answer) = select_in_one_being_named(dir.path(), typed, true);
            assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(dir.path().join("New Folder"))), "named {typed}");
        }
    });
}

/// And never takes another put in its place once it was refused the name, nor one put in the
/// place of the new folder itself, selected in its row, or a path with nothing there any more:
/// which is said. (Faults: the other was chosen, and so was what isn't there, where the name
/// was kept or the one typed was given.)
#[test]
fn select_never_takes_another_for_a_new_folder() {
    let home = crate::test_dir::new("panel-refused-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let mut ends = Vec::new();
        // (`within`: gone into meanwhile. `now`: the name it has by the time it goes.)
        for (within, typed, now, replaced) in
            [(true, "taken", "New Folder", true), (false, "New Folder", "New Folder", true), (false, "New Folder", "New Folder", false), (false, "trip", "trip", true)]
        {
            let dir = crate::test_dir::new("panel-refused-");
            std::fs::create_dir(dir.path().join("taken")).unwrap();
            let (from, aside) = (dir.path().join(now), dir.path().join("aside"));
            let goes = move || {
                std::fs::rename(&from, aside).unwrap();
                if replaced {
                    std::fs::create_dir(&from).unwrap();
                }
            };
            at(dir.path(), "answered", goes);
            let (window, answer) = select_in_one_being_named(dir.path(), typed, within);
            let says = |v: &mut PanelView, _: &mut Cx<PanelView>| v.refused.as_ref().is_some_and(|why| why.as_ref() == "It isn’t there any more.");
            // (The window goes with an answer.)
            let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::lint::until_drawn(&window, "why it isn’t the one", says))).is_ok();
            ends.push((said, answer.try_recv().ok()));
            window.close();
        }
        assert!(ends.iter().all(|end| *end == (true, None)), "{ends:?}");
    });
}

/// Where another takes the place of a new folder that keeps its name, however late, Select takes
/// the new folder or nothing; and it takes one moved away right as it was found there. (Faults:
/// looked for twice, it was there and then it wasn't, and the other was chosen; and the folder
/// moved away was refused as another of that name.)
#[test]
fn select_takes_a_new_folder_as_it_was_looked_for_once() {
    let home = crate::test_dir::new("panel-once-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-once-");
        let (at_path, made) = (dir.path().to_owned(), dir.path().join("New Folder"));
        let replaced = {
            let (made, aside) = (made.clone(), dir.path().join("aside"));
            move || {
                std::fs::rename(&made, aside).unwrap();
                std::fs::create_dir(&made).unwrap();
                std::fs::write(made.join("theirs"), "").unwrap();
            }
        };
        // (At the second look from there on.)
        at(dir.path(), "answered", move || {
            let again = at_path.clone();
            at(&at_path, "looked for", move || at(&again, "looked for", replaced));
        });
        let (_window, answer) = select_in_one_being_named(dir.path(), "New Folder", false);
        assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(made.clone())));
        MEANWHILE.lock().unwrap().take_if(|(of, ..)| of == dir.path());
        assert!(!made.join("theirs").exists(), "another was chosen");
        let dir = crate::test_dir::new("panel-once-");
        let (at_path, made) = (dir.path().to_owned(), dir.path().join("New Folder"));
        let moved = made.clone();
        at(dir.path(), "answered", move || at(&at_path, "seen", move || std::fs::rename(&moved, moved.with_file_name("aside")).unwrap()));
        let (_window, answer) = select_in_one_being_named(dir.path(), "New Folder", false);
        assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Chosen(made)));
    });
}

/// What somebody puts at the name just given to a new folder stays there. (Fault: it was moved
/// to the name the new folder had.)
#[test]
fn a_new_folder_moved_away_as_it_is_named_leaves_what_took_its_name() {
    let home = crate::test_dir::new("panel-theirs-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-theirs-");
        let (trip, aside) = (dir.path().join("trip"), dir.path().join("aside"));
        at(dir.path(), "renamed", {
            let trip = trip.clone();
            move || {
                std::fs::rename(&trip, aside).unwrap();
                std::fs::write(trip, "theirs").unwrap();
            }
        });
        let (window, answer) = select_in_one_being_named(dir.path(), "trip", false);
        crate::lint::until_drawn(&window, "why it isn’t the one", |v, _| v.refused.is_some());
        assert_eq!(answer.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        window.close();
        assert_eq!(answer.recv_timeout(crate::lint::DRAWN_GUARD), Ok(PanelResult::Cancelled));
        assert_eq!(std::fs::read_to_string(trip).ok().as_deref(), Some("theirs"));
        assert!(!dir.path().join("New Folder").exists());
    });
}

/// Whether the panel says `why` something was refused.
fn window_says(window: &WindowHandle<PanelView>, why: &'static str) -> bool {
    let (tell, told) = std::sync::mpsc::channel();
    window.update(move |v, _| {
        let _ = tell.send(v.refused.as_ref().is_some_and(|said| said.as_ref() == why));
    });
    told.recv_timeout(crate::lint::DRAWN_GUARD).unwrap()
}

#[test]
fn a_slow_show_in_tracker_does_not_hold_up_cancel() {
    use olo_kit_base::{
        Proxy,
        instance::{Launch, Listener},
        tracker::COMMAND,
    };

    let home = crate::test_dir::with_limit("panel-reveal-", 107 - "/olo.tracker-panel-test.sock".len());
    in_home_with(
        home.path(),
        |cmd| {
            cmd.env("XDG_RUNTIME_DIR", home.path()).env("TMPDIR", home.path()).env("WAYLAND_DISPLAY", "panel-test").env_remove(olo_xdg::NEW_INSTANCE);
        },
        || {
            let _lint = crate::lint::Lint::new();
            let (reveal, received) = std::sync::mpsc::channel();
            Listener::new("olo.tracker").unwrap().listen(Proxy::new(move |m| {
                let _ = reveal.send(m.downcast::<Launch>().unwrap());
            }));
            let files = crate::test_dir::new("panel-reveal-files-");
            let file = files.path().join("Note.txt");
            std::fs::write(&file, "A").unwrap();
            let panel = FilePanel::open(files.path()).preselect([file.clone()]);
            let (done, result) = std::sync::mpsc::channel();
            let window = crate::open_window(window_options("Open"), move |cx| {
                PanelView::new(
                    panel,
                    Box::new(move |a| {
                        let _ = done.send(a.result);
                    }),
                    cx,
                )
            });
            crate::lint::until_drawn(&window, "the file to be listed", |v, _| !v.loading);
            window.update(|v, cx| v.message(PanelMsg::Context(point(px(70.), px(90.))), cx));
            crate::lint::until_drawn(&window, "the context menu", |_, cx| menu::shown(cx).is_some());
            window.with(|cx| assert!(menu::choose_shown(cx, COMMAND)));
            let request = received.recv_timeout(crate::lint::DRAWN_GUARD).unwrap();
            window.update(|v, cx| v.message(PanelMsg::Cancel, cx));
            // Acknowledge before the three-second launch deadline, even on failure.
            let cancelled = result.recv_timeout(std::time::Duration::from_secs(1));
            assert!(request.take());
            assert_eq!(request.args, ["--reveal", file.to_str().unwrap()]);
            assert_eq!(cancelled, Ok(PanelResult::Cancelled), "the panel waited for Tracker's reply");
        },
    );
}

#[test]
fn a_context_menu_keeps_the_exact_file_through_an_identical_refresh() {
    use olo_interface::MouseButton;
    use olo_kit_base::{instance::Listener, tracker::COMMAND};

    let home = crate::test_dir::with_limit("panel-context-menu-", 107 - "/olo.tracker-panel-test.sock".len());
    in_home_with(
        home.path(),
        |cmd| {
            cmd.env("XDG_RUNTIME_DIR", home.path()).env("WAYLAND_DISPLAY", "panel-test").env_remove(olo_xdg::NEW_INSTANCE);
        },
        || {
            let _lint = crate::lint::Lint::new();
            let listener = Listener::new("olo.tracker").unwrap();
            let (revealed, paths) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                while let Ok(launch) = listener.wait() {
                    if revealed.send(launch.args).is_err() {
                        break;
                    }
                }
            });
            let files = crate::test_dir::new("panel-menu-files-");
            let a = files.path().join("A.txt");
            let b = files.path().join("B.txt");
            std::fs::write(&a, "A").unwrap();
            std::fs::write(&b, "B").unwrap();
            let rows = read(files.path(), &[]).unwrap();
            let original = rows.clone();
            let b_only: Vec<_> = rows.iter().filter(|it| it.name == "B.txt").cloned().collect();
            let changed = crate::test_dir::new("panel-menu-folder-");
            std::fs::create_dir(changed.path().join("A.txt")).unwrap();
            let mut with_folder = read(changed.path(), &[]).unwrap();
            with_folder.extend(b_only.iter().cloned());
            let panel = FilePanel::open(files.path());
            let window = crate::open_window(window_options("Open"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
            let wait = crate::lint::DRAWN_GUARD;
            crate::lint::until_drawn(&window, "the row with a context menu", |v, _| !v.loading);
            let open_menu = |name| {
                let at = drawn_panel(&window, move |v, _| {
                    let row = v.items.iter().position(|it| it.name == name).unwrap();
                    v.list.row_bounds(row).center()
                });
                drawn_panel(&window, move |_, cx| cx.headless_button(at, MouseButton::Right, true)).recv_timeout(wait).unwrap();
                crate::lint::until_drawn(&window, "the context menu", |_, cx| menu::shown(cx).is_some());
            };
            open_menu("A.txt");
            window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx));
            assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
            assert_eq!(paths.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), ["--reveal", a.to_str().unwrap()]);
            open_menu("A.txt");
            window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(b_only)), cx));
            crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND));
            open_menu("B.txt");
            assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
            assert_eq!(paths.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), ["--reveal", b.to_str().unwrap()], "a menu whose file disappeared must not reveal it");
            window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(original)), cx));
            open_menu("A.txt");
            window.update(move |v, cx| v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(with_folder)), cx));
            assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
            open_menu("B.txt");
            assert!(crate::lint::drawn(&window, |cx| menu::choose_shown(cx, COMMAND)));
            assert_eq!(paths.recv_timeout(std::time::Duration::from_secs(2)).unwrap(), ["--reveal", b.to_str().unwrap()], "a file's menu must not reveal its replacement directory");
            window.close();
        },
    );
}

#[test]
fn a_header_click_on_the_old_listing_cannot_leave_the_rows_unsorted() {
    use olo_interface::MouseButton;

    let home = crate::test_dir::new("panel-places-home-");
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-header-race-");
        std::fs::write(dir.path().join("A.txt"), "larger").unwrap();
        std::fs::write(dir.path().join("B.txt"), "B").unwrap();
        let rows = read(dir.path(), &[]).unwrap();
        let panel = FilePanel::open(dir.path()).app("olo.test.file-panel-header");
        let window = crate::open_window(window_options("Open"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
        let wait = crate::lint::DRAWN_GUARD;
        crate::lint::until_drawn(&window, "the list header", |v, _| !v.loading);
        window.update(|v, cx| {
            v.list.state_mut().sort = Some((0, true));
            v.refilter(cx);
        });
        let size_at =
            crate::lint::drawn(&window, |cx| cx.agent_nodes().iter().find(|n| n.role == "ColumnHeader" && n.name.as_ref().is_some_and(|name| name.as_ref() == "Size")).unwrap().bounds.center());
        let click = move |cx: &mut olo_interface::WindowCx| {
            for down in [true, false] {
                cx.headless_button(size_at, MouseButton::Left, down).recv_timeout(wait).unwrap();
            }
        };
        window.update(move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
            click(cx);
        });
        let sort_and_first = |v: &mut PanelView, _: &mut Cx<PanelView>| (v.list.state().sort, v.items[0].name.clone());
        assert_eq!(drawn_panel(&window, sort_and_first), (Some((0, true)), "A.txt".into()));
        crate::lint::drawn(&window, click);
        assert_eq!(drawn_panel(&window, sort_and_first), (Some((2, true)), "B.txt".into()));
        window.close();
    });
}

#[test]
fn a_press_on_an_old_painted_row_cannot_open_the_new_row_at_its_index() {
    use olo_interface::MouseButton;

    let _lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-painted-rows-");
    for name in ["A.txt", "B.txt"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    let rows = read(dir.path(), &[]).unwrap();
    let old = rows.iter().filter(|it| it.name == "B.txt").cloned().collect();
    let panel = FilePanel::open(dir.path());
    let (seen, results) = std::sync::mpsc::channel();
    let answered = seen.clone();
    let window = crate::open_window(window_options("Open"), move |cx| {
        let answered = answered.clone();
        PanelView::new(
            panel.clone(),
            Box::new(move |a| {
                let _ = answered.send(Some(a.result));
            }),
            cx,
        )
    });
    let wait = crate::lint::DRAWN_GUARD;
    crate::lint::until_drawn(&window, "the first folder listing", |v, _| !v.loading);
    window.update(move |v, cx| {
        v.all = old;
        v.list.state_mut().sort = Some((0, true));
        v.refilter(cx);
    });
    let old_at = drawn_panel(&window, |v, _| v.list.row_bounds(0).center());
    for down in [true, false] {
        drawn_panel(&window, move |_, cx| cx.headless_clicks(old_at, MouseButton::Left, down, Default::default(), 1)).recv_timeout(wait).unwrap();
    }
    // The reply only confirms that the release is queued. Finish drawing
    // the first click before replacing the rows under the second press.
    assert_eq!(drawn_panel(&window, |v, _| v.selected_file()), Some(dir.path().join("B.txt")));
    window.update(move |v, cx| {
        v.list.state_mut().selected.clear();
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
        // Queue the press before returning to the looper's draw. The
        // input fence preserves the hit targets until it is dispatched.
        cx.headless_clicks(old_at, MouseButton::Left, true, Default::default(), 2).recv_timeout(wait).unwrap();
    });
    drawn_panel(&window, move |v, cx| {
        assert_eq!(v.items[0].name, "A.txt");
        cx.headless_clicks(old_at, MouseButton::Left, false, Default::default(), 2)
    })
    .recv_timeout(wait)
    .unwrap();
    window.update(move |v, _| {
        let paths = v.selected_files();
        let _ = seen.send((!paths.is_empty()).then_some(PanelResult::Several(paths)));
    });
    let stale = results.recv_timeout(wait).unwrap();
    if stale.is_some() {
        window.close();
        assert_eq!(stale, None, "a press that landed on the old list selected or opened a different file");
    }
    let new_at = drawn_panel(&window, |v, _| v.list.row_bounds(1).center());
    for (down, clicks) in [(true, 1), (false, 1), (true, 2), (false, 2)] {
        drawn_panel(&window, move |_, cx| cx.headless_clicks(new_at, MouseButton::Left, down, Default::default(), clicks)).recv_timeout(wait).unwrap();
    }
    assert_eq!(results.recv_timeout(wait).unwrap(), Some(PanelResult::Chosen(dir.path().join("B.txt"))));
}

#[test]
fn a_save_name_keeps_its_raw_bytes_until_the_field_is_edited() {
    use std::os::unix::ffi::OsStrExt as _;

    let _lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-save-no-op-");
    let raw = dir.path().join(OsStr::from_bytes(b"Draft-\xff.txt"));
    let twin = dir.path().join("Draft-�.txt");
    std::fs::write(&raw, "raw").unwrap();
    std::fs::write(&twin, "UTF-8").unwrap();
    let wait = crate::lint::DRAWN_GUARD;
    let mut chosen = Vec::new();
    for key in [Some("delete"), Some("backspace"), None] {
        let panel = FilePanel::save(dir.path(), "initial.txt");
        let (answer, result) = std::sync::mpsc::channel();
        let window = crate::open_window(window_options("Save As"), move |cx| {
            let answer = answer.clone();
            PanelView::new(
                panel.clone(),
                Box::new(move |a| {
                    let _ = answer.send(a.result);
                }),
                cx,
            )
        });
        crate::lint::until_drawn(&window, "the Save listing", |v, _| !v.loading);
        window.update(move |v, cx| {
            let row = v.items.iter().position(|it| it.raw_name == OsStr::from_bytes(b"Draft-\xff.txt")).unwrap();
            v.list.state_mut().select(row);
            v.message(PanelMsg::Selected, cx);
            let field = v.name.as_ref().unwrap();
            let end = field.read(cx).text().len();
            let selection = match key {
                Some("delete") => end..end,
                Some(_) => 0..0,
                None => 0..end,
            };
            field.update(cx, |f, cx| f.set_selection(selection, cx));
            field.focus(cx);
        });
        if let Some(key) = key {
            drawn_panel(&window, move |_, cx| cx.headless_key(key)).recv_timeout(wait).unwrap();
        } else {
            drawn_panel(&window, |_, cx| cx.headless_text_input(olo_interface::TextInputEvent::Insert("Draft-�.txt".into())));
        }
        drawn_panel(&window, |_, _| ());
        window.update(|v, cx| {
            v.message(PanelMsg::Save, cx);
            v.message(PanelMsg::Replace(true), cx);
        });
        chosen.push(result.recv_timeout(wait).unwrap());
    }
    assert_eq!(chosen, [PanelResult::Chosen(raw.clone()), PanelResult::Chosen(raw), PanelResult::Chosen(twin)]);
}

#[test]
fn changing_folders_leaves_no_old_row_to_open_under_the_new_path() {
    let mut lint = crate::lint::Lint::new();
    let a = crate::test_dir::new("panel-a-");
    let b = crate::test_dir::new("panel-b-");
    let old_name = "report.txt";
    let new_name = "summary.txt";
    std::fs::write(a.path().join(old_name), "the visible file").unwrap();
    std::fs::write(b.path().join(old_name), "a different file").unwrap();
    std::fs::write(b.path().join(new_name), "the new folder").unwrap();
    let b_path = b.path().to_owned();
    let old = read(a.path(), &[]).unwrap();
    let new = read(b.path(), &[]).unwrap();
    let (_, answer) = driven(&mut lint, FilePanel::open(a.path()), move |v, cx| {
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(old)), cx);
        let row = v.items.iter().position(|it| it.name == old_name).unwrap();
        let old_open = v.row_action(cx, |row: &usize| PanelMsg::Open(*row));
        v.go(b_path.clone(), false, cx);
        v.message(PanelMsg::Open(row), cx);
        if v.on_done.is_some() {
            v.message(PanelMsg::Listed(v.visit, b_path, Ok(new)), cx);
            cx.after_flush(move |cx| {
                old_open(&row, cx);
                cx.update_main_view(|v: &mut PanelView, cx| {
                    let row = v.items.iter().position(|it| it.name == new_name).unwrap();
                    v.message(PanelMsg::Open(row), cx);
                });
            });
        }
        vec![]
    });
    assert_eq!(answer.unwrap().result, PanelResult::Chosen(b.path().join(new_name)));
}

#[test]
fn returning_to_a_folder_ignores_the_listing_from_the_previous_visit() {
    let mut lint = crate::lint::Lint::new();
    let a = crate::test_dir::new("panel-return-a-");
    let b = crate::test_dir::new("panel-return-b-");
    let old_path = a.path().join("old.txt");
    let new_path = a.path().join("new.txt");
    std::fs::write(&old_path, "old contents").unwrap();
    let old = read(a.path(), &[]).unwrap();
    std::fs::rename(old_path, &new_path).unwrap();
    let new = read(a.path(), &[]).unwrap();
    let (a_path, b_path) = (a.path().to_owned(), b.path().to_owned());
    let (_, answer) = driven(&mut lint, FilePanel::open(a.path()), move |v, cx| {
        let first_request = v.visit;
        v.go(b_path, false, cx);
        v.go(a_path.clone(), false, cx);
        v.message(PanelMsg::Listed(v.visit, a_path.clone(), Ok(new)), cx);
        v.message(PanelMsg::Listed(first_request, a_path, Ok(old)), cx);
        v.message(PanelMsg::Open(0), cx);
        vec![]
    });
    assert_eq!(answer.unwrap().result, PanelResult::Chosen(new_path));
}

#[test]
fn opening_a_row_uses_its_raw_name_instead_of_its_display_twin() {
    use std::os::unix::ffi::OsStrExt as _;

    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-raw-open-");
    let raw = dir.path().join(std::ffi::OsStr::from_bytes(b"report-\xff.txt"));
    let twin = dir.path().join("report-�.txt");
    std::fs::write(&raw, "raw").unwrap();
    std::fs::write(&twin, "UTF-8").unwrap();
    let rows = read(dir.path(), &[]).unwrap();
    let refreshed = rows.clone();
    let (_, answer) = driven(&mut lint, FilePanel::open(dir.path()), move |v, cx| {
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
        let row = v.items.iter().position(|it| it.size == 3).unwrap();
        v.message(PanelMsg::Open(row), cx);
        vec![]
    });
    assert_eq!(answer.unwrap().result, PanelResult::Chosen(raw.clone()));
    let panel = FilePanel::open(dir.path()).multiple().preselect([raw.clone()]);
    let (state, answer) = driven(&mut lint, panel, move |v, cx| {
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(refreshed.clone())), cx);
        let before_refresh = v.selected_files();
        v.message(PanelMsg::Changed, cx);
        let selection_stayed = v.selected_files() == before_refresh;
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(refreshed)), cx);
        v.message(PanelMsg::Ok, cx);
        vec![selection_stayed]
    });
    assert_eq!(state, [true]);
    assert_eq!(answer.unwrap().result, PanelResult::Several(vec![raw]));
}

#[test]
fn a_folder_choice_preserves_the_selected_rows_raw_name() {
    use std::os::unix::ffi::OsStrExt as _;

    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-raw-folder-");
    let raw_name = std::ffi::OsStr::from_bytes(b"folder-\xff");
    let raw = dir.path().join(raw_name);
    std::fs::create_dir(&raw).unwrap();
    let rows = read(dir.path(), &[]).unwrap();
    std::fs::create_dir(dir.path().join("folder-�")).unwrap();
    let (_, answer) = driven(&mut lint, FilePanel::folder(dir.path()), move |v, cx| {
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
        v.list.state_mut().select(0);
        v.message(PanelMsg::Ok, cx);
        vec![]
    });
    assert_eq!(answer.unwrap().result, PanelResult::Chosen(raw));
}

#[test]
fn pasting_a_save_name_keeps_the_space_before_a_line_ending() {
    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-paste-name-");
    for name in ["Draft", "Draft "] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    for (pasted, name) in [("Draft\r\n", "Draft"), ("Draft \n", "Draft "), ("Draft ", "Draft ")] {
        let (_, answer) = driven(&mut lint, FilePanel::save(dir.path(), "initial"), move |v, cx| {
            v.name.as_ref().unwrap().update(cx, |f, cx| {
                f.select_all_text(cx);
                f.insert(pasted, cx);
            });
            v.message(PanelMsg::Save, cx);
            v.message(PanelMsg::Replace(true), cx);
            vec![]
        });
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(dir.path().join(name)), "{pasted:?}");
    }
}

#[test]
fn save_checks_and_replaces_the_spaced_name_from_the_selected_row() {
    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-spaced-save-");
    let name = " Notes.txt ";
    let spaced = dir.path().join(name);
    std::fs::write(&spaced, "keep its spaces").unwrap();
    std::fs::write(dir.path().join("Notes.txt"), "a separate file").unwrap();
    let (checked, paths) = std::sync::mpsc::channel();
    let panel = FilePanel::save(dir.path(), "initial.txt").check(move |p, _| {
        checked.send(p.to_owned()).unwrap();
        Verdict::Go
    });
    let rows = read(dir.path(), &[]).unwrap();
    let (state, answer) = driven(&mut lint, panel, move |v, cx| {
        v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
        let row = v.items.iter().position(|it| it.name == name).unwrap();
        v.list.state_mut().select(row);
        v.message(PanelMsg::Selected, cx);
        v.message(PanelMsg::Save, cx);
        let asked = v.confirm.is_some();
        v.message(PanelMsg::Replace(true), cx);
        vec![asked]
    });
    assert_eq!(state, [true]);
    assert_eq!(paths.try_recv().unwrap(), spaced);
    assert_eq!(answer.unwrap().result, PanelResult::Chosen(spaced));
}

#[test]
fn the_replace_question_fits_beside_or_above_its_buttons_for_a_backup_name() {
    crate::test_language::in_language("de", || {
        let _lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-backup-replace-");
        let name = "Olo Settings 2026-12-29 19.45.30.olo-backup";
        std::fs::write(dir.path().join(name), "backup").unwrap();
        for width in [440.0, PANEL_SIZE.0] {
            let panel = FilePanel::save(dir.path(), name);
            let mut options = window_options("Save As");
            options.size.0 = width;
            let window = crate::open_window(options, move |cx| PanelView::new(panel, Box::new(|_| {}), cx));
            crate::lint::until_drawn(&window, "the save folder", |v, _| !v.loading);
            window.update(|v, cx| v.message(PanelMsg::Save, cx));
            let question = olo_kit_base::tr!("“{}” already exists. Replace it?", name);
            let (asked, cut, room, needed) = crate::lint::drawn(&window, move |cx| {
                let nodes = cx.agent_nodes();
                let asked = nodes.iter().any(|n| n.role == "Alert" && n.name.as_ref().is_some_and(|name| name.as_ref() == question.as_str()));
                let cut = cx.cut_texts().iter().any(|(_, text)| text.as_ref() == question.as_str());
                let field = nodes.iter().find(|n| n.role == "TextInput" && n.value.as_ref().is_some_and(|v| v.as_ref() == name)).unwrap();
                let needed = style::text_width(name, style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL));
                (asked, cut, field.bounds.size.width, needed)
            });
            window.close();
            assert_eq!((asked, cut), (true, false), "panel width {width}");
            assert!(room >= needed, "panel width {width}, backup name needs {needed:?} in a field with {room:?}");
        }
    });
}

#[test]
fn save_shows_the_suggested_name_on_one_line_and_returns_its_exact_spelling() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-line-break-");
        let panel = FilePanel::save(dir.path(), "Trip\r\nnotes.txt");
        let (seen, answer) = driven(&mut lint, panel, |v, cx| {
            let shown = named(v, cx);
            v.message(PanelMsg::Save, cx);
            vec![shown == ("Trip notes.txt".to_owned(), 0..10)]
        });
        assert_eq!(seen, [true]);
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(dir.path().join("Trip\r\nnotes.txt")));
    });
}

#[test]
fn editing_a_selected_save_name_uses_the_literal_text_in_the_field() {
    use std::os::unix::ffi::OsStrExt as _;

    let mut lint = crate::lint::Lint::new();
    let dir = crate::test_dir::new("panel-raw-save-");
    let raw = dir.path().join(std::ffi::OsStr::from_bytes(b" Draft-\xff.txt "));
    let twin = dir.path().join(" Draft-�.txt ");
    std::fs::write(&raw, "raw").unwrap();
    std::fs::write(&twin, "UTF-8").unwrap();
    let rows = read(dir.path(), &[]).unwrap();
    let panel = FilePanel::save(dir.path(), "initial.txt");
    for (edited, expected) in [(false, raw), (true, twin)] {
        let rows = rows.clone();
        let (_, answer) = driven(&mut lint, panel.clone(), move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(rows)), cx);
            let row = v.items.iter().position(|it| it.size == 3).unwrap();
            v.list.state_mut().select(row);
            v.message(PanelMsg::Selected, cx);
            if edited {
                typed(v, " Draft-�.txt ", cx);
            }
            v.message(PanelMsg::Save, cx);
            v.message(PanelMsg::Replace(true), cx);
            vec![]
        });
        assert_eq!(answer.unwrap().result, PanelResult::Chosen(expected));
    }
}

#[test]
fn changing_otalk_in_a_save_panel_resorts_launchers_and_keeps_the_selected_file_and_name() {
    use crate::lint;
    use olo_xdg::experimental;

    let home = crate::test_dir::new("panel-launcher-home-");
    in_home(home.path(), || {
        let _lint = lint::Lint::new();
        let dir = crate::test_dir::new("panel-launcher-");
        let launcher = "[Desktop Entry]\nType=Application\nName=Reader\nExec=/bin/sh\n";
        std::fs::write(dir.path().join("Reader.desktop"), launcher).unwrap();
        std::fs::write(dir.path().join("Copy.desktop"), format!("{launcher}X-Olo-Otalk=olo.otalk.notebook\n")).unwrap();
        std::fs::write(dir.path().join("A.txt"), "notes").unwrap();
        experimental::set_otalk_enabled(false);
        let panel = FilePanel::save(dir.path(), "New.txt").app("olo.test.launcher-kinds");
        let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx));
        lint::until_drawn(&window, "the Save listing", |v, _| v.resting());
        let click = |role: &'static str, name: &'static str| {
            lint::drawn(&window, move |cx| {
                let item = cx.agent_nodes().into_iter().find(|n| n.role == role && n.name.as_ref().is_some_and(|s| s.as_str().starts_with(name))).unwrap();
                cx.click_at(item.bounds.center());
            });
        };
        click("ColumnHeader", "Kind");
        click("Row", "Copy.desktop");
        lint::until_drawn(&window, "the copied launcher's file name", |v, cx| named(v, cx).0 == "Copy.desktop");
        drawn_panel(&window, |v, cx| typed(v, "My draft.txt", cx));
        for enabled in [false, true, false, true] {
            experimental::set_otalk_enabled(enabled);
            olo_interface::refresh_all_windows();
            lint::until_drawn(&window, "the current launcher labels", |v, _| v.resting());
            let nodes = lint::nodes(&window);
            let rows = nodes.iter().filter(|n| n.role == "Row").collect::<Vec<_>>();
            let expected = if enabled { ["Copy.desktop  Launcher", "Reader.desktop  Launcher", "A.txt  Text"] } else { ["Reader.desktop  Launcher", "A.txt  Text", "Copy.desktop  Text"] };
            assert_eq!(rows.len(), expected.len());
            for (row, label) in rows.into_iter().zip(expected) {
                assert!(row.name.as_deref().is_some_and(|s| s.starts_with(label)), "expected {label} with OTalk {enabled}: {row:?}");
                assert_eq!(row.selected, Some(label.starts_with("Copy.desktop")));
            }
            assert_eq!(drawn_panel(&window, |v, cx| named(v, cx).0), "My draft.txt");
        }
        window.close();
    });
}

#[test]
fn german_folder_kinds_and_a_relisting_keep_the_open_panels_selection() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-kinds-");
        for file in ["a.bin", "b.png", "c.zip"] {
            std::fs::write(dir.path().join(file), [0; 16]).unwrap();
        }
        let launcher = "[Desktop Entry]\nType=Application\nName=An unrelated label\nExec=/bin/sh\n";
        std::fs::write(dir.path().join("Reader.desktop"), launcher).unwrap();
        std::fs::write(dir.path().join("Gone.desktop"), launcher.replace("/bin/sh", "/nonexistent/reader")).unwrap();
        std::fs::write(dir.path().join("Notes.desktop"), "an ordinary note").unwrap();
        let filters = vec![Filter::new("All").glob("*"), Filter::new("Without d.zip").glob("*.bin").glob("*.png").glob("c.zip").glob("*.desktop").glob("*.crdownload")];
        let panel = FilePanel::open(dir.path()).multiple().filters(filters, 0);
        let listing = read(dir.path(), &panel.filters).unwrap();
        // Both selected rows move down when the new archive appears.
        std::fs::write(dir.path().join("d.zip"), [0; 16]).unwrap();
        std::fs::write(dir.path().join("Z.zip.crdownload"), [0; 16]).unwrap();
        let refreshed = read(dir.path(), &panel.filters).unwrap();
        let (restored, selection) = std::sync::mpsc::channel();
        let nodes = lint.tree_after(
            &window_options("Open"),
            move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
            move |view, cx| {
                view.all = listing;
                view.list.state_mut().sort = Some((1, true));
                view.refilter(cx);
                let row = |name| view.items.iter().position(|item| item.name == name).unwrap();
                view.list.state_mut().select(row("a.bin"));
                view.list.state_mut().move_to(row("b.png"), true);
                view.list.focus(cx);
                crate::words::set("de");
                cx.invalidate();
                cx.after_flush(move |cx| {
                    cx.update_main_view(|view: &mut PanelView, cx| {
                        let read_selection = |view: &PanelView, focused| {
                            let state = view.list.state();
                            let name_at = |row: Option<usize>| row.map(|i| view.items[i].name.clone());
                            (view.selected_files(), name_at(state.anchor), name_at(state.cursor()), focused)
                        };
                        let translated = read_selection(view, view.list.is_focused(cx));
                        view.message(PanelMsg::Listed(view.visit, view.panel.dir.clone(), Ok(refreshed)), cx);
                        let relisted = read_selection(view, view.list.is_focused(cx));
                        view.message(PanelMsg::Filter(1), cx);
                        let filtered = read_selection(view, view.list.is_focused(cx));
                        restored.send([translated, relisted, filtered]).unwrap();
                    });
                });
            },
        );
        let rows = nodes.iter().filter(|node| node.role == "Row").filter_map(|node| node.name.as_deref()).collect::<Vec<_>>();
        let expected = [
            ("c.zip", "Archiv"),
            ("b.png", "Bild"),
            ("Gone.desktop", "Defekter Starter"),
            ("a.bin", "Dokument"),
            ("Reader.desktop", "Starter"),
            ("Notes.desktop", "Text"),
            ("Z.zip.crdownload", "Wird heruntergeladen"),
        ];
        assert_eq!(rows.len(), expected.len());
        for (row, (name, kind)) in rows.iter().zip(expected) {
            assert!(row.contains(name) && row.contains(kind), "expected {name} and {kind} in {row}");
        }
        for (paths, anchor, cursor, focused) in selection.try_recv().unwrap() {
            assert_eq!(paths, [dir.path().join("b.png"), dir.path().join("a.bin")]);
            assert_eq!((anchor.as_deref(), cursor.as_deref()), (Some("a.bin"), Some("b.png")));
            assert!(focused);
        }
    });
}

/// A Save panel with Markdown, Rich Text and Plain Text, on Plain
/// Text, with a note for each (Markdown's being worked out).
fn formats(dir: &Path, name: &str) -> FilePanel {
    let extensions = [("md", &["md", "markdown"][..], true), ("rtf", &["rtf"][..], true), ("txt", &["txt"][..], false)]
        .map(|(option, ext, added)| Extensions { option: option.into(), extensions: ext.iter().map(|e| (*e).to_owned()).collect(), added })
        .to_vec();
    let options = [("md", "Markdown"), ("rtf", "Rich Text (RTF)"), ("txt", "Plain Text")].map(|(id, label)| (id.to_owned(), label.to_owned())).to_vec();
    let choice = Choice { id: "format".into(), label: "Format:".into(), options, value: "txt".into() };
    let notes = vec![
        ("md".to_owned(), Note::Checking("Checking what each format keeps…".into())),
        ("rtf".to_owned(), Note::Keeps("Rich Text keeps everything in this document.".into())),
        ("txt".to_owned(), Note::Loses("Plain Text keeps only the text of this document.".into())),
    ];
    FilePanel::save(dir, name).format(choice, extensions).notes(notes)
}

/// The name, as the field has it, and its selection.
fn named(v: &PanelView, cx: &mut Cx<PanelView>) -> (String, std::ops::Range<usize>) {
    let field = v.name.as_ref().expect("a name field").read(cx);
    (field.text().to_owned(), field.selection())
}

fn typed(v: &mut PanelView, name: &str, cx: &mut Cx<PanelView>) {
    let name = name.to_owned();
    v.name.as_ref().expect("a name field").update(cx, move |f, cx| f.set_text(name, cx));
    v.message(PanelMsg::Named, cx);
}

/// A Save panel's name and Format pop-up agree: it opens with the
/// name's stem selected, to type over; a format chosen gives the name
/// its extension, a selection in the stem kept; a name typed with one
/// of a format's extensions, in any case, chooses that format. Save
/// waits while the chosen format's note is being worked out, so a
/// note for older text never lets a save through. Plain Text saves a
/// name as typed, and the question about the file there names which
/// file it is, for the save to check it replaces only that one. The
/// note that warns is read by agents as a Warning.
#[test]
fn a_save_panels_name_and_format_agree() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-format-");
        let readme = dir.path().join("README");
        std::fs::write(&readme, "there").unwrap();
        let panel = formats(dir.path(), "Trip plan.txt");
        let (tx, rx) = std::sync::mpsc::channel();
        let nodes = lint.tree_after(
            &window_options("Save As"),
            move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
            move |v, cx| {
                let opened = named(v, cx);
                v.message(PanelMsg::Choice(0, "md".into()), cx);
                let markdown = named(v, cx);
                typed(v, "Notes.RTF", cx);
                let rich = v.chosen_format();
                v.message(PanelMsg::Choice(0, "md".into()), cx);
                v.message(PanelMsg::Save, cx);
                let held = (v.on_done.is_some(), v.confirm.is_none(), named(v, cx).0);
                v.message(PanelMsg::Choice(0, "txt".into()), cx);
                typed(v, "README", cx);
                v.message(PanelMsg::Save, cx);
                let _ = tx.send((opened, markdown, rich, held, v.confirm.clone()));
            },
        );
        let (opened, markdown, rich, held, confirm) = rx.try_recv().expect("the panel wasn't driven");
        assert_eq!(opened, ("Trip plan.txt".to_owned(), 0..9));
        assert_eq!(markdown, ("Trip plan.md".to_owned(), 0..9));
        assert_eq!(rich.as_deref(), Some("rtf"));
        assert_eq!(held, (true, true, "Notes.md".to_owned()), "Save went ahead while the note was being worked out");
        assert_eq!(confirm, Some((readme.clone(), files::Identity::at(&readme).unwrap(), false)));
        assert!(nodes.iter().any(|n| n.role == "Warning" && n.name.as_deref() == Some("Plain Text keeps only the text of this document.")), "{nodes:?}");
        // On a format whose note is being worked out, the note says so
        // and Save is off.
        let panel = formats(dir.path(), "Trip plan.txt");
        let checking = lint.tree_after(&window_options("Save As"), move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx), |v, cx| v.message(PanelMsg::Choice(0, "md".into()), cx));
        assert!(checking.iter().any(|n| n.name.as_deref() == Some("Checking what each format keeps…")), "{checking:?}");
        assert!(checking.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Save") && !n.enabled), "{checking:?}");
    });
}

/// An app's question before a save (`Verdict::Ask`) stands in for the
/// panel's fields as an alert card, read by agents as an Alert; a
/// change to the note shown (the document changed under it) puts it
/// away, and the fields come back. A refused name is said as an Error.
#[test]
fn a_save_panels_question_goes_when_its_document_changes() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-card-");
        std::fs::write(dir.path().join("Minutes.txt"), "there").unwrap();
        let panel = formats(dir.path(), "Minutes.txt").check(|path, _| match path.file_name().and_then(|n| n.to_str()) {
            Some("Minutes.txt") => Verdict::Ask(Card {
                title: "Replace “Minutes.txt”?".into(),
                detail: "Plain Text keeps only the text of this document.\n\nThe original file will be kept in this folder as “Minutes (original).txt”.".into(),
                warning: true,
                action: "Replace".into(),
                tag: "keep".into(),
            }),
            _ => Verdict::Refuse("“Elsewhere.txt” is a link to a file that isn’t there, so nothing was saved. Choose another name.".into()),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let asked = lint.tree_after(
            &window_options("Save As"),
            {
                let panel = panel.clone();
                move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx)
            },
            move |v, cx| {
                v.message(PanelMsg::Save, cx);
                let _ = tx.send(v.card.is_some());
            },
        );
        assert!(rx.try_recv().expect("the panel wasn't driven"), "no question asked");
        assert!(asked.iter().any(|n| n.role == "Alert" && n.name.as_deref().is_some_and(|n| n.contains("Replace “Minutes.txt”?"))), "{asked:?}");
        let (tx, rx) = std::sync::mpsc::channel();
        let changed = lint.tree_after(
            &window_options("Save As"),
            move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
            move |v, cx| {
                v.message(PanelMsg::Save, cx);
                let notes = ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Checking("Checking what each format keeps…".into()))).to_vec();
                v.message(PanelMsg::Notes(notes, v.panel.dir.clone()), cx);
                let gone = v.card.is_none();
                typed(v, "Elsewhere.txt", cx);
                v.message(PanelMsg::Notes(vec![("txt".to_owned(), Note::Keeps("Plain Text keeps everything in this document.".into()))], v.panel.dir.clone()), cx);
                v.message(PanelMsg::Save, cx);
                let _ = tx.send(gone);
            },
        );
        assert!(rx.try_recv().expect("the panel wasn't driven"), "the question stayed over a document that changed");
        assert!(!changed.iter().any(|n| n.role == "Alert"), "{changed:?}");
        assert!(changed.iter().any(|n| n.role == "Error" && n.name.as_deref().is_some_and(|n| n.contains("Elsewhere.txt"))), "{changed:?}");
    });
}

/// The Format pop-up's notes are for the folder they were worked out
/// for. In another folder, Save and a question's Replace wait for the
/// app's notes for that one, and the answer carries the note shown.
/// Before, Save answered at once under the last folder's notes, which
/// could say the header and footer would be kept where they couldn't.
#[test]
fn a_save_panel_waits_for_the_notes_of_its_folder() {
    let home = crate::test_dir::new("panel-notes-home-");
    let configure = |cmd: &mut std::process::Command| {
        cmd.current_dir(home.path());
    };
    in_home_with(home.path(), configure, || {
        let _lint = crate::lint::Lint::new();
        let dir = Path::new("/proc/self/cwd");
        let other = dir.join("Other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("Minutes.txt"), "there").unwrap();
        let visited = other.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let notes = |said: &str| ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Loses(said.to_owned().into()))).to_vec();
        let (here, there) = (notes("Here."), notes("There."));
        let panel = formats(dir, "Minutes.txt").notes(here);
        let window = crate::open_window(window_options("Save As"), move |cx| {
            PanelView::new(
                panel,
                Box::new(move |a| {
                    let _ = tx.send(a);
                }),
                cx,
            )
        });
        let path = other.join("Minutes.txt");
        window.update(move |v, cx| v.message(PanelMsg::GoTo(path), cx));
        crate::lint::until_drawn(&window, "the other folder", |v, _| v.resting());
        let state = drawn_panel(&window, move |v, cx| {
            v.message(PanelMsg::Save, cx);
            let waited = v.confirm.is_none() && v.on_done.is_some();
            v.message(PanelMsg::Notes(there, other), cx);
            v.message(PanelMsg::Save, cx);
            let asked = v.confirm.is_some();
            v.message(PanelMsg::Replace(true), cx);
            (waited, asked)
        });
        assert_eq!(state, (true, true), "Save went on under another folder's notes");
        let answer = rx.try_recv().expect("no answer");
        assert_eq!(answer.note, Some(Note::Loses("There.".into())));
        let deadline = std::time::Instant::now() + crate::lint::HANG_GUARD;
        while places::load().recent.first() != Some(&visited) {
            assert!(std::time::Instant::now() < deadline, "the navigation worker didn't write Places");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });
}

/// The name a click in the list or Go to File or Folder gives chooses
/// its format, as a typed one does, before Save decides. A question
/// goes when the format changes or the name becomes another, and a
/// double-click on another file is a new answer, never the yes to the
/// question up. A check's answer that comes after the name changed
/// changes nothing, and the question's Cancel gives the name the
/// keyboard back. Before, Plain Text stayed chosen over Report.rtf, the
/// question about A.rtf answered for A.md, and a double-click said
/// yes to a question about another file.
#[test]
fn a_save_panels_question_and_format_follow_the_name_chosen() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-chosen-");
        for name in ["A.rtf", "Report.rtf", "Notes.txt"] {
            std::fs::write(dir.path().join(name), "there").unwrap();
        }
        let keeps = ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Keeps("Keeps everything.".into()))).to_vec();
        let panel = formats(dir.path(), "A.txt").notes(keeps);
        let listing = read(dir.path(), &[]).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
        let answer = answered.clone();
        lint.tree_after(
            &window_options("Save As"),
            move |cx| {
                let answer = answer.clone();
                PanelView::new(panel.clone(), Box::new(move |a| *answer.lock().unwrap() = Some(a)), cx)
            },
            move |v, cx| {
                v.all = listing;
                v.refilter(cx);
                let row = |v: &PanelView, name: &str| v.items.iter().position(|it| it.name == name).expect(name);
                // A click on Report.rtf, from Plain Text.
                let report = row(v, "Report.rtf");
                v.list.state_mut().select(report);
                v.message(PanelMsg::Selected, cx);
                let clicked = v.chosen_format();
                // A question about A.rtf, then Markdown chosen.
                typed(v, "A.rtf", cx);
                v.message(PanelMsg::Save, cx);
                let asked = v.confirm.as_ref().map(|(p, _, _)| p.clone());
                v.message(PanelMsg::Choice(0, "md".into()), cx);
                let after_format = (v.confirm.is_none(), named(v, cx).0, v.on_done.is_some());
                // Asked again about A.rtf; a double-click on Notes.txt.
                typed(v, "A.rtf", cx);
                v.message(PanelMsg::Save, cx);
                let again = v.confirm.is_some();
                let notes = row(v, "Notes.txt");
                v.message(PanelMsg::Open(notes), cx);
                let confirm = v.confirm.as_ref().map(|(p, _, _)| p.clone());
                // An answer from a check that no longer answers (a
                // name since changed) changes nothing.
                let other = v.panel.dir.join("A.rtf");
                v.message(PanelMsg::Checked(u64::MAX, other, Checked::Free), cx);
                let kept = v.confirm.as_ref().map(|(p, _, _)| p.clone()) == confirm && v.on_done.is_some();
                // Its Cancel clicked (the button had the keyboard).
                v.list.focus(cx);
                v.message(PanelMsg::Replace(false), cx);
                let typing = kept && v.confirm.is_none() && v.name.as_ref().is_some_and(|f| f.is_focused(cx));
                let _ = tx.send((clicked, asked, after_format, again, v.chosen_format(), confirm, typing));
            },
        );
        let (clicked, asked, after_format, again, opened, confirm, typing) = rx.try_recv().expect("the panel wasn't driven");
        assert_eq!(clicked.as_deref(), Some("rtf"), "a name clicked in the list didn't choose its format");
        assert_eq!(asked, Some(dir.path().join("A.rtf")));
        assert_eq!(after_format, (true, "A.md".to_owned(), true), "the question about A.rtf outlived the format");
        assert!(again);
        assert_eq!(opened.as_deref(), Some("txt"));
        assert_eq!(confirm, Some(dir.path().join("Notes.txt")), "the double-click didn't ask about the file it opened");
        // (The window's close answers Cancelled, after the test.)
        assert!(!answered.lock().unwrap().as_ref().is_some_and(|a| matches!(a.result, PanelResult::Chosen(_))), "a double-click, or a stale check, answered the question about another file");
        assert!(typing, "the name didn't take the keyboard back from the question's Cancel, or a stale check changed the question");
    });
}

/// A file opened from the list with the keyboard there, whose name
/// the app's check refuses in favour of another (`Verdict::RefuseAs`),
/// gives the name field that other name, its stem selected, and the
/// keyboard, so Return saves the name proposed. Before, the keyboard
/// stayed in the list, where Return opened the refused file again
/// and typing searched the list.
#[test]
fn a_name_proposed_for_a_file_opened_from_the_list_takes_the_keyboard() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-propose-");
        std::fs::write(dir.path().join("Notes.rtf"), "{\\rtf1 Notes}").unwrap();
        let listing = read(dir.path(), &[]).unwrap();
        let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
        let answer = answered.clone();
        let panel = FilePanel::save(dir.path(), "Untitled.md").check(|path, _| match path.extension().and_then(|e| e.to_str()) {
            Some("rtf") => Verdict::RefuseAs("“Notes.rtf” wasn’t saved. Choose another name.".into(), "New\nNotes.md".into()),
            _ => Verdict::Go,
        });
        let (tx, rx) = std::sync::mpsc::channel();
        lint.tree_after(
            &window_options("Save As"),
            move |cx| {
                let answer = answer.clone();
                PanelView::new(panel.clone(), Box::new(move |a| *answer.lock().unwrap() = Some(a)), cx)
            },
            move |v, cx| {
                v.all = listing;
                v.refilter(cx);
                let notes = v.items.iter().position(|it| it.name == "Notes.rtf").expect("Notes.rtf listed");
                v.list.state_mut().select(notes);
                v.list.focus(cx);
                v.message(PanelMsg::Open(notes), cx);
                let proposed = (named(v, cx), v.refused.is_some(), v.name.as_ref().is_some_and(|f| f.is_focused(cx)));
                v.message(PanelMsg::Save, cx);
                let _ = tx.send(proposed);
            },
        );
        let (named, refused, typing) = rx.try_recv().expect("the panel wasn't driven");
        assert_eq!(named, ("New Notes.md".to_owned(), 0..9), "the name proposed, its stem selected");
        assert!(refused, "the refusal wasn't said");
        assert!(typing, "the keyboard stayed in the list");
        let chosen = answered.lock().unwrap().take().map(|a| a.result);
        assert!(matches!(&chosen, Some(PanelResult::Chosen(path)) if *path == dir.path().join("New\nNotes.md")), "{chosen:?}");
    });
}

/// Save on the name of what isn't a file asks nothing and answers
/// nothing: a folder (a link to one too), and a pipe, each say why in
/// the refused look, read by agents as an Error, and the name keeps
/// the keyboard. A folder chosen in the list while the question about
/// a file is up puts the question away, the name kept, and the answer
/// of the check it came from changes nothing. A question asked again
/// on a panel opened again, whose file has gone, isn't asked. Before,
/// a folder's name was asked about and then looped, and a folder
/// chosen left the question up.
#[test]
fn a_save_panel_refuses_a_name_that_isnt_a_files() {
    use std::os::unix::ffi::OsStrExt as _;
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-not-files-");
        let panel = FilePanel::save(dir.path(), "Untitled");
        let invalid = lint.tree_after(
            &window_options("Save As"),
            move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
            |v, cx| {
                typed(v, "Trip/notes.txt", cx);
                v.message(PanelMsg::Save, cx);
            },
        );
        assert!(invalid.iter().any(|n| n.role == "Error" && n.name.as_deref() == Some("A name can’t contain “/”.")));
        assert!(invalid.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Save") && !n.enabled));
        let gone = dir.path().join("Archive");
        std::fs::create_dir(&gone).unwrap();
        let (refused, answer) = driven(&mut lint, FilePanel::save(&gone, "Notes.txt"), move |v, cx| {
            std::fs::remove_dir(gone).unwrap();
            v.message(PanelMsg::Save, cx);
            vec![v.refused.is_some()]
        });
        assert_eq!(refused, [true]);
        assert!(answer.is_none());
        std::fs::create_dir(dir.path().join("Notes")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("Notes"), dir.path().join("Linked")).unwrap();
        std::fs::write(dir.path().join("A.txt"), "there").unwrap();
        let pipe = std::ffi::CString::new(dir.path().join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: a C string, alive for the call.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let listing = read(dir.path(), &[]).unwrap();
        let answered = std::sync::Arc::new(std::sync::Mutex::new(None));
        let answer = answered.clone();
        let panel = FilePanel::save(dir.path(), "Untitled");
        let (tx, rx) = std::sync::mpsc::channel();
        let refused = lint.tree_after(
            &window_options("Save As"),
            move |cx| {
                let answer = answer.clone();
                PanelView::new(panel.clone(), Box::new(move |a| *answer.lock().unwrap() = Some(a)), cx)
            },
            move |v, cx| {
                v.all = listing;
                v.refilter(cx);
                let mut said = Vec::new();
                for name in ["Notes", "Linked", "pipe"] {
                    typed(v, name, cx);
                    v.message(PanelMsg::Save, cx);
                    let reason = v.refused.as_ref().map(|why| why.to_string()).unwrap_or_default();
                    said.push((reason, v.confirm.is_none(), v.name.as_ref().is_some_and(|f| f.is_focused(cx))));
                }
                // The question about A.txt, then the folder chosen.
                typed(v, "A.txt", cx);
                v.message(PanelMsg::Save, cx);
                let (asked, check) = (v.confirm.is_some(), v.checks);
                let folder = v.items.iter().position(|it| it.name == "Notes").unwrap();
                v.list.state_mut().select(folder);
                v.message(PanelMsg::Selected, cx);
                v.message(PanelMsg::Checked(check, v.panel.dir.join("A.txt"), Checked::Exists(None)), cx);
                let after = (asked, v.confirm.is_none(), named(v, cx).0);
                // (The pipe's refusal again, for the tree to show.)
                typed(v, "pipe", cx);
                v.message(PanelMsg::Save, cx);
                let _ = tx.send((said, after));
            },
        );
        let (said, after) = rx.try_recv().expect("the panel wasn't driven");
        assert_eq!(
            said,
            [
                ("“Notes” is a folder. Choose another name, or open the folder to save in it.".to_owned(), true, true),
                ("“Linked” is a folder. Choose another name, or open the folder to save in it.".to_owned(), true, true),
                ("“pipe” isn’t a file, so it can’t be replaced. Choose another name.".to_owned(), true, true),
            ]
        );
        assert!(refused.iter().any(|n| n.role == "Error" && n.name.as_deref().is_some_and(|n| n.contains("“pipe” isn’t a file"))), "{refused:?}");
        assert_eq!(after, (true, true, "A.txt".to_owned()), "the question outlived the folder chosen, or the check before it asked again");
        assert!(answered.lock().unwrap().as_ref().is_none_or(|a| !matches!(a.result, PanelResult::Chosen(_))), "a name that isn't a file's was answered");
        // Opened again asking about a file that has gone since.
        let panel = FilePanel::save(dir.path(), "Gone.txt").asking_replace();
        let (tx, rx) = std::sync::mpsc::channel();
        lint.tree_after(
            &window_options("Save As"),
            move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
            move |v, _| {
                let _ = tx.send((v.confirm.is_none(), v.on_done.is_some()));
            },
        );
        assert_eq!(rx.try_recv().expect("the panel wasn't driven"), (true, true), "a question about a file that has gone was asked, or answered");
        // A refusal stands in for the reason the panel opened with,
        // until the name or the folder changes.
        let panel = FilePanel::save(dir.path(), "Notes").reason(Reason::Says("Opened with this reason.".into()));
        let inside = dir.path().join("Notes");
        let (tx, rx) = std::sync::mpsc::channel();
        let back = lint.tree_after(
            &window_options("Save As"),
            move |cx| PanelView::new(panel.clone(), Box::new(|_| {}), cx),
            move |v, cx| {
                v.message(PanelMsg::Save, cx);
                let refused = v.refused.is_some();
                typed(v, "Fresh.txt", cx);
                let renamed = v.refused.is_none();
                typed(v, "Notes", cx);
                v.message(PanelMsg::Save, cx);
                let again = v.refused.is_some();
                v.go(inside, false, cx);
                let _ = tx.send((refused, renamed, again, v.refused.is_none()));
            },
        );
        assert_eq!(rx.try_recv().expect("the panel wasn't driven"), (true, true, true, true), "a refusal outlived the name or the folder it was about");
        assert!(back.iter().any(|n| n.name.as_deref() == Some("Opened with this reason.")) && !back.iter().any(|n| n.role == "Error"), "{back:?}");
    });
}

/// `panel`'s view built and `drive` run on it: what `drive` read, and
/// the panel's answer, if it gave one before its window closed.
fn driven(_lint: &mut crate::lint::Lint, panel: FilePanel, drive: impl FnOnce(&mut PanelView, &mut Cx<PanelView>) -> Vec<bool> + Send + 'static) -> (Vec<bool>, Option<Answer>) {
    let (send, replies) = std::sync::mpsc::channel();
    let window = crate::open_window(window_options("Save As"), move |cx| {
        PanelView::new(
            panel,
            Box::new(move |a| {
                let _ = send.send(a);
            }),
            cx,
        )
    });
    crate::lint::until_drawn(&window, "the initial listing", |v, _| !v.loading);
    let read = drawn_panel(&window, drive);
    // A row action may run at the end of the next draw.
    crate::lint::settle(&window);
    let answer = replies.try_recv().ok();
    window.close();
    (read, answer)
}

/// Runs `run` in English with a private home and config directory.
fn in_home(home: &Path, run: impl FnOnce()) {
    in_home_with(home, |_| {}, run);
}

fn in_home_with(home: &Path, configure: impl FnOnce(&mut std::process::Command), run: impl FnOnce()) {
    let thread = std::thread::current();
    let setup = |cmd: &mut std::process::Command| {
        cmd.env("HOME", home).env("XDG_CONFIG_HOME", home.join(".config")).env("OLO_LANGUAGE", "en").env("LC_ALL", "en_US.UTF-8").env("TZ", "UTC");
        configure(cmd);
    };
    if crate::lint::own_program_with(thread.name().unwrap(), setup).is_none() {
        crate::words::set("en");
        run();
    }
}

#[test]
fn reopening_a_save_cannot_confirm_a_path_in_the_name_field() {
    let home = crate::test_dir::new("panel-reopen-");
    in_home_with(
        home.path(),
        |cmd| {
            cmd.env("XDG_RUNTIME_DIR", home.path()).env("TMPDIR", home.path());
        },
        || {
            let mut lint = crate::lint::Lint::new();
            let here = super::home();
            std::fs::create_dir(here.join("Other")).unwrap();
            let other = here.join("Other/Notes.txt");
            std::fs::write(&other, "theirs").unwrap();
            for name in [Path::new("Other/Notes.txt"), other.as_path()] {
                let panel = FilePanel::save(&here, name.as_os_str());
                for panel in [panel.clone().asking_replace(), panel.checking_again()] {
                    let (_, answer) = driven(&mut lint, panel, |v, cx| {
                        v.message(PanelMsg::Save, cx);
                        Vec::new()
                    });
                    assert!(answer.is_none(), "Return confirmed a file outside the shown folder: {answer:?}");
                }
            }
        },
    );
}

/// A Save panel opened again with a question about a name in a folder
/// that has gone opens in the home folder, and asks nothing there
/// until Save is pressed, its notes in or not (code review's finding
/// 12 on FIX 3). Before, it asked about the home folder's file of that
/// name, which the person never chose.
#[test]
fn a_save_panel_opened_again_in_a_folder_that_has_gone_asks_nothing() {
    let home = crate::test_dir::new("panel-home-");
    std::fs::write(home.path().join("Notes.txt"), "theirs").unwrap();
    in_home(home.path(), || {
        let _lint = crate::lint::Lint::new();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let notes = ["md", "rtf", "txt"].map(|id| (id.to_owned(), Note::Loses("Plain Text keeps only the text of this document.".into()))).to_vec();
        let card = Card { title: "Replace “Notes.txt”?".into(), detail: "The original file will be kept.".into(), warning: true, action: "Replace".into(), tag: "keep".into() };
        for check in [false, true] {
            std::fs::create_dir(home.join("work")).unwrap();
            let panel = formats(&home.join("work"), "Notes.txt").notes(notes.clone());
            let panel = match check {
                true => panel
                    .check({
                        let card = card.clone();
                        move |_, _| Verdict::Ask(card.clone())
                    })
                    .checking_again(),
                false => panel.asking_replace(),
            };
            // The folder disappears between the app asking and the panel opening.
            std::fs::remove_dir(home.join("work")).unwrap();
            let (notes, home) = (notes.clone(), home.clone());
            let window = crate::open_window(window_options("Save As"), move |cx| PanelView::new(panel, Box::new(|_| {}), cx));
            crate::lint::until_drawn(&window, "the replacement folder", |v, _| !v.loading);
            let read = drawn_panel(&window, move |v, cx| {
                let there = v.panel.dir.clone();
                v.message(PanelMsg::Notes(notes, there.clone()), cx);
                [there == home, v.card.is_none() && v.confirm.is_none() && v.checking_name.is_none() && v.on_done.is_some()]
            });
            window.close();
            assert_eq!(read, [true, true], "check: {check}: a question was asked about the home folder’s file");
        }
        assert_eq!(std::fs::read_to_string(home.join("Notes.txt")).unwrap(), "theirs");
    });
}

/// A Save panel opened again for the same save (`checking_again`)
/// asks about its name as it is then, once the notes of its folder are
/// in. Over the file there it shows the app's question, and Replace
/// says it answered the question the panel opened with
/// (`Answer::again`); after a Cancel, Save asks again and that Replace
/// doesn't say so. Over a name whose file has gone it asks and answers
/// nothing until Save is pressed; over a folder it gives the folder's
/// reason; and a name typed while it waits for the notes drops it. An
/// app's question is never shown over a name with no file. No row
/// chosen while it waits drops it too. A note changed while a check is
/// out on a worker leaves that check unanswered, even when its answer
/// comes late, and a panel opened again asks once the notes are ready
/// again. A folder chosen while it waits leaves the panel at rest only
/// once that folder is listed. Before, a panel opened again put up a card made before it
/// opened, whatever was at the name then, an answer didn't say which
/// question it answered, a late answer put up a question made for the
/// note before, and a folder chosen told the panel at rest with the
/// old folder's listing.
#[test]
fn a_save_panel_opened_again_asks_about_what_is_there_now() {
    crate::test_language::in_language("en", || {
        let mut lint = crate::lint::Lint::new();
        let dir = crate::test_dir::new("panel-again-");
        let minutes = dir.path().join("Minutes.txt");
        std::fs::write(&minutes, "there").unwrap();
        let card = Card {
            title: "Replace “Minutes.txt”?".into(),
            detail: "The original file will be kept in this folder as “Minutes (original).txt”.".into(),
            warning: true,
            action: "Replace".into(),
            tag: "keep".into(),
        };
        let notes = |note: fn(SharedString) -> Note| ["md", "rtf", "txt"].map(|id| (id.to_owned(), note("Plain Text keeps only the text of this document.".into()))).to_vec();
        let again = |notes: Vec<(String, Note)>| {
            let card = card.clone();
            formats(dir.path(), "Minutes.txt").notes(notes).check(move |_, _| Verdict::Ask(card.clone())).checking_again()
        };
        let up = |v: &PanelView, asked: bool| v.card.as_ref().is_some_and(|(_, _, again)| *again == asked);
        // Replace on the question it opened with, and on one Save asked.
        let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, cx| {
            let read = vec![up(v, true)];
            v.message(PanelMsg::Replace(true), cx);
            read
        });
        let answer = answer.expect("no answer");
        assert_eq!((read, answer.card.as_deref(), answer.again), (vec![true], Some("keep"), true));
        let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, cx| {
            v.message(PanelMsg::Replace(false), cx);
            v.message(PanelMsg::Save, cx);
            let read = vec![up(v, false)];
            v.message(PanelMsg::Replace(true), cx);
            read
        });
        let answer = answer.expect("no answer");
        assert_eq!((read, answer.card.as_deref(), answer.again), (vec![true], Some("keep"), false), "a question Save asked was answered as the one the panel opened with");
        // The question waits for the notes, and a name typed meanwhile
        // drops it.
        let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
            let waited = v.card.is_none();
            v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
            vec![waited, up(v, true)]
        });
        assert_eq!(read, [true, true], "the question was asked before the notes were in");
        let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
            typed(v, "Other.txt", cx);
            typed(v, "Minutes.txt", cx);
            v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
            vec![v.card.is_none(), v.checking_name.is_none()]
        });
        assert_eq!(read, [true, true], "a question outlived the name typed while it waited");
        // No row chosen while it waits: dropped too.
        let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
            let none = v.list.state().single().is_none();
            v.message(PanelMsg::Selected, cx);
            v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
            vec![none, v.card.is_none(), v.checking_name.is_none()]
        });
        assert_eq!(read, [true, true, true], "a question outlived the row chosen while it waited");
        // The note changed while its check is still out on a worker:
        // that check no longer answers, even late, and the panel is at
        // rest only once the worker is back. (A worker still out with
        // an older check makes Save's wait for it.)
        let held = card.clone();
        let (read, _) = driven(&mut lint, formats(dir.path(), "Minutes.txt").notes(notes(Note::Loses)).check(move |_, _| Verdict::Ask(held.clone())), {
            let (card, minutes) = (card.clone(), minutes.clone());
            move |v, cx| {
                // Only the Save check is held in this fixture.
                v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(Vec::new())), cx);
                v.worker = Some(0);
                v.message(PanelMsg::Save, cx);
                let asked = v.checking_name;
                v.message(PanelMsg::Notes(notes(Note::Checking), v.panel.dir.clone()), cx);
                let rested = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let told = rested.clone();
                v.at_rest(Box::new(move || told.store(true, std::sync::atomic::Ordering::Relaxed)));
                let early = rested.load(std::sync::atomic::Ordering::Relaxed);
                v.message(PanelMsg::Checked(0, minutes.clone(), Checked::Exists(None)), cx);
                let back = rested.load(std::sync::atomic::Ordering::Relaxed);
                if let Some(asked) = asked {
                    v.message(PanelMsg::Checked(asked, minutes, Checked::Asked(card)), cx);
                }
                vec![asked.is_some(), !early, back, v.card.is_none() && v.confirm.is_none()]
            }
        });
        assert_eq!(read, [true, true, true, true], "a check under way answered after its note changed, or the panel rested before its worker was back");
        // So in a panel opened again: it asks once the notes are ready
        // again, and the question is still the one it opened with.
        let (read, _) = driven(&mut lint, again(notes(Note::Checking)), {
            let (card, minutes) = (card.clone(), minutes.clone());
            move |v, cx| {
                v.worker = Some(0);
                v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                let asked = v.checking_name;
                v.message(PanelMsg::Notes(notes(Note::Checking), v.panel.dir.clone()), cx);
                v.message(PanelMsg::Checked(0, minutes.clone(), Checked::Exists(None)), cx);
                if let Some(asked) = asked {
                    v.message(PanelMsg::Checked(asked, minutes, Checked::Asked(card)), cx);
                }
                let none = v.card.is_none();
                v.message(PanelMsg::Notes(notes(Note::Loses), v.panel.dir.clone()), cx);
                vec![asked.is_some(), none, up(v, true)]
            }
        });
        assert_eq!(read, [true, true, true], "a panel opened again lost its question to a note changed under its check");
        // Another folder chosen while it waits for its notes: the
        // panel is at rest only once that folder is listed.
        let sub = dir.path().join("Archive");
        std::fs::create_dir_all(&sub).unwrap();
        let (read, _) = driven(&mut lint, again(notes(Note::Checking)), move |v, cx| {
            v.message(PanelMsg::Listed(v.visit, v.panel.dir.clone(), Ok(Vec::new())), cx);
            let rested = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let told = rested.clone();
            v.at_rest(Box::new(move || told.store(true, std::sync::atomic::Ordering::Relaxed)));
            let waited = !rested.load(std::sync::atomic::Ordering::Relaxed);
            let left = v.panel.dir.clone();
            let left_request = v.visit;
            v.go(sub.clone(), false, cx);
            let moved = !rested.load(std::sync::atomic::Ordering::Relaxed);
            v.message(PanelMsg::Listed(left_request, left, Ok(Vec::new())), cx);
            let old = !rested.load(std::sync::atomic::Ordering::Relaxed);
            v.message(PanelMsg::Listed(v.visit, sub, Ok(Vec::new())), cx);
            vec![waited, moved, old, rested.load(std::sync::atomic::Ordering::Relaxed)]
        });
        assert_eq!(read, [true, true, true, true], "the panel was at rest before the folder it went to was listed");
        // The file gone: nothing asked or answered until Save.
        std::fs::remove_file(&minutes).unwrap();
        let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, cx| {
            let read = vec![v.card.is_none(), v.on_done.is_some()];
            v.message(PanelMsg::Save, cx);
            read
        });
        let answer = answer.expect("Save didn't answer");
        assert_eq!(read, [true, true], "a question about a file that has gone was asked, or answered");
        assert_eq!((answer.result, answer.card, answer.again), (PanelResult::Chosen(minutes.clone()), None, false));
        // A folder there: its reason, never the app's question.
        std::fs::create_dir(&minutes).unwrap();
        let (read, answer) = driven(&mut lint, again(notes(Note::Loses)), move |v, _| {
            vec![v.card.is_none(), v.refused.as_ref().is_some_and(|why| why.as_ref() == "“Minutes.txt” is a folder. Choose another name, or open the folder to save in it.")]
        });
        assert_eq!(read, [true, true], "the app's question was shown over a folder");
        assert!(answer.is_none());
    });
}
