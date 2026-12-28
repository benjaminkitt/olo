//! A message's whole conversation, in Activity's preview: the message chosen in the list in
//! full on a lifted ground, every other one as a line whose words are a link to it.

use olo_armada_proto::pin_board::ReceiptState;
use olo_armada_proto::replies::ThreadMessage;
use olo_kit::ScrollHandle;
use olo_kit::widgets::ScrollView;

use super::super::*;
use super::drawer::{HEAD_ROW, Head, WORDS_AT, files_row, receipt_of, receipt_row, value_of};
use crate::message_words::{MessageWords, WIDEST, first_words};
use crate::pins::comments::{author_mark, receipt_mark, when_said};

/// Where a message's mark is, from the well's inner edge.
const MARK_AT: f32 = 18.0;
/// A message of one line, and the room over the first and under the last.
const LINE: f32 = 22.0;
const PADDING: f32 = 8.0;
/// The ground of the message in full: how far in from the well's sides it is, the gap over and
/// under it, and the room in it over its head and under its words.
const GROUND_IN: f32 = 10.0;
const GROUND_GAP: f32 = 4.0;
const GROUND_PAD: (f32, f32) = (5.0, 8.0);
/// The cross at the end of a line whose message wasn't delivered.
const LOST: f32 = 6.0;
/// The least words a line shows before the name gives way.
const LEAST_WORDS: f32 = 60.0;

/// The room over message `i`.
fn over(i: usize) -> f32 {
    if i == 0 { PADDING } else { 0.0 }
}

/// What a [`Thread`] tells the window.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ThreadEvent {
    /// The message of event `0` is chosen in the list.
    Choose(u64),
}

pub(crate) enum ThreadMsg {
    Choose(u64),
}

pub(crate) struct Thread {
    messages: Rc<Vec<ThreadMessage>>,
    /// How many messages the conversation has, where the host gave only some.
    of: Option<u32>,
    chosen: String,
    width: f32,
    /// The words of the message in full.
    words: Option<(String, Child<MessageWords>)>,
    scroll: ScrollHandle,
    /// It is still to be scrolled to the message in full, how often it was, for its end to be
    /// told again.
    to_place: bool,
    places: u64,
}

impl Thread {
    pub(crate) fn new() -> Thread {
        Thread { messages: Rc::default(), of: None, chosen: String::new(), width: 0.0, words: None, scroll: ScrollHandle::new(), to_place: false, places: 0 }
    }

    /// Message `id` of the conversation it shows, and how many that has.
    pub(crate) fn message(&self, id: &str) -> Option<(&ThreadMessage, usize)> {
        self.messages.iter().find(|m| m.id == id).map(|m| (m, self.of.map_or(self.messages.len(), |of| of as usize)))
    }

    /// Message `chosen` of the conversation shown in full, `width` across the well. `messages`:
    /// the conversation as the host said it now, where it did, and how many it has where that
    /// is more.
    pub(crate) fn set(&mut self, messages: Option<(&[ThreadMessage], Option<u32>)>, chosen: &str, width: f32, cx: &mut Cx<Self>) {
        if let Some((_, of)) = messages {
            self.of = of;
        }
        let other = messages.map(|(m, _)| m).filter(|m| **m != **self.messages);
        if other.is_none() && self.chosen == chosen && self.width == width {
            return;
        }
        if let Some(messages) = other {
            self.messages = Rc::new(messages.to_vec());
        }
        if self.chosen != chosen {
            self.chosen = chosen.to_owned();
            self.to_place = true;
            self.places += 1;
        }
        self.width = width;
        cx.invalidate();
    }

    /// Laid out: the message in full at the top, one line of what came before it over it. (All
    /// of a conversation that fits is in view as it is.)
    fn laid_out(&mut self, cx: &mut Cx<Self>) {
        if !self.to_place {
            return;
        }
        let Some(at) = self.messages.iter().position(|m| m.id == self.chosen) else { return };
        let to = match at.checked_sub(1) {
            None | Some(0) => px(0.0),
            Some(before) => match self.scroll.bounds_for_item(before) {
                Some(line) => -line.top(),
                None => return,
            },
        };
        self.to_place = false;
        self.scroll.set_offset(cx, point(px(0.0), to));
    }

    /// The message chosen, `inner` across the well.
    fn whole(&mut self, i: usize, inner: f32, cx: &mut Cx<Self>) -> Element {
        let message = &self.messages[i];
        let p = theme::palette();
        let ground = olo_theme::mix(p.document_background, p.list_selected_background, 0.35);
        let across = (inner - 2.0 * GROUND_IN).max(1.0);
        let mark_at = MARK_AT - GROUND_IN;
        let words_w = (across - mark_at - WORDS_AT - m::SPACING).clamp(40.0, WIDEST);
        if self.words.as_ref().is_none_or(|(id, _)| *id != message.id) {
            let (said, scroll) = (format!("thread message {}", message.id), self.scroll.clone());
            self.words = Some((message.id.clone(), cx.new_view(move |_| MessageWords::new(said, false, Some(&scroll)))));
        }
        let words = &self.words.as_ref().expect("made above").1;
        words.update(cx, |w, cx| w.set(&message.text, words_w, ground, cx));
        let head = Head::of(message, message.new, mark_at, ground);
        let head_w = head.width().min(across);
        // (To an agent that has left the project, this is the one place that says so: it has no
        // page. Only such a message has that state.)
        let stands = receipt_of(&self.messages, i, false);
        let mut value = value_of(message, message.new);
        value.extend(stands.iter().map(|(_, said)| said.clone()));
        let node = (message.text.clone(), value.join(", "));
        let under = canvas(move |g, b| {
            style::fill_rect(g, style::snap(g, b), style::c(ground));
            g.agent(olo_kit::agent::Node {
                role: "ListItem",
                name: Some(node.0.clone().into()),
                value: Some(node.1.clone().into()),
                bounds: b,
                enabled: true,
                checked: Some(true),
                ..Default::default()
            });
        })
        .absolute()
        .inset_0();
        div()
            .w_full()
            .flex_shrink_0()
            .px(px(GROUND_IN))
            .pt(px(GROUND_GAP + over(i)))
            .pb(px(GROUND_GAP))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .w_full()
                    .pt(px(GROUND_PAD.0))
                    .pb(px(GROUND_PAD.1))
                    .child(under)
                    .child(div().h(px(HEAD_ROW)).child(head.draw(head_w)))
                    .child(div().pl(px(mark_at + WORDS_AT)).child(words.element()))
                    .children(files_row(message, words_w).map(|files| files.pl(px(mark_at + WORDS_AT))))
                    .children(stands.map(|(state, said)| receipt_row(state, said, mark_at, words_w, ground))),
            )
            .into_element()
    }

    /// Another message, in a line: its words a link where the list can show it. One that wasn't
    /// delivered says so here too, in a mark; chosen, in words.
    fn line(&self, i: usize, inner: f32, cx: &mut Cx<Self>) -> Element {
        let message = &self.messages[i];
        let (name, when, words) = (message.from.name().to_owned(), when_said(message.at), first_words(&message.text));
        let agent = !message.from.is_person();
        let room = (inner - MARK_AT - WORDS_AT - m::SPACING).clamp(1.0, WIDEST);
        let (bold, plain) = (style::ui_font(FontWeight::BOLD), style::ui_font(FontWeight::NORMAL));
        let wide = |text: &str, size: f32, font: &olo_kit::Font| f32::from(style::text_width(SharedString::from(text.to_owned()), size, font.clone())).ceil();
        let when_w = wide(&when, style::SMALL_SIZE, &plain);
        let lost = receipt_of(&self.messages, i, false).filter(|(state, _)| *state == ReceiptState::NotDelivered);
        let end_w = when_w + if lost.is_some() { m::MARK_GAP + LOST } else { 0.0 };
        let rest = room - end_w - 2.0 * m::MARK_GAP;
        let name_w = wide(&name, style::PLAIN_SIZE, &bold).min((rest - LEAST_WORDS).max(20.0));
        let words_w = wide(&words, style::PLAIN_SIZE, &plain).min((rest - name_w).max(1.0));
        let said = name.clone();
        let who = canvas(move |g, b| {
            let p = theme::palette();
            author_mark(g, point(b.left() + px(MARK_AT), b.center().y), agent, &said, &said, p.document_background);
            let baseline = style::baseline_at(g, b.center().y, style::PLAIN_SIZE);
            style::label_on_baseline_fit(
                g,
                b.left() + px(MARK_AT + WORDS_AT),
                baseline,
                style::Align::Left,
                said.clone(),
                style::PLAIN_SIZE,
                style::ui_font(FontWeight::BOLD),
                style::c(p.document_text),
                px(name_w),
            );
        })
        .paint_key(style::key(("thread-who", &name, agent, name_w.to_bits())))
        .w(px(MARK_AT + WORDS_AT + name_w))
        .h(px(LINE))
        .flex_shrink_0();
        let mut value = value_of(message, message.new);
        value.extend(lost.iter().map(|(_, said)| said.clone()));
        let value = value.join(", ");
        let (shown, seq) = (words.clone(), message.seq);
        let link = olo_kit::widgets::control(format!("thread message {}", message.id), words_w, LINE, move |g, b, state| {
            let p = theme::palette();
            let ink = if seq.is_some() { style::link_ink(&p, p.document_background) } else { style::c(p.document_text) };
            let baseline = style::baseline_at(g, b.center().y, style::PLAIN_SIZE);
            let r = style::label_on_baseline_fit(g, b.left(), baseline, style::Align::Left, shown.clone(), style::PLAIN_SIZE, style::ui_font(FontWeight::NORMAL), ink, b.size.width);
            if seq.is_some() && (state.hovered || state.focused) {
                style::hline(g, r.left(), r.right(), r.bottom() - px(1.0), if state.focused { style::c(p.keyboard_navigation) } else { ink });
            }
        })
        .look((&words, seq.is_some()));
        let link = match seq {
            Some(seq) => link.focusable().pointing().agent_value("Link", message.text.clone(), value).on_click(cx.msg_with(move |_| ThreadMsg::Choose(seq))).into_element(),
            // (Its event has gone, or it is an agent's last words: the list has no row of it.)
            None => link.agent_value("ListItem", message.text.clone(), value).into_element(),
        };
        let lost = lost.is_some();
        let at = canvas(move |g, b| {
            let p = theme::palette();
            if lost {
                let (quiet, failed) = (style::secondary_on(&p, p.document_background), style::c(olo_theme::readable(p.failure, p.document_background, 4.5)));
                receipt_mark(g, point(b.right() - px(LOST / 2.0), b.center().y), ReceiptState::NotDelivered, quiet, failed);
            }
            let baseline = style::baseline_at(g, b.center().y, style::PLAIN_SIZE);
            style::label_on_baseline(g, b.left(), baseline, style::Align::Left, when.clone(), style::SMALL_SIZE, style::ui_font(FontWeight::NORMAL), style::secondary_on(&p, p.document_background));
        })
        .w(px(end_w))
        .h(px(LINE))
        .flex_shrink_0();
        div().flex().flex_row().w_full().h(px(LINE + over(i))).pt(px(over(i))).flex_shrink_0().gap(px(m::MARK_GAP)).child(who).child(link).child(at).into_element()
    }
}

impl View for Thread {
    type Message = ThreadMsg;

    fn message(&mut self, message: ThreadMsg, cx: &mut Cx<Self>) {
        let ThreadMsg::Choose(seq) = message;
        cx.emit(ThreadEvent::Choose(seq));
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let scale = cx.scale_factor();
        let inner = self.width - 4.0 * style::line_pixels(scale) / scale - olo_kit::widgets::SCROLL_BAR;
        let chosen = self.messages.iter().position(|m| m.id == self.chosen);
        let items: Vec<Element> = (0..self.messages.len()).map(|i| if Some(i) == chosen { self.whole(i, inner, cx) } else { self.line(i, inner, cx) }).collect();
        // (Told as what is over it is laid out; another message chosen has it told again.)
        let end = div().id(format!("thread end {}", self.places)).w_full().h(px(PADDING)).flex_shrink_0().on_bounds_changed(cx.listener(|this: &mut Thread, _: &Bounds<Pixels>, cx| this.laid_out(cx)));
        div().size_full().agent("List", olo_kit::words::tr("Messages")).child(ScrollView::new(&self.scroll).background(p.document_background).children(items).child(end)).into_element()
    }
}
