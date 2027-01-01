//! A choice names a saved login. Only the separate permission dialog
//! can authorize its use.

use olo_keychain::app_login::{Engine, Purpose, Scope};
use olo_kit::{
    ClickEvent, Cx, Element, FocusHandle, InteractiveElement as _, KeyDownEvent, ParentElement as _, ScrollHandle, Styled as _, View, WindowHandle, WindowOptions, agent, div, metrics as m, px, theme,
    widgets::{Alert, Button, RadioButton, ScrollView, StringView, alert::open_protected_alert, button_row},
    words::tr,
};

use super::{Choice, Question};
use std::collections::HashSet;

pub(crate) fn target(scope: &Scope) -> String {
    let protocol = match &scope.purpose {
        Purpose::RemoteDesktop { .. } => tr("Remote Desktop").to_owned(),
        Purpose::Database { engine, database } => {
            let name = match engine {
                Engine::PostgreSql => "PostgreSQL",
                Engine::MySql => "MySQL",
            };
            format!("{name} · {} {database}", tr("Database:"))
        }
        Purpose::RexSsh { .. } => tr("SSH").to_owned(),
    };
    // Keep the port number together when the server name wraps.
    let server = if scope.hostname.contains(':') { format!("[{}]", scope.hostname) } else { scope.hostname.clone() };
    format!("{protocol}\n{} {server}\n{} {}\n{} {}", tr("Server:"), tr("Port:"), scope.port, tr("Account:"), scope.account())
}

/// Keep the same number in both windows even when a pair of logins
/// also shares a site and a modification time. These details stay local.
struct Detail {
    number: usize,
    site: Option<String>,
    modified: i64,
}

impl Detail {
    fn of(choice: &Choice, index: usize) -> Self {
        Self { number: index + 1, site: choice.site.clone(), modified: choice.modified() }
    }

    fn text(&self) -> String {
        let changed = olo_kit::tr!("Modified {}", olo_kit::when::full(self.modified, olo_kit::when::twenty_four_hour()));
        match &self.site {
            Some(host) => format!("#{} · {} · {host} · {changed}", self.number, tr("Website")),
            None => format!("#{} · {changed}", self.number),
        }
    }
}

pub(super) struct Picker {
    question: Question,
    scope: Scope,
    labels: Vec<(String, Option<Detail>)>,
    chosen: Option<usize>,
    proceed: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
}

impl Picker {
    pub(super) fn open(question: Question, scope: &Scope, choices: &[Choice]) -> WindowHandle<Self> {
        let scope = scope.clone();
        let mut seen = HashSet::new();
        let repeated: HashSet<_> = choices.iter().map(|c| (&c.title, &c.vault)).filter(|key| !seen.insert(*key)).collect();
        let labels = choices.iter().enumerate().map(|(i, c)| (c.label(), repeated.contains(&(&c.title, &c.vault)).then(|| Detail::of(c, i)))).collect();
        let options = WindowOptions::new("Choose a Login", 540.0, 340.0).min_size(400.0, 230.0).dialog().child();
        olo_kit::open_window(options, move |cx| {
            agent::protect(cx, true);
            cx.activate_window();
            let focus = FocusHandle::new();
            focus.focus(cx);
            Picker { question, scope, labels, chosen: None, proceed: false, scroll: ScrollHandle::new(), focus }
        })
    }
}

impl View for Picker {
    type Message = usize;

    fn message(&mut self, index: usize, cx: &mut Cx<Self>) {
        if index < self.labels.len() && !agent::invoking() {
            self.chosen = Some(index);
            cx.invalidate();
        }
    }

    fn window_closing(&mut self, _: &mut Cx<Self>) {
        let choice = if self.proceed { self.chosen } else { None };
        crate::app().picked_login(self.question, choice);
    }

    fn body(&mut self, cx: &mut Cx<Self>) -> Element {
        cx.set_window_title(tr("Choose a Login"));
        let owner = &self.scope.owner;
        let heading = olo_kit::tr!("Choose a saved login for “{}” ({}).", &owner.app, &owner.app_id);
        let mut rows = div().w_full().flex().flex_col().p(px(m::SPACING)).gap(px(m::SPACING)).child(StringView::private_lines(heading, 36).bold(true));
        let mut details = div().w_full().flex().flex_col();
        for line in target(&self.scope).lines() {
            details = details.child(StringView::private_lines(line.to_owned(), 36));
        }
        rows = rows.child(details);
        for (index, (label, detail)) in self.labels.iter().enumerate() {
            let radio = RadioButton::new("", self.chosen == Some(index)).id(format!("login-{index}")).on_select(cx.msg(index));
            let mut name = div().flex_1().min_w_0().flex().flex_col().on_click(cx.msg(index)).child(StringView::private_lines(label.clone(), 48));
            if let Some(detail) = detail {
                name = name.child(StringView::private_lines(detail.text(), 36).dim(true));
            }
            rows = rows.child(div().w_full().flex().items_start().child(radio).child(name));
        }
        let list = ScrollView::new(&self.scroll).background(theme::palette().list_background).child(rows);
        let buttons = button_row()
            .child(Button::new("Continue").enabled(self.chosen.is_some()).on_click(cx.listener(|picker: &mut Self, _: &ClickEvent, cx| {
                picker.proceed = !agent::invoking();
                cx.close_window();
            })))
            .child(Button::new("Cancel").default(true).on_click(|_: &ClickEvent, cx| cx.close_window()));
        div().size_full().flex().flex_col().p(px(m::WINDOW_INSET)).gap(px(m::SPACING)).child(div().flex_1().min_h_0().child(list)).child(buttons).track_focus(&self.focus).on_key_down(
            |e: &KeyDownEvent, cx| {
                if matches!(e.keystroke.key.as_str(), "escape" | "enter") {
                    cx.stop_propagation();
                    cx.close_window();
                }
            },
        )
    }
}

pub(super) fn confirm(question: Question, scope: &Scope, choices: &[Choice], index: usize) -> WindowHandle<Alert> {
    let choice = &choices[index];
    let repeated = choices.iter().enumerate().any(|(i, c)| i != index && c.title == choice.title && c.vault == choice.vault);
    let detail = repeated.then(|| Detail::of(choice, index));
    let (scope, title, vault) = (scope.clone(), choice.title.clone(), choice.vault.clone());
    let describe = move || {
        let mut prompt = olo_kit::tr!("Allow “{}” ({}) to sign in using “{}” from “{}”?", &scope.owner.app, &scope.owner.app_id, &title, &vault);
        prompt.push_str("\n\n");
        if let Some(detail) = &detail {
            prompt.push_str(&detail.text());
            prompt.push_str("\n\n");
        }
        prompt.push_str(&target(&scope));
        prompt.push_str("\n\n");
        prompt.push_str(tr("Allow Once lasts for this connection. Always Allow covers future connections from this app to this account. You can revoke access in Review Access."));
        prompt
    };
    let buttons = ["Allow Once", "Always Allow", "Cancel"];
    let window = open_protected_alert("Passwords", "warning", &describe(), &buttons, move |choice| crate::app().answer_login(question, choice));
    window.update(move |alert, _| alert.follow_language("Passwords", &buttons, describe));
    window
}
