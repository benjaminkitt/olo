//! The Add Host window, as Preferences draws it: a host's address and
//! the name it goes by ([`render_add_host_panel`]), and, where the host
//! is to be set up to run Rex, each stage of that
//! ([`render_setup_panel`], from the app's record of it:
//! [`crate::setup::Setup`]). They were Olo Rex Client's own window
//! until 2026-12-02; the app still does the setting up, and says where
//! it stands over its manage socket (the `setup` page).

use olo_kit::{
    Child, Element, IntoElement as _, ParentElement as _, SharedString, Styled as _, WindowCx, div, metrics as m, px, style, theme,
    widgets::{Button, CheckBox, MenuField, StringView, TextControl, TextField, divider_for},
};

use crate::parts::{ADD_HOST_WIDTH, COMMAND_SIZE, command_lines, command_room, key_called, mono_lines, well};

/// Add Host shares its address and name fields. A server mode also
/// offers SSH setup. With no mode the form saves a disconnected host.
#[allow(clippy::too_many_arguments)]
pub fn render_add_host_panel(
    cx: &WindowCx,
    name_field: &Child<TextField>,
    address_field: &Child<TextField>,
    kind: &crate::setup::Address,
    mode: impl Into<Option<olo_rex_client::ServerMode>>,
    can_set_up: bool,
    set_up: bool,
    on_mode: impl Fn(&usize, &mut WindowCx) + 'static,
    on_set_up: impl Fn(&bool, &mut WindowCx) + 'static,
    on_done: impl Fn(&bool, &mut WindowCx) + 'static,
) -> Element {
    use crate::setup::Address;
    let p = theme::palette();
    let can_add = matches!(kind, Address::Ssh(_) | Address::Other);
    // (How Rex runs there is said of a host reached over SSH; any other
    // address is of a server that runs already.)
    let mode = mode.into();
    let over_ssh = mode.is_some() && !matches!(kind, Address::Other);
    let on_done = std::rc::Rc::new(on_done);
    let (cancel, add) = (on_done.clone(), on_done);
    let divider = divider_for(&["Address:", "Name:", "Server:"]);
    let width = ADD_HOST_WIDTH - 2.0 * m::WINDOW_INSET;
    let under = |text: StringView| div().pl(px(divider)).child(text.size(style::SMALL_SIZE).wrap(true));
    // (More follows Add where the host is looked at first: "Add…".)
    let add_label = if over_ssh && set_up { "Add…" } else { "Add" };
    let form = div()
        .flex()
        .flex_col()
        .gap(px(m::SPACING))
        .p(px(m::WINDOW_INSET))
        .w_full()
        .child(div().flex().flex_col().gap(px(m::TIGHT)).w_full().child(TextControl::new(cx, address_field).label("Address:").divider(divider)).children(match kind {
            Address::Unfit(why) => Some(under(StringView::new(*why).color(style::c(p.failure)))),
            _ => None,
        }))
        .child(TextControl::new(cx, name_field).label("Name:").divider(divider));
    let form = if let Some(mode) = mode {
        use olo_kit::words::tr_keyed;
        use olo_rex_client::ServerMode;
        let modes: Vec<SharedString> = ServerMode::ALL
            .iter()
            .map(|m| match m {
                ServerMode::Personal => tr_keyed("Personal server", m.name()).into(),
                ServerMode::Shared => tr_keyed("Shared server mode", m.name()).into(),
                ServerMode::Login => tr_keyed("Login server mode", m.name()).into(),
            })
            .collect();
        let chosen = ServerMode::ALL.iter().position(|m| *m == mode).unwrap_or(0);
        let says = if over_ssh { mode.says() } else { olo_kit::words::en("Only a host reached over SSH (ssh://you@host) is set up from here.") };
        form
            // (What the menu's choice means, close under it: its own.)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(m::TIGHT))
                    .w_full()
                    .child(MenuField::new("add-host-server", modes, chosen).label("Server:").divider(divider).width(width).enabled(over_ssh).on_change(on_mode))
                    .child(under(StringView::new(says).dim(true))),
            )
            .child(div().pl(px(divider)).child(CheckBox::new("Set Rex up there if it needs it", set_up && over_ssh).id("add-host-set-up").enabled(over_ssh).on_toggle(on_set_up)))
    } else if can_set_up && matches!(kind, Address::Ssh(_)) {
        form.child(div().pl(px(divider)).child(CheckBox::new("Set Rex up there if it needs it", false).id("add-host-set-up").on_toggle(on_set_up)))
            .child(under(StringView::new("To connect later, choose Connect to Host… in Olo Rex Client.").dim(true)))
    } else {
        form.child(under(StringView::new("To connect later, choose Connect to Host… in Olo Rex Client.").dim(true)))
    };
    form.child(
        olo_kit::widgets::button_row()
            .pt(px(m::TIGHT))
            .child(Button::new("Cancel").on_click(move |_, cx| cancel(&false, cx)))
            .child(Button::new(add_label).id("add-host-add").default(true).enabled(can_add).on_click(move |_, cx| add(&true, cx))),
    )
}

/// What a person may do about a host being set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupDo {
    /// Back to the form (nothing more is done there).
    Back,
    /// Carry the steps out (or try root again, with the key chosen).
    Go,
    /// Look at the host again.
    Again,
    /// Stop after the step it is at.
    Stop,
    /// Olo Passwords, opened: it has the keys.
    OpenPasswords,
}

/// What the window asks of the app, over its manage socket.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupAsk {
    /// The host typed, given: added and connected to; one reached over
    /// SSH is set up to run Rex first where `set_up` (the `setup` page
    /// then says how it goes), at the address its kind of server
    /// (`mode`) is reached at. It goes by the host in its address where
    /// `name` is empty.
    Begin { name: String, address: String, mode: olo_rex_client::ServerMode, set_up: bool },
    /// A button of the setting up.
    Do(SetupDo),
    /// The key root is offered, of those listed.
    Key(usize),
}

/// A service reply as the window shows it. Keep paths and diagnostic details
/// as received. Only change the fixed words of an untranslated English reply.
fn setup_reason(text: &str) -> String {
    let shown = olo_kit::words::of_said(text);
    if shown != text || !text.contains('\'') {
        return shown;
    }
    if matches!(
        text,
        "This sets Rex up on Linux. That machine runs something else: see Rex's documentation for it."
            | "The login server needs systemd, which doesn't run that machine. Rex's documentation says how to set it up with OpenRC."
            | "The shared server needs systemd, which doesn't run that machine. Rex's documentation says how to set it up with OpenRC."
    ) {
        return text.replace('\'', "’");
    }
    if let Some(value) = text.strip_prefix("This sets Rex up on Linux. That machine runs ").and_then(|rest| rest.strip_suffix(": see Rex's documentation for it.")) {
        return format!("This sets Rex up on Linux. That machine runs {value}: see Rex’s documentation for it.");
    }
    shown
}

/// The Add Host window while a host is set up: looked at, what it needs
/// put to the person, root signed in, the steps carried out with what
/// they write, or why it didn't go. Waiting and working have one
/// layout (a heading, a bar with what is being done over it, a line
/// under it, the buttons), so that going from one to the next changes
/// the words and the bar and nothing else; what needs the person (a key
/// to choose, something that didn't go) is an alert, its icon beside it.
/// (`phase`: where a busy bar's block is.)
pub fn render_setup_panel(
    setup: &crate::setup::Setup,
    phase: f32,
    steps_scroll: &olo_kit::ScrollHandle,
    on_do: impl Fn(&SetupDo, &mut WindowCx) + 'static,
    on_key: impl Fn(&usize, &mut WindowCx) + 'static,
) -> Element {
    use crate::setup::Stage;
    use olo_kit::widgets::{AlertFrame, StatusBar, alert_title};
    let p = theme::palette();
    let on_do = std::rc::Rc::new(on_do);
    let button = |label: &'static str, what: SetupDo| {
        let on_do = on_do.clone();
        Button::new(label).on_click(move |_, cx| on_do(&what, cx))
    };
    let width = ADD_HOST_WIDTH - 2.0 * m::WINDOW_INSET;
    let head = |text: String| StringView::new(text).bold(true).wrap(true);
    let body = |text: String| StringView::new(text).wrap(true);
    let small = |text: String| StringView::new(text).size(style::SMALL_SIZE).dim(true).wrap(true);
    let account = setup.target.user.clone().unwrap_or_default();
    let col = || div().flex().flex_col().gap(px(m::SPACING)).p(px(m::WINDOW_INSET)).w_full();
    let buttons = || olo_kit::widgets::button_row().pt(px(m::TIGHT));
    let gap = |h: f32| div().h(px(h)).flex_shrink_0();
    // Waiting, and working: a heading, the bar with its words, a line.
    let waiting = |heading: String, bar: StatusBar, under: StringView, foot: Element| {
        col().child(head(heading)).child(bar).child(under.size(style::SMALL_SIZE).dim(true).cut(true).height(m::LABEL_ROW)).child(foot)
    };
    match &setup.stage {
        Stage::Looking => waiting(
            olo_kit::tr!("Looking at {}…", setup.host()).into(),
            StatusBar::busy(phase).label("Asking how Rex is set up there"),
            StringView::new(olo_kit::tr!("Nothing on {} is changed yet.", setup.host())),
            buttons().child(button("Cancel", SetupDo::Back)),
        ),
        // (Root reached before anything is changed: with sudo, as the
        // account, where it may use it; else signed in as root.)
        Stage::Root { .. } if setup.root_by == olo_rex_client::provision::RootBy::Sudo => waiting(
            olo_kit::tr!("Checking sudo on {}…", setup.host()).into(),
            StatusBar::busy(phase).label(olo_kit::tr!("Running sudo as {}", setup.account()).to_string()),
            StringView::new(olo_kit::tr!("Setting up needs root. Nothing on {} is changed yet.", setup.host())),
            buttons().child(button("Cancel", SetupDo::Back)),
        ),
        Stage::Root { .. } => waiting(
            olo_kit::tr!("Signing in as {}…", setup.root()).into(),
            StatusBar::busy(phase).label("As root, with an SSH key"),
            StringView::new(olo_kit::tr!("Setting up needs root. Nothing on {} is changed yet.", setup.host())),
            buttons().child(button("Cancel", SetupDo::Back)),
        ),
        Stage::Working { steps, at, said, stopping } => {
            let title = steps.get(*at).map(|s| olo_kit::words::of_said(&s.title)).unwrap_or_default();
            // (A sliver for the step under way: the bar is never dead.)
            let bar = StatusBar::new((*at as f32 + 0.15) / steps.len().max(1) as f32).label(title).trailing(olo_kit::tr!("{} of {}", at + 1, steps.len()));
            let under = if *stopping { StringView::new("Stopping after this step…") } else { StringView::new(if said.is_empty() { " ".to_owned() } else { said.clone() }).mono(true) };
            waiting(olo_kit::tr!("Setting up {}…", setup.host()).into(), bar, under, buttons().child(button("Stop After This Step", SetupDo::Stop).enabled(!*stopping)))
        }
        Stage::Confirm { steps, ends_sessions } => {
            let heading = match setup.mode {
                olo_rex_client::ServerMode::Personal => olo_kit::tr!("Set up your own Rex server on {}", setup.host()),
                olo_rex_client::ServerMode::Shared => olo_kit::tr!("Set up {} as a shared Rex server", setup.host()),
                olo_rex_client::ServerMode::Login => olo_kit::tr!("Set up {} as a Rex login server", setup.host()),
            };
            // Each step: its number, then its title, what it is for, and
            // what is run, as it is run, in a well; grouped by who runs
            // them (root's first, as they are carried out), each group
            // under its heading, set apart from the one before.
            let number = f32::from(style::text_width(format!("{}.", steps.len()), style::PLAIN_SIZE, style::ui_font(olo_kit::FontWeight::NORMAL))).ceil() + m::TIGHT;
            let scroll = olo_kit::widgets::ScrollView::new(steps_scroll).grows().border(false).auto_hide(true).vertical_bar_gap(m::TIGHT);
            let room = command_room(width - number - scroll.vertical_bar_space());
            let mut list = div().flex().flex_col().w_full();
            for (n, step) in steps.iter().enumerate() {
                if n == 0 || steps[n - 1].root != step.root {
                    // (How root's steps reach root, said: with sudo where
                    // the account may use it without a password, else a
                    // root login, and why: Ben, 2026-11-24.)
                    // (The two ways in sentences that mirror each other:
                    // which account can or can't, who Rex signs in as, and
                    // what must work before anything is changed: both
                    // looks, 2026-11-24.)
                    let (who, how) = if step.root && setup.root_by == olo_rex_client::provision::RootBy::Sudo {
                        (
                            olo_kit::words::tr("As root, with sudo").to_string(),
                            olo_kit::tr!("{} can use sudo there without a password, so Olo Rex Client signs in as {}@{} and runs these with sudo. Nothing is changed until sudo works.", account, account, setup.host()).to_string(),
                        )
                    } else if step.root {
                        (
                            olo_kit::words::tr("As root, with an SSH key").to_string(),
                            olo_kit::tr!("{} can’t use sudo without a password. Rex will sign in as {} with an SSH key before making any changes.", account, setup.root()).to_string(),
                        )
                    } else {
                        (olo_kit::tr!("As {}, over SSH", account).to_string(), olo_kit::tr!("Olo Rex Client signs in as {}@{}, as it will to connect.", account, setup.host()).to_string())
                    };
                    // (A rule under each group's heading, as a preference
                    // panel's sections have: the window's title is over
                    // both groups, and no closer to the first than they
                    // are to each other.)
                    list = list
                        .children((n > 0).then(|| gap(m::SECTION)))
                        .child(StringView::new(who).bold(true).height(m::LABEL_ROW))
                        .child(gap(2.0))
                        .child(olo_kit::widgets::separator())
                        .child(gap(4.0))
                        .child(small(how))
                        .child(gap(m::SPACING));
                } else {
                    list = list.child(gap(m::SPACING + 2.0));
                }
                // (What is run, as it is run: root's command through sudo
                // shown with it, Opus's look.)
                let shown = match step.adds_to() {
                    Some(_) => step.shown().lines().map(str::to_owned).collect(),
                    None if step.root && setup.root_by == olo_rex_client::provision::RootBy::Sudo => command_lines(&olo_rex_client::provision::by_sudo(&step.shown()), room),
                    None => command_lines(&step.shown(), room),
                };
                let mut said = div().flex_1().min_w_0().flex().flex_col().gap(px(m::TIGHT - 2.0)).child(body(olo_kit::words::of_said(&step.title)));
                if let Some(file) = step.adds_to() {
                    said = said.child(small(olo_kit::tr!("Only accounts in {} can sign in. Rex keeps any existing default account.", file)));
                } else if !step.what.is_empty() {
                    said = said.child(small(olo_kit::words::of_said(&step.what)));
                }
                // (What to be afraid of, in the warning's colour and no
                // other words in it, before what is run.)
                if let Some(warning) = step.warning() {
                    said = said.child(StringView::new(warning).size(style::SMALL_SIZE).color(style::warning_text(&p)).wrap(true));
                }
                said = said.child(well(mono_lines(shown)));
                list = list.child(div().flex().flex_row().items_start().w_full().child(div().w(px(number)).flex_shrink_0().child(body(format!("{}.", n + 1)))).child(said));
            }
            let go = if *ends_sessions { olo_kit::words::en("Stop Server and Set Up") } else { "Set Up" };
            // (The window's title 2 points over its groups' headings, so the
            // eye starts at the top: Opus's look, "Heading sizes are flat".)
            let title = StringView::new(heading).bold(true).size(style::PLAIN_SIZE + 2.0).wrap(true);
            let foot = buttons().child(button("Back", SetupDo::Back).default(*ends_sessions)).child(button(go, SetupDo::Go).default(!*ends_sessions));
            col().max_h(px(olo_kit::screen_room())).child(title).child(scroll.child(list.pt(px(m::SPACING)))).child(foot.flex_shrink_0())
        }
        // What needs the person: an alert.
        Stage::RootKey { keys, olo_agent: false, .. } if keys.is_empty() => AlertFrame::new("key")
            .child(alert_title("No SSH key available"))
            .child(gap(m::TIGHT))
            .child(body(olo_kit::tr!("Start or unlock your SSH agent and check that it has a key for {}.", setup.root()).into()))
            .child(gap(m::SPACING))
            .child(buttons().child(button("Back", SetupDo::Back)).child(button("Try Again", SetupDo::Go).default(true)))
            .into_element(),
        Stage::RootKey { .. } if setup.passwords_target().is_some() => AlertFrame::new("key")
            .child(alert_title("Olo Passwords has no SSH keys to offer"))
            .child(gap(m::TIGHT))
            .child(body(olo_kit::tr!("{} can’t use sudo on {} without a password, so setting up needs root’s own login, or an account that can. Unlock Olo Passwords, or add a key to it that root there accepts.", setup.account(), setup.host()).into()))
            .child(gap(m::SPACING))
            // (Open Passwords is a side trip, not a third answer: at
            // the left, under the words; the alert's two at the right.)
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .pt(px(m::TIGHT))
                    .child(button("Open Passwords", SetupDo::OpenPasswords))
                    .child(div().flex_1())
                    .child(olo_kit::widgets::button_row().child(button("Back", SetupDo::Back)).child(button("Try Again", SetupDo::Go).default(true))),
            )
            .into_element(),
        Stage::RootKey { keys, chosen, .. } => AlertFrame::new("key")
            .child(alert_title(olo_kit::tr!("Root on {} didn’t accept your keys", setup.host())))
            .child(gap(m::TIGHT))
            // (The fact first, then what follows from it, and the way
            // to act on it: both looks.)
            .child(body(olo_kit::tr!("{} can’t use sudo on {} without a password, so setting up needs root’s own login, or an account that can. Choose a key that root accepts there. If none does, add your public key to /root/.ssh/authorized_keys on that machine, then try again.", setup.account(), setup.host()).into()))
            .child(gap(m::SPACING))
            // (As wide as the words over it: the alert's column.)
            .child(
                MenuField::new("setup-root-key", keys.iter().map(key_called).collect(), *chosen)
                    .label("Key:")
                    .width(ADD_HOST_WIDTH - olo_kit::widgets::ALERT_TEXT_X - m::WINDOW_INSET)
                    .on_change(on_key),
            )
            .child(gap(m::SPACING))
            .child(buttons().child(button("Back", SetupDo::Back)).child(button("Try Again", SetupDo::Go).default(true)))
            .into_element(),
        Stage::Failed { what, why, said, icon } => {
            let mut frame = AlertFrame::new(*icon).child(alert_title(what.clone()));
            if !why.is_empty() {
                frame = frame.child(gap(m::TIGHT)).child(body(why.clone()));
            }
            if !said.is_empty() {
                // (What the host said, as it said it: told from Rex's own words.)
                frame = frame
                    .child(gap(m::SPACING))
                    .child(small(olo_kit::tr!("{} said:", setup.host()).into()))
                    .child(gap(m::TIGHT - 2.0))
                    .child(well(StringView::new(said.clone()).mono(true).size(COMMAND_SIZE).wrap(true).into_element()));
            }
            frame.child(gap(m::SPACING)).child(buttons().child(button("Back", SetupDo::Back)).child(button("Try Again", SetupDo::Again).default(true))).into_element()
        }
        // (What the host is, said, with the one way on: back.)
        Stage::Cant { what, why } => AlertFrame::new("info")
            .child(alert_title(olo_kit::words::of_said(what)))
            .child(gap(m::TIGHT))
            .child(body(setup_reason(why)))
            .child(gap(m::SPACING))
            .child(buttons().child(button("Back", SetupDo::Back).default(true)))
            .into_element(),
        Stage::Done => col(),
    }
}
