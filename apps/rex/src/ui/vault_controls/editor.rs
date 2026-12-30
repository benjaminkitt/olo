//! A separate protected window keeps the keyboard with the private fields
//! even if the app changes its layout while the person types.

use super::*;
use olo_secret_vault::{MAX_NAME_BYTES, MAX_SECRET_BYTES};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Editing {
    active: Arc<AtomicBool>,
    window: WindowHandle<Editor>,
    pub(super) action: Tool,
    copies: Arc<AtomicBool>,
}

impl Editing {
    pub(super) fn raise(&self) {
        windows::raise_panel(&self.window);
    }

    pub(super) fn allow_copies(&self, allowed: bool) {
        if self.copies.swap(allowed, Ordering::AcqRel) != allowed {
            self.window.update(|_, cx| cx.invalidate());
        }
    }
}

impl Drop for Editing {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.window.messenger().send(Edit::Invalidated);
    }
}

pub(super) fn open(owner: &mut Vault, drafts: Vec<Draft>, cx: &Cx<Vault>) -> Editing {
    let send = cx.messenger();
    let active = Arc::new(AtomicBool::new(true));
    let current = active.clone();
    let revision = owner.status.revision;
    let lock_epoch = owner.status.lock_epoch;
    let stored_revision = owner.status.stored_revision;
    let copies = Arc::new(AtomicBool::new(owner.layout.tools.contains(&Tool::New)));
    let can_copy = copies.clone();
    let client = owner.client.clone();
    let approval = owner.approval.clone();
    owner.token = owner.token.wrapping_add(1);
    let token = owner.token;
    let rex = owner.layout.rex;
    let (action, title) = if drafts.first().is_some_and(|d| d.id.is_none()) { (Tool::New, "New Secret") } else { (Tool::Edit, "Edit Secrets") };
    let options = WindowOptions::alert(title, 480., 1.).closes_with_parent();
    let window = olo_kit::open_window_over(cx.window_id(), options, move |cx: &mut Cx<Editor>| {
        agent::protect(cx, true);
        let name = text_field(cx, |f| f.name("Name").private_input().no_controls().keeps_enter());
        let value = text_field(cx, |f| f.name("Secret value").private_input().password(true).keeps_enter());
        for (child, field, limit) in [(&name, Field::Name, MAX_NAME_BYTES), (&value, Field::Value, MAX_SECRET_BYTES)] {
            child.update(cx, |f, _| f.set_byte_limit(Some(limit)));
            cx.subscribe(child, move |v, _: &widgets::ByteLimitExceeded, cx| v.changed(field, true, cx));
            cx.subscribe(child, move |v, event: &TextFieldEvent, cx| match event {
                TextFieldEvent::Changed => v.changed(field, false, cx),
                TextFieldEvent::Entered if field == Field::Name => v.value.focus(cx),
                TextFieldEvent::Entered => v.save(cx),
                _ => {}
            });
        }
        let mut editor = Editor {
            title,
            focus: FocusHandle::new(),
            name,
            value,
            drafts,
            current: 0,
            problem: None,
            error: None,
            job: None,
            revision,
            stored_revision,
            lock_epoch,
            can_copy,
            conflict: false,
            copying: false,
            client,
            approval,
            rex,
            active: current,
            finished: Some(Box::new(move || {
                send.send(Event::EditorClosed(token));
            })),
        };
        editor.show_draft(cx);
        cx.activate_window();
        editor
    });
    Editing { active, window, action, copies }
}

enum Edit {
    Invalidated,
    Move(usize),
    Add,
    Remove,
    Save,
    Copy,
    Close,
    Saved(Field, Result<(), Failure>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Value,
}

#[derive(Clone, Copy)]
enum Problem {
    MissingName,
    LongName,
    Controls,
    MissingValue,
    LongValue,
}

impl Problem {
    fn field(self) -> Field {
        match self {
            Self::MissingName | Self::LongName | Self::Controls => Field::Name,
            Self::MissingValue | Self::LongValue => Field::Value,
        }
    }

    fn caption(self) -> &'static str {
        match self {
            Self::MissingName => tr!("Enter a name."),
            Self::LongName => tr!("Keep the name within 256 bytes."),
            Self::Controls => tr!("Remove hidden control characters from the name."),
            Self::MissingValue => tr!("Enter a secret value."),
            Self::LongValue => tr!("Keep the secret value within 64 KiB."),
        }
    }
}

impl Draft {
    fn rejected(&self) -> Option<Problem> {
        if self.name_rejected {
            Some(Problem::LongName)
        } else if self.value_rejected {
            Some(Problem::LongValue)
        } else {
            None
        }
    }

    fn problem(&self) -> Option<Problem> {
        if let Some(problem) = self.rejected() {
            Some(problem)
        } else if self.name.is_empty() {
            Some(Problem::MissingName)
        } else if self.name.len() > MAX_NAME_BYTES {
            Some(Problem::LongName)
        } else if olo_secret_vault::check_entry_name(&self.name).is_err() {
            Some(Problem::Controls)
        } else if self.id.is_none() && self.value.is_empty() {
            Some(Problem::MissingValue)
        } else if self.value.len() > MAX_SECRET_BYTES {
            Some(Problem::LongValue)
        } else {
            None
        }
    }
}

struct Editor {
    title: &'static str,
    focus: FocusHandle,
    name: Child<TextField>,
    value: Child<TextField>,
    drafts: Vec<Draft>,
    current: usize,
    problem: Option<Problem>,
    error: Option<String>,
    job: Option<JoinHandle<()>>,
    revision: u64,
    stored_revision: u64,
    lock_epoch: u64,
    can_copy: Arc<AtomicBool>,
    conflict: bool,
    copying: bool,
    client: Client,
    approval: Option<Approval>,
    rex: bool,
    active: Arc<AtomicBool>,
    finished: Option<Box<dyn FnOnce()>>,
}

impl Editor {
    fn inputs(&mut self, enabled: bool, clear: bool, cx: &mut Cx<Self>) {
        for field in [&self.name, &self.value] {
            field.update(cx, |f, cx| {
                if clear {
                    f.clear_secret(cx);
                }
                f.set_enabled(enabled, cx);
            });
        }
        if clear {
            self.drafts.clear();
        }
    }

    fn ready(&self, cx: &Cx<Self>) -> bool {
        self.active.load(Ordering::Acquire) && self.approval.as_ref().is_none_or(Approval::current) && self.job.is_none() && cx.is_window_active() && !agent::invoking()
    }

    fn stop(&mut self, cx: &mut Cx<Self>) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.inputs(false, true, cx);
    }
}

impl View for Editor {
    type Message = Edit;

    fn message(&mut self, event: Edit, cx: &mut Cx<Self>) {
        match event {
            Edit::Invalidated => {
                self.stop(cx);
                // The cleared fields cannot keep focus. Keep the private
                // window in front until the person dismisses it.
                self.focus.focus(cx);
                self.error = Some(tr!("The vault closed and cleared this draft.").to_owned());
            }
            Edit::Close => cx.request_close(),
            Edit::Move(index) if self.ready(cx) && index < self.drafts.len() => {
                self.keep_draft(cx);
                self.current = index;
                self.error = None;
                self.show_draft(cx);
            }
            Edit::Add if self.creating() && self.ready(cx) && self.validate(cx) => {
                self.current = self.drafts.len();
                self.drafts.push(Draft::default());
                self.error = None;
                self.show_draft(cx);
            }
            Edit::Remove if self.creating() && self.ready(cx) && self.drafts.len() > 1 => {
                self.drafts.remove(self.current);
                self.current = self.current.min(self.drafts.len() - 1);
                self.error = None;
                self.show_draft(cx);
            }
            Edit::Copy if self.conflict && self.ready(cx) && self.can_copy.load(Ordering::Acquire) => {
                // Never copy the stored values or permissions. Only a
                // value entered into this draft can go into a new entry.
                self.keep_draft(cx);
                for draft in &mut self.drafts {
                    draft.id = None;
                }
                self.copying = true;
                self.conflict = false;
                self.title = "New Secret";
                cx.set_window_title(words::of(self.title));
                self.error = None;
                self.current = self.drafts.iter().position(|draft| draft.value.is_empty()).unwrap_or(0);
                self.show_draft(cx);
            }
            Edit::Save => self.save(cx),
            Edit::Saved(field, result) if self.job.take().is_some() => match result {
                Ok(()) => cx.request_close(),
                Err(error) => {
                    self.inputs(true, false, cx);
                    self.conflict = error == Failure::DraftChanged;
                    self.error = Some(error.caption());
                    self.focus_field(field, cx);
                }
            },
            _ => {}
        }
        cx.invalidate();
    }

    fn window_closing(&mut self, cx: &mut Cx<Self>) {
        self.stop(cx);
        if let Some(done) = self.finished.take() {
            done();
        }
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let available = self.job.is_none() && self.active.load(Ordering::Acquire);
        let copies = self.can_copy.load(Ordering::Acquire);
        let hint = match self.drafts.first() {
            Some(draft) if self.drafts.len() > 1 && draft.id.is_none() => tr!("Entry {} of {}.", self.current + 1, self.drafts.len()),
            Some(_) if self.drafts.len() > 1 => tr!("Entry {} of {}. Leave the value blank to keep it.", self.current + 1, self.drafts.len()),
            Some(draft) if draft.id.is_some() => tr!("Leave the value blank to keep it.").to_owned(),
            Some(_) if self.rex => tr!("New entries stay private until you share them.").to_owned(),
            _ => tr!("This entry stays in this app’s vault.").to_owned(),
        };
        let divider = TextControl::label_room("Secret value").max(TextControl::label_room("Name"));
        let mut group = div()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .child(widgets::alert::alert_title(self.title))
            .child(TextControl::new(cx, &self.name).label("Name").divider(divider))
            .child(TextControl::new(cx, &self.value).label("Secret value").divider(divider));
        let mut buttons = widgets::button_row().flex_wrap();
        if self.drafts.len() > 1 {
            buttons = buttons
                .child(Button::new("Previous").enabled(available && self.current > 0).on_click(cx.msg_with({
                    let prev = self.current.saturating_sub(1);
                    move |_: &ClickEvent| Edit::Move(prev)
                })))
                .child(Button::new("Next").enabled(available && self.current + 1 < self.drafts.len()).on_click(cx.msg_with({
                    let next = self.current + 1;
                    move |_: &ClickEvent| Edit::Move(next)
                })));
        }
        group = if available && self.conflict && copies {
            group.child(widgets::inline_error(tr!("An entry or its access changed. Save a private copy of your changes, or close this window and choose Edit again.")))
        } else if available && (self.conflict || self.copying && !copies) {
            group.child(widgets::inline_error(Failure::DraftChanged.caption()))
        } else if available && let Some(problem) = self.problem {
            group.child(widgets::inline_error(problem.caption()))
        } else if let Some(error) = &self.error {
            group.child(widgets::inline_error(error.clone()))
        } else if self.job.is_some() {
            group.child(StringView::new("Saving…"))
        } else if self.copying {
            group.child(StringView::new(hint).dim(true).lines(2)).child(StringView::new("Each new entry needs a value. These copies start with no access grants.").lines(3))
        } else {
            group.child(StringView::new(hint).dim(true).lines(3))
        };
        if self.creating() {
            if self.drafts.len() > 1 {
                group = group.child(buttons);
            }
            buttons = widgets::button_row().flex_wrap().child(Button::new("Add Another").enabled(available).on_click(cx.msg_with(|_: &ClickEvent| Edit::Add)));
            if self.drafts.len() > 1 {
                buttons = buttons.child(Button::new("Remove Entry").enabled(available).on_click(cx.msg_with(|_: &ClickEvent| Edit::Remove)));
            }
        }
        buttons = buttons.child(Button::new("Cancel").on_click(cx.msg_with(|_: &ClickEvent| Edit::Close)));
        if self.conflict && available && copies {
            buttons = buttons.child(Button::new("Save a Copy…").on_click(cx.msg_with(|_: &ClickEvent| Edit::Copy)));
        } else if !self.conflict && (!self.copying || copies) {
            buttons = buttons.child(Button::new("Save").enabled(available).on_click(cx.msg_with(|_: &ClickEvent| Edit::Save)));
        }
        widgets::alert::AlertFrame::new("key").child(group).child(div().pt(px(m::SECTION)).child(buttons)).into_element().track_focus(&self.focus).capture_key_down(cx.listener(
            |v, event: &KeyDownEvent, cx| {
                let key = &event.keystroke;
                if key.composing {
                    return;
                }
                match key.key.to_ascii_lowercase().as_str() {
                    "escape" => cx.request_close(),
                    "s" if key.modifiers.control => v.save(cx),
                    "n" if key.modifiers.control && v.creating() => v.message(Edit::Add, cx),
                    "pageup" if v.current > 0 => v.message(Edit::Move(v.current - 1), cx),
                    "pagedown" => v.message(Edit::Move(v.current + 1), cx),
                    _ => return,
                }
                cx.stop_propagation();
            },
        ))
    }
}

impl Editor {
    fn focus_field(&self, field: Field, cx: &mut Cx<Self>) {
        match field {
            Field::Name => self.name.focus(cx),
            Field::Value => self.value.focus(cx),
        }
    }

    fn changed(&mut self, field: Field, rejected: bool, cx: &mut Cx<Self>) {
        let Some(draft) = self.drafts.get_mut(self.current) else { return };
        match field {
            Field::Name => draft.name_rejected = rejected,
            Field::Value => draft.value_rejected = rejected,
        }
        if rejected || self.problem.is_some_and(|p| p.field() == field) {
            self.problem = draft.rejected();
            cx.invalidate();
        }
    }

    fn show_draft(&mut self, cx: &mut Cx<Self>) {
        let Some(draft) = self.drafts.get(self.current) else { return };
        self.name.update(cx, |field, cx| {
            field.clear_secret(cx);
            field.set_text(draft.name.clone(), cx);
        });
        self.value.update(cx, |field, cx| {
            field.clear_secret(cx);
            field.set_text(draft.value.as_str(), cx);
        });
        self.problem = draft.rejected();
        let field = if self.copying && !draft.name.is_empty() && draft.value.is_empty() { Field::Value } else { Field::Name };
        self.focus_field(self.problem.map_or(field, Problem::field), cx);
    }

    fn keep_draft(&mut self, cx: &Cx<Self>) {
        if let Some(draft) = self.drafts.get_mut(self.current) {
            draft.name = self.name.read(cx).text().trim().into();
            draft.value = Zeroizing::new(self.value.read(cx).text().into());
        }
    }

    fn creating(&self) -> bool {
        self.drafts.first().is_some_and(|draft| draft.id.is_none())
    }

    fn validate(&mut self, cx: &mut Cx<Self>) -> bool {
        if self.name.read(cx).is_composing() || self.value.read(cx).is_composing() {
            return false;
        }
        self.keep_draft(cx);
        if let Some((index, problem)) = self.drafts.iter().enumerate().find_map(|(i, d)| d.problem().map(|p| (i, p))) {
            if self.current != index {
                self.current = index;
                self.show_draft(cx);
            }
            self.error = None;
            self.problem = Some(problem);
            self.focus_field(problem.field(), cx);
            cx.invalidate();
            return false;
        }
        !self.drafts.is_empty()
    }

    fn save(&mut self, cx: &mut Cx<Self>) {
        if !self.ready(cx) || self.conflict || self.copying && !self.can_copy.load(Ordering::Acquire) || !self.validate(cx) {
            return;
        }
        let change = if self.creating() {
            Change::Add(self.drafts.iter().map(|entry| NewItem { name: entry.name.clone(), source: Source::Custom, value: Secret::new(entry.value.clone()), capability: None }).collect())
        } else {
            let updates = self
                .drafts
                .iter()
                .filter_map(|draft| Some(Update { id: draft.id.clone()?, name: Some(draft.name.clone()), value: (!draft.value.is_empty()).then(|| Secret::new(draft.value.clone())) }))
                .collect();
            Change::Update(updates)
        };
        let job = self.client.submit(self.revision, Action::SaveDraft { lock_epoch: self.lock_epoch, stored_revision: self.stored_revision, change });
        let field = if self.value.is_focused(cx) { Field::Value } else { Field::Name };
        self.inputs(false, false, cx);
        self.focus.focus(cx);
        self.problem = None;
        self.error = None;
        let send = cx.messenger();
        self.job = Some(self.client.runtime().spawn(async move {
            send.send(Edit::Saved(field, job.finished().await));
        }));
        cx.invalidate();
    }
}
