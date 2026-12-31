//! Shared DiskBackup UI widgets and tab pages.
//!
//! Used by both `apps/diskbackup` (Olo DiskBackup desktop app) and
//! `crates/rex-panels` / `apps/preferences` (Preferences ▸ Olo Rex Client ▸
//! Hosts ▸ `<host>` ▸ Backups).

use std::rc::Rc;

use olo_diskbackup::exclude::GROUPS;
use olo_kit::{
    Child, ClickEvent, Cx, Element, IntoElement as _, ParentElement as _, SharedString, Styled as _, WindowCx, canvas, div, icons, metrics as m, px, style, theme, tip,
    widgets::{self, BBox, Button, CheckBox, Column, ColumnListView, ListModel, MenuField, RadioButton, StatusBar, StringView, TextControl, TextField, Tone},
};
use olo_protocol::diskbackup::{Check, Doing, Priority, Progress, Settings, SnapshotInfo, Stage, State, Target, Unfinished};

use crate::{
    model::{BackupAct, BackupMode, DriveChoices, Where},
    words::{
        DAILY, EVERY, HOURLY, MONTHLY, SPEEDS, WEEKLY, ago, busy_with, capital, check_cell, check_words, clock, count, counted, folder_name, headline, keep_words, now, size, speed_label, tilde, took,
        unfinished_words,
    },
};

/// Shared callback invoked by widgets when a backup action is triggered.
pub type OnAct = Rc<dyn Fn(&BackupAct, &mut WindowCx)>;

/// The header's picture on Desktop, points.
pub const ICON: f32 = 48.0;
/// Compact header icon in Rex's Host Backups tab, points.
pub const COMPACT_ICON: f32 = 36.0;
/// From the welcome's picture to its words so they align with the boxes' words below.
pub const HERO_GAP: f32 = m::BOX_INSET + 32.0 + m::SPACING - ICON;
const _: () = assert!(HERO_GAP >= m::LABEL_GAP);
/// Narrower than this, desktop welcome's two boxes stack vertically.
pub const CHOICES_SIDE_BY_SIDE: f32 = 480.0;
/// Welcome heading size when `TITLE_SIZE` would wrap on a single line.
pub const HEADING_NARROW: f32 = 20.0;
/// Standard label column divider width, points.
pub const DIVIDER: f32 = 140.0;

/// Welcome heading size: `TITLE_SIZE` when `wide` fits `room`, else smaller.
pub fn welcome_heading_size(wide: f32, room: f32) -> f32 {
    if wide <= room { style::TITLE_SIZE } else { HEADING_NARROW }
}

/// Crisp bitmap icon `name` at `size` points square.
pub fn picture(name: &'static str, size: f32) -> Element {
    canvas(move |g, b| {
        let at = style::snap_centred(g, b.center(), size, size);
        icons::paint(g, at, name);
    })
    .paint_key(style::key((name, size.to_bits())))
    .w(px(size))
    .h(px(size))
    .flex_shrink_0()
}

/// Attention banner with failure mark, message, and action button.
pub fn notice(text: impl Into<SharedString>, button: Button) -> Element {
    const MARK: f32 = 16.0;
    let back = canvas(|g, b| widgets::banner_back(g, b, Some(Tone::Failure), &theme::palette())).paint_key(style::key("notice")).absolute().left(px(0.0)).top(px(0.0)).size_full();
    let mark = canvas(|g, b| widgets::verdict_mark(g, b, Tone::Failure, MARK, &theme::palette())).paint_key(style::key("notice-mark")).w(px(MARK)).h(px(MARK)).flex_shrink_0();
    div()
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(m::SPACING))
        .px(px(m::SPACING))
        .py(px(m::TIGHT + 2.0))
        .child(back)
        .child(mark)
        .child(div().flex_1().min_w_0().child(StringView::new(text.into()).wrap(true)))
        .child(button)
}

/// Desktop welcome page: pick between A Disk or Folder and Google Drive.
pub fn welcome_desktop(viewport_width: f32, busy: bool, on_act: &OnAct) -> Element {
    let side_by_side = viewport_width >= CHOICES_SIDE_BY_SIDE;
    let room = viewport_width - 2.0 * m::WINDOW_INSET - ICON - HERO_GAP;
    let heading = welcome_heading_size(f32::from(style::text_width(olo_kit::words::tr("Back up this computer").to_owned(), style::TITLE_SIZE, style::ui_font(olo_kit::FontWeight::BOLD))), room);
    let dim = |t: &'static str| StringView::new(t).wrap(true).dim(true);
    let choice = |icon: &'static str, title: &'static str, about: &'static str, button: Button| {
        BBox::new(title)
            .grow()
            .child(div().flex().flex_row().items_start().gap(px(m::SPACING)).child(picture(icon, 32.0)).child(div().flex_1().min_w_0().child(dim(about))))
            .child(div().flex_1().flex().flex_row().justify_end().items_end().child(button))
    };
    let on_folder = on_act.clone();
    let on_drive = on_act.clone();
    div()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .child(div().flex().flex_row().items_start().gap(px(HERO_GAP)).child(picture("diskbackup", ICON)).child(
            div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new("Back up this computer").bold(true).size(heading).wrap(true)).child(
                StringView::new("DiskBackup copies your files, encrypted, every hour, and keeps older copies too, so any file can be brought back as it was. Where should the backups go?").wrap(true),
            ),
        ))
        .child(
            if side_by_side { div().flex().flex_row() } else { div().flex().flex_col() }
                .pt(px(m::TIGHT))
                .gap(px(m::SPACING))
                .child(div().flex_1().min_w_0().flex().flex_col().child(choice(
                    "disk",
                    "A Disk or Folder",
                    "A disk of its own, or a folder on one: your backups kept apart from this computer.",
                    Button::new("Choose a Folder…").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_folder(&BackupAct::ChooseFolder, cx)),
                )))
                .child(div().flex_1().min_w_0().flex().flex_col().child(choice(
                    if theme::palette().is_dark() { "cloud-dark" } else { "cloud" },
                    "Google Drive",
                    "Your Google Drive keeps them anywhere: sign in once, or let an agent set it up.",
                    Button::new("Connect Google Drive…").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_drive(&BackupAct::OpenDriveSetup, cx)),
                ))),
        )
        .child(dim("Your home folder is backed up every hour, leaving out what can be downloaded or built again. Once it’s set up, you can change any of it."))
}

/// Rex host welcome page: self-contained cloud backup setup directly in the
/// host's Backups tab (no local-disk target; backups upload directly from the
/// Rex host to Google Drive).
#[allow(clippy::too_many_arguments)]
pub fn welcome_host(
    host_name: &str,
    installed: bool,
    carries_build: bool,
    busy: bool,
    choices: &DriveChoices,
    chosen_account: usize,
    on_pick: impl Fn(&usize, &mut WindowCx) + 'static,
    on_act: &OnAct,
) -> Element {
    let dim = |t: String| StringView::new(t).wrap(true).dim(true);
    let cloud_icon = if theme::palette().is_dark() { "cloud-dark" } else { "cloud" };
    let can_install = installed || carries_build;

    let mut drive_box =
        BBox::new("Google Drive").child(div().flex().flex_row().items_start().gap(px(m::SPACING)).child(picture(cloud_icon, 32.0)).child(div().flex_1().min_w_0().child(dim(olo_kit::tr!(
            "{} uploads encrypted backups directly to the “{}” folder in your Google Drive, even when this computer is off.",
            host_name,
            olo_diskbackup::drive::FOLDER
        )))));

    if choices.accounts.is_empty() {
        drive_box =
            drive_box.child(dim(olo_kit::words::tr("Connect a Google account in Preferences ▸ Integrations ▸ Google first, allowing Google Drive access. It will appear here automatically.").into()));
        if choices.others > 0 {
            drive_box = drive_box.child(dim(if choices.others == 1 {
                olo_kit::words::tr("One connected Google account wasn’t allowed Google Drive: sign in again in Integrations and allow it.").to_owned()
            } else {
                olo_kit::words::tr("Your connected Google accounts weren’t allowed Google Drive: sign in again in Integrations and allow it.").to_owned()
            }));
        }
        let on_int = on_act.clone();
        drive_box = drive_box.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .justify_end()
                .child(Button::new("Open Integrations…").id("host-backup-integrations").default(true).on_click(move |_: &ClickEvent, cx| on_int(&BackupAct::OpenIntegrations, cx))),
        );
    } else {
        let idx = chosen_account.min(choices.accounts.len() - 1);
        let account = choices.accounts[idx].clone();
        let names: Vec<SharedString> = choices.accounts.iter().cloned().map(SharedString::from).collect();
        let divider = widgets::divider_for(&["Google account:"]);
        drive_box = drive_box.child(MenuField::new("host-backup-drive-account", names, idx).label("Google account:").divider(divider).enabled(!busy).on_change(on_pick));
        if !can_install {
            drive_box = drive_box.child(dim(olo_kit::words::tr("This build of Olo doesn’t carry the backup service for Linux hosts.").into()));
        }
        let on_int = on_act.clone();
        let on_go = on_act.clone();
        drive_box = drive_box.child(
            div()
                .w_full()
                .pt(px(m::TIGHT))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(Button::new("Connect Another Account…").id("host-backup-other-account").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_int(&BackupAct::OpenIntegrations, cx)))
                .child(div().flex_1())
                .child(
                    Button::new("Connect Google Drive")
                        .id("host-backup-connect-drive")
                        .default(true)
                        .enabled(!busy && can_install)
                        .on_click(move |_: &ClickEvent, cx| on_go(&BackupAct::ConnectGoogleDrive { account: account.clone() }, cx)),
                ),
        );
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .child(
            div().flex().flex_row().items_start().gap(px(m::SPACING)).child(picture("diskbackup", COMPACT_ICON)).child(
                div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(StringView::new(olo_kit::tr!("Back up {}", host_name)).bold(true).size(HEADING_NARROW).wrap(true)).child(
                    StringView::new(olo_kit::tr!("Copies {}’s files, compressed and encrypted, straight to your cloud storage and keeps older versions so any file can be restored.", host_name))
                        .wrap(true),
                ),
            ),
        )
        .child(drive_box)
        .child(dim(olo_kit::tr!("Your home folder on {} is backed up every hour, leaving out what can be downloaded or built again. Once set up, you can change any of it.", host_name)))
}

/// Active header: status headline, detail, Restore… + Back Up Now / Resume / Stop,
/// last-backup / unfinished summary, and live progress bar while busy.
pub fn header(s: &Settings, st: &State, mode: &BackupMode, compact: bool, on_act: &OnAct) -> Element {
    let p = theme::palette();
    let (title, detail, bad) = headline(st, s, mode.home(), mode.host_name());
    let running = busy_with(st);
    let stopping = st.progress.as_ref().is_some_and(|pr| pr.stage == Stage::Stopping);

    let on_restore = on_act.clone();
    let mut buttons = div().flex().flex_row().items_center().gap(px(m::SPACING)).flex_shrink_0();
    buttons = buttons.child(Button::new("Restore…").id("backup-header-restore").enabled(st.pid != 0).on_click(move |_: &ClickEvent, cx| on_restore(&BackupAct::OpenRestore, cx)));
    let on_main = on_act.clone();
    buttons = buttons.child(if running {
        Button::new("Stop").id("backup-header-stop").enabled(!stopping).on_click(move |_: &ClickEvent, cx| on_main(&BackupAct::Stop, cx))
    } else if !s.enabled {
        Button::new("Resume").id("backup-header-resume").default(true).enabled(st.pid != 0).on_click(move |_: &ClickEvent, cx| on_main(&BackupAct::Resume, cx))
    } else {
        Button::new("Back Up Now").id("backup-header-now").default(true).enabled(st.pid != 0).on_click(move |_: &ClickEvent, cx| on_main(&BackupAct::BackUpNow, cx))
    });

    let title_size = if compact { style::PLAIN_SIZE + 3.0 } else { style::TITLE_SIZE };
    let title_h = if compact { m::CONTROL_HEIGHT } else { style::line_row(title_size) };
    // Let the row make room for the larger title. Center the text and
    // buttons in equal heights so their edges round to the same pixels.
    let mut t = StringView::new(title).bold(true).size(title_size).height(m::CONTROL_HEIGHT).cut(true).beside(style::PLAIN_SIZE);
    if bad {
        t = t.color(style::c(p.failure));
    }
    let detail_el = if running { StringView::new(detail).cut(true).height(style::line_row(style::PLAIN_SIZE)) } else { StringView::new(detail).wrap(true) };
    let head = div().h(px(title_h)).flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(t)).child(buttons);
    let mut words = div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).child(head).child(detail_el);

    let prog = if running && let Some(pr) = &st.progress { Some(progress(s, st, pr, mode.home())) } else { None };
    if st.doing == Doing::Idle
        && let Some(l) = st.last.as_ref().filter(|l| l.error.is_none())
    {
        let mut said = olo_kit::tr!("Last: {}, {} new or changed, {} new, took {}.", counted(l.files, "1 file", "{n} files"), count(l.new_files + l.changed_files), size(l.new_bytes), took(l.seconds));
        if l.unreadable > 0 {
            said.push_str(&format!(" {}", olo_kit::words::count(l.unreadable, "1 file couldn’t be read.", "{n} files couldn’t be read.")));
        }
        match &l.check {
            Some(c) if c.whole() => said.push_str(&format!(" {}", olo_kit::words::tr("Validated: all there."))),
            Some(Check { error: Some(e), .. }) => said.push_str(&format!(" {}", olo_kit::tr!("Not checked ({}).", crate::words::service_error(e)))),
            _ => {}
        }
        words = words.child(StringView::new(said).wrap(true).dim(true));
    }
    if st.doing == Doing::Idle
        && let Some(u) = &st.unfinished
    {
        words = words.child(StringView::new(unfinished_words(u)).wrap(true).dim(true));
    }

    let (icon_sz, gap) = if compact { (COMPACT_ICON, m::SPACING) } else { (ICON, m::SPACING * 2.0) };
    let row = div().flex().flex_row().items_start().gap(px(gap)).child(picture("diskbackup", icon_sz)).child(words);
    div().w_full().flex().flex_col().gap(px(m::TIGHT)).child(row).children(prog)
}

/// Live progress bar and transfer statistics for an in-flight backup, tidy,
/// delete, validate, or erase.
pub fn progress(s: &Settings, st: &State, pr: &Progress, home: &str) -> Element {
    use olo_kit::diskbackup;
    let percent = |fraction: f32| style::percent(f64::from(fraction * 100.), 0);
    let dim = |t: String| StringView::new(t).wrap(true).dim(true);
    let line = |t: String| StringView::new(t).wrap(true);
    let bar_color = style::neutral_bar(&theme::palette());
    let mut col = div().w_full().flex().flex_col().gap(px(m::TIGHT));
    match (&st.doing, pr.stage) {
        (Doing::BackingUp, Stage::Counting) => {
            col = col.child(line(olo_kit::tr!("Counting what there is to back up: {}, {} so far.", counted(pr.total_files, "1 file", "{n} files"), size(pr.total_bytes))));
            col = col.child(dim(olo_kit::words::tr("The first backup reads everything; later ones read only what changed, in a fraction of the time.").into()));
        }
        (Doing::BackingUp | Doing::Validating, Stage::Checking) | (Doing::Validating, _) => {
            let done = if pr.total_bytes == 0 { 0.0 } else { (pr.bytes as f32 / pr.total_bytes as f32).min(1.0) };
            let label = if pr.total_bytes == 0 { olo_kit::words::tr("Looking at what’s there").to_owned() } else { olo_kit::tr!("{} of {} read back", size(pr.bytes), size(pr.total_bytes)) };
            col = col.child(StatusBar::new(done).color(bar_color).label(label).trailing(percent(done)));
            col = col.child(line(if pr.current.is_empty() { olo_kit::words::tr("Looking at what’s there…").into() } else { format!("{}…", olo_kit::words::of_said(&pr.current)) }));
        }
        (Doing::BackingUp, Stage::Stopping) => {
            let (bar, label, then) = match pr.sending_left() {
                Some((done, left)) => (
                    done as f32 / pr.sending as f32,
                    olo_kit::tr!("Finishing sending a pack: {} of {}", size(done), size(pr.sending)),
                    match left {
                        Some(seconds) => olo_kit::tr!("{}.", olo_kit::tr!("{} ({})", diskbackup::keeping_progress(), diskbackup::left(seconds))),
                        None => olo_kit::tr!("{}.", diskbackup::keeping_progress()),
                    },
                ),
                None => (1.0, olo_kit::words::tr("Keeping what’s done…").to_owned(), olo_kit::words::tr("So the next backup goes on from there.").to_owned()),
            };
            col = col.child(StatusBar::new(bar.min(1.0)).color(bar_color).label(label).trailing(percent(bar.min(1.0))));
            col = col.child(line(olo_kit::tr!("{}, {} new to the backup, {} sent so far.", diskbackup::of_files(pr), size(pr.new_bytes), size(pr.uploaded))));
            col = col.child(dim(then));
        }
        (Doing::BackingUp, stage) => {
            let (done, left) = pr.how_far(now());
            let saving = stage == Stage::Saving;
            let label = if saving { olo_kit::words::tr("Writing the backup’s lists…").to_owned() } else { diskbackup::gone_through(pr) };
            let fraction = if saving { 1.0 } else { done };
            col = col.child(StatusBar::new(fraction).color(bar_color).label(label).trailing(percent(fraction)));
            let mut words = diskbackup::of_files(pr);
            if let Some(l) = left.filter(|_| !saving) {
                words = olo_kit::tr!("{} · {}", words, diskbackup::left(l));
            }
            col = col.child(line(words));
            let spent = (now() - pr.started).max(1) as f64;
            let rate = pr.uploaded as f64 / spent;
            let limit = if s.upload_kbs > 0 { format!(", {}", olo_kit::tr!("at most {}", speed_label(s.upload_kbs))) } else { String::new() };
            col = col.child(dim(olo_kit::tr!("{} new to the backup · {} sent, compressed and encrypted ({}/s{})", size(pr.new_bytes), size(pr.uploaded), size(rate as u64), limit)));
            if s.paths.len() > 1 {
                let home_path = std::path::Path::new(home);
                let mut paths: Vec<(String, std::path::PathBuf)> = s.paths.iter().map(|p| (folder_name(p), olo_diskbackup::host::expand(p, home_path))).collect();
                paths.sort_by(|a, b| a.1.cmp(&b.1));
                let now_at = paths.iter().rposition(|(_, p)| std::path::Path::new(&pr.current).starts_with(p));
                let marks: Vec<String> = paths
                    .iter()
                    .enumerate()
                    .map(|(i, (name, _))| match now_at {
                        Some(n) if i < n => format!("✓ {name}"),
                        Some(n) if i == n => format!("▸ {name}"),
                        _ => format!("○ {name}"),
                    })
                    .collect();
                col = col.child(dim(olo_kit::tr!("{}: {}", olo_kit::words::tr("Folders"), marks.join("   "))));
            }
        }
        (Doing::Erasing, _) => {
            let done = if pr.total_files == 0 { 0.0 } else { pr.files as f32 / pr.total_files as f32 };
            let label = if pr.total_files == 0 {
                format!("{}…", if pr.current.is_empty() { olo_kit::words::tr("Getting ready") } else { &pr.current })
            } else {
                olo_kit::tr!("Deleting {} of {}", count(pr.files), count(pr.total_files))
            };
            col = col.child(StatusBar::new(done).color(bar_color).label(label).trailing(percent(done)));
        }
        (Doing::Pruning | Doing::Deleting { .. }, _) => {
            let what = if pr.current.is_empty() { olo_kit::words::tr("Getting ready").to_owned() } else { pr.current.clone() };
            let done = if pr.total_files == 0 { 0.0 } else { (pr.files as f32 / pr.total_files as f32).min(1.0) };
            let label = match (pr.total_files, pr.files) {
                (0, 0) => format!("{what}…"),
                (0, n) => format!("{what}: {}", count(n)),
                (t, n) => olo_kit::tr!("{}: {}", what, olo_kit::tr!("{} of {}", count(n), count(t))),
            };
            col = col.child(StatusBar::new(done).color(bar_color).label(label).trailing(if pr.total_files == 0 { String::new() } else { percent(done) }));
            let step = if pr.steps > 0 { olo_kit::tr!("Step {} of {}", pr.step.max(1), pr.steps) } else { olo_kit::words::tr("Starting").into() };
            let freed = if pr.total_bytes > 0 { format!(" · {}", olo_kit::tr!("{} of {} freed", size(pr.bytes), size(pr.total_bytes))) } else { String::new() };
            let spent = took((now() - pr.started).max(0) as f64);
            col = col.child(dim(olo_kit::tr!("{}{} · {} so far", step, freed, spent)));
        }
        _ => {}
    }
    col.pt(px(m::TIGHT))
}

/// Schedule tab: automatic interval + retention policy (battery & Ethernet
/// options shown on desktop only).
pub fn schedule(s: &Settings, mode: &BackupMode, available_width: f32, on_act: &OnAct) -> Vec<Element> {
    let every_at = EVERY.iter().position(|(m, _)| *m == s.every_minutes);
    let mut names: Vec<SharedString> = EVERY.iter().map(|(_, n)| SharedString::from(*n)).collect();
    if every_at.is_none() {
        names.push(olo_kit::words::count(u64::from(s.every_minutes), "every minute", "every {n} minutes").into());
    }
    let on_every = on_act.clone();
    let every = MenuField::new("every", names, every_at.unwrap_or(EVERY.len())).enabled(s.automatic).on_change(move |i: &usize, cx| {
        if let Some((mins, _)) = EVERY.get(*i) {
            on_every(&BackupAct::SetEvery { minutes: *mins }, cx);
        }
    });
    let on_auto = on_act.clone();
    let on_manual = on_act.clone();
    let mut when = BBox::new("When to Back Up")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(RadioButton::new("Automatically,", s.automatic).height(m::CONTROL_HEIGHT).on_select(move |_: &(), cx| on_auto(&BackupAct::SetAutomatic { on: true }, cx)))
                .child(every),
        )
        .child(RadioButton::new("Only when I click Back Up Now", !s.automatic).on_select(move |_: &(), cx| on_manual(&BackupAct::SetAutomatic { on: false }, cx)));
    if !mode.is_host() {
        let on_batt = on_act.clone();
        let on_wired = on_act.clone();
        when = when
            .child(div().pt(px(m::TIGHT)).child(CheckBox::new("Also when running on battery", s.on_battery).on_toggle(move |on: &bool, cx| on_batt(&BackupAct::SetOnBattery { on: *on }, cx))))
            .child(CheckBox::new("Only when connected to Ethernet", s.wired_only).on_toggle(move |on: &bool, cx| on_wired(&BackupAct::SetWiredOnly { on: *on }, cx)));
    }

    let base_div = if available_width >= 580.0 { DIVIDER } else { 0.0 };
    let left_div = base_div.max(widgets::divider_for(&["One an hour for:", "One a day for:"]));
    let right_div = base_div.max(widgets::divider_for(&["One a week for:", "One a month for:"]));
    // Need enough horizontal room inside the BBox for both dividers + widest menu options + 2× spacing gutter.
    let menu_est = 128.0;
    let two_cols = left_div + right_div + 2.0 * menu_est + m::SPACING * 2.0 <= available_width - 2.0 * m::BOX_INSET;
    let (left, right) = if two_cols {
        (left_div, right_div)
    } else {
        let all = base_div.max(widgets::divider_for(&["One an hour for:", "One a day for:", "One a week for:", "One a month for:"]));
        (all, all)
    };
    let k = s.keep;
    let keep_menu =
        |id: &'static str, label: &'static str, choices: &'static [(u32, &'static str)], current: u32, divider: f32, set: fn(olo_protocol::diskbackup::Keep, u32) -> olo_protocol::diskbackup::Keep| {
            let at = choices.iter().position(|(n, _)| *n == current);
            let mut names: Vec<SharedString> = choices.iter().map(|(_, name)| SharedString::from(*name)).collect();
            if at.is_none() {
                names.push(current.to_string().into());
            }
            let on_keep = on_act.clone();
            MenuField::new(id, names, at.unwrap_or(choices.len())).label(label).divider(divider).on_change(move |i: &usize, cx| {
                if let Some((n, _)) = choices.get(*i) {
                    on_keep(&BackupAct::SetKeep { keep: set(k, *n) }, cx);
                }
            })
        };
    let left_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .child(keep_menu("hourly", "One an hour for:", HOURLY, k.hourly, left, |mut k, n| {
            k.hourly = n;
            k
        }))
        .child(keep_menu("daily", "One a day for:", DAILY, k.daily, left, |mut k, n| {
            k.daily = n;
            k
        }));
    let right_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .child(keep_menu("weekly", "One a week for:", WEEKLY, k.weekly, right, |mut k, n| {
            k.weekly = n;
            k
        }))
        .child(keep_menu("monthly", "One a month for:", MONTHLY, k.monthly, right, |mut k, n| {
            k.monthly = n;
            k
        }));
    let grid = if two_cols {
        div().w_full().flex().flex_row().gap(px(m::SPACING * 2.0)).child(left_col).child(right_col)
    } else {
        div().w_full().flex().flex_col().gap(px(m::SPACING)).child(left_col).child(right_col)
    };
    let keep = BBox::new("Backups Kept")
        .child(grid)
        .child(StringView::new(keep_words(&k)).wrap(true).dim(true))
        .child(StringView::new("Older ones go, and the space only they took is freed, once a day. Delete any yourself under Backups.").wrap(true).dim(true));
    vec![when.into_element(), keep.into_element()]
}

/// Files tab: backed-up folders (local picker on Desktop, inline remote path
/// input on Rex hosts) + exclude groups + custom glob patterns.
#[allow(clippy::too_many_arguments)]
pub fn files<V: olo_kit::View>(
    cx: &Cx<V>,
    s: &Settings,
    st: &State,
    mode: &BackupMode,
    available_width: f32,
    patterns: &Child<TextField>,
    add_path: Option<&Child<TextField>>,
    on_act: &OnAct,
) -> Vec<Element> {
    let mut what = BBox::new("Back Up These Folders");
    let n = s.paths.len();
    for (i, path) in s.paths.iter().enumerate() {
        let shown = folder_name(path);
        let sub = if path == "~" && !mode.home().is_empty() { mode.home().to_owned() } else { String::new() };
        let on_rm = on_act.clone();
        what = what.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .child(picture("folder", 16.0))
                .child(div().flex_1().min_w_0().flex().flex_row().gap(px(m::SPACING)).child(StringView::new(shown).cut(true)).child(StringView::new(sub).dim(true).cut(true)))
                .child(Button::new("Remove").id(format!("remove-{i}")).enabled(n > 1).on_click(move |_: &ClickEvent, cx| on_rm(&BackupAct::RemovePath { index: i }, cx))),
        );
    }
    let last_summary = match &st.last {
        Some(l) if l.error.is_none() => olo_kit::tr!("{} in {}, by the last backup.", size(l.bytes), counted(l.files, "1 file", "{n} files")),
        _ => String::new(),
    };
    if let Some(field) = add_path {
        let typed = field.read(cx).text().trim().to_owned();
        let can_add = !typed.is_empty() && !s.paths.iter().any(|p| p == &typed);
        let on_add = on_act.clone();
        what = what.child(div().w_full().pt(px(m::TIGHT)).flex().flex_row().items_center().gap(px(m::SPACING)).child(div().flex_1().min_w_0().child(TextControl::new(cx, field))).child(
            Button::new("Add Folder").id("backup-add-remote-folder").enabled(can_add).on_click(move |_: &ClickEvent, cx| {
                on_add(&BackupAct::AddPath { path: typed.clone() }, cx);
            }),
        ));
        if !last_summary.is_empty() {
            what = what.child(StringView::new(last_summary).dim(true).wrap(true));
        }
    } else {
        let on_add = on_act.clone();
        what = what.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(m::SPACING))
                .pt(px(m::TIGHT))
                .child(Button::new("Add a Folder…").on_click(move |_: &ClickEvent, cx| on_add(&BackupAct::AddFolderDialog, cx)))
                .child(StringView::new(last_summary).dim(true)),
        );
    }

    let chosen = s.exclude_groups.clone().unwrap_or_else(olo_diskbackup::exclude::default_groups);
    let check = |g: &'static olo_diskbackup::exclude::Group| {
        let on = chosen.iter().any(|c| c == g.id);
        let id = g.id;
        let on_toggle = on_act.clone();
        let cb = CheckBox::new(g.name, on).on_toggle(move |checked: &bool, cx| on_toggle(&BackupAct::ToggleExcludeGroup { id: id.to_owned(), on: *checked }, cx));
        tip::on(div().child(cb), format!("leave-{id}"), g.about)
    };
    let widest_group =
        GROUPS.iter().map(|g| f32::from(style::text_width(olo_kit::words::tr(g.name).to_owned(), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL))) + 24.0).fold(0.0_f32, f32::max);
    let two_col_groups = 2.0 * widest_group + m::SPACING * 2.0 <= available_width - 2.0 * m::BOX_INSET;
    let groups_el = if two_col_groups {
        let half = GROUPS.len().div_ceil(2);
        let left = div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).children(GROUPS[..half].iter().map(&check));
        let right = div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT)).children(GROUPS[half..].iter().map(&check));
        div().w_full().flex().flex_row().gap(px(m::SPACING * 2.0)).child(left).child(right)
    } else {
        div().w_full().flex().flex_col().gap(px(m::TIGHT)).children(GROUPS.iter().map(&check))
    };
    let pat_div = widgets::divider_for(&["Also leave out:"]).max(if mode.is_host() { 96.0 } else { DIVIDER });
    let leave = BBox::new("Leave Out What Can Be Downloaded or Built Again").child(groups_el).child(tip::on(
        div().pt(px(m::SPACING)).child(TextControl::new(cx, patterns).label("Also leave out:").divider(pat_div)),
        "leave-patterns",
        "Folders and files, separated by commas: ~/ is your home folder, **/ anywhere, * any name.",
    ));
    vec![what.into_element(), leave.into_element()]
}

/// Backups tab: snapshot list (adapting columns cleanly to `available_width`),
/// check detail line, and Validate / Validate Fully / Delete / Erase All actions.
#[allow(clippy::too_many_arguments)]
pub fn backups<V: olo_kit::View>(
    cx: &Cx<V>,
    s: &Settings,
    st: &State,
    snapshots: Option<&Result<Vec<SnapshotInfo>, String>>,
    list: &ListModel,
    mode: &BackupMode,
    available_width: f32,
    on_select: impl Fn(&(), &mut WindowCx) + 'static,
    on_act: &OnAct,
) -> Vec<Element> {
    let p = theme::palette();
    let unfinished: Option<Unfinished> = st.unfinished.clone();
    let snaps: Rc<Vec<SnapshotInfo>> = Rc::new(match snapshots {
        Some(Ok(l)) => l.clone(),
        _ => Vec::new(),
    });
    let first = usize::from(unfinished.is_some());
    let said = match snapshots {
        None => olo_kit::words::tr("Reading the backups…").to_owned(),
        Some(Err(e)) => olo_kit::tr!("The backups can’t be listed: {}.", crate::words::service_error(e)),
        Some(Ok(l)) => {
            let mut t = if l.is_empty() {
                olo_kit::words::tr("No backup has finished yet.").to_owned()
            } else {
                let taken = st.size.map(|b| format!(", {}", olo_kit::tr!("{} in all", size(b)))).unwrap_or_default();
                olo_kit::tr!("{} kept in {}{}.", counted(l.len() as u64, "1 backup", "{n} backups"), s.target.describe(), taken)
            };
            if unfinished.is_some() {
                t.push_str(" The unfinished one is where the next goes on from: delete it to start over.");
            }
            t.push_str(" Choose any to validate or delete them.");
            t
        }
    };
    let running = busy_with(st);
    // Drop `New` column below 620 pt so Preferences' host tab never gets a horizontal scrollbar inside the BBox.
    let wide_table = available_width >= 620.0;
    let columns = if wide_table {
        vec![
            Column::new("When", 160.0),
            Column::new("Files", 70.0).right(),
            Column::new("Size", 75.0).right(),
            Column::new("New", 75.0).right(),
            Column::new("Took", 90.0),
            Column::new("Validated", 100.0),
        ]
    } else {
        vec![Column::new("When", 152.0), Column::new("Files", 60.0).right(), Column::new("Size", 70.0).right(), Column::new("Took", 90.0), Column::new("Validated", 90.0)]
    };
    let cell_snaps = snaps.clone();
    let cell_unfin = unfinished.clone();
    let list_view = ColumnListView::new(cx, "backups", list, columns, snaps.len() + first, move |_: &V, cell, g| {
        let first = usize::from(cell_unfin.is_some());
        let col = if wide_table {
            cell.column
        } else {
            match cell.column {
                0 => 0,
                1 => 1,
                2 => 2,
                3 => 4,
                _ => 5,
            }
        };
        let text = match (cell_unfin.as_ref(), cell.row.checked_sub(first)) {
            (Some(u), None) => match col {
                0 => format!("Unfinished ({})", clock(u.time)),
                1 if u.files == 0 => "—".into(),
                1 => count(u.files),
                2 if u.bytes == 0 => "—".into(),
                2 => size(u.bytes),
                3 => size(u.new_bytes),
                4 if u.seconds == 0.0 => "—".into(),
                4 => took(u.seconds),
                _ => "—".into(),
            },
            (_, Some(i)) => {
                let Some(b) = cell_snaps.get(i) else { return };
                match col {
                    0 if now() - b.time < 12 * 3600 => format!("{} ({})", clock(b.time), ago(b.time)),
                    0 => clock(b.time),
                    1 => count(b.files),
                    2 => size(b.bytes),
                    3 => size(b.new_bytes),
                    4 => took(b.seconds),
                    _ => check_cell(b.check.as_ref()).into(),
                }
            }
            _ => return,
        };
        cell.text(g, text);
    })
    .on_select(on_select);

    let selected: Vec<usize> = list.state().selected.iter().copied().collect();
    let unfinished_chosen = first == 1 && selected.contains(&0);
    let chosen: Vec<String> = selected.iter().filter_map(|&i| i.checked_sub(first).and_then(|i| snaps.get(i)).map(|b| b.id.clone())).collect();
    let n = chosen.len() + usize::from(unfinished_chosen);
    let (detail, bad) = match (selected.as_slice(), unfinished.as_ref()) {
        ([0], Some(u)) => (unfinished_words(u), false),
        ([i], _) => match i.checked_sub(first).and_then(|i| snaps.get(i)) {
            Some(b) => (check_words(b.check.as_ref(), mode.home()), b.check.as_ref().is_some_and(|c| !c.problems.is_empty())),
            None => (String::new(), false),
        },
        ([], _) => (olo_kit::words::tr("Choose a backup to see how it was last checked.").into(), false),
        _ => (counted(n as u64, "1 backup chosen.", "{n} backups chosen."), false),
    };
    let mut detail_el = StringView::new(detail).cut(true).height(style::line_row(style::PLAIN_SIZE));
    detail_el = if bad { detail_el.color(style::c(p.failure)) } else { detail_el.dim(true) };

    let can_check = !chosen.is_empty() && !running;
    let on_del = on_act.clone();
    let to_delete = chosen.clone();
    let delete_btn = Button::new(if n > 1 { olo_kit::tr!("Delete {} Backups…", style::integer(n as u64)) } else { olo_kit::words::tr("Delete…").into() })
        .enabled(n > 0 && !running)
        .on_click(move |_: &ClickEvent, cx| on_del(&BackupAct::AskDelete { snapshots: to_delete.clone(), unfinished: unfinished_chosen }, cx));

    let on_val = on_act.clone();
    let to_val = chosen.clone();
    let validate_btn = tip::on(
        div().child(
            Button::new(if chosen.len() > 1 { olo_kit::tr!("Validate {}", style::integer(chosen.len() as u64)) } else { olo_kit::words::tr("Validate").into() })
                .enabled(can_check)
                .on_click(move |_: &ClickEvent, cx| on_val(&BackupAct::Validate { snapshots: to_val.clone(), full: false }, cx)),
        ),
        "backups-validate",
        "Check the backups chosen are whole, quickly: everything they need there, the store’s checksums compared with what was sent, and a few samples read back (as after each backup). What’s damaged is repaired as far as it can be.",
    );

    let on_val_full = on_act.clone();
    let to_val_full = chosen.clone();
    let validate_fully_btn = tip::on(
        div().child(Button::new("Validate Fully…").enabled(can_check).on_click(move |_: &ClickEvent, cx| on_val_full(&BackupAct::AskValidateFull { snapshots: to_val_full.clone() }, cx))),
        "backups-validate-fully",
        "Read every byte the backups chosen need back from where they’re kept, and check each piece, as a restore would",
    );

    let on_erase = on_act.clone();
    let erase_btn = Button::new("Erase All Backups…").enabled(!running && !(snaps.is_empty() && unfinished.is_none())).on_click(move |_: &ClickEvent, cx| on_erase(&BackupAct::AskEraseAll, cx));

    let mut row = div().w_full().flex().flex_row().items_center().gap(px(m::SPACING));
    if !mode.is_host() {
        let on_restore = on_act.clone();
        row = row.child(Button::new("Restore…").id("backups-restore").on_click(move |_: &ClickEvent, cx| on_restore(&BackupAct::OpenRestore, cx)));
    }
    row = row.child(validate_btn).child(validate_fully_btn).child(delete_btn).child(div().flex_1()).child(erase_btn);

    let list_h = if mode.is_host() { 152.0 } else { 180.0 };
    let kept = BBox::new("Backups Kept").child(StringView::new(said).wrap(true).dim(true)).child(div().w_full().h(px(list_h)).child(list_view)).child(detail_el).child(row);
    vec![kept.into_element()]
}

/// Speed & Resources tab: upload/download speed limits + CPU/disk priority.
pub fn speed(s: &Settings, mode: &BackupMode, on_act: &OnAct) -> Vec<Element> {
    let divider = widgets::divider_for(&["Upload at most:", "Download at most:", "Back up:"]).max(if mode.is_host() { 120.0 } else { DIVIDER });
    let speed_menu = |id: &'static str, label: &'static str, current: u64, is_upload: bool| {
        let at = SPEEDS.iter().position(|k| *k == current);
        let mut names: Vec<SharedString> = SPEEDS.iter().map(|k| SharedString::from(speed_label(*k))).collect();
        if at.is_none() {
            names.push(speed_label(current).into());
        }
        let on_speed = on_act.clone();
        MenuField::new(id, names, at.unwrap_or(SPEEDS.len())).label(label).divider(divider).on_change(move |i: &usize, cx| {
            if let Some(&k) = SPEEDS.get(*i) {
                let act = if is_upload { BackupAct::SetUploadKbs { kbs: k } } else { BackupAct::SetDownloadKbs { kbs: k } };
                on_speed(&act, cx);
            }
        })
    };
    let network = BBox::new("Network")
        .child(speed_menu("upload", "Upload at most:", s.upload_kbs, true))
        .child(speed_menu("download", "Download at most:", s.download_kbs, false))
        .child(StringView::new("Uploading is backing up; downloading is restoring, and tidying. A limit holds at once, for a backup under way too.").wrap(true).dim(true));

    let names: Vec<SharedString> = Priority::ALL.iter().map(|p| SharedString::from(p.label())).collect();
    let at = Priority::ALL.iter().position(|p| *p == s.priority).unwrap_or(0);
    let about = match s.priority {
        Priority::Idle => "It takes only what nothing else wants, the processor’s time and the disk’s: never in your way, though slower while you work.",
        Priority::Low => "Below anything of yours, but steadily: you won’t notice it, and it finishes sooner than only when idle.",
        Priority::Normal => "As much as any program: done soonest, and you may notice it while it runs.",
    };
    let on_prio = on_act.clone();
    let box_title = if mode.is_host() { "This Host" } else { "This Computer" };
    let computer = BBox::new(box_title)
        .child(MenuField::new("priority", names, at).label("Back up:").divider(divider).on_change(move |i: &usize, cx| {
            if let Some(&prio) = Priority::ALL.get(*i) {
                on_prio(&BackupAct::SetPriority { priority: prio }, cx);
            }
        }))
        .child(StringView::new(about).wrap(true).dim(true))
        .child(StringView::new("A backup reads one file at a time, and leaves what it read out of memory: it never takes much of either.").wrap(true).dim(true));
    vec![network.into_element(), computer.into_element()]
}

/// Destination tab: cloud/folder target status & quota, encryption key status,
/// and Deskbar toggle (Desktop) or host service management (Rex host).
pub fn destination(s: &Settings, st: &State, looked: Option<&Result<Where, String>>, mode: &BackupMode, busy: bool, on_act: &OnAct) -> Vec<Element> {
    let p = theme::palette();
    let taken = st.size.map(|b| olo_kit::tr!("The backups take {} there", size(b)));
    let space = |free: u64, total: Option<u64>| match total {
        Some(t) if t > 0 => olo_kit::tr!("{} of {} free", size(free), size(t)),
        _ => olo_kit::words::tr("no limit to its space").to_owned(),
    };
    let and = |first: Option<String>, then: String| match first {
        Some(f) => format!("{f}; {then}."),
        None => format!("{}.", capital(&then)),
    };
    let (icon, title, detail, status, buttons): (&'static str, String, String, (String, bool), Vec<Element>) = match &s.target {
        Target::GoogleDrive { account, .. } => {
            let status = match looked {
                None => (olo_kit::words::tr("Checking the connection…").to_owned(), false),
                Some(Ok(Where::Drive(a))) => {
                    let free = space(a.limit.map_or(0, |l| l.saturating_sub(a.used)), a.limit);
                    (format!("{} {}", olo_kit::words::tr("Connected."), and(taken.clone(), free)), false)
                }
                Some(Ok(_)) => (String::new(), false),
                Some(Err(e)) => (olo_kit::tr!("Not connected: {}.", crate::words::service_error(e)), true),
            };
            let mut buttons = Vec::new();
            if matches!(looked, Some(Err(_))) {
                let on_signin = on_act.clone();
                let act = if mode.is_host() { BackupAct::OpenIntegrations } else { BackupAct::OpenDriveSetup };
                buttons.push(Button::new("Sign In Again…").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_signin(&act, cx)).into_element());
            }
            let on_disc = on_act.clone();
            buttons.push(Button::new("Disconnect…").id("backup-disconnect").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_disc(&BackupAct::AskDisconnectDrive, cx)).into_element());
            if !mode.is_host() {
                let on_folder = on_act.clone();
                buttons.push(tip::on(
                    div().child(Button::new("Use a Folder Instead…").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_folder(&BackupAct::ChooseFolder, cx))),
                    "use-folder",
                    "Back up to a disk or folder from now on; the backups in Google Drive stay as they are",
                ));
            }
            ("diskbackup", olo_kit::words::tr("Google Drive").to_owned(), olo_kit::tr!("{}, in the folder “{}”", account, olo_diskbackup::drive::FOLDER), status, buttons)
        }
        Target::Folder { path } => {
            let status = match looked {
                None => (olo_kit::words::tr("Looking at its disk…").to_owned(), false),
                Some(Ok(Where::Disk { free, total })) => (and(taken.clone(), olo_kit::tr!("its disk has {}", space(*free, Some(*total)))), false),
                Some(Ok(_)) => (String::new(), false),
                Some(Err(e)) => (format!("{}.", capital(&crate::words::service_error(e))), true),
            };
            let name = std::path::Path::new(path).file_name().map_or(path.clone(), |n| n.to_string_lossy().into_owned());
            let mut buttons = Vec::new();
            if !mode.is_host() {
                let on_folder = on_act.clone();
                let on_drive = on_act.clone();
                buttons.push(Button::new("Choose Another Folder…").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_folder(&BackupAct::ChooseFolder, cx)).into_element());
                buttons.push(tip::on(
                    div().child(Button::new("Use Google Drive Instead…").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_drive(&BackupAct::OpenDriveSetup, cx))),
                    "use-drive",
                    "Back up to your Google Drive from now on; the backups in this folder stay as they are",
                ));
            }
            ("disk", name, tilde(path, mode.home()), status, buttons)
        }
        Target::None => ("disk", olo_kit::words::tr("Not set up").into(), String::new(), (String::new(), false), Vec::new()),
    };

    let open_label = if matches!(s.target, Target::GoogleDrive { .. }) { "Open in Google Drive" } else { "Show in Tracker" };
    let mut status_view = StringView::new(status.0).cut(true).height(style::line_row(style::PLAIN_SIZE));
    status_view = if status.1 { status_view.color(style::c(p.failure)) } else { status_view.dim(true) };
    let on_show = on_act.clone();
    let where_ = BBox::new("Where Backups Go")
        .child(
            div().flex().flex_row().items_center().gap(px(m::SPACING)).child(picture(icon, 32.0)).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(StringView::new(title).bold(true).height(style::line_row(style::PLAIN_SIZE)))
                    .child(StringView::new(detail).cut(true).height(style::line_row(style::PLAIN_SIZE)))
                    .child(status_view),
            ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(m::SPACING))
                .pt(px(m::TIGHT))
                .children(buttons)
                .child(div().flex_1())
                .child(Button::new(open_label).id("show-target").on_click(move |_: &ClickEvent, cx| on_show(&BackupAct::ShowTarget, cx))),
        );

    let description = match (mode.host_name(), s.key_in_passwords) {
        (Some(name), true) => olo_kit::tr!("Your backups are encrypted before they leave {}. Their key is kept in Passwords (“DiskBackup Key”): with it, they can be restored on any computer.", name),
        (Some(name), false) => olo_kit::tr!("Your backups are encrypted before they leave {}, with a key not yet saved in Passwords. Keep it in Passwords so they can be restored anywhere.", name),
        (None, true) => {
            olo_kit::words::tr("Your backups are encrypted before they leave this computer. Their key is kept in Passwords (“DiskBackup Key”): with it, they can be restored on any computer.")
                .to_owned()
        }
        (None, false) => {
            olo_kit::words::tr("Your backups are encrypted before they leave this computer, with a key not yet saved in Passwords. Keep it in Passwords so they can be restored anywhere.").to_owned()
        }
    };
    let mut key = BBox::new(SharedString::new(olo_kit::words::tr_keyed("Backup Key", "Key")));
    let text = StringView::new(description).wrap(true);
    if s.key_in_passwords {
        key = key.child(text.dim(true));
    } else {
        let on_keep = on_act.clone();
        key = key
            .child(text)
            .child(div().pt(px(m::TIGHT)).child(Button::new("Keep Key in Passwords").id("key-keep").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_keep(&BackupAct::KeepKeyInPasswords, cx))));
    }

    let extra = match mode {
        BackupMode::Desktop { .. } => {
            let on_desk = on_act.clone();
            BBox::new("Deskbar").child(CheckBox::new("Show DiskBackup in Deskbar", s.in_deskbar).on_toggle(move |on: &bool, cx| on_desk(&BackupAct::SetInDeskbar { on: *on }, cx))).into_element()
        }
        BackupMode::Host { name, service_running, update_available, carries_build, .. } => {
            let status_text = if !service_running {
                olo_kit::tr!("The backup service on {} is stopped.", name)
            } else if *update_available {
                olo_kit::tr!("Running on {}. An updated backup service is ready to install.", name)
            } else {
                olo_kit::tr!("Running directly on {} (olo-backup.service). Backups run even while this computer is off.", name)
            };
            let mut row = div().w_full().flex().flex_row().items_center().gap(px(m::SPACING));
            if !service_running {
                let on_start = on_act.clone();
                row = row.child(Button::new("Start Service").id("host-backup-start").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_start(&BackupAct::StartService, cx)));
            } else if *update_available && *carries_build {
                let on_upd = on_act.clone();
                row = row.child(Button::new("Update Service").id("host-backup-update").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_upd(&BackupAct::UpdateService, cx)));
            }
            let on_rm = on_act.clone();
            row = row
                .child(div().flex_1())
                .child(Button::new(olo_kit::tr!("Remove from {}…", name)).id("host-backup-remove").enabled(!busy).on_click(move |_: &ClickEvent, cx| on_rm(&BackupAct::AskRemoveService, cx)));
            BBox::new("Backup Service").child(StringView::new(status_text).wrap(true).dim(true)).child(div().pt(px(m::TIGHT)).child(row)).into_element()
        }
    };

    vec![where_.into_element(), key.into_element(), extra]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::words::{ago, keep_words, took, unfinished_words, until};
    use olo_protocol::diskbackup::{Keep, Last};

    #[test]
    fn the_welcome_lines_up_with_its_boxes() {
        assert_eq!(ICON + HERO_GAP, m::BOX_INSET + 32.0 + m::SPACING);
        assert_eq!(welcome_heading_size(250.0, 400.0), style::TITLE_SIZE);
        assert_eq!(welcome_heading_size(270.0, 259.0), HEADING_NARROW);
    }

    #[test]
    fn destination_translates_the_drive_status_folder_error_and_key_heading() {
        crate::test_language::in_language("de", || {
            struct Destination {
                settings: Settings,
                looked: Result<Where, String>,
            }
            impl olo_kit::View for Destination {
                type Message = ();
                fn message(&mut self, _: (), _: &mut Cx<Self>) {}
                fn body(&mut self, _: &mut Cx<Self>) -> Element {
                    let mode = BackupMode::Desktop { home: "/sample".into() };
                    let on_act: OnAct = Rc::new(|_, _| panic!("no backup action was requested"));
                    div().size_full().flex().flex_col().children(destination(&self.settings, &State::default(), Some(&self.looked), &mode, false, &on_act))
                }
            }
            let _lint = olo_kit::lint::Lint::new();
            let show = |target, looked| {
                let settings = Settings { target, ..Default::default() };
                let window = olo_kit::open_window(olo_kit::WindowOptions::new("DiskBackup", 840., 600.), move |_| Destination { settings, looked });
                olo_kit::lint::settle(&window);
                let nodes = olo_kit::lint::nodes(&window);
                window.close();
                nodes.into_iter().filter_map(|n| n.name).collect::<Vec<_>>()
            };
            let drive = Where::Drive(olo_diskbackup::drive::About { email: "crew@example.org".into(), used: 4000, limit: Some(10_000) });
            let labels = show(Target::GoogleDrive { account: "crew@example.org".into(), folder: "sample".into() }, Ok(drive));
            assert!(labels.iter().any(|line| line.starts_with("Verbunden.") && line.contains("frei")), "{labels:?}");
            assert!(labels.iter().any(|line| line.contains("diesem Computer") && line.contains("Passwords")), "{labels:?}");
            let missing = show(Target::Folder { path: "/mnt/O'Neil".into() }, Err("/mnt/O'Neil isn't there (a disk not plugged in?)".into()));
            assert!(missing.iter().any(|line| line.starts_with("/mnt/O'Neil ist nicht da")), "{missing:?}");
            for (language, heading) in [("es", "Clave"), ("fr", "Clé"), ("ja", "鍵")] {
                olo_kit::words::set(language);
                let names = show(Target::Folder { path: "/mnt/Archive".into() }, Ok(Where::Disk { free: 5000, total: 10_000 }));
                assert!(names.iter().any(|name| name == heading), "{names:?}");
            }
        });
    }

    #[test]
    fn the_stopped_backup_heading_and_restore_button_share_a_baseline() {
        crate::test_language::in_language("ru", || {
            use olo_kit::lint;
            struct Header;
            impl olo_kit::View for Header {
                type Message = ();
                fn message(&mut self, _: (), _: &mut Cx<Self>) {}
                fn body(&mut self, _: &mut Cx<Self>) -> Element {
                    let mode = BackupMode::Desktop { home: "/sample".into() };
                    let on_act: OnAct = Rc::new(|_, _| panic!("no backup action was requested"));
                    div().size_full().p(px(m::WINDOW_INSET)).child(header(&Settings::default(), &State::default(), &mode, false, &on_act))
                }
            }
            let _lint = lint::Lint::new();
            let window = olo_kit::open_window(olo_kit::WindowOptions::new("DiskBackup", 760., 180.), |_| Header);
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
                lint::drawn(&window, move |cx| cx.set_headless_scale(scale));
                lint::until_drawn(&window, "the header to take the display scale", move |_, cx| cx.scale_factor() == scale && !cx.resize_pending() && !cx.commit_held());
                let lines = lint::drawn(&window, olo_kit::review::drawn_lines);
                let baseline = |label: &'static str| {
                    let text = olo_kit::words::tr(label);
                    let (_, y, _) = lines.iter().find(|(s, ..)| s == text).unwrap_or_else(|| panic!("missing {text} in {lines:?}"));
                    (y * scale).round() as i32
                };
                assert_eq!(baseline("DiskBackup isn’t running"), baseline("Restore…"), "at {scale}×");
            }
            window.close();
        });
    }

    #[test]
    fn words_and_headlines_cover_desktop_and_host() {
        let t = now();
        assert_eq!(ago(t - 20), "just now");
        assert_eq!(ago(t - 60), "a minute ago");
        assert_eq!(ago(t - 12 * 60), "12 minutes ago");
        assert_eq!(until(t + 48 * 60), "in 48 minutes");
        assert_eq!(took(3900.0), "1 hour 5 minutes");
        assert_eq!(keep_words(&Keep::default()), "Every backup from the last hour, then one an hour for 24 hours, one a day for 14 days, one a week for 8 weeks and one a month for 24 months.");

        let s = Settings { target: Target::GoogleDrive { account: "a@example.com".into(), folder: "f".into() }, ..Settings::default() };
        let st = State { pid: 0, ..State::default() };
        assert_eq!(headline(&st, &s, "/home/me", None).0, "DiskBackup isn’t running");
        assert_eq!(headline(&st, &s, "/home/dev", Some("build")).0, "Backup service isn’t running");

        let st_ok = State { pid: 42, last: Some(Last { time: t - 120, ..Default::default() }), ..State::default() };
        assert_eq!(headline(&st_ok, &s, "/home/dev", Some("build")).0, "Backed up 2 minutes ago");

        let u = Unfinished { time: t, files: 12, bytes: 2_000_000, sent: 1_000_000, ..Default::default() };
        assert!(unfinished_words(&u).contains("12 files"));
    }
}
