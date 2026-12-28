//! The window's word that its settings file didn't read, that it was put aside, or that a
//! save failed (found-7): standing in every layout, whatever page or pane is shown.
//! The whole of it, a BeOS alert in the page (its mark, its title, where the file is and
//! why, what that means, Start Fresh…), under the menu bar where the window is tall enough.
//! Where it isn't, it is in the menu bar's own line, right of its titles, taking no height
//! from the pages (a horizontal third has none to give): its mark and title, its words cut
//! there and whole in their tip and to agents, and its buttons where they fit whole, never
//! cut; its title, clicked, shows the whole of it hung from the bar, over the page. In a
//! window narrower still, whose bar folds its titles, it is a row under the bar.

use olo_kit::{Cx, Element, FontWeight, IntoElement, ParentElement as _, Styled as _, div, metrics as m, px, style, theme, widgets::Button};

use crate::{ArmadaApp, Msg};

/// The window's height under which the notice is in the menu bar's line (or, where the
/// line hasn't its least room, a row under the bar): a horizontal half, third or quarter of
/// the smallest screen. Its whole would take a third of such a window
/// and more, and even a row under the bar left a horizontal third's Status, Providers and
/// Agent Screens pages less than they fit in (the tiles lint).
pub(crate) const ROW_UNDER: f32 = 560.0;

/// The room a menu bar's title takes either side of its words: the kit's (`menu.rs`'s
/// `BAR_PAD`, private there). The window test holds it to where the bar's titles are.
const BAR_PAD: f32 = 8.0;

/// The least room the notice is given in the menu bar's line: its mark and a few words of its
/// title. Narrower (a window so narrow its bar folds its titles into », whose titles' sum
/// then passes the window's edge), it is the row under the bar, where Start Fresh… is whole.
const LINE_LEAST: f32 = 96.0;

/// Where the notice is.
pub(crate) enum Notice {
    /// Laid out under the menu bar, taking the room said from what is under it.
    Under(Element, f32),
    /// In the menu bar's line, over its room right of its titles (`line`, at `x`, `width`
    /// wide); and its whole below the bar, over the page, where the person has it shown.
    Line { line: Element, x: f32, width: f32, whole: Option<Box<Element>> },
}

/// The room for the notice in the menu bar's line of a window `width` wide whose bar's titles
/// end at `titles_end`: from a gap after them to `inset` from the window's right.
fn line_room(width: f32, titles_end: f32, inset: f32) -> f32 {
    (width - inset - titles_end - m::SPACING).max(0.0)
}

/// Where a menu bar of `menus` ends its titles, from the window's left (as the kit's bar
/// lays them out: its first title's words on the window's content edge).
pub(crate) fn titles_end(menus: &[olo_kit::menu::Menu]) -> f32 {
    let font = style::ui_font(FontWeight::NORMAL);
    m::WINDOW_INSET - BAR_PAD + menus.iter().map(|menu| f32::from(style::text_width(menu.title.clone(), style::PLAIN_SIZE, font.clone())) + 2.0 * BAR_PAD).sum::<f32>()
}

/// What the notice says of a settings file that didn't read, as the person has gone on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum SettingsNotice {
    /// That it didn't, and Start Fresh….
    #[default]
    Unread,
    /// Start Fresh's question.
    Asking,
    /// Start Fresh found another file there than the one read (another window started
    /// fresh, or it was mended): nothing was moved.
    Changed,
    /// Start Fresh couldn't move the file.
    NotMoved(std::io::ErrorKind),
}

/// The notice's words: its title, its sentences, its row's few words, and what it offers;
/// whether it is word of something done (else a warning), and whether it is a row under the
/// bar in a tall window too (one sentence).
struct Said {
    title: String,
    words: Vec<String>,
    short: String,
    offers: Offers,
    done: bool,
    row: bool,
}

enum Offers {
    Nothing,
    StartFresh,
    /// Start Fresh's question: Start Fresh, and Cancel (the keeping answer).
    Question,
    /// Close, once read.
    Close,
}

impl Offers {
    /// Its buttons' labels, left to right, and whether the last is the default (the
    /// question's Cancel).
    fn labels(&self) -> (&'static [&'static str], bool) {
        match self {
            Offers::Nothing => (&[], false),
            Offers::StartFresh => (&["Start Fresh…"], false),
            Offers::Question => (&["Start Fresh", "Cancel"], true),
            Offers::Close => (&["Close"], false),
        }
    }
}

impl ArmadaApp {
    /// The notice in a window `width` by `height` whose menu bar's titles end at
    /// `titles_end` ([`titles_end`]), and the controls under it `inset` from its right: none
    /// while the settings read and save.
    pub(crate) fn settings_notice(&self, width: f32, height: f32, titles_end: f32, inset: f32, cx: &mut Cx<Self>) -> Option<Notice> {
        let said = self.settings_said()?;
        Some(if height < ROW_UNDER && line_room(width, titles_end, inset) >= LINE_LEAST {
            self.notice_line(said, width, titles_end, inset, cx)
        } else if height < ROW_UNDER || said.row {
            let (row, h) = self.notice_row(said, width, cx);
            Notice::Under(row, h)
        } else {
            let (whole, h) = self.notice_whole(said, width, cx);
            Notice::Under(whole, h)
        })
    }

    fn settings_said(&self) -> Option<Said> {
        use olo_kit::{tr, words::tr as w};
        let path = &self.files.hosts;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(unread) = &self.settings_unread else {
            // (Started fresh: where the file it couldn't read is now, said whole, not in the
            // status line, where its name was cut. Until it is closed, or a save fails.)
            if let (None, Some(aside)) = (self.save_failed, &self.settings_aside) {
                let aside_name = aside.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                return Some(Said {
                    title: w("Armada Started Fresh").into(),
                    words: vec![
                        tr!("Armada put the settings it couldn’t read aside as {}, and saves its settings from now on.", crate::config::shown_path(aside)),
                        // (Renamed back while it runs, its next save would put This Computer's
                        // over it.)
                        tr!("To use it again, quit Armada and rename it back to {}.", name),
                    ],
                    short: tr!("{} is renamed {}", name, aside_name),
                    offers: Offers::Close,
                    done: true,
                    row: false,
                });
            }
            let why = match self.save_failed? {
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => w("The disk is full."),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => w("Armada may not write in its folder."),
                _ => w("The system wouldn’t write it."),
            };
            let said = format!("{why} {}", w("What you change is kept until Armada quits."));
            // (One sentence: its row in any window.)
            return Some(Said { title: w("Armada Couldn’t Save Its Settings").into(), words: vec![said.clone()], short: said, offers: Offers::Nothing, done: false, row: true });
        };
        let title = w("Armada Can’t Read Its Settings").to_owned();
        let held = w("Nothing is saved until the file reads again, mended by hand or by the version that wrote it, or until you start fresh.").to_owned();
        Some(match self.settings_notice {
            SettingsNotice::Unread => Said { title, words: vec![unread.said(path), held], short: unread.short(path), offers: Offers::StartFresh, done: false, row: false },
            SettingsNotice::Asking => {
                let aside = crate::config::aside_name(path);
                let aside = aside.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                Said {
                    title: w("Start Fresh?").into(),
                    words: vec![tr!(
                        "Armada renames the file it can’t read to {}, beside it, and saves its settings from now on: This Computer and what you’ve changed since it started. Rename the file back to use it again.",
                        aside
                    )],
                    short: tr!("{} is renamed {}", name, aside),
                    offers: Offers::Question,
                    done: false,
                    row: false,
                }
            }
            SettingsNotice::Changed => Said {
                title,
                words: vec![tr!("{} has changed since Armada read it. Open Armada again to read it.", crate::config::shown_path(path)), w("Nothing is saved until then.").into()],
                short: tr!("{} has changed · open Armada again", name),
                offers: Offers::Nothing,
                done: false,
                row: false,
            },
            SettingsNotice::NotMoved(kind) => {
                let why = match kind {
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => w("Armada couldn’t put the file aside: it may not write in its folder."),
                    _ => w("Armada couldn’t put the file aside: the system wouldn’t move it."),
                };
                Said { title, words: vec![unread.said(path), why.into()], short: unread.short(path), offers: Offers::StartFresh, done: false, row: false }
            }
        })
    }

    /// What the notice offers, as buttons (small, in its row); `hides`: with a Close first
    /// that puts the whole away again (shown from the menu bar's line), where it has no
    /// answer or Close of its own.
    fn notice_offers(&self, offers: &Offers, small: bool, hides: bool, cx: &mut Cx<Self>) -> Option<Element> {
        let sized = |b: Button| if small { b.small() } else { b };
        let hide = || self.notice_target(sized(Button::new("Close").on_click(cx.msg(Msg::HideSettingsNotice))));
        match offers {
            Offers::Nothing if hides => Some(olo_kit::widgets::button_row().child(hide()).into_element()),
            Offers::Nothing => None,
            Offers::StartFresh if hides => Some(olo_kit::widgets::button_row().child(hide()).child(sized(Button::new("Start Fresh…").on_click(cx.msg(Msg::StartFresh)))).into_element()),
            Offers::StartFresh => Some(olo_kit::widgets::button_row().child(self.notice_target(sized(Button::new("Start Fresh…").on_click(cx.msg(Msg::StartFresh))))).into_element()),
            Offers::Question => {
                let cancel = sized(Button::new("Cancel").default(true).on_click(cx.msg(Msg::KeepUnread)));
                Some(crate::confirmation_row(cx, sized(Button::new("Start Fresh").on_click(cx.msg(Msg::PutAside))), self.notice_target(cancel), Msg::KeepUnread))
            }
            // (Not the default: a page's stays the window's.)
            Offers::Close => Some(olo_kit::widgets::button_row().child(self.notice_target(sized(Button::new("Close").on_click(cx.msg(Msg::CloseFreshNotice))))).into_element()),
        }
    }

    /// The whole of it: [`crate::beos_alert_card`] (a warning's, or the Vault's notice's
    /// "info" and accent for word of something done), `width` the window's, and its height,
    /// measured as the card lays it out (its title and sentences wrapped to its column).
    fn notice_whole(&self, said: Said, width: f32, cx: &mut Cx<Self>) -> (Element, f32) {
        let (card, card_h) = self.notice_card(said, width, false, cx);
        let h = m::SPACING + card_h;
        (div().w_full().flex_shrink_0().h(px(h)).px(px(m::SPACING)).pt(px(m::SPACING)).child(self.notice_target(card)).into_element(), h)
    }

    /// The whole's card, and its height, `width` the window's (`hides`: [`Self::notice_offers`]).
    fn notice_card(&self, said: Said, width: f32, hides: bool, cx: &mut Cx<Self>) -> (Element, f32) {
        // (The card's column: the window less the notice's sides, the card's insets, its
        // mark and the gap beside it.)
        let column = width - 2.0 * m::SPACING - (m::CARD_INSET + 2.0) - m::CARD_INSET - 32.0 - m::SPACING;
        let mut tall = lines(&said.title, FontWeight::BOLD, style::PLAIN_SIZE, column) * style::PLAIN_SIZE * style::LINE_HEIGHT;
        for words in &said.words {
            tall += m::TIGHT + lines(words, FontWeight::NORMAL, style::SMALL_SIZE, column) * style::SMALL_SIZE * style::LINE_HEIGHT;
        }
        let offers = self.notice_offers(&said.offers, false, hides, cx);
        if let Some(offers) = &offers {
            tall += m::TIGHT + 2.0 + m::CONTROL_HEIGHT + m::CARD_INSET - m::STACK + if offers.holds_default_key() { olo_kit::widgets::DEFAULT_RING } else { 0.0 };
        }
        let card_h = 2.0 * m::STACK + tall.max(32.0);
        let body = said.words.into_iter().map(|words| olo_kit::widgets::StringView::new(words).small(true).dim(true).wrap(true).into_element()).collect();
        let (icon, accent) = if said.done { ("info", theme::palette().keyboard_navigation) } else { ("warning", olo_kit::widgets::WARNING_AMBER) };
        (self.notice_target(crate::beos_alert_card_opt("settings-notice", icon, accent, said.title, body, offers)), card_h)
    }

    /// Its form in the menu bar's line, `width` the window's and the bar's titles ending at
    /// `titles_end`: the mark and the title (which, clicked, shows the whole below the bar),
    /// the few words cut (whole in their tip, and as the alert's value to agents), and its
    /// buttons where they fit whole beside the title, else only in the whole. Its words go
    /// first, then its buttons; the title is cut only where the line hasn't room even for it.
    fn notice_line(&self, said: Said, width: f32, titles_end: f32, inset: f32, cx: &mut Cx<Self>) -> Notice {
        use olo_kit::{InteractiveElement as _, menu::BAR_HEIGHT, widgets::StringView};
        let p = theme::palette();
        let x = titles_end + m::SPACING;
        let room = line_room(width, titles_end, inset);
        let mark = if said.done { 0.0 } else { 8.0 + m::TIGHT };
        let title_w = f32::from(style::text_width(said.title.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD))) + 1.0;
        let (labels, ringed) = said.offers.labels();
        let buttons_w = labels.iter().map(|label| olo_kit::widgets::button_width(label, true)).sum::<f32>()
            + m::TIGHT * labels.len().saturating_sub(1) as f32
            + if ringed { olo_kit::widgets::DEFAULT_RING } else { 0.0 };
        let buttons_fit = !labels.is_empty() && mark + title_w + m::TIGHT + buttons_w <= room;
        let whole = said.words.join(" ");
        let title = said.title.clone();
        let mut line = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .w(px(room))
            .h(px(BAR_HEIGHT))
            .children((!said.done).then(|| crate::status_mark_el(crate::StatusMark::Warning, p.menu_background)))
            .child(
                // (As wide as its words, given way only where the line is narrower: a cut
                // string has no width of its own to be laid out to.)
                div().relative().w(px(title_w)).flex_shrink().min_w_0().child(StringView::new(said.title.clone()).bold(true).cut(true).height(m::LABEL_ROW)).child(
                    olo_kit::widgets::control("settings-notice-title", 0.0, 0.0, |_, _, _| {})
                        .fills()
                        .pointing()
                        .agent("Button", title.clone(), None)
                        .tip(whole.clone())
                        .on_click(cx.msg(Msg::ShowSettingsNotice)),
                ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .child(StringView::new(said.short.clone()).small(true).dim(true).cut(true))
                    .child(olo_kit::widgets::control("settings-notice-words", 0.0, 0.0, |_, _, _| {}).fills().tip(whole.clone())),
            );
        // (Its buttons in the whole alone while that is shown: one question's buttons, one
        // default.)
        if buttons_fit
            && !self.settings_notice_shown
            && let Some(offers) = self.notice_offers(&said.offers, true, false, cx)
        {
            line = line.child(div().flex_shrink_0().child(offers));
        }
        let line = line.into_element().agent("Alert", title).agent_value(whole);
        // (Shown, or asking, which only the whole can where the line hasn't its buttons.)
        let shown = self.settings_notice_shown || (!buttons_fit && self.settings_notice == SettingsNotice::Asking);
        let whole = shown.then(|| Box::new(self.notice_card(said, width, true, cx).0));
        Notice::Line { line: self.notice_target(line), x, width: room, whole }
    }

    /// Its row: a warning's mark, the title (to two fifths of the row), the few words cut
    /// (whole in their tip, and as the alert's value to agents), and its buttons whole.
    fn notice_row(&self, said: Said, width: f32, cx: &mut Cx<Self>) -> (Element, f32) {
        use olo_kit::{InteractiveElement as _, widgets::StringView};
        let p = theme::palette();
        let title_w = (f32::from(style::text_width(said.title.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::BOLD))) + 1.0).min((width * 0.4).max(80.0));
        let whole = said.words.join(" ");
        let offers = self.notice_offers(&said.offers, true, false, cx);
        let row_h = m::LABEL_ROW.max(if offers.is_some() { olo_kit::widgets::SMALL_BUTTON_HEIGHT } else { 0.0 });
        let words = div()
            .relative()
            .flex_1()
            .min_w_0()
            .child(StringView::new(said.short).small(true).dim(true).cut(true))
            .child(olo_kit::widgets::control("settings-notice-words", 0.0, 0.0, |_, _, _| {}).fills().tip(whole.clone()));
        let row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(m::TIGHT))
            .w_full()
            .h(px(row_h))
            .children((!said.done).then(|| crate::status_mark_el(crate::StatusMark::Warning, p.panel_background)))
            .child(div().flex_shrink_0().w(px(title_w)).child(StringView::new(said.title.clone()).bold(true).cut(true).height(m::LABEL_ROW)))
            .child(words)
            .children(offers.map(|offers| div().flex_shrink_0().child(offers)));
        let accent = if said.done { p.keyboard_navigation } else { olo_kit::widgets::WARNING_AMBER };
        let card = crate::olo_card_alert_compact("settings-notice", None, Some(accent), row).agent("Alert", said.title).agent_value(whole);
        // (Its card's insets, 8 points each way, `olo_card_alert_compact`.)
        let h = m::TIGHT + 2.0 * 8.0 + row_h;
        (div().w_full().flex_shrink_0().h(px(h)).px(px(m::SPACING)).pt(px(m::TIGHT)).child(self.notice_target(card)).into_element(), h)
    }
}

/// How many lines `text` takes wrapped to `width` in the interface's font of `weight` at
/// `size`: as a wrapped `StringView` lays it out.
fn lines(text: &str, weight: FontWeight, size: f32, width: f32) -> f32 {
    let mut wrapper = olo_kit::text_system().line_wrapper(style::ui_font(weight), px(size));
    text.split('\n').map(|line| 1 + wrapper.wrap_line(&[olo_kit::LineFragment::text(line)], px(width.max(1.0))).count()).sum::<usize>() as f32
}
