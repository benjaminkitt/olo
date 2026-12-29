use olo_rex_client::{LayerKind, SessionView, WindowView};

/// Resolved when the command is invoked. No later focus or keyboard
/// change may turn the request into an edit of a different tab.
#[derive(Debug)]
pub(crate) struct Pin {
    pub session: String,
    pub revision: u64,
    pub window: Option<String>,
    pub block: Option<String>,
}

impl Pin {
    pub fn new(session: &SessionView) -> Self {
        let window = session.active_window().or_else(|| session.windows.first());
        Self { session: session.session_id.clone(), revision: session.revision, window: window.map(|w| w.window_id.clone()), block: window.and_then(super::focused).map(str::to_owned) }
    }

    pub fn check<'a>(&self, view: &'a SessionView) -> Result<&'a WindowView, String> {
        if view.session_id != self.session || view.revision < self.revision {
            return Err("The session changed. Select the tab again.".into());
        }
        let window = view.active_window().or_else(|| view.windows.first()).ok_or("The session has no tabs.")?;
        if self.window.as_deref() != Some(&window.window_id) || super::focused(window) != self.block.as_deref() {
            return Err("The selected tab or pane changed.".into());
        }
        Ok(window)
    }
}

/// The target of a rename stays fixed while the dialog has the keyboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Label {
    Session,
    Tab(String),
    Pane { tab: String, pane: String },
}

impl Label {
    pub fn current<'a>(&self, session: &'a SessionView) -> Option<&'a str> {
        match self {
            Self::Session => Some(&session.label),
            Self::Tab(tab) => {
                let window = session.windows.iter().find(|w| &w.window_id == tab)?;
                Some(crate::hub::tab_label(window).unwrap_or_default())
            }
            Self::Pane { tab, pane } => {
                let window = session.windows.iter().find(|w| &w.window_id == tab)?;
                Some(&window.find_block(pane)?.label)
            }
        }
    }

    pub fn accepts(&self, name: &str) -> bool {
        !matches!(self, Self::Session) || !name.trim().is_empty()
    }
}

#[derive(Debug)]
pub(crate) enum Edit {
    Focus { direction: String, wrap: bool },
    Cycle { forward: bool, wrap: bool },
    Select(String),
    Reorder { window: String, neighbor: String, forward: bool },
    Move { direction: String, neighbor: String },
    MoveToTab { tab: String, anchor: String },
    MoveToNewTab,
    Refresh,
    Reveal { tab: String, pane: Option<String> },
    Rename { target: Label, before: String, name: String },
    Resize { direction: String, percent: f64 },
    Balance,
    Zoom,
    Float,
    NewFloat,
    Minimize { all: bool },
    Restore { tab: String, layers: Vec<String> },
    Split(String),
    Arrange(Box<super::Arrangement>),
    Undo,
    /// Check the process, reports and attachments again at the head of the queue.
    QuietClose { plan: super::Closing, seconds: u32 },
    Close { plan: super::Closing, seconds: u32 },
    Transfer { to: String },
}

/// A taskbar menu may outlive a reconnect or a change to a tab.
/// Never add a later arrival to a pending Show All.
pub(crate) fn restorable(window: &WindowView, ids: &[String]) -> bool {
    let mut wanted: std::collections::HashSet<&String> = ids.iter().collect();
    if ids.is_empty() || wanted.len() != ids.len() {
        return false;
    }
    for layer in &window.layers {
        if layer.layer_kind() == LayerKind::Floating && layer.layer_state() == olo_rex_client::LayerState::Minimized {
            wanted.remove(&layer.layer_id);
        }
    }
    wanted.is_empty()
}

/// Minimize from front to back. Without a tiled surface, leave the
/// rearmost float up. An empty tiled layer is not a visible pane.
pub(crate) fn minimize(window: &WindowView, focused: &str, all: bool) -> Vec<String> {
    let mut layers: Vec<_> = super::surfaces(window).collect();
    if layers.len() <= 1 {
        return Vec::new();
    }
    if all && !layers.iter().any(|s| s.layer.layer_kind() == LayerKind::Tiled) {
        layers.remove(0);
    }
    layers.into_iter().rev().filter(|s| s.layer.layer_kind() == LayerKind::Floating && (all || s.head.block_id == focused)).map(|s| s.layer.layer_id.clone()).collect()
}

/// The worker receives the exact choice the user made. Dropping the
/// answer cancels the request without putting it in the window queue.
pub(crate) enum Submission {
    Now(Edit),
    Ask(tokio::sync::oneshot::Receiver<Edit>),
    /// Like Ask, but a new split may need the pane’s current directory.
    Arrange(tokio::sync::oneshot::Receiver<Edit>),
}
