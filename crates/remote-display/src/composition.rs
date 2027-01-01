//! Validate the parts together. A layout can move the session bar and
//! omit optional controls. It cannot replace a field label or the
//! certificate prompt, or put the password ahead of the computer.

use olo_kit::{Cx, parts::Part, widgets::TextField};
use std::sync::Arc;

use super::{RemoteDisplay, State};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SignIn {
    Badge,
    Guidance,
    Computer,
    Account,
    Password,
    SavedLogin,
    Issue,
    Connect,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Session {
    Computer,
    Dimensions,
    Attention,
    Disconnect,
}

#[derive(PartialEq)]
pub(super) struct Layout {
    pub login: Vec<SignIn>,
    pub bar: Vec<Session>,
    pub bar_first: bool,
    pub view_only: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            login: vec![SignIn::Badge, SignIn::Guidance, SignIn::Computer, SignIn::Account, SignIn::Password, SignIn::Issue, SignIn::Connect],
            bar: vec![Session::Computer, Session::Dimensions, Session::Attention, Session::Disconnect],
            bar_first: false,
            view_only: false,
        }
    }
}

impl Layout {
    pub fn offers_login(&self) -> bool {
        self.login.contains(&SignIn::SavedLogin)
    }

    fn read(tree: &Part) -> Option<Self> {
        let visible = |p: &Part| !p.flag("hidden") && !p.flag("away") && !p.flag("disabled");
        if tree.kind != "DisplayModel" || !visible(tree) || tree.children.len() != 3 || !tree.children.iter().all(visible) {
            return None;
        }
        let find = |kind: &str| tree.children.iter().position(|p| p.kind == kind);
        let login = &tree.children[find("DisplayLogin")?].children;
        let controls = find("DisplayBar")?;
        let bar = &tree.children[controls].children;
        let display = find("RemoteScreen")?;
        let screen = &tree.children[display];
        if !screen.children.is_empty()
            || screen.props.get("view_only").is_some_and(|v| !v.is_boolean())
            || !(5..=8).contains(&login.len())
            || !(2..=4).contains(&bar.len())
            || !login.iter().chain(bar).all(|p| visible(p) && p.children.is_empty())
        {
            return None;
        }
        let login = login
            .iter()
            .map(|p| {
                Some(match p.kind.as_str() {
                    "RemoteBadge" => SignIn::Badge,
                    "RemoteGuidance" => SignIn::Guidance,
                    "ComputerField" => SignIn::Computer,
                    "AccountField" => SignIn::Account,
                    "RemotePassword" => SignIn::Password,
                    "SavedLogin" if p.props.iter().all(|(key, value)| key == "id" && value.is_string()) => SignIn::SavedLogin,
                    "ConnectionIssue" => SignIn::Issue,
                    "ConnectButton" => SignIn::Connect,
                    _ => return None,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let bar = bar
            .iter()
            .map(|p| {
                Some(match p.kind.as_str() {
                    "ConnectedComputer" => Session::Computer,
                    "RemoteDimensions" => Session::Dimensions,
                    "SecureAttention" => Session::Attention,
                    "DisconnectButton" => Session::Disconnect,
                    _ => return None,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let (intro, fields) = login.split_at(login.iter().position(|field| *field == SignIn::Computer)?);
        if !matches!(intro, [] | [SignIn::Badge] | [SignIn::Guidance] | [SignIn::Badge, SignIn::Guidance] | [SignIn::Guidance, SignIn::Badge])
            || !matches!(
                fields,
                [SignIn::Computer, SignIn::Account, SignIn::Password, SignIn::Issue, SignIn::Connect]
                    | [SignIn::Computer, SignIn::Account, SignIn::Password, SignIn::SavedLogin, SignIn::Issue, SignIn::Connect]
            )
            || bar.first() != Some(&Session::Computer)
            || bar.last() != Some(&Session::Disconnect)
            || !matches!(&bar[1..bar.len() - 1], [] | [Session::Dimensions] | [Session::Attention] | [Session::Dimensions, Session::Attention] | [Session::Attention, Session::Dimensions])
        {
            return None;
        }
        Some(Self { login, bar, bar_first: controls < display, view_only: screen.flag("view_only") })
    }
}

/// The host checks slot ownership, grants, properties and callbacks.
/// This also checks native field order and the controls required to
/// identify and disconnect the remote computer.
pub fn valid_composition(tree: &Part) -> bool {
    Layout::read(tree).is_some()
}

impl RemoteDisplay {
    /// Accept an approved DisplayModel or the original RemoteDisplay
    /// arrangement. A changed layout never reconnects or grants input.
    pub fn set_composition(&mut self, tree: Option<Arc<Part>>, cx: &mut Cx<Self>) {
        let next = match tree {
            Some(tree) => Layout::read(&tree),
            None => Some(Layout::default()),
        };
        if self.layout == next {
            return;
        }
        self.layout = next;
        let Some(layout) = &self.layout else {
            self.password.update(cx, TextField::clear_secret);
            self.disconnect(None, cx);
            return;
        };
        if self.using_login && !layout.offers_login() && !matches!(self.state, State::Desktop(..)) {
            self.disconnect(None, cx);
            return;
        }
        if matches!(self.state, State::Form(_)) {
            self.attempt += 1;
            // A script can change the arrangement. An interactive login
            // requires a new password if the user entered one to watch.
            if self.view_only && !layout.view_only {
                self.password.update(cx, TextField::clear_secret);
            }
            self.view_only = layout.view_only;
        } else if self.view_only != layout.view_only && (!matches!(self.state, State::Desktop(..)) || self.trust.in_use()) {
            // A pending answer or a saved decision belongs to one mode.
            self.disconnect(None, cx);
            return;
        } else if !self.view_only && layout.view_only {
            if let State::Desktop(surface, ..) = &self.state {
                surface.update(cx, |s, cx| s.set_view_only(true, cx));
            }
            self.view_only = true;
        }
        cx.invalidate();
    }
}
