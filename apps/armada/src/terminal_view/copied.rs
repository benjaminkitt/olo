//! What a program in a terminal on the host copies (OSC 52, as Claude Code's `/copy`, a
//! remote vim's or tmux's yank), on the clipboard of the person at that terminal
//! (ARMADA-HOST-1 B).
//!
//! The host's daemon keeps a terminal's newest copy and offers it to the apps connected
//! (`ServerPush::PtyCopied`: never its text); the app showing that terminal asks this view
//! whether its person asked for it ([`TerminalView::copy_offered`]), takes it from the
//! daemon if so, and gives it here to be put on the clipboard
//! ([`TerminalView::program_copied`]). A person asked for it where the terminal may be
//! written in by them (a person's own shell, or an agent's they unlocked) and they are at
//! it: the keyboard is in it, or this app was the last to type there. A locked terminal's
//! program copies nothing, and says nothing of it: nobody there has asked it for anything,
//! and an agent's program would otherwise set its person's clipboard by itself (or fill
//! their terminal with notices). An agent's terminal says whether the clipboard accepted
//! the copy and how much was copied. A person's own shell stays quiet, as in Olo Rex
//! Client and Olo Terminal. What a program asks of the clipboard is never told
//! it: neither the host's terminal nor this one answers a read.

use std::sync::Arc;

use olo_kit::Cx;

use super::{Lock, TerminalView};

impl TerminalView {
    /// Whether the person at this terminal takes what its program copied: `bytes` long,
    /// too long to have been kept (`too_long`: the clipboard stays as it was, and they are
    /// told), this app the last to type in it (`typed_last`), in `whose` terminal (an
    /// agent's name, for what is said).
    pub fn copy_offered(&mut self, bytes: u64, too_long: bool, typed_last: bool, whose: &str, cx: &mut Cx<Self>) -> bool {
        if !self.takes_copies() || !(typed_last || self.focus.is_focused(cx)) {
            return false;
        }
        if too_long {
            let (size, most) = (olo_kit_base::files::format_size(bytes), olo_kit_base::files::format_size(olo_armada_proto::PTY_COPY_MOST as u64));
            let said = match self.lock {
                Lock::Unlocked(_) => olo_kit::tr!("{}’s terminal copied {}: more than a terminal’s copy can be ({}), so your clipboard is as it was.", whose, size, most),
                _ => olo_kit::tr!("The terminal copied {}: more than a terminal’s copy can be ({}), so your clipboard is as it was.", size, most),
            };
            self.show_notice(said, cx);
            return false;
        }
        true
    }

    /// What its program copied, taken: on the clipboard, where the terminal still takes
    /// copies (locked meanwhile, it doesn't), and said for an agent's.
    pub fn program_copied(&mut self, text: String, whose: &str, cx: &mut Cx<Self>) {
        if !self.takes_copies() {
            return;
        }
        if matches!(self.lock, Lock::Open) {
            olo_kit::clipboard::write(olo_kit::ClipboardItem::new_string(text));
            return;
        }
        let chars = text.chars().count() as u64;
        let said = olo_kit::words::fill(
            &olo_kit::words::count(chars, "Copied from {0}’s terminal: 1 character", "Copied from {0}’s terminal: {1} characters"),
            &[&whose, &olo_kit::style::thousands(chars as usize)],
        );
        let pending = Arc::new(());
        self.pending_copy = Some(pending.clone());
        let (terminal, visit) = (cx.view_handle(), self.pastes.visit);
        olo_kit::clipboard::write_then(olo_kit::ClipboardItem::new_string(text), move |accepted| {
            terminal.update(move |view, cx| {
                if view.pending_copy.take_if(|p| Arc::ptr_eq(p, &pending)).is_some() && view.pastes.visit == visit && matches!(view.lock, Lock::Unlocked(_)) {
                    view.show_notice(if accepted { said } else { olo_kit::words::tr("Couldn’t be copied").to_owned() }, cx);
                }
            });
        });
    }

    /// Whether a copy of its program's may reach its person: a terminal they may write in.
    fn takes_copies(&self) -> bool {
        matches!(self.lock, Lock::Open | Lock::Unlocked(_))
    }
}
