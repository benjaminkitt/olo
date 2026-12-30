//! Merge Items dialog: lets the user choose the primary item, final title,
//! destination vault, and whether to archive (default) or delete the other
//! items, with a live non-lossy preview of everything that will be combined.

use olo_kit::{
    Child, ClickEvent, Cx, Element, FocusHandle, InteractiveElement as _, IntoElement as _, KeyDownEvent, ParentElement as _, ScrollHandle, SharedString, Styled as _, View, WindowHandle,
    WindowOptions, div, metrics as m, px, style, theme,
    widgets::{Button, MenuField, ScrollView, StringView, TextControl, TextField, TextFieldEvent, button_row, heading, text_field},
};
use onepassword::{Item, ItemOverview, ItemState};

use crate::{
    app,
    merge::{MergePlan, plan_merge},
    store::{Job, Tag},
    undo::Target,
};

pub struct MergeDialog {
    targets: Vec<Target>,
    primary_idx: usize,
    title: Child<TextField>,
    title_edited: bool,
    setting_title: bool,
    vault: String,
    delete_others: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
}

impl MergeDialog {
    pub fn open(targets: Vec<Target>, primary_idx: usize, initial_title: String, vault: String) -> WindowHandle<MergeDialog> {
        let options = WindowOptions::new("Merge Items", 540.0, 500.0).min_size(440.0, 380.0).dialog().child();
        olo_kit::open_window(options, move |cx| {
            let focus = FocusHandle::new();
            let title = text_field(cx, |f| f.name("Title").with_text(initial_title));
            cx.subscribe(&title, |v: &mut MergeDialog, e: &TextFieldEvent, cx| match e {
                TextFieldEvent::Changed => {
                    if !v.setting_title {
                        v.title_edited = true;
                    }
                    cx.invalidate();
                }
                TextFieldEvent::Entered => v.submit(cx),
                TextFieldEvent::Typed(_) => {}
            });
            title.focus(cx);
            MergeDialog { targets, primary_idx, title, title_edited: false, setting_title: false, vault, delete_others: false, scroll: ScrollHandle::new(), focus }
        })
    }

    pub fn renamed(&mut self, original: &Target, new: String) {
        if let Some(target) = self.targets.iter_mut().find(|t| *t == original) {
            target.id = new;
        }
    }

    pub fn vaults_renamed(&mut self, changes: &std::collections::HashMap<String, String>) {
        for vault in std::iter::once(&mut self.vault).chain(self.targets.iter_mut().map(|target| &mut target.vault)) {
            if let Some(new) = changes.get(vault) {
                vault.clone_from(new);
            }
        }
    }

    /// The list can change before a detail arrives. Only wait for the
    /// original selection, even if another vault now has one of its IDs.
    fn listed<'a>(&self, items: &'a [ItemOverview]) -> Vec<Option<&'a ItemOverview>> {
        let positions: std::collections::HashMap<_, _> = self.targets.iter().enumerate().map(|(i, t)| (t.id.as_str(), i)).collect();
        let mut rows = vec![None; self.targets.len()];
        for item in items {
            if let Some(&i) = positions.get(item.id.as_str())
                && self.targets[i] == Target::from(item)
            {
                rows[i] = Some(item);
            }
        }
        rows
    }

    fn current_plan(&self, title_text: &str, details: &std::collections::HashMap<String, Item>) -> Option<(Vec<Target>, MergePlan)> {
        let item = |t: &Target| details.get(&t.id).filter(|i| t.matches(i));
        let first = self.targets.get(self.primary_idx)?;
        let primary = item(first)?;
        let mut others = Vec::with_capacity(self.targets.len().saturating_sub(1));
        let mut targets = vec![first.clone()];
        for (i, target) in self.targets.iter().enumerate() {
            if i != self.primary_idx {
                others.push(item(target)?.clone());
                targets.push(target.clone());
            }
        }
        Some((targets, plan_merge(primary, &others, &self.vault, title_text)))
    }

    fn submit(&mut self, cx: &mut Cx<Self>) {
        let title_text = self.title.read(cx).text().trim().to_owned();
        if title_text.is_empty() {
            return;
        }
        let mut a = app();
        if !a.vaults.iter().any(|v| v.id == self.vault) || self.listed(&a.items).iter().any(Option::is_none) {
            return;
        }
        let Some((targets, plan)) = self.current_plan(&title_text, &a.details) else {
            return;
        };
        let name = olo_kit::tr!("Merge into “{}”", plan.merged.title);
        let tag = Some(Tag { purpose: olo_kit::undo::Purpose::Do, name, before: None });
        a.store.send(Job::MergeItems { merged: Box::new(plan.merged), targets, delete_others: self.delete_others, tag });
        a.flash(olo_kit::words::tr("Merging…"));
        a.changed();
        drop(a);
        cx.close_window();
    }
}

impl View for MergeDialog {
    type Message = ();

    fn message(&mut self, _: (), cx: &mut Cx<Self>) {
        cx.invalidate();
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        app().merge_closed();
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        let p = theme::palette();
        let title_text = self.title.read(cx).text().to_owned();

        let (primary_labels, primary_meta, vault_labels, vault_ids, selected, waiting, plan, any_other_files) = {
            let a = app();
            let listed = self.listed(&a.items);
            // Count duplicate titles so we only append vault/Archive when helpful.
            let mut title_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            for o in listed.iter().flatten() {
                *title_counts.entry(o.title.to_lowercase()).or_default() += 1;
            }
            let mut primary_labels: Vec<SharedString> = Vec::with_capacity(self.targets.len());
            let mut primary_meta = Vec::with_capacity(self.targets.len());
            for row in &listed {
                if let Some(o) = row {
                    let dup = title_counts.get(&o.title.to_lowercase()).copied().unwrap_or(0) > 1;
                    let label = if o.state == ItemState::Archived {
                        olo_kit::tr!("{} ({})", o.title, crate::item_archive())
                    } else if dup {
                        olo_kit::tr!("{} ({})", o.title, a.vault_title(&o.vault_id))
                    } else {
                        o.title.clone()
                    };
                    primary_labels.push(label.into());
                    primary_meta.push(Some((o.title.clone(), o.vault_id.clone())));
                } else {
                    primary_labels.push(olo_kit::words::tr("Unavailable").into());
                    primary_meta.push(None);
                }
            }
            let mut vault_labels: Vec<SharedString> = a.vaults.iter().map(|v| SharedString::from(a.vault_name(v))).collect();
            let vault_ids = a.vaults.iter().map(|v| v.id.clone()).collect::<Vec<_>>();
            let selected = vault_ids.iter().position(|id| *id == self.vault);
            if selected.is_none() {
                vault_labels.push(olo_kit::words::tr("Unavailable").into());
            }
            let valid = selected.is_some() && listed.iter().all(Option::is_some);
            let waiting = valid && self.targets.iter().any(|t| !a.details.contains_key(&t.id));
            let plan = if valid && !waiting { self.current_plan(&title_text, &a.details).map(|(_, p)| p) } else { None };
            let any_other_files = self.targets.iter().enumerate().any(|(i, t)| i != self.primary_idx && a.details.get(&t.id).is_some_and(|item| t.matches(item) && !crate::undo::can_come_back(item)));
            (primary_labels, primary_meta, vault_labels, vault_ids, selected, waiting, plan, any_other_files)
        };

        let n = self.targets.len();
        let intro = olo_kit::words::count(n as u64, "Merge one item.", "Merge {n} items into one. Passwords keeps each distinct field, website, tag and note.");
        let divider = olo_kit::widgets::divider_for(&["Primary item:", "Title:", "Vault:", "Other items:"]).max(104.0);

        let mut form = div().flex().flex_col().gap(px(m::STACK));
        form = form.child(MenuField::new("merge-primary", primary_labels, self.primary_idx.min(n.saturating_sub(1))).label("Primary item:").divider(divider).on_change(cx.listener(
            move |v: &mut MergeDialog, i: &usize, cx| {
                v.primary_idx = *i;
                if let Some(Some((new_title, vault))) = primary_meta.get(*i) {
                    v.vault.clone_from(vault);
                    if !v.title_edited {
                        let new_title = new_title.clone();
                        v.setting_title = true;
                        v.title.update(cx, |f, cx| f.set_text(new_title, cx));
                        v.setting_title = false;
                    }
                }
                cx.invalidate();
            },
        )));
        form = form.child(TextControl::new(cx, &self.title).label("Title:").divider(divider));
        if vault_labels.len() > 1 {
            form = form.child(MenuField::new("merge-vault", vault_labels, selected.unwrap_or(vault_ids.len())).label("Vault:").divider(divider).on_change(cx.listener(
                move |v: &mut MergeDialog, i: &usize, cx| {
                    if let Some(id) = vault_ids.get(*i) {
                        v.vault.clone_from(id);
                    }
                    cx.invalidate();
                },
            )));
        }
        let other_choices: Vec<SharedString> = vec!["Move to Archive (recommended)".into(), "Delete permanently".into()];
        form = form.child(MenuField::new("merge-others", other_choices, usize::from(self.delete_others)).label("Other items:").divider(divider).on_change(cx.listener(
            |v: &mut MergeDialog, i: &usize, cx| {
                v.delete_others = *i == 1;
                cx.invalidate();
            },
        )));

        // Live non-lossy preview inside a sunken BeOS well.
        let warn_ink = style::c(olo_theme::readable(p.warning, p.list_background, 4.5));
        let mut preview_rows = div().w_full().flex().flex_col().gap(px(m::TIGHT)).p(px(m::SPACING));
        if waiting {
            preview_rows = preview_rows.child(StringView::new("Loading item details…").dim(true));
        } else if let Some(plan) = &plan {
            let mut anything = false;
            if !plan.filled.is_empty() {
                anything = true;
                preview_rows = preview_rows.child(preview_line("Added fields:", plan.filled.join(", ")));
            }
            if !plan.added_websites.is_empty() {
                anything = true;
                preview_rows = preview_rows.child(preview_line("Added websites:", plan.added_websites.join(", ")));
            }
            if !plan.added_tags.is_empty() {
                anything = true;
                preview_rows = preview_rows.child(preview_line("Added tags:", plan.added_tags.join(", ")));
            }
            if !plan.appended_notes.is_empty() {
                anything = true;
                preview_rows = preview_rows.child(preview_line("Notes appended from:", plan.appended_notes.join(", ")));
            }
            if !plan.carried_files.is_empty() {
                anything = true;
                preview_rows = preview_rows.child(preview_line("Attachments carried over:", plan.carried_files.join(", ")));
            }
            for c in &plan.conflicts {
                anything = true;
                // Translators get the field name, the source item title and the destination in that order.
                let text = olo_kit::tr!("Kept differing “{}” from “{}” under {}", c.label, c.from_title, c.kept_as);
                preview_rows = preview_rows.child(StringView::new(text).wrap(true).color(warn_ink));
            }
            for w in &plan.warnings {
                anything = true;
                preview_rows = preview_rows.child(StringView::new(w.clone()).wrap(true).color(warn_ink));
            }
            if self.delete_others && any_other_files {
                preview_rows = preview_rows.child(StringView::new("Deleting other items with attached files can’t be undone.").wrap(true).color(warn_ink));
            }
            if plan.deduped_fields > 0 {
                let text = olo_kit::words::count(plan.deduped_fields as u64, "1 identical field kept once.", "{n} identical fields kept once.");
                preview_rows = preview_rows.child(StringView::new(text).wrap(true).dim(true));
            } else if !anything {
                preview_rows = preview_rows.child(StringView::new("All fields match.").wrap(true).dim(true));
            }
        } else {
            preview_rows = preview_rows.child(StringView::new("The selection changed. Close this window and choose the items again.").wrap(true).color(warn_ink));
        }
        let preview = ScrollView::new(&self.scroll).background(p.list_background).child(preview_rows);

        let ready = plan.is_some() && !title_text.trim().is_empty();
        let merge_label = olo_kit::words::count(n as u64, "Merge Item", "Merge {n} Items");
        let buttons = button_row()
            .child(Button::new("Cancel").on_click(|_: &ClickEvent, cx| cx.close_window()))
            .child(Button::new(merge_label).default(true).enabled(ready).on_click(cx.listener(|v: &mut MergeDialog, _: &ClickEvent, cx| v.submit(cx))));

        let preview_section = div().flex_1().min_h(px(110.0)).mt(px(m::TIGHT)).flex().flex_col().gap(px(m::TIGHT)).child(heading("Preview")).child(div().flex_1().min_h(px(80.0)).child(preview));

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(m::SPACING))
            .p(px(m::WINDOW_INSET))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|v: &mut MergeDialog, e: &KeyDownEvent, cx| match e.keystroke.key.as_str() {
                "escape" => {
                    cx.stop_propagation();
                    cx.close_window();
                }
                "enter" if !v.title.is_focused(cx) => {
                    cx.stop_propagation();
                    v.submit(cx);
                }
                _ => {}
            }))
            .child(StringView::new(intro).wrap(true))
            .child(form)
            .child(preview_section)
            .child(buttons)
            .into_any_element()
    }
}

fn preview_line(label: &'static str, value: String) -> Element {
    div().w_full().flex().flex_col().gap(px(1.0)).child(div().text_size(px(style::SMALL_SIZE)).child(StringView::new(label).dim(true))).child(StringView::new(value).wrap(true)).into_any_element()
}
