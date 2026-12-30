use super::*;

fn markdown() -> (tempfile::TempDir, PathBuf, WindowHandle<DocView>) {
    let dir = crate::test_dir::new("se-export-");
    let path = dir.path().join("Agenda.md");
    std::fs::write(&path, "Agenda").unwrap();
    let window = open(Some(&path));
    settled(&window, "opened the document to export");
    (dir, path, window)
}

#[test]
fn an_export_proposes_its_own_extension_before_writing() {
    let Some(_lint) = panel_lint() else { return };
    let (dir, _, window) = markdown();
    let panel = on(&window, |d, cx| {
        d.ask_panel(Purpose::Export(Format::Html), cx);
        file_panel(d)
    });
    let wrong = dir.path().join("Minutes.docx");
    to_panel(&window, &panel, file_panel::PanelMsg::GoTo(wrong.clone()));
    to_panel(&window, &panel, file_panel::PanelMsg::Save);
    settled(&window, "the export name check");
    assert!(!wrong.exists(), "HTML was written under a Word name");
    assert!(shows_value("Minutes.html"), "{:?}", values());
    to_panel(&window, &panel, file_panel::PanelMsg::Save);
    settled(&window, "the export with the corrected extension");
    assert!(text_in(&dir.path().join("Minutes.html")).contains("<p>Agenda</p>"));
    close_what_is_left();
}

#[test]
fn an_export_rechecks_the_file_after_another_window_saves() {
    let Some(_lint) = panel_lint() else { return };
    let (_dir, path, window) = markdown();
    let other = open(Some(&path));
    settled(&other, "the document in the second window");
    let release = hold_next(&window);
    let panel = on(&window, |d, cx| {
        d.ask_panel(Purpose::Export(Format::Markdown), cx);
        file_panel(d)
    });
    choose(&panel);
    ended(&panel, "the name accepted for replacement");
    assert!(on(&window, |d, _| matches!(d.work, Work::Exporting { .. })));
    on(&other, |d, cx| {
        typed(d, " revised");
        assert!(d.command("save", cx));
    });
    settled(&other, "Save in the other window");
    assert_eq!(text_in(&path), "Agenda revised");
    released(&window, release, "the export after the other window saved");
    assert_eq!(text_in(&path), "Agenda revised");
    assert!(says(&olo_kit::tr!("“{}” changed outside this window.", "Agenda.md")), "{:?}", said());
    close_what_is_left();
}

#[test]
fn an_upgrade_waits_for_export_errors_while_the_writer_finishes() {
    let Some(_lint) = panel_lint() else { return };
    let (dir, _, window) = markdown();
    let release = hold_next(&window);
    let failed = dir.path().join("absent").join("First.md");
    let busy = dir.path().join("Second.md");
    let shared = on(&window, move |d, cx| {
        d.chosen(Purpose::Export(Format::Markdown), Some(failed), cx);
        d.shared.set_upgrading(true);
        d.chosen(Purpose::Export(Format::Markdown), Some(busy), cx);
        d.shared.clone()
    });
    released(&window, release, "the export to a missing folder");
    on(&window, |_, _| {});
    assert!(!shared.upgrade_pending(true), "the writer hasn't finished");
    assert!(shared.upgrade_pending(false), "an upgrade could hide both errors");
    super::save_all_acts::press_in_alert_saying("First.md".into(), tr("OK"));
    assert!(shared.upgrade_pending(false), "an upgrade could hide the busy refusal");
    super::save_all_acts::press_in_alert_saying("Second.md".into(), tr("OK"));
    wait_for_upgrade(&shared, "acknowledged errors still hold the upgrade");
    close_what_is_left();
}

#[test]
fn an_export_panel_cannot_write_while_this_window_is_saving() {
    let _lint = olo_kit::lint::Lint::new();
    let (_dir, path, window) = markdown();
    let release = hold_next(&window);
    let destination = path.clone();
    let export_enabled = on(&window, move |d, cx| {
        typed(d, " draft");
        assert!(d.command("save", cx));
        let enabled = d.may_run("export:html");
        d.chosen(Purpose::Export(Format::Html), Some(destination), cx);
        enabled
    });
    assert!(!export_enabled, "Export could write a path while this window was saving it");
    released(&window, release, "the save during Export");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Agenda draft");
    assert!(!on(&window, |d, _| d.shared.upgrade_pending(false)), "the busy export refusal still holds the upgrade");
    close_what_is_left();
}

#[test]
fn an_active_export_refuses_a_save_as_answer() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, path, window) = markdown();
    let copy = dir.path().join("Export.md");
    let save_as = dir.path().join("Save As.md");
    let release = hold_next(&window);
    let (exported, named) = (copy.clone(), save_as.clone());
    let commands = on(&window, move |d, cx| {
        typed(d, " to export");
        d.chosen(Purpose::Export(Format::Markdown), Some(exported), cx);
        let commands = ["save", "save-as", "revert", "export:html"].map(|command| d.may_run(command));
        typed(d, " after starting");
        d.chosen(Purpose::SaveAs(After::Nothing), Some(named), cx);
        commands
    });
    assert_eq!(commands, [false; 4], "a command could start beside an export");
    released(&window, release, "the export during Save As");
    assert!(!save_as.exists(), "the name chosen during Export was written");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "Agenda to export");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "Agenda");
    assert!(on(&window, |d, _| d.doc.edited() && d.doc.text() == "Agenda to export after starting"), "Export discarded or marked edits saved");
    close_what_is_left();
}

#[test]
fn a_confirmed_revert_waits_for_export() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, _, window) = markdown();
    let copy = dir.path().join("Export.md");
    let release = hold_next(&window);
    let destination = copy.clone();
    let reading = on(&window, move |d, cx| {
        typed(d, " draft");
        let asked = d.revert_token();
        d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx);
        d.revert_confirmed(asked, cx);
        d.loading()
    });
    assert!(!reading, "the window started to revert while the export was held");
    released(&window, release, "the export before a confirmed Revert");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "Agenda draft");
    assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Agenda");
    window.close();
}

#[test]
fn an_on_disk_change_waits_for_export() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, path, window) = markdown();
    let copy = dir.path().join("Export.md");
    let release = hold_next(&window);
    let destination = copy.clone();
    on(&window, move |d, cx| d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx));
    std::fs::write(&path, "Revised agenda").unwrap();
    let reading = on(&window, move |d, cx| {
        d.handle(DocMsg::OnDisk(vec![path]), cx);
        d.loading()
    });
    assert!(!reading, "the window read its changed file while the export was held");
    released(&window, release, "the export before the file changed on disk");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "Agenda");
    assert_eq!(on(&window, |d, _| d.doc.text().to_owned()), "Revised agenda");
    window.close();
}

#[test]
fn an_export_holds_close_and_upgrade_until_the_file_is_written() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, _, window) = markdown();
    let copy = dir.path().join("Export.md");
    let release = hold_next(&window);
    let destination = copy.clone();
    let (shared, closed_now) = on(&window, move |d, cx| {
        d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx);
        (d.shared.clone(), d.close_requested(cx))
    });
    let busy = || shared.upgrade_pending(false);
    assert_eq!((closed_now, busy(), copy.exists()), (false, true, false), "the window or an upgrade could leave over a held export");
    release.send(()).unwrap();
    ended(&window, "the window closing after Export");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "Agenda");
    assert!(!busy(), "the upgrade was still held after Export");
}

#[test]
fn an_upgrade_admits_no_new_saves_and_a_failed_restart_restores_save() {
    let Some(_lint) = panel_lint() else { return };
    let (_dir, path, window) = markdown();
    on(&window, |d, cx| {
        typed(d, " revised");
        d.shared.set_upgrading(true);
        d.save(None, After::Nothing, cx);
    });
    settled(&window, "a save requested after the upgrade checked for writers");
    assert_eq!(text_in(&path), "Agenda");
    assert!(on(&window, |d, _| d.doc.edited() && !d.may_run("save") && !d.may_run("save-as")));
    super::save_all_acts::press_in_alert_saying(tr("StyledEdit is about to restart. Save again after it restarts.").into(), tr("OK"));
    on(&window, |d, cx| {
        d.shared.set_upgrading(false);
        assert!(d.command("save", cx));
    });
    settled(&window, "Save after a refused restart");
    assert_eq!(text_in(&path), "Agenda revised");
    close_what_is_left();
}

#[test]
fn an_export_panel_answer_is_refused_once_an_upgrade_can_start() {
    let Some(_lint) = panel_lint() else { return };
    let (dir, _, window) = markdown();
    let copy = dir.path().join("Upgrade export.md");
    let destination = copy.clone();
    let enabled = on(&window, move |d, cx| {
        d.shared.set_upgrading(true);
        let enabled = d.may_run("export:md");
        d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx);
        enabled
    });
    settled(&window, "handling the export panel answer");
    assert!(!enabled && !copy.exists(), "an export could begin after upgrade admission closed");
    assert!(says("StyledEdit is about to restart for an upgrade, so nothing was exported. Export again after it restarts."), "the rejected panel answer had the wrong reason: {:?}", said());
    on(&window, |d, _| {
        d.shared.set_upgrading(false);
        assert!(d.may_run("export:md"));
    });
    close_what_is_left();
}

#[test]
fn an_upgrade_waits_for_its_export_refusal_to_be_put_away() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, _, window) = markdown();
    let copy = dir.path().join("Upgrade export.md");
    let (shared, writer) = on(&window, move |d, cx| {
        let writer = d.shared.export_guard(d.shared.reserve_export()).ok().expect("a writer admitted before the upgrade");
        d.shared.set_upgrading(true);
        d.chosen(Purpose::Export(Format::Markdown), Some(copy), cx);
        (d.shared.clone(), writer)
    });
    assert!(shared.upgrade_pending(true), "a lost compositor must still wait for disk work");
    drop(writer);
    assert!(shared.upgrade_pending(false), "the upgrade could sweep away its unread export refusal");
    assert!(!shared.upgrade_pending(true), "reload could wait for input from a lost compositor");
    super::save_all_acts::press_in_alert_saying("Upgrade export.md".to_owned(), "OK");
    wait_for_upgrade(&shared, "the acknowledged refusal still holds the upgrade");
    close_what_is_left();
}

#[test]
fn an_upgrade_waits_for_an_export_answer_queued_on_the_document() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, _, window) = markdown();
    let (panel, shared) = on(&window, |d, cx| {
        d.ask_panel(Purpose::Export(Format::Html), cx);
        (file_panel(d), d.shared.clone())
    });
    let resume = paused(&window);
    panel.messenger().send(file_panel::PanelMsg::Save);
    ended(&panel, "the accepted Export panel while the document is stopped");
    let queued_before_upgrade = shared.upgrade_pending(false);
    shared.set_upgrading(true);
    let queued_during_upgrade = shared.upgrade_pending(false);
    let holds_reload = shared.upgrade_pending(true);
    resume.send(()).unwrap();
    settled(&window, "the queued export answer");
    let alert_holds_upgrade = shared.upgrade_pending(false);
    super::save_all_acts::press_in_alert_saying("Agenda.html".to_owned(), "OK");
    wait_for_upgrade(&shared, "the acknowledged export refusal still holds the upgrade");

    assert!(!dir.path().join("Agenda.html").exists());
    assert!(queued_before_upgrade && queued_during_upgrade, "the queued panel answer did not hold the upgrade");
    assert!(alert_holds_upgrade, "the queued answer lost its hold when the refusal appeared");
    assert!(!holds_reload, "a queued answer prevented reconnection after compositor loss");
    close_what_is_left();
}

#[test]
fn a_queued_export_transfers_its_upgrade_hold_to_the_writer() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, _, window) = markdown();
    let release = hold_next(&window);
    let (panel, shared) = on(&window, |d, cx| {
        d.ask_panel(Purpose::Export(Format::Html), cx);
        (file_panel(d), d.shared.clone())
    });
    let resume = paused(&window);
    panel.messenger().send(file_panel::PanelMsg::Save);
    ended(&panel, "the accepted Export panel while the document is stopped");
    let queued = shared.upgrade_pending(false);
    resume.send(()).unwrap();
    on(&window, |_, _| {});
    let writing = shared.upgrade_pending(true);
    released(&window, release, "the writer taking the queued export");

    assert!(queued && writing, "the export lacked a hold while it was queued or writing");
    wait_for_upgrade(&shared, "the completed export still holds the upgrade");
    assert!(std::fs::read_to_string(dir.path().join("Agenda.html")).unwrap().contains("Agenda"));
    close_what_is_left();
}

#[test]
fn an_upgrade_can_proceed_if_its_refusal_alert_cannot_open() {
    let _lint = olo_kit::lint::Lint::new();
    let (dir, _, window) = markdown();
    let copy = dir.path().join("Upgrade export.md");
    olo_kit::refuse_headless_window("StyledEdit");
    let shared = on(&window, move |d, cx| {
        d.shared.set_upgrading(true);
        d.chosen(Purpose::Export(Format::Markdown), Some(copy), cx);
        d.shared.clone()
    });
    wait_for_upgrade(&shared, "the alert that could not open still holds the upgrade");
    close_what_is_left();
}

fn wait_for_upgrade(shared: &Shared, blocked: &str) {
    let until = std::time::Instant::now() + olo_kit::lint::DRAWN_GUARD;
    while shared.upgrade_pending(false) {
        assert!(std::time::Instant::now() < until, "{blocked}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_rich_export_keeps_the_previous_copy_when_a_picture_is_unreadable() {
    let Some(_lint) = panel_lint() else { return };
    let dir = crate::test_dir::new("se-export-");
    let missing = dir.path().join("Logo.png");
    for (format, name) in [(Format::Word, "Report.docx"), (Format::OpenDocument, "Report.odt"), (Format::Rtf, "Report.rtf")] {
        let window = open(None);
        let path = dir.path().join(name);
        std::fs::write(&path, "Previous copy").unwrap();
        let (logo, destination) = (missing.clone(), path.clone());
        on(&window, move |d, cx| {
            d.reset(with_pictures(logo.to_str().unwrap(), PRINTER), 0..0);
            d.chosen(Purpose::Export(format), Some(destination), cx);
        });
        settled(&window, "export with a missing picture in a table");
        assert!(std::fs::read(&path).unwrap() == b"Previous copy", "{name} was replaced without its logo");
        let reason = olo_kit::tr!("The picture “{}” can’t be read.", "Logo.png");
        assert!(says(&olo_kit::tr!("“{}” couldn’t be written.", name)) && says(&reason), "{:?}", said());
        window.close();
    }
    close_what_is_left();
}

#[test]
fn a_rich_export_reports_a_missing_local_picture_in_markdown() {
    let Some(_lint) = panel_lint() else { return };
    let (dir, _, window) = markdown();
    let path = dir.path().join("Minutes.docx");
    let destination = path.clone();
    on(&window, move |d, cx| {
        typed(d, "\n\n![Map](Meeting%20room.png)");
        d.chosen(Purpose::Export(Format::Word), Some(destination), cx);
    });
    settled(&window, "export with a missing local picture");
    assert!(!path.exists(), "Word export omitted the map");
    assert!(says(&olo_kit::tr!("The picture “{}” can’t be read.", "Meeting room.png")), "{:?}", said());
    close_what_is_left();
}

#[test]
fn an_export_to_a_pipe_fails_without_waiting_for_a_reader() {
    use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _, symlink};

    let Some(_lint) = panel_lint() else { return };
    let (dir, _, window) = markdown();
    let name = "Pipe export.md";
    let copy = dir.path().join(name);
    let destination = copy.clone();
    let release = hold_next(&window);
    let (done, finished) = mpsc::channel();
    let shared = on(&window, move |d, cx| {
        d.chosen(Purpose::Export(Format::Markdown), Some(destination), cx);
        d.at_rest.push(done);
        d.shared.clone()
    });
    let path = std::ffi::CString::new(copy.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: path is a NUL-terminated name in the test's private folder.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    release.send(()).unwrap();

    if finished.recv_timeout(Duration::from_secs(3)).is_err() {
        // Release an old writer before failing the control.
        let _reader = std::fs::File::options().read(true).custom_flags(libc::O_NONBLOCK).open(&copy).unwrap();
        finished.recv_timeout(HANG_GUARD).expect("pipe writer did not finish after a reader opened it");
        close_what_is_left();
        panic!("the export waited for a pipe reader");
    }
    assert!(std::fs::symlink_metadata(&copy).unwrap().file_type().is_fifo());
    assert!(says(name), "the failed export had no alert");
    assert!(on(&window, |d, _| d.may_run("export:md")));
    assert!(!shared.upgrade_pending(false), "the failed export still holds upgrade");

    let regular = dir.path().join("Regular.md");
    let alias = dir.path().join("Alias.md");
    std::fs::write(&regular, "A longer previous copy").unwrap();
    symlink(&regular, &alias).unwrap();
    let destination = alias.clone();
    let replacing = file_panel::replacing(&alias);
    on(&window, move |d, cx| d.export(destination, Format::Markdown, replacing, d.shared.reserve_export(), cx));
    settled(&window, "overwriting a regular file through its link");
    assert!(std::fs::symlink_metadata(alias).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(regular).unwrap(), "Agenda");
    close_what_is_left();
}

fn long_document() -> (tempfile::TempDir, PathBuf, WindowHandle<DocView>) {
    let dir = crate::test_dir::new("se-pdf-");
    let path = dir.path().join("Agenda.txt");
    let text = (1..=400).map(|i| format!("Line {i} of the agenda\n")).collect::<String>();
    std::fs::write(&path, text).unwrap();
    let window = open(Some(&path));
    settled(&window, "opened the document to print");
    let pdf = path.with_extension("pdf");
    (dir, pdf, window)
}

fn print_panel(window: &WindowHandle<DocView>, paper: olo_print::Paper, range: (u32, u32)) -> WindowHandle<file_panel::PanelView> {
    on(window, move |d, cx| {
        d.print_chosen(d.print_for(), Some(olo_print::panel::Choice { printer: None, copies: 1, pages: Some(range), paper }), cx);
        file_panel(d)
    })
}

fn file_panel(d: &DocView) -> WindowHandle<file_panel::PanelView> {
    let PanelWindow::File(window) = &d.panels.last().expect("the file panel").window else { panic!("expected the file panel") };
    window.clone()
}

fn write_pdf(window: &WindowHandle<DocView>, panel: &WindowHandle<file_panel::PanelView>, path: &Path) -> Vec<(f32, f32)> {
    panel.messenger().send(file_panel::PanelMsg::Save);
    ended(panel, "the PDF file panel confirming its name");
    settled(window, "the PDF export");
    let pdf = lopdf::Document::load(path).expect("a readable exported PDF");
    pdf.get_pages()
        .into_values()
        .map(|id| {
            let mut dictionary = pdf.get_dictionary(id).unwrap();
            let media = loop {
                if let Ok(media) = dictionary.get(b"MediaBox") {
                    break media.as_array().unwrap();
                }
                let parent = dictionary.get(b"Parent").expect("a PDF page needs a MediaBox").as_reference().unwrap();
                dictionary = pdf.get_dictionary(parent).unwrap();
            };
            (media[2].as_float().unwrap() - media[0].as_float().unwrap(), media[3].as_float().unwrap() - media[1].as_float().unwrap())
        })
        .collect()
}

#[test]
fn print_refuses_a_document_being_read() {
    let Some(_lint) = panel_lint() else { return };
    let (_dir, path, window) = markdown();
    let release = hold_next(&window);
    let waiting = on(&window, move |d, cx| {
        let choice = olo_print::panel::Choice { printer: None, copies: 1, pages: None, paper: olo_print::PAPERS[3] };
        let target = d.print_for();
        d.load(path, cx);
        d.print_chosen(target, Some(choice), cx);
        (d.may_run("print"), d.panels.len())
    });
    released(&window, release, "the file read while Print answered");
    assert_eq!(waiting, (false, 0), "Print was available or asked for a PDF name while reading");
    assert!(on(&window, |d, _| d.may_run("print")));
    assert!(says(tr("StyledEdit is still reading this document. Wait for it to finish, then print again.")), "{:?}", said());
    close_what_is_left();
}

#[test]
fn a_pdf_chosen_after_a_reread_does_not_print_the_new_document() {
    let Some(_lint) = panel_lint() else { return };
    let (_dir, path, window) = markdown();
    let pdf = path.with_extension("pdf");
    let panel = print_panel(&window, olo_print::PAPERS[3], (1, 1));
    std::fs::write(&path, "Revised agenda").unwrap();
    on(&window, move |d, cx| d.load(path, cx));
    settled(&window, "the reread with the PDF panel open");
    panel.messenger().send(file_panel::PanelMsg::Save);
    ended(&panel, "choosing the PDF name after the reread");
    settled(&window, "the stale Print answer");
    assert!(!pdf.exists(), "the PDF contains a different document");
    assert!(says(tr("The document changed while the Print panel was open. Check the document and print again.")), "{:?}", said());
    assert!(!on(&window, |d, _| d.shared.upgrade_pending(false)), "the refused PDF still holds the upgrade");
    close_what_is_left();
}

#[test]
fn a_cancelled_print_to_pdf_leaves_the_next_export_at_its_defaults() {
    let _lint = olo_kit::lint::Lint::new();
    let (_dir, pdf, window) = long_document();
    let panel = print_panel(&window, olo_print::PAPERS[3], (2, 2));
    panel.messenger().send(file_panel::PanelMsg::Cancel);
    ended(&panel, "cancelling Print to PDF");
    assert!(!on(&window, |d, _| d.shared.upgrade_pending(false)), "the cancelled PDF panel still holds the upgrade");
    let direct = on(&window, |d, cx| {
        assert!(d.command("export:pdf", cx));
        file_panel(d)
    });
    let pages = write_pdf(&window, &direct, &pdf);
    let paper = olo_print::local_paper();
    assert!(pages.len() > 2, "the cancelled Print range carried over: {pages:?}");
    assert!(pages.iter().all(|&(w, h)| (w - paper.width).abs() < 0.1 && (h - paper.height).abs() < 0.1), "the cancelled Print paper carried over: {pages:?}");
    window.close();
}

#[test]
fn two_pdf_panels_keep_their_own_paper_and_pages() {
    let _lint = olo_kit::lint::Lint::new();
    let (_dir, pdf, window) = long_document();
    let (first, second) = (olo_print::PAPERS[3], olo_print::PAPERS[4]);
    let a = print_panel(&window, first, (1, 1));
    let b = print_panel(&window, second, (2, 3));
    let b_pages = write_pdf(&window, &b, &pdf);
    std::fs::remove_file(&pdf).unwrap();
    let a_pages = write_pdf(&window, &a, &pdf);
    assert_eq!((a_pages.len(), b_pages.len()), (1, 2));
    for (pages, paper) in [(a_pages, first), (b_pages, second)] {
        assert!(pages.iter().all(|&(w, h)| (w - paper.width).abs() < 0.1 && (h - paper.height).abs() < 0.1), "the panel's paper changed: {pages:?}");
    }
    window.close();
}
